//! Stopping a server: countdowns, saves, kills and what follows a stop.
use super::*;

pub(crate) fn countdown_text(seconds: u32, reason: &str, texts: &StopTexts) -> String {
    if seconds <= 10 {
        return format!("{seconds}...");
    }
    let start = Some(texts.start.trim()).filter(|t| !t.is_empty()).unwrap_or(STOP_START);
    if seconds < 60 {
        return format!("{start} {seconds} {}", texts.seconds.trim());
    }
    let (count, word) = (seconds.div_ceil(60), texts.minutes.trim());
    let word = if count == 1 {
        word.strip_suffix(['s', 'S']).unwrap_or(word)
    } else {
        word
    };
    let mut text = format!("{start} {count} {word}");
    if !reason.trim().is_empty() {
        text = format!("{text} {}", reason.trim());
    }
    if !texts.end.trim().is_empty() {
        text = format!("{text}. {}.", texts.end.trim());
    }
    text
}

impl Engine {
    /// Force stop from a button, which also tells the user that auto start is on hold.
    pub fn kill_by_user(&self, index: usize) {
        if self.config().servers.get(index).is_some_and(|s| s.auto_start) {
            self.note_pause(index, self.auto_start_pause());
        }
        self.kill(index);
    }

    /// Force stop. Anything that was going to happen after the stop is called off too.
    pub fn kill(&self, index: usize) {
        let pause = self.auto_start_pause();
        let run = {
            let config = self.config();
            let mut live = self.live();
            let Some((server, entry)) = config.servers.get(index).zip(live.get_mut(index)) else {
                return;
            };
            self.force_requested(index, entry, pause);
            RunKey::capture(index, server, entry)
        };
        self.terminate_run(&run, |_| true);
    }

    /// Force stop of the server `expected` names, only while it is that one at `index` and is up,
    /// both checked in the hold that calls off what follows. An up server and those before it can't
    /// be removed, so the place stays its own. Returns whether Windows ended the process.
    pub(crate) fn kill_as(&self, index: usize, expected: &str) -> Result<Killed, String> {
        self.kill_as_if(index, expected, |_, _| true)
    }

    pub(crate) fn kill_as_if(&self, index: usize, expected: &str, current: impl FnOnce(&Server, &Live) -> bool) -> Result<Killed, String> {
        let pause = self.auto_start_pause();
        let run = {
            let config = self.config();
            let server = config.servers.get(index).filter(|s| s.endpoint == expected).ok_or(LIST_MOVED)?;
            let mut live = self.live();
            let Some(entry) = live.get_mut(index) else {
                return Err(LIST_MOVED.into());
            };
            if !matches!(entry.state, State::Running | State::Starting | State::Stopping) {
                return Err("The server isn't running".into());
            }
            if !current(server, entry) {
                return Err("The profile, its settings, or its running process changed".into());
            }
            self.force_requested(index, entry, pause);
            RunKey::capture(index, server, entry)
        };
        Ok(self.terminate_run(&run, |_| true))
    }

    fn force_requested(&self, index: usize, entry: &mut Live, pause: Duration) {
        entry.cancel.store(true, Ordering::Relaxed);
        entry.cancel = Arc::new(AtomicBool::new(true));
        entry.exit_asked = true;
        entry.start_retry = None;
        entry.stop_after = None;
        entry.in_countdown = false;
        // The old refresh can't release itself any more, as the token it was begun with has gone.
        entry.dynamic_refreshing = false;
        entry.auto_start_paused_until = Some(Instant::now() + pause);
        entry.respawn_next_start = false;
        lock(&self.pending_restarts).retain(|i| *i != index);
    }

    pub(super) fn with_session<T>(&self, run: &RunKey, f: impl FnOnce(&mut Live) -> T) -> Option<T> {
        let config = self.config();
        if config.servers.get(run.index).is_none_or(|s| s.endpoint != run.endpoint) {
            return None;
        }
        self.live()
            .get_mut(run.index)
            .filter(|entry| entry.run_generation == run.generation)
            .map(f)
    }

    /// End only the captured run. A recognized loader-to-game handoff belongs to that same
    /// generation. The final identity check and selection of the Windows handle are one operation.
    fn terminate_run(&self, run: &RunKey, allowed: impl Fn(&Live) -> bool) -> Killed {
        self.terminate_checked(run, allowed, |_| true)
    }

    fn terminate_checked(&self, run: &RunKey, allowed: impl Fn(&Live) -> bool, permitted: impl FnOnce(&Server) -> bool) -> Killed {
        let index = run.index;
        let still_ours = |entry: &Live| {
            entry.run_generation == run.generation
                && allowed(entry)
                && (run.same_process(entry) || (run.loader && !entry.on_loader) || (entry.launching && run.process.is_none()))
        };
        // Between ticks the loader may already have started a game that isn't being watched yet.
        let (server, ids) = {
            let config = self.config();
            let Some(server) = config.servers.get(index).filter(|s| s.endpoint == run.endpoint) else {
                return Killed::NoProcess;
            };
            let live = self.live();
            let Some(entry) = live.get(index).filter(|entry| still_ours(entry)) else {
                return Killed::NoProcess;
            };
            (server.clone(), entry.on_loader.then(|| loader_ids(&live, index)).flatten())
        };
        let game = ids.and_then(|ids| game_of_loader(ids, &server));
        #[cfg(target_os = "linux")]
        let noted = run
            .process
            .map_or(Ok(()), |process| crate::linux::game::note_stop(&run.endpoint, process));
        let config = self.config();
        if config
            .servers
            .get(index)
            .is_none_or(|s| s.endpoint != run.endpoint || !permitted(s))
        {
            return Killed::NoProcess;
        }
        let mut live = self.live();
        let Some(entry) = live.get(index).filter(|entry| still_ours(entry)) else {
            return Killed::NoProcess;
        };
        // If the loader handed off while we looked, only use the game now tracked by this run.
        let game = game.filter(|game| entry.on_loader && run.same_process(entry) && !followed_elsewhere(&live, index, game.pid()));
        let game_killed = game.as_ref().is_none_or(Process::kill);
        let entry = &mut live[index];
        let found = game.is_some() || entry.process.is_some();
        #[cfg(target_os = "linux")]
        let killed = if let Err(error) = noted {
            entry.note_logged(&server.name, format!("Could not record the stop request: {error}"));
            false
        } else {
            entry.process.as_ref().is_none_or(Process::kill) && game_killed
        };
        #[cfg(not(target_os = "linux"))]
        let killed = entry.process.as_ref().is_none_or(Process::kill) && game_killed;
        entry.on_loader = false;
        let outcome = if !killed {
            Killed::Refused
        } else if found {
            Killed::Ended
        } else {
            Killed::NoProcess
        };
        // If Windows refused the stop, the server runs on and a later unexpected exit counts as a crash.
        if outcome == Killed::Refused {
            entry.exit_asked = false;
            // The note on disk would otherwise pass that later crash off as asked for.
            #[cfg(target_os = "linux")]
            if let Some(Err(error)) = run.process.map(|process| crate::linux::game::withdraw_stop(&run.endpoint, process)) {
                entry.note_logged(&server.name, format!("Could not take back the stop request: {error}"));
            }
            // Nor may a later close from outside pass for the force stop that came to nothing.
            if entry.cancel.load(Ordering::Relaxed) && !entry.launching {
                entry.cancel = Arc::new(AtomicBool::new(false));
            }
        }
        entry.note_logged(&server.name, match outcome {
            Killed::Ended => "Server killed",
            Killed::NoProcess => "No server process was running to end",
            #[cfg(not(target_os = "linux"))]
            Killed::Refused => "Windows refused to stop the server, as it was started with administrator rights. Stop it from its console, or run this app as administrator.",
            #[cfg(target_os = "linux")]
            Killed::Refused => "Could not force stop the game. Check its game unit and the app log.",
        });
        outcome
    }

    /// Calls off a stop's countdown. Only a countdown: the same token also calls off a start being
    /// launched and the restart after a finished countdown, which this must never do.
    pub fn cancel_countdown(&self, index: usize) {
        let live = self.live();
        if let Some(entry) = live.get(index).filter(|live| countdown_cancellable(live)) {
            call_off_countdown(&live, entry);
        }
    }

    /// As `cancel_countdown` for the server with this id, which may have moved. False when there was no countdown to call off.
    pub(crate) fn cancel_countdown_as(&self, index: usize, endpoint: &str) -> bool {
        self.cancel_countdown_as_if(index, endpoint, |_| true)
    }

    /// As `cancel_countdown_as`, for a caller that may only call off servers `allowed` accepts: refused, and
    /// nothing called off, when the countdown is one of a group an update stops together and `allowed` turns
    /// down any of them.
    pub(crate) fn cancel_countdown_as_allowed(&self, index: usize, endpoint: &str, allowed: impl Fn(&Server) -> bool) -> Result<bool, ()> {
        let config = self.config();
        let live = self.live();
        let ours = config.servers.get(index).is_some_and(|server| server.endpoint == endpoint);
        let Some(entry) = live.get(index).filter(|live| ours && countdown_cancellable(live)) else {
            return Ok(false);
        };
        // Every server the update stops, even one already saving: only those still counting are called off,
        // but the caller must be allowed all of them.
        let reached = live
            .iter()
            .enumerate()
            .filter(|(i, other)| *i == index || (entry.stop_group.is_some() && other.stop_group == entry.stop_group));
        if reached
            .into_iter()
            .any(|(i, _)| config.servers.get(i).is_none_or(|server| !allowed(server)))
        {
            return Err(());
        }
        call_off_countdown(&live, entry);
        Ok(true)
    }

    /// The job owner must still match while cancelling, as another countdown can take its place.
    pub(crate) fn cancel_countdown_as_if(&self, index: usize, endpoint: &str, current: impl FnOnce(&Live) -> bool) -> bool {
        let config = self.config();
        let live = self.live();
        let ours = config.servers.get(index).is_some_and(|server| server.endpoint == endpoint);
        let counting = live.get(index).filter(|live| ours && countdown_cancellable(live));
        counting
            .filter(|live| current(live))
            .map(|entry| call_off_countdown(&live, entry))
            .is_some()
    }

    /// Ends a stop's countdown in one hold with the cancel check, so a cancel either lands before
    /// the countdown is over or is refused, never in between. Returns whether the stop goes on.
    pub(super) fn close_countdown(&self, run: &RunKey, cancel: &Arc<AtomicBool>, counted: bool) -> bool {
        self.with_session(run, |entry| {
            if !Arc::ptr_eq(&entry.cancel, cancel) {
                return false;
            }
            entry.in_countdown = false;
            entry.countdown = None;
            counted && !cancel.load(Ordering::Relaxed)
        })
        .unwrap_or(false)
    }

    /// Switching auto update off calls off a countdown under way, whatever it was for. Once the
    /// countdown is over the server is saving, and cancelling then would drop the restart that follows.
    pub fn auto_update_switched_off(&self, index: usize) {
        self.cancel_countdown(index);
    }

    /// Changes every server `chosen` accepts. A server that this switches auto update off for gets the
    /// same call-off as its own switch does, so no countdown carries on for an update that is now off.
    pub fn change_servers(&self, chosen: impl Fn(&Server) -> bool, change: impl Fn(&mut Server)) {
        let mut off = Vec::new();
        for (index, server) in self.config().servers.iter_mut().enumerate().filter(|(_, s)| chosen(s)) {
            let was = server.auto_update;
            change(server);
            if was && !server.auto_update {
                off.push(index);
            }
        }
        // After the settings lock is released, as this takes the live state.
        for index in off {
            self.auto_update_switched_off(index);
        }
    }

    /// The minutes a stop counts down, read once as it is reserved: None when the countdown setting
    /// skips it, which it does for everything but scheduled restarts.
    pub(super) fn countdown_minutes(&self, minutes: u32, after: After) -> Option<u32> {
        (self.config().stop_countdown || after.planned()).then_some(minutes)
    }

    pub(crate) fn counting_down(&self, index: usize) -> bool {
        self.live().get(index).is_some_and(countdown_cancellable)
    }

    /// The Stop button. A server that can't be reached can't save, so the user decides what happens.
    pub fn stop_by_user(self: &Arc<Self>, index: usize, minutes: u32, reason: &str, after: After) {
        let _ = self.stop_by_user_as(index, None, minutes, reason, after, None);
    }

