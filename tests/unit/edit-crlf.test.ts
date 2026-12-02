// @vitest-environment happy-dom
/**
 * Saving a CRLF file keeps it CRLF.
 *
 * CodeMirror holds the text with `\n` line breaks whatever the file used, so the
 * save has to turn the buffer back into the file's own endings before it works
 * out the range. Otherwise the diff against the CRLF baseline covers nearly the
 * whole file and the save rewrites it to LF.
 */
import { beforeEach, describe, expect, it, vi } from 'vitest';

const spliceRange = vi.fn(async (..._args: unknown[]) => ({ len: 0 }));

vi.mock('../../src/lib/ipc', () => ({
  spliceRange,
  isIpcError: (value: unknown) => typeof value === 'object' && value !== null && 'kind' in value,
}));

const { createSession } = await import('../../src/lib/edit/session');

async function open(source: string) {
  const session = await createSession({
    host: document.createElement('div'),
    path: '/x.md',
    source,
    decorated: false,
    readSource: async () => source,
  });
  const insert = (at: number, text: string) =>
    session.view.dispatch({ changes: { from: at, insert: text }, userEvent: 'input.type' });
  return { session, insert };
}

beforeEach(() => {
  spliceRange.mockReset().mockResolvedValue({ len: 0 });
});

describe('saving a CRLF file', () => {
  const file = 'one\r\ntwo\r\nthree\r\nfour\r\n';

  it('splices only the typed character', async () => {
    const { session, insert } = await open(file);
    insert(session.view.state.doc.line(4).from, 'X');
    await session.flush();
    expect(spliceRange).toHaveBeenCalledTimes(1);
    expect(spliceRange).toHaveBeenCalledWith('/x.md', 17, 17, 'X', 23);
  });

  it('writes nothing for a clean buffer', async () => {
    const { session } = await open(file);
    await session.flush();
    expect(spliceRange).not.toHaveBeenCalled();
  });

  it('inserts a CRLF for Enter in the middle of a line', async () => {
    const { session, insert } = await open('one\r\ntwo\r\n');
    insert(session.view.state.doc.line(2).from + 1, '\n');
    await session.flush();
    expect(spliceRange).toHaveBeenCalledWith('/x.md', 6, 6, '\r\n', 10);
  });

  it('measures the second save from the length the first one returned', async () => {
    spliceRange.mockResolvedValueOnce({ len: 24 }).mockResolvedValueOnce({ len: 25 });
    const { session, insert } = await open(file);
    insert(0, 'X');
    await session.flush();
    insert(0, 'Y');
    await session.flush();
    expect(spliceRange).toHaveBeenNthCalledWith(1, '/x.md', 0, 0, 'X', 23);
    expect(spliceRange).toHaveBeenNthCalledWith(2, '/x.md', 0, 0, 'Y', 24);
  });

  it('counts bytes, not characters, before the edit', async () => {
    const { session, insert } = await open('é\r\nb\r\nc\r\n');
    insert(session.view.state.doc.line(3).from, 'X');
    await session.flush();
    // é is 2 bytes: 2 + 2 (CRLF) + 1 + 2 (CRLF) = 7 before the edit, 10 in all
    expect(spliceRange).toHaveBeenCalledWith('/x.md', 7, 7, 'X', 10);
  });
});
