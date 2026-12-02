//! Live reload: watch one file, debounce the burst a save produces, call back
//! once.
//!
//! Editors do not save with a single write. vim writes a swap file then
//! renames over the target; VS Code and most GUI editors write-then-rename
//! too, and the OS may report a chmod alongside either. That is three-plus
//! raw filesystem events for what the user experiences as "I saved" — firing
//! `file-changed` once per raw event would flash the document repeatedly and,
//! worse, could reopen mid-rename and read a half-written file. Coalescing
//! the whole burst into one callback is this module's entire job.
//!
//! **Not a `#[tauri::command]`.** `src/ipc.rs` stays the only module that
//! declares one — see `.claude/skills/tauri-ipc/SKILL.md`. This module
//! exposes a plain `pub fn watch`, taking a plain path and a plain callback,
//! so it is headless and testable exactly like `render::` and `protocol::`.
//! The caller (main thread, wired at wave close) supplies a callback that
//! emits the `file-changed` event to the webview.

use std::path::Path;
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use notify::{Error as NotifyError, Event, RecommendedWatcher, RecursiveMode, Watcher as _};

/// How long to wait after the last raw event before firing the callback.
/// Long enough to coalesce a save's write+rename+chmod burst (those land
/// well under 50 ms apart on both ext4/WSL2 inotify and NTFS's
/// `ReadDirectoryChangesW`), short enough that a reload still feels
/// immediate to the person who just hit save.
const DEBOUNCE: Duration = Duration::from_millis(120);

/// A live watch. Dropping it stops the OS-level watch and joins the debounce
/// thread, so a document closed mid-watch does not leak a background thread.
pub struct Watch {
    // `Option` so `Drop` can take and drop it explicitly, on purpose, before
    // joining the thread below — see that impl for why the order matters.
    watcher: Option<RecommendedWatcher>,
    thread: Option<thread::JoinHandle<()>>,
}

