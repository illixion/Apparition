//! How the desktop app gets a Store: it uses the one already running for the folder, else has the
//! system start its login item, else starts one as a child it stops on quit. Then it follows it:
//! a Store that restarts has a new address and token, one that dies is started again, and one from
//! before an update is replaced once nothing is building.
//!
//! No window and no Tauri here, so it runs in tests as it does in the app.

use std::io::Write;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use apparition_core::api::paired_mac::{self, Upload};
use apparition_core::companion_channel::DeveloperRoute;
use serde_json::{Value, json};
use tokio::sync::watch;

use crate::hosted::{self, AnswerToken, Found, Run};

/// Whether the system can start the Store at login.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LoginState {
    /// Not here; what the app would need, as a word its page has a text for ("mac", "linux").
    Unavailable(&'static str),
    /// Possible, not set up yet.
    Off,
    On,
    /// The person switched it off in the system's own settings: only they can turn it on.
    NeedsApproval,
}

/// The system's side of the login item. Its calls may block.
pub trait LoginItem: Send + Sync {
    fn state(&self) -> LoginState;
    /// Sets it up if it isn't, and starts it now. `fresh` forgets it first: macOS ties an ad-hoc
    /// signed item to the exact build it was set up with, and refuses to start a newer one.
    fn start(&self, fresh: bool) -> Result<(), String>;
    fn remove(&self) -> Result<(), String>;
}

pub struct Config {
    pub dir: PathBuf,
    /// The program that runs the Store, and the arguments that make it a child's.
    pub program: PathBuf,
    pub child_args: Vec<String>,
    pub login: Option<Arc<dyn LoginItem>>,
}

/// Why the running Store will be replaced once nothing is building.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Why {
    /// It is from before an update.
    Update,
    /// The other way of running it was chosen.
    Switch,
}

#[derive(Default)]
struct Now {
    found: Option<Found>,
    since: Option<Instant>,
    answer: Option<AnswerToken>,
    waiting: Option<(Why, usize)>,
    /// What the person should know: why it isn't the login item, or why nothing runs.
    note: Option<String>,
    /// The login item didn't start it this time, so it runs as a child until that is asked for again.
    login_failed: bool,
    failures: u32,
    next_try: Option<Instant>,
    missed: u32,
    looks: u32,
}

pub struct Supervisor {
    config: Config,
    now: Mutex<Now>,
    child: Mutex<Option<Child>>,
    /// The person (or the quitting app) wants none.
    unwanted: AtomicBool,
    /// One start, stop or switch at a time.
    turn: tokio::sync::Mutex<()>,
    route: watch::Sender<Option<DeveloperRoute>>,
}

/// How long a Store may take to answer after its start. Its first look at the folder and the
/// system's first check of a new program's signature are in it.
const START: Duration = Duration::from_secs(20);
/// How long the login item gets in all, retries included: after an ad-hoc signed app was
/// replaced, macOS kept refusing a freshly set up item for up to 20 s (macOS 27.3).
const LOGIN: Duration = Duration::from_secs(50);
/// A stopping Store: its builds get 8 s.
const STOP: Duration = Duration::from_secs(12);
/// How often `follow` looks.
const LOOK: Duration = Duration::from_secs(3);

/// What came of asking a Store to stop.
enum Asked {
    Stopping,
    Busy(usize),
    Refused(String),
}

impl Supervisor {
    pub fn new(config: Config) -> Supervisor {
        crate::answers::prepare();
        Supervisor {
            config, now: Mutex::default(), child: Mutex::default(), unwanted: AtomicBool::new(false),
            turn: tokio::sync::Mutex::new(()), route: watch::Sender::new(None),
        }
    }

    /// The Store's address and token, each time they change; None while there is none.
    pub fn routes(&self) -> watch::Receiver<Option<DeveloperRoute>> {
        self.route.subscribe()
    }

    pub fn route(&self) -> Option<DeveloperRoute> {
        self.route.borrow().clone()
    }

    // ---- the setting ----

    fn preference(&self) -> PathBuf {
        self.config.dir.join("process.json")
    }

    /// Whether the person wants the Store kept running without the app. Yes until they say no.
    pub fn at_login(&self) -> bool {
        std::fs::read(self.preference()).ok().and_then(|b| serde_json::from_slice::<Value>(&b).ok())
            .and_then(|v| v["atLogin"].as_bool()).unwrap_or(true)
    }

