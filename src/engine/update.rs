//! Updating installs and the shared download they are copied from.
use super::*;

pub(super) fn keeps_public(folder: &Path) -> bool {
    steam::update_branch(folder, steam::BranchUpdate::Keep).is_ok_and(|(branch, _)| steam::branch_is_public(&branch))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum UpdateRequest {
    Automatic,
    Operator,
    Tool,
}

/// What an update waits for in the queue.
#[derive(Clone, Copy, PartialEq, Eq)]
enum UpdateWait {
    Current,
    First,
    SteamCmd,
}

/// Whether this profile has saves to back up before its program files are replaced. Only absent or empty ones don't.
fn saves_to_back_up(profile: &Server) -> Result<bool, String> {
    if !profile.safe_map() {
        return Ok(true);
    }
    let saves = profile.saves_dir();
    match fs::symlink_metadata(&saves) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Ok(meta) if meta.is_dir() => Ok(holds_wipeable(&saves)),
        _ => Err(format!("The save folder for {} could not be checked.", profile.name)),
    }
}

impl Engine {
    pub(super) fn has_steamcmd(&self) -> bool {
        // The settings aren't held for this, as a sleeping drive can take a while to answer.
        let path = self.config().steamcmd_path.clone();
        Path::new(&path).is_file()
    }

    /// Whether queued updates have to wait for SteamCMD's download.
    pub(crate) fn steamcmd_on_its_way(&self) -> bool {
        self.steamcmd_setup.load(Ordering::Acquire) && !self.has_steamcmd()
    }

    /// For a thread that's about to update: downloads a missing SteamCMD and waits for it.
    pub(super) fn wait_for_steamcmd(self: &Arc<Self>) {
        if crate::roots::test_run() || self.has_steamcmd() {
            return;
        }
        let (sender, receiver) = std::sync::mpsc::channel();
        self.setup_steamcmd(move |ready| {
            let _ = sender.send(ready);
        });
        let _ = receiver.recv();
        // Someone else's download may have been the one under way.
        while self.steamcmd_setup.load(Ordering::Acquire) {
            thread::sleep(Duration::from_secs(1));
        }
    }

    /// Downloads a missing SteamCMD, then carries on with what needed it.
    /// Returns whether `then` can still run: false when nothing will be downloaded, so the caller
    /// doesn't say its work is on the way.
    pub(crate) fn fetch_steamcmd(self: &Arc<Self>, then: impl FnOnce(&Arc<Self>) + Send + 'static) -> bool {
        // Tests never download anything.
        if crate::roots::test_run() {
            self.toast("Set up SteamCMD first, under App settings");
            return false;
        }
        // Checked and claimed in one step: a download already under way would drop this work when it
        // ends, so only a request that starts the download promises it.
        let engine = self.clone();
        let started = self.start_steamcmd_setup(move |ready| {
            if ready && engine.has_steamcmd() {
                then(&engine);
            }
        });
        if started {
            self.toast("Downloading SteamCMD first");
        }
        started
    }

    /// Whether an update of the server with this id is waiting, running, or waiting for SteamCMD.
    pub(crate) fn update_pending(&self, expected: &str) -> bool {
        let config = self.config();
        let Some(index) = config.servers.iter().position(|s| s.endpoint == expected) else {
            return false;
        };
        let live = self.live();
        live.get(index).is_some_and(|l| l.state.is_steam_job())
            || lock(&self.queue)
                .iter()
                .any(|queued| matches!(queued, Queued::Update(i, _) | Queued::UpdateStart(i, _) if *i == index))
            || self.steamcmd_setup.load(Ordering::Relaxed)
    }

    /// Auto update's way to the same thing, which happens with nobody watching.
    pub(crate) fn fetch_steamcmd_once(self: &Arc<Self>) {
        if !self.steamcmd_tried.swap(true, Ordering::Relaxed) {
            // Checks that found no SteamCMD wait their full interval; once it is here, they are due again.
            self.fetch_steamcmd(|engine| {
                for entry in engine.live().iter_mut() {
                    entry.last_update_check = None;
                }
            });
        }
    }

    /// Installs or updates, waiting behind any update already running.
    pub fn update(self: &Arc<Self>, index: usize, validate: bool) {
        let _ = self.update_as(index, None, validate, None);
    }

    /// As `switch_to_public` for a host route: says why it was refused, and tells `done` whether the switch
    /// finished once it ends.
    pub(crate) fn switch_to_public_as(
        self: &Arc<Self>,
        index: usize,
        expected: &str,
        done: mpsc::Sender<bool>,
        auth: Option<RestartAuth>,
    ) -> Result<(), String> {
        self.refuse_on_client_copy()?;
        self.reserve_update(index, Some(expected), false, vec![done], steam::BranchUpdate::SwitchToPublic, auth)
            .map(|_| ())
    }

    pub fn switch_to_public(self: &Arc<Self>, index: usize, expected: &str) {
        if let Err(error) = self.reserve_update(index, Some(expected), false, Vec::new(), steam::BranchUpdate::SwitchToPublic, None) {
            self.toast_error(error);
        }
    }

    /// As `update`, only on the server `expected` names, checked in the same hold as the update is
    /// reserved or queued. Says whether it began, waits its turn, or was refused. An update that began
    /// now sends whether it finished to `done` when it ends, so the caller hears about this job and
    /// not whatever the server is doing when it looks.
    pub(crate) fn update_as(
        self: &Arc<Self>,
        index: usize,
        expected: Option<&str>,
        validate: bool,
        done: Option<mpsc::Sender<bool>>,
    ) -> Result<Outcome, String> {
        self.update_as_authorized(index, expected, validate, done, None)
    }

    pub(crate) fn update_as_authorized(
        self: &Arc<Self>,
        index: usize,
        expected: Option<&str>,
        validate: bool,
        done: Option<mpsc::Sender<bool>>,
        auth: Option<RestartAuth>,
    ) -> Result<Outcome, String> {
        self.refuse_on_client_copy()?;
        self.update_queued_authorized(index, expected, validate, done.into_iter().collect(), auth)
    }

    #[cfg(test)]
    pub(crate) fn update_queued(
        self: &Arc<Self>,
        index: usize,
        expected: Option<&str>,
        validate: bool,
        done: Vec<mpsc::Sender<bool>>,
    ) -> Result<Outcome, String> {
        self.update_queued_authorized(index, expected, validate, done, None)
    }

    /// The queue's turn for an update of the server it was queued for. `done` includes those who asked
    /// for it while another job ran, taken off the waiting list as it came off the queue, so they hear
    /// this job's result and never that of a job that was already running when they asked.
    /// Refused updates report failure to their waiters immediately.
    pub(crate) fn update_queued_authorized(
        self: &Arc<Self>,
        index: usize,
        expected: Option<&str>,
        validate: bool,
        done: Vec<mpsc::Sender<bool>>,
        auth: Option<RestartAuth>,
    ) -> Result<Outcome, String> {
        let result = self.reserve_update(index, expected, validate, done.clone(), steam::BranchUpdate::Keep, auth);
        if result.is_err() {
            for waiter in done {
                let _ = waiter.send(false);
            }
        }
        result
    }

