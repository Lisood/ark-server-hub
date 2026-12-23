//! Import into the existing lists only. Applying a backup remains a separate, local action.
use super::{crypto, recovery_test, source};
use crate::{backup, config, paths};
use std::fs::{self, File};
use std::io::{self, Read, Seek};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

const FOLDER: &str = "The local backup folder is unavailable, linked or unsafe.";
const WRITE: &str = "Could not write a private local copy. Check permissions and free space.";
const CONFLICT: &str = "A local copy with that name already exists. Nothing was replaced.";
const WORLD: &str = "Choose a complete, readable world backup for this server and map.";
const SETTINGS: &str = "Choose an encrypted Hub settings history copy.";
const CANCELLED: &str = "Download cancelled. No backup was restored.";

pub(super) struct Interruptible<'a, R>(pub(super) R, pub(super) &'a AtomicBool);

impl<R: Read> Read for Interruptible<'_, R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.1.load(Ordering::Relaxed) {
            return Err(io::Error::other(CANCELLED));
        }
        self.0.read(buf)
    }
}

/// The worker supplies the private, decrypted ZIP and the selected local server's identifiers.
pub(super) fn world(input: File, original: &str, dir: &Path, map: &str, endpoint: &str, cancel: &AtomicBool) -> Result<PathBuf, String> {
    if !config::single_folder(map)
        || endpoint.is_empty()
        || !paths::valid_transfer_component(original)
        || !matches!(backup::own_file(original, map), Some((_, true)))
    {
        return Err(WORLD.into());
    }
    // Keep the original date, but don't let automatic retention prune an explicitly retrieved copy.
    let stem = original.strip_suffix(".zip").ok_or(WORLD)?;
    let name = format!("{}_Manual.zip", stem.strip_suffix("_Manual").unwrap_or(stem));
    let len = input.metadata().map_err(|_| WORLD)?.len();
    paths::host::within_backup_root(dir, false, || {
        Ok(publish(dir, &name, len, cancel, |output| {
            if io::copy(&mut Interruptible(input.take(len), cancel), output).map_err(|_| WRITE)? != len {
                return Err(WORLD.into());
            }
            output.rewind().map_err(|_| WRITE)?;
            check_world(output, map, endpoint, cancel)
        }))
    })
    .map_err(|_| FOLDER)?
}

fn check_world(file: &mut File, map: &str, endpoint: &str, cancel: &AtomicBool) -> Result<(), String> {
    // Offline recovery drills also support untagged legacy files. Require the Hub's own tag
    // for import, then use the same path, expansion, profile, map and CRC checks as a drill.
    let zip = backup::checked_zip(file.try_clone().map_err(|_| WRITE)?).map_err(|_| WORLD)?;
    if backup::owner_of(zip.comment()) != Some(endpoint) {
        return Err(WORLD.into());
    }
    drop(zip);
    file.rewind().map_err(|_| WRITE)?;
    recovery_test::verify_world(file.try_clone().map_err(|_| WRITE)?, map, endpoint, cancel)?;
    Ok(())
}

/// History can be used automatically when both current copies are unreadable. Authenticate
/// the ciphertext here, even if the UI or the provider describes it as a trusted settings file.
pub(super) fn settings(input: File, original: &str, password: &str, cancel: &AtomicBool) -> Result<PathBuf, String> {
    settings_at(
        input,
        original,
        password,
        &config::path().with_file_name(config::COPIES_FOLDER),
        cancel,
    )
}

