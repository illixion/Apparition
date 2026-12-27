//! What a build is made of, by content: the identity that decides whether a kept build can be used
//! again and whether an installed one is behind.
//!
//! A commit names more than a build compiles (tests, docs), and says nothing about uncommitted code.
//! An agent builds from uncommitted code, tries it on a device, then commits that same code: by commit
//! the kept build is stale at once and gets built again, by content it is still the build of that
//! commit. So each source (the app, each local package, each submodule) gets a digest of the files
//! that can change the app, which is the same whether they are committed, staged or only on disk, and
//! wherever the checkout is.
//!
//! Left out, for the app's own repository: `Tests` folders, and at the top level docs, CI, agent
//! notes and Markdown. A Markdown file deeper down counts, since an app can bundle it. For a package:
//! everything but its manifest and the folders its targets build from.
//!
//! The digest is over sorted `<mode> <git blob id> <path>` lines, so a tree in Git and one on disk
//! give the same answer without reading unchanged files. None means "can't tell", never "the same".

use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    io::Write,
    path::Path,
    process::{Command, Stdio},
};

/// Part of every build's content identity. Raise it when `apparition build` changes what it puts into
/// an app, so builds kept by an older builder aren't used for a newer one.
pub const RECIPE: u32 = 1;

fn git(dir: &Path, args: &[&str]) -> Option<Vec<u8>> {
    let out = Command::new("git").arg("-C").arg(dir).args(args).stdin(Stdio::null()).stderr(Stdio::null()).output().ok()?;
    out.status.success().then_some(out.stdout)
}

/// `git hash-object` with `input` on stdin: blob ids, through the same filters a commit uses.
fn hash_object(dir: &Path, args: &[&str], input: &[u8]) -> Option<String> {
    let mut child = Command::new("git").arg("-C").arg(dir).arg("hash-object").args(args)
        .stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null()).spawn().ok()?;
    let mut stdin = child.stdin.take()?;
    let input = input.to_vec();
    // Written from a thread: Git answers while it reads, and a full pipe both ways would stall.
    let writer = std::thread::spawn(move || stdin.write_all(&input).is_ok());
    let out = child.wait_with_output().ok()?;
    (writer.join().ok()? && out.status.success()).then(|| String::from_utf8_lossy(&out.stdout).into_owned())
}

fn sha256(bytes: &[u8]) -> String {
    ring::digest::digest(&ring::digest::SHA256, bytes).as_ref().iter().map(|b| format!("{b:02x}")).collect()
}

/// The folders a package's targets build from: SwiftPM's own places and every `path:` in Package.swift.
pub fn package_folders(manifest: &str) -> Vec<String> {
    let mut out: Vec<String> = ["Sources", "Plugins", "Macros"].map(String::from).to_vec();
    let mut rest = manifest;
    while let Some(at) = rest.find("path:") {
        rest = &rest[at + 5..];
        if let Some(body) = rest.trim_start().strip_prefix('"') {
            if let Some(end) = body.find('"') {
                let folder = body[..end].trim_start_matches("./").trim_end_matches('/').to_string();
                // `.package(path: "../X")` names another package, not a folder of this one.
                if !folder.is_empty() && !folder.starts_with("..") && !folder.starts_with('/') && !out.contains(&folder) {
                    out.push(folder);
                }
            }
        }
    }
    out
}

/// Whether a file can change the app. `package`: the folders of a package at the root of its
/// repository; None for the app's own repository, or one whose packages lie deeper.
pub fn counts(file: &str, package: Option<&[String]>) -> bool {
    let parts: Vec<&str> = file.split('/').collect();
    let (name, dirs) = (parts[parts.len() - 1], &parts[..parts.len() - 1]);
    if dirs.iter().any(|d| *d == "tests" || d.ends_with("Tests")) {
        return false;
    }
    match package {
        Some(folders) => {
            dirs.is_empty() && name.starts_with("Package") && (name.ends_with(".swift") || name == "Package.resolved")
                || folders.iter().any(|f| f == "." || file == f || file.strip_prefix(f.as_str()).is_some_and(|r| r.starts_with('/')))
        }
        None => match dirs.first() {
            Some(top) => !matches!(*top, "Docs" | "docs" | "Documentation" | ".github" | ".claude" | ".vscode"),
            None => {
                let lower = name.to_ascii_lowercase();
                !(lower.ends_with(".md") || lower.ends_with(".markdown") || lower.starts_with("license") || lower == ".gitignore")
            }
        },
    }
}

/// The digest of a set of files, each `path -> (mode, blob)`.
fn digest(files: &BTreeMap<String, (String, String)>, package: Option<&[String]>) -> String {
    let mut text = String::new();
    for (path, (mode, blob)) in files.iter().filter(|(path, _)| counts(path, package)) {
        text.push_str(&format!("{mode} {blob} {path}\0"));
    }
    sha256(text.as_bytes())
}

/// The folders to look at in a repository whose root manifest reads `manifest`.
fn folders(manifest: Option<String>, is_app: bool) -> Option<Vec<String>> {
    if is_app { None } else { manifest.map(|m| package_folders(&m)) }
}

