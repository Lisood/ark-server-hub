//! Local startup observations. Only the current run's game-ready event can commit a sample.
use super::*;
use crate::config::MAX_PARALLEL_STARTS;
use serde::{Deserialize, Serialize};
use std::hash::{DefaultHasher, Hash, Hasher};

const DAY: i64 = 86_400;
const KEEP: usize = 6;
const MAX_RECORDS: usize = 1024;
const MAX_BYTES: u64 = 512 * 1024;
const GIB: u64 = 1 << 30;

// An opaque local key avoids recording paths, names, command lines or credentials.
// A changed hash after a toolchain upgrade just means starting cold.
fn key(server: &Server) -> u64 {
    let mut hash = DefaultHasher::new();
    (
        &server.endpoint,
        &server.folder,
        &server.map,
        &server.mods,
        &server.disabled_mods,
        &server.passive_mods,
        &server.dev_mods,
    )
        .hash(&mut hash);
    hash.finish()
}

#[derive(Default)]
pub(crate) struct Observation {
    key: u64,
    peak: u64,
    samples: u32,
    total_loads: u64,
    max_overlap: u32,
    saturated: u32,
    maintenance: bool,
    last: Option<Instant>,
}

impl Live {
    pub(crate) fn measure_load_peak(&mut self, bytes: u64) {
        if let Some(run) = &mut self.load_observation {
            run.peak = run.peak.max(bytes);
        }
    }

    pub(super) fn peak_budget(&self) -> u64 {
        self.load_peak
            .max(
                self.load_observation
                    .as_ref()
                    .filter(|_| self.loading_map())
                    .map_or(0, |run| run.peak),
            )
            .max(self.memory)
            .max(self.private_commit.unwrap_or(0))
    }

    pub(super) fn predicted_peak(&self, server: &Server) -> Option<u64> {
        (self.load_peak > 0 && self.forecast_key == Some(key(server))).then_some(self.load_peak)
    }
}

#[derive(Clone, Serialize, Deserialize)]
struct Record {
    key: u64,
    at: i64,
    seconds: u32,
    peak: u64,
    overlap: u32,
}

#[derive(Default)]
struct Wave {
    overloaded: Option<u64>,
    changed: bool,
    clean: u32,
}

#[derive(Clone, Serialize, Deserialize)]
struct Saved {
    version: u32,
    processors: usize,
    limit: u32,
    limit_at: i64,
    #[serde(default)]
    healthy: u32,
    #[serde(default)]
    probe_wait: u32,
    #[serde(default)]
    last_probe: u32,
    records: VecDeque<Record>,
}

impl Saved {
    fn empty() -> Self {
        Self {
            version: 1,
            processors: thread::available_parallelism().map_or(1, usize::from),
            limit: MAX_PARALLEL_STARTS,
            limit_at: 0,
            healthy: 0,
            probe_wait: 2,
            last_probe: 0,
            records: VecDeque::new(),
        }
    }

    fn read(path: &Path, now: i64) -> Option<Self> {
        use std::io::Read;
        let file = fs::File::open(path).ok()?;
        let metadata = file.metadata().ok()?;
        if !metadata.is_file() || metadata.len() > MAX_BYTES {
            return None;
        }
        let mut saved: Self = serde_json::from_reader(file.take(MAX_BYTES)).ok()?;
        if saved.version != 1 || saved.processors != Self::empty().processors || saved.records.len() > MAX_RECORDS {
            return None;
        }
        saved.records.retain(|r| {
            (now - 30 * DAY..=now).contains(&r.at)
                && (1..=7200).contains(&r.seconds)
                && r.peak <= 1024 * GIB
                && r.overlap <= MAX_PARALLEL_STARTS
        });
        saved.expire_limit(now);
        Some(saved)
    }

