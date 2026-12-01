// @vitest-environment happy-dom
/**
 * Leaving the editor with unsaved text.
 *
 * The defect these pin: `confirmSave` was `window.confirm`, which the Tauri
 * dialog plugin replaces with an async function. A Promise is truthy, so every
 * answer — Cancel included — saved the buffer without a word.
 */
import { afterEach, describe, expect, it, vi } from 'vitest';

const buffer = { dirty: true, saves: true };

const session = {
  view: {},
  cm: {},
  text: () => 'typed',
  topLine: () => 1,
  goToLine: vi.fn(),
  cursor: () => ({ line: 1, column: 1 }),
  setDecorated: vi.fn(),
  flush: vi.fn(async () => {
    if (buffer.saves) buffer.dirty = false;
    return buffer.saves;
  }),
  retarget: vi.fn(async () => {}),
  isDirty: () => buffer.dirty,
  destroy: vi.fn(),
};

vi.mock('../../src/lib/edit/session', () => ({ createSession: async () => session }));
vi.mock('../../src/lib/edit/split', () => ({
  linkScroll: () => ({ onEditorScroll: vi.fn(), attach: vi.fn(), resync: vi.fn(), destroy: vi.fn() }),
}));

import { createEditController, type EditWiring } from '../../src/lib/edit';

async function editing(wiring: Partial<EditWiring> = {}) {
  const docRoot = document.createElement('article');
  document.body.append(docRoot);
  const edit = createEditController({
    docRoot,
    path: () => '/vault/note.md',
    readSource: async () => '# Note\n',
    ...wiring,
  });
  await edit.setMode('live');
  return edit;
}

function expectStillEditing(edit: Awaited<ReturnType<typeof editing>>): void {
  expect(edit.mode()).toBe('live');
  expect(document.body.classList.contains('marklet-mode-live')).toBe(true);
  expect(session.destroy).not.toHaveBeenCalled();
}

afterEach(() => {
  buffer.dirty = true;
  buffer.saves = true;
  session.flush.mockClear();
  session.destroy.mockClear();
  document.body.replaceChildren();
  document.body.className = '';
});

describe('leaving the editor with unsaved changes', () => {
  it('an async Cancel keeps the editor and writes nothing', async () => {
    const edit = await editing({ confirmSave: async () => 'cancel' });

    expect(await edit.setMode('read')).toBe(false);

    expect(session.flush).not.toHaveBeenCalled();
    expectStillEditing(edit);
  });

  it('Save writes once and leaves', async () => {
    const edit = await editing({ confirmSave: async () => 'save' });

    expect(await edit.setMode('read')).toBe(true);

    expect(session.flush).toHaveBeenCalledTimes(1);
    expect(edit.mode()).toBe('read');
    expect(session.destroy).toHaveBeenCalledTimes(1);
  });

  it('a failed save keeps the buffer', async () => {
    buffer.saves = false;
    const edit = await editing({ confirmSave: async () => 'save' });

    expect(await edit.setMode('read')).toBe(false);

    expectStillEditing(edit);
  });

  it('text typed while the save was in flight keeps the editor', async () => {
    const edit = await editing({ confirmSave: async () => 'save' });
    session.flush.mockImplementationOnce(async () => true);

    expect(await edit.setMode('read')).toBe(false);

    expectStillEditing(edit);
  });

  it('Don’t save leaves without ever flushing', async () => {
    const edit = await editing({ confirmSave: async () => 'discard' });

    expect(await edit.setMode('read')).toBe(true);

    expect(session.flush).not.toHaveBeenCalled();
    expect(edit.mode()).toBe('read');
  });

  it.each([
    ['no wiring', undefined],
    ['a rejected dialog', async () => Promise.reject(new Error('no dialog'))],
    ['an unknown answer', (async () => true) as unknown as EditWiring['confirmSave']],
  ])('treats %s as Cancel', async (_name, confirmSave) => {
    const edit = await editing(confirmSave ? { confirmSave } : {});

    expect(await edit.setMode('read')).toBe(false);

    expect(session.flush).not.toHaveBeenCalled();
    expectStillEditing(edit);
  });

  it('destroy never asks and never writes', async () => {
    const confirmSave = vi.fn(async () => 'save' as const);
    const edit = await editing({ confirmSave });

    await edit.destroy();

    expect(confirmSave).not.toHaveBeenCalled();
    expect(session.flush).not.toHaveBeenCalled();
    expect(session.destroy).toHaveBeenCalledTimes(1);
    expect(edit.mode()).toBe('read');
  });

  it('release says which mode it left, so the next document can resume it', async () => {
    const edit = await editing({ confirmSave: async () => 'discard' });

    expect(await edit.release()).toBe('live');
    expect(await edit.release()).toBe('read');
  });

  it('release answers null when the reader cancels', async () => {
    const edit = await editing({ confirmSave: async () => 'cancel' });

    expect(await edit.release()).toBeNull();
    expectStillEditing(edit);
  });

  it('save answers false when the write failed', async () => {
    buffer.saves = false;
    const edit = await editing();

    expect(await edit.save()).toBe(false);
  });
});
