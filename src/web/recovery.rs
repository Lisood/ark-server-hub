//! Read-only test for an existing, owner-tagged Hub world ZIP. No extraction,
//! credentials, decryption or live-world reads. Available on headless hosts too.
use super::{lock, Engine, Reply, Server, Target, BAD_REQUEST, CONFLICT, NOT_FOUND, UNAVAILABLE};
use crate::{backup, paths};
use serde_json::{json, Value};
use std::collections::BTreeSet;
use std::fs::File;
use std::io::{self, Read};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

const ACTION: &str = "test_backup";
const TIMEOUT: Duration = Duration::from_secs(300);
const LIMIT: &str = "This archive exceeds the web test limits. Test a copy on the desktop.";
const BAD_ZIP: &str = "The ZIP is encrypted, damaged or incomplete. Choose an intact, unencrypted world backup.";
const BAD_OWNER: &str = "The backup does not match this server and map.";
const BAD_PATH: &str = "The backup contains unsafe or conflicting paths.";
const UNAVAILABLE_FILE: &str = "The backup is unavailable, linked or changed. Refresh the list and try again.";
const TIMED_OUT: &str = "The test exceeded five minutes. Test a copy on the desktop.";
const CANCELLED: &str = "Test cancelled. No files were restored.";

type Check<T> = Result<T, &'static str>;

#[derive(Clone, PartialEq)]
struct Selection {
    owner: String,
    map: String,
    dir: PathBuf,
    file: String,
}

impl Selection {
    fn new(profile: &Server, file: &str) -> Option<Self> {
        if profile.endpoint.is_empty()
            || !profile.safe_map()
            || file.len() > 255
            || !paths::valid_transfer_component(file)
            || !matches!(backup::own_file(file, &profile.map), Some((_, true)))
        {
            return None;
        }
        let dir = profile.backups_dir();
        if !dir.is_absolute()
            || dir
                .components()
                .any(|part| matches!(part, Component::ParentDir | Component::CurDir))
        {
            return None;
        }
        Some(Self {
            owner: profile.endpoint.clone(),
            map: profile.map.clone(),
            dir,
            file: file.into(),
        })
    }
}

struct Job {
    engine: Weak<Engine>,
    selection: Selection,
    id: String,
    started: Instant,
    progress: Arc<Progress>,
    finished: Option<(Instant, Check<(usize, ArchiveIdentity)>)>,
}

#[derive(Default)]
struct Progress {
    cancel: AtomicBool,
    total: AtomicUsize,
    checked: AtomicUsize,
    bytes: AtomicU64,
}

impl Progress {
    fn check(&self, started: Instant) -> Check<()> {
        if self.cancel.load(Ordering::Relaxed) {
            Err(CANCELLED)
        } else if started.elapsed() >= TIMEOUT {
            Err(TIMED_OUT)
        } else {
            Ok(())
        }
    }
}

// One worker across all web clients. Keep a few recent results for delayed polls.
// Never detach a second worker if a filesystem call stalls beyond the deadline.
static JOBS: Mutex<Vec<Job>> = Mutex::new(Vec::new());

impl Job {
    fn reply(&self, initial: bool) -> Value {
        let (status, message, files) = match self.finished.as_ref() {
            Some((_, Ok((count, _)))) => (
                "completed",
                "Owner, map save, paths, sizes and checksums passed. This does not test loading the world in ARK.",
                Some(*count),
            ),
            Some((_, Err(why))) if *why == CANCELLED => ("cancelled", CANCELLED, None),
            Some((_, Err(why))) => ("failed", *why, None),
            None if self.started.elapsed() >= TIMEOUT => ("failed", TIMED_OUT, None),
            None if self.progress.cancel.load(Ordering::Relaxed) => ("cancelling", "Cancelling the test…", None),
            None if initial => ("started", "Starting backup test…", None),
            None => ("running", "Reading the backup and checking its contents…", None),
        };
        json!({
            "id": self.selection.owner, "jobId": self.id, "status": status, "verified": files.is_some(),
            "message": message, "files": files, "totalFiles": self.progress.total.load(Ordering::Relaxed),
            "checkedFiles": self.progress.checked.load(Ordering::Relaxed),
            "expandedBytes": self.progress.bytes.load(Ordering::Relaxed)
        })
    }
}

