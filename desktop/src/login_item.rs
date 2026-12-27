//! Having the system start the Store at login and keep it running (`supervise::LoginItem`):
//! a launch agent inside the app on macOS (13 or later), a systemd user unit in the .deb on Linux.
//! Windows has neither: its service runs as another user while nobody is signed in, so it reaches
//! none of the person's projects or keys, and the Store there is the app's child.
//!
//! Both are files the package brings and removes; nothing is written to the person's folders but
//! the system's own note that the item is on.

use std::sync::Arc;

use apparition_service::supervise::LoginItem;

/// This computer's, or None where a Store can't be started without the app.
pub fn here() -> Option<Arc<dyn LoginItem>> {
    // Another folder's Store is a test's, or someone's second one: never the login item.
    if std::env::var_os("APPARITION_STORE_DIR").is_some() {
        return None;
    }
    #[cfg(target_os = "macos")]
    return Some(Arc::new(mac::Agent));
    #[cfg(target_os = "linux")]
    return Some(Arc::new(linux::Unit));
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    None
}

/// Shows where the person can allow it again.
pub fn open_settings() {
    #[cfg(target_os = "macos")]
    mac::open_settings();
}

#[cfg(target_os = "macos")]
mod mac {
    use std::path::{Path, PathBuf};
    use std::time::Duration;

    use apparition_service::supervise::{LoginItem, LoginState};
    use objc2::rc::Retained;
    use objc2::runtime::AnyClass;
    use objc2_foundation::NSString;
    use objc2_service_management::{SMAppService, SMAppServiceStatus};

    /// The agent's label; its plist is desktop/macos/<label>.plist.
    const LABEL: &str = "com.illixion.apparition.desktop.store";

    pub struct Agent;

    /// The app this process runs from, if it is installed: macOS ties the item to the app's
    /// place, and one run from Downloads or a build folder would leave an item to nowhere.
    fn installed_app() -> Option<PathBuf> {
        let exe = std::env::current_exe().ok()?;
        let app = exe.ancestors().nth(3).filter(|a| a.extension().is_some_and(|e| e == "app"))?;
        let folder = app.parent()?;
        let installed = folder == Path::new("/Applications") || folder == apparition_service::home().join("Applications");
        (installed && app.join(format!("Contents/Library/LaunchAgents/{LABEL}.plist")).is_file()).then(|| app.into())
    }

    fn agent() -> Option<Retained<SMAppService>> {
        // macOS 13. The class is looked up by name, so an older one just doesn't have it.
        AnyClass::get(c"SMAppService")?;
        installed_app()?;
        // SAFETY: a plain factory method, with a string that outlives the call.
        Some(unsafe { SMAppService::agentServiceWithPlistName(&NSString::from_str(&format!("{LABEL}.plist"))) })
    }

    impl LoginItem for Agent {
        fn state(&self) -> LoginState {
            let Some(agent) = agent() else { return LoginState::Unavailable("mac") };
            // SAFETY: a plain getter.
            match unsafe { agent.status() } {
                SMAppServiceStatus::Enabled => LoginState::On,
                SMAppServiceStatus::RequiresApproval => LoginState::NeedsApproval,
                // NotFound too: what it says of an item never registered before.
                _ => LoginState::Off,
            }
        }

        fn start(&self, fresh: bool) -> Result<(), String> {
            let agent = agent().ok_or("Apparition isn't in the Applications folder")?;
            if fresh {
                let _ = self.remove();
                // launchd lets go of the old one a moment after it says so.
                std::thread::sleep(Duration::from_secs(1));
            }
            if self.state() != LoginState::On {
                // SAFETY: a plain call; the error comes back as a value.
                unsafe { agent.registerAndReturnError() }.map_err(|e| e.localizedDescription().to_string())?;
            }
            // Registering starts it; this is for one that was already registered and has ended.
            // SAFETY: getuid can't fail.
            let target = format!("gui/{}/{LABEL}", unsafe { libc::getuid() });
            let _ = std::process::Command::new("/bin/launchctl").args(["kickstart", &target])
                .stdin(std::process::Stdio::null()).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null()).status();
            Ok(())
        }

        fn remove(&self) -> Result<(), String> {
            let agent = agent().ok_or("Apparition isn't in the Applications folder")?;
            // SAFETY: as above.
            unsafe { agent.unregisterAndReturnError() }.map_err(|e| e.localizedDescription().to_string())
        }
    }

    pub fn open_settings() {
        if AnyClass::get(c"SMAppService").is_some() {
            // SAFETY: opens System Settings; no arguments.
            unsafe { SMAppService::openSystemSettingsLoginItems() }
        }
    }
}

#[cfg(target_os = "linux")]
mod linux {
    use std::path::Path;
    use std::process::{Command, Stdio};

    use apparition_service::supervise::{LoginItem, LoginState};

    /// The .deb's: desktop/linux/apparition-store.service.
    const UNIT: &str = "apparition-store.service";
    const FILE: &str = "/usr/lib/systemd/user/apparition-store.service";
    const PROGRAM: &str = "/usr/bin/Apparition";

    pub struct Unit;

    fn systemctl(args: &[&str]) -> Result<String, String> {
        let out = Command::new("systemctl").arg("--user").args(args).stdin(Stdio::null()).output().map_err(|e| e.to_string())?;
        let text = String::from_utf8_lossy(&out.stdout).trim().to_string();
        if out.status.success() { Ok(text) } else { Err(if text.is_empty() { String::from_utf8_lossy(&out.stderr).trim().to_string() } else { text }) }
    }

    impl LoginItem for Unit {
        fn state(&self) -> LoginState {
            // An AppImage, or a build beside an installed .deb: the unit would run another program.
            if !Path::new(FILE).is_file() || std::env::current_exe().ok().as_deref() != Some(Path::new(PROGRAM)) {
                return LoginState::Unavailable("linux");
            }
            match systemctl(&["is-enabled", UNIT]).unwrap_or_else(|said| said).as_str() {
                "enabled" => LoginState::On,
                "disabled" => LoginState::Off,
                // Masked by the person, or no systemd user session at all.
                _ => LoginState::Unavailable("linux"),
            }
        }

        fn start(&self, fresh: bool) -> Result<(), String> {
            if fresh {
                let _ = systemctl(&["daemon-reload"]);
                let _ = systemctl(&["reset-failed", UNIT]);
            }
            systemctl(&["enable", "--now", UNIT]).map(|_| ())
        }

        fn remove(&self) -> Result<(), String> {
            systemctl(&["disable", UNIT]).map(|_| ())
        }
    }
}
