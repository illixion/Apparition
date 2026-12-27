//! `apparition build`: `build-and-sign` in Rust. It builds the repo it runs in with `xcodebuild`,
//! gives a DebugTrace app its trace key and debug-server token, signs it with the core's signer
//! (the conf's .p12 and profiles, never the login keychain), keeps it in the build store with its
//! dSYMs and installs and launches it through Apparition's own pairing, never `devicectl`. Same
//! confs, flags, `build/` layout and report as the script, so the Store and agents can call
//! either. No Node, Python or Homebrew bash: the confs are read by the system's `/bin/bash`.
//!
//! `--sign-dylib F...` signs loose Mach-O files with the conf's certificate, which is how `inject`
//! signs a live patch (`DEBUGTRACE_BAS="apparition build"`).
//!
//! A Mac app (`PLATFORM=macOS`) is built, signed with its target's .entitlements and kept as
//! `build/<Name>-macOS.app`, as `build-and-sign` does; it is never installed or launched.
//!
//! Package macros need `TRUSTED_MACROS` (see `macros`).
//!
//! Not here yet (`build-and-sign` still does them): `--distribution`, and the conf keys
//! `EXTRA_ENTITLEMENTS_PLIST` and `ASSOCIATED_DOMAINS`, which no repo sets.

mod bundle;
mod conf;
mod keep;
mod launch;
mod macros;
mod parallel;
mod provenance;
mod reuse;

use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::Duration,
};

use apparition_core::api::{self, Platform};
use conf::Conf;

const USAGE: &str = "\
apparition build: build, sign, keep and install the app of the repo you're in (build-and-sign's flags)

  apparition build [--debug] [--no-deploy] [--unsigned] [--sign-only] [--ipa FILE] [--profile FILE]
                   [--platform P | --platforms A,B,...] [--device NAME] [--via auto|apparition|devicectl] [--set KEY=VALUE]...
                   [--omit-watch] [--strip-extensions] [--run] [--rebuild] [--exact] [--log] [--log-all]
                   [--mcp | --no-mcp] [--jit] [--inject] [--inject-backend dynamic|apparition]
  apparition build --sign-dylib FILE...     sign Mach-O files with the conf's certificate (a live patch)
  apparition build --plan [--platform P]    print what the conf resolves to, as JSON (for a Store)

Reads ~/.config/build-signing/global.conf and the repo's (scripts/)build-signing.conf. Signs with
the conf's .p12 and profile, keeps the build (and its dSYMs) in the build store, installs it over
Apparition's own pairing with the device, and with --run, launches it. TRUSTED_MACROS in the conf
approves package macros, as (\"package@<full git revision>\" ...). By default, Xcode's
tunnel (devicectl) takes over if Apparition's route fails. --via selects the route for install
and ordinary launch. --log streams the console to build/device-console.log, --mcp makes the
launch a debug session for the `apps` tools (MCP_DEFAULT=on makes every --run one), and --jit
serves the app's JIT requests through Apparition's own pairing.

--platforms builds each listed platform at the same time (each with its own DerivedData, work folder and lock,
at lower CPU priority, so the Mac stays usable), prints every line prefixed with its platform and ends with a
summary. It can't be combined with --run, --log, --mcp, --jit, --inject or --device (those are one app on one
device). Every build is kept, and the next one with the same sources reuses it.

A --run of the same sources, flags and device as the last install (build/<platform>/last-deploy.json) that is still
on the device skips the build, signing and install and only launches it; --rebuild does them anyway.
";

pub(crate) fn home() -> PathBuf {
    std::env::home_dir().unwrap_or_default()
}

pub(crate) fn tilde(path: PathBuf) -> String {
    match path.strip_prefix(home()) {
        Ok(rest) if !home().as_os_str().is_empty() => format!("~/{}", rest.display()),
        _ => path.display().to_string(),
    }
}

pub(crate) fn random_bytes(count: usize) -> Vec<u8> {
    let mut bytes = vec![0u8; count];
    ring::rand::SecureRandom::fill(&ring::rand::SystemRandom::new(), &mut bytes).expect("the system's random source");
    bytes
}

pub(crate) fn random_hex(count: usize) -> String {
    random_bytes(count).iter().map(|b| format!("{b:02x}")).collect()
}

pub(crate) fn hex_sha256(bytes: &[u8]) -> String {
    ring::digest::digest(&ring::digest::SHA256, bytes).as_ref().iter().map(|b| format!("{b:02x}")).collect()
}

/// A file's SHA-256 (hex) and size.
pub(crate) fn file_digest(path: &Path) -> Result<(String, u64), String> {
    let mut file = fs::File::open(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let mut hash = ring::digest::Context::new(&ring::digest::SHA256);
    let mut buffer = vec![0u8; 1 << 20];
    let mut bytes = 0u64;
    loop {
        let count = std::io::Read::read(&mut file, &mut buffer).map_err(|e| e.to_string())?;
        if count == 0 { break }
        hash.update(&buffer[..count]);
        bytes += count as u64;
    }
    Ok((hash.finish().as_ref().iter().map(|b| format!("{b:02x}")).collect(), bytes))
}

/// A new file only this user can read.
pub(crate) fn private_file(path: &Path) -> Result<fs::File, String> {
    let mut options = fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    options.open(path).map_err(|e| format!("{}: {e}", path.display()))
}

pub(crate) struct Now {
    /// 2026-11-04T12:00:00Z
    pub seconds: String,
    /// 2026-11-04T12:00:00.000Z, as JavaScript's toISOString.
    pub millis: String,
    /// 2026-11-04T12:00:00+00:00, as Python's isoformat.
    pub offset: String,
}

pub(crate) fn utc_now() -> Now {
    let since = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default();
    let (days, rest) = ((since.as_secs() / 86_400) as i64, since.as_secs() % 86_400);
    // Howard Hinnant's civil_from_days.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    let base = format!("{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}", rest / 3600, rest % 3600 / 60, rest % 60);
    Now { seconds: format!("{base}Z"), millis: format!("{base}.{:03}Z", since.subsec_millis()), offset: format!("{base}+00:00") }
}

/// A uuid4 as 32 hex digits, as `build-and-sign` names builds.
fn new_build_id() -> String {
    let mut bytes = random_bytes(16);
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Lines that are always noise in Xcode's output, never the error.
fn is_noise(line: &str) -> bool {
    if ["DTDKRemoteDeviceConnection", "notification_proxy", "MobileDeviceErrorDomain", "dtdevicekit.stacktrace"].iter().any(|n| line.contains(n)) {
        return true;
    }
    let trimmed = line.trim_start();
    let digits = trimmed.chars().take_while(char::is_ascii_digit).count();
    if digits == 0 { return false }
    let rest = trimmed[digits..].trim_start();
    rest.len() < trimmed.len() - digits
        && (rest.starts_with("DT") && rest[2..].starts_with(|c: char| c.is_ascii_alphabetic())
            || ["libdispatch", "DVTFoundation", "IDEDevice", "Xcode3Core", "IDEFoundation"].iter().any(|p| rest.starts_with(p)))
}

/// The error lines of a failed build's log, as `build-and-sign` prints them.
fn log_excerpt(log: &Path) -> Option<String> {
    let text = String::from_utf8_lossy(&fs::read(log).ok()?).into_owned();
    let lines: Vec<&str> = text.lines().filter(|l| {
        let lower = l.to_lowercase();
        (lower.contains("error:") || lower.contains("build failed") || lower.contains("failed with exit code")) && !is_noise(l)
    }).collect();
    (!lines.is_empty()).then(|| lines[lines.len().saturating_sub(25)..].join("\n"))
}

/// How the signed app gets onto the device.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Via {
    /// Apparition's own pairing, and Xcode's tunnel (`devicectl`) if that can't reach the device.
    Auto,
    /// Apparition's own pairing only.
    Apparition,
    /// Xcode's tunnel only: `xcrun devicectl device install app`.
    Devicectl,
}

impl Via {
    fn parse(text: &str) -> Result<Via, String> {
        match text.trim().to_ascii_lowercase().as_str() {
            "auto" | "" => Ok(Via::Auto),
            "apparition" => Ok(Via::Apparition),
            "devicectl" | "xcode" | "tunnel" => Ok(Via::Devicectl),
            other => Err(format!("--via is auto, apparition or devicectl, not {other}")),
        }
    }
}

/// Whether an install failed because the device couldn't be reached or the connection broke, as opposed to the
/// device refusing the app (a signing or profile problem, which another route would only repeat).
fn is_transport_error(message: &str) -> bool {
    let lower = message.to_ascii_lowercase();
    ["socket", "didn't answer", "timed out", "tunnel", "connection", "unreachable", "broken pipe"].iter().any(|word| lower.contains(word))
}

/// Apparition's tunnel to `device`, pairing an iPhone or iPad again first when it turned this
/// computer's pairing down ([`api::DeviceStore::connect_healing`]). A headset or Apple TV wants
/// a PIN a build has nobody to ask: it's told to run `apparition pair`, and Xcode's tunnel
/// takes over.
async fn connect_or_repair(device: &api::PairedDevice) -> Result<api::Tunnel, String> {
    let waiting = |what: &str| {
        println!("    {what}");
        let _ = std::io::stdout().flush();
    };
    crate::store().connect_healing(device, String::new, &waiting).await.map_err(|error| {
        let mut text = api::describe(&error);
        if api::is_pairing_rejected(&error) && device.platform() != Platform::IOS {
            text.push_str(" Run `apparition pair` with its pairing screen open.");
        }
        format!("{} didn't answer: {text}", device.name)
    })
}

/// Installs `ipa` on the device with `xcrun devicectl device install app`, Xcode's own route.
fn install_with_devicectl(udid: &str, ipa: &Path) -> Result<(), String> {
    let output = std::process::Command::new("/usr/bin/xcrun")
        .args(["devicectl", "device", "install", "app", "--device", udid])
        .arg(ipa)
        .output()
        .map_err(|e| format!("Couldn't run xcrun devicectl: {e}"))?;
    if output.status.success() {
        return Ok(());
    }
    let text = String::from_utf8_lossy(&output.stderr);
    let text = if text.trim().is_empty() { String::from_utf8_lossy(&output.stdout) } else { text };
    Err(format!("devicectl couldn't install it either:\n    {}", text.trim().lines().rev().take(6).collect::<Vec<_>>().into_iter().rev().collect::<Vec<_>>().join("\n    ")))
}

/// A device to sign for and deploy to: either paired with Apparition, or known only to Xcode's
/// `devicectl` (such as an Apple Watch, which Apparition does not pair with directly).
struct TargetDevice {
    name: String,
    udid: String,
    platform: Platform,
    paired: Option<api::PairedDevice>,
}

fn parse_devicectl_device(json: &[u8], wanted: &str, fallback_platform: &str) -> Result<TargetDevice, String> {
    let value: serde_json::Value = serde_json::from_slice(json).map_err(|e| format!("Couldn't parse devicectl device list: {e}"))?;
    let devices = value["result"]["devices"].as_array().ok_or("devicectl returned no device list")?;
    let found = devices.iter().find(|d| {
        if d["hardwareProperties"]["reality"].as_str() != Some("physical") {
            return false;
        }
        let name = d["deviceProperties"]["name"].as_str().unwrap_or("");
        let udid = d["hardwareProperties"]["udid"].as_str().unwrap_or("");
        let id = d["identifier"].as_str().unwrap_or("");
        name.eq_ignore_ascii_case(wanted) || udid.eq_ignore_ascii_case(wanted) || id.eq_ignore_ascii_case(wanted)
    });
    let Some(device) = found else {
        return Err(format!("No physical device named '{wanted}' in Xcode's devicectl list (`xcrun devicectl list devices`)"));
    };
    let name = device["deviceProperties"]["name"].as_str().unwrap_or(wanted).to_string();
    let udid = device["hardwareProperties"]["udid"].as_str()
        .or_else(|| device["identifier"].as_str())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| format!("devicectl reported '{name}' with no UDID"))?
        .to_string();
    let platform = device["hardwareProperties"]["platform"].as_str()
        .and_then(core_platform)
        .or_else(|| core_platform(fallback_platform))
        .unwrap_or(Platform::IOS);
    Ok(TargetDevice { name, udid, platform, paired: None })
}

/// Resolves a physical device from Xcode's `devicectl` device list by name or UDID.
fn find_devicectl_device(wanted: &str, fallback_platform: &str) -> Result<TargetDevice, String> {
    let path = std::env::temp_dir().join(format!("apparition-devicectl-{}-{}.json", std::process::id(), random_hex(4)));
    let output = std::process::Command::new("/usr/bin/xcrun")
        .args(["devicectl", "list", "devices", "--json-output"])
        .arg(&path)
        .output()
        .map_err(|e| format!("Couldn't run xcrun devicectl: {e}"))?;
    let bytes = fs::read(&path);
    let _ = fs::remove_file(&path);
    if !output.status.success() {
        let text = String::from_utf8_lossy(&output.stderr);
        return Err(format!("xcrun devicectl list devices failed: {}", text.trim()));
    }
    let bytes = bytes.map_err(|e| format!("Couldn't read devicectl output: {e}"))?;
    parse_devicectl_device(&bytes, wanted, fallback_platform)
}

#[derive(Default, Debug)]
struct Options {
    config: &'static str,
    sign_only: bool,
    no_deploy: bool,
    unsigned: bool,
    /// `--omit-watch`: remove any bundled `Watch/` app before signing.
    omit_watch: bool,
    /// `--strip-extensions`: remove app extensions and bundled watch apps that no imported profile covers.
    strip_extensions: bool,
    run: bool,
    /// `--rebuild`: build, sign and install even when the build kept for this checkout is already on the device.
    rebuild: bool,
    /// `--exact`: only a kept build of these very commits will do, not one of the same code.
    exact: bool,
    log: bool,
    log_all: bool,
    jit: bool,
    mcp: Option<bool>,
    inject: bool,
    inject_backend: Option<String>,
    platform: Option<String>,
    device: Option<String>,
    /// `--via`: how the signed app reaches the device (the conf's `APPARITION_INSTALL_VIA`, else `auto`).
    via: Option<Via>,
    settings: Vec<String>,
    ipa: Option<PathBuf>,
    profile: Option<PathBuf>,
    /// `--sign-dylib F...`: sign these Mach-O files and stop.
    sign_dylibs: Vec<PathBuf>,
    /// `--plan`: print what the conf resolves to for this platform, as JSON, and stop.
    plan: bool,
    /// `--platforms A,B,...`: build each of these at the same time (see `run_parallel`).
    platforms: Vec<String>,
}

