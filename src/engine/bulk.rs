//! Work on many servers at once, and the queues it waits in.
use std::sync::{LazyLock, Weak};

use super::*;

type RecheckFn = Arc<dyn Fn() -> Result<(), String> + Send + Sync>;
type DeniedFn = Arc<dyn Fn(&str) + Send + Sync>;

/// Ranking can change between every poll as players join or a slot opens.
/// Keep the retry budget with the waiting server, independent of its position.
#[derive(Default)]
struct DownloadRetries(HashMap<String, (u32, Instant)>);

impl DownloadRetries {
    fn waiting(&self, turn: &[TurnMember], now: Instant) -> bool {
        turn.iter().any(|(_, id, _)| self.0.get(id).is_some_and(|(_, until)| now < *until))
    }

    fn failed(&mut self, turn: &[TurnMember], now: Instant) -> Vec<TurnMember> {
        let mut exhausted = Vec::new();
        for member in turn {
            let (attempts, until) = self.0.entry(member.1.clone()).or_insert((0, now));
            if *attempts < 4 {
                *until = now + Duration::from_secs(2 << *attempts);
                *attempts += 1;
            } else {
                self.0.remove(&member.1);
                exhausted.push(member.clone());
            }
        }
        exhausted
    }
}

/// Prefer confirmed empty installs, then unknown occupancy, then the
/// smallest occupied group. At equal impact, start the slowest known
/// installation early so faster maps can finish alongside it.
fn next_install(waiting: &[TurnMember], installs: &[String], live: &[Live]) -> usize {
    let mut impact = HashMap::<&str, (usize, bool, std::cmp::Reverse<Duration>)>::new();
    for ((index, ..), folder) in waiting.iter().zip(installs) {
        let (players, uncertain, longest) = impact.entry(folder).or_default();
        if let Some(entry) = live.get(*index) {
            *players += entry.players.len();
            longest.0 = longest.0.max(entry.last_load.unwrap_or_default());
            *uncertain |= entry.state != State::Running || !entry.has_fresh_roster();
        } else {
            *uncertain = true;
        }
    }
    installs
        .iter()
        .enumerate()
        .min_by_key(|(_, folder)| impact[folder.as_str()])
        .map_or(0, |(i, _)| i)
}

/// Caller attribution and authorization recheck for a queued restart or update-restart turn.
#[derive(Clone)]
pub(crate) struct RestartAuth {
    pub(crate) caller_kind: String,
    pub(crate) caller_id: String,
    pub(crate) required_permissions: Vec<&'static str>,
    recheck: RecheckFn,
    on_denied: Option<DeniedFn>,
}

impl RestartAuth {
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub(crate) fn new(
        caller_kind: impl Into<String>,
        caller_id: impl Into<String>,
        required_permissions: Vec<&'static str>,
        recheck: impl Fn() -> Result<(), String> + Send + Sync + 'static,
        on_denied: Option<DeniedFn>,
    ) -> Self {
        Self {
            caller_kind: caller_kind.into(),
            caller_id: caller_id.into(),
            required_permissions,
            recheck: Arc::new(recheck),
            on_denied,
        }
    }

    pub(crate) fn check(&self) -> Result<(), String> {
        (self.recheck)()
    }

    pub(super) fn same_request(left: Option<&Self>, right: Option<&Self>) -> bool {
        match (left, right) {
            (Some(a), Some(b)) => Arc::ptr_eq(&a.recheck, &b.recheck),
            (None, None) => true,
            _ => false,
        }
    }

    pub(crate) fn refusal_message(&self, reason: &str) -> String {
        format!(
            "Queued restart for {} {} ({}) refused: {reason}",
            self.caller_kind,
            self.caller_id,
            self.required_permissions.join(",")
        )
    }

    pub(crate) fn notify_denied(&self, reason: &str) {
        if let Some(callback) = &self.on_denied {
            callback(reason);
        }
    }
}

struct QueuedRestartGuard {
    engine: Weak<Engine>,
    endpoint: String,
    auth: RestartAuth,
}

static RESTART_GUARDS: LazyLock<Mutex<Vec<QueuedRestartGuard>>> = LazyLock::new(|| Mutex::new(Vec::new()));

impl Engine {
    pub(crate) fn register_restart_auth(self: &Arc<Self>, endpoint: &str, auth: RestartAuth) {
        let mut guards = lock(&RESTART_GUARDS);
        let ptr = Arc::as_ptr(self);
        guards.retain(|guard| guard.engine.strong_count() > 0 && !(guard.engine.as_ptr() == ptr && guard.endpoint == endpoint));
        guards.push(QueuedRestartGuard {
            engine: Arc::downgrade(self),
            endpoint: endpoint.to_string(),
            auth,
        });
    }

    pub(crate) fn clear_restart_auth(&self, endpoint: &str) {
        let mut guards = lock(&RESTART_GUARDS);
        let ptr = std::ptr::from_ref(self);
        guards.retain(|guard| guard.engine.strong_count() > 0 && !(guard.engine.as_ptr() == ptr && guard.endpoint == endpoint));
    }

    pub(crate) fn clear_matching_restart_auth(&self, endpoint: &str, auth: &RestartAuth) {
        let ptr = std::ptr::from_ref(self);
        lock(&RESTART_GUARDS)
            .retain(|guard| guard.engine.as_ptr() != ptr || guard.endpoint != endpoint || !Arc::ptr_eq(&guard.auth.recheck, &auth.recheck));
    }

    fn clear_all_restart_auths(&self) {
        let mut guards = lock(&RESTART_GUARDS);
        let ptr = std::ptr::from_ref(self);
        guards.retain(|guard| guard.engine.strong_count() > 0 && guard.engine.as_ptr() != ptr);
    }

    pub(crate) fn peek_restart_auth(&self, endpoint: &str) -> Option<RestartAuth> {
        let mut guards = lock(&RESTART_GUARDS);
        let ptr = std::ptr::from_ref(self);
        guards.retain(|guard| guard.engine.strong_count() > 0);
        guards
            .iter()
            .find(|guard| guard.engine.as_ptr() == ptr && guard.endpoint == endpoint)
            .map(|guard| guard.auth.clone())
    }

    /// A delayed failure belongs to one request. A newer request from the very same key can
    /// have a new grant, so compare the closure, not just the caller id.
    pub(crate) fn cancel_guarded_start(&self, endpoint: &str, auth: &RestartAuth) {
        let removed = {
            let config = self.config();
            let Some(index) = endpoint_index(&config, endpoint) else { return };
            let mut live = self.live();
            let mut queue = lock(&self.queue);
            if !self
                .peek_restart_auth(endpoint)
                .is_some_and(|held| Arc::ptr_eq(&held.recheck, &auth.recheck))
            {
                return;
            }
            let before = queue.len();
            queue.retain(|job| job.index() != index || !job.starts_server());
            if before != queue.len() {
                if let Some(entry) = live.get_mut(index) {
                    entry.start_is_independent = false;
                }
                self.clear_restart_auth(endpoint);
            }
            before != queue.len()
        };
        if removed {
            self.drop_orphan_waiters();
        }
    }

    pub(crate) fn take_restart_auth(&self, endpoint: &str) -> Option<RestartAuth> {
        let mut guards = lock(&RESTART_GUARDS);
        let ptr = std::ptr::from_ref(self);
        guards.retain(|guard| guard.engine.strong_count() > 0);
        let pos = guards
            .iter()
            .position(|guard| guard.engine.as_ptr() == ptr && guard.endpoint == endpoint)?;
        Some(guards.swap_remove(pos).auth)
    }

    /// Servers an all-servers action reaches, optionally only one cluster.
    pub(crate) fn group(&self, cluster: Option<&str>) -> Vec<usize> {
        let config = self.config();
        let order = config.tab_order();
        order
            .into_iter()
            .filter(|i| !config.servers[*i].skip_multi && cluster.is_none_or(|c| config.servers[*i].cluster_id == c))
            .collect()
    }

    /// Supply the same facts as the desktop for tests that drive the engine directly.
    #[cfg(test)]
    pub fn start_all(&self, cluster: Option<&str>) {
        let servers = self.config().servers.clone();
        let identities: Vec<_> = servers.iter().map(|s| (s.endpoint.clone(), s.folder.clone())).collect();
        let installed: Vec<_> = servers.iter().map(Server::installed).collect();
        self.start_all_known(cluster, &identities, &installed);
    }

    /// Reuse the dashboard's off-thread installation checks. A result belongs to
    /// one profile and folder, even if a profile moved while a drive was asleep.
    pub(crate) fn start_all_known(&self, cluster: Option<&str>, identities: &[(String, String)], installed: &[bool]) {
        let since = Instant::now();
        let added = {
            let config = self.config();
            let mut live = self.live();
            let mut queue = lock(&self.queue);
            let mut waiting: HashSet<_> = queue.iter().map(Queued::index).collect();
            waiting.extend(lock(&self.pending_restarts).iter().copied());
            let before = queue.len();
            for index in config.tab_order() {
                let server = &config.servers[index];
                let Some(entry) = live.get_mut(index) else { continue };
                if installed.get(index) == Some(&true)
                    && identities
                        .get(index)
                        .is_some_and(|(id, folder)| server.endpoint == *id && server.folder == *folder)
                    && !server.skip_multi
                    && cluster.is_none_or(|id| id == server.cluster_id)
                    && entry.state == State::Stopped
                    && entry.start_retry.is_none()
                    && !entry.after_stop
                    && waiting.insert(index)
                {
                    // A restart turn only applies to a live run. The server may have
                    // stopped since the last supervisor pass. Don't revive that turn.
                    if entry.bulk_restart.take().is_some() {
                        entry.restart_blocked = false;
                        self.clear_restart_auth(&server.endpoint);
                    }
                    self.startup_history.restore(server, entry);
                    queue.push_back(Queued::Start(index));
                }
            }
            // Only reorder this new batch. Older jobs and explicit starts
            // keep their positions, and ties retain the user's tab order.
            if config.startup_parallelism() > 1 {
                queue.make_contiguous()[before..].sort_by_key(|job| std::cmp::Reverse(live[job.index()].last_load));
            }
            let total = queue.len() - before;
            if total > 0 {
                let batch = Arc::new(startup::StartBatch {
                    since,
                    total,
                    ready: AtomicU32::new(0),
                });
                for job in queue.iter().skip(before) {
                    live[job.index()].start_batch = Some(BatchMember::queued(&batch));
                }
            }
            total
        };
        self.toast(match added {
            0 => "No stopped server to start.".to_string(),
            1 => "Starting 1 server.".to_string(),
            n if self.config().one_start_at_a_time => {
                let limit = self.config().startup_parallelism().min(self.startup_history.limit()).min(n as u32);
                format!("Queued {n} servers. Up to {limit} can load at once.")
            }
            n => format!("Queued {n} servers to start."),
        });
    }

    /// How many servers in the group would be restarted by Update all.
    pub fn running_to_update(&self, cluster: Option<&str>) -> usize {
        let held = |i: usize| self.server(i).is_some_and(|server| self.launch_hold(&server).is_some());
        let waiting_for_steam = self.build_answer_old();
        self.group(cluster)
            .into_iter()
            .filter(|i| {
                matches!(self.state_of(*i), Some(State::Running | State::Starting))
                    && self.up_to_date(*i).map_or(waiting_for_steam, |current| !current)
                    && !held(*i)
            })
            .count()
    }

    /// Whether Update all has more than one installation to update, so one of them can go first.
    pub(crate) fn updates_several_installs(&self, cluster: Option<&str>) -> bool {
        let folders: Vec<String> = self
            .group(cluster)
            .into_iter()
            .filter(|i| self.up_to_date(*i) != Some(true))
            .filter_map(|i| self.server(i))
            .filter(|server| server.installed() && self.launch_hold(server).is_none())
            .map(|server| server.folder)
            .collect();
        super::several_installs(&folders)
    }

    /// Asks Steam for the newest build when its last answer is too old to act on, so the window counts the servers to
    /// restart by the new one. It finds the answer is in by `update_all_ask`. False when there is no need to.
    pub fn update_all_asks_steam(self: &Arc<Self>, cluster: Option<&str>) -> bool {
        let old = self.has_steamcmd() && self.build_answer_old();
        if old {
            let cluster = cluster.map(str::to_string);
            self.ask_steam_first(move |engine| {
                let mut answered = lock(&engine.update_all_ask);
                // Pressed twice, it is asked about once.
                answered.retain(|(of, _)| *of != cluster);
                answered.push((cluster, Instant::now()));
            });
        }
        old
    }

    /// Steam hasn't answered yet, or too long ago to act on, or without a build.
    fn build_answer_old(&self) -> bool {
        lock(&self.latest_build)
            .as_ref()
            .is_none_or(|(at, latest)| latest.is_none() || at.elapsed() >= crate::supervise::BUILD_FRESH)
    }

    /// Asks Steam for the newest build, then does `then`. Without an answer that is said and nothing else happens, and
    /// the last one stays.
    fn ask_steam_first(self: &Arc<Self>, then: impl FnOnce(&Arc<Self>) + Send + 'static) {
        self.toast_only_with(crate::notices::Tone::Info, "Asking Steam for the newest build first");
        let engine = self.clone();
        thread::spawn(move || {
            let steamcmd = PathBuf::from(engine.config().steamcmd_path.clone());
            if engine.ask_steam_builds(&steamcmd).is_none() {
                return engine.toast_error("Steam didn't say which build is the newest, so nothing was updated. Try again in a moment.");
            }
            then(&engine);
        });
    }

