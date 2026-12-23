//! Linux v1 saved secrets and passphrase-wrapped recovery keys.
use crate::secure::{is_linux_sealed, linux_tagged_text, to_hex};
use ring::{aead, digest, pbkdf2, rand};
use serde_json::{json, Value};
use std::fs::{self, File, OpenOptions};
use std::io::{self, ErrorKind, Read};
use std::num::NonZeroU32;
use std::os::fd::AsFd;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::Path;

use super::fs::{create_file, open_regular};

// The matching wire-format recognizer lives in secure.rs.
const PREFIX: &str = "!ark-hub-linux:v1:aes-256-gcm:";
const KEY_LEN: usize = 32;
const KEY_ID_LEN: usize = 16;
const NONCE_LEN: usize = 12;
const SALT_LEN: usize = 16;

// The recovery file is this magic, a big-endian u32 iteration count, salt, nonce and sealed key.
// Everything before the sealed key is also authenticated as AAD.
const WRAP_MAGIC: &[u8] = b"ark-hub-wrapped-key-v1\0";
const WRAP_HEADER_LEN: usize = WRAP_MAGIC.len() + 4 + SALT_LEN + NONCE_LEN;
const WRAP_LEN: usize = WRAP_HEADER_LEN + KEY_LEN + aead::MAX_TAG_LEN;
// https://cheatsheetseries.owasp.org/cheatsheets/Password_Storage_Cheat_Sheet.html#pbkdf2
const EXPORT_ITERATIONS: u32 = 600_000;
// A corrupt or untrusted recovery file must not request hours of PBKDF2 work.
const MAX_WRAP_ITERATIONS: u32 = 10_000_000;

pub struct Key([u8; KEY_LEN]);

fn zeroize(bytes: &mut [u8]) {
    for byte in bytes {
        // SAFETY: `byte` is a valid, aligned, uniquely borrowed mutable reference to a `u8`.
        unsafe { std::ptr::write_volatile(byte, 0) };
    }
    std::sync::atomic::compiler_fence(std::sync::atomic::Ordering::SeqCst);
}

fn keys_equal(a: &[u8; KEY_LEN], b: &[u8; KEY_LEN]) -> bool {
    constant_time_eq::constant_time_eq_32(a, b)
}

impl Drop for Key {
    fn drop(&mut self) {
        zeroize(&mut self.0);
    }
}

impl Key {
    /// Create a fresh key in an exclusive owner-only file inside a trusted directory.
    pub fn create(path: &Path) -> io::Result<Self> {
        let key = Self(random()?);
        create_private(path, &key.0)?;
        Ok(key)
    }

    pub fn load(path: &Path) -> io::Result<Self> {
        let file = open_input(path)?;
        let metadata = file.metadata()?;
        // SAFETY: geteuid takes no arguments and has no preconditions.
        let uid = unsafe { libc::geteuid() };
        if metadata.uid() != uid || metadata.mode() & 0o077 != 0 {
            return Err(io::Error::new(
                ErrorKind::PermissionDenied,
                "key file must be accessible only to its owner",
            ));
        }
        Ok(Self(read_fixed(file)?))
    }

    pub fn seal(&self, profile_id: &str, field: &str, value: &str) -> io::Result<String> {
        self.seal_bytes(profile_id, field, value.as_bytes())
    }

    pub(crate) fn seal_bytes(&self, profile_id: &str, field: &str, value: &[u8]) -> io::Result<String> {
        let id = self.id();
        let nonce = random()?;
        let cipher = encrypt(&self.0, nonce, &aad(&id, profile_id, field), value)?;
        let text = format!("{PREFIX}{}:{field}:{}:{}", to_hex(&id), to_hex(&nonce), to_hex(&cipher));
        if !is_linux_sealed(&text) {
            return Err(io::Error::new(ErrorKind::InvalidInput, "invalid Linux secret field"));
        }
        Ok(text)
    }

    pub fn open(&self, profile_id: &str, field: &str, text: &str) -> io::Result<String> {
        self.open_with(profile_id, field, text, |plain| {
            std::str::from_utf8(plain)
                .map(str::to_owned)
                .map_err(|_| io::Error::new(ErrorKind::InvalidData, "invalid Linux secret envelope"))
        })
    }

