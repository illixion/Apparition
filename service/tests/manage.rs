//! The MCP tools that manage apps, as an agent calls them: against a stand-in `apparition`, fake
//! devices and real git checkouts, worktrees included. Also who may answer an approval.

use apparition_service::{approvals::AnswerToken, debug::Fixed, devices::{App, Device, Devices, Fut, Installed}, server::{Settings, router}};
use axum::{Router, body::Body, http::Request};
use serde_json::{Value, json};
use std::{fs, io::Write, path::{Path, PathBuf}, process::Command, sync::{Arc, Mutex}, time::{Duration, Instant}};
use tower::ServiceExt;

const HOST: &str = "host-token-host-token-host-token-host-token";
const BUNDLE: &str = "com.example.app";
const EXPIRES: &str = "2099-03-04T05:06:07Z";

struct Fake {
    apps: Mutex<Vec<App>>,
    installs: Mutex<Vec<(String, PathBuf, bool)>>,
    removed: Mutex<Vec<(String, String)>>,
}

impl Fake {
    fn land(&self, device: String, ipa: PathBuf, signed_here: bool) -> Installed {
        self.installs.lock().unwrap().push((device.clone(), ipa, signed_here));
        let mut apps = self.apps.lock().unwrap();
        apps.retain(|a| a.bundle_id != BUNDLE);
        apps.push(App { bundle_id: BUNDLE.into(), name: "My App".into(), version: Some("1.0".into()), build: Some("reinstalled".into()) });
        Installed { bundle_id: BUNDLE.into(), device, seconds: 0.1, queued: false, signed_with: None }
    }
}

impl Devices for Fake {
    fn list(&self) -> Fut<'_, Vec<Device>> {
        Box::pin(async { Ok(vec![
            Device { udid: "PHONE-1".into(), name: "ixPhone".into(), platform: "iOS".into(), model: String::new() },
            Device { udid: "PAD-2".into(), name: "YPad".into(), platform: "iOS".into(), model: String::new() },
            Device { udid: "TV-3".into(), name: "Telly".into(), platform: "tvOS".into(), model: String::new() },
        ]) })
    }
    fn apps(&self, _device: String) -> Fut<'_, Vec<App>> {
        Box::pin(async { Ok(self.apps.lock().unwrap().clone()) })
    }
    fn install(&self, device: String, ipa: PathBuf) -> Fut<'_, Installed> {
        Box::pin(async move { Ok(self.land(device, ipa, true)) })
    }
    fn install_signed(&self, device: String, ipa: PathBuf) -> Fut<'_, Installed> {
        Box::pin(async move { Ok(self.land(device, ipa, false)) })
    }
    fn uninstall(&self, device: String, bundle_id: String) -> Fut<'_, ()> {
        Box::pin(async move {
            self.apps.lock().unwrap().retain(|a| a.bundle_id != bundle_id);
            self.removed.lock().unwrap().push((device, bundle_id));
            Ok(())
        })
    }
}

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git").arg("-C").arg(dir).args(args)
        .env("GIT_AUTHOR_NAME", "T").env("GIT_AUTHOR_EMAIL", "t@example.com")
        .env("GIT_COMMITTER_NAME", "T").env("GIT_COMMITTER_EMAIL", "t@example.com").output().unwrap();
    assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn commit(dir: &Path, file: &str, text: &str) {
    let path = dir.join(file);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, text).unwrap();
    git(dir, &["add", "-A"]);
    git(dir, &["commit", "-q", "-m", &format!("change {file}")]);
}

/// `apparition build`, as far as the queue sees it. `main.swift` decides what happens: BROKEN fails to
/// compile, SLOW takes a while, KEPT is answered from a kept build.
const FAKE_CLI: &str = r#"#!/bin/sh
set -e
[ "$1" = build ] || exit 2
if [ "$2" = --plan ]; then
  echo "{\"platform\":\"${PLATFORM:-iOS}\",\"bundleId\":\"com.example.new\",\"scheme\":\"New\",\"device\":\"ixPhone\",\"profileDevices\":[]}"
  exit 0
fi
app=$(pwd -P)
echo "$app :: $* :: $PLATFORM" >> "$APPARITION_BUILD_DIR/../calls"
if grep -q BROKEN main.swift; then
  echo "==> Building"; echo "$app/main.swift:3:5: error: cannot find 'nope' in scope"; echo "    nope()"; echo "trailing noise"
  echo "error: xcodebuild failed" >&2; exit 65
