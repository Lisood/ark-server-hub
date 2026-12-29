//! Durable host state and startup recovery.

use std::{
    fs::{self, File, OpenOptions},
    io::{self, Read},
    path::{Path, PathBuf},
};

use rusqlite::{params, Connection, OpenFlags, OptionalExtension, TransactionBehavior};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::{
    error::{ErrorCode, HostError},
    Clock,
};

const DB: &str = "host-state.sqlite3";
const BACKUP: &str = "host-state.backup.sqlite3";
const BACKUP_TEMP: &str = "host-state.backup.tmp";
const RESTORE_TEMP: &str = "host-state.restore.tmp";
const HOLD: &str = "host-state.automation-held";
const VERSION: i64 = 1;
const MAX_BYTES: u32 = 256 * 1024 * 1024;

const ADDITIVE_SCHEMA: &str = "
    CREATE TABLE IF NOT EXISTS cluster_standards (
        scope TEXT PRIMARY KEY NOT NULL,
        record TEXT NOT NULL
    );
    CREATE TABLE IF NOT EXISTS job_origins (
        job TEXT PRIMARY KEY NOT NULL,
        caller TEXT NOT NULL,
        operation TEXT NOT NULL
    );
    CREATE TRIGGER IF NOT EXISTS forget_job_origin AFTER DELETE ON jobs
    BEGIN
        DELETE FROM job_origins WHERE job = OLD.id;
    END;
    CREATE TABLE IF NOT EXISTS job_messages (
        job TEXT PRIMARY KEY NOT NULL,
        message TEXT NOT NULL
    );
    CREATE TRIGGER IF NOT EXISTS forget_job_message AFTER DELETE ON jobs
    BEGIN
        DELETE FROM job_messages WHERE job = OLD.id;
    END;
    CREATE TABLE IF NOT EXISTS questions (
        id TEXT PRIMARY KEY NOT NULL,
        server TEXT NOT NULL,
        choices TEXT NOT NULL,
        timeout_default TEXT NOT NULL,
        deadline_ms INTEGER NOT NULL,
        started_by TEXT NOT NULL,
        answer_choice TEXT,
        answer_operator TEXT,
        answered_at_ms INTEGER,
        CHECK ((answer_choice IS NULL) = (answered_at_ms IS NULL))
    );

    CREATE TABLE IF NOT EXISTS question_notices (
        ordinal INTEGER PRIMARY KEY,
        question_id TEXT NOT NULL UNIQUE,
        server TEXT NOT NULL,
        choice TEXT NOT NULL,
        operator TEXT,
        answered_at_ms INTEGER NOT NULL
    );

    CREATE TABLE IF NOT EXISTS intents (
        id TEXT PRIMARY KEY NOT NULL,
        kind TEXT NOT NULL,
        profile_id TEXT,
        payload TEXT NOT NULL,
        created_ms INTEGER NOT NULL,
        updated_ms INTEGER NOT NULL
    );
    CREATE INDEX IF NOT EXISTS intents_by_kind ON intents (kind, created_ms, id);

    CREATE TABLE IF NOT EXISTS audit_pending (
        ordinal INTEGER PRIMARY KEY,
        at_ms INTEGER NOT NULL,
        outcome TEXT NOT NULL,
        event TEXT NOT NULL
    );
";

const SCHEMA: &str = "
    CREATE TABLE IF NOT EXISTS requests (
        ordinal INTEGER PRIMARY KEY,
        id TEXT NOT NULL UNIQUE,
        caller TEXT NOT NULL,
        host TEXT NOT NULL,
        operation TEXT NOT NULL,
        digest TEXT NOT NULL,
        finished_ms INTEGER,
        result TEXT,
        CHECK ((finished_ms IS NULL) = (result IS NULL))
    );
    CREATE INDEX IF NOT EXISTS finished_requests ON requests (finished_ms, ordinal) WHERE finished_ms IS NOT NULL;

    CREATE TABLE IF NOT EXISTS jobs (
        id TEXT PRIMARY KEY NOT NULL,
        host_id TEXT NOT NULL,
        state TEXT NOT NULL,
        cancellable INTEGER NOT NULL,
        created_ms INTEGER NOT NULL,
        updated_ms INTEGER NOT NULL
    );

    CREATE TABLE IF NOT EXISTS audit_tail (
        singleton INTEGER PRIMARY KEY CHECK (singleton = 1),
        sequence INTEGER NOT NULL,
        hash TEXT NOT NULL
    );
";

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PersistedIntent {
    pub id: String,
    pub kind: String,
    pub profile_id: Option<String>,
    pub payload: Value,
    pub created_ms: i64,
    pub updated_ms: i64,
}

