use super::s3::READ_FAILED;
use super::*;
use io::{Read, Write};
use ring::rand::{SecureRandom, SystemRandom};
use std::sync::atomic::{AtomicBool, Ordering};

pub(super) fn id() -> Result<String, String> {
    let mut random = [0; 16];
    SystemRandom::new()
        .fill(&mut random)
        .map_err(|_| "Couldn't create a secure upload ID.")?;
    Ok(format!(
        "{}-{}",
        chrono::Utc::now().format("%Y%m%dT%H%M%SZ"),
        secure::to_hex(&random)
    ))
}

fn key(job: &Job, settings: &Settings) -> Result<String, String> {
    let (folder, name) = match &job.item {
        Item::World { .. } => ("worlds", job.item.label()),
        Item::Hub(_) => ("settings", job.item.label()),
        Item::Disaster => ("disaster", "hub.zip".into()),
        Item::Test => ("checks", "test.txt".into()),
    };
    if !crate::paths::valid_transfer_component(&name) || name.contains(['/', '\\']) {
        return Err("Invalid backup name.".into());
    }
    let mut parts = vec![];
    if !settings.prefix.is_empty() {
        parts.push(settings.prefix.as_str());
    }
    parts.extend([folder, &job.id, &name]);
    let mut path = parts.join("/");
    if settings.encrypted && job.item != Item::Test {
        path.push_str(".ashb");
    }
    Ok(path)
}

pub(super) const FULL_DESTINATION: &str = "The destination folder is full.";
const CHANGED: &str = "The local backup changed during the upload, so no copy was published.";
const LEFTOVER: &str = "A partial file may remain in the destination folder. After reconnecting, check for this upload's .part file. Leave active transfers alone.";

/// Cleanup that could not be confirmed must reach the operator even after a pause or cancel.
pub(super) fn leftover(why: &str) -> bool {
    why.ends_with(LEFTOVER) || why.ends_with(s3::LEFTOVER)
}

// Check the open handle, never re-open a selected filename to read the body.
struct Checked {
    file: fs::File,
    change: i64,
    len: u64,
    left: u64,
    changed: bool,
}

impl Read for Checked {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        // A lost drive or share fails here and is not a change.
        let n = self.file.read(buf)?;
        let left = self.left.checked_sub(n as u64);
        self.left = left.unwrap_or(0);
        let cut_short = n == 0 && self.left > 0 && !buf.is_empty();
        if left.is_none()
            || cut_short
            || (self.left == 0 && (self.file.metadata()?.len() != self.len || crate::paths::change_time(&self.file)? != self.change))
        {
            self.changed = true;
            return Err(io::Error::other("Backup changed"));
        }
        Ok(n)
    }
}

pub(super) fn send(job: &Job, settings: &Settings, keys: &Secrets, control: &Control) -> Result<String, String> {
    settings.validate(keys)?;
    let key = key(job, settings)?;
    control.check().map_err(|_| "Upload interrupted.")?;
    if job.item == Item::Test {
        if settings.region.is_empty() {
            let bytes = b"Ark Server Hub destination check\n";
            control.total(bytes.len() as u64);
            let saved = folder(settings, &key, &mut &bytes[..], bytes.len() as u64, control)?;
            let mut check = Vec::new();
            fs::File::open(saved)
                .and_then(|f| f.take(bytes.len() as u64 + 1).read_to_end(&mut check))
                .map_err(|_| "Can't read the test file.")?;
            if check != bytes {
                return Err("Test file didn't match.".into());
            }
        } else {
            s3::probe(settings, keys, &key, control)?;
        }
        return Ok(key);
    }
    let file = match &job.item {
        Item::Hub(path) => source::hub(path)?,
        Item::World { dir, map, endpoint, path } => source::world_at(dir, map, endpoint, path)?,
        Item::Disaster if settings.encrypted => disaster::create()?,
        _ => return Err("Full Hub backups require encryption.".into()),
    };
    let error = "Couldn't read the local backup.";
    let len = file.metadata().map_err(|_| error)?.len();
    let change = crate::paths::change_time(&file).map_err(|_| error)?;
    let mut input = Checked {
        file,
        change,
        len,
        left: len,
        changed: false,
    };
    let upload = |size, source: &mut dyn Read| -> Result<(), String> {
        control.total(size);
        if settings.region.is_empty() {
            folder(settings, &key, source, size, control)?;
            Ok(())
        } else {
            s3::upload(settings, keys, &key, size, source, control)
        }
    };
    let sent = if settings.encrypted {
        let size = crypto::encrypted_size(len).map_err(|_| error)?;
        let mut stream = crypto::encrypt(&mut input, len, &keys.password).map_err(|_| "Couldn't prepare encrypted backup.")?;
        upload(size, &mut stream)
    } else {
        upload(len, &mut input)
    };
    // Keep any cleanup warning that follows the read error.
    sent.map_err(|why| {
        if input.changed {
            why.replacen(READ_FAILED, CHANGED, 1)
        } else {
            why
        }
    })?;
    Ok(key)
}

