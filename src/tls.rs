//! The web page's own certificate, so a password sent across the network is encrypted. It is made
//! once, kept beside the settings with its private key sealed by DPAPI, and made again only when it
//! can't be read here, is close to running out, or doesn't name an address this PC now has. One made again
//! keeps the private key, because another Hub remembers this one by its key.
use crate::secure::to_hex;
use chrono::{Datelike, TimeZone, Utc};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use serde::{Deserialize, Serialize};
use std::io;
use std::path::Path;
use std::sync::{Arc, LazyLock, Mutex};

const FILE: &str = "web-certificate.json";
/// Apple devices refuse a server certificate that lasts longer than this, even one the user trusts.
const VALID_DAYS: i64 = 825;
/// A certificate this close to its end is replaced, so it can't run out while the page is in use.
const RENEW_DAYS: i64 = 30;
const DAY: i64 = 24 * 60 * 60;
/// A certificate this close to its end counts as run out, for a clock that is a little ahead.
const EXPIRY_MARGIN: i64 = 60 * 60;

/// The start of the UTC day `at` falls in, which is the moment a certificate dated that day holds.
fn midnight(at: i64) -> i64 {
    at - at.rem_euclid(DAY)
}

#[derive(Serialize, Deserialize, Default)]
struct Saved {
    /// The certificate in DER, as hex. It is public, so it is kept plain.
    certificate: String,
    /// The PKCS#8 private key in DER, as hex, sealed so only this Windows user can read it.
    #[cfg_attr(not(target_os = "linux"), serde(with = "crate::secure::tls_private_key"))]
    key: String,
    /// When the certificate stops being valid, in Unix seconds.
    expires: i64,
    /// The names and addresses it was made for. A file from before this was kept has none, so it is made again once.
    #[serde(default)]
    names: Vec<String>,
}

/// The certificate and key the page answers with.
pub struct Identity {
    pub certificate: Vec<u8>,
    key: Vec<u8>,
    expires: i64,
    names: Vec<String>,
    /// SHA-256 of the certificate as browsers show it, so the user can check what their browser was given.
    pub fingerprint: String,
    /// SHA-256 of the public key, in lowercase hex. It stays the same when the certificate is made again, and
    /// is what another Hub compares and remembers. Empty when the certificate can't be read.
    pub connection_fingerprint: String,
}

impl Identity {
    /// `expires` is taken to the start of its UTC day, as the certificate holds only the date. That
    /// also corrects a time saved before it was kept that way.
    fn new(certificate: Vec<u8>, key: Vec<u8>, expires: i64, names: Vec<String>) -> Self {
        let fingerprint = fingerprint_of(&certificate);
        let connection_fingerprint = connection_fingerprint_of(&certificate).unwrap_or_default();
        Self {
            certificate,
            key,
            expires: midnight(expires),
            names,
            fingerprint,
            connection_fingerprint,
        }
    }

    /// Whether it can still be used: in date, and naming everything a browser has needed of it.
    fn usable_for(&self, now: i64, names: &[String]) -> bool {
        self.fresh(now) && names.iter().all(|name| self.names.contains(name))
    }

    /// Whether a browser connecting to this address would find it in the certificate.
    #[cfg(test)]
    #[cfg(windows)]
    fn names_address(&self, ip: std::net::IpAddr) -> bool {
        self.names.contains(&ip.to_string())
    }

    /// The TLS settings for the listener, using the ring backend.
    pub fn server_config(&self) -> Result<Arc<rustls::ServerConfig>, rustls::Error> {
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(self.key.clone()));
        let config = rustls::ServerConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()?
            .with_no_client_auth()
            .with_single_cert(vec![CertificateDer::from(self.certificate.clone())], key)?;
        Ok(Arc::new(config))
    }

    /// Whether it is in date for a while yet. One that ends later than any made today was made while the clock
    /// was ahead, so it hasn't started yet and browsers refuse it.
    fn fresh(&self, now: i64) -> bool {
        self.expires - RENEW_DAYS * DAY > now && self.expires <= midnight(now + (VALID_DAYS + 1) * DAY)
    }

    /// Whether browsers would now refuse it as out of date, or are within `EXPIRY_MARGIN` of it.
    pub fn expired(&self, now: i64) -> bool {
        self.expires - EXPIRY_MARGIN <= now
    }
}