impl Drop for Watch {
    fn drop(&mut self) {
        // Dropping the watcher first stops the OS-level watch AND drops the
        // `EventHandler` closure it owns, which is what drops the debounce
        // channel's sender. That is what makes the receiver on the debounce
        // thread return `Err` and the thread's loop exit, so the join below
        // returns instead of blocking forever.
        //
        // Letting the compiler drop fields in declaration order instead would
        // run this function's *body* — the join — before either field is
        // auto-dropped, which is backwards: the join would wait on a channel
        // that is still open. Dropping `watcher` by hand first is what fixes
        // the ordering.
        self.watcher.take();
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

/// Watches a single file and calls `on_change` at most once per debounce
/// window, no matter how many raw OS events one save produces.
///
/// `path` must be a file, not a directory — `notify` watches either, but a
/// live-reload target is always one open document. `on_change` runs on the
/// debounce thread, not the notify callback thread; it must be cheap or hand
/// off to somewhere that is (an `emit` to the webview qualifies).
pub fn watch(path: &Path, on_change: impl Fn() + Send + 'static) -> Result<Watch, NotifyError> {
    let (tx, rx) = mpsc::channel::<Instant>();

    let mut watcher = notify::recommended_watcher(move |res: Result<Event, NotifyError>| {
        if res.is_ok() {
            // A full channel here would mean thousands of unprocessed raw
            // events for one watched file, which is not a real scenario —
            // and an unbounded channel keeps the sender's `send` from ever
            // failing for a reason unrelated to "the receiver is gone".
            //
            // Stamped here, when the event arrives, not when the debounce
            // thread gets round to reading it: see `coalesce`. This thread
            // can be late too (before this callback runs, or between the stamp
            // and the send); no stamp can undo a delivery later than the
            // window, which costs one extra reload of a whole file, never a
            // lost one.
            let _ = tx.send(Instant::now());
        }
    })?;
    watcher.watch(path, RecursiveMode::NonRecursive)?;

    let thread = thread::spawn(move || coalesce(&rx, DEBOUNCE, on_change));

    Ok(Watch {
        watcher: Some(watcher),
        thread: Some(thread),
    })
}

/// Turns a burst of signals on `rx`, each stamped with the moment its event
/// arrived, into calls to `on_change`, at most one per `window` of silence.
///
/// Bursts are told apart by those stamps, not by when this thread reads them.
/// A thread the OS descheduled past a deadline finds several signals queued at
/// once; reading the clock instead would either split one save into two
/// reloads (firing before draining) or merge the next save into the old burst
/// (draining before firing). The stamps make the answer the same however late
/// the thread runs.
///
/// Split out from [`watch`] so the coalescing logic is testable on its own,
/// fast and deterministically — driven by a plain channel instead of real
/// filesystem events, which would make the test slow and flaky across
/// platforms for no benefit: the part worth proving here is the timing logic,
/// not that `notify` delivers events (it does; that is `notify`'s own test
/// suite's job).
///
/// Blocks the calling thread until `rx` disconnects, so callers run it on its
/// own thread.
fn coalesce(rx: &mpsc::Receiver<Instant>, window: Duration, mut on_change: impl FnMut()) {
    // Block for the first signal of a new burst.
    let mut next = rx.recv().ok();
    while let Some(first) = next.take() {
        // Keep draining and pushing the deadline out on every further signal
        // stamped inside the window — this is what turns N raw events into
        // exactly one callback instead of firing per event. A zero wait is
        // still a read, so signals already queued are always looked at.
        let mut deadline = first + window;
        loop {
            match rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
                Ok(at) if at <= deadline => deadline = at + window,
                // Stamped after a full window of silence: it opens the next
                // burst, after this one's callback.
                Ok(at) => {
                    next = Some(at);
                    break;
                }
                Err(mpsc::RecvTimeoutError::Timeout) => break,
                Err(mpsc::RecvTimeoutError::Disconnected) => return,
            }
        }
        on_change();
        if next.is_none() {
            next = rx.recv().ok();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    /// A short window so the test suite stays fast; the timing logic being
    /// proven does not care what the constant's actual value is.
    const TEST_WINDOW: Duration = Duration::from_millis(30);

    /// Only a hang guard for `recv_timeout`, never a synchronisation delay: a
    /// healthy run returns as soon as the callback fires, so a loaded machine
    /// stretches the wait but cannot fail the test.
    const HANG_GUARD: Duration = Duration::from_secs(10);

    /// Runs `coalesce` on its own thread, with a callback that sends on the
    /// returned channel. Tests wait on that channel for events instead of
    /// sleeping on the wall clock, which a loaded machine stretches at will.
    /// The sender lives in the callback, so once the thread has been joined the
    /// channel holds every callback that ever fired.
    fn spawn_coalesce(
        rx: mpsc::Receiver<Instant>,
        window: Duration,
    ) -> (thread::JoinHandle<()>, mpsc::Receiver<()>) {
        let (called_tx, called_rx) = mpsc::channel();
        let handle = thread::spawn(move || {
            coalesce(&rx, window, move || {
                called_tx.send(()).unwrap();
            });
        });
        (handle, called_rx)
    }

    /// Queues signals stamped at `offsets` from `start` before the debounce
    /// thread exists, so the thread always finds them all at once: the stamps,
    /// not the scheduler, decide the bursts. Returns how many callbacks fired,
    /// waiting for the `expected` ones and counting any extra after the join.
    fn callbacks_for(start: Instant, offsets_ms: &[u64], expected: usize) -> usize {
        let (tx, rx) = mpsc::channel();
        for ms in offsets_ms {
            tx.send(start + Duration::from_millis(*ms)).unwrap();
        }
        let (handle, called) = spawn_coalesce(rx, TEST_WINDOW);
        for n in 1..=expected {
            called
                .recv_timeout(HANG_GUARD)
                .unwrap_or_else(|_| panic!("callback {n} of {expected}"));
        }
        drop(tx);
        handle.join().unwrap();
        expected + called.iter().count()
    }

    #[test]
    fn coalesces_a_burst_into_exactly_one_callback() {
        // A save's write + rename + chmod: three raw events a few ms apart,
        // well inside the debounce window.
        assert_eq!(callbacks_for(Instant::now(), &[0, 5, 10], 1), 1);
    }

    #[test]
    fn a_burst_longer_than_the_window_is_one_callback_while_its_gaps_are_shorter() {
        // 90 ms end to end, never 30 ms of silence: every event pushes the
        // deadline out.
        assert_eq!(callbacks_for(Instant::now(), &[0, 25, 50, 75, 90], 1), 1);
    }

    #[test]
    fn a_thread_that_runs_late_does_not_split_a_burst() {
        // Stamped a second ago: every deadline of this burst has passed before
        // the thread reads its first signal.
        let past = Instant::now() - Duration::from_secs(1);
        assert_eq!(callbacks_for(past, &[0, 5, 10], 1), 1);
    }

    #[test]
    fn a_thread_that_runs_late_does_not_merge_the_next_save() {
        // Two saves 100 ms apart, both already queued when the thread runs:
        // the second opens its own burst.
        let past = Instant::now() - Duration::from_secs(1);
        assert_eq!(callbacks_for(past, &[0, 5, 100, 105], 2), 2);
    }

    #[test]
    fn two_bursts_separated_by_the_window_are_two_callbacks() {
        let (tx, rx) = mpsc::channel();
        let (handle, called) = spawn_coalesce(rx, TEST_WINDOW);

        // Each callback must wait out a full window of silence. Only a lower
        // bound is asserted: a loaded machine can stretch the wait, never
        // shorten it, so this proves the debounce without racing the scheduler.
        for burst in ["first", "second"] {
            let sent = Instant::now();
            tx.send(sent).unwrap();
            // Waiting for the first callback is also what separates the two
            // bursts.
            called
                .recv_timeout(HANG_GUARD)
                .unwrap_or_else(|_| panic!("the {burst} burst's callback"));
            assert!(
                sent.elapsed() >= TEST_WINDOW,
                "the {burst} callback waited out the window"
            );
        }

        drop(tx);
        handle.join().unwrap();
        assert_eq!(
            called.iter().count(),
            0,
            "two bursts, two callbacks and no third"
        );
    }

    #[test]
    fn an_idle_receiver_never_calls_back() {
        let (tx, rx) = mpsc::channel();
        let (handle, called) = spawn_coalesce(rx, TEST_WINDOW);

        drop(tx); // disconnect with no signal ever sent
        handle.join().unwrap();
        assert_eq!(called.iter().count(), 0);
    }

    /// End-to-end through the real `notify` backend: proves `watch` wires a
    /// real file to `coalesce` correctly, on top of `coalesce`'s own focused
    /// timing tests above.
    #[test]
    fn watch_reports_a_real_file_write() {
        let dir = std::env::temp_dir().join(format!("marklet-watch-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("watched.md");
        fs::write(&path, "before").unwrap();

        let (called_tx, called) = mpsc::channel();
        let _watch = watch(&path, move || {
            let _ = called_tx.send(());
        })
        .expect("watch a real file");

        // A save on top of an existing file: write + rename over it, the same
        // burst shape a text editor produces.
        let tmp = dir.join("watched.md.tmp");
        fs::write(&tmp, "after").unwrap();
        fs::rename(&tmp, &path).unwrap();

        // Real filesystem events, unlike the synthetic tests above, are not on
        // a clock this test controls: wait for the callback, not for a time.
        // "One callback per burst" is the synthetic tests' claim; here a
        // second callback can only mean the OS delivered the save's events more
        // than a window apart, which no test can pin down.
        called
            .recv_timeout(HANG_GUARD)
            .expect("a callback for the save");
    }
}