    pub(super) fn stop_by_user_as(
        self: &Arc<Self>,
        index: usize,
        expected: Option<&str>,
        minutes: u32,
        reason: &str,
        after: After,
        auth: Option<RestartAuth>,
    ) -> Result<(), String> {
        let (run, running) = {
            let config = self.config();
            let live = self.live();
            let server = config
                .servers
                .get(index)
                .filter(|server| expected.is_none_or(|id| server.endpoint == id))
                .ok_or(LIST_MOVED)?;
            let entry = live.get(index).ok_or(LIST_MOVED)?;
            if !matches!(entry.state, State::Running | State::Starting) {
                drop(live);
                drop(config);
                return Err(self.stop_refusal(index, after));
            }
            (ActiveRun::capture(index, server, entry), entry.state == State::Running)
        };
        let (engine, reason) = (self.clone(), reason.to_string());
        thread::spawn(move || {
            if running && engine.rcon_on(&run, "Heartbeat").is_err() {
                engine.with_session(&run.key, |entry| {
                    if Self::current_process(&run, entry, &|entry| entry.state == State::Running) {
                        *lock(&engine.no_rcon) = Some(run.key.clone());
                    }
                });
                return;
            }
            // The pop-up's own answer, whatever the saved countdown setting says.
            engine.stop_reserved(
                index,
                Some(&run.key.endpoint),
                ((minutes > 0).then_some(minutes), None),
                &reason,
                after,
                |entry, _, _, _| entry.run_generation == run.key.generation && (run.key.same_process(entry) || !running),
                auth,
            );
        });
        Ok(())
    }

    /// Confirmation was prompted by a heartbeat for this exact run; it cannot stop a replacement.
    pub(crate) fn kill_unreachable(&self, run: &RunKey) {
        let pause = self.auto_start_pause();
        let force = self
            .with_session(run, |entry| {
                if entry.state != State::Running || !run.same_process(entry) {
                    return false;
                }
                self.force_requested(run.index, entry, pause);
                true
            })
            .unwrap_or(false);
        if force {
            self.terminate_run(run, |_| true);
        } else {
            self.toast("That server run already ended; nothing was stopped");
        }
    }

    /// Countdown, save, exit, and force-kill if the server ignores the request.
    pub fn stop(self: &Arc<Self>, index: usize, minutes: u32, reason: &str, after: After) {
        self.stop_if(index, minutes, reason, after, |_| true);
    }

    /// As `stop`, only when `allowed` agrees, checked as the stop is reserved. Returns whether it began.
    pub(crate) fn stop_if(
        self: &Arc<Self>,
        index: usize,
        minutes: u32,
        reason: &str,
        after: After,
        allowed: impl FnOnce(&Live) -> bool,
    ) -> bool {
        self.stop_as(index, None, minutes, reason, after, allowed)
    }

    /// As `stop_if`, only on the server `expected` names, checked in the same hold as the stop is reserved.
    pub(crate) fn stop_as(
        self: &Arc<Self>,
        index: usize,
        expected: Option<&str>,
        minutes: u32,
        reason: &str,
        after: After,
        allowed: impl FnOnce(&Live) -> bool,
    ) -> bool {
        self.stop_checked_at(
            index,
            expected,
            (self.countdown_minutes(minutes, after), None),
            reason,
            after,
            |live, _| allowed(live),
        )
    }

    /// Consumes a waiting plan in the same hold that changes its run to Stopping.
    pub(crate) fn stop_planned_checked(
        self: &Arc<Self>,
        index: usize,
        expected: &str,
        minutes: u32,
        after: After,
        due: Option<DateTime<Local>>,
        prepare: impl FnOnce(&mut Live, &Server) -> bool,
    ) -> bool {
        let reason = match after {
            After::Timed => "at the end of the uptime interval",
            After::Memory => "because memory usage stayed above the limit",
            _ => "for scheduled maintenance",
        };
        self.stop_checked_at(
            index,
            Some(expected),
            (self.countdown_minutes(minutes, after), due),
            reason,
            after,
            |live, server| server.is_some_and(|server| prepare(live, server)),
        )
    }

    /// `countdown` is the minutes it counts down, as `countdown_minutes` gives them, or as a pop-up was answered.
    pub(super) fn stop_checked_at(
        self: &Arc<Self>,
        index: usize,
        expected: Option<&str>,
        countdown: (Option<u32>, Option<DateTime<Local>>),
        reason: &str,
        after: After,
        allowed: impl FnOnce(&mut Live, Option<&Server>) -> bool,
    ) -> bool {
        self.stop_checked_at_with_token(index, expected, countdown, reason, after, |live, server, _| allowed(live, server))
    }

    /// Lets a checked caller remember the token reserved for this stop under the same hold.
    pub(crate) fn stop_checked_at_with_token(
        self: &Arc<Self>,
        index: usize,
        expected: Option<&str>,
        countdown: (Option<u32>, Option<DateTime<Local>>),
        reason: &str,
        after: After,
        allowed: impl FnOnce(&mut Live, Option<&Server>, &Arc<AtomicBool>) -> bool,
    ) -> bool {
        self.stop_reserved(
            index,
            expected,
            countdown,
            reason,
            after,
            |live, server, cancel, _| allowed(live, server, cancel),
            None,
        )
    }

