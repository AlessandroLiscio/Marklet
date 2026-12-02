import { fileURLToPath } from 'node:url';

import { defineConfig } from 'vite';
import { svelte } from '@sveltejs/vite-plugin-svelte';

/**
 * Marklet ships as two products from one codebase.
 *
 *   lite — the constrained edition. 2.8 MiB ceiling, system fonts, no Mermaid,
 *          no motion beyond CSS state changes. Reading, fast, small.
 *   full — the generous edition. Everything lite cannot afford, and a UI that
 *          is allowed to be worth looking at.
 *
 * `MARKLET_EDITION=lite` switches the frontend build. Its Rust counterpart is
 * `--features full`, because some of the difference is in the binary and some
 * is in the bundle; neither switch can gate the other's weight. See
 * docs/editions.md.
 *
 * Default is lite. A feature that forgets to declare its edition should land in
 * the constrained build and fail the gate loudly, rather than land in the
 * generous one and never be noticed.
 */
const EDITION = process.env.MARKLET_EDITION === 'full' ? 'full' : 'lite';
const LITE = EDITION === 'lite';

/**
 * Chunk boundaries are a size-budget decision, not a bundling detail.
 *
 * Everything heavy must land in its OWN chunk, reachable only through a dynamic
 * `import()` that is gated on document content. A read-only session that opens a
 * plain markdown file must download ZERO of these chunks.
 *
 * Budget (xz -9, as charged by the NSIS/LZMA installer), checked by
 * `npm run size` (scripts/size-report.mjs), which CI runs on the linux-full leg:
 *   codemirror  200 KiB   loaded only on F2 / F3 / Ctrl+E
 *   katex       200 KiB   ~63 KiB JS measured (fonts are separate, unbudgeted
 *                         assets — see src/lib/rich/katex.css's own header)
 *   hljs         40 KiB   ~32 KiB measured (22-language custom subset)
 *   any other   750 KiB   every generated mermaid chunk lands here
 *
 * See .claude/skills/size-budget/SKILL.md before touching manualChunks.
 *
 * Mermaid is deliberately NOT grouped. Grouped into one chunk it measured
 * 652 KiB on 11.17.2 but 1033.5 KiB on 12.3.0, over the 750 KiB budget, mostly
 * because mermaid 12 bundles elkjs (~336 KiB). Mermaid already splits itself:
 * elk, cytoscape and each diagram type are loaded by their own `import()`, so
 * leaving it to Rolldown keeps a flowchart at roughly 170 KiB and the largest
 * piece (elk) at ~346 KiB. Lite never sees any of it (aliased to the stub).
 *
 * Mermaid depends on its own nested copy of katex (node_modules/mermaid/
 * node_modules/katex, an older version than the root one) for math in diagram
 * labels. The `katex` rule below would match that path too and pull the copy
 * into the SHARED katex chunk, making every math-only document pay for it.
 * Returning undefined for the nested path leaves it as its own lazy chunk,
 * loaded only by a diagram that has math in a label.
 */
export default defineConfig({
  plugins: [svelte()],

  define: {
    // Compile-time constant, so `if (__MARKLET_EDITION__ === 'full')` blocks are
    // eliminated entirely from the lite bundle rather than shipped and skipped.
    __MARKLET_EDITION__: JSON.stringify(EDITION),
  },

  resolve: {
    alias: LITE
      ? { mermaid: fileURLToPath(new URL('./src/lib/rich/mermaid-stub.ts', import.meta.url)) }
      : {},
  },

  // Tauri expects a fixed port and fails if it is taken.
  clearScreen: false,
  server: {
    port: 1420,
    strictPort: true,
    watch: { ignored: ['**/src-tauri/**'] },
  },

  build: {
    // Windows 11 WebView2 and WebKitGTK 2.4x both handle modern syntax.
    target: 'es2022',
    // Vite 8 runs on Rolldown; oxc is its native minifier. 'esbuild' would
    // require a package Vite no longer bundles.
    minify: 'oxc',
    // Source maps are dev-only; they would otherwise ship in the installer.
    sourcemap: false,
    chunkSizeWarningLimit: 200,
    rollupOptions: {
      output: {
        manualChunks(id) {
          if (id.includes('node_modules/mermaid/node_modules/katex')) return undefined;
          if (id.includes('node_modules/katex')) return 'katex';
          if (id.includes('node_modules/highlight.js')) return 'hljs';
          if (id.includes('node_modules/@codemirror') || id.includes('node_modules/@lezer')) {
            return 'codemirror';
          }
          return undefined;
        },
      },
    },
  },
});
