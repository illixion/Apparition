//! Apparition's native core. One process-wide Apple ID session, driven through a small
//! JSON-returning C ABI. Every call blocks; call it off the main thread.
//!
//! Secrets: the password is used once for sign-in and never stored or logged. The
//! certificate's private key and the anisette state live in `<data_dir>/storage.json`.

use std::{
    collections::HashMap,
    ffi::{CStr, CString, c_char, c_void},
    path::PathBuf,
    sync::{Arc, Mutex, OnceLock, atomic::{AtomicU64, Ordering}},
};

use isideload::{
    anisette::remote_v3::RemoteV3AnisetteProvider,
    auth::apple_account::{AppleAccount, TwoFactorCallbackParams, TwoFactorCallbackResponse},
    dev::{app_ids::AppIdsApi, developer_session::DeveloperSession, devices::DevicesApi, teams::DeveloperTeam},
    sideload::{SideloaderBuilder, TeamSelection, builder::MaxCertsBehavior, sideloader::Sideloader},
    util::{callbacks::{ExtensionsBehaviorCallbackBox, MaxCertsCallbackBox}, storage::SideloadingStorage},
};
use rootcause::prelude::*;

pub mod api;
pub mod release;
/// Every HTTPS client starts from `tls::client_builder()`: it refuses national interception CAs.
pub use isideload::tls;
pub mod verbose;
pub(crate) mod account;
pub mod errors;
pub mod claimed_platform;
mod share;
mod nearby;
mod identity;
pub mod asc;
mod ipa;
pub mod legacy;
mod migrate;
mod container;
pub mod package;
pub mod install_plan;
mod jit;
pub mod ddi;
mod launch;
pub mod tools;
mod tunnel;
pub mod watch;
pub mod stop;
#[cfg(feature = "desktop")]
pub mod firewall;
#[cfg(feature = "desktop")]
pub mod android;
#[cfg(feature = "anisette-server")]
pub mod anisette;
#[cfg(feature = "desktop")]
pub mod companion;
#[cfg(feature = "desktop")]
pub mod companion_channel;
#[cfg(feature = "desktop")]
pub mod key_requests;
#[cfg(feature = "desktop")]
pub mod companion_client;
#[cfg(feature = "desktop")]
pub mod stay_awake;
#[cfg(all(feature = "desktop", target_os = "macos"))]
pub mod vm_setup;
#[cfg(all(feature = "desktop", feature = "anisette", target_os = "macos"))]
pub mod vm;
#[cfg(all(feature = "desktop", feature = "anisette", target_os = "macos"))]
pub mod vm_update;
#[cfg(feature = "desktop")]
pub mod relay;
#[cfg(feature = "desktop")]
pub mod pairing;
use serde::Serialize;
use serde_json::{Value, json};

// Keep the idevice FFI symbols in the static library.
pub use idevice_ffi;

/// A signed-in Apple ID with its developer session: the app keeps one in `SESSION`, the
/// desktop installer holds its own.
pub struct Session {
    email: String,
    team: DeveloperTeam,
    /// Where its storage.json (anisette state, the certificate key) lives.
    data_dir: PathBuf,
    sideloader: Sideloader<MaxCertsCallbackBox, ExtensionsBehaviorCallbackBox>,
    /// The next signing may make a certificate although Apparition elsewhere has one
    /// (`check_certificate`).
    allow_new_certificate: bool,
    /// When `check_certificate` last found the account's certificate for this install's key, and
    /// which key that was (`KEY_GENERATION` then).
    certificate_checked: Option<(std::time::Instant, u64)>,
}

impl Session {
    pub fn email(&self) -> &str {
        &self.email
    }

    pub fn team_id(&self) -> &str {
        &self.team.team_id
    }

    /// Lets the next signing make a certificate here, although Apparition on another device has
    /// one on the account (it stopped with [`SharedCertificate`] otherwise).
    pub fn allow_new_certificate(&mut self) {
        self.allow_new_certificate = true;
    }
}

/// Signing stopped before making a certificate: Apparition on another device or computer already
/// has one on the account, and this install has no key for it. Handing that install's key over
/// (share.rs, nearby.rs) lets both sign with one certificate, where a new one would take the
/// account's other slot of two. `Session::allow_new_certificate` (or
/// `apparition_allow_new_certificate`) makes one anyway.
#[derive(Debug)]
pub struct SharedCertificate;

impl std::fmt::Display for SharedCertificate {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "Apparition on another device or computer already has a certificate for this Apple ID. Get its key from there, so both sign with that one, or make a new certificate here (a free account has room for two)."
        )
    }
}

impl std::error::Error for SharedCertificate {}

/// Whether `error` is signing stopping at [`SharedCertificate`].
pub fn is_shared_certificate(error: &Report) -> bool {
    error.iter_reports().any(|cause| cause.downcast_current_context::<SharedCertificate>().is_some())
}

/// The code of the developer services error behind `error` (7460: no room for a certificate).
fn developer_code(error: &Report) -> Option<i64> {
    error.iter_reports().find_map(|cause| match cause.downcast_current_context::<isideload::SideloadError>()? {
        isideload::SideloadError::DeveloperError(code, _) => Some(*code),
        _ => None,
    })
}

/// Apple IDs (lower case) whose next signing may make a certificate: what the app chose with
/// `apparition_allow_new_certificate`, kept across its sessions.
static NEW_CERTIFICATE_ALLOWED: Mutex<Vec<String>> = Mutex::new(Vec::new());

/// How long a found certificate is trusted to still be there: a refresh of every app signs many
/// times in a row, while one revoked from another device should be noticed.
const CERTIFICATE_RECHECK: std::time::Duration = std::time::Duration::from_secs(600);

/// Counts the certificate keys imported in this process, so a session checks the account again
/// after one arrives. The session itself carries on: isideload reads the key from storage.json at
/// each signing, and FileStorage reads through to the file, so it signs with the new key without
/// signing in again (which can make Apple push a 2FA code nobody asked for).
static KEY_GENERATION: AtomicU64 = AtomicU64::new(0);

/// A certificate key was imported (share::import_signing_file).
pub(crate) fn key_imported() {
    KEY_GENERATION.fetch_add(1, Ordering::Relaxed);
}

/// Before signing with the Apple ID: stops with [`SharedCertificate`] where isideload would make
/// a certificate (no key here, or one that matches none of the account's) while the account
/// already has one Apparition made. isideload otherwise makes one on its own, so whichever
/// install signed first decided, and a third device found no room (7460). The first certificate,
/// with none of Apparition's on the account, is made as before.
async fn check_certificate(session: &mut Session) -> Result<(), Report> {
    let generation = KEY_GENERATION.load(Ordering::Relaxed);
    if session.certificate_checked.is_some_and(|(at, key)| key == generation && at.elapsed() < CERTIFICATE_RECHECK) {
        return Ok(());
    }
    share::adopt_key(&session.data_dir, &session.email);
    let ours = share::stored_public_key(&session.data_dir, &session.email);
    let team = session.team.clone();
    let certificates = match isideload::dev::certificates::CertificatesApi::list_ios_certs(session.sideloader.get_dev_session(), &team).await {
        Ok(certificates) => certificates,
        // isideload lists them again and reports what's wrong.
        Err(error) => {
            tracing::warn!("couldn't list the certificates before signing: {}", errors::describe(&error));
            return Ok(());
        }
    };
    let apparition: Vec<Vec<u8>> = certificates
        .iter()
        .filter(|cert| cert.machine_name.as_deref() == Some(account::MACHINE_NAME))
        // One that is revoked or past its date can't sign anything, so no install's key is worth fetching for it.
        .filter(|cert| certificate_is_live(cert.status.as_deref(), cert.expiration_date.clone().map(std::time::SystemTime::from), std::time::SystemTime::now()))
        .filter_map(|cert| account::public_key(cert.cert_content.as_ref()?.as_ref()))
        .collect();
    let check = certificate_check(ours.as_deref(), &apparition, || {
        let lower = session.email.to_lowercase();
        let mut allowed = NEW_CERTIFICATE_ALLOWED.lock().unwrap();
        let chosen = allowed.contains(&lower);
        allowed.retain(|email| *email != lower);
        std::mem::take(&mut session.allow_new_certificate) || chosen
    });
    match check {
        CertificateCheck::Ours => session.certificate_checked = Some((std::time::Instant::now(), generation)),
        CertificateCheck::First => {}
        CertificateCheck::Chosen => tracing::info!("making a certificate though Apparition elsewhere has one, as chosen"),
        CertificateCheck::Shared => {
            tracing::info!("not making a certificate: Apparition elsewhere has one ({} on the account)", apparition.len());
            return Err(report!(SharedCertificate).into_dynamic());
        }
    }
    Ok(())
}

/// Whether a certificate Apple lists can still sign: not revoked or expired by its status, and not past its date.
fn certificate_is_live(status: Option<&str>, expires: Option<std::time::SystemTime>, now: std::time::SystemTime) -> bool {
    let dead = status.map(str::to_lowercase).is_some_and(|status| status.contains("revoked") || status.contains("expired"));
    !dead && expires.is_none_or(|expires| expires > now)
}

/// What `check_certificate` makes of this install's key and the public keys of the account's
/// certificates Apparition made.
#[derive(Debug, PartialEq, Eq)]
enum CertificateCheck {
    /// One of them is this install's: signing uses it.
    Ours,
    /// Apparition has none: signing makes the first.
    First,
    /// Signing makes another, as the person chose (`chosen` is asked only then, and uses up the choice).
    Chosen,
    /// Stop and ask: getting the key from the install that has it costs no slot.
    Shared,
}

fn certificate_check(ours: Option<&[u8]>, apparition: &[Vec<u8>], chosen: impl FnOnce() -> bool) -> CertificateCheck {
    if ours.is_some_and(|ours| apparition.iter().any(|key| key == ours)) {
        CertificateCheck::Ours
    } else if apparition.is_empty() {
        CertificateCheck::First
    } else if chosen() {
        CertificateCheck::Chosen
    } else {
        CertificateCheck::Shared
    }
}

/// Experiment (profile reuse): signs `app_path` with the free profile of an App ID the team
/// already has (`profile_app_id`, e.g. `com.utmapp.UTM.<team>`), keeping the app's own bundle
/// ID or `bundle_id`. Registers nothing, so it uses up no App ID; the certificate is the one
/// this install already signs with (none is made). See `identity::sign_keeping_bundle_id`.
pub async fn sign_with_existing_profile(
    session: &mut Session,
    app_path: PathBuf,
    profile_app_id: &str,
    bundle_id: Option<&str>,
    minimal: bool,
) -> Result<Value, Report> {
    use isideload::{
        dev::app_ids::AppIdsApi,
        sideload::cert_identity::CertificateIdentity,
    };
    check_certificate(session).await?;
    let team = session.team.clone();
    let storage = FileStorage::open(session.data_dir.join("storage.json"));
    let dev = session.sideloader.get_dev_session();
    let identity = CertificateIdentity::retrieve(
        account::MACHINE_NAME,
        &session.email,
        dev,
        &team,
        &storage,
        &MaxCertsBehavior::<MaxCertsCallbackBox>::Error,
    )
    .await
    .context("No usable certificate")?;
    let app_ids = dev.list_app_ids(&team, None).await?.app_ids;
    let app_id = app_ids
        .iter()
        .find(|id| id.identifier == profile_app_id)
        .ok_or_else(|| report!("The team has no App ID {profile_app_id}"))?;
    let profile = dev.download_team_provisioning_profile(&team, app_id, None).await?;
    identity::sign_keeping_bundle_id(
        identity.certificate,
        identity.private_key,
        profile.encoded_profile.as_ref().to_vec(),
        app_path,
        bundle_id,
        minimal,
    )
}

