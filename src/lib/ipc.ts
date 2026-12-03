/**
 * The typed edge of the Rust boundary. **Nothing else in the frontend calls
 * `invoke`.**
 *
 * One wrapper per command, so a payload change in Rust surfaces here as a type
 * error rather than as a runtime surprise three screens away. The types below
 * mirror `src-tauri/src/{render,ipc}.rs` — when one moves, the other must.
 *
 * See `.claude/skills/tauri-ipc/SKILL.md`.
 */
import { invoke } from '@tauri-apps/api/core';
import { listen, type UnlistenFn } from '@tauri-apps/api/event';

/** Mirrors `render::Encoding`. */
export type Encoding = 'utf8' | 'utf8-bom' | 'utf16-le' | 'utf16-be' | 'windows1252' | 'unknown';

/** Mirrors `render::Heading`. */
export interface Heading {
  level: number;
  text: string;
  slug: string;
  line: number;
}

/** Mirrors `render::Link`. */
export interface Link {
  href: string;
  text: string;
  line: number;
  wiki: boolean;
  resolved: boolean;
}

/**
 * Mirrors `render::BlockSpan`. One entry per element carrying `data-l`, in
 * document order, so `line` is non-decreasing and the array is binary-searchable.
 */
export interface BlockSpan {
  line: number;
  start_byte: number;
  end_byte: number;
}

/** Mirrors `ipc::OpenedDocument`, which flattens `render::RenderedDoc` into itself. */
export interface OpenedDocument {
  path: string;
  /**
   * The vault-relative path, or `null` for a document opened on its own.
   *
   * Everything vault-shaped is keyed on this and not on {@link path}: the
   * index, the tree's rows, `backlinks_for`. The webview had no way to produce
   * it and was passing the absolute path to lookups that could never match it.
   */
  rel: string | null;
  title: string;
  html: string;
  outline: Heading[];
  line_map: BlockSpan[];
  links: Link[];
  frontmatter: unknown | null;
  encoding: Encoding;
  /** A temporary note made by {@link newScratch} that has not been saved anywhere yet. */
  scratch: boolean;
}

/** Mirrors `ipc::IpcError`. */
export interface IpcError {
  kind: 'not-found' | 'denied' | 'conflict' | 'io' | 'invalid';
  message: string;
  path: string | null;
}

export function isIpcError(value: unknown): value is IpcError {
  return typeof value === 'object' && value !== null && 'kind' in value && 'message' in value;
}

/** Mirrors `store::Theme`. */
export type Theme = 'light' | 'dark' | 'system';

/**
 * Mirrors `store::Typeface`. Exposed as a control only in the full edition —
 * `src/lib/settings/**` gates it behind `__MARKLET_EDITION__ === 'full'` at
 * compile time — but the field round-trips through `settings.json` in lite
 * too, so opening the same vault in both editions never clobbers a choice
 * full made.
 */
export type Typeface = 'system' | 'editorial' | 'literary' | 'technical';

/** Mirrors `store::Palette`. Same full-only-control, both-editions-persist
 * reasoning as {@link Typeface}. */
export type Palette = 'default' | 'teal' | 'amber' | 'forest' | 'violet';

/** Mirrors `store::Density`. */
export type Density = 'compact' | 'normal' | 'spacious';


/** Mirrors `store::Settings`. One field per control in `src/lib/settings/**`. */
export interface Settings {
  theme: Theme;
  /** Degrees, 0-360. Ignored while `palette` is anything but `'default'`. */
  accent_hue: number;
  typeface: Typeface;
  palette: Palette;
  density: Density;
  /** Column width in `ch`, clamped 48-100. */
  measure: number;
  /**
   * Document zoom, as a percentage, 50-250.
   *
   * Scales the **document column only** — its text, its spacing, its images,
   * its tables — and leaves the sidebar, the outline and the settings panel at
   * their own size. Browser zoom, scoped to the thing being read.
   *
   * Named `font_size` on disk for one release before this; the field is
   * `zoom` now and an older file simply picks up the default, which
   * `store::migration_tests` covers.
   */
  zoom: number;
}

