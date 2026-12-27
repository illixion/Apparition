//! What a build was made from, as `store/lib/artifacts.js` records it (`snapshot`, `stamp`): each
//! git checkout or plain directory the project builds from (its local Swift packages too,
//! transitively), whether it had uncommitted changes, a digest of those changes, the resolved
//! package versions and the toolchain. Taken before and after the build, so a manifest can say
//! whether the sources stayed the same while it built.

use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    fs,
    path::{Path, PathBuf},
    process::Command,
};

use serde_json::{Value, json};

use super::{hex_sha256, file_digest};

/// Directories never walked for packages or a directory digest.
const SKIP_MANIFESTS: &[&str] = &[".build", "build", "DerivedData", "node_modules"];
const SKIP_DIRECTORY_STATE: &[&str] = &[".git", ".build", "build", "DerivedData", "node_modules", "target", ".DS_Store"];
const SKIP_RESOLVED: &[&str] = &["build", "DerivedData", "node_modules", "target", "vendor", "repos"];

fn git(dir: &Path, args: &[&str]) -> Option<Vec<u8>> {
    let output = Command::new("git").arg("-C").arg(dir).args(args).stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null()).output().ok()?;
    output.status.success().then_some(output.stdout)
}

fn git_required(dir: &Path, args: &[&str]) -> Result<Vec<u8>, String> {
    git(dir, args).ok_or_else(|| "git failed while recording build provenance".to_string())
}

fn trimmed(bytes: Vec<u8>) -> String {
    String::from_utf8_lossy(&bytes).trim().to_string()
}

#[cfg(unix)]
fn mode(meta: &fs::Metadata) -> u32 {
    std::os::unix::fs::MetadataExt::mode(meta)
}
#[cfg(not(unix))]
fn mode(_: &fs::Metadata) -> u32 {
    0
}

/// The content of a file for a digest: a symlink's target, else the file's SHA-256.
fn content(file: &Path, meta: &fs::Metadata) -> Result<String, String> {
    if meta.file_type().is_symlink() {
        Ok(fs::read_link(file).map_err(|e| e.to_string())?.to_string_lossy().into_owned())
    } else {
        Ok(file_digest(file)?.0)
    }
}