/// The content of `rev` in the repository at `root`. `is_app`: the app's own repository, or one whose
/// package isn't at its root; everything but its tests and docs counts.
pub fn of_commit(root: &Path, rev: &str, is_app: bool) -> Option<String> {
    let manifest = git(root, &["show", &format!("{rev}:Package.swift")]).map(|b| String::from_utf8_lossy(&b).into_owned());
    let list = git(root, &["ls-tree", "-r", "-z", rev])?;
    let mut files = BTreeMap::new();
    for row in list.split(|b| *b == 0).filter(|r| !r.is_empty()) {
        let row = std::str::from_utf8(row).ok()?;
        let (meta, path) = row.split_once('\t')?;
        let mut meta = meta.split(' ');
        let (mode, kind, blob) = (meta.next()?, meta.next()?, meta.next()?);
        // A submodule is a source of its own.
        if kind == "blob" {
            files.insert(path.to_string(), (mode.to_string(), blob.to_string()));
        }
    }
    Some(digest(&files, folders(manifest, is_app).as_deref()))
}

/// The content of the checkout at `root` as it is on disk, committed or not. None when a file can't
/// be read, or an untracked folder is a repository of its own, whose files Git won't list.
pub fn of_checkout(root: &Path, is_app: bool) -> Option<String> {
    let package = folders(std::fs::read_to_string(root.join("Package.swift")).ok(), is_app);
    let package = package.as_deref();
    let mut files = BTreeMap::new();
    for row in git(root, &["ls-files", "--stage", "-z"])?.split(|b| *b == 0).filter(|r| !r.is_empty()) {
        let row = std::str::from_utf8(row).ok()?;
        let (meta, path) = row.split_once('\t')?;
        let mut meta = meta.split(' ');
        let (mode, blob) = (meta.next()?, meta.next()?);
        if mode != "160000" {
            files.insert(path.to_string(), (mode.to_string(), blob.to_string()));
        }
    }
    // What differs from the index on disk, and what Git doesn't track yet.
    let mut look = BTreeSet::new();
    for args in [&["diff-files", "--name-only", "-z", "--ignore-submodules=all"][..], &["ls-files", "--others", "--exclude-standard", "-z"][..]] {
        for path in git(root, args)?.split(|b| *b == 0).filter(|p| !p.is_empty()) {
            look.insert(std::str::from_utf8(path).ok()?.to_string());
        }
    }
    let mut plain = Vec::new();
    for path in look.into_iter().filter(|p| counts(p.trim_end_matches('/'), package)) {
        if path.ends_with('/') || path.contains('\n') {
            return None;
        }
        files.remove(&path);
        let full = root.join(&path);
        let meta = match std::fs::symlink_metadata(&full) {
            Ok(meta) => meta,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(_) => return None,
        };
        if meta.file_type().is_symlink() {
            let target = std::fs::read_link(&full).ok()?;
            let blob = hash_object(root, &["--stdin"], target.to_str()?.as_bytes())?;
            files.insert(path, ("120000".into(), blob.trim().to_string()));
        } else if meta.is_file() {
            plain.push((path, if executable(&meta) { "100755" } else { "100644" }));
        }
    }
    if !plain.is_empty() {
        let names: String = plain.iter().map(|(path, _)| format!("{path}\n")).collect();
        let blobs = hash_object(root, &["--stdin-paths"], names.as_bytes())?;
        let blobs: Vec<&str> = blobs.lines().collect();
        if blobs.len() != plain.len() {
            return None;
        }
        for ((path, mode), blob) in plain.into_iter().zip(blobs) {
            files.insert(path, (mode.to_string(), blob.to_string()));
        }
    }
    Some(digest(&files, package))
}

#[cfg(unix)]
fn executable(meta: &std::fs::Metadata) -> bool {
    std::os::unix::fs::PermissionsExt::mode(&meta.permissions()) & 0o100 != 0
}
#[cfg(not(unix))]
fn executable(_: &std::fs::Metadata) -> bool {
    false
}

