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

pub(crate) fn from_hex(text: &str) -> Option<Vec<u8>> {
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

/// Only bodies larger than this try bounded compression inside versioned waiting-file / guard envelopes.
pub(crate) const COMPRESS_THRESHOLD: usize = 64 * 1024;
/// Prefix on compressed INI guard envelopes so older clients fail closed instead of misreading them.
pub(crate) const ZIP_PREFIX: &str = "zip_v1:";

/// Deflates `data` into a single-entry in-memory ZIP archive, aborting early if output exceeds `max_compressed`.
pub(crate) fn compress_bytes(data: &[u8], max_compressed: usize) -> Option<Vec<u8>> {
    use std::io::{Cursor, Seek, SeekFrom, Write};
    use zip::{write::SimpleFileOptions, CompressionMethod, ZipWriter};

    struct BoundedCursor {
        inner: Cursor<Vec<u8>>,
        limit: usize,
    }
    impl Write for BoundedCursor {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            let pos = usize::try_from(self.inner.position()).map_err(|_| std::io::Error::from(std::io::ErrorKind::FileTooLarge))?;
            if pos.saturating_add(buf.len()) > self.limit {
                return Err(std::io::Error::from(std::io::ErrorKind::FileTooLarge));
            }
            self.inner.write(buf)
        }
        fn flush(&mut self) -> std::io::Result<()> {
            self.inner.flush()
        }
    }
    impl Seek for BoundedCursor {
        fn seek(&mut self, pos: SeekFrom) -> std::io::Result<u64> {
            self.inner.seek(pos)
        }
    }

    let cursor = BoundedCursor {
        inner: Cursor::new(Vec::new()),
        limit: max_compressed,
    };
    let mut writer = ZipWriter::new(cursor);
    let options = SimpleFileOptions::default()
        .compression_method(CompressionMethod::Deflated)
        .compression_level(Some(1));
    writer.start_file("data", options).ok()?;
    writer.write_all(data).ok()?;
    let out = writer.finish().ok()?.inner.into_inner();
    (out.len() <= max_compressed).then_some(out)
}

/// Inflates a single-entry archive produced by `compress_bytes`, enforcing a hard `max_plain` ceiling.
pub(crate) fn decompress_bytes(compressed: &[u8], max_plain: usize) -> Option<Vec<u8>> {
    use std::io::Read;

    let mut archive = zip::ZipArchive::new(std::io::Cursor::new(compressed)).ok()?;
    if archive.len() != 1 {
        return None;
    }
    let entry = archive.by_index(0).ok()?;
    if entry.name().ok()? != "data" || !entry.is_file() || entry.size() > max_plain as u64 {
        return None;
    }
    let expected = entry.size();
    let mut out = Vec::with_capacity(expected.min(1 << 20) as usize);
    let limit = (max_plain as u64).saturating_add(1);
    entry.take(limit).read_to_end(&mut out).ok()?;
    if out.len() > max_plain || out.len() as u64 != expected {
        return None;
    }
    Some(out)
}

pub(crate) fn seal_zip_at(profile: Option<&str>, field: &str, compressed: &[u8]) -> Option<String> {
    #[cfg(target_os = "linux")]
    {
        let profile = profile?;
        linux_key(true)?
            .seal_bytes(profile, field, compressed)
            .ok()
            .map(|sealed| format!("{ZIP_PREFIX}{sealed}"))
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (profile, field);
        protect(compressed).map(|cipher| format!("{ZIP_PREFIX}{}", to_hex(&cipher)))
    }
}

