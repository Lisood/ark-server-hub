use std::{fs, io, path::Path};

use serde::{Deserialize, Serialize};

use super::super::{new_id, sha256_hex, Random};
use super::{error, ErrorCode, HostError};

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Identity {
    schema_version: u32,
    pub id: String,
    machine_hash: String,
    previous: Option<String>,
}

fn zeroize(bytes: &mut [u8]) {
    for byte in bytes {
        // SAFETY: `byte` is a valid, aligned, uniquely borrowed mutable reference to a `u8`.
        unsafe { std::ptr::write_volatile(byte, 0) };
    }
    std::sync::atomic::compiler_fence(std::sync::atomic::Ordering::SeqCst);
}

#[cfg(not(target_os = "linux"))]
const DPAPI_PREFIX: &str = "dpapi-v1:";

#[cfg(not(target_os = "linux"))]
fn decode_secret_hex(text: &str) -> io::Result<[u8; 32]> {
    let raw = text.as_bytes();
    if raw.len() != 64 || !raw.iter().all(u8::is_ascii_hexdigit) {
        return Err(io::Error::other("Invalid host revision key"));
    }
    let mut out = [0u8; 32];
    for (slot, pair) in out.iter_mut().zip(raw.chunks_exact(2)) {
        let pair = std::str::from_utf8(pair).map_err(|_| io::Error::other("Invalid host revision key"))?;
        *slot = u8::from_str_radix(pair, 16).map_err(|_| io::Error::other("Invalid host revision key"))?;
    }
    Ok(out)
}