    /// Bind an operator's confirmation to the effective duration. Check the policy under
    /// the reservation lock, then keep those exact minutes for the countdown worker.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn stop_from_dashboard(
        self: &Arc<Self>,
        index: usize,
        expected: &str,
        minutes: u32,
        reason: &str,
        after: After,
        confirmation: Option<fn(&Config) -> u32>,
        auth: Option<RestartAuth>,
    ) -> bool {
        let countdown = if confirmation.is_some() {
            (minutes > 0).then_some(minutes)
        } else {
            self.countdown_minutes(minutes, after)
        };
        self.stop_reserved(
            index,
            Some(expected),
            (countdown, None),
            reason,
            after,
            |live, _, _, config| confirmation.is_none_or(|current| live.state == State::Running && current(config) == minutes),
            auth,
        )
    }

    /// Bind the grant to this stop only after the reservation checks succeed.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn stop_reserved(
        self: &Arc<Self>,
        index: usize,
        expected: Option<&str>,
        (countdown, due): (Option<u32>, Option<DateTime<Local>>),
        reason: &str,
        after: After,
        allowed: impl FnOnce(&mut Live, Option<&Server>, &Arc<AtomicBool>, &Config) -> bool,
        auth: Option<RestartAuth>,
    ) -> bool {
        let Some(server) = self.server(index) else { return false };
        if expected.is_some_and(|id| id != server.endpoint) {
            return false;
        }
        let cancel = Arc::new(AtomicBool::new(false));
        let mut plan = self.stop_plan((countdown, due), after);
        let overtakes;
        let reserved = {
            // Removing a server takes these in this order, so the list can't shift in between.
            let config = self.config();
            let Some(current) = config.servers.get(index).filter(|s| s.endpoint == server.endpoint) else {
                return false;
            };
            let mut live = self.live();
            let Some(entry) = live.get_mut(index) else { return false };
            // Asked to stop now while it counts down: that countdown is called off and the stop goes ahead, in one
            // hold, so the server is never back up in between.
            overtakes = after == After::Nothing && !plan.counts && can_overtake(entry);
            if overtakes {
                entry.state = State::Running;
            }
            if !matches!(entry.state, State::Running | State::Starting) || !allowed(entry, expected.map(|_| current), &cancel, &config) {
                if overtakes {
                    entry.state = State::Stopping;
                }
                return false;
            }
            if overtakes {
                // Its worker finds a stop that isn't its own and ends without a word or a restart.
                entry.cancel.store(true, Ordering::Relaxed);
                entry.in_countdown = false;
                entry.countdown = None;
                entry.respawn_next_start = false;
                self.drop_planned_return(index, &server.endpoint, entry);
                self.clear_restart_auth(&server.endpoint);
                entry.note_logged(&current.name, "The countdown was called off, as the server is to stop now.");
            }
            // It couldn't be started again, so it's left running. After `allowed`, which uses up the plan for this stop.
            let restarting = !matches!(after, After::Nothing | After::Update);
            if let Some(hold) = self.launch_hold(current).filter(|_| restarting) {
                drop(live);
                drop(config);
                self.tell_held(
                    index,
                    &format!("It was left running, as it couldn't be started again: {hold}"),
                    true,
                    !after.planned() && after != After::ApiUpdateRestart,
                );
                return false;
            }
            if restarting && self.empty_mod_risk(current) {
                entry.note_logged(&current.name, "Warning: the last successful start had active mods. This restart has none. Check Mods and your backup before the countdown ends.");
            }
            if let Some(auth) = auth {
                if matches!(
                    after,
                    After::Restart | After::QueueRestart | After::QueueUpdateRestart | After::UpdateRestart | After::ApiUpdateRestart
                ) {
                    self.register_restart_auth(&server.endpoint, auth.clone());
                }
                plan.update_auth = Some(auth);
            } else if matches!(after, After::QueueRestart | After::QueueUpdateRestart) {
                // Only a turn of the queued line carries on its grant. A direct restart
                // without one is local, and another operator's key must not hold it up.
                plan.update_auth = self.peek_restart_auth(&server.endpoint);
            }
            reserve_stop(index, current, entry, &plan, after, &cancel, None)
        };
        if overtakes {
            self.drop_orphan_waiters();
        }
        self.launch_stop(index, server, reserved, &plan, reason, after, Vec::new());
        true
    }

    /// Why a stop or restart was refused, by what the server is doing.
    pub(crate) fn stop_refusal(&self, index: usize, after: After) -> String {
        let config = self.config();
        let live = self.live();
        let Some((server, entry)) = config.servers.get(index).zip(live.get(index)) else {
            return LIST_MOVED.into();
        };
        match entry.state {
            _ if after == After::Nothing && can_overtake(entry) => {
                "A countdown is already running for this server. Stop it with 0 minutes to stop it now, or cancel the countdown first."
                    .into()
            }
            _ if countdown_cancellable(entry) => {
                "A countdown is already running for this server. Cancel the countdown first, then try again.".into()
            }
            State::Stopping => "The server is already stopping.".into(),
            State::Running if after != After::Nothing => match self.launch_hold(server) {
                Some(hold) => format!("It was left running, as it couldn't be started again: {hold}"),
                None => "The server changed while this was asked. Try again.".into(),
            },
            State::Running | State::Starting => "The server changed while this was asked. Try again.".into(),
            _ => "The server isn't running".into(),
        }
    }

    /// What a stop settles before it takes the locks.
    pub(super) fn stop_plan(&self, (countdown, due): (Option<u32>, Option<DateTime<Local>>), after: After) -> StopPlan {
        // Whether this stop will really count down, as one that skips the countdown has nothing a cancel may call off.
        let deadline = due.map(|at| Instant::now() + (at - Local::now()).to_std().unwrap_or_default());
        let counts = deadline.map_or_else(|| counts_down(countdown), |at| at > Instant::now());
        // Only a stop meant to last can wait for the next start. A restart that fails must still be retried,
        // but not while it is still counting down, saving or exiting.
        let lasting = matches!(after, After::Nothing | After::Update);
        let pause = if lasting {
            self.auto_start_pause()
        } else {
            let counted = match deadline {
                Some(at) => at.saturating_duration_since(Instant::now()),
                None => Duration::from_secs(u64::from(countdown.map_or(0, schedule::round_countdown)) * 60),
            };
            counted + waits().save_journal_wait + GRACEFUL_TIMEOUT + self.failed_start_wait()
        };
        StopPlan {
            update_auth: None,
            countdown,
            due,
            deadline,
            counts,
            lasting,
            pause,
            paused_until: Instant::now() + pause,
        }
    }

    /// Starts the work of a stop `reserve_stop` reserved: `reserved` is its run, whether it was running, and its token.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn launch_stop(
        self: &Arc<Self>,
        index: usize,
        server: Server,
        (run, running, cancel): (ActiveRun, bool, Arc<AtomicBool>),
        plan: &StopPlan,
        reason: &str,
        after: After,
        done: Vec<mpsc::Sender<bool>>,
    ) {
        self.alert(&server, Alert::Stopping, None, Tone::Info);
        if !plan.lasting {
            self.note(index, format!("Restarting {reason}").trim_end());
        } else if server.auto_start {
            self.note_pause(index, plan.pause);
        }
        let lasting = plan.lasting;
        let guard = (self.clone(), run.key.clone(), cancel.clone(), plan.update_auth.clone());
        let stop = StopRun {
            update_auth: plan.update_auth.clone(),
            engine: self.clone(),
            index,
            server,
            run,
            cancel,
            countdown: plan.countdown,
            deadline: plan.deadline,
            due: plan.due,
            reason: reason.to_string(),
            after,
            running,
            lasting,
            paused_until: plan.paused_until,
            done,
        };
        let work = move || stop.run();
        thread::spawn(move || {
            let (engine, run, cancel, auth) = guard;
            if std::panic::catch_unwind(std::panic::AssertUnwindSafe(work)).is_err() {
                engine.stop_panicked(&run, &cancel, !lasting, auth.as_ref());
            }
        });
    }

    /// Ends a server that did nothing about its shutdown for as long as it gets, and reports that once until a stop
    /// of it ends by itself: its world may hold less than it would after a stop that worked.
    pub(super) fn end_ignoring(&self, run: &RunKey, allowed: impl Fn(&Live) -> bool) {
        self.with_session(run, |entry| {
            if allowed(entry) {
                entry.note_logged(&run.name, "Server ignored the shutdown request, killing it");
            }
        });
        if self.terminate_run(run, allowed) == Killed::Ended {
            self.fail_once(
                &run.endpoint,
                FORCED_END,
                "It ignored the shutdown request, so it was ended by force. Check its world once it is back up",
            );
        }
    }

    /// Puts right what a stop whose work ended in a panic left: a server that is still up goes on running, and
    /// one that went down for a restart is started again.
    fn stop_panicked(self: &Arc<Self>, run: &RunKey, cancel: &Arc<AtomicBool>, restart: bool, auth: Option<&RestartAuth>) {
        let owned = |entry: &Live| entry.state == State::Stopping && Arc::ptr_eq(&entry.cancel, cancel);
        self.resume(run, owned, "The stop ended unexpectedly, so the server was left running");
        let until = Instant::now() + waits().stopped_wait;
        while Instant::now() < until && self.with_session(run, |entry| owned(entry)).unwrap_or(false) {
            thread::sleep(Duration::from_millis(200));
        }
        let Some(index) = self.place_of(run.index, &run.endpoint) else {
            return;
        };
        self.with_session(run, |entry| entry.stop_after = None);
        lock(&self.pending_restarts).retain(|i| *i != index);
        lock(&self.turn_stops).remove(&run.endpoint);
        self.fail(Some(index), "Its stop, or the work after it, ended unexpectedly");
        let down = self
            .with_session(run, |entry| {
                entry.state == State::Stopped && Arc::ptr_eq(&entry.cancel, cancel) && !cancel.load(Ordering::Relaxed)
            })
            .unwrap_or(false);
        if restart && down {
            let mut plan = self.plan_start_unless(index, &run.endpoint, Some(run.generation), Some(cancel), auth);
            if !self.try_start(&mut plan) {
                self.keep_trying(plan);
            }
        }
    }

    /// The work done between a scheduled or requested stop and the next start. `pid` is the game the
    /// stop was for: a server started again during the wait is a new run, and gets none of it.
    #[cfg(test)]
    pub(super) fn after_stop(self: &Arc<Self>, index: usize, server: &Server, after: After, day: NaiveDate, run: Option<u64>) {
        self.after_stop_for(index, server, after, day, run, Vec::new());
    }

    /// As `after_stop`. An update restart hands `done` on to the update it lines up; anything else drops it.
    #[cfg(test)]
    pub(super) fn after_stop_for(
        self: &Arc<Self>,
        index: usize,
        server: &Server,
        after: After,
        day: NaiveDate,
        run: Option<u64>,
        done: Vec<mpsc::Sender<bool>>,
    ) {
        self.after_authorized_stop(index, server, after, day, run, done, None);
    }

    #[allow(clippy::too_many_arguments)]
    fn after_authorized_stop(
        self: &Arc<Self>,
        index: usize,
        server: &Server,
        after: After,
        day: NaiveDate,
        run: Option<u64>,
        done: Vec<mpsc::Sender<bool>>,
        update_auth: Option<RestartAuth>,
    ) {
        let index = if self.same_server(index, server) {
            index
        } else {
            // A server listed before this one was removed during the wait. The old index may
            // belong to another server now, so its planned restart goes, and this server is
            // found again by its id so its restart still happens.
            lock(&self.pending_restarts).retain(|i| *i != index);
            let moved = self
                .config()
                .servers
                .iter()
                .position(|s| !s.endpoint.is_empty() && s.endpoint == server.endpoint);
            match moved {
                Some(found) if self.same_server(found, server) => found,
                _ => return,
            }
        };
        // Started again during the wait, even if that run has already ended.
        // Force stop puts another token in place, which calls off all that follows, whenever it is pressed.
        let cancel = self
            .live()
            .get_mut(index)
            .filter(|entry| run.is_none_or(|run| entry.run_generation == run))
            .map(|entry| {
                entry.after_stop = true;
                entry.cancel.clone()
            });
        let _turn = cancel
            .is_some()
            .then(|| self.clear_when_dropped(index, &server.endpoint, |entry| entry.after_stop = false));
        let Some(cancel) = cancel else {
            lock(&self.pending_restarts).retain(|i| *i != index);
            self.note(index, LEFT_OUT);
            return;
        };
        // From here on every step checks the id again as it acts: a server removed during the work
        // would shift this one's place to another.
        let id = server.endpoint.as_str();
        let called_off = || {
            let off = cancel.load(Ordering::Relaxed) || self.called_off(index, id, &cancel);
            if off {
                let index = self.place_of(index, id).unwrap_or(usize::MAX);
                lock(&self.pending_restarts).retain(|i| *i != index);
                self.note(index, "What was planned after the stop was called off by a force stop");
            }
            off
        };
        // Windows would cut a wipe, an update or a mod reset off partway. `session_ending` bounds the wait.
        // The server's place once it may go on, as it can shift meanwhile. None when the plan is over.
        let waited = std::cell::Cell::new(false);
        let go_on = || loop {
            if called_off() {
                return None;
            }
            let index = self.place_of(index, id)?;
            if !self.session_ending() {
                return Some(index);
            }
            waited.set(true);
            if run.is_some_and(|run| self.live().get(index).is_some_and(|entry| entry.run_generation != run)) {
                lock(&self.pending_restarts).retain(|i| *i != index);
                self.note(index, LEFT_OUT);
                return None;
            }
            thread::sleep(Duration::from_millis(200));
        };
        let Some(mut index) = go_on() else { return };
        if after == After::CacheRestart {
            if let Some(generation) = run {
                if let Err(error) = self.run_without_api(index, server, generation, Some(&cancel), true) {
                    self.fail(
                        Some(index),
                        &format!("ArkAPI recovery stopped. Check the server before starting again. {error}"),
                    );
                }
            }
            return;
        }
        match after {
            After::Update => {
                let queued = self.queue_unless(index, id, run, Some(&cancel), |queue, _| {
                    queue_update(queue, index, false);
                });
                if !queued && !called_off() {
                    self.plan_refused(index, id, run, &format!("It wasn't updated. {LIST_MOVED}"));
                }
                return;
            }
            After::QueueRestart | After::QueueUpdateRestart => {
                let mut without_update = false;
                // A stop can outlast the operator grant. Recheck outside engine
                // locks and bind even a fallback StartOnly to this same request.
                let denied = update_auth
                    .as_ref()
                    .and_then(|auth| auth.check().err().map(|reason| (auth, reason)));
                let queued = self.queue_unless(index, id, run, Some(&cancel), |queue, pending| {
                    let wanted = pending.contains(&index);
                    let held = self.peek_restart_auth(id);
                    if (wanted || held.is_some()) && !RestartAuth::same_request(update_auth.as_ref(), held.as_ref()) {
                        return;
                    }
                    pending.retain(|i| *i != index);
                    // An Update all turn taken out of the line once its stop had begun still starts again,
                    // without the update, as nothing else would bring it back.
                    let turn = after == After::QueueUpdateRestart && lock(&self.turn_stops).remove(id);
                    if let Some((auth, _)) = &denied {
                        self.clear_matching_restart_auth(id, auth);
                        return;
                    }
                    let next = match (wanted, turn) {
                        (true, _) => Some(if after == After::QueueRestart {
                            Queued::Restart(index)
                        } else {
                            Queued::UpdateStart(index, ASKED)
                        }),
                        (false, true) => Some(Queued::StartOnly(index)),
                        (false, false) => None,
                    };
                    if let Some(next) = next.filter(|_| !queue.iter().any(|queued| queued.index() == index)) {
                        if let Some(auth) = &update_auth {
                            self.register_restart_auth(id, auth.clone());
                        }
                        without_update = matches!(next, Queued::StartOnly(_));
                        queue.push_back(next);
                    }
                });
                if let Some(entry) = self.live().get_mut(index).filter(|entry| Arc::ptr_eq(&entry.cancel, &cancel)) {
                    entry.stop_after = None;
                }
                if let Some((auth, reason)) = denied {
                    self.start_refused(index, id, run, &auth.refusal_message(&reason));
                    auth.notify_denied(&reason);
                } else if !queued && !called_off() {
                    self.start_refused(index, id, run, LIST_MOVED);
                }
                if without_update {
                    self.note(
                        index,
                        "Its update was called off once it had stopped, so it starts again without it",
                    );
                }
                return;
            }
            _ => {}
        }
        if after == After::Scheduled {
            // Only the scheduled restart itself wipes, and never once restarts are switched off,
            // even during its countdown, so the setting is read now rather than from the stop.
            let wipe = |index| {
                self.server(index).is_some_and(|now| now.endpoint == id && now.restart_enabled)
                    && self.wipe_due(index, day, id, run, &cancel, &waited)
            };
            let due = self.server(index).and_then(|now| now.next_wipe);
            let cut_short = wipe(index);
            let Some(place) = go_on() else { return };
            index = place;
            // Once more if the shutdown was called off while the day lasts. Still due if that is cut short too.
            if cut_short && wipe(index) && self.server(index).is_some_and(|now| now.restart_enabled && now.next_wipe == due) {
                self.fail(Some(index), &format!("The wipe set for {day} wasn't done, as Windows began to end the session during its backup. Nothing was wiped. A scheduled restart later that day tries it again."));
            }
            let Some(place) = go_on() else { return };
            index = place;
            if self
                .server(index)
                .is_some_and(|now| now.endpoint == id && now.restart_enabled && now.reset_mods_on_restart)
            {
                // Held, by its place and id, while the mods are reset: a start or a backup can't begin meanwhile,
                // and its place can't shift to another server.
                let reset = if let Some(place) = self.hold_run_soon(index, id, run, &cancel, &waited) {
                    index = place;
                    let held = Sharing {
                        engine: self,
                        held: vec![index],
                    };
                    let reset = self
                        .on_install_mods(index, |others| {
                            let server = self
                                .server(index)
                                .filter(|s| s.restart_enabled && s.reset_mods_on_restart)
                                .ok_or("The reset was turned off.")?;
                            mods::reset_all(&server, others)
                        })
                        .and_then(|done| done);
                    drop(held);
                    reset
                } else {
                    Err("The server was started again, a backup was running, or its place in the list changed.".into())
                };
                let Some(place) = go_on() else { return };
                index = place;
                if let Some(line) = reset_note(reset, "The mod files weren't reset.") {
                    self.note(index, line);
                }
            }
        }
        // Updates go through the queue, because only one SteamCMD may run at a time.
        let update = || {
            self.server(index)
                .is_some_and(|now| now.endpoint == id && now.restart_update && self.automatic_steam_allowed_with_cache(&now))
        };
        if after == After::UpdateRestart || (after == After::Scheduled && update()) {
            if !self.queue_unless(index, id, run, Some(&cancel), |queue, _| {
                // The guard is taken together with a start. Two entries must never share it.
                if queue.iter().any(|job| job.index() == index && job.starts_server())
                    && (update_auth.is_some() || self.peek_restart_auth(id).is_some())
                {
                    return;
                }
                if let Some(auth) = update_auth {
                    self.register_restart_auth(id, auth);
                }
                // Bound to the update as it leaves the queue, as a queued update's waiters are.
                let ticket = match self.hand_off_restart_waiters(done) {
                    0 if after != After::Scheduled => ASKED,
                    ticket => ticket,
                };
                queue.push_back(Queued::UpdateStart(index, ticket));
            }) && !called_off()
            {
                self.start_refused(index, id, run, LIST_MOVED);
            }
            return;
        }
        if after == After::ApiUpdateRestart {
            // Busy, so an update pressed now can't overlap the install or leave the server down.
            let held = self.hold_run_soon(index, id, run, &cancel, &waited);
            if let Some(index) = held {
                let _held = Sharing {
                    engine: self,
                    held: vec![index],
                };
                self.install_api_now(index, server, &cancel);
            }
            let Some(place) = go_on() else { return };
            index = place;
            if held.is_none() {
                self.note(
                    index,
                    "The server was started again, or a backup was running, before ArkAPI could be installed, so it wasn't installed.",
                );
            }
        }
        let mut plan = self.plan_start_unless(index, id, run, Some(&cancel), update_auth.as_ref());
        plan.update_first = true;
        if !self.try_start(&mut plan) {
            self.keep_trying(plan);
        }
    }

    /// Whether a force stop was pressed since `cancel` was taken from the server `endpoint`, wherever it is now.
    /// A new start puts another token in place too, but one not set.
    fn called_off(&self, index: usize, endpoint: &str, cancel: &Arc<AtomicBool>) -> bool {
        self.place_of(index, endpoint).is_some_and(|index| {
            self.live()
                .get(index)
                .is_some_and(|entry| !Arc::ptr_eq(&entry.cancel, cancel) && entry.cancel.load(Ordering::Relaxed))
        })
    }

    /// Clears a flag of the server at `index` when what's returned is dropped.
    pub(super) fn clear_when_dropped(&self, index: usize, endpoint: &str, clear: fn(&mut Live)) -> ClearFlag<'_> {
        ClearFlag(self, index, endpoint.to_string(), clear)
    }

    /// A start nobody may be watching: a planned restart, a queued start, or one that keeps a server
    /// running. Called off by anything that clears `start_retry`: a force stop, or calling off what waits.
    #[cfg(test)]
    pub(crate) fn plan_start(&self, index: usize, id: &str, run: Option<u64>) -> PlannedStart {
        self.plan_start_unless(index, id, run, None, None)
    }

    /// As `plan_start`, called off already when a force stop replaced the token `cancel`, checked as it is set.
    /// `own` is the stop's grant: only that guard is taken, as another request's stays with its queued job.
    pub(super) fn plan_start_unless(
        &self,
        index: usize,
        id: &str,
        run: Option<u64>,
        cancel: Option<&Arc<AtomicBool>>,
        own: Option<&RestartAuth>,
    ) -> PlannedStart {
        // Keep the profile in place through the claim. A removal between lookup and claim
        // would otherwise leave a different profile holding an orphan start token.
        let config = self.config();
        let Some(index) = Self::place_in(&config, index, id) else {
            return PlannedStart::new(index, id, run);
        };
        let mut plan = PlannedStart::new(index, id, run);
        if let Some(entry) = self
            .live()
            .get_mut(index)
            .filter(|entry| cancel.is_none_or(|cancel| Arc::ptr_eq(&entry.cancel, cancel)))
        {
            plan.claim(entry);
            if cancel.is_some() {
                entry.start_is_independent = false;
                if let Some(own) = own {
                    if RestartAuth::same_request(Some(own), self.peek_restart_auth(id).as_ref()) {
                        self.take_restart_auth(id);
                    }
                    plan.auth = Some(own.clone());
                }
            }
        }
        plan
    }

    /// Where the server `id` names is now: at `index`, or moved by a removal before it.
    pub(super) fn place_of(&self, index: usize, id: &str) -> Option<usize> {
        Self::place_in(&self.config(), index, id)
    }

    fn place_in(config: &Config, index: usize, id: &str) -> Option<usize> {
        if config.servers.get(index).is_some_and(|s| s.endpoint == id) {
            return Some(index);
        }
        config.servers.iter().position(|s| !s.endpoint.is_empty() && s.endpoint == id)
    }

    /// One try. True once it is over: started, called off, not needed any more, or given up and reported.
    pub(crate) fn try_start(self: &Arc<Self>, plan: &mut PlannedStart) -> bool {
        let session_ending = self.session_ending();
        let config = self.config();
        let Some(index) = Self::place_in(&config, plan.index, &plan.id) else {
            return true;
        };
        plan.index = index;
        let token = plan.token;
        let ours = |entry: &Live| entry.start_retry.is_some_and(|(held, _)| held == token);
        let mut live = self.live();
        let Some(entry) = live.get_mut(index).filter(|entry| ours(entry)) else {
            drop(live);
            drop(config);
            self.note_called_off(plan);
            return true;
        };
        // Keep running may have been switched off since the last try.
        if plan.once && !config.servers[index].auto_start {
            entry.start_retry = None;
            return true;
        }
        // Windows would end what it starts. It waits as it is, tried no more often than it was, and can be called off.
        if session_ending {
            entry.start_retry = Some((token, true));
            return false;
        }
        // Under way now, so calling off what waits leaves its update to run.
        entry.start_retry = Some((token, false));
        entry.keep_running_start = plan.once.then_some(token);
        drop(live);
        drop(config);
        // Do not turn a busy startup slot into a failed attempt (or an API job failure).
        // No folder claims, queue locks or live locks are held between checks.
        if plan.waiting_for_turn && self.start_paused_for(index) {
            return false;
        }
        if let Some(auth) = &plan.auth {
            if let Err(reason) = auth.check() {
                let rejected = {
                    let mut live = self.live();
                    let place = live.iter().position(ours);
                    if let Some(place) = place {
                        live[place].start_retry = None;
                    }
                    place
                };
                if let Some(place) = rejected {
                    self.fail(Some(place), &auth.refusal_message(&reason));
                }
                auth.notify_denied(&reason);
                return true;
            }
        }
        if plan.once {
            // Its further tries count for the gap between Keep running's starts too.
            *lock(&self.last_auto_start) = Some(Instant::now());
        }
        let hold_off = self.failed_start_wait();
        let id = Some(plan.id.as_str());
        let mut updated = false;
        // A panic counts as a refusal, so the server never shows as waiting for good.
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            if plan.update {
                updated = self.update_before_start(index, &plan.id, token, &mut plan.done, plan.auth.as_ref(), plan.unasked)?;
                if !updated {
                    return Ok(());
                }
                // A download may outlast the operator's session or grant.
                if let Some(auth) = &plan.auth {
                    if let Err(reason) = auth.check() {
                        self.fail(Some(index), &auth.refusal_message(&reason));
                        auth.notify_denied(&reason);
                        return Ok(());
                    }
                }
            }
            if plan.update_first {
                self.start_outcome_guarded(index, id, plan.run, Some(token), || {
                    if let Some(auth) = &plan.auth {
                        self.register_restart_auth(&plan.id, auth.clone());
                    }
                })
                .map(drop)
            } else {
                self.start_of(index, id, plan.run, Some(token))
            }
        }))
        .unwrap_or_else(|_| Err("The start stopped unexpectedly".into()));
        plan.update &= !updated;
        if result.as_ref().is_err_and(|why| why == startup::START_PAUSED) {
            if !plan.waiting_for_turn {
                self.note(index, startup::START_PAUSED);
            }
            plan.waiting_for_turn = true;
            return false;
        }
        plan.waiting_for_turn = false;
        let hold = result
            .as_ref()
            .err()
            .and_then(|_| self.place_of(plan.index, &plan.id))
            .and_then(|index| self.server(index))
            .and_then(|server| self.launch_hold(&server));
        let error = {
            let mut live = self.live();
            // Found by its token, as a removal during the try shifts the ones after it.
            let Some(index) = live.iter().position(ours) else {
                drop(live);
                self.note_called_off(plan);
                return true;
            };
            plan.index = index;
            let entry = &mut live[index];
            let up = matches!(entry.state, State::Starting | State::Running);
            let error = result.err().filter(|error| !up && error != STARTED_SINCE);
            // Another start is still going, which may be refused yet, or Windows ends what would start: no try of this one.
            let other = error
                .as_deref()
                .is_some_and(|error| error == START_WAITING || error == SESSION_ENDING);
            if let Some(hold) = hold.filter(|_| error.is_some()) {
                // Trying again can't change that.
                entry.start_retry = None;
                drop(live);
                self.tell_held(index, &hold, false, !plan.once);
                return true;
            }
            plan.tried += u32::from(!other);
            // This try may have been reserved as a run of its own before it failed, so the next is for that one.
            plan.run = Some(entry.run_generation);
            let again = error.is_some() && plan.tried < START_TRIES;
            entry.start_retry = again.then_some((plan.token, true));
            let Some(error) = error else { return true };
            // A try that got as far as its reservation ended the pause, and Keep running would be back in seconds.
            if !again && entry.auto_start_paused_until.is_none() {
                entry.auto_start_paused_until = Some(Instant::now() + hold_off);
            }
            error
        };
        let index = plan.index;
        if plan.tried < START_TRIES {
            self.note(
                index,
                format!(
                    "Couldn't start, so it tries again in {} seconds: {error}",
                    waits().start_retry_wait.as_secs()
                ),
            );
            return false;
        }
        let text = format!("Didn't start: {error}");
        if plan.once {
            self.fail_once(&plan.id, START, &text);
        } else {
            self.fail(Some(index), &text);
        }
        true
    }

    /// Says in the console that a planned start was called off, unless another start took over from it.
    fn note_called_off(&self, plan: &PlannedStart) {
        let Some(index) = self.place_of(plan.index, &plan.id) else { return };
        let down = self
            .live()
            .get(index)
            .is_some_and(|entry| entry.start_retry.is_none() && !matches!(entry.state, State::Starting | State::Running));
        if down {
            self.note(index, "Its start was called off, so it stays stopped");
        }
    }

    /// The update a queued start asks for. False when it was cancelled, or failed and has said so itself.
    /// Once the update has run, or is skipped, `done` hears whether it finished.
    fn update_before_start(
        self: &Arc<Self>,
        index: usize,
        id: &str,
        token: u64,
        done: &mut Vec<mpsc::Sender<bool>>,
        auth: Option<&RestartAuth>,
        unasked: bool,
    ) -> Result<bool, String> {
        let mut tell = |finished: bool| {
            for waiter in done.drain(..) {
                let _ = waiter.send(finished);
            }
        };
        let server = self.server(index).filter(|s| s.endpoint == id).ok_or(LIST_CHANGED)?;
        if self
            .live()
            .get_mut(index)
            .is_some_and(|entry| entry.update_off.take() == Some(entry.run_generation))
        {
            tell(false);
            return Ok(true);
        }
        let branch = steam::installed_branch(server.folder.as_ref());
        let latest = self.cached_build_for(&branch);
        if self.steam_update_stalled(&server, &branch, latest.as_deref()) {
            tell(false);
            return Ok(true);
        }
        let install = crate::paths::Real::of(Path::new(&server.folder))
            .map_err(|error| format!("its install folder couldn't be looked up: {error}"))?;
        self.wait_for_steamcmd();
        if unasked && self.uses_api(&server) {
            while self.cache_busy.load(Ordering::Acquire) {
                if self.live().get(index).is_none_or(|entry| super::called_off(entry, Some(token))) {
                    return Ok(false);
                }
                thread::sleep(waits().update_turn_poll);
            }
            let steamcmd = PathBuf::from(self.config().steamcmd_path.clone());
            let latest = self.latest_build_for(&steamcmd, &branch);
            if !self.stage_unasked(index, &server, &branch, latest.as_deref()) {
                tell(false);
                return Ok(true);
            }
        }
        let (go_on, finished) = self.update_blocking_on(index, &server, &install, false, Some(token), auth)?;
        tell(finished);
        if !go_on {
            return Ok(false);
        }
        if self
            .server(index)
            .is_none_or(|current| current.endpoint != server.endpoint || current.folder != server.folder)
        {
            return Err(INSTALL_MOVED.into());
        }
        Ok(true)
    }

    /// The further tries of a start whose first was refused.
    pub(crate) fn keep_trying(self: &Arc<Self>, mut plan: PlannedStart) {
        loop {
            thread::sleep(if plan.waiting_for_turn {
                startup::TURN_CHECK
            } else {
                waits().start_retry_wait
            });
            if self.try_start(&mut plan) {
                return;
            }
        }
    }

    /// A planned start that could not even be tried: reported, unless the server is up, gone or on a later run.
    pub(super) fn start_refused(&self, index: usize, id: &str, run: Option<u64>, why: &str) {
        self.plan_refused(index, id, run, &format!("Didn't start: {why}"));
    }

    /// As `start_refused`, for any plan after a stop.
    fn plan_refused(&self, index: usize, id: &str, run: Option<u64>, text: &str) {
        let Some(index) = self.place_of(index, id) else { return };
        let down = self.live().get(index).is_some_and(|entry| {
            !matches!(entry.state, State::Starting | State::Running) && run.is_none_or(|run| entry.run_generation == run)
        });
        if down {
            self.fail(Some(index), text);
        } else {
            self.note(index, text);
        }
    }

    #[cfg(test)]
    pub(super) fn queue_as(
        &self,
        index: usize,
        endpoint: &str,
        run: Option<u64>,
        work: impl FnOnce(&mut VecDeque<Queued>, &mut Vec<usize>),
    ) -> bool {
        self.queue_unless(index, endpoint, run, None, work)
    }

    /// Edits the queue and waiting restarts while the endpoint and any supplied run and cancellation
    /// token still match. Removing a server shifts later indexes, and force stop replaces the token
    /// before clearing the queue. Locks are taken in removal order. Returns whether `work` ran.
    fn queue_unless(
        &self,
        index: usize,
        endpoint: &str,
        run: Option<u64>,
        cancel: Option<&Arc<AtomicBool>>,
        work: impl FnOnce(&mut VecDeque<Queued>, &mut Vec<usize>),
    ) -> bool {
        #[cfg(test)]
        if let Some(meanwhile) = tests::DURING_START.take() {
            meanwhile(self);
        }
        let config = self.config();
        let live = self.live();
        if config.servers.get(index).is_none_or(|s| s.endpoint != endpoint)
            || live.get(index).is_none_or(|entry| {
                run.is_some_and(|run| entry.run_generation != run) || cancel.is_some_and(|cancel| !Arc::ptr_eq(&entry.cancel, cancel))
            })
        {
            return false;
        }
        let mut queue = lock(&self.queue);
        work(&mut queue, &mut lock(&self.pending_restarts));
        true
    }

    /// As `hold_listed` for one server, also only while its run is still `run` when one is given,
    /// checked in the same hold, so work planned after a stop is never done for a later run.
    pub(super) fn hold_run(&self, index: usize, endpoint: &str, run: Option<u64>) -> bool {
        let config = self.config();
        let mut live = self.live();
        let ready = config.servers.get(index).is_some_and(|s| s.endpoint == endpoint)
            && live.get(index).is_some_and(|entry| {
                entry.state == State::Stopped && entry.free_of_file_work() && run.is_none_or(|run| entry.run_generation == run)
            });
        if ready {
            live[index].state = State::Busy;
        }
        ready
    }

    /// As `hold_run`, waiting a while for a backup or other task to let go of the server, as long as it
    /// may still be held and hasn't been force stopped (`called_off`).
    /// Nor while Windows ends the session, which would cut off what it is held for; `waited` is set when that was
    /// so. Its place, found by its id.
    fn hold_run_soon(
        &self,
        index: usize,
        endpoint: &str,
        run: Option<u64>,
        cancel: &Arc<AtomicBool>,
        waited: &std::cell::Cell<bool>,
    ) -> Option<usize> {
        let mut until = Instant::now() + waits().hold_wait;
        loop {
            if self.called_off(index, endpoint, cancel) {
                return None;
            }
            let index = self.place_of(index, endpoint)?;
            if self.session_ending() {
                waited.set(true);
                until = Instant::now() + waits().hold_wait;
            } else if self.hold_run(index, endpoint, run) {
                // Pressed, or begun to end, between the two.
                let off = self.called_off(index, endpoint, cancel);
                if !off && !self.session_ending() {
                    return Some(index);
                }
                self.release_all(&[index]);
                if off {
                    return None;
                }
                waited.set(true);
            }
            let may = self.names(index, endpoint)
                && self.live().get(index).is_some_and(|entry| {
                    matches!(entry.state, State::Stopped | State::Stopping | State::Busy)
                        && run.is_none_or(|run| entry.run_generation == run)
                });
            if !may || Instant::now() >= until {
                return None;
            }
            thread::sleep(Duration::from_millis(200));
        }
    }

    #[cfg(test)]
    pub(super) fn wipe_if_due(&self, index: usize, today: NaiveDate, endpoint: &str, run: Option<u64>) {
        let cancel = self.live()[index].cancel.clone();
        self.wipe_due(index, today, endpoint, run, &cancel, &std::cell::Cell::new(false));
    }

    /// Wipes on the scheduled day or sets the next date if the day has passed. The endpoint and
    /// cancellation token must still match. Returns true when Windows ending the session postponed
    /// the wipe. The wait can run past midnight, so a wipe found too late counts as missed.
    fn wipe_due(
        &self,
        index: usize,
        today: NaiveDate,
        endpoint: &str,
        run: Option<u64>,
        cancel: &Arc<AtomicBool>,
        waited: &std::cell::Cell<bool>,
    ) -> bool {
        let Some(server) = self.server(index).filter(|s| s.endpoint == endpoint) else {
            return false;
        };
        let Some(date) = server
            .next_wipe
            .as_deref()
            .and_then(|d| NaiveDate::parse_from_str(d, "%Y-%m-%d").ok())
        else {
            return false;
        };
        if date > today {
            return false;
        }
        // The date may be changed or called off, or restarts switched off, during the wait below or the backup.
        let still_due = |now: &Server| now.next_wipe == server.next_wipe && (now.restart_enabled || !server.restart_enabled);
        let (ended, late) = (std::cell::Cell::new(false), std::cell::Cell::new(false));
        let in_time = || {
            late.set(waited.get() && self.today() != today);
            !late.get()
        };
        if date == today {
            // Never wipe a server that was started again meanwhile, or whose files a backup is reading,
            // or one that took this one's place: held by id, its place can't shift while it is held.
            let held = self.hold_run_soon(index, endpoint, run, cancel, waited);
            let Some(index) = held.or_else(|| self.place_of(index, endpoint)) else {
                return false;
            };
            let wanted = || self.server(index).is_some_and(|now| now.endpoint == endpoint && still_due(&now));
            let result = if held.is_some() {
                // Given back even by a panic, which would leave it busy for good.
                let held = Sharing {
                    engine: self,
                    held: vec![index],
                };
                // Nor once Windows has begun to end the session during its backup: the date is kept for later that day.
                let result = wanted().then(|| {
                    if in_time() {
                        self.wipe_checked(
                            index,
                            today,
                            |now, entry| {
                                still_due(now)
                                    && Arc::ptr_eq(&entry.cancel, cancel)
                                    && {
                                        ended.set(self.session_ending());
                                        waited.set(waited.get() || ended.get());
                                        !ended.get()
                                    }
                                    && in_time()
                            },
                            || Ok(()),
                            || (),
                        )
                    } else {
                        Err(WIPE_CALLED_OFF.into())
                    }
                });
                drop(held);
                let Some(result) = result else { return false };
                result
            } else if !wanted() || self.called_off(index, endpoint, cancel) {
                return false;
            } else if self
                .live()
                .get(index)
                .is_some_and(|entry| run.is_some_and(|run| entry.run_generation != run))
            {
                // Its own stop and start, so the day isn't over for it.
                self.fail(Some(index), &format!("The wipe set for {date} wasn't done, as the server was started again first. It will run at the next scheduled restart today."));
                return false;
            } else {
                Err("A backup or another task was still using the server".into())
            };
            match result {
                Ok(()) => self.note(index, "Scheduled wipe done"),
                Err(error) if error == WIPE_CALLED_OFF && late.get() => {
                    if self
                        .take_wipe_date(index, endpoint, self.today(), |now, _| still_due(now))
                        .is_ok_and(|moved| moved.is_some())
                    {
                        self.save();
                        self.fail(Some(index), &format!("The wipe set for {date} was missed, as Windows was ending the session until that day was over. Setting a new date."));
                    }
                }
                Err(error) if error == WIPE_CALLED_OFF && ended.get() => self.note(
                    index,
                    "Windows began to end the session during the wipe's backup, so nothing was wiped yet",
                ),
                Err(error) if error == WIPE_CALLED_OFF => self.note(index, error),
                // One that deleted nothing is still due while the day lasts, and never after it.
                Err(error) if wanted() => {
                    _ = self.fail(
                        Some(index),
                        &format!("The wipe set for {date} failed, and is tried again at the next scheduled restart that day: {error}"),
                    )
                }
                Err(error) => _ = self.fail(Some(index), &format!("The wipe set for {date} failed: {error}")),
            }
        } else {
            if self
                .take_wipe_date(index, endpoint, today, |_, _| true)
                .is_ok_and(|moved| moved.is_some())
            {
                self.save();
            }
            self.fail(
                Some(index),
                &format!("The wipe set for {date} was missed, as no scheduled restart carried it out that day. Setting a new date."),
            );
        }
        ended.get()
    }

    /// Moves a wipe date that has come on to the next, and saves that, so no restart wipes for it again, not
    /// even after the app closes. Only while `allowed`, asked in the same hold. Err, with the date as it
    /// was, when it isn't or that can't be saved. The date as it was and as it is now, or None when none was due.
    pub(super) fn use_up_wipe(
        &self,
        index: usize,
        endpoint: &str,
        today: NaiveDate,
        allowed: impl Fn(&Server, &Live) -> bool,
    ) -> Result<Option<[String; 2]>, String> {
        let Some(moved) = self.take_wipe_date(index, endpoint, today, allowed)? else {
            return Ok(None);
        };
        if let Err(error) = self.try_save() {
            self.put_wipe_date_back(index, endpoint, moved);
            return Err(format!("The used up wipe date couldn't be saved, so nothing was wiped: {error}"));
        }
        Ok(Some(moved))
    }

    /// As `use_up_wipe`, not saved yet.
    fn take_wipe_date(
        &self,
        index: usize,
        endpoint: &str,
        today: NaiveDate,
        allowed: impl Fn(&Server, &Live) -> bool,
    ) -> Result<Option<[String; 2]>, String> {
        let mut config = self.config();
        let live = self.live();
        let Some((server, _)) = config
            .servers
            .get_mut(index)
            .zip(live.get(index))
            .filter(|(s, entry)| s.endpoint == endpoint && allowed(s, entry))
        else {
            return Err(WIPE_CALLED_OFF.into());
        };
        let Some(was) = server
            .next_wipe
            .clone()
            .filter(|date| NaiveDate::parse_from_str(date, "%Y-%m-%d").is_ok_and(|date| date <= today))
        else {
            return Ok(None);
        };
        let next = schedule::next_wipe(today, server.wipe_day, server.wipe_frequency, server.wipe_weeks)
            .format("%Y-%m-%d")
            .to_string();
        server.next_wipe = Some(next.clone());
        Ok(Some([was, next]))
    }

    /// Undoes `use_up_wipe`, unless the date was changed since.
    pub(super) fn put_wipe_date_back(&self, index: usize, endpoint: &str, [was, next]: [String; 2]) {
        if let Some(s) = self
            .config()
            .servers
            .get_mut(index)
            .filter(|s| s.endpoint == endpoint && s.next_wipe.as_deref() == Some(&next))
        {
            s.next_wipe = Some(was);
        }
    }

    /// Back to running after a stop that didn't go ahead, unless the server has gone. The token of that stop, which
    /// its cancel may have set, is given up with it: a later close from outside the app must not pass for a stop here.
    /// A successful resume reports whether the server is confirmed empty.
    pub(super) fn resume(&self, run: &RunKey, allowed: impl Fn(&Live) -> bool, message: &str) -> Option<bool> {
        self.with_session(run, |entry| {
            if !allowed(entry) || !run.same_process(entry) || !entry.process.as_ref().is_some_and(Process::alive) {
                return None;
            }
            entry.countdown = None;
            entry.in_countdown = false;
            entry.stop_after = None;
            entry.respawn_next_start = false;
            entry.note_logged(&run.name, message);
            // A stop worker can also unwind while stopping a map that is still loading.
            // Keep its startup turn unless the log watcher saw Ready during the stop.
            entry.state = if entry.stopping_start && entry.event_counts[crate::logwatch::Event::Ready.slot()] == 0 {
                State::Starting
            } else {
                State::Running
            };
            entry.stopping_start = false;
            entry.auto_start_paused_until = None;
            // What was planned after it goes while the token still says whose it was.
            lock(&self.pending_restarts).retain(|i| *i != run.index);
            entry.cancel = Arc::new(AtomicBool::new(false));
            entry.dynamic_refreshing = false;
            Some(entry.players.is_empty() && entry.has_fresh_roster())
        })
        .flatten()
    }

    /// Runs the player countdown. Returns false when it was cancelled. `minutes` is None when the
    /// countdown setting skips it, decided once as the stop was reserved (`countdown_minutes`), so
    /// the cancel offered then and what happens here always agree, even if the setting changes.
    pub(super) fn countdown(
        &self,
        run: &ActiveRun,
        server: &Server,
        (minutes, deadline): (Option<u32>, Option<Instant>),
        reason: &str,
        after: After,
        allowed: impl Fn(&Live) -> bool,
    ) -> bool {
        // Maps sharing a plugin installation must count down to the same deadline.
        let maintenance = self.with_session(&run.key, |entry| entry.plugin_maintenance).unwrap_or(false);
        let (saved_reason, skip_if_empty, quiet_if_empty, chat, broadcast, texts) = {
            let config = self.config();
            (
                config.shutdown_reason.clone(),
                config.skip_countdown_if_empty && !maintenance,
                config.skip_messages_if_empty,
                config.countdown_chat,
                config.countdown_broadcast,
                config.stop_texts.clone(),
            )
        };
        // Turning the countdown off covers everything except scheduled restarts.
        let note = |text: String, logged: bool| {
            self.with_session(&run.key, |entry| match allowed(entry) {
                true if logged => entry.note_logged(&server.name, text),
                true => entry.note(text),
                false => {}
            })
        };
        let empty = || {
            self.with_session(&run.key, |entry| {
                allowed(entry).then(|| entry.players.is_empty() && entry.has_fresh_roster())
            })
            .flatten()
        };
        let Some(minutes) = minutes else {
            note("Skipping the countdown".into(), true);
            return true;
        };
        // The reason the app comes with names an update, so players are told it only when there is one.
        let updates = matches!(after, After::Update | After::UpdateRestart | After::QueueUpdateRestart);
        // An empty saved reason means the user wants none, so the message simply leaves it out.
        let reason = match reason {
            "" if !updates && saved_reason.trim() == DEFAULT_REASON => "",
            "" => saved_reason.as_str(),
            given => given,
        };
        let minutes = schedule::round_countdown(minutes);
        // Custom warning minutes only apply to scheduled restarts. Empty means the standard steps.
        let marks = match after {
            After::Scheduled => schedule::warning_marks(&server.warning_times),
            After::Timed => crate::supervise::TIMED_WARNINGS.to_vec(),
            _ => Vec::new(),
        };
        let gap = |left: u32, standard: u32| {
            if marks.is_empty() {
                standard
            } else {
                schedule::next_warning(left, &marks)
            }
        };
        let send = |left: u32| {
            let text = countdown_text(left, reason, &texts);
            let Some(confirmed_empty) = empty() else { return };
            if quiet_if_empty && confirmed_empty {
                note(text, false);
            } else {
                if chat && self.command_on(run, &launch::chat(server, &text), &allowed).is_err() {
                    note(format!("The console isn't connected, so players didn't get: {text}"), false);
                }
                if left >= 60 && broadcast {
                    let _ = self.command_on(run, &launch::broadcast(server, &text), &allowed);
                }
                if left >= 60 || (left <= 10 && server.alert_ten_seconds) {
                    self.alert(server, Alert::Countdown, Some(&text), Tone::Info);
                }
            }
        };
        let remaining = |end| seconds_until(end, Instant::now());
        let total = minutes.saturating_mul(60);
        if deadline.map_or(total, remaining) == 0 {
            return true;
        }
        if !server.countdown_command.is_empty() {
            let _ = self.command_on(run, &server.countdown_command, &allowed);
        }
        // The warnings take time to send, so the end is a moment in time, not a count of loops.
        let end = deadline.unwrap_or_else(|| Instant::now() + Duration::from_secs(u64::from(total)));
        let mut left = deadline.map_or(total, remaining);
        if left == 0 {
            return true;
        }
        // Asked before the first warning too, or it would be told of a stop that comes a second later.
        if !after.planned() && skip_if_empty && empty() == Some(true) {
            note("Server is empty, skipping the countdown".into(), true);
            return true;
        }
        note(
            format!("Shutdown countdown started with {} min remaining.", left.div_ceil(60)),
            true,
        );
        // The time left at which the next warning goes out.
        let mut warn_at = left.saturating_sub(gap(left, schedule::first_gap(left.div_ceil(60))));
        send(left);
        while left > 0 {
            if !self
                .with_session(&run.key, |entry| {
                    if !allowed(entry) {
                        return false;
                    }
                    entry.countdown = Some(left);
                    true
                })
                .unwrap_or(false)
            {
                return false;
            }
            thread::sleep(Duration::from_secs(1));
            // Never later than one second on from the last look, even if the clock reads early.
            left = seconds_until(end, Instant::now()).min(left - 1);
            if !after.planned() && skip_if_empty && empty() == Some(true) {
                note("Server is empty, cancelling countdown".into(), true);
                break;
            }
            if left <= warn_at && left > 0 {
                send(left);
                warn_at = left.saturating_sub(gap(left, schedule::next_gap(left)));
            }
        }
        self.with_session(&run.key, |entry| {
            if !allowed(entry) {
                return false;
            }
            entry.countdown = None;
            true
        })
        .unwrap_or(false)
    }

    #[cfg(test)]
    #[cfg(windows)]
    pub(super) fn save_and_exit(&self, run: &ActiveRun, server: &Server, allowed: impl Fn(&Live) -> bool) -> Result<(), String> {
        self.save_and_ask(run, server, allowed).map(drop)
    }

    /// Saves and asks the server to exit. Returns whether its DoExit went out: not when it was gone already or was
    /// ended without a save. Err says why it had to be left running, in words that follow "as".
    pub(super) fn save_and_ask(&self, run: &ActiveRun, server: &Server, allowed: impl Fn(&Live) -> bool) -> Result<bool, String> {
        // From what is known of the run itself: a console found now may still turn its password down.
        let verified = !run.binds.guessed && (!run.binds.rcon_enabled || run.password.is_some());
        let found = self.run_with_console(run, server);
        let run = found.as_ref().unwrap_or(run);
        let up = || self.run_current(run, &allowed);
        let note = |line: String| {
            self.with_session(&run.key, |entry| {
                if allowed(entry) {
                    entry.note_logged(&server.name, line);
                }
            })
        };
        if !up() {
            return Ok(false);
        }
        if !server.shutdown_command.is_empty() && self.command_on(run, &server.shutdown_command, &allowed).is_ok() {
            thread::sleep(SHUTDOWN_COMMAND_PAUSE);
        }
        note("Saving World...".into());
        // A fresh connection each time. A game that is saving or loading can be too busy to answer one, so it
        // gets a while to, and the same for SaveWorld itself.
        let reached = self.command_soon(run, &launch::chat(server, "Saving World..."), &allowed).is_ok();
        let saved = if reached {
            self.save_confirmed(run, waits().save_wait, true, &allowed)
        } else {
            Err(None)
        };
        // Force stopped, crashed or started again meanwhile: there is nothing left to tell.
        if !up() {
            return Ok(false);
        }
        if saved != Err(None) {
            if let Err(Some(waited)) = saved {
                note(format!(
                    "The world save was not confirmed ({waited} s), telling the server to exit anyway"
                ));
            }
            let _ = self.command_on(run, &launch::chat(server, "Shutting down server..."), &allowed);
            #[cfg(target_os = "linux")]
            if let Some(process) = run.key.process {
                crate::linux::game::note_stop(&run.key.endpoint, process)
                    .map_err(|error| format!("its stop request could not be recorded: {error}"))?;
            }
            let mut sent = true;
            if let Err((out, error)) = self.command_on(run, "DoExit", &allowed) {
                sent = out;
                // The server may drop the link as it exits, before answering, and can take a while to go.
                let grace = Instant::now() + DOEXIT_GRACE;
                while up() && Instant::now() < grace {
                    thread::sleep(Duration::from_secs(1));
                }
                if up() {
                    let again = self.command_soon(run, "DoExit", &allowed);
                    sent |= !matches!(again, Err((false, _)));
                    if up() {
                        let again = again.err().map_or_else(|| "sent".to_string(), |(_, e)| e);
                        note(format!(
                            "DoExit got no confirmed reply: {error}; a fresh try after {} s: {again}",
                            DOEXIT_GRACE.as_secs()
                        ));
                    }
                }
            }
            return Ok(sent);
        }
        // Without RCON there is no save, so only an empty server is killed unless the user allowed it, and never
        // one that answered a short while ago, as it may just be busy saving.
        let force = self.config().allow_force_kill;
        let asked = run.binds.rcon_enabled && verified;
        let kept_up = |entry: &Live| {
            match entry {
            _ if force => None,
            _ if !verified => Some("its console couldn't be verified when the app reconnected to it. Restart it from the app once, or force stop it"),
            _ if asked && entry.last_answer.is_some_and(|at| at.elapsed() < HUNG_AFTER) => Some("its console answered a short while ago but not now, so its world couldn't be saved first. The next restart tries again, and ends it without a save if it is empty and hasn't answered for 5 minutes by then"),
            _ if !entry.players.is_empty() => Some("its console isn't connected and players are online"),
            _ if entry.is_roster_partial() => Some("its console isn't connected and the player list is incomplete"),
            _ => None,
        }
        };
        // This same run is left up.
        if let Some(why) = self
            .with_session(&run.key, |entry| {
                (allowed(entry) && run.key.same_process(entry)).then(|| kept_up(entry)).flatten()
            })
            .flatten()
        {
            return Err(why.into());
        }
        let ended = self.terminate_run(&run.key, |entry| allowed(entry) && kept_up(entry).is_none());
        if asked && ended == Killed::Ended {
            if let Some(index) = self.place_of(run.key.index, &run.key.endpoint) {
                self.fail(
                    Some(index),
                    "Its console didn't answer, so it was ended without saving its world. What it saved last is kept",
                );
            }
        }
        Ok(false)
    }

    /// As `command_on`, tried again for a while when the console can be reached but doesn't answer.
    pub(super) fn command_soon(
        &self,
        run: &ActiveRun,
        command: &str,
        allowed: &impl Fn(&Live) -> bool,
    ) -> Result<crate::rcon::Answer, (bool, String)> {
        let until = Instant::now() + waits().console_wait;
        loop {
            let error = match self.command_on(run, command, allowed) {
                Ok(answer) => return Ok(answer),
                Err(error) => error,
            };
            let reachable = run.binds.rcon_enabled && !run.binds.guessed && run.password.is_some();
            // One that went out may be running, and the same again would queue behind it.
            let sent = error.0 && matches!(command, "SaveWorld" | "DoExit");
            if sent || !reachable || !self.run_current(run, allowed) {
                return Err(error);
            }
            if Instant::now() >= until {
                // The connection kept open needs no login, which may be all that hangs.
                let key = rcon_addr(&run.binds)
                    .zip(run.password.clone())
                    .filter(|key| lock(&self.rcon_links).contains_key(key));
                let Some(key) = key else { return Err(error) };
                let answer = self.rcon_linked(key, command, || self.run_current(run, allowed))?;
                self.with_session(&run.key, |entry| entry.last_answer = Some(Instant::now()));
                return Ok(answer);
            }
            thread::sleep(waits().console_retry);
        }
    }

    /// The run with its console's port and password, when reconnecting to it couldn't prove them: the port its
    /// settings give, if Windows says this very process listens there. None when they are known or stay unknown.
    /// The password proves itself at the login. Nothing else that was guessed about the run is taken as known.
    fn run_with_console(&self, run: &ActiveRun, server: &Server) -> Option<ActiveRun> {
        if !run.binds.rcon_enabled || (!run.binds.guessed && run.password.is_some()) {
            return None;
        }
        let (pid, _) = run.key.process?;
        let settings = crate::ini::read_existing(&server.ini_dir().join("GameUserSettings.ini")).unwrap_or_default();
        let stored = |key: &str| {
            crate::ini::get(&settings, "ServerSettings", key)
                .map(|value| value.trim().trim_matches('"').to_string())
                .filter(|value| !value.is_empty())
        };
        let ports = [stored("RCONPort").and_then(|port| port.parse().ok()), Some(run.binds.rcon_port)];
        let own = |port: u16| {
            rcon_addr(&launch::Effective {
                rcon_port: port,
                ..run.binds.clone()
            })
            .is_some_and(|addr| {
                #[cfg(test)]
                if tests::LISTENS.get() == Some((pid, addr)) {
                    return true;
                }
                process::listens_on(pid, addr)
            })
        };
        let port = ports.into_iter().flatten().find(|port| own(*port))?;
        let password =
            stored("ServerAdminPassword").or_else(|| Some(server.rcon_password.clone()).filter(|password| !password.is_empty()))?;
        let binds = launch::Effective {
            guessed: false,
            rcon_port: port,
            ..run.binds.clone()
        };
        Some(ActiveRun {
            key: run.key.clone(),
            binds,
            password: Some(password),
            world: run.world.clone(),
        })
    }

    /// Sends SaveWorld and waits for the world to be written whole: the world file's time changed
    /// and no SQLite journal beside it, as `backup::create` waits on. An answer alone proves nothing,
    /// as the game may answer before it opens its journal. Waits up to `wait`, or `waits().save_new_world_wait`
    /// while there is neither a world file from before nor a journal. Ends at once when the server
    /// stops or crashes. Err holds the seconds waited without seeing the save finish, or None when the
    /// command never went out. `patient` keeps trying to send it for a while, as before a stop.
    pub(super) fn save_confirmed(
        &self,
        run: &ActiveRun,
        wait: Duration,
        patient: bool,
        allowed: &impl Fn(&Live) -> bool,
    ) -> Result<(), Option<u64>> {
        let before = run.world.as_deref().and_then(world_stamp);
        let began = Instant::now();
        match self.command_on(run, "SaveWorld", allowed) {
            Ok(_) => {}
            // Sent but unanswered: the save is probably running, and a second would queue behind it.
            Err((true, e)) => {
                self.with_session(&run.key, |entry| {
                    if allowed(entry) {
                        entry.note_logged(
                            &run.key.name,
                            format!("SaveWorld got no answer ({e}), watching the world file for the save"),
                        );
                    }
                });
            }
            // Never sent (no connection, login failed, or the link was closed), so one fresh try.
            Err((false, _)) => {
                let again = if patient {
                    self.command_soon(run, "SaveWorld", allowed)
                } else {
                    self.command_on(run, "SaveWorld", allowed)
                };
                if let Err((sent, e)) = again {
                    let what = if sent { "got no answer" } else { "wasn't delivered" };
                    self.with_session(&run.key, |entry| {
                        entry.note_logged(&run.key.name, format!("SaveWorld {what} ({e})"))
                    });
                    if !sent {
                        return Err(None);
                    }
                }
            }
        }
        self.wait_for_world(run, before, began, wait, allowed).map_err(Some)?;
        self.history.mark(&run.key.endpoint, crate::history::Kind::Save);
        Ok(())
    }

    pub(super) fn wait_for_world(
        &self,
        run: &ActiveRun,
        before: Option<SystemTime>,
        began: Instant,
        wait: Duration,
        allowed: &impl Fn(&Live) -> bool,
    ) -> Result<(), u64> {
        // Where it saves isn't known, as when its launch options are a guess, so there is only time to give it.
        let Some(world) = run.world.as_deref() else {
            let until = Instant::now() + waits().save_new_world_wait.min(wait);
            while Instant::now() < until && self.run_current(run, allowed) {
                thread::sleep(SAVE_POLL);
            }
            return Err(began.elapsed().as_secs());
        };
        let journal = world.with_extension("ark-journal");
        let waiting = Instant::now();
        // ARK writes one save in two goes. For a moment between them the time has changed and no journal is there, so only
        // a second look that finds the same counts.
        let mut looked_done = None;
        let mut late_looks = 0;
        loop {
            if !self.run_current(run, allowed) {
                return Err(waiting.elapsed().as_secs());
            }
            let now = world_stamp(world);
            let writing = fs::metadata(&journal).map_or_else(|e| e.kind() != io::ErrorKind::NotFound, |_| true);
            let done = now.filter(|_| now != before && !writing);
            if done.is_some() && done == looked_done {
                if self
                    .with_session(&run.key, |entry| {
                        if !Self::current_process(run, entry, allowed) {
                            return false;
                        }
                        entry.note_logged(&run.key.name, format!("World saved in {} s", began.elapsed().as_secs()));
                        true
                    })
                    .unwrap_or(false)
                {
                    return Ok(());
                }
                return Err(waiting.elapsed().as_secs());
            }
            looked_done = done;
            // A journal means the save is under way, which gets longer than `wait` to finish.
            let limit = if writing {
                waits().save_journal_wait.max(wait)
            } else if before.is_none() {
                waits().save_new_world_wait.min(wait)
            } else {
                wait
            };
            // One that looks done gets its second look, however late it ended, and one more in case the first fell
            // between the two goes. A file that still changes after those has had its time.
            if waiting.elapsed() >= limit {
                if done.is_none() || late_looks == 2 {
                    return Err(limit.as_secs());
                }
                late_looks += 1;
            }
            thread::sleep(SAVE_POLL);
        }
    }
}

