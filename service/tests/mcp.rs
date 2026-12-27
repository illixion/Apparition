//! The MCP server over HTTP, against a fake DebugTrace app, and its tool schemas and panel
//! validation against the Python `debugtrace-mcp` it replaces.


use apparition_service::{debug::{Fixed, Service, advertisement_tag, request_proof}, server::{Settings, router}};
use axum::{Json, Router, body::{Body, Bytes}, extract::State, http::{HeaderMap, Method, Request, Uri}, response::IntoResponse, routing::{get, post}};
#[cfg(target_os = "macos")]
use base64::{Engine, engine::general_purpose::STANDARD};
use serde_json::{Value, json};
use std::{path::Path, process::Command, sync::{Arc, Mutex}};
use tower::ServiceExt;

const HOST: &str = "abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNO12";
const TOKEN: &str = "command-token-for-build-one";
const PYTHON_TOOL: &str = "../../DebugTrace/Tools/debugtrace-mcp";

type Calls = Arc<Mutex<Vec<Value>>>;

async fn fake_root(State(calls): State<Calls>, uri: axum::http::Uri) -> impl IntoResponse {
    let decoded = |prefix| uri.query().and_then(|q| q.strip_prefix(prefix)).map(|v: &str| v.replace("%20", " ").replace("%2F", "/"));
    calls.lock().unwrap().push(json!({ "help": decoded("endpoint="), "module": decoded("module=") }));
    Json(json!({ "ok": true, "endpoints": ["_info"] }))
}

async fn fake_nonce() -> impl IntoResponse {
    Json(json!({ "nonce": "n0", "expiresIn": 30 }))
}

async fn fake_call(State(calls): State<Calls>, headers: HeaderMap, method: Method, uri: Uri, raw: Bytes) -> impl IntoResponse {
    // A launch record is a trusted address and gets the bearer; an advertisement's gets a proof.
    let header = headers["authorization"].to_str().unwrap();
    let proof = format!("DebugTrace-HMAC nonce=n0, mac={}", request_proof(TOKEN, "n0", method.as_str(), uri.path_and_query().map_or("/", |p| p.as_str()), &raw));
    assert!(header == format!("Bearer {TOKEN}") || header == proof, "unexpected authorization: {header}");
    let body: Value = serde_json::from_slice(&raw).unwrap();
    calls.lock().unwrap().push(body.clone());
    match body["name"].as_str().unwrap() {
        "_info" => Json(json!({ "ok": true, "data": { "app": { "bundleId": "com.x.app" }, "process": { "pid": 5 } } })).into_response(),
        "_screenshot" => ([("content-type", "image/png")], vec![1u8, 2, 3]).into_response(),
        "_file" => ([("content-type", "application/zip")], vec![9u8; 10]).into_response(),
        "_big" => Json(json!({ "ok": true, "data": { "entries": (0..4000).map(|i| format!("log line number {i} with padding padding padding")).collect::<Vec<_>>(), "lastSequence": 4000, "returned": 4000 } })).into_response(),
        "_bigobject" => Json(json!({ "ok": true, "data": { "blob": "x".repeat(70_000), "other": 1 } })).into_response(),
        "_trace" => Json(json!({ "ok": true, "data": { "download": "/trace.zip", "filename": "app-trace.zip", "traceId": "t1", "signed": true, "files": [{ "path": "a.log" }] } })).into_response(),
        "_patches" => Json(json!({ "ok": true, "data": { "patches": [] } })).into_response(),
        "_inject" => Json(json!({ "ok": true, "data": { "output": "42" } })).into_response(),
        "_fail" => (axum::http::StatusCode::BAD_REQUEST, Json(json!({ "ok": false, "error": { "message": "nope" } }))).into_response(),
        name => Json(json!({ "ok": true, "data": { "echo": name, "args": body["arguments"] } })).into_response(),
    }
}

struct Rig {
    app: Router,
    calls: Calls,
    dir: tempfile::TempDir,
}

