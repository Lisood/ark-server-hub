//! Each running server's players, CPU and memory over time, for the history charts. Kept in a small
//! database of its own, which can be lost or damaged without harm: it is made again and nothing else waits on it.
use crate::engine::lock;
use rusqlite::{params, Connection, ErrorCode, OpenFlags, OptionalExtension};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};
mod markers;
pub(crate) use markers::{Kind, Marker};

/// How often a running server is sampled.
pub(crate) const SAMPLE_EVERY: Duration = Duration::from_secs(60);
const SAMPLE_SECS: i64 = 60;
const DAY: i64 = 24 * 3600;
/// How long samples are kept.
const KEEP_FOR: i64 = 30 * DAY;
/// The most samples kept for one server: a little over `KEEP_FOR` at one a minute, so age decides unless
/// the clock jumped about.
const MAX_ROWS: i64 = 31 * 24 * 60;
/// The most rows one pass deletes for one server, so a first pass after a long time off stays short.
const STEP: i64 = 2000;
/// The file never grows past this, whatever happens to the clock or the number of servers.
const MAX_BYTES: i64 = 64 << 20;
/// The most points a chart is ever read as.
pub(crate) const MAX_POINTS: usize = 1000;
const VERSION: i64 = 1;
const SCHEMA: &str = "BEGIN;
CREATE TABLE servers (id INTEGER PRIMARY KEY AUTOINCREMENT, endpoint TEXT NOT NULL UNIQUE);
CREATE TABLE samples (
    server INTEGER NOT NULL,
    at INTEGER NOT NULL,
    players INTEGER NOT NULL,
    cpu_tenths INTEGER NOT NULL,
    memory INTEGER NOT NULL,
    PRIMARY KEY (server, at)
) WITHOUT ROWID;
PRAGMA user_version = 1;
COMMIT;";

/// The chart ranges offered, by name and length in seconds.
pub(crate) const RANGES: [(&str, i64); 4] = [("1 hour", 3600), ("24 hours", DAY), ("7 days", 7 * DAY), ("30 days", 30 * DAY)];
/// The same ranges as the API names them.
pub(crate) const RANGE_NAMES: [&str; 4] = ["1h", "24h", "7d", "30d"];
/// Points a chart is read as, in the window and over the API: a few pixels apart on a card. Each holds its
/// stretch's highest values, so no peak is lost.
pub(crate) const CHART_POINTS: usize = 300;

/// The seconds of a range the API names, or `None` for any other text.
pub(crate) fn range_seconds(name: &str) -> Option<i64> {
    RANGE_NAMES
        .iter()
        .position(|known| *known == name)
        .map(|position| RANGES[position].1)
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct Sample {
    pub players: u32,
    /// Percent of all cores.
    pub cpu: f32,
    /// Bytes in RAM.
    pub memory: u64,
}

impl Sample {
    fn values(players: i64, cpu_tenths: i64, memory: i64) -> [f64; 3] {
        [players as f64, cpu_tenths as f64 / 10.0, memory as f64]
    }
}

/// Read-only snapshot shared by the native window and the authenticated host API.
/// Never send a launch line, credentials, IP addresses or player identities with measurements.
#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ServerStats {
    pub state: String,
    pub players: usize,
    pub capacity: u32,
    pub uptime: Option<u64>,
    pub cpu: f32,
    pub memory: u64,
    pub unresponsive: bool,
    pub console_down: bool,
    pub version: String,
    pub game_port: u16,
    pub data_port: Option<u16>,
    pub console_port: Option<u16>,
    pub verified_ports: bool,
}

impl ServerStats {
    pub(crate) fn capture(server: &crate::config::Server, live: &crate::engine::Live) -> Self {
        use crate::engine::State;
        let active = matches!(live.state, State::Starting | State::Running | State::Stopping);
        let binds = live.active_binds();
        let console = binds.map_or(server.rcon_enabled, |b| b.rcon_enabled);
        Self {
            state: live.state.label().into(),
            players: if active { live.players.len() } else { 0 },
            capacity: server.max_players,
            uptime: live.started.filter(|_| active).map(|at| at.elapsed().as_secs()),
            cpu: if active && live.cpu.is_finite() {
                live.cpu.clamp(0.0, 100.0)
            } else {
                0.0
            },
            memory: if active { live.memory } else { 0 },
            unresponsive: active && live.not_responding,
            console_down: active && console && live.console_down,
            version: server.ark_version.clone(),
            game_port: binds.map_or(server.port, |b| b.port),
            data_port: binds.map_or(server.udp_port, |b| b.udp_port),
            console_port: console.then(|| binds.map_or(server.rcon_port, |b| b.rcon_port)),
            verified_ports: binds.is_some_and(|b| !b.guessed),
        }
    }

    pub(crate) fn valid(&self) -> bool {
        (0.0..=100.0).contains(&self.cpu)
            && self.version.len() <= 128
            && self.state.len() <= 32
            && !self.version.chars().chain(self.state.chars()).any(char::is_control)
    }
}

/// One stretch of a chart: the highest players, CPU and memory sampled in it, so a short peak still shows.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub(crate) struct Point {
    pub at: i64,
    pub values: [f64; 3],
}

/// A server's history over one range, in Unix seconds.
#[derive(Clone, Debug, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub(crate) struct Chart {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub markers: Vec<Marker>,
    pub from: i64,
    pub to: i64,
    /// The seconds each point stands for.
    pub step: i64,
    pub points: Vec<Point>,
    pub samples: u64,
    /// The highest of the samples, taken a minute apart: a shorter rise between two of them isn't seen.
    pub peak: [f64; 3],
    pub average: [f64; 3],
    /// The newest sample in the range.
    pub latest: Option<[f64; 3]>,
}