/// One checkout or directory: `artifacts.js`'s `sourceState`.
pub fn source_state(directory: &Path) -> Result<Value, String> {
    let Some(top) = git(directory, &["rev-parse", "--show-toplevel"]) else {
        let root = fs::canonicalize(directory).map_err(|e| e.to_string())?;
        let mut hash = ring::digest::Context::new(&ring::digest::SHA256);
        let mut files = 0u64;
        fn visit(dir: &Path, relative: &str, hash: &mut ring::digest::Context, files: &mut u64) -> Result<(), String> {
            let mut entries: Vec<_> = fs::read_dir(dir).map_err(|e| e.to_string())?.filter_map(Result::ok).collect();
            entries.sort_by_key(|e| e.file_name());
            for entry in entries {
                let name = entry.file_name().to_string_lossy().into_owned();
                if SKIP_DIRECTORY_STATE.contains(&name.as_str()) {
                    continue;
                }
                let path = entry.path();
                let relative = if relative.is_empty() { name } else { format!("{relative}/{name}") };
                let kind = entry.file_type().map_err(|e| e.to_string())?;
                if kind.is_dir() {
                    visit(&path, &relative, hash, files)?;
                } else if kind.is_file() || kind.is_symlink() {
                    let meta = fs::symlink_metadata(&path).map_err(|e| e.to_string())?;
                    hash.update(format!("{relative}\0{}\0", mode(&meta)).as_bytes());
                    hash.update(content(&path, &meta)?.as_bytes());
                    *files += 1;
                }
            }
            Ok(())
        }
        visit(&root, "", &mut hash, &mut files)?;
        return Ok(json!({
            "kind": "directory", "path": root, "commit": null, "branch": null, "dirty": true,
            "workingTreeSha256": hex(hash.finish().as_ref()), "files": files, "submodules": [],
        }));
    };
    let root = PathBuf::from(trimmed(top));
    let revision = git(&root, &["rev-parse", "--verify", "HEAD"]).map(trimmed);
    let status = git_required(&root, &["status", "--porcelain=v1", "-z", "--untracked-files=all"])?;
    let changes = match revision {
        Some(_) => git_required(&root, &["diff", "--binary", "--no-ext-diff", "HEAD", "--"])?,
        None => [git_required(&root, &["diff", "--binary", "--no-ext-diff", "--cached", "--"])?, git_required(&root, &["diff", "--binary", "--no-ext-diff", "--"])?].concat(),
    };
    let untracked_list = git_required(&root, &["ls-files", "--others", "--exclude-standard", "-z"])?;
    let mut untracked: Vec<String> = untracked_list.split(|b| *b == 0).filter(|n| !n.is_empty()).map(|n| String::from_utf8_lossy(n).into_owned()).collect();
    untracked.sort();
    let mut hash = ring::digest::Context::new(&ring::digest::SHA256);
    hash.update(&status);
    hash.update(&changes);
    for name in &untracked {
        let file = root.join(name);
        let meta = fs::symlink_metadata(&file).map_err(|e| e.to_string())?;
        hash.update(format!("\0{name}\0{}\0", mode(&meta)).as_bytes());
        hash.update(content(&file, &meta)?.as_bytes());
    }
    let branch = git(&root, &["symbolic-ref", "-q", "--short", "HEAD"]).map(trimmed);
    let stage = git_required(&root, &["ls-files", "--stage", "-z"])?;
    let submodules: Vec<String> = stage.split(|b| *b == 0).map(String::from_utf8_lossy)
        .filter(|row| row.starts_with("160000 "))
        .filter_map(|row| row.split_once('\t').map(|(_, path)| root.join(path).to_string_lossy().into_owned()))
        .collect();
    let mut state = json!({
        "kind": "git", "path": fs::canonicalize(&root).map_err(|e| e.to_string())?,
        "commit": revision, "branch": branch, "dirty": !status.is_empty() || revision.is_none(),
        "workingTreeSha256": hex(hash.finish().as_ref()), "submodules": submodules,
    });
    if !status.is_empty() {
        // What a person reads to see why a build is -dirty: `git status --short`'s lines, an
        // untracked folder as one line (`?? build/x/`), not the digest's file-by-file list.
        let changes = changed_paths(&root);
        state["changesTotal"] = json!(changes.len());
        state["changes"] = json!(changes.into_iter().take(MAX_LISTED_CHANGES).collect::<Vec<_>>());
    }
    Ok(state)
}

/// How many of a dirty source's changed paths a snapshot keeps (`changesTotal` counts them all).
const MAX_LISTED_CHANGES: usize = 20;

/// `git status --porcelain` lines (`XY path`), untracked folders collapsed, a rename as its new path.
fn changed_paths(root: &Path) -> Vec<String> {
    let Some(out) = git(root, &["status", "--porcelain=v1", "-z", "--untracked-files=normal"]) else { return Vec::new() };
    let mut entries = out.split(|b| *b == 0).filter(|e| !e.is_empty());
    let mut lines = Vec::new();
    while let Some(entry) = entries.next() {
        let line = String::from_utf8_lossy(entry).into_owned();
        // With -z a rename or copy is followed by its old path as an entry of its own.
        if matches!(line.as_bytes().first(), Some(b'R' | b'C')) {
            entries.next();
        }
        lines.push(line);
    }
    lines
}

/// Why a snapshot is dirty, for a person: one `(name, what)` per dirty source, such as
/// `("DebugTrace", "untracked build/sym-motion/")`. A build stamps -dirty when any source the app
/// built against had uncommitted changes, packages included, so this names the one that did.
pub fn dirty_sources(snapshot: &Value) -> Vec<(String, String)> {
    snapshot["sources"].as_array().into_iter().flatten()
        .filter(|s| s["dirty"].as_bool() == Some(true))
        .map(|s| {
            let path = s["path"].as_str().unwrap_or_default();
            let name = Path::new(path).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| path.to_string());
            (name, describe_changes(s))
        })
        .collect()
}

