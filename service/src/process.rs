//! The Store as a process of its own: what `apparition store serve`, the login item and the
//! desktop app's child process all run.
//!
//! It ends on SIGTERM or Ctrl-C, when a client asks (`POST .../host/stop`), when the app that
//! started it as a child is gone (its stdin closes), and, for one the system starts at login,
//! when its program has been deleted. Its builds end with it.
//!
//! The exit code tells launchd and systemd whether to start it again: 0 means it is meant to be
//! down.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::Notify;

use crate::hosted::{self, AnswerToken, Hosted, Options, Run};

/// How long stopped builds get to end by themselves. launchd and systemd give the whole process
/// 30 s (the login item's plist, the user unit).
const BUILDS_END: Duration = Duration::from_secs(8);
/// How often a login item looks whether its program is still there.
const PROGRAM_CHECK: Duration = Duration::from_secs(30);

/// Runs the Store until it is told to stop. `ready` is called once it answers; what it returns
/// lives as long as the Store.
pub async fn serve<T>(mut options: Options, ready: impl FnOnce(&Hosted) -> T) -> Result<(), String> {
    crate::answers::prepare();
    let program = std::env::current_exe().ok();
    let run = options.run;
    let orphaned = Arc::new(Notify::new());
    if run == Run::Child {
        options.answer_token = lifeline(orphaned.clone());
    }
    let answer = (run == Run::Login).then(AnswerToken::new);
    if answer.is_some() {
        options.answer_token = answer.clone();
    }
    let (dir, version) = (options.dir.clone(), options.version.clone());
    // Listened for before the start: a stop during it counts.
    let mut signals = Signals::new()?;
    let started = tokio::select! {
        started = hosted::start(options) => started,
        () = signals.stop() => return Ok(()),
        () = orphaned.notified() => return Ok(()),
    };
    let mut store = match started {
        Ok(store) => store,
        // Someone runs one from a terminal, or an app from before this one hosts it: theirs is
        // the Store, and starting again and again wouldn't change that.
        Err(_) if run == Run::Login && hosted::running(&dir).is_some() => {
            eprintln!("another Store has the folder; this one isn't needed");
            return Ok(());
        }
        Err(error) => return Err(error),
    };
    eprintln!("Apparition Store {version} ({}, process {}) at http://{}", run.name(), std::process::id(), store.route.address);
    #[cfg(unix)]
    let _offer = answer.and_then(|answer| crate::answers::offer(&dir, &store.route, &answer)
        .map_err(|e| eprintln!("the desktop app can't get the answer token: {e}")).ok());
    let asked = store.stop_asked();
    let kept = ready(&store);
    let result = tokio::select! {
        () = signals.stop() => Ok(()),
        () = orphaned.notified() => Ok(()),
        // A moment for the reply to go out.
        () = asked.notified() => { tokio::time::sleep(Duration::from_millis(200)).await; Ok(()) }
        () = program_gone(program.filter(|_| run == Run::Login)) => {
            eprintln!("the app was deleted");
            Ok(())
        }
        () = store.wait() => Err("the Store stopped by itself".to_string()),
    };
    drop(kept);
    store.stop_and_wait(BUILDS_END).await;
    eprintln!("Apparition Store stopped");
    result
}

/// The app that started this process writes the answer token as one line, then keeps the pipe
/// open for as long as it lives, so the Store can't outlive it however it ends.
fn lifeline(orphaned: Arc<Notify>) -> Option<AnswerToken> {
    let token = AnswerToken::read(std::io::stdin().lock()).map_err(|e| eprintln!("no app can answer approvals: {e}")).ok();
    // A thread of its own: a blocked read would hold up the runtime's end.
    std::thread::spawn(move || {
        let _ = std::io::copy(&mut std::io::stdin().lock(), &mut std::io::sink());
        orphaned.notify_one();
    });
    token
}

/// Settles once `program` has been missing twice in a row (an update may move it aside for a
/// moment). Never, for None.
async fn program_gone(program: Option<PathBuf>) {
    let Some(program) = program else { return std::future::pending().await };
    let mut missing = 0;
    while missing < 2 {
        tokio::time::sleep(PROGRAM_CHECK).await;
        missing = if program.exists() { 0 } else { missing + 1 };
    }
}

struct Signals {
    #[cfg(unix)]
    terminate: tokio::signal::unix::Signal,
}

impl Signals {
    fn new() -> Result<Signals, String> {
        Ok(Signals {
            #[cfg(unix)]
            terminate: tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).map_err(|e| e.to_string())?,
        })
    }

    async fn stop(&mut self) {
        #[cfg(unix)]
        tokio::select! { _ = tokio::signal::ctrl_c() => {}, _ = self.terminate.recv() => {} }
        #[cfg(not(unix))]
        let _ = tokio::signal::ctrl_c().await;
    }
}

/// A line in the log (stderr), for a program that otherwise prints nothing.
pub fn note(line: &str) {
    eprintln!("{line}");
}

/// The log of a Store without a terminal, in its folder.
pub fn log_path(dir: &Path) -> PathBuf {
    dir.join("store.log")
}

/// Opens that log, starting a new one past 4 MB (one old one is kept).
pub fn open_log(dir: &Path) -> std::io::Result<std::fs::File> {
    std::fs::create_dir_all(dir)?;
    let path = log_path(dir);
    if std::fs::metadata(&path).is_ok_and(|m| m.len() > 4_000_000) {
        let _ = std::fs::rename(&path, path.with_extension("old.log"));
    }
    crate::private_file().append(true).create(true).open(path)
}

/// Sends what this process prints to that log. On Windows the app gives its child the file as
/// stdout and stderr instead.
pub fn print_to_log(dir: &Path) {
    #[cfg(unix)]
    if let Ok(log) = open_log(dir) {
        use std::os::fd::AsRawFd;
        // SAFETY: both descriptors are open; 1 and 2 become copies of the log's.
        unsafe {
            libc::dup2(log.as_raw_fd(), 1);
            libc::dup2(log.as_raw_fd(), 2);
        }
    }
    #[cfg(not(unix))]
    let _ = dir;
}
