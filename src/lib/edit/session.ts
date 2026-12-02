/**
 * One editing session: a CodeMirror view over the markdown source, and the
 * save path that keeps the file byte-exact.
 *
 * **The buffer is the document.** There is no model, no AST, no serializer —
 * what CodeMirror holds is the same text that is on disk, and saving is
 * `splice_range` over the one range that changed. Everything the round-trip
 * promise is made of lives in those two sentences; see
 * `.claude/skills/tauri-ipc/SKILL.md` for the command and `./splice.ts` for
 * the range arithmetic.
 *
 * The same session serves **F2** (live preview: decorations on) and **F3**
 * (dual column: decorations off, plain source next to the rendered preview).
 * That is not an economy of code, it is the reason the feature fits the
 * budget at all: one editor, one chunk, paid for once.
 */
import { spliceRange, isIpcError } from '../ipc';
import type { CodeMirror, EditorView, Extension } from './cm';
import { loadCodeMirror } from './cm';
import { livePreview } from './livepreview';
import {
  applyBlock,
  applyFormat,
  applyImage,
  applyTable,
  FORMATS,
  inlineFormat,
  type Formatted,
  type FormatKind,
} from './format';
import { extensionFor, imageMarkdown, pickImage } from './paste';
import { expandSnippet } from './snippets';
import { computeSplice, fileText, sameText, utf8Length } from './splice';
import './editor.css';

/**
 * **Saving is explicit.** Nothing is written until the reader asks — `Ctrl+S`
 * or the Save button — so typing never touches the file. The consequence is
 * that the F3 preview, which Rust renders *from the file*, shows the last
 * saved text, not the buffer; it catches up on every save.
 */

/** How many times a save re-reads and retries after a `Conflict` before giving up. */
const MAX_RETRIES = 2;

export interface SessionOptions {
  /** Where the editor mounts. Emptied on create and on destroy. */
  host: HTMLElement;
  /** The document's canonical path, as `OpenedDocument.path` spells it. */
  path: string;
  /** The markdown source, exactly as it is on disk. */
  source: string;
  /** F2 hides syntax; F3 shows it. */
  decorated: boolean;
  /** 1-based line to place the cursor and the viewport on. */
  line?: number;
  /**
   * Re-reads the file after a `Conflict`.
   *
   * Injected rather than imported: the command that does it (`read_source`)
   * is not written yet — this task owns `splice_range` and nothing else on the
   * Rust side. Wiring it is a one-line change at the call site.
   */
  readSource: () => Promise<string>;
  /**
   * Writes clipboard bytes next to the document and returns the path to
   * reference, relative to the document. Same reasoning as `readSource`: the
   * command is `save_pasted_image`, and it is reported, not written, here.
   */
  savePastedImage?: (bytes: Uint8Array, ext: string) => Promise<string>;
  /**
   * Asks the user for an image file and returns the path to reference, relative
   * to the document, or `null` when they cancel. The command is `pick_image`.
   * Without it the Image button writes a placeholder address instead.
   */
  pickImage?: () => Promise<string | null>;
  /** Called after every successful save, with the file's new byte length. */
  onSaved?: (length: number) => void;
  /** Called whenever the buffer gains or loses unsaved changes. */
  onDirty?: (dirty: boolean) => void;
  /** Called when a save fails for a reason the user should hear about. */
  onError?: (message: string) => void;
  /** Called when the editor is scrolled, with the topmost visible source line. */
  onScroll?: (line: number) => void;
}

export interface Session {
  readonly view: EditorView;
  readonly cm: CodeMirror;
  /** The buffer's current text. */
  text(): string;
  /** The topmost visible 1-based source line. */
  topLine(): number;
  /** Scrolls so `line` is at the top. Does not move the cursor. */
  goToLine(line: number): void;
  /** The 1-based line and column of the primary cursor — what F4 hands the editor. */
  cursor(): { line: number; column: number };
  /** Turns live-preview decorations on or off without rebuilding the editor. */
  setDecorated(on: boolean): void;
  /** Applies a toolbar button to the selection and puts the focus back in the editor. */
  format(kind: FormatKind): void;
  /** Inserts a table of `cols` columns and `rows` rows, the header among them. */
  insertTable(cols: number, rows: number): void;
  /** Writes the buffer to the file now. Resolves once the write has finished, `false` if it failed. */
  flush(): Promise<boolean>;
  /**
   * The file moved: from here on, splice into `path`, which now holds `source`.
   * Without `source` (it could not be read back) the buffer and baseline stay.
   */
  retarget(path: string, source?: string): Promise<void>;
  /** Whether the buffer holds changes the file does not. */
  isDirty(): boolean;
  destroy(): void;
}

