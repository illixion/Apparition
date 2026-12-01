//! Trace upload and storage (`store/server.js`: `verifyTrace`, `receiveTrace`, `listTraces`).
//!
//! Apps upload a DebugTrace archive with no session, so the signature check is the whole gate and
//! this port is as strict as the Node one: a non-zip64 archive, no encryption, stored or deflate
//! entries only, every path relative and plain, every file listed in the signed manifest with its
//! size and SHA-256, and nothing in the zip the manifest does not list. The signing key must be
//! one `build-and-sign` recorded in the key ledger, for this bundle id and build.
//!
//! One other way in: an encrypted problem report (`receive_report`, `reports.rs`), which a person
//! at this Mac adds and which is taken unsigned, marked as a report.

use flate2::read::DeflateDecoder;
use ring::{digest, signature};
use serde_json::{Map, Value, json};
use std::{
    collections::{HashMap, HashSet},
    fs,
    io::Read,
    path::{Path, PathBuf},
};

pub const MAX_UPLOAD: usize = 64 * 1024 * 1024;
pub const MAX_INCOMING_BODY: usize = 16 * 1024;
pub const INCOMING_UPLOADING_TTL_MS: u64 = 5 * 60 * 1000;
pub const INCOMING_FAILED_TTL_MS: u64 = 15 * 60 * 1000;
const INCOMING_FILE: &str = ".incoming.json";
const MAX_INCOMING_ENTRIES: usize = 50;
static INCOMING_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
const MAX_FILES: usize = 512;
/// The most a trace's files may inflate to, together: each is capped at its listed size, and
/// this caps the sum, so a small zip can't fill memory.
pub const MAX_INFLATED: usize = 256 * 1024 * 1024;
const KEEP: usize = 300;

#[derive(Debug, PartialEq)]
pub struct TraceError(pub u16, pub String);

impl TraceError {
    fn new(status: u16, message: impl Into<String>) -> Self {
        TraceError(status, message.into())
    }
}

fn bad(message: impl std::fmt::Display) -> TraceError {
    TraceError::new(400, format!("not a readable trace zip: {message}"))
}

/// Where `build-and-sign` records each build's signing key: `DEBUGTRACE_KEY_DIR`, else
/// `$XDG_STATE_HOME/debugtrace/keys`, else `~/.local/state/debugtrace/keys`.
pub fn default_key_dir() -> PathBuf {
    if let Some(dir) = std::env::var_os("DEBUGTRACE_KEY_DIR") {
        return dir.into();
    }
    let state = std::env::var_os("XDG_STATE_HOME").map(PathBuf::from)
        .unwrap_or_else(|| crate::home().join(".local/state"));
    state.join("debugtrace/keys")
}

fn u16_at(b: &[u8], at: usize) -> Option<usize> {
    Some(u16::from_le_bytes(b.get(at..at + 2)?.try_into().ok()?) as usize)
}

fn u32_at(b: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes(b.get(at..at + 4)?.try_into().ok()?))
}

#[derive(Debug)]
struct Entry {
    name: String,
    method: usize,
    csize: usize,
    usize: usize,
    offset: usize,
}

/// The central directory of a non-zip64 archive.
fn zip_entries(buf: &[u8]) -> Result<Vec<Entry>, TraceError> {
    let mut found = None;
    if buf.len() >= 22 {
        let lowest = (buf.len() - 22).saturating_sub(0xffff);
        let mut i = buf.len() - 22;
        loop {
            if u32_at(buf, i) == Some(0x0605_4b50) {
                found = Some(i);
                break;
            }
            if i == lowest {
                break;
            }
            i -= 1;
        }
    }
    let eocd = found.ok_or_else(|| bad("no end-of-central-directory record"))?;
    let count = u16_at(buf, eocd + 10).ok_or_else(|| bad("corrupt central directory"))?;
    let cd_size = u32_at(buf, eocd + 12).ok_or_else(|| bad("corrupt central directory"))? as usize;
    let mut p = u32_at(buf, eocd + 16).ok_or_else(|| bad("corrupt central directory"))? as usize;
    if count > MAX_FILES {
        return Err(bad(format!("{count} entries")));
    }
    if p + cd_size > eocd {
        return Err(bad("central directory out of bounds"));
    }
    let mut entries = Vec::with_capacity(count);
    for _ in 0..count {
        if p + 46 > eocd || u32_at(buf, p) != Some(0x0201_4b50) {
            return Err(bad("corrupt central directory"));
        }
        let flags = u16_at(buf, p + 8).unwrap();
        let method = u16_at(buf, p + 10).unwrap();
        let csize = u32_at(buf, p + 20).unwrap();
        let usize_ = u32_at(buf, p + 24).unwrap();
        let (nlen, xlen, clen) = (u16_at(buf, p + 28).unwrap(), u16_at(buf, p + 30).unwrap(), u16_at(buf, p + 32).unwrap());
        let offset = u32_at(buf, p + 42).unwrap();
        let name_bytes = buf.get(p + 46..p + 46 + nlen).ok_or_else(|| bad("corrupt central directory"))?;
        let name = String::from_utf8_lossy(name_bytes).into_owned();
        if flags & 1 != 0 {
            return Err(bad(format!("{name} is encrypted")));
        }
        if method != 0 && method != 8 {
            return Err(bad(format!("{name} uses compression method {method}")));
        }
        if csize == u32::MAX || usize_ == u32::MAX || offset == u32::MAX {
            return Err(bad("zip64 is not supported"));
        }
        entries.push(Entry { name, method, csize: csize as usize, usize: usize_ as usize, offset: offset as usize });
        p += 46 + nlen + xlen + clen;
    }
    Ok(entries)
}

