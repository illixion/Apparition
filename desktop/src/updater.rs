//! Desktop updates use the same pinned SSHSIG manifest as device installs. The package is
//! hashed before extraction or execution; OS code signing is not a substitute for that trust.
//!
//! Finding and downloading a release is the signed-update crate's (apps.illixion.com's redirects
//! first, GitHub Releases after; its docs/PROTOCOL.md). What stays here is the app's own: the status
//! the window shows, the schedule, and putting the file in place (a sealed .app, the Windows helper,
//! an AppImage, a .deb). The macOS swap is not the crate's `install_bundle`, because it also has to
//! replace an app the person renamed.

use std::{
    path::{Path, PathBuf},
    sync::{
        Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, SystemTime},
};

use apparition_core::{api, release};
use rootcause::prelude::*;
use serde::Serialize;
use tauri::{AppHandle, Emitter, Manager};

use crate::{
    companion,
    flow::{Failure, installer_platform},
};

const VERSION: &str = env!("CARGO_PKG_VERSION");
const CHECK_INTERVAL: Duration = Duration::from_secs(6 * 60 * 60);
const RETRY_INTERVAL: Duration = Duration::from_secs(15 * 60);
/// Monotonic timers stop while a laptop sleeps, so the schedule is wall-clock time
/// re-read at this tick.
const SCHEDULE_TICK: Duration = Duration::from_secs(60);

#[derive(Clone, Copy, PartialEq, Eq)]
enum Finish {
    Restart,
    #[cfg(windows)]
    ExitForHelper,
}

#[derive(Clone, Serialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct Status {
    version: Option<String>,
    phase: &'static str,
    message: String,
    can_install: bool,
}

pub struct Updates {
    status: Mutex<Status>,
    candidate: Mutex<Option<signed_update::Update>>,
    /// Held by a check or an installation, so neither sees the other's half-published state.
    operation: tokio::sync::Mutex<()>,
    installing: AtomicBool,
    next_check: Mutex<SystemTime>,
}

impl Default for Updates {
    fn default() -> Self {
        Self {
            status: Mutex::default(),
            candidate: Mutex::default(),
            operation: tokio::sync::Mutex::default(),
            installing: AtomicBool::new(false),
            next_check: Mutex::new(SystemTime::UNIX_EPOCH),
        }
    }
}

impl Updates {
    /// Due when the time has come, or the clock went back past a whole interval.
    fn due(&self, now: SystemTime) -> bool {
        let next = *self.next_check.lock().unwrap();
        now >= next
            || next
                .duration_since(now)
                .is_ok_and(|ahead| ahead > CHECK_INTERVAL)
    }

    fn schedule(&self, after: Duration) {
        *self.next_check.lock().unwrap() = SystemTime::now() + after;
    }
}

/// Clears `installing` if installation stops without restarting the app.
struct Installing<'a>(&'a AtomicBool);

impl Drop for Installing<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::SeqCst);
    }
}

#[derive(Clone, Debug)]
#[allow(dead_code)] // Each platform constructs only its own installation formats.
enum Installation {
    Mac(PathBuf),
    Windows,
    AppImage(PathBuf),
    Deb,
    Unsupported(&'static str),
}

impl Installation {
    fn extension(&self) -> &'static str {
        match self {
            Self::AppImage(_) => "AppImage",
            Self::Deb => "deb",
            _ if cfg!(target_os = "linux") => "AppImage",
            _ => "zip",
        }
    }

    fn supported(&self) -> bool {
        !matches!(self, Self::Unsupported(_))
    }
}

fn installation(app: &AppHandle) -> Result<Installation, Report> {
    if cfg!(debug_assertions) {
        return Ok(Installation::Unsupported(
            "Development builds are not replaced. Download a release to enable self-updates.",
        ));
    }
    let executable = tauri::process::current_binary(&app.env())?;
    #[cfg(target_os = "macos")]
    {
        let bundle = executable
            .parent()
            .and_then(Path::parent)
            .and_then(Path::parent);
        if let Some(bundle) = bundle.filter(|p| p.extension().is_some_and(|ext| ext == "app")) {
            return Ok(Installation::Mac(bundle.to_path_buf()));
        }
    }
    #[cfg(windows)]
    {
        let _ = executable;
        return Ok(Installation::Windows);
    }
    #[cfg(target_os = "linux")]
    {
        if app.env().appimage.is_some() {
            return Ok(Installation::AppImage(executable.canonicalize()?));
        }
        let owner = std::process::Command::new("/usr/bin/dpkg-query")
            .arg("--search")
            .arg(&executable)
            .output();
        if owner.is_ok_and(|output| {
            output.status.success()
                && String::from_utf8_lossy(&output.stdout).lines().any(|line| {
                    line.split_once(": ").is_some_and(|(package, path)| {
                        package.split(':').next() == Some("apparition")
                            && Path::new(path) == executable
                    })
                })
        }) {
            return Ok(Installation::Deb);
        }
    }
    #[allow(unreachable_code)]
    Ok(Installation::Unsupported(
        "This installation is not a supported release package. Download the desktop app to update it.",
    ))
}

