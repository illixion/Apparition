//! This Mac's own anisette, from macOS itself.
//!
//! Apple checks that the anisette matches the device the sign-in claims to be (see claimed_platform),
//! and it gives the Xcode token only to a sign-in that claims a Mac. A Mac's own anisette claims a Mac
//! throughout, as Xcode does. A Mac can give its anisette to other programs in two ways:
//!
//! - AuthKit's `-[AKAppleIDSession appleIDHeadersForRequest:]`, which needs AuthKit's private client
//!   entitlements. Only a program signed with them gets the headers, and macOS runs such a program only
//!   with SIP and AMFI off (`amfi_get_out_of_my_way=1`). That program is `apparition-anisette-helper`
//!   ([`helper_main`]), next to this one. It gives every header AuthKit puts on a request, and in a
//!   virtual machine those include the host's attestation (`x-apple-baa-*`): Apple refuses a VM's
//!   anisette without it (`-3000076`), and with it, claiming the VM as it is (`VirtualMac2,1`), signs
//!   in. So it's preferred whenever it runs.
//! - AOSKit's `+[AOSUtilities retrieveOTPHeadersForDSID:]`, in this process. It needs no entitlement up
//!   to macOS 26, but gives only the two anisette headers, which a real Mac's sign-in needs and a VM's
//!   doesn't get by with. On macOS 27 the daemon behind it (`adid`) refuses programs that aren't
//!   Apple's, and the call returns nothing.
//!
//! A sign-in with the helper's headers claims this Mac as it is ([`client_info`]): its model, macOS
//! version and build, and CFNetwork's and Darwin's in the User-Agent, as AuthKit's own requests do.
//! AOSKit supplies only the two anisette values; `client_info` reports this Mac's live system metadata.
//!
//! A Mac is provisioned by macOS, so nothing else is: the server hands a client a placeholder `adi.pb`
//! and serves this Mac's headers whatever the client stored (see `server`).
//!
//! The names and the behaviour of these private APIs come from the Objective-C runtime (class and
//! method lists) and from trying them; no code was copied.

use std::ffi::{CStr, CString, c_char, c_void};
use std::path::PathBuf;
use std::sync::OnceLock;

use rootcause::prelude::*;

type Id = *mut c_void;
type Sel = *mut c_void;

#[link(name = "objc")]
unsafe extern "C" {
    fn objc_getClass(name: *const c_char) -> Id;
    fn sel_registerName(name: *const c_char) -> Sel;
    fn objc_msgSend();
    fn objc_autoreleasePoolPush() -> *mut c_void;
    fn objc_autoreleasePoolPop(pool: *mut c_void);
}

#[link(name = "Foundation", kind = "framework")]
unsafe extern "C" {}

unsafe extern "C" {
    fn dlopen(path: *const c_char, mode: i32) -> *mut c_void;
}

const RTLD_NOW: i32 = 2;

fn class(name: &str) -> Id {
    let name = CString::new(name).unwrap();
    unsafe { objc_getClass(name.as_ptr()) }
}

fn sel(name: &str) -> Sel {
    let name = CString::new(name).unwrap();
    unsafe { sel_registerName(name.as_ptr()) }
}

/// `[receiver selector]`, for selectors that return an object.
unsafe fn send0(receiver: Id, selector: &str) -> Id {
    let send: unsafe extern "C" fn(Id, Sel) -> Id = unsafe { std::mem::transmute(objc_msgSend as unsafe extern "C" fn()) };
    unsafe { send(receiver, sel(selector)) }
}

/// `[receiver selector:argument]`, for selectors that take and return an object.
unsafe fn send1(receiver: Id, selector: &str, argument: Id) -> Id {
    let send: unsafe extern "C" fn(Id, Sel, Id) -> Id = unsafe { std::mem::transmute(objc_msgSend as unsafe extern "C" fn()) };
    unsafe { send(receiver, sel(selector), argument) }
}

unsafe fn ns_string(text: &str) -> Id {
    let text = CString::new(text).unwrap();
    let make: unsafe extern "C" fn(Id, Sel, *const c_char) -> Id = unsafe { std::mem::transmute(objc_msgSend as unsafe extern "C" fn()) };
    unsafe { make(class("NSString"), sel("stringWithUTF8String:"), text.as_ptr()) }
}

/// The string `dictionary[key]`, if there is one.
unsafe fn string_for(dictionary: Id, key: &str) -> Option<String> {
    if dictionary.is_null() {
        return None;
    }
    let value = unsafe { send1(dictionary, "objectForKey:", ns_string(key)) };
    if value.is_null() {
        return None;
    }
    let utf8: unsafe extern "C" fn(Id, Sel) -> *const c_char = unsafe { std::mem::transmute(objc_msgSend as unsafe extern "C" fn()) };
    let text = unsafe { utf8(value, sel("UTF8String")) };
    if text.is_null() {
        return None;
    }
    let text = unsafe { CStr::from_ptr(text) }.to_string_lossy().into_owned();
    (!text.is_empty()).then_some(text)
}

