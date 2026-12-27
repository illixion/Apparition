//! The Apparition Store this app is the window of.
//!
//! The Store (`apparition-service`) runs in a process of its own (store_process.rs): one the system
//! starts at login and keeps (login_item.rs), or, where that isn't possible or wanted, one this app
//! starts and stops on quit. `apparition_service::supervise` finds, starts, follows and replaces it.
//! It listens on the loopback port of config.json's `port` (8484 by default: what apps upload
//! debug traces to, and what `tailscale serve` points at), with a token only this app and the
//! programs of this user (`developer.json`) hold. Its web pages stay off until the person turns
//! them on with a password (`host_web_ui`), which also lets other devices' Apparition connect.
//!
//! The Store's config and data live in `~/Library/Application Support/Apparition/Store` (the
//! per-OS equivalent elsewhere): `config.json`, `data/` (traces, logs, state, kept clones).

use std::sync::Arc;

use apparition_service::hosted::AnswerToken;
use apparition_service::supervise::{Config, Supervisor};
use serde_json::{Value, json};

use crate::service::BuildService;

pub struct ServiceHost(pub Arc<Supervisor>);

impl Default for ServiceHost {
    fn default() -> Self {
        ServiceHost(Arc::new(Supervisor::new(Config {
            dir: apparition_service::hosted::store_dir(),
            program: std::env::current_exe().unwrap_or_default(),
            child_args: vec![crate::store_process::CHILD.into()],
            login: crate::login_item::here(),
        })))
    }
}

impl ServiceHost {
    /// What proves to the Store that an answer to an approval comes from this app
    /// (`apparition_service::approvals`), for the `X-Apparition-Answer` header. Asked for when it
    /// is needed, never kept or shown: a Store that restarted has another. None when the Store
    /// takes no answers from this app (one run in a terminal).
    #[allow(dead_code)] // The approvals page uses it.
    pub async fn answer_token(&self) -> Option<AnswerToken> {
        self.0.answer_token().await
    }
}

/// Whether it is running, how and where; nothing secret.
async fn status(host: &ServiceHost) -> Value {
    let mut status = host.0.status().await;
    status["available"] = json!(cfg!(target_os = "macos"));
    status["bundled"] = json!(true);
    status["folder"] = json!(apparition_service::hosted::store_dir().display().to_string());
    // What kept it from running, or from where apps and links expect it; the rest is for Settings.
    let wanted = apparition_service::hosted::ensure_config(&apparition_service::hosted::store_dir()).map(|(_, port)| json!(port)).unwrap_or_default();
    status["error"] = if status["running"] != true {
        status["note"].clone()
    } else if !wanted.is_null() && wanted != status["port"] {
        json!(format!("Port {wanted} is taken, so the Store listens on {}: apps' trace uploads and links made for {wanted} don't reach it. Quit what holds {wanted}, then stop the Store and start it again.", status["port"]))
    } else {
        Value::Null
    };
    status
}

#[tauri::command]
pub async fn host_status(host: tauri::State<'_, ServiceHost>) -> Result<Value, String> {
    Ok(status(&host).await)
}

/// Starts the Store if needed and makes it the one the Developer tab talks to.
#[tauri::command]
pub async fn host_connect(host: tauri::State<'_, ServiceHost>, service: tauri::State<'_, BuildService>) -> Result<Value, String> {
    if !cfg!(target_os = "macos") {
        return Err("Builds need a Mac with Xcode. Connect to one instead.".into());
    }
    let route = host.0.ensure().await?;
    service.adopt_local(route.address.port(), route.token).await
}

#[tauri::command]
pub async fn host_stop(host: tauri::State<'_, ServiceHost>, service: tauri::State<'_, BuildService>) -> Result<(), String> {
    service.forget_local();
    host.0.stop().await;
    Ok(())
}

/// Whether the Store keeps running without this app. A running one changes over once it has
/// nothing in progress (`waiting` in the status says so meanwhile).
#[tauri::command]
pub async fn host_set_at_login(host: tauri::State<'_, ServiceHost>, on: bool) -> Result<Value, String> {
    host.0.set_at_login(on).await?;
    Ok(status(&host).await)
}

/// Ends the older Store that waits for its work, and that work with it.
#[tauri::command]
pub async fn host_replace_now(host: tauri::State<'_, ServiceHost>) -> Result<Value, String> {
    host.0.replace_now().await?;
    Ok(status(&host).await)
}

/// Opens Login Items in System Settings.
#[tauri::command]
pub fn host_open_login_items() {
    crate::login_item::open_settings();
}

/// Turns the Store's web pages on or off; a password, when given, replaces the old one.
#[tauri::command]
pub async fn host_web_ui(service: tauri::State<'_, BuildService>, enabled: bool, password: Option<String>) -> Result<Value, String> {
    service.host_call("host/web-ui", Some(json!({ "enabled": enabled, "password": password.filter(|p| !p.is_empty()) }))).await
}

/// Opens the Store's Debug console (live log, tuning panels, profile, memory) in its own
/// window, signed in by a one-time link only this app can get. The window loads the Store's
/// page over 127.0.0.1 and has no access to the app (no capability names it). `app` is a debug
/// key id to open straight to that app.
#[tauri::command]
pub async fn host_open_console(app: tauri::AppHandle, service: tauri::State<'_, BuildService>, key: Option<String>, tab: Option<String>, title: Option<String>) -> Result<(), String> {
    use tauri::Manager;
    let link = service.host_call("host/web-link", Some(json!({}))).await?;
    let path = link["path"].as_str().filter(|p| p.starts_with("/host-login?code=")).ok_or("The Store didn't give a console link.")?;
    let target = match key.as_deref().filter(|k| !k.is_empty() && k.len() <= 64 && k.bytes().all(|c| c.is_ascii_alphanumeric() || b"._-".contains(&c))) {
        Some(k) => match tab.as_deref().filter(|t| ["log", "panels", "profile", "memory", "endpoints", "info"].contains(t)) {
            Some(t) => format!("/#debug/{k}/{t}"),
            None => format!("/#debug/{k}"),
        },
        None => "/#debug".to_string(),
    };
    let base = service.local_base().ok_or("Start the Store on this Mac first.")?;
    let next: String = target.bytes().map(|b| if b == b'#' { "%23".to_string() } else if b == b'/' { "/".to_string() } else { (b as char).to_string() }).collect();
    let url = base.join(&format!("{}&next={next}", path.trim_start_matches('/'))).map_err(|_| "Bad console link.")?;
    // The window carries the app's name, so several Debug windows in Mission Control read as apps.
    let window_title = title.as_deref().map(str::trim).filter(|t| !t.is_empty() && t.len() <= 80).map_or_else(|| "Apparition Debug".to_string(), |t| format!("{t}: Debug"));
    if let Some(window) = app.get_webview_window("console") {
        let _ = window.set_title(&window_title);
        window.navigate(url).map_err(|e| e.to_string())?;
        let _ = window.unminimize();
        let _ = window.set_focus();
        return Ok(());
    }
    tauri::WebviewWindowBuilder::new(&app, "console", tauri::WebviewUrl::External(url))
        .title(&window_title)
        .inner_size(1100.0, 780.0)
        .min_inner_size(640.0, 480.0)
        .build()
        .map_err(|e| format!("Couldn't open the console: {e}"))?;
    Ok(())
}

#[tauri::command]
pub async fn host_settings(service: tauri::State<'_, BuildService>) -> Result<Value, String> {
    service.host_call("host", None).await
}

/// The app is quitting: a Store it started goes with it, one the system runs stays.
pub fn shutdown(host: &ServiceHost) {
    host.0.quit();
}