/** Mirrors `store::ReadingPosition`. */
export interface ReadingPosition {
  line: number;
  /** Milliseconds since the Unix epoch. */
  scrolled_at: number;
}

/**
 * Reads the persisted UI preferences — theme, accent, density, zoom,
 * measure, and (full edition) typeface/palette. Never rejects: a missing or
 * corrupt `settings.json` on the Rust side reads back as defaults rather
 * than failing the app open.
 */
export function readSettings(): Promise<Settings> {
  return invoke<Settings>('read_settings');
}

/** Writes every field of `settings` to `settings.json`, atomically. */
export function writeSettings(settings: Settings): Promise<void> {
  return invoke<void>('write_settings', { settings });
}

/**
 * The last recorded reading position for `path`, or `null` if it has never
 * been scrolled. `path` should be the canonicalized path `OpenedDocument`
 * already carries, so the same file is always the same key.
 */
export function readingPosition(path: string): Promise<ReadingPosition | null> {
  return invoke<ReadingPosition | null>('reading_position', { path });
}

/** Records that `path` was last scrolled to `line`, atomically. */
export function recordReadingPosition(path: string, line: number): Promise<void> {
  return invoke<void>('record_reading_position', { path, line });
}

/**
 * Opens a document and points the `marklet://` asset scheme at its directory.
 *
 * Not needed for the file the app was launched with — that one is already
 * rendered and injected as `window.__MARKLET_BOOT__` before the window exists,
 * which is what makes the first paint immediate.
 */
export function openDocument(path: string): Promise<OpenedDocument> {
  return invoke<OpenedDocument>('open_document', { path });
}

// ---------------------------------------------------------------------------
// Editing (P7)
// ---------------------------------------------------------------------------

/** Mirrors `ipc::Spliced`. */
export interface Spliced {
  /** The file's length in bytes **after** the splice — the next `expectedLen`. */
  len: number;
}

/**
 * Replaces the bytes in `[startByte, endByte)` of `path` with `replacement`.
 *
 * **The whole write path, and it never rewrites a whole file.** Every byte
 * outside the range is copied through untouched, which is what makes a
 * hand-aligned table or a reference-link block elsewhere in the document
 * survive an edit verbatim. There is no markdown serializer anywhere in this
 * codebase, and this command is why one is not needed.
 *
 * Offsets are **bytes**, never character indices — the file is bytes, `data-l`
 * is lines, and a JavaScript string index is neither.
 * `src/lib/edit/splice.ts` does the conversion.
 *
 * `expectedLen` is the file length the caller last saw. Rust compares it
 * against the file's current length and answers `conflict` when they differ,
 * because the watcher and the editor genuinely race and applying a stale range
 * to changed bytes would destroy somebody's work. The caller re-reads and
 * retries — see `createSession`'s `save`.
 */
export function spliceRange(
  path: string,
  startByte: number,
  endByte: number,
  replacement: string,
  expectedLen: number,
): Promise<Spliced> {
  // `snake_case` keys: the command is declared
  // `#[tauri::command(rename_all = "snake_case")]` so the payload spells the
  // arguments the way `.claude/skills/tauri-ipc/SKILL.md` documents them,
  // rather than depending on a case conversion being remembered here.
  return invoke<Spliced>('splice_range', {
    path,
    start_byte: startByte,
    end_byte: endByte,
    replacement,
    expected_len: expectedLen,
  });
}

/**
 * The markdown source of the open document, byte-for-byte.
 *
 * Rejects a file that is not already UTF-8 rather than converting it: the
 * editor's guarantee is that a save differs from the file it read only where
 * the user typed, and handing it a re-encoded copy of a Windows-1252 document
 * would make the first keystroke rewrite the whole file.
 */
export function readSource(path: string): Promise<string> {
  return invoke<string>('read_source', { path });
}

/**
 * Writes clipboard image bytes beside the document and returns the relative
 * path to put in the markdown.
 *
 * **Rust picks the filename**, from the document's name and whatever the asset
 * folder already holds. The webview sends bytes and a format, never a path —
 * see `src-tauri/src/ipc.rs`'s `save_pasted_image`.
 */
