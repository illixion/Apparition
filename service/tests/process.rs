//! The Store as a process of its own, for real: this test program starts itself as the Store (the
//! test `the_store_itself`, which does nothing otherwise), in a temporary folder, on loopback only.
#![cfg(all(unix, feature = "hosted"))]

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use apparition_core::api::paired_mac::{self, Upload};
use apparition_core::companion_channel::DeveloperRoute;
use apparition_service::hosted::{self, Options, Run};
use apparition_service::supervise::{Config, LoginItem, LoginState, Supervisor};
use serde_json::{Value, json};

/// What makes this program a Store: names that match no test but this one, which reads them.
fn args(run: &str, dir: &Path) -> Vec<String> {
    vec!["--exact".into(), "the_store_itself".into(), "--nocapture".into(), format!("store-run={run}"), format!("store-dir={}", dir.display())]
}

#[test]
fn the_store_itself() {
    let arg = |key: &str| std::env::args().find_map(|a| a.strip_prefix(key).map(String::from));
    let (Some(run), Some(dir)) = (arg("store-run="), arg("store-dir=")) else { return };
    let dir = PathBuf::from(dir);
    apparition_service::process::print_to_log(&dir);
    let run = match run.as_str() { "login" => Run::Login, "child" => Run::Child, _ => Run::Terminal };
    let options = Options { dir, port: Some(0), run, lan: false, ..Options::new("test".into()) };
    let ended = tokio::runtime::Runtime::new().unwrap().block_on(apparition_service::process::serve(options, |_| ()));
    std::process::exit(if ended.is_ok() { 0 } else { 1 });
}

/// A Store this test started, ended with it however the test ends.
struct Started(Child);

impl std::ops::Deref for Started {
    type Target = Child;
    fn deref(&self) -> &Child { &self.0 }
}

impl std::ops::DerefMut for Started {
    fn deref_mut(&mut self) -> &mut Child { &mut self.0 }
}

impl Drop for Started {
    fn drop(&mut self) {
        if matches!(self.0.try_wait(), Ok(None)) {
            signal(self.0.id(), libc::SIGTERM);
            let _ = self.0.wait();
        }
    }
}

fn spawn(run: &str, dir: &Path) -> Started {
    Started(Command::new(std::env::current_exe().unwrap()).args(args(run, dir)).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).spawn().unwrap())
}

fn signal(pid: u32, signal: i32) {
    // SAFETY: only ever a process this test started.
    unsafe { libc::kill(pid as i32, signal) };
}

fn lives(pid: u32) -> bool {
    // SAFETY: signal 0 only asks.
    unsafe { libc::kill(pid as i32, 0) == 0 }
}

