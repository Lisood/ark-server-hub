//! Protects saved secrets with the host's sealing key on Linux and user DPAPI on Windows.
use serde::{Deserialize, Deserializer, Serialize, Serializer};
#[cfg(windows)]
use std::ffi::c_void;
#[cfg(windows)]
use std::ptr::{null, null_mut};

#[cfg(windows)]
const CRYPTPROTECT_UI_FORBIDDEN: u32 = 0x1;

#[cfg(windows)]
#[repr(C)]
struct Blob {
    len: u32,
    data: *mut u8,
}

#[cfg(windows)]
#[link(name = "crypt32")]
extern "system" {
    fn CryptProtectData(
        input: *const Blob,
        description: *const u16,
        entropy: *const Blob,
        reserved: *mut c_void,
        prompt: *mut c_void,
        flags: u32,
        output: *mut Blob,
    ) -> i32;
    fn CryptUnprotectData(
        input: *const Blob,
        description: *mut *mut u16,
        entropy: *const Blob,
        reserved: *mut c_void,
        prompt: *mut c_void,
        flags: u32,
        output: *mut Blob,
    ) -> i32;
}

#[cfg(windows)]
#[link(name = "kernel32")]
extern "system" {
    fn LocalFree(memory: *mut c_void) -> *mut c_void;
}

#[cfg(windows)]
#[link(name = "advapi32")]
extern "system" {
    #[link_name = "SystemFunction036"]
    fn RtlGenRandom(buffer: *mut u8, length: u32) -> u8;
}

/// Bytes from the system's secure random generator.
#[cfg(windows)]
pub fn random_bytes(count: usize) -> Vec<u8> {
    let len = u32::try_from(count).expect("random byte count exceeds u32::MAX");
    let mut bytes = vec![0u8; count];
    // SAFETY: the buffer is exactly `len` bytes long.
    let filled = unsafe { RtlGenRandom(bytes.as_mut_ptr(), len) };
    // Weak passwords would be worse than stopping, and Windows doesn't fail this in practice.
    assert_ne!(filled, 0, "the system random generator failed");
    bytes
}

/// Bytes from the kernel's secure random generator, through ring.
#[cfg(not(windows))]
pub fn random_bytes(count: usize) -> Vec<u8> {
    use ring::rand::SecureRandom;
    let mut bytes = vec![0u8; count];
    // Weak passwords would be worse than stopping, as on Windows.
    ring::rand::SystemRandom::new()
        .fill(&mut bytes)
        .expect("the system random generator failed");
    bytes
}

/// Copies DPAPI's output, scrubs the Win32 buffer, and frees the memory DPAPI allocated.
#[cfg(windows)]
unsafe fn take(blob: Blob) -> Vec<u8> {
    let bytes = if blob.len == 0 || blob.data.is_null() {
        Vec::new()
    } else {
        let slice = std::slice::from_raw_parts_mut(blob.data, blob.len as usize);
        let copy = slice.to_vec();
        for byte in slice {
            std::ptr::write_volatile(byte, 0);
        }
        copy
    };
    if !blob.data.is_null() {
        LocalFree(blob.data.cast());
    }
    bytes
}

#[cfg(windows)]
fn protect(plain: &[u8]) -> Option<Vec<u8>> {
    let input = Blob {
        len: plain.len().try_into().ok()?,
        data: plain.as_ptr().cast_mut(),
    };
    let mut output = Blob { len: 0, data: null_mut() };
    // SAFETY: input points at live bytes and DPAPI only reads them; output is freed by take().
    unsafe {
        let ok = CryptProtectData(
            &input,
            null(),
            null(),
            null_mut(),
            null_mut(),
            CRYPTPROTECT_UI_FORBIDDEN,
            &mut output,
        );
        (ok != 0).then(|| take(output))
    }
}

