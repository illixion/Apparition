pub mod remote_v3;

use crate::auth::grandslam::GrandSlam;
use plist::Dictionary;
use plist_macro::plist;
use reqwest::header::HeaderMap;
use rootcause::prelude::*;
use serde::Deserialize;
use std::{collections::HashMap, sync::Arc};
use tokio::sync::RwLock;
use tracing::warn;
use web_time::SystemTime;

#[derive(Deserialize, Debug, Clone)]
pub struct AnisetteClientInfo {
    pub client_info: String,
    pub user_agent: String,
}

#[derive(Debug, Clone)]
pub struct AnisetteData {
    machine_id: String,
    one_time_password: String,
    pub routing_info: String,
    /// The `X-MMe-Client-Info` the provider claims (`<VirtualMac2,1> <macOS;26.6.2;25G83> <…>`).
    device_description: String,
    device_unique_identifier: String,
    local_user_id: String,
    /// Stable per-install stand-in for the Windows `X-Mme-Legacy-Device-Id` hardware anchor,
    /// derived from our own seed (collision-safe; never a real serial). See `state.rs`.
    legacy_device_id: String,
    /// Headers beyond these that the server gave (see remote_v3's `extra`).
    pub extra: HashMap<String, String>,
    /// The anisette comes from the real Mac this process runs on (Apparition's own server says so), so the request
    /// is shaped as that Mac's akd shapes it: see [`AnisetteData::get_client_provided_data`].
    pub native_mac: bool,
    /// akd's `X-Apple-I-Flow-Id`: one id for the whole sign-in, the same in every request of it (these headers are
    /// reused for a minute, which covers a sign-in's requests).
    flow_id: String,
    generated_at: SystemTime,
}

// Some headers don't seem to be required. I guess not including them is technically more efficient soooo
impl AnisetteData {
    pub fn get_headers(&self) -> HashMap<String, String> {
        //let dt: DateTime<Utc> = Utc::now().round_subsecs(0);

        let mut headers = self.extra.clone();
        // Routing info is something every provider must give (remote_v3 refuses an answer without
        // it), and both genuine clients we have captures of, Apple's macOS and Windows ones, send
        // it in every sign-in request. Upstream sent it only when the provider also gave other
        // headers, so a plain server's sign-ins went without it.
        if !self.routing_info.trim().is_empty() {
            headers.insert("X-Apple-I-MD-RINFO".to_string(), self.routing_info.clone());
        }
        headers.extend([
            // ("X-Apple-I-SRL-NO".to_string(), serial),
            // ("X-Apple-I-TimeZone".to_string(), "UTC".to_string()),
            // ("X-Apple-Locale".to_string(), "en_US".to_string()),
            // ("X-Apple-I-MD-LU".to_string(), self.local_user_id.clone()),
            ("X-Apple-I-MD".to_string(), self.one_time_password.clone()),
            ("X-Apple-I-MD-M".to_string(), self.machine_id.clone()),
            // (
            //     "X-Mme-Client-Info".to_string(),
            //     self.device_description.clone(),
            // ),
        ]);
        // The device id is the provider's when it gives one (a native Mac's hardware UUID, which Apple wants),
        // else this install's own.
        headers
            .entry("X-Mme-Device-Id".to_string())
            .or_insert_with(|| self.device_unique_identifier.clone());
        // Identity fields Apple's own Windows client (AuthKitWin) always sends but Apparition
        // historically omitted: the local-user hash and the local-derived hardware anchor. Apple
        // appears to have begun requiring a hardware identity (Oct 2026). Fill only if the provider
        // didn't already supply them (a native/macOS provider might), so a real value isn't
        // clobbered by our derived one.
        headers
            .entry("X-Apple-I-MD-LU".to_string())
            .or_insert_with(|| self.local_user_id.clone());
        headers
            .entry("X-Mme-Legacy-Device-Id".to_string())
            .or_insert_with(|| self.legacy_device_id.clone());
        // The time of the request, which is what Apple's clients put here (second precision, UTC).
        // A provider that already gave one (the anisette VM's guest does) keeps its own. Taken
        // when the headers are built, not when the provider answered, so a cached answer isn't
        // minutes old by the time it goes out.
        headers
            .entry("X-Apple-I-Client-Time".to_string())
            .or_insert_with(|| client_time(web_time::SystemTime::now()));
        headers
    }

