//! Reusing a kept build: a signed IPA the build store already holds for the same sources, arguments,
//! toolchain and device is installed again instead of rebuilt.
//!
//! The match is by content (`provenance::snapshot`'s `content`): the code of the app and of every
//! local package it builds against, the `xcodebuild` arguments and the toolchain. It doesn't matter
//! whether that code was committed when it was built, or in which checkout, so the build an agent tried
//! before committing is the one an update installs. A live-patching build is tied to its checkout's
//! `build/` folder, and a download must carry its exact commit, so those match on the full fingerprint
//! (git state, paths and builder too). On top of that a kept IPA must be intact
//! (its SHA-256 and size match its manifest), signed with the provisioning profile the conf names now,
//! unexpired, and carry the device being installed to. Anything else builds as before.

use std::{fs, path::{Path, PathBuf}, process::Command};

use serde_json::Value;

use super::file_digest;

/// What a provisioning profile says that a reuse depends on.
#[derive(Debug, PartialEq)]
pub struct Profile {
    pub uuid: String,
    /// Seconds since the epoch.
    pub expires: i64,
    /// None for a profile that is not limited to listed devices.
    pub devices: Option<Vec<String>>,
}

/// Reads a `.mobileprovision` (a CMS envelope around a plist), through `security cms -D`.
pub fn profile_info(raw: &[u8]) -> Option<Profile> {
    let file = std::env::temp_dir().join(format!("apparition-profile-{}", super::random_hex(8)));
    fs::write(&file, raw).ok()?;
    let output = Command::new("/usr/bin/security").args(["cms", "-D", "-i"]).arg(&file).stdin(std::process::Stdio::null()).output().ok();
    let _ = fs::remove_file(&file);
    parse_profile(&output.filter(|o| o.status.success())?.stdout)
}

fn parse_profile(plist_bytes: &[u8]) -> Option<Profile> {
    let value = plist::Value::from_reader(std::io::Cursor::new(plist_bytes)).ok()?;
    let dict = value.as_dictionary()?;
    let expires = dict.get("ExpirationDate")?.as_date().map(|d| std::time::SystemTime::from(d).duration_since(std::time::UNIX_EPOCH).map(|t| t.as_secs() as i64).unwrap_or(0))?;
    let devices = dict.get("ProvisionedDevices").and_then(|d| d.as_array())
        .map(|a| a.iter().filter_map(|v| v.as_string().map(String::from)).collect());
    Some(Profile { uuid: dict.get("UUID")?.as_string()?.to_string(), expires, devices })
}

/// The profile embedded in a signed IPA.
pub fn ipa_profile(ipa: &Path) -> Option<Profile> {
    let output = Command::new("/usr/bin/unzip").args(["-p"]).arg(ipa).arg("Payload/*.app/embedded.mobileprovision")
        .stdin(std::process::Stdio::null()).output().ok().filter(|o| o.status.success() && !o.stdout.is_empty())?;
    profile_info(&output.stdout)
}

/// Whether a kept IPA's profile still serves this install: the conf's current profile, not about to
/// expire, and this device (when one is being installed to) among its devices.
pub fn profile_fits(embedded: &Profile, current_uuid: Option<&str>, udid: Option<&str>, now: i64) -> bool {
    current_uuid.is_none_or(|uuid| uuid == embedded.uuid)
        && embedded.expires > now + 86_400
        && udid.is_none_or(|udid| embedded.devices.as_ref().is_none_or(|d| d.iter().any(|x| x.eq_ignore_ascii_case(udid))))
}

pub struct Query<'a> {
    pub fingerprint: &'a str,
    /// The content identity, when the same code from elsewhere will do.
    pub content: Option<&'a str>,
    pub platform: &'a str,
    pub configuration: &'a str,
    pub bundle_id: Option<&'a str>,
    pub inject: bool,
    pub backend: &'a str,
}

pub struct Hit {
    pub build_id: String,
    pub ipa: PathBuf,
    pub manifest: Value,
}