#[cfg(test)]
#[cfg(windows)]
thread_local! {
    /// Makes every value unreadable on this thread, as Windows does while the profile's key can't be reached.
    pub(crate) static UNSEAL_FAILS: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

#[cfg(windows)]
fn unprotect(cipher: &[u8]) -> Option<Vec<u8>> {
    #[cfg(test)]
    if UNSEAL_FAILS.with(std::cell::Cell::get) {
        return None;
    }
    let input = Blob {
        len: cipher.len().try_into().ok()?,
        data: cipher.as_ptr().cast_mut(),
    };
    let mut output = Blob { len: 0, data: null_mut() };
    // SAFETY: as in protect().
    unsafe {
        let ok = CryptUnprotectData(
            &input,
            null_mut(),
            null(),
            null_mut(),
            null_mut(),
            CRYPTPROTECT_UI_FORBIDDEN,
            &mut output,
        );
        (ok != 0).then(|| take(output))
    }
}

/// DPAPI is available only on Windows.
#[cfg(not(any(windows, target_os = "linux")))]
fn protect(_plain: &[u8]) -> Option<Vec<u8>> {
    None
}

/// Foreign DPAPI values cannot be opened here.
#[cfg(not(windows))]
fn unprotect(_cipher: &[u8]) -> Option<Vec<u8>> {
    None
}

pub(crate) fn to_hex(bytes: &[u8]) -> String {
    let digits = b"0123456789abcdef";
    let mut text = String::with_capacity(bytes.len().saturating_mul(2));
    for &byte in bytes {
        text.push(char::from(digits[(byte >> 4) as usize]));
        text.push(char::from(digits[(byte & 15) as usize]));
    }
    text
}

fn from_hex(text: &str) -> Option<Vec<u8>> {
    let digits = text.as_bytes();
    if !digits.len().is_multiple_of(2) || !digits.iter().all(u8::is_ascii_hexdigit) {
        return None;
    }
    digits
        .chunks(2)
        .map(|pair| u8::from_str_radix(std::str::from_utf8(pair).ok()?, 16).ok())
        .collect()
}

/// The text as it is saved: encrypted, in hex. None when it can't be encrypted.
#[cfg(not(target_os = "linux"))]
pub(crate) fn seal(value: &str) -> Option<String> {
    if value.is_empty() {
        return Some(String::new());
    }
    protect(value.as_bytes()).map(|cipher| to_hex(&cipher))
}

/// The text `seal` made, or None when it isn't hex this Windows user can decrypt.
pub(crate) fn unseal(sealed: &str) -> Option<String> {
    if sealed.is_empty() {
        return Some(String::new());
    }
    from_hex(sealed)
        .and_then(|cipher| unprotect(&cipher))
        .and_then(|bytes| String::from_utf8(bytes).ok())
}

#[cfg(target_os = "linux")]
thread_local! {
    static SERVER_ENDPOINT: std::cell::RefCell<Option<String>> = const { std::cell::RefCell::new(None) };
}

/// The serde field visitors run synchronously and can only see their own value.
#[cfg(target_os = "linux")]
pub(crate) fn with_server_endpoint<T>(endpoint: &str, f: impl FnOnce() -> T) -> T {
    struct Restore(Option<String>);
    impl Drop for Restore {
        fn drop(&mut self) {
            SERVER_ENDPOINT.replace(self.0.take());
        }
    }
    let _restore = Restore(SERVER_ENDPOINT.replace((!endpoint.is_empty()).then(|| endpoint.to_owned())));
    f()
}

pub(crate) fn with_current_endpoint<T>(f: impl FnOnce(Option<&str>) -> T) -> T {
    #[cfg(target_os = "linux")]
    return SERVER_ENDPOINT.with_borrow(|endpoint| f(endpoint.as_deref()));
    #[cfg(not(target_os = "linux"))]
    f(None)
}

#[cfg(all(test, target_os = "linux"))]
thread_local! {
    pub(crate) static TEST_KEY_DIR: std::cell::RefCell<Option<std::path::PathBuf>> = const { std::cell::RefCell::new(None) };
}

#[cfg(target_os = "linux")]
thread_local! {
    /// Why the last key this thread asked to create couldn't be had, for the save error to name.
    static KEY_REFUSED: std::cell::RefCell<Option<String>> = const { std::cell::RefCell::new(None) };
}

/// `what` failed; on Linux, with the reason the sealing key couldn't be had, when that was the cause.
pub(crate) fn seal_failure(what: &str) -> String {
    #[cfg(target_os = "linux")]
    if let Some(reason) = KEY_REFUSED.with_borrow_mut(Option::take) {
        return format!("{what}: {reason}");
    }
    what.to_owned()
}

#[cfg(target_os = "linux")]
pub(crate) fn linux_key(create: bool) -> Option<crate::linux::sealer::Key> {
    #[cfg(test)]
    let test_dir = TEST_KEY_DIR.with_borrow(Clone::clone);
    #[cfg(test)]
    let dir = test_dir.unwrap_or_else(crate::config::data_dir);
    #[cfg(not(test))]
    let dir = crate::config::data_dir();
    if create {
        std::fs::create_dir_all(&dir).ok()?;
    }
    let key = crate::state_dirs::sealing_key(&dir, create);
    if create {
        KEY_REFUSED.set(key.as_ref().err().map(ToString::to_string));
    }
    key.ok()
}

pub(crate) fn seal_at(profile: Option<&str>, field: &str, value: &str) -> Option<String> {
    if value.is_empty() {
        return Some(String::new());
    }
    #[cfg(target_os = "linux")]
    {
        let profile = profile?;
        linux_key(true)?.seal(profile, field, value).ok()
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (profile, field);
        seal(value)
    }
}

pub(crate) fn unseal_at(profile: Option<&str>, field: &str, text: &str) -> Option<String> {
    #[cfg(target_os = "linux")]
    if is_linux_sealed(text) {
        let profile = profile?;
        return linux_key(false)?.open(profile, field, text).ok();
    }
    let _ = (profile, field);
    unseal(text)
}

pub(crate) fn seal_tagged_at(profile: Option<&str>, field: &str, value: &str) -> Option<serde_json::Value> {
    #[cfg(target_os = "linux")]
    {
        let profile = profile?;
        linux_key(true)?.seal_tagged(profile, field, value).ok()
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (profile, field);
        serde_json::to_value(DpapiV1::protect(value)?).ok()
    }
}

pub(crate) fn open_tagged_at(profile: Option<&str>, field: &str, raw: &serde_json::Value) -> Option<String> {
    #[cfg(target_os = "linux")]
    if linux_tagged_text(raw).is_some() {
        let profile = profile?;
        return linux_key(false)?.open_tagged(profile, field, raw).ok();
    }
    let _ = (profile, field);
    DpapiV1::deserialize(raw).ok()?.open()
}

/// Marks a value to be written back as it was read, instead of sealed. No password or link starts with a NUL.
const KEPT: &str = "\0kept:";

/// `raw`, for `serialize` and the like to write unchanged. Only ever put into a copy of the settings being saved.
pub(crate) fn keep(raw: &serde_json::Value) -> String {
    format!("{KEPT}{raw}")
}

pub(crate) fn kept(value: &str) -> Option<serde_json::Value> {
    serde_json::from_str(value.strip_prefix(KEPT)?).ok()
}

pub(crate) const DPAPI_HEADER: &str = "01000000d08c9ddf0115d1118c7a00c04fc297eb";

/// Linux v1 wire format: `!ark-hub-linux:v1:aes-256-gcm:<key-id>:<field>:<nonce>:<ciphertext-and-tag>`.
/// The key ID is 16 bytes, the nonce is 12 bytes, and the appended GCM tag is 16 bytes, all encoded in hex.
/// The field is a lowercase ASCII identifier. The version, key ID, containing profile ID and field are AAD.
/// Bare settings previously accepted DPAPI hex or HTTP links. Legacy passwords and waiting edits use
/// the tagged shape below, where a plaintext string is structurally distinct from a Linux object.
const LINUX_PREFIX: &str = "!ark-hub-linux:v1:aes-256-gcm:";
const LINUX_TAG: &str = "linux_v1";

pub(crate) fn starts_linux_sealed(text: &str) -> bool {
    text.trim_start().starts_with(LINUX_PREFIX)
}

pub(crate) fn is_linux_sealed(text: &str) -> bool {
    let Some(rest) = text.strip_prefix(LINUX_PREFIX) else {
        return false;
    };
    let mut parts = rest.splitn(4, ':');
    let (Some(key_id), Some(field), Some(nonce), Some(cipher)) = (parts.next(), parts.next(), parts.next(), parts.next()) else {
        return false;
    };
    let hex = |text: &str| text.bytes().all(|byte| byte.is_ascii_hexdigit());
    key_id.len() == 32
        && hex(key_id)
        && field.as_bytes().first().is_some_and(u8::is_ascii_lowercase)
        && field
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'_')
        && nonce.len() == 24
        && hex(nonce)
        && cipher.len() >= 32
        && cipher.len().is_multiple_of(2)
        && hex(cipher)
}

