#[cfg(feature = "wasm")]
use super::middleware::WasmProxyMiddleware;
use plist::Dictionary;
use plist_macro::plist_to_xml_string;
use plist_macro::pretty_print_dictionary;
#[cfg(not(feature = "wasm"))]
use reqwest::Certificate;
use reqwest::{
    ClientBuilder,
    header::{HeaderMap, HeaderValue},
};
use reqwest_middleware::ClientBuilder as MwClientBuilder;
use rootcause::prelude::*;
use tracing::debug;
use tracing::warn;

#[cfg(not(feature = "wasm"))]
use crate::sideload::cert_identity::APPLE_ROOT;

/// gsd.apple.com (machine provisioning) chains to this root, which Linux's and Windows' trust
/// stores may not have; macOS's does.
pub(crate) const APPLE_ROOT_G3: &[u8] = include_bytes!("../assets/AppleRootCA-G3.cer");
use crate::{SideloadError, anisette::AnisetteClientInfo, util::plist::PlistDataExtract};

const URL_BAG: &str = "https://gsa.apple.com/grandslam/GsService2/lookup";

pub struct GrandSlam {
    pub client: reqwest_middleware::ClientWithMiddleware,
    pub client_info: AnisetteClientInfo,
    url_bag: Dictionary,
    windows_adi: bool,
}

impl GrandSlam {
    /// Create a new GrandSlam instance
    ///
    /// # Arguments
    /// - `client`: The reqwest client to use for requests
    pub async fn new(
        client_info: AnisetteClientInfo,
        debug: bool,
        proxy_url: Option<String>,
    ) -> Result<Self, Report> {
        let client =
            Self::build_reqwest_client(debug, proxy_url).context("Failed to build HTTP client")?;
        let base_headers = Self::headers_for(&client_info, false, URL_BAG)?;
        let url_bag = Self::fetch_url_bag(&client, base_headers).await?;
        let windows_adi = client_info.client_info.contains("<Windows;");
        Ok(Self {
            client,
            client_info,
            url_bag,
            windows_adi,
        })
    }

    /// The same client and URL bag, claiming `client_info` instead. Apple issues the Xcode token
    /// for a sign-in claiming Android only to requests claiming a Mac.
    pub fn claiming(&self, client_info: AnisetteClientInfo) -> Self {
        Self {
            client: self.client.clone(),
            client_info,
            url_bag: self.url_bag.clone(),
            windows_adi: self.windows_adi,
        }
    }

    /// The developer-token request's cpd. Windows AuthKit uses Boolean capability flags,
    /// including winprot/wpbe, rather than the legacy string flags; this follows the provider
    /// even if the request's client metadata is changed after login. Sign-in doesn't use it:
    /// see login_inner.
    pub fn client_provided_data(&self, data: &crate::anisette::AnisetteData) -> Dictionary {
        let mut cpd = data.get_client_provided_data();
        if self.windows_adi { windows_client_provided_data(&mut cpd); }
        cpd
    }

    /// Fetch the URL bag from GrandSlam and cache it
    pub async fn fetch_url_bag(
        client: &reqwest_middleware::ClientWithMiddleware,
        base_headers: HeaderMap,
    ) -> Result<Dictionary, Report> {
        debug!("Fetching URL bag from GrandSlam");
        let response = client
            // Upstream claims a Mac here whatever the sign-in claims. Claiming Android for the sign-in
            // after a Mac's bag, GSA answers the first SRP request 503, so the bag gets the real claim.
            .get(URL_BAG)
            .headers(base_headers)
            .send()
            .await
            .context("Failed to fetch URL Bag")?;
        let status = response.status().as_u16();
        let resp = response
            .text()
            .await
            .context("Failed to read URL Bag response text")?;
        super::wire_log::response_body(URL_BAG, status, &resp);

        let dict: Dictionary =
            plist::from_bytes(resp.as_bytes()).context("Failed to parse URL Bag plist")?;
        let urls = dict
            .get("urls")
            .and_then(|v| v.as_dictionary())
            .cloned()
            .ok_or_else(|| report!("URL Bag plist missing 'urls' dictionary"))?;

        Ok(urls)
    }

