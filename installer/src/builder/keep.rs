//! Keeping a build: its dSYMs in the symbol archive (`store/lib/symbols.sh`) and the signed
//! artifact with its manifest in the build store (`store/lib/artifacts.js` `publish`), in the
//! `apparition-build/1` format the Store and the device's Apparition read.

use std::{collections::{BTreeMap, BTreeSet}, fs, path::{Path, PathBuf}, process::Command};

use serde_json::{Value, json};

use super::{bundle, file_digest, utc_now};

const MACHO_MAGIC: [[u8; 4]; 8] = [
    [0xfe, 0xed, 0xfa, 0xce], [0xce, 0xfa, 0xed, 0xfe], [0xfe, 0xed, 0xfa, 0xcf], [0xcf, 0xfa, 0xed, 0xfe],
    [0xca, 0xfe, 0xba, 0xbe], [0xbe, 0xba, 0xfe, 0xca], [0xca, 0xfe, 0xba, 0xbf], [0xbf, 0xba, 0xfe, 0xca],
];

fn is_macho(file: &Path) -> bool {
    let mut header = [0u8; 4];
    fs::File::open(file).and_then(|mut f| std::io::Read::read_exact(&mut f, &mut header)).is_ok() && MACHO_MAGIC.contains(&header)
}

fn files_under(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else { return };
    for entry in entries.filter_map(Result::ok) {
        let Ok(kind) = entry.file_type() else { continue };
        if kind.is_dir() {
            files_under(&entry.path(), out);
        } else if kind.is_file() {
            out.push(entry.path());
        }
    }
}

/// `dwarfdump --uuid`'s lines: (UUID, architecture, path).
fn dwarfdump(path: &Path) -> Result<Vec<(String, String, PathBuf)>, String> {
    let output = Command::new("dwarfdump").arg("--uuid").arg(path).stdin(std::process::Stdio::null()).output()
        .map_err(|e| format!("dwarfdump: {e}"))?;
    if !output.status.success() {
        return Err(format!("dwarfdump failed on {}", path.display()));
    }
    Ok(String::from_utf8_lossy(&output.stdout).lines().filter_map(|line| {
        let rest = line.strip_prefix("UUID: ")?;
        let (uuid, rest) = rest.split_once(' ')?;
        let rest = rest.strip_prefix('(')?;
        let (arch, path) = rest.split_once(") ")?;
        (uuid.len() == 36).then(|| (uuid.to_uppercase(), arch.to_string(), PathBuf::from(path)))
    }).collect())
}

/// Every Mach-O binary in `app`, by UUID: `artifacts.js`'s `uuidIndex`.
pub fn uuid_index(app: &Path) -> Result<BTreeMap<String, Value>, String> {
    let mut files = Vec::new();
    files_under(app, &mut files);
    let mut index = BTreeMap::new();
    for file in files.into_iter().filter(|f| is_macho(f)) {
        let (sha256, bytes) = file_digest(&file)?;
        for (uuid, arch, _) in dwarfdump(&file)? {
            index.insert(uuid, json!({ "arch": arch, "binary": file.strip_prefix(app).unwrap_or(&file), "sha256": sha256, "bytes": bytes }));
        }
    }
    Ok(index)
}

pub struct Symbols<'a> {
    pub archive: &'a Path,
    pub products: &'a Path,
    pub app: &'a Path,
    pub build_id: &'a str,
    pub key_id: &'a str,
    pub bundle_id: &'a str,
    pub device: &'a str,
    pub build: &'a str,
    pub platform: &'a str,
    pub configuration: &'a str,
}

fn copy_tree(source: &Path, into: &Path) -> Result<(), String> {
    // A clone on APFS: instant, and no extra space.
    let cloned = Command::new("/bin/cp").arg("-cR").arg(source).arg(into).stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null()).status().is_ok_and(|s| s.success());
    if cloned { return Ok(()) }
    let status = Command::new("/bin/cp").arg("-R").arg(source).arg(into).status().map_err(|e| e.to_string())?;
    if status.success() { Ok(()) } else { Err(format!("couldn't copy {}", source.display())) }
}