impl Chart {
    /// Validate host input before chart arithmetic, including the half-step added to each timestamp.
    pub(crate) fn valid_for(&self, range: usize) -> bool {
        let Some(&(_, seconds)) = RANGES.get(range) else { return false };
        let step = (seconds / CHART_POINTS as i64).max(SAMPLE_SECS);
        let measured = |v: &[f64; 3]| {
            (0.0..=u32::MAX as f64).contains(&v[0]) && (0.0..=100.0).contains(&v[1]) && (0.0..=u64::MAX as f64).contains(&v[2])
        };
        self.step == step
            && self.to >= seconds
            && self.to <= i64::MAX - step
            && self.from == (self.to - seconds) / step * step
            && self.markers.len() <= 501
            && self.markers.iter().all(|m| {
                (self.to - seconds..=self.to).contains(&m.at)
                    && m.burst.is_none_or(|(first, count)| {
                        matches!(m.kind, Kind::Unresponsive | Kind::BackupIncomplete | Kind::UnexpectedExit)
                            && (2..=12000).contains(&count)
                            && (self.to - seconds..=m.at).contains(&first)
                    })
                    && (m.kind != Kind::PlayerPeak || self.peak[0] > 0.0)
                    && m.duration.is_none_or(|s| m.kind == Kind::Ready && s <= KEEP_FOR as u64)
            })
            && self.markers.windows(2).all(|pair| pair[0].at >= pair[1].at)
            && self.points.len() <= CHART_POINTS + 1
            && self.points.len() as u64 <= self.samples
            && self.points.is_empty() == (self.samples == 0)
            && self.latest.is_some() == (self.samples > 0)
            && measured(&self.peak)
            && measured(&self.average)
            && self.latest.as_ref().is_none_or(measured)
            && self.points.windows(2).all(|pair| pair[0].at < pair[1].at)
            && self.points.iter().all(|p| {
                (self.from..=self.to).contains(&p.at)
                    && p.at % step == 0
                    && measured(&p.values)
                    && (0..3).all(|i| p.values[i] <= self.peak[i])
            })
    }

    /// What the API says of it: times in Unix seconds, CPU as percent of all cores, memory in bytes. Nothing else
    /// of the server, as a Watch only key reads it.
    pub(crate) fn to_json(&self, range: &str) -> serde_json::Value {
        let values = |values: &[f64; 3]| serde_json::json!({ "players": values[0], "cpu": values[1], "memory": values[2] });
        serde_json::json!({
            "range": range,
            "from": self.from,
            "to": self.to,
            "stepSeconds": self.step,
            "samples": self.samples,
            "points": self.points.iter().map(|point| {
                let mut shown = values(&point.values);
                shown["at"] = point.at.into();
                shown
            }).collect::<Vec<_>>(),
            "peak": values(&self.peak),
            "average": values(&self.average),
            "latest": self.latest.as_ref().map(values),
        })
    }
}

/// Whether the line breaks between two points: no samples came in between, as the server was stopped.
pub(crate) fn broken(before: i64, after: i64, step: i64) -> bool {
    after - before > step + 2 * SAMPLE_SECS
}

/// What the writer keeps. Readers never take it: they open the file on their own, read only.
#[derive(Default)]
struct Store {
    path: Option<PathBuf>,
    db: Option<Connection>,
    /// The file was found damaged, so it is deleted before the next open.
    start_over: bool,
    /// The most the file may grow to.
    max_bytes: i64,
}

#[derive(Default)]
pub(crate) struct History {
    kept: AtomicBool,
    /// The last write failed, which was logged once. Outside the store's lock, which a write holds.
    failing: AtomicBool,
    /// The file has reached its size cap this run, which was logged once.
    full: AtomicBool,
    // Serialise the minute pass and the exit flush, including queue drain and retry.
    writer: Mutex<()>,
    store: Mutex<Store>,
    /// Where readers find the file, apart from the writer's lock.
    path: Mutex<Option<PathBuf>>,
    /// Removed servers whose rows are still to go. Its own lock, as removal holds the settings and live locks.
    forget: Mutex<Vec<String>>,
    pending: Mutex<std::collections::VecDeque<(String, Marker)>>,
    next: Mutex<Option<Instant>>,
    #[cfg(test)]
    pub(crate) before_write: Mutex<Option<Box<dyn FnMut() + Send>>>,
    /// Runs as each read begins, so a test can hold one.
    #[cfg(test)]
    pub(crate) before_read: Mutex<Option<Box<dyn FnMut() + Send>>>,
    /// Runs between a read's points and its latest sample, so a test can write meanwhile.
    #[cfg(test)]
    pub(crate) between_reads: Mutex<Option<Box<dyn FnMut() + Send>>>,
}

impl History {
    /// Keeps the history in `path` from now on. Nothing is read or written until there is something to keep.
    pub(crate) fn keep_at(&self, path: PathBuf) {
        *lock(&self.path) = Some(path.clone());
        let mut store = lock(&self.store);
        store.path = Some(path);
        store.max_bytes = MAX_BYTES;
        drop(store);
        self.kept.store(true, Ordering::Release);
    }

    pub(crate) fn kept(&self) -> bool {
        self.kept.load(Ordering::Acquire)
    }