impl Drop for Identity {
    fn drop(&mut self) {
        for byte in &mut self.key {
            // SAFETY: each element in `self.key` is a valid, exclusively owned mutable byte.
            unsafe { std::ptr::write_volatile(byte, 0) };
        }
    }
}

fn fingerprint_of(certificate: &[u8]) -> String {
    let digest = ring::digest::digest(&ring::digest::SHA256, certificate);
    digest.as_ref().iter().map(|b| format!("{b:02X}")).collect::<Vec<_>>().join(":")
}

fn connection_fingerprint_of(certificate: &[u8]) -> Option<String> {
    let certificate = CertificateDer::from(certificate);
    let certificate = rustls::server::ParsedCertificate::try_from(&certificate).ok()?;
    let digest = ring::digest::digest(&ring::digest::SHA256, certificate.subject_public_key_info().as_ref());
    Some(to_hex(digest.as_ref()))
}

fn from_hex(text: &str) -> Option<Vec<u8>> {
    if !text.len().is_multiple_of(2) {
        return None;
    }
    (0..text.len())
        .step_by(2)
        .map(|at| u8::from_str_radix(text.get(at..at + 2)?, 16).ok())
        .collect()
}

/// Addresses someone has logged in on. They are in the next certificate, and are why one is made again
/// when the one in use doesn't name them: an address no one has used never is.
static REQUESTED: Mutex<Vec<String>> = Mutex::new(Vec::new());
/// Past this many the oldest is forgotten, so a PC with many changing addresses can't grow it for ever.
const MAX_REQUESTED: usize = 32;
/// The most names a certificate carries over from the ones before it.
const MAX_NAMES: usize = 64;

/// Asks for the next certificate to name this address, which someone has just logged in on. Whether it is news.
/// Never a loopback one: the certificate names the usual ones, and any local program can use the rest.
pub fn want_address(ip: std::net::IpAddr) -> bool {
    let ip = ip.to_canonical();
    let name = ip.to_string();
    let mut requested = crate::engine::lock(&REQUESTED);
    if ip.is_loopback() || ip.is_unspecified() || requested.contains(&name) {
        return false;
    }
    if requested.len() >= MAX_REQUESTED {
        requested.remove(0);
    }
    requested.push(name);
    true
}

/// What every certificate names: localhost, the loopback addresses, this PC's name, and any address
/// a browser has used. Needs no look at the adapters.
fn required_names() -> Vec<String> {
    let mut names = vec!["localhost".to_string(), "127.0.0.1".to_string(), "::1".to_string()];
    if let Ok(host) = std::env::var("COMPUTERNAME") {
        let host = host.trim().to_ascii_lowercase();
        if !host.is_empty() {
            names.push(host);
        }
    }
    names.extend(crate::engine::lock(&REQUESTED).iter().cloned());
    names
}

/// The names a new certificate is made for: those it must have and this PC's network addresses as they are now.
/// Asks the adapters, so call this off the window's thread.
fn names() -> Vec<String> {
    let mut names = required_names();
    names.extend(crate::net::server_addresses());
    names.retain(|name| !name.is_empty());
    crate::net::unique(names)
}

/// A new self-signed certificate for these names, lasting `VALID_DAYS` from `now`.
fn create(names: &[String], now: i64) -> Result<Identity, rcgen::Error> {
    issue(names, now, rcgen::KeyPair::generate()?)
}

fn issue(names: &[String], now: i64, key: rcgen::KeyPair) -> Result<Identity, rcgen::Error> {
    let date = |at: i64| {
        let day = Utc.timestamp_opt(at, 0).single().unwrap_or_else(Utc::now);
        rcgen::date_time_ymd(day.year(), day.month() as u8, day.day() as u8)
    };
    let mut params = rcgen::CertificateParams::default();
    // A name that isn't valid in a certificate (an odd PC name) is left out rather than failing.
    params.subject_alt_names = names
        .iter()
        .filter_map(|name| match name.parse::<std::net::IpAddr>() {
            Ok(ip) => Some(rcgen::SanType::IpAddress(ip)),
            Err(_) => name.as_str().try_into().ok().map(rcgen::SanType::DnsName),
        })
        .collect();
    params.distinguished_name = rcgen::DistinguishedName::new();
    params.distinguished_name.push(rcgen::DnType::CommonName, "Ark Server Hub web page");
    // A day back, so a client whose clock is a little behind still accepts it.
    params.not_before = date(now - DAY);
    // The certificate holds a date, so it ends at the start of that UTC day, and this keeps exactly that.
    let expires = midnight(now + VALID_DAYS * DAY);
    params.not_after = date(expires);
    params.key_usages = vec![rcgen::KeyUsagePurpose::DigitalSignature];
    params.extended_key_usages = vec![rcgen::ExtendedKeyUsagePurpose::ServerAuth];
    let certificate = params.self_signed(&key)?;
    Ok(Identity::new(
        certificate.der().to_vec(),
        key.serialize_der(),
        expires,
        names.to_vec(),
    ))
}

