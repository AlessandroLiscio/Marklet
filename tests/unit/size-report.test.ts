// @vitest-environment node
// @ts-nocheck -- @types/node is not a dependency of this project, and this test only drives a node script.
import { spawnSync } from 'node:child_process';
import { randomBytes } from 'node:crypto';
import { copyFileSync, mkdirSync, mkdtempSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { afterEach, describe, expect, it } from 'vitest';

// shortcut: skipped where xz is not on PATH, the CI linux-full step still enforces the budget
const hasTools =
  spawnSync('xz --version', { shell: true }).status === 0 &&
  spawnSync('wc --version', { shell: true }).status === 0;

// SIZE_REPORT_SRC lets a run point at another version of the script (to prove the test fails without the change).
const SCRIPT = process.env.SIZE_REPORT_SRC ?? join(__dirname, '../../scripts/size-report.mjs');

let dir = '';
afterEach(() => rmSync(dir, { recursive: true, force: true }));

/** Lays out scripts/size-report.mjs + dist/ in a temp root, with one unnamed chunk of `kib` KiB of random bytes. */
function run(kib: number) {
  dir = mkdtempSync(join(tmpdir(), 'size-report-'));
  mkdirSync(join(dir, 'scripts'));
  mkdirSync(join(dir, 'dist/assets'), { recursive: true });
  const script = join(dir, 'scripts/size-report.mjs');
  copyFileSync(SCRIPT, script);
  writeFileSync(join(dir, 'dist/index.html'), '<link rel="stylesheet" href="/assets/index-abc.css">');
  writeFileSync(join(dir, 'dist/assets/index-abc.css'), 'body{margin:0}');
  writeFileSync(join(dir, 'dist/assets/elk-abc.js'), randomBytes(kib * 1024));
  const r = spawnSync(process.execPath, [script], { encoding: 'utf8' });
  return { status: r.status, out: r.stdout + r.stderr };
}

describe.skipIf(!hasTools)('size-report default chunk ceiling', () => {
  it('fails an unnamed chunk over 750 KiB', () => {
    const { status, out } = run(800);
    expect(status).not.toBe(0);
    expect(out).toMatch(/elk-abc\.js.*OVER/);
  });

  it('passes a small unnamed chunk', () => {
    const { status, out } = run(10);
    expect(out).not.toMatch(/OVER/);
    expect(status).toBe(0);
  });
});