    fn expire_limit(&mut self, now: i64) {
        if !(1..=MAX_PARALLEL_STARTS).contains(&self.limit) {
            self.limit = MAX_PARALLEL_STARTS;
        }
        if !(now - 7 * DAY..=now).contains(&self.limit_at) {
            // An idle host can try one more slot. Reopening the same stale
            // file must never jump straight back to the configured maximum.
            if self.limit < MAX_PARALLEL_STARTS {
                self.limit += 1;
                self.last_probe = self.limit;
            } else {
                self.last_probe = 0;
            }
            self.limit_at = now;
            self.healthy = 0;
        }
        self.probe_wait = self.probe_wait.clamp(2, 8);
        self.healthy = self.healthy.min(self.probe_wait - 1);
    }

    fn predict(&self, id: u64, entry: &mut Live) -> usize {
        let recent = self.records.iter().filter(|r| r.key == id).take(KEEP);
        let mut times = Vec::with_capacity(KEEP);
        let mut peak = 0;
        for sample in recent {
            times.push(sample.seconds);
            peak = peak.max(sample.peak);
        }
        times.sort_unstable();
        entry.forecast_key = Some(id);
        entry.last_load = times.get(times.len() / 2).map(|seconds| Duration::from_secs(u64::from(*seconds)));
        entry.load_peak = peak;
        times.len()
    }

    fn record(&mut self, sample: Record) {
        let mut count = 0;
        self.records.retain(|old| {
            if !(sample.at - 30 * DAY..=sample.at).contains(&old.at) {
                return false;
            }
            if old.key != sample.key {
                return true;
            }
            count += 1;
            count < KEEP
        });
        // Keep the newest records when this map's rolling window fills.
        self.records.push_front(sample);
        self.records.truncate(MAX_RECORDS);
    }
}

impl Wave {
    fn tune(&mut self, saved: &mut Saved, sample: &Record, pressure: bool, max_overlap: u32, last: bool) -> Option<String> {
        let loads = sample.overlap;
        if self.changed || loads == 0 || max_overlap > saved.limit {
            return None;
        }
        // Compare maps only with themselves. A bigger wave can take longer per
        // map and still be faster overall. Allow 20% extra time per map.
        let mut previous: Vec<_> = saved
            .records
            .iter()
            .filter(|r| r.key == sample.key && r.overlap > 0 && r.overlap < loads)
            .map(|r| r.seconds * 100 / r.overlap)
            .collect();
        previous.sort_unstable();
        let mut peers: Vec<_> = saved
            .records
            .iter()
            .filter(|r| r.key == sample.key && r.overlap == loads)
            .map(|r| r.seconds)
            .collect();
        peers.sort_unstable();
        // Machines that always run the same batch have no lighter baseline.
        // Require two prior clean runs and a large change on two different maps.
        let stalled = peers.len() >= 2 && sample.seconds > 30 && sample.seconds > 2 * peers[peers.len() / 2];
        let slower = stalled
            || previous
                .get(previous.len() / 2)
                .is_some_and(|per_map| sample.seconds > 30 && sample.seconds * 100 / loads > per_map * 12 / 10);
        let reason = if loads > 1 && (pressure || slower) {
            saved.healthy = 0;
            self.clean = 0;
            match self.overloaded {
                None => {
                    self.overloaded = Some(sample.key);
                    return None;
                }
                Some(first) if first == sample.key => return None,
                _ => {}
            }
            saved.probe_wait = if saved.last_probe == max_overlap {
                (saved.probe_wait * 2).min(8)
            } else {
                2
            };
            saved.last_probe = 0;
            saved.limit = max_overlap.saturating_sub(1).max(1);
            "two maps showed sustained CPU pressure or lower throughput"
        } else if saved.limit < MAX_PARALLEL_STARTS && self.overloaded.is_none() {
            if pressure {
                saved.healthy = 0;
                self.changed = true;
                return None;
            }
            self.clean += u32::from(max_overlap == saved.limit);
            // A fast pair can finish while a third map is still struggling.
            if !last || self.clean < saved.limit.min(2) {
                return None;
            }
            self.changed = true;
            saved.limit_at = sample.at;
            saved.healthy += 1;
            if saved.healthy < saved.probe_wait {
                return None;
            }
            saved.healthy = 0;
            saved.limit += 1;
            saved.last_probe = saved.limit;
            "healthy groups completed, trying one more slot"
        } else {
            return None;
        };
        self.changed = true;
        saved.limit_at = sample.at;
        Some(format!("Learned host limit {} ({reason})", saved.limit))
    }
}