/// One entry's bytes, which must be exactly `expected` long. `expected` is the manifest's own
/// claim as JSON (None when absent), compared and reported the way the Node store does.
fn zip_read(buf: &[u8], entry: &Entry, expected: Option<u64>) -> Result<Vec<u8>, TraceError> {
    let corrupt = || TraceError::new(400, format!("corrupt entry {}", entry.name));
    let p = entry.offset;
    if p + 30 > buf.len() || u32_at(buf, p) != Some(0x0403_4b50) {
        return Err(corrupt());
    }
    let start = p + 30 + u16_at(buf, p + 26).ok_or_else(corrupt)? + u16_at(buf, p + 28).ok_or_else(corrupt)?;
    if start + entry.csize > buf.len() {
        return Err(TraceError::new(400, format!("entry {} runs past the end of the zip", entry.name)));
    }
    let raw = &buf[start..start + entry.csize];
    if expected != Some(entry.usize as u64) {
        let said = expected.map_or("undefined".to_string(), |e| e.to_string());
        return Err(TraceError::new(400, format!("{} is {} bytes, the manifest says {said}", entry.name, entry.usize)));
    }
    if entry.method == 0 {
        return Ok(raw.to_vec());
    }
    let limit = entry.usize.max(1) as u64;
    let mut out = Vec::new();
    // one byte past the limit tells "inflates to more than listed" from "exactly listed"
    DeflateDecoder::new(raw).take(limit + 1).read_to_end(&mut out)
        .map_err(|e| TraceError::new(400, format!("{} does not inflate to its listed size: {e}", entry.name)))?;
    if out.len() as u64 > limit {
        return Err(TraceError::new(400, format!("{} does not inflate to its listed size: ERR_BUFFER_TOO_LARGE", entry.name)));
    }
    Ok(out)
}

/// Archive paths as the manifest lists them: relative, no `.`/`..` segments, nothing a
/// filesystem would read differently.
pub fn safe_trace_path(name: &str) -> bool {
    !name.is_empty() && name.len() <= 255 && !name.starts_with('/') && !name.contains(['\\', '\0'])
        && name.split('/').all(|seg| !seg.is_empty() && seg != "." && seg != ".." && crate::plain_segment(seg))
}

fn js(value: Option<&Value>) -> String {
    value.map_or("undefined".to_string(), Value::to_string)
}

fn string_at<'a>(value: &'a Value, path: &[&str]) -> Option<&'a str> {
    path.iter().try_fold(value, |v, k| v.get(k))?.as_str()
}

fn trace_key(key_dir: &Path, key_id: &str) -> Option<Value> {
    let valid = !key_id.is_empty() && key_id.len() <= 64 && key_id.bytes().all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b));
    if !valid {
        return None;
    }
    serde_json::from_str(&fs::read_to_string(key_dir.join(format!("{key_id}.json"))).ok()?).ok()
}

pub struct Verified {
    pub manifest: Value,
    /// The ledger record of the key that signed it. None only for a report, which is taken
    /// unsigned (`verify_report`).
    pub key: Option<Value>,
    pub files: Vec<(String, Vec<u8>)>,
}

/// A trace an app uploads, or a zip dropped on the page: signed by a key in the ledger.
pub fn verify(buf: &[u8], key_dir: &Path) -> Result<Verified, TraceError> {
    check(buf, key_dir, false)
}

/// The zip inside an encrypted report (`reports::open`). A public copy has no build key, so its
/// trace is unsigned, and that is accepted here and nowhere else: `key` is then None. Every
/// other rule stands. A signature that names a key in this Mac's ledger must still verify, so a
/// report from one of this Mac's own builds is held to its build; one that names a key this
/// Mac has never seen (another Mac's build) can't be checked and counts as unsigned.
pub fn verify_report(buf: &[u8], key_dir: &Path) -> Result<Verified, TraceError> {
    check(buf, key_dir, true)
}

