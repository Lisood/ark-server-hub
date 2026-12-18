//! Persistent root markers and per-job mount validation.

use std::ffi::OsString;
use std::fs;
use std::io::{self, Read};
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};

use serde::{Deserialize, Serialize};
use std::os::unix::ffi::OsStringExt;
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::path::{Path, PathBuf};

use super::fs::{create_file, identity, open_configured_root, open_regular, random_id, FileIdentity};

const MARKER: &str = ".arkhub-root-id";
const UUID_DIR: &str = "/dev/disk/by-uuid";

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RootIdentity {
    pub marker_id: [u8; 16],
    pub filesystem_uuid: String,
    pub mount_source: PathBuf,
}

fn unavailable(reason: impl std::fmt::Display) -> io::Error {
    io::Error::new(io::ErrorKind::NotFound, format!("root not available: {reason}"))
}

fn decode_mount_source(bytes: &[u8]) -> io::Result<PathBuf> {
    let mut parts = bytes.split(|&byte| byte == b'\\');
    let mut source = parts.next().unwrap_or_default().to_vec();
    for part in parts {
        let byte = match part.get(..3) {
            Some(b"040") => b' ',
            Some(b"011") => b'\t',
            Some(b"012") => b'\n',
            Some(b"134") => b'\\',
            _ => return Err(io::Error::other("invalid mount source escape")),
        };
        source.push(byte);
        source.extend_from_slice(&part[3..]);
    }
    Ok(OsString::from_vec(source).into())
}

fn mount_source(mountinfo: &[u8], mount_id: u64) -> io::Result<(&[u8], PathBuf)> {
    let id = mount_id.to_string();
    for line in mountinfo.split(|&byte| byte == b'\n') {
        let mut fields = line.split(|&byte| byte == b' ');
        if fields.next() == Some(id.as_bytes()) {
            // Optional fields may change their count, so scan up to the delimiter.
            let mut fields = fields.skip(5).skip_while(|field| *field != b"-");
            if let (Some(_), Some(fs_type), Some(source)) = (fields.next(), fields.next(), fields.next()) {
                return Ok((fs_type, decode_mount_source(source)?));
            }
        }
    }
    Err(io::Error::other("mount missing from /proc/self/mountinfo"))
}

fn uuid_for_device(device: u64, by_uuid: &Path) -> io::Result<String> {
    let mut uuid = None;
    for entry in fs::read_dir(by_uuid)? {
        let entry = entry?;
        if !entry.file_type()?.is_symlink() {
            continue;
        }
        let metadata = match fs::metadata(entry.path()) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        };
        if metadata.file_type().is_block_device() && metadata.rdev() == device {
            let name = entry
                .file_name()
                .into_string()
                .map_err(|_| io::Error::other("invalid filesystem UUID"))?;
            if uuid.replace(name).is_some() {
                return Err(io::Error::other("ambiguous filesystem UUID"));
            }
        }
    }
    uuid.ok_or_else(|| io::Error::other("no filesystem UUID for the mounted device"))
}

