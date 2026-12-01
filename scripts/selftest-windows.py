"""Drives the real Windows build of Marklet through WebView2's debug port.

Run by `selftest-windows.sh` with the Windows Python that has Playwright; not
meant to be called by hand. One scenario per call: `selftest-windows.py <scenario> <marklet.exe> [fixture]`.

Exit 0 and one `OK ...` line when the scenario holds, exit 1 and one `FAIL ...` line otherwise.
Native dialogs are only partly reachable this way:
- `close-dirty` and `ctrl-w-dirty` check that the unsaved-changes dialog appears and cancel it with WM_CLOSE;
- `new-scratch` checks that no dialog appears;
- `dialogs-manual` is a checklist an operator walks through for the rest: Save As, button labels, Save all, image move, Esc;
- the file pickers (Open file..., Open folder...) are not covered.
"""
import ctypes
import os
import pathlib
import shutil
import subprocess
import sys
import tempfile
import time
from ctypes import wintypes

from playwright.sync_api import Error as PwError
from playwright.sync_api import sync_playwright

PORT = 9333
WAIT_MS = 20_000
EXIT_S = 5
WM_CLOSE = 0x0010
GW_OWNER = 4
DIALOG_CLASS = "#32770"
FIXTURE_TEXT = "# selftest\n\nfixture-body-91c2\n"
TYPED = "selftest-typed-5d8e"


def launch(exe, arg=None, temp=None):
    """Starts the app with a debug port and a throwaway WebView2 profile.

    `temp` redirects TEMP and TMP, so temporary notes never touch the user's temp folder.
    """
    data = tempfile.mkdtemp(prefix="marklet-selftest-data-")
    env = dict(
        os.environ,
        WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS=f"--remote-debugging-port={PORT}",
        WEBVIEW2_USER_DATA_FOLDER=data,
    )
    if temp:
        env.update(TEMP=temp, TMP=temp)
    return subprocess.Popen([exe] + ([arg] if arg else []), env=env), data


def stop(proc, data):
    # Only the process this script started, never a Marklet the user has open.
    subprocess.run(["taskkill", "/PID", str(proc.pid), "/T", "/F"], capture_output=True)
    time.sleep(1)
    shutil.rmtree(data, ignore_errors=True)


def attach(pw):
    deadline = time.time() + WAIT_MS / 1000
    while time.time() < deadline:
        try:
            browser = pw.chromium.connect_over_cdp(f"http://127.0.0.1:{PORT}")
            for ctx in browser.contexts:
                for page in ctx.pages:
                    if "tauri.localhost" in page.url:
                        return page
        except Exception:
            pass
        time.sleep(0.5)
    raise RuntimeError("the app never exposed a page on the debug port")


def start_screen(page, _):
    page.get_by_role("button", name="New file").wait_for(timeout=WAIT_MS)
    return "start screen offers New file"


def new_file_in_explorer(page, vault):
    """Right-click empty space, create a note, expect split view; then a taken name is refused."""
    scroller = page.locator(".scroller")
    scroller.wait_for(timeout=WAIT_MS)

    def ask(name):
        scroller.click(button="right", position={"x": 20, "y": 200})
        page.locator('.popup [role="menuitem"]').click()
        field = page.locator(".popup input")
        field.fill(name)
        field.press("Enter")

    ask("selftest")
    created = pathlib.Path(vault) / "selftest.md"
    # A selector, not wait_for_function: the app's CSP forbids evaluating strings.
    page.locator("body.marklet-mode-split").wait_for(state="attached", timeout=WAIT_MS)
    if not created.is_file() or created.stat().st_size != 0:
        raise RuntimeError("selftest.md was not created empty")

    # The toolbar is there in an editing mode, and a button edits the buffer. Table opens a size
    # picker since #129, so the table appears when a cell of the grid is chosen, not on the button.
    page.locator('[role="toolbar"] [data-kind="table"]').click()
    page.locator('.picker .cell[data-cols="3"][data-rows="3"]').click()
    page.locator(".cm-content", has_text="| Column | Column | Column |").wait_for(timeout=WAIT_MS)

    ask("selftest")
    problem = page.locator(".popup .problem")
    problem.wait_for(timeout=WAIT_MS)
    if "already exists" not in problem.inner_text():
        raise RuntimeError(f"unexpected refusal: {problem.inner_text()!r}")
    return "explorer creates a note in split view, the toolbar edits it, and a taken name is refused"