/// Calls off `entry`'s countdown, and those of the servers one request is stopping with it, which would
/// otherwise go down for an update that no longer comes.
pub(super) fn call_off_countdown(live: &[Live], entry: &Live) {
    entry.cancel.store(true, Ordering::Relaxed);
    call_off_group(live, entry.stop_group);
}

/// Whether a stop asked for now may take the place of `entry`'s countdown. Not one of a group an update
/// stops together: calling that off reaches servers the caller may not be allowed to touch.
fn can_overtake(entry: &Live) -> bool {
    countdown_cancellable(entry) && entry.stop_group.is_none() && !entry.plugin_maintenance
}

/// What a stop settles before it takes the locks (`Engine::stop_plan`).
pub(super) struct StopPlan {
    pub(super) update_auth: Option<RestartAuth>,
    countdown: Option<u32>,
    due: Option<DateTime<Local>>,
    deadline: Option<Instant>,
    counts: bool,
    lasting: bool,
    pause: Duration,
    paused_until: Instant,
}

/// Marks the running or starting server `entry` (`current` in the settings) stopping for `after`, under the
/// locks. `group` names the servers one request stops together, so a cancel of one calls them all off.
/// Returns its run, whether it was running, and its token.
pub(super) fn reserve_stop(
    index: usize,
    current: &Server,
    entry: &mut Live,
    plan: &StopPlan,
    after: After,
    cancel: &Arc<AtomicBool>,
    group: Option<u64>,
) -> (ActiveRun, bool, Arc<AtomicBool>) {
    let running = entry.state == State::Running;
    entry.stopping_start = entry.state == State::Starting;
    entry.state = State::Stopping;
    entry.stop_after = Some(after);
    entry.start_retry = None;
    entry.start_is_independent = false;
    entry.auto_start_paused_until = Some(plan.paused_until);
    entry.cancel = cancel.clone();
    entry.stop_group = group;
    // A running server with a countdown to go through can be called off until that is over.
    entry.in_countdown = running && plan.counts;
    // The old refresh now has a different owner, even if this countdown is cancelled.
    entry.dynamic_refreshing = false;
    // The game this stop is for, so a force stop and a new start meanwhile are never sent its
    // DoExit or killed by it, and the run, so what follows is never done for a later one.
    (ActiveRun::capture(index, current, entry), running, cancel.clone())
}