fn check(buf: &[u8], key_dir: &Path, report: bool) -> Result<Verified, TraceError> {
    use base64::{Engine, engine::general_purpose::STANDARD};
    let entries = zip_entries(buf)?;
    let mut by_name: HashMap<&str, &Entry> = HashMap::new();
    for e in &entries {
        if !safe_trace_path(&e.name) {
            return Err(TraceError::new(400, format!("unsafe path in zip: {}", Value::String(e.name.clone()))));
        }
        if by_name.insert(&e.name, e).is_some() {
            return Err(TraceError::new(400, format!("duplicate entry {}", e.name)));
        }
    }
    let manifest_entry = by_name.get("manifest.json").ok_or_else(|| TraceError::new(400, "no manifest.json — not a DebugTrace archive"))?;
    if manifest_entry.usize > 4 * 1024 * 1024 {
        return Err(TraceError::new(400, "manifest.json is implausibly large"));
    }
    let manifest_bytes = zip_read(buf, manifest_entry, Some(manifest_entry.usize as u64))?;
    let manifest: Value = serde_json::from_str(&String::from_utf8_lossy(&manifest_bytes)).map_err(|_| TraceError::new(400, "manifest.json is not JSON"))?;
    if manifest.get("format").and_then(Value::as_str) != Some("debugtrace/1") {
        return Err(TraceError::new(400, format!("unknown trace format {}", js(manifest.get("format")))));
    }
    let trace_id = manifest.get("traceId").and_then(Value::as_str).unwrap_or("");
    if trace_id.len() != 36 || !trace_id.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b) || b == b'-') {
        return Err(TraceError::new(400, "manifest has no valid traceId"));
    }
    let signature_info = manifest.get("signature").filter(|s| !s.is_null() && s.as_bool() != Some(false));
    let signed = match (signature_info, by_name.get("manifest.sig")) {
        (Some(info), Some(entry)) => Some((info, entry)),
        _ if report => None,
        _ => return Err(TraceError::new(403, "unsigned trace: only apps built by apparition build carry a key; share this one as a file instead")),
    };
    let key = match signed {
        None => None,
        Some((info, sig_entry)) => {
            let key_id = info.get("keyId").and_then(Value::as_str).unwrap_or("");
            let ed25519 = info.get("algorithm").and_then(Value::as_str) == Some("ed25519");
            match trace_key(key_dir, key_id).filter(|_| ed25519 || !report) {
                // Nothing on this Mac can check it: an unsigned report.
                None if report => None,
                _ if !ed25519 => return Err(TraceError::new(400, format!("unsupported signature {}", js(info.get("algorithm")).trim_matches('"')))),
                None => return Err(TraceError::new(403, format!(
                    "signing key {} is not in this store's ledger (built on another Mac, or the ledger was cleared)", js(info.get("keyId")).trim_matches('"')))),
                Some(key) => {
                    let public = STANDARD.decode(key.get("publicKey").and_then(Value::as_str).unwrap_or("")).unwrap_or_default();
                    let sig = zip_read(buf, sig_entry, Some(64))?;
                    if signature::UnparsedPublicKey::new(&signature::ED25519, &public).verify(&manifest_bytes, &sig).is_err() {
                        return Err(TraceError::new(403, "manifest.sig does not verify"));
                    }
                    let claimed_bundle = string_at(&manifest, &["app", "bundleId"]);
                    if claimed_bundle != string_at(&key, &["bundleId"]) {
                        return Err(TraceError::new(403, format!("trace claims {}, but key {} belongs to {}",
                            claimed_bundle.unwrap_or("undefined"), key_id, string_at(&key, &["bundleId"]).unwrap_or("undefined"))));
                    }
                    if let Some(build) = key.get("build").filter(|b| !b.is_null() && b.as_str() != Some("")) {
                        if manifest.get("app").and_then(|a| a.get("build")) != Some(build) {
                            return Err(TraceError::new(403, format!("trace claims build {}, but key {} belongs to build {}",
                                js(manifest.get("app").and_then(|a| a.get("build"))).trim_matches('"'), key_id, build.as_str().map_or(build.to_string(), String::from))));
                        }
                    }
                    Some(key)
                }
            }
        }
    };
    let listed = manifest.get("files").and_then(Value::as_array).cloned().unwrap_or_default();
    let mut expected: HashSet<String> = ["manifest.json".to_string(), "manifest.sig".to_string()].into();
    let mut files = Vec::new();
    let mut inflated = 0usize;
    for f in &listed {
        let path = f.get("path").and_then(Value::as_str).unwrap_or("");
        if !safe_trace_path(path) || expected.contains(path) {
            return Err(TraceError::new(400, format!("bad manifest entry {}", js(f.get("path")))));
        }
        expected.insert(path.to_string());
        let entry = by_name.get(path).ok_or_else(|| TraceError::new(400, format!("manifest lists {path}, the zip lacks it")))?;
        inflated = inflated.saturating_add(entry.usize);
        if inflated > MAX_INFLATED {
            return Err(TraceError::new(413, format!("the trace's files come to more than {} MB", MAX_INFLATED >> 20)));
        }
        let bytes = f.get("bytes").and_then(Value::as_u64);
        let data = zip_read(buf, entry, bytes)?;
        let sha: String = digest::digest(&digest::SHA256, &data).as_ref().iter().map(|b| format!("{b:02x}")).collect();
        if Some(data.len() as u64) != bytes || f.get("sha256").and_then(Value::as_str) != Some(&sha) {
            return Err(TraceError::new(403, format!("{path} does not match its manifest hash")));
        }
        files.push((path.to_string(), data));
    }
    // In archive order, as `Map` keys iterate in Node.
    for e in &entries {
        if !expected.contains(&e.name) {
            return Err(TraceError::new(400, format!("{} is in the zip but not in the manifest", e.name)));
        }
    }
    Ok(Verified { manifest, key, files })
}

