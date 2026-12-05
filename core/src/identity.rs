//! Signing with the user's own certificate and provisioning profiles, without an Apple ID.
//!
//! A paid developer account can make an Apple Development or Distribution certificate and
//! year-long profiles that list this headset (on the developer website, or in Xcode), export
//! the certificate as a .p12 and bring both here. Apparition then signs on its own, like
//! build-and-sign does on a Mac: no sign-in, no anisette, no 7-day limit, and no App ID or
//! certificate slots used up.
//!
//! What's kept, under `<data_dir>/signing/`:
//! - `identities/<sha1>/certificate.der` and `key.der` (PKCS#8): the .p12's certificate and
//!   private key, decrypted, so a refresh needs nobody to type the .p12 password. They sit in
//!   the app's container like the free account's key does (storage.json). The password itself
//!   is never stored.
//! - `profiles/<UUID>.mobileprovision`: the profiles as imported.

use std::{
    ffi::c_char,
    path::{Path, PathBuf},
    time::SystemTime,
};

use apparition_signer::{BundleSigningSettings, ProvisioningProfile, Signer, sign_bundle};
use isideload::sideload::{application::Application, cert_identity};
use p12_keystore::{KeyStore, KeyStoreEntry, Pkcs12ImportPolicy};
use plist::{Dictionary, Value as Plist};
use rootcause::prelude::*;
use rsa::{RsaPrivateKey, pkcs1::EncodeRsaPublicKey, pkcs8::DecodePrivateKey};
use serde_json::{Value, json};
use x509_cert::{
    Certificate,
    der::{Decode, asn1::{PrintableStringRef, Utf8StringRef}},
    name::Name,
};

use crate::{reply, text};

/// Intermediates a developer certificate may be issued by, besides the G3 that isideload
/// bundles, and the root G6 chains to. Usually the .p12 holds only the leaf certificate.
const EXTRA_CHAIN: &[&[u8]] = &[
    include_bytes!("../assets/AppleWWDRCAG4.cer"),
    include_bytes!("../assets/AppleWWDRCAG5.cer"),
    include_bytes!("../assets/AppleWWDRCAG6.cer"),
    include_bytes!("../assets/AppleRootCA-G3.cer"),
];

// MARK: Storage

fn signing_dir(data_dir: &Path) -> PathBuf {
    data_dir.join("signing")
}

fn identities_dir(data_dir: &Path) -> PathBuf {
    signing_dir(data_dir).join("identities")
}

fn profiles_dir(data_dir: &Path) -> PathBuf {
    signing_dir(data_dir).join("profiles")
}

/// A certificate with its private key.
struct Identity {
    id: String,
    certificate: Certificate,
    key: RsaPrivateKey,
}

impl Identity {
    fn load(data_dir: &Path, id: &str) -> Result<Self, Report> {
        if id.is_empty() || !id.chars().all(|c| c.is_ascii_hexdigit()) {
            bail!("bad certificate id");
        }
        let dir = identities_dir(data_dir).join(id);
        let certificate_der = std::fs::read(dir.join("certificate.der"))
            .context("That certificate isn't imported (any more)")?;
        let key = RsaPrivateKey::from_pkcs8_der(&std::fs::read(dir.join("key.der"))?)
            .map_err(|e| report!("The stored private key can't be read: {e}"))?;
        let certificate = Certificate::from_der(&certificate_der)?;
        Ok(Self { id: id.to_string(), certificate, key })
    }

    fn all(data_dir: &Path) -> Vec<Self> {
        let Ok(entries) = std::fs::read_dir(identities_dir(data_dir)) else { return Vec::new() };
        let mut identities: Vec<Self> = entries
            .filter_map(Result::ok)
            .filter_map(|entry| Self::load(data_dir, &entry.file_name().to_string_lossy()).ok())
            .collect();
        identities.sort_by_key(|identity| std::cmp::Reverse(not_after(&identity.certificate)));
        identities
    }

    fn json(&self) -> Value {
        let subject = &self.certificate.tbs_certificate.subject;
        let name = attribute(subject, COMMON_NAME).unwrap_or_else(|| "Certificate".into());
        let expires = not_after(&self.certificate);
        json!({
            "id": self.id,
            "name": name,
            "teamId": attribute(subject, ORGANIZATIONAL_UNIT),
            "teamName": attribute(subject, ORGANIZATION),
            "kind": certificate_kind(&name),
            "serialNumber": serial(&self.certificate),
            "expires": iso(expires),
            "expired": expires < SystemTime::now(),
        })
    }
}

/// The OS family an app is signed for, which decides the profiles that may sign it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Platform {
    VisionOS,
    IOS,
    TvOS,
}

impl Platform {
    /// The platform this library was built for: what Apparition signs for on the device itself.
    #[cfg(target_os = "visionos")]
    pub const THIS: Platform = Platform::VisionOS;
    #[cfg(target_os = "tvos")]
    pub const THIS: Platform = Platform::TvOS;
    #[cfg(not(any(target_os = "visionos", target_os = "tvos")))]
    pub const THIS: Platform = Platform::IOS;

    /// From lockdown's ProductType: RealityDevice14,1, AppleTV14,1, iPhone17,3, iPad16,6...
    pub fn of_product(product_type: &str) -> Platform {
        if product_type.starts_with("RealityDevice") {
            Platform::VisionOS
        } else if product_type.starts_with("AppleTV") {
            Platform::TvOS
        } else {
            Platform::IOS
        }
    }

    /// How profiles' `Platform` arrays name it.
    fn profile_names(self) -> &'static [&'static str] {
        match self {
            Platform::VisionOS => &["xrOS", "visionOS"],
            Platform::IOS => &["iOS"],
            Platform::TvOS => &["tvOS"],
        }
    }

    pub fn os_name(self) -> &'static str {
        match self {
            Platform::VisionOS => "visionOS",
            Platform::IOS => "iOS",
            Platform::TvOS => "tvOS",
        }
    }

    /// The device platforms an app's Info.plist says it's built for: CFBundleSupportedPlatforms,
    /// which every built app has, else UIDeviceFamily. Empty when it says neither.
    fn of_app(info: &Dictionary) -> Vec<Platform> {
        let list = |key| info.get(key).and_then(plist::Value::as_array).cloned().unwrap_or_default();
        let mut found: Vec<Platform> = list("CFBundleSupportedPlatforms")
            .iter()
            .filter_map(|name| match name.as_string()? {
                "iPhoneOS" => Some(Platform::IOS),
                "AppleTVOS" => Some(Platform::TvOS),
                "XROS" => Some(Platform::VisionOS),
                _ => None, // the simulators', Mac Catalyst's
            })
            .collect();
        if found.is_empty() {
            found = list("UIDeviceFamily")
                .iter()
                .filter_map(|family| match family.as_unsigned_integer()? {
                    1 | 2 => Some(Platform::IOS),
                    3 => Some(Platform::TvOS),
                    7 => Some(Platform::VisionOS),
                    _ => None,
                })
                .collect();
        }
        found.dedup();
        found
    }

    /// Whether a device of this platform runs an app built for `built`: Apple Vision Pro also
    /// runs iPhone and iPad apps.
    fn runs(self, built: Platform) -> bool {
        self == built || (self == Platform::VisionOS && built == Platform::IOS)
    }

    fn device_noun(self) -> &'static str {
        match self {
            Platform::VisionOS => "headset",
            Platform::IOS => "device",
            Platform::TvOS => "Apple TV",
        }
    }
}

/// A provisioning profile, parsed.
struct Profile {
    data: Vec<u8>,
    parsed: ProvisioningProfile,
}

impl Profile {
    fn parse(data: Vec<u8>) -> Result<Self, Report> {
        let parsed = ProvisioningProfile::parse(&data).context("This isn't a provisioning profile")?;
        Ok(Self { data, parsed })
    }

    fn all(data_dir: &Path) -> Vec<Self> {
        let Ok(entries) = std::fs::read_dir(profiles_dir(data_dir)) else { return Vec::new() };
        let mut profiles: Vec<Self> = entries
            .filter_map(Result::ok)
            .filter(|entry| entry.path().extension().is_some_and(|ext| ext == "mobileprovision"))
            .filter_map(|entry| std::fs::read(entry.path()).ok())
            .filter_map(|data| Self::parse(data).ok())
            .collect();
        profiles.sort_by(|a, b| a.name().cmp(&b.name()));
        profiles
    }

    fn plist(&self) -> &Dictionary {
        self.parsed.plist()
    }

    fn uuid(&self) -> String {
        self.plist().get("UUID").and_then(Plist::as_string).unwrap_or_default().to_string()
    }

    fn name(&self) -> String {
        self.plist().get("Name").and_then(Plist::as_string).unwrap_or("Profile").to_string()
    }

    fn team(&self) -> &str {
        self.parsed.team_id()
    }

    fn expires(&self) -> Option<SystemTime> {
        self.plist().get("ExpirationDate").and_then(Plist::as_date).map(SystemTime::from)
    }

    fn expired(&self) -> bool {
        self.expires().is_none_or(|expires| expires < SystemTime::now())
    }

    /// What follows the team prefix in `application-identifier`: `com.example.app`,
    /// `com.example.*` or `*`.
    fn app_id_pattern(&self) -> String {
        let identifier = self
            .parsed
            .entitlements()
            .get("application-identifier")
            .and_then(Plist::as_string)
            .unwrap_or_default();
        identifier.strip_prefix(&format!("{}.", self.team())).unwrap_or(identifier).to_string()
    }

    fn get_task_allow(&self) -> bool {
        self.parsed.entitlements().get("get-task-allow").and_then(Plist::as_boolean).unwrap_or(false)
    }

    fn all_devices(&self) -> bool {
        self.plist().get("ProvisionsAllDevices").and_then(Plist::as_boolean).unwrap_or(false)
    }

    fn devices(&self) -> Vec<&str> {
        self.plist()
            .get("ProvisionedDevices")
            .and_then(Plist::as_array)
            .map(|devices| devices.iter().filter_map(Plist::as_string).collect())
            .unwrap_or_default()
    }

