//! Everything a person can change in `config.json`, checked key by key, so nothing needs the file
//! open in an editor: the Store's own settings and each project's.
//!
//! A change is `{key: value}`; null puts a key back to its default. Keys this file doesn't list
//! are refused, and those already in the config are kept as they are. The web pages' password and
//! the AltStore token are never read out; they have routes of their own.

use crate::projects::{RegistrationError as Refused, is_bundle_id, is_identifier, local_branch, mac_apps, move_checkout, targets, text};
use serde_json::{Map, Value, json};
use std::path::Path;

/// The Store's keys, in the order a settings page shows them.
pub const STORE: &[&str] = &["bundlePrefix", "autoUpdate", "deployDefaults", "ledgerOnlyDevices", "maxConcurrentBuilds", "cloneMaxAgeDays", "altSource", "port",
    "buildManifestDir", "apparitionCli", "debugtraceTool", "debugtraceInjectTool"];
/// Those read only when the Store starts.
pub const AT_START: &[&str] = &["port", "maxConcurrentBuilds"];
/// A project's.
pub const PROJECT: &[&str] = &["path", "branches", "platforms", "deviceBranches", "macApps", "deployDefaults", "altSource", "buildSettings", "cloneExclude"];
const DEPLOY: &[&str] = &["launch", "mcp", "jit", "buildDebug", "inject"];

type Checked = Result<Value, Refused>;

fn no(message: impl Into<String>) -> Refused {
    Refused::new(400, message)
}

/// What may be shown of `config`: its settings, its projects whole, and the ones set aside.
pub fn read(config: &Value) -> Value {
    let projects = |key: &str| -> Vec<Value> {
        config.get(key).and_then(Value::as_array).into_iter().flatten().map(project).collect()
    };
    json!({ "store": pick(config, STORE), "restartNeeded": AT_START, "projects": projects("repos"), "untracked": projects("untracked") })
}

/// One project as `read` lists it.
pub fn project(repo: &Value) -> Value {
    json!({ "name": repo["name"], "settings": pick(repo, PROJECT) })
}

fn pick(from: &Value, keys: &[&str]) -> Value {
    keys.iter().filter_map(|k| from.get(k).map(|v| (k.to_string(), without_token(v)))).collect::<Map<_, _>>().into()
}

fn without_token(value: &Value) -> Value {
    let mut value = value.clone();
    if let Some(object) = value.as_object_mut() {
        object.shift_remove("token");
    }
    value
}

/// Applies `changes` to the Store's own settings in `config`.
pub fn change_store(config: &mut Map<String, Value>, changes: &Value) -> Result<(), Refused> {
    apply(config, changes, STORE, &store_value)
}

/// Applies `changes` to the project called `name`.
pub fn change_project(config: &mut Map<String, Value>, name: &str, changes: &Value) -> Result<Value, Refused> {
    let repos = config.get_mut("repos").and_then(Value::as_array_mut).ok_or_else(|| Refused::new(404, format!("{name} is not a project of this Store.")))?;
    let at = repos.iter().position(|r| r["name"].as_str().is_some_and(|n| n.eq_ignore_ascii_case(name)))
        .ok_or_else(|| Refused::new(404, format!("{name} is not a project of this Store.")))?;
    let mut project = repos[at].as_object().cloned().unwrap_or_default();
    // The folder first: branches are looked for in it.
    if let Some(path) = changes.get("path") {
        let others: Vec<Value> = repos.iter().enumerate().filter(|(i, _)| *i != at).map(|(_, r)| r.clone()).collect();
        project.insert("path".into(), move_checkout(path, &others)?);
    }
    let folder = project.get("path").and_then(Value::as_str).unwrap_or_default().to_string();
    let mut rest = changes.clone();
    if let Some(o) = rest.as_object_mut() { o.shift_remove("path"); }
    apply(&mut project, &rest, PROJECT, &|key, value, was| project_value(key, value, was, Path::new(&folder)))?;
    let none = |key: &str| project.get(key).and_then(Value::as_array).is_none_or(Vec::is_empty);
    if none("platforms") && none("macApps") {
        return Err(no("Keep at least one device target or Mac app, or stop tracking the project."));
    }
    project.entry("platforms").or_insert_with(|| json!([]));
    project.entry("branches").or_insert_with(|| json!([]));
    repos[at] = Value::Object(project);
    Ok(self::project(&repos[at]))
}

