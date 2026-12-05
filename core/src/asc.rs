//! Provisioning through the App Store Connect API: an App ID with push, a profile for the
//! devices, from an API key (a `.p8`, its key ID and the team's issuer ID) instead of the
//! developer website.
//!
//! The point is push on a sideloaded app. `aps-environment` only reaches an app through its
//! profile, and a wildcard App ID can't carry it, so the app needs an explicit App ID with the
//! Push Notifications capability and a profile made after that. A development profile gives the
//! sandbox gateway and keeps JIT and debugging; an ad hoc one (Apple Distribution certificate)
//! gives the production gateway and loses both.
//!
//! What this never does:
//! - **Register a device.** A registration can be disabled but never deleted, and it counts
//!   against the team's yearly limit, so a missing device is an error that says where to add it.
//! - **Make a certificate.** The caller names the certificate they hold the key for (a `.p12`);
//!   a team has only a few distribution certificates and each needs its key kept.
//! - **Make the APNs key.** The API has no call for it. Whoever runs the app's push server
//!   creates that `.p8` on the developer website and gives it to the server.
//! - **Create an app group or put one in a profile.** The API only switches the capability on,
//!   so an app that shares data with an extension needs its group assigned on the website.
//!
//! The API key can revoke certificates and delete apps, so this runs on a computer and the key
//! never goes to a device: what leaves here is the profile files, which the existing signing
//! paths already take.

use std::time::{SystemTime, UNIX_EPOCH};

use base64::{Engine, engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD}};
use p12_keystore::{KeyStore, KeyStoreEntry, Pkcs12ImportPolicy};
use plist::Value as Plist;
use ring::{rand::SystemRandom, signature::{ECDSA_P256_SHA256_FIXED_SIGNING, EcdsaKeyPair}};
use rootcause::prelude::*;
use serde_json::{Value, json};

pub const API: &str = "https://api.appstoreconnect.apple.com";

/// An App Store Connect API key.
pub struct Credentials {
    pub key_id: String,
    pub issuer_id: String,
    /// The `.p8` as downloaded (PEM, PKCS#8, P-256).
    pub p8: Vec<u8>,
}

impl Credentials {
    /// `AuthKey_ABC123DEFG.p8` and `ASC_Admin_AuthKey_ABC123DEFG.p8` both carry the key ID.
    pub fn key_id_from_file_name(name: &str) -> Option<String> {
        let rest = name.rsplit('/').next()?.split("AuthKey_").nth(1)?;
        let id = rest.strip_suffix(".p8").unwrap_or(rest);
        (!id.is_empty() && id.chars().all(|c| c.is_ascii_alphanumeric())).then(|| id.to_string())
    }

    fn signing_key(&self) -> Result<EcdsaKeyPair, Report> {
        let pem = String::from_utf8_lossy(&self.p8);
        let body: String = pem.lines().filter(|line| !line.starts_with("-----")).collect();
        let der = STANDARD.decode(body.trim()).context("The API key file isn't a PEM private key")?;
        EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, &der, &SystemRandom::new())
            .map_err(|_| report!("The API key file isn't an Apple .p8 (a P-256 private key)"))
    }

    /// The bearer token: ES256, valid ten minutes (Apple allows twenty).
    pub fn token(&self, now: u64) -> Result<String, Report> {
        let header = URL_SAFE_NO_PAD.encode(json!({"alg": "ES256", "kid": self.key_id, "typ": "JWT"}).to_string());
        let claims = URL_SAFE_NO_PAD.encode(
            json!({"iss": self.issuer_id, "iat": now, "exp": now + 600, "aud": "appstoreconnect-v1"}).to_string(),
        );
        let signing_input = format!("{header}.{claims}");
        let signature = self
            .signing_key()?
            .sign(&SystemRandom::new(), signing_input.as_bytes())
            .map_err(|_| report!("Couldn't sign the API token"))?;
        Ok(format!("{signing_input}.{}", URL_SAFE_NO_PAD.encode(signature.as_ref())))
    }
}

fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

/// A client for the API at `base`.
pub struct Client {
    credentials: Credentials,
    base: String,
    http: reqwest::Client,
}