    /// Whether a sample is due at `now`, counting it as taken. Spaced `SAMPLE_EVERY` apart however the
    /// write goes, so a locked or broken file is tried once a minute, not on every pass.
    pub(crate) fn due(&self, now: Instant) -> bool {
        if !self.kept.load(Ordering::Acquire) {
            return false;
        }
        let mut next = lock(&self.next);
        if next.is_some_and(|next| now < next) {
            return false;
        }
        *next = Some(now + SAMPLE_EVERY);
        true
    }

    /// Deletes `endpoint`'s history on the next pass. Never waits on the file.
    pub(crate) fn forget(&self, endpoint: &str) {
        if self.kept.load(Ordering::Acquire) && !endpoint.is_empty() {
            lock(&self.forget).push(endpoint.to_owned());
        }
    }

    /// Whether removed servers' rows wait to go. While writes fail they wait for the next sample instead, so a
    /// locked file is still tried only once a minute.
    pub(crate) fn forgetting(&self) -> bool {
        !self.failing.load(Ordering::Acquire) && !lock(&self.forget).is_empty()
    }

    #[cfg(test)]
    pub(crate) fn record(&self, at: i64, samples: &[(String, Sample)]) {
        self.record_configured(at, samples, || |_| true);
    }

    /// Writes the samples taken at `at` (Unix seconds), deletes the history of removed servers and trims
    /// what is too old or too much, a bounded step at a time. A failure is logged once and never passed on.
    pub(crate) fn record_configured<F: Fn(&str) -> bool>(&self, at: i64, samples: &[(String, Sample)], configured: impl FnOnce() -> F) {
        let _writer = lock(&self.writer);
        let forget = std::mem::take(&mut *lock(&self.forget));
        let mut pending = std::mem::take(&mut *lock(&self.pending));
        // Take membership after draining, so events from a new profile cannot be filtered by an older snapshot.
        let present = configured();
        let samples: Vec<_> = samples.iter().filter(|(id, _)| !forget.contains(id) && present(id)).collect();
        // A worker may report its result after the last deletion pass already finished.
        pending.retain(|(endpoint, _)| !forget.contains(endpoint) && present(endpoint));
        if samples.is_empty() && forget.is_empty() && pending.is_empty() {
            return;
        }
        #[cfg(test)]
        if let Some(hook) = lock(&self.before_write).as_mut() {
            hook();
        }
        let mut store = lock(&self.store);
        let written = store.run(|db| {
            let tx = db.transaction()?;
            let mut unfinished = Vec::new();
            for endpoint in &forget {
                let id: Option<i64> = tx
                    .query_row("SELECT id FROM servers WHERE endpoint = ?1", [endpoint], |row| row.get(0))
                    .optional()?;
                let Some(id) = id else { continue };
                tx.execute("DELETE FROM markers WHERE server = ?1", [id])?;
                if delete_oldest(&tx, id, i64::MAX, STEP)? == STEP as usize {
                    unfinished.push(endpoint.clone());
                } else {
                    tx.execute("DELETE FROM servers WHERE id = ?1", [id])?;
                }
            }
            // Before the new rows, so they always have room.
            prune(&tx, at)?;
            let made_room = make_room(&tx)?;
            for (endpoint, sample) in &samples {
                tx.execute("INSERT OR IGNORE INTO servers (endpoint) VALUES (?1)", [endpoint])?;
                // A clock set back can bring a time already used: the newer sample takes its place.
                tx.execute(
                    "INSERT OR REPLACE INTO samples (server, at, players, cpu_tenths, memory)
                     SELECT id, ?2, ?3, ?4, ?5 FROM servers WHERE endpoint = ?1",
                    params![
                        endpoint,
                        at,
                        sample.players,
                        (f64::from(if sample.cpu.is_finite() {
                            sample.cpu.clamp(0.0, 100.0)
                        } else {
                            0.0
                        }) * 10.0)
                            .round() as i64,
                        i64::try_from(sample.memory).unwrap_or(i64::MAX)
                    ],
                )?;
            }
            markers::write(&tx, &pending)?;
            tx.commit()?;
            Ok((unfinished, made_room))
        });
        drop(store);
        match written {
            Ok((unfinished, made_room)) => {
                lock(&self.forget).extend(unfinished);
                if made_room && !self.full.swap(true, Ordering::AcqRel) {
                    crate::engine::write_app_log_as(
                        crate::engine::LogLevel::Warning,
                        "app",
                        "Server history has reached its size limit, so the oldest samples make room for new ones",
                    );
                }
                if self.failing.swap(false, Ordering::AcqRel) {
                    crate::engine::write_app_log("app", "Server history is being saved again");
                }
            }
            Err(error) => {
                // Tried again with the next sample, with what was removed meanwhile.
                lock(&self.forget).extend(forget);
                let mut newer = lock(&self.pending);
                pending.append(&mut newer);
                *newer = pending.split_off(pending.len().saturating_sub(markers::MAX_PENDING));
                drop(newer);
                if !self.failing.swap(true, Ordering::AcqRel) {
                    crate::engine::write_app_log_as(
                        crate::engine::LogLevel::Warning,
                        "app",
                        &format!("Server history couldn't be saved ({error}). The servers are watched as before; it is tried again every minute."),
                    );
                }
            }
        }
    }