fi
if grep -q SLOW main.swift; then sleep 3; fi
id="b$(date +%s)$$"
dir="$APPARITION_BUILD_DIR/$id"; mkdir -p "$dir"
cp "$APPARITION_BUILD_DIR/../fixture.ipa" "$dir/tmp"
sha=$(shasum -a 256 "$dir/tmp" | cut -d' ' -f1); bytes=$(wc -c < "$dir/tmp" | tr -d ' ')
mv "$dir/tmp" "$dir/$sha.ipa"
bundle=com.example.app; [ -f bundle ] && bundle=$(cat bundle)
cat > "$dir/manifest.json" <<EOF
{"format":"apparition-build/1","buildId":"$id","createdAt":"$(date -u +%Y-%m-%dT%H:%M:%S.000Z)","project":"$app","platform":"$PLATFORM",
 "app":{"bundleId":"$bundle","name":"My App","version":"1.0","build":"$(git rev-parse --short HEAD)"},"origin":{"kind":"build-and-sign"},"signing":null,
 "artifact":{"kind":"ipa","sha256":"$sha","bytes":$bytes,"file":"$sha.ipa"},
 "source":{"stable":true,"before":{"anyDirty":false,"sources":[{"path":"$app","commit":"$(git rev-parse HEAD)","branch":"$(git rev-parse --abbrev-ref HEAD)","dirty":false}]}}}
EOF
if grep -q KEPT main.swift; then echo "  Status:      reused: already kept"; fi
echo "  Build ID:    $id"
"#;

fn fixture_ipa(path: &Path) {
    let mut zip = zip::ZipWriter::new(fs::File::create(path).unwrap());
    zip.start_file("Payload/App.app/embedded.mobileprovision", zip::write::SimpleFileOptions::default()).unwrap();
    write!(zip, "CMS<?xml version=\"1.0\"?><plist version=\"1.0\"><dict><key>UUID</key><string>U</string><key>ExpirationDate</key><date>{EXPIRES}</date></dict></plist>CMS").unwrap();
    zip.finish().unwrap();
}

struct Rig {
    app: Router,
    fake: Arc<Fake>,
    root: PathBuf,
    token: AnswerToken,
    _dir: tempfile::TempDir,
}

fn rig() -> Rig {
    let dir = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(dir.path()).unwrap();
    let app = root.join("Projects/App");
    fs::create_dir_all(&app).unwrap();
    git(&app, &["init", "-q", "-b", "main"]);
    commit(&app, "main.swift", "fine");
    commit(&app, "scripts/build-signing.conf", "PLATFORM=iOS");
    fs::create_dir_all(root.join("builds")).unwrap();
    fixture_ipa(&root.join("fixture.ipa"));
    let cli = root.join("apparition");
    fs::write(&cli, FAKE_CLI).unwrap();
    Command::new("chmod").arg("755").arg(&cli).status().unwrap();
    fs::write(root.join("config.json"), json!({
        "buildManifestDir": "builds", "apparitionCli": cli,
        "repos": [{ "name": "App", "path": app, "branches": ["main"], "platforms": [
            { "platform": "iOS", "bundleId": BUNDLE, "device": "ixPhone" },
            { "platform": "iPad", "bundleId": BUNDLE, "device": "YPad" },
        ] }],
    }).to_string()).unwrap();
    let fake = Arc::new(Fake { apps: Mutex::new(vec![
        App { bundle_id: BUNDLE.into(), name: "My App".into(), version: Some("0.9".into()), build: Some("0000000".into()) },
        App { bundle_id: "org.other.thing".into(), name: "Other".into(), version: None, build: None },
    ]), installs: Mutex::default(), removed: Mutex::default() });
    let token = AnswerToken::new();
    let router = router(Settings {
        host_token: Some(HOST.into()), key_dir: root.join("k"), debug_state_dir: root.join("debug"), browser: Arc::new(Fixed(vec![])),
        devices: Some(fake.clone() as Arc<dyn Devices>), answer_token: Some(token.clone()),
        ..Settings::new(root.join("config.json"), root.join("data"), root.join("p"))
    }).unwrap();
    Rig { app: router, fake, root, token, _dir: dir }
}

