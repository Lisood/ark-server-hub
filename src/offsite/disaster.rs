//! Local Hub recovery material. Only the encrypted upload path may consume this file.
use super::source;
use crate::{config, paths};
use rusqlite::{backup::Backup, backup::StepResult, Connection, OpenFlags};
use std::{
    fs::{self, File},
    io::{self, Read, Seek, Write},
    path::Path,
    time::Duration,
};
use zip::{write::SimpleFileOptions, ZipWriter};

pub(super) const SETTINGS: &[&str] = &[
    "config.json",
    "remote-hosts.json",
    "remote-drafts.json",
    "host.json",
    "host-revision.key",
    "operators.json",
    "web-certificate.json",
    "host-audit.jsonl",
];
pub(super) const DATA: &[&str] = &[
    "notices.json",
    "startup-history.json",
    "startup-review.json",
    "status_board.json",
    #[cfg(target_os = "linux")]
    "root-identities.json",
    #[cfg(target_os = "linux")]
    crate::state_dirs::SEALING_KEY,
];
pub(super) const DB_LIMIT: u64 = 128 << 20;
const UNSAFE: &str = "A Hub recovery file is linked or inaccessible. Check the settings and data folders.";
const CHANGED: &str = "Hub files changed during the recovery backup. Try again when the Hub is quieter.";
const WRITE: &str = "Could not create a private recovery archive. Check temporary storage space and permissions.";
const DATABASE: &str = "A Hub database could not be copied safely. Check database health and retry when the Hub is quieter.";

pub(super) fn temporary() -> io::Result<File> {
    let path = std::env::temp_dir().join(format!("ark-hub-{}.part", config::new_id()));
    #[cfg(windows)]
    {
        crate::backup::private_archive::temporary(&path)
    }
    #[cfg(unix)]
    {
        let file = crate::backup::protected_file(&path)?;
        fs::remove_file(&path)?;
        Ok(file)
    }
}

fn start(zip: &mut ZipWriter<File>, name: &str, bytes: u64) -> Result<(), String> {
    // Recheck as the ZIP grows, leaving room for central directory records and Hub writes.
    if crate::process::disk_free(&std::env::temp_dir()).is_some_and(|free| free < bytes.saturating_add(64 << 20)) {
        return Err("Free more temporary disk space before creating a Hub recovery backup.".into());
    }
    // Avoid a second memory-sized buffer and CPU-intensive compression while games are running.
    let options = SimpleFileOptions::default()
        .compression_method(zip::CompressionMethod::Stored)
        .unix_permissions(0o600);
    zip.start_file(name, options).map_err(|_| WRITE.into())
}

fn check_dir(dir: &Path) -> Result<(), String> {
    if !dir.is_absolute() || dir.components().any(|c| c == std::path::Component::ParentDir) {
        return Err(UNSAFE.into());
    }
    for part in dir.ancestors() {
        let meta = fs::symlink_metadata(part).map_err(|_| UNSAFE)?;
        if !meta.is_dir() || paths::is_reparse(&meta) {
            return Err(UNSAFE.into());
        }
    }
    Ok(())
}

fn exists(path: &Path) -> Result<bool, String> {
    match fs::symlink_metadata(path) {
        Ok(m) if m.is_file() && !paths::is_reparse(&m) && !paths::is_linked_file(path).map_err(|_| UNSAFE)? => Ok(true),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        _ => Err(UNSAFE.into()),
    }
}

fn copy_file(zip: &mut ZipWriter<File>, dir: &Path, section: &str, name: &str) -> Result<(), String> {
    let mut file = source::open_live(dir, name).map_err(|_| UNSAFE)?;
    let size = file.metadata().map_err(|_| UNSAFE)?.len();
    if size >= config::MAX_SETTINGS {
        return Err("A Hub recovery file exceeds the 150 MiB per-file limit.".into());
    }
    let stamp = paths::change_time(&file).map_err(|_| UNSAFE)?;
    // The live audit log is append-only until rotation. Freeze a whole-record
    // prefix and let new activity continue while the rest of the Hub is captured.
    let audit = name == "host-audit.jsonl";
    if audit && size > 0 {
        let mut last = [0u8];
        file.seek(io::SeekFrom::Start(size - 1)).map_err(|_| CHANGED)?;
        file.read_exact(&mut last).map_err(|_| CHANGED)?;
        if last != [b'\n'] {
            return Err(CHANGED.into());
        }
        file.rewind().map_err(|_| CHANGED)?;
    }
    start(zip, &format!("{section}/{name}"), size)?;
    let copied = io::copy(&mut Read::by_ref(&mut file).take(size), zip).map_err(|_| WRITE)?;
    let after = file.metadata().map_err(|_| CHANGED)?.len();
    if copied != size || after < size || (!audit && (after != size || paths::change_time(&file).map_err(|_| CHANGED)? != stamp)) {
        return Err(CHANGED.into());
    }
    Ok(())
}

