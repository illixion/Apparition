//! Android devices over ADB, for the desktop front ends: installing APKs and basic troubleshooting.
//! A Quest is one such device.
//!
//! Two ways in. An installed `adb` (platform-tools) runs a server that owns USB, so cabled devices go
//! through it. A device listening on the network (after `enable_wifi`) is also reached directly, with no
//! `adb` installed. USB without `adb` isn't offered: the usual Rust route links libusb, which is LGPL.
//!
//! Every call blocks. Nothing here uninstalls or clears an app: that deletes its data.

use std::{
    io::{Read, Write},
    net::{Ipv4Addr, SocketAddr, SocketAddrV4, TcpStream, ToSocketAddrs},
    path::{Path, PathBuf},
    time::Duration,
};

use adb_client::{ADBDeviceExt, RebootType, server::ADBServer, server_device::ADBServerDevice, tcp::ADBTcpDevice};
use rootcause::prelude::*;
use serde::Serialize;

/// Where `adb tcpip` listens.
pub const PORT: u16 = 5555;
const SERVER: SocketAddrV4 = SocketAddrV4::new(Ipv4Addr::LOCALHOST, 5037);
const REACH: Duration = Duration::from_secs(3);

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Device {
    /// What `open` takes: the serial `adb` shows, or `host:port` for a network device.
    pub id: String,
    pub name: String,
    pub network: bool,
    /// "ready", "unauthorized" (the prompt on the device is unanswered) or "offline".
    pub state: &'static str,
    /// An address kept here, which can be forgotten.
    pub saved: bool,
}

#[derive(Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Info {
    pub manufacturer: String,
    pub model: String,
    pub android: String,
    pub battery: Option<u8>,
    pub charging: bool,
    pub storage_free: Option<u64>,
    pub storage_total: Option<u64>,
    /// Its Wi-Fi address, when it is on Wi-Fi.
    pub address: Option<String>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct App {
    pub package: String,
    pub version: String,
}

/// The Android devices known here: those an `adb` server sees, and the network addresses kept in `dir`.
pub fn devices(dir: &Path) -> Vec<Device> {
    let mut found: Vec<Device> = Vec::new();
    let saved = saved(dir);
    if let Some(mut server) = server()
        && let Ok(list) = server.devices_long()
    {
        for device in list {
            let id = device.identifier;
            // Wireless-debugging serials are mDNS names; a classic network one is host:port.
            let network = id.contains(':') || id.contains("._adb");
            let state = match device.state.to_string().as_str() {
                "device" => "ready",
                "unauthorized" | "authorizing" => "unauthorized",
                _ => "offline",
            };
            let model = Some(device.model).filter(|m| !m.is_empty() && m != "Unk");
            found.push(Device {
                name: model.map_or_else(|| id.clone(), |m| m.replace('_', " ")),
                saved: saved.iter().any(|s| s.address == id),
                id,
                network,
                state,
            });
        }
    }
    for known in saved {
        if found.iter().any(|d| d.id == known.address) {
            continue;
        }
        let state = if reachable(&known.address).is_ok() { "ready" } else { "offline" };
        found.push(Device { id: known.address, name: known.name, network: true, state, saved: true });
    }
    found
}

/// Connects to `address` (`host` or `host:port`) and keeps it for next time.
pub fn connect(dir: &Path, address: &str) -> Result<Device, Report> {
    let address = with_port(address.trim())?;
    let device = Android::open(dir, &address)?;
    let info = device.info()?;
    let name = if info.model.is_empty() { address.clone() } else { info.model };
    let mut list = saved(dir);
    list.retain(|s| s.address != address);
    list.push(Saved { address: address.clone(), name: name.clone() });
    save(dir, &list)?;
    Ok(Device { id: address, name, network: true, state: "ready", saved: true })
}

pub fn forget(dir: &Path, address: &str) -> Result<(), Report> {
    let mut list = saved(dir);
    list.retain(|s| s.address != address);
    save(dir, &list)
}

#[derive(Serialize, serde::Deserialize)]
struct Saved {
    address: String,
    name: String,
}