fn parse(args: &[String]) -> Result<Option<Options>, String> {
    let mut o = Options { config: "Release", ..Options::default() };
    let mut args = args.iter();
    let value = |args: &mut std::slice::Iter<String>, flag: &str| args.next().cloned().ok_or_else(|| format!("{flag} needs a value"));
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "-h" | "--help" => return Ok(None),
            "--debug" => o.config = "Debug",
            "--sign-only" => o.sign_only = true,
            "--no-deploy" => o.no_deploy = true,
            "--unsigned" => { o.unsigned = true; o.no_deploy = true; }
            "--omit-watch" => o.omit_watch = true,
            "--strip-extensions" => o.strip_extensions = true,
            "--run" => o.run = true,
            "--rebuild" => o.rebuild = true,
            "--exact" => o.exact = true,
            "--log" => { o.run = true; o.log = true; }
            "--log-all" => { o.run = true; o.log = true; o.log_all = true; }
            "--jit" => { o.run = true; o.jit = true; }
            "--mcp" => o.mcp = Some(true),
            "--no-mcp" => o.mcp = Some(false),
            "--inject" => o.inject = true,
            "--plan" => o.plan = true,
            "--inject-backend" => { o.inject_backend = Some(value(&mut args, arg)?); o.inject = true; }
            "--platforms" => {
                o.platforms = value(&mut args, arg)?.split(',').map(|p| p.trim()).filter(|p| !p.is_empty()).map(canonical_platform).collect();
                if o.platforms.is_empty() { return Err("--platforms needs a comma-separated list, e.g. visionOS,iOS,tvOS,macOS".into()) }
            }
            "--platform" => o.platform = Some(canonical_platform(&value(&mut args, arg)?)),
            "--device" => o.device = Some(value(&mut args, arg)?),
            "--via" => o.via = Some(Via::parse(&value(&mut args, arg)?)?),
            "--set" => o.settings.push(value(&mut args, arg)?),
            "--ipa" => { o.ipa = Some(PathBuf::from(value(&mut args, arg)?)); o.sign_only = true; }
            "--profile" => o.profile = Some(PathBuf::from(value(&mut args, arg)?)),
            "--distribution" => return Err("--distribution isn't supported by `apparition build`: it signs development builds for your devices".into()),
            // The last option: it takes the files.
            "--sign-dylib" => {
                o.sign_dylibs = args.by_ref().map(PathBuf::from).collect();
                if o.sign_dylibs.is_empty() { return Err("--sign-dylib needs the files to sign".into()) }
            }
            other => return Err(format!("Unknown option: {other}")),
        }
    }
    Ok(Some(o))
}

/// A platform's canonical spelling ("tvos" and "TVOS" are "tvOS"). The repo confs are bash and
/// compare `$PLATFORM` as a string (`[[ "$PLATFORM" == "tvOS" ]]` picks the tvOS-only profile),
/// so a wrong-case `--platform tvos` silently took the default profile and failed to sign for
/// the Apple TV. A name this doesn't know is left as typed.
fn canonical_platform(platform: &str) -> String {
    match platform.trim().to_lowercase().as_str() {
        "ios" => "iOS",
        "ipad" | "ipados" => "iPad",
        "visionos" | "xros" => "visionOS",
        "tvos" => "tvOS",
        "watchos" => "watchOS",
        "macos" | "osx" => "macOS",
        _ => return platform.to_string(),
    }
    .to_string()
}

/// The SDK a platform's build is stamped with (`DTPlatformName`), or None for one this doesn't know.
fn expected_sdk(platform: &str) -> Option<&'static str> {
    match platform.to_lowercase().as_str() {
        "ios" => Some("iphoneos"),
        "visionos" | "xros" => Some("xros"),
        "tvos" => Some("appletvos"),
        "watchos" => Some("watchos"),
        "macos" | "osx" => Some("macosx"),
        _ => None,
    }
}

fn core_platform(platform: &str) -> Option<Platform> {
    match platform.to_lowercase().as_str() {
        "ios" | "watchos" => Some(Platform::IOS),
        "visionos" | "xros" => Some(Platform::VisionOS),
        "tvos" => Some(Platform::TvOS),
        _ => None,
    }
}

/// The checkout's build lock (`build/.build-and-sign.lock`, shared with `build-and-sign`): two
/// builds in one checkout share `build/`, so the second waits. Released on drop.
struct BuildLock(PathBuf);

fn holder_alive(pid: i32) -> bool {
    #[cfg(unix)]
    // SAFETY: signal 0 only checks that the process exists.
    if unsafe { libc::kill(pid, 0) } != 0 { return false }
    #[cfg(not(unix))]
    let _ = pid;
    Command::new("ps").args(["-p", &pid.to_string(), "-o", "command="]).output()
        .map(|o| { let c = String::from_utf8_lossy(&o.stdout); c.contains("build-and-sign") || c.contains("apparition build") })
        .unwrap_or(false)
}

impl BuildLock {
    /// A lock named `name` in `build/`. Builds of one platform queue behind each other (each holds that
    /// platform's own `DerivedData-<platform>` and work folder); builds of different platforms hold different
    /// locks and run side by side. `pre-build` is a short lock around the repo's pre-build hook, which writes
    /// files every platform reads.
    fn acquire(build_dir: &Path, root: &Path, name: &str) -> Result<BuildLock, String> {
        let dir = build_dir.join(format!(".{name}.lock"));
        let mut waited = 0u32;
        loop {
            if fs::create_dir(&dir).is_ok() {
                fs::write(dir.join("pid"), format!("{}\n", std::process::id())).map_err(|e| e.to_string())?;
                if waited > 0 { eprintln!("==> Lock acquired after {waited}s") }
                return Ok(BuildLock(dir));
            }
            let holder = fs::read_to_string(dir.join("pid")).ok().and_then(|p| p.trim().parse::<i32>().ok());
            let stale = match holder {
                Some(pid) => !holder_alive(pid),
                None => fs::metadata(&dir).and_then(|m| m.modified()).ok()
                    .and_then(|t| t.elapsed().ok()).is_some_and(|age| age > Duration::from_secs(60)),
            };
            if stale {
                let aside = build_dir.join(format!(".{name}.lock.stale.{}", std::process::id()));
                if fs::rename(&dir, &aside).is_ok() { let _ = fs::remove_dir_all(&aside); }
                continue;
            }
            let who = holder.map(|p| p.to_string()).unwrap_or_else(|| "?".into());
            if waited == 0 {
                eprintln!("==> Another build (pid {who}) holds {name} in {}; waiting for it", root.display());
            }
            waited += 1;
            if waited > 2400 {
                return Err(format!("gave up waiting for build pid {who} in {}. If it is stuck, stop that pid; a dead holder's lock is cleared automatically.", root.display()));
            }
            std::thread::sleep(Duration::from_secs(1));
        }
    }
}

