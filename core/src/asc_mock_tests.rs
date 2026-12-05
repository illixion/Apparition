//! `asc::provision` against a small imitation of App Store Connect that keeps state, so the whole
//! flow runs without an account: what it creates, what it reuses, and what it refuses to do.
//! The profiles it hands back are real CMS envelopes (made with `openssl smime`), because
//! `provision` reads them to check push and to decide whether one can be reused.

use std::{
    process::{Command, Stdio},
    sync::{Arc, Mutex},
    time::{Duration, SystemTime},
};

use base64::{Engine, engine::general_purpose::STANDARD};
use plist::{Dictionary, Value as Plist};
use rcgen::{CertificateParams, KeyPair};
use serde_json::{Value, json};
use tokio::{io::{AsyncReadExt, AsyncWriteExt}, net::TcpListener};

use super::*;

const UDID: &str = "00008130-00011D1C3678001C";
const OTHER_UDID: &str = "00008142-001420590106401C";

struct Signing {
    cert_der: Vec<u8>,
    cert_pem: String,
    key_pem: String,
}

/// These tests build real CMS profiles with the `openssl` command, so a machine without one skips them.
fn openssl_missing() -> bool {
    let missing = Command::new("openssl").arg("version").stdout(Stdio::null()).stderr(Stdio::null()).status().is_err();
    if missing {
        eprintln!("skipped: no openssl on PATH");
    }
    missing
}

fn signing() -> Signing {
    let key = KeyPair::generate().unwrap();
    let cert = CertificateParams::new(vec!["test".into()]).unwrap().self_signed(&key).unwrap();
    Signing { cert_der: cert.der().to_vec(), cert_pem: cert.pem(), key_pem: key.serialize_pem() }
}

/// A profile for `bundle_id` listing `cert` and `udids`, with aps-environment when `push`.
fn profile(signing: &Signing, bundle_id: &str, udids: &[&str], push: bool, expires_in: Duration) -> Vec<u8> {
    let mut entitlements = Dictionary::new();
    entitlements.insert("application-identifier".into(), Plist::String(format!("TEAM123456.{bundle_id}")));
    entitlements.insert("get-task-allow".into(), Plist::Boolean(false));
    if push {
        entitlements.insert("aps-environment".into(), Plist::String("production".into()));
    }
    let mut body = Dictionary::new();
    body.insert("Name".into(), Plist::String(bundle_id.into()));
    body.insert("UUID".into(), Plist::String("11111111-2222-3333-4444-555555555555".into()));
    body.insert("TeamIdentifier".into(), Plist::Array(vec![Plist::String("TEAM123456".into())]));
    body.insert("ExpirationDate".into(), Plist::Date((SystemTime::now() + expires_in).into()));
    body.insert("DeveloperCertificates".into(), Plist::Array(vec![Plist::Data(signing.cert_der.clone())]));
    body.insert("ProvisionedDevices".into(), Plist::Array(udids.iter().map(|u| Plist::String((*u).into())).collect()));
    body.insert("Entitlements".into(), Plist::Dictionary(entitlements));
    let mut xml = Vec::new();
    plist::to_writer_xml(&mut xml, &Plist::Dictionary(body)).unwrap();

    let dir = tempfile::tempdir().unwrap();
    let (cert, key, input) = (dir.path().join("c.pem"), dir.path().join("k.pem"), dir.path().join("in.plist"));
    std::fs::write(&cert, &signing.cert_pem).unwrap();
    std::fs::write(&key, &signing.key_pem).unwrap();
    std::fs::write(&input, &xml).unwrap();
    let out = Command::new("openssl")
        .args(["smime", "-sign", "-binary", "-nodetach", "-outform", "der", "-signer"])
        .arg(&cert).arg("-inkey").arg(&key).arg("-in").arg(&input)
        .stderr(Stdio::null())
        .output()
        .expect("openssl is needed for these tests");
    assert!(out.status.success(), "openssl smime failed");
    out.stdout
}

#[derive(Default)]
struct Team {
    cert_type: &'static str,
    devices: Vec<String>,
    /// (id, identifier)
    bundle_ids: Vec<(String, String)>,
    /// (bundle id's id, capability)
    capabilities: Vec<(String, String)>,
    /// (id, bundle id's id, name, type, content)
    profiles: Vec<(String, String, String, String, Vec<u8>)>,
    log: Vec<String>,
    next: u32,
}

struct Mock {
    base: String,
    team: Arc<Mutex<Team>>,
    signing: Arc<Signing>,
}