fn saved(dir: &Path) -> Vec<Saved> {
    std::fs::read(dir.join("android.json")).ok().and_then(|bytes| serde_json::from_slice(&bytes).ok()).unwrap_or_default()
}

fn save(dir: &Path, list: &[Saved]) -> Result<(), Report> {
    std::fs::create_dir_all(dir)?;
    std::fs::write(dir.join("android.json"), serde_json::to_vec_pretty(list)?)?;
    Ok(())
}

fn with_port(address: &str) -> Result<String, Report> {
    if address.is_empty() || address.chars().any(|c| c.is_whitespace() || c == '/') {
        bail!("Enter the device's IP address.");
    }
    if address.parse::<SocketAddr>().is_ok() {
        return Ok(address.to_string());
    }
    if let Ok(ip) = address.parse::<std::net::IpAddr>() {
        return Ok(SocketAddr::new(ip, PORT).to_string());
    }
    Ok(match address.rsplit_once(':') {
        Some((_, port)) if port.parse::<u16>().is_ok() => address.to_string(),
        _ => format!("{address}:{PORT}"),
    })
}

/// The socket address, once something answers there: adb_client itself waits on a silent host
/// for as long as the system does.
fn reachable(address: &str) -> Result<SocketAddr, Report> {
    for candidate in address.to_socket_addrs().context_with(|| format!("{address} isn't an address"))? {
        if TcpStream::connect_timeout(&candidate, REACH).is_ok() {
            return Ok(candidate);
        }
    }
    bail!("Nothing answers at {address}. Check the device is awake and on this network, and turn Wi-Fi ADB on again if it has restarted.")
}

/// The `adb` program, if installed. An app started from the Finder or Explorer has a bare PATH, so
/// the usual places are looked in too.
fn adb_program() -> Option<PathBuf> {
    let name = if cfg!(windows) { "adb.exe" } else { "adb" };
    let mut dirs: Vec<PathBuf> = std::env::var_os("PATH").map(|path| std::env::split_paths(&path).collect()).unwrap_or_default();
    for variable in ["ANDROID_HOME", "ANDROID_SDK_ROOT"] {
        if let Some(sdk) = std::env::var_os(variable) {
            dirs.push(PathBuf::from(sdk).join("platform-tools"));
        }
    }
    if let Some(home) = dirs::home_dir() {
        dirs.push(home.join("Library/Android/sdk/platform-tools"));
        dirs.push(home.join("Android/Sdk/platform-tools"));
    }
    if let Some(local) = dirs::data_local_dir() {
        dirs.push(local.join("Android/Sdk/platform-tools"));
    }
    if cfg!(unix) {
        dirs.extend(["/opt/homebrew/bin", "/usr/local/bin"].map(PathBuf::from));
    }
    dirs.into_iter().map(|dir| dir.join(name)).find(|path| path.is_file())
}

/// Whether an `adb` is here to reach cabled devices.
pub fn has_adb() -> bool {
    adb_program().is_some()
}

/// The `adb` server: the one running, else one started from the installed `adb`.
fn server() -> Option<ADBServer> {
    let running = TcpStream::connect_timeout(&SERVER.into(), REACH).is_ok();
    let program = adb_program();
    if !running && program.is_none() {
        return None;
    }
    Some(ADBServer::new_from_path(SERVER, program.map(|p| p.to_string_lossy().into_owned())))
}

/// The key a device is asked to trust: `adb`'s own where there is one, so a device that already
/// allows this computer doesn't ask again; else one of ours, made once.
fn key_path(dir: &Path) -> Result<PathBuf, Report> {
    if let Some(theirs) = dirs::home_dir().map(|home| home.join(".android/adbkey"))
        && theirs.is_file()
    {
        return Ok(theirs);
    }
    let ours = dir.join("adbkey");
    if !ours.is_file() {
        use rsa::pkcs8::{EncodePrivateKey, LineEnding};
        let key = rsa::RsaPrivateKey::new(&mut rand::thread_rng(), 2048)?;
        let pem = key.to_pkcs8_pem(LineEnding::LF)?;
        std::fs::create_dir_all(dir)?;
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        options.open(&ours)?.write_all(pem.as_bytes())?;
    }
    Ok(ours)
}