fn load(framework: &str) -> bool {
    let path = CString::new(format!("/System/Library/PrivateFrameworks/{framework}.framework/{framework}")).unwrap();
    !unsafe { dlopen(path.as_ptr(), RTLD_NOW) }.is_null()
}

/// This Mac's anisette: the machine id (`X-Apple-I-MD-M`) and one-time password
/// (`X-Apple-I-MD`), both base64 as Apple sends them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Headers {
    pub machine_id: String,
    pub one_time_password: String,
    /// AuthKit's other headers for the request (routing info, this Mac's own device identifiers, and in a
    /// virtual machine the host's attestation, `x-apple-baa-*`), sent along as they are.
    pub extra: Vec<(String, String)>,
}

impl Headers {
    fn from_json(text: &str) -> Option<Headers> {
        let value: serde_json::Value = serde_json::from_str(text.trim()).ok()?;
        let extra = value.as_object()?.iter()
            .filter(|(key, _)| !matches!(key.as_str(), "X-Apple-I-MD-M" | "X-Apple-I-MD"))
            .filter_map(|(key, value)| Some((key.clone(), value.as_str()?.to_string())))
            .collect();
        Some(Headers {
            machine_id: value.get("X-Apple-I-MD-M")?.as_str()?.to_string(),
            one_time_password: value.get("X-Apple-I-MD")?.as_str()?.to_string(),
            extra,
        })
    }

    fn to_json(&self) -> String {
        let mut json = serde_json::json!({ "X-Apple-I-MD-M": self.machine_id, "X-Apple-I-MD": self.one_time_password });
        for (key, value) in &self.extra {
            json[key] = serde_json::Value::String(value.clone());
        }
        json.to_string()
    }
}

/// Every string key and value of the NSDictionary `dictionary`.
unsafe fn string_pairs(dictionary: Id) -> Vec<(String, String)> {
    if dictionary.is_null() {
        return Vec::new();
    }
    let keys = unsafe { send0(dictionary, "allKeys") };
    let count: unsafe extern "C" fn(Id, Sel) -> usize = unsafe { std::mem::transmute(objc_msgSend as unsafe extern "C" fn()) };
    let at: unsafe extern "C" fn(Id, Sel, usize) -> Id = unsafe { std::mem::transmute(objc_msgSend as unsafe extern "C" fn()) };
    let utf8: unsafe extern "C" fn(Id, Sel) -> *const c_char = unsafe { std::mem::transmute(objc_msgSend as unsafe extern "C" fn()) };
    (0..unsafe { count(keys, sel("count")) })
        .filter_map(|index| {
            let key = unsafe { at(keys, sel("objectAtIndex:"), index) };
            let text = unsafe { utf8(key, sel("UTF8String")) };
            if text.is_null() {
                return None;
            }
            let key = unsafe { CStr::from_ptr(text) }.to_string_lossy().into_owned();
            let value = unsafe { string_for(dictionary, &key) }?;
            Some((key, value))
        })
        .collect()
}

/// AOSKit, in this process: works without entitlements up to macOS 26.
fn from_aoskit() -> Option<Headers> {
    if !load("AOSKit") {
        return None;
    }
    unsafe {
        let pool = objc_autoreleasePoolPush();
        let utilities = class("AOSUtilities");
        let headers = if utilities.is_null() {
            None
        } else {
            // "-2" is the DSID for a device that isn't signed in to an Apple ID.
            let headers = send1(utilities, "retrieveOTPHeadersForDSID:", ns_string("-2"));
            match (string_for(headers, "X-Apple-MD-M"), string_for(headers, "X-Apple-MD")) {
                (Some(machine_id), Some(one_time_password)) => Some(Headers { machine_id, one_time_password, extra: Vec::new() }),
                _ => None,
            }
        };
        objc_autoreleasePoolPop(pool);
        headers
    }
}

/// AuthKit, in this process: only gives the anisette to a program signed with AuthKit's private
/// client entitlements, which is what [`helper_main`] runs as.
fn from_authkit() -> Option<Headers> {
    if !load("AuthKit") {
        return None;
    }
    unsafe {
        let pool = objc_autoreleasePoolPush();
        let session_class = class("AKAppleIDSession");
        let headers = if session_class.is_null() {
            None
        } else {
            let session = send1(send0(session_class, "alloc"), "initWithIdentifier:", ns_string("com.apple.gs.xcode.auth"));
            let url = send1(class("NSURL"), "URLWithString:", ns_string("https://gsa.apple.com/grandslam/GsService2"));
            let request = send1(class("NSURLRequest"), "requestWithURL:", url);
            let headers = send1(session, "appleIDHeadersForRequest:", request);
            let found = match (string_for(headers, "X-Apple-I-MD-M"), string_for(headers, "X-Apple-I-MD")) {
                (Some(machine_id), Some(one_time_password)) => {
                    let extra = string_pairs(headers).into_iter().filter(|(key, _)| !matches!(key.as_str(), "X-Apple-I-MD-M" | "X-Apple-I-MD")).collect();
                    Some(Headers { machine_id, one_time_password, extra })
                }
                _ => None,
            };
            let release: unsafe extern "C" fn(Id, Sel) = std::mem::transmute(objc_msgSend as unsafe extern "C" fn());
            release(session, sel("release"));
            found
        };
        objc_autoreleasePoolPop(pool);
        headers
    }
}

