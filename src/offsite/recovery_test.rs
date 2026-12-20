//! Offline drill. Never hand archive paths to the filesystem or deserialize live credential types.
use super::{crypto, disaster, source, Service};
use crate::{backup, config, paths};
use chrono::Local;
use ring::digest::{Context, SHA256};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeSet,
    fs::{self, File},
    io::{self, Read, Seek, Write},
    path::Path,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    thread,
};
use zeroize::Zeroizing;

const RECEIPT: &str = "last-recovery-test.json";
const STAGE: &str = "Staging failed. Check free space and permissions in the private temporary folder.";
const OPEN: &str = "Cannot open the selected file. Choose a regular local copy.";
const READ: &str = "Cannot read the selected file completely. Check that its drive or share is connected, then try again.";
const BUSY: &str = "Cannot reserve this volume for backup testing. Try again after other scans finish.";
const INTERRUPTED: &str = "The test stopped unexpectedly. Check the copy and try again.";
const CHANGED: &str = "The backup changed during the test. Choose a stable copy.";
const LIMIT: &str = "Safety limit exceeded. Choose a smaller backup or check its advertised file sizes.";
const AUTH: &str = "Authentication failed. Check the original recovery password and download the entire file again.";
const BAD_ZIP: &str = "ZIP or checksum check failed. Try a fresh download or another copy.";
const BAD_PATH: &str = "Unsafe, linked or conflicting archive paths. Choose a different copy.";
const BAD_CONFIG: &str = "Settings check failed. Choose a complete Hub settings history file.";
const BAD_HUB: &str = "Full recovery layout or platform mismatch. Use a complete copy on the original operating system.";
const BAD_DB: &str = "Database check failed. Try another recovery snapshot and check the source database.";
const BAD_WORLD: &str = "Missing or ambiguous world save. Select the matching server in Backups or choose a complete copy.";
const BAD_OWNER: &str = "Server or map mismatch. Check the selected server and the backup's origin.";
const CANCELLED: &str = "Test cancelled. No files were restored.";
type Check<T> = Result<T, &'static str>;

#[derive(Clone, Copy, Default, Serialize, Deserialize)]
enum Kind {
    #[default]
    Unknown,
    Encrypted,
    World,
    Settings,
    Disaster,
}

#[derive(Default, Serialize, Deserialize)]
pub(crate) enum Outcome {
    #[default]
    Failed,
    Verified,
    Cancelled,
    Unavailable,
}

#[derive(Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Receipt {
    #[serde(skip)]
    stamp: Option<crate::backup::ArchiveStamp>,
    time: i64,
    kind: Kind,
    sha256: Option<String>,
    outcome: Outcome,
}

impl Receipt {
    fn label(&self) -> Option<String> {
        let time = chrono::DateTime::from_timestamp(self.time, 0)?.with_timezone(&Local);
        let kind = match self.kind {
            Kind::Unknown => "File",
            Kind::Encrypted => "Encrypted file",
            Kind::World => "World",
            Kind::Settings => "Hub settings",
            Kind::Disaster => "Full Hub recovery",
        };
        let outcome = match self.outcome {
            Outcome::Verified if !matches!(self.kind, Kind::Unknown | Kind::Encrypted) => "Archive verified",
            Outcome::Verified => return None,
            Outcome::Failed => "Test failed",
            Outcome::Cancelled => "Cancelled",
            Outcome::Unavailable => "Could not test",
        };
        let id = match self.sha256.as_deref() {
            Some(hash) if hash.len() == 64 && hash.bytes().all(|b| b.is_ascii_hexdigit()) => format!("SHA-256 {hash}"),
            None if !matches!(self.outcome, Outcome::Verified) => "No fingerprint".into(),
            _ => return None,
        };
        Some(format!("{}  {kind} · {outcome} · {id}", time.format("%Y-%m-%d %H:%M")))
    }
}

pub(super) fn last_test() -> Option<String> {
    let file = source::downloaded(&config::data_dir().join(RECEIPT)).ok()?;
    if file.metadata().ok()?.len() > 1024 {
        return None;
    }
    serde_json::from_reader::<_, Receipt>(file.take(1024)).ok()?.label()
}

fn run_check(path: &Path, password: Zeroizing<String>, expected: Option<&(String, String)>, cancel: &AtomicBool) -> (Receipt, String) {
    let mut receipt = Receipt::default();
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        inspect(path, &password, expected, cancel, &mut receipt)
    }))
    .unwrap_or(Err(INTERRUPTED));
    drop(password);
    receipt.time = Local::now().timestamp();
    let details = match result {
        _ if cancelled(cancel).is_err() => {
            receipt.outcome = Outcome::Cancelled;
            CANCELLED.to_owned()
        }
        Ok(report) => {
            receipt.outcome = Outcome::Verified;
            report
        }
        Err(why) => {
            if matches!(why, STAGE | OPEN | READ | BUSY | INTERRUPTED | CHANGED) {
                receipt.outcome = Outcome::Unavailable;
            }
            why.to_owned()
        }
    };
    (receipt, details)
}

/// A connected desktop can check only a file the operator selected on this computer.
/// No Session, provider Service, persistent receipt or host-side paths enter this worker.
pub(crate) struct ClientArchiveTest {
    cancel: Arc<AtomicBool>,
    answer: std::sync::mpsc::Receiver<(Outcome, String, Option<crate::backup::ArchiveStamp>)>,
}