/// One build's content identity: its sources by name (the app's is `.`, so a worktree under another
/// name matches), what it was built with, and the toolchain. None when any source can't be told.
pub fn identity(sources: &[(String, Option<String>)], arguments: &[String], toolchain: &Value) -> Option<String> {
    let mut named: Vec<(&str, &str)> = sources.iter().map(|(name, content)| Some((name.as_str(), content.as_deref()?))).collect::<Option<_>>()?;
    named.sort();
    Some(sha256(json!({ "recipe": RECIPE, "sources": named, "arguments": arguments, "toolchain": toolchain }).to_string().as_bytes()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn run(dir: &Path, args: &[&str]) {
        let status = Command::new("git").arg("-C").arg(dir).args(args)
            .env("GIT_AUTHOR_NAME", "T").env("GIT_AUTHOR_EMAIL", "t@example.com")
            .env("GIT_COMMITTER_NAME", "T").env("GIT_COMMITTER_EMAIL", "t@example.com")
            .stdout(Stdio::null()).stderr(Stdio::null()).status().unwrap();
        assert!(status.success(), "git {args:?}");
    }

    fn put(dir: &Path, file: &str, text: &str) {
        let path = dir.join(file);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    fn repo(files: &[(&str, &str)]) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        run(dir.path(), &["init", "-q", "-b", "main"]);
        for (file, text) in files {
            put(dir.path(), file, text);
        }
        run(dir.path(), &["add", "-A"]);
        run(dir.path(), &["commit", "-q", "-m", "one"]);
        dir
    }

    #[test]
    fn code_is_the_same_before_and_after_it_is_committed() {
        let dir = repo(&[("App/a.swift", "1"), ("App/gone.swift", "x"), ("run.sh", "r")]);
        let root = dir.path();
        let first = of_checkout(root, true).unwrap();
        assert_eq!(first, of_commit(root, "HEAD", true).unwrap(), "a clean checkout is its commit");

        put(root, "App/a.swift", "2");
        put(root, "App/new.swift", "n");
        fs::remove_file(root.join("App/gone.swift")).unwrap();
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink("a.swift", root.join("App/link.swift")).unwrap();
            fs::set_permissions(root.join("run.sh"), std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
        }
        let edited = of_checkout(root, true).unwrap();
        assert_ne!(edited, first);
        run(root, &["add", "App/new.swift"]);
        assert_eq!(of_checkout(root, true).unwrap(), edited, "staging changes nothing");
        run(root, &["add", "-A"]);
        run(root, &["commit", "-q", "-m", "two"]);
        assert_eq!(of_checkout(root, true).unwrap(), edited);
        assert_eq!(of_commit(root, "HEAD", true).unwrap(), edited, "committing changes nothing");
        assert_eq!(of_commit(root, "HEAD~1", true).unwrap(), first);
    }

    #[test]
    fn tests_docs_and_a_packages_other_folders_do_not_count() {
        let dir = repo(&[("Package.swift", "let p = Package(targets: [.target(name: \"K\"), .target(name: \"C\", path: \"Lib/C\")])"), ("Sources/K/k.swift", "k"), ("Lib/C/c.c", "c")]);
        let root = dir.path();
        let before = of_checkout(root, false).unwrap();
        for file in ["build/out.o", "Tests/KTests/t.swift", "README.md", ".claude/rules/x.md", "Tools/t.swift"] {
            put(root, file, "x");
        }
        assert_eq!(of_checkout(root, false).unwrap(), before);
        put(root, "Lib/C/c.c", "d");
        assert_ne!(of_checkout(root, false).unwrap(), before);

        let app = repo(&[("App/a.swift", "1")]);
        let before = of_checkout(app.path(), true).unwrap();
        for file in ["README.md", "docs/plan.txt", "AppTests/t.swift", ".claude/rules/x.md"] {
            put(app.path(), file, "x");
        }
        assert_eq!(of_checkout(app.path(), true).unwrap(), before);
        put(app.path(), "App/Resources/Prompt.md", "an app can bundle Markdown");
        assert_ne!(of_checkout(app.path(), true).unwrap(), before);
    }

    #[test]
    fn a_repository_whose_package_lies_deeper_counts_all_of_it() {
        let dir = repo(&[("Packages/Kit/Package.swift", "p"), ("Packages/Kit/Sources/k.swift", "k")]);
        let before = of_checkout(dir.path(), false).unwrap();
        put(dir.path(), "Packages/Kit/Sources/k.swift", "k2");
        assert_ne!(of_checkout(dir.path(), false).unwrap(), before);
    }

    #[test]
    fn an_untracked_repository_inside_is_unknown_not_the_same() {
        let dir = repo(&[("App/a.swift", "1")]);
        let inner = dir.path().join("Vendor/lib");
        fs::create_dir_all(&inner).unwrap();
        run(&inner, &["init", "-q", "-b", "main"]);
        put(&inner, "x.c", "x");
        run(&inner, &["add", "-A"]);
        run(&inner, &["commit", "-q", "-m", "inner"]);
        assert_eq!(of_checkout(dir.path(), true), None);
    }

    #[test]
    fn an_identity_needs_every_source_and_ignores_their_order() {
        let (a, b) = ((".".to_string(), Some("1".to_string())), ("Kit".to_string(), Some("2".to_string())));
        let args = vec!["-scheme".to_string(), "App".to_string()];
        let one = identity(&[a.clone(), b.clone()], &args, &json!({ "xcode": "27" })).unwrap();
        assert_eq!(identity(&[b.clone(), a.clone()], &args, &json!({ "xcode": "27" })).unwrap(), one);
        assert_ne!(identity(&[a.clone(), b.clone()], &args, &json!({ "xcode": "28" })).unwrap(), one);
        assert_ne!(identity(&[a.clone(), b], &[], &json!({ "xcode": "27" })).unwrap(), one);
        assert_eq!(identity(&[a, ("Kit".into(), None)], &args, &json!({})), None);
    }
}
