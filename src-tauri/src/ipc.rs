//! The Rust/webview boundary. The **only** module that declares
//! `#[tauri::command]`.
//!
//! It stays thin on purpose: validate, then delegate. Logic in a command body
//! is a sign the logic is in the wrong module.
//!
//! The frontend holds no filesystem, shell or http permission (see
//! `capabilities/default.json`), so this surface plus [`crate::protocol`] is
//! everything an injected script could reach — which is the point. Widening the
//! capabilities file to make something easier undoes that in one line.
//!
//! See `.claude/skills/tauri-ipc/SKILL.md`.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, MutexGuard};

use serde::{Deserialize, Serialize};
use tauri::{Emitter, Manager};
use tauri_plugin_dialog::MessageDialogResult;

use crate::export::html::AppImages;
use crate::platform;
use crate::protocol::{self, AssetRoot};
use crate::render::{self, RenderOpts, RenderedDoc};
use crate::scratch;
use crate::store;
use crate::vault::{
    self,
    index::{Backlink, NoteMeta},
    scan::{Entry, ScanStats},
    search::{Hit, Query, SearchStats},
    IndexStats, VaultInfo, VaultState,
};

/// Why a command refused.
///
/// `Denied` specifically means path validation failed, and is deliberately not
/// folded into `Io`: the UI distinguishes "this file is missing" from "this
/// file is outside the vault", and so should anyone reading a log.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum IpcErrorKind {
    NotFound,
    Denied,
    Conflict,
    Io,
    Invalid,
}

#[derive(Debug, Clone, Serialize)]
pub struct IpcError {
    pub kind: IpcErrorKind,
    /// Human-readable, shown in the UI as written.
    pub message: String,
    pub path: Option<String>,
}

impl IpcError {
    pub(crate) fn new(kind: IpcErrorKind, message: impl Into<String>, path: Option<&Path>) -> Self {
        Self {
            kind,
            message: message.into(),
            path: path.map(|p| p.display().to_string()),
        }
    }
}

/// A document plus everything the window needs to display it.
#[derive(Debug, Serialize)]
pub struct OpenedDocument {
    pub path: String,
    /// The vault-relative path, when a vault is open and this file is inside
    /// it; `None` for a document opened on its own.
    ///
    /// The absolute `path` above is what the editor and the exporters need.
    /// Everything vault-shaped is keyed on the relative one — the index, the
    /// tree's rows, `backlinks_for` — and the webview had no way to produce it,
    /// so it was passing the absolute path to lookups that could never match.
    /// That is why the backlinks panel was empty for every note and why the
    /// open note was never highlighted in the tree.
    pub rel: Option<String>,
    pub title: String,
    /// A temporary note this run created, not yet saved anywhere of the user's.
    pub scratch: bool,
    #[serde(flatten)]
    pub doc: RenderedDoc,
}

/// Reads a file, resolves it, and points the asset scheme at its directory.
///
/// Shared with the boot path in [`crate::run`], which needs exactly this before
/// a window exists — so it takes plain values and returns a plain struct, with
/// no `tauri` types anywhere in its signature.
pub fn open_path(
    root: &AssetRoot,
    vault: Option<&VaultState>,
    path: &Path,
) -> Result<OpenedDocument, IpcError> {
    open_doc(root, vault, None, path)
}

/// [`open_path`] once there can be temporary notes: one is titled by its file
/// name, belongs to no vault and **never moves the asset root**, which stays on
/// whatever the user's own documents are being served from.
fn open_doc(
    root: &AssetRoot,
    vault: Option<&VaultState>,
    notes: Option<&ScratchNotes>,
    path: &Path,
) -> Result<OpenedDocument, IpcError> {
    let note = match notes {
        Some(notes) if notes.means_a_note(path) => Some(scratch_member(notes, path)?),
        _ => None,
    };
    let scratch = note.is_some();
    let resolved = match note {
        Some(resolved) => resolved,
        None => crate::webpath::canonicalize(path).map_err(|e| {
            IpcError::new(
                IpcErrorKind::NotFound,
                format!("could not open the file: {e}"),
                Some(path),
            )
        })?,
    };

    if !resolved.is_file() {
        return Err(IpcError::new(
            IpcErrorKind::Invalid,
            "that path is a directory, not a document",
            Some(&resolved),
        ));
    }

    let bytes = read_doc(&resolved, scratch).map_err(|e| {
        IpcError::new(
            IpcErrorKind::Io,
            format!("could not read the file: {e}"),
            Some(&resolved),
        )
    })?;

    // Images resolve relative to the document's own directory. When a vault is
    // open the root is already widened to the vault, and narrowing it here for
    // every note opened inside one would break `![](../assets/x.png)` — an
    // ordinary shape in a vault. `VaultState::open` owns that decision.
    if vault.is_none() && !scratch {
        if let Some(dir) = resolved.parent() {
            root.set(dir);
        }
    }

    // Wiki-links resolve through the vault index when there is one. Without a
    // vault every `[[Note]]` is unresolved, which is the correct answer rather
    // than a degraded one: a single file has no notion of a sibling note.
    let resolver = vault.map(|v| v.resolver());
    let base = if scratch {
        image_prefix(true)
    } else {
        asset_base(root, &resolved)
    };
    let doc = render::render(
        &bytes,
        RenderOpts {
            asset_base: Some(base.into()),
            wiki_resolver: resolver
                .as_ref()
                .map(|r| r as &dyn Fn(&str) -> Option<String>),
        },
    );

    Ok(OpenedDocument {
        scratch,
        // A heading typed into a note does not rename its tab.
        title: if scratch {
            file_title(&resolved)
        } else {
            document_title(&resolved, &doc)
        },
        rel: vault
            .filter(|_| !scratch)
            .and_then(|v| v.relative_of(&resolved)),
        path: resolved.display().to_string(),
        doc,
    })
}

/// The address the app serves a document's images from, whose end is a path under
/// the folder the image protocol serves for it: the scheme, and for a temporary
/// note its own route.
fn image_prefix(scratch: bool) -> String {
    if scratch {
        format!("{}{}", AssetRoot::url_prefix(), protocol::SCRATCH_ROUTE)
    } else {
        AssetRoot::url_prefix().to_string()
    }
}

/// What the renderer puts in front of a relative image path: the asset scheme
/// and the document's own directory under the served root.
///
/// Markdown paths are relative to the document, but the scheme serves the root,
/// which is the vault's when one is open. Without the directory, `pic.png` in
/// `notes/doc.md` would ask for `<vault>/pic.png`, a different file or none.
/// Beside the document (no vault) the directory is empty and the base is the
/// bare scheme.
fn asset_base(root: &AssetRoot, doc: &Path) -> String {
    let mut base = AssetRoot::url_prefix().to_string();
    let under_root = doc
        .parent()
        .zip(root.get())
        .and_then(|(dir, root)| dir.strip_prefix(root).ok().map(Path::to_path_buf));
    for part in under_root.iter().flat_map(|dir| dir.components()) {
        if let Some(name) = part.as_os_str().to_str() {
            base.push_str(&crate::webpath::percent_encode(name));
            base.push('/');
        }
    }
    base
}

/// The window title: the document's own H1 when it has one, else the filename.
///
/// A file called `index.md` whose first heading reads "Deployment runbook" is
/// far easier to find in a taskbar under the second name.
fn document_title(path: &Path, doc: &RenderedDoc) -> String {
    doc.outline
        .iter()
        .find(|h| h.level == 1)
        .map(|h| h.text.clone())
        .unwrap_or_else(|| file_title(path))
}

fn file_title(path: &Path) -> String {
    path.file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("Untitled")
        .to_string()
}

// --- temporary notes: who may touch what -------------------------------------

/// The temporary notes this run created, and the files their Save As dialogs
/// returned: the only documents outside the asset root a command may edit.
///
/// Both sets hold canonical paths and are filled **only on this side**. A path
/// gets in because Rust created the file or because the user answered a dialog,
/// never because the webview named it.
pub struct ScratchNotes {
    dir: PathBuf,
    issued: Mutex<HashSet<PathBuf>>,
    granted: Mutex<HashSet<PathBuf>>,
}

impl Default for ScratchNotes {
    fn default() -> Self {
        Self::at(std::env::temp_dir().join(scratch::DIR_NAME))
    }
}

/// Recovered from poisoning for the same reason [`PickedSave`] is.
fn lock(set: &Mutex<HashSet<PathBuf>>) -> MutexGuard<'_, HashSet<PathBuf>> {
    set.lock().unwrap_or_else(|e| e.into_inner())
}

impl ScratchNotes {
    /// Keeps the notes in `dir`, which is created with the first note.
    fn at(dir: PathBuf) -> Self {
        Self {
            dir,
            issued: Mutex::default(),
            granted: Mutex::default(),
        }
    }

    fn is_issued(&self, path: &Path) -> bool {
        lock(&self.issued).contains(path)
    }

    /// Whether `path` means a note, by its name or by what it resolves to.
    fn means_a_note(&self, path: &Path) -> bool {
        self.is_issued(path) || crate::webpath::canonicalize(path).is_ok_and(|c| self.is_issued(&c))
    }
}

fn denied(message: &str, path: &Path) -> IpcError {
    IpcError::new(IpcErrorKind::Denied, message, Some(path))
}

fn folder_error(e: std::io::Error, path: &Path) -> IpcError {
    IpcError::new(
        IpcErrorKind::Io,
        format!("could not prepare the temporary notes folder: {e}"),
        Some(path),
    )
}

/// The temp directory is shared between users on unix, so somebody else could
/// have made the folder first.
#[cfg(unix)]
fn owned_by_this_user(meta: &std::fs::Metadata) -> bool {
    use std::os::unix::fs::MetadataExt;
    extern "C" {
        fn geteuid() -> u32;
    }
    // SAFETY: `geteuid` takes nothing, cannot fail and touches no memory.
    meta.uid() == unsafe { geteuid() }
}

/// The Windows temp directory is already per user.
#[cfg(not(unix))]
fn owned_by_this_user(_: &std::fs::Metadata) -> bool {
    true
}

/// A folder notes may live in: a real directory, not a link or a junction, and
/// this user's own.
fn trusted_dir(dir: &Path) -> Result<(), IpcError> {
    if std::fs::symlink_metadata(dir)
        .is_ok_and(|m| scratch::is_plain_dir(&m) && owned_by_this_user(&m))
    {
        Ok(())
    } else {
        Err(denied(
            "the temporary notes folder is not one Marklet can trust",
            dir,
        ))
    }
}

/// The scratch folder and, once there is one, its `assets`. Asked again before
/// every use, not only when they are made.
fn trusted_scratch(dir: &Path) -> Result<(), IpcError> {
    trusted_dir(dir)?;
    let assets = dir.join(ASSET_DIR);
    if assets.symlink_metadata().is_ok() {
        trusted_dir(&assets)?;
    }
    Ok(())
}

/// Creates `dir` private to this user if it is not there, and checks it either
/// way. Permissions are only tightened once the folder is known to be ours.
fn private_dir(dir: &Path) -> Result<(), IpcError> {
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(dir).map_err(|e| folder_error(e, dir))?;
    trusted_dir(dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))
            .map_err(|e| folder_error(e, dir))?;
    }
    Ok(())
}

/// A note's `assets` folder, ready to be written into. Checked first, because
/// `create_dir_all` would happily write through a link.
fn note_assets(note: &Path) -> Result<(), IpcError> {
    match note.parent() {
        Some(dir) => private_dir(&dir.join(ASSET_DIR)),
        None => Err(denied("that is not a temporary note", note)),
    }
}

/// Creates the next temporary note and answers with its canonical path.
fn create_scratch(root: &AssetRoot, notes: &ScratchNotes) -> Result<String, IpcError> {
    private_dir(&notes.dir)?;
    // Resolved once it exists: `%TEMP%` is often an 8.3 short name, and every
    // comparison from here on is between canonical paths.
    let dir = crate::webpath::canonicalize(&notes.dir).map_err(|e| folder_error(e, &notes.dir))?;
    trusted_scratch(&dir)?;
    root.set_scratch(&dir);

    let note = scratch::create_note(&dir)
        .and_then(|note| crate::webpath::canonicalize(&note))
        .map_err(|e| {
            IpcError::new(
                IpcErrorKind::Io,
                format!("could not create the note: {e}"),
                Some(&dir),
            )
        })?;
    lock(&notes.issued).insert(note.clone());
    Ok(path_string(note))
}

/// Accepts `path` only as a note this run created that is still a plain file in
/// folders still ours. Asked before every read, write, move and delete.
///
/// The leaf is looked at **unresolved** first: a note swapped for a link would
/// otherwise canonicalize to wherever the link points.
fn scratch_member(notes: &ScratchNotes, path: &Path) -> Result<PathBuf, IpcError> {
    let missing = |e: std::io::Error| {
        IpcError::new(
            IpcErrorKind::NotFound,
            format!("could not open the file: {e}"),
            Some(path),
        )
    };
    let not_a_note = || denied("that is not a temporary note", path);

    let leaf = std::fs::symlink_metadata(path).map_err(missing)?;
    if !scratch::is_plain_file(&leaf) {
        return Err(not_a_note());
    }
    let resolved = crate::webpath::canonicalize(path).map_err(missing)?;
    if !notes.is_issued(&resolved) {
        return Err(not_a_note());
    }
    trusted_scratch(resolved.parent().ok_or_else(not_a_note)?)?;
    Ok(resolved)
}

/// How a document path from the webview becomes a file the editing commands may
/// touch: a temporary note of this run, a file its Save As dialog returned, or
/// anything [`resolve_inside`] allows. The flag is `true` for a note.
///
/// For `splice_range`, `read_source`, `save_pasted_image` and `pick_image`
/// only. A grant is for one exact file, never for its folder.
fn resolve_doc(
    root: &AssetRoot,
    notes: &ScratchNotes,
    path: &Path,
) -> Result<(PathBuf, bool), IpcError> {
    if notes.means_a_note(path) {
        return Ok((scratch_member(notes, path)?, true));
    }
    if let Ok(resolved) = crate::webpath::canonicalize(path) {
        if lock(&notes.granted).contains(&resolved) && resolved.is_file() {
            return Ok((resolved, false));
        }
    }
    Ok((resolve_inside(root, path)?, false))
}

/// The bytes of a resolved document. A note is read without following a link;
/// anything else as before, because a cloud-sync placeholder in a user's own
/// folder has to be followed.
fn read_doc(path: &Path, note: bool) -> std::io::Result<Vec<u8>> {
    if note {
        scratch::read_leaf(path)
    } else {
        std::fs::read(path)
    }
}