export function savePastedImage(
  docPath: string,
  bytes: Uint8Array,
  ext: string,
): Promise<string> {
  return invoke<string>('save_pasted_image', {
    doc_path: docPath,
    // Tauri serializes a plain number array as JSON; a `Uint8Array` would go
    // through as an object with numeric keys and arrive as an empty `Vec<u8>`.
    bytes: Array.from(bytes),
    ext,
  });
}

/**
 * Asks the OS for an image file and returns the path to put in the markdown,
 * relative to the document, or `null` when the user cancels.
 *
 * **Rust makes the path.** The webview sends the document and gets back an
 * address it can render: a path inside the open folder as it is, a file from
 * elsewhere copied beside the document first — see `pick_image` in
 * `src-tauri/src/ipc.rs`.
 */
export function pickImage(docPath: string): Promise<string | null> {
  return invoke<string | null>('pick_image', { doc_path: docPath });
}

/**
 * Opens the document in the user's editor at a position, and answers with the
 * program that started.
 *
 * A line and a column — never a program name. Which editor runs is decided in
 * `src-tauri/src/editor.rs` from `MD_EDITOR` and a fixed table, because a
 * command shaped `(program, args)` would let anything that got script
 * execution in this webview run an arbitrary executable.
 */
export function revealInEditor(path: string, line: number, column: number): Promise<string> {
  return invoke<string>('reveal_in_editor', { path, line, column });
}

/**
 * Prints the document on screen to a PDF, and answers with the file it wrote.
 *
 * The *live* document: KaTeX and Mermaid have already run in this webview, and
 * printing what is on screen is the only way the PDF contains them. The caller
 * may name a `target` — the path `pickSave` returned; without one the output is
 * `<document>.pdf` beside the document, which is what the keyboard shortcut
 * uses.
 */
export function exportPdf(path: string, target?: string | null): Promise<string> {
  return invoke<string>('export_pdf', { path, target: target ?? null });
}

/** Mirrors `ipc::ExportedHtml`. */
export interface ExportedHtml {
  /** The file that was written. */
  path: string;
  /** Images left out because of a size cap, one per `<img>`; a missing or non-image file is not counted. */
  skipped_images: number;
}

/**
 * Writes the document on screen as one standalone HTML file, and answers with
 * the file it wrote and how many images the size caps left out of it.
 *
 * `bodyHtml` is the enriched DOM, serialized by `src/lib/rich/export.ts`;
 * `extraCss` is whatever stylesheet that markup needs to lay out (KaTeX's).
 * Images are inlined in Rust, against the document's own directory — the
 * webview has no filesystem permission and must not grow one. The caller may
 * name a `target` — the path `pickSave` returned; without one the file lands
 * beside the document.
 */
export function exportHtml(
  path: string,
  bodyHtml: string,
  extraCss: string,
  target?: string | null,
): Promise<ExportedHtml> {
  return invoke<ExportedHtml>('export_html', {
    path,
    body_html: bodyHtml,
    extra_css: extraCss,
    target: target ?? null,
  });
}

/**
 * Opens a link in the user's browser, and answers with the program that was
 * asked.
 *
 * **A link in a document is not navigation.** Left alone, clicking an `http`
 * link replaces the application's own webview with that page — no address bar,
 * no back button, and the document gone. Rust refuses anything that is not
 * `http` or `https`, because the handler on the other side is the operating
 * system's and a registered protocol handler can be an arbitrary program.
 */
export function openExternal(url: string): Promise<string> {
  return invoke<string>('open_external', { url });
}

/**
 * Tells Rust the document is on screen, so it can print `paint-ms`.
 *
 * **This is the cold-start number that matters**, and nothing measured it
 * before: `boot-ms` stops when the window is created, which is before this
 * bundle has been fetched or Svelte has mounted. Rust holds the clock, because
 * the webview's own `performance.timeOrigin` begins after WebView2
 * initialisation — which is most of the wait being measured.
 *
 * Fire-and-forget, and only the first call is reported.
 */