impl ClientArchiveTest {
    pub(crate) fn start(path: &Path, password: String, map: &str, owner: &str) -> Result<Self, String> {
        let password = Zeroizing::new(password);
        if !path.is_absolute() || map.trim().is_empty() || owner.trim().is_empty() {
            return Err("Select a downloaded file and a server with a known map and profile ID.".into());
        }
        #[cfg(windows)]
        if !matches!(path.components().next(), Some(std::path::Component::Prefix(p)) if matches!(p.kind(), std::path::Prefix::Disk(_)))
            || crate::process::on_network_drive(&path.to_string_lossy())
        {
            return Err("Download the backup to a local drive on this computer first.".into());
        }
        let expected = (map.to_owned(), owner.to_owned());
        let path = path.to_owned();
        let (send, answer) = std::sync::mpsc::channel();
        let cancel = Arc::new(AtomicBool::new(false));
        let stop = cancel.clone();
        thread::Builder::new()
            .name("client-backup-test".into())
            .spawn(move || {
                let (receipt, details) = run_check(&path, password, Some(&expected), &stop);
                let label = receipt.label().unwrap_or_default();
                let _ = send.send((receipt.outcome, format!("{label}\n{details}"), receipt.stamp));
                crate::ui::redraw::wake();
            })
            .map_err(|_| "Could not start the offline backup test. Try again.")?;
        Ok(Self { cancel, answer })
    }

    pub(crate) fn poll(&self) -> Option<(bool, String)> {
        self.poll_result()
            .map(|(outcome, detail, _)| (matches!(outcome, Outcome::Failed | Outcome::Unavailable), detail))
    }

    pub(crate) fn poll_result(&self) -> Option<(Outcome, String, Option<crate::backup::ArchiveStamp>)> {
        match self.answer.try_recv() {
            Ok(result) => Some(result),
            Err(std::sync::mpsc::TryRecvError::Empty) => None,
            Err(std::sync::mpsc::TryRecvError::Disconnected) => Some((Outcome::Unavailable, INTERRUPTED.into(), None)),
        }
    }

    pub(crate) fn cancel(&self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
}

impl Drop for ClientArchiveTest {
    fn drop(&mut self) {
        self.cancel();
    }
}

impl Service {
    pub(crate) fn cancel_recovery_test(&self) {
        if let Some(cancel) = &self.0.lock().cancel_test {
            cancel.store(true, Ordering::Relaxed);
        }
    }

    pub(crate) fn test_archive(&self, path: &Path, password: String, server: Option<&config::Server>) -> Result<(), String> {
        let password = Zeroizing::new(password);
        let mut s = self.0.lock();
        if s.closing || s.status.checking || s.active.is_some() {
            return Err("Pause uploads and wait for the current operation to finish.".into());
        }
        let expected = server.map(|s| (s.map.clone(), s.endpoint.clone()));
        let (shared, path) = (self.0.clone(), path.to_owned());
        let cancel = Arc::new(AtomicBool::new(false));
        s.cancel_test = Some(cancel.clone());
        s.recovering = true;
        s.status.checking = true;
        s.status.testing_archive = true;
        s.status.test_details = None;
        thread::spawn(move || {
            let (receipt, mut details) = run_check(&path, password, expected.as_ref(), &cancel);
            // A separate, bounded receipt also works on a fresh machine with a locked provider store.
            let dir = config::data_dir();
            let saved = serde_json::to_vec(&receipt)
                .ok()
                .is_some_and(|json| fs::create_dir_all(&dir).is_ok() && config::atomic_write(&dir.join(RECEIPT), &json).is_ok());
            if !saved {
                details.push_str(" Could not save this result. Check Hub data folder permissions.");
            }
            let mut s = shared.lock();
            s.status.last_test = receipt.label();
            s.status.test_details = Some(details);
            s.cancel_test = None;
            s.status.testing_archive = false;
            s.status.checking = false;
            s.recovering = false;
            shared.wake.notify_all();
            crate::ui::redraw::wake();
        });
        Ok(())
    }
}

fn cancelled(cancel: &AtomicBool) -> Check<()> {
    if cancel.load(Ordering::Relaxed) {
        Err(CANCELLED)
    } else {
        Ok(())
    }
}

struct Input<'a> {
    file: File,
    digest: Context,
    left: u64,
    cancel: &'a AtomicBool,
    until_check: u64,
    // Why the copy stopped, when the archive's own contents are not to blame.
    why: Option<&'static str>,
}

impl Read for Input<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        cancelled(self.cancel).map_err(io::Error::other)?;
        if self.until_check == 0 {
            self.until_check = 16 << 20;
            let needed = self.left.saturating_add(64 << 20);
            if crate::process::disk_free(&std::env::temp_dir()).is_none_or(|free| free < needed) {
                self.why = Some(STAGE);
                return Err(io::Error::other(STAGE));
            }
        }
        let n = match self.file.read(buf) {
            Ok(n) => n,
            Err(e) => {
                // A lost drive or share must never be recorded as a damaged or forged archive.
                if e.kind() != io::ErrorKind::Interrupted {
                    self.why = Some(READ);
                }
                return Err(e);
            }
        };
        if n == 0 && !buf.is_empty() && self.left != 0 {
            self.why = Some(CHANGED);
            return Err(io::Error::other(CHANGED));
        }
        let Some(left) = self.left.checked_sub(n as u64) else {
            self.why = Some(CHANGED);
            return Err(io::Error::other(CHANGED));
        };
        self.left = left;
        self.until_check = self.until_check.saturating_sub(n as u64);
        self.digest.update(&buf[..n]);
        Ok(n)
    }
}