/// A dirty source's changes in a few words: the first three paths and how many more.
pub fn describe_changes(source: &Value) -> String {
    if source["kind"] == "directory" {
        return "not a git checkout".to_string();
    }
    if source["commit"].is_null() {
        return "no commit yet".to_string();
    }
    let Some(changes) = source["changes"].as_array() else { return "uncommitted changes".to_string() };
    let total = source["changesTotal"].as_u64().unwrap_or(changes.len() as u64) as usize;
    let mut words: Vec<String> = changes.iter().filter_map(Value::as_str).take(3).map(|line| {
        let (code, path) = if line.len() > 3 { (&line[..2], &line[3..]) } else { (line, "") };
        let kind = match code {
            "??" => "untracked",
            c if c.contains('U') => "conflicted",
            c if c.contains('D') => "deleted",
            c if c.contains('A') => "added",
            c if c.contains('R') => "renamed",
            c if c.contains('M') || c.contains('T') => "modified",
            _ => "changed",
        };
        format!("{kind} {path}")
    }).collect();
    if total > words.len() {
        words.push(format!("and {} more", total - words.len()));
    }
    if words.is_empty() { "uncommitted changes".to_string() } else { words.join(", ") }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Every `Package.resolved` under `directory` (six levels down at most), with its digest.
fn resolved_packages(directory: &Path) -> Vec<Value> {
    let mut files = BTreeSet::new();
    fn visit(dir: &Path, depth: usize, files: &mut BTreeSet<PathBuf>) {
        let Ok(entries) = fs::read_dir(dir) else { return };
        for entry in entries.filter_map(Result::ok) {
            let name = entry.file_name().to_string_lossy().into_owned();
            let Ok(kind) = entry.file_type() else { continue };
            if name == "Package.resolved" && kind.is_file() {
                files.insert(entry.path());
            }
            if kind.is_dir() && depth < 6 && !name.starts_with('.') && !SKIP_RESOLVED.contains(&name.as_str()) {
                visit(&entry.path(), depth + 1, files);
            }
        }
    }
    visit(directory, 0, &mut files);
    files.into_iter().filter_map(|file| {
        let (sha256, bytes) = file_digest(&file).ok()?;
        Some(json!({ "path": file.strip_prefix(directory).unwrap_or(&file), "sha256": sha256, "bytes": bytes }))
    }).collect()
}

/// The local package directories the Xcode projects and Swift package manifests under `top`
/// reference by relative path (`projects.js`'s `localPackageRefs`).
pub fn local_package_refs(top: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    fn walk(dir: &Path, depth: usize, out: &mut Vec<PathBuf>) {
        let Ok(entries) = fs::read_dir(dir) else { return };
        for entry in entries.filter_map(Result::ok) {
            let name = entry.file_name().to_string_lossy().into_owned();
            let path = entry.path();
            if name == "Package.swift" {
                for relative in package_swift_paths(&fs::read_to_string(&path).unwrap_or_default()) {
                    out.push(normalize(&dir.join(relative)));
                }
            } else if name.ends_with(".xcodeproj") {
                for relative in pbxproj_paths(&fs::read_to_string(path.join("project.pbxproj")).unwrap_or_default()) {
                    out.push(normalize(&dir.join(relative)));
                }
            } else if depth < 4 && !name.starts_with('.') && !SKIP_MANIFESTS.contains(&name.as_str())
                && entry.file_type().is_ok_and(|k| k.is_dir() || k.is_symlink())
            {
                walk(&path, depth + 1, out);
            }
        }
    }
    walk(top, 0, &mut out);
    out
}

/// `path.resolve`: `..` and `.` folded away without touching the disk.
fn normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for part in path.components() {
        match part {
            std::path::Component::ParentDir => { out.pop(); }
            std::path::Component::CurDir => {}
            other => out.push(other),
        }
    }
    out
}