pub(crate) fn unseal_zip_at(profile: Option<&str>, field: &str, sealed: &str, max_plain: usize) -> Option<Vec<u8>> {
    let payload = sealed.strip_prefix(ZIP_PREFIX)?;
    #[cfg(target_os = "linux")]
    if is_linux_sealed(payload) {
        let profile = profile?;
        return linux_key(false)?
            .open_with(profile, field, payload, |compressed| Ok(decompress_bytes(compressed, max_plain)))
            .ok()?;
    }
    let _ = (profile, field);
    if payload.is_empty() {
        return None;
    }
    let cipher = from_hex(payload)?;
    let compressed = unprotect(&cipher)?;
    decompress_bytes(&compressed, max_plain)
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

#[cfg(target_os = "linux")]
pub(crate) fn seal_pending_file_with_linux_key(key: &crate::linux::sealer::Key, profile: &str, value: &str) -> Option<serde_json::Value> {
    if value.len() as u64 > crate::ini::MAX_LOCAL_BYTES {
        return None;
    }
    if value.len() > COMPRESS_THRESHOLD {
        let max_compressed = value.len() - 1;
        if let Some(compressed) = compress_bytes(value.as_bytes(), max_compressed) {
            return key
                .seal_bytes(profile, "pending_files_zip", &compressed)
                .ok()
                .map(|sealed| serde_json::json!({ LINUX_ZIP_TAG: sealed }));
        }
    }
    key.seal_tagged(profile, "pending_files", value).ok()
}

/// Seals a whole queued INI file, using a versioned compressed envelope only for large bodies that shrink.
pub(crate) fn seal_pending_file_at(profile: Option<&str>, value: &str) -> Option<serde_json::Value> {
    #[cfg(target_os = "linux")]
    {
        let profile = profile?;
        let key = linux_key(true)?;
        seal_pending_file_with_linux_key(&key, profile, value)
    }
    #[cfg(not(target_os = "linux"))]
    {
        if value.len() as u64 > crate::ini::MAX_LOCAL_BYTES {
            return None;
        }
        if value.len() > COMPRESS_THRESHOLD {
            let max_compressed = value.len() - 1;
            if let Some(compressed) = compress_bytes(value.as_bytes(), max_compressed) {
                return serde_json::to_value(DpapiZipV1::protect_compressed(&compressed)?).ok();
            }
        }
        seal_tagged_at(profile, "pending_files", value)
    }
}

/// Opens a tagged queued INI file (either standard v1 or bounded compressed zip_v1).
pub(crate) fn open_pending_file_at(profile: Option<&str>, raw: &serde_json::Value) -> Option<String> {
    #[cfg(target_os = "linux")]
    if let Some(text) = linux_zip_tagged_text(raw) {
        let profile = profile?;
        let plain = linux_key(false)?
            .open_with(profile, "pending_files_zip", text, |compressed| {
                Ok(decompress_bytes(compressed, crate::ini::MAX_LOCAL_BYTES as usize))
            })
            .ok()??;
        return String::from_utf8(plain).ok();
    }
    if let Ok(zipped) = DpapiZipV1::deserialize(raw) {
        return zipped.open(crate::ini::MAX_LOCAL_BYTES as usize);
    }
    open_tagged_at(profile, "pending_files", raw)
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
const LINUX_ZIP_TAG: &str = "linux_zip_v1";
const DPAPI_ZIP_TAG: &str = "dpapi_zip_v1";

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

/// The compressed Linux waiting-file wire form has exactly one property, `{"linux_zip_v1": "<bare Linux envelope>"}`.
pub(crate) fn linux_zip_tagged_text(value: &serde_json::Value) -> Option<&str> {
    let fields = value.as_object()?;
    if fields.len() != 1 {
        return None;
    }
    fields.get(LINUX_ZIP_TAG)?.as_str().filter(|text| is_linux_sealed(text))
}

/// The compressed Windows waiting-file wire form has exactly one property, `{"dpapi_zip_v1": "<DPAPI hex>"}`.
pub(crate) fn dpapi_zip_tagged_text(value: &serde_json::Value) -> Option<&str> {
    let fields = value.as_object()?;
    if fields.len() != 1 {
        return None;
    }
    fields.get(DPAPI_ZIP_TAG)?.as_str().filter(|text| is_dpapi_sealed(text))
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

/// Versioned compressed DPAPI envelope for large queued INI files. Older clients reject this
/// unknown tag rather than overwriting an INI file with compressed bytes.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct DpapiZipV1 {
    dpapi_zip_v1: String,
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

impl DpapiZipV1 {
    #[cfg(not(target_os = "linux"))]
    fn protect_compressed(compressed: &[u8]) -> Option<Self> {
        Some(Self {
            dpapi_zip_v1: to_hex(&protect(compressed)?),
        })
    }

    fn open(self, max_plain: usize) -> Option<String> {
        if self.dpapi_zip_v1.is_empty() {
            return None;
        }
        let cipher = from_hex(&self.dpapi_zip_v1)?;
        let compressed = unprotect(&cipher)?;
        let plain = decompress_bytes(&compressed, max_plain)?;
        String::from_utf8(plain).ok()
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

    #[test]
    fn bounded_compression_enforces_size_and_entry_limits() {
        let body = "[Section]\r\nKey=Value\r\n".repeat(4000);
        let compressed = compress_bytes(body.as_bytes(), body.len() - 1).unwrap();
        assert!(compressed.len() < body.len() / 10);
        assert_eq!(decompress_bytes(&compressed, body.len()).unwrap(), body.as_bytes());
        assert!(
            decompress_bytes(&compressed, body.len() - 1).is_none(),
            "decompression must refuse payloads above max_plain"
        );
        assert!(
            compress_bytes(body.as_bytes(), 16).is_none(),
            "compression must abort when output exceeds max_compressed"
        );
        assert!(decompress_bytes(b"not a zip", 1024).is_none());

        // Archives with an unexpected entry name or multiple entries are rejected.
        let make_zip = |entries: &[(&str, &[u8])]| {
            let mut writer = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
            for &(name, bytes) in entries {
                writer.start_file(name, zip::write::SimpleFileOptions::default()).unwrap();
                std::io::Write::write_all(&mut writer, bytes).unwrap();
            }
            writer.finish().unwrap().into_inner()
        };
        assert!(decompress_bytes(&make_zip(&[("other", b"abc")]), 1024).is_none());
        assert!(decompress_bytes(&make_zip(&[("data", b"a"), ("extra", b"b")]), 1024).is_none());
        assert!(decompress_bytes(&make_zip(&[]), 1024).is_none());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn compressed_linux_drafts_bind_to_the_profile_and_field_without_double_hex() {
        let text = "Setting=Example\r\n".repeat(8000);
        let raw = seal_pending_file_at(Some("server"), &text).unwrap();
        let envelope = linux_zip_tagged_text(&raw).unwrap();
        let compressed = compress_bytes(text.as_bytes(), text.len()).unwrap();
        assert!(envelope.len() <= 2 * compressed.len() + 256);
        assert_eq!(open_pending_file_at(Some("server"), &raw).as_deref(), Some(text.as_str()));
        assert!(open_pending_file_at(Some("other"), &raw).is_none());
        assert!(open_tagged_at(Some("server"), "pending_files", &raw).is_none());
        let guard = seal_zip_at(Some("server"), "ini_guard_zip", &compressed).unwrap();
        assert_eq!(
            unseal_zip_at(Some("server"), "ini_guard_zip", &guard, text.len()).unwrap(),
            text.as_bytes()
        );
        assert!(unseal_zip_at(Some("server"), "pending_files_zip", &guard, text.len()).is_none());
        assert!(unseal_zip_at(Some("server"), "ini_guard_zip", &guard, text.len() - 1).is_none());
    }

    #[cfg(windows)]
    #[test]
    fn large_pending_files_use_versioned_compressed_envelope_and_reject_legacy_open() {
        let small = "[S]\r\nKey=1\r\n";
        let small_sealed = seal_pending_file_at(None, small).unwrap();
        assert!(small_sealed.get("dpapi_v1").is_some());
        assert_eq!(open_pending_file_at(None, &small_sealed).as_deref(), Some(small));

        let large = "[S]\r\nKey=RepeatedIniContent1234567890\r\n".repeat(4000);
        assert!(large.len() > COMPRESS_THRESHOLD);
        let large_sealed = seal_pending_file_at(None, &large).unwrap();
        assert!(large_sealed.get(DPAPI_ZIP_TAG).is_some());
        assert!(dpapi_zip_tagged_text(&large_sealed).is_some());
        assert!(
            open_tagged_at(None, "pending_files", &large_sealed).is_none(),
            "older v1 readers must not open compressed envelopes as plaintext"
        );
        assert!(serde_json::from_value::<StoredText>(large_sealed.clone()).is_err());
        assert_eq!(open_pending_file_at(None, &large_sealed).as_deref(), Some(large.as_str()));

        // High-entropy data larger than COMPRESS_THRESHOLD still round-trips cleanly.
        let noise = to_hex(&random_bytes((COMPRESS_THRESHOLD / 2) + 512));
        let noise_sealed = seal_pending_file_at(None, &noise).unwrap();
        assert!(noise_sealed.get("dpapi_v1").is_some() || noise_sealed.get(DPAPI_ZIP_TAG).is_some());
        assert_eq!(open_pending_file_at(None, &noise_sealed).as_deref(), Some(noise.as_str()));
    }
}