/// Return a fresh handle only for the same, fully verified world ZIP. A later
/// unsuccessful or pending test supersedes the earlier pass. Never hold JOBS
/// while opening storage. This receipt confers no authority to restore.
pub(crate) fn verified(engine: &Engine, owner: &str, map: &str, dir: &Path, name: &str) -> Option<(File, String)> {
    let (stamp, id) = {
        let jobs = lock(&JOBS);
        let job = jobs.iter().rev().find(|job| {
            let s = &job.selection;
            std::ptr::eq(job.engine.as_ptr(), engine) && s.owner == owner && s.map == map && s.dir == dir && s.file == name
        })?;
        let (when, Ok((_, stamp))) = job.finished.as_ref()? else {
            return None;
        };
        if when.elapsed() >= TIMEOUT || job.progress.cancel.load(Ordering::Acquire) {
            return None;
        }
        (stamp.clone(), job.id.clone())
    };
    let file = open(dir, name).ok()?;
    (identity(&file).ok()? == stamp).then_some((file, id))
}

/// A newly started job that failed its post-start access check has no client to cancel it.
pub(crate) fn abandon(engine: &Arc<Engine>, id: &str) {
    let host = Arc::downgrade(engine);
    if let Some(job) = lock(&JOBS)
        .iter()
        .find(|j| j.id == id && j.engine.ptr_eq(&host) && j.finished.is_none())
    {
        job.progress.cancel.store(true, Ordering::Relaxed);
    }
}

/// An empty POST starts the test. The same authorized POST with ?job=<id>
/// reads its result only. ?cancel=<id> requests cancellation with the same scope.
/// Re-resolve the active profile even when polling.
pub(super) fn test(engine: &Arc<Engine>, index: usize, server: &Server, file: &str, query: &str) -> Reply {
    let target = Target {
        index,
        id: &server.endpoint,
        server,
    };
    let profile = engine
        .backup_profile(index, &server.endpoint)
        .map_err(|_| target.refuse(CONFLICT, "server_changed", ACTION, "Refresh the server list and try again."))?;
    let selection = Selection::new(&profile, file).ok_or_else(|| {
        target.refuse(
            BAD_REQUEST,
            "invalid_backup",
            ACTION,
            "Select a completed world backup for this server.",
        )
    })?;
    let mut jobs = lock(&JOBS);
    jobs.retain(|job| {
        job.finished
            .as_ref()
            .is_none_or(|(when, _)| when.elapsed() < Duration::from_secs(600))
    });
    let host = Arc::downgrade(engine);
    if !query.is_empty() {
        let cancel = query.strip_prefix("cancel=");
        let id = cancel
            .or_else(|| query.strip_prefix("job="))
            .filter(|id| id.len() == 16 && id.bytes().all(|c| c.is_ascii_hexdigit()))
            .ok_or_else(|| target.refuse(BAD_REQUEST, "invalid_job", ACTION, "Invalid backup test reference."))?;
        let (mut reply, receipt) = jobs
            .iter()
            .find(|job| job.id == id && job.engine.ptr_eq(&host) && job.selection == selection)
            .map(|job| {
                if cancel.is_some() && job.finished.is_none() {
                    job.progress.cancel.store(true, Ordering::Relaxed);
                }
                let receipt = job
                    .finished
                    .as_ref()
                    .and_then(|(_, result)| result.as_ref().ok())
                    .map(|(_, id)| id.clone());
                (job.reply(false), receipt)
            })
            .ok_or_else(|| {
                target.refuse(
                    NOT_FOUND,
                    "unknown_job",
                    ACTION,
                    "The test expired or the selection changed. Refresh the list.",
                )
            })?;
        // Retention can replace a ZIP under the same name between completion and
        // polling. Never wait for a slow share with the global jobs lock held.
        drop(jobs);
        if let Some(expected) = receipt {
            let now = open(&selection.dir, &selection.file).and_then(|file| identity(&file));
            if now.ok() != Some(expected) {
                reply["verified"] = json!(false);
                reply["status"] = json!("failed");
                reply["message"] = json!(UNAVAILABLE_FILE);
                reply["files"] = Value::Null;
            }
        }
        return Ok(reply);
    }
    if jobs.iter().any(|job| job.finished.is_none()) {
        return Err(target.refuse(CONFLICT, "test_busy", ACTION, "A backup test is already running. Try again later."));
    }
    let id = crate::config::new_id();
    let started = Instant::now();
    let progress = Arc::new(Progress::default());
    let job = Job {
        engine: host,
        selection: selection.clone(),
        id: id.clone(),
        started,
        progress: progress.clone(),
        finished: None,
    };
    let reply = job.reply(true);
    // Hold the jobs lock until registration, so even an immediate failure can publish its result.
    std::thread::Builder::new()
        .name("web-backup-test".into())
        .spawn(move || {
            let result = std::panic::catch_unwind(|| verify_with_progress(&selection, started, &progress)).unwrap_or(Err(BAD_ZIP));
            if let Some(job) = lock(&JOBS).iter_mut().find(|job| job.id == id) {
                let result = progress.check(started).and(result);
                job.finished = Some((Instant::now(), result));
            }
        })
        .map_err(|_| target.refuse(UNAVAILABLE, "worker_unavailable", ACTION, "Could not start the backup test."))?;
    if jobs.len() >= 16 {
        jobs.remove(0);
    }
    jobs.push(job);
    Ok(reply)
}