async fn http(app: &Router, method: &str, uri: &str, headers: &[(&str, &str)], body: Value) -> (u16, Value) {
    let mut req = Request::builder().method(method).uri(uri).header("host", "localhost").header("content-type", "application/json");
    for (k, v) in headers { req = req.header(*k, *v); }
    let res = app.clone().oneshot(req.body(Body::from(body.to_string())).unwrap()).await.unwrap();
    let status = res.status().as_u16();
    let bytes = axum::body::to_bytes(res.into_body(), 1 << 22).await.unwrap();
    (status, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
}

fn bearer(token: &str) -> String {
    format!("Bearer {token}")
}

/// One tool call as `apparition mcp` sends it, from `folder`: whether it is an error, and the reply.
async fn tool_from(r: &Rig, folder: Option<&Path>, computer: Option<&str>, name: &str, args: Value) -> (bool, Value) {
    let mut meta = json!({ "apparition/client": "test-agent" });
    if let Some(f) = folder { meta["apparition/folder"] = json!(f); }
    let auth = bearer(HOST);
    let mut headers = vec![("authorization", auth.as_str())];
    if let Some(c) = computer { headers.push(("x-apparition-computer", c)); }
    let message = json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": { "name": name, "arguments": args, "_meta": meta } });
    let (_, reply) = http(&r.app, "POST", "/mcp", &headers, message).await;
    let result = &reply["result"];
    let text = result["content"][0]["text"].as_str().unwrap_or_else(|| panic!("{reply}"));
    (result["isError"] == true, serde_json::from_str(text).unwrap_or_else(|_| json!(text)))
}

async fn tool(r: &Rig, name: &str, args: Value) -> (bool, Value) {
    tool_from(r, None, None, name, args).await
}

fn calls(r: &Rig) -> Vec<String> {
    fs::read_to_string(r.root.join("calls")).unwrap_or_default().lines().map(String::from).collect()
}

fn next(v: &Value) -> String {
    v["next"].as_array().map(|n| n.iter().filter_map(Value::as_str).collect::<Vec<_>>().join("\n")).unwrap_or_default()
}

#[tokio::test]
async fn the_tools_are_listed_with_status_first_and_short_instructions() {
    let r = rig();
    let auth = bearer(HOST);
    let (_, list) = http(&r.app, "POST", "/mcp", &[("authorization", &auth)], json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list" })).await;
    let names: Vec<&str> = list["result"]["tools"].as_array().unwrap().iter().filter_map(|t| t["name"].as_str()).collect();
    assert_eq!(names, ["status", "build", "job", "builds", "install", "update", "reports", "remove", "apps", "help", "call", "inject", "trace", "panel"]);
    let (_, init) = http(&r.app, "POST", "/mcp", &[("authorization", &auth)], json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {} })).await;
    let text = init["result"]["instructions"].as_str().unwrap();
    assert!(text.contains("Call `status` first") && text.contains("rather than xcodebuild, devicectl") && text.contains("_profile"), "{text}");
    assert!(text.len() < 3000, "every session loads them: {}", text.len());
}

#[tokio::test]
async fn an_agent_builds_its_worktree_not_the_registered_checkout() {
    let r = rig();
    let app = r.root.join("Projects/App");
    let tree = r.root.join("Worktrees/App-fix");
    git(&app, &["worktree", "add", "-q", "-b", "fix", tree.to_str().unwrap()]);
    fs::create_dir_all(tree.join("Sources/Deep")).unwrap();
    // By a folder deep inside it, by the working directory alone, and by name from inside it.
    for (folder, args) in [(None, json!({ "path": tree.join("Sources/Deep") })), (Some(tree.join("Sources")), json!({})), (Some(tree.clone()), json!({ "project": "app" })), (Some(tree.clone()), json!({ "project": "." }))] {
        let (failed, built) = tool_from(&r, folder.as_deref(), None, "build", args.clone()).await;
        assert!(!failed, "{args}: {built:#}");
        assert_eq!((&built["status"], &built["branch"], &built["worktree"]), (&json!("success"), &json!("fix"), &json!(tree)), "{built:#}");
        assert_eq!(built["askedBy"], "test-agent");
        assert!(calls(&r).last().unwrap().starts_with(&format!("{} :: build --no-deploy", tree.display())), "{:?}", calls(&r));
        assert!(next(&built).starts_with("install {"), "{built:#}");
    }
    // By name from elsewhere: the registered checkout.
    let (_, built) = tool(&r, "build", json!({ "project": "App", "platform": "ios" })).await;
    assert_eq!((&built["branch"], &built["folder"]), (&json!("main"), &json!(app)), "{built:#}");
    // A branch: its last commit, in a clean clone.
    let (_, built) = tool(&r, "build", json!({ "project": "App", "branch": "fix" })).await;
    assert_eq!((&built["status"], &built["branch"]), (&json!("success"), &json!("fix")), "{built:#}");
    assert!(calls(&r).last().unwrap().contains("/data/clones/"));
    let (failed, no) = tool(&r, "build", json!({ "project": "App", "branch": "--upload-pack=x" })).await;
    assert!(failed && no.as_str().unwrap().contains("has no local branch"), "{no}");

    // A paired computer's folder means nothing here.
    let (failed, no) = tool_from(&r, Some(&tree), Some("Gaming PC"), "build", json!({})).await;
    assert!(failed && no.as_str().unwrap().contains("name the `project`"), "{no}");
    let (failed, built) = tool_from(&r, None, Some("Gaming PC"), "build", json!({ "repo": "App" })).await;
    assert!(!failed && built["askedBy"] == "test-agent on Gaming PC", "{built:#}");
}