/**
 * Creates the editor. The `import()` of CodeMirror happens here and nowhere
 * else on the way in, so a session that is never opened costs nothing.
 */
export async function createSession(options: SessionOptions): Promise<Session> {
  const cm = await loadCodeMirror();

  const { EditorState, Compartment, Prec } = cm.state;
  const { EditorView, keymap, drawSelection, highlightSpecialChars, rectangularSelection } = cm.view;
  const { defaultKeymap, history, historyKeymap, indentWithTab } = cm.commands;
  const { syntaxHighlighting, defaultHighlightStyle, indentOnInput, bracketMatching } = cm.language;
  const { markdown, markdownLanguage, insertNewlineContinueMarkupCommand, deleteMarkupBackward } =
    cm.markdown;

  const decorations = new Compartment();

  /** Where saves go. Moves when a temporary note is saved somewhere real. */
  let path = options.path;
  /** The text as Rust last confirmed it, and its length in bytes. */
  let baseline = options.source;
  let baselineBytes = utf8Length(options.source);
  /** The write chain. Never rejects: one failed save must not wedge the next. */
  let saving: Promise<unknown> = Promise.resolve();
  let destroyed = false;
  /**
   * Edit counter, bumped on every change; `savedRev` is the value the last
   * save covered. Comparing two integers is how "dirty" stays O(1) per
   * keystroke — comparing the buffer to the baseline would copy a 3 MB
   * document on every key.
   */
  let rev = 0;
  let savedRev = 0;

  function setClean(upTo: number): void {
    savedRev = upTo;
    options.onDirty?.(rev !== savedRev);
  }

  /**
   * Writes the difference between `baseline` and the buffer.
   *
   * On `Conflict` the file changed underneath — an external editor, a `git
   * checkout`, the watcher's own source of truth — so the fix is to re-read
   * and recompute the range against what is *now* on disk. Recomputing rather
   * than replaying is what keeps the external change: the new splice covers
   * only the region that still differs, so an edit somebody made in another
   * part of the file survives untouched.
   */
  async function save(attempt = 0): Promise<boolean> {
    if (destroyed) return false;

    const current = fileText(view.state.doc.toString(), baseline);
    const startedAt = rev;
    const splice = computeSplice(baseline, current);
    if (splice === null) {
      setClean(startedAt);
      return true;
    }

    try {
      const result = await spliceRange(
        path,
        splice.start,
        splice.end,
        splice.replacement,
        baselineBytes,
      );
      baseline = current;
      baselineBytes = result.len;
      setClean(startedAt);
      options.onSaved?.(result.len);
      return true;
    } catch (error) {
      let failure = error;
      if (isIpcError(error) && error.kind === 'conflict' && attempt < MAX_RETRIES) {
        try {
          baseline = await options.readSource();
          baselineBytes = utf8Length(baseline);
          return await save(attempt + 1);
        } catch (reread) {
          failure = reread;
        }
      }
      const message = isIpcError(failure) ? failure.message : 'could not save the document';
      options.onError?.(message);
      return false;
    }
  }

  /** The one range that turns `from` into `to`, in the editor's own (UTF-16) positions. */
  function changeBetween(from: string, to: string) {
    if (from === to) return null;
    const max = Math.min(from.length, to.length);
    let head = 0;
    while (head < max && from[head] === to[head]) head += 1;
    let tail = 0;
    while (tail < max - head && from[from.length - 1 - tail] === to[to.length - 1 - tail]) tail += 1;
    return { from: head, to: from.length - tail, insert: to.slice(head, to.length - tail) };
  }

  /**
   * Takes in what moving the file changed in it (its image links), outside the
   * undo history. Mapped over whatever was typed since the last save, so a
   * keystroke that landed while the file was moving survives.
   */
  function adopt(source: string): void {
    const lf = (text: string) => text.replace(/\r\n?/g, '\n');
    const old = lf(baseline);
    baseline = source;
    baselineBytes = utf8Length(source);

    const moved = changeBetween(old, lf(source));
    if (moved !== null) {
      const { ChangeSet, Transaction } = cm.state;
      let changes = ChangeSet.of(moved, old.length);
      const typed = changeBetween(old, view.state.doc.toString());
      if (typed !== null) changes = changes.map(ChangeSet.of(typed, old.length));
      view.dispatch({ changes, annotations: Transaction.addToHistory.of(false) });
    }
    if (sameText(view.state.doc, baseline)) setClean(rev);
  }

  /**
   * Tab: expand a snippet if the word before the cursor is one, otherwise fall
   * through. Returning `false` matters — swallowing Tab unconditionally would
   * break indenting a nested list, which is what Tab does the rest of the time.
   */
  function tabExpands(target: EditorView): boolean {
    const { state } = target;
    const range = state.selection.main;
    if (!range.empty) return false;

    const line = state.doc.lineAt(range.head);
    const expansion = expandSnippet(line.text, range.head - line.from);
    if (expansion === null) return false;

    target.dispatch({
      changes: {
        from: line.from + expansion.from,
        to: line.from + expansion.to,
        insert: expansion.insert,
      },
      selection: { anchor: line.from + expansion.cursor },
      scrollIntoView: true,
    });
    return true;
  }

  function onPaste(event: ClipboardEvent, target: EditorView): boolean {
    const store = options.savePastedImage;
    if (!store) return false;

    const items = Array.from(event.clipboardData?.items ?? []).filter((i) => i.kind === 'file');
    if (items.length === 0) return false;

    const picked = pickImage(items.map((i) => ({ type: i.type })));
    if (picked === null) return false;

    const item = items.find((i) => i.type.toLowerCase() === picked.type);
    const file = item?.getAsFile();
    if (!file) return false;

    event.preventDefault();
    void file
      .arrayBuffer()
      .then((buffer) => store(new Uint8Array(buffer), extensionFor(picked.type) ?? picked.ext))
      .then((relative) => {
        if (destroyed) return;
        target.dispatch(target.state.replaceSelection(imageMarkdown(relative)));
      })
      .catch(() => options.onError?.('could not save the pasted image'));
    return true;
  }

  /**
   * `Ctrl+B`, `Ctrl+I`… — Word's keys, over every selection. First in the
   * keymap, so they win over CodeMirror's own `Mod-i` (select parent syntax).
   */
  const formatKeys = FORMATS.map((format) => ({
    key: `Mod-${format.shift ? 'Shift-' : ''}${format.key}`,
    preventDefault: true,
    run: (target: EditorView): boolean => {
      const text = target.state.doc.toString();
      target.dispatch(
        target.state.changeByRange((range) => {
          const done = applyFormat(text, range.from, range.to, format);
          return {
            changes: done.changes,
            range: cm.state.EditorSelection.range(done.anchor, done.head),
          };
        }),
        { scrollIntoView: true, userEvent: 'input.format' },
      );
      return true;
    },
  }));

  const extensions: Extension[] = [
    history(),
    drawSelection(),
    highlightSpecialChars(),
    rectangularSelection(),
    indentOnInput(),
    bracketMatching(),
    // `markdownLanguage` rather than the CommonMark default: it carries the
    // GFM extensions the render core enables — tables, task lists,
    // strikethrough — and `syntax.ts`'s rules are written against those node
    // names. No `codeLanguages`, deliberately: nested grammars for fenced code
    // would pull a second set of parsers into the chunk to syntax-highlight
    // text the reader already sees highlighted in the preview.
    markdown({ base: markdownLanguage, addKeymap: false }),
    // The stock Enter turns a two-item list loose when pressed on its empty
    // second item, and one blank line spaces out the whole rendered list.
    Prec.high(
      keymap.of([
        { key: 'Enter', run: insertNewlineContinueMarkupCommand({ nonTightLists: false }) },
        { key: 'Backspace', run: deleteMarkupBackward },
      ]),
    ),
    syntaxHighlighting(defaultHighlightStyle, { fallback: true }),
    EditorView.lineWrapping,
    EditorState.allowMultipleSelections.of(true),
    keymap.of([{ key: 'Tab', run: tabExpands }, ...formatKeys, ...defaultKeymap, ...historyKeymap, indentWithTab]),
    decorations.of(options.decorated ? livePreview(cm) : []),
    EditorView.domEventHandlers({
      paste: onPaste,
      scroll: (_event, target) => {
        options.onScroll?.(lineAtTop(target));
        return false;
      },
    }),
    EditorView.updateListener.of((update) => {
      if (update.docChanged) {
        const wasDirty = rev !== savedRev;
        rev += 1;
        // Undo back to what was last saved is clean, not "changed twice".
        if (sameText(update.state.doc, baseline)) savedRev = rev;
        const isDirty = rev !== savedRev;
        if (isDirty !== wasDirty) options.onDirty?.(isDirty);
      }
    }),
  ];

  function lineAtTop(target: EditorView): number {
    const block = target.lineBlockAtHeight(target.scrollDOM.scrollTop);
    return target.state.doc.lineAt(block.from).number;
  }

  options.host.replaceChildren();
  options.host.classList.add('marklet-editor');

  const view = new EditorView({
    state: EditorState.create({ doc: options.source, extensions }),
    parent: options.host,
  });

  /** Runs `edit` over every selection range, then hands the focus back to the editor. */
  function applyEach(edit: (range: { from: number; to: number }) => Formatted): void {
    view.dispatch(
      view.state.changeByRange((range) => {
        const done = edit(range);
        return {
          changes: done.changes,
          range: cm.state.EditorSelection.range(done.anchor, done.head),
        };
      }),
      { scrollIntoView: true, userEvent: 'input.format' },
    );
    view.focus();
  }

  const session: Session = {
    view,
    cm,
    text: () => view.state.doc.toString(),
    topLine: () => lineAtTop(view),
    goToLine(line) {
      const n = Math.max(1, Math.min(view.state.doc.lines, Math.round(line)));
      view.dispatch({
        effects: EditorView.scrollIntoView(view.state.doc.line(n).from, { y: 'start' }),
      });
    },
    cursor() {
      const head = view.state.selection.main.head;
      const line = view.state.doc.lineAt(head);
      return { line: line.number, column: head - line.from + 1 };
    },
    setDecorated(on) {
      view.dispatch({
        effects: decorations.reconfigure(on ? livePreview(cm) : []),
      });
    },
    format(kind) {
      if (kind === 'image' && options.pickImage) {
        // The dialog is modal and the view keeps its selection while it is
        // open, so the image lands where the caret was.
        void options
          .pickImage()
          .then((path) => {
            if (path !== null && !destroyed) {
              const text = view.state.doc.toString();
              applyEach((range) => applyImage(text, range.from, range.to, path));
            }
          })
          .catch((error: unknown) =>
            options.onError?.(isIpcError(error) ? error.message : 'could not add the image'),
          );
        return;
      }
      const inline = inlineFormat(kind);
      const text = view.state.doc.toString();
      applyEach((range) =>
        inline
          ? applyFormat(text, range.from, range.to, inline)
          : applyBlock(text, range.from, range.to, kind),
      );
    },
    insertTable(cols, rows) {
      const text = view.state.doc.toString();
      applyEach((range) => applyTable(text, range.to, cols, rows));
    },
    flush() {
      const done = saving.then(() => save()).catch(() => false);
      saving = done;
      return done;
    },
    retarget(next, source) {
      // On the write chain: a save already running finishes against the old file.
      const done = saving.then(() => {
        if (destroyed) return;
        path = next;
        if (source !== undefined) adopt(source);
      });
      saving = done.catch(() => {});
      return done;
    },
    isDirty: () => rev !== savedRev,
    destroy() {
      destroyed = true;
      view.destroy();
      options.host.classList.remove('marklet-editor');
      options.host.replaceChildren();
    },
  };

  if (options.line !== undefined) {
    const n = Math.max(1, Math.min(view.state.doc.lines, Math.round(options.line)));
    const pos = view.state.doc.line(n).from;
    view.dispatch({
      selection: { anchor: pos },
      effects: EditorView.scrollIntoView(pos, { y: 'start' }),
    });
  }

  return session;
}
