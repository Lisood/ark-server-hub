//! Bans and whitelists.
use super::*;

/// A turn's number and the lists it works on.
type ListTicket = (u64, Vec<String>);

/// Turns at the ban and whitelist files, in the order they were asked for. A turn waits only for
/// earlier ones over a list it shares, as a ban of someone online can take half a minute.
#[derive(Default)]
pub(super) struct PlayerListQueue {
    state: Mutex<(u64, Vec<ListTicket>)>, // next issued, and those not yet over
    wake: std::sync::Condvar,
}

impl PlayerListQueue {
    /// `lists` are the installs whose lists it works on, by `list_key`.
    pub(super) fn reserve(self: &Arc<Self>, lists: &[String]) -> PlayerListTurn {
        let mut state = lock(&self.state);
        let id = state.0;
        state.0 += 1;
        state.1.push((id, lists.to_vec()));
        PlayerListTurn {
            queue: Arc::clone(self),
            id,
        }
    }
}

/// Which install a server's lists belong to. Asked for on the drawing thread, so it never reads the disk.
/// shortcut: a junction to an install counts as another one, resolve it if profiles ever share one that way.
fn list_key(server: &Server) -> String {
    let folder = Path::new(server.folder.trim());
    tidy_path(&std::path::absolute(folder).unwrap_or_else(|_| folder.to_path_buf()))
}

pub(super) struct PlayerListTurn {
    queue: Arc<PlayerListQueue>,
    id: u64,
}

impl PlayerListTurn {
    pub(super) fn run<T>(self, work: impl FnOnce() -> T) -> T {
        let mut state = lock(&self.queue.state);
        while state.1.iter().find(|(id, _)| *id == self.id).is_some_and(|(_, own)| {
            state
                .1
                .iter()
                .any(|(id, lists)| *id < self.id && lists.iter().any(|list| own.contains(list)))
        }) {
            state = self.queue.wake.wait(state).unwrap_or_else(std::sync::PoisonError::into_inner);
        }
        drop(state);
        work()
    }
}

impl Drop for PlayerListTurn {
    fn drop(&mut self) {
        lock(&self.queue.state).1.retain(|(id, _)| *id != self.id);
        self.queue.wake.notify_all();
    }
}

fn read_list_bytes(path: &Path) -> io::Result<Vec<u8>> {
    match fs::read(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Vec::new()),
        result => result,
    }
}

pub(super) fn write_whitelist_edits(path: &Path, edits: &[(String, bool)]) -> io::Result<()> {
    let original = read_list_bytes(path)?;
    let mut text = crate::ini::decode_checked(&original)?;
    let mut changed = false;
    for (id, add) in edits {
        if *add && !banlist::valid_id(id) {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, banlist::ID_HELP));
        }
        let found = |line: &str| line.trim().eq_ignore_ascii_case(id);
        if text.lines().any(found) == *add {
            continue;
        }
        changed = true;
        if *add {
            let end = if text.contains('\n') && !text.contains("\r\n") {
                "\n"
            } else {
                "\r\n"
            };
            if !text.is_empty() && !text.ends_with('\n') {
                text.push_str(end);
            }
            text.push_str(id);
            text.push_str(end);
        } else {
            text = text.split_inclusive('\n').filter(|line| !found(line)).collect();
        }
    }
    if !changed {
        return Ok(());
    }
    publish_list(path, &crate::ini::encode_like(&original, &text))
}

pub(super) fn publish_list(path: &Path, bytes: &[u8]) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    atomic_write(path, bytes)
}

/// A ban change that did not take effect as asked. `sent` is true when the running server was already told and
/// may have applied it anyway.
pub(crate) struct BanFailure {
    pub(crate) sent: bool,
    pub(crate) why: String,
}

impl From<String> for BanFailure {
    fn from(why: String) -> Self {
        Self { sent: false, why }
    }
}

impl From<&str> for BanFailure {
    fn from(why: &str) -> Self {
        why.to_owned().into()
    }
}