/// Experiment: `sign_with_existing_profile` for the app's session. Returns `{ok, signedPath, ...}`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn apparition_sign_with_existing_profile(
    app_path: *const c_char,
    profile_app_id: *const c_char,
    bundle_id: *const c_char,
    minimal: bool,
) -> *mut c_char {
    reply((|| {
        let app_path = PathBuf::from(unsafe { text(app_path) }?);
        let profile_app_id = unsafe { text(profile_app_id) }?;
        let bundle_id = if bundle_id.is_null() { None } else { Some(unsafe { text(bundle_id) }?) };
        let mut guard = SESSION.lock().unwrap();
        let session = guard.as_mut().ok_or_else(|| report!("Not signed in"))?;
        runtime().block_on(sign_with_existing_profile(session, app_path, &profile_app_id, bundle_id.as_deref(), minimal))
    })())
}

/// What to pass as the anisette address to use this Mac's own anisette, served in this
/// process. See [`builtin_anisette_available`].
pub const BUILTIN_ANISETTE: &str = "builtin";

/// What to pass as the anisette address to use the Mac this computer is paired with, over the
/// companion's encrypted channel (see [`companion_client`]).
pub const PAIRED_MAC_ANISETTE: &str = "paired";

/// What to pass as the anisette address to use this Mac's anisette VM ([`vm`]), which its runner serves on
/// loopback, starting it (or resuming it) when it isn't running.
pub const VM_ANISETTE: &str = "vm";

/// Whether this build and platform has the built-in anisette: a Mac's own, so only on macOS.
/// Whether this Mac gives its anisette is [`native_anisette`].
pub fn builtin_anisette_available() -> bool {
    cfg!(all(feature = "anisette", target_os = "macos"))
}

/// What to pass as the anisette address to use Apple Music's Android libraries, run in this process (see
/// [`android_anisette_available`]). Sign-ins through it claim Android, then ask for the Xcode token as a Mac.
pub const ANDROID_ANISETTE: &str = "android";

/// Whether this build can run Apple Music's Android libraries for its own anisette.
pub fn android_anisette_available() -> bool {
    #[cfg(feature = "anisette")]
    {
        anisette::ANDROID_LIBRARIES
    }
    #[cfg(not(feature = "anisette"))]
    {
        false
    }
}

/// Whether this Mac gives its own anisette: macOS 26 and earlier, or a macOS VM prepared with
/// selfhost/macos-vm/setup.sh (SIP and AMFI off, the helper beside this program). Found once;
/// it can take a moment.
pub fn native_anisette() -> bool {
    #[cfg(all(feature = "anisette", target_os = "macos"))]
    {
        anisette::native::source().is_some()
    }
    #[cfg(not(all(feature = "anisette", target_os = "macos")))]
    {
        false
    }
}

/// The anisette to use when the person names none, for the Apple ID folder `data_dir`: this
/// Mac's own when it gives it, else its anisette VM when one is set up, else the Mac this computer is paired with,
/// else `None` (pair with a Mac, or give a third-party anisette server's address).
pub fn default_anisette(data_dir: &std::path::Path) -> Option<&'static str> {
    if native_anisette() {
        return Some(BUILTIN_ANISETTE);
    }
    #[cfg(all(feature = "desktop", feature = "anisette", target_os = "macos"))]
    if vm::default_bundle().join("ready").exists() {
        return Some(VM_ANISETTE);
    }
    #[cfg(feature = "desktop")]
    if companion_client::status(&anisette_dir(data_dir)).is_some() {
        return Some(PAIRED_MAC_ANISETTE);
    }
    if android_anisette_available() {
        return Some(ANDROID_ANISETTE);
    }
    let _ = data_dir;
    None
}

/// What to say when [`default_anisette`] has none.
pub const NO_ANISETTE: &str = "Apparition gets its anisette from a Mac you own: this Mac on macOS 26 or earlier (best, Intel Macs included), or a Mac (or macOS VM on your Mac, which gets SMS codes only) running Apparition that this computer is paired with. Pair with it, or give the address of a third-party anisette server (it signs in only if Apple accepts what it serves).";

/// What Apple's `-80045` ("This action cannot be completed at this time") means here.
pub const REFUSED_ANISETTE: &str = "Apple refused the sign-in (-80045): since 12 October 2026 it turns away anisette that doesn't match the device the sign-in says it is. Apparition claims what the anisette server says it makes, and this server's anisette doesn't match that. Use a Mac's own anisette: this Mac's, or a Mac this computer is paired with.";
/// Apple took the password but refused the Xcode sign-in for anisette that isn't a Mac's.
pub const REFUSED_ANDROID_ANISETTE: &str = "Apple took the password but refused the Xcode sign-in (-80046): Apple gives the Xcode token only to a Mac's anisette, and this anisette server makes Android's. Use a Mac's own anisette: this Mac's on macOS 26 or earlier, or a Mac (or macOS VM) this computer is paired with.";

/// Where the built-in anisette and the pairing with a Mac keep their files, for the Apple ID
/// folder `data_dir`: next to it, shared by every Apple ID.
pub fn anisette_dir(data_dir: &std::path::Path) -> std::path::PathBuf {
    data_dir.parent().unwrap_or(data_dir).join("anisette")
}

/// Which of the Android anisette's two libraries are in place (see [`import_anisette_libraries`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct AnisetteLibraries {
    pub services: bool,
    pub core: bool,
    /// A file didn't match the checksum and was used because the person said to.
    pub unverified: bool,
}

/// Takes the Android anisette's libraries from files the person got themselves, when Apple's CDN
/// can't be reached: the Apple Music APK, or `libstoreservicescore.so` and `libCoreADI.so` from it.
/// Each is checked against the SHA-256 of the version this build was tested with, and that is the
/// only check made, as they are run in this process; one that doesn't match fails with a
/// `"checksum"` [`failure_kind`] unless `accept_unverified` says to go on (Apple may update them and
/// take the old address down). For the Apple ID folder `data_dir`, as [`sign_in`] takes it.
pub async fn import_anisette_libraries(data_dir: &std::path::Path, paths: &[std::path::PathBuf], accept_unverified: bool) -> Result<AnisetteLibraries, Report> {
    #[cfg(feature = "anisette")]
    {
        let imported = anisette::import_libraries(&anisette_dir(data_dir), paths, accept_unverified).await?;
        Ok(AnisetteLibraries { services: imported.services, core: imported.core, unverified: imported.unverified })
    }
    #[cfg(not(feature = "anisette"))]
    {
        let _ = (data_dir, paths, accept_unverified);
        bail!("This build has no Android anisette")
    }
}

/// Whether the Android anisette's libraries include one supplied by the person that didn't match
/// the checksum of the tested version (see [`import_anisette_libraries`]): an unsupported setup.
pub fn anisette_libraries_unverified(data_dir: &std::path::Path) -> bool {
    #[cfg(feature = "anisette")]
    {
        anisette::libraries_unverified(&anisette_dir(data_dir))
    }
    #[cfg(not(feature = "anisette"))]
    {
        let _ = data_dir;
        false
    }
}

/// Forgets the Android anisette's cached libraries, supplied or fetched, so the next start fetches
/// Apple's own. A process that already loaded them keeps them until it restarts.
pub fn reset_anisette_libraries(data_dir: &std::path::Path) -> Result<(), Report> {
    #[cfg(feature = "anisette")]
    {
        anisette::reset_libraries(&anisette_dir(data_dir))
    }
    #[cfg(not(feature = "anisette"))]
    {
        let _ = data_dir;
        Ok(())
    }
}

/// What kind of failure `error` is, for an app to offer the way out that fits, or `None`:
/// - `"libraries"`: Apple's CDN couldn't be reached for the Android anisette's libraries
///   ([`import_anisette_libraries`] is the other way);
/// - `"checksum"`: a library file given to [`import_anisette_libraries`] isn't the version this
///   build was tested with; the person may go on anyway;
/// - `"network"`: Apple's servers couldn't be reached, or refused a request (a retry may
///   work, on this network or another);
/// - `"pairedMac"`: the Mac this computer is paired with for anisette couldn't be reached, or
///   no longer accepts it (pair again, or check that the Mac's companion runs).
pub fn failure_kind(error: &Report) -> Option<&'static str> {
    error.iter_reports().find_map(|cause| {
        #[cfg(feature = "anisette")]
        if cause.downcast_current_context::<anisette::LibraryDownload>().is_some() {
            return Some("libraries");
        }
        #[cfg(feature = "anisette")]
        if cause.downcast_current_context::<anisette::ChecksumMismatch>().is_some() {
            return Some("checksum");
        }
        #[cfg(feature = "desktop")]
        if cause.downcast_current_context::<companion_client::Unreachable>().is_some() {
            return Some("pairedMac");
        }
        if cause.downcast_current_context::<isideload::auth::edge::EdgeError>().is_some() {
            return Some("network");
        }
        let unreachable = |error: &reqwest::Error| error.is_connect() || error.is_timeout();
        if cause.downcast_current_context::<reqwest::Error>().is_some_and(unreachable) {
            return Some("network");
        }
        match cause.downcast_current_context::<reqwest_middleware::Error>() {
            Some(reqwest_middleware::Error::Reqwest(error)) if unreachable(error) => Some("network"),
            _ => None,
        }
    })
}

/// The v3 server address to use for `requested`: itself, this Mac's own provider's
/// ([`BUILTIN_ANISETTE`]), or the paired Mac's local adapter ([`PAIRED_MAC_ANISETTE`]). Either
/// of the last two is started on first use and stays up for the life of the process.
async fn anisette_address(requested: &str, data_dir: &std::path::Path) -> Result<String, Report> {
    match requested {
        BUILTIN_ANISETTE => builtin_address().await,
        PAIRED_MAC_ANISETTE => paired_mac_address(data_dir).await,
        VM_ANISETTE => vm_address().await,
        ANDROID_ANISETTE => android_address(data_dir).await,
        // The desktop and the command line check the address (the anisette module); on a device the client
        // normalises it itself (RemoteV3AnisetteProvider::normalize_url).
        #[cfg(feature = "anisette-server")]
        other => anisette::normalize_server_address(other).map_err(|why| report!("{why}")),
        #[cfg(not(feature = "anisette-server"))]
        other => Ok(other.to_string()),
    }
}