fn settings_at(input: File, original: &str, password: &str, dir: &Path, cancel: &AtomicBool) -> Result<PathBuf, String> {
    let len = input.metadata().map_err(|_| SETTINGS)?.len();
    if !paths::valid_transfer_component(original)
        || config::stamped(original, "config-").is_none()
        || password.is_empty()
        || len > crypto::encrypted_size(config::MAX_SETTINGS).map_err(|_| SETTINGS)?
    {
        return Err(SETTINGS.into());
    }
    publish(dir, original, len, cancel, |output| {
        let mut out = crypto::Sink(&mut *output, false);
        let result = crypto::decrypt(&mut Interruptible(input, cancel), &mut out, password);
        let unwritable = out.1;
        result.map_err(|_| {
            if unwritable {
                WRITE
            } else {
                "Could not authenticate the settings copy. Check the file and its original recovery password."
            }
        })?;
        let size = output.metadata().map_err(|_| WRITE)?.len();
        if size >= config::MAX_SETTINGS {
            return Err(SETTINGS.into());
        }
        output.rewind().map_err(|_| WRITE)?;
        let mut bytes = Vec::with_capacity(size as usize);
        Interruptible(output.take(size), cancel)
            .read_to_end(&mut bytes)
            .map_err(|_| WRITE)?;
        if bytes.len() as u64 != size {
            return Err(WRITE.into());
        }
        let text = zeroize::Zeroizing::new(source::settings_text(bytes)?);
        // Config has defaults. Reject unrelated JSON and unsupported server representations.
        #[derive(serde::Deserialize)]
        struct Snapshot {
            #[serde(rename = "servers")]
            _servers: Vec<serde::de::IgnoredAny>,
        }
        serde_json::from_str::<Snapshot>(&text).map_err(|_| SETTINGS)?;
        serde_json::from_str::<config::Config>(&text).map_err(|_| SETTINGS)?;
        Ok(())
    })
}

struct Partial<'a>(Option<&'a Path>);

impl Drop for Partial<'_> {
    fn drop(&mut self) {
        if let Some(path) = self.0 {
            let _ = fs::remove_file(path);
        }
    }
}

fn publish(
    dir: &Path,
    name: &str,
    bytes: u64,
    cancel: &AtomicBool,
    write: impl FnOnce(&mut File) -> Result<(), String>,
) -> Result<PathBuf, String> {
    if cancel.load(Ordering::Relaxed) {
        return Err(CANCELLED.into());
    }
    if !dir.is_absolute() || dir.components().any(|p| p == Component::ParentDir) || !paths::valid_transfer_component(name) {
        return Err(FOLDER.into());
    }
    let (base, _held) = hold_destination(dir).map_err(|_| FOLDER)?;
    let target = base.join(name);
    if target.try_exists().map_err(|_| FOLDER)? {
        return Err(CONFLICT.into());
    }
    if crate::process::disk_free(&base).is_some_and(|free| free < bytes.saturating_add(64 << 20)) {
        return Err(WRITE.into());
    }
    let part = base.join(format!(".hub-recovery-{}.part", config::new_id()));
    let file = backup::protected_file(&part).map_err(|_| WRITE)?;
    let mut partial = Partial(Some(&part));
    {
        // Close before cleanup, including on early return. Windows creates an exclusive handle.
        let mut file = file;
        #[cfg(target_os = "linux")]
        {
            // Some mounted shares silently ignore mode 0600. Reject them before writing.
            use std::os::unix::fs::MetadataExt;
            let meta = file.metadata().map_err(|_| WRITE)?;
            if meta.mode() & 0o077 != 0 || meta.nlink() != 1 {
                return Err(WRITE.into());
            }
        }
        let result = write(&mut file);
        if cancel.load(Ordering::Relaxed) {
            return Err(CANCELLED.into());
        }
        result?;
        file.sync_all().map_err(|_| WRITE)?;
        #[cfg(target_os = "linux")]
        {
            use std::os::unix::fs::MetadataExt;
            let actual = file.metadata().map_err(|_| WRITE)?;
            let named = fs::symlink_metadata(&part).map_err(|_| WRITE)?;
            if actual.dev() != named.dev() || actual.ino() != named.ino() {
                // A foreign directory entry must not be removed by our cleanup guard.
                partial.0 = None;
                return Err(WRITE.into());
            }
            if actual.nlink() != 1 || actual.mode() & 0o077 != 0 {
                return Err(WRITE.into());
            }
        }
    }
    if cancel.load(Ordering::Relaxed) {
        return Err(CANCELLED.into());
    }
    paths::rename_new(&part, &target).map_err(|err| {
        if err.kind() == io::ErrorKind::AlreadyExists {
            CONFLICT
        } else {
            WRITE
        }
    })?;
    // Disarm cleanup without touching the old name again.
    partial.0 = None;
    Ok(dir.join(name))
}