/// An open device.
pub struct Android {
    device: Box<dyn ADBDeviceExt>,
    /// Set when it goes through the `adb` server, which alone can switch a device to Wi-Fi.
    server_id: Option<String>,
}

impl Android {
    pub fn open(dir: &Path, id: &str) -> Result<Self, Report> {
        if let Some(mut server) = server()
            && let Ok(list) = server.devices()
            && let Some(listed) = list.iter().find(|d| d.identifier == id)
        {
            match listed.state.to_string().as_str() {
                "device" => {}
                "unauthorized" | "authorizing" => bail!("Allow debugging on the device (put the headset on), then try again."),
                state => bail!("The device is {state}. Reconnect it and try again."),
            }
            return Ok(Self { device: Box::new(ADBServerDevice::new(id.to_string(), Some(SERVER))), server_id: Some(id.to_string()) });
        }
        if !id.contains(':') {
            bail!("{id} isn't connected.");
        }
        let address = reachable(id)?;
        let device = ADBTcpDevice::new_with_custom_private_key(address, key_path(dir)?)
            .context("Couldn't connect. If the device is asking to allow debugging, allow it and try again")?;
        Ok(Self { device: Box::new(device), server_id: None })
    }

    /// A shell command's output. Android's shell reports failure in the text, not reliably in a status.
    pub fn shell(&self, command: &str) -> Result<String, Report> {
        let mut output = Vec::new();
        self.device.shell_command(command, Some(&mut output), None)?;
        Ok(String::from_utf8_lossy(&output).replace("\r\n", "\n"))
    }

    pub fn info(&self) -> Result<Info, Report> {
        let properties = self.shell("getprop ro.product.manufacturer; getprop ro.product.model; getprop ro.build.version.release")?;
        let mut lines = properties.lines().map(str::trim);
        let mut info = Info {
            manufacturer: lines.next().unwrap_or_default().to_string(),
            model: lines.next().unwrap_or_default().to_string(),
            android: lines.next().unwrap_or_default().to_string(),
            ..Info::default()
        };
        parse_battery(&self.shell("dumpsys battery")?, &mut info);
        if let Some((total, free)) = parse_df(&self.shell("df -k /data")?) {
            (info.storage_total, info.storage_free) = (Some(total), Some(free));
        }
        info.address = parse_inet(&self.shell("ip -f inet addr show wlan0")?);
        Ok(info)
    }

    /// The apps someone installed (with `all`, the system's too).
    pub fn apps(&self, all: bool) -> Result<Vec<App>, Report> {
        let filter = if all { "" } else { " -3" };
        let output = self.shell(&format!(
            "for p in $(pm list packages{filter} | cut -d: -f2); do v=$(dumpsys package $p 2>/dev/null | grep versionName= | head -n1); echo \"@$p ${{v#*versionName=}}\"; done"
        ))?;
        let mut apps: Vec<App> = output
            .lines()
            .filter_map(|line| {
                // The mark keeps a tool's own complaints out of the list.
                let line = line.trim().strip_prefix('@')?;
                let (package, version) = line.split_once(' ').unwrap_or((line, ""));
                is_package(package).then(|| App { package: package.to_string(), version: version.trim().to_string() })
            })
            .collect();
        apps.sort_by(|a, b| a.package.cmp(&b.package));
        Ok(apps)
    }

    /// Installs an APK, or updates the app in place, keeping its data.
    pub fn install(&self, apk: &Path) -> Result<(), Report> {
        if !apk.extension().is_some_and(|e| e.eq_ignore_ascii_case("apk")) {
            bail!("Choose an .apk file.");
        }
        self.device.install(&apk, None).map_err(|error| install_failure(&error.to_string()))
    }