    /// Changes that, and the running Store with it (once nothing is building).
    pub async fn set_at_login(&self, on: bool) -> Result<(), String> {
        let _turn = self.turn.lock().await;
        std::fs::create_dir_all(&self.config.dir).and_then(|()| std::fs::write(self.preference(), json!({ "atLogin": on }).to_string())).map_err(|e| e.to_string())?;
        {
            let mut now = self.now.lock().unwrap();
            now.login_failed = false;
            now.note = None;
        }
        self.bring_up().await.map(|_| ())
    }

    async fn login_state(&self) -> LoginState {
        match self.config.login.clone() {
            Some(item) => tokio::task::spawn_blocking(move || item.state()).await.unwrap_or(LoginState::Unavailable("")),
            None => LoginState::Unavailable("none"),
        }
    }

    /// How the Store should run now.
    async fn wanted(&self) -> Run {
        let failed = self.now.lock().unwrap().login_failed;
        if !failed && self.at_login() && matches!(self.login_state().await, LoginState::Off | LoginState::On) { Run::Login } else { Run::Child }
    }

    // ---- starting and stopping ----

    /// The running Store, started if there is none.
    pub async fn ensure(&self) -> Result<DeveloperRoute, String> {
        let _turn = self.turn.lock().await;
        self.unwanted.store(false, Ordering::SeqCst);
        self.bring_up().await
    }

    /// `ensure`, for a caller that has the turn.
    async fn bring_up(&self) -> Result<DeveloperRoute, String> {
        let result = self.find_or_start().await;
        let mut now = self.now.lock().unwrap();
        match &result {
            Ok(_) => { now.failures = 0; now.next_try = None; now.missed = 0; }
            Err(error) => {
                now.failures += 1;
                now.next_try = Some(Instant::now() + LOOK * 2u32.pow(now.failures.min(5)));
                now.note = Some(error.clone());
                now.found = None;
                self.publish(None);
            }
        }
        result
    }

    async fn find_or_start(&self) -> Result<DeveloperRoute, String> {
        let mut found = self.look().await;
        // Another copy of this app's child, whose app has just quit: it is on its way out.
        if let Some(f) = &found && f.run == Some(Run::Child) && !self.is_our_child(f) {
            self.gone(f, STOP).await;
            found = self.look().await;
        }
        let Some(found) = found else { return self.start().await };
        let Some(why) = self.outdated(&found).await else {
            self.now.lock().unwrap().waiting = None;
            return Ok(self.adopt(found).await);
        };
        match self.ask_stop(&found, true).await {
            Asked::Stopping => {
                self.gone(&found, STOP).await;
                self.start().await
            }
            Asked::Busy(busy) => {
                self.now.lock().unwrap().waiting = Some((why, busy));
                Ok(self.adopt(found).await)
            }
            Asked::Refused(error) => {
                eprintln!("the running Store can't be replaced: {error}");
                self.now.lock().unwrap().waiting = None;
                Ok(self.adopt(found).await)
            }
        }
    }

    /// Why a running Store should be replaced by one of this app's, if it should. One a person
    /// runs in a terminal, and one of another program, are theirs.
    async fn outdated(&self, found: &Found) -> Option<Why> {
        let run = found.run.filter(|r| *r != Run::Terminal)?;
        if found.program.as_deref() != Some(self.config.program.as_path()) {
            return None;
        }
        // The program as it is on disk now, not as this app was started: an app from before an
        // update must not take turns with the Store from after it.
        if hosted::stamp(&self.config.program).is_some_and(|now| found.stamp.as_deref() != Some(&now)) {
            return Some(Why::Update);
        }
        (run != self.wanted().await).then_some(Why::Switch)
    }

    async fn start(&self) -> Result<DeveloperRoute, String> {
        self.now.lock().unwrap().waiting = None;
        if self.wanted().await == Run::Login {
            match self.start_login().await {
                Ok(found) => {
                    self.now.lock().unwrap().note = None;
                    return Ok(self.adopt(found).await);
                }
                Err(error) => {
                    // One the person switched off is asked again when they allow it (`follow_once`).
                    let failed = self.login_state().await != LoginState::NeedsApproval;
                    let mut now = self.now.lock().unwrap();
                    now.login_failed = failed;
                    now.note = Some(format!("The login item didn't start the Store ({error}), so it runs only while Apparition is open."));
                }
            }
        } else if !self.at_login() && self.login_state().await == LoginState::On {
            // The person chose the other way: nothing is left behind to start at login.
            if let Some(item) = self.config.login.clone() && let Ok(Err(error)) = tokio::task::spawn_blocking(move || item.remove()).await {
                self.now.lock().unwrap().note = Some(format!("Couldn't remove the login item: {error}"));
            }
        }
        let found = self.start_child().await?;
        Ok(self.adopt(found).await)
    }

