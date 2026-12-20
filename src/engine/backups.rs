//! Wipes, backups and the settings files waiting to be written.
use super::*;

impl Engine {
    /// Wipes in the background and reports the result in the console and log.
    pub fn wipe(self: &Arc<Self>, index: usize) {
        self.run_busy(index, "Backing up and wiping", move |engine| {
            if let Err(error) = engine.wipe_now(index) {
                engine.fail(Some(index), &format!("Server wipe: not done. {error}"));
                return Err(String::new());
            }
            engine.note(index, "Server wipe: done, a backup was kept");
            Ok("World wiped. A backup was kept.".to_string())
        });
    }

    /// Backs up everything, then deletes the world. If the backup fails, nothing is deleted.
    pub(super) fn wipe_now(&self, index: usize) -> Result<(), String> {
        self.wipe_checked(index, Local::now().date_naive(), |_, _| true, || Ok(()))
    }

    pub(crate) fn wipe_as(&self, index: usize, expected: &Server, pipe: bool) -> Result<(), String> {
        let access = if pipe {
            restore::RecoveryAccess::Pipe
        } else {
            restore::RecoveryAccess::Direct
        };
        self.wipe_with_access(index, expected, access)
    }

    pub(crate) fn wipe_with_access(&self, index: usize, expected: &Server, access: restore::RecoveryAccess) -> Result<(), String> {
        use restore::RecoveryAccess;
        if !Path::new(&expected.folder).is_absolute() {
            return Err("Choose an install folder before wiping the server.".into());
        }
        let check = || match access {
            RecoveryAccess::Direct => Ok(()),
            RecoveryAccess::Pipe => crate::ipc::write_access(self, expected, "wipe"),
            RecoveryAccess::Legacy => crate::ipc::legacy_wipe_access(self, expected),
        };
        check()?;
        if !self.hold_listed(&[(index, expected.endpoint.clone())]) {
            return Err("Stop the server and wait for its other work to finish before wiping.".into());
        }
        let _held = Sharing {
            engine: self,
            held: vec![index],
        };
        if self.server(index).is_none_or(|s| {
            s.folder != expected.folder || s.saves_dir() != expected.saves_dir() || s.backups_dir() != expected.backups_dir()
        }) {
            return Err(LIST_MOVED.into());
        }
        self.wipe_checked(
            index,
            Local::now().date_naive(),
            |server, _| access == RecoveryAccess::Direct || crate::ipc::controls(server),
            check,
        )?;
        self.note(index, "Server wipe: done, a backup was kept");
        Ok(())
    }