impl Drop for BuildLock {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// The run's scratch folder, removed when the run ends.
struct WorkDir(PathBuf);

impl WorkDir {
    fn new() -> Result<WorkDir, String> {
        let dir = crate::scratch::tagged_folder("build", &random_hex(8));
        #[allow(unused_mut)]
        let mut builder = fs::DirBuilder::new();
        #[cfg(unix)]
        std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
        builder.create(&dir).map_err(|e| format!("couldn't make a scratch folder: {e}"))?;
        Ok(WorkDir(dir))
    }
}

impl Drop for WorkDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn run_logged(command: &mut Command, log: &fs::File, what: &str) -> Result<(), String> {
    let status = command.stdin(Stdio::null())
        .stdout(log.try_clone().map_err(|e| e.to_string())?)
        .stderr(log.try_clone().map_err(|e| e.to_string())?)
        .status().map_err(|e| format!("couldn't run {what}: {e}"))?;
    if status.success() { Ok(()) } else { Err(format!("{what} failed ({status})")) }
}

/// A copy of `source` at `destination`, cloned on APFS.
fn clone_tree(source: &Path, destination: &Path) -> Result<(), String> {
    let ok = Command::new("/bin/cp").arg("-cR").arg(source).arg(destination).stderr(Stdio::null()).status().is_ok_and(|s| s.success());
    if ok { return Ok(()) }
    let ok = Command::new("/bin/cp").arg("-R").arg(source).arg(destination).status().is_ok_and(|s| s.success());
    if ok { Ok(()) } else { Err(format!("couldn't copy {}", source.display())) }
}

/// `zip -qr <ipa> Payload` in `dir`, replacing `ipa`.
fn zip_payload(dir: &Path, ipa: &Path, log: &fs::File) -> Result<(), String> {
    let _ = fs::remove_file(ipa);
    run_logged(Command::new("/usr/bin/zip").arg("-qr").arg(ipa).arg("Payload").current_dir(dir), log, "zip")
}

/// The first IPA or zip of a repo that ships a prebuilt app (no Xcode project): in the root,
/// `ipa-build/` or `iOS/`, never `build/` (where signed outputs from past runs are).
fn find_static_ipa(root: &Path, build_dir: &Path) -> Option<PathBuf> {
    fn walk(dir: &Path, skip: &Path, out: &mut Vec<PathBuf>) {
        let Ok(entries) = fs::read_dir(dir) else { return };
        for entry in entries.filter_map(Result::ok) {
            let path = entry.path();
            if path.starts_with(skip) { continue }
            let Ok(kind) = entry.file_type() else { continue };
            if kind.is_dir() {
                walk(&path, skip, out);
            } else if kind.is_file() && path.extension().is_some_and(|e| e.eq_ignore_ascii_case("ipa") || e.eq_ignore_ascii_case("zip")) {
                out.push(path);
            }
        }
    }
    for dir in [root.to_path_buf(), root.join("ipa-build"), root.join("iOS")] {
        if !dir.is_dir() { continue }
        let mut found = Vec::new();
        walk(&dir, build_dir, &mut found);
        found.sort();
        if let Some(first) = found.into_iter().next() {
            return Some(first);
        }
    }
    None
}

/// Older and ad-hoc DerivedData trees left directly in `build/`, besides the stable caches and the
/// trees a build is using (`tree_in_use`).
fn prune_legacy_derived_data(build_dir: &Path) {
    prune_derived_data(build_dir, running_commands);
}

fn prune_derived_data(build_dir: &Path, running: impl FnOnce() -> Vec<String>) {
    let Ok(entries) = fs::read_dir(build_dir) else { return };
    let mut running = Some(running);
    let mut commands: Option<Vec<String>> = None;
    for entry in entries.filter_map(Result::ok) {
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().into_owned();
        if !entry.file_type().is_ok_and(|k| k.is_dir()) || name.starts_with("DerivedData-") {
            continue;
        }
        if path.join("Info.plist").is_file() && path.join("Build/Products").is_dir() && path.join("Build/Intermediates.noindex").is_dir() {
            let commands = commands.get_or_insert_with(|| running.take().map(|f| f()).unwrap_or_default());
            if let Some(why) = tree_in_use(&path, commands) {
                println!("==> Keeping DerivedData {} ({why})", path.display());
                continue;
            }
            println!("==> Removing legacy DerivedData cache: {}", path.display());
            let _ = fs::remove_dir_all(&path);
        }
    }
}

/// How long an empty `.in-use` (a plain `touch`) holds its tree.
const IN_USE_LEASE: Duration = Duration::from_secs(6 * 3600);

/// Why the DerivedData tree `tree` is in use by a build outside build-and-sign, which the prune then
/// leaves alone; None when nothing holds it. Agents build variants into `build/<name>` by hand, and
/// the prune deleted one mid-build on 2026-11-28 (another agent's build-and-sign started two minutes
/// into it). Held by:
/// - its dotfile lock, `<tree>/.in-use`: holding a pid, while that process lives (`echo $$ >
///   build/x/.in-use; exec xcodebuild ...`, so a build that dies frees it); empty, for IN_USE_LEASE
///   after it was last written (`touch`, which covers a build and a later test run of it). The builder
///   deletes it with the tree when done.
/// - with no lock, a running process that names the tree on its command line (`-derivedDataPath
///   build/x`, absolute or relative), so a raw build that took none is not deleted under it either.
fn tree_in_use(tree: &Path, running: &[String]) -> Option<String> {
    let lock = tree.join(".in-use");
    if let Ok(meta) = fs::metadata(&lock) {
        let text = fs::read_to_string(&lock).unwrap_or_default();
        match text.trim().parse::<i32>() {
            #[cfg(unix)]
            // SAFETY: signal 0 only checks that the process exists.
            Ok(pid) if pid > 0 && unsafe { libc::kill(pid, 0) } == 0 => return Some(format!("locked by running pid {pid}")),
            #[cfg(not(unix))]
            Ok(pid) if pid > 0 => {}
            Ok(_) => {}
            Err(_) if text.trim().is_empty() => {
                let age = meta.modified().ok().and_then(|t| t.elapsed().ok());
                if age.is_some_and(|a| a < IN_USE_LEASE) {
                    return Some("locked by its .in-use".into());
                }
            }
            Err(_) => {}
        }
    }
    named_by(tree, running).then(|| "a running build names it".into())
}

/// Whether one of the `running` command lines names `tree`: its absolute path, `build/<name>`, or a
/// path ending in `/build/<name>`, as an argument or an option's `=value`.
fn named_by(tree: &Path, running: &[String]) -> bool {
    let Some(name) = tree.file_name().map(|n| n.to_string_lossy().into_owned()) else { return false };
    let absolute = tree.display().to_string();
    let relative = format!("build/{name}");
    let suffix = format!("/{relative}");
    running.iter().any(|line| {
        line.split_whitespace().any(|arg| {
            let arg = arg.rsplit('=').next().unwrap_or(arg).trim_end_matches('/');
            arg == absolute || arg == relative || arg.ends_with(&suffix)
        })
    })
}

/// Every running process's command line (`ps`); empty if it cannot be read.
fn running_commands() -> Vec<String> {
    Command::new("ps").args(["-axww", "-o", "command="]).stdin(Stdio::null()).output()
        .map(|o| String::from_utf8_lossy(&o.stdout).lines().map(str::to_owned).collect())
        .unwrap_or_default()
}

/// What `xcodebuild -showBuildSettings -json` says about `target`'s product.
struct Product {
    app: Option<PathBuf>,
    /// `CODE_SIGN_ENTITLEMENTS`, as written (relative to `project_dir` unless absolute).
    entitlements: Option<String>,
    project_dir: Option<PathBuf>,
}

fn locate_product(xcodebuild: &mut Command, target: &str) -> Option<Product> {
    let output = xcodebuild.stdin(Stdio::null()).stderr(Stdio::null()).output().ok().filter(|o| o.status.success())?;
    let text = String::from_utf8_lossy(&output.stdout);
    let entries: serde_json::Value = serde_json::from_str(&text[text.find('[')?..]).ok()?;
    let entries = entries.as_array()?;
    let chosen = entries.iter().find(|e| e["target"] == target).or(entries.first())?;
    let settings = &chosen["buildSettings"];
    let app = settings["BUILT_PRODUCTS_DIR"].as_str()
        .zip(settings["FULL_PRODUCT_NAME"].as_str().or(settings["WRAPPER_NAME"].as_str()))
        .filter(|(_, name)| name.ends_with(".app"))
        .map(|(dir, name)| Path::new(dir).join(name));
    Some(Product {
        app,
        entitlements: settings["CODE_SIGN_ENTITLEMENTS"].as_str().filter(|e| !e.is_empty()).map(String::from),
        project_dir: settings["PROJECT_DIR"].as_str().filter(|d| !d.is_empty()).map(PathBuf::from),
    })
}

fn first_app(dir: &Path) -> Option<PathBuf> {
    let mut apps: Vec<PathBuf> = fs::read_dir(dir).ok()?.filter_map(Result::ok).map(|e| e.path())
        .filter(|p| p.is_dir() && p.extension().is_some_and(|e| e == "app")).collect();
    apps.sort();
    apps.into_iter().next()
}

/// The plist inside a profile's CMS envelope.
fn profile_plist(profile: &[u8]) -> Option<plist::Dictionary> {
    let text = String::from_utf8_lossy(profile);
    let (start, end) = (text.find("<?xml")?, text.find("</plist>")?);
    plist::Value::from_reader_xml(text.get(start..end + "</plist>".len())?.as_bytes()).ok()?.into_dictionary()
}

/// The UDIDs a profile lists (`ProvisionedDevices`).
fn profile_devices(profile: &[u8]) -> Vec<String> {
    profile_plist(profile).and_then(|d| d.get("ProvisionedDevices")?.as_array().cloned()).unwrap_or_default()
        .iter().filter_map(|v| v.as_string().map(String::from)).collect()
}

/// The profile's keychain groups as it grants them (a wildcard profile's `TEAM.*`), as the
/// entitlements to keep: what `build-and-sign` signs with, so the app keeps its Keychain items.
fn profile_keychain_groups(profile: &[u8]) -> Option<plist::Dictionary> {
    let groups = profile_plist(profile)?.get("Entitlements")?.as_dictionary()?.get("keychain-access-groups")?.clone();
    let mut kept = plist::Dictionary::new();
    kept.insert("keychain-access-groups".into(), groups);
    Some(kept)
}

/// What the device should sign an `--unsigned` build with, from the conf's profile: its UUID, and
/// its App ID and team so a renewed copy (new UUID) still matches. Without it the device can only
/// guess, and an unsigned app has no signature to say it needs an explicit App ID's entitlements.
fn signing_hint(profile: &[u8]) -> Option<serde_json::Value> {
    let plist = profile_plist(profile)?;
    let team = plist.get("TeamIdentifier")?.as_array()?.first()?.as_string()?.to_string();
    let entitlements = plist.get("Entitlements")?.as_dictionary()?;
    let identifier = entitlements.get("application-identifier")?.as_string()?;
    let pattern = identifier.strip_prefix(&format!("{team}.")).unwrap_or(identifier);
    let groups: Vec<String> = entitlements.get("keychain-access-groups").and_then(plist::Value::as_array)
        .map(|g| g.iter().filter_map(|v| v.as_string().map(String::from)).collect()).unwrap_or_default();
    Some(serde_json::json!({
        "uuid": plist.get("UUID")?.as_string()?, "name": plist.get("Name").and_then(plist::Value::as_string),
        "appIdPattern": pattern, "team": team, "keychainGroups": groups,
    }))
}

/// Every bundle and library signed inside `app`: frameworks, dylibs, extensions, watch apps, itself.
fn signed_items(app: &Path) -> usize {
    fn count(dir: &Path) -> usize {
        let Ok(entries) = fs::read_dir(dir) else { return 0 };
        entries.filter_map(Result::ok).map(|e| {
            let path = e.path();
            let name = e.file_name().to_string_lossy().into_owned();
            let own = usize::from([".framework", ".dylib", ".appex", ".app"].iter().any(|s| name.ends_with(s)));
            own + if e.file_type().is_ok_and(|k| k.is_dir()) { count(&path) } else { 0 }
        }).sum()
    }
    count(app) + 1
}

/// `--sign-dylib`: the files signed in place with the development certificate and the chain of
/// its profile. Nothing about the identity is printed. No build lock: `inject` signs while a build
/// may be running, and this writes nothing in `build/`.
fn sign_dylibs(conf: &Conf, profile: Option<&Path>, files: &[PathBuf]) -> Result<(), String> {
    let p12_path = conf.get("DEV_P12_PATH").ok_or_else(|| format!("Required variable DEV_P12_PATH is not set in {}", conf.label()))?;
    let profile = profile.map(Path::to_path_buf).or_else(|| conf.get("DEV_PROFILE_PATH").map(PathBuf::from))
        .ok_or_else(|| format!("Required variable DEV_PROFILE_PATH is not set in {}", conf.label()))?;
    for file in files {
        if !file.is_file() { return Err(format!("not a file: {}", file.display())) }
    }
    let work = WorkDir::new()?;
    let signing = work.0.join("signing");
    let p12 = fs::read(p12_path).map_err(|e| format!("couldn't read the .p12: {e}"))?;
    let password = conf.get("DEV_P12_PASSWORD").or(conf.get("P12_PASSWORD")).unwrap_or_default().to_string();
    let identity = api::import_identity(&signing, &p12, password).map_err(|e| format!("No code-signing identity in {p12_path} (is the password correct?): {}", api::describe(&e)))?;
    let identity_id = identity["identity"]["id"].as_str().ok_or("the imported certificate has no id")?.to_string();
    let imported = api::import_profile(&signing, fs::read(&profile).map_err(|e| e.to_string())?, None).map_err(|e| api::describe(&e))?;
    let uuid = imported["profile"]["uuid"].as_str().ok_or("the profile has no UUID")?.to_string();
    api::sign_code(&signing, &identity_id, &uuid, files).map_err(|e| api::describe(&e))?;
    for file in files {
        println!("signed {}", file.display());
    }
    Ok(())
}

/// The `xcodebuild` arguments of a build: what is compiled and how, also what a cached build is keyed on.
fn xcodebuild_args(conf: &Conf, o: &Options, platform: &str, derived_data: &Path, backend: &str) -> Result<Vec<String>, String> {
    let project = conf.get("PROJECT_PATH").unwrap_or_default().to_string();
    let flag = if project.ends_with(".xcworkspace") { "-workspace" } else if project.ends_with(".xcodeproj") { "-project" } else {
        return Err("PROJECT_PATH must end in .xcodeproj or .xcworkspace".into());
    };
    let mut xcb: Vec<String> = vec![
        flag.into(), project, "-scheme".into(), conf.get("SCHEME_NAME").unwrap_or_default().into(),
        "-configuration".into(), o.config.into(), "-destination".into(), format!("generic/platform={platform}"),
        "-derivedDataPath".into(), derived_data.display().to_string(),
        "CODE_SIGN_IDENTITY=-".into(), "CODE_SIGNING_REQUIRED=NO".into(), "CODE_SIGNING_ALLOWED=NO".into(),
        "DEVELOPMENT_TEAM=".into(), "PROVISIONING_PROFILE_SPECIFIER=".into(),
        // Compiles in DebugTrace's development-only code (the in-process system-log hook,
        // which names a private symbol) for Release builds too: everything built here is a
        // development build. App Store archives aren't built here and leave it out.
        "GCC_PREPROCESSOR_DEFINITIONS=$(inherited) DEBUGTRACE_DEVELOPMENT_BUILD=1".into(),
    ];
    xcb.extend(conf.extra_build_settings.iter().cloned());
    xcb.extend(o.settings.iter().cloned());
    if o.inject {
        if conf.get("DEBUGTRACE_INJECT") == Some("off") {
            return Err("this repo's build-signing.conf sets DEBUGTRACE_INJECT=off, so --inject is refused".into());
        }
        let flags: &[&str] = if backend == "apparition" {
            &["ENABLE_TESTABILITY=YES", "DEAD_CODE_STRIPPING=NO", "OTHER_SWIFT_FLAGS=$(inherited) -Xfrontend -enable-private-imports -save-optimization-record"]
        } else if conf.get("INJECT_SCOPE") == Some("app") {
            &["DEAD_CODE_STRIPPING=NO", "DTINJECT_TESTABILITY_app=YES", "ENABLE_TESTABILITY=$(DTINJECT_TESTABILITY_$(WRAPPER_EXTENSION))",
              "DTINJECT_FLAGS_app=-Xfrontend -enable-implicit-dynamic -Xfrontend -enable-private-imports",
              "OTHER_SWIFT_FLAGS=$(inherited) $(DTINJECT_FLAGS_$(WRAPPER_EXTENSION))"]
        } else {
            &["ENABLE_TESTABILITY=YES", "DEAD_CODE_STRIPPING=NO", "OTHER_SWIFT_FLAGS=$(inherited) -Xfrontend -enable-implicit-dynamic -Xfrontend -enable-private-imports"]
        };
        xcb.extend(flags.iter().map(|f| f.to_string()));
    }
    Ok(xcb)
}

/// What a kept build is keyed on: the arguments, and the macro approvals it was built under, so a
/// changed list builds (and checks) again.
fn fingerprint_arguments(conf: &Conf, arguments: &[String]) -> Vec<u8> {
    let approvals = conf.trusted_macros.iter()
        .flat_map(|list| std::iter::once("TRUSTED_MACROS").chain(list.iter().map(String::as_str)));
    arguments.iter().map(String::as_str).chain(approvals).flat_map(|a| a.bytes().chain([0])).collect()
}

/// The same for the content identity: nothing that depends on where the checkout is, and the conf's
/// values and flags that change the app after it is compiled.
fn content_arguments(conf: &Conf, o: &Options, root: &Path, arguments: &[String]) -> Vec<String> {
    let real = fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf()).display().to_string();
    let root = root.display().to_string();
    let mut out: Vec<String> = arguments.iter().map(|a| a.replace(&real, "$ROOT").replace(&root, "$ROOT")).collect();
    for key in ["BUILD_BUNDLE_ID", "APPEX_BUNDLE_ID", "TARGET_NAME", "DEV_APPEX_PROFILE_PATH", "DEV_WATCH_PROFILE_PATH", "DEBUGTRACE_UPLOAD_URL", "DEBUGTRACE_SERVER", "PRE_BUILD_HOOK"] {
        out.push(format!("{key}={}", conf.get(key).unwrap_or_default().replace(&real, "$ROOT").replace(&root, "$ROOT")));
    }
    out.push(format!("strip-extensions={} omit-watch={}", o.strip_extensions, o.omit_watch));
    out.extend(conf.trusted_macros.iter().flatten().map(|m| format!("macro {m}")));
    out
}

/// What launching an installed app needs, from a build just made or from the one kept for the checkout.
struct Launch<'a> {
    o: &'a Options,
    device: &'a TargetDevice,
    via: Via,
    bundle_id: &'a str,
    app_name: Option<String>,
    log_app: bool,
    mcp_session: bool,
    has_debugtrace: bool,
    has_server: bool,
    command_token: Option<String>,
    key_id: Option<&'a str>,
    inject_dir: Option<&'a Path>,
    platform: &'a str,
    root: &'a Path,
    build_dir: &'a Path,
    state: &'a Path,
}

/// Whether the build on the device is the one just made. `CFBundleVersion` is the git state, which a
/// Release and a Debug build of the same sources share (2026-12-15: a Debug build of a dirty tree
/// counted as installed over a Release one, so the old build was launched and reported as the new),
/// so the build's own id (`ApparitionBuildID`, stamped into the bundle) decides. An app with none is
/// not this build, since every build made here carries one.
fn build_applied(installed: Option<&api::InstalledApp>, expected_id: &str) -> bool {
    installed.and_then(|a| a.build_id.as_deref()) == Some(expected_id)
}

/// How the device's copy reads, for a message: its build number and id.
fn describe_installed(installed: Option<&api::InstalledApp>) -> String {
    match installed {
        None => "(unknown)".into(),
        Some(a) => format!("{} (build id {})", a.build.as_deref().unwrap_or("?"), a.build_id.as_deref().map(|id| &id[..id.len().min(8)]).unwrap_or("none")),
    }
}

/// `bundle_id` as the device lists it, None when it can't be read or isn't installed.
async fn installed_app(paired: &api::PairedDevice, bundle_id: &str) -> Option<api::InstalledApp> {
    let mut tunnel = connect_or_repair(paired).await.ok()?;
    tunnel.installed_apps(false).await.ok()?.into_iter().find(|a| a.bundle_id == bundle_id)
}

/// Polls `probe` every `every` until it says true or `limit` passes; whether it did.
async fn poll_until<F, Fut>(limit: Duration, every: Duration, mut probe: F) -> bool
where F: FnMut(u32) -> Fut, Fut: std::future::Future<Output = bool> {
    let deadline = std::time::Instant::now() + limit;
    let mut round = 0;
    loop {
        if probe(round).await { return true }
        if std::time::Instant::now() >= deadline { return false }
        round += 1;
        tokio::time::sleep(every).await;
    }
}

/// Waits until the device reports `expected` as `bundle_id`'s build. A held update (`queued`) is nudged along by
/// closing the running app every few rounds, since installd applies it once the old build is gone.
async fn await_installed_build(paired: &api::PairedDevice, device: &str, bundle_id: &str, expected: &str, expected_id: &str, queued: bool) -> Result<(), String> {
    if build_applied(installed_app(paired, bundle_id).await.as_ref(), expected_id) { return Ok(()) }
    println!("    waiting for {device} to report build {expected} ({}) installed{}...", &expected_id[..expected_id.len().min(8)], if queued { " (the update is queued)" } else { "" });
    let _ = std::io::stdout().flush();
    let limit = Duration::from_secs(if queued { 120 } else { 30 });
    let applied = poll_until(limit, Duration::from_secs(2), |round| async move {
        if queued && round % 3 == 2 {
            if let Ok(mut tunnel) = connect_or_repair(paired).await {
                if let Ok(Some(pid)) = tunnel.running_pid(bundle_id).await {
                    let _ = tunnel.signal_process(pid as u32, 15).await;
                }
            }
        }
        build_applied(installed_app(paired, bundle_id).await.as_ref(), expected_id)
    }).await;
    if applied { return Ok(()) }
    let now = installed_app(paired, bundle_id).await;
    Err(format!(
        "{device} still has build {} of {bundle_id} installed, not {expected} ({}), so it was not launched (it would start the previous build). Quit the app on the device and run the build again.",
        describe_installed(now.as_ref()), &expected_id[..expected_id.len().min(8)]
    ))
}

/// After a launch: the installed build is the one just built and its process is running.
async fn verify_running_build(paired: &api::PairedDevice, bundle_id: &str, expected: &str, expected_id: &str) -> Result<(), String> {
    tokio::time::sleep(Duration::from_secs(2)).await;
    let installed = installed_app(paired, bundle_id).await;
    if !build_applied(installed.as_ref(), expected_id) {
        return Err(format!("the device reports build {} installed, not {expected} ({})", describe_installed(installed.as_ref()), &expected_id[..expected_id.len().min(8)]));
    }
    let mut tunnel = connect_or_repair(paired).await.map_err(|e| format!("couldn't check the running build: {e}"))?;
    match tunnel.running_pid(bundle_id).await {
        Ok(Some(_)) => Ok(()),
        Ok(None) => Err(format!("{bundle_id} is not running after the launch")),
        Err(e) => Err(format!("couldn't check the running build: {}", api::describe(&e))),
    }
}