fn inspect(path: &Path, password: &str, expected: Option<&(String, String)>, cancel: &AtomicBool, receipt: &mut Receipt) -> Check<String> {
    cancelled(cancel)?;
    let mut file = source::downloaded(path).map_err(|_| OPEN)?;
    let _read = paths::ArchiveRead::claim(&file).map_err(|_| BUSY)?;
    let size = file.metadata().map_err(|_| READ)?.len();
    let stamp = paths::change_time(&file).map_err(|_| READ)?;
    receipt.stamp = crate::backup::ArchiveStamp::read(&file).ok();
    if !(4..=256 << 30).contains(&size) {
        return Err(LIMIT);
    }
    let mut header = [0; 4];
    file.read_exact(&mut header).map_err(|_| READ)?;
    file.rewind().map_err(|_| READ)?;
    let encrypted = &header == b"ASHB" || path.extension().is_some_and(|e| e.eq_ignore_ascii_case("ashb"));
    if encrypted {
        receipt.kind = Kind::Encrypted;
    }
    // A unique, owner-only handle with no surviving pathname. Unix unlinks before the first
    // write and Windows uses delete-on-close, including on process exit. No stale path to sweep.
    let mut stage = disaster::temporary().map_err(|_| STAGE)?;
    let mut input = Input {
        file,
        digest: Context::new(&SHA256),
        left: size,
        cancel,
        until_check: 0,
        why: None,
    };
    let copied = if encrypted {
        let mut output = crypto::Sink(&mut stage, false);
        let result = crypto::decrypt(&mut input, &mut output, password);
        if output.1 {
            return Err(STAGE);
        }
        result
    } else {
        io::copy(&mut input, &mut stage).map(|_| ())
    };
    if let Some(why) = input.why {
        return Err(why);
    }
    // A copy cut short or rewritten mid-test also fails authentication. Report the change.
    if paths::change_time(&input.file).map_err(|_| READ)? != stamp
        || (copied.is_err() && input.file.metadata().map_err(|_| READ)?.len() != size)
    {
        return Err(CHANGED);
    }
    copied.map_err(|e| {
        if encrypted
            && matches!(
                e.kind(),
                io::ErrorKind::InvalidData | io::ErrorKind::InvalidInput | io::ErrorKind::UnexpectedEof
            )
        {
            AUTH
        } else {
            STAGE
        }
    })?;
    if input.left != 0 {
        return Err(CHANGED);
    }
    receipt.sha256 = Some(input.digest.finish().as_ref().iter().map(|b| format!("{b:02x}")).collect());
    // Only inspect the plaintext once decrypt has authenticated the final chunk and EOF.
    cancelled(cancel)?;
    stage.rewind().map_err(|_| STAGE)?;
    stage.read_exact(&mut header).map_err(|_| BAD_CONFIG)?;
    stage.rewind().map_err(|_| STAGE)?;
    let details = if header.starts_with(b"PK") {
        archive(stage, expected.map(|(map, owner)| Expected::Server(map, owner)), cancel, receipt)?
    } else {
        receipt.kind = Kind::Settings;
        let size = stage.metadata().map_err(|_| STAGE)?.len();
        let count = settings(read_bytes(stage, size, config::MAX_SETTINGS - 1, cancel)?)?;
        format!("Settings JSON parsed. Found {count} server profiles. No settings applied.")
    };
    let authentication = if encrypted {
        "Password and complete encrypted stream verified. "
    } else {
        ""
    };
    Ok(format!(
        "{authentication}{details} No server was started. Follow the Hub recovery guide to restore."
    ))
}

// Deserializing Config or Server here would try to unseal secrets using this machine's keys.
// Project only public fields and skip opaque credential values without opening them.
#[derive(Deserialize)]
struct Profile {
    #[serde(default)]
    map: String,
    #[serde(default)]
    endpoint: String,
    #[serde(default, rename = "name")]
    _name: String,
    #[serde(default, rename = "port")]
    _port: Option<u16>,
}

fn settings(bytes: Vec<u8>) -> Check<usize> {
    #[derive(Deserialize)]
    struct Snapshot {
        servers: Vec<Profile>,
    }
    let text = Zeroizing::new(source::settings_text(bytes).map_err(|_| BAD_CONFIG)?);
    let snapshot: Snapshot = serde_json::from_str(&text).map_err(|_| BAD_CONFIG)?;
    Ok(snapshot.servers.len())
}

fn drain(mut reader: impl Read, size: u64, mut out: impl Write, cancel: &AtomicBool) -> Check<()> {
    let mut buf = [0; 64 << 10];
    let mut left = size;
    loop {
        cancelled(cancel)?;
        let n = reader.read(&mut buf).map_err(|_| BAD_ZIP)?;
        if n == 0 {
            return if left == 0 { Ok(()) } else { Err(BAD_ZIP) };
        }
        left = left.checked_sub(n as u64).ok_or(BAD_ZIP)?;
        out.write_all(&buf[..n]).map_err(|_| STAGE)?;
    }
}

fn read_bytes(reader: impl Read, size: u64, max: u64, cancel: &AtomicBool) -> Check<Vec<u8>> {
    if size > max {
        return Err(LIMIT);
    }
    let mut bytes = Vec::with_capacity(size as usize);
    drain(reader, size, &mut bytes, cancel)?;
    Ok(bytes)
}

/// Verify a private download using the same checks as an offline recovery drill.
/// The untrusted key must agree with the actual contents before publication.
pub(super) fn verify_remote(mut file: File, kind: super::browse::Kind, original: &str, cancel: &AtomicBool) -> Check<()> {
    use super::browse::Kind as Remote;
    file.rewind().map_err(|_| STAGE)?;
    cancelled(cancel)?;
    if kind == Remote::Settings {
        let size = file.metadata().map_err(|_| STAGE)?.len();
        settings(read_bytes(file, size, config::MAX_SETTINGS - 1, cancel)?)?;
    } else {
        let mut receipt = Receipt::default();
        let expected = (kind == Remote::World).then_some(Expected::Object(original));
        archive(file, expected, cancel, &mut receipt)?;
        if !matches!(
            (kind, receipt.kind),
            (Remote::World, Kind::World) | (Remote::Disaster, Kind::Disaster)
        ) {
            return Err(BAD_ZIP);
        }
    }
    cancelled(cancel)
}

pub(super) fn verify_world(mut file: File, map: &str, endpoint: &str, cancel: &AtomicBool) -> Check<()> {
    file.rewind().map_err(|_| STAGE)?;
    let mut receipt = Receipt::default();
    archive(file, Some(Expected::Server(map, endpoint)), cancel, &mut receipt)?;
    if !matches!(receipt.kind, Kind::World) {
        return Err(BAD_WORLD);
    }
    cancelled(cancel)
}