/// Where a note may be moved to, given what the Save As dialog returned.
fn save_target(scratch_dir: &Path, chosen: &Path, open: &[String]) -> Result<PathBuf, IpcError> {
    let invalid = |why: &str| IpcError::new(IpcErrorKind::Invalid, why, Some(chosen));
    let (Some(parent), Some(name)) = (chosen.parent(), chosen.file_name()) else {
        return Err(invalid("that is not a file name Marklet can use"));
    };
    let parent = crate::webpath::canonicalize(parent).map_err(|e| {
        IpcError::new(
            IpcErrorKind::NotFound,
            format!("could not open that folder: {e}"),
            Some(chosen),
        )
    })?;
    if parent.starts_with(scratch_dir) {
        return Err(invalid("choose a folder outside Marklet's temporary notes"));
    }

    let mut target = parent.join(name);
    if let Ok(meta) = target.symlink_metadata() {
        // A link would put the note somewhere the dialog never showed.
        if !meta.is_file() {
            return Err(denied("that name belongs to a folder or a link", &target));
        }
        // The name as the disk spells it, which is what open paths resolve to.
        target = crate::webpath::canonicalize(&target).map_err(|e| {
            IpcError::new(
                IpcErrorKind::Io,
                format!("could not check that file: {e}"),
                Some(chosen),
            )
        })?;
    }

    let is_target = |open: &String| {
        crate::webpath::canonicalize(Path::new(open)).unwrap_or_else(|_| PathBuf::from(open))
            == target
    };
    if open.iter().any(is_target) {
        return Err(invalid("that file is open in Marklet"));
    }
    Ok(target)
}

/// Moves the note at `path` to `chosen`, the Save As dialog's answer, and
/// grants the new file to the editing commands.
fn move_scratch(
    notes: &ScratchNotes,
    path: &Path,
    chosen: PathBuf,
    open: &[String],
) -> Result<String, IpcError> {
    let note = scratch_member(notes, path)?;
    let Some(scratch_dir) = note.parent() else {
        return Err(denied("that is not a temporary note", &note));
    };

    // A name without a Markdown extension gets `.md`. The dialog asked "replace
    // it?" only about the name it showed, so an extended one has to be free.
    let appended = !vault::scan::is_note(&chosen);
    let chosen = if appended {
        let mut name = chosen.into_os_string();
        name.push(".md");
        PathBuf::from(name)
    } else {
        chosen
    };

    let target = save_target(scratch_dir, &chosen, open)?;
    scratch::move_note(&note, &target, appended)?;
    lock(&notes.issued).remove(&note);

    let target = crate::webpath::canonicalize(&target).unwrap_or(target);
    lock(&notes.granted).insert(target.clone());
    Ok(path_string(target))
}

/// Deletes a validated note with its images and forgets it.
fn remove_note(notes: &ScratchNotes, note: &Path) -> Result<(), IpcError> {
    scratch::delete_note(note).map_err(|e| {
        IpcError::new(
            IpcErrorKind::Io,
            format!("could not delete the temporary note: {e}"),
            Some(note),
        )
    })?;
    lock(&notes.issued).remove(note);
    Ok(())
}

/// Deletes a note with **nothing in it**, and only that. `only_if_empty` makes
/// a note with text an ordinary `false` rather than a refusal.
fn discard(notes: &ScratchNotes, path: &Path, only_if_empty: bool) -> Result<bool, IpcError> {
    let note = scratch_member(notes, path)?;
    let len = note
        .symlink_metadata()
        .map_err(|e| {
            IpcError::new(
                IpcErrorKind::Io,
                format!("could not read the file: {e}"),
                Some(&note),
            )
        })?
        .len();
    if len > 0 {
        return if only_if_empty {
            Ok(false)
        } else {
            Err(IpcError::new(
                IpcErrorKind::Invalid,
                "a temporary note with text is deleted only from the unsaved changes dialog",
                Some(&note),
            ))
        };
    }
    remove_note(notes, &note)?;
    Ok(true)
}

/// The notes a Discard answer may delete, every one checked before any is
/// touched. A note already gone from disk still counts: its images remain.
fn listed_notes(notes: &ScratchNotes, paths: &[String]) -> Result<Vec<PathBuf>, IpcError> {
    paths
        .iter()
        .map(|path| {
            let path = Path::new(path);
            match scratch_member(notes, path) {
                Err(e) if e.kind == IpcErrorKind::NotFound && notes.is_issued(path) => {
                    if let Some(dir) = path.parent() {
                        trusted_scratch(dir)?;
                    }
                    Ok(path.to_path_buf())
                }
                other => other,
            }
        })
        .collect()
}

fn delete_listed(notes: &ScratchNotes, paths: &[String]) -> Result<(), IpcError> {
    for note in listed_notes(notes, paths)? {
        remove_note(notes, &note)?;
    }
    Ok(())
}

/// What is about to be closed, which decides how the buttons read.
#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum UnsavedKind {
    Tab,
    Window,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum UnsavedChoice {
    Save,
    Discard,
    Cancel,
}

impl UnsavedKind {
    /// The save, discard and cancel buttons, in that order.
    fn labels(self) -> [&'static str; 3] {
        match self {
            Self::Tab => ["Save", "Don't save", "Cancel"],
            Self::Window => ["Save all", "Discard and close", "Cancel"],
        }
    }
}

/// Only the two exact labels do anything. Escape, the close box, a platform
/// answering with a stock button and a dialog that failed all mean cancel.
fn unsaved_choice(kind: UnsavedKind, answer: MessageDialogResult) -> UnsavedChoice {
    let [save, discard, _] = kind.labels();
    match answer {
        MessageDialogResult::Custom(label) if label == save => UnsavedChoice::Save,
        MessageDialogResult::Custom(label) if label == discard => UnsavedChoice::Discard,
        _ => UnsavedChoice::Cancel,
    }
}

/// How many file names the prompt spells out before it counts the rest.
const PROMPT_NAMES: usize = 10;

/// The prompt's text. What a Discard would delete is listed first, taken from
/// the paths themselves, so the other names cannot push it off the list.
fn unsaved_message(kind: UnsavedKind, names: &[String], scratch_paths: &[String]) -> String {
    let mut rest: Vec<&str> = names.iter().map(String::as_str).collect();
    let mut listed: Vec<&str> = Vec::new();
    for path in scratch_paths {
        let name = Path::new(path)
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or(path);
        if let Some(at) = rest.iter().position(|n| *n == name) {
            rest.remove(at);
        }
        listed.push(name);
    }
    listed.extend(rest);

    let mut message = String::from(match kind {
        UnsavedKind::Tab => "Save changes before closing this tab?\n",
        UnsavedKind::Window => "Save changes before closing Marklet?\n",
    });
    for name in listed.iter().take(PROMPT_NAMES) {
        message.push('\n');
        // One name, one line.
        message.extend(name.chars().filter(|c| !c.is_control()).take(120));
    }
    if listed.len() > PROMPT_NAMES {
        message.push_str(&format!("\n… and {} more", listed.len() - PROMPT_NAMES));
    }
    message
}

/// The document an export reads. A temporary note sits outside the asset root,
/// so it is accepted only when the user picked where the export goes: the
/// default, beside the document, would be the scratch folder.
fn export_source(
    root: &AssetRoot,
    notes: &ScratchNotes,
    path: &Path,
    has_target: bool,
) -> Result<PathBuf, IpcError> {
    if has_target && notes.means_a_note(path) {
        return scratch_member(notes, path);
    }
    resolve_inside(root, path)
}

/// The folder an exported document's images must stay inside: what the image
/// protocol serves for it, which is the vault root or the document's folder, and
/// for a temporary note its own scratch folder.
fn export_root(root: &AssetRoot, notes: &ScratchNotes, resolved: &Path) -> Option<PathBuf> {
    if notes.means_a_note(resolved) {
        resolved.parent().map(Path::to_path_buf)
    } else {
        root.get()
    }
}

/// The standalone page for an export: the webview's body with its local images
/// inlined from inside [`export_root`], and how many images a size cap left out.
fn assemble_export(
    root: &AssetRoot,
    notes: &ScratchNotes,
    resolved: &Path,
    body_html: &str,
    extra_css: &str,
) -> (String, usize) {
    let title = resolved
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("Marklet document");
    let contain = export_root(root, notes, resolved);
    // The images the app rendered carry its own address: they are read back the
    // way the protocol would serve them, from the route of this kind of document.
    let scratch = notes.means_a_note(resolved);
    let prefix = image_prefix(scratch);
    let resolve = |rest: &str| -> Option<PathBuf> {
        let dir = contain.as_deref()?;
        if scratch {
            protocol::resolve_scratch(dir, rest).ok()
        } else if rest
            .trim_start_matches('/')
            .starts_with(protocol::SCRATCH_ROUTE)
        {
            // The protocol sends this to the temporary notes, not to a folder of that name.
            None
        } else {
            protocol::resolve(dir, rest).ok()
        }
    };
    crate::export::html::assemble_standalone(
        title,
        body_html,
        extra_css,
        resolved.parent(),
        contain.as_deref(),
        Some(&AppImages {
            prefix: &prefix,
            resolve: &resolve,
        }),
    )
}