/// `.package(path: "…")` and `.package(name: "…", path: "…")` in a manifest.
fn package_swift_paths(text: &str) -> Vec<String> {
    let mut found = Vec::new();
    let mut rest = text;
    while let Some(at) = rest.find(".package(") {
        rest = &rest[at + ".package(".len()..];
        let mut cursor = rest.trim_start();
        if let Some(after) = cursor.strip_prefix("name:") {
            let after = after.trim_start();
            let Some(after) = after.strip_prefix('"') else { continue };
            let Some(end) = after.find('"') else { continue };
            let after = after[end + 1..].trim_start();
            let Some(after) = after.strip_prefix(',') else { continue };
            cursor = after.trim_start();
        }
        let Some(after) = cursor.strip_prefix("path:") else { continue };
        let Some(after) = after.trim_start().strip_prefix('"') else { continue };
        if let Some(end) = after.find('"').filter(|&end| end > 0) {
            found.push(after[..end].to_string());
        }
    }
    found
}

/// `isa = XCLocalSwiftPackageReference; relativePath = …;` in a project file.
fn pbxproj_paths(text: &str) -> Vec<String> {
    let mut found = Vec::new();
    let marker = "isa = XCLocalSwiftPackageReference;";
    let mut rest = text;
    while let Some(at) = rest.find(marker) {
        rest = &rest[at + marker.len()..];
        let Some(after) = rest.trim_start().strip_prefix("relativePath = ") else { continue };
        let after = after.strip_prefix('"').unwrap_or(after);
        let end = after.find(|c| c == '"' || c == ';' || c == '\n').unwrap_or(after.len());
        if end > 0 && after[end..].trim_start_matches('"').starts_with(';') {
            found.push(after[..end].to_string());
        }
    }
    found
}

/// The toolchain, with the confs' environment (`DEVELOPER_DIR`).
fn toolchain(environment: &[(String, String)]) -> Result<Value, String> {
    let run = |program: &str, args: &[&str]| -> Result<String, String> {
        let output = Command::new(program).args(args).envs(environment.iter().map(|(k, v)| (k, v)))
            .stdin(std::process::Stdio::null()).stderr(std::process::Stdio::null()).output()
            .map_err(|e| format!("{program}: {e}"))?;
        if !output.status.success() {
            return Err(format!("{program} failed while recording build provenance"));
        }
        Ok(trimmed(output.stdout))
    };
    Ok(json!({ "xcode": run("xcodebuild", &["-version"])?, "swift": run("xcrun", &["swiftc", "--version"])? }))
}