/// A stop that was reserved (`stop_checked_at`), as the thread that does its work has it.
struct StopRun {
    update_auth: Option<RestartAuth>,
    engine: Arc<Engine>,
    index: usize,
    server: Server,
    run: ActiveRun,
    /// The stop's own token, by which it tells that the stop under way is still this one.
    cancel: Arc<AtomicBool>,
    countdown: Option<u32>,
    deadline: Option<Instant>,
    due: Option<DateTime<Local>>,
    reason: String,
    after: After,
    /// Whether the server was up, rather than still starting.
    running: bool,
    lasting: bool,
    paused_until: Instant,
    /// Those waiting to hear how the update after this stop ends (`Engine::stop_reserved`).
    done: Vec<mpsc::Sender<bool>>,
}

impl Drop for StopRun {
    fn drop(&mut self) {
        if self.after == After::ApiUpdateRestart {
            // Cancellation replaces entry.cancel and profiles can move. Only take our own ZIP.
            let pending = self
                .engine
                .live()
                .iter_mut()
                .find(|entry| {
                    entry
                        .prepared_api
                        .as_ref()
                        .is_some_and(|(owner, _)| Arc::ptr_eq(owner, &self.cancel))
                })
                .and_then(|entry| entry.prepared_api.take());
            drop(pending);
        }
    }
}

