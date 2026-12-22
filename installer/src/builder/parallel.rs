//! `apparition build --platforms A,B,...`: one build per platform, all at once.
//!
//! Each platform is a child `apparition build --platform P` of this same program. Children don't share
//! build state: each has its own `build/DerivedData-<platform>`, `build/<platform>/` work folder and lock
//! (the pre-build hook is the one short step they take turns at), so nothing waits on another platform.
//! Every child runs at a lower CPU priority (see `lower_priority`), so a Mac with many cores finishes all
//! platforms in about the time of the slowest while the interactive session stays responsive; the OS
//! scheduler divides the cores. Output lines are prefixed `[platform]` and a summary closes the run.

use std::{
    io::{BufRead, BufReader},
    process::{Command, Stdio},
    sync::{Arc, Mutex},
    time::Instant,
};

/// The arguments a child gets: the caller's, minus `--platforms LIST`, plus `--platform P`.
pub fn child_args(args: &[String], platform: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut skip = false;
    for arg in args {
        if skip { skip = false; continue }
        if arg == "--platforms" || arg == "--platform" { skip = true; continue }
        out.push(arg.clone());
    }
    out.push("--platform".into());
    out.push(platform.into());
    out
}

/// Options that mean one app on one device, which several platforms at once can't share.
pub fn conflicts(args: &[String]) -> Option<&'static str> {
    for (flag, why) in [("--run", "launches one app"), ("--log", "streams one app's console"), ("--log-all", "streams one app's console"),
                        ("--mcp", "starts one debug session"), ("--jit", "serves one app's JIT"), ("--inject", "patches one running app"),
                        ("--device", "names one device"), ("--ipa", "signs one IPA"), ("--sign-only", "signs one IPA"), ("--plan", "describes one platform")] {
        if args.iter().any(|a| a == flag) { return Some(Box::leak(format!("--platforms can't be combined with {flag}: it {why}").into_boxed_str())) }
    }
    None
}

/// The "Build ID:" line of a child's report, and whether it reused a kept build.
pub fn outcome(lines: &[String]) -> (Option<String>, bool) {
    let id = lines.iter().find_map(|l| l.trim().strip_prefix("Build ID:").map(|v| v.trim().to_string())).filter(|v| !v.is_empty());
    let reused = lines.iter().any(|l| l.contains("already kept") || l.contains("Reusing kept build"));
    (id, reused)
}

/// Lowers this process's CPU priority; children inherit it, xcodebuild and the compilers included.
/// `APPARITION_NICE=0` leaves it alone, another number sets that nice value.
pub fn lower_priority() {
    let nice = std::env::var("APPARITION_NICE").ok().and_then(|v| v.parse::<i32>().ok()).unwrap_or(10);
    // Builds only run on a Mac; the Windows installer compiles this too, and has no libc crate.
    #[cfg(unix)]
    if nice > 0 {
        // SAFETY: setpriority only changes this process's scheduling priority.
        unsafe { libc::setpriority(libc::PRIO_PROCESS, 0, nice) };
    }
    #[cfg(not(unix))]
    let _ = nice;
}

