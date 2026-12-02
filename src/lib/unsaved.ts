/**
 * What happens to unsaved text when a tab or the window is asked to go.
 *
 * Here rather than in `app.svelte` so the order of these calls can be tested
 * without a window: every rule below is about what is written, what is
 * deleted, and what must never happen before the reader has answered.
 * Everything it touches is injected. `tests/unit/unsaved.test.ts`.
 *
 * A *temporary note* (`Tab.scratch`) has a file of its own that Marklet made.
 * Flushing the buffer into it is therefore silent; a user's file is only ever
 * written after a Save they chose.
 */
import type { EditController, EditMode } from './edit';
import type { OpenedDocument, UnsavedAnswer, UnsavedKind } from './ipc';
import { activeTab, tabLabel, type Tab, type TabState } from './tabs';

export interface UnsavedDeps {
  tabs(): TabState;
  editor: Pick<EditController, 'mode' | 'dirty' | 'save' | 'release' | 'retarget'>;
  readSource(path: string): Promise<string>;
  saveScratchAs(path: string, open: string[]): Promise<string | null>;
  discardScratch(path: string, onlyIfEmpty: boolean): Promise<boolean>;
  askUnsaved(kind: UnsavedKind, names: string[], scratchPaths: string[]): Promise<UnsavedAnswer>;
  openDocument(path: string): Promise<OpenedDocument>;
  /** The showing note now lives at `opened.path`: tab, document and screen follow together. */
  adopt(from: string, opened: OpenedDocument): Promise<void>;
  /** A note moved with nothing to re-render: only the records follow. */
  retargetRecord(from: string, to: string): void;
  /**
   * Takes a tab off the strip. For the showing one, the editor is destroyed
   * **without writing** and the next document is shown in `resume` mode.
   */
  drop(path: string, resume: EditMode): Promise<void>;
  destroyWindow(): Promise<void>;
  /** The app's one-at-a-time queue for anything that changes what is showing. */
  transition(job: () => Promise<void>): Promise<void>;
  fail(error: unknown): void;
}

