//! `TRUSTED_MACROS`: package macros this conf approves, so a command-line build can use them.
//!
//! Xcode refuses a package macro nobody has trusted, and a command-line build has no prompt. The only
//! switch is `-skipMacroValidation`, which trusts every macro in the graph. A macro runs on this Mac
//! during the build, so the flag is passed only after every resolved git package that declares a macro
//! target has been found listed here at the revision checked out. Local path packages are not listed:
//! they are your own code, and Xcode does not ask about them either. A package fetched by git from a
//! `file://` URL is not one of those (Xcode asks about it too).

use std::{fs, path::{Path, PathBuf}, process::{Command, Stdio}};

use serde_json::Value;

/// What Xcode prints for a macro it won't run (curly quotes, so match the two plain halves).
const REFUSAL: [&str; 2] = ["error: Macro ", "must be enabled before it can be used"];

#[derive(Debug, Clone, PartialEq)]
pub struct Trust {
    pub identity: String,
    pub revision: String,
}

impl Trust {
    fn entry(&self) -> String {
        format!("{}@{}", self.identity, self.revision)
    }
}

/// `identity@<40 hex>` entries. A short hash or a version is refused: neither pins the code.
pub fn parse(items: &[String]) -> Result<Vec<Trust>, String> {
    items.iter().map(|item| {
        let parsed = item.split_once('@').filter(|(identity, revision)| {
            !identity.is_empty() && !identity.contains(char::is_whitespace)
                && revision.len() == 40 && revision.bytes().all(|b| b.is_ascii_hexdigit())
        });
        let (identity, revision) = parsed.ok_or_else(|| format!("TRUSTED_MACROS: {item:?} isn't \"package@<full 40-character git revision>\""))?;
        Ok(Trust { identity: identity.to_lowercase(), revision: revision.to_lowercase() })
    }).collect()
}

/// A package SwiftPM checked out from git.
#[derive(Debug, Clone, PartialEq)]
pub struct Package {
    pub identity: String,
    pub location: String,
    pub revision: String,
    pub checkout: PathBuf,
}

/// Where `xcodebuild` with `args` keeps package checkouts.
pub fn packages_dir(args: &[String], derived_data: &Path, root: &Path) -> PathBuf {
    let cloned = args.iter().rposition(|a| a == "-clonedSourcePackagesDirPath").and_then(|i| args.get(i + 1));
    cloned.map(|path| root.join(path)).unwrap_or_else(|| derived_data.join("SourcePackages"))
}

/// The git packages of a resolved graph, from SwiftPM's `workspace-state.json`. No file means no
/// packages: nothing is approved then, so Xcode's own check stands.
pub fn git_packages(dir: &Path) -> Result<Vec<Package>, String> {
    let file = dir.join("workspace-state.json");
    let text = match fs::read(&file) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(format!("couldn't read {}: {e}", file.display())),
    };
    parse_state(&text, dir).map_err(|why| format!("couldn't tell which packages were resolved: {why} in {}", file.display()))
}

fn parse_state(text: &[u8], dir: &Path) -> Result<Vec<Package>, String> {
    let state: Value = serde_json::from_slice(text).map_err(|e| e.to_string())?;
    let dependencies = state["object"]["dependencies"].as_array().ok_or("no dependency list")?;
    let mut packages = Vec::new();
    for dependency in dependencies {
        let reference = &dependency["packageRef"];
        let identity = reference["identity"].as_str().ok_or("a package without an identity")?;
        match reference["kind"].as_str() {
            // A folder on this Mac.
            Some("fileSystem" | "root") => continue,
            Some("remoteSourceControl" | "localSourceControl") => {}
            kind => return Err(format!("{identity} is of a kind ({}) that has no git revision to approve", kind.unwrap_or("unnamed"))),
        }
        let subpath = dependency["subpath"].as_str().ok_or_else(|| format!("{identity} has no checkout"))?;
        let revision = dependency["state"]["checkoutState"]["revision"].as_str()
            .filter(|_| dependency["state"]["name"] == "sourceControlCheckout")
            .ok_or_else(|| format!("{identity} isn't a plain checkout of one revision"))?;
        packages.push(Package {
            identity: identity.to_lowercase(),
            location: reference["location"].as_str().unwrap_or_default().to_string(),
            revision: revision.to_lowercase(),
            checkout: dir.join("checkouts").join(subpath),
        });
    }
    packages.sort_by(|a, b| a.identity.cmp(&b.identity));
    Ok(packages)
}