    /// Stopped servers update one after another. Running ones warn players, stop, update and come back.
    /// Servers known to have the latest build are left alone, so nobody is kicked for nothing.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn update_all(self: &Arc<Self>, cluster: Option<&str>) {
        self.update_all_as(cluster, true);
    }

    /// With `one_first`, one installation is updated before the others when there is more than one.
    pub(crate) fn update_all_as(self: &Arc<Self>, cluster: Option<&str>, one_first: bool) {
        // Without this, running servers would lose their players and come back not updated.
        if !self.has_steamcmd() {
            let cluster = cluster.map(str::to_string);
            self.fetch_steamcmd(move |engine| engine.update_all_as(cluster.as_deref(), one_first));
            return;
        }
        // The badge's answer can be minutes old, so Steam is asked again before any player is sent off, or any server skipped.
        if self.build_answer_old() {
            let cluster = cluster.map(str::to_string);
            return self.ask_steam_first(move |engine| engine.update_all_as(cluster.as_deref(), one_first));
        }
        let (mut current, mut skipped) = (0, 0);
        let (mut stopped, mut running) = (Vec::new(), Vec::new());
        for index in self.group(cluster) {
            let Some(server) = self.server(index) else { continue };
            match self.up_to_date(index) {
                Some(true) => current += 1,
                Some(false) if server.installed() => match self.state_of(index) {
                    Some(State::Stopped) => stopped.push((index, server.endpoint)),
                    Some(State::Running | State::Starting) if self.launch_hold(&server).is_none() => running.push((index, server.endpoint)),
                    _ => skipped += 1,
                },
                _ => skipped += 1,
            }
        }
        let shared = self.config().shared_download().is_some();
        let mut added = 0;
        let mut already = 0;
        // The running ones first, so the stopped ones are known to wait before their updates are in line.
        let first = one_first.then_some(stopped.as_slice());
        let queued = self.queue_turns(&running, TurnPlan::Update(self.restart_countdown()), None, first);
        self.mark_in_line(stopped.iter().map(|(index, _)| *index));
        {
            let mut queue = lock(&self.queue);
            for (index, _) in stopped {
                if queue_update(&mut queue, index, false) {
                    already += 1;
                } else {
                    added += 1;
                }
            }
        }
        let line = lock(&self.update_line);
        for (index, id) in &running {
            if !queued.contains(id) {
                if line
                    .waiting
                    .iter()
                    .any(|(i, endpoint, plan)| i == index && endpoint == id && plan.updates())
                {
                    already += 1;
                } else {
                    skipped += 1;
                }
            }
        }
        drop(line);
        let mut text = update_all_text(added + queued.len(), current, skipped, shared);
        if already > 0 {
            if added + queued.len() == 0 {
                text = "No new updates queued.".into();
                if current > 0 {
                    text.push_str(&format!(" {current} already up to date."));
                }
                if skipped > 0 {
                    text.push_str(&format!(" {skipped} left out."));
                }
            }
            text.push_str(&format!(" {already} already queued."));
        }
        self.toast(text);
    }

    /// Lines up running servers in the host update-all turn queue with explicit countdown minutes
    /// and optional caller authorization recheck. `first`, the stopped servers of the same request, updates one
    /// installation before the others and those.
    pub(crate) fn queue_update_line_host(
        self: &Arc<Self>,
        targets: &[(usize, String)],
        minutes: u32,
        auth: Option<RestartAuth>,
        first: Option<&[(usize, String)]>,
    ) -> Vec<String> {
        self.queue_turns(targets, TurnPlan::Update(minutes), auth, first)
    }

    pub(crate) fn queue_rolling_restarts(
        self: &Arc<Self>,
        targets: &[(usize, String)],
        update: bool,
        countdown: Option<u32>,
        reason: &str,
        auth: Option<RestartAuth>,
    ) -> Vec<String> {
        self.queue_turns(
            targets,
            TurnPlan::Restart {
                update,
                countdown,
                reason: reason.into(),
            },
            auth,
            None,
        )
    }

    fn queue_turns(
        self: &Arc<Self>,
        targets: &[(usize, String)],
        plan: TurnPlan,
        auth: Option<RestartAuth>,
        first: Option<&[(usize, String)]>,
    ) -> Vec<String> {
        // Publish membership, grant and work together. Cancellation must see either
        // the entire request or none of it, even during a repeated Update all.
        let mut queued_ids = Vec::new();
        let start = {
            let config = self.config();
            let mut live = self.live();
            let mut queue = lock(&self.queue);
            let mut pending = lock(&self.pending_restarts);
            let mut line = lock(&self.update_line);
            for (index, id) in targets {
                if config.servers.get(*index).is_none_or(|s| s.endpoint != *id)
                    || live
                        .get(*index)
                        .is_none_or(|entry| entry.bulk_restart.is_some() || !matches!(entry.state, State::Running | State::Starting))
                {
                    continue;
                }
                if pending.contains(index) {
                    // A desktop request can add work to another desktop turn.
                    // Never transfer permissions between distinct operator jobs.
                    if auth.is_none() && self.peek_restart_auth(id).is_none() {
                        if let Some((_, _, existing)) = line.waiting.iter_mut().find(|(i, endpoint, _)| i == index && endpoint == id) {
                            if existing.merge(&plan) {
                                queued_ids.push(id.clone());
                            }
                        }
                    }
                    continue;
                }
                queue.retain(|job| job.index() != *index);
                if let Some(auth) = &auth {
                    self.register_restart_auth(id, auth.clone());
                }
                pending.push(*index);
                line.waiting.push_back((*index, id.clone(), plan.clone()));
                queued_ids.push(id.clone());
            }
            if let Some(stopped) = first.filter(|_| !queued_ids.is_empty()) {
                let held = &mut line.first.get_or_insert_default().stopped;
                held.extend(stopped.iter().map(|(_, id)| id.clone()));
            }
            if plan.updates() && !queued_ids.is_empty() {
                live.iter_mut().for_each(|entry| entry.line_stopped = None);
            }
            !queued_ids.is_empty() && !std::mem::replace(&mut line.working, true)
        };
        self.drop_orphan_waiters();
        if start {
            let engine = self.clone();
            thread::spawn(move || engine.run_update_line());
        }
        queued_ids
    }

    /// Removes queued/pending work for `targets` before a host bulk stop or restart reserves them.
    pub(crate) fn clear_queued_for_targets(&self, targets: &[(usize, String)]) {
        let indices: Vec<usize> = targets.iter().map(|(index, _)| *index).collect();
        {
            let mut queue = lock(&self.queue);
            queue.retain(|queued| !indices.contains(&queued.index()));
        }
        {
            let mut pending = lock(&self.pending_restarts);
            pending.retain(|index| !indices.contains(index));
        }
        {
            let mut line = lock(&self.update_line);
            line.waiting.retain(|(_, id, _)| !targets.iter().any(|(_, target)| target == id));
        }
        for (_, id) in targets {
            self.clear_restart_auth(id);
        }
        self.drop_orphan_waiters();
        let config = self.config();
        let mut live = self.live();
        for (index, id) in targets {
            if config.servers.get(*index).is_some_and(|s| s.endpoint == *id) {
                if let Some(entry) = live.get_mut(*index) {
                    entry.bulk_restart = None;
                }
            }
        }
    }

    /// Marks targets for sequential one-at-a-time bulk restart with caller attribution recheck.
    pub(crate) fn queue_bulk_restarts_one_at_a_time(
        self: &Arc<Self>,
        targets: &[(usize, String)],
        update: bool,
        minutes: u32,
        reason: &str,
        auth: Option<RestartAuth>,
    ) -> Vec<String> {
        let mut scheduled = Vec::new();
        {
            let config = self.config();
            let mut live = self.live();
            for (index, id) in targets {
                if let Some(entry) = live.get_mut(*index).filter(|entry| {
                    matches!(entry.state, State::Running | State::Starting)
                        && config.servers.get(*index).is_some_and(|server| server.endpoint == *id)
                }) {
                    if let Some(auth) = &auth {
                        self.register_restart_auth(id, auth.clone());
                    }
                    entry.bulk_restart = Some(BulkRestart {
                        warning: Some((minutes, reason.to_owned())),
                        ..BulkRestart::new(update)
                    });
                    scheduled.push(id.clone());
                }
            }
        }
        scheduled
    }

    /// Overlap warnings for independent restarts or a single verified public
    /// download. A direct Steam update always has the worker to itself.
    fn rolling_turn(&self, waiting: &[TurnMember], installs: &[String]) -> Vec<TurnMember> {
        // A slow attachment blocks its own files, not other eligible installs.
        // Repeat this selection after staging since the live states may change.
        let blocked: HashSet<_> = {
            let live = self.live();
            waiting
                .iter()
                .zip(installs)
                .filter(|((index, ..), _)| live.get(*index).is_some_and(Live::loading_map))
                .map(|(_, folder)| folder)
                .collect()
        };
        if blocked.is_empty() {
            return self.ready_turn(waiting, installs);
        }
        let (ready, folders): (Vec<_>, Vec<_>) = waiting
            .iter()
            .zip(installs)
            .filter(|(_, folder)| !blocked.contains(folder))
            .map(|(member, folder)| (member.clone(), folder.clone()))
            .unzip();
        self.ready_turn(&ready, &folders)
    }

    fn ready_turn(&self, waiting: &[TurnMember], installs: &[String]) -> Vec<TurnMember> {
        if waiting.is_empty() {
            return Vec::new();
        }
        let available = self.read_start_memory(true);
        let (slots, first) = {
            let config = self.config();
            let live = self.live();
            (
                startup::restart_slots(&config, &live, available)
                    .min(self.start_cpu_limit.load(Ordering::Relaxed) as usize)
                    .min(self.startup_history.limit() as usize),
                next_install(waiting, installs, &live),
            )
        };
        let plan = &waiting[first].2;
        let mut turn: Vec<_> = waiting
            .iter()
            .zip(installs)
            .filter(|(_, folder)| **folder == installs[first])
            .map(|(member, _)| member.clone())
            .collect();
        if slots <= turn.len() || turn.iter().any(|member| member.2 != *plan) {
            return turn;
        }
        let public = |index| self.server(index).is_some_and(|s| update::keeps_public(s.folder.as_ref()));
        if plan.updates()
            && (!self.shared_cache().ok().flatten().is_some_and(|cache| update::keeps_public(&cache)) || !public(waiting[first].0))
        {
            return turn;
        }
        while turn.len() < slots {
            let (others, folders): (Vec<_>, Vec<_>) = waiting
                .iter()
                .cloned()
                .zip(installs.iter().cloned())
                .filter(|(member, _)| !turn.contains(member))
                .unzip();
            if others.is_empty() {
                break;
            }
            let next = next_install(&others, &folders, &self.live());
            let group: Vec<_> = others
                .iter()
                .zip(&folders)
                .filter(|(_, folder)| **folder == folders[next])
                .map(|(member, _)| member.clone())
                .collect();
            if group.len() + turn.len() > slots
                || group.iter().any(|member| member.2 != *plan)
                || (plan.updates() && !public(others[next].0))
            {
                break;
            }
            turn.extend(group);
        }
        turn
    }

    /// Keep the next group online while the previous group is installing.
    /// Each launch still goes through the normal startup admission check.
    fn run_update_line(self: &Arc<Self>) {
        let _done = LineWorker(self);
        // Each install folder is looked up on the disk once, here rather than on the window's thread.
        let mut keys: HashMap<String, String> = HashMap::new();
        let mut retries = DownloadRetries::default();
        let mut stalled_since = HashMap::new();
        let mut busy_since = HashMap::new();
        loop {
            let waiting: Vec<TurnMember> = {
                let mut line = lock(&self.update_line);
                if line.waiting.is_empty() {
                    line.working = false;
                    line.first = None;
                    return;
                }
                line.waiting.iter().cloned().collect()
            };
            // A new request joining a blocked line gets its own full wait.
            stalled_since.retain(|id, _| waiting.iter().any(|(_, endpoint, _)| endpoint == id));
            if self.expire_stalled_turns(&waiting, &mut stalled_since, Instant::now()) {
                continue;
            }
            // A slow map from an earlier installation can outlast several
            // faster ones. Leave the next group online and cancellable.
            if !self.can_begin_update_turn() {
                thread::sleep(waits().update_turn_poll);
                continue;
            }
            let folders: Vec<String> = {
                let config = self.config();
                waiting
                    .iter()
                    .map(|(i, ..)| config.servers.get(*i).map(|s| s.folder.clone()).unwrap_or_default())
                    .collect()
            };
            let mut key = |folder: &str| keys.entry(folder.to_string()).or_insert_with(|| folder_key(folder)).clone();
            // Rank whole installations. A populated sibling must not be
            // interrupted just because another map on its files is empty.
            let installs: Vec<_> = folders
                .iter()
                .zip(&waiting)
                .map(|(folder, (index, _, plan))| {
                    // A plain restart does not replace shared binaries.
                    if plan.updates() {
                        key(folder)
                    } else {
                        format!("restart:{index}")
                    }
                })
                .collect();
            let mut turn = self.rolling_turn(&waiting, &installs);
            // A member already starting when Restart all was requested must
            // finish attaching before we can safely stage or reserve its stop.
            if turn.is_empty() {
                thread::sleep(waits().update_turn_poll);
                continue;
            }
            let install_of = |member: &TurnMember| waiting.iter().position(|other| other == member).map(|at| &installs[at]);
            let lead = install_of(&turn[0]);
            let first = turn[0].2.updates() && lead.is_some_and(|lead| self.goes_first(&waiting, &installs, lead, &mut key));
            if first {
                turn.retain(|member| install_of(member) == lead);
            }
            // Leave the whole turn visible and cancellable while waiting for
            // the files. Recheck membership, pressure and permissions afterwards.
            retries
                .0
                .retain(|id, _| waiting.iter().any(|(_, endpoint, plan)| endpoint == id && plan.updates()));
            if retries.waiting(&turn, Instant::now()) {
                thread::sleep(waits().update_turn_poll);
                continue;
            }
            match self.prepare_update_turn(&turn) {
                DownloadStage::Ready => {
                    for (_, id, _) in &turn {
                        retries.0.remove(id);
                        busy_since.remove(id);
                    }
                }
                DownloadStage::Busy => {
                    // Another process can hold the shared cache through an
                    // entire Steam download. Don't spend network retries on it.
                    let expired: Vec<_> = turn
                        .iter()
                        .filter(|(_, id, _)| {
                            busy_since.entry(id.clone()).or_insert_with(Instant::now).elapsed() >= Duration::from_secs(300)
                        })
                        .cloned()
                        .collect();
                    if expired.is_empty() {
                        thread::sleep(waits().update_turn_poll);
                    } else {
                        for (_, id, _) in &expired {
                            busy_since.remove(id);
                        }
                        self.retire_unstaged_turn(&expired);
                    }
                    continue;
                }
                DownloadStage::Cancelled => {
                    self.end_update_line(LineEnd::Cancelled);
                    retries.0.clear();
                    busy_since.clear();
                    continue;
                }
                DownloadStage::Retry => {
                    // A busy cache, a missed build query or a newer release isn't
                    // a failed download. Keep the line cancellable during backoff.
                    let exhausted = retries.failed(&turn, Instant::now());
                    if !exhausted.is_empty() {
                        self.retire_unstaged_turn(&exhausted);
                    }
                    continue;
                }
                DownloadStage::Failed => {
                    if lock(&self.update_line).waiting.iter().any(|member| turn.contains(member)) {
                        self.give_up_update_line();
                        retries.0.clear();
                        self.toast_error(
                            "The shared download failed. Waiting updates were cancelled before shutdown. Check the log and try again.",
                        );
                    }
                    continue;
                }
            }
            if self.expire_stalled_turns(&waiting, &mut stalled_since, Instant::now()) {
                continue;
            }
            if !self.can_begin_update_turn() {
                thread::sleep(waits().update_turn_poll);
                continue;
            }
            // A long download may outlast Steam's answer or the empty
            // server may now have players. Re-evaluate before warning anyone.
            if !self.rolling_turn(&waiting, &installs).starts_with(&turn) {
                thread::sleep(waits().update_turn_poll);
                continue;
            }
            {
                let mut line = lock(&self.update_line);
                if !turn.iter().all(|member| line.waiting.contains(member)) {
                    continue;
                }
                line.waiting.retain(|member| !turn.contains(member));
            }
            let build = |begun: &[(usize, String)]| {
                let folder = begun.first().and_then(|(index, id)| self.server(self.place_of(*index, id)?));
                folder.and_then(|server| steam::installed_build(server.folder.as_ref()))
            };
            let before = first
                .then(|| build(&turn.iter().map(|(index, id, _)| (*index, id.clone())).collect::<Vec<_>>()))
                .flatten();
            let runs: HashMap<String, u64> = {
                let live = self.live();
                turn.iter()
                    .filter_map(|(index, id, _)| Some((id.clone(), live.get(*index)?.run_generation)))
                    .collect()
            };
            let begun = self.begin_turn(&turn);
            self.wait_for_turn(&begun);
            if !begun.is_empty() {
                stalled_since.clear();
            }
            let mut stops = lock(&self.turn_stops);
            for (_, id, _) in &turn {
                stops.remove(id);
            }
            drop(stops);
            if first && !begun.is_empty() {
                match self.first_came_up(&begun, &runs) {
                    Some(Ok(())) if build(&begun).is_some_and(|now| Some(now) != before) => lock(&self.update_line).first = None,
                    // It came back as it was or left the list, which says nothing about the new build. The next one is the first then.
                    Some(Ok(())) | None => {
                        if let Some(first) = &mut lock(&self.update_line).first {
                            first.trying = None;
                        }
                    }
                    Some(Err(index)) => {
                        self.stop_after_first(index);
                        retries.0.clear();
                    }
                }
            }
        }
    }

    /// Whether the installation `lead` is to be updated before the others. Over when there are no others.
    fn goes_first(&self, waiting: &[TurnMember], installs: &[String], lead: &str, key: &mut impl FnMut(&str) -> String) -> bool {
        let Some(stopped) = lock(&self.update_line).first.as_ref().map(|first| first.stopped.clone()) else {
            return false;
        };
        let folders: Vec<String> = {
            let config = self.config();
            let theirs = config.servers.iter().filter(|s| stopped.contains(&s.endpoint));
            theirs.map(|s| s.folder.clone()).collect()
        };
        let others = waiting
            .iter()
            .zip(installs)
            .any(|((_, _, plan), install)| plan.updates() && install != lead)
            || folders.iter().any(|folder| key(folder) != lead);
        if !others {
            lock(&self.update_line).first = None;
        }
        others
    }

    /// Waits until the installation updated first is ready for players, as its log says. A running game alone is no
    /// proof. `Err` is the server that didn't get there, and None that nothing waits for it any more, or that it was
    /// stopped on purpose, which is no proof either way. `runs` has each
    /// server's run before its turn: one still on it was never stopped, so there is nothing to wait for.
    fn first_came_up(&self, begun: &[(usize, String)], runs: &HashMap<String, u64>) -> Option<Result<(), usize>> {
        let began = Instant::now();
        let most = begun.iter().filter_map(|(listed, id)| {
            let index = self.place_of(*listed, id)?;
            let startup = Duration::from_secs(u64::from(self.server(index)?.startup_timeout_minutes) * 60);
            let usual = self.live().get(index)?.last_load.unwrap_or_default();
            // One that hangs is started afresh once, and gets the same time again.
            let twice = if startup.is_zero() {
                startup
            } else {
                startup * 2 + Duration::from_secs(300)
            };
            Some(twice.max(usual * 3))
        });
        let limit = most.fold(waits().first_ready, Duration::max);
        if let Some(first) = &mut lock(&self.update_line).first {
            first.trying = begun.first().map(|(_, id)| id.clone());
        }
        let mut idle = HashMap::<&str, Instant>::new();
        let mut asked_down = HashSet::<(&str, u64)>::new();
        loop {
            if !self.waits_behind_first() {
                return None;
            }
            let (mut waiting, mut silent) = (false, None);
            for (listed, id) in begun {
                let Some(index) = self.place_of(*listed, id) else { continue };
                let planned = self.waiting_for(index).is_some();
                let live = self.live();
                let Some(entry) = live.get(index) else { continue };
                let new_runs = entry.run_generation - runs.get(id).copied().unwrap_or_default().min(entry.run_generation);
                if new_runs > FIRST_RUNS {
                    return Some(Err(index));
                }
                let ready = new_runs == 0 || entry.event_counts[crate::logwatch::Event::Ready.slot()] > 0;
                if entry.state == State::Running && ready {
                    continue;
                }
                waiting = true;
                // Nothing was to follow this stop, or it was a force stop.
                let to_stay_down = entry.stop_after == Some(After::Nothing) || entry.cancel.load(Ordering::Relaxed);
                if !entry.in_countdown && to_stay_down {
                    asked_down.insert((id.as_str(), entry.run_generation));
                }
                if entry.state == State::Stopped && !planned && !entry.after_stop {
                    if idle.entry(id).or_insert_with(Instant::now).elapsed() >= turn_idle() {
                        // Stopped on purpose while it came up, which says nothing about the new build.
                        let asked = asked_down.contains(&(id.as_str(), entry.run_generation));
                        return (!asked).then_some(Err(index));
                    }
                } else {
                    idle.remove(id.as_str());
                }
                // A log that can't be read says nothing, while an answer from this run's console still does.
                if entry.state != State::Running || !entry.has_fresh_roster() {
                    silent = Some(index);
                }
            }
            if !waiting {
                return Some(Ok(()));
            }
            if began.elapsed() >= limit {
                return Some(silent.map_or(Ok(()), Err));
            }
            thread::sleep(waits().update_turn_poll);
        }
    }

    /// Whether anything still waits for the first installation. Nothing does once it is cancelled.
    fn waits_behind_first(&self) -> bool {
        let config = self.config();
        let queue = lock(&self.queue);
        let line = lock(&self.update_line);
        line.first.as_ref().is_some_and(|first| {
            line.waiting.iter().any(|(_, _, plan)| plan.updates())
                || queue.iter().any(|queued| {
                    matches!(queued, Queued::Update(..))
                        && config
                            .servers
                            .get(queued.index())
                            .is_some_and(|s| first.stopped.contains(&s.endpoint))
                })
        })
    }

    /// The first installation didn't come up on the new build, so nobody else gets it.
    fn stop_after_first(&self, index: usize) {
        let off = self.end_update_line(LineEnd::First);
        // By id from here on, as the list can change while the disk is read.
        let all: Vec<_> = self
            .config()
            .servers
            .iter()
            .map(|s| (s.endpoint.clone(), s.folder.clone()))
            .collect();
        let Some((first, folder)) = all.get(index) else { return };
        let on_first = steam::installed_build_and_branch(folder.as_ref());
        let now = Local::now();
        let held = crate::config::HeldBuild {
            first: first.clone(),
            build: on_first.as_ref().map(|(build, _)| build.clone()).unwrap_or_default(),
            at: now.timestamp(),
        };
        let wait = FirstWait::of(&held, Instant::now(), held.at);
        // One known to be on another Steam branch never gets that build. A record that can't be read says nothing.
        let elsewhere = |folder: &str| {
            let branches = on_first.as_ref().zip(steam::installed_build_and_branch(folder.as_ref()));
            branches.is_some_and(|((_, first), (_, other))| !other.eq_ignore_ascii_case(first))
        };
        let off_it = off.iter().filter_map(|other| all.get(*other)).map(|(_, folder)| folder);
        let folders: Vec<_> = off_it.filter(|folder| !elsewhere(folder)).collect();
        // Any server on their files would update them as well.
        let shares = |own: &str| !own.trim().is_empty() && folders.iter().any(|folder| same_folder(own.as_ref(), folder.as_ref()));
        let others: HashSet<_> = all
            .iter()
            .filter(|(id, own)| id != first && shares(own))
            .map(|(id, _)| id)
            .collect();
        {
            let mut config = self.config();
            let mut live = self.live();
            let config = &mut *config;
            for (server, entry) in config.servers.iter().zip(live.iter_mut()) {
                if others.contains(&server.endpoint) {
                    entry.first_wait = Some(wait.clone());
                    config.held_builds.insert(server.endpoint.clone(), held.clone());
                } else if server.endpoint == *first {
                    entry.line_stopped = Some((now, off.len()));
                }
            }
        }
        self.save();
        let others = match off.len() {
            1 => "1 other server keeps".to_string(),
            n => format!("{n} other servers keep"),
        };
        let text = format!("Didn't come up after its update. Update all stopped, and {others} the old version.");
        self.fail(self.place_of(index, first), &text);
        self.link_notice(first, &text, None, true);
    }

    /// Stage only public builds on hosts with a usable shared cache. A
    /// private branch or direct install retains its existing update path.
    pub(super) fn prepare_update_turn(&self, turn: &[TurnMember]) -> DownloadStage {
        for (index, id, plan) in turn {
            if !plan.updates() {
                continue;
            }
            let index = *index;
            let Some(server) = self.server(index).filter(|s| s.endpoint == *id) else {
                continue;
            };
            let pending = lock(&self.pending_restarts).contains(&index);
            if !pending
                || self.state_of(index) != Some(State::Running)
                || self.peek_restart_auth(id).is_some_and(|auth| auth.check().is_err())
            {
                continue;
            }
            let branch = match steam::update_branch(server.folder.as_ref(), steam::BranchUpdate::Keep) {
                Ok((branch, _)) => branch,
                Err(why) => {
                    self.note(index, format!("Can't confirm the installed branch before shutdown: {why}"));
                    return DownloadStage::Retry;
                }
            };
            if !steam::branch_is_public(&branch) {
                return DownloadStage::Ready;
            }
            let cache = match self.shared_cache() {
                Ok(Some(cache)) if update::keeps_public(&cache) => cache,
                Ok(_) => return DownloadStage::Ready,
                Err(why) => {
                    // As in run_update_held, an unusable cache means a direct
                    // update. ready_turn limits it to one installation.
                    self.note(index, format!("Not using the shared download: {why}"));
                    return DownloadStage::Ready;
                }
            };
            if self.build_answer_old() {
                let steamcmd = PathBuf::from(self.config().steamcmd_path.clone());
                if self.ask_steam_builds(&steamcmd).is_none() {
                    return DownloadStage::Retry;
                }
            }
            if matches!(plan, TurnPlan::Update(_)) && self.up_to_date_server(&server) != Some(false) {
                continue;
            }
            let Some(latest) = self.cached_build_for(&branch) else {
                return DownloadStage::Retry;
            };
            let stage = self.stage_download(index, &cache, Some(&latest));
            if stage != DownloadStage::Ready {
                return stage;
            }
            if self.build_answer_old() {
                let steamcmd = PathBuf::from(self.config().steamcmd_path.clone());
                if self.ask_steam_builds(&steamcmd).is_none() {
                    return DownloadStage::Retry;
                }
            }
            let target = self.cached_build_for(&branch);
            return if target.is_some() && steam::installed_build(&cache) == target {
                DownloadStage::Ready
            } else {
                DownloadStage::Retry
            };
        }
        DownloadStage::Ready
    }

    fn expire_stalled_turns(&self, waiting: &[TurnMember], since: &mut HashMap<String, Instant>, now: Instant) -> bool {
        let expired: Vec<_> = waiting
            .iter()
            .filter(|(_, id, _)| {
                let first = *since.entry(id.clone()).or_insert(now);
                now.saturating_duration_since(first) >= crate::supervise::RESTART_WAIT
            })
            .cloned()
            .collect();
        if expired.is_empty() {
            return false;
        }
        let message = "No restart group could proceed for four hours. Expired requests were cancelled. Check the queue and retry.";
        let retired = self.retire_waiting(&expired);
        if !retired.is_empty() {
            for (index, id) in retired {
                since.remove(&id);
                if self.server(index).is_some_and(|s| s.endpoint == id) {
                    self.note(index, message);
                }
            }
            self.toast_error(message);
        }
        true
    }

    fn retire_unstaged_turn(&self, turn: &[TurnMember]) {
        if !self.retire_waiting(turn).is_empty() {
            self.toast_error("Steam or the shared cache stayed unavailable. This group was left online. Check the download and retry.");
        }
    }

    fn retire_waiting(&self, turn: &[TurnMember]) -> Vec<(usize, String)> {
        let mut retired = Vec::new();
        let mut pending = lock(&self.pending_restarts);
        let mut line = lock(&self.update_line);
        line.waiting.retain(|member| {
            if !turn.contains(member) {
                return true;
            }
            pending.retain(|index| *index != member.0);
            self.clear_restart_auth(&member.1);
            retired.push((member.0, member.1.clone()));
            false
        });
        retired
    }

    /// A grant check or install scan can finish after another job has replaced
    /// this turn. Retire only its own membership, before any stop takes it over.
    fn retire_turn_request(&self, index: usize, id: &str, grant: Option<&RestartAuth>) -> bool {
        let config = self.config();
        let live = self.live();
        let mut pending = lock(&self.pending_restarts);
        if config.servers.get(index).is_none_or(|server| server.endpoint != id)
            || live
                .get(index)
                .is_none_or(|entry| matches!(entry.stop_after, Some(After::QueueRestart | After::QueueUpdateRestart)))
            || !pending.contains(&index)
            || !RestartAuth::same_request(grant, self.peek_restart_auth(id).as_ref())
        {
            return false;
        }
        pending.retain(|waiting| *waiting != index);
        if let Some(auth) = grant {
            self.clear_matching_restart_auth(id, auth);
        }
        true
    }

    /// Starts one turn of Update all's running servers counting down, to stop, update and start again.
    /// Returns the servers whose countdown began.
    pub(super) fn begin_turn(self: &Arc<Self>, turn: &[TurnMember]) -> Vec<(usize, String)> {
        let mut begun = Vec::new();
        let mut updates = Vec::new();
        for (index, id, plan) in turn {
            let index = *index;
            // Taken out of the line, stopped by hand meanwhile, or no longer the same server.
            let grant = {
                let pending = lock(&self.pending_restarts);
                if !pending.contains(&index) {
                    continue;
                }
                self.peek_restart_auth(id)
            };
            if self.server(index).is_none_or(|s| s.endpoint != *id) {
                continue;
            }
            if let Some(auth) = &grant {
                if let Err(reason) = auth.check() {
                    if self.retire_turn_request(index, id, Some(auth)) {
                        self.fail(Some(index), &auth.refusal_message(&reason));
                    }
                    auth.notify_denied(&reason);
                    continue;
                }
            }
            if matches!(plan, TurnPlan::Update(_)) && self.state_of(index) == Some(State::Running) && self.build_answer_old() {
                let steamcmd = PathBuf::from(self.config().steamcmd_path.clone());
                self.ask_steam_builds(&steamcmd);
            }
            if (matches!(plan, TurnPlan::Update(_)) && self.up_to_date(index) != Some(false))
                || (plan.updates()
                    && self.server(index).is_some_and(|server| {
                        let branch = steam::installed_branch(server.folder.as_ref());
                        let latest = self.cached_build_for(&branch);
                        self.steam_update_stalled(&server, &branch, latest.as_deref())
                    }))
            {
                self.retire_turn_request(index, id, grant.as_ref());
                continue;
            }
            if plan.updates() {
                updates.push((index, id.clone(), plan.clone(), grant));
                continue;
            }
            let TurnPlan::Restart { countdown, reason, .. } = plan else {
                unreachable!()
            };
            if self.stop_checked_at(index, Some(id), (*countdown, None), reason, After::QueueRestart, |entry, _| {
                entry.state == State::Running
                    && lock(&self.pending_restarts).contains(&index)
                    && RestartAuth::same_request(grant.as_ref(), self.peek_restart_auth(id).as_ref())
            }) {
                begun.push((index, id.clone()));
                // Taken out of the line just before the stop began: its countdown is called off once it is
                // under way, as it would have been had it begun a moment sooner. One that skips its countdown
                // stops anyway, and `after_stop` starts it again.
                if !lock(&self.pending_restarts).contains(&index) {
                    let until = Instant::now() + Duration::from_secs(2);
                    while self.state_of(index) == Some(State::Stopping) && Instant::now() < until {
                        if self.counting_down(index) {
                            self.cancel_countdown(index);
                            break;
                        }
                        thread::sleep(Duration::from_millis(20));
                    }
                }
            } else {
                self.retire_turn_request(index, id, grant.as_ref());
            }
        }
        if !updates.is_empty() {
            begun.extend(self.begin_install_updates(&updates));
        }
        begun
    }

    // Updating shared files requires every live sibling. Check all permissions
    // first, then reserve each install atomically, as automatic updates do.
    fn begin_install_updates(self: &Arc<Self>, updates: &[(usize, String, TurnPlan, Option<RestartAuth>)]) -> Vec<(usize, String)> {
        let folders: Vec<_> = self
            .config()
            .servers
            .iter()
            .map(|s| (s.endpoint.clone(), s.folder.clone()))
            .collect();
        // Resolve aliases without holding any locks. Recheck the snapshot before shutdown.
        let keys: Vec<_> = folders.iter().map(|(_, folder)| folder_key(folder)).collect();
        let mut begun = Vec::new();
        let mut seen = HashSet::new();
        for (index, ..) in updates {
            let Some(key) = keys.get(*index) else { continue };
            if !seen.insert(key) {
                continue;
            }
            let members: Vec<_> = updates.iter().filter(|(i, ..)| keys.get(*i) == Some(key)).collect();
            let after = After::QueueUpdateRestart;
            let plans: Vec<_> = members
                .iter()
                .map(|(_, _, plan, grant)| {
                    let (minutes, reason) = match plan {
                        TurnPlan::Update(minutes) => (self.countdown_minutes(*minutes, after), DEFAULT_REASON),
                        TurnPlan::Restart { countdown, reason, .. } => (*countdown, reason.as_str()),
                    };
                    let mut stop = self.stop_plan((minutes, None), after);
                    stop.update_auth.clone_from(grant);
                    (stop, reason)
                })
                .collect();
            // Path resolution can be slow. Recheck before reserving the whole install,
            // outside engine locks, and keep the same grant through each countdown.
            let denied = plans.iter().find_map(|(plan, _)| {
                let grant = plan.update_auth.as_ref()?;
                grant.check().err().map(|why| (grant, why))
            });
            let mut blocker = None;
            let reserved = {
                let config = self.config();
                let mut live = self.live();
                let pending = lock(&self.pending_restarts);
                let unchanged = config
                    .servers
                    .iter()
                    .map(|s| (&s.endpoint, &s.folder))
                    .eq(folders.iter().map(|(id, folder)| (id, folder)));
                let ready = denied.is_none()
                    && unchanged
                    && members.iter().all(|(i, id, _, grant)| {
                        config.servers[*i].endpoint == *id
                            && self.launch_hold(&config.servers[*i]).is_none()
                            && pending.contains(i)
                            && RestartAuth::same_request(grant.as_ref(), self.peek_restart_auth(id).as_ref())
                            && live[*i].state == State::Running
                    })
                    && keys
                        .iter()
                        .enumerate()
                        .all(|(i, other)| other != key || live[i].state == State::Stopped || members.iter().any(|member| member.0 == i));
                if !ready {
                    if unchanged {
                        blocker = keys.iter().enumerate().find_map(|(i, other)| {
                            (other == key && live[i].state != State::Stopped && !members.iter().any(|member| member.0 == i))
                                .then(|| config.servers[i].name.clone())
                        });
                    }
                    Vec::new()
                } else {
                    let group = (members.len() > 1).then(next_scan_token);
                    let mut stops = lock(&self.turn_stops);
                    members
                        .iter()
                        .zip(&plans)
                        .map(|((i, id, ..), (plan, _))| {
                            let server = &config.servers[*i];
                            let cancel = Arc::new(AtomicBool::new(false));
                            stops.insert(id.clone());
                            live[*i].in_line = Some(live[*i].run_generation);
                            let stop = stop::reserve_stop(*i, server, &mut live[*i], plan, after, &cancel, group);
                            (*i, server.clone(), stop)
                        })
                        .collect()
                }
            };
            if reserved.is_empty() {
                let message = if let Some((grant, why)) = denied {
                    grant.notify_denied(&why);
                    grant.refusal_message(&why)
                } else if let Some(name) = blocker {
                    format!("Update skipped. {name} is using the same installation and cannot restart with this group.")
                } else {
                    "Update skipped because the install changed or not all maps using it could restart together".to_string()
                };
                self.toast_error(&message);
                for (i, id, _, grant) in members {
                    if self.retire_turn_request(*i, id, grant.as_ref()) {
                        self.note(*i, &message);
                    }
                }
                continue;
            }
            for ((i, server, stop), (plan, reason)) in reserved.into_iter().zip(plans) {
                begun.push((i, server.endpoint.clone()));
                self.launch_stop(i, server, stop, &plan, reason, after, Vec::new());
            }
        }
        begun
    }

    /// Waits until every server of a turn is back, loading, or stopped with nothing left in line
    /// for it for a while, as when its start failed or it was stopped by hand. One whose work after its stop is
    /// held up by a shutdown isn't back, even taken out of the line. Found by its id, as places can shift then.
    pub(super) fn wait_for_turn(&self, turn: &[(usize, String)]) {
        let began = Instant::now();
        let mut idle_since: HashMap<usize, Instant> = HashMap::new();
        while began.elapsed() < UPDATE_TURN_LIMIT {
            let back = turn.iter().all(|(listed, id)| {
                let Some(index) = self.place_of(*listed, id) else { return true };
                let waiting = self.waiting_for(index).is_some() || self.live().get(index).is_some_and(|entry| entry.after_stop);
                match self.state_of(index) {
                    Some(State::Starting | State::Running) | None => true,
                    Some(State::Stopped) if !waiting => idle_since.entry(*listed).or_insert_with(Instant::now).elapsed() >= turn_idle(),
                    _ => {
                        idle_since.remove(listed);
                        false
                    }
                }
            });
            if back {
                return;
            }
            thread::sleep(waits().update_turn_poll);
        }
    }

    fn can_begin_update_turn(&self) -> bool {
        if self.session_ending() {
            return false;
        }
        let available = self.read_start_memory(true);
        let config = self.config();
        let live = self.live();
        self.update_window_open(&config, &live, available)
    }

    /// The supervisor and Update all must agree on when another installation
    /// may start its countdown. The live lock also protects stop reservations.
    pub(crate) fn update_window_open(&self, config: &Config, live: &[Live], available: u64) -> bool {
        if self.cache_busy.load(Ordering::Acquire)
            || self.queue_busy.load(Ordering::Relaxed)
            || live.iter().any(|entry| {
                entry.state.is_steam_job()
                    || entry.after_stop
                    || (entry.state == State::Stopping && entry.stop_after.is_some_and(|after| after != After::Nothing))
            })
            || lock(&self.queue).iter().any(Queued::starts_server)
        {
            return false;
        }
        if !live.iter().any(Live::loading_map) {
            // Stopping the first server frees the memory it needs to return.
            return true;
        }
        if config.update_parallelism() <= 1 || self.startup_pause(config, live, available).is_some() {
            return false;
        }
        if live.iter().filter(|entry| entry.loading_map()).count() < config.update_parallelism() as usize {
            return true;
        }
        // Only accelerate an empty maintenance window with the operator's
        // opt-in. A new player or an uncertain roster closes it immediately.
        // With loads already active, rolling_turn takes one more install.
        config.skip_countdown_if_empty
            && live.iter().any(|entry| entry.state == State::Running)
            && live
                .iter()
                .filter(|entry| entry.state == State::Running)
                .all(|entry| entry.players.is_empty() && entry.has_fresh_roster())
    }

    pub(crate) fn automatic_update_window_open(&self, config: &Config, live: &[Live], available: u64) -> bool {
        let manual = lock(&self.update_line).working;
        !manual && self.update_window_open(config, live, available)
    }

    /// How many servers an all-servers action would act on in these states, for the confirm step.
    pub fn count_in_states(&self, cluster: Option<&str>, states: &[State]) -> usize {
        self.group(cluster)
            .into_iter()
            .filter(|i| self.state_of(*i).is_some_and(|s| states.contains(&s)))
            .count()
    }

    /// Installed servers that are stopped, which is who Update all stopped servers reaches.
    pub(crate) fn stopped_installed(&self, cluster: Option<&str>) -> Vec<usize> {
        let group = self.group(cluster);
        group
            .into_iter()
            .filter(|i| self.state_of(*i) == Some(State::Stopped) && self.server(*i).is_some_and(|s| s.installed()))
            .collect()
    }

    /// Updates the stopped servers one after another and leaves them stopped. Running ones are not touched.
    pub fn update_stopped(self: &Arc<Self>, cluster: Option<&str>) {
        if !self.has_steamcmd() {
            let cluster = cluster.map(str::to_string);
            self.fetch_steamcmd(move |engine| engine.update_stopped(cluster.as_deref()));
            return;
        }
        let stopped = self.stopped_installed(cluster);
        self.toast(match stopped.len() {
            0 => "No stopped server to update.".to_string(),
            1 => "Updating 1 stopped server.".to_string(),
            n => format!("Updating {n} stopped servers, one at a time."),
        });
        self.queue_updates(stopped);
    }

    /// Restarts running servers with a warning, and with `update` installs the latest build on the way, whatever
    /// the build is. Stopped servers are only updated with `update`, and stay stopped. Managed starts
    /// keep later groups online until there's room to bring them back.
    pub fn restart_all(self: &Arc<Self>, cluster: Option<&str>, update: bool) {
        if update && !self.has_steamcmd() {
            let cluster = cluster.map(str::to_string);
            self.fetch_steamcmd(move |engine| engine.restart_all(cluster.as_deref(), true));
            return;
        }
        let stopped = if update { self.stopped_installed(cluster) } else { Vec::new() };
        self.restart_group(self.group(cluster), update);
        self.queue_updates(stopped);
    }

    /// Restarts the running servers of `group`, as Restart all does for all of them.
    pub(crate) fn restart_group(self: &Arc<Self>, group: Vec<usize>, update: bool) {
        self.restart_group_as(group.into_iter().map(|index| (index, None)).collect(), update, None);
    }

    pub(super) fn restart_group_as(self: &Arc<Self>, group: Vec<(usize, Option<&str>)>, update: bool, auth: Option<RestartAuth>) {
        if self.config().one_restart_at_a_time {
            let config = self.config();
            let mut live = self.live();
            for (index, expected) in group {
                let Some(server) = config.servers.get(index).filter(|s| expected.is_none_or(|id| s.endpoint == id)) else {
                    continue;
                };
                if let Some(entry) = live
                    .get_mut(index)
                    .filter(|entry| matches!(entry.state, State::Running | State::Starting))
                {
                    if let Some(auth) = &auth {
                        if entry.bulk_restart.is_some()
                            || lock(&self.pending_restarts).contains(&index)
                            || self.launch_hold(server).is_some()
                        {
                            continue;
                        }
                        self.register_restart_auth(&server.endpoint, auth.clone());
                    }
                    entry.bulk_restart = Some(BulkRestart::new(update));
                }
            }
        } else {
            let after = if update { After::UpdateRestart } else { After::Restart };
            self.stop_group(
                group,
                self.countdown_minutes(self.restart_countdown(), after),
                BULK_RESTART_REASON,
                after,
                auth,
            );
        }
    }

    /// The updates about to be queued for these stopped servers belong together, so one that fails ends the rest.
    pub(crate) fn mark_in_line(&self, stopped: impl Iterator<Item = usize>) {
        let mut live = self.live();
        for index in stopped {
            if let Some(entry) = live.get_mut(index) {
                entry.in_line = Some(entry.run_generation);
            }
        }
    }

    /// Lines up updates for stopped servers, once each, so pressing a button twice doesn't update them twice.
    fn queue_updates(&self, stopped: Vec<usize>) {
        self.mark_in_line(stopped.iter().copied());
        let mut queue = lock(&self.queue);
        for index in stopped {
            queue_update(&mut queue, index, false);
        }
    }

    pub fn stop_all(self: &Arc<Self>, cluster: Option<&str>, minutes: u32, reason: &str, after: After) {
        // The pop-up's own answer, whatever the saved countdown setting says.
        let group = self.group(cluster).into_iter().map(|index| (index, None)).collect();
        self.stop_group(group, (minutes > 0).then_some(minutes), reason, after, None);
    }

    fn stop_group(
        self: &Arc<Self>,
        mut group: Vec<(usize, Option<&str>)>,
        countdown: Option<u32>,
        reason: &str,
        after: After,
        auth: Option<RestartAuth>,
    ) {
        {
            let config = self.config();
            group.retain(|&(index, expected)| expected.is_none_or(|id| config.servers.get(index).is_some_and(|s| s.endpoint == id)));
            let mut live = self.live();
            // Restart all applies only to active servers. Maps still waiting
            // to start (including returns from an update) must keep their jobs.
            if matches!(
                after,
                After::Restart | After::UpdateRestart | After::QueueRestart | After::QueueUpdateRestart
            ) {
                group.retain(|&(index, _)| live.get(index).is_some_and(|e| matches!(e.state, State::Running | State::Starting)));
            }
            lock(&self.queue).retain(|queued| {
                let remove = group.iter().any(|&(index, _)| index == queued.index());
                if remove && queued.starts_server() {
                    if let Some(entry) = live.get_mut(queued.index()) {
                        entry.start_batch = None;
                    }
                }
                !remove
            });
        }
        self.drop_orphan_waiters();
        let after = match after {
            After::Restart => After::QueueRestart,
            After::UpdateRestart => After::QueueUpdateRestart,
            other => other,
        };
        let listed = matches!(after, After::QueueRestart | After::QueueUpdateRestart);
        if listed && group.len() > 1 && self.config().one_start_at_a_time {
            let mut held = Vec::new();
            let targets: Vec<_> = {
                let config = self.config();
                let live = self.live();
                group
                    .iter()
                    .filter_map(|&(index, expected)| {
                        let server = config.servers.get(index)?;
                        let entry = live.get(index)?;
                        if expected.is_some_and(|id| server.endpoint != id) || !matches!(entry.state, State::Running | State::Starting) {
                            return None;
                        }
                        if let Some(reason) = self.launch_hold(server) {
                            held.push((index, reason));
                            return None;
                        }
                        Some((index, server.endpoint.clone()))
                    })
                    .collect()
            };
            if targets.len() > 1 {
                for (index, reason) in held {
                    self.tell_held(index, &reason, true, false);
                }
                self.queue_rolling_restarts(&targets, after == After::QueueUpdateRestart, countdown, reason, auth);
                return;
            }
        }
        for (index, expected) in group {
            // A stopped server isn't stopping, so nothing would ever take it out of this list.
            // Nor is one whose starts are held, as `stop` leaves it running.
            // Listed in the hold that begins its stop, so nothing sees one without the other.
            self.stop_reserved(
                index,
                expected,
                (countdown, None),
                reason,
                after,
                |entry, _, _, config| {
                    if listed && self.launch_hold(&config.servers[index]).is_none() {
                        let mut pending = lock(&self.pending_restarts);
                        if auth.is_some() && (entry.bulk_restart.is_some() || pending.contains(&index)) {
                            return false;
                        }
                        pending.push(index);
                    }
                    true
                },
                auth.clone(),
            );
        }
    }

    /// Asking for a server to be kept running ends any pause left by stopping it.
    pub fn end_auto_start_pause(&self, index: usize) {
        if let Some(entry) = self.live().get_mut(index) {
            entry.auto_start_paused_until = None;
        }
    }

    /// Endpoint-safe version of `end_auto_start_pause`.
    pub(crate) fn end_auto_start_pause_as(&self, endpoint: &str) {
        let config = self.config();
        let Some(index) = endpoint_index(&config, endpoint) else {
            return;
        };
        if let Some(entry) = self.live().get_mut(index) {
            entry.auto_start_paused_until = None;
        }
    }

    /// Endpoint-safe cancellation of any queued/pending restart or countdown.
    #[cfg(test)]
    pub(crate) fn cancel_waiting_as(&self, endpoint: &str) {
        {
            let config = self.config();
            let Some(index) = endpoint_index(&config, endpoint) else {
                lock(&self.update_line).waiting.retain(|(_, id, _)| id != endpoint);
                self.clear_restart_auth(endpoint);
                return;
            };
            self.remove_waiting(index, endpoint);
        }
        self.drop_orphan_waiters();
    }

    /// Check and optionally cancel only the original run's pending restart.
    /// Once save/exit begins, leave its return to service intact.
    pub(crate) fn queued_restart_control(&self, endpoint: &str, generation: u64, auth: Option<&RestartAuth>, cancel: bool) -> bool {
        let config = self.config();
        let Some(index) = endpoint_index(&config, endpoint) else {
            return false;
        };
        let mut live = self.live();
        let Some(entry) = live.get(index).filter(|entry| entry.run_generation == generation) else {
            return false;
        };
        let mut pending = lock(&self.pending_restarts);
        if !RestartAuth::same_request(auth, self.peek_restart_auth(endpoint).as_ref()) {
            return false;
        }
        let waiting = entry.bulk_restart.is_some() || pending.contains(&index);
        let countdown = countdown_cancellable(entry)
            && matches!(
                entry.stop_after,
                Some(After::Restart | After::UpdateRestart | After::QueueRestart | After::QueueUpdateRestart)
            );
        if !(waiting && matches!(entry.state, State::Running | State::Starting) || countdown) {
            return false;
        }
        if cancel {
            if countdown {
                stop::call_off_countdown(&live, entry);
            } else {
                live[index].bulk_restart = None;
                live[index].restart_blocked = false;
                pending.retain(|i| *i != index);
                lock(&self.update_line).waiting.retain(|(_, id, _)| id != endpoint);
            }
            self.clear_restart_auth(endpoint);
        }
        true
    }

    /// Drops the queued or pending restart of the server `entry`, under the locks. Starts and updates asked for on
    /// their own stay. True when there was one.
    pub(super) fn drop_planned_return(&self, index: usize, endpoint: &str, entry: &mut Live) -> bool {
        let mut queue = lock(&self.queue);
        let mut pending = lock(&self.pending_restarts);
        let before = (queue.len(), pending.len(), entry.start_retry);
        queue.retain(|job| {
            !matches!(job, Queued::Restart(i) if *i == index)
                && (entry.start_is_independent || !matches!(job, Queued::UpdateStart(i, _) | Queued::StartOnly(i) if *i == index))
        });
        pending.retain(|waiting| *waiting != index);
        lock(&self.update_line).waiting.retain(|(_, id, _)| id != endpoint);
        if !entry.start_is_independent {
            entry.cancel_start_retry();
        }
        let turn = entry.bulk_restart.take().is_some();
        turn || before != (queue.len(), pending.len(), entry.start_retry)
    }

    /// Calls off this server's stop, restart or update countdown and its queued or pending restart, whoever began
    /// them. Queued starts and updates stay. True when there was something to call off.
    pub(crate) fn cancel_countdown_or_restart(&self, endpoint: &str) -> bool {
        let cancelled = {
            let config = self.config();
            let Some(index) = endpoint_index(&config, endpoint) else {
                return false;
            };
            let mut live = self.live();
            let Some(entry) = live.get_mut(index) else { return false };
            let counting = countdown_cancellable(entry);
            let cancelled = self.drop_planned_return(index, endpoint, entry) || counting;
            if counting {
                stop::call_off_countdown(&live, &live[index]);
            }
            if cancelled {
                self.clear_restart_auth(endpoint);
            }
            cancelled
        };
        if cancelled {
            self.drop_orphan_waiters();
        }
        cancelled
    }

    /// The same for every server, or every server in a cluster, but those left out of multi-server commands.
    pub fn end_auto_start_pauses(&self, cluster: Option<&str>) {
        for index in self.group(cluster) {
            self.end_auto_start_pause(index);
        }
    }

    pub fn kill_cluster(&self, cluster: &str) {
        let members: Vec<usize> = {
            let config = self.config();
            config
                .servers
                .iter()
                .enumerate()
                .filter(|(_, server)| server.cluster_id == cluster)
                .map(|(index, _)| index)
                .collect()
        };
        self.kill_each(members);
    }

    pub fn kill_all(&self) {
        let order = self.config().tab_order();
        self.kill_each(order);
    }

    fn kill_each(&self, members: Vec<usize>) {
        // Queued starts and restarts would bring the servers back after the force stop.
        for index in members.iter().copied() {
            self.cancel_waiting(index);
        }
        for index in members {
            self.kill(index);
            // Something may have been lined up for it just before.
            self.cancel_waiting(index);
        }
    }

    /// Changes a running server's CPU settings on the spot. No cores chosen means all of them.
    pub fn apply_cpu(&self, index: usize, mask: u64, extra: &[u32], priority: u8) {
        let name = self
            .config()
            .servers
            .get(index)
            .map(|server| server.name.clone())
            .unwrap_or_default();
        let applied = self.live().get(index).and_then(|entry| entry.process.as_ref()).map(|process| {
            let cpus = process.set_cpus(&name, mask, extra);
            process.set_priority(&name, priority) && cpus
        });
        // Writes the log, so not while `live` is held.
        if applied.is_some() {
            crate::process::warn_missing_cpus(&name, mask, extra, true);
        }
        self.toast(match applied {
            Some(true) => "CPU settings applied to the running server",
            Some(false) => "Some CPU settings couldn't be applied. The app log says why",
            None => "That server isn't running",
        });
    }

    /// Calls off every stop still counting down, and nothing else: a start being launched or a
    /// restart whose countdown is over shares the token, and must go ahead.
    pub fn cancel_countdowns(&self) {
        for entry in self.live().iter().filter(|entry| countdown_cancellable(entry)) {
            entry.cancel.store(true, Ordering::Relaxed);
        }
    }

    #[cfg(feature = "desktop")]
    pub(crate) fn start_empty_in_background(self: &Arc<Self>, index: usize, endpoint: String, revision: String) {
        let engine = self.clone();
        thread::spawn(move || match engine.start_empty_once(index, &endpoint, &revision) {
            Ok(_) => engine.end_auto_start_pause_as(&endpoint),
            Err(error) => _ = engine.fail(Some(index), &format!("Didn't start: {error}")),
        });
    }

    /// Starts off the UI thread, because preparing the files and firewall can take a while.
    pub fn start_in_background(self: &Arc<Self>, index: usize) {
        let engine = self.clone();
        // Read now, as a server removed before the worker runs would shift this one's place.
        let endpoint = self.server(index).map(|s| s.endpoint);
        thread::spawn(move || match engine.start_updated(index, endpoint.as_deref()) {
            Err(error) if error == START_WAITING => engine.toast_only_with(crate::notices::Tone::Info, error),
            Err(error) => _ = engine.fail(Some(index), &format!("Didn't start: {error}")),
            Ok(()) => {}
        });
    }

    // Only an automatic Start all that verified its build can be upgraded
    // while waiting. Other StartOnly entries include cancelled/failed downloads.
    pub(super) fn newer_prepared_release(&self, plan: &PlannedStart, server: &Server) -> bool {
        let prepared = self
            .live()
            .iter()
            .find(|entry| entry.start_retry == Some((plan.token, false)))
            .and_then(|entry| entry.start_batch.as_ref()?.prepared_build);
        let Some(build) = prepared else { return false };
        let folder = Path::new(&server.folder);
        let Ok((branch, _)) = steam::update_branch(folder, steam::BranchUpdate::Keep) else {
            return false;
        };
        self.cached_build_for(&branch)
            .and_then(|value| value.parse::<u64>().ok())
            .is_some_and(|latest| latest > build)
            && steam::installed_build(folder).and_then(|value| value.parse::<u64>().ok()) == Some(build)
    }

    /// Runs the start claimed as it left the queue, updating first when the user asked for that.
    pub(crate) fn run_queued_start(self: &Arc<Self>, mut plan: PlannedStart, server: &Server, force_update: Option<bool>) {
        let force_update = force_update.filter(|force| *force || !self.newer_prepared_release(&plan, server));
        plan.update = force_update.unwrap_or_else(|| {
            let wanted = self.config().update_on_start_all && server.auto_update;
            wanted && self.automatic_steam_allowed_with_cache(server)
        });
        let automatic = force_update.is_none() && plan.update;
        plan.unasked |= automatic;
        if !self.try_start(&mut plan) {
            if plan.waiting_for_turn && !plan.update {
                // The update and its ticket have finished. Keep the prepared
                // launch first in line, without a worker racing later starts.
                let prepared_build = if automatic && self.up_to_date_server(server) == Some(true) {
                    steam::installed_build(server.folder.as_ref()).and_then(|value| value.parse().ok())
                } else {
                    None
                };
                self.return_prepared_start(plan, prepared_build);
                return;
            }
            // On a thread of its own, so the queue goes on meanwhile.
            let engine = self.clone();
            thread::spawn(move || engine.keep_trying(plan));
        }
    }

    fn return_prepared_start(self: &Arc<Self>, plan: PlannedStart, prepared_build: Option<u64>) {
        let config = self.config();
        let mut live = self.live();
        // A cancellation or removal during the update must never resurrect
        // this start. A removal before it can shift the token's index.
        let Some(index) = live.iter().position(|entry| entry.start_retry == Some((plan.token, false))) else {
            return;
        };
        let entry = &mut live[index];
        entry.start_retry = None;
        if config.servers.get(index).is_none_or(|s| s.endpoint != plan.id) {
            return;
        }
        let mut queue = lock(&self.queue);
        if let Some(auth) = plan.auth {
            self.register_restart_auth(&plan.id, auth);
        }
        if let Some(member) = &mut entry.start_batch {
            member.requeue(plan.token);
            member.prepared_build = prepared_build.or(member.prepared_build);
        }
        queue.push_front(Queued::StartOnly(index));
    }

    #[cfg(test)]
    pub(crate) fn queued_start(self: &Arc<Self>, index: usize, endpoint: Option<String>, force_update: Option<bool>) {
        let Some(server) = self.server(index).filter(|s| endpoint.as_ref().is_none_or(|id| *id == s.endpoint)) else {
            return;
        };
        let mut plan = self.plan_start(index, &server.endpoint, None);
        plan.auth = self.take_restart_auth(&server.endpoint);
        self.run_queued_start(plan, &server, force_update);
    }

    #[cfg(test)]
    pub(super) fn cancel_start_retries(&self) {
        self.live().iter_mut().for_each(Live::cancel_start_retry);
    }

    /// Every server that is currently running, starting or stopping, including servers left out of
    /// multi-server commands, as stopping all to exit waits for every active server.
    pub(crate) fn active_servers(&self) -> Vec<(usize, String)> {
        let config = self.config();
        let live = self.live();
        live.iter()
            .enumerate()
            .filter(|(_, entry)| matches!(entry.state, State::Running | State::Starting | State::Stopping))
            .map(|(index, _)| {
                let name = config.servers.get(index).map_or_else(String::new, |server| server.name.clone());
                (index, name)
            })
            .collect()
    }

    /// Cancels all pending queues, restarts and starts, then stops every active server (including
    /// those marked `skip_multi`) with `After::Nothing`. When `countdown` or `reason` is `None`,
    /// the saved Stop options in config decide.
    pub(crate) fn stop_all_for_exit(self: &Arc<Self>, countdown: Option<u32>, reason: Option<&str>) -> Vec<(usize, String)> {
        let (minutes, reason) = {
            let config = self.config();
            let minutes = countdown.unwrap_or_else(|| if config.stop_countdown { config.stop_minutes } else { 0 });
            let reason = reason.map(str::to_string).unwrap_or_else(|| config.shutdown_reason.clone());
            (minutes, reason)
        };
        // Nothing lined up may start again while the host waits to exit.
        self.cancel_all_starts();
        let targets = self.active_servers();
        for &(index, _) in &targets {
            if let Some(explicit) = countdown {
                self.stop_checked_at(
                    index,
                    None,
                    ((explicit > 0).then_some(explicit), None),
                    &reason,
                    After::Nothing,
                    |_, _| true,
                );
            } else {
                self.stop(index, minutes, &reason, After::Nothing);
            }
        }
        targets
    }

    /// As `cancel_queue`, and nothing starts once its update is done either, as the app is closing.
    pub fn cancel_all_starts(&self) {
        self.cancel_queue();
        self.clear_all_restart_auths();
        lock(&self.update_line).waiting.clear();
        self.live().iter_mut().for_each(|entry| {
            entry.start_retry = None;
            entry.bulk_restart = None;
        });
    }

    pub fn cancel_queue(&self) {
        self.remove_queued(None);
    }

    /// Drops waiting updates or waiting starts. Running work carries on.
    pub fn cancel_queued(&self, updates: bool) {
        self.remove_queued(Some(updates));
    }

    fn remove_queued(&self, updates: Option<bool>) {
        {
            let config = self.config();
            let mut live = self.live();
            let mut queue = lock(&self.queue);
            if updates != Some(true) {
                for entry in live.iter_mut().filter(|entry| entry.start_retry.is_some()) {
                    entry.cancel_start_retry();
                    if entry.start_retry.is_none() {
                        entry.start_is_independent = false;
                    }
                }
            }
            let mut clear = |index: usize| {
                if let Some(server) = config.servers.get(index) {
                    self.clear_restart_auth(&server.endpoint);
                }
                if let Some(entry) = live.get_mut(index) {
                    entry.start_is_independent = false;
                    entry.start_batch = None;
                }
            };
            queue.retain(|job| {
                let remove = match updates {
                    Some(true) => matches!(job, Queued::Update(..) | Queued::UpdateStart(..)),
                    Some(false) => matches!(job, Queued::Start(_) | Queued::UpdateStart(..) | Queued::StartOnly(_)),
                    None => true,
                };
                if remove && job.starts_server() {
                    clear(job.index());
                }
                !remove
            });
            if updates.is_none() {
                lock(&self.update_line).waiting.clear();
                for index in lock(&self.pending_restarts).drain(..) {
                    clear(index);
                }
                for (entry, server) in live.iter_mut().zip(&config.servers) {
                    if entry.bulk_restart.take().is_some() {
                        entry.restart_blocked = false;
                        self.clear_restart_auth(&server.endpoint);
                    }
                }
                lock(&self.turn_stops).clear();
            }
        }
        self.drop_orphan_waiters();
    }

    /// Drops group restarts, including servers that are still stopping. They simply stay stopped.
    pub fn cancel_restarts(&self) {
        lock(&self.turn_stops).clear();
        {
            // Only forget authorizations for work being cancelled. An independent queued
            // start still needs its operator permissions checked when its turn comes.
            let config = self.config();
            let mut live = self.live();
            let mut queue = lock(&self.queue);
            let mut pending = lock(&self.pending_restarts);
            lock(&self.update_line).waiting.clear();
            let clear = |index: usize| {
                if let Some(server) = config.servers.get(index) {
                    self.clear_restart_auth(&server.endpoint);
                }
            };
            for index in pending.drain(..) {
                clear(index);
            }
            for (index, entry) in live.iter_mut().enumerate() {
                if entry.bulk_restart.take().is_some() {
                    clear(index);
                }
            }
            let mut tickets = Vec::new();
            queue.retain(|queued| match queued {
                Queued::StartOnly(index) if live.get(*index).is_some_and(|entry| entry.start_is_independent) => true,
                Queued::Restart(index) | Queued::StartOnly(index) => {
                    clear(*index);
                    false
                }
                Queued::UpdateStart(index, _) if live.get(*index).is_some_and(|entry| entry.start_is_independent) => true,
                Queued::UpdateStart(index, ticket) => {
                    clear(*index);
                    tickets.push(*ticket);
                    false
                }
                _ => true,
            });
            // Told while the line is still held, so nobody sees it without their entry before they hear.
            self.call_off_tickets(tickets);
            for entry in live.iter_mut().filter(|entry| !entry.start_is_independent) {
                entry.cancel_start_retry();
            }
        }
        self.drop_orphan_waiters();
    }

    /// What this server is waiting in line to do, in words that follow "to".
    pub fn waiting_for(&self, index: usize) -> Option<&'static str> {
        let queued = lock(&self.queue).iter().find(|queued| queued.index() == index).map(Queued::action);
        let turn = || self.live().get(index).is_some_and(|entry| entry.bulk_restart.is_some());
        let retrying = || self.live().get(index).is_some_and(Live::start_waits);
        // Let go before `live` is taken, as a stop takes the two the other way round.
        let pending = lock(&self.pending_restarts).contains(&index);
        queued
            .or_else(|| (pending || turn()).then_some("restart"))
            .or_else(|| retrying().then_some("start"))
    }

    /// Takes one server out of the line. Others keep their place. A countdown is called off too, or
    /// the server would still stop, with nothing left to bring it back.
    pub fn cancel_waiting(&self, index: usize) {
        {
            let config = self.config();
            let Some(server) = config.servers.get(index) else { return };
            self.remove_waiting(index, &server.endpoint);
        }
        self.drop_orphan_waiters();
    }

    /// The caller holds config so removal cannot shift the index. Retire the queue entry or
    /// its claimed token before dropping authorization, in the same lock order as dequeue.
    fn remove_waiting(&self, index: usize, endpoint: &str) {
        let mut live = self.live();
        let Some(entry) = live.get_mut(index) else { return };
        let mut queue = lock(&self.queue);
        let mut pending = lock(&self.pending_restarts);
        let before = (queue.len(), pending.len());
        queue.retain(|queued| queued.index() != index);
        if queue.len() != before.0 && entry.state != State::Starting {
            entry.start_batch = None;
        }
        pending.retain(|waiting| *waiting != index);
        lock(&self.update_line).waiting.retain(|(_, id, _)| id != endpoint);
        let turn = entry.bulk_restart.take().is_some();
        entry.cancel_start_retry();
        if entry.start_retry.is_none() {
            entry.start_is_independent = false;
        }
        let counting = countdown_cancellable(entry);
        if counting {
            stop::call_off_countdown(&live, &live[index]);
        }
        if turn || counting || before != (queue.len(), pending.len()) {
            self.clear_restart_auth(endpoint);
        }
    }

    pub fn queued(&self) -> usize {
        let retrying = self.live().iter().filter(|entry| entry.start_waits()).count();
        lock(&self.queue).len() + retrying
    }

    #[cfg(test)]
    pub(crate) fn hold_folder_check_for_test(self: &Arc<Self>) -> FolderCheckHold {
        self.folder_jobs.fetch_add(1, Ordering::AcqRel);
        FolderCheckHold(self.clone())
    }
}