#[derive(Debug, Default)]
pub struct StartupReport {
    pub damaged_file: Option<PathBuf>,
    pub restored_backup: bool,
    pub jobs_marked_unknown: usize,
    pub automation_held: bool,
}

/// The host owns one state store. SQLite transactions serialize request and job updates.
pub struct HostState {
    dir: PathBuf,
    pub(super) db: Connection,
}

impl HostState {
    pub fn open(dir: &Path, clock: &dyn Clock) -> Result<(Self, StartupReport), HostError> {
        Self::open_with_limit(dir, clock, MAX_BYTES)
    }

    fn open_with_limit(dir: &Path, clock: &dyn Clock, max_bytes: u32) -> Result<(Self, StartupReport), HostError> {
        let path = dir.join(DB);
        let existing = path.try_exists().map_err(state_io)?;
        let backup = dir.join(BACKUP);
        let backup_exists = backup.try_exists().map_err(state_io)?;
        let healthy = existing && (!backup_exists || fs::metadata(&path).map_err(state_io)?.len() != 0) && check_database(&path, true)?;
        let mut report = StartupReport {
            automation_held: dir.join(HOLD).try_exists().map_err(state_io)?,
            ..StartupReport::default()
        };
        if !healthy && (existing || backup_exists || report.automation_held) {
            let restore_backup = backup_exists && check_database(&backup, false)?;
            let now = clock.now_ms();

            // A separate marker survives interruption between quarantining and publishing the database.
            File::create(dir.join(HOLD)).and_then(|file| file.sync_all()).map_err(state_io)?;
            sync_directory(dir).map_err(state_io)?;
            report.automation_held = true;
            if existing {
                report.damaged_file = Some(quarantine(dir, now).map_err(state_io)?);
            }

            let staging = dir.join(RESTORE_TEMP);
            remove_if_present(&staging).map_err(state_io)?;
            remove_if_present(&dir.join(format!("{RESTORE_TEMP}-journal"))).map_err(state_io)?;
            if restore_backup {
                fs::copy(backup, &staging).map_err(state_io)?;
            }
            let mut staged = Self::connect(dir, &staging, max_bytes)?;
            report.jobs_marked_unknown = staged.mark_unfinished_unknown(clock)?;
            if let Some(damaged) = &report.damaged_file {
                report.jobs_marked_unknown += salvage_jobs(&mut staged.db, damaged, now)?;
            }
            drop(staged);
            publish(&staging, &path, dir).map_err(state_io)?;
            report.restored_backup = restore_backup;
        } else if !existing {
            fs::create_dir_all(dir).map_err(state_io)?;
        }

        Ok((Self::connect(dir, &path, max_bytes)?, report))
    }

