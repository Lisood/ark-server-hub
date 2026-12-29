//! Starting a server.
use super::*;
use startup::START_PAUSED;

enum StartApproval<'a> {
    Normal,
    EmptyOnce(&'a str),
    #[cfg_attr(not(feature = "desktop"), allow(dead_code))]
    ModReviewOnce(&'a str),
    #[cfg(feature = "desktop")]
    PluginRestart(&'a Server, &'a Arc<AtomicBool>),
}

#[derive(Clone, Copy)]
enum ReviewApproval<'a> {
    None,
    EmptyOnce(&'a str),
    #[cfg_attr(not(feature = "desktop"), allow(dead_code))]
    ModReviewOnce(&'a str),
}

/// Why a server that isn't stopped can't be started, by what it is doing.
fn active_text(name: &str, state: State) -> String {
    match state {
        State::Running => format!("{name} is already running."),
        State::Starting => format!("{name} is already starting."),
        State::Stopping => format!("{name} is still stopping. Try again once it has stopped."),
        _ => format!("{name} is busy ({}). Try again once that's done.", state.label().to_lowercase()),
    }
}

impl Engine {
    pub(crate) fn state_of(&self, index: usize) -> Option<State> {
        self.live().get(index).map(|l| l.state)
    }

    /// True when `server` is still the one at this index: the same id, and the same folder. Profiles
    /// sharing an install have one folder, so the folder alone would take a twin for this server.
    pub(crate) fn same_server(&self, index: usize, server: &Server) -> bool {
        self.server(index)
            .is_some_and(|s| s.endpoint == server.endpoint && s.folder == server.folder)
    }

    /// Starts a server, installing a waiting update first if it's set to auto update. The update
    /// goes through the queue, because only one SteamCMD may run at a time. `expected` is the id of the
    /// server the caller picked, when it picked it on another thread: removing a server shifts the rest.
    pub fn start_updated(&self, index: usize, expected: Option<&str>) -> Result<(), String> {
        self.start_outcome(index, expected).map(drop)
    }

    /// As `start_updated`, saying whether the start began or is waiting for an update or a turn.
    pub(crate) fn start_outcome(&self, index: usize, expected: Option<&str>) -> Result<Outcome, String> {
        self.start_outcome_of(index, expected, None, None)
    }

    /// As `start_outcome`, only while the server's run is still `run` when one is given, checked in the
    /// hold that starts or queues it: work planned for one run is never done for a later one, even one
    /// that has already ended. A planned start (`plan_start`) gives its `token`, and is refused once called off.
    pub(crate) fn start_outcome_of(
        &self,
        index: usize,
        expected: Option<&str>,
        run: Option<u64>,
        token: Option<u64>,
    ) -> Result<Outcome, String> {
        self.start_outcome_guarded(index, expected, run, token, || {})
    }

    /// Publish a host request's authorization only when it actually adds a start. A duplicate
    /// must never replace the guard for the request already in the queue or being launched.
    pub(crate) fn start_outcome_guarded(
        &self,
        index: usize,
        expected: Option<&str>,
        run: Option<u64>,
        token: Option<u64>,
        on_queue: impl FnOnce(),
    ) -> Result<Outcome, String> {
        self.refuse_on_client_copy()?;
        let (server, generation, pending_update) = {
            let config = self.config();
            let server = config.servers.get(index).ok_or("No such server")?;
            if expected.is_some_and(|id| id != server.endpoint) {
                return Err(LIST_CHANGED.into());
            }
            if let Some(hold) = self.launch_hold(server) {
                return Err(hold);
            }
            let live = self.live();
            let entry = live.get(index).ok_or(LIST_CHANGED)?;
            if token.is_none()
                && run.is_none()
                && entry.state == State::Stopped
                && (matches!(entry.start_retry, Some((_, false)))
                    || lock(&self.queue).iter().any(|job| job.index() == index && job.starts_server()))
            {
                return Ok(Outcome::Queued);
            }
            (
                server.clone(),
                entry.run_generation,
                entry.update_due(server) && entry.state == State::Stopped,
            )
        };
        let update = pending_update && self.automatic_steam_allowed_with_cache(&server);
        if !update {
            // Planned starts keep their own token, update decision and retry budget while they wait.
            match self.start_of(index, Some(&server.endpoint), Some(run.unwrap_or(generation)), token) {
                Err(why) if token.is_none() && why == START_PAUSED => {}
                result => return result.map(|()| Outcome::Started),
            }
        }
        {
            // The queue holds places, so the place is checked in the same hold as it is queued.
            // Removing a server takes these in this order.
            let config = self.config();
            if config.servers.get(index).is_none_or(|s| s.endpoint != server.endpoint) {
                return Err(LIST_CHANGED.into());
            }
            let mut live = self.live();
            let entry = live.get_mut(index).ok_or(LIST_CHANGED)?;
            if entry.run_generation != run.unwrap_or(generation) {
                return Err(STARTED_SINCE.into());
            }
            if called_off(entry, token) {
                return Err(CALLED_OFF.into());
            }
            if entry.state != State::Stopped {
                return Err(active_text(&server.name, entry.state));
            }
            let mut queue = lock(&self.queue);
            if (token.is_none() && entry.start_retry.is_some()) || queue.iter().any(|job| job.index() == index && job.starts_server()) {
                return Ok(Outcome::Queued);
            }
            on_queue();
            entry.start_batch = None;
            if token.is_none() {
                entry.start_is_independent = true;
            }
            queue.push_back(if update {
                Queued::UpdateStart(index, 0)
            } else {
                Queued::StartOnly(index)
            });
        }
        self.note(
            index,
            if update {
                "Installing the waiting update before starting"
            } else {
                START_PAUSED
            },
        );
        Ok(Outcome::Queued)
    }

    /// Tries the server secrets Windows couldn't open again. One that opens lets a held server start, and so does its
    /// own settings file's password once that can be read; one that differs from what is in use meanwhile is only said.
    pub(crate) fn retry_sealed(&self) {
        use crate::config::Opened;
        let sealed: Vec<_> = self
            .config()
            .servers
            .iter()
            .flat_map(|server| server.kept.iter().map(|kept| (server.endpoint.clone(), kept.clone())))
            .collect();
        // Opened without the settings held.
        for (endpoint, kept) in sealed {
            let Some(plain) = kept.open(&endpoint) else { continue };
            let (index, server, opened) = {
                let mut config = self.config();
                let Some(index) = config.servers.iter().position(|server| server.endpoint == endpoint) else {
                    continue;
                };
                let opened = config.servers[index].take_opened(&kept, &plain);
                (index, config.servers[index].clone(), opened)
            };
            match opened {
                Some(Opened::InUse(what)) => {
                    if let Some(entry) = self.live().get_mut(index) {
                        entry.hold_told = [false; 2];
                    }
                    self.notify(Some(&server), crate::notices::Tone::Good, &format!("{what} could be read again"));
                }
                // Once a run: the bell would only move a repeat up for 10 minutes.
                Some(Opened::Differs(what)) if lock(&self.unseal_told).insert((endpoint, what)) => {
                    self.notify(Some(&server), crate::notices::Tone::Info, &format!("{what} could be read again, but differs from the one in GameUserSettings.ini, which stays in use until you set it on the Overview page"));
                }
                _ => {}
            }
        }
        let servers = self.config().servers.clone();
        for (at, server) in servers.iter().enumerate() {
            for (field, value) in Server::stand_ins(&servers, at) {
                let taken = {
                    let mut config = self.config();
                    let Some(index) = config
                        .servers
                        .iter()
                        .position(|s| s.endpoint == server.endpoint && s.folder == server.folder)
                    else {
                        continue;
                    };
                    config.servers[index].take_stand_in(field, value).map(|what| (index, what))
                };
                let Some((index, what)) = taken else { continue };
                if let Some(entry) = self.live().get_mut(index) {
                    entry.hold_told = [false; 2];
                }
                self.notify(
                    Some(server),
                    crate::notices::Tone::Info,
                    &format!("{what} was taken from GameUserSettings.ini, which may hold an older one, so it can start"),
                );
            }
        }
    }

    /// Reports that a server's starts are held, through `fail` the first time: once for being left running (`left`)
    /// and once for not being started. After that only a toast, and only when something was asked of it (`again`), so
    /// the supervisor doesn't repeat it every tick.
    pub(crate) fn tell_held(&self, index: usize, hold: &str, left: bool, again: bool) {
        let told = self
            .live()
            .get_mut(index)
            .is_none_or(|entry| std::mem::replace(&mut entry.hold_told[usize::from(left)], true));
        if !told {
            self.fail(Some(index), hold);
        } else if again {
            self.toast_only_with(crate::notices::Tone::Bad, hold);
        }
    }

    /// True when `expected` is still the server at `index`.
    pub(crate) fn names(&self, index: usize, expected: &str) -> bool {
        self.config().servers.get(index).is_some_and(|s| s.endpoint == expected)
    }

    /// Checks, in one hold of the settings and live state, that `expected` is the server at `index`
    /// and that it is running. While it runs neither it nor any server before it can be removed, so
    /// its place stays its own for a command sent to it now.
    pub(crate) fn running_as(&self, index: usize, expected: &str) -> Result<(), String> {
        let config = self.config();
        if config.servers.get(index).is_none_or(|s| s.endpoint != expected) {
            return Err(LIST_MOVED.into());
        }
        match self.live().get(index).map(takes_commands) {
            Some(true) => Ok(()),
            _ => Err("The server isn't running".into()),
        }
    }

    #[cfg(test)]
    pub fn start(&self, index: usize, expected: Option<&str>) -> Result<(), String> {
        self.start_of(index, expected, None, None)
    }

    /// Gives back a server a start reserved and launched nothing for.
    fn unreserve(&self, index: usize) {
        if let Some(entry) = self.live().get_mut(index).filter(|entry| entry.launching) {
            entry.launching = false;
            entry.state = State::Stopped;
        }
    }

    /// Starts the selected server while its profile and any expected run or queued start still match.
    pub(super) fn start_of(&self, index: usize, expected: Option<&str>, run: Option<u64>, token: Option<u64>) -> Result<(), String> {
        self.start_selected(index, expected, run, token, None)
    }

    pub(super) fn start_selected(
        &self,
        index: usize,
        expected: Option<&str>,
        run: Option<u64>,
        token: Option<u64>,
        bypass: Option<(&Server, bool)>,
    ) -> Result<(), String> {
        self.start_reviewed(index, expected, run, token, bypass, StartApproval::Normal)
    }

    #[cfg(feature = "desktop")]
    pub(super) fn restart_after_plugins(
        &self,
        index: usize,
        server: &Server,
        generation: u64,
        signal: &Arc<AtomicBool>,
    ) -> Result<(), String> {
        self.start_reviewed(
            index,
            Some(&server.endpoint),
            Some(generation),
            None,
            None,
            StartApproval::PluginRestart(server, signal),
        )
    }

    pub(super) fn single_start_ready(&self, index: usize, endpoint: &str) -> Result<u64, String> {
        let config = self.config();
        let server = config.servers.get(index).filter(|s| s.endpoint == endpoint).ok_or(LIST_CHANGED)?;
        let live = self.live();
        let entry = live.get(index).ok_or(LIST_CHANGED)?;
        if entry.state != State::Stopped
            || entry.start_retry.is_some()
            || entry.update_due(server)
            || lock(&self.queue).iter().any(|job| job.index() == index && job.starts_server())
        {
            return Err("Finish pending work and stop this server before approving a single start.".into());
        }
        Ok(entry.run_generation)
    }

    /// A manual approval belongs only to this immediate call. It cannot enter
    /// the update queue, override a second hold, or be claimed by automation.
    pub(crate) fn start_empty_once(&self, index: usize, endpoint: &str, revision: &str) -> Result<Outcome, String> {
        self.refuse_on_client_copy()?;
        let generation = self.single_start_ready(index, endpoint)?;
        self.start_reviewed(
            index,
            Some(endpoint),
            Some(generation),
            None,
            None,
            StartApproval::EmptyOnce(revision),
        )?;
        Ok(Outcome::Started)
    }

    /// Revalidates that a local mod-reviewed launch can proceed right now for one unchanged attempt.
    #[cfg_attr(not(feature = "desktop"), allow(dead_code))]
    pub(crate) fn validate_mod_review_start(&self, index: usize, endpoint: &str, revision: &str) -> Result<(), String> {
        self.refuse_on_client_copy()?;
        let server = self.server(index).filter(|s| s.endpoint == endpoint).ok_or(LIST_CHANGED)?;
        if self.mod_start_hold(&server).is_some() {
            self.single_start_ready(index, endpoint)?;
        } else if self.state_of(index) != Some(State::Stopped) {
            return Err("Stop the server before reviewing another start.".into());
        }
        self.check_mod_review(&server, revision)
    }

    /// Approve an empty-list hold only on the immediate attempt. An advisory
    /// review grants no override and can use the normal update and start queue.
    #[cfg_attr(not(feature = "desktop"), allow(dead_code))]
    pub(crate) fn start_mod_reviewed_once(&self, index: usize, endpoint: &str, revision: &str) -> Result<Outcome, String> {
        self.refuse_on_client_copy()?;
        let reviewed = self.server(index).filter(|s| s.endpoint == endpoint).ok_or(LIST_CHANGED)?;
        if self.mod_start_hold(&reviewed).is_none() {
            self.validate_mod_review_start(index, endpoint, revision)?;
            return self.start_outcome(index, Some(endpoint));
        }
        let generation = self.single_start_ready(index, endpoint)?;
        self.start_reviewed(
            index,
            Some(endpoint),
            Some(generation),
            None,
            None,
            StartApproval::ModReviewOnce(revision),
        )?;
        Ok(Outcome::Started)
    }

    #[cfg(feature = "desktop")]
    pub(crate) fn start_mod_reviewed_in_background(self: &Arc<Self>, index: usize, endpoint: String, revision: String) {
        let engine = self.clone();
        thread::spawn(move || match engine.start_mod_reviewed_once(index, &endpoint, &revision) {
            Ok(_) => engine.end_auto_start_pause_as(&endpoint),
            Err(error) if error == START_WAITING => engine.toast_only_with(crate::notices::Tone::Info, error),
            Err(error) => _ = engine.fail(Some(index), &format!("Didn't start: {error}")),
        });
    }

    fn start_reviewed(
        &self,
        index: usize,
        expected: Option<&str>,
        run: Option<u64>,
        token: Option<u64>,
        bypass: Option<(&Server, bool)>,
        approval: StartApproval<'_>,
    ) -> Result<(), String> {
        let server = self.server(index).ok_or("No such server")?;
        let (approval, maintenance) = match approval {
            StartApproval::Normal => (ReviewApproval::None, None),
            StartApproval::EmptyOnce(revision) => (ReviewApproval::EmptyOnce(revision), None),
            StartApproval::ModReviewOnce(revision) => (ReviewApproval::ModReviewOnce(revision), None),
            #[cfg(feature = "desktop")]
            StartApproval::PluginRestart(original, signal) => {
                if server.api_version != original.api_version || recovery::input_key(&server) != recovery::input_key(original) {
                    return Err(LIST_CHANGED.into());
                }
                (ReviewApproval::None, Some(signal))
            }
        };
        if expected.is_some_and(|id| id != server.endpoint)
            || bypass.is_some_and(|(original, automatic)| !api_recovery::permitted(&server, original, automatic))
        {
            return Err(LIST_CHANGED.into());
        }
        // Said before the checks below, which would take the server's own process for a stranger's.
        // A planned start called off, or meant for an earlier run, gets its own answer further on.
        let active = self.live().get(index).and_then(|entry| {
            let asked = run.is_none_or(|run| entry.run_generation == run) && !called_off(entry, token);
            (asked && entry.state != State::Stopped).then_some(entry.state)
        });
        if let Some(state) = active {
            return Err(active_text(&server.name, state));
        }
        match approval {
            ReviewApproval::None => self.check_start_review(&server, None)?,
            ReviewApproval::EmptyOnce(revision) => self.check_start_review(&server, Some(revision))?,
            ReviewApproval::ModReviewOnce(revision) => self.check_mod_review(&server, revision)?,
        }
        let program = if bypass.is_some() { server.server_exe() } else { server.program() };
        if !program.is_file() {
            return Err(format!("{} isn't installed yet. Press Install first.", server.name));
        }
        if self.needs_repair(&server) {
            return Err(Self::repair_text(&server));
        }
        // Leave files free for backups and updates during a long wait. The reservation rechecks
        // after the probes, since another launch can win the race while they run.
        if self.start_paused_for(index) && self.state_of(index) == Some(State::Stopped) {
            return Err(START_PAUSED.into());
        }
        // Waited for ahead of the checks below, which wouldn't hold good for as long as that can take.
        let files = self.start_claim(index, &server, run, token)?;
        // A server that's still loading hasn't opened its ports yet, so the checks below can't see it.
        // Copied out under the locks, as comparing folders reads the disk and the window waits on them.
        let active = self.active_others(index);
        let proposed = launch::effective(&server);
        for (other, binds) in &active {
            if shares_start_settings(&server, other) {
                return Err(Self::shared_ini_text(other));
            }
            if crate::checks::clash_binds(&proposed, binds) {
                return Err(Self::clash_text(&server, other));
            }
        }
        // The app's own pages hold their ports on this PC, where the probes below can't always tell.
        let listener = crate::checks::app_listener(&self.config(), &proposed);
        if let Some(page) = listener {
            return Err(format!(
                "{}'s console port {} is this app's {} port. Choose another console port.",
                server.name,
                proposed.rcon_port,
                page.name()
            ));
        }
        // A copy this app isn't watching must not get a twin or have its INI overwritten. Include
        // the loader even if the profile's next-start settings opt out of it.
        if let Some(pid) = install_process(&server) {
            return Err(format!(
                "Process {pid} is running and may use {}'s install. Stop it or verify it from an elevated copy of the app before starting.",
                server.name
            ));
        }
        // Every address and port it will bind, worked out from the launch options as the clash check does.
        let (ip, binds) = crate::checks::binds(&server);
        for (tcp, port) in binds {
            if net::in_use(&ip, tcp, port)? {
                return Err(format!(
                    "{} {port} is already in use by another program",
                    if tcp { "Console port" } else { "Port" }
                ));
            }
        }
        #[cfg(test)]
        if tests::MARK_DURING_START.get() {
            steam::mark_repair(Path::new(&server.folder)).unwrap();
        }
        #[cfg(test)]
        if let Some(meanwhile) = tests::DURING_START.take() {
            meanwhile(self);
        }
        self.reserve_start_with(index, &server, run, token, maintenance)?;
        // File operations see the captured roots from here on.
        drop(files);
        // Looked at again now that it is reserved: a rollback or update that failed during the probes
        // above may have marked the install and let go of this server since. None can begin now.
        if self.needs_repair(&server) {
            self.unreserve(index);
            return Err(Self::repair_text(&server));
        }
        self.note_world(&server, false);
        let respawn = self.live().get(index).is_some_and(|l| l.respawn_next_start);
        // A panic would otherwise leave the server Starting and launching for good, with its log never read.
        let Ok(result) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            self.launch_selected(index, &server, respawn, bypass.map(|(_, automatic)| automatic), approval)
        })) else {
            // Not attached yet, so nothing of this start is running to be watched.
            self.unreserve(index);
            self.forget_one_shots(&server.endpoint, false);
            return Err("The start stopped unexpectedly".into());
        };
        if result.is_ok() {
            let respawned = |entry: &mut Live| std::mem::take(&mut entry.respawn_next_start);
            if self.live().get_mut(index).is_some_and(respawned) {
                self.wild_dinos_cleared(&server.endpoint);
            }
            self.worked(&server.endpoint, START);
        } else {
            if let Some(entry) = self.live().get_mut(index) {
                entry.launching = false;
            }
            self.forget_one_shots(&server.endpoint, false);
            self.set_state(index, State::Stopped);
        }
        result
    }

    /// True while the install may hold two builds: any profile on it was left partly updated, or the
    /// repair mark is on disk, which outlasts this app closing partway as the flag doesn't.
    pub(super) fn needs_repair(&self, server: &Server) -> bool {
        let partly: Vec<String> = {
            let config = self.config();
            let live = self.live();
            config
                .servers
                .iter()
                .zip(live.iter())
                .filter(|(_, l)| l.partly_updated)
                .map(|(s, _)| s.folder.clone())
                .collect()
        };
        steam::needs_repair(Path::new(&server.folder))
            || partly
                .iter()
                .any(|folder| same_folder(Path::new(folder), Path::new(&server.folder)))
    }

    fn repair_text(server: &Server) -> String {
        format!(
            "{}'s install was only partly updated. Update it or check its files before starting.",
            server.name
        )
    }

    #[cfg(test)]
    pub(crate) fn reserve_start(&self, index: usize, server: &Server) -> Result<(), String> {
        self.reserve_start_of(index, server, None, None)
    }

    /// Holds the folders a start writes until it is reserved, waiting a while for a backup or other
    /// task using them. The wait ends as soon as the server isn't there to be started any more, or the
    /// planned start `token` is called off.
    fn start_claim(&self, index: usize, server: &Server, run: Option<u64>, token: Option<u64>) -> Result<FileClaim, String> {
        let cancel = self.live().get(index).map(|entry| entry.cancel.clone()).ok_or("No such server")?;
        let (writes, others) = start_folders(server);
        let mut waiting = None;
        FileClaim::start(&writes, &others, waits().start_claim_wait, |backup| {
            {
                let config = self.config();
                let mut live = self.live();
                let Some(entry) = live
                    .get_mut(index)
                    .filter(|_| config.servers.get(index).is_some_and(|s| s.endpoint == server.endpoint))
                else {
                    return Err(LIST_CHANGED.into());
                };
                if run.is_some_and(|run| entry.run_generation != run) {
                    return Err(STARTED_SINCE.into());
                }
                // Keep running switched off during the wait ends its start.
                if token.is_some() && entry.keep_running_start == token && !config.servers[index].auto_start && !called_off(entry, token) {
                    entry.start_retry = None;
                }
                if called_off(entry, token) {
                    return Err(CALLED_OFF.into());
                }
                if entry.state != State::Stopped {
                    return Err(active_text(&server.name, entry.state));
                }
                // A force stop puts a cancelled token in place.
                if !Arc::ptr_eq(&entry.cancel, &cancel) {
                    return Err("The start was called off".into());
                }
                if waiting.is_none() && std::mem::replace(&mut entry.start_waiting, true) {
                    return Err(START_WAITING.into());
                }
            }
            if waiting.is_none() {
                waiting = Some(self.clear_when_dropped(index, &server.endpoint, |entry| entry.start_waiting = false));
                self.note(
                    index,
                    if backup {
                        "Waiting for a backup of its files before starting"
                    } else {
                        "Waiting for another task using its folders before starting"
                    },
                );
            }
            Ok(())
        })
    }

    /// Moves a stopped server to Starting while the expected run and queued start still match. Two
    /// starts can both see a stopped server, and the port probes can't see a server still loading, so
    /// reservations are checked under one lock. Any other start ends the planned one.
    #[cfg(test)]
    pub(super) fn reserve_start_of(&self, index: usize, server: &Server, run: Option<u64>, token: Option<u64>) -> Result<(), String> {
        self.reserve_start_with(index, server, run, token, None)
    }

    pub(super) fn reserve_start_with(
        &self,
        index: usize,
        server: &Server,
        run: Option<u64>,
        token: Option<u64>,
        maintenance: Option<&Arc<AtomicBool>>,
    ) -> Result<(), String> {
        let proposed = launch::effective(server);
        let run_files = RunFiles::capture(server, &launch::arguments(server));
        // Resolving junctions can touch a sleeping or remote disk. Sample the profile roots
        // outside both locks, then require that same set of roots as the reservation is made.
        let folders: Vec<_> = self
            .config()
            .servers
            .iter()
            .map(|s| (s.endpoint.clone(), s.folder.clone()))
            .collect();
        let shared: HashSet<_> = folders
            .iter()
            .enumerate()
            .filter_map(|(i, (_, folder))| {
                if i == index || folder.trim().is_empty() {
                    return None;
                }
                let other = Server {
                    folder: folder.clone(),
                    ..Server::default()
                };
                shares_start_settings(server, &other).then_some(i)
            })
            .collect();
        let available = self.read_start_memory(true);
        let config = self.config();
        let mut live = self.live();
        // Removing a server shifts the ones after it, so the place alone could now hold another.
        if config
            .servers
            .get(index)
            .is_none_or(|s| recovery::input_key(s) != recovery::input_key(server))
            || !config
                .servers
                .iter()
                .map(|s| (&s.endpoint, &s.folder))
                .eq(folders.iter().map(|(id, folder)| (id, folder)))
        {
            return Err(LIST_CHANGED.into());
        }
        let entry = live.get(index).ok_or("No such server")?;
        // Only the owner may restart a map until all approved maps have been checked.
        if entry.plugin_maintenance != maintenance.is_some() {
            return Err("Server plugin maintenance is still in progress.".into());
        }
        if maintenance.is_some_and(|signal| {
            !Arc::ptr_eq(signal, &entry.cancel)
                || signal.load(Ordering::Acquire)
                || self.session_ending()
                || config.servers[index].api_version != server.api_version
        }) {
            return Err(CALLED_OFF.into());
        }
        if run.is_some_and(|run| entry.run_generation != run) {
            return Err(STARTED_SINCE.into());
        }
        if called_off(entry, token) {
            return Err(CALLED_OFF.into());
        }
        // Keep running may have been switched off while probing folders or ports.
        if token.is_some() && entry.keep_running_start == token && !config.servers[index].auto_start {
            live[index].start_retry = None;
            return Err(CALLED_OFF.into());
        }
        if token.is_some() && self.session_ending() {
            return Err(SESSION_ENDING.into());
        }
        if entry.state != State::Stopped {
            return Err(active_text(&server.name, entry.state));
        }
        // A settings file is still being written for it, from when it was running.
        if entry.writing_settings {
            return Err("Its settings are being written. Try again in a moment".into());
        }
        for (i, (other, entry)) in config.servers.iter().zip(live.iter()).enumerate().filter(|(i, _)| *i != index) {
            if (entry.state != State::Stopped || entry.writing_settings) && shared.contains(&i) {
                return Err(Self::shared_ini_text(other));
            }
            if entry
                .active_binds()
                .is_some_and(|active| crate::checks::clash_binds(&proposed, active))
            {
                return Err(Self::clash_text(server, other));
            }
        }
        // A queue worker may have claimed this start since a manual request's initial check.
        // Leave the worker's update decision, authorization and token intact.
        if self.startup_pause_for(&config, &live, available, Some(index)).is_some()
            || (token.is_none()
                && (matches!(entry.start_retry, Some((_, false)))
                    || lock(&self.queue).iter().any(|job| job.index() == index && job.starts_server())))
        {
            return Err(START_PAUSED.into());
        }
        self.startup_history.begin(&mut live, index, server);
        let entry = &mut live[index];
        if token.is_none() {
            entry.start_retry = None;
        }
        entry.state = State::Starting;
        entry.stopping_start = false;
        entry.launching = true;
        entry.api_mode = ApiMode::configured(server);
        entry.api_watch = Default::default();
        #[cfg(feature = "desktop")]
        {
            entry.plugin_launch = None;
        }
        entry.api_warning = None;
        entry.recovery_run = run_files;
        entry.run_generation += 1;
        entry.review_attempt = None;
        BatchMember::reserve(entry, token);
        entry.run_binds = Some(proposed);
        entry.run_password = None;
        entry.run_world = None;
        entry.auto_start_paused_until = None;
        // One Keep running only tries now and then gets a fresh set of tries from any other start.
        if entry.quick_deaths >= crate::supervise::QUICK_DEATHS_MOST && (token.is_none() || entry.keep_running_start != token) {
            entry.quick_deaths = 0;
        }
        entry.event_counts = [0; 7];
        entry.last_answer = None;
        entry.stop_after = None;
        entry.adopted = false;
        // A time missed while the server was down must not fire the moment it's back.
        entry.next_messages.clear();
        entry.message_basis = None;
        entry.next_dino_wipe = None;
        // A fast stop/start can happen between supervisor ticks. A restart still waiting for a
        // turn belonged to the old run; only a restart already reserved can carry its respawn.
        if entry.restart_wanted.take().is_some() {
            entry.respawn_next_start = false;
        }
        entry.scheduled_restart_due = None;
        entry.restart_blocked = false;
        entry.restart_timed = false;
        entry.restart_memory = false;
        entry.timed_since = None;
        entry.timed_due = None;
        entry.unpublish_live_settings();
        entry.dynamic_retry = None;
        entry.dynamic_baseline_problem = None;
        entry.dynamic_urls_at_launch = false;
        entry.dynamic_status.clear();
        entry.not_responding = false;
        entry.memory_over = 0;
        entry.cancel = Arc::new(AtomicBool::new(false));
        entry.exit_asked = false;
        entry.game_seen = false;
        Ok(())
    }

    /// The other servers that are starting, running or stopping, as copies.
    fn active_others(&self, index: usize) -> Vec<(Server, launch::Effective)> {
        let config = self.config();
        let live = self.live();
        let active = |i: usize| {
            live.get(i)
                .is_some_and(|l| matches!(l.state, State::Starting | State::Running | State::Stopping))
        };
        config
            .servers
            .iter()
            .enumerate()
            .filter(|(i, _)| *i != index && active(*i))
            .filter_map(|(i, other)| live.get(i).and_then(Live::active_binds).map(|binds| (other.clone(), binds.clone())))
            .collect()
    }

    fn shared_ini_text(other: &Server) -> String {
        format!(
            "Stop {} and wait for any install or settings work to finish first. These profiles use the same server settings files.",
            other.name
        )
    }

    fn clash_text(server: &Server, other: &Server) -> String {
        format!(
            "{} shares a port with {}, which is running. Give one of them new ports first.",
            server.name, other.name
        )
    }

    /// File and firewall work happens here, outside the lock, so the window keeps drawing.
    #[cfg(test)]
    pub(super) fn launch(&self, index: usize, server: &Server, respawn: bool) -> Result<(), String> {
        self.launch_selected(index, server, respawn, None, ReviewApproval::None)
    }

    fn launch_selected(
        &self,
        index: usize,
        server: &Server,
        respawn: bool,
        bypass: Option<bool>,
        approval: ReviewApproval<'_>,
    ) -> Result<(), String> {
        #[cfg(test)]
        assert!(!tests::PANIC_IN_LAUNCH.get(), "a start that panics");
        let empty_once = match approval {
            ReviewApproval::EmptyOnce(revision) => {
                let current = self.server(index).filter(|s| s.endpoint == server.endpoint).ok_or(LIST_CHANGED)?;
                self.check_start_review(&current, Some(revision))?;
                self.consume_start_review(&current, revision);
                self.note(
                    index,
                    "Starting once without active mods after explicit approval. The empty-list hold stays enabled.",
                );
                true
            }
            ReviewApproval::ModReviewOnce(revision) => {
                let current = self.server(index).filter(|s| s.endpoint == server.endpoint).ok_or(LIST_CHANGED)?;
                self.check_mod_review(&current, revision)?;
                let empty_hold = current.hold_empty_mods && self.empty_mod_risk(&current);
                self.consume_start_review(&current, revision);
                self.note(
                    index,
                    if empty_hold {
                        "Starting once without active mods after explicit approval. The empty-list hold stays enabled."
                    } else {
                        "Starting once after reviewing mod warnings."
                    },
                );
                empty_hold
            }
            ReviewApproval::None => {
                if let Some(hold) = self.mod_start_hold(server) {
                    return Err(hold);
                }
                false
            }
        };
        let review_id = self.begin_start_review(index, server, respawn, bypass.is_some(), empty_once);
        let released;
        let mut config_changed = false;
        let server = if launch::admin_list_moved(server) {
            self.note(
                index,
                "The admin list address was changed by hand, so this app has stopped managing it",
            );
            if let Some(stored) = self.config().servers.get_mut(index) {
                if stored.manage_admins || stored.admin_link_written {
                    stored.manage_admins = false;
                    stored.admin_link_written = false;
                    config_changed = true;
                }
            }
            released = Server {
                manage_admins: false,
                ..server.clone()
            };
            &released
        } else {
            server
        };
        for warning in launch::option_warnings(server) {
            self.note(index, warning);
        }
        let win64 = server.win64();
        let side_loader = || win64.join("Version.dll").try_exists().map_err(|e| e.to_string());
        // A vanilla server can have read-only binaries or a network install.
        // Only an API launch or a side loader needs plugin recovery and a writable claim.
        let needs_api = server.use_server_api || (cfg!(windows) && side_loader()?);
        let plugin_lock = if cfg!(windows) && needs_api && win64.is_dir() {
            Some(crate::plugins::start_lock(&win64)?)
        } else {
            None
        };
        if needs_api {
            steam::recover_server_api(&server.win64())
                .map_err(|error| format!("An install of ArkAPI was cut off and couldn't be put right, so it wasn't started: {error}"))?;
        }
        // Core recovery may have restored a loader since the initial bypass check.
        let loader_possible = (server.use_server_api && bypass.is_none()) || (cfg!(windows) && side_loader()?);
        if bypass.is_some() && loader_possible {
            return Err("Version.dll can load plugins. Review the restored ArkAPI installation before starting without ArkAPI.".into());
        }
        if cfg!(windows) && loader_possible && plugin_lock.is_none() {
            return Err("The ArkAPI installation changed during startup. Review it and retry.".into());
        }
        let managed_plugins = if loader_possible && plugin_lock.is_some() {
            crate::plugins::recover(&win64)?;
            Some(crate::plugins::check_start(&win64)?)
        } else {
            None
        };
        let port = self.config().dynamic_port;
        let linked = |name: &&str| crate::paths::is_linked_file(&server.ini_dir().join(name)).unwrap_or(false);
        let links: Vec<&str> = crate::ini::LOCKED_FILES.into_iter().filter(linked).collect();
        match launch::apply_ini(server, index, port) {
            Ok(removed) => {
                // Said once, as a file that was written is no longer a link.
                let unshared: Vec<&str> = links.into_iter().filter(|name| !linked(name)).collect();
                if !unshared.is_empty() {
                    self.fail(Some(index), &format!("{} was a link shared with another file and is now this server's own copy, so later changes to the other file no longer reach it", unshared.join(" and ")));
                }
                if removed > 0 {
                    self.note(
                        index,
                        format!("Removed {removed} stray console port lines from GameUserSettings.ini"),
                    );
                }
                if !server.ini_guards.is_empty() {
                    self.acknowledge_ini_write(index, server).map_err(|error| {
                        format!("INI files written. Could not clear the waiting changes. Retry after fixing settings storage. {error}")
                    })?;
                }
                if let Some(entry) = self.live().get_mut(index) {
                    entry.waiting_conflict = None;
                }
                if let Some(stored) = self.config().servers.get_mut(index) {
                    let before_ini = stored.pending_ini.len();
                    let before_files = stored.pending_files.len();
                    let before_link = stored.admin_link_written;
                    let before_missing = stored.missing_secrets.clone();
                    let before_list = stored.admin_list_written.clone();
                    // Only what was written: an edit saved since the copy was taken still waits.
                    if server.ini_guards.is_empty() {
                        stored.retain_pending_ini(|entry| !server.pending_ini.contains(entry));
                        stored.acknowledge_files(server);
                    }
                    stored.admin_link_written = server.manage_admins;
                    // Set, or given up, so a password emptied later is a choice.
                    stored.give_up_missing();
                    // What this start wrote, so a later one removes exactly that and nothing else; nothing once unmanaged.
                    stored.admin_list_written = if server.manage_admins {
                        launch::admin_list_url(server, index, port)
                    } else {
                        String::new()
                    };
                    if stored.pending_ini.len() != before_ini
                        || stored.pending_files.len() != before_files
                        || stored.admin_link_written != before_link
                        || stored.missing_secrets != before_missing
                        || stored.admin_list_written != before_list
                    {
                        config_changed = true;
                    }
                }
                if config_changed {
                    self.save();
                }
            }
            // The passwords live in that file, so starting anyway could open a private server to everyone.
            Err(error) => {
                let conflict = crate::ini_guard::conflicting(server, &error);
                if let Some(entry) = self.live().get_mut(index) {
                    entry.waiting_conflict = conflict;
                }
                return Err(match conflict {
                    Some(file) => format!("{file}: {error}"),
                    None => format!("Could not write the server settings, so it wasn't started: {error}"),
                });
            }
        }
        if let Err(error) = launch::archive_log(server) {
            self.note(index, format!("Could not archive the old log: {error}"));
        }
        if server.clean_mods_on_start {
            // Another server on this install that's active keeps the folder as it is.
            match self.on_install_mods(index, |others| mods::clean_before_start(server, others)) {
                Ok(Ok(0)) => {}
                Ok(Ok(removed)) => self.note(
                    index,
                    format!("Cleared {removed} mod folders before starting, so the game downloads clean copies"),
                ),
                Ok(Err(why)) => self.note(index, format!("The mods folder wasn't fully cleared: {why}")),
                Err(why) => self.note(index, format!("The mods folder wasn't cleared. {why}")),
            }
        }
        // Only Windows Firewall is managed here; on Linux the service account never edits the firewall.
        if cfg!(windows) && server.firewall_rule {
            if let Err(error) = launch::firewall_rule(server) {
                self.note(index, error);
            }
        }
        let old_log = launch::first_line(&server.current_log()).unwrap_or_default();
        let mut direct;
        let server = if bypass.is_some() {
            direct = server.clone();
            direct.use_server_api = false;
            &direct
        } else {
            server
        };
        let mode = if bypass.is_some() {
            ApiMode::Bypassed
        } else {
            ApiMode::configured(server)
        };
        let held = self.pass_one_shots(index, server);
        let server = held.as_ref().unwrap_or(server);
        let line = launch::arguments(&launch::for_start(server, respawn));
        let use_cpu = self.config().use_cpu_settings;
        let dynamic_urls =
            crate::ini::read_existing(&server.ini_dir().join("GameUserSettings.ini")).map_or(true, |text| launch::has_own_live_urls(&text));
        #[cfg(not(target_os = "linux"))]
        let show = process::WINDOW_STATES
            .get(self.config().window_state as usize)
            .map_or(1, |(_, show)| *show);
        #[cfg(not(target_os = "linux"))]
        let command = format!("\"{}\" {line}", server.program().display());
        #[cfg(all(test, not(target_os = "linux")))]
        let command = {
            let [now, then] = tests::RUN_INSTEAD.replace([None; 2]);
            tests::RUN_INSTEAD.set([then, None]);
            now.map_or(command, |program| format!("\"{program}\" {line}"))
        };
        if let Some(automatic) = bypass {
            self.check_direct_start(index, server, automatic)?;
        }
        if cfg!(windows) && !loader_possible && side_loader()? {
            return Err("Version.dll appeared during startup. Review ArkAPI and retry.".into());
        }
        if loader_possible && plugin_lock.is_some() {
            crate::plugins::mark_started(&win64)?;
        }
        let review = review_id.map(|_| startup_review::Inputs::capture(server, &line, mode, managed_plugins));
        let launch_time = std::time::SystemTime::now();
        #[cfg(not(target_os = "linux"))]
        let process = conpty::spawn(&command, &server.win64(), show).map_err(|e| format!("Could not start the server: {e}"))?;
        #[cfg(all(test, target_os = "linux"))]
        let instead = {
            let [now, then] = tests::RUN_INSTEAD.replace([None; 2]);
            tests::RUN_INSTEAD.set([then, None]);
            now
        };
        #[cfg(all(not(test), target_os = "linux"))]
        let instead: Option<&str> = None;
        // The unit's helper stands in for a loader: the supervisor finds its game, as it does a loader's.
        #[cfg(target_os = "linux")]
        let process = match instead {
            #[cfg(test)]
            Some(program) => tests::spawn_instead(program),
            _ => crate::linux::game::start(server, &line, use_cpu),
        }
        .map_err(|error| format!("Could not start the server: {error}"))?;
        if let (Some(id), Some(inputs)) = (review_id, review) {
            self.startup_review
                .spawned_at(id, inputs, (process.pid(), process.created()), launch_time);
        }
        #[cfg(not(target_os = "linux"))]
        if let Some(created) = process.created() {
            self.one_shots_passed_by(&server.endpoint, (process.pid(), created));
        }
        if use_cpu && server.cpus_limited() {
            process.set_cpus(&server.name, server.cpu_mask, &server.cpu_extra);
            crate::process::warn_missing_cpus(&server.name, server.cpu_mask, &server.cpu_extra, false);
        }
        if use_cpu && server.priority != 0 {
            process.set_priority(&server.name, server.priority);
        }
        // After apply_ini and before the game reads its files; released when the process ends.
        // With the option off, this also clears a lock left from before it was turned off.
        // Disk work, so before taking `live`, which the window waits on.
        crate::ini::set_locked(&server.ini_dir(), server.lock_ini);
        // Kept, so if this app restarts while the server runs, it still knows what the run listens on
        // when Windows won't show the command line, as for a server started with administrator rights.
        // Tied to this process, so it's only ever used for this run. With the Server API, the game
        // the loader starts is recorded again once it's found.
        let recorded = process
            .created()
            .ok_or_else(|| {
                io::Error::other(if cfg!(windows) {
                    "Windows didn't say when the server started"
                } else {
                    "Could not determine when the server started"
                })
            })
            .and_then(|created| launch::record_launch_mode(server, (process.pid(), created), &line, mode));
        if let Err(error) = recorded {
            self.note(
                index,
                format!("Could not keep a note of the launch line, so its ports are guessed if this app restarts while it runs: {error}"),
            );
        }
        let stamps = launch::ini_stamps(server);
        let run_files = RunFiles::capture(server, &line);
        let hidden = if self.config().hide_public_ip {
            lock(&self.public_ip).clone()
        } else {
            None
        };
        let shown = if line.to_ascii_lowercase().contains("password") {
            launch::without_secrets(&line)
        } else {
            line.clone()
        };
        let shown = launch::shown_line(&shown, hidden.as_deref());
        let config = self.config();
        let mut live = self.live();
        let same = config.servers.get(index).is_some_and(|s| s.endpoint == server.endpoint);
        drop(config);
        let Some(entry) = live.get_mut(index).filter(|_| same) else {
            drop(live);
            end_cancelled_launch(server, &process);
            if server.lock_ini {
                crate::ini::set_locked(&server.ini_dir(), false);
            }
            return Err("No such server".into());
        };
        // Stop or Force stop may have been pressed while the files were being prepared.
        if entry.state != State::Starting || entry.cancel.load(Ordering::Relaxed) {
            // Keep the reservation through termination and cleanup. Publishing Stopped here
            // would let a new start overlap the old process and its settings unlock.
            entry.state = State::Stopping;
            entry.stopping_start = true;
            entry.launching = true;
            entry.note_logged(&server.name, "Start cancelled");
            drop(live);
            end_cancelled_launch(server, &process);
            #[cfg(windows)]
            if process.alive() {
                process::wait_for(process.pid(), Duration::from_millis(500));
            }
            if process.alive() {
                // Termination can be asynchronous or refused. Let the supervisor observe
                // the exit, keeping the startup turn and the stop controls available.
                let mut live = self.live();
                let entry = &mut live[index];
                entry.process = Some(process);
                entry.on_loader = cfg!(target_os = "linux") || server.use_server_api;
                entry.game_seen = !entry.on_loader;
                entry.launching = false;
                entry.note("Waiting for the cancelled server process to exit. If it stays open, use Force stop.");
                return Ok(());
            }
            // A loader may have started its game already, which ending it doesn't.
            self.forget_one_shots(&server.endpoint, !server.use_server_api);
            if server.lock_ini {
                crate::ini::set_locked(&server.ini_dir(), false);
            }
            self.unreserve(index);
            return Ok(());
        }
        entry.launching = false;
        entry.api_mode = mode;
        entry.review_attempt = review_id;
        entry.api_watch.owned = true;
        if mode == ApiMode::Loader && cfg!(windows) {
            #[cfg(feature = "desktop")]
            {
                entry.plugin_launch = Some(launch_time);
            }
            entry.api_watch.begin(launch_time, process.clone());
        }
        if mode == ApiMode::Bypassed {
            entry.note_logged(&server.name, "Starting once without ArkAPI. Server plugins are unavailable.");
        }
        entry.process = Some(process);
        // On Linux the game unit's helper is followed until its game appears, as a loader is on Windows.
        entry.on_loader = cfg!(target_os = "linux") || (cfg!(windows) && server.use_server_api);
        entry.game_seen = !entry.on_loader;
        entry.log_pos = 0; // the old log was just archived
        entry.awaited_log = Some(old_log);
        entry.log_wait_warned = false;
        entry.log_path = PathBuf::new();
        entry.log_real = PathBuf::new();
        entry.log_seen.clear();
        entry.log_marks.clear();
        entry.started = Some(Instant::now());
        entry.applied_ini = stamps;
        entry.applied_line.clone_from(&line);
        entry.recovery_run = run_files;
        entry.run_binds = Some(launch::effective_line(&line, server));
        entry.run_password = Some(server.rcon_password.clone());
        entry.run_world = launch::world_on_line(server, &line);
        entry.unpublish_live_settings();
        entry.dynamic_urls_at_launch = dynamic_urls;
        entry.dynamic_refreshing = false;
        entry.note(format!("Starting: {shown}"));
        write_app_log(&server.name, "Starting");
        drop(live);
        let warning = (mode == ApiMode::Bypassed).then_some("Starting without ArkAPI. Server plugins are unavailable.");
        self.history.mark_launch(&server.endpoint, crate::history::Kind::Start, review_id);
        self.alert(server, Alert::Starting, warning, Tone::Info);
        Ok(())
    }

    /// How long auto-start waits after someone stops a server themselves. 0 minutes means until it next starts.
    pub(crate) fn auto_start_pause(&self) -> Duration {
        match self.config().auto_start_pause_minutes {
            0 => UNTIL_NEXT_START,
            minutes => Duration::from_secs(u64::from(minutes) * 60),
        }
    }

    /// How long to hold off after an automatic start fails. This must end, or one failure would stop it for good.
    pub(crate) fn failed_start_wait(&self) -> Duration {
        Some(self.auto_start_pause())
            .filter(|pause| *pause != UNTIL_NEXT_START)
            .unwrap_or(FAILED_START_WAIT)
    }

    pub(crate) fn restart_countdown(&self) -> u32 {
        self.config().restart_countdown
    }

    pub(super) fn note_pause(&self, index: usize, pause: Duration) {
        let wait = if pause == UNTIL_NEXT_START {
            "until you next start it or reopen this app".to_string()
        } else {
            format!("for {} minutes", pause.as_secs() / 60)
        };
        self.note(index, format!("Keep running is paused {wait}"));
    }
}