/// Step 10: launch the installed app (a plain run, with its console, as a debug session or with JIT).
async fn launch_app(l: &Launch<'_>) -> Result<Launched, String> {
    let Launch { o, device, via, bundle_id, log_app, has_debugtrace, has_server, build_dir, root, platform, state, inject_dir, .. } = *l;
    let mut mcp_session = l.mcp_session;
    let app_log = build_dir.join("device-console.log");
    let pidfile = build_dir.join("device-console.pid");
    launch::stop_previous(&pidfile);
    // DEVICECTL_CHILD_<KEY> from the caller reaches the app too, as with build-and-sign.
    let mut environment: Vec<(String, String)> = std::env::vars()
        .filter_map(|(k, v)| k.strip_prefix("DEVICECTL_CHILD_").filter(|k| !k.is_empty()).map(|k| (k.to_string(), v)))
        .filter(|(k, _)| !["DEBUGTRACE_TOKEN", "DEBUGTRACE_STDERR", "OS_ACTIVITY_DT_MODE", "DEBUGTRACE_SERVER"].contains(&k.as_str()))
        .collect();
    let use_apparition = device.paired.is_some() && (o.jit || via != Via::Devicectl);
    if o.jit && !use_apparition {
        return Err(format!("--jit requires an Apparition pairing for {}. The app is installed.", device.name));
    }
    if log_app || o.jit {
        let stream = if log_app { "console" } else { "JIT session" };
        println!("==> Launching {bundle_id} ({stream} → {})...", app_log.display());
        let _ = fs::remove_file(build_dir.join("debug-server.txt"));
        let mut token = None;
        if mcp_session {
            if !has_server {
                if o.mcp == Some(true) { eprintln!("WARNING: --mcp: {bundle_id} doesn't link DebugTraceServer; launching with --log only") }
                mcp_session = false;
            } else {
                token = Some(l.command_token.clone()
                    .ok_or_else(|| format!("--mcp: {bundle_id} has no signed DebugTrace CommandToken"))?);
            }
        }
        // A DebugTrace app mirrors only its own lines to stderr, compact and redacted;
        // anything else gets the unified log mirrored (OS_ACTIVITY_DT_MODE).
        if log_app {
            if has_debugtrace && !o.log_all { environment.push(("DEBUGTRACE_STDERR".into(), "1".into())) }
            else { environment.push(("OS_ACTIVITY_DT_MODE".into(), "YES".into())) }
        }
        if mcp_session { environment.push(("DEBUGTRACE_SERVER".into(), "1".into())) }
        let pairs: Vec<(&str, &str)> = environment.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
        let launch = launch::Detached {
            bundle_id, device, console: log_app, jit: o.jit, environment: &pairs,
            log: &app_log, pidfile: &pidfile,
        };
        let pid = if use_apparition {
            match launch::detached(launch, launch::Route::Apparition) {
                Ok(pid) => pid,
                Err(error) if o.jit => return Err(format!("{error}\n--jit needs Apparition's own pairing and debugger connection. The app is installed.")),
                Err(first) if via == Via::Auto => {
                    println!("    Launch through Apparition failed. Trying {bundle_id} through Xcode's tunnel (devicectl)...");
                    launch::detached(launch, launch::Route::Devicectl).map_err(|second| format!("{first}\n{second}"))?
                }
                Err(error) => return Err(error),
            }
        } else {
            println!("    Launching through Xcode's tunnel (devicectl)...");
            launch::detached(launch, launch::Route::Devicectl)?
        };
        if !log_app { return Ok(Launched::Jit); }
        let (mut debug_api, mut note) = (None, None);
        if let (true, Some(token)) = (mcp_session, token) {
            if let Some(port) = launch::debug_server_port(&app_log, Duration::from_secs(20)) {
                if let Some(address) = launch::debug_address(&device.name, port, &token).await {
                    let url = launch::url(&address, port);
                    let app_name = l.app_name.clone()
                        .unwrap_or_else(|| bundle_id.rsplit('.').next().unwrap_or(bundle_id).to_string());
                    launch::write_session(launch::Session {
                        dir: &state.join("debugtrace/sessions"), bundle_id, app_name: &app_name, device: &device.name,
                        device_id: &device.udid, url: &url, pid, console_log: &app_log, project_root: root, token: &token,
                        key_id: l.key_id, inject_dir,
                        platform, jit: o.jit,
                    })?;
                    fs::write(build_dir.join("debug-server.txt"), format!(
                        "# Debug server for {bundle_id} (this launch only)\nurl: {url}\nagents: use the `apps` MCP tools (apps, help, call, trace); the session is registered\nhelp: curl -s {url}/   (the rest needs the session's bearer token)\n"
                    )).map_err(|e| e.to_string())?;
                    debug_api = Some(url);
                } else {
                    note = Some(format!("listening on port {port}, but not reachable from this Mac"));
                }
            } else {
                note = Some("not up yet (no 'listening on port' line in 20 s)".into());
            }
        }
        return Ok(Launched::Log { debug_api, note });
    }
    let native_error = if let Some(paired) = device.paired.as_ref().filter(|_| use_apparition) {
        println!("==> Launching {bundle_id} (through Apparition's tunnel)...");
        let failure = match connect_or_repair(paired).await {
            Ok(mut tunnel) => {
                // A headset that isn't worn may hold a launch without answering.
                match tokio::time::timeout(Duration::from_secs(30), tunnel.launch(bundle_id, &[], &environment, false, false)).await {
                    Ok(Ok(_)) => return Ok(Launched::Run),
                    Ok(Err(e)) => api::describe(&e),
                    Err(_) => format!("{} didn't confirm the launch within 30 s", device.name),
                }
            }
            Err(error) => error,
        };
        if via == Via::Apparition {
            return Err(format!("Failed to launch {bundle_id} through Apparition: {failure}"));
        }
        Some(failure)
    } else {
        None
    };
    println!("==> Launching {bundle_id} (through Xcode's tunnel, devicectl)...");
    let pairs: Vec<(&str, &str)> = environment.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
    launch::plain_devicectl(device, bundle_id, &pairs)
        .map_err(|error| match native_error {
            Some(first) => format!("Launch through Apparition failed: {first}\n{error}"),
            None => error,
        })?;
    Ok(Launched::Run)
}

/// What `reuse_deploy` needs of a run.
struct Reuse<'a> {
    o: &'a Options,
    conf: &'a Conf,
    device: &'a TargetDevice,
    via: Via,
    platform: &'a str,
    root: &'a Path,
    build_dir: &'a Path,
    /// This platform's scratch folder (`build/<platform>`): the install record lives here.
    work_dir: &'a Path,
    derived_data: &'a Path,
    backend: &'a str,
    signed_ipa: PathBuf,
    log_app: bool,
    mcp_session: bool,
}

/// Installs a signed IPA over Apparition's pairing (Xcode's tunnel when that can't reach the device), then
/// waits until the device reports this build. Returns the route a launch should use.
async fn install_ipa(device: &TargetDevice, via: Via, signed_ipa: &Path, bundle_id: &str, git_stamp: &str, build_id: &str, sign_only: bool) -> Result<Via, String> {
    let mut launch_via = via;
    let mut done = false;
    let mut queued = false;
    if via != Via::Devicectl {
        if let Some(paired) = &device.paired {
            let attempt: Result<serde_json::Value, String> = async {
                let mut tunnel = connect_or_repair(paired).await?;
                let existing = tunnel.installed_app(&bundle_id).await.map_err(|e| api::describe(&e))?.is_some();
                tunnel.install_signed_ipa(&signed_ipa, Some(&bundle_id), if existing { 20_000 } else { 0 }).await
                    .map_err(|e| format!("Install through Apparition failed:\n    {}", api::describe(&e)))
            }.await;
            match attempt {
                Ok(reply) => {
                    if reply["closed"].as_bool() == Some(true) {
                        println!("    closed the running app so its update applies now");
                    }
                    if reply["queued"].as_bool() == Some(true) {
                        println!("    {} holds the update until the app is closed", device.name);
                        queued = true;
                    }
                    done = true;
                }
                // A device that can't be reached over Apparition's pairing may still be reachable through Xcode's.
                Err(message) if via == Via::Auto && is_transport_error(&message) => {
                    println!("    Apparition's own route couldn't reach {}: {}", device.name, message.lines().last().unwrap_or("").trim());
                    println!("    Trying Xcode's tunnel (devicectl) instead...");
                }
                Err(message) => return Err(message),
            }
        }
    }
    if !done {
        install_with_devicectl(&device.udid, &signed_ipa)?;
        launch_via = Via::Devicectl;
        println!("    installed through Xcode's tunnel (devicectl)");
    }
    // installd can say it is done, or hold the update, while the old build is still what is on the
    // device: launching then starts the previous build. Wait until the device reports this one.
    if done && !git_stamp.is_empty() && !sign_only {
        if let Some(paired) = &device.paired {
            await_installed_build(paired, &device.name, &bundle_id, &git_stamp, &build_id, queued).await?;
        }
    }
    Ok(launch_via)
}

/// Installs, and launches when asked, a kept signed build that matches the sources just fingerprinted, in
/// place of building. The device already holding that exact build is not installed over again. None
/// when something needed to launch it (a debug session's token) is missing, so the caller builds.
async fn reuse_kept(r: &Reuse<'_>, hit: &reuse::Hit, state: &Path) -> Result<Option<Launched>, String> {
    let Reuse { o, conf, device, platform, build_dir, work_dir, .. } = *r;
    let m = &hit.manifest;
    let Some(bundle_id) = m["app"]["bundleId"].as_str() else { return Ok(None) };
    let git_stamp = m["app"]["build"].as_str().unwrap_or_default();
    let key_id = m["keyId"].as_str().filter(|k| !k.is_empty());
    let has_server = m["deploy"]["hasServer"].as_bool() == Some(true) && conf.get("DEBUGTRACE_SERVER") != Some("off");
    let ledger = conf.get("DEBUGTRACE_KEY_DIR").map(PathBuf::from).unwrap_or_else(|| state.join("debugtrace/keys"));
    let command_token = key_id.and_then(|id| fs::read(ledger.join(format!("{id}.json"))).ok())
        .and_then(|b| serde_json::from_slice::<serde_json::Value>(&b).ok())
        .and_then(|v| v["commandToken"].as_str().map(String::from));
    if r.mcp_session && has_server && command_token.is_none() { return Ok(None) }

    println!("==> Reusing kept build {} ({git_stamp}): it was made from the same code, arguments and toolchain (--rebuild to force)", &hit.build_id[..hit.build_id.len().min(8)]);
    let _ = std::io::stdout().flush();
    fs::copy(&hit.ipa, &r.signed_ipa).map_err(|e| format!("couldn't copy the kept build: {e}"))?;
    let mut launch_via = r.via;
    let already = match &device.paired {
        Some(paired) => build_applied(installed_app(paired, bundle_id).await.as_ref(), &hit.build_id),
        None => false,
    };
    if already {
        println!("==> {} already holds this build; not installing it again", device.name);
        if let Some(paired) = &device.paired {
            if o.run {
                if let Ok(mut tunnel) = connect_or_repair(paired).await { let _ = tunnel.close_running(bundle_id).await; }
            }
        }
    } else {
        println!("==> Installing to {}...", device.name);
        let _ = std::io::stdout().flush();
        launch_via = install_ipa(device, r.via, &r.signed_ipa, bundle_id, git_stamp, &hit.build_id, false).await?;
    }
    let record = serde_json::json!({
        "format": "apparition-deploy/1", "fingerprint": m["source"]["before"]["fingerprint"],
        "buildId": hit.build_id, "build": git_stamp, "bundleId": bundle_id, "udid": device.udid, "platform": platform,
        "configuration": o.config, "inject": o.inject, "backend": r.backend, "keyId": key_id,
        "hasDebugtrace": m["deploy"]["hasDebugtrace"], "hasServer": m["deploy"]["hasServer"],
        "signedIpaSha256": m["artifact"]["sha256"], "appName": m["deploy"]["appName"],
    });
    let _ = fs::remove_file(work_dir.join("last-deploy.json"));
    fs::write(work_dir.join("last-deploy.json"), record.to_string()).map_err(|e| format!("couldn't record the install: {e}"))?;

    let mut launched = Launched::None;
    if o.run {
        launched = launch_app(&Launch {
            o, device, via: launch_via, bundle_id, app_name: m["deploy"]["appName"].as_str().map(String::from), log_app: r.log_app, mcp_session: r.mcp_session,
            has_debugtrace: m["deploy"]["hasDebugtrace"].as_bool() == Some(true), has_server, command_token, key_id,
            inject_dir: Some(build_dir.join("inject")).filter(|d| o.inject && d.is_dir()).as_deref(), platform, root: r.root, build_dir, state,
        }).await.unwrap_or_else(Launched::Failed);
    }
    println!();
    println!("  {:<12} {bundle_id}", "App:");
    println!("  {:<12} {git_stamp} (build {})", "Build:", hit.build_id);
    println!("  {:<12} reused a kept build, not rebuilt: {}", "Status:", if already { format!("already on {}", device.name) } else { format!("✓ installed on {}", device.name) });
    println!("  {:<12} {}", "IPA:", r.signed_ipa.display());
    Ok(Some(launched))
}

