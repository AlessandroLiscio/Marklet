/**
 * The editing layer's front door — and the reason a read-only session
 * downloads **zero bytes** of CodeMirror.
 *
 * Everything this module imports statically is plain arithmetic over strings
 * and line numbers. The editor itself (`./session`, which pulls
 * `@codemirror/*` through `./cm`) is reached only by `import()`, and only from
 * inside {@link EditController.setMode} — so the code path that loads it does
 * not exist until F2, F3 or Ctrl+E is pressed. `npm run check:imports` proves
 * the static half; `tests/unit/edit-lazy.test.ts` proves the dynamic half.
 *
 * The four keys, and what each one is for:
 *
 * | Key        | Mode     | What it is                                        |
 * |------------|----------|---------------------------------------------------|
 * | `F2`       | live     | markdown source with the syntax hidden off-cursor  |
 * | `F3`       | split    | plain source left, rendered preview right, synced  |
 * | `F4`/`^E`  | external | hand the file to `MD_EDITOR` at the current line   |
 * | `Escape`   | read     | back to reading                                    |
 */
import { scrollToLine, visibleLine } from '../doc';
import type { FormatKind } from './format';
import type { Session } from './session';
import type { ScrollLink } from './split';

/** What the document area is currently showing. */
export type EditMode = 'read' | 'live' | 'split';

/** What a keystroke asked for. `external` is an action, not a mode. */
export type EditIntent = EditMode | 'external' | 'save';

/**
 * The keystroke-to-intent mapping, as a pure function so it can be tested
 * without a window and read without one either.
 *
 * A modifier on `F2`/`F3`/`F4` means the user is talking to something else
 * (the browser, the window manager, a future shortcut), so those are left
 * alone rather than swallowed. `Ctrl+E` is ignored inside a text field for the
 * same reason: the settings panel has inputs, and a shortcut that eats
 * keystrokes in a form is a bug the user cannot diagnose.
 */
export function editShortcut(event: KeyboardEvent): EditIntent | null {
  if (event.altKey || event.metaKey) return null;

  const target = event.target as HTMLElement | null;
  const inField =
    target !== null &&
    (target.tagName === 'INPUT' || target.tagName === 'TEXTAREA' || target.isContentEditable);

  if (!event.ctrlKey && !event.shiftKey) {
    if (event.key === 'F2') return 'live';
    if (event.key === 'F3') return 'split';
    if (event.key === 'F4') return 'external';
    if (event.key === 'Escape') return 'read';
  }

  if (event.ctrlKey && !event.shiftKey && event.key.toLowerCase() === 's') return 'save';

  if (event.ctrlKey && !event.shiftKey && event.key.toLowerCase() === 'e' && !inField) {
    return 'external';
  }

  return null;
}

/**
 * Everything the controller cannot reach on its own.
 *
 * Three of these are callbacks rather than direct IPC calls because their Rust
 * commands do not exist yet: this task owns `splice_range` and nothing else on
 * that side of the boundary. Their signatures are in the P7 receipt; wiring
 * them is a one-line change each, here.
 */
export interface EditWiring {
  /** The `<article id="doc">` the renderer fills. */
  docRoot: HTMLElement;
  /** The open document's canonical path. */
  path(): string | null;
  /** Reads the markdown source of the open document. Needs `read_source`. */
  readSource: () => Promise<string>;
  /**
   * Opens the document in the user's editor at a position.
   *
   * A line and a column, not a program and its arguments: which editor runs is
   * decided in `src-tauri/src/editor.rs` from `MD_EDITOR`, because spawning a
   * process is the widest privilege this app has and the webview must not be
   * the thing that names the executable.
   */
  revealInEditor?: (line: number, column: number) => Promise<void>;
  /** Writes clipboard bytes beside the document. Needs `save_pasted_image`. */
  savePastedImage?: (bytes: Uint8Array, ext: string) => Promise<string>;
  /** Asks for an image file; resolves to its path relative to the document, `null` on cancel. Needs `pick_image`. */
  pickImage?: () => Promise<string | null>;
  /** Called after each save, so the preview can be re-rendered. */
  onSaved?: (length: number) => void;
  /** Called when the buffer gains or loses unsaved changes. */
  onDirty?: (dirty: boolean) => void;
  /**
   * Asked when the editor is about to close with unsaved changes. `save` and
   * `discard` are acted on; anything else — `cancel`, a failed dialog, no
   * wiring at all — keeps the editor and the buffer.
   */
  confirmSave?: () => Promise<'save' | 'discard' | 'cancel'>;
  /** Called when something the user should hear about went wrong. */
  onError?: (message: string) => void;
  /** Called whenever the mode changes, for the chrome to reflect it. */
  onMode?: (mode: EditMode) => void;
}

