//! File operations behind temporary notes.
//!
//! No `tauri`, and no decision about which paths are allowed: every path that
//! reaches these functions was validated in [`crate::ipc`] first.

use std::fs;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

use crate::ipc::{
    document_slug, next_asset_index, IpcError, IpcErrorKind, ASSET_DIR, PICK_EXTENSIONS,
};

/// The folder under the system temp directory that holds temporary notes.
pub const DIR_NAME: &str = "marklet-scratch";

/// How many taken names are stepped over before giving up. Only a race takes a
/// name that was free when counted, so this is a bound, not a capacity.
const ATTEMPTS: u64 = 100;

/// Whether this is a Windows reparse point of any kind. `symlink_metadata`
/// already reports a unix link as neither a file nor a directory.
#[cfg(windows)]
fn is_reparse(meta: &fs::Metadata) -> bool {
    use std::os::windows::fs::MetadataExt;
    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
    meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
}

#[cfg(not(windows))]
fn is_reparse(_: &fs::Metadata) -> bool {
    false
}

/// A real file: not a link, and on Windows not any other reparse point.
pub fn is_plain_file(meta: &fs::Metadata) -> bool {
    meta.is_file() && !is_reparse(meta)
}

/// A real directory: not a link and not a junction.
pub fn is_plain_dir(meta: &fs::Metadata) -> bool {
    meta.is_dir() && !is_reparse(meta)
}

fn not_a_plain_file() -> io::Error {
    io::Error::new(io::ErrorKind::PermissionDenied, "not a plain file")
}

/// Reads a file without following a link in its last component, so a note or
/// image swapped for a link after it was validated is refused, not read.
///
/// What is judged is the **open handle**, which a later swap cannot change.
pub fn read_leaf(path: &Path) -> io::Result<Vec<u8>> {
    let (mut file, _) = open_leaf(path)?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    Ok(bytes)
}

/// [`read_leaf`] for a file of at most `max` bytes: a longer one is refused
/// before it is read, and so is one that grows past `max` while it is read.
pub fn read_leaf_capped(path: &Path, max: u64) -> io::Result<Vec<u8>> {
    let (file, len) = open_leaf(path)?;
    if len > max {
        return Err(too_large());
    }
    read_capped(file, max)
}

/// Everything `reader` holds, refused when it is more than `max` bytes.
fn read_capped(reader: impl Read, max: u64) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    // One byte past the cap tells a file that grew from one that fits exactly.
    reader.take(max.saturating_add(1)).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > max {
        return Err(too_large());
    }
    Ok(bytes)
}

fn too_large() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "file is too large")
}

/// The open handle of a plain file, and its length when it was opened.
fn open_leaf(path: &Path) -> io::Result<(fs::File, u64)> {
    let before = fs::symlink_metadata(path)?;
    if !is_plain_file(&before) {
        return Err(not_a_plain_file());
    }

    let mut options = fs::OpenOptions::new();
    options.read(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        // Opens a link as itself, so the handle's metadata gives it away.
        const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
        options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    }
    let file = options.open(path)?;

    let opened = file.metadata()?;
    if !is_plain_file(&opened) {
        return Err(not_a_plain_file());
    }
    // Unix `open` follows a link, so the handle has to be the file seen before.
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if (opened.dev(), opened.ino()) != (before.dev(), before.ino()) {
            return Err(not_a_plain_file());
        }
    }

    Ok((file, opened.len()))
}

/// Creates the next empty `Untitled-N.md` in `dir`.
pub fn create_note(dir: &Path) -> io::Result<PathBuf> {
    create_from(dir, next_number(dir))
}