pub(super) struct History {
    path: Option<PathBuf>,
    saved: Mutex<(Saved, Wave)>,
    writer: Mutex<()>,
}

impl History {
    pub(super) fn open(path: Option<PathBuf>) -> Self {
        let saved = path
            .as_ref()
            .and_then(|path| Saved::read(path, Local::now().timestamp()))
            .unwrap_or_else(Saved::empty);
        Self {
            path,
            saved: Mutex::new((saved, Wave::default())),
            writer: Mutex::new(()),
        }
    }

    pub(super) fn restore(&self, server: &Server, entry: &mut Live) {
        let id = key(server);
        if entry.forecast_key != Some(id) {
            lock(&self.saved).0.predict(id, entry);
        }
    }

    pub(super) fn limit(&self) -> u32 {
        let mut guard = lock(&self.saved);
        guard.0.expire_limit(chrono::Utc::now().timestamp());
        guard.0.limit
    }

    pub(super) fn begin(&self, live: &mut [Live], index: usize, server: &Server) {
        if !live.iter().any(Live::loading_map) {
            lock(&self.saved).1 = Wave::default();
        }
        let entry = &mut live[index];
        self.restore(server, entry);
        entry.load_observation = Some(Observation {
            key: key(server),
            maintenance: !entry.mod_updates.is_empty(),
            ..Observation::default()
        });
    }

    fn finish(&self, entry: &mut Live, elapsed: Duration, server: &Server, managed: bool, last: bool) -> Option<String> {
        let run = entry.load_observation.take()?;
        let seconds = elapsed.as_secs();
        if run.key != key(server) {
            self.restore(server, entry);
            return None;
        }
        if entry.adopted || !(1..=7200).contains(&seconds) || run.peak > 1024 * GIB {
            return None;
        }
        let overlap = if managed && !run.maintenance && run.samples >= 3 {
            ((run.total_loads + u64::from(run.samples / 2)) / u64::from(run.samples)).min(u64::from(MAX_PARALLEL_STARTS)) as u32
        } else {
            0
        };
        let sample = Record {
            key: run.key,
            at: Local::now().timestamp(),
            seconds: seconds as u32,
            peak: if run.peak >= GIB { run.peak } else { 0 },
            overlap,
        };
        let mut guard = lock(&self.saved);
        let (saved, feedback) = &mut *guard;
        let pressure = run.samples >= 10 && run.saturated >= run.samples.div_ceil(2);
        if run.maintenance {
            feedback.changed = true;
        }
        let change = feedback.tune(saved, &sample, pressure, run.max_overlap, last);
        saved.record(sample);
        let count = saved.predict(run.key, entry);
        let typical = entry.last_load.unwrap_or_default().as_secs();
        let memory = if entry.load_peak == 0 {
            String::new()
        } else {
            format!(", peak {:.1} GiB", entry.load_peak as f64 / GIB as f64)
        };
        let change = change.map_or_else(String::new, |text| format!(". {text}"));
        Some(format!(
            "Startup history · {count} successful loads, typical {}m {:02}s{memory}{change}",
            typical / 60,
            typical % 60
        ))
    }

    fn save(&self) -> io::Result<()> {
        let Some(path) = &self.path else { return Ok(()) };
        // Take a fresh snapshot after obtaining the write turn. Never hold
        // live, settings or the learning lock over serialization or disk I/O.
        let _turn = lock(&self.writer);
        let snapshot = lock(&self.saved).0.clone();
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        atomic_write(path, &serde_json::to_vec(&snapshot)?)
    }
}

impl Engine {
    pub(crate) fn tracking_loads(&self) -> bool {
        self.live()
            .iter()
            .any(|entry| entry.state == State::Starting && entry.load_observation.is_some())
    }