/// The tagged wire form has exactly one property, `{"linux_v1": "<bare Linux envelope>"}`.
pub(crate) fn linux_tagged_text(value: &serde_json::Value) -> Option<&str> {
    let fields = value.as_object()?;
    if fields.len() != 1 {
        return None;
    }
    fields.get(LINUX_TAG)?.as_str().filter(|text| is_linux_sealed(text))
}

/// Whether the value came from a supported envelope writer, even if this system cannot open it.
pub(crate) fn is_sealed(text: &str) -> bool {
    is_dpapi_sealed(text) || is_linux_sealed(text)
}

/// Hex that starts with DPAPI's version and provider.
pub(crate) fn is_dpapi_sealed(text: &str) -> bool {
    text.len().is_multiple_of(2)
        && text.bytes().all(|b| b.is_ascii_hexdigit())
        && text
            .get(..DPAPI_HEADER.len())
            .is_some_and(|start| start.eq_ignore_ascii_case(DPAPI_HEADER))
}

thread_local! {
    /// Per thread, as settings are read on the thread that asked and tests read files in parallel.
    static UNREADABLE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Whether a secret on this thread couldn't be decrypted since the last call, so the file holding it can be kept before a save blanks it.
pub(crate) fn take_unreadable() -> bool {
    UNREADABLE.with(|flag| flag.replace(false))
}

/// One unreadable value must not keep the rest of the settings from loading.
fn opened(value: Option<String>) -> String {
    value.unwrap_or_else(|| {
        unreadable_value();
        String::new()
    })
}

/// Unlike the older string format, tagged values cannot be mistaken for a legacy password or INI.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct DpapiV1 {
    dpapi_v1: String,
}