fn read_meta(dir: &Path, id: &str) -> Option<Value> {
    serde_json::from_str(&fs::read_to_string(dir.join(id).join("meta.json")).ok()?).ok()
}

fn is_uuid_id(id: &str) -> bool {
    id.len() == 36 && id.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b) || b == b'-')
}

/// Every stored trace's meta, newest first. Partial or foreign directories are skipped.
pub fn list(dir: &Path) -> Vec<Value> {
    let mut out: Vec<Value> = fs::read_dir(dir).into_iter().flatten().flatten()
        .filter(|e| !e.file_name().to_string_lossy().starts_with('.'))
        .filter_map(|e| read_meta(dir, e.file_name().to_str()?)).collect();
    out.sort_by(|a, b| b["receivedAt"].as_f64().partial_cmp(&a["receivedAt"].as_f64()).unwrap_or(std::cmp::Ordering::Equal));
    out
}

fn prune(dir: &Path) {
    for t in list(dir).iter().skip(KEEP) {
        if let Some(id) = t["id"].as_str().filter(|id| safe_trace_path(id) && !id.contains('/')) {
            let _ = fs::remove_dir_all(dir.join(id));
        }
    }
}

/// What the upload route needs from the request and the config.
pub struct Upload<'a> {
    pub dir: &'a Path,
    pub key_dir: &'a Path,
    pub now_ms: u64,
    pub via_web: bool,
    pub uploader: Option<&'a str>,
    /// Store repo name for a bundle id, when config.json knows it.
    pub repo_for_bundle: &'a dyn Fn(&str) -> Option<String>,
}

pub fn receive(buf: &[u8], up: &Upload) -> Result<(u16, Value), TraceError> {
    store(buf, verify(buf, up.key_dir)?, up, None)
}

/// A problem report: an encrypted `.trace`, opened with the report key it names
/// (`reports::open`), then checked and stored as any trace is, so `crash-reports` and
/// symbolication read it the same way.
///
/// **Who may add one, and what it proves.** The report key's public half ships in a public
/// app, so anyone can seal a file to it: decrypting proves only that the file was meant for this
/// Mac. That is why this is not what `POST /api/traces` does, which takes anything from anyone
/// because a ledger signature is its whole gate. A report is added by a person at this Mac's
/// Store (its page behind a session, or `apparition crash-reports add`), who chose the file.
/// The trace inside is accepted unsigned, and the record says so: `via` is `report` and `report`
/// holds the report key's id and whether a ledger key verified it. The app, build and device
/// in an unsigned report are what the sender's copy said, not something a key vouches for.
pub fn receive_report(sealed: &[u8], up: &Upload, report_keys: &Path) -> Result<(u16, Value), TraceError> {
    let (zip, report_key) = crate::reports::open(sealed, report_keys)?;
    if zip.len() > MAX_UPLOAD {
        return Err(TraceError::new(413, format!("the trace inside is larger than {} MB", MAX_UPLOAD >> 20)));
    }
    let verified = verify_report(&zip, up.key_dir)?;
    store(&zip, verified, up, Some(&report_key))
}

fn build_metadata(key: Option<&Value>, repo_for_bundle: &dyn Fn(&str) -> Option<String>) -> Value {
    let mut build = Map::new();
    match key {
        Some(key) => {
            let bundle = key["bundleId"].as_str().unwrap_or("");
            let key_id = key["keyId"].clone();
            build.insert("keyId".into(), key_id.clone());
            build.insert("buildId".into(), key.get("buildId").filter(|v| !v.is_null()).cloned().unwrap_or(key_id));
            build.insert("repo".into(), repo_for_bundle(bundle).map_or(Value::Null, Value::String));
            for (name, from) in [("branch", "branch"), ("platform", "platform"), ("configuration", "configuration"), ("installedTo", "device"), ("builtAt", "createdAt")] {
                build.insert(name.into(), key.get(from).filter(|v| !v.is_null()).cloned().unwrap_or(Value::Null));
            }
        }
        // No ledger record: nothing here is known about the build, and nothing is claimed.
        None => {
            for name in ["keyId", "buildId", "repo", "branch", "platform", "configuration", "installedTo", "builtAt"] {
                build.insert(name.into(), Value::Null);
            }
        }
    }
    Value::Object(build)
}