impl StopRun {
    fn still_authorized(&self) -> bool {
        if let Some(auth) = &self.update_auth {
            if let Err(reason) = auth.check() {
                self.leave_running(&reason);
                self.drop_pending();
                auth.notify_denied(&reason);
                return false;
            }
        }
        true
    }

    fn run(mut self) {
        // Whether the game was sent its DoExit.
        let mut exit_sent = false;
        if self.running {
            let counted = self.engine.countdown(
                &self.run,
                &self.server,
                (self.countdown, self.deadline),
                &self.reason,
                self.after,
                |entry| self.active_stop(entry),
            );
            let ready = self.engine.close_countdown(&self.run.key, &self.cancel, counted);
            if ready && !self.still_authorized() {
                return;
            }
            if ready && !matches!(self.after, After::Nothing | After::Update) {
                let hold = {
                    let config = self.engine.config();
                    let live = self.engine.live();
                    let group = live
                        .get(self.index)
                        .filter(|entry| Arc::ptr_eq(&entry.cancel, &self.cancel))
                        .and_then(|entry| entry.stop_group);
                    let why = config.servers.iter().zip(live.iter()).find_map(|(s, entry)| {
                        let member = s.endpoint == self.server.endpoint || (group.is_some() && group == entry.stop_group);
                        if member {
                            self.engine.mod_start_hold(s)
                        } else {
                            None
                        }
                    });
                    if why.is_some() {
                        call_off_group(&live, group);
                    }
                    why
                };
                if let Some(why) = hold {
                    self.leave_running(&why);
                    self.drop_pending();
                    return;
                }
            }
            if !ready {
                if !self.crashed_in_countdown() || self.after == After::Nothing {
                    self.drop_pending();
                    return;
                }
                self.engine.with_session(&self.run.key, |entry| {
                    entry.note_logged(
                        &self.server.name,
                        "The server stopped during the countdown, so what was planned goes ahead",
                    )
                });
                self.engine.mark_restart(&self.run.key, self.after);
            } else if self.after == After::ApiUpdateRestart
                && !self.engine.api_stop_ready(self.index, &self.server, &self.run.key, &self.cancel)
            {
                self.leave_running("the prepared ArkAPI update is no longer ready");
                self.drop_pending();
                return;
            } else if let Err(why) = {
                self.engine.mark_restart(&self.run.key, self.after);
                self.engine
                    .save_and_ask(&self.run, &self.server, |entry| self.active_stop(entry))
                    .map(|sent| exit_sent = sent)
            } {
                self.leave_running(&why);
                self.drop_pending();
                return;
            } else {
                self.engine.with_session(&self.run.key, |entry| entry.left_told = None);
            }
        } else {
            // A server that hasn't finished starting can't save, so it goes straight away.
            if !self.still_authorized() {
                return;
            }
            self.engine.mark_restart(&self.run.key, self.after);
            let recovery = self.after == After::CacheRestart;
            let safe = !recovery || self.engine.recovery_safe(&self.server, &self.run.key);
            let ended = safe
                && self.engine.terminate_checked(
                    &self.run.key,
                    |entry| self.active_stop(entry) && (!recovery || api_recovery::candidate(entry)),
                    |current| !recovery || api_recovery::permitted(current, &self.server, true),
                ) == Killed::Ended;
            if recovery && !ended {
                self.engine.with_session(&self.run.key, |entry| {
                    if self.active_stop(entry) {
                        // The log watcher counts Ready even while a stop is reserved. It may never be emitted again.
                        entry.state = if entry.event_counts[crate::logwatch::Event::Ready.slot()] > 0 {
                            State::Running
                        } else {
                            State::Starting
                        };
                        entry.stopping_start = false;
                        entry.api_warning = None;
                        entry.note("ArkAPI recovery cancelled. Check the server before starting again.");
                    }
                });
                self.drop_pending();
                return;
            }
        }
        // The day the restart was set for: its save can run past midnight, and it can crash the day before.
        let day = self.due.map_or_else(|| Local::now().date_naive(), |at| at.date_naive());
        self.wait_for_exit(exit_sent);
        if self.cancelled() {
            self.drop_pending();
            return; // force stopped, so what was planned for afterwards is off
        }
        if self.after == After::Nothing {
            // Nothing follows it, so the only thing left to tell of is that it is still there.
            self.wait_seen_stopped();
            if self.still_stopping() {
                self.engine
                    .fail(Some(self.index), "It hasn't stopped. Force stop it, or stop it from its console");
            }
            return;
        }
        thread::sleep(Duration::from_secs(5));
        // The process is gone, but only the supervisor's next look marks the server stopped, and one
        // still preparing to launch is let go by its own thread.
        self.wait_seen_stopped();
        // Force stop may have been pressed during the wait, which calls off whatever was to follow.
        if self.cancelled() {
            self.drop_pending();
            return;
        }
        if self.still_stopping() {
            self.drop_pending();
            lock(&self.engine.turn_stops).remove(&self.server.endpoint);
            self.engine.fail(
                Some(self.index),
                "It hasn't stopped, so what was planned after its stop was left out. Force stop it, or stop it from its console",
            );
            return;
        }
        // A force stop Windows refuses can give the run a fresh token between the two checks above.
        // This stop must not use the new token as its own.
        if self.cancelled() {
            self.drop_pending();
            return;
        }
        self.usual_pause();
        let done = std::mem::take(&mut self.done);
        self.engine.after_authorized_stop(
            self.index,
            &self.server,
            self.after,
            day,
            Some(self.run.key.generation),
            done,
            self.update_auth.take(),
        );
        self.plan_done();
    }