    /// development (debuggable, so JIT works), adHoc, enterprise or appStore.
    fn kind(&self) -> &'static str {
        if self.all_devices() {
            "enterprise"
        } else if self.devices().is_empty() {
            "appStore"
        } else if self.get_task_allow() {
            "development"
        } else {
            "adHoc"
        }
    }

    fn includes(&self, udid: Option<&str>) -> Option<bool> {
        udid.map(|udid| self.all_devices() || self.devices().iter().any(|d| d.eq_ignore_ascii_case(udid)))
    }

    /// SHA-1 fingerprints of the certificates the profile allows to sign.
    fn certificate_ids(&self) -> Vec<String> {
        self.plist()
            .get("DeveloperCertificates")
            .and_then(Plist::as_array)
            .map(|certificates| certificates.iter().filter_map(Plist::as_data).map(fingerprint).collect())
            .unwrap_or_default()
    }

    /// Whether apps signed with it may run on `platform` (a tvOS-only profile can't sign for
    /// an iPhone). A profile that names no platform is taken to allow any.
    fn for_platform(&self, platform: Platform) -> bool {
        let platforms = self.platforms();
        platforms.is_empty() || platforms.iter().any(|p| platform.profile_names().contains(p))
    }

    fn platforms(&self) -> Vec<&str> {
        self.plist()
            .get("Platform")
            .and_then(Plist::as_array)
            .map(|platforms| platforms.iter().filter_map(Plist::as_string).collect())
            .unwrap_or_default()
    }

    /// The bundle ID this profile signs `original` as, if it can: an explicit App ID always
    /// renames the app to itself; a wildcard keeps `original` when it fits, or prefixes it.
    fn bundle_id_for(&self, original: &str) -> String {
        bundle_id_for(&self.app_id_pattern(), original)
    }

    fn covers(&self, bundle_id: &str) -> bool {
        covers(&self.app_id_pattern(), bundle_id)
    }

    fn json(&self, identities: &[Identity], udid: Option<&str>) -> Value {
        let certificates = self.certificate_ids();
        json!({
            "uuid": self.uuid(),
            "name": self.name(),
            "teamId": self.team(),
            "teamName": self.plist().get("TeamName").and_then(Plist::as_string),
            "appIdPattern": self.app_id_pattern(),
            "kind": self.kind(),
            "debuggable": self.get_task_allow(),
            "push": self.parsed.entitlements().get("aps-environment").and_then(Plist::as_string),
            "platforms": self.platforms(),
            "forPlatform": self.for_platform(Platform::THIS),
            "deviceCount": self.devices().len(),
            "includesDevice": self.includes(udid),
            "expires": self.expires().map(iso),
            "expired": self.expired(),
            "identityIds": identities.iter().filter(|i| certificates.contains(&i.id)).map(|i| i.id.clone()).collect::<Vec<_>>(),
        })
    }

    /// What choosing it for an app needs: which App ID it is for, and the entitlements only an
    /// explicit App ID grants ([`EXPLICIT_ONLY`]).
    fn summary(&self) -> Value {
        let entitlements = self.parsed.entitlements();
        let grants: Vec<&str> = EXPLICIT_ONLY.iter().copied()
            .filter(|key| entitlements.get(*key).and_then(Plist::as_boolean) == Some(true))
            .collect();
        json!({
            "uuid": self.uuid(), "name": self.name(), "teamId": self.team(), "appIdPattern": self.app_id_pattern(),
            "kind": self.kind(), "debuggable": self.get_task_allow(), "expires": self.expires().map(iso), "grants": grants,
            "push": entitlements.get("aps-environment").and_then(Plist::as_string),
        })
    }
}

/// The bundle ID to sign `original` under with a profile for `pattern`. An explicit App ID
/// for another app is never taken over: that installs as an update of that app, replacing it
/// (an Apple TV lost VisionVNC this way). A paid team's profile signs a mismatched bundle ID
/// anyway; a free one is refused at install (0xe8008016), which is the safer failure.
fn bundle_id_for(pattern: &str, original: &str) -> String {
    match pattern.strip_suffix('*') {
        None => original.to_string(),
        Some(prefix) if original.starts_with(prefix) => original.to_string(),
        Some(prefix) => format!("{prefix}{original}"),
    }
}

fn covers(pattern: &str, bundle_id: &str) -> bool {
    match pattern.strip_suffix('*') {
        None => pattern == bundle_id,
        Some(prefix) => bundle_id.starts_with(prefix),
    }
}

// MARK: Certificate helpers

const COMMON_NAME: &str = "2.5.4.3";
const ORGANIZATION: &str = "2.5.4.10";
const ORGANIZATIONAL_UNIT: &str = "2.5.4.11";

fn attribute(name: &Name, oid: &str) -> Option<String> {
    name.0.iter().flat_map(|rdn| rdn.0.iter()).find(|a| a.oid.to_string() == oid).and_then(|a| {
        Utf8StringRef::try_from(&a.value)
            .map(|s| s.as_str().to_string())
            .or_else(|_| PrintableStringRef::try_from(&a.value).map(|s| s.as_str().to_string()))
            .ok()
    })
}

fn not_after(certificate: &Certificate) -> SystemTime {
    certificate.tbs_certificate.validity.not_after.to_system_time()
}

fn serial(certificate: &Certificate) -> String {
    let bytes = certificate.tbs_certificate.serial_number.as_bytes();
    let hex: String = bytes.iter().map(|b| format!("{b:02X}")).collect();
    hex.trim_start_matches('0').to_string()
}

fn certificate_kind(name: &str) -> &'static str {
    if name.contains("Distribution") {
        "distribution"
    } else if name.contains("Development") || name.contains("Developer") {
        "development"
    } else {
        "other"
    }
}

fn fingerprint(der: &[u8]) -> String {
    ring::digest::digest(&ring::digest::SHA1_FOR_LEGACY_USE_ONLY, der)
        .as_ref()
        .iter()
        .map(|b| format!("{b:02X}"))
        .collect()
}

fn iso(time: SystemTime) -> String {
    plist::Date::from(time).to_xml_format()
}

/// The signer's chain up to its root, from the profile's certificates and the Apple
/// intermediates bundled with Apparition and isideload.
fn chain(certificate: &Certificate, profile: &ProvisioningProfile) -> Result<Vec<Certificate>, Report> {
    chain_with(certificate, profile.certificate_chain_der())
}

/// The certificates from `certificate` up to Apple's root, from `extra` (a profile's envelope) and
/// the ones Apparition carries.
fn chain_with(certificate: &Certificate, extra: &[Vec<u8>]) -> Result<Vec<Certificate>, Report> {
    let mut candidates: Vec<Certificate> = Vec::new();
    let bundled = [cert_identity::APPLE_WWDR_G3_CERTIFICATE_DER, cert_identity::APPLE_ROOT]
        .into_iter()
        .chain(EXTRA_CHAIN.iter().copied());
    for der in extra.iter().map(Vec::as_slice).chain(bundled) {
        if let Ok(candidate) = Certificate::from_der(der) {
            candidates.push(candidate);
        }
    }
    let mut chain = Vec::new();
    let mut issuer = certificate.tbs_certificate.issuer.clone();
    if issuer == certificate.tbs_certificate.subject {
        return Ok(chain);
    }
    loop {
        let next = candidates
            .iter()
            .find(|candidate| candidate.tbs_certificate.subject == issuer)
            .ok_or_else(|| report!("Apparition doesn't know the certificate that issued this one ({issuer})"))?
            .clone();
        let root = next.tbs_certificate.subject == next.tbs_certificate.issuer;
        issuer = next.tbs_certificate.issuer.clone();
        if chain.contains(&next) {
            bail!("certificate chain contains a cycle");
        }
        chain.push(next);
        if root || chain.len() > 8 {
            return Ok(chain);
        }
    }
}

/// The profile's entitlements made concrete for `bundle_id`: wildcard App IDs and keychain
/// groups become the bundle's own, and any other wildcard (associated domains, iCloud
/// containers a wildcard profile allows) is left out, since a signature can't claim it.
/// The entitlements an app (an .app folder or an IPA) was last signed with, which for an app
/// to sideload are the ones it asks for. None when unsigned or unreadable.
pub(crate) fn app_entitlements(app: &Path) -> Option<Dictionary> {
    if app.is_dir() {
        return signed_entitlements(app);
    }
    let mut zip = zip::ZipArchive::new(std::fs::File::open(app).ok()?).ok()?;
    let names: Vec<String> = zip.file_names().filter_map(|name| name.ok().map(|n| n.into_owned())).collect();
    let mut read = |name: &str| {
        let mut data = Vec::new();
        std::io::Read::read_to_end(&mut zip.by_name(name).ok()?, &mut data).ok()?;
        Some(data)
    };
    let info_name = main_info_plist(&names)?;
    let info: Dictionary = plist::from_bytes(&read(info_name)?).ok()?;
    let folder = info_name.strip_suffix("Info.plist")?;
    let executable = read(&format!("{folder}{}", info.get("CFBundleExecutable")?.as_string()?))?;
    plist::from_bytes(entitlements_xml(&executable)?).ok()
}

/// Payload/<name>.app/Info.plist in an IPA, not an extension's or a framework's deeper down.
fn main_info_plist(names: &[String]) -> Option<&String> {
    names.iter().find(|n| n.starts_with("Payload/") && n.matches('/').count() == 2 && n.ends_with(".app/Info.plist"))
}

/// The main app's Info.plist, from an .app folder or an IPA.
fn app_info(app: &Path) -> Option<Dictionary> {
    if app.is_dir() {
        return plist::from_file(app.join("Info.plist")).ok();
    }
    let mut zip = zip::ZipArchive::new(std::fs::File::open(app).ok()?).ok()?;
    let names: Vec<String> = zip.file_names().filter_map(|name| name.ok().map(|n| n.into_owned())).collect();
    let mut data = Vec::new();
    std::io::Read::read_to_end(&mut zip.by_name(main_info_plist(&names)?).ok()?, &mut data).ok()?;
    plist::from_bytes(&data).ok()
}

/// What an IPA's main app calls itself, for listing an app picked from a file: `{bundleId, name,
/// version}`. Fails for a zip that holds no app.
pub fn app_summary(ipa: &Path) -> Result<Value, Report> {
    let info = app_info(ipa).ok_or_else(|| report!("This file holds no app: it has no Payload/<name>.app/Info.plist"))?;
    let string = |key: &str| info.get(key).and_then(Plist::as_string).filter(|s| !s.is_empty()).map(str::to_string);
    let bundle_id = string("CFBundleIdentifier").ok_or_else(|| report!("This app's Info.plist has no bundle identifier"))?;
    Ok(json!({
        "bundleId": bundle_id,
        "name": string("CFBundleDisplayName").or_else(|| string("CFBundleName")).unwrap_or_else(|| bundle_id.clone()),
        "version": string("CFBundleShortVersionString").or_else(|| string("CFBundleVersion")).unwrap_or_default(),
    }))
}