    async fn start_login(&self) -> Result<Found, String> {
        let item = self.config.login.clone().ok_or("there is none")?;
        let until = Instant::now() + LOGIN;
        let mut fresh = false;
        loop {
            let asked = item.clone();
            let started = tokio::task::spawn_blocking(move || asked.start(fresh)).await.map_err(|e| e.to_string())?;
            let wait = if fresh { Duration::from_secs(6) } else { Duration::from_secs(15) };
            let error = match started {
                Ok(()) => match self.appears(wait, |_| true).await {
                    Some(found) => return Ok(found),
                    None => "it didn't answer".to_string(),
                },
                Err(error) => error,
            };
            if Instant::now() >= until || self.login_state().await == LoginState::NeedsApproval {
                return Err(error);
            }
            fresh = true;
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
    }

    async fn start_child(&self) -> Result<Found, String> {
        self.end_child(Duration::ZERO).await;
        let answer = AnswerToken::new();
        let mut command = Command::new(&self.config.program);
        command.args(&self.config.child_args).stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::null());
        // Windows: a program without a console can't point its own output at a file.
        #[cfg(windows)]
        if let Ok(log) = crate::process::open_log(&self.config.dir) {
            if let Ok(copy) = log.try_clone() {
                command.stdout(copy);
            }
            command.stderr(log);
        }
        let mut child = command.spawn().map_err(|e| format!("Couldn't start the Store: {e}"))?;
        // The token goes first and the pipe stays open: the Store ends when it closes.
        if let Some(pipe) = child.stdin.as_mut() {
            let _ = pipe.write_all(format!("{}\n", answer.expose()).as_bytes()).and_then(|()| pipe.flush());
        }
        let pid = child.id();
        *self.child.lock().unwrap() = Some(child);
        self.now.lock().unwrap().answer = Some(answer);
        let found = self.appears(START, |s| s.child_runs()).await;
        match found {
            Some(found) if found.pid == Some(pid) => Ok(found),
            // Someone else's came first; ours has seen that and ended.
            Some(found) => Ok(found),
            None => {
                self.end_child(Duration::from_secs(1)).await;
                let said = std::fs::read_to_string(crate::process::log_path(&self.config.dir)).ok()
                    .and_then(|log| log.lines().last().map(String::from)).unwrap_or_default();
                Err(format!("The Store didn't start. {said}").trim().to_string())
            }
        }
    }

    /// Notes `found` as the Store in use, with the answer token it gives this app, if it does.
    async fn adopt(&self, found: Found) -> DeveloperRoute {
        let route = found.route.clone();
        let answer = if self.is_our_child(&found) {
            self.now.lock().unwrap().answer.clone()
        } else if found.run == Some(Run::Login) {
            crate::answers::ask(&self.config.dir, &route).await
        } else {
            None
        };
        {
            let mut now = self.now.lock().unwrap();
            if now.found.as_ref().is_none_or(|old| !same(&old.route, &route)) {
                now.since = Some(Instant::now());
            }
            now.answer = answer;
            now.found = Some(found);
        }
        self.publish(Some(route.clone()));
        route
    }

    fn publish(&self, route: Option<DeveloperRoute>) {
        self.route.send_if_modified(|old| {
            let changed = match (&*old, &route) {
                (Some(a), Some(b)) => !same(a, b),
                (None, None) => false,
                _ => true,
            };
            if changed {
                *old = route;
            }
            changed
        });
    }

    /// Stops the Store, its builds with it, until `ensure` is called again.
    pub async fn stop(&self) {
        self.unwanted.store(true, Ordering::SeqCst);
        let _turn = self.turn.lock().await;
        if let Some(found) = self.look().await {
            let _ = self.ask_stop(&found, false).await;
            self.gone(&found, STOP).await;
        }
        self.end_child(STOP).await;
        let mut now = self.now.lock().unwrap();
        now.found = None;
        now.waiting = None;
        now.answer = None;
        drop(now);
        self.publish(None);
    }

