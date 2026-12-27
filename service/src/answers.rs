//! Handing the answer token (`approvals.rs`) from a Store the system started
//! to the desktop app, and to nothing else that asks.
//!
//! The Store listens on `answers.sock` in its folder and looks at who connected before it says
//! anything; the app looks at who listens before it believes the reply. Both ask the system, not
//! the other side:
//!
//! - macOS: the peer's audit token names the process, and its code must meet this program's own
//!   designated requirement: the same team and identifier when signed with a certificate, the
//!   very same build when signed ad hoc.
//! - Linux: the peer runs the same executable file as this program.
//!
//! A Store the app starts itself gets the token down its stdin instead (`supervise.rs`), which
//! is also the way on Windows.
//!
//! What this keeps out is a program that reads the Store's files or calls its API: an agent, a
//! script, the command line. It doesn't keep out one that is out to get in: a program running as
//! the same user can load code into an app without the hardened runtime, or click in its window.

#[cfg(unix)]
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::{Value, json};

use apparition_core::companion_channel::DeveloperRoute;

use crate::approvals::AnswerToken;

fn socket(dir: &Path) -> PathBuf {
    dir.join("answers.sock")
}

/// Notes who this program is, before an update can change the file it was started from.
pub fn prepare() {
    #[cfg(target_os = "macos")]
    identity::own();
}

/// Offers `answer` to the desktop app until the returned value is dropped. Call it holding the
/// folder's lock: it replaces a socket left behind.
#[cfg(unix)]
pub fn offer(dir: &Path, route: &DeveloperRoute, answer: &AnswerToken) -> std::io::Result<Offer> {
    use tokio::io::AsyncWriteExt;
    let path = socket(dir);
    let _ = std::fs::remove_file(&path);
    let listener = tokio::net::UnixListener::bind(&path)?;
    std::fs::set_permissions(&path, std::os::unix::fs::PermissionsExt::from_mode(0o600))?;
    let reply = json!({ "url": format!("http://{}", route.address), "token": route.token, "answer": answer.expose() }).to_string();
    let task = tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                tokio::time::sleep(Duration::from_secs(1)).await;
                continue;
            };
            let reply = reply.clone();
            tokio::spawn(async move {
                let fd = stream.as_raw_fd();
                // Off the async threads: checking a signature reads the app's files.
                if tokio::task::spawn_blocking(move || trusted(fd)).await.unwrap_or(false) {
                    let _ = stream.write_all(reply.as_bytes()).await;
                } else {
                    eprintln!("a program that isn't the Apparition app asked for the answer token; refused");
                }
            });
        }
    });
    Ok(Offer { task, path })
}

#[cfg(unix)]
pub struct Offer {
    task: tokio::task::JoinHandle<()>,
    path: PathBuf,
}

#[cfg(unix)]
impl Drop for Offer {
    fn drop(&mut self) {
        self.task.abort();
        let _ = std::fs::remove_file(&self.path);
    }
}

/// The answer token of the Store running for `dir`, if it is the one at `route` and is this
/// same program.
#[cfg(unix)]
pub async fn ask(dir: &Path, route: &DeveloperRoute) -> Option<AnswerToken> {
    use tokio::io::AsyncReadExt;
    let talk = async {
        let mut stream = tokio::net::UnixStream::connect(socket(dir)).await.ok()?;
        let fd = stream.as_raw_fd();
        if !tokio::task::spawn_blocking(move || trusted(fd)).await.unwrap_or(false) {
            return None;
        }
        let mut text = String::new();
        (&mut stream).take(4096).read_to_string(&mut text).await.ok()?;
        serde_json::from_str::<Value>(&text).ok()
    };
    let reply = tokio::time::timeout(Duration::from_secs(10), talk).await.ok()??;
    let same = reply["token"].as_str() == Some(&route.token) && reply["url"].as_str() == Some(&format!("http://{}", route.address));
    reply["answer"].as_str().filter(|_| same).and_then(|t| AnswerToken::read(t.as_bytes()).ok())
}

#[cfg(not(unix))]
pub async fn ask(_dir: &Path, _route: &DeveloperRoute) -> Option<AnswerToken> {
    let _ = (Duration::ZERO, socket, json!(null), Value::Null);
    None
}

/// Whether the process at the other end of a Unix socket is this same program.
#[cfg(target_os = "macos")]
fn trusted(fd: std::os::fd::RawFd) -> bool {
    identity::peer_is_this_program(fd)
}

#[cfg(target_os = "linux")]
fn trusted(fd: std::os::fd::RawFd) -> bool {
    let mut peer = libc::ucred { pid: 0, uid: 0, gid: 0 };
    let mut size = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    // SAFETY: the buffer and its size match what SO_PEERCRED writes.
    let asked = unsafe { libc::getsockopt(fd, libc::SOL_SOCKET, libc::SO_PEERCRED, (&raw mut peer).cast(), &mut size) };
    // SAFETY: geteuid can't fail.
    if asked != 0 || peer.uid != unsafe { libc::geteuid() } {
        return false;
    }
    let exe = |pid: &str| std::fs::metadata(format!("/proc/{pid}/exe")).ok().map(|m| (std::os::unix::fs::MetadataExt::dev(&m), std::os::unix::fs::MetadataExt::ino(&m)));
    exe("self").is_some_and(|own| exe(&peer.pid.to_string()) == Some(own))
}