    pub(crate) fn observe_loads(&self) {
        let now = Instant::now();
        let busy = self.start_cpu_limit.load(Ordering::Relaxed) == 1;
        let mut live = self.live();
        let maintenance =
            self.cache_busy.load(Ordering::Acquire) || live.iter().any(|entry| entry.state.is_steam_job() || entry.backing_up);
        let active = live
            .iter()
            .filter(|entry| entry.state == State::Starting && !entry.launching)
            .count();
        for entry in live.iter_mut().filter(|entry| entry.state == State::Starting && !entry.launching) {
            let Some(run) = &mut entry.load_observation else { continue };
            run.maintenance |= maintenance;
            if run.last.is_some_and(|last| now.duration_since(last) < Duration::from_secs(2)) {
                continue;
            }
            run.last = Some(now);
            run.samples += 1;
            run.total_loads += active as u64;
            run.max_overlap = run.max_overlap.max(active as u32);
            run.saturated += u32::from(busy);
        }
    }

    pub(crate) fn finish_learning(
        &self,
        entry: &mut Live,
        elapsed: Duration,
        server: &Server,
        managed: bool,
        last: bool,
    ) -> Option<String> {
        self.startup_history.finish(entry, elapsed, server, managed, last)
    }

    pub(crate) fn save_startup_history(&self) {
        if !self.config().no_save {
            if let Err(error) = self.startup_history.save() {
                write_app_log("Hub", &format!("Could not save startup history: {error}"));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::startup::START_PAUSED;
    use crate::paths::TestDir;

    fn sample(key: u64, seconds: u32, overlap: u32) -> Record {
        Record {
            key,
            at: chrono::Utc::now().timestamp(),
            seconds,
            peak: 8 * GIB,
            overlap,
        }
    }

    #[test]
    fn successful_loads_survive_reopening_and_follow_the_profile_and_mods() {
        let root = TestDir::new("startup-window");
        let path = root.join("startup-history.json");
        let history = History::open(Some(path.clone()));
        let mut server = Server {
            endpoint: "private-instance".into(),
            map: "Ragnarok".into(),
            ..Default::default()
        };
        let mut live = [Live::default()];
        for seconds in [1800, 302, 299, 300, 301, 300, 900] {
            history.begin(&mut live, 0, &server);
            live[0].measure_load_peak(if seconds == 1800 { 24 * GIB } else { 10 * GIB });
            live[0].measure_load_peak(8 * GIB);
            let elapsed = Duration::from_secs(seconds);
            assert!(history.finish(&mut live[0], elapsed, &server, true, true).is_some());
            assert!(history.finish(&mut live[0], elapsed, &server, true, true).is_none());
        }
        history.save().unwrap();
        assert!(!fs::read_to_string(&path).unwrap().contains("private-instance"));
        let reopened = History::open(Some(path));
        assert_eq!(lock(&reopened.saved).0.records.len(), KEEP);
        let mut entry = Live::default();
        reopened.restore(&server, &mut entry);
        assert_eq!(entry.last_load, Some(Duration::from_secs(301)));
        assert_eq!(entry.predicted_peak(&server), Some(10 * GIB));
        server.mods.push(42);
        assert_eq!(entry.predicted_peak(&server), None);
        reopened.restore(&server, &mut entry);
        assert_eq!(entry.last_load, None);
        assert_eq!(entry.load_peak, 0);
    }

    #[test]
    fn failed_adopted_or_reconfigured_runs_do_not_train_the_host() {
        let history = History::open(None);
        let mut server = Server::default();
        let mut live = [Live::default()];
        history.begin(&mut live, 0, &server);
        live[0].measure_load_peak(40 * GIB);
        assert_eq!(live[0].peak_budget(), 0);
        history.begin(&mut live, 0, &server);
        live[0].adopted = true;
        let elapsed = Duration::from_secs(90);
        assert!(history.finish(&mut live[0], elapsed, &server, true, true).is_none());
        live[0].adopted = false;
        history.begin(&mut live, 0, &server);
        server.map.push_str("_changed");
        assert!(history.finish(&mut live[0], elapsed, &server, true, true).is_none());
        assert!(lock(&history.saved).0.records.is_empty());
    }

    #[test]
    fn invalid_old_or_foreign_history_falls_back_to_safe_defaults() {
        let root = TestDir::new("startup-bad-data");
        let path = root.join("startup-history.json");
        fs::create_dir_all(&*root).unwrap();
        fs::write(&path, b"{").unwrap();
        assert_eq!(History::open(Some(path.clone())).limit(), MAX_PARALLEL_STARTS);
        let mut data = Saved::empty();
        let now = chrono::Utc::now().timestamp();
        data.limit = 2;
        data.limit_at = now - 8 * DAY;
        data.records.push_front(Record {
            at: now - 31 * DAY,
            ..sample(1, 120, 1)
        });
        data.records.push_front(Record {
            at: now + DAY,
            ..sample(2, 120, 1)
        });
        data.records.push_front(sample(3, 120, 1));
        fs::write(&path, serde_json::to_vec(&data).unwrap()).unwrap();
        let restored = Saved::read(&path, now).unwrap();
        assert_eq!(restored.records.len(), 1);
        assert_eq!((restored.limit, restored.last_probe), (3, 3));
        data.processors += 1;
        fs::write(&path, serde_json::to_vec(&data).unwrap()).unwrap();
        assert!(Saved::read(&path, now).is_none());
    }

    #[test]
    fn a_fresh_host_at_the_ceiling_has_not_probed_an_extra_slot() {
        let mut saved = Saved::empty();
        saved.expire_limit(chrono::Utc::now().timestamp());
        assert_eq!((saved.limit, saved.last_probe), (MAX_PARALLEL_STARTS, 0));
        let mut wave = Wave::default();
        for id in [1, 2] {
            wave.tune(
                &mut saved,
                &sample(id, 300, MAX_PARALLEL_STARTS),
                true,
                MAX_PARALLEL_STARTS,
                id == 2,
            );
        }
        assert_eq!((saved.limit, saved.probe_wait), (MAX_PARALLEL_STARTS - 1, 2));
    }

    #[test]
    fn same_size_groups_detect_storage_slowdowns_and_failed_probes_back_off() {
        let mut saved = Saved::empty();
        saved.limit = 3;
        saved.last_probe = 3;
        let mut wave = Wave::default();
        for id in [1, 2] {
            saved.record(sample(id, 80, 3));
            saved.record(sample(id, 100, 3));
            wave.tune(&mut saved, &sample(id, 400, 3), false, 3, id == 2);
        }
        assert_eq!((saved.limit, saved.probe_wait), (2, 4));
        for round in 1..=4 {
            let mut wave = Wave::default();
            wave.tune(&mut saved, &sample(1, 120, 2), false, 2, false);
            wave.tune(&mut saved, &sample(2, 120, 2), false, 2, true);
            assert_eq!(saved.limit, if round == 4 { 3 } else { 2 });
        }
    }

    #[test]
    fn maintenance_still_forecasts_the_map_but_cannot_train_capacity() {
        let history = History::open(None);
        let server = Server::default();
        let mut entry = Live {
            load_observation: Some(Observation {
                key: key(&server),
                samples: 15,
                saturated: 15,
                total_loads: 45,
                max_overlap: 3,
                maintenance: true,
                ..Default::default()
            }),
            ..Default::default()
        };
        history.finish(&mut entry, Duration::from_secs(500), &server, true, true).unwrap();
        assert_eq!(entry.last_load, Some(Duration::from_secs(500)));
        let saved = lock(&history.saved);
        assert_eq!(saved.0.records[0].overlap, 0);
        assert!(saved.1.overloaded.is_none());
    }

    #[test]
    fn compare_each_map_to_itself_and_probe_only_after_two_complete_healthy_groups() {
        let mut saved = Saved::empty();
        for (id, seconds) in [(1, 100), (2, 100), (3, 500)] {
            saved.record(sample(id, seconds, 1));
        }
        let mut wave = Wave::default();
        // This map is naturally slow, but its throughput is much better in parallel.
        assert!(wave.tune(&mut saved, &sample(3, 620, 4), false, 4, false).is_none());
        assert!(wave.overloaded.is_none());
        for _ in 0..2 {
            assert!(wave.tune(&mut saved, &sample(1, 520, 4), false, 4, false).is_none());
        }
        assert_eq!(saved.limit, MAX_PARALLEL_STARTS);
        assert!(wave.tune(&mut saved, &sample(2, 520, 4), false, 4, true).is_some());
        assert_eq!(saved.limit, 3);
        for round in 0..2 {
            let mut wave = Wave::default();
            for id in [1, 2] {
                assert!(wave.tune(&mut saved, &sample(id, 140, 2), false, 3, false).is_none());
            }
            assert_eq!(saved.limit, 3);
            let change = wave.tune(&mut saved, &sample(3, 560, 1), false, 3, true);
            assert_eq!(change.is_some(), round == 1);
            saved = serde_json::from_slice(&serde_json::to_vec(&saved).unwrap()).unwrap();
        }
        assert_eq!(saved.limit, 4);
    }

    #[test]
    fn host_pressure_counts_only_attached_maps_and_limits_actual_reservations() {
        let config = Config {
            servers: (0..3)
                .map(|i| Server {
                    endpoint: format!("map-{i}"),
                    port: 7777 + i,
                    rcon_enabled: false,
                    ..Default::default()
                })
                .collect(),
            no_save: true,
            ..Default::default()
        };
        let engine = Engine::new(config, false);
        let servers = engine.config().servers.clone();
        engine.start_cpu_limit.store(1, Ordering::Relaxed);
        {
            let mut live = engine.live();
            for (i, server) in servers.iter().enumerate() {
                engine.startup_history.begin(&mut live, i, server);
                live[i].state = State::Starting;
                live[i].launching = i == 2;
            }
        }
        for _ in 0..12 {
            for entry in engine.live().iter_mut() {
                entry.load_observation.as_mut().unwrap().last = None;
            }
            engine.observe_loads();
            engine.observe_loads();
        }
        {
            let mut live = engine.live();
            assert_eq!(live[2].load_observation.as_ref().unwrap().samples, 0);
            for i in 0..2 {
                let obs = live[i].load_observation.as_ref().unwrap();
                assert_eq!((obs.samples, obs.total_loads, obs.saturated), (12, 24, 12));
                live[i].state = State::Running;
                engine
                    .finish_learning(&mut live[i], Duration::from_secs(300), &servers[i], true, i == 1)
                    .unwrap();
            }
            live[2] = Live::default();
            live[0].state = State::Starting;
            live[0].started = Instant::now().checked_sub(Duration::from_secs(30));
        }
        assert_eq!(engine.startup_history.limit(), 1);
        engine.start_cpu_limit.store(MAX_PARALLEL_STARTS, Ordering::Relaxed);
        engine.start_available.store(100 * GIB, Ordering::Relaxed);
        assert_eq!(engine.reserve_start(2, &servers[2]), Err(START_PAUSED.into()));
    }

    #[test]
    fn a_known_small_map_can_fit_where_an_unmeasured_map_must_wait() {
        let config = Config {
            servers: vec![Server::default(); 3],
            no_save: true,
            ..Default::default()
        };
        let engine = Engine::new(config, false);
        let config = engine.config();
        let mut live = engine.live();
        live[0].state = State::Starting;
        live[0].started = Instant::now().checked_sub(Duration::from_secs(30));
        live[0].last_load = Some(Duration::from_secs(200));
        live[0].load_peak = 8 * GIB;
        live[0].memory = 8 * GIB;
        live[1].load_peak = 8 * GIB;
        live[2].state = State::Running;
        live[2].memory = 20 * GIB;
        engine.start_cpu_limit.store(4, Ordering::Relaxed);
        // Current usage already reduces available RAM. Only a measured
        // startup peak should raise the fallback budget for an unknown map.
        assert!(engine.startup_pause_for(&config, &live, 20 * GIB, None).is_none());
        live[2].load_peak = 20 * GIB;
        assert!(engine.startup_pause_for(&config, &live, 20 * GIB, None).is_some());
        assert!(engine.startup_pause_for(&config, &live, 20 * GIB, Some(1)).is_none());
        assert!(engine.startup_pause_for(&config, &live, 15 * GIB, Some(1)).is_some());
    }
}
