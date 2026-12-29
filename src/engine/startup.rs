//! Count active map loads, including the interval before a process is attached.
//! Inspect live state under the same lock that reserves a launch. There is no separate permit
//! to leak on an early exit, a failed spawn, a panic or an adopted server.
use super::*;

const GIB: u64 = 1 << 30;
pub(super) const LAUNCH_GAP: Duration = Duration::from_secs(10);
const COLD_MAP: u64 = 12 * GIB;
pub(super) const START_PAUSED: &str = "Waiting for a startup slot or more available memory";
pub(super) const TURN_CHECK: Duration = Duration::from_millis(500);

/// Only new members of the same desktop Start all click share a clock.
/// Failed or cancelled members cannot increment the count.
pub(super) struct StartBatch {
    pub(super) since: Instant,
    pub(super) total: usize,
    pub(super) ready: AtomicU32,
}

pub(crate) struct BatchMember {
    batch: Arc<StartBatch>,
    claim: Option<u64>,
    generation: Option<u64>,
    pub(super) prepared_build: Option<u64>,
}

impl BatchMember {
    pub(super) fn queued(batch: &Arc<StartBatch>) -> Self {
        Self {
            batch: batch.clone(),
            claim: None,
            generation: None,
            prepared_build: None,
        }
    }

    pub(crate) fn claim(entry: &mut Live, job: &Queued) {
        entry.start_batch = entry
            .start_batch
            .take()
            .filter(|member| member.claim.is_none() && matches!(job, Queued::Start(_) | Queued::StartOnly(_)));
        if let Some(member) = &mut entry.start_batch {
            member.claim = entry.start_retry.map(|(token, _)| token);
        }
    }

    pub(super) fn requeue(&mut self, token: u64) {
        if self.claim == Some(token) {
            self.claim = None;
            self.generation = None;
        }
    }

    pub(super) fn reserve(entry: &mut Live, token: Option<u64>) {
        entry.start_batch = entry.start_batch.take().filter(|member| token.is_some() && member.claim == token);
        if let Some(member) = &mut entry.start_batch {
            member.generation = Some(entry.run_generation);
        }
    }

    pub(crate) fn ready(entry: &mut Live) -> Option<String> {
        let member = entry.start_batch.take()?;
        if member.generation != Some(entry.run_generation) || entry.adopted {
            return None;
        }
        let batch = member.batch;
        let ready = batch.ready.fetch_add(1, Ordering::Relaxed) + 1;
        let elapsed = batch.since.elapsed();
        let seconds = elapsed.as_secs();
        let target = if elapsed > Duration::from_secs(900) { " (over 15 min)" } else { "" };
        Some(format!(
            "Start all · {ready}/{} reached ready in {}m {:02}s including queue and updates{target}",
            batch.total,
            seconds / 60,
            seconds % 60
        ))
    }
}

#[derive(Debug, PartialEq)]
pub(crate) enum Pause {
    Loading(usize),
    Spacing(u64),
    Capacity(u32),
    Cpu,
    Headroom(u64),
    Memory,
}

impl Pause {
    /// The next update may use the single Steam worker while maps load. Never
    /// speculate when a launch is unattached or memory is low or unknown.
    pub(crate) fn can_prepare(&self) -> bool {
        matches!(self, Self::Spacing(_) | Self::Capacity(_))
    }
}