/// Reads the name, version and bundle identifier of the app in the IPA at `path`.
/// Returns `{ok, bundleId, name, version}`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn apparition_app_info(path: *const c_char) -> *mut c_char {
    reply((|| app_summary(&PathBuf::from(unsafe { text(path) }?)))())
}

/// Whether `app` is a watchOS app on its own (an IPA whose main app is the Watch app), rather
/// than an iPhone app that carries one.
pub fn is_watch_only(app: &Path) -> bool {
    let Some(info) = app_info(app) else { return false };
    let list = |key| info.get(key).and_then(plist::Value::as_array).cloned().unwrap_or_default();
    let platforms = list("CFBundleSupportedPlatforms");
    if !platforms.is_empty() {
        return platforms.iter().all(|p| p.as_string() == Some("WatchOS"));
    }
    let family = list("UIDeviceFamily");
    !family.is_empty() && family.iter().all(|f| f.as_unsigned_integer() == Some(4))
}

/// Refuses an app built only for other devices than `platform`'s, before signing it spends one of
/// a free team's App IDs on something that can't install. An app that doesn't say is let through.
pub fn check_app_platform(app: &Path, platform: Platform) -> Result<(), Report> {
    if is_watch_only(app) {
        if platform == Platform::IOS {
            return Ok(());
        }
        bail!("This is an Apple Watch app. Install it through an iPhone with the Watch paired, not on {}", platform.os_name());
    }
    let built = app_info(app).map(|info| Platform::of_app(&info)).unwrap_or_default();
    if built.is_empty() || built.iter().any(|&b| platform.runs(b)) {
        return Ok(());
    }
    let names: Vec<&str> = built.iter().map(|b| b.os_name()).collect();
    bail!(
        "This app is built for {}, not {}: look for its {} version, often a separate IPA",
        names.join(" and "),
        platform.os_name(),
        platform.os_name()
    )
}

/// Refuses an app whose `MinimumOSVersion` is newer than the device runs, before signing spends
/// one of a free team's App IDs on something installd then turns down (Apparition 1.0.0 needs
/// iOS 26, and an iPhone XS stops at iOS 18). Compared only when the app is built for the device's
/// own OS, since an iPad app on Apple Vision Pro names an iOS version, and when both versions read
/// as numbers. Anything else is let through, for installd to judge.
pub fn check_app_os(app: &Path, product_type: &str, os_version: &str) -> Result<(), Report> {
    let platform = Platform::of_product(product_type);
    let Some(info) = app_info(app) else { return Ok(()) };
    if !Platform::of_app(&info).contains(&platform) {
        return Ok(());
    }
    let Some(minimum) = info.get("MinimumOSVersion").and_then(Plist::as_string) else { return Ok(()) };
    let (Some(needed), Some(running)) = (version_parts(minimum), version_parts(os_version)) else { return Ok(()) };
    if !newer(&needed, &running) {
        return Ok(());
    }
    let os = platform.os_name();
    bail!(
        "This app needs {os} {minimum} or later, and this {} runs {os} {os_version}. Look for a version of it that supports {os} {os_version}",
        platform.device_noun()
    )
}

/// "17.4.1" as [17, 4, 1]; None for anything that isn't dotted numbers.
fn version_parts(version: &str) -> Option<Vec<u32>> {
    let parts: Option<Vec<u32>> = version.trim().split('.').map(|part| part.parse().ok()).collect();
    parts.filter(|parts| !parts.is_empty())
}

/// Whether version `a` is newer than `b`, a missing part counting as 0 (17 is 17.0.0).
fn newer(a: &[u32], b: &[u32]) -> bool {
    let at = |parts: &[u32], i: usize| parts.get(i).copied().unwrap_or(0);
    (0..a.len().max(b.len())).map(|i| at(a, i).cmp(&at(b, i))).find(|o| o.is_ne()) == Some(std::cmp::Ordering::Greater)
}

/// The entitlements an app was last signed with, from its main executable's code signature.
/// None for an unsigned app or one this can't read.
fn signed_entitlements(bundle_dir: &Path) -> Option<Dictionary> {
    let info: Dictionary = plist::from_file(bundle_dir.join("Info.plist")).ok()?;
    let executable = std::fs::read(bundle_dir.join(info.get("CFBundleExecutable")?.as_string()?)).ok()?;
    let xml = entitlements_xml(&executable)?;
    plist::from_bytes(xml).ok()
}

/// The XML entitlements blob of a Mach-O's LC_CODE_SIGNATURE (the first slice of a fat binary).
fn entitlements_xml(file: &[u8]) -> Option<&[u8]> {
    let be = |at: usize| file.get(at..at + 4).map(|b| u32::from_be_bytes(b.try_into().unwrap()));
    let le = |at: usize| file.get(at..at + 4).map(|b| u32::from_le_bytes(b.try_into().unwrap()));
    let base = match be(0)? {
        0xcafe_babe => be(8 + 8)? as usize, // fat_arch[0].offset
        _ => 0,
    };
    if le(base)? != 0xfeed_facf {
        return None;
    }
    let commands = le(base + 16)? as usize;
    let mut at = base + 32;
    for _ in 0..commands {
        let (command, size) = (le(at)?, le(at + 4)? as usize);
        if command == 0x1d {
            // LC_CODE_SIGNATURE: a superblob of big-endian (type, offset) entries.
            let blob = base + le(at + 8)? as usize;
            if be(blob)? != 0xfade_0cc0 {
                return None;
            }
            for index in 0..be(blob + 8)? as usize {
                let offset = blob + be(blob + 12 + index * 8 + 4)? as usize;
                if be(offset)? == 0xfade_7171 {
                    let length = be(offset + 4)? as usize;
                    return file.get(offset + 8..offset + length);
                }
            }
            return None;
        }
        at += size.max(8);
    }
    None
}

/// Whether the profile lets an app use this keychain group (`TEAM.*` covers `TEAM.<anything>`).
fn keychain_group_allowed(profile_groups: &[Plist], group: &str) -> bool {
    profile_groups.iter().filter_map(Plist::as_string).any(|allowed| match allowed.strip_suffix('*') {
        Some(prefix) => group.starts_with(prefix),
        None => group == allowed,
    })
}

/// The entitlements to sign `bundle_id` with: the profile's, made concrete. `existing` is
/// what the app was signed with before: its keychain groups are kept when the profile allows
/// them, so a re-signed app (Apparition itself, or one first installed by Xcode or
/// build-and-sign) still finds its Keychain items.
fn entitlements_for(profile: &Profile, bundle_id: &str, existing: Option<&Dictionary>) -> Dictionary {
    let team = profile.team();
    // An explicit App ID signs only as itself: a paid profile lets the bundle ID differ
    // (bundle_id_for keeps the app's own), but application-identifier must still be the
    // profile's, or installd finds no valid profile (0xe8008015).
    let pattern = profile.app_id_pattern();
    let concrete = if pattern.ends_with('*') { format!("{team}.{bundle_id}") } else { format!("{team}.{pattern}") };
    let kept_groups = existing
        .and_then(|e| e.get("keychain-access-groups")?.as_array().cloned())
        .filter(|groups| !groups.is_empty())
        .filter(|groups| {
            let allowed = profile.parsed.entitlements().get("keychain-access-groups").and_then(Plist::as_array);
            allowed.is_some_and(|allowed| {
                groups.iter().all(|g| g.as_string().is_some_and(|g| keychain_group_allowed(allowed, g)))
            })
        });
    let mut entitlements = Dictionary::new();
    for (key, value) in profile.parsed.entitlements() {
        let value = match (key.as_str(), value) {
            ("application-identifier", _) => Plist::String(concrete.clone()),
            ("com.apple.developer.team-identifier", _) => Plist::String(team.to_string()),
            ("keychain-access-groups", _) if kept_groups.is_some() => Plist::Array(kept_groups.clone().unwrap()),
            ("keychain-access-groups", Plist::Array(groups)) => Plist::Array(
                groups
                    .iter()
                    .filter_map(Plist::as_string)
                    .map(|group| if group.ends_with('*') { concrete.clone() } else { group.to_string() })
                    .map(Plist::String)
                    .collect(),
            ),
            (_, Plist::String(text)) if text.contains('*') => continue,
            (_, Plist::Array(items)) => {
                let kept: Vec<Plist> = items
                    .iter()
                    .filter(|item| !item.as_string().is_some_and(|text| text.contains('*')))
                    .cloned()
                    .collect();
                if kept.is_empty() {
                    continue;
                }
                Plist::Array(kept)
            }
            (_, other) => other.clone(),
        };
        entitlements.insert(key.clone(), value);
    }
    sorted(entitlements)
}

/// DER entitlements must list keys in order, or the OS ignores them all ("invalid
/// entitlements blob"). Apple's own profiles list them unsorted; the free account's few keys
/// happen to be in order already.
fn sorted(dictionary: Dictionary) -> Dictionary {
    let mut entries: Vec<(String, Plist)> = dictionary.into_iter().collect();
    entries.sort_by(|a, b| a.0.cmp(&b.0));
    entries
        .into_iter()
        .map(|(key, value)| match value {
            Plist::Dictionary(inner) => (key, Plist::Dictionary(sorted(inner))),
            other => (key, other),
        })
        .collect()
}

/// The imported certificates and profiles, as `apparition_signing_list` returns them.
pub fn list(data_dir: &Path, udid: Option<&str>) -> Value {
    let identities = Identity::all(data_dir);
    let profiles = Profile::all(data_dir);
    json!({
        "identities": identities.iter().map(Identity::json).collect::<Vec<_>>(),
        "profiles": profiles.iter().map(|p| p.json(&identities, udid)).collect::<Vec<_>>(),
    })
}

pub(crate) unsafe fn optional(pointer: *const c_char) -> Result<Option<String>, Report> {
    if pointer.is_null() {
        return Ok(None);
    }
    Ok(Some(unsafe { text(pointer) }?).filter(|s| !s.is_empty()))
}

// MARK: C ABI

/// The imported certificates and profiles: `{ok, identities: [{id, name, teamId, teamName,
/// kind, serialNumber, expires, expired}], profiles: [{uuid, name, teamId, appIdPattern, kind,
/// debuggable, platforms, deviceCount, includesDevice, expires, expired, identityIds}]}`.
/// `udid` (may be NULL) fills in `includesDevice`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn apparition_signing_list(data_dir: *const c_char, udid: *const c_char) -> *mut c_char {
    reply((|| {
        let data_dir = PathBuf::from(unsafe { text(data_dir) }?);
        let udid = unsafe { optional(udid) }?;
        Ok(list(&data_dir, udid.as_deref()))
    })())
}

