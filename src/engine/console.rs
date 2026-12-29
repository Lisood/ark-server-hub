//! The remote console of a running server, and what is asked over it.
use super::*;

impl Engine {
    /// Verify the permanent profile and capture its actual process, not its next-start settings.
    pub(crate) fn active_run(&self, index: usize, expected: &str) -> Result<ActiveRun, String> {
        let config = self.config();
        let server = config.servers.get(index).filter(|s| s.endpoint == expected).ok_or(LIST_MOVED)?;
        let live = self.live();
        let entry = live.get(index).ok_or("The server isn't running")?;
        if entry.state == State::Stopping && !entry.in_countdown {
            return Err("The server is shutting down".into());
        }
        if !takes_commands(entry) || !entry.process.as_ref().is_some_and(Process::alive) {
            return Err("The server isn't running".into());
        }
        if entry.active_binds().is_none() {
            return Err("This run's console address isn't known; restart the server to use its console".into());
        }
        Ok(ActiveRun::capture(index, server, entry))
    }

    pub(super) fn current_process(run: &ActiveRun, entry: &Live, allowed: &impl Fn(&Live) -> bool) -> bool {
        allowed(entry) && run.key.same_process(entry) && entry.process.as_ref().is_some_and(Process::alive)
    }

    pub(crate) fn run_current(&self, run: &ActiveRun, allowed: &impl Fn(&Live) -> bool) -> bool {
        self.with_session(&run.key, |entry| Self::current_process(run, entry, allowed))
            .unwrap_or(false)
    }

    /// Never falls back to profile settings on a stopped server or reuses another run's connection.
    pub(super) fn command_on(
        &self,
        run: &ActiveRun,
        command: &str,
        allowed: &impl Fn(&Live) -> bool,
    ) -> Result<crate::rcon::Answer, (bool, String)> {
        let stale = || {
            (
                false,
                "The selected server run ended or changed before the command could be sent".into(),
            )
        };
        if !self.run_current(run, allowed) {
            return Err(stale());
        }
        if !run.binds.rcon_enabled {
            return Err((false, "Allow console access is off under Launch options".into()));
        }
        if run.binds.guessed {
            return Err((
                false,
                "This run's console address could not be verified after reconnecting; restart it from the app".into(),
            ));
        }
        let password = run.password.as_deref().ok_or((
            false,
            "This run's console settings could not be verified; restart it from the app".into(),
        ))?;
        let addr = rcon_addr(&run.binds).ok_or((false, "Bad RCON address".into()))?;
        // The stop preflight must come back quickly even when authentication works.
        let deadline = (command == "Heartbeat").then(|| Instant::now() + crate::rcon::LOGIN_TIMEOUT);
        let mut client = match deadline {
            Some(at) => Rcon::connect_before(addr, password, at),
            None => Rcon::connect(addr, password),
        }
        .map_err(|e| (false, e.to_string()))?;
        if !self.run_current(run, allowed) {
            return Err(stale());
        }
        let answer = match deadline {
            Some(at) => client.run_checked_before(command, at),
            None => client.run_checked(command),
        }
        .map_err(|(sent, e)| (sent, e.to_string()));
        let answer = self.noting_dinos(&run.key.endpoint, command, answer)?;
        self.with_session(&run.key, |entry| entry.last_answer = Some(Instant::now()));
        Ok(answer)
    }

    /// Notes a sent `command` that clears the wild dinos, whoever asked for it and even if no answer came.
    fn noting_dinos(
        &self,
        endpoint: &str,
        command: &str,
        answer: Result<crate::rcon::Answer, (bool, String)>,
    ) -> Result<crate::rcon::Answer, (bool, String)> {
        let sent = !matches!(answer, Err((false, _)));
        if sent && command.to_ascii_lowercase().contains("destroywilddinos") {
            self.wild_dinos_cleared(endpoint);
        }
        answer
    }

    pub(crate) fn rcon_on(&self, run: &ActiveRun, command: &str) -> Result<crate::rcon::Answer, String> {
        self.command_on(run, command, &takes_commands).map_err(|(_, error)| error)
    }

    /// As `rcon_on`, preserving whether the command was already sent before an error occurred.
    pub(crate) fn rcon_checked_on(&self, run: &ActiveRun, command: &str) -> Result<crate::rcon::Answer, (bool, String)> {
        self.command_on(run, command, &takes_commands)
    }