struct Partial(PathBuf);
impl Drop for Partial {
    fn drop(&mut self) {
        if !self.0.as_os_str().is_empty() {
            let _ = fs::remove_file(&self.0);
        }
    }
}

fn folder(settings: &Settings, key: &str, source: &mut dyn Read, size: u64, control: &Control) -> Result<PathBuf, String> {
    settings.check_folder()?;
    let unavailable = "Can't write to the destination folder. Check the mount, permissions and free space.";
    let root = Path::new(&settings.remote);
    if !root.is_dir() {
        return Err(unavailable.into());
    }
    crate::paths::reject_reparse_root(root).map_err(|_| unavailable)?;
    let dest = root.join(key);
    let parent = dest.parent().ok_or(unavailable)?;
    crate::paths::reject_reparse_beneath(parent, root).map_err(|_| unavailable)?;
    fs::create_dir_all(parent).map_err(|_| unavailable)?;
    crate::paths::reject_reparse_beneath(parent, root).map_err(|_| unavailable)?;
    let name = parent.join(format!(".{}.part", id()?));
    let mut options = fs::OpenOptions::new();
    options.create_new(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(&name).map_err(|_| unavailable)?;
    let mut partial = Partial(name);
    // Removing the partial file can fail along with the share. Never imply it is gone.
    let discard = |mut why: String| {
        let stays = |e: io::Error| e.kind() != io::ErrorKind::NotFound || !parent.is_dir();
        if fs::remove_file(&partial.0).is_err_and(stays) {
            why.push(' ');
            why.push_str(LEFTOVER);
        }
        why
    };
    let mut read_failed = false;
    let mut interrupted = false;
    let mut write = || -> io::Result<()> {
        let mut left = size;
        let mut buffer = [0; 64 * 1024];
        while left > 0 {
            let chunk = if settings.kib_per_second == 0 {
                buffer.len()
            } else {
                buffer.len().min(settings.kib_per_second as usize * 256)
            };
            let n = left.min(chunk as u64) as usize;
            source.read_exact(&mut buffer[..n]).inspect_err(|_| read_failed = true)?;
            control.pace(n).inspect_err(|_| interrupted = true)?;
            file.write_all(&buffer[..n])?;
            left -= n as u64;
        }
        // A source that is longer than promised is a source fault, not a full destination.
        read_failed = true;
        if source.read(&mut [0])? != 0 {
            return Err(io::Error::other("Length mismatch"));
        }
        read_failed = false;
        if file.metadata()?.len() != size {
            return Err(io::Error::other("Length mismatch"));
        }
        file.sync_all()?;
        control.checkpoint().inspect_err(|_| interrupted = true)
    };
    let result = write();
    drop(file);
    if let Err(why) = settings.check_folder() {
        // Do not remove a matching filename on the replacement volume.
        partial.0.clear();
        return Err(format!("{why} {LEFTOVER}"));
    }
    if let Err(error) = result {
        let why = if interrupted {
            "The upload was interrupted."
        } else if read_failed {
            READ_FAILED
        } else if matches!(error.kind(), io::ErrorKind::StorageFull | io::ErrorKind::QuotaExceeded) {
            FULL_DESTINATION
        } else {
            unavailable
        };
        return Err(discard(why.into()));
    }
    crate::paths::rename_new(&partial.0, &dest).map_err(|e| {
        discard(
            match e.kind() {
                io::ErrorKind::AlreadyExists => "A copy may already exist. Verify it before retrying.",
                io::ErrorKind::Unsupported => "This share does not support safe publication without overwriting files.",
                _ => "Couldn't publish the copy. Check for an existing file or a disconnected share.",
            }
            .into(),
        )
    })?;
    Ok(dest)
}

/// Only the restore handoff may introduce files into the Hub's live storage.
pub(super) fn private_output(output: &Path) -> Result<PathBuf, String> {
    use crate::paths::Real;
    let bad = "Choose a new local file outside the Hub's settings and data folders.";
    if !output.is_absolute()
        || !output
            .file_name()
            .and_then(|s| s.to_str())
            .is_some_and(crate::paths::valid_transfer_component)
    {
        return Err(bad.into());
    }
    let path = crate::paths::resolved_name(output).map_err(|_| bad)?;
    if !path
        .extension()
        .is_some_and(|ext| ["zip", "json", "bin"].iter().any(|s| ext.eq_ignore_ascii_case(s)))
    {
        return Err("Save the recovered data as a new .zip, .json or .bin file.".into());
    }
    for root in [config::Config::folder(), config::data_dir()] {
        if Real::from_resolved(&path).within(&Real::of(&root).map_err(|_| bad)?) {
            return Err(bad.into());
        }
    }
    Ok(path)
}

pub(super) fn decrypt_file(input: &Path, output: &Path, password: &str, cancel: &AtomicBool) -> Result<(), String> {
    let resolved = private_output(output)?;
    let output = resolved.as_path();
    let source = fs::File::open(input).map_err(|_| "Can't open the encrypted backup.")?;
    if !source.metadata().is_ok_and(|m| m.is_file()) {
        return Err("Choose a regular encrypted backup file.".into());
    }
    let parent = output.parent().ok_or("Choose a new file.")?;
    let temp = parent.join(format!(".{}.part", id()?));
    let mut file = crate::backup::protected_file(&temp).map_err(|_| "Choose a local folder that supports private files.")?;
    let partial = Partial(temp);
    let mut out = crypto::Sink(&mut file, false);
    let result = crypto::decrypt(&mut restore::Interruptible(source, cancel), &mut out, password);
    let mut unwritable = out.1;
    let result = result.and_then(|()| file.sync_all().inspect_err(|_| unwritable = true));
    drop(file);
    if cancel.load(Ordering::Relaxed) {
        return Err("Recovery cancelled. No file was saved.".into());
    }
    if unwritable {
        return Err("Couldn't write the recovered file. Check free space and permissions in that folder.".into());
    }
    result.map_err(|_| "Couldn't recover the backup. Check the password, file integrity and free space.")?;
    crate::paths::rename_new(&partial.0, output).map_err(|_| "Choose a new file. Existing backups are never replaced.".into())
}

impl Service {
    pub(crate) fn recover(&self, input: &Path, output: &Path, password: String) -> Result<(), String> {
        let password = Zeroizing::new(password);
        if !input.is_absolute()
            || !output.is_absolute()
            || input == output
            || password.is_empty()
            || !output
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(crate::paths::valid_transfer_component)
        {
            return Err("Choose an encrypted backup, a different new file and enter its password.".into());
        }
        let mut s = self.0.lock();
        if s.closing || s.status.checking || s.active.is_some() {
            return Err("Pause uploads and wait for the current operation to finish.".into());
        }
        s.status.checking = true;
        s.status.check_error = None;
        s.status.active = Some("Recovering backup".into());
        s.status.total = 0;
        s.recovering = true;
        let cancel = Arc::new(AtomicBool::new(false));
        s.cancel_test = Some(cancel.clone());
        let (input, output, shared) = (input.to_owned(), output.to_owned(), self.0.clone());
        thread::spawn(move || {
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| decrypt_file(&input, &output, &password, &cancel)))
                .unwrap_or_else(|_| Err("Recovery stopped unexpectedly. Check the copy and try again.".into()));
            let mut s = shared.lock();
            s.status.active = None;
            s.status.checking = false;
            s.recovering = false;
            s.cancel_test = None;
            match result {
                Err(e) => s.status.check_error = Some(e),
                Ok(()) => s.saved.note("Backup decrypted to a new private file.".into()),
            }
            shared.wake.notify_all();
        });
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Dropped;
    impl Read for Dropped {
        fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
            Err(io::ErrorKind::ConnectionReset.into())
        }
    }

    #[test]
    fn a_replaced_mount_is_refused_until_the_original_folder_returns() {
        let root = crate::paths::TestDir::new("offsite-mount");
        let mount = root.join("share");
        let offline = root.join("offline");
        fs::create_dir_all(&mount).unwrap();
        let mut settings = Settings {
            remote: mount.to_string_lossy().into_owned(),
            region: String::new(),
            kib_per_second: 0,
            ..Default::default()
        };
        settings.identify_folder().unwrap();
        let settings: Settings = serde_json::from_str(&serde_json::to_string(&settings).unwrap()).unwrap();
        fs::rename(&mount, &offline).unwrap();
        fs::create_dir(&mount).unwrap();
        let control = Control::for_test();
        let attempt = || folder(&settings, "worlds/job/world.zip", &mut &b"test"[..], 4, &control);
        assert!(attempt().unwrap_err().contains("folder changed"));
        assert_eq!(fs::read_dir(&mount).unwrap().count(), 0);
        fs::remove_dir(&mount).unwrap();
        fs::rename(offline, &mount).unwrap();
        assert_eq!(fs::read(attempt().unwrap()).unwrap(), b"test");
    }

    #[test]
    fn a_source_that_drops_ends_early_or_grows_leaves_no_partial_or_published_file() {
        let root = crate::paths::TestDir::new("offsite-source-drop");
        fs::create_dir(&root).unwrap();
        let settings = Settings {
            remote: root.to_string_lossy().into_owned(),
            region: String::new(),
            kib_per_second: 0,
            ..Default::default()
        };
        let control = Control::for_test();
        let data = vec![7; 100_000];
        let key = "worlds/job/world.zip";
        let attempt = |source: &mut dyn Read, size| folder(&settings, key, source, size, &control);
        // The source share drops after the first block, the file is shorter than promised, or it grew.
        // Each is a source fault. None may be reported as a full or missing destination.
        assert_eq!(attempt(&mut (&data[..]).chain(Dropped), 200_000).unwrap_err(), READ_FAILED);
        assert_eq!(attempt(&mut &data[..], 200_000).unwrap_err(), READ_FAILED);
        assert_eq!(attempt(&mut &data[..], 99_999).unwrap_err(), READ_FAILED);
        let parent = root.join("worlds").join("job");
        assert_eq!(fs::read_dir(&parent).unwrap().count(), 0, "a partial file was left");
        let saved = attempt(&mut &data[..], 100_000).unwrap();
        assert_eq!(fs::read(saved).unwrap(), data);
        assert_eq!(fs::read_dir(&parent).unwrap().count(), 1);
        // The published name is taken. The message prefix stops the worker retrying it.
        let taken = attempt(&mut &data[..], 100_000).unwrap_err();
        assert!(taken.starts_with("A copy may already exist") && !leftover(&taken));
        assert_eq!(fs::read_dir(&parent).unwrap().count(), 1);
    }

    #[test]
    fn a_truncated_grown_or_rewritten_source_is_reported_as_changed_not_unreadable() {
        let root = crate::paths::TestDir::new("offsite-source-changed");
        fs::create_dir(&root).unwrap();
        let path = root.join("world.zip");
        fs::write(&path, [7; 1000]).unwrap();
        let checked = |len| {
            let file = fs::File::open(&path).unwrap();
            let change = crate::paths::change_time(&file).unwrap();
            Checked {
                file,
                change,
                len,
                left: len,
                changed: false,
            }
        };
        let mut steady = checked(1000);
        assert_eq!(io::copy(&mut steady, &mut io::sink()).unwrap(), 1000);
        assert!(!steady.changed);
        // The size recorded at the start no longer matches what the handle returns.
        for len in [2000, 500] {
            let mut input = checked(len);
            assert!(io::copy(&mut input, &mut io::sink()).is_err());
            assert!(input.changed, "{len}");
        }
        // The encrypting reader passes the fault through, and the route's read error names it.
        let mut input = checked(2000);
        let mut stream = crypto::encrypt(&mut input, 2000, "synthetic original password").unwrap();
        assert!(io::copy(&mut stream, &mut io::sink()).is_err());
        drop(stream);
        assert!(input.changed);
        assert_eq!(format!("{READ_FAILED} x").replacen(READ_FAILED, CHANGED, 1), format!("{CHANGED} x"));
    }
}