async fn builtin_address() -> Result<String, Report> {
    #[cfg(all(feature = "anisette", target_os = "macos"))]
    {
        static SERVER: tokio::sync::OnceCell<anisette::Server> = tokio::sync::OnceCell::const_new();
        let server = SERVER
            .get_or_try_init(|| async { anisette::start(std::net::SocketAddr::from(([127, 0, 0, 1], 0)), None).await })
            .await
            .context("Couldn't use this Mac's anisette")?;
        Ok(server.url())
    }
    #[cfg(not(all(feature = "anisette", target_os = "macos")))]
    {
        bail!("Only a Mac makes its own anisette. Pair this computer with your Mac (or a macOS VM) running Apparition, or give the address of a third-party anisette server.")
    }
}

async fn android_address(data_dir: &std::path::Path) -> Result<String, Report> {
    #[cfg(feature = "anisette")]
    {
        static SERVER: tokio::sync::OnceCell<anisette::Server> = tokio::sync::OnceCell::const_new();
        let server = SERVER
            .get_or_try_init(|| async {
                anisette::start_android(&anisette_dir(data_dir), std::net::SocketAddr::from(([127, 0, 0, 1], 0)), None).await
            })
            .await
            .context("Couldn't start Apparition's own Android anisette")?;
        Ok(server.url())
    }
    #[cfg(not(feature = "anisette"))]
    {
        let _ = data_dir;
        bail!("This build has no Android anisette. Pair this computer with a Mac, or give the address of a third-party anisette server.")
    }
}

async fn vm_address() -> Result<String, Report> {
    #[cfg(all(feature = "desktop", feature = "anisette", target_os = "macos"))]
    {
        Ok(vm::serve(&vm::default_bundle()).await.context("Couldn't use this Mac's anisette VM")?)
    }
    #[cfg(not(all(feature = "desktop", feature = "anisette", target_os = "macos")))]
    {
        bail!("Only a Mac with Apple silicon runs the anisette VM")
    }
}

async fn paired_mac_address(data_dir: &std::path::Path) -> Result<String, Report> {
    #[cfg(feature = "desktop")]
    {
        companion_client::adapter_url(&anisette_dir(data_dir)).await
    }
    #[cfg(not(feature = "desktop"))]
    {
        let _ = data_dir;
        bail!("This build can't pair with a Mac")
    }
}

/// What [`check_anisette`] found, never the values themselves.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AnisetteCheck {
    /// What the server says it serves (`mac`, `android`...), if it says.
    pub serves: Option<String>,
    /// The device model the sign-in would claim, from the client info.
    pub claims: String,
    /// A Mac's server gave the two anisette headers (other servers aren't asked: they want a
    /// provisioned identity first).
    pub headers: Option<bool>,
}

/// Asks the anisette a sign-in would use (`requested`, as [`sign_in`] takes it) for its client
/// info and, from a Mac, its headers, without an Apple ID. For checking a setup.
pub async fn check_anisette(requested: &str, data_dir: &std::path::Path) -> Result<AnisetteCheck, Report> {
    let url = anisette_address(requested, data_dir).await?;
    let client = isideload::tls::client_builder().build()?;
    let info: Value = client.get(format!("{url}/v3/client_info")).send().await?.error_for_status()?.json().await.context("the client info isn't JSON")?;
    let serves = info.get("apparition_anisette").and_then(Value::as_str).map(str::to_string);
    let claims = info.get("client_info").and_then(Value::as_str).and_then(|text| text.split('>').next()).map(|model| model.trim_start_matches('<').to_string()).unwrap_or_default();
    let headers = if serves.as_deref() == Some("mac") {
        let body = serde_json::json!({ "identifier": "AAAAAAAAAAAAAAAAAAAAAA==", "adi_pb": "AA==" });
        let reply: Value = client.post(format!("{url}/v3/get_headers")).json(&body).send().await?.error_for_status()?.json().await?;
        let present = |name: &str| reply.get(name).and_then(Value::as_str).is_some_and(|value| value.len() > 8);
        Some(present("X-Apple-I-MD") && present("X-Apple-I-MD-M"))
    } else {
        None
    };
    Ok(AnisetteCheck { serves, claims, headers })
}

/// The code of the GrandSlam error behind `error` (-22411, -80045...), if one is.
pub(crate) fn auth_code(error: &Report) -> Option<i64> {
    error.iter_reports().find_map(|cause| match cause.downcast_current_context::<isideload::SideloadError>()? {
        isideload::SideloadError::AuthWithMessage(code, _) => Some(*code),
        _ => None,
    })
}

/// Apple's GrandSlam service can transiently return 503 during either SRP request. Retry only
/// those two transport failures; authentication rejections and all later stages stay single-shot.
fn is_transient_srp_503(error: &Report) -> bool {
    let srp_request = error.iter_reports().any(|cause| {
        matches!(
            cause.format_current_context().to_string().as_str(),
            "Failed to send initial login request" | "Failed to send proof login request"
        )
    });
    let service_unavailable = error.iter_reports().any(|cause| {
        if let Some(error) = cause.downcast_current_context::<reqwest::Error>() {
            return error.status() == Some(reqwest::StatusCode::SERVICE_UNAVAILABLE);
        }
        if let Some(reqwest_middleware::Error::Reqwest(error)) =
            cause.downcast_current_context::<reqwest_middleware::Error>()
        {
            return error.status() == Some(reqwest::StatusCode::SERVICE_UNAVAILABLE);
        }
        false
    });
    srp_request && service_unavailable
}

/// Waits before each retry of a request GrandSlam answered 503, and so how many retries there are. Apple's 503s
/// come in bursts that last a minute or more (a sample of 30 requests on 2026-12-03 got 25 of them, from two
/// networks alike), so one retry after 10 s mostly failed too (#22); Xcode signs in through the same bursts.
const GRANDSLAM_503_RETRY_DELAYS: [std::time::Duration; 4] = [
    std::time::Duration::from_secs(5),
    std::time::Duration::from_secs(10),
    std::time::Duration::from_secs(20),
    std::time::Duration::from_secs(30),
];

/// Whether `error` is an HTTP 503 from `request` (the message of the context that names the failed request).
fn is_503_of(error: &Report, request: &str) -> bool {
    error.iter_reports().any(|cause| cause.format_current_context().to_string() == request)
        && error.iter_reports().any(|cause| {
            if let Some(error) = cause.downcast_current_context::<reqwest::Error>() {
                return error.status() == Some(reqwest::StatusCode::SERVICE_UNAVAILABLE);
            }
            if let Some(reqwest_middleware::Error::Reqwest(error)) = cause.downcast_current_context::<reqwest_middleware::Error>() {
                return error.status() == Some(reqwest::StatusCode::SERVICE_UNAVAILABLE);
            }
            false
        })
}

/// The Xcode app-token request is read-only and can be repeated when GrandSlam returns 503.
async fn developer_session_with_retry(account: &mut AppleAccount) -> Result<DeveloperSession, Report> {
    let mut result = DeveloperSession::from_account(account).await;
    for delay in GRANDSLAM_503_RETRY_DELAYS {
        match &result {
            Err(error) if is_503_of(error, "Failed to send app token request") => {
                tracing::warn!("GrandSlam returned HTTP 503 during Xcode token request; retrying after {} seconds", delay.as_secs());
                tokio::time::sleep(delay).await;
                result = DeveloperSession::from_account(account).await;
            }
            _ => break,
        }
    }
    result
}

/// Signs in with an Apple ID (anisette from the v3 server at `anisette_url`, or the built-in
/// provider for [`BUILTIN_ANISETTE`]; state kept in `<data_dir>/storage.json`) and opens a
/// developer session. `two_factor` answers 2FA.
/// Returns the session and `{email, team, teams}`.
pub async fn sign_in(
    email: &str,
    password: String,
    anisette_url: &str,
    data_dir: &std::path::Path,
    two_factor: impl Fn(&TwoFactorCallbackParams) -> TwoFactorCallbackResponse + Send + Sync,
) -> Result<(Session, Value), Report> {
    sign_in_with_proxy(email, password, anisette_url, None, data_dir, two_factor).await
}

/// The anisette address as a log line: the host of a server, never its path or query.
fn anisette_label(address: &str) -> String {
    reqwest::Url::parse(address).ok().and_then(|url| url.host_str().map(|host| format!("server {host}"))).unwrap_or_else(|| "built in".to_string())
}

/// Sign in with an optional device-local CONNECT adapter. Apple TLS remains in this process.
async fn sign_in_with_proxy(
    email: &str,
    password: String,
    anisette_url: &str,
    apple_proxy: Option<String>,
    data_dir: &std::path::Path,
    two_factor: impl Fn(&TwoFactorCallbackParams) -> TwoFactorCallbackResponse + Send + Sync,
) -> Result<(Session, Value), Report> {
    let retain_authenticated = apple_proxy.is_some();
    *PENDING_DEVELOPER.lock().unwrap() = None;
    std::fs::create_dir_all(data_dir)?;
    let storage_path = data_dir.join("storage.json");
    let anisette_url = anisette_address(anisette_url, data_dir).await?;
    // Claim the platform the anisette was made on, or Apple refuses the sign-in (claimed_platform).
    let claim = claimed_platform::claim_for(&anisette_url).await?;
    let served = claim.served;
    // Which anisette and which claimed platform: the first things to know when Apple refuses or
    // stays quiet. The address is a host or "built in", never a credential.
    tracing::info!("Sign-in: anisette {} claims {:?}", anisette_label(&anisette_url), served);
    let after_sign_in = claim.after_sign_in();
    let anisette = claimed_platform::ClaimedPlatform::new(
        RemoteV3AnisetteProvider::new(&anisette_url, Box::new(FileStorage::open(
            if served == claimed_platform::Served::Windows { data_dir.join("anisette-windows.json") }
            else { storage_path.clone() }
        )), "0".to_string())?,
        claim,
    );
    let two_factor = &two_factor;
    let callback = |params: TwoFactorCallbackParams| {
        let response = two_factor(&params);
        async move { Ok(response) }
    };
    let refused = |error: Report| {
        if auth_code(&error) == Some(-80045) {
            error.context(REFUSED_ANISETTE).into_dynamic()
        } else {
            error.context("Apple ID sign-in failed").into_dynamic()
        }
    };
    let mut account = AppleAccount::builder(email).anisette_provider(anisette).proxy_url(apple_proxy).build().await.map_err(refused)?;
    let mut login = account.login(&password, callback).await;
    for delay in GRANDSLAM_503_RETRY_DELAYS {
        match &login {
            Err(error) if is_transient_srp_503(error) => {
                tracing::warn!("GrandSlam returned HTTP 503 during SRP; retrying after {} seconds", delay.as_secs());
                tokio::time::sleep(delay).await;
                login = account.login(&password, callback).await;
            }
            _ => break,
        }
    }
    login.map_err(refused)?;

    // The Xcode token, and the developer requests made with it, may need another claim than the
    // sign-in (claimed_platform, `after_sign_in`).
    let signing_in = account.grandslam_client.clone();
    let claim_after_sign_in = |account: &mut AppleAccount| {
        if let Some(client_info) = &after_sign_in {
            account.grandslam_client = Arc::new(signing_in.claiming(client_info.clone()));
        }
    };
    claim_after_sign_in(&mut account);
    let developer_result = async {
        let session = match developer_session_with_retry(&mut account).await {
            Ok(session) => session,
            // Claiming Android, a sign-in Apple doesn't trust yet gets no 2FA step and no Xcode token (-22411)
            // until the code it pushes to the trusted devices is checked: sign in again, which pushes one, and
            // check it (vendor/isideload, code_after_login).
            Err(error) if served == claimed_platform::Served::Android && auth_code(&error) == Some(-22411) => {
                account.grandslam_client = signing_in.clone();
                account.code_after_login = true;
                account.login(&password, callback).await.map_err(refused)?;
                claim_after_sign_in(&mut account);
                developer_session_with_retry(&mut account).await.context("Failed to open a developer session")?
            }
            // Windows CoreADI signs in as Windows, but Apple rejects its Xcode-token request with -80046. Retry
            // just the developer-token phase with the existing Mac/Xcode metadata; keep the successful login and
            // its Windows identity.
            Err(error) if served == claimed_platform::Served::Windows && auth_code(&error) == Some(-80046) => {
                tracing::info!("Windows login succeeded; retrying the refused Xcode token with Mac client metadata");
                account.grandslam_client = Arc::new(signing_in.claiming(isideload::anisette::AnisetteClientInfo {
                    client_info: claimed_platform::XCODE_MAC_CLIENT_INFO.to_string(),
                    user_agent: claimed_platform::XCODE_MAC_USER_AGENT.to_string(),
                }));
                developer_session_with_retry(&mut account).await
                    .context("Failed to open the Xcode session using Mac client metadata after Windows-claim rejection")?
            }
            Err(error) if served == claimed_platform::Served::Android && auth_code(&error) == Some(-80046) => {
                return Err(error.context(REFUSED_ANDROID_ANISETTE).into_dynamic());
            }
            Err(error) => return Err(error.context("Failed to open a developer session").into_dynamic()),
        };
        complete_developer_session(email, data_dir, session).await
    }.await;
    drop(password);
    match developer_result {
        Ok(result) => Ok(result),
        Err(error) => {
            if retain_authenticated && served != claimed_platform::Served::Android {
                retain_developer(PendingDeveloper {
                    account, original: signing_in, data_dir: data_dir.to_path_buf(),
                    started: std::time::Instant::now(),
                });
                return Err(error.context("Apple ID verified; developer access is pending. Retry developer sign-in without re-entering the password.").into_dynamic());
            }
            Err(error)
        }
    }
}