    /// A successful reply means the command went out, not that the world already reached disk.
    /// The same confirmation used by the desktop monitors the targeted run in the background.
    /// What is returned hears whether it was written, or after how many seconds that wasn't seen.
    pub(crate) fn request_world_save(self: &Arc<Self>, run: ActiveRun) -> Result<mpsc::Receiver<Result<(), u64>>, String> {
        let engine = self.clone();
        let (done, result) = mpsc::channel();
        self.submit_world_save(run, move |saved| {
            if let Err(waited) = saved {
                engine.toast(format!("The remote world save was not confirmed ({waited} s). See the console."));
            }
            let _ = done.send(saved);
        })?;
        Ok(result)
    }

    pub(super) fn submit_world_save(
        self: &Arc<Self>,
        run: ActiveRun,
        finished: impl FnOnce(Result<(), u64>) + Send + 'static,
    ) -> Result<(), String> {
        // A countdown can end while the save is written, which the stop's own save then waits for too.
        let up = |entry: &Live| matches!(entry.state, State::Running | State::Stopping);
        let pending = Arc::new(());
        let ended = "The selected server run ended or changed before the save could be sent";
        self.with_session(&run.key, |entry| {
            if !Self::current_process(&run, entry, &takes_commands) {
                return Err(ended);
            }
            if entry
                .world_save_pending
                .as_ref()
                .is_some_and(|(generation, save)| *generation == run.key.generation && save.strong_count() != 0)
            {
                return Err("A world save for this server is already waiting for confirmation");
            }
            entry.world_save_pending = Some((run.key.generation, Arc::downgrade(&pending)));
            Ok(())
        })
        .ok_or(ended)??;
        let before = run.world.as_deref().and_then(world_stamp);
        let began = Instant::now();
        match self.command_on(&run, "SaveWorld", &takes_commands) {
            Ok(_) | Err((true, _)) => {}
            Err((false, error)) => return Err(error),
        }
        let asked = Local::now();
        self.with_session(&run.key, |entry| {
            entry.note("Save requested; waiting for the world to be written");
            entry.last_world_save = Some((asked, None));
        });
        let engine = self.clone();
        thread::Builder::new()
            .spawn(move || {
                let _pending = pending;
                let saved = engine.wait_for_world(&run, before, began, waits().save_wait, &up);
                // Written down even when that run has ended or another began, but never as another save's result.
                if let Some(index) = engine.place_of(run.key.index, &run.key.endpoint) {
                    if let Some((_, result)) = engine
                        .live()
                        .get_mut(index)
                        .and_then(|entry| entry.last_world_save.as_mut())
                        .filter(|(at, _)| *at == asked)
                    {
                        *result = Some((Local::now(), saved.is_ok()));
                    }
                }
                finished(saved);
            })
            .map_err(|error| format!("The save was requested, but its disk write could not be monitored: {error}"))?;
        Ok(())
    }

    pub(crate) fn rcon(&self, server: &Server, command: &str) -> Result<String, String> {
        self.rcon_answer(server, command).map(|answer| answer.text).map_err(|(_, e)| e)
    }

    /// The binds `server`'s run was started with and whether its process is being followed, found by
    /// the server's id, as callers hold a copy of its settings, not its place in the list. The settings
    /// and the live state are held together, in the order removing a server takes them, so a removal or
    /// reorder can't come between finding the place and reading it. Must not be called while either is held.
    fn run_of(&self, server: &Server) -> (Option<launch::Effective>, bool) {
        if server.endpoint.is_empty() {
            return (None, false);
        }
        let config = self.config();
        let live = self.live();
        let entry = config
            .servers
            .iter()
            .position(|s| s.endpoint == server.endpoint)
            .and_then(|index| live.get(index));
        entry.map_or((None, false), |l| (l.run_binds.clone(), l.process.is_some()))
    }

    /// The active binds, or the planned binds for a server without a process.
    pub(crate) fn binds_of(&self, server: &Server) -> launch::Effective {
        let (run, running) = self.run_of(server);
        launched_binds(run.as_ref(), running, server)
    }