/// The entitled helper's file name; it sits next to the program that uses it.
pub const HELPER_NAME: &str = "apparition-anisette-helper";

fn helper_path() -> Option<PathBuf> {
    let path = std::env::current_exe().ok()?.parent()?.join(HELPER_NAME);
    path.is_file().then_some(path)
}

/// The entitled helper, as a separate process. macOS kills it on start unless SIP and AMFI are
/// off, which is the only case it can help in (macOS 27).
fn from_helper() -> Option<Headers> {
    let output = std::process::Command::new(helper_path()?).output().ok()?;
    if !output.status.success() {
        return None;
    }
    Headers::from_json(std::str::from_utf8(&output.stdout).ok()?)
}

/// Runs `f` with this process's stderr sent to /dev/null: AOSKit logs a warning there when
/// macOS 27 refuses it, which is expected while finding the source.
fn quietly<T>(f: impl FnOnce() -> T) -> T {
    let null = std::fs::OpenOptions::new().write(true).open("/dev/null");
    let saved = unsafe { libc::dup(libc::STDERR_FILENO) };
    if let (Ok(null), true) = (&null, saved >= 0) {
        use std::os::fd::AsRawFd;
        unsafe { libc::dup2(null.as_raw_fd(), libc::STDERR_FILENO) };
        let result = f();
        unsafe {
            libc::dup2(saved, libc::STDERR_FILENO);
            libc::close(saved);
        }
        return result;
    }
    if saved >= 0 {
        unsafe { libc::close(saved) };
    }
    f()
}

/// Where this Mac's anisette comes from, once it's known that it can be had.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Source {
    AOSKit,
    Helper,
}

/// Which way of getting this Mac's anisette works, found once per process: the helper when it
/// runs (SIP and AMFI off), as it gives AuthKit's whole set of headers, else AOSKit. `None` when
/// neither does: macOS 27 with SIP or AMFI on, or no helper.
pub fn source() -> Option<Source> {
    static SOURCE: OnceLock<Option<Source>> = OnceLock::new();
    *SOURCE.get_or_init(|| {
        if from_helper().is_some() {
            Some(Source::Helper)
        } else if quietly(from_aoskit).is_some() {
            Some(Source::AOSKit)
        } else {
            None
        }
    })
}

/// This Mac as AuthKit's own requests describe it: `X-Mme-Client-Info` (model, macOS version
/// and build) and the User-Agent (CFNetwork's and Darwin's versions). Found once.
pub fn client_info() -> (String, String) {
    static INFO: OnceLock<(String, String)> = OnceLock::new();
    INFO.get_or_init(|| {
        let plist_string = |path: &str, key: &str| {
            plist::Value::from_file(path).ok()?.as_dictionary()?.get(key)?.as_string().map(str::to_string)
        };
        let system = "/System/Library/CoreServices/SystemVersion.plist";
        let version = plist_string(system, "ProductVersion").unwrap_or_else(|| "27.0".into());
        let build = plist_string(system, "ProductBuildVersion").unwrap_or_else(|| "26A428".into());
        let cfnetwork = plist_string("/System/Library/Frameworks/CFNetwork.framework/Resources/Info.plist", "CFBundleVersion")
            .unwrap_or_else(|| "3896.100.1.1.1".into());
        let model = sysctl_string("hw.model").unwrap_or_else(|| "Mac15,7".into());
        let darwin = sysctl_string("kern.osrelease").unwrap_or_else(|| "27.0.0".into());
        live_client_info(&model, &version, &build, &cfnetwork, &darwin)
    })
    .clone()
}

fn live_client_info(model: &str, version: &str, build: &str, cfnetwork: &str, darwin: &str) -> (String, String) {
    (
        format!("<{model}> <macOS;{version};{build}> <com.apple.AuthKit/1 (com.apple.akd/1.0)>"),
        format!("akd/1.0 CFNetwork/{cfnetwork} Darwin/{darwin}"),
    )
}

/// This Mac's `IOPlatformUUID`, the hardware identifier Apple's own clients send as `X-Mme-Device-Id`.
/// Apple refuses a native Mac sign-in whose device id isn't this one (`-22410` at GrandSlam's init, seen
/// on macOS 13.7.8 and 15.8.3 in December 2026, #22), though it once accepted a random one.
pub fn platform_uuid() -> Option<String> {
    let text = platform_expert_string(c"IOPlatformUUID")?;
    (text.len() == 36 && text.chars().all(|c| c.is_ascii_hexdigit() || c == '-')).then_some(text)
}

