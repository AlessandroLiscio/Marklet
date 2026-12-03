/**
 * The app shell's wiring, mounted for real: what runs, and in what order, when
 * something other than the reader's own Save would take the editor away.
 *
 * Order is the whole point. `open_document` moves Rust's asset root to the new
 * file's folder, so a save of the old file that runs after it is refused and
 * the buffer used to be thrown away with it.
 */
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { flushSync, mount, unmount } from 'svelte';
import type { OpenedDocument } from '../../src/lib/ipc';

const h = vi.hoisted(() => {
  const log: string[] = [];
  const handlers = new Map<string, (event: { payload?: unknown }) => unknown>();
  const files = new Map<string, string>();
  const buffer = { dirty: false };
  return {
    log,
    handlers,
    files,
    buffer,
    answer: 'cancel' as 'save' | 'discard' | 'cancel',
    saveAs: null as string | null,
    /** What the boot script put on screen, per launch: `doc.ts` outlives a test. */
    boot: null as unknown,
  };
});

vi.mock('../../src/lib/doc', async (original) => ({
  ...(await original<typeof import('../../src/lib/doc')>()),
  currentDocument: () => h.boot,
}));

function opened(path: string): OpenedDocument {
  const name = path.split('/').pop() ?? path;
  return {
    path,
    rel: null,
    title: name,
    html: `<p data-l="1">${name}</p>`,
    outline: [],
    line_map: [],
    links: [],
    frontmatter: null,
    encoding: 'utf8',
    scratch: path.startsWith('/tmp/marklet-scratch/'),
  };
}

vi.mock('@tauri-apps/api/event', () => ({
  listen: async (name: string, fn: (event: { payload?: unknown }) => unknown) => {
    h.handlers.set(name, fn);
    h.log.push(`listen:${name}`);
    return () => {};
  },
}));

vi.mock('../../src/lib/rich', () => ({ enrich: async () => {} }));

vi.mock('../../src/lib/edit/session', () => ({
  createSession: async (options: { path: string }) => {
    let path = options.path;
    h.log.push(`edit:${path}`);
    return {
      topLine: () => 1,
      cursor: () => ({ line: 1, column: 1 }),
      setDecorated: () => {},
      format: () => {},
      insertTable: () => {},
      flush: async () => {
        h.log.push(`flush:${path}`);
        h.buffer.dirty = false;
        return true;
      },
      retarget: async (next: string) => {
        path = next;
        h.log.push(`retarget:${next}`);
      },
      isDirty: () => h.buffer.dirty,
      destroy: () => h.log.push(`destroy:${path}`),
    };
  },
}));

vi.mock('../../src/lib/edit/split', () => ({
  linkScroll: () => ({ onEditorScroll() {}, attach() {}, resync() {}, destroy() {} }),
}));

vi.mock('../../src/lib/ipc', () => ({
  isIpcError: () => false,
  openDocument: async (path: string) => {
    h.log.push(`open:${path}`);
    return opened(path);
  },
  openNote: async (rel: string) => {
    h.log.push(`openNote:${rel}`);
    return opened(`/vault/${rel}`);
  },
  readSource: async (path: string) => h.files.get(path) ?? '# text\n',
  newScratch: async () => {
    h.log.push('new_scratch');
    h.files.set('/tmp/marklet-scratch/Untitled-1.md', '');
    return '/tmp/marklet-scratch/Untitled-1.md';
  },
  newNoteDialog: async () => null,
  saveScratchAs: async (path: string, open: string[]) => {
    h.log.push(`save_as:${path}:${open.length}`);
    return h.saveAs;
  },
  discardScratch: async (path: string) => {
    h.log.push(`discard:${path}`);
    return true;
  },
  askUnsaved: async (kind: string, names: string[]) => {
    h.log.push(`ask:${kind}:${names.join(',')}`);
    return h.answer;
  },
  setCloseGuard: async (on: boolean) => {
    h.log.push(`guard:${on}`);
  },
  closeWindow: async () => {
    h.log.push('close_window');
  },
  pickFile: async () => '/b/y.md',
  pickFolder: async () => '/b',
  pickSave: async () => null,
  pickImage: async () => null,
  revealInEditor: async () => {
    h.log.push('reveal');
    return 'editor';
  },
  savePastedImage: async () => '',
  spliceRange: async () => ({ len: 0 }),
  exportHtml: async () => ({ path: '', skipped_images: 0 }),
  exportPdf: async () => '',
  indexVault: async () => ({}),
  openExternal: async () => '',
  readSettings: () => new Promise(() => {}),
  writeSettings: async () => {},
  checkUpdate: async () => null,
  installUpdate: async () => {},
}));

const { default: App } = await import('../../src/app.svelte');
const { setDocument } = await import('../../src/lib/doc');

let app: ReturnType<typeof mount> | null = null;
let target: HTMLElement;

/** Lets every queued promise and dynamic import run. */
async function settle(): Promise<void> {
  for (let i = 0; i < 20; i += 1) await new Promise((resolve) => setTimeout(resolve, 0));
  flushSync();
}

function press(key: string, init: KeyboardEventInit = {}): void {
  window.dispatchEvent(new KeyboardEvent('keydown', { key, cancelable: true, ...init }));
}

async function launch(path: string | null): Promise<void> {
  const article = document.createElement('article');
  article.id = 'doc';
  target = document.createElement('div');
  document.body.append(article, target);
  h.boot = path === null ? null : opened(path);
  if (path !== null) setDocument(article, opened(path));
  app = mount(App, { target });
  await settle();
}