/// Unpacks a checked trace into `<dir>/<trace id>/`. `report_key` is the id of the report key
/// it was encrypted to, for one that came as a report.
fn store(buf: &[u8], verified: Verified, up: &Upload, report_key: Option<&str>) -> Result<(u16, Value), TraceError> {
    let Verified { manifest, key, files } = verified;
    let id = manifest["traceId"].as_str().unwrap().to_string();
    if let Some(mut meta) = read_meta(up.dir, &id) {
        clear_incoming_for_trace(up.dir, &meta);
        meta["duplicate"] = Value::Bool(true);
        return Ok((200, meta));
    }
    let io = |e: std::io::Error| TraceError::new(500, format!("could not store the trace: {e}"));
    fs::create_dir_all(up.dir).map_err(io)?;
    // Written under a temporary name and renamed, so a half-written trace never lists.
    let tmp = up.dir.join(format!(".incoming-{id}"));
    let _ = fs::remove_dir_all(&tmp);
    fs::create_dir_all(tmp.join("files")).map_err(io)?;
    fs::write(tmp.join("trace.zip"), buf).map_err(io)?;
    for (path, data) in &files {
        let dest = tmp.join("files").join(path);
        fs::create_dir_all(dest.parent().unwrap()).map_err(io)?;
        fs::write(dest, data).map_err(io)?;
    }
    let build = build_metadata(key.as_ref(), up.repo_for_bundle);
    let mut meta = json!({
        "id": id, "receivedAt": up.now_ms, "bytes": buf.len(),
        "via": if report_key.is_some() { "report" } else if up.via_web { "web" } else { "app" },
        "uploader": up.uploader,
        "createdAt": manifest.get("createdAt"), "session": manifest.get("session"),
        "note": manifest.get("note").filter(|n| !n.is_null() && n.as_str() != Some("")).cloned().unwrap_or(Value::Null),
        "app": manifest.get("app"), "device": manifest.get("device"),
        "build": build,
        "files": files.iter().map(|(p, d)| json!({ "path": p, "bytes": d.len() })).collect::<Vec<_>>(),
    });
    if let Some(report_key) = report_key {
        meta["report"] = json!({ "keyId": report_key, "signed": key.is_some() });
    }
    fs::write(tmp.join("meta.json"), serde_json::to_string_pretty(&meta).unwrap()).map_err(io)?;
    fs::rename(&tmp, up.dir.join(&id)).map_err(io)?;
    clear_incoming_for_trace(up.dir, &meta);
    prune(up.dir);
    Ok((201, meta))
}

// ---- incoming upload announcements ----

/// Verifies a signed `debugtrace-incoming/1` announcement before it is recorded.
pub fn verify_incoming(raw: &[u8], key_id_header: &str, sig_header: &str, key_dir: &Path) -> Result<(Value, Value), TraceError> {
    use base64::{Engine, engine::general_purpose::STANDARD};
    if raw.len() > MAX_INCOMING_BODY {
        return Err(TraceError::new(413, "incoming announcement is too large"));
    }
    let body: Value = serde_json::from_slice(raw).map_err(|_| TraceError::new(400, "incoming body is not JSON"))?;
    if body.get("format").and_then(Value::as_str) != Some("debugtrace-incoming/1") {
        return Err(TraceError::new(400, format!("unknown incoming format {}", js(body.get("format")))));
    }
    let ann_id = body.get("announcementId").and_then(Value::as_str).unwrap_or("");
    if !is_uuid_id(ann_id) {
        return Err(TraceError::new(400, "incoming announcement has no valid announcementId"));
    }
    let state = body.get("state").and_then(Value::as_str).unwrap_or("");
    if !matches!(state, "uploading" | "failed") {
        return Err(TraceError::new(400, "incoming state must be 'uploading' or 'failed'"));
    }
    let key_id = body.get("keyId").and_then(Value::as_str).unwrap_or("");
    if key_id.is_empty() || (!key_id_header.is_empty() && key_id_header != key_id) {
        return Err(TraceError::new(403, "incoming keyId does not match header"));
    }
    let sig = STANDARD.decode(sig_header.trim()).map_err(|_| TraceError::new(403, "missing or invalid incoming signature"))?;
    if sig.len() != 64 {
        return Err(TraceError::new(403, "missing or invalid incoming signature"));
    }
    let key = trace_key(key_dir, key_id).ok_or_else(|| TraceError::new(
        403, format!("signing key {} is not in this store's ledger (built on another Mac, or the ledger was cleared)", key_id)))?;
    let public = STANDARD.decode(key.get("publicKey").and_then(Value::as_str).unwrap_or("")).unwrap_or_default();
    if signature::UnparsedPublicKey::new(&signature::ED25519, &public).verify(raw, &sig).is_err() {
        return Err(TraceError::new(403, "incoming signature does not verify"));
    }
    let claimed_bundle = string_at(&body, &["app", "bundleId"]);
    if claimed_bundle != string_at(&key, &["bundleId"]) {
        return Err(TraceError::new(403, format!("announcement claims {}, but key {} belongs to {}",
            claimed_bundle.unwrap_or("undefined"), key_id, string_at(&key, &["bundleId"]).unwrap_or("undefined"))));
    }
    if let Some(build) = key.get("build").filter(|b| !b.is_null() && b.as_str() != Some("")) {
        if body.get("app").and_then(|a| a.get("build")) != Some(build) {
            return Err(TraceError::new(403, format!("announcement claims build {}, but key {} belongs to build {}",
                js(body.get("app").and_then(|a| a.get("build"))).trim_matches('"'), key_id,
                build.as_str().map_or(build.to_string(), String::from))));
        }
    }
    Ok((body, key))
}