/// `create_new` from `first` upwards: a taken name is stepped over, never
/// opened.
fn create_from(dir: &Path, first: u64) -> io::Result<PathBuf> {
    for step in 0..ATTEMPTS {
        let path = dir.join(format!("Untitled-{}.md", first.saturating_add(step)));
        match fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
        {
            Ok(_) => return Ok(path),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
    Err(io::ErrorKind::AlreadyExists.into())
}

/// One past the highest number any note **or image** in the folder carries. An
/// image outliving its note keeps the number taken: a new note with that number
/// would adopt the picture, and delete it when discarded.
fn next_number(dir: &Path) -> u64 {
    let highest = |dir: &Path, follows: &dyn Fn(&str) -> bool| {
        fs::read_dir(dir)
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|entry| {
                let name = entry.file_name().to_str()?.to_ascii_lowercase();
                let rest = name.strip_prefix("untitled-")?;
                let end = rest.find(|c: char| !c.is_ascii_digit())?;
                follows(&rest[end..])
                    .then(|| rest[..end].parse::<u64>().ok())
                    .flatten()
            })
            .max()
            .unwrap_or(0)
    };
    highest(dir, &|rest| rest == ".md")
        .max(highest(&dir.join(ASSET_DIR), &|rest| rest.starts_with('-')))
        .saturating_add(1)
}

/// The images belonging to `note`, `assets/<slug>-<K>.<ext>`, in `K` order.
///
/// The whole name has to match, so `untitled-1` never claims an image of
/// `untitled-10`. An `assets` that is not a real folder holds nothing of ours.
fn note_images(note: &Path) -> Vec<(String, PathBuf)> {
    let (Some(parent), Some(stem)) = (note.parent(), note.file_stem().and_then(|s| s.to_str()))
    else {
        return Vec::new();
    };
    let dir = parent.join(ASSET_DIR);
    if !fs::symlink_metadata(&dir).is_ok_and(|m| is_plain_dir(&m)) {
        return Vec::new();
    }

    let prefix = format!("{}-", document_slug(stem));
    let mut images: Vec<(u64, String, PathBuf)> = fs::read_dir(&dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|entry| !entry.file_type().is_ok_and(|t| t.is_dir()))
        .filter_map(|entry| {
            let name = entry.file_name().to_str()?.to_string();
            let (index, ext) = name.strip_prefix(&prefix)?.split_once('.')?;
            if !PICK_EXTENSIONS.contains(&ext) || !index.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            Some((index.parse().ok()?, name, entry.path()))
        })
        .collect();
    images.sort();
    images
        .into_iter()
        .map(|(_, name, path)| (name, path))
        .collect()
}

/// Deletes a note, then its images. A note already gone is not an error; an
/// image that will not go is left behind rather than reported.
///
/// File by file, never `remove_dir_all`: `remove_file` removes a link itself
/// and not what it points at.
pub fn delete_note(note: &Path) -> io::Result<()> {
    let images = note_images(note);
    match fs::remove_file(note) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
        _ => {}
    }
    for (_, image) in images {
        let _ = fs::remove_file(image);
    }
    Ok(())
}

/// Replaces `assets/<old>` with `assets/<new>` wherever it is a link
/// destination on its own: at the start or after whitespace, a bracket or a
/// quote (optionally behind `./`), and ending the same way or at `#` or `?`.
/// `../assets/…`, URLs and longer names are therefore left alone.
///
/// One left-to-right pass, so a new name that equals another old one is never
/// renamed twice.
///
/// shortcut: this reads text, not markdown, so a matching link quoted in a code
/// block is rewritten too; use `pulldown-cmark`'s offsets if that ever matters.
fn rewrite_links(markdown: &str, renames: &[(String, String)]) -> String {
    const FOLDER: &str = "assets/";
    let mut out = String::with_capacity(markdown.len());
    let mut copied = 0;
    for (at, _) in markdown.match_indices(FOLDER) {
        let head = &markdown[..at];
        let head = head.strip_suffix("./").unwrap_or(head);
        if !head
            .chars()
            .next_back()
            .is_none_or(|c| c.is_whitespace() || "(<\"'".contains(c))
        {
            continue;
        }
        let name_at = at + FOLDER.len();
        let ends_here = |rest: &str| {
            rest.chars()
                .next()
                .is_none_or(|c| c.is_whitespace() || ")>\"'#?".contains(c))
        };
        let Some((old, new)) = renames.iter().find(|(old, _)| {
            markdown[name_at..]
                .strip_prefix(old.as_str())
                .is_some_and(ends_here)
        }) else {
            continue;
        };
        out.push_str(&markdown[copied..name_at]);
        out.push_str(new);
        copied = name_at + old.len();
    }
    out.push_str(&markdown[copied..]);
    out
}