/// Launches the build already on the device when it is this run's: the sources (every git checkout and
/// package the app builds from, with uncommitted changes), the `xcodebuild` arguments, the toolchain and
/// the builder match what `build/<platform>/last-deploy.json` recorded, the signed IPA is the one recorded, and the
/// device has that build number installed. None when any of it differs or can't be checked: the caller
/// then builds. The app is closed and launched fresh, as an install would leave it.
async fn reuse_deploy(r: &Reuse<'_>) -> Result<Option<Launched>, String> {
    let Reuse { o, conf, device, platform, root, build_dir, work_dir, .. } = *r;
    let Some(kept) = fs::read(work_dir.join("last-deploy.json")).ok().and_then(|b| serde_json::from_slice::<serde_json::Value>(&b).ok()) else { return Ok(None) };
    if kept["format"] != "apparition-deploy/1" || kept["udid"] != device.udid.as_str() || kept["platform"] != platform
        || kept["configuration"] != o.config || kept["inject"] != o.inject || kept["backend"] != r.backend {
        return Ok(None);
    }
    let (Some(bundle_id), Some(build), Some(fingerprint)) = (kept["bundleId"].as_str(), kept["build"].as_str(), kept["fingerprint"].as_str()) else { return Ok(None) };
    if conf.get("BUILD_BUNDLE_ID").is_some_and(|wanted| wanted != bundle_id) { return Ok(None) }
    if file_digest(&r.signed_ipa).ok().map(|d| d.0).as_deref() != kept["signedIpaSha256"].as_str() { return Ok(None) }
    let arguments = fingerprint_arguments(conf, &xcodebuild_args(conf, o, platform, r.derived_data, r.backend)?);
    let content = content_arguments(conf, o, root, &xcodebuild_args(conf, o, platform, r.derived_data, r.backend)?);
    let now = provenance::snapshot(root, Some(&arguments), Some(&conf.environment), Some(&content))?;
    if now["fingerprint"].as_str() != Some(fingerprint) { return Ok(None) }

    // The device must still hold that build: another install over it (Xcode, another checkout) means build.
    let mut tunnel = match device.paired.as_ref().filter(|_| r.via != Via::Devicectl || o.jit) {
        Some(paired) => connect_or_repair(paired).await.ok(),
        None => None,
    };
    let mut launch_via = r.via;
    match tunnel.as_mut() {
        Some(tunnel) => {
            let Ok(apps) = tunnel.installed_apps(false).await else { return Ok(None) };
            let Some(kept_id) = kept["buildId"].as_str() else { return Ok(None) };
            if !apps.iter().any(|a| a.bundle_id == bundle_id && a.build.as_deref() == Some(build) && a.build_id.as_deref() == Some(kept_id)) { return Ok(None) }
        }
        None if r.via != Via::Apparition && !o.jit => {
            if !launch::devicectl_has_build(&device.udid, bundle_id, build) { return Ok(None) }
            launch_via = Via::Devicectl;
        }
        None => return Ok(None),
    }

    let state = conf.get("XDG_STATE_HOME").map(PathBuf::from).unwrap_or_else(|| home().join(".local/state"));
    let ledger = conf.get("DEBUGTRACE_KEY_DIR").map(PathBuf::from).unwrap_or_else(|| state.join("debugtrace/keys"));
    let key_id = kept["keyId"].as_str();
    let has_server = kept["hasServer"].as_bool() == Some(true) && conf.get("DEBUGTRACE_SERVER") != Some("off");
    let command_token = key_id.and_then(|id| fs::read(ledger.join(format!("{id}.json"))).ok())
        .and_then(|b| serde_json::from_slice::<serde_json::Value>(&b).ok())
        .and_then(|v| v["commandToken"].as_str().map(String::from));
    // A debug session needs the token this build was signed with; without it only a new build has one.
    if r.mcp_session && has_server && command_token.is_none() { return Ok(None) }

    println!("==> {bundle_id} {build} is already on {} and the sources haven't changed: launching it without rebuilding (--rebuild to force)", device.name);
    let _ = std::io::stdout().flush();
    if let Some(tunnel) = tunnel.as_mut() {
        tunnel.close_running(bundle_id).await;
    }
    drop(tunnel);
    let launched = launch_app(&Launch {
        o, device, via: launch_via, bundle_id, app_name: kept["appName"].as_str().map(String::from), log_app: r.log_app, mcp_session: r.mcp_session,
        has_debugtrace: kept["hasDebugtrace"].as_bool() == Some(true), has_server, command_token, key_id,
        inject_dir: Some(build_dir.join("inject")).filter(|d| o.inject && d.is_dir()).as_deref(), platform, root, build_dir, state: &state,
    }).await.unwrap_or_else(Launched::Failed);
    println!();
    println!("  {:<12} {bundle_id}", "App:");
    println!("  {:<12} {build} (build {})", "Build:", kept["buildId"].as_str().unwrap_or("?"));
    println!("  {:<12} reused: already installed on {}, not rebuilt", "Status:", device.name);
    Ok(Some(launched))
}

/// The report line for a launch that reused the installed build, and the failure a launch that didn't happen is.
fn finish_reused(launched: Launched, device: &TargetDevice) -> Result<(), String> {
    let line = |label: &str, value: &str| println!("  {label:<12} {value}");
    match launched {
        Launched::None => {}
        Launched::Run => line("Launched:", &format!("✓ running on {}", device.name)),
        Launched::Failed(why) => {
            line("Launched:", &format!("✗ {why}"));
            EXIT_CODE.store(LAUNCH_FAILED, std::sync::atomic::Ordering::SeqCst);
            return Err(why);
        }
        Launched::Jit => line("Launched:", &format!("✓ running on {}, JIT served by Apparition", device.name)),
        Launched::Log { debug_api, note } => {
            line("Launched:", &format!("✓ running on {} with console attached", device.name));
            line("App log:", &"build/device-console.log".to_string());
            if let Some(url) = debug_api { line("Debug API:", &format!("{url}  (agents: the `apps` MCP tools)")) }
            else if let Some(note) = note { line("Debug API:", &note) }
        }
    }
    Ok(())
}

pub async fn run(args: &[String]) -> Result<(), crate::Error> {
    let options = match parse(args) {
        Ok(Some(options)) => options,
        Ok(None) => { print!("{USAGE}"); return Ok(()) }
        Err(e) => return Err(crate::fail(e)),
    };
    if !cfg!(target_os = "macos") {
        return Err(crate::fail("apparition build runs Xcode, so it runs on a Mac; elsewhere build with xtool and send the IPA with `apparition deploy`"));
    }
    // Builds run at a lower priority than the work you are doing (APPARITION_NICE=0 opts out); xcodebuild inherits it.
    parallel::lower_priority();
    if !options.platforms.is_empty() {
        return parallel::run(args, &options.platforms).map_err(crate::fail);
    }
    let mut build = Build::default();
    let result = build.go(options).await;
    if let Err(message) = &result {
        eprintln!();
        eprintln!("✗ {message}");
        if build.show_log {
            match log_excerpt(&build.log_file) {
                Some(excerpt) => eprintln!("---- error ----\n{excerpt}"),
                None => eprintln!("(no specific error line matched — see full log)"),
            }
        }
        if build.log_started {
            eprintln!("Full log: {}", build.log_file.display());
        }
        if let Some(hint) = &build.hint {
            eprintln!("\n{hint}");
        }
    }
    result.map_err(|_| crate::fail("the build failed"))
}

#[derive(Default)]
struct Build {
    log_file: PathBuf,
    /// Whether the failure came from a step that logged (the error excerpt is worth printing).
    show_log: bool,
    /// Whether this run wrote the log (a failure points at it).
    log_started: bool,
    /// What to do about the failure, printed last.
    hint: Option<String>,
}

/// What the report says about the launch.
enum Launched {
    None,
    Run,
    /// Installed, but the plain launch didn't happen (a headset not worn): exit `LAUNCH_FAILED`.
    Failed(String),
    Jit,
    Log { debug_api: Option<String>, note: Option<String> },
}

