/**
 * What happens to unsaved text when a tab or the window is asked to go.
 *
 * Against a fake world rather than a mounted app: the questions here are which
 * calls happen, in which order, and which never do.
 */
import { describe, expect, it, vi } from 'vitest';

import { activateTab, closeTab as removeTab, EMPTY, indexOfPath, openTab, retargetTab, type TabState } from '../../src/lib/tabs';
import { createUnsaved, type UnsavedDeps } from '../../src/lib/unsaved';
import type { OpenedDocument } from '../../src/lib/ipc';

const one = '/tmp/s/Untitled-1.md';
const two = '/tmp/s/Untitled-2.md';
const normal = '/docs/x.md';

interface World {
  /** Tab paths in strip order; anything under `/tmp/s/` is a temporary note. */
  open: string[];
  active: string;
  /** Contents on disk. A path with no entry cannot be read. */
  disk?: Record<string, string>;
  dirty?: boolean;
  saveFails?: boolean;
  answer?: unknown;
  /** What each Save As dialog answers, in turn. `null` is Cancel. */
  targets?: Array<string | null>;
}

function world(w: World) {
  const log: string[] = [];
  const disk: Record<string, string> = { ...w.disk };
  let dirty = w.dirty ?? false;
  const targets = [...(w.targets ?? [])];

  let state: TabState = w.open.reduce(
    (s, path) => openTab(s, { path, title: path, line: 0, scratch: path.startsWith('/tmp/s/') }),
    EMPTY,
  );
  state = activateTab(state, indexOfPath(state, w.active));

  const deps: UnsavedDeps = {
    tabs: () => state,
    editor: {
      mode: () => 'split',
      dirty: () => dirty,
      save: async () => {
        if (!dirty) return true;
        log.push(`flush:${state.tabs[state.active]?.path}`);
        if (w.saveFails) return false;
        dirty = false;
        return true;
      },
      release: async () => {
        log.push('release');
        return dirty && w.answer !== 'save' && w.answer !== 'discard' ? null : 'split';
      },
      retarget: async (path) => void log.push(`retarget:${path}`),
    },
    readSource: async (path) => {
      const text = disk[path];
      if (text === undefined) throw new Error('not found');
      return text;
    },
    saveScratchAs: async (path, open) => {
      log.push(`save_as:${path}:${open.join('|')}`);
      return targets.shift() ?? null;
    },
    discardScratch: vi.fn(async (path: string) => {
      log.push(`discard:${path}`);
      return disk[path] === '';
    }),
    askUnsaved: async (kind, names, paths) => {
      log.push(`ask:${kind}:${names.join(',')}:${paths.join(',')}`);
      return (w.answer ?? 'cancel') as 'cancel';
    },
    openDocument: async (path) => {
      log.push(`open:${path}`);
      return { path } as OpenedDocument;
    },
    adopt: async (from, opened) => {
      log.push(`adopt:${opened.path}`);
      state = retargetTab(state, from, { path: opened.path, title: opened.path });
    },
    retargetRecord: (from, to) => {
      log.push(`record:${to}`);
      state = retargetTab(state, from, { path: to, title: to });
    },
    drop: async (path) => {
      log.push(`drop:${path}`);
      state = removeTab(state, indexOfPath(state, path));
    },
    destroyWindow: async () => void log.push('destroy_window'),
    transition: (job) => job(),
    fail: (error) => log.push(`fail:${(error as Error).message}`),
  };

  return {
    log,
    deps,
    flows: createUnsaved(deps),
    paths: () => state.tabs.map((t) => t.path),
    had: (prefix: string) => log.some((line) => line.startsWith(prefix)),
  };
}