    /// As `wipe_now`, for the wipe date `today`. Whether done or only partly, it uses up a date that has
    /// come, so no restart wipes the new world for it. Deletes nothing unless `allowed`, asked in the
    /// hold that uses the date up.
    pub(super) fn wipe_checked(
        &self,
        index: usize,
        today: NaiveDate,
        allowed: impl Fn(&Server, &Live) -> bool,
        check: impl Fn() -> Result<(), String>,
    ) -> Result<(), String> {
        let server = self.server(index).ok_or("No such server")?;
        #[cfg(test)]
        tests::trip(&server.endpoint);
        if !self.has_folder(&server) || !server.safe_map_name() {
            return Err("This server's folder or map isn't set properly, so nothing was wiped".into());
        }
        if let Some(why) = self.saves_refusal(&server) {
            return Err(format!("Nothing was wiped. {why}"));
        }
        // Another server with this save folder would lose its world under it, or start on half of one.
        let held = Sharing {
            engine: self,
            held: self.hold_saves(index).map_err(|error| format!("Nothing was wiped. {error}"))?,
        };
        check()?;
        let saves = server.saves_dir();
        for peer in held.iter().filter_map(|i| self.server(*i)).filter(Server::safe_map) {
            let other = peer.saves_dir();
            if !same_folder(&other, &saves)
                && crate::paths::within(&other, &saves)
                    .map_err(|error| format!("Nothing was wiped. {}'s save folder could not be checked: {error}", peer.name))?
            {
                return Err(format!(
                    "Nothing was wiped. {} keeps a separate world inside this server's save folder",
                    peer.name
                ));
            }
        }
        // A listing that fails part way would hide files, so it must not pass for an empty folder.
        let listed = match fs::read_dir(&saves) {
            Ok(dir) => dir.map(|entry| entry.map(|e| e.path())).collect::<io::Result<Vec<PathBuf>>>(),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return self.use_up_wipe(index, &server.endpoint, today, allowed).map(drop);
            }
            Err(error) => Err(error),
        };
        let entries = listed.map_err(|e| format!("The saved files couldn't be listed, so nothing was wiped: {e}"))?;
        // Backups are kept; everything else goes, so everything else must be in a backup first.
        // With no backup folder chosen, the settings and player backups live in the saves folder too.
        let kept_in_saves = server.backups_dir() == saves;
        let is_backup_folder = |path: &PathBuf| {
            kept_in_saves
                && path.file_name().is_some_and(|n| {
                    [backup::SETTINGS_FOLDER, backup::PLAYER_FOLDER]
                        .iter()
                        .any(|f| n.eq_ignore_ascii_case(f))
                })
        };
        let doomed: Vec<&PathBuf> = entries
            .iter()
            .filter(|path| !is_backup_folder(path) && holds_wipeable(path))
            .collect();
        if doomed.is_empty() {
            return self.use_up_wipe(index, &server.endpoint, today, allowed).map(drop);
        }
        // A backup needs a world to hold, so player or tribe files alone can't be backed up.
        if !entries
            .iter()
            .any(|path| path.extension().is_some_and(|x| x.eq_ignore_ascii_case("ark")))
        {
            return Err("There are saved files but no world to back them up with, so nothing was wiped".into());
        }
        check()?;
        let Some(made) = self.backup_made(index, &server, true, true, true) else {
            return Err("The world couldn't be backed up first, so nothing was wiped. The console says why".into());
        };
        // Only what the backup verifiably holds is deleted; anything it didn't take stays.
        backup::verify_archived(&made.path, &saves, &made.archived)
            .map_err(|e| format!("The backup couldn't be checked, so nothing was wiped: {e}"))?;
        // Each file is checked against these again as it is deleted, on the handle that deletes it.
        let archived = backup::archived_sums(&made.path, &saves, &made.archived)
            .map_err(|e| format!("The backup couldn't be checked, so nothing was wiped: {e}"))?;
        #[cfg(test)]
        if let Some(change) = tests::AFTER_WIPE_BACKUP.get() {
            change(self);
        }
        // Saved ahead of the first file, so not even the app closing part way leaves it due.
        check()?;
        let used = self.use_up_wipe(index, &server.endpoint, today, allowed)?;
        // Listed now, as the backup removes the game's rolling copies once it holds them.
        let there: Vec<&PathBuf> = archived.keys().filter(|path| path.exists()).collect();
        let removed: io::Result<usize> = doomed.into_iter().map(|path| remove_archived(path, &archived)).sum();
        // With nothing gone it was no wipe, so the date stands.
        if let Some(used) = used.filter(|_| there.iter().all(|path| path.exists())) {
            self.put_wipe_date_back(index, &server.endpoint, used);
            self.save();
        }
        let kept = removed.map_err(|e| format!("It stopped part way, and the backup made first was kept: {e}"))?;
        if kept > 0 {
            self.note(index, format!("The wipe kept {kept} saved files or links that the backup doesn't hold, that changed since, or that couldn't be deleted"));
        }
        // A world that couldn't be deleted is still the world the server starts on, so this was no wipe.
        if saves.join(format!("{}.ark", server.map)).exists() {
            return Err(format!(
                "The world file couldn't be deleted, so the world wasn't wiped ({kept} files kept). The backup made first was kept"
            ));
        }
        Ok(())
    }

    pub fn backup_now(self: &Arc<Self>, index: usize, manual: bool) {
        if let Err(why) = self.backup_as(index, None, if manual { BackupKind::Manual } else { BackupKind::Timed }) {
            if manual {
                self.toast(why);
            }
        }
    }

    /// Reports a timed backup that failed or was skipped, once a day for each kind of failure until a backup
    /// works again, as one due every few minutes would otherwise be reported all day.
    fn backup_failed(&self, index: usize, kind: BackupFault, text: &str) {
        let now = Local::now();
        let told = self.live().get_mut(index).is_some_and(|entry| {
            entry.backups_failing.retain(|(_, at)| now - *at < chrono::TimeDelta::days(1));
            let told = entry.backups_failing.iter().any(|(told, _)| *told == kind);
            if !told {
                entry.backups_failing.push((kind, now));
            }
            told
        });
        if !told {
            self.fail(Some(index), text);
        } else if kind != BackupFault::Skipped {
            // One skipped is tried every minute, so it isn't said again at all.
            self.note(index, text);
        }
    }

    /// Why no backup was made, in the console and log, with its kind kept for `backup_failed`.
    fn backup_problem(&self, index: usize, kind: BackupFault, level: LogLevel, text: String) {
        if let Some(entry) = self.live().get_mut(index) {
            entry.backup_problem = kind;
        }
        self.note_as(level, index, text);
    }

    /// Starts a backup of the kind asked for, only on the server `expected` names, checked in the
    /// same hold as the backup is reserved. Says why when it didn't start.
    pub(crate) fn backup_as(self: &Arc<Self>, index: usize, expected: Option<&str>, kind: BackupKind) -> Result<Outcome, String> {
        self.backup_as_at(index, expected, kind, Local::now(), None)
    }

    pub(crate) fn backup_as_at(
        self: &Arc<Self>,
        index: usize,
        expected: Option<&str>,
        kind: BackupKind,
        requested: DateTime<Local>,
        done: Option<mpsc::Sender<bool>>,
    ) -> Result<Outcome, String> {
        self.refuse_on_client_copy()?;
        let manual = kind == BackupKind::Manual;
        let (server, run, run_generation) = {
            // Snapshot the destination while reserving the backup, before a folder move can start.
            let config = self.config();
            let Some(server) = config.servers.get(index) else {
                return Err("That server is gone".into());
            };
            if expected.is_some_and(|id| id != server.endpoint) {
                return Err(LIST_MOVED.into());
            }
            if !self.has_folder(server) {
                return Err(format!("Choose an install folder for {} first", server.name));
            }
            let mut live = self.live();
            let Some(entry) = live.get_mut(index) else {
                return Err("That server is gone".into());
            };
            match entry.state {
                State::Starting => return Err(format!("Wait until {} has started, then back it up", server.name)),
                State::Stopping => return Err(format!("Wait until {} has stopped, then back it up", server.name)),
                _ => {}
            }
            if !matches!(entry.state, State::Stopped | State::Running) || !entry.free_of_file_work() {
                return Err("A backup or another task is already running".into());
            }
            let started = recovery::active_data_profile(server, entry)?.unwrap_or_else(|| server.clone());
            entry.backing_up = true;
            if kind == BackupKind::Full {
                entry.last_full_backup = Some((requested, None));
            }
            let run = (entry.state == State::Running).then(|| {
                let mut run = ActiveRun::capture(index, server, entry);
                // Confirmation and archiving must follow the same captured layout.
                run.world = started.safe_map().then(|| started.saves_dir().join(format!("{}.ark", started.map)));
                run
            });
            (started, run, entry.run_generation)
        };
        if manual {
            let asked = run
                .as_ref()
                .is_some_and(|run| run.binds.rcon_enabled && !run.binds.guessed && run.password.is_some());
            self.toast(if asked {
                "Backup started. The game is asked to save first. Big worlds can take a few minutes."
            } else {
                "Backup started. Big worlds can take a few minutes."
            });
        }
        let engine = self.clone();
        thread::spawn(move || {
            // A panic counts as a failed backup, so `backing_up` is always cleared.
            let saved = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let _files = match Self::backup_file_claim(&server) {
                    Ok(files) => files,
                    // An invalid path needs a profile change before the timer can back it up.
                    #[cfg(target_os = "linux")]
                    Err(why) if kind == BackupKind::Timed && why.kind() == io::ErrorKind::InvalidInput => {
                        engine.backup_problem(
                            index,
                            BackupFault::Location,
                            LogLevel::Info,
                            format!("Could not reserve that backup: {why}"),
                        );
                        return Ok((false, None));
                    }
                    Err(why) => return Err(format!("Could not reserve that backup: {why}")),
                };
                if engine.live().get(index).is_none_or(|entry| entry.run_generation != run_generation) {
                    return Err("The server restarted before its backup began; no backup was made".to_string());
                }
                // A backup of a running server saves first, so it holds the world as it is now. The save gets
                // `waits().save_wait`, or `waits().save_journal_wait` once it is under way, and the backup is made all the same.
                let unasked = "the game couldn't be asked to save";
                let mut unsaved = run.as_ref().map(|_| unasked.to_string());
                if let Some(run) = run
                    .as_ref()
                    .filter(|run| run.binds.rcon_enabled && !run.binds.guessed && (!manual || run.password.is_some()))
                {
                    unsaved = None;
                    if let Err(waited) = engine.save_confirmed(run, waits().save_wait, false, &|entry| entry.state == State::Running) {
                        unsaved = Some(waited.map_or_else(
                            || unasked.to_string(),
                            |waited| format!("the world save was not confirmed ({waited} s)"),
                        ));
                        let why = waited.map_or_else(
                            || "The game couldn't be asked to save".to_string(),
                            |waited| format!("The world save was not confirmed ({waited} s)"),
                        );
                        engine.with_session(&run.key, |entry| {
                            if entry.state == State::Running && run.key.same_process(entry) {
                                entry.note_logged(&server.name, format!("{why}, so this backup holds the last save the server made"));
                            }
                        });
                    }
                }
                // Only the timer's backups make way for newer ones. A full backup takes every save
                // file whatever the backup settings pick.
                Ok((
                    engine
                        .backup_picked(index, &server, kind != BackupKind::Timed, kind == BackupKind::Full, false)
                        .is_some(),
                    unsaved,
                ))
            }))
            .unwrap_or(Ok((false, None)));
            let ok = saved.as_ref().is_ok_and(|(made, _)| *made);
            engine.backup_ended(index, &server, kind, requested, saved);
            if let Some(done) = done {
                let _ = done.send(ok);
            }
        });
        Ok(Outcome::Started)
    }

    /// Takes in how a backup `backup_as_at` started went: whether it was made, and what kept the game from saving
    /// first. Err: something was in its way.
    pub(super) fn backup_ended(
        &self,
        index: usize,
        server: &Server,
        kind: BackupKind,
        requested: DateTime<Local>,
        saved: Result<(bool, Option<String>), String>,
    ) {
        let manual = kind == BackupKind::Manual;
        if let Some(entry) = self.live().get_mut(index) {
            entry.backing_up = false;
            if kind == BackupKind::Full {
                entry.last_full_backup = Some((requested, Some((Local::now(), saved.as_ref().is_ok_and(|(saved, _)| *saved)))));
            }
        }
        // Err: something was in its way, which passes, so the timer only tries again soon.
        let (saved, unsaved) = match saved {
            Err(why) if kind == BackupKind::Timed => return self.timed_backup_missed(index, &server.endpoint, &why),
            Err(why) => {
                self.note(index, why);
                (false, None)
            }
            Ok(saved) => saved,
        };
        if let Some(why) = unsaved.filter(|_| manual && saved) {
            self.toast_only_with(
                crate::notices::Tone::Info,
                format!(
                    "Backup of {} finished, but {why}, so it holds the last save the server made",
                    server.name
                ),
            );
        } else if manual {
            self.toast(if saved {
                "Backup finished"
            } else {
                "The backup failed, see the console"
            });
        } else if kind == BackupKind::Timed && !saved {
            // Unattended, so a failure must reach someone: weeks could pass with no new backup.
            let (kind, note) = self
                .live()
                .get_mut(index)
                .map(|entry| {
                    (
                        std::mem::take(&mut entry.backup_problem),
                        std::mem::take(&mut entry.incomplete_note),
                    )
                })
                .unwrap_or_default();
            let more = if kind == BackupFault::Piling {
                format!(". {note}")
            } else {
                String::new()
            };
            self.backup_failed(index, kind, &format!("The timed backup failed, see the console{more}"));
        }
    }

    /// A due timed backup couldn't begin. Tried again soon, and reported once it has been missed for a while.
    pub(crate) fn timed_backup_missed(&self, index: usize, id: &str, why: &str) {
        if !self.names(index, id) {
            return;
        }
        let (first, overdue) = {
            let mut live = self.live();
            let Some(entry) = live.get_mut(index) else { return };
            let now = Instant::now();
            let first = entry.backup_warning_at.is_none();
            let warning_at = *entry.backup_warning_at.get_or_insert_with(|| now + BACKUP_MISSED);
            entry.next_backup = Some(now + BACKUP_RETRY);
            (first, now >= warning_at)
        };
        if overdue {
            self.backup_failed(index, BackupFault::Skipped, &format!("The timed backup was skipped: {why}"));
        } else if first {
            self.note(index, format!("The timed backup is tried again in a minute: {why}"));
        }
    }

    /// The running server's files aren't known, as when it was picked up with no readable command line,
    /// so the timer has nothing to back up.
    pub(crate) fn backup_place_unknown(&self, index: usize, id: &str, why: &str) {
        if self.names(index, id) && self.state_of(index) == Some(State::Running) {
            self.fail_once(
                id,
                BACKUP_PLACE,
                &format!("There are no timed backups until it restarts, nor settings or player backups or wild dino wipes: {why}"),
            );
        }
    }

    /// Leaves today's settings where a restore will find them, so it can be undone.
    #[cfg(test)]
    pub fn stage_settings(&self, index: usize) -> Result<(), String> {
        let server = self.server(index).ok_or("That server is gone")?;
        Self::stage_settings_server(&server)
    }

    pub(super) fn server_by_endpoint(&self, endpoint: &str) -> Option<Server> {
        if endpoint.is_empty() {
            return None;
        }
        self.config().servers.iter().find(|s| s.endpoint == endpoint).cloned()
    }

    pub(super) fn stage_settings_for(&self, endpoint: &str) -> Result<(), String> {
        let server = self.server_by_endpoint(endpoint).ok_or("That server is gone")?;
        Self::stage_settings_server(&server)
    }

    fn stage_settings_server(server: &Server) -> Result<(), String> {
        let text = server.settings_json().map_err(|e| e.to_string())?;
        std::fs::create_dir_all(server.saves_dir())
            .and_then(|()| crate::config::atomic_write(&backup::Targets::of(server).staged_settings(), text.as_bytes()))
            .map_err(|e| format!("Restore failed: {e}"))
    }

    /// Puts into effect the settings a restore, or its undo, staged.
    #[cfg(test)]
    pub fn apply_restored_settings(&self, index: usize) -> Result<(), String> {
        self.apply_restored_settings_by(ServerLookup::Index(index))
    }

    pub(super) fn apply_restored_settings_for(&self, endpoint: &str) -> Result<(), String> {
        self.apply_restored_settings_by(ServerLookup::Endpoint(endpoint))
    }

    fn apply_restored_settings_by(&self, lookup: ServerLookup<'_>) -> Result<(), String> {
        let turn = lock(&self.save_lock);
        let server = match lookup {
            #[cfg(test)]
            ServerLookup::Index(index) => match self.server(index) {
                Some(server) => server,
                None => return Ok(()),
            },
            ServerLookup::Endpoint(endpoint) => self.server_by_endpoint(endpoint).ok_or("That server is gone")?,
        };
        let file = backup::Targets::of(&server).staged_settings();
        let bytes = match crate::ini::read_local(&file) {
            Ok(text) => text,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(format!("The restored server settings couldn't be read: {error}")),
        };
        let saved: Server = serde_json::from_slice(&bytes).map_err(|_| "Those server settings can't be read".to_string())?;
        if !saved.safe_map_name()
            || (!saved.cluster_id.trim().is_empty() && !crate::launch::valid_cluster_id(saved.cluster_id.trim()))
            || saved.cluster_dir.contains(['\0', '\r', '\n', '"'])
            || saved.cluster_dir.split(['/', '\\']).any(|part| part == "..")
            || (!saved.active_event.trim().is_empty() && !crate::launch::valid_event_code(saved.active_event.trim()))
            || saved
                .events
                .iter()
                .any(|event| !event.is_mod && !event.code.trim().is_empty() && !crate::launch::valid_event_code(event.code.trim()))
            || saved
                .platforms
                .iter()
                .any(|platform| !crate::launch::valid_platform(platform.trim()))
            || saved.extra_args.contains(['\0', '\r', '\n'])
            || crate::launch::has_password_option(&saved.extra_args)
        {
            return Err("The restored map, cluster folder or launch options are unsafe. Check the backup.".into());
        }
        self.check_saving_enabled()
            .map_err(|error| format!("The restored server settings couldn't be saved: {error}"))?;
        let target = if !server.endpoint.is_empty() {
            ServerLookup::Endpoint(&server.endpoint)
        } else {
            lookup
        };
        let kept = {
            let mut config = self.config();
            let at = resolve_server_index(&config.servers, target).ok_or("That server is gone")?;
            let stored = &mut config.servers[at];
            let kept = (stored.next_wipe != saved.next_wipe).then(|| stored.next_wipe.clone().unwrap_or_else(|| "off".into()));
            *stored = stored.with_settings_of(saved);
            config.sync_shared();
            kept
        };
        // Kept staged until saved, so a failed save doesn't lose the restored settings at the next start.
        if let Err(error) = self.save_in_turn(&turn).and_then(crate::config::SaveOutcome::require_persisted) {
            let mut config = self.config();
            if let Some(at) = resolve_server_index(&config.servers, target) {
                config.servers[at] = server;
                config.sync_shared();
            }
            return Err(format!("The restored server settings couldn't be saved: {error}"));
        }
        let _ = std::fs::remove_file(&file);
        if let Some(kept) = kept {
            let at = resolve_server_index(&self.config().servers, target);
            if let Some(at) = at {
                self.note(
                    at,
                    format!("The restored settings had another date for the next wipe. It stays as it was: {kept}"),
                );
            }
        }
        Ok(())
    }

    /// Removes pending edits for the replaced files in memory, those of the other servers whose settings files
    /// these are too, and hands them back for Undo. The caller saves settings only once they are safe somewhere else.
    #[cfg(test)]
    pub fn take_waiting_for(&self, index: usize, files: &[&str]) -> crate::config::QueuedEdits {
        self.take_waiting_by(ServerLookup::Index(index), files)
    }

    pub(super) fn take_waiting_for_endpoint(&self, endpoint: &str, files: &[&str]) -> crate::config::QueuedEdits {
        self.take_waiting_by(ServerLookup::Endpoint(endpoint), files)
    }

    fn take_waiting_by(&self, lookup: ServerLookup<'_>, files: &[&str]) -> crate::config::QueuedEdits {
        let servers: Vec<(String, PathBuf)> = self
            .config()
            .servers
            .iter()
            .map(|s| {
                (
                    s.endpoint.clone(),
                    if s.folder.trim().is_empty() { PathBuf::new() } else { s.ini_dir() },
                )
            })
            .collect();
        let found = match lookup {
            #[cfg(test)]
            ServerLookup::Index(index) => servers.get(index).cloned().map(|(id, dir)| (index, id, dir)),
            ServerLookup::Endpoint(endpoint) => (!endpoint.is_empty())
                .then(|| {
                    servers
                        .iter()
                        .enumerate()
                        .find(|(_, (id, _))| id == endpoint)
                        .map(|(i, (id, dir))| (i, id.clone(), dir.clone()))
                })
                .flatten(),
        };
        let Some((target_index, endpoint, dir)) = found else {
            return Default::default();
        };
        // Compared once the settings are let go, as it can look at the disk.
        let sharing: Vec<String> = servers
            .into_iter()
            .enumerate()
            .filter(|(i, (id, other))| {
                let is_self = if endpoint.is_empty() { *i == target_index } else { *id == endpoint };
                !is_self && !other.as_os_str().is_empty() && same_folder(other, &dir)
            })
            .map(|(_, (id, _))| id)
            .collect();
        let mut config = self.config();
        let target = if !endpoint.is_empty() {
            ServerLookup::Endpoint(&endpoint)
        } else {
            #[cfg(test)]
            {
                ServerLookup::Index(target_index)
            }
            #[cfg(not(test))]
            {
                return Default::default();
            }
        };
        let Some(at) = resolve_server_index(&config.servers, target) else {
            return Default::default();
        };
        let mut taken = config.servers[at].take_queued(files);
        for (i, other) in config.servers.iter_mut().enumerate() {
            if i == at || !sharing.contains(&other.endpoint) {
                continue;
            }
            let edits = other.take_queued(files);
            if !edits.is_empty() {
                taken.profiles.insert(other.endpoint.clone(), edits);
            }
        }
        taken
    }

    /// Puts back edits taken by `take_waiting_for`, behind nothing newer than themselves. Ok only once the settings
    /// are saved with them, so a caller holding them in a note keeps the note until then. Settings that are held
    /// from saving, as after a recovery, count as not saved.
    #[cfg(test)]
    pub fn restore_waiting(&self, index: usize, edits: crate::config::QueuedEdits) -> io::Result<()> {
        self.restore_waiting_by(ServerLookup::Index(index), edits)
    }

    pub(super) fn restore_waiting_for(&self, endpoint: &str, edits: crate::config::QueuedEdits) -> io::Result<()> {
        self.restore_waiting_by(ServerLookup::Endpoint(endpoint), edits)
    }

    fn restore_waiting_by(&self, lookup: ServerLookup<'_>, edits: crate::config::QueuedEdits) -> io::Result<()> {
        self.put_waiting_by(lookup, edits)?;
        self.try_save()
    }

    pub(super) fn put_waiting_back(&self, endpoint: &str, edits: crate::config::QueuedEdits) -> io::Result<()> {
        self.put_waiting_by(ServerLookup::Endpoint(endpoint), edits)
    }

    fn put_waiting_by(&self, lookup: ServerLookup<'_>, mut edits: crate::config::QueuedEdits) -> io::Result<()> {
        let mut config = self.config();
        let mut profiles = std::mem::take(&mut edits.profiles);
        let at = resolve_server_index(&config.servers, lookup).ok_or_else(|| io::Error::other("that server is gone"))?;
        config.servers[at].put_queued_back(edits);
        // A server removed since has no next start to write its edits at.
        for other in &mut config.servers {
            if let Some(edits) = profiles.remove(&other.endpoint) {
                other.put_queued_back(edits);
            }
        }
        Ok(())
    }

    /// Keep pending edits *before* an INI replacement can touch any files. If there is no ZIP
    /// (no INIs existed), keep a restorable copy of app settings instead.
    pub(crate) fn keep_ini_queues(&self, indexes: &[usize], files: &[&str], safety: Option<&Path>) -> io::Result<()> {
        self.keep_queues(&self.ini_queues(indexes, files), safety)
    }

    /// What waits for `files` of the servers at `indexes`, as `keep_ini_queues` keeps it.
    pub(crate) fn ini_queues(&self, indexes: &[usize], files: &[&str]) -> crate::config::QueuedEdits {
        let config = self.config();
        let profiles = indexes
            .iter()
            .filter_map(|&i| {
                let mut server = config.servers.get(i)?.clone();
                let edits = server.take_queued(files);
                (!edits.is_empty()).then_some((server.endpoint, edits))
            })
            .collect();
        crate::config::QueuedEdits {
            profiles,
            ..Default::default()
        }
    }

    /// As `keep_ini_queues`, for `queues` found before.
    pub(crate) fn keep_queues(&self, queues: &crate::config::QueuedEdits, safety: Option<&Path>) -> io::Result<()> {
        if queues.is_empty() {
            return Ok(());
        }
        self.check_saving_enabled()?;
        if let Some(zip) = safety {
            queues.store(&backup::settings_queue_note(zip))
        } else {
            let turn = lock(&self.save_lock);
            self.save_in_turn(&turn)?.require_persisted()?;
            #[cfg(test)]
            if let Some(target) = lock(&self.test_settings_target).clone() {
                return crate::config::Config::keep_current_copy_at(&target);
            }
            crate::config::Config::keep_current_copy()
        }
    }

    /// Commit the queue changes for the held profiles together. Legacy notes belong to the
    /// selected profile; keyed notes cannot be replayed into a profile with another identity.
    pub(crate) fn commit_ini_queues(&self, indexes: &[usize], files: &[&str], earlier: crate::config::QueuedEdits) -> io::Result<()> {
        self.commit_ini_queues_with(indexes, files, earlier, |turn| self.save_in_turn(turn)?.require_persisted())
    }

    pub(super) fn commit_ini_queues_with(
        &self,
        indexes: &[usize],
        files: &[&str],
        earlier: crate::config::QueuedEdits,
        persist: impl FnOnce(&MutexGuard<'_, ()>) -> io::Result<()>,
    ) -> io::Result<()> {
        self.commit_queues_by(indexes, earlier, |_| Ok(()), |stored| drop(stored.take_queued(files)), persist)
    }

    /// As `commit_ini_queues` for a tool's edit of one profile's `file`: only the waiting edits it read from `seen`
    /// are replaced, so one the app queued for the next start meanwhile still applies over the edit. A whole file
    /// the app queued meanwhile, or anything waiting for `peers` on the same file, would undo the edit at the next
    /// start, so that refuses it.
    pub(crate) fn commit_ini_edit(
        &self,
        index: usize,
        file: &str,
        seen: &Server,
        peers: &[usize],
        queue: crate::config::QueuedEdits,
    ) -> io::Result<()> {
        self.commit_ini_edit_with(index, file, seen, peers, queue, |turn| self.save_in_turn(turn)?.require_persisted())
    }

    /// Asked before a tool's edit is written too, so one the commit would refuse changes nothing on disk.
    pub(crate) fn ini_edit_conflict(&self, index: usize, file: &str, seen: &Server, peers: &[usize]) -> io::Result<()> {
        edit_conflict(&self.config(), index, file, seen, peers)
    }

    pub(super) fn commit_ini_edit_with(
        &self,
        index: usize,
        file: &str,
        seen: &Server,
        peers: &[usize],
        queue: crate::config::QueuedEdits,
        persist: impl FnOnce(&MutexGuard<'_, ()>) -> io::Result<()>,
    ) -> io::Result<()> {
        self.commit_queues_by(
            &[index],
            queue,
            |config| edit_conflict(config, index, file, seen, peers),
            |stored| {
                stored.retain_pending_files(|p| p[0] != file || !seen.pending_files.contains(p));
                stored.retain_pending_ini(|p| p[0] != file || !seen.pending_ini.contains(p));
            },
            persist,
        )
    }

    /// Keep the queue available for retry if recording the completed write fails.
    pub(crate) fn acknowledge_ini_write(&self, index: usize, applied: &Server) -> io::Result<()> {
        self.commit_queues_by(
            &[index],
            Default::default(),
            |cfg| {
                if !cfg
                    .servers
                    .get(index)
                    .is_some_and(|s| s.endpoint == applied.endpoint && s.folder == applied.folder)
                {
                    return Err(io::Error::other(super::LIST_MOVED));
                }
                Ok(())
            },
            |s| {
                s.retain_pending_ini(|row| !applied.pending_ini.contains(row));
                s.acknowledge_files(applied);
            },
            |turn| self.save_in_turn(turn)?.require_persisted(),
        )?;
        crate::ini_guard::forget_receipts(applied);
        Ok(())
    }

    fn commit_queues_by(
        &self,
        indexes: &[usize],
        mut earlier: crate::config::QueuedEdits,
        check: impl FnOnce(&crate::config::Config) -> io::Result<()>,
        take: impl Fn(&mut Server),
        persist: impl FnOnce(&MutexGuard<'_, ()>) -> io::Result<()>,
    ) -> io::Result<()> {
        let restoring_note = !earlier.is_empty();
        let turn = lock(&self.save_lock);
        let mut config = self.config();
        check(&config)?;
        let before: Vec<_> = indexes
            .iter()
            .map(|&i| {
                let profile = config
                    .servers
                    .get(i)
                    .ok_or_else(|| io::Error::other("a profile sharing these settings is gone"))?;
                Ok((
                    i,
                    profile.endpoint.clone(),
                    profile.pending_files.clone(),
                    profile.pending_ini.clone(),
                    profile.foreign_pending.clone(),
                    profile.missing_secrets.clone(),
                    profile.ini_guards.clone(),
                ))
            })
            .collect::<io::Result<_>>()?;
        if earlier
            .profiles
            .keys()
            .any(|endpoint| !before.iter().any(|(_, id, ..)| id == endpoint))
        {
            return Err(io::Error::other(
                "the waiting changes belong to a profile that no longer shares these files; its note was kept",
            ));
        }
        for (at, (i, endpoint, ..)) in before.iter().enumerate() {
            let stored = &mut config.servers[*i];
            take(stored);
            let mut restored = earlier.profiles.remove(endpoint).unwrap_or_default();
            if at == 0 {
                // Old notes have top-level entries; new ones have no top-level edits.
                restored.extend(crate::config::QueuedEdits {
                    ini: std::mem::take(&mut earlier.ini),
                    files: std::mem::take(&mut earlier.files),
                    ini_guards: std::mem::take(&mut earlier.ini_guards),
                    foreign: std::mem::take(&mut earlier.foreign),
                    ..Default::default()
                });
            }
            stored.put_queued_back(restored);
        }
        if !restoring_note
            && before.iter().all(|(i, _, whole, entries, foreign, missing, guards)| {
                let server = &config.servers[*i];
                &server.ini_guards == guards
                    && &server.pending_files == whole
                    && &server.pending_ini == entries
                    && &server.foreign_pending == foreign
                    && &server.missing_secrets == missing
            })
        {
            return Ok(());
        }
        let after: Vec<_> = before
            .iter()
            .map(|(i, ..)| {
                let server = &config.servers[*i];
                (
                    server.pending_files.clone(),
                    server.pending_ini.clone(),
                    server.foreign_pending.clone(),
                    server.missing_secrets.clone(),
                    server.ini_guards.clone(),
                )
            })
            .collect();
        drop(config);
        if let Err(error) = persist(&turn) {
            // Only this change is undone, as the app may have queued more while it was being saved.
            let mut config = self.config();
            for ((i, endpoint, whole, entries, held, missing, guards), (files, ini, foreign, restored_missing, after_guards)) in
                before.into_iter().zip(after)
            {
                if let Some(stored) = config.servers.get_mut(i).filter(|s| s.endpoint == endpoint) {
                    stored.missing_secrets = without(&stored.missing_secrets, &without(&restored_missing, &missing));
                    if stored.ini_guards == after_guards
                        && stored.pending_files == files
                        && stored.pending_ini.starts_with(&ini)
                        && stored.foreign_pending == foreign
                    {
                        // Restore the original interleaving and keep any single edits appended during the save.
                        stored.ini_guards = guards;
                        stored.pending_files = whole;
                        stored.pending_ini.splice(..ini.len(), entries);
                        stored.foreign_pending = held;
                        continue;
                    }
                    let same_row = crate::config::ForeignWaiting::same_payload;
                    let added_foreign = without_by(&foreign, &held, same_row);
                    stored.foreign_pending = without_by(&stored.foreign_pending, &added_foreign, same_row);
                    let mut added_files = without(&files, &whole);
                    // A replacement can have byte-identical text but a new base and
                    // generation. Roll back that guard unless a newer edit owns it.
                    for name in crate::settings_file::FILES {
                        if stored.ini_guards.get(name) == after_guards.get(name)
                            && files.iter().any(|row| row[0] == name && whole.contains(row))
                        {
                            if let Some(previous) = guards.get(name) {
                                stored.ini_guards.insert(name.into(), previous.clone());
                            } else {
                                stored.ini_guards.remove(name);
                            }
                        }
                    }
                    let mut added_ini = without(&ini, &entries);
                    stored.retain_pending_files(|row| !remove_one(&mut added_files, |other| other == row));
                    stored.retain_pending_ini(|row| !remove_one(&mut added_ini, |other| other == row));
                    stored.put_queued_back(crate::config::QueuedEdits {
                        files: without(&whole, &files),
                        ini_guards: guards,
                        ini: without(&entries, &ini),
                        foreign: without_by(&held, &foreign, same_row),
                        ..Default::default()
                    });
                }
            }
            return Err(error);
        }
        Ok(())
    }

    /// Returns whether a good backup was made. `all_saves` also takes every world, player, tribe and
    /// profile file whatever the backup settings pick, but still leaves out the game's temporary,
    /// partial and dated copies, which a running server may hold locked.
    pub(crate) fn backup_blocking(&self, index: usize, server: &Server, manual: bool, all_saves: bool) -> bool {
        let profile = match self.backup_profile(index, &server.endpoint) {
            Ok(profile) => profile,
            Err(why) => {
                self.note(index, why);
                return false;
            }
        };
        self.backup_reserved_profile(index, &profile, manual, all_saves)
    }

    pub(crate) fn backup_reserved_profile(&self, index: usize, profile: &Server, manual: bool, all_saves: bool) -> bool {
        self.backup_made(index, profile, manual, all_saves, false).is_some()
    }

    /// A backup an update, rollback or wipe makes first is reported as a timed one is when the server has no
    /// place for it: their own words only reach the console.
    fn backup_place_failed<T>(&self, index: usize, server: &Server) -> Option<T> {
        let placed = self.live().get_mut(index).is_none_or(|entry| {
            entry.backup_problem != BackupFault::Location || {
                entry.backup_problem = BackupFault::default();
                false
            }
        });
        if !placed {
            self.backup_failed(index, BackupFault::Location, &Self::no_backup_place(server));
        }
        None
    }

    /// As `backup_blocking`, giving the good backup made. `everything` is the backup before a wipe,
    /// which takes every file of the saves and lists them.
    fn backup_made(&self, index: usize, server: &Server, manual: bool, all_saves: bool, everything: bool) -> Option<backup::Made> {
        let _files = Self::backup_file_claim(server)
            .map_err(|why| self.note(index, why.to_string()))
            .ok()?;
        self.backup_picked(index, server, manual, all_saves, everything)
            .or_else(|| self.backup_place_failed(index, server))
    }

    /// What is done about a server's incomplete backups after another, `made`, with nothing whole newer: those over its
    /// own number go, if it has one and the folder is its alone. Says so, or that many are kept.
    fn limit_incomplete(&self, index: usize, server: &Server, folder: &Path, made: &Path) -> Option<String> {
        let most = Some(server.max_backups as usize)
            .filter(|most| !server.tiered_backups && *most > 0 && self.shares_backups(index, server).is_none());
        match backup::limit_incomplete(folder, &server.map, most, made, &server.endpoint) {
            Err(error) => Some(format!("Could not prune incomplete backups: {error}")),
            Ok((gone, left, size)) if gone > 0 => Some(format!(
                "Deleted {gone} older incomplete backup{}, as the newest {left} ({}) are kept until a whole one is made",
                if gone == 1 { "" } else { "s" },
                process::format_bytes(size)
            )),
            Ok((_, left, size)) if left > INCOMPLETE_MANY => Some(format!(
                "{left} incomplete backups ({}) are kept until a whole one is made",
                process::format_bytes(size)
            )),
            Ok(_) => None,
        }
    }

    fn no_backup_place(server: &Server) -> String {
        if launch::alt_save_unusable(&server.extra_args) {
            format!("No backup was made. {UNKNOWN_SAVES}")
        } else {
            NO_BACKUP_PLACE.into()
        }
    }

    /// Makes the selected backup, taking all save files for a wipe.
    pub(super) fn backup_picked(
        &self,
        index: usize,
        server: &Server,
        manual: bool,
        all_saves: bool,
        everything: bool,
    ) -> Option<backup::Made> {
        if !server.safe_map() || !Path::new(&server.folder).is_absolute() {
            self.backup_problem(index, BackupFault::Location, LogLevel::Info, Self::no_backup_place(server));
            return None;
        }
        let saves = server.saves_dir();
        let folder = server.backups_dir();
        let dir = server.ini_dir();
        // The cluster the server is launched in, which its launch options can set: while it runs, the
        // one that run was started with, as an edit since only takes effect at the next start.
        let (cluster_id, cluster_base) = launch::cluster_place(server);
        let raw_cluster_id = server.cluster_id.trim();
        if server.include_cluster && !raw_cluster_id.is_empty() && !launch::valid_cluster_id(raw_cluster_id) {
            self.backup_problem(
                index,
                BackupFault::Location,
                LogLevel::Error,
                "No backup was made. The cluster ID contains invalid characters.".into(),
            );
            return None;
        }
        // A missing cluster folder makes the backup incomplete, in its name too (`backup::create_made`).
        // A cluster with no data yet only gets a line: the game makes its folder at the first upload.
        let cluster = if server.include_cluster && launch::valid_cluster_id(&cluster_id) {
            let clusters_root = cluster_base.join("clusters");
            let data = clusters_root.join(&cluster_id);
            if let Err(error) = crate::paths::ensure_inside(&data, &clusters_root)
                .and_then(|()| crate::paths::reject_reparse_beneath(&data, &clusters_root))
            {
                self.backup_problem(
                    index,
                    BackupFault::Location,
                    LogLevel::Error,
                    format!("No backup was made. The cluster folder is unsafe: {error}"),
                );
                return None;
            }
            Some((cluster_id.clone(), data))
        } else {
            None
        };
        if let Some((id, data)) = cluster.as_ref().filter(|(_, data)| cluster_base.is_dir() && !data.exists()) {
            self.note(
                index,
                format!(
                    "Cluster {id} has no data in {} yet, so there was none to back up. It appears once a player uploads to the cluster.",
                    data.display()
                ),
            );
        }
        // Keep the planned settings. An applied launch line is only for recovery
        // paths and is not a suitable value to replay as extra launch options.
        let setup = self
            .server(index)
            .filter(|s| s.endpoint == server.endpoint)
            .ok_or_else(|| "The server list changed".to_string())
            .and_then(|s| s.settings_json().map_err(|error| error.to_string()));
        if let Err(error) = &setup {
            self.note(index, format!("Server setup left out of backup. {error}"));
        }
        let what = backup::Contents {
            map: server.map.clone(),
            advanced: server.advanced_backups || all_saves,
            profiles: server.include_profiles || all_saves,
            cluster,
            settings: vec![
                ("Game.ini", dir.join("Game.ini")),
                ("GameUserSettings.ini", dir.join("GameUserSettings.ini")),
            ],
            mods: server.mods.clone(),
            save_games: Some(server.save_games_dir()),
            server: setup.ok(),
        };
        let good;
        // Only the game's dated copies written before this moment can be in the backup.
        let began = std::time::SystemTime::now();
        let message = match backup::create_made_owned(&saves, &folder, manual, &what, everything, &server.endpoint) {
            Ok(made) => {
                if !made.links.is_empty() {
                    let links = made
                        .links
                        .iter()
                        .take(5)
                        .map(|p| p.display().to_string())
                        .collect::<Vec<_>>()
                        .join(", ");
                    self.note(
                        index,
                        format!(
                            "The backup left out {} links or junctions, as backups never follow them: {links}",
                            made.links.len()
                        ),
                    );
                }
                if !made.failed.is_empty() {
                    self.history.mark(&server.endpoint, crate::history::Kind::BackupIncomplete);
                    // An incomplete backup mustn't push out older ones, whole or not.
                    self.backup_problem(
                        index,
                        BackupFault::Incomplete,
                        LogLevel::Warning,
                        format!("Couldn't back up {}", made.failed.join(", ")),
                    );
                    if let Some(said) = (!manual)
                        .then(|| self.limit_incomplete(index, server, &folder, &made.path))
                        .flatten()
                    {
                        if let Some(entry) = self.live().get_mut(index) {
                            entry.incomplete_note.clone_from(&said);
                        }
                        self.backup_problem(index, BackupFault::Piling, LogLevel::Warning, said);
                    }
                    return None;
                }
                let path = made.path.clone();
                self.history.mark(&server.endpoint, crate::history::Kind::Backup);
                #[cfg(feature = "desktop")]
                if !everything {
                    self.offsite.after_world(server, &path);
                }
                good = Some(made);
                // Never prune a folder another server's backups share, as its archives would go too.
                let shared = self.shares_backups(index, server);
                let pruned = if let Some(other) = shared {
                    self.note(index, format!("Old backups in {} were not pruned, as {other} keeps its backups there too, or that couldn't be ruled out. Give each server its own backup folder.", folder.display()));
                    Ok(0)
                } else {
                    let limit = if server.tiered_backups {
                        let policy = backup::Retention {
                            keep_all_hours: server.keep_all_hours,
                            per_day_days: server.per_day_days,
                            per_day: server.per_day,
                            daily_days: server.daily_days,
                        };
                        backup::Limit::Tiers(policy, server.backup_period())
                    } else {
                        backup::Limit::Newest(server.max_backups as usize)
                    };
                    match backup::prune_incomplete(&folder, &server.map, &limit, &path, &server.endpoint) {
                        Ok(0) => {}
                        Ok(gone) => self.note(
                            index,
                            format!("Deleted {gone} older incomplete backups, as the backup limits say and this one is whole"),
                        ),
                        Err(error) => self.note(index, format!("Could not prune incomplete backups: {error}")),
                    }
                    backup::prune_complete(&folder, &server.map, &limit, &path, Some(&server.endpoint), |warning| {
                        self.note(index, warning);
                    })
                };
                if let Err(error) = pruned {
                    self.note(index, format!("Could not prune backups: {error}"));
                }
                let removed = backup::remove_rolling_copies(&saves, &path, began);
                if removed > 0 {
                    self.note(
                        index,
                        format!("Removed {removed} of the game's dated world copies, as the backup holds the world"),
                    );
                }
                // Any good backup, manual too, starts the timed backup's interval over, unless the
                // map or backup folder changed meanwhile and the schedule now follows another.
                if let Some(entry) = self.live().get_mut(index) {
                    entry.backups_failing.clear();
                    entry.backup_warning_at = None;
                    if entry
                        .backup_target
                        .as_ref()
                        .is_some_and(|(map, at)| *map == server.map && *at == folder)
                    {
                        entry.newest_backup = Some(Some(Local::now()));
                        entry.next_backup = Some(Instant::now() + Duration::from_secs(u64::from(server.backup_period()) * 60));
                    }
                }
                format!("Backup saved: {}", path.display())
            }
            Err(error) => {
                self.backup_problem(
                    index,
                    BackupFault::Failed(error.kind()),
                    LogLevel::Error,
                    format!("Backup failed: {error}"),
                );
                return None;
            }
        };
        self.note(index, message);
        good
    }
}

/// Why a tool's edit of `file`, read from `seen`, would be undone at the next start: a whole file the app queued for
/// the profile since, or anything waiting for `peers` on the same file.
fn edit_conflict(config: &crate::config::Config, index: usize, file: &str, seen: &Server, peers: &[usize]) -> io::Result<()> {
    if config.servers.get(index).is_some_and(|s| {
        s.ini_guards.get(file) != seen.ini_guards.get(file)
            || s.pending_files.iter().any(|p| p[0] == file && !seen.pending_files.contains(p))
    }) {
        return Err(io::Error::other(crate::settings_file::PENDING_MEANWHILE));
    }
    if peers
        .iter()
        .any(|&i| config.servers.get(i).is_some_and(|s| crate::settings_file::waiting_for(s, file)))
    {
        return Err(io::Error::other(crate::settings_file::PENDING_ELSEWHERE));
    }
    Ok(())
}

/// `from` less one of each entry in `less`.
fn without<T: PartialEq + Clone>(from: &[T], less: &[T]) -> Vec<T> {
    without_by(from, less, T::eq)
}

fn without_by<T: Clone>(from: &[T], less: &[T], same: impl Fn(&T, &T) -> bool) -> Vec<T> {
    let mut left = less.to_vec();
    from.iter()
        .filter(|entry| !remove_one(&mut left, |other| same(other, entry)))
        .cloned()
        .collect()
}

fn remove_one<T>(rows: &mut Vec<T>, matches: impl FnMut(&T) -> bool) -> bool {
    rows.iter().position(matches).map(|at| rows.remove(at)).is_some()
}

#[derive(Clone, Copy)]
enum ServerLookup<'a> {
    #[cfg(test)]
    Index(usize),
    Endpoint(&'a str),
}

fn resolve_server_index(servers: &[Server], lookup: ServerLookup<'_>) -> Option<usize> {
    match lookup {
        #[cfg(test)]
        ServerLookup::Index(index) => (index < servers.len()).then_some(index),
        ServerLookup::Endpoint(endpoint) => (!endpoint.is_empty())
            .then(|| servers.iter().position(|s| s.endpoint == endpoint))
            .flatten(),
    }
}