#[tokio::test]
async fn a_worktree_without_its_ignored_conf_is_told_how_to_get_it() {
    let r = rig();
    let app = r.root.join("Projects/App");
    git(&app, &["rm", "-q", "--cached", "scripts/build-signing.conf"]);
    commit(&app, ".gitignore", "scripts/build-signing.conf\n");
    let tree = r.root.join("tree");
    git(&app, &["worktree", "add", "-q", "-b", "x", tree.to_str().unwrap()]);
    let (failed, no) = tool(&r, "build", json!({ "project": tree })).await;
    let no = no.as_str().unwrap();
    assert!(failed && no.contains("has no build-signing.conf") && no.contains(&format!("cp '{}' '{}'", app.join("scripts/build-signing.conf").display(), tree.join("scripts/build-signing.conf").display())), "{no}");
    assert!(calls(&r).is_empty());
}

#[tokio::test]
async fn a_failed_build_answers_with_the_compiler_errors_and_a_reused_one_says_so() {
    let r = rig();
    let app = r.root.join("Projects/App");
    fs::write(app.join("main.swift"), "BROKEN").unwrap();
    let (failed, no) = tool(&r, "build", json!({ "project": "App", "platform": "iOS" })).await;
    assert!(failed);
    assert_eq!(no["errors"][0], "main.swift:3:5: error: cannot find 'nope' in scope", "{no:#}");
    assert!(!no.to_string().contains("trailing noise") && next(&no).contains("\"log\":200"), "{no:#}");
    let (_, status) = tool(&r, "status", json!({})).await;
    assert_eq!(status["failed"][0]["job"], no["job"], "{status:#}");
    let (_, log) = tool(&r, "job", json!({ "jobId": no["job"], "log": 50 })).await;
    assert!(log["log"].as_str().unwrap().contains("trailing noise"));

    fs::write(app.join("main.swift"), "KEPT").unwrap();
    let (_, yes) = tool(&r, "build", json!({ "project": "App", "platform": "iOS" })).await;
    assert_eq!(yes["reused"], true, "{yes:#}");
    assert!(yes["note"].as_str().unwrap().contains("nothing was compiled"));
    let (_, status) = tool(&r, "status", json!({})).await;
    assert!(status.get("failed").is_none(), "put right since: {status:#}");
}

#[tokio::test]
async fn a_long_build_returns_its_job_and_can_be_followed_and_cancelled() {
    let r = rig();
    fs::write(r.root.join("Projects/App/main.swift"), "SLOW").unwrap();
    let started = Instant::now();
    let (failed, job) = tool(&r, "build", json!({ "project": "App", "platform": "iOS", "timeout": 1 })).await;
    assert!(!failed && started.elapsed() < Duration::from_millis(2900), "{job:#}");
    assert_eq!(job["status"], "running", "{job:#}");
    assert_eq!(next(&job), format!("job {{\"id\":{}}}", job["job"]));
    let (_, status) = tool(&r, "status", json!({})).await;
    assert_eq!(status["jobs"][0]["job"], job["job"]);
    let (_, ended) = tool(&r, "job", json!({ "id": job["job"].to_string() })).await;
    assert_eq!(ended["status"], "success", "{ended:#}");

    let (_, job) = tool(&r, "build", json!({ "project": "App", "platform": "iOS", "wait": 0 })).await;
    let (_, gone) = tool(&r, "job", json!({ "id": job["job"], "cancel": true })).await;
    assert_eq!(gone["status"], "cancelled");
    let (failed, none) = tool(&r, "job", json!({ "id": 5 })).await;
    assert!(failed && none.as_str().unwrap().contains("there is no job 5"));
    let (_, list) = tool(&r, "job", json!({})).await;
    assert_eq!(list["jobs"].as_array().unwrap().len(), 2);
}

