//! Certificates the game needs. Some Windows installs don't have them, and the server then
//! can't reach its own services. A root goes in the trusted roots; an intermediate, which another
//! certificate vouches for, goes in the intermediate store, or Windows can reject chains it checks.
use crate::paths::wide;
use std::ffi::c_void;
use std::ptr::{null, null_mut};

/// Name, system store, address and SHA-256 fingerprint. A file that doesn't match is never installed.
const CERTIFICATES: [(&str, &str, &str, &str); 2] = [
    (
        "Amazon Root CA 1",
        ROOT,
        "https://www.amazontrust.com/repository/AmazonRootCA1.cer",
        "8ecde6884f3d87b1125ba31ac3fcb13d7016de7f57cc904fe1cb97c6ae98196e",
    ),
    (
        "Amazon RSA 2048 M02",
        INTERMEDIATE,
        "https://crt.r2m02.amazontrust.com/r2m02.cer",
        "b0f330a31a0c50987e1c3a7bb02c2dda682991d3165b517bd44fba4a6020bd94",
    ),
];

/// The trusted root store, and the store for intermediate certificate authorities.
const ROOT: &str = "ROOT";
const INTERMEDIATE: &str = "CA";

const X509_ENCODING: u32 = 1;
const PKCS7_ENCODING: u32 = 0x1_0000;
const SYSTEM_STORE_PROVIDER: usize = 10;
const LOCAL_MACHINE: u32 = 2 << 16;
const READ_ONLY: u32 = 0x8000;
const FIND_BY_SUBJECT_TEXT: u32 = (8 << 16) | 7;
const REPLACE_EXISTING: u32 = 3;
const SHA256_ALGORITHM: usize = 0x41;

#[link(name = "crypt32")]
extern "system" {
    fn CertOpenStore(provider: usize, encoding: u32, crypto: usize, flags: u32, name: *const c_void) -> *mut c_void;
    fn CertCloseStore(store: *mut c_void, flags: u32) -> i32;
    fn CertFindCertificateInStore(
        store: *mut c_void,
        encoding: u32,
        flags: u32,
        kind: u32,
        what: *const c_void,
        previous: *const c_void,
    ) -> *const c_void;
    fn CertFreeCertificateContext(certificate: *const c_void) -> i32;
    fn CertAddEncodedCertificateToStore(
        store: *mut c_void,
        encoding: u32,
        data: *const u8,
        length: u32,
        how: u32,
        added: *mut c_void,
    ) -> i32;
}

#[link(name = "bcrypt")]
extern "system" {
    fn BCryptHash(
        algorithm: usize,
        secret: *const u8,
        secret_length: u32,
        input: *const u8,
        input_length: u32,
        output: *mut u8,
        output_length: u32,
    ) -> i32;
}

/// One of the PC's certificate stores, closed again when dropped.
struct RootStore(*mut c_void);

impl RootStore {
    fn open(store: &str, flags: u32) -> Option<Self> {
        let name = wide(store);
        // SAFETY: the name is null terminated and outlives the call.
        let store = unsafe { CertOpenStore(SYSTEM_STORE_PROVIDER, 0, 0, LOCAL_MACHINE | flags, name.as_ptr().cast()) };
        (!store.is_null()).then_some(Self(store))
    }
}

impl Drop for RootStore {
    fn drop(&mut self) {
        // SAFETY: the store came from CertOpenStore and is closed once.
        unsafe { CertCloseStore(self.0, 0) };
    }
}

/// The SHA-256 of some bytes as lowercase hex.
fn fingerprint(bytes: &[u8]) -> Option<String> {
    let mut hash = [0u8; 32];
    let length = u32::try_from(bytes.len()).ok()?;
    // SAFETY: the pointers and lengths describe live buffers.
    let status = unsafe { BCryptHash(SHA256_ALGORITHM, null(), 0, bytes.as_ptr(), length, hash.as_mut_ptr(), 32) };
    (status == 0).then(|| crate::secure::to_hex(&hash))
}