impl Live {
    pub(super) fn loading_map(&self) -> bool {
        self.state == State::Starting || (self.state == State::Stopping && (self.stopping_start || self.launching))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Headroom {
    physical: u64,
    commit: u64,
}

impl Headroom {
    fn minimum(self) -> u64 {
        self.physical.min(self.commit)
    }
}

fn map_budget(live: &[Live]) -> u64 {
    // A long-running world's working set is already accounted for by
    // available memory. Only load peaks predict other maps' startup costs.
    let observed = live
        .iter()
        .map(|entry| {
            if entry.loading_map() {
                entry.peak_budget()
            } else {
                entry.load_peak
            }
        })
        .max()
        .unwrap_or(0);
    COLD_MAP.max(observed.saturating_add(observed / 4))
}

/// Bound simultaneous warnings before taking any maps down. Don't spend
/// memory we hope to get back from stopping a server. Each actual launch
/// still has to pass the spacing and fresh memory checks.
pub(super) fn restart_slots(config: &Config, live: &[Live], available: u64) -> usize {
    if available == u64::MAX || live.iter().any(Live::loading_map) {
        return 1;
    }
    let free = available.saturating_sub(u64::from(config.start_memory_gib) * GIB);
    let budget = (free / map_budget(live)).max(1);
    let running = live.iter().filter(|entry| entry.state == State::Running).count();
    (budget.min(config.update_parallelism().into()) as usize).min(running.saturating_sub(1).max(1))
}

#[cfg(test)]
fn startup_pause(config: &Config, live: &[Live], available: u64) -> Option<Pause> {
    admission(config, live, available, crate::config::MAX_ROLLING_STOPS)
}

#[cfg(test)]
fn admission(config: &Config, live: &[Live], available: u64, cpu_slots: u32) -> Option<Pause> {
    check_resources(
        config,
        live,
        Headroom {
            physical: available,
            commit: available,
        },
        cpu_slots,
        crate::config::MAX_PARALLEL_STARTS,
        None,
    )
}

fn check_resources(
    config: &Config,
    live: &[Live],
    memory: Headroom,
    cpu_slots: u32,
    learned_limit: u32,
    next_peak: Option<u64>,
) -> Option<Pause> {
    let available = memory.minimum();
    if !config.one_start_at_a_time {
        return None;
    }
    let mut limit = config.startup_parallelism();
    // A newly adopted map, or one without RCON, can have players even
    // though we have never received a list. Expand only on confirmed emptiness.
    if live
        .iter()
        .any(|entry| !entry.players.is_empty() || (entry.state == State::Running && !entry.has_fresh_roster()))
    {
        limit = limit.min(crate::config::MAX_ROLLING_STOPS);
    }
    let floor = u64::from(config.start_memory_gib) * GIB;
    // Leave room for a large map even on a cold start. Learn from this host's
    // largest observed map, with a margin for mods and growth between samples.
    let cold = map_budget(live);
    let estimate = next_peak.map_or(cold, |peak| {
        let peak = peak.max(8 * GIB);
        peak.saturating_add(peak / 4)
    });
    let mut resident_needed = floor.saturating_add(estimate);
    let mut commit_needed = resident_needed;
    let mut loads = 0;
    let mut youngest = LAUNCH_GAP;
    for (index, entry) in live.iter().enumerate().filter(|(_, entry)| entry.loading_map()) {
        if entry.state == State::Stopping {
            return Some(Pause::Loading(index));
        }
        let Some(started) = entry.started.filter(|_| !entry.launching && limit > 1 && available != u64::MAX) else {
            return Some(Pause::Loading(index));
        };
        loads += 1;
        youngest = youngest.min(started.elapsed());
        // Already committed bytes are absent from available memory. Only
        // reserve the growth still expected from each in-flight launch.
        // Use a completed map's own peak for growth, keeping the same
        // margin. Unknown or unusually small samples retain the cold budget.
        let committed = entry.private_commit.unwrap_or(entry.memory);
        let peak = entry.peak_budget();
        let growth_limit = if entry.last_load.is_some() && entry.load_peak > 0 {
            // Keep at least the former 8 GiB baseline, including for small
            // maps and incomplete loader samples. Never penalise a smaller peak.
            let peak = peak.max(8 * GIB);
            peak.saturating_add(peak / 4)
        } else {
            cold
        };
        resident_needed = resident_needed.saturating_add(growth_limit.saturating_sub(entry.memory));
        commit_needed = commit_needed.saturating_add(growth_limit.saturating_sub(committed));
    }
    // Express both constraints relative to the smaller available counter
    // so that the dashboard reports the actual shortfall.
    let needed = resident_needed
        .saturating_sub(memory.physical - available)
        .max(commit_needed.saturating_sub(memory.commit - available));
    // Keep the established single-map threshold, even on smaller hosts.
    if loads == 0 {
        return (available < floor).then_some(Pause::Memory);
    }
    if loads >= cpu_slots && cpu_slots == 1 && cpu_slots < limit {
        return Some(Pause::Cpu);
    }
    limit = limit.min(cpu_slots).min(learned_limit);
    // At capacity, Steam may still prepare a copy if there is enough
    // headroom for every active load to grow plus the configured reserve.
    if loads >= limit && available >= needed.saturating_sub(estimate) {
        return Some(Pause::Capacity(loads));
    }
    if available < needed {
        return Some(Pause::Headroom(needed));
    }
    (youngest < LAUNCH_GAP).then(|| Pause::Spacing(LAUNCH_GAP.as_secs() - youngest.as_secs()))
}

impl Engine {
    pub(crate) fn startup_pause(&self, config: &Config, live: &[Live], available: u64) -> Option<Pause> {
        self.startup_pause_for(config, live, available, None)
    }

    pub(crate) fn startup_pause_for(&self, config: &Config, live: &[Live], available: u64, candidate: Option<usize>) -> Option<Pause> {
        let slots = self.start_cpu_limit.load(Ordering::Relaxed);
        // Never wait on a system probe under the live/config locks. If the
        // sample changed, apply the caller's lower bound to both counters.
        let snapshot = self.start_sampled.try_lock().ok().and_then(|sample| *sample);
        let memory = snapshot.filter(|(_, memory)| memory.minimum() == available).map_or(
            Headroom {
                physical: available,
                commit: available,
            },
            |(_, memory)| memory,
        );
        let next_peak = candidate.and_then(|i| live.get(i)?.predicted_peak(config.servers.get(i)?));
        check_resources(config, live, memory, slots, self.startup_history.limit(), next_peak)
    }

    /// With many offline profiles, polling the OS once per profile per tick is wasteful.
    /// The cache is only a hint for dispatch. The final reservation refreshes it unconditionally.
    pub(crate) fn sample_start_memory(&self) -> u64 {
        self.read_start_memory(false)
    }

    pub(super) fn read_start_memory(&self, fresh: bool) -> u64 {
        let config = self.config();
        if !config.one_start_at_a_time || config.start_memory_gib == 0 {
            // Ignored unless the check was turned on during this call. Then wait for a real sample.
            return 0;
        }
        drop(config);
        // Never hold the profile or process locks over a system call.
        let mut sampled = lock(&self.start_sampled);
        if !fresh && sampled.is_some_and(|(at, _)| at.elapsed() < TURN_CHECK) {
            return self.start_available.load(Ordering::Relaxed);
        }
        // Tests inject pressure independently of other work on the build host.
        #[cfg(test)]
        let memory = {
            let bytes = self.start_available.load(Ordering::Relaxed);
            Headroom {
                physical: bytes,
                commit: bytes,
            }
        };
        #[cfg(not(test))]
        let memory = {
            let slots = lock(&self.start_cpu).sample(Instant::now(), cpu_times);
            self.start_cpu_limit.store(slots, Ordering::Relaxed);
            let memory = available_memory().unwrap_or(Headroom {
                physical: u64::MAX,
                commit: u64::MAX,
            });
            self.start_available.store(memory.minimum(), Ordering::Relaxed);
            memory
        };
        *sampled = Some((Instant::now(), memory));
        memory.minimum()
    }

    pub(super) fn start_paused_for(&self, index: usize) -> bool {
        let available = self.sample_start_memory();
        let config = self.config();
        self.startup_pause_for(&config, &self.live(), available, Some(index)).is_some()
    }

    #[cfg(test)]
    pub(super) fn start_paused(&self) -> bool {
        self.start_paused_for(usize::MAX)
    }

    pub(crate) fn start_wait_reason(&self) -> Option<String> {
        let config = self.config();
        let live = self.live();
        self.start_wait_reason_for(&config, &live)
    }

    pub(crate) fn start_wait_reason_for(&self, config: &Config, live: &[Live]) -> Option<String> {
        let available = self.start_available.load(Ordering::Relaxed);
        let (next, queued, updates) = {
            let queue = lock(&self.queue);
            (
                Queued::next_start(&queue, live),
                queue.iter().any(Queued::starts_server),
                queue.iter().any(|job| matches!(job, Queued::Update(..))),
            )
        };
        let (rolling, first) = {
            let line = lock(&self.update_line);
            (!line.waiting.is_empty(), line.first.as_ref().and_then(|first| first.trying.clone()))
        };
        if let Some(server) = first.and_then(|id| config.servers.iter().find(|s| s.endpoint == id)) {
            return Some(format!("Waiting for {} to come up", server.name));
        }
        if updates && self.steamcmd_setup.load(Ordering::Relaxed) {
            return Some("Waiting for SteamCMD to finish downloading".into());
        }
        if queued && next.is_none() {
            return Some("Waiting for the backup to finish before starting the next map.".into());
        }
        let waiting = live.iter().zip(&config.servers).any(|(entry, server)| {
            entry.start_waits()
                || (server.auto_start
                    && entry.state == State::Stopped
                    && entry
                        .offline_since
                        .is_some_and(|at| at.elapsed() > crate::supervise::AUTO_START_DELAY)
                    && entry.auto_start_paused_until.is_none_or(|until| until <= Instant::now()))
        });
        if !waiting && !queued && !rolling {
            return None;
        }
        let Some(pause) = self.startup_pause_for(config, live, available, next) else {
            return rolling.then(|| {
                if self.cache_busy.load(Ordering::Acquire) || live.iter().any(|entry| entry.state.is_steam_job()) {
                    "Waiting for the current Steam job before the next restart group."
                } else if queued || self.queue_busy.load(Ordering::Relaxed) {
                    "Waiting for queued starts to finish before the next restart group."
                } else if live.iter().any(|entry| entry.state == State::Stopping || entry.after_stop) {
                    "Waiting for the current restart group to finish stopping."
                } else {
                    "Preparing the next restart group. Waiting maps stay online."
                }
                .into()
            });
        };
        let learned = self.startup_history.limit();
        Some(match pause {
            Pause::Loading(index) => {
                let name = config.servers.get(index)?.name.split_whitespace().collect::<Vec<_>>().join(" ");
                let name = if name.chars().count() > 64 {
                    format!("{}…", name.chars().take(63).collect::<String>())
                } else {
                    name
                };
                if live[index].state == State::Stopping {
                    format!("Waiting for {name} to stop before starting another server")
                } else {
                    format!("Waiting for {name} to finish starting")
                }
            }
            Pause::Spacing(seconds) => format!("Spacing out map loads. Next start in up to {seconds} s if memory allows."),
            Pause::Capacity(count) if learned < config.startup_parallelism() && count >= learned => {
                format!(
                    "Loading {count} maps. Recent startup performance limits this host to {} simultaneous loads.",
                    learned
                )
            }
            Pause::Capacity(count) => format!("Loading {count} servers at once. The next starts when a slot and memory are available."),
            Pause::Cpu => "CPU capacity currently allows one map to load at a time.".into(),
            Pause::Headroom(needed) => format!(
                "Another load needs a free slot and {:.1} GiB of available memory ({:.1} GiB available).",
                (needed.saturating_mul(10).div_ceil(GIB)) as f64 / 10.0,
                (available.saturating_mul(10) / GIB) as f64 / 10.0
            ),
            Pause::Memory => format!(
                "Starts paused with {:.1} GiB available. They resume at {} GiB.",
                (available.saturating_mul(10) / GIB) as f64 / 10.0,
                config.start_memory_gib
            ),
        })
    }
}

// System-wide counters include competing processes. Keep a real interval
// between samples even when the queue and several launchers poll together.
#[derive(Default)]
pub(super) struct CpuWindow {
    previous: Option<(Instant, u64, u64)>,
    slots: u32,
}

impl CpuWindow {
    fn sample(&mut self, now: Instant, read: impl FnOnce() -> Option<(u64, u64, u32)>) -> u32 {
        if self
            .previous
            .is_some_and(|(at, ..)| now.duration_since(at) < Duration::from_secs(2))
        {
            return self.slots;
        }
        let Some((idle, total, processors)) = read() else {
            self.previous = None;
            return crate::config::MAX_ROLLING_STOPS;
        };
        let ceiling = (processors / 2).clamp(1, crate::config::MAX_PARALLEL_STARTS);
        let last = self.previous.replace((now, idle, total));
        self.slots = match last {
            Some((at, old_idle, old_total))
                if now.duration_since(at) <= Duration::from_secs(10)
                    && total > old_total
                    && idle >= old_idle
                    && idle - old_idle <= total - old_total =>
            {
                let spare = (idle - old_idle) as f64 / (total - old_total) as f64;
                if spare < 0.20 {
                    1
                } else if spare < 0.30 {
                    // Hold the previous ceiling near the threshold to avoid oscillation.
                    self.slots.min(ceiling)
                } else {
                    ceiling
                }
            }
            _ => ceiling.min(crate::config::MAX_ROLLING_STOPS),
        };
        self.slots
    }
}

fn cpu_times() -> Option<(u64, u64, u32)> {
    let processors = std::thread::available_parallelism().ok()?.get() as u32;
    let (idle, total) = system_times()?;
    Some((idle, total, processors))
}

#[cfg(windows)]
fn system_times() -> Option<(u64, u64)> {
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetSystemTimes(idle: *mut u64, kernel: *mut u64, user: *mut u64) -> i32;
    }
    let (mut idle, mut kernel, mut user) = (0, 0, 0);
    // SAFETY: FILETIME is two little-endian DWORDs. These writable buffers
    // have the required size and alignment. Kernel time includes idle time.
    if unsafe { GetSystemTimes(&mut idle, &mut kernel, &mut user) } == 0 {
        return None;
    }
    Some((idle, kernel.checked_add(user)?))
}

#[cfg(target_os = "linux")]
fn system_times() -> Option<(u64, u64)> {
    parse_cpu_times(&fs::read_to_string("/proc/stat").ok()?)
}

#[cfg(any(test, target_os = "linux"))]
fn parse_cpu_times(stat: &str) -> Option<(u64, u64)> {
    let mut fields = stat.lines().next()?.split_whitespace();
    if fields.next()? != "cpu" {
        return None;
    }
    // Exclude guest counters already included in user/nice. Count I/O
    // wait as busy so a disk-bound machine also backs off.
    let mut counters = [0_u64; 8];
    for counter in &mut counters {
        *counter = fields.next()?.parse().ok()?;
    }
    Some((counters[3], counters.into_iter().try_fold(0_u64, u64::checked_add)?))
}

#[cfg(windows)]
fn available_memory() -> Option<Headroom> {
    #[repr(C)]
    #[derive(Default)]
    struct MemoryStatus {
        length: u32,
        load: u32,
        total_phys: u64,
        avail_phys: u64,
        total_page_file: u64,
        avail_page_file: u64,
        total_virtual: u64,
        avail_virtual: u64,
        avail_extended_virtual: u64,
    }
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GlobalMemoryStatusEx(status: *mut MemoryStatus) -> i32;
    }
    let mut status = MemoryStatus {
        length: std::mem::size_of::<MemoryStatus>() as u32,
        ..Default::default()
    };
    // SAFETY: The writable buffer has the Win32 MEMORYSTATUSEX layout and its required length.
    let ok = unsafe { GlobalMemoryStatusEx(&mut status) };
    // Available physical RAM alone can overstate headroom near the Windows commit limit.
    (ok != 0).then_some(Headroom {
        physical: status.avail_phys,
        commit: status.avail_page_file,
    })
}