export function reportReady(): void {
  void invoke<void>('report_ready').catch(() => {
    /* a plain browser during `npm run dev`, where there is no Rust side */
  });
}

// ---------------------------------------------------------------------------
// Vault
// ---------------------------------------------------------------------------
//
// Moved here from src/lib/sidebar/vault.ts at the close of wave W4. It was
// written there because ipc.ts belonged to the main thread that wave, but a
// second module calling `invoke` defeats the reason this file exists: one
// place where a payload change in Rust becomes a type error instead of a
// runtime surprise.

/**
 * One level of the folder tree: the immediate children of `rel`.
 *
 * `rel` is empty for the root. Lazy by design — the explorer roots itself at
 * the open document's folder, which may be very large, and a listing is what a
 * tree can show. The full walk still runs, for search, which cannot answer
 * from a directory listing.
 */
export function listDir(rel: string, depth: number): Promise<Entry[]> {
  return invoke<Entry[]>('list_dir', { rel, depth });
}

/**
 * Asks the OS for a file to open. `null` when the user cancels — a normal
 * answer, not an error.
 */
export function pickFile(): Promise<string | null> {
  return invoke<string | null>('pick_file');
}

/** Asks the OS for a folder to browse. `null` when the user cancels. */
export function pickFolder(): Promise<string | null> {
  return invoke<string | null>('pick_folder');
}

/**
 * Asks the OS where to save an export, with `name` pre-filled and the dialog
 * filtered to `extension` (no leading dot). `null` when the user cancels — a
 * normal answer, not an error. The path that comes back is what `exportPdf`
 * and `exportHtml` take as their `target`.
 */
export function pickSave(name: string, extension: string): Promise<string | null> {
  return invoke<string | null>('pick_save', { name, extension });
}

// ---------------------------------------------------------------------------
// Temporary notes
// ---------------------------------------------------------------------------

/** Creates an empty temporary note and answers with its path. */
export function newScratch(): Promise<string> {
  return invoke<string>('new_scratch');
}

/**
 * Asks the OS where a temporary note should live and moves it there, images
 * included. Answers with the new path, or `null` when the user cancels. `open`
 * lists the open documents: none of them may be the target.
 */
export function saveScratchAs(path: string, open: string[]): Promise<string | null> {
  return invoke<string | null>('save_scratch_as', { path, open });
}

/**
 * Deletes a temporary note only if it is empty, and answers whether it did.
 * A note with text is deleted by {@link askUnsaved} alone, after the prompt.
 */
export function discardScratch(path: string, onlyIfEmpty: boolean): Promise<boolean> {
  return invoke<boolean>('discard_scratch', { path, only_if_empty: onlyIfEmpty });
}

export type UnsavedKind = 'tab' | 'window';
export type UnsavedAnswer = 'save' | 'discard' | 'cancel';

/**
 * The native Save / Don't save / Cancel prompt (Save all / Discard and close /
 * Cancel for the window). On `discard`, Rust deletes the temporary notes in
 * `scratchPaths` before answering.
 *
 * Never `window.confirm`: the dialog plugin replaces it with an async function,
 * so every answer reads as truthy.
 */
export function askUnsaved(
  kind: UnsavedKind,
  names: string[],
  scratchPaths: string[],
): Promise<UnsavedAnswer> {
  return invoke<UnsavedAnswer>('ask_unsaved', { kind, names, scratch_paths: scratchPaths });
}

/** While on, closing the window raises `close-requested` instead of closing. */
export function setCloseGuard(on: boolean): Promise<void> {
  return invoke<void>('set_close_guard', { on });
}

/** Closes the window for good, guard or no guard. */
export function closeWindow(): Promise<void> {
  return invoke<void>('close_window');
}

/**
 * Creates an empty note named `name` in `parent` (vault-relative, `''` for the
 * root) and answers with the explorer row for it. Rejects with an `IpcError`
 * when the name is unusable or already taken; nothing is overwritten.
 */