/// Said outright rather than left to the asset-root check, which a vault holding
/// the temp directory would pass.
fn refuse_in_editor(notes: &ScratchNotes, path: &Path) -> Result<(), IpcError> {
    if notes.means_a_note(path) {
        return Err(denied(
            "Save the note first to open it in your editor",
            path,
        ));
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Commands
// ---------------------------------------------------------------------------
//
// Every command below is a thin wrapper: validate, delegate, return. The bodies
// stay short so this section can be read end to end as an audit of everything a
// compromised webview could reach — which is the entire reason the subsystems
// (store, vault, watch, platform) write plain functions and this file wraps
// them, rather than each declaring its own commands where they would be
// scattered across four modules.

/// The app data directory, or an error a user can act on.
///
/// Every store command needs it and none of them should each invent their own
/// failure message for the same missing directory.
/// Runs a slow, blocking job off the main thread.
///
/// **A synchronous Tauri command runs on the main thread**, which is the same
/// thread that draws the window — the reason `export_pdf` and the file pickers
/// are `async`. `scan_vault` and `index_vault` were not, and both walk the
/// whole folder: measured on a tree of 1 976 notes, the walk alone is 1 358 ms
/// and the parse another 865 ms, all of it with the window frozen. On NTFS,
/// with a virus scanner in the path, it is several times that.
///
/// `async` alone is not enough either: an `async fn` whose body blocks holds a
/// runtime worker for the duration. The work has to go to a blocking pool, and
/// what comes back has to be flattened — a join error is a panic in the job,
/// not a failure of the job.
async fn blocking<T, F>(job: F) -> Result<T, IpcError>
where
    F: FnOnce() -> Result<T, IpcError> + Send + 'static,
    T: Send + 'static,
{
    match tauri::async_runtime::spawn_blocking(job).await {
        Ok(result) => result,
        Err(e) => Err(IpcError::new(
            IpcErrorKind::Io,
            format!("that did not finish: {e}"),
            None,
        )),
    }
}

fn data_dir(app: &tauri::AppHandle) -> Result<PathBuf, IpcError> {
    app.path().app_data_dir().map_err(|e| {
        IpcError::new(
            IpcErrorKind::Io,
            format!("no application data directory: {e}"),
            None,
        )
    })
}

#[tauri::command]
pub fn open_document(
    path: String,
    root: tauri::State<'_, AssetRoot>,
    vault: tauri::State<'_, VaultState>,
    notes: tauri::State<'_, ScratchNotes>,
) -> Result<OpenedDocument, IpcError> {
    let vault_ref = vault.is_open().then_some(&*vault);
    open_doc(&root, vault_ref, Some(&notes), &PathBuf::from(path))
}

// --- settings and reading position (P3) ------------------------------------

#[tauri::command]
pub fn read_settings(app: tauri::AppHandle) -> Result<store::Settings, IpcError> {
    Ok(store::read_settings(&data_dir(&app)?))
}

#[tauri::command]
pub fn write_settings(app: tauri::AppHandle, settings: store::Settings) -> Result<(), IpcError> {
    let dir = data_dir(&app)?;
    store::write_settings(&dir, &settings).map_err(|e| {
        IpcError::new(
            IpcErrorKind::Io,
            format!("could not save settings: {e}"),
            None,
        )
    })
}

#[tauri::command]
pub fn reading_position(
    app: tauri::AppHandle,
    path: String,
) -> Result<Option<store::ReadingPosition>, IpcError> {
    Ok(store::reading_position(&data_dir(&app)?, &path))
}

#[tauri::command]
pub fn record_reading_position(
    app: tauri::AppHandle,
    path: String,
    line: usize,
) -> Result<(), IpcError> {
    let dir = data_dir(&app)?;
    // `store` takes the timestamp rather than reading the clock itself, which
    // is what makes its LRU eviction testable. The boundary is where the real
    // clock belongs.
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    store::record_reading_position(&dir, &path, line, now).map_err(|e| {
        IpcError::new(
            IpcErrorKind::Io,
            format!("could not save the reading position: {e}"),
            None,
        )
    })
}

// --- vault (P5) -------------------------------------------------------------

#[tauri::command]
pub fn open_vault(
    path: String,
    root: tauri::State<'_, AssetRoot>,
    vault: tauri::State<'_, VaultState>,
) -> Result<VaultInfo, IpcError> {
    vault.open(&root, &PathBuf::from(path))
}

#[tauri::command]
pub fn close_vault(vault: tauri::State<'_, VaultState>) {
    vault.close();
}

/// Walks the vault, streaming batches of entries as it goes.
///
/// Streamed rather than returned whole because a 5,000-note vault must show a
/// tree before the walk finishes. The final stats come back as the return
/// value, so the caller can tell "still going" from "done and empty".
#[tauri::command]
pub async fn scan_vault(
    app: tauri::AppHandle,
    window: tauri::WebviewWindow,
) -> Result<ScanStats, IpcError> {
    blocking(move || {
        let vault = app.state::<VaultState>();
        let stats =
            vault.scan(&mut |batch: &[Entry]| window.emit("vault-scan-progress", batch).is_ok())?;
        let _ = window.emit("vault-scan-done", &stats);
        Ok(stats)
    })
    .await
}

#[tauri::command]
pub async fn index_vault(
    app: tauri::AppHandle,
    window: tauri::WebviewWindow,
) -> Result<IndexStats, IpcError> {
    // The cache directory was computed here and then thrown away — `reindex`
    // was called with `None`, so every open re-read and re-parsed every note
    // in the folder. Measured on a 1 976-note tree: 865 ms without it, 126 ms
    // with it warm.
    let cache = data_dir(&app)?.join("cache");

    blocking(move || {
        let vault = app.state::<VaultState>();
        vault.reindex(Some(&cache), &mut |progress| {
            window.emit("vault-index-progress", progress).is_ok()
        })
    })
    .await
}

/// One streamed search hit, tagged with the search that produced it.
///
/// Mirrored by `SearchResult` in `src/lib/ipc.ts`; the field names are the
/// contract.
#[derive(serde::Serialize, Clone)]
struct SearchResultEvent<'a> {
    id: u64,
    hit: &'a Hit,
}

/// Streams search hits as they are found.
///
/// The generation id is the cancellation mechanism: typing another character
/// starts a new search, and the old one stops emitting as soon as it notices it
/// is no longer current. Without it a fast typist accumulates searches that all
/// keep walking the vault.
#[tauri::command]
pub fn search_vault(
    window: tauri::WebviewWindow,
    vault: tauri::State<'_, VaultState>,
    query: Query,
) -> Result<SearchStats, IpcError> {
    let id = vault.begin_search();
    let stats = vault.search(&query, &mut |hit: &Hit| {
        if !vault.search_is_current(id) {
            return false;
        }
        // A named struct, not a `(id, hit)` tuple. A tuple serializes as a
        // JSON *array*, and `src/lib/ipc.ts` declares this payload as
        // `{ id, hit }` — so the destructuring on the other side produced
        // `undefined` for every hit and the results list stayed empty while
        // the summary line said how many there were.
        window
            .emit("search-result", SearchResultEvent { id, hit })
            .is_ok()
    })?;
    if vault.search_is_current(id) {
        let _ = window.emit("search-done", &stats);
    }
    Ok(stats)
}

#[tauri::command]
pub fn resolve_wikilink(vault: tauri::State<'_, VaultState>, target: String) -> Option<NoteMeta> {
    vault.resolve(&target)
}

#[tauri::command]
pub fn backlinks_for(vault: tauri::State<'_, VaultState>, note: String) -> Vec<Backlink> {
    vault.backlinks_for(&note)
}

/// Opens a note by its vault-relative path.
///
/// Separate from `open_document` because the frontend never learns absolute
/// paths for vault notes — resolution stays on this side of the boundary, which
/// is also what keeps it inside the vault root.
#[tauri::command]
pub fn open_note(
    rel: String,
    root: tauri::State<'_, AssetRoot>,
    vault: tauri::State<'_, VaultState>,
    notes: tauri::State<'_, ScratchNotes>,
) -> Result<OpenedDocument, IpcError> {
    let path = vault.resolve_path(&rel)?;
    open_doc(&root, Some(&vault), Some(&notes), &path)
}

// --- editing (P7) -----------------------------------------------------------

/// What a successful splice leaves behind.
///
/// The new length, and nothing else: it is the client's next `expected_len`,
/// so an editor that saves twice in a row never has to re-read the file to
/// stay in step with it.
#[derive(Debug, Clone, Copy, Serialize)]
pub struct Spliced {
    /// The file's length in bytes **after** the splice.
    pub len: usize,
}

/// Replaces the bytes in `[start_byte, end_byte)` of `path` with `replacement`.
///
/// **This is the entire write path, and it never rewrites a whole file.** Every
/// byte outside the range is copied through untouched, which is what makes a
/// hand-aligned table or a reference-link block elsewhere in the document
/// survive an edit verbatim — round-trip fidelity as a property of the
/// architecture rather than as a quality of a serializer. There is no
/// serializer; the document is markdown text from the moment it is read to the
/// moment it is written.
///
/// `expected_len` is the length the client believed the file had when it
/// computed the range. A mismatch means the file changed underneath — the
/// watcher and the editor genuinely race, an external `git checkout` or a
/// second editor is an ordinary event, and applying a stale range to changed
/// bytes would silently destroy someone's work. That case returns
/// [`IpcErrorKind::Conflict`] and the frontend re-reads and retries.
///
/// Plain values and a plain return, like [`open_path`]: the command below is
/// the only part that knows `tauri` exists, and this part is unit-testable
/// without a window.
pub fn splice(
    root: &AssetRoot,
    notes: &ScratchNotes,
    path: &Path,
    start_byte: usize,
    end_byte: usize,
    replacement: &str,
    expected_len: usize,
) -> Result<Spliced, IpcError> {
    // Canonicalize, then check — never the other way round. The reasoning, and
    // the shared implementation, are in `resolve_doc` and `resolve_inside`.
    let (resolved, note) = resolve_doc(root, notes, path)?;

    let bytes = read_doc(&resolved, note).map_err(|e| {
        IpcError::new(
            IpcErrorKind::Io,
            format!("could not read the file: {e}"),
            Some(&resolved),
        )
    })?;

    if bytes.len() != expected_len {
        return Err(IpcError::new(
            IpcErrorKind::Conflict,
            "the file changed on disk since it was read",
            Some(&resolved),
        ));
    }

    // A range that no longer fits is stale for the same reason a length
    // mismatch is, so it is the same answer rather than `Invalid`: the client
    // recovers from both by re-reading.
    if start_byte > end_byte || end_byte > bytes.len() {
        return Err(IpcError::new(
            IpcErrorKind::Conflict,
            "the edited range no longer fits the file",
            Some(&resolved),
        ));
    }

    // Splicing at a byte that is not a character boundary would write a file
    // that is no longer UTF-8 — the one way this command could corrupt a
    // document rather than merely refuse to change it.
    let text = std::str::from_utf8(&bytes).map_err(|_| {
        IpcError::new(
            IpcErrorKind::Invalid,
            "that file is not UTF-8 and cannot be edited here",
            Some(&resolved),
        )
    })?;
    if !text.is_char_boundary(start_byte) || !text.is_char_boundary(end_byte) {
        return Err(IpcError::new(
            IpcErrorKind::Invalid,
            "the edited range splits a character",
            Some(&resolved),
        ));
    }

    let mut out = Vec::with_capacity(bytes.len() - (end_byte - start_byte) + replacement.len());
    out.extend_from_slice(&bytes[..start_byte]);
    out.extend_from_slice(replacement.as_bytes());
    out.extend_from_slice(&bytes[end_byte..]);
    let len = out.len();

    // Temp file in the same directory, then rename over the target — the same
    // reasoning as `store::write_json_atomic`, applied to something far less
    // replaceable than a preferences file: a process killed between `create`
    // and the last `write` would otherwise leave the user's document
    // truncated.
    let name = resolved
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("document.md");
    let tmp = resolved.with_file_name(format!("{name}.marklet-tmp-{}", std::process::id()));
    std::fs::write(&tmp, &out).map_err(|e| {
        IpcError::new(
            IpcErrorKind::Io,
            format!("could not write the file: {e}"),
            Some(&resolved),
        )
    })?;
    if let Err(e) = std::fs::rename(&tmp, &resolved) {
        // Best effort, and deliberately ignored: reporting the rename failure
        // matters more than reporting a failure to clean up after it.
        let _ = std::fs::remove_file(&tmp);
        return Err(IpcError::new(
            IpcErrorKind::Io,
            format!("could not save the file: {e}"),
            Some(&resolved),
        ));
    }

    Ok(Spliced { len })
}

/// `snake_case` arguments so the payload spells the command exactly as
/// `.claude/skills/tauri-ipc/SKILL.md` documents it, rather than relying on
/// Tauri's camelCase conversion to be remembered correctly at the one call
/// site in `src/lib/ipc.ts`.
#[tauri::command(rename_all = "snake_case")]
pub fn splice_range(
    path: String,
    start_byte: usize,
    end_byte: usize,
    replacement: String,
    expected_len: usize,
    root: tauri::State<'_, AssetRoot>,
    notes: tauri::State<'_, ScratchNotes>,
) -> Result<Spliced, IpcError> {
    splice(
        &root,
        &notes,
        &PathBuf::from(path),
        start_byte,
        end_byte,
        &replacement,
        expected_len,
    )
}

// --- reading, pasting, revealing, exporting (W5 close) -----------------------

/// Canonicalizes `path` and refuses anything outside the asset root.
///
/// The order is canonicalize-then-check, the same as [`crate::protocol::resolve`]
/// and for the same reason: screening the raw string first is a bypass waiting
/// for a symlink. The allowed root is whatever the asset scheme is already
/// serving — the open document's own directory, or the vault root when one is
/// open — so nothing here can reach a file the webview could not already read
/// through `marklet://`.
fn resolve_inside(root: &AssetRoot, path: &Path) -> Result<PathBuf, IpcError> {
    let resolved = crate::webpath::canonicalize(path).map_err(|e| {
        IpcError::new(
            IpcErrorKind::NotFound,
            format!("could not open the file: {e}"),
            Some(path),
        )
    })?;

    if !resolved.is_file() {
        return Err(IpcError::new(
            IpcErrorKind::Invalid,
            "that path is a directory, not a document",
            Some(&resolved),
        ));
    }

    let base = root.get().ok_or_else(|| {
        IpcError::new(
            IpcErrorKind::Denied,
            "no document is open, so there is nothing to write to",
            Some(&resolved),
        )
    })?;
    if !resolved.starts_with(&base) {
        return Err(IpcError::new(
            IpcErrorKind::Denied,
            "that file is outside the open document's folder",
            Some(&resolved),
        ));
    }

    Ok(resolved)
}

/// The markdown source of an open document, byte-for-byte.
///
/// Not [`crate::render::decode`]: the editor's whole guarantee is that what it
/// writes back through [`splice`] differs from what it read only where the user
/// typed. Handing it a *re-encoded* copy of a Windows-1252 or UTF-16 file would
/// make the first save rewrite the entire document into UTF-8 — a change nobody
/// asked for, in a file they may share with a tool that cannot read it. So a
/// file that is not already UTF-8 is not editable, and says so, rather than
/// being silently converted.
#[tauri::command]
pub fn read_source(
    path: String,
    root: tauri::State<'_, AssetRoot>,
    notes: tauri::State<'_, ScratchNotes>,
) -> Result<String, IpcError> {
    source_of(&root, &notes, &PathBuf::from(path))
}

fn source_of(root: &AssetRoot, notes: &ScratchNotes, path: &Path) -> Result<String, IpcError> {
    let (resolved, note) = resolve_doc(root, notes, path)?;
    let bytes = read_doc(&resolved, note).map_err(|e| {
        IpcError::new(
            IpcErrorKind::Io,
            format!("could not read the file: {e}"),
            Some(&resolved),
        )
    })?;

    String::from_utf8(bytes).map_err(|_| {
        IpcError::new(
            IpcErrorKind::Invalid,
            "this file is not UTF-8, so it can be read but not edited",
            Some(&resolved),
        )
    })
}

/// The image formats a paste is allowed to produce, and their extensions.
///
/// Mirrors `IMAGE_TYPES` in `src/lib/edit/paste.ts`. An allowlist rather than
/// "whatever extension the webview sent": the extension becomes a real filename
/// on disk, and `ext` arriving as `..\\..\\autorun` or `php` must not be the
/// thing that decides it.
const PASTE_EXTENSIONS: &[&str] = &["png", "jpg", "gif", "webp", "svg", "avif"];

/// Where pasted images go, relative to the document. Mirrors `ASSET_DIR`.
pub(crate) const ASSET_DIR: &str = "assets";

/// The document's own name reduced to something safe on NTFS and readable
/// everywhere. The same shape as the render core's heading slug, and the same
/// rules as `documentSlug()` in `src/lib/edit/paste.ts`.
pub(crate) fn document_slug(stem: &str) -> String {
    let mut slug = String::with_capacity(stem.len());
    for ch in stem.chars() {
        if ch.is_ascii_alphanumeric() {
            slug.push(ch.to_ascii_lowercase());
        } else if !slug.ends_with('-') {
            slug.push('-');
        }
    }
    let trimmed = slug.trim_matches('-');
    if trimmed.is_empty() {
        "image".to_string()
    } else {
        trimmed.to_string()
    }
}

/// The first index not already taken under `slug` in `dir`.
///
/// Counts past the highest rather than filling the first gap: a deleted
/// `notes-2.png` must not have its name handed to a different picture, because
/// another note may still link to it and would then silently show the wrong
/// image.
pub(crate) fn next_asset_index(dir: &Path, slug: &str) -> usize {
    let mut highest = 0usize;
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 1;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        let lower = name.to_ascii_lowercase();
        let Some(rest) = lower.strip_prefix(&format!("{slug}-")) else {
            continue;
        };
        let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
        if digits.is_empty() || !rest[digits.len()..].starts_with('.') {
            continue;
        }
        if let Ok(n) = digits.parse::<usize>() {
            highest = highest.max(n);
        }
    }
    highest + 1
}

/// Writes clipboard image bytes beside the document and returns the relative
/// markdown-ready path.
///
/// `snake_case` for the same reason [`splice_range`] uses it: the payload spells
/// the command the way `.claude/skills/tauri-ipc/SKILL.md` documents it.
#[tauri::command(rename_all = "snake_case")]
pub fn save_pasted_image(
    doc_path: String,
    bytes: Vec<u8>,
    ext: String,
    root: tauri::State<'_, AssetRoot>,
    notes: tauri::State<'_, ScratchNotes>,
) -> Result<String, IpcError> {
    save_image(&root, &notes, &PathBuf::from(doc_path), &bytes, &ext)
}

fn save_image(
    root: &AssetRoot,
    notes: &ScratchNotes,
    doc: &Path,
    bytes: &[u8],
    ext: &str,
) -> Result<String, IpcError> {
    let ext = ext.to_ascii_lowercase();
    if !PASTE_EXTENSIONS.contains(&ext.as_str()) {
        return Err(IpcError::new(
            IpcErrorKind::Invalid,
            format!("{ext} is not an image format Marklet saves"),
            None,
        ));
    }

    let (resolved, note) = resolve_doc(root, notes, doc)?;
    if note {
        note_assets(&resolved)?;
    }
    let (target, relative) = asset_target(&resolved, &ext)?;

    std::fs::write(&target, bytes).map_err(|e| {
        IpcError::new(
            IpcErrorKind::Io,
            format!("could not save the image: {e}"),
            Some(&target),
        )
    })?;

    Ok(relative)
}

/// Where the next image of `doc` goes: the file to write, and the path to put
/// in the markdown. Creates the assets folder.
///
/// The path uses forward slashes on every platform: it goes into markdown,
/// where a backslash is an escape character, not a separator.
fn asset_target(doc: &Path, ext: &str) -> Result<(PathBuf, String), IpcError> {
    let parent = doc.parent().ok_or_else(|| {
        IpcError::new(
            IpcErrorKind::Invalid,
            "that document has no folder to save an image into",
            Some(doc),
        )
    })?;

    let dir = parent.join(ASSET_DIR);
    std::fs::create_dir_all(&dir).map_err(|e| {
        IpcError::new(
            IpcErrorKind::Io,
            format!("could not create the assets folder: {e}"),
            Some(&dir),
        )
    })?;

    let slug = document_slug(doc.file_stem().and_then(|s| s.to_str()).unwrap_or("image"));
    let name = format!("{slug}-{}.{ext}", next_asset_index(&dir, &slug));
    Ok((dir.join(&name), format!("{ASSET_DIR}/{name}")))
}