    pub fn get_url(&self, key: &str) -> Result<String, Report> {
        let mut url = self
            .url_bag
            .get_string(key)
            .context("Unable to find key in URL bag")?;
        // Apple's edge answered a bare HTML 403 to a POST on exactly `/grandslam/GsService2` from clients that
        // didn't send `X-Apple-I-MD-M` as a header, and took `/grandslam/GsService2/`. That slashed path is the
        // legacy one: a sample of requests on it got 503 about 70% of the time (#22), while every request that
        // goes to the form the URL bag lists, as Apple's own clients do, and carries the header was answered
        // (see `plist_request`, which sends it). So gsa.apple.com gets the bag's form; other hosts keep the slash.
        if key == "gsService" {
            url = gs_service_url(url);
        }
        Ok(url)
    }

    pub fn get(&self, url: &str) -> Result<reqwest_middleware::RequestBuilder, Report> {
        let builder = self
            .client
            .get(url)
            .headers(Self::headers_for(&self.client_info, false, url)?);

        Ok(builder)
    }

    pub fn get_sms(&self, url: &str) -> Result<reqwest_middleware::RequestBuilder, Report> {
        let builder = self
            .client
            .get(url)
            .headers(Self::headers_for(&self.client_info, true, url)?);

        Ok(builder)
    }

    pub fn put_sms(&self, url: &str) -> Result<reqwest_middleware::RequestBuilder, Report> {
        let builder = self
            .client
            .put(url)
            .headers(Self::headers_for(&self.client_info, true, url)?);

        Ok(builder)
    }

    pub fn post(&self, url: &str) -> Result<reqwest_middleware::RequestBuilder, Report> {
        let builder = self
            .client
            .post(url)
            .headers(Self::headers_for(&self.client_info, false, url)?);

        Ok(builder)
    }

    pub fn post_sms(&self, url: &str) -> Result<reqwest_middleware::RequestBuilder, Report> {
        let builder = self
            .client
            .post(url)
            .headers(Self::headers_for(&self.client_info, true, url)?);

        Ok(builder)
    }

    pub fn patch(&self, url: &str) -> Result<reqwest_middleware::RequestBuilder, Report> {
        let builder = self
            .client
            .patch(url)
            .headers(Self::headers_for(&self.client_info, false, url)?);

        Ok(builder)
    }