#[derive(Clone, Copy)]
enum Expected<'a> {
    Server(&'a str, &'a str),
    // A provider listing identifies the map, but has no trusted server ID.
    Object(&'a str),
}

fn archive(file: File, expected: Option<Expected<'_>>, cancel: &AtomicBool, receipt: &mut Receipt) -> Check<String> {
    let mut zip = backup::checked_zip(file).map_err(|_| BAD_ZIP)?;
    if zip.len() > 500_000 {
        return Err(LIMIT);
    }
    let mut disaster = false;
    for entry in zip.file_names() {
        cancelled(cancel)?;
        let name = entry.map_err(|_| BAD_PATH)?;
        if name.eq_ignore_ascii_case("recovery.json") || name.replace('\\', "/").eq_ignore_ascii_case("settings/config.json") {
            disaster = true;
            break;
        }
    }
    receipt.kind = if disaster { Kind::Disaster } else { Kind::World };
    let mut world = World::default();
    let mut hub = Hub::default();
    if !zip.comment().is_empty() {
        world.owner = Some(backup::owner_of(zip.comment()).ok_or(BAD_OWNER)?.to_owned());
    }
    let mut names = BTreeSet::new();
    let mut name_budget = 64_usize << 20;
    let mut remaining = 256_u64 << 30;
    for i in 0..zip.len() {
        cancelled(cancel)?;
        let entry = zip.by_index(i).map_err(|_| BAD_ZIP)?;
        let name = entry.name().map_err(|_| BAD_PATH)?.replace('\\', "/");
        name_budget = name_budget.checked_sub(name.len()).ok_or(LIMIT)?;
        if !entry.is_file()
            || entry.unix_mode().is_some_and(|m| !matches!(m & 0o170_000, 0 | 0o100_000))
            || name.len() > 1024
            || !name.split('/').all(paths::valid_transfer_component)
            || !names.insert(name.to_lowercase())
        {
            return Err(BAD_PATH);
        }
        let size = entry.size();
        remaining = remaining.checked_sub(size).ok_or(LIMIT)?;
        if size > 64 << 30 || (size > 256 << 20 && size > entry.compressed_size().saturating_mul(1000)) {
            return Err(LIMIT);
        }
        if disaster {
            hub.entry(&name, entry, size, cancel)?;
        } else {
            world.entry(&name.to_lowercase(), entry, size, cancel)?;
        }
    }
    // A file cannot also be a parent directory, even after case and separator normalization.
    for name in &names {
        cancelled(cancel)?;
        if name.match_indices('/').any(|(i, _)| names.contains(&name[..i])) {
            return Err(BAD_PATH);
        }
    }
    let detail = if disaster { hub.finish()? } else { world.finish(expected)? };
    Ok(format!("Checked paths, sizes and checksums for {} files. {detail}", names.len()))
}

#[derive(Default)]
struct World {
    owner: Option<String>,
    map: Option<String>,
    saves: Vec<String>,
    mods: Option<String>,
    players: usize,
    tribes: usize,
    mod_saves: usize,
    clusters: usize,
}

impl World {
    fn entry(&mut self, name: &str, entry: impl Read, size: u64, cancel: &AtomicBool) -> Check<()> {
        if name.eq_ignore_ascii_case(backup::SETTINGS_FILE) {
            let bytes = Zeroizing::new(read_bytes(entry, size, 16 << 20, cancel)?);
            let profile: Profile = serde_json::from_slice(&bytes).map_err(|_| BAD_OWNER)?;
            if !profile.endpoint.is_empty() {
                if self.owner.as_ref().is_some_and(|o| *o != profile.endpoint) {
                    return Err(BAD_OWNER);
                }
                self.owner = Some(profile.endpoint);
            }
            if !profile.map.is_empty() {
                self.map = Some(profile.map.to_lowercase());
            }
            return Ok(());
        }
        if !name.contains('/') {
            if let Some(map) = name.strip_suffix(".mods") {
                let bytes = read_bytes(entry, size, 1 << 20, cancel)?;
                if self.mods.replace(map.to_owned()).is_some()
                    || bytes.is_empty()
                    || !std::str::from_utf8(&bytes).is_ok_and(|s| s.lines().all(|v| v.trim().parse::<u64>().is_ok()))
                {
                    return Err("Mod list check failed. Choose an intact world backup.");
                }
                return Ok(());
            }
            if let Some(map) = name.strip_suffix(".ark") {
                if !map.is_empty() && size > 0 {
                    self.saves.push(map.to_owned());
                }
            } else if name.ends_with(".arkprofile") && size > 0 {
                self.players += 1;
            } else if name.ends_with(".arktribe") && size > 0 {
                self.tribes += 1;
            }
        } else if size > 0 {
            if name.starts_with("clusters/") {
                self.clusters += 1;
            }
            if name.starts_with("savegames/") {
                self.mod_saves += 1;
            }
        }
        drain(entry, size, io::sink(), cancel)
    }