async fn rig(services: bool) -> Rig {
    let dir = tempfile::tempdir().unwrap();
    let calls: Calls = Arc::default();
    let fake = Router::new().route("/_nonce", get(fake_nonce)).route("/", get(fake_root)).route("/_call", post(fake_call)).route("/trace.zip", get(|| async { vec![0x50u8, 0x4b, 3, 4] })).with_state(calls.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move { axum::serve(listener, fake).await.unwrap() });
    let state = dir.path().join("state");
    let keys = state.join("keys");
    std::fs::create_dir_all(&keys).unwrap();
    std::fs::write(keys.join("build1.json"), json!({ "keyId": "build1", "commandToken": TOKEN, "bundleId": "com.x.app", "device": "Vision Pro", "build": "9" }).to_string()).unwrap();
    let project = dir.path().join("project");
    std::fs::create_dir_all(&project).unwrap();
    let list = if services { vec![Service { instance: "app".into(), host: "127.0.0.1".into(), port,
        txt: [("n".to_string(), "n1".to_string()), ("t".to_string(), advertisement_tag(TOKEN, "n1")), ("name".to_string(), "My App".to_string())].into() }] } else { vec![] };
    if services {
        // the launch record supplies the project root, as build-and-sign --run --mcp writes it
        let sessions = state.join("sessions");
        std::fs::create_dir_all(&sessions).unwrap();
        std::fs::write(sessions.join("a.json"), json!({ "bundleId": "com.x.app", "device": "Vision Pro", "keyId": "build1", "url": format!("http://127.0.0.1:{port}"), "pid": 999_999, "projectRoot": project, "startedAt": "t0" }).to_string()).unwrap();
    }
    // No command line there: what is handed to one (`inject`) must not reach the installed one.
    std::fs::write(dir.path().join("config.json"), json!({ "apparitionCli": dir.path().join("no-apparition") }).to_string()).unwrap();
    let app = router(Settings {
        host_token: Some(HOST.into()), key_dir: keys, debug_state_dir: state, browser: Arc::new(Fixed(list)), client_name: "Test".into(),
        ..Settings::new(dir.path().join("config.json"), dir.path().join("data"), dir.path().join("p"))
    }).unwrap();
    Rig { app, calls, dir }
}

async fn rpc(app: &Router, message: Value) -> (u16, Value) {
    let res = app.clone().oneshot(Request::builder().method("POST").uri("/mcp").header("host", "localhost").header("authorization", format!("Bearer {HOST}"))
        .header("content-type", "application/json").body(Body::from(message.to_string())).unwrap()).await.unwrap();
    let status = res.status().as_u16();
    let bytes = axum::body::to_bytes(res.into_body(), 1 << 22).await.unwrap();
    (status, if bytes.is_empty() { Value::Null } else { serde_json::from_slice(&bytes).unwrap() })
}