#[tokio::test]
async fn launching_asks_for_a_device_and_makes_a_debug_session() {
    let r = rig();
    let (failed, no) = tool(&r, "build", json!({ "project": "App", "run": true })).await;
    assert!(failed && no.as_str().unwrap().contains("name the `device`") && no.as_str().unwrap().contains("iPad on YPad"), "{no}");
    let (failed, no) = tool(&r, "build", json!({ "project": "App", "device": "Watch" })).await;
    assert!(failed && no.as_str().unwrap().contains("targets: iOS on ixPhone"), "{no}");
    let (failed, no) = tool(&r, "build", json!({ "project": "Ap" })).await;
    assert!(failed && no.as_str().unwrap().contains("did you mean App?"), "{no}");
    let (failed, no) = tool(&r, "build", json!({ "project": "App", "run": "maybe" })).await;
    assert!(failed && no.as_str().unwrap().contains("must be true or false"), "{no}");
    let (_, ran) = tool(&r, "build", json!({ "project": "App", "deviceName": "IXPHONE", "launch": true, "inject": true, "debug": true })).await;
    assert_eq!(ran["result"][0], "installed and launched on ixPhone", "{ran:#}");
    assert!(calls(&r)[0].contains("build --run --mcp --device ixPhone --debug --inject-backend dynamic :: iOS"), "{:?}", calls(&r));
    assert_eq!(next(&ran), "help {\"app\":\"com.example.app@ixPhone\"}");
}

#[tokio::test]
async fn an_unregistered_folder_says_how_to_add_it_and_then_builds() {
    let r = rig();
    let new = r.root.join("New");
    fs::create_dir_all(&new).unwrap();
    git(&new, &["init", "-q", "-b", "main"]);
    commit(&new, "main.swift", "fine");
    let (failed, no) = tool(&r, "build", json!({ "project": new })).await;
    assert!(failed && no.as_str().unwrap().contains("has no build-signing.conf"), "{no}");
    commit(&new, "build-signing.conf", "PLATFORM=iOS");
    fs::write(new.join("bundle"), "com.example.new").unwrap();
    let (failed, no) = tool(&r, "build", json!({ "project": new })).await;
    let exact = format!("build {}", json!({ "project": new, "register": true }));
    assert!(failed && no.as_str().unwrap().contains(&exact), "{no}");
    let (_, status) = tool_from(&r, Some(&new), None, "status", json!({})).await;
    assert!(next(&status).contains(&exact), "{status:#}");
    assert!(!fs::read_to_string(r.root.join("config.json")).unwrap().contains("com.example.new"), "nothing is added unasked");
    let (failed, built) = tool(&r, "build", json!({ "project": new, "register": true })).await;
    assert!(!failed && built["status"] == "success" && built["app"] == "New", "{built:#}");
}