/// A certificate with a foreign key is kept for recovery.
#[cfg(not(target_os = "linux"))]
fn load(path: &Path) -> io::Result<Option<Identity>> {
    let text = match std::fs::read(path) {
        Ok(text) => text,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    let Ok(raw) = serde_json::from_slice::<serde_json::Value>(&text) else {
        return Ok(None);
    };
    if let Some(key) = raw["key"].as_str() {
        if crate::secure::is_linux_sealed(key) {
            return Err(io::Error::other(
                "the saved web certificate's key was saved on another system and was kept",
            ));
        }
        if crate::secure::is_dpapi_sealed(key) && crate::secure::unseal(key).is_none() {
            return Err(io::Error::other(
                "the saved web certificate's key couldn't be decrypted and was kept",
            ));
        }
    }
    let saved = serde_json::from_value::<Saved>(raw);
    crate::secure::take_unreadable();
    let identity = saved.ok().and_then(|saved| {
        let certificate = from_hex(&saved.certificate).unwrap_or_default();
        let mut identity = Identity::new(certificate, from_hex(&saved.key)?, saved.expires, saved.names);
        if identity.server_config().is_err() {
            // Only the certificate may be damaged. Counted as run out, it is made again with the same key.
            identity.expires = 0;
        }
        Some(identity)
    });
    Ok(identity)
}

// The daemon's sealing key is separate from the TLS key. These fixed associated-data
// fields bind the TLS envelope to the host rather than to a profile.
#[cfg(target_os = "linux")]
const TLS_FIELD: &str = "tls_private_key";

#[cfg(target_os = "linux")]
fn load(path: &Path) -> io::Result<Option<Identity>> {
    let text = match std::fs::read(path) {
        Ok(text) => text,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    let decode = || -> io::Result<Identity> {
        let saved: Saved = serde_json::from_slice(&text).map_err(io::Error::other)?;
        let key = crate::state_dirs::sealing_key(path.parent().ok_or(io::ErrorKind::InvalidInput)?, false)?;
        let key = key.open("host", TLS_FIELD, &saved.key)?;
        let certificate = from_hex(&saved.certificate).ok_or(io::ErrorKind::InvalidData)?;
        let key = from_hex(&key).ok_or(io::ErrorKind::InvalidData)?;
        let identity = Identity::new(certificate, key, saved.expires, saved.names);
        identity.server_config().map_err(io::Error::other)?;
        Ok(identity)
    };
    decode()
        .map(Some)
        .map_err(|error| io::Error::other(format!("the saved web certificate's key could not be opened and was kept: {error}")))
}

#[cfg(target_os = "linux")]
fn seal_key(path: &Path, key: &[u8]) -> io::Result<String> {
    let sealer = crate::state_dirs::sealing_key(path.parent().ok_or(io::ErrorKind::InvalidInput)?, true)?;
    sealer.seal("host", TLS_FIELD, &to_hex(key))
}

/// The certificate saved at `path`, or a new one saved there in its place when it is missing,
/// damaged, about to run out, or doesn't name all of `required`. A new one also names `extra`, such as
/// this PC's addresses now, but those alone never make one: an address no browser has used changes nothing,
/// so a virtual switch that picks a new address at every boot doesn't give the page a new fingerprint each time.
fn load_or_create_at(path: &Path, now: i64, required: &[String], extra: &[String]) -> io::Result<Identity> {
    let saved = match load(path)? {
        Some(identity) if identity.usable_for(now, required) => return Ok(identity),
        saved => saved,
    };
    // The old names stay in, so an address that comes and goes (a VPN) doesn't change the fingerprint each time.
    let mut all = required.to_vec();
    all.extend(extra.iter().filter(|name| !required.contains(name)).cloned());
    // The newest of them first, as a new certificate starts with what was wanted of it.
    for name in saved.iter().flat_map(|identity| identity.names.iter()) {
        if !all.contains(name) && all.len() < MAX_NAMES {
            all.push(name.clone());
        }
    }
    // The key stays, as another Hub that connected before refuses a different one. A damaged key can't be used.
    let kept = saved
        .as_ref()
        .and_then(|old| rcgen::KeyPair::try_from(&PrivatePkcs8KeyDer::from(old.key.as_slice())).ok());
    let identity = match kept {
        Some(key) => issue(&all, now, key),
        None => create(&all, now),
    }
    .map_err(io::Error::other)?;
    if let Some(folder) = path.parent() {
        std::fs::create_dir_all(folder)?;
    }
    let saved = Saved {
        certificate: to_hex(&identity.certificate),
        #[cfg(target_os = "linux")]
        key: seal_key(path, &identity.key)?,
        #[cfg(not(target_os = "linux"))]
        key: to_hex(&identity.key),
        expires: identity.expires,
        names: identity.names.clone(),
    };
    // Saving seals the key; a key that can't be sealed or saved fails here, so the page stays off
    // rather than showing a fingerprint that changes on every start.
    let text = serde_json::to_vec_pretty(&saved).map_err(io::Error::other)?;
    #[cfg(target_os = "linux")]
    {
        use std::os::fd::AsFd;
        let folder = std::fs::File::open(path.parent().ok_or(io::ErrorKind::InvalidInput)?)?;
        let leaf = path.file_name().ok_or(io::ErrorKind::InvalidInput)?;
        match crate::linux::fs::create_file(folder.as_fd(), leaf, &text, 0o600) {
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                crate::linux::fs::replace_file(folder.as_fd(), leaf, &text, 0o600, &[])?;
            }
            result => result?,
        }
    }
    #[cfg(not(target_os = "linux"))]
    crate::config::atomic_write(path, &text)?;
    crate::engine::write_app_log("app", "Made a new certificate for the web page's encrypted connection");
    Ok(identity)
}

/// The certificate in use. Only ever held long enough to copy or swap the handle, never while one is made.
static CURRENT: LazyLock<Mutex<Option<Arc<Identity>>>> = LazyLock::new(|| Mutex::new(None));
/// Held while a certificate is read or made, so two callers don't each make one.
static MAKING: Mutex<()> = Mutex::new(());

/// The page's certificate, loaded or made when needed, and made again when it runs low or an address
/// is missing from it. Reads files and the adapters, so keep it off the window's thread.
pub fn identity() -> io::Result<Arc<Identity>> {
    let now = Utc::now().timestamp();
    let wanted = required_names();
    let cached = || {
        crate::engine::lock(&CURRENT)
            .clone()
            .filter(|identity| identity.usable_for(now, &wanted))
    };
    if let Some(identity) = cached() {
        return Ok(identity);
    }
    let _making = crate::engine::lock(&MAKING);
    // Another caller may have made it while this one waited.
    if let Some(identity) = cached() {
        return Ok(identity);
    }
    let identity = Arc::new(load_or_create_at(
        &crate::config::Config::folder().join(FILE),
        now,
        &wanted,
        &names(),
    )?);
    *crate::engine::lock(&CURRENT) = Some(identity.clone());
    Ok(identity)
}

thread_local! {
    /// What the last look found, for a frame that lands while the handle is being swapped.
    static LAST_FINGERPRINTS: std::cell::RefCell<Option<(String, String)>> = const { std::cell::RefCell::new(None) };
}

/// The fingerprint of the certificate in use, once the page has loaded one. Never waits and never
/// touches the disk, as the settings page asks every frame.
pub fn fingerprint() -> Option<String> {
    fingerprints().map(|(certificate, _)| certificate)
}

/// The fingerprint another Hub compares before it connects, found the same way.
pub fn connection_fingerprint() -> Option<String> {
    fingerprints().map(|(_, connection)| connection).filter(|found| !found.is_empty())
}

fn fingerprints() -> Option<(String, String)> {
    let of = |current: &Option<Arc<Identity>>| {
        current
            .as_ref()
            .map(|identity| (identity.fingerprint.clone(), identity.connection_fingerprint.clone()))
    };
    match CURRENT.try_lock() {
        Ok(current) => {
            let found = of(&current);
            LAST_FINGERPRINTS.with(|last| last.borrow_mut().clone_from(&found));
            found
        }
        Err(std::sync::TryLockError::Poisoned(poisoned)) => of(&poisoned.into_inner()),
        Err(std::sync::TryLockError::WouldBlock) => LAST_FINGERPRINTS.with(|last| last.borrow().clone()),
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub(crate) fn test_names() -> Vec<String> {
        vec!["localhost".into(), "127.0.0.1".into(), "Bad Name!".into()]
    }

    /// A certificate kept only in memory, for tests that serve over TLS.
    pub(crate) fn throwaway() -> Identity {
        create(&test_names(), Utc::now().timestamp()).unwrap()
    }

    /// One that ran out long ago.
    pub(crate) fn expired() -> Identity {
        create(&test_names(), Utc::now().timestamp() - (VALID_DAYS + 10) * DAY).unwrap()
    }

    fn folder(name: &str) -> std::path::PathBuf {
        let folder = std::env::temp_dir().join(format!("ash-tls-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&folder);
        folder
    }

    #[cfg(any(windows, target_os = "linux"))]
    #[test]
    fn certificate_is_kept_across_restarts_and_its_key_sealed() {
        let path = folder("persist").join(FILE);
        let now = Utc::now().timestamp();
        let first = load_or_create_at(&path, now, &test_names(), &[]).unwrap();
        assert_eq!(first.fingerprint.len(), 32 * 3 - 1, "SHA-256 as AA:BB:..");
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(!text.contains(&to_hex(&first.key)), "the private key is never saved readable");
        let again = load_or_create_at(&path, now, &test_names(), &[]).unwrap();
        assert_eq!((again.fingerprint.as_str(), &again.key), (first.fingerprint.as_str(), &first.key));
        assert!(again.server_config().is_ok());
    }

    #[test]
    fn secret_envelope_tls_key_survives_startup() {
        let path = folder("secret-envelope").join(FILE);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let raw = serde_json::to_vec(&serde_json::json!({
            "certificate": "", "key": crate::secure::linux_secret_fixture("key"), "expires": 0
        }))
        .unwrap();
        std::fs::write(&path, &raw).unwrap();
        let error = load_or_create_at(&path, Utc::now().timestamp(), &test_names(), &[]).err().unwrap();
        #[cfg(windows)]
        assert_eq!(
            error.to_string(),
            "the saved web certificate's key was saved on another system and was kept"
        );
        #[cfg(target_os = "linux")]
        assert!(error.to_string().contains("was kept"));
        assert_eq!(std::fs::read(&path).unwrap(), raw);
        std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn a_tls_key_from_another_windows_account_is_kept() {
        let root = crate::paths::own_dir("foreign-dpapi-tls");
        let path = root.join(FILE);
        let now = Utc::now().timestamp();
        let first = load_or_create_at(&path, now, &test_names(), &[]).unwrap();
        let raw = std::fs::read(&path).unwrap();
        crate::secure::UNSEAL_FAILS.set(true);
        let attempted = load_or_create_at(&path, now, &test_names(), &[]);
        crate::secure::UNSEAL_FAILS.set(false);
        assert!(attempted.is_err());
        assert_eq!(std::fs::read(&path).unwrap(), raw);
        assert_eq!(
            load_or_create_at(&path, now, &test_names(), &[]).unwrap().fingerprint,
            first.fingerprint
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_sealed_key_round_trips_renews_the_certificate_and_is_kept_if_unreadable() {
        use std::os::unix::fs::PermissionsExt;

        let path = folder("linux-tls-sealed").join(FILE);
        let key_file = path.with_file_name("sealing.key");
        let now = Utc::now().timestamp();
        let first = load_or_create_at(&path, now, &test_names(), &[]).unwrap();
        let stored: serde_json::Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        let envelope = stored["key"].as_str().unwrap();
        assert!(crate::secure::is_linux_sealed(envelope));
        let key = std::fs::metadata(&key_file).unwrap();
        assert_eq!((key.len(), key.permissions().mode() & 0o777), (32, 0o600));
        let again = load_or_create_at(&path, now, &test_names(), &[]).unwrap();
        assert_eq!(first.certificate, again.certificate);
        assert!(first.key == again.key);
        let later = load_or_create_at(&path, now + (VALID_DAYS - RENEW_DAYS + 1) * DAY, &test_names(), &[]).unwrap();
        assert_ne!(later.certificate, first.certificate);
        assert!(later.key == first.key);
        let saved = std::fs::read(&path).unwrap();
        std::fs::remove_file(&key_file).unwrap();
        let error = load_or_create_at(&path, now, &test_names(), &[]).err().unwrap();
        assert!(error.to_string().contains("was kept"));
        assert_eq!(std::fs::read(&path).unwrap(), saved);
        assert!(!key_file.exists());
        std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn unreadable_or_expiring_certificates_are_replaced() {
        let path = folder("replace").join(FILE);
        let now = Utc::now().timestamp();
        let first = load_or_create_at(&path, now, &test_names(), &[]).unwrap();
        // Close to running out.
        let later = load_or_create_at(&path, now + (VALID_DAYS - RENEW_DAYS + 1) * DAY, &test_names(), &[]).unwrap();
        assert_ne!(later.fingerprint, first.fingerprint);
        assert_eq!(
            later.connection_fingerprint, first.connection_fingerprint,
            "a paired Hub is not locked out"
        );
        // Only the certificate is damaged, so the key stays.
        for damaged in ["", "00ff", "not hex"] {
            let mut saved: serde_json::Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
            saved["certificate"] = damaged.into();
            std::fs::write(&path, saved.to_string()).unwrap();
            let mended = load_or_create_at(&path, now, &test_names(), &[]).unwrap();
            assert!(mended.server_config().is_ok());
            assert_eq!(mended.connection_fingerprint, first.connection_fingerprint, "{damaged:?}");
        }
        // Damaged data without a DPAPI envelope can be replaced.
        let mut saved: serde_json::Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        saved["key"] = "00112233445566778899aabbccddeeff".into();
        std::fs::write(&path, saved.to_string()).unwrap();
        let replaced = load_or_create_at(&path, now, &test_names(), &[]).unwrap();
        assert_ne!(replaced.fingerprint, later.fingerprint);
        assert_ne!(replaced.connection_fingerprint, later.connection_fingerprint);
        std::fs::write(&path, "not json").unwrap();
        assert!(load_or_create_at(&path, now, &test_names(), &[]).unwrap().server_config().is_ok());
    }

    #[cfg(any(windows, target_os = "linux"))]
    #[test]
    fn a_new_address_makes_a_certificate_that_names_it() {
        let path = folder("address").join(FILE);
        let now = Utc::now().timestamp();
        let first = load_or_create_at(&path, now, &test_names(), &[]).unwrap();
        let moved: Vec<String> = test_names().into_iter().chain(["192.168.7.20".to_string()]).collect();
        let second = load_or_create_at(&path, now, &moved, &[]).unwrap();
        assert_ne!(
            second.fingerprint, first.fingerprint,
            "a browser using the new address would refuse the old one"
        );
        assert_eq!(first.connection_fingerprint.len(), 64);
        assert_eq!(second.connection_fingerprint, first.connection_fingerprint);
        assert!(second.key == first.key, "a paired Hub is not locked out");
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(!text.contains(&to_hex(&second.key)), "a key used again is sealed again");
        assert!(
            second.usable_for(now, &moved) && second.usable_for(now, &test_names()),
            "the old names stay in"
        );
        // The address going away again changes nothing, so a VPN coming and going doesn't keep replacing it.
        assert_eq!(
            load_or_create_at(&path, now, &test_names(), &[]).unwrap().fingerprint,
            second.fingerprint
        );
        // A file saved before the names were kept is made again once.
        let mut saved: serde_json::Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        saved.as_object_mut().unwrap().remove("names");
        std::fs::write(&path, saved.to_string()).unwrap();
        assert_ne!(load_or_create_at(&path, now, &moved, &[]).unwrap().fingerprint, second.fingerprint);
    }

    #[cfg(windows)]
    #[test]
    fn an_address_no_browser_has_used_never_changes_the_certificate() {
        let path = folder("unused").join(FILE);
        let now = Utc::now().timestamp();
        let first = load_or_create_at(&path, now, &test_names(), &[]).unwrap();
        // A virtual switch or VPN gives this PC a new address at every boot; nothing connects to it.
        let adapters = vec!["172.28.64.1".to_string(), "10.8.0.3".to_string()];
        let again = load_or_create_at(&path, now, &test_names(), &adapters).unwrap();
        assert_eq!(
            again.fingerprint, first.fingerprint,
            "a new adapter address alone must not give browsers a new certificate"
        );
        // The first certificate does name the addresses of the adapters at that time.
        let fresh = load_or_create_at(&folder("unused-new").join(FILE), now, &test_names(), &adapters).unwrap();
        assert!(fresh.usable_for(now, &adapters));
        // Once a browser has used the new address, the next certificate names it, and keeps the old names.
        let used: Vec<String> = test_names().into_iter().chain(["172.28.64.1".to_string()]).collect();
        let named = load_or_create_at(&path, now, &used, &adapters).unwrap();
        assert_ne!(named.fingerprint, first.fingerprint);
        assert!(named.names_address("172.28.64.1".parse().unwrap()) && !first.names_address("172.28.64.1".parse().unwrap()));
        assert!(named.usable_for(now, &test_names()));
        assert!(want_address("172.99.99.99".parse().unwrap()));
        assert!(!want_address("172.99.99.99".parse().unwrap()), "known already, so no new check");
        assert!(
            required_names().contains(&"172.99.99.99".to_string()),
            "an address a connection used is required of the next certificate"
        );
    }

    #[cfg(any(windows, target_os = "linux"))]
    #[test]
    fn loopback_addresses_never_change_the_certificate_and_its_names_are_limited() {
        for loopback in ["127.0.0.2", "127.0.0.3", "::ffff:127.0.0.4", "0.0.0.0", "::"] {
            assert!(!want_address(loopback.parse().unwrap()));
            assert!(
                !required_names().contains(&loopback.to_string()),
                "{loopback}: any local program can connect to it or it is unspecified"
            );
        }
        // Years of changing addresses.
        let (path, now) = (folder("limited").join(FILE), Utc::now().timestamp());
        for n in 0..40 {
            let used: Vec<String> = test_names().into_iter().chain((0..4).map(|m| format!("10.{n}.0.{m}"))).collect();
            let identity = load_or_create_at(&path, now, &used, &[]).unwrap();
            assert!(identity.usable_for(now, &used), "what is needed now always stays");
            assert!(identity.names.len() <= 64, "{} names after {n} changes", identity.names.len());
        }
    }

    #[cfg(any(windows, target_os = "linux"))]
    #[test]
    fn a_certificate_made_while_the_clock_was_ahead_is_made_again() {
        let path = folder("clock-ahead").join(FILE);
        let now = Utc::now().timestamp();
        let ahead = load_or_create_at(&path, now + 40 * DAY, &test_names(), &[]).unwrap();
        let right = load_or_create_at(&path, now, &test_names(), &[]).unwrap();
        assert!(right.expires < ahead.expires, "browsers refuse one that hasn't started yet");
        assert_eq!(right.connection_fingerprint, ahead.connection_fingerprint);
        // One made today, earlier or by a clock an hour ahead, stays.
        for made in [now - 5 * 60 * 60, now + 60 * 60] {
            assert!(create(&test_names(), made).unwrap().fresh(now));
        }
    }

    #[test]
    fn expiry_is_the_end_date_the_certificate_holds() {
        // 23:00 UTC, so the end date's midnight falls 23 hours before now plus the valid days.
        let now = midnight(Utc::now().timestamp()) + 23 * 60 * 60;
        let identity = create(&test_names(), now).unwrap();
        let encoded = Utc.timestamp_opt(identity.expires, 0).unwrap().format("%y%m%d%H%M%SZ").to_string();
        assert!(
            identity.certificate.windows(encoded.len()).any(|bytes| bytes == encoded.as_bytes()),
            "not_after is {encoded}"
        );
        let reckoned = now + VALID_DAYS * DAY;
        assert!(
            identity.expired(reckoned - 12 * 60 * 60),
            "browsers already refuse it here, so the page mustn't keep serving it"
        );
        assert!(identity.expired(identity.expires - EXPIRY_MARGIN) && !identity.expired(identity.expires - EXPIRY_MARGIN - 1));
        // A time saved by an earlier version is read as the date the certificate holds.
        assert_eq!(
            Identity::new(identity.certificate.clone(), identity.key.clone(), reckoned, Vec::new()).expires,
            identity.expires
        );
    }

    #[test]
    fn the_fingerprint_never_waits_for_a_certificate_being_made() {
        let _making = crate::engine::lock(&MAKING);
        let current = crate::engine::lock(&CURRENT);
        let (done, finished) = std::sync::mpsc::channel();
        std::thread::spawn(move || done.send(fingerprint()).unwrap());
        assert!(
            finished.recv_timeout(std::time::Duration::from_secs(2)).is_ok(),
            "the settings page would freeze"
        );
        drop(current);
    }
}