#[cfg(windows)]
fn hold_destination(dir: &Path) -> io::Result<(PathBuf, Vec<File>)> {
    use std::os::windows::fs::OpenOptionsExt;
    let mut held = Vec::new();
    let mut cursor = PathBuf::new();
    for part in dir.components() {
        cursor.push(part);
        if let Component::Normal(_) = part {
            if cursor == dir && !cursor.try_exists()? {
                fs::create_dir(&cursor)?;
            }
            // OPEN_REPARSE_POINT + BACKUP_SEMANTICS. Deny rename until publication.
            let folder = File::options()
                .access_mode(0x80)
                .custom_flags(0x0200_0000 | 0x0020_0000)
                .share_mode(1 | 2)
                .open(&cursor)?;
            let metadata = folder.metadata()?;
            if !metadata.is_dir() || paths::is_reparse(&metadata) {
                return Err(io::ErrorKind::InvalidInput.into());
            }
            held.push(folder);
        }
    }
    Ok((cursor, held))
}

#[cfg(target_os = "linux")]
fn hold_destination(dir: &Path) -> io::Result<(PathBuf, File)> {
    use std::os::fd::{AsFd, AsRawFd};
    let held = match crate::state_dirs::open_dir_no_symlinks(dir) {
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            let parent = crate::state_dirs::open_dir_no_symlinks(dir.parent().ok_or(io::ErrorKind::InvalidInput)?)?;
            let leaf = dir.file_name().ok_or(io::ErrorKind::InvalidInput)?;
            File::from(crate::linux::fs::child_dir(parent.as_fd(), leaf, true)?)
        }
        result => result?,
    };
    Ok((PathBuf::from(format!("/proc/self/fd/{}", held.as_raw_fd())), held))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    const NAME: &str = "Island_WP_25.11.2026_13.04.00.zip";
    const HISTORY: &str = "config-20260131-122314-2.json";
    const PASSWORD: &str = "remote settings test password";
    static ACTIVE: AtomicBool = AtomicBool::new(false);

    fn archive(root: &Path, names: &[&str]) -> File {
        fs::create_dir_all(root).unwrap();
        let path = root.join("download");
        let mut zip = zip::ZipWriter::new(File::create(&path).unwrap());
        zip.set_comment("ArkServerHub backup v1 owner=owner").unwrap();
        for name in names {
            let options = zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
            zip.start_file(*name, options).unwrap();
            zip.write_all(b"original world contents").unwrap();
        }
        zip.finish().unwrap();
        File::open(path).unwrap()
    }

    #[test]
    fn world_becomes_a_manual_backup_without_replacing_an_existing_copy() {
        let root = paths::TestDir::new("offsite-import-world");
        let dir = root.join("backups");
        let file = archive(&root, &["island_WP.ark", "Elsewhere.ark", "nested/save"]);
        let path = world(file, NAME, &dir, "Island_WP", "owner", &ACTIVE).unwrap();
        assert_eq!(path, dir.join("Island_WP_25.11.2026_13.04.00_Manual.zip"));
        source::world_at(&dir, "Island_WP", "owner", &path).unwrap();
        let original = fs::read(&path).unwrap();
        let replacement = archive(&root, &["Island_WP.ark"]);
        assert_eq!(world(replacement, NAME, &dir, "Island_WP", "owner", &ACTIVE).unwrap_err(), CONFLICT);
        assert_eq!(fs::read(&path).unwrap(), original);
        assert_eq!(fs::read_dir(dir).unwrap().count(), 1);
    }

    #[test]
    fn rejects_ambiguous_unsafe_foreign_or_corrupt_zips_without_leaving_a_copy() {
        let root = paths::TestDir::new("offsite-import-bad-world");
        let dir = root.join("backups");
        fs::create_dir_all(&dir).unwrap();
        for entries in [
            &["Elsewhere.ark"][..],
            &["Island_WP.ark", "ISLAND_WP.ark"],
            &["Island_WP.ark", "../secret"],
            &["Island_WP.ark", "directory/a", "directory\\A"],
            &["Island_WP.ark", "directory/a", "Directory"],
        ] {
            assert!(world(archive(&root, entries), NAME, &dir, "Island_WP", "owner", &ACTIVE).is_err());
        }
        let good = || archive(&root, &["Island_WP.ark"]);
        assert!(world(good(), NAME, &dir, "Island_WP", "foreign", &ACTIVE).is_err());
        assert!(world(good(), &format!("../{NAME}"), &dir, "Island_WP", "owner", &ACTIVE).is_err());
        let download = root.join("download");
        let mut bytes = fs::read(&download).unwrap();
        let pos = bytes.windows(8).position(|w| w == b"original").unwrap();
        bytes[pos] ^= 1;
        fs::write(&download, bytes).unwrap();
        assert!(world(File::open(download).unwrap(), NAME, &dir, "Island_WP", "owner", &ACTIVE).is_err());
        assert_eq!(fs::read_dir(dir).unwrap().count(), 0);
    }

    #[test]
    fn import_never_writes_through_an_ancestor_link() {
        let root = paths::TestDir::new("offsite-import-linked");
        let real = root.join("real");
        fs::create_dir_all(&real).unwrap();
        let link = root.join("link");
        #[cfg(windows)]
        if !paths::junction(&link, &real) {
            return;
        }
        #[cfg(unix)]
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let file = archive(&root, &["Island_WP.ark"]);
        assert!(world(file, NAME, &link.join("backups"), "Island_WP", "owner", &ACTIVE).is_err());
        assert_eq!(fs::read_dir(real).unwrap().count(), 0);
    }

    #[test]
    fn staged_copy_cannot_replace_a_file_that_arrives_during_validation() {
        let root = paths::TestDir::new("offsite-import-conflict");
        fs::create_dir_all(&root).unwrap();
        let target = root.join(HISTORY);
        let result = publish(&root, HISTORY, 3, &ACTIVE, |output| {
            output.write_all(b"new").unwrap();
            fs::write(&target, b"old").unwrap();
            Ok(())
        });
        assert!(result.is_err());
        assert_eq!(fs::read(target).unwrap(), b"old");
        assert_eq!(fs::read_dir(&root).unwrap().count(), 1);
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn swapped_staging_name_is_neither_published_nor_removed() {
        let root = paths::TestDir::new("offsite-import-swap");
        fs::create_dir_all(&root).unwrap();
        let result = publish(&root, HISTORY, 3, &ACTIVE, |output| {
            output.write_all(b"new").unwrap();
            let stage = fs::read_dir(&root).unwrap().next().unwrap().unwrap().path();
            fs::remove_file(&stage).unwrap();
            fs::write(stage, b"other").unwrap();
            Ok(())
        });
        assert!(result.is_err());
        assert!(!root.join(HISTORY).exists());
        let foreign = fs::read_dir(&root).unwrap().next().unwrap().unwrap().path();
        assert_eq!(fs::read(foreign).unwrap(), b"other");
    }

    #[test]
    fn cancelled_after_writing_never_publishes_or_leaves_a_partial_copy() {
        let root = paths::TestDir::new("offsite-import-cancel");
        fs::create_dir_all(&root).unwrap();
        let cancel = AtomicBool::new(false);
        let result = publish(&root, HISTORY, 3, &cancel, |output| {
            output.write_all(b"new").unwrap();
            cancel.store(true, Ordering::Relaxed);
            Ok(())
        });
        assert_eq!(result.unwrap_err(), CANCELLED);
        assert_eq!(fs::read_dir(&root).unwrap().count(), 0);
    }

    #[test]
    fn settings_require_an_authenticated_history_copy_and_a_valid_schema() {
        let root = paths::TestDir::new("offsite-import-settings");
        let dir = root.join(config::COPIES_FOLDER);
        fs::create_dir_all(&dir).unwrap();
        let download = root.join("download");
        let settings = br#"{"servers":[]}"#;
        let open = || File::open(&download).unwrap();
        let encrypt = |mut bytes: &[u8]| {
            let size = bytes.len() as u64;
            let mut reader = crypto::encrypt(&mut bytes, size, PASSWORD).unwrap();
            io::copy(&mut reader, &mut File::create(&download).unwrap()).unwrap();
        };
        fs::write(&download, settings).unwrap();
        assert!(settings_at(open(), HISTORY, PASSWORD, &dir, &ACTIVE).is_err());
        encrypt(b"{}");
        assert!(settings_at(open(), HISTORY, PASSWORD, &dir, &ACTIVE).is_err());
        encrypt(settings);
        assert!(settings_at(open(), "config.json", PASSWORD, &dir, &ACTIVE).is_err());
        assert!(settings_at(open(), HISTORY, "wrong password", &dir, &ACTIVE).is_err());
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 0);
        let path = settings_at(open(), HISTORY, PASSWORD, &dir, &ACTIVE).unwrap();
        assert_eq!(path, dir.join(HISTORY));
        assert_eq!(fs::read(path).unwrap(), settings);
        assert!(!root.join("config.json").exists());
        assert_eq!(settings_at(open(), HISTORY, PASSWORD, &dir, &ACTIVE).unwrap_err(), CONFLICT);
    }
}
