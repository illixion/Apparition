//! A Store to test against: a project in git, a stand-in `apparition` and fake devices, all in a
//! temporary folder. Used by the tool tests here and by the installer's test of `apparition mcp`.
#![allow(dead_code)]

use apparition_service::{approvals::AnswerToken, debug::Fixed, devices::{App, Device, Devices, Fut, Installed}, server::Settings};
use serde_json::json;
use std::{fs, io::Write, path::{Path, PathBuf}, process::Command, sync::{Arc, Mutex}};

pub const HOST: &str = "host-token-host-token-host-token-host-token";
pub const BUNDLE: &str = "com.example.app";
pub const EXPIRES: &str = "2099-03-04T05:06:07Z";

pub struct Fake {
    pub apps: Mutex<Vec<App>>,
    pub installs: Mutex<Vec<(String, PathBuf, bool)>>,
    pub removed: Mutex<Vec<(String, String)>>,
}

impl Fake {
    fn land(&self, device: String, ipa: PathBuf, signed_here: bool) -> Installed {
        self.installs.lock().unwrap().push((device.clone(), ipa, signed_here));
        let mut apps = self.apps.lock().unwrap();
        apps.retain(|a| a.bundle_id != BUNDLE);
        apps.push(App { bundle_id: BUNDLE.into(), name: "My App".into(), version: Some("1.0".into()), build: Some("reinstalled".into()) });
        Installed { bundle_id: BUNDLE.into(), device, seconds: 0.1, queued: false, signed_with: None }
    }
}

impl Devices for Fake {
    fn list(&self) -> Fut<'_, Vec<Device>> {
        Box::pin(async { Ok(vec![
            Device { udid: "PHONE-1".into(), name: "ixPhone".into(), platform: "iOS".into(), model: String::new() },
            Device { udid: "PAD-2".into(), name: "YPad".into(), platform: "iOS".into(), model: String::new() },
            Device { udid: "TV-3".into(), name: "Telly".into(), platform: "tvOS".into(), model: String::new() },
        ]) })
    }
    fn apps(&self, _device: String) -> Fut<'_, Vec<App>> {
        Box::pin(async { Ok(self.apps.lock().unwrap().clone()) })
    }
    fn install(&self, device: String, ipa: PathBuf) -> Fut<'_, Installed> {
        Box::pin(async move { Ok(self.land(device, ipa, true)) })
    }
    fn install_signed(&self, device: String, ipa: PathBuf) -> Fut<'_, Installed> {
        Box::pin(async move { Ok(self.land(device, ipa, false)) })
    }
    fn uninstall(&self, device: String, bundle_id: String) -> Fut<'_, ()> {
        Box::pin(async move {
            self.apps.lock().unwrap().retain(|a| a.bundle_id != bundle_id);
            self.removed.lock().unwrap().push((device, bundle_id));
            Ok(())
        })
    }
}

pub fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git").arg("-C").arg(dir).args(args)
        .env("GIT_AUTHOR_NAME", "T").env("GIT_AUTHOR_EMAIL", "t@example.com")
        .env("GIT_COMMITTER_NAME", "T").env("GIT_COMMITTER_EMAIL", "t@example.com").output().unwrap();
    assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

pub fn commit(dir: &Path, file: &str, text: &str) {
    let path = dir.join(file);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, text).unwrap();
    git(dir, &["add", "-A"]);
    git(dir, &["commit", "-q", "-m", &format!("change {file}")]);
}

/// `apparition build`, as far as the queue sees it. `main.swift` decides what happens: BROKEN fails to
/// compile, SLOW takes a while, KEPT is answered from a kept build.
pub const FAKE_CLI: &str = r#"#!/bin/sh
set -e
[ "$1" = build ] || exit 2
if [ "$2" = --plan ]; then
  echo "{\"platform\":\"${PLATFORM:-iOS}\",\"bundleId\":\"com.example.new\",\"scheme\":\"New\",\"device\":\"ixPhone\",\"profileDevices\":[]}"
  exit 0
fi
app=$(pwd -P)
echo "$app :: $* :: $PLATFORM" >> "$APPARITION_BUILD_DIR/../calls"
if grep -q BROKEN main.swift; then
  echo "==> Building"; echo "$app/main.swift:3:5: error: cannot find 'nope' in scope"; echo "    nope()"; echo "trailing noise"
  echo "error: xcodebuild failed" >&2; exit 65