export interface EditController {
  mode(): EditMode;
  /** Whether the editor holds changes the file does not. */
  dirty(): boolean;
  /** Writes the buffer to the file, `false` if that failed. A no-op outside an editing mode. */
  save(): Promise<boolean>;
  /** Handle a `keydown`. Returns `true` when it consumed the event. */
  handleKey(event: KeyboardEvent): boolean;
  /** `false` when the mode was not reached: the reader cancelled, or a save failed. */
  setMode(mode: EditMode): Promise<boolean>;
  /**
   * Leaves the editor ahead of showing something else, and answers with the
   * mode that was left so the next document can resume it. `null` means stay:
   * the editor, its buffer and the current document must be left alone.
   */
  release(): Promise<EditMode | null>;
  /** The open file moved. See `Session.retarget`. */
  retarget(path: string, source?: string): Promise<void>;
  /** Applies a toolbar button to the editor's selection. A no-op outside an editing mode. */
  format(kind: FormatKind): void;
  /** Inserts a table of `cols` columns and `rows` rows (header included). A no-op outside an editing mode. */
  insertTable(cols: number, rows: number): void;
  /** Re-aligns the split columns after the preview was re-rendered. */
  resync(): void;
  /** Tears the editor down. Never asks and never writes. */
  destroy(): Promise<void>;
}

/** The class the two editing layouts are styled from. See `editor.css`. */
const BODY_CLASS: Record<Exclude<EditMode, 'read'>, string> = {
  live: 'marklet-mode-live',
  split: 'marklet-mode-split',
};