    pub fn get_header_map(&self) -> Result<HeaderMap, Report> {
        let headers_map = self.get_headers();
        let mut header_map = HeaderMap::new();

        for (key, value) in headers_map {
            header_map.insert(
                reqwest::header::HeaderName::from_bytes(key.as_bytes())?,
                reqwest::header::HeaderValue::from_str(&value)?,
            );
        }

        Ok(header_map)
    }

    pub fn get_client_provided_data(&self) -> Dictionary {
        let headers = self.get_headers();

        let mut cpd = plist!(dict {
            "bootstrap": "true",
            "icscrec": "true",
            "loc": "en_US",
            "pbe": "false",
            "prkgen": "true",
            "svct": "iCloud"
        });

        for (key, value) in headers {
            cpd.insert(key.to_string(), plist::Value::String(value));
        }
        if self.native_mac {
            // As akd writes it (captured from Xcode 15.2 on macOS 13.7.8): real booleans for the flags, `icloud` in
            // lower case, `icscrec` and `ckgen`, and not the Windows-only Legacy-Device-Id.
            cpd.insert("bootstrap".into(), plist::Value::Boolean(true));
            cpd.insert("pbe".into(), plist::Value::Boolean(false));
            cpd.insert("prkgen".into(), plist::Value::Boolean(true));
            cpd.insert("svct".into(), plist::Value::String("icloud".into()));
            // Both carried by the genuine Xcode init captured on macOS 13.7.8 (the earlier note that akd sends no
            // `icscrec` was wrong), as booleans.
            cpd.insert("icscrec".into(), plist::Value::Boolean(true));
            cpd.insert("ckgen".into(), plist::Value::Boolean(true));
            cpd.remove("X-Mme-Legacy-Device-Id");
            // The rest of a fresh Xcode sign-in's client data, as akd writes it (traced on macOS 13.7.8, values read
            // from akd's own request): the request id is new for every request, in lower case.
            cpd.insert("X-Apple-I-Request-UUID".into(), plist::Value::String(uuid::Uuid::new_v4().to_string()));
            cpd.insert("X-Apple-Security-Upgrade-Context".into(), plist::Value::String("com.apple.authkit.generic".into()));
            cpd.insert("X-Apple-Offer-Security-Upgrade".into(), plist::Value::Boolean(true));
            cpd.insert("X-Apple-Requested-Partition".into(), plist::Value::String("0".into()));
            cpd.insert("at".into(), plist::Value::Integer(2.into()));
            cpd.insert("capp".into(), plist::Value::String("Xcode".into()));
            cpd.insert("cbid".into(), plist::Value::String("com.apple.dt.Xcode".into()));
            cpd.insert("icdrsDisabled".into(), plist::Value::Boolean(false));
            if writes_like_akd(&self.device_description, 15) {
                // akd on macOS 15 and later (a physical Mac on 15.8.3 and on 27.2.1 and the anisette VM's 26.6.2 guest,
                // traced with Xcode 26.3 and 27.2 in December 2026) writes the request id in upper case, adds these
                // flags and the kind of device (a Mac is `1`; AuthKit's own value stays if it gave one), and sends the
                // locale and time zone AuthKit lists only to fetchAuthMode, not in the client data.
                cpd.insert("X-Apple-I-Request-UUID".into(), plist::Value::String(uuid::Uuid::new_v4().to_string().to_uppercase()));
                cpd.insert("fcd".into(), plist::Value::Boolean(true));
                cpd.insert("webAccessEnabled".into(), plist::Value::Boolean(false));
                if !cpd.contains_key("x-apple-i-device-type") {
                    cpd.insert("x-apple-i-device-type".into(), plist::Value::String("1".into()));
                }
                for key in ["X-Apple-I-Locale", "X-Apple-I-TimeZone", "X-Apple-I-TimeZone-Offset"] {
                    cpd.remove(key);
                }
            }
            if writes_like_akd(&self.device_description, 26) {
                // From macOS 26 it also adds the sign-in's flow id and `generatePrk` (15.8.3's akd sent neither).
                cpd.insert("X-Apple-I-Flow-Id".into(), plist::Value::String(self.flow_id.clone()));
                cpd.insert("generatePrk".into(), plist::Value::Boolean(true));
            }
        }

        cpd
    }

