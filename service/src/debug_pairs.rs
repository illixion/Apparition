//! Apps whose person paired them with this Mac (RAVESDK's RAVEDebugAccess: six digits compared on the
//! device), as `debugtrace-mcp` reaches them. A record in `<state>/paired` names the app; its key
//! stays with RAVESDK's helper, `rave-debug proxy <host id>`, which carries plain HTTP from a loopback
//! port to the app over the paired channel.

use crate::debug::Session;
use serde_json::{Value, json};
use std::{collections::HashMap, path::{Path, PathBuf}, process::Stdio, sync::{Arc, Mutex}, time::Duration};
use tokio::io::{AsyncBufReadExt, BufReader};

/// The helper's first run builds it.
const START_TIMEOUT: Duration = Duration::from_secs(900);

struct Proxy {
    /// It stops when its input closes, and is stopped when this is dropped.
    child: tokio::process::Child,
    /// Held open, so nothing it prints later fails.
    _out: BufReader<tokio::process::ChildStdout>,
    url: String,
    token: String,
}

pub struct Pairs {
    dir: PathBuf,
    helper: Mutex<Option<PathBuf>>,
    running: Mutex<HashMap<String, Arc<tokio::sync::Mutex<Option<Proxy>>>>>,
}

impl Pairs {
    pub fn new(dir: PathBuf) -> Pairs {
        Pairs { dir, helper: Mutex::default(), running: Mutex::default() }
    }

    /// The program that holds the pairings' keys: `DEBUGTRACE_PAIR_HELPER` or the RAVESDK checkout's by default.
    pub fn set_helper(&self, helper: PathBuf) {
        *self.helper.lock().unwrap() = Some(helper);
    }

    fn helper(&self) -> PathBuf {
        self.helper.lock().unwrap().clone()
            .or_else(|| std::env::var_os("DEBUGTRACE_PAIR_HELPER").filter(|p| !p.is_empty()).map(PathBuf::from))
            .unwrap_or_else(|| crate::home().join("Projects/RAVESDK/Tools/rave-debug"))
    }

    /// From the records alone: listing reaches no app and starts no helper.
    pub fn sessions(&self) -> Vec<Session> {
        let mut files: Vec<PathBuf> = std::fs::read_dir(&self.dir).into_iter().flatten().flatten().map(|e| e.path()).filter(|p| p.extension().is_some_and(|e| e == "json")).collect();
        files.sort();
        files.iter().filter_map(|f| session(f)).collect()
    }

    /// The session with the address and token of its proxy, which is started on first use and kept.
    pub async fn endpoint(&self, session: &Session) -> Result<Session, (String, String)> {
        let name = session.get("appName").and_then(Value::as_str).unwrap_or("The app").to_string();
        let host = session.get("paired").and_then(Value::as_str).unwrap_or("").to_string();
        let helper = self.helper();
        if !helper.is_file() {
            return Err((format!("{name} is paired with this Mac, but the pairing helper is missing"),
                format!("it is RAVESDK's Tools/rave-debug, expected at {}; set DEBUGTRACE_PAIR_HELPER to it", helper.display())));
        }
        let slot = self.running.lock().unwrap().entry(host.clone()).or_default().clone();
        // On its own, so a caller that gives up doesn't stop the helper's first build.
        let started = tokio::spawn(async move {
            let mut slot = slot.lock().await;
            if let Some(p) = slot.as_mut() && matches!(p.child.try_wait(), Ok(None)) {
                return Ok((p.url.clone(), p.token.clone()));
            }
            *slot = None;
            let proxy = start(&helper, &host, &name).await?;
            let at = (proxy.url.clone(), proxy.token.clone());
            *slot = Some(proxy);
            Ok(at)
        }).await;
        let (url, token) = started.unwrap_or_else(|e| Err((format!("the pairing helper failed: {e}"), "try again".into())))?;
        let mut session = session.clone();
        // On this Mac's loopback, so the proxy's own token goes as a plain bearer.
        session.insert("url".into(), json!(url));
        session.insert("token".into(), json!(token));
        session.remove("proof");
        Ok(session)
    }
}

fn session(file: &Path) -> Option<Session> {
    let record: Value = serde_json::from_slice(&std::fs::read(file).ok()?).ok()?;
    // An argument of the helper's, never an option.
    let host = record["hostID"].as_str().filter(|h| !h.is_empty() && !h.starts_with('-'))?;
    // The app names itself "<app> on <device>".
    let name = record["name"].as_str().filter(|n| !n.is_empty()).unwrap_or("A paired app");
    let (app, device) = name.split_once(" on ").map_or((name, None), |(a, d)| (a, Some(d)));
    let Value::Object(session) = json!({ "appName": app, "bundleId": null, "device": device, "source": "paired", "paired": host, "attachable": true }) else { return None };
    Some(session)
}

async fn start(helper: &Path, host: &str, name: &str) -> Result<Proxy, (String, String)> {
    let see = format!("run `{} proxy {host}` to see why", helper.display());
    let mut child = tokio::process::Command::new(helper).args(["proxy", host])
        .stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null()).kill_on_drop(true).spawn()
        .map_err(|e| (format!("could not start the pairing helper: {e}"), see.clone()))?;
    let mut line = String::new();
    let mut out = BufReader::new(child.stdout.take().expect("piped"));
    let _ = tokio::time::timeout(START_TIMEOUT, out.read_line(&mut line)).await;
    let told: Value = serde_json::from_str(&line).unwrap_or(Value::Null);
    match (told["port"].as_u64().and_then(|p| u16::try_from(p).ok()), told["token"].as_str()) {
        (Some(port), Some(token)) => Ok(Proxy { url: format!("http://127.0.0.1:{port}"), token: token.into(), child, _out: out }),
        _ => Err((format!("the pairing helper did not start for {name}"), format!("{see}; `{} list` shows the pairings", helper.display()))),
    }
}
