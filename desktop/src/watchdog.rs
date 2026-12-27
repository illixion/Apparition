//! Recovery from a hung main thread. A menu bar app that stops handling events looks fine (its icon
//! stays) until macOS shutdown waits on it, so it starts again by itself instead.
//!
//! The hang seen (macOS 27.2) is inside WebKit, which follows display changes even for a hidden
//! window: the main thread waits in `DisplayLink::removeClient` for a display link thread that is
//! itself stuck in `CVDisplayLinkStop`. Nothing of ours is on either stack.
//!
//! A timer on the main run loop counts beats; a thread of its own checks that they keep coming. The
//! timer is in the common modes, so menus and modal panels don't read as a hang, and checks are
//! counted rather than timed, so a Mac that slept doesn't either.

use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use block2::RcBlock;
use objc2_foundation::{NSRunLoop, NSRunLoopCommonModes, NSTimer};

/// How often the main thread beats and the watchdog looks.
const PERIOD: Duration = Duration::from_secs(5);
/// Missed checks in a row that mean a hang (a minute).
const LIMIT: u32 = 12;
/// The same while quitting, which stops the run loop and may spend a while saving the anisette VM.
const QUITTING_LIMIT: u32 = 24;
/// How long the cleanup may take before the process ends without it.
const CLEANUP_LIMIT: Duration = Duration::from_secs(45);

static QUITTING: AtomicBool = AtomicBool::new(false);

/// The app is quitting on request: a hang from here on ends the process without starting it again.
pub fn quitting() {
    QUITTING.store(true, Ordering::Relaxed);
}

#[derive(Default)]
struct Missed {
    seen: u64,
    count: u32,
}

impl Missed {
    /// One check of the beat counter; true once it has stood still for `limit` checks.
    fn check(&mut self, beats: u64, limit: u32) -> bool {
        self.count = if beats == self.seen { self.count + 1 } else { 0 };
        self.seen = beats;
        self.count >= limit
    }
}

/// Starts watching; call on the main thread. On a hang, `cleanup` runs off the main thread, the app
/// is started again (hidden if `hidden` says it was) and this process ends.
pub fn start(cleanup: impl FnOnce() + Send + 'static, hidden: fn() -> bool) {
    let beats = Arc::new(AtomicU64::new(0));
    let beat = beats.clone();
    let block = RcBlock::new(move |_| {
        beat.fetch_add(1, Ordering::Relaxed);
    });
    // SAFETY: the block only touches an atomic, and the timer is added to the main run loop, which
    // the caller is on.
    unsafe {
        let timer = NSTimer::timerWithTimeInterval_repeats_block(PERIOD.as_secs_f64(), true, &block);
        NSRunLoop::mainRunLoop().addTimer_forMode(&timer, NSRunLoopCommonModes);
    }
    let watch = move || {
        let mut missed = Missed::default();
        loop {
            std::thread::sleep(PERIOD);
            let quitting = QUITTING.load(Ordering::Relaxed);
            if missed.check(beats.load(Ordering::Relaxed), if quitting { QUITTING_LIMIT } else { LIMIT }) {
                break;
            }
        }
        let quitting = QUITTING.load(Ordering::Relaxed);
        tracing::error!(quitting, "the main thread stopped responding; ending the process");
        let (done, wait) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            cleanup();
            let _ = done.send(());
        });
        let _ = wait.recv_timeout(CLEANUP_LIMIT);
        if !quitting {
            relaunch(hidden());
        }
        // SAFETY: ends the process at once. `exit` would run destructors that can wait on the hung thread.
        unsafe { libc::_exit(1) }
    };
    if let Err(error) = std::thread::Builder::new().name("watchdog".into()).spawn(watch) {
        tracing::warn!(%error, "couldn't start the main thread watchdog");
    }
}

/// The `.app` this process runs from, if it runs from one.
fn bundle() -> Option<PathBuf> {
    let executable = std::env::current_exe().ok()?;
    let bundle = executable.ancestors().nth(3)?;
    bundle.extension().is_some_and(|extension| extension == "app").then(|| bundle.to_path_buf())
}

fn relaunch(hidden: bool) {
    let Some(bundle) = bundle() else { return };
    let mut command = std::process::Command::new("/bin/sh");
    // Waits for this process to be gone, or `open` only activates it. Its own process group, so that
    // launchd ending a login item's group doesn't take it along.
    command.args(["-c", r#"sleep 2; exec /usr/bin/open "$0" --args "$@""#]).arg(bundle).process_group(0);
    if hidden {
        command.arg(crate::companion::HIDDEN);
    }
    if command.spawn().is_err() {
        tracing::error!("couldn't start the app again");
    }
}

#[cfg(test)]
mod tests {
    use super::Missed;

    #[test]
    fn a_hang_is_beats_standing_still() {
        let mut missed = Missed::default();
        assert!(!missed.check(1, 3));
        assert!(!missed.check(1, 3));
        assert!(!missed.check(1, 3));
        assert!(!missed.check(2, 3), "a beat starts the count again");
        assert!(!missed.check(2, 3));
        assert!(!missed.check(2, 3));
        assert!(missed.check(2, 3));
    }
}
