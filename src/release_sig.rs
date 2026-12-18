//! `ark-server-hubctl verify`: checks a downloaded release archive against the release's SHA256SUMS.txt and
//! that file's minisign signature, before anything installs it (LINUX_RELEASE_PLAN.md, "Install the bytes
//! that passed"). Only legacy minisign signatures are accepted (Ed25519 over the file's own bytes, algorithm
//! "Ed"), so ring checks them without another hash library. The trusted comment names the version, so an
//! older signed SHA256SUMS.txt can't be replayed beside a newer archive name.

use std::fmt;
use std::fs::File;
use std::io::Read;
use std::path::Path;

use ring::digest::{Context, SHA256};
use ring::signature::{UnparsedPublicKey, ED25519};

/// What every release's trusted comment starts with, before `version:<v> revision:<40 hex>`.
const COMMENT_PREFIX: &str = "ark-server-hub-release ";
const NAME_PREFIX: &str = "ark-server-hub-";
/// Far above any real signature or checksum list, so a wrong file can't fill memory.
const MAX_SIGNATURE: u64 = 64 * 1024;
const MAX_SUMS: u64 = 1024 * 1024;

// Trust is compiled into both the CLI and desktop. Never import keys from the download or settings.
const EMBEDDED_KEYS: &[(&str, &str)] = &[
    (
        "Ark Server Hub release",
        include_str!("../packaging/release-keys/ark-server-hub-release.pub"),
    ),
    (
        "Ark Server Hub backup",
        include_str!("../packaging/release-keys/ark-server-hub-backup.pub"),
    ),
];

/// A minisign Ed25519 public key that may sign releases.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReleaseKey {
    /// How the success line names the key.
    pub label: String,
    id: [u8; 8],
    key: [u8; 32],
    /// A throwaway key whose secret is not kept offline, so nothing it signed is installed automatically.
    pub test: bool,
}

impl ReleaseKey {
    /// Reads a minisign public key file: an `untrusted comment:` line, then base64 of `Ed`, key id, key.
    pub fn parse(label: &str, text: &str) -> Result<Self, String> {
        let mut lines = text.lines().map(str::trim).filter(|line| !line.is_empty());
        let blob = match (lines.next(), lines.next(), lines.next()) {
            (Some(comment), Some(line), None) if comment.starts_with("untrusted comment:") => base64(line),
            _ => None,
        };
        match blob.as_deref() {
            Some([b'E', b'd', rest @ ..]) if rest.len() == 40 => Ok(Self {
                label: label.to_string(),
                id: rest[..8].try_into().map_err(|_| "bad key id")?,
                key: rest[8..].try_into().map_err(|_| "bad key")?,
                test: false,
            }),
            _ => Err(format!("{label} is not a minisign Ed25519 public key")),
        }
    }

    /// The key id as minisign prints it.
    pub fn id_text(&self) -> String {
        key_id_text(&self.id)
    }
}

/// The keys this build trusts to sign releases.
pub fn embedded_keys() -> Vec<ReleaseKey> {
    EMBEDDED_KEYS
        .iter()
        .map(|(label, text)| ReleaseKey::parse(label, text))
        .collect::<Result<_, _>>()
        .unwrap_or_else(|error| panic!("an embedded release key is broken: {error}"))
}

/// A release archive that passed every check.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Verified {
    pub name: String,
    pub version: String,
    pub revision: String,
    /// The label of the key that signed SHA256SUMS.txt.
    pub key: String,
    /// True only if the caller explicitly trusted a throwaway test key.
    pub test: bool,
}

impl fmt::Display for Verified {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "Verified {}: version {}, revision {}, signed by {}",
            self.name, self.version, self.revision, self.key
        )
    }
}

/// Checks `archive` against `sums` and its minisign `signature`, signed by one of `keys`. `arch` is this
/// machine's architecture (`std::env::consts::ARCH`); a `-linux-<arch>-` archive for another one is refused.
/// The error is one plain line.
pub fn verify(archive: &Path, sums: &Path, signature: &Path, keys: &[ReleaseKey], arch: &str) -> Result<Verified, String> {
    let name = archive
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| format!("{} is not an archive file name", archive.display()))?;
    let signature_text = read_limited(signature, MAX_SIGNATURE)?;
    let sums_bytes = read_limited(sums, MAX_SUMS)?;
    let signature_text = String::from_utf8(signature_text).map_err(|_| format!("{} is not a minisign signature", signature.display()))?;
    let (key, comment) = check_signature(&signature_text, &sums_bytes, keys, signature, sums)?;
    let (version, revision) = signed_release(&comment)?;
    let (name_version, name_arch) = name_parts(name).ok_or_else(|| format!("{name} is not an Ark Server Hub release archive name"))?;
    if name_version != version {
        return Err(format!(
            "Stale signature: {} is signed for version {version}, not {name_version}",
            file_label(sums)
        ));
    }
    let expected = listed_digest(&sums_bytes, name, sums)?;
    let actual = sha256_file(archive)?;
    if actual != expected {
        return Err(format!(
            "{name} does not match {}: the download is incomplete or corrupt",
            file_label(sums)
        ));
    }
    if let Some(name_arch) = name_arch.filter(|name_arch| *name_arch != arch) {
        return Err(format!("{name} is for {name_arch}, but this machine is {arch}"));
    }
    Ok(Verified {
        name: name.to_string(),
        version: version.to_string(),
        revision: revision.to_string(),
        key: format!("{} {}", key.label, key.id_text()),
        test: key.test,
    })
}

