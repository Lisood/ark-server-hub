//! Read access is requested only from the explicit remote browser. Never use an
//! object key as a local path, or offer the restore controls an unchecked download.
use super::*;
use crate::paths;
use io::{Read, Seek, Write};
use std::sync::{
    atomic::{AtomicBool, AtomicU64, Ordering},
    mpsc,
};

const FOLDER: &str = "Cannot read the backup folder. Check the share, permissions and connection.";
const CANCELLED: &str = "Download cancelled. No backup was restored.";
const STAGE: &str = "Cannot stage this backup. Check free space and permissions in the private temporary folder.";
const SAVE: &str = "Could not write the saved copy. Check free space and permissions in the chosen folder.";
const CHANGED: &str = "The remote copy changed during the download. Refresh the list and try again.";
const INVALID: &str = "This item is not a supported Hub backup in the configured folder.";
const LIMIT_BYTES: u64 = 256 << 30;
const SCAN_LIMIT: usize = 50_000;
const LIMIT_ERROR: &str = "Too many items to sort safely. Use the provider’s browser or a dedicated Hub folder (50,000 items maximum).";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Kind {
    World,
    Settings,
    Disaster,
}
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct Entry {
    pub key: String,
    pub kind: Kind,
    pub name: String,
    pub encrypted: bool,
    pub size: u64,
    pub when: String,
    // Obtained from the directory listing without opening every file on a share.
    modified: Option<std::time::SystemTime>,
}
pub(crate) struct Page {
    pub items: Vec<Entry>,
}
pub(crate) enum Action {
    Save(PathBuf),
    World { dir: PathBuf, map: String, endpoint: String },
    Settings,
}
pub(crate) enum Outcome {
    Listed(Page),
    Saved(PathBuf),
    World(PathBuf),
    Settings(PathBuf),
}
pub(crate) struct Task {
    pub rx: mpsc::Receiver<Result<Outcome, String>>,
    pub progress: Arc<AtomicU64>,
    cancel: Arc<AtomicBool>,
}
impl Task {
    pub fn cancel(&self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
}
impl Drop for Task {
    fn drop(&mut self) {
        self.cancel();
    }
}

fn date(id: &str) -> Option<String> {
    let (time, random) = id.split_once('-')?;
    if time.len() != 16 || random.len() != 32 || !random.bytes().all(|c| c.is_ascii_hexdigit()) {
        return None;
    }
    let time = chrono::NaiveDateTime::parse_from_str(time, "%Y%m%dT%H%M%SZ").ok()?;
    Some(time.format("%Y-%m-%d %H:%M:%S UTC").to_string())
}

pub(crate) fn parse(prefix: &str, key: &str, size: u64) -> Option<Entry> {
    let relative = if prefix.is_empty() {
        key
    } else {
        key.strip_prefix(prefix)?.strip_prefix('/')?
    };
    let (folder, rest) = relative.split_once('/')?;
    let (id, file) = rest.split_once('/')?;
    let when = date(id)?;
    if file.len() > 255 || file.contains(['/', '\\']) || !paths::valid_transfer_component(file) || size == 0 {
        return None;
    }
    let name = file.strip_suffix(".ashb").unwrap_or(file);
    let encrypted = name != file;
    let kind = match folder {
        "worlds" => {
            let stem = name.strip_suffix(".zip")?;
            let stem = stem.strip_suffix("_Manual").unwrap_or(stem);
            let map = stem.get(..stem.len().checked_sub(20)?)?;
            if map.is_empty() || !matches!(crate::backup::own_file(name, map), Some((_, true))) {
                return None;
            }
            Kind::World
        }
        "settings" if config::stamped(name, "config-").is_some() => Kind::Settings,
        "disaster" if name == "hub.zip" && encrypted => Kind::Disaster,
        _ => return None,
    };
    Some(Entry {
        key: key.to_owned(),
        kind,
        name: name.to_owned(),
        encrypted,
        size,
        when,
        modified: None,
    })
}

fn check(cancel: &AtomicBool) -> Result<(), String> {
    if cancel.load(Ordering::Relaxed) {
        Err(CANCELLED.into())
    } else {
        Ok(())
    }
}

// Windows also reports a lost share as NotFound. Only a reachable root proves a folder is absent.
fn entries(base: &Path, root: &Path) -> Result<Option<fs::ReadDir>, String> {
    match fs::read_dir(base) {
        Err(e) if e.kind() == io::ErrorKind::NotFound && root.is_dir() => Ok(None),
        result => result.map(Some).map_err(|_| FOLDER.into()),
    }
}

// Walk exactly the three known folders and one generated directory per upload.
fn folders(settings: &Settings, cancel: &AtomicBool, progress: &AtomicU64) -> Result<Vec<Entry>, String> {
    settings.check_folder()?;
    let root = Path::new(&settings.remote);
    paths::reject_reparse_root(root).map_err(|_| FOLDER)?;
    if !root.is_dir() {
        return Err(FOLDER.into());
    }
    let mut items = vec![];
    let mut seen = 0;
    for folder in ["worlds", "settings", "disaster"] {
        let base = root.join(&settings.prefix).join(folder);
        paths::reject_reparse_beneath(&base, root).map_err(|_| FOLDER)?;
        let Some(dirs) = entries(&base, root)? else {
            continue;
        };
        for dir in dirs {
            check(cancel)?;
            seen += 1;
            if seen > SCAN_LIMIT {
                return Err(LIMIT_ERROR.into());
            }
            progress.store(seen as u64, Ordering::Relaxed);
            let dir = dir.map_err(|_| FOLDER)?;
            let Some(id) = dir.file_name().to_str().map(str::to_owned) else {
                continue;
            };
            if date(&id).is_none()
                || !dir.file_type().map_err(|_| FOLDER)?.is_dir()
                || paths::reject_reparse_beneath(&dir.path(), root).is_err()
            {
                continue;
            }
            for (index, child) in fs::read_dir(dir.path()).map_err(|_| FOLDER)?.enumerate() {
                if index >= 16 {
                    return Err(LIMIT_ERROR.into());
                }
                let child = child.map_err(|_| FOLDER)?;
                let Some(file) = child.file_name().to_str().map(str::to_owned) else {
                    continue;
                };
                let meta = child.metadata().map_err(|_| FOLDER)?;
                if !meta.is_file() || paths::is_reparse(&meta) {
                    continue;
                }
                let key = format!("{folder}/{id}/{file}");
                let key = if settings.prefix.is_empty() {
                    key
                } else {
                    format!("{}/{key}", settings.prefix)
                };
                if let Some(mut item) = parse(&settings.prefix, &key, meta.len()) {
                    item.modified = Some(meta.modified().map_err(|_| FOLDER)?);
                    items.push(item);
                    break;
                }
            }
        }
    }
    // A share lost mid-scan skips entries above. Never present that partial list as complete.
    if !root.is_dir() {
        return Err(FOLDER.into());
    }
    settings.check_folder()?;
    Ok(items)
}

// Object storage is ordered by key, not time. Collect bounded metadata before
// displaying the first page so a late world is never hidden behind old settings.
fn catalog(
    prefix: &str,
    cancel: &AtomicBool,
    progress: &AtomicU64,
    mut list: impl FnMut(Option<&str>) -> Result<s3::Page, String>,
) -> Result<Vec<Entry>, String> {
    let mut items = Vec::new();
    let mut token = None;
    let mut seen = 0;
    let mut tokens = std::collections::HashSet::new();
    for _ in 0..SCAN_LIMIT / 100 {
        check(cancel)?;
        let (keys, next) = list(token.as_deref())?;
        seen += keys.len();
        if seen > SCAN_LIMIT {
            return Err(LIMIT_ERROR.into());
        }
        progress.store(seen as u64, Ordering::Relaxed);
        items.extend(keys.into_iter().filter_map(|(k, n)| parse(prefix, &k, n)));
        let Some(next) = next else { return Ok(items) };
        if !tokens.insert(next.clone()) {
            return Err("Storage repeated a page. Refresh the list.".into());
        }
        token = Some(next);
    }
    Err(LIMIT_ERROR.into())
}

impl Page {
    fn newest(mut items: Vec<Entry>) -> Self {
        items.sort_unstable_by(|a, b| b.when.cmp(&a.when).then_with(|| a.key.cmp(&b.key)));
        items.dedup_by(|a, b| a.key == b.key);
        Self { items }
    }
}

struct Writer<'a> {
    file: &'a mut fs::File,
    progress: &'a AtomicU64,
    cancel: &'a AtomicBool,
    settings: &'a Settings,
    expected: u64,
    probe: Option<&'a str>,
    auth_failed: bool,
    // The private staging file failed, not the share or provider being read.
    stage_failed: bool,
}
impl Write for Writer<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let rate = self.settings.kib_per_second;
        let count = buf.len().min(if rate == 0 { 65536 } else { (rate as usize * 256).min(65536) });
        if self.progress.load(Ordering::Relaxed) + count as u64 > self.expected {
            return Err(io::Error::other(INVALID));
        }
        let start = Instant::now();
        let delay = pacing::budget(count as u64, rate);
        loop {
            if self.cancel.load(Ordering::Relaxed) || self.settings.hold(false, Local::now().hour() as u8).is_some() {
                return Err(io::Error::other(CANCELLED));
            }
            let left = delay.saturating_sub(start.elapsed());
            if left.is_zero() {
                break;
            }
            thread::sleep(left.min(Duration::from_millis(100)));
        }
        self.file.write_all(&buf[..count]).inspect_err(|_| self.stage_failed = true)?;
        let total = self.progress.fetch_add(count as u64, Ordering::Relaxed) + count as u64;
        if total >= (1024 * 1024 + 84) {
            if let Some(password) = self.probe.take() {
                // Stop a long download promptly on a bad password. Only the complete
                // second pass below authorizes publication of a recovered file.
                self.file.rewind().inspect_err(|_| self.stage_failed = true)?;
                let mut probe = FirstChunk(false);
                let _ = crypto::decrypt(self.file, &mut probe, password);
                if !probe.0 {
                    self.auth_failed = true;
                    return Err(io::Error::other("Authentication failed"));
                }
                self.file.seek(io::SeekFrom::End(0)).inspect_err(|_| self.stage_failed = true)?;
            }
        }
        Ok(count)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.file.flush()
    }
}

