//! The Store as this computer runs it, for the desktop app and `apparition store serve` alike:
//! in the Store's folder (`apparition_core::api::store_dir()`), on config.json's `port` (8484
//! by default) on loopback, with a token only this user's programs read from `developer.json`,
//! and the devices this computer is paired with (`paired_devices`).
//!
//! One Store per folder: whoever runs it holds `store.lock` there, and `start` refuses while
//! another (the app's, or `store serve` in another terminal) does. `process.rs` runs it as a
//! process of its own, and `supervise.rs` is how the desktop app starts and follows that.

use std::net::SocketAddr;
use std::path::{Path, PathBuf};

use apparition_core::companion_channel::DeveloperRoute;
use serde_json::{Value, json};

pub use crate::approvals::AnswerToken;

pub const DEFAULT_PORT: u16 = 8484;

/// The Store's folder: `APPARITION_STORE_DIR` when set (a second Store, a test), else the app's.
pub fn store_dir() -> PathBuf {
    std::env::var_os("APPARITION_STORE_DIR").filter(|d| !d.is_empty()).map(PathBuf::from).unwrap_or_else(apparition_core::api::store_dir)
}

fn handoff_path(dir: &Path) -> PathBuf {
    dir.join("developer.json")
}

/// The Store's config, made on first start: an empty project list on the usual port.
pub fn ensure_config(dir: &Path) -> Result<(PathBuf, u16), String> {
    std::fs::create_dir_all(dir.join("data")).map_err(|e| format!("Couldn't create {}: {e}", dir.display()))?;
    let path = dir.join("config.json");
    if !path.is_file() {
        let config = json!({ "port": DEFAULT_PORT, "bundlePrefix": [], "repos": [] });
        write_private(&path, (serde_json::to_string_pretty(&config).unwrap() + "\n").as_bytes())?;
    }
    let port = std::fs::read(&path)
        .ok()
        .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
        .and_then(|c| c["port"].as_u64())
        .and_then(|p| u16::try_from(p).ok())
        .unwrap_or(DEFAULT_PORT);
    Ok((path, port))
}

/// How a Store's process was started.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Run {
    /// By the system at login, on its own: it stays when the app quits.
    Login,
    /// By the app, which stops it on quit.
    Child,
    /// By a person (`apparition store serve`): nothing stops it but them.
    Terminal,
}

impl Run {
    pub fn name(self) -> &'static str {
        match self { Run::Login => "login", Run::Child => "child", Run::Terminal => "terminal" }
    }

    fn named(name: &str) -> Option<Run> {
        [Run::Login, Run::Child, Run::Terminal].into_iter().find(|r| r.name() == name)
    }
}

/// Tells one build of a program from another at the same path: its size and when it was written.
pub fn stamp(program: &Path) -> Option<String> {
    let meta = std::fs::metadata(program).ok()?;
    let written = meta.modified().ok()?.duration_since(std::time::UNIX_EPOCH).ok()?.as_nanos();
    Some(format!("{}-{written}", meta.len()))
}

/// The lock whoever runs the Store in `dir` holds. The system lets go of it however that
/// process ends, so it can't be left behind as `developer.json` can.
fn lock_file(dir: &Path) -> std::io::Result<std::fs::File> {
    std::fs::OpenOptions::new().read(true).write(true).create(true).truncate(false).open(dir.join("store.lock"))
}

/// Whether a process holds `dir`'s Store. True when the lock can't tell (a folder on a file
/// system without locks), so that the caller asks the address instead.
fn held(dir: &Path) -> bool {
    let Ok(file) = std::fs::OpenOptions::new().read(true).write(true).open(dir.join("store.lock")) else { return true };
    // Shared, so two programs looking at once don't see each other. Let go when `file` closes.
    file.try_lock_shared().is_err()
}

/// Written beside, then renamed into place, readable only by this user.
fn write_private(path: &Path, bytes: &[u8]) -> Result<(), String> {
    use std::io::Write;
    let temporary = path.with_extension("new");
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    // Windows: the profile folder's ACL already keeps other users out.
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let mut file = options.open(&temporary).map_err(|e| format!("Couldn't write {}: {e}", temporary.display()))?;
    file.write_all(bytes).map_err(|e| e.to_string())?;
    drop(file);
    std::fs::rename(&temporary, path).map_err(|e| e.to_string())
}

/// The Store running for a folder, as its `developer.json` describes it.
#[derive(Clone)]
pub struct Found {
    pub route: DeveloperRoute,
    pub pid: Option<u32>,
    /// None for a Store from before it had a process of its own.
    pub run: Option<Run>,
    pub version: Option<String>,
    /// The program it runs in, and which build of it (`stamp`) when it started.
    pub program: Option<PathBuf>,
    pub stamp: Option<String>,
}

/// The Store running for this folder, if one answers: its route and the process that runs it.
pub fn running(dir: &Path) -> Option<(DeveloperRoute, Option<u32>)> {
    find(dir).map(|found| (found.route, found.pid))
}