/// A string property of this Mac's `IOPlatformExpertDevice`.
fn platform_expert_string(property: &CStr) -> Option<String> {
    #[link(name = "IOKit", kind = "framework")]
    unsafe extern "C" {
        fn IOServiceMatching(name: *const c_char) -> *mut c_void;
        fn IOServiceGetMatchingService(main_port: u32, matching: *mut c_void) -> u32;
        fn IORegistryEntryCreateCFProperty(entry: u32, key: *const c_void, allocator: *const c_void, options: u32) -> *const c_void;
        fn IOObjectRelease(object: u32) -> i32;
    }
    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        fn CFStringCreateWithCString(allocator: *const c_void, text: *const c_char, encoding: u32) -> *const c_void;
        fn CFStringGetCString(string: *const c_void, buffer: *mut c_char, size: isize, encoding: u32) -> u8;
        fn CFRelease(object: *const c_void);
    }
    const UTF8: u32 = 0x0800_0100;
    unsafe {
        let service = IOServiceGetMatchingService(0, IOServiceMatching(c"IOPlatformExpertDevice".as_ptr()));
        if service == 0 {
            return None;
        }
        let key = CFStringCreateWithCString(std::ptr::null(), property.as_ptr(), UTF8);
        let value = IORegistryEntryCreateCFProperty(service, key, std::ptr::null(), 0);
        CFRelease(key);
        IOObjectRelease(service);
        if value.is_null() {
            return None;
        }
        let mut buffer = [0 as c_char; 128];
        let ok = CFStringGetCString(value, buffer.as_mut_ptr(), buffer.len() as isize, UTF8) != 0;
        CFRelease(value);
        ok.then(|| CStr::from_ptr(buffer.as_ptr()).to_string_lossy().into_owned())
    }
}

/// The hardware fields AuthKit puts in a sign-in's client data, read from this Mac itself (never made up, never
/// taken from a client): `X-Apple-I-SRL-NO` (serial number), `X-Apple-I-MLB` (logic board serial),
/// `X-Apple-I-ROM` (the 12 hex digit ROM id Intel Macs keep in NVRAM; an Apple silicon Mac keeps none, and from
/// macOS 26 its akd sends one derived from the chip id, see `apple_silicon_rom`), `dc` (the colour) and
/// `X-Apple-I-Device-Configuration-Mode`. Only values of the right shape
/// are returned, so a field that can't be read is simply left out.
pub fn hardware_fields() -> Vec<(&'static str, String)> {
    // `nvram` prints raw bytes as `%xx` and everything printable as itself (`%bd%c5%b9h%ee%a5`).
    let nvram = |name: &str| -> Option<Vec<u8>> {
        let output = std::process::Command::new("/usr/sbin/nvram").arg(format!("4D1EDE05-38C7-4A6A-9CC6-4BCCA8B38C14:{name}")).output().ok()?;
        let text = String::from_utf8(output.stdout).ok()?;
        let value = text.split('\t').nth(1)?.trim_end_matches('\n').as_bytes().to_vec();
        let mut bytes = Vec::new();
        let mut index = 0;
        while index < value.len() {
            let escaped = (value[index] == b'%' && index + 3 <= value.len())
                .then(|| std::str::from_utf8(&value[index + 1..index + 3]).ok().and_then(|hex| u8::from_str_radix(hex, 16).ok()))
                .flatten();
            if let Some(byte) = escaped {
                bytes.push(byte);
                index += 3;
            } else {
                bytes.push(value[index]);
                index += 1;
            }
        }
        Some(bytes)
    };
    let nvram_text = |name: &str| nvram(name).and_then(|bytes| String::from_utf8(bytes).ok());
    let alnum = |text: &String, len: std::ops::RangeInclusive<usize>| len.contains(&text.len()) && text.chars().all(|c| c.is_ascii_alphanumeric());
    let mut fields = Vec::new();
    if let Some(serial) = platform_expert_string(c"IOPlatformSerialNumber").filter(|text| alnum(text, 8..=14)) {
        fields.push(("X-Apple-I-SRL-NO", serial));
    }
    // A virtual machine has no logic board: its akd sends the key with an empty value (traced in a macOS 26.6.2
    // guest, December 2026), so an empty answer is sent as is rather than left out.
    match mobile_gestalt_string(c"MLBSerialNumber").or_else(|| nvram_text("MLB")) {
        Some(board) if alnum(&board, 13..=17) => fields.push(("X-Apple-I-MLB", board)),
        Some(board) if board.is_empty() => fields.push(("X-Apple-I-MLB", board)),
        _ => {}
    }
    let modern = writes_like_akd_26();
    if let Some(rom) = nvram("ROM").filter(|bytes| bytes.len() == 6) {
        // Lower case, as akd writes it.
        fields.push(("X-Apple-I-ROM", rom.iter().map(|byte| format!("{byte:02x}")).collect()));
    } else if let Some(rom) = apple_silicon_rom().filter(|_| modern) {
        fields.push(("X-Apple-I-ROM", rom));
    }
    // `unknown` is what AuthKit itself reports when the machine has no colour (the VM's akd sent it). macOS 13's akd
    // asked IOKit; 26's asks MobileGestalt (see `akd_26_fields`).
    let color = if modern { mobile_gestalt_string(c"DeviceEnclosureColor").filter(|text| !text.is_empty()) } else { device_color() };
    fields.push(("dc", color.unwrap_or_else(|| "unknown".to_string())));
    fields.push(("X-Apple-I-Device-Configuration-Mode", "0".to_string()));
    fields
}