    fn connect(dir: &Path, path: &Path, max_bytes: u32) -> Result<Self, HostError> {
        // Disable URI interpretation so the filename bound to VACUUM INTO stays a literal path.
        let mut db =
            Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_CREATE).map_err(state_sql)?;
        let version = db.pragma_query_value(None, "user_version", |r| r.get(0)).map_err(state_sql)?;
        check_version(version)?;
        db.pragma_update(None, "synchronous", "FULL").map_err(state_sql)?;
        let page_size: u32 = db.pragma_query_value(None, "page_size", |r| r.get(0)).map_err(state_sql)?;
        let max_pages = max_bytes.saturating_sub(1) / page_size;
        let actual: u32 = db
            .pragma_update_and_check(None, "max_page_count", max_pages, |r| r.get(0))
            .map_err(state_sql)?;
        if max_pages == 0 || actual > max_pages {
            return Err(HostError::new(ErrorCode::StateFull, "Host state exceeds its storage limit"));
        }
        if version == 0 {
            let tx = db.transaction().map_err(state_sql)?;
            tx.execute_batch(SCHEMA).map_err(state_sql)?;
            tx.execute_batch(ADDITIVE_SCHEMA).map_err(state_sql)?;
            tx.pragma_update(None, "user_version", VERSION).map_err(state_sql)?;
            tx.commit().map_err(state_sql)?;
        } else {
            let existing: i64 = db
                .query_row(
                    "SELECT count(*) FROM sqlite_schema WHERE type='table'
                     AND name IN ('questions', 'question_notices', 'intents', 'audit_pending', 'job_origins', 'cluster_standards',
                     'job_messages')",
                    [],
                    |r| r.get(0),
                )
                .map_err(state_sql)?;
            if existing < 7 {
                let tx = db.transaction().map_err(state_sql)?;
                tx.execute_batch(ADDITIVE_SCHEMA).map_err(state_sql)?;
                tx.commit().map_err(state_sql)?;
            }
        }
        Ok(Self {
            dir: dir.to_path_buf(),
            db,
        })
    }

    pub fn backup(&self) -> Result<(), HostError> {
        let staging = self.dir.join(BACKUP_TEMP);
        remove_if_present(&staging).map_err(state_io)?;
        if let Some(name) = staging.to_str() {
            self.db.execute("VACUUM INTO ?1", [name]).map_err(state_sql)?;
        } else {
            self.backup_non_utf8(&staging)?;
        }
        publish(&staging, &self.dir.join(BACKUP), &self.dir).map_err(state_io)
    }

    fn backup_non_utf8(&self, staging: &Path) -> Result<(), HostError> {
        #[cfg(target_os = "linux")]
        {
            use std::os::fd::AsRawFd;
            if let Ok(dir_file) = File::open(&self.dir) {
                let proc_path = format!("/proc/self/fd/{}/{BACKUP_TEMP}", dir_file.as_raw_fd());
                if self.db.execute("VACUUM INTO ?1", [&proc_path]).is_ok() && staging.try_exists().unwrap_or(false) {
                    return Ok(());
                }
                let _ = remove_if_present(staging);
            }
        }
        let temp_parent = utf8_temp_dir()?;
        let nonce = super::hex(&crate::secure::random_bytes(16));
        let temp_dir = temp_parent.join(format!("arkhub-state-backup-{nonce}"));
        create_private_dir(&temp_dir).map_err(state_io)?;
        let temp_file = temp_dir.join(BACKUP_TEMP);
        let result = (|| -> Result<(), HostError> {
            let temp_name = temp_file
                .to_str()
                .ok_or_else(|| HostError::new(ErrorCode::StateUnavailable, "Host state staging path is not UTF-8"))?;
            self.db.execute("VACUUM INTO ?1", [temp_name]).map_err(state_sql)?;
            copy_private_file(&temp_file, staging).map_err(state_io)?;
            Ok(())
        })();
        let _ = remove_if_present(&temp_file);
        let _ = fs::remove_dir(&temp_dir);
        if result.is_err() {
            let _ = remove_if_present(staging);
        }
        result
    }

    /// Call after an administrator confirms that automatic actions may resume.
    pub fn clear_automation_hold(&self) -> Result<(), HostError> {
        remove_if_present(&self.dir.join(HOLD)).map_err(state_io)?;
        sync_directory(&self.dir).map_err(state_io)
    }

    pub(super) fn audit_tail(&self) -> Result<Option<(i64, String)>, HostError> {
        self.db
            .query_row("SELECT sequence, hash FROM audit_tail", [], |r| Ok((r.get(0)?, r.get(1)?)))
            .optional()
            .map_err(state_sql)
    }

    pub(super) fn set_audit_tail(&self, sequence: i64, hash: &str) -> Result<(), HostError> {
        self.db
            .execute(
                "INSERT INTO audit_tail (singleton, sequence, hash) VALUES (1, ?1, ?2)
             ON CONFLICT(singleton) DO UPDATE SET sequence=excluded.sequence, hash=excluded.hash",
                params![sequence, hash],
            )
            .map_err(state_sql)?;
        Ok(())
    }

    pub(super) fn push_pending_audit(&self, at_ms: i64, outcome: &str, event_json: &str) -> Result<i64, HostError> {
        self.db
            .execute(
                "INSERT INTO audit_pending (at_ms, outcome, event) VALUES (?1, ?2, ?3)",
                params![at_ms, outcome, event_json],
            )
            .map_err(state_sql)?;
        Ok(self.db.last_insert_rowid())
    }

    pub(super) fn load_pending_audit(&self) -> Result<Vec<(i64, i64, String, String)>, HostError> {
        let mut stmt = self
            .db
            .prepare("SELECT ordinal, at_ms, outcome, event FROM audit_pending ORDER BY ordinal ASC")
            .map_err(state_sql)?;
        let rows = stmt
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)))
            .map_err(state_sql)?;
        rows.collect::<Result<Vec<_>, _>>().map_err(state_sql)
    }

    pub(super) fn delete_pending_audit(&self, ordinal: i64) -> Result<(), HostError> {
        self.db
            .execute("DELETE FROM audit_pending WHERE ordinal=?1", [ordinal])
            .map_err(state_sql)?;
        Ok(())
    }

    pub fn save_intent(
        &mut self,
        id: &str,
        kind: &str,
        profile_id: Option<&str>,
        payload: &Value,
        clock: &dyn Clock,
    ) -> Result<PersistedIntent, HostError> {
        let now = clock.now_ms();
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(state_sql)?;
        tx.execute(
            "INSERT INTO intents (id, kind, profile_id, payload, created_ms, updated_ms)
             VALUES (?1, ?2, ?3, ?4, ?5, ?5)
             ON CONFLICT(id) DO UPDATE SET
                kind=excluded.kind,
                profile_id=excluded.profile_id,
                payload=excluded.payload,
                updated_ms=excluded.updated_ms",
            params![id, kind, profile_id, payload.to_string(), now],
        )
        .map_err(state_sql)?;
        let saved = tx
            .query_row(
                "SELECT id, kind, profile_id, payload, created_ms, updated_ms FROM intents WHERE id=?1",
                [id],
                intent_row,
            )
            .map_err(state_sql)?;
        tx.commit().map_err(state_sql)?;
        saved
    }

    pub fn intent(&self, id: &str) -> Result<Option<PersistedIntent>, HostError> {
        self.db
            .query_row(
                "SELECT id, kind, profile_id, payload, created_ms, updated_ms FROM intents WHERE id=?1",
                [id],
                intent_row,
            )
            .optional()
            .map_err(state_sql)?
            .transpose()
    }

    pub fn load_intents(&self, kind: Option<&str>) -> Result<Vec<PersistedIntent>, HostError> {
        if let Some(kind) = kind {
            let mut stmt = self
                .db
                .prepare(
                    "SELECT id, kind, profile_id, payload, created_ms, updated_ms
                     FROM intents WHERE kind=?1 ORDER BY created_ms ASC, id ASC",
                )
                .map_err(state_sql)?;
            let rows = stmt.query_map([kind], intent_row).map_err(state_sql)?;
            let mut out = Vec::new();
            for row in rows {
                out.push(row.map_err(state_sql)??);
            }
            Ok(out)
        } else {
            let mut stmt = self
                .db
                .prepare(
                    "SELECT id, kind, profile_id, payload, created_ms, updated_ms
                     FROM intents ORDER BY created_ms ASC, id ASC",
                )
                .map_err(state_sql)?;
            let rows = stmt.query_map([], intent_row).map_err(state_sql)?;
            let mut out = Vec::new();
            for row in rows {
                out.push(row.map_err(state_sql)??);
            }
            Ok(out)
        }
    }

    pub fn load_profile_intents(&self, profile_id: &str) -> Result<Vec<PersistedIntent>, HostError> {
        let mut stmt = self
            .db
            .prepare(
                "SELECT id, kind, profile_id, payload, created_ms, updated_ms
                 FROM intents WHERE profile_id=?1 ORDER BY created_ms ASC, id ASC",
            )
            .map_err(state_sql)?;
        let rows = stmt.query_map([profile_id], intent_row).map_err(state_sql)?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row.map_err(state_sql)??);
        }
        Ok(out)
    }

    pub fn remove_intent(&self, id: &str) -> Result<bool, HostError> {
        let removed = self.db.execute("DELETE FROM intents WHERE id=?1", [id]).map_err(state_sql)?;
        Ok(removed > 0)
    }

    pub fn clear_intents(&self, kind: Option<&str>) -> Result<usize, HostError> {
        match kind {
            Some(kind) => self.db.execute("DELETE FROM intents WHERE kind=?1", [kind]).map_err(state_sql),
            None => self.db.execute("DELETE FROM intents", []).map_err(state_sql),
        }
    }
}

