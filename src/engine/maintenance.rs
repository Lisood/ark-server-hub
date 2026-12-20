//! Graceful-only, local maintenance. There is deliberately no escalation to a forced stop.
use super::*;
use crate::plugins::{self, Action};

const CHANGED: &str = "The affected profiles or running servers changed. Refresh Server plugins before trying again.";
const CANCELLED: &str = "Maintenance cancelled. Check each map before restarting. No plugin change was applied.";
const UNCONFIRMED: &str = "A clean stop could not be confirmed. No plugin change was applied. Check each map and loader before restarting.";

pub(crate) struct Plan {
    members: Vec<Member>,
    root: crate::paths::FileId,
}
struct Member {
    index: usize,
    server: Server,
    generation: u64,
    players: Option<String>,
}

impl Plan {
    pub(crate) fn running(&self) -> impl Iterator<Item = &str> {
        self.members.iter().filter_map(|m| m.players.as_deref())
    }
    fn matches(&self, servers: &[Server], live: &[Live], stopped: bool) -> bool {
        self.members.iter().all(|m| {
            let Some(s) = servers.get(m.index) else { return false };
            let Some(entry) = live.get(m.index) else { return false };
            let running = m.players.is_some() && !stopped;
            s.endpoint == m.server.endpoint
                && s.folder == m.server.folder
                && s.api_version == m.server.api_version
                && recovery::input_key(s) == recovery::input_key(&m.server)
                && entry.run_generation == m.generation
                && !entry.launching
                && entry.plugin_maintenance == stopped
                && !entry.backing_up
                && !entry.settings_zip
                && !entry.writing_settings
                && if running {
                    entry.state == State::Running
                        && entry.process.as_ref().is_some_and(Process::alive)
                        && entry.active_binds().is_some_and(|b| !b.guessed && b.rcon_enabled)
                        && entry.run_password.is_some()
                        && entry.run_world.is_some()
                } else {
                    entry.state == State::Stopped
                        && entry.process.is_none()
                        && (stopped
                            || (entry.stop_after.is_none() && !entry.after_stop && entry.start_retry.is_none() && !entry.start_waiting))
                }
        })
    }
}

// Keep the reviewed packages open against replacement until the journalled commit has
// checked them again. This path is Windows-only. A failed open never begins a stop.
fn pin(action: &Action) -> Result<Vec<fs::File>, String> {
    let mut files = Vec::new();
    let mut check = |path: &Path, digest: &str| -> Result<(), String> {
        crate::plugin_feed::allow_digest(digest)?;
        let mut options = OpenOptions::new();
        options.read(true);
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            options.share_mode(1);
        }
        let file = options
            .open(path)
            .map_err(|_| "Close any programs writing to the package and try again.")?;
        if plugins::inspect_zip(path)?.sha256 != digest {
            return Err("The package changed after review. Select it again.".into());
        }
        files.push(file);
        Ok(())
    };
    match action {
        Action::Install { path, sha256 } => check(path, sha256)?,
        Action::UpdateSelected { packages } => {
            for p in packages {
                check(&p.path, &p.sha256)?;
            }
        }
        Action::StageConfig { .. } | Action::DiscardConfig { .. } => return Err(CHANGED.into()),
        _ => {}
    }
    Ok(files)
}

struct Reservation<'a> {
    engine: &'a Engine,
    plan: &'a Plan,
    cancel: Arc<AtomicBool>,
    runs: Vec<(ActiveRun, &'a Server)>,
    // Exits are sent in order. A lost RCON reply can mean the game is already closing.
    exits: usize,
}