/// Imports the certificate and private key from a .p12 (as exported from Keychain Access or
/// Xcode). The password opens the file and is then forgotten. Returns `{ok, identity}`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn apparition_identity_import(
    data_dir: *const c_char,
    p12_path: *const c_char,
    password: *const c_char,
) -> *mut c_char {
    reply((|| {
        import_identity(&PathBuf::from(unsafe { text(data_dir) }?), &std::fs::read(unsafe { text(p12_path) }?)?, unsafe { text(password) }?)
    })())
}

/// Imports a .p12's certificate and key into `data_dir`; the password is dropped once it has
/// opened the file. Returns `{identity}`.
pub fn import_identity(data_dir: &Path, p12: &[u8], password: String) -> Result<Value, Report> {
        let store = KeyStore::from_pkcs12(p12, &password, Pkcs12ImportPolicy::Relaxed).map_err(|error| {
            report!("Can't open the .p12: {error:?}. Check the password; it is the one chosen when the certificate was exported.")
        })?;
        drop(password);

        let (_, keys) = store
            .private_key_chain()
            .ok_or_else(|| report!("The .p12 has no private key. Export the certificate together with its key (in Keychain Access, from My Certificates)."))?;
        let key = RsaPrivateKey::from_pkcs8_der(keys.key().as_der())
            .map_err(|_| report!("The .p12's key isn't an RSA key, which Apple code signing certificates use"))?;
        let public = key.to_public_key().to_pkcs1_der()?;

        // The leaf is whichever certificate holds the key's public half.
        let mut certificates: Vec<Vec<u8>> = keys.certs().iter().map(|c| c.as_der().to_vec()).collect();
        for (_, entry) in store.entries() {
            if let KeyStoreEntry::Certificate(certificate) = entry {
                certificates.push(certificate.as_der().to_vec());
            }
        }
        let leaf = certificates
            .iter()
            .find(|der| {
                Certificate::from_der(der).ok().is_some_and(|c| {
                    c.tbs_certificate.subject_public_key_info.subject_public_key.raw_bytes() == public.as_bytes()
                })
            })
            .cloned()
            .ok_or_else(|| report!("None of the .p12's certificates belongs to its private key"))?;
        let certificate = Certificate::from_der(&leaf)?;
        let issuer = attribute(&certificate.tbs_certificate.issuer, COMMON_NAME).unwrap_or_default();
        if !issuer.contains("Apple Worldwide Developer Relations") {
            bail!("This isn't an Apple developer certificate (it was issued by \"{issuer}\")");
        }
        if not_after(&certificate) < SystemTime::now() {
            bail!("This certificate expired on {}", iso(not_after(&certificate)));
        }

        let id = fingerprint(&leaf);
        let dir = identities_dir(data_dir).join(&id);
        std::fs::create_dir_all(&dir)?;
        std::fs::write(dir.join("certificate.der"), &leaf)?;
        std::fs::write(dir.join("key.der"), keys.key().as_der())?;
        tracing::info!("imported a signing certificate");
        Ok(json!({ "identity": Identity::load(data_dir, &id)?.json() }))
}

/// Deletes an imported certificate and its key. Returns `{ok}`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn apparition_identity_delete(data_dir: *const c_char, id: *const c_char) -> *mut c_char {
    reply((|| {
        let data_dir = PathBuf::from(unsafe { text(data_dir) }?);
        let id = unsafe { text(id) }?;
        if id.is_empty() || !id.chars().all(|c| c.is_ascii_hexdigit()) {
            bail!("bad certificate id");
        }
        std::fs::remove_dir_all(identities_dir(&data_dir).join(id))?;
        Ok(json!({}))
    })())
}

/// Imports a .mobileprovision (replacing one with the same UUID). Returns `{ok, profile}`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn apparition_profile_import(
    data_dir: *const c_char,
    path: *const c_char,
    udid: *const c_char,
) -> *mut c_char {
    reply((|| {
        let udid = unsafe { optional(udid) }?;
        import_profile(&PathBuf::from(unsafe { text(data_dir) }?), std::fs::read(unsafe { text(path) }?)?, udid.as_deref())
    })())
}

/// Imports a .mobileprovision's bytes (replacing one with the same UUID). Returns `{profile}`.
pub fn import_profile(data_dir: &Path, data: Vec<u8>, udid: Option<&str>) -> Result<Value, Report> {
        let profile = Profile::parse(data)?;
        let uuid = profile.uuid();
        if uuid.is_empty() || !uuid.chars().all(|c| c.is_ascii_hexdigit() || c == '-') {
            bail!("The profile has no valid UUID");
        }
        let dir = profiles_dir(data_dir);
        std::fs::create_dir_all(&dir)?;
        std::fs::write(dir.join(format!("{uuid}.mobileprovision")), &profile.data)?;
        Ok(json!({ "profile": profile.json(&Identity::all(data_dir), udid) }))
}

/// Deletes an imported profile. Returns `{ok}`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn apparition_profile_delete(data_dir: *const c_char, uuid: *const c_char) -> *mut c_char {
    reply((|| {
        let data_dir = PathBuf::from(unsafe { text(data_dir) }?);
        let uuid = unsafe { text(uuid) }?;
        if uuid.is_empty() || !uuid.chars().all(|c| c.is_ascii_hexdigit() || c == '-') {
            bail!("bad profile UUID");
        }
        std::fs::remove_file(profiles_dir(&data_dir).join(format!("{uuid}.mobileprovision")))?;
        Ok(json!({}))
    })())
}

/// Signs the app or IPA at `app_path` with an imported certificate, choosing for the app and
/// each extension an imported profile that allows the certificate, lists `udid`, hasn't
/// expired and covers the bundle ID (an explicit App ID matching the app first, then the
/// narrowest wildcard; `profile_uuid`, when given, is used for the main app instead).
/// `previous_app` (nullable) is a signed .app whose keychain groups to keep, for an app that
/// is unsigned now but replaces one already installed (Apparition updating itself); without
/// it they come from `app_path`'s own signature.
/// Returns `{ok, signedPath, bundleId, profile, expires, debuggable, strippedExtensions}`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn apparition_sign_offline(
    data_dir: *const c_char,
    app_path: *const c_char,
    identity_id: *const c_char,
    profile_uuid: *const c_char,
    udid: *const c_char,
    strip_extensions: bool,
    previous_app: *const c_char,
) -> *mut c_char {
    reply((|| {
        let chosen = unsafe { optional(profile_uuid) }?;
        let previous = unsafe { optional(previous_app) }?.map(PathBuf::from);
        sign_offline(
            &PathBuf::from(unsafe { text(data_dir) }?),
            PathBuf::from(unsafe { text(app_path) }?),
            &unsafe { text(identity_id) }?,
            chosen.as_deref(),
            &unsafe { text(udid) }?,
            strip_extensions,
            previous.as_deref(),
            Platform::THIS,
        )
    })())
}

/// `apparition_sign_offline` with `hint` (JSON [`ProfileHint`], nullable) naming the profile for
/// the main app: the one the build was made for, or the one chosen at review.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn apparition_sign_offline_hinted(
    data_dir: *const c_char,
    app_path: *const c_char,
    identity_id: *const c_char,
    hint: *const c_char,
    udid: *const c_char,
    strip_extensions: bool,
    previous_app: *const c_char,
) -> *mut c_char {
    reply((|| {
        let hint = ProfileHint::parse(&unsafe { optional(hint) }?.unwrap_or_default())?;
        let previous = unsafe { optional(previous_app) }?.map(PathBuf::from);
        sign_offline_hinted(
            &PathBuf::from(unsafe { text(data_dir) }?),
            PathBuf::from(unsafe { text(app_path) }?),
            &unsafe { text(identity_id) }?,
            None,
            hint.as_ref(),
            &unsafe { text(udid) }?,
            strip_extensions,
            previous.as_deref(),
            None,
            Platform::THIS,
        )
    })())
}

/// Resolve the exact identity and extension coverage without signing or registering anything.
pub fn offline_install_plan(data_dir: &Path, app_path: PathBuf, identity_id: &str, udid: &str, platform: Platform) -> Result<Value, Report> {
    offline_install_plan_hinted(data_dir, app_path, identity_id, udid, None, platform)
}

/// `offline_install_plan` for an app that should be signed with `hint`'s profile. The reply has
/// the profile it resolves to (`profile`, with `source`: `hint` or `automatic`) and every profile
/// this certificate could sign it with on this device (`profiles`, each with its own `target`
/// and `supportedExtensions`), so a person can see what an App ID is for and pick another.
pub fn offline_install_plan_hinted(data_dir: &Path, app_path: PathBuf, identity_id: &str, udid: &str, hint: Option<&ProfileHint>, platform: Platform) -> Result<Value, Report> {
    check_app_platform(&app_path, platform)?;
    let identity = Identity::load(data_dir, identity_id)?;
    if not_after(&identity.certificate) < SystemTime::now() { bail!("The signing certificate has expired"); }
    let usable = usable_profiles(data_dir, &identity, udid, platform);
    let app = Application::new(app_path.clone())?;
    let original = app.main_bundle_id()?;
    let asked = signed_entitlements(&app.bundle.bundle_dir);
    if usable.is_empty() { bail!("No imported profile can sign this app on this device"); }
    let (main, source) = resolve_profile(&usable, &original, asked.as_ref(), hint)?;
    let inventory = crate::install_plan::inspect(&app_path)?;
    let option = |profile: &Profile| {
        let target = profile.bundle_id_for(&original);
        let supported: Vec<String> = inventory.extensions.iter().filter(|e| {
            let Some(suffix) = e.id.strip_prefix(&original).filter(|s| s.starts_with('.')) else { return false };
            let child = format!("{target}{suffix}");
            usable.iter().any(|p| p.covers(&child))
        }).map(|e| e.id.clone()).collect();
        let mut summary = profile.summary();
        summary["target"] = json!(target);
        summary["supportedExtensions"] = json!(supported);
        summary
    };
    let mut profile = option(main);
    profile["source"] = json!(source);
    Ok(json!({
        "target": profile["target"], "team": main.team(), "supportedExtensions": profile["supportedExtensions"],
        "profile": profile, "profiles": usable.iter().map(option).collect::<Vec<_>>(),
    }))
}