fn incoming_ttl_ms(state: &str) -> u64 {
    if state == "failed" { INCOMING_FAILED_TTL_MS } else { INCOMING_UPLOADING_TTL_MS }
}

fn read_incoming_locked(dir: &Path) -> Vec<Value> {
    fs::read_to_string(dir.join(INCOMING_FILE))
        .ok()
        .and_then(|text| serde_json::from_str::<Vec<Value>>(&text).ok())
        .unwrap_or_default()
}

fn write_incoming_locked(dir: &Path, entries: &[Value]) -> std::io::Result<()> {
    fs::create_dir_all(dir)?;
    let tmp = dir.join(format!(".incoming.json.tmp-{}", std::process::id()));
    fs::write(&tmp, serde_json::to_string_pretty(entries).unwrap_or_else(|_| "[]".into()))?;
    fs::rename(tmp, dir.join(INCOMING_FILE))
}

fn prune_incoming(entries: Vec<Value>, now_ms: u64) -> Vec<Value> {
    let mut kept: Vec<Value> = entries.into_iter().filter(|e| {
        let updated = e["updatedAt"].as_u64().unwrap_or(0);
        let ttl = incoming_ttl_ms(e["state"].as_str().unwrap_or("uploading"));
        updated.saturating_add(ttl) > now_ms
    }).collect();
    kept.sort_by(|a, b| b["updatedAt"].as_u64().cmp(&a["updatedAt"].as_u64()));
    kept.truncate(MAX_INCOMING_ENTRIES);
    kept
}

fn diag_set(value: &Value) -> HashSet<String> {
    value["diagnosticIds"].as_array().into_iter().flatten()
        .filter_map(|v| v.as_str().map(String::from))
        .collect()
}

pub fn record_incoming(dir: &Path, body: Value, key: Value, now_ms: u64, repo_for_bundle: &dyn Fn(&str) -> Option<String>) -> Result<Value, TraceError> {
    let io = |e: std::io::Error| TraceError::new(500, format!("could not store incoming status: {e}"));
    let announcement_id = body["announcementId"].as_str().unwrap_or("").to_string();
    let key_id = key["keyId"].as_str().unwrap_or("").to_string();
    let new_diags = diag_set(&body);
    let build = build_metadata(Some(&key), repo_for_bundle);
    let entry = json!({
        "announcementId": announcement_id,
        "createdAt": body.get("createdAt").cloned().unwrap_or(Value::Null),
        "updatedAt": now_ms,
        "state": body["state"],
        "attempt": body.get("attempt").cloned().unwrap_or(json!(1)),
        "traceId": body.get("traceId").cloned().unwrap_or(Value::Null),
        "error": body.get("error").cloned().unwrap_or(Value::Null),
        "diagnosticIds": body.get("diagnosticIds").cloned().unwrap_or_else(|| json!([])),
        "kinds": body.get("kinds").cloned().unwrap_or_else(|| json!([])),
        "app": body.get("app").cloned().unwrap_or(Value::Null),
        "device": body.get("device").cloned().unwrap_or(Value::Null),
        "build": build,
    });
    let _held = INCOMING_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mut entries = prune_incoming(read_incoming_locked(dir), now_ms);
    entries.retain(|e| {
        if e["announcementId"].as_str() == Some(&announcement_id) {
            return false;
        }
        let same_key = !key_id.is_empty() && e.pointer("/build/keyId").and_then(Value::as_str) == Some(&key_id);
        if same_key && !new_diags.is_empty() && diag_set(e).intersection(&new_diags).next().is_some() {
            return false;
        }
        true
    });
    entries.push(entry.clone());
    entries = prune_incoming(entries, now_ms);
    write_incoming_locked(dir, &entries).map_err(io)?;
    Ok(entry)
}