fn intent_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<Result<PersistedIntent, HostError>> {
    let id: String = row.get(0)?;
    let kind: String = row.get(1)?;
    let profile_id: Option<String> = row.get(2)?;
    let payload: String = row.get(3)?;
    let created_ms: i64 = row.get(4)?;
    let updated_ms: i64 = row.get(5)?;
    Ok(serde_json::from_str(&payload)
        .map_err(|error| HostError::new(ErrorCode::StateDamaged, format!("Stored host intent: {error}")))
        .map(|payload| PersistedIntent {
            id,
            kind,
            profile_id,
            payload,
            created_ms,
            updated_ms,
        }))
}

fn utf8_temp_dir() -> Result<PathBuf, HostError> {
    let candidate = std::env::temp_dir();
    if candidate.to_str().is_some() {
        return Ok(candidate);
    }
    #[cfg(unix)]
    {
        let fallback = PathBuf::from("/tmp");
        if fallback.is_dir() {
            return Ok(fallback);
        }
    }
    Err(HostError::new(
        ErrorCode::StateUnavailable,
        "No UTF-8 temporary directory is available for state backup",
    ))
}

fn create_private_dir(path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        fs::DirBuilder::new().mode(0o700).create(path)
    }
    #[cfg(not(unix))]
    {
        fs::create_dir(path)
    }
}