/// Profiles `identity` may sign with on the device `udid`: not expired, not App Store, for the platform, listing it.
fn usable_profiles(data_dir: &Path, identity: &Identity, udid: &str, platform: Platform) -> Vec<Profile> {
    Profile::all(data_dir).into_iter()
        .filter(|p| p.certificate_ids().contains(&identity.id))
        .filter(|p| !p.expired() && p.kind() != "appStore" && p.for_platform(platform) && p.includes(Some(udid)) == Some(true))
        .collect()
}

/// The profile an app should be signed with, when someone knows: the one its build was made for
/// (`apparition build --unsigned` writes it from the conf's `DEV_PROFILE_PATH`), or the one a
/// person picked in the install review. An unsigned build has no signature to guess from, so
/// without it [`best_profile`] can't tell that the app needs an explicit App ID's entitlements.
#[derive(Debug, Clone, Default, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProfileHint {
    pub uuid: Option<String>,
    pub name: Option<String>,
    /// What follows the team in `application-identifier`: matches a renewed profile, whose UUID is new.
    pub app_id_pattern: Option<String>,
    pub team: Option<String>,
    /// The keychain groups the Mac would sign with (the profile's own, a wildcard's `TEAM.*`),
    /// kept when the app has no signature of its own to take them from.
    pub keychain_groups: Option<Vec<String>>,
    /// A preference, not a requirement: the App ID of the copy already installed. When no profile
    /// matches it, the best match is used instead of failing. Matching it is reported as `installed`.
    pub soft: Option<bool>,
}

impl ProfileHint {
    pub fn parse(text: &str) -> Result<Option<Self>, Report> {
        if text.trim().is_empty() { return Ok(None); }
        let hint: Self = serde_json::from_str(text).map_err(|e| report!("bad profile hint: {e}"))?;
        Ok((hint.uuid.is_some() || hint.app_id_pattern.is_some()).then_some(hint))
    }
}

/// `hint`'s profile among `usable`: by UUID, else the newest debuggable one for the same App ID
/// and team. A hint for another team (this device signs with a different certificate) is
/// ignored; one for this team that matches nothing is an error, never a silent substitute.
/// Without a hint, [`best_profile`]. Returns the profile and `hint` or `automatic`.
fn resolve_profile<'a>(usable: &'a [Profile], original: &str, asked: Option<&Dictionary>, hint: Option<&ProfileHint>) -> Result<(&'a Profile, &'static str), Report> {
    if let Some(hint) = hint {
        if let Some(found) = hint.uuid.as_deref().and_then(|uuid| usable.iter().find(|p| p.uuid() == uuid)) {
            return Ok((found, "hint"));
        }
        let team_ok = |p: &Profile| hint.team.as_deref().is_none_or(|team| p.team() == team);
        let soft = hint.soft == Some(true);
        if usable.iter().any(|p| team_ok(p)) {
            if let Some(pattern) = &hint.app_id_pattern
                && let Some(found) = usable.iter().filter(|p| team_ok(p) && &p.app_id_pattern() == pattern).max_by_key(|p| (p.get_task_allow(), p.expires()))
            {
                return Ok((found, if soft { "installed" } else { "hint" }));
            }
            if !soft { bail!(
                "This app is signed with the profile {}{}, which isn't imported here or doesn't list this device. Send it from the Mac with Signing on devices, or choose another profile in Review Install Options.",
                hint.name.as_deref().or(hint.uuid.as_deref()).unwrap_or("it was built for"),
                hint.app_id_pattern.as_deref().map(|p| format!(" (App ID {p})")).unwrap_or_default()
            ); }
        }
    }
    best_profile(usable, original, asked).map(|p| (p, "automatic")).ok_or_else(|| report!("No imported profile can sign this app on this device"))
}

/// See `apparition_sign_offline`.
pub fn sign_offline(
    data_dir: &Path,
    app_path: PathBuf,
    identity_id: &str,
    chosen: Option<&str>,
    udid: &str,
    strip_extensions: bool,
    previous_app: Option<&Path>,
    platform: Platform,
) -> Result<Value, Report> {
    sign_offline_keeping(data_dir, app_path, identity_id, chosen, udid, strip_extensions, previous_app, None, platform)
}

/// `sign_offline`, with `previous` standing for the entitlements the app had before: its
/// keychain groups are kept when the profile allows them. `apparition build` passes the
/// profile's own, so a fresh build keeps the groups `build-and-sign` signed it with (a
/// wildcard profile's `TEAM.*`) and with them the Keychain items its earlier builds saved.
#[allow(clippy::too_many_arguments)]
pub fn sign_offline_keeping(
    data_dir: &Path,
    app_path: PathBuf,
    identity_id: &str,
    chosen: Option<&str>,
    udid: &str,
    strip_extensions: bool,
    previous_app: Option<&Path>,
    previous: Option<Dictionary>,
    platform: Platform,
) -> Result<Value, Report> {
    sign_offline_hinted(data_dir, app_path, identity_id, chosen, None, udid, strip_extensions, previous_app, previous, platform)
}

/// `sign_offline_keeping`, with `hint` naming the profile when `chosen` doesn't (see [`ProfileHint`]).
#[allow(clippy::too_many_arguments)]
pub fn sign_offline_hinted(
    data_dir: &Path,
    app_path: PathBuf,
    identity_id: &str,
    chosen: Option<&str>,
    hint: Option<&ProfileHint>,
    udid: &str,
    strip_extensions: bool,
    previous_app: Option<&Path>,
    previous: Option<Dictionary>,
    platform: Platform,
) -> Result<Value, Report> {
        check_app_platform(&app_path, platform)?;
        let identity = Identity::load(data_dir, identity_id)?;
        if not_after(&identity.certificate) < SystemTime::now() {
            bail!("The certificate expired on {}; import a new one", iso(not_after(&identity.certificate)));
        }

        // Profiles this certificate may sign with on this device.
        let usable = usable_profiles(data_dir, &identity, udid, platform);
        if usable.is_empty() {
            bail!(
                "No imported profile can sign with this certificate for this {}. Import a development, ad hoc or enterprise profile for {} that includes the certificate and this device (UDID {udid}).",
                platform.device_noun(),
                platform.os_name()
            );
        }

        let mut app = Application::new(app_path)?;
        let original = app.main_bundle_id()?;
        // Read before anything is re-signed: what the app asks for, and what it had last time.
        let asked = signed_entitlements(&app.bundle.bundle_dir);
        let mut previous = previous.or_else(|| signed_entitlements(previous_app.unwrap_or(&app.bundle.bundle_dir)));

        let main = match &chosen {
            Some(uuid) => usable
                .iter()
                .find(|p| &p.uuid() == uuid)
                .ok_or_else(|| report!("The chosen profile can't sign with this certificate on this headset"))?,
            None => {
                let (main, source) = resolve_profile(&usable, &original, asked.as_ref(), hint)?;
                // An unsigned build keeps the keychain groups the Mac would have signed it with.
                if source == "hint" && previous.is_none()
                    && let Some(groups) = hint.and_then(|h| h.keychain_groups.clone()).filter(|g| !g.is_empty())
                {
                    let mut kept = Dictionary::new();
                    kept.insert("keychain-access-groups".into(), Plist::Array(groups.into_iter().map(Plist::String).collect()));
                    previous = Some(kept);
                }
                main
            }
        };
        let main_id = main.bundle_id_for(&original);
        if main_id != original {
            app.update_bundle_id(&original, &main_id)?;
        }
        app.bundle.write_info()?;
        for extension in app.bundle.app_extensions_mut() {
            extension.write_info()?;
        }
        for watch in app.bundle.watch_apps_mut() {
            watch.write_info()?;
            for extension in watch.app_extensions_mut() {
                extension.write_info()?;
            }
        }

        // Every extension, PlugIns/ and ExtensionKit's Extensions/, gets a profile covering its
        // (renamed) ID when one is imported. One no profile covers is removed when the caller asks
        // for that, else it's signed with the app's own profile and entitlements, as build-and-sign
        // did: a paid team's profile signs a mismatched bundle ID (see `bundle_id_for`), so an
        // explicit App ID's profile carries its broadcast extension too (Longwave's
        // pro.longwave.app.broadcast under pro.longwave.app).
        let mut extensions: Vec<(PathBuf, String)> = app
            .bundle
            .app_extensions()
            .iter()
            .filter_map(|e| Some((e.bundle_dir.clone(), e.bundle_identifier()?.to_string())))
            .collect();
        extensions.extend(rename_extensionkit(&app.bundle.bundle_dir, &original, &main_id)?);
        let mut by_bundle: Vec<(String, &Profile, Option<Dictionary>)> = Vec::new();
        let mut stripped = Vec::new();
        for (dir, id) in extensions {
            let profile = if main.covers(&id) { Some(main) } else { best_profile(&usable, &id, None).filter(|p| p.covers(&id)) };
            match profile {
                Some(profile) => by_bundle.push((id, profile, signed_entitlements(&dir))),
                None if strip_extensions => {
                    std::fs::remove_dir_all(&dir)?;
                    stripped.push(dir.file_name().unwrap_or_default().to_string_lossy().to_string());
                }
                None => {
                    tracing::info!("no imported profile covers the extension {id}; signing it with the app's profile");
                    by_bundle.push((id, main, signed_entitlements(&dir)));
                }
            }
        }
        // A watch app and its own extensions go together: one no profile covers takes the whole
        // watch app with it. Its profile must list the Watch as well as this device.
        for watch in app.bundle.watch_apps() {
            let bundles: Vec<(PathBuf, String)> = std::iter::once(watch)
                .chain(watch.app_extensions())
                .filter_map(|b| Some((b.bundle_dir.clone(), b.bundle_identifier()?.to_string())))
                .collect();
            let profiles: Vec<Option<&Profile>> = bundles
                .iter()
                .map(|(_, id)| if main.covers(id) { Some(main) } else { best_profile(&usable, id, None).filter(|p| p.covers(id)) })
                .collect();
            match profiles.iter().position(Option::is_none) {
                None => {
                    for ((dir, id), profile) in bundles.into_iter().zip(profiles) {
                        by_bundle.push((id, profile.unwrap(), signed_entitlements(&dir)));
                    }
                }
                Some(_) if strip_extensions => {
                    std::fs::remove_dir_all(&watch.bundle_dir)?;
                    stripped.push(watch.bundle_dir.file_name().unwrap_or_default().to_string_lossy().to_string());
                }
                Some(missing) => bail!(
                    "No imported profile covers the watch app's {}. Import one for it that lists the Watch, use a wildcard profile, or turn on removing extensions.",
                    bundles[missing].1
                ),
            }
        }
        let watch_dir = app.bundle.bundle_dir.join("Watch");
        if watch_dir.is_dir() && std::fs::read_dir(&watch_dir)?.next().is_none() {
            std::fs::remove_dir(&watch_dir)?;
        }

        let certificate_chain = chain(&identity.certificate, &main.parsed)?;
        let signer = Signer::new(identity.key.clone(), identity.certificate.clone(), certificate_chain)?;
        let mut settings =
            BundleSigningSettings::new(main.team(), entitlements_for(main, &main_id, previous.as_ref()), Some(&signer));
        settings.embedded_mobileprovision = Some(&main.data);
        for (id, profile, previous) in &by_bundle {
            settings.embedded_mobileprovisions_by_bundle_id.insert(id.clone(), &profile.data);
            settings.entitlements_by_bundle_id.insert(id.clone(), entitlements_for(profile, id, previous.as_ref()));
        }
        sign_bundle(&app.bundle.bundle_dir, &settings).context("Signing failed")?;
        tracing::info!("signed offline with profile {}", main.uuid());

        Ok(json!({
            "signedPath": app.bundle.bundle_dir.to_string_lossy(),
            "bundleId": main_id,
            "profile": main.uuid(),
            "profileName": main.name(),
            "expires": main.expires().map(iso),
            "debuggable": main.get_task_allow(),
            "strippedExtensions": stripped,
        }))
}

