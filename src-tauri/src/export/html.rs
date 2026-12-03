//! Standalone single-file HTML export.
//!
//! The output must open in a browser with **zero** network requests: CSS is
//! inlined into a `<style>` tag and local images are inlined as `data:` URIs.
//!
//! There are **two ways in**, and they carry different promises about math
//! and Mermaid, for a reason that is architectural rather than an oversight:
//!
//! - [`export_file`] reads a path straight off disk and calls
//!   [`crate::render::render`] on it — the same headless path `MD_HTML=1`
//!   uses. Rust renders no math and no Mermaid (`render/mod.rs`'s own doc
//!   comment; `src/lib/rich/index.ts`'s `enrich()` is the only thing that
//!   does, and it is JavaScript running in a webview). `MD_HTML=1` is
//!   contractually forbidden from initializing WebView2 — every CLI path
//!   "completes in under 50 ms with no window and no WebView2
//!   initialization" (`docs/architecture.md`, this crate's own
//!   `.claude/agents/platform-engineer.md`, rule 1) — so this path
//!   structurally cannot carry rendered KaTeX markup or inlined Mermaid SVG.
//!   It emits the same placeholders `render()` always emits and says so in
//!   the output; that is not a gap to close from inside this module, it is
//!   the tradeoff `MD_HTML=1` exists to make (see `README.md`'s "no window"
//!   guarantee for that flag).
//! - [`assemble_standalone`] takes a body that is **already enriched** —
//!   `enrich()` has already run, in a live webview, on the actual document
//!   the user is looking at, so real `<span class="katex">…</span>` markup
//!   and real inlined `<svg>` elements are already sitting in the DOM this
//!   function is handed. This is the function the "Export as standalone
//!   HTML" menu action should call: the frontend calls `enrich()` (it
//!   already has, for the visible document), serializes the resulting DOM
//!   with `src/lib/rich/export.ts`'s `serializeEnrichedDocument()`, and
//!   passes the result to a Tauri command that calls this. Wiring that
//!   command is `ipc.rs`'s job, not this module's — see the P8 diff receipt.
//!
//! Both paths inline local images as `data:` URIs and produce zero-network
//! output; only the math/Mermaid guarantee differs, and only because one of
//! the two has a webview to draw on and the other is not allowed one.
//!
//! This module must not import `tauri`: [`export_file`] is reached from
//! `MD_HTML=1`, which has to run before `tauri::Builder::build()`.
//! [`assemble_standalone`] has no such constraint on its caller — it simply
//! never touches a webview itself — so it stays in the same tauri-free
//! module rather than fork the file in two.

use std::collections::HashMap;
use std::fmt;
use std::path::{Path, PathBuf};

use crate::render::{self, RenderOpts};
use crate::webpath::{guess_mime, percent_decode};

/// Renders `path` to a standalone HTML document.
///
/// Local image references in the markdown are resolved relative to `path`'s
/// parent directory and inlined as `data:` URIs, provided they stay inside that
/// directory. A reference that cannot be read or is refused (missing file,
/// permission error, outside the directory) is left as the original `src` —
/// best effort, not a hard failure, since the alternative is refusing to
/// export a whole document over one broken image. An image over the size caps
/// ([`Caps::DEFAULT`]) is refused the same way and stays as the original `src`.
pub fn export_file(path: &Path) -> Result<String, ExportError> {
    export_file_capped(path, &Caps::DEFAULT)
}

fn export_file_capped(path: &Path, caps: &Caps) -> Result<String, ExportError> {
    let bytes = std::fs::read(path).map_err(|source| ExportError::Read {
        path: path.to_path_buf(),
        source,
    })?;

    let doc = render::render(&bytes, RenderOpts::default());
    let base_dir = path.parent().filter(|p| !p.as_os_str().is_empty());
    let body = match base_dir {
        Some(dir) => inline_local_images(&doc.html, dir, dir, None, caps).0,
        None => doc.html,
    };

    let title = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("Marklet document");

    Ok(standalone_document(title, &body, None))
}

/// The app's own address for a local image, in a body the app rendered.
pub struct AppImages<'a> {
    /// The exact text in front of a path under the served root.
    pub prefix: &'a str,
    /// The image protocol's answer for that path (the part after `prefix`).
    pub resolve: &'a dyn Fn(&str) -> Option<PathBuf>,
}

/// Assembles a standalone HTML document from a body that has **already been
/// enriched** in a live webview: `enrich()` (`src/lib/rich/index.ts`) has
/// run on it, so any `.math-inline` / `.math-block` placeholder is already
/// real KaTeX markup and any `.mermaid` placeholder is already an inlined
/// `<svg>`. This function does not render anything itself — it only:
///
/// 1. inlines local (non-`http(s)`, non-`data:`) `<img src>` references as
///    `data:` URIs, exactly like [`export_file`], resolved against
///    `base_dir`, and only when both `base_dir` and `root` are given: a file
///    that does not resolve inside `root` stays a broken link, and so does one
///    that is not an image, and so does one over the size caps (one file at most
///    25 MiB, 100 MiB of raw image bytes in all, counted for every `<img>` that
///    is emitted). A `src` that starts with `app.prefix` (the address
///    the app wrote for an image it rendered) is read through `app.resolve`
///    instead, relative to the served root and never to `base_dir`; one that
///    does not resolve to an allowed image, or is over a cap, has its `src`
///    emptied, so the alt text shows and no app address is left in the file;
/// 2. adds `extra_css`, verbatim, to the document's inlined `<style>` — this
///    is where the caller puts whatever stylesheet KaTeX's rendering needed
///    (its generated markup depends on KaTeX's own CSS to lay out correctly;
///    Mermaid's inlined `<svg>` needs nothing extra, it carries its own
///    styling inline);
/// 3. wraps the result in the same zero-network document shell
///    [`export_file`] uses.
///
/// Returns the document and how many images a size cap left out of it, one per
/// `<img>` (a repeated image counts each time). A missing, unreadable or
/// non-image file, or one outside `root`, is not counted: only a cap is.
///
/// `extra_css` is trusted, already-rendered CSS text from the app's own
/// bundle (see `src/lib/rich/export.ts`), not attacker-controlled markdown —
/// it is concatenated as-is, the same way [`STANDALONE_CSS`] is.
pub fn assemble_standalone(
    title: &str,
    enriched_body_html: &str,
    extra_css: &str,
    base_dir: Option<&Path>,
    root: Option<&Path>,
    app: Option<&AppImages>,
) -> (String, usize) {
    assemble_capped(
        title,
        enriched_body_html,
        extra_css,
        base_dir,
        root,
        app,
        &Caps::DEFAULT,
    )
}

