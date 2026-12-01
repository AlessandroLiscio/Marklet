---
name: tauri-ipc
description: Conventions for Marklet's Rust/webview boundary — command naming, payload shapes, the error type, event names, and the path-validation rule. Read before adding or changing a #[tauri::command], before emitting a new event, and before adding a permission to the capabilities file.
---

# The IPC boundary

`src-tauri/src/ipc.rs` is the **only** module that declares `#[tauri::command]`. It stays
thin: it validates, then delegates to `render::`, `vault::`, `store::`, `export::` or
`platform::`. Business logic in a command body is a sign the logic is in the wrong module.

## Why the surface is this small

`src-tauri/capabilities/default.json` grants the frontend **no** filesystem, shell, or http
permission. That is deliberate: the app renders untrusted markdown with `innerHTML`, so an
XSS anywhere would inherit whatever the frontend can reach. Keeping the frontend unable to
touch the disk means an injected script can only call the same validated commands the UI
calls.

Never add `core:fs:*`, `shell:*` or `http:*` to the capabilities file to make something
easier. Add a narrow command instead.

## Naming

`snake_case`, verb first, no `get_` prefix on reads that are obviously reads.

```
open_document      open_note          read_source
read_settings      write_settings     reading_position
record_reading_position                splice_range
open_vault         close_vault        scan_vault
index_vault        search_vault       resolve_wikilink
backlinks_for      export_pdf         export_html
save_pasted_image  reveal_in_editor   open_in_new_window
pick_image         new_scratch        save_scratch_as
discard_scratch    ask_unsaved        set_close_guard
close_window
```

Frontend wrappers live in `src/lib/ipc.ts`, one typed function per command, and nothing
else in the frontend calls `invoke()` directly.

**The parameter names are a contract, and nothing in the build used to check it.**
`invoke` takes `Record<string, unknown>`, so a payload key that no parameter answers to
type-checks on the TypeScript side and compiles on the Rust side. Tauri rejects the call
before it reaches the command, as a rejected promise — and a `void invoke(...)` swallows
it. Two commands shipped that way and were found by reading:

| Command | Declares | Was called with | What the user saw |
|---|---|---|---|
| `open_note` | `rel` | `path` | double-click in the explorer and every wiki-link did nothing |
| `backlinks_for` | `note` | `path` | the backlinks panel was always empty |

`npm run check:ipc` (`scripts/check-ipc-args.mjs`) now cross-checks every `invoke()` call
site in `src/lib/ipc.ts` against the `#[tauri::command]` signatures, skipping the
parameters Tauri injects — `AppHandle`, `Window`, `State<'_, T>` — by type rather than by
name. It runs in `code-quality`. Run it after adding or renaming any command parameter.

Tauri v2 exposes a `snake_case` Rust parameter to JavaScript as `camelCase` unless the
command declares `rename_all = "snake_case"`; the check accepts either spelling.

## A slow command must be `async`, and must not block the runtime either

**A synchronous Tauri command runs on the main thread** — the one that draws the window.
Anything that touches the filesystem in bulk therefore freezes the application while it
runs. `export_pdf` and the file pickers are `async` for exactly this reason.

`scan_vault` and `index_vault` were not, and both walk the whole folder. Measured on a
tree of 1 976 notes (`~/GitHub`, with `node_modules`, `target` and dot directories already
skipped):

| | Cost |
|---|---|
| walk | 1 358 ms |
| parse every note, no cache | 865 ms |
| parse with a cold cache | 491 ms |
| parse with a warm cache | 126 ms |

All of the first two, on the main thread, on every folder open. On NTFS with a scanner in
the path it is several times that.

`async` alone is not the fix: an `async fn` whose body blocks holds a runtime worker for
the duration. The work goes to `tauri::async_runtime::spawn_blocking` through the
`blocking()` helper in `ipc.rs`, which also flattens the join error — a join failure is a
panic inside the job, not a failure of the job.

A `State<'_, T>` cannot cross into the closure, because it borrows. Take an
`AppHandle` — it is `'static` and `Clone` — and call `app.state::<T>()` inside.

## The webview describes intent; Rust decides the action

Validating an argument is not the same as receiving a *decision* and carrying it out. Where
a command would let the caller choose **what happens** rather than **what to happen to**,
the choice belongs on this side of the boundary.

The worked example is F4. The obvious shape is:

```rust
reveal_in_editor(program: String, args: Vec<String>)   // NO
```

Every argument is a string the webview supplies, and the command's whole job is to spawn a
process — so anything that achieved script execution in the webview would have arbitrary
code execution, no matter how carefully the strings were checked. The shape that ships is:

```rust
reveal_in_editor(path: String, line: usize, column: usize)
```

`src-tauri/src/editor.rs` reads `MD_EDITOR` and a fixed table and builds the command line
itself. The frontend module that used to do it was deleted rather than left unused.

`save_pasted_image` follows the same rule for the same reason: it takes bytes and a format
from an allowlist, never a filename. A path the webview chose is a path the webview could
choose to be `..\..\autorun`, and the numbering depends on a directory listing only Rust
can read anyway.