/// `loc` and `cou` as AuthKit writes them: the Mac's language and region (`en_US@rg=lvzzzz` is English with Latvia
/// as the region: `en_LV` and `LV`, as Xcode sent on a Mac set that way on macOS 13; from 15 `loc` is
/// `en_US@rg=lvzzzz` itself).
pub fn locale_fields() -> Vec<(&'static str, String)> {
    let Ok(output) = std::process::Command::new("/usr/bin/defaults").args(["read", "-g", "AppleLocale"]).output() else { return Vec::new() };
    let Ok(text) = String::from_utf8(output.stdout) else { return Vec::new() };
    let text = text.trim();
    let (base, region_override) = match text.split_once("@rg=") {
        Some((base, rest)) => (base, rest.get(..2).map(str::to_uppercase)),
        None => (text, None),
    };
    let (language, region) = base.split_once('_').unwrap_or((base, ""));
    let region = region_override.unwrap_or_else(|| region.to_uppercase());
    if language.len() < 2 || !language.chars().all(|c| c.is_ascii_lowercase()) || region.len() != 2 || !region.chars().all(|c| c.is_ascii_uppercase()) {
        return Vec::new();
    }
    // akd on macOS 15 and later sends the locale as macOS keeps it (`en_US@rg=lvzzzz`, traced on 15.8.3 and 27.2.1);
    // 13's sent `en_LV`.
    let loc = if macos_major().is_some_and(|major| major >= 15) && text.chars().all(|c| c.is_ascii_alphanumeric() || "_@=-".contains(c)) {
        text.to_string()
    } else {
        format!("{language}_{region}")
    };
    vec![("loc", loc), ("cou", region)]
}

/// This Mac's macOS major version (26 for 26.6.2).
pub fn macos_major() -> Option<u32> {
    sysctl_string("kern.osproductversion")?.split('.').next()?.parse().ok()
}

/// Whether this Mac's akd writes a sign-in the way macOS 26 and later do (traced in a macOS 26.6.2 virtual machine and
/// on a physical Mac14,6 with macOS 27.2.1, Xcode 27.2, December 2026), rather than as macOS 13's does. A virtual
/// machine counts whatever its version, as the anisette VM's guest has signed in this way.
pub fn writes_like_akd_26() -> bool {
    is_virtual_machine() || macos_major().is_some_and(|major| major >= 26)
}

/// `X-Apple-I-ROM` on an Apple silicon Mac, which keeps no ROM in NVRAM: AuthKit's `-[AKDevice
/// _appleSiliconROMAddress]` takes the SHA-256 of the chip's ECID (MobileGestalt's `UniqueChipID`, its eight bytes
/// as they lie in memory) and writes the digest's last six bytes in lower-case hex (read from AuthKit on macOS 27.2.1
/// and checked against akd's own request, December 2026).
fn apple_silicon_rom() -> Option<String> {
    use sha2::{Digest, Sha256};
    let chip = mobile_gestalt_i64(c"UniqueChipID").filter(|&chip| chip != 0)?;
    Some(Sha256::digest(chip.to_le_bytes())[26..].iter().map(|byte| format!("{byte:02x}")).collect())
}

/// The fields akd on macOS 26 and later adds to an Xcode sign-in's client data beyond `hardware_fields`, read from
/// the machine and its user (traced in a macOS 26.6.2 guest and on a physical macOS 27.2.1 Mac, Xcode 27.2, December
/// 2026; each value matched to the `AKDevice` getter that gives it): `dec` (`color`, MobileGestalt's `DeviceColor`;
/// `dc` is `enclosureColor`, `DeviceEnclosureColor`: the physical Mac answered `unknown` and `2`),
/// `X-Apple-I-MD-EUID` (the user id, `effectiveUserIdentifier`), `lduid` (the user's GeneratedUID, `localUserUUID`),
/// `sdid` and `X-Apple-I-SDID` (MobileGestalt's UniqueDeviceID, `secureDeviceId`: 40 hex digits in a VM,
/// `00006xxx-…` on Apple silicon) and `stableId` (that id, `_` and the GeneratedUID). macOS 27's akd also copies the
/// user and stable ids to `X-Apple-I-LDUID` and `X-Apple-I-Stable-ID`; 26's wasn't seen to.
pub fn akd_26_fields() -> Vec<(&'static str, String)> {
    let mut fields = vec![
        ("dec", mobile_gestalt_string(c"DeviceColor").filter(|text| !text.is_empty()).unwrap_or_else(|| "unknown".to_string())),
        ("X-Apple-I-MD-EUID", unsafe { libc::geteuid() }.to_string()),
    ];
    let newer = macos_major().is_some_and(|major| major >= 27);
    let user = generated_uid();
    if let Some(user) = &user {
        fields.push(("lduid", user.clone()));
        if newer {
            fields.push(("X-Apple-I-LDUID", user.clone()));
        }
    }
    if let Some(device) = mobile_gestalt_string(c"UniqueDeviceID").filter(|id| is_device_udid(id)) {
        if let Some(user) = &user {
            fields.push(("stableId", format!("{device}_{user}")));
            if newer {
                fields.push(("X-Apple-I-Stable-ID", format!("{device}_{user}")));
            }
        }
        fields.push(("X-Apple-I-SDID", device.clone()));
        fields.push(("sdid", device));
    }
    fields
}