async fn serve(signing: Signing, cert_type: &'static str, devices: &[&str]) -> Mock {
    let signing = Arc::new(signing);
    let team = Arc::new(Mutex::new(Team { cert_type, devices: devices.iter().map(|d| d.to_string()).collect(), ..Default::default() }));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let (state, keys) = (team.clone(), signing.clone());
    tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else { return };
            let (state, keys) = (state.clone(), keys.clone());
            tokio::spawn(async move {
                let mut raw = Vec::new();
                let mut buf = [0u8; 8192];
                let (head_end, length) = loop {
                    let n = stream.read(&mut buf).await.unwrap_or(0);
                    if n == 0 { return }
                    raw.extend_from_slice(&buf[..n]);
                    if let Some(at) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                        let head = String::from_utf8_lossy(&raw[..at]).to_ascii_lowercase();
                        let length = head.lines().find_map(|l| l.strip_prefix("content-length:")).and_then(|v| v.trim().parse().ok()).unwrap_or(0usize);
                        break (at + 4, length);
                    }
                };
                while raw.len() < head_end + length {
                    let n = stream.read(&mut buf).await.unwrap_or(0);
                    if n == 0 { break }
                    raw.extend_from_slice(&buf[..n]);
                }
                let head = String::from_utf8_lossy(&raw[..head_end]).to_string();
                let mut first = head.lines().next().unwrap_or_default().split(' ');
                let (method, target) = (first.next().unwrap_or_default().to_string(), first.next().unwrap_or_default().to_string());
                let authorised = head.to_ascii_lowercase().contains("authorization: bearer ey");
                let body: Value = serde_json::from_slice(&raw[head_end..]).unwrap_or(Value::Null);
                let (status, reply) = if authorised {
                    route(&mut state.lock().unwrap(), &keys, &method, target.split('?').next().unwrap_or_default(), &body)
                } else {
                    (401, json!({"errors": [{"detail": "no token"}]}))
                };
                let text = reply.to_string();
                let response = format!("HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{text}", text.len());
                let _ = stream.write_all(response.as_bytes()).await;
            });
        }
    });
    Mock { base, team, signing }
}

fn route(team: &mut Team, signing: &Signing, method: &str, path: &str, body: &Value) -> (u16, Value) {
    team.log.push(format!("{method} {path}"));
    let parts: Vec<&str> = path.trim_start_matches('/').split('/').collect();
    let list = |items: Vec<Value>| (200, json!({"data": items}));
    match (method, parts.as_slice()) {
        ("GET", ["v1", "devices"]) => list(team.devices.iter().enumerate().map(|(i, u)| json!({"id": format!("D{i}"), "attributes": {"udid": u, "status": "ENABLED", "deviceClass": if u.starts_with("ATV") { "APPLE_TV" } else { "IPHONE" }}})).collect()),
        ("GET", ["v1", "certificates"]) => list(vec![json!({"id": "C1", "attributes": {"certificateType": team.cert_type, "certificateContent": STANDARD.encode(&signing.cert_der)}})]),
        ("GET", ["v1", "bundleIds"]) => list(team.bundle_ids.iter().map(|(i, n)| json!({"id": i, "attributes": {"identifier": n}})).collect()),
        ("POST", ["v1", "bundleIds"]) => {
            team.next += 1;
            let id = format!("B{}", team.next);
            team.bundle_ids.push((id.clone(), body["data"]["attributes"]["identifier"].as_str().unwrap().to_string()));
            (201, json!({"data": {"id": id}}))
        }
        ("GET", ["v1", "bundleIds", id, "bundleIdCapabilities"]) => list(team.capabilities.iter().filter(|(b, _)| b == id).map(|(_, c)| json!({"attributes": {"capabilityType": c}})).collect()),
        ("POST", ["v1", "bundleIdCapabilities"]) => {
            let bundle = body["data"]["relationships"]["bundleId"]["data"]["id"].as_str().unwrap().to_string();
            team.capabilities.push((bundle, body["data"]["attributes"]["capabilityType"].as_str().unwrap().to_string()));
            (201, json!({"data": {}}))
        }
        ("GET", ["v1", "bundleIds", id, "profiles"]) => list(team.profiles.iter().filter(|p| &p.1 == id).map(|p| {
            json!({"id": p.0, "attributes": {"name": p.2, "profileType": p.3, "profileState": "ACTIVE", "profileContent": STANDARD.encode(&p.4)}})
        }).collect()),
        ("DELETE", ["v1", "profiles", id]) => {
            team.profiles.retain(|p| &p.0 != id);
            (204, Value::Null)
        }
        ("POST", ["v1", "profiles"]) => {
            let data = &body["data"];
            let bundle = data["relationships"]["bundleId"]["data"]["id"].as_str().unwrap().to_string();
            let identifier = team.bundle_ids.iter().find(|(i, _)| *i == bundle).unwrap().1.clone();
            // What Apple does: aps-environment only when the App ID has push.
            let push = team.capabilities.iter().any(|(b, c)| *b == bundle && c == "PUSH_NOTIFICATIONS");
            let udids: Vec<&str> = data["relationships"]["devices"]["data"].as_array().unwrap().iter()
                .map(|d| team.devices[d["id"].as_str().unwrap().trim_start_matches('D').parse::<usize>().unwrap()].as_str()).collect();
            let content = profile(signing, &identifier, &udids, push, Duration::from_secs(86_400 * 300));
            team.next += 1;
            let id = format!("P{}", team.next);
            team.profiles.push((id.clone(), bundle, data["attributes"]["name"].as_str().unwrap().to_string(), data["attributes"]["profileType"].as_str().unwrap().to_string(), content.clone()));
            (201, json!({"data": {"id": id, "attributes": {"profileContent": STANDARD.encode(content)}}}))
        }
        _ => (404, json!({"errors": [{"detail": format!("no route {method} {path}")}]})),
    }
}

