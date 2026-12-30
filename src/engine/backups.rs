//! Wipes, backups and the settings files waiting to be written.
use super::*;

/// What a wipe started for another PC does once it has been answered, by the server's folder.
#[cfg(test)]
pub(crate) type StartedWipe = (String, Box<dyn FnOnce() + Send>);
#[cfg(test)]
pub(crate) static STARTED_WIPES: Mutex<Vec<StartedWipe>> = Mutex::new(Vec::new());

/// What is remembered of the saves of one run.
#[derive(Default)]
pub(crate) struct RunSaves {
    /// The world file's time at the last save seen confirmed. None while such times don't match this PC's clock.
    confirmed: Option<SystemTime>,
    /// When a backup that had to ask for its save last moved the next one.
    moved: Option<Instant>,
}

impl RunSaves {
    pub(super) fn confirm(&mut self, saved: SystemTime, now: SystemTime) {
        let apart = now.duration_since(saved).unwrap_or_else(|ahead| ahead.duration());
        self.confirmed = (apart <= Duration::from_secs(10)).then_some(saved);
    }

    /// How long after `now` the next timed backup comes, if it can follow the game's own saves. Without a fresh save that
    /// may make this interval shorter, so only once in ten.
    fn next_wait(&mut self, own: &OwnSave, now: Instant, period: Duration) -> Option<Duration> {
        let rested = self.moved.is_none_or(|at| now.duration_since(at) >= period * 10);
        if self.confirmed.is_none() || !own.fresh() && !rested {
            return None;
        }
        let age = own.age + now.duration_since(own.seen);
        let took = now.duration_since(own.began);
        let wait = own_save_wait(age, took, period, own.every?)?;
        if own.fresh() {
            // Keeps the rhythm and makes up for a late start, but saves of somebody else's can't bring backups ever closer.
            return Some(wait.max((period - took).saturating_sub(Duration::from_secs(10))));
        }
        self.moved = Some(now);
        Some(wait)
    }
}

/// A save the game made by itself, `age` old when it was `seen` by the timed backup that `began` then.
pub(super) struct OwnSave {
    age: Duration,
    seen: Instant,
    began: Instant,
    run: u64,
    /// What the run was started with, which can say how often it saves.
    line: String,
    /// How often it saves, once looked up.
    every: Option<Duration>,
}

impl OwnSave {
    /// Whether it is new enough to back up without asking for another.
    fn fresh(&self) -> bool {
        self.age < Duration::from_secs(90)
    }
}

/// How old a save of the game's own is. None when it is no newer than the last one confirmed, or is still to come.
fn own_age(saved: SystemTime, confirmed: SystemTime, now: SystemTime) -> Option<Duration> {
    now.duration_since(saved).ok().filter(|_| saved > confirmed)
}

