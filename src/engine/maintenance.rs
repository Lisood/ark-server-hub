//! Graceful-only, local maintenance. There is deliberately no escalation to a forced stop.
use super::*;
use crate::plugins::{self, Action};

const CHANGED: &str = "The servers that use this folder changed. Check the list and try again.";
const CANCELLED: &str = "Cancelled. No plugin was changed. Check in Overview that each server is running.";
const KEPT: &str = "Cancelled. No plugin was changed and the Hub did not stop any server.";
const UNCONFIRMED: &str =
    "The Hub could not confirm that the servers stopped cleanly, so no plugin was changed. Check each server in Overview.";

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
fn pin(action: &Action) -> Result<Vec<(fs::File, plugins::Package)>, String> {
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
        let package = plugins::inspect_zip(path)?;
        if package.sha256 != digest {
            return Err("The package changed after review. Select it again.".into());
        }
        files.push((file, package));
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
                "The plugin change ended without stopping this server.",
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
            // Nothing was told to close yet, so every server carries on.
            Err(if self.exits == 0 { KEPT } else { CANCELLED }.into())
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
        let deadline = Instant::now() + waits().plugin_countdown;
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
                return Err(KEPT.into());
            }
        }
        for (run, _) in &self.runs {
            self.check()?;
            engine
                .save_confirmed(run, waits().save_wait, true, &allowed)
                .map_err(|_| UNCONFIRMED)?;
        }
        for (run, _) in &self.runs {
            engine.mark_restart(&run.key, After::Restart);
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
            return Err("Starting servers again was cancelled.".into());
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
                    return Err(
                        "It is running, but its log does not show that every plugin loaded. Check Console and the ArkAPI log.".into(),
                    );
                }
            }
            if !matches!(state, State::Starting | State::Running)
                || engine.session_ending()
                || self.cancel.load(Ordering::Relaxed)
                || Instant::now() >= until
            {
                return Err(
                    "The Hub could not confirm that it is running with its plugins. Check Overview, Console and the ArkAPI log.".into(),
                );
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
        let (pins, packages): (Vec<_>, Vec<_>) = pin(action).map_err(before_stop)?.into_iter().unzip();
        let _lock = plugins::lock(&root).map_err(before_stop)?;
        let inv = plugins::inventory(&root).map_err(before_stop)?;
        if !plugins::current(&inv.revision, revision) || plugins::pending_recovery(&root).map_err(before_stop)?.is_some() {
            return Err(before_stop("The installation changed or needs repair.".into()));
        }
        plugins::check_before_stop(&root, &first.server.api_version, &inv, action, &packages).map_err(before_stop)?;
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
                return Err("The Hub can't stop these servers for you right now. Each one needs a working console connection and no other work under way. Try again soon, or stop them yourself first.".into());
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
        let approved = release.map_or(Ok(()), crate::plugin_feed::recheck_approval);
        drop(_lock);
        // The reviewed revision can run out during the countdown. This one matched it just before.
        let committed = approved.and_then(|()| self.commit_held_plugin(first.index, &first.server, &inv.revision, action));
        drop(pins);
        // A refused change must not leave servers down when the owner asked for them back.
        Ok(finish_change(&root, &inv.revision, committed, || {
            if !restart {
                return Ok(false);
            }
            plan.members
                .iter()
                .filter(|m| m.players.is_some())
                .try_for_each(|m| reservation.restart(m).map_err(|why| format!("{}: {why}", m.server.name)))
                .map(|()| true)
        }))
    }
}

fn before_stop(reason: String) -> String {
    format!("{} No server was stopped.", reason.trim_end())
}

pub(crate) fn cancelled(message: &str) -> bool {
    matches!(message, KEPT | CANCELLED)
}

fn finish_change(
    root: &Path,
    revision: &str,
    committed: Result<String, String>,
    restart: impl FnOnce() -> Result<bool, String>,
) -> Completed {
    // Even a map with Load plugins off would prevent recovery while it runs.
    if !matches!(plugins::pending_recovery(root), Ok(None)) {
        let stopped = "Keep the servers stopped. Choose Finish the change.";
        let instructions = |message: &str| format!("{} {stopped}", message.trim_end_matches(" Keep the servers stopped."));
        return match committed {
            Ok(done) => Completed::CheckRestart(instructions(&done)),
            Err(error) => Completed::Refused(format!("The change may be half done. {}", instructions(&error))),
        };
    }
    let changed = committed.is_err() && !plugins::inventory(root).is_ok_and(|inv| plugins::current(&inv.revision, revision));
    let restarted = restart();
    let back = matches!(restarted, Ok(true));
    let mut outcome = completed(committed, restarted);
    if let (true, Completed::Refused(message)) = (changed && back, &mut outcome) {
        message.push_str(" The servers are running the plugin files as they are now. Check the list.");
    }
    outcome
}

/// What the owner reads once the servers have stopped. `restarted` says whether they are up again, or which one is not.
fn completed(committed: Result<String, String>, restarted: Result<bool, String>) -> Completed {
    let sentence = |text: &str| format!("{}.", text.trim_end_matches('.'));
    let servers = match &restarted {
        Ok(true) => "The servers that were running are back up.".to_owned(),
        Ok(false) => "The servers are stopped.".to_owned(),
        Err(why) => format!("Check your servers. {why}"),
    };
    match committed {
        Ok(done) if restarted.is_ok() => Completed::Applied(format!("{} {servers}", sentence(&done))),
        Ok(done) => Completed::CheckRestart(format!("{} {servers}", sentence(&done))),
        Err(error) => Completed::Refused(format!("The change was not made. {} {servers}", sentence(&error))),
    }
}

