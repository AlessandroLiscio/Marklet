// @vitest-environment happy-dom
/**
 * A temporary note that was just saved somewhere real: the editor stays open,
 * and from here on it writes to the new file.
 *
 * Moving the note renames its images, so the text on disk can differ from the
 * buffer. The editor takes that difference in without losing the cursor, the
 * undo history or anything typed since the save.
 */
import { beforeEach, describe, expect, it, vi } from 'vitest';

const spliceRange = vi.fn(async (..._args: unknown[]) => ({ len: 0 }));

vi.mock('../../src/lib/ipc', () => ({
  spliceRange,
  isIpcError: (value: unknown) => typeof value === 'object' && value !== null && 'kind' in value,
}));

const { createSession } = await import('../../src/lib/edit/session');

const before = 'one ![a](assets/untitled-1-1.png) two\n';
const after = 'one ![a](assets/kept-1.png) two\n';

async function note(source = before, readSource = async () => source) {
  const dirty: boolean[] = [];
  const errors: string[] = [];
  const session = await createSession({
    host: document.createElement('div'),
    path: '/tmp/s/Untitled-1.md',
    source,
    decorated: false,
    readSource,
    onDirty: (d) => dirty.push(d),
    onError: (m) => errors.push(m),
  });
  const insert = (at: number, text: string) =>
    session.view.dispatch({ changes: { from: at, insert: text }, userEvent: 'input.type' });
  return { session, insert, dirty, errors };
}

beforeEach(() => {
  // Braces matter: a function returned from here would be run as the cleanup.
  spliceRange.mockReset().mockResolvedValue({ len: 0 });
});

describe('flush', () => {
  it('answers true when the write landed', async () => {
    const { session, insert } = await note();
    insert(0, 'x');

    expect(await session.flush()).toBe(true);
    expect(session.isDirty()).toBe(false);
  });

  it('answers false and stays dirty when it did not', async () => {
    spliceRange.mockRejectedValue({ kind: 'io', message: 'disk full' });
    const { session, insert, errors } = await note();
    insert(0, 'x');

    expect(await session.flush()).toBe(false);
    expect(session.isDirty()).toBe(true);
    expect(errors).toEqual(['disk full']);
  });

  it('survives a conflict it cannot re-read, and can be asked again', async () => {
    spliceRange.mockRejectedValueOnce({ kind: 'conflict', message: 'changed' });
    const { session, insert } = await note(before, async () => {
      throw new Error('gone');
    });
    insert(0, 'x');

    expect(await session.flush()).toBe(false);
    expect(await session.flush()).toBe(true);
  });
});

describe('retarget', () => {
  it('takes the rewritten links, stays clean and writes to the new path', async () => {
    const { session, insert } = await note();

    await session.retarget('/docs/kept.md', after);
    expect(session.text()).toBe(after);
    expect(session.isDirty()).toBe(false);

    insert(0, 'x');
    await session.flush();
    const [path, , , replacement, expectedLen] = spliceRange.mock.calls.at(-1)!;
    expect([path, replacement, expectedLen]).toEqual(['/docs/kept.md', 'x', after.length]);
  });

  it('keeps the cursor and an undo that does not bring the old link back', async () => {
    const { session, insert } = await note();
    const { undo } = await import('@codemirror/commands');
    insert(0, 'x ');
    await session.flush();
    session.view.dispatch({ selection: { anchor: 1 } });

    await session.retarget('/docs/kept.md', `x ${after}`);

    expect(session.view.state.selection.main.head).toBe(1);
    undo(session.view);
    expect(session.text()).toBe(after);
  });

  it('keeps what was typed while the note was moving', async () => {
    const { session, insert } = await note();
    insert(0, 'late ');

    await session.retarget('/docs/kept.md', after);

    expect(session.text()).toBe(`late ${after}`);
    expect(session.isDirty()).toBe(true);
  });

  it('with no new source, moves the path and keeps the buffer', async () => {
    const { session, insert } = await note();

    await session.retarget('/docs/kept.md');
    insert(0, 'x');
    await session.flush();

    expect(spliceRange.mock.calls.at(-1)![0]).toBe('/docs/kept.md');
    expect(session.text()).toBe(`x${before}`);
  });
});