async fn complete_developer_session(
    email: &str,
    data_dir: &std::path::Path,
    session: DeveloperSession,
) -> Result<(Session, Value), Report> {
    let storage_path = data_dir.join("storage.json");
    let mut sideloader: Sideloader<MaxCertsCallbackBox, ExtensionsBehaviorCallbackBox> = SideloaderBuilder::new(session, email.to_string())
        .team_selection(TeamSelection::First)
        // Never revoke someone's existing certificates on our own: report instead.
        .max_certs_behavior(MaxCertsBehavior::Error)
        .storage(Box::new(FileStorage::open(storage_path)))
        .machine_name(account::MACHINE_NAME.to_string())
        .delete_app_after_install(false)
        .build();
    let teams = isideload::dev::teams::TeamsApi::list_teams(sideloader.get_dev_session()).await?;
    let team = sideloader.get_team().await?;
    let result = json!({
        "email": email,
        "team": team_info(&team),
        "teams": teams.iter().map(team_info).collect::<Vec<_>>(),
    });
    let session = Session {
        email: email.to_string(),
        team,
        data_dir: data_dir.to_path_buf(),
        sideloader,
        allow_new_certificate: false,
        certificate_checked: None,
    };
    Ok((session, result))
}

/// Registers the device on the session's team (tolerating "already registered"), then signs
/// the app or IPA at `app_path` for it. Returns `{signedPath, devices, strippedExtensions}`.
pub async fn sign_with_apple_id(
    session: &mut Session,
    app_path: PathBuf,
    udid: &str,
    device_name: &str,
    strip_extensions: bool,
    platform: identity::Platform,
) -> Result<Value, Report> {
    sign_with_apple_id_as(session, app_path, udid, device_name, strip_extensions, platform, None).await
}

/// Signs under an explicitly assigned portal identifier, preserving the source app's special handling.
pub async fn sign_with_apple_id_as(
    session: &mut Session, app_path: PathBuf, udid: &str, device_name: &str,
    strip_extensions: bool, platform: identity::Platform, assigned_id: Option<&str>,
) -> Result<Value, Report> {
    identity::check_app_platform(&app_path, platform)?;
    if assigned_id.is_some() {
        let inventory = install_plan::inspect(&app_path)?;
        inventory.validate(&inventory.extensions.iter().map(|e| e.id.clone()).collect::<Vec<_>>(), true)?;
    }
    let mut app_path = app_path;
    let mut stripped = Vec::new();
    if strip_extensions {
        (app_path, stripped) = extract_without_extensions(&app_path)?;
    }
    // A self-refresh may carry a pooled identifier, including one whose portal entry expired.
    // Retain it only when its embedded profile claims this exact identifier for our team.
    let retained_id = if assigned_id.is_none() && app_path.is_dir() {
        api::bundle_id(&app_path).filter(|id| {
            std::fs::read(app_path.join("embedded.mobileprovision")).ok()
                .and_then(|bytes| apparition_signer::ProvisioningProfile::parse(&bytes).ok())
                .is_some_and(|profile| profile.entitlements().get("application-identifier").and_then(plist::Value::as_string)
                    == Some(format!("{}.{id}", session.team.team_id).as_str()))
        })
    } else { None };
    let assigned_id = assigned_id.or(retained_id.as_deref());
    let team = session.team.clone();
    // Entitlements the app asks for that only a capability on its App ID puts in the profile.
    let asked = identity::app_entitlements(&app_path).unwrap_or_default();
    let capabilities: Vec<String> = CAPABILITIES
        .iter()
        .filter(|(entitlement, _)| asked.get(entitlement).and_then(plist::Value::as_boolean) == Some(true))
        .map(|(_, capability)| capability.to_string())
        .collect();
    // A watch app is installed by the Watch, which checks its profile lists the Watch's UDID.
    // Watches share the iOS device list (Xcode's portal data: watchOS inherits iOS, with no
    // sub-platform as tvOS has), and the watch app's App ID gets an iOS team profile like the rest.
    let watch_only = identity::is_watch_only(&app_path);
    let has_watch_app = watch_only || install_plan::inspect(&app_path).is_ok_and(|inventory| inventory.has_watch_app());
    let watches = if has_watch_app { watch::known(&session.data_dir, udid) } else { Vec::new() };
    if watch_only && watches.is_empty() {
        bail!("This is an Apple Watch app, but no Apple Watch paired with this iPhone is known. Connect the iPhone so Apparition can see its Watch, then try again");
    }
    let dev = session.sideloader.get_dev_session();
    dev.ensure_device_registered(&team, device_name, udid, None)
        .await
        .context("Device registration failed")?;
    for watch in &watches {
        dev.ensure_device_registered(&team, &watch.name, &watch.udid, None)
            .await
            .context(format!("Registering the Apple Watch {} failed", watch.name))?;
    }
    let devices = dev.list_devices(&team, None).await?;
    let registered: Vec<Value> = devices
        .iter()
        .map(|d| json!({"name": d.name, "udid": d.device_number, "status": d.status}))
        .collect();

    // isideload stores a new key before asking Apple for its certificate: one Apple refused for
    // want of room (7460) would sit there unused, and an import later say it replaced one.
    check_certificate(session).await?;
    let had_key = share::stored_public_key(&session.data_dir, &session.email).is_some();
    let signed = session
        .sideloader
        .sign_app(app_path, Some(team.clone()), &capabilities, None::<fn(f32) -> std::future::Ready<()>>, None, Some(udid), assigned_id)
        .await;
    if let Err(error) = &signed
        && !had_key
        && developer_code(error) == Some(7460)
    {
        share::forget_key(&session.data_dir, &session.email);
    }
    let (signed, _) = signed.context("Signing failed")?;
    let mut result = json!({"signedPath": signed.to_string_lossy(), "devices": registered, "strippedExtensions": stripped});
    if has_watch_app {
        result["watches"] = json!(watches);
    }
    if watch_only {
        // The signed app is itself the Watch app: nothing goes to the iPhone.
        result["watchOnly"] = json!(true);
    }
    if !capabilities.is_empty() {
        let signed_with: Vec<&str> = identity::app_entitlements(&signed)
            .map(|e| CAPABILITIES.iter().filter(|(key, _)| e.contains_key(key)).map(|(key, _)| *key).collect())
            .unwrap_or_default();
        result["capabilities"] = json!({"requested": capabilities, "signed": signed_with});
    }
    Ok(result)
}

/// App entitlements that need a capability turned on for the App ID, and its portal ID.
const CAPABILITIES: &[(&str, &str)] = &[
    ("com.apple.developer.kernel.increased-memory-limit", "INCREASED_MEMORY_LIMIT"),
    ("com.apple.developer.kernel.extended-virtual-addressing", "EXTENDED_VIRTUAL_ADDRESSING"),
];