fn copy_private_file(from: &Path, to: &Path) -> io::Result<()> {
    let mut source = File::open(from)?;
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut dest = options.open(to)?;
    io::copy(&mut source, &mut dest)?;
    dest.sync_all()
}

fn check_version(version: i64) -> Result<(), HostError> {
    if version > VERSION {
        return Err(HostError::new(
            ErrorCode::SchemaTooNew,
            format!("Host state schema {version} is newer than {VERSION}"),
        ));
    }
    Ok(())
}

#[cfg(all(target_os = "linux", feature = "headless"))]
pub(crate) fn check_versions(dir: &Path) -> Result<(), HostError> {
    for name in [DB, BACKUP] {
        let mut file = match File::open(dir.join(name)) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(state_io(error)),
        };
        // These stores use SQLite rollback journals. Read the durable version from the
        // header without opening a SQLite connection that could perform crash recovery.
        let mut header = [0; 64];
        match file.read_exact(&mut header) {
            Ok(()) if &header[..16] == b"SQLite format 3\0" => check_header_version(&header)?,
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => {}
            Err(error) => return Err(state_io(error)),
        }
    }
    Ok(())
}

fn check_header_version(header: &[u8; 64]) -> Result<(), HostError> {
    check_version(i64::from(i32::from_be_bytes([header[60], header[61], header[62], header[63]])))
}

fn check_database(path: &Path, recover_hot_journal: bool) -> Result<bool, HostError> {
    fn inspect(path: &Path, flags: OpenFlags) -> Result<(i64, Connection), rusqlite::Error> {
        let db = Connection::open_with_flags(path, flags)?;
        let version = db.pragma_query_value(None, "user_version", |r| r.get(0))?;
        Ok((version, db))
    }

    let mut probe = inspect(path, OpenFlags::SQLITE_OPEN_READ_ONLY);
    if recover_hot_journal
        && matches!(&probe, Err(rusqlite::Error::SqliteFailure(e, _)) if e.extended_code.get() == rusqlite::ffi::SQLITE_READONLY_ROLLBACK)
    {
        // A hot rollback journal blocks the read-only pragma. Check SQLite's header before recovery can write.
        let mut header = [0; 64];
        match File::open(path).and_then(|mut file| file.read_exact(&mut header)) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => return Ok(false),
            Err(error) => return Err(state_io(error)),
        }
        check_header_version(&header)?;
        probe = inspect(path, OpenFlags::SQLITE_OPEN_READ_WRITE);
    }
    let (version, db) = match probe {
        Ok(opened) => opened,
        Err(error) if sqlite_damage(&error) => return Ok(false),
        Err(error) => return Err(state_sql(error)),
    };
    check_version(version)?;
    match db.query_row("PRAGMA quick_check", [], |row| row.get::<_, String>(0)) {
        Ok(result) => Ok(result == "ok"),
        Err(error) if sqlite_damage(&error) => Ok(false),
        Err(error) => Err(state_sql(error)),
    }
}

fn salvage_jobs(staged: &mut Connection, damaged: &Path, now: i64) -> Result<usize, HostError> {
    let Ok(source) = Connection::open_with_flags(damaged, OpenFlags::SQLITE_OPEN_READ_ONLY) else {
        return Ok(0);
    };
    let Ok(mut select) = source.prepare("SELECT id, host_id, created_ms FROM jobs") else {
        return Ok(0);
    };
    let Ok(rows) = select.query_map([], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?, row.get::<_, i64>(2)?))
    }) else {
        return Ok(0);
    };

    let tx = staged.transaction().map_err(state_sql)?;
    let mut recovered = 0;
    {
        let mut insert = tx
            .prepare(
                "INSERT INTO jobs (id, host_id, state, cancellable, created_ms, updated_ms)
                 VALUES (?1, ?2, 'unknown', 0, ?3, ?4) ON CONFLICT(id) DO NOTHING",
            )
            .map_err(state_sql)?;
        for (id, host_id, created_ms) in rows.map_while(Result::ok) {
            recovered += insert.execute(params![id, host_id, created_ms, now]).map_err(state_sql)?;
        }
    }
    tx.commit().map_err(state_sql)?;
    Ok(recovered)
}