fn io_error(what: &str, e: &io::Error, path: &Path) -> IpcError {
    IpcError::new(IpcErrorKind::Io, format!("{what}: {e}"), Some(path))
}

/// Writes a file that must not exist yet, and records it in `made` the moment it
/// does, so a failure half way through can still be undone. Synced, because the
/// source is deleted on the strength of this copy.
fn write_new(path: &Path, bytes: &[u8], made: &mut Vec<PathBuf>) -> io::Result<()> {
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)?;
    made.push(path.to_path_buf());
    file.write_all(bytes)?;
    file.sync_all()
}

/// Moves a note and its images to `target`.
///
/// `claim` is for a name the user never confirmed: it has to be free. Without
/// it an existing `target` is replaced, by a rename of a complete file over it,
/// so a failure at any step leaves it as it was. The source goes last, and a
/// failure removes only what this call created.
pub fn move_note(source: &Path, target: &Path, claim: bool) -> Result<(), IpcError> {
    let bytes = read_leaf(source).map_err(|e| io_error("could not read the note", &e, source))?;
    let markdown = String::from_utf8(bytes).map_err(|_| {
        IpcError::new(
            IpcErrorKind::Invalid,
            "that note is not UTF-8 and cannot be moved",
            Some(source),
        )
    })?;

    let mut made = Vec::new();
    if let Err(e) = write_moved(&markdown, source, target, claim, &mut made) {
        // Newest first, so a folder made here is empty by the time it is
        // reached; `remove_dir` refuses it otherwise.
        for path in made.iter().rev() {
            if path.is_dir() {
                let _ = fs::remove_dir(path);
            } else {
                let _ = fs::remove_file(path);
            }
        }
        return Err(e);
    }

    // The note now exists at `target`; a leftover in the temp folder is not
    // worth reporting a save as failed.
    let _ = delete_note(source);
    Ok(())
}