#[cfg(target_os = "linux")]
fn available_memory() -> Option<Headroom> {
    let mut bytes = mem_available(&fs::read_to_string("/proc/meminfo").ok()?)?;
    if let Ok(groups) = fs::read_to_string("/proc/self/cgroup") {
        bytes = cgroup_available(bytes, &groups, Path::new("/sys/fs/cgroup"));
    }
    Some(Headroom {
        physical: bytes,
        commit: bytes,
    })
}

#[cfg(any(test, target_os = "linux"))]
fn cgroup_available(mut available: u64, groups: &str, root: &Path) -> u64 {
    let Some(relative) = groups.lines().find_map(|line| line.strip_prefix("0::/")) else {
        return available;
    };
    let mut dir = root.to_owned();
    for component in Path::new(relative).components() {
        let std::path::Component::Normal(name) = component else { break };
        dir.push(name);
    }
    // A parent slice may impose the actual limit even if this unit says "max".
    loop {
        let counter = |name: &str| fs::read_to_string(dir.join(name)).ok()?.trim().parse::<u64>().ok();
        if let Some(limit) = counter("memory.max") {
            let Some(current) = counter("memory.current") else { return 0 };
            // memory.current includes cold file pages. Exclude dirty or
            // writeback pages and never credit more than the current charge.
            let stats = fs::read_to_string(dir.join("memory.stat")).unwrap_or_default();
            let value = |key: &str| {
                stats
                    .lines()
                    .find_map(|line| {
                        let (name, bytes) = line.split_once(' ')?;
                        (name == key).then(|| bytes.trim().parse::<u64>().ok()).flatten()
                    })
                    .unwrap_or(0)
            };
            let reclaimable = value("inactive_file")
                .saturating_sub(value("file_dirty"))
                .saturating_sub(value("file_writeback"));
            let reclaimable = if reclaimable <= current { reclaimable } else { 0 };
            available = available.min(limit.saturating_sub(current - reclaimable));
        }
        if dir == root || !dir.pop() {
            return available;
        }
    }
}