/// Why each capability in `report` (`sign_with_apple_id`'s `capabilities`) didn't reach the
/// signed app at `signed`: asks Apple for it again, alone, and keeps the reply, since signing only
/// logs it. A free team gets "not eligible" for EXTENDED_VIRTUAL_ADDRESSING. Costs a request per
/// capability missing, so it's for showing a person, not for every refresh.
pub async fn capability_refusals(session: &mut Session, signed: &std::path::Path, report: &Value) -> serde_json::Map<String, Value> {
    let signed_with: Vec<&str> = report["signed"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
    let missing: Vec<String> = report["requested"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .filter(|capability| CAPABILITIES.iter().any(|(key, id)| id == capability && !signed_with.contains(key)))
        .map(str::to_string)
        .collect();
    let mut refused = serde_json::Map::new();
    if missing.is_empty() {
        return refused;
    }
    let team = session.team.clone();
    let dev = session.sideloader.get_dev_session();
    let app_id = async {
        let bundle_id = api::bundle_id(signed).ok_or_else(|| report!("the signed app has no bundle ID"))?;
        let ids = dev.list_app_ids(&team, None).await?;
        ids.app_ids.into_iter().find(|id| id.identifier == bundle_id).ok_or_else(|| report!("no App ID {bundle_id}"))
    }
    .await;
    for capability in missing {
        let reason = match &app_id {
            Ok(app_id) => match dev.enable_capabilities(&team, app_id, std::slice::from_ref(&capability)).await {
                Ok(()) => "accepted, but the profile doesn't grant it".to_string(),
                Err(error) => errors::describe(&error),
            },
            Err(error) => errors::describe(error),
        };
        refused.insert(capability, json!(reason));
    }
    refused
}

static RUNTIME: OnceLock<tokio::runtime::Runtime> = OnceLock::new();
static SESSION: Mutex<Option<Session>> = Mutex::new(None);

/// Authenticated secrets remain only in device memory; never contains the password.
struct PendingDeveloper {
    account: AppleAccount,
    original: Arc<isideload::auth::grandslam::GrandSlam>,
    data_dir: PathBuf,
    started: std::time::Instant,
}
static PENDING_DEVELOPER: Mutex<Option<PendingDeveloper>> = Mutex::new(None);
const DEVELOPER_RETRY_LIFETIME: std::time::Duration = std::time::Duration::from_secs(15 * 60);

fn retain_developer(pending: PendingDeveloper) {
    let started = pending.started;
    let remaining = DEVELOPER_RETRY_LIFETIME.saturating_sub(started.elapsed());
    *PENDING_DEVELOPER.lock().unwrap() = Some(pending);
    tokio::spawn(async move {
        tokio::time::sleep(remaining).await;
        let mut current = PENDING_DEVELOPER.lock().unwrap();
        if current.as_ref().is_some_and(|value| value.started == started) { *current = None; }
    });
}



fn runtime() -> &'static tokio::runtime::Runtime {
    RUNTIME.get_or_init(|| {
        let _ = rustls::crypto::ring::default_provider().install_default();
        errors::install_hooks();
        let _ = isideload::init();
        // Windows gives threads 1 MiB of stack (Unix 8 MiB); unoptimised builds overflow it.
        tokio::runtime::Builder::new_multi_thread().thread_stack_size(8 << 20).enable_all().build().expect("tokio runtime")
    })
}

/// A key-value store in one JSON file. Holds the anisette state and the signing identity.
///
/// Reads and writes go through to the file, so instances opened at different times agree: the
/// anisette provider's, the session's, and an import's (a key shared from another device is then
/// what the next signing uses, without signing in again).
struct FileStorage {
    path: PathBuf,
    /// What the file held when last read, for when it can't be read.
    values: Mutex<HashMap<String, String>>,
}

impl FileStorage {
    fn open(path: PathBuf) -> Self {
        let storage = Self { path, values: Mutex::default() };
        drop(storage.current());
        storage
    }

    /// The values now on disk (or the last ones read, if the file can't be read), locked.
    fn current(&self) -> std::sync::MutexGuard<'_, HashMap<String, String>> {
        let mut values = self.values.lock().unwrap();
        if let Some(on_disk) = std::fs::read(&self.path).ok().and_then(|data| serde_json::from_slice(&data).ok()) {
            *values = on_disk;
        }
        values
    }

    fn get(&self, key: &str) -> Option<String> {
        self.current().get(key).cloned()
    }

    fn put(&self, key: &str, value: &str) -> Result<(), Report> {
        self.store(key, value)
    }
}

impl SideloadingStorage for FileStorage {
    /// Writes `key` into what's on disk now (an empty value removes it).
    fn store(&self, key: &str, value: &str) -> Result<(), Report> {
        let mut values = self.current();
        if value.is_empty() {
            values.remove(key);
        } else {
            values.insert(key.to_string(), value.to_string());
        }
        std::fs::write(&self.path, serde_json::to_vec(&*values)?)?;
        Ok(())
    }

    fn retrieve(&self, key: &str) -> Result<Option<String>, Report> {
        Ok(self.get(key))
    }
}

/// Asked for a 2FA response. `params_json` describes the request; the callback returns a
/// string that stays valid until the next call: `code:<digits>`, `devices`, `sms:<id>`,
/// `resend` or `abort` (NULL also aborts).
pub type TwoFactorFn = extern "C" fn(context: *mut c_void, params_json: *const c_char) -> *const c_char;

struct Callback {
    function: TwoFactorFn,
    context: usize,
}

impl Callback {
    fn ask(&self, params: &TwoFactorCallbackParams) -> TwoFactorCallbackResponse {
        let numbers: Vec<Value> = params
            .numbers
            .iter()
            .map(|n| json!({"id": n.id, "number": n.number_with_dial_code}))
            .collect();
        let request = json!({
            "lastError": params.last_error,
            "unknown": params.unknown,
            "sms": params.sms,
            "numbers": numbers,
            "selectedNumberId": params.selected_number_id,
        });
        let request = CString::new(request.to_string()).unwrap_or_default();
        let reply = (self.function)(self.context as *mut c_void, request.as_ptr());
        if reply.is_null() {
            return TwoFactorCallbackResponse::Abort;
        }
        let reply = unsafe { CStr::from_ptr(reply) }.to_string_lossy().trim().to_string();
        match reply.split_once(':') {
            Some(("code", code)) => TwoFactorCallbackResponse::SubmitCode(code.trim().to_string()),
            Some(("sms", id)) => id
                .trim()
                .parse()
                .map(TwoFactorCallbackResponse::SendSms)
                .unwrap_or(TwoFactorCallbackResponse::Abort),
            _ => match reply.as_str() {
                "devices" => TwoFactorCallbackResponse::SendToDevices,
                "resend" => TwoFactorCallbackResponse::ResendCode,
                _ => TwoFactorCallbackResponse::Abort,
            },
        }
    }
}

fn reply(result: Result<Value, Report>) -> *mut c_char {
    let value = match result {
        Ok(Value::Object(mut map)) => {
            map.insert("ok".into(), true.into());
            Value::Object(map)
        }
        Ok(other) => json!({"ok": true, "value": other}),
        Err(error) => {
            let text = errors::describe(&error);
            // A security-key-only account answers the 2FA step with a WebAuthn challenge, and
            // isideload reports the raw response (account name, key names) as the error.
            if text.contains("fsaChallenge") {
                json!({
                    "ok": false,
                    "code": "securityKeysRequired",
                    "error": "This Apple ID uses security keys for two-factor authentication, which Apparition can't answer on the headset. Use an Apple ID without security keys.",
                })
            } else if stop::is_stopped(&error) {
                json!({"ok": false, "code": "stopped", "error": stop::STOPPED})
            } else if is_shared_certificate(&error) {
                json!({"ok": false, "code": "sharedCertificate", "error": text})
            } else if tunnel::is_pairing_rejected(&error) {
                json!({"ok": false, "code": "pairingRejected", "error": text})
            } else {
                json!({"ok": false, "error": text})
            }
        }
    };
    CString::new(value.to_string()).unwrap_or_default().into_raw()
}

unsafe fn text(pointer: *const c_char) -> Result<String, Report> {
    if pointer.is_null() {
        bail!("missing argument");
    }
    Ok(unsafe { CStr::from_ptr(pointer) }.to_str()?.to_string())
}

#[derive(Serialize)]
struct TeamInfo {
    id: String,
    name: Option<String>,
    kind: Option<String>,
}

fn team_info(team: &DeveloperTeam) -> TeamInfo {
    TeamInfo { id: team.team_id.clone(), name: team.name.clone(), kind: team.r#type.clone() }
}

/// Frees a string returned by any `apparition_*` call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn apparition_string_free(string: *mut c_char) {
    if !string.is_null() {
        drop(unsafe { CString::from_raw(string) });
    }
}

/// Sends the Rust side's tracing output (isideload, idevice, the signer) to `log_path` only (info
/// and up, idevice's debug). Call once, before anything else; this is the only subscriber
/// (idevice's own logger is not started, as it also wrote to stdout). Nothing goes to the device
/// console: Apple's error text passed on here can name the team, and bundle IDs carry its ID.
///
/// apple_codesign is held to errors: it logs every bundle it signs at warn, naming the signing
/// certificate, whose name on a free account is the Apple ID's email address.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn apparition_init_logging(log_path: *const c_char) {
    let Ok(path) = (unsafe { text(log_path) }) else { return };
    init_logging(std::path::Path::new(&path), true);
    // A panic's message goes to stderr, which nothing keeps on a device: write it to the log
    // too, so a crash report that shows only `panic_cannot_unwind` can be traced to its cause.
    let default = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        tracing::error!("panic: {info}");
        default(info);
    }));
}

/// Past this size the log is moved to `<name>.1` (replacing the one before) at the next launch.
const LOG_ROTATE_BYTES: u64 = 4 * 1024 * 1024;

/// [`apparition_init_logging`] for Rust callers (the desktop app and the command line). The file
/// is appended to, so an attempt from an earlier launch is still there, and one session line marks
/// each launch. `idevice_debug` adds idevice's debug output, which includes the device's whole app
/// list, so only the iPhone/iPad/Vision app asks for it.
///
/// The verbose record of a sign-in's requests to Apple (see [`verbose`]) goes to a file of its own
/// beside this one, and only once something switches it on; `APPARITION_VERBOSE=1` does here.
pub fn init_logging(path: &std::path::Path, idevice_debug: bool) {
    use std::io::Write;
    use tracing::level_filters::LevelFilter;
    use tracing_subscriber::{filter::Targets, prelude::*};

    if let Some(folder) = path.parent() {
        let _ = std::fs::create_dir_all(folder);
    }
    if std::fs::metadata(path).is_ok_and(|meta| meta.len() > LOG_ROTATE_BYTES) {
        let mut older = path.as_os_str().to_owned();
        older.push(".1");
        let _ = std::fs::rename(path, older);
    }
    let Ok(mut file) = std::fs::OpenOptions::new().create(true).append(true).open(path) else { return };
    let program = std::env::current_exe().ok().and_then(|exe| exe.file_name().map(|name| name.to_string_lossy().into_owned())).unwrap_or_default();
    let _ = writeln!(file, "---- {program} started ({} {}) ----", std::env::consts::OS, std::env::consts::ARCH);
    let targets = Targets::new()
        .with_default(LevelFilter::INFO)
        .with_target("idevice", if idevice_debug { LevelFilter::DEBUG } else { LevelFilter::INFO })
        // Never idevice's pairing debug output, whatever `idevice_debug` says: it prints the
        // RemotePairing pairing file (its private key included) and the decrypted pair-setup and
        // pair-verify TLVs. The log is shared in debug traces and read by people and models.
        .with_target("idevice::remote_pairing", LevelFilter::INFO)
        .with_target("apple_codesign", LevelFilter::ERROR)
        // Never the ordinary log: the verbose record has a file of its own.
        .with_target(isideload::auth::wire_log::TARGET, LevelFilter::OFF);
    let verbose_path = path.with_file_name(verbose::FILE_NAME);
    verbose::remember_path(verbose_path.clone());
    let record = tracing_subscriber::fmt::layer()
        .with_writer(verbose::Sink(verbose_path))
        .with_ansi(false)
        .with_filter(Targets::new().with_target(isideload::auth::wire_log::TARGET, LevelFilter::INFO));
    let started = tracing_subscriber::registry()
        .with(tracing_subscriber::fmt::layer().with_writer(Mutex::new(file)).with_ansi(false).with_filter(targets))
        .with(record)
        .try_init()
        .is_ok();
    if started && verbose::asked_for_by_environment() {
        verbose::set(true);
    }
}