/// Where official desktop releases come from: apps.illixion.com, which only redirects to wherever
/// the release is hosted (GitHub normally), then GitHub directly in case that domain is down. Neither
/// is trusted: the manifest must be signed by a key in `release-signers` (the signed-update crate,
/// docs/PROTOCOL.md there).
///
/// apps.illixion.com is reached only privately (`Privacy::Ech`: its HTTPS record over DNS-over-HTTPS
/// to 1.1.1.1 by IP, then Encrypted Client Hello), so a network log shows neither the lookup nor the
/// name; where that is blocked it is skipped, never asked in the clear, and GitHub is asked instead.
/// Always on: the fallback costs nothing but the skipped source. The other TLS in this process keeps
/// ring, which `api::init` installs as the default before anything connects (`ech` compiles
/// rustls's aws-lc-rs provider in too, which only the private client uses).
///
/// Every connection a check makes, the resolver and the ECH handshake included, goes through the
/// same certificate check as the rest of Apparition (`apparition_core::tls`: the operating system's
/// trust, refusing national interception CAs). That decides only who can see or block a check; what
/// gets installed is what the release signature says.
fn update_config() -> signed_update::Config {
    let config = signed_update::Config::new("Apparition", release::NAMESPACE, release::signers())
        .source(signed_update::Source::apps("apparition"))
        .source(signed_update::Source::github("illixion/Apparition"))
        .user_agent(format!("Apparition/{VERSION}"))
        .privacy(signed_update::Privacy::Ech);
    match apparition_core::tls::verifier(&[]) {
        Ok(verifier) => config.verifier(verifier),
        // The system's certificates couldn't be read: signed-update's own system check fails the same way.
        Err(error) => {
            tracing::warn!("update TLS settings: {}", crate::applog::chain(&error));
            config
        }
    }
}

fn publish(app: &AppHandle, status: Status) {
    *app.state::<Updates>().status.lock().unwrap() = status.clone();
    companion::update_available(app, status.version.as_deref());
    let _ = app.emit("desktop-update", status);
}

/// A manual check waits for one already running (often an automatic check after waking from
/// sleep) and then makes its own, so its answer is never an earlier, stale result.
async fn check(app: &AppHandle, manual: bool) -> Result<(), Report> {
    let state = app.state::<Updates>();
    if state.installing.load(Ordering::SeqCst) {
        if manual {
            bail!("An update is being installed");
        }
        return Ok(());
    }
    let _guard = if manual {
        state.operation.lock().await
    } else {
        let Ok(guard) = state.operation.try_lock() else {
            return Ok(());
        };
        guard
    };
    if state.installing.load(Ordering::SeqCst) {
        if manual {
            bail!("An update is being installed");
        }
        return Ok(());
    }
    if !manual
        && !app
            .state::<std::sync::Arc<companion::CompanionState>>()
            .auto_updates()
    {
        return Ok(());
    }
    let installation = installation(app)?;
    // Keep an already announced update (and its badge) on transient network failures.
    let candidate = signed_update::check(
        &update_config(),
        VERSION,
        &format!(
            "Apparition-Installer-{{version}}-{}.{}",
            installer_platform(),
            installation.extension()
        ),
    )
    .await
    .map_err(|error| report!("{error}"));
    state.schedule(if candidate.is_ok() {
        CHECK_INTERVAL
    } else {
        RETRY_INTERVAL
    });
    let candidate = candidate?;
    if let Some(update) = candidate {
        let mut status = Status {
            version: Some(update.version.clone()),
            phase: "available",
            message: match &installation {
                Installation::Unsupported(reason) => reason.to_string(),
                Installation::Deb => {
                    "Installing asks for administrator authorization, then restarts Apparition."
                        .into()
                }
                _ => {
                    "Ready to download, verify and restart. The companion pauses while restarting."
                        .into()
                }
            },
            can_install: installation.supported(),
        };
        let previous = state.status.lock().unwrap().clone();
        if !manual && previous.phase == "error" && previous.version == status.version {
            status.phase = "error";
            status.message = previous.message;
        }
        *state.candidate.lock().unwrap() = Some(update);
        publish(app, status);
    } else {
        // Nothing newer (or a listed update was withdrawn): no banner, no badge.
        *state.candidate.lock().unwrap() = None;
        publish(app, Status::default());
    }
    Ok(())
}

pub fn setup(app: &AppHandle) {
    #[cfg(windows)]
    if let Some(result) = take_windows_result() {
        publish(
            app,
            Status {
                version: result
                    .get("version")
                    .and_then(|v| v.as_str())
                    .map(str::to_string),
                phase: "error",
                message: format!(
                    "Update failed: {}",
                    result["error"]
                        .as_str()
                        .unwrap_or("Unknown installer error")
                ),
                can_install: !cfg!(debug_assertions),
            },
        );
    }
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        loop {
            if app.state::<Updates>().due(SystemTime::now()) {
                let _ = check(&app, false).await;
            }
            tokio::time::sleep(SCHEDULE_TICK).await;
        }
    });
}

pub fn request_automatic_check(app: &AppHandle) {
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        let _ = check(&app, false).await;
    });
}