impl Identity {
    /// Machine IDs identify a host, but are not secrets. Keep the signing material outside host.json,
    /// and bind it to this installation so a moved identity also gets new revision tokens.
    pub(super) fn revision_key(&self, dir: &Path, random: &dyn Random) -> Result<ring::hmac::Tag, HostError> {
        use ring::hmac;
        use std::io::Read;
        let path = dir.join("host-revision.key");
        let read = || -> io::Result<[u8; 32]> {
            #[cfg(target_os = "linux")]
            {
                use std::os::{fd::AsFd, unix::fs::MetadataExt};
                let root = fs::File::open(dir)?;
                let mut file = crate::linux::fs::open_regular(root.as_fd(), Path::new("host-revision.key"))?;
                let metadata = file.metadata()?;
                // SAFETY: geteuid has no preconditions.
                if metadata.mode() & 0o077 != 0 || metadata.nlink() != 1 || metadata.uid() != unsafe { libc::geteuid() } {
                    return Err(io::Error::other("Host revision key must be a private file"));
                }
                let mut bytes = [0u8; 32];
                if metadata.len() != bytes.len() as u64 {
                    return Err(io::Error::other("Invalid host revision key"));
                }
                file.read_exact(&mut bytes)?;
                Ok(bytes)
            }
            #[cfg(not(target_os = "linux"))]
            {
                let file = fs::File::open(&path)?;
                let mut raw = String::new();
                file.take(64 * 1024 + 1).read_to_string(&mut raw)?;
                let Some(sealed) = raw.strip_prefix(DPAPI_PREFIX) else {
                    return Err(io::Error::other("Invalid host revision key"));
                };
                let mut plain = crate::secure::unseal(sealed).ok_or_else(|| io::Error::other("Invalid host revision key"))?;
                let parsed = decode_secret_hex(&plain);
                // SAFETY: zeroizing raw UTF-8 buffer before drop; buffer is never read as UTF-8 again.
                zeroize(unsafe { plain.as_bytes_mut() });
                parsed
            }
        };
        let mut secret = match read() {
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                let mut bytes = [0u8; 32];
                random.fill(&mut bytes);
                #[cfg(target_os = "linux")]
                let created = {
                    use std::os::fd::AsFd;
                    let root = fs::File::open(dir).map_err(unavailable)?;
                    crate::linux::fs::create_file(root.as_fd(), path.file_name().unwrap(), &bytes, 0o600)
                };
                #[cfg(not(target_os = "linux"))]
                let created = {
                    let mut hex_secret = crate::secure::to_hex(&bytes);
                    let sealed =
                        crate::secure::seal(&hex_secret).ok_or_else(|| unavailable("Could not seal host revision key with DPAPI"))?;
                    // SAFETY: zeroizing raw UTF-8 buffer before drop; buffer is never read as UTF-8 again.
                    zeroize(unsafe { hex_secret.as_bytes_mut() });
                    let payload = format!("{DPAPI_PREFIX}{sealed}");
                    crate::config::atomic_write_new_with(&path, |file| std::io::Write::write_all(file, payload.as_bytes()))
                };
                zeroize(&mut bytes);
                if let Err(why) = created {
                    if why.kind() != io::ErrorKind::AlreadyExists {
                        return Err(unavailable(why));
                    }
                }
                read().map_err(unavailable)?
            }
            other => other.map_err(unavailable)?,
        };
        let key = hmac::Key::new(hmac::HMAC_SHA256, &secret);
        zeroize(&mut secret);
        Ok(hmac::sign(&key, self.machine_hash.as_bytes()))
    }

    pub fn open(dir: &Path, random: &dyn Random) -> Result<Self, HostError> {
        Self::load(dir, &machine_id().map_err(unavailable)?, random)
    }

    pub(super) fn load(dir: &Path, machine: &str, random: &dyn Random) -> Result<Self, HostError> {
        let path = dir.join("host.json");
        let old = match fs::read(&path) {
            Ok(bytes) => {
                let document: serde_json::Value = serde_json::from_slice(&bytes).map_err(unavailable)?;
                validate_version(&document)?;
                let old: Self = serde_json::from_value(document).map_err(unavailable)?;
                if old.schema_version != 1 || old.id.len() != 32 || !old.id.bytes().all(|b| b.is_ascii_hexdigit()) {
                    return Err(error(ErrorCode::StateDamaged, "Host identity is invalid"));
                }
                let hash = machine_hash(&old.id, machine);
                if old.machine_hash == hash {
                    return Ok(old);
                }
                Some(old.id)
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => None,
            Err(e) => return Err(unavailable(e)),
        };
        let id = new_id(random);
        let identity = Self {
            schema_version: 1,
            machine_hash: machine_hash(&id, machine),
            id,
            previous: old,
        };
        fs::create_dir_all(dir).map_err(unavailable)?;
        crate::config::atomic_write(&path, &serde_json::to_vec(&identity).map_err(unavailable)?).map_err(unavailable)?;
        if let Some(previous) = &identity.previous {
            log::warn!("Host identity changed from {previous} to {} after the machine changed", identity.id);
        }
        Ok(identity)
    }
}

fn validate_version(document: &serde_json::Value) -> Result<(), HostError> {
    if document["schemaVersion"].as_u64().is_some_and(|version| version > 1) {
        return Err(error(ErrorCode::SchemaTooNew, "Host identity was written by a newer Hub"));
    }
    Ok(())
}

#[cfg(all(target_os = "linux", feature = "headless"))]
pub(super) fn check_version(dir: &Path) -> Result<(), HostError> {
    match fs::read(dir.join("host.json")) {
        Ok(bytes) => serde_json::from_slice(&bytes).map_or(Ok(()), |doc| validate_version(&doc)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(unavailable(e)),
    }
}

fn machine_hash(id: &str, machine: &str) -> String {
    sha256_hex(format!("{id}:{machine}").as_bytes())
}

fn unavailable(e: impl std::fmt::Display) -> HostError {
    error(ErrorCode::StateUnavailable, format!("Host identity: {e}"))
}

#[cfg(windows)]
fn machine_id() -> io::Result<String> {
    #[link(name = "advapi32")]
    unsafe extern "system" {
        fn RegGetValueW(key: isize, path: *const u16, name: *const u16, flags: u32, kind: *mut u32, data: *mut u16, size: *mut u32) -> i32;
    }
    const HKEY_LOCAL_MACHINE: isize = 0x8000_0002_u32 as i32 as isize;
    const REG_SZ_64_VIEW: u32 = 0x0001_0002;
    let key = crate::paths::wide(r"SOFTWARE\Microsoft\Cryptography");
    let value = crate::paths::wide("MachineGuid");
    let mut buffer = [0_u16; 64];
    let mut size = size_of_val(&buffer) as u32;
    // SAFETY: the names are nul-terminated, size describes the writable buffer, and kind is optional.
    let code = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            key.as_ptr(),
            value.as_ptr(),
            REG_SZ_64_VIEW,
            std::ptr::null_mut(),
            buffer.as_mut_ptr(),
            &mut size,
        )
    };
    if code != 0 {
        return Err(io::Error::from_raw_os_error(code));
    }
    let id = wide_name(&buffer);
    if id.is_empty() {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "MachineGuid is empty"));
    }
    Ok(id)
}