    fn reserve_update(
        self: &Arc<Self>,
        index: usize,
        expected: Option<&str>,
        validate: bool,
        done: Vec<mpsc::Sender<bool>>,
        selection: steam::BranchUpdate,
        auth: Option<RestartAuth>,
    ) -> Result<Outcome, String> {
        let Some(server) = self.server(index) else {
            return Err("That server is gone".into());
        };
        if expected.is_some_and(|id| id != server.endpoint) {
            return Err(LIST_MOVED.into());
        }
        if let Some(grant) = &auth {
            grant.check().inspect_err(|reason| grant.notify_denied(reason))?;
        }
        if !self.has_folder(&server) {
            return Err(format!("Choose an install folder for {} first", server.name));
        }
        let up = matches!(self.state_of(index), Some(State::Starting | State::Running | State::Stopping));
        if !up && !self.has_steamcmd() {
            // The download under way can be another server's. An update waits for either in the queue, where it shows
            // and can be cancelled.
            let fetching = if selection == steam::BranchUpdate::Keep {
                if self.steamcmd_setup.load(Ordering::Acquire) || self.fetch_steamcmd(|_| {}) {
                    return self.line_up_update(index, &server, validate, done, auth, UpdateWait::SteamCmd);
                }
                false
            } else {
                // The list of servers can change during the download.
                self.fetch_steamcmd(move |engine| {
                    if engine.same_server(index, &server) {
                        if let Err(error) = engine.reserve_update(index, Some(&server.endpoint), false, done.clone(), selection, auth) {
                            for waiter in done {
                                let _ = waiter.send(false);
                            }
                            engine.toast_error(error);
                        }
                    }
                })
            };
            return if fetching {
                Ok(Outcome::Queued)
            } else {
                Err("SteamCMD isn't ready yet, so the update didn't start. Try again once it is set up.".into())
            };
        }
        // Looked up before the locks, as a sleeping drive can take a while to answer.
        let state = steam_state(&server);
        {
            // Removing a server takes these in this order, so the list can't shift in between.
            let config = expected.map(|_| self.config());
            if config
                .as_ref()
                .is_some_and(|config| config.servers.get(index).is_none_or(|s| s.endpoint != server.endpoint))
            {
                return Err(LIST_MOVED.into());
            }
            let mut live = self.live();
            // Its turn would only be refused, long after whoever asked was told it waits.
            let up = live
                .get(index)
                .is_some_and(|entry| matches!(entry.state, State::Starting | State::Running | State::Stopping));
            // Update all tries another installation first, and this one's update waits for it in the queue.
            let waits_for_first = selection == steam::BranchUpdate::Keep && self.held_for_first(&server.endpoint);
            if !up && (waits_for_first || live.iter().any(|l| l.state.is_steam_job())) {
                if selection == steam::BranchUpdate::SwitchToPublic {
                    return Err("Wait for the current Steam update to finish before switching branches.".into());
                }
                drop(live);
                drop(config);
                let why = if waits_for_first { UpdateWait::First } else { UpdateWait::Current };
                return self.line_up_update(index, &server, validate, done, auth, why);
            }
            let Some(entry) = live.get_mut(index) else {
                return Err("That server is gone".into());
            };
            if entry.state != State::Stopped || entry.backing_up || entry.writing_settings {
                drop(live);
                drop(config);
                let line = "Stop the server, and let its backup finish, before updating";
                #[cfg(test)]
                if let Some(log) = auto_update_tests::DURING_REFUSAL_LOG.take() {
                    log(self);
                }
                write_app_log(&server.name, line);
                {
                    let config = self.config();
                    if config.servers.get(index).is_some_and(|stored| stored.endpoint == server.endpoint) {
                        if let Some(entry) = self.live().get_mut(index) {
                            entry.note(line);
                        }
                    }
                }
                let message = format!("Stop {} and let its backup finish before updating it", server.name);
                self.toast(message.clone());
                return Err(message);
            }
            entry.state = state;
            entry.job = Some(Job::new("Getting ready"));
            entry.cancel_job = Arc::new(AtomicBool::new(false));
        }
        let engine = self.clone();
        thread::spawn(move || {
            let finished = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                engine.run_update_job(index, &server, validate, selection, auth.as_ref()).1
            }))
            .unwrap_or_else(|_| {
                engine.job_panicked(index);
                false
            });
            // Only those bound to this job hear its result.
            for waiter in done {
                let _ = waiter.send(finished);
            }
        });
        Ok(Outcome::Started)
    }

    /// Puts an update that can't begin yet in the queue, with whoever waits on it, and says what it waits for.
    fn line_up_update(
        &self,
        index: usize,
        server: &Server,
        validate: bool,
        done: Vec<mpsc::Sender<bool>>,
        auth: Option<RestartAuth>,
        why: UpdateWait,
    ) -> Result<Outcome, String> {
        let waiting = {
            let config = self.config();
            if config.servers.get(index).is_none_or(|s| s.endpoint != server.endpoint) {
                return Err(LIST_MOVED.into());
            }
            // Auto update asks again each pass, and one wait in the queue is enough.
            // A file check asked for while an update waits turns that update into one.
            let mut queue = lock(&self.queue);
            // A second operator may observe an existing job, but cannot upgrade it
            // to a file check using the original requester's authority.
            if auth.is_some() && validate && queue.iter().any(|job| matches!(job, Queued::Update(i, false) if *i == index)) {
                return Err("An update is already queued. Wait for it to finish before checking files.".into());
            }
            // The queue keeps only the place, so whoever asked waits under the id until the queue's
            // turn for it binds them to the job that runs then. They wait in the same hold as the
            // job is queued (queue, then waiters), so neither its turn nor a sweep for called-off
            // updates can see one without the other.
            lock(&self.update_waiters).extend(done.into_iter().map(|waiter| (server.endpoint.clone(), waiter)));
            let waiting = queue_update(&mut queue, index, validate);
            if !waiting {
                let mut grants = lock(&self.update_auth);
                if let Some(auth) = auth {
                    grants.insert(server.endpoint.clone(), auth);
                } else {
                    grants.remove(&server.endpoint);
                }
            }
            waiting
        };
        // Update all put it in line itself, so a press later is the first to hear what it waits for.
        if !waiting || why == UpdateWait::First {
            let name = &server.name;
            let (note, toast) = match why {
                UpdateWait::Current => (
                    "Waiting for the current update to finish",
                    format!("{name} will update after the current one finishes"),
                ),
                UpdateWait::First => (
                    "Waiting for the first installation of Update all to come up",
                    format!("{name} will update once the first installation of Update all is up"),
                ),
                UpdateWait::SteamCmd => (
                    "Waiting for SteamCMD to finish downloading",
                    format!(
                        "{name} will {} once SteamCMD is downloaded",
                        if server.installed() { "update" } else { "install" }
                    ),
                ),
            };
            self.note(index, note);
            self.toast(toast);
        }
        Ok(Outcome::Queued)
    }

    /// After a failed SteamCMD download the updates waiting for it can't begin, so each is called off and says so.
    fn drop_updates_without_steamcmd(&self) {
        if self.has_steamcmd() {
            return;
        }
        let mut dropped = Vec::new();
        {
            let config = self.config();
            lock(&self.queue).retain(|queued| {
                let Queued::Update(index, _) = *queued else { return true };
                dropped.extend(config.servers.get(index).map(|s| (index, s.clone())));
                false
            });
        }
        self.drop_orphan_waiters();
        for (index, server) in dropped {
            let Some(index) = self.place_of(index, &server.endpoint) else {
                continue;
            };
            let (done, again) = if server.installed() {
                ("updated", "Update")
            } else {
                ("installed", "Install")
            };
            self.fail(
                Some(index),
                &format!("It wasn't {done}, as SteamCMD couldn't be downloaded. Choose {again} to try again."),
            );
        }
    }

    /// Everyone waiting on a queued update of the server with this id, taken off the waiting list.
    pub(crate) fn take_waiters(&self, endpoint: &str) -> Vec<mpsc::Sender<bool>> {
        let mut waiters = lock(&self.update_waiters);
        let (mine, others) = std::mem::take(&mut *waiters).into_iter().partition(|(id, _)| id == endpoint);
        *waiters = others;
        mine.into_iter().map(|(_, done)| done).collect()
    }

    /// Gives those who asked for an update restart's update a new ticket, for the `Queued::UpdateStart` about to
    /// be queued with it, in the same queue hold. 0, which nobody holds, when there are none.
    pub(super) fn hand_off_restart_waiters(&self, done: Vec<mpsc::Sender<bool>>) -> u64 {
        if done.is_empty() {
            return 0;
        }
        let mut waiters = lock(&self.restart_waiters);
        waiters.next += 1;
        let ticket = waiters.next;
        waiters.waiting.extend(done.into_iter().map(|done| (ticket, done)));
        ticket
    }

    /// Tells those holding these tickets that their update won't run. Called with the queue held, in the
    /// same step that takes their entries out of line, so nobody sees the line without them first.
    pub(super) fn call_off_tickets(&self, tickets: impl IntoIterator<Item = u64>) {
        for ticket in tickets {
            for done in self.take_restart_waiters(ticket) {
                let _ = done.send(false);
            }
        }
    }

    /// Those holding this ticket, taken off the list, as its `Queued::UpdateStart` leaves the queue.
    pub(crate) fn take_restart_waiters(&self, ticket: u64) -> Vec<mpsc::Sender<bool>> {
        if ticket == 0 {
            return Vec::new();
        }
        let mut waiters = lock(&self.restart_waiters);
        let (mine, others) = std::mem::take(&mut waiters.waiting)
            .into_iter()
            .partition(|(held, _)| *held == ticket);
        waiters.waiting = others;
        mine.into_iter().map(|(_, done)| done).collect()
    }

    /// Puts an older build over a stopped server's files, after a backup. `manifest` has been checked.
    pub fn rollback(self: &Arc<Self>, index: usize, manifest: String, stop_auto_update: bool) {
        let Some(server) = self.server(index) else { return };
        if !self.has_folder(&server) {
            return;
        }
        if !self.has_steamcmd() {
            self.fetch_steamcmd(move |engine| {
                if engine.same_server(index, &server) {
                    engine.rollback(index, manifest, stop_auto_update);
                }
            });
            return;
        }
        let state = steam_state(&server);
        {
            let mut live = self.live();
            if live.iter().any(|l| l.state.is_steam_job()) {
                drop(live);
                self.toast("Wait for the current update to finish, then roll back");
                return;
            }
            let Some(entry) = live.get_mut(index) else { return };
            if entry.state != State::Stopped || entry.backing_up || entry.writing_settings {
                drop(live);
                self.toast(format!("Stop {} and let its backup finish before rolling it back", server.name));
                return;
            }
            entry.state = state;
            entry.job = Some(Job::new("Backing up first"));
            entry.cancel_job = Arc::new(AtomicBool::new(false));
        }
        let engine = self.clone();
        self.spawn_job(index, move || {
            #[cfg(test)]
            tests::trip(&server.endpoint);
            let cancel = engine
                .live()
                .get(index)
                .map_or_else(|| Arc::new(AtomicBool::new(true)), |entry| entry.cancel_job.clone());
            // Every profile on the install runs the files a rollback replaces, so all of them are held.
            let held = match engine.hold_install(index) {
                Ok(held) => Sharing { engine: &engine, held },
                Err(error) => {
                    let message = format!("{} was not rolled back. {error}", server.name);
                    engine.toast(message.clone());
                    engine.note(index, message);
                    engine.set_stopped(index);
                    return;
                }
            };
            // Held until the files are at rest, so no plugin change runs beside rollback.
            // Nothing has been touched yet, so an unfinished plugin change refuses the rollback.
            let plugin_store = match removal::plugin_store_guard(&server) {
                Ok(store) => store,
                Err(reason) => {
                    let message = format!("{} was not rolled back. {reason}", server.name);
                    engine.fail(Some(index), &message);
                    engine.set_stopped(index);
                    return;
                }
            };
            if let Err(reason) = engine.protect_install(index, &server, &held, false) {
                drop(plugin_store);
                let message = format!("{} was not rolled back, as the backup before it failed. {reason}", server.name);
                engine.toast(message.clone());
                engine.note(index, message);
                engine.set_stopped(index);
                return;
            }
            engine.set_job(index, Job::new("Downloading the older version"));
            // SteamCMD's download folder is cleared, so it must hold none of these.
            let (steamcmd, retries) = {
                let config = engine.config();
                (PathBuf::from(config.steamcmd_path.clone()), config.update_retries)
            };
            // Read afresh before each clearing, as servers can be added or moved meanwhile. The
            // settings are copied out first, as working out a launch line can look at the disk.
            let watched = engine.clone();
            let protected = move || {
                let (servers, cache) = {
                    let config = watched.config();
                    (config.servers.clone(), config.update_cache())
                };
                servers.iter().flat_map(data_folders).chain([cache]).collect::<Vec<PathBuf>>()
            };
            let (noted, staged) = (engine.clone(), engine.clone());
            // The rollback's copy marks the install before it replaces anything and unmarks it only if it
            // replaced nothing, and only a whole rollback ends it otherwise, so a copy that failed partway,
            // or the app closing meanwhile, keeps it from starting.
            let result = steam::rollback(
                &steamcmd,
                server.folder.as_ref(),
                protected,
                &manifest,
                retries,
                &cancel,
                |line| noted.steam_line(index, line),
                |stage| staged.apply_stage(index, stage),
            );
            let plugin_drift = check_plugin_store_after(&server, plugin_store);
            let message = match &result {
                Ok(()) => format!("{} was rolled back to manifest {manifest}", server.name),
                Err(_) if cancel.load(Ordering::Relaxed) => "Rollback cancelled".to_string(),
                Err(error) => format!("Rollback failed: {error}"),
            };
            // Every profile on this install now runs the older build, which no build id says, so each keeps
            // the manifest until an update puts the latest back. Auto update stays off for all of them, as
            // any one updating would undo the rollback for the rest.
            if result.is_ok() && engine.same_server(index, &server) {
                let on_it = engine.on_install(&server.folder);
                let mut config = engine.config();
                for i in on_it {
                    if let Some(stored) = config.servers.get_mut(i) {
                        stored.rollback_manifest.clone_from(&manifest);
                        stored.auto_update &= !stop_auto_update;
                    }
                }
                drop(config);
                engine.save();
            }
            let message = if result.is_err() && steam::needs_repair(Path::new(&server.folder)) {
                format!("{message}. Its files were only partly replaced, so update it or check its files before starting.")
            } else {
                message
            };
            if result.is_err() && !cancel.load(Ordering::Relaxed) {
                engine.fail(Some(index), &message);
            } else if plugin_drift.is_none() {
                engine.toast(message.clone());
                engine.note(index, message);
            } else {
                engine.note(index, message);
            }
            if let Some(why) = plugin_drift {
                engine.fail(Some(index), &format!("Review Server plugins before starting. {why}"));
            }
            // The whole older version is in place, so the install is one version again. Ended before the
            // server can be started again, so nothing waits on a mark about to go.
            if result.is_ok() {
                engine.install_whole(&server.folder);
            }
            engine.set_stopped(index);
            // The others go back only now, with `live` let go, as giving them back takes it.
            drop(held);
        });
    }

    /// Backs up stopped servers whose update waits in line behind another job, a few at once, so most of a
    /// turn is no longer its own backup. Nothing is stopped for it.
    pub(crate) fn back_up_ahead(self: &Arc<Self>) {
        // Don't spend a start's one attempt before the first update has learnt
        // Steam's target. The worker checks the actual branch off the supervisor.
        let builds_known = self.backup_builds_known();
        let begun = {
            let config = self.config();
            let mut live = self.live();
            if !self.queue_busy.load(Ordering::Relaxed) && !live.iter().any(|entry| entry.state.is_steam_job()) {
                return; // The next one's turn is now.
            }
            let queue = lock(&self.queue);
            let mut room = UPDATE_BACKUPS.saturating_sub(
                live.iter()
                    .filter(|entry| entry.update_backup.as_ref().is_some_and(|b| b.done.is_none()))
                    .count(),
            );
            let mut begun = Vec::new();
            for queued in queue.iter() {
                if room == 0 {
                    break;
                }
                let Some((server, entry)) = config.servers.get(queued.index()).zip(live.get_mut(queued.index())) else {
                    continue;
                };
                let automatic = match queued {
                    Queued::Update(..) | Queued::UpdateStart(..) => false,
                    Queued::Start(_) if builds_known && config.update_on_start_all && server.auto_update => true,
                    _ => continue,
                };
                let tried = entry.update_backup.as_ref().is_some_and(|b| b.run == entry.run_generation);
                let free = entry.state == State::Stopped && entry.free_of_file_work();
                if tried || !free || server.folder.trim().is_empty() {
                    continue;
                }
                room -= 1;
                entry.backing_up = true;
                entry.update_backup = Some(UpdateBackup::begun(entry.run_generation));
                begun.push((queued.index(), server.clone(), automatic));
            }
            begun
        };
        for (index, server, automatic) in begun {
            let engine = self.clone();
            thread::spawn(move || {
                // A panic counts as no backup, so the update makes its own.
                let made = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| engine.update_backup_of(index, &server, automatic)))
                    .unwrap_or(None);
                // A Steam answer can expire between dispatch and the branch check.
                // Allow another attempt only after fresh metadata is available.
                let expired = automatic && made.is_none() && !engine.backup_builds_known();
                // A server being backed up can't be removed, nor one before it, so this is still its place.
                if let Some(entry) = engine.live().get_mut(index) {
                    entry.backing_up = false;
                    if expired {
                        entry.update_backup = None;
                    } else if let Some(backup) = &mut entry.update_backup {
                        backup.done = Some(made);
                    }
                }
            });
        }
    }

    fn backup_builds_known(&self) -> bool {
        self.cached_build_for("public").is_some()
            || lock(&self.steam_app_info)
                .as_ref()
                .is_some_and(|(at, _)| at.elapsed() < crate::supervise::BUILD_FRESH)
    }

    /// An early archive can prune old backups, so leave uncertain builds and
    /// guarded requests to their normal turn. Never ask Steam from a backup.
    fn queued_start_needs_backup(&self, index: usize, server: &Server) -> bool {
        let folder = Path::new(&server.folder);
        let Ok((branch, _)) = steam::update_branch(folder, steam::BranchUpdate::Keep) else {
            return false;
        };
        let Some(latest) = self.cached_build_for(&branch) else {
            return false;
        };
        let behind = steam::installed_build(folder)
            .and_then(|id| id.parse::<u64>().ok())
            .zip(latest.parse::<u64>().ok())
            .is_some_and(|(installed, target)| installed > 0 && installed < target);
        if !behind || self.update_waits(server) || !self.automatic_steam_allowed(server, &branch, Some(&latest)) {
            return false;
        }
        // The queue and settings may have changed while the disk was busy.
        let config = self.config();
        let Some(current) = config.servers.get(index) else { return false };
        config.update_on_start_all
            && current.auto_update
            && current.endpoint == server.endpoint
            && current.folder == server.folder
            && current.steam_auto_branch == server.steam_auto_branch
            && current.rollback_manifest.is_empty()
            && self.launch_hold(current).is_none()
            && !launch::alt_save_unusable(&current.extra_args)
            && self.peek_restart_auth(&current.endpoint).is_none()
            && lock(&self.queue).iter().any(|job| matches!(job, Queued::Start(i) if *i == index))
    }

    fn update_backup_of(&self, index: usize, server: &Server, automatic: bool) -> Option<PreparedBackup> {
        // An update of another profile on the install holds this one, and would wait for its backup.
        if !server.installed() || !server.saves_dir().is_dir() || self.on_install(&server.folder).len() > 1 {
            return None;
        }
        let profile = self
            .backup_profile(index, &server.endpoint)
            .map_err(|why| self.note(index, why))
            .ok()?;
        let _files = Self::backup_file_claim(&profile)
            .map_err(|why| self.note(index, why.to_string()))
            .ok()?;
        if automatic && (profile.folder != server.folder || !self.queued_start_needs_backup(index, &profile)) {
            return None;
        }
        let _turn = self.backup_line.enter(false, &profile.endpoint, || false);
        let saves = profile.saves_dir();
        let files = saved_files(&saves)?;
        let made = self.backup_picked(index, &profile, false, true, false, true, None)?;
        let meta = fs::metadata(&made.path).ok()?;
        Some(PreparedBackup {
            archive: made.path,
            size: meta.len(),
            modified: meta.modified().ok()?,
            saves,
            files,
        })
    }

    /// Whether the backup made while this server's update waited still holds its saves as they are. Counts once.
    fn backed_up_ahead(&self, index: usize, server: &Server) -> bool {
        let made = self.live().get_mut(index).and_then(|entry| {
            let run = entry.run_generation;
            entry.update_backup.take().filter(|b| b.run == run).and_then(|b| b.done.flatten())
        });
        made.is_some_and(|made| {
            made.saves == server.saves_dir()
                && fs::metadata(&made.archive)
                    .is_ok_and(|meta| meta.is_file() && meta.len() == made.size && meta.modified().ok() == Some(made.modified))
                && saved_files(&made.saves).is_some_and(|now| now == made.files)
        })
    }

    /// Steam changes the binaries used by every held profile. Protect their saves even when
    /// repairing an install whose executable is missing.
    fn protect_install(&self, index: usize, server: &Server, held: &[usize], reuse: bool) -> Result<(), String> {
        for i in std::iter::once(index).chain(held.iter().copied()) {
            let profile = self.server(i).ok_or(LIST_CHANGED)?;
            if i == index && (profile.endpoint != server.endpoint || profile.folder != server.folder) {
                return Err(INSTALL_MOVED.into());
            }
            if !saves_to_back_up(&profile)? {
                continue;
            }
            if reuse && profile.safe_map() && self.backed_up_ahead(i, &profile) {
                self.note(i, "Using the backup made while its update waited, as nothing has changed since");
                continue;
            }
            self.set_job(index, Job::new("Backing up first"));
            self.back_up_for_update(i, &profile)?;
        }
        Ok(())
    }

    fn back_up_for_update(&self, index: usize, profile: &Server) -> Result<(), String> {
        if self.backup_before_update(index, profile) {
            return Ok(());
        }
        // The check that shows this covers the one about the drive, so it says why itself. The room an earlier backup
        // lacked says nothing about one that failed for another reason.
        let no_room = self.live().get_mut(index).and_then(|entry| {
            let fault = std::mem::take(&mut entry.backup_problem);
            entry.no_room.clone().filter(|_| fault == BackupFault::NoRoom)
        });
        Err(match no_room {
            Some(no_room) => format!("{no_room}."),
            None => format!("Check the backup settings and console for {}.", profile.name),
        })
    }

    /// Once the safety backup before an update failed, the next one is first tried with the servers still up, so a drive
    /// that is still full doesn't send the players off again. False when the update has to wait.
    fn backup_works_again(&self, server: &Server) -> bool {
        let on_it = self.on_install(&server.folder);
        let failed = {
            let live = self.live();
            on_it
                .iter()
                .copied()
                .find(|i| live.get(*i).is_some_and(|entry| entry.update_backup_failed.is_some()))
        };
        let Some(failed) = failed else { return true };
        // The pass before this one may still be at it, and another round would only push out older backups.
        if on_it
            .iter()
            .any(|&i| self.live().get(i).is_some_and(|entry| !entry.free_of_file_work()))
        {
            return false;
        }
        let made = on_it.iter().try_for_each(|&i| {
            let profile = self.server(i).ok_or(LIST_CHANGED)?;
            if !saves_to_back_up(&profile)? {
                return Ok(());
            }
            match self.live().get_mut(i).filter(|entry| entry.free_of_file_work()) {
                Some(entry) => entry.backing_up = true,
                None => return Err(String::new()),
            }
            let _done = self.clear_when_dropped(i, &profile.endpoint, |entry| entry.backing_up = false);
            self.back_up_for_update(i, &profile)
        });
        let Err(reason) = made else { return true };
        // Its files are in use or the list changed, which says nothing about the backup. The next pass looks again.
        if reason.is_empty() || reason == LIST_CHANGED {
            return false;
        }
        self.note(
            failed,
            format!("The safety backup failed again, so the update waits and the server stays up. {reason}"),
        );
        self.put_off_update(on_it);
        if let Some(entry) = self.live().get_mut(failed) {
            // The same trouble keeps its time, and with that its row. A backup that worked since had ended it.
            let newest = entry.newest_backup.flatten();
            let since = entry.update_backup_failed.as_ref().map(|(at, _)| *at);
            let since = since.filter(|at| newest.is_none_or(|newest| newest <= *at));
            entry.update_backup_failed = Some((since.unwrap_or_else(Local::now), reason));
        }
        false
    }

    /// Runs a job of the server at `index`, whose state is set, on a thread of its own. Whatever happens it
    /// gives the server back.
    pub(super) fn spawn_job(self: &Arc<Self>, index: usize, work: impl FnOnce() + Send + 'static) {
        if let Err(why) = self.refuse_on_client_copy() {
            self.toast_error(why);
            return;
        }
        let engine = self.clone();
        thread::spawn(move || {
            if std::panic::catch_unwind(std::panic::AssertUnwindSafe(work)).is_err() {
                engine.job_panicked(index);
            }
        });
    }

    /// Gives back a server whose job ended in a panic. Left as it is, its state would hold up every update.
    fn job_panicked(&self, index: usize) {
        // A server at work can't be removed, nor one before it, so this is still its place.
        self.set_stopped(index);
        self.fail(Some(index), "The task stopped unexpectedly");
    }

    /// Ends a job: the server is stopped, with no job shown.
    pub(super) fn set_stopped(&self, index: usize) {
        if let Some(entry) = self.live().get_mut(index) {
            entry.state = State::Stopped;
            entry.job = None;
        }
    }

    /// Ends the partly-updated hold for every profile on this install, once an update, file check or
    /// rollback has put all of it in place.
    pub(super) fn install_whole(&self, folder: &str) {
        // A mark that can't be removed keeps every start held back, which a later repair can end.
        if let Err(error) = steam::clear_repair(Path::new(folder)) {
            write_app_log(
                "app",
                &format!("The repair mark in {folder} couldn't be removed, so servers there can't start yet: {error}"),
            );
        }
        let on_it = self.on_install(folder);
        let mut live = self.live();
        for i in on_it {
            if let Some(entry) = live.get_mut(i) {
                entry.partly_updated = false;
                entry.update_failed = false;
                if entry.update_backup_failed.take().is_some() {
                    entry.line_stopped = None;
                }
                entry.api_wait = None;
            }
        }
    }

    /// Records whether the shared download at `cache` was just fetched or checked with Steam's file check,
    /// for the build it holds now.
    pub(super) fn note_cache_checked(&self, cache: &Path, checked: bool) {
        let build = checked.then(|| steam::installed_build(cache));
        *lock(&self.cache_validated) = build.map(|build| (cache.to_path_buf(), build));
    }

    pub(super) fn remember_download(&self, cache: &Path) {
        let build = steam::installed_build(cache);
        *lock(&self.cache_downloaded) = build.map(|id| (cache.to_owned(), id, Instant::now()));
    }

    pub(super) fn downloaded_at(&self, cache: &Path, build: Option<&str>) -> Option<Instant> {
        lock(&self.cache_downloaded)
            .as_ref()
            .filter(|(path, id, _)| path == cache && Some(id.as_str()) == build)
            .map(|(_, _, at)| *at)
    }

    /// True when the shared download at `cache` is the one last checked, still holding the build it held then.
    pub(super) fn cache_checked(&self, cache: Option<&Path>) -> bool {
        let Some(cache) = cache else { return false };
        let build = steam::installed_build(cache);
        lock(&self.cache_validated)
            .as_ref()
            .is_some_and(|(checked, held)| checked == cache && *held == build)
    }

    /// Every profile that runs from the install at `folder`, by its place in the list.
    pub(super) fn on_install(&self, folder: &str) -> Vec<usize> {
        // Compared with nothing held, as comparing folders can read the disk.
        let folders: Vec<String> = self.config().servers.iter().map(|s| s.folder.clone()).collect();
        folders
            .iter()
            .enumerate()
            .filter(|(_, other)| !other.trim().is_empty() && same_folder(Path::new(other), Path::new(folder)))
            .map(|(i, _)| i)
            .collect()
    }

    /// Counts towards throwing the shared download away only when SteamCMD got as far as its files, with
    /// room left for them: no connection, no SteamCMD or a full drive says nothing against what it holds.
    fn count_cache_result(&self, index: usize, cache: &Path, downloaded: bool, claim: &FileClaim) {
        let reached = self.cache_reached.swap(false, Ordering::Relaxed);
        if !downloaded && (!reached || process::disk_free(cache).is_some_and(|free| free < CACHE_ROOM)) {
            return;
        }
        if cache_needs_reset(&self.cache_failures, downloaded) {
            self.note(index, "The update cache keeps failing, so the next update starts it again");
            thread::sleep(CACHE_RESET_DELAY);
            if let Err(why) = self.remove_cache_if_safe(cache, claim) {
                self.note(index, format!("The update cache was left alone: {why}"));
                return;
            }
            *lock(&self.cache_downloaded) = None;
            self.note_cache_checked(cache, false);
        }
    }

    /// Auto update for a running server. With a shared download the update is fetched first, so
    /// the countdown only starts once it's ready and players are only off for the copy.
    pub(crate) fn update_running_server(self: &Arc<Self>, index: usize, server: &Server, latest: Option<&str>) {
        let branch = steam::installed_branch(server.folder.as_ref());
        if !self.automatic_steam_allowed(server, &branch, latest) {
            return;
        }
        if !self.stage_unasked(index, server, &branch, latest) {
            return;
        }
        // The download can take a long time, and anything may have changed since it began.
        let wanted = self.same_server(index, server)
            && self.server(index).is_some_and(|s| {
                let now = steam::installed_branch(s.folder.as_ref());
                s.auto_update && now == branch && self.automatic_steam_allowed(&s, &now, latest)
            })
            && self.state_of(index) == Some(State::Running);
        if !wanted {
            return;
        }
        // The other profiles on this install run the files the update replaces, so they go down with it,
        // counted down together. One that doesn't update itself keeps the update waiting instead.
        // One whose starts are held isn't stopped for it either, and holds it back for itself the same way.
        if let Some(hold) = self.server(index).and_then(|s| self.launch_hold(&s)) {
            return self.tell_held(
                index,
                &format!("It was left running, as it couldn't be started again: {hold}"),
                true,
                false,
            );
        }
        let Some(others) = self
            .running_update_peers(index, server)
            .into_iter()
            .map(|(i, peer)| {
                let (peer, state) = {
                    let config = self.config();
                    let current = config
                        .servers
                        .get(i)
                        .filter(|s| s.endpoint == peer.endpoint && s.folder == peer.folder)?;
                    (current.clone(), self.state_of(i))
                };
                let auto = peer.auto_update && self.automatic_steam_allowed(&peer, &branch, latest) && self.launch_hold(&peer).is_none();
                Some((i, peer, auto, state))
            })
            .collect::<Option<Vec<_>>>()
        else {
            return;
        };
        let blocking: Vec<String> = others
            .iter()
            .filter(|(_, _, auto, state)| *state == Some(State::Starting) || (!auto && *state == Some(State::Running)))
            .map(|(_, peer, ..)| peer.name.clone())
            .collect();
        if !blocking.is_empty() {
            self.note(
                index,
                format!(
                    "The update waits, as {} runs from the same install. Stop it, or turn its auto update on.",
                    blocking.join(" and ")
                ),
            );
            return;
        }
        let along: Vec<_> = others
            .into_iter()
            .filter(|(_, _, auto, state)| *auto && *state == Some(State::Running))
            .map(|(i, peer, ..)| (i, peer))
            .collect();
        // A backup can take long enough for auto update to be switched off meanwhile.
        if !self.backup_works_again(server) || !self.server(index).is_some_and(|now| now.auto_update) {
            return;
        }
        self.stop_for_running_update(index, server, &along);
    }

    /// Fetches the update the settings ask for ahead of time, where there is a shared download for it. False while
    /// it isn't there, or ArkAPI may not support its game build yet: the server stays on the build it has.
    pub(super) fn stage_unasked(&self, index: usize, server: &Server, branch: &str, latest: Option<&str>) -> bool {
        let Some(cache) = self
            .shared_cache_noted(index)
            .filter(|cache| steam::branch_is_public(branch) && steam::branch_is_public(&steam::installed_branch(cache)))
        else {
            // Without it the new build isn't on this PC before the install itself is replaced, so there is nothing to ask about.
            return true;
        };
        self.fetch_ahead(index, &cache, latest) && self.api_allows_update(index, server, &cache)
    }

    /// Auto update for a stopped server. One that loads plugins is asked about first.
    pub(crate) fn update_stopped_server(self: &Arc<Self>, index: usize, server: &Server, latest: Option<&str>) {
        if self.uses_api(server) {
            let ready = self.stage_unasked(index, server, &steam::installed_branch(server.folder.as_ref()), latest);
            // The download can take a long time, and anything may have changed since it began.
            if !ready || !self.server(index).is_some_and(|now| now.auto_update) || self.state_of(index) != Some(State::Stopped) {
                return;
            }
        }
        let _ = self.update_as(index, Some(&server.endpoint), false, None);
    }

    /// Whether something keeps an update nobody asked for from going in (`Live::update_waits`).
    pub(super) fn update_waits(&self, server: &Server) -> bool {
        let config = self.config();
        let place = config.servers.iter().position(|s| s.endpoint == server.endpoint);
        place.is_some_and(|i| self.live().get(i).is_some_and(|entry| entry.update_waits(&config.servers[i])))
    }

    /// Whether automatic updates still stay off the build the first installation of Update all didn't come up on.
    pub(crate) fn waits_for_first(&self, index: usize, latest: Option<&str>) -> bool {
        let Some(wait) = self.live().get(index).and_then(|entry| entry.first_wait.clone()) else {
            return false;
        };
        if Instant::now() >= wait.until || self.first_got_there(&wait) {
            self.end_first_waits(|_, other| *other == wait);
            return false;
        }
        // Steam's last answer can still be the build from before the one that failed.
        let newer = latest
            .and_then(|latest| latest.parse::<u64>().ok())
            .zip(wait.build.as_deref().and_then(|build| build.parse::<u64>().ok()))
            .is_some_and(|(latest, failed)| latest > failed);
        if newer {
            self.end_first_waits(|held, _| held == index);
        }
        !newer
    }

    /// Ends the waits for the server `endpoint`, which is ready for players, if that is on the build it failed on or a newer one.
    pub(crate) fn first_is_ready(&self, endpoint: &str) {
        let mut waits: Vec<_> = self.live().iter().filter_map(|entry| entry.first_wait.clone()).collect();
        waits.retain(|wait| wait.endpoint == endpoint);
        waits.dedup();
        for wait in waits {
            if self.first_got_there(&wait) {
                self.end_first_waits(|_, other| *other == wait);
            }
        }
    }

    /// Whether nothing waits for the first installation any more: it is up on the build it failed on or a newer one, or
    /// no longer in the list. Reads the disk.
    fn first_got_there(&self, wait: &FirstWait) -> bool {
        let first = {
            let config = self.config();
            let Some(place) = config.servers.iter().position(|s| s.endpoint == wait.endpoint) else {
                return true;
            };
            let ready = |entry: &Live| {
                let said = entry.event_counts[crate::logwatch::Event::Ready.slot()] > 0;
                entry.state == State::Running && (said || entry.has_fresh_roster())
            };
            if !self.live().get(place).is_some_and(ready) {
                return false;
            }
            config.servers[place].clone()
        };
        let folder = Path::new(&first.folder);
        // A rollback leaves Steam's record of the build it replaced.
        if !first.rollback_manifest.is_empty() || steam::needs_repair(folder) {
            return false;
        }
        let Some(failed) = wait.build.as_deref().and_then(|build| build.parse::<u64>().ok()) else {
            return true;
        };
        let now = steam::installed_build(folder).and_then(|build| build.parse::<u64>().ok());
        now.is_some_and(|now| now >= failed)
    }

    /// Ends the waits `over` picks by the server's place, in the settings as well.
    pub(super) fn end_first_waits(&self, over: impl Fn(usize, &FirstWait) -> bool) {
        let kept = {
            let mut config = self.config();
            let mut live = self.live();
            let mut ended = Vec::new();
            for (index, (server, entry)) in config.servers.iter().zip(live.iter_mut()).enumerate() {
                if entry.first_wait.as_ref().is_some_and(|wait| over(index, wait)) {
                    entry.first_wait = None;
                    ended.push(server.endpoint.clone());
                }
            }
            ended.iter().filter(|id| config.held_builds.remove(*id).is_some()).count()
        };
        if kept > 0 {
            self.save();
        }
    }

    fn running_update_peers(&self, index: usize, server: &Server) -> Vec<(usize, Server)> {
        // Keep the endpoint with each path before comparing folders, which can block on disk.
        let peers: Vec<_> = self
            .config()
            .servers
            .iter()
            .enumerate()
            .filter(|(i, peer)| *i != index && !peer.folder.trim().is_empty())
            .map(|(i, peer)| (i, peer.clone()))
            .collect();
        peers
            .into_iter()
            .filter(|(_, peer)| same_folder(Path::new(&peer.folder), Path::new(&server.folder)))
            .collect()
    }

    /// `along` is every running server on the install, as auto update has checked; the others stay down.
    fn stop_for_running_update(self: &Arc<Self>, index: usize, server: &Server, along: &[(usize, Server)]) {
        let mut look = self.look_at_install(index, server);
        let chosen = |i: &usize| along.iter().any(|(member, _)| member == i);
        // A running one auto update didn't choose stays as the others do, and refuses the stop if it is still up.
        let unchosen: Vec<_> = look.along.drain(..).filter(|(i, _)| !chosen(i)).collect();
        look.rest
            .extend(unchosen.into_iter().map(|(i, peer)| (i, peer, Some(State::Running))));
        look.rest.retain(|(i, ..)| !chosen(i));
        look.along = along.to_vec();
        let minutes = along
            .iter()
            .map(|(i, _)| self.update_warning(*i))
            .fold(self.update_warning(index), u32::max);
        let _ = self.stop_for_update(index, server, &look, minutes, UpdateRequest::Automatic, Vec::new(), None);
    }

    /// The servers on `server`'s install: the running ones, and the others with their state, as the settings
    /// list stood before the folders were compared (`InstallLook`). Compares folders, so never under the locks.
    fn look_at_install(&self, index: usize, server: &Server) -> InstallLook {
        // One copy of the profiles gives both the list checked under the locks and the folders compared, so a
        // change and its undoing in between can't leave a server on the install out of both.
        let servers = self.config().servers.clone();
        let list = servers.iter().map(|s| (s.endpoint.clone(), s.folder.clone())).collect();
        // As this copy has it; one that differs from `server` is refused as a moved list when stopped.
        let folder = servers
            .get(index)
            .filter(|s| s.endpoint == server.endpoint)
            .map_or_else(|| server.folder.clone(), |s| s.folder.clone());
        let peers: Vec<_> = servers
            .into_iter()
            .enumerate()
            .filter(|(i, peer)| *i != index && !peer.folder.trim().is_empty())
            .filter(|(_, peer)| same_folder(Path::new(&peer.folder), Path::new(&folder)))
            .collect();
        let (mut along, mut rest) = (Vec::new(), Vec::new());
        for (i, peer) in peers {
            match self.state_of(i) {
                Some(State::Running) => along.push((i, peer)),
                state => rest.push((i, peer, state)),
            }
        }
        InstallLook { list, along, rest }
    }

    /// Counts the running server down, with the running servers on its install (`look.along`), to stop, update
    /// and start again. All of them are checked again and reserved in one hold: if the list of servers changed
    /// since `look`, or any can't be stopped (it isn't running, it couldn't be started again, or with `tool` tools
    /// can't control it), or one of the others on the install isn't as it was, nothing is stopped. Returns the
    /// minutes the stops really count down.
    #[allow(clippy::too_many_arguments)]
    fn stop_for_update(
        self: &Arc<Self>,
        index: usize,
        server: &Server,
        look: &InstallLook,
        minutes: u32,
        request: UpdateRequest,
        done: Vec<mpsc::Sender<bool>>,
        auth: Option<RestartAuth>,
    ) -> Result<u32, String> {
        let tool = request == UpdateRequest::Tool;
        let (along, rest) = (&look.along, &look.rest);
        #[cfg(test)]
        if let Some(before_stop) = auto_update_tests::BEFORE_UPDATE_STOP.take() {
            before_stop();
        }
        let after = After::UpdateRestart;
        let available = (request == UpdateRequest::Automatic).then(|| self.read_start_memory(true));
        let countdown = self.countdown_minutes(minutes, after);
        let mut plan = self.stop_plan((countdown, None), after);
        if let Some(grant) = &auth {
            grant.check().inspect_err(|reason| grant.notify_denied(reason))?;
        }
        plan.update_auth = auth;
        // One on its own is no group, so a stop asked for now may take its countdown's place.
        let group = (!along.is_empty()).then(crate::engine::next_scan_token);
        let changed = |name: &str, state: Option<State>| {
            let now = state.map_or("gone", State::label).to_lowercase();
            format!("{name}, on the same install, is {now} now, so nothing was stopped. Try again.")
        };
        let reserved = {
            // Removing a server takes these in this order, so the list can't shift in between.
            let config = self.config();
            let mut live = self.live();
            let now = |i: usize, s: &Server| {
                config
                    .servers
                    .get(i)
                    .filter(|c| c.endpoint == s.endpoint && c.folder == s.folder)
                    .ok_or_else(|| LIST_MOVED.to_string())
            };
            // Which servers share the install was worked out from this list; any change to it could change that.
            let listed = config.servers.iter().map(|s| (&s.endpoint, &s.folder));
            if !listed.eq(look.list.iter().map(|(id, folder)| (id, folder))) {
                return Err(LIST_MOVED.into());
            }
            let target = now(index, server)?;
            // Whether CLI and MCP access is on at all is the pipe's own check, as it is for every action.
            if tool && !crate::ipc::controls(target) {
                return Err(crate::ipc::NO_LONGER_ALLOWED.into());
            }
            if live.get(index).map(|entry| entry.state) != Some(State::Running) {
                return Err("The server isn't running".into());
            }
            if let Some(hold) = self.launch_hold(target) {
                return Err(format!("It wasn't updated, as it couldn't be started again: {hold}"));
            }
            for (i, peer) in along {
                let current = now(*i, peer)?;
                if tool && !crate::ipc::controls(current) {
                    return Err(crate::ipc::AFFECTS_HIDDEN_SERVER.into());
                }
                match live.get(*i).map(|entry| entry.state) {
                    Some(State::Running) => {
                        if let Some(hold) = self.launch_hold(current) {
                            return Err(format!(
                                "{} runs from the same install and couldn't be started again: {hold}",
                                current.name
                            ));
                        }
                    }
                    state => return Err(changed(&current.name, state)),
                }
            }
            for (i, peer, then) in rest {
                let current = now(*i, peer)?;
                if tool && !crate::ipc::controls(current) {
                    return Err(crate::ipc::AFFECTS_HIDDEN_SERVER.into());
                }
                // Left as it is, so it may only have stopped since, or still be at what it was doing (never up).
                let state = live.get(*i).map(|entry| entry.state);
                let up = matches!(state, Some(State::Running | State::Starting));
                if !(state == Some(State::Stopped) || (state == *then && !up)) {
                    return Err(changed(&current.name, state));
                }
            }
            if let Some(available) = available {
                if !target.auto_update || along.iter().any(|(i, _)| !config.servers[*i].auto_update) {
                    return Err("Automatic updates were switched off before the countdown.".into());
                }
                if !self.automatic_update_window_open(&config, &live, available) {
                    // Another install won the slot during the download. Keep
                    // serving players and retry as soon as the window opens.
                    let retry = Instant::now() + Duration::from_secs(2);
                    live[index].next_update_pass = Some(retry);
                    live[index].next_update_check = Some(retry);
                    return Err("Waiting for another installation to restart.".into());
                }
            }
            let mut reserved = Vec::new();
            for (i, s) in std::iter::once((index, server)).chain(along.iter().map(|(i, s)| (*i, s))) {
                let current = now(i, s)?;
                if self.empty_mod_risk(current) {
                    live[i].note_logged(&current.name, "Warning: this update will restart without the active mods used at the last successful start. Check Mods and backups.");
                }
                let cancel = Arc::new(AtomicBool::new(false));
                let stop = super::stop::reserve_stop(i, current, &mut live[i], &plan, after, &cancel, group);
                reserved.push((i, current.clone(), stop));
            }
            reserved
        };
        let mut done = Some(done);
        for (i, current, stop) in reserved {
            self.launch_stop(i, current, stop, &plan, DEFAULT_REASON, after, done.take().unwrap_or_default());
        }
        // The stops count down in the steps the countdown uses, which is what players get.
        Ok(countdown.map_or(0, schedule::round_countdown))
    }

    /// Updating a running server by hand, as auto update does it: players are warned, it saves and stops
    /// with the other running servers on its install, the install is updated, and they start again.
    /// `minutes` is the countdown, the update warning when None. With `tool`, a server on the install that
    /// tools can't control refuses it. `done` hears whether the update finished; a plan called off first
    /// drops it. Returns the minutes counted down (none when the countdown setting is off), and the names
    /// of the other servers that restart with it.
    pub(crate) fn update_running_as(
        self: &Arc<Self>,
        index: usize,
        expected: &str,
        minutes: Option<u32>,
        tool: bool,
        done: Option<mpsc::Sender<bool>>,
    ) -> Result<(u32, Vec<String>), String> {
        self.update_running_as_authorized(index, expected, minutes, tool, done, None)
    }

    pub(crate) fn update_running_as_authorized(
        self: &Arc<Self>,
        index: usize,
        expected: &str,
        minutes: Option<u32>,
        tool: bool,
        done: Option<mpsc::Sender<bool>>,
        auth: Option<RestartAuth>,
    ) -> Result<(u32, Vec<String>), String> {
        self.refuse_on_client_copy()?;
        let server = self.server(index).filter(|s| s.endpoint == expected).ok_or(LIST_MOVED)?;
        if let Some(hold) = self.launch_hold(&server) {
            return Err(format!("It wasn't updated, as it couldn't be started again: {hold}"));
        }
        // Folders are compared here, outside the locks; `stop_for_update` checks all of it again as it stops them.
        let look = self.look_at_install(index, &server);
        for (_, peer) in &look.along {
            if tool && !crate::ipc::controls(peer) {
                return Err(crate::ipc::AFFECTS_HIDDEN_SERVER.into());
            }
            if let Some(hold) = self.launch_hold(peer) {
                return Err(format!(
                    "{} runs from the same install and couldn't be started again: {hold}",
                    peer.name
                ));
            }
        }
        for (_, peer, state) in &look.rest {
            if tool && !crate::ipc::controls(peer) {
                return Err(crate::ipc::AFFECTS_HIDDEN_SERVER.into());
            }
            if *state != Some(State::Stopped) {
                let now = state.map_or("gone", State::label).to_lowercase();
                return Err(format!(
                    "{} runs from the same install and is {now}. Try again once it is running or stopped.",
                    peer.name
                ));
            }
        }
        let minutes = minutes.unwrap_or_else(|| {
            look.along
                .iter()
                .map(|(i, _)| self.update_warning(*i))
                .fold(self.update_warning(index), u32::max)
        });
        let request = if tool { UpdateRequest::Tool } else { UpdateRequest::Operator };
        let counted = self.stop_for_update(index, &server, &look, minutes, request, done.into_iter().collect(), auth)?;
        Ok((counted, look.along.into_iter().map(|(_, peer)| peer.name).collect()))
    }

    /// Runs `hook` on this thread as the next update of a running server is about to take the locks.
    #[cfg(test)]
    pub(crate) fn before_update_stop(hook: Box<dyn FnOnce()>) {
        auto_update_tests::BEFORE_UPDATE_STOP.replace(Some(hook));
    }

    /// The minutes players are warned before a restart for an update.
    pub(crate) fn update_warning(&self, index: usize) -> u32 {
        self.server(index)
            .and_then(|s| s.update_warn_minutes)
            .unwrap_or_else(|| self.restart_countdown())
    }

    /// True once the shared download holds the update. Busy just means trying at the next check.
    pub(crate) fn fetch_ahead(&self, index: usize, cache: &Path, latest: Option<&str>) -> bool {
        self.stage_download(index, cache, latest) == DownloadStage::Ready
    }

    pub(super) fn stage_download(&self, index: usize, cache: &Path, latest: Option<&str>) -> DownloadStage {
        if !keeps_public(cache) || self.stale_steam_target(cache, "public", latest) {
            return DownloadStage::Retry;
        }
        let Ok(claim) = self.cache_claim(cache) else {
            return DownloadStage::Busy;
        };
        let (steamcmd, retries, validate, endpoint) = {
            let config = self.config();
            (
                PathBuf::from(config.steamcmd_path.clone()),
                config.update_retries,
                config.always_validate,
                config.servers.get(index).map(|server| server.endpoint.clone()),
            )
        };
        // With every file to be checked, a download not checked this session is checked now, ahead of the stop.
        let (_, recheck, _) = update_checks(false, validate, false, validate && self.cache_checked(Some(cache)));
        // A recent but unconfirmed download must never be the reason to stop a running game.
        if latest.is_some()
            && can_reuse_download(None, steam::installed_build(cache).as_deref(), latest, recheck)
            && self.verified_shared_download(cache)
        {
            return DownloadStage::Ready;
        }
        if self.live().iter().any(|l| l.state.is_steam_job()) || self.cache_busy.swap(true, Ordering::AcqRel) {
            return DownloadStage::Busy;
        }
        self.note(index, "Downloading the update ahead of time");
        self.fetch_cancel.store(false, Ordering::Relaxed);
        *lock(&self.fetch_began) = Some(Instant::now());
        // A panic counts as a failed download, so `cache_busy` is always given back.
        let fetched = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            self.cache_reached.store(false, Ordering::Relaxed);
            steam::update_marked_for(
                &steamcmd,
                cache,
                validate,
                retries,
                &self.fetch_cancel,
                steam::BranchUpdate::Keep,
                self.recent_public_release(),
                |line| self.note_reached(&line),
            )
            .0
        }))
        .unwrap_or_else(|_| Err(io::Error::other("the download stopped unexpectedly")));
        let overdue = lock(&self.fetch_began).take().is_some_and(|began| began.elapsed() > FETCH_LIMIT);
        let cancelled = self.fetch_cancel.load(Ordering::Relaxed);
        // SteamCMD runs here have a limit of 15 minutes.
        // A SteamCMD that got stuck says nothing against the download, so it never counts towards throwing it away.
        let stale = self.remember_stale_steam_target(cache, &fetched);
        let hung = fetched.as_ref().is_err_and(steam::hung);
        let problem = match fetched {
            Ok(()) if steam::download_complete(cache) => None,
            Ok(()) => Some("the download from Steam didn't finish".to_string()),
            Err(error) => Some(error.to_string()),
        };
        if problem.is_none() {
            self.clear_stale_steam_target(cache);
            self.remember_download(cache);
            self.note_cache_checked(cache, validate);
            self.download_worked();
        }
        // Said either way, so the app log shows each download ended and none is fetched twice.
        if cancelled && overdue {
            self.fetch_failed(
                index,
                endpoint.as_deref(),
                "Downloading the update ahead of time took over 6 hours, so it was stopped. Steam carries on from there next time",
            );
        } else if cancelled {
            self.note(
                index,
                "The download ahead of time was paused, and Steam carries on from there next time",
            );
        } else if problem.is_none() {
            let build = steam::installed_build(cache).unwrap_or_default();
            self.note(
                index,
                format!("The update (build {build}) is downloaded, so updating is only a copy now"),
            );
        }
        if !cancelled && !hung && !stale {
            self.count_cache_result(index, cache, problem.is_none(), &claim);
        }
        drop(claim);
        self.cache_busy.store(false, Ordering::Release);
        if let Some(problem) = problem.as_ref().filter(|_| !cancelled) {
            if stale {
                self.fail(Some(index), problem);
            } else {
                self.fetch_failed(
                    index,
                    endpoint.as_deref(),
                    &format!("The update could not be downloaded, so this will try again later: {problem}"),
                );
            }
            // Every server waits. A second try straight away would count as another failure, and two throw the cache away.
            for entry in self.live().iter_mut() {
                entry.next_update_check = Some(Instant::now() + FAILED_UPDATE_WAIT);
            }
        }
        if cancelled && !overdue {
            DownloadStage::Cancelled
        } else if cancelled || problem.is_some() {
            DownloadStage::Failed
        } else {
            DownloadStage::Ready
        }
    }

    pub(crate) fn automatic_steam_allowed(&self, server: &Server, branch: &str, latest: Option<&str>) -> bool {
        (steam::branch_is_public(branch)
            || server
                .steam_auto_branch
                .as_ref()
                .is_some_and(|(folder, approved)| folder == &server.folder && approved.eq_ignore_ascii_case(branch)))
            && !self.steam_update_stalled(server, branch, latest)
    }

    pub(crate) fn steam_update_stalled(&self, server: &Server, branch: &str, latest: Option<&str>) -> bool {
        self.stale_steam_target(server.folder.as_ref(), branch, latest)
            || (steam::branch_is_public(branch)
                && self
                    .config()
                    .shared_download()
                    .is_some_and(|cache| self.stale_steam_target(&cache, branch, latest)))
    }

    pub(crate) fn automatic_steam_allowed_with_cache(&self, server: &Server) -> bool {
        let branch = steam::installed_branch(server.folder.as_ref());
        let latest = self.cached_build_for(&branch);
        !self.update_waits(server) && self.automatic_steam_allowed(server, &branch, latest.as_deref())
    }

    fn stale_steam_target(&self, folder: &Path, branch: &str, latest: Option<&str>) -> bool {
        let key = (folder_key(&folder.to_string_lossy()), branch.to_ascii_lowercase());
        lock(&self.stale_steam_updates).get(&key).is_some_and(|failed| {
            latest.is_none_or(|build| {
                build == failed
                    || build
                        .parse::<u64>()
                        .ok()
                        .zip(failed.parse::<u64>().ok())
                        .is_some_and(|(build, failed)| build <= failed)
            })
        })
    }

    fn clear_stale_steam_target(&self, folder: &Path) {
        let folder = folder_key(&folder.to_string_lossy());
        lock(&self.stale_steam_updates).retain(|(failed_folder, _), _| failed_folder != &folder);
    }

    fn recent_public_release(&self) -> Option<steam::BranchRelease> {
        let info = lock(&self.steam_app_info);
        let (_, text) = info.as_ref().filter(|(at, _)| at.elapsed() < crate::supervise::BUILD_FRESH)?;
        steam::parse_release(text, "public")?.ok()
    }

    fn verified_shared_download(&self, folder: &Path) -> bool {
        let app_info = lock(&self.steam_app_info)
            .as_ref()
            .filter(|(at, _)| at.elapsed() < crate::supervise::BUILD_FRESH)
            .map(|(_, text)| text.clone());
        // Without Steam's answer only a download made this session is reused, and it was checked as it finished.
        steam::download_complete(folder) && app_info.is_none_or(|text| steam::verified_shared_download(folder, &text))
    }

    fn remember_stale_steam_target(&self, folder: &Path, result: &io::Result<()>) -> bool {
        let Some(stale) = result
            .as_ref()
            .err()
            .and_then(io::Error::get_ref)
            .and_then(|error| error.downcast_ref::<steam::StaleSteamBuild>())
        else {
            return false;
        };
        let key = (folder_key(&folder.to_string_lossy()), stale.branch.clone());
        lock(&self.stale_steam_updates).insert(key, stale.build.clone());
        true
    }

    /// A download ahead of time failed. Any server can be the one that tries, so it's reported once for all
    /// of them, until one works.
    fn fetch_failed(&self, index: usize, endpoint: Option<&str>, text: &str) {
        let remedy = self.download_remedy();
        let what = if remedy.is_empty() { FETCH } else { FETCH_REMEDY };
        let told = self.live().iter().any(|entry| entry.failing.contains(what));
        let text = with_remedy(text, remedy);
        if told {
            self.note(index, text)
        } else if let Some(endpoint) = endpoint {
            self.fail_once(endpoint, what, &text);
        }
    }

    /// Counts a failed download of the shared download. What to say besides once several failed within a day:
    /// one that always fails while it downloads is never thrown away by itself (`count_cache_result`).
    fn download_remedy(&self) -> &'static str {
        let now = Instant::now();
        let mut failed = lock(&self.downloads_failed);
        failed.retain(|at| now.duration_since(*at) < Duration::from_secs(24 * 60 * 60));
        failed.push(now);
        if failed.len() < DOWNLOADS_FAILED {
            ""
        } else {
            ". It has failed several times today. If Steam can be reached, delete the shared download on the Tools tab of the app's settings, so the next update fetches it afresh"
        }
    }

    /// The shared download came down whole, so what is said of its failures starts over.
    fn download_worked(&self) {
        lock(&self.downloads_failed).clear();
        let config = self.config();
        for (server, entry) in config.servers.iter().zip(self.live().iter_mut()) {
            for what in [FETCH, FETCH_REMEDY] {
                entry.failing.remove(what);
                self.settle_notice(&Self::failure_notice_key(&server.endpoint, what));
            }
        }
    }

    /// Whether SteamCMD is at the files the shared download holds (`count_cache_result`): checking them or
    /// putting them in place. One that ends while it downloads lost its connection.
    fn note_reached(&self, line: &str) {
        match steam::stage_in(line).map(|stage| stage.phase) {
            Some("Checking files" | "Installing files") => self.cache_reached.store(true, Ordering::Relaxed),
            Some("Downloading") => self.cache_reached.store(false, Ordering::Relaxed),
            _ => {}
        }
    }

    /// After a failed download the turns still waiting in Update all's line would fail too, each taking its
    /// players off for nothing. The servers in it are left running.
    pub(super) fn give_up_update_line(&self) {
        self.end_update_line(LineEnd::Download);
    }

    /// Returns the servers whose update was called off.
    pub(super) fn end_update_line(&self, why: LineEnd) -> Vec<usize> {
        let (waiting, stopped): (VecDeque<TurnMember>, Vec<String>) = {
            let mut line = lock(&self.update_line);
            let (updates, restarts) = line.waiting.drain(..).partition(|(_, _, plan)| plan.updates());
            line.waiting = restarts;
            (updates, line.first.take().map_or_else(Vec::new, |first| first.stopped))
        };
        for (_, id, _) in &waiting {
            self.clear_restart_auth(id);
        }
        let mut off: Vec<usize> = waiting.iter().map(|(index, ..)| *index).collect();
        off.iter().for_each(|index| self.leave_line(*index));
        // Nor do those waiting their turn of Restart all with update, one at a time.
        {
            let config = self.config();
            for (index, entry) in self
                .live()
                .iter_mut()
                .enumerate()
                .filter(|(_, entry)| entry.bulk_restart.as_ref().is_some_and(|plan| plan.update))
            {
                entry.bulk_restart = None;
                entry.restart_blocked = false;
                if let Some(server) = config.servers.get(index) {
                    self.clear_restart_auth(&server.endpoint);
                }
                off.push(index);
            }
        }
        off.extend(self.drop_updates_after_first(&stopped));
        for index in &off {
            self.note(
                *index,
                match why {
                    LineEnd::Cancelled => "The shared download was cancelled. This server was left online.",
                    LineEnd::Download => "The download for another server failed, so its update was called off and it was left as it is",
                    LineEnd::Backup => "The safety backup of another server failed, so its update was called off and it was left as it is",
                    LineEnd::First => {
                        "Another server didn't come up after its update, so its update was called off and it was left as it is"
                    }
                },
            );
        }
        // Those going down with this turn come back without the update (`after_stop`).
        let stopping: Vec<usize> = {
            let config = self.config();
            let live = self.live();
            let stops = lock(&self.turn_stops);
            config
                .servers
                .iter()
                .zip(live.iter())
                .enumerate()
                .filter(|(_, (s, l))| l.state == State::Stopping && stops.contains(&s.endpoint))
                .map(|(i, _)| i)
                .collect()
        };
        lock(&self.pending_restarts).retain(|i| !stopping.contains(i));
        let cause = match why {
            LineEnd::Cancelled => {
                self.toast("Shared download cancelled. Waiting updates were called off before shutdown.");
                return off;
            }
            // Said with the server that didn't come up.
            LineEnd::First => return off,
            LineEnd::Download => "The download failed",
            LineEnd::Backup => "The safety backup failed",
        };
        match off.len() {
            0 => {}
            1 => self.toast(format!("{cause}, so the server waiting its turn to update was left running")),
            n => self.toast(format!(
                "{cause}, so the {n} servers waiting their turn to update were left running"
            )),
        }
        off
    }

    /// Takes the queued updates of these stopped servers out of line, and returns whose they were.
    fn drop_updates_after_first(&self, stopped: &[String]) -> Vec<usize> {
        let mut dropped = Vec::new();
        if stopped.is_empty() {
            return dropped;
        }
        {
            let config = self.config();
            lock(&self.queue).retain(|queued| {
                let theirs = matches!(queued, Queued::Update(..))
                    && config.servers.get(queued.index()).is_some_and(|s| stopped.contains(&s.endpoint));
                if theirs {
                    dropped.push(queued.index());
                }
                !theirs
            });
        }
        self.drop_orphan_waiters();
        dropped
    }

    /// Whether this stopped server's update waits for the first installation of Update all.
    pub(crate) fn held_for_first(&self, endpoint: &str) -> bool {
        lock(&self.update_line)
            .first
            .as_ref()
            .is_some_and(|first| first.stopped.iter().any(|id| id == endpoint))
    }

    /// An update that didn't work waits on every profile it would take down again.
    fn put_off_update(&self, places: impl IntoIterator<Item = usize>) {
        let mut live = self.live();
        for index in places {
            if let Some(entry) = live.get_mut(index) {
                entry.update_failed = true;
                entry.next_update_check = Some(Instant::now() + FAILED_UPDATE_WAIT);
            }
        }
    }

    /// Takes a server out of Update all's line, unless a group restart's stop isn't over, up to its place in the
    /// queue, as that goes by the same list (`stop_group`). Any other stop brings it back by itself or not at
    /// all, so the entry would stay for good.
    pub(super) fn leave_line(&self, index: usize) {
        let live = self.live();
        let group = live
            .get(index)
            .is_some_and(|entry| matches!(entry.stop_after, Some(After::QueueRestart | After::QueueUpdateRestart)));
        if !group {
            lock(&self.pending_restarts).retain(|waiting| *waiting != index);
        }
    }

    /// After a failed download the next would fail too, and two in a row throw the cache away.
    /// Stopped servers stay as they are, and servers waiting to update come straight back.
    pub(super) fn give_up_queued_updates(&self) {
        self.give_up_update_line();
        let mut queue = lock(&self.queue);
        let before = queue.len();
        queue.retain(|queued| !matches!(queued, Queued::Update(..)));
        let mut dropped = before != queue.len();
        let mut tickets = Vec::new();
        for queued in queue.iter_mut() {
            if let Queued::UpdateStart(index, ticket) = *queued {
                // Not Start, which would ask for the same update again if the settings say to update on start.
                *queued = Queued::StartOnly(index);
                tickets.push(ticket);
                dropped = true;
            }
        }
        self.call_off_tickets(tickets);
        drop(queue);
        self.drop_orphan_waiters();
        if dropped {
            self.toast("The download failed, so the updates waiting behind it were cancelled");
        }
    }

    /// Ends the wait of anyone waiting on a queued update that is no longer queued, as it was called
    /// off: they hear it didn't finish rather than waiting for a later update of that server.
    pub(super) fn drop_orphan_waiters(&self) {
        #[cfg(test)]
        if let Some(before_sweep) = auto_update_tests::BEFORE_SWEEP.take() {
            before_sweep();
        }
        // Held in the order removing and queueing take them (settings, queue, waiters) for the whole
        // sweep, so a request queued meanwhile is either seen queued or not yet waiting.
        let orphans: Vec<mpsc::Sender<bool>> = {
            let config = self.config();
            let queue = lock(&self.queue);
            let updates: HashSet<String> = queue
                .iter()
                .filter_map(|queued| match queued {
                    Queued::Update(index, _) => config.servers.get(*index).map(|s| s.endpoint.clone()),
                    _ => None,
                })
                .collect();
            lock(&self.update_auth).retain(|id, _| updates.contains(id));
            let mut waiters = lock(&self.update_waiters);
            let (kept, orphans): (Vec<_>, Vec<_>) = std::mem::take(&mut *waiters).into_iter().partition(|(id, _)| updates.contains(id));
            *waiters = kept;
            let mut orphans: Vec<_> = orphans.into_iter().map(|(_, done)| done).collect();
            // An update restart's waiters stay only while the entry holding their ticket is still in line.
            let tickets: HashSet<u64> = queue
                .iter()
                .filter_map(|queued| match queued {
                    Queued::UpdateStart(_, ticket) => Some(*ticket),
                    _ => None,
                })
                .collect();
            let mut restart = lock(&self.restart_waiters);
            let (kept, gone): (Vec<_>, Vec<_>) = std::mem::take(&mut restart.waiting)
                .into_iter()
                .partition(|(ticket, _)| tickets.contains(ticket));
            restart.waiting = kept;
            orphans.extend(gone.into_iter().map(|(_, done)| done));
            orphans
        };
        for done in orphans {
            let _ = done.send(false);
        }
    }

    /// Gives up on a background download that has stopped getting anywhere.
    pub(crate) fn stop_stuck_fetch(&self) {
        if lock(&self.fetch_began).is_some_and(|began| began.elapsed() > FETCH_LIMIT) {
            self.fetch_cancel.store(true, Ordering::Relaxed);
        }
    }

    /// Runs a reserved update. Returns whether the server may start now, and whether this update
    /// finished without being cancelled.
    /// Every other profile on the install is held meanwhile, as its program files are the ones replaced,
    /// so none of them can be running or start halfway through. One still stopping is waited for.
    fn run_update_job(
        self: &Arc<Self>,
        index: usize,
        server: &Server,
        validate: bool,
        selection: steam::BranchUpdate,
        auth: Option<&RestartAuth>,
    ) -> (bool, bool) {
        #[cfg(test)]
        {
            assert!(!tests::PANIC_IN_UPDATE.replace(false), "an update that panics");
            tests::trip(&server.endpoint);
        }
        let cancel = self
            .live()
            .get(index)
            .map_or_else(|| Arc::new(AtomicBool::new(true)), |entry| entry.cancel_job.clone());
        match self.hold_install_waiting(index, server, &cancel) {
            Ok(held) => {
                let held = Sharing { engine: self, held };
                let done = self.run_update_held(index, server, validate, selection, &held, auth);
                drop(held);
                done
            }
            // Only a plain update turned down because another server on the install runs: a file check
            // still has files to check, and any other refusal says nothing about the install.
            Err(error)
                if error != LIST_CHANGED
                    && !validate
                    && selection == steam::BranchUpdate::Keep
                    && !self.config().always_validate
                    && !cancel.load(Ordering::Relaxed)
                    && self.sibling_running(index, server)
                    && self.install_current(index, server) =>
            {
                // Another server on this install, just updated and starting again, already brought it up to date.
                self.note(
                    index,
                    format!("{} is up to date, as another server on its install was just updated", server.name),
                );
                if let Some(entry) = self.live().get_mut(index) {
                    entry.state = State::Stopped;
                    entry.job = None;
                    entry.update_failed = false;
                    entry.update_available = false;
                }
                (true, true)
            }
            Err(error) => {
                let cancelled = cancel.load(Ordering::Relaxed);
                if cancelled {
                    let message = format!("{} wasn't updated. {error}", server.name);
                    self.note(index, message.clone());
                    self.toast(message);
                } else {
                    self.fail(Some(index), &format!("It wasn't updated. {error}"));
                }
                if let Some(entry) = self.live().get_mut(index) {
                    entry.state = State::Stopped;
                    entry.job = None;
                    if !cancelled {
                        // Asked again at every pass otherwise, stopping a running server each time for nothing.
                        entry.next_update_check = Some(Instant::now() + FAILED_UPDATE_WAIT);
                    }
                }
                // Nothing was touched, so the install is as whole as it was.
                (!cancelled, false)
            }
        }
    }

    /// True when another server on this install is starting or running.
    fn sibling_running(&self, index: usize, server: &Server) -> bool {
        let others: Vec<usize> = self.on_install(&server.folder).into_iter().filter(|i| *i != index).collect();
        let live = self.live();
        others
            .iter()
            .any(|i| live.get(*i).is_some_and(|l| matches!(l.state, State::Starting | State::Running)))
    }

    /// True when the install already has Steam's latest build, whole: no repair mark, not rolled back.
    fn install_current(&self, index: usize, server: &Server) -> bool {
        let folder = Path::new(&server.folder);
        if steam::needs_repair(folder) || self.server(index).is_none_or(|s| !s.rollback_manifest.is_empty()) {
            return false;
        }
        let Ok((branch, _)) = steam::update_branch(folder, steam::BranchUpdate::Keep) else {
            return false;
        };
        let steamcmd = PathBuf::from(self.config().steamcmd_path.clone());
        let cached = lock(&self.steam_app_info)
            .as_ref()
            .filter(|(at, _)| at.elapsed() < crate::supervise::BUILD_FRESH)
            .map(|(_, text)| steam::parse_release(text, &branch).and_then(Result::ok));
        match cached.or_else(|| {
            self.ask_steam_builds(&steamcmd)
                .map(|text| steam::parse_release(&text, &branch).and_then(Result::ok))
        }) {
            Some(release) => release.is_some_and(|release| steam::verify_installed_release(folder, &release)),
            // Steam can't say, but an update on this session finished on this install moments ago and
            // it still holds that release, as when the others of a group come back after it.
            None => {
                let key = folder_key(&server.folder);
                lock(&self.updated_installs)
                    .get(&key)
                    .is_some_and(|(at, release)| at.elapsed() < CACHE_REUSE && steam::verify_installed_release(folder, release))
            }
        }
    }

    /// `hold_install`, waiting while another profile on the install is still stopping, as when several
    /// were stopped together for this update. One running or starting is refused straight away.
    fn hold_install_waiting(&self, index: usize, server: &Server, cancel: &AtomicBool) -> Result<Vec<usize>, String> {
        let others: Vec<usize> = self.on_install(&server.folder).into_iter().filter(|i| *i != index).collect();
        let mut until = Instant::now() + install_wait(None);
        loop {
            let error = match self.hold_install(index) {
                Ok(held) => return Ok(held),
                Err(error) => error,
            };
            // Still stopping (a sibling may count down longer than this one did, having had players on when
            // this one skipped its countdown empty), or still backing up or writing its settings: waited for.
            let waiting: Vec<(bool, Option<u32>)> = {
                let live = self.live();
                others
                    .iter()
                    .filter_map(|i| live.get(*i))
                    .filter(|l| l.state == State::Stopping || l.backing_up || l.writing_settings)
                    .map(|l| (l.state == State::Stopping, l.countdown))
                    .collect()
            };
            if let Some(left) = waiting.iter().filter_map(|(_, left)| *left).max() {
                until = until.max(Instant::now() + install_wait(Some(left)));
            }
            if waiting.is_empty() || cancel.load(Ordering::Relaxed) || Instant::now() >= until {
                return Err(error);
            }
            let words = if waiting.iter().any(|(stopping, _)| *stopping) {
                "Waiting for the other servers on this install to stop"
            } else {
                "Waiting for the other servers on this install to finish their backups"
            };
            self.set_job(index, Job::new(words));
            thread::sleep(Duration::from_secs(1));
        }
    }

    /// `run_update_job` with the other profiles on the install, `held`, held.
    fn run_update_held(
        self: &Arc<Self>,
        index: usize,
        server: &Server,
        validate: bool,
        selection: steam::BranchUpdate,
        held: &[usize],
        auth: Option<&RestartAuth>,
    ) -> (bool, bool) {
        // Recheck after waiting for peers, backups or downloads, before touching the install.
        // Once a file replacement starts, let it finish to avoid a mixed installation.
        let permitted = || {
            let Some(grant) = auth else { return true };
            let Err(reason) = grant.check() else { return true };
            self.fail(Some(index), &format!("The update was refused. {reason}"));
            grant.notify_denied(&reason);
            if let Some(entry) = self.live().get_mut(index) {
                entry.state = State::Stopped;
                entry.job = None;
            }
            false
        };
        if !permitted() {
            return (false, false);
        }
        self.alert(server, Alert::Updating, None, Tone::Info);
        let cancel = self
            .live()
            .get(index)
            .map_or_else(|| Arc::new(AtomicBool::new(true)), |entry| entry.cancel_job.clone());
        let build_before = steam::installed_build(server.folder.as_ref());
        if let Err(reason) = self.protect_install(index, server, held, true) {
            let cancelled = cancel.load(Ordering::Relaxed);
            if cancelled {
                let message = if server.installed() {
                    "Update cancelled"
                } else {
                    "Install cancelled"
                };
                self.toast_only(message);
                self.note(index, message);
            } else if reason == LIST_CHANGED || reason == INSTALL_MOVED {
                self.fail(Some(index), &format!("It wasn't updated. {reason}"));
                if let Some(entry) = self.live().get_mut(index) {
                    entry.next_update_check = Some(Instant::now() + FAILED_UPDATE_WAIT);
                }
            } else {
                self.safety_backup_failed(index, server, held, reason);
            }
            self.set_stopped(index);
            // No file was touched, so the build that is there may start.
            return (!cancelled, false);
        }
        self.set_job(index, Job::new("Getting ready"));
        // A forced file check needs a fresh download. The always-check setting is met by a shared download
        // checked this session; otherwise it checks that again. Either way every file is copied, as a file
        // check must replace damaged files, even ones that look the same size and age.
        let asked_to_validate = validate;
        // A rolled-back install has older files that Smart Copy can take for current ones (the same size,
        // dated later), so every file is copied until an update puts the latest build back.
        let rolled_back = {
            let on_it = self.on_install(&server.folder);
            let config = self.config();
            on_it
                .iter()
                .any(|i| config.servers.get(*i).is_some_and(|s| !s.rollback_manifest.is_empty()))
        };
        // The settings are read once, so the download folder used is the one these were read with. Whether
        // that download was checked is looked at only when it is about to be reused, below.
        let install = Path::new(&server.folder);
        let marked_before = steam::needs_repair(install);
        let (steamcmd, validate, always, redownload, retries, smart) = {
            let config = self.config();
            let (validate, _, smart) = update_checks(validate || marked_before, config.always_validate, config.smart_copy, false);
            (
                PathBuf::from(config.steamcmd_path.clone()),
                validate,
                config.always_validate,
                config.redownload_mods_after_update,
                config.update_retries,
                repair_copy_mode(smart, rolled_back, marked_before),
            )
        };
        // Do the full physical overlap check once, under the claim, after any in-flight
        // download has finished writing its branch metadata.
        let cache = (selection == steam::BranchUpdate::Keep && keeps_public(install))
            .then(|| {
                let config = self.config();
                config.shared_cache.then(|| config.update_cache())
            })
            .flatten();
        if !server.folder.is_empty() {
            let _ = fs::create_dir_all(&server.folder);
        }
        let installing = !server.installed();
        let update = UpdateRun {
            engine: self,
            index,
            server,
            install,
            held,
            cancel: &cancel,
            build_before,
            steamcmd,
            retries,
            asked_to_validate,
            validate,
            always,
            smart,
            redownload,
            installing,
            selection,
            replaced: std::cell::Cell::new(false),
        };
        let cache = cache
            .and_then(|cache| update.acquire_cache(cache))
            .filter(|(cache, _)| keeps_public(cache));
        if cancel.load(Ordering::Relaxed) {
            return update.finish(Err(io::Error::other("cancelled")), "", None);
        }
        if !permitted() {
            return (false, false);
        }
        // Held until the files are at rest, so no plugin change runs beside SteamCMD or the copy.
        // Nothing has been touched yet, so an unfinished plugin change refuses the whole update.
        let plugin_store = match removal::plugin_store_guard(server) {
            Ok(store) => store,
            Err(reason) => {
                self.fail(Some(index), &format!("The update did not start. {reason}"));
                let cancelled = cancel.load(Ordering::Relaxed);
                if !cancelled {
                    self.put_off_update(std::iter::once(index).chain(held.iter().copied()));
                }
                self.set_stopped(index);
                // As for an update that could not begin: the install is as whole as it was, so it
                // may start, and a start makes its own plugin recovery and checks.
                return (!cancelled, false);
            }
        };
        let mut remedy = "";
        let result = match cache {
            None => {
                let result = update.download(server.folder.as_ref(), validate);
                // Nothing to do with this install, so the next in Update all's line would fail the same way.
                if result.is_err() && !update.replaced.get() && !cancel.load(Ordering::Relaxed) {
                    self.give_up_update_line();
                }
                result
            }
            Some((cache, claim)) => {
                let fetched = update.fetch_into_cache(&cache);
                if !cancel.load(Ordering::Relaxed) {
                    // As for a download ahead of time.
                    if !fetched.as_ref().is_err_and(steam::hung) && !self.remember_stale_steam_target(&cache, &fetched) {
                        self.count_cache_result(index, &cache, fetched.is_ok(), &claim);
                    }
                    if fetched.is_err() {
                        remedy = self.download_remedy();
                        self.give_up_queued_updates();
                    } else {
                        self.clear_stale_steam_target(&cache);
                        self.download_worked();
                    }
                }
                if fetched.is_ok() {
                    if let Some(grant) = auth {
                        if let Err(reason) = grant.check() {
                            drop(plugin_store);
                            drop(claim);
                            self.fail(Some(index), &format!("The update was refused. {reason}"));
                            grant.notify_denied(&reason);
                            if let Some(entry) = self.live().get_mut(index) {
                                entry.state = State::Stopped;
                                entry.job = None;
                            }
                            return (false, false);
                        }
                    }
                }
                fetched.and_then(|()| update.apply_to_install(&cache))
            }
        };
        // Steam and the copy leave the store alone. Say so if either did not, before any start.
        let plugin_drift = check_plugin_store_after(server, plugin_store);
        update.finish(result, remedy, plugin_drift)
    }

    /// Nothing on the install is updated after a failed safety backup: `index` says so, and the others, `held`, start
    /// again on the build they have without a try of their own.
    fn safety_backup_failed(&self, index: usize, server: &Server, held: &[usize], reason: String) {
        let (comes_back, in_line) = self.live().get(index).map_or((false, false), |entry| {
            (entry.start_retry.is_some(), entry.in_line == Some(entry.run_generation))
        });
        let now = if comes_back {
            "Starting it again on the old version."
        } else {
            "It is still on the old version."
        };
        let text = format!("Not updated because the safety backup failed. {reason} {now}");
        self.fail(Some(index), &text);
        self.link_notice(&server.endpoint, &text, None, true);
        self.put_off_update(std::iter::once(index).chain(held.iter().copied()));
        for waiter in self.detach_sibling_updates(held) {
            let _ = waiter.send(false);
        }
        {
            // One that has only just stopped isn't in the queue yet.
            let mut live = self.live();
            for i in held {
                if let Some(entry) = live.get_mut(*i).filter(|entry| entry.stop_after.is_some()) {
                    entry.update_off = Some(entry.run_generation);
                }
            }
        }
        for i in held {
            self.note(
                *i,
                format!(
                    "Not updated, as the safety backup of {} on the same installation failed",
                    server.name
                ),
            );
        }
        // What stopped this backup, such as a full drive, would stop the next one of Update all with its players off.
        let called_off = if in_line { self.end_update_line(LineEnd::Backup).len() } else { 0 };
        if let Some(entry) = self.live().get_mut(index) {
            let now = Local::now();
            entry.update_backup_failed = Some((now, reason));
            entry.line_stopped = (called_off > 0).then_some((now, called_off));
        }
    }

    /// A line of a job's SteamCMD, in the server's console. That it has got slow reaches someone while it
    /// runs, as the server is down and others may be waiting for it. Its progress, told every two seconds,
    /// stays out of hub.log.
    pub(super) fn steam_line(&self, index: usize, line: String) {
        if line == steam::SLOW {
            self.fail(Some(index), &line);
        } else if steam::stage_in(&line).is_some_and(|stage| stage.percent.is_some()) {
            if let Some(entry) = self.live().get_mut(index) {
                entry.note(line);
            }
        } else {
            self.note(index, line);
        }
    }

    /// The other servers on an install this update just brought up to date have nothing left to update:
    /// a queued update for one of them goes, and an update-and-start becomes a plain start. Whoever
    /// waits on one hears it worked. A file check asked for stays, as it may be wanted for itself.
    fn settle_sibling_updates(&self, held: &[usize]) {
        for waiter in self.detach_sibling_updates(held) {
            let _ = waiter.send(true);
        }
    }

    pub(super) fn detach_sibling_updates(&self, held: &[usize]) -> Vec<mpsc::Sender<bool>> {
        let ids: Vec<(usize, String)> = {
            let config = self.config();
            held.iter()
                .filter_map(|i| config.servers.get(*i).map(|s| (*i, s.endpoint.clone())))
                .collect()
        };
        {
            let mut queue = lock(&self.queue);
            let (mut done, mut restarts) = (Vec::new(), Vec::new());
            for queued in queue.iter_mut() {
                if let Queued::UpdateStart(i, ticket) = *queued {
                    if held.contains(&i) {
                        *queued = Queued::StartOnly(i);
                        // Its install is the one just updated, so whoever waits on its update hears it finished.
                        restarts.extend(self.take_restart_waiters(ticket));
                    }
                }
            }
            queue.retain(|queued| match queued {
                Queued::Update(i, false) if held.contains(i) => {
                    done.push(*i);
                    false
                }
                _ => true,
            });
            // There is at most one queued update per endpoint. Detach its waiters in the same
            // queue transaction, before a later validation can insert its own job and waiters.
            ids.into_iter()
                .filter(|(i, _)| done.contains(i))
                .flat_map(|(_, id)| {
                    lock(&self.update_auth).remove(&id);
                    self.take_waiters(&id)
                })
                .chain(restarts)
                .collect::<Vec<_>>()
        }
    }

    pub(super) fn apply_stage(&self, index: usize, stage: Stage) {
        if let Some(job) = self.live().get_mut(index).and_then(|e| e.job.as_mut()) {
            job.apply(stage);
        }
    }

    #[cfg(test)]
    pub(crate) fn update_blocking(self: &Arc<Self>, index: usize, server: &Server, validate: bool) -> bool {
        let Ok(install) = crate::paths::Real::of(Path::new(&server.folder)) else {
            return false;
        };
        self.update_blocking_on(index, server, &install, validate, None, None)
            .is_ok_and(|(go_on, _)| go_on)
    }

    /// Updates a stopped server for the given planned start, if any. Says, as `run_update_job` does, whether
    /// the server may start now (not after a cancel) and whether the update finished. An error says why the
    /// update couldn't begin or reports a panic.
    pub(super) fn update_blocking_on(
        self: &Arc<Self>,
        index: usize,
        server: &Server,
        install: &crate::paths::Real,
        validate: bool,
        token: Option<u64>,
        auth: Option<&RestartAuth>,
    ) -> Result<(bool, bool), &'static str> {
        let mut busy_since = None;
        let began = Instant::now();
        let mut backup_since = None;
        let current = loop {
            if let Some(current) = self.reserve_blocking_update(index, server, install, token)? {
                break current;
            }
            // The queue waits for this, and behind it every start in line.
            if began.elapsed() >= UPDATE_TURN_LIMIT {
                return Err("Another update is still running");
            }
            if !self.live().get(index).is_some_and(|entry| entry.backing_up) {
                backup_since = None;
            } else if backup_since.get_or_insert_with(Instant::now).elapsed() >= waits().backup_wait {
                return Err("Its backup is still running");
            }
            // A restore or other file work of its own can be long, and holds up the queue meanwhile.
            // Held for an update of another on its install, it is waited for like any SteamCMD job.
            let own_task = {
                let live = self.live();
                live.get(index).is_some_and(|entry| entry.state == State::Busy) && !live.iter().any(|entry| entry.state.is_steam_job())
            };
            if !own_task {
                busy_since = None;
            } else if busy_since.get_or_insert_with(Instant::now).elapsed() >= waits().busy_wait {
                return Err("Another task is still running");
            }
            thread::sleep(waits().update_turn_poll);
        };
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            self.run_update_job(index, &current, validate, steam::BranchUpdate::Keep, auth)
        }))
        .map_err(|_| {
            // A server being updated can't be removed, nor one before it, so this is still its place.
            if let Some(entry) = self.live().get_mut(index).filter(|entry| entry.state.is_steam_job()) {
                entry.state = State::Stopped;
                entry.job = None;
            }
            "The update stopped unexpectedly"
        })
    }

    pub(super) fn reserve_blocking_update(
        &self,
        index: usize,
        server: &Server,
        install: &crate::paths::Real,
        token: Option<u64>,
    ) -> Result<Option<Server>, &'static str> {
        let place = crate::paths::Real::of(Path::new(&server.folder)).map_err(|_| INSTALL_MOVED)?;
        let state = steam_state(server);
        let config = self.config();
        let current = config
            .servers
            .get(index)
            .filter(|s| s.endpoint == server.endpoint && s.folder == server.folder)
            .ok_or(INSTALL_MOVED)?;
        if place != *install {
            return Err(INSTALL_MOVED);
        }
        let mut live = self.live();
        let entry = live.get(index).ok_or(INSTALL_MOVED)?;
        if called_off(entry, token) {
            return Err(CALLED_OFF);
        }
        if matches!(entry.state, State::Starting | State::Running | State::Stopping) {
            return Err("Skipping the update, the server isn't stopped");
        }
        // A restore, backup, settings write or SteamCMD job is waited for. Recheck the identity on every try.
        if entry.state != State::Stopped
            || entry.backing_up
            || entry.writing_settings
            || live.iter().any(|entry| entry.state.is_steam_job())
        {
            return Ok(None);
        }
        let entry = &mut live[index];
        entry.state = state;
        entry.job = Some(Job::new("Getting ready"));
        entry.cancel_job = Arc::new(AtomicBool::new(false));
        Ok(Some(current.clone()))
    }

    pub(super) fn set_job(&self, index: usize, job: Job) {
        if let Some(entry) = self.live().get_mut(index) {
            entry.job = Some(job);
        }
    }

    /// Stops a running install or update. Steam picks up where it left off next time.
    pub fn cancel_job(&self, index: usize) {
        if let Some(entry) = self.live().get(index) {
            entry.cancel_job.store(true, Ordering::Relaxed);
        }
    }

    /// Downloads SteamCMD for the user, so nothing has to be set up by hand. Linux keeps it under the
    /// game root, never in the state folder.
    pub fn setup_steamcmd(self: &Arc<Self>, done: impl FnOnce(bool) + Send + 'static) {
        self.start_steamcmd_setup(done);
    }

    /// As `setup_steamcmd`, saying whether this call started the download. The check and the claim
    /// are one swap, so of two requests at once only one is told its work will follow.
    pub(super) fn start_steamcmd_setup(self: &Arc<Self>, done: impl FnOnce(bool) + Send + 'static) -> bool {
        if self.steamcmd_setup.swap(true, Ordering::AcqRel) {
            self.toast("SteamCMD is already downloading. Try again when it's ready.");
            done(false);
            return false;
        }
        let mut setup = SteamSetup {
            engine: self.clone(),
            done: Some(done),
            ready: false,
        };
        let previous = self.config().steamcmd_path.clone();
        let engine = self.clone();
        if let Err(error) = thread::Builder::new().name("steamcmd-setup".into()).spawn(move || {
            let result = steam::download_steamcmd(&steamcmd_folder())
                .map_err(|error| format!("Could not download SteamCMD: {error}"))
                .and_then(|path| engine.record_steamcmd(&path, &previous));
            setup.ready = result.is_ok();
            match result {
                Ok(()) => engine.toast("SteamCMD is ready"),
                Err(error) => engine.toast_error(error),
            }
            drop(setup);
        }) {
            self.toast_error(format!("Could not start the SteamCMD download: {error}"));
            return false;
        }
        true
    }

    fn record_steamcmd(&self, path: &Path, previous: &str) -> Result<(), String> {
        if !path.metadata().is_ok_and(|file| file.is_file() && file.len() > 0) {
            return Err("SteamCMD was downloaded but its program is missing or empty. Check the folder and try again.".into());
        }
        let path = path.to_str().ok_or("The SteamCMD folder name cannot be saved")?;
        let changed = "The SteamCMD path changed during setup. The Hub kept your new selection.";
        let turn = lock(&self.save_lock);
        {
            let mut config = self.config();
            if config.steamcmd_path != previous {
                return Err(changed.into());
            }
            config.steamcmd_path = path.into();
        }
        let saved = self.save_in_turn(&turn).and_then(crate::config::SaveOutcome::require_persisted);
        let mut config = self.config();
        if config.steamcmd_path != path {
            return Err(changed.into());
        }
        if let Err(error) = saved {
            config.steamcmd_path = previous.into();
            return Err(format!("SteamCMD was downloaded but the Hub couldn't save its location. {error}"));
        }
        Ok(())
    }

    /// Takes the shared download for work on it. False when something uses it, and says so.
    fn begin_cache_work(&self) -> bool {
        if self.live().iter().any(|l| l.state.is_steam_job()) {
            self.toast("Wait for the current update to finish");
            return false;
        }
        if self.cache_busy.swap(true, Ordering::AcqRel) {
            self.toast("The shared download is already being worked on");
            return false;
        }
        true
    }

    /// Runs Steam's file check on the shared download.
    pub fn validate_cache(self: &Arc<Self>) {
        if !self.begin_cache_work() {
            return;
        }
        // Cancelled by the Stop button or a check that takes too long.
        self.fetch_cancel.store(false, Ordering::Relaxed);
        *lock(&self.fetch_began) = Some(Instant::now());
        let engine = self.clone();
        thread::spawn(move || {
            let (steamcmd, cache, retries) = {
                let config = engine.config();
                (
                    PathBuf::from(config.steamcmd_path.clone()),
                    config.update_cache(),
                    config.update_retries,
                )
            };
            let _claim = match engine.cache_claim(&cache) {
                Ok(claim) => claim,
                Err(why) => {
                    *lock(&engine.fetch_began) = None;
                    engine.cache_busy.store(false, Ordering::Release);
                    engine.toast(format!("The shared download was not checked: {why}"));
                    return;
                }
            };
            engine.toast("Checking the shared download");
            let checked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                #[cfg(test)]
                tests::trip(&cache.to_string_lossy());
                steam::update_marked_for(
                    &steamcmd,
                    &cache,
                    true,
                    retries,
                    &engine.fetch_cancel,
                    steam::BranchUpdate::Keep,
                    None,
                    |_| {},
                )
                .0
            }))
            .unwrap_or_else(|_| Err(io::Error::other("it stopped unexpectedly")));
            let overdue = lock(&engine.fetch_began).take().is_some_and(|began| began.elapsed() > FETCH_LIMIT);
            let cancelled = engine.fetch_cancel.load(Ordering::Relaxed) && !overdue;
            let complete = checked.is_ok() && steam::download_complete(&cache);
            if complete {
                engine.remember_download(&cache);
            }
            // A check that failed or didn't finish leaves the download unchecked, whatever an earlier one found.
            engine.note_cache_checked(&cache, complete);
            drop(_claim);
            engine.cache_busy.store(false, Ordering::Release);
            match checked {
                Err(_) if cancelled => engine.toast_only_with(
                    crate::notices::Tone::Info,
                    "The check of the shared download was stopped before it finished",
                ),
                Err(_) if overdue => engine.toast_error("Check failed: it took over 6 hours, so it was stopped"),
                Err(error) => engine.toast_error(format!("Check failed: {error}")),
                Ok(()) if complete => engine.toast("The shared download is good"),
                Ok(()) => engine.toast("The shared download isn't finished. The next update completes it"),
            }
        });
    }

    /// Whether the shared download is being checked or fetched ahead of time, which `stop_cache_work` ends.
    pub fn cache_working(&self) -> bool {
        lock(&self.fetch_began).is_some()
    }

    pub fn stop_cache_work(&self) {
        self.fetch_cancel.store(true, Ordering::Relaxed);
    }

    /// What the shared download holds right now, for showing.
    /// Answers from what was last read. The folder is read on a thread of its own, as the window asks every frame.
    pub fn cache_status(self: &Arc<Self>) -> String {
        let (kept, fresh) = match lock(&self.cache_status).as_ref() {
            Some((at, text)) => (text.clone(), at.elapsed() < Duration::from_secs(2)),
            None => ("Checking the shared download...".to_string(), false),
        };
        if !fresh && !self.cache_status_busy.swap(true, Ordering::AcqRel) {
            let engine = self.clone();
            thread::spawn(move || {
                let text = engine.read_cache_status();
                *lock(&engine.cache_status) = Some((Instant::now(), text));
                engine.cache_status_busy.store(false, Ordering::Release);
            });
        }
        kept
    }

    pub(super) fn read_cache_status(&self) -> String {
        // Whether a server's folders overlap it is worked out on disk for every server, so only when something
        // it depends on changed, and now and then.
        let (cache, seen) = {
            let config = self.config();
            let live = self.live();
            let inputs: Vec<_> = config.servers.iter().map(recovery::input_key).collect();
            let runs: Vec<_> = live.iter().map(|entry| (entry.run_generation, entry.process.is_some())).collect();
            (
                config.update_cache(),
                format!(
                    "{:?}",
                    (
                        config.shared_cache,
                        config.update_cache(),
                        &config.default_cluster_dir,
                        &config.steamcmd_path,
                        inputs,
                        runs
                    )
                ),
            )
        };
        let kept = lock(&self.cache_overlap)
            .as_ref()
            .filter(|(at, key, _)| *key == seen && at.elapsed() < CACHE_OVERLAP_EVERY)
            .map(|(.., kept)| kept.clone());
        let kept = kept.unwrap_or_else(|| {
            let found = self.shared_cache().map(|shared| shared.is_some());
            *lock(&self.cache_overlap) = Some((Instant::now(), seen, found.clone()));
            found
        });
        let shared = match kept {
            Ok(shared) => shared,
            Err(why) => return format!("Not in use, so each server downloads for itself: {why}"),
        };
        let busy = self.cache_busy.load(Ordering::Acquire) || self.live().iter().any(|l| l.state.is_steam_job());
        let latest = lock(&self.latest_build).as_ref().and_then(|(_, latest)| latest.clone());
        if shared {
            cache_text(
                busy,
                cache.is_dir(),
                steam::download_complete(&cache),
                steam::installed_build(&cache).as_deref(),
                latest.as_deref(),
            )
        } else {
            "Not in use, so each server downloads for itself.".to_string()
        }
    }

    #[cfg(test)]
    pub fn delete_cache(self: &Arc<Self>) {
        let cache = self.config().update_cache();
        self.delete_cache_at(cache);
    }

    pub(crate) fn delete_cache_at(self: &Arc<Self>, cache: PathBuf) {
        if !self.begin_cache_work() {
            return;
        }
        let engine = self.clone();
        thread::spawn(move || {
            let claim = match engine.cache_claim(&cache) {
                Ok(claim) => claim,
                Err(why) => {
                    engine.cache_busy.store(false, Ordering::Release);
                    engine.toast(format!("The shared download was kept: {why}"));
                    return;
                }
            };
            *lock(&engine.cache_downloaded) = None;
            *lock(&engine.cache_validated) = None;
            let result = engine.remove_cache_if_safe(&cache, &claim);
            drop(claim);
            engine.cache_busy.store(false, Ordering::Release);
            engine.toast(result.map_or_else(|e| format!("Could not delete it: {e}"), |()| "Shared download deleted".to_string()));
        });
    }
}