/// Whether the package's manifest declares a macro target, as SwiftPM parses it: that follows
/// `Package@swift-*.swift` and targets built in code, which matching text would miss.
fn declares_macro(checkout: &Path, environment: &[(String, String)]) -> Result<bool, String> {
    let output = Command::new("/usr/bin/xcrun").args(["swift", "package", "--package-path"]).arg(checkout).arg("dump-package")
        .env_clear().envs(environment.iter().map(|(k, v)| (k, v))).stdin(Stdio::null())
        .output().map_err(|e| format!("couldn't run swift: {e}"))?;
    if !output.status.success() {
        return Err(format!("`swift package dump-package` failed for {}: {}", checkout.display(), String::from_utf8_lossy(&output.stderr).trim()));
    }
    has_macro_target(&output.stdout).ok_or_else(|| format!("`swift package dump-package` printed no target list for {}", checkout.display()))
}

fn has_macro_target(manifest: &[u8]) -> Option<bool> {
    let manifest: Value = serde_json::from_slice(manifest).ok()?;
    let types: Option<Vec<&str>> = manifest["targets"].as_array()?.iter().map(|t| t["type"].as_str()).collect();
    Some(types?.contains(&"macro"))
}

/// The packages of `packages` that declare macros. Manifests are read a few at a time.
fn with_macros<'a>(packages: &[&'a Package], environment: &[(String, String)]) -> Result<Vec<&'a Package>, String> {
    let mut found = Vec::new();
    for batch in packages.chunks(6) {
        let answers: Vec<Result<bool, String>> = std::thread::scope(|scope| {
            let running: Vec<_> = batch.iter().map(|p| scope.spawn(|| declares_macro(&p.checkout, environment))).collect();
            running.into_iter().map(|t| t.join().unwrap_or_else(|_| Err("reading a package manifest crashed".into()))).collect()
        });
        for (package, answer) in batch.iter().zip(answers) {
            if answer? { found.push(*package) }
        }
    }
    Ok(found)
}

/// The checkout is the revision it claims, unedited: that code is what was approved.
fn verify_checkout(package: &Package) -> Result<(), String> {
    let git = |args: &[&str]| Command::new("git").arg("-C").arg(&package.checkout).args(args).stdin(Stdio::null()).output().ok()
        .filter(|o| o.status.success()).map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string());
    let head = git(&["rev-parse", "HEAD"]);
    let changes = git(&["status", "--porcelain", "--untracked-files=no"]);
    if head.as_deref() == Some(package.revision.as_str()) && changes.as_deref() == Some("") { return Ok(()) }
    Err(format!("the checkout of {} at {} isn't revision {} unchanged; delete it and build again", package.identity, package.checkout.display(), package.revision))
}

/// The `TRUSTED_MACROS` line that approves `add` and keeps the other entries. An entry for a package
/// in `add` at another revision is replaced.
fn conf_line(trusted: &[Trust], add: &[&Package]) -> String {
    let kept = trusted.iter().filter(|t| !add.iter().any(|p| p.identity == t.identity)).map(Trust::entry);
    let new = add.iter().map(|p| format!("{}@{}", p.identity, p.revision));
    format!("TRUSTED_MACROS=({})", kept.chain(new).map(|e| format!("\"{e}\"")).collect::<Vec<_>>().join(" "))
}