/// Never copy a live DB or its WAL directly. A single read transaction fixes the page count
/// before allocating, and a busy source fails promptly rather than retrying indefinitely.
fn database(zip: &mut ZipWriter<File>, dir: &Path, section: &str, name: &str) -> Result<(), String> {
    let db = dir.join(name);
    if !exists(&db)? {
        return Ok(());
    }
    for suffix in ["-wal", "-shm", "-journal"] {
        exists(&dir.join(format!("{name}{suffix}")))?;
    }
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW;
    let input = Connection::open_with_flags(&db, flags).map_err(|_| DATABASE)?;
    input.busy_timeout(Duration::from_millis(300)).map_err(|_| DATABASE)?;
    input.execute_batch("PRAGMA trusted_schema=OFF; BEGIN").map_err(|_| DATABASE)?;
    let pages: i64 = input.query_row("PRAGMA page_count", [], |row| row.get(0)).map_err(|_| DATABASE)?;
    let size: i64 = input.query_row("PRAGMA page_size", [], |row| row.get(0)).map_err(|_| DATABASE)?;
    if pages <= 0 || size <= 0 {
        return Err(DATABASE.into());
    }
    let (pages, size) = (pages as u64, size as u64);
    if pages.saturating_mul(size) > DB_LIMIT {
        return Err("A Hub database exceeds the 128 MiB recovery limit. No archive was uploaded.".into());
    }
    let mut snapshot = Connection::open_in_memory().map_err(|_| DATABASE)?;
    {
        let backup = Backup::new(&input, &mut snapshot).map_err(|_| DATABASE)?;
        if !matches!(backup.step(-1), Ok(StepResult::Done)) {
            return Err(DATABASE.into());
        }
    }
    drop(input);
    snapshot.execute_batch("PRAGMA trusted_schema=OFF").map_err(|_| DATABASE)?;
    let integrity: String = snapshot
        .query_row("PRAGMA quick_check(1)", [], |row| row.get(0))
        .map_err(|_| DATABASE)?;
    if integrity != "ok" {
        return Err(DATABASE.into());
    }
    let bytes = snapshot.serialize(rusqlite::MAIN_DB).map_err(|_| DATABASE)?;
    if bytes.len() as u64 != pages * size {
        return Err(DATABASE.into());
    }
    start(zip, &format!("{section}/{name}"), bytes.len() as u64)?;
    zip.write_all(&bytes).map_err(|_| WRITE.into())
}

/// This flat enumeration is restricted to two families of names generated by the Hub.
fn copies(zip: &mut ZipWriter<File>, dir: &Path, section: &str, accept: impl Fn(&str) -> bool, max: usize) -> Result<(), String> {
    let mut count = 0;
    for entry in fs::read_dir(dir).map_err(|_| UNSAFE)? {
        let name = entry.map_err(|_| UNSAFE)?.file_name();
        let Some(name) = name.to_str().filter(|name| accept(name)) else {
            continue;
        };
        count += 1;
        if count > max {
            return Err("Too many Hub history or audit files. Review local retention before trying again.".into());
        }
        copy_file(zip, dir, section, name)?;
    }
    Ok(())
}