impl Engine {
    #[cfg(test)]
    pub fn change_ban(&self, index: usize, id: &str, banned: bool) -> Result<bool, String> {
        self.change_ban_checked(index, None, id, banned, false)
    }

    /// Bans or unbans a player on the expected server and reports whether anything changed. The
    /// running server handles a connected player's ban and writes the file. Other changes edit it directly.
    pub(crate) fn change_ban_checked(
        &self,
        index: usize,
        expected: Option<&str>,
        id: &str,
        banned: bool,
        pipe: bool,
    ) -> Result<bool, String> {
        self.change_ban_told(index, expected, id, banned, pipe)
            .map_err(|failure| failure.why)
    }

    /// The same, saying whether a refused change had already been sent to the running server, whose outcome
    /// then can't be known.
    pub(crate) fn change_ban_told(
        &self,
        index: usize,
        expected: Option<&str>,
        id: &str,
        banned: bool,
        pipe: bool,
    ) -> Result<bool, BanFailure> {
        let server = self.server(index).ok_or(LIST_MOVED)?;
        let endpoint = server.endpoint.clone();
        if expected.is_some_and(|expected| expected != endpoint) {
            return Err(LIST_MOVED.into());
        }
        let result = self.player_lists.reserve(&[list_key(&server)]).run(|| {
            if pipe {
                let current = self.player_list_owner(&server)?;
                crate::ipc::write_access(self, &current, if banned { "ban" } else { "unban" })?;
            }
            self.write_ban_told(index, Some(&endpoint), id, banned, false)
        });
        self.bans_changed.store(true, Ordering::Relaxed);
        result
    }

    /// With `now`, a running server is told over its console too, whether or not the player is on it, as it
    /// only reads the file when it starts.
    fn write_ban(&self, index: usize, expected: Option<&str>, id: &str, banned: bool, now: bool) -> Result<bool, String> {
        self.write_ban_told(index, expected, id, banned, now).map_err(|failure| failure.why)
    }

    fn write_ban_told(&self, index: usize, expected: Option<&str>, id: &str, banned: bool, now: bool) -> Result<bool, BanFailure> {
        let id = id.trim().to_lowercase();
        let (server, state, online_run) = {
            let config = self.config();
            let server = config.servers.get(index).ok_or("No such server")?;
            if expected.is_some_and(|expected| expected != server.endpoint) {
                return Err(LIST_MOVED.into());
            }
            let live = self.live();
            let entry = live.get(index).ok_or("No such server")?;
            let online = banned && entry.players.iter().any(|p| p.id.eq_ignore_ascii_case(&id));
            let online_run = (online || (now && takes_commands(entry))).then(|| ActiveRun::capture(index, server, entry));
            (server.clone(), entry.state, online_run)
        };
        if !self.has_folder(&server) {
            return Err("This server has no folder yet".into());
        }
        if !banlist::valid_id(&id) {
            return Err(banlist::ID_HELP.into());
        }
        if state.is_steam_job() || state == State::Busy {
            return Err("Wait for work on the server's files to finish first".into());
        }
        let path = server.ban_list();
        let write = || {
            let before = read_list_bytes(&path).map_err(|e| format!("Could not read the ban list: {e}"))?;
            let Some(changed) = banlist::changed(&before, &id, banned).map_err(|e| format!("Could not edit the ban list: {e}"))? else {
                return Ok(false);
            };
            publish_list(&path, &changed)
                .map_err(|e| format!("Could not update the ban list: {e}"))
                .map(|()| true)
        };
        let Some(run) = online_run else {
            let written = write()?;
            let between = now && matches!(state, State::Starting | State::Stopping);
            return if between {
                Err("it is starting or stopping, so this only holds from its next start".into())
            } else {
                Ok(written)
            };
        };
        if state != State::Running && !now {
            return Err("Wait for the server to finish starting".into());
        }
        // The server writes the file itself, so it is only looked at, whatever it holds besides. One without the
        // file has nobody banned.
        let listed = || match banlist::read(&path) {
            Ok(ids) => Some(ids.contains(&id)),
            Err(error) => (error.kind() == io::ErrorKind::NotFound).then_some(false),
        };
        if !now && listed() == Some(banned) {
            return Ok(false);
        }
        // On a connection of its own, as a kept one that went stale would lose the ban.
        let command = if banned { "BanPlayer" } else { "UnBanPlayer" };
        let told = self.command_on(&run, &format!("{command} {id}"), &takes_commands);
        if let (Err((sent, why)), false) = (&told, now) {
            return Err(BanFailure {
                sent: *sent,
                why: why.clone(),
            });
        }
        if told.is_ok() {
            for _ in 0..BAN_CHECKS {
                thread::sleep(BAN_CHECK_GAP);
                if !self.run_current(&run, &takes_commands) {
                    break;
                }
                if listed() == Some(banned) {
                    return Ok(true);
                }
            }
            if !now {
                return Err(BanFailure {
                    sent: true,
                    why: "The server didn't confirm the ban".into(),
                });
            }
        }
        // Either way it holds from its next start.
        write()?;
        Err(match told {
            Ok(_) => "it was told but didn't confirm it, so it may only hold from its next start".to_string(),
            Err((_, error)) => format!("its console couldn't be reached, so it only holds from its next start ({error})"),
        }
        .into())
    }