impl Client {
    pub fn new(credentials: Credentials) -> Result<Self, Report> {
        let http = isideload::tls::client_builder()
            .user_agent(concat!("Apparition/", env!("CARGO_PKG_VERSION")))
            .connect_timeout(std::time::Duration::from_secs(10))
            .timeout(std::time::Duration::from_secs(60))
            .build()?;
        Ok(Self::with(credentials, API.to_string(), http))
    }

    /// For tests, which point it at a local server.
    pub fn with(credentials: Credentials, base: String, http: reqwest::Client) -> Self {
        Self { credentials, base, http }
    }

    async fn send(&self, method: reqwest::Method, path: &str, body: Option<Value>) -> Result<Value, Report> {
        let url = if path.starts_with("http") { path.to_string() } else { format!("{}{path}", self.base) };
        // A read that couldn't connect is tried again: Apple's edge sometimes drops the first
        // connection. A write isn't, as it may have arrived.
        let mut attempt = 0;
        let response = loop {
            let mut request = self.http.request(method.clone(), &url).bearer_auth(self.credentials.token(now())?);
            if let Some(body) = &body {
                request = request.json(body);
            }
            match request.send().await {
                Err(error) if method == reqwest::Method::GET && attempt < 2 && (error.is_connect() || error.is_timeout()) => {
                    attempt += 1;
                    tokio::time::sleep(std::time::Duration::from_secs(2)).await;
                }
                result => break result.context("Can't reach App Store Connect")?,
            }
        };
        let status = response.status();
        let text = response.text().await.unwrap_or_default();
        if !status.is_success() {
            let details: Vec<String> = serde_json::from_str::<Value>(&text)
                .ok()
                .and_then(|reply| reply["errors"].as_array().cloned())
                .unwrap_or_default()
                .iter()
                .filter_map(|error| error["detail"].as_str().map(|d| d.split_whitespace().collect::<Vec<_>>().join(" ")))
                .collect();
            let why = if details.is_empty() { String::new() } else { format!(": {}", details.join(" ")) };
            let hint = match status.as_u16() {
                401 => " (the key, its ID or the issuer ID is wrong, or the key was revoked)",
                403 => " (the key's role isn't allowed to do this)",
                _ => "",
            };
            bail!("App Store Connect refused {method} {path} ({status}){hint}{why}");
        }
        if text.is_empty() { Ok(Value::Null) } else { Ok(serde_json::from_str(&text).context("App Store Connect sent something unreadable")?) }
    }

    async fn list(&self, path: &str) -> Result<Vec<Value>, Report> {
        let mut found = Vec::new();
        let mut next = Some(path.to_string());
        while let Some(url) = next {
            let page = self.send(reqwest::Method::GET, &url, None).await?;
            found.extend(page["data"].as_array().cloned().unwrap_or_default());
            next = page["links"]["next"].as_str().map(str::to_string);
        }
        Ok(found)
    }
}

/// What a development or an ad hoc profile is, in the API's words.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// Apple Development certificate; sandbox push, debuggable (JIT works).
    Development,
    /// Apple Distribution certificate; production push, not debuggable.
    AdHoc,
}

impl Kind {
    pub fn parse(text: &str) -> Option<Self> {
        match text.to_ascii_lowercase().as_str() {
            "development" | "dev" => Some(Self::Development),
            "adhoc" | "ad-hoc" | "ad_hoc" => Some(Self::AdHoc),
            _ => None,
        }
    }

    fn profile_type(self) -> &'static str {
        match self {
            Self::Development => "IOS_APP_DEVELOPMENT",
            Self::AdHoc => "IOS_APP_ADHOC",
        }
    }

    /// Its name in profile names and `--type`.
    pub fn label(self) -> &'static str {
        match self {
            Self::Development => "development",
            Self::AdHoc => "adhoc",
        }
    }

    /// The kind a certificate of the API's `certificateType` makes, if it can make one at all.
    fn for_certificate(certificate_type: &str) -> Option<Self> {
        [Self::Development, Self::AdHoc].into_iter().find(|kind| kind.certificate_types().contains(&certificate_type))
    }

    /// The API's certificate types this kind of profile may use (Mac and Developer ID ones are not these).
    fn certificate_types(self) -> &'static [&'static str] {
        match self {
            Self::Development => &["DEVELOPMENT", "IOS_DEVELOPMENT"],
            Self::AdHoc => &["DISTRIBUTION", "IOS_DISTRIBUTION"],
        }
    }

    /// The APNs gateway the app's device tokens belong to.
    pub fn apns_environment(self) -> &'static str {
        match self {
            Self::Development => "sandbox",
            Self::AdHoc => "production",
        }
    }
}

