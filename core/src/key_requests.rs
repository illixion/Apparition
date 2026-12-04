//! A paired device asking this computer for the Apple ID's certificate key, over the paired channel
//! (`/signing/...`, companion_channel.rs). It saves the person looking for which of their Macs holds the key:
//! the device sends the Apple ID and the public keys of the certificates the account has, this computer says
//! whether it holds the key of one of them (`lookup`, which reveals only that), and hands it over (`key`) only
//! after the person allows it on this computer's own screen.
//!
//! The match is by key, not by Apple ID alone, so it works for every Apple ID this computer has a key for, and a
//! key that fits none of the account's certificates is never offered. The key travels only inside the channel,
//! which is encrypted and authenticated by the pairing (nearby.rs is for devices that are not paired).

use std::{future::Future, path::PathBuf, pin::Pin, sync::{Arc, Mutex, atomic::{AtomicBool, Ordering}}, time::Duration};

use base64::prelude::*;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::share;

/// What the person is asked to allow.
#[derive(Debug, Clone)]
pub struct KeyAsk {
    /// The paired device, as it was named when it paired.
    pub device: String,
    pub apple_id: String,
}

/// Asks the person on this computer. `true` is Allow; the answer is waited for up to [`APPROVAL`].
pub type Approver = Arc<dyn Fn(KeyAsk) -> Pin<Box<dyn Future<Output = bool> + Send>> + Send + Sync>;

/// How long a person has to answer.
pub const APPROVAL: Duration = Duration::from_secs(120);
const MAX_APPLE_ID: usize = 254;
const MAX_KEYS: usize = 16;
const MAX_KEY_TEXT: usize = 2048;

#[derive(Clone)]
struct Desk {
    dir: PathBuf,
    computer: String,
    approve: Approver,
}

static DESK: Mutex<Option<Desk>> = Mutex::new(None);
/// One question on the screen at a time: a device can't bury the person in prompts.
static ASKING: AtomicBool = AtomicBool::new(false);

/// Tests that configure the desk take this first: it is one per process.
#[cfg(test)]
pub(crate) static TEST_DESK: Mutex<()> = Mutex::new(());