    /// Bans or unbans a player on every server, or those of one cluster, running ones straight away. Each server
    /// it isn't in force on is named, with why.
    pub fn set_banned_on_all(self: &Arc<Self>, cluster: Option<&str>, id: &str, name: &str, banned: bool) {
        let targets: Vec<(usize, Server)> = {
            let config = self.config();
            config
                .servers
                .iter()
                .cloned()
                .enumerate()
                .filter(|(_, s)| !s.folder.trim().is_empty() && cluster.is_none_or(|c| s.cluster_id == c))
                .collect()
        };
        let total = targets.len();
        let workers: Vec<_> = targets
            .into_iter()
            .map(|(index, server)| {
                let (engine, id) = (self.clone(), id.to_string());
                let turn = self.player_lists.reserve(&[list_key(&server)]);
                thread::spawn(move || {
                    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        turn.run(|| engine.write_ban(index, Some(&server.endpoint), &id, banned, true))
                    }));
                    result
                        .unwrap_or_else(|_| Err("it stopped unexpectedly".into()))
                        .err()
                        .map(|why| format!("{}: {why}", server.name))
                })
            })
            .collect();
        let (engine, name) = (self.clone(), name.to_string());
        thread::spawn(move || {
            let failed: Vec<String> = workers.into_iter().filter_map(|worker| worker.join().ok().flatten()).collect();
            engine.bans_changed.store(true, Ordering::Relaxed);
            let done = if banned { "banned" } else { "unbanned" };
            let servers = |n: usize| if n == 1 { "1 server".to_string() } else { format!("{n} servers") };
            if failed.is_empty() {
                engine.toast_only_with(crate::notices::Tone::Good, format!("{name} is {done} on {}", servers(total)));
            } else {
                engine.toast_error(format!(
                    "{name} is {done} on {} of {}, but not yet on {}",
                    total - failed.len(),
                    servers(total),
                    failed.join("; ")
                ));
            }
        });
    }

    /// The same, in the background, because a ban can wait for the server.
    pub fn set_banned(self: &Arc<Self>, index: usize, id: &str, banned: bool) {
        let Some(server) = self.server(index) else { return };
        let engine = self.clone();
        let id = id.to_string();
        let turn = self.player_lists.reserve(&[list_key(&server)]);
        thread::spawn(move || {
            let result = turn.run(|| engine.write_ban(index, Some(&server.endpoint), &id, banned, false));
            engine.bans_changed.store(true, Ordering::Relaxed);
            if let Err(error) = result {
                engine.toast(error);
            }
        });
    }

    pub(crate) fn change_whitelist(
        self: &Arc<Self>,
        server: &Server,
        edits: Vec<(String, bool)>,
        done: impl FnOnce(Result<(), String>) + Send + 'static,
    ) {
        let engine = self.clone();
        let expected = server.clone();
        let turn = self.player_lists.reserve(&[list_key(server)]);
        thread::spawn(move || {
            let result = turn.run(|| engine.store_whitelist(&expected, &edits, false));
            engine.bans_changed.store(true, Ordering::Relaxed);
            done(result);
        });
    }

    pub(crate) fn change_whitelist_as(&self, server: &Server, edits: &[(String, bool)], pipe: bool) -> Result<(), String> {
        let result = self
            .player_lists
            .reserve(&[list_key(server)])
            .run(|| self.store_whitelist(server, edits, pipe));
        self.bans_changed.store(true, Ordering::Relaxed);
        result
    }

    fn store_whitelist(&self, expected: &Server, edits: &[(String, bool)], pipe: bool) -> Result<(), String> {
        let current = self.player_list_owner(expected)?;
        if pipe {
            crate::ipc::write_access(self, &current, "whitelist")?;
        }
        write_whitelist_edits(&current.join_list(), edits).map_err(|error| format!("Could not save the whitelist: {error}"))
    }

    /// Adds the players on `source`'s list to each target's, or with `replace` puts its list in the place of theirs.
    pub(crate) fn copy_player_lists(
        self: &Arc<Self>,
        source: Server,
        targets: Vec<Server>,
        path: fn(&Server) -> PathBuf,
        what: String,
        replace: bool,
    ) {
        let engine = self.clone();
        let lists: Vec<String> = std::iter::once(&source).chain(&targets).map(list_key).collect();
        let turn = self.player_lists.reserve(&lists);
        thread::spawn(move || {
            let result = turn.run(|| -> Result<_, String> {
                let source = engine.player_list_owner(&source)?;
                let from = path(&source);
                let bytes = fs::read(&from).map_err(|error| format!("Could not read the source {what}: {error}"))?;
                let mut copied = 0;
                let mut failed = 0;
                for expected in targets {
                    let result = engine.player_list_owner(&expected).and_then(|target| {
                        let to = path(&target);
                        if to.file_name() == from.file_name() && same_folder(&source.win64(), &target.win64()) {
                            return Ok(());
                        }
                        if replace {
                            return publish_list(&to, &bytes).map_err(|e| e.to_string());
                        }
                        let merged = read_list_bytes(&to)
                            .and_then(|theirs| banlist::merged(&theirs, &bytes))
                            .map_err(|e| e.to_string())?;
                        merged.map_or(Ok(()), |list| publish_list(&to, &list).map_err(|e| e.to_string()))
                    });
                    match result {
                        Ok(()) => copied += 1,
                        Err(error) => {
                            failed += 1;
                            engine.toast(format!("Could not copy to {}: {error}", expected.name));
                        }
                    }
                }
                Ok((copied, failed))
            });
            engine.bans_changed.store(true, Ordering::Relaxed);
            match result {
                Ok((copied, 0)) => engine.toast(format!("Copied the {what} to {copied} servers")),
                Ok((copied, failed)) => engine.toast(format!("The {what} copy failed for {failed} servers; copied to {copied}")),
                Err(error) => engine.toast(error),
            }
        });
    }

    fn player_list_owner(&self, expected: &Server) -> Result<Server, String> {
        let config = self.config();
        let (index, server) = config
            .servers
            .iter()
            .enumerate()
            .find(|(_, s)| s.endpoint == expected.endpoint && s.folder == expected.folder)
            .ok_or(LIST_MOVED)?;
        if server.folder.trim().is_empty() {
            return Err("Choose an install folder first".into());
        }
        let live = self.live();
        if live
            .get(index)
            .is_none_or(|state| state.state.is_steam_job() || state.state == State::Busy)
        {
            return Err("Wait for work on the server's files to finish first".into());
        }
        Ok(server.clone())
    }
}