/// What the image picker offers and `place_image` accepts. Wider than
/// [`PASTE_EXTENSIONS`] by `jpeg`: a file keeps the name its owner gave it.
pub(crate) const PICK_EXTENSIONS: &[&str] = &["png", "jpg", "jpeg", "gif", "webp", "svg", "avif"];

/// `to` as a path relative to the directory `from`, with forward slashes, or
/// `None` when there is none (another drive) or a part is not valid UTF-8.
///
/// Both arguments must already be canonical: this compares components and
/// looks at nothing on disk.
fn relative_path(from: &Path, to: &Path) -> Option<String> {
    let a: Vec<_> = from.components().collect();
    let b: Vec<_> = to.components().collect();
    let common = a.iter().zip(&b).take_while(|(x, y)| x == y).count();
    if common == 0 {
        return None;
    }

    let mut parts: Vec<&str> = vec![".."; a.len() - common];
    for part in &b[common..] {
        parts.push(part.as_os_str().to_str()?);
    }
    Some(parts.join("/"))
}

/// The markdown path for an image the user picked.
///
/// **Always relative to the document, never absolute.** The asset scheme in
/// [`crate::protocol`] refuses an absolute path and anything outside the
/// open folder (the document's own, or the vault's), so an absolute address
/// would be written into the file and never render. An image already inside
/// that folder is referenced where it is, with `../` where it sits above the
/// document. One from anywhere else is copied into the document's assets
/// folder first, exactly as a pasted image is, and referenced there.
fn place_image(root: Option<&Path>, doc: &Path, picked: &Path) -> Result<String, IpcError> {
    let picked = crate::webpath::canonicalize(picked).map_err(|e| {
        IpcError::new(
            IpcErrorKind::NotFound,
            format!("could not open the image: {e}"),
            Some(picked),
        )
    })?;

    let ext = picked
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase)
        .filter(|e| PICK_EXTENSIONS.contains(&e.as_str()))
        .ok_or_else(|| {
            IpcError::new(
                IpcErrorKind::Invalid,
                "that file is not an image Marklet can show",
                Some(&picked),
            )
        })?;

    // The document has to be under that folder too: a file saved outside an
    // open vault cannot be served a path that climbs into it.
    if root
        .is_some_and(|root| picked.is_file() && picked.starts_with(root) && doc.starts_with(root))
    {
        if let Some(relative) = doc.parent().and_then(|dir| relative_path(dir, &picked)) {
            return Ok(relative);
        }
    }

    let (target, relative) = asset_target(doc, &ext)?;
    std::fs::copy(&picked, &target).map_err(|e| {
        IpcError::new(
            IpcErrorKind::Io,
            format!("could not copy the image beside the document: {e}"),
            Some(&target),
        )
    })?;
    Ok(relative)
}

/// [`place_image`] for the document the webview named. A temporary note always
/// gets its own copy: its images move or go with it, so notes share nothing.
fn place_picked(
    root: Option<&Path>,
    doc: &Path,
    note: bool,
    picked: &Path,
) -> Result<String, IpcError> {
    if note {
        note_assets(doc)?;
        return place_image(None, doc, picked);
    }
    place_image(root, doc, picked)
}

/// Asks the OS for an image and answers with the path to put in the markdown,
/// relative to the document; `None` when the user cancels.
///
/// The webview names the document and nothing else. Which file is chosen is the
/// user's answer in the OS dialog, and what is written and returned is decided
/// in [`place_image`] — see there for absolute versus relative.
#[tauri::command(rename_all = "snake_case")]
pub async fn pick_image(
    app: tauri::AppHandle,
    doc_path: String,
    root: tauri::State<'_, AssetRoot>,
    notes: tauri::State<'_, ScratchNotes>,
) -> Result<Option<String>, IpcError> {
    use tauri_plugin_dialog::DialogExt;

    let doc_path = PathBuf::from(doc_path);
    // Refused before a dialog opens.
    resolve_doc(&root, &notes, &doc_path)?;

    let picked = app
        .dialog()
        .file()
        .add_filter("Images", PICK_EXTENSIONS)
        .set_title("Insert an image")
        .blocking_pick_file();
    let Some(picked) = picked.and_then(|p| p.into_path().ok()) else {
        return Ok(None);
    };

    blocking(move || {
        // Asked again: the dialog stays open for as long as the user likes.
        let root = app.state::<AssetRoot>();
        let (doc, note) = resolve_doc(&root, &app.state::<ScratchNotes>(), &doc_path)?;
        place_picked(root.get().as_deref(), &doc, note, &picked)
    })
    .await
    .map(Some)
}

/// `MD_EDITOR` as `cli::parse` read it, held so [`reveal_in_editor`] can decide
/// which program to run without the webview naming one.
pub struct EditorSetting(pub Option<String>);

/// Opens the document in the user's editor at `line`:`column`.
///
/// **The webview names no program.** It says where the cursor is; everything
/// else — which editor, which arguments, in which order — is decided by
/// [`crate::editor`] from `MD_EDITOR` and a fixed table. See that module's doc
/// comment for why this is not a `(program, args)` command.
#[tauri::command]
pub fn reveal_in_editor(
    path: String,
    line: usize,
    column: usize,
    root: tauri::State<'_, AssetRoot>,
    notes: tauri::State<'_, ScratchNotes>,
    editor: tauri::State<'_, EditorSetting>,
) -> Result<String, IpcError> {
    let path = PathBuf::from(path);
    refuse_in_editor(&notes, &path)?;
    let resolved = resolve_inside(&root, &path)?;
    let candidates =
        crate::editor::candidates_for(editor.0.as_deref(), &resolved, line.max(1), column.max(1));

    crate::editor::reveal(&candidates).map_err(|e| {
        IpcError::new(
            IpcErrorKind::Io,
            format!("no editor started: {e}"),
            Some(&resolved),
        )
    })
}

/// The default file an export writes: beside the document, named after it.
///
/// This is what an export falls back to when the caller has not asked the user
/// where to save, so the keyboard shortcuts keep working without a dialog.
fn export_target(doc: &Path, extension: &str) -> Result<PathBuf, IpcError> {
    let stem = doc.file_stem().and_then(|s| s.to_str()).ok_or_else(|| {
        IpcError::new(
            IpcErrorKind::Invalid,
            "that document has no name to base an export on",
            Some(doc),
        )
    })?;
    let parent = doc.parent().ok_or_else(|| {
        IpcError::new(
            IpcErrorKind::Invalid,
            "that document has no folder to export into",
            Some(doc),
        )
    })?;
    Ok(parent.join(format!("{stem}.{extension}")))
}

/// The path [`pick_save`] last handed out, and the only one an export may be
/// asked to write to.
///
/// Both export commands write content the webview supplies, to a path the
/// webview supplies. Trusting `target` on its own would mean script execution
/// inside a rendered document could write a file of its choosing anywhere the
/// user can write — a shell profile, a startup entry — which is precisely what
/// invariant 4 exists to stop. The consent that makes an arbitrary path
/// acceptable is the *dialog*, not the argument, so what is remembered here is
/// the dialog's own answer.
///
/// Taken rather than read: one dialog authorises one write. A second export to
/// the same place asks again, which costs a keypress and removes the window in
/// which a remembered path is a capability lying around.
#[derive(Default)]
pub struct PickedSave(pub std::sync::Mutex<Option<PathBuf>>);

impl PickedSave {
    /// Remembers where the user just said to write.
    ///
    /// A poisoned lock is recovered from rather than panicked on: the only
    /// thing it guards is one `Option<PathBuf>`, which cannot be left half
    /// written, and an export is not worth taking the process down for.
    fn remember(&self, path: PathBuf) {
        *self.0.lock().unwrap_or_else(|e| e.into_inner()) = Some(path);
    }

    fn take(&self) -> Option<PathBuf> {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).take()
    }
}

/// Where an export is written: the path the user picked, or the default beside
/// the document.
///
/// A picked `target` is used verbatim and is deliberately *not* passed through
/// `resolve_inside` — the OS save dialog is the user's consent to that
/// location, and confining an export to the vault would make "choose where to
/// save" impossible. This is the one place the vault confinement is not
/// applied, which is exactly why it is not enough on its own: the path must
/// also be the one [`PickedSave`] is holding, so that the location came from a
/// dialog the user answered rather than from a string the webview composed.
/// The *source* `path` of both export commands is still `resolve_inside`-checked
/// as before.
fn export_destination(
    doc: &Path,
    extension: &str,
    target: Option<String>,
    picked: &PickedSave,
) -> Result<PathBuf, IpcError> {
    let Some(chosen) = target else {
        return export_target(doc, extension);
    };

    let chosen = PathBuf::from(chosen);
    match picked.take() {
        Some(allowed) if allowed == chosen => Ok(chosen),
        _ => Err(IpcError::new(
            IpcErrorKind::Denied,
            "that export location was not the one the save dialog returned",
            Some(&chosen),
        )),
    }
}

/// Prints the live, already-enriched document to a PDF, at `target` when the
/// caller has one from the save dialog and beside the document otherwise.
///
/// `async` deliberately: a synchronous Tauri command runs on the main thread,
/// and both platform print calls below must run *on* the webview's thread while
/// this one waits for them. Blocking the main thread to wait for work scheduled
/// onto the main thread is a deadlock; an async command runs on the async
/// runtime instead, so the wait is safe.
#[tauri::command]
pub async fn export_pdf(
    window: tauri::WebviewWindow,
    path: String,
    target: Option<String>,
    root: tauri::State<'_, AssetRoot>,
    notes: tauri::State<'_, ScratchNotes>,
    picked: tauri::State<'_, PickedSave>,
) -> Result<String, IpcError> {
    let resolved = export_source(&root, &notes, &PathBuf::from(path), target.is_some())?;
    let target = export_destination(&resolved, "pdf", target, &picked)?;

    let (tx, rx) = std::sync::mpsc::channel();
    let output = target.clone();
    window
        .with_webview(move |webview| {
            let _ = tx.send(print_platform_pdf(&webview, &output));
        })
        .map_err(|e| {
            IpcError::new(
                IpcErrorKind::Io,
                format!("could not reach the webview to print: {e}"),
                Some(&target),
            )
        })?;

    rx.recv()
        .map_err(|_| {
            IpcError::new(
                IpcErrorKind::Io,
                "the print call ended without reporting a result",
                Some(&target),
            )
        })?
        .map_err(|e| IpcError::new(IpcErrorKind::Io, e.to_string(), Some(&target)))?;

    Ok(target.display().to_string())
}

/// The one place a platform webview type is named outside [`crate::export::pdf`].
///
/// Both arms are a single call. Everything that could go wrong in a way worth
/// reading lives in `export/pdf.rs`, which `./scripts/check-windows.sh`
/// type-checks from Linux; keeping this wrapper to one line per platform is
/// what keeps the part that *cannot* be checked here trivially small.
#[cfg(windows)]
fn print_platform_pdf(
    webview: &tauri::webview::PlatformWebview,
    output: &Path,
) -> Result<(), crate::export::pdf::PdfError> {
    crate::export::pdf::windows::print_controller_to_pdf(&webview.controller(), output)
}

#[cfg(target_os = "linux")]
fn print_platform_pdf(
    webview: &tauri::webview::PlatformWebview,
    output: &Path,
) -> Result<(), crate::export::pdf::PdfError> {
    crate::export::pdf::linux::print_to_pdf(&webview.inner(), output)
}

#[cfg(not(any(windows, target_os = "linux")))]
fn print_platform_pdf(
    _webview: &tauri::webview::PlatformWebview,
    _output: &Path,
) -> Result<(), crate::export::pdf::PdfError> {
    crate::export::pdf::print_to_pdf()
}

/// What a successful HTML export leaves behind.
///
/// The path written, and how many images the size caps left out of the file, so
/// the status line can say so instead of the export looking complete.
#[derive(Debug, Clone, Serialize)]
pub struct ExportedHtml {
    /// The file that was written.
    pub path: String,
    /// Images left out because of a size cap, one per `<img>`. A missing,
    /// unreadable or non-image file is not counted.
    pub skipped_images: usize,
}

/// Writes the live, already-enriched document as one standalone HTML file, at
/// `target` when the caller has one from the save dialog and beside the
/// document otherwise.
///
/// The body arrives from the webview because that is the only place KaTeX and
/// Mermaid have run — `export_file` in `export/html.rs` renders the same
/// document without them, which is what `MD_HTML=1` gets and why the two paths
/// exist separately. Images are inlined here, in Rust, against the document's
/// own directory: the webview cannot read the filesystem and must not start.
///
/// Runs off the main thread: reading and encoding the images and writing the file
/// can take long, and a synchronous command would freeze the window meanwhile.
/// The images are capped (`export/html.rs`): one over a cap is left out, not an
/// error, and the reply counts them in `skipped_images`.
#[tauri::command(rename_all = "snake_case")]
pub async fn export_html(
    app: tauri::AppHandle,
    path: String,
    body_html: String,
    extra_css: String,
    target: Option<String>,
) -> Result<ExportedHtml, IpcError> {
    blocking(move || {
        let root = app.state::<AssetRoot>();
        let notes = app.state::<ScratchNotes>();
        let picked = app.state::<PickedSave>();
        let resolved = export_source(&root, &notes, &PathBuf::from(path), target.is_some())?;
        let target = export_destination(&resolved, "html", target, &picked)?;

        let (document, skipped_images) =
            assemble_export(&root, &notes, &resolved, &body_html, &extra_css);

        std::fs::write(&target, document).map_err(|e| {
            IpcError::new(
                IpcErrorKind::Io,
                format!("could not write the export: {e}"),
                Some(&target),
            )
        })?;

        Ok(ExportedHtml {
            path: target.display().to_string(),
            skipped_images,
        })
    })
    .await
}
/// Opens `url` in the user's browser.
///
/// **A link is not navigation.** Without this, clicking an `http` link in a
/// document navigates the *application's own webview* to that page: the app is
/// replaced by a website, with no address bar and no back button, and the
/// document the user was reading is gone. That is also the shape of an attack
/// — a markdown file that quietly replaces the app with a page that looks like
/// it — so the frontend intercepts every external link and sends it here
/// instead.
///
/// Only `http` and `https`. The scheme allowlist is the whole security of this
/// command: the handler on the other side is the operating system's, and on
/// Windows a registered protocol handler can be an arbitrary program with
/// arbitrary arguments. `file:` would open Explorer at a path of the
/// document's choosing; `ms-msdt:` was a remote-code-execution chain for
/// years. Neither the webview nor a markdown file gets to pick which handler
/// runs, so anything that is not plain web browsing is refused here.
///
/// The URL is *not* otherwise inspected. Nothing is shelled out — see
/// `platform::open_external` — so there is no metacharacter to escape and no
/// second parser to disagree with the first.
#[tauri::command]
pub fn open_external(url: String) -> Result<String, IpcError> {
    let scheme = url
        .split_once("://")
        .map(|(scheme, _)| scheme.to_ascii_lowercase());

    match scheme.as_deref() {
        Some("http") | Some("https") => {}
        _ => {
            return Err(IpcError::new(
                IpcErrorKind::Denied,
                "only http and https links can be opened",
                None,
            ))
        }
    }

    platform::open_external(&url)
        .map(str::to_string)
        .map_err(|e| {
            IpcError::new(
                IpcErrorKind::Io,
                format!("could not open that link: {e}"),
                None,
            )
        })
}