fn client(base: &str) -> Client {
    let credentials = {
        let rng = SystemRandom::new();
        let pkcs8 = EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, &rng).unwrap();
        Credentials {
            key_id: "KEY".into(),
            issuer_id: "ISSUER".into(),
            p8: format!("-----BEGIN PRIVATE KEY-----\n{}\n-----END PRIVATE KEY-----\n", STANDARD.encode(pkcs8.as_ref())).into_bytes(),
        }
    };
    Client::with(credentials, base.to_string(), isideload::tls::client_builder().build().unwrap())
}

fn request(mock: &Mock, udids: &[&str]) -> Request {
    Request {
        bundle_id: "chat.example.app".into(),
        extension_ids: vec!["chat.example.app.nse".into()],
        kind: Some(Kind::AdHoc),
        push: true,
        udids: udids.iter().map(|u| u.to_string()).collect(),
        certificate: mock.signing.cert_der.clone(),
    }
}

fn writes(mock: &Mock) -> Vec<String> {
    mock.team.lock().unwrap().log.iter().filter(|l| !l.starts_with("GET")).cloned().collect()
}

#[tokio::test]
async fn a_fresh_team_gets_app_ids_push_on_the_app_only_and_profiles() {
    if openssl_missing() { return }
    let mock = serve(signing(), "DISTRIBUTION", &[UDID, OTHER_UDID]).await;
    let made = provision(&client(&mock.base), &request(&mock, &[UDID])).await.unwrap();

    assert_eq!(made.profiles.len(), 2);
    assert_eq!(made.profiles[0].bundle_id, "chat.example.app");
    assert_eq!(made.aps_environment.as_deref(), Some("production"));
    let team = mock.team.lock().unwrap();
    assert_eq!(team.capabilities, vec![("B1".to_string(), "PUSH_NOTIFICATIONS".to_string())], "push for the app, not the extension");
    drop(team);
    let extension = apparition_signer::ProvisioningProfile::parse(&made.profiles[1].data).unwrap();
    assert!(extension.entitlements().get("aps-environment").is_none());
    assert!(made.warnings.iter().any(|w| w.contains("app group")), "the missing app group is flagged");
    assert!(writes(&mock).iter().all(|l| !l.contains("/v1/devices") && !l.contains("/v1/certificates")), "never registers a device or makes a certificate");
}

#[tokio::test]
async fn a_second_run_changes_nothing() {
    if openssl_missing() { return }
    let mock = serve(signing(), "DISTRIBUTION", &[UDID]).await;
    provision(&client(&mock.base), &request(&mock, &[UDID])).await.unwrap();
    let before = writes(&mock).len();
    let again = provision(&client(&mock.base), &request(&mock, &[UDID])).await.unwrap();
    assert_eq!(writes(&mock).len(), before, "no new writes");
    assert!(again.profiles.iter().all(|p| p.reused));
    assert!(again.changes.is_empty());
}

#[tokio::test]
async fn a_profile_that_misses_a_device_is_replaced() {
    if openssl_missing() { return }
    let mock = serve(signing(), "DISTRIBUTION", &[UDID, OTHER_UDID]).await;
    provision(&client(&mock.base), &request(&mock, &[UDID])).await.unwrap();
    let again = provision(&client(&mock.base), &request(&mock, &[UDID, OTHER_UDID])).await.unwrap();
    assert!(again.profiles.iter().all(|p| !p.reused));
    assert!(again.changes.iter().any(|c| c.starts_with("Replaced the profile")));
    assert_eq!(mock.team.lock().unwrap().profiles.len(), 2, "replaced, not piled up");
    let parsed = apparition_signer::ProvisioningProfile::parse(&again.profiles[0].data).unwrap();
    assert_eq!(parsed.plist().get("ProvisionedDevices").and_then(Plist::as_array).unwrap().len(), 2);
}