/// Keeps the dSYMs of this build, those matching the app's own binaries, as an immutable set
/// `<archive>/<bundle id>@<build id>/` with a `uuids.json` index. Returns that index's path,
/// or None when the build made no dSYMs.
pub fn archive_dsyms(s: Symbols) -> Result<Option<PathBuf>, String> {
    let mut sources: Vec<PathBuf> = fs::read_dir(s.products).map_err(|e| e.to_string())?.filter_map(Result::ok).map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|e| e == "dSYM")).collect();
    sources.sort();
    if sources.is_empty() {
        println!("WARNING: no dSYMs found; this build cannot be symbolicated");
        return Ok(None);
    }
    let mut wanted = BTreeSet::new();
    let mut binaries = Vec::new();
    files_under(s.app, &mut binaries);
    for binary in binaries.into_iter().filter(|f| is_macho(f)) {
        wanted.extend(dwarfdump(&binary)?.into_iter().map(|(uuid, _, _)| uuid));
    }
    let plain = |text: &str, extra: char| !text.is_empty() && text.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == extra);
    if !plain(s.bundle_id, '.') || !plain(s.build_id, '-') {
        return Err("invalid symbol archive identity".into());
    }
    fs::create_dir_all(s.archive).map_err(|e| e.to_string())?;
    let slot = s.archive.join(format!("{}@{}", s.bundle_id, s.build_id));
    let stage = s.archive.join(format!(".incoming-{}", super::random_hex(8)));
    fs::create_dir(&stage).map_err(|e| e.to_string())?;
    let result = (|| {
        let mut uuids = BTreeMap::new();
        let stage_real = fs::canonicalize(&stage).map_err(|e| e.to_string())?;
        for source in &sources {
            if !dwarfdump(source)?.iter().any(|(uuid, _, _)| wanted.contains(uuid)) {
                continue;
            }
            copy_tree(source, &stage)?;
            let copied = stage.join(source.file_name().unwrap_or_default());
            for (uuid, arch, dwarf) in dwarfdump(&copied)? {
                if !wanted.contains(&uuid) {
                    continue;
                }
                let dwarf = fs::canonicalize(&dwarf).map_err(|_| "missing archived DWARF file".to_string())?;
                let relative = dwarf.strip_prefix(&stage_real).map_err(|_| "archived DWARF file outside the archive".to_string())?.to_path_buf();
                let (sha256, bytes) = file_digest(&dwarf)?;
                uuids.entry(uuid).or_insert(json!({ "arch": arch, "dwarf": relative, "sha256": sha256, "bytes": bytes }));
            }
        }
        if uuids.is_empty() {
            return Err("no binary UUIDs found in the dSYMs".to_string());
        }
        let count = uuids.len();
        let record = json!({
            "format": "apparition-symbols/1", "buildId": s.build_id, "keyId": s.key_id, "bundleId": s.bundle_id,
            "device": s.device, "build": s.build, "platform": s.platform, "configuration": s.configuration,
            "archivedAt": utc_now().seconds, "uuids": uuids,
        });
        fs::write(stage.join("uuids.json"), serde_json::to_string_pretty(&record).map_err(|e| e.to_string())?).map_err(|e| e.to_string())?;
        if slot.exists() {
            let old: Value = serde_json::from_slice(&fs::read(slot.join("uuids.json")).map_err(|e| e.to_string())?).map_err(|e| e.to_string())?;
            if ["buildId", "bundleId", "build", "uuids"].iter().any(|k| old.get(k) != record.get(k)) {
                return Err("refusing to overwrite a different symbol set for this build id".into());
            }
        } else {
            fs::rename(&stage, &slot).map_err(|e| e.to_string())?;
        }
        println!("==> Kept immutable dSYMs for build {} ({count} UUIDs)", s.build_id);
        Ok(Some(slot.join("uuids.json")))
    })();
    if stage.exists() {
        let _ = fs::remove_dir_all(&stage);
    }
    result
}