    pub fn needs_refresh(&self) -> bool {
        let elapsed = self.generated_at.elapsed();
        match elapsed {
            Ok(elapsed) => elapsed.as_secs() > 60,
            Err(_) => {
                warn!("Unable to determine anisette data age, treating as expired");
                true
            }
        }
    }
}

/// Whether the Mac an `X-MMe-Client-Info` describes (`<Mac14,6> <macOS;27.2.1;26B131> <…>`) runs macOS `major` or
/// later, so that its akd writes a sign-in that version's way. A virtual Mac counts from 26 whatever it claims: the
/// anisette VM's guest signs in that way.
pub fn writes_like_akd(device_description: &str, major: u32) -> bool {
    let claimed = device_description
        .split_once("<macOS;")
        .and_then(|(_, rest)| rest.split(['.', ';', '>']).next()?.parse::<u32>().ok());
    claimed.is_some_and(|claimed| claimed >= major) || (major <= 26 && device_description.starts_with("<VirtualMac"))
}

/// `2026-11-12T09:30:05Z`: an instant as Apple's clients write `X-Apple-I-Client-Time`.
fn client_time(at: SystemTime) -> String {
    let seconds = at.duration_since(web_time::UNIX_EPOCH).map(|elapsed| elapsed.as_secs()).unwrap_or(0) as i64;
    let (days, of_day) = (seconds.div_euclid(86_400), seconds.rem_euclid(86_400));
    // Days since 1970-01-01 to a calendar date (Hinnant's civil_from_days).
    let shifted = days + 719_468;
    let era = shifted.div_euclid(146_097);
    let day_of_era = shifted.rem_euclid(146_097);
    let year_of_era = (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_index = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_index + 2) / 5 + 1;
    let month = if month_index < 10 { month_index + 3 } else { month_index - 9 };
    let year = year_of_era + era * 400 + i64::from(month <= 2);
    format!("{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z", of_day / 3_600, of_day % 3_600 / 60, of_day % 60)
}

#[derive(Debug, Clone)]
pub enum AnisetteDataResponse {
    Data(AnisetteData),
    NeedsProvisioning,
    IncorrectlyProvisioned,
}

#[cfg_attr(feature = "wasm", async_trait::async_trait(?Send))]
#[cfg_attr(not(feature = "wasm"), async_trait::async_trait)]
pub trait AnisetteProvider {
    async fn get_anisette_data(&self) -> Result<AnisetteDataResponse, Report>;

    async fn resync(&self, _sim: &str) -> Result<AnisetteDataResponse, Report> {
        Err(report!("anisette resync not supported by this provider"))
    }

    async fn get_client_info(&self) -> Result<AnisetteClientInfo, Report>;

    async fn provision(&mut self, gs: &Arc<GrandSlam>, force_recheck: bool) -> Result<(), Report>;
}

#[derive(Clone)]
pub struct AnisetteDataGenerator {
    provider: Arc<RwLock<dyn AnisetteProvider + Send + Sync>>,
    data: Option<Arc<AnisetteData>>,
}

impl AnisetteDataGenerator {
    pub fn new(provider: Arc<RwLock<dyn AnisetteProvider + Send + Sync>>) -> Self {
        AnisetteDataGenerator {
            provider,
            data: None,
        }
    }

    pub async fn get_anisette_data(
        &mut self,
        gs: Arc<GrandSlam>,
    ) -> Result<Arc<AnisetteData>, Report> {
        if let Some(data) = &self.data
            && !data.needs_refresh()
        {
            return Ok(data.clone());
        }

        // 3 attempts for the worst case: load anisette from storage, server says -45061 -> reprovision anisette -> get data
        let data = self.get_data_or_provision(&gs, 3).await?;
        let arc_data = Arc::new(data);
        self.data = Some(arc_data.clone());
        Ok(arc_data)
    }

    async fn get_data_or_provision(
        &mut self,
        gs: &Arc<GrandSlam>,
        max_iters: usize,
    ) -> Result<AnisetteData, Report> {
        if max_iters == 0 {
            bail!("Max anisette provisioning attempts reached");
        }
        // trying to avoid locking as write unless necessary for concurrency later on
        let provider = self.provider.read().await;
        match provider.get_anisette_data().await? {
            AnisetteDataResponse::Data(data) => Ok(data),
            status @ (AnisetteDataResponse::NeedsProvisioning
            | AnisetteDataResponse::IncorrectlyProvisioned) => {
                drop(provider);
                let mut provider_write = self.provider.write().await;
                provider_write
                    .provision(
                        gs,
                        matches!(status, AnisetteDataResponse::IncorrectlyProvisioned),
                    )
                    .await?;
                drop(provider_write);
                Box::pin(self.get_data_or_provision(gs, max_iters - 1)).await
            }
        }
    }