    pub async fn plist_request(
        &self,
        url: &str,
        body: &Dictionary,
        additional_headers: Option<HeaderMap>,
        retry_limit: Option<u32>,
    ) -> Result<Dictionary, Report> {
        // Apple's own clients (akd) send the machine ID and the device ID as HTTP headers as well as inside the
        // cpd. A request without `X-Apple-I-MD-M` is answered 503 far more often (Xcode's own requests, rewritten
        // without it, turned from 200 to 503 in every sample; #22), so they are sent the way akd sends them.
        let mut extra = additional_headers.clone().unwrap_or_else(reqwest::header::HeaderMap::new);
        if let Some(cpd) = body.get("Request").and_then(|request| request.as_dictionary()).and_then(|request| request.get("cpd")).and_then(|cpd| cpd.as_dictionary()) {
            for (key, header) in [
                ("X-Apple-I-MD-M", reqwest::header::HeaderName::from_static("x-apple-i-md-m")),
                ("X-Mme-Device-Id", reqwest::header::HeaderName::from_static("x-mme-device-id")),
            ] {
                if extra.contains_key(&header) {
                    continue;
                }
                if let Some(value) = cpd.get(key).and_then(|value| value.as_string()).and_then(|value| HeaderValue::from_str(value).ok()) {
                    extra.insert(header, value);
                }
            }
        }
        // A Mac's sign-in is described the way its akd describes it: for Xcode (the client app the Xcode token is
        // for), with the headers akd puts on every GrandSlam request.
        if self.client_info.client_info.contains("macOS;") && url.starts_with("https://gsa.apple.com/") {
            for (name, value) in [
                ("x-apple-client-app-name", "Xcode"),
                ("x-apple-i-client-bundle-id", "com.apple.dt.Xcode"),
                ("accept", "*/*"),
                ("accept-language", "en-US,en;q=0.9"),
                // The account kind Xcode signs in to (six characters in the macOS 13 capture, `icloud` in the
                // macOS 26 trace).
                ("x-apple-ak-context-type", "icloud"),
            ] {
                let name = reqwest::header::HeaderName::from_static(name);
                if !extra.contains_key(&name) {
                    extra.insert(name, HeaderValue::from_static(value));
                }
            }
            // akd on macOS 15 and later (physical Macs on 15.8.3 and 27.2.1 and a 26.6.2 guest, traced with Xcode 26.3
            // and 27.2) also sends the rest of the anisette and the auth type as headers, and 27's the user, device and
            // stable ids and the device type too.
            let description = &self.client_info.client_info;
            if crate::anisette::writes_like_akd(description, 15)
                && let Some(cpd) = body.get("Request").and_then(|request| request.as_dictionary()).and_then(|request| request.get("cpd")).and_then(|cpd| cpd.as_dictionary())
            {
                let newer: &[(&str, &'static str)] = if crate::anisette::writes_like_akd(description, 27) {
                    &[("X-Apple-I-LDUID", "x-apple-i-lduid"), ("X-Apple-I-SDID", "x-apple-i-sdid"), ("X-Apple-I-Stable-ID", "x-apple-i-stable-id"), ("x-apple-i-device-type", "x-apple-i-device-type")]
                } else {
                    &[]
                };
                for &(key, header) in [
                    ("X-Apple-I-MD", "x-apple-i-md"),
                    ("X-Apple-I-MD-LU", "x-apple-i-md-lu"),
                    ("X-Apple-I-MD-RINFO", "x-apple-i-md-rinfo"),
                ]
                .iter()
                .chain(newer)
                {
                    let header = reqwest::header::HeaderName::from_static(header);
                    if let Some(value) = cpd.get(key).and_then(|value| value.as_string()).and_then(|value| HeaderValue::from_str(value).ok()) {
                        extra.entry(header).or_insert(value);
                    }
                }
                extra.entry(reqwest::header::HeaderName::from_static("x-apple-i-auth-type")).or_insert(HeaderValue::from_static("2"));
            }
        }
        // gsa.apple.com is sent the content type Apple's own clients send there; the other hosts keep `text/xml`,
        // the one value both hosts' edge rules let through (see `base_headers`).
        if url.starts_with("https://gsa.apple.com/") && !extra.contains_key(reqwest::header::CONTENT_TYPE) {
            extra.insert(reqwest::header::CONTENT_TYPE, HeaderValue::from_static("text/x-xml-plist"));
        }
        let result = self
            .post(url)?
            .headers(extra)
            .body(plist_to_xml_string(body))
            .send()
            .await
            .context("Failed to send grandslam request")?;

        if let Some(retries) = retry_limit
            && result.status() == reqwest::StatusCode::TOO_MANY_REQUESTS
        {
            if retries > 0 {
                warn!(
                    "Received 429 Too Many Requests, retrying request ({} retries left)",
                    retries
                );
                return Box::pin(self.plist_request(
                    url,
                    body,
                    additional_headers,
                    Some(retries - 1),
                ))
                .await;
            } else {
                bail!("Received 429 Too Many Requests, no retries left");
            }
        }

        let status = result.status().as_u16();
        // A refusal's page is read only for the verbose record; otherwise it is dropped unread.
        if super::wire_log::enabled()
            && let Some(refusal) = result.error_for_status_ref().err()
        {
            super::wire_log::response_body(url, status, &result.text().await.unwrap_or_default());
            return Err(refusal).context("Received error response from grandslam").map_err(Into::into);
        }
        let resp = result
            .error_for_status()
            .context("Received error response from grandslam")?
            .text()
            .await
            .context("Failed to read grandslam response as text")?;
        super::wire_log::response_body(url, status, &resp);

        let dict: Dictionary = plist::from_bytes(resp.as_bytes())
            .context("Failed to parse grandslam response plist")
            .attach_with(|| resp.clone())?;

        let response_plist = dict
            .get("Response")
            .and_then(|v| v.as_dictionary())
            .cloned()
            .ok_or_else(|| {
                report!("grandslam response missing 'Response'")
                    .attach(pretty_print_dictionary(&dict))
            })?;

        Ok(response_plist)
    }

    /// `base_headers` for a request to `url`: a Mac's request to GrandSlam itself is written the way akd writes
    /// it, without the Xcode headers; developer services and every other host keep them.
    fn headers_for(
        client_info: &AnisetteClientInfo,
        sms: bool,
        url: &str,
    ) -> Result<reqwest::header::HeaderMap, Report> {
        let mut headers = Self::base_headers(client_info, sms)?;
        if client_info.client_info.contains("macOS;") && url.starts_with("https://gsa.apple.com/") {
            headers.remove("X-Xcode-Version");
            headers.remove("X-Apple-App-Info");
        }
        Ok(headers)
    }

    fn base_headers(
        client_info: &AnisetteClientInfo,
        sms: bool,
    ) -> Result<reqwest::header::HeaderMap, Report> {
        let mut headers = reqwest::header::HeaderMap::new();
        if !sms {
            // Apple's edge answers a request with a bare HTML 403 before reading it, keyed on the request's
            // Content-Type, and the two hosts block opposite values: gsd.apple.com (machine provisioning,
            // MidService) rejects `text/…plist` (so the legacy `text/x-xml-plist` older tooling sends), while
            // gsa.apple.com (sign-in / URL bag) rejects `application/x-xml-plist`. `text/xml` is the one value
            // that clears both: the body is XML either way and Apple parses it the same, returning its usual
            // `text/x-xml-plist` plist. (`Accept` isn't matched by the rules, so it stays as Apple's own
            // response type.) A further rule answers 403 on a POST to `/grandslam/GsService2` without the
            // trailing slash (see `get_url`); that, not the anisette, can look like the Android route being
            // turned away.
            headers.insert("Content-Type", HeaderValue::from_static("text/xml"));
            headers.insert("Accept", HeaderValue::from_static("text/x-xml-plist"));
        } else {
            headers.insert("Content-Type", HeaderValue::from_static("application/json"));
            headers.insert("Accept", HeaderValue::from_static("application/json"));
        }
        headers.insert(
            "X-Mme-Client-Info",
            HeaderValue::from_str(&client_info.client_info)?,
        );
        headers.insert(
            "User-Agent",
            HeaderValue::from_str(&client_info.user_agent)?,
        );
        // A genuine Windows CoreADI sign-in carried these two (the one that got a trusted-device push and a
        // successful re-login; see login_inner's cpd note), and developer services answers `1100 Your session has
        // expired` without X-Xcode-Version, so every request carries them by default. akd on macOS sends neither
        // on its GrandSlam requests (traced on physical Macs running 15.8.3 and 27.2.1, December 2026), so
        // `grandslam_headers` takes them off a Mac's requests to gsa.apple.com, and only those.
        headers.insert("X-Xcode-Version", HeaderValue::from_static("27.0 (27A5218g)"));
        headers.insert("X-Apple-App-Info", HeaderValue::from_static("com.apple.gs.xcode.auth"));
        headers.insert(
            reqwest::header::CONNECTION,
            HeaderValue::from_static("close"),
        );

        Ok(headers)
    }

    /// Build a reqwest client with the Apple root certificate
    ///
    /// # Arguments
    /// - `debug`: DANGER, If true, accept invalid certificates and enable verbose connection logging
    /// # Errors
    /// Returns an error if the reqwest client cannot be built
    pub fn build_reqwest_client(
        #[cfg(not(feature = "wasm"))] debug: bool,
        #[cfg(feature = "wasm")] _debug: bool,
        proxy_url: Option<String>,
    ) -> Result<reqwest_middleware::ClientWithMiddleware, Report> {
        // Apparition: Apple's roots on top of the operating system's, through crate::tls, which
        // refuses national interception CAs. `debug` keeps reqwest's own TLS, for its
        // accept-anything switch.
        #[cfg(not(feature = "wasm"))]
        let client = if debug {
            ClientBuilder::new().add_root_certificate(Certificate::from_der(APPLE_ROOT)?).add_root_certificate(Certificate::from_der(APPLE_ROOT_G3)?)
        } else {
            crate::tls::client_builder_with_roots(&[APPLE_ROOT, APPLE_ROOT_G3])
        };
        #[cfg(not(feature = "wasm"))]
        let client = client
            .http1_title_case_headers()
            .danger_accept_invalid_certs(debug)
            .connection_verbose(debug)
            // An edge that doesn't answer is given up on, and another tried (edge.rs).
            .connect_timeout(std::time::Duration::from_secs(10))
            // An edge that answers 403 is avoided and the request goes to another (edge.rs).
            .dns_resolver(super::edge::EdgeResolver::system());
        #[cfg(not(feature = "wasm"))]
        let client = if let Some(ref proxy) = proxy_url {
            if debug { bail!("Apple relay requires certificate verification"); }
            client.https_only(true).proxy(reqwest::Proxy::https(proxy)?)
        } else { client };
        #[cfg(not(feature = "wasm"))]
        let client = client.build()?;
        #[cfg(feature = "wasm")]
        let client = ClientBuilder::new().build()?;

        let builder = MwClientBuilder::new(client);
        #[cfg(not(feature = "wasm"))]
        let builder = if proxy_url.is_none() {
            builder.with(super::edge::EdgeAvoidance)
        } else { builder };
        // Last, so it sees each attempt the layer above makes. Writes nothing unless switched on.
        #[cfg(not(feature = "wasm"))]
        let builder = builder.with(super::wire_log::WireLog);
        #[cfg(feature = "wasm")]
        let builder = if let Some(proxy_url) = proxy_url {
            builder.with(WasmProxyMiddleware::new(proxy_url))
        } else {
            builder
        };
        Ok(builder.build())
    }
}

/// The sign-in service's address as it is requested: gsa.apple.com gets the form the URL bag lists, which is what
/// Apple's own clients request; the other hosts get a trailing slash (see `GrandSlam::get_url`).
fn gs_service_url(mut url: String) -> String {
    if url.ends_with("/grandslam/GsService2") && !url.starts_with("https://gsa.apple.com/") {
        url.push('/');
    }
    url
}

fn windows_client_provided_data(cpd: &mut Dictionary) {
    for key in ["bootstrap", "ckgen", "icscrec", "pbe", "winprot", "wpbe"] {
        cpd.insert(key.into(), plist::Value::Boolean(true));
    }
    cpd.remove("prkgen");
    cpd.insert("cou".into(), plist::Value::String("US".into()));
    cpd.insert("X-Apple-I-Device-Configuration-Mode".into(), plist::Value::String("0".into()));
}

#[cfg(test)]
mod windows_cpd_tests {
    use super::*;
    #[test]
    fn gsa_is_requested_as_the_url_bag_lists_it_and_other_hosts_keep_the_slash() {
        assert_eq!(gs_service_url("https://gsa.apple.com/grandslam/GsService2".into()), "https://gsa.apple.com/grandslam/GsService2");
        assert_eq!(gs_service_url("https://gsd.apple.com/grandslam/GsService2".into()), "https://gsd.apple.com/grandslam/GsService2/");
        assert_eq!(gs_service_url("https://gsd.apple.com/grandslam/GsService2/".into()), "https://gsd.apple.com/grandslam/GsService2/");
    }