    pub fn launch(&self, package: &str) -> Result<(), Report> {
        check_package(package)?;
        // A headset's immersive apps have no LAUNCHER activity to resolve; monkey finds what there is.
        let resolved = self.shell(&format!("cmd package resolve-activity --brief {package}"))?;
        let activity = resolved.lines().rev().map(str::trim).find(|line| is_component(line, package));
        let output = match activity {
            Some(activity) => self.shell(&format!("am start -n '{activity}' 2>&1"))?,
            None => self.shell(&format!("monkey -p {package} 1 2>&1"))?,
        };
        if output.contains("No activities found") {
            bail!("{package} isn't installed, or has nothing to open.");
        }
        if output.contains("Error") {
            bail!("Couldn't open {package}: {}", output.trim());
        }
        Ok(())
    }

    pub fn stop(&self, package: &str) -> Result<(), Report> {
        check_package(package)?;
        self.shell(&format!("am force-stop {package}"))?;
        Ok(())
    }

    /// The last `lines` of the device's log, or of one running app's.
    pub fn logs(&self, package: Option<&str>, lines: u32) -> Result<String, Report> {
        match package {
            Some(package) => {
                let pid = self.pid(package)?;
                self.shell(&format!("logcat -d -v threadtime --pid={pid} | tail -n {lines}"))
            }
            None => self.shell(&format!("logcat -d -v threadtime -t {lines}")),
        }
    }

    /// Writes the log to `output` as it arrives, until the connection ends.
    pub fn follow_logs(&self, package: Option<&str>, output: &mut dyn Write) -> Result<(), Report> {
        let pid = match package {
            Some(package) => format!(" --pid={}", self.pid(package)?),
            None => String::new(),
        };
        self.device.shell_command(&format!("logcat -v threadtime -T 50{pid}"), Some(output), None)?;
        Ok(())
    }

    fn pid(&self, package: &str) -> Result<u32, Report> {
        check_package(package)?;
        match self.shell(&format!("pidof {package}"))?.split_whitespace().next().and_then(|p| p.parse().ok()) {
            Some(pid) => Ok(pid),
            None => bail!("{package} isn't running."),
        }
    }

    /// A PNG of what the device shows (a headset's is both eyes).
    pub fn screenshot(&self) -> Result<Vec<u8>, Report> {
        const FILE: &str = "/data/local/tmp/apparition-screenshot.png";
        let said = self.shell(&format!("screencap -p {FILE} 2>&1"))?;
        let mut png = Vec::new();
        let pulled = self.device.pull(FILE, &mut png);
        self.shell(&format!("rm -f {FILE}"))?;
        pulled?;
        if !png.starts_with(b"\x89PNG") {
            bail!("The device didn't give a screenshot. {}", said.trim());
        }
        Ok(png)
    }

    pub fn pull(&self, remote: &str, output: &mut dyn Write) -> Result<(), Report> {
        Ok(self.device.pull(remote, output)?)
    }

    pub fn push(&self, input: &mut dyn Read, remote: &str) -> Result<(), Report> {
        Ok(self.device.push(input, remote)?)
    }

    pub fn reboot(&self) -> Result<(), Report> {
        Ok(self.device.reboot(RebootType::System)?)
    }

    /// Has a cabled device listen on the network, until it restarts, and connects to it there.
    pub fn enable_wifi(&self, dir: &Path) -> Result<Device, Report> {
        let Some(id) = &self.server_id else {
            bail!("This device is already connected over the network.");
        };
        let Some(ip) = self.info()?.address else {
            bail!("The device isn't on Wi-Fi.");
        };
        ADBServerDevice::new(id.clone(), Some(SERVER)).tcpip(PORT)?;
        let address = format!("{ip}:{PORT}");
        // Its adb restarts to listen, and takes a moment.
        let mut last = None;
        for _ in 0..10 {
            std::thread::sleep(Duration::from_secs(1));
            match connect(dir, &address) {
                Ok(device) => return Ok(device),
                Err(error) => last = Some(error),
            }
        }
        Err(last.expect("tried at least once").context("Wi-Fi ADB is on, but connecting to it failed").into_dynamic())
    }
}

fn is_package(name: &str) -> bool {
    !name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '_')
}