pub struct Publish<'a> {
    pub store: &'a Path,
    /// The signed app bundle the artifact holds.
    pub app: &'a Path,
    /// The signed IPA (or for a Mac app, the .app).
    pub artifact: &'a Path,
    pub project: &'a Path,
    pub before: Option<Value>,
    pub after: Option<Value>,
    pub build_id: &'a str,
    pub key_id: Option<&'a str>,
    pub platform: &'a str,
    pub configuration: &'a str,
    pub original_bundle_id: &'a str,
    pub symbols: Option<&'a Path>,
    /// For an unsigned build, the profile the device should sign it with (`signing_hint`).
    pub signing: Option<Value>,
    /// What a later install of this build needs to launch it without rebuilding: whether it was an
    /// `--inject` build and its backend, whether it links DebugTrace and its server, the app name and the
    /// provisioning profile it was signed with. None for a build that is not reusable (unsigned, re-sign).
    pub deploy: Option<Value>,
}

/// Copies the artifact into the build store under its digest and writes its manifest, all
/// staged and renamed into place, so a reader never sees half a build. Returns the manifest's path.
pub fn publish(p: Publish) -> Result<PathBuf, String> {
    if p.build_id.is_empty() || p.build_id.len() > 64 || !p.build_id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-') {
        return Err("invalid build identity".into());
    }
    let info = bundle::read_info(&bundle::info_path(p.app))?;
    {
        #[allow(unused_mut)]
        let mut builder = fs::DirBuilder::new();
        builder.recursive(true);
        #[cfg(unix)]
        std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
        builder.create(p.store).map_err(|e| format!("can't create the build store {}: {e}", p.store.display()))?;
    }
    let destination = p.store.join(p.build_id);
    if destination.exists() {
        return Err("refusing to replace an existing build manifest".into());
    }
    let stage = p.store.join(format!(".incoming-{}", super::random_hex(8)));
    fs::create_dir(&stage).map_err(|e| e.to_string())?;
    let result = (|| {
        let staged = stage.join("artifact");
        let mut kind = if p.platform == "macOS" { "app.zip" } else { "ipa" };
        if p.artifact.is_dir() {
            kind = "app.zip";
            let status = Command::new("/usr/bin/ditto").args(["-c", "-k", "--keepParent"]).arg(p.artifact).arg(&staged).status().map_err(|e| e.to_string())?;
            if !status.success() { return Err("ditto failed while keeping the build".to_string()) }
        } else {
            fs::copy(p.artifact, &staged).map_err(|e| format!("couldn't copy the build into the store: {e}"))?;
        }
        let (sha256, bytes) = file_digest(&staged)?;
        let name = format!("{sha256}.{kind}");
        fs::rename(&staged, stage.join(&name)).map_err(|e| e.to_string())?;
        let mut symbols = Value::Null;
        if let Some(path) = p.symbols.filter(|s| s.is_file()) {
            let record: Value = serde_json::from_slice(&fs::read(path).map_err(|e| e.to_string())?).map_err(|e| e.to_string())?;
            if record["buildId"] != p.build_id || record["bundleId"].as_str() != bundle::string(&info, "CFBundleIdentifier").as_deref() {
                return Err("symbol identity does not match the build".into());
            }
            symbols = json!({ "path": path, "uuids": record["uuids"] });
        }
        let source = match (&p.before, &p.after) {
            (Some(before), Some(after)) => json!({ "before": before, "after": after, "stable": before["fingerprint"] == after["fingerprint"] }),
            _ => Value::Null,
        };
        let bundle_id = bundle::string(&info, "CFBundleIdentifier");
        let manifest = json!({
            "format": "apparition-build/1", "buildId": p.build_id, "keyId": p.key_id, "createdAt": utc_now().millis,
            "project": std::path::absolute(p.project).map_err(|e| e.to_string())?, "platform": p.platform, "configuration": p.configuration,
            "app": {
                "bundleId": bundle_id,
                "originalBundleId": if p.original_bundle_id.is_empty() { bundle_id.clone() } else { Some(p.original_bundle_id.to_string()) },
                "name": bundle::string(&info, "CFBundleDisplayName").or_else(|| bundle::string(&info, "CFBundleName")),
                "bundleName": p.app.file_name().map(|n| n.to_string_lossy().into_owned()),
                "minOSVersion": bundle::string(&info, "MinimumOSVersion").or_else(|| bundle::string(&info, "LSMinimumSystemVersion")),
                "version": bundle::string(&info, "CFBundleShortVersionString"),
                "build": bundle::string(&info, "CFBundleVersion"),
            },
            "artifact": { "sha256": sha256, "bytes": bytes, "kind": kind, "file": name },
            "binaries": uuid_index(p.app)?,
            "symbols": symbols,
            "source": source,
            "origin": { "kind": if p.before.is_some() && p.after.is_some() { "build-and-sign" } else { "resign" } },
            "signing": p.signing,
            "deploy": p.deploy,
        });
        let mut file = super::private_file(&stage.join("manifest.json"))?;
        std::io::Write::write_all(&mut file, serde_json::to_string_pretty(&manifest).map_err(|e| e.to_string())?.as_bytes()).map_err(|e| e.to_string())?;
        drop(file);
        fs::rename(&stage, &destination).map_err(|e| e.to_string())?;
        Ok(destination.join("manifest.json"))
    })();
    if stage.exists() {
        let _ = fs::remove_dir_all(&stage);
    }
    result
}