/// Signs in with an Apple ID and opens a developer session, replacing any previous one.
/// Returns `{ok, email, team, teams}` or `{ok: false, error}`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn apparition_login(
    email: *const c_char,
    password: *const c_char,
    anisette_url: *const c_char,
    apple_proxy: *const c_char,
    data_dir: *const c_char,
    two_factor: TwoFactorFn,
    context: *mut c_void,
) -> *mut c_char {
    let callback = Callback { function: two_factor, context: context as usize };
    reply((|| {
        let email = unsafe { text(email) }?;
        let password = unsafe { text(password) }?;
        let anisette_url = unsafe { text(anisette_url) }?;
        let apple_proxy = unsafe { text(apple_proxy) }?;
        let apple_proxy = loopback_apple_proxy(&apple_proxy)?;
        let data_dir = PathBuf::from(unsafe { text(data_dir) }?);
        runtime().block_on(crate::stop::stoppable(async move {
            let (session, result) = sign_in_with_proxy(&email, password, &anisette_url, apple_proxy, &data_dir, |params| callback.ask(params)).await?;
            *SESSION.lock().unwrap() = Some(session);
            Ok(result)
        }))
    })())
}

// Only our in-process loopback adapter is accepted, never a remote plaintext proxy.
fn loopback_apple_proxy(address: &str) -> Result<Option<String>, Report> {
    if address.is_empty() { return Ok(None); }
    let url = reqwest::Url::parse(address)?;
    if url.scheme() != "http" || url.host_str() != Some("127.0.0.1") || url.port().is_none()
        || !url.username().is_empty() || url.password().is_some()
        || url.path() != "/" || url.query().is_some() || url.fragment().is_some() {
        bail!("Apple relay adapter must be a loopback HTTP proxy");
    }
    Ok(Some(address.to_string()))
}

/// Checks the configured companion and Apple's TLS URL bag without using an Apple account.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn apparition_check_apple_relay(adapter: *const c_char) -> *mut c_char {
    reply((|| {
        let adapter = unsafe { text(adapter) }?;
        let proxy = loopback_apple_proxy(&adapter)?;
        if proxy.is_none() { bail!("Apple relay adapter is missing"); }
        runtime().block_on(crate::stop::stoppable(async move {
            let claim = claimed_platform::claim_for(&adapter).await?;
            let info = isideload::anisette::AnisetteClientInfo {
                client_info: claim.client_info,
                user_agent: claim.user_agent,
            };
            let _ = isideload::auth::grandslam::GrandSlam::new(info, false, proxy).await?;
            Ok(json!({"anisette": true, "appleTLS": true, "urlBag": true}))
        }))
    })())
}

/// Verify provider acceptance with a unique reserved .invalid identity, never a real account.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn apparition_check_apple_sign_in(adapter: *const c_char) -> *mut c_char {
    reply((|| {
        let adapter = unsafe { text(adapter) }?;
        let proxy = loopback_apple_proxy(&adapter)?;
        if proxy.is_none() { bail!("Apple relay adapter is missing"); }
        runtime().block_on(crate::stop::stoppable(async move {
            let claim = claimed_platform::claim_for(&adapter).await?;
            let served = claim.served;
            let provider = claimed_platform::ClaimedPlatform::new(
                RemoteV3AnisetteProvider::new(&adapter, Box::new(isideload::util::storage::InMemoryStorage::new()), "0".into())?,
                claim,
            );
            let stamp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)?.as_nanos();
            let email = format!("apparition-check-{stamp}@example.invalid");
            let mut account = AppleAccount::builder(&email).anisette_provider(provider)
                .proxy_url(proxy).err_429_retries(None).build().await?;
            let result = account.login("reserved-invalid-account-probe", |_| async { Ok(TwoFactorCallbackResponse::Abort) }).await;
            match result {
                Err(error) if auth_code(&error) == Some(-20970) =>
                    Ok(json!({"anisette": true, "appleTLS": true, "urlBag": true, "signInInit": true, "provider": served.name()})),
                Err(error) => Err(error.context(format!("Apple rejected the {} anisette provider during the account-free sign-in check", served.name())).into_dynamic()),
                Ok(_) => bail!("Unexpected authentication result for reserved .invalid identity"),
            }
        }))
    })())
}

/// Whether a previous login can retry developer access without its password or another 2FA.
#[unsafe(no_mangle)]
pub extern "C" fn apparition_developer_pending() -> bool {
    let mut pending = PENDING_DEVELOPER.lock().unwrap();
    if pending.as_ref().is_some_and(|value| value.started.elapsed() > DEVELOPER_RETRY_LIFETIME) {
        *pending = None;
    }
    pending.is_some()
}

/// Retry only a retained account's developer phase. Presets never expose credentials.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn apparition_retry_developer_session(claim: *const c_char) -> *mut c_char {
    reply((|| {
        let claim = unsafe { text(claim) }?;
        if !matches!(claim.as_str(), "current" | "original" | "mac") { bail!("Unknown developer retry preset"); }
        let mut pending = PENDING_DEVELOPER.lock().unwrap().take()
            .ok_or_else(|| report!("No authenticated login to retry; sign in first"))?;
        if pending.started.elapsed() > DEVELOPER_RETRY_LIFETIME { bail!("Authenticated login expired; sign in again"); }
        runtime().block_on(crate::stop::stoppable(async move {
            match claim.as_str() {
                "original" => pending.account.grandslam_client = pending.original.clone(),
                "mac" => pending.account.grandslam_client = Arc::new(pending.original.claiming(isideload::anisette::AnisetteClientInfo {
                    client_info: claimed_platform::XCODE_MAC_CLIENT_INFO.to_string(),
                    user_agent: claimed_platform::XCODE_MAC_USER_AGENT.to_string(),
                })),
                _ => {}
            }
            let remaining = DEVELOPER_RETRY_LIFETIME.saturating_sub(pending.started.elapsed())
                .min(std::time::Duration::from_secs(60));
            let result = tokio::time::timeout(remaining, async {
                let developer = developer_session_with_retry(&mut pending.account).await?;
                complete_developer_session(&pending.account.email, &pending.data_dir, developer).await
            }).await.context("Developer sign-in retry timed out; sign in again")?;
            match result {
                Ok((session, result)) => {
                    *SESSION.lock().unwrap() = Some(session);
                    Ok(result)
                }
                Err(error) => {
                    retain_developer(pending);
                    Err(error.context("Developer sign-in retry failed; authenticated login is still retained on this device").into_dynamic())
                }
            }
        }))
    })())
}

/// The signed-in account, or `{ok, signedIn: false}`.
#[unsafe(no_mangle)]
pub extern "C" fn apparition_session() -> *mut c_char {
    let guard = SESSION.lock().unwrap();
    reply(Ok(match guard.as_ref() {
        Some(session) => json!({"signedIn": true, "email": session.email, "team": team_info(&session.team)}),
        None => json!({"signedIn": false}),
    }))
}

/// Forgets the signed-in session (this process only; nothing is sent to Apple). Returns `{ok}`.
#[unsafe(no_mangle)]
pub extern "C" fn apparition_logout() -> *mut c_char {
    *SESSION.lock().unwrap() = None;
    *PENDING_DEVELOPER.lock().unwrap() = None;
    reply(Ok(json!({})))
}

/// Lets the next signing with `email` make a certificate, although Apparition on another device
/// has one on the account (signing stopped with code `sharedCertificate`). Returns `{ok}`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn apparition_allow_new_certificate(email: *const c_char) -> *mut c_char {
    reply((|| {
        let email = unsafe { text(email) }?.to_lowercase();
        let mut allowed = NEW_CERTIFICATE_ALLOWED.lock().unwrap();
        if !allowed.contains(&email) {
            allowed.push(email);
        }
        Ok(json!({}))
    })())
}