    fn finish(self, expected: Option<Expected<'_>>) -> Check<String> {
        let mut map = self.map.or_else(|| self.mods.clone());
        if let Some(Expected::Server(selected, owner)) = expected {
            let selected = selected.to_lowercase();
            if map.as_ref().is_some_and(|m| *m != selected) || self.owner.as_ref().is_some_and(|o| o != owner) {
                return Err(BAD_OWNER);
            }
            map = Some(selected);
        }
        let map = match (map, &self.saves[..]) {
            (Some(map), _) if self.saves.contains(&map) => map,
            (None, [one]) => one.clone(),
            _ => return Err(BAD_WORLD),
        };
        if self.mods.as_ref().is_some_and(|m| *m != map) {
            return Err(BAD_OWNER);
        }
        if let Some(Expected::Object(original)) = expected {
            if !matches!(backup::own_file(original, &map), Some((_, true))) {
                return Err(BAD_OWNER);
            }
        }
        let ownership = match (self.owner, expected) {
            (None, _) => "No owner tag.",
            (Some(_), Some(Expected::Server(..))) => "Owner matches the selected server.",
            _ => "Owner tag present. No selected server to compare.",
        };
        let mut found = Vec::new();
        let mut missing = Vec::new();
        for (name, count) in [
            ("players", self.players),
            ("tribes", self.tribes),
            ("mod list", usize::from(self.mods.is_some())),
            ("mod saves", self.mod_saves),
            ("cluster files", self.clusters),
        ] {
            if count == 0 {
                missing.push(name);
            } else {
                found.push(format!("{name} ({count})"));
            }
        }
        let mut detail = format!("World save found for {map}. {ownership}");
        if !found.is_empty() {
            detail.push_str(&format!(" Found {}.", found.join(", ")));
        }
        if !missing.is_empty() {
            detail.push_str(&format!(" Optional components absent or empty — {}.", missing.join(", ")));
        }
        Ok(detail)
    }
}

#[derive(Default)]
struct Hub {
    manifest: bool,
    config: bool,
    databases: usize,
    damaged_history: usize,
}

impl Hub {
    fn entry(&mut self, name: &str, entry: impl Read, size: u64, cancel: &AtomicBool) -> Check<()> {
        match name {
            "recovery.json" => {
                let bytes = read_bytes(entry, size, 4096, cancel)?;
                let manifest: serde_json::Value = serde_json::from_slice(&bytes).map_err(|_| BAD_HUB)?;
                if manifest["format"] != 1
                    || manifest["platform"] != std::env::consts::OS
                    || manifest["hubVersion"].as_str().is_none_or(str::is_empty)
                {
                    return Err(BAD_HUB);
                }
                self.manifest = true;
            }
            "settings/host-state.sqlite3" | "data/history.db" => {
                let mut bytes = Zeroizing::new(read_bytes(entry, size, disaster::DB_LIMIT, cancel)?);
                if bytes.len() < 100 || !bytes.starts_with(b"SQLite format 3\0") {
                    return Err(BAD_DB);
                }
                // The Hub uses SQLite's backup API for a complete, standalone snapshot. A WAL
                // marker may survive that copy. In-memory SQLite has no sidecar to open.
                if bytes[18..20] == [2, 2] {
                    bytes[18..20].copy_from_slice(&[1, 1]);
                }
                let mut db = rusqlite::Connection::open_in_memory().map_err(|_| BAD_DB)?;
                db.deserialize_read_exact(rusqlite::MAIN_DB, bytes.as_slice(), bytes.len(), true)
                    .map_err(|_| BAD_DB)?;
                db.execute_batch("PRAGMA trusted_schema=OFF; PRAGMA query_only=ON; PRAGMA temp_store=MEMORY")
                    .map_err(|_| BAD_DB)?;
                let pages: i64 = db.query_row("PRAGMA page_count", [], |row| row.get(0)).map_err(|_| BAD_DB)?;
                let page_size: i64 = db.query_row("PRAGMA page_size", [], |row| row.get(0)).map_err(|_| BAD_DB)?;
                if pages <= 0 || page_size <= 0 || pages.checked_mul(page_size) != Some(size as i64) {
                    return Err(BAD_DB);
                }
                cancelled(cancel)?;
                let check: String = db.query_row("PRAGMA quick_check(1)", [], |row| row.get(0)).map_err(|_| BAD_DB)?;
                if check != "ok" {
                    return Err(BAD_DB);
                }
                self.databases += 1;
            }
            "settings/config.json" => {
                settings(read_bytes(entry, size, config::MAX_SETTINGS - 1, cancel)?)?;
                self.config = true;
            }
            _ if name
                .strip_prefix("settings/settings-history/")
                .is_some_and(|n| !n.contains('/') && config::stamped(n, "config-").is_some()) =>
            {
                // The snapshot copies history by name, and a restore keeps the damaged file it replaced there.
                // Only the current settings above must parse.
                if settings(read_bytes(entry, size, config::MAX_SETTINGS - 1, cancel)?).is_err() {
                    self.damaged_history += 1;
                }
            }
            _ => {
                let known = name
                    .strip_prefix("settings/")
                    .is_some_and(|n| disaster::SETTINGS.contains(&n) || disaster::audit_name(n))
                    || name.strip_prefix("data/").is_some_and(|n| disaster::DATA.contains(&n));
                if !known || size >= config::MAX_SETTINGS {
                    return Err(BAD_HUB);
                }
                drain(entry, size, io::sink(), cancel)?;
            }
        }
        Ok(())
    }