impl Drop for Reservation<'_> {
    fn drop(&mut self) {
        for (position, (run, server)) in self.runs.iter().enumerate() {
            if position < self.exits {
                self.engine.with_session(&run.key, |entry| {
                    if entry.state == State::Stopping && Arc::ptr_eq(&entry.cancel, &self.cancel) {
                        entry.note_logged(&server.name, "Shutdown requested. Check the server if it does not stop.");
                    }
                });
                continue;
            }
            let resumed = self.engine.resume(
                &run.key,
                |l| l.state == State::Stopping && Arc::ptr_eq(&l.cancel, &self.cancel),
                "Server plugin maintenance ended without a confirmed stop.",
            );
            if resumed.is_some() && !self.engine.session_ending() && !thread::panicking() {
                let _ = self.engine.rcon_on(run, &launch::chat(server, "Shutdown cancelled!"));
            }
        }
        let mut live = self.engine.live();
        for m in &self.plan.members {
            if let Some(entry) = live.get_mut(m.index) {
                entry.plugin_maintenance = false;
                if Arc::ptr_eq(&entry.cancel, &self.cancel) {
                    entry.stop_after = None;
                    entry.stop_group = None;
                }
            }
        }
    }
}
impl Reservation<'_> {
    fn check(&self) -> Result<(), String> {
        if self.engine.session_ending() || self.cancel.load(Ordering::Relaxed) {
            Err(CANCELLED.into())
        } else {
            Ok(())
        }
    }
    fn check_stop_ownership(&self) -> Result<(), String> {
        self.check()?;
        let live = self.engine.live();
        for m in &self.plan.members {
            let entry = live.get(m.index).ok_or(CHANGED)?;
            if !entry.plugin_maintenance
                || entry.run_generation != m.generation
                || (m.players.is_some() && !Arc::ptr_eq(&entry.cancel, &self.cancel))
            {
                return Err(UNCONFIRMED.into());
            }
        }
        Ok(())
    }
    fn stop(&mut self) -> Result<(), String> {
        self.check()?;
        let engine = self.engine;
        let cancel = &self.cancel;
        let allowed = |l: &Live| {
            l.plugin_maintenance && l.state == State::Stopping && Arc::ptr_eq(&l.cancel, cancel) && !cancel.load(Ordering::Relaxed)
        };
        // All countdowns end together. Save every map before requesting even one exit.
        let deadline = Instant::now() + Duration::from_secs(300);
        let ok = thread::scope(|scope| {
            let mut handles = Vec::new();
            for (run, s) in &self.runs {
                handles.push(scope.spawn(move || {
                    let counted = engine.countdown(
                        run,
                        s,
                        (Some(5), Some(deadline)),
                        "for server plugin maintenance",
                        After::Nothing,
                        allowed,
                    );
                    if !counted {
                        cancel.store(true, Ordering::Release);
                    }
                    counted
                }));
            }
            handles.into_iter().all(|h| h.join().unwrap_or(false))
        });
        for (run, _) in &self.runs {
            if !engine.close_countdown(&run.key, &self.cancel, ok) {
                return Err(CANCELLED.into());
            }
        }
        for (run, _) in &self.runs {
            self.check()?;
            engine
                .save_confirmed(run, waits().save_wait, true, &allowed)
                .map_err(|_| UNCONFIRMED)?;
        }
        for (position, (run, _)) in self.runs.iter().enumerate() {
            self.check()?;
            // Assume a send until the transport positively rules it out, including on unwind.
            self.exits = position + 1;
            if let Err((sent, _)) = engine.command_on(run, "DoExit", &allowed) {
                if !sent {
                    self.exits = position;
                }
                let up = || engine.with_session(&run.key, |l| allowed(l) && l.process.as_ref().is_some_and(Process::alive)) == Some(true);
                let grace = Instant::now() + DOEXIT_GRACE;
                while up() && Instant::now() < grace {
                    thread::sleep(Duration::from_millis(500));
                }
                self.check()?;
                if up() {
                    self.exits = position + 1;
                    if matches!(engine.command_soon(run, "DoExit", &allowed), Err((false, _))) && !sent {
                        self.exits = position;
                        return Err(UNCONFIRMED.into());
                    }
                } else if !sent {
                    return Err(UNCONFIRMED.into());
                }
            }
        }
        let until = Instant::now() + GRACEFUL_TIMEOUT;
        loop {
            self.check_stop_ownership()?;
            let stopped = self.plan.matches(&engine.config().servers, &engine.live(), true);
            if stopped && install_process(&self.plan.members[0].server).is_none() {
                return Ok(());
            }
            if Instant::now() >= until {
                return Err(UNCONFIRMED.into());
            }
            thread::sleep(Duration::from_millis(500));
        }
    }
    fn restart(&self, m: &Member) -> Result<(), String> {
        let engine = self.engine;
        if engine.session_ending() || self.cancel.load(Ordering::Relaxed) {
            return Err("Further restarts were cancelled.".into());
        }
        {
            let config = engine.config();
            let mut live = engine.live();
            let current = config.servers.get(m.index).ok_or(CHANGED)?;
            if recovery::input_key(current) != recovery::input_key(&m.server)
                || current.api_version != m.server.api_version
                || !live[m.index].plugin_maintenance
                || !Arc::ptr_eq(&live[m.index].cancel, &self.cancel)
            {
                return Err(CHANGED.into());
            }
            live[m.index].stop_after = None;
            live[m.index].stop_group = None;
        }
        engine.restart_after_plugins(m.index, &m.server, m.generation, &self.cancel)?;
        let mut ready_since = None;
        let until = Instant::now() + Duration::from_secs(900);
        loop {
            let (state, attempt) = {
                let config = engine.config();
                let live = engine.live();
                let entry = live.get(m.index).ok_or(CHANGED)?;
                if config.servers.get(m.index).is_none_or(|s| s.endpoint != m.server.endpoint)
                    || entry.run_generation != m.generation.wrapping_add(1)
                {
                    return Err(CHANGED.into());
                }
                (entry.state, entry.review_attempt)
            };
            if state == State::Running {
                if attempt.is_some_and(|id| engine.maintenance_loads_verified(id)) {
                    return Ok(());
                }
                if ready_since.get_or_insert_with(Instant::now).elapsed() >= Duration::from_secs(45) {
                    return Err("The game is running but plugin loads remain unconfirmed. Check the loader log.".into());
                }
            }
            if !matches!(state, State::Starting | State::Running)
                || engine.session_ending()
                || self.cancel.load(Ordering::Relaxed)
                || Instant::now() >= until
            {
                return Err("Readiness and plugin loads could not both be verified. Check Server stats and the loader log.".into());
            }
            thread::sleep(Duration::from_secs(1));
        }
    }
}