    pub(crate) fn open_with<T>(
        &self,
        profile_id: &str,
        field: &str,
        text: &str,
        decode: impl FnOnce(&[u8]) -> io::Result<T>,
    ) -> io::Result<T> {
        let malformed = || io::Error::new(ErrorKind::InvalidData, "invalid Linux secret envelope");
        if !is_linux_sealed(text) {
            return Err(malformed());
        }
        let mut parts = text[PREFIX.len()..].split(':');
        let id = parts.next().ok_or_else(malformed)?;
        let stored_field = parts.next().ok_or_else(malformed)?;
        let nonce = parts.next().ok_or_else(malformed)?;
        let cipher = parts.next().ok_or_else(malformed)?;
        let key_id = self.id();
        if stored_field != field || !id.eq_ignore_ascii_case(&to_hex(&key_id)) {
            return Err(authentication_error());
        }
        let nonce = unhex(nonce)?.try_into().map_err(|_| malformed())?;
        let mut cipher = unhex(cipher)?;
        let result = decrypt(&self.0, nonce, &aad(&key_id, profile_id, field), &mut cipher).and_then(decode);
        zeroize(&mut cipher);
        result
    }

    pub fn seal_tagged(&self, profile_id: &str, field: &str, value: &str) -> io::Result<Value> {
        Ok(json!({"linux_v1": self.seal(profile_id, field, value)?}))
    }

    pub fn open_tagged(&self, profile_id: &str, field: &str, value: &Value) -> io::Result<String> {
        let text = linux_tagged_text(value).ok_or_else(|| io::Error::new(ErrorKind::InvalidData, "invalid tagged Linux secret"))?;
        self.open(profile_id, field, text)
    }

    pub fn export(&self, path: &Path, passphrase: &[u8]) -> io::Result<()> {
        if passphrase.is_empty() {
            return Err(io::Error::new(ErrorKind::InvalidInput, "key export requires a nonempty passphrase"));
        }
        let iterations = NonZeroU32::new(EXPORT_ITERATIONS).unwrap();
        let salt: [u8; SALT_LEN] = random()?;
        let nonce = random::<NONCE_LEN>()?;
        let wrapping = wrapping_key(passphrase, iterations, &salt);
        let mut record = Vec::with_capacity(WRAP_LEN);
        record.extend_from_slice(WRAP_MAGIC);
        record.extend_from_slice(&iterations.get().to_be_bytes());
        record.extend_from_slice(&salt);
        record.extend_from_slice(&nonce);
        let cipher = encrypt(&wrapping.0, nonce, &record, &self.0)?;
        record.extend_from_slice(&cipher);
        create_private(path, &record)
    }

    /// Import into a trusted key directory. An existing identical key is already imported.
    pub fn import(source: &Path, destination: &Path, passphrase: &[u8]) -> io::Result<Self> {
        let key = Self::unwrap(source, passphrase)?;
        match create_private(destination, &key.0) {
            Ok(()) => Ok(key),
            Err(error) if error.kind() == ErrorKind::AlreadyExists => {
                if keys_equal(&Self::load(destination)?.0, &key.0) {
                    Ok(key)
                } else {
                    Err(io::Error::new(ErrorKind::AlreadyExists, "a different key already exists"))
                }
            }
            Err(error) => Err(error),
        }
    }

    /// Whether `source` is a wrapped copy of this very key that `passphrase` opens.
    pub fn verify_export(&self, source: &Path, passphrase: &[u8]) -> io::Result<bool> {
        Ok(keys_equal(&Self::unwrap(source, passphrase)?.0, &self.0))
    }

    /// The key ID in hex, as every envelope sealed with this key names it.
    pub fn id_hex(&self) -> String {
        to_hex(&self.id())
    }