/// The newest kept, intact, signed build whose sources and arguments are `query`'s.
pub fn find(store: &Path, query: &Query) -> Option<Hit> {
    let mut candidates: Vec<(std::time::SystemTime, String, Value)> = Vec::new();
    for entry in fs::read_dir(store).ok()?.flatten() {
        let Some(id) = entry.file_name().to_str().map(String::from) else { continue };
        if id.starts_with('.') { continue }
        let path = entry.path().join("manifest.json");
        let Some(manifest) = fs::read(&path).ok().and_then(|b| serde_json::from_slice::<Value>(&b).ok()) else { continue };
        let source = &manifest["source"];
        let deploy = &manifest["deploy"];
        let matches = manifest["format"] == "apparition-build/1"
            && manifest["buildId"].as_str() == Some(&id)
            && manifest["origin"]["kind"] == "build-and-sign"
            && manifest["artifact"]["kind"] == "ipa"
            && manifest["signing"].is_null()
            && manifest["platform"] == query.platform
            && manifest["configuration"] == query.configuration
            && source["stable"] == true
            && (source["before"]["fingerprint"].as_str() == Some(query.fingerprint)
                || query.content.is_some_and(|c| !query.inject && source["before"]["content"].as_str() == Some(c)))
            && deploy["inject"].as_bool() == Some(query.inject)
            && deploy["backend"].as_str() == Some(query.backend)
            && query.bundle_id.is_none_or(|b| manifest["app"]["bundleId"].as_str() == Some(b));
        if matches {
            if let Some(time) = path.metadata().and_then(|m| m.modified()).ok() { candidates.push((time, id, manifest)) }
        }
    }
    candidates.sort_by(|a, b| b.0.cmp(&a.0));
    for (_, id, manifest) in candidates {
        let (Some(sha), Some(bytes), Some(file)) = (manifest["artifact"]["sha256"].as_str(), manifest["artifact"]["bytes"].as_u64(), manifest["artifact"]["file"].as_str()) else { continue };
        if file != format!("{sha}.ipa") || file.contains('/') { continue }
        let ipa = store.join(&id).join(file);
        if file_digest(&ipa).ok().is_some_and(|(digest, size)| digest == sha && size == bytes) {
            return Some(Hit { build_id: id, ipa, manifest });
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn keep(store: &Path, id: &str, fingerprint: &str, mutate: impl FnOnce(&mut Value)) {
        let dir = store.join(id);
        fs::create_dir_all(&dir).unwrap();
        let bytes = format!("ipa of {id}");
        let sha = {
            let path = dir.join("tmp");
            fs::write(&path, &bytes).unwrap();
            let (sha, _) = file_digest(&path).unwrap();
            fs::remove_file(&path).unwrap();
            sha
        };
        fs::write(dir.join(format!("{sha}.ipa")), &bytes).unwrap();
        let mut manifest = json!({
            "format": "apparition-build/1", "buildId": id, "platform": "visionOS", "configuration": "Release",
            "app": { "bundleId": "com.x" }, "artifact": { "sha256": sha, "bytes": bytes.len(), "kind": "ipa", "file": format!("{sha}.ipa") },
            "source": { "stable": true, "before": { "fingerprint": fingerprint } }, "origin": { "kind": "build-and-sign" },
            "signing": null, "deploy": { "inject": false, "backend": "default" },
        });
        mutate(&mut manifest);
        fs::write(dir.join("manifest.json"), manifest.to_string()).unwrap();
    }

    fn query<'a>(fingerprint: &'a str) -> Query<'a> {
        Query { fingerprint, content: None, platform: "visionOS", configuration: "Release", bundle_id: Some("com.x"), inject: false, backend: "default" }
    }

    #[test]
    fn a_kept_build_matches_only_the_same_sources_platform_and_flags() {
        let store = tempfile::tempdir().unwrap();
        keep(store.path(), "aaa", "F1", |_| {});
        assert_eq!(find(store.path(), &query("F1")).unwrap().build_id, "aaa");
        assert!(find(store.path(), &query("F2")).is_none(), "a moved package changes the fingerprint");
        assert!(find(store.path(), &Query { platform: "iOS", ..query("F1") }).is_none());
        assert!(find(store.path(), &Query { configuration: "Debug", ..query("F1") }).is_none());
        assert!(find(store.path(), &Query { inject: true, ..query("F1") }).is_none());
        assert!(find(store.path(), &Query { bundle_id: Some("com.other"), ..query("F1") }).is_none());
    }

    #[test]
    fn the_same_code_matches_whatever_its_commit_except_for_live_patching() {
        let store = tempfile::tempdir().unwrap();
        keep(store.path(), "agent", "F1", |m| m["source"]["before"]["content"] = json!("C1"));
        let by_content = |inject| Query { content: Some("C1"), inject, ..query("F2") };
        assert_eq!(find(store.path(), &by_content(false)).unwrap().build_id, "agent");
        assert!(find(store.path(), &query("F2")).is_none(), "an exact build is asked for");
        assert!(find(store.path(), &Query { content: Some("C2"), ..query("F2") }).is_none());
        keep(store.path(), "agent", "F1", |m| { m["source"]["before"]["content"] = json!("C1"); m["deploy"]["inject"] = json!(true); });
        assert!(find(store.path(), &by_content(true)).is_none());
    }

    #[test]
    fn an_unstable_unsigned_resigned_or_damaged_build_is_never_reused() {
        let store = tempfile::tempdir().unwrap();
        keep(store.path(), "unstable", "F1", |m| m["source"]["stable"] = json!(false));
        keep(store.path(), "unsigned", "F1", |m| m["signing"] = json!({ "profile": "x" }));
        keep(store.path(), "resign", "F1", |m| m["origin"]["kind"] = json!("resign"));
        keep(store.path(), "nodeploy", "F1", |m| m["deploy"] = Value::Null);
        keep(store.path(), "damaged", "F1", |_| {});
        let sha = fs::read_dir(store.path().join("damaged")).unwrap().flatten().find(|e| e.file_name().to_string_lossy().ends_with(".ipa")).unwrap().path();
        fs::write(sha, "tampered, and longer").unwrap();
        assert!(find(store.path(), &query("F1")).is_none());
        keep(store.path(), "good", "F1", |_| {});
        assert_eq!(find(store.path(), &query("F1")).unwrap().build_id, "good");
    }

    #[test]
    fn a_profile_must_be_current_unexpired_and_carry_the_device() {
        let profile = Profile { uuid: "U1".into(), expires: 10 * 86_400, devices: Some(vec!["AAAA-1".into()]) };
        assert!(profile_fits(&profile, Some("U1"), Some("aaaa-1"), 0));
        assert!(!profile_fits(&profile, Some("U2"), Some("AAAA-1"), 0), "the conf moved to another profile");
        assert!(!profile_fits(&profile, Some("U1"), Some("BBBB-2"), 0), "another device");
        assert!(!profile_fits(&profile, Some("U1"), Some("AAAA-1"), 10 * 86_400 - 3600), "about to expire");
        assert!(profile_fits(&Profile { devices: None, ..profile }, None, Some("anything"), 0));
    }

    #[test]
    fn a_profile_plist_is_read() {
        let xml = br#"<?xml version="1.0"?><plist version="1.0"><dict><key>UUID</key><string>U9</string>
            <key>ExpirationDate</key><date>2030-01-01T00:00:00Z</date>
            <key>ProvisionedDevices</key><array><string>D1</string></array></dict></plist>"#;
        let p = parse_profile(xml).unwrap();
        assert_eq!((p.uuid.as_str(), p.devices), ("U9", Some(vec!["D1".to_string()])));
        assert!(p.expires > 1_800_000_000);
    }
}