    fn owns_stop(&self, entry: &Live) -> bool {
        entry.state == State::Stopping && Arc::ptr_eq(&entry.cancel, &self.cancel)
    }

    fn cancelled(&self) -> bool {
        self.cancel.load(Ordering::Relaxed)
    }

    fn active_stop(&self, entry: &Live) -> bool {
        self.owns_stop(entry) && !self.cancelled()
    }

    /// Whether the server still shows as going down by this stop.
    fn still_stopping(&self) -> bool {
        self.engine
            .with_session(&self.run.key, |entry| self.active_stop(entry))
            .unwrap_or(false)
    }

    /// As `still_stopping`, with its game still there.
    fn stopping(&self) -> bool {
        self.engine
            .with_session(&self.run.key, |entry| {
                self.active_stop(entry) && entry.process.as_ref().is_some_and(Process::alive)
            })
            .unwrap_or(false)
    }

    /// Once the stop is over the wait is for a start that fails. Any other pause set meanwhile stays.
    fn usual_pause(&self) {
        let wait = self.engine.failed_start_wait();
        self.engine.with_session(&self.run.key, |entry| {
            if !self.lasting && entry.auto_start_paused_until == Some(self.paused_until) {
                entry.auto_start_paused_until = Some(Instant::now() + wait);
            }
        });
    }