    pub(super) fn console_login(&self, server: &Server) -> Result<(launch::Effective, String), String> {
        let config = self.config();
        let live = self.live();
        let entry = config.servers.iter().zip(live.iter()).find_map(|(stored, entry)| {
            (stored.endpoint == server.endpoint
                && (!server.endpoint.is_empty() || stored.folder == server.folder)
                && entry.process.is_some())
            .then_some(entry)
        });
        let Some(entry) = entry else {
            // A stopped, explicitly selected profile can still run a health check with its own settings.
            return Ok((launch::effective(server), server.rcon_password.clone()));
        };
        let binds = entry
            .run_binds
            .as_ref()
            .filter(|binds| !binds.guessed)
            .ok_or("This run's console address could not be verified; restart it from the app")?;
        let password = entry
            .run_password
            .as_ref()
            .ok_or("This run's console password is unavailable; restart it from the app")?;
        Ok((binds.clone(), password.clone()))
    }

    /// As `rcon`, also saying whether the answer is known to be whole, for a reply that replaces saved state.
    pub(crate) fn rcon_checked(&self, server: &Server, command: &str) -> Result<crate::rcon::Answer, String> {
        self.rcon_answer(server, command).map_err(|(_, e)| e)
    }

    fn rcon_answer(&self, server: &Server, command: &str) -> Result<crate::rcon::Answer, (bool, String)> {
        let unsent = |e: String| (false, e);
        let (binds, password) = self.console_login(server).map_err(unsent)?;
        if !binds.rcon_enabled {
            return Err(unsent("Allow console access is off under Launch options".into()));
        }
        let addr = rcon_addr(&binds).ok_or_else(|| unsent("Bad RCON address".into()))?;
        self.noting_dinos(&server.endpoint, command, self.rcon_linked((addr, password), command, || true))
            .map_err(|(sent, e)| (sent, if sent { e } else { guessed_note(&binds, e) }))
    }

    /// As `rcon_on`, over the connection kept to this run's console, for callers that may ask again and again.
    pub(crate) fn rcon_kept(&self, run: &ActiveRun, command: &str) -> Result<crate::rcon::Answer, String> {
        let current = || self.run_current(run, &takes_commands);
        let known = run.binds.rcon_enabled && !run.binds.guessed && current();
        match rcon_addr(&run.binds).zip(run.password.clone()).filter(|_| known) {
            Some(key) => self
                .noting_dinos(&run.key.endpoint, command, self.rcon_linked(key, command, current))
                .map_err(|(_, error)| error),
            // It says why.
            None => self.rcon_on(run, command),
        }
    }

    /// One command on the connection kept to that console, or on a new one, which is then kept. Only while
    /// `go_on` says so. An old run's connection is let go as it stops (`forget_rcon`).
    pub(super) fn rcon_linked(
        &self,
        key: (SocketAddr, String),
        command: &str,
        go_on: impl Fn() -> bool,
    ) -> Result<crate::rcon::Answer, (bool, String)> {
        let kept = lock(&self.rcon_links).get(&key).cloned();
        let mut replace = true;
        if let Some(link) = kept {
            // A command still running on it (a long SaveWorld) isn't waited for: this one gets a
            // connection of its own.
            match link.try_lock() {
                Ok(mut client) if client.is_open() => {
                    let result = client.run_checked(command);
                    drop(client);
                    // An answer cut off at the deadline or size cap has more still coming, which would be read as the next command's reply.
                    if result.as_ref().map_or(true, |answer| !answer.complete) {
                        // Not tried again: the command may have run before the error.
                        lock(&self.rcon_links).retain(|_, kept| !Arc::ptr_eq(kept, &link));
                    }
                    return result.map_err(|(sent, e)| (sent, e.to_string()));
                }
                Ok(_) => {}
                Err(_) => replace = false,
            }
        }
        let mut client = Rcon::connect(key.0, &key.1).map_err(|e| (false, e.to_string()))?;
        if !go_on() {
            return Err((
                false,
                "The selected server run ended or changed before the command could be sent".into(),
            ));
        }
        let reply = client.run_checked(command).map_err(|(sent, e)| (sent, e.to_string()))?;
        if replace && reply.complete {
            lock(&self.rcon_links).insert(key, Arc::new(Mutex::new(client)));
        }
        Ok(reply)
    }

    /// Lets go of a stopped server's console connection: the one its last run was reached on, and
    /// the one its settings give now.
    pub(crate) fn forget_rcon(&self, server: &Server) {
        let (run, _) = self.run_of(server);
        let addrs: Vec<SocketAddr> = run.iter().chain(Some(&launch::effective(server))).filter_map(rcon_addr).collect();
        lock(&self.rcon_links).retain(|(at, _), _| !addrs.contains(at));
    }