async fn tool(app: &Router, name: &str, args: Value) -> Value {
    let (_, v) = rpc(app, json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": { "name": name, "arguments": args } })).await;
    v["result"].clone()
}

fn text_of(result: &Value) -> String {
    result["content"][0]["text"].as_str().unwrap_or("").to_string()
}

#[tokio::test]
async fn the_protocol_basics_and_the_bearer() {
    let r = rig(false).await;
    let (status, v) = rpc(&r.app, json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize", "params": { "protocolVersion": "2025-03-26" } })).await;
    assert_eq!(status, 200);
    assert_eq!((v["result"]["protocolVersion"].as_str(), v["result"]["serverInfo"]["name"].as_str()), (Some("2025-03-26"), Some("debugtrace-apps")));
    assert!(v["result"]["instructions"].as_str().unwrap().contains("Call `status` first"));
    let (_, v) = rpc(&r.app, json!({ "jsonrpc": "2.0", "id": 2, "method": "initialize", "params": { "protocolVersion": "1999" } })).await;
    assert_eq!(v["result"]["protocolVersion"], "2025-06-18");
    assert_eq!(rpc(&r.app, json!({ "jsonrpc": "2.0", "id": 3, "method": "ping" })).await.1["result"], json!({}));
    assert_eq!(rpc(&r.app, json!({ "jsonrpc": "2.0", "method": "notifications/initialized" })).await.0, 202, "a notification gets no body");
    let (_, v) = rpc(&r.app, json!({ "jsonrpc": "2.0", "id": 4, "method": "nope" })).await;
    assert_eq!(v["error"]["code"], -32601);
    let (_, v) = rpc(&r.app, json!({ "jsonrpc": "2.0", "id": 5, "method": "tools/call", "params": { "name": "nope" } })).await;
    assert_eq!(v["error"]["code"], -32602);
    let (_, v) = rpc(&r.app, json!([{ "jsonrpc": "2.0", "id": 1, "method": "ping" }])).await;
    assert_eq!(v["error"]["message"], "batches are not supported");

    for (auth, expect) in [(None, 401), (Some("Bearer wrong"), 401)] {
        let mut b = Request::builder().method("POST").uri("/mcp").header("host", "localhost");
        if let Some(a) = auth { b = b.header("authorization", a); }
        assert_eq!(r.app.clone().oneshot(b.body(Body::from("{}")).unwrap()).await.unwrap().status(), expect);
    }
    let res = r.app.clone().oneshot(Request::builder().uri("/mcp").header("host", "localhost").header("authorization", format!("Bearer {HOST}")).body(Body::empty()).unwrap()).await.unwrap();
    assert_eq!(res.status(), 405);
}

#[tokio::test]
async fn the_debugging_tools_schemas_are_the_python_tools() {
    let r = rig(false).await;
    let (_, v) = rpc(&r.app, json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list" })).await;
    let script = "import importlib.machinery as m, importlib.util as u, sys, json\nl=m.SourceFileLoader('d',sys.argv[1]);s=u.spec_from_loader('d',l);mod=u.module_from_spec(s);l.exec_module(mod)\nprint(json.dumps({'tools':mod.TOOLS,'instructions':mod.INSTRUCTIONS}))";
    let Some(out) = Command::new("python3").args(["-I", "-c", script, PYTHON_TOOL]).output().ok().filter(|o| o.status.success()) else { return };
    let python: Value = serde_json::from_slice(&out.stdout).unwrap();
    // The Store's own tools (tests/manage.rs) come first; the six debugging tools stay the Python tool's.
    let tools = v["result"]["tools"].as_array().unwrap();
    let debugging: Vec<&Value> = tools.iter().filter(|t| python["tools"].as_array().unwrap().iter().any(|p| p["name"] == t["name"])).collect();
    assert_eq!(json!(debugging), python["tools"], "the Rust tool list drifted from debugtrace-mcp: regenerate service/src/mcp_tools.json");
    assert_eq!(debugging.len(), 6);
}

#[tokio::test]
async fn apps_help_and_call_with_the_forgiving_arguments() {
    let r = rig(true).await;
    let apps = tool(&r.app, "apps", json!({})).await;
    let text = text_of(&apps);
    assert!(!text.contains(TOKEN));
    let v: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(v["apps"][0]["bundleId"], "com.x.app");
    assert_eq!(v["apps"][0]["inject"]["ready"], "unknown", "found by Bonjour, no inject directory in its launch record");

    // one app running: `app` may be left out; a flattened argument is the endpoint's own
    let res = tool(&r.app, "call", json!({ "endpoint": "echoer", "level": "error" })).await;
    let v: Value = serde_json::from_str(&text_of(&res)).unwrap();
    assert_eq!(v["data"], json!({ "echo": "echoer", "args": { "level": "error" } }));
    assert!(res["content"][1]["text"].as_str().unwrap().contains("treated as the endpoint's arguments"));
    // aliases and a JSON string
    let res = tool(&r.app, "call", json!({ "bundleId": "zzz", "name": "e", "args": "{\"a\":1}" })).await;
    assert!(text_of(&res).contains("no running app matches 'zzz'"), "{res}");
    let res = tool(&r.app, "call", json!({ "app": "my app", "name": "e", "args": "{\"a\":1}" })).await;
    assert_eq!(serde_json::from_str::<Value>(&text_of(&res)).unwrap()["data"]["args"], json!({ "a": 1 }));
    let notes = res["content"][1]["text"].as_str().unwrap();
    assert!(notes.contains("`name` was accepted as `endpoint`") && notes.contains("`args` was accepted as `arguments`") && notes.contains("JSON string"));
    // errors say what to do
    let res = tool(&r.app, "call", json!({ "arguments": {} })).await;
    assert_eq!((res["isError"].clone(), text_of(&res)), (json!(true), "`endpoint` is required\nhint: call `help` to list the app's endpoints".to_string()));
    let res = tool(&r.app, "call", json!({ "endpoint": "e", "arguments": { "a": 1 }, "extra": 2 })).await;
    assert!(text_of(&res).contains("put the endpoint's parameters inside `arguments`"));
    let res = tool(&r.app, "call", json!({ "endpoint": "e", "params": {}, "args": {} })).await;
    assert!(text_of(&res).contains("`arguments` was given twice"), "{}", text_of(&res));
    let res = tool(&r.app, "help", json!({ "endpointt": "x" })).await;
    assert!(text_of(&res).contains("did you mean `endpoint`?"), "{}", text_of(&res));
    let res = tool(&r.app, "call", json!({ "endpoint": "_fail" })).await;
    assert_eq!(res["isError"], true);

    let res = tool(&r.app, "help", json!({ "endpoint": "a b/c" })).await;
    assert!(text_of(&res).contains("\"endpoints\""));
    assert_eq!(r.calls.lock().unwrap().iter().find_map(|c| c.get("help").cloned()).unwrap(), "a b/c");
    // A multi-module process: `module` describes one module's endpoints; `endpoint` wins over it.
    tool(&r.app, "help", json!({ "module": "Spatial Home" })).await;
    tool(&r.app, "help", json!({ "endpoint": "e", "module": "all" })).await;
    let asked: Vec<Value> = r.calls.lock().unwrap().iter().filter(|c| c.get("help").is_some()).cloned().collect();
    assert_eq!(asked[asked.len() - 2], json!({ "help": null, "module": "Spatial Home" }));
    assert_eq!(asked[asked.len() - 1], json!({ "help": "e", "module": null }));

    let img = tool(&r.app, "call", json!({ "endpoint": "_screenshot" })).await;
    assert_eq!(img["content"][0], json!({ "type": "image", "data": "AQID", "mimeType": "image/png" }));
    let file = tool(&r.app, "call", json!({ "endpoint": "_file" })).await;
    let saved = serde_json::from_str::<Value>(&text_of(&file)).unwrap();
    let path = saved["savedTo"].as_str().unwrap();
    assert!(Path::new(path).starts_with(r.dir.path().join("project").join("build").join("debugtrace")) && path.ends_with("_file.zip"), "{path}");
    assert_eq!(std::fs::read(path).unwrap(), vec![9u8; 10]);
}

#[tokio::test]
async fn a_reply_too_big_for_a_tool_result_goes_to_a_file() {
    let r = rig(true).await;
    let res = tool(&r.app, "call", json!({ "endpoint": "_big" })).await;
    let v: Value = serde_json::from_str(&text_of(&res)).unwrap();
    assert!(v["note"].as_str().unwrap().contains("4000 lines, too many to return inline"));
    assert_eq!(v["newest"].as_array().unwrap().len(), 40);
    assert_eq!(v["lastSequence"], 4000);
    let saved = std::fs::read_to_string(v["savedTo"].as_str().unwrap()).unwrap();
    assert_eq!(saved.lines().count(), 4000);
    let res = tool(&r.app, "call", json!({ "endpoint": "_bigobject" })).await;
    let v: Value = serde_json::from_str(&text_of(&res)).unwrap();
    assert_eq!(v["dataKeys"], json!(["blob", "other"]));
    assert!(std::fs::metadata(v["savedTo"].as_str().unwrap()).unwrap().len() > 70_000);
}

#[tokio::test]
async fn a_trace_is_captured_and_saved_next_to_the_project() {
    let r = rig(true).await;
    let res = tool(&r.app, "trace", json!({ "note": "why", "logMinutes": 5 })).await;
    let v: Value = serde_json::from_str(&text_of(&res)).unwrap();
    assert_eq!((v["traceId"].as_str(), v["signed"].as_bool(), v["bytes"].as_u64()), (Some("t1"), Some(true), Some(4)));
    assert!(std::fs::read(v["savedTo"].as_str().unwrap()).unwrap().starts_with(b"PK"));
    let call = r.calls.lock().unwrap().iter().find(|c| c["name"] == "_trace").cloned().unwrap();
    assert_eq!(call["arguments"], json!({ "note": "why", "logMinutes": 5 }));
}

#[tokio::test]
async fn panels_are_written_listed_and_removed() {
    let r = rig(true).await;
    let ok = tool(&r.app, "panel", json!({ "name": "hdr-tuning", "title": "HDR", "controls": [{ "kind": "slider", "tunable": "hdr.peakNits" }, { "kind": "button", "endpoint": "reset", "label": "Reset" }] })).await;
    let v: Value = serde_json::from_str(&text_of(&ok)).unwrap();
    assert_eq!((v["ok"].clone(), v["controls"].clone(), v["bundleId"].clone()), (json!(true), json!(2), json!("com.x.app")));
    // the Debug routes see what the tool wrote
    let res = r.app.clone().oneshot(Request::builder().uri("/api/debug/build1/panels").header("host", "localhost").header("authorization", format!("Bearer {HOST}")).body(Body::empty()).unwrap()).await.unwrap();
    assert_eq!(res.status(), 404, "the page routes are behind the web UI, which a hosted store keeps off");
    let listed: Value = serde_json::from_str(&text_of(&tool(&r.app, "panel", json!({})).await)).unwrap();
    assert_eq!(listed["panels"][0]["name"], "hdr-tuning");
    let removed: Value = serde_json::from_str(&text_of(&tool(&r.app, "panel", json!({ "name": "hdr-tuning", "remove": true })).await)).unwrap();
    assert_eq!(removed["removed"], true);
    assert_eq!(serde_json::from_str::<Value>(&text_of(&tool(&r.app, "panel", json!({ "name": "hdr-tuning", "remove": true })).await)).unwrap()["removed"], false);
    // a panel for an app that is not running, by bundle id
    let ok = tool(&r.app, "panel", json!({ "app": "com.other.thing", "name": "p", "controls": [{ "kind": "toggle", "tunable": "x" }] })).await;
    assert_eq!(serde_json::from_str::<Value>(&text_of(&ok)).unwrap()["bundleId"], "com.other.thing");
    let _ = &r.dir;
}

#[tokio::test]
async fn panel_validation_says_what_the_python_tool_says() {
    let cases = [
        json!({ "name": "BAD", "controls": [{ "kind": "slider", "tunable": "t" }] }),
        json!({ "name": "ok", "controls": [] }),
        json!({ "name": "ok", "controls": ["x"] }),
        json!({ "name": "ok", "controls": [{ "kind": "knob", "tunable": "t" }] }),
        json!({ "name": "ok", "controls": [{ "kind": "slider" }] }),
        json!({ "name": "ok", "controls": [{ "kind": "slider", "tunable": "t", "endpoint": "e" }] }),
        json!({ "name": "ok", "controls": [{ "kind": "button", "tunable": "t" }] }),
        json!({ "name": "ok", "controls": [{ "kind": "slider", "endpoint": "e" }] }),
        json!({ "name": "ok", "controls": [{ "kind": "slider", "endpoint": "e", "argument": "a" }] }),
        json!({ "name": "ok", "controls": [{ "kind": "choice", "endpoint": "e", "argument": "a" }] }),
        json!({ "name": "ok", "controls": [{ "kind": "button", "endpoint": "e", "arguments": [] }] }),
        json!({ "name": "ok", "controls": [{ "kind": "toggle", "tunable": "t" }], "bogus": 1 }),
        json!({ "controls": [{ "kind": "toggle", "tunable": "t" }] }),
    ];
    let script = "import importlib.machinery as m, importlib.util as u, sys, json\nl=m.SourceFileLoader('d',sys.argv[1]);s=u.spec_from_loader('d',l);mod=u.module_from_spec(s);l.exec_module(mod)\nr=mod.handle({'jsonrpc':'2.0','id':1,'method':'tools/call','params':{'name':'panel','arguments':json.loads(sys.argv[2])}})['result']\nprint(json.dumps({'text':r['content'][0]['text'],'err':bool(r.get('isError'))}))";
    let r = rig(false).await;
    for args in cases {
        let mut args = args;
        args["app"] = json!("com.x.app");
        let state = r.dir.path().join("pystate");
        let Some(out) = Command::new("python3").args(["-I", "-c", script, PYTHON_TOOL, &args.to_string()])
            .env("DEBUGTRACE_STATE_DIR", &state).env("DEBUGTRACE_BROWSE_SECONDS", "0").env("DEBUGTRACE_KEY_DIR", state.join("nokeys"))
            .output().ok().filter(|o| o.status.success()) else { return };
        let python: Value = serde_json::from_slice(&out.stdout).unwrap();
        let ours = tool(&r.app, "panel", args.clone()).await;
        assert_eq!((text_of(&ours), ours["isError"] == true), (python["text"].as_str().unwrap().to_string(), python["err"].as_bool().unwrap()), "{args}");
    }
    let _: &Path = r.dir.path();
}

/// Endpoint names become file names when a reply is saved, so the MCP tool takes only real
/// endpoint names, as the web route does.
#[tokio::test]
async fn an_endpoint_name_cannot_leave_the_project() {
    let r = rig(true).await;
    for endpoint in ["../../../Library/LaunchAgents/x", "_file/../../x", "a b"] {
        let result = tool(&r.app, "call", json!({ "app": "com.x.app", "endpoint": endpoint })).await;
        assert_eq!(result["isError"], true, "{endpoint}: {result}");
        assert!(text_of(&result).contains("isn't an endpoint name"), "{result}");
    }
    assert!(!r.calls.lock().unwrap().iter().any(|c| c["name"].as_str().is_some_and(|n| n.contains('/'))));
}

/// `inject` drives the external patch tool from the project root and sends what it builds to the
/// app: reset when the app has no patches, patch, one `_inject` per library, then commit.
// Live patching runs the app's Xcode toolchain, so only a Mac's Store does it.
#[cfg(target_os = "macos")]
#[tokio::test]
async fn inject_runs_the_patch_tool_and_sends_its_libraries() {
    let r = rig(true).await;
    let dir = r.dir.path();
    let (inject_dir, log) = (dir.join("inject"), dir.join("tool.log"));
    std::fs::create_dir_all(&inject_dir).unwrap();
    // The launch record names the injection directory, as `build-and-sign --run --mcp --inject` writes it.
    let record = dir.join("state/sessions/a.json");
    let mut session: Value = serde_json::from_slice(&std::fs::read(&record).unwrap()).unwrap();
    session["injectDir"] = json!(inject_dir);
    std::fs::write(&record, session.to_string()).unwrap();
    let tool_path = dir.join("fake-inject");
    std::fs::write(&tool_path, format!("#!/bin/bash\necho \"$PWD :: $*\" >> {log}\ncase \"$1\" in\n  patch) printf 'PATCH' > {dylib}\n    echo '{{\"ok\":true,\"dylibs\":[{{\"path\":\"{dylib}\",\"label\":\"p1\",\"module\":\"M\"}}],\"commit\":[\"A.swift\"],\"record\":\"rec.json\",\"files\":{{\"A.swift\":{{\"patched\":[\"f()\"],\"warnings\":[\"reordered\"]}}}}}}';;\n  *) echo '{{\"ok\":true}}';;\nesac\n",
        log = log.display(), dylib = dir.join("p1.dylib").display())).unwrap();
    std::fs::set_permissions(&tool_path, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    unsafe { std::env::set_var("DEBUGTRACE_INJECT_TOOL", &tool_path) };

    let result = tool(&r.app, "inject", json!({ "app": "com.x.app", "files": ["A.swift"], "run": "return 1", "allowViewTypeChange": true })).await;
    assert!(result["isError"].is_null(), "{result}");
    let summary: Value = serde_json::from_str(&text_of(&result)).unwrap();
    assert_eq!(summary["applied"], json!(["p1"]));
    assert_eq!(summary["output"], "42");
    assert!(summary["timings"]["loadMs"].is_u64(), "{summary}");
    assert_eq!(summary["patched"], json!(["A.swift: f()"]));
    assert_eq!(summary["warnings"], json!(["A.swift: reordered"]));

    let sent: Vec<Value> = r.calls.lock().unwrap().iter().filter(|c| c["name"] == "_inject").cloned().collect();
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0]["arguments"]["label"], "p1");
    assert_eq!(STANDARD.decode(sent[0]["arguments"]["patch"].as_str().unwrap()).unwrap(), b"PATCH");

    let lines = std::fs::read_to_string(&log).unwrap();
    let lines: Vec<&str> = lines.lines().collect();
    assert_eq!(lines.len(), 3, "{lines:?}");
    assert!(lines[0].ends_with(&format!(":: reset --dir {}", inject_dir.display())), "{}", lines[0]);
    assert!(lines[0].starts_with(&std::fs::canonicalize(dir.join("project")).unwrap().display().to_string()), "runs from the project root: {}", lines[0]);
    assert!(lines[1].ends_with(&format!(":: patch --dir {} --file A.swift --run return 1 --allow-view-type-change", inject_dir.display())), "{}", lines[1]);
    assert!(lines[2].ends_with(&format!(":: commit --dir {} --file A.swift --record rec.json", inject_dir.display())), "{}", lines[2]);

    // Only Swift sources, and nothing the tool could read as an option.
    for bad in ["../../etc/passwd", "--evil.swift", "Notes.txt"] {
        let refused = tool(&r.app, "inject", json!({ "app": "com.x.app", "files": [bad] })).await;
        assert_eq!(refused["isError"], true, "{bad}");
        assert!(text_of(&refused).contains("is not a Swift source file"), "{refused}");
    }
    assert_eq!(std::fs::read_to_string(&log).unwrap().lines().count(), 3, "a refused call runs nothing");

    // A second client is turned away while one patch holds the ledger.
    use std::os::fd::AsRawFd;
    let held = std::fs::OpenOptions::new().create(true).append(true).open(inject_dir.join("transaction.lock")).unwrap();
    assert_eq!(unsafe { libc::flock(held.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) }, 0);
    let busy = tool(&r.app, "inject", json!({ "app": "com.x.app" })).await;
    assert!(text_of(&busy).contains("another patch is in progress"), "{busy}");
    drop(held);
}

#[tokio::test]
async fn inject_needs_a_build_made_for_patching() {
    let r = rig(true).await;
    let result = tool(&r.app, "inject", json!({ "app": "com.x.app" })).await;
    assert_eq!(result["isError"], true);
    let expected = if cfg!(target_os = "macos") { "was not launched for live patching" } else { "only a Mac has" };
    assert!(text_of(&result).contains(expected), "{result}");
}

/// Each way the Python tool names an app, and the sessions only it could reach before.
#[cfg(unix)]
#[tokio::test]
async fn apps_are_named_by_project_and_paired_ones_go_through_their_helper() {
    let r = rig(true).await;
    // The project's folder, though the app calls itself something else.
    for name in ["project", "My App", "com.x.app", "app@vision pro", "project@Vision Pro"] {
        let found = tool(&r.app, "call", json!({ "app": name, "endpoint": "ping" })).await;
        assert!(found["isError"].is_null(), "{name}: {found}");
    }

    let paired = r.dir.path().join("state/paired");
    std::fs::create_dir_all(&paired).unwrap();
    std::fs::write(paired.join("a.json"), json!({ "hostID": "host-1", "name": "Shipped on ixPhone", "key": "never shown" }).to_string()).unwrap();
    std::fs::write(paired.join("b.json"), json!({ "hostID": "--evil", "name": "Evil on ixPhone" }).to_string()).unwrap();
    let listed = text_of(&tool(&r.app, "apps", json!({})).await);
    assert!(listed.contains("Shipped") && listed.contains("paired with this Mac") && !listed.contains("never shown") && !listed.contains("Evil"), "{listed}");
    // Listed whether or not it is open, so a call that names no app means the one launched here.
    assert!(tool(&r.app, "call", json!({ "endpoint": "ping" })).await["isError"].is_null());

    // The helper answers for the app on loopback, with a token of its own; here, the same fake app.
    let sessions: Value = serde_json::from_slice(&std::fs::read(r.dir.path().join("state/sessions/a.json")).unwrap()).unwrap();
    let port = sessions["url"].as_str().unwrap().rsplit(':').next().unwrap().to_string();
    let (helper, runs) = (r.dir.path().join("rave-debug"), r.dir.path().join("runs"));
    std::fs::write(&helper, format!("#!/bin/sh\necho \"$*\" >> {}\necho '{{\"port\":{port},\"token\":\"{TOKEN}\"}}'\nexec cat >/dev/null\n", runs.display())).unwrap();
    std::fs::set_permissions(&helper, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    unsafe { std::env::set_var("DEBUGTRACE_PAIR_HELPER", &helper) };
    for _ in 0..2 {
        let called = tool(&r.app, "call", json!({ "app": "shipped@ixphone", "endpoint": "ping" })).await;
        assert!(called["isError"].is_null() && text_of(&called).contains("ping"), "{called}");
    }
    assert_eq!(std::fs::read_to_string(&runs).unwrap(), "proxy host-1\n", "started once and kept");
    let refused = tool(&r.app, "inject", json!({ "app": "Shipped" })).await;
    assert!(refused["isError"] == true && (cfg!(not(target_os = "macos")) || text_of(&refused).contains("was paired, not built here")), "{refused}");
}

#[cfg(unix)]
#[tokio::test]
async fn a_launched_app_whose_port_moved_is_one_app_at_the_new_port() {
    let r = rig(true).await;
    let record = r.dir.path().join("state/sessions/a.json");
    let mut session: Value = serde_json::from_slice(&std::fs::read(&record).unwrap()).unwrap();
    // Its console still streams, and the record has the port from before.
    let mut console = Command::new("bash").args(["-c", "exec -a 'devicectl test' sleep 60"]).spawn().unwrap();
    session["pid"] = json!(console.id());
    session["url"] = json!("http://127.0.0.1:1");
    session["token"] = json!(TOKEN);
    std::fs::write(&record, session.to_string()).unwrap();
    std::thread::sleep(std::time::Duration::from_millis(300));
    let listed: Value = serde_json::from_str(&text_of(&tool(&r.app, "apps", json!({})).await)).unwrap();
    let called = tool(&r.app, "call", json!({ "app": "com.x.app", "endpoint": "ping" })).await;
    console.kill().unwrap();
    console.wait().unwrap();
    assert_eq!(listed["apps"].as_array().unwrap().len(), 1, "{listed}");
    assert_eq!((&listed["apps"][0]["startedAt"], listed["apps"][0]["url"] != "http://127.0.0.1:1"), (&json!("t0"), true), "{listed}");
    assert!(called["isError"].is_null(), "{called}");
}

/// An Xcode run of a Mac app serves this user's agents without a token, and has no build key.
#[cfg(unix)]
#[tokio::test]
async fn a_local_app_without_a_token_is_reachable() {
    let r = rig(false).await;
    let sockets = r.dir.path().join("state/sockets");
    std::fs::create_dir_all(&sockets).unwrap();
    let stem = format!("{}-7", std::process::id());
    let info = || async { Json(json!({ "ok": true, "data": { "app": { "bundleId": "com.x.mac" }, "echo": "here" } })) };
    let app = Router::new().route("/_info", get(info)).route("/_call", post(info));
    let listener = tokio::net::UnixListener::bind(sockets.join(format!("{stem}.sock"))).unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    std::fs::write(sockets.join(format!("{stem}.json")), json!({ "bundleId": "com.x.mac", "appName": "Mac App", "tokenRequired": false }).to_string()).unwrap();
    let called = tool(&r.app, "call", json!({ "app": "Mac App", "endpoint": "ping" })).await;
    assert!(called["isError"].is_null() && text_of(&called).contains("here"), "{called}");
    let listed: Value = serde_json::from_str(&text_of(&tool(&r.app, "apps", json!({})).await)).unwrap();
    assert_eq!(listed["apps"][0]["inject"]["ready"], "unknown", "{listed}");
}