/// Registers the device on the team (tolerating "already registered"), then signs the
/// app or IPA at `app_path` for it. Returns `{ok, signedPath, devices}`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn apparition_sign(
    app_path: *const c_char,
    udid: *const c_char,
    device_name: *const c_char,
    strip_extensions: bool,
) -> *mut c_char {
    reply((|| {
        let app_path = PathBuf::from(unsafe { text(app_path) }?);
        let udid = unsafe { text(udid) }?;
        let device_name = unsafe { text(device_name) }?;
        let mut guard = SESSION.lock().unwrap();
        let session = guard.as_mut().ok_or_else(|| report!("Not signed in"))?;
        runtime().block_on(crate::stop::stoppable(sign_with_apple_id(session, app_path, &udid, &device_name, strip_extensions, identity::Platform::THIS)))
    })())
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn apparition_offline_install_plan(data: *const c_char, path: *const c_char,
    identity: *const c_char, udid: *const c_char, hint: *const c_char) -> *mut c_char {
    reply((|| {
        let hint = if hint.is_null() { None } else { identity::ProfileHint::parse(&unsafe { text(hint) }?)? };
        identity::offline_install_plan_hinted(&PathBuf::from(unsafe { text(data) }?), PathBuf::from(unsafe { text(path) }?),
            &unsafe { text(identity) }?, &unsafe { text(udid) }?, hint.as_ref(), identity::Platform::THIS)
    })())
}

/// Shared install inventory and selection bridge for all native Apple clients.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn apparition_install_inventory(path: *const c_char) -> *mut c_char {
    reply((|| {
        let inventory = install_plan::inspect(&PathBuf::from(unsafe { text(path) }?))?;
        let team = SESSION.lock().unwrap().as_ref().map(|s| s.team.team_id.clone());
        Ok(json!({"inventory": inventory, "team": team}))
    })())
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn apparition_select_extensions(path: *const c_char, selected: *const c_char) -> *mut c_char {
    reply((|| {
        let selected: Vec<String> = serde_json::from_str(&unsafe { text(selected) }?)?;
        let path = install_plan::select(&PathBuf::from(unsafe { text(path) }?), &selected)?;
        Ok(json!({"path": path}))
    })())
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn apparition_sign_assigned(path: *const c_char, udid: *const c_char,
    name: *const c_char, target: *const c_char) -> *mut c_char {
    reply((|| {
        let path = PathBuf::from(unsafe { text(path) }?);
        let udid = unsafe { text(udid) }?;
        let name = unsafe { text(name) }?;
        let target = unsafe { text(target) }?;
        let mut guard = SESSION.lock().unwrap();
        let session = guard.as_mut().ok_or_else(|| report!("Not signed in"))?;
        runtime().block_on(crate::stop::stoppable(sign_with_apple_id_as(session, path, &udid, &name, false,
            identity::Platform::THIS, Some(&target))))
    })())
}

/// Unpacks an IPA next to it and removes `Extensions/` (ExtensionKit) from the app, which a
/// re-signed app can't keep: installd rejects the extension under a renamed bundle ID.
/// Returns the unpacked .app and the names removed.
fn extract_without_extensions(ipa: &std::path::Path) -> Result<(PathBuf, Vec<String>), Report> {
    let target = std::env::temp_dir().join(format!(
        "{}_stripped",
        ipa.file_name().ok_or_else(|| report!("bad path"))?.to_string_lossy()
    ));
    let _ = std::fs::remove_dir_all(&target);
    std::fs::create_dir_all(&target)?;
    zip::ZipArchive::new(std::fs::File::open(ipa)?)?.extract(&target)?;
    let app = std::fs::read_dir(target.join("Payload"))?
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .find(|path| path.extension().is_some_and(|ext| ext == "app"))
        .ok_or_else(|| report!("no .app in Payload"))?;
    let extensions = app.join("Extensions");
    let mut removed = Vec::new();
    if extensions.is_dir() {
        for entry in std::fs::read_dir(&extensions)?.filter_map(Result::ok) {
            removed.push(entry.file_name().to_string_lossy().to_string());
        }
        std::fs::remove_dir_all(&extensions)?;
    }
    Ok((app, removed))
}

/// Installs a signed app over an open RSD tunnel (from idevice's `tunnel_create_rppairing`):
/// AFC upload to PublicStaging, then installation_proxy. The handles are borrowed.
/// Returns `{ok, elapsedMs}`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn apparition_install(
    adapter: *mut idevice_ffi::core_device_proxy::AdapterHandle,
    handshake: *mut idevice_ffi::rsd::RsdHandshakeHandle,
    app_path: *const c_char,
) -> *mut c_char {
    reply((|| {
        if adapter.is_null() || handshake.is_null() {
            bail!("missing tunnel");
        }
        let app_path = PathBuf::from(unsafe { text(app_path) }?);
        let adapter = unsafe { &mut (*adapter).0 };
        let handshake = unsafe { &mut (*handshake).0 };
        let started = std::time::Instant::now();
        runtime().block_on(crate::stop::stoppable(async {
            // installd holds an update of a running app until it closes: close it first.
            if let Some(bundle_id) = crate::api::bundle_id(&app_path) {
                crate::ipa::close_running(adapter, handshake, &bundle_id).await;
            }
            isideload::sideload::install::install_app_rsd(adapter, handshake, &app_path, |progress| {
                tracing::info!("install progress {progress}%");
            })
            .await
            .context("Install failed")?;
            Ok(json!({"elapsedMs": started.elapsed().as_millis() as u64}))
        }))
    })())
}

/// Every user app on the device, whoever installed it, from installation_proxy's Lookup over
/// the tunnel: `{ok, apps: [{bundleId, name, version, debuggable, teamId, signer}]}`. An app is
/// `debuggable` (so it can be launched with JIT) when its signature grants get-task-allow:
/// development-signed apps (Xcode, build-and-sign, SideStore), not App Store ones.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn apparition_list_apps(
    adapter: *mut idevice_ffi::core_device_proxy::AdapterHandle,
    handshake: *mut idevice_ffi::rsd::RsdHandshakeHandle,
) -> *mut c_char {
    reply((|| {
        if adapter.is_null() || handshake.is_null() {
            bail!("missing tunnel");
        }
        let adapter = unsafe { &mut (*adapter).0 };
        let handshake = unsafe { &mut (*handshake).0 };
        runtime().block_on(crate::stop::stoppable(async {
            use idevice::RsdService;
            let mut installer = idevice::installation_proxy::InstallationProxyClient::connect_rsd(adapter, handshake)
                .await
                .context("installation_proxy connect failed")?;
            let apps = installer.get_apps(Some("User"), None).await.context("app lookup failed")?;
            let string = |info: &plist::Dictionary, key: &str| info.get(key).and_then(plist::Value::as_string).map(str::to_string);
            let mut list: Vec<Value> = apps
                .into_iter()
                .filter_map(|(bundle_id, info)| {
                    let info = info.into_dictionary()?;
                    let entitlements = info.get("Entitlements").and_then(plist::Value::as_dictionary);
                    let entitlement = |key: &str| entitlements.and_then(|e| e.get(key));
                    Some(json!({
                        "bundleId": bundle_id,
                        "name": string(&info, "CFBundleDisplayName").or_else(|| string(&info, "CFBundleName")).unwrap_or_else(|| bundle_id.clone()),
                        "version": string(&info, "CFBundleShortVersionString"),
                        "build": string(&info, "CFBundleVersion"),
                        "deviceFamily": info.get("UIDeviceFamily").and_then(plist::Value::as_array)
                            .map(|families| families.iter().filter_map(plist::Value::as_unsigned_integer).collect::<Vec<_>>()),
                        "debuggable": entitlement("get-task-allow").and_then(plist::Value::as_boolean).unwrap_or(false),
                        "teamId": entitlement("com.apple.developer.team-identifier").and_then(plist::Value::as_string),
                        "signer": string(&info, "SignerIdentity"),
                        // TEAM.com.example.app: which App ID's profile signed it, for re-signing it the same way.
                        "applicationIdentifier": entitlement("application-identifier").and_then(plist::Value::as_string),
                    }))
                })
                .collect();
            list.sort_by_key(|app| app["name"].as_str().unwrap_or_default().to_lowercase());
            Ok(json!({ "apps": list }))
        }))
    })())
}

/// Deletes `bundle_id` and its data from the device through installation_proxy over the
/// tunnel. Returns `{ok}`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn apparition_uninstall(
    adapter: *mut idevice_ffi::core_device_proxy::AdapterHandle,
    handshake: *mut idevice_ffi::rsd::RsdHandshakeHandle,
    bundle_id: *const c_char,
) -> *mut c_char {
    reply((|| {
        if adapter.is_null() || handshake.is_null() {
            bail!("missing tunnel");
        }
        let bundle_id = unsafe { text(bundle_id) }?;
        let adapter = unsafe { &mut (*adapter).0 };
        let handshake = unsafe { &mut (*handshake).0 };
        runtime().block_on(crate::stop::stoppable(async {
            use idevice::RsdService;
            let mut installer = idevice::installation_proxy::InstallationProxyClient::connect_rsd(adapter, handshake)
                .await
                .context("installation_proxy connect failed")?;
            installer.uninstall(bundle_id, None).await.context("Uninstall failed")?;
            Ok(json!({}))
        }))
    })())
}

// MARK: Developer Disk Image

/// Checks the three Developer Disk Image files downloaded into `dir` (Image.dmg, its trust cache and
/// BuildManifest.plist) against each other, so a damaged download is refused before it replaces a good
/// copy. Returns `{ok}`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn apparition_ddi_check(dir: *const c_char) -> *mut c_char {
    reply((|| {
        if dir.is_null() {
            bail!("missing folder");
        }
        let dir = PathBuf::from(unsafe { text(dir) }?);
        ddi::from_files(&dir)?;
        Ok(json!({}))
    })())
}

/// Makes sure the personalized Developer Disk Image is mounted (debugserver needs it), mounting
/// the one whose files are in `dir` when none is. `dir` may be null to only check. Returns
/// `{ok, mounted: "already" | "now" | false, needsFiles?}`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn apparition_ensure_ddi(
    adapter: *mut idevice_ffi::core_device_proxy::AdapterHandle,
    handshake: *mut idevice_ffi::rsd::RsdHandshakeHandle,
    bundle: *const c_char,
) -> *mut c_char {
    reply((|| {
        if adapter.is_null() || handshake.is_null() {
            bail!("missing tunnel");
        }
        let bundle = if bundle.is_null() { None } else { Some(PathBuf::from(unsafe { text(bundle) }?)) };
        let adapter = unsafe { &mut (*adapter).0 };
        let handshake = unsafe { &mut (*handshake).0 };
        runtime().block_on(ddi::ensure(adapter, handshake, bundle.as_deref()))
    })())
}

// MARK: JIT

/// Launches `bundle_id` suspended over the tunnel, attaches debugserver, and serves its JIT
/// requests (see `jit`). Waits up to `wait_seconds` (0: no limit) for the first request (UTM
/// asks when a VM starts). Returns `{ok, pid, events, preparedBytes, detached, ended}`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn apparition_launch_jit(
    adapter: *mut idevice_ffi::core_device_proxy::AdapterHandle,
    handshake: *mut idevice_ffi::rsd::RsdHandshakeHandle,
    bundle_id: *const c_char,
    wait_seconds: u32,
) -> *mut c_char {
    reply((|| {
        if adapter.is_null() || handshake.is_null() {
            bail!("missing tunnel");
        }
        let bundle_id = unsafe { text(bundle_id) }?;
        let adapter = unsafe { &mut (*adapter).0 };
        let handshake = unsafe { &mut (*handshake).0 };
        runtime().block_on(jit::serve(adapter, handshake, jit::Target::Launch(&bundle_id), wait_seconds, &mut |_| {}))
    })())
}

/// Asks the JIT session serving `key` (a bundle ID or a pid) to detach now, leaving the app
/// running without a debugger; that session's call then returns with `ended: "stopped"`.
/// Returns `{ok, stopped}` (false: no session served it).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn apparition_jit_stop(key: *const c_char) -> *mut c_char {
    reply((|| {
        let key = unsafe { text(key) }?;
        Ok(json!({ "stopped": jit::stop(&key) }))
    })())
}

/// Attaches debugserver to the running process `pid` (0: `bundle_id`'s running process) and
/// serves its JIT requests, as `apparition_launch_jit` does. With `bundle_id`, that app is
/// brought back to the front once attached: it asked from its own screen (Madeira's Enable
/// JIT, through an `enable-jit` link), and opening Apparition left it. `bundle_id` may be null
/// when `pid` is given. Returns the same reply.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn apparition_attach_jit(
    adapter: *mut idevice_ffi::core_device_proxy::AdapterHandle,
    handshake: *mut idevice_ffi::rsd::RsdHandshakeHandle,
    pid: u64,
    bundle_id: *const c_char,
    wait_seconds: u32,
) -> *mut c_char {
    reply((|| {
        if adapter.is_null() || handshake.is_null() {
            bail!("missing tunnel");
        }
        let bundle_id = if bundle_id.is_null() { None } else { Some(unsafe { text(bundle_id) }?) };
        let adapter = unsafe { &mut (*adapter).0 };
        let handshake = unsafe { &mut (*handshake).0 };
        let target = jit::Target::Attach { pid, bring_back: bundle_id.as_deref() };
        runtime().block_on(jit::serve(adapter, handshake, target, wait_seconds, &mut |_| {}))
    })())
}

/// A debugserver session lent to a StikDebug JIT script (see `jit::Script`).
pub struct JitScript(jit::Script);

/// Opens a script session for `bundle_id`: launched anew and suspended with `launch`, else the
/// running process `pid` (0: `bundle_id`'s running process), which is brought back to the
/// front. Fills `out`; the tunnel must outlive it. Returns `{ok, pid}`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn apparition_jit_script_open(
    adapter: *mut idevice_ffi::core_device_proxy::AdapterHandle,
    handshake: *mut idevice_ffi::rsd::RsdHandshakeHandle,
    pid: u64,
    bundle_id: *const c_char,
    launch: bool,
    out: *mut *mut JitScript,
) -> *mut c_char {
    reply((|| {
        if adapter.is_null() || handshake.is_null() || out.is_null() {
            bail!("missing tunnel");
        }
        let bundle_id = if bundle_id.is_null() { None } else { Some(unsafe { text(bundle_id) }?) };
        let adapter = unsafe { &mut (*adapter).0 };
        let handshake = unsafe { &mut (*handshake).0 };
        let script = runtime().block_on(jit::Script::open(adapter, handshake, pid, bundle_id.as_deref(), launch))?;
        let pid = script.pid();
        unsafe { *out = Box::into_raw(Box::new(JitScript(script))) };
        Ok(json!({ "pid": pid }))
    })())
}