    /// Asks every running server to save its world, all at once, as Windows is ending the session. Nothing is
    /// ever sent: the channel closes once each save was seen, refused or given up on.
    pub(crate) fn save_all_worlds(self: &Arc<Self>) -> std::sync::mpsc::Receiver<()> {
        let (done, all) = std::sync::mpsc::channel();
        let endpoints: Vec<String> = self.config().servers.iter().map(|s| s.endpoint.clone()).collect();
        for (index, endpoint) in endpoints.into_iter().enumerate() {
            // Not running, or stopping, which saves by itself.
            let Ok(run) = self.active_run(index, &endpoint) else { continue };
            let (engine, done) = (self.clone(), done.clone());
            thread::spawn(move || {
                let name = run.key.name.clone();
                let told = name.clone();
                let asked = engine.submit_world_save(run, move |saved| {
                    if let Err(waited) = saved {
                        write_app_log(
                            &told,
                            &format!("The save before Windows ends the session was not confirmed ({waited} s)"),
                        );
                    }
                    drop(done);
                });
                if let Err(error) = asked {
                    write_app_log(
                        &name,
                        &format!("The world could not be saved before Windows ends the session: {error}"),
                    );
                }
            });
        }
        all
    }

    /// Whether closing now would cut something short that servers don't carry on with by themselves.
    pub(crate) fn close_cuts_short(&self) -> bool {
        self.queued() > 0
            || self.file_work_running()
            || self
                .live()
                .iter()
                .any(|l| !matches!(l.state, State::Stopped | State::Running) || l.countdown.is_some() || l.job.is_some())
    }

    /// Whether a restart or an update is part way: closed now, a server it stopped would stay down.
    pub(crate) fn restart_under_way(&self) -> bool {
        // One taken off the queue counts as busy before the queue is let go (`pump_queue`).
        let queued = {
            let queue = lock(&self.queue);
            self.queue_busy.load(Ordering::Relaxed) || !queue.is_empty()
        };
        queued
            || self.live().iter().any(|l| {
                l.after_stop || l.start_waits() || l.launching || l.state.is_steam_job()
                // Until what follows the stop has begun and is over, for which it is cleared.
                || matches!(l.state, State::Stopping | State::Stopped) && l.stop_after.is_some_and(|after| !matches!(after, After::Nothing))
            })
    }

    /// Whether Windows is ending the session, and so the servers, now. Believed for `SESSION_END_LIMIT` at most, as
    /// what Windows says may never clear, and until then crashes aren't told and nothing is started by itself.
    pub(crate) fn session_ending(&self) -> bool {
        #[cfg(test)]
        self.session_asked.fetch_add(1, Ordering::SeqCst);
        self.session_ending_at(self.windows_says_ending(), Instant::now())
    }

    pub(super) fn today(&self) -> NaiveDate {
        #[cfg(test)]
        if let Some(day) = *lock(&self.pretend_today) {
            return day;
        }
        Local::now().date_naive()
    }

    /// What Windows says of it, however long it has been saying so.
    pub(crate) fn windows_says_ending(&self) -> bool {
        #[cfg(test)]
        if self.pretend_session_ending.load(Ordering::SeqCst) {
            return true;
        }
        crate::process::session_ending()
    }

    /// As `session_ending`, from what Windows `says` at `now`. Takes no other lock, as it is asked with them held.
    pub(super) fn session_ending_at(&self, says: bool, now: Instant) -> bool {
        let mut seen = lock(&self.session_end_seen);
        if !says {
            *seen = None;
            return false;
        }
        let (first, _) = *seen.get_or_insert((now, false));
        now.saturating_duration_since(first) < SESSION_END_LIMIT
    }

    /// As if Windows had said it for as long as it is believed.
    #[cfg(windows)]
    #[cfg(test)]
    pub(crate) fn pretend_session_end_stuck(&self) {
        if let Some(long_ago) = Instant::now().checked_sub(SESSION_END_LIMIT) {
            *lock(&self.session_end_seen) = Some((long_ago, false));
        }
    }

    /// Tells, once, that the end of the session hasn't come and the servers are looked after again.
    pub(crate) fn tell_session_stuck(&self) {
        if self.session_ending() {
            return;
        }
        // Still seen, so it isn't over but past its limit.
        let stuck = lock(&self.session_end_seen)
            .as_mut()
            .is_some_and(|(_, told)| !std::mem::replace(told, true));
        if stuck {
            self.fail(None, &format!("Windows has said for {} minutes that it is shutting down or signing out, and hasn't. Servers are looked after again as usual, so finish or cancel the shutdown.", SESSION_END_LIMIT.as_secs() / 60));
        }
    }