fi
if grep -q SLOW main.swift; then sleep 3; fi
id="b$(date +%s)$$"
dir="$APPARITION_BUILD_DIR/$id"; mkdir -p "$dir"
cp "$APPARITION_BUILD_DIR/../fixture.ipa" "$dir/tmp"
sha=$(shasum -a 256 "$dir/tmp" | cut -d' ' -f1); bytes=$(wc -c < "$dir/tmp" | tr -d ' ')
mv "$dir/tmp" "$dir/$sha.ipa"
bundle=com.example.app; [ -f bundle ] && bundle=$(cat bundle)
cat > "$dir/manifest.json" <<EOF
{"format":"apparition-build/1","buildId":"$id","createdAt":"$(date -u +%Y-%m-%dT%H:%M:%S.000Z)","project":"$app","platform":"$PLATFORM",
 "app":{"bundleId":"$bundle","name":"My App","version":"1.0","build":"$(git rev-parse --short HEAD)"},"origin":{"kind":"build-and-sign"},"signing":null,
 "artifact":{"kind":"ipa","sha256":"$sha","bytes":$bytes,"file":"$sha.ipa"},
 "source":{"stable":true,"before":{"anyDirty":false,"sources":[{"path":"$app","commit":"$(git rev-parse HEAD)","branch":"$(git rev-parse --abbrev-ref HEAD)","dirty":false}]}}}
EOF
if grep -q KEPT main.swift; then echo "  Status:      reused: already kept"; fi
echo "  Build ID:    $id"
"#;

pub fn fixture_ipa(path: &Path) {
    let mut zip = zip::ZipWriter::new(fs::File::create(path).unwrap());
    zip.start_file("Payload/App.app/embedded.mobileprovision", zip::write::SimpleFileOptions::default()).unwrap();
    write!(zip, "CMS<?xml version=\"1.0\"?><plist version=\"1.0\"><dict><key>UUID</key><string>U</string><key>ExpirationDate</key><date>{EXPIRES}</date></dict></plist>CMS").unwrap();
    zip.finish().unwrap();
}

pub struct Bench {
    pub settings: Settings,
    pub fake: Arc<Fake>,
    pub root: PathBuf,
    pub token: AnswerToken,
    pub dir: tempfile::TempDir,
}

pub fn bench() -> Bench {
    let dir = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(dir.path()).unwrap();
    let app = root.join("Projects/App");
    fs::create_dir_all(&app).unwrap();
    git(&app, &["init", "-q", "-b", "main"]);
    commit(&app, "main.swift", "fine");
    commit(&app, "scripts/build-signing.conf", "PLATFORM=iOS");
    fs::create_dir_all(root.join("builds")).unwrap();
    fixture_ipa(&root.join("fixture.ipa"));
    let cli = root.join("apparition");
    fs::write(&cli, FAKE_CLI).unwrap();
    Command::new("chmod").arg("755").arg(&cli).status().unwrap();
    fs::write(root.join("config.json"), json!({
        "buildManifestDir": "builds", "apparitionCli": cli,
        "repos": [{ "name": "App", "path": app, "branches": ["main"], "platforms": [
            { "platform": "iOS", "bundleId": BUNDLE, "device": "ixPhone" },
            { "platform": "iPad", "bundleId": BUNDLE, "device": "YPad" },
        ] }],
    }).to_string()).unwrap();
    let fake = Arc::new(Fake { apps: Mutex::new(vec![
        App { bundle_id: BUNDLE.into(), name: "My App".into(), version: Some("0.9".into()), build: Some("0000000".into()) },
        App { bundle_id: "org.other.thing".into(), name: "Other".into(), version: None, build: None },
    ]), installs: Mutex::default(), removed: Mutex::default() });
    let token = AnswerToken::new();
    let settings = Settings {
        host_token: Some(HOST.into()), key_dir: root.join("k"), debug_state_dir: root.join("debug"), browser: Arc::new(Fixed(vec![])),
        devices: Some(fake.clone() as Arc<dyn Devices>), answer_token: Some(token.clone()),
        ..Settings::new(root.join("config.json"), root.join("data"), root.join("p"))
    };
    Bench { settings, fake, root, token, dir }
}