impl Engine {
    pub(crate) fn maintenance_plan(&self, root: &Path) -> Result<Plan, String> {
        let id = crate::paths::FileId::directory(root).map_err(|_| CHANGED)?;
        let dirs: Vec<_> = self
            .config()
            .servers
            .iter()
            .map(|s| (s.endpoint.clone(), s.folder.clone(), s.win64()))
            .collect();
        let mut indexes = vec![];
        let real = crate::paths::Real::of(root).map_err(|_| CHANGED)?;
        for (i, (_, folder, path)) in dirs.iter().enumerate() {
            if !folder.trim().is_empty() && crate::paths::Real::of(path).map_err(|_| CHANGED)? == real {
                indexes.push(i);
            }
        }
        let config = self.config();
        let live = self.live();
        if indexes.is_empty()
            || !config
                .servers
                .iter()
                .map(|s| (&s.endpoint, &s.folder))
                .eq(dirs.iter().map(|(id, f, _)| (id, f)))
        {
            return Err(CHANGED.into());
        }
        let mut members = vec![];
        for index in indexes {
            let server = config.servers[index].clone();
            let entry = live.get(index).ok_or(CHANGED)?;
            let players = match entry.state {
                State::Running => Some(format!(
                    "{}: {}",
                    server.name,
                    if entry.has_fresh_roster() && !entry.is_roster_partial() {
                        format!("{} online", entry.players.len())
                    } else {
                        "online count unknown".into()
                    }
                )),
                State::Stopped => None,
                _ => return Err(CHANGED.into()),
            };
            members.push(Member {
                index,
                server,
                players,
                generation: entry.run_generation,
            });
        }
        Ok(Plan { members, root: id })
    }