fn quarantine(dir: &Path, now: i64) -> io::Result<PathBuf> {
    for suffix in 0u64.. {
        let name = format!("host-state.damaged-{now}-{suffix}.sqlite3");
        let damaged = dir.join(&name);
        if damaged.try_exists()? {
            continue;
        }
        for sidecar in ["-journal", "-wal", "-shm"] {
            let source = dir.join(format!("{DB}{sidecar}"));
            if source.try_exists()? {
                fs::rename(source, dir.join(format!("{name}{sidecar}")))?;
            }
        }
        fs::rename(dir.join(DB), &damaged)?;
        sync_directory(dir)?;
        return Ok(damaged);
    }
    unreachable!()
}

fn publish(from: &Path, to: &Path, dir: &Path) -> io::Result<()> {
    OpenOptions::new().write(true).open(from)?.sync_all()?;
    fs::rename(from, to)?;
    sync_directory(dir)
}

pub(super) fn remove_if_present(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        result => result,
    }
}

pub(super) fn sync_directory(dir: &Path) -> io::Result<()> {
    #[cfg(unix)]
    File::open(dir)?.sync_all()?;
    #[cfg(not(unix))]
    let _ = dir;
    Ok(())
}

fn sqlite_damage(error: &rusqlite::Error) -> bool {
    matches!(
        error.sqlite_error_code(),
        Some(rusqlite::ErrorCode::DatabaseCorrupt | rusqlite::ErrorCode::NotADatabase)
    )
}

pub(super) fn state_sql(error: rusqlite::Error) -> HostError {
    let code = if error.sqlite_error_code() == Some(rusqlite::ErrorCode::DiskFull) {
        ErrorCode::StateFull
    } else if sqlite_damage(&error) {
        ErrorCode::StateDamaged
    } else {
        ErrorCode::StateUnavailable
    };
    HostError::new(code, format!("Host state: {error}"))
}