pub(crate) enum Completed {
    Applied(String),
    CheckRestart(String),
    Refused(String),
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
    fn reg_1222_a1_restart_after_drift_warns_about_current_files() {
        let (_dir, _engine, root) = sample();
        let outcome = finish_change(&root, "1:before", Err("Plugin files changed.".into()), || Ok(true));
        let message = match outcome {
            Completed::Refused(message) => message,
            _ => panic!("expected a refusal"),
        };
        assert!(message.contains("not made") && message.contains("back up"));
        assert!(message.contains("as they are now") && message.contains("Check the list"));
    }

    #[test]
    fn reg_1222_a4_pending_or_unreadable_journal_blocks_restart() {
        let (_dir, _engine, root) = sample();
        let store = root.join(".hub-plugins");
        fs::create_dir_all(&store).unwrap();
        let journal = store.join("intent.json");
        fs::write(&journal, b"pending").unwrap();
        for result in [Ok("Saved Shop".into()), Err("Undo failed.".into())] {
            let made = result.is_ok();
            let outcome = finish_change(&root, "", result, || panic!("must stay stopped"));
            let message = match outcome {
                Completed::CheckRestart(message) if made => message,
                Completed::Refused(message) if !made => message,
                _ => panic!("wrong outcome"),
            };
            assert!(message.contains("Finish the change") && !message.contains("not made"));
            assert_eq!(message.matches("stopped").count(), 1);
            assert!(!message.contains("Open Plugins"));
            assert_eq!(message.contains("half done"), !made);
        }
        fs::remove_file(&journal).unwrap();
        fs::create_dir(&journal).unwrap();
        finish_change(&root, "", Err("Unreadable.".into()), || panic!("must stay stopped"));
    }

    #[test]
    fn reg_1222_a3_refusal_is_distinct_from_a_restart_problem() {
        let refused = completed(Err("Settings changed.".into()), Ok(false));
        assert!(matches!(refused, Completed::Refused(_)));
    }

    #[test]
    fn a_finished_stop_says_what_changed_and_what_is_running() {
        let text = |result| match result {
            Completed::Applied(text) => (true, text),
            Completed::CheckRestart(text) | Completed::Refused(text) => (false, text),
        };
        let done = || Ok("Turned off Shop".to_owned());
        let back = "The servers that were running are back up.";
        assert_eq!(text(completed(done(), Ok(true))), (true, format!("Turned off Shop. {back}")));
        assert_eq!(
            text(completed(done(), Ok(false))),
            (true, "Turned off Shop. The servers are stopped.".into())
        );
        assert!(!text(completed(done(), Err("Island: It did not start.".into()))).0);
        let refused = text(completed(Err("Something changed.".into()), Ok(true)));
        assert_eq!(refused, (false, format!("The change was not made. Something changed. {back}")));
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
        assert_eq!(held.stop().unwrap_err(), KEPT);
        held.exits = 1;
        assert_eq!(held.check().unwrap_err(), CANCELLED);
        drop(held);
        assert!(engine.live().iter().all(Live::free_of_file_work));
        assert_eq!(fs::read_dir(root).unwrap().count(), 0);
    }
    #[cfg(windows)]
    #[test]
    fn a_plugin_change_marks_the_servers_it_is_about_to_stop() {
        let marked = Arc::new(AtomicBool::new(false));
        let engine: Arc<std::sync::OnceLock<Arc<Engine>>> = Arc::default();
        let (known, seen) = (engine.clone(), marked.clone());
        let at_exit = move || {
            let marks = &known.get().unwrap().config().down_marks;
            seen.store(marks.get("plugin-mark").is_some_and(|mark| mark.planned), Ordering::Release);
        };
        let world = std::env::temp_dir().join(crate::config::new_id());
        let (addr, heard) = super::super::tests::console_with(world.clone(), 0, at_exit);
        let (root, server, hub, mut run, mut child) = super::super::tests::empty_run("plugin-mark", addr.port());
        run.world = Some(world.clone());
        let _ = engine.set(hub.clone());
        fs::create_dir_all(server.win64()).unwrap();
        hub.live()[0].state = State::Running;
        let plan = hub.maintenance_plan(&server.win64()).unwrap();
        let cancel = {
            let mut live = hub.live();
            live[0].state = State::Stopping;
            live[0].plugin_maintenance = true;
            live[0].in_countdown = true;
            live[0].cancel.clone()
        };
        let mut held = Reservation {
            engine: &hub,
            plan: &plan,
            cancel: cancel.clone(),
            runs: vec![(run, &server)],
            exits: 0,
        };
        thread::scope(|scope| {
            let stopping = scope.spawn(|| held.stop());
            let asked = || lock(&heard).iter().any(|line| line == "DoExit");
            let until = Instant::now() + Duration::from_secs(60);
            while !asked() && !stopping.is_finished() && Instant::now() < until {
                thread::sleep(Duration::from_millis(50));
            }
            thread::sleep(Duration::from_millis(500));
            cancel.store(true, Ordering::Release);
            let stopped = stopping.join().unwrap();
            let log = hub.live()[0].log.clone();
            assert!(asked(), "{stopped:?} {log:?}");
        });
        assert!(marked.load(Ordering::Acquire));
        drop(held);
        let _ = child.kill();
        let _ = child.wait();
        let _ = fs::remove_dir_all(root);
        let _ = fs::remove_file(world);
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
        assert_eq!(held.check_stop_ownership().unwrap_err(), KEPT);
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