    pub(crate) fn maintain_plugins(
        &self,
        target: (usize, &Plan),
        revision: &str,
        action: &Action,
        restart: bool,
        cancel: Arc<AtomicBool>,
        release: Option<&crate::plugin_feed::Release>,
    ) -> Result<Completed, String> {
        self.refuse_on_client_copy()?;
        let (index, plan) = target;
        if !cfg!(windows) || plan.running().next().is_none() {
            return Err(CHANGED.into());
        }
        let first = plan.members.iter().find(|m| m.index == index).ok_or(CHANGED)?;
        let root = first.server.win64();
        let _pins = pin(action)?;
        let _lock = plugins::lock(&root)?;
        let inv = plugins::inventory(&root)?;
        if !plugins::current(&inv.revision, revision) || !inv.warnings.is_empty() || plugins::pending_recovery(&root)?.is_some() {
            return Err("The installation changed or needs repair. Refresh before maintenance.".into());
        }
        let same = || -> Result<(), String> {
            let next = self.maintenance_plan(&root)?;
            if next.root != plan.root || !next.members.iter().map(|m| m.index).eq(plan.members.iter().map(|m| m.index)) {
                return Err(CHANGED.into());
            }
            Ok(())
        };
        same()?;
        let stop = self.stop_plan((Some(5), None), After::Nothing);
        if restart {
            for m in plan.members.iter().filter(|m| m.players.is_some()) {
                if let Some(why) = self.launch_hold(&m.server) {
                    return Err(format!("{} cannot restart. {why}", m.server.name));
                }
                if self.needs_repair(&m.server) {
                    return Err(format!("Repair {} before planning a restart.", m.server.name));
                }
            }
        }
        let mut reservation = {
            let config = self.config();
            let mut live = self.live();
            if !plan.matches(&config.servers, &live, false) {
                return Err("Refresh the installation. Each running map needs verified RCON and a known world file, with no other work in progress.".into());
            }
            let mut runs = vec![];
            let group = Some(next_scan_token());
            for m in &plan.members {
                let entry = &mut live[m.index];
                entry.plugin_maintenance = true;
                if m.players.is_some() {
                    let (run, _, _) = stop::reserve_stop(m.index, &m.server, entry, &stop, After::Nothing, &cancel, group);
                    runs.push((run, &m.server));
                }
            }
            Reservation {
                engine: self,
                plan,
                cancel,
                runs,
                exits: 0,
            }
        };
        reservation.stop()?;
        same()?;
        if !plan.matches(&self.config().servers, &self.live(), true) {
            return Err(CHANGED.into());
        }
        reservation.check_stop_ownership()?;
        if let Some(release) = release {
            crate::plugin_feed::recheck_approval(release)?;
        }
        drop(_lock);
        let result = self.commit_held_plugin(first.index, &first.server, revision, action)?;
        if restart {
            for m in &plan.members {
                if m.players.is_some() {
                    if let Err(why) = reservation.restart(m) {
                        return Ok(Completed::CheckRestart(format!(
                            "{result} Restart verification stopped on {}. {why} Check any remaining stopped maps.",
                            m.server.name
                        )));
                    }
                }
            }
            return Ok(Completed::Applied(format!(
                "{result} All approved maps reached ready with verified plugin loads."
            )));
        }
        Ok(Completed::Applied(format!("{result} The affected maps remain stopped.")))
    }
}

pub(crate) enum Completed {
    Applied(String),
    CheckRestart(String),
}

#[cfg(test)]
mod tests {
    use super::*;
    fn sample() -> (crate::paths::TestDir, Arc<Engine>, PathBuf) {
        let root = crate::paths::TestDir::new("maintenance");
        let server = Server {
            folder: root.display().to_string(),
            endpoint: "first".into(),
            ..Default::default()
        };
        let win64 = server.win64();
        fs::create_dir_all(&win64).unwrap();
        let mut sibling = server.clone();
        sibling.endpoint = "second".into();
        sibling.name = "Second map".into();
        let other = Server {
            folder: root.join("apart").display().to_string(),
            endpoint: "other".into(),
            ..Default::default()
        };
        let engine = Engine::new(
            Config {
                servers: vec![server, sibling, other],
                no_save: true,
                ..Default::default()
            },
            false,
        );
        (root, engine, win64)
    }

    #[test]
    fn maintenance_excludes_other_installs_and_rejects_new_runs_or_unsafe_stops() {
        let (_dir, engine, root) = sample();
        let plan = engine.maintenance_plan(&root).unwrap();
        assert_eq!(plan.members.len(), 2);
        assert!(plan.matches(&engine.config().servers, &engine.live(), false));
        engine.live()[1].run_generation += 1;
        assert!(!plan.matches(&engine.config().servers, &engine.live(), false));
        engine.live()[1].state = State::Running;
        let next = engine.maintenance_plan(&root).unwrap();
        assert_eq!(next.running().collect::<Vec<_>>(), ["Second map: online count unknown"]);
        assert!(!next.matches(&engine.config().servers, &engine.live(), false));
        engine.live()[1].state = State::Updating;
        assert!(engine.maintenance_plan(&root).is_err());
    }