/// A device UDID as MobileGestalt gives it: 40 hex digits (Intel Macs and VMs), or Apple silicon's 8 hex digits, a
/// hyphen and 16 more.
fn is_device_udid(id: &str) -> bool {
    let hex = |text: &str| text.chars().all(|c| c.is_ascii_hexdigit());
    (id.len() == 40 && hex(id)) || (id.len() == 25 && id.as_bytes()[8] == b'-' && hex(&id[..8]) && hex(&id[9..]))
}

/// `dc`: the enclosure colour as `#rrggbb`, from IOKit's `IOPlatformGetDeviceColor("DeviceEnclosureColor")`, which
/// AuthKit's own `+[AKDevice _serverFriendlyDeviceColorForArea:]` calls (an Intel MacBook Pro on macOS 13 gives
/// `#e1e1df`). A machine that has no colour (a virtual machine) gives none, and the field is left out.
fn device_color() -> Option<String> {
    unsafe {
        let library = libc::dlopen(c"/System/Library/Frameworks/IOKit.framework/IOKit".as_ptr(), libc::RTLD_LAZY);
        if library.is_null() {
            return None;
        }
        let symbol = libc::dlsym(library, c"IOPlatformGetDeviceColor".as_ptr());
        if symbol.is_null() {
            return None;
        }
        let get_color: unsafe extern "C" fn(*const c_void, *mut u8, *mut u8, *mut u8) -> i32 = std::mem::transmute(symbol);
        // The key is a CFString.
        #[link(name = "CoreFoundation", kind = "framework")]
        unsafe extern "C" {
            fn CFStringCreateWithCString(allocator: *const c_void, text: *const c_char, encoding: u32) -> *const c_void;
            fn CFRelease(object: *const c_void);
        }
        let key = CFStringCreateWithCString(std::ptr::null(), c"DeviceEnclosureColor".as_ptr(), 0x0800_0100);
        let (mut red, mut green, mut blue) = (0u8, 0u8, 0u8);
        let status = get_color(key, &mut red, &mut green, &mut blue);
        CFRelease(key);
        (status == 0).then(|| format!("#{red:02x}{green:02x}{blue:02x}"))
    }
}

/// A number answer of MobileGestalt (the chip's ECID, `UniqueChipID`).
fn mobile_gestalt_i64(key: &CStr) -> Option<i64> {
    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        fn CFStringCreateWithCString(allocator: *const c_void, text: *const c_char, encoding: u32) -> *const c_void;
        fn CFGetTypeID(object: *const c_void) -> usize;
        fn CFNumberGetTypeID() -> usize;
        fn CFNumberGetValue(number: *const c_void, kind: isize, value: *mut c_void) -> u8;
        fn CFRelease(object: *const c_void);
    }
    const SINT64: isize = 4;
    unsafe {
        let library = libc::dlopen(c"/usr/lib/libMobileGestalt.dylib".as_ptr(), libc::RTLD_LAZY);
        if library.is_null() {
            return None;
        }
        let symbol = libc::dlsym(library, c"MGCopyAnswer".as_ptr());
        if symbol.is_null() {
            return None;
        }
        let copy_answer: unsafe extern "C" fn(*const c_void) -> *const c_void = std::mem::transmute(symbol);
        let name = CFStringCreateWithCString(std::ptr::null(), key.as_ptr(), 0x0800_0100);
        let value = copy_answer(name);
        CFRelease(name);
        if value.is_null() {
            return None;
        }
        let mut number: i64 = 0;
        let ok = CFGetTypeID(value) == CFNumberGetTypeID() && CFNumberGetValue(value, SINT64, (&mut number as *mut i64).cast()) != 0;
        CFRelease(value);
        ok.then_some(number)
    }
}