    #[test]
    fn only_a_macs_grandslam_request_drops_the_xcode_headers() {
        let info = |platform: &str| AnisetteClientInfo { client_info: platform.into(), user_agent: "test".into() };
        let gsa = "https://gsa.apple.com/grandslam/GsService2";
        let developer = "https://developerservices2.apple.com/services/QH65B2/listTeams.action";
        // Windows carries them everywhere, as a genuine Windows capture did.
        let windows = GrandSlam::headers_for(&info("<PC> <Windows;10>"), false, gsa).unwrap();
        assert!(windows.contains_key("X-Xcode-Version") && windows.contains_key("X-Apple-App-Info"));
        // A Mac's request to GrandSlam omits them: genuine akd sends neither (traced on 15.8.3 and 27.2.1).
        let mac = GrandSlam::headers_for(&info("<Mac15,7> <macOS;27>"), false, gsa).unwrap();
        assert!(!mac.contains_key("X-Xcode-Version") && !mac.contains_key("X-Apple-App-Info"));
        // Developer services answers 1100 "session expired" without them, so a Mac's request there keeps them.
        let mac_dev = GrandSlam::headers_for(&info("<Mac15,7> <macOS;27>"), false, developer).unwrap();
        assert!(mac_dev.contains_key("X-Xcode-Version") && mac_dev.contains_key("X-Apple-App-Info"));
    }