/// Makes this process answer key requests: `dir` holds the keys (`storage.json`), `computer` is how it names itself,
/// and `approve` puts the question to the person. Without it every request is refused.
pub fn configure(dir: PathBuf, computer: String, approve: Approver) {
    *DESK.lock().unwrap() = Some(Desk { dir, computer, approve });
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Request {
    apple_id: String,
    certificate_keys: Vec<String>,
}

/// Whether `path` is one of this module's.
pub fn handles(path: &str) -> bool {
    matches!(path, "/signing/lookup" | "/signing/key")
}

/// Answers a request from the paired device named `device`: the HTTP status and the JSON body.
pub async fn answer(device: &str, path: &str, body: &[u8]) -> (u16, Value) {
    let Some(desk) = DESK.lock().unwrap().clone() else {
        return (503, json!({"error": "Open Apparition on this computer: it isn't answering key requests."}));
    };
    let Ok(request) = serde_json::from_slice::<Request>(body) else {
        return (400, json!({"error": "That isn't a key request."}));
    };
    if request.apple_id.is_empty() || request.apple_id.len() > MAX_APPLE_ID || request.certificate_keys.len() > MAX_KEYS || request.certificate_keys.iter().any(|key| key.len() > MAX_KEY_TEXT) {
        return (400, json!({"error": "That key request is out of bounds."}));
    }
    let keys: Vec<Vec<u8>> = request.certificate_keys.iter().filter_map(|key| BASE64_STANDARD.decode(key).ok()).collect();
    let spelling = share::key_matching(&desk.dir, &request.apple_id, &keys);
    if path == "/signing/lookup" {
        return (200, json!({"has": spelling.is_some(), "computer": desk.computer}));
    }
    let Some(spelling) = spelling else {
        return (404, json!({"error": "This computer holds no key for those certificates."}));
    };
    if ASKING.swap(true, Ordering::AcqRel) {
        return (429, json!({"error": "This computer is already asking about a key request. Answer it there, then try again."}));
    }
    let allowed = tokio::time::timeout(APPROVAL, (desk.approve)(KeyAsk { device: device.to_string(), apple_id: spelling.clone() })).await;
    ASKING.store(false, Ordering::Release);
    if !matches!(allowed, Ok(true)) {
        return (403, json!({"error": "The key wasn't allowed on that computer."}));
    }
    match share::export_apple_id_key(&desk.dir, &spelling, None, &format!("Apparition on {}", desk.computer)) {
        Ok(file) => (200, json!({"file": BASE64_STANDARD.encode(file), "from": format!("Apparition on {}", desk.computer)})),
        Err(_) => (404, json!({"error": "That key is gone from this computer."})),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::FileStorage;
    use rsa::pkcs1::EncodeRsaPublicKey;

    fn desk_with_key(allow: bool) -> (PathBuf, String) {
        let dir = std::env::temp_dir().join(format!("apparition-key-desk-{}-{allow}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let key = rsa::RsaPrivateKey::new(&mut rand::thread_rng(), 1024).unwrap();
        let encoded = BASE64_STANDARD.encode(rsa::pkcs8::EncodePrivateKey::to_pkcs8_der(&key).unwrap().as_bytes());
        FileStorage::open(dir.join("storage.json")).put(&share::key_name("me@example.com"), &encoded).unwrap();
        let public = BASE64_STANDARD.encode(key.to_public_key().to_pkcs1_der().unwrap().as_bytes());
        configure(dir.clone(), "Test Mac".into(), Arc::new(move |_| Box::pin(async move { allow })));
        (dir, public)
    }

    fn body(apple_id: &str, key: &str) -> Vec<u8> {
        serde_json::to_vec(&json!({"appleId": apple_id, "certificateKeys": [key]})).unwrap()
    }

    // One test: the desk is one per process, so the cases share it in turn.
    #[tokio::test]
    async fn a_paired_device_is_told_what_this_computer_holds_and_gets_a_key_only_when_it_is_allowed() {
        let _desk = TEST_DESK.lock().unwrap_or_else(|e| e.into_inner());
        let (dir, public) = desk_with_key(true);
        // Lookup reveals only whether a key fits, for the right account and certificate.
        assert_eq!(answer("iPhone", "/signing/lookup", &body("me@example.com", &public)).await, (200, json!({"has": true, "computer": "Test Mac"})));
        assert_eq!(answer("iPhone", "/signing/lookup", &body("me@example.com", "AAAA")).await.1["has"], false);
        assert_eq!(answer("iPhone", "/signing/lookup", &body("other@example.com", &public)).await.1["has"], false);
        // Allowed: the signing file comes back, and it is the key for that Apple ID.
        let (status, reply) = answer("iPhone", "/signing/key", &body("me@example.com", &public)).await;
        assert_eq!(status, 200);
        let file = BASE64_STANDARD.decode(reply["file"].as_str().unwrap()).unwrap();
        let to = dir.join("to");
        std::fs::create_dir_all(&to).unwrap();
        assert_eq!(share::import_signing_file(&to, &file).unwrap()["appleId"], "me@example.com");
        // No key for that account: nothing to ask the person about.
        assert_eq!(answer("iPhone", "/signing/key", &body("other@example.com", &public)).await.0, 404);
        // Declined: refused, and no key leaves.
        configure(dir.clone(), "Test Mac".into(), Arc::new(|_| Box::pin(async { false })));
        let (status, reply) = answer("iPhone", "/signing/key", &body("me@example.com", &public)).await;
        assert_eq!(status, 403);
        assert!(reply.get("file").is_none());
        // Not a key request, and one with no desk at all.
        assert_eq!(answer("iPhone", "/signing/key", b"{}").await.0, 400);
        *DESK.lock().unwrap() = None;
        assert_eq!(answer("iPhone", "/signing/lookup", &body("me@example.com", &public)).await.0, 503);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