The test: if the command body would still be safe with every argument replaced by an
attacker's choice, it is shaped right. If safety depends on the caller being our own code,
it is not — move the decision.

## Payloads

- Arguments are named, never positional tuples.
- Paths cross the boundary as strings and are **always** canonicalized on the Rust side.
- Byte offsets, never character offsets. The document is bytes; `data-l` is lines; nothing
  in between is trustworthy across a UTF-8 boundary.
- Large HTML is returned once per document load. Do not stream it in chunks — the boot-HTML
  injection path already avoids the round trip that would make streaming worth it.

## Errors

Every fallible command returns `Result<T, IpcError>`:

```rust
#[derive(serde::Serialize)]
pub struct IpcError {
    pub kind: IpcErrorKind,  // NotFound | Denied | Conflict | Io | Invalid
    pub message: String,     // human-readable, shown in the UI
    pub path: Option<String>,
}
```

`Denied` specifically means a path validation failure. Do not collapse it into `Io` — the UI
distinguishes "this file is missing" from "this file is outside the vault", and so should
the logs.

Never `unwrap()` in a command. A panic in a command takes down the webview with no message.

## Path validation is not optional

Two functions guard every path that arrives from the frontend, and they live in Rust:

- `protocol.rs` guards the `marklet://` asset scheme,
- `ipc.rs` guards command arguments.

Both canonicalize, then verify the result is inside the current document's directory or the
open vault root (temporary notes are the one addition, below). `..` traversal returns `Denied`, not a silent empty result. There is a test
asserting `../../etc/passwd` is rejected.

Validation happens **after** canonicalization. Checking a raw string for `..` before
resolving symlinks is a bypass waiting to happen.

## Temporary notes — the one write path outside the asset root

```rust
new_scratch()                                            -> String          // canonical path
save_scratch_as(path: String, open: Vec<String>)         -> Option<String>  // None: cancelled
discard_scratch(path: String, only_if_empty: bool)       -> bool            // deleted?
ask_unsaved(kind: "tab"|"window", names: Vec<String>,
            scratch_paths: Vec<String>)                  -> "save"|"discard"|"cancel"
set_close_guard(on: bool)
close_window()
```

A temporary note is `Untitled-N.md` in `<temp dir>/marklet-scratch`, and it **never moves the asset root**: `OpenedDocument.scratch` is `true`, its title is the file name, and its images are served from `marklet://…/__marklet_scratch__/` (images only, no links).

Two sets in `ScratchNotes` decide what may be touched, and only Rust fills them: **issued** (notes `new_scratch` created in this run) and **granted** (the exact files a Save As dialog returned). `resolve_doc` accepts an issued note, a granted file, or anything `resolve_inside` allows, and only `splice_range`, `read_source`, `save_pasted_image` and `pick_image` use it. A grant covers one file, never its folder. Before every read, write, move and delete a note is checked again: the leaf unresolved and a plain file, the folder and its `assets` real directories (on unix also owned by this user, mode 0700). `export_pdf` and `export_html` accept a note as their source only together with a picked `target`, and `reveal_in_editor` refuses one by name, because a vault that holds the temp directory would pass the asset-root check.

The webview never says where a note is saved: `save_scratch_as` takes the dialog's answer, and `open` can only narrow it (an open document is never overwritten). It never deletes a note with text either: `discard_scratch` deletes zero-byte notes only, and a note with text goes when `ask_unsaved` gets the discard answer from its own native dialog, for exactly the `scratch_paths` it was given. Only the two custom button labels count; every other dialog answer is `cancel`.

The close guard is off until the webview arms it. While armed, a close request is held back and `close-requested` is emitted; `close_window` calls `destroy()`, which raises no second request. No capability is needed for any of this.

## `splice_range` — the write path

Edits never rewrite a whole file:

```rust
splice_range(path: String, start_byte: usize, end_byte: usize, replacement: String,
             expected_len: usize)
```

It validates the range against the file's **current** length and returns `Conflict` if the
file changed underneath — the file watcher and the editor can race, and losing a user's
external edit is unacceptable. The frontend re-reads and retries on `Conflict`.

This is what makes editing byte-exact: the bytes outside the spliced range are untouched, so
hand-aligned tables and reference-link blocks elsewhere in the file survive verbatim.

## Events

Rust to frontend, `kebab-case`:

```
file-changed        vault-scan-progress    vault-scan-done
search-result       search-done            theme-changed
open-file           open-folder            close-requested
```

`open-file` and `open-folder` carry the path a second launch forwarded to the running
window. Which of the two is decided in Rust (`forwarded_open` in `lib.rs`), because the
webview cannot ask whether a path is a directory — and a folder sent as `open-file` is
read as a document and fails.

Emit events for things the user did not ask for right now (a file changed on disk, a scan
progressed). Use a command's return value for things the user is waiting on. A command that
emits its own result as an event is harder to reason about and impossible to await.

Search results stream as `search-result` events precisely because the user should see the
first hit before the last file is read.