    #[test]
    fn cancelling_reservation_releases_every_peer_and_cannot_change_plugins() {
        let (_dir, engine, root) = sample();
        let plan = engine.maintenance_plan(&root).unwrap();
        for m in &plan.members {
            engine.live()[m.index].plugin_maintenance = true;
        }
        let signal = Arc::new(AtomicBool::new(true));
        let mut held = Reservation {
            engine: &engine,
            plan: &plan,
            cancel: signal,
            exits: 0,
            runs: vec![],
        };
        assert!(plan.matches(&engine.config().servers, &engine.live(), true));
        assert!(!engine.hold_if_stopped(1));
        assert_eq!(held.stop().unwrap_err(), CANCELLED);
        drop(held);
        assert!(engine.live().iter().all(Live::free_of_file_work));
        assert_eq!(fs::read_dir(root).unwrap().count(), 0);
    }
    #[test]
    fn a_replaced_stop_token_or_cancel_prevents_commit_and_restart() {
        let (_dir, engine, root) = sample();
        let mut plan = engine.maintenance_plan(&root).unwrap();
        plan.members[0].players = Some("Running".into());
        let signal = Arc::new(AtomicBool::new(false));
        for m in &plan.members {
            engine.live()[m.index].plugin_maintenance = true;
        }
        let held = Reservation {
            engine: &engine,
            plan: &plan,
            cancel: signal.clone(),
            runs: vec![],
            exits: 0,
        };
        let s = &plan.members[0].server;
        assert_eq!(held.check_stop_ownership().unwrap_err(), UNCONFIRMED);
        assert!(engine.reserve_start_with(0, s, Some(0), None, Some(&signal)).is_err());
        engine.live()[0].cancel = signal.clone();
        assert!(held.check_stop_ownership().is_ok());
        assert!(engine.reserve_start(0, s).is_err());
        signal.store(true, Ordering::Release);
        assert_eq!(held.check_stop_ownership().unwrap_err(), CANCELLED);
        assert!(engine.reserve_start_with(0, s, Some(0), None, Some(&signal)).is_err());
        assert_eq!(engine.live()[0].state, State::Stopped);
        drop(held);
        assert!(engine.live().iter().all(Live::free_of_file_work));
    }

    #[test]
    fn cancellation_never_resumes_a_map_already_sent_doexit() {
        let (_dir, engine, root) = sample();
        let plan = engine.maintenance_plan(&root).unwrap();
        let signal = Arc::new(AtomicBool::new(true));
        let server = &plan.members[0].server;
        let run = {
            let mut live = engine.live();
            let entry = &mut live[0];
            entry.plugin_maintenance = true;
            entry.process = Some(Process::open(std::process::id()).unwrap());
            entry.state = State::Stopping;
            entry.cancel = signal.clone();
            ActiveRun::capture(0, server, entry)
        };
        drop(Reservation {
            engine: &engine,
            plan: &plan,
            cancel: signal.clone(),
            runs: vec![(run, server)],
            exits: 1,
        });
        let mut live = engine.live();
        assert_eq!(live[0].state, State::Stopping);
        assert!(Arc::ptr_eq(&live[0].cancel, &signal));
        assert!(!live[0].plugin_maintenance);
        live[0].process = None;
    }

    #[test]
    fn an_unreadable_or_corrupt_package_never_reaches_the_countdown() {
        let (dir, engine, _) = sample();
        let path = dir.join("plugin.zip");
        let action = Action::Install {
            path: path.clone(),
            sha256: "a".repeat(64),
        };
        assert!(pin(&action).is_err());
        fs::write(path, b"interrupted").unwrap();
        assert!(pin(&action).is_err());
        assert!(engine.live().iter().all(|l| l.state == State::Stopped && !l.plugin_maintenance));
    }
}