def wsl_symlink(page, marker):
    """A file reached through a symlink with an absolute Linux target opens."""
    if not marker:
        raise RuntimeError("SELFTEST_MARKER is not set")
    page.locator("#doc").wait_for(timeout=WAIT_MS)
    page.locator("#doc", has_text=marker).wait_for(timeout=WAIT_MS)
    if page.locator(".notice.bad").count():
        raise RuntimeError(page.locator(".notice.bad").inner_text())
    return "WSL symlink opens"


def wait_for_real_symlink(path):
    """Windows must fail to read the link itself, or the scenario proves nothing.

    A symlink created seconds ago can be served from the 9P attribute cache as a
    plain file for a while, in which case the app opens it without any fix. The
    check passes only once Windows sees what a user's old symlink looks like.
    """
    deadline = time.time() + 120
    while time.time() < deadline:
        try:
            open(path, "rb").close()
        except OSError:
            return
        time.sleep(5)
    raise RuntimeError("the fixture symlink is still readable from Windows; it would not test the fix")


def vault_fixture():
    vault = tempfile.mkdtemp(prefix="marklet-selftest-vault-")
    (pathlib.Path(vault) / "existing.md").write_text("# existing\n", encoding="utf-8")
    return vault


def windows(pid):
    """Visible top-level windows of one process, as (handle, class name)."""
    user32 = ctypes.windll.user32
    user32.GetWindowThreadProcessId.argtypes = [wintypes.HWND, ctypes.POINTER(wintypes.DWORD)]
    user32.IsWindowVisible.argtypes = [wintypes.HWND]
    user32.GetClassNameW.argtypes = [wintypes.HWND, wintypes.LPWSTR, ctypes.c_int]
    found = []

    @ctypes.WINFUNCTYPE(wintypes.BOOL, wintypes.HWND, wintypes.LPARAM)
    def visit(hwnd, _):
        owner = wintypes.DWORD()
        user32.GetWindowThreadProcessId(hwnd, ctypes.byref(owner))
        if owner.value == pid and user32.IsWindowVisible(hwnd):
            name = ctypes.create_unicode_buffer(256)
            user32.GetClassNameW(hwnd, name, len(name))
            found.append((hwnd, name.value))
        return True

    user32.EnumWindows(visit, 0)
    return found


def dialogs(pid):
    return [hwnd for hwnd, cls in windows(pid) if cls == DIALOG_CLASS]


def main_window(pid):
    """The one titled, unowned, non-dialog window: the app's own."""
    user32 = ctypes.windll.user32
    user32.GetWindow.argtypes = [wintypes.HWND, wintypes.UINT]
    user32.GetWindow.restype = wintypes.HWND
    user32.GetWindowTextLengthW.argtypes = [wintypes.HWND]
    for hwnd, cls in windows(pid):
        if cls != DIALOG_CLASS and not user32.GetWindow(hwnd, GW_OWNER) and user32.GetWindowTextLengthW(hwnd):
            return hwnd
    raise RuntimeError("the app has no visible main window")


def post_close(hwnd):
    """What the title bar X does to a window; on a dialog it means Cancel."""
    post = ctypes.windll.user32.PostMessageW
    post.argtypes = [wintypes.HWND, wintypes.UINT, wintypes.WPARAM, wintypes.LPARAM]
    if not post(hwnd, WM_CLOSE, 0, 0):
        raise RuntimeError("PostMessageW(WM_CLOSE) failed")


def wait_until(condition, message, seconds=WAIT_MS / 1000):
    deadline = time.time() + seconds
    while time.time() < deadline:
        if condition():
            return
        time.sleep(0.1)
    raise RuntimeError(message)


def expect_no_dialog(proc, seconds=2):
    deadline = time.time() + seconds
    while time.time() < deadline:
        if dialogs(proc.pid):
            raise RuntimeError("a native dialog appeared where none was expected")
        time.sleep(0.1)


def expect_exit(proc):
    try:
        proc.wait(timeout=EXIT_S)
    except subprocess.TimeoutExpired:
        why = "a dialog is open" if dialogs(proc.pid) else "no dialog is open"
        raise RuntimeError(f"the process did not exit within {EXIT_S}s of WM_CLOSE ({why})") from None


def wait_split(page):
    page.locator("body.marklet-mode-split").wait_for(state="attached", timeout=WAIT_MS)


def expect_empty_note(note):
    wait_until(note.is_file, f"{note.name} was not created in marklet-scratch")
    if note.stat().st_size != 0:
        raise RuntimeError(f"{note.name} is not empty")


