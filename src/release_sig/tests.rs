use super::*;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};

use ring::rand::{SecureRandom, SystemRandom};
use ring::signature::{Ed25519KeyPair, KeyPair};

const VERSION: &str = "0.2.0";
const REVISION: &str = "a4c1a7377ba97b743140237c03efb3ceceea634b";
const LINUX: &str = "ark-server-hub-0.2.0-linux-x86_64-headless.tar.gz";
const WINDOWS: &str = "ark-server-hub-0.2.0.zip";

pub(crate) fn comment(version: &str) -> String {
    format!("ark-server-hub-release version:{version} revision:{REVISION}")
}

/// The file's line in SHA256SUMS.txt.
#[cfg_attr(not(feature = "desktop"), allow(dead_code))]
pub(crate) fn sums_line(path: &Path) -> String {
    let name = path.file_name().unwrap().to_str().unwrap();
    format!("{}  {name}\n", sha256_file(path).unwrap())
}

fn encode(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for chunk in bytes.chunks(3) {
        let n = chunk.iter().enumerate().fold(0u32, |n, (i, &b)| n | (u32::from(b) << (16 - 8 * i)));
        for i in 0..4 {
            out.push(if i <= chunk.len() {
                ALPHABET[((n >> (18 - 6 * i)) & 63) as usize] as char
            } else {
                '='
            });
        }
    }
    out
}

/// An ephemeral minisign key made with ring, signing the way `minisign -S -l` does.
pub(crate) struct Signer {
    pair: Ed25519KeyPair,
    pub(crate) key: ReleaseKey,
}

impl Signer {
    pub(crate) fn new(label: &str) -> Self {
        let random = SystemRandom::new();
        let pkcs8 = Ed25519KeyPair::generate_pkcs8(&random).unwrap();
        let pair = Ed25519KeyPair::from_pkcs8(pkcs8.as_ref()).unwrap();
        let mut id = [0; 8];
        random.fill(&mut id).unwrap();
        let key = ReleaseKey {
            label: label.to_string(),
            id,
            key: pair.public_key().as_ref().try_into().unwrap(),
            test: false,
        };
        Self { pair, key }
    }

    fn sign_with(&self, algorithm: &[u8; 2], data: &[u8], trusted: &str) -> String {
        let signature = self.pair.sign(data);
        let mut blob = algorithm.to_vec();
        blob.extend_from_slice(&self.key.id);
        blob.extend_from_slice(signature.as_ref());
        let mut signed = signature.as_ref().to_vec();
        signed.extend_from_slice(trusted.as_bytes());
        let global = self.pair.sign(&signed);
        format!(
            "untrusted comment: signature from minisign secret key\n{}\ntrusted comment: {trusted}\n{}\n",
            encode(&blob),
            encode(global.as_ref())
        )
    }

    pub(crate) fn sign(&self, data: &[u8], trusted: &str) -> String {
        self.sign_with(b"Ed", data, trusted)
    }
}

/// A release folder in the temp directory, removed when dropped.
struct Release {
    dir: PathBuf,
}

impl Release {
    /// The two archives, SHA256SUMS.txt listing them and its signature for `VERSION`.
    fn new(signer: &Signer) -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!(
            "arkhub-release-sig-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let release = Self { dir };
        release.write(LINUX, b"linux archive bytes\n");
        release.write(WINDOWS, b"windows zip bytes\n");
        let sums = release.sums_for(&[LINUX, WINDOWS]);
        release.write("SHA256SUMS.txt", sums.as_bytes());
        release.write("SHA256SUMS.txt.minisig", signer.sign(sums.as_bytes(), &comment(VERSION)).as_bytes());
        release
    }

    fn path(&self, name: &str) -> PathBuf {
        self.dir.join(name)
    }

    fn write(&self, name: &str, bytes: &[u8]) {
        std::fs::write(self.path(name), bytes).unwrap();
    }

    fn sums_for(&self, names: &[&str]) -> String {
        names
            .iter()
            .map(|name| format!("{}  {name}\n", sha256_file(&self.path(name)).unwrap()))
            .collect()
    }

    fn check(&self, archive: &str, keys: &[ReleaseKey], arch: &str) -> Result<Verified, String> {
        verify(
            &self.path(archive),
            &self.path("SHA256SUMS.txt"),
            &self.path("SHA256SUMS.txt.minisig"),
            keys,
            arch,
        )
    }