/// A string answer of MobileGestalt (what AuthKit asks for the logic board serial).
fn mobile_gestalt_string(key: &CStr) -> Option<String> {
    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        fn CFStringCreateWithCString(allocator: *const c_void, text: *const c_char, encoding: u32) -> *const c_void;
        fn CFStringGetCString(string: *const c_void, buffer: *mut c_char, size: isize, encoding: u32) -> u8;
        fn CFGetTypeID(object: *const c_void) -> usize;
        fn CFStringGetTypeID() -> usize;
        fn CFRelease(object: *const c_void);
    }
    const UTF8: u32 = 0x0800_0100;
    unsafe {
        let library = libc::dlopen(c"/usr/lib/libMobileGestalt.dylib".as_ptr(), libc::RTLD_LAZY);
        if library.is_null() {
            return None;
        }
        let symbol = libc::dlsym(library, c"MGCopyAnswer".as_ptr());
        if symbol.is_null() {
            return None;
        }
        let copy_answer: unsafe extern "C" fn(*const c_void) -> *const c_void = std::mem::transmute(symbol);
        let name = CFStringCreateWithCString(std::ptr::null(), key.as_ptr(), UTF8);
        let value = copy_answer(name);
        CFRelease(name);
        if value.is_null() {
            return None;
        }
        let mut buffer = [0 as c_char; 128];
        let ok = CFGetTypeID(value) == CFStringGetTypeID() && CFStringGetCString(value, buffer.as_mut_ptr(), buffer.len() as isize, UTF8) != 0;
        CFRelease(value);
        ok.then(|| CStr::from_ptr(buffer.as_ptr()).to_string_lossy().into_owned())
    }
}

/// `X-Apple-I-MD-RINFO`, the routing info Apple's clients send. It tracks the provisioning generation, not the
/// hardware: the same Mac sent 84215040 on macOS 13 and 50660608 on macOS 15 (traced December 2026). Only the
/// AOSKit path uses this, as a fallback: there AOSKit returns the machine id and one-time password but no routing
/// info, and no clean API on a SIP-on Mac exposes the real value (AuthKit gates it behind an entitlement only the
/// SIP-off helper has; `+[AOSUtilities retrieveOTPHeadersForDSID:]` omits it; a FairPlay/ADI read is off limits).
/// On the helper and VM paths AuthKit's own value is used instead (it overwrites this in `mac.rs`), so those are
/// exact. Values observed from genuine akd: 10.15.7 → 17106176, 13.7.8 → 84215040, 15.8.3 and 27.2.1 → 50660608;
/// macOS 14 is grouped with 15 (its own value was never traced).
pub fn routing_info() -> &'static str {
    routing_info_for(macos_major())
}

fn routing_info_for(major: Option<u32>) -> &'static str {
    match major {
        Some(major) if major < 11 => "17106176",
        Some(major) if major < 14 => "84215040",
        _ => "50660608",
    }
}

/// `X-Apple-I-MD-LU` as AuthKit sends it: the SHA-256 of the signed-in user's `GeneratedUID`, in upper case hex
/// (checked against akd's own request on macOS 13.7.8).
pub fn local_user_id() -> Option<String> {
    use sha2::{Digest, Sha256};
    Some(Sha256::digest(generated_uid()?.as_bytes()).iter().map(|byte| format!("{byte:02X}")).collect())
}

/// The GeneratedUID of the user this process runs as, upper case as Directory Services gives it.
fn generated_uid() -> Option<String> {
    let user = unsafe {
        let entry = libc::getpwuid(libc::getuid());
        if entry.is_null() {
            return None;
        }
        CStr::from_ptr((*entry).pw_name).to_str().ok()?.to_string()
    };
    let output = std::process::Command::new("/usr/bin/dscl").args([".", "-read", &format!("/Users/{user}"), "GeneratedUID"]).output().ok()?;
    let text = String::from_utf8(output.stdout).ok()?;
    text.split_whitespace().last().filter(|uid| uid.len() == 36 && uid.chars().all(|c| c.is_ascii_hexdigit() || c == '-')).map(str::to_string)
}

/// Whether this Mac is a virtual machine (the host's hypervisor reports itself).
pub fn is_virtual_machine() -> bool {
    let name = CString::new("kern.hv_vmm_present").unwrap();
    let mut value: i32 = 0;
    let mut length = std::mem::size_of::<i32>();
    let status = unsafe { libc::sysctlbyname(name.as_ptr(), (&mut value as *mut i32).cast(), &mut length, std::ptr::null_mut(), 0) };
    status == 0 && value != 0
}

fn sysctl_string(name: &str) -> Option<String> {
    let name = CString::new(name).ok()?;
    let mut buffer = [0u8; 256];
    let mut length = buffer.len();
    let status = unsafe { libc::sysctlbyname(name.as_ptr(), buffer.as_mut_ptr().cast(), &mut length, std::ptr::null_mut(), 0) };
    if status != 0 {
        return None;
    }
    let text = CStr::from_bytes_until_nul(&buffer[..length]).ok()?.to_string_lossy().into_owned();
    (!text.is_empty() && !text.contains(['\r', '\n', '<', '>'])).then_some(text)
}