describe('closeTab', () => {
  it('closes an empty temporary note without asking and discards it', async () => {
    const t = world({ open: [normal, one], active: one, disk: { [one]: '' } });
    await t.flows.closeTab(one);

    expect(t.had('ask:')).toBe(false);
    expect(t.log).toContain(`discard:${one}`);
    expect(t.paths()).toEqual([normal]);
  });

  it('flushes an active temporary note into its own file before judging it empty', async () => {
    const t = world({ open: [one], active: one, disk: { [one]: 'text' }, dirty: true });
    await t.flows.closeTab(one);

    expect(t.log.slice(0, 2)).toEqual([`flush:${one}`, `ask:tab:Untitled-1.md:${one}`]);
  });

  it('keeps the tab when that flush fails, without asking', async () => {
    const t = world({ open: [one], active: one, disk: { [one]: '' }, dirty: true, saveFails: true });
    await t.flows.closeTab(one);

    expect(t.had('ask:')).toBe(false);
    expect(t.had('discard:')).toBe(false);
    expect(t.paths()).toEqual([one]);
  });

  it('counts whitespace as text', async () => {
    const t = world({ open: [one], active: one, disk: { [one]: ' \n' } });
    await t.flows.closeTab(one);

    expect(t.had('ask:')).toBe(true);
    expect(t.paths()).toEqual([one]);
  });

  it('counts a note it cannot read as not empty', async () => {
    const t = world({ open: [one], active: one });
    await t.flows.closeTab(one);

    expect(t.had('ask:')).toBe(true);
    expect(t.had('discard:')).toBe(false);
    expect(t.paths()).toEqual([one]);
  });

  it('keeps the tab when Save As is cancelled', async () => {
    const t = world({ open: [one], active: one, disk: { [one]: 'text' }, answer: 'save', targets: [null] });
    await t.flows.closeTab(one);

    expect(t.paths()).toEqual([one]);
    expect(t.had('drop:')).toBe(false);
  });

  it('Save moves the note, then closes the tab it became', async () => {
    const t = world({ open: [normal, one], active: one, disk: { [one]: 'text', '/docs/kept.md': 'text' }, answer: 'save', targets: ['/docs/kept.md'] });
    await t.flows.closeTab(one);

    expect(t.log).toContain('adopt:/docs/kept.md');
    expect(t.log.at(-1)).toBe('drop:/docs/kept.md');
    expect(t.paths()).toEqual([normal]);
  });

  it('Don’t save drops the tab and leaves the deleting to the prompt', async () => {
    const t = world({ open: [one], active: one, disk: { [one]: 'text' }, answer: 'discard' });
    await t.flows.closeTab(one);

    expect(t.had('discard:')).toBe(false);
    expect(t.had('release')).toBe(false);
    expect(t.paths()).toEqual([]);
  });

  it.each([['an unknown answer', true], ['Cancel', 'cancel']])('treats %s as Cancel', async (_n, answer) => {
    const t = world({ open: [one], active: one, disk: { [one]: 'text' }, answer });
    await t.flows.closeTab(one);

    expect(t.paths()).toEqual([one]);
  });

  it('treats a rejected dialog as Cancel', async () => {
    const t = world({ open: [one], active: one, disk: { [one]: 'text' } });
    t.deps.askUnsaved = async () => {
      throw new Error('no dialog');
    };
    await createUnsaved(t.deps).closeTab(one);

    expect(t.paths()).toEqual([one]);
    expect(t.log).toContain('fail:no dialog');
  });

  it('leaves a normal file to the editor’s own prompt, and keeps it on Cancel', async () => {
    const t = world({ open: [normal], active: normal, dirty: true });
    await t.flows.closeTab(normal);

    expect(t.log).toEqual(['release']);
    expect(t.paths()).toEqual([normal]);
  });

  it('closes an inactive tab without touching the editor', async () => {
    const t = world({ open: [normal, '/docs/y.md'], active: normal, dirty: true });
    await t.flows.closeTab('/docs/y.md');

    expect(t.log).toEqual(['drop:/docs/y.md']);
  });
});

describe('saveScratch', () => {
  it('moves the active note: Save As, then open, retarget and adopt', async () => {
    const t = world({ open: [normal, one], active: one, disk: { [one]: 'text', '/docs/kept.md': 'text' }, dirty: true, targets: ['/docs/kept.md'] });

    expect(await t.flows.saveScratch(one)).toBe('/docs/kept.md');

    expect(t.log).toEqual([
      `flush:${one}`,
      `save_as:${one}:${normal}|${one}`,
      'open:/docs/kept.md',
      'retarget:/docs/kept.md',
      'adopt:/docs/kept.md',
    ]);
  });

  it('never opens the document of an inactive note it saves', async () => {
    const t = world({ open: [one, normal], active: normal, disk: { [one]: 'text' }, targets: ['/docs/kept.md'] });
    await t.flows.saveScratch(one);

    expect(t.had('open:')).toBe(false);
    expect(t.had('retarget:')).toBe(false);
    expect(t.paths()).toContain('/docs/kept.md');
  });

  it('still follows the moved note when it cannot be read back', async () => {
    const t = world({ open: [one], active: one, targets: ['/docs/kept.md'] });
    await t.flows.saveScratch(one);

    expect(t.log).toContain('retarget:/docs/kept.md');
    expect(t.paths()).toEqual(['/docs/kept.md']);
    expect(t.had('fail:')).toBe(true);
  });
});