/// What `prune` decided; `dry_run` reports without deleting.
#[derive(Debug, Default, PartialEq)]
pub struct Pruned {
    pub removed: Vec<String>,
    pub kept: usize,
    pub freed_bytes: u64,
}

/// Default and limits of the kept-build age-out: never infinite, never so short a build vanishes
/// while it is still being installed.
pub const DEFAULT_MAX_AGE_DAYS: u64 = 14;
pub const MAX_AGE_DAYS: u64 = 365;

/// The configured age in days, clamped to 1..=365 (a missing or unparsable value is the default).
pub fn max_age_days(configured: Option<&str>) -> u64 {
    configured.and_then(|v| v.trim().parse::<u64>().ok()).filter(|d| *d > 0).unwrap_or(DEFAULT_MAX_AGE_DAYS).clamp(1, MAX_AGE_DAYS)
}

/// Ages out kept builds. Each app keeps **its newest build for every platform** (per bundle ID,
/// platform, configuration and signing mode) however old, so every device can be updated from a
/// kept build; any other build is removed once its manifest is older than `max_age_days`, with the
/// dSYMs archived for it. A branch is not a key: a build on another branch is one more version of
/// the same slot, so it replaces the older one rather than adding a second. `protected` ids
/// (an installed build) survive regardless. Unreadable manifests are left alone.
pub fn prune(store: &Path, dsyms: &Path, max_age_days: u64, protected: &BTreeSet<String>, dry_run: bool) -> Pruned {
    let mut result = Pruned::default();
    let Ok(read) = fs::read_dir(store) else { return result };
    let max_age = std::time::Duration::from_secs(max_age_days.clamp(1, MAX_AGE_DAYS) * 86_400);
    // slot -> builds, with the manifest's age and size.
    let mut slots: BTreeMap<(String, String, String, bool), Vec<(String, std::time::Duration, u64, String)>> = BTreeMap::new();
    for entry in read.flatten() {
        let Some(id) = entry.file_name().to_str().map(String::from) else { continue };
        if id.starts_with('.') || !entry.file_type().is_ok_and(|t| t.is_dir()) { continue }
        let manifest_path = entry.path().join("manifest.json");
        let Some(manifest) = fs::read(&manifest_path).ok().and_then(|b| serde_json::from_slice::<Value>(&b).ok()) else { continue };
        let (Some(bundle), Some(platform)) = (manifest["app"]["bundleId"].as_str(), manifest["platform"].as_str()) else { continue };
        let age = manifest_path.metadata().and_then(|m| m.modified()).ok().and_then(|t| t.elapsed().ok()).unwrap_or_default();
        let bytes = manifest["artifact"]["bytes"].as_u64().unwrap_or(0);
        let key = (bundle.to_string(), platform.to_lowercase(), manifest["configuration"].as_str().unwrap_or("").to_string(), !manifest["signing"].is_null());
        slots.entry(key).or_default().push((id, age, bytes, bundle.to_string()));
    }
    for builds in slots.values_mut() {
        builds.sort_by_key(|b| b.1); // newest (smallest age) first
        for (index, (id, age, bytes, bundle)) in builds.iter().enumerate() {
            if index == 0 || *age <= max_age || protected.contains(id) {
                result.kept += 1;
                continue;
            }
            if !dry_run {
                if fs::remove_dir_all(store.join(id)).is_err() { result.kept += 1; continue }
                let _ = fs::remove_dir_all(dsyms.join(format!("{bundle}@{id}")));
            }
            result.freed_bytes += bytes;
            result.removed.push(id.clone());
        }
    }
    result
}