fn describe(trusted: &[Trust], unlisted: &[&Package], conf: &str) -> String {
    let mut text = String::from("these packages run a macro on this Mac during the build and aren't approved:\n");
    for package in unlisted {
        text += &format!("  {} at {}\n      {}\n", package.identity, package.revision, package.location);
        for old in trusted.iter().filter(|t| t.identity == package.identity) {
            text += &format!("      (approved at another revision: {})\n", old.revision);
        }
    }
    text + &format!("Review the code, then set this in {conf}:\n  {}", conf_line(trusted, unlisted))
}

/// Whether the build may skip Xcode's macro validation: true when every resolved macro package is
/// approved and at least one approved package is in the graph. An error names what isn't approved.
pub fn check(dir: &Path, trusted: &[Trust], conf: &str, environment: &[(String, String)]) -> Result<bool, String> {
    let packages = git_packages(dir)?;
    let (listed, unlisted): (Vec<&Package>, Vec<&Package>) = packages.iter()
        .partition(|p| trusted.iter().any(|t| t.identity == p.identity && t.revision == p.revision));
    let refused = with_macros(&unlisted, environment)?;
    if !refused.is_empty() {
        return Err(describe(trusted, &refused, conf));
    }
    for package in &listed { verify_checkout(package)? }
    Ok(!listed.is_empty())
}