def click_new_file(page):
    page.get_by_role("button", name="New file").click(timeout=WAIT_MS)


def new_scratch(page, ctx):
    proc, scratch = ctx
    click_new_file(page)
    expect_no_dialog(proc)
    wait_split(page)
    expect_empty_note(scratch / "Untitled-1.md")
    expect_no_dialog(proc, 0.5)
    return "New file opens an empty temporary note in split view with no dialog"


def ctrl_n(page, ctx):
    proc, scratch = ctx
    page.get_by_role("button", name="New file").wait_for(timeout=WAIT_MS)
    page.keyboard.press("Control+n")
    wait_split(page)
    expect_empty_note(scratch / "Untitled-1.md")
    time.sleep(1)  # keys are ignored or queued while the first transition is still running
    page.keyboard.press("Control+n")
    expect_empty_note(scratch / "Untitled-2.md")
    for title in ("Untitled-1.md", "Untitled-2.md"):
        page.get_by_role("tab", name=title).wait_for(timeout=WAIT_MS)
    expect_no_dialog(proc, 0.5)
    return "Ctrl+N twice gives tabs Untitled-1.md and Untitled-2.md"


def make_dirty(page):
    """F2 on the fixture, type, and wait until the app knows it has unsaved text."""
    page.locator("#doc", has_text="fixture-body-91c2").wait_for(timeout=WAIT_MS)
    page.keyboard.press("F2")
    page.locator(".cm-content").click(timeout=WAIT_MS)
    page.keyboard.type(TYPED)
    page.locator(".cm-content", has_text=TYPED).wait_for(timeout=WAIT_MS)
    page.get_by_role("button", name="Save — there are unsaved changes").wait_for(timeout=WAIT_MS)
    time.sleep(1)  # the close guard is armed by an async command; nothing in the page shows it


def expect_prompt_then_cancel(page, proc, fixture, original):
    """A dialog must appear before anything is written; cancelling it changes nothing."""
    deadline = time.time() + 10
    while not dialogs(proc.pid):
        if proc.poll() is not None:
            raise RuntimeError("the process exited with no unsaved-changes dialog")
        if fixture.read_bytes() != original:
            raise RuntimeError("the file was written with no unsaved-changes dialog")
        if time.time() > deadline:
            raise RuntimeError("no unsaved-changes dialog appeared")
        time.sleep(0.1)
    if fixture.read_bytes() != original:
        raise RuntimeError("the file was written before the dialog was answered")
    post_close(dialogs(proc.pid)[0])
    wait_until(lambda: not dialogs(proc.pid), "the dialog did not close on WM_CLOSE (Cancel)", 5)
    time.sleep(1)  # time for a wrong answer to write, close the tab or exit
    if proc.poll() is not None:
        raise RuntimeError("the process exited after Cancel")
    if fixture.read_bytes() != original:
        raise RuntimeError("the file changed after Cancel")
    page.locator(".cm-content", has_text=TYPED).wait_for(timeout=WAIT_MS)


def close_dirty(page, ctx):
    proc, fixture = ctx
    original = fixture.read_bytes()
    make_dirty(page)
    post_close(main_window(proc.pid))
    expect_prompt_then_cancel(page, proc, fixture, original)
    return "closing a dirty window asks first; Cancel keeps the window, the text and the file"


def ctrl_w_dirty(page, ctx):
    proc, fixture = ctx
    original = fixture.read_bytes()
    make_dirty(page)
    page.keyboard.press("Control+w")
    expect_prompt_then_cancel(page, proc, fixture, original)
    return "Ctrl+W on a dirty tab asks first; Cancel keeps the tab, the text and the file"


def close_clean(page, ctx):
    proc, _ = ctx
    page.locator("#doc", has_text="fixture-body-91c2").wait_for(timeout=WAIT_MS)
    post_close(main_window(proc.pid))
    expect_exit(proc)
    return "a window with no edits closes at once"


def close_empty_scratch(page, ctx):
    proc, scratch = ctx
    click_new_file(page)
    wait_split(page)
    note = scratch / "Untitled-1.md"
    expect_empty_note(note)
    time.sleep(1)  # same async close guard as in make_dirty
    post_close(main_window(proc.pid))
    expect_exit(proc)
    if note.exists():
        raise RuntimeError("the empty Untitled-1.md was left behind")
    return "closing with an empty temporary note exits and deletes it"