    /// Replaces SHA256SUMS.txt with `sums`, signed by `signer` for `version`.
    fn resign(&self, signer: &Signer, sums: &str, version: &str) {
        self.write("SHA256SUMS.txt", sums.as_bytes());
        self.write("SHA256SUMS.txt.minisig", signer.sign(sums.as_bytes(), &comment(version)).as_bytes());
    }
}

impl Drop for Release {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn refused(result: Result<Verified, String>) -> String {
    match result {
        Ok(verified) => panic!("accepted: {verified}"),
        Err(error) => {
            assert!(!error.contains('\n'), "one line: {error:?}");
            error
        }
    }
}

#[test]
fn a_signed_listed_archive_for_this_machine_verifies() {
    let signer = Signer::new("Unit test key");
    let release = Release::new(&signer);
    let verified = release.check(LINUX, std::slice::from_ref(&signer.key), "x86_64").unwrap();
    assert_eq!(
        verified.to_string(),
        format!(
            "Verified {LINUX}: version {VERSION}, revision {REVISION}, signed by Unit test key {}",
            signer.key.id_text()
        )
    );
}

#[test]
fn a_key_id_collision_does_not_hide_the_correct_signer() {
    let signer = Signer::new("release");
    let release = Release::new(&signer);
    let mut other = Signer::new("other").key;
    other.id = signer.key.id;
    let verified = release.check(WINDOWS, &[other, signer.key], "x86_64").unwrap();
    assert!(verified.key.starts_with("release "));
    assert!(!verified.test);
}

#[test]
fn malformed_signed_comments_are_not_echoed() {
    let error = signed_release("invalid\rcomment\x1b").unwrap_err();
    assert_eq!(error, "The signed comment is not an Ark Server Hub release");
}

#[test]
fn binary_checksum_lines_preserve_repeated_spaces_in_names() {
    let name = "file  with  spaces";
    let hash = "af".repeat(32);
    let sums = format!("{hash} *{name}\r\n");
    let path = Path::new("SHA256SUMS.txt");
    assert_eq!(listed_digest(sums.as_bytes(), name, path).unwrap(), hash);
    assert!(listed_digest(sums.as_bytes(), "file with spaces", path).is_err());
    let duplicated = format!("{sums}{hash}  {name}\n");
    assert!(listed_digest(duplicated.as_bytes(), name, path)
        .unwrap_err()
        .contains("more than once"));
}

#[test]
fn a_missing_signature_or_checksum_file_is_refused() {
    let signer = Signer::new("k");
    let release = Release::new(&signer);
    let keys = [signer.key.clone()];
    std::fs::remove_file(release.path("SHA256SUMS.txt.minisig")).unwrap();
    assert!(refused(release.check(LINUX, &keys, "x86_64")).contains("SHA256SUMS.txt.minisig"));
    let release = Release::new(&signer);
    std::fs::remove_file(release.path("SHA256SUMS.txt")).unwrap();
    assert!(refused(release.check(LINUX, &keys, "x86_64")).starts_with("Cannot read"));
    let release = Release::new(&signer);
    std::fs::remove_file(release.path(LINUX)).unwrap();
    assert!(refused(release.check(LINUX, &keys, "x86_64")).starts_with("Cannot read"));
}

#[test]
fn a_truncated_or_corrupt_archive_is_refused() {
    let signer = Signer::new("k");
    let keys = [signer.key.clone()];
    for bytes in [&b"linux archive"[..], b"linux archive bytEs\n", b""] {
        let release = Release::new(&signer);
        release.write(LINUX, bytes);
        let error = refused(release.check(LINUX, &keys, "x86_64"));
        assert!(error.contains("incomplete or corrupt"), "{error}");
    }
}

#[test]
fn an_archive_listed_never_or_twice_is_refused() {
    let signer = Signer::new("k");
    let keys = [signer.key.clone()];
    let release = Release::new(&signer);
    release.resign(&signer, &release.sums_for(&[WINDOWS]), VERSION);
    assert!(refused(release.check(LINUX, &keys, "x86_64")).contains("is not listed in SHA256SUMS.txt"));
    release.resign(&signer, &release.sums_for(&[LINUX, LINUX, WINDOWS]), VERSION);
    assert!(refused(release.check(LINUX, &keys, "x86_64")).contains("listed more than once"));
    // A name inside another line's name is not a listing of it.
    let decoy = format!("{}  x{LINUX}\n", sha256_file(&release.path(LINUX)).unwrap());
    release.resign(&signer, &decoy, VERSION);
    assert!(refused(release.check(LINUX, &keys, "x86_64")).contains("is not listed"));
}

#[test]
fn a_prehashed_signature_is_refused_by_name() {
    let signer = Signer::new("k");
    let release = Release::new(&signer);
    let sums = std::fs::read(release.path("SHA256SUMS.txt")).unwrap();
    release.write(
        "SHA256SUMS.txt.minisig",
        signer.sign_with(b"ED", &sums, &comment(VERSION)).as_bytes(),
    );
    let error = refused(release.check(LINUX, std::slice::from_ref(&signer.key), "x86_64"));
    assert!(error.contains("prehashed (ED)") && error.contains("minisign -S -l"), "{error}");
}

#[test]
fn a_signature_by_a_key_not_trusted_is_refused() {
    let signer = Signer::new("signer");
    let other = Signer::new("other");
    let release = Release::new(&signer);
    let error = refused(release.check(LINUX, std::slice::from_ref(&other.key), "x86_64"));
    assert!(error.contains(&signer.key.id_text()) && error.contains("does not trust"), "{error}");
    // The right key id with another key's bytes fails the signature itself.
    let forged = ReleaseKey {
        id: signer.key.id,
        ..other.key.clone()
    };
    assert!(refused(release.check(LINUX, &[forged], "x86_64")).contains("does not match its signature"));
    // The embedded keys do not vouch for a release this test signed.
    assert!(refused(release.check(LINUX, &embedded_keys(), "x86_64")).contains("does not trust"));
}

#[test]
fn a_changed_trusted_comment_is_refused() {
    let signer = Signer::new("k");
    let release = Release::new(&signer);
    let text = std::fs::read_to_string(release.path("SHA256SUMS.txt.minisig")).unwrap();
    let changed = text.replace(&format!("version:{VERSION}"), "version:0.2.1");
    assert_ne!(changed, text);
    release.write("SHA256SUMS.txt.minisig", changed.as_bytes());
    let error = refused(release.check(LINUX, std::slice::from_ref(&signer.key), "x86_64"));
    assert!(error.contains("trusted comment") && error.contains("changed"), "{error}");
}

#[test]
fn a_changed_checksum_list_is_refused() {
    let signer = Signer::new("k");
    let release = Release::new(&signer);
    let sums = std::fs::read_to_string(release.path("SHA256SUMS.txt")).unwrap();
    // Swap in a digest for different bytes, as an attacker replacing the archive would need to.
    release.write(LINUX, b"evil\n");
    let evil = release.sums_for(&[LINUX]);
    let tampered = sums.replace(&sums[..64], &evil[..64]);
    release.write("SHA256SUMS.txt", tampered.as_bytes());
    let error = refused(release.check(LINUX, std::slice::from_ref(&signer.key), "x86_64"));
    assert_eq!(error, "SHA256SUMS.txt does not match its signature");
}

#[test]
fn an_older_signed_checksum_list_cannot_be_replayed() {
    let signer = Signer::new("k");
    let release = Release::new(&signer);
    // A genuinely signed 0.1.9 list that happens to carry this archive's digest under the 0.2.0 name.
    release.resign(&signer, &release.sums_for(&[LINUX, WINDOWS]), "0.1.9");
    let error = refused(release.check(LINUX, std::slice::from_ref(&signer.key), "x86_64"));
    assert_eq!(error, "Stale signature: SHA256SUMS.txt is signed for version 0.1.9, not 0.2.0");
    // A comment that is not a release comment at all is refused too.
    let sums = std::fs::read(release.path("SHA256SUMS.txt")).unwrap();
    for bad in [
        "timestamp:1 file:SHA256SUMS.txt".to_string(),
        format!("ark-server-hub-release version:{VERSION}"),
        format!("ark-server-hub-release version:{VERSION} revision:{}", REVISION.to_uppercase()),
        format!("ark-server-hub-release version:{VERSION} revision:{REVISION} extra"),
    ] {
        release.write("SHA256SUMS.txt.minisig", signer.sign(&sums, &bad).as_bytes());
        let error = refused(release.check(LINUX, std::slice::from_ref(&signer.key), "x86_64"));
        assert!(error.starts_with("The signed comment is not an Ark Server Hub release"), "{error}");
    }
}

#[test]
fn a_linux_archive_for_another_architecture_is_refused() {
    let signer = Signer::new("k");
    let release = Release::new(&signer);
    let error = refused(release.check(LINUX, std::slice::from_ref(&signer.key), "aarch64"));
    assert_eq!(error, format!("{LINUX} is for x86_64, but this machine is aarch64"));
}

#[test]
fn a_windows_zip_has_no_architecture_to_check() {
    let signer = Signer::new("k");
    let release = Release::new(&signer);
    for arch in ["x86_64", "aarch64"] {
        let verified = release.check(WINDOWS, std::slice::from_ref(&signer.key), arch).unwrap();
        assert_eq!((verified.name.as_str(), verified.version.as_str()), (WINDOWS, VERSION));
    }
}

#[test]
fn only_release_archive_names_carry_a_version() {
    assert_eq!(name_parts(WINDOWS), Some(("0.2.0", None)));
    assert_eq!(name_parts("ark-server-hub-0.2.0-source.zip"), Some(("0.2.0", None)));
    assert_eq!(name_parts(LINUX), Some(("0.2.0", Some("x86_64"))));
    assert_eq!(
        name_parts("ark-server-hub-0.3.0-beta.1-linux-aarch64-desktop.tar.gz"),
        Some(("0.3.0-beta.1", Some("aarch64")))
    );
    for name in [
        "release-manifest.json",
        "SHA256SUMS.txt",
        "ark-server-hub-0.2.0-linux-x86_64-server.tar.gz",
        "ark-server-hub-0.2.0-x86_64-headless.tar.gz",
        "ark-server-hub-0.2.0-linux-x86_64-headless.zip",
        "other-0.2.0.zip",
        "ark-server-hub-.zip",
        "ark-server-hub-0..0.zip",
        "ark-server-hub-0.1.0-.zip",
        "ark-server-hub-0.1.0 .zip",
    ] {
        assert_eq!(name_parts(name), None, "{name}");
    }
}

#[test]
fn base64_decodes_strictly() {
    for bytes in [
        &b""[..],
        b"f",
        b"fo",
        b"foo",
        b"foob",
        b"fooba",
        b"foobar",
        &[0xff, 0xfe, 0x00, 0x80],
    ] {
        if !bytes.is_empty() {
            assert_eq!(base64(&encode(bytes)).as_deref(), Some(bytes));
        }
    }
    for bad in ["", "Zg", "Zg=", "Zg===", "Zh==", "Zm9=v", "Zm 9v", "Zm9v\n", "Zm9-"] {
        assert_eq!(base64(bad), None, "{bad:?}");
    }
}

#[test]
fn the_embedded_keys_are_distinct_production_keys() {
    let keys = embedded_keys();
    assert_eq!(keys.len(), 2);
    assert_eq!(keys[0].id_text(), "2810A0F6C2F04127");
    assert_eq!(keys[1].id_text(), "4574C3D5452512FB");
    assert_ne!(keys[0].key, keys[1].key);
    assert!(keys.iter().all(|key| !key.test));
}

/// tests/fixtures/release was signed by `python3 -I tools/minisign_lite.py sign <TEST secret key>
/// SHA256SUMS.txt --trusted-comment "ark-server-hub-release version:0.2.0 revision:a4c1a73..."`, so this also
/// checks that what minisign_lite writes verifies here.
#[test]
fn the_committed_fixture_only_verifies_with_an_explicit_test_key() {
    let folder = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/release");
    let sums = folder.join("SHA256SUMS.txt");
    let signature = folder.join("SHA256SUMS.txt.minisig");
    for name in [LINUX, WINDOWS] {
        assert!(refused(verify(&folder.join(name), &sums, &signature, &embedded_keys(), "x86_64")).contains("does not trust"));
    }
    let text = include_str!("../../packaging/release-keys/ark-server-hub-TEST-ONLY.pub");
    let mut fixture = ReleaseKey::parse("TEST KEY (throwaway, not for public release)", text).unwrap();
    fixture.test = true;
    let keys = [fixture];
    let verified = verify(&folder.join(LINUX), &sums, &signature, &keys, "x86_64").unwrap();
    assert!(verified.test);
    assert_eq!(
        verified.to_string(),
        format!(
            "Verified {LINUX}: version 0.2.0, revision {REVISION}, signed by TEST KEY (throwaway, not for public release) 5BCE3D25CD7BE2CE"
        )
    );
    assert!(verify(&folder.join(WINDOWS), &sums, &signature, &keys, "aarch64").is_ok());
    assert!(verify(&folder.join(LINUX), &sums, &signature, &keys, "aarch64").is_err());
}