pub fn list_incoming(dir: &Path, now_ms: u64) -> Vec<Value> {
    let _held = INCOMING_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let raw = read_incoming_locked(dir);
    if raw.is_empty() { return raw; }
    let orig_len = raw.len();
    let kept = prune_incoming(raw, now_ms);
    if kept.len() != orig_len {
        let _ = write_incoming_locked(dir, &kept);
    }
    kept
}

pub fn clear_incoming_for_trace(dir: &Path, meta: &Value) {
    let trace_id = meta["id"].as_str().unwrap_or("");
    let key_id = meta.pointer("/build/keyId").and_then(Value::as_str).unwrap_or("");
    let crash_ids: HashSet<String> = meta["files"].as_array().into_iter().flatten()
        .filter_map(|f| f["path"].as_str())
        .filter_map(|p| p.strip_prefix("crashes/")?.strip_suffix(".json"))
        .map(String::from)
        .collect();
    let _held = INCOMING_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mut entries = read_incoming_locked(dir);
    if entries.is_empty() { return; }
    let before = entries.len();
    entries.retain(|e| {
        if !trace_id.is_empty() && e["traceId"].as_str() == Some(trace_id) {
            return false;
        }
        let same_key = !key_id.is_empty() && e.pointer("/build/keyId").and_then(Value::as_str) == Some(key_id);
        if same_key {
            let e_diags = diag_set(e);
            if !crash_ids.is_empty() && e_diags.intersection(&crash_ids).next().is_some() {
                return false;
            }
            if !crash_ids.is_empty() && e["state"].as_str() == Some("uploading") {
                return false;
            }
        }
        true
    });
    if entries.len() != before {
        let _ = write_incoming_locked(dir, &entries);
    }
}

// ---- MetricKit crash summaries ----

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CrashSummary {
    pub report_count: usize,
    pub kinds: Vec<String>,
    pub signal: Option<String>,
    pub termination: Option<String>,
    pub crashed_build: Option<String>,
    pub top_frame: Option<String>,
}

impl CrashSummary {
    pub fn headline(&self) -> String {
        match (&self.signal, &self.termination) {
            (Some(sig), Some(term)) if !term.contains(sig) => format!("{sig} ({term})"),
            (Some(sig), _) => sig.clone(),
            (None, Some(term)) => term.clone(),
            (None, None) if !self.kinds.is_empty() => self.kinds.join(", "),
            (None, None) => format!("{} MetricKit report(s)", self.report_count),
        }
    }
}

fn signal_name(sig: i64) -> Option<String> {
    let name = match sig {
        4 => "SIGILL",
        5 => "SIGTRAP",
        6 => "SIGABRT",
        8 => "SIGFPE",
        9 => "SIGKILL",
        10 => "SIGBUS",
        11 => "SIGSEGV",
        13 => "SIGPIPE",
        other => return Some(format!("signal {other}")),
    };
    Some(name.to_string())
}

fn flat_heaviest_chain(frames: &[Value]) -> Vec<&Value> {
    let depth = |i: usize| frames[i]["depth"].as_i64().unwrap_or(0);
    let samples = |i: usize| frames[i]["sampleCount"].as_i64().unwrap_or(0);
    let Some(start) = (0..frames.len()).find(|&i| depth(i) == 0) else { return Vec::new() };
    let mut chain = vec![&frames[start]];
    let mut cur = start;
    loop {
        let level = depth(cur);
        let mut best: Option<usize> = None;
        let mut next = cur + 1;
        while next < frames.len() && depth(next) > level {
            if depth(next) == level + 1 && best.is_none_or(|b| samples(next) > samples(b)) {
                best = Some(next);
            }
            next += 1;
        }
        let Some(chosen) = best else { break };
        chain.push(&frames[chosen]);
        cur = chosen;
    }
    chain
}

fn nested_heaviest_chain(root: &Value) -> Vec<&Value> {
    let mut chain = Vec::new();
    let mut cur = Some(root);
    while let Some(node) = cur {
        chain.push(node);
        cur = node["subFrames"].as_array().and_then(|subs| {
            subs.iter().max_by_key(|f| f["sampleCount"].as_i64().unwrap_or(0))
        });
    }
    chain
}