fn apply(into: &mut Map<String, Value>, changes: &Value, keys: &[&str], check: &dyn Fn(&str, &Value, Option<&Value>) -> Checked) -> Result<(), Refused> {
    let changes = changes.as_object().ok_or_else(|| no("Send the settings to change."))?;
    for (key, value) in changes {
        if !keys.contains(&key.as_str()) {
            return Err(no(format!("{key} is not a setting. There are: {}.", keys.join(", "))));
        }
        if value.is_null() {
            into.shift_remove(key);
        } else {
            let checked = check(key, value, into.get(key))?;
            into.insert(key.clone(), checked);
        }
    }
    Ok(())
}

fn store_value(key: &str, value: &Value, was: Option<&Value>) -> Checked {
    match key {
        "port" => number(key, value, 1024, 65535),
        "maxConcurrentBuilds" => number(key, value, 1, 16),
        "cloneMaxAgeDays" => number(key, value, 1, 365),
        "bundlePrefix" => list(key, value, 64, |s| is_bundle_id(s.trim_end_matches('.'))),
        "ledgerOnlyDevices" => list(key, value, 64, |_| true),
        "deployDefaults" => deploy_defaults(value),
        "autoUpdate" => {
            let mut out = object(key, value, &["enabled", "settleMinutes"])?;
            if let Some(v) = out.get("enabled") { boolean("autoUpdate.enabled", v)?; }
            if let Some(v) = out.get("settleMinutes") { let n = number("autoUpdate.settleMinutes", v, 0, 1440)?; out.insert("settleMinutes".into(), n); }
            Ok(over(was, out))
        }
        "altSource" => {
            let out = object(key, value, &["enabled", "name", "identifier", "subtitle", "iconURL", "website", "developerName", "branch", "holdSeconds", "linkTtlDays"])?;
            for (k, v) in &out {
                match k.as_str() {
                    "enabled" => { boolean(k, v)?; }
                    "holdSeconds" => { number(k, v, 1, 3600)?; }
                    "linkTtlDays" => { number(k, v, 1, 365)?; }
                    "iconURL" | "website" => url(k, v)?,
                    _ => { words(k, v)?; }
                }
            }
            Ok(over(was, out))
        }
        // Programs and folders on this computer.
        _ => {
            let path = text(Some(value), 4096).filter(|p| p.starts_with('/') || p.starts_with("~/")).ok_or_else(|| no(format!("{key} needs a full path.")))?;
            let full = path.strip_prefix("~/").map_or_else(|| path.into(), |rest| crate::home().join(rest));
            let found = if key == "buildManifestDir" { full.is_dir() } else { full.is_file() };
            if !found { return Err(no(format!("{key}: there is nothing at {}.", full.display()))); }
            Ok(json!(full))
        }
    }
}

fn project_value(key: &str, value: &Value, was: Option<&Value>, folder: &Path) -> Checked {
    match key {
        "branches" => {
            let names = list(key, value, 64, |_| true)?;
            for branch in names.as_array().into_iter().flatten().filter_map(Value::as_str) {
                if !local_branch(folder, branch) { return Err(no(format!("{branch} is not a local branch of this checkout."))); }
            }
            Ok(names)
        }
        "platforms" => if value.as_array().is_some_and(Vec::is_empty) { Ok(json!([])) } else { targets(Some(value)).map(Value::Array) },
        "macApps" => mac_apps(value).map(Value::Array),
        "deviceBranches" => {
            let map = value.as_object().ok_or_else(|| no("deviceBranches is a branch for each device."))?;
            for (device, branch) in map {
                if text(Some(&json!(device)), 128).is_none() || !branch.as_str().is_some_and(|b| local_branch(folder, b)) {
                    return Err(no(format!("{device} needs one of this checkout's local branches.")));
                }
            }
            Ok(value.clone())
        }
        "deployDefaults" => deploy_defaults(value),
        "cloneExclude" => list(key, value, 64, |p| {
            !p.starts_with('/') && Path::new(p).components().all(|c| matches!(c, std::path::Component::Normal(_)))
        }).map_err(|_| no("cloneExclude lists folders inside the checkout, such as build or clients/android.")),
        "buildSettings" => build_settings(value, 0),
        _ => {
            if value.is_boolean() { return Ok(value.clone()); }
            let out = object(key, value, &["branch", "platforms", "description", "subtitle", "iconURL", "developerName", "category"])?;
            for (k, v) in &out {
                match k.as_str() {
                    "branch" => if !v.as_str().is_some_and(|b| local_branch(folder, b)) { return Err(no("altSource.branch is not a local branch of this checkout.")) },
                    "platforms" => { list(k, v, 32, is_identifier)?; }
                    "iconURL" => url(k, v)?,
                    _ => { words(k, v)?; }
                }
            }
            Ok(over(was, out))
        }
    }
}

