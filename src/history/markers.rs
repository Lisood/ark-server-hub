//! An optional, local-only overlay. Never persist free text from notifications.
use super::*;
use std::collections::VecDeque;

pub(super) const MAX_PENDING: usize = 512;
const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS markers (
    server INTEGER NOT NULL, at INTEGER NOT NULL, kind INTEGER NOT NULL,
    UNIQUE(server,at,kind)
);
CREATE INDEX IF NOT EXISTS marker_times ON markers(at);";

pub(super) fn migrate(db: &Connection) -> rusqlite::Result<()> {
    let tx = db.unchecked_transaction()?;
    tx.execute_batch(SCHEMA)?;
    if !has_attempt(&tx)? {
        tx.execute_batch("ALTER TABLE markers ADD COLUMN attempt INTEGER;")?;
    }
    tx.execute_batch("CREATE UNIQUE INDEX IF NOT EXISTS marker_phases ON markers(server,attempt,kind) WHERE attempt IS NOT NULL;")?;
    tx.commit()
}

fn has_attempt(db: &Connection) -> rusqlite::Result<bool> {
    db.query_row(
        "SELECT EXISTS(SELECT 1 FROM pragma_table_info('markers') WHERE name='attempt')",
        [],
        |r| r.get(0),
    )
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[repr(i64)]
pub(crate) enum Kind {
    Start = 1,
    Ready = 2,
    Stopping = 3,
    Stopped = 4,
    UnexpectedExit = 5,
    Update = 6,
    Unresponsive = 7,
    Backup = 8,
    BackupIncomplete = 9,
    PlayerPeak = 10,
    Save = 11,
}
impl Kind {
    fn decode(code: i64) -> Option<Self> {
        [
            Self::Start,
            Self::Ready,
            Self::Stopping,
            Self::Stopped,
            Self::UnexpectedExit,
            Self::Update,
            Self::Unresponsive,
            Self::Backup,
            Self::BackupIncomplete,
            Self::Save,
        ]
        .into_iter()
        .find(|kind| *kind as i64 == code)
    }
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Start => "Launch started",
            Self::Ready => "Game ready",
            Self::Stopping => "Stopping",
            Self::Stopped => "Server stopped",
            Self::UnexpectedExit => "Unexpected exit",
            Self::Update => "Game update started",
            Self::Unresponsive => "Server unresponsive",
            Self::Backup => "Backup completed",
            Self::BackupIncomplete => "Backup incomplete",
            Self::PlayerPeak => "Sampled player peak",
            Self::Save => "World save confirmed",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct Marker {
    pub at: i64,
    pub kind: Kind,
    #[serde(skip)]
    attempt: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub burst: Option<(i64, u32)>,
}

impl Marker {
    pub(crate) fn new(at: i64, kind: Kind) -> Self {
        Self {
            at,
            kind,
            attempt: None,
            duration: None,
            burst: None,
        }
    }

    pub(crate) fn description(&self) -> String {
        let label = self.kind.label();
        if let Some((first, count)) = self.burst {
            format!("{label} ×{count} over {}s", self.at.saturating_sub(first))
        } else if let Some(seconds) = self.duration {
            format!("{label} · {seconds}s after launch")
        } else {
            label.to_owned()
        }
    }
}

impl History {
    pub(crate) fn mark(&self, endpoint: &str, kind: Kind) {
        self.mark_launch(endpoint, kind, None);
    }

    pub(crate) fn mark_launch(&self, endpoint: &str, kind: Kind, attempt: Option<u64>) {
        if !self.kept() || endpoint.is_empty() {
            return;
        }
        let mut marker = Marker::new(chrono::Utc::now().timestamp(), kind);
        marker.attempt = attempt.and_then(|n| i64::try_from(n).ok());
        self.enqueue(endpoint, marker);
    }

    fn enqueue(&self, endpoint: &str, marker: Marker) {
        let mut pending = lock(&self.pending);
        if pending.len() >= MAX_PENDING {
            pending.pop_front();
        }
        pending.push_back((endpoint.to_owned(), marker));
    }
}

pub(super) fn write(tx: &Connection, items: &VecDeque<(String, Marker)>) -> rusqlite::Result<()> {
    if items.is_empty() {
        return Ok(());
    }
    for (endpoint, marker) in items {
        tx.execute("INSERT OR IGNORE INTO servers (endpoint) VALUES (?1)", [endpoint])?;
        tx.execute(
            "INSERT OR IGNORE INTO markers (server,at,kind,attempt) SELECT id,?2,?3,?4 FROM servers WHERE endpoint=?1",
            params![endpoint, marker.at, marker.kind as i64, marker.attempt],
        )?;
    }
    tx.execute(
        "DELETE FROM markers WHERE rowid IN (SELECT rowid FROM markers ORDER BY at DESC LIMIT -1 OFFSET 12000)",
        [],
    )?;
    Ok(())
}

pub(super) fn read(tx: &Connection, id: i64, since: i64, now: i64) -> rusqlite::Result<Vec<Marker>> {
    let mut out: Vec<Marker> = vec![];
    // A v1 file can be read before the first write since upgrade.
    if tx.table_exists(None, "markers")? {
        let mut stmt = tx.prepare(if has_attempt(tx)? {
            "SELECT m.at,m.kind,m.at-s.at FROM markers m LEFT JOIN markers s
             ON m.kind=2 AND s.server=m.server AND s.attempt=m.attempt AND s.kind=1 AND s.at<=m.at
             WHERE m.server=?1 AND m.at BETWEEN ?2 AND ?3 ORDER BY m.at DESC,m.kind LIMIT 12000"
        } else {
            "SELECT at,kind,NULL FROM markers WHERE server=?1 AND at BETWEEN ?2 AND ?3 ORDER BY at DESC,kind LIMIT 12000"
        })?;
        let mut rows = stmt.query(params![id, since, now])?;
        while let Some(row) = rows.next()? {
            if let Some(kind) = Kind::decode(row.get(1)?) {
                let at = row.get(0)?;
                if matches!(kind, Kind::Unresponsive | Kind::BackupIncomplete | Kind::UnexpectedExit) {
                    if let Some(last) = out.last_mut().filter(|e| e.kind == kind) {
                        let (first, count) = last.burst.unwrap_or((last.at, 1));
                        if first.saturating_sub(at) <= 30 {
                            last.burst = Some((at, count + 1));
                            continue;
                        }
                    }
                }
                if out.len() == 500 {
                    break;
                }
                let mut marker = Marker::new(at, kind);
                marker.duration = row.get::<_, Option<i64>>(2)?.and_then(|s| u64::try_from(s).ok());
                out.push(marker);
            }
        }
    }
    if let Some(at) = tx
        .query_row(
            "SELECT at FROM samples WHERE server=?1 AND at BETWEEN ?2 AND ?3 AND players>0 ORDER BY players DESC,at DESC LIMIT 1",
            params![id, since, now],
            |row| row.get(0),
        )
        .optional()?
    {
        out.push(Marker::new(at, Kind::PlayerPeak));
    }
    out.sort_by_key(|m| std::cmp::Reverse(m.at));
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn legacy_markers_survive_and_launch_retries_do_not_pair_across_attempts() {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(super::super::SCHEMA).unwrap();
        db.execute_batch(SCHEMA).unwrap();
        db.execute_batch("INSERT INTO servers VALUES (1,'a'); INSERT INTO markers VALUES (1,1,6);")
            .unwrap();
        assert_eq!(read(&db, 1, 0, 90).unwrap().len(), 1);
        migrate(&db).unwrap();
        migrate(&db).unwrap();
        let items = [
            (2, Kind::Start, 1),
            (4, Kind::Start, 2),
            (7, Kind::Ready, 2),
            (8, Kind::Ready, 2),
            (9, Kind::Ready, 3),
            (10, Kind::Unresponsive, 4),
            (20, Kind::Unresponsive, 5),
        ]
        .into_iter()
        .map(|(at, kind, id)| {
            let mut marker = Marker::new(at, kind);
            marker.attempt = Some(id);
            ("a".to_owned(), marker)
        })
        .collect();
        write(&db, &items).unwrap();
        let events = read(&db, 1, 0, 90).unwrap();
        assert_eq!(events.len(), 6);
        assert_eq!(events[0].burst, Some((10, 2)));
        assert_eq!(events[1].duration, None);
        assert_eq!(events[2].duration, Some(3));
        assert_eq!(events.last().unwrap().kind, Kind::Update);
        assert_eq!(read(&db, 1, 11, 90).unwrap()[0].burst, None);
    }
    #[test]
    fn upgrade_keeps_samples_and_clips_events_to_server_and_time() {
        let root = crate::paths::TestDir::new("history-overlay");
        std::fs::create_dir_all(&*root).unwrap();
        let path = root.join("chart.db");
        let db = Connection::open(&path).unwrap();
        db.execute_batch(super::super::SCHEMA).unwrap();
        db.execute_batch("INSERT INTO servers VALUES (1,'a'); INSERT INTO samples VALUES (1,99998,7,100,0);")
            .unwrap();
        drop(db);
        let history = History::default();
        history.keep_at(path);
        let read = || history.read("a", 3600, 300, 100000).unwrap();
        assert_eq!(read().samples, 1);
        for (endpoint, at) in [("a", 96000), ("a", 99999), ("a", 99999), ("b", 99999), ("a", 100002)] {
            history.enqueue(endpoint, Marker::new(at, Kind::Start));
        }
        history.record(100000, &[]);
        let chart = read();
        assert_eq!(chart.peak[0], 7.0);
        assert_eq!(
            chart.markers,
            vec![Marker::new(99999, Kind::Start), Marker::new(99998, Kind::PlayerPeak)]
        );
        assert!(!chart.to_json("1h").to_string().contains("markers"));
        history.forget("a");
        history.record(100001, &[]);
        assert!(read().markers.is_empty());
        assert_eq!(history.read("b", 3600, 300, 100000).unwrap().markers.len(), 1);
    }
    #[test]
    fn pending_queue_keeps_recent_events_and_expires_old_rows() {
        let root = crate::paths::TestDir::new("history-expiry");
        let history = History::default();
        history.keep_at(root.join("chart.db"));
        for at in 1..=600 {
            history.enqueue("a", Marker::new(at, Kind::Backup));
        }
        assert_eq!(lock(&history.pending).len(), MAX_PENDING);
        history.record(600, &[]);
        assert_eq!(history.read("a", 3600, 300, 600).unwrap().markers.len(), 500);
        history.record(
            601 + KEEP_FOR,
            &[(
                "b".into(),
                Sample {
                    players: 1,
                    cpu: 0.,
                    memory: 0,
                },
            )],
        );
        assert!(history.read("a", 3600, 300, 600).unwrap().markers.is_empty());
    }
}