    /// Replaces the Store that waits for its builds without waiting for them.
    pub async fn replace_now(&self) -> Result<(), String> {
        let _turn = self.turn.lock().await;
        if let Some(found) = self.look().await && self.outdated(&found).await.is_some() {
            if let Asked::Refused(error) = self.ask_stop(&found, false).await {
                return Err(error);
            }
            self.gone(&found, STOP).await;
        }
        self.bring_up().await.map(|_| ())
    }

    /// The app is quitting: its child goes with it, and a Store the system runs stays. Blocks
    /// until the child has ended, its builds with it.
    pub fn quit(&self) {
        self.unwanted.store(true, Ordering::SeqCst);
        let Some(mut child) = self.child.lock().unwrap().take() else { return };
        drop(child.stdin.take());
        let until = Instant::now() + STOP;
        while matches!(child.try_wait(), Ok(None)) {
            if Instant::now() >= until {
                let _ = child.kill();
                let _ = child.wait();
                return;
            }
            std::thread::sleep(Duration::from_millis(30));
        }
    }

    // ---- following it ----

    /// Keeps the app's idea of the Store true, and the Store running, until the app ends.
    pub async fn follow(&self) {
        loop {
            tokio::time::sleep(LOOK).await;
            self.follow_once().await;
        }
    }

    async fn follow_once(&self) {
        // Someone is starting or stopping it right now.
        let Ok(_turn) = self.turn.try_lock() else { return };
        if self.unwanted.load(Ordering::SeqCst) {
            return;
        }
        let child_ended = self.child.lock().unwrap().is_some() && !self.child_runs();
        if child_ended {
            self.child.lock().unwrap().take();
        }
        if let Some(found) = self.look().await {
            let (known, waiting, look_closer) = {
                let mut now = self.now.lock().unwrap();
                now.missed = 0;
                now.looks = now.looks.wrapping_add(1);
                (now.found.as_ref().is_some_and(|old| same(&old.route, &found.route)), now.waiting.is_some(), now.looks.is_multiple_of(10))
            };
            // Now and then: the login item may have been allowed since, or the program updated.
            if waiting || look_closer && self.outdated(&found).await.is_some() {
                let _ = self.bring_up().await;
            } else if !known {
                eprintln!("the Store restarted (process {})", found.pid.unwrap_or(0));
                self.adopt(found).await;
            }
            return;
        }
        let due = {
            let mut now = self.now.lock().unwrap();
            now.missed += 1;
            // The system starts its own again by itself: it gets a few looks first.
            let patience = if now.found.as_ref().is_some_and(|f| f.run == Some(Run::Login)) { 4 } else { 1 };
            now.missed >= patience && now.next_try.is_none_or(|t| Instant::now() >= t)
        };
        self.publish(None);
        if due {
            let _ = self.bring_up().await;
        }
    }

    // ---- what the app shows and uses ----

    /// The token that proves an answer comes from this app (`approvals::ANSWER_HEADER`). None when
    /// the Store wouldn't take it from this app: one run in a terminal, or from another version.
    pub async fn answer_token(&self) -> Option<AnswerToken> {
        let (answer, found) = {
            let now = self.now.lock().unwrap();
            (now.answer.clone(), now.found.clone())
        };
        match (answer, found) {
            (Some(answer), Some(_)) => Some(answer),
            (None, Some(found)) if found.run == Some(Run::Login) => {
                let answer = crate::answers::ask(&self.config.dir, &found.route).await?;
                let mut now = self.now.lock().unwrap();
                if now.found.as_ref().is_some_and(|f| same(&f.route, &found.route)) {
                    now.answer = Some(answer.clone());
                }
                Some(answer)
            }
            _ => None,
        }
    }

    /// How many builds and installs quitting this app would stop: none when the Store stays.
    pub async fn lost_on_quit(&self) -> usize {
        let Some(found) = self.now.lock().unwrap().found.clone().filter(|f| self.is_our_child(f)) else { return 0 };
        match call(&found.route, "GET", "/host/process", None).await {
            Ok((200, body)) => body["busy"].as_u64().unwrap_or(0) as usize,
            _ => 0,
        }
    }