#[cfg(all(test, windows))]
#[derive(Deserialize)]
#[serde(untagged)]
pub(crate) enum StoredText {
    Protected(DpapiV1),
    Legacy(String),
}

impl DpapiV1 {
    #[cfg(not(target_os = "linux"))]
    pub(crate) fn protect(value: &str) -> Option<Self> {
        Some(Self {
            dpapi_v1: to_hex(&protect(value.as_bytes())?),
        })
    }

    pub(crate) fn open(self) -> Option<String> {
        if self.dpapi_v1.is_empty() {
            return None;
        }
        unseal(&self.dpapi_v1)
    }
}

/// Notes a value that was damaged or can't be decrypted here.
pub(crate) fn unreadable_value() {
    UNREADABLE.with(|flag| flag.set(true));
}

fn with_host<T>(f: impl FnOnce(Option<&str>) -> T) -> T {
    f(Some("host"))
}

macro_rules! bare_fields {
    ($($field:ident, $scope:ident, $plain_link:literal;)*) => {$(
        pub(crate) mod $field {
            use super::*;
            const FIELD: &str = stringify!($field);

            pub fn serialize<S: Serializer>(value: &str, serializer: S) -> Result<S::Ok, S::Error> {
                if let Some(raw) = kept(value) {
                    return raw.serialize(serializer);
                }
                let sealed = $scope(|profile| seal_at(profile, FIELD, value))
                    .ok_or_else(|| serde::ser::Error::custom(seal_failure("could not encrypt a secret")))?;
                serializer.serialize_str(&sealed)
            }

            pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<String, D::Error> {
                let text = String::deserialize(deserializer)?;
                if $plain_link && text.starts_with("http") {
                    return Ok(text);
                }
                Ok(opened($scope(|profile| unseal_at(profile, FIELD, &text))))
            }
        }
    )*};
}

bare_fields! {
    webhook_url, with_current_endpoint, true;
    hook_url, with_host, true;
    rcon_profile_password, with_host, false;
    api_key, with_host, false;
    curseforge_key, with_host, false;
    discord_token, with_host, false;
    eos_client_secret, with_host, false;
    web_password, with_host, false;
}
#[cfg(not(target_os = "linux"))]
bare_fields! { tls_private_key, with_host, false; }

