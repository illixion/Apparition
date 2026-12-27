//! The MCP tools that manage apps, builds and devices: `status`, `build`, `job`, `builds`, `install`,
//! `update`, `reports` and `remove`. They answer from the same queue, planner and ledgers as the web
//! pages. Every reply that leaves work to do has `next`: the calls that make sense now, with their
//! arguments. Work that takes long is a job of the queue; the tool waits for it up to a limit and
//! then returns its id.

use super::*;
use crate::mcp::{Answer, Caller, Manage, ToolError, edit_distance, err, err_hint, iso, text_result};
use approvals::Ask;
use serde_json::Map;
use std::time::Duration;

type Args = Map<String, Value>;

const DEFAULT_WAIT: u64 = 45;
/// Below the shortest time a client gives a request (130 s after `store login`).
const MAX_WAIT: u64 = 110;
/// Past this a report's text is cut, and the reply says where the whole is.
const MAX_REPORT_TEXT: usize = 20_000;
const SOON_DAYS: i64 = 7;

impl Manage for Arc<App> {
    fn tool<'a>(&'a self, name: &'a str, args: &'a Args, caller: &'a Caller) -> Option<Answer<'a>> {
        Some(match name {
            "status" => Box::pin(self.tool_status(args, caller)),
            "build" => Box::pin(self.tool_build(args, caller)),
            "job" => Box::pin(self.tool_job(args)),
            "builds" => Box::pin(self.tool_builds(args, caller)),
            "install" => Box::pin(self.tool_install(args, caller)),
            "update" => Box::pin(self.tool_update(args, caller)),
            "reports" => Box::pin(self.tool_reports(args)),
            "remove" => Box::pin(self.tool_remove(args, caller)),
            _ => return None,
        })
    }
}

// ---- arguments ----

fn text_arg<'a>(args: &'a Args, key: &str) -> Result<Option<&'a str>, ToolError> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.trim()).filter(|s| !s.is_empty())),
        Some(_) => Err(err(format!("`{key}` must be a string"))),
    }
}

fn flag_arg(args: &Args, key: &str) -> Result<bool, ToolError> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(false),
        Some(Value::Bool(b)) => Ok(*b),
        Some(Value::String(s)) if s == "true" || s == "false" => Ok(s == "true"),
        Some(_) => Err(err(format!("`{key}` must be true or false"))),
    }
}

fn number_arg(args: &Args, key: &str) -> Result<Option<u64>, ToolError> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => v.as_u64().or_else(|| v.as_str().and_then(|s| s.trim().trim_start_matches('#').parse().ok())).map(Some)
            .ok_or_else(|| err(format!("`{key}` must be a whole number"))),
    }
}

fn wait_arg(args: &Args) -> Result<Duration, ToolError> {
    Ok(Duration::from_secs(number_arg(args, "wait")?.unwrap_or(DEFAULT_WAIT).min(MAX_WAIT)))
}

fn same(a: &str, b: &str) -> bool {
    a.to_lowercase() == b.to_lowercase()
}

/// A call as an agent makes it: `job {"id": 1000001}`.
fn call(tool: &str, args: Value) -> Value {
    json!(format!("{tool} {args}"))
}

// ---- projects ----

/// A project, and where in it the agent works.
struct Place {
    repo: Value,
    name: String,
    /// The folder a build of "the code as it is" runs in.
    folder: PathBuf,
    /// Set when that is a worktree, not the registered checkout.
    worktree: bool,
}

fn repos(config: &Config) -> Vec<Value> {
    config.raw.get("repos").and_then(Value::as_array).cloned().unwrap_or_default()
}

fn repo_path(repo: &Value) -> PathBuf {
    let path = PathBuf::from(repo["path"].as_str().unwrap_or_default());
    fs::canonicalize(&path).unwrap_or(path)
}

/// Device rows, without the watch ones (a watch app goes with its iPhone app).
fn rows(repo: &Value) -> Vec<Value> {
    repo["platforms"].as_array().into_iter().flatten().filter(|p| !p["platform"].as_str().unwrap_or("").eq_ignore_ascii_case("watchos")).cloned().collect()
}

