//! `apparition android`: Android devices over ADB (see `apparition_core::android`).

use crate::{Error, fail, store};
use apparition_core::android::{self, Android, Device};
use std::{io::Write, path::Path};

pub const USAGE: &str = "usage: apparition android <command> [--device <serial or address>]
  devices [--json]                    Android devices on a cable (needs adb) or added by address
  connect <ip[:port]>                 add a device listening on this network
  forget <ip:port>                    drop an added address
  wifi                                let a cabled device be reached over Wi-Fi, until it restarts
  info [--json]                       model, Android version, battery, storage
  apps [--all] [--json]               installed apps and versions
  install <app.apk>                   install, or update in place keeping the app's data
  launch <package> | stop <package>
  logs [<package>] [--follow] [--lines N]
  screenshot [<file.png>]
  pull <device path> [<file>] | push <file> <device path>
  reboot
  shell [--device <serial or address>] <command>...";

/// Takes over before the runtime's threads matter: every call here blocks.
pub fn run(args: &[String]) -> Result<(), Error> {
    tokio::task::block_in_place(|| command(args))
}

fn command(args: &[String]) -> Result<(), Error> {
    let usage = || fail(USAGE);
    let (mut wanted, mut json, mut all, mut follow, mut lines) = (None, false, false, false, 500u32);
    let mut words: Vec<&str> = Vec::new();
    let mut args = args.iter();
    let name = args.next().ok_or_else(usage)?.as_str();
    if matches!(name, "help" | "--help" | "-h") {
        println!("{USAGE}");
        return Ok(());
    }
    while let Some(arg) = args.next() {
        // Everything after `shell` is the device's, flags and all, past our own leading --device.
        if name == "shell" && (!words.is_empty() || arg != "--device") {
            words.push(arg);
            continue;
        }
        match arg.as_str() {
            "--device" => wanted = Some(args.next().ok_or_else(usage)?.as_str()),
            "--json" => json = true,
            "--all" => all = true,
            "--follow" => follow = true,
            "--lines" => lines = args.next().and_then(|n| n.parse().ok()).ok_or_else(usage)?,
            flag if flag.starts_with("--") => return Err(usage()),
            word => words.push(word),
        }
    }
    let dir = store().dir;
    let open = || -> Result<(Device, Android), Error> {
        let device = find(&dir, wanted)?;
        let session = Android::open(&dir, &device.id)?;
        Ok((device, session))
    };
    match (name, words.as_slice()) {
        ("devices", []) => {
            let list = android::devices(&dir);
            if json {
                println!("{}", serde_json::to_string_pretty(&list)?);
                return Ok(());
            }
            for device in &list {
                println!("{:<24}  {:<12}  {}  {}", device.id, device.state, if device.network { "Wi-Fi" } else { "cable" }, device.name);
            }
            if list.is_empty() {
                println!("No Android devices.");
                if !android::has_adb() {
                    println!("A cabled device needs adb (Android's platform-tools). Without it, add one by address: apparition android connect <ip>.");
                }
            }
        }
        ("connect", [address]) => {
            let device = android::connect(&dir, address)?;
            println!("Connected to {} at {}.", device.name, device.id);
        }
        ("forget", [address]) => android::forget(&dir, address)?,
        ("wifi", []) => {
            let (_, session) = open()?;
            let device = session.enable_wifi(&dir)?;
            println!("{} is reachable at {} until it restarts; the cable can go.", device.name, device.id);
        }
        ("info", []) => {
            let info = open()?.1.info()?;
            if json {
                println!("{}", serde_json::to_string_pretty(&info)?);
                return Ok(());
            }
            println!("{} {}, Android {}", info.manufacturer, info.model, info.android);
            if let Some(level) = info.battery {
                println!("Battery: {level}%{}", if info.charging { ", charging" } else { "" });
            }
            if let (Some(free), Some(total)) = (info.storage_free, info.storage_total) {
                println!("Storage: {:.1} GB free of {:.1} GB", free as f64 / 1e9, total as f64 / 1e9);
            }
            if let Some(address) = info.address {
                println!("Wi-Fi address: {address}");
            }
        }
        ("apps", []) => {
            let apps = open()?.1.apps(all)?;
            if json {
                println!("{}", serde_json::to_string_pretty(&apps)?);
                return Ok(());
            }
            for app in &apps {
                println!("{:<50}  {}", app.package, app.version);
            }
        }
        ("install", [apk]) => {
            let (device, session) = open()?;
            println!("Installing on {}…", device.name);
            session.install(Path::new(apk))?;
            println!("Installed.");
        }
        ("launch", [package]) => open()?.1.launch(package)?,
        ("stop", [package]) => open()?.1.stop(package)?,
        ("logs", package) if package.len() <= 1 => {
            let session = open()?.1;
            let package = package.first().copied();
            if follow {
                session.follow_logs(package, &mut std::io::stdout())?;
            } else {
                print!("{}", session.logs(package, lines)?);
            }
        }
        ("screenshot", file) if file.len() <= 1 => {
            let file = file.first().copied().unwrap_or("screenshot.png");
            std::fs::write(file, open()?.1.screenshot()?)?;
            println!("Saved {file}.");
        }
        ("pull", [remote, rest @ ..]) if rest.len() <= 1 => {
            let file = rest.first().copied().or_else(|| remote.rsplit('/').next()).filter(|f| !f.is_empty()).ok_or_else(usage)?;
            let session = open()?.1;
            // Written beside and moved into place, so a failed pull leaves an existing file alone.
            let partial = format!("{file}.partial");
            let pulled = std::fs::File::create(&partial).map_err(Error::from).and_then(|mut output| {
                session.pull(remote, &mut output)?;
                Ok(output.flush()?)
            });
            if let Err(error) = pulled {
                let _ = std::fs::remove_file(&partial);
                return Err(error);
            }
            std::fs::rename(&partial, file)?;
            println!("Saved {file}.");
        }
        ("push", [file, remote]) => {
            let mut input = std::fs::File::open(file)?;
            open()?.1.push(&mut input, remote)?;
            println!("Copied to {remote}.");
        }
        ("reboot", []) => open()?.1.reboot()?,
        ("shell", command) if !command.is_empty() => print!("{}", open()?.1.shell(&command.join(" "))?),
        _ => return Err(usage()),
    }
    Ok(())
}

/// The device asked for, or the only one that is ready. One connected both ways counts once, by cable.
fn find(dir: &Path, wanted: Option<&str>) -> Result<Device, Error> {
    if let Some(wanted) = wanted {
        let list = android::devices(dir);
        return Ok(list
            .into_iter()
            .find(|d| d.id == wanted || d.name.eq_ignore_ascii_case(wanted))
            .ok_or_else(|| fail(format!("No Android device {wanted}: see `apparition android devices`.")))?);
    }
    let list = android::devices(dir);
    let mut ready: Vec<Device> = list.iter().filter(|d| d.state == "ready").cloned().collect();
    if ready.iter().any(|d| !d.network) {
        ready.retain(|d| !d.network);
    }
    match ready.len() {
        1 => Ok(ready.remove(0)),
        0 if list.iter().any(|d| d.state == "unauthorized") => Err(fail("Allow debugging on the device (put the headset on), then try again.")),
        0 => Err(fail("No Android device is ready: see `apparition android devices`.")),
        _ => Err(fail("Several Android devices: choose one with --device (see `apparition android devices`).")),
    }
}