fn state_io(error: io::Error) -> HostError {
    HostError::new(ErrorCode::StateUnavailable, format!("Host state: {error}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::host::{error::ErrorCode, jobs::JobState, TestClock, TestRandom};
    use crate::paths::own_dir;
    use std::fs;

    #[test]
    fn schema_too_new_refuses_before_any_write() {
        let dir = own_dir("host-state-newer");
        let path = dir.join(DB);
        let db = Connection::open(&path).unwrap();
        db.execute_batch("CREATE TABLE future (value); INSERT INTO future VALUES (42);")
            .unwrap();
        db.pragma_update(None, "user_version", VERSION + 1).unwrap();
        drop(db);
        let before = fs::read(&path).unwrap();
        let Err(error) = HostState::open(&dir, &TestClock::new(123)) else {
            panic!("a future schema was opened");
        };
        assert_eq!(error.code, ErrorCode::SchemaTooNew);
        assert_eq!(fs::read(path).unwrap(), before);
        assert_eq!(fs::read_dir(&*dir).unwrap().count(), 1);
    }

    #[test]
    fn startup_uses_quick_check_and_synchronous_full() {
        let dir = own_dir("host-state-pragmas");
        let (state, report) = HostState::open(&dir, &TestClock::new(123)).unwrap();
        let sync: i64 = state.db.pragma_query_value(None, "synchronous", |r| r.get(0)).unwrap();
        assert_eq!(sync, 2);
        let version: i64 = state.db.pragma_query_value(None, "user_version", |r| r.get(0)).unwrap();
        assert_eq!(version, VERSION);
        assert!(!report.automation_held);
        drop(state);
        // The header remains readable while the sqlite_schema b-tree fails the check.
        let path = dir.join(DB);
        let mut bytes = fs::read(&path).unwrap();
        bytes[100] = 0;
        fs::write(path, bytes).unwrap();
        let (_, report) = HostState::open(&dir, &TestClock::new(124)).unwrap();
        assert!(report.damaged_file.is_some());
        assert!(report.automation_held);
    }

    #[test]
    fn missing_live_state_restores_backup_and_holds_automation() {
        assert_lost_live_state_recovers("host-state-missing", false);
    }

    #[test]
    fn empty_live_state_restores_backup_and_holds_automation() {
        assert_lost_live_state_recovers("host-state-empty", true);
    }

    fn assert_lost_live_state_recovers(name: &str, empty: bool) {
        let dir = own_dir(name);
        let clock = TestClock::new(123);
        let (mut state, report) = HostState::open(&dir, &clock).unwrap();
        assert!(!report.automation_held);
        let job = state.create_job("host", &clock, &TestRandom::new(1)).unwrap();
        state.backup().unwrap();
        drop(state);
        let path = dir.join(DB);
        if empty {
            fs::write(path, b"").unwrap();
        } else {
            fs::remove_file(path).unwrap();
        }

        let (state, report) = HostState::open(&dir, &clock).unwrap();
        assert!(report.restored_backup && report.automation_held);
        assert_eq!(report.damaged_file.is_some(), empty);
        assert_eq!(report.jobs_marked_unknown, 1);
        assert_eq!(state.job(&job.id).unwrap().state, JobState::Unknown);
    }

    #[test]
    fn recovery_salvages_post_backup_jobs_as_unknown() {
        let dir = own_dir("host-state-backup");
        let clock = TestClock::new(123);
        let random = TestRandom::new(1);
        let (mut state, _) = HostState::open(&dir, &clock).unwrap();
        let running = state.create_job("host", &clock, &random).unwrap();
        state.transition_job(&running.id, JobState::Running, &clock).unwrap();
        state.backup().unwrap();
        let final_job = state.create_job("host", &clock, &random).unwrap();
        state.transition_job(&final_job.id, JobState::Running, &clock).unwrap();
        state.transition_job(&final_job.id, JobState::Succeeded, &clock).unwrap();
        state.backup().unwrap();
        clock.advance(1);
        let later = state.create_job("later-host", &clock, &random).unwrap();
        state.transition_job(&later.id, JobState::Running, &clock).unwrap();
        state.transition_job(&later.id, JobState::Succeeded, &clock).unwrap();
        let requests_page: u32 = state
            .db
            .query_row("SELECT rootpage FROM sqlite_schema WHERE name='requests'", [], |row| row.get(0))
            .unwrap();
        let page_size: u32 = state.db.pragma_query_value(None, "page_size", |row| row.get(0)).unwrap();
        drop(state);
        let path = dir.join(DB);
        let mut damaged = fs::read(&path).unwrap();
        // Damage a b-tree outside the jobs table so quick_check fails but jobs can still be read.
        damaged[usize::try_from((requests_page - 1) * page_size).unwrap()] = 0;
        fs::write(path, &damaged).unwrap();

        clock.set(125);
        let (state, report) = HostState::open(&dir, &clock).unwrap();
        let damage = report.damaged_file.unwrap();
        assert!(damage.file_name().unwrap().to_string_lossy().contains("125"));
        assert_eq!(fs::read(damage).unwrap(), damaged);
        assert!(report.restored_backup && report.automation_held);
        assert_eq!(report.jobs_marked_unknown, 2);
        assert_eq!(state.job(&running.id).unwrap().state, JobState::Unknown);
        assert_eq!(state.job(&final_job.id).unwrap().state, JobState::Succeeded);
        let recovered = state.job(&later.id).unwrap();
        assert_eq!(recovered.state, JobState::Unknown);
        assert!(!recovered.cancellable_now);
        assert_eq!(recovered.host_id, later.host_id);
        assert_eq!(recovered.created_ms, later.created_ms);
        assert_eq!(recovered.updated_ms, 125);

        drop(state);
        let (state, report) = HostState::open(&dir, &clock).unwrap();
        assert!(report.automation_held);
        state.clear_automation_hold().unwrap();
        state.clear_automation_hold().unwrap();
        drop(state);
        assert!(!HostState::open(&dir, &clock).unwrap().1.automation_held);
    }

    #[test]
    fn corrupt_backup_starts_empty_and_holds_automation() {
        let dir = own_dir("host-state-bad-backup");
        fs::write(dir.join(DB), b"bad state").unwrap();
        fs::write(dir.join(BACKUP), b"bad backup").unwrap();
        let (state, report) = HostState::open(&dir, &TestClock::new(123)).unwrap();
        assert!(report.automation_held);
        assert!(!report.restored_backup);
        assert_eq!(state.job("missing").unwrap_err().code, ErrorCode::JobNotFound);
        assert_eq!(fs::read(dir.join(BACKUP)).unwrap(), b"bad backup");
    }

    #[test]
    fn state_file_stays_under_injected_size_limit() {
        let dir = own_dir("host-state-limit");
        // Leave two spare pages regardless of the current additive schema.
        let (initial, _) = HostState::open(&dir, &TestClock::new(123)).unwrap();
        let pages: u32 = initial.db.pragma_query_value(None, "page_count", |row| row.get(0)).unwrap();
        let page_size: u32 = initial.db.pragma_query_value(None, "page_size", |row| row.get(0)).unwrap();
        drop(initial);
        let limit = (pages + 2) * page_size + 1;
        let (state, _) = HostState::open_with_limit(&dir, &TestClock::new(123), limit).unwrap();
        let failure = state.db.execute(
            "INSERT INTO requests (id, caller, host, operation, digest, finished_ms, result)
             VALUES ('id', 'caller', 'host', 'op', 'digest', 123, hex(zeroblob(?1)))",
            [page_size * 4],
        );
        assert_eq!(failure.unwrap_err().sqlite_error_code(), Some(rusqlite::ErrorCode::DiskFull));
        assert!(fs::metadata(dir.join(DB)).unwrap().len() < u64::from(limit));
    }

    #[test]
    fn persisted_intents_survive_reopen_update_and_clear() {
        use serde_json::json;

        let dir = own_dir("host-state-intents");
        let clock = TestClock::new(1_000);
        let (mut state, _) = HostState::open(&dir, &clock).unwrap();
        let first = state
            .save_intent("stop-1", "stop_followup", Some("srv-1"), &json!({"after": "restart"}), &clock)
            .unwrap();
        clock.set(1_500);
        let second = state
            .save_intent("pause-1", "manual_pause", Some("srv-2"), &json!({"until": 0}), &clock)
            .unwrap();
        clock.set(2_000);
        let updated = state
            .save_intent("stop-1", "stop_followup", Some("srv-1"), &json!({"after": "update"}), &clock)
            .unwrap();
        assert_eq!(updated.created_ms, first.created_ms);
        assert_eq!(updated.updated_ms, 2_000);
        drop(state);

        let (state, _) = HostState::open(&dir, &clock).unwrap();
        assert_eq!(state.intent("stop-1").unwrap(), Some(updated.clone()));
        assert_eq!(state.load_intents(None).unwrap(), vec![updated.clone(), second.clone()]);
        assert_eq!(state.load_intents(Some("manual_pause")).unwrap(), vec![second.clone()]);
        assert_eq!(state.load_profile_intents("srv-1").unwrap(), vec![updated]);
        assert!(state.remove_intent("stop-1").unwrap());
        assert!(!state.remove_intent("stop-1").unwrap());
        assert_eq!(state.clear_intents(Some("manual_pause")).unwrap(), 1);
        assert!(state.load_intents(None).unwrap().is_empty());
    }

    #[test]
    fn existing_v1_database_upgrades_additively_without_bumping_version() {
        let dir = own_dir("host-state-v1-compat");
        let path = dir.join(DB);
        let db = Connection::open(&path).unwrap();
        db.execute_batch(SCHEMA).unwrap();
        db.pragma_update(None, "user_version", VERSION).unwrap();
        drop(db);

        let clock = TestClock::new(50);
        let (mut state, _) = HostState::open(&dir, &clock).unwrap();
        let version: i64 = state.db.pragma_query_value(None, "user_version", |r| r.get(0)).unwrap();
        assert_eq!(version, VERSION);
        state
            .save_intent("i1", "countdown", Some("srv-1"), &serde_json::json!({"endsAtMs": 500}), &clock)
            .unwrap();
        assert!(state.intent("i1").unwrap().is_some());
    }

    #[cfg(unix)]
    #[test]
    fn backup_succeeds_in_non_utf8_state_directory() {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt;

        let base = own_dir("host-state-non-utf8");
        let dir = base.join(OsStr::from_bytes(b"state-\xff-dir"));
        fs::create_dir(&dir).unwrap();
        assert!(dir.to_str().is_none());
        let clock = TestClock::new(123);
        let random = TestRandom::new(3);
        let (mut state, _) = HostState::open(&dir, &clock).unwrap();
        let job = state.create_job("host", &clock, &random).unwrap();
        state.backup().unwrap();
        drop(state);

        // Corrupt live DB and prove backup created in non-UTF-8 dir restores cleanly.
        fs::write(dir.join(DB), b"bad").unwrap();
        let (state, report) = HostState::open(&dir, &clock).unwrap();
        assert!(report.restored_backup);
        assert_eq!(state.job(&job.id).unwrap().state, JobState::Unknown);
    }

    #[test]
    fn truncated_database_with_hot_journal_recovers_as_damaged() {
        let dir = own_dir("host-state-truncated-journal");
        let clock = TestClock::new(100);
        let (state, _) = HostState::open(&dir, &clock).unwrap();
        drop(state);
        // Simulate a truncated <64-byte DB alongside a non-empty rollback journal file.
        fs::write(dir.join(DB), b"SQLite format 3\0short").unwrap();
        fs::write(dir.join(format!("{DB}-journal")), vec![0xd9u8; 512]).unwrap();
        let (_state, report) = HostState::open(&dir, &clock).unwrap();
        assert!(report.damaged_file.is_some(), "expected quarantine recovery, got {report:?}");
    }
}