/// One update of a server whose install is held (`run_update_held`): what its steps share.
struct UpdateRun<'a> {
    engine: &'a Arc<Engine>,
    index: usize,
    server: &'a Server,
    install: &'a Path,
    /// The other profiles on the install.
    held: &'a [usize],
    cancel: &'a AtomicBool,
    build_before: Option<String>,
    steamcmd: PathBuf,
    retries: u32,
    /// A file check was asked for, whatever the settings say.
    asked_to_validate: bool,
    validate: bool,
    always: bool,
    smart: bool,
    /// Mods are fetched afresh after an update.
    redownload: bool,
    /// There was no game there before.
    installing: bool,
    selection: steam::BranchUpdate,
    /// Whether SteamCMD may have replaced files of the install itself.
    replaced: std::cell::Cell<bool>,
}

impl UpdateRun<'_> {
    /// Waits for the shared download and claims it. None when it can't be had, which is said.
    fn acquire_cache(&self, cache: PathBuf) -> Option<(PathBuf, FileClaim)> {
        // A foreground update can use the result. Cancelling it must leave other users' work alone.
        if self.engine.cache_busy.load(Ordering::Acquire) {
            self.engine.set_job(self.index, Job::new("Waiting for the shared download"));
            while self.engine.cache_busy.load(Ordering::Acquire) {
                if self.cancel.load(Ordering::Relaxed) {
                    return None;
                }
                thread::sleep(Duration::from_millis(100));
            }
            self.engine.set_job(self.index, Job::new("Checking the shared download"));
        }
        match self.engine.cache_claim(&cache) {
            Ok(claim) => Some((cache, claim)),
            Err(why) => {
                self.engine.note(self.index, format!("Not using the shared download: {why}"));
                None
            }
        }
    }

    /// Brings the shared download up to date, unless it can be used as it is.
    fn fetch_into_cache(&self, cache: &Path) -> io::Result<()> {
        let latest = if self.asked_to_validate {
            None
        } else {
            self.engine.latest_build_for(&self.steamcmd, "public")
        };
        let held = steam::installed_build(cache);
        // Decided now, after the wait for it, for this very folder: a check meanwhile counts, and so
        // does one that failed and took back what an earlier one found.
        // A repair marker requires every file to be replaced, not a fresh download of an
        // otherwise reusable build. A direct repair still asks Steam to validate.
        let (_, recheck_cache, _) = update_checks(
            self.asked_to_validate,
            self.always,
            false,
            self.always && self.engine.cache_checked(Some(cache)),
        );
        let reuse = can_reuse_download(
            self.engine.downloaded_at(cache, held.as_deref()),
            held.as_deref(),
            latest.as_deref(),
            recheck_cache,
        ) && self.engine.verified_shared_download(cache);
        if reuse {
            self.engine
                .note(self.index, "Using the shared download, so nothing is fetched from Steam");
            Ok(())
        } else {
            self.download(cache, self.validate).and_then(|()| {
                if steam::download_complete(cache) {
                    self.engine.remember_download(cache);
                    self.engine.note_cache_checked(cache, self.validate);
                    Ok(())
                } else {
                    Err(io::Error::other("the download from Steam didn't finish"))
                }
            })
        }
    }

    /// Copies the shared download into the install.
    fn apply_to_install(&self, cache: &Path) -> io::Result<()> {
        let (branch, _) = steam::update_branch(self.install, steam::BranchUpdate::Keep)?;
        if !steam::branch_is_public(&branch) {
            return Err(io::Error::other(
                "The server's Steam branch changed while waiting for the shared download.",
            ));
        }
        // The copy marks the install before its first file and unmarks it only if none was
        // replaced, so a copy refused for space or with every file failing leaves it as it was.
        self.engine.note(self.index, "Copying the update into the server folder");
        let (began, mut size) = (Instant::now(), 0);
        let failed = steam::copy_update(cache, self.server.folder.as_ref(), self.smart, self.cancel, |stage| {
            size = stage.total;
            self.engine.apply_stage(self.index, stage);
        })?;
        self.engine.note(
            self.index,
            format!(
                "Copied {} of game files in {} s",
                process::format_bytes(size),
                began.elapsed().as_secs()
            ),
        );
        if failed == 0 {
            return steam::verify_copied_download(cache, self.server.folder.as_ref());
        }
        // Some files were locked or unreadable, so let Steam repair the server directly.
        self.engine
            .note(self.index, format!("{failed} files could not be copied, checking the server files"));
        self.download(self.server.folder.as_ref(), true)
    }

    /// A mark left by an earlier try stays until an update works.
    fn download(&self, target: &Path, validate: bool) -> io::Result<()> {
        let into_install = target == self.install;
        if !into_install {
            self.engine.cache_reached.store(false, Ordering::Relaxed);
        }
        let (log, index) = (self.engine.clone(), self.index);
        let (result, touched) = steam::update_marked_for(
            &self.steamcmd,
            target,
            validate,
            self.retries,
            self.cancel,
            self.selection,
            if into_install || self.asked_to_validate {
                None
            } else {
                self.engine.recent_public_release()
            },
            move |line| {
                if let Some(stage) = steam::stage_in(&line) {
                    if !into_install {
                        log.note_reached(&line);
                    }
                    log.apply_stage(index, stage);
                }
                log.steam_line(index, line);
            },
        );
        self.replaced.set(self.replaced.get() || (into_install && touched));
        result
    }

    /// What follows the update, however it went, up to giving the server back. Returns as `run_update_job`.
    fn finish(&self, result: io::Result<()>, remedy: &str, plugin_drift: Option<String>) -> (bool, bool) {
        let finished = result.is_ok();
        let drifted = plugin_drift.is_some();
        if finished {
            self.engine.clear_stale_steam_target(self.install);
        } else {
            self.engine.remember_stale_steam_target(self.install, &result);
        }
        // A failure may have left a mixed install, or failed to repair one already known to be mixed.
        let applying = !finished && self.engine.needs_repair(self.server);
        // The install has the latest build again, for every profile that runs from it.
        if finished && self.engine.same_server(self.index, self.server) {
            self.end_rollbacks();
        }
        if let Some(why) = plugin_drift {
            if !finished {
                self.tell_result(result, remedy);
            }
            self.engine.fail(
                Some(self.index),
                &format!("The server was not started. Review Server plugins before starting. {why}"),
            );
        } else {
            self.tell_result(result, remedy);
        }
        // Only a real game update makes old mod files stale, and only automanaged mods come back.
        let updated = steam::installed_build(self.server.folder.as_ref()) != self.build_before;
        if finished && updated && self.redownload {
            self.reset_mods();
        }
        let cancelled = self.cancel.load(Ordering::Relaxed);
        // Ended before the server can be started again, so nothing waits on a mark about to go.
        if finished {
            self.engine.install_whole(&self.server.folder);
            let on_it = self.engine.on_install(&self.server.folder);
            let number = |build: Option<String>| build.and_then(|build| build.parse::<u64>().ok());
            let now = number(steam::installed_build(self.server.folder.as_ref()));
            // A file check or another branch can leave a build from before the failed one there, which still has to stay off.
            let older = |wait: &FirstWait| now.zip(number(wait.build.clone())).is_some_and(|(now, failed)| now < failed);
            self.engine.end_first_waits(|index, wait| on_it.contains(&index) && !older(wait));
            if let Some(release) = steam::installed_release(self.install) {
                lock(&self.engine.updated_installs).insert(folder_key(&self.server.folder), (Instant::now(), release));
            }
            if !drifted {
                self.engine.settle_sibling_updates(self.held);
            }
        }
        if let Some(entry) = self.engine.live().get_mut(self.index) {
            entry.state = State::Stopped;
            entry.job = None;
            entry.update_failed = !finished || drifted;
            // Only an update or file check that works ends it; one that fails without writing leaves it.
            entry.partly_updated = !finished && (applying || entry.partly_updated);
            if finished {
                entry.update_available = false;
            }
        }
        if (!finished || drifted) && !cancelled {
            // Without this, a failing update would restart the servers on the install over and over.
            self.engine
                .put_off_update(std::iter::once(self.index).chain(self.held.iter().copied()));
        }
        // A failed download leaves the old install whole, so it can still start. A copy that failed
        // partway, and the repair after it, may not, so the start waits for an update that works.
        // Plugin store drift also refuses automatic startup until Server plugins is reviewed.
        (
            !cancelled && !drifted && (finished || !applying),
            finished && !cancelled && !drifted,
        )
    }

    fn end_rollbacks(&self) {
        let on_it = self.engine.on_install(&self.server.folder);
        let mut config = self.engine.config();
        let mut cleared = false;
        for i in on_it {
            if let Some(stored) = config.servers.get_mut(i).filter(|s| !s.rollback_manifest.is_empty()) {
                stored.rollback_manifest.clear();
                cleared = true;
            }
        }
        drop(config);
        if cleared {
            self.engine.save();
        }
    }

    fn tell_result(&self, result: io::Result<()>, remedy: &str) {
        let finished = result.is_ok();
        let verb = if self.installing { "Install" } else { "Update" };
        let message = match result {
            Ok(()) if self.installing => format!("{} is installed and ready to start", self.server.name),
            Ok(()) => format!("{} is up to date", self.server.name),
            Err(_) if self.cancel.load(Ordering::Relaxed) => format!("{verb} cancelled"),
            Err(error) => with_remedy(&format!("{verb} failed: {error}"), remedy),
        };
        if !finished && !self.cancel.load(Ordering::Relaxed) {
            self.engine.fail(Some(self.index), &message);
        } else {
            // Said once, with the server it's about, rather than again by the toast.
            self.engine.toast_only(message.clone());
            if finished && !self.cancel.load(Ordering::Relaxed) {
                let words = if self.installing {
                    "Installed and ready to start"
                } else {
                    "Updated to the latest version"
                };
                // The note below writes the message to the log.
                self.engine.notify_unlogged(Some(self.server), crate::notices::Tone::Good, words);
            }
            self.engine.note(self.index, message);
        }
    }

    fn reset_mods(&self) {
        // The others on the install are held already, by this update.
        let reset = self
            .engine
            .on_held_install_mods(self.held, |others| {
                let server = self
                    .engine
                    .server(self.index)
                    .filter(|now| now.endpoint == self.server.endpoint && now.folder == self.server.folder)
                    .ok_or(LIST_CHANGED)?;
                // One with no mods the game fetches has none to clear, which is nothing to report.
                if !launch::fetches_mods(&server) {
                    return Ok((0, 0));
                }
                mods::reset_all(&server, others)
            })
            .and_then(|done| done);
        if let Some(line) = reset_note(reset, "The mod files weren't cleared for fresh downloads.") {
            self.engine.note(self.index, line);
        }
    }
}