/// [`running`], with how it was started and from which program.
pub fn find(dir: &Path) -> Option<Found> {
    let value: Value = serde_json::from_slice(&std::fs::read(handoff_path(dir)).ok()?).ok()?;
    let address: SocketAddr = value["url"].as_str()?.strip_prefix("http://")?.parse().ok()?;
    let token = value["token"].as_str()?.to_string();
    // Left behind by a Store that didn't stop cleanly: nobody holds the folder, or nothing
    // answers there. The lock is asked first: another program may have that port by now.
    if value["lock"] == Value::Bool(true) && !held(dir) {
        return None;
    }
    std::net::TcpStream::connect_timeout(&address, std::time::Duration::from_millis(300)).ok()?;
    let pid = value["pid"].as_u64().and_then(|p| u32::try_from(p).ok());
    let text = |key: &str| value[key].as_str().map(String::from);
    Some(Found {
        route: DeveloperRoute { address, token }, pid,
        run: value["run"].as_str().and_then(Run::named), version: text("version"),
        program: text("program").map(PathBuf::from), stamp: text("stamp"),
    })
}

/// A started Store; it stops when this is dropped.
pub struct Hosted {
    pub route: DeveloperRoute,
    dir: PathBuf,
    served: crate::server::Served,
    stop_asked: std::sync::Arc<tokio::sync::Notify>,
    /// Held, not read: `dir` is this Store's until it is dropped.
    _lock: Option<std::fs::File>,
}

impl Hosted {
    /// Stops serving and its builds, and takes `developer.json` away, so nothing here tries it again.
    pub fn stop(self) {}

    /// `stop`, waiting for its builds' processes to end (they are ended after `limit`).
    pub async fn stop_and_wait(self, limit: std::time::Duration) {
        forget_handoff(&self.dir, &self.route);
        self.served.stop_and_wait(limit).await;
    }

    /// Stops it if nothing is building or installing; else says how much is.
    pub fn stop_if_idle(&self) -> Result<(), usize> {
        self.served.stop_if_idle()
    }

    /// Settles when a client asks this Store to stop (`POST .../host/stop`).
    pub fn stop_asked(&self) -> std::sync::Arc<tokio::sync::Notify> {
        self.stop_asked.clone()
    }

    /// Runs until the server stops by itself (it doesn't, short of an error).
    pub async fn wait(&mut self) {
        self.served.wait().await;
    }

    /// Why it isn't on the port config.json asks for, when it isn't.
    pub fn moved(&self) -> Option<&str> {
        self.served.moved.as_deref()
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }
}

impl Drop for Hosted {
    fn drop(&mut self) {
        self.served.stop();
        forget_handoff(&self.dir, &self.route);
    }
}

/// Removes `developer.json` only while it is still this Store's.
fn forget_handoff(dir: &Path, route: &DeveloperRoute) {
    let path = handoff_path(dir);
    let ours = std::fs::read(&path).ok().and_then(|b| serde_json::from_slice::<Value>(&b).ok())
        .is_some_and(|v| v["token"].as_str() == Some(route.token.as_str()));
    if ours {
        let _ = std::fs::remove_file(path);
    }
}

pub struct Options {
    /// The Store's folder: config.json and data/.
    pub dir: PathBuf,
    /// In place of config.json's.
    pub port: Option<u16>,
    /// How the Store introduces itself to the apps' debug servers.
    pub client_name: String,
    pub run: Run,
    /// The version of the program that runs it.
    pub version: String,
    /// Answers approvals (removing an app). The app that hosts or starts the Store makes it with
    /// `AnswerToken::new` and keeps a copy; a Store in its own process reads it from the app's
    /// pipe (`AnswerToken::read`). None: nothing can answer, and every request ends refused.
    pub answer_token: Option<AnswerToken>,
    /// Look for apps' debug servers over Bonjour and offer this computer's paired devices. Off
    /// (`APPARITION_STORE_LAN=off`), the Store touches nothing but loopback: for tests.
    pub lan: bool,
}

impl Options {
    pub fn new(client_name: String) -> Options {
        Options {
            dir: store_dir(), port: None, client_name, run: Run::Terminal, version: env!("CARGO_PKG_VERSION").into(), answer_token: None,
            lan: std::env::var("APPARITION_STORE_LAN").as_deref() != Ok("off"),
        }
    }
}

/// How long `start` waits for a Store that is stopping to let go of the folder.
const HANDOVER: std::time::Duration = std::time::Duration::from_secs(12);