#[tokio::test]
async fn status_builds_install_and_update_agree() {
    let r = rig();
    let app = r.root.join("Projects/App");
    let (_, built) = tool(&r, "build", json!({ "project": "App", "platform": "iOS" })).await;
    let (_, list) = tool(&r, "builds", json!({ "app": "com.example.app" })).await;
    let first = &list["builds"][0];
    assert_eq!((&first["build"], &first["branch"], &first["expires"]), (&built["build"], &json!("main"), &json!(EXPIRES)), "{list:#}");
    let (failed, no) = tool(&r, "install", json!({ "build": built["build"], "device": "Telly" })).await;
    assert!(failed && no.as_str().unwrap().contains("Telly runs tvOS"), "{no}");
    let (failed, no) = tool(&r, "install", json!({ "app": "App" })).await;
    assert!(failed && no.as_str().unwrap().contains("devices: ixPhone, YPad, Telly"), "{no}");
    let (failed, done) = tool(&r, "install", json!({ "app": "App", "device": "ixphone" })).await;
    assert!(!failed && done["result"][0] == "installed on ixPhone", "{done:#}");
    let landed = r.fake.installs.lock().unwrap().clone();
    assert!(landed.len() == 1 && landed[0].0 == "PHONE-1" && !landed[0].2, "as signed: {landed:?}");
    // The fake reports another number than was built; the real one reports the build's.
    r.fake.apps.lock().unwrap().iter_mut().for_each(|a| if a.bundle_id == BUNDLE { a.build = Some(git(&app, &["rev-parse", "--short", "HEAD"])) });

    let (_, status) = tool(&r, "status", json!({ "refresh": true, "app": "App" })).await;
    let row = |s: &Value, d: &str| s["apps"].as_array().unwrap().iter().find(|a| a["device"] == d).cloned().unwrap();
    assert_eq!(row(&status, "ixPhone")["status"], "current", "{status:#}");
    assert!(row(&status, "ixPhone")["expires"].as_str().unwrap().starts_with("2099-03-04 ("), "{status:#}");

    commit(&app, "main.swift", "better");
    let (_, status) = tool(&r, "status", json!({})).await;
    assert_eq!((&row(&status, "ixPhone")["status"], &row(&status, "ixPhone")["why"][0]), (&json!("behind"), &json!("App: change main.swift")), "{status:#}");
    assert!(next(&status).contains("update {\"app\":\"App\"}"), "{status:#}");
    let before = calls(&r).len();
    let (_, check) = tool(&r, "update", json!({ "app": "App", "device": "ixPhone", "dryRun": true })).await;
    assert_eq!((check["behind"].as_array().unwrap().len(), calls(&r).len()), (1, before), "{check:#}");
    let (failed, updated) = tool(&r, "update", json!({ "app": "App", "device": "ixPhone" })).await;
    assert!(!failed && updated["status"] == "success" && updated["askedBy"] == "test-agent", "{updated:#}");
    assert!(r.fake.installs.lock().unwrap().len() > 1);
}

#[tokio::test]
async fn an_app_built_in_a_worktree_that_is_gone_follows_the_main_branch_again() {
    let r = rig();
    let app = r.root.join("Projects/App");
    let tree = r.root.join("tree");
    git(&app, &["worktree", "add", "-q", "-b", "fix", tree.to_str().unwrap()]);
    commit(&tree, "main.swift", "fixed");
    let (_, built) = tool(&r, "build", json!({ "project": tree, "device": "ixPhone" })).await;
    assert_eq!(built["status"], "success", "{built:#}");
    r.fake.apps.lock().unwrap().iter_mut().for_each(|a| if a.bundle_id == BUNDLE { a.build = Some(git(&tree, &["rev-parse", "--short", "HEAD"])) });
    git(&app, &["merge", "-q", "--ff-only", "fix"]);
    git(&app, &["worktree", "remove", "--force", tree.to_str().unwrap()]);
    git(&app, &["branch", "-q", "-d", "fix"]);
    let (_, status) = tool(&r, "status", json!({ "refresh": true, "device": "ixPhone" })).await;
    assert_eq!((&status["apps"][0]["branch"], &status["apps"][0]["status"]), (&json!("main"), &json!("current")), "{status:#}");
}

#[tokio::test]
async fn reports_list_and_open_a_crash_and_stay_in_their_folder() {
    let r = rig();
    let logs = r.root.join("data/crashlogs");
    fs::create_dir_all(&logs).unwrap();
    fs::write(logs.join("a.ips"), "raw").unwrap();
    fs::write(logs.join("a.txt"), "Thread 0 crashed: main.swift:7").unwrap();
    fs::write(logs.join("index.json"), json!({ "entries": [{ "id": "aaaa1111-0000", "file": "a.ips", "symbolicated": "a.txt", "device": "ixPhone", "bundleId": BUNDLE, "appName": "My App", "build": "9", "capturedAt": 1_700_000_000_000u64 }] }).to_string()).unwrap();
    let id = "11111111-2222-3333-4444-555555555555";
    let files = r.root.join("data/traces").join(id).join("files");
    fs::create_dir_all(files.join("logs")).unwrap();
    fs::write(files.join("logs/app.log"), "hello").unwrap();
    fs::write(files.join("../meta.json"), json!({ "id": id, "receivedAt": 1_800_000_000_000u64, "app": { "bundleId": "org.other.thing", "name": "Other" } }).to_string()).unwrap();
    let (_, all) = tool(&r, "reports", json!({})).await;
    assert_eq!((all["total"].as_u64(), &all["reports"][0]["id"]), (Some(2), &json!(id)), "{all:#}");
    let (_, one) = tool(&r, "reports", json!({ "project": "App" })).await;
    assert_eq!((one["total"].as_u64(), &one["reports"][0]["kind"]), (Some(1), &json!("crash log")), "{one:#}");
    let (_, text) = tool(&r, "reports", json!({ "id": "aaaa1111-0000" })).await;
    assert_eq!(text["text"], "Thread 0 crashed: main.swift:7");
    let (_, trace) = tool(&r, "reports", json!({ "id": id })).await;
    assert_eq!(trace["files"], json!(["logs/app.log"]), "{trace:#}");
    let (_, file) = tool(&r, "reports", json!({ "id": id, "file": "logs/app.log" })).await;
    assert_eq!(file["text"], "hello");
    for bad in ["../meta.json", "/etc/passwd", "nope"] {
        let (failed, _) = tool(&r, "reports", json!({ "id": id, "file": bad })).await;
        assert!(failed, "{bad}");
    }
}

