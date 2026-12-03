/** The status line after an HTML export: the path, and what the size caps left out. */
import { describe, expect, it } from 'vitest';

import { exportedHtmlNotice } from '../../src/lib/rich/export';

describe('exportedHtmlNotice', () => {
  it('says only where the file went when nothing was left out', () => {
    expect(exportedHtmlNotice({ path: 'C:\\out\\a.html', skipped_images: 0 })).toBe('Saved C:\\out\\a.html');
  });

  it('counts one image in the singular', () => {
    expect(exportedHtmlNotice({ path: 'a.html', skipped_images: 1 })).toBe(
      'Saved a.html — 1 image left out (too large to embed)',
    );
  });

  it('counts several images in the plural', () => {
    expect(exportedHtmlNotice({ path: 'a.html', skipped_images: 3 })).toBe(
      'Saved a.html — 3 images left out (too large to embed)',
    );
  });
});