    /// `endpoint`'s history over the last `range` seconds up to `now`, as at most `points` points.
    pub(crate) fn read(&self, endpoint: &str, range: i64, points: usize, now: i64) -> Result<Chart, String> {
        let points = points.clamp(1, MAX_POINTS) as i64;
        let step = (range / points).max(SAMPLE_SECS);
        // On whole steps, so the points stay put as time goes on.
        let from = (now - range).div_euclid(step) * step;
        let mut chart = Chart {
            from,
            to: now,
            step,
            ..Chart::default()
        };
        #[cfg(test)]
        if let Some(hook) = lock(&self.before_read).as_mut() {
            hook();
        }
        let Some(path) = lock(&self.path).clone() else { return Ok(chart) };
        // Nothing kept yet: no file is made just to find that out.
        if !path.try_exists().unwrap_or(true) {
            return Ok(chart);
        }
        // The chart's points begin on a whole step, but only samples inside the range count.
        let since = now - range;
        // A connection of its own, read only, so a reader never waits behind the writer's lock and never mends,
        // deletes or makes the file: a damaged one is left for the writer.
        Connection::open_with_flags(&path, OpenFlags::SQLITE_OPEN_READ_ONLY)
            .and_then(|mut db| {
                db.busy_timeout(Duration::from_millis(250))?;
                // One read transaction, so the version, the points and the latest sample are all of one write.
                let tx = db.transaction()?;
                if tx.pragma_query_value(None, "user_version", |row| row.get::<_, i64>(0))? != VERSION {
                    return Err(rusqlite::Error::SqliteFailure(
                        rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_NOTADB),
                        Some("unknown history version".into()),
                    ));
                }
                let id: Option<i64> = tx
                    .query_row("SELECT id FROM servers WHERE endpoint = ?1", [endpoint], |row| row.get(0))
                    .optional()?;
                let Some(id) = id else { return Ok(()) };
                chart.markers = markers::read(&tx, id, since, now)?;
                let mut buckets = tx.prepare_cached(
                    "SELECT (at - ?2) / ?3, count(*), max(players), total(players), max(cpu_tenths), total(cpu_tenths),
                            max(memory), total(memory)
                     FROM samples WHERE server = ?1 AND at >= ?5 AND at <= ?4
                     GROUP BY 1 ORDER BY 1",
                )?;
                let mut sums = [0.0; 3];
                let mut rows = buckets.query(params![id, from, step, now, since])?;
                while let Some(row) = rows.next()? {
                    let count: i64 = row.get(1)?;
                    let values = Sample::values(row.get(2)?, row.get(4)?, row.get(6)?);
                    let added = [row.get::<_, f64>(3)?, row.get::<_, f64>(5)? / 10.0, row.get::<_, f64>(7)?];
                    chart.samples += count as u64;
                    for metric in 0..3 {
                        chart.peak[metric] = chart.peak[metric].max(values[metric]);
                        sums[metric] += added[metric];
                    }
                    chart.points.push(Point {
                        at: from + row.get::<_, i64>(0)? * step,
                        values,
                    });
                }
                drop(rows);
                #[cfg(test)]
                if let Some(hook) = lock(&self.between_reads).as_mut() {
                    hook();
                }
                if chart.samples > 0 {
                    chart.average = sums.map(|sum| sum / chart.samples as f64);
                    chart.latest = tx
                        .query_row(
                            "SELECT players, cpu_tenths, memory FROM samples WHERE server = ?1 AND at >= ?2 AND at <= ?3
                             ORDER BY at DESC LIMIT 1",
                            params![id, since, now],
                            |row| Ok(Sample::values(row.get(0)?, row.get(1)?, row.get(2)?)),
                        )
                        .optional()?;
                }
                Ok(())
            })
            .map(|()| chart)
            .map_err(|error| error.to_string())
    }
}

/// Deletes up to `most` of server `id`'s oldest samples from before `before`, and says how many went.
fn delete_oldest(tx: &Connection, id: i64, before: i64, most: i64) -> rusqlite::Result<usize> {
    tx.execute(
        "DELETE FROM samples WHERE server = ?1 AND at IN
         (SELECT at FROM samples WHERE server = ?1 AND at < ?2 ORDER BY at LIMIT ?3)",
        params![id, before, most],
    )
}

/// Trims every server's samples, those of servers removed some other way included: older than `KEEP_FOR`,
/// more than a day ahead of `now` (a clock that was wrong), and past `MAX_ROWS`. A server left with none goes.
fn prune(tx: &Connection, now: i64) -> rusqlite::Result<()> {
    tx.execute("DELETE FROM markers WHERE at < ?1 OR at > ?2", params![now - KEEP_FOR, now + DAY])?;
    let ids: Vec<i64> = tx
        .prepare_cached("SELECT id FROM servers")?
        .query_map([], |row| row.get(0))?
        .collect::<Result<_, _>>()?;
    for id in ids {
        delete_oldest(tx, id, now - KEEP_FOR, STEP)?;
        tx.execute(
            "DELETE FROM samples WHERE server = ?1 AND at IN
             (SELECT at FROM samples WHERE server = ?1 AND at > ?2 ORDER BY at DESC LIMIT ?3)",
            params![id, now + DAY, STEP],
        )?;
        let rows: i64 = tx.query_row("SELECT count(*) FROM samples WHERE server = ?1", [id], |row| row.get(0))?;
        // Room for this pass's sample.
        if rows >= MAX_ROWS {
            delete_oldest(tx, id, i64::MAX, (rows + 1 - MAX_ROWS).min(STEP))?;
        } else if rows == 0 {
            tx.execute(
                "DELETE FROM servers WHERE id = ?1 AND NOT EXISTS (SELECT 1 FROM markers WHERE server = ?1)",
                [id],
            )?;
        }
    }
    Ok(())
}