    fn finish(self) -> Check<String> {
        if !self.manifest || !self.config {
            return Err(BAD_HUB);
        }
        let mut detail = format!("Recovery manifest, platform and Hub settings checked. {} of 2 optional databases present and checked. Credentials stayed sealed.", self.databases);
        if self.damaged_history > 0 {
            detail.push_str(&format!(
                " Unreadable earlier settings copies kept as they were: {}.",
                self.damaged_history
            ));
        }
        Ok(detail)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use zip::write::SimpleFileOptions;

    fn test_folder(name: &str) -> paths::TestDir {
        let root = paths::TestDir::new(name);
        fs::create_dir(&root).unwrap();
        root
    }

    fn check(path: &Path, password: &str) -> Check<String> {
        inspect(path, password, None, &AtomicBool::new(false), &mut Receipt::default())
    }

    #[test]
    fn connected_verifier_checks_the_selected_copy_against_the_host_map_and_owner() {
        let root = test_folder("hub-connected-recovery-test");
        let path = root.join("download.zip");
        backup::zip_of(
            &path,
            [("Island_WP.ark", "copy")],
            Some("ArkServerHub backup v1 owner=authorized".into()),
            SimpleFileOptions::default(),
        );
        let check = |map: &str, owner: &str| {
            let job = ClientArchiveTest::start(&path, String::new(), map, owner).unwrap();
            job.answer.recv_timeout(std::time::Duration::from_secs(15)).unwrap()
        };
        let (outcome, report, _) = check("Island_WP", "authorized");
        assert!(matches!(outcome, Outcome::Verified) && report.contains("Archive verified") && report.contains("Owner matches"));
        assert!(matches!(check("Island_WP", "other").0, Outcome::Failed));
        assert!(matches!(check("Other_WP", "authorized").0, Outcome::Failed));
        assert!(ClientArchiveTest::start(&path, String::new(), "", "authorized").is_err());
        assert!(ClientArchiveTest::start(Path::new("relative.zip"), String::new(), "Island_WP", "authorized").is_err());
        assert_eq!(fs::read_dir(&*root).unwrap().count(), 1);
        fs::remove_file(&path).unwrap();
        assert!(matches!(check("Island_WP", "authorized").0, Outcome::Unavailable));
    }

    #[test]
    fn local_settings_do_not_open_credentials_or_copy_names_to_receipts() {
        let root = test_folder("hub-offsite-drill-settings");
        let path = root.join("private-server-name.json");
        let raw = br#"{"servers":[{"map":"Island_WP","rcon_password":{"sensitive":"do not decrypt"}}]}"#;
        fs::write(&path, raw).unwrap();
        let mut receipt = Receipt::default();
        let result = inspect(&path, "", None, &AtomicBool::new(false), &mut receipt).unwrap();
        assert!(result.contains("1 server"));
        assert_eq!(receipt.sha256.as_ref().unwrap().len(), 64);
        let recorded = serde_json::to_string(&receipt).unwrap();
        for secret in ["private-server-name", "sensitive", "Island_WP", "decrypt"] {
            assert!(!recorded.contains(secret));
            assert!(!result.contains(secret));
        }
        assert_eq!(fs::read(&path).unwrap(), raw);
        for invalid in [
            r#"{"servers":[{"map":42}]}"#,
            r#"{"servers":[7]}"#,
            r#"{"servers":null}"#,
            r#"{"other":1}"#,
        ] {
            fs::write(&path, invalid).unwrap();
            assert_eq!(check(&path, ""), Err(BAD_CONFIG));
        }
    }

    #[test]
    fn a_copy_that_grows_or_cannot_be_read_is_never_blamed_on_the_archive() {
        let root = test_folder("hub-offsite-drill-source");
        let path = root.join("copy.zip");
        fs::write(&path, [7; 1000]).unwrap();
        let cancel = AtomicBool::new(false);
        let input = |file, left| Input {
            file,
            digest: Context::new(&SHA256),
            left,
            cancel: &cancel,
            until_check: u64::MAX,
            why: None,
        };
        let mut steady = input(File::open(&path).unwrap(), 1000);
        assert_eq!(io::copy(&mut steady, &mut io::sink()).unwrap(), 1000);
        assert!(steady.why.is_none() && steady.left == 0);
        let mut grown = input(File::open(&path).unwrap(), 999);
        assert!(io::copy(&mut grown, &mut io::sink()).is_err());
        assert_eq!(grown.why, Some(CHANGED));
        let mut shortened = input(File::open(&path).unwrap(), 1001);
        assert!(io::copy(&mut shortened, &mut io::sink()).is_err());
        assert_eq!(shortened.why, Some(CHANGED));
        // A write-only handle stands in for a drive or share that stops answering.
        let mut lost = input(File::create(root.join("unreadable.zip")).unwrap(), 1000);
        assert!(io::copy(&mut lost, &mut io::sink()).is_err());
        assert_eq!(lost.why, Some(READ));
    }

    #[test]
    fn authenticated_end_is_required_even_if_the_prefix_decodes() {
        let root = test_folder("hub-offsite-drill-auth");
        let path = root.join("copy.ashb");
        let body = br#"{"servers":[]}"#;
        let password = "only the original password";
        let mut cipher = Vec::new();
        crypto::encrypt(&mut &body[..], body.len() as u64, password)
            .unwrap()
            .read_to_end(&mut cipher)
            .unwrap();
        fs::write(&path, &cipher).unwrap();
        let (receipt, details) = run_check(&path, Zeroizing::new(password.to_owned()), None, &AtomicBool::new(false));
        assert!(details.contains("encrypted stream verified"));
        let expected = ring::digest::digest(&SHA256, &cipher);
        assert_eq!(receipt.sha256.as_deref(), Some(crate::secure::to_hex(expected.as_ref()).as_str()));
        assert!(matches!(receipt.kind, Kind::Settings) && matches!(receipt.outcome, Outcome::Verified));
        let mut record = serde_json::to_value(&receipt).unwrap();
        assert!(!record.to_string().contains(password));
        assert!(!record.to_string().contains("copy.ashb"));
        record["path"] = serde_json::json!("private");
        assert!(serde_json::from_value::<Receipt>(record).is_err());
        let (cancelled, details) = run_check(&path, Zeroizing::new(password.to_owned()), None, &AtomicBool::new(true));
        assert!(matches!(cancelled.outcome, Outcome::Cancelled));
        assert_eq!(details, CANCELLED);
        assert!(cancelled.sha256.is_none() && !cancelled.label().unwrap().contains("Archive verified"));
        assert_eq!(check(&path, "different password"), Err(AUTH));
        cipher.push(7);
        fs::write(&path, &cipher).unwrap();
        assert_eq!(check(&path, password), Err(AUTH));
        assert_eq!(fs::read_dir(&*root).unwrap().count(), 1);
    }

    #[test]
    fn encrypted_provider_download_requires_the_selected_map_and_complete_authentication() {
        use crate::offsite::browse::{Action, Entry, Kind as RemoteKind, Outcome as Download, Task};
        use std::time::Duration;

        // Exercise the actual provider listing, paced writer, private staging and final
        // publication. This service is never started or persisted and has no cloud target.
        let root = test_folder("hub-encrypted-provider-recovery");
        let provider = root.join("provider");
        let dir = provider.join("ark").join("worlds").join(super::super::transfer::id().unwrap());
        let downloads = root.join("downloads");
        fs::create_dir_all(&dir).unwrap();
        fs::create_dir(&downloads).unwrap();
        let source = root.join("original.zip");
        let key = dir.join("Island_WP_25.11.2026_13.04.00_Manual.zip.ashb");
        let other = dir.join("Other_WP_25.11.2026_13.04.00_Manual.zip.ashb");
        let output = downloads.join("verified.zip");
        let pass = "synthetic archive passphrase";
        let service = Service::default();
        {
            let mut state = service.0.lock();
            state.saved.settings.remote = provider.to_string_lossy().into_owned();
            state.saved.settings.region.clear();
            state.saved.settings.kib_per_second = 0;
            state.saved.secrets.password = "unrelated current upload credential".into();
        }
        // Span two encrypted chunks. A valid first chunk must never authorize a save.
        backup::zip_of(
            &source,
            [("Island_WP.ark", vec![42_u8; (1 << 20) + 1024])],
            Some("ArkServerHub backup v1 owner=synthetic".into()),
            SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored),
        );
        let original = fs::read(&source).unwrap();
        let mut cipher = Vec::new();
        crypto::encrypt(&mut original.as_slice(), original.len() as u64, pass)
            .unwrap()
            .read_to_end(&mut cipher)
            .unwrap();
        fs::write(&key, &cipher).unwrap();
        let finish = |task: &Task| task.rx.recv_timeout(Duration::from_secs(60)).unwrap();
        let list = || {
            let Download::Listed(mut page) = finish(&service.browse().unwrap()).unwrap() else {
                panic!("expected a listing")
            };
            assert_eq!(page.items.len(), 1);
            let entry = page.items.remove(0);
            assert!(entry.encrypted && entry.kind == RemoteKind::World);
            entry
        };
        let fetch = |item: &Entry, phrase: &str| {
            service
                .fetch(item.clone(), phrase.into(), Action::Save(output.clone()), false)
                .unwrap()
        };
        let empty = || {
            assert_eq!(fs::read_dir(&downloads).unwrap().count(), 0);
            assert!(!service.status().checking);
        };
        let entry = list();
        service.0.lock().saved.settings.kib_per_second = 1;
        let task = fetch(&entry, pass);
        task.cancel();
        assert!(finish(&task).is_err());
        empty();
        service.0.lock().saved.settings.kib_per_second = 0;
        let error = finish(&fetch(&entry, "incorrect synthetic phrase")).err().unwrap();
        assert!(error.contains("Authentication failed") && !error.contains(pass));
        empty();

        fs::rename(&key, &other).unwrap();
        assert_eq!(finish(&fetch(&list(), pass)).err().as_deref(), Some(BAD_OWNER));
        empty();
        fs::rename(&other, &key).unwrap();
        let mut damaged = cipher.clone();
        *damaged.last_mut().unwrap() ^= 1;
        fs::write(&key, damaged).unwrap();
        // Select the damaged revision itself so the test reaches authentication.
        assert!(finish(&fetch(&list(), pass)).err().unwrap().contains("Authentication failed"));
        empty();

        fs::write(&key, &cipher).unwrap();
        let entry = list();
        let task = fetch(&entry, pass);
        assert!(matches!(finish(&task).unwrap(), Download::Saved(_)));
        assert_eq!(task.progress.load(Ordering::Relaxed), entry.size);
        assert_eq!(fs::read(&output).unwrap(), original);
        assert!(finish(&fetch(&entry, pass)).is_err());
        assert_eq!(fs::read(&output).unwrap(), original);
        assert_eq!(fs::read(&key).unwrap(), cipher);
        assert_eq!(fs::read_dir(&downloads).unwrap().count(), 1);
        assert_eq!(service.0.lock().saved.secrets.password, "unrelated current upload credential");
    }