/// What to add to a failed build's report when its log shows Xcode refusing a macro.
pub fn refusal_hint(log: &str, dir: &Path, trusted: Option<&[Trust]>, conf: &str, environment: &[(String, String)]) -> Option<String> {
    if !log.lines().any(|line| REFUSAL.iter().all(|part| line.contains(part))) { return None }
    if trusted.is_some() {
        return Some(format!("Xcode refused a package macro although TRUSTED_MACROS in {conf} was checked: report this, with the log."));
    }
    let explain = |why: String| format!("Xcode refused a package macro. Approve it with TRUSTED_MACROS=(\"package@<full git revision>\") in {conf}{why}.");
    let found = git_packages(dir).and_then(|packages| {
        let all: Vec<&Package> = packages.iter().collect();
        let macros = with_macros(&all, environment)?;
        Ok((!macros.is_empty()).then(|| describe(&[], &macros, conf)))
    });
    Some(match found {
        Ok(Some(text)) => format!("Xcode refused a package macro: {text}"),
        Ok(None) => explain(String::new()),
        Err(why) => explain(format!(" (the packages couldn't be listed: {why})")),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const A: &str = "1111111111111111111111111111111111111111";
    const B: &str = "2222222222222222222222222222222222222222";

    fn strings(items: &[&str]) -> Vec<String> { items.iter().map(|s| s.to_string()).collect() }

    #[test]
    fn only_a_full_revision_approves_a_package() {
        assert_eq!(parse(&[format!("Swift-Perception@{A}")]).unwrap(), [Trust { identity: "swift-perception".into(), revision: A.into() }]);
        for bad in ["swift-perception", "swift-perception@2.0.12", "swift-perception@597afd4", &format!("@{A}"), &format!("a b@{A}"), "*"] {
            assert!(parse(&strings(&[bad])).is_err(), "{bad}");
        }
    }

    fn state(kind: &str, name: &str) -> String {
        format!(r#"{{"object":{{"dependencies":[{{"packageRef":{{"identity":"kit","kind":"{kind}","location":"https://x/Kit.git"}},"state":{{"name":"{name}","checkoutState":{{"revision":"{A}"}}}},"subpath":"Kit"}}]}},"version":7}}"#)
    }

    #[test]
    fn git_packages_are_listed_and_folders_are_yours() {
        let dir = Path::new("/p");
        for kind in ["remoteSourceControl", "localSourceControl"] {
            let found = parse_state(state(kind, "sourceControlCheckout").as_bytes(), dir).unwrap();
            assert_eq!(found, [Package { identity: "kit".into(), location: "https://x/Kit.git".into(), revision: A.into(), checkout: "/p/checkouts/Kit".into() }]);
        }
        assert!(parse_state(state("fileSystem", "fileSystem").as_bytes(), dir).unwrap().is_empty());
        // What can't be pinned or understood is refused, never skipped.
        assert!(parse_state(state("registry", "registryDownload").as_bytes(), dir).is_err());
        assert!(parse_state(state("remoteSourceControl", "edited").as_bytes(), dir).is_err());
        assert!(parse_state(b"{}", dir).is_err());
    }

    #[test]
    fn a_missing_state_file_is_no_packages_and_a_broken_one_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        assert!(git_packages(dir.path()).unwrap().is_empty());
        fs::write(dir.path().join("workspace-state.json"), "nonsense").unwrap();
        assert!(git_packages(dir.path()).unwrap_err().contains("couldn't tell"));
    }

    #[test]
    fn a_cloned_packages_folder_in_the_arguments_is_followed() {
        let (dd, root) = (Path::new("/r/build/dd"), Path::new("/r"));
        assert_eq!(packages_dir(&strings(&["-scheme", "A"]), dd, root), Path::new("/r/build/dd/SourcePackages"));
        assert_eq!(packages_dir(&strings(&["-clonedSourcePackagesDirPath", "deps"]), dd, root), Path::new("/r/deps"));
        assert_eq!(packages_dir(&strings(&["-clonedSourcePackagesDirPath", "/deps"]), dd, root), Path::new("/deps"));
    }

    #[test]
    fn the_ready_made_line_keeps_other_approvals_and_replaces_the_old_revision() {
        let trusted = parse(&[format!("kit@{A}"), format!("other@{A}")]).unwrap();
        let kit = Package { identity: "kit".into(), location: "https://x/Kit.git".into(), revision: B.into(), checkout: "/c".into() };
        assert_eq!(conf_line(&trusted, &[&kit]), format!("TRUSTED_MACROS=(\"other@{A}\" \"kit@{B}\")"));
        let text = describe(&trusted, &[&kit], "/r/build-signing.conf");
        for part in ["kit at", B, "https://x/Kit.git", "approved at another revision", A, "/r/build-signing.conf"] {
            assert!(text.contains(part), "{part} in {text}");
        }
    }

    #[test]
    fn a_hint_appears_only_for_xcode_s_refusal() {
        let dir = tempfile::tempdir().unwrap();
        let log = "/x/Package.swift:PACKAGE-TARGET:KitImpl: error: Macro \u{201c}KitImpl\u{201d} from package \u{201c}Kit\u{201d} must be enabled before it can be used\n";
        assert!(refusal_hint("error: cannot find 'x'", dir.path(), None, "c", &[]).is_none());
        assert!(refusal_hint(log, dir.path(), None, "c", &[]).unwrap().contains("TRUSTED_MACROS"));
        assert!(refusal_hint(log, dir.path(), Some(&[]), "c", &[]).unwrap().contains("report this"));
    }

    /// Against the real SwiftPM: the version-specific manifest wins, and a target made in code counts.
    #[cfg(target_os = "macos")]
    #[test]
    fn swiftpm_decides_what_is_a_macro_target() {
        let dir = tempfile::tempdir().unwrap();
        let write = |name: &str, text: &str| fs::write(dir.path().join(name), text).unwrap();
        write("Package.swift", "// swift-tools-version:5.9\nimport PackageDescription\nlet package = Package(name: \"Kit\", targets: [.target(name: \"Kit\")])\n");
        let environment: Vec<(String, String)> = std::env::vars().collect();
        assert!(!declares_macro(dir.path(), &environment).unwrap());
        write("Package@swift-6.0.swift", "// swift-tools-version:6.0\nimport PackageDescription\nimport CompilerPluginSupport\n\
            var targets: [Target] = []\nfor name in [\"Impl\"] { targets.append(Target.macro(name: name)) }\nlet package = Package(name: \"Kit\", targets: targets)\n");
        assert!(declares_macro(dir.path(), &environment).unwrap());
        write("Package@swift-6.0.swift", "// swift-tools-version:6.0\nthis is not Swift\n");
        assert!(declares_macro(dir.path(), &environment).is_err());
    }
}