/// The claim on SteamCMD's download. Another job waiting for setup needs the saved path as soon as the flag clears.
/// Releases the claim even when the worker cannot start or unwinds.
struct SteamSetup<F: FnOnce(bool)> {
    engine: Arc<Engine>,
    done: Option<F>,
    ready: bool,
}

impl<F: FnOnce(bool)> Drop for SteamSetup<F> {
    fn drop(&mut self) {
        // While the claim still holds them in line, so none of them starts the download again.
        if !self.ready {
            self.engine.drop_updates_without_steamcmd();
        }
        self.engine.steamcmd_setup.store(false, Ordering::Release);
        // Also release the wizard's busy state if the thread couldn't start.
        if let Some(done) = self.done.take() {
            done(self.ready);
        }
    }
}

/// What was found on a running server's install before the locks, for `stop_for_update` to check again.
struct InstallLook {
    /// Every server's id and folder text when the folders were compared.
    list: Vec<(String, String)>,
    /// The running servers on the install, by place, stopped with it.
    along: Vec<(usize, Server)>,
    /// The others on it, by place, with their state then.
    rest: Vec<(usize, Server, Option<State>)>,
}

/// Verifies after SteamCMD or rollback finishes that the plugin store did not drift or appear.
/// Consumes `store` so its installation lock drops before the server returns to `State::Stopped`.
fn check_plugin_store_after(server: &Server, store: Option<crate::plugins::Lifecycle>) -> Option<String> {
    match store {
        Some(store) => store.rescan(&server.win64()).err(),
        None => match removal::plugin_store_guard(server) {
            Ok(None) => None,
            Ok(Some(_)) => Some("A plugin store appeared during this operation. Review Server plugins before starting ArkAPI.".into()),
            Err(why) => Some(why),
        },
    }
}