/// When the file is nearly at its cap, as with many servers, deletes up to `STEP` of the oldest samples, shared
/// between the servers, so new ones still fit: the freed pages are used again. Says whether it had to.
fn make_room(tx: &Connection) -> rusqlite::Result<bool> {
    let pages = |name: &str| tx.pragma_query_value(None, name, |row| row.get::<_, i64>(0));
    let (used, most) = (pages("page_count")? - pages("freelist_count")?, pages("max_page_count")?);
    if used * 10 < most * 9 {
        return Ok(false);
    }
    // Events aren't given up for samples: they keep to their own count and age, and are small beside them.
    let ids: Vec<i64> = tx
        .prepare_cached("SELECT id FROM servers")?
        .query_map([], |row| row.get(0))?
        .collect::<Result<_, _>>()?;
    let each = STEP / (ids.len() as i64).max(1);
    for id in ids {
        delete_oldest(tx, id, i64::MAX, each.max(1))?;
    }
    Ok(true)
}

impl Store {
    /// Runs `work` on the database, opening it first if need be. A file found damaged is deleted and made
    /// again; one that is locked or can't be reached is left alone and tried again next time.
    fn run<R>(&mut self, work: impl FnOnce(&mut Connection) -> rusqlite::Result<R>) -> Result<R, String> {
        let Some(path) = self.path.clone() else {
            return Err("history isn't kept here".into());
        };
        if self.db.is_none() {
            if self.start_over {
                start_over(&path).map_err(|error| format!("{} couldn't be replaced: {error}", path.display()))?;
                self.start_over = false;
            }
            let db = match connect(&path, self.max_bytes) {
                Err(error) if damaged(&error) => {
                    start_over(&path).map_err(|error| format!("{} couldn't be replaced: {error}", path.display()))?;
                    connect(&path, self.max_bytes)
                }
                opened => opened,
            };
            self.db = Some(db.map_err(|error| error.to_string())?);
        }
        let Some(db) = self.db.as_mut() else { unreachable!() };
        work(db).map_err(|error| {
            // Opened afresh next time, which also lets go of a file another program wants.
            self.db = None;
            self.start_over = damaged(&error);
            error.to_string()
        })
    }
}

fn damaged(error: &rusqlite::Error) -> bool {
    matches!(
        error.sqlite_error_code(),
        Some(ErrorCode::DatabaseCorrupt | ErrorCode::NotADatabase)
    )
}

fn start_over(path: &Path) -> std::io::Result<()> {
    for suffix in ["", "-journal", "-wal", "-shm"] {
        let mut file = path.as_os_str().to_owned();
        file.push(suffix);
        match std::fs::remove_file(Path::new(&file)) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => return Err(error),
            _ => {}
        }
    }
    crate::engine::write_app_log_as(
        crate::engine::LogLevel::Warning,
        "app",
        &format!(
            "The server history at {} couldn't be read, so it starts again empty",
            path.display()
        ),
    );
    Ok(())
}