fn assemble_capped(
    title: &str,
    enriched_body_html: &str,
    extra_css: &str,
    base_dir: Option<&Path>,
    root: Option<&Path>,
    app: Option<&AppImages>,
    caps: &Caps,
) -> (String, usize) {
    let (body, skipped) = match (base_dir, root) {
        (Some(dir), Some(root)) => inline_local_images(enriched_body_html, dir, root, app, caps),
        _ => (enriched_body_html.to_string(), 0),
    };
    (standalone_document(title, &body, Some(extra_css)), skipped)
}

/// What can go wrong turning a file into standalone HTML.
#[derive(Debug)]
pub enum ExportError {
    Read {
        path: PathBuf,
        source: std::io::Error,
    },
}

impl fmt::Display for ExportError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ExportError::Read { path, source } => {
                write!(f, "could not read {}: {source}", path.display())
            }
        }
    }
}

impl std::error::Error for ExportError {}

/// `extra_css`, when given, is appended verbatim after [`STANDALONE_CSS`] —
/// used by [`assemble_standalone`] to carry whatever stylesheet an enriched
/// body's KaTeX markup needs. [`export_file`] passes `None`: its body is
/// still the raw placeholder, which needs nothing beyond `STANDALONE_CSS`.
fn standalone_document(title: &str, body: &str, extra_css: Option<&str>) -> String {
    let placeholder_note = if extra_css.is_some() {
        // This body came from assemble_standalone: enrich() already ran in a
        // live webview, so there are no placeholders left to explain away.
        String::new()
    } else {
        "<!-- Math delimiters and ```mermaid fences below are pulldown-cmark's raw\n     \
              placeholders, exactly as render::render() emits them: this document was\n     \
              produced by export_file(), the headless MD_HTML=1 path, which cannot run\n     \
              a webview and therefore cannot render either — see this file's module\n     \
              doc comment. assemble_standalone() is the path that carries real KaTeX\n     \
              markup and inlined Mermaid SVG. -->\n"
            .to_string()
    };
    let extra_css = extra_css.unwrap_or_default();

    format!(
        "<!DOCTYPE html>\n\
         <html lang=\"en\">\n\
         <head>\n\
         <meta charset=\"utf-8\">\n\
         <meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">\n\
         <title>{title}</title>\n\
         {placeholder_note}\
         <style>\n{STANDALONE_CSS}\n{extra_css}\n</style>\n\
         </head>\n\
         <body>\n\
         <article class=\"marklet-export\">\n{body}\n</article>\n\
         </body>\n\
         </html>\n",
        title = escape_html(title),
    )
}