/// Sends one gdb-remote packet (unframed) for the script. Returns `{ok, reply}`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn apparition_jit_script_send(script: *mut JitScript, command: *const c_char) -> *mut c_char {
    reply((|| {
        if script.is_null() {
            bail!("missing session");
        }
        let command = unsafe { text(command) }?;
        let script = unsafe { &mut (*script).0 };
        let reply = runtime().block_on(script.send(&command))?;
        Ok(json!({ "reply": reply }))
    })())
}

/// Makes `length` bytes at `address` executable for the app. Returns `{ok, pages}`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn apparition_jit_script_prepare(script: *mut JitScript, address: u64, length: u64) -> *mut c_char {
    reply((|| {
        if script.is_null() {
            bail!("missing session");
        }
        let script = unsafe { &mut (*script).0 };
        let pages = runtime().block_on(script.prepare(address, length))?;
        Ok(json!({ "pages": pages }))
    })())
}

/// Ends and frees the session, detaching from a process still attached. Returns
/// `{ok, pid, events, preparedBytes, detached, ended}`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn apparition_jit_script_close(script: *mut JitScript) -> *mut c_char {
    reply((|| {
        if script.is_null() {
            bail!("missing session");
        }
        let script = unsafe { Box::from_raw(script) }.0;
        Ok(runtime().block_on(script.close()))
    })())
}

#[cfg(all(test, feature = "anisette", target_os = "macos"))]
mod builtin_anisette_tests {
    /// The built-in address starts this Mac's server and answers, on a Mac that gives its
    /// anisette: `APPARITION_NATIVE=1`.
    #[tokio::test(flavor = "multi_thread")]
    async fn builtin_address_serves_client_info() {
        if std::env::var_os("APPARITION_NATIVE").is_none() {
            return;
        }
        let _ = rustls::crypto::ring::default_provider().install_default();
        let root = std::env::temp_dir().join(format!("apparition-builtin-{}", std::process::id()));
        let url = super::anisette_address(super::BUILTIN_ANISETTE, &root.join("apple-id")).await.unwrap();
        assert!(url.starts_with("http://127.0.0.1:"), "{url}");
        let info = reqwest::get(format!("{url}/v3/client_info")).await.unwrap().text().await.unwrap();
        assert!(info.contains("client_info"), "{info}");
        // Anything else is passed through untouched.
        assert_eq!(super::anisette_address("http://example.test:1", &root).await.unwrap(), "http://example.test:1");
        std::fs::remove_dir_all(&root).ok();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn signing_stops_before_a_second_apparition_certificate() {
        let (mine, other) = (vec![1u8, 2, 3], vec![4u8, 5, 6]);
        let never = || panic!("asked for a choice it didn't need");
        assert_eq!(certificate_check(Some(&mine), &[other.clone(), mine.clone()], never), CertificateCheck::Ours);
        assert_eq!(certificate_check(None, &[], never), CertificateCheck::First);
        assert_eq!(certificate_check(Some(&mine), &[], never), CertificateCheck::First);
        // No key here, or one whose certificate was revoked: the other install's key would do.
        assert_eq!(certificate_check(None, &[other.clone()], || false), CertificateCheck::Shared);
        assert_eq!(certificate_check(Some(&mine), &[other.clone()], || false), CertificateCheck::Shared);
        assert_eq!(certificate_check(None, &[other], || true), CertificateCheck::Chosen);
    }

    #[test]
    fn a_revoked_or_expired_certificate_is_not_live() {
        use std::time::{Duration, SystemTime};
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(1_800_000_000);
        let later = Some(now + Duration::from_secs(86_400));
        let earlier = Some(now - Duration::from_secs(86_400));
        assert!(certificate_is_live(Some("Issued"), later, now));
        assert!(certificate_is_live(None, None, now));
        assert!(!certificate_is_live(Some("Issued"), earlier, now));
        assert!(!certificate_is_live(Some("Revoked"), later, now));
        assert!(!certificate_is_live(Some("Expired"), later, now));
        let error: Result<(), Report> = Err(report!(SharedCertificate).into_dynamic());
        let error = error.context("Signing failed").unwrap_err().into_dynamic();
        assert!(is_shared_certificate(&error));
        assert!(!is_shared_certificate(&report!("something else")));
    }

    #[test]
    fn rejected_pairing_has_its_own_code() {
        let error: Result<(), Report> = Err(report!(tunnel::PairingRejected).into_dynamic());
        let error = error.context("tunnel").unwrap_err().into_dynamic();
        assert!(tunnel::is_pairing_rejected(&error));
        assert!(!tunnel::is_pairing_rejected(&report!("no RemotePairing answer")));
        let reply = unsafe { std::ffi::CString::from_raw(reply(Err(error))) };
        let reply: serde_json::Value = serde_json::from_str(reply.to_str().unwrap()).unwrap();
        assert_eq!(reply["code"], "pairingRejected");
        assert_eq!(reply["ok"], false);
    }

    #[test]
    fn storage_instances_see_each_others_writes() {
        let dir = std::env::temp_dir().join(format!("apparition-storage-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("storage.json");
        // The session's, opened at sign-in, and an import's, opened later.
        let session = FileStorage::open(path.clone());
        session.put("anisette/state", "one").unwrap();
        let import = FileStorage::open(path.clone());
        import.put("someone/key", "shared").unwrap();
        assert_eq!(session.retrieve("someone/key").unwrap().as_deref(), Some("shared"));
        // A write from the session keeps the import's key.
        session.put("anisette/state", "two").unwrap();
        assert_eq!(FileStorage::open(path.clone()).get("someone/key").as_deref(), Some("shared"));
        import.put("someone/key", "").unwrap();
        assert_eq!(session.get("someone/key"), None);
        assert_eq!(session.get("anisette/state").as_deref(), Some("two"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn auth_code_is_found_under_the_contexts() {
        let token = || -> Result<(), Report> {
            bail!(isideload::SideloadError::AuthWithMessage(-80046, "This action cannot be completed at this time.".into()))
        };
        let error = token()
            .context("GrandSlam error during app token request")
            .context("Failed to get xcode token from Apple account")
            .unwrap_err()
            .into_dynamic();
        assert_eq!(auth_code(&error), Some(-80046));
        assert_eq!(auth_code(&report!("no code here").into_dynamic()), None);
    }
}

#[cfg(test)]
mod failure_kind_tests {
    use super::*;

    /// A connection to a port nothing listens on, as reqwest reports it.
    async fn refused() -> reqwest::Error {
        let _ = rustls::crypto::ring::default_provider().install_default();
        reqwest::Client::new().get("http://127.0.0.1:1/").send().await.unwrap_err()
    }

    #[tokio::test]
    async fn a_refused_connection_is_a_network_failure() {
        let error: Report = Err::<(), _>(refused().await).context("Failed to send grandslam request").unwrap_err().into();
        assert_eq!(failure_kind(&error), Some("network"));
    }

    #[tokio::test]
    async fn so_is_one_that_went_through_the_middleware() {
        let client = reqwest_middleware::ClientBuilder::new(reqwest::Client::new()).build();
        let error = client.get("http://127.0.0.1:1/").send().await.unwrap_err();
        let error: Report = Err::<(), _>(error).context("Failed to send grandslam request").unwrap_err().into();
        assert_eq!(failure_kind(&error), Some("network"));
    }

    #[test]
    fn an_apple_refusal_is_a_network_failure() {
        let refused = isideload::auth::edge::EdgeError::AllAvoided { host: "gsd.apple.com".into() };
        let error: Report = Err::<(), _>(refused).context("Failed to send initial login request").unwrap_err().into();
        assert_eq!(failure_kind(&error), Some("network"));
    }

    #[test]
    fn a_wrong_password_is_neither() {
        let error = report!("Auth error -20970: Your account information was entered incorrectly.");
        assert_eq!(failure_kind(&error), None);
    }

    #[cfg(feature = "desktop")]
    #[test]
    fn an_unreachable_paired_mac_outranks_the_network_error_inside_it() {
        let error: Report = Err::<(), _>(report!("connection refused")).context(crate::companion_client::Unreachable).unwrap_err().into();
        assert_eq!(failure_kind(&error), Some("pairedMac"));
    }
}

#[cfg(test)]
mod refusal_text_tests {
    use super::*;
    use std::io::{Read, Write};
    use std::sync::Arc;

    struct Local;

    impl reqwest::dns::Resolve for Local {
        fn resolve(&self, _: reqwest::dns::Name) -> reqwest::dns::Resolving {
            Box::pin(async { Ok(Box::new(std::iter::once(std::net::SocketAddr::from(([127, 0, 0, 1], 0)))) as reqwest::dns::Addrs) })
        }
    }

    /// What the person reads when every Apple server found refuses: sent through isideload's own
    /// resolver and middleware, wrapped as sign-in wraps it.
    #[tokio::test]
    async fn every_server_refusing_reads_plainly() {
        let _ = rustls::crypto::ring::default_provider().install_default();
        errors::install_hooks();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                let mut request = [0u8; 4096];
                let _ = stream.read(&mut request);
                let _ = stream.write_all(b"HTTP/1.1 403 Forbidden\r\nContent-Type: text/html\r\nContent-Length: 9\r\nConnection: close\r\n\r\nForbidden");
            }
        });
        let client = reqwest::Client::builder().dns_resolver(isideload::auth::edge::EdgeResolver::over(Arc::new(Local))).build().unwrap();
        let client = reqwest_middleware::ClientBuilder::new(client).with(isideload::auth::edge::EdgeAvoidance).build();
        let url = format!("http://refusal-text.apple.com:{port}/");

        let mut seen = Vec::new();
        for _ in 0..2 {
            let sent: Result<_, Report> = client.post(&url).body("x").send().await.context("Failed to send grandslam request").map_err(Into::into);
            let error: Report = sent.context("Failed to send initial login request").context("Failed to log in to Apple ID").context("Apple ID sign-in failed").unwrap_err().into();
            assert_eq!(failure_kind(&error), Some("network"));
            seen.push(errors::describe(&error));
        }
        // The first request found the refusal itself; the second never reached the server.
        println!("--- first attempt:\n{}\n--- second attempt (the server is avoided now):\n{}", seen[0], seen[1]);
        assert!(seen[0].contains("refused the request") || seen[0].contains("Every Apple server found"), "{}", seen[0]);
        assert!(seen[1].contains("Every Apple server found"), "{}", seen[1]);
        assert!(!seen[1].contains("error sending request for url"), "raw reqwest wording leaked: {}", seen[1]);
    }
}