async fn approvals(r: &Rig) -> Value {
    http(&r.app, "GET", "/api/service/v1/approvals", &[("authorization", &bearer(HOST))], Value::Null).await.1
}

async fn answer(r: &Rig, id: &str, allow: bool) -> u16 {
    http(&r.app, "POST", &format!("/api/service/v1/approvals/{id}"), &[("authorization", &bearer(HOST)), ("x-apparition-answer", r.token.expose())], json!({ "allow": allow })).await.0
}

#[tokio::test]
async fn removing_an_app_waits_for_the_person_and_happens_once() {
    let r = rig();
    let (failed, no) = tool(&r, "remove", json!({ "app": "App" })).await;
    assert!(failed && no.as_str().unwrap().contains("`device` is required"), "{no}");
    let (failed, no) = tool(&r, "remove", json!({ "app": "com.not.there", "device": "ixPhone", "wait": 0 })).await;
    assert!(failed && no.as_str().unwrap().contains("isn't installed"), "{no}");
    let (failed, no) = tool(&r, "remove", json!({ "app": "App", "device": "ixPhone", "what": "everything" })).await;
    assert!(failed && no.as_str().unwrap().contains("app or data"), "{no}");
    assert_eq!(approvals(&r).await["approvals"], json!([]), "nothing was asked");

    let (failed, waiting) = tool(&r, "remove", json!({ "app": "App", "device": "ixPhone", "wait": 0 })).await;
    assert!(!failed && waiting["status"] == "waiting for the user", "{waiting:#}");
    let id = waiting["approval"].as_str().unwrap().to_string();
    let shown = approvals(&r).await["approvals"][0].clone();
    assert_eq!((&shown["client"], &shown["action"], &shown["app"], &shown["device"], &shown["status"]), (&json!("test-agent"), &json!("uninstall"), &json!("My App"), &json!("ixPhone"), &json!("pending")), "{shown:#}");
    assert!(shown["loses"].to_string().contains("everything it stored"), "{shown:#}");
    let (_, status) = tool(&r, "status", json!({})).await;
    assert_eq!(status["waitingForTheUser"][0]["approval"], json!(id));
    assert!(r.fake.removed.lock().unwrap().is_empty());

    assert_eq!(answer(&r, &id, true).await, 200);
    // The yes is for this app on this device, from this agent.
    for other in [json!({ "app": "org.other.thing", "device": "ixPhone", "approval": id }), json!({ "app": "App", "device": "YPad", "approval": id })] {
        let (failed, no) = tool(&r, "remove", other.clone()).await;
        assert!(failed && no.as_str().unwrap().contains("something else"), "{other}: {no}");
    }
    let (failed, _) = tool_from(&r, None, Some("Gaming PC"), "remove", json!({ "app": "App", "device": "ixPhone", "approval": id })).await;
    assert!(failed);
    assert!(r.fake.removed.lock().unwrap().is_empty());
    let (failed, gone) = tool(&r, "remove", json!({ "app": BUNDLE, "device": "ixPhone", "id": id })).await;
    assert!(!failed && gone["status"] == "uninstalled", "{gone:#}");
    assert_eq!(*r.fake.removed.lock().unwrap(), [("PHONE-1".to_string(), BUNDLE.to_string())]);
}