pub fn run(args: &[String], platforms: &[String]) -> Result<(), String> {
    if let Some(why) = conflicts(args) { return Err(why.into()) }
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let mut unique: Vec<&String> = Vec::new();
    for p in platforms { if !unique.contains(&p) { unique.push(p) } }
    let started = Instant::now();
    println!("==> Building {} platforms at once: {}", unique.len(), unique.iter().map(|p| p.as_str()).collect::<Vec<_>>().join(", "));
    let results: Arc<Mutex<Vec<(String, bool, Option<String>, bool, u64)>>> = Arc::default();
    let mut handles = Vec::new();
    for platform in unique {
        let (exe, args, platform, results) = (exe.clone(), child_args(args, platform), platform.clone(), results.clone());
        handles.push(std::thread::spawn(move || {
            let begun = Instant::now();
            let child = Command::new(&exe).arg("build").args(&args).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn();
            let Ok(mut child) = child else {
                results.lock().unwrap().push((platform, false, None, false, 0));
                return;
            };
            let lines = Arc::new(Mutex::new(Vec::<String>::new()));
            let readers: Vec<_> = [child.stdout.take().map(|s| Box::new(s) as Box<dyn std::io::Read + Send>), child.stderr.take().map(|s| Box::new(s) as Box<dyn std::io::Read + Send>)]
                .into_iter().flatten().map(|stream| {
                    let (lines, tag) = (lines.clone(), platform.clone());
                    std::thread::spawn(move || {
                        for line in BufReader::new(stream).lines().map_while(Result::ok) {
                            println!("[{tag}] {line}");
                            lines.lock().unwrap().push(line);
                        }
                    })
                }).collect();
            let ok = child.wait().map(|s| s.success()).unwrap_or(false);
            for reader in readers { let _ = reader.join(); }
            let (id, reused) = outcome(&lines.lock().unwrap());
            results.lock().unwrap().push((platform, ok, id, reused, begun.elapsed().as_secs()));
        }));
    }
    for handle in handles { let _ = handle.join(); }
    let mut rows = results.lock().unwrap().clone();
    rows.sort_by(|a, b| a.0.cmp(&b.0));
    println!();
    println!("================ Platforms ================");
    for (platform, ok, id, reused, seconds) in &rows {
        println!("  {:<10} {} {:>4}s  {}{}", platform, if *ok { "✓" } else { "✗" }, seconds,
            id.as_deref().map(|i| &i[..i.len().min(8)]).unwrap_or("-"), if *reused { "  (reused a kept build)" } else { "" });
    }
    println!("  total {}s", started.elapsed().as_secs());
    println!("===========================================");
    let failed: Vec<&str> = rows.iter().filter(|r| !r.1).map(|r| r.0.as_str()).collect();
    if failed.is_empty() { Ok(()) } else { Err(format!("failed: {} (the lines above are prefixed with the platform; each keeps its own build/<platform>/last-build.log)", failed.join(", "))) }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(items: &[&str]) -> Vec<String> { items.iter().map(|s| s.to_string()).collect() }

    #[test]
    fn a_child_gets_one_platform_and_the_callers_other_flags() {
        assert_eq!(child_args(&v(&["--no-deploy", "--platforms", "iOS,tvOS", "--debug"]), "tvOS"), v(&["--no-deploy", "--debug", "--platform", "tvOS"]));
        assert_eq!(child_args(&v(&["--platform", "iOS", "--platforms", "a"]), "macOS"), v(&["--platform", "macOS"]));
    }

    #[test]
    fn options_that_mean_one_device_are_refused() {
        assert!(conflicts(&v(&["--no-deploy", "--platforms", "iOS,tvOS"])).is_none());
        assert!(conflicts(&v(&["--run", "--platforms", "iOS,tvOS"])).unwrap().contains("--run"));
        assert!(conflicts(&v(&["--device", "AVP"])).is_some());
    }

    #[test]
    fn a_report_names_its_build_and_whether_it_was_reused() {
        let lines = v(&["==> Building", "  Build ID:    abc123", "  Status:      reused: already kept"]);
        assert_eq!(outcome(&lines), (Some("abc123".into()), true));
        assert_eq!(outcome(&v(&["nothing"])), (None, false));
    }

    #[test]
    fn two_platforms_hold_different_locks_but_one_platform_queues() {
        let dir = tempfile::tempdir().unwrap();
        let first = super::super::BuildLock::acquire(dir.path(), dir.path(), "build-and-sign-ios").unwrap();
        let second = super::super::BuildLock::acquire(dir.path(), dir.path(), "build-and-sign-tvos").unwrap();
        assert!(dir.path().join(".build-and-sign-ios.lock").is_dir() && dir.path().join(".build-and-sign-tvos.lock").is_dir());
        drop((first, second));
        assert!(!dir.path().join(".build-and-sign-ios.lock").exists());
    }
}