    /// Calls off what was planned after it.
    fn drop_pending(&self) {
        if let Some(auth) = &self.update_auth {
            self.engine.clear_matching_restart_auth(&self.server.endpoint, auth);
        }
        self.engine.with_session(&self.run.key, |entry| {
            if Arc::ptr_eq(&entry.cancel, &self.cancel) {
                lock(&self.engine.pending_restarts).retain(|i| *i != self.index);
                entry.stop_after = None;
            }
        });
        self.usual_pause();
    }

    /// After a countdown that didn't run out: a server still up goes on running, and players hear so. Returns
    /// whether it was cut short by the server going down by itself.
    fn crashed_in_countdown(&self) -> bool {
        // The server may have crashed meanwhile, and a new one may be starting.
        if let Some(confirmed_empty) = self.engine.resume(
            &self.run.key,
            |entry| self.owns_stop(entry),
            "Countdown cancelled, not shutting down.",
        ) {
            let quiet = self.after.planned() && self.engine.config().skip_messages_if_empty && confirmed_empty;
            if !quiet {
                let _ = self.engine.rcon_on(&self.run, &launch::chat(&self.server, "Shutdown cancelled!"));
            }
        }
        // A crash during the countdown still gets the restart or update that was planned. Without
        // this the server stays down until the pause set as it was reserved runs out, 20 minutes by default.
        !self.cancelled()
            && self
                .engine
                .with_session(&self.run.key, |entry| {
                    entry.state == State::Stopped && Arc::ptr_eq(&entry.cancel, &self.cancel) && entry.process.is_none()
                })
                .unwrap_or(false)
    }

    /// Leaves a server up that couldn't be saved, and tells `why`.
    fn leave_running(&self, why: &str) {
        if self
            .engine
            .resume(&self.run.key, |entry| self.active_stop(entry), "The stop didn't go ahead.")
            .is_some()
        {
            // One nobody asked for comes round again and again, so it's said once a day until a stop works.
            let text = format!("It was left running, as {why}");
            let asked = matches!(self.after, After::Nothing | After::Restart | After::Update | After::QueueRestart);
            let now = Local::now();
            let told = self
                .engine
                .with_session(&self.run.key, |entry| {
                    let told = entry
                        .left_told
                        .is_some_and(|at| (now - at).abs() < chrono::TimeDelta::hours(LEFT_AGAIN));
                    if !told {
                        entry.left_told = Some(now);
                    }
                    told
                })
                .unwrap_or(false);
            if told && !asked {
                self.engine.note(self.index, text);
            } else {
                self.engine.fail(Some(self.index), &text);
            }
        }
    }

    /// Gives the game its time to go, and ends one that doesn't.
    fn wait_for_exit(&self, exit_sent: bool) {
        let deadline = Instant::now() + GRACEFUL_TIMEOUT;
        while Instant::now() < deadline && self.stopping() {
            thread::sleep(Duration::from_secs(1));
        }
        if self.stopping() {
            self.engine.end_ignoring(&self.run.key, |entry| self.active_stop(entry));
        } else if exit_sent && !self.cancelled() {
            self.engine.worked(&self.run.key.endpoint, FORCED_END);
        }
    }

    fn wait_seen_stopped(&self) {
        let until = Instant::now() + waits().stopped_wait;
        while Instant::now() < until && self.still_stopping() {
            thread::sleep(Duration::from_millis(200));
        }
    }

    /// What was planned after it has been done. Found by its id, as its place may have shifted meanwhile.
    fn plan_done(&self) {
        let config = self.engine.config();
        let at = config
            .servers
            .iter()
            .position(|s| s.endpoint == self.run.key.endpoint)
            .unwrap_or(usize::MAX);
        if let Some(entry) = self
            .engine
            .live()
            .get_mut(at)
            .filter(|entry| entry.run_generation == self.run.key.generation && Arc::ptr_eq(&entry.cancel, &self.cancel))
        {
            entry.stop_after = None;
        }
    }
}

#[cfg(test)]
mod rolling_tests {
    use super::*;

    #[test]
    fn a_rolling_stop_keeps_its_grant_even_when_the_update_is_cancelled_after_exit() {
        for (revoked, manual) in [(true, true), (true, false), (false, true), (false, false)] {
            let server = Server {
                endpoint: "alpha".into(),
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
            let auth = RestartAuth::new(
                "operator",
                "key",
                vec!["operate"],
                move || if revoked { Err("revoked".into()) } else { Ok(()) },
                None,
            );
            engine.register_restart_auth("alpha", auth.clone());
            lock(&engine.pending_restarts).push(0);
            lock(&engine.turn_stops).insert("alpha".into());
            if manual {
                engine.cancel_waiting(0);
                assert!(engine.peek_restart_auth("alpha").is_none());
            }
            engine.after_authorized_stop(
                0,
                &server,
                After::QueueUpdateRestart,
                Local::now().date_naive(),
                None,
                Vec::new(),
                Some(auth.clone()),
            );
            assert!(lock(&engine.pending_restarts).is_empty());
            assert!(lock(&engine.turn_stops).is_empty());
            let held = engine.peek_restart_auth("alpha");
            let queued = lock(&engine.queue).pop_front();
            if revoked {
                assert!(held.is_none() && queued.is_none());
            } else {
                assert!(RestartAuth::same_request(Some(&auth), held.as_ref()));
                assert!(matches!(
                    (manual, queued),
                    (true, Some(Queued::StartOnly(0))) | (false, Some(Queued::UpdateStart(0, ASKED)))
                ));
            }
        }
    }

    #[test]
    fn a_restart_after_a_stop_takes_only_its_own_grant() {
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
        let grant = |revoked: bool| {
            RestartAuth::new(
                "operator",
                "key",
                vec!["operate"],
                move || if revoked { Err("revoked".into()) } else { Ok(()) },
                None,
            )
        };
        let foreign = grant(true);
        engine.register_restart_auth("alpha", foreign.clone());
        let cancel = engine.live()[0].cancel.clone();
        // A local restart leaves the queued guard with its job and carries no auth of its own.
        let local = engine.plan_start_unless(0, "alpha", None, Some(&cancel), None);
        assert!(local.auth.is_none());
        assert!(RestartAuth::same_request(
            Some(&foreign),
            engine.peek_restart_auth("alpha").as_ref()
        ));
        // Another request's stop keeps its own grant for try_start without disturbing the foreign queued guard.
        let other = grant(false);
        let plan = engine.plan_start_unless(0, "alpha", None, Some(&cancel), Some(&other));
        assert!(RestartAuth::same_request(Some(&other), plan.auth.as_ref()));
        assert!(RestartAuth::same_request(
            Some(&foreign),
            engine.peek_restart_auth("alpha").as_ref()
        ));
        let plan = engine.plan_start_unless(0, "alpha", None, Some(&cancel), Some(&foreign));
        assert!(RestartAuth::same_request(Some(&foreign), plan.auth.as_ref()));
        assert!(engine.peek_restart_auth("alpha").is_none());
    }

    #[test]
    fn a_revoked_restart_still_refuses_to_start_if_the_guard_map_was_cleared_or_replaced() {
        let server = Server {
            endpoint: "alpha".into(),
            ..Server::default()
        };
        for (after, replace_with_foreign) in [
            (After::Restart, false),
            (After::Restart, true),
            (After::ApiUpdateRestart, false),
            (After::ApiUpdateRestart, true),
        ] {
            let engine = Engine::new(
                Config {
                    servers: vec![server.clone()],
                    no_save: true,
                    ..Config::default()
                },
                false,
            );
            let denied = Arc::new(AtomicBool::new(false));
            let flagged = denied.clone();
            let revoked = RestartAuth::new(
                "operator",
                "key",
                vec!["operate"],
                || Err("revoked".into()),
                Some(Arc::new(move |_| flagged.store(true, Ordering::SeqCst))),
            );
            let foreign = RestartAuth::new("operator", "other", vec!["operate"], || Ok(()), None);
            if replace_with_foreign {
                engine.register_restart_auth("alpha", foreign.clone());
            } else {
                engine.clear_restart_auth("alpha");
            }
            engine.after_authorized_stop(0, &server, after, Local::now().date_naive(), None, Vec::new(), Some(revoked));
            assert!(denied.load(Ordering::SeqCst), "revoked grant must still be enforced");
            assert_eq!(engine.state_of(0), Some(State::Stopped));
            if replace_with_foreign {
                assert!(RestartAuth::same_request(
                    Some(&foreign),
                    engine.peek_restart_auth("alpha").as_ref()
                ));
            }
        }
    }
}