#[tokio::test]
async fn a_profile_made_before_push_was_on_is_not_reused() {
    if openssl_missing() { return }
    let mock = serve(signing(), "DISTRIBUTION", &[UDID]).await;
    let mut no_push = request(&mock, &[UDID]);
    no_push.push = false;
    let first = provision(&client(&mock.base), &no_push).await.unwrap();
    assert_eq!(first.aps_environment, None);
    let with_push = provision(&client(&mock.base), &request(&mock, &[UDID])).await.unwrap();
    assert_eq!(with_push.aps_environment.as_deref(), Some("production"));
    assert!(!with_push.profiles[0].reused);
}

#[tokio::test]
async fn an_unregistered_device_is_an_error_not_a_registration() {
    if openssl_missing() { return }
    let mock = serve(signing(), "DISTRIBUTION", &[UDID]).await;
    let error = provision(&client(&mock.base), &request(&mock, &[OTHER_UDID])).await.unwrap_err().to_string();
    assert!(error.contains("isn't registered") && error.contains("developer.apple.com"), "{error}");
    assert!(writes(&mock).is_empty(), "nothing was written: {:?}", writes(&mock));
}

#[tokio::test]
async fn the_wrong_kind_of_certificate_is_refused_before_anything_is_made() {
    if openssl_missing() { return }
    let mock = serve(signing(), "DEVELOPMENT", &[UDID]).await;
    let error = provision(&client(&mock.base), &request(&mock, &[UDID])).await.unwrap_err().to_string();
    assert!(error.contains("Distribution certificate"), "{error}");
    assert!(writes(&mock).is_empty());
}

#[tokio::test]
async fn a_certificate_from_another_team_is_refused() {
    if openssl_missing() { return }
    let mock = serve(signing(), "DISTRIBUTION", &[UDID]).await;
    let mut other = request(&mock, &[UDID]);
    other.certificate = signing().cert_der;
    let error = provision(&client(&mock.base), &other).await.unwrap_err().to_string();
    assert!(error.contains("isn't on the team"), "{error}");
    assert!(writes(&mock).is_empty());
}

#[tokio::test]
async fn a_rejected_key_says_so() {
    if openssl_missing() { return }
    let mock = serve(signing(), "DISTRIBUTION", &[UDID]).await;
    let mut http = client(&mock.base);
    http.credentials.p8 = b"junk".to_vec();
    assert!(provision(&http, &request(&mock, &[UDID])).await.is_err());
}

#[tokio::test]
async fn an_apple_tv_is_refused_instead_of_given_an_ios_profile() {
    if openssl_missing() { return }
    let mock = serve(signing(), "DISTRIBUTION", &[UDID, "ATV-1234"]).await;
    let error = provision(&client(&mock.base), &request(&mock, &["ATV-1234"])).await.unwrap_err().to_string();
    assert!(error.contains("apple tv"), "{error}");
    assert!(writes(&mock).is_empty());
}

#[tokio::test]
async fn a_mac_distribution_certificate_does_not_pass_for_an_ios_one() {
    if openssl_missing() { return }
    let mock = serve(signing(), "MAC_APP_DISTRIBUTION", &[UDID]).await;
    let error = provision(&client(&mock.base), &request(&mock, &[UDID])).await.unwrap_err().to_string();
    assert!(error.contains("Distribution certificate"), "{error}");
}

#[tokio::test]
async fn without_a_type_the_certificate_decides() {
    if openssl_missing() { return }
    let mock = serve(signing(), "DEVELOPMENT", &[UDID]).await;
    let mut any = request(&mock, &[UDID]);
    any.kind = None;
    let made = provision(&client(&mock.base), &any).await.unwrap();
    assert_eq!(made.kind, Kind::Development);
    let team = mock.team.lock().unwrap();
    assert!(team.profiles.iter().all(|p| p.3 == "IOS_APP_DEVELOPMENT" && p.2.ends_with(" development")), "{:?}", team.profiles.iter().map(|p| (&p.2, &p.3)).collect::<Vec<_>>());
}

#[tokio::test]
async fn naming_another_device_keeps_the_ones_the_profile_had() {
    if openssl_missing() { return }
    let mock = serve(signing(), "DISTRIBUTION", &[UDID, OTHER_UDID]).await;
    provision(&client(&mock.base), &request(&mock, &[UDID])).await.unwrap();
    let again = provision(&client(&mock.base), &request(&mock, &[OTHER_UDID])).await.unwrap();
    let listed = provisioned_devices(&again.profiles[0].data);
    assert!(listed.contains(&UDID.to_string()) && listed.contains(&OTHER_UDID.to_string()), "{listed:?}");
    // And a third run for the first device alone now reuses it instead of dropping the second.
    let third = provision(&client(&mock.base), &request(&mock, &[UDID])).await.unwrap();
    assert!(third.profiles.iter().all(|p| p.reused));
}