fn extract_top_frame(tree: &Value, app_name: Option<&str>) -> Option<String> {
    let mut names: HashMap<String, String> = HashMap::new();
    for b in tree["binaryInfo"].as_array().into_iter().flatten() {
        if let (Some(uuid), Some(name)) = (b["uuid"].as_str(), b["name"].as_str()) {
            names.insert(uuid.to_string(), name.to_string());
        }
    }
    let all_threads = tree["callStackThreads"].as_array().into_iter().flatten()
        .chain(tree["callStacks"].as_array().into_iter().flatten())
        .collect::<Vec<_>>();
    let thread = all_threads.iter().copied().find(|t| t["threadAttributed"].as_bool() == Some(true))
        .or_else(|| all_threads.first().copied())?;
    let chain: Vec<&Value> = if let Some(flat) = thread["frames"].as_array() {
        flat_heaviest_chain(flat)
    } else if let Some(root) = thread["rootFrames"].as_array().and_then(|a| a.first()) {
        nested_heaviest_chain(root)
    } else if let Some(legacy) = thread.get("callStackRootFrames") {
        if let Some(first) = legacy.as_array().and_then(|a| a.first()) {
            nested_heaviest_chain(first)
        } else if legacy.is_object() {
            nested_heaviest_chain(legacy)
        } else {
            Vec::new()
        }
    } else {
        Vec::new()
    };
    let resolve = |f: &Value| -> Option<(String, u64)> {
        let name = f["binaryName"].as_str()
            .or_else(|| f["binaryUUID"].as_str().and_then(|u| names.get(u).map(String::as_str)))
            .unwrap_or("?")
            .to_string();
        let off = f["offsetIntoBinaryTextSegment"].as_u64().unwrap_or(0);
        Some((name, off))
    };
    let resolved: Vec<(String, u64)> = chain.into_iter().filter_map(resolve).collect();
    let app_lower = app_name.map(|n| n.to_lowercase());
    let picked = resolved.iter().find(|(bin, _)| {
        app_lower.as_deref().is_some_and(|a| !a.is_empty() && bin.to_lowercase().contains(a))
    }).or_else(|| resolved.first())?;
    Some(format!("{} +0x{:x}", picked.0, picked.1))
}

/// Summarizes MetricKit reports carried in a stored trace (`files/crashes/*.json`).
pub fn crash_summary(trace_dir: &Path, meta: &Value) -> Option<CrashSummary> {
    let id = meta["id"].as_str()?;
    let crashes_dir = trace_dir.join(id).join("files").join("crashes");
    let entries = fs::read_dir(&crashes_dir).ok()?;
    let mut paths: Vec<PathBuf> = entries.flatten().map(|e| e.path())
        .filter(|p| p.extension().and_then(|e| e.to_str()) == Some("json"))
        .collect();
    paths.sort();
    if paths.is_empty() { return None; }

    let mut kinds: Vec<String> = Vec::new();
    let mut signal: Option<String> = None;
    let mut termination: Option<String> = None;
    let mut crashed_build: Option<String> = None;
    let mut top_frame: Option<String> = None;
    let app_name = meta.pointer("/app/name").and_then(Value::as_str);

    for path in &paths {
        let Ok(text) = fs::read_to_string(path) else { continue };
        let Ok(env) = serde_json::from_str::<Value>(&text) else { continue };
        for k in env["kinds"].as_array().into_iter().flatten().filter_map(Value::as_str) {
            if !kinds.iter().any(|existing| existing == k) {
                kinds.push(k.to_string());
            }
        }
        let report = env.get("report").unwrap_or(&env);
        if crashed_build.is_none() {
            crashed_build = report.pointer("/environment/applicationBuildVersion").and_then(Value::as_str).map(String::from);
        }
        let Some(obj) = report.as_object() else { continue };
        for (key, val) in obj {
            let items: Vec<&Value> = if key.ends_with("Diagnostics") {
                val.as_array().map(|a| a.iter().collect()).unwrap_or_default()
            } else if key.ends_with("Diagnostic") && val.is_object() {
                vec![val]
            } else {
                continue;
            };
            for d in items {
                let dm = d.get("diagnosticMetaData");
                if signal.is_none() {
                    let sig = d.get("signal").or_else(|| dm.and_then(|m| m.get("signal"))).and_then(Value::as_i64);
                    signal = sig.and_then(signal_name);
                }
                if termination.is_none() {
                    termination = d.get("terminationCategory").and_then(Value::as_str)
                        .or_else(|| dm.and_then(|m| m.get("terminationReason")).and_then(Value::as_str))
                        .or_else(|| d.get("terminationReason").and_then(Value::as_str))
                        .map(|s| s.chars().take(48).collect());
                }
                if crashed_build.is_none() {
                    crashed_build = dm.and_then(|m| m.get("appBuildVersion")).and_then(Value::as_str).map(String::from);
                }
                if top_frame.is_none() {
                    if let Some(tree) = d.get("callStackTree") {
                        top_frame = extract_top_frame(tree, app_name);
                    }
                }
            }
        }
    }

    Some(CrashSummary {
        report_count: paths.len(),
        kinds,
        signal,
        termination,
        crashed_build,
        top_frame,
    })
}