export function createNote(parent: string, name: string): Promise<Entry> {
  return invoke<Entry>('create_note', { parent, name });
}

/** Mirrors `vault::VaultInfo`. */
export interface VaultInfo {
  /** Absolute and canonical. Shown; never sent back. */
  root: string;
  /** The folder's own name, for the sidebar header. */
  name: string;
}

/**
 * Mirrors `vault::scan::Entry`.
 *
 * `path` is vault-relative with forward slashes on every platform — it is the
 * identity a note has in the tree, in a search hit, in the backlinks panel and
 * in the index cache. There is one spelling, and this is it.
 */
export interface Entry {
  path: string;
  name: string;
  dir: boolean;
  /** 0 for a direct child of the root. The tree indents from this. */
  depth: number;
  size: number;
  mtime_ms: number;
}

/** Mirrors `vault::scan::ScanStats`. */
export interface ScanStats {
  dirs: number;
  notes: number;
  skipped: number;
  elapsed_ms: number;
  cancelled: boolean;
}

/** Mirrors `vault::IndexStats`. */
export interface IndexStats {
  notes: number;
  parsed: number;
  cached: number;
  memory_bytes: number;
}

/** Mirrors `vault::index::NoteMeta`. */
export interface NoteMeta {
  path: string;
  title: string;
  aliases: string[];
  mtime_ms: number;
  size: number;
}

/** Mirrors `vault::index::Backlink`. */
export interface Backlink {
  path: string;
  title: string;
  line: number;
  /** The target as the referrer wrote it, `[[Note|display]]` included. */
  target: string;
}

/**
 * Mirrors `vault::search::Span`.
 *
 * The excerpt arrives pre-split rather than as byte offsets: a Rust byte offset
 * is wrong in a UTF-16 JavaScript string the moment a note contains an emoji,
 * and pre-split spans make rendering a loop over `<mark>` or not — no
 * arithmetic, no `innerHTML`.
 */
export interface Span {
  text: string;
  hit: boolean;
}

/** Mirrors `vault::search::Hit`. */
export interface Hit {
  path: string;
  /** 1-based, so it can be handed to `data-l` or to an editor unchanged. */
  line: number;
  spans: Span[];
}

/** Mirrors `vault::search::SearchStats`. */
export interface SearchStats {
  files_scanned: number;
  files_matched: number;
  hits: number;
  elapsed_ms: number;
  first_hit_ms: number;
  cancelled: boolean;
  truncated: boolean;
  /** A regex query in a lite build. The UI says so rather than showing zero. */
  regex_unavailable: boolean;
}

/** Mirrors `vault::search::Query`. */
export interface Query {
  text: string;
  regex: boolean;
  limit: number;
  lines_per_file: number;
}

/** Opens a vault and widens the `marklet://` asset root to it. */
export function openVault(path: string): Promise<VaultInfo> {
  return invoke<VaultInfo>('open_vault', { path });
}

export function closeVault(): Promise<void> {
  return invoke<void>('close_vault');
}

/**
 * Walks the vault. Entries arrive as `vault-scan-progress` events *while* this
 * promise is pending; it resolves with the totals once the walk is done.
 *
 * Subscribe before calling, or the first batches are lost — which on a small
 * vault is all of them.
 */
/**
 * Streams the whole tree.
 *
 * **No panel consumes this.** The Search tab ran it before its first query for
 * one release, and nothing used the result: `vault::search::search` takes the
 * root and walks it itself, per query. On a large folder that was over a
 * second of I/O, thrown away. The command is still correct; it has no caller.
 */
export function scanVault(): Promise<ScanStats> {
  return invoke<ScanStats>('scan_vault');
}

/** Builds the wiki-link and backlink index. Progress streams as events. */
export function indexVault(): Promise<IndexStats> {
  return invoke<IndexStats>('index_vault');
}

/**
 * Runs a search. Hits arrive as `search-result` events, tagged with the `id`
 * this returns through `search-done`; a newer search invalidates an older one,
 * so results whose id is not the current one must be dropped by the receiver.
 */