/// `snapshot(project, { argumentsFile })`: the sources `project` builds from, now. With
/// `content` (the build's arguments with nothing in them that depends on where the checkout is) and
/// the toolchain, it also gets a `content` identity: the same for the same code, committed or not,
/// in any checkout (`apparition_service::content`).
pub fn snapshot(project: &Path, arguments: Option<&[u8]>, environment: Option<&[(String, String)]>, content: Option<&[String]>) -> Result<Value, String> {
    let project_root = fs::canonicalize(project).map_err(|e| e.to_string())?;
    // Repositories holding a referenced package somewhere below their root.
    let mut nested = BTreeSet::new();
    let mut seen = BTreeSet::new();
    let mut roots: BTreeMap<String, Value> = BTreeMap::new();
    let mut missing = Vec::new();
    let mut queue: VecDeque<PathBuf> = VecDeque::from([normalize(&std::path::absolute(project).map_err(|e| e.to_string())?)]);
    while let Some(directory) = queue.pop_front() {
        let Ok(canonical) = fs::canonicalize(&directory) else {
            missing.push(directory.to_string_lossy().into_owned());
            continue;
        };
        if !seen.insert(canonical.clone()) {
            continue;
        }
        let mut source = source_state(&canonical)?;
        let path = source["path"].as_str().unwrap_or_default().to_string();
        if canonical != Path::new(&path) {
            nested.insert(path.clone());
        }
        if !roots.contains_key(&path) {
            source["resolvedPackages"] = Value::Array(resolved_packages(Path::new(&path)));
            for submodule in source["submodules"].as_array().cloned().unwrap_or_default() {
                if let Some(s) = submodule.as_str() {
                    queue.push_back(PathBuf::from(s));
                }
            }
            roots.insert(path, source);
        }
        queue.extend(local_package_refs(&canonical));
    }
    missing.sort();
    let mut named = Vec::new();
    for (path, source) in roots.iter_mut() {
        let is_project = project_root.starts_with(path);
        // Everything in it counts, not just the folders of a package at its root.
        let whole = is_project || nested.contains(path);
        let digest = if source["kind"] == "git" { apparition_service::content::of_checkout(Path::new(path), whole) }
            else { source["workingTreeSha256"].as_str().map(String::from) };
        source["contentSha256"] = json!(digest);
        source["contentWhole"] = json!(whole);
        let name = if is_project { ".".into() } else { Path::new(path).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default() };
        named.push((name, digest));
    }
    // A package that isn't there (one behind a trait nothing enables) is part of what was built too.
    named.extend(missing.iter().map(|m| (Path::new(m).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default(), Some("missing".to_string()))));
    let sources: Vec<Value> = roots.into_values().collect();
    let any_dirty = sources.iter().any(|s| s["dirty"].as_bool() == Some(true));
    let builder = std::env::current_exe().ok().and_then(|exe| {
        let (sha256, bytes) = file_digest(&exe).ok()?;
        Some(json!([{ "file": "apparition", "sha256": sha256, "bytes": bytes }]))
    }).unwrap_or(json!([]));
    let mut result = json!({
        "scope": "git-or-directory-and-resolved-packages", "builder": builder, "sources": sources,
        "missing": missing, "anyDirty": any_dirty,
        "argumentsSha256": arguments.map(hex_sha256),
    });
    if let Some(environment) = environment {
        result["toolchain"] = toolchain(environment)?;
    }
    result["content"] = match content {
        Some(arguments) => json!(apparition_service::content::identity(&named, arguments, &result["toolchain"])),
        None => Value::Null,
    };
    result["fingerprint"] = Value::String(hex_sha256(serde_json::to_string(&result).map_err(|e| e.to_string())?.as_bytes()));
    Ok(result)
}

/// Whether two snapshots around a build are of the same sources: identical, or with the same content
/// (a test edited, or the code committed, while it compiled).
pub fn unchanged(before: &Value, after: &Value) -> bool {
    before["fingerprint"] == after["fingerprint"] || before["content"].is_string() && before["content"] == after["content"]
}

/// `stamp`, the build number: `<short commit>[-<packages>][-dirty]`, or empty for a project
/// outside git.
///
/// - `<packages>` is six hex digits naming the commits of the local packages the app built
///   against (RAVESDK, vergence, ...), so a rebuild for a package change has a build number of its
///   own and every client (Apparition, AltStore, the Store's page) sees it as an update. A package
///   is named by its folder, not its path, so a build clone and the checkout stamp alike. An app
///   with no local packages has no tag.
/// - `-dirty`: the project or a package had uncommitted changes.
pub fn stamp(snapshot: &Value, project: &Path) -> Result<String, String> {
    let directory = fs::canonicalize(project).map_err(|e| e.to_string())?;
    let sources: Vec<&Value> = snapshot["sources"].as_array().into_iter().flatten().collect();
    let source = sources.iter().copied()
        .filter(|s| s["path"].as_str().is_some_and(|p| directory.starts_with(p)))
        .max_by_key(|s| s["path"].as_str().map(str::len).unwrap_or(0))
        .ok_or("the source snapshot is missing the project")?;
    let Some(commit) = source["commit"].as_str() else { return Ok(String::new()) };
    let short = git(project, &["rev-parse", "--short", commit]).map(trimmed).ok_or("cannot resolve the captured commit")?;
    let packages: Vec<&Value> = sources.iter().copied().filter(|s| s["path"] != source["path"]).collect();
    let tag = packages_tag(&packages);
    let dirty = sources.iter().any(|s| s["dirty"].as_bool() == Some(true));
    Ok(format!("{short}{}{}", tag.map(|t| format!("-{t}")).unwrap_or_default(), if dirty { "-dirty" } else { "" }))
}