/// `["KEY=VALUE"]`, or that by branch, by platform, or by both, as `queue::build_settings` reads it.
fn build_settings(value: &Value, depth: usize) -> Checked {
    let wrong = || no("Build settings are lines of KEY=VALUE, for every branch and platform or for one.");
    match value {
        Value::Array(lines) => {
            let fine = |l: &Value| text(Some(l), 4096).and_then(|l| l.split_once('=')).is_some_and(|(k, _)| {
                !k.is_empty() && !k.starts_with('-') && k.chars().all(|c| c.is_ascii_alphanumeric() || "_[]=*.,".contains(c)) && !k.starts_with(|c: char| c.is_ascii_digit())
            });
            if lines.len() <= 100 && lines.iter().all(fine) { Ok(value.clone()) } else { Err(wrong()) }
        }
        Value::Object(map) if depth < 2 && map.keys().all(|k| text(Some(&json!(k)), 255).is_some()) => {
            for v in map.values() { build_settings(v, depth + 1)?; }
            Ok(value.clone())
        }
        _ => Err(wrong()),
    }
}

fn deploy_defaults(value: &Value) -> Checked {
    let out = object("deployDefaults", value, DEPLOY)?;
    for (k, v) in &out { boolean(k, v)?; }
    Ok(Value::Object(out.into_iter().filter(|(_, v)| !v.is_null()).collect()))
}

/// `new` over the object already there, whose other keys (a token, ones from a newer version) stay.
/// A null inside takes that key out.
fn over(was: Option<&Value>, new: Map<String, Value>) -> Value {
    let mut out = was.and_then(Value::as_object).cloned().unwrap_or_default();
    for (k, v) in new {
        if v.is_null() { out.shift_remove(&k); } else { out.insert(k, v); }
    }
    Value::Object(out)
}

fn object(key: &str, value: &Value, keys: &[&str]) -> Result<Map<String, Value>, Refused> {
    let map = value.as_object().ok_or_else(|| no(format!("{key} is a group of settings: {}.", keys.join(", "))))?;
    match map.keys().find(|k| !keys.contains(&k.as_str())) {
        Some(unknown) => Err(no(format!("{key} has no {unknown}. There are: {}.", keys.join(", ")))),
        None => Ok(map.clone()),
    }
}

fn number(key: &str, value: &Value, least: u64, most: u64) -> Checked {
    if value.is_null() { return Ok(Value::Null); }
    value.as_u64().filter(|n| (least..=most).contains(n)).map(|n| json!(n)).ok_or_else(|| no(format!("{key} is a whole number from {least} to {most}.")))
}

fn boolean(key: &str, value: &Value) -> Result<(), Refused> {
    if value.is_boolean() || value.is_null() { Ok(()) } else { Err(no(format!("{key} is on or off."))) }
}

fn words(key: &str, value: &Value) -> Result<(), Refused> {
    if value.is_null() || text(Some(value), 2000).is_some() { Ok(()) } else { Err(no(format!("{key} is a line of text."))) }
}

fn url(key: &str, value: &Value) -> Result<(), Refused> {
    let fine = value.is_null() || text(Some(value), 2000).is_some_and(|u| u.starts_with("https://") || u.starts_with("http://"));
    if fine { Ok(()) } else { Err(no(format!("{key} is a web address."))) }
}