#[cfg(all(unix, not(any(target_os = "macos", target_os = "linux"))))]
fn trusted(_fd: std::os::fd::RawFd) -> bool {
    false
}

#[cfg(target_os = "macos")]
mod identity {
    use std::ffi::c_void;
    use std::sync::OnceLock;

    type Ref = *const c_void;

    #[link(name = "Security", kind = "framework")]
    unsafe extern "C" {
        static kSecGuestAttributeAudit: Ref;
        fn SecCodeCopySelf(flags: u32, code: *mut Ref) -> i32;
        fn SecCodeCopyGuestWithAttributes(host: Ref, attributes: Ref, flags: u32, guest: *mut Ref) -> i32;
        fn SecCodeCopyDesignatedRequirement(code: Ref, flags: u32, requirement: *mut Ref) -> i32;
        fn SecCodeCheckValidity(code: Ref, flags: u32, requirement: Ref) -> i32;
    }

    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        static kCFTypeDictionaryKeyCallBacks: c_void;
        static kCFTypeDictionaryValueCallBacks: c_void;
        fn CFDataCreate(allocator: Ref, bytes: *const u8, length: isize) -> Ref;
        fn CFDictionaryCreate(allocator: Ref, keys: *const Ref, values: *const Ref, count: isize, key_callbacks: Ref, value_callbacks: Ref) -> Ref;
        fn CFRelease(value: Ref);
    }

    /// A Core Foundation value this code owns.
    struct Owned(Ref);

    // SAFETY: these are immutable once made, and CF's reference counts are atomic.
    unsafe impl Send for Owned {}
    unsafe impl Sync for Owned {}

    impl Drop for Owned {
        fn drop(&mut self) {
            // SAFETY: made by a Create or Copy call, and released once.
            unsafe { CFRelease(self.0) }
        }
    }

    /// What `make` puts in its out parameter, when it succeeds.
    fn copied(make: impl FnOnce(*mut Ref) -> i32) -> Option<Owned> {
        let mut out: Ref = std::ptr::null();
        (make(&mut out) == 0 && !out.is_null()).then(|| Owned(out))
    }

    /// This program's designated requirement, read once.
    pub fn own() -> Option<Ref> {
        static OWN: OnceLock<Option<Owned>> = OnceLock::new();
        OWN.get_or_init(|| {
            // SAFETY: the out parameters are valid, and the code outlives the call that reads it.
            let code = copied(|out| unsafe { SecCodeCopySelf(0, out) })?;
            copied(|out| unsafe { SecCodeCopyDesignatedRequirement(code.0, 0, out) })
        }).as_ref().map(|r| r.0)
    }

    pub fn peer_is_this_program(fd: std::os::fd::RawFd) -> bool {
        let Some(requirement) = own() else { return false };
        // An audit_token_t. Unlike a process id, it can't come to mean another process.
        let mut token = [0u32; 8];
        let mut size = std::mem::size_of_val(&token) as libc::socklen_t;
        // SAFETY: the buffer and its size match what LOCAL_PEERTOKEN writes.
        let asked = unsafe { libc::getsockopt(fd, libc::SOL_LOCAL, libc::LOCAL_PEERTOKEN, token.as_mut_ptr().cast(), &mut size) };
        if asked != 0 || size as usize != std::mem::size_of_val(&token) {
            return false;
        }
        // SAFETY: each value made here is owned by an `Owned` that outlives its use.
        unsafe {
            let data = CFDataCreate(std::ptr::null(), token.as_ptr().cast(), size as isize);
            if data.is_null() {
                return false;
            }
            let data = Owned(data);
            let attributes = CFDictionaryCreate(std::ptr::null(), &kSecGuestAttributeAudit, &data.0, 1,
                &raw const kCFTypeDictionaryKeyCallBacks, &raw const kCFTypeDictionaryValueCallBacks);
            if attributes.is_null() {
                return false;
            }
            let attributes = Owned(attributes);
            copied(|out| SecCodeCopyGuestWithAttributes(std::ptr::null(), attributes.0, 0, out))
                .is_some_and(|peer| SecCodeCheckValidity(peer.0, 0, requirement) == 0)
        }
    }
}

#[cfg(all(test, any(target_os = "macos", target_os = "linux")))]
mod tests {
    use super::*;

    fn route() -> DeveloperRoute {
        DeveloperRoute { address: ([127, 0, 0, 1], 9).into(), token: "host".into() }
    }

    #[tokio::test]
    async fn the_same_program_gets_the_token_and_only_for_the_store_it_knows() {
        let dir = tempfile::tempdir().unwrap();
        let token = AnswerToken::new();
        let offer = offer(dir.path(), &route(), &token).unwrap();
        assert_eq!(ask(dir.path(), &route()).await.unwrap().expose(), token.expose());
        assert!(ask(dir.path(), &DeveloperRoute { token: "another".into(), ..route() }).await.is_none());
        drop(offer);
        assert!(!socket(dir.path()).exists());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn another_program_gets_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let _offer = offer(dir.path(), &route(), &AnswerToken::new()).unwrap();
        let path = socket(dir.path());
        let output = tokio::process::Command::new("nc").arg("-U").arg(&path).stdin(std::process::Stdio::null()).output().await;
        let Ok(output) = output else { return }; // no nc here
        assert!(output.stdout.is_empty(), "nc was told {}", String::from_utf8_lossy(&output.stdout));
    }
}