fn file_label(path: &Path) -> String {
    path.file_name()
        .map_or_else(|| path.display().to_string(), |name| name.to_string_lossy().into_owned())
}

fn read_limited(path: &Path, limit: u64) -> Result<Vec<u8>, String> {
    let file = File::open(path).map_err(|error| format!("Cannot read {}: {error}", path.display()))?;
    let mut bytes = Vec::new();
    file.take(limit + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| format!("Cannot read {}: {error}", path.display()))?;
    if bytes.len() as u64 > limit {
        return Err(format!("{} is too large", path.display()));
    }
    Ok(bytes)
}

/// The signing key and the trusted comment, once both signatures in `text` check out over `data`.
fn check_signature<'k>(
    text: &str,
    data: &[u8],
    keys: &'k [ReleaseKey],
    signature: &Path,
    sums: &Path,
) -> Result<(&'k ReleaseKey, String), String> {
    let not_minisign = || format!("{} is not a minisign signature", signature.display());
    let lines: Vec<&str> = text.split('\n').map(|line| line.strip_suffix('\r').unwrap_or(line)).collect();
    let [untrusted, blob, trusted, global, rest @ ..] = lines.as_slice() else {
        return Err(not_minisign());
    };
    if !untrusted.starts_with("untrusted comment:") || rest.iter().any(|line| !line.trim().is_empty()) {
        return Err(not_minisign());
    }
    let comment = trusted.strip_prefix("trusted comment: ").ok_or_else(not_minisign)?;
    let blob = base64(blob.trim()).ok_or_else(not_minisign)?;
    let global = base64(global.trim()).filter(|g| g.len() == 64).ok_or_else(not_minisign)?;
    let (id, sig) = match blob.as_slice() {
        [b'E', b'D', ..] => {
            return Err(format!(
                "{} is a prehashed (ED) minisign signature; only legacy signatures (minisign -S -l) are accepted",
                file_label(signature)
            ))
        }
        [b'E', b'd', rest @ ..] if rest.len() == 72 => rest.split_at(8),
        _ => return Err(not_minisign()),
    };
    // An id only selects candidates. The same trusted public key must authenticate
    // both the checksum list and its release comment.
    let mut signed_comment = sig.to_vec();
    signed_comment.extend_from_slice(comment.as_bytes());
    let mut known_id = false;
    let mut signed_data = false;
    for key in keys.iter().filter(|key| key.id == id) {
        known_id = true;
        let public = UnparsedPublicKey::new(&ED25519, key.key);
        if public.verify(data, sig).is_ok() {
            signed_data = true;
            if public.verify(&signed_comment, &global).is_ok() {
                return Ok((key, comment.to_string()));
            }
        }
    }
    if !known_id {
        Err(format!(
            "{} is signed by key {}, which this program does not trust",
            file_label(sums),
            key_id_text(id)
        ))
    } else if !signed_data {
        Err(format!("{} does not match its signature", file_label(sums)))
    } else {
        Err(format!(
            "The trusted comment in {} was changed after signing",
            file_label(signature)
        ))
    }
}

/// The version and revision from `ark-server-hub-release version:<v> revision:<40 hex>`.
fn signed_release(comment: &str) -> Result<(&str, &str), String> {
    let refuse = || "The signed comment is not an Ark Server Hub release".to_string();
    let rest = comment.strip_prefix(COMMENT_PREFIX).ok_or_else(refuse)?;
    let mut words = rest.split(' ');
    let (Some(version), Some(revision), None) = (
        words.next().and_then(|w| w.strip_prefix("version:")),
        words.next().and_then(|w| w.strip_prefix("revision:")),
        words.next(),
    ) else {
        return Err(refuse());
    };
    let hex40 = revision.len() == 40 && revision.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
    if !valid_version(version) || !hex40 {
        return Err(refuse());
    }
    Ok((version, revision))
}

fn valid_version(version: &str) -> bool {
    // Use the same semantic version grammar as the updater, without tag prefixes or whitespace.
    version.starts_with(|c: char| c.is_ascii_digit()) && version.trim_end() == version && crate::appupdate::newer(version, "0.0.0-0")
}