    #[test]
    fn world_checks_owner_map_optional_components_and_crc() {
        let root = test_folder("hub-offsite-drill-world");
        let path = root.join("world.zip");
        let options = SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
        backup::zip_of(
            &path,
            [
                ("Island_WP.ark", "the-world-save"),
                ("player.arkprofile", "player"),
                ("Island_WP.mods", "11\n22"),
                ("clusters/test/upload", "data"),
            ],
            Some("ArkServerHub backup v1 owner=owner".into()),
            options,
        );
        let verify = |map: &str, owner: &str| {
            inspect(
                &path,
                "",
                Some(&(map.to_owned(), owner.to_owned())),
                &AtomicBool::new(false),
                &mut Receipt::default(),
            )
        };
        let report = verify("Island_WP", "owner").unwrap();
        assert!(report.contains("players (1)") && report.contains("cluster files (1)") && report.contains("absent or empty — tribes"));
        assert_eq!(verify("Island_WP", "different"), Err(BAD_OWNER));
        assert!(verify("Other_WP", "owner").is_err());
        let mut bytes = fs::read(&path).unwrap();
        let pos = bytes.windows(14).position(|s| s == b"the-world-save").unwrap();
        bytes[pos] ^= 1;
        fs::write(&path, bytes).unwrap();
        assert_eq!(check(&path, ""), Err(BAD_ZIP));
    }

