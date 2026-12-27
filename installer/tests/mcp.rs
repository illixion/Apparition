//! `apparition mcp` as an agent runs it: the real program on stdin and stdout, against a Store on
//! loopback with a stand-in `apparition build` and fake devices. Every tool that manages apps.
#![cfg(unix)]

#[path = "../../service/tests/bench/mod.rs"]
mod bench;

use bench::*;
use serde_json::{Value, json};
use std::{fs, path::Path, process::Stdio, time::Duration};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};

struct Agent {
    process: Child,
    stdin: ChildStdin,
    out: Lines<BufReader<ChildStdout>>,
    id: u64,
}

impl Agent {
    /// Its home is the test's folder, so no sign-in or pairing of the person running this is used.
    async fn start(home: &Path, store: &Path, folder: &Path) -> Agent {
        let mut process = Command::new(env!("CARGO_BIN_EXE_apparition")).args(["mcp", "--local"]).current_dir(folder)
            .env("HOME", home).env("XDG_DATA_HOME", home).env("APPARITION_STORE_DIR", store)
            .stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null()).kill_on_drop(true).spawn().unwrap();
        let (stdin, out) = (process.stdin.take().unwrap(), BufReader::new(process.stdout.take().unwrap()).lines());
        let mut agent = Agent { process, stdin, out, id: 0 };
        let hello = agent.send("initialize", json!({ "protocolVersion": "2025-06-18", "clientInfo": { "name": "claude-code", "version": "1" } })).await;
        assert!(hello["result"]["instructions"].as_str().unwrap().contains("Call `status` first"), "{hello}");
        agent
    }

    async fn send(&mut self, method: &str, params: Value) -> Value {
        self.id += 1;
        let line = json!({ "jsonrpc": "2.0", "id": self.id, "method": method, "params": params });
        self.stdin.write_all(format!("{line}\n").as_bytes()).await.unwrap();
        let reply = tokio::time::timeout(Duration::from_secs(60), self.out.next_line()).await.expect("no reply").unwrap().expect("it ended");
        let reply: Value = serde_json::from_str(&reply).unwrap();
        assert_eq!(reply["id"], self.id, "{reply}");
        reply
    }

    async fn tool(&mut self, name: &str, args: Value) -> (bool, Value) {
        let reply = self.send("tools/call", json!({ "name": name, "arguments": args })).await;
        let text = reply["result"]["content"][0]["text"].as_str().unwrap_or_else(|| panic!("{reply}")).to_string();
        println!("{name} {args}\n{text}\n");
        (reply["result"]["isError"] == true, serde_json::from_str(&text).unwrap_or(json!(text)))
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn an_agent_drives_every_tool_over_stdio() {
    let Bench { settings, fake, root, token, dir: _dir } = bench();
    let (address, store) = apparition_service::server::serve_loopback(settings).await.unwrap();
    let base = format!("http://{address}");
    let (home, handoff) = (root.join("home"), root.join("store"));
    for dir in [&home, &handoff] { fs::create_dir_all(dir).unwrap(); }
    fs::write(handoff.join("developer.json"), json!({ "url": base, "token": HOST }).to_string()).unwrap();
    let app = root.join("Projects/App");
    let tree = root.join("Worktrees/App-fix");
    git(&app, &["worktree", "add", "-q", "-b", "fix", tree.to_str().unwrap()]);
    commit(&tree, "main.swift", "fixed");
    let mut agent = Agent::start(&home, &handoff, &tree).await;

    let list = agent.send("tools/list", json!({})).await;
    let names: Vec<&str> = list["result"]["tools"].as_array().unwrap().iter().filter_map(|t| t["name"].as_str()).collect();
    assert_eq!(names, ["status", "build", "job", "builds", "install", "update", "reports", "remove", "apps", "help", "call", "inject", "trace", "panel", "deploy"]);

    let (failed, status) = agent.tool("status", json!({ "refresh": true })).await;
    assert!(!failed && status["apps"][0]["device"] == "ixPhone", "{status:#}");
    // No project named: the worktree the agent runs in.
    let (failed, built) = agent.tool("build", json!({ "platform": "iOS" })).await;
    assert!(!failed && built["status"] == "success" && built["branch"] == "fix" && built["askedBy"] == "claude-code", "{built:#}");
    let (_, job) = agent.tool("job", json!({ "id": built["job"], "log": 5 })).await;
    assert_eq!(job["status"], "success", "{job:#}");
    let (_, builds) = agent.tool("builds", json!({ "app": "App" })).await;
    assert_eq!(builds["builds"][0]["build"], built["build"], "{builds:#}");
    let (failed, installed) = agent.tool("install", json!({ "build": built["build"], "device": "ixPhone" })).await;
    assert!(!failed && installed["result"][0] == "installed on ixPhone", "{installed:#}");
    let (failed, _) = agent.tool("update", json!({ "check": true })).await;
    assert!(!failed);
    let (failed, reports) = agent.tool("reports", json!({})).await;
    assert!(!failed && reports["total"] == 0, "{reports:#}");
    commit(&tree, "main.swift", "BROKEN");
    let (_, broken) = agent.tool("build", json!({ "platform": "iOS" })).await;
    assert!(broken["status"] == "failed" && broken["errors"].to_string().contains("cannot find 'nope' in scope"), "{broken:#}");
    let (failed, _) = agent.tool("apps", json!({})).await;
    assert!(!failed);

    // Removing: asked, not answerable with what the agent can read, then answered by the app.
    let (_, waiting) = agent.tool("remove", json!({ "app": "App", "device": "ixPhone", "wait": 0 })).await;
    let id = waiting["approval"].as_str().unwrap_or_else(|| panic!("{waiting:#}")).to_string();
    let http = reqwest::Client::builder().no_proxy().build().unwrap();
    let answer = |allow: bool, with: Option<String>| {
        let mut request = http.post(format!("{base}/api/service/v1/approvals/{id}")).bearer_auth(HOST).json(&json!({ "allow": allow }));
        if let Some(token) = with { request = request.header("x-apparition-answer", token); }
        async move { request.send().await.unwrap().status().as_u16() }
    };
    assert_eq!((answer(true, None).await, answer(true, Some(HOST.into())).await), (403, 403));
    let (_, still) = agent.tool("remove", json!({ "app": "App", "device": "ixPhone", "wait": 0, "approval": id })).await;
    assert!(still["status"] == "waiting for the user" && fake.removed.lock().unwrap().is_empty(), "{still:#}");
    let listed: Value = http.get(format!("{base}/api/service/v1/approvals")).bearer_auth(HOST).send().await.unwrap().json().await.unwrap();
    assert!(listed["approvals"][0]["client"] == "claude-code" && !listed.to_string().contains(token.expose()), "{listed:#}");
    assert_eq!(answer(true, Some(token.expose().into())).await, 200);
    let (failed, removed) = agent.tool("remove", json!({ "app": "App", "device": "ixPhone", "approval": id })).await;
    assert!(!failed, "{removed:#}");
    assert_eq!(*fake.removed.lock().unwrap(), [("PHONE-1".to_string(), BUNDLE.to_string())]);

    drop(agent.stdin);
    assert!(tokio::time::timeout(Duration::from_secs(10), agent.process.wait()).await.unwrap().unwrap().success(), "it ends with its input");
    store.stop();
}