macro_rules! passwords {
    ($($field:ident),*) => {$(
        pub(crate) mod $field {
            use super::*;
            const FIELD: &str = stringify!($field);

            pub fn serialize<S: Serializer>(value: &str, serializer: S) -> Result<S::Ok, S::Error> {
                if let Some(raw) = kept(value) {
                    return raw.serialize(serializer);
                }
                if value.is_empty() {
                    return serializer.serialize_str("");
                }
                with_current_endpoint(|profile| seal_tagged_at(profile, FIELD, value))
                    .ok_or_else(|| serde::ser::Error::custom(seal_failure("could not encrypt a saved password")))?
                    .serialize(serializer)
            }

            pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<String, D::Error> {
                let raw = serde_json::Value::deserialize(deserializer)?;
                let plain = with_current_endpoint(|profile| match raw.as_str() {
                    Some(text) if is_linux_sealed(text) => unseal_at(profile, FIELD, text),
                    #[cfg(target_os = "linux")]
                    Some(text) if is_dpapi_sealed(text.trim()) => None,
                    Some(text) => Some(text.to_owned()),
                    None => open_tagged_at(profile, FIELD, &raw),
                });
                Ok(opened(plain))
            }
        }
    )*};
}

passwords!(rcon_password, server_password);

#[cfg(test)]
pub(crate) fn linux_secret_fixture(field: &str) -> String {
    format!("!ark-hub-linux:v1:aes-256-gcm:0123456789abcdef0123456789abcdef:{field}:0123456789abcdef01234567:0123456789abcdef0123456789abcdefab")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn secret_envelope_requires_the_version_algorithm_and_well_formed_parts() {
        let fixture = linux_secret_fixture("web_password");
        assert!(is_sealed(&fixture));
        assert!(unseal(&fixture).is_none());
        for invalid in [
            fixture.replace("v1", "v2"),
            fixture.replace("aes-256-gcm", "other"),
            fixture.replace("0123456789abcdef0123456789abcdef:", "xyz:"),
            fixture.replace("web_password", ""),
            fixture.replace("web_password", "Web Password"),
            fixture.replace(":0123456789abcdef01234567:", ":012345:"),
            fixture[..fixture.len() - 3].to_string(),
            fixture[..fixture.len() - 1].to_string(),
            format!("{fixture}:extra"),
            format!(" {fixture}"),
            format!("https://example.invalid/{fixture}"),
            "0123456789abcdef".to_string(),
            "legacy password".to_string(),
        ] {
            assert!(!is_sealed(&invalid));
        }
    }

    #[cfg(any(windows, target_os = "linux"))]
    #[test]
    fn old_plain_links_still_load() {
        #[derive(serde::Serialize, serde::Deserialize)]
        struct Saved {
            #[serde(with = "hook_url")]
            url: String,
        }
        let old: Saved = serde_json::from_str(r#"{"url":"https://discord.com/api/webhooks/1/x"}"#).unwrap();
        assert_eq!(old.url, "https://discord.com/api/webhooks/1/x");
        let text = serde_json::to_string(&old).unwrap();
        assert!(!text.contains("discord"));
        let back: Saved = serde_json::from_str(&text).unwrap();
        assert_eq!(back.url, old.url);
    }

    #[cfg(windows)]
    #[test]
    fn round_trips_and_hides_the_text() {
        let cipher = protect(b"hunter2").unwrap();
        assert!(!to_hex(&cipher).contains(&to_hex(b"hunter2")));
        assert_eq!(unprotect(&from_hex(&to_hex(&cipher)).unwrap()).unwrap(), b"hunter2");
    }

    #[cfg(windows)]
    #[test]
    fn a_secret_that_cant_be_decrypted_loads_blank_and_is_noted() {
        take_unreadable();
        let cipher = to_hex(&protect(b"hunter2").unwrap());
        assert_eq!(opened(unseal(&cipher)), "hunter2");
        assert_eq!(opened(unseal("")), "");
        assert!(!take_unreadable(), "readable and empty values aren't a problem");
        // Valid hex, but not something DPAPI made, as a value from another Windows user looks here.
        assert_eq!(opened(unseal("00112233445566778899aabbccddeeff")), "");
        assert!(
            is_sealed(&cipher)
                && !is_sealed("00112233445566778899aabbccddeeff")
                && !is_sealed(&cipher[..cipher.len() - 1])
                && !is_sealed("")
        );
        assert!(take_unreadable());
        assert!(!take_unreadable(), "reading the flag clears it");
    }

    #[test]
    fn rejects_bad_hex() {
        assert!(from_hex("abc").is_none());
        assert!(from_hex("zz").is_none());
    }
}