#[cfg(target_os = "linux")]
fn open(dir: &Path, name: &str) -> io::Result<File> {
    use std::os::{fd::AsFd, unix::fs::MetadataExt};
    let folder = crate::state_dirs::open_dir_no_symlinks(dir)?;
    let file = crate::linux::fs::open_regular(folder.as_fd(), Path::new(name))?;
    if file.metadata()?.nlink() != 1 {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    Ok(file)
}

#[cfg(windows)]
fn open(dir: &Path, name: &str) -> io::Result<File> {
    use std::os::windows::fs::OpenOptionsExt;
    // Pin the inspected parents until we have a handle on the regular file.
    let mut held = Vec::new();
    let mut cursor = PathBuf::new();
    for part in dir.components() {
        cursor.push(part);
        if let Component::Normal(_) = part {
            let folder = File::options()
                .access_mode(0x80) // FILE_READ_ATTRIBUTES
                .custom_flags(0x0200_0000 | 0x0020_0000) // BACKUP_SEMANTICS | OPEN_REPARSE_POINT
                .share_mode(1 | 2)
                .open(&cursor)?;
            let meta = folder.metadata()?;
            if !meta.is_dir() || paths::is_reparse(&meta) {
                return Err(io::ErrorKind::InvalidInput.into());
            }
            held.push(folder);
        }
    }
    let path = dir.join(name);
    let _pinned = crate::ini::open_for_verification(&path)?;
    if paths::is_linked_file(&path)? {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    // Retention may still remove the zip while we read. Recheck identity at the end.
    File::options().read(true).custom_flags(0x0020_0000).share_mode(1 | 4).open(&path)
}

type ArchiveIdentity = (paths::FileId, i64, u64);

fn identity(file: &File) -> io::Result<ArchiveIdentity> {
    Ok((paths::FileId::of(file)?, paths::change_time(file)?, file.metadata()?.len()))
}

#[cfg(test)]
fn verify(selected: &Selection, started: Instant) -> Check<usize> {
    verify_with_progress(selected, started, &Progress::default()).map(|(count, _)| count)
}

fn verify_with_progress(selected: &Selection, started: Instant, progress: &Progress) -> Check<(usize, ArchiveIdentity)> {
    progress.check(started)?;
    let source = || open(&selected.dir, &selected.file).map_err(|_| UNAVAILABLE_FILE);
    let file = source()?;
    let _read = paths::ArchiveRead::claim(&file)
        .map_err(|_| "Cannot reserve this volume for backup testing. Try again after other scans finish.")?;
    let before = identity(&file).map_err(|_| UNAVAILABLE_FILE)?;
    if before.2 > 32 << 30 {
        return Err(LIMIT);
    }
    let count = scan(file, selected, started, progress)?;
    progress.check(started)?;
    if identity(&source()?).map_err(|_| UNAVAILABLE_FILE)? != before {
        return Err(UNAVAILABLE_FILE);
    }
    Ok((count, before))
}

#[derive(serde::Deserialize)]
struct Profile {
    #[serde(default)]
    map: String,
    #[serde(default)]
    endpoint: String,
}

fn scan(file: File, selected: &Selection, started: Instant, progress: &Progress) -> Check<usize> {
    let mut zip = backup::checked_zip(file).map_err(|_| BAD_ZIP)?;
    if zip.len() > 100_000 {
        return Err(LIMIT);
    }
    if backup::owner_of(zip.comment()) != Some(selected.owner.as_str()) {
        return Err(BAD_OWNER);
    }
    progress.total.store(zip.len(), Ordering::Relaxed);
    let world = format!("{}.ark", selected.map.to_lowercase());
    let mods = format!("{}.mods", selected.map.to_lowercase());
    let mut found = false;
    let mut names = BTreeSet::new();
    let mut name_budget = 16_usize << 20;
    let mut remaining = 64_u64 << 30;
    let mut buf = [0_u8; 64 << 10];
    for index in 0..zip.len() {
        progress.check(started)?;
        let mut entry = zip.by_index(index).map_err(|_| BAD_ZIP)?;
        let name = entry.name().map_err(|_| BAD_PATH)?.replace('\\', "/").to_lowercase();
        if matches!(name.as_str(), "recovery.json" | "settings/config.json") {
            return Err(BAD_OWNER);
        }
        name_budget = name_budget.checked_sub(name.len()).ok_or(LIMIT)?;
        if !entry.is_file()
            || entry.unix_mode().is_some_and(|m| !matches!(m & 0o170_000, 0 | 0o100_000))
            || name.len() > 1024
            || !name.split('/').all(paths::valid_transfer_component)
            || !names.insert(name.clone())
        {
            return Err(BAD_PATH);
        }
        let mut left = entry.size();
        remaining = remaining.checked_sub(left).ok_or(LIMIT)?;
        let settings = name.eq_ignore_ascii_case(backup::SETTINGS_FILE);
        let manifest = !name.contains('/') && name.ends_with(".mods");
        if left > 32 << 30
            || (left > 256 << 20 && left > entry.compressed_size().saturating_mul(1000))
            || (settings && left > 16 << 20)
            || (manifest && left > 1 << 20)
        {
            return Err(LIMIT);
        }
        if name == world && left > 0 {
            found = true;
        }
        let mut bytes = Vec::new();
        // Read through EOF even after the declared length, so ZIP checks its CRC.
        loop {
            progress.check(started)?;
            let read = entry.read(&mut buf).map_err(|_| BAD_ZIP)?;
            if read == 0 {
                break;
            }
            left = left.checked_sub(read as u64).ok_or(BAD_ZIP)?;
            progress.bytes.fetch_add(read as u64, Ordering::Relaxed);
            if settings || manifest {
                bytes.extend_from_slice(&buf[..read]);
            }
        }
        if left != 0 {
            return Err(BAD_ZIP);
        }
        if settings {
            let profile: Profile = serde_json::from_slice(&bytes).map_err(|_| BAD_OWNER)?;
            if (!profile.map.is_empty() && !profile.map.eq_ignore_ascii_case(&selected.map))
                || (!profile.endpoint.is_empty() && profile.endpoint != selected.owner)
            {
                return Err(BAD_OWNER);
            }
        }
        if manifest
            && (name != mods
                || bytes.is_empty()
                || !std::str::from_utf8(&bytes).is_ok_and(|s| s.lines().all(|line| line.trim().parse::<u64>().is_ok())))
        {
            return Err("The mod list is invalid or belongs to another map.");
        }
        progress.checked.store(index + 1, Ordering::Relaxed);
    }
    if !found {
        return Err("The selected map's world save is missing or empty.");
    }
    for name in &names {
        progress.check(started)?;
        if name.match_indices('/').any(|(i, _)| names.contains(&name[..i])) {
            return Err(BAD_PATH);
        }
    }
    Ok(names.len())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use zip::write::SimpleFileOptions;

    const FILE: &str = "Island_WP_25.11.2026_13.04.00_Manual.zip";
    const OWNER: &str = "ArkServerHub backup v1 owner=profile";

    fn setup() -> (paths::TestDir, Server, Selection) {
        let root = paths::TestDir::new("hub-web-backup-test");
        let server = Server {
            map: "Island_WP".into(),
            endpoint: "profile".into(),
            folder: root.to_string_lossy().into(),
            backup_dir: root.to_string_lossy().into(),
            ..Default::default()
        };
        let selection = Selection::new(&server, FILE).unwrap();
        fs::create_dir_all(&selection.dir).unwrap();
        (root, server, selection)
    }

    #[test]
    fn requires_finished_map_zip_and_rejects_linked_files() {
        let (_root, server, s) = setup();
        for bad in [
            "../Island_WP_25.11.2026_13.04.00.zip",
            r"dir\Island_WP_25.11.2026_13.04.00.zip",
            "Other_WP_25.11.2026_13.04.00.zip",
            "Island_WP_25.11.2026_13.04.00.2.part",
            "Island_WP_25.11.2026_13.04.00.zip:x",
            "download.zip",
        ] {
            assert!(Selection::new(&server, bad).is_none());
        }
        let path = s.dir.join(FILE);
        backup::zip_of(&path, [("Island_WP.ark", "save")], Some(OWNER.into()), SimpleFileOptions::default());
        assert_eq!(verify(&s, Instant::now()), Ok(1));
        fs::hard_link(&path, s.dir.join("link.zip")).unwrap();
        assert_eq!(verify(&s, Instant::now()), Err(UNAVAILABLE_FILE));
    }

    #[test]
    fn rejects_foreign_or_untagged_archives_wrong_world_and_conflicting_paths() {
        let (_root, _, s) = setup();
        let path = s.dir.join(FILE);
        let check = |files: Vec<(&str, &str)>, owner: Option<&str>| {
            backup::zip_of(&path, files, owner.map(str::to_owned), SimpleFileOptions::default());
            verify(&s, Instant::now())
        };
        let save = ("Island_WP.ark", "save");
        assert_eq!(check(vec![save], None), Err(BAD_OWNER));
        assert_eq!(check(vec![save], Some("ArkServerHub backup v1 owner=other")), Err(BAD_OWNER));
        assert!(check(vec![("Other_WP.ark", "save")], Some(OWNER)).is_err());
        assert!(check(vec![("Island_WP.ark", "")], Some(OWNER)).is_err());
        assert_eq!(
            check(vec![save, (backup::SETTINGS_FILE, r#"{"map":"Other_WP"}"#)], Some(OWNER)),
            Err(BAD_OWNER)
        );
        assert_eq!(check(vec![save, ("island_wp.ARK", "two")], Some(OWNER)), Err(BAD_PATH));
        assert_eq!(
            check(vec![save, ("Folder/one", "child"), ("folder", "file")], Some(OWNER)),
            Err(BAD_PATH)
        );
        assert!(check(vec![save, ("Island_WP.mods", "bad")], Some(OWNER)).is_err());
        assert_eq!(check(vec![save, (r"Settings\CONFIG.JSON", "{}")], Some(OWNER)), Err(BAD_OWNER));
    }

    #[test]
    fn reads_all_entries_to_eof_and_rejects_corrupt_payloads_without_extraction() {
        let (_root, _, s) = setup();
        let path = s.dir.join(FILE);
        backup::zip_of(
            &path,
            [("Island_WP.ark", "save"), ("clusters/file", "test payload")],
            Some(OWNER.into()),
            SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored),
        );
        let progress = Progress::default();
        assert_eq!(verify_with_progress(&s, Instant::now(), &progress).unwrap().0, 2);
        assert_eq!(progress.bytes.load(Ordering::Relaxed), 16);
        assert_eq!(progress.checked.load(Ordering::Relaxed), 2);
        progress.cancel.store(true, Ordering::Relaxed);
        assert_eq!(verify_with_progress(&s, Instant::now(), &progress), Err(CANCELLED));
        assert_eq!(verify(&s, Instant::now() - TIMEOUT), Err(TIMED_OUT));
        let mut bytes = fs::read(&path).unwrap();
        let pos = bytes.windows(12).position(|part| part == b"test payload").unwrap();
        bytes[pos] ^= 1;
        fs::write(&path, &bytes).unwrap();
        assert_eq!(verify(&s, Instant::now()), Err(BAD_ZIP));
        assert_eq!(fs::read(&path).unwrap(), bytes);
        assert_eq!(fs::read_dir(&s.dir).unwrap().count(), 1);
    }

    #[test]
    fn polling_is_scoped_to_the_host_server_and_file() {
        let (_root, server, s) = setup();
        backup::zip_of(
            &s.dir.join(FILE),
            [("Island_WP.ark", "save")],
            Some(OWNER.into()),
            SimpleFileOptions::default(),
        );
        let other = Server {
            endpoint: "other".into(),
            ..server.clone()
        };
        let engine = Engine::new(
            crate::config::Config {
                servers: vec![server.clone(), other.clone()],
                no_save: true,
                ..Default::default()
            },
            false,
        );
        assert_eq!(test(&engine, 0, &server, FILE, "job=").unwrap_err().status, BAD_REQUEST);
        let _guard = lock(&super::super::BACKUP_TEST_LOCK);
        let start = test(&engine, 0, &server, FILE, "").unwrap();
        assert_eq!(start["status"], "started");
        let poll = format!("job={}", start["jobId"].as_str().unwrap());
        let cancel = poll.replace("job=", "cancel=");
        assert_eq!(test(&engine, 1, &other, FILE, &cancel).unwrap_err().status, NOT_FOUND);
        assert_eq!(
            test(&engine, 0, &server, FILE, &format!("{poll}&{cancel}")).unwrap_err().status,
            BAD_REQUEST
        );
        assert_eq!(test(&engine, 1, &other, FILE, &poll).unwrap_err().status, NOT_FOUND);
        assert_eq!(
            test(&engine, 0, &server, &FILE.replace("_Manual", ""), &poll).unwrap_err().status,
            NOT_FOUND
        );
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            let reply = test(&engine, 0, &server, FILE, &poll).unwrap();
            if reply["status"] != "running" {
                assert_eq!(reply["status"], "completed", "{reply}");
                assert_eq!(reply["verified"], true);
                assert_eq!(reply["files"], 1);
                assert_eq!(reply["totalFiles"], 1);
                assert_eq!(reply["checkedFiles"], 1);
                assert_eq!(reply["expandedBytes"], 4);
                assert_eq!(test(&engine, 0, &server, FILE, &cancel).unwrap()["status"], "completed");
                assert!(!reply.to_string().contains(FILE));
                fs::write(s.dir.join(FILE), b"changed").unwrap();
                let stale = test(&engine, 0, &server, FILE, &poll).unwrap();
                assert_eq!(stale["verified"], false);
                assert_eq!(stale["message"], UNAVAILABLE_FILE);
                assert!(stale["files"].is_null());
                break;
            }
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}