pub struct Request {
    /// The app's bundle ID. It gets an explicit App ID, with push when `push` is set.
    pub bundle_id: String,
    /// Extensions and the like: each gets an App ID and a profile, none gets push (only the
    /// app registers with APNs; an extension needs the shared app group).
    pub extension_ids: Vec<String>,
    /// None: whatever the certificate makes (Development gives development, Distribution ad hoc).
    pub kind: Option<Kind>,
    pub push: bool,
    /// Registered devices the profiles list.
    pub udids: Vec<String>,
    /// The signing certificate (DER), which must belong to the key's team.
    pub certificate: Vec<u8>,
}

#[derive(Debug)]
pub struct ProfileFile {
    pub bundle_id: String,
    pub data: Vec<u8>,
    /// Reused from an earlier run rather than made now.
    pub reused: bool,
}

#[derive(Debug)]
pub struct Provisioned {
    pub profiles: Vec<ProfileFile>,
    /// What was changed on the team, in words.
    pub changes: Vec<String>,
    /// Things to do by hand.
    pub warnings: Vec<String>,
    /// `aps-environment` in the main app's profile, if it has one.
    pub aps_environment: Option<String>,
    /// The kind of profiles made: asked for, or the certificate's.
    pub kind: Kind,
}

/// The signing certificate in a `.p12`, as DER: the one that holds the file's private key.
pub fn certificate_from_p12(p12: &[u8], password: &str) -> Result<Vec<u8>, Report> {
    use rsa::{pkcs1::EncodeRsaPublicKey, pkcs8::DecodePrivateKey};
    use x509_cert::{Certificate, der::Decode};
    let store = KeyStore::from_pkcs12(p12, password, Pkcs12ImportPolicy::Relaxed)
        .map_err(|error| report!("Can't open the .p12: {error:?}. Check its password."))?;
    let (_, keys) = store.private_key_chain().ok_or_else(|| report!("The .p12 has no private key"))?;
    let key = rsa::RsaPrivateKey::from_pkcs8_der(keys.key().as_der())
        .map_err(|_| report!("The .p12's key isn't an RSA key, which Apple code signing certificates use"))?;
    let public = key.to_public_key().to_pkcs1_der()?;
    let mut certificates: Vec<Vec<u8>> = keys.certs().iter().map(|c| c.as_der().to_vec()).collect();
    for (_, entry) in store.entries() {
        if let KeyStoreEntry::Certificate(certificate) = entry {
            certificates.push(certificate.as_der().to_vec());
        }
    }
    certificates
        .into_iter()
        .find(|der| {
            Certificate::from_der(der).ok().is_some_and(|c| {
                c.tbs_certificate.subject_public_key_info.subject_public_key.raw_bytes() == public.as_bytes()
            })
        })
        .ok_or_else(|| report!("None of the .p12's certificates belongs to its private key"))
}

fn attr<'a>(resource: &'a Value, name: &str) -> &'a str {
    resource["attributes"][name].as_str().unwrap_or_default()
}

fn id(resource: &Value) -> &str {
    resource["id"].as_str().unwrap_or_default()
}