export function createEditController(wiring: EditWiring): EditController {
  let mode: EditMode = 'read';
  let session: Session | null = null;
  let link: ScrollLink | null = null;
  let host: HTMLElement | null = null;
  /** Serializes mode changes: F2 and F3 pressed in the same frame must queue. */
  let queue: Promise<unknown> = Promise.resolve();

  function announce(): void {
    wiring.onMode?.(mode);
  }

  function applyBodyClass(): void {
    const body = document.body;
    body.classList.remove(BODY_CLASS.live, BODY_CLASS.split);
    if (mode !== 'read') body.classList.add(BODY_CLASS[mode]);
  }

  async function enter(next: Exclude<EditMode, 'read'>): Promise<boolean> {
    const path = wiring.path();
    if (path === null) return false;

    // Already editing: switching between F2 and F3 is a decoration toggle and
    // a class swap, never a rebuild. Rebuilding would drop undo history and
    // the cursor, which is the whole reason one component serves both modes.
    if (session !== null) {
      mode = next;
      session.setDecorated(next === 'live');
      applyBodyClass();
      if (next === 'split') {
        const { linkScroll } = await import('./split');
        link ??= linkScroll();
        link.attach(session);
        link.resync();
      } else {
        link?.destroy();
        link = null;
      }
      announce();
      return true;
    }

    // Anchored to the nearest `data-l`, never a pixel offset — the same rule
    // `settings/model.ts` follows across a reflow, and for the same reason:
    // the metrics on either side of this toggle are not the same metrics.
    const line = visibleLine();
    const source = await wiring.readSource();

    const [{ createSession }, { linkScroll }] = await Promise.all([
      import('./session'),
      import('./split'),
    ]);

    host = document.createElement('div');
    host.id = 'editor';
    document.body.append(host);

    const scrollLink = next === 'split' ? linkScroll() : null;

    const created = await createSession({
      host,
      path,
      source,
      decorated: next === 'live',
      line,
      readSource: wiring.readSource,
      ...(wiring.savePastedImage ? { savePastedImage: wiring.savePastedImage } : {}),
      ...(wiring.pickImage ? { pickImage: wiring.pickImage } : {}),
      ...(wiring.onSaved ? { onSaved: wiring.onSaved } : {}),
      ...(wiring.onDirty ? { onDirty: wiring.onDirty } : {}),
      ...(wiring.onError ? { onError: wiring.onError } : {}),
      ...(scrollLink ? { onScroll: (l: number) => scrollLink.onEditorScroll(l) } : {}),
    });

    session = created;
    link = scrollLink;
    scrollLink?.attach(created);

    mode = next;
    applyBodyClass();
    announce();
    return true;
  }

  /**
   * Whether the editor may close. Leaving never writes on its own: with
   * unsaved changes the reader is asked; without, nothing is touched.
   */
  async function mayClose(open: Session): Promise<boolean> {
    if (!open.isDirty()) return true;
    let answer: unknown;
    try {
      answer = await wiring.confirmSave?.();
    } catch {
      // Said out loud: otherwise Escape would just seem to do nothing.
      wiring.onError?.('could not ask about the unsaved changes, so the editor stays open');
      return false;
    }
    if (answer === 'discard') return true;
    // Still dirty after a save that worked: something was typed meanwhile.
    return answer === 'save' && (await open.flush()) && !open.isDirty();
  }

  async function leave(): Promise<boolean> {
    if (session !== null && !(await mayClose(session))) return false;
    teardown();
    return true;
  }

  function teardown(): void {
    if (session === null) {
      mode = 'read';
      applyBodyClass();
      announce();
      return;
    }

    const line = session.topLine();
    wiring.onDirty?.(false);

    link?.destroy();
    link = null;
    session.destroy();
    session = null;
    host?.remove();
    host = null;

    mode = 'read';
    applyBodyClass();

    // Two frames, then restore: the first commits the layout change the class
    // removal caused, the second lets it settle before anchor positions are
    // read against it.
    requestAnimationFrame(() => requestAnimationFrame(() => scrollToLine(line)));
    announce();
  }

  async function external(): Promise<void> {
    const path = wiring.path();
    if (path === null || !wiring.revealInEditor) return;

    const at = session?.cursor() ?? { line: visibleLine() || 1, column: 1 };
    // The other editor reads the file: opening it over a failed save would show stale text.
    if (session !== null && !(await session.flush())) return;
    await wiring.revealInEditor(at.line, at.column);
  }

  /** Queues `job`; one that throws is reported and answers `failed`. */
  function run<T>(job: () => T | Promise<T>, failed: T): Promise<T> {
    const done = queue.then(job).catch((error: unknown) => {
      wiring.onError?.(error instanceof Error ? error.message : 'the editor could not open');
      return failed;
    });
    queue = done;
    return done;
  }

  return {
    mode: () => mode,
    dirty: () => session?.isDirty() ?? false,
    save: () => run(async () => (await session?.flush()) ?? true, false),
    release: () =>
      run<EditMode | null>(async () => {
        const was = mode;
        return (await leave()) ? was : null;
      }, null),
    retarget: (path, source) => run(async () => session?.retarget(path, source), undefined),
    format:(kind) => session?.format(kind),
    insertTable: (cols, rows) => session?.insertTable(cols, rows),

    handleKey(event) {
      const intent = editShortcut(event);
      if (intent === null) return false;

      if (intent === 'save') {
        // Outside an editing mode Ctrl+S is not ours.
        if (session === null) return false;
        event.preventDefault();
        void this.save();
        return true;
      }

      if (intent === 'external') {
        event.preventDefault();
        void run(external, undefined);
        return true;
      }

      // Escape while already reading belongs to whatever else is listening —
      // a settings panel, a search box — so it is not consumed here.
      if (intent === 'read' && mode === 'read') return false;

      event.preventDefault();
      void this.setMode(intent === mode ? 'read' : intent);
      return true;
    },

    setMode(next) {
      return run(() => (next === 'read' ? leave() : enter(next)), false);
    },

    resync() {
      link?.resync();
    },

    destroy() {
      return run(teardown, undefined);
    },
  };
}