    pub async fn get_client_info(&self) -> Result<AnisetteClientInfo, Report> {
        let provider = self.provider.read().await;
        provider.get_client_info().await
    }

    /// Perform a login anisette resync with the server, returning corrected data.
    pub async fn resync(&mut self, sim: &str) -> Result<Arc<AnisetteData>, Report> {
        let provider = self.provider.read().await;
        let data = match provider.resync(sim).await? {
            AnisetteDataResponse::Data(data) => data,
            _ => {
                bail!("Anisette provider failed to provide data for resync, needs provisioning");
            }
        };
        let arc_data = Arc::new(data);
        self.data = Some(arc_data.clone());
        Ok(arc_data)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(extra: &[(&str, &str)]) -> AnisetteData {
        AnisetteData {
            machine_id: "MID".into(),
            one_time_password: "OTP".into(),
            routing_info: "17106176".into(),
            device_description: "desc".into(),
            device_unique_identifier: "DEVICE-UUID".into(),
            local_user_id: "MDLU-HEX".into(),
            legacy_device_id: "LEGACY-HEX".into(),
            extra: extra.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect(),
            native_mac: false,
            flow_id: "FLOW-ID".into(),
            generated_at: SystemTime::now(),
        }
    }

    fn get<'a>(cpd: &'a Dictionary, key: &str) -> Option<&'a str> {
        cpd.get(key).and_then(|v| v.as_string())
    }

    #[test]
    fn cpd_carries_the_identity_fields_apple_wants() {
        let cpd = sample(&[]).get_client_provided_data();
        // The anchor Apple's Windows client sends and we used to omit entirely.
        assert_eq!(get(&cpd, "X-Mme-Legacy-Device-Id"), Some("LEGACY-HEX"));
        assert_eq!(get(&cpd, "X-Apple-I-MD-LU"), Some("MDLU-HEX"));
        // And the fields we already sent are still there.
        assert_eq!(get(&cpd, "X-Mme-Device-Id"), Some("DEVICE-UUID"));
        assert_eq!(get(&cpd, "X-Apple-I-MD"), Some("OTP"));
        assert_eq!(get(&cpd, "X-Apple-I-MD-M"), Some("MID"));
        // We deliberately never fabricate a Mac serial.
        assert!(cpd.get("X-Apple-I-SRL-NO").is_none());
        assert!(cpd.get("X-Apple-I-MLB").is_none());
        assert!(cpd.get("X-Apple-I-ROM").is_none());
    }

    #[test]
    fn a_providers_device_id_beats_the_installs_own() {
        let cpd = sample(&[("X-Mme-Device-Id", "HARDWARE-UUID")]).get_client_provided_data();
        assert_eq!(get(&cpd, "X-Mme-Device-Id"), Some("HARDWARE-UUID"));
    }

    #[test]
    fn a_native_mac_is_written_as_its_akd_writes_it() {
        let mut data = sample(&[]);
        data.native_mac = true;
        let cpd = data.get_client_provided_data();
        assert_eq!(cpd.get("bootstrap").and_then(|v| v.as_boolean()), Some(true));
        assert_eq!(cpd.get("pbe").and_then(|v| v.as_boolean()), Some(false));
        assert_eq!(cpd.get("prkgen").and_then(|v| v.as_boolean()), Some(true));
        assert_eq!(get(&cpd, "svct"), Some("icloud"));
        assert_eq!(cpd.get("icscrec").and_then(|v| v.as_boolean()), Some(true));
        assert_eq!(cpd.get("ckgen").and_then(|v| v.as_boolean()), Some(true));
        // A fresh sign-in's other fields, as akd wrote them: a new request id each time, in lower case.
        let id = |cpd: &Dictionary| cpd.get("X-Apple-I-Request-UUID").and_then(|v| v.as_string()).map(str::to_string).unwrap();
        assert_eq!(id(&cpd).len(), 36);
        assert_eq!(id(&cpd), id(&cpd).to_lowercase());
        assert_ne!(id(&cpd), id(&data.get_client_provided_data()));
        assert_eq!(cpd.get("X-Apple-Security-Upgrade-Context").and_then(|v| v.as_string()), Some("com.apple.authkit.generic"));
        assert_eq!(cpd.get("at").and_then(|v| v.as_signed_integer()), Some(2));
        assert_eq!(cpd.get("capp").and_then(|v| v.as_string()), Some("Xcode"));
        assert!(cpd.get("X-Mme-Legacy-Device-Id").is_none());
        // Everyone else keeps the legacy string profile.
        let other = sample(&[]).get_client_provided_data();
        assert_eq!(get(&other, "bootstrap"), Some("true"));
        assert_eq!(get(&other, "svct"), Some("iCloud"));
    }

    #[test]
    fn a_virtual_mac_is_written_as_its_akd_writes_it() {
        let guest = [("X-Apple-I-Locale", "en_US"), ("X-Apple-I-TimeZone", "PST"), ("sdid", "SDID")];
        let mut data = sample(&guest);
        data.native_mac = true;
        data.device_description = "<VirtualMac2,1> <macOS;26.6.2;25G83> <com.apple.AuthKit/1 (com.apple.akd/1.0)>".into();
        let cpd = data.get_client_provided_data();
        let id = cpd.get("X-Apple-I-Request-UUID").and_then(|v| v.as_string()).unwrap();
        assert_eq!((id.len(), id.to_uppercase()), (36, id.to_string()));
        assert_eq!(get(&cpd, "X-Apple-I-Flow-Id"), Some("FLOW-ID"));
        assert_eq!(get(&data.get_client_provided_data(), "X-Apple-I-Flow-Id"), Some("FLOW-ID"));
        for flag in ["fcd", "generatePrk"] {
            assert_eq!(cpd.get(flag).and_then(|v| v.as_boolean()), Some(true), "{flag}");
        }
        assert_eq!(cpd.get("webAccessEnabled").and_then(|v| v.as_boolean()), Some(false));
        assert_eq!(get(&cpd, "x-apple-i-device-type"), Some("1"));
        assert!(cpd.get("X-Apple-I-Locale").is_none() && cpd.get("X-Apple-I-TimeZone").is_none());
        assert_eq!(get(&cpd, "sdid"), Some("SDID"));
        // A physical Mac on 26 or later writes it the same way (traced on macOS 27.2.1).
        let mut physical = sample(&guest);
        physical.native_mac = true;
        physical.device_description = "<Mac14,6> <macOS;27.2.1;26B131> <com.apple.AuthKit/1 (com.apple.akd/1.0)>".into();
        let cpd = physical.get_client_provided_data();
        let id = cpd.get("X-Apple-I-Request-UUID").and_then(|v| v.as_string()).unwrap();
        assert_eq!(id.to_uppercase(), id);
        assert_eq!(cpd.get("fcd").and_then(|v| v.as_boolean()), Some(true));
        assert!(cpd.get("X-Apple-I-Locale").is_none());
        // macOS 15 writes the request id, the flags it has and the device type the same way, but has no flow id
        // and no generatePrk (traced on 15.8.3).
        let mut sequoia = sample(&guest);
        sequoia.native_mac = true;
        sequoia.device_description = "<MacBookPro15,2> <macOS;15.8.3;24H241> <com.apple.AuthKit/1 (com.apple.akd/1.0)>".into();
        let cpd = sequoia.get_client_provided_data();
        let id = cpd.get("X-Apple-I-Request-UUID").and_then(|v| v.as_string()).unwrap();
        assert_eq!(id.to_uppercase(), id);
        assert_eq!(cpd.get("fcd").and_then(|v| v.as_boolean()), Some(true));
        assert_eq!(cpd.get("webAccessEnabled").and_then(|v| v.as_boolean()), Some(false));
        assert_eq!(get(&cpd, "x-apple-i-device-type"), Some("1"));
        assert!(cpd.get("X-Apple-I-Locale").is_none());
        assert!(cpd.get("X-Apple-I-Flow-Id").is_none() && cpd.get("generatePrk").is_none());
        // A physical Mac before 15 keeps the macOS 13 profile: lower-case request id, none of these.
        let mut real = sample(&guest);
        real.native_mac = true;
        real.device_description = "<MacBookPro15,2> <macOS;13.7.8;22H730> <com.apple.AuthKit/1 (com.apple.akd/1.0)>".into();
        let cpd = real.get_client_provided_data();
        let id = cpd.get("X-Apple-I-Request-UUID").and_then(|v| v.as_string()).unwrap();
        assert_eq!(id, id.to_lowercase());
        for absent in ["X-Apple-I-Flow-Id", "fcd", "generatePrk", "webAccessEnabled", "x-apple-i-device-type"] {
            assert!(cpd.get(absent).is_none(), "{absent}");
        }
    }

    #[test]
    fn the_akd_version_is_read_from_the_description() {
        let akd = |text: &str, major| writes_like_akd(&format!("{text} <com.apple.AuthKit/1 (com.apple.akd/1.0)>"), major);
        assert!(akd("<Mac14,6> <macOS;27.2.1;26B131>", 26) && akd("<Mac14,6> <macOS;27.2.1;26B131>", 27));
        assert!(akd("<Mac16,1> <macOS;26.1;25B78>", 26) && !akd("<Mac16,1> <macOS;26.1;25B78>", 27));
        assert!(!akd("<MacBookPro15,2> <macOS;13.7.8;22H730>", 26) && !akd("<MacBookPro15,2> <macOS;15.8.3;24H1>", 26));
        assert!(akd("<VirtualMac2,1> <macOS;26.6.2;25G83>", 26) && !akd("<VirtualMac2,1> <macOS;26.6.2;25G83>", 27));
        assert!(!akd("<iMac20,1> <Mac OS X;10.15.7;19H2026>", 26) && !akd("", 26));
    }

    #[test]
    fn routing_info_and_the_request_time_are_sent_whatever_the_provider_adds() {
        // A plain server gives the three required headers and nothing else, so `extra` is empty:
        // both genuine clients still send these two.
        let cpd = sample(&[]).get_client_provided_data();
        assert_eq!(get(&cpd, "X-Apple-I-MD-RINFO"), Some("17106176"));
        let time = get(&cpd, "X-Apple-I-Client-Time").expect("a request time");
        assert_eq!(time.len(), 20, "{time}");
        assert!(time.ends_with('Z') && time.as_bytes()[10] == b'T', "{time}");
        // Not the others the genuine clients carry that nothing here can honestly supply.
        for absent in ["X-Apple-I-SRL-NO", "X-Apple-I-TimeZone", "X-Apple-Locale"] {
            assert!(cpd.get(absent).is_none(), "{absent}");
        }
    }

    #[test]
    fn a_provider_that_gave_a_request_time_keeps_it() {
        let cpd = sample(&[("X-Apple-I-Client-Time", "2026-01-02T03:04:05Z"), ("X-Apple-I-TimeZone", "UTC")]).get_client_provided_data();
        assert_eq!(get(&cpd, "X-Apple-I-Client-Time"), Some("2026-01-02T03:04:05Z"));
        assert_eq!(get(&cpd, "X-Apple-I-TimeZone"), Some("UTC"));
    }

    #[test]
    fn the_request_time_is_written_the_way_apples_clients_write_it() {
        let at = |seconds: u64| client_time(web_time::UNIX_EPOCH + std::time::Duration::from_secs(seconds));
        assert_eq!(at(0), "1970-01-01T00:00:00Z");
        assert_eq!(at(1_700_000_000), "2023-11-14T22:13:20Z");
        // Leap days, in a year divisible by four and in one divisible by 400.
        assert_eq!(at(1_709_164_800), "2024-02-29T00:00:00Z");
        assert_eq!(at(951_782_400), "2000-02-29T00:00:00Z");
        assert_eq!(at(1_794_475_805), "2026-11-12T09:30:05Z");
        assert_eq!(at(4_102_444_799), "2099-12-31T23:59:59Z");
    }

    #[test]
    fn a_providers_own_identity_values_are_not_clobbered() {
        // A native/macOS provider that already supplies these keeps its real values.
        let cpd = sample(&[("X-Apple-I-MD-LU", "REAL-LU"), ("X-Mme-Legacy-Device-Id", "REAL-LEGACY")])
            .get_client_provided_data();
        assert_eq!(get(&cpd, "X-Apple-I-MD-LU"), Some("REAL-LU"));
        assert_eq!(get(&cpd, "X-Mme-Legacy-Device-Id"), Some("REAL-LEGACY"));
    }
}