/// A failure with what to do about it, when there is any: SteamCMD's own words can end in the full stop it begins with.
fn with_remedy(text: &str, remedy: &str) -> String {
    if remedy.is_empty() {
        text.to_string()
    } else {
        format!("{}{remedy}", text.trim_end_matches('.'))
    }
}

#[cfg(target_os = "linux")]
fn steamcmd_folder() -> std::path::PathBuf {
    std::path::Path::new(crate::linux::runner::GAME_ROOT).join("steamcmd")
}

#[cfg(not(target_os = "linux"))]
fn steamcmd_folder() -> std::path::PathBuf {
    data_dir().join("SteamCMD")
}

#[cfg(test)]
mod auto_update_tests {
    use super::*;

    fn queued_world() -> (crate::paths::TestDir, Arc<Engine>, Server) {
        let root = crate::paths::TestDir::new("start-backup");
        let server = Server {
            name: "queued world".into(),
            endpoint: "queued-world".into(),
            map: "TheIsland_WP".into(),
            folder: root.join("server").display().to_string(),
            backup_dir: root.join("backups").display().to_string(),
            auto_update: true,
            ..Server::default()
        };
        fs::create_dir_all(server.win64()).unwrap();
        fs::write(server.server_exe(), "").unwrap();
        fs::create_dir_all(server.saves_dir()).unwrap();
        fs::write(server.saves_dir().join("TheIsland_WP.ark"), "world").unwrap();
        let apps = root.join("server/steamapps");
        fs::create_dir_all(&apps).unwrap();
        fs::write(apps.join("appmanifest_2430930.acf"), "\"buildid\"\t\t\"4\"\n").unwrap();
        let engine = Engine::new(
            Config {
                servers: vec![server.clone()],
                update_on_start_all: true,
                no_save: true,
                ..Config::default()
            },
            false,
        );
        engine.queue_busy.store(true, Ordering::Relaxed);
        lock(&engine.queue).push_back(Queued::Start(0));
        (root, engine, server)
    }