/// Starts the Store with this computer's pairings, and writes `developer.json` for the
/// programs here (`apparition mcp`, `apparition store`).
pub async fn start(options: Options) -> Result<Hosted, String> {
    let Options { dir, port, client_name, run, version, answer_token, lan } = options;
    let (config, config_port) = ensure_config(&dir)?;
    let until = tokio::time::Instant::now() + HANDOVER;
    let lock = loop {
        if let Some((route, pid)) = running(&dir) {
            let by = pid.map(|p| format!(" (process {p})")).unwrap_or_default();
            return Err(format!("A Store for {} already runs at http://{}{by}: the Apparition app's, or `apparition store serve` elsewhere.", dir.display(), route.address));
        }
        let file = lock_file(&dir).map_err(|e| format!("Couldn't open {}: {e}", dir.join("store.lock").display()))?;
        match file.try_lock() {
            Ok(()) => break Some(file),
            // Held, but nothing answers: another Store is starting or stopping.
            Err(std::fs::TryLockError::WouldBlock) if tokio::time::Instant::now() < until => tokio::time::sleep(std::time::Duration::from_millis(100)).await,
            Err(std::fs::TryLockError::WouldBlock) => return Err(format!("Another process holds the Store in {} but doesn't answer.", dir.display())),
            // No locks on this file system: the address alone tells, as above.
            Err(std::fs::TryLockError::Error(_)) => break None,
        }
    };
    let token = crate::auth::new_token();
    let mut settings = crate::server::Settings::new(config, dir.join("data"), dir.join("public"));
    settings.port = Some(port.unwrap_or(config_port));
    // The web UI compiled into this binary, not a folder.
    settings.public_dir = None;
    settings.host_token = Some(token.clone());
    settings.client_name = client_name;
    if lan {
        settings.devices = Some(std::sync::Arc::new(crate::paired_devices::CoreDevices::new()));
    } else {
        settings.browser = std::sync::Arc::new(crate::debug::Fixed(Vec::new()));
    }
    settings.run = run.name();
    settings.version = version.clone();
    settings.answer_token = answer_token;
    let stop_asked = std::sync::Arc::new(tokio::sync::Notify::new());
    settings.stop = Some(stop_asked.clone());
    let (address, served) = crate::server::serve_loopback(settings).await.map_err(|e| e.to_string())?;
    let route = DeveloperRoute { address, token };
    let program = std::env::current_exe().ok();
    let body = json!({
        "url": format!("http://{}", route.address), "token": route.token, "pid": std::process::id(),
        "run": run.name(), "version": version, "stamp": program.as_deref().and_then(stamp), "program": program, "lock": lock.is_some(),
    });
    // On failure `served` is dropped here, which stops it.
    write_private(&handoff_path(&dir), body.to_string().as_bytes())?;
    Ok(Hosted { route, dir, served, stop_asked, _lock: lock })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn options(dir: &Path) -> Options {
        Options { dir: dir.into(), port: Some(0), lan: false, ..Options::new("test".into()) }
    }

    #[tokio::test]
    async fn a_handoff_nobody_holds_is_not_a_running_store() {
        let dir = tempfile::tempdir().unwrap();
        // What a killed Store leaves, with its port taken by another program since.
        let other = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let left = |lock: bool| json!({ "url": format!("http://{}", other.local_addr().unwrap()), "token": "t", "lock": lock }).to_string();
        drop(lock_file(dir.path()).unwrap());
        std::fs::write(handoff_path(dir.path()), left(true)).unwrap();
        assert!(find(dir.path()).is_none(), "the folder is free, whatever has the port");
        std::fs::write(handoff_path(dir.path()), left(false)).unwrap();
        assert!(find(dir.path()).is_some(), "an older Store has no lock to ask");
        std::fs::write(handoff_path(dir.path()), left(true)).unwrap();
        let store = start(options(dir.path())).await.unwrap();
        let found = find(dir.path()).unwrap();
        assert_eq!((found.run, found.route.address), (Some(Run::Terminal), store.route.address));
        assert_eq!(found.stamp, stamp(&std::env::current_exe().unwrap()));
    }

    #[tokio::test]
    async fn a_start_waits_for_the_store_that_is_stopping() {
        let dir = tempfile::tempdir().unwrap();
        ensure_config(dir.path()).unwrap();
        let stopping = lock_file(dir.path()).unwrap();
        stopping.try_lock().unwrap();
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(400)).await;
            drop(stopping);
        });
        start(options(dir.path())).await.unwrap();
    }

    #[tokio::test]
    async fn one_store_per_folder_and_its_handoff_goes_with_it() {
        let dir = tempfile::tempdir().unwrap();
        let first = start(options(dir.path())).await.unwrap();
        let config: Value = serde_json::from_slice(&std::fs::read(dir.path().join("config.json")).unwrap()).unwrap();
        assert_eq!(config["port"], DEFAULT_PORT, "a new folder gets the usual port");
        let (route, pid) = running(dir.path()).expect("developer.json names the running Store");
        assert_eq!((route.address, pid), (first.route.address, Some(std::process::id())));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(dir.path().join("developer.json")).unwrap().permissions().mode();
            assert_eq!(mode & 0o077, 0, "the token is this user's alone");
        }
        let second = start(options(dir.path())).await;
        assert!(second.err().unwrap().contains("already runs"));
        first.stop();
        assert!(!dir.path().join("developer.json").exists());
    }
}
