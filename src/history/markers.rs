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
    // The original timestamp constraint discarded distinct launches in the
    // same second. Only rows without an attempt use time for deduplication.
    if !tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='index' AND name='marker_unbound')",
        [],
        |r| r.get::<_, bool>(0),
    )? {
        tx.execute_batch(
            "CREATE TABLE markers_by_attempt (
            server INTEGER NOT NULL, at INTEGER NOT NULL, kind INTEGER NOT NULL, attempt INTEGER
        );
        INSERT INTO markers_by_attempt SELECT server,at,kind,attempt FROM markers;
        DROP TABLE markers;
        ALTER TABLE markers_by_attempt RENAME TO markers;
        CREATE INDEX marker_times ON markers(at);
        CREATE INDEX marker_server_times ON markers(server,at);
        CREATE UNIQUE INDEX marker_unbound ON markers(server,at,kind) WHERE attempt IS NULL;",
        )?;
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
        if marker.kind == Kind::Start && marker.attempt.is_some() {
            // A lost startup journal counts attempts from one again. The earlier launch keeps its pair under a
            // number no launch is given, so the new one is neither dropped nor timed from the old start.
            const PAIR: &str = "server=(SELECT id FROM servers WHERE endpoint=?1) AND attempt=?2";
            let earlier: Option<i64> = tx.query_row(
                &format!(
                    "SELECT min(rowid) FROM markers WHERE {PAIR} AND at<?3 AND NOT EXISTS
                          (SELECT 1 FROM markers WHERE {PAIR} AND kind=1 AND at=?3)"
                ),
                params![endpoint, marker.attempt, marker.at],
                |row| row.get(0),
            )?;
            if let Some(earlier) = earlier {
                tx.execute(
                    // Clock corrections can put the old Ready after the new Start. Move the pair intact.
                    &format!("UPDATE markers SET attempt=?3 WHERE {PAIR}"),
                    params![endpoint, marker.attempt, -earlier],
                )?;
            }
        }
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
    // Newest first, and as they were told within one second, so a stop still comes before the start after it.
    // A v1 file can be read before the first write since upgrade.
    if tx.table_exists(None, "markers")? {
        let mut stmt = tx.prepare(if has_attempt(tx)? {
            "SELECT m.at,m.kind,m.at-s.at FROM markers m LEFT JOIN markers s
             ON m.kind=2 AND s.server=m.server AND s.attempt=m.attempt AND s.kind=1 AND s.at<=m.at
             WHERE m.server=?1 AND m.at BETWEEN ?2 AND ?3 ORDER BY m.at DESC,m.rowid DESC LIMIT 12000"
        } else {
            "SELECT at,kind,NULL FROM markers WHERE server=?1 AND at BETWEEN ?2 AND ?3 ORDER BY at DESC,rowid DESC LIMIT 12000"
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
                // Longer than anything is kept is no launch time, and a connected window refuses the chart.
                marker.duration = row
                    .get::<_, Option<i64>>(2)?
                    .filter(|s| *s <= KEEP_FOR)
                    .and_then(|s| u64::try_from(s).ok());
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
    fn same_second_launch_attempts_stay_distinct_across_reopen() {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(super::super::SCHEMA).unwrap();
        migrate(&db).unwrap();
        let mut items = VecDeque::new();
        for (at, kind, attempt) in [
            (10, Kind::Start, Some(4)),
            (10, Kind::Start, Some(5)),
            (11, Kind::Ready, Some(4)),
            (12, Kind::Ready, Some(5)),
            (13, Kind::Save, None),
            (13, Kind::Save, None),
        ] {
            let mut event = Marker::new(at, kind);
            event.attempt = attempt;
            items.push_back(("one".to_owned(), event));
        }
        write(&db, &items).unwrap();
        migrate(&db).unwrap();
        write(&db, &items).unwrap();
        let events = read(&db, 1, 0, 20).unwrap();
        assert_eq!(events.len(), 5);
        assert_eq!(events[1].duration, Some(2));
        assert_eq!(events[2].duration, Some(1));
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

    const NOW: i64 = 1_800_000_000;

    fn bound(at: i64, kind: Kind, attempt: i64) -> Marker {
        let mut event = Marker::new(at, kind);
        event.attempt = Some(attempt);
        event
    }

    fn players(players: u32) -> Sample {
        Sample {
            players,
            cpu: 0.,
            memory: 0,
        }
    }

    #[test]
    fn g3_a_lost_startup_journal_reusing_attempt_numbers_keeps_both_launches() {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(super::super::SCHEMA).unwrap();
        migrate(&db).unwrap();
        let launch = |start: i64, ready: i64| {
            let items = [(start, Kind::Start), (ready, Kind::Ready)]
                .into_iter()
                .map(|(at, kind)| ("one".to_owned(), bound(at, kind, 1)))
                .collect();
            write(&db, &items).unwrap();
        };
        launch(100, 130);
        launch(5000, 5040);
        // The same launch told again, as after reattachment, changes nothing.
        launch(5000, 5090);
        launch(5010, 5080);
        launch(5010, 5090);
        let events = read(&db, 1, 0, 6000).unwrap();
        assert_eq!(
            events.iter().map(|e| (e.at, e.kind, e.duration)).collect::<Vec<_>>(),
            [
                (5080, Kind::Ready, Some(70)),
                (5040, Kind::Ready, Some(40)),
                (5010, Kind::Start, None),
                (5000, Kind::Start, None),
                (130, Kind::Ready, Some(30)),
                (100, Kind::Start, None)
            ]
        );
    }

    #[test]
    fn g3_exit_flush_waits_for_the_writer_and_takes_new_profiles_on_its_own_pass() {
        let root = crate::paths::TestDir::new("history-exit");
        let history = History::default();
        history.keep_at(root.join("chart.db"));
        history.enqueue("old", bound(NOW, Kind::Start, 1));
        history.record_configured(NOW, &[], || {
            assert!(history.writer.try_lock().is_err());
            assert!(lock(&history.pending).is_empty());
            // Added after the first membership snapshot. The exit flush must still see it.
            history.enqueue("new", bound(NOW + 1, Kind::Start, 1));
            |id| id == "old"
        });
        history.record_configured(NOW + 2, &[], || |id| matches!(id, "old" | "new"));
        for (id, at) in [("old", NOW), ("new", NOW + 1)] {
            let chart = history.read(id, 3600, 300, NOW + 2).unwrap();
            assert_eq!(chart.markers, vec![Marker::new(at, Kind::Start)]);
        }
    }

    #[test]
    fn g3_events_keep_their_times_through_reattachment_and_a_locked_file() {
        let root = crate::paths::TestDir::new("history-reattach");
        let path = root.join("chart.db");
        let first = History::default();
        first.keep_at(path.clone());
        first.enqueue("a", bound(NOW, Kind::Start, 7));
        first.record(NOW, &[]);
        drop(first);
        // The Hub opened again while the server was starting, and something else holds the file.
        let history = History::default();
        history.keep_at(path.clone());
        let other = Connection::open(&path).unwrap();
        other.execute_batch("BEGIN EXCLUSIVE").unwrap();
        history.enqueue("a", bound(NOW + 45, Kind::Ready, 7));
        history.record(NOW + 60, &[]);
        assert_eq!(lock(&history.pending).len(), 1, "a write that failed keeps the event");
        other.execute_batch("ROLLBACK").unwrap();
        drop(other);
        // Told once more, later: the first telling stands.
        history.enqueue("a", bound(NOW + 100, Kind::Ready, 7));
        history.record(NOW + 120, &[]);
        let chart = history.read("a", 3600, 300, NOW + 120).unwrap();
        let mut ready = Marker::new(NOW + 45, Kind::Ready);
        ready.duration = Some(45);
        assert_eq!(chart.markers, vec![ready, Marker::new(NOW, Kind::Start)]);
        assert!(chart.valid_for(0));
    }

    #[test]
    fn g3_a_file_made_again_takes_the_waiting_events_and_times_no_launch_from_a_lost_start() {
        let root = crate::paths::TestDir::new("history-rotation");
        let path = root.join("chart.db");
        let history = History::default();
        history.keep_at(path.clone());
        history.enqueue("a", bound(NOW, Kind::Start, 8));
        history.record(NOW, &[("a".into(), players(2))]);
        lock(&history.store).db = None;
        std::fs::write(&path, vec![b'x'; 8192]).unwrap();
        history.enqueue("a", bound(NOW + 50, Kind::Ready, 8));
        history.record(NOW + 60, &[("a".into(), players(3))]);
        let chart = history.read("a", 3600, 300, NOW + 60).unwrap();
        assert_eq!(chart.samples, 1, "only what came after the file was made again");
        assert_eq!(
            chart.markers,
            vec![Marker::new(NOW + 60, Kind::PlayerPeak), Marker::new(NOW + 50, Kind::Ready)]
        );
        assert!(chart.valid_for(0));
    }

    #[test]
    fn g3_repeated_bursts_stay_apart_and_only_true_bursts_and_peaks_pass_the_chart_check() {
        let root = crate::paths::TestDir::new("history-bursts");
        let history = History::default();
        history.keep_at(root.join("chart.db"));
        for before in [500, 480, 460, 300, 290, 100] {
            history.enqueue("a", Marker::new(NOW - before, Kind::Unresponsive));
        }
        history.record(NOW, &[("a".into(), players(3)), ("idle".into(), players(0))]);
        let chart = history.read("a", 3600, 300, NOW).unwrap();
        assert_eq!(
            chart.markers.iter().map(|m| (m.at, m.kind, m.burst)).collect::<Vec<_>>(),
            [
                (NOW, Kind::PlayerPeak, None),
                (NOW - 100, Kind::Unresponsive, None),
                (NOW - 290, Kind::Unresponsive, Some((NOW - 300, 2))),
                (NOW - 460, Kind::Unresponsive, Some((NOW - 500, 3)))
            ]
        );
        assert!(chart.valid_for(0));
        let mut bad = chart.clone();
        bad.markers[0].burst = Some((NOW - 10, 2));
        assert!(!bad.valid_for(0), "a peak is no burst");
        let mut idle = history.read("idle", 3600, 300, NOW).unwrap();
        assert!(idle.markers.is_empty() && idle.valid_for(0), "nobody on, so no peak is marked");
        idle.markers.push(Marker::new(NOW, Kind::PlayerPeak));
        assert!(!idle.valid_for(0));
    }

    #[test]
    fn g3_a_file_full_of_samples_keeps_its_events() {
        let root = crate::paths::TestDir::new("history-full-events");
        let history = History::default();
        history.keep_at(root.join("chart.db"));
        lock(&history.store).max_bytes = 256 * 1024;
        let servers: Vec<(String, Sample)> = (0..50).map(|n| (format!("server-{n}"), players(n))).collect();
        for pass in 0..400 {
            history.enqueue("server-7", Marker::new(NOW + pass * 60, Kind::Backup));
            history.record(NOW + pass * 60, &servers);
            assert!(!history.failing.load(Ordering::SeqCst), "pass {pass} was written");
        }
        assert!(history.full.load(Ordering::SeqCst), "samples gave way");
        let chart = history.read("server-7", 30 * DAY, 300, NOW + 399 * 60).unwrap();
        assert!(chart.samples < 400);
        assert_eq!(
            chart.markers.iter().filter(|m| m.kind == Kind::Backup).count(),
            400,
            "and no event did"
        );
    }

    #[test]
    fn g3_a_removed_profile_loses_its_events_at_once_and_its_samples_in_steps() {
        let root = crate::paths::TestDir::new("history-removed");
        let path = root.join("chart.db");
        let history = History::default();
        history.keep_at(path.clone());
        let both = [("a".to_owned(), players(1)), ("b".to_owned(), players(1))];
        for endpoint in ["a", "b"] {
            history.enqueue(endpoint, Marker::new(NOW - 30, Kind::Backup));
        }
        history.record(NOW, &both);
        {
            let db = Connection::open(&path).unwrap();
            db.execute_batch("BEGIN").unwrap();
            for minute in 1..=STEP + 10 {
                db.execute(
                    "INSERT INTO samples SELECT id, ?1, 0, 0, 0 FROM servers WHERE endpoint = 'a'",
                    [NOW - minute * 60],
                )
                .unwrap();
            }
            db.execute_batch("COMMIT").unwrap();
        }
        let count = |sql: &str| -> i64 { Connection::open(&path).unwrap().query_row(sql, [], |row| row.get(0)).unwrap() };
        history.forget("a");
        // What is still said of it after it was removed isn't kept either.
        history.enqueue("a", Marker::new(NOW + 10, Kind::Stopped));
        history.record(NOW + 60, &both);
        assert_eq!(
            count("SELECT count(*) FROM markers JOIN servers ON servers.id = markers.server WHERE endpoint = 'a'"),
            0
        );
        assert_eq!(
            count("SELECT count(*) FROM samples JOIN servers ON servers.id = samples.server WHERE endpoint = 'a'"),
            11,
            "one step of samples went, and none was added"
        );
        assert!(history.forgetting());
        history.record(NOW + 120, &both[1..]);
        assert!(!history.forgetting());
        history.enqueue("a", Marker::new(NOW + 123, Kind::BackupIncomplete));
        history.record_configured(NOW + 180, &[], || |id| id == "b");
        assert_eq!(count("SELECT count(*) FROM servers WHERE endpoint = 'a'"), 0);
        let chart = history.read("b", 3600, 300, NOW + 120).unwrap();
        assert_eq!(chart.samples, 3, "the other profile is untouched");
        assert_eq!(chart.markers.iter().filter(|m| m.kind == Kind::Backup).count(), 1);
    }

    #[test]
    fn g3_thirty_days_are_kept_to_the_second_and_the_peak_marks_a_sample_of_its_own_range() {
        let root = crate::paths::TestDir::new("history-thirty-days");
        let history = History::default();
        history.keep_at(root.join("chart.db"));
        let oldest = NOW - KEEP_FOR;
        for at in [oldest - 1, oldest] {
            history.enqueue("a", Marker::new(at, Kind::Backup));
        }
        for (at, on) in [(oldest - 1, 9), (oldest, 5), (NOW - 3000, 5), (NOW - 600, 2), (NOW, 2)] {
            history.record(at, &[("a".into(), players(on))]);
        }
        let wide = history.read("a", 31 * DAY, 300, NOW).unwrap();
        assert_eq!((wide.samples, wide.markers.len()), (4, 2), "a second past thirty days is gone");
        let chart = history.read("a", 30 * DAY, CHART_POINTS, NOW).unwrap();
        assert_eq!((chart.samples, chart.peak[0]), (4, 5.0));
        assert_eq!(
            chart.markers,
            vec![Marker::new(NOW - 3000, Kind::PlayerPeak), Marker::new(oldest, Kind::Backup)],
            "the newest of the highest samples"
        );
        let point = chart
            .points
            .iter()
            .find(|point| (point.at..point.at + chart.step).contains(&(NOW - 3000)))
            .unwrap();
        assert_eq!(
            point.values[0], chart.peak[0],
            "the list's time lies in the point that shows the peak"
        );
        assert!(chart.valid_for(3));
        // An hour that begins after the highest sample marks its own highest, not that one.
        let later = history.read("a", 3600, CHART_POINTS, NOW + 3000).unwrap();
        assert_eq!((later.peak[0], later.markers), (2.0, vec![Marker::new(NOW, Kind::PlayerPeak)]));
    }
}