fn connect(path: &Path, max_bytes: i64) -> rusqlite::Result<Connection> {
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let db = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_CREATE)?;
    // Short, as the pass that writes also keeps the restart turns and player saves going.
    db.busy_timeout(Duration::from_millis(250))?;
    let page: i64 = db.pragma_query_value(None, "page_size", |row| row.get(0))?;
    db.pragma_update(None, "max_page_count", max_bytes / page.max(512))?;
    match db.pragma_query_value(None, "user_version", |row| row.get::<_, i64>(0))? {
        0 => db.execute_batch(SCHEMA)?,
        VERSION => {}
        // Not ours, or from a newer version: as the history is only a convenience, it starts again.
        _ => {
            return Err(rusqlite::Error::SqliteFailure(
                rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_NOTADB),
                Some("unknown history version".into()),
            ))
        }
    }
    // Additive v1 extension. Older Hub builds discard databases with an unknown version.
    markers::migrate(&db)?;
    Ok(db)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The folder first, so it is dropped last, once the database is closed.
    fn kept(name: &str) -> (crate::paths::TestDir, History, PathBuf) {
        let dir = crate::paths::TestDir::new(&format!("hub-history-{name}"));
        let history = History::default();
        let path = dir.join("history.db");
        history.keep_at(path.clone());
        (dir, history, path)
    }

    fn sample(players: u32, cpu: f32, memory: u64) -> Sample {
        Sample { players, cpu, memory }
    }

    fn rows(path: &Path, endpoint: &str) -> i64 {
        Connection::open(path)
            .unwrap()
            .query_row(
                "SELECT count(*) FROM samples JOIN servers ON servers.id = samples.server WHERE endpoint = ?1",
                [endpoint],
                |row| row.get(0),
            )
            .unwrap()
    }

    const NOW: i64 = 1_800_000_000;

    #[test]
    fn server_stats_charts_reject_bad_timestamps_scales_and_ranges() {
        let (_dir, history, _) = kept("stats-validation");
        history.record(NOW, &[("a".into(), sample(3, 12.0, 4096))]);
        for (index, &(_, seconds)) in RANGES.iter().enumerate() {
            let chart = history.read("a", seconds, CHART_POINTS, NOW + 13).unwrap();
            assert!(chart.valid_for(index));
            assert!(!chart.valid_for((index + 1) % RANGES.len()));
            let mut bad = chart.clone();
            bad.points[0].at = i64::MAX;
            assert!(!bad.valid_for(index));
            let mut bad = chart.clone();
            bad.peak[1] = 0.0;
            assert!(!bad.valid_for(index));
            assert!(!Chart { from: i64::MIN, ..chart }.valid_for(index));
        }
    }

    #[test]
    fn server_stats_prefer_running_ports_and_discard_old_readings_when_stopped() {
        let server = crate::config::Server::default();
        let mut live = crate::engine::Live {
            state: crate::engine::State::Running,
            started: Some(std::time::Instant::now()),
            run_binds: Some(crate::launch::Effective {
                port: 7981,
                ..Default::default()
            }),
            console_down: true,
            not_responding: true,
            ..Default::default()
        };
        let running = ServerStats::capture(&server, &live);
        assert_eq!(running.game_port, 7981);
        assert!(running.verified_ports && running.unresponsive && !running.console_down);
        live.state = crate::engine::State::Stopped;
        let stopped = ServerStats::capture(&server, &live);
        assert_eq!(stopped.game_port, server.port);
        assert!(!stopped.verified_ports && !stopped.unresponsive && stopped.uptime.is_none());
    }

    #[test]
    fn reg_f5_samples_read_back_by_range_with_peak_average_and_latest() {
        let (_dir, history, _) = kept("range");
        assert_eq!(history.read("a", 3600, 300, NOW).unwrap().points, vec![], "nothing kept yet");
        history.record(NOW - 7200, &[("a".into(), sample(9, 90.0, 9000))]);
        history.record(
            NOW - 120,
            &[("a".into(), sample(2, 10.0, 1000)), ("b".into(), sample(7, 70.0, 7000))],
        );
        history.record(NOW - 60, &[("a".into(), sample(4, 20.5, 3000))]);
        let chart = history.read("a", 3600, 300, NOW).unwrap();
        assert_eq!(chart.samples, 2, "the one from two hours ago and the other server's are left out");
        assert_eq!(chart.step, 60, "never finer than the sampling");
        assert_eq!(chart.points.len(), 2);
        assert_eq!(chart.peak, [4.0, 20.5, 3000.0]);
        assert_eq!(chart.average, [3.0, 15.25, 2000.0]);
        assert_eq!(chart.latest, Some([4.0, 20.5, 3000.0]));
        assert_eq!(history.read("a", 3 * 3600, 300, NOW).unwrap().samples, 3);
        assert_eq!(
            history.read("unknown", 3600, 300, NOW).unwrap(),
            Chart {
                from: chart.from,
                to: NOW,
                step: 60,
                ..Chart::default()
            }
        );
    }

    #[test]
    fn reg_f5_downsampling_keeps_each_stretchs_highest_and_breaks_at_gaps() {
        let (_dir, history, _) = kept("buckets");
        // Ten minutes of samples, one with a spike, then forty minutes stopped, then ten more.
        for minute in 0..10 {
            let players = if minute == 3 { 50 } else { 5 };
            history.record(NOW - 3600 + minute * 60, &[("a".into(), sample(players, 1.0, 100))]);
        }
        for minute in 50..60 {
            history.record(NOW - 3600 + minute * 60, &[("a".into(), sample(1, 1.0, 100))]);
        }
        let chart = history.read("a", 3600, 6, NOW).unwrap();
        assert_eq!(chart.step, 600, "an hour as six points");
        assert_eq!(chart.from % 600, 0, "points on whole steps");
        assert!(chart.points.len() <= 7);
        assert!(
            chart.points.iter().any(|point| point.values[0] == 50.0),
            "the spike shows: {:?}",
            chart.points
        );
        assert_eq!(chart.samples, 20);
        assert_eq!(
            chart.average[0],
            (9.0 * 5.0 + 50.0 + 10.0) / 20.0,
            "averaged over every sample, not every point"
        );
        let gaps = chart
            .points
            .windows(2)
            .filter(|pair| broken(pair[0].at, pair[1].at, chart.step))
            .count();
        assert_eq!(gaps, 1, "one break, where it was stopped: {:?}", chart.points);
        assert!(
            !broken(0, 61, 60) && !broken(0, 179, 60) && broken(0, 181, 60),
            "a late sample is no gap"
        );
        assert_eq!(
            history.read("a", 30 * DAY, 1_000_000, NOW).unwrap().step,
            30 * DAY / MAX_POINTS as i64,
            "points are capped"
        );
    }

    #[test]
    fn reg_f5_old_and_excess_rows_are_trimmed_in_bounded_steps() {
        let (_dir, history, path) = kept("prune");
        history.record(NOW, &[("a".into(), sample(1, 1.0, 1))]);
        {
            let db = Connection::open(&path).unwrap();
            db.execute_batch("BEGIN").unwrap();
            let insert = |at: i64| {
                db.execute("INSERT INTO samples SELECT id, ?1, 0, 0, 0 FROM servers WHERE endpoint = 'a'", [at])
                    .unwrap();
            };
            for at in 0..(STEP + 500) {
                insert(NOW - KEEP_FOR - 10_000 - at);
            }
            insert(NOW + 2 * DAY);
            db.execute_batch("COMMIT").unwrap();
        }
        history.record(NOW + 60, &[("a".into(), sample(1, 1.0, 1))]);
        assert_eq!(rows(&path, "a"), 500 + 2, "one step of old rows and the one from the future went");
        history.record(NOW + 120, &[("a".into(), sample(1, 1.0, 1))]);
        assert_eq!(rows(&path, "a"), 3, "the rest went on the next pass");

        {
            let db = Connection::open(&path).unwrap();
            db.execute_batch("BEGIN").unwrap();
            for at in 0..(MAX_ROWS + 10) {
                db.execute(
                    "INSERT INTO samples SELECT id, ?1, 0, 0, 0 FROM servers WHERE endpoint = 'a'",
                    [NOW - at * 2 - 1],
                )
                .unwrap();
            }
            db.execute_batch("COMMIT").unwrap();
        }
        history.record(NOW + 180, &[("a".into(), sample(1, 1.0, 1))]);
        assert_eq!(rows(&path, "a"), MAX_ROWS, "no more than the cap");
    }

    #[test]
    fn reg_f5_a_removed_server_takes_its_history_and_a_new_one_starts_empty() {
        let (_dir, history, path) = kept("forget");
        history.record(NOW - 60, &[("a".into(), sample(3, 1.0, 1)), ("b".into(), sample(4, 1.0, 1))]);
        let old_id: i64 = Connection::open(&path)
            .unwrap()
            .query_row("SELECT id FROM servers WHERE endpoint = 'a'", [], |row| row.get(0))
            .unwrap();
        history.forget("a");
        assert!(history.forgetting());
        history.record(NOW, &[("a".into(), sample(3, 1.0, 1)), ("b".into(), sample(4, 1.0, 1))]);
        assert!(!history.forgetting());
        assert_eq!(rows(&path, "a"), 0, "no sample of a removed server is written either");
        assert_eq!(rows(&path, "b"), 2);
        // The next server to take the first place has an id of its own, and nothing of the last one's.
        history.record(NOW + 60, &[("c".into(), sample(1, 1.0, 1))]);
        let chart = history.read("c", 3600, 60, NOW + 60).unwrap();
        assert_eq!(chart.samples, 1);
        let new_id: i64 = Connection::open(&path)
            .unwrap()
            .query_row("SELECT id FROM servers WHERE endpoint = 'c'", [], |row| row.get(0))
            .unwrap();
        assert_ne!(new_id, old_id, "ids aren't handed on");
    }

    #[test]
    fn reg_f5_a_corrupt_file_starts_again_and_a_locked_one_is_left_alone() {
        let (dir, history, path) = kept("corrupt");
        std::fs::create_dir_all(&*dir).unwrap();
        std::fs::write(&path, vec![b'x'; 8192]).unwrap();
        assert!(history.read("a", 3600, 60, NOW).is_err(), "a reader says it can't");
        assert_eq!(std::fs::read(&path).unwrap(), vec![b'x'; 8192], "and leaves the file to the writer");
        history.record(NOW, &[("a".into(), sample(1, 1.0, 1))]);
        assert_eq!(rows(&path, "a"), 1, "a damaged file is made again");
        let writing = lock(&history.store);
        assert_eq!(
            history.read("a", 3600, 60, NOW).unwrap().samples,
            1,
            "a read never waits on the writer"
        );
        drop(writing);
        Connection::open(&path).unwrap().execute_batch("PRAGMA user_version = 7").unwrap();
        assert!(history.read("a", 3600, 60, NOW).is_err(), "nor reads a file it doesn't know");
        assert_eq!(rows(&path, "a"), 1, "nor starts it again");
        Connection::open(&path).unwrap().execute_batch("PRAGMA user_version = 1").unwrap();

        let (_dir, history, path) = kept("locked");
        history.record(NOW, &[("a".into(), sample(1, 1.0, 1))]);
        let other = Connection::open(&path).unwrap();
        other.execute_batch("BEGIN EXCLUSIVE").unwrap();
        history.record(NOW + 60, &[("a".into(), sample(2, 1.0, 1))]);
        assert!(
            history.failing.load(Ordering::SeqCst),
            "a locked file fails this pass without stopping anything"
        );
        assert!(history.read("a", 3600, 60, NOW + 60).is_err(), "and is said to fail when read");
        history.forget("b");
        assert!(
            !history.forgetting(),
            "a removal waits for the next sample, not the next second, while it fails"
        );
        other.execute_batch("ROLLBACK").unwrap();
        drop(other);
        history.record(NOW + 120, &[("a".into(), sample(3, 1.0, 1))]);
        assert!(!history.failing.load(Ordering::SeqCst));
        assert!(lock(&history.forget).is_empty(), "and goes with it");
        assert_eq!(rows(&path, "a"), 2, "the locked file was kept, not started again");

        let history = History::default();
        assert!(!history.due(Instant::now()), "nothing is sampled unless kept");
        history.forget("a");
        assert!(!history.forgetting());
    }

    #[test]
    fn reg_f5_samples_are_spaced_a_minute_apart() {
        let (_dir, history, _) = kept("spacing");
        let start = Instant::now();
        assert!(history.due(start));
        assert!(!history.due(start + Duration::from_secs(59)));
        assert!(history.due(start + SAMPLE_EVERY));
        assert!(!history.due(start + SAMPLE_EVERY + Duration::from_secs(1)));
    }

    fn all_rows(path: &Path) -> i64 {
        Connection::open(path)
            .unwrap()
            .query_row("SELECT count(*) FROM samples", [], |row| row.get(0))
            .unwrap()
    }

    #[test]
    fn reg_f5_a_full_file_drops_its_oldest_samples_and_keeps_recording() {
        let (_dir, history, path) = kept("full");
        const CAP: i64 = 128 * 1024;
        lock(&history.store).max_bytes = CAP;
        // As many servers as fill the file within a few hundred minutes, every sample younger than 30 days.
        let servers: Vec<(String, Sample)> = (0..50).map(|n| (format!("server-{n}"), sample(n, 3.0, 4))).collect();
        for pass in 0..300 {
            history.record(NOW + pass * 60, &servers);
            assert!(!history.failing.load(Ordering::SeqCst), "pass {pass} was written");
            assert!(std::fs::metadata(&path).unwrap().len() <= CAP as u64, "pass {pass} kept to the cap");
        }
        assert!(history.full.load(Ordering::SeqCst), "the cap was reached, and said once");
        assert!(all_rows(&path) < 300 * 50, "the oldest went to make room");
        let chart = history.read("server-7", 3600, 60, NOW + 299 * 60).unwrap();
        assert_eq!(chart.latest, Some([7.0, 3.0, 4.0]), "the newest sample is there");
        assert!(
            rows(&path, "server-0") < 300 && rows(&path, "server-49") < 300,
            "every server gave up some"
        );
    }

    #[test]
    fn reg_f5_a_read_sees_one_write_from_its_points_to_its_latest_sample() {
        let (_dir, history, path) = kept("snapshot");
        history.record(NOW - 120, &[("a".into(), sample(3, 1.0, 1))]);
        let wrote = std::sync::Arc::new(Mutex::new(None));
        let (said, file) = (wrote.clone(), path.clone());
        *lock(&history.between_reads) = Some(Box::new(move || {
            // Another write, landing between the read's two queries if it could.
            let other = Connection::open(&file).unwrap();
            other.busy_timeout(Duration::ZERO).unwrap();
            let insert = "INSERT INTO samples SELECT id, ?1, 9, 90, 9 FROM servers WHERE endpoint = 'a'";
            *lock(&said) = Some(other.execute(insert, [NOW - 60]).is_ok());
        }));
        let chart = history.read("a", 3600, 60, NOW).unwrap();
        assert_eq!(*lock(&wrote), Some(false), "the write waited for the read");
        assert_eq!(
            (chart.peak[0], chart.latest),
            (3.0, Some([3.0, 1.0, 1.0])),
            "one write's view throughout"
        );
        *lock(&history.between_reads) = None;
        Connection::open(&path)
            .unwrap()
            .execute(
                "INSERT INTO samples SELECT id, ?1, 9, 90, 9 FROM servers WHERE endpoint = 'a'",
                [NOW - 60],
            )
            .unwrap();
        assert_eq!(
            history.read("a", 3600, 60, NOW).unwrap().latest,
            Some([9.0, 9.0, 9.0]),
            "and is seen after it"
        );
    }

    #[test]
    fn reg_f5_a_range_counts_no_sample_from_before_it_whatever_its_steps() {
        let (_dir, history, _) = kept("cutoff");
        // Seven days as 2016-second steps, the first of which begins 288 seconds before the range does.
        let range = 7 * DAY;
        history.record(NOW - range - 100, &[("a".into(), sample(99, 99.0, 99))]);
        history.record(NOW - 60, &[("a".into(), sample(1, 1.0, 1))]);
        let chart = history.read("a", range, CHART_POINTS, NOW).unwrap();
        assert!(chart.from < NOW - range - 100, "the first step begins before the range");
        assert_eq!((chart.samples, chart.peak), (1, [1.0, 1.0, 1.0]), "yet only the range is counted");
    }

    #[test]
    fn reg_f5_the_api_names_four_ranges_and_says_only_times_and_the_three_values() {
        assert_eq!(range_seconds("1h"), Some(3600));
        assert_eq!(range_seconds("30d"), Some(30 * DAY));
        for bad in ["", "1H", "2h", "24", " 7d", "7d "] {
            assert_eq!(range_seconds(bad), None, "{bad:?}");
        }
        let (_dir, history, _) = kept("json");
        history.record(NOW - 60, &[("a".into(), sample(3, 12.5, 4096))]);
        let json = history.read("a", 3600, CHART_POINTS, NOW).unwrap().to_json("1h");
        let keys = |value: &serde_json::Value| {
            let mut keys: Vec<_> = value.as_object().unwrap().keys().cloned().collect();
            keys.sort();
            keys
        };
        assert_eq!(
            keys(&json),
            [
                "average",
                "from",
                "latest",
                "peak",
                "points",
                "range",
                "samples",
                "stepSeconds",
                "to"
            ]
        );
        assert_eq!(keys(&json["points"][0]), ["at", "cpu", "memory", "players"]);
        assert_eq!(json["latest"], serde_json::json!({ "players": 3.0, "cpu": 12.5, "memory": 4096.0 }));
    }

    #[test]
    fn extreme_cpu_and_large_memory_sums_do_not_poison_or_overflow_charts() {
        let (_dir, history, _) = kept("extreme");
        history.record(NOW - 180, &[("a".into(), sample(1, f32::NAN, i64::MAX as u64))]);
        history.record(NOW - 120, &[("a".into(), sample(1, f32::INFINITY, i64::MAX as u64))]);
        history.record(NOW - 60, &[("a".into(), sample(1, -5.0, i64::MAX as u64))]);
        let chart = history.read("a", 3600, 1, NOW).unwrap();
        assert_eq!(chart.samples, 3);
        assert!(chart.peak[1] >= 0.0 && chart.peak[1] <= 100.0);
        assert!(chart.average[2] > 0.0);
        let full = history.read("a", 3600, CHART_POINTS, NOW).unwrap();
        assert!(full.valid_for(0));
    }

    #[test]
    fn server_stats_capture_clamps_non_finite_cpu_to_zero() {
        let server = crate::config::Server::default();
        for bad in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
            let live = crate::engine::Live {
                state: crate::engine::State::Running,
                cpu: bad,
                ..Default::default()
            };
            let stats = ServerStats::capture(&server, &live);
            assert_eq!(stats.cpu, 0.0);
            assert!(stats.valid());
        }
    }
}