    fn unwrap(source: &Path, passphrase: &[u8]) -> io::Result<Self> {
        let mut record = read_fixed::<WRAP_LEN>(open_input(source)?)?;
        let (header, cipher) = record.split_at_mut(WRAP_HEADER_LEN);
        let Some(parameters) = header.strip_prefix(WRAP_MAGIC) else {
            return Err(io::Error::new(ErrorKind::InvalidData, "unknown wrapped key format"));
        };
        let (iteration_bytes, rest) = parameters.split_first_chunk::<4>().expect("checked header length");
        let iterations = check_iterations(u32::from_be_bytes(*iteration_bytes))?;
        let (salt, nonce) = rest.split_first_chunk::<SALT_LEN>().expect("checked header length");
        let nonce = nonce.try_into().expect("checked header length");
        let wrapping = wrapping_key(passphrase, iterations, salt);
        let result =
            decrypt(&wrapping.0, nonce, header, cipher).map(|bytes| Self(bytes.try_into().expect("fixed AES-GCM ciphertext length")));
        zeroize(&mut record);
        result
    }

    // Key IDs are the first 16 bytes of SHA-256 of the raw 32-byte key.
    fn id(&self) -> [u8; KEY_ID_LEN] {
        let hash = digest::digest(&digest::SHA256, &self.0);
        hash.as_ref()[..KEY_ID_LEN].try_into().expect("SHA-256 is 32 bytes")
    }
}

/// Serialize rotation under the caller's state lock in trusted key directories.
/// The caller stages re-encryption, then reads back every file and publishes it before returning
/// success from `read_back`. Both keys remain available if either callback fails.
/// Retrying with the same paths reuses the previously staged key.
pub fn rotate(
    old_path: &Path,
    new_path: &Path,
    reencrypt: impl FnOnce(&Key, &Key) -> io::Result<()>,
    read_back: impl FnOnce(&Key) -> io::Result<()>,
) -> io::Result<Key> {
    let old = Key::load(old_path)?;
    let old_dir = File::open(parent(old_path))?;
    let new = match Key::load(new_path) {
        Ok(key) => key,
        Err(error) if error.kind() == ErrorKind::NotFound => Key::create(new_path)?,
        Err(error) => return Err(error),
    };
    if keys_equal(&new.0, &old.0) {
        return Err(io::Error::new(ErrorKind::InvalidInput, "rotation requires a distinct key"));
    }
    File::open(parent(new_path))?.sync_all()?;
    reencrypt(&old, &new)?;
    read_back(&new)?;
    if let Some(old_name) = old_path.file_name() {
        super::fs::unlink_at(old_dir.as_fd(), old_name)?;
    } else {
        fs::remove_file(old_path)?;
    }
    old_dir.sync_all()?;
    Ok(new)
}

/// Call at program entry, before opening state or starting threads.
pub fn set_private_umask() {
    // SAFETY: 0077 is a valid process-wide mask.
    unsafe { libc::umask(0o077) };
}