#[tokio::test]
async fn a_no_is_a_no_and_an_answer_wakes_the_waiting_call() {
    let r = Arc::new(rig());
    let asking = r.clone();
    let call = tokio::spawn(async move { tool(&asking, "remove", json!({ "app": "App", "device": "ixPhone", "wait": 30 })).await });
    let id = loop {
        if let Some(id) = approvals(&r).await["approvals"][0]["id"].as_str() { break id.to_string() }
        tokio::time::sleep(Duration::from_millis(20)).await;
    };
    assert_eq!(answer(&r, &id, false).await, 200);
    let (failed, no) = tokio::time::timeout(Duration::from_secs(5), call).await.unwrap().unwrap();
    assert!(failed && no.as_str().unwrap().contains("the user said no"), "{no}");
    assert!(r.fake.removed.lock().unwrap().is_empty());
    assert_eq!(answer(&r, &id, true).await, 409, "a no can't be turned into a yes");
}

#[tokio::test]
async fn only_the_app_answers_not_the_agent_token_a_paired_computer_or_a_password_session() {
    let r = rig();
    let host = bearer(HOST);
    let (status, _) = http(&r.app, "POST", "/api/service/v1/host/web-ui", &[("authorization", &host)], json!({ "enabled": true, "password": "correct horse" })).await;
    assert_eq!(status, 200);
    let (_, session) = http(&r.app, "POST", "/api/service/connect", &[], json!({ "password": "correct horse" })).await;
    let session = bearer(session["token"].as_str().unwrap());
    let (_, waiting) = tool(&r, "remove", json!({ "app": "App", "device": "ixPhone", "wait": 0 })).await;
    let id = waiting["approval"].as_str().unwrap().to_string();
    let path = format!("/api/service/v1/approvals/{id}");
    let answer_token = r.token.expose();
    let refused: [&[(&str, &str)]; 7] = [
        &[("authorization", &host)],
        &[("authorization", &host), ("x-apparition-answer", HOST)],
        &[("authorization", &host), ("x-apparition-answer", "")],
        &[("authorization", &host), ("x-apparition-computer", "Gaming PC"), ("x-apparition-answer", answer_token)],
        &[("authorization", &session)],
        &[("authorization", &session), ("x-apparition-answer", answer_token)],
        &[("authorization", &host), ("x-apparition-answer", answer_token), ("origin", "https://evil.example")],
    ];
    for headers in refused {
        let (status, body) = http(&r.app, "POST", &path, headers, json!({ "allow": true })).await;
        assert_eq!(status, 403, "{headers:?}: {body}");
    }
    // The answer token alone is no way in, and the browser's own routes don't have this one.
    assert_eq!(http(&r.app, "POST", &path, &[("x-apparition-answer", answer_token)], json!({ "allow": true })).await.0, 401);
    let (_, login) = http(&r.app, "POST", "/api/service/v1/host/web-link", &[("authorization", &host)], json!({})).await;
    assert!(login["path"].is_string());
    let list = approvals(&r).await;
    assert_eq!(list["approvals"][0]["status"], "pending", "{list:#}");
    assert!(!list.to_string().contains(answer_token));
    assert!(r.fake.removed.lock().unwrap().is_empty());
    assert_eq!(answer(&r, &id, true).await, 200);
}

#[tokio::test]
async fn wiping_data_is_asked_for_by_name_and_puts_the_same_build_back() {
    let r = rig();
    let (failed, no) = tool(&r, "remove", json!({ "app": "App", "device": "ixPhone", "what": "data", "wait": 0 })).await;
    assert!(failed && no.as_str().unwrap().contains("isn't kept here"), "{no}");
    let (_, built) = tool(&r, "build", json!({ "project": "App", "platform": "iOS" })).await;
    r.fake.apps.lock().unwrap().iter_mut().for_each(|a| if a.bundle_id == BUNDLE { a.build = built["number"].as_str().map(String::from) });
    let (_, waiting) = tool(&r, "remove", json!({ "app": "App", "device": "ixPhone", "what": "data", "wait": 0 })).await;
    let id = waiting["approval"].as_str().unwrap();
    assert_eq!(approvals(&r).await["approvals"][0]["action"], "wipe-data");
    assert_eq!(answer(&r, id, true).await, 200);
    // A yes to wiping isn't a yes to uninstalling.
    let (failed, _) = tool(&r, "remove", json!({ "app": "App", "device": "ixPhone", "approval": id })).await;
    assert!(failed);
    let (failed, done) = tool(&r, "remove", json!({ "app": "App", "device": "ixPhone", "what": "data", "approval": id })).await;
    assert!(!failed && done.as_str().unwrap().contains("is wiped"), "{done}");
    assert_eq!(r.fake.removed.lock().unwrap().len(), 1);
    assert_eq!(r.fake.installs.lock().unwrap().len(), 1);
}