/// Signs loose Mach-O files (a live patch's dylibs) in place with an imported certificate, its
/// chain taken from the imported profile `profile_uuid`, as `build-and-sign --sign-dylib` does.
pub fn sign_code(data_dir: &Path, identity_id: &str, profile_uuid: &str, files: &[PathBuf]) -> Result<(), Report> {
    let identity = Identity::load(data_dir, identity_id)?;
    if not_after(&identity.certificate) < SystemTime::now() {
        bail!("The certificate expired on {}; import a new one", iso(not_after(&identity.certificate)));
    }
    let profile = Profile::all(data_dir).into_iter().find(|p| p.uuid() == profile_uuid)
        .ok_or_else(|| report!("The profile to sign with isn't imported"))?;
    let signer = Signer::new(identity.key.clone(), identity.certificate.clone(), chain(&identity.certificate, &profile.parsed)?)?;
    for file in files {
        apparition_signer::sign_macho(file, profile.team(), &signer).context(format!("Signing {} failed", file.display()))?;
    }
    Ok(())
}

/// Signs a Mac app in place with an imported certificate, as `build-and-sign` signs a macOS
/// build: `entitlements` (the target's .entitlements file) for the app and each of its extensions,
/// none for frameworks and other code, and no profile, which an app run on its own team's Mac
/// doesn't need. Returns `{teamId}`.
pub fn sign_mac_app(data_dir: &Path, identity_id: &str, app: &Path, entitlements: Dictionary) -> Result<Value, Report> {
    let identity = Identity::load(data_dir, identity_id)?;
    if not_after(&identity.certificate) < SystemTime::now() {
        bail!("The certificate expired on {}; import a new one", iso(not_after(&identity.certificate)));
    }
    let team = attribute(&identity.certificate.tbs_certificate.subject, ORGANIZATIONAL_UNIT)
        .ok_or_else(|| report!("The certificate names no team"))?;
    let signer = Signer::new(identity.key.clone(), identity.certificate.clone(), chain_with(&identity.certificate, &[])?)?;
    let entitlements = sorted(entitlements);
    let mut settings = BundleSigningSettings::new(team.clone(), entitlements.clone(), Some(&signer));
    for folder in ["Contents/PlugIns", "Contents/Extensions"] {
        let Ok(entries) = std::fs::read_dir(app.join(folder)) else { continue };
        for entry in entries.filter_map(Result::ok).filter(|e| e.path().extension().is_some_and(|x| x == "appex")) {
            let info: Option<Dictionary> = plist::from_file(entry.path().join("Contents/Info.plist")).ok();
            if let Some(id) = info.as_ref().and_then(|i| i.get("CFBundleIdentifier")?.as_string()) {
                settings.entitlements_by_bundle_id.insert(id.to_string(), entitlements.clone());
            }
        }
    }
    sign_bundle(app, &settings).context("Signing failed")?;
    Ok(json!({ "teamId": team }))
}

/// Experiment (profile reuse): signs the app at `app_path` with `profile` as is, keeping the
/// app's own bundle ID (or `bundle_id`) even though the profile names another App ID. The
/// signature's application-identifier is the profile's, as build-and-sign does: paid-account
/// profiles were seen to install under any bundle ID that way. Extensions are removed. Returns
/// `{signedPath, bundleId, profileAppId, expires}`.
pub(crate) fn sign_keeping_bundle_id(
    certificate: Certificate,
    key: RsaPrivateKey,
    profile: Vec<u8>,
    app_path: PathBuf,
    bundle_id: Option<&str>,
    minimal: bool,
) -> Result<Value, Report> {
    let profile = Profile::parse(profile)?;
    let profile_app_id = profile.app_id_pattern();
    if profile_app_id.contains('*') {
        bail!("Use an explicit App ID's profile for this experiment, not a wildcard");
    }
    let mut app = Application::new(app_path)?;
    let original = app.main_bundle_id()?;
    let previous = signed_entitlements(&app.bundle.bundle_dir);
    for folder in ["PlugIns", "Extensions"] {
        let _ = std::fs::remove_dir_all(app.bundle.bundle_dir.join(folder));
    }
    let main_id = bundle_id.unwrap_or(&original).to_string();
    if main_id != original {
        app.bundle.set_bundle_identifier(&main_id);
    }
    app.bundle.write_info()?;

    let chain = chain(&certificate, &profile.parsed)?;
    let signer = Signer::new(key, certificate, chain)?;
    // Minimal: only what every development profile grants, nothing a capability adds.
    let entitlements = if minimal {
        let team = profile.team().to_string();
        let concrete = format!("{team}.{profile_app_id}");
        let mut e = Dictionary::new();
        e.insert("application-identifier".into(), Plist::String(concrete.clone()));
        e.insert("com.apple.developer.team-identifier".into(), Plist::String(team));
        e.insert("get-task-allow".into(), Plist::Boolean(profile.get_task_allow()));
        e.insert("keychain-access-groups".into(), Plist::Array(vec![Plist::String(concrete)]));
        sorted(e)
    } else {
        entitlements_for(&profile, &profile_app_id, previous.as_ref())
    };
    let signed_keys: Vec<String> = entitlements.keys().cloned().collect();
    let mut settings = BundleSigningSettings::new(profile.team(), entitlements, Some(&signer));
    settings.embedded_mobileprovision = Some(&profile.data);
    sign_bundle(&app.bundle.bundle_dir, &settings).context("Signing failed")?;
    tracing::info!("signed with another App ID's profile (experiment)");
    Ok(json!({
        "profileEntitlements": profile.parsed.entitlements().keys().collect::<Vec<_>>(),
        "signedEntitlements": signed_keys,
        "signedPath": app.bundle.bundle_dir.to_string_lossy(),
        "bundleId": main_id,
        "profileAppId": profile_app_id,
        "expires": profile.expires().map(iso),
    }))
}

/// Experiment control: `sign_keeping_bundle_id` with an imported certificate and profile.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn apparition_sign_offline_keeping_id(
    data_dir: *const c_char,
    app_path: *const c_char,
    identity_id: *const c_char,
    profile_uuid: *const c_char,
    bundle_id: *const c_char,
    minimal: bool,
) -> *mut c_char {
    reply((|| {
        let data_dir = PathBuf::from(unsafe { text(data_dir) }?);
        let identity = Identity::load(&data_dir, &unsafe { text(identity_id) }?)?;
        let uuid = unsafe { text(profile_uuid) }?;
        let profile = Profile::all(&data_dir)
            .into_iter()
            .find(|p| p.uuid() == uuid)
            .ok_or_else(|| report!("No imported profile {uuid}"))?;
        let bundle_id = unsafe { optional(bundle_id) }?;
        sign_keeping_bundle_id(
            identity.certificate,
            identity.key,
            profile.data,
            PathBuf::from(unsafe { text(app_path) }?),
            bundle_id.as_deref(),
            minimal,
        )
    })())
}

/// ExtensionKit extensions (`Extensions/*.appex`) and the extension points the app declares
/// for them (`Extensions/*.appexpt`). An app's own extension point is named after its bundle
/// ID (UTM: `com.utmapp.UTM.qemu-helper`, which its code derives from the running app's ID),
/// so a renamed app needs the point, the extension's ID and the extension's reference to the
/// point renamed alike, or installd refuses the extension. Returns each extension's folder and
/// (renamed) ID.
fn rename_extensionkit(app: &Path, original: &str, renamed: &str) -> Result<Vec<(PathBuf, String)>, Report> {
    let rename = |id: &str| match id.strip_prefix(original) {
        Some(rest) if renamed != original && rest.starts_with('.') => format!("{renamed}{rest}"),
        _ => id.to_string(),
    };
    let Ok(entries) = std::fs::read_dir(app.join("Extensions")) else { return Ok(Vec::new()) };
    let mut extensions = Vec::new();
    for entry in entries.filter_map(Result::ok) {
        let path = entry.path();
        match path.extension().and_then(|e| e.to_str()) {
            Some("appex") => {
                let info_path = path.join("Info.plist");
                let Ok(mut info) = plist::from_file::<_, Dictionary>(&info_path) else { continue };
                let Some(id) = info.get("CFBundleIdentifier").and_then(Plist::as_string).map(rename) else { continue };
                info.insert("CFBundleIdentifier".into(), Plist::String(id.clone()));
                if let Some(Plist::Dictionary(attributes)) = info.get_mut("EXAppExtensionAttributes") {
                    if let Some(point) = attributes.get("EXExtensionPointIdentifier").and_then(Plist::as_string).map(rename) {
                        attributes.insert("EXExtensionPointIdentifier".into(), Plist::String(point));
                    }
                }
                plist::to_file_binary(&info_path, &info)?;
                extensions.push((path, id));
            }
            Some("appexpt") if renamed != original => {
                let Ok(points) = plist::from_file::<_, Dictionary>(&path) else { continue };
                let points: Dictionary = points.into_iter().map(|(key, value)| (rename(&key), value)).collect();
                plist::to_file_xml(&path, &points)?;
            }
            _ => {}
        }
    }
    extensions.sort();
    Ok(extensions)
}