#[cfg(not(windows))]
fn machine_id() -> io::Result<String> {
    let id = fs::read_to_string("/etc/machine-id")?;
    let id = id.trim();
    if id.is_empty() {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "machine-id is empty"));
    }
    Ok(id.to_string())
}

#[cfg(windows)]
fn wide_name(buffer: &[u16]) -> String {
    String::from_utf16_lossy(buffer.split(|&c| c == 0).next().unwrap_or_default())
}

#[cfg(windows)]
pub(super) fn zone() -> Result<String, HostError> {
    #[repr(C)]
    struct Zone {
        bias: i32,
        standard_name: [u16; 32],
        standard_date: [u16; 8],
        standard_bias: i32,
        daylight_name: [u16; 32],
        daylight_date: [u16; 8],
        daylight_bias: i32,
        key: [u16; 128],
        daylight_disabled: u8,
    }
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetDynamicTimeZoneInformation(zone: *mut Zone) -> u32;
    }
    let mut zone = std::mem::MaybeUninit::<Zone>::zeroed();
    // SAFETY: Zone has the Win32 layout, and GetDynamicTimeZoneInformation writes its fields.
    let result = unsafe { GetDynamicTimeZoneInformation(zone.as_mut_ptr()) };
    if result == u32::MAX {
        return Err(error(ErrorCode::StateUnavailable, "Windows did not report its time zone"));
    }
    // SAFETY: the call succeeded and the memory was zero-initialized before the call.
    let zone = unsafe { zone.assume_init() };
    let name = wide_name(&zone.key);
    Ok(if name.is_empty() { wide_name(&zone.standard_name) } else { name })
}

#[cfg(not(windows))]
pub(super) fn zone() -> Result<String, HostError> {
    let read_link = || {
        let link = fs::canonicalize("/etc/localtime").ok()?;
        link.to_str()?.split_once("/zoneinfo/").map(|(_, name)| name.to_string())
    };
    let name = std::env::var("TZ")
        .ok()
        .filter(|name| !name.is_empty())
        .or_else(read_link)
        .or_else(|| {
            fs::read_to_string("/etc/timezone")
                .ok()
                .map(|name| name.trim().to_string())
                .filter(|name| !name.is_empty())
        })
        .ok_or_else(|| error(ErrorCode::StateUnavailable, "Could not determine the host's time zone"))?;
    named_zone(&name)
}

#[cfg(not(windows))]
fn named_zone(name: &str) -> Result<String, HostError> {
    let name = name.strip_prefix(':').unwrap_or(name);
    let valid_name = Path::new(name)
        .components()
        .all(|part| matches!(part, std::path::Component::Normal(_)));
    let loaded = valid_name
        && fs::read(Path::new("/usr/share/zoneinfo").join(name)).is_ok_and(|bytes| bytes.len() >= 44 && bytes.starts_with(b"TZif"));
    if !loaded {
        return Err(error(
            ErrorCode::StateUnavailable,
            format!("Could not load the host's time zone {name:?}"),
        ));
    }
    Ok(name.to_owned())
}

#[cfg(test)]
#[cfg(target_os = "linux")]
mod tests {
    #[test]
    fn accepts_posix_colon_prefixed_named_zone() {
        assert_eq!(super::named_zone(":Australia/Sydney").unwrap(), "Australia/Sydney");
        assert!(super::named_zone(":No/Such/Zone").is_err());
    }
}