#[cfg(any(test, target_os = "linux"))]
fn mem_available(info: &str) -> Option<u64> {
    let mut fields = info.lines().find_map(|line| line.strip_prefix("MemAvailable:"))?.split_whitespace();
    let kib: u64 = fields.next()?.parse().ok()?;
    (fields.next()? == "kB").then_some(())?;
    kib.checked_mul(1024)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cpu_windows_back_off_under_pressure_and_require_fresh_samples_to_expand() {
        assert!(cpu_times().is_some());
        assert_eq!(parse_cpu_times("cpu 10 2 5 70 10 1 1 1 10 2\n"), Some((70, 100)));
        assert_eq!(parse_cpu_times("cpu 10 invalid"), None);
        let mut cpu = CpuWindow::default();
        let start = Instant::now();
        let at = |seconds| start + Duration::from_secs(seconds);
        assert_eq!(cpu.sample(start, || Some((70, 100, 32))), 3);
        assert_eq!(cpu.sample(at(1), || panic!("too soon")), 3);
        assert_eq!(cpu.sample(at(2), || Some((120, 200, 32))), 12);
        assert_eq!(cpu.sample(at(4), || Some((135, 300, 32))), 1);
        assert_eq!(cpu.sample(at(6), || Some((160, 400, 32))), 1);
        assert_eq!(cpu.sample(at(8), || Some((230, 500, 16))), 8);
        assert_eq!(cpu.sample(at(40), || Some((300, 600, 32))), 3);
        assert_eq!(cpu.sample(at(43), || None), 3);
        for second in (46..=76).step_by(2) {
            let slots = cpu.sample(at(second), || Some((second * 50, second * 100, 32)));
            assert_eq!(slots, if second == 46 { 3 } else { 12 });
        }
    }

    #[test]
    fn fast_recovery_does_not_expand_live_shutdown_groups_or_bypass_cpu_limits() {
        let config = Config::default();
        let mut live: Vec<_> = (0..12)
            .map(|_| Live {
                state: State::Running,
                ..Default::default()
            })
            .collect();
        assert_eq!(restart_slots(&config, &live, 512 * GIB), 3);
        live[9].memory = 90 * GIB;
        assert_eq!(map_budget(&live), COLD_MAP, "running memory is already charged");
        live[9].memory = 0;
        for entry in &mut live[..3] {
            entry.state = State::Starting;
            entry.started = Some(Instant::now() - Duration::from_secs(30));
        }
        assert_eq!(admission(&config, &live, 512 * GIB, 12), Some(Pause::Capacity(3)), "no roster yet");
        for entry in &mut live[3..] {
            entry.roster_at = Some(Instant::now());
        }
        assert_eq!(admission(&config, &live, 512 * GIB, 12), None);
        assert_eq!(admission(&config, &live, 512 * GIB, 1), Some(Pause::Cpu));
        assert_eq!(admission(&config, &live, 0, 12), Some(Pause::Headroom(52 * GIB)));
        live[9].console_down = true;
        assert_eq!(admission(&config, &live, 512 * GIB, 12), Some(Pause::Capacity(3)));
        live[9].console_down = false;
        live[9].roster_at = Some(Instant::now() - Duration::from_secs(100));
        assert_eq!(admission(&config, &live, 512 * GIB, 12), Some(Pause::Capacity(3)));
        live[9].roster_at = Some(Instant::now());
        live[9].load_peak = 16 * GIB;
        live[0].last_load = Some(Duration::from_secs(350));
        live[0].load_peak = 7 * GIB;
        let smaller = admission(&config, &live, 0, 12);
        live[0].load_peak = 8 * GIB;
        assert_eq!(smaller, admission(&config, &live, 0, 12));
        live[9].players.push(Player {
            name: "guest".into(),
            id: "1".into(),
            profile: String::new(),
        });
        assert_eq!(admission(&config, &live, 512 * GIB, 12), Some(Pause::Capacity(3)));
    }

    #[test]
    fn rolling_warnings_follow_available_memory_and_preserve_room_for_active_maps() {
        let mut config = Config::default();
        let mut live = (0..12)
            .map(|_| Live {
                state: State::Running,
                ..Live::default()
            })
            .collect::<Vec<_>>();
        for (available, slots) in [(0, 1), (27, 1), (28, 2), (40, 3), (96, 3)] {
            assert_eq!(restart_slots(&config, &live, available * GIB), slots);
        }
        assert_eq!(restart_slots(&config, &live, u64::MAX), 1);
        config.one_restart_at_a_time = true;
        assert_eq!(restart_slots(&config, &live, 128 * GIB), 1);
        config.one_restart_at_a_time = false;
        for entry in &mut live[..3] {
            entry.state = State::Starting;
            entry.started = Some(Instant::now() - Duration::from_secs(20));
            entry.memory = 8 * GIB;
        }
        assert_eq!(startup_pause(&config, &live, 16 * GIB), Some(Pause::Capacity(3)));
        assert!(matches!(startup_pause(&config, &live, 15 * GIB), Some(Pause::Headroom(_))));
    }

    #[test]
    fn overlap_budgets_remaining_growth_and_learns_from_previous_large_maps() {
        let mut config = Config::default();
        let mut live = [
            Live {
                state: State::Starting,
                started: Some(Instant::now() - Duration::from_secs(20)),
                memory: 8 * GIB,
                ..Live::default()
            },
            Live::default(),
        ];
        // 4 GiB minimum + a 12 GiB cold map + 4 GiB remaining on the first.
        assert_eq!(startup_pause(&config, &live, 20 * GIB - 1), Some(Pause::Headroom(20 * GIB)));
        assert_eq!(startup_pause(&config, &live, 20 * GIB), None);
        live[1].load_peak = 16 * GIB;
        assert_eq!(startup_pause(&config, &live, 20 * GIB), Some(Pause::Headroom(36 * GIB)));
        assert_eq!(startup_pause(&config, &live, 36 * GIB), None);
        assert_eq!(startup_pause(&config, &live, u64::MAX), Some(Pause::Loading(0)));
        config.start_memory_gib = 0;
        assert_eq!(startup_pause(&config, &live, 64 * GIB), Some(Pause::Loading(0)));
        config.one_start_at_a_time = false;
        assert_eq!(startup_pause(&config, &live, 0), None);
    }

    #[test]
    fn simultaneous_reservations_cannot_both_load() {
        let servers = ["first", "second"]
            .into_iter()
            .enumerate()
            .map(|(i, name)| Server {
                endpoint: name.into(),
                port: 7777 + i as u16,
                rcon_enabled: false,
                ..Server::default()
            })
            .collect();
        let engine = Engine::new(
            Config {
                servers,
                no_save: true,
                ..Default::default()
            },
            false,
        );
        let barrier = Arc::new(std::sync::Barrier::new(2));
        let workers = [0, 1].map(|i| {
            let engine = engine.clone();
            let barrier = barrier.clone();
            thread::spawn(move || {
                let server = engine.server(i).unwrap();
                barrier.wait();
                engine.reserve_start(i, &server)
            })
        });
        let results = workers.map(|worker| worker.join().unwrap());
        assert_eq!(results.iter().filter(|result| result.is_ok()).count(), 1);
        assert!(results.contains(&Err(START_PAUSED.into())));
        assert_eq!(engine.live().iter().filter(|entry| entry.state == State::Starting).count(), 1);
    }

    #[test]
    fn waiting_workers_share_a_sample_but_reservation_rechecks_and_opt_out_skips_it() {
        let engine = Engine::new(
            Config {
                servers: vec![Server::default()],
                no_save: true,
                ..Default::default()
            },
            false,
        );
        // A sample timestamp in the future keeps it fresh even on a busy build host.
        let cached = (Instant::now() + Duration::from_secs(60), Headroom { physical: 1, commit: 1 });
        *lock(&engine.start_sampled) = Some(cached);
        engine.start_available.store(1, Ordering::Relaxed);
        assert!(engine.start_paused());
        assert_eq!(*lock(&engine.start_sampled), Some(cached));
        let server = engine.server(0).unwrap();
        assert_eq!(engine.reserve_start(0, &server), Err(START_PAUSED.into()));
        assert_ne!(*lock(&engine.start_sampled), Some(cached));
        *lock(&engine.start_sampled) = None;
        engine.config().start_memory_gib = 0;
        assert!(!engine.start_paused());
        engine.config().start_memory_gib = 4;
        engine.config().one_start_at_a_time = false;
        assert!(!engine.start_paused());
        assert!(lock(&engine.start_sampled).is_none());
    }

    #[test]
    fn a_manual_probe_cannot_steal_a_claim_and_a_disabled_auto_start_cannot_reserve() {
        let server = Server {
            auto_start: true,
            endpoint: "claimed".into(),
            ..Default::default()
        };
        let engine = Engine::new(
            Config {
                servers: vec![server.clone()],
                no_save: true,
                ..Default::default()
            },
            false,
        );
        let plan = engine.plan_start(0, "claimed", Some(0));
        assert_eq!(engine.reserve_start_of(0, &server, Some(0), None), Err(START_PAUSED.into()));
        assert_eq!(engine.live()[0].start_retry, Some((plan.token, false)));
        engine.live()[0].keep_running_start = Some(plan.token);
        engine.config().servers[0].auto_start = false;
        assert_eq!(
            engine.reserve_start_of(0, &server, Some(0), Some(plan.token)),
            Err(CALLED_OFF.into())
        );
        assert!(engine.live()[0].start_retry.is_none());
        assert_eq!(engine.state_of(0), Some(State::Stopped));
    }

    #[test]
    fn pressure_does_not_spend_retries_or_report_a_failed_host_job() {
        let root = crate::paths::TestDir::new("startup-pressure");
        let server = Server {
            endpoint: "test".into(),
            folder: root.to_string_lossy().into_owned(),
            ..Server::default()
        };
        fs::create_dir_all(server.program().parent().unwrap()).unwrap();
        fs::write(server.program(), "").unwrap();
        let engine = Engine::new(
            Config {
                servers: vec![server],
                no_save: true,
                ..Default::default()
            },
            false,
        );
        engine.start_available.store(0, Ordering::Relaxed);
        let mut plan = engine.plan_start(0, "test", Some(0));
        for _ in 0..10 {
            assert!(!engine.try_start(&mut plan));
            assert_eq!(plan.tried, 0);
            assert_eq!(engine.live()[0].start_retry, Some((plan.token, false)));
        }
        engine.cancel_waiting(0);
        assert!(engine.try_start(&mut plan));
        assert_eq!(engine.queued(), 0);
    }

    #[test]
    fn zero_floor_skips_memory_only_and_stopping_during_loading_keeps_the_turn() {
        let config = Config {
            start_memory_gib: 0,
            ..Config::default()
        };
        let mut live = [Live {
            state: State::Stopping,
            stopping_start: true,
            ..Live::default()
        }];
        assert_eq!(startup_pause(&config, &live, 0), Some(Pause::Loading(0)));
        live[0].stopping_start = false;
        assert_eq!(startup_pause(&config, &live, 0), None);
        live[0].state = State::Starting;
        assert_eq!(startup_pause(&config, &live, 0), Some(Pause::Loading(0)));
    }

    #[test]
    fn growth_is_charged_to_each_memory_counter_separately() {
        let config = Config::default();
        let mut map = Live {
            state: State::Starting,
            started: Some(Instant::now() - LAUNCH_GAP),
            memory: 2 * GIB,
            private_commit: Some(8 * GIB),
            ..Live::default()
        };
        let check = |entry: &Live, physical, commit| {
            check_resources(&config, std::slice::from_ref(entry), Headroom { physical, commit }, 3, 12, None)
        };
        assert_eq!(check(&map, 26 * GIB, 20 * GIB), None);
        assert!(matches!(check(&map, 26 * GIB - 1, 20 * GIB), Some(Pause::Headroom(_))));
        map.memory = 8 * GIB;
        map.private_commit = Some(2 * GIB);
        assert!(matches!(check(&map, 20 * GIB, 26 * GIB - 1), Some(Pause::Headroom(_))));
        assert_eq!(check(&map, 20 * GIB, 26 * GIB), None);
    }

    #[test]
    fn cgroup_limits_include_the_parent_slice() {
        let root = crate::paths::TestDir::new("startup-cgroup");
        let unit = root.join("slice/unit");
        fs::create_dir_all(&unit).unwrap();
        fs::write(root.join("slice/memory.max"), "120\n").unwrap();
        fs::write(root.join("slice/memory.current"), "90\n").unwrap();
        fs::write(unit.join("memory.max"), "max\n").unwrap();
        assert_eq!(cgroup_available(100, "0::/slice/unit", &root), 30);
        fs::write(root.join("slice/memory.stat"), "inactive_file 70\nfile_dirty 5\nfile_writeback 3\n").unwrap();
        assert_eq!(cgroup_available(100, "0::/slice/unit", &root), 92);
        assert_eq!(cgroup_available(40, "0::/slice/unit", &root), 40);
        fs::write(root.join("slice/memory.stat"), "inactive_file 999\n").unwrap();
        assert_eq!(cgroup_available(100, "0::/slice/unit", &root), 30);
        fs::write(unit.join("memory.max"), "50\n").unwrap();
        fs::write(unit.join("memory.current"), "60\n").unwrap();
        assert_eq!(cgroup_available(100, "0::/slice/unit", &root), 0);
    }

    #[test]
    fn memory_probe_uses_available_not_free() {
        assert_eq!(mem_available("MemFree: 8 kB\nMemAvailable: 4194304 kB\n"), Some(4 * GIB));
        assert_eq!(mem_available("MemFree: 8 kB"), None);
        assert_eq!(mem_available("MemAvailable: 1 MB"), None);
        assert_eq!(mem_available("MemAvailable: 18446744073709551615 kB"), None);
        assert!(available_memory().is_some());
    }
}