/// Entitlements a wildcard App ID can't have, so a paid team's apps get them only from an
/// explicit App ID's profile, whichever app that ID was made for.
const EXPLICIT_ONLY: &[&str] = &[
    "com.apple.developer.kernel.increased-memory-limit",
    "com.apple.developer.kernel.extended-virtual-addressing",
    "com.apple.developer.kernel.increased-debugging-memory-limit",
];

/// The profile to sign `bundle_id` with: an explicit App ID equal to it; then the one granting
/// most of the [`EXPLICIT_ONLY`] entitlements the app asks for (`asked`, from its signature),
/// since a paid team's profile signs another app's bundle ID too; then the wildcard with the
/// longest prefix that covers it, then any explicit one; preferring debuggable profiles (JIT
/// needs get-task-allow) and later expiry.
fn best_profile<'a>(profiles: &'a [Profile], bundle_id: &str, asked: Option<&Dictionary>) -> Option<&'a Profile> {
    profiles.iter().max_by_key(|p| {
        let pattern = p.app_id_pattern();
        let exact = pattern == bundle_id;
        let granted = asked.map_or(0, |asked| {
            let profile = p.parsed.entitlements();
            EXPLICIT_ONLY
                .iter()
                .filter(|key| asked.get(**key).and_then(Plist::as_boolean) == Some(true) && profile.contains_key(**key))
                .count()
        });
        let covering = if p.covers(bundle_id) { 1_000 + pattern.len() } else { 0 };
        (exact, granted, covering, p.get_task_allow(), p.expires())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keychain_groups() {
        let allowed = vec![Plist::String("TEAM.*".into()), Plist::String("com.apple.token".into())];
        assert!(keychain_group_allowed(&allowed, "TEAM.*"));
        assert!(keychain_group_allowed(&allowed, "TEAM.com.example.app"));
        assert!(keychain_group_allowed(&allowed, "com.apple.token"));
        assert!(!keychain_group_allowed(&allowed, "OTHER.com.example.app"));
    }

    #[test]
    fn summarises_the_app_in_an_ipa() {
        use std::io::Write;
        let dir = std::env::temp_dir().join(format!("apparition-summary-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let ipa = |name: &str, info: Option<&str>| {
            let path = dir.join(name);
            let mut zip = zip::ZipWriter::new(std::fs::File::create(&path).unwrap());
            let options = zip::write::SimpleFileOptions::default();
            zip.start_file("Payload/Kodi.app/Kodi", options).unwrap();
            zip.write_all(b"x").unwrap();
            if let Some(info) = info {
                zip.start_file("Payload/Kodi.app/Info.plist", options).unwrap();
                zip.write_all(info.as_bytes()).unwrap();
            }
            zip.finish().unwrap();
            path
        };
        let plist = |body: &str| format!(r#"<?xml version="1.0" encoding="UTF-8"?><plist version="1.0"><dict>{body}</dict></plist>"#);

        let full = ipa("full.ipa", Some(&plist("<key>CFBundleIdentifier</key><string>org.xbmc.kodi-ios</string><key>CFBundleName</key><string>Kodi</string><key>CFBundleDisplayName</key><string>Kodi Media</string><key>CFBundleShortVersionString</key><string>21.3</string><key>CFBundleVersion</key><string>21.3.0</string>")));
        let found = app_summary(&full).unwrap();
        assert_eq!(found, json!({"bundleId": "org.xbmc.kodi-ios", "name": "Kodi Media", "version": "21.3"}));

        let bare = ipa("bare.ipa", Some(&plist("<key>CFBundleIdentifier</key><string>com.example.bare</string><key>CFBundleVersion</key><string>7</string>")));
        assert_eq!(app_summary(&bare).unwrap(), json!({"bundleId": "com.example.bare", "name": "com.example.bare", "version": "7"}));

        assert!(app_summary(&ipa("none.ipa", None)).is_err());
        assert!(app_summary(&ipa("noid.ipa", Some(&plist("<key>CFBundleName</key><string>X</string>")))).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `APPARITION_SIGNED_APP=<a signed .app>`: reads its entitlements from the code signature.
    #[test]
    #[ignore]
    fn reads_signed_entitlements() {
        let app = PathBuf::from(std::env::var("APPARITION_SIGNED_APP").unwrap());
        let entitlements = signed_entitlements(&app).expect("entitlements");
        println!("{entitlements:?}");
        assert!(entitlements.contains_key("application-identifier"));
    }

    /// `APPARITION_TEST_IPA=<an IPA>`: the entitlements its main app asks for, read straight from
    /// the zip, match those of the same app unpacked.
    #[test]
    #[ignore]
    fn reads_entitlements_from_ipa() {
        let ipa = PathBuf::from(std::env::var("APPARITION_TEST_IPA").unwrap());
        let from_zip = app_entitlements(&ipa).expect("entitlements from the IPA");
        let dir = std::env::temp_dir().join(format!("apparition-ipa-test-{}", std::process::id()));
        zip::ZipArchive::new(std::fs::File::open(&ipa).unwrap()).unwrap().extract(&dir).unwrap();
        let app = std::fs::read_dir(dir.join("Payload")).unwrap().filter_map(Result::ok).map(|e| e.path()).find(|p| p.extension().is_some_and(|x| x == "app")).unwrap();
        let from_dir = app_entitlements(&app).expect("entitlements from the .app");
        std::fs::remove_dir_all(&dir).ok();
        println!("{:?}", from_zip.keys().collect::<Vec<_>>());
        assert_eq!(from_zip, from_dir);
    }

    #[test]
    fn app_platforms_and_where_they_run() {
        let info = |key: &str, values: Vec<plist::Value>| Dictionary::from_iter([(key.to_string(), plist::Value::Array(values))]);
        let names = |names: &[&str]| names.iter().map(|n| plist::Value::String(n.to_string())).collect();
        let families = |families: &[u64]| families.iter().map(|&f| plist::Value::Integer(f.into())).collect();
        assert_eq!(Platform::of_app(&info("CFBundleSupportedPlatforms", names(&["AppleTVOS"]))), [Platform::TvOS]);
        assert_eq!(Platform::of_app(&info("CFBundleSupportedPlatforms", names(&["iPhoneOS"]))), [Platform::IOS]);
        assert_eq!(Platform::of_app(&info("CFBundleSupportedPlatforms", names(&["XRSimulator"]))), []);
        assert_eq!(Platform::of_app(&info("UIDeviceFamily", families(&[1, 2]))), [Platform::IOS]);
        assert_eq!(Platform::of_app(&info("UIDeviceFamily", families(&[3]))), [Platform::TvOS]);
        assert!(Platform::VisionOS.runs(Platform::IOS));
        assert!(!Platform::TvOS.runs(Platform::IOS));
        assert!(!Platform::IOS.runs(Platform::VisionOS));
    }

    #[test]
    fn an_app_for_other_devices_is_refused_before_signing() {
        let dir = std::env::temp_dir().join(format!("apparition-platform-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let info = Dictionary::from_iter([(
            "CFBundleSupportedPlatforms".to_string(),
            plist::Value::Array(vec![plist::Value::String("iPhoneOS".into())]),
        )]);
        plist::to_file_xml(dir.join("Info.plist"), &info).unwrap();
        let refused = check_app_platform(&dir, Platform::TvOS).unwrap_err().to_string();
        assert!(refused.contains("built for iOS, not tvOS"), "{refused}");
        assert!(check_app_platform(&dir, Platform::VisionOS).is_ok());
        assert!(check_app_platform(&dir.join("missing"), Platform::TvOS).is_ok());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn an_app_newer_than_the_device_is_refused_before_signing() {
        let dir = std::env::temp_dir().join(format!("apparition-minimum-os-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let info = Dictionary::from_iter([
            ("CFBundleSupportedPlatforms".to_string(), plist::Value::Array(vec![plist::Value::String("iPhoneOS".into())])),
            ("MinimumOSVersion".to_string(), plist::Value::String("26.0".into())),
        ]);
        plist::to_file_xml(dir.join("Info.plist"), &info).unwrap();
        let refused = check_app_os(&dir, "iPhone11,8", "18.7.2").unwrap_err().to_string();
        assert!(refused.contains("needs iOS 26.0 or later, and this device runs iOS 18.7.2"), "{refused}");
        assert!(check_app_os(&dir, "iPhone17,1", "26").is_ok());
        assert!(check_app_os(&dir, "iPhone17,1", "26.1").is_ok());
        // An iPad app on Vision Pro names an iOS version, not a visionOS one.
        assert!(check_app_os(&dir, "RealityDevice14,1", "2.4").is_ok());
        assert!(check_app_os(&dir, "iPhone11,8", "").is_ok());
        assert!(check_app_os(&dir.join("missing"), "iPhone11,8", "16.0").is_ok());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn versions_compare_by_number() {
        let v = |s| version_parts(s).unwrap();
        assert!(newer(&v("17.4"), &v("17.3.1")));
        assert!(newer(&v("17.10"), &v("17.9")));
        assert!(!newer(&v("17"), &v("17.0.0")));
        assert!(!newer(&v("16.7.10"), &v("17.0")));
        assert_eq!(version_parts("beta"), None);
        assert_eq!(version_parts(""), None);
    }

    #[test]
    fn wildcard_bundle_ids() {
        for (pattern, original, expected, covered) in [
            ("*", "com.utmapp.UTM", "com.utmapp.UTM", true),
            ("com.utmapp.*", "com.utmapp.UTM", "com.utmapp.UTM", true),
            ("com.example.*", "com.utmapp.UTM", "com.example.com.utmapp.UTM", false),
            ("com.example.vm", "com.utmapp.UTM", "com.utmapp.UTM", false),
            ("com.utmapp.UTM", "com.utmapp.UTM", "com.utmapp.UTM", true),
        ] {
            assert_eq!(bundle_id_for(pattern, original), expected, "{pattern}");
            assert_eq!(covers(pattern, original), covered, "{pattern}");
        }
    }

    #[test]
    fn bundled_chain_parses() {
        for der in EXTRA_CHAIN {
            Certificate::from_der(der).unwrap();
        }
    }
}

#[cfg(test)]
mod local {
    use super::*;

    /// `APPARITION_TVOS_IPA=<a tvOS app's .ipa> cargo test --lib tvos_ipa_platform -- --ignored`
    #[test]
    #[ignore]
    fn tvos_ipa_platform() {
        let ipa = PathBuf::from(std::env::var("APPARITION_TVOS_IPA").unwrap());
        assert_eq!(Platform::of_app(&app_info(&ipa).unwrap()), [Platform::TvOS]);
        assert!(check_app_platform(&ipa, Platform::TvOS).is_ok());
        assert!(check_app_platform(&ipa, Platform::VisionOS).is_err());
    }

    /// `APPARITION_PROFILES=<dir> cargo test --lib profiles_parse -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn profiles_parse() {
        let dir = std::env::var("APPARITION_PROFILES").unwrap();
        for entry in std::fs::read_dir(dir).unwrap().filter_map(Result::ok) {
            if entry.path().extension().is_none_or(|e| e != "mobileprovision") {
                continue;
            }
            let profile = Profile::parse(std::fs::read(entry.path()).unwrap()).unwrap();
            let mut summary = profile.json(&[], None);
            summary.as_object_mut().unwrap().remove("uuid");
            println!("{summary} certs={} ent={:?}", profile.certificate_ids().len(),
                     entitlements_for(&profile, "com.utmapp.UTM", None).keys().collect::<Vec<_>>());
        }
    }

    /// `APPARITION_PROFILES=<dir> cargo test --lib profile_hint -- --ignored --nocapture`, with a
    /// paid team's wildcard and an explicit profile for another app in the folder.
    #[test]
    #[ignore]
    fn profile_hint() {
        let dir = std::env::var("APPARITION_PROFILES").unwrap();
        let profiles: Vec<Profile> = std::fs::read_dir(dir).unwrap().filter_map(Result::ok)
            .filter(|e| e.path().extension().is_some_and(|x| x == "mobileprovision"))
            .filter_map(|e| Profile::parse(std::fs::read(e.path()).unwrap()).ok())
            .filter(|p| p.kind() == "development").collect();
        let wildcard = profiles.iter().find(|p| p.app_id_pattern().ends_with('*')).expect("a wildcard profile");
        let explicit = profiles.iter().find(|p| !p.app_id_pattern().ends_with('*') && p.team() == wildcard.team()).expect("an explicit profile");
        let prefix = wildcard.app_id_pattern().trim_end_matches('*').to_string();
        let app = format!("{prefix}hint-test-app");
        let usable: Vec<Profile> = profiles.iter().filter(|p| p.team() == wildcard.team()).map(|p| Profile::parse(p.data.clone()).unwrap()).collect();
        // An unsigned build: nothing to guess from, so the covering wildcard wins.
        let (guessed, source) = resolve_profile(&usable, &app, None, None).unwrap();
        assert_eq!((guessed.app_id_pattern().ends_with('*'), source), (true, "automatic"));
        // The build names the explicit profile: by UUID, then (renewed) by App ID and team.
        let mut hint = ProfileHint { uuid: Some(explicit.uuid()), app_id_pattern: Some(explicit.app_id_pattern()), team: Some(explicit.team().into()), ..Default::default() };
        assert_eq!(resolve_profile(&usable, &app, None, Some(&hint)).unwrap().0.uuid(), explicit.uuid());
        hint.uuid = Some("00000000-0000-0000-0000-000000000000".into());
        assert_eq!(resolve_profile(&usable, &app, None, Some(&hint)).unwrap().0.app_id_pattern(), explicit.app_id_pattern());
        // Same team, nothing matching: an error, not the wildcard.
        hint.app_id_pattern = Some("com.example.not-imported".into());
        assert!(resolve_profile(&usable, &app, None, Some(&hint)).is_err());
        // The installed copy's App ID is only a preference.
        let soft = ProfileHint { app_id_pattern: Some("com.example.not-imported".into()), team: Some(explicit.team().into()), soft: Some(true), ..Default::default() };
        assert_eq!(resolve_profile(&usable, &app, None, Some(&soft)).unwrap().1, "automatic");
        let soft = ProfileHint { app_id_pattern: Some(explicit.app_id_pattern()), soft: Some(true), ..Default::default() };
        let (found, source) = resolve_profile(&usable, &app, None, Some(&soft)).unwrap();
        assert_eq!((found.app_id_pattern(), source), (explicit.app_id_pattern(), "installed"));
        // Another team's hint doesn't apply to this certificate.
        hint.team = Some("OTHERTEAM1".into());
        assert_eq!(resolve_profile(&usable, &app, None, Some(&hint)).unwrap().1, "automatic");
        println!("wildcard {} explicit {} ({:?})", wildcard.name(), explicit.name(), explicit.summary()["grants"]);
    }

    fn call(reply: *mut c_char) -> Value {
        let text = unsafe { std::ffi::CStr::from_ptr(reply) }.to_string_lossy().to_string();
        unsafe { crate::apparition_string_free(reply) };
        serde_json::from_str(&text).unwrap()
    }

    /// `APPARITION_OFFLINE=<dir with id.p12 (password testpw), fake.mobileprovision, app.ipa>`
    /// `cargo test --lib offline_sign -- --ignored --nocapture`, with a self-made certificate.
    #[test]
    #[ignore]
    fn offline_sign() {
        use std::ffi::CString;
        let dir = PathBuf::from(std::env::var("APPARITION_OFFLINE").unwrap());
        let data = dir.join("data");
        let _ = std::fs::remove_dir_all(&data);
        let c = |s: &str| CString::new(s).unwrap();
        let data_c = c(data.to_str().unwrap());
        let bad = call(unsafe { apparition_identity_import(data_c.as_ptr(), c(dir.join("id.p12").to_str().unwrap()).as_ptr(), c("wrong").as_ptr()) });
        println!("wrong password: {bad}");
        assert_eq!(bad["ok"], false);
        let imported = call(unsafe { apparition_identity_import(data_c.as_ptr(), c(dir.join("id.p12").to_str().unwrap()).as_ptr(), c("testpw").as_ptr()) });
        println!("identity: {imported}");
        let id = imported["identity"]["id"].as_str().unwrap().to_string();
        let profile = call(unsafe { apparition_profile_import(data_c.as_ptr(), c(dir.join("fake.mobileprovision").to_str().unwrap()).as_ptr(), c("FAKE-UDID-0001").as_ptr()) });
        println!("profile: {profile}");
        let refused = call(unsafe { apparition_sign_offline(data_c.as_ptr(), c(dir.join("app.ipa").to_str().unwrap()).as_ptr(), c(&id).as_ptr(), std::ptr::null(), c("OTHER-UDID").as_ptr(), false, std::ptr::null()) });
        println!("other device: {refused}");
        assert_eq!(refused["ok"], false);
        let started = std::time::Instant::now();
        let signed = call(unsafe { apparition_sign_offline(data_c.as_ptr(), c(dir.join("app.ipa").to_str().unwrap()).as_ptr(), c(&id).as_ptr(), std::ptr::null(), c("FAKE-UDID-0001").as_ptr(), true, std::ptr::null()) });
        println!("signed in {:?}: {signed}", started.elapsed());
        assert_eq!(signed["ok"], true);
        let kept = call(unsafe { apparition_sign_offline(data_c.as_ptr(), c(dir.join("app.ipa").to_str().unwrap()).as_ptr(), c(&id).as_ptr(), std::ptr::null(), c("FAKE-UDID-0001").as_ptr(), false, std::ptr::null()) });
        println!("with extensions: {kept}");
        assert_eq!(kept["ok"], true);
        assert_eq!(kept["strippedExtensions"].as_array().unwrap().len(), 0);

        // Keychain groups: UTM's own (another team's) can't be kept, so it gets its concrete
        // group; an app already signed with the profile's wildcard keeps the wildcard.
        let groups = |e: &Dictionary| format!("{:?}", e.get("keychain-access-groups"));
        let after = signed_entitlements(Path::new(kept["signedPath"].as_str().unwrap())).unwrap();
        assert!(groups(&after).contains("TEAM123456.com.utmapp.UTM"), "{}", groups(&after));
        let profile = Profile::parse(std::fs::read(dir.join("fake.mobileprovision")).unwrap()).unwrap();
        let mut wildcard = Dictionary::new();
        wildcard.insert("keychain-access-groups".into(), Plist::Array(vec![Plist::String("TEAM123456.*".into())]));
        assert!(groups(&entitlements_for(&profile, "com.utmapp.UTM", Some(&wildcard))).contains("TEAM123456.*"));
        let mut foreign = Dictionary::new();
        foreign.insert("keychain-access-groups".into(), Plist::Array(vec![Plist::String("OTHER.com.utmapp.UTM".into())]));
        assert!(groups(&entitlements_for(&profile, "com.utmapp.UTM", Some(&foreign))).contains("TEAM123456.com.utmapp.UTM"));

        // A prefix wildcard renames the app, its ExtensionKit helper and the extension point.
        call(unsafe { apparition_profile_delete(data_c.as_ptr(), c("11111111-2222-3333-4444-555555555555").as_ptr()) });
        call(unsafe { apparition_profile_import(data_c.as_ptr(), c(dir.join("fake-prefix.mobileprovision").to_str().unwrap()).as_ptr(), std::ptr::null()) });
        let renamed = call(unsafe { apparition_sign_offline(data_c.as_ptr(), c(dir.join("app.ipa").to_str().unwrap()).as_ptr(), c(&id).as_ptr(), std::ptr::null(), c("FAKE-UDID-0001").as_ptr(), false, std::ptr::null()) });
        println!("renamed: {renamed}");
        assert_eq!(renamed["ok"], true);
        let app = PathBuf::from(renamed["signedPath"].as_str().unwrap());
        let main = renamed["bundleId"].as_str().unwrap();
        if let Ok(entries) = std::fs::read_dir(app.join("Extensions")) {
            for entry in entries.filter_map(Result::ok) {
                let path = entry.path();
                let text = if path.extension().is_some_and(|e| e == "appex") {
                    format!("{:?}", plist::from_file::<_, Dictionary>(path.join("Info.plist")).unwrap())
                } else {
                    std::fs::read_to_string(&path).unwrap_or_default()
                };
                println!("{}: {}", path.display(), text.len());
                assert!(!text.contains("\"com.utmapp.UTM.") && !text.contains(">com.utmapp.UTM."), "{text}");
                assert!(text.contains(main), "{text}");
            }
        }
    }
}