// The decoder writes only authenticated plaintext. Discard it and stop immediately.
struct FirstChunk(bool);
impl Write for FirstChunk {
    fn write(&mut self, _: &[u8]) -> io::Result<usize> {
        self.0 = true;
        Err(io::Error::other("Password checked"))
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

struct Output {
    path: PathBuf,
    temp: PathBuf,
    file: Option<fs::File>,
}

impl Drop for Output {
    fn drop(&mut self) {
        drop(self.file.take());
        if !self.temp.as_os_str().is_empty() {
            let _ = fs::remove_file(&self.temp);
        }
    }
}

impl Output {
    fn prepare(path: &Path, entry: &Entry) -> Result<Self, String> {
        let path = transfer::private_output(path)?;
        let ext = if entry.kind == Kind::Settings { "json" } else { "zip" };
        if !path.extension().is_some_and(|s| s.eq_ignore_ascii_case(ext)) || path.try_exists().unwrap_or(true) {
            return Err(format!("Choose a new local .{ext} file. Existing files are never replaced."));
        }
        let temp = path.with_file_name(format!(".{}.part", transfer::id()?));
        let file = crate::backup::protected_file(&temp).map_err(|_| "Choose a writable local folder that supports private files.")?;
        Ok(Self {
            path,
            temp,
            file: Some(file),
        })
    }
}

fn fetch(
    settings: &Settings,
    secrets: &Secrets,
    entry: &Entry,
    password: &str,
    action: Action,
    cancel: &AtomicBool,
    progress: &AtomicU64,
) -> Result<Outcome, String> {
    let mut parsed = parse(&settings.prefix, &entry.key, entry.size).ok_or(INVALID)?;
    parsed.modified = entry.modified;
    if &parsed != entry || settings.region.is_empty() != entry.modified.is_some() {
        return Err(INVALID.into());
    }
    if entry.size > LIMIT_BYTES {
        return Err("The recovery verifier supports downloads up to 256 GiB.".into());
    }
    if entry.encrypted && password.is_empty() {
        return Err("Enter the original recovery password.".into());
    }
    if settings.hold(false, Local::now().hour() as u8).is_some() {
        return Err("Quiet hours are active. Start the download again after quiet hours.".into());
    }
    let output = if let Action::Save(path) = &action {
        Some(Output::prepare(path, entry)?)
    } else {
        None
    };
    let needed = entry
        .size
        .saturating_mul(if entry.encrypted && !matches!(action, Action::Settings) {
            2
        } else {
            1
        });
    if crate::process::disk_free(&std::env::temp_dir()).is_some_and(|free| free < needed.saturating_add(64 << 20)) {
        return Err(STAGE.into());
    }
    let mut raw = disaster::temporary().map_err(|_| STAGE)?;
    let mut writer = Writer {
        file: &mut raw,
        progress,
        cancel,
        settings,
        expected: entry.size,
        probe: (entry.encrypted && entry.size > 1024 * 1024 + 84).then_some(password),
        auth_failed: false,
        stage_failed: false,
    };
    let check_transfer = |writer: &Writer<'_>| -> Result<(), String> {
        check(cancel)?;
        if settings.hold(false, Local::now().hour() as u8).is_some() {
            return Err("Quiet hours started. Retry this download later.".into());
        }
        if writer.stage_failed {
            return Err(STAGE.into());
        }
        Ok(())
    };
    let result = if settings.region.is_empty() {
        settings.check_folder()?;
        let root = Path::new(&settings.remote);
        // Construct native components so the strict open check sees the same path
        // when it reconstructs the selected file (S3 keys always use '/').
        let path = entry.key.split('/').fold(root.to_path_buf(), |p, component| p.join(component));
        paths::reject_reparse_root(root)
            .and_then(|_| paths::reject_reparse_beneath(&path, root))
            .map_err(|_| FOLDER)?;
        let file = source::downloaded(&path)?;
        let matches_listing = |file: &fs::File| -> Result<bool, String> {
            let meta = file.metadata().map_err(|_| FOLDER)?;
            Ok(meta.len() == entry.size && Some(meta.modified().map_err(|_| FOLDER)?) == entry.modified)
        };
        if !matches_listing(&file)? {
            return Err(CHANGED.into());
        }
        let identity = paths::FileId::of(&file).ok();
        let stamp = paths::change_time(&file).ok();
        let copied = io::copy(&mut (&file).take(entry.size + 1), &mut writer);
        // A share may reconnect to a different file while the old handle is still readable.
        // Even a failed copy can mean a new revision, including an early authentication failure.
        check_transfer(&writer)?;
        settings.check_folder()?;
        let current = source::downloaded(&path).map_err(|_| FOLDER)?;
        if !matches_listing(&current)?
            || identity
                .as_ref()
                .map(|_| paths::FileId::of(&current))
                .transpose()
                .map_err(|_| FOLDER)?
                != identity
            || stamp.map(|_| paths::change_time(&current)).transpose().map_err(|_| FOLDER)? != stamp
        {
            return Err(CHANGED.into());
        }
        copied.map(|_| ()).map_err(|_| FOLDER.to_owned())
    } else {
        s3::download(settings, secrets, &entry.key, entry.size, &mut writer)
    };
    check_transfer(&writer)?;
    if writer.auth_failed {
        return Err("Authentication failed at the start of the download. Check the original recovery password and copy.".into());
    }
    result?;
    if progress.load(Ordering::Relaxed) != entry.size {
        return Err("Incomplete download. Refresh and retry.".into());
    }
    raw.rewind().map_err(|_| STAGE)?;
    if matches!(action, Action::Settings) {
        if entry.kind != Kind::Settings || !entry.encrypted {
            return Err(INVALID.into());
        }
        return restore::settings(raw, &entry.name, password, cancel).map(Outcome::Settings);
    }
    let mut plain = if entry.encrypted {
        let mut stage = disaster::temporary().map_err(|_| STAGE)?;
        let mut out = crypto::Sink(&mut stage, false);
        let result = crypto::decrypt(&mut Cancellable(&mut raw, cancel), &mut out, password);
        check(cancel)?;
        if out.1 {
            return Err(STAGE.into());
        }
        result.map_err(|_| "Authentication failed. Check the recovery password, file integrity and free space.")?;
        drop(raw);
        stage
    } else {
        raw
    };
    check(cancel)?;
    if matches!(action, Action::Save(_)) {
        recovery_test::verify_remote(plain.try_clone().map_err(|_| STAGE)?, entry.kind, &entry.name, cancel)?;
    }
    plain.rewind().map_err(|_| STAGE)?;
    check(cancel)?;
    match action {
        Action::World { dir, map, endpoint } if entry.kind == Kind::World => {
            restore::world(plain, &entry.name, &dir, &map, &endpoint, cancel).map(Outcome::World)
        }
        Action::Save(_) => {
            let mut output = output.ok_or(INVALID)?;
            let mut file = output.file.take().ok_or(INVALID)?;
            let result = (|| {
                let mut buf = [0; 65536];
                loop {
                    check(cancel)?;
                    let n = plain.read(&mut buf).map_err(|_| STAGE)?;
                    if n == 0 {
                        break;
                    }
                    file.write_all(&buf[..n]).map_err(|_| SAVE)?;
                }
                file.sync_all().map_err(|_| SAVE)?;
                check(cancel)
            })();
            drop(file);
            result?;
            paths::rename_new(&output.temp, &output.path).map_err(|_| "Choose a new filename. Existing files are never replaced.")?;
            output.temp.clear();
            Ok(Outcome::Saved(output.path.clone()))
        }
        _ => Err(INVALID.into()),
    }
}

struct Cancellable<'a>(&'a mut fs::File, &'a AtomicBool);
impl Read for Cancellable<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        check(self.1).map_err(io::Error::other)?;
        self.0.read(buf)
    }
}