/// Makes the App IDs and profiles `request` needs on the team `client`'s key belongs to,
/// reusing what an earlier run made.
pub async fn provision(client: &Client, request: &Request) -> Result<Provisioned, Report> {
    // Devices: registered and enabled, never registered here.
    let devices = client.list("/v1/devices?limit=200").await?;
    let mut device_ids = Vec::new();
    for udid in &request.udids {
        let device = devices.iter().find(|d| attr(d, "udid").eq_ignore_ascii_case(udid)).ok_or_else(|| {
            report!("The device {udid} isn't registered on this team. Add it at developer.apple.com > Devices first: Apparition doesn't register devices, since a registration can't be undone and counts against the yearly limit.")
        })?;
        if attr(device, "status") != "ENABLED" {
            bail!("The device {udid} is registered but disabled on this team");
        }
        // The profile types here are the iOS ones, which also cover visionOS; an Apple TV needs tvOS ones.
        if matches!(attr(device, "deviceClass"), "APPLE_TV" | "APPLE_WATCH") {
            bail!("The device {udid} is an {}: provision only makes iOS, iPadOS and visionOS profiles", attr(device, "deviceClass").to_lowercase().replace('_', " "));
        }
        device_ids.push(id(device).to_string());
    }
    if device_ids.is_empty() {
        bail!("Name at least one device for the profile to list");
    }

    // The certificate: the one whose key the caller holds.
    let certificates = client.list("/v1/certificates?limit=200").await?;
    let certificate = certificates
        .iter()
        .find(|c| STANDARD.decode(attr(c, "certificateContent")).is_ok_and(|der| der == request.certificate))
        .ok_or_else(|| report!("That certificate isn't on the team this API key belongs to (or it was revoked)"))?;
    let certificate_type = attr(certificate, "certificateType");
    let kind = match request.kind {
        Some(kind) if kind.certificate_types().contains(&certificate_type) => kind,
        Some(kind) => bail!(
            "{} needs an Apple {} certificate, and this one is {certificate_type}. Leave out --type to use what the certificate makes.",
            if kind == Kind::AdHoc { "An ad hoc profile" } else { "A development profile" },
            if kind == Kind::AdHoc { "Distribution" } else { "Development" },
        ),
        None => Kind::for_certificate(certificate_type).ok_or_else(|| {
            report!("This certificate ({certificate_type}) can't sign apps for a device: use an Apple Development or Apple Distribution certificate")
        })?,
    };
    let certificate_id = id(certificate).to_string();
    let mut out = Provisioned { profiles: Vec::new(), changes: Vec::new(), warnings: Vec::new(), aps_environment: None, kind };
    // Devices a replaced profile listed stay on its replacement, so naming one device doesn't drop the others.
    let eligible: Vec<(String, String)> = devices
        .iter()
        .filter(|d| attr(d, "status") == "ENABLED" && !matches!(attr(d, "deviceClass"), "APPLE_TV" | "APPLE_WATCH" | "MAC"))
        .map(|d| (attr(d, "udid").to_ascii_lowercase(), id(d).to_string()))
        .collect();

    let mut identifiers = vec![(request.bundle_id.clone(), request.push)];
    identifiers.extend(request.extension_ids.iter().map(|e| (e.clone(), false)));
    for (identifier, push) in identifiers {
        let (bundle_id, was_new) = ensure_bundle_id(client, &identifier, &mut out).await?;
        // A profile made before push was switched on has no aps-environment, so it can't be reused.
        let mut push_was_off = was_new;
        if push {
            let capabilities = client.list(&format!("/v1/bundleIds/{bundle_id}/bundleIdCapabilities")).await?;
            if !capabilities.iter().any(|c| attr(c, "capabilityType") == "PUSH_NOTIFICATIONS") {
                client
                    .send(reqwest::Method::POST, "/v1/bundleIdCapabilities", Some(json!({"data": {
                        "type": "bundleIdCapabilities",
                        "attributes": {"capabilityType": "PUSH_NOTIFICATIONS"},
                        "relationships": {"bundleId": {"data": {"type": "bundleIds", "id": bundle_id}}},
                    }})))
                    .await?;
                out.changes.push(format!("Turned on Push Notifications for {identifier}"));
                push_was_off = true;
            }
        }
        let file = ensure_profile(client, request, kind, &identifier, &bundle_id, push && push_was_off, &certificate_id, &device_ids, &eligible, &mut out).await?;
        if push {
            let parsed = apparition_signer::ProvisioningProfile::parse(&file.data).context("Apple's profile can't be read")?;
            let environment = parsed.entitlements().get("aps-environment").and_then(Plist::as_string).map(str::to_string);
            if environment.is_none() {
                bail!("Apple made the profile for {identifier} without aps-environment: push isn't enabled for this App ID (check its capabilities on the website)");
            }
            out.aps_environment = environment;
        }
        if !request.extension_ids.is_empty() {
            let groups = apparition_signer::ProvisioningProfile::parse(&file.data)
                .ok()
                .and_then(|p| p.entitlements().get("com.apple.security.application-groups").cloned());
            if groups.is_none() {
                out.warnings.push(format!("{identifier}'s profile has no app group. If the app shares data with an extension, create the group and assign it to the App IDs at developer.apple.com (the API can't)."));
            }
        }
        out.profiles.push(file);
    }
    Ok(out)
}