#[tauri::command]
pub fn update_status(state: tauri::State<'_, Updates>) -> Status {
    state.status.lock().unwrap().clone()
}

#[tauri::command]
pub async fn check_update(app: AppHandle) -> Result<Status, Failure> {
    if let Err(error) = check(&app, true).await {
        let mut status = app.state::<Updates>().status.lock().unwrap().clone();
        status.phase = "error";
        status.message = format!("Couldn't check for updates: {}", api::describe(&error));
        publish(&app, status);
        return Err(error.into());
    }
    Ok(app.state::<Updates>().status.lock().unwrap().clone())
}

#[tauri::command]
pub async fn install_update(app: AppHandle) -> Result<(), Failure> {
    let state = app.state::<Updates>();
    if state.installing.swap(true, Ordering::SeqCst) {
        return Err(Failure::new("The update is already being installed."));
    }
    let _installing = Installing(&state.installing);
    // A check in progress finishes first, then can't start until this one ends.
    let _guard = state.operation.lock().await;
    let installation = installation(&app)?;
    if let Installation::Unsupported(reason) = installation {
        return Err(Failure::new(reason));
    }
    let update = state
        .candidate
        .lock()
        .unwrap()
        .clone()
        .ok_or_else(|| Failure::new("Check for updates first."))?;
    if !release::is_newer(&update.version, VERSION) {
        return Err(Failure::new("Refusing to install an older version."));
    }
    // The Store this app started quits with it, and its builds too: that is the person's to decide.
    let lost = app.state::<crate::host::ServiceHost>().0.lost_on_quit().await;
    if lost > 0 {
        return Err(Failure::new(format!("The Store has {lost} in progress (builds, installs or approvals), which updating would stop. Wait for it or cancel it, then update.")));
    }
    let mut status = state.status.lock().unwrap().clone();
    status.phase = "downloading";
    status.message = "Downloading and verifying the signed update...".into();
    publish(&app, status.clone());
    let result: Result<Finish, Report> = async {
        let scratch = tempfile::Builder::new()
            .prefix("apparition-update-")
            .tempdir()?;
        let package = update.download(scratch.path(), |_| {}).await?;
        status.phase = "installing";
        status.message = "Signature and SHA-256 verified. Installing...".into();
        publish(&app, status.clone());
        let version = update.version.clone();
        let finish = tauri::async_runtime::spawn_blocking(move || {
            let finish = install(&installation, &package, &version)?;
            #[cfg(windows)]
            if finish == Finish::ExitForHelper {
                let _ = scratch.keep();
            } else {
                drop(scratch);
            }
            #[cfg(not(windows))]
            drop(scratch);
            Ok::<_, Report>(finish)
        })
        .await
        .map_err(|error| report!("{error}"))??;
        Ok(finish)
    }
    .await;
    match result {
        Ok(Finish::Restart) => app.request_restart(),
        #[cfg(windows)]
        Ok(Finish::ExitForHelper) => app.exit(0),
        Err(error) => {
            let reason = api::describe(&error);
            status.phase = "error";
            if reason.contains(WINDOWS_BLOCKED) {
                status.can_install = false;
                status.message = format!("Update failed. {reason}");
            } else {
                status.message =
                    format!("Update failed: {reason}. You can retry; your settings are unchanged.");
            }
            publish(&app, status);
            return Err(error.into());
        }
    }
    Ok(())
}

fn install(installation: &Installation, package: &Path, _version: &str) -> Result<Finish, Report> {
    #[cfg(windows)]
    if matches!(installation, Installation::Windows) {
        return install_windows(package, _version);
    }
    match installation {
        Installation::Mac(bundle) => install_mac(package, bundle)?,
        Installation::Windows => bail!("Not running on Windows"),
        Installation::AppImage(path) => replace_file(package, path, true)?,
        Installation::Deb => {
            let output = std::process::Command::new("/usr/bin/pkexec")
                .args(["/usr/bin/dpkg", "--install"])
                .arg(package)
                .output()
                .context(
                    "Couldn't start the system package installer (pkexec and dpkg are required)",
                )?;
            if !output.status.success() {
                bail!(
                    "The system package installer failed or authorization was cancelled ({}): {}. If dpkg reported a dependency problem, repair it with your package manager",
                    output.status,
                    String::from_utf8_lossy(&output.stderr).trim()
                );
            }
        }
        Installation::Unsupported(reason) => bail!("{reason}"),
    }
    Ok(Finish::Restart)
}

/// Stage on the destination filesystem, so replacement is a rename, never an in-place
/// write to a mapped executable. Original permissions survive (including AppImage +x).
fn replace_file(source: &Path, target: &Path, executable: bool) -> Result<(), Report> {
    let parent = target
        .parent()
        .ok_or_else(|| report!("No installation directory"))?;
    let mut staged = tempfile::NamedTempFile::new_in(parent)
        .context("The installation directory is not writable")?;
    std::io::copy(&mut std::fs::File::open(source)?, staged.as_file_mut())?;
    let permissions = std::fs::metadata(target)
        .or_else(|_| std::fs::metadata(source))?
        .permissions();
    #[cfg(unix)]
    let permissions = {
        use std::os::unix::fs::PermissionsExt;
        std::fs::Permissions::from_mode(permissions.mode() | if executable { 0o100 } else { 0 })
    };
    #[cfg(not(unix))]
    let _ = executable;
    staged.as_file().set_permissions(permissions)?;
    staged.as_file().sync_all()?;
    staged
        .persist(target)
        .map_err(|error| report!("Couldn't replace the installed file: {error}"))?;
    Ok(())
}