#[cfg(test)]
mod prune_tests {
    use super::*;

    fn build(store: &Path, id: &str, bundle: &str, platform: &str, days_old: u64) {
        let dir = store.join(id);
        fs::create_dir_all(&dir).unwrap();
        let manifest = dir.join("manifest.json");
        fs::write(&manifest, json!({ "app": { "bundleId": bundle }, "platform": platform, "configuration": "Release",
            "artifact": { "bytes": 10 }, "signing": null }).to_string()).unwrap();
        let when = std::time::SystemTime::now() - std::time::Duration::from_secs(days_old * 86_400);
        fs::File::options().write(true).open(&manifest).unwrap().set_modified(when).unwrap();
    }

    #[test]
    fn the_newest_build_of_every_platform_survives_however_old() {
        let (store, dsyms) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        build(store.path(), "a1", "com.x", "visionOS", 100);
        build(store.path(), "a2", "com.x", "iOS", 90);
        build(store.path(), "a3", "com.x", "tvOS", 80);
        build(store.path(), "b1", "com.y", "visionOS", 70);
        let out = prune(store.path(), dsyms.path(), 14, &BTreeSet::new(), false);
        assert!(out.removed.is_empty(), "{out:?}");
        assert_eq!(out.kept, 4);
    }

    #[test]
    fn older_builds_of_a_slot_age_out_and_a_branch_is_not_a_slot() {
        let (store, dsyms) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        build(store.path(), "new", "com.x", "visionOS", 1);
        build(store.path(), "recent", "com.x", "visionOS", 10);
        build(store.path(), "old", "com.x", "visionOS", 30);
        build(store.path(), "older", "com.x", "visionOS", 60);
        fs::create_dir_all(dsyms.path().join("com.x@old")).unwrap();
        let dry = prune(store.path(), dsyms.path(), 14, &BTreeSet::new(), true);
        assert_eq!(dry.removed.len(), 2);
        assert!(store.path().join("old").exists(), "a dry run deletes nothing");
        let out = prune(store.path(), dsyms.path(), 14, &BTreeSet::new(), false);
        assert_eq!(out.removed.len(), 2);
        assert!(store.path().join("new").exists() && store.path().join("recent").exists());
        assert!(!store.path().join("old").exists() && !dsyms.path().join("com.x@old").exists());
    }

    #[test]
    fn a_protected_build_survives_and_the_age_is_never_infinite() {
        let (store, dsyms) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        build(store.path(), "new", "com.x", "iOS", 1);
        build(store.path(), "installed", "com.x", "iOS", 50);
        build(store.path(), "ancient", "com.x", "iOS", 400);
        let out = prune(store.path(), dsyms.path(), 0, &BTreeSet::from(["installed".to_string()]), false);
        assert_eq!(out.removed, vec!["ancient".to_string()]);
        assert_eq!((max_age_days(None), max_age_days(Some("0")), max_age_days(Some("9999")), max_age_days(Some("30"))), (14, 14, 365, 30));
    }
}