fn git(dir: &Path, args: &[&str]) -> Option<String> {
    let out = std::process::Command::new("git").arg("-C").arg(dir).args(args)
        .stdin(std::process::Stdio::null()).stderr(std::process::Stdio::null()).output().ok()?;
    out.status.success().then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// The top of the git checkout or worktree around `folder`, and the repository it shares with others.
fn checkout_of(folder: &Path) -> Option<(PathBuf, PathBuf)> {
    let top = fs::canonicalize(git(folder, &["rev-parse", "--show-toplevel"])?).ok()?;
    let common = PathBuf::from(git(&top, &["rev-parse", "--git-common-dir"])?);
    let common = fs::canonicalize(if common.is_absolute() { common } else { top.join(common) }).ok()?;
    Some((top, common))
}

fn conf_of(folder: &Path) -> Option<PathBuf> {
    ["scripts/build-signing.conf", "build-signing.conf"].iter().map(|c| folder.join(c)).find(|c| c.is_file())
}

fn looks_like_path(text: &str) -> bool {
    text.contains('/') || text.starts_with('~') || text == "." || text == ".."
}

/// Whether `wanted` names this project: its name, its folder's, a bundle ID or a bundle ID's last part.
fn names_repo(repo: &Value, wanted: &str) -> bool {
    let folder = Path::new(repo["path"].as_str().unwrap_or("")).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    same(repo["name"].as_str().unwrap_or(""), wanted) || same(&folder, wanted)
        || ["platforms", "macApps"].iter().filter_map(|k| repo[*k].as_array()).flatten().filter_map(|p| p["bundleId"].as_str())
            .any(|b| same(b, wanted) || same(b.rsplit('.').next().unwrap_or(""), wanted))
}

enum Found {
    Place(Box<Place>),
    /// A git checkout the Store doesn't know: its top, and the main checkout when that is a worktree.
    Unregistered { top: PathBuf, main: PathBuf },
}

fn place_at(config: &Config, folder: &Path) -> Result<Found, ToolError> {
    let folder = fs::canonicalize(folder).map_err(|_| err_hint(format!("there is no folder {}", folder.display()), "pass a project's name from `status`, or a folder on the Store's computer"))?;
    let folder = if folder.is_file() { folder.parent().map(Path::to_path_buf).unwrap_or(folder) } else { folder };
    let repos = repos(config);
    let made = |repo: &Value, folder: PathBuf, worktree| Found::Place(Box::new(Place { name: repo["name"].as_str().unwrap_or("").into(), repo: repo.clone(), folder, worktree }));
    let Some((top, common)) = checkout_of(&folder) else {
        return repos.iter().find(|r| folder.starts_with(repo_path(r))).map(|r| made(r, repo_path(r), false))
            .ok_or_else(|| err_hint(format!("{} isn't in a project of this Store, or in a git checkout", folder.display()), known_projects(&repos)));
    };
    if let Some(repo) = repos.iter().find(|r| repo_path(r) == top) {
        return Ok(made(repo, top, false));
    }
    // Another worktree of a registered checkout shares its repository.
    if let Some(repo) = repos.iter().find(|r| checkout_of(&repo_path(r)).is_some_and(|(_, c)| c == common)) {
        return Ok(made(repo, top, true));
    }
    let main = git(&top, &["worktree", "list", "--porcelain"]).and_then(|l| l.lines().next()?.strip_prefix("worktree ").map(PathBuf::from))
        .and_then(|p| fs::canonicalize(p).ok()).filter(|p| p.is_dir()).unwrap_or_else(|| top.clone());
    Ok(Found::Unregistered { top, main })
}

fn known_projects(repos: &[Value]) -> String {
    let names: Vec<&str> = repos.iter().filter_map(|r| r["name"].as_str()).collect();
    if names.is_empty() { "this Store has no projects yet; `build` with a `project` folder and `register`: true adds one".into() } else { format!("projects: {}", names.join(", ")) }
}

fn find_project(config: &Config, wanted: Option<&str>, caller: &Caller) -> Result<Found, ToolError> {
    let repos = repos(config);
    let Some(wanted) = wanted else {
        return match &caller.folder {
            Some(folder) => place_at(config, folder),
            None => Err(err_hint("name the `project`", known_projects(&repos))),
        };
    };
    if looks_like_path(wanted) {
        let path = match wanted.strip_prefix('~') { Some(rest) => crate::home().join(rest.trim_start_matches('/')), None => PathBuf::from(wanted) };
        let path = match (path.is_absolute(), &caller.folder) {
            (true, _) => path,
            (false, Some(folder)) => folder.join(path),
            (false, None) => return Err(err_hint(format!("{wanted} is a relative path, and this Store doesn't know your working directory"), "pass an absolute path on the Store's computer, or a project's name")),
        };
        return place_at(config, &path);
    }
    if let Some((app, device)) = wanted.split_once('@') {
        return Err(err_hint(format!("'{wanted}' names an app and a device"), format!("pass them apart: {app} here, and \"device\": \"{device}\"")));
    }
    let named = |r: &&Value| same(r["name"].as_str().unwrap_or(""), wanted);
    let found: Vec<&Value> = match repos.iter().find(named) { Some(r) => vec![r], None => repos.iter().filter(|r| names_repo(r, wanted)).collect() };
    match found.as_slice() {
        [repo] => {
            // An agent in a worktree of the project it names means the code it is working on.
            if let Some(Found::Place(here)) = caller.folder.as_ref().and_then(|f| place_at(config, f).ok()) {
                if here.repo["name"] == repo["name"] { return Ok(Found::Place(here)) }
            }
            Ok(Found::Place(Box::new(Place { name: repo["name"].as_str().unwrap_or("").into(), folder: repo_path(repo), repo: (*repo).clone(), worktree: false })))
        }
        [] => {
            let close = repos.iter().filter_map(|r| r["name"].as_str()).min_by_key(|n| edit_distance(&n.to_lowercase(), &wanted.to_lowercase()))
                .filter(|n| edit_distance(&n.to_lowercase(), &wanted.to_lowercase()) <= 3 || n.to_lowercase().contains(&wanted.to_lowercase()));
            Err(err_hint(format!("no project is called '{wanted}'"), format!("{}{}", close.map(|c| format!("did you mean {c}? ")).unwrap_or_default(), known_projects(&repos))))
        }
        several => Err(err_hint(format!("'{wanted}' fits several projects ({})", several.iter().filter_map(|r| r["name"].as_str()).collect::<Vec<_>>().join(", ")), "pass the project's name")),
    }
}

// ---- what builds are ----

/// The lines of a failed build's log that say why: the compiler's and linker's errors, with paths
/// relative to the project; what the build itself said last when there are none.
fn build_errors(log: &str, root: &Path) -> (Vec<String>, Vec<String>) {
    const MOST: usize = 25;
    let prefix = format!("{}/", root.display());
    let short = |l: &str| -> String { l.trim().replace(&prefix, "").chars().take(600).collect() };
    let noise = |l: &str| ["DTDKRemoteDeviceConnection", "notification_proxy", "MobileDeviceErrorDomain", "dtdevicekit.stacktrace", "DVTFoundation", "IDEFoundation"].iter().any(|n| l.contains(n));
    let mut errors: Vec<String> = Vec::new();
    let mut undefined = false;
    for line in log.lines().filter(|l| !noise(l)) {
        let lower = line.to_lowercase();
        // "Undefined symbols for architecture arm64:", then each symbol on a line of its own.
        let symbol = undefined && line.starts_with(' ') && line.contains("referenced from");
        if lower.contains("undefined symbol") { undefined = true } else if !line.starts_with(' ') { undefined = false }
        let real = (lower.contains("error:") && !lower.contains("0 error")) || lower.contains("undefined symbol") || lower.starts_with("ld: ") && !lower.contains("warning") || symbol;
        if !real { continue }
        let text = short(line);
        if !errors.contains(&text) { errors.push(text) }
    }
    if errors.is_empty() {
        let lines: Vec<&str> = log.lines().filter(|l| !l.trim().is_empty() && !noise(l)).collect();
        return (Vec::new(), lines[lines.len().saturating_sub(12)..].iter().map(|l| short(l)).collect());
    }
    let more = errors.len().saturating_sub(MOST);
    errors.truncate(MOST);
    if more > 0 { errors.push(format!("... and {more} more")) }
    (errors, Vec::new())
}

/// What `apparition build` said when it had nothing to compile.
fn reused(log: &str) -> bool {
    log.lines().any(|l| l.starts_with("==> Reusing kept build ") || l.contains("reused: already kept") || l.contains("reused a kept build") || l.contains("reused: already installed on"))
}

/// The profile inside a kept IPA: when it expires, or None when it has none.
fn embedded_expiry(ipa: &Path) -> Option<String> {
    use std::io::Read;
    let mut zip = zip::ZipArchive::new(fs::File::open(ipa).ok()?).ok()?;
    let name = zip.file_names().filter_map(|n| n.ok().map(|n| n.into_owned())).find(|n| {
        let mut parts = n.split('/');
        parts.next() == Some("Payload") && parts.next().is_some_and(|a| a.ends_with(".app")) && parts.next() == Some("embedded.mobileprovision") && parts.next().is_none()
    })?;
    let mut bytes = Vec::new();
    zip.by_name(&name).ok()?.take(4 << 20).read_to_end(&mut bytes).ok()?;
    crate::resign::summarize("", &crate::resign::profile_plist(&bytes)?).expires
}

fn days_left(expires: &str) -> Option<i64> {
    Some((crashlogs::parse_time(expires)? - system_ms() as i64).div_euclid(86_400_000))
}

/// The app's own source in a build's manifest.
fn own_source(manifest: &Value) -> Option<&Value> {
    let project = Path::new(manifest["project"].as_str()?);
    manifest.pointer("/source/before/sources")?.as_array()?.iter().filter(|s| s["path"].as_str().is_some_and(|p| project.starts_with(p)))
        .max_by_key(|s| s["path"].as_str().map_or(0, str::len))
}

fn short_commit(value: &Value) -> Value {
    value.as_str().map_or(Value::Null, |c| json!(c.chars().take(9).collect::<String>()))
}

/// Without the keys that say nothing (null, empty lists), so a reply stays small.
fn compact(value: Value) -> Value {
    match value {
        Value::Object(map) => Value::Object(map.into_iter().map(|(k, v)| (k, compact(v)))
            .filter(|(_, v)| !v.is_null() && v.as_array().is_none_or(|a| !a.is_empty()) && v.as_str() != Some("")).collect()),
        Value::Array(list) => Value::Array(list.into_iter().map(compact).collect()),
        other => other,
    }
}

fn done(value: Value) -> Result<Value, ToolError> {
    Ok(text_result(compact(value), false))
}

fn stopped<E>(_: E) -> ToolError {
    err("the Store stopped while working on this")
}

impl App {
    fn expiry_of(&self, build_id: &str) -> Option<String> {
        if let Some(known) = self.expiries.lock().unwrap().get(build_id) {
            return known.clone();
        }
        let kept = artifacts::read_build(build_id, &self.build_store()).ok()?;
        let expires = if kept.manifest["artifact"]["kind"] == "ipa" { embedded_expiry(&kept.file) } else { None };
        self.expiries.lock().unwrap().insert(build_id.into(), expires.clone());
        expires
    }

    /// When the signing of the app installed there expires. Only what the kept build proves: an
    /// app the device or a certificate here signed again has another profile.
    fn installed_expiry(&self, device: &str, bundle_id: &str, build_id: Option<&str>) -> Option<String> {
        let entry = self.state.installed(device, bundle_id).unwrap_or(Value::Null);
        let signed_again = entry["buildId"].as_str() == build_id && (entry["via"] == "apparition" || entry["signedWith"].is_string());
        if signed_again { None } else { self.expiry_of(build_id?) }
    }

    fn describe_job(&self, job: &queue::Job) -> Value {
        json!({
            "job": job.id, "status": job.status, "kind": job.kind, "app": job.repo, "platform": job.platform,
            "device": if job.devices.is_empty() { Value::Null } else { json!(job.devices.join(", ")) },
            "branch": job.built_branch.as_deref().unwrap_or(&job.branch), "worktree": job.checkout, "askedBy": job.asked_by,
            "seconds": job.started_at.map(|s| job.finished_at.unwrap_or_else(system_ms).saturating_sub(s) / 1000),
        })
    }

    /// A job as a tool answers with it: what came of it, why it failed, and what to call next.
    fn report_job(&self, job: &queue::Job, log_lines: usize) -> (Value, bool) {
        let mut out = self.describe_job(job);
        let log = String::from_utf8_lossy(&fs::read(self.queue.log_path(job.id)).unwrap_or_default()).into_owned();
        if log_lines > 0 {
            let lines: Vec<&str> = log.lines().collect();
            out["log"] = json!(lines[lines.len().saturating_sub(log_lines)..].join("\n"));
        }
        let first_device = job.devices.first().cloned().unwrap_or_default();
        let mut next: Vec<Value> = Vec::new();
        let failed = job.status == "failed";
        match job.status.as_str() {
            "queued" | "running" => {
                out["note"] = json!(if job.status == "queued" { "waiting for its turn: another build uses this folder, or all build slots are busy" } else { "still working" });
                next.push(call("job", json!({ "id": job.id })));
            }
            "cancelled" => out["note"] = json!("it was cancelled"),
            "failed" => {
                let folder = job.checkout.clone().or_else(|| repos(&self.config()).iter().find(|r| r["name"] == json!(job.repo)).and_then(|r| r["path"].as_str().map(String::from))).unwrap_or_default();
                let (errors, last) = if job.kind == "install" { (Vec::new(), Vec::new()) } else { build_errors(&log, Path::new(&folder)) };
                out["errors"] = json!(errors);
                if errors.is_empty() { out["error"] = json!(job.error); }
                out["lastOutput"] = json!(last);
                if let Some(kept) = &job.kept_build_id {
                    out["note"] = json!("the app was built, signed and kept; only getting it onto the device failed");
                    out["build"] = json!(kept);
                    next.push(call("install", json!({ "build": kept, "device": first_device })));
                }
                next.push(call("job", json!({ "id": job.id, "wait": 0, "log": 200 })));
            }
            _ => {
                out["build"] = json!(job.build_id);
                out["version"] = json!(job.version);
                out["number"] = json!(job.build_no);
                out["commit"] = json!(job.commit);
                if job.source.as_ref().is_some_and(|s| s["anyDirty"] == true) { out["uncommittedChanges"] = json!(true); }
                if job.kind != "install" {
                    out["reused"] = json!(reused(&log));
                    if reused(&log) { out["note"] = json!("a kept build of the same code was reused; nothing was compiled"); }
                }
                let on = |i: &queue::Install| match (&i.error, i.queued) {
                    (Some(e), _) => format!("not installed on {}: {e}", i.device),
                    (None, true) => format!("on {}; it finishes installing when the app is closed there", i.device),
                    (None, false) => format!("installed on {}", i.device),
                };
                let launched = !log.contains("the app didn't launch");
                let result: Vec<String> = if !job.installs.is_empty() { job.installs.iter().map(on).collect() }
                    else if job.kind == "deploy" && job.install_via == "device" { vec![format!("built; Apparition on {} installs it", job.device)] }
                    else if job.kind == "deploy" && !job.no_deploy {
                        vec![match (job.run || job.mcp || job.jit, launched) {
                            (true, true) => format!("installed and launched on {}", job.device),
                            (true, false) => format!("installed on {}, but it didn't launch: unlock the device, or read the log", job.device),
                            (false, _) => format!("installed on {}", job.device),
                        }]
                    } else { vec!["built and kept, not installed".into()] };
                out["result"] = json!(result);
                if job.no_deploy && job.kind == "deploy" && job.install_via == "none" {
                    next.push(call("install", json!({ "build": job.build_id, "device": job.device })));
                } else if job.mcp && launched {
                    next.push(call("help", json!({ "app": format!("{}@{}", job.bundle_id, job.device) })));
                }
                for i in job.installs.iter().filter(|i| !i.ok) {
                    next.push(call("install", json!({ "build": job.build_id, "device": i.device })));
                }
            }
        }
        out["next"] = Value::Array(next);
        (out, failed)
    }

    /// Waits for jobs together, up to `limit`, and answers with how each stands.
    async fn answer_jobs(self: &Arc<Self>, jobs: Vec<queue::Job>, limit: Duration, extra: Value) -> Result<Value, ToolError> {
        let ids: Vec<u64> = jobs.iter().map(|j| j.id).collect();
        let _ = tokio::time::timeout(limit, futures_util::future::join_all(ids.iter().map(|id| self.queue.wait(*id)))).await;
        let app = self.clone();
        let (mut reports, failed) = tokio::task::spawn_blocking(move || {
            let all: Vec<(Value, bool)> = ids.iter().filter_map(|id| app.queue.job(*id)).map(|j| app.report_job(&j, 0)).collect();
            let failed = !all.is_empty() && all.iter().all(|(_, f)| *f);
            (all.into_iter().map(|(v, _)| v).collect::<Vec<_>>(), failed)
        }).await.map_err(stopped)?;
        let mut out = if reports.len() == 1 { reports.remove(0) } else { json!({ "jobs": reports }) };
        for (k, v) in extra.as_object().into_iter().flatten() { out[k] = v.clone(); }
        Ok(text_result(compact(out), failed))
    }

    /// The configured device a name means, ignoring case.
    fn known_device(&self, wanted: &str, among: &[String]) -> Result<String, ToolError> {
        if let Some(d) = among.iter().find(|d| same(d, wanted)) { return Ok(d.clone()) }
        let near: Vec<&String> = among.iter().filter(|d| d.to_lowercase().contains(&wanted.to_lowercase())).collect();
        if let [one] = near.as_slice() { return Ok((*one).clone()) }
        Err(err_hint(format!("no device is called '{wanted}'"), format!("devices: {}", if among.is_empty() { "none".into() } else { among.join(", ") })))
    }

    // ---- status ----

    async fn tool_status(self: &Arc<Self>, args: &Args, caller: &Caller) -> Result<Value, ToolError> {
        let (only_app, only_device) = (text_arg(args, "app")?.map(String::from), text_arg(args, "device")?.map(String::from));
        if flag_arg(args, "refresh")? {
            let _ = tokio::time::timeout(Duration::from_secs(MAX_WAIT - 20), self.queue.refresh_devices(&self.queue_context(), false)).await;
        }
        let (app, caller) = (self.clone(), caller.clone());
        let status = tokio::task::spawn_blocking(move || app.status(only_app.as_deref(), only_device.as_deref(), &caller)).await.map_err(stopped)??;
        self.debug.refresh_in_background();
        done(status)
    }

    fn status(&self, only_app: Option<&str>, only_device: Option<&str>, caller: &Caller) -> Result<Value, ToolError> {
        let ctx = self.queue_context();
        let config = ctx.config.clone();
        let only_repo = match only_app {
            Some(wanted) => match find_project(&config, Some(wanted), &Caller::default())? {
                Found::Place(p) => Some(p.name),
                Found::Unregistered { top, .. } => return Err(err_hint(format!("{} isn't a project of this Store", top.display()), known_projects(&repos(&config)))),
            },
            None => None,
        };
        let names: Vec<String> = { let mut n: Vec<String> = queue::targets(&config).into_iter().map(|t| t.device).collect(); n.sort(); n.dedup(); n };
        let only_device = only_device.map(|d| self.known_device(d, &names)).transpose()?;
        let now = system_ms();
        let mut next: Vec<Value> = Vec::new();
        let mut apps = Vec::new();
        let (mut behind, mut expiring) = (Vec::new(), Vec::new());
        let mut missing: Vec<String> = Vec::new();
        for row in self.queue.plan(&ctx) {
            if only_repo.as_ref().is_some_and(|r| *r != row.repo) || only_device.as_ref().is_some_and(|d| *d != row.device) { continue }
            let Some(installed) = &row.installed else { missing.push(format!("{} on {}", row.repo, row.device)); continue };
            let build = installed.build_id.clone().or_else(|| {
                let kept = self.queue.kept(&ctx.build_store);
                crate::updates::manifest_for(installed, &row.bundle_id, &kept).and_then(|m| m["buildId"].as_str().map(String::from))
            });
            let expires = self.installed_expiry(&row.device, &row.bundle_id, build.as_deref());
            let left = expires.as_deref().and_then(days_left);
            if left.is_some_and(|d| d < SOON_DAYS) { expiring.push(format!("{} on {}", row.repo, row.device)); }
            if row.status == "behind" && !behind.contains(&row.repo) { behind.push(row.repo.clone()); }
            apps.push(json!({
                "app": row.repo, "device": row.device, "platform": row.platform, "bundleId": row.bundle_id, "number": installed.build_no, "branch": row.branch,
                "status": row.status, "why": row.reasons.iter().map(queue::why).collect::<Vec<_>>(), "note": row.note,
                "expires": match (&expires, left) {
                    (Some(e), Some(d)) if d < 0 => json!(format!("expired {}", e.get(..10).unwrap_or(e))),
                    (Some(e), Some(d)) => json!(format!("{} ({d} days)", e.get(..10).unwrap_or(e))),
                    _ => json!("unknown"),
                },
            }));
        }
        match behind.as_slice() {
            [] => {}
            [one] => next.push(call("update", json!({ "app": one }))),
            _ => next.push(call("update", json!({}))),
        }
        // What each device said last, and when.
        let inventories = self.state.field("deviceApps");
        let paired = self.state.field("devices");
        let devices: Vec<Value> = names.iter().filter(|d| only_device.as_ref().is_none_or(|o| o == *d)).map(|d| {
            let inventory = &inventories[d.as_str()];
            let ago = |at: &Value| at.as_u64().map(|t| now.saturating_sub(t) / 60_000);
            json!({
                "device": d,
                "platform": paired["list"].as_array().into_iter().flatten().find(|p| p["name"].as_str().is_some_and(|n| same(n, d))).map(|p| p["platform"].clone()),
                "askedMinutesAgo": ago(&inventory["fetchedAt"]),
                "error": if inventory["erroredAt"].as_u64() > inventory["fetchedAt"].as_u64() { inventory["error"].clone() } else { Value::Null },
            })
        }).collect();
        let jobs = self.queue.jobs();
        let shown = |j: &&queue::Job| only_repo.as_ref().is_none_or(|r| *r == j.repo);
        let active: Vec<Value> = jobs.iter().filter(|j| j.active()).filter(shown).map(|j| self.describe_job(j)).collect();
        // A failure nothing has put right since.
        let failed: Vec<&queue::Job> = jobs.iter().rev().filter(shown).filter(|j| j.status == "failed" && now.saturating_sub(j.finished_at.unwrap_or(0)) < 86_400_000
            && !jobs.iter().any(|l| l.id > j.id && l.repo == j.repo && l.platform == j.platform && l.status == "success")).take(3).collect();
        if let Some(j) = failed.first() { next.push(call("job", json!({ "id": j.id }))); }
        let approvals: Vec<Value> = self.approvals.list(now).into_iter().filter(|a| a.status == "pending").map(|a| json!({
            "approval": a.id, "asks": if a.ask.action == "uninstall" { "uninstall" } else { "wipe the data of" }, "app": a.ask.app, "device": a.ask.device,
            "for": a.ask.client, "secondsLeft": a.expires_at.saturating_sub(now) / 1000,
        })).collect();
        let here = caller.folder.as_ref().and_then(|f| place_at(&config, f).ok()).map(|found| match found {
            Found::Place(p) => json!({ "project": p.name, "folder": p.folder, "worktree": p.worktree, "branch": git(&p.folder, &["rev-parse", "--abbrev-ref", "HEAD"]) }),
            Found::Unregistered { top, .. } => json!({ "folder": top, "note": "not a project of this Store",
                "canRegister": conf_of(&top).is_some() }),
        });
        if let Some(h) = here.as_ref().filter(|h| h["canRegister"] == true) { next.push(call("build", json!({ "project": h["folder"], "register": true }))); }
        let running: Vec<Value> = self.debug.cached_apps()["apps"].as_array().into_iter().flatten()
            .map(|a| json!(format!("{}@{}", a["bundleId"].as_str().unwrap_or("?"), a["device"].as_str().unwrap_or("?")))).collect();
        Ok(json!({
            "store": hostname(), "here": here, "apps": apps, "notInstalled": missing,
            "expiringSoon": if expiring.is_empty() { Value::Null } else { json!(format!("{}: renew the provisioning profile (Apparition › Settings › Accounts and signing), then build again", expiring.join(", "))) },
            "devices": devices, "jobs": active, "failed": failed.iter().map(|j| self.describe_job(j)).collect::<Vec<_>>(),
            "waitingForTheUser": approvals, "runningForDebugging": running,
            "projects": if apps_is_all(&only_repo) { json!(repos(&config).iter().map(|r| r["name"].clone()).collect::<Vec<_>>()) } else { Value::Null },
            "next": next,
        }))
    }

    // ---- build ----

    async fn tool_build(self: &Arc<Self>, args: &Args, caller: &Caller) -> Result<Value, ToolError> {
        let limit = wait_arg(args)?;
        let (app, args, caller) = (self.clone(), args.clone(), caller.clone());
        // Git, the conf and the ledgers are read off the async threads; the queue needs a runtime to spawn on.
        let runtime = tokio::runtime::Handle::current();
        let (job, extra) = tokio::task::spawn_blocking(move || { let _in = runtime.enter(); app.start_build(&args, &caller) }).await.map_err(stopped)??;
        self.answer_jobs(vec![job], limit, extra).await
    }

    fn start_build(self: &Arc<Self>, args: &Args, caller: &Caller) -> Result<(queue::Job, Value), ToolError> {
        let (run, jit, inject, debug) = (flag_arg(args, "run")?, flag_arg(args, "jit")?, flag_arg(args, "inject")?, flag_arg(args, "debug")?);
        let launch = run || jit || inject;
        let (wanted, device, platform) = (text_arg(args, "project")?, text_arg(args, "device")?, text_arg(args, "platform")?);
        let register = flag_arg(args, "register")?;
        let mut extra = json!({});
        let place = match find_project(&self.config(), wanted, caller)? {
            Found::Place(place) => *place,
            Found::Unregistered { top, main } => {
                self.register_for_agent(&top, &main, register, device, platform)?;
                extra["registered"] = json!(main);
                match place_at(&self.config(), &top)? { Found::Place(p) => *p, Found::Unregistered { .. } => return Err(err("the project was added but can't be found; look in `status`")) }
            }
        };
        let all = rows(&place.repo);
        if all.is_empty() {
            return Err(err_hint(format!("{} has no device targets", place.name), "add one in Apparition (Apps › the project), or in the Store's config.json"));
        }
        let targets = || format!("targets: {}", all.iter().map(|r| format!("{} on {}", r["platform"].as_str().unwrap_or("?"), r["device"].as_str().unwrap_or("?"))).collect::<Vec<_>>().join(", "));
        let mut fits: Vec<&Value> = all.iter().collect();
        if let Some(platform) = platform {
            fits.retain(|r| same(r["platform"].as_str().unwrap_or(""), platform));
            if fits.is_empty() { return Err(err_hint(format!("{} has no {platform} target", place.name), targets())) }
        }
        if let Some(device) = device {
            let names: Vec<String> = fits.iter().filter_map(|r| r["device"].as_str().map(String::from)).collect();
            let device = self.known_device(device, &names).map_err(|_| err_hint(format!("{} has no target on '{device}'", place.name), targets()))?;
            fits.retain(|r| r["device"].as_str() == Some(&device));
        } else if launch && fits.len() > 1 {
            return Err(err_hint("name the `device` to launch it on", targets()));
        }
        let row = fits[0];
        let (device_name, row_platform) = (row["device"].as_str().unwrap_or(""), row["platform"].as_str().unwrap_or(""));
        let branch = text_arg(args, "branch")?.filter(|b| *b != "current");
        if let Some(branch) = branch {
            // A name git could read as an option, or a branch that isn't there.
            if branch.starts_with('-') || git(&place.folder, &["show-ref", "--verify", "--quiet", &format!("refs/heads/{branch}")]).is_none() {
                return Err(err_hint(format!("{} has no local branch '{branch}'", place.name), "leave `branch` out to build the folder's code as it is"));
            }
        }
        // Git-ignored confs don't come along into a new worktree, and a build without one would
        // take whatever the global conf says.
        if place.worktree && conf_of(&place.folder).is_none() {
            if let Some(conf) = conf_of(&repo_path(&place.repo)) {
                let to = place.folder.join(conf.strip_prefix(repo_path(&place.repo)).unwrap_or(Path::new("build-signing.conf")));
                return Err(err_hint(format!("this worktree has no build-signing.conf (git ignores {}, so a new worktree lacks it)", conf.display()),
                    format!("mkdir -p '{}' && cp '{}' '{}', then call `build` again", to.parent().unwrap_or(&to).display(), conf.display(), to.display())));
            }
        }
        let install = device.is_some() || launch;
        let mut forward = json!({
            "repo": place.name, "targets": [{ "device": device_name, "platform": row_platform, "branch": branch.unwrap_or("current") }],
            "run": launch, "mcp": launch, "jit": jit, "inject": inject, "buildDebug": debug,
            "install": if !install { "none" } else if launch { "mac" } else { "auto" },
        });
        if !inject { forward.as_object_mut().unwrap().remove("inject"); }
        let checkout = place.worktree.then(|| place.folder.clone());
        extra["folder"] = json!(if branch.is_some() { Value::Null } else { json!(place.folder) });
        if !install && fits.len() > 1 && platform.is_none() {
            extra["alsoFor"] = json!(fits[1..].iter().map(|r| r["platform"].clone()).filter(|p| p != &row["platform"]).collect::<std::collections::HashSet<_>>());
        }
        // The same build, asked for again while it runs: follow that one.
        let ctx = self.queue_context();
        let folder = checkout.as_ref().map(|c| c.display().to_string());
        let twin = self.queue.jobs().into_iter().find(|j| j.status == "queued" && j.kind == "deploy" && j.repo == place.name && j.platform == row_platform && j.device == device_name
            && j.checkout == folder && j.branch == branch.unwrap_or("current") && (j.no_deploy, j.mcp, j.jit, j.inject, j.build_debug) == (!install, launch, jit, inject, debug));
        if let Some(twin) = twin {
            extra["alreadyQueued"] = json!(true);
            return Ok((twin, extra));
        }
        let jobs = self.queue.enqueue_deploy_in(&ctx, &forward, checkout.as_deref(), Some(&caller.label())).map_err(err)?;
        let job = jobs.into_iter().next().ok_or_else(|| err("nothing was queued"))?;
        Ok((job, extra))
    }

    /// Adds a checkout with a conf to the projects, when asked to; else says how.
    fn register_for_agent(&self, top: &Path, main: &Path, register: bool, device: Option<&str>, platform: Option<&str>) -> Result<(), ToolError> {
        let folder = if conf_of(main).is_some() { main } else { top };
        if conf_of(folder).is_none() {
            return Err(err_hint(format!("{} isn't a project of this Store, and has no build-signing.conf", top.display()),
                "add it in Apparition (Apps › Add project), which writes the conf; or write scripts/build-signing.conf with PROJECT_PATH, SCHEME_NAME, PLATFORM and DEVICE_NAME, then call `build` with `register`: true"));
        }
        let again = |device: Option<&str>| {
            let mut args = json!({ "project": top, "register": true });
            if let Some(d) = device { args["device"] = json!(d); }
            if let Some(p) = platform { args["platform"] = json!(p); }
            format!("build {args}")
        };
        if !register {
            return Err(err_hint(format!("{} isn't a project of this Store yet, but it has a build-signing.conf", folder.display()), format!("add it and build it: {}", again(device))));
        }
        let mut command = std::process::Command::new(queue::cli(&self.config()));
        command.args(["build", "--plan"]).current_dir(folder).env("PATH", queue::child_path()).stdin(std::process::Stdio::null());
        if let Some(p) = platform { command.env("PLATFORM", p); }
        let out = command.output().map_err(|e| err(format!("couldn't read the build settings: {e}")))?;
        let plan = String::from_utf8_lossy(&out.stdout).lines().last().and_then(|l| serde_json::from_str::<Value>(l).ok()).filter(|_| out.status.success())
            .ok_or_else(|| err(format!("`apparition build --plan` failed in {}: {}", folder.display(), String::from_utf8_lossy(&out.stderr).trim())))?;
        let bundle = plan["bundleId"].as_str().filter(|b| !b.is_empty()).ok_or_else(|| err_hint("the conf doesn't say which app it builds", "set BUILD_BUNDLE_ID in build-signing.conf"))?;
        let device = device.or(plan["device"].as_str()).filter(|d| !d.is_empty()).ok_or_else(|| err_hint("the conf names no device", format!("say which: {}", again(Some("<device>")))))?;
        let name: String = folder.file_name().map(|n| n.to_string_lossy().chars().map(|c| if c.is_ascii_alphanumeric() || "._-".contains(c) { c } else { '-' }).collect()).unwrap_or_default();
        let body = json!({ "name": name, "path": folder, "platforms": [{ "platform": platform.or(plan["platform"].as_str()), "device": device, "bundleId": bundle }] });
        let result = projects::register_project(&self.settings.config_path, &body);
        self.config.lock().unwrap().0 = None;
        result.map(|_| ()).map_err(|e| err(e.message))
    }

    // ---- job ----

    async fn tool_job(self: &Arc<Self>, args: &Args) -> Result<Value, ToolError> {
        let (limit, lines, cancel) = (wait_arg(args)?, number_arg(args, "log")?.unwrap_or(0).min(2000) as usize, flag_arg(args, "cancel")?);
        let Some(id) = number_arg(args, "id")? else {
            if cancel { return Err(err_hint("`id` says which job to cancel", "call `job` without arguments for the list")) }
            let jobs: Vec<Value> = self.queue.jobs().iter().rev().take(10).map(|j| self.describe_job(j)).collect();
            return done(if jobs.is_empty() { json!({ "note": "no jobs yet", "next": [call("status", json!({}))] }) } else { json!({ "jobs": jobs }) });
        };
        if cancel {
            self.queue.cancel(id);
        } else {
            let _ = tokio::time::timeout(limit, self.queue.wait(id)).await;
        }
        let app = self.clone();
        let report = tokio::task::spawn_blocking(move || app.queue.job(id).map(|j| app.report_job(&j, lines))).await.map_err(stopped)?;
        let (report, failed) = report.ok_or_else(|| err_hint(format!("there is no job {id}"), "call `job` without arguments for the latest ones"))?;
        Ok(text_result(compact(report), failed))
    }

    // ---- builds ----

    /// The devices whose ledger names this build.
    fn devices_with(&self, build_id: &str) -> Vec<String> {
        self.state.field("installs").as_object().into_iter().flatten()
            .filter(|(_, apps)| apps.as_object().into_iter().flatten().any(|(_, e)| e["buildId"].as_str() == Some(build_id) && e["confirmed"] != false))
            .map(|(d, _)| d.clone()).collect()
    }

    async fn tool_builds(self: &Arc<Self>, args: &Args, caller: &Caller) -> Result<Value, ToolError> {
        let limit = number_arg(args, "limit")?.unwrap_or(10).clamp(1, 50) as usize;
        let (project, platform) = (text_arg(args, "project")?.map(String::from), text_arg(args, "platform")?.map(String::from));
        let (app, caller) = (self.clone(), caller.clone());
        let builds = tokio::task::spawn_blocking(move || -> Result<Vec<Value>, ToolError> {
            let repo = match &project {
                Some(p) => match find_project(&app.config(), Some(p), &caller) {
                    Ok(Found::Place(place)) => Some(place.repo),
                    // An app sent from another computer has builds but no project.
                    _ if !looks_like_path(p) => None,
                    Ok(Found::Unregistered { top, .. }) => return Err(err(format!("{} isn't a project of this Store, so it has no kept builds", top.display()))),
                    Err(e) => return Err(e),
                },
                None => None,
            };
            Ok(app.queue.kept(&app.build_store()).iter().filter(|m| match (&project, &repo) {
                (None, _) => true,
                (_, Some(repo)) => is_build_of(m, repo),
                (Some(p), None) => m["app"]["bundleId"].as_str().is_some_and(|b| same(b, p)) || m["app"]["name"].as_str().is_some_and(|n| same(n, p)),
            }).filter(|m| platform.as_ref().is_none_or(|p| m["platform"].as_str().is_some_and(|x| same(x, p))))
                .take(limit).map(|m| app.describe_build(m)).collect())
        }).await.map_err(stopped)??;
        if builds.is_empty() {
            return done(json!({ "note": "no kept builds match", "next": [call("build", json!({ "project": args.get("project").cloned().unwrap_or(json!("<project>")) }))] }));
        }
        let first = builds[0]["build"].clone();
        done(json!({ "builds": builds, "next": [call("install", json!({ "build": first, "device": "<device>" }))] }))
    }

    fn describe_build(&self, m: &Value) -> Value {
        let id = m["buildId"].as_str().unwrap_or("");
        let own = own_source(m);
        let packages: Vec<String> = m.pointer("/source/before/sources").and_then(Value::as_array).into_iter().flatten().filter(|s| Some(*s) != own).map(|s| {
            let name = s["path"].as_str().and_then(|p| Path::new(p).file_name()).map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
            format!("{name} {}{}", short_commit(&s["commit"]).as_str().unwrap_or("not in git"), if s["dirty"] == true { ", uncommitted changes" } else { "" })
        }).collect();
        json!({
            "build": id, "app": m["app"]["name"], "bundleId": m["app"]["bundleId"], "version": m["app"]["version"], "number": m["app"]["build"],
            "platform": m["platform"], "configuration": m["configuration"], "made": m["createdAt"], "folder": m["project"],
            "branch": own.map(|s| s["branch"].clone()), "commit": own.map(|s| short_commit(&s["commit"])),
            "uncommittedChanges": own.filter(|s| s["dirty"] == true).map(|_| true), "packages": packages,
            "sentFrom": m["origin"]["computer"],
            "expires": self.expiry_of(id).unwrap_or_else(|| "unknown".into()), "on": self.devices_with(id),
        })
    }

    // ---- install ----

    async fn tool_install(self: &Arc<Self>, args: &Args, caller: &Caller) -> Result<Value, ToolError> {
        let limit = wait_arg(args)?;
        let backend = self.settings.devices.clone().ok_or_else(|| err("this Store reaches no devices itself"))?;
        let list = backend.list().await.map_err(err)?;
        let wanted = text_arg(args, "device")?.ok_or_else(|| err_hint("`device` is required", format!("devices: {}", names_of(&list))))?;
        let target = devices::find(&list, wanted).map_err(err)?.clone();
        let (app, args, caller) = (self.clone(), args.clone(), caller.clone());
        let runtime = tokio::runtime::Handle::current();
        let (job, extra) = tokio::task::spawn_blocking(move || { let _in = runtime.enter(); app.start_install(&args, &target, &caller) }).await.map_err(stopped)??;
        self.answer_jobs(vec![job], limit, extra).await
    }

    fn start_install(self: &Arc<Self>, args: &Args, target: &devices::Device, caller: &Caller) -> Result<(queue::Job, Value), ToolError> {
        let store = self.build_store();
        let config = self.config();
        let fits = |m: &Value| {
            let built = m["platform"].as_str().unwrap_or("");
            m["artifact"]["kind"] == "ipa" && (built.is_empty() || same(built, &target.platform) || (same(built, "iOS") && target.platform == "visionOS"))
        };
        let manifest = match (text_arg(args, "build")?, text_arg(args, "app")?) {
            (Some(id), _) => artifacts::read_build(id, &store).map_err(|_| err_hint(format!("build {id} isn't kept here"), "call `builds` for the ones that are"))?.manifest,
            (None, wanted) => {
                let repo = match find_project(&config, wanted, caller) { Ok(Found::Place(p)) => Some(p.repo), Err(e) if wanted.is_none() => return Err(e), _ => None };
                let kept = self.queue.kept(&store);
                let found = kept.iter().find(|m| fits(m) && match &repo {
                    Some(repo) => is_build_of(m, repo),
                    None => m["app"]["bundleId"].as_str().is_some_and(|b| wanted.is_some_and(|w| same(b, w))),
                });
                found.map(|m| (**m).clone()).ok_or_else(|| {
                    let name = repo.as_ref().and_then(|r| r["name"].as_str()).or(wanted).unwrap_or("the app").to_string();
                    err_hint(format!("no kept build of {name} runs on {} ({})", target.name, target.platform), format!("build it: build {}", json!({ "project": name, "device": target.name })))
                })?
            }
        };
        if !fits(&manifest) {
            return Err(err(format!("that build is for {}, and {} runs {}", manifest["platform"].as_str().unwrap_or("another platform"), target.name, target.platform)));
        }
        let bundle = manifest["app"]["bundleId"].as_str().unwrap_or("").to_string();
        let repo = repos(&config).into_iter().find(|r| is_build_of(&manifest, r));
        // The ledger and the planner know the device by the name its target row has.
        let device = repo.as_ref().and_then(|r| rows(r).iter().filter_map(|p| p["device"].as_str()).find(|d| same(d, &target.name)).map(String::from)).unwrap_or_else(|| target.name.clone());
        let name = repo.as_ref().and_then(|r| r["name"].as_str()).or(manifest["app"]["name"].as_str()).unwrap_or(&bundle).to_string();
        let mut job = Queue::blank("install", &name, "", manifest["platform"].as_str().unwrap_or(&target.platform), &device, &bundle);
        job.build_id = manifest["buildId"].as_str().map(String::from);
        job.version = manifest["app"]["version"].as_str().map(String::from);
        job.build_no = manifest["app"]["build"].as_str().map(String::from);
        job.install_via = "store".into();
        job.asked_by = Some(caller.label());
        let own = own_source(&manifest);
        job.built_branch = own.and_then(|s| s["branch"].as_str().map(String::from));
        job.commit = own.and_then(|s| short_commit(&s["commit"]).as_str().map(String::from));
        let job = self.queue.enqueue_jobs(&self.queue_context(), vec![job]).remove(0);
        Ok((job, json!({ "made": manifest["createdAt"] })))
    }

    // ---- update ----

    async fn tool_update(self: &Arc<Self>, args: &Args, caller: &Caller) -> Result<Value, ToolError> {
        let limit = wait_arg(args)?;
        let (app, args, caller) = (self.clone(), args.clone(), caller.clone());
        let runtime = tokio::runtime::Handle::current();
        let planned = tokio::task::spawn_blocking(move || { let _in = runtime.enter(); app.start_update(&args, &caller) }).await.map_err(stopped)??;
        match planned {
            Ok((jobs, extra)) => self.answer_jobs(jobs, limit, extra).await,
            Err(nothing) => done(nothing),
        }
    }

    /// The jobs an update started or found running, or the reply when it starts none.
    #[allow(clippy::type_complexity)]
    fn start_update(self: &Arc<Self>, args: &Args, caller: &Caller) -> Result<Result<(Vec<queue::Job>, Value), Value>, ToolError> {
        let ctx = self.queue_context();
        // One word must not rebuild and reinstall everything on every device: without a named app
        // or `all`, this only looks.
        let named = text_arg(args, "app")?.is_some() || flag_arg(args, "all")?;
        let check = flag_arg(args, "check")? || !named;
        let only_repo = match text_arg(args, "app")? {
            Some(wanted) => match find_project(&ctx.config, Some(wanted), caller)? {
                Found::Place(p) => Some(p.name),
                Found::Unregistered { top, .. } => return Err(err(format!("{} isn't a project of this Store", top.display()))),
            },
            None => None,
        };
        let mut names: Vec<String> = queue::targets(&ctx.config).into_iter().map(|t| t.device).collect();
        names.sort();
        names.dedup();
        let only_device = text_arg(args, "device")?.map(|d| self.known_device(d, &names)).transpose()?;
        let plan: Vec<_> = self.queue.plan(&ctx).into_iter()
            .filter(|r| only_repo.as_ref().is_none_or(|n| *n == r.repo) && only_device.as_ref().is_none_or(|d| *d == r.device)).collect();
        let unknown: Vec<String> = plan.iter().filter(|r| r.status == "unknown").map(|r| format!("{} on {}: {}", r.repo, r.device, r.note.clone().unwrap_or_default())).collect();
        let missing: Vec<String> = plan.iter().filter(|r| r.status == "missing").map(|r| format!("{} on {}", r.repo, r.device)).collect();
        let groups = self.queue.groups(&ctx, &plan);
        if groups.is_empty() {
            let mut next = Vec::new();
            if let (Some(app), Some(row)) = (&only_repo, plan.iter().find(|r| r.status == "missing")) { next.push(call("build", json!({ "project": app, "device": row.device }))); }
            return Ok(Err(json!({ "note": if plan.iter().any(|r| r.status == "current") { "nothing is behind" } else { "nothing here can be updated" }, "cannotTell": unknown, "notInstalled": missing, "next": next })));
        }
        let describe: Vec<Value> = groups.iter().map(|g| json!({ "app": g.repo, "platform": g.platform, "branch": g.branch, "devices": g.devices, "why": g.why })).collect();
        if check {
            let mut again = json!({});
            match &only_repo { Some(a) => again["app"] = json!(a), None => again["all"] = json!(true) }
            if let Some(d) = &only_device { again["device"] = json!(d); }
            let note = if named { "checked only, nothing was built" } else { "nothing was built: name an `app`, or pass `all` to update every app listed" };
            return Ok(Err(json!({ "note": note, "behind": describe, "cannotTell": unknown, "next": [call("update", again)] })));
        }
        let mut jobs = self.queue.enqueue(&ctx, groups.clone(), false);
        for job in &mut jobs {
            if let Some(noted) = self.queue.update(job.id, |j| j.asked_by = Some(caller.label())) { *job = noted; }
        }
        // Asked again while it runs: the builds already on it.
        for job in self.queue.jobs().into_iter().filter(|j| j.active() && j.kind == "update") {
            if !jobs.iter().any(|j| j.id == job.id) && groups.iter().any(|g| g.repo == job.repo && g.branch == job.branch && g.rev == job.rev) { jobs.push(job); }
        }
        Ok(Ok((jobs, json!({ "why": describe.iter().flat_map(|d| d["why"].as_array().cloned().unwrap_or_default()).collect::<Vec<_>>(), "cannotTell": unknown }))))
    }

    // ---- reports ----

    async fn tool_reports(self: &Arc<Self>, args: &Args) -> Result<Value, ToolError> {
        let limit = number_arg(args, "limit")?.unwrap_or(10).clamp(1, 50) as usize;
        let own = |key| text_arg(args, key).map(|t| t.map(String::from));
        let (wanted, id, name) = (own("app")?, own("id")?, own("file")?);
        let app = self.clone();
        let reply = tokio::task::spawn_blocking(move || match id {
            Some(id) => app.one_report(&id, name.as_deref()),
            None => Ok(app.list_reports(wanted.as_deref(), limit)),
        }).await.map_err(stopped)??;
        done(reply)
    }

    fn list_reports(&self, wanted: Option<&str>, limit: usize) -> Value {
        let repo = wanted.and_then(|w| repos(&self.config()).into_iter().find(|r| names_repo(r, w)));
        let of_app = |bundle: &Value, name: &Value| wanted.is_none_or(|w| {
            let bundle = bundle.as_str().unwrap_or("");
            same(bundle, w) || name.as_str().is_some_and(|n| same(n, w)) || repo.as_ref().is_some_and(|r| !bundle.is_empty() && names_repo(r, bundle))
        });
        let traces = self.traces_dir();
        let metas = traces::list(&traces);
        let when = |v: &Value| v.as_f64().unwrap_or(0.0) as u64;
        let mut found: Vec<(u64, Value)> = self.crash_logs().list().iter().filter(|e| of_app(&e["bundleId"], &e["appName"])).map(|e| (when(&e["capturedAt"]), json!({
            "id": e["id"], "kind": "crash log", "app": e["appName"].as_str().or(e["bundleId"].as_str()), "device": e["device"], "number": e["build"], "at": iso(when(&e["capturedAt"])),
            "what": e["reason"].as_str().or(e["exception"].as_str()), "symbolicated": e["symbolicated"].is_string(), "trace": e["traceId"],
        }))).collect();
        found.extend(metas.iter().filter(|m| of_app(&m["app"]["bundleId"], &m["app"]["name"])).map(|m| {
            let crash = traces::crash_summary(&traces, m);
            (when(&m["receivedAt"]), json!({
                "id": m["id"], "kind": if crash.is_some() { "crash report" } else { "trace" }, "app": m["app"]["name"].as_str().or(m["app"]["bundleId"].as_str()),
                "number": m["app"]["build"], "device": m["device"]["name"].as_str().or(m["device"]["model"].as_str()), "at": iso(when(&m["receivedAt"])),
                "what": crash.as_ref().map(|c| c.headline()), "topFrame": crash.as_ref().and_then(|c| c.top_frame.clone()),
                "crashedBuild": crash.and_then(|c| c.crashed_build), "note": m["note"],
            }))
        }));
        found.sort_by(|a, b| b.0.cmp(&a.0));
        let total = found.len();
        found.truncate(limit);
        let incoming = traces::list_incoming(&traces, system_ms()).into_iter().filter(|i| of_app(&i["app"]["bundleId"], &i["app"]["name"])).count();
        let next: Vec<Value> = found.first().map(|(_, r)| call("reports", json!({ "id": r["id"] }))).into_iter().collect();
        json!({ "reports": found.into_iter().map(|(_, r)| r).collect::<Vec<_>>(), "total": total,
            "arriving": (incoming > 0).then_some(incoming), "note": (total == 0).then_some("no reports; crash reports arrive when the app is opened again after the crash"), "next": next })
    }

    fn one_report(&self, id: &str, file: Option<&str>) -> Result<Value, ToolError> {
        let unknown = || err_hint(format!("there is no report {id}"), "call `reports` for the list");
        let cut = |path: &Path| -> Result<Value, ToolError> {
            let bytes = fs::read(path).map_err(|e| err(format!("couldn't read {}: {e}", path.display())))?;
            let text = String::from_utf8(bytes).map_err(|_| err_hint("that file isn't text", format!("it is at {} on the Store's computer", path.display())))?;
            let long = text.chars().count() > MAX_REPORT_TEXT;
            Ok(json!({ "text": text.chars().take(MAX_REPORT_TEXT).collect::<String>(), "path": path,
                "note": long.then(|| format!("only the first {MAX_REPORT_TEXT} characters; the whole file is at `path` on the Store's computer")) }))
        };
        let logs = self.crash_logs();
        if let Some(entry) = logs.get(id) {
            let rel = entry["symbolicated"].as_str().or(entry["file"].as_str()).ok_or_else(unknown)?;
            let mut out = cut(&logs.resolve(rel).ok_or_else(unknown)?)?;
            for key in ["appName", "bundleId", "device", "build"] { out[key] = entry[key].clone(); }
            out["symbolicated"] = json!(entry["symbolicated"].is_string());
            return Ok(out);
        }
        // A trace's id is a folder's name.
        let dir = self.traces_dir();
        let meta = traces::list(&dir).into_iter().find(|m| m["id"].as_str() == Some(id)).ok_or_else(unknown)?;
        let base = dir.join(id).join("files");
        if let Some(name) = file {
            let path = base.join(name);
            if !traces::safe_trace_path(name) || !path.is_file() { return Err(err_hint(format!("that report has no file {name}"), format!("call reports {} for its files", json!({ "id": id })))) }
            return cut(&path);
        }
        let mut files = Vec::new();
        let mut folders = vec![base.clone()];
        while let Some(folder) = folders.pop() {
            for entry in fs::read_dir(folder).into_iter().flatten().flatten() {
                let Ok(kind) = entry.file_type() else { continue };
                if kind.is_dir() { folders.push(entry.path()) }
                else if kind.is_file() { if let Ok(rel) = entry.path().strip_prefix(&base) { files.push(rel.to_string_lossy().replace('\\', "/")) } }
            }
        }
        files.sort();
        let crash = traces::crash_summary(&dir, &meta);
        let read = files.iter().find(|f| f.starts_with("crashes/")).or_else(|| files.iter().find(|f| f.ends_with(".log") || f.ends_with(".jsonl") || f.ends_with(".txt"))).or(files.first()).cloned();
        Ok(json!({
            "id": id, "app": meta["app"], "device": meta["device"], "at": iso(meta["receivedAt"].as_f64().unwrap_or(0.0) as u64), "note": meta["note"],
            "what": crash.as_ref().map(|c| c.headline()), "topFrame": crash.as_ref().and_then(|c| c.top_frame.clone()), "crashedBuild": crash.and_then(|c| c.crashed_build),
            "files": files, "next": read.map(|f| vec![call("reports", json!({ "id": id, "file": f }))]),
        }))
    }

    // ---- remove ----

    async fn tool_remove(self: &Arc<Self>, args: &Args, caller: &Caller) -> Result<Value, ToolError> {
        let limit = wait_arg(args)?;
        let what = text_arg(args, "what")?.unwrap_or("app");
        let action = match what { "app" => "uninstall", "data" => "wipe-data", other => return Err(err_hint(format!("`what` is app or data, not {other}"), "app uninstalls it with its data; data only wipes the data")) };
        let backend = self.settings.devices.clone().ok_or_else(|| err("this Store reaches no devices itself"))?;
        let wanted = text_arg(args, "app")?.ok_or_else(|| err_hint("`app` is required", "a project's name or a bundle id from `status`"))?;
        let list = backend.list().await.map_err(err)?;
        let named = text_arg(args, "device")?.ok_or_else(|| err_hint("`device` is required: this only ever removes an app from one device", format!("devices: {}", names_of(&list))))?;
        // Exactly named: nothing here guesses which device loses an app.
        let device = devices::find(&list, named).map_err(err)?.clone();
        let apps = tokio::time::timeout(Duration::from_secs(40), backend.apps(device.udid.clone())).await
            .unwrap_or_else(|_| Err(format!("{} didn't answer", device.name))).map_err(|e| err_hint(e, "wake and unlock the device, and check that it's on this network"))?;
        let config = self.config();
        let ids: Vec<String> = repos(&config).iter().filter(|r| names_repo(r, wanted)).flat_map(|r| rows(r).into_iter().filter_map(|p| p["bundleId"].as_str().map(String::from))).collect();
        let exact: Vec<&devices::App> = apps.iter().filter(|a| same(&a.bundle_id, wanted)).collect();
        let matches = if exact.is_empty() { apps.iter().filter(|a| ids.contains(&a.bundle_id) || same(&a.name, wanted)).collect() } else { exact };
        let target = match matches.as_slice() {
            [one] => (*one).clone(),
            [] => return Err(err_hint(format!("'{wanted}' isn't installed on {}", device.name), "nothing was asked or removed; `status` lists what each device runs")),
            several => return Err(err_hint(format!("'{wanted}' fits several apps on {}", device.name), format!("pass one bundle id: {}", several.iter().map(|a| a.bundle_id.as_str()).collect::<Vec<_>>().join(", ")))),
        };
        // The build that is there now, to put back.
        let kept = self.kept_build_on(&device.name, &target);
        if action == "wipe-data" && kept.is_none() {
            return Err(err_hint(format!("the data of {} can't be wiped by itself: the build on {} isn't kept here, so it couldn't be installed again", target.name, device.name),
                format!("to uninstall it, data included: remove {}", json!({ "app": target.bundle_id, "device": device.name, "what": "app" }))));
        }
        let version = target.version.as_deref().map(|v| format!(" {v}")).unwrap_or_default();
        let data = "everything it stored on the device: documents, settings, sign-ins and downloads".to_string();
        let ask = Ask {
            client: caller.client.clone().unwrap_or_else(|| "an agent".into()), computer: caller.computer.clone(), action: action.into(),
            app: target.name.clone(), bundle_id: target.bundle_id.clone(), device: device.name.clone(), udid: device.udid.clone(),
            loses: if action == "uninstall" { vec![format!("the app{version}"), data] } else { vec![data] },
            keeps: match (&kept, action) {
                (Some(_), "wipe-data") => vec!["the app: the same build is installed again".into()],
                (Some(_), _) => vec!["its build, which can be installed again without the data".into()],
                (None, _) => Vec::new(),
            },
        };
        let again = |id: &str| call("remove", json!({ "app": target.bundle_id, "device": device.name, "what": what, "approval": id }));
        let approval = match text_arg(args, "approval")? {
            Some(id) => self.approvals.get(id, system_ms()).ok_or_else(|| err_hint(format!("there is no request {id}"), "call `remove` without `approval` to ask"))?,
            None => self.approvals.ask(ask.clone(), system_ms()).map_err(err)?,
        };
        let id = approval.id;
        let current = self.approvals.wait(&id, limit).await.ok_or_else(|| err("the request is gone"))?;
        match current.status {
            "pending" => return done(json!({
                "status": "waiting for the user", "approval": id, "secondsLeft": current.expires_at.saturating_sub(system_ms()) / 1000,
                "note": if self.approvals.answerable() { "nothing was removed. The user answers in the Apparition app on the Store's computer; tell them" } else { "nothing was removed. This Store wasn't started by the Apparition app, so nobody can answer and the request will expire" },
                "next": [again(&id)],
            })),
            "allowed" => {}
            other => {
                let why = match other { "refused" => "the user said no", "expired" => "nobody answered in time, which counts as a no", _ => "that approval was already used" };
                return Err(err_hint(format!("{why}; nothing was removed"), "leave it. Ask again only if the user tells you to"));
            }
        }
        self.approvals.take(&id, &ask, system_ms()).map_err(|e| err(format!("{e}; nothing was removed")))?;
        eprintln!("{action} of {} on {}, asked by {}, allowed by the user", target.bundle_id, device.name, caller.label());
        backend.uninstall(device.udid.clone(), target.bundle_id.clone()).await.map_err(|e| err_hint(format!("allowed, but {} wasn't removed: {e}", target.name), "the approval is used; ask again once the device answers"))?;
        self.forget_install(&device.name, &target.bundle_id);
        if let (Some(build), "wipe-data") = (&kept, action) {
            let args = json!({ "build": build, "device": device.name });
            return match self.tool_install(args.as_object().unwrap(), caller).await {
                Ok(mut reply) => {
                    reply["content"].as_array_mut().unwrap().insert(0, json!({ "type": "text", "text": format!("the data of {} on {} is wiped; the app is installed again as below", target.name, device.name) }));
                    Ok(reply)
                }
                Err(_) => Err(err_hint(format!("the data of {} is wiped, but the app wasn't installed again", target.name), format!("install {args}"))),
            };
        }
        done(json!({ "status": "uninstalled", "app": target.name, "bundleId": target.bundle_id, "device": device.name,
            "next": kept.map(|b| vec![call("install", json!({ "build": b, "device": device.name }))]) }))
    }

    /// The kept build that is the one installed: the ledger's, when the device reports the same number.
    fn kept_build_on(&self, device: &str, app: &devices::App) -> Option<String> {
        let store = self.build_store();
        let entry = self.state.field("installs").as_object()?.iter().find(|(d, _)| same(d, device)).map(|(_, apps)| apps[app.bundle_id.as_str()].clone()).unwrap_or(Value::Null);
        let installed = crate::updates::Installed { build_no: app.build.clone()?, build_id: entry["buildId"].as_str().filter(|_| entry["buildNo"].as_str() == app.build.as_deref()).map(String::from), branch: None, at: 0, from: "device" };
        let kept = self.queue.kept(&store);
        let id = crate::updates::manifest_for(&installed, &app.bundle_id, &kept)?["buildId"].as_str()?.to_string();
        artifacts::read_build(&id, &store).ok().map(|_| id)
    }

    fn forget_install(&self, device: &str, bundle_id: &str) {
        self.state.update(|s| {
            for apps in s.get_mut("installs").and_then(Value::as_object_mut).into_iter().flatten().filter(|(d, _)| same(d, device)).filter_map(|(_, a)| a.as_object_mut()) { apps.remove(bundle_id); }
            for apps in s.get_mut("deviceApps").and_then(Value::as_object_mut).into_iter().flatten().filter(|(d, _)| same(d, device)).filter_map(|(_, a)| a["apps"].as_object_mut()) { apps.remove(bundle_id); }
        });
    }
}

/// Only an unfiltered status lists every project.
fn apps_is_all(only_repo: &Option<String>) -> bool {
    only_repo.is_none()
}

fn names_of(list: &[devices::Device]) -> String {
    if list.is_empty() { "none is paired".into() } else { list.iter().map(|d| d.name.as_str()).collect::<Vec<_>>().join(", ") }
}

fn is_build_of(manifest: &Value, repo: &Value) -> bool {
    ["bundleId", "originalBundleId"].iter().filter_map(|k| manifest["app"][*k].as_str())
        .any(|b| ["platforms", "macApps"].iter().filter_map(|k| repo[*k].as_array()).flatten().any(|p| p["bundleId"].as_str() == Some(b)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_failed_build_answers_with_the_compiler_s_errors() {
        let log = "==> Building\n/p/App/A.swift:3:5: error: cannot find 'x' in scope\n    x()\n    ^\n/p/App/A.swift:3:5: error: cannot find 'x' in scope\nwarning: old\nUndefined symbols for architecture arm64:\n  \"_foo\", referenced from:\n      _main in main.o\nld: symbol(s) not found for architecture arm64\nmore\ntail\n";
        let (errors, last) = build_errors(log, Path::new("/p/App"));
        assert_eq!(errors, ["A.swift:3:5: error: cannot find 'x' in scope", "Undefined symbols for architecture arm64:", "\"_foo\", referenced from:", "ld: symbol(s) not found for architecture arm64"]);
        assert!(last.is_empty());
        let (errors, last) = build_errors("one\n\ntwo\n", Path::new("/p"));
        assert!(errors.is_empty());
        assert_eq!(last, ["one", "two"]);
        let many: String = (0..40).map(|i| format!("a.swift:{i}:1: error: e{i}\n")).collect();
        assert_eq!(build_errors(&many, Path::new("/p")).0.last().unwrap(), "... and 15 more");
    }

    #[test]
    fn a_reused_build_is_recognised_by_what_the_builder_says() {
        for line in ["==> Reusing kept build 0123abcd (x): it was made", "  Status:      reused: already kept", "  Status:      reused a kept build, not rebuilt: x", "  Status:      reused: already installed on AVP, not rebuilt"] {
            assert!(reused(line), "{line}");
        }
        assert!(!reused("==> Building for iOS\n  Build ID:    x"));
    }

    #[test]
    fn replies_leave_out_what_says_nothing() {
        assert_eq!(compact(json!({ "a": null, "b": [], "c": { "d": null }, "e": false, "f": "" })), json!({ "c": {}, "e": false }));
    }
}