    /// Saves the world now and says how it went. The console's answer only means the save was asked
    /// for, so "World saved" waits for the world file to be written, as a stop does.
    pub fn save_world(self: &Arc<Self>, index: usize) {
        let Some(server) = self.server(index) else { return };
        let run = match self.active_run(index, &server.endpoint) {
            Ok(run) => run,
            Err(error) => {
                self.toast(format!("Could not save the world: {error}"));
                return;
            }
        };
        let engine = self.clone();
        thread::spawn(move || {
            let app = engine.clone();
            match engine.submit_world_save(run, move |result| {
                app.toast(match result {
                    Ok(()) => "World saved".to_string(),
                    Err(waited) => format!("The world save was not confirmed ({waited} s). See the console."),
                })
            }) {
                Ok(()) => engine.toast("Save requested. Wait for \"World saved\" before copying or stopping the world."),
                Err(error) => engine.toast(format!("Could not save the world: {error}")),
            }
        });
    }

    /// Sends one console command and logs the reply, off the UI thread.
    pub fn send_command(self: &Arc<Self>, index: usize, command: String) {
        self.send_command_as(index, None, command);
    }

    pub(crate) fn send_command_as(self: &Arc<Self>, index: usize, expected: Option<&str>, command: String) {
        let server;
        let endpoint = match expected {
            Some(endpoint) => endpoint,
            None => {
                let Some(current) = self.server(index) else { return };
                server = current;
                &server.endpoint
            }
        };
        let run = match self.active_run(index, endpoint) {
            Ok(run) => run,
            Err(error) if expected.is_some() && error == LIST_MOVED => return,
            Err(error) => {
                self.toast(format!("Could not reach the server: {error}"));
                return;
            }
        };
        let engine = self.clone();
        thread::spawn(move || {
            let result = engine.rcon_on(&run, &command);
            if let Err(error) = &result {
                engine.toast(format!("Could not reach the server: {error}"));
            }
            engine.with_session(&run.key, |entry| {
                if !run.key.same_process(entry) {
                    return;
                }
                entry.console_down = run.binds.rcon_enabled && result.is_err();
                entry.note(format!("> {command}"));
                let reply = result.map_or_else(
                    |e| format!("Failed: {e}"),
                    |answer| {
                        if answer.complete {
                            answer.text
                        } else {
                            format!("{} [incomplete reply]", answer.text)
                        }
                    },
                );
                if !reply.is_empty() {
                    entry.note(reply);
                }
            });
        });
    }

    /// Ask for a refresh over RCON. HTTP delivery is recorded separately, including normal polling.
    pub(crate) fn refresh_dynamic_as(self: &Arc<Self>, index: usize, expected: &str) -> bool {
        let (server, session) = {
            let config = self.config();
            let Some(server) = config
                .servers
                .get(index)
                .filter(|server| server.dynamic_enabled && server.endpoint == expected)
            else {
                return false;
            };
            let mut live = self.live();
            let Some(entry) = live.get_mut(index) else { return false };
            if entry.dynamic_refreshing
                || entry.state != State::Running
                || !entry.can_publish_live_settings()
                || !launched_binds(entry.run_binds.as_ref(), true, server).rcon_enabled
            {
                return false;
            }
            entry.dynamic_refreshing = true;
            entry.dynamic_retry = Some(Instant::now() + DYNAMIC_RETRY);
            "Asking the game to read the rates…".clone_into(&mut entry.dynamic_status);
            (server.clone(), entry.cancel.clone())
        };
        let engine = self.clone();
        thread::spawn(move || {
            let result = engine.rcon(&server, "ForceUpdateDynamicConfig");
            let config = engine.config();
            let Some(index) = config.servers.iter().position(|stored| stored.endpoint == server.endpoint) else {
                return;
            };
            let enabled = config.servers[index].dynamic_enabled;
            let mut live = engine.live();
            if let Some(entry) = live.get_mut(index) {
                if entry.finish_dynamic_refresh(&session) && enabled {
                    entry.dynamic_status = result.map_or_else(
                        |error| format!("The game couldn't be asked to read the rates: {error}"),
                        |_| "The game was asked to read the rates. Read by the game shows when it has.".into(),
                    );
                }
            }
        });
        true
    }
}