#[cfg(test)]
thread_local! {
    /// Tests on a filesystem without a UUID (overlay, tmpfs) stand in a UUID made from the device number.
    pub(crate) static TEST_UUIDS: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

fn filesystem(root: FileIdentity) -> io::Result<(String, PathBuf)> {
    #[cfg(test)]
    if TEST_UUIDS.get() {
        let mountinfo = fs::read("/proc/self/mountinfo")?;
        return Ok((format!("test-{:x}", root.device), mount_source(&mountinfo, root.mount_id)?.1));
    }
    // Match the kernel mount ID to mountinfo, then read the udev filesystem UUID via its
    // block-device number. This gives the full UUID across reboots. btrfs exposes an anonymous
    // st_dev for each subvolume, so use the mount's backing block-device source in that case.
    let mountinfo = fs::read("/proc/self/mountinfo")?;
    let (fs_type, source) = mount_source(&mountinfo, root.mount_id)?;
    let device = if fs_type == b"btrfs" {
        let metadata = fs::metadata(&source)?;
        if !metadata.file_type().is_block_device() {
            return Err(io::Error::other("btrfs mount source is not a block device"));
        }
        metadata.rdev()
    } else {
        root.device
    };
    Ok((uuid_for_device(device, Path::new(UUID_DIR))?, source))
}

fn create_marker(dir: BorrowedFd<'_>) -> io::Result<[u8; 16]> {
    let id = random_id()?;
    create_file(dir, MARKER.as_ref(), &id, 0o600)?;
    Ok(id)
}

fn verify_marker(dir: BorrowedFd<'_>, root: FileIdentity, expected: [u8; 16]) -> io::Result<()> {
    let mut marker = open_regular(dir, Path::new(MARKER))?;
    if !root.same_mount(identity(marker.as_fd())?) {
        return Err(io::Error::other("marker crosses a mount boundary"));
    }
    let mut id = [0; 16];
    marker.read_exact(&mut id)?;
    if id != expected || marker.read(&mut [0])? != 0 {
        return Err(io::Error::other("marker ID changed"));
    }
    Ok(())
}

/// Explicitly register a new root. Refuses to overwrite an existing marker.
pub fn register(dir: BorrowedFd<'_>) -> io::Result<RootIdentity> {
    let (filesystem_uuid, mount_source) = identity(dir).and_then(filesystem).map_err(unavailable)?;
    Ok(RootIdentity {
        marker_id: create_marker(dir)?,
        filesystem_uuid,
        mount_source,
    })
}

fn verify(dir: BorrowedFd<'_>, root: FileIdentity, expected: &RootIdentity) -> io::Result<PathBuf> {
    verify_marker(dir, root, expected.marker_id).map_err(unavailable)?;
    let (uuid, source) = filesystem(root).map_err(unavailable)?;
    if uuid != expected.filesystem_uuid {
        return Err(unavailable("filesystem UUID changed"));
    }
    Ok(source)
}

/// A root descriptor held for a job. Use a namespace anchor such as an open `/`, so end-of-job
/// validation resolves the configured name again even if an intermediate mount was detached.
pub struct RootJob<'a> {
    anchor: BorrowedFd<'a>,
    path: &'a Path,
    expected: &'a RootIdentity,
    dir: OwnedFd,
    start: FileIdentity,
    source: PathBuf,
}

impl<'a> RootJob<'a> {
    pub fn begin(anchor: BorrowedFd<'a>, path: &'a Path, expected: &'a RootIdentity) -> io::Result<Self> {
        let dir = open_configured_root(anchor, path).map_err(unavailable)?;
        let start = identity(dir.as_fd()).map_err(unavailable)?;
        let source = verify(dir.as_fd(), start, expected)?;
        Ok(Self {
            anchor,
            path,
            expected,
            dir,
            start,
            source,
        })
    }

    pub fn dir(&self) -> BorrowedFd<'_> {
        self.dir.as_fd()
    }

    /// Reopen the configured name and verify that it still resolves to the held root.
    pub fn finish(self) -> io::Result<()> {
        let current = open_configured_root(self.anchor, self.path).map_err(unavailable)?;
        let current_identity = identity(current.as_fd()).map_err(unavailable)?;
        if self.start != current_identity {
            return Err(unavailable("root directory or mount changed during the job"));
        }
        let source = verify(current.as_fd(), current_identity, self.expected)?;
        if self.source != source {
            return Err(unavailable("mount source changed during the job"));
        }
        Ok(())
    }
}