/// When the process started, so first paint can be timed against it.
///
/// One clock, on the Rust side. Timing this in the webview would measure from
/// `performance.timeOrigin`, which is when the *webview* was created — after
/// WebView2 initialisation, which is most of what is being measured.
pub struct StartedAt(pub std::time::Instant, pub std::sync::atomic::AtomicBool);

/// Called by the frontend on the first frame that has the document in it.
///
/// **This is the number a person actually experiences**, and until now nothing
/// measured it. `boot-ms`, printed in `lib.rs`, stops when
/// `WebviewWindowBuilder::build()` returns — before the bundle has been
/// fetched, before Svelte has mounted, before a single pixel of the document
/// exists. It is a real number and it was gated, but it is not the wait.
///
/// Emitted once. The frontend calls this after a document swap as well, and
/// the second one is not a cold start.
#[tauri::command]
pub fn report_ready(started: tauri::State<'_, StartedAt>) {
    use std::sync::atomic::Ordering;

    if started.1.swap(true, Ordering::SeqCst) {
        return;
    }
    // stderr for the same reason as `boot-ms`: stdout belongs to `MD_HTML=1`.
    // `release.yml`'s cold-start gate greps this exact string.
    eprintln!("paint-ms={}", started.0.elapsed().as_millis());
}

// --- navigation (explorer, pickers) -----------------------------------------

/// One level of the folder tree.
///
/// Lazy on purpose: opening a single note roots the explorer at that note's
/// folder, which may be a home directory. `scan_vault` walks everything and is
/// what search needs; this is what the tree can actually show, and it is what
/// runs on open. See `vault::scan::list_dir`.
#[tauri::command]
pub fn list_dir(
    rel: String,
    depth: usize,
    root: tauri::State<'_, AssetRoot>,
    vault: tauri::State<'_, VaultState>,
) -> Result<Vec<Entry>, IpcError> {
    // The vault root when one is open, otherwise the asset root — which is the
    // open document's own folder. Both are already canonical, and both are
    // what `marklet://` is serving, so the explorer can never show a file the
    // rest of the app would refuse to load.
    let base = vault.root().or_else(|| root.get()).ok_or_else(|| {
        IpcError::new(
            IpcErrorKind::Denied,
            "nothing is open, so there is no folder to list",
            None,
        )
    })?;

    vault::scan::list_dir(&base, &rel, depth)
}

/// Asks the OS for a markdown file to open.
///
/// Blocking, and therefore `async`: a synchronous command runs on the main
/// thread, which is the thread the dialog needs in order to appear.
///
/// Returns `None` when the user cancels. Cancelling is a normal answer, not an
/// error — the caller does nothing and the app stays as it was.
#[tauri::command]
pub async fn pick_file(app: tauri::AppHandle) -> Result<Option<String>, IpcError> {
    use tauri_plugin_dialog::DialogExt;

    let picked = app
        .dialog()
        .file()
        .add_filter("Markdown", &["md", "markdown", "mdown", "mkd"])
        .set_title("Open a Markdown file")
        .blocking_pick_file();

    Ok(picked.and_then(|p| p.into_path().ok()).map(path_string))
}

/// Asks the OS for a folder to browse.
#[tauri::command]
pub async fn pick_folder(app: tauri::AppHandle) -> Result<Option<String>, IpcError> {
    use tauri_plugin_dialog::DialogExt;

    let picked = app
        .dialog()
        .file()
        .set_title("Open a folder")
        .blocking_pick_folder();

    Ok(picked.and_then(|p| p.into_path().ok()).map(path_string))
}

/// Asks the OS where to save an export, with `name` pre-filled and the dialog
/// filtered to `extension`.
///
/// `async` for the same reason as `pick_file`: a synchronous command runs on
/// the main thread, which is the thread the dialog needs in order to appear.
///
/// Returns `None` when the user cancels — a normal answer, not an error. The
/// path that comes back is what `export_pdf` and `export_html` take as their
/// `target`, and it is also remembered in [`PickedSave`]: an export is allowed
/// to write outside the vault *because* a dialog answered here said so, and
/// remembering the answer is what lets the export commands tell the two apart.
#[tauri::command]
pub async fn pick_save(
    app: tauri::AppHandle,
    name: String,
    extension: String,
    picked: tauri::State<'_, PickedSave>,
) -> Result<Option<String>, IpcError> {
    use tauri_plugin_dialog::DialogExt;

    let chosen = app
        .dialog()
        .file()
        .set_file_name(&name)
        .add_filter(extension.to_uppercase(), &[extension.as_str()])
        .set_title("Save export")
        .blocking_save_file();

    let Some(path) = chosen.and_then(|p| p.into_path().ok()) else {
        return Ok(None);
    };
    picked.remember(path.clone());
    Ok(Some(path_string(path)))
}

/// Creates an empty note in `parent` (vault-relative, empty for the root) and
/// answers with the row the explorer should show.
///
/// The base is the same one [`list_dir`] uses, so the explorer can only create
/// where it can already see. Everything else is decided in
/// [`vault::create::create_note`], which has no `tauri` in it.
#[tauri::command]
pub fn create_note(
    parent: String,
    name: String,
    root: tauri::State<'_, AssetRoot>,
    vault: tauri::State<'_, VaultState>,
) -> Result<Entry, IpcError> {
    let base = vault.root().or_else(|| root.get()).ok_or_else(|| {
        IpcError::new(
            IpcErrorKind::Denied,
            "nothing is open, so there is no folder to create a note in",
            None,
        )
    })?;

    vault::create::create_note(&base, &parent, &name)
}

// --- temporary notes -------------------------------------------------------

/// Creates an empty temporary note and answers with its path.
///
/// The webview supplies nothing at all: where the note goes and what it is
/// called are decided here.
#[tauri::command]
pub fn new_scratch(
    root: tauri::State<'_, AssetRoot>,
    notes: tauri::State<'_, ScratchNotes>,
) -> Result<String, IpcError> {
    create_scratch(&root, &notes)
}

/// Asks where a temporary note should be kept and moves it there with its
/// images. `None` when the user cancels, and then nothing has changed.
///
/// The webview says **which** note, never where it goes: that is the dialog's
/// answer. `open` is the documents it has open, which may not be overwritten
/// from under their tabs; it can only narrow what is accepted.
#[tauri::command]
pub async fn save_scratch_as(
    app: tauri::AppHandle,
    window: tauri::WebviewWindow,
    path: String,
    open: Vec<String>,
) -> Result<Option<String>, IpcError> {
    use tauri_plugin_dialog::DialogExt;

    let path = PathBuf::from(path);
    // Refused before a dialog opens.
    scratch_member(&app.state::<ScratchNotes>(), &path)?;

    blocking(move || {
        let chosen = app
            .dialog()
            .file()
            .set_parent(&window)
            .set_file_name("Untitled.md")
            .add_filter("Markdown", &["md", "markdown", "mdown", "mkd"])
            .set_title("Save note")
            .blocking_save_file();
        let Some(chosen) = chosen.and_then(|p| p.into_path().ok()) else {
            return Ok(None);
        };
        move_scratch(&app.state::<ScratchNotes>(), &path, chosen, &open).map(Some)
    })
    .await
}

/// Deletes a temporary note with nothing in it. `false` when it has text and
/// `only_if_empty` was asked for. A note with text is only ever deleted by
/// [`ask_unsaved`], after the user said so.
#[tauri::command(rename_all = "snake_case")]
pub fn discard_scratch(
    path: String,
    only_if_empty: bool,
    notes: tauri::State<'_, ScratchNotes>,
) -> Result<bool, IpcError> {
    discard(&notes, &PathBuf::from(path), only_if_empty)
}

/// The native Save / Don't save / Cancel question.
///
/// On a discard answer the notes in `scratch_paths` are deleted here, so that
/// the webview has no way to delete a note with text that skips the question.
/// They are checked before the dialog opens and again after it.
#[tauri::command(rename_all = "snake_case")]
pub async fn ask_unsaved(
    app: tauri::AppHandle,
    window: tauri::WebviewWindow,
    kind: UnsavedKind,
    names: Vec<String>,
    scratch_paths: Vec<String>,
) -> Result<UnsavedChoice, IpcError> {
    use tauri_plugin_dialog::{DialogExt, MessageDialogButtons, MessageDialogKind};

    listed_notes(&app.state::<ScratchNotes>(), &scratch_paths)?;

    blocking(move || {
        let [save, discard, cancel] = kind.labels().map(String::from);
        let answer = app
            .dialog()
            .message(unsaved_message(kind, &names, &scratch_paths))
            .title("Marklet")
            .kind(MessageDialogKind::Warning)
            .buttons(MessageDialogButtons::YesNoCancelCustom(
                save, discard, cancel,
            ))
            .parent(&window)
            .blocking_show_with_result();

        let choice = unsaved_choice(kind, answer);
        if choice == UnsavedChoice::Discard {
            delete_listed(&app.state::<ScratchNotes>(), &scratch_paths)?;
        }
        Ok(choice)
    })
    .await
}

/// Whether closing the window has to ask the webview first.
///
/// Off until the webview says there is something to lose, so one that crashed or
/// never booted cannot keep the window from closing.
#[derive(Default)]
pub struct CloseGuard(pub AtomicBool);

impl CloseGuard {
    pub fn armed(&self) -> bool {
        self.0.load(Ordering::SeqCst)
    }
}

#[tauri::command]
pub fn set_close_guard(on: bool, guard: tauri::State<'_, CloseGuard>) {
    guard.0.store(on, Ordering::SeqCst);
}

/// Closes the window for good. `destroy`, not `close`: no second close request,
/// so the guard does not have to be taken down first.
#[tauri::command]
pub fn close_window(window: tauri::WebviewWindow) -> Result<(), IpcError> {
    window.destroy().map_err(|e| {
        IpcError::new(
            IpcErrorKind::Io,
            format!("could not close the window: {e}"),
            None,
        )
    })
}