#[cfg(target_os = "macos")]
fn install_mac(package: &Path, bundle: &Path) -> Result<(), Report> {
    use std::{ffi::CString, os::unix::ffi::OsStrExt, process::Command};
    let parent = bundle.parent().ok_or_else(|| report!("No app directory"))?;
    let staged = tempfile::Builder::new()
        .prefix(".apparition-update-")
        .tempdir_in(parent)
        .context("Move Apparition to a writable Applications folder before updating")?;
    let status = Command::new("/usr/bin/ditto")
        .args(["-x", "-k"])
        .arg(package)
        .arg(staged.path())
        .status()?;
    if !status.success() {
        bail!("Couldn't unpack the signed macOS update");
    }
    let replacement = staged.path().join("Apparition.app");
    if !replacement.join("Contents/MacOS/Apparition").is_file() {
        bail!("The update has no Apparition.app");
    }
    // Ad-hoc signing is intentional. Publisher identity comes from the SSHSIG, but the
    // bundle's seal must still be valid for macOS (and its entitled nested helper).
    if !Command::new("/usr/bin/codesign")
        .args(["--verify", "--deep", "--strict"])
        .arg(&replacement)
        .status()?
        .success()
    {
        bail!("The updated app's code-signing seal is invalid");
    }
    let from = CString::new(replacement.as_os_str().as_bytes())?;
    let to = CString::new(bundle.as_os_str().as_bytes())?;
    if unsafe { libc::renamex_np(from.as_ptr(), to.as_ptr(), libc::RENAME_SWAP) } != 0 {
        Err(std::io::Error::last_os_error()).context("Couldn't exchange the app bundles")?;
    }
    // The old bundle is now in the staging directory; never re-sign the replacement or
    // its anisette helper, whose special entitlements must remain intact.
    Ok(())
}

#[cfg(not(target_os = "macos"))]
fn install_mac(_: &Path, _: &Path) -> Result<(), Report> {
    bail!("Not running on macOS")
}