async fn ensure_bundle_id(client: &Client, identifier: &str, out: &mut Provisioned) -> Result<(String, bool), Report> {
    // The filter matches by prefix, so the exact one is picked out.
    let found = client.list(&format!("/v1/bundleIds?limit=200&filter%5Bidentifier%5D={identifier}")).await?;
    if let Some(existing) = found.iter().find(|b| attr(b, "identifier") == identifier) {
        return Ok((id(existing).to_string(), false));
    }
    let created = client
        .send(reqwest::Method::POST, "/v1/bundleIds", Some(json!({"data": {
            "type": "bundleIds",
            "attributes": {"identifier": identifier, "name": format!("Apparition {identifier}"), "platform": "UNIVERSAL"},
        }})))
        .await?;
    out.changes.push(format!("Registered the App ID {identifier}"));
    Ok((id(&created["data"]).to_string(), true))
}

#[allow(clippy::too_many_arguments)]
async fn ensure_profile(
    client: &Client,
    request: &Request,
    kind: Kind,
    identifier: &str,
    bundle_id: &str,
    must_be_new: bool,
    certificate_id: &str,
    device_ids: &[String],
    eligible: &[(String, String)],
    out: &mut Provisioned,
) -> Result<ProfileFile, Report> {
    let name = format!("Apparition {identifier} {}", kind.label());
    let existing = client.list(&format!("/v1/bundleIds/{bundle_id}/profiles?limit=200")).await?;
    let ours: Vec<&Value> = existing.iter().filter(|p| attr(p, "name") == name && attr(p, "profileType") == kind.profile_type()).collect();
    if !must_be_new {
        for profile in &ours {
            if attr(profile, "profileState") != "ACTIVE" {
                continue;
            }
            let Ok(data) = STANDARD.decode(attr(profile, "profileContent")) else { continue };
            if covers(&data, &request.certificate, &request.udids) {
                return Ok(ProfileFile { bundle_id: identifier.to_string(), data, reused: true });
            }
        }
    }
    // One of ours that no longer fits (a device was added, push was switched on) is replaced,
    // keeping the devices it listed that are still enabled on the team.
    let mut device_ids = device_ids.to_vec();
    for profile in &ours {
        let data = STANDARD.decode(attr(profile, "profileContent")).unwrap_or_default();
        for udid in provisioned_devices(&data) {
            if let Some((_, device)) = eligible.iter().find(|(u, _)| u.eq_ignore_ascii_case(&udid)) {
                if !device_ids.contains(device) {
                    device_ids.push(device.clone());
                }
            }
        }
    }
    for profile in ours {
        client.send(reqwest::Method::DELETE, &format!("/v1/profiles/{}", id(profile)), None).await?;
        out.changes.push(format!("Replaced the profile {name}"));
    }
    let created = client
        .send(reqwest::Method::POST, "/v1/profiles", Some(json!({"data": {
            "type": "profiles",
            "attributes": {"name": name, "profileType": kind.profile_type()},
            "relationships": {
                "bundleId": {"data": {"type": "bundleIds", "id": bundle_id}},
                "certificates": {"data": [{"type": "certificates", "id": certificate_id}]},
                "devices": {"data": device_ids.iter().map(|d| json!({"type": "devices", "id": d})).collect::<Vec<_>>()},
            },
        }})))
        .await?;
    out.changes.push(format!("Made the profile {name}"));
    let data = STANDARD.decode(attr(&created["data"], "profileContent")).context("Apple's profile came back unreadable")?;
    Ok(ProfileFile { bundle_id: identifier.to_string(), data, reused: false })
}

/// The UDIDs a profile lists.
fn provisioned_devices(profile: &[u8]) -> Vec<String> {
    apparition_signer::ProvisioningProfile::parse(profile)
        .ok()
        .and_then(|parsed| parsed.plist().get("ProvisionedDevices").and_then(Plist::as_array).cloned())
        .map(|all| all.iter().filter_map(Plist::as_string).map(str::to_string).collect())
        .unwrap_or_default()
}