impl Build {
    async fn go(&mut self, o: Options) -> Result<(), String> {
        let cwd = std::env::current_dir().map_err(|e| e.to_string())?;
        let root = Command::new("git").args(["rev-parse", "--show-toplevel"]).stderr(Stdio::null()).output().ok()
            .filter(|out| out.status.success()).map(|out| PathBuf::from(String::from_utf8_lossy(&out.stdout).trim()))
            .unwrap_or(cwd);
        let build_dir = root.join("build");
        fs::create_dir_all(&build_dir).map_err(|e| e.to_string())?;
        self.log_file = build_dir.join("last-build.log");

        let caller_bundle_id = std::env::var("BUILD_BUNDLE_ID").ok().filter(|v| !v.is_empty());
        let mut context = vec![("PROJECT_ROOT", root.display().to_string()), ("BUILD_DIR", build_dir.display().to_string())];
        // The conf branches on $PLATFORM (it picks the profile, e.g. a tvOS-only one), so
        // `--platform` has to reach it before it is read, not only after.
        // A `PLATFORM` in the shell's environment reaches the conf the same way, so it is
        // spelled canonically here too.
        let requested_platform = o.platform.clone()
            .or_else(|| std::env::var("PLATFORM").ok().filter(|v| !v.is_empty()).map(|v| canonical_platform(&v)));
        if let Some(platform) = &requested_platform { context.push(("PLATFORM", platform.clone())); }
        let mut conf = Conf::load(&root, &conf::default_global(), &context)?;
        if !o.sign_dylibs.is_empty() {
            return sign_dylibs(&conf, o.profile.as_deref(), &o.sign_dylibs);
        }
        let platform = o.platform.clone().or_else(|| conf.get("PLATFORM").map(canonical_platform)).unwrap_or_else(|| "visionOS".into());
        conf.set("PLATFORM", platform.clone());
        // This platform's own scratch space: its IPAs, unpacked Payload, build log and install record, so
        // platforms built at the same time never write the same file. (DerivedData, `inject/` and the
        // device console log stay directly in build/.)
        let pdir = build_dir.join(platform.to_lowercase());
        fs::create_dir_all(&pdir).map_err(|e| e.to_string())?;
        self.log_file = pdir.join("last-build.log");
        if let Some(device) = &o.device { conf.set("DEVICE_NAME", device.clone()); }
        let mut target = conf.get("TARGET_NAME").or(conf.get("SCHEME_NAME")).unwrap_or_default().to_string();
        let profile_path = o.profile.clone().or_else(|| conf.get("DEV_PROFILE_PATH").map(PathBuf::from));
        if let Some(forced) = &o.profile {
            if !forced.is_file() { return Err(format!("--profile {} not found", forced.display())) }
        }
        let (mut sign_only, mut no_deploy, mut input_ipa) = (o.sign_only, o.no_deploy, o.ipa.clone());
        let sdk = expected_sdk(&platform);
        let mac = sdk == Some("macosx");
        if mac {
            if o.run || o.mcp == Some(true) {
                return Err("macOS builds produce a .app for manual copying; --run/--log/--mcp are device-only options.".into());
            }
            if sign_only || input_ipa.is_some() {
                return Err("macOS mode builds a fresh .app; --sign-only/--ipa are for mobile IPA files.".into());
            }
            if o.unsigned {
                return Err("--unsigned is only supported for a fresh mobile build kept for device-side signing".into());
            }
            no_deploy = true;
        }
        if conf.get("EXTRA_ENTITLEMENTS_PLIST").is_some() || conf.get("ASSOCIATED_DOMAINS").is_some() {
            return Err("this repo's conf sets EXTRA_ENTITLEMENTS_PLIST or ASSOCIATED_DOMAINS, which apparition build doesn't apply yet; use build-and-sign".into());
        }

        // A launch is --run's; --mcp (or MCP_DEFAULT=on) makes it a debug session.
        let mut log_app = o.log;
        let mut mcp_session = false;
        if o.run && o.mcp != Some(false) && (o.mcp == Some(true) || conf.get("MCP_DEFAULT") == Some("on")) {
            log_app = true;
            mcp_session = true;
        } else if o.mcp == Some(true) && !o.run && !no_deploy {
            eprintln!("NOTE: --mcp without --run installs only; add --run to launch as a debug session");
        }

        let backend = o.inject_backend.clone().or_else(|| conf.get("INJECT_BACKEND").map(String::from)).unwrap_or_else(|| "dynamic".into());
        let derived_data = match (o.inject, backend.as_str()) {
            (false, _) => build_dir.join(format!("DerivedData-{}", platform.to_lowercase())),
            (true, "dynamic") => build_dir.join("DerivedData-inject"),
            (true, "apparition") => build_dir.join("DerivedData-inject-apparition"),
            _ => return Err("INJECT_BACKEND must be dynamic or apparition".into()),
        };
        if !sign_only && !mac && conf.get("PROJECT_PATH").is_none() {
            if let Some(found) = find_static_ipa(&root, &build_dir) {
                if target.is_empty() { target = found.file_stem().unwrap_or_default().to_string_lossy().into_owned(); }
                input_ipa = Some(found);
                sign_only = true;
            }
        }
        if sign_only && target.is_empty() {
            if let Some(ipa) = &input_ipa { target = ipa.file_stem().unwrap_or_default().to_string_lossy().into_owned(); }
        }
        let device_name = conf.get("DEVICE_NAME").map(String::from);
        if sign_only && !no_deploy && device_name.is_none() {
            no_deploy = true;
        }
        if o.unsigned && (sign_only || o.run) {
            return Err("--unsigned is only supported for a fresh mobile build kept for device-side signing".into());
        }
        let mut required: Vec<(&str, bool)> = Vec::new();
        if !o.unsigned {
            required.push(("DEV_P12_PATH", conf.get("DEV_P12_PATH").is_some()));
            if !mac { required.push(("DEV_PROFILE_PATH", profile_path.is_some())) }
        }
        if sign_only {
            required.push(("TARGET_NAME", !target.is_empty()));
        } else {
            for name in ["PROJECT_PATH", "SCHEME_NAME"] { required.push((name, conf.get(name).is_some())); }
        }
        if !no_deploy || o.run {
            required.push(("DEVICE_NAME", device_name.is_some()));
        }
        if let Some((name, _)) = required.iter().find(|(_, set)| !set) {
            return Err(format!("Required variable {name} is not set in {}", conf.label()));
        }
        let appex_profile = conf.get("DEV_APPEX_PROFILE_PATH").map(PathBuf::from);
        let watch_profile = conf.get("DEV_WATCH_PROFILE_PATH").map(PathBuf::from);
        if !o.unsigned {
            let profiles = if mac { Vec::new() } else { vec![profile_path.clone(), appex_profile.clone(), watch_profile.clone()] };
            for file in std::iter::once(conf.get("DEV_P12_PATH").map(PathBuf::from)).chain(profiles).flatten() {
                if !file.is_file() { return Err(format!("File not found: {}", file.display())) }
            }
        }
        if o.plan {
            // What a Store needs to build one platform row once and install it on several devices:
            // rows that resolve alike are one build (the `iPad` alias is the iOS build).
            let profile = profile_path.as_ref().and_then(|p| fs::read(p).ok());
            let mut settings = conf.extra_build_settings.clone();
            settings.extend(o.settings.iter().cloned());
            let plan = serde_json::json!({
                "platform": platform, "sdk": sdk, "device": device_name, "project": conf.get("PROJECT_PATH"), "scheme": conf.get("SCHEME_NAME"),
                "target": target, "bundleId": conf.get("BUILD_BUNDLE_ID"), "settings": settings,
                "profile": profile_path, "certificate": conf.get("DEV_P12_PATH"),
                "profileDevices": profile.as_deref().map(profile_devices).unwrap_or_default(),
            });
            let mut plan = plan;
            if let Some(list) = &conf.trusted_macros { plan["trustedMacros"] = serde_json::json!(list); }
            println!("{plan}");
            return Ok(());
        }
        let via = o.via.or_else(|| conf.get("APPARITION_INSTALL_VIA").and_then(|v| Via::parse(v).ok())).unwrap_or(Via::Auto);
        // The device, from this computer's pairings (or Xcode's devicectl when --via devicectl is
        // chosen, or for watchOS where Apparition has no direct pairing): fails before a long build.
        let device = match (&device_name, !no_deploy || o.run) {
            (Some(name), true) => {
                match crate::find_device(Some(name)) {
                    Ok(paired) => Some(TargetDevice {
                        name: paired.name.clone(),
                        udid: paired.udid.clone(),
                        platform: paired.platform(),
                        paired: Some(paired),
                    }),
                    Err(_) if via == Via::Devicectl || (via == Via::Auto && platform.eq_ignore_ascii_case("watchos")) => {
                        Some(find_devicectl_device(name, &platform)?)
                    }
                    Err(e) if platform.eq_ignore_ascii_case("watchos") => {
                        return Err(format!("{}; Apparition has no watchOS app to pair directly — use `--via devicectl` for an Xcode-paired Apple Watch", api::describe(&e)));
                    }
                    Err(e) => {
                        return Err(format!("{}; pair it with `apparition pair` (iPhone or iPad: `pair --usb`)", api::describe(&e)));
                    }
                }
            }
            _ => None,
        };

        let _lock = BuildLock::acquire(&build_dir, &root, &format!("build-and-sign-{}", platform.to_lowercase()))?;
        let log = fs::File::create(&self.log_file).map_err(|e| e.to_string())?;
        self.log_started = true;
        // The same build again: nothing to build, sign or install, only to launch.
        if o.run && !o.rebuild && !sign_only && !mac && !o.unsigned && !no_deploy {
            if let Some(device) = device.as_ref() {
                let reuse = Reuse {
                    o: &o, conf: &conf, device, via, platform: &platform, root: &root, build_dir: &build_dir, work_dir: &pdir, derived_data: &derived_data,
                    backend: &backend, signed_ipa: pdir.join(format!("{target}-signed.ipa")), log_app, mcp_session,
                };
                if let Some(launched) = reuse_deploy(&reuse).await? {
                    return finish_reused(launched, device);
                }
            }
        }
        let work = WorkDir::new()?;
        let build_id = new_build_id();
        let env = conf.environment.clone();
        let (mut before, mut after) = (None, None);
        let mut app_path: Option<PathBuf> = None;
        let mut inject_dir: Option<PathBuf> = None;
        let unsigned_ipa = pdir.join(format!("{target}.ipa"));
        // A Mac app's copy that is signed and kept (`build/<product>-macOS.app`), and its entitlements.
        let mut mac_app: Option<PathBuf> = None;
        let mut mac_entitlements = plist::Dictionary::new();

        // Step 1: build.
        if !sign_only {
            prune_legacy_derived_data(&build_dir);
            let xcb = xcodebuild_args(&conf, &o, &platform, &derived_data, &backend)?;
            let resolved = [
                ("PROJECT_ROOT", root.display().to_string()), ("BUILD_DIR", build_dir.display().to_string()),
                ("PLATFORM", platform.clone()), ("DEVICE_NAME", device_name.clone().unwrap_or_default()),
                ("CONFIG", o.config.to_string()), ("INJECT", o.inject.to_string()),
            ];
            // The hook writes files every platform's build reads: one platform at a time runs it and fingerprints.
            let hook_lock = BuildLock::acquire(&build_dir, &root, "pre-build")?;
            if conf.get("PRE_BUILD_HOOK").is_some() {
                writeln!(&log, "==> Running pre-build hook: {}", conf.get("PRE_BUILD_HOOK").unwrap_or_default()).ok();
                self.show_log = true;
                conf.run_hook(&resolved, &log)?;
                self.show_log = false;
            }
            let arguments = fingerprint_arguments(&conf, &xcb);
            let content = content_arguments(&conf, &o, &root, &xcb);
            before = Some(provenance::snapshot(&root, Some(&arguments), Some(&env), Some(&content))?);
            drop(hook_lock);
            // The same sources, packages and arguments as a build already kept for this platform: install that
            // one instead of compiling again. A package that moved (RAVESDK's HEAD) is a different fingerprint.
            if !o.rebuild && !o.unsigned && !mac && input_ipa.is_none() {
                let kept_store = conf.get("APPARITION_BUILD_DIR").map(PathBuf::from)
                    .unwrap_or_else(|| conf.get("XDG_STATE_HOME").map(PathBuf::from).unwrap_or_else(|| home().join(".local/state")).join("apparition/builds"));
                if let Some(fingerprint) = before.as_ref().and_then(|b| b["fingerprint"].as_str()) {
                    let hit = reuse::find(&kept_store, &reuse::Query {
                        fingerprint, content: before.as_ref().and_then(|b| b["content"].as_str()).filter(|_| !o.exact), platform: &platform, configuration: o.config, bundle_id: conf.get("BUILD_BUNDLE_ID"), inject: o.inject, backend: &backend,
                    });
                    let current = profile_path.as_ref().and_then(|p| fs::read(p).ok()).and_then(|b| reuse::profile_info(&b)).map(|p| p.uuid);
                    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|t| t.as_secs() as i64).unwrap_or(0);
                    // Installing needs the profile to carry this device; only keeping a build needs it to be the current, unexpired one.
                    let udid = device.as_ref().map(|d| d.udid.as_str());
                    let fits = hit.as_ref().and_then(|h| reuse::ipa_profile(&h.ipa)).is_some_and(|p| reuse::profile_fits(&p, current.as_deref(), udid, now));
                    if let (Some(hit), true) = (hit, fits) {
                        match device.as_ref() {
                            Some(device) if !no_deploy => {
                                let reuse = Reuse {
                                    o: &o, conf: &conf, device, via, platform: &platform, root: &root, build_dir: &build_dir, work_dir: &pdir, derived_data: &derived_data,
                                    backend: &backend, signed_ipa: pdir.join(format!("{target}-signed.ipa")), log_app, mcp_session,
                                };
                                let state = conf.get("XDG_STATE_HOME").map(PathBuf::from).unwrap_or_else(|| home().join(".local/state"));
                                if let Some(launched) = reuse_kept(&reuse, &hit, &state).await? {
                                    return finish_reused(launched, device);
                                }
                            }
                            _ if no_deploy => {
                                println!("==> Build {} ({}) of {platform} is already kept for these sources: nothing to build (--rebuild to force)",
                                    &hit.build_id[..hit.build_id.len().min(8)], hit.manifest["app"]["build"].as_str().unwrap_or("?"));
                                println!("  {:<12} {}", "Build ID:", hit.build_id);
                                println!("  {:<12} reused: already kept", "Status:");
                                return Ok(());
                            }
                            _ => {}
                        }
                    }
                }
            }
            let xcodebuild = |extra: &[&str]| {
                let mut command = Command::new("xcodebuild");
                command.env_clear().envs(env.iter().map(|(k, v)| (k, v))).current_dir(&root).args(extra).args(&xcb);
                command
            };
            println!("==> Building for {platform} ({}){}...", o.config, if o.inject { " for live patching" } else { "" });
            let _ = std::io::stdout().flush();
            self.show_log = true;
            let packages = macros::packages_dir(&xcb, &derived_data, &root);
            // Macro approvals: resolve first, so what is checked is what gets built, and the build may
            // not move off it.
            let mut approved: &[&str] = &[];
            if let Some(list) = &conf.trusted_macros {
                self.show_log = false;
                let trusted = macros::parse(list)?;
                self.show_log = true;
                run_logged(xcodebuild(&["-resolvePackageDependencies"]).arg("-quiet"), &log, "resolving the Swift packages")?;
                self.show_log = false;
                if macros::check(&packages, &trusted, &conf.label(), &env)? {
                    approved = &["-skipMacroValidation", "-disableAutomaticPackageResolution"];
                }
                self.show_log = true;
            }
            // Not -quiet for --inject: the compiler's command lines in the log are what
            // `inject` replays to compile a patch as the app was compiled.
            let mut command = if o.inject { xcodebuild(&[]) } else { xcodebuild(&["-quiet"]) };
            if let Err(error) = run_logged(command.args(approved).arg("build"), &log, "xcodebuild") {
                let text = String::from_utf8_lossy(&fs::read(&self.log_file).unwrap_or_default()).into_owned();
                let trusted = conf.trusted_macros.as_deref().and_then(|list| macros::parse(list).ok());
                self.hint = macros::refusal_hint(&text, &packages, trusted.as_deref(), &conf.label(), &env);
                return Err(error);
            }
            self.show_log = false;
            println!("  Build succeeded.");

            let settings = locate_product(&mut xcodebuild(&["-showBuildSettings", "-json"]), &target);
            let mut product = settings.as_ref().and_then(|s| s.app.clone());
            if let Some(path) = product.as_ref().filter(|p| !p.is_dir()) {
                eprintln!("WARNING: xcodebuild reported a product that is not on disk: {}", path.display());
                product = None;
            }
            let products = derived_data.join("Build/Products").join(if mac { o.config.to_string() } else { format!("{}-{}", o.config, sdk.unwrap_or("*")) });
            if mac {
                if let Some(file) = settings.as_ref().and_then(|s| s.entitlements.clone()) {
                    let file = if Path::new(&file).is_absolute() { PathBuf::from(file) }
                        else { settings.as_ref().and_then(|s| s.project_dir.clone()).unwrap_or_else(|| root.clone()).join(file) };
                    if !file.is_file() { return Err(format!("Xcode entitlements file not found: {}", file.display())) }
                    mac_entitlements = plist::Value::from_file(&file).ok().and_then(plist::Value::into_dictionary)
                        .ok_or_else(|| format!("{} isn't a readable entitlements file", file.display()))?;
                }
            }
            let product = product
                .or_else(|| Some(products.join(format!("{target}.app"))).filter(|p| p.is_dir()))
                .or_else(|| first_app(&products).inspect(|p| println!("WARNING: {target}.app not found; using {} (product name != TARGET_NAME?)", p.file_name().unwrap_or_default().to_string_lossy())))
                .ok_or_else(|| format!("No .app bundle found in {}", products.display()))?;
            let tool = conf.get("DEBUGTRACE_INJECT_TOOL").map(PathBuf::from)
                .unwrap_or_else(|| home().join("Projects/DebugTrace/Tools/debugtrace-inject/debugtrace-inject"));
            if o.inject {
                if !tool.is_file() {
                    return Err(format!("--inject needs {} (DebugTrace); set DEBUGTRACE_INJECT_TOOL if it lives elsewhere", tool.display()));
                }
                let dir = build_dir.join("inject");
                run_logged(Command::new(&tool).arg("capture").arg("--log").arg(&self.log_file).arg("--out").arg(&dir).arg("--root").arg(&root)
                    .arg("--app-module").arg(&target).arg("--products").arg(product.parent().unwrap_or(&product))
                    .arg("--scope").arg(conf.get("INJECT_SCOPE").unwrap_or("all")).arg("--backend").arg(&backend)
                    .arg("--optimization-records").arg(derived_data.join("Build/Intermediates.noindex")), &log, "recording the build for live patching")?;
                inject_dir = Some(dir);
            }
            after = Some(provenance::snapshot(&root, Some(&arguments), Some(&env), Some(&content))?);
            // An earlier build-and-sign embedded the patch runtime in DerivedData's product itself.
            let _ = fs::remove_file(product.join("Frameworks/DebugTraceInject.dylib"));
            let _ = fs::remove_file(product.join("Contents/Frameworks/DebugTraceInject.dylib"));
            let packaged = if mac {
                // Named after the product, not TARGET_NAME (OneirosDesktop builds Oneiros.app).
                let copy = build_dir.join(format!("{}-macOS.app", product.file_stem().unwrap_or_default().to_string_lossy()));
                let _ = fs::remove_dir_all(&copy);
                clone_tree(&product, &copy)?;
                mac_app = Some(copy.clone());
                copy
            } else {
                let payload = pdir.join("Payload");
                let _ = fs::remove_dir_all(&payload);
                fs::create_dir_all(&payload).map_err(|e| e.to_string())?;
                clone_tree(&product, &payload)?;
                payload.join(product.file_name().unwrap_or_default())
            };
            if let Some(dir) = &inject_dir {
                let frameworks = if mac { packaged.join("Contents/Frameworks") } else { packaged.join("Frameworks") };
                fs::create_dir_all(&frameworks).map_err(|e| e.to_string())?;
                run_logged(Command::new(&tool).arg("runtime").arg("--dir").arg(dir).arg("--out").arg(frameworks.join("DebugTraceInject.dylib")),
                    &log, "building the live-patching runtime")?;
            }
            if !mac {
                zip_payload(&pdir, &unsigned_ipa, &log)?;
            }
            app_path = Some(product);
        }

        // Step 4: the app to sign, in the scratch folder.
        let unpack = work.0.join("unpack");
        fs::create_dir_all(&unpack).map_err(|e| e.to_string())?;
        if sign_only {
            let ipa = input_ipa.clone().unwrap_or_else(|| unsigned_ipa.clone());
            if !ipa.is_file() { return Err(format!("IPA not found at {}", ipa.display())) }
            run_logged(Command::new("/usr/bin/unzip").arg("-qo").arg(&ipa).arg("-d").arg(&unpack), &log, "unzip")?;
        } else if !mac {
            clone_tree(&pdir.join("Payload"), &unpack)?;
        }
        // A Mac app is signed where it is kept; a mobile one in the scratch folder, then zipped.
        let app = match &mac_app { Some(app) => app.clone(), None => first_app(&unpack.join("Payload")).ok_or("No .app found in IPA")? };
        let info_path = bundle::info_path(&app);
        let info = bundle::read_info(&info_path)?;
        let original_bundle_id = bundle::string(&info, "CFBundleIdentifier").unwrap_or_default();

        // Step 4.1: never sign a bundle built for another platform.
        if let Some(expected) = sdk {
            let mut built = bundle::string(&info, "DTPlatformName");
            let ipad = info.get("UIDeviceFamily").and_then(plist::Value::as_array)
                .is_some_and(|f| f.iter().any(|v| v.as_unsigned_integer() == Some(2)));
            if input_ipa.is_some() && built.as_deref() == Some("iphoneos") && expected == "xros" && ipad {
                println!("==> iPad build on a visionOS device: it will run in iPad compatibility mode.");
                built = Some(expected.into());
            }
            if let Some(built) = built.filter(|b| b != expected) {
                return Err(format!(
                    "this bundle was built for '{built}', but the requested platform is '{platform}' (SDK '{expected}').\n       Bundle: {}\n       {}",
                    app.file_name().unwrap_or_default().to_string_lossy(),
                    if sign_only { "This run re-signs an existing IPA; that IPA is from another platform's build.".to_string() }
                    else { format!("Stale DerivedData product: remove {}/Build/Products and rebuild.", derived_data.display()) }
                ));
            }
        }