/// A picked path as the string the rest of the boundary speaks.
fn path_string(path: PathBuf) -> String {
    path.display().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn sandbox(name: &str, body: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("marklet-ipc-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join(name);
        fs::write(&path, body).unwrap();
        path
    }

    #[test]
    fn opens_a_document_and_titles_it_from_its_h1() {
        let path = sandbox("titled.md", "# Deployment runbook\n\nBody.\n");
        let opened = open_path(&AssetRoot::new(), None, &path).unwrap();
        assert_eq!(opened.title, "Deployment runbook");
        assert!(opened.doc.html.contains("Deployment runbook"));
    }

    /// `rel` is what every vault-shaped lookup is keyed on.
    ///
    /// It did not exist for one release, and the webview passed the absolute
    /// path to `backlinks_for` instead — which normalizes and strips the
    /// extension before looking the note up by its vault-relative name, so it
    /// matched nothing, for every note, in every vault.
    #[test]
    fn a_note_inside_an_open_vault_carries_its_vault_relative_path() {
        let dir = std::env::temp_dir().join(format!("marklet-rel-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("sub")).unwrap();
        fs::write(dir.join("sub/note.md"), "# Note\n").unwrap();

        let vault = VaultState::default();
        vault.open(&AssetRoot::new(), &dir).unwrap();

        let opened = open_path(&AssetRoot::new(), Some(&vault), &dir.join("sub/note.md")).unwrap();
        assert_eq!(
            opened.rel.as_deref(),
            Some("sub/note.md"),
            "forward slashes on every platform, because it is an identity"
        );

        // No vault, no relative path: a file opened on its own is not in one.
        let alone = sandbox("alone.md", "# Alone\n");
        assert_eq!(
            open_path(&AssetRoot::new(), None, &alone).unwrap().rel,
            None
        );
    }

    /// Markdown image paths are relative to the document, and the scheme serves
    /// the vault root: the base has to carry the folder in between.
    #[test]
    fn a_note_in_a_vault_folder_resolves_its_images_from_that_folder() {
        let dir = std::env::temp_dir().join(format!("marklet-base-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("my notes")).unwrap();
        fs::write(dir.join("top.md"), "![](pic.png)\n").unwrap();
        fs::write(dir.join("my notes/deep.md"), "![](pic.png)\n").unwrap();

        let root = AssetRoot::new();
        let vault = VaultState::default();
        vault.open(&root, &dir).unwrap();
        let prefix = AssetRoot::url_prefix();

        let top = open_path(&root, Some(&vault), &dir.join("top.md")).unwrap();
        assert!(top.doc.html.contains(&format!("src=\"{prefix}pic.png\"")));

        let deep = open_path(&root, Some(&vault), &dir.join("my notes/deep.md")).unwrap();
        assert!(
            deep.doc
                .html
                .contains(&format!("src=\"{prefix}my%20notes/pic.png\"")),
            "{}",
            deep.doc.html
        );
    }

    /// What the export gets from the webview is the opened body as it is, with
    /// the app's own address on every image: the export has to read those back.
    #[test]
    fn an_export_inlines_the_images_the_app_rendered() {
        let dir = std::env::temp_dir().join(format!("marklet-export-app-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("my notes")).unwrap();
        fs::write(dir.join("my notes/pic.png"), b"png").unwrap();
        fs::write(dir.join("secret.txt"), b"not an image").unwrap();
        fs::write(
            dir.join("my notes/deep.md"),
            "![](pic.png)\n\n![](../secret.txt)\n\n![](gone.png)\n",
        )
        .unwrap();

        let root = AssetRoot::new();
        let vault = VaultState::default();
        vault.open(&root, &dir).unwrap();
        let opened = open_path(&root, Some(&vault), &dir.join("my notes/deep.md")).unwrap();
        assert!(opened.doc.html.contains(AssetRoot::url_prefix()));

        let notes = ScratchNotes::at(dir.join("scratch"));
        let (html, skipped) =
            assemble_export(&root, &notes, Path::new(&opened.path), &opened.doc.html, "");
        assert_eq!(html.matches("data:image/png;base64,").count(), 1, "{html}");
        // The missing and the non-image file are not images a cap left out.
        assert_eq!(skipped, 0);
        assert!(!html.contains(AssetRoot::url_prefix()), "{html}");
    }

    /// The scratch route belongs to the temporary notes: a document in a vault
    /// never reaches it, not even a folder of the vault that has its name.
    #[test]
    fn a_saved_document_export_ignores_the_scratch_route() {
        let dir = std::env::temp_dir().join(format!("marklet-export-route-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("__marklet_scratch__/assets")).unwrap();
        fs::write(
            dir.join("__marklet_scratch__/assets/untitled-1-1.png"),
            b"png",
        )
        .unwrap();
        fs::write(dir.join("a.md"), "x\n").unwrap();

        let root = AssetRoot::new();
        let vault = VaultState::default();
        vault.open(&root, &dir).unwrap();
        let opened = open_path(&root, Some(&vault), &dir.join("a.md")).unwrap();

        let src = format!(
            "{}__marklet_scratch__/assets/untitled-1-1.png",
            AssetRoot::url_prefix()
        );
        let body = format!(r#"<img src="{src}" alt="">"#);
        let notes = ScratchNotes::at(dir.join("scratch"));
        let html = assemble_export(&root, &notes, Path::new(&opened.path), &body, "").0;
        assert!(
            !html.contains("data:") && !html.contains("localhost"),
            "{html}"
        );
    }

    #[test]
    fn falls_back_to_the_filename_without_an_h1() {
        let path = sandbox("plain.md", "Just a paragraph.\n");
        let opened = open_path(&AssetRoot::new(), None, &path).unwrap();
        assert_eq!(opened.title, "plain.md");
    }

    #[test]
    fn a_missing_file_is_not_found() {
        let err =
            open_path(&AssetRoot::new(), None, Path::new("/definitely/absent.md")).unwrap_err();
        assert_eq!(err.kind, IpcErrorKind::NotFound);
        assert!(err.path.is_some(), "the error names the path it refused");
    }

    #[test]
    fn a_directory_is_invalid_rather_than_io() {
        let path = sandbox("x.md", "x");
        let dir = path.parent().unwrap();
        let err = open_path(&AssetRoot::new(), None, dir).unwrap_err();
        assert_eq!(err.kind, IpcErrorKind::Invalid);
    }

    #[test]
    fn opening_a_document_points_the_asset_root_at_its_directory() {
        let path = sandbox("assets.md", "![x](./x.png)\n");
        let root = AssetRoot::new();
        open_path(&root, None, &path).unwrap();
        assert_eq!(
            root.get().unwrap(),
            path.parent().unwrap().canonicalize().unwrap()
        );
    }
}

#[cfg(test)]
mod splice_tests {
    use super::*;
    use std::fs;

    /// A sandbox per test name, with the asset root pointed at it — the state
    /// the app is in whenever a document is open, and the only state in which
    /// `splice` will write anything at all.
    fn sandbox(name: &str, body: &str) -> (AssetRoot, PathBuf) {
        let dir =
            std::env::temp_dir().join(format!("marklet-splice-{}-{name}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("doc.md");
        fs::write(&path, body).unwrap();

        let root = AssetRoot::new();
        root.set(&dir);
        (root, path)
    }

    fn read(path: &Path) -> String {
        fs::read_to_string(path).unwrap()
    }

    /// The write path with no temporary note issued, which is what every case
    /// here is about.
    fn splice(
        root: &AssetRoot,
        path: &Path,
        start_byte: usize,
        end_byte: usize,
        replacement: &str,
        expected_len: usize,
    ) -> Result<Spliced, IpcError> {
        super::splice(
            root,
            &ScratchNotes::default(),
            path,
            start_byte,
            end_byte,
            replacement,
            expected_len,
        )
    }

    /// The hand-aligned table from `tests/fixtures/table-aligned.md`'s shape:
    /// padding a human typed by eye, which no serializer would reproduce.
    const ALIGNED: &str = "\
# Report

| Component  | Installer | Loaded when     |
|:-----------|----------:|:---------------:|
| mermaid    |    750 KB | has a diagram   |
| katex      |    200 KB | has math        |
| codemirror |    180 KB | F2 / F3 / Ctrl+E|

Trailing paragraph, untouched.
";

    #[test]
    fn splices_a_range_and_reports_the_new_length() {
        let (root, path) = sandbox("basic", "hello world\n");
        let start = "hello ".len();
        let end = "hello world".len();

        let out = splice(&root, &path, start, end, "there", "hello world\n".len()).unwrap();

        assert_eq!(read(&path), "hello there\n");
        assert_eq!(out.len, "hello there\n".len());
    }

    /// The acceptance criterion, proved by diffing rather than by reading:
    /// editing ONE cell of a hand-aligned table leaves every other line of the
    /// file byte-identical. This is the whole reason there is no markdown
    /// serializer in this codebase.
    #[test]
    fn editing_one_table_cell_leaves_every_other_line_byte_identical() {
        let (root, path) = sandbox("aligned", ALIGNED);

        // The `200 KB` cell of the katex row, located by byte offset the way
        // the frontend locates it — from the source text, not from the DOM.
        let cell = "    200 KB";
        let start = ALIGNED.find(cell).unwrap();
        let end = start + cell.len();

        splice(&root, &path, start, end, "     63 KB", ALIGNED.len()).unwrap();

        let after = read(&path);
        let before_lines: Vec<&str> = ALIGNED.lines().collect();
        let after_lines: Vec<&str> = after.lines().collect();

        assert_eq!(
            before_lines.len(),
            after_lines.len(),
            "the splice must not add or remove a line"
        );

        let mut changed = Vec::new();
        for (i, (b, a)) in before_lines.iter().zip(after_lines.iter()).enumerate() {
            if b != a {
                changed.push(i);
            }
        }

        assert_eq!(changed.len(), 1, "exactly one line may differ: {changed:?}");
        assert_eq!(
            after_lines[changed[0]],
            "| katex      |     63 KB | has math        |"
        );

        // And the alignment the author typed by hand is still there, column
        // for column, on every row the edit did not touch.
        assert!(after.contains("| mermaid    |    750 KB | has a diagram   |"));
        assert!(after.contains("| codemirror |    180 KB | F2 / F3 / Ctrl+E|"));
        assert!(after.ends_with("Trailing paragraph, untouched.\n"));
    }

    #[test]
    fn an_insertion_is_a_zero_width_range() {
        let (root, path) = sandbox("insert", "ab\n");
        splice(&root, &path, 1, 1, "X", 3).unwrap();
        assert_eq!(read(&path), "aXb\n");
    }

    #[test]
    fn a_deletion_is_an_empty_replacement() {
        let (root, path) = sandbox("delete", "abc\n");
        splice(&root, &path, 1, 2, "", 4).unwrap();
        assert_eq!(read(&path), "ac\n");
    }

    #[test]
    fn a_file_that_changed_since_it_was_read_is_a_conflict() {
        let (root, path) = sandbox("conflict", "hello world\n");

        // Somebody else — a `git checkout`, a second editor, the watcher's own
        // source of truth — wrote the file after the frontend read it.
        fs::write(&path, "hello brave new world\n").unwrap();

        let err = splice(&root, &path, 6, 11, "there", "hello world\n".len()).unwrap_err();
        assert_eq!(err.kind, IpcErrorKind::Conflict);
        assert_eq!(
            read(&path),
            "hello brave new world\n",
            "a conflict must not write anything at all"
        );
    }

    #[test]
    fn a_range_past_the_end_of_the_file_is_a_conflict() {
        let (root, path) = sandbox("range", "short\n");
        let err = splice(&root, &path, 0, 999, "x", "short\n".len()).unwrap_err();
        assert_eq!(err.kind, IpcErrorKind::Conflict);
    }

    #[test]
    fn an_inverted_range_is_a_conflict() {
        let (root, path) = sandbox("inverted", "abcdef\n");
        let err = splice(&root, &path, 4, 2, "x", "abcdef\n".len()).unwrap_err();
        assert_eq!(err.kind, IpcErrorKind::Conflict);
    }

    #[test]
    fn splitting_a_multibyte_character_is_refused() {
        // "é" is two bytes. Offset 1 is inside it, and writing there would
        // produce a file that is no longer UTF-8.
        let body = "café\n";
        let (root, path) = sandbox("boundary", body);
        let err = splice(&root, &path, 4, 4, "x", body.len()).unwrap_err();
        assert_eq!(err.kind, IpcErrorKind::Invalid);
        assert_eq!(read(&path), body);
    }

    #[test]
    fn a_file_outside_the_open_document_folder_is_denied() {
        let (root, _path) = sandbox("denied-root", "inside\n");

        let outside_dir =
            std::env::temp_dir().join(format!("marklet-splice-outside-{}", std::process::id()));
        fs::create_dir_all(&outside_dir).unwrap();
        let outside = outside_dir.join("secret.md");
        fs::write(&outside, "not yours\n").unwrap();

        let err = splice(&root, &outside, 0, 0, "x", "not yours\n".len()).unwrap_err();
        assert_eq!(err.kind, IpcErrorKind::Denied);
        assert_eq!(read(&outside), "not yours\n");
    }

    #[test]
    fn traversal_out_of_the_open_folder_is_denied() {
        let (root, path) = sandbox("denied-traversal", "inside\n");
        // A path the frontend could plausibly send: relative traversal out of
        // the folder the asset root allows, aimed at a file that really exists
        // — so canonicalization SUCCEEDS and the containment check is what
        // refuses it. A target that did not exist would 404 before ever
        // reaching that branch and would prove nothing.
        let escape = path.parent().unwrap().join("../marklet-splice-escape.md");
        fs::write(&escape, "outside\n").unwrap();

        let err = splice(&root, &escape, 0, 0, "x", "outside\n".len()).unwrap_err();
        assert_eq!(err.kind, IpcErrorKind::Denied);
    }

    #[test]
    fn writing_with_no_document_open_is_denied() {
        let (_root, path) = sandbox("no-root", "hello\n");
        let empty = AssetRoot::new();
        let err = splice(&empty, &path, 0, 0, "x", "hello\n".len()).unwrap_err();
        assert_eq!(err.kind, IpcErrorKind::Denied);
    }

    #[test]
    fn a_missing_file_is_not_found() {
        let (root, path) = sandbox("missing", "x\n");
        let absent = path.with_file_name("absent.md");
        let err = splice(&root, &absent, 0, 0, "x", 0).unwrap_err();
        assert_eq!(err.kind, IpcErrorKind::NotFound);
    }

    #[test]
    fn no_temp_file_is_left_behind() {
        let (root, path) = sandbox("tmp", "hello\n");
        splice(&root, &path, 0, 5, "howdy", 6).unwrap();

        let leftovers: Vec<String> = fs::read_dir(path.parent().unwrap())
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().to_string())
            .filter(|n| n.contains(".marklet-tmp-"))
            .collect();
        assert!(leftovers.is_empty(), "left behind: {leftovers:?}");
    }
}

#[cfg(test)]
mod paste_and_export_tests {
    use super::*;

    /// The naming half of the paste path, which has no webview in it and so is
    /// testable here. Its mirror is `documentSlug()` / `nextAssetIndex()` in
    /// `src/lib/edit/paste.ts` — which deliberately no longer has one: naming
    /// the file is a privileged decision and lives on this side of the boundary
    /// alone, so these tests are the only place the rules are stated.
    #[test]
    fn a_slug_is_lowercase_hyphenated_and_never_empty() {
        assert_eq!(document_slug("My Notes"), "my-notes");
        assert_eq!(document_slug("a__b--c"), "a-b-c");
        assert_eq!(document_slug("  spaced  "), "spaced");
        assert_eq!(
            document_slug("日本語"),
            "image",
            "a name with no ASCII still needs a filename"
        );
        assert_eq!(document_slug(""), "image");
    }

    #[test]
    fn indexes_count_past_the_highest_rather_than_filling_gaps() {
        let dir = std::env::temp_dir().join(format!("marklet-assets-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        assert_eq!(
            next_asset_index(&dir, "note"),
            1,
            "an empty folder starts at 1"
        );

        std::fs::write(dir.join("note-1.png"), b"x").unwrap();
        std::fs::write(dir.join("note-3.png"), b"x").unwrap();
        // The gap at 2 is deliberate: another note may still link to the image
        // that used to be there, and handing its name to a different picture
        // would make that link show the wrong thing rather than nothing.
        assert_eq!(next_asset_index(&dir, "note"), 4);

        std::fs::write(dir.join("other-9.png"), b"x").unwrap();
        std::fs::write(dir.join("note-notanumber.png"), b"x").unwrap();
        assert_eq!(
            next_asset_index(&dir, "note"),
            4,
            "another slug is not this one"
        );

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn an_export_lands_beside_the_document_with_its_name() {
        let target = export_target(Path::new("/vault/notes/Release Plan.md"), "pdf").unwrap();
        assert_eq!(target, PathBuf::from("/vault/notes/Release Plan.pdf"));
    }

    #[test]
    fn a_picked_export_target_is_used_verbatim_even_outside_the_document_folder() {
        let doc = Path::new("/vault/notes/Release Plan.md");
        let chosen = "/home/someone/Desktop/handout.pdf".to_string();
        let picked = PickedSave::default();
        picked.remember(PathBuf::from(&chosen));
        assert_eq!(
            export_destination(doc, "pdf", Some(chosen.clone()), &picked).unwrap(),
            PathBuf::from(chosen)
        );
    }

    #[test]
    fn without_a_picked_target_an_export_falls_back_to_beside_the_document() {
        let doc = Path::new("/vault/notes/Release Plan.md");
        assert_eq!(
            export_destination(doc, "html", None, &PickedSave::default()).unwrap(),
            PathBuf::from("/vault/notes/Release Plan.html")
        );
    }

    #[test]
    fn an_export_target_the_save_dialog_never_returned_is_refused() {
        // The whole point: `target` arrives from the webview, and a rendered
        // document that got script execution must not be able to name its own
        // file. Only what a dialog answered is writable.
        let doc = Path::new("/vault/notes/Release Plan.md");
        let picked = PickedSave::default();
        picked.remember(PathBuf::from("/home/someone/Desktop/handout.pdf"));

        let error = export_destination(
            doc,
            "pdf",
            Some("/home/someone/.bashrc".to_string()),
            &picked,
        )
        .unwrap_err();
        assert!(matches!(error.kind, IpcErrorKind::Denied));
    }

    #[test]
    fn one_save_dialog_authorises_one_export() {
        // Taken, not read: a remembered path left lying around is a capability
        // the next document to run script inherits.
        let doc = Path::new("/vault/notes/Release Plan.md");
        let chosen = "/home/someone/Desktop/handout.pdf".to_string();
        let picked = PickedSave::default();
        picked.remember(PathBuf::from(&chosen));

        assert!(export_destination(doc, "pdf", Some(chosen.clone()), &picked).is_ok());
        assert!(export_destination(doc, "pdf", Some(chosen), &picked).is_err());
    }

    #[test]
    fn only_image_extensions_are_accepted() {
        // The extension becomes a real filename, so it is an allowlist rather
        // than whatever string the webview happened to send.
        for ok in PASTE_EXTENSIONS {
            assert!(PASTE_EXTENSIONS.contains(ok));
        }
        for bad in ["php", "exe", "", "..", "png/../x"] {
            assert!(
                !PASTE_EXTENSIONS.contains(&bad),
                "{bad} must not be writable"
            );
        }
    }
}

#[cfg(test)]
mod external_link_tests {
    use super::*;

    /// The scheme allowlist is the entire security of `open_external`: whatever
    /// survives it is handed to the operating system's registered handler,
    /// which on Windows can be an arbitrary program. These cases are the ones
    /// that must never get that far.
    #[test]
    fn only_http_and_https_are_openable() {
        for refused in [
            "file:///etc/passwd",
            "file://C:/Windows/System32/calc.exe",
            "ms-msdt:/id PCWDiagnostic",
            "javascript://example.com/%0aalert(1)",
            "data:text/html,<script>alert(1)</script>",
            "vbscript:msgbox(1)",
            "smb://attacker/share",
            "marklet://internal",
            "not a url at all",
            "",
        ] {
            let err = open_external(refused.to_string()).unwrap_err();
            assert_eq!(
                err.kind,
                IpcErrorKind::Denied,
                "{refused} must be refused, not attempted"
            );
        }
    }

    #[test]
    fn the_scheme_check_ignores_case_but_not_position() {
        // Upper-case schemes are legal and common in pasted URLs.
        assert!(!matches!(
            open_external("HTTPS://example.com".into()),
            Err(e) if e.kind == IpcErrorKind::Denied
        ));
        // A permitted scheme appearing later in the string is not a scheme.
        assert_eq!(
            open_external("file:///x?u=https://example.com".into())
                .unwrap_err()
                .kind,
            IpcErrorKind::Denied
        );
    }
}

/// What a newer release offers.
#[derive(Debug, Clone, Serialize)]
pub struct UpdateInfo {
    pub version: String,
    pub notes: Option<String>,
}

/// Asks the release manifest whether a newer version exists.
///
/// **Never called at launch.** The webview asks from an idle timer or from the
/// settings panel, so the network is not on the cold-start path. The manifest
/// URL and the public key that verifies the download both live in
/// `tauri.conf.json`, not here and not in the webview's reach: the frontend can
/// say "check", never "check *there*".
#[cfg(feature = "updater")]
#[tauri::command]
pub async fn check_update(app: tauri::AppHandle) -> Result<Option<UpdateInfo>, IpcError> {
    use tauri_plugin_updater::UpdaterExt;

    let updater = app.updater().map_err(update_error)?;
    let found = updater.check().await.map_err(update_error)?;
    Ok(found.map(|u| UpdateInfo {
        version: u.version,
        notes: u.body,
    }))
}

/// Downloads the update, verifies its signature, installs it and restarts.
///
/// The check is repeated rather than trusting an earlier one held by the
/// webview: what gets installed is whatever the manifest says *now*, verified
/// against the baked-in key, and a tampered artifact fails the verification
/// before anything is run.
#[cfg(feature = "updater")]
#[tauri::command]
pub async fn install_update(app: tauri::AppHandle) -> Result<(), IpcError> {
    use tauri_plugin_updater::UpdaterExt;

    let updater = app.updater().map_err(update_error)?;
    let Some(update) = updater.check().await.map_err(update_error)? else {
        return Err(IpcError::new(
            IpcErrorKind::NotFound,
            "there is no newer version",
            None,
        ));
    };
    update
        .download_and_install(|_, _| {}, || {})
        .await
        .map_err(update_error)?;
    // On Windows the installer ends this process itself; elsewhere it is ours to do.
    app.restart()
}

#[cfg(feature = "updater")]
fn update_error(e: tauri_plugin_updater::Error) -> IpcError {
    IpcError::new(IpcErrorKind::Io, format!("update failed: {e}"), None)
}

/// Lite carries no updater. The command exists so the handler list is the same
/// in both editions; it refuses, and the webview never calls it there.
#[cfg(not(feature = "updater"))]
#[tauri::command]
pub async fn check_update() -> Result<Option<UpdateInfo>, IpcError> {
    Err(not_in_this_edition())
}

#[cfg(not(feature = "updater"))]
#[tauri::command]
pub async fn install_update() -> Result<(), IpcError> {
    Err(not_in_this_edition())
}

#[cfg(not(feature = "updater"))]
fn not_in_this_edition() -> IpcError {
    IpcError::new(
        IpcErrorKind::Invalid,
        "updates are part of the full edition",
        None,
    )
}

#[cfg(test)]
mod pick_image_tests {
    use super::*;
    use std::fs;

    /// A fresh vault-shaped folder: `notes/doc.md`, `notes/pic.png`, `shared/logo.svg`.
    fn vault(name: &str) -> (PathBuf, PathBuf) {
        let root = std::env::temp_dir().join(format!("marklet-pick-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("notes")).unwrap();
        fs::create_dir_all(root.join("shared")).unwrap();
        fs::write(root.join("notes/doc.md"), "# Doc\n").unwrap();
        fs::write(root.join("notes/pic.png"), b"png").unwrap();
        fs::write(root.join("shared/logo.svg"), b"<svg/>").unwrap();
        let root = root.canonicalize().unwrap();
        (root.clone(), root.join("notes/doc.md"))
    }

    #[test]
    fn relative_path_walks_up_and_down_with_forward_slashes() {
        let r = Path::new("/v/notes");
        assert_eq!(
            relative_path(r, Path::new("/v/notes/a.png")).as_deref(),
            Some("a.png")
        );
        assert_eq!(
            relative_path(r, Path::new("/v/notes/img/a.png")).as_deref(),
            Some("img/a.png")
        );
        assert_eq!(
            relative_path(r, Path::new("/v/shared/a.png")).as_deref(),
            Some("../shared/a.png")
        );
        assert_eq!(
            relative_path(Path::new("/v/a/b/c"), Path::new("/v/x.png")).as_deref(),
            Some("../../../x.png")
        );
    }

    #[test]
    fn an_image_inside_the_open_folder_is_referenced_in_place() {
        let (root, doc) = vault("inside");
        let beside = place_image(Some(&root), &doc, &root.join("notes/pic.png")).unwrap();
        assert_eq!(beside, "pic.png");
        let above = place_image(Some(&root), &doc, &root.join("shared/logo.svg")).unwrap();
        assert_eq!(above, "../shared/logo.svg");
        assert!(!root.join("notes/assets").exists(), "nothing was copied");
    }

    #[test]
    fn an_image_outside_the_open_folder_is_copied_beside_the_document() {
        let (root, doc) = vault("outside");
        let elsewhere =
            std::env::temp_dir().join(format!("marklet-pick-elsewhere-{}", std::process::id()));
        fs::create_dir_all(&elsewhere).unwrap();
        let file = elsewhere.join("Holiday Photo.JPG");
        fs::write(&file, b"jpg").unwrap();

        // The root here is the document's own folder, as for a file opened alone.
        let narrow = root.join("notes");
        let relative = place_image(Some(&narrow), &doc, &file).unwrap();
        assert_eq!(relative, "assets/doc-1.jpg");
        assert_eq!(fs::read(narrow.join(&relative)).unwrap(), b"jpg");
        assert_eq!(
            place_image(Some(&narrow), &doc, &file).unwrap(),
            "assets/doc-2.jpg"
        );
    }

    /// A document saved outside the open vault: a path relative to it into the
    /// vault would be one the asset scheme cannot serve from there.
    #[test]
    fn a_document_outside_the_open_folder_gets_a_copy_not_a_climbing_path() {
        let (root, _) = vault("doc-outside");
        let narrow = root.join("shared");
        let doc = root.join("notes/doc.md");
        assert_eq!(
            place_image(Some(&narrow), &doc, &narrow.join("logo.svg")).unwrap(),
            "assets/doc-1.svg"
        );
    }

    #[test]
    fn a_file_that_is_not_an_image_is_refused() {
        let (root, doc) = vault("refused");
        let err = place_image(Some(&root), &doc, &doc).unwrap_err();
        assert_eq!(err.kind, IpcErrorKind::Invalid);
    }
}

#[cfg(test)]
mod scratch_tests {
    use super::*;
    use std::fs;
    use tauri_plugin_dialog::MessageDialogResult;

    /// A temp folder standing in for `%TEMP%` (`marklet-scratch` in it) beside
    /// the user's own `home`, and a registry pointed at the former. Never the
    /// real temp folder: a test must not touch the notes of a running Marklet.
    struct World {
        base: PathBuf,
        home: PathBuf,
        root: AssetRoot,
        notes: ScratchNotes,
    }

    fn world(name: &str) -> World {
        let base =
            std::env::temp_dir().join(format!("marklet-ipc-notes-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(base.join("home")).unwrap();
        let base = crate::webpath::canonicalize(&base).unwrap();
        World {
            home: base.join("home"),
            notes: ScratchNotes::at(base.join(crate::scratch::DIR_NAME)),
            root: AssetRoot::new(),
            base,
        }
    }

    impl World {
        /// A new temporary note holding `body`.
        fn note(&self, body: &str) -> (String, PathBuf) {
            let issued = create_scratch(&self.root, &self.notes).unwrap();
            fs::write(&issued, body).unwrap();
            (issued.clone(), PathBuf::from(issued))
        }

        fn scratch(&self) -> PathBuf {
            self.base.join(crate::scratch::DIR_NAME)
        }

        fn save(&self, note: &str, chosen: PathBuf) -> Result<String, IpcError> {
            move_scratch(&self.notes, Path::new(note), chosen, &[])
        }

        fn splice(&self, path: &Path, text: &str) -> Result<Spliced, IpcError> {
            let len = fs::read(path).map_or(0, |b| b.len());
            splice(&self.root, &self.notes, path, 0, 0, text, len)
        }
    }

    fn put(path: &Path, body: &str) {
        fs::write(path, body).unwrap();
    }

    fn text(path: &Path) -> String {
        fs::read_to_string(path).unwrap()
    }

    #[test]
    fn a_new_note_is_empty_canonical_and_numbered() {
        let w = world("new");
        let first = create_scratch(&w.root, &w.notes).unwrap();
        let second = create_scratch(&w.root, &w.notes).unwrap();

        assert_eq!(
            PathBuf::from(&first),
            crate::webpath::canonicalize(&w.scratch().join("Untitled-1.md")).unwrap()
        );
        assert!(second.ends_with("Untitled-2.md"), "{second}");
        assert_eq!(text(Path::new(&first)), "");
        assert_eq!(w.root.scratch().as_deref(), Path::new(&first).parent());
        assert_eq!(w.root.get(), None, "scratch never moves the asset root");
    }

    #[test]
    fn a_note_is_titled_by_its_file_name_and_leaves_the_asset_root_alone() {
        let w = world("open");
        let (_, note) = w.note("# A heading\n\n![](assets/untitled-1-1.png)\n");

        let opened = open_doc(&w.root, None, Some(&w.notes), &note).unwrap();
        assert!(opened.scratch);
        assert_eq!(opened.title, "Untitled-1.md");
        assert_eq!(opened.rel, None);
        let src = format!(
            "src=\"{}__marklet_scratch__/assets/untitled-1-1.png\"",
            AssetRoot::url_prefix()
        );
        assert!(opened.doc.html.contains(&src), "{}", opened.doc.html);
        assert_eq!(w.root.get(), None);

        put(&w.home.join("plain.md"), "# Plain\n");
        let plain = open_doc(&w.root, None, Some(&w.notes), &w.home.join("plain.md")).unwrap();
        assert!(!plain.scratch);
        assert_eq!(plain.title, "Plain");
        assert_eq!(w.root.get().as_ref(), Some(&w.home));

        open_doc(&w.root, None, Some(&w.notes), &note).unwrap();
        assert_eq!(w.root.get().as_ref(), Some(&w.home), "still the user's");
    }

    /// Membership is judged on the resolved path, so no spelling of an issued
    /// note is refused and none of anything else is accepted.
    #[test]
    fn membership_is_judged_on_the_canonical_path_whatever_the_spelling() {
        let w = world("spelling");
        let (_, note) = w.note("");
        let mut spellings = vec![
            note.clone(),
            note.parent().unwrap().join(".").join("Untitled-1.md"),
            w.scratch().join("assets").join("..").join("Untitled-1.md"),
        ];
        fs::create_dir_all(w.scratch().join("assets")).unwrap();
        if cfg!(windows) {
            // Without the `\\?\` prefix `canonicalize` adds, and in another case.
            let plain = note
                .to_str()
                .unwrap()
                .trim_start_matches(r"\\?\")
                .to_string();
            spellings.push(PathBuf::from(&plain));
            spellings.push(PathBuf::from(plain.to_uppercase()));
        }
        for spelling in spellings {
            let (resolved, scratch) = resolve_doc(&w.root, &w.notes, &spelling)
                .unwrap_or_else(|e| panic!("{}: {}", spelling.display(), e.message));
            assert_eq!((resolved, scratch), (note.clone(), true));
        }

        // In the folder but not issued by this run: a crash leftover.
        let leftover = w.scratch().join("Untitled-99.md");
        put(&leftover, "");
        let err = resolve_doc(&w.root, &w.notes, &leftover).unwrap_err();
        assert_eq!(err.kind, IpcErrorKind::Denied);
    }

    #[test]
    fn discard_outside_the_issued_notes_is_denied() {
        let w = world("outside");
        w.note("");
        let mine = w.home.join("empty.md");
        put(&mine, "");
        let leftover = w.scratch().join("Untitled-50.md");
        put(&leftover, "");
        let climbing = w.scratch().join("..").join("home").join("empty.md");

        for path in [&mine, &leftover, &climbing] {
            let err = discard(&w.notes, path, true).unwrap_err();
            assert_eq!(err.kind, IpcErrorKind::Denied, "{}", path.display());
            assert!(path.exists());
        }
    }

    #[test]
    fn discard_deletes_only_an_empty_note_and_only_its_own_images() {
        let w = world("discard");
        let (_, note) = w.note(" \n");
        let assets = w.scratch().join("assets");
        fs::create_dir_all(&assets).unwrap();
        put(&assets.join("untitled-1-1.png"), "mine");
        put(&assets.join("untitled-10-1.png"), "not mine");

        // Whitespace is text.
        assert!(!discard(&w.notes, &note, true).unwrap());
        let err = discard(&w.notes, &note, false).unwrap_err();
        assert_eq!(err.kind, IpcErrorKind::Invalid);
        assert_eq!(text(&note), " \n");
        assert!(assets.join("untitled-1-1.png").exists());

        put(&note, "");
        assert!(discard(&w.notes, &note, true).unwrap());
        assert!(!note.exists());
        assert!(!assets.join("untitled-1-1.png").exists());
        assert!(assets.join("untitled-10-1.png").exists());
        // A missing file is never reported as an empty one.
        assert_eq!(
            discard(&w.notes, &note, true).unwrap_err().kind,
            IpcErrorKind::NotFound
        );
    }

    #[test]
    fn a_discard_answer_deletes_exactly_the_listed_notes() {
        let w = world("listed");
        let (first, a) = w.note("one");
        let (second, b) = w.note("two");
        let mine = w.home.join("mine.md");
        put(&mine, "mine");

        delete_listed(&w.notes, &[first]).unwrap();
        assert!(!a.exists());
        assert!(b.exists());

        // One path that is not a note refuses the whole list.
        let err =
            delete_listed(&w.notes, &[second.clone(), mine.display().to_string()]).unwrap_err();
        assert_eq!(err.kind, IpcErrorKind::Denied);
        assert!(b.exists() && mine.exists());

        // A note something else already removed is not a reason to fail.
        fs::remove_file(&b).unwrap();
        delete_listed(&w.notes, &[second]).unwrap();
    }

    #[test]
    fn only_the_two_exact_custom_labels_are_not_cancel() {
        let custom = |label: &str| MessageDialogResult::Custom(label.to_string());
        let tab = |answer| unsaved_choice(UnsavedKind::Tab, answer);
        let window = |answer| unsaved_choice(UnsavedKind::Window, answer);

        assert_eq!(tab(custom("Save")), UnsavedChoice::Save);
        assert_eq!(tab(custom("Don't save")), UnsavedChoice::Discard);
        assert_eq!(window(custom("Save all")), UnsavedChoice::Save);
        assert_eq!(window(custom("Discard and close")), UnsavedChoice::Discard);

        for answer in [
            MessageDialogResult::Yes,
            MessageDialogResult::No,
            MessageDialogResult::Ok,
            MessageDialogResult::Cancel,
            custom("Cancel"),
            custom("save"),
            custom(""),
            custom("Save all"),
            custom("Discard and close"),
        ] {
            assert_eq!(tab(answer.clone()), UnsavedChoice::Cancel, "{answer:?}");
        }
        for answer in [
            custom("Save"),
            custom("Don't save"),
            custom("Cancel"),
            MessageDialogResult::Yes,
            MessageDialogResult::Cancel,
        ] {
            assert_eq!(window(answer.clone()), UnsavedChoice::Cancel, "{answer:?}");
        }
    }

    #[test]
    fn the_prompt_names_at_most_ten_and_always_what_it_may_delete() {
        let names: Vec<String> = (1..=13).map(|n| format!("file-{n}.md")).collect();
        let message = unsaved_message(
            UnsavedKind::Window,
            &names,
            &["/tmp/marklet-scratch/Untitled-4.md".to_string()],
        );
        assert!(message.contains("Untitled-4.md"), "{message}");
        assert!(message.contains("file-9.md"), "{message}");
        assert!(!message.contains("file-10.md"), "{message}");
        assert!(message.contains("and 4 more"), "{message}");

        let one = unsaved_message(
            UnsavedKind::Tab,
            &["Untitled-1.md".to_string()],
            &["/tmp/marklet-scratch/Untitled-1.md".to_string()],
        );
        assert_eq!(one.matches("Untitled-1.md").count(), 1, "{one}");

        // A name is one line: it cannot write the dialog's text.
        let forged = unsaved_message(UnsavedKind::Tab, &["a\n\nb".to_string()], &[]);
        assert!(forged.contains("ab"), "{forged}");
    }

    #[test]
    fn an_appended_name_that_exists_is_refused() {
        let w = world("appended");
        let (note, path) = w.note("mine");
        put(&w.home.join("taken.md"), "theirs");

        let err = w.save(&note, w.home.join("taken")).unwrap_err();
        assert_eq!(err.kind, IpcErrorKind::Invalid);
        assert_eq!(text(&w.home.join("taken.md")), "theirs");
        assert!(path.exists());

        let saved = w.save(&note, w.home.join("fresh")).unwrap();
        assert!(saved.ends_with("fresh.md"), "{saved}");
        assert_eq!(text(Path::new(&saved)), "mine");
        assert!(!path.exists());
    }

    #[test]
    fn a_name_the_dialog_confirmed_is_replaced() {
        let w = world("replaced");
        let (note, path) = w.note("new text");
        put(&w.home.join("old.md"), "old text");

        let saved = w.save(&note, w.home.join("old.md")).unwrap();
        assert_eq!(
            PathBuf::from(&saved),
            crate::webpath::canonicalize(&w.home.join("old.md")).unwrap()
        );
        assert_eq!(text(&w.home.join("old.md")), "new text");
        assert!(!path.exists());
        // The note is gone from the registry with its file.
        assert_eq!(
            w.save(&note, w.home.join("again.md")).unwrap_err().kind,
            IpcErrorKind::NotFound
        );
    }

    #[test]
    fn a_target_in_the_scratch_folder_or_open_in_marklet_is_refused() {
        let w = world("refused-target");
        let (note, path) = w.note("mine");
        fs::create_dir_all(w.scratch().join("assets")).unwrap();
        for inside in [
            w.scratch().join("kept.md"),
            w.scratch().join("assets/kept.md"),
            w.home
                .join("..")
                .join(crate::scratch::DIR_NAME)
                .join("kept.md"),
            path.clone(),
        ] {
            let err = w.save(&note, inside.clone()).unwrap_err();
            assert_eq!(err.kind, IpcErrorKind::Invalid, "{}", inside.display());
        }

        put(&w.home.join("open.md"), "being edited");
        let open = [w.home.join(".").join("open.md").display().to_string()];
        let err = move_scratch(&w.notes, &path, w.home.join("open.md"), &open).unwrap_err();
        assert_eq!(err.kind, IpcErrorKind::Invalid);
        assert_eq!(err.message, "that file is open in Marklet");
        assert_eq!(text(&w.home.join("open.md")), "being edited");

        fs::create_dir(w.home.join("folder.md")).unwrap();
        let err = w.save(&note, w.home.join("folder.md")).unwrap_err();
        assert_eq!(err.kind, IpcErrorKind::Denied);

        assert_eq!(text(&path), "mine");
        // And only an issued note can be the source of any of this.
        let theirs = w.home.join("open.md");
        let err = move_scratch(&w.notes, &theirs, w.home.join("copy.md"), &[]).unwrap_err();
        assert_eq!(err.kind, IpcErrorKind::Denied);
    }

    #[test]
    fn a_granted_save_as_path_can_be_edited_and_its_sibling_cannot() {
        let w = world("granted");
        let (note, path) = w.note("body\n");
        put(&w.home.join("sibling.md"), "sibling\n");
        let saved = PathBuf::from(w.save(&note, w.home.join("saved.md")).unwrap());

        // No asset root at all: the grant alone is what allows this.
        w.splice(&saved, "x ").unwrap();
        assert_eq!(text(&saved), "x body\n");
        assert_eq!(source_of(&w.root, &w.notes, &saved).unwrap(), "x body\n");

        let sibling = w.home.join("sibling.md");
        assert_eq!(
            w.splice(&sibling, "x").unwrap_err().kind,
            IpcErrorKind::Denied
        );
        assert!(source_of(&w.root, &w.notes, &sibling).is_err());
        assert_eq!(text(&sibling), "sibling\n");
        // The old place is not writable any more.
        assert_eq!(
            w.splice(&path, "x").unwrap_err().kind,
            IpcErrorKind::NotFound
        );
    }

    #[test]
    fn a_note_can_be_edited_while_a_vault_is_open() {
        let w = world("with-vault");
        put(&w.home.join("in-vault.md"), "# V\n");
        let vault = VaultState::default();
        vault.open(&w.root, &w.home).unwrap();
        let (_, note) = w.note("");

        let opened = open_doc(&w.root, Some(&vault), Some(&w.notes), &note).unwrap();
        assert!(opened.scratch);
        assert_eq!(opened.rel, None);
        w.splice(&note, "typed").unwrap();
        assert_eq!(source_of(&w.root, &w.notes, &note).unwrap(), "typed");
        assert_eq!(w.root.get().as_ref(), Some(&w.home));
    }

    #[test]
    fn images_of_a_note_are_always_its_own_copies() {
        let w = world("images");
        let (_, note) = w.note("");
        let pasted = save_image(&w.root, &w.notes, &note, b"png", "png").unwrap();
        assert_eq!(pasted, "assets/untitled-1-1.png");
        assert_eq!(fs::read(w.scratch().join(&pasted)).unwrap(), b"png");

        // Already inside the scratch folder, under a root that covers it: still
        // copied, so that discarding one note cannot break another.
        let again = place_picked(Some(&w.base), &note, true, &w.scratch().join(&pasted)).unwrap();
        assert_eq!(again, "assets/untitled-1-2.png");
    }

    /// Under a vault that happens to contain the temp folder, the asset-root
    /// check alone would let F4 through.
    #[test]
    fn a_note_is_never_handed_to_an_external_editor() {
        let w = world("editor");
        let (_, note) = w.note("");
        w.root.set(&w.base);
        let err = refuse_in_editor(&w.notes, &note).unwrap_err();
        assert_eq!(err.kind, IpcErrorKind::Denied);
        assert_eq!(err.message, "Save the note first to open it in your editor");
        put(&w.home.join("a.md"), "");
        refuse_in_editor(&w.notes, &w.home.join("a.md")).unwrap();
    }

    #[test]
    fn a_note_exports_only_to_a_target_the_user_picked() {
        let w = world("export");
        let (_, note) = w.note("x");
        assert_eq!(export_source(&w.root, &w.notes, &note, true).unwrap(), note);
        assert!(export_source(&w.root, &w.notes, &note, false).is_err());
        // Anything else still has to be under the asset root.
        put(&w.home.join("a.md"), "");
        assert!(export_source(&w.root, &w.notes, &w.home.join("a.md"), true).is_err());
    }

    #[test]
    fn an_export_keeps_its_images_inside_what_the_protocol_serves() {
        let w = world("export-root");
        let (_, note) = w.note("x");
        // A temporary note: its own scratch folder, never the asset root.
        w.root.set(&w.home);
        assert_eq!(export_root(&w.root, &w.notes, &note), Some(w.scratch()));

        // A document in a vault: the vault root, not the document's folder.
        fs::create_dir_all(w.home.join("sub")).unwrap();
        let doc = w.home.join("sub").join("b.md");
        put(&doc, "");
        assert_eq!(export_root(&w.root, &w.notes, &doc), Some(w.home.clone()));
    }

    #[test]
    fn a_note_export_inlines_its_own_images_and_only_from_the_scratch_route() {
        let w = world("export-images");
        let (_, note) = w.note("x");
        fs::create_dir_all(w.scratch().join("assets")).unwrap();
        put(&w.scratch().join("assets/untitled-1-1.png"), "png");
        fs::create_dir_all(w.home.join("assets")).unwrap();
        put(&w.home.join("assets/untitled-1-1.png"), "png");
        w.root.set(&w.home);

        let img = |src: String| format!(r#"<img src="{src}" alt="">"#);
        let export = |body: String| assemble_export(&w.root, &w.notes, &note, &body, "").0;

        let own = export(img(format!(
            "{}assets/untitled-1-1.png",
            image_prefix(true)
        )));
        assert!(own.contains("data:image/png;base64,"), "{own}");
        assert!(!own.contains("localhost"), "{own}");

        // The plain route is the vault's: a note is not served from it.
        let plain = export(img(format!(
            "{}assets/untitled-1-1.png",
            image_prefix(false)
        )));
        assert!(!plain.contains("data:"), "{plain}");
    }

    #[cfg(unix)]
    #[test]
    fn a_symlink_out_of_the_scratch_folder_is_denied() {
        use std::os::unix::fs::symlink;

        let w = world("symlink");
        let (name, note) = w.note("");
        let secret = w.home.join("secret.md");
        put(&secret, "secret");
        fs::remove_file(&note).unwrap();
        symlink(&secret, &note).unwrap();
        // Even with the target under the asset root.
        w.root.set(&w.home);

        assert_eq!(
            resolve_doc(&w.root, &w.notes, &note).unwrap_err().kind,
            IpcErrorKind::Denied
        );
        assert!(w.splice(&note, "x").is_err());
        assert!(discard(&w.notes, &note, true).is_err());
        assert!(delete_listed(&w.notes, std::slice::from_ref(&name)).is_err());
        assert!(w.save(&name, w.home.join("out.md")).is_err());
        assert!(open_doc(&w.root, None, Some(&w.notes), &note).is_err());
        assert_eq!(text(&secret), "secret");

        // A link as the Save As target is refused, not written through.
        let (fresh, _) = w.note("mine");
        symlink(&secret, w.home.join("link.md")).unwrap();
        let err = w.save(&fresh, w.home.join("link.md")).unwrap_err();
        assert_eq!(err.kind, IpcErrorKind::Denied);
        assert_eq!(text(&secret), "secret");
    }

    #[cfg(unix)]
    #[test]
    fn the_scratch_folder_is_private_and_never_a_link() {
        use std::os::unix::fs::PermissionsExt;

        let w = world("private");
        w.note("");
        let mode = fs::metadata(w.scratch()).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o700);

        let w = world("linked-dir");
        std::os::unix::fs::symlink(&w.home, w.scratch()).unwrap();
        let err = create_scratch(&w.root, &w.notes).unwrap_err();
        assert_eq!(err.kind, IpcErrorKind::Denied);
        assert_eq!(fs::read_dir(&w.home).unwrap().count(), 0);
    }

    /// A junction needs no privilege on Windows, which is what makes it the
    /// redirect worth testing there.
    #[cfg(windows)]
    #[test]
    fn a_junction_in_place_of_a_scratch_folder_is_denied() {
        fn junction(link: &Path, target: &Path) {
            // `mklink` does not read the `\\?\` form.
            let plain = |p: &Path| p.to_str().unwrap().trim_start_matches(r"\\?\").to_string();
            let made = std::process::Command::new("cmd")
                .args(["/C", "mklink", "/J", &plain(link), &plain(target)])
                .output()
                .unwrap();
            assert!(made.status.success(), "{made:?}");
        }

        let w = world("junction-base");
        junction(&w.scratch(), &w.home);
        let err = create_scratch(&w.root, &w.notes).unwrap_err();
        assert_eq!(err.kind, IpcErrorKind::Denied);
        assert_eq!(fs::read_dir(&w.home).unwrap().count(), 0);
        fs::remove_dir(w.scratch()).unwrap();

        let w = world("junction-assets");
        let (_, note) = w.note("");
        junction(&w.scratch().join("assets"), &w.home);
        for err in [
            save_image(&w.root, &w.notes, &note, b"x", "png").unwrap_err(),
            discard(&w.notes, &note, true).unwrap_err(),
            create_scratch(&w.root, &w.notes).unwrap_err(),
        ] {
            assert_eq!(err.kind, IpcErrorKind::Denied, "{}", err.message);
        }
        assert_eq!(fs::read_dir(&w.home).unwrap().count(), 0);
        fs::remove_dir(w.scratch().join("assets")).unwrap();
    }
}