fn end_cancelled_launch(_server: &Server, process: &Process) {
    #[cfg(target_os = "linux")]
    if let Err(error) = crate::linux::game::note_stop(&_server.endpoint, (process.pid(), process.created())) {
        write_app_log(&_server.name, &format!("Could not record the cancelled start: {error}"));
    }
    process.kill();
}

#[cfg(test)]
mod start_persist_tests {
    use super::*;

    #[cfg(windows)]
    #[test]
    fn vanilla_start_does_not_require_plugin_storage_but_a_side_loader_does() {
        let root = crate::paths::own_dir("vanilla-no-plugin-storage");
        let server = Server {
            endpoint: "vanilla".into(),
            folder: root.to_string_lossy().into_owned(),
            use_server_api: false,
            ..Server::default()
        };
        let win64 = server.win64();
        std::fs::create_dir_all(win64.join(".hub-plugins.lock")).unwrap();
        let engine = Engine::new(
            Config {
                servers: vec![server.clone()],
                no_save: true,
                ..Default::default()
            },
            false,
        );
        std::fs::write(win64.join("Version.dll"), "fixture").unwrap();
        let denied = engine.launch(0, &server, false).unwrap_err();
        assert!(!server.ini_dir().join("GameUserSettings.ini").exists(), "{denied}");
        std::fs::remove_file(win64.join("Version.dll")).unwrap();
        let missing_program = engine.launch(0, &server, false).unwrap_err();
        assert!(server.ini_dir().join("GameUserSettings.ini").exists(), "{missing_program}");
    }