export function searchVault(query: Partial<Query>): Promise<SearchStats> {
  return invoke<SearchStats>('search_vault', {
    query: { text: '', regex: false, limit: 0, lines_per_file: 0, ...query },
  });
}

/** Where a `[[target]]` points, or `null` when nothing answers to that name. */
export function resolveWikilink(target: string): Promise<NoteMeta | null> {
  return invoke<NoteMeta | null>('resolve_wikilink', { target });
}

/**
 * Every note linking to `path`.
 *
 * The Links panel's **Linked from** section calls this. The panel lists what
 * *this* note points at first — web links included, which a vault graph has no
 * opinion about — and the notes pointing back at it second.
 *
 * The key is `note`, because that is what `ipc.rs` calls the parameter. It
 * said `path` here for five months and every backlinks lookup was rejected
 * before it ran — `scripts/check-ipc-args.mjs` exists so that cannot happen
 * again silently.
 */
export function backlinksFor(path: string): Promise<Backlink[]> {
  return invoke<Backlink[]>('backlinks_for', { note: path });
}

/**
 * Opens a note by its vault-relative path.
 *
 * The key is `rel`, not `path`: the command takes a vault-relative path and
 * says so in its parameter name. Sending `path` made Tauri reject the call
 * before it reached Rust, which is why double-clicking a file in the explorer
 * and clicking a wiki-link both did nothing at all.
 */
export function openNote(rel: string): Promise<unknown> {
  return invoke<unknown>('open_note', { rel });
}

/** A batch of tree entries, mid-walk. */
export interface ScanProgress {
  entries: Entry[];
}

/** One streamed search hit, tagged with the search it belongs to. */
export interface SearchResult {
  id: number;
  hit: Hit;
}

/** Progress through an index build. */
export interface IndexProgress {
  done: number;
  total: number;
  cached: number;
}

export function onScanProgress(fn: (p: ScanProgress) => void): Promise<UnlistenFn> {
  return listen<ScanProgress>('vault-scan-progress', (e) => fn(e.payload));
}

export function onScanDone(fn: (s: ScanStats) => void): Promise<UnlistenFn> {
  return listen<ScanStats>('vault-scan-done', (e) => fn(e.payload));
}

export function onIndexProgress(fn: (p: IndexProgress) => void): Promise<UnlistenFn> {
  return listen<IndexProgress>('vault-index-progress', (e) => fn(e.payload));
}

export function onSearchResult(fn: (r: SearchResult) => void): Promise<UnlistenFn> {
  return listen<SearchResult>('search-result', (e) => fn(e.payload));
}

export function onSearchDone(fn: (s: SearchStats) => void): Promise<UnlistenFn> {
  return listen<SearchStats>('search-done', (e) => fn(e.payload));
}

/**
 * Subscribes, and hands back one function that undoes all of it.
 *
 * `listen` resolves to an unlisten function, so a component that subscribes to
 * five events and forgets one leaks a handler per vault it opens. Collecting
 * them here makes the cleanup a single call in one `$effect`.
 */
export function subscribeAll(
  subscriptions: Array<Promise<UnlistenFn>>
): () => void {
  let live = true;
  const unlisteners: UnlistenFn[] = [];

  for (const pending of subscriptions) {
    void pending.then((un) => {
      // The component may have been destroyed while `listen` was in flight.
      if (live) unlisteners.push(un);
      else un();
    });
  }

  return () => {
    live = false;
    for (const un of unlisteners) un();
    unlisteners.length = 0;
  };
}

/** Mirrors `ipc::UpdateInfo`. */
export interface UpdateInfo {
  version: string;
  notes: string | null;
}

/**
 * Whether a newer release exists. **Full edition only**, and never at launch:
 * callers are an idle timer and the settings panel's button.
 */
export function checkUpdate(): Promise<UpdateInfo | null> {
  return invoke<UpdateInfo | null>('check_update');
}

/** Downloads, verifies, installs and restarts. Resolves only if it failed to restart. */
export function installUpdate(): Promise<void> {
  return invoke<void>('install_update');
}