    #[test]
    fn changing_request_metadata_preserves_windows_cpd_profile() {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let original = GrandSlam {
            client: MwClientBuilder::new(reqwest::Client::new()).build(),
            client_info: AnisetteClientInfo { client_info: "<PC> <Windows;10>".into(), user_agent: "test".into() },
            url_bag: Dictionary::new(),
            windows_adi: true,
        };
        let mac = original.claiming(AnisetteClientInfo { client_info: "<Mac15,7> <macOS;27>".into(), user_agent: "test".into() });
        assert!(mac.windows_adi);
        assert!(original.client_info.client_info.contains("<Windows;"));
        assert!(mac.client_info.client_info.contains("<macOS;"));
    }

    #[test]
    fn windows_flags_match_the_observed_authkit_types_without_replacing_identity() {
        let mut cpd = Dictionary::new();
        cpd.insert("pbe".into(), plist::Value::String("false".into()));
        cpd.insert("prkgen".into(), plist::Value::String("true".into()));
        cpd.insert("X-Apple-I-MD".into(), plist::Value::String("test-otp".into()));
        windows_client_provided_data(&mut cpd);
        for key in ["bootstrap", "ckgen", "icscrec", "pbe", "winprot", "wpbe"] {
            assert_eq!(cpd.get(key).and_then(plist::Value::as_boolean), Some(true));
        }
        assert!(!cpd.contains_key("prkgen"));
        assert_eq!(cpd.get("X-Apple-I-MD").and_then(plist::Value::as_string), Some("test-otp"));
    }
}

pub trait GrandSlamErrorChecker {
    fn check_grandslam_error(self) -> Result<Dictionary, Report<SideloadError>>;
}

impl GrandSlamErrorChecker for Dictionary {
    fn check_grandslam_error(self) -> Result<Self, Report<SideloadError>> {
        let result = match self.get("Status") {
            Some(plist::Value::Dictionary(d)) => d,
            _ => &self,
        };

        if result.get_signed_integer("ec").unwrap_or(0) != 0 {
            bail!(SideloadError::AuthWithMessage(
                result.get_signed_integer("ec").unwrap_or(-1),
                result.get_str("em").unwrap_or("Unknown error").to_string(),
            ))
        }

        Ok(self)
    }
}