    #[test]
    fn launch_persists_cleared_pending_ini_and_files_to_disk() {
        let root = crate::paths::own_dir("start-persist-pending");
        let folder = root.join("srv");
        let server = Server {
            name: "Alpha".into(),
            endpoint: "alpha".into(),
            folder: folder.to_string_lossy().into_owned(),
            pending_ini: vec![["Game.ini".into(), "S".into(), "Rate".into(), "4".into()]],
            pending_files: vec![["GameUserSettings.ini".into(), "[ServerSettings]\nXPMultiplier=2\n".into()]],
            ..Server::default()
        };
        std::fs::create_dir_all(server.ini_dir()).unwrap();
        let settings = root.join("config.json");
        let engine = Engine::new(
            Config {
                servers: vec![server.clone()],
                ..Config::default()
            },
            false,
        );
        engine.use_test_settings_target(&settings);
        engine.try_save().unwrap();
        // Launch fails at process spawn because no executable exists, after apply_ini + config persistence.
        let _ = engine.launch(0, &server, false);
        let saved = Config::read_for_test(&settings);
        assert!(saved.servers[0].pending_ini.is_empty());
        assert!(saved.servers[0].pending_files.is_empty());
    }

    #[test]
    fn mod_reviewed_once_requires_unchanged_revision_and_consumes_on_launch() {
        let root = crate::paths::own_dir("mod-reviewed-start-once");
        let folder = root.join("srv");
        std::fs::create_dir_all(&folder).unwrap();
        let server = Server {
            name: "Alpha".into(),
            endpoint: "alpha".into(),
            folder: folder.to_string_lossy().into_owned(),
            hold_empty_mods: true,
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
        engine.seed_modded_ready_run(&server);

        // An advisory review must preserve an existing queue place without
        // granting an exception to the launch policy.
        engine.config().servers[0].hold_empty_mods = false;
        engine.live()[0].start_retry = Some((1, false));
        let advisory = engine.mod_review_revision(&engine.server(0).unwrap()).unwrap();
        assert!(matches!(engine.start_mod_reviewed_once(0, "alpha", &advisory), Ok(Outcome::Queued)));
        assert!(engine.start_mod_reviewed_once(0, "alpha", "stale").is_err());
        engine.live()[0].start_retry = None;
        engine.config().servers[0].hold_empty_mods = true;

        // Normal start is blocked by opt-in empty-list hold.
        assert!(engine.start_outcome(0, Some("alpha")).is_err());

        // Pending update blocks single-start approval even with a valid revision.
        let revision = engine.mod_review_revision(&server).unwrap();
        engine.config().servers[0].auto_update = true;
        engine.live()[0].update_available = true;
        let blocked = engine.start_mod_reviewed_once(0, "alpha", &revision).unwrap_err();
        assert!(blocked.contains("Finish pending work"), "{blocked}");
        engine.live()[0].update_available = false;

        // Mutating mods invalidates the approval before any INI/launch work runs.
        engine.config().servers[0].mods = vec![99];
        engine.config().servers[0].passive_mods = vec![99];
        let stale = engine.start_mod_reviewed_once(0, "alpha", &revision).unwrap_err();
        assert!(stale.contains("changed"), "{stale}");

        // Fresh revision passes into launch_selected and is consumed on that single attempt.
        let current = engine.server(0).unwrap();
        let fresh = engine.mod_review_revision(&current).unwrap();
        let _ = engine.launch_selected(0, &current, false, None, ReviewApproval::ModReviewOnce(&fresh));
        let replayed = engine.validate_mod_review_start(0, "alpha", &fresh).unwrap_err();
        assert!(replayed.contains("already used"), "{replayed}");
        // Hold remains enabled after the approved attempt.
        assert!(engine.mod_start_hold(&current).is_some());
    }
}