#[cfg(test)]
pub(crate) struct FolderCheckHold(Arc<Engine>);

#[cfg(test)]
impl Drop for FolderCheckHold {
    fn drop(&mut self) {
        self.0.folder_jobs.fetch_sub(1, Ordering::AcqRel);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{Config, Server};

    #[test]
    fn a_blocked_line_explains_the_wait_and_retires_without_stopping_maps() {
        let engine = Engine::new(
            Config {
                servers: vec![Server {
                    endpoint: "wait".into(),
                    ..Server::default()
                }],
                no_save: true,
                ..Config::default()
            },
            false,
        );
        let waiting = [(0, "wait".to_owned(), TurnPlan::Update(5))];
        engine.live()[0].state = State::Running;
        engine.queue_busy.store(true, Ordering::Relaxed);
        lock(&engine.pending_restarts).push(0);
        lock(&engine.update_line).waiting.extend(waiting.clone());
        assert!(engine.start_wait_reason().unwrap().contains("queued starts"));
        let mut since = HashMap::new();
        let now = Instant::now();
        assert!(!engine.expire_stalled_turns(&waiting, &mut since, now));
        let later = [waiting[0].clone(), (1, "new".to_owned(), TurnPlan::Update(5))];
        assert!(engine.expire_stalled_turns(&later, &mut since, now + crate::supervise::RESTART_WAIT));
        assert_eq!(since["new"], now + crate::supervise::RESTART_WAIT);
        assert_eq!(engine.state_of(0), Some(State::Running));
        assert!(engine.start_wait_reason().is_none());
        assert!(lock(&engine.pending_restarts).is_empty());
        assert!(lock(&engine.toasts).iter().any(|toast| toast.text.contains("four hours")));
    }

    /// One server on each installation, all on build 4. The first of them is to be updated before the others.
    fn one_first(name: &str, ids: &[&str]) -> (crate::paths::TestDir, Arc<Engine>) {
        let root = crate::paths::TestDir::new(name);
        let servers = ids.iter().map(|id| {
            let server = Server {
                endpoint: (*id).into(),
                name: (*id).into(),
                folder: root.join(id).display().to_string(),
                ..Server::default()
            };
            fs::create_dir_all(server.program().parent().unwrap()).unwrap();
            fs::write(server.program(), "x").unwrap();
            fs::create_dir_all(root.join(id).join("steamapps")).unwrap();
            installed(&root, id, 4);
            server
        });
        let servers = servers.collect();
        let engine = Engine::new(
            Config {
                servers,
                no_save: true,
                shared_cache: false,
                ..Config::default()
            },
            false,
        );
        lock(&engine.update_line).first = Some(FirstInstall::default());
        (root, engine)
    }

    fn installed(root: &Path, id: &str, build: u32) {
        let manifest = root.join(id).join("steamapps/appmanifest_2430930.acf");
        fs::write(manifest, format!("\"buildid\"\t\t\"{build}\"\n")).unwrap();
    }

    fn member(index: usize, id: &str) -> TurnMember {
        (index, id.to_owned(), TurnPlan::Update(0))
    }

    #[test]
    fn the_first_installation_counts_once_its_log_says_ready() {
        let (_root, engine) = one_first("first-ready", &["a", "b"]);
        lock(&engine.update_line).waiting.push_back(member(1, "b"));
        let begun = [(0, "a".to_owned())];
        let runs = HashMap::from([("a".to_owned(), 0)]);
        engine.live()[0].state = State::Running;
        assert_eq!(engine.first_came_up(&begun, &runs), Some(Ok(())), "its countdown was called off");
        engine.live()[0].run_generation = 1;
        let waiting = {
            let (engine, begun, runs) = (engine.clone(), begun.clone(), runs.clone());
            thread::spawn(move || engine.first_came_up(&begun, &runs))
        };
        thread::sleep(Duration::from_millis(400));
        assert!(!waiting.is_finished(), "a running game alone is no proof");
        assert_eq!(engine.start_wait_reason().as_deref(), Some("Waiting for a to come up"));
        engine.live()[0].event_counts[crate::logwatch::Event::Ready.slot()] = 1;
        assert_eq!(waiting.join().unwrap(), Some(Ok(())));

        engine.live()[0].event_counts = Default::default();
        assert_eq!(engine.first_came_up(&begun, &runs), Some(Err(0)), "out of time without a word");
        lock(&engine.update_line).waiting.clear();
        assert_eq!(engine.first_came_up(&begun, &runs), None, "Cancel all waiting ends the wait");
    }

    #[test]
    fn a_first_installation_that_stays_down_or_keeps_crashing_did_not_come_up() {
        let (_root, engine) = one_first("first-down", &["a", "b"]);
        lock(&engine.update_line).waiting.push_back(member(1, "b"));
        let begun = [(0, "a".to_owned())];
        let runs = HashMap::from([("a".to_owned(), 0)]);
        super::super::tests::TURN_IDLE.set(Some(Duration::from_millis(300)));
        assert_eq!(
            engine.first_came_up(&begun, &runs),
            Some(Err(0)),
            "stopped with nothing to start it"
        );
        super::super::tests::TURN_IDLE.set(None);
        let crashing = {
            let (engine, begun) = (engine.clone(), begun.clone());
            engine.live()[0].state = State::Starting;
            engine.live()[0].run_generation = 1;
            thread::spawn(move || engine.first_came_up(&begun, &runs))
        };
        thread::sleep(Duration::from_millis(300));
        engine.live()[0].run_generation += FIRST_RUNS;
        assert!(
            super::super::tests::within(Duration::from_secs(1), || crashing.is_finished()),
            "it isn't given all its time"
        );
        assert_eq!(crashing.join().unwrap(), Some(Err(0)));
    }

    #[test]
    fn a_first_installation_its_owner_stopped_is_not_one_that_did_not_come_up() {
        let (_root, engine) = one_first("first-stopped", &["a", "b"]);
        lock(&engine.update_line).waiting.push_back(member(1, "b"));
        let begun = [(0, "a".to_owned())];
        let runs = HashMap::from([("a".to_owned(), 0)]);
        let down = |change: &dyn Fn(&mut Live)| {
            {
                let mut live = engine.live();
                live[0].run_generation += 1;
                live[0].state = State::Stopped;
                live[0].cancel = Arc::default();
                live[0].stop_after = None;
                change(&mut live[0]);
            }
            super::super::tests::TURN_IDLE.set(Some(Duration::from_millis(300)));
            let came_up = engine.first_came_up(&begun, &runs);
            super::super::tests::TURN_IDLE.set(None);
            came_up
        };
        assert_eq!(down(&|entry| entry.cancel.store(true, Ordering::Relaxed)), None, "a force stop");
        let now = |entry: &mut Live| (entry.run_generation, entry.stop_after) = (0, Some(After::Nothing));
        assert_eq!(down(&now), None, "a stop for now during the countdown of its turn");
        // A new build that quits by itself says so in its log, just as a stop asked for elsewhere does.
        assert_eq!(down(&|entry| entry.exit_asked = true), Some(Err(0)));
    }

    #[test]
    fn when_the_first_installation_stays_down_the_others_keep_their_build() {
        let (root, engine) = one_first("first-stops", &["a", "b", "stopped", "other"]);
        engine.live()[1].state = State::Running;
        {
            let mut line = lock(&engine.update_line);
            line.waiting.push_back(member(1, "b"));
            line.first = Some(FirstInstall {
                stopped: vec!["stopped".into()],
                trying: None,
            });
        }
        lock(&engine.queue).extend([Queued::Update(2, false), Queued::Update(3, false)]);
        installed(&root, "a", 5);
        engine.stop_after_first(0);
        assert!(lock(&engine.update_line).waiting.is_empty());
        assert!(!engine.held_for_first("stopped"));
        assert!(
            matches!(lock(&engine.queue).make_contiguous(), [Queued::Update(3, false)]),
            "an update from elsewhere goes ahead"
        );
        assert_eq!(engine.state_of(1), Some(State::Running), "nobody was sent off");
        assert_eq!(engine.live()[0].line_stopped.map(|(_, others)| others), Some(2));
        assert!(lock(&engine.notices)
            .list()
            .iter()
            .any(|n| n.text.contains("Update all stopped, and 2 other servers keep the old version")));
        // Automatic updates stay off that build, and Start uses the old one, while the first server is down.
        assert!(engine.waits_for_first(1, Some("5")));
        {
            let config = engine.config();
            let live = engine.live();
            assert!(live[1].update_waits(&config.servers[1]) && live[2].update_waits(&config.servers[2]));
            assert!(!live[3].update_waits(&config.servers[3]));
        }
        assert!(!engine.waits_for_first(2, Some("6")), "a newer build is another matter");
        engine.live()[1].state = State::Stopped;
        come_up(&engine, 0);
        assert!(!engine.waits_for_first(1, Some("5")), "it came up after all");
        let config = engine.config();
        assert!(!engine.live()[1].update_waits(&config.servers[1]));
    }

    /// A new run of the server, whose log says it is ready for players.
    fn come_up(engine: &Arc<Engine>, index: usize) {
        let server = engine.server(index).unwrap();
        fs::create_dir_all(server.logs_dir()).unwrap();
        let mut log = fs::OpenOptions::new().create(true).append(true).open(server.log_file()).unwrap();
        writeln!(log, "Server has completed startup and is now advertising for join.").unwrap();
        {
            let mut live = engine.live();
            live[index].state = State::Starting;
            live[index].run_generation += 1;
            live[index].event_counts = Default::default();
        }
        engine.tail_log(index, &server);
        assert_eq!(engine.state_of(index), Some(State::Running));
    }

    /// Update all stopped at "a", which didn't come up on build 5, while the running "b" had its turn to come.
    fn failed_on_a(name: &str, ids: &[&str]) -> (crate::paths::TestDir, Arc<Engine>) {
        let (root, engine) = one_first(name, ids);
        engine.use_test_settings_target(&root.join("settings.json"));
        {
            let mut config = engine.config();
            config.no_save = false;
            config.servers.iter_mut().for_each(|server| server.auto_update = true);
        }
        engine.live()[1].state = State::Running;
        lock(&engine.update_line).waiting.push_back(member(1, "b"));
        installed(&root, "a", 5);
        engine.stop_after_first(0);
        engine.live()[1].state = State::Stopped;
        engine.live()[1].update_available = true;
        (root, engine)
    }

    /// What an app opened now makes of the settings on disk.
    fn opened_again(root: &Path) -> Arc<Engine> {
        let engine = Engine::new(Config::read_for_test(&root.join("settings.json")), false);
        engine.use_test_settings_target(&root.join("settings.json"));
        engine.live()[1].update_available = true;
        engine
    }

    /// Whether every way an update nobody asked for could go in leaves "b" alone while Steam has `latest`.
    fn stays_off(engine: &Engine, latest: &str) -> bool {
        let server = engine.server(1).unwrap();
        let checked = engine.waits_for_first(1, Some(latest));
        let start = !engine.live()[1].update_due(&server);
        let scheduled = !engine.automatic_steam_allowed_with_cache(&server);
        assert_eq!(
            (start, scheduled),
            (checked, checked),
            "a start, a scheduled restart and a check agree"
        );
        checked
    }

    #[test]
    fn a_failed_build_stays_off_the_others_after_the_hub_is_opened_again() {
        let (root, engine) = failed_on_a("first-reopened", &["a", "b"]);
        assert!(stays_off(&engine, "5"));
        let engine = opened_again(&root);
        assert!(stays_off(&engine, "5"), "opened again");
        let left = engine.live()[1].first_wait.as_ref().unwrap().until - Instant::now();
        assert!(left <= FIRST_WAIT && left > FIRST_WAIT - Duration::from_secs(60), "{left:?}");
        come_up(&engine, 0);
        assert!(!stays_off(&engine, "5"), "it came up on that build after all");
        assert!(!stays_off(&opened_again(&root), "5"), "and that is remembered too");
    }

    #[test]
    fn a_failed_build_stays_off_the_others_while_the_first_runs_the_old_one() {
        let (root, engine) = failed_on_a("first-rolled-back", &["a", "b"]);
        // Steam's record goes on naming the build a rollback replaced.
        engine.config().servers[0].rollback_manifest = "7447462376583112233".into();
        come_up(&engine, 0);
        assert!(stays_off(&engine, "5"), "rolled back and started");
        engine.save();
        let engine = opened_again(&root);
        engine.live()[0].state = State::Running;
        engine.live()[0].roster_at = Some(Instant::now());
        assert!(stays_off(&engine, "5"), "and found running by the next one");
        // The next try stops at its safety backup, or puts a build from before the failed one there.
        engine.config().servers[0].rollback_manifest.clear();
        installed(&root, "a", 4);
        come_up(&engine, 0);
        assert!(stays_off(&engine, "5"));
        installed(&root, "a", 6);
        come_up(&engine, 0);
        assert!(
            engine.live()[1].first_wait.is_none(),
            "over as soon as its log says so, without a check"
        );
        assert!(!stays_off(&engine, "5"));
    }

    #[test]
    fn staying_off_a_failed_build_always_ends() {
        let held = |name: &str| failed_on_a(name, &["a", "b"]);
        let (_root, engine) = held("first-ends-newer");
        assert!(stays_off(&engine, "4"), "an answer from before the build came out");
        assert!(!stays_off(&engine, "6"), "a newer build is out");

        let (_root, engine) = held("first-ends-time");
        engine.live()[1].first_wait.as_mut().unwrap().until = Instant::now();
        assert!(!stays_off(&engine, "5"), "a day has passed");
        assert!(engine.config().held_builds.is_empty());

        let (_root, engine) = held("first-ends-gone");
        engine.remove_server(0).unwrap();
        assert!(!engine.waits_for_first(0, Some("5")), "the first one was removed");

        // The Hub missed its log, but its console answers.
        let (_root, engine) = held("first-ends-console");
        engine.live()[0].state = State::Running;
        assert!(stays_off(&engine, "5"), "a running game alone is no proof");
        engine.live()[0].roster_at = Some(Instant::now());
        assert!(!stays_off(&engine, "5"));

        // Nobody knows which build failed.
        let (root, engine) = one_first("first-ends-unknown", &["a", "b"]);
        lock(&engine.update_line).waiting.push_back(member(1, "b"));
        fs::remove_file(root.join("a/steamapps/appmanifest_2430930.acf")).unwrap();
        engine.stop_after_first(0);
        assert!(engine.waits_for_first(1, Some("9")));
        come_up(&engine, 0);
        assert!(!engine.waits_for_first(1, Some("9")));
    }

    #[test]
    fn a_corrected_clock_neither_ends_nor_prolongs_staying_off_a_failed_build() {
        let (root, engine) = failed_on_a("first-clock", &["a", "b"]);
        let hour = Duration::from_secs(60 * 60);
        let day = FIRST_WAIT.as_secs() as i64;
        let opened = |ago: i64| {
            engine.config().held_builds.get_mut("b").unwrap().at = Local::now().timestamp() - ago;
            engine.save();
            let again = opened_again(&root);
            let wait = again.live()[1].first_wait.clone();
            (again, wait.map(|wait| wait.until - Instant::now()))
        };
        let (_, left) = opened(23 * 60 * 60);
        assert!(left.is_some_and(|left| left <= hour), "{left:?}");
        assert!(opened(day).1.is_none());
        // Moved back by a year since: a day from now at the most, and not a day from each time the app is opened.
        let (again, left) = opened(-365 * day);
        assert!(left.is_some_and(|left| left <= FIRST_WAIT), "{left:?}");
        assert!(again.config().held_builds["b"].at <= Local::now().timestamp());
        assert!(opened(i64::MAX / 2).1.is_none() && opened(-i64::MAX / 2).1.is_some());
    }

    #[test]
    fn a_failed_build_stays_off_every_server_on_the_files_of_the_others() {
        let (root, engine) = one_first("first-shared", &["a", "b", "beta", "elsewhere", "twin"]);
        engine.config().servers[4].folder = root.join("b").display().to_string();
        let beta = root.join("beta/steamapps/appmanifest_2430930.acf");
        fs::write(
            beta,
            "\"AppState\"\n{\n\"buildid\"\t\"4\"\n\"UserConfig\"\n{\n\"BetaKey\"\t\"test\"\n}\n}\n",
        )
        .unwrap();
        lock(&engine.update_line).waiting.extend([member(1, "b"), member(2, "beta")]);
        installed(&root, "a", 5);
        engine.stop_after_first(0);
        let held: Vec<_> = engine.live().iter().map(|entry| entry.first_wait.is_some()).collect();
        assert_eq!(
            held,
            [false, true, false, false, true],
            "another Steam branch never gets that build"
        );
    }

    #[test]
    fn a_steam_record_that_cannot_be_read_keeps_nobody_from_being_held() {
        for unread in ["a", "b"] {
            let (root, engine) = one_first("first-unread", &["a", "b"]);
            for id in ["a", "b"] {
                let path = root.join(id).join("steamapps/appmanifest_2430930.acf");
                fs::remove_file(&path).unwrap();
                if id != unread {
                    let record = "\"AppState\"\n{\n\"buildid\"\t\"5\"\n\"UserConfig\"\n{\n\"BetaKey\"\t\"test\"\n}\n}\n";
                    fs::write(&path, record).unwrap();
                }
            }
            lock(&engine.update_line).waiting.push_back(member(1, "b"));
            engine.stop_after_first(0);
            assert!(engine.live()[1].first_wait.is_some(), "the record of {unread} is gone");
        }
    }

    #[test]
    fn update_all_holds_the_others_only_when_there_are_others() {
        let (_root, engine) = one_first("first-others", &["a", "b"]);
        let mut key = |folder: &str| folder.to_owned();
        let folder = |i: usize| engine.server(i).unwrap().folder;
        let waiting = [member(0, "a")];
        assert!(!engine.goes_first(&waiting, &[folder(0)], &folder(0), &mut key));
        assert!(
            lock(&engine.update_line).first.is_none(),
            "one installation has nothing to wait for it"
        );
        lock(&engine.update_line).first = Some(FirstInstall {
            stopped: vec!["b".into()],
            trying: None,
        });
        assert!(engine.goes_first(&waiting, &[folder(0)], &folder(0), &mut key));
        lock(&engine.update_line).first = Some(FirstInstall::default());
        let both = [member(0, "a"), member(1, "b")];
        assert!(engine.goes_first(&both, &[folder(0), folder(1)], &folder(0), &mut key));
        // A held update stays in line however long it takes, and a press for it later doesn't pass it.
        lock(&engine.update_line).first.as_mut().unwrap().stopped = vec!["b".into()];
        lock(&engine.queue).push_back(Queued::Update(1, false));
        engine.pump_queue();
        assert_eq!(engine.queued(), 1);
        assert_eq!(engine.state_of(1), Some(State::Stopped));
    }

    #[test]
    fn update_all_offers_one_installation_first_only_with_several() {
        let (_root, engine) = one_first("first-offer", &["a", "b"]);
        assert!(engine.updates_several_installs(None));
        let shared = engine.server(0).unwrap().folder;
        engine.config().servers[1].folder = shared;
        assert!(!engine.updates_several_installs(None));
    }

    #[test]
    fn panicking_worker_releases_only_turns_still_in_line() {
        let engine = Engine::new(Config::default(), false);
        let auth = RestartAuth::new("operator", "job", vec!["operate"], || Ok(()), None);
        engine.register_restart_auth("waiting", auth.clone());
        engine.register_restart_auth("returning", auth);
        lock(&engine.pending_restarts).extend([0, 1]);
        {
            let mut line = lock(&engine.update_line);
            line.working = true;
            line.waiting.push_back((0, "waiting".into(), TurnPlan::Update(5)));
        }
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _worker = LineWorker(&engine);
            panic!("simulate worker interruption");
        }));
        assert!(result.is_err());
        assert!(!lock(&engine.update_line).working);
        assert!(lock(&engine.update_line).waiting.is_empty());
        assert_eq!(*lock(&engine.pending_restarts), [1]);
        assert!(engine.peek_restart_auth("waiting").is_none());
        assert!(engine.take_restart_auth("returning").is_some());
    }

    #[test]
    fn restart_all_preserves_waiting_starts_but_stop_all_cancels_them() {
        let engine = Engine::new(
            Config {
                servers: vec![Server::default(), Server::default()],
                no_save: true,
                ..Config::default()
            },
            false,
        );
        lock(&engine.queue).extend([Queued::Start(0), Queued::UpdateStart(1, 0)]);
        engine.restart_all(None, false);
        assert!(matches!(
            lock(&engine.queue).make_contiguous(),
            [Queued::Start(0), Queued::UpdateStart(1, 0)]
        ));
        engine.stop_all(None, 0, "", After::Nothing);
        assert!(lock(&engine.queue).is_empty());
    }

    #[test]
    fn changing_player_order_and_group_size_cannot_reset_steam_backoff() {
        let a = (0, "a".to_string(), TurnPlan::Update(5));
        let b = (1, "b".to_string(), TurnPlan::Update(5));
        let mut retries = DownloadRetries::default();
        let mut now = Instant::now();
        let mut group = vec![a.clone(), b.clone()];
        for seconds in [2, 4, 8, 16] {
            assert!(retries.failed(&group, now).is_empty());
            group.reverse();
            assert!(retries.waiting(&group, now));
            assert!(retries.waiting(std::slice::from_ref(&a), now));
            now += Duration::from_secs(seconds);
            assert!(!retries.waiting(&group, now));
        }
        let fresh = (2, "fresh".to_string(), TurnPlan::Update(5));
        assert!(!retries.waiting(std::slice::from_ref(&fresh), now));
        assert_eq!(retries.failed(&[a.clone(), fresh], now), vec![a]);
    }

    #[test]
    fn rolling_updates_prefer_fresh_empty_installations_and_keep_siblings_together() {
        let waiting: Vec<_> = (0..5).map(|i| (i, i.to_string(), TurnPlan::Update(5))).collect();
        let folders = ["shared", "unknown", "shared", "empty", "quiet"].map(String::from);
        let mut live = (0..5)
            .map(|_| Live {
                state: State::Running,
                roster_at: Some(Instant::now()),
                ..Live::default()
            })
            .collect::<Vec<_>>();
        let player = Player {
            name: "guest".into(),
            id: "1".into(),
            profile: String::new(),
        };
        live[2].players = vec![player.clone(), player.clone()];
        live[4].players.push(player.clone());
        live[1].roster_at = Some(Instant::now() - Duration::from_secs(120));
        assert_eq!(next_install(&waiting, &folders, &live), 3);
        live[3].roster_partial = true;
        assert_eq!(next_install(&waiting, &folders, &live), 1);
        live[1].players = vec![player.clone(), player.clone()];
        live[3].players = vec![player.clone(), player];
        assert_eq!(next_install(&waiting, &folders, &live), 4);
        live[2].players.clear();
        assert_eq!(next_install(&waiting, &folders, &live), 0);
        live[3].players.clear();
        live[3].last_load = Some(Duration::from_secs(900));
        assert_eq!(
            next_install(&waiting, &folders, &live),
            0,
            "uncertain occupancy still comes after confirmed empty"
        );
        live[3].roster_partial = false;
        assert_eq!(next_install(&waiting, &folders, &live), 3, "start the slower empty map first");
    }

    #[test]
    fn startup_prepared_restarts_remain_cancellable_without_losing_manual_starts() {
        let engine = Engine::new(
            Config {
                servers: ["a", "b"]
                    .map(|id| Server {
                        endpoint: id.into(),
                        ..Server::default()
                    })
                    .to_vec(),
                no_save: true,
                ..Config::default()
            },
            false,
        );
        let manual = engine.plan_start(0, "a", None);
        engine.return_prepared_start(manual, None);
        for cancel_one in [true, false] {
            let planned = engine.plan_start(1, "b", None);
            engine.live()[1].start_is_independent = false;
            engine.return_prepared_start(planned, None);
            if cancel_one {
                assert!(engine.cancel_countdown_or_restart("b"));
            } else {
                engine.cancel_restarts();
            }
            assert_eq!(engine.queued(), 1);
            assert_eq!(engine.waiting_for(0), Some("start"));
        }
        let cancelled = engine.plan_start(1, "b", None);
        engine.cancel_waiting(1);
        engine.return_prepared_start(cancelled, None);
        assert_eq!(engine.queued(), 1);
    }

    #[test]
    fn startup_overlap_for_update_all_respects_pressure_and_explicit_serial_modes() {
        let engine = Engine::new(
            Config {
                servers: vec![Server::default()],
                no_save: true,
                ..Config::default()
            },
            false,
        );
        {
            let mut live = engine.live();
            live[0].state = State::Starting;
            live[0].started = Some(Instant::now() - Duration::from_secs(15));
        }
        for (available, allowed) in [(u64::MAX, false), (8 << 30, false), (64 << 30, true)] {
            engine.start_available.store(available, Ordering::Relaxed);
            assert_eq!(engine.can_begin_update_turn(), allowed);
        }
        engine.config().one_restart_at_a_time = true;
        assert!(!engine.can_begin_update_turn());
        engine.config().one_restart_at_a_time = false;
        engine.config().max_parallel_starts = 1;
        assert!(!engine.can_begin_update_turn());
        engine.config().max_parallel_starts = 3;
        engine.config().one_start_at_a_time = false;
        assert!(!engine.can_begin_update_turn());
        engine.live()[0].state = State::Running;
        assert!(engine.can_begin_update_turn());
    }

    #[test]
    fn empty_maintenance_can_refill_beyond_three_only_with_current_rosters_and_spare_capacity() {
        let engine = Engine::new(
            Config {
                servers: vec![Server::default(); 5],
                no_save: true,
                ..Config::default()
            },
            false,
        );
        engine.start_available.store(192 << 30, Ordering::Relaxed);
        engine.start_cpu_limit.store(12, Ordering::Relaxed);
        for (i, entry) in engine.live().iter_mut().enumerate() {
            entry.state = if i < 3 { State::Starting } else { State::Running };
            entry.started = Some(Instant::now() - Duration::from_secs(30));
            entry.roster_at = Some(Instant::now());
        }
        assert!(!engine.can_begin_update_turn());
        engine.config().skip_countdown_if_empty = true;
        assert!(engine.can_begin_update_turn());
        engine.live()[4].roster_partial = true;
        assert!(!engine.can_begin_update_turn());
        engine.live()[4].roster_partial = false;
        engine.live()[3].players.push(Player {
            name: "guest".into(),
            id: "1".into(),
            profile: String::new(),
        });
        assert!(!engine.can_begin_update_turn());
        engine.live()[3].players.clear();
        engine.start_cpu_limit.store(3, Ordering::Relaxed);
        assert!(!engine.can_begin_update_turn());
        engine.start_cpu_limit.store(12, Ordering::Relaxed);
        engine.start_available.store(8 << 30, Ordering::Relaxed);
        assert!(!engine.can_begin_update_turn());
    }

    #[test]
    fn merging_waiting_desktop_requests_preserves_the_restart_warning_in_both_orders() {
        let engine = Engine::new(
            Config {
                servers: vec![Server {
                    endpoint: "a".into(),
                    ..Server::default()
                }],
                no_save: true,
                ..Config::default()
            },
            false,
        );
        engine.live()[0].state = State::Running;
        let targets = [(0, "a".to_owned())];
        lock(&engine.update_line).working = true;
        for update_first in [true, false] {
            let restart = || engine.queue_rolling_restarts(&targets, false, Some(7), "maintenance", None);
            let update = || engine.queue_update_line_host(&targets, 5, None, None);
            if update_first {
                assert_eq!(update(), ["a"]);
                assert_eq!(restart(), ["a"]);
            } else {
                assert_eq!(restart(), ["a"]);
                assert_eq!(update(), ["a"]);
            }
            assert!(update().is_empty());
            let auth = RestartAuth::new("operator", "other", vec!["operate"], || Ok(()), None);
            assert!(engine
                .queue_rolling_restarts(&targets, false, Some(1), "other", Some(auth))
                .is_empty());
            assert_eq!(
                lock(&engine.update_line).waiting[0].2,
                TurnPlan::Restart {
                    update: true,
                    countdown: Some(7),
                    reason: "maintenance".into()
                }
            );
            assert!(engine.peek_restart_auth("a").is_none());
            engine.cancel_waiting(0);
        }
    }

    #[test]
    fn shared_install_stays_online_when_a_sibling_is_excluded_or_loses_permission() {
        let folder = crate::paths::TestDir::new("rolling-shared-auth");
        let engine = Engine::new(
            Config {
                servers: ["a", "b"]
                    .map(|id| Server {
                        endpoint: id.into(),
                        name: format!("Map {id}"),
                        folder: folder.to_string_lossy().into_owned(),
                        ..Server::default()
                    })
                    .to_vec(),
                no_save: true,
                ..Config::default()
            },
            false,
        );
        for entry in engine.live().iter_mut() {
            entry.state = State::Running;
        }
        let turn = ["a", "b"].map(|id| {
            (
                usize::from(id == "b"),
                id.to_owned(),
                TurnPlan::Restart {
                    countdown: Some(5),
                    reason: "maintenance".into(),
                    update: true,
                },
            )
        });
        lock(&engine.pending_restarts).push(0);
        assert!(engine.begin_turn(&turn[..1]).is_empty());
        assert!(lock(&engine.toasts).iter().any(|toast| toast.text.contains("Map b")));
        assert!(lock(&engine.pending_restarts).is_empty());
        lock(&engine.pending_restarts).extend([0, 1]);
        engine.register_restart_auth(
            "b",
            RestartAuth::new("operator", "revoked", vec!["operate"], || Err("revoked".into()), None),
        );
        assert!(engine.begin_turn(&turn).is_empty());
        assert!(engine.live().iter().all(|entry| entry.state == State::Running));
        assert!(lock(&engine.pending_restarts).is_empty());
        assert!(lock(&engine.turn_stops).is_empty());
        assert!(engine.peek_restart_auth("b").is_none());
    }

    #[test]
    fn download_failure_retires_the_serial_restart_grant() {
        let engine = Engine::new(
            Config {
                servers: vec![Server {
                    endpoint: "a".into(),
                    ..Server::default()
                }],
                no_save: true,
                ..Config::default()
            },
            false,
        );
        engine.live()[0].state = State::Running;
        let auth = RestartAuth::new("operator", "cancelled", vec!["operate"], || Ok(()), None);
        engine.queue_bulk_restarts_one_at_a_time(&[(0, "a".into())], true, 5, "maintenance", Some(auth));
        assert!(engine.peek_restart_auth("a").is_some());
        engine.give_up_update_line();
        assert!(engine.peek_restart_auth("a").is_none());
        assert!(engine.waiting_for(0).is_none());
        assert_eq!(engine.state_of(0), Some(State::Running));
    }

    #[test]
    fn rolling_updates_skip_a_loading_install_but_keep_its_siblings_together() {
        let engine = Engine::new(
            Config {
                servers: vec![Server::default(); 3],
                no_save: true,
                ..Config::default()
            },
            false,
        );
        let waiting = ["slow", "sibling", "independent"]
            .into_iter()
            .enumerate()
            .map(|(i, id)| (i, id.to_owned(), TurnPlan::Update(5)))
            .collect::<Vec<_>>();
        let installs = ["shared", "shared", "other"].map(String::from);
        {
            let mut live = engine.live();
            live[0].state = State::Starting;
            live[1].state = State::Running;
            live[2].state = State::Running;
        }
        assert_eq!(engine.rolling_turn(&waiting, &installs), waiting[2..]);
        assert!(engine.rolling_turn(&waiting[..2], &installs[..2]).is_empty());
        engine.live()[0].state = State::Running;
        assert_eq!(engine.rolling_turn(&waiting[..2], &installs[..2]), waiting[..2]);
        lock(&engine.queue).push_back(Queued::Start(2));
        assert!(!engine.can_begin_update_turn());
        lock(&engine.queue).clear();
        engine.live()[2].state = State::Stopping;
        engine.live()[2].stop_after = Some(After::Restart);
        assert!(!engine.can_begin_update_turn());
    }

    #[test]
    fn startup_slow_earlier_turn_still_protects_the_next_online_install() {
        let engine = Engine::new(
            Config {
                servers: ["slow", "fast", "next"]
                    .map(|id| Server {
                        endpoint: id.into(),
                        ..Server::default()
                    })
                    .to_vec(),
                no_save: true,
                ..Config::default()
            },
            false,
        );
        {
            let mut live = engine.live();
            live[0].state = State::Starting;
            live[0].started = Some(Instant::now() - Duration::from_secs(30));
            live[1].state = State::Running;
            live[2].state = State::Running;
        }
        engine.wait_for_turn(&[(1, "fast".into())]);
        engine.start_available.store(8 << 30, Ordering::Relaxed);
        assert!(!engine.can_begin_update_turn());
        lock(&engine.pending_restarts).push(2);
        lock(&engine.update_line).waiting.push_back((2, "next".into(), TurnPlan::Update(5)));
        assert!(engine.start_wait_reason().is_some());
        engine.cancel_waiting(2);
        assert!(engine.start_wait_reason().is_none());
        assert!(lock(&engine.update_line).waiting.is_empty());
        engine.live()[0].state = State::Running;
        assert!(engine.can_begin_update_turn());
    }

    #[test]
    fn cancelled_or_duplicate_requests_cannot_change_a_later_start_grant() {
        let root = crate::paths::TestDir::new("startup-guard");
        let server = Server {
            endpoint: "alpha".into(),
            folder: root.to_string_lossy().into_owned(),
            ..Server::default()
        };
        fs::create_dir_all(server.program().parent().unwrap()).unwrap();
        fs::write(server.program(), "").unwrap();
        let engine = Engine::new(
            Config {
                servers: vec![server],
                no_save: true,
                ..Config::default()
            },
            false,
        );
        engine.start_available.store(0, Ordering::Relaxed);
        let grant = || RestartAuth::new("operator", "same-key", vec!["operate"], || Ok(()), None);
        let old = grant();
        let new = grant();
        let enqueue = |auth: &RestartAuth| {
            assert_eq!(
                engine.start_outcome_guarded(0, Some("alpha"), None, None, || {
                    engine.register_restart_auth("alpha", auth.clone());
                }),
                Ok(Outcome::Queued)
            );
        };
        enqueue(&old);
        enqueue(&new);
        assert!(Arc::ptr_eq(&engine.peek_restart_auth("alpha").unwrap().recheck, &old.recheck));
        engine.cancel_queued(false);
        assert!(engine.peek_restart_auth("alpha").is_none());
        enqueue(&new);
        engine.cancel_guarded_start("alpha", &old);
        assert_eq!(engine.queued(), 1);
        engine.cancel_guarded_start("alpha", &new);
        assert_eq!(engine.queued(), 0);
        assert!(engine.peek_restart_auth("alpha").is_none());
    }

    #[test]
    fn a_stale_bulk_job_cannot_cancel_another_turn_on_the_same_run() {
        let engine = Engine::new(
            Config {
                servers: vec![Server {
                    endpoint: "alpha".into(),
                    ..Server::default()
                }],
                no_save: true,
                ..Config::default()
            },
            false,
        );
        let grant = || RestartAuth::new("operator", "same-key", vec!["operate"], || Ok(()), None);
        let (old, new) = (grant(), grant());
        let generation = engine.live()[0].run_generation;
        engine.live()[0].state = State::Running;
        engine.register_restart_auth("alpha", new.clone());
        lock(&engine.pending_restarts).push(0);
        lock(&engine.update_line)
            .waiting
            .push_back((0, "alpha".into(), TurnPlan::Update(5)));
        assert!(!engine.queued_restart_control("alpha", generation, Some(&old), false));
        assert!(!engine.queued_restart_control("alpha", generation, Some(&old), true));
        assert!(!engine.retire_turn_request(0, "alpha", Some(&old)));
        assert!(RestartAuth::same_request(Some(&new), engine.peek_restart_auth("alpha").as_ref()));
        assert_eq!(lock(&engine.update_line).waiting.len(), 1);
        assert!(engine.queued_restart_control("alpha", generation, Some(&new), true));
        assert!(engine.peek_restart_auth("alpha").is_none());
        assert!(lock(&engine.pending_restarts).is_empty());
        assert!(lock(&engine.update_line).waiting.is_empty());
    }

    #[test]
    fn cancelling_restarts_spares_independent_start_plans_and_pending_updates() {
        let engine = Engine::new(
            Config {
                servers: vec![Server {
                    endpoint: "alpha".into(),
                    ..Server::default()
                }],
                no_save: true,
                ..Config::default()
            },
            false,
        );
        let plan = engine.plan_start(0, "alpha", None);
        engine.cancel_restarts();
        assert!(!called_off(&engine.live()[0], Some(plan.token)));
        assert!(!engine.cancel_countdown_or_restart("alpha"));
        engine.live()[0].start_retry = None;
        lock(&engine.queue).push_back(Queued::UpdateStart(0, 0));
        engine.cancel_restarts();
        assert!(!engine.cancel_countdown_or_restart("alpha"));
        assert_eq!(engine.queued(), 1);
        engine.cancel_waiting_as("alpha");
        assert_eq!(engine.queued(), 0);
        assert!(!engine.live()[0].start_is_independent);
    }

    #[test]
    fn cancel_all_waiting_removes_the_next_group_restart_and_keeps_its_server_online() {
        let engine = Engine::new(
            Config {
                servers: vec![Server::default()],
                no_save: true,
                ..Config::default()
            },
            false,
        );
        engine.live()[0].state = State::Running;
        engine.live()[0].bulk_restart = Some(BulkRestart::new(false));
        assert_eq!(engine.waiting_for(0), Some("restart"));
        engine.cancel_queue();
        assert_eq!(engine.waiting_for(0), None);
        assert_eq!(engine.live()[0].state, State::Running);
    }

    #[test]
    fn cancel_all_starts_clears_queued_starts_pending_restarts_and_bulk_restarts() {
        let config = Config {
            servers: vec![
                Server {
                    name: "Alpha".into(),
                    endpoint: crate::config::new_id(),
                    ..Server::default()
                },
                Server {
                    name: "Beta".into(),
                    endpoint: crate::config::new_id(),
                    ..Server::default()
                },
            ],
            ..Config::default()
        };
        let engine = Engine::new(config, false);
        lock(&engine.queue).push_back(Queued::Start(0));
        lock(&engine.pending_restarts).push(1);
        lock(&engine.turn_stops).insert(engine.config().servers[1].endpoint.clone());
        lock(&engine.update_line)
            .waiting
            .push_back((1, engine.config().servers[1].endpoint.clone(), TurnPlan::Update(5)));
        {
            let mut live = engine.live();
            live[0].start_retry = Some((1, true));
            live[1].bulk_restart = Some(BulkRestart::new(false));
        }

        engine.cancel_all_starts();

        assert!(lock(&engine.queue).is_empty(), "queued starts cleared");
        assert!(lock(&engine.pending_restarts).is_empty(), "pending restarts cleared");
        assert!(lock(&engine.turn_stops).is_empty(), "turn stops cleared");
        assert!(lock(&engine.update_line).waiting.is_empty(), "update line cleared");
        assert!(engine.live()[0].start_retry.is_none(), "start retry cleared");
        assert!(engine.live()[1].bulk_restart.is_none(), "bulk restart cleared");
    }

    #[test]
    fn stop_all_for_exit_targets_active_servers_including_skip_multi_and_respects_countdown_override() {
        let config = Config {
            stop_countdown: true,
            stop_minutes: 5,
            shutdown_reason: "configured reason".into(),
            servers: vec![
                Server {
                    name: "Left out".into(),
                    endpoint: crate::config::new_id(),
                    skip_multi: true,
                    ..Server::default()
                },
                Server {
                    name: "Included".into(),
                    endpoint: crate::config::new_id(),
                    skip_multi: false,
                    ..Server::default()
                },
                Server {
                    name: "Stopped".into(),
                    endpoint: crate::config::new_id(),
                    skip_multi: false,
                    ..Server::default()
                },
            ],
            ..Config::default()
        };
        let engine = Engine::new(config, false);
        {
            let mut live = engine.live();
            live[0].state = State::Running;
            live[1].state = State::Starting;
            live[1].bulk_restart = Some(BulkRestart::new(false));
        }
        lock(&engine.queue).push_back(Queued::Start(2));

        let targets = engine.stop_all_for_exit(Some(0), Some("immediate exit"));
        assert_eq!(
            targets,
            vec![(0, "Left out".to_string()), (1, "Included".to_string())],
            "active_servers and stop_all_for_exit include skip_multi servers and omit stopped ones"
        );
        assert!(lock(&engine.queue).is_empty(), "queued starts cleared");
        assert!(engine.live()[1].bulk_restart.is_none(), "bulk restart cleared");
        assert_eq!(engine.state_of(2), Some(State::Stopped));
        // Neither active server was left with a restart follow-up.
        for index in [0, 1] {
            let live = engine.live();
            assert!(
                matches!(live[index].stop_after, Some(After::Nothing) | None),
                "server {index} must not restart on exit"
            );
        }
    }

    #[test]
    fn queued_restart_auth_recheck_blocks_begin_turn_and_run_queued_start_when_revoked() {
        let server = Server {
            name: "Alpha".into(),
            endpoint: "alpha-ep".into(),
            ..Server::default()
        };
        let engine = Engine::new(
            Config {
                servers: vec![server.clone()],
                no_save: true,
                ..Config::default()
            },
            false,
        );
        engine.live()[0].state = State::Running;
        lock(&engine.pending_restarts).push(0);

        let allowed = Arc::new(AtomicBool::new(false));
        let denied_reasons = Arc::new(Mutex::new(Vec::<String>::new()));
        let make_auth = || {
            let allowed = allowed.clone();
            let denied = denied_reasons.clone();
            RestartAuth::new(
                "operator_key",
                "key-1",
                vec!["operate"],
                move || {
                    if allowed.load(Ordering::SeqCst) {
                        Ok(())
                    } else {
                        Err("operator key revoked".into())
                    }
                },
                Some(Arc::new(move |reason| {
                    lock(&denied).push(reason.to_string());
                })),
            )
        };

        // 1. begin_turn refuses the turn when auth fails and never stops the running server.
        engine.register_restart_auth("alpha-ep", make_auth());
        let begun = engine.begin_turn(&[(0, "alpha-ep".into(), TurnPlan::Update(5))]);
        assert!(begun.is_empty(), "revoked operator key must not start an update-all turn");
        assert_eq!(engine.state_of(0), Some(State::Running));
        assert!(lock(&engine.pending_restarts).is_empty(), "refused server left the pending line");
        assert_eq!(lock(&denied_reasons).as_slice(), ["operator key revoked"]);

        // 2. run_queued_start refuses a dequeued restart when auth fails and clears start_retry.
        engine.live()[0].state = State::Stopped;
        let mut plan = PlannedStart::new(0, "alpha-ep", None);
        plan.claim(&mut engine.live()[0]);
        assert!(engine.live()[0].start_retry.is_some());
        engine.register_restart_auth("alpha-ep", make_auth());
        plan.auth = engine.take_restart_auth("alpha-ep");
        engine.run_queued_start(plan, &server, Some(false));
        assert_eq!(engine.state_of(0), Some(State::Stopped));
        assert!(engine.live()[0].start_retry.is_none(), "refused queued start cleared start_retry");
        assert_eq!(lock(&denied_reasons).len(), 2);

        // Cancelling the restart group leaves an independent start and its authorization intact.
        engine.register_restart_auth("alpha-ep", make_auth());
        lock(&engine.queue).push_back(Queued::StartOnly(0));
        engine.cancel_restarts();
        assert!(matches!(lock(&engine.queue).front(), Some(Queued::StartOnly(0))));
        assert!(engine.peek_restart_auth("alpha-ep").is_some());
    }
}