MANUAL_STEPS = """\
Click "New file" and type alpha. Press Ctrl+S. The Save As dialog has Untitled.md prefilled and a Markdown filter.
Press Esc in that Save As dialog. The tab is still Untitled-1.md, the text is kept, nothing was saved.
Press Ctrl+W. The buttons read exactly: Save / Don't save / Cancel. Press Esc. The tab and its text stay.
Click the window X. The buttons read exactly: Save all / Discard and close / Cancel. Press Esc. The window and text stay.
Press Ctrl+Shift+O and open the folder {saved} as the vault. Go back to the Untitled-1.md tab in split view.
Copy a screenshot (Win+Shift+S) and paste it into the note. Press Ctrl+S and save as with-image.md in that folder.
Check: the tab is now with-image.md, the editor is still open, the picture shows in the preview, the image file is in {saved}\\assets, and none is left in {scratch}\\assets.
In with-image.md type more text, do not save, press Ctrl+W. The prompt appears. Press Esc: tab and text stay. Press Ctrl+S.
Press Ctrl+N and type one. Press Ctrl+N again and type two.
Click the window X and choose Save all. Save the first note as first.md in {saved}. Press Esc in the second Save As.
Check: the window is still open, {saved}\\first.md contains one, and the note with two is still open and unsaved.
Click the window X again and choose Discard and close. The window closes and first.md is still there."""


def dialogs_manual(_, ctx):
    _, scratch = ctx
    saved = scratch.parent / "saved"
    saved.mkdir()
    (saved / "existing.md").write_text("# existing\n", encoding="utf-8")
    steps = MANUAL_STEPS.format(saved=saved, scratch=scratch).splitlines()
    for number, step in enumerate(steps, 1):
        print(f"{number}. {step}")
    # Flushed: the wrapper pipes this through tee.
    print("Type y and Enter if every step behaved as described, anything else if not:", flush=True)
    if sys.stdin.readline().strip().lower() != "y":
        raise RuntimeError("the operator did not confirm the checklist")
    return "operator confirmed the native dialog checklist"


# name -> (check, fixture): None opens argv[3] if any; "vault" a throwaway folder; "file" a
# throwaway markdown file; "temp" nothing, with TEMP and TMP pointed at a throwaway folder.
SCENARIOS = {
    "start": (start_screen, None),
    "explorer-new-file": (new_file_in_explorer, "vault"),
    "wsl-symlink": (wsl_symlink, None),
    "new-scratch": (new_scratch, "temp"),
    "ctrl-n": (ctrl_n, "temp"),
    "close-dirty": (close_dirty, "file"),
    "ctrl-w-dirty": (ctrl_w_dirty, "file"),
    "close-clean": (close_clean, "file"),
    "close-empty-scratch": (close_empty_scratch, "temp"),
    "dialogs-manual": (dialogs_manual, "temp"),
}


def main():
    name, exe = sys.argv[1], sys.argv[2]
    check, fixture = SCENARIOS[name]
    # `wsl-symlink` is given the UNC path to open and, in the environment, a marker the file contains.
    arg = sys.argv[3] if len(sys.argv) > 3 else None
    folder = temp = None
    if fixture == "vault":
        folder = arg = vault_fixture()
    elif fixture == "file":
        folder = tempfile.mkdtemp(prefix="marklet-selftest-file-")
        target = pathlib.Path(folder) / "fixture.md"
        target.write_bytes(FIXTURE_TEXT.encode())
        arg = str(target)
    elif fixture == "temp":
        folder = temp = tempfile.mkdtemp(prefix="marklet-selftest-temp-")
        arg = None
    if name == "wsl-symlink":
        try:
            wait_for_real_symlink(arg)
        except RuntimeError as e:
            print(f"FAIL {name}: {e}")
            sys.exit(1)
    proc, data = launch(exe, arg, temp)
    try:
        with sync_playwright() as pw:
            page = attach(pw)
            if fixture == "vault":
                ctx = arg
            elif fixture == "file":
                ctx = (proc, pathlib.Path(arg))
            elif fixture == "temp":
                ctx = (proc, pathlib.Path(temp) / "marklet-scratch")
            else:
                ctx = os.environ.get("SELFTEST_MARKER")
            print(f"OK   {name}: {check(page, ctx)}")
    except (PwError, RuntimeError, OSError) as e:  # PwError includes Playwright's timeout
        print(f"FAIL {name}: {str(e).splitlines()[0]}")
        sys.exit(1)
    finally:
        stop(proc, data)
        if folder:
            shutil.rmtree(folder, ignore_errors=True)


if __name__ == "__main__":
    main()