pub(super) fn capture(settings: &Path, data: &Path) -> Result<File, String> {
    check_dir(settings)?;
    check_dir(data)?;
    let mut zip = ZipWriter::new(temporary().map_err(|_| WRITE)?);
    let audit_stamp = || -> Result<_, String> {
        if !exists(&settings.join("host-audit.jsonl"))? {
            return Ok(None);
        }
        let file = source::open_live(settings, "host-audit.jsonl").map_err(|_| UNSAFE)?;
        Ok(Some(paths::FileId::of(&file).map_err(|_| UNSAFE)?))
    };
    let audit_before = audit_stamp()?;
    for (dir, section, names) in [(settings, "settings", SETTINGS), (data, "data", DATA)] {
        for &name in names {
            if exists(&dir.join(name))? {
                copy_file(&mut zip, dir, section, name)?;
            } else if name == "config.json" {
                return Err("Save Hub settings before creating a recovery backup.".into());
            }
        }
    }
    let history = settings.join(config::COPIES_FOLDER);
    match fs::symlink_metadata(&history) {
        Ok(meta) if meta.is_dir() && !paths::is_reparse(&meta) => {
            copies(
                &mut zip,
                &history,
                "settings/settings-history",
                |name| config::stamped(name, "config-").is_some(),
                128,
            )?;
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        _ => return Err(UNSAFE.into()),
    }
    copies(&mut zip, settings, "settings", audit_name, 16)?;
    database(&mut zip, settings, "settings", "host-state.sqlite3")?;
    if audit_before != audit_stamp()? {
        return Err(CHANGED.into());
    }
    database(&mut zip, data, "data", "history.db")?;
    start(&mut zip, "recovery.json", 1024)?;
    let manifest = serde_json::json!({"format": 1, "hubVersion": env!("CARGO_PKG_VERSION"), "platform": std::env::consts::OS});
    zip.write_all(manifest.to_string().as_bytes()).map_err(|_| WRITE)?;
    let mut file = zip.finish().map_err(|_| WRITE)?;
    file.rewind().map_err(|_| WRITE)?;
    Ok(file)
}

pub(super) fn audit_name(name: &str) -> bool {
    name.strip_prefix("host-audit.")
        .and_then(|s| s.strip_suffix(".jsonl"))
        .is_some_and(|s| s.len() == 20 && s.bytes().all(|b| b.is_ascii_digit()))
}

pub(super) fn create() -> Result<File, String> {
    capture(&config::Config::folder(), &config::data_dir())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn live_audit_snapshot_requires_a_complete_record() {
        let root = paths::TestDir::new("offsite-audit");
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join("config.json"), br#"{"servers":[]}"#).unwrap();
        let path = root.join("host-audit.jsonl");
        fs::write(&path, b"{\"event\":").unwrap();
        assert!(capture(&root, &root).is_err());
        fs::write(&path, b"{\"event\":1}\n").unwrap();
        let mut archive = zip::ZipArchive::new(capture(&root, &root).unwrap()).unwrap();
        let mut line = String::new();
        archive
            .by_name("settings/host-audit.jsonl")
            .unwrap()
            .read_to_string(&mut line)
            .unwrap();
        assert_eq!(line, "{\"event\":1}\n");
    }

    #[test]
    fn recovery_snapshot_restores_committed_wal_data_and_only_known_hub_files() {
        let root = paths::TestDir::new("hub-offsite-recovery");
        let settings = root.join("settings");
        let data = root.join("data");
        let history = settings.join(config::COPIES_FOLDER);
        fs::create_dir_all(&history).unwrap();
        fs::create_dir(&data).unwrap();
        fs::write(settings.join("config.json"), br#"{"servers":[]}"#).unwrap();
        fs::write(settings.join("operators.json"), b"synthetic").unwrap();
        fs::write(settings.join("host-audit.00000000000000000001.jsonl"), b"record").unwrap();
        fs::write(settings.join("host-audit.other.jsonl"), b"unrelated").unwrap();
        fs::write(history.join("config-20260131-121314.json"), b"older").unwrap();
        fs::write(history.join("other.json"), b"unrelated").unwrap();
        fs::write(data.join("random.key"), b"unrelated").unwrap();
        fs::write(data.join("extra.exe"), b"unrelated").unwrap();
        let db = Connection::open(data.join("history.db")).unwrap();
        db.execute_batch("PRAGMA journal_mode=WAL; CREATE TABLE sample(id INTEGER); INSERT INTO sample VALUES (42);")
            .unwrap();
        let mut file = capture(&settings, &data).unwrap();
        assert_eq!(file.stream_position().unwrap(), 0);
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let meta = file.metadata().unwrap();
            assert_eq!(meta.nlink(), 0);
            assert_eq!(meta.mode() & 0o077, 0);
        }
        #[cfg(windows)]
        crate::backup::private_archive::verify(&file).unwrap();
        db.execute_batch("UPDATE sample SET id=7;").unwrap();
        let mut archive = zip::ZipArchive::new(file).unwrap();
        for name in [
            "settings/config.json",
            "settings/operators.json",
            "settings/settings-history/config-20260131-121314.json",
            "settings/host-audit.00000000000000000001.jsonl",
            "recovery.json",
            "data/history.db",
        ] {
            assert!(archive.by_name(name).is_ok(), "{name}");
        }
        assert_eq!(archive.len(), 6);
        let copy = data.join("restored.db");
        io::copy(&mut archive.by_name("data/history.db").unwrap(), &mut File::create(&copy).unwrap()).unwrap();
        let restored = Connection::open(copy).unwrap();
        assert_eq!(
            restored.query_row("SELECT id FROM sample", [], |row| row.get::<_, i32>(0)).unwrap(),
            42
        );
    }

    #[test]
    fn missing_config_linked_credentials_and_invalid_databases_fail_closed() {
        let root = paths::TestDir::new("hub-offsite-refuse");
        fs::create_dir_all(&root).unwrap();
        assert!(capture(&root, &root).is_err());
        fs::write(root.join("config.json"), br#"{"servers":[]}"#).unwrap();
        let key = root.join("host-revision.key");
        fs::hard_link(root.join("config.json"), &key).unwrap();
        assert_eq!(capture(&root, &root).unwrap_err(), UNSAFE);
        fs::remove_file(key).unwrap();
        fs::write(root.join("host-state.sqlite3"), b"private text").unwrap();
        assert_eq!(capture(&root, &root).unwrap_err(), DATABASE);
    }
}