    #[test]
    fn a_file_check_refuses_beside_an_unfinished_plugin_change_and_leaves_it_alone() {
        let (root, original, server) = queued_world();
        let win64 = server.win64();
        let journal = win64.join(".hub-plugins").join("intent.json");
        fs::create_dir_all(journal.parent().unwrap()).unwrap();
        fs::write(&journal, b"interrupted").unwrap();
        fs::write(server.server_exe(), "unchanged").unwrap();
        let mut config = original.config().clone();
        config.steamcmd_path = root.join("unused").display().to_string();
        let engine = Engine::new(config, false);
        // Nothing was touched, so the server may still start, which makes its own plugin recovery.
        assert!(engine.update_blocking(0, &server, true));
        assert_eq!(tests::noted(&engine, "unfinished plugin change"), 1);
        assert!(engine.live()[0].state == State::Stopped);
        assert_eq!(fs::read(&journal).unwrap(), b"interrupted");
        assert_eq!(fs::read_to_string(server.server_exe()).unwrap(), "unchanged");
        drop(crate::plugins::lock(&win64).expect("the refusal released the installation"));
    }

    #[test]
    fn plugin_store_drift_after_update_prevents_auto_start_and_shows_refusal() {
        let (_root, original, server) = queued_world();
        let sibling = Server {
            endpoint: "sibling".into(),
            name: "sibling".into(),
            ..server.clone()
        };
        let mut config = original.config().clone();
        config.servers.push(sibling);
        let engine = Engine::new(config, false);
        // No store before or after passes; a store appearing after is flagged as drift.
        assert!(check_plugin_store_after(&server, None).is_none());
        let journal = server.win64().join(".hub-plugins").join("intent.json");
        fs::create_dir_all(journal.parent().unwrap()).unwrap();
        fs::write(&journal, b"interrupted").unwrap();
        let drift = check_plugin_store_after(&server, None).expect("new store journal must flag drift");
        assert!(drift.contains("unfinished plugin change"), "{drift}");

        let (waiter_tx, waiter_rx) = mpsc::channel();
        let ticket = engine.hand_off_restart_waiters(vec![waiter_tx]);
        lock(&engine.queue).push_back(Queued::UpdateStart(1, ticket));
        let cancel = AtomicBool::new(false);
        let update = UpdateRun {
            engine: &engine,
            index: 0,
            server: &server,
            install: Path::new(&server.folder),
            held: &[1],
            cancel: &cancel,
            build_before: Some("4".into()),
            steamcmd: PathBuf::new(),
            retries: 1,
            asked_to_validate: false,
            validate: false,
            always: false,
            smart: false,
            redownload: false,
            installing: false,
            selection: steam::BranchUpdate::Keep,
            replaced: std::cell::Cell::new(false),
        };
        assert_eq!(update.finish(Ok(()), "", Some(drift)), (false, false));
        let live = engine.live();
        assert_eq!(live[0].state, State::Stopped);
        assert!(live[0].update_failed);
        assert!(live[0].next_update_check.is_some());
        drop(live);
        assert_eq!(tests::noted(&engine, "Review Server plugins before starting"), 1);
        let toasts = lock(&engine.toasts);
        assert!(
            toasts
                .iter()
                .any(|t| t.tone == crate::notices::Tone::Bad && t.text.contains("Review Server plugins before starting")),
            "{:?}",
            toasts.iter().map(|t| &t.text).collect::<Vec<_>>()
        );
        assert!(
            !toasts
                .iter()
                .any(|t| t.text.contains("is up to date") || t.text.contains("ready to start")),
            "{:?}",
            toasts.iter().map(|t| &t.text).collect::<Vec<_>>()
        );
        drop(toasts);
        assert!(
            matches!(lock(&engine.queue).front(), Some(Queued::UpdateStart(1, _))),
            "drifted update must not settle sibling into StartOnly"
        );
        assert_eq!(waiter_rx.try_recv(), Err(mpsc::TryRecvError::Empty));
        // Drift must still prevent auto-start even when Steam failed without a repair mark.
        assert_eq!(
            update.finish(Err(io::Error::other("network")), "", Some("store changed".into())),
            (false, false)
        );
    }