/// Keep daemon secrets out of core collectors and deny unprivileged same-account
/// tracing and access to sensitive /proc entries. Do this before loading state.
#[cfg(any(feature = "headless", test))]
pub(crate) fn protect_daemon_memory() -> io::Result<()> {
    let zero: libc::c_ulong = 0;
    // SAFETY: PR_SET_DUMPABLE takes an integer flag, with no pointer arguments.
    if unsafe { libc::prctl(libc::PR_SET_DUMPABLE, zero, zero, zero, zero) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

pub fn refuse_root(program: &str) -> io::Result<()> {
    // SAFETY: geteuid takes no arguments and has no preconditions.
    check_uid(program, unsafe { libc::geteuid() })
}

fn check_uid(program: &str, uid: libc::uid_t) -> io::Result<()> {
    if uid == 0 {
        return Err(io::Error::new(
            ErrorKind::PermissionDenied,
            format!("{program} refuses to run as root"),
        ));
    }
    Ok(())
}

/// Change only the owner-write bit of an already-open file, then verify its mode.
pub fn set_owner_write(file: &File, writable: bool) -> io::Result<()> {
    let mode = file.metadata()?.mode() & 0o7777;
    let wanted = if writable { mode | 0o200 } else { mode & !0o200 };
    if mode != wanted {
        file.set_permissions(fs::Permissions::from_mode(wanted))?;
    }
    if file.metadata()?.mode() & 0o7777 != wanted {
        return Err(io::Error::other("filesystem did not preserve the requested file mode"));
    }
    Ok(())
}

fn parent(path: &Path) -> &Path {
    path.parent().filter(|dir| !dir.as_os_str().is_empty()).unwrap_or(Path::new("."))
}

fn create_private(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let name = path
        .file_name()
        .filter(|_| !path.as_os_str().as_encoded_bytes().ends_with(b"/"))
        .ok_or_else(|| io::Error::new(ErrorKind::InvalidInput, "expected a key filename"))?;
    let directory = File::open(parent(path))?;
    create_file(directory.as_fd(), name, bytes, 0o600)?;
    let file = open_regular(directory.as_fd(), Path::new(name))?;
    if file.metadata()?.mode() & 0o7777 != 0o600 {
        return Err(io::Error::new(ErrorKind::PermissionDenied, "filesystem did not set mode 0600"));
    }
    Ok(())
}

fn open_input(path: &Path) -> io::Result<File> {
    // Nonblocking so a FIFO posing as a key file cannot stall the regular-file check.
    OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK)
        .open(path)
}

fn read_fixed<const N: usize>(mut file: File) -> io::Result<[u8; N]> {
    let metadata = file.metadata()?;
    let wrong_length = || io::Error::new(ErrorKind::InvalidData, "invalid key file type or length");
    if !metadata.is_file() || metadata.len() != N as u64 {
        return Err(wrong_length());
    }
    let mut bytes = [0; N];
    file.read_exact(&mut bytes)?;
    if file.read(&mut [0])? != 0 {
        return Err(wrong_length());
    }
    Ok(bytes)
}

// AAD is four byte strings in order: the version "v1", raw key ID, UTF-8 profile ID and
// UTF-8 field. Each starts with its byte length as an unsigned big-endian 64-bit integer.
fn aad(key_id: &[u8; KEY_ID_LEN], profile_id: &str, field: &str) -> Vec<u8> {
    let mut encoded = Vec::new();
    for part in [b"v1".as_slice(), key_id, profile_id.as_bytes(), field.as_bytes()] {
        encoded.extend_from_slice(&(part.len() as u64).to_be_bytes());
        encoded.extend_from_slice(part);
    }
    encoded
}

fn random<const N: usize>() -> io::Result<[u8; N]> {
    rand::generate(&rand::SystemRandom::new())
        .map(rand::Random::expose)
        .map_err(|_| io::Error::other("system random generator failed"))
}

fn unhex(text: &str) -> io::Result<Vec<u8>> {
    let invalid = || io::Error::new(ErrorKind::InvalidData, "invalid hex in Linux secret envelope");
    let bytes = text.as_bytes();
    if !bytes.len().is_multiple_of(2) {
        return Err(invalid());
    }
    bytes
        .chunks_exact(2)
        .map(|pair| {
            let pair = std::str::from_utf8(pair).map_err(|_| invalid())?;
            u8::from_str_radix(pair, 16).map_err(|_| invalid())
        })
        .collect()
}

fn aead_key(key: &[u8; KEY_LEN]) -> aead::LessSafeKey {
    aead::LessSafeKey::new(aead::UnboundKey::new(&aead::AES_256_GCM, key).expect("AES-256 key length"))
}

fn encrypt(key: &[u8; KEY_LEN], nonce: [u8; NONCE_LEN], aad: &[u8], value: &[u8]) -> io::Result<Vec<u8>> {
    let mut buffer = value.to_vec();
    aead_key(key)
        .seal_in_place_append_tag(aead::Nonce::assume_unique_for_key(nonce), aead::Aad::from(aad), &mut buffer)
        .map_err(|_| io::Error::other("could not seal the Linux secret"))?;
    Ok(buffer)
}

fn decrypt<'a>(key: &[u8; KEY_LEN], nonce: [u8; NONCE_LEN], aad: &[u8], buffer: &'a mut [u8]) -> io::Result<&'a [u8]> {
    aead_key(key)
        .open_in_place(aead::Nonce::assume_unique_for_key(nonce), aead::Aad::from(aad), buffer)
        .map(|plain| &*plain)
        .map_err(|_| authentication_error())
}

fn authentication_error() -> io::Error {
    io::Error::new(ErrorKind::InvalidData, "could not authenticate the Linux secret or wrapped key")
}