/// Distinct lines of text that `fits` accepts. One string counts as a list of one.
fn list(key: &str, value: &Value, most: usize, fits: impl Fn(&str) -> bool) -> Checked {
    let one = [value.clone()];
    let items = if value.is_string() { &one[..] } else { value.as_array().map(Vec::as_slice).ok_or_else(|| no(format!("{key} is a list.")))? };
    let mut out: Vec<Value> = Vec::new();
    for item in items {
        let Some(line) = text(Some(item), 1024).filter(|s| fits(s)) else { return Err(no(format!("{key} can't have {item}."))) };
        if !out.contains(&json!(line)) { out.push(json!(line)); }
    }
    if out.len() > most { return Err(no(format!("{key} holds at most {most}."))); }
    Ok(Value::Array(out))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store(changes: Value) -> Result<Value, String> {
        let mut config = json!({ "port": 8484, "passwordHash": "secret-hash", "altSource": { "enabled": false, "token": "secret-token" }, "newer": 1, "repos": [] }).as_object().cloned().unwrap();
        change_store(&mut config, &changes).map_err(|e| e.message)?;
        Ok(Value::Object(config))
    }

    #[test]
    fn store_settings_are_checked_and_leave_the_rest_alone() {
        let changed = store(json!({ "port": 9000, "bundlePrefix": "com.example.", "altSource": { "enabled": true, "name": "Mine" }, "autoUpdate": { "enabled": true }, "ledgerOnlyDevices": ["TV", "TV"] })).unwrap();
        assert_eq!(changed["altSource"], json!({ "enabled": true, "token": "secret-token", "name": "Mine" }));
        assert_eq!((&changed["newer"], &changed["passwordHash"], &changed["ledgerOnlyDevices"]), (&json!(1), &json!("secret-hash"), &json!(["TV"])));
        assert!(store(json!({ "port": null })).unwrap().get("port").is_none());
        for bad in [json!({ "port": 80 }), json!({ "passwordHash": "x" }), json!({ "webUi": true }), json!({ "repos": [] }), json!({ "maxConcurrentBuilds": 0 }), json!({ "bundlePrefix": ["a b"] }),
            json!({ "altSource": { "token": "x" } }), json!({ "altSource": { "website": "file:///x" } }), json!({ "apparitionCli": "relative" }), json!({ "apparitionCli": "/no/such/program" }),
            json!({ "deployDefaults": { "launch": "yes" } }), json!({ "autoUpdate": { "settleMinutes": 5000 } }), json!([])] {
            assert!(store(bad.clone()).is_err(), "{bad}");
        }
    }

    #[test]
    fn nothing_secret_is_read_out() {
        let shown = read(&store(json!({})).unwrap()).to_string();
        assert!(!shown.contains("secret") && shown.contains("altSource"), "{shown}");
    }

    #[test]
    fn a_project_s_settings_are_checked_against_its_checkout() {
        let t = tempfile::tempdir().unwrap();
        let folder = std::fs::canonicalize(t.path()).unwrap();
        let git = |args: &[&str]| assert!(std::process::Command::new("git").arg("-C").arg(&folder).args(args).status().unwrap().success());
        git(&["init", "-q", "-b", "main"]);
        git(&["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-q", "--allow-empty", "-m", "one"]);
        git(&["branch", "dev"]);
        let row = json!({ "platform": "iOS", "device": "Phone", "bundleId": "com.x.app" });
        let base = json!({ "repos": [{ "name": "App", "path": folder, "branches": ["main"], "platforms": [row], "_comment": "kept" }] });
        let change = |changes: Value| {
            let mut config = base.as_object().cloned().unwrap();
            change_project(&mut config, "app", &changes).map(|_| config["repos"][0].clone()).map_err(|e| e.message)
        };
        let settings = json!({ "main": { "iOS": ["SWIFT_ACTIVE_COMPILATION_CONDITIONS=$(inherited) A"], "*": [] }, "*": ["OTHER_LDFLAGS[sdk=iphoneos*]=-lz"] });
        let all = json!({ "branches": ["main", "dev"], "deviceBranches": { "Phone": "dev" }, "macApps": [{ "name": "App for Mac", "bundleId": "com.x.mac" }], "deployDefaults": { "launch": true },
            "altSource": { "branch": "dev", "platforms": ["iOS"] }, "buildSettings": settings, "cloneExclude": ["target", "clients/android"] });
        let done = change(all.clone()).unwrap();
        for (key, value) in all.as_object().unwrap() { assert_eq!(&done[key], value, "{key}"); }
        assert_eq!(done["_comment"], "kept");
        assert_eq!(change(json!({ "platforms": [], "macApps": [{ "name": "M", "bundleId": "com.x.mac" }] })).unwrap()["platforms"], json!([]));
        for bad in [json!({ "branches": ["gone"] }), json!({ "deviceBranches": { "Phone": "gone" } }), json!({ "platforms": [] }), json!({ "platforms": null }), json!({ "cloneExclude": ["../x"] }), json!({ "cloneExclude": ["/x"] }),
            json!({ "buildSettings": ["--config x"] }), json!({ "buildSettings": ["NOVALUE"] }), json!({ "buildSettings": { "a": { "b": { "c": [] } } } }), json!({ "name": "Other" }), json!({ "path": "/no/such" }), json!({ "macApps": [{ "name": "x" }] })] {
            assert!(change(bad.clone()).is_err(), "{bad}");
        }
    }
}