/// A minimal, self-contained stylesheet for the exported file. Deliberately
/// not `src/styles/**` (owned by `ui-engineer` this wave, and tied to the
/// live app's theme tokens) — an exported file has to keep reading correctly
/// for as long as it exists, independent of the app version that made it.
const STANDALONE_CSS: &str = r#"
:root { color-scheme: light dark; }
body {
  margin: 0;
  background: #fff;
  color: #1a1a1a;
}
article.marklet-export {
  max-width: 42rem;
  margin: 0 auto;
  padding: 2.5rem 1.5rem 4rem;
  font-family: -apple-system, "Segoe UI", system-ui, sans-serif;
  line-height: 1.6;
  font-size: 16px;
}
article.marklet-export img { max-width: 100%; height: auto; }
article.marklet-export pre {
  overflow-x: auto;
  padding: 0.75rem 1rem;
  background: #f4f4f4;
  border-radius: 4px;
}
article.marklet-export code {
  font-family: ui-monospace, "Cascadia Code", Consolas, monospace;
  font-size: 0.9em;
}
article.marklet-export pre code { font-size: 0.85em; }
article.marklet-export table { border-collapse: collapse; width: 100%; }
article.marklet-export th, article.marklet-export td {
  border: 1px solid #d0d0d0;
  padding: 0.4rem 0.6rem;
  text-align: left;
}
article.marklet-export blockquote {
  margin: 0;
  padding-left: 1rem;
  border-left: 3px solid #d0d0d0;
  color: #555;
}
@media (prefers-color-scheme: dark) {
  body { background: #1a1a1a; color: #e8e8e8; }
  article.marklet-export pre { background: #2a2a2a; }
  article.marklet-export th, article.marklet-export td { border-color: #444; }
  article.marklet-export blockquote { border-left-color: #444; color: #aaa; }
}
"#;

/// Finds every `<img ...src="...">` tag and, for a local (non-URL, non-`data:`)
/// `src`, rewrites it to a `data:` URI holding the file's own bytes. Only a file
/// that resolves inside `root` is read; the markdown, and for the GUI export the
/// webview-supplied body, is untrusted. The images share one [`Inliner`], so
/// `caps` bound the whole document and a file used twice is read once.
fn inline_local_images(
    html: &str,
    base_dir: &Path,
    root: &Path,
    app: Option<&AppImages>,
    caps: &Caps,
) -> (String, usize) {
    let Ok(root) = crate::webpath::canonicalize(root) else {
        return (html.to_string(), 0);
    };
    let root = root.as_path();
    let mut inliner = Inliner::new(caps);
    let mut out = String::with_capacity(html.len());
    let mut rest = html;

    while let Some(tag_start) = rest.find("<img ") {
        out.push_str(&rest[..tag_start]);
        let from_tag = &rest[tag_start..];
        let tag_len = from_tag.find('>').map(|i| i + 1).unwrap_or(from_tag.len());
        let tag = &from_tag[..tag_len];
        out.push_str(&rewrite_img_tag(tag, base_dir, root, app, &mut inliner));
        rest = &from_tag[tag_len..];
    }
    out.push_str(rest);
    (out, inliner.skipped)
}

fn rewrite_img_tag(
    tag: &str,
    base_dir: &Path,
    root: &Path,
    app: Option<&AppImages>,
    inliner: &mut Inliner,
) -> String {
    const SRC_ATTR: &str = "src=\"";

    let Some(attr_start) = tag.find(SRC_ATTR) else {
        return tag.to_string();
    };
    let value_start = attr_start + SRC_ATTR.len();
    let Some(value_len) = tag[value_start..].find('"') else {
        return tag.to_string();
    };
    // A serialized attribute writes `&` as `&amp;`; the file name is what it stands for.
    let src = tag[value_start..value_start + value_len].replace("&amp;", "&");

    // The app's own address is tried before the remote check, which would take it
    // for a web address. Exact text, this platform's spelling: a look-alike is
    // somebody else's URL and stays as written.
    let app_rest = app.and_then(|a| src.strip_prefix(a.prefix).map(|rest| (a, rest)));
    let found = match app_rest {
        Some((app, rest)) => app_image(app, rest),
        None if is_remote_or_data(&src) => return tag.to_string(),
        None => relative_image(&src, base_dir),
    };
    let data_uri = found.and_then(|file| inliner.data_uri(&file, root));

    let replacement = match (data_uri.as_deref(), app_rest.is_some()) {
        (Some(uri), _) => uri,
        // Nothing of the app's address may reach the file: the alt text shows.
        (None, true) => "",
        // A refused relative image stays a broken link, like a missing one.
        (None, false) => return tag.to_string(),
    };
    let mut rewritten = String::with_capacity(tag.len() + replacement.len());
    rewritten.push_str(&tag[..value_start]);
    rewritten.push_str(replacement);
    rewritten.push_str(&tag[value_start + value_len..]);
    rewritten
}

/// The file behind an address of the app: what follows the prefix is relative to
/// the root the image protocol serves, never to the note's folder, and the
/// protocol reads the path only (no query, no fragment). The protocol's own
/// `resolve` gets the text as written and decodes it once, as it does for the
/// webview; what it cannot see in an encoded path is refused here first.
fn app_image(app: &AppImages, rest: &str) -> Option<PathBuf> {
    let path = rest.split(['?', '#']).next()?;
    let decoded = percent_decode(path);
    if has_entity(path) || decoded.contains('\\') || decoded.chars().any(|c| c.is_ascii_control()) {
        return None;
    }
    (app.resolve)(path)
}

/// The file a relative `src` names, with the same refusals as the image protocol
/// (`protocol::resolve`), before the disk is touched so a UNC path never reaches
/// the network.
fn relative_image(src: &str, base_dir: &Path) -> Option<PathBuf> {
    let decoded = percent_decode(src);
    let relative = Path::new(&decoded);
    if relative.has_root() || relative.is_absolute() || decoded.contains(':') {
        return None;
    }
    crate::webpath::canonicalize(&base_dir.join(relative)).ok()
}

/// The size limits of one export.
struct Caps {
    /// The largest image file that is inlined, in bytes.
    file: u64,
    /// The most raw image bytes one document may inline, counted for every
    /// `<img>` it emits: the output repeats a data URI each time it is used.
    total: u64,
}

impl Caps {
    const DEFAULT: Caps = Caps {
        file: 25 << 20,
        total: 100 << 20,
    };
}

/// What one export has inlined so far.
struct Inliner<'a> {
    caps: &'a Caps,
    /// Raw image bytes emitted so far, against `caps.total`.
    used: u64,
    /// Images left out because of a size cap, counted for every `<img>` (a repeated
    /// image counts each time). A missing, unreadable or non-image file is not one.
    skipped: usize,
    /// Each file's data URI and raw length, or the reason it was refused or was
    /// unreadable (`true`: a size cap), by canonical path. A file is read once per
    /// export: a later use gets the same answer even if the file changes meanwhile.
    cache: HashMap<PathBuf, Result<(String, u64), bool>>,
}

impl<'a> Inliner<'a> {
    fn new(caps: &'a Caps) -> Self {
        Inliner {
            caps,
            used: 0,
            skipped: 0,
            cache: HashMap::new(),
        }
    }

    /// The `data:` URI of `file`: an image, inside `root`, read without following
    /// a link in its last component. A file of any other type is not inlined
    /// whatever its name, an unreadable image does not fail the whole export, and
    /// neither does one over the file cap or that no longer fits the total: all
    /// give `None`. `file` is a canonical path (both resolvers return one).
    fn data_uri(&mut self, file: &Path, root: &Path) -> Option<String> {
        let mime = guess_mime(file);
        if mime == "application/octet-stream" || !file.starts_with(root) || !file.is_file() {
            return None;
        }
        // `used <= total` always holds: only a length that fits is added.
        let left = self.caps.total - self.used;
        let known = match self.cache.get(file) {
            Some(known) => known,
            None => {
                let max = self.caps.file.min(left);
                let read = crate::scratch::read_leaf_capped(file, max)
                    // `too_large` is the one `InvalidData` the read gives.
                    .map_err(|e| e.kind() == std::io::ErrorKind::InvalidData)
                    .map(|bytes| {
                        let uri = format!("data:{mime};base64,{}", base64_encode(&bytes));
                        (uri, bytes.len() as u64)
                    });
                self.cache.entry(file.to_path_buf()).or_insert(read)
            }
        };
        let (uri, len) = match known {
            Ok(read) => read,
            Err(capped) => {
                // Counted at every use, a cached refusal included.
                self.skipped += usize::from(*capped);
                return None;
            }
        };
        // Counted at every use, a cached one included: the output holds the URI again.
        if *len > left {
            self.skipped += 1;
            return None;
        }
        self.used += len;
        Some(uri.clone())
    }
}

/// An HTML entity (`&lt;`, `&#46;`) left in a path. A bare `&` is a file name's.
fn has_entity(path: &str) -> bool {
    path.match_indices('&').any(|(i, _)| {
        let rest = &path[i + 1..];
        let name = rest.trim_start_matches(|c: char| c.is_ascii_alphanumeric() || c == '#');
        name.len() < rest.len() && name.starts_with(';')
    })
}

fn is_remote_or_data(src: &str) -> bool {
    src.starts_with("http://")
        || src.starts_with("https://")
        || src.starts_with("data:")
        || src.starts_with("//")
}

/// Hand-rolled: no `base64` crate. `size-budget` denies pulling a dependency
/// for something this small, and cli.rs's own parser is hand-rolled for the
/// same reason.
fn base64_encode(data: &[u8]) -> String {
    const CHARS: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = *chunk.get(1).unwrap_or(&0) as u32;
        let b2 = *chunk.get(2).unwrap_or(&0) as u32;
        let n = (b0 << 16) | (b1 << 8) | b2;

        out.push(CHARS[((n >> 18) & 0x3F) as usize] as char);
        out.push(CHARS[((n >> 12) & 0x3F) as usize] as char);
        out.push(if chunk.len() > 1 {
            CHARS[((n >> 6) & 0x3F) as usize] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            CHARS[(n & 0x3F) as usize] as char
        } else {
            '='
        });
    }
    out
}

/// Escapes the handful of characters that matter inside `<title>` — the
/// filename stem is attacker-controlled in the loosest sense (whatever the
/// filesystem allows), so this stays defensive even though it is not HTML
/// body content.
fn escape_html(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            _ => out.push(c),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn temp_dir(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("marklet-export-test-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn exports_a_plain_document_with_no_network_dependent_markup() {
        let dir = temp_dir("plain");
        let md_path = dir.join("doc.md");
        std::fs::write(&md_path, b"# Title\n\nHello *world*.\n").unwrap();

        let html = export_file(&md_path).unwrap();

        assert!(html.starts_with("<!DOCTYPE html>"));
        assert!(html.contains("<style>"), "CSS must be inlined, got: {html}");
        assert!(!html.contains("http://"));
        assert!(!html.contains("https://"));
        assert!(!html.contains("<link "), "no external stylesheet link");
        assert!(!html.contains("<script"), "no external script");
    }

    #[test]
    fn inlines_a_local_image_as_a_data_uri() {
        let dir = temp_dir("image");
        std::fs::create_dir_all(dir.join("img")).unwrap();
        let png_bytes: &[u8] = &[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 1, 2, 3, 4];
        let mut f = std::fs::File::create(dir.join("img/pixel.png")).unwrap();
        f.write_all(png_bytes).unwrap();

        let md_path = dir.join("doc.md");
        std::fs::write(&md_path, b"![alt](./img/pixel.png)\n").unwrap();

        let html = export_file(&md_path).unwrap();

        assert!(
            html.contains("data:image/png;base64,"),
            "expected inlined image, got: {html}"
        );
        assert!(!html.contains("src=\"./img/pixel.png\""));
    }

    #[test]
    fn leaves_a_missing_local_image_as_a_broken_link_rather_than_failing() {
        let dir = temp_dir("missing-image");
        let md_path = dir.join("doc.md");
        std::fs::write(&md_path, b"![alt](./img/does-not-exist.png)\n").unwrap();

        let html = export_file(&md_path).unwrap();

        assert!(html.contains("does-not-exist.png"));
    }

    #[test]
    fn leaves_a_remote_image_url_untouched() {
        let dir = temp_dir("remote-image");
        let md_path = dir.join("doc.md");
        std::fs::write(&md_path, b"![alt](https://example.com/pic.png)\n").unwrap();

        let html = export_file(&md_path).unwrap();

        assert!(html.contains("src=\"https://example.com/pic.png\""));
    }

    #[test]
    fn errors_on_a_missing_source_file() {
        let dir = temp_dir("no-source");
        let err = export_file(&dir.join("nope.md")).unwrap_err();
        assert!(matches!(err, ExportError::Read { .. }));
    }

    #[test]
    fn base64_round_trips_known_vectors() {
        // RFC 4648 test vectors.
        assert_eq!(base64_encode(b""), "");
        assert_eq!(base64_encode(b"f"), "Zg==");
        assert_eq!(base64_encode(b"fo"), "Zm8=");
        assert_eq!(base64_encode(b"foo"), "Zm9v");
        assert_eq!(base64_encode(b"foob"), "Zm9vYg==");
        assert_eq!(base64_encode(b"fooba"), "Zm9vYmE=");
        assert_eq!(base64_encode(b"foobar"), "Zm9vYmFy");
    }

    // ------------------------------------------------------------------
    // assemble_standalone: the enriched-body path. These assert the thing
    // export_file() cannot — that a body already carrying real KaTeX markup
    // and an inlined Mermaid SVG (i.e. what enrich() actually produces in
    // the webview) comes through unrendered-placeholder-free and with zero
    // network-fetching markup, which is the whole promise this file makes.
    // ------------------------------------------------------------------

    /// Stand-in for what `enrich()` actually leaves in the DOM: KaTeX's real
    /// output shape (nested spans, no `data-tex` placeholder attribute left
    /// behind) and Mermaid's real output shape (an inlined `<svg>`, not a
    /// `<div class="mermaid" data-src="...">` placeholder).
    const ENRICHED_BODY: &str = r#"<p data-l="1">Inline math:
        <span class="katex"><span class="katex-mathml">E = mc^2</span></span>.</p>
        <div class="mermaid-rendered" data-l="3">
          <svg viewBox="0 0 100 40"><g><rect width="80" height="20"/><text>A</text></g></svg>
        </div>"#;

    const FAKE_KATEX_CSS: &str = ".katex { font: normal 1.21em KaTeX_Main, serif; }";

    #[test]
    fn assemble_standalone_preserves_real_katex_and_svg_markup_verbatim() {
        let html = assemble_standalone("Doc", ENRICHED_BODY, FAKE_KATEX_CSS, None, None, None).0;

        assert!(
            html.contains(r#"<span class="katex">"#),
            "real KaTeX markup must survive assembly, got: {html}"
        );
        assert!(
            html.contains("<svg viewBox=\"0 0 100 40\">"),
            "inlined Mermaid SVG must survive assembly, got: {html}"
        );
    }

    #[test]
    fn assemble_standalone_never_reintroduces_the_headless_placeholder_shapes() {
        let html = assemble_standalone("Doc", ENRICHED_BODY, FAKE_KATEX_CSS, None, None, None).0;

        // The two shapes export_file() emits when it cannot render math or
        // Mermaid (see render/mod.rs's own placeholder tests). A regression
        // that fell back to raw render() output here would reintroduce them.
        assert!(
            !html.contains("data-tex=\""),
            "no unrendered math placeholder attribute should remain: {html}"
        );
        assert!(
            !html.contains(r#"<div class="mermaid""#) || !html.contains("data-src="),
            "no unrendered Mermaid placeholder (div[data-src]) should remain: {html}"
        );
    }

    #[test]
    fn assemble_standalone_carries_the_extra_css_and_makes_zero_network_requests() {
        let html = assemble_standalone("Doc", ENRICHED_BODY, FAKE_KATEX_CSS, None, None, None).0;

        assert!(
            html.contains("KaTeX_Main"),
            "extra_css must be inlined into the <style> tag, got: {html}"
        );
        assert!(!html.contains("<link "), "no external stylesheet link");
        assert!(!html.contains("<script"), "no external script");
        assert!(
            !html.contains("http://") && !html.contains("https://"),
            "no network-fetched resource, got: {html}"
        );
    }

    #[test]
    fn assemble_standalone_still_inlines_local_images_against_base_dir() {
        let dir = temp_dir("assemble-image");
        std::fs::create_dir_all(dir.join("img")).unwrap();
        let png_bytes: &[u8] = &[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 9, 9, 9];
        std::fs::write(dir.join("img/pixel.png"), png_bytes).unwrap();

        let body = r#"<img src="./img/pixel.png" alt="">"#;
        let html = assemble_standalone("Doc", body, "", Some(&dir), Some(&dir), None).0;

        assert!(
            html.contains("data:image/png;base64,"),
            "local images must still be inlined in the enriched-body path, got: {html}"
        );
    }

    #[test]
    fn export_file_output_is_honest_about_being_unrendered() {
        // export_file() is the MD_HTML=1 path: it cannot run a webview, so it
        // cannot render KaTeX or Mermaid (see this file's module doc). This
        // pins that it says so rather than silently shipping placeholders
        // unlabelled — a future change that tried to "fix" this by deleting
        // the note without actually rendering anything would be a regression
        // this test catches.
        let dir = temp_dir("honest-placeholder");
        let md_path = dir.join("doc.md");
        std::fs::write(&md_path, b"Inline: $E = mc^2$.\n").unwrap();

        let html = export_file(&md_path).unwrap();

        assert!(
            html.contains("MD_HTML=1"),
            "the headless path must document why math/Mermaid are unrendered here, got: {html}"
        );
        assert!(html.contains("data-tex=\"E = mc^2\""));
    }

    // Containment: an image is inlined only from inside the root. Layout, with
    // the root being `vault/sub` unless a test says `vault`:
    //   vault/sub/ok.png   vault/assets/pic.png   vault/secret.png
    //   outside.png        out/s.png

    const PNG: &[u8] = &[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 7, 7, 7];

    struct Tree {
        base: PathBuf,
        vault: PathBuf,
        sub: PathBuf,
    }

    fn tree(name: &str) -> Tree {
        let base = crate::webpath::canonicalize(&temp_dir(name)).unwrap();
        let vault = base.join("vault");
        let sub = vault.join("sub");
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::create_dir_all(vault.join("assets")).unwrap();
        std::fs::create_dir_all(base.join("out")).unwrap();
        for file in [
            sub.join("ok.png"),
            vault.join("assets/pic.png"),
            vault.join("secret.png"),
            base.join("outside.png"),
            base.join("out/s.png"),
        ] {
            std::fs::write(file, PNG).unwrap();
        }
        Tree { base, vault, sub }
    }

    fn img(src: &str) -> String {
        format!(r#"<img src="{src}" alt="">"#)
    }

    fn inlined(html: &str) -> bool {
        html.contains("data:image/png;base64,")
    }

    /// Every spelling that must not reach `vault/secret.png` from `vault/sub`.
    fn escapes(t: &Tree) -> Vec<String> {
        let secret = t.vault.join("secret.png");
        let plain = secret.to_str().unwrap().trim_start_matches(r"\\?\");
        let slashed = plain.replace('\\', "/");
        let mut srcs = vec![
            "../secret.png".to_string(),
            "%2e%2e/secret.png".to_string(),
            "%2E%2E%2fsecret.png".to_string(),
            secret.display().to_string(),
            "/secret.png".to_string(),
            r"\\127.0.0.1\x\y.png".to_string(),
            format!("file:///{}", slashed.trim_start_matches('/')),
        ];
        if cfg!(windows) {
            srcs.push(slashed.replace(':', "%3A"));
        }
        srcs
    }

    /// A link from inside `dir` to `target`, named `name`.
    fn link(dir: &Path, name: &str, target: &Path) {
        #[cfg(unix)]
        std::os::unix::fs::symlink(target, dir.join(name)).unwrap();
        // A junction needs no privilege on Windows; `mklink` does not read the
        // `\\?\` form.
        #[cfg(windows)]
        {
            let plain = |p: &Path| p.to_str().unwrap().trim_start_matches(r"\\?\").to_string();
            let made = std::process::Command::new("cmd")
                .args([
                    "/C",
                    "mklink",
                    "/J",
                    &plain(&dir.join(name)),
                    &plain(target),
                ])
                .output()
                .unwrap();
            assert!(made.status.success(), "{made:?}");
        }
    }

    #[test]
    fn assemble_standalone_refuses_every_path_that_leaves_the_root() {
        let t = tree("contain-assemble");
        for src in escapes(&t) {
            let body = img(&src);
            let html = assemble_standalone("Doc", &body, "", Some(&t.sub), Some(&t.sub), None).0;
            assert!(!inlined(&html), "{src} was inlined");
            let untouched = assemble_standalone("Doc", &body, "", None, None, None).0;
            assert_eq!(html, untouched, "{src} changed the tag");
        }
    }

    #[test]
    fn export_file_refuses_every_path_that_leaves_the_note_folder() {
        let t = tree("contain-export");
        let md = t.sub.join("doc.md");
        let mut srcs = escapes(&t);
        srcs.push("../assets/pic.png".to_string());
        for src in srcs {
            std::fs::write(&md, format!("{}\n", img(&src))).unwrap();
            let html = export_file(&md).unwrap();
            assert!(!inlined(&html), "{src} was inlined");
        }
    }

    #[test]
    fn a_link_pointing_out_of_the_root_is_refused() {
        let t = tree("contain-link");
        link(&t.sub, "link", &t.base.join("out"));

        let body = img("link/s.png");
        let html = assemble_standalone("Doc", &body, "", Some(&t.sub), Some(&t.sub), None).0;
        assert!(!inlined(&html), "assemble_standalone followed the link");

        let md = t.sub.join("doc.md");
        std::fs::write(&md, format!("{body}\n")).unwrap();
        assert!(
            !inlined(&export_file(&md).unwrap()),
            "export_file followed the link"
        );
    }

    #[test]
    fn an_image_inside_the_root_is_still_inlined() {
        let t = tree("contain-inside");
        let body = img("ok.png");
        let html = assemble_standalone("Doc", &body, "", Some(&t.sub), Some(&t.sub), None).0;
        assert!(inlined(&html), "{html}");

        let md = t.sub.join("doc.md");
        std::fs::write(&md, format!("{body}\n")).unwrap();
        assert!(inlined(&export_file(&md).unwrap()));
    }

    #[test]
    fn a_vault_root_lets_a_note_reach_a_sibling_folder_and_no_further() {
        let t = tree("contain-vault");
        let inline = |src: &str, root: &Path| {
            let html = assemble_standalone("Doc", &img(src), "", Some(&t.sub), Some(root), None).0;
            inlined(&html)
        };
        assert!(inline("../assets/pic.png", &t.vault));
        assert!(!inline("../assets/pic.png", &t.sub));
        assert!(!inline("../../outside.png", &t.vault));
        assert!(!inline("../../outside.png", &t.sub));
    }

    // The app's own address for an image: both platform spellings, as the
    // renderer writes them, whatever the platform the test runs on.

    const WINDOWS_PREFIX: &str = "http://marklet.localhost/";
    const OTHER_PREFIX: &str = "marklet://localhost/";
    const PREFIXES: [&str; 2] = [WINDOWS_PREFIX, OTHER_PREFIX];
    const SCRATCH_ROUTE: &str = "__marklet_scratch__/";

    /// What `export_html` builds for a saved document: the plain route over `root`.
    fn export_plain(t: &Tree, prefix: &str, src: &str, root: &Path) -> String {
        export_plain_capped(t, prefix, &img(src), root, &Caps::DEFAULT).0
    }

    /// The same for any body, under `caps`, with the count of images left out.
    fn export_plain_capped(
        t: &Tree,
        prefix: &str,
        body: &str,
        root: &Path,
        caps: &Caps,
    ) -> (String, usize) {
        let resolve = |rest: &str| crate::protocol::resolve(root, rest).ok();
        let app = AppImages {
            prefix,
            resolve: &resolve,
        };
        assemble_capped("Doc", body, "", Some(&t.sub), Some(root), Some(&app), caps)
    }

    /// The same for a temporary note: the scratch route over its own folder.
    fn export_note(prefix: &str, src: &str, scratch: &Path) -> String {
        let resolve = |rest: &str| crate::protocol::resolve_scratch(scratch, rest).ok();
        let app = AppImages {
            prefix,
            resolve: &resolve,
        };
        assemble_standalone(
            "Doc",
            &img(src),
            "",
            Some(scratch),
            Some(scratch),
            Some(&app),
        )
        .0
    }

    /// An app address that was refused: no data, no app address, an empty `src`.
    fn emptied(html: &str) -> bool {
        html.contains(r#"src="""#) && !html.contains("data:") && !html.contains("localhost")
    }

    #[test]
    fn app_prefixed_image_inside_the_root_is_inlined() {
        let t = tree("app-inside");
        std::fs::create_dir_all(t.vault.join("my notes")).unwrap();
        std::fs::write(t.vault.join("my notes/p.png"), PNG).unwrap();
        std::fs::write(t.vault.join("my notes/a&b.png"), PNG).unwrap();
        for prefix in PREFIXES {
            for rest in [
                "sub/ok.png",
                "sub/../assets/pic.png",
                "%73ub/ok.png",
                "sub/ok.png?v=1",
                "assets/pic.png#x",
                "assets/pic.png?v=1#x",
                "my%20notes/p.png",
                "my%20notes/a%26b.png",
                "my%20notes/a&amp;b.png",
            ] {
                let html = export_plain(&t, prefix, &format!("{prefix}{rest}"), &t.vault);
                assert!(inlined(&html), "{prefix}{rest}: {html}");
                assert!(
                    !html.contains("localhost"),
                    "{prefix}{rest} kept the address"
                );
            }
        }
    }

    #[test]
    fn a_relative_src_with_an_escaped_ampersand_is_inlined() {
        let t = tree("relative-amp");
        std::fs::write(t.sub.join("a&b.png"), PNG).unwrap();
        let html = assemble_standalone(
            "Doc",
            &img("a&amp;b.png"),
            "",
            Some(&t.sub),
            Some(&t.sub),
            None,
        )
        .0;
        assert!(inlined(&html), "{html}");
    }

    #[test]
    fn lookalikes_of_the_app_address_stay_untouched() {
        let t = tree("app-lookalike");
        let lookalikes = [
            "http://marklet.localhost.evil.com/sub/ok.png",
            "http://marklet.localhost@evil.com/sub/ok.png",
            "http://marklet.localhost:80/sub/ok.png",
            "HTTP://MARKLET.LOCALHOST/sub/ok.png",
            " http://marklet.localhost/sub/ok.png",
            "https://marklet.localhost/sub/ok.png",
            "//marklet.localhost/sub/ok.png",
            "marklet://localhost.evil.com/sub/ok.png",
            "marklet://localhost@evil.com/sub/ok.png",
            "marklet://localhost:80/sub/ok.png",
            "MARKLET://LOCALHOST/sub/ok.png",
            " marklet://localhost/sub/ok.png",
        ];
        for prefix in PREFIXES {
            for src in lookalikes {
                let html = export_plain(&t, prefix, src, &t.vault);
                assert!(
                    html.contains(&format!("src=\"{src}\"")),
                    "{prefix} {src}: {html}"
                );
            }
        }
        // This build's address only: the other platform's spelling is not it.
        for (prefix, other) in [
            (WINDOWS_PREFIX, OTHER_PREFIX),
            (OTHER_PREFIX, WINDOWS_PREFIX),
        ] {
            let src = format!("{other}sub/ok.png");
            let html = export_plain(&t, prefix, &src, &t.vault);
            assert!(
                html.contains(&format!("src=\"{src}\"")),
                "{prefix} {src}: {html}"
            );
        }
    }

    #[test]
    fn an_app_prefixed_path_that_leaves_the_root_is_refused_and_emptied() {
        let t = tree("app-escape");
        std::fs::create_dir_all(t.vault.join("sub_evil")).unwrap();
        std::fs::write(t.vault.join("sub_evil/x.png"), PNG).unwrap();
        let secret = t.vault.join("secret.png");
        let plain = secret
            .to_str()
            .unwrap()
            .trim_start_matches(r"\\?\")
            .to_string();
        let slashed = plain.replace('\\', "/");
        let mut rests = vec![
            "../secret.png".to_string(),
            "%2e%2e/secret.png".to_string(),
            "%2E%2E%2fsecret.png".to_string(),
            "%252e%252e/secret.png".to_string(),
            "..%5Csecret.png".to_string(),
            "%5Csecret.png".to_string(),
            "%2Fsecret.png".to_string(),
            "/secret.png".to_string(),
            "C%3A/Windows/win.ini".to_string(),
            "C:/Windows/win.ini".to_string(),
            "ok.png::$DATA".to_string(),
            "../sub_evil/x.png".to_string(),
            "ok%00.png".to_string(),
            "ok%0a.png".to_string(),
            "ok%7F.png".to_string(),
            r"\\127.0.0.1\x\y.png".to_string(),
            plain.clone(),
            slashed.clone(),
            format!("file:///{}", slashed.trim_start_matches('/')),
            String::new(),
            "?v=1".to_string(),
            "&lt;/ok.png".to_string(),
        ];
        if cfg!(windows) {
            rests.extend(["CON", "NUL", "CON.png", "%5C%5C.%5Cpipe%5Cx"].map(String::from));
        }
        for prefix in PREFIXES {
            for rest in &rests {
                let html = export_plain(&t, prefix, &format!("{prefix}{rest}"), &t.sub);
                assert!(emptied(&html), "{prefix}{rest}: {html}");
            }
        }
    }

    #[test]
    fn a_folder_named_like_an_escape_is_not_what_the_escape_reaches() {
        let t = tree("app-literal");
        std::fs::create_dir_all(t.sub.join("%2e%2e")).unwrap();
        std::fs::write(t.sub.join("%2e%2e/secret.png"), PNG).unwrap();
        std::fs::create_dir_all(t.sub.join("&lt;")).unwrap();
        std::fs::write(t.sub.join("&lt;/ok.png"), PNG).unwrap();
        std::fs::write(t.sub.join("a&amp;b.png"), PNG).unwrap();
        for rest in [
            "%2e%2e/secret.png",
            "&lt;/ok.png",
            // one unescape and one decode, never a second of either
            "a&amp;amp;b.png",
        ] {
            let html = export_plain(
                &t,
                WINDOWS_PREFIX,
                &format!("{WINDOWS_PREFIX}{rest}"),
                &t.sub,
            );
            assert!(emptied(&html), "{rest}: {html}");
        }
    }

    #[test]
    fn only_images_are_inlined_on_both_branches() {
        let t = tree("app-image-only");
        for name in [".env", "notes.md", "secret.txt", "noext"] {
            std::fs::write(t.sub.join(name), "SECRET=1").unwrap();
            std::fs::write(t.vault.join(name), "SECRET=1").unwrap();
            for prefix in PREFIXES {
                let html = export_plain(&t, prefix, &format!("{prefix}{name}"), &t.sub);
                assert!(emptied(&html), "{prefix}{name}: {html}");
            }
            for src in [name.to_string(), format!("../{name}")] {
                let html =
                    assemble_standalone("Doc", &img(&src), "", Some(&t.sub), Some(&t.vault), None)
                        .0;
                assert!(!html.contains("data:"), "{src}: {html}");
                assert!(html.contains(&format!("src=\"{src}\"")), "{src}: {html}");
            }
        }
        let md = t.sub.join("doc.md");
        std::fs::write(&md, "![](.env)\n").unwrap();
        assert!(!export_file(&md).unwrap().contains("data:"));
    }

    #[test]
    fn avif_is_inlined_as_an_image_on_both_branches() {
        let t = tree("app-avif");
        std::fs::write(t.sub.join("a.avif"), PNG).unwrap();
        let app = export_plain(
            &t,
            WINDOWS_PREFIX,
            &format!("{WINDOWS_PREFIX}sub/a.avif"),
            &t.vault,
        );
        assert!(app.contains("data:image/avif;base64,"), "{app}");
        let relative =
            assemble_standalone("Doc", &img("a.avif"), "", Some(&t.sub), Some(&t.sub), None).0;
        assert!(relative.contains("data:image/avif;base64,"), "{relative}");
    }

    #[test]
    fn an_app_prefixed_link_pointing_out_of_the_root_is_refused() {
        let t = tree("app-link");
        link(&t.sub, "link", &t.base.join("out"));
        let html = export_plain(
            &t,
            WINDOWS_PREFIX,
            &format!("{WINDOWS_PREFIX}link/s.png"),
            &t.sub,
        );
        assert!(emptied(&html), "{html}");
    }

    #[cfg(unix)]
    #[test]
    fn an_app_prefixed_leaf_link_is_refused_even_inside_the_root() {
        let t = tree("app-leaf-link");
        std::os::unix::fs::symlink(t.sub.join("ok.png"), t.sub.join("alias.png")).unwrap();
        let scratch = t.sub.clone();
        let src = format!("{WINDOWS_PREFIX}{SCRATCH_ROUTE}alias.png");
        let html = export_note(&format!("{WINDOWS_PREFIX}{SCRATCH_ROUTE}"), &src, &scratch);
        assert!(emptied(&html), "{html}");
    }

    #[test]
    fn the_scratch_route_inlines_from_the_scratch_folder_and_nothing_outside_it() {
        let t = tree("app-scratch");
        let scratch = t.base.join("scratch");
        std::fs::create_dir_all(scratch.join("assets")).unwrap();
        std::fs::write(scratch.join("assets/untitled-1-1.png"), PNG).unwrap();
        std::fs::write(scratch.join("Untitled-1.md"), "note").unwrap();
        for plain in PREFIXES {
            let prefix = format!("{plain}{SCRATCH_ROUTE}");
            let run = |rest: &str| export_note(&prefix, &format!("{prefix}{rest}"), &scratch);
            for rest in ["assets/untitled-1-1.png", "assets/untitled-1-1.png?v=1"] {
                assert!(inlined(&run(rest)), "{prefix}{rest}");
            }
            for rest in [
                "../secret.png",
                "%2e%2e%2fsecret.png",
                "assets/../../outside.png",
                "%2Fsecret.png",
                "Untitled-1.md",
            ] {
                assert!(emptied(&run(rest)), "{prefix}{rest}");
            }
            // The plain route is not this note's address.
            let src = format!("{plain}assets/untitled-1-1.png");
            let html = export_note(&prefix, &src, &scratch);
            assert!(
                !inlined(&html) && html.contains(&format!("src=\"{src}\"")),
                "{html}"
            );
        }
    }

    #[test]
    fn assemble_standalone_does_not_inline_without_a_base_dir_and_a_root() {
        let t = tree("contain-none");
        let body = img("ok.png");
        for (base, root) in [(Some(&t.sub), None), (None, Some(&t.sub))] {
            let html = assemble_standalone(
                "Doc",
                &body,
                "",
                base.map(|p| p.as_path()),
                root.map(|p| p.as_path()),
                None,
            )
            .0;
            assert!(!inlined(&html));
        }
    }

    // Size caps. The files here are a few bytes: the caps are small instead.

    const PNG_LEN: u64 = PNG.len() as u64;

    fn caps(file: u64, total: u64) -> Caps {
        Caps { file, total }
    }

    /// `body` through `assemble_capped` over `t.sub`, no app address, with the
    /// count of images left out.
    fn capped(t: &Tree, body: &str, caps: &Caps) -> (String, usize) {
        assemble_capped("Doc", body, "", Some(&t.sub), Some(&t.sub), None, caps)
    }

    fn data_uris(html: &str) -> usize {
        html.matches("data:image/png;base64,").count()
    }

    #[test]
    fn a_relative_image_over_the_file_cap_stays_as_written() {
        let t = tree("cap-relative");
        let body = img("ok.png");

        let (html, skipped) = capped(&t, &body, &caps(PNG_LEN - 1, u64::MAX));
        assert!(!inlined(&html), "{html}");
        assert!(html.contains(r#"src="ok.png""#), "{html}");
        assert_eq!(skipped, 1);

        // The cap itself is allowed.
        let (at, skipped) = capped(&t, &body, &caps(PNG_LEN, u64::MAX));
        assert!(inlined(&at));
        assert_eq!(skipped, 0);
    }

    #[test]
    fn an_app_image_over_the_file_cap_is_emptied_and_one_at_it_is_inlined() {
        let t = tree("cap-app");
        for prefix in PREFIXES {
            let body = img(&format!("{prefix}sub/ok.png"));
            let (over, skipped) =
                export_plain_capped(&t, prefix, &body, &t.vault, &caps(PNG_LEN - 1, 1000));
            assert!(emptied(&over), "{prefix}: {over}");
            assert_eq!(skipped, 1, "{prefix}");
            let (at, skipped) =
                export_plain_capped(&t, prefix, &body, &t.vault, &caps(PNG_LEN, 1000));
            assert!(inlined(&at), "{prefix}: {at}");
            assert_eq!(skipped, 0, "{prefix}");
        }
    }

    #[test]
    fn once_the_total_is_spent_later_images_are_not_inlined() {
        let t = tree("cap-total");
        for name in ["b.png", "c.png"] {
            std::fs::write(t.sub.join(name), PNG).unwrap();
        }
        // Over the file cap, so refused and not counted against the total.
        std::fs::write(t.sub.join("big.png"), [9u8; 30]).unwrap();
        let body = [img("big.png"), img("ok.png"), img("b.png"), img("c.png")].concat();

        let (html, skipped) = capped(&t, &body, &caps(15, 2 * PNG_LEN));

        assert_eq!(data_uris(&html), 2, "{html}");
        // big.png (over the file cap) and c.png (the total is spent).
        assert_eq!(skipped, 2);
        assert!(html.contains(r#"src="big.png""#), "{html}");
        assert!(html.contains(r#"src="c.png""#), "{html}");
        assert!(!html.contains(r#"src="ok.png""#) && !html.contains(r#"src="b.png""#));
    }

    #[test]
    fn a_repeated_image_counts_against_the_total_every_time_it_is_emitted() {
        let t = tree("cap-repeat");
        let body = img("ok.png").repeat(3);

        let (html, skipped) = capped(&t, &body, &caps(100, 2 * PNG_LEN + 3));

        assert_eq!(data_uris(&html), 2, "{html}");
        assert_eq!(html.matches(r#"src="ok.png""#).count(), 1, "{html}");
        assert_eq!(skipped, 1, "one <img> left out, counted per <img>");
    }

    #[test]
    fn a_repeated_image_over_the_file_cap_counts_every_time() {
        let t = tree("cap-repeat-file");
        let body = img("ok.png").repeat(3);

        let (_, skipped) = capped(&t, &body, &caps(PNG_LEN - 1, u64::MAX));

        // The second and third use come from the cached refusal.
        assert_eq!(skipped, 3);
    }

    #[test]
    fn images_that_are_missing_unreadable_or_not_images_are_not_counted() {
        let t = tree("cap-not-counted");
        std::fs::write(t.sub.join("notes.txt"), "text").unwrap();
        let body = [
            img("ok.png"),
            img("gone.png"),
            img("notes.txt"),
            img("../../outside.png"),
            img("https://example.com/a.png"),
        ]
        .concat();

        let (html, skipped) = capped(&t, &body, &caps(100, u64::MAX));

        assert_eq!(data_uris(&html), 1, "{html}");
        assert_eq!(skipped, 0, "{html}");
    }

    #[test]
    fn an_app_image_that_does_not_resolve_is_not_counted() {
        let t = tree("cap-app-missing");
        let body = img(&format!("{WINDOWS_PREFIX}sub/gone.png"));
        let (html, skipped) =
            export_plain_capped(&t, WINDOWS_PREFIX, &body, &t.vault, &Caps::DEFAULT);
        assert!(emptied(&html), "{html}");
        assert_eq!(skipped, 0);
    }

    #[test]
    fn a_clean_export_counts_nothing() {
        let t = tree("cap-clean");
        let (html, skipped) = capped(&t, &img("ok.png").repeat(2), &Caps::DEFAULT);
        assert_eq!(data_uris(&html), 2, "{html}");
        assert_eq!(skipped, 0);
        // No image at all, and no root to read from.
        assert_eq!(
            assemble_standalone("Doc", "<p>x</p>", "", None, None, None).1,
            0
        );
    }

    #[test]
    fn an_app_image_that_no_longer_fits_the_total_is_emptied() {
        let t = tree("cap-total-app");
        let body = img(&format!("{WINDOWS_PREFIX}sub/ok.png")).repeat(2);
        let (html, skipped) =
            export_plain_capped(&t, WINDOWS_PREFIX, &body, &t.vault, &caps(100, PNG_LEN));
        assert_eq!(data_uris(&html), 1, "{html}");
        assert!(!html.contains("localhost"), "{html}");
        assert_eq!(html.matches(r#"src="""#).count(), 1, "{html}");
        assert_eq!(skipped, 1);
    }

    #[test]
    fn a_repeated_image_is_read_once() {
        let t = tree("cap-cache");
        let file = t.sub.join("ok.png");
        let caps = Caps::DEFAULT;
        let mut inliner = Inliner::new(&caps);

        let first = inliner.data_uri(&file, &t.sub).unwrap();
        // Same length, other bytes: a second read would give another URI.
        std::fs::write(
            &file,
            [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 1, 2, 3],
        )
        .unwrap();
        let second = inliner.data_uri(&file, &t.sub).unwrap();

        assert_eq!(first, second);
        assert_eq!(inliner.used, 2 * PNG_LEN);
        assert_eq!(inliner.skipped, 0);
    }

    #[test]
    fn a_cached_refusal_by_a_cap_counts_again() {
        let t = tree("cap-cache-refusal");
        let caps = caps(PNG_LEN - 1, u64::MAX);
        let mut inliner = Inliner::new(&caps);
        let file = t.sub.join("ok.png");

        assert!(inliner.data_uri(&file, &t.sub).is_none());
        assert!(inliner.data_uri(&file, &t.sub).is_none());
        assert_eq!(inliner.skipped, 2);
    }

    #[test]
    fn export_file_applies_the_caps() {
        let t = tree("cap-cli");
        let md = t.sub.join("doc.md");
        std::fs::write(&md, "![](ok.png)\n").unwrap();

        let over = export_file_capped(&md, &caps(PNG_LEN - 1, u64::MAX)).unwrap();
        assert!(
            !inlined(&over) && over.contains(r#"src="ok.png""#),
            "{over}"
        );

        let at = export_file_capped(&md, &caps(PNG_LEN, PNG_LEN)).unwrap();
        assert!(inlined(&at), "{at}");
    }
}