    #[test]
    fn archive_paths_and_stream_limits_fail_closed() {
        let root = test_folder("hub-offsite-drill-paths");
        let path = root.join("unsafe.zip");
        for name in ["../outside", "A.ARK", "a.ark/folder", "NUL", "name:stream", "/absolute", "file."] {
            backup::zip_of(&path, [("a.ark", "save"), (name, "unsafe")], None, SimpleFileOptions::default());
            assert_eq!(check(&path, ""), Err(BAD_PATH), "{name}");
        }
        let mut zip = zip::ZipWriter::new(File::create(&path).unwrap());
        zip.add_symlink("a.ark", "elsewhere", SimpleFileOptions::default()).unwrap();
        drop(zip.finish().unwrap());
        assert_eq!(check(&path, ""), Err(BAD_PATH));
        let cancel = AtomicBool::new(false);
        assert_eq!(drain(&b"long"[..], 3, io::sink(), &cancel), Err(BAD_ZIP));
        assert_eq!(drain(&b"short"[..], 6, io::sink(), &cancel), Err(BAD_ZIP));
        assert_eq!(read_bytes(io::empty(), u64::MAX, 100, &cancel), Err(LIMIT));
        cancel.store(true, Ordering::Relaxed);
        assert_eq!(inspect(&path, "", None, &cancel, &mut Receipt::default()), Err(CANCELLED));
        assert_eq!(fs::read_dir(&*root).unwrap().count(), 1);
    }

    #[test]
    fn disaster_snapshot_preserves_the_startup_review_journal_in_data() {
        let root = test_folder("hub-offsite-drill-startup");
        let data = root.join("data");
        fs::create_dir(&data).unwrap();
        fs::write(root.join("config.json"), br#"{"servers":[]}"#).unwrap();
        let journal = br#"{"version":2,"next":42,"runs":[]}"#;
        fs::write(data.join("startup-review.json"), journal).unwrap();
        let mut copy = disaster::capture(&root, &data).unwrap();
        archive(copy.try_clone().unwrap(), None, &AtomicBool::new(false), &mut Receipt::default()).unwrap();
        copy.rewind().unwrap();
        let mut zip = zip::ZipArchive::new(copy).unwrap();
        let mut restored = Vec::new();
        zip.by_name("data/startup-review.json").unwrap().read_to_end(&mut restored).unwrap();
        assert_eq!(restored, journal);
    }

    #[test]
    fn a_real_snapshot_of_an_active_wal_database_can_be_tested_without_touching_it() {
        let root = test_folder("hub-offsite-drill-wal");
        fs::write(root.join("config.json"), br#"{"servers":[]}"#).unwrap();
        let db = rusqlite::Connection::open(root.join("history.db")).unwrap();
        db.execute_batch("PRAGMA journal_mode=WAL; CREATE TABLE sample(x); INSERT INTO sample VALUES (1)")
            .unwrap();
        let copy = disaster::capture(&root, &root).unwrap();
        db.execute_batch("UPDATE sample SET x = 2").unwrap();
        let result = archive(copy, None, &AtomicBool::new(false), &mut Receipt::default());
        assert!(result.unwrap().contains("1 of 2"));
        assert_eq!(db.query_row("SELECT x FROM sample", [], |row| row.get::<_, i64>(0)).unwrap(), 2);
    }

    #[test]
    fn full_recovery_requires_matched_platform_config_and_consistent_database() {
        let root = test_folder("hub-offsite-drill-hub");
        let path = root.join("hub.zip");
        let mut db = rusqlite::Connection::open_in_memory().unwrap();
        db.execute_batch("CREATE TABLE test(x); INSERT INTO test VALUES(42)").unwrap();
        let image = db.serialize(rusqlite::MAIN_DB).unwrap();
        let manifest = serde_json::json!({"format":1,"hubVersion":"1","platform":std::env::consts::OS}).to_string();
        let config = br#"{"servers":[]}"#;
        let build = |json: &str, db: &[u8]| {
            backup::zip_of(
                &path,
                [
                    ("recovery.json", json.as_bytes()),
                    ("settings/config.json", config.as_slice()),
                    ("data/history.db", db),
                    ("settings/operators.json", b"opaque".as_slice()),
                ],
                None,
                SimpleFileOptions::default(),
            );
            check(&path, "")
        };
        assert!(build(&manifest, &image).unwrap().contains("1 of 2"));
        assert_eq!(build(&manifest, b"not a database"), Err(BAD_DB));
        assert_eq!(build(r#"{"format":1,"hubVersion":"1","platform":"foreign"}"#, &image), Err(BAD_HUB));
        backup::zip_of(
            &path,
            [
                ("recovery.json", manifest.as_str()),
                ("settings/config.json", r#"{"servers":[]}"#),
                ("settings/settings-history/config-20260131-121314.json", "broken"),
            ],
            None,
            SimpleFileOptions::default(),
        );
        assert!(check(&path, "")
            .unwrap()
            .contains("Unreadable earlier settings copies kept as they were: 1."));
        backup::zip_of(
            &path,
            [("recovery.json", manifest.as_str()), ("settings/config.json", "broken")],
            None,
            SimpleFileOptions::default(),
        );
        assert_eq!(check(&path, ""), Err(BAD_CONFIG));
        backup::zip_of(
            &path,
            [("Island_WP.ark", "save"), (r"Settings\CONFIG.JSON", "{}")],
            None,
            SimpleFileOptions::default(),
        );
        assert_eq!(check(&path, ""), Err(BAD_HUB));
        backup::zip_of(&path, [("recovery.json", manifest)], None, SimpleFileOptions::default());
        assert_eq!(check(&path, ""), Err(BAD_HUB));
    }

    #[test]
    fn a_snapshot_made_beside_a_damaged_earlier_settings_copy_passes_its_own_check() {
        let root = test_folder("hub-offsite-drill-damaged-history");
        let history = root.join(config::COPIES_FOLDER);
        fs::create_dir(&history).unwrap();
        fs::write(root.join("config.json"), br#"{"servers":[]}"#).unwrap();
        // What restoring over a damaged settings file leaves in the history.
        fs::write(history.join("config-20260131-121314.json"), b"{\"servers\":[").unwrap();
        let snapshot = disaster::capture(&root, &root).unwrap();
        let report = archive(snapshot, None, &AtomicBool::new(false), &mut Receipt::default()).unwrap();
        assert!(report.contains("kept as they were: 1."), "{report}");
    }
}