/// How long until just after the last save the game makes within `period`, when it made one `age` ago and makes one
/// `every` so often. None when the two don't fit, or the backup `took` so long that the server needs the rest.
fn own_save_wait(age: Duration, took: Duration, period: Duration, every: Duration) -> Option<Duration> {
    let (age, span, every) = (age.as_nanos(), period.as_nanos(), every.as_nanos());
    if every == 0 || span % every != 0 || took > period * 3 / 4 {
        return None;
    }
    let next = (age + span) / every * every + Duration::from_secs(30).as_nanos();
    u64::try_from(next - age).ok().map(Duration::from_nanos)
}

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
        self.wipe_checked(index, Local::now().date_naive(), |_, _| true, || Ok(()), || ())
    }

    pub(crate) fn wipe_as(&self, index: usize, expected: &Server, pipe: bool) -> Result<(), String> {
        let access = if pipe {
            restore::RecoveryAccess::Pipe
        } else {
            restore::RecoveryAccess::Direct
        };
        self.wipe_with_access(index, expected, access, || ())
    }

    /// Wipes on a thread of its own. Returns once only the backup and the deletions are left, or with the refusal if there
    /// was one. How the wipe ended is sent on `done`, after the server is given back.
    pub(crate) fn start_wipe(
        self: &Arc<Self>,
        index: usize,
        expected: Server,
        access: restore::RecoveryAccess,
        done: mpsc::Sender<Result<(), String>>,
    ) -> Result<(), String> {
        let (answer, answered) = mpsc::channel();
        let engine = self.clone();
        thread::Builder::new()
            .name("wipe".into())
            .spawn(move || {
                let begun = std::cell::Cell::new(false);
                let begins = || {
                    begun.set(true);
                    let _ = answer.send(Ok(()));
                    #[cfg(test)]
                    {
                        let held = {
                            let mut started = lock(&STARTED_WIPES);
                            let at = started.iter().position(|(folder, _)| *folder == expected.folder);
                            at.map(|at| started.swap_remove(at).1)
                        };
                        held.into_iter().for_each(|held| held());
                    }
                };
                let wipe = || engine.wipe_with_access(index, &expected, access, begins);
                let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(wipe))
                    .unwrap_or_else(|_| Err("The wipe stopped unexpectedly. Check the server's save folder and its backups".into()));
                // Whoever asked has their answer already, so this PC is told as well.
                if let (Err(why), true) = (&outcome, begun.get()) {
                    engine.fail(Some(index), &format!("Server wipe: not done. {why}"));
                }
                let _ = answer.send(outcome.clone());
                let _ = done.send(outcome);
            })
            .map_err(|error| format!("Could not start the wipe: {error}"))?;
        answered.recv().unwrap_or_else(|_| Err("The wipe stopped unexpectedly".into()))
    }

    /// `begins` is told once nothing is left that is quick to check and can refuse the wipe.
    pub(crate) fn wipe_with_access(
        &self,
        index: usize,
        expected: &Server,
        access: restore::RecoveryAccess,
        begins: impl FnOnce(),
    ) -> Result<(), String> {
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
            begins,
        )
        // Whoever asked for this one can be at another PC.
        .map_err(|why| why.replace("The server's console says", "The server's console on the PC it runs on says"))?;
        self.note(index, "Server wipe: done, a backup was kept");
        Ok(())
    }

    /// As `wipe_now`, for the wipe date `today`. Whether done or only partly, it uses up a date that has
    /// come, so no restart wipes the new world for it. Deletes nothing unless `allowed`, asked in the
    /// hold that uses the date up. Calls `begins` as the backup, which can take minutes, is about to be made.
    pub(super) fn wipe_checked(
        &self,
        index: usize,
        today: NaiveDate,
        allowed: impl Fn(&Server, &Live) -> bool,
        check: impl Fn() -> Result<(), String>,
        begins: impl FnOnce(),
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
                self.use_up_wipe(index, &server.endpoint, today, allowed)?;
                self.accept_world(&server);
                return Ok(());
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
            self.use_up_wipe(index, &server.endpoint, today, allowed)?;
            self.accept_world(&server);
            return Ok(());
        }
        // A backup needs a world to hold, so player or tribe files alone can't be backed up.
        if !entries
            .iter()
            .any(|path| path.extension().is_some_and(|x| x.eq_ignore_ascii_case("ark")))
        {
            return Err("There are saved files but no world to back them up with, so nothing was wiped. Start the server once so it makes a world, then wipe again".into());
        }
        check()?;
        begins();
        let Some(made) = self.backup_made(index, &server, true, true, true, false) else {
            return Err("The world couldn't be backed up first, so nothing was wiped. The server's console says why".into());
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
        let world = saves.join(format!("{}.ark", server.map));
        // Even when it stopped part way, a world that is gone was meant to go.
        if !world.exists() {
            self.accept_world(&server);
        }
        let kept = removed.map_err(|e| format!("It stopped part way, and the backup made first was kept: {e}"))?;
        if kept > 0 {
            self.note(index, format!("The wipe kept {kept} saved files or links that the backup doesn't hold, that changed since, or that couldn't be deleted"));
        }
        // A world that couldn't be deleted is still the world the server starts on, so this was no wipe.
        if world.exists() {
            return Err(format!(
                "The world file couldn't be deleted, so the world wasn't wiped ({kept} files kept). The backup made first was kept"
            ));
        }
        Ok(())
    }

    /// The world `server` has now is the one its owner wants, as after a wipe, a restore or their say so, so its size is no
    /// sign of a loss and the normal backup limits work again. Nothing is deleted before the next backup.
    pub(crate) fn accept_world(&self, server: &Server) {
        self.settle_world(server, None);
    }

    /// As `accept_world`, but for the loss its owner was `told` of only while that one still stands. Says whether it did.
    fn settle_world(&self, server: &Server, told: Option<&backup::Shrank>) -> bool {
        let servers = self.config().servers.clone();
        let saves = server.saves_dir();
        let at = Local::now().timestamp();
        // Another profile on the same save folder has the same world.
        let others = servers
            .iter()
            .filter(|other| other.endpoint != server.endpoint && same_folder(&other.saves_dir(), &saves));
        let marks: Vec<(&str, String, crate::config::WorldMark)> = std::iter::once(server)
            .chain(others)
            .map(|server| {
                let size = fs::metadata(saves.join(format!("{}.ark", server.map))).map_or(0, |meta| meta.len());
                // A world lost again since is not the one the owner answered for, so the next backup still tells of it.
                let size = size.max(told.map_or(0, |told| told.now));
                (server.endpoint.as_str(), world_key(server), crate::config::WorldMark { at, size })
            })
            .collect();
        {
            let mut config = self.config();
            let config = &mut *config;
            let mut live = self.live();
            let stands = |told: &backup::Shrank| {
                let mut entries = config.servers.iter().zip(live.iter());
                entries.any(|(there, entry)| {
                    there.endpoint == server.endpoint && entry.shrank.as_ref().is_some_and(|shrank| shrank.same_loss(told))
                })
            };
            if told.is_some_and(|told| !stands(told)) {
                return false;
            }
            config.world_marks.retain(|key, _| known_world(&config.servers, key));
            for (_, key, mark) in &marks {
                config.world_marks.insert(key.clone(), *mark);
                config.lost_worlds.remove(key);
            }
            for (server, entry) in config.servers.iter().zip(live.iter_mut()) {
                if marks.iter().any(|(endpoint, ..)| *endpoint == server.endpoint) {
                    entry.shrank = None;
                }
            }
        }
        self.save();
        for (endpoint, ..) in marks {
            self.worked(endpoint, WORLD_SHRANK);
        }
        true
    }

    /// The loss its owner is still asked about.
    pub(crate) fn world_lost(&self, endpoint: &str) -> Option<backup::Shrank> {
        let config = self.config();
        let place = config.servers.iter().position(|server| server.endpoint == endpoint)?;
        let live = self.live();
        live.get(place)?.shrank.clone().filter(|shrank| !shrank.trimmed)
    }

    /// The owner's own answer to the notice of the loss `told`. Reads the disk.
    pub(crate) fn keep_world_told(&self, endpoint: &str, told: &backup::Shrank) -> Result<(), String> {
        let server = self.server_by_endpoint(endpoint).ok_or(LIST_MOVED)?;
        if self.settle_world(&server, Some(told)) {
            Ok(())
        } else {
            Err(format!(
                "Nothing was changed, because {}'s world changed after you were asked. Look at its checks again.",
                server.name
            ))
        }
    }

    /// As `keep_world_told`, off the window's thread. What stops it is said in a pop-up message.
    #[cfg(any(feature = "desktop", test))]
    pub(crate) fn keep_new_world(self: &Arc<Self>, endpoint: String, told: backup::Shrank) {
        let engine = self.clone();
        thread::spawn(move || {
            if let Err(why) = engine.keep_world_told(&endpoint, &told) {
                engine.toast_error(why);
            }
        });
    }

    pub(crate) fn world_mark(&self, server: &Server) -> Option<crate::config::WorldMark> {
        let key = world_key(server);
        {
            let mut config = self.config();
            let mark = config.world_marks.get(&key).copied();
            if backup::known_mark(mark) == mark {
                return mark;
            }
            // Its date will come, and would then settle whatever happened until that day.
            config.world_marks.remove(&key);
        }
        // Not worth an alarm in the middle of a backup: until it is saved, the next look removes it again.
        let _ = self.try_save();
        None
    }

    /// When wipes and restores began to be noted down, which is now if they weren't until now.
    pub(super) fn worlds_watched_since(&self) -> i64 {
        let now = Local::now().timestamp();
        // A time still to come was saved while the clock ran ahead.
        let since = self.config().worlds_watched_since.filter(|since| *since <= now + 60);
        since.unwrap_or_else(|| {
            self.config().worlds_watched_since = Some(now);
            // Not worth an alarm in the middle of a backup or a wipe: the next save has it too.
            let _ = self.try_save();
            now
        })
    }

    /// The sizes `server`'s world was started with that may be a loss.
    pub(crate) fn seen_worlds(&self, server: &Server) -> Vec<crate::config::SeenWorld> {
        self.config().lost_worlds.get(&world_key(server)).cloned().unwrap_or_default()
    }

    /// Notes the size of the world `server` starts with, or that it is missing, to be compared with its backups by
    /// `CheckClock`. The game fills an empty map again within minutes, so the first backup may show nothing. Never touches
    /// the backup folder, whose drive may not answer.
    ///
    /// One already `running` still tells something while its world hasn't been written for a minute.
    pub(crate) fn note_world(&self, server: &Server, running: bool) {
        if server.folder.trim().is_empty() || !server.safe_map() {
            return;
        }
        let saves = server.saves_dir();
        let settled = |meta: &fs::Metadata| {
            let age = meta.modified().ok().and_then(|at| at.elapsed().ok());
            age.is_some_and(|age| age >= Duration::from_secs(60))
        };
        let size = match fs::metadata(saves.join(format!("{}.ark", server.map))) {
            Ok(meta) if meta.is_file() && (!running || settled(&meta)) => meta.len(),
            Err(error) if error.kind() == io::ErrorKind::NotFound && !running && nothing_there(server, &saves) => 0,
            // Not known, which is no loss.
            _ => return,
        };
        let servers = self.config().servers.clone();
        // Another profile on the same save folder has the same world.
        let same: Vec<&Server> = servers
            .iter()
            .filter(|other| other.endpoint == server.endpoint || same_folder(&other.saves_dir(), &saves))
            .collect();
        let at = Local::now().timestamp();
        {
            let mut config = self.config();
            let config = &mut *config;
            let cleared = |server: &&Server| {
                config
                    .dinos_cleared
                    .get(&server.endpoint)
                    .is_some_and(|there| within_day(*there, at))
            };
            let seen = crate::config::SeenWorld {
                at,
                size,
                // That never takes the whole world.
                dinos: size > 0 && same.iter().any(cleared),
                ..Default::default()
            };
            config.lost_worlds.retain(|key, _| known_world(&config.servers, key));
            for server in same {
                let there = config.lost_worlds.entry(world_key(server)).or_default();
                backup::note_seen(there, seen.clone());
            }
        }
        let _ = self.try_save();
    }

    /// The wild dinos were just cleared, so the world is smaller until they are back. Saved, as this app may be closed and
    /// opened again before that.
    pub(crate) fn wild_dinos_cleared(&self, endpoint: &str) {
        if let Some(place) = self.place_of(usize::MAX, endpoint) {
            if let Some(entry) = self.live().get_mut(place) {
                entry.dinos_cleared = Some(Instant::now());
            }
        }
        let now = Local::now().timestamp();
        {
            let mut config = self.config();
            config.dinos_cleared.retain(|_, at| within_day(*at, now));
            config.dinos_cleared.insert(endpoint.to_owned(), now);
        }
        let _ = self.try_save();
    }

    /// Looks at the size of the world in the backup just `made`. One under half the size of the backup before may be a
    /// loss, so it is said once, and `backup::keeping` leaves the older ones be until the owner has answered.
    fn check_world_size(&self, server: &Server, made: &Path) -> Option<backup::Shrank> {
        let read = self.world_reader(server)(Some(made));
        // What was known stands while the folder can't be read.
        let shrank = match &read.look {
            Some(look) => look.shrank.clone(),
            None => self.world_shown(&server.endpoint),
        };
        self.world_looked(read, true);
        shrank
    }

    fn world_shown(&self, endpoint: &str) -> Option<backup::Shrank> {
        let config = self.config();
        let place = config.servers.iter().position(|server| server.endpoint == endpoint)?;
        self.live().get(place)?.shrank.clone()
    }

    /// Reads `server`'s backups for a world that was lost, with the one just made as the newest or else whichever is. The
    /// drive may never answer, so what this gives knows all it needs and holds nothing.
    pub(super) fn world_reader(&self, server: &Server) -> impl FnOnce(Option<&Path>) -> WorldRead + Send + 'static {
        let (server, mark, seen) = (server.clone(), self.world_mark(server), self.seen_worlds(server));
        let watched = self.worlds_watched_since();
        move |made| {
            let folder = server.backups_dir();
            #[cfg(test)]
            tests::wait_for_drive(&folder);
            let known = backup::Known { mark, seen: &seen };
            let look = backup::look(&folder, backup::listing_base(&server), &server.map, &server.endpoint, made, known);
            // Most likely a wipe by a version of this app that didn't note them down. The older backups are kept all the same.
            let wiped = look.as_ref().and_then(|look| look.shrank.as_ref()).is_some_and(|shrank| {
                let before = || backup::by_hand_before(&folder, &server.map, &server.endpoint, shrank);
                mark.is_none()
                    && (shrank.at_start || shrank.since.timestamp() < watched)
                    && before().is_some_and(|made| !shrank.at_start || made.timestamp() < watched)
            });
            WorldRead {
                server,
                mark,
                seen,
                look,
                wiped,
            }
        }
    }

    /// Takes in what `world_reader` found, after a backup was `made` or else at any time.
    pub(super) fn world_looked(&self, read: WorldRead, made: bool) {
        const DAY: Duration = Duration::from_secs(24 * 60 * 60);
        let WorldRead {
            server,
            mark,
            seen,
            look,
            wiped,
        } = read;
        let Some(look) = look else {
            return self.recall_stored(&server.endpoint);
        };
        let key = world_key(&server);
        let (say, clear, changed) = {
            let mut config = self.config();
            let config = &mut *config;
            // Answered, started or backed up again while the folder was read, so that look counts.
            let there = config.lost_worlds.get(&key).map_or(&[][..], Vec::as_slice);
            if config.world_marks.get(&key).copied() != mark || there != seen {
                return;
            }
            let Some(place) = config.servers.iter().position(|there| there.endpoint == server.endpoint) else {
                return;
            };
            let changed = look.seen != seen;
            if look.seen.is_empty() {
                config.lost_worlds.remove(&key);
            } else {
                config.lost_worlds.insert(key, look.seen);
            }
            let mut live = self.live();
            let Some(entry) = live.get_mut(place) else { return };
            // The save shrinks when the wild dinos are cleared, until they are back.
            let cleared = entry.dinos_cleared.is_some_and(|at| at.elapsed() < DAY);
            let shown = look.shrank.filter(|shrank| {
                let recent = Local::now() - shrank.since < chrono::TimeDelta::days(1);
                !(wiped || recent && if shrank.at_start { shrank.dinos } else { cleared })
            });
            // One found in the backups while this app ran before is no news.
            let say = shown.clone().filter(|shrank| made || changed && shrank.at_start);
            let clear = made && shown.is_none();
            let stale = entry.shrank.as_ref().is_none_or(|there| there.at_start);
            if made || stale || shown.as_ref().is_some_and(|shrank| shrank.at_start) {
                entry.shrank = shown;
            }
            (say, clear, changed)
        };
        if changed {
            let _ = self.try_save();
        }
        if clear {
            self.worked(&server.endpoint, WORLD_SHRANK);
        }
        if let Some(shrank) = say {
            let was = process::format_bytes(shrank.was);
            let what = match shrank.now {
                0 => format!("The world of {was} was gone when the server started."),
                now => format!("The world shrank from {was} to {}.", process::format_bytes(now)),
            };
            self.say_once(&server.endpoint, WORLD_SHRANK, &format!("{what} Older backups are being kept."));
        }
    }

    /// Shows the loss found earlier while the backups can't be read.
    pub(super) fn recall_stored(&self, endpoint: &str) {
        let config = self.config();
        let Some(place) = config.servers.iter().position(|server| server.endpoint == endpoint) else {
            return;
        };
        let stored = config
            .lost_worlds
            .get(&world_key(&config.servers[place]))
            .map_or(&[][..], Vec::as_slice);
        if let Some(entry) = self.live().get_mut(place) {
            entry.shrank = entry.shrank.take().or_else(|| backup::Shrank::stored(stored));
        }
    }

    /// As `fail_once`, for what a smart check shows too, and not again when it was said before this app was last closed.
    fn say_once(&self, endpoint: &str, what: &'static str, text: &str) {
        let key = Self::failure_notice_key(endpoint, what);
        let said = lock(&self.notices).keys().any(|there| there == key);
        if !said {
            self.fail_once(endpoint, what, text);
            self.link_notice(endpoint, text, None, true);
        }
    }

    /// Finds a world that shrank while this app ran before, as the next backup may be a long time off. Reads the folder.
    #[cfg(test)]
    pub(super) fn recall_shrank(&self, server: &Server) {
        self.world_looked(self.world_reader(server)(None), false);
    }

    pub fn backup_now(self: &Arc<Self>, index: usize, manual: bool) {
        if let Err(why) = self.backup_as(index, None, if manual { BackupKind::Manual } else { BackupKind::Timed }) {
            if manual {
                self.toast(why);
            }
        }
    }

    /// Says in its server's console that a backup is held up, as a drive that doesn't answer gives no error.
    pub(super) fn report_slow_backups(&self) {
        for (endpoint, running) in self.backup_line.slow() {
            let Some(index) = self.config().servers.iter().position(|server| server.endpoint == endpoint) else {
                continue;
            };
            let text = if running {
                "This backup has been running for 15 minutes. Its drive may have stopped answering. Backups of other servers go ahead without waiting for it."
            } else {
                "This backup has waited 15 minutes for other backups to finish. One of them may be on a drive that has stopped answering."
            };
            self.note_as(LogLevel::Warning, index, text.into());
        }
    }

    /// Reports a timed backup that failed or was skipped, once a day for each kind of failure until a backup
    /// works again, as one due every few minutes would otherwise be reported all day.
    pub(super) fn backup_failed(&self, index: usize, kind: BackupFault, text: &str) {
        let now = Local::now();
        let told = self.live().get_mut(index).is_some_and(|entry| {
            entry
                .backups_failing
                .retain(|(_, at)| (now - *at).abs() < chrono::TimeDelta::days(1));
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
            full_backup_failed(entry, &text);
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
        // Without one, whichever way it goes on says so.
        let server = self.server(index).map(|server| server.endpoint).unwrap_or_default();
        match self.backup_line.try_enter(kind == BackupKind::Timed, &server) {
            Some(turn) => self.begin_backup(index, expected, kind, requested, done, turn),
            None => self.wait_to_back_up(index, expected, kind, requested, done),
        }
    }

    /// Why a backup of `server` can't begin now, if it can't.
    fn backup_refusal(&self, server: &Server, entry: &Live) -> Result<(), String> {
        if !self.has_folder(server) {
            return Err(format!("Choose an install folder for {} first", server.name));
        }
        match entry.state {
            State::Starting => return Err(format!("Wait until {} has started, then back it up", server.name)),
            State::Stopping => return Err(format!("Wait until {} has stopped, then back it up", server.name)),
            _ => {}
        }
        if !matches!(entry.state, State::Stopped | State::Running) || !entry.free_of_file_work() {
            return Err("A backup or another task is already running".into());
        }
        Ok(())
    }

    /// Puts a backup in line behind those being made. It holds nothing meanwhile, so whatever else the server is asked to
    /// do goes ahead, and it is looked at anew once its turn comes.
    fn wait_to_back_up(
        self: &Arc<Self>,
        index: usize,
        expected: Option<&str>,
        kind: BackupKind,
        requested: DateTime<Local>,
        done: Option<mpsc::Sender<bool>>,
    ) -> Result<Outcome, String> {
        let timed = kind == BackupKind::Timed;
        let off = Arc::new(AtomicBool::new(false));
        let endpoint = {
            let config = self.config();
            let server = config.servers.get(index).ok_or("That server is gone")?;
            if expected.is_some_and(|id| id != server.endpoint) {
                return Err(LIST_MOVED.into());
            }
            let mut live = self.live();
            let entry = live.get_mut(index).ok_or("That server is gone")?;
            self.backup_refusal(server, entry)?;
            match &entry.backup_waiting {
                // The one waiting holds the world as it is once its turn comes, so it does for the timer too.
                Some(_) if timed => return Ok(Outcome::Started),
                // One asked for replaces the timer's, which would only be made again right after it.
                Some(waiting) if waiting.kind == BackupKind::Timed => waiting.off.store(true, Ordering::Relaxed),
                Some(_) => return Err("A backup of this server is already waiting for its turn".into()),
                None => {}
            }
            entry.backup_waiting = Some(WaitingBackup { kind, off: off.clone() });
            if kind == BackupKind::Full {
                entry.last_full_backup = Some((requested, None));
                entry.full_backup_why.clear();
            }
            server.endpoint.clone()
        };
        if kind == BackupKind::Manual {
            self.toast("The backup starts when the ones being made have finished.");
        }
        let engine = self.clone();
        thread::spawn(move || {
            // Found by its id, as nothing keeps the list as it was meanwhile.
            let place = || engine.config().servers.iter().position(|server| server.endpoint == endpoint);
            let turn = engine.backup_line.enter(timed, &endpoint, || {
                off.load(Ordering::Relaxed) || place().is_none_or(|index| timed && engine.state_of(index) != Some(State::Running))
            });
            let index = place();
            for entry in engine.live().iter_mut() {
                if entry.backup_waiting.as_ref().is_some_and(|waiting| Arc::ptr_eq(&waiting.off, &off)) {
                    entry.backup_waiting = None;
                }
            }
            let (Some(turn), Some(index), false) = (turn, index, off.load(Ordering::Relaxed)) else {
                // Called off, or its server has stopped or gone. One that is restarting gets it soon after.
                if !off.load(Ordering::Relaxed) {
                    if let Some(entry) = engine.live().get_mut(index.unwrap_or(usize::MAX)) {
                        entry.next_backup = Some(Instant::now() + BACKUP_RETRY);
                    }
                }
                engine.full_backup_ended(
                    index,
                    kind,
                    requested,
                    false,
                    Some("It was called off while it waited for its turn"),
                );
                if let Some(done) = done {
                    let _ = done.send(false);
                }
                return;
            };
            if let Err(why) = engine.begin_backup(index, Some(&endpoint), kind, requested, done.clone(), turn) {
                match kind {
                    BackupKind::Timed => engine.timed_backup_missed(index, &endpoint, &why),
                    BackupKind::Manual => engine.toast_error(format!("No backup was made. {why}")),
                    BackupKind::Full => engine.note(index, format!("No backup was made. {why}")),
                }
                engine.full_backup_ended(Some(index), kind, requested, false, Some(&why));
                if let Some(done) = done {
                    let _ = done.send(false);
                }
            }
        });
        Ok(Outcome::Started)
    }

    fn full_backup_ended(&self, index: Option<usize>, kind: BackupKind, requested: DateTime<Local>, saved: bool, why: Option<&str>) {
        if let Some(entry) = self
            .live()
            .get_mut(index.unwrap_or(usize::MAX))
            .filter(|_| kind == BackupKind::Full)
        {
            if let Some(why) = why {
                full_backup_failed(entry, why);
            }
            entry.last_full_backup = Some((requested, Some((Local::now(), saved))));
        }
    }

    /// Takes the server's backup out of the line, if it still waits there.
    pub(crate) fn cancel_waiting_backup(&self, index: usize) -> bool {
        let live = self.live();
        let waiting = live.get(index).and_then(|entry| entry.backup_waiting.as_ref());
        waiting.is_some_and(|waiting| !waiting.off.swap(true, Ordering::Relaxed))
    }

    /// As `cancel_waiting_backup`, for the server with this id, and why there was none to take out.
    pub(crate) fn cancel_backup_of(&self, endpoint: &str) -> Result<(), String> {
        // Held, so the list can't move under the place found in it.
        let config = self.config();
        let index = config
            .servers
            .iter()
            .position(|server| server.endpoint == endpoint)
            .ok_or(LIST_MOVED)?;
        if self.cancel_waiting_backup(index) {
            return Ok(());
        }
        let live = self.live();
        let entry = live.get(index).ok_or(LIST_MOVED)?;
        let name = &config.servers[index].name;
        if entry.backup_waiting.is_some() {
            // Called off a moment ago, and about to leave the line.
            Ok(())
        } else if entry.backing_up {
            Err(format!(
                "The backup of {name} has already started, so it can't be cancelled. Wait for it to finish."
            ))
        } else {
            Err(format!(
                "No backup of {name} is waiting for its turn, so there is nothing to cancel."
            ))
        }
    }

    /// Takes the timer's backups out of the line, as when this app is closing: only what is already being written, or was
    /// asked for by hand, is waited for.
    pub(crate) fn drop_waiting_timed_backups(&self) {
        for entry in self.live().iter_mut() {
            let timed = entry.backup_waiting.as_ref().filter(|waiting| waiting.kind == BackupKind::Timed);
            if timed.is_some_and(|waiting| !waiting.off.swap(true, Ordering::Relaxed)) {
                // Closing may still be called off.
                entry.next_backup = Some(Instant::now() + BACKUP_RETRY);
            }
        }
    }

    fn begin_backup(
        self: &Arc<Self>,
        index: usize,
        expected: Option<&str>,
        kind: BackupKind,
        requested: DateTime<Local>,
        done: Option<mpsc::Sender<bool>>,
        turn: backup_line::Turn,
    ) -> Result<Outcome, String> {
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
            let mut live = self.live();
            let Some(entry) = live.get_mut(index) else {
                return Err("That server is gone".into());
            };
            self.backup_refusal(server, entry)?;
            let started = recovery::active_data_profile(server, entry)?.unwrap_or_else(|| server.clone());
            entry.backing_up = true;
            if kind == BackupKind::Full {
                entry.last_full_backup = Some((requested, None));
                entry.full_backup_why.clear();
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
            let began = Instant::now();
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
                let mut own = None;
                if let Some(run) = run
                    .as_ref()
                    .filter(|run| run.binds.rcon_enabled && !run.binds.guessed && (!manual || run.password.is_some()))
                {
                    unsaved = None;
                    if kind == BackupKind::Timed {
                        own = engine.own_save(run, began);
                    }
                    if own.as_ref().is_some_and(OwnSave::fresh) {
                        let note = "ARK had just saved, so no extra save is needed for this backup";
                        engine.with_session(&run.key, |entry| entry.note_logged(&server.name, note.to_string()));
                    } else if let Err(waited) = engine.save_confirmed(run, waits().save_wait, false, &|entry| entry.state == State::Running)
                    {
                        own = None;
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
                let (kept, full) = (kind != BackupKind::Timed, kind == BackupKind::Full);
                let made = engine.backup_picked(index, &server, kept, full, false, false, own);
                Ok((made.is_some(), unsaved))
            }))
            .unwrap_or(Ok((false, None)));
            drop(turn);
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
        }
        let why = saved.as_ref().err().map(String::as_str);
        self.full_backup_ended(Some(index), kind, requested, saved.as_ref().is_ok_and(|(saved, _)| *saved), why);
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
        } else if manual && saved {
            self.toast("Backup finished");
        } else if manual || kind == BackupKind::Timed && !saved {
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
            if manual {
                if kind == BackupFault::NoRoom {
                    // Not kept as a notice too: the bell has a row for as long as there is no room.
                    return self.toast_only_with(crate::notices::Tone::Bad, format!("No backup was made. {note}."));
                }
                return self.toast("The backup failed, see the console");
            }
            if kind == BackupFault::NoRoom {
                if let Some(entry) = self.live().get_mut(index) {
                    entry.backups_failing.retain(|(known, _)| *known != kind);
                    entry.backups_failing.push((kind, Local::now()));
                }
                let text = format!("World backup skipped. {note}.");
                return self.say_once(&server.endpoint, BACKUP_ROOM, &text);
            }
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
        let mut saved: Server = serde_json::from_slice(&bytes).map_err(|_| "Those server settings can't be read".to_string())?;
        // The backup can be from before this year's dates, and the one refresh as the app opened is over.
        crate::events::refresh_dates(&mut saved.events);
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
    #[cfg(test)]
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

    /// Every save of `server` before an update or rollback changes the game's files, as good or not at all.
    pub(super) fn backup_before_update(&self, index: usize, server: &Server) -> bool {
        match self.backup_profile(index, &server.endpoint) {
            Ok(profile) => self.backup_made(index, &profile, false, true, false, true).is_some(),
            Err(why) => {
                self.note(index, why);
                false
            }
        }
    }

    pub(crate) fn backup_reserved_profile(&self, index: usize, profile: &Server, manual: bool, all_saves: bool) -> bool {
        self.backup_made(index, profile, manual, all_saves, false, false).is_some()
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
    fn backup_made(
        &self,
        index: usize,
        server: &Server,
        manual: bool,
        all_saves: bool,
        everything: bool,
        before_update: bool,
    ) -> Option<backup::Made> {
        // Somebody waits for this one, and it can't be called off, so it only waits for those being written.
        let _turn = self.backup_line.enter(false, &server.endpoint, || false);
        let _files = Self::backup_file_claim(server)
            .map_err(|why| self.note(index, why.to_string()))
            .ok()?;
        self.backup_picked(index, server, manual, all_saves, everything, before_update, None)
            .or_else(|| self.backup_place_failed(index, server))
    }

    /// What is done about a server's incomplete backups after another, `made`, with nothing whole newer: those over its
    /// own number go, if it has one and the folder is its alone. Says so, or that many are kept.
    fn limit_incomplete(&self, index: usize, server: &Server, folder: &Path, made: &Path) -> Option<String> {
        let most = Some(server.max_backups as usize)
            .filter(|most| !server.tiered_backups && *most > 0 && self.shares_backups(index, server).is_none());
        let seen = self.seen_worlds(server);
        let known = backup::Known {
            mark: self.world_mark(server),
            seen: &seen,
        };
        match backup::limit_incomplete(folder, &server.map, most, made, &server.endpoint, known) {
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

    /// Looks twice for a save of the game's own since the last one confirmed in `run`. None too when none was, as the
    /// file's time can't be trusted yet.
    fn own_save(&self, run: &ActiveRun, began: Instant) -> Option<OwnSave> {
        let (confirmed, line) = self.with_session(&run.key, |entry| (entry.run_saves().confirmed, entry.applied_line.clone()))?;
        let (confirmed, world) = (confirmed?, run.world.as_deref()?);
        let look = || world_stamp(world).filter(|_| !save_under_way(world));
        let first = look()?;
        thread::sleep(SAVE_POLL);
        let saved = look().filter(|saved| *saved == first)?;
        Some(OwnSave {
            age: own_age(saved, confirmed, SystemTime::now())?,
            seen: Instant::now(),
            began,
            run: run.key.generation,
            line,
            every: None,
        })
    }

    /// Makes the selected backup, taking all save files for a wipe. The next timed one is planned after `own` where it can be.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn backup_picked(
        &self,
        index: usize,
        server: &Server,
        manual: bool,
        all_saves: bool,
        everything: bool,
        before_update: bool,
        own: Option<OwnSave>,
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
            before_update: before_update.then(|| steam::installed_build(Path::new(&server.folder)).unwrap_or_default()),
        };
        let mark = self.world_mark(server);
        let seen = self.seen_worlds(server);
        let plan = backup::Plan {
            saves: &saves,
            folder: &folder,
            what: &what,
            everything,
            owner: &server.endpoint,
            mark,
            seen: &seen,
        };
        let room = backup::make_room(&plan, self.shares_backups(index, server).is_none(), || drive_free(&folder));
        if let Ok(gone @ 1..) = room {
            self.note(
                index,
                format!("Deleted {gone} of the oldest automatic backups to make room for this one"),
            );
        }
        let good;
        // Only the game's dated copies written before this moment can be in the backup.
        let began = std::time::SystemTime::now();
        let made = room.and_then(|_| backup::create_made_owned(&saves, &folder, manual, &what, everything, &server.endpoint));
        let message = match made {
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
                    self.check_world_size(server, &made.path);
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
                let shrank = self.check_world_size(server, &path);
                // Read again, as the server's start may only have been compared with the backups just now.
                let seen = self.seen_worlds(server);
                let known = backup::Known { mark, seen: &seen };
                #[cfg(feature = "desktop")]
                if !everything {
                    self.offsite.after_world(server, &path, shrank.as_ref().map(|shrank| shrank.since));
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
                    match backup::prune_incomplete(&folder, &server.map, &limit, &path, &server.endpoint, known) {
                        Ok(0) => {}
                        Ok(gone) => self.note(
                            index,
                            format!("Deleted {gone} older incomplete backups, as the backup limits say and this one is whole"),
                        ),
                        Err(error) => self.note(index, format!("Could not prune incomplete backups: {error}")),
                    }
                    backup::prune_complete(&folder, &server.map, &limit, &path, Some(&server.endpoint), known, |warning| {
                        self.note(index, warning);
                    })
                };
                if let Err(error) = pruned {
                    self.note(index, format!("Could not prune backups: {error}"));
                }
                let removed = backup::remove_rolling_copies(&saves, &path, began, mark, shrank.as_ref());
                if removed > 0 {
                    self.note(
                        index,
                        format!("Removed {removed} of the game's dated world copies, as the backup holds the world"),
                    );
                }
                // Only the plan needs this, so a disk slow to give it holds up neither the save nor the copy.
                let own = own.map(|own| OwnSave {
                    every: launch::autosave_period(&own.line, server),
                    ..own
                });
                // Any good backup, manual too, starts the timed backup's interval over, unless the
                // map or backup folder changed meanwhile and the schedule now follows another.
                if let Some(entry) = self.live().get_mut(index) {
                    entry.no_room = None;
                    entry.backups_failing.clear();
                    entry.backup_warning_at = None;
                    if entry
                        .backup_target
                        .as_ref()
                        .is_some_and(|(map, at)| *map == server.map && *at == folder)
                    {
                        entry.newest_backup = Some(Some(Local::now()));
                        let (now, period) = (Instant::now(), Duration::from_secs(u64::from(server.backup_period()) * 60));
                        let own = own.filter(|own| own.run == entry.run_generation);
                        let wait = own.and_then(|own| entry.run_saves().next_wait(&own, now, period));
                        entry.next_backup = Some(now + wait.unwrap_or(period));
                    }
                }
                self.worked(&server.endpoint, BACKUP_ROOM);
                format!("Backup saved: {}", path.display())
            }
            Err(error) => {
                let no_room = error.get_ref().and_then(|error| error.downcast_ref::<backup::NoRoom>()).cloned();
                let fault = if no_room.is_some() {
                    BackupFault::NoRoom
                } else {
                    BackupFault::Failed(error.kind())
                };
                if let Some((entry, no_room)) = self.live().get_mut(index).zip(no_room) {
                    entry.incomplete_note = no_room.to_string();
                    // One asked for by hand says so where it was asked for.
                    if !manual {
                        entry.no_room = Some(no_room);
                    }
                }
                self.backup_problem(index, fault, LogLevel::Error, format!("Backup failed: {error}"));
                return None;
            }
        };
        self.note(index, message);
        good
    }
}

/// Keeps `why` for the full backup under way, if there is one.
fn full_backup_failed(entry: &mut Live, why: &str) {
    if matches!(entry.last_full_backup, Some((_, None))) {
        entry.full_backup_why = why.to_owned();
    }
}

fn world_key(server: &Server) -> String {
    format!("{}/{}", server.endpoint, server.map.to_lowercase())
}

/// Whether the server of `world_key` is still there.
fn known_world(servers: &[Server], key: &str) -> bool {
    key.rsplit_once('/')
        .is_some_and(|(id, _)| servers.iter().any(|server| server.endpoint == id))
}

/// Whether `at` was within a day before `now`. One still to come was noted while the clock ran ahead.
fn within_day(at: i64, now: i64) -> bool {
    (now - 24 * 60 * 60..=now + 60).contains(&at)
}

/// Whether `saves` is known to hold nothing, not only out of reach, as through a link to a drive that isn't there.
fn nothing_there(server: &Server, saves: &Path) -> bool {
    let nearest = saves.ancestors().find(|there| fs::symlink_metadata(there).is_ok());
    Path::new(&server.folder).is_dir() && nearest.is_some_and(Path::is_dir)
}

/// What was read of a server's backups, and what was known of its world as that began.
pub(super) struct WorldRead {
    server: Server,
    mark: Option<crate::config::WorldMark>,
    seen: Vec<crate::config::SeenWorld>,
    /// None when they can't be read.
    look: Option<backup::Look>,
    wiped: bool,
}

/// Free space for a backup in `folder`.
fn drive_free(folder: &Path) -> Option<u64> {
    #[cfg(test)]
    if let Some(free) = tests::DRIVE_FREE.get() {
        return Some(free);
    }
    process::disk_free(folder)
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

#[cfg(test)]
mod own_save_tests {
    use super::*;

    const DAY: u64 = 24 * 60 * 60;

    fn secs(secs: u64) -> Duration {
        Duration::from_secs(secs)
    }

    #[test]
    fn the_next_backup_comes_just_after_the_last_save_within_its_interval() {
        for (period, every, age, took, wait) in [
            (900, 900, 5, 0, Some(925)),
            (900, 900, 40, 0, Some(890)),
            (900, 900, 420, 0, Some(510)),
            (900, 900, 890, 0, Some(40)),
            (900, 900, 900, 0, Some(930)),
            // The save after it never came, and the rhythm stays the same.
            (900, 900, 1320, 0, Some(510)),
            (1800, 900, 5, 0, Some(1825)),
            (1800, 900, 420, 0, Some(1410)),
            (1800, 900, 890, 0, Some(940)),
            (900, 450, 460, 0, Some(920)),
            (900, 360, 5, 0, None),
            (900, 1800, 5, 0, None),
            (900, 0, 5, 0, None),
            (900, 900, 675, 675, Some(255)),
            (900, 900, 676, 676, None),
        ] {
            let got = own_save_wait(secs(age), secs(took), secs(period), secs(every));
            assert_eq!(got, wait.map(secs), "{period}/{every}, {age} s old, took {took} s");
        }
        assert_eq!(
            own_save_wait(secs(5), secs(0), secs(900), Duration::from_nanos(1)),
            Some(secs(930)),
            "a tiny period of the game's own is no trouble"
        );
        for period in [900, 1800, 3600, 6 * 3600, DAY] {
            for every in [60, 300, 450, 900, 1800] {
                for age in (0..2 * DAY).step_by(7) {
                    if let Some(wait) = own_save_wait(secs(age), secs(0), secs(period), secs(every)) {
                        assert!(
                            wait > secs(30) && wait <= secs(period + 30),
                            "{period}/{every}, {age} s old: {wait:?}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn a_files_time_only_counts_when_it_matches_this_pcs_clock() {
        let now = SystemTime::now();
        let mut saves = RunSaves::default();
        for (saved, counts) in [
            (now - secs(10), true),
            (now - secs(11), false),
            (now + secs(10), true),
            (now + secs(11), false),
        ] {
            saves.confirmed = Some(now - secs(900));
            saves.confirm(saved, now);
            assert_eq!(saves.confirmed, counts.then_some(saved));
        }
        let confirmed = now - secs(900);
        assert_eq!(own_age(now - secs(5), confirmed, now), Some(secs(5)));
        assert_eq!(own_age(now, confirmed, now), Some(secs(0)));
        assert_eq!(own_age(now + secs(1), confirmed, now), None, "the clock ran backwards");
        assert_eq!(own_age(confirmed, confirmed, now), None);
        assert_eq!(own_age(confirmed - secs(1), confirmed, now), None);
    }

    #[test]
    fn saves_of_somebody_else_do_not_bring_the_backups_ever_closer() {
        let (now, period) = (Instant::now() + secs(DAY), secs(900));
        for (age, took, wait) in [
            // 30 s old when it began, as planned, and one that began 8 s late.
            (30, 0, 900),
            (30, 60, 840),
            (38, 60, 832),
            // The newest is always a script's, 80 s old when its backup begins.
            (80, 0, 890),
            (80, 60, 830),
            (89, 675, 215),
            // ARK's came later than thought, so the next backup waits for it.
            (5, 0, 925),
        ] {
            let mut saves = RunSaves {
                confirmed: Some(SystemTime::now()),
                moved: None,
            };
            let own = OwnSave {
                age: secs(age),
                seen: now - secs(took),
                began: now - secs(took),
                run: 0,
                line: String::new(),
                every: Some(period),
            };
            assert_eq!(saves.next_wait(&own, now, period), Some(secs(wait)), "{age} s old, took {took} s");
            assert!(saves.moved.is_none());
        }
    }

    /// The timed backups of the 24 hours from the first one on, and how many of them asked for a save, by the engine's own rules. The game saves
    /// `every` so often from `first` on, each time `late` seconds later than that, and somebody else has it saved every `other`.
    fn day(period: u64, every: u64, first: u64, late: u64, other: Option<u64>, takes: u64) -> (u64, u64) {
        let (clock, start) = (SystemTime::UNIX_EPOCH, Instant::now());
        let last = |gap: u64, first: u64, now: u64| now.checked_sub(first).map_or(0, |past| first + past / gap * gap);
        let mut saves = RunSaves::default();
        let (mut now, mut hub, mut made, mut asked) = (900, 0, 0, 0);
        while now < 900 + DAY {
            let began = now;
            let file = last(every + late, first, now)
                .max(other.map_or(0, |other| last(other, 100, now)))
                .max(hub);
            let own = saves
                .confirmed
                .and_then(|confirmed| own_age(clock + secs(file), confirmed, clock + secs(now)))
                .map(|age| OwnSave {
                    age,
                    seen: start + secs(now),
                    began: start + secs(began),
                    run: 0,
                    line: String::new(),
                    every: Some(secs(every)),
                });
            if !own.as_ref().is_some_and(OwnSave::fresh) {
                asked += 1;
                now += 5;
                hub = now;
                saves.confirm(clock + secs(hub), clock + secs(now));
            }
            made += 1;
            now += takes;
            let wait = own.and_then(|own| saves.next_wait(&own, start + secs(now), secs(period)));
            now += wait.unwrap_or(secs(period)).as_secs();
        }
        (made, asked)
    }

    #[test]
    fn a_day_of_timed_backups_hardly_asks_for_a_save_and_makes_no_more_than_set() {
        for first in (0..900).step_by(13) {
            for takes in [2, 60, 200] {
                for late in [0, 1] {
                    let (made, asked) = day(900, 900, first, late, None, takes);
                    assert!((96..=97).contains(&made), "{first} {takes} {late}: {made}");
                    assert!(asked <= 2, "{first} {takes} {late}: {asked} of {made} asked");
                    let (made, asked) = day(1800, 900, first, late, None, takes);
                    assert!((48..=49).contains(&made), "{first} {takes} {late}: {made}");
                    assert!(asked <= 2, "{first} {takes} {late}: {asked} of {made} asked");
                }
                // No rhythm to follow, somebody else's saves in between, or a backup that takes most of its interval.
                for (period, every, other, takes) in [
                    (900, 360, None, takes),
                    (900, 900, Some(420), takes),
                    (1800, 900, Some(420), takes),
                    (900, 360, Some(420), takes),
                    (900, 900, None, 700),
                ] {
                    let (made, _) = day(period, every, first, 0, other, takes);
                    let set = DAY / period;
                    assert!(
                        made <= set + set / 10,
                        "{period}/{every} {other:?} {first} {takes}: {made} instead of {set}"
                    );
                }
            }
        }
    }
}