/// Reach the root at the absolute, link-free `path` from `/`, verify it, run `job` on the held
/// root, then check that the name still leads to the same root on the same mount.
pub fn with_root<T>(path: &Path, expected: &RootIdentity, job: impl FnOnce(BorrowedFd<'_>) -> io::Result<T>) -> io::Result<T> {
    let anchor = fs::File::open("/").map_err(unavailable)?;
    let relative = configured(path)?;
    let held = RootJob::begin(anchor.as_fd(), relative, expected)?;
    let result = job(held.dir())?;
    held.finish()?;
    Ok(result)
}

/// Register the existing folder at the absolute, link-free `path` as a root, from `/`.
pub fn register_path(path: &Path) -> io::Result<RootIdentity> {
    let anchor = fs::File::open("/").map_err(unavailable)?;
    let dir = open_configured_root(anchor.as_fd(), configured(path)?).map_err(unavailable)?;
    register(dir.as_fd())
}

fn configured(path: &Path) -> io::Result<&Path> {
    path.strip_prefix("/")
        .ok()
        .filter(|relative| !relative.as_os_str().is_empty())
        .ok_or_else(|| unavailable(format!("{} is not an absolute folder below /", path.display())))
}

#[derive(Clone, Debug, Deserialize, Serialize)]
struct Record {
    path: PathBuf,
    marker: String,
    filesystem_uuid: String,
    mount_source: PathBuf,
}

/// The roots this host has recorded, by the link-free path each was registered at. Persisted as
/// JSON: the marker id, the filesystem UUID and the mount source, never a device number.
#[derive(Debug, Default, Deserialize, Serialize)]
pub struct Registry {
    roots: Vec<Record>,
}

impl Registry {
    /// A missing file is an empty registry. A damaged one is an error, so nothing passes unchecked.
    pub fn load(file: &Path) -> io::Result<Self> {
        match fs::read(file) {
            Ok(bytes) => serde_json::from_slice(&bytes)
                .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, format!("root records can't be read: {error}"))),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Self::default()),
            Err(error) => Err(error),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.roots.is_empty()
    }

    pub fn to_json(&self) -> io::Result<Vec<u8>> {
        serde_json::to_vec_pretty(self).map_err(io::Error::other)
    }

    pub fn insert(&mut self, path: &Path, identity: &RootIdentity) {
        self.roots.retain(|record| record.path != path);
        self.roots.push(Record {
            path: path.to_path_buf(),
            marker: identity.marker_id.iter().map(|byte| format!("{byte:02x}")).collect(),
            filesystem_uuid: identity.filesystem_uuid.clone(),
            mount_source: identity.mount_source.clone(),
        });
    }

    /// Every recorded root, with its identity. A record whose marker id isn't 32 hex digits is skipped.
    pub fn roots(&self) -> impl Iterator<Item = (&Path, RootIdentity)> {
        self.roots.iter().filter_map(|record| {
            let marker = record.marker.as_bytes();
            if marker.len() != 32 {
                return None;
            }
            let mut marker_id = [0; 16];
            for (at, pair) in marker.chunks(2).enumerate() {
                marker_id[at] = u8::from_str_radix(std::str::from_utf8(pair).ok()?, 16).ok()?;
            }
            Some((
                record.path.as_path(),
                RootIdentity {
                    marker_id,
                    filesystem_uuid: record.filesystem_uuid.clone(),
                    mount_source: record.mount_source.clone(),
                },
            ))
        })
    }

    /// The deepest recorded root that is `path` or holds it.
    pub fn covering(&self, path: &Path) -> Option<(PathBuf, RootIdentity)> {
        self.roots()
            .filter(|(root, _)| path.starts_with(root))
            .max_by_key(|(root, _)| root.components().count())
            .map(|(root, identity)| (root.to_path_buf(), identity))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::linux::fs::{open_dir, tests::TempDir};
    use std::os::unix::fs::{symlink, PermissionsExt};

    #[test]
    fn marker_is_exclusive_and_verified_on_the_held_root() {
        let temp = TempDir::in_dir(&std::env::temp_dir());
        let dir = temp.open();
        let root = identity(dir.as_fd()).unwrap();
        let id = create_marker(dir.as_fd()).unwrap();
        let marker = temp.0.join(MARKER);
        assert_eq!(fs::metadata(&marker).unwrap().permissions().mode() & 0o777, 0o600);
        assert_eq!(create_marker(dir.as_fd()).unwrap_err().kind(), io::ErrorKind::AlreadyExists);
        verify_marker(dir.as_fd(), root, id).unwrap();
        let mut changed = id;
        changed[0] ^= 1;
        assert!(verify_marker(dir.as_fd(), root, changed).is_err());
        fs::write(&marker, [0; 17]).unwrap();
        assert!(verify_marker(dir.as_fd(), root, id).is_err());
        fs::remove_file(&marker).unwrap();
        assert!(verify_marker(dir.as_fd(), root, id).is_err());
        fs::write(temp.0.join("other"), id).unwrap();
        symlink("other", &marker).unwrap();
        assert!(verify_marker(dir.as_fd(), root, id).is_err());
    }

    #[test]
    fn mountinfo_uses_the_exact_mount_id_and_decodes_the_source() {
        let sample = b"49 1 8:1 / / rw - ext4 /dev/wrong rw\n419 1 8:2 / /m rw shared:4 - ext4 /dev/with\\040space\\134x rw\n";
        assert_eq!(
            mount_source(sample, 419).unwrap(),
            (b"ext4".as_slice(), PathBuf::from("/dev/with space\\x")),
        );
        assert!(mount_source(sample, 4).is_err());
        let temp = TempDir::in_dir(&std::env::temp_dir());
        let root = identity(temp.open().as_fd()).unwrap();
        let current = fs::read("/proc/self/mountinfo").unwrap();
        assert!(!mount_source(&current, root.mount_id).unwrap().1.as_os_str().is_empty());
    }

    #[test]
    fn uuid_lookup_matches_the_block_device_number() {
        let temp = TempDir::in_dir(&std::env::temp_dir());
        let root = identity(temp.open().as_fd()).unwrap();
        let mountinfo = fs::read("/proc/self/mountinfo").unwrap();
        let (_, source) = mount_source(&mountinfo, root.mount_id).unwrap();
        fs::write(temp.0.join("not-a-device"), b"").unwrap();
        symlink("not-a-device", temp.0.join("not-a-uuid")).unwrap();
        assert!(uuid_for_device(root.device, &temp.0).is_err());
        if fs::metadata(&source).is_ok_and(|m| m.file_type().is_block_device() && m.rdev() == root.device) {
            let uuid = "998fb482-6811-4112-9b5e-50d0e2a72ada";
            symlink(source, temp.0.join(uuid)).unwrap();
            assert_eq!(uuid_for_device(root.device, &temp.0).unwrap(), uuid);
        }
    }

    #[test]
    fn tmpfs_root_without_uuid_is_unavailable() {
        let temp = TempDir::in_dir(Path::new("/dev/shm"));
        let dir = temp.open();
        let error = register(dir.as_fd()).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::NotFound);
        assert!(error.to_string().contains("root not available"));
        assert!(!temp.0.join(MARKER).exists());
        let expected = RootIdentity {
            marker_id: create_marker(dir.as_fd()).unwrap(),
            filesystem_uuid: "missing".into(),
            mount_source: PathBuf::from("tmpfs"),
        };
        let error = RootJob::begin(dir.as_fd(), Path::new("."), &expected).err().unwrap();
        assert_eq!(error.kind(), io::ErrorKind::NotFound);
        assert!(error.to_string().contains("root not available"));
    }

    #[test]
    fn moved_root_is_unavailable_even_with_the_same_marker_at_its_old_name() {
        let temp = TempDir::in_dir(&std::env::temp_dir());
        let anchor = temp.open();
        let path = Path::new("root");
        fs::create_dir(temp.0.join(path)).unwrap();
        let dir = open_dir(anchor.as_fd(), path).unwrap();
        let expected = RootIdentity {
            marker_id: create_marker(dir.as_fd()).unwrap(),
            filesystem_uuid: "example".into(),
            mount_source: PathBuf::from("/dev/example"),
        };
        let job = RootJob {
            anchor: anchor.as_fd(),
            path,
            expected: &expected,
            start: identity(dir.as_fd()).unwrap(),
            source: expected.mount_source.clone(),
            dir,
        };
        fs::rename(temp.0.join(path), temp.0.join("moved")).unwrap();
        fs::create_dir(temp.0.join(path)).unwrap();
        fs::write(temp.0.join(path).join(MARKER), expected.marker_id).unwrap();
        let error = job.finish().unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::NotFound);
        assert!(error.to_string().contains("root directory or mount changed"));
    }
}