/** Opens the editor on the current document and types something. */
async function type(): Promise<void> {
  press('F3');
  await settle();
  h.buffer.dirty = true;
  h.log.length = 0;
}

const tabs = () => [...target.querySelectorAll('.tabbar .label')].map((b) => b.textContent?.trim());

function button(text: string): HTMLButtonElement {
  const found = [...target.querySelectorAll('button')].find((b) => b.textContent?.trim() === text);
  if (!found) throw new Error(`no button “${text}”`);
  return found;
}

beforeEach(() => {
  h.log.length = 0;
  h.handlers.clear();
  h.files.clear();
  h.buffer.dirty = false;
  h.answer = 'cancel';
  h.saveAs = null;
  window.matchMedia ??= ((q: string) => ({ matches: false, media: q })) as typeof window.matchMedia;
  // What the Tauri dialog plugin does to it: a Promise, which is truthy.
  window.confirm = (async () => false) as unknown as typeof window.confirm;
});

afterEach(async () => {
  if (app) await unmount(app);
  app = null;
  document.body.replaceChildren();
  document.body.className = '';
});

describe('the app shell with unsaved text', () => {
  it('switching to a file in another folder saves before the asset root moves', async () => {
    await launch('/a/x.md');
    await type();
    h.answer = 'save';

    await h.handlers.get('open-file')?.({ payload: '/b/y.md' });
    await settle();

    const saved = h.log.indexOf('flush:/a/x.md');
    const moved = h.log.indexOf('open:/b/y.md');
    expect(saved).toBeGreaterThan(-1);
    expect(moved).toBeGreaterThan(saved);
    // The editor follows onto the new document.
    expect(h.log).toContain('edit:/b/y.md');
  });

  it('Cancel keeps the editor on the old file and never opens the new one', async () => {
    await launch('/a/x.md');
    await type();

    await h.handlers.get('open-file')?.({ payload: '/b/y.md' });
    await settle();

    expect(h.log).toEqual(['ask:tab:x.md']);
    expect(document.body.classList.contains('marklet-mode-split')).toBe(true);
  });

  it('a cancelled switch never moves the vault either', async () => {
    await launch('/a/x.md');
    await type();

    await h.handlers.get('open-folder')?.({ payload: '/b' });
    await settle();

    expect(target.querySelector('.sidebar')).toBeNull();
  });

  it('Ctrl+N opens a temporary note in split view and arms the close guard', async () => {
    await launch(null);
    expect(h.log).toContain('listen:close-requested');
    expect(h.log.indexOf('guard:false')).toBeGreaterThan(h.log.indexOf('listen:close-requested'));

    press('n', { ctrlKey: true });
    await settle();

    expect(h.log).toContain('new_scratch');
    expect(document.body.classList.contains('marklet-mode-split')).toBe(true);
    expect(h.log).toContain('guard:true');
  });

  it('the start screen New file button opens a temporary note', async () => {
    await launch(null);

    button('New file…').click();
    await settle();

    expect(h.log).toContain('new_scratch');
    expect(h.log).toContain('edit:/tmp/marklet-scratch/Untitled-1.md');
  });

  it('shows a lit Save button for a clean temporary note in read mode, and saving moves the tab', async () => {
    await launch('/a/x.md');
    press('n', { ctrlKey: true });
    await settle();
    press('Escape');
    await settle();
    const save = button('Save');
    expect(save.classList.contains('on')).toBe(true);

    h.saveAs = '/b/kept.md';
    press('s', { ctrlKey: true });
    await settle();

    expect(h.log).toContain('save_as:/tmp/marklet-scratch/Untitled-1.md:2');
    expect(h.log).toContain('open:/b/kept.md');
    expect(tabs()).toEqual(['x.md', 'kept.md']);
  });

  it('F4 on a temporary note is refused with a notice', async () => {
    await launch(null);
    press('n', { ctrlKey: true });
    await settle();

    press('F4');
    await settle();

    expect(h.log).not.toContain('reveal');
    expect(target.textContent).toContain('Save the note first to open it in your editor');
  });

  it('Escape is ignored while a switch is waiting on its prompt', async () => {
    await launch('/a/x.md');
    await type();
    h.answer = 'discard';

    const switching = h.handlers.get('open-file')?.({ payload: '/b/y.md' });
    press('Escape');
    await switching;
    await settle();

    // Still editing: the editor followed the switch, and Escape did not close it.
    expect(document.body.classList.contains('marklet-mode-split')).toBe(true);
  });

  it('a close request with unsaved text asks before the window goes', async () => {
    await launch('/a/x.md');
    await type();

    await h.handlers.get('close-requested')?.({});
    await settle();
    expect(h.log).toEqual(['ask:window:x.md']);

    h.log.length = 0;
    h.answer = 'discard';
    await h.handlers.get('close-requested')?.({});
    await settle();
    expect(h.log).toContain('close_window');
    expect(h.log).not.toContain('flush:/a/x.md');
  });

  it('Ctrl+W on unsaved text asks, and Cancel keeps the tab and the editor', async () => {
    await launch('/a/x.md');
    await type();

    press('w', { ctrlKey: true });
    await settle();

    expect(h.log).toEqual(['ask:tab:x.md']);
    expect(document.body.classList.contains('marklet-mode-split')).toBe(true);
  });
});