        // Step 4.5: bundle IDs, per bundle (a command-line PRODUCT_BUNDLE_IDENTIFIER would hit
        // every target). An --ipa keeps its own unless the caller set one.
        let bundle_id = if input_ipa.is_some() && caller_bundle_id.is_none() { original_bundle_id.clone() }
            else { conf.get("BUILD_BUNDLE_ID").map(String::from).unwrap_or_else(|| original_bundle_id.clone()) };
        let (has_debugtrace, has_server) = bundle::links_debugtrace(&app, &info);
        bundle::set_string(&info_path, "CFBundleIdentifier", &bundle_id)?;
        let appex = bundle::extension(&app);
        let mut extension_id = None;
        if let Some(appex) = &appex {
            let plist = appex.join("Info.plist");
            if input_ipa.is_some() && caller_bundle_id.is_none() && conf.get("APPEX_BUNDLE_ID").is_none() {
                extension_id = bundle::string(&bundle::read_info(&plist)?, "CFBundleIdentifier");
            } else {
                let id = conf.get("APPEX_BUNDLE_ID").map(String::from).unwrap_or_else(|| format!("{bundle_id}.broadcast"));
                bundle::set_string(&plist, "CFBundleIdentifier", &id)?;
                extension_id = Some(id);
            }
        }
        let mut watch = bundle::watch_app(&app);
        let mut watch_id = watch.as_ref().and_then(|w| bundle::read_info(&w.join("Info.plist")).ok()).and_then(|i| bundle::string(&i, "CFBundleIdentifier"));
        if o.omit_watch {
            if let Some(watch_dir) = watch.take() {
                fs::remove_dir_all(&watch_dir).map_err(|e| format!("couldn't remove bundled watch app {}: {e}", watch_dir.display()))?;
                let container = app.join("Watch");
                if container.is_dir() && fs::read_dir(&container).ok().is_some_and(|mut d| d.next().is_none()) {
                    let _ = fs::remove_dir(&container);
                }
                println!("==> Omitted bundled watchOS app ({})", watch_id.as_deref().unwrap_or("Watch"));
                watch_id = None;
            }
        }

        // This build's own id, which the device reports back (the git state below is shared by every
        // build of the same sources, so it can't say which build is installed).
        bundle::set_string(&info_path, "ApparitionBuildID", &build_id)?;

        // Step 4.6: the source commit as the build number, for any inventory to show.
        let mut git_stamp = String::new();
        // What made the stamp -dirty, for the report (the snapshot moves into the manifest).
        let mut uncommitted = Vec::new();
        if let Some(before) = &before {
            git_stamp = provenance::stamp(before, &root)?;
            if git_stamp.ends_with("-dirty") { uncommitted = provenance::dirty_sources(before) }
            if !git_stamp.is_empty() {
                bundle::set_string(&info_path, "CFBundleVersion", &git_stamp)?;
                for other in [&appex, &watch].into_iter().flatten() {
                    bundle::set_string(&other.join("Info.plist"), "CFBundleVersion", &git_stamp)?;
                }
            }
        }

        // Step 4.7: a DebugTrace app's own trace key and debug-server token.
        let state = conf.get("XDG_STATE_HOME").map(PathBuf::from).unwrap_or_else(|| home().join(".local/state"));
        let mut credential = None;
        if has_debugtrace {
            let ledger = conf.get("DEBUGTRACE_KEY_DIR").map(PathBuf::from).unwrap_or_else(|| state.join("debugtrace/keys"));
            let branch = Command::new("git").arg("-C").arg(&root).args(["rev-parse", "--abbrev-ref", "HEAD"]).stderr(Stdio::null()).output()
                .ok().filter(|o| o.status.success()).map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string()).unwrap_or_default();
            let upload = conf.get("DEBUGTRACE_UPLOAD_URL");
            let entry = bundle::LedgerEntry { bundle_id: &bundle_id, platform: &platform, configuration: o.config, project: &root, branch: &branch, device: device_name.as_deref().unwrap_or("") };
            let made = bundle::embed_credential(&app, &build_id, has_server && conf.get("DEBUGTRACE_SERVER") != Some("off"), upload, &ledger, entry)?;
            println!("==> Trace key {}{}", made.key_id, upload.map(|u| format!(" (uploads to {u})")).unwrap_or_default());
            if made.command_token.is_some() {
                bundle::add_debug_server_keys(&app)?;
                println!("==> Debug server on every launch (attach with the apps MCP tools or the Apparition Store page)");
            }
            credential = Some(made);
        }

        // Steps 5 and 6: sign with the conf's certificate and profiles, through the core.
        let mut signed_count = 0;
        if o.unsigned {
            println!("==> Keeping unsigned IPA for device-side signing");
        } else if mac {
            println!("==> Signing...");
            let signing = work.0.join("signing");
            let p12 = fs::read(conf.get("DEV_P12_PATH").unwrap_or_default()).map_err(|e| format!("couldn't read the .p12: {e}"))?;
            let password = conf.get("DEV_P12_PASSWORD").or(conf.get("P12_PASSWORD")).unwrap_or_default().to_string();
            let identity = api::import_identity(&signing, &p12, password).map_err(|e| format!("No code-signing identity in {} (is the password correct?): {}", conf.get("DEV_P12_PATH").unwrap_or_default(), api::describe(&e)))?;
            let identity_id = identity["identity"]["id"].as_str().ok_or("the imported certificate has no id")?.to_string();
            api::sign_mac_app(&signing, &identity_id, &app, mac_entitlements.clone()).map_err(|e| format!("Signing failed: {}", api::describe(&e)))?;
            signed_count = signed_items(&app);
        } else {
            println!("==> Signing...");
            let signing = work.0.join("signing");
            let p12 = fs::read(conf.get("DEV_P12_PATH").unwrap_or_default()).map_err(|e| format!("couldn't read the .p12: {e}"))?;
            let password = conf.get("DEV_P12_PASSWORD").or(conf.get("P12_PASSWORD")).unwrap_or_default().to_string();
            let identity = api::import_identity(&signing, &p12, password).map_err(|e| format!("No code-signing identity in {} (is the password correct?): {}", conf.get("DEV_P12_PATH").unwrap_or_default(), api::describe(&e)))?;
            let identity_id = identity["identity"]["id"].as_str().ok_or("the imported certificate has no id")?.to_string();
            let main_profile = fs::read(profile_path.as_ref().unwrap()).map_err(|e| e.to_string())?;
            let imported = api::import_profile(&signing, main_profile.clone(), None).map_err(|e| api::describe(&e))?;
            let profile_uuid = imported["profile"]["uuid"].as_str().ok_or("the profile has no UUID")?.to_string();
            for extra in [&appex_profile, &watch_profile].into_iter().flatten() {
                api::import_profile(&signing, fs::read(extra).map_err(|e| e.to_string())?, None).map_err(|e| api::describe(&e))?;
            }
            let (udid, core) = match &device {
                Some(d) => (d.udid.clone(), d.platform),
                None => (
                    profile_devices(&main_profile).into_iter().next().ok_or("the profile lists no devices to sign for")?,
                    core_platform(&platform).ok_or_else(|| format!("apparition build can't sign for {platform}"))?,
                ),
            };
            let reply = api::sign_offline_keeping(&signing, app.clone(), &identity_id, Some(&profile_uuid), &udid, o.strip_extensions, None, profile_keychain_groups(&main_profile), core)
                .map_err(|e| format!("Signing failed: {}", api::describe(&e)))?;
            if let Some(stripped) = reply["strippedExtensions"].as_array().filter(|s| !s.is_empty()) {
                let names: Vec<&str> = stripped.iter().filter_map(|v| v.as_str()).collect();
                println!("==> Removed extensions no profile covers: {}", names.join(", "));
            }
            writeln!(&log, "==> Signed with profile {} ({})", reply["profileName"].as_str().unwrap_or("?"), reply["profile"].as_str().unwrap_or("?")).ok();
            signed_count = signed_items(&app);
        }

        // Step 7: repack (a Mac app stays the signed .app).
        let signed_ipa = pdir.join(format!("{target}-{}.ipa", if o.unsigned { "unsigned" } else { "signed" }));
        let artifact = match &mac_app {
            Some(app) => app.clone(),
            None => { zip_payload(&unpack, &signed_ipa, &log)?; signed_ipa.clone() }
        };

        // Step 8.5: keep the dSYMs and the build before anything is installed.
        let mut symbols = None;
        if has_debugtrace && !sign_only {
            if let Some(product) = &app_path {
                let archive = conf.get("DEBUGTRACE_DSYM_DIR").map(PathBuf::from).unwrap_or_else(|| state.join("debugtrace/dsyms"));
                let build_number = bundle::read_info(&info_path).ok().and_then(|i| bundle::string(&i, "CFBundleVersion")).unwrap_or_default();
                match keep::archive_dsyms(keep::Symbols {
                    archive: &archive, products: product.parent().unwrap_or(product), app: product, build_id: &build_id,
                    key_id: credential.as_ref().map(|c| c.key_id.as_str()).unwrap_or(""), bundle_id: &bundle_id,
                    device: device_name.as_deref().unwrap_or("local"), build: &build_number, platform: &platform, configuration: o.config,
                }) {
                    Ok(path) => symbols = path,
                    Err(e) => eprintln!("WARNING: could not keep the dSYMs of this build: {e}"),
                }
            }
        }
        let fingerprint = before.as_ref().and_then(|b| b["fingerprint"].as_str().map(String::from));
        let store = conf.get("APPARITION_BUILD_DIR").map(PathBuf::from).unwrap_or_else(|| state.join("apparition/builds"));
        let manifest = keep::publish(keep::Publish {
            store: &store, app: &app, artifact: &artifact, project: &root, before, after, build_id: &build_id,
            key_id: credential.as_ref().map(|c| c.key_id.as_str()), platform: &platform, configuration: o.config,
            original_bundle_id: &original_bundle_id, symbols: symbols.as_deref(),
            signing: if o.unsigned && !mac { profile_path.as_ref().and_then(|p| fs::read(p).ok()).as_deref().and_then(signing_hint) } else { None },
            deploy: (!o.unsigned && !mac && !sign_only).then(|| serde_json::json!({
                "inject": o.inject, "backend": backend, "hasDebugtrace": has_debugtrace, "hasServer": has_server,
                "appName": bundle::read_info(&info_path).ok().and_then(|i| bundle::string(&i, "CFBundleDisplayName").or_else(|| bundle::string(&i, "CFBundleName"))),
                "profileUuid": profile_path.as_ref().and_then(|p| fs::read(p).ok()).and_then(|b| reuse::profile_info(&b)).map(|p| p.uuid),
            })),
        }).map_err(|e| format!("Build manifest: {e}"))?;
        // Age out old kept builds: each platform keeps its newest however old (never infinite otherwise).
        {
            let days = keep::max_age_days(conf.get("APPARITION_BUILD_MAX_AGE_DAYS").or(std::env::var("APPARITION_BUILD_MAX_AGE_DAYS").ok().as_deref()));
            let dsyms = conf.get("DEBUGTRACE_DSYM_DIR").map(PathBuf::from).unwrap_or_else(|| state.join("debugtrace/dsyms"));
            let pruned = keep::prune(&store, &dsyms, days, &std::collections::BTreeSet::from([build_id.clone()]), false);
            if !pruned.removed.is_empty() {
                println!("==> Aged out {} kept build(s) older than {days} days ({} MB); each platform keeps its newest", pruned.removed.len(), pruned.freed_bytes / 1_000_000);
            }
        }
        // Said now, not only in the report: the Store ties the kept build to its job by this line.
        println!("  {:<12} {build_id}", "Build ID:");
        let _ = std::io::stdout().flush();

        // Step 9: install, over Apparition's own pairing (or Xcode's devicectl).
        let mut installed = false;
        let mut launch_via = via;
        if !no_deploy {
            let device = device.as_ref().ok_or("no device to install to")?;
            println!("==> Installing to {}...", device.name);
            let _ = std::io::stdout().flush();
            let outcome = install_ipa(device, via, &signed_ipa, &bundle_id, &git_stamp, &build_id, sign_only).await?;
            launch_via = outcome;
            installed = true;
            if !sign_only && !mac && !o.unsigned && !git_stamp.is_empty() {
                let record = serde_json::json!({
                    "format": "apparition-deploy/1", "fingerprint": fingerprint,
                    "buildId": build_id, "build": git_stamp, "bundleId": bundle_id, "udid": device.udid, "platform": platform,
                    "configuration": o.config, "inject": o.inject, "backend": backend, "keyId": credential.as_ref().map(|c| c.key_id.clone()),
                    "hasDebugtrace": has_debugtrace, "hasServer": has_server, "signedIpaSha256": file_digest(&signed_ipa).ok().map(|d| d.0),
                    "appName": bundle::read_info(&info_path).ok().and_then(|i| bundle::string(&i, "CFBundleDisplayName").or_else(|| bundle::string(&i, "CFBundleName"))),
                });
                let _ = fs::remove_file(pdir.join("last-deploy.json"));
                if record["fingerprint"].is_string() {
                    fs::write(pdir.join("last-deploy.json"), record.to_string()).map_err(|e| format!("couldn't record the install: {e}"))?;
                }
            }
        }

        // Step 10: launch.
        let app_log = build_dir.join("device-console.log");
        let pidfile = build_dir.join("device-console.pid");
        let mut launched = Launched::None;
        if o.run {
            let device = device.as_ref().ok_or("no device to launch on")?;
            let app_name = bundle::read_info(&info_path).ok().and_then(|i| bundle::string(&i, "CFBundleDisplayName").or_else(|| bundle::string(&i, "CFBundleName")));
            let spec = Launch {
                o: &o, device, via: launch_via, bundle_id: &bundle_id, app_name, log_app, mcp_session, has_debugtrace, has_server,
                command_token: credential.as_ref().and_then(|c| c.command_token.clone()), key_id: credential.as_ref().map(|c| c.key_id.as_str()),
                inject_dir: inject_dir.as_deref(), platform: &platform, root: &root, build_dir: &build_dir, state: &state,
            };
            launched = launch_app(&spec).await.unwrap_or_else(Launched::Failed);
            // The device must be running the build just installed: relaunch once if it is not, and never report
            // a launch of the previous build as a success.
            if installed && !sign_only && !git_stamp.is_empty() && !matches!(launched, Launched::None | Launched::Failed(_)) {
                if let Some(paired) = &device.paired {
                    if let Err(first) = verify_running_build(paired, &bundle_id, &git_stamp, &build_id).await {
                        println!("    {first}; relaunching once...");
                        launched = launch_app(&spec).await.unwrap_or_else(Launched::Failed);
                        if !matches!(launched, Launched::Failed(_)) {
                            if let Err(second) = verify_running_build(paired, &bundle_id, &git_stamp, &build_id).await {
                                eprintln!("WARNING: {} is running the PREVIOUS build of {bundle_id}: {second}. Quit and reopen the app on the device (then `apparition build --run` again if it persists).", device.name);
                                launched = Launched::Failed(format!("{second}: the device is running the previous build. Quit and reopen {bundle_id} on {}", device.name));
                            }
                        }
                    }
                }
            }
        }

        // The report, as build-and-sign prints it.
        let line = |label: &str, value: &str| println!("  {label:<12} {value}");
        println!();
        println!("=================== Install Report ====================");
        line("App:", &bundle_id);
        if let Some(id) = &extension_id { line("Extension:", id) }
        if let Some(id) = &watch_id { line("Watch:", id) }
        if !git_stamp.is_empty() { line("Build:", &git_stamp) }
        // -dirty says only that something wasn't committed: name it, packages included (a clean
        // app checkout still builds -dirty against a package with stray files).
        if !uncommitted.is_empty() {
            for (index, (name, what)) in uncommitted.iter().enumerate() {
                line(if index == 0 { "Uncommitted:" } else { "" }, &format!("{name}: {what}"));
            }
            line("", "(commit these, or add build output to that repo's .gitignore, for a clean build number)");
        }
        line("Build ID:", &build_id);
        line("Manifest:", &manifest.display().to_string());
        line("Config:", o.config);
        line("Signed:", &format!("{signed_count} items"));
        if mac {
            line("App path:", &artifact.display().to_string());
            line("Next step:", "copy this .app wherever you want");
        } else {
            line("IPA:", &signed_ipa.display().to_string());
        }
        let device_label = device.as_ref().map(|d| d.name.clone()).or(device_name.clone()).unwrap_or_default();
        if installed { line("Status:", &format!("✓ installed on {device_label}")) }
        else if !mac { line("Status:", &format!("not deployed (install with: apparition push '{}' --device <name>)", signed_ipa.display())) }
        let launch_failed = match &launched { Launched::Failed(why) => Some(why.clone()), _ => None };
        match launched {
            Launched::None => {}
            Launched::Run => line("Launched:", &format!("✓ running on {device_label}")),
            Launched::Failed(why) => line("Launched:", &format!("✗ {why}")),
            Launched::Jit => {
                line("Launched:", &format!("✓ running on {device_label}, JIT served by Apparition"));
                line("JIT log:", &app_log.display().to_string());
                line("Stop JIT:", &format!("kill $(cat {})  (detaches; the app keeps running)", pidfile.display()));
            }
            Launched::Log { debug_api, note } => {
                line("Launched:", &format!("✓ running on {device_label} with console attached"));
                if o.jit { line("JIT:", "served by Apparition for as long as the console runs") }
                line("App log:", &app_log.display().to_string());
                line("Stop log:", &format!("kill $(cat {})", pidfile.display()));
                if let Some(url) = debug_api { line("Debug API:", &format!("{url}  (agents: the `apps` MCP tools)")) }
                else if let Some(note) = note { line("Debug API:", &note) }
            }
        }
        println!("=========================================================");
        if let Some(why) = launch_failed {
            EXIT_CODE.store(LAUNCH_FAILED, std::sync::atomic::Ordering::SeqCst);
            return Err(why);
        }
        Ok(())
    }
}