/// A package name goes into a shell command, so nothing else may.
fn check_package(name: &str) -> Result<(), Report> {
    if !is_package(name) {
        bail!("{name} isn't an app's package name.");
    }
    Ok(())
}

/// `package/.Activity`, safe to quote in a shell command.
fn is_component(line: &str, package: &str) -> bool {
    line.split_once('/').is_some_and(|(owner, class)| owner == package && !class.is_empty() && class.chars().all(|c| c.is_ascii_alphanumeric() || "._$".contains(c)))
}

fn parse_battery(output: &str, info: &mut Info) {
    for line in output.lines() {
        match line.trim().split_once(": ") {
            Some(("level", value)) => info.battery = value.parse().ok(),
            // BatteryManager's 2 is charging, 5 full.
            Some(("status", value)) => info.charging = matches!(value, "2" | "5"),
            _ => {}
        }
    }
}

/// (total, free) bytes from `df -k`.
fn parse_df(output: &str) -> Option<(u64, u64)> {
    let fields: Vec<&str> = output.lines().last()?.split_whitespace().collect();
    let kib = |index: usize| fields.get(index)?.parse::<u64>().ok().map(|n| n * 1024);
    Some((kib(1)?, kib(3)?))
}

fn parse_inet(output: &str) -> Option<String> {
    let rest = output.lines().find_map(|line| line.trim().strip_prefix("inet "))?;
    let ip = rest.split(['/', ' ']).next()?;
    ip.parse::<Ipv4Addr>().ok().map(|ip| ip.to_string())
}

/// Android's codes, said as what to do about them.
fn install_failure(error: &str) -> Report {
    if error.contains("INSTALL_FAILED_UPDATE_INCOMPATIBLE") {
        return report!("The installed app is signed with a different key, so Android won't update it. Build it with the same key. (Removing the installed app first would delete its data.)").into_dynamic();
    }
    if error.contains("INSTALL_FAILED_VERSION_DOWNGRADE") {
        return report!("A newer version is already installed, and Android won't replace it with an older one.").into_dynamic();
    }
    if error.contains("INSTALL_FAILED_INSUFFICIENT_STORAGE") {
        return report!("There isn't enough free space on the device.").into_dynamic();
    }
    report!("The install failed: {}", error.trim()).into_dynamic()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn addresses_get_the_adb_port() {
        assert_eq!(with_port("192.168.1.20").unwrap(), "192.168.1.20:5555");
        assert_eq!(with_port("192.168.1.20:5557").unwrap(), "192.168.1.20:5557");
        assert_eq!(with_port("quest.local").unwrap(), "quest.local:5555");
        assert_eq!(with_port("fe80::1").unwrap(), "[fe80::1]:5555");
        assert!(with_port("a b").is_err());
        assert!(with_port("").is_err());
    }

    #[test]
    fn reads_what_the_device_prints() {
        let mut info = Info::default();
        parse_battery("Current Battery Service state:\n  AC powered: false\n  status: 2\n  level: 81\n", &mut info);
        assert_eq!((info.battery, info.charging), (Some(81), true));
        let df = "Filesystem 1K-blocks Used Available Use% Mounted on\n/dev/block/dm-5 1000 400 600 40% /data\n";
        assert_eq!(parse_df(df), Some((1_024_000, 614_400)));
        assert_eq!(parse_inet("24: wlan0: <UP>\n    inet 192.168.1.9/24 brd 192.168.1.255 scope global wlan0\n").as_deref(), Some("192.168.1.9"));
        assert_eq!(parse_inet(""), None);
    }

    #[test]
    fn only_names_reach_the_shell() {
        assert!(check_package("com.example.app_2").is_ok());
        for bad in ["", "a b", "a;reboot", "a$(x)", "a'"] {
            assert!(check_package(bad).is_err(), "{bad}");
        }
        assert!(is_component("com.example/.Main", "com.example"));
        assert!(!is_component("com.example/.Main';reboot;'", "com.example"));
        assert!(!is_component("other/.Main", "com.example"));
    }
}