fn check_iterations(count: u32) -> io::Result<NonZeroU32> {
    NonZeroU32::new(count)
        .filter(|n| n.get() <= MAX_WRAP_ITERATIONS)
        .ok_or_else(|| io::Error::new(ErrorKind::InvalidData, "invalid wrapped key iteration count"))
}

fn wrapping_key(passphrase: &[u8], iterations: NonZeroU32, salt: &[u8]) -> Key {
    let mut key = [0; KEY_LEN];
    pbkdf2::derive(pbkdf2::PBKDF2_HMAC_SHA256, iterations, salt, passphrase, &mut key);
    Key(key)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::os::unix::fs::{symlink, DirBuilderExt};
    use std::path::PathBuf;
    use std::process::Command;

    struct Scratch(PathBuf);

    impl Scratch {
        fn new() -> Self {
            let suffix = to_hex(&random::<16>().unwrap());
            let path = std::env::temp_dir().join(format!("ark-hub-sealer-{suffix}"));
            fs::DirBuilder::new().mode(0o700).create(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn envelopes_match_track_c_and_use_fresh_nonces() {
        let key = Key([0x31; KEY_LEN]);
        let (profile, field, plain) = ("profile:a", "rcon_password", "secret 🌿");
        let text = key.seal(profile, field, plain).unwrap();
        let again = key.seal(profile, field, plain).unwrap();
        assert!(is_linux_sealed(&text));
        assert_ne!(text.split(':').nth(5), again.split(':').nth(5));
        assert_eq!(key.open(profile, field, &text).unwrap(), plain);
        assert_eq!(key.open(profile, field, &key.seal(profile, field, "").unwrap()).unwrap(), "");
        assert!(key.seal(profile, "bad:field", plain).is_err());

        let tagged = key.seal_tagged(profile, field, plain).unwrap();
        assert!(linux_tagged_text(&tagged).is_some());
        assert_eq!(key.open_tagged(profile, field, &tagged).unwrap(), plain);
        assert!(key.open_tagged(profile, field, &json!({"linux_v1": text, "extra": 1})).is_err());
    }

    #[test]
    fn rejects_tampering_and_wrong_associated_data() {
        let key = Key([0x31; KEY_LEN]);
        let wrong_key = Key([0x32; KEY_LEN]);
        let (profile, field) = ("first", "rcon_password");
        let text = key.seal(profile, field, "secret").unwrap();
        assert!(key.open("second", field, &text).is_err());
        assert!(key.open(profile, "admin_password", &text).is_err());
        assert!(wrong_key.open(profile, field, &text).is_err());

        let relabeled = text.replacen(":rcon_password:", ":admin_password:", 1);
        assert!(key.open(profile, "admin_password", &relabeled).is_err());
        let wrong_id = text.replacen(&to_hex(&key.id()), &to_hex(&wrong_key.id()), 1);
        assert!(wrong_key.open(profile, field, &wrong_id).is_err());

        let cipher_start = text.rfind(':').unwrap() + 1;
        for index in [cipher_start, text.len() - 1] {
            let mut tampered = text.clone().into_bytes();
            tampered[index] = if tampered[index] == b'0' { b'1' } else { b'0' };
            let tampered = String::from_utf8(tampered).unwrap();
            assert!(is_linux_sealed(&tampered));
            assert!(key.open(profile, field, &tampered).is_err());
        }
    }

    #[test]
    fn key_files_are_private_exact_and_exclusive() {
        let scratch = Scratch::new();
        let path = scratch.0.join("key");
        let key = Key::create(&path).unwrap();
        assert_eq!(fs::metadata(&path).unwrap().mode() & 0o7777, 0o600);
        assert_eq!(Key::load(&path).unwrap().0, key.0);
        assert_eq!(Key::create(&path).err().unwrap().kind(), ErrorKind::AlreadyExists);
        assert_eq!(Key::load(&path).unwrap().0, key.0);
        let link = scratch.0.join("link");
        symlink(&path, &link).unwrap();
        assert!(Key::load(&link).is_err());
        assert!(Key::create(&link).is_err());

        for mode in [0o640, 0o620, 0o604, 0o602] {
            fs::set_permissions(&path, fs::Permissions::from_mode(mode)).unwrap();
            assert_eq!(Key::load(&path).err().unwrap().kind(), ErrorKind::PermissionDenied);
        }
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        for size in [31, 33] {
            fs::write(&path, vec![0; size]).unwrap();
            assert_eq!(Key::load(&path).err().unwrap().kind(), ErrorKind::InvalidData);
        }
    }

    #[test]
    fn key_creation_refuses_trailing_slash() {
        let scratch = Scratch::new();
        let path = scratch.0.join("key/");
        assert_eq!(Key::create(&path).err().unwrap().kind(), ErrorKind::InvalidInput);
        assert_eq!(fs::read_dir(&scratch.0).unwrap().count(), 0);
    }

    #[test]
    fn rotation_keeps_both_keys_after_failed_read_back() {
        let scratch = Scratch::new();
        let old = scratch.0.join("old");
        let new = scratch.0.join("new");
        let key = Key::create(&old).unwrap();
        let failed = rotate(&old, &new, |_, _| Ok(()), |_| Err(io::Error::other("read-back failed")));
        assert_eq!(failed.err().unwrap().to_string(), "read-back failed");
        assert_eq!(Key::load(&old).unwrap().0, key.0);
        assert_ne!(Key::load(&new).unwrap().0, key.0);
    }

    #[test]
    fn rotation_retry_reuses_the_staged_key_and_retires_the_old_key() {
        let scratch = Scratch::new();
        let old = scratch.0.join("old");
        let new = scratch.0.join("new");
        let key = Key::create(&old).unwrap();
        let failed = rotate(&old, &new, |_, _| Ok(()), |_| Err(io::Error::other("read-back failed")));
        assert_eq!(failed.err().unwrap().to_string(), "read-back failed");
        let staged = Key::load(&new).unwrap();
        let rotated = rotate(
            &old,
            &new,
            |old_key, new_key| {
                assert_eq!(old_key.0, key.0);
                assert_eq!(new_key.0, staged.0);
                Ok(())
            },
            |new_key| {
                assert!(old.exists());
                assert_eq!(new_key.0, staged.0);
                Ok(())
            },
        )
        .unwrap();
        assert!(!old.exists());
        assert_eq!(Key::load(&new).unwrap().0, rotated.0);
    }

    #[test]
    fn interrupted_key_write_leaves_no_final_file() {
        use std::os::unix::process::ExitStatusExt;

        const CHILD: &str = "ARK_HUB_SEALER_FILE_LIMIT_TEST_CHILD";
        if let Some(path) = std::env::var_os(CHILD) {
            let limit = libc::rlimit { rlim_cur: 0, rlim_max: 0 };
            // SAFETY: the child alone changes its signal disposition and file size limit.
            unsafe {
                assert_eq!(libc::setrlimit(libc::RLIMIT_CORE, &raw const limit), 0);
                assert_ne!(libc::signal(libc::SIGXFSZ, libc::SIG_DFL), libc::SIG_ERR);
                assert_eq!(libc::setrlimit(libc::RLIMIT_FSIZE, &raw const limit), 0);
            }
            let _ = Key::create(Path::new(&path));
            panic!("the write should have terminated the child");
        }
        let scratch = Scratch::new();
        let path = scratch.0.join("key");
        let run = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "linux::sealer::tests::interrupted_key_write_leaves_no_final_file"])
            .env(CHILD, &path)
            .output()
            .unwrap();
        assert_eq!(run.status.signal(), Some(libc::SIGXFSZ), "{run:?}");
        assert!(!path.exists());
    }

    #[test]
    fn rotation_retires_the_old_key_after_verified_read_back() {
        let scratch = Scratch::new();
        let old = scratch.0.join("old");
        let new = scratch.0.join("new");
        let key = Key::create(&old).unwrap();
        let text = key.seal("profile", "password", "old secret").unwrap();
        let staged = RefCell::new(String::new());
        let rotated = rotate(
            &old,
            &new,
            |old_key, new_key| {
                assert_eq!(Key::load(&new)?.0, new_key.0);
                let plain = old_key.open("profile", "password", &text)?;
                *staged.borrow_mut() = new_key.seal("profile", "password", &plain)?;
                Ok(())
            },
            |new_key| {
                assert!(old.is_file());
                assert_eq!(new_key.open("profile", "password", &staged.borrow())?, "old secret");
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(Key::load(&old).err().unwrap().kind(), ErrorKind::NotFound);
        assert_eq!(Key::load(&new).unwrap().0, rotated.0);
    }

    #[test]
    fn wrapped_export_round_trips_and_import_preserves_existing_keys() {
        let scratch = Scratch::new();
        let wrapped = scratch.0.join("wrapped");
        let destination = scratch.0.join("imported");
        let key = Key([0x31; KEY_LEN]);
        let passphrase = b"backup passphrase";
        key.export(&wrapped, passphrase).unwrap();
        let record = fs::read(&wrapped).unwrap();
        assert_eq!(&record[WRAP_MAGIC.len()..][..4], &600_000_u32.to_be_bytes());
        assert_eq!(fs::metadata(&wrapped).unwrap().mode() & 0o7777, 0o600);
        assert_eq!(
            Key::import(&wrapped, &destination, b"wrong").err().unwrap().kind(),
            ErrorKind::InvalidData
        );
        assert!(!destination.exists());
        assert_eq!(Key::import(&wrapped, &destination, passphrase).unwrap().0, key.0);
        assert_eq!(Key::import(&wrapped, &destination, passphrase).unwrap().0, key.0);
        assert_eq!(Key::load(&destination).unwrap().0, key.0);

        let other = scratch.0.join("other");
        let existing = Key::create(&other).unwrap();
        assert_eq!(
            Key::import(&wrapped, &other, passphrase).err().unwrap().kind(),
            ErrorKind::AlreadyExists
        );
        assert_eq!(Key::load(&other).unwrap().0, existing.0);

        let mut tampered = record;
        tampered[WRAP_MAGIC.len() + 3] ^= 1;
        fs::write(&wrapped, tampered).unwrap();
        assert_eq!(
            Key::import(&wrapped, &destination, passphrase).err().unwrap().kind(),
            ErrorKind::InvalidData
        );
    }

    #[test]
    fn export_refuses_an_empty_passphrase_without_creating_a_file() {
        let scratch = Scratch::new();
        let path = scratch.0.join("wrapped");
        let key = Key([0x31; KEY_LEN]);
        assert_eq!(key.export(&path, b"").unwrap_err().kind(), ErrorKind::InvalidInput);
        assert!(!path.exists());
    }

    #[test]
    fn owner_write_toggle_preserves_every_other_bit() {
        let scratch = Scratch::new();
        let path = scratch.0.join("file");
        let file = File::create(&path).unwrap();
        for (locked, writable) in [(0o400, 0o600), (0o451, 0o651)] {
            file.set_permissions(fs::Permissions::from_mode(locked)).unwrap();
            set_owner_write(&file, true).unwrap();
            assert_eq!(file.metadata().unwrap().mode() & 0o7777, writable);
            set_owner_write(&file, false).unwrap();
            assert_eq!(file.metadata().unwrap().mode() & 0o7777, locked);
        }
    }

    #[test]
    fn root_refusal_names_the_program() {
        let error = check_uid("game-run", 0).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::PermissionDenied);
        assert!(error.to_string().contains("game-run"));
        assert!(check_uid("hubd", 1000).is_ok());
        // SAFETY: geteuid takes no arguments and has no preconditions.
        assert_eq!(refuse_root("hubd").is_ok(), unsafe { libc::geteuid() } != 0);
    }

    #[test]
    fn private_umask() {
        // Isolate the process-wide change from the other tests.
        const CHILD: &str = "ARK_HUB_SEALER_UMASK_TEST_CHILD";
        if std::env::var_os(CHILD).is_some() {
            set_private_umask();
            protect_daemon_memory().unwrap();
            // SAFETY: PR_GET_DUMPABLE reads the calling process's flag and has no arguments.
            assert_eq!(unsafe { libc::prctl(libc::PR_GET_DUMPABLE) }, 0);
            let status = fs::read_to_string("/proc/self/status").unwrap();
            assert!(status.lines().any(|line| line.split_whitespace().eq(["Umask:", "0077"])));
            return;
        }
        let run = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "linux::sealer::tests::private_umask"])
            .env(CHILD, "1")
            .output()
            .unwrap();
        assert!(run.status.success(), "{}", String::from_utf8_lossy(&run.stdout));
    }
}