    #[test]
    fn rollback_refuses_beside_an_unfinished_plugin_change_and_releases_siblings() {
        let (_root, original, server) = queued_world();
        let sibling = Server {
            endpoint: "sibling".into(),
            name: "sibling".into(),
            ..server.clone()
        };
        let win64 = server.win64();
        let journal = win64.join(".hub-plugins").join("intent.json");
        fs::create_dir_all(journal.parent().unwrap()).unwrap();
        fs::write(&journal, b"interrupted").unwrap();
        let mut config = original.config().clone();
        config.servers.push(sibling);
        config.steamcmd_path = std::env::current_exe().unwrap().to_string_lossy().into_owned();
        let engine = Engine::new(config, false);
        engine.rollback(0, "12345".into(), true);
        let until = Instant::now() + Duration::from_secs(20);
        while engine.state_of(0) != Some(State::Stopped) || engine.state_of(1) != Some(State::Stopped) {
            assert!(Instant::now() < until, "rollback refusal did not finish");
            thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(tests::noted(&engine, "unfinished plugin change"), 1);
        assert!(engine.server(0).unwrap().rollback_manifest.is_empty());
        assert!(engine.server(0).unwrap().auto_update);
        assert_eq!(fs::read(&journal).unwrap(), b"interrupted");
        assert!(backup::list(&server.backups_dir()).is_empty());
        drop(crate::plugins::lock(&win64).expect("rollback refusal released the installation"));
    }

    #[test]
    fn shared_install_requires_each_world_before_steam_or_restart() {
        let (root, original, server) = queued_world();
        let sibling = Server {
            endpoint: "sibling".into(),
            name: "sibling".into(),
            backup_dir: root.join("blocked").display().to_string(),
            extra_args: "?AltSaveDirectoryName=separate".into(),
            ..server.clone()
        };
        assert_ne!(sibling.saves_dir(), server.saves_dir());
        fs::create_dir_all(sibling.saves_dir()).unwrap();
        fs::write(sibling.saves_dir().join("TheIsland_WP.ark"), "sibling world").unwrap();
        fs::write(&sibling.backup_dir, "file in place of a directory").unwrap();
        fs::write(server.server_exe(), "unchanged").unwrap();
        let mut config = original.config().clone();
        config.servers.push(sibling.clone());
        config.steamcmd_path = root.join("unused").display().to_string();
        let engine = Engine::new(config, false);
        lock(&engine.update_line)
            .waiting
            .push_back((9, "another".into(), TurnPlan::Update(5)));
        // Nothing was touched, so the old build may start again. The update waits on every profile it would replace.
        engine.mark_in_line(std::iter::once(0));
        assert!(engine.update_blocking(0, &server, false));
        assert!(lock(&engine.update_line).waiting.is_empty(), "Update all stops");
        for entry in engine.live().iter() {
            assert!(entry.update_failed);
            assert!(entry
                .next_update_check
                .is_some_and(|at| at > Instant::now() + FAILED_UPDATE_WAIT - Duration::from_secs(60)));
        }
        assert_eq!(engine.state_of(1), Some(State::Stopped));
        assert_eq!(fs::read(server.server_exe()).unwrap(), b"unchanged");
        assert!(!backup::list(&server.backups_dir()).is_empty());
        fs::remove_file(&sibling.backup_dir).unwrap();
        engine.protect_install(0, &server, &[1], true).unwrap();
        assert!(!backup::list(&sibling.backups_dir()).is_empty());
        let kept = backup::counts(&sibling.backups_dir(), &sibling.map, &sibling.endpoint, None);
        assert_eq!(kept.before_update.0, 1, "it is one from before an update");
    }

    #[test]
    fn a_server_whose_update_backup_failed_starts_again_on_the_old_build() {
        let (root, original, server) = queued_world();
        let mut config = original.config().clone();
        config.servers[0].backup_dir = root.join("blocked").display().to_string();
        fs::write(root.join("blocked"), "file in place of a directory").unwrap();
        fs::write(server.server_exe(), "not a program").unwrap();
        config.steamcmd_path = root.join("unused").display().to_string();
        let engine = Engine::new(config, false);
        engine.queued_start(0, Some(server.endpoint.clone()), Some(true));
        let said = |text: &str| engine.live()[0].log.iter().filter(|line| line.contains(text)).count();
        // The stand-in can't run, so every try of the start is used up. None of them asks for the update again.
        assert!(super::super::tests::within(Duration::from_secs(10), || said("Didn't start") == 1));
        assert_eq!(said("Not updated because the safety backup failed"), 1);
        assert_eq!(said("Starting it again on the old version."), 1);
        assert!(engine.live()[0].update_backup_failed.is_some());
        assert!(lock(&engine.queue).is_empty());
    }

    /// Two profiles on one installation whose backup folder can't be used, as a full drive can't.
    fn no_room_for_two() -> (crate::paths::TestDir, Arc<Engine>, Server) {
        let (root, original, mut server) = queued_world();
        let blocked = root.join("blocked");
        fs::write(&blocked, "file in place of a directory").unwrap();
        fs::write(server.server_exe(), "not a program").unwrap();
        server.backup_dir = blocked.display().to_string();
        let sibling = Server {
            endpoint: "sibling".into(),
            name: "sibling".into(),
            ..server.clone()
        };
        let mut config = original.config().clone();
        config.servers = vec![server.clone(), sibling];
        config.shared_cache = false;
        config.steamcmd_path = root.join("steamcmd.txt").display().to_string();
        fs::write(&config.steamcmd_path, "not a program").unwrap();
        (root, Engine::new(config, false), server)
    }

    fn backup_failures(engine: &Engine) -> usize {
        let notices = lock(&engine.notices);
        notices.list().iter().filter(|n| n.text.contains("safety backup failed")).count()
    }

    #[test]
    fn servers_sharing_an_installation_try_a_failing_safety_backup_once() {
        // The second one is in the queue by then, or has only just stopped.
        for queued in [true, false] {
            let (_root, engine, server) = no_room_for_two();
            let (sender, heard) = mpsc::channel();
            let ticket = engine.hand_off_restart_waiters(vec![sender]);
            engine.live()[1].stop_after = Some(After::UpdateRestart);
            if queued {
                lock(&engine.queue).push_back(Queued::UpdateStart(1, ticket));
            }
            assert!(engine.update_blocking(0, &server, false), "it starts on the old build");
            let sibling = engine.server(1).unwrap();
            let mut plan = engine.plan_start(1, "sibling", None);
            if queued {
                assert!(matches!(lock(&engine.queue).front(), Some(Queued::StartOnly(1))));
                assert_eq!(heard.try_recv(), Ok(false));
                engine.run_queued_start(plan, &sibling, Some(false));
            } else {
                plan.done = engine.take_restart_waiters(ticket);
                engine.run_queued_start(plan, &sibling, Some(true));
                assert_eq!(heard.recv_timeout(Duration::from_secs(10)), Ok(false));
            }
            let started = || engine.live()[1].log.iter().any(|line| line.contains("Didn't start"));
            assert!(super::super::tests::within(Duration::from_secs(20), started));
            assert_eq!(backup_failures(&engine), 1, "said once, for the one that tried");
            assert!(engine.live().iter().all(|entry| entry.update_failed));
            assert!(engine.live()[1].update_backup_failed.is_none());
        }
    }

    #[test]
    fn a_safety_backup_the_drive_has_no_room_for_says_so() {
        let (root, engine, server) = queued_world();
        tests::DRIVE_FREE.set(Some(1));
        let why = engine.back_up_for_update(0, &server).unwrap_err();
        tests::DRIVE_FREE.set(None);
        assert!(why.contains("free and it needs about"), "{why}");

        // The next one fails for a reason of its own, and that drive has room again.
        let blocked = root.join("blocked");
        fs::write(&blocked, "file in place of a directory").unwrap();
        engine.config().servers[0].backup_dir = blocked.display().to_string();
        let why = engine.back_up_for_update(0, &server).unwrap_err();
        assert!(engine.live()[0].no_room.is_some());
        assert_eq!(why, "Check the backup settings and console for queued world.");
    }

    #[test]
    fn players_stay_on_while_the_safety_backup_still_fails() {
        let (root, engine, server) = no_room_for_two();
        let asked = Arc::new(AtomicBool::new(false));
        let press = || {
            asked.store(false, Ordering::Relaxed);
            let (reached, up) = (asked.clone(), engine.clone());
            // As far as it goes with the servers up. Refused there, so that nothing really stops.
            Engine::before_update_stop(Box::new(move || {
                reached.store(true, Ordering::Relaxed);
                up.live()[0].state = State::Busy;
            }));
            for entry in engine.live().iter_mut() {
                entry.state = State::Running;
                entry.applied_line = launch::arguments(&server);
            }
            engine.update_running_server(0, &server, Some("5"));
            let _ = BEFORE_UPDATE_STOP.take();
            asked.load(Ordering::Relaxed)
        };
        assert!(press(), "the first time nothing is known yet");

        let since = Local::now() - chrono::Duration::hours(3);
        engine.live()[1].update_backup_failed = Some((since, "Old reason.".into()));
        assert!(!press());
        {
            let live = engine.live();
            assert!(live.iter().all(|entry| entry.state == State::Running && !entry.backing_up));
            assert!(live
                .iter()
                .all(|entry| entry.update_failed && entry.next_update_check.is_some_and(|at| at > Instant::now())));
            let (at, reason) = live[1].update_backup_failed.clone().unwrap();
            assert_eq!(at, since, "the same trouble keeps its row");
            assert!(reason.starts_with("Check the backup settings"), "{reason}");
        }
        assert_eq!(backup_failures(&engine), 0, "nobody is told again");

        // Another backup worked in between and ended that row, so this is new trouble.
        engine.live()[1].newest_backup = Some(Some(since + chrono::Duration::hours(1)));
        assert!(!press());
        assert!(engine.live()[1].update_backup_failed.as_ref().unwrap().0 > since);

        fs::remove_file(root.join("blocked")).unwrap();
        engine.live()[1].backing_up = true;
        for _ in 0..3 {
            assert!(!engine.backup_works_again(&server));
        }
        assert!(backup::list(&server.backups_dir()).is_empty(), "the pass before is still at it");
        engine.live()[1].backing_up = false;
        assert!(press(), "with room again the update goes on: {:?}", engine.live()[0].log);
    }

    #[test]
    fn a_cancel_or_a_changed_list_is_not_a_failed_safety_backup() {
        let (_root, engine, server) = no_room_for_two();
        let another = || {
            engine.mark_in_line(std::iter::once(0));
            let mut line = lock(&engine.update_line);
            line.waiting = VecDeque::from([(9, "another".into(), TurnPlan::Update(5))]);
        };
        let still_in_line = || lock(&engine.update_line).waiting.len();
        another();
        engine.live()[0].cancel_job.store(true, Ordering::Relaxed);
        let run = |server: &Server| engine.run_update_held(0, server, false, steam::BranchUpdate::Keep, &[1], None);
        assert_eq!(run(&server), (false, false));
        assert_eq!(tests::noted(&engine, "Update cancelled"), 1);

        engine.live()[0].cancel_job = Arc::default();
        let moved = Server {
            folder: "elsewhere".into(),
            ..server.clone()
        };
        assert_eq!(run(&moved), (true, false));
        assert_eq!(tests::noted(&engine, "It wasn't updated."), 1);
        assert_eq!((backup_failures(&engine), still_in_line()), (0, 1));
        assert!(engine.live().iter().all(|entry| entry.update_backup_failed.is_none()));

        // Nor does the failure of a server that updates by itself end Update all for the others.
        engine.live()[0].in_line = None;
        assert_eq!(run(&server), (true, false));
        assert_eq!((backup_failures(&engine), still_in_line()), (1, 1));
        another();
        assert_eq!(run(&server), (true, false));
        assert_eq!(still_in_line(), 0);
    }

    #[test]
    fn installs_wait_for_a_steamcmd_download_that_is_under_way() {
        let root = crate::paths::TestDir::new("steamcmd-wait");
        let servers = ["a", "b"].map(|id| Server {
            name: id.into(),
            endpoint: id.into(),
            folder: root.join(id).display().to_string(),
            ..Server::default()
        });
        let engine = Engine::new(
            Config {
                servers: servers.into(),
                no_save: true,
                shared_cache: false,
                steamcmd_path: String::new(),
                ..Config::default()
            },
            false,
        );
        let install = |index: usize| {
            let (sender, heard) = mpsc::channel();
            engine.steamcmd_setup.store(true, Ordering::Release);
            let id = engine.server(index).unwrap().endpoint;
            assert!(engine.update_as(index, Some(&id), false, Some(sender)) == Ok(Outcome::Queued));
            heard
        };
        let setup = |ready: bool| SteamSetup {
            engine: engine.clone(),
            done: Some(|_: bool| {}),
            ready,
        };
        let (a, b) = (install(0), install(1));
        engine.pump_queue();
        assert_eq!(
            [0, 1].map(|i| engine.waiting_for(i)),
            [Some("update"); 2],
            "both show, and neither begins"
        );
        assert_eq!(tests::noted(&engine, "Waiting for SteamCMD to finish downloading"), 1);
        engine.cancel_waiting(1);
        assert_eq!((b.try_recv(), a.try_recv()), (Ok(false), Err(mpsc::TryRecvError::Empty)));

        drop(setup(false));
        assert_eq!(a.try_recv(), Ok(false));
        assert!(lock(&engine.queue).is_empty());
        assert_eq!(tests::noted(&engine, "It wasn't installed, as SteamCMD couldn't be downloaded"), 1);

        let a = install(0);
        let steamcmd = root.join("steamcmd.txt");
        fs::create_dir_all(&*root).unwrap();
        fs::write(&steamcmd, "not a program").unwrap();
        engine.config().steamcmd_path = steamcmd.display().to_string();
        drop(setup(true));
        assert_eq!(a.try_recv(), Err(mpsc::TryRecvError::Empty), "it is still in line");
        *lock(&engine.next_queue_run) = None;
        engine.pump_queue();
        // The stand-in can't run, which shows that the install went on to use it.
        assert_eq!(a.recv_timeout(Duration::from_secs(60)), Ok(false));
        assert_eq!(tests::noted(&engine, "Install failed"), 1);
    }

    #[test]
    fn the_dashboard_says_that_an_install_waits_for_steamcmd() {
        let (_root, engine, _) = queued_world();
        lock(&engine.queue).clear();
        engine.steamcmd_setup.store(true, Ordering::Release);
        assert_eq!(engine.start_wait_reason(), None);
        lock(&engine.queue).push_back(Queued::Update(0, false));
        assert_eq!(
            engine.start_wait_reason().as_deref(),
            Some("Waiting for SteamCMD to finish downloading")
        );
    }

    #[test]
    fn a_press_for_an_update_that_update_all_holds_says_what_it_waits_for() {
        let (_root, engine, server) = no_room_for_two();
        lock(&engine.update_line).first = Some(FirstInstall {
            stopped: vec![server.endpoint.clone()],
            trying: None,
        });
        lock(&engine.queue).push_back(Queued::Update(0, false));
        assert!(engine.update_as(0, Some(&server.endpoint), false, None) == Ok(Outcome::Queued));
        assert_eq!(engine.queued(), 1);
        assert_eq!(tests::noted(&engine, "Waiting for the first installation of Update all"), 1);
        let toasts = lock(&engine.toasts);
        assert!(toasts
            .iter()
            .any(|t| t.text.contains("once the first installation of Update all is up")));
    }

    #[test]
    fn start_uses_the_old_build_while_a_failed_update_waits() {
        let (_root, original, server) = queued_world();
        let engine = Engine::new(original.config().clone(), false);
        *lock(&engine.latest_build) = Some((Instant::now(), Some("5".into())));
        {
            let mut live = engine.live();
            (live[0].update_available, live[0].update_failed) = (true, true);
            live[0].next_update_check = Some(Instant::now() + FAILED_UPDATE_WAIT);
        }
        assert!(engine.single_start_ready(0, &server.endpoint).is_ok());
        let _ = engine.start_outcome(0, Some(&server.endpoint));
        assert!(!lock(&engine.queue).iter().any(|job| matches!(job, Queued::UpdateStart(..))));
        // The wait over, the update is due again.
        engine.set_stopped(0);
        lock(&engine.queue).clear();
        engine.live()[0].next_update_check = Some(Instant::now());
        assert!(engine.single_start_ready(0, &server.endpoint).is_err());
        assert!(engine.start_outcome(0, Some(&server.endpoint)) == Ok(Outcome::Queued));
        assert!(matches!(lock(&engine.queue).front(), Some(Queued::UpdateStart(0, _))));
    }

    #[test]
    fn protection_distinguishes_a_new_install_from_missing_world_or_invalid_folder() {
        let (_root, engine, server) = queued_world();
        let saves = server.saves_dir();
        fs::remove_file(server.server_exe()).unwrap();
        fs::remove_file(saves.join("TheIsland_WP.ark")).unwrap();
        fs::write(saves.join("123.arkprofile"), "player").unwrap();
        assert!(engine.protect_install(0, &server, &[], true).is_err());
        fs::remove_file(saves.join("123.arkprofile")).unwrap();
        engine.protect_install(0, &server, &[], true).unwrap();
        fs::remove_dir(&saves).unwrap();
        engine.protect_install(0, &server, &[], true).unwrap();
        fs::write(&saves, "not a directory").unwrap();
        assert!(engine.protect_install(0, &server, &[], true).is_err());
    }

    #[test]
    fn a_backup_made_ahead_of_an_update_waits_its_turn_and_is_kept_as_one_before_an_update() {
        let (_root, engine, server) = queued_world();
        let turns = ["x", "y"].map(|other| engine.backup_line.try_enter(true, other).unwrap());
        let ahead = {
            let (engine, server) = (engine.clone(), server.clone());
            thread::spawn(move || engine.update_backup_of(0, &server, false).is_some())
        };
        thread::sleep(Duration::from_millis(700));
        assert!(backup::list(&server.backups_dir()).is_empty(), "two are being written");
        drop(turns);
        assert!(ahead.join().unwrap());
        let counts = backup::counts(&server.backups_dir(), &server.map, &server.endpoint, None);
        assert_eq!((counts.counted, counts.before_update.0), (0, 1));
    }

    #[test]
    fn an_archive_truncated_while_waiting_is_never_reused() {
        let (_root, engine, server) = queued_world();
        let made = engine.update_backup_of(0, &server, false).unwrap();
        fs::write(&made.archive, "").unwrap();
        let mut ahead = UpdateBackup::begun(engine.live()[0].run_generation);
        ahead.done = Some(Some(made));
        engine.live()[0].update_backup = Some(ahead);
        assert!(!engine.backed_up_ahead(0, &server));
    }

    #[test]
    fn start_all_backs_up_a_known_outdated_world_while_another_job_runs() {
        let (_root, engine, server) = queued_world();
        engine.back_up_ahead();
        assert!(engine.live()[0].update_backup.is_none(), "wait for the first Steam answer");
        *lock(&engine.latest_build) = Some((Instant::now(), Some("5".into())));
        engine.back_up_ahead();
        let until = Instant::now() + Duration::from_secs(60);
        while engine.live()[0].backing_up {
            assert!(Instant::now() < until, "the backup did not finish");
            thread::sleep(Duration::from_millis(10));
        }
        assert!(engine.backed_up_ahead(0, &server), "the update can reuse this archive");
        assert!(!engine.backed_up_ahead(0, &server), "only once");
        assert!(matches!(lock(&engine.queue).front(), Some(Queued::Start(0))));
    }

    #[test]
    fn start_backup_rechecks_the_build_and_the_queued_request() {
        let (root, engine, server) = queued_world();
        let eligible = || engine.queued_start_needs_backup(0, &server);
        *lock(&engine.latest_build) = Some((Instant::now(), Some("4".into())));
        assert!(!eligible(), "already current");
        *lock(&engine.latest_build) = Some((Instant::now() - crate::supervise::BUILD_FRESH, Some("5".into())));
        assert!(!eligible(), "expired Steam answer");
        *lock(&engine.latest_build) = Some((Instant::now(), Some("5".into())));
        assert!(eligible());
        engine.config().update_on_start_all = false;
        assert!(!eligible());
        engine.config().update_on_start_all = true;
        engine.config().servers[0].auto_update = false;
        assert!(!eligible());
        engine.config().servers[0].auto_update = true;
        lock(&engine.queue).clear();
        assert!(!eligible(), "cancelled");
        lock(&engine.queue).push_back(Queued::StartOnly(0));
        assert!(!eligible(), "already prepared");
        lock(&engine.queue)[0] = Queued::Start(0);
        fs::remove_file(root.join("server/steamapps/appmanifest_2430930.acf")).unwrap();
        assert!(!eligible(), "unknown installed build");
    }

    #[test]
    fn rolling_updates_recheck_capacity_before_reserving_any_shared_peer() {
        let servers: Vec<_> = ["one", "two", "other"]
            .into_iter()
            .map(|id| Server {
                endpoint: id.into(),
                folder: if id == "other" { "other".into() } else { "shared".into() },
                auto_update: true,
                ..Server::default()
            })
            .collect();
        let engine = Engine::new(
            Config {
                servers: servers.clone(),
                no_save: true,
                ..Config::default()
            },
            false,
        );
        for entry in engine.live().iter_mut() {
            entry.state = State::Running;
        }
        let competitor = engine.clone();
        Engine::before_update_stop(Box::new(move || {
            let mut live = competitor.live();
            live[2].state = State::Stopping;
            live[2].stop_after = Some(After::UpdateRestart);
        }));
        engine.stop_for_running_update(0, &servers[0], &[(1, servers[1].clone())]);
        let mut live = engine.live();
        assert_eq!(live[0].state, State::Running);
        assert_eq!(live[1].state, State::Running);
        assert!(live[0].next_update_check.is_some());
        assert_eq!(live[0].next_update_pass, live[0].next_update_check);
        live[2].state = State::Stopped;
        live[2].stop_after = None;
        live[2].after_stop = true;
        let config = Config::default();
        let open = |live: &[Live]| engine.automatic_update_window_open(&config, live, 128 << 30);
        assert!(!open(&live));
        live[2].after_stop = false;
        lock(&engine.queue).push_back(Queued::UpdateStart(2, 0));
        assert!(!open(&live));
        lock(&engine.queue).clear();
        engine.queue_busy.store(true, Ordering::Relaxed);
        assert!(!open(&live));
        engine.queue_busy.store(false, Ordering::Relaxed);
        live[2].state = State::Starting;
        live[2].started = Some(Instant::now());
        assert!(!open(&live));
        live[2].started = Some(Instant::now() - Duration::from_secs(20));
        assert!(open(&live));
        assert!(!engine.automatic_update_window_open(&config, &live, 5 << 30));
        lock(&engine.update_line).working = true;
        assert!(!open(&live));
    }

    thread_local! {
        pub(super) static DURING_REFUSAL_LOG: std::cell::Cell<Option<fn(&Engine)>> = const { std::cell::Cell::new(None) };
        pub(super) static BEFORE_UPDATE_STOP: std::cell::RefCell<Option<Box<dyn FnOnce()>>> = const { std::cell::RefCell::new(None) };
        pub(super) static BEFORE_SWEEP: std::cell::RefCell<Option<Box<dyn FnOnce()>>> = const { std::cell::RefCell::new(None) };
    }

    #[test]
    fn steamcmd_setup_requires_the_download_and_a_saved_path() {
        let root = crate::paths::TestDir::new("steamcmd-path");
        fs::create_dir_all(&*root).unwrap();
        let engine = Engine::new(
            Config {
                steamcmd_path: "previous".into(),
                no_save: true,
                ..Default::default()
            },
            false,
        );
        let settings = root.join("settings.json");
        engine.use_test_settings_target(&settings);
        let path = root.join("program");
        assert!(engine.record_steamcmd(&path, "previous").unwrap_err().contains("missing"));
        fs::write(&path, b"").unwrap();
        assert!(engine.record_steamcmd(&path, "previous").unwrap_err().contains("empty"));
        fs::write(&path, b"downloaded").unwrap();
        assert!(engine.record_steamcmd(&path, "previous").is_err());
        assert_eq!(engine.config().steamcmd_path, "previous");
        engine.config().no_save = false;
        engine.fail_saves.store(true, Ordering::SeqCst);
        assert!(engine.record_steamcmd(&path, "previous").is_err());
        assert_eq!(engine.config().steamcmd_path, "previous");
        engine.fail_saves.store(false, Ordering::SeqCst);
        engine.config().steamcmd_path = "selected meanwhile".into();
        assert!(engine.record_steamcmd(&path, "previous").is_err());
        assert_eq!(engine.config().steamcmd_path, "selected meanwhile");
        engine.record_steamcmd(&path, "selected meanwhile").unwrap();
        assert_eq!(engine.config().steamcmd_path, path.to_string_lossy());
        let saved: serde_json::Value = serde_json::from_slice(&fs::read(settings).unwrap()).unwrap();
        assert_eq!(saved["steamcmd_path"], path.to_str().unwrap());
    }

    #[test]
    fn an_update_refusal_logs_without_guards_and_leaves_a_replacement_alone() {
        let root = crate::paths::TestDir::new("update-refusal-log");
        fs::create_dir_all(&*root).unwrap();
        let engine = Engine::new(
            Config {
                servers: vec![Server {
                    endpoint: "original".into(),
                    folder: root.to_string_lossy().into_owned(),
                    ..Server::default()
                }],
                steamcmd_path: std::env::current_exe().unwrap().to_string_lossy().into_owned(),
                no_save: true,
                ..Default::default()
            },
            false,
        );
        engine.live()[0].state = State::Running;
        DURING_REFUSAL_LOG.set(Some(|engine| {
            let mut config = engine.config.try_lock().expect("config is available while logging");
            let mut live = engine.live.try_lock().expect("live state is available while logging");
            config.servers[0].endpoint = "replacement".into();
            live[0] = Live::default();
        }));

        let error = engine.update_as(0, Some("original"), false, None).unwrap_err();
        assert!(error.contains("let its backup finish"));
        assert!(DURING_REFUSAL_LOG.take().is_none());
        assert_eq!(tests::noted(&engine, "before updating"), 0);
    }

    #[test]
    fn reg_f2_whoever_asked_for_an_update_restart_is_told_once_however_it_ends() {
        let engine = Engine::new(
            Config {
                servers: vec![Server {
                    endpoint: "a".into(),
                    ..Server::default()
                }],
                no_save: true,
                ..Default::default()
            },
            false,
        );
        let server = engine.server(0).unwrap();
        let day = Local::now().date_naive();
        let stopped = |engine: &Arc<Engine>| {
            let (done, result) = mpsc::channel();
            engine.after_stop_for(0, &server, After::UpdateRestart, day, None, vec![done]);
            result
        };
        // Once stopped, the update waits in line with whoever asked for it, and a sweep for called-off
        // updates leaves them be.
        let result = stopped(&engine);
        assert!(matches!(lock(&engine.queue).front(), Some(Queued::UpdateStart(0, _))));
        // A file check asked for meanwhile waits in line too, with its own waiter.
        let (check, checked) = mpsc::channel();
        queue_update(&mut lock(&engine.queue), 0, true);
        lock(&engine.update_waiters).push(("a".into(), check));
        engine.drop_orphan_waiters();
        assert_eq!(result.try_recv(), Err(mpsc::TryRecvError::Empty));
        // Its turn takes only its own along to the update.
        assert_eq!(engine.take_restart_waiters(queued_ticket(&engine)).len(), 1);
        assert_eq!(lock(&engine.update_waiters).len(), 1, "the file check's waiter stays for the check");
        drop(result);
        lock(&engine.queue).retain(|queued| matches!(queued, Queued::Update(..)));
        // Another server on the install updated it first: that counts as this update finished, but the
        // file check still has files to check.
        let result = stopped(&engine);
        let settled = engine.detach_sibling_updates(&[0]);
        assert!(matches!(lock(&engine.queue).back(), Some(Queued::StartOnly(0))));
        settled.into_iter().for_each(|done| done.send(true).unwrap());
        assert_eq!(result.try_recv(), Ok(true));
        assert_eq!(checked.try_recv(), Err(mpsc::TryRecvError::Empty));
        lock(&engine.queue).clear();
        engine.drop_orphan_waiters();
        assert_eq!(checked.try_recv(), Ok(false));
        // Taken out of the line, it never runs, and that is said at once.
        lock(&engine.queue).clear();
        let result = stopped(&engine);
        lock(&engine.queue).clear();
        engine.drop_orphan_waiters();
        assert_eq!(result.try_recv(), Ok(false));
        // A server started again during the wait gets none of the plan, and the wait ends.
        let (done, result) = mpsc::channel();
        engine.after_stop_for(0, &server, After::UpdateRestart, day, Some(99), vec![done]);
        assert_eq!(result.try_recv(), Err(mpsc::TryRecvError::Disconnected));
        assert!(lock(&engine.queue).is_empty() && no_waiters(&engine));
    }

    /// The ticket of the first update restart in line.
    fn queued_ticket(engine: &Engine) -> u64 {
        lock(&engine.queue)
            .iter()
            .find_map(|queued| match queued {
                Queued::UpdateStart(_, ticket) => Some(*ticket),
                _ => None,
            })
            .unwrap_or(0)
    }

    /// Nobody is left waiting on an update in any store.
    fn no_waiters(engine: &Engine) -> bool {
        lock(&engine.update_waiters).is_empty() && lock(&engine.restart_waiters).waiting.is_empty()
    }

    /// Running servers "a" and "b" on one install, and "c", stopped, on it too.
    fn install_group() -> (Arc<Engine>, crate::paths::TestDir) {
        let shared = crate::paths::TestDir::new("f2-install-group");
        fs::create_dir_all(&*shared).unwrap();
        let engine = Engine::new(
            Config {
                servers: ["a", "b", "c"]
                    .into_iter()
                    .map(|endpoint| Server {
                        endpoint: endpoint.into(),
                        name: endpoint.to_uppercase(),
                        folder: shared.to_string_lossy().into_owned(),
                        tool_access: crate::config::CONTROL,
                        ..Server::default()
                    })
                    .collect(),
                restart_countdown: 5,
                cli_enabled: true,
                no_save: true,
                ..Default::default()
            },
            false,
        );
        engine.live()[0].state = State::Running;
        engine.live()[1].state = State::Running;
        (engine, shared)
    }

    #[test]
    fn switching_branch_rechecks_the_operator_before_fetching_steamcmd() {
        let (engine, _shared) = install_group();
        let auth = RestartAuth::new("operator", "remote", vec!["operate"], || Err("revoked".into()), None);
        let (done, _) = mpsc::channel();
        assert_eq!(engine.switch_to_public_as(2, "c", done, Some(auth)).unwrap_err(), "revoked");
        assert_eq!(engine.state_of(2), Some(State::Stopped));
    }

    #[test]
    fn group_restart_skips_unavailable_targets_without_leaving_grants() {
        for serial in [true, false] {
            let (engine, _shared) = install_group();
            engine.config().one_restart_at_a_time = serial;
            engine.config().servers[0].missing_secrets = vec!["missing".into()];
            let auth = RestartAuth::new("operator", "remote", vec!["operate"], || Ok(()), None);
            engine.restart_group_as(vec![(0, Some("a")), (2, Some("c"))], false, Some(auth));
            assert!(engine.peek_restart_auth("a").is_none());
            assert!(engine.peek_restart_auth("c").is_none());
            assert!(lock(&engine.pending_restarts).is_empty());
        }
    }

    #[test]
    fn rolling_updates_recheck_each_grant_at_the_end_of_the_countdown() {
        let (engine, _shared) = install_group();
        let caller = thread::current().id();
        let (denied, notices) = mpsc::channel();
        let auth = RestartAuth::new(
            "operator",
            "remote",
            vec!["operate"],
            move || {
                if thread::current().id() == caller {
                    Ok(())
                } else {
                    Err("revoked".into())
                }
            },
            Some(Arc::new(move |_| {
                let _ = denied.send(());
            })),
        );
        lock(&engine.pending_restarts).extend([0, 1]);
        let turn = ["a", "b"].map(|id| {
            engine.register_restart_auth(id, auth.clone());
            (
                usize::from(id == "b"),
                id.to_owned(),
                TurnPlan::Restart {
                    countdown: None,
                    reason: "maintenance".into(),
                    update: true,
                },
            )
        });
        assert_eq!(engine.begin_turn(&turn).len(), 2);
        assert_eq!(
            engine
                .live()
                .iter()
                .filter(|entry| entry.in_line == Some(entry.run_generation))
                .count(),
            2
        );
        for _ in 0..2 {
            notices.recv_timeout(Duration::from_secs(10)).unwrap();
        }
        assert!(engine.peek_restart_auth("a").is_none() && engine.peek_restart_auth("b").is_none());
        assert!(lock(&engine.pending_restarts).is_empty());
        assert!(lock(&engine.queue).is_empty());
    }

    #[test]
    fn a_queued_update_rechecks_the_original_operator_even_when_another_request_joins() {
        let (engine, _shared) = install_group();
        engine.config().steamcmd_path = std::env::current_exe().unwrap().to_string_lossy().into_owned();
        engine.live()[0].state = State::Updating;
        let revoked = Arc::new(AtomicBool::new(false));
        let check = revoked.clone();
        let auth = RestartAuth::new(
            "operator",
            "first",
            vec!["operate"],
            move || {
                if check.load(Ordering::SeqCst) {
                    Err("revoked".into())
                } else {
                    Ok(())
                }
            },
            None,
        );
        let (done, result) = mpsc::channel();
        engine.update_as_authorized(2, Some("c"), false, Some(done), Some(auth)).unwrap();
        engine.update_as(2, Some("c"), false, None).unwrap();
        let second = RestartAuth::new("operator", "second", vec!["operate"], || Ok(()), None);
        assert!(engine.update_as_authorized(2, Some("c"), true, None, Some(second)).is_err());
        revoked.store(true, Ordering::SeqCst);
        engine.live()[0].state = State::Running;
        engine.pump_queue();
        assert_eq!(result.try_recv(), Ok(false));
        assert_eq!(engine.live()[2].state, State::Stopped);
        assert!(lock(&engine.update_auth).is_empty());
        assert!(lock(&engine.queue).is_empty());
        assert!(no_waiters(&engine));
    }

    #[test]
    fn a_revoked_dashboard_grant_leaves_the_server_up_and_releases_the_restart() {
        for after in [After::Nothing, After::Restart] {
            let (engine, _shared) = install_group();
            // A cancelled stop can only resume a process that is still alive.
            engine.live()[0].process = Some(crate::process::Process::open_or_watch(std::process::id()).unwrap());
            let (denied, notices) = mpsc::channel();
            let auth = RestartAuth::new(
                "operator",
                "remote",
                vec!["operate"],
                || Err("revoked".into()),
                Some(Arc::new(move |_| {
                    let _ = denied.send(());
                })),
            );
            assert!(engine.stop_from_dashboard(0, "a", 0, "", after, Some(|_| 0), Some(auth)));
            notices.recv_timeout(Duration::from_secs(10)).unwrap();
            assert_eq!(engine.live()[0].state, State::Running);
            assert!(engine.peek_restart_auth("a").is_none());
            assert!(lock(&engine.queue).is_empty());
        }
    }

    #[test]
    fn an_update_countdown_rechecks_access_for_both_the_target_and_its_peer() {
        let (engine, _shared) = install_group();
        let caller = thread::current().id();
        let (denied, notices) = mpsc::channel();
        let auth = RestartAuth::new(
            "operator",
            "remote",
            vec!["operate"],
            move || {
                if thread::current().id() == caller {
                    Ok(())
                } else {
                    Err("revoked".into())
                }
            },
            Some(Arc::new(move |_| {
                let _ = denied.send(());
            })),
        );
        let (done, result) = mpsc::channel();
        engine
            .update_running_as_authorized(0, "a", Some(0), false, Some(done), Some(auth))
            .unwrap();
        for _ in 0..2 {
            notices.recv_timeout(Duration::from_secs(10)).unwrap();
        }
        assert_eq!(
            result.recv_timeout(Duration::from_secs(10)),
            Err(mpsc::RecvTimeoutError::Disconnected)
        );
        assert!(engine
            .live()
            .iter()
            .take(2)
            .all(|entry| !entry.in_countdown && entry.stop_after.is_none()));
        assert!(lock(&engine.queue).is_empty());
        assert!(engine.peek_restart_auth("a").is_none() && engine.peek_restart_auth("b").is_none());
    }

    #[test]
    fn a_stop_for_now_takes_the_place_of_the_update_countdown_of_one_server() {
        for (peer, taken) in [(State::Stopped, true), (State::Running, false)] {
            let (engine, _shared) = install_group();
            engine.config().skip_countdown_if_empty = false;
            engine.live()[1].state = peer;
            let (done, result) = mpsc::channel();
            engine
                .update_running_as_authorized(0, "a", Some(5), false, Some(done), None)
                .unwrap();
            assert!(engine.counting_down(0));
            assert_eq!(engine.stop_from_dashboard(0, "a", 0, "", After::Nothing, None, None), taken);
            assert_eq!(engine.counting_down(0), !taken, "{}", engine.stop_refusal(0, After::Nothing));
            if taken {
                assert_eq!(
                    result.recv_timeout(Duration::from_secs(10)),
                    Err(mpsc::RecvTimeoutError::Disconnected),
                    "who waits for the update hears that it is off"
                );
                assert!(lock(&engine.queue).is_empty() && !engine.live()[0].respawn_next_start);
                assert!(engine.live()[0].stop_after != Some(After::UpdateRestart));
            } else {
                engine.cancel_countdown(0);
            }
        }
    }

    #[test]
    fn reg_f2_a_group_that_changes_before_its_stop_is_reserved_stops_nobody() {
        type Change = fn(&Engine);
        let moved = LIST_MOVED;
        let busy = |name: &str, now: &str| format!("{name}, on the same install, is {now} now, so nothing was stopped. Try again.");
        // Said with b's own hold text, read once b is changed.
        let held = "b's hold";
        let changes: [(&str, Change, &str); 9] = [
            (
                "tools may only watch b now",
                |engine| engine.config().servers[1].tool_access = 1,
                crate::ipc::AFFECTS_HIDDEN_SERVER,
            ),
            (
                "b can't be started again",
                |engine| engine.config().servers[1].missing_secrets = vec!["A fixture secret".into()],
                held,
            ),
            (
                "c was started",
                |engine| engine.live()[2].state = State::Starting,
                &busy("C", "starting"),
            ),
            ("b stopped", |engine| engine.live()[1].state = State::Stopped, &busy("B", "stopped")),
            // The target itself, after the tool's own check.
            (
                "tools may only watch a now",
                |engine| engine.config().servers[0].tool_access = 1,
                crate::ipc::NO_LONGER_ALLOWED,
            ),
            // Stopped when looked at, so not stopped with it, and busy now: it may not be held for the update.
            (
                "c is busy now",
                |engine| engine.live()[2].state = State::Busy,
                &busy("C", "working"),
            ),
            // The list the install was worked out from changed: another server, or another folder.
            (
                "a server was added",
                |engine| engine.config().servers.push(Server::default()),
                moved,
            ),
            (
                "c points at another folder",
                |engine| engine.config().servers[2].folder.push_str("-elsewhere"),
                moved,
            ),
            (
                "c was renamed to another id",
                |engine| engine.config().servers[2].endpoint = "z".into(),
                moved,
            ),
        ];
        for (what, change, said) in changes {
            let (engine, _shared) = install_group();
            let worker = engine.clone();
            BEFORE_UPDATE_STOP.replace(Some(Box::new(move || {
                let live_len = worker.live().len();
                change(&worker);
                // An added server gets its live entry as the app adds one.
                if worker.config().servers.len() > live_len {
                    worker.live().push(Live::default());
                }
            })));
            let (done, result) = mpsc::channel();
            let refused = engine.update_running_as(0, "a", None, true, Some(done));
            let said = match said == held {
                true => format!(
                    "B runs from the same install and couldn't be started again: {}",
                    engine.server(1).unwrap().start_hold().unwrap()
                ),
                false => said.to_string(),
            };
            assert_eq!(refused, Err(said), "{what}");
            assert_eq!(result.try_recv(), Err(mpsc::TryRecvError::Disconnected), "{what}");
            let live = engine.live();
            assert!(
                live.iter().all(|entry| entry.stop_after.is_none() && !entry.in_countdown),
                "{what}: nothing was stopped"
            );
            assert_eq!(live[0].state, State::Running, "{what}");
        }
        // b points elsewhere while the install is worked out, so it is in neither set, and is put back before
        // the stop: the list the install came from no longer holds, so nobody is stopped.
        let (engine, _shared) = install_group();
        let folder = engine.config().servers[1].folder.clone();
        engine.config().servers[1].folder.push_str("-elsewhere");
        let worker = engine.clone();
        BEFORE_UPDATE_STOP.replace(Some(Box::new(move || worker.config().servers[1].folder = folder)));
        assert_eq!(engine.update_running_as(0, "a", None, true, None), Err(LIST_MOVED.to_string()));
        assert!(engine.live().iter().all(|entry| entry.stop_after.is_none()), "nothing was stopped");
    }

    #[test]
    fn reg_f2_calling_off_any_countdown_of_an_update_group_calls_off_all_of_it() {
        let (engine, _shared) = install_group();
        let (minutes, also) = engine.update_running_as(0, "a", None, true, None).unwrap();
        assert_eq!((minutes, also), (5, vec!["B".to_string()]));
        assert!(engine.live().iter().take(2).all(|entry| entry.in_countdown));
        assert_eq!(engine.live()[2].state, State::Stopped, "c stays down");
        // Cancelled from b's page: a goes on running too, rather than b going down for an update that never comes.
        assert!(engine.cancel_countdown_as(1, "b"));
        let live = engine.live();
        assert!(live[0].cancel.load(Ordering::Relaxed) && live[1].cancel.load(Ordering::Relaxed));
        drop(live);
        // A stop of its own isn't in the group.
        let (engine, _shared) = install_group();
        engine.update_running_as(0, "a", None, true, None).unwrap();
        engine.live()[2].state = State::Running;
        assert!(engine.stop_as(2, Some("c"), 5, "", After::Nothing, |_| true));
        engine.cancel_countdown(0);
        assert!(!engine.live()[2].cancel.load(Ordering::Relaxed), "c's own stop goes on");
        // Auto update switched off on one of them calls off the update for all.
        let (engine, _shared) = install_group();
        engine.config().servers.iter_mut().for_each(|server| server.auto_update = true);
        engine.update_running_as(0, "a", None, false, None).unwrap();
        engine
            .edit_server("b", |config, index, _| {
                config.servers[index].auto_update = false;
                Ok(true)
            })
            .unwrap();
        let live = engine.live();
        assert!(live[0].cancel.load(Ordering::Relaxed) && live[1].cancel.load(Ordering::Relaxed));
        drop(live);
        // A tool that may only watch b can't call off the countdown it shares with a, and changes nothing.
        let (engine, _shared) = install_group();
        engine.update_running_as(0, "a", None, true, None).unwrap();
        engine.config().servers[1].tool_access = 1;
        assert_eq!(engine.cancel_countdown_as_allowed(0, "a", crate::ipc::controls), Err(()));
        assert!(engine.live().iter().take(2).all(|entry| !entry.cancel.load(Ordering::Relaxed)));
        // Nor once b has left its countdown for its save: b is still one the update stops.
        {
            let mut live = engine.live();
            live[1].in_countdown = false;
            live[1].countdown = None;
        }
        assert_eq!(engine.cancel_countdown_as_allowed(0, "a", crate::ipc::controls), Err(()));
        assert!(!engine.live()[0].cancel.load(Ordering::Relaxed), "a counts on");
        engine.config().servers[1].tool_access = crate::config::CONTROL;
        engine.live()[1].in_countdown = true;
        assert_eq!(engine.cancel_countdown_as_allowed(0, "a", crate::ipc::controls), Ok(true));
        assert!(engine.live().iter().take(2).all(|entry| entry.cancel.load(Ordering::Relaxed)));
        // A tool switching a's auto update off, which calls the group off, needs b too: nothing changes without it.
        let (engine, _shared) = install_group();
        engine.config().servers.iter_mut().for_each(|server| server.auto_update = true);
        engine.update_running_as(0, "a", None, true, None).unwrap();
        engine.config().servers[1].tool_access = 1;
        let off = |engine: &Arc<Engine>| {
            engine.edit_server_as("a", true, |config, index, _| {
                config.servers[index].auto_update = false;
                Ok(true)
            })
        };
        assert_eq!(off(&engine), Err(crate::ipc::AFFECTS_HIDDEN_SERVER.to_string()));
        assert!(engine.config().servers[0].auto_update, "the setting is as it was");
        assert!(engine.live().iter().take(2).all(|entry| !entry.cancel.load(Ordering::Relaxed)));
        engine.config().servers[1].tool_access = crate::config::CONTROL;
        assert_eq!(off(&engine), Ok(()));
        assert!(!engine.config().servers[0].auto_update);
        assert!(engine.live().iter().take(2).all(|entry| entry.cancel.load(Ordering::Relaxed)));
    }

    #[test]
    fn reg_f2_an_update_restart_taken_out_of_line_is_answered_before_any_sweep() {
        let engine = Engine::new(
            Config {
                servers: vec![Server {
                    endpoint: "a".into(),
                    ..Server::default()
                }],
                no_save: true,
                ..Default::default()
            },
            false,
        );
        let server = engine.server(0).unwrap();
        let day = Local::now().date_naive();
        type Removal = fn(&Engine);
        let removals: [(&str, Removal); 2] = [
            ("restarts called off", |engine| engine.cancel_restarts()),
            ("the download failed", |engine| engine.give_up_queued_updates()),
        ];
        for (what, remove) in removals {
            let (done, result) = mpsc::channel();
            engine.after_stop_for(0, &server, After::UpdateRestart, day, None, vec![done]);
            let result = Arc::new(Mutex::new(result));
            let heard = Arc::new(Mutex::new(None));
            let (seen, told) = (result.clone(), heard.clone());
            BEFORE_SWEEP.replace(Some(Box::new(move || *lock(&told) = Some(lock(&seen).try_recv()))));
            remove(&engine);
            assert_eq!(
                *lock(&heard),
                Some(Ok(false)),
                "{what}: answered as its entry left, before the sweep"
            );
            assert!(no_waiters(&engine), "{what}");
            lock(&engine.queue).clear();
        }
    }

    #[test]
    fn reg_f2_a_waiter_taken_out_of_line_never_hears_a_later_update_restart() {
        let engine = Engine::new(
            Config {
                servers: vec![Server {
                    endpoint: "a".into(),
                    ..Server::default()
                }],
                no_save: true,
                ..Default::default()
            },
            false,
        );
        let server = engine.server(0).unwrap();
        let day = Local::now().date_naive();
        let (old, old_result) = mpsc::channel();
        engine.after_stop_for(0, &server, After::UpdateRestart, day, None, vec![old]);
        // Restarts are called off: the queue lets go of it, and before the sweep that follows another
        // update restart of the same server is handed on.
        lock(&engine.queue).retain(|queued| !matches!(queued, Queued::UpdateStart(..)));
        let (new, new_result) = mpsc::channel();
        engine.after_stop_for(0, &server, After::UpdateRestart, day, None, vec![new]);
        engine.drop_orphan_waiters();
        assert_eq!(old_result.try_recv(), Ok(false), "the one taken out of line hears so at once");
        let bound = engine.take_restart_waiters(queued_ticket(&engine));
        assert_eq!(bound.len(), 1, "the turn takes only the waiter of the update restart in line");
        bound[0].send(true).unwrap();
        assert_eq!(new_result.try_recv(), Ok(true));
        // An ordinary start lines up an update restart of its own in that gap: it holds no ticket, so the
        // waiter of the one taken out of line hears it ended rather than that start's result.
        lock(&engine.queue).clear();
        let (old, old_result) = mpsc::channel();
        engine.after_stop_for(0, &server, After::UpdateRestart, day, None, vec![old]);
        lock(&engine.queue).retain(|queued| !matches!(queued, Queued::UpdateStart(..)));
        {
            engine.config().servers[0].auto_update = true;
            engine.live()[0].update_available = true;
        }
        let _ = engine.start_outcome(0, Some("a"));
        assert!(
            matches!(lock(&engine.queue).front(), Some(Queued::UpdateStart(0, 0))),
            "{:?}",
            lock(&engine.queue).front().map(Queued::index)
        );
        engine.drop_orphan_waiters();
        assert_eq!(old_result.try_recv(), Ok(false));
        assert!(engine.take_restart_waiters(queued_ticket(&engine)).is_empty());
        assert!(no_waiters(&engine));
    }

    #[test]
    fn reg_f2_an_update_restarts_turn_takes_its_waiter_to_the_update_and_tells_it_how_that_went() {
        let engine = Engine::new(
            Config {
                servers: vec![Server {
                    endpoint: "a".into(),
                    folder: "C:/hub-f2-turn".into(),
                    ..Server::default()
                }],
                // Any file stands in for SteamCMD, as nothing here runs it.
                steamcmd_path: std::env::current_exe().unwrap().to_string_lossy().into_owned(),
                no_save: true,
                ..Default::default()
            },
            false,
        );
        let server = engine.server(0).unwrap();
        // The last try at this install's build failed, so the update before the start is skipped.
        let branch = steam::installed_branch(server.folder.as_ref()).to_ascii_lowercase();
        lock(&engine.stale_steam_updates).insert((folder_key(&server.folder), branch), "1".into());
        let (done, result) = mpsc::channel();
        engine.after_stop_for(0, &server, After::UpdateRestart, Local::now().date_naive(), None, vec![done]);
        engine.pump_queue();
        assert!(lock(&engine.queue).is_empty(), "its turn came");
        assert!(no_waiters(&engine), "bound to the start as it left the queue");
        assert_eq!(
            result.recv_timeout(Duration::from_secs(10)),
            Ok(false),
            "the update didn't run, and the waiter hears so before the start"
        );
    }

    #[test]
    fn a_refused_primary_update_stop_leaves_its_peers_running() {
        let engine = Engine::new(
            Config {
                servers: ["primary", "peer"]
                    .into_iter()
                    .map(|endpoint| Server {
                        endpoint: endpoint.into(),
                        ..Server::default()
                    })
                    .collect(),
                restart_countdown: 5,
                no_save: true,
                ..Default::default()
            },
            false,
        );
        for entry in engine.live().iter_mut() {
            entry.state = State::Running;
        }
        let validated = Arc::new(std::sync::Barrier::new(2));
        let changed = Arc::new(std::sync::Barrier::new(2));
        let worker = engine.clone();
        let (reached, resume) = (validated.clone(), changed.clone());
        let stop = thread::spawn(move || {
            let primary = worker.server(0).unwrap();
            let peers = [(1, worker.server(1).unwrap())];
            BEFORE_UPDATE_STOP.replace(Some(Box::new(move || {
                reached.wait();
                resume.wait();
            })));
            worker.stop_for_running_update(0, &primary, &peers);
        });
        validated.wait();
        engine.live()[0].state = State::Stopped;
        changed.wait();
        stop.join().unwrap();

        let live = engine.live();
        assert_eq!(live[1].state, State::Running);
        assert!(live[1].countdown.is_none());
    }

    #[test]
    fn an_auto_update_stop_ignores_a_reordered_or_removed_peer() {
        let shared = crate::paths::TestDir::new("auto-update-stops");
        let elsewhere = crate::paths::TestDir::new("auto-update-other");
        fs::create_dir_all(&*shared).unwrap();
        fs::create_dir_all(&*elsewhere).unwrap();
        let engine = Engine::new(
            Config {
                servers: [("first", &shared), ("peer", &shared), ("other", &elsewhere)]
                    .into_iter()
                    .map(|(endpoint, folder)| Server {
                        endpoint: endpoint.into(),
                        folder: folder.to_string_lossy().into_owned(),
                        ..Server::default()
                    })
                    .collect(),
                no_save: true,
                ..Default::default()
            },
            false,
        );
        for entry in engine.live().iter_mut() {
            entry.state = State::Running;
        }
        let first = engine.server(0).unwrap();
        let peers = engine.running_update_peers(0, &first);
        assert_eq!(peers.len(), 1);
        assert_eq!(peers[0].1.endpoint, "peer");
        {
            let mut config = engine.config();
            let mut live = engine.live();
            config.servers.swap(1, 2);
            live.swap(1, 2);
        }
        engine.stop_for_running_update(0, &first, &peers);
        assert!(engine.live().iter().all(|entry| entry.state == State::Running));
        {
            let mut config = engine.config();
            let mut live = engine.live();
            config.servers.remove(2);
            live.remove(2);
        }
        engine.stop_for_running_update(0, &first, &peers);
        assert!(engine.live().iter().all(|entry| entry.state == State::Running));
    }
}