/// The start of Windows' CERT_CONTEXT: the certificate's encoded bytes.
#[repr(C)]
struct CertContext {
    encoding: u32,
    encoded: *const u8,
    length: u32,
}

/// Whether the store has the certificate with this fingerprint. The subject text only narrows the
/// search, as another certificate can share a name.
fn present(store: &str, name: &str, expected: &str) -> bool {
    let Some(store) = RootStore::open(store, READ_ONLY) else {
        return false;
    };
    let name = wide(name);
    let mut previous: *const c_void = null();
    loop {
        // SAFETY: the store is open and the name is null terminated and outlives the call. The search frees `previous`.
        let found = unsafe {
            CertFindCertificateInStore(
                store.0,
                X509_ENCODING | PKCS7_ENCODING,
                0,
                FIND_BY_SUBJECT_TEXT,
                name.as_ptr().cast(),
                previous,
            )
        };
        if found.is_null() {
            return false;
        }
        // SAFETY: a certificate context starts with these fields, and its bytes live until it is freed.
        let der = unsafe {
            let context = &*found.cast::<CertContext>();
            if context.encoded.is_null() || context.length == 0 {
                &[]
            } else {
                std::slice::from_raw_parts(context.encoded, context.length as usize)
            }
        };
        if fingerprint(der).as_deref() == Some(expected) {
            // SAFETY: the certificate came from the search above and is freed once.
            unsafe { CertFreeCertificateContext(found) };
            return true;
        }
        previous = found;
    }
}

/// Names of the certificates missing from this PC.
pub fn missing() -> Vec<String> {
    CERTIFICATES
        .iter()
        .filter(|(name, store, _, expected)| !present(store, name, expected))
        .map(|(name, ..)| (*name).to_string())
        .collect()
}

/// Downloads and installs one certificate. Needs administrator rights.
fn install_one(store: &str, url: &str, expected: &str) -> Result<(), String> {
    let mut response = crate::net::http().get(url).call().map_err(|e| e.to_string())?;
    let bytes = response
        .body_mut()
        .with_config()
        .limit(256 * 1024)
        .read_to_vec()
        .map_err(|e| e.to_string())?;
    if fingerprint(&bytes).as_deref() != Some(expected) {
        return Err("The downloaded file wasn't the expected certificate, so it wasn't installed".into());
    }
    let store = RootStore::open(store, 0).ok_or("Windows refused access to its certificates. Open this app as administrator.")?;
    let length = u32::try_from(bytes.len()).map_err(|e| e.to_string())?;
    // SAFETY: the store is open, and the pointer and length describe the downloaded bytes.
    let added = unsafe { CertAddEncodedCertificateToStore(store.0, X509_ENCODING, bytes.as_ptr(), length, REPLACE_EXISTING, null_mut()) };
    if added == 0 {
        return Err("Windows refused the certificate".into());
    }
    Ok(())
}

pub fn install(names: &[String]) -> Result<(), String> {
    for (name, store, url, expected) in CERTIFICATES {
        if names.iter().any(|n| n == name) {
            install_one(store, url, expected).map_err(|e| format!("{name}: {e}"))?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fingerprints_match_a_known_value() {
        let hash = fingerprint(b"abc");
        assert_eq!(
            hash.as_deref(),
            Some("ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad")
        );
    }

    #[test]
    fn a_made_up_name_is_missing() {
        assert!(!present(ROOT, "No Such Certificate Name", CERTIFICATES[0].3));
    }

    #[test]
    fn a_matching_name_with_another_fingerprint_is_missing() {
        let abc = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";
        assert!(
            !present(ROOT, "Microsoft", abc),
            "Microsoft's roots are there, but none is this certificate"
        );
        assert_eq!(fingerprint(b"abc").as_deref(), Some(abc));
        assert_ne!(fingerprint(b"other").as_deref(), Some(abc));
    }

    #[test]
    fn only_roots_are_trusted_roots() {
        let stores: Vec<&str> = CERTIFICATES.iter().map(|c| c.1).collect();
        assert_eq!(
            stores,
            [ROOT, INTERMEDIATE],
            "the Amazon RSA 2048 M02 certificate is an intermediate"
        );
    }
}