    pub async fn status(&self) -> Value {
        let login = self.login_state().await;
        let at_login = self.at_login();
        let now = self.now.lock().unwrap();
        let found = now.found.as_ref();
        json!({
            "running": found.is_some(),
            "port": found.map(|f| f.route.address.port()),
            "uptimeSeconds": now.since.filter(|_| found.is_some()).map(|s| s.elapsed().as_secs()),
            // "login", "child", "terminal", or null for a Store from an older Apparition.
            "run": found.and_then(|f| f.run).map(Run::name),
            "version": found.and_then(|f| f.version.clone()),
            "pid": found.and_then(|f| f.pid),
            "atLogin": at_login,
            "loginItem": match &login {
                LoginState::Unavailable(_) => "unavailable", LoginState::Off => "off", LoginState::On => "on", LoginState::NeedsApproval => "needsApproval",
            },
            "loginReason": match &login { LoginState::Unavailable(why) if !why.is_empty() => Some(*why), _ => None },
            "waiting": now.waiting.map(|(why, busy)| json!({ "why": match why { Why::Update => "update", Why::Switch => "switch" }, "busy": busy })),
            "note": now.note,
        })
    }

    // ---- small parts ----

    async fn look(&self) -> Option<Found> {
        let dir = self.config.dir.clone();
        tokio::task::spawn_blocking(move || hosted::find(&dir)).await.ok().flatten()
    }

    /// Waits for a Store to answer, while `going` says there is a point.
    async fn appears(&self, limit: Duration, going: impl Fn(&Supervisor) -> bool) -> Option<Found> {
        let until = Instant::now() + limit;
        loop {
            // Asked first: one that ended just after it answered still counts as found.
            let go_on = going(self);
            if let Some(found) = self.look().await {
                return Some(found);
            }
            if !go_on || Instant::now() >= until {
                return None;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    /// Waits for that very Store to be gone.
    async fn gone(&self, old: &Found, limit: Duration) {
        let until = Instant::now() + limit;
        while Instant::now() < until && self.look().await.is_some_and(|f| same(&f.route, &old.route)) {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    async fn ask_stop(&self, found: &Found, idle: bool) -> Asked {
        match call(&found.route, "POST", "/host/stop", Some(json!({ "idle": idle }))).await {
            Ok((200, _)) => Asked::Stopping,
            Ok((409, body)) => Asked::Busy(body["busy"].as_u64().unwrap_or(1) as usize),
            Ok((status, body)) => Asked::Refused(body["error"].as_str().map(String::from).unwrap_or_else(|| format!("HTTP {status}"))),
            Err(error) => Asked::Refused(error),
        }
    }

    fn child_runs(&self) -> bool {
        self.child.lock().unwrap().as_mut().is_some_and(|c| matches!(c.try_wait(), Ok(None)))
    }

    fn is_our_child(&self, found: &Found) -> bool {
        self.child.lock().unwrap().as_ref().is_some_and(|c| found.pid == Some(c.id()))
    }

    /// Lets go of the child: its stdin closes, which ends it, and after `limit` it is ended.
    async fn end_child(&self, limit: Duration) {
        let Some(mut child) = self.child.lock().unwrap().take() else { return };
        drop(child.stdin.take());
        let until = Instant::now() + limit;
        while matches!(child.try_wait(), Ok(None)) {
            if Instant::now() >= until {
                let _ = child.kill();
                let _ = child.wait();
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }
}

fn same(a: &DeveloperRoute, b: &DeveloperRoute) -> bool {
    a.address == b.address && a.token == b.token
}

/// A call to the Store's own routes, as its host.
async fn call(route: &DeveloperRoute, method: &str, path: &str, body: Option<Value>) -> Result<(u16, Value), String> {
    let bytes = body.map(|b| b.to_string()).unwrap_or_default();
    let upload = if bytes.is_empty() { Upload::None } else { Upload::Bytes(bytes.as_bytes()) };
    let content_type = (!bytes.is_empty()).then_some("application/json");
    let path = format!("/api/service/v1{path}");
    let request = paired_mac::local_developer(route.address, &route.token, method, &path, content_type, upload);
    let reply = tokio::time::timeout(Duration::from_secs(10), request).await.map_err(|_| "the Store didn't answer".to_string())?.map_err(|e| e.to_string())?;
    Ok((reply.status, serde_json::from_slice(&reply.body).unwrap_or(Value::Null)))
}