fn write_moved(
    markdown: &str,
    source: &Path,
    target: &Path,
    claim: bool,
    made: &mut Vec<PathBuf>,
) -> Result<(), IpcError> {
    let invalid = |why: String| IpcError::new(IpcErrorKind::Invalid, why, Some(target));
    let (Some(parent), Some(name)) = (target.parent(), target.file_name().and_then(|n| n.to_str()))
    else {
        return Err(invalid("that is not a file name Marklet can use".into()));
    };
    let failed = |e: io::Error| io_error("could not save the file", &e, target);

    if claim {
        write_new(target, b"", made).map_err(|e| match e.kind() {
            io::ErrorKind::AlreadyExists => invalid(format!("{name} already exists")),
            _ => failed(e),
        })?;
    }

    let images = note_images(source);
    let mut renames = Vec::with_capacity(images.len());
    if !images.is_empty() {
        let assets = parent.join(ASSET_DIR);
        match fs::create_dir(&assets) {
            Ok(()) => made.push(assets.clone()),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(failed(e)),
        }
        let stem = target.file_stem().and_then(|s| s.to_str()).unwrap_or("");
        let slug = document_slug(stem);
        let mut index = next_asset_index(&assets, &slug);
        for (old, image) in images {
            let bytes = read_leaf(&image)
                .map_err(|e| io_error("could not read an image of the note", &e, &image))?;
            let ext = old.rsplit('.').next().unwrap_or_default();
            let mut tries = 0;
            let new = loop {
                let new = format!("{slug}-{index}.{ext}");
                index += 1;
                match write_new(&assets.join(&new), &bytes, made) {
                    Ok(()) => break new,
                    Err(e) if e.kind() == io::ErrorKind::AlreadyExists && tries < ATTEMPTS => {
                        tries += 1;
                    }
                    Err(e) => return Err(failed(e)),
                }
            };
            renames.push((old, new));
        }
    }

    let tmp = target.with_file_name(format!("{name}.marklet-tmp-{}", std::process::id()));
    write_new(&tmp, rewrite_links(markdown, &renames).as_bytes(), made).map_err(failed)?;
    fs::rename(&tmp, target).map_err(failed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ipc::IpcErrorKind;

    fn sandbox(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("marklet-notes-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("scratch/assets")).unwrap();
        fs::create_dir_all(dir.join("home")).unwrap();
        dir.canonicalize().unwrap()
    }

    fn put(path: &Path, body: &str) {
        fs::write(path, body).unwrap();
    }

    fn text(path: &Path) -> String {
        fs::read_to_string(path).unwrap()
    }

    fn names(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    fn renames(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
        pairs
            .iter()
            .map(|(a, b)| (a.to_string(), b.to_string()))
            .collect()
    }

    #[test]
    fn numbering_goes_past_the_highest_note_and_image_slug() {
        let dir = sandbox("numbering").join("scratch");
        assert_eq!(next_number(&dir), 1);
        put(&dir.join("Untitled-1.md"), "");
        put(&dir.join("Untitled-3.md"), "");
        assert_eq!(next_number(&dir), 4, "a gap is not filled");
        // An image left behind by a deleted note still holds its number, or the
        // next note would adopt, and later delete, a picture that is not its own.
        put(&dir.join("assets/untitled-7-1.png"), "x");
        put(&dir.join("assets/other-90-1.png"), "x");
        put(&dir.join("Untitled-80.txt"), "");
        assert_eq!(next_number(&dir), 8);
        assert_eq!(create_note(&dir).unwrap(), dir.join("Untitled-8.md"));
        assert_eq!(text(&dir.join("Untitled-8.md")), "");
    }

    #[test]
    fn creating_never_overwrites() {
        let dir = sandbox("never").join("scratch");
        put(&dir.join("Untitled-1.md"), "one");
        put(&dir.join("Untitled-2.md"), "two");
        // The race the retry exists for: the number was free when counted.
        assert_eq!(create_from(&dir, 1).unwrap(), dir.join("Untitled-3.md"));
        assert_eq!(text(&dir.join("Untitled-1.md")), "one");
        assert_eq!(text(&dir.join("Untitled-2.md")), "two");
    }

    #[test]
    fn rewrite_is_a_single_pass_over_chained_names() {
        let map = renames(&[("a-1.png", "a-2.png"), ("a-2.png", "a-3.png")]);
        assert_eq!(
            rewrite_links("![](assets/a-1.png) ![](assets/a-2.png)", &map),
            "![](assets/a-2.png) ![](assets/a-3.png)"
        );
    }

    #[test]
    fn rewrite_covers_every_way_a_link_is_written() {
        let map = renames(&[("u-1.png", "n-1.png")]);
        for (before, after) in [
            ("assets/u-1.png", "assets/n-1.png"),
            ("![a](./assets/u-1.png)", "![a](./assets/n-1.png)"),
            ("![a](<assets/u-1.png>)", "![a](<assets/n-1.png>)"),
            (
                "<img src=\"assets/u-1.png\">",
                "<img src=\"assets/n-1.png\">",
            ),
            ("<img src='assets/u-1.png'>", "<img src='assets/n-1.png'>"),
            ("[r]: assets/u-1.png\n", "[r]: assets/n-1.png\n"),
            ("(assets/u-1.png \"title\")", "(assets/n-1.png \"title\")"),
            (
                "(assets/u-1.png#x) (assets/u-1.png?v=2)",
                "(assets/n-1.png#x) (assets/n-1.png?v=2)",
            ),
            ("é assets/u-1.png é", "é assets/n-1.png é"),
        ] {
            assert_eq!(rewrite_links(before, &map), after, "{before}");
        }
    }

    #[test]
    fn rewrite_leaves_other_folders_urls_and_longer_names_alone() {
        let map = renames(&[("u-1.png", "n-1.png")]);
        for same in [
            "![](../assets/u-1.png)",
            "![](img/assets/u-1.png)",
            "![](https://example.com/assets/u-1.png)",
            "![](myassets/u-1.png)",
            "![](assets/u-1.pngx)",
            "![](assets/u-1.png.bak)",
            "![](assets/uu-1.png)",
            "../../assets/u-1.png",
        ] {
            assert_eq!(rewrite_links(same, &map), same);
        }
    }

    #[test]
    fn move_renames_images_and_never_overwrites() {
        let dir = sandbox("move");
        let scratch = dir.join("scratch");
        let home = dir.join("home");
        let note = scratch.join("Untitled-1.md");
        put(
            &note,
            "![](assets/untitled-1-1.png)\n![](./assets/untitled-1-2.jpeg)\n",
        );
        put(&scratch.join("assets/untitled-1-1.png"), "first");
        put(&scratch.join("assets/untitled-1-2.jpeg"), "second");
        put(&scratch.join("assets/untitled-10-1.png"), "another note's");
        fs::create_dir_all(home.join("assets")).unwrap();
        put(&home.join("assets/my-notes-1.png"), "already there");

        let target = home.join("My Notes.md");
        move_note(&note, &target, false).unwrap();

        assert_eq!(
            text(&target),
            "![](assets/my-notes-2.png)\n![](./assets/my-notes-3.jpeg)\n"
        );
        assert_eq!(text(&home.join("assets/my-notes-1.png")), "already there");
        assert_eq!(text(&home.join("assets/my-notes-2.png")), "first");
        assert_eq!(text(&home.join("assets/my-notes-3.jpeg")), "second");
        assert_eq!(names(&home), ["My Notes.md", "assets"], "no temp file left");
        assert_eq!(names(&scratch.join("assets")), ["untitled-10-1.png"]);
        assert!(!note.exists());
    }

    #[test]
    fn a_note_without_images_creates_no_assets_folder() {
        let dir = sandbox("bare");
        let note = dir.join("scratch/Untitled-1.md");
        put(&note, "text");
        move_note(&note, &dir.join("home/plain.md"), true).unwrap();
        assert_eq!(names(&dir.join("home")), ["plain.md"]);
        assert_eq!(text(&dir.join("home/plain.md")), "text");
    }

    #[test]
    fn a_failed_move_keeps_the_source_and_removes_only_what_it_created() {
        let dir = sandbox("failed");
        let scratch = dir.join("scratch");
        let home = dir.join("home");
        let note = scratch.join("Untitled-1.md");
        put(&note, "![](assets/untitled-1-1.png)");
        put(&scratch.join("assets/untitled-1-1.png"), "pic");
        let target = home.join("kept.md");
        put(&target, "the user's earlier file");
        // A folder squatting on the temp name makes the last write fail, after
        // the image has already been copied.
        let blocker = home.join(format!("kept.md.marklet-tmp-{}", std::process::id()));
        fs::create_dir(&blocker).unwrap();

        let err = move_note(&note, &target, false).unwrap_err();

        assert_eq!(err.kind, IpcErrorKind::Io);
        assert_eq!(text(&target), "the user's earlier file");
        assert_eq!(text(&note), "![](assets/untitled-1-1.png)");
        assert_eq!(text(&scratch.join("assets/untitled-1-1.png")), "pic");
        assert!(blocker.is_dir(), "not ours to remove");
        assert!(!home.join("assets").exists(), "created here, so removed");
    }

    #[test]
    fn a_failed_move_releases_the_name_it_claimed_and_leaves_old_assets() {
        let dir = sandbox("claimed");
        let home = dir.join("home");
        let note = dir.join("scratch/Untitled-1.md");
        put(&note, "x");
        fs::create_dir_all(home.join("assets")).unwrap();
        put(&home.join("assets/keep.png"), "keep");
        let blocker = home.join(format!("new.md.marklet-tmp-{}", std::process::id()));
        fs::create_dir(&blocker).unwrap();

        assert!(move_note(&note, &home.join("new.md"), true).is_err());

        assert!(!home.join("new.md").exists());
        assert_eq!(names(&home.join("assets")), ["keep.png"]);
        assert!(note.exists());
    }

    #[test]
    fn a_claimed_name_that_exists_is_refused() {
        let dir = sandbox("taken");
        let note = dir.join("scratch/Untitled-1.md");
        put(&note, "mine");
        put(&dir.join("home/taken.md"), "theirs");
        let err = move_note(&note, &dir.join("home/taken.md"), true).unwrap_err();
        assert_eq!(err.kind, IpcErrorKind::Invalid);
        assert_eq!(text(&dir.join("home/taken.md")), "theirs");
        assert!(note.exists());
    }

    #[test]
    fn deleting_a_note_takes_only_its_own_images() {
        let scratch = sandbox("delete").join("scratch");
        let assets = scratch.join("assets");
        put(&scratch.join("Untitled-1.md"), "");
        put(&scratch.join("Untitled-10.md"), "ten");
        for name in [
            "untitled-1-1.png",
            "untitled-1-2.svg",
            "untitled-10-1.png",
            "untitled-1-x.png",
            "untitled-1-3.txt",
        ] {
            put(&assets.join(name), "x");
        }

        delete_note(&scratch.join("Untitled-1.md")).unwrap();

        assert_eq!(names(&scratch), ["Untitled-10.md", "assets"]);
        assert_eq!(
            names(&assets),
            ["untitled-1-3.txt", "untitled-1-x.png", "untitled-10-1.png"]
        );
        // Already gone is not a failure: the answer was "do not keep it".
        delete_note(&scratch.join("Untitled-1.md")).unwrap();
    }

    #[test]
    fn read_leaf_still_reads_a_whole_file() {
        let file = sandbox("leaf-whole").join("home/whole.bin");
        let bytes: Vec<u8> = (0..=255).collect();
        fs::write(&file, &bytes).unwrap();
        assert_eq!(read_leaf(&file).unwrap(), bytes);
    }

    #[test]
    fn read_leaf_capped_refuses_a_file_over_the_cap_and_reads_one_at_it() {
        let file = sandbox("leaf-capped").join("home/twenty.bin");
        fs::write(&file, [7u8; 20]).unwrap();

        assert_eq!(read_leaf_capped(&file, 20).unwrap(), [7u8; 20]);
        assert_eq!(read_leaf_capped(&file, u64::MAX).unwrap(), [7u8; 20]);
        assert!(read_leaf_capped(&file, 19).is_err());
        assert!(read_leaf_capped(&file, 0).is_err());
    }

    #[test]
    fn a_read_that_returns_more_than_the_cap_is_refused() {
        // A file that grew after its length was checked: the reader holds more
        // than the cap, and the cap is the end of what is read.
        let grown = [1u8; 11];
        assert!(read_capped(&grown[..], 10).is_err());
        assert_eq!(read_capped(&grown[..], 11).unwrap(), grown);
        // `max + 1` must not overflow.
        assert_eq!(read_capped(&grown[..], u64::MAX).unwrap(), grown);
    }

    #[cfg(unix)]
    #[test]
    fn a_link_is_never_read_through() {
        let dir = sandbox("link");
        put(&dir.join("home/secret"), "secret");
        let link = dir.join("scratch/Untitled-1.md");
        std::os::unix::fs::symlink(dir.join("home/secret"), &link).unwrap();
        assert!(read_leaf(&link).is_err());
        assert!(move_note(&link, &dir.join("home/out.md"), true).is_err());
        assert!(!dir.join("home/out.md").exists());
    }
}