describe('closeWindow', () => {
  it('with nothing unsaved, discards empty notes and closes without asking', async () => {
    const t = world({ open: [one, normal], active: normal, disk: { [one]: '' } });
    await t.flows.closeWindow();

    expect(t.had('ask:')).toBe(false);
    expect(t.log).toContain(`discard:${one}`);
    expect(t.log.at(-1)).toBe('destroy_window');
  });

  it('asks before writing a dirty normal file, and Cancel writes nothing', async () => {
    const t = world({ open: [one, normal], active: normal, disk: { [one]: '' }, dirty: true });
    await t.flows.closeWindow();

    expect(t.log).toEqual(['ask:window:x.md:']);
  });

  it('counts an inactive note with text', async () => {
    const t = world({ open: [one, normal], active: normal, disk: { [one]: 'text' } });
    await t.flows.closeWindow();

    expect(t.log).toEqual([`ask:window:Untitled-1.md:${one}`]);
  });

  it('Discard writes no user file and closes', async () => {
    const t = world({ open: [one, normal], active: normal, disk: { [one]: 'text' }, dirty: true, answer: 'discard' });
    await t.flows.closeWindow();

    expect(t.had('flush:')).toBe(false);
    expect(t.had('save_as:')).toBe(false);
    expect(t.had('discard:')).toBe(false);
    expect(t.log.at(-1)).toBe('destroy_window');
  });

  it('Save all saves the normal file first, then each note in tab order', async () => {
    const t = world({
      open: [one, two, normal], active: normal, disk: { [one]: 'a', [two]: 'b' }, dirty: true,
      answer: 'save', targets: ['/docs/1.md', '/docs/2.md'],
    });
    await t.flows.closeWindow();

    const writes = t.log.filter((l) => /^(flush|save_as|destroy_window)/.test(l)).map((l) => l.split(':').slice(0, 2).join(':'));
    expect(writes).toEqual([`flush:${normal}`, `save_as:${one}`, `save_as:${two}`, 'destroy_window']);
  });

  it('stops at a cancelled second Save As, keeping the first saved and the window open', async () => {
    const t = world({
      open: [one, two], active: one, disk: { [one]: 'a', [two]: 'b', '/docs/1.md': 'a' },
      answer: 'save', targets: ['/docs/1.md', null],
    });
    await t.flows.closeWindow();

    expect(t.paths()).toEqual(['/docs/1.md', two]);
    expect(t.had('destroy_window')).toBe(false);
    expect(t.had('discard:')).toBe(false);
  });

  it('stops when writing the normal file fails', async () => {
    const t = world({ open: [one, normal], active: normal, disk: { [one]: 'a' }, dirty: true, saveFails: true, answer: 'save' });
    await t.flows.closeWindow();

    expect(t.had('save_as:')).toBe(false);
    expect(t.had('destroy_window')).toBe(false);
  });

  it('aborts when the active note cannot be flushed', async () => {
    const t = world({ open: [one], active: one, disk: { [one]: '' }, dirty: true, saveFails: true });
    await t.flows.closeWindow();

    expect(t.log).toEqual([`flush:${one}`]);
  });

  it('ignores a second close request while one is running', async () => {
    const t = world({ open: [normal], active: normal, dirty: true });
    await Promise.all([t.flows.closeWindow(), t.flows.closeWindow()]);

    expect(t.log).toEqual(['ask:window:x.md:']);
    // And answers the next one once the first is over.
    await t.flows.closeWindow();
    expect(t.log).toHaveLength(2);
  });

  it('beforeQuit prompts like a close but leaves the window alone', async () => {
    const t = world({ open: [one], active: one, disk: { [one]: 'a' }, answer: 'discard' });

    expect(await t.flows.beforeQuit()).toBe(true);
    // The prompt deleted the note: its tab must not outlive it if the install fails.
    expect(t.paths()).toEqual([]);
    expect(t.had('destroy_window')).toBe(false);
  });

  it('beforeQuit answers false on Cancel', async () => {
    const t = world({ open: [normal], active: normal, dirty: true });

    expect(await t.flows.beforeQuit()).toBe(false);
  });
});