/// Fresh headers from [`source`]. Blocks briefly (an XPC round trip, or the helper's start).
pub fn headers() -> Result<Headers, Report> {
    let headers = match source() {
        Some(Source::AOSKit) => from_aoskit(),
        Some(Source::Helper) => from_helper(),
        None => bail!("this Mac doesn't give its anisette to other programs"),
    };
    headers.ok_or_else(|| report!("this Mac stopped giving its anisette"))
}

/// The helper program: prints AuthKit's anisette as JSON and exits 0, or exits 1 if AuthKit
/// gave none. Signed with AuthKit's private entitlements by the build.
pub fn helper_main() -> i32 {
    match from_authkit() {
        Some(headers) => {
            println!("{}", headers.to_json());
            0
        }
        None => {
            eprintln!("AuthKit gave no anisette (this program needs SIP and AMFI off)");
            1
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_platform_uuid_is_this_macs_hardware_uuid() {
        let uuid = platform_uuid().expect("IOPlatformUUID");
        assert_eq!(uuid.len(), 36);
        assert_eq!(uuid, uuid.to_uppercase());
    }

    #[test]
    fn live_client_info_uses_the_supplied_system_metadata() {
        let (client_info, user_agent) = live_client_info(
            "MacBookPro14,3",
            "13.7.8",
            "22H730",
            "808.1.4",
            "22.6.0",
        );
        assert_eq!(client_info, "<MacBookPro14,3> <macOS;13.7.8;22H730> <com.apple.AuthKit/1 (com.apple.akd/1.0)>");
        assert_eq!(user_agent, "akd/1.0 CFNetwork/808.1.4 Darwin/22.6.0");
    }

    #[test]
    fn helper_json_round_trips() {
        let headers = Headers { machine_id: "bWFjaGluZQ==".into(), one_time_password: "b3Rw".into(), extra: vec![("X-Apple-I-MD-RINFO".into(), "84215040".into())] };
        assert_eq!(Headers::from_json(&headers.to_json()), Some(headers));
        assert_eq!(Headers::from_json("{\"X-Apple-I-MD\": \"b3Rw\"}"), None);
        assert_eq!(Headers::from_json("not json"), None);
    }

    #[test]
    fn routing_info_matches_the_traced_value_for_each_macos_generation() {
        // Anchors from genuine akd (December 2026): 10.15.7, 13.7.8, and 15.8.3 / 27.2.1. This is only the AOSKit
        // fallback; the helper and VM paths send AuthKit's own value.
        assert_eq!(routing_info_for(Some(10)), "17106176");
        assert_eq!(routing_info_for(Some(13)), "84215040");
        assert_eq!(routing_info_for(Some(15)), "50660608");
        assert_eq!(routing_info_for(Some(27)), "50660608");
        // macOS 14 is untraced; it is grouped with 15.
        assert_eq!(routing_info_for(Some(14)), "50660608");
        // An unknown version falls to the current value rather than nothing.
        assert_eq!(routing_info_for(None), "50660608");
    }

    #[test]
    fn a_device_udid_has_either_shape() {
        assert!(is_device_udid(&"A".repeat(40)));
        assert!(is_device_udid("00006021-0011223344556677"));
        assert!(!is_device_udid("00006021_0011223344556677") && !is_device_udid("unknown") && !is_device_udid(""));
    }

    /// Prints the akd 26+ fields this Mac gives, as SHA-256 prefixes (short constants as they are), to compare with a
    /// trace of akd's own request. `APPARITION_NATIVE=1`.
    #[test]
    fn reports_this_macs_akd_fields() {
        use sha2::{Digest, Sha256};
        if std::env::var_os("APPARITION_NATIVE").is_none() {
            return;
        }
        let show = |value: &str| if value.len() <= 8 { format!("{value:?}") } else { format!("len {} h={}", value.len(), &format!("{:x}", Sha256::digest(value.as_bytes()))[..8]) };
        println!("akd 26+: {}", writes_like_akd_26());
        let fields = [("X-Mme-Device-Id", platform_uuid()), ("X-Apple-I-MD-LU", local_user_id())];
        for (key, value) in fields.into_iter().chain(hardware_fields().into_iter().chain(akd_26_fields()).map(|(k, v)| (k, Some(v)))) {
            println!("{key} = {}", value.as_deref().map(show).unwrap_or_else(|| "none".into()));
        }
    }

    /// Prints which source works on this Mac, never the values. `APPARITION_NATIVE=1`.
    #[test]
    fn reports_this_macs_source() {
        if std::env::var_os("APPARITION_NATIVE").is_none() {
            return;
        }
        let source = source();
        eprintln!("native anisette source: {source:?}");
        if source.is_some() {
            let headers = headers().unwrap();
            assert!(headers.machine_id.len() > 16 && headers.one_time_password.len() > 16);
        }
    }
}