impl Service {
    fn read_task(
        &self,
        download: bool,
        work: impl FnOnce(&Settings, &Secrets, &AtomicBool, &AtomicU64) -> Result<Outcome, String> + Send + 'static,
    ) -> Result<Task, String> {
        let mut state = self.0.lock();
        if state.closing || state.browsing || state.status.checking || (download && state.active.is_some()) {
            return Err("Wait for the current operation to finish before continuing.".into());
        }
        let settings = state.saved.settings.clone();
        let secrets = state.saved.secrets.clone();
        settings.validate(&secrets)?;
        let (tx, rx) = mpsc::channel();
        let cancel = Arc::new(AtomicBool::new(false));
        let progress = Arc::new(AtomicU64::new(0));
        let task = Task {
            rx,
            cancel: cancel.clone(),
            progress: progress.clone(),
        };
        state.browsing = true;
        if download {
            state.recovering = true;
            state.status.checking = true;
            state.cancel_test = Some(cancel.clone());
        }
        let shared = self.0.clone();
        thread::spawn(move || {
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| work(&settings, &secrets, &cancel, &progress)))
                .unwrap_or_else(|_| Err("Could not finish reading the destination.".into()));
            let mut state = shared.lock();
            state.browsing = false;
            if download {
                state.recovering = false;
                state.status.checking = false;
                state.cancel_test = None;
            }
            shared.wake.notify_all();
            drop(state);
            let _ = tx.send(result);
            crate::ui::redraw::wake();
        });
        Ok(task)
    }
    pub(crate) fn browse(&self) -> Result<Task, String> {
        self.read_task(false, move |settings, secrets, cancel, progress| {
            let items = if settings.region.is_empty() {
                folders(settings, cancel, progress)?
            } else {
                catalog(&settings.prefix, cancel, progress, s3::listing(settings, secrets)?)?
            };
            check(cancel)?;
            Ok(Outcome::Listed(Page::newest(items)))
        })
    }
    pub(crate) fn fetch(&self, entry: Entry, password: String, action: Action, allow_quiet: bool) -> Result<Task, String> {
        let password = Zeroizing::new(password);
        if !allow_quiet && self.settings().quiet_now() {
            return Err("Quiet hours are active. Confirm an emergency download or wait until quiet hours end.".into());
        }
        self.read_task(true, move |settings, secrets, cancel, progress| {
            let mut local = settings.clone();
            if allow_quiet {
                local.quiet_end = local.quiet_start;
            }
            fetch(&local, secrets, &entry, &password, action, cancel, progress)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_known_backup_keys_can_be_selected() {
        let id = transfer::id().unwrap();
        let entry = |text: &str| parse("ark/shared", &text.replace("{id}", &id), 50);
        assert!(entry("ark/shared/disaster/{id}/hub.zip.ashb").is_some());
        assert!(entry("ark/shared/settings/{id}/config-20261218-040000.json").is_some());
        for name in [
            "ark/shared/disaster/{id}/hub.zip",
            "ark/shared/checks/{id}/test.txt",
            "ark/shared/disaster/../../hub.zip.ashb",
            "ark/shared/disaster/{id}/other.zip.ashb",
            "ark/shared/disaster/{id}/dir/hub.zip.ashb",
            "ark/shared/settings/{id}/config-20261218-040000.json:ads",
            "ark/shared/worlds/{id}/arbitrary.zip",
            "ark/shared2/disaster/{id}/hub.zip.ashb",
            "ark/disaster/{id}/hub.zip.ashb",
        ] {
            assert!(entry(name).is_none(), "{name}");
        }
    }
    #[test]
    fn folder_pages_ignore_non_backups_and_support_cancellation() {
        let root = paths::TestDir::new("remote-pages");
        let settings = Settings {
            remote: root.to_string_lossy().into_owned(),
            region: String::new(),
            ..Settings::default()
        };
        for _ in 0..101 {
            let dir = root.join("ark/disaster").join(transfer::id().unwrap());
            fs::create_dir_all(&dir).unwrap();
            fs::write(dir.join("hub.zip.ashb"), b"sample").unwrap();
        }
        let cancel = AtomicBool::new(false);
        let progress = AtomicU64::new(0);
        assert_eq!(folders(&settings, &cancel, &progress).unwrap().len(), 101);
        assert_eq!(progress.load(Ordering::Relaxed), 101);
        cancel.store(true, Ordering::Relaxed);
        assert!(folders(&settings, &cancel, &progress).is_err());
    }

    #[test]
    fn a_lost_share_is_not_reported_as_an_empty_folder() {
        let root = paths::TestDir::new("remote-lost-share");
        let share = root.join("share");
        fs::create_dir_all(&share).unwrap();
        let mut settings = Settings {
            region: String::new(),
            remote: share.to_string_lossy().into_owned(),
            ..Settings::default()
        };
        settings.identify_folder().unwrap();
        assert!(entries(&share.join("settings"), &share).unwrap().is_none());
        fs::rename(&share, root.join("offline")).unwrap();
        assert_eq!(entries(&share.join("settings"), &share).err().unwrap(), FOLDER);
        fs::create_dir(&share).unwrap();
        assert!(folders(&settings, &AtomicBool::new(false), &AtomicU64::new(0)).is_err_and(|why| why.contains("folder changed")));
    }

    #[test]
    fn wrong_password_stops_a_large_download_early() {
        let mut plain = io::repeat(42).take(3 << 20);
        let mut encrypted = crypto::encrypt(&mut plain, 3 << 20, "synthetic original password").unwrap();
        let progress = AtomicU64::new(0);
        let mut file = disaster::temporary().unwrap();
        let settings = Settings {
            kib_per_second: 0,
            ..Settings::default()
        };
        let mut writer = Writer {
            file: &mut file,
            progress: &progress,
            cancel: &AtomicBool::new(false),
            settings: &settings,
            expected: crypto::encrypted_size(3 << 20).unwrap(),
            probe: Some("incorrect"),
            auth_failed: false,
            stage_failed: false,
        };
        assert!(io::copy(&mut encrypted, &mut writer).is_err());
        assert!(writer.auth_failed && !writer.stage_failed);
        assert!(progress.load(Ordering::Relaxed) < 2 << 20);
    }

    #[test]
    fn a_staging_write_failure_is_not_blamed_on_the_share_or_password() {
        let root = paths::TestDir::new("remote-stage-failure");
        fs::create_dir(&root).unwrap();
        let path = root.join("stage");
        fs::write(&path, b"").unwrap();
        // A read-only handle stands in for a full or failing temporary disk.
        let mut file = fs::File::open(&path).unwrap();
        let settings = Settings {
            kib_per_second: 0,
            ..Settings::default()
        };
        let mut writer = Writer {
            file: &mut file,
            progress: &AtomicU64::new(0),
            cancel: &AtomicBool::new(false),
            settings: &settings,
            expected: 100,
            probe: None,
            auth_failed: false,
            stage_failed: false,
        };
        assert!(writer.write(b"copy").is_err());
        assert!(writer.stage_failed && !writer.auth_failed);
        let mut out = crypto::Sink(&mut file, false);
        assert!(out.write_all(b"copy").is_err() && out.1);
    }

    #[test]
    fn newest_across_provider_pages_and_repeated_tokens() {
        let cancel = AtomicBool::new(false);
        let progress = AtomicU64::new(0);
        let key = |day| format!("ark/disaster/202612{day}T010000Z-0123456789abcdef0123456789abcdef/hub.zip.ashb");
        let entries = catalog("ark", &cancel, &progress, |token| {
            Ok(match token {
                None => (vec![(key(14), 100)], Some("next".to_owned())),
                Some("next") => (vec![(key(19), 500), (key(14), 100)], None),
                _ => panic!(),
            })
        })
        .unwrap();
        let page = Page::newest(entries);
        assert_eq!(page.items.len(), 2);
        assert_eq!(page.items[0].size, 500);
        assert!(catalog("ark", &cancel, &progress, |_| Ok((vec![], Some("again".into())))).is_err());
    }
}