export function createUnsaved(deps: UnsavedDeps) {
  /** A second close request while one is waiting on a dialog is the same request. */
  let quitting = false;

  const showing = (): Tab | null => activeTab(deps.tabs());

  /** Writes the editor's buffer out. `false` if text is still only in memory. */
  async function flush(): Promise<boolean> {
    return (await deps.editor.save()) && !deps.editor.dirty();
  }

  /** Zero bytes, and known to be: a file that cannot be read is not empty. */
  async function isEmpty(path: string): Promise<boolean> {
    try {
      return (await deps.readSource(path)) === '';
    } catch {
      return false;
    }
  }

  /** Deletes a note only if Rust agrees it is empty. A failure leaves a stray temp file. */
  async function discardEmpty(path: string): Promise<boolean> {
    try {
      return await deps.discardScratch(path, true);
    } catch {
      return false;
    }
  }

  /** Only the two explicit answers act; a failed or odd one is Cancel. */
  async function ask(
    kind: UnsavedKind,
    names: string[],
    scratchPaths: string[],
  ): Promise<UnsavedAnswer> {
    try {
      const answer = await deps.askUnsaved(kind, names, scratchPaths);
      return answer === 'save' || answer === 'discard' ? answer : 'cancel';
    } catch (error) {
      deps.fail(error);
      return 'cancel';
    }
  }

  const nameOf = (path: string): string => tabLabel({ path, title: '', line: 0 });

  /** Save As for a temporary note. The new path, or `null` when it stayed put. */
  async function saveScratch(path: string): Promise<string | null> {
    const active = showing()?.path === path;
    if (active && !(await flush())) return null;

    let target: string | null;
    try {
      target = await deps.saveScratchAs(
        path,
        deps.tabs().tabs.map((t) => t.path),
      );
    } catch (error) {
      deps.fail(error);
      return null;
    }
    if (target === null) return null;

    // Never open an inactive one: that would move Rust's asset root away from
    // the document being read.
    if (!active) {
      deps.retargetRecord(path, target);
      return target;
    }
    try {
      const opened = await deps.openDocument(target);
      await deps.editor.retarget(opened.path, await deps.readSource(opened.path));
      await deps.adopt(path, opened);
      // The tab is filed under the path Rust opened it as.
      return opened.path;
    } catch (error) {
      // The note has moved all the same: later saves must not go to the old path.
      deps.fail(error);
      await deps.editor.retarget(target);
      deps.retargetRecord(path, target);
    }
    return target;
  }

  async function closeTab(path: string): Promise<void> {
    const tab = deps.tabs().tabs.find((t) => t.path === path);
    if (tab === undefined) return;
    const active = showing()?.path === path;

    if (!tab.scratch) {
      // Only the showing tab has a buffer, and the editor asks about it itself.
      const resume = active ? await deps.editor.release() : 'read';
      if (resume !== null) await deps.drop(path, resume);
      return;
    }

    const resume = active ? deps.editor.mode() : 'read';
    if (active && !(await flush())) return;
    if ((await isEmpty(path)) && (await discardEmpty(path))) {
      await deps.drop(path, resume);
      return;
    }

    // On Don't save, `ask_unsaved` has already deleted the note: the webview
    // has no way to delete text without that prompt.
    const answer = await ask('tab', [nameOf(path)], [path]);
    if (answer === 'discard') await deps.drop(path, resume);
    else if (answer === 'save') {
      const saved = await saveScratch(path);
      // Now an ordinary tab, closed like one.
      if (saved !== null) await closeTab(saved);
    }
  }

  /**
   * Everything a closing window has to settle. `true` once nothing unsaved is
   * left that the reader has not decided about.
   */
  async function releaseWindow(): Promise<boolean> {
    // Into its own temp file, so the empty check reads what was typed.
    if (showing()?.scratch && !(await flush())) return false;
    const active = showing();
    // A user's file is not written before the prompt.
    const unsaved = active && !active.scratch && deps.editor.dirty() ? active.path : null;

    const empty: string[] = [];
    const written: string[] = [];
    for (const tab of deps.tabs().tabs) {
      if (tab.scratch) ((await isEmpty(tab.path)) ? empty : written).push(tab.path);
    }

    let discarded: string[] = [];
    const names = [...(unsaved === null ? [] : [unsaved]), ...written].map(nameOf);
    if (names.length > 0) {
      const answer = await ask('window', names, written);
      if (answer === 'cancel') return false;
      if (answer === 'discard') discarded = written;
      else {
        if (unsaved !== null && !(await flush())) return false;
        for (const path of written) {
          if ((await saveScratch(path)) === null) return false;
        }
      }
    }

    const gone = [...discarded];
    for (const path of empty) if (await discardEmpty(path)) gone.push(path);
    // Their files are deleted, so their tabs go too: an update that then fails
    // to install leaves this window open.
    for (const path of gone) await deps.drop(path, 'read');
    return true;
  }

  /** Runs `job` on the transition queue, unless a window prompt is already up. */
  async function exclusively(job: () => Promise<boolean>): Promise<boolean> {
    if (quitting) return false;
    quitting = true;
    let done = false;
    try {
      await deps.transition(async () => {
        done = await job();
      });
    } finally {
      quitting = false;
    }
    return done;
  }

  return {
    /** Neither of these two queues itself: the caller runs them inside a transition. */
    saveScratch,
    closeTab,
    async closeWindow(): Promise<void> {
      await exclusively(async () => {
        if (!(await releaseWindow())) return false;
        await deps.destroyWindow();
        return true;
      });
    },
    /** The prompt without the closing, for an update about to restart the app. */
    beforeQuit: (): Promise<boolean> => exclusively(releaseWindow),
  };
}