/// The exit status of a build that installed but couldn't launch (the Store notes it as built
/// and installed, with a warning). Any other failure is 1.
pub const LAUNCH_FAILED: u8 = 3;
static EXIT_CODE: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);

/// The status a failed `apparition build` exits with, when it isn't 1.
pub fn exit_code() -> Option<u8> {
    Some(EXIT_CODE.load(std::sync::atomic::Ordering::SeqCst)).filter(|c| *c != 0)
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_platform_is_spelled_canonically_whatever_case_it_was_typed_in() {
        for (typed, canonical) in [("tvos", "tvOS"), ("TVOS", "tvOS"), ("tvOS", "tvOS"), ("visionos", "visionOS"), ("XROS", "visionOS"),
                                   ("ios", "iOS"), ("ipad", "iPad"), ("watchos", "watchOS"), ("MACOS", "macOS")] {
            assert_eq!(super::canonical_platform(typed), canonical, "{typed}");
        }
        assert_eq!(super::canonical_platform("something-new"), "something-new");
    }

    #[test]
    fn the_install_route_is_chosen_or_falls_back_on_transport_errors_only() {
        assert_eq!(Via::parse("auto"), Ok(Via::Auto));
        assert_eq!(Via::parse("Apparition"), Ok(Via::Apparition));
        assert_eq!(Via::parse("devicectl"), Ok(Via::Devicectl));
        assert!(Via::parse("ota").is_err());
        assert!(is_transport_error("Install through Apparition failed:\n    Install failed\n    device socket io failed"));
        assert!(is_transport_error("AVP didn't answer: timed out"));
        assert!(!is_transport_error("Install failed: ApplicationVerificationFailed: profile doesn't include this device"));
        let o = parse(&["--via".to_string(), "devicectl".to_string()]).unwrap().unwrap();
        assert_eq!(o.via, Some(Via::Devicectl));
    }

    use super::*;

    fn installed(build: &str, build_id: Option<&str>) -> api::InstalledApp {
        api::InstalledApp { bundle_id: "com.example.app".into(), name: "App".into(), version: None, build: Some(build.into()), build_id: build_id.map(String::from) }
    }

    #[test]
    fn only_the_build_with_this_ones_id_counts_as_installed() {
        assert!(build_applied(Some(&installed("abc123-dirty", Some("new-id"))), "new-id"));
        // The same sources built another way (a Release over which a Debug build is installed): same
        // build number, different build. This was reported as installed and the old one launched.
        assert!(!build_applied(Some(&installed("abc123-dirty", Some("old-release-id"))), "new-id"));
        // An app from before the stamp can't be this build.
        assert!(!build_applied(Some(&installed("abc123-dirty", None)), "new-id"));
        assert!(!build_applied(None, "new-id"));
    }

    #[tokio::test]
    async fn polling_stops_when_the_build_lands_or_time_runs_out() {
        let seen = std::sync::atomic::AtomicU32::new(0);
        let landed = poll_until(Duration::from_secs(5), Duration::from_millis(5), |round| {
            seen.store(round, std::sync::atomic::Ordering::SeqCst);
            async move { round == 3 }
        }).await;
        assert!(landed);
        assert_eq!(seen.load(std::sync::atomic::Ordering::SeqCst), 3);
        assert!(!poll_until(Duration::from_millis(30), Duration::from_millis(10), |_| async { false }).await);
    }

    #[test]
    fn flags_parse_as_build_and_sign_s() {
        let args = |list: &[&str]| list.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let o = parse(&args(&["--debug", "--log", "--set", "A=B", "--device", "AVP", "--inject-backend", "apparition"])).unwrap().unwrap();
        assert_eq!(o.config, "Debug");
        assert!(o.run && o.log && o.inject && !o.log_all);
        assert_eq!(o.settings, ["A=B"]);
        assert_eq!(o.device.as_deref(), Some("AVP"));
        assert_eq!(o.inject_backend.as_deref(), Some("apparition"));
        let o = parse(&args(&["--ipa", "x.ipa", "--no-mcp", "--unsigned"])).unwrap().unwrap();
        assert!(o.sign_only && o.no_deploy && o.unsigned && o.mcp == Some(false));
        assert!(parse(&args(&["--help"])).unwrap().is_none());
        let o = parse(&args(&["--run", "--rebuild"])).unwrap().unwrap();
        assert!(o.run && o.rebuild);
        assert!(parse(&args(&["--plan"])).unwrap().unwrap().plan);
        assert!(parse(&args(&["--distribution"])).unwrap_err().contains("--distribution isn't supported"));
        let o = parse(&args(&["--profile", "p.mobileprovision", "--sign-dylib", "a.dylib", "b.dylib"])).unwrap().unwrap();
        assert_eq!(o.sign_dylibs, [PathBuf::from("a.dylib"), PathBuf::from("b.dylib")]);
        assert!(parse(&args(&["--sign-dylib"])).unwrap_err().contains("needs the files"));
        assert!(parse(&args(&["--bogus"])).unwrap_err().contains("Unknown option"));
        assert!(parse(&args(&["--set"])).unwrap_err().contains("needs a value"));
        let o = parse(&args(&["--omit-watch", "--strip-extensions"])).unwrap().unwrap();
        assert!(o.omit_watch && o.strip_extensions);
    }

    #[test]
    fn watchos_resolves_to_ios_platform_and_devicectl_json_parses() {
        assert_eq!(core_platform("watchOS"), Some(Platform::IOS));
        assert_eq!(core_platform("watchos"), Some(Platform::IOS));
        let json = br#"{
            "result": {
                "devices": [
                    {
                        "identifier": "SIM-1",
                        "deviceProperties": { "name": "iWatch" },
                        "hardwareProperties": { "udid": "SIM-UDID", "platform": "watchOS", "reality": "simulated" }
                    },
                    {
                        "identifier": "C43FC8B3-D0EA-5E39-B794-BD5B3732570E",
                        "deviceProperties": { "name": "iWatch" },
                        "hardwareProperties": { "udid": "00008310-001613403A00E01E", "platform": "watchOS", "reality": "physical" }
                    }
                ]
            }
        }"#;
        let by_name = parse_devicectl_device(json, "iwatch", "watchOS").unwrap();
        assert_eq!(by_name.name, "iWatch");
        assert_eq!(by_name.udid, "00008310-001613403A00E01E");
        assert_eq!(by_name.platform, Platform::IOS);
        assert!(by_name.paired.is_none());
        let by_udid = parse_devicectl_device(json, "00008310-001613403A00E01E", "watchOS").unwrap();
        assert_eq!(by_udid.name, "iWatch");
        assert!(parse_devicectl_device(json, "missing", "watchOS").is_err());
    }

    #[test]
    fn noise_never_counts_as_the_error() {
        assert!(is_noise("2026 DTDKRemoteDeviceConnection: failed error: x"));
        assert!(is_noise("  12  DTDeviceKitBase  0x0001 error:"));
        assert!(is_noise("3 libdispatch.dylib error:"));
        assert!(!is_noise("/p/App.swift:3:1: error: cannot find 'x' in scope"));
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("log");
        fs::write(&log, "ok\n/p/A.swift:1:1: error: nope\n4 IDEFoundation error: noise\n** BUILD FAILED **\n").unwrap();
        assert_eq!(log_excerpt(&log).unwrap(), "/p/A.swift:1:1: error: nope\n** BUILD FAILED **");
        fs::write(&log, "fine\n").unwrap();
        assert_eq!(log_excerpt(&log), None);
    }

    #[test]
    fn dates_are_utc_and_well_formed() {
        let now = utc_now();
        assert_eq!(now.seconds.len(), 20);
        assert!(now.seconds.ends_with('Z') && now.millis.ends_with('Z') && now.offset.ends_with("+00:00"));
        assert_eq!(&now.seconds[..19], &now.offset[..19]);
        let id = new_build_id();
        assert_eq!(id.len(), 32);
        assert_eq!(&id[12..13], "4");
    }

    #[test]
    fn a_profile_s_devices_come_out_of_its_envelope() {
        let profile = b"\x30\x80junk<?xml version=\"1.0\"?><plist version=\"1.0\"><dict><key>ProvisionedDevices</key><array><string>00008112-A</string><string>B</string></array></dict></plist>\x00\x00tail";
        assert_eq!(profile_devices(profile), ["00008112-A", "B"]);
        assert!(profile_devices(b"nothing").is_empty());
        let wildcard = b"<?xml version=\"1.0\"?><plist version=\"1.0\"><dict><key>Entitlements</key><dict><key>keychain-access-groups</key><array><string>TEAM.*</string><string>com.apple.token</string></array></dict></dict></plist>";
        let kept = profile_keychain_groups(wildcard).unwrap();
        let groups: Vec<&str> = kept["keychain-access-groups"].as_array().unwrap().iter().filter_map(|v| v.as_string()).collect();
        assert_eq!(groups, ["TEAM.*", "com.apple.token"]);
    }

    #[test]
    fn a_static_ipa_is_never_taken_from_build() {
        let dir = tempfile::tempdir().unwrap();
        let build = dir.path().join("build");
        fs::create_dir_all(&build).unwrap();
        fs::create_dir_all(dir.path().join("iOS/out")).unwrap();
        fs::write(build.join("App-signed.ipa"), "old").unwrap();
        assert_eq!(find_static_ipa(dir.path(), &build), None);
        fs::write(dir.path().join("iOS/out/App.IPA"), "new").unwrap();
        assert_eq!(find_static_ipa(dir.path(), &build), Some(dir.path().join("iOS/out/App.IPA")));
    }

    #[test]
    fn a_second_build_waits_for_the_lock_and_a_dead_holder_s_is_taken() {
        let dir = tempfile::tempdir().unwrap();
        let lock_dir = dir.path().join(".build-and-sign.lock");
        fs::create_dir(&lock_dir).unwrap();
        // A pid that isn't running, or isn't a build: stale.
        fs::write(lock_dir.join("pid"), "999999\n").unwrap();
        let lock = BuildLock::acquire(dir.path(), dir.path(), "build-and-sign").unwrap();
        assert_eq!(fs::read_to_string(lock_dir.join("pid")).unwrap().trim(), std::process::id().to_string());
        drop(lock);
        assert!(!lock_dir.exists());
    }

    #[test]
    fn the_prune_keeps_a_derived_data_tree_a_build_is_using() {
        let dir = tempfile::tempdir().unwrap();
        let tree = |name: &str| {
            let t = dir.path().join(name);
            fs::create_dir_all(t.join("Build/Products")).unwrap();
            fs::create_dir_all(t.join("Build/Intermediates.noindex")).unwrap();
            fs::write(t.join("Info.plist"), "").unwrap();
            t
        };
        let stale = tree("dd-old");
        let touched = tree("dd-touched");
        fs::write(touched.join(".in-use"), "").unwrap();
        let live = tree("dd-live");
        fs::write(live.join(".in-use"), format!("{}\n", std::process::id())).unwrap();
        let dead = tree("dd-dead");
        fs::write(dead.join(".in-use"), "999999\n").unwrap();
        let named = tree("dd-raw");
        let kept = tree("DerivedData-ios");
        let kept_inject = tree("DerivedData-inject");
        let shared_before_per_platform = tree("DerivedData");
        prune_derived_data(dir.path(), || {
            vec!["/Applications/Xcode.app/Contents/Developer/usr/bin/xcodebuild build-for-testing -derivedDataPath build/dd-raw -quiet".into()]
        });
        assert!(!stale.exists(), "nothing holds it");
        assert!(touched.exists(), "an empty .in-use holds it for the lease");
        assert!(live.exists(), "its .in-use names a running pid");
        assert!(!dead.exists(), "the pid its .in-use names is gone");
        assert!(named.exists(), "a running build names it on its command line");
        assert!(kept.exists() && kept_inject.exists(), "build-and-sign's own per-platform caches");
        assert!(!shared_before_per_platform.exists(), "the one DerivedData every platform used to share is legacy now");
    }

    #[test]
    fn a_running_command_names_a_tree_by_its_absolute_or_build_relative_path() {
        let tree = Path::new("/Users/x/Projects/App/build/dd-mac");
        let names = |line: &str| named_by(tree, &[line.to_string()]);
        assert!(names("xcodebuild -derivedDataPath /Users/x/Projects/App/build/dd-mac build"));
        assert!(names("xcodebuild -derivedDataPath build/dd-mac/ build"));
        assert!(names("swift build --scratch-path=build/dd-mac"));
        assert!(names("xcodebuild -derivedDataPath ../App/build/dd-mac"));
        assert!(!names("xcodebuild -derivedDataPath build/dd-mac2"));
        assert!(!names("xcodebuild -derivedDataPath build/DerivedData"));
    }
}