/// Whether a profile lists `certificate` and every device in `udids`, and hasn't expired.
fn covers(profile: &[u8], certificate: &[u8], udids: &[String]) -> bool {
    let Ok(parsed) = apparition_signer::ProvisioningProfile::parse(profile) else { return false };
    let plist = parsed.plist();
    let has_certificate = plist
        .get("DeveloperCertificates")
        .and_then(Plist::as_array)
        .is_some_and(|all| all.iter().filter_map(Plist::as_data).any(|der| der == certificate));
    let devices = provisioned_devices(profile);
    let has_devices = udids.iter().all(|udid| devices.iter().any(|d| d.eq_ignore_ascii_case(udid)));
    let live = plist.get("ExpirationDate").and_then(Plist::as_date).is_some_and(|d| SystemTime::from(d) > SystemTime::now());
    has_certificate && has_devices && live
}

#[cfg(test)]
#[path = "asc_mock_tests.rs"]
mod mock_tests;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn key_id_comes_from_either_file_name() {
        assert_eq!(Credentials::key_id_from_file_name("AuthKey_273F2F4268.p8").as_deref(), Some("273F2F4268"));
        assert_eq!(Credentials::key_id_from_file_name("/x/ASC_Admin_AuthKey_JP6JW9DHBQ.p8").as_deref(), Some("JP6JW9DHBQ"));
        assert_eq!(Credentials::key_id_from_file_name("key.p8"), None);
        assert_eq!(Credentials::key_id_from_file_name("AuthKey_.p8"), None);
    }

    #[test]
    fn kinds() {
        assert_eq!(Kind::parse("AdHoc"), Some(Kind::AdHoc));
        assert_eq!(Kind::parse("dev"), Some(Kind::Development));
        assert_eq!(Kind::parse("appstore"), None);
        assert_eq!(Kind::AdHoc.apns_environment(), "production");
        assert_eq!(Kind::Development.apns_environment(), "sandbox");
    }

    fn test_key() -> Credentials {
        let rng = SystemRandom::new();
        let pkcs8 = EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, &rng).unwrap();
        let pem = format!("-----BEGIN PRIVATE KEY-----\n{}\n-----END PRIVATE KEY-----\n", STANDARD.encode(pkcs8.as_ref()));
        Credentials { key_id: "ABC123DEFG".into(), issuer_id: "11111111-2222-3333-4444-555555555555".into(), p8: pem.into_bytes() }
    }

    #[test]
    fn the_token_is_a_verifiable_es256_jwt() {
        use ring::signature::{ECDSA_P256_SHA256_FIXED, UnparsedPublicKey, KeyPair};
        let credentials = test_key();
        let token = credentials.token(1_000).unwrap();
        let parts: Vec<&str> = token.split('.').collect();
        assert_eq!(parts.len(), 3);
        let header: Value = serde_json::from_slice(&URL_SAFE_NO_PAD.decode(parts[0]).unwrap()).unwrap();
        let claims: Value = serde_json::from_slice(&URL_SAFE_NO_PAD.decode(parts[1]).unwrap()).unwrap();
        assert_eq!(header, json!({"alg": "ES256", "kid": "ABC123DEFG", "typ": "JWT"}));
        assert_eq!(claims["iss"], "11111111-2222-3333-4444-555555555555");
        assert_eq!(claims["aud"], "appstoreconnect-v1");
        assert_eq!(claims["exp"].as_u64().unwrap() - claims["iat"].as_u64().unwrap(), 600);
        let signature = URL_SAFE_NO_PAD.decode(parts[2]).unwrap();
        assert_eq!(signature.len(), 64, "JWT wants raw r||s, not DER");
        let public = credentials.signing_key().unwrap().public_key().as_ref().to_vec();
        UnparsedPublicKey::new(&ECDSA_P256_SHA256_FIXED, public)
            .verify(format!("{}.{}", parts[0], parts[1]).as_bytes(), &signature)
            .expect("signature verifies");
    }

    #[test]
    fn a_file_that_is_not_a_p8_is_refused_plainly() {
        let credentials = Credentials { key_id: "K".into(), issuer_id: "I".into(), p8: b"hello".to_vec() };
        assert!(credentials.token(1).is_err());
    }
}