/// Six hex digits over each package's folder name and commit (and its working tree when it isn't
/// one commit), or None without packages.
pub fn packages_tag(packages: &[&Value]) -> Option<String> {
    if packages.is_empty() {
        return None;
    }
    let mut lines: Vec<String> = packages.iter().map(|s| {
        let name = s["path"].as_str().and_then(|p| Path::new(p).file_name()).map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        let exact = s["commit"].is_string() && s["dirty"].as_bool() != Some(true);
        format!("{name}\t{}\t{}", s["commit"].as_str().unwrap_or(""), if exact { "" } else { s["workingTreeSha256"].as_str().unwrap_or("") })
    }).collect();
    lines.sort();
    Some(hex_sha256(lines.join("\n").as_bytes())[..6].to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(dir: &Path, args: &[&str]) {
        let status = Command::new("git").arg("-C").arg(dir).args(args)
            .env("GIT_AUTHOR_NAME", "Test").env("GIT_AUTHOR_EMAIL", "test@example.com")
            .env("GIT_COMMITTER_NAME", "Test").env("GIT_COMMITTER_EMAIL", "test@example.com")
            .stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null()).status().unwrap();
        assert!(status.success(), "git {args:?}");
    }

    #[test]
    fn package_references_are_found_in_both_kinds_of_manifest() {
        let swift = r#"
            dependencies: [
                .package(path: "../RAVESDK"),
                .package(name: "DebugTrace", path: "../../DebugTrace"),
                .package(url: "https://example.com/x.git", from: "1.0.0"),
            ]"#;
        assert_eq!(package_swift_paths(swift), ["../RAVESDK", "../../DebugTrace"]);
        let pbxproj = "A1 /* XCLocalSwiftPackageReference \"x\" */ = {\n\t\t\tisa = XCLocalSwiftPackageReference;\n\t\t\trelativePath = ../RAVEEngine;\n\t\t};\n\
                       B2 = {\n\t\t\tisa = XCLocalSwiftPackageReference;\n\t\t\trelativePath = \"../Some Package\";\n\t\t};";
        assert_eq!(pbxproj_paths(pbxproj), ["../RAVEEngine", "../Some Package"]);
    }

    #[test]
    fn a_checkout_and_its_local_package_are_both_recorded_and_stamped() {
        let dir = tempfile::tempdir().unwrap();
        let app = dir.path().join("App");
        let package = dir.path().join("Kit");
        fs::create_dir_all(app.join("Sources")).unwrap();
        fs::create_dir_all(&package).unwrap();
        fs::write(app.join("Package.swift"), "let p = Package(dependencies: [.package(path: \"../Kit\")])").unwrap();
        fs::write(app.join("Sources/main.swift"), "print(1)").unwrap();
        fs::write(package.join("Package.resolved"), "{}").unwrap();
        run(&app, &["init", "-q", "-b", "main"]);
        run(&app, &["add", "."]);
        run(&app, &["commit", "-q", "-m", "one"]);

        let clean = snapshot(&app, Some(b"args"), None, None).unwrap();
        // Kit is a plain directory, which always counts as changed.
        assert_eq!(clean["anyDirty"], serde_json::json!(true));
        let sources = clean["sources"].as_array().unwrap();
        assert_eq!(sources.len(), 2, "{clean:#}");
        let kit = sources.iter().find(|s| s["kind"] == "directory").unwrap();
        assert_eq!(kit["resolvedPackages"][0]["path"], "Package.resolved");
        // The app's own checkout is clean.
        assert_eq!(sources.iter().find(|s| s["kind"] == "git").unwrap()["dirty"], serde_json::json!(false));
        assert_eq!(clean["argumentsSha256"], serde_json::json!(hex_sha256(b"args")));
        let short = trimmed(git(&app, &["rev-parse", "--short", "HEAD"]).unwrap());
        // A package that is no commit makes the build dirty, whatever the app's state.
        let stamped = stamp(&clean, &app).unwrap();
        assert!(stamped.starts_with(&format!("{short}-")) && stamped.ends_with("-dirty") && stamped.len() == short.len() + 13, "{stamped}");
        assert_eq!(snapshot(&app, Some(b"args"), None, None).unwrap()["fingerprint"], clean["fingerprint"], "the same sources give the same fingerprint");

        // Committed, the package is named by its commit: the stamp is clean and changes with it.
        run(&package, &["init", "-q", "-b", "main"]);
        run(&package, &["add", "."]);
        run(&package, &["commit", "-q", "-m", "kit"]);
        let committed = stamp(&snapshot(&app, Some(b"args"), None, None).unwrap(), &app).unwrap();
        let tag = committed.strip_prefix(&format!("{short}-")).unwrap();
        assert!(tag.len() == 6 && tag.bytes().all(|b| b.is_ascii_hexdigit()), "{committed}");
        fs::write(package.join("Package.resolved"), "{\"v\":2}").unwrap();
        run(&package, &["commit", "-q", "-am", "kit 2"]);
        let moved = stamp(&snapshot(&app, Some(b"args"), None, None).unwrap(), &app).unwrap();
        assert!(moved.starts_with(&format!("{short}-")) && moved != committed && !moved.ends_with("-dirty"), "{moved}");

        fs::write(app.join("Sources/main.swift"), "print(2)").unwrap();
        let edited = snapshot(&app, Some(b"args"), None, None).unwrap();
        assert_ne!(edited["fingerprint"], clean["fingerprint"]);
        assert_eq!(stamp(&edited, &app).unwrap(), format!("{moved}-dirty"));
        assert_eq!(dirty_sources(&edited), [("App".to_string(), "modified Sources/main.swift".to_string())]);

        // A clean app with build output left untracked in a package: the package is named, and
        // the folder is one line, not its files.
        run(&app, &["checkout", "-q", "--", "Sources/main.swift"]);
        fs::create_dir_all(package.join("build/out")).unwrap();
        for n in 0 .. 30 {
            fs::write(package.join(format!("build/out/{n}.o")), "x").unwrap();
        }
        let left = snapshot(&app, Some(b"args"), None, None).unwrap();
        assert!(stamp(&left, &app).unwrap().ends_with("-dirty"));
        assert_eq!(dirty_sources(&left), [("Kit".to_string(), "untracked build/".to_string())]);
        fs::write(package.join("Package.resolved"), "{\"v\":3}").unwrap();
        for n in 0 .. 4 {
            fs::write(package.join(format!("new{n}.swift")), "x").unwrap();
        }
        let many = snapshot(&app, Some(b"args"), None, None).unwrap();
        assert_eq!(dirty_sources(&many)[0].1, "modified Package.resolved, untracked build/, untracked new0.swift, and 3 more");
    }

    #[test]
    fn the_content_identity_survives_a_commit_and_another_checkout() {
        let dir = tempfile::tempdir().unwrap();
        let make = |parent: &str| {
            let (app, kit) = (dir.path().join(parent).join("App"), dir.path().join(parent).join("Kit"));
            fs::create_dir_all(app.join("Sources")).unwrap();
            fs::create_dir_all(kit.join("Sources")).unwrap();
            fs::write(app.join("Package.swift"), "let p = Package(dependencies: [.package(path: \"../Kit\")])").unwrap();
            fs::write(app.join("Sources/main.swift"), "print(1)").unwrap();
            fs::write(kit.join("Package.swift"), "let p = Package()").unwrap();
            for repo in [&app, &kit] {
                run(repo, &["init", "-q", "-b", "main"]);
                run(repo, &["add", "."]);
                run(repo, &["commit", "-q", "-m", parent]);
            }
            (app, kit)
        };
        let args = ["-scheme".to_string(), "App".to_string()];
        let of = |app: &Path| snapshot(app, Some(b"args"), None, Some(&args)).unwrap();
        let (app, kit) = make("one");
        let (other, _) = make("two");
        assert!(of(&app)["content"].is_string());
        assert_eq!(of(&app)["content"], of(&other)["content"], "another checkout, with other commits");
        assert_ne!(of(&app)["fingerprint"], of(&other)["fingerprint"]);

        fs::write(app.join("Sources/main.swift"), "print(2)").unwrap();
        let dirty = of(&app);
        assert_ne!(dirty["content"], of(&other)["content"]);
        run(&app, &["commit", "-q", "-am", "two"]);
        let committed = of(&app);
        assert_eq!(dirty["content"], committed["content"], "the build of the uncommitted code is the build of the commit");
        assert!(unchanged(&dirty, &committed));

        fs::create_dir_all(kit.join("Tests/KitTests")).unwrap();
        fs::write(kit.join("Tests/KitTests/t.swift"), "t").unwrap();
        assert_eq!(of(&app)["content"], committed["content"], "a package's tests aren't in the app");
        fs::write(kit.join("Sources/k.swift"), "k").unwrap();
        assert_ne!(of(&app)["content"], committed["content"]);
        assert_eq!(snapshot(&app, Some(b"args"), None, None).unwrap()["content"], Value::Null);
    }

    #[test]
    fn older_snapshots_without_changes_still_read() {
        let snapshot = json!({ "sources": [
            { "kind": "git", "path": "/x/DebugTrace", "commit": "abc", "dirty": true },
            { "kind": "git", "path": "/x/App", "commit": "def", "dirty": false },
            { "kind": "directory", "path": "/x/Loose", "commit": null, "dirty": true },
        ] });
        assert_eq!(dirty_sources(&snapshot), [
            ("DebugTrace".to_string(), "uncommitted changes".to_string()),
            ("Loose".to_string(), "not a git checkout".to_string()),
        ]);
    }

    #[test]
    fn the_package_tag_names_folders_not_paths() {
        let at = |path: &str, commit: &str| json!({ "path": path, "commit": commit, "dirty": false, "workingTreeSha256": "x" });
        let (a, b) = (at("/Users/me/Projects/vergence", "abc"), at("/data/build-clones/Hypnos/main/vergence", "abc"));
        assert_eq!(packages_tag(&[&a]), packages_tag(&[&b]), "a build clone stamps like the checkout");
        assert_ne!(packages_tag(&[&a]), packages_tag(&[&at("/Users/me/Projects/vergence", "abd")]));
        assert_eq!(packages_tag(&[]), None);
    }

    #[test]
    fn the_working_tree_digest_matches_the_stores() {
        // The same fixture and literal sit in service/src/drift.rs's tests: the Store compares its
        // own digest of the checkout with the one recorded here.
        let dir = tempfile::tempdir().unwrap();
        run(dir.path(), &["init", "-q", "-b", "main"]);
        fs::write(dir.path().join("a.txt"), "tracked\n").unwrap();
        run(dir.path(), &["add", "."]);
        run(dir.path(), &["commit", "-q", "-m", "one"]);
        fs::write(dir.path().join("a.txt"), "edited\n").unwrap();
        fs::write(dir.path().join("u.txt"), "untracked\n").unwrap();
        assert_eq!(source_state(dir.path()).unwrap()["workingTreeSha256"], "341b584c4c0b33f65b0c48f0d0f67255c66335070e3d9f1172cc5494a72505da");
    }

    #[test]
    fn a_project_outside_git_has_no_stamp() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("a.txt"), "a").unwrap();
        let snap = snapshot(dir.path(), None, None, None).unwrap();
        assert_eq!(snap["sources"][0]["kind"], "directory");
        assert_eq!(snap["sources"][0]["files"], serde_json::json!(1));
        assert_eq!(stamp(&snap, dir.path()).unwrap(), "");
    }
}