async fn until(what: &str, mut done: impl FnMut() -> bool) {
    let start = Instant::now();
    while !done() {
        assert!(start.elapsed() < Duration::from_secs(30), "waited for {what}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

async fn call(route: &DeveloperRoute, method: &str, path: &str, body: Value) -> (u16, Value) {
    let body = body.to_string();
    let reply = paired_mac::local_developer(route.address, &route.token, method, &format!("/api/service/v1{path}"), Some("application/json"), Upload::Bytes(body.as_bytes())).await.unwrap();
    (reply.status, serde_json::from_slice(&reply.body).unwrap_or(Value::Null))
}

/// A login item as launchd keeps one: started when asked, and again when it is killed.
struct Login {
    dir: PathBuf,
    state: Mutex<LoginState>,
    process: Mutex<Option<Started>>,
    /// Refuse to start until set up afresh, as macOS does after an ad-hoc signed app is replaced.
    stale: Mutex<bool>,
}

impl Login {
    fn new(dir: &Path, state: LoginState) -> Arc<Login> {
        Arc::new(Login { dir: dir.into(), state: Mutex::new(state), process: Mutex::default(), stale: Mutex::new(false) })
    }
}

impl LoginItem for Login {
    fn state(&self) -> LoginState { self.state.lock().unwrap().clone() }
    fn start(&self, fresh: bool) -> Result<(), String> {
        *self.state.lock().unwrap() = LoginState::On;
        if fresh { *self.stale.lock().unwrap() = false; }
        if *self.stale.lock().unwrap() { return Err("spawn failed".into()); }
        let mut process = self.process.lock().unwrap();
        if process.as_mut().is_none_or(|p| !matches!(p.try_wait(), Ok(None))) {
            *process = Some(spawn("login", &self.dir));
        }
        Ok(())
    }
    fn remove(&self) -> Result<(), String> {
        *self.state.lock().unwrap() = LoginState::Off;
        Ok(())
    }
}

fn supervisor(dir: &Path, login: Option<Arc<Login>>) -> Arc<Supervisor> {
    let supervisor = Arc::new(Supervisor::new(Config {
        dir: dir.into(), program: std::env::current_exe().unwrap(), child_args: args("child", dir),
        login: login.map(|l| l as Arc<dyn LoginItem>),
    }));
    let follow = Arc::downgrade(&supervisor);
    tokio::spawn(async move { if let Some(s) = follow.upgrade() { s.follow().await } });
    supervisor
}

/// A project whose "build" starts a long child of its own and says nothing, so a stop has
/// something to end. `ignore` makes both deaf to SIGTERM.
fn slow_project(dir: &Path, ignore: bool) {
    let app = dir.join("App");
    std::fs::create_dir_all(&app).unwrap();
    let git = |args: &[&str]| assert!(Command::new("git").arg("-C").arg(&app).args(args).stdout(Stdio::null()).status().unwrap().success());
    git(&["init", "-q", "-b", "main"]);
    git(&["-c", "user.name=t", "-c", "user.email=t@example.com", "-c", "commit.gpgsign=false", "commit", "-q", "--allow-empty", "-m", "one"]);
    let cli = dir.join("cli");
    let trap = if ignore { "trap '' TERM" } else { ":" };
    std::fs::write(&cli, format!("#!/bin/sh\n{trap}\nsleep 120 &\necho \"$$ $!\" > {}\nwait\nwait\n", dir.join("pids").display())).unwrap();
    std::fs::set_permissions(&cli, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    std::fs::write(dir.join("config.json"), json!({ "port": 0, "buildManifestDir": "builds", "apparitionCli": cli,
        "repos": [{ "name": "App", "path": app, "branches": ["main"], "platforms": [{ "platform": "iOS", "bundleId": "com.example.app", "device": "Phone" }] }] }).to_string()).unwrap();
}

/// Queues that build and waits for its processes: the command's and its child's ids.
async fn build(dir: &Path, route: &DeveloperRoute) -> Vec<u32> {
    let (status, body) = call(route, "POST", "/build", json!({ "repo": "App", "device": "Phone", "targetPlatform": "iOS", "branch": "main", "install": "none" })).await;
    assert_eq!(status, 200, "{body}");
    let pids = dir.join("pids");
    let read = || std::fs::read_to_string(&pids).unwrap_or_default().split_whitespace().filter_map(|p| p.parse().ok()).collect::<Vec<u32>>();
    until("the build", || read().len() == 2).await;
    let found = read();
    std::fs::remove_file(&pids).unwrap();
    found
}

fn job_error(dir: &Path) -> String {
    let queue: Value = serde_json::from_slice(&std::fs::read(dir.join("data/queue.json")).unwrap()).unwrap();
    queue["jobs"].as_array().unwrap().last().unwrap()["error"].as_str().unwrap_or("").to_string()
}

#[tokio::test(flavor = "multi_thread")]
async fn sigterm_ends_the_store_and_its_builds() {
    for ignore in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        slow_project(dir.path(), ignore);
        let mut store = spawn("terminal", dir.path());
        until("the Store", || hosted::find(dir.path()).is_some()).await;
        let route = hosted::find(dir.path()).unwrap().route;
        let pids = build(dir.path(), &route).await;
        assert!(pids.iter().all(|p| lives(*p)));
        signal(store.id(), libc::SIGTERM);
        until("its end", || matches!(store.try_wait(), Ok(Some(_)))).await;
        assert!(store.wait().unwrap().success(), "a stop asked for is a clean one");
        assert!(pids.iter().all(|p| !lives(*p)), "no build outlives its Store (deaf to SIGTERM: {ignore})");
        assert!(hosted::find(dir.path()).is_none() && !dir.path().join("developer.json").exists());
        assert_eq!(job_error(dir.path()), "the Store stopped during the build");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_child_ends_with_the_app_and_is_started_again_when_killed() {
    let dir = tempfile::tempdir().unwrap();
    let app = supervisor(dir.path(), None);
    let first = app.ensure().await.unwrap();
    let mut routes = app.routes();
    routes.mark_unchanged();
    let status = app.status().await;
    assert_eq!((&status["run"], &status["loginItem"]), (&json!("child"), &json!("unavailable")));
    let pid = status["pid"].as_u64().unwrap() as u32;

    // The answer token reached the app, and only it: not the file every program here can read.
    let answer = app.answer_token().await.unwrap();
    assert!(!std::fs::read_to_string(dir.path().join("developer.json")).unwrap().contains(answer.expose()));
    let ask = |answer: String| {
        let url = format!("http://{}/api/service/v1/host/process", first.address);
        let _ = rustls::crypto::ring::default_provider().install_default();
        let request = reqwest::Client::new().get(url).bearer_auth(&first.token).header(apparition_service::approvals::ANSWER_HEADER, answer);
        async move { request.send().await.unwrap().json::<Value>().await.unwrap()["answers"].clone() }
    };
    assert_eq!(ask(answer.expose().into()).await, json!(true));
    assert_eq!(ask(first.token.clone()).await, json!(false));

    signal(pid, libc::SIGKILL);
    until("a new Store", || app.route().is_some_and(|r| r.token != first.token)).await;
    assert!(routes.has_changed().unwrap(), "the app hears of it");
    let second = app.status().await["pid"].as_u64().unwrap() as u32;
    assert_ne!(second, pid);
    assert!(app.answer_token().await.is_some());

    tokio::task::block_in_place(|| app.quit());
    assert!(!lives(second), "a child Store goes with the app");
    assert!(hosted::find(dir.path()).is_none());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_login_store_outlives_the_app_and_hands_the_next_one_the_answer_token() {
    let dir = tempfile::tempdir().unwrap();
    let login = Login::new(dir.path(), LoginState::Off);
    let app = supervisor(dir.path(), Some(login.clone()));
    app.ensure().await.unwrap();
    let status = app.status().await;
    assert_eq!((&status["run"], &status["loginItem"], &status["note"]), (&json!("login"), &json!("on"), &Value::Null));
    assert!(app.answer_token().await.is_some());
    tokio::task::block_in_place(|| app.quit());
    let pid = status["pid"].as_u64().unwrap() as u32;
    assert!(lives(pid) && hosted::find(dir.path()).is_some());

    // The app opened again finds it.
    let app = supervisor(dir.path(), Some(login.clone()));
    app.ensure().await.unwrap();
    assert_eq!(app.status().await["pid"], json!(pid));
    assert!(app.answer_token().await.is_some());

    // A second one started for the same folder sees that and ends without a fuss.
    assert!(spawn("login", dir.path()).wait().unwrap().success());

    // The person prefers it to stop with the app: once its build is done, or at once if they say so.
    slow_project(dir.path(), false);
    let route = app.route().unwrap();
    let pids = build(dir.path(), &route).await;
    app.set_at_login(false).await.unwrap();
    let status = app.status().await;
    assert_eq!((&status["run"], &status["waiting"]), (&json!("login"), &json!({ "why": "switch", "busy": 1 })));
    assert!(pids.iter().all(|p| lives(*p)), "a running build isn't stopped unasked");
    app.replace_now().await.unwrap();
    let status = app.status().await;
    assert_eq!((&status["run"], &status["loginItem"], &status["waiting"]), (&json!("child"), &json!("off"), &Value::Null));
    assert!(pids.iter().all(|p| !lives(*p)));
    app.stop().await;
    assert!(hosted::find(dir.path()).is_none());
}

#[tokio::test(flavor = "multi_thread")]
async fn without_the_login_item_it_is_a_child_and_says_why() {
    let dir = tempfile::tempdir().unwrap();
    let app = supervisor(dir.path(), Some(Login::new(dir.path(), LoginState::NeedsApproval)));
    app.ensure().await.unwrap();
    let status = app.status().await;
    assert_eq!((&status["run"], &status["loginItem"], &status["atLogin"]), (&json!("child"), &json!("needsApproval"), &json!(true)));
    app.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_login_item_that_refuses_is_set_up_afresh() {
    let dir = tempfile::tempdir().unwrap();
    let login = Login::new(dir.path(), LoginState::On);
    *login.stale.lock().unwrap() = true;
    let app = supervisor(dir.path(), Some(login.clone()));
    app.ensure().await.unwrap();
    assert_eq!(app.status().await["run"], "login");
}

#[tokio::test(flavor = "multi_thread")]
async fn an_update_replaces_the_store_once_its_build_is_done() {
    let dir = tempfile::tempdir().unwrap();
    slow_project(dir.path(), false);
    let login = Login::new(dir.path(), LoginState::On);
    let app = supervisor(dir.path(), Some(login.clone()));
    let route = app.ensure().await.unwrap();
    let pids = build(dir.path(), &route).await;
    tokio::task::block_in_place(|| app.quit());
    // The running Store as one from another build of this program would describe itself.
    let handoff = dir.path().join("developer.json");
    let mut value: Value = serde_json::from_slice(&std::fs::read(&handoff).unwrap()).unwrap();
    value["stamp"] = json!("older");
    std::fs::write(&handoff, value.to_string()).unwrap();

    let app = supervisor(dir.path(), Some(login.clone()));
    app.ensure().await.unwrap();
    assert_eq!(app.status().await["waiting"], json!({ "why": "update", "busy": 1 }));
    assert_eq!(app.route().unwrap().token, route.token, "the old one goes on meanwhile");
    signal(pids[1], libc::SIGTERM);
    until("the new Store", || app.route().is_some_and(|r| r.token != route.token)).await;
    let status = app.status().await;
    assert_eq!((&status["run"], &status["waiting"]), (&json!("login"), &Value::Null));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_store_run_in_a_terminal_is_used_and_left_alone() {
    let dir = tempfile::tempdir().unwrap();
    let mut theirs = spawn("terminal", dir.path());
    until("the Store", || hosted::find(dir.path()).is_some()).await;
    let app = supervisor(dir.path(), None);
    app.ensure().await.unwrap();
    assert_eq!(app.status().await["run"], "terminal");
    assert!(app.answer_token().await.is_none(), "it never gave this app one");
    tokio::task::block_in_place(|| app.quit());
    assert!(lives(theirs.id()));
    // It ends, and an app that still runs takes over.
    let app = supervisor(dir.path(), None);
    app.ensure().await.unwrap();
    signal(theirs.id(), libc::SIGTERM);
    theirs.wait().unwrap();
    until("the app's own", || hosted::find(dir.path()).is_some_and(|f| f.run == Some(Run::Child))).await;
    app.stop().await;
}