/// The version an archive's file name names, and its architecture for a Linux archive:
/// `ark-server-hub-<v>.zip`, `ark-server-hub-<v>-source.zip`, `ark-server-hub-<v>-linux-<arch>-<role>.tar.gz`.
fn name_parts(name: &str) -> Option<(&str, Option<&str>)> {
    let rest = name.strip_prefix(NAME_PREFIX)?;
    let (version, arch) = if let Some(rest) = rest.strip_suffix(".tar.gz") {
        let rest = rest.strip_suffix("-headless").or_else(|| rest.strip_suffix("-desktop"))?;
        let (rest, arch) = rest.rsplit_once('-')?;
        if arch.is_empty() || !arch.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') {
            return None;
        }
        (rest.strip_suffix("-linux")?, Some(arch))
    } else {
        let rest = rest.strip_suffix(".zip")?;
        (rest.strip_suffix("-source").unwrap_or(rest), None)
    };
    valid_version(version).then_some((version, arch))
}

/// The lowercase SHA-256 SHA256SUMS.txt lists for `name`, which must appear exactly once.
fn listed_digest(sums: &[u8], name: &str, path: &Path) -> Result<String, String> {
    let label = file_label(path);
    let text = std::str::from_utf8(sums).map_err(|_| format!("{label} is not a checksum list"))?;
    let mut found = Vec::new();
    for line in text.lines().filter(|line| !line.trim().is_empty()) {
        // The mode marker immediately follows the digest. Spaces in the name are literal.
        let parsed = line.split_once(' ').and_then(|(hex, rest)| {
            let name = rest.strip_prefix([' ', '*'])?;
            (hex.len() == 64 && hex.bytes().all(|b| b.is_ascii_hexdigit())).then_some((hex, name))
        });
        let Some((hex, listed)) = parsed else {
            return Err(format!("{label} has a line that is not \"<sha256>  <name>\""));
        };
        if listed == name {
            found.push(hex.to_ascii_lowercase());
        }
    }
    match found.as_slice() {
        [one] => Ok(one.clone()),
        [] => Err(format!("{name} is not listed in {label}")),
        _ => Err(format!("{name} is listed more than once in {label}")),
    }
}

/// The file's SHA-256 as lowercase hex.
pub(crate) fn sha256_file(path: &Path) -> Result<String, String> {
    let file = File::open(path).map_err(|error| format!("Cannot read {}: {error}", path.display()))?;
    copy_sha256(file, std::io::sink())
        .map(|(_, digest)| digest)
        .map_err(|error| format!("Cannot read {}: {error}", path.display()))
}

/// Hash the bytes as they leave a trusted source, before reopening the destination.
pub(crate) fn copy_sha256(mut source: impl Read, mut out: impl std::io::Write) -> std::io::Result<(u64, String)> {
    let mut context = Context::new(&SHA256);
    let mut copied = 0;
    let mut buffer = vec![0; 64 * 1024];
    loop {
        let read = match source.read(&mut buffer) {
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            result => result?,
        };
        if read == 0 {
            break;
        }
        out.write_all(&buffer[..read])?;
        copied += read as u64;
        context.update(&buffer[..read]);
    }
    Ok((copied, hex(context.finish().as_ref())))
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Minisign prints a key id as the little-endian number in upper-case hex.
fn key_id_text(id: &[u8]) -> String {
    id.iter().rev().map(|b| format!("{b:02X}")).collect()
}

/// Standard base64 with `=` padding, strictly: no spaces, no missing padding, no stray bits.
fn base64(text: &str) -> Option<Vec<u8>> {
    let bytes = text.as_bytes();
    if bytes.is_empty() || !bytes.len().is_multiple_of(4) {
        return None;
    }
    let pad = bytes.iter().rev().take_while(|&&b| b == b'=').count();
    if pad > 2 {
        return None;
    }
    let value = |b: u8| -> Option<u32> {
        Some(match b {
            b'A'..=b'Z' => b - b'A',
            b'a'..=b'z' => b - b'a' + 26,
            b'0'..=b'9' => b - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => return None,
        } as u32)
    };
    let body = &bytes[..bytes.len() - pad];
    let mut out = Vec::with_capacity(bytes.len() / 4 * 3);
    for chunk in body.chunks(4) {
        let mut n = 0u32;
        for (i, &b) in chunk.iter().enumerate() {
            n |= value(b)? << (18 - 6 * i);
        }
        let take = chunk.len() - 1;
        // A short last chunk's unused low bits must be zero, so each text has one decoding.
        if take < 3 && (n & ((1 << (8 * (3 - take))) - 1)) != 0 {
            return None;
        }
        out.extend_from_slice(&n.to_be_bytes()[1..=take]);
    }
    Some(out)
}

#[cfg(test)]
pub(crate) mod tests;