#[cfg(windows)]
fn install_windows(package: &Path, version: &str) -> Result<Finish, Report> {
    use base64::prelude::*;
    use serde_json::json;
    use sha2::{Digest, Sha256};
    use std::{
        io::Read,
        os::windows::process::CommandExt,
        process::{Command, Stdio},
    };
    let stage = package
        .parent()
        .ok_or_else(|| report!("No staging directory"))?;
    let unpacked = stage.join("unpacked");
    std::fs::create_dir(&unpacked)?;
    let mut zip = zip::ZipArchive::new(std::fs::File::open(package)?)?;
    // PowerShell 5's filesystem provider cannot Join-Path a verbatim \\?\ path.
    let current = dunce::simplified(&tauri::utils::platform::current_exe()?).to_path_buf();
    let parent = current
        .parent()
        .ok_or_else(|| report!("No installation directory"))?;
    let app_name = current.file_name().unwrap().to_string_lossy();
    if app_name.eq_ignore_ascii_case("apparition-cli.exe")
        || app_name.eq_ignore_ascii_case("WebView2Loader.dll")
    {
        bail!("Rename the desktop executable to Apparition.exe before updating");
    }
    let mut files = Vec::new();
    // Extract only the expected files, not paths supplied by the archive. The release builds
    // (MSVC) link the WebView2 loader in: the ARM64 zip has no WebView2Loader.dll, and the x64 one
    // carries it only for the updaters of 0.4.x copies (mingw builds), which require it.
    for name in ["WebView2Loader.dll", "apparition-cli.exe", "Apparition.exe"] {
        let mut entry = match zip.by_name(name) {
            Err(zip::result::ZipError::FileNotFound) if name == "WebView2Loader.dll" => continue,
            entry => entry?,
        };
        let mut file = std::fs::File::create(unpacked.join(name))?;
        std::io::copy(&mut entry, &mut file)?;
        file.sync_all()?;
        let mut hash = Sha256::new();
        let mut file = std::fs::File::open(unpacked.join(name))?;
        let mut buffer = [0; 65536];
        loop {
            let n = file.read(&mut buffer)?;
            if n == 0 {
                break;
            }
            hash.update(&buffer[..n]);
        }
        files.push(json!({ "source": name, "target": if name == "Apparition.exe" { app_name.as_ref() } else { name },
            "sha256": format!("{:x}", hash.finalize()) }));
    }
    let result = windows_result_path();
    std::fs::create_dir_all(result.parent().unwrap())?;
    let _ = take_windows_result();
    #[cfg(test)]
    let arguments = "/c exit 0";
    #[cfg(not(test))]
    let arguments = if std::env::args().any(|arg| arg == companion::HIDDEN) {
        companion::HIDDEN
    } else {
        ""
    };
    let plan = json!({ "pid": std::process::id(), "directory": parent, "executable": current, "arguments": arguments,
        "version": version, "files": files, "result": result });
    let plan = serde_json::to_vec(&plan)?;
    std::fs::write(stage.join("plan.json"), &plan)?;
    // A copy set up for everyone sits where only an administrator may write, and its service
    // has to be stopped while its file is replaced: the helper then runs as an administrator,
    // which Windows asks the person to approve.
    #[cfg(test)]
    let elevated = false;
    #[cfg(not(test))]
    let elevated = windows_needs_administrator(parent);
    let powershell = PathBuf::from(
        std::env::var_os("SystemRoot").ok_or_else(|| report!("SystemRoot is missing"))?,
    )
    .join("System32/WindowsPowerShell/v1.0/powershell.exe");
    // An encoded command, not a .ps1 file: a Group Policy execution policy (AllSigned,
    // Restricted) governs script files and overrides -ExecutionPolicy Bypass, but not this.
    let stage_text = stage
        .to_str()
        .ok_or_else(|| report!("The staging path isn't valid Unicode"))?;
    // Tests reproduce an AppLocker/WDAC lockdown in the helper's own session; Windows 11
    // ignores the old __PSLockdownPolicy switch.
    #[cfg(test)]
    let lockdown = if std::env::var_os("APPARITION_TEST_CONSTRAINED").is_some() {
        "$ExecutionContext.SessionState.LanguageMode = 'ConstrainedLanguage'\n"
    } else {
        ""
    };
    #[cfg(not(test))]
    let lockdown = "";
    let helper = include_str!("update-windows.ps1");
    let stage_quoted = stage_text.replace('\'', "''");
    let command = if elevated {
        // The helper's text is too long to pass through the approval twice over, so the
        // elevated PowerShell reads it from the staging folder, and runs it only if it is still
        // this text; the helper checks the plan the same way.
        let digest = |bytes: &[u8]| format!("{:x}", Sha256::digest(bytes));
        std::fs::write(stage.join("helper.ps1"), helper)?;
        include_str!("update-windows-elevate.ps1")
            .replace("{STAGE}", &stage_quoted)
            .replace("{HELPER}", &digest(helper.as_bytes()))
            .replace("{PLAN}", &digest(&plan))
    } else {
        format!("{lockdown}& {{\n{helper}\n}} -Stage '{stage_quoted}'")
    };
    let encoded = BASE64_STANDARD.encode(
        command
            .encode_utf16()
            .flat_map(u16::to_le_bytes)
            .collect::<Vec<u8>>(),
    );
    let errors = std::fs::File::create(stage.join("errors.txt"))?;
    let mut child = match Command::new(powershell)
        .env_remove("PSModulePath")
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-ExecutionPolicy",
            "Bypass",
            "-EncodedCommand",
        ])
        .arg(encoded)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(errors)
        .creation_flags(0x08000000) // CREATE_NO_WINDOW
        .spawn()
    {
        Ok(child) => child,
        Err(error) => bail!(
            "{WINDOWS_BLOCKED}: Windows wouldn't start PowerShell ({error}). {WINDOWS_MANUAL}"
        ),
    };
    // A minute, or with Windows' question to answer first, the two it waits and a little more.
    for _ in 0..if elevated { 1500 } else { 600 } {
        if stage.join("ready").exists() {
            std::fs::write(stage.join("go"), b"go")?;
            return Ok(Finish::ExitForHelper);
        }
        if child.try_wait()?.is_some() {
            let result = take_windows_result();
            let reason = result
                .as_ref()
                .and_then(|v| v["error"].as_str())
                .map(str::to_string)
                .or_else(|| {
                    std::fs::read_to_string(stage.join("errors.txt"))
                        .ok()
                        .map(|text| text.trim().lines().take(3).collect::<Vec<_>>().join(" "))
                        .filter(|text| !text.is_empty())
                })
                .unwrap_or_else(|| "PowerShell exited without saying why".into());
            if result.as_ref().is_some_and(|v| v["blocked"] == true) {
                bail!("{WINDOWS_BLOCKED}: {reason} {WINDOWS_MANUAL}");
            }
            bail!("The Windows updater couldn't prepare the installation: {reason}");
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    child.kill()?;
    let _ = child.wait();
    bail!("The Windows updater did not become ready; no files were replaced")
}

/// Whether replacing this copy's files takes an administrator: its folder can't be written to
/// (Program Files, where setup puts a copy for everyone), or the background service runs from
/// it and holds its file.
#[cfg(all(windows, not(test)))]
fn windows_needs_administrator(folder: &Path) -> bool {
    let probe = folder.join(format!(".apparition-update-probe-{}", std::process::id()));
    let writable = std::fs::File::create(&probe).is_ok();
    let _ = std::fs::remove_file(&probe);
    let service = windows_registry::LOCAL_MACHINE
        .open(r"SYSTEM\CurrentControlSet\Services\Apparition")
        .and_then(|key| key.get_string("ImagePath"))
        .is_ok_and(|command| folder.to_str().is_some_and(|folder| command.to_lowercase().contains(&format!("{}\\", folder.to_lowercase()))));
    !writable || service
}

/// Starts the message of a failure no retry fixes, so the banner offers the download instead.
const WINDOWS_BLOCKED: &str = "This computer's policy blocks the updater";
#[cfg(windows)]
const WINDOWS_MANUAL: &str = "Download the update instead, and replace Apparition.exe, apparition-cli.exe and WebView2Loader.dll with the new ones.";

#[cfg(windows)]
fn windows_result_path() -> PathBuf {
    #[cfg(test)]
    if let Some(path) = std::env::var_os("APPARITION_TEST_UPDATE_RESULT") {
        return PathBuf::from(path);
    }
    api::DeviceStore::default()
        .dir
        .join("desktop-update-result.json")
}

#[cfg(windows)]
fn take_windows_result() -> Option<serde_json::Value> {
    let path = windows_result_path();
    let bytes = std::fs::read(&path).ok()?;
    // Windows PowerShell 5 writes a UTF-8 BOM.
    let result =
        serde_json::from_slice(bytes.strip_prefix(&[0xef, 0xbb, 0xbf]).unwrap_or(&bytes)).ok();
    let _ = std::fs::remove_file(path);
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_replacement_is_complete_and_preserves_permissions() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("download");
        let target = dir.path().join("Apparition.AppImage");
        std::fs::write(&source, b"verified new image").unwrap();
        std::fs::write(&target, b"old image").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o750)).unwrap();
        }
        replace_file(&source, &target, true).unwrap();
        assert_eq!(std::fs::read(&target).unwrap(), b"verified new image");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(&target).unwrap().permissions().mode() & 0o777,
                0o750
            );
        }
        assert!(replace_file(&dir.path().join("missing"), &target, true).is_err());
        assert_eq!(std::fs::read(&target).unwrap(), b"verified new image");
    }

    #[cfg(target_os = "linux")]
    #[test]
    #[ignore] // Installs a synthetic package only in the explicitly opted-in container.
    fn deb_updates_through_the_system_installer() {
        use std::process::Command;
        assert_eq!(
            std::env::var("APPARITION_UPDATE_CONTAINER").as_deref(),
            Ok("1")
        );
        assert!(Path::new("/.dockerenv").exists());
        let dir = tempfile::tempdir().unwrap();
        for version in ["1.0.0", "2.0.0"] {
            let root = dir.path().join(version);
            std::fs::create_dir_all(root.join("DEBIAN")).unwrap();
            std::fs::create_dir_all(root.join("usr/share/apparition-update-fixture")).unwrap();
            std::fs::write(root.join("DEBIAN/control"), format!(
                "Package: apparition-update-fixture\nVersion: {version}\nArchitecture: all\nMaintainer: Test <test@example.invalid>\nDescription: Disposable update fixture\n"
            )).unwrap();
            std::fs::write(
                root.join("usr/share/apparition-update-fixture/version"),
                version,
            )
            .unwrap();
            let package = dir.path().join(format!("{version}.deb"));
            assert!(
                Command::new("/usr/bin/dpkg-deb")
                    .arg("--build")
                    .arg(&root)
                    .arg(&package)
                    .status()
                    .unwrap()
                    .success()
            );
            install(&Installation::Deb, &package, version).unwrap();
            assert_eq!(
                std::fs::read_to_string("/usr/share/apparition-update-fixture/version").unwrap(),
                version
            );
        }
        let broken = dir.path().join("broken.deb");
        std::fs::write(&broken, b"not a Debian package").unwrap();
        assert!(install(&Installation::Deb, &broken, "3.0.0").is_err());
        assert_eq!(
            std::fs::read_to_string("/usr/share/apparition-update-fixture/version").unwrap(),
            "2.0.0"
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn mac_update_replaces_the_whole_sealed_bundle_and_rejects_a_broken_seal() {
        use std::process::Command;
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("source");
        let bundle = source.join("Apparition.app");
        let contents = bundle.join("Contents");
        std::fs::create_dir_all(contents.join("MacOS")).unwrap();
        std::fs::create_dir_all(contents.join("Resources")).unwrap();
        std::fs::copy("/usr/bin/true", contents.join("MacOS/Apparition")).unwrap();
        std::fs::write(
            contents.join("Info.plist"),
            br#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><dict>
<key>CFBundleExecutable</key><string>Apparition</string>
<key>CFBundleIdentifier</key><string>com.illixion.apparition.update-fixture</string>
<key>CFBundlePackageType</key><string>APPL</string>
</dict></plist>"#,
        )
        .unwrap();
        std::fs::write(contents.join("Resources/version"), b"new").unwrap();
        assert!(
            Command::new("/usr/bin/codesign")
                .args(["--force", "--sign", "-"])
                .arg(&bundle)
                .status()
                .unwrap()
                .success()
        );
        let installed = dir.path().join("Apparition.app");
        std::fs::create_dir_all(&installed).unwrap();
        std::fs::write(installed.join("obsolete"), b"old resource").unwrap();
        let archive = dir.path().join("release.zip");
        let zip = || {
            let _ = std::fs::remove_file(&archive);
            assert!(
                Command::new("/usr/bin/ditto")
                    .args(["-c", "-k", "--keepParent"])
                    .arg(&bundle)
                    .arg(&archive)
                    .status()
                    .unwrap()
                    .success()
            );
        };
        zip();
        install_mac(&archive, &installed).unwrap();
        assert!(!installed.join("obsolete").exists());
        assert_eq!(
            std::fs::read(installed.join("Contents/Resources/version")).unwrap(),
            b"new"
        );
        assert!(
            Command::new(installed.join("Contents/MacOS/Apparition"))
                .status()
                .unwrap()
                .success()
        );
        std::fs::write(contents.join("Resources/version"), b"tampered").unwrap();
        zip();
        assert!(install_mac(&archive, &installed).is_err());
        assert_eq!(
            std::fs::read(installed.join("Contents/Resources/version")).unwrap(),
            b"new"
        );
    }

    #[cfg(windows)]
    #[test]
    #[ignore] // Invoked only by the parent fixture below, in a disposable copy.
    fn windows_replacement_child() {
        install_windows(
            Path::new(&std::env::var_os("APPARITION_TEST_UPDATE").unwrap()),
            "1.0.0",
        )
        .unwrap();
    }

    #[cfg(windows)]
    #[test]
    #[ignore] // Invoked only by the parent test below, with PowerShell locked down.
    fn windows_blocked_child() {
        let Err(error) = install_windows(
            Path::new(&std::env::var_os("APPARITION_TEST_UPDATE").unwrap()),
            "1.0.0",
        ) else {
            panic!("the updater ran under Constrained Language mode");
        };
        let error = error.to_string();
        assert!(error.contains(WINDOWS_BLOCKED), "{error}");
    }

    #[cfg(windows)]
    #[test]
    fn windows_reports_constrained_language_mode_as_blocked_by_policy() {
        use std::io::Write;
        let download = tempfile::tempdir().unwrap();
        let archive = download.path().join("update.zip");
        let mut zip = zip::ZipWriter::new(std::fs::File::create(&archive).unwrap());
        for name in ["Apparition.exe", "apparition-cli.exe", "WebView2Loader.dll"] {
            zip.start_file(name, zip::write::SimpleFileOptions::default())
                .unwrap();
            zip.write_all(b"new").unwrap();
        }
        zip.finish().unwrap();
        let result = download.path().join("result.json");
        // A disposable copy: if the lockdown went unnoticed, the helper would replace it.
        let dir = tempfile::tempdir().unwrap();
        let installed = dir.path().join("Apparition.exe");
        std::fs::copy(std::env::current_exe().unwrap(), &installed).unwrap();
        assert!(
            std::process::Command::new(&installed)
                .args([
                    "--exact",
                    "updater::tests::windows_blocked_child",
                    "--ignored"
                ])
                .env("APPARITION_TEST_CONSTRAINED", "1")
                .env("APPARITION_TEST_UPDATE", &archive)
                .env("APPARITION_TEST_UPDATE_RESULT", &result)
                .status()
                .unwrap()
                .success()
        );
    }

    #[cfg(windows)]
    #[test]
    fn windows_replaces_a_running_executable_and_its_cli() {
        let payload = std::fs::read(
            PathBuf::from(std::env::var_os("SystemRoot").unwrap()).join("System32/cmd.exe"),
        )
        .unwrap();
        windows_update_fixture(&payload, true);
    }

    #[cfg(windows)]
    #[test]
    fn windows_restores_old_files_if_the_updated_app_cannot_launch() {
        windows_update_fixture(b"not a Windows executable", false);
    }

    #[cfg(windows)]
    fn windows_update_fixture(new_exe: &[u8], success: bool) {
        use std::{
            io::Write,
            process::{Command, Stdio},
        };
        let dir = tempfile::tempdir().unwrap();
        let installed = dir.path().join("Apparition.exe");
        let current = std::env::current_exe().unwrap();
        std::fs::copy(&current, &installed).unwrap();
        // Beside a mingw build; an MSVC build (ARM64) links the loader in and has none.
        let loader = [current.parent().unwrap(), current.parent().unwrap().parent().unwrap()]
            .map(|d| d.join("WebView2Loader.dll"))
            .into_iter()
            .find(|p| p.exists());
        if let Some(loader) = &loader {
            std::fs::copy(loader, dir.path().join("WebView2Loader.dll")).unwrap();
        }
        std::fs::write(dir.path().join("apparition-cli.exe"), b"old CLI").unwrap();
        let download = tempfile::tempdir().unwrap();
        let archive = download.path().join("update.zip");
        let mut zip = zip::ZipWriter::new(std::fs::File::create(&archive).unwrap());
        for name in ["Apparition.exe", "apparition-cli.exe"] {
            zip.start_file(name, zip::write::SimpleFileOptions::default())
                .unwrap();
            zip.write_all(new_exe).unwrap();
        }
        if let Some(loader) = &loader {
            zip.start_file(
                "WebView2Loader.dll",
                zip::write::SimpleFileOptions::default(),
            )
            .unwrap();
            zip.write_all(&std::fs::read(loader).unwrap()).unwrap();
        }
        zip.finish().unwrap();
        assert!(
            Command::new(&installed)
                .args([
                    "--exact",
                    "updater::tests::windows_replacement_child",
                    "--ignored"
                ])
                .env("APPARITION_TEST_UPDATE", &archive)
                .env(
                    "APPARITION_TEST_UPDATE_RESULT",
                    dir.path().join("result.json")
                )
                .status()
                .unwrap()
                .success()
        );
        for _ in 0..300 {
            if !download.path().exists() {
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        assert!(!download.path().exists(), "Windows helper did not finish");
        if success {
            assert_eq!(std::fs::read(&installed).unwrap(), new_exe);
            assert_eq!(
                std::fs::read(dir.path().join("apparition-cli.exe")).unwrap(),
                new_exe
            );
            assert!(
                Command::new(&installed)
                    .args(["/c", "exit", "0"])
                    .status()
                    .unwrap()
                    .success()
            );
        } else {
            assert_eq!(
                std::fs::read(&installed).unwrap(),
                std::fs::read(&current).unwrap()
            );
            assert_eq!(
                std::fs::read(dir.path().join("apparition-cli.exe")).unwrap(),
                b"old CLI"
            );
            assert!(
                Command::new(&installed)
                    .arg("--list")
                    .stdout(Stdio::null())
                    .status()
                    .unwrap()
                    .success()
            );
        }
        // The helper waits for the copied test process, not an arbitrary sleep or PID.
        for _ in 0..300 {
            if !std::fs::read_dir(dir.path())
                .unwrap()
                .filter_map(Result::ok)
                .any(|entry| {
                    entry
                        .file_name()
                        .to_string_lossy()
                        .starts_with(".apparition-update-")
                })
            {
                assert_eq!(dir.path().join("result.json").exists(), !success);
                return;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        panic!("Windows left a locked-executable cleanup helper behind");
    }

    /// The release rehearsal: this build's own update config and code, against the real published
    /// release, as an older copy would see it. It finds the newest release through
    /// apps.illixion.com (privately) or GitHub, checks its signature, downloads and hash-checks
    /// this platform's file, and on macOS swaps it into a scratch Apparition.app with the real
    /// installer. Needs the network:
    ///
    ///   cargo test -p apparition-desktop live_release -- --ignored --nocapture
    ///   APPARITION_LIVE_FROM=0.4.4 APPARITION_LIVE_EXPECT=0.4.5 cargo test ...   # pin both ends
    ///
    /// Run it before a release (the published one must still be found), and after publishing
    /// (with APPARITION_LIVE_EXPECT set to the new version) to see what every installed copy sees.
    #[test]
    #[ignore = "needs the network and a published release"]
    fn live_release_rehearsal() {
        let from = std::env::var("APPARITION_LIVE_FROM").unwrap_or_else(|_| "0.0.1".into());
        let pattern = format!(
            "Apparition-Installer-{{version}}-{}.{}",
            installer_platform(),
            if cfg!(target_os = "linux") { "AppImage" } else { "zip" }
        );
        tauri::async_runtime::block_on(async {
            let config = update_config();
            let update = signed_update::check(&config, &from, &pattern)
                .await
                .expect("a signed release list from some source")
                .unwrap_or_else(|| panic!("no release newer than {from} with {pattern}"));
            eprintln!("found {} ({}), signed by {}", update.version, update.name, update.signer);
            if let Ok(expect) = std::env::var("APPARITION_LIVE_EXPECT") {
                assert_eq!(update.version, expect, "the newest published release");
            }
            assert!(
                signed_update::check(&config, &update.version, &pattern).await.unwrap().is_none(),
                "the newest release is offered to itself"
            );
            let dir = tempfile::tempdir().unwrap();
            let package = update.download(dir.path(), |_| {}).await.expect("a download that hashes as signed");
            eprintln!("downloaded {} ({} bytes)", package.display(), std::fs::metadata(&package).unwrap().len());
            #[cfg(target_os = "macos")]
            {
                let installed = dir.path().join("Apps/Apparition.app");
                std::fs::create_dir_all(installed.join("Contents")).unwrap();
                std::fs::write(installed.join("Contents/old"), b"the copy being replaced").unwrap();
                install_mac(&package, &installed).expect("the macOS swap");
                assert!(!installed.join("Contents/old").exists());
                let info = std::fs::read_to_string(installed.join("Contents/Info.plist")).unwrap();
                assert!(info.contains(&format!("<string>{}</string>", update.version)), "Info.plist names {}", update.version);
                assert!(
                    std::process::Command::new("/usr/bin/codesign")
                        .args(["--verify", "--deep", "--strict"])
                        .arg(&installed)
                        .status()
                        .unwrap()
                        .success(),
                    "the installed bundle's seal"
                );
                eprintln!("installed into {}", installed.display());
            }
        });
    }
}
