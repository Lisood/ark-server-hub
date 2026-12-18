//! Removing servers, and moving or deleting their folders.
use super::*;

impl Engine {
    #[cfg(test)]
    pub fn remove_server(&self, index: usize) -> Result<(), String> {
        self.remove_server_in(index, State::Stopped)
    }

    /// Removing shifts later indexes, so the servers, jobs and local links that use them must be at rest.
    fn remove_server_in(&self, index: usize, state: State) -> Result<(), String> {
        let mut config = self.config();
        let mut live = self.live();
        self.remove_at_locked(&mut config, &mut live, index, state)
    }

    fn remove_at_locked(&self, config: &mut Config, live: &mut Vec<Live>, index: usize, state: State) -> Result<(), String> {
        if live.get(index).is_none_or(|l| l.state != state) {
            return Err("Stop this server first".into());
        }
        if live.iter().skip(index + 1).any(|l| l.state != State::Stopped) {
            return Err("Stop your other servers first, then remove this one".into());
        }
        // A backup finishing would mark the wrong server once the indexes shift.
        if live.iter().skip(index).any(|l| !l.free_of_file_work()) {
            return Err("Wait for the backups that are running to finish first".into());
        }
        if !lock(&self.queue).is_empty() || !lock(&self.pending_restarts).is_empty() {
            return Err("Wait for the queued starts and updates to finish first".into());
        }
        live.remove(index);
        let removed = config.servers.remove(index);
        self.history.forget(&removed.endpoint);
        *lock(&self.no_rcon) = None;
        Ok(())
    }

    /// The servers a move of `server`'s folder reaches, this one first, and whether SteamCMD or the
    /// shared download is inside it.
    pub(super) fn move_affected_list(&self, index: usize, server: &Server) -> (Vec<(usize, String)>, bool) {
        let old = Path::new(&server.folder);
        let mut affected = vec![(index, server.endpoint.clone())];
        if server.folder.trim().is_empty() {
            return (affected, false);
        }
        let inside = |path: &Path| contains_folder(old, path) || crate::paths::within(path, old).unwrap_or(true);
        for (i, planned, active) in self.file_profiles().into_iter().filter(|(i, _, _)| *i != index) {
            let touches = |profile: &Server| {
                let install = Path::new(&profile.folder);
                (!profile.folder.trim().is_empty() && (contains_folder(install, old) || crate::paths::within(old, install).unwrap_or(true)))
                    || data_folders(profile).iter().any(|path| inside(path))
            };
            if touches(&planned) || active.as_ref().is_err() || active.as_ref().ok().and_then(Option::as_ref).is_some_and(touches) {
                affected.push((i, planned.endpoint));
            }
        }
        let (steamcmd, cache) = {
            let config = self.config();
            (config.steamcmd_path.clone(), config.update_cache())
        };
        (
            affected,
            (!steamcmd.trim().is_empty() && inside(Path::new(&steamcmd))) || inside(&cache),
        )
    }

    #[cfg(test)]
    pub(super) fn move_affected(&self, index: usize, server: &Server) -> (Vec<usize>, bool) {
        let (affected, tools) = self.move_affected_list(index, server);
        (affected.into_iter().map(|(i, _)| i).collect(), tools)
    }

    /// Why a move of `server`'s folder would hide another server's backups, if it would: they land in it
    /// only because the map's folder is added to a backup folder setting that lies outside, which a
    /// move can't change. A cluster folder setting is used as it is, so it always moves along.
    pub(super) fn stranded_backups(&self, index: usize, server: &Server) -> Option<String> {
        if server.folder.trim().is_empty() {
            return None;
        }
        let old = Path::new(&server.folder);
        let config = self.config();
        let stranded = |other: &&Server| {
            !other.backup_dir.trim().is_empty()
                && !contains_folder(old, Path::new(&other.backup_dir))
                && contains_folder(old, &other.backups_dir())
        };
        let other = config
            .servers
            .iter()
            .enumerate()
            .filter(|(i, _)| *i != index)
            .map(|(_, other)| other)
            .find(stranded)?;
        Some(format!(
            "{} keeps its backups in this folder through its backup folder setting, {}. Change that setting on its Backups page first",
            other.name, other.backup_dir
        ))
    }

    #[cfg(test)]
    pub fn move_folder(&self, index: usize, target: &str) -> Result<(), String> {
        self.move_folder_unless(index, target, &AtomicBool::new(false))
    }

    /// Moves a stopped server to a new folder on the same drive unless it was called off first.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn move_folder_unless(&self, index: usize, target: &str, off: &AtomicBool) -> Result<(), String> {
        self.move_folder_inner(index, None, target, off)
    }

    /// Moves a stopped server identified by its permanent `endpoint` to a new folder on the same
    /// drive/filesystem unless it was called off first.
    pub(super) fn move_folder_by_endpoint(&self, endpoint: &str, target: &str, off: &AtomicBool) -> Result<(), String> {
        self.move_folder_inner(0, Some(endpoint), target, off)
    }

    fn move_folder_inner(&self, index: usize, endpoint: Option<&str>, target: &str, off: &AtomicBool) -> Result<(), String> {
        let resolve = |fallback: usize| -> Result<usize, String> {
            match endpoint {
                Some(id) => endpoint_index(&self.config(), id).ok_or_else(|| LIST_MOVED.into()),
                None => Ok(fallback),
            }
        };
        let index = resolve(index)?;
        let server = self.server(index).ok_or("No such server")?;
        if endpoint.is_some_and(|id| server.endpoint != id) {
            return Err(LIST_MOVED.into());
        }
        if self.state_of(index) != Some(State::Stopped) {
            return Err("Stop the server before moving it".into());
        }
        // A copying move or copy may be filling the new folder, or about to take the old one away.
        crate::paths::check_transfer_name(Path::new(target)).map_err(|e| e.to_string())?;
        crate::paths::check_transfer_name(Path::new(&server.folder)).map_err(|e| e.to_string())?;
        let claim = transfer::Claim::take(&[Path::new(target), Path::new(&server.folder)])?;
        let index = resolve(index)?;
        self.check_move_roots(index, &server, Path::new(target))?;
        let (listed, tools_inside) = self.move_affected_list(index, &server);
        if tools_inside && !server.folder.trim().is_empty() {
            return Err("SteamCMD or the shared download is inside this folder. Move it somewhere else first".into());
        }
        if let Some(why) = self.stranded_backups(index, &server) {
            return Err(why);
        }
        // Held while it moves, so a start pressed meanwhile can't begin in the old folder.
        if !self.hold_listed(&listed) {
            return Err(if listed.len() == 1 {
                "Stop the server before moving it".into()
            } else {
                "Stop the server and the servers that keep files in its folder, and let their backups finish, before moving it".into()
            });
        }
        let moved = if self
            .server(index)
            .is_some_and(|current| recovery::input_key(&current) == recovery::input_key(&server))
        {
            self.move_held_folder(index, target, &listed, &claim, off)
        } else {
            Err(LIST_MOVED.into())
        };
        self.release_all(&listed.iter().map(|(index, _)| *index).collect::<Vec<_>>());
        moved
    }

    fn move_held_folder(
        &self,
        index: usize,
        target: &str,
        listed: &[(usize, String)],
        claim: &FileClaim,
        off: &AtomicBool,
    ) -> Result<(), String> {
        let server = self.server(index).ok_or("No such server")?;
        match fs::symlink_metadata(target) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(format!("The new folder couldn't be checked: {error}")),
            Ok(_) => return Err("That folder already exists".into()),
        }
        if !server.cluster_id.is_empty() && server.cluster_follows_install() {
            return Err(
                "Set a shared cluster folder under Launch options first, so cluster data stays where the other servers expect it".into(),
            );
        }
        if off.load(Ordering::Relaxed) {
            return Err(TRANSFER_OFF.into());
        }
        if let Some(parent) = Path::new(target).parent() {
            fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        // The saved settings and the intent must both reach disk before changing the directory name.
        // On restart the intent reconciles the directory with the primary settings, whichever won.
        let turn = lock(&self.save_lock);
        self.check_saving_enabled().map_err(|error| error.to_string())?;
        let snapshot = self.config().servers.clone();
        if snapshot
            .get(index)
            .is_none_or(|current| recovery::input_key(current) != recovery::input_key(&server))
        {
            return Err(LIST_MOVED.into());
        }
        self.check_move_roots(index, &server, Path::new(target))?;
        let (now, tools) = self.move_affected_list(index, &server);
        if tools || now.iter().any(|profile| !listed.contains(profile)) {
            return Err("Another server or SteamCMD started using the old folder. The install was not moved.".into());
        }
        if snapshot
            .iter()
            .filter(|profile| contains_folder(Path::new(&server.folder), Path::new(&profile.folder)))
            .any(|profile| install_process(profile).is_some())
        {
            return Err("Stop the game before moving its folder".into());
        }
        if !claim.still_covers(Path::new(&server.folder)) || !claim.still_covers(Path::new(target)) {
            return Err("The old or new folder's physical location changed".into());
        }
        let pending = recovery::FolderMove::new(&server, target).map_err(|e| format!("Could not identify the server folder: {e}"))?;
        let settings = crate::config::path();
        #[cfg(test)]
        let settings = lock(&self.test_settings_target).clone().unwrap_or(settings);
        require_no_folder_move(&settings).map_err(|e| e.to_string())?;
        if crate::paths::within(&settings, Path::new(&server.folder)).map_err(|e| e.to_string())? {
            return Err("The old folder contains the settings that record this move".into());
        }
        if off.load(Ordering::Relaxed) {
            return Err(TRANSFER_OFF.into());
        }
        self.save_in_turn(&turn)
            .and_then(crate::config::SaveOutcome::require_persisted)
            .map_err(|e| format!("Could not save the original folder settings before moving: {e}"))?;
        pending
            .record(&settings)
            .map_err(|e| format!("Could not record the folder move; nothing was moved: {e}"))?;
        let rollback = |reason: String| match pending.cancel() {
            Ok(()) => match recovery::FolderMove::clear(&settings) {
                Ok(()) => reason,
                Err(e) => format!("{reason}. The folder move record couldn't be cleared; restart the app to retry recovery: {e}"),
            },
            Err(e) => {
                self.config().no_save = true;
                format!("{reason}. The folder couldn't be confirmed back at {} from {target} ({e}); saving is disabled. Restart the app to recover the move.", server.folder)
            }
        };
        pending
            .rename(true)
            .map_err(|e| rollback(format!("Could not move the folder: {e}")))?;
        let changed = {
            let mut config = self.config();
            if config
                .servers
                .iter()
                .map(recovery::input_key)
                .ne(snapshot.iter().map(recovery::input_key))
            {
                None
            } else {
                let before = folders_of(&config.servers);
                // Other held servers can share the install or keep backups or a cluster in it.
                for stored in &mut config.servers {
                    for path in [&mut stored.folder, &mut stored.backup_dir, &mut stored.cluster_dir] {
                        if let Some(moved) = moved_path(path, &server.folder, target) {
                            *path = moved;
                        }
                    }
                }
                Some((before, folders_of(&config.servers)))
            }
        };
        let Some((before, after)) = changed else {
            return Err(rollback(LIST_MOVED.into()));
        };
        if let Err(error) = self.save_in_turn(&turn).and_then(crate::config::SaveOutcome::require_persisted) {
            let why = rollback(format!("The settings couldn't be saved: {error}"));
            put_back_folders(&mut self.config().servers, &before, &after);
            return Err(why);
        }
        if let Err(e) = recovery::FolderMove::clear(&settings) {
            self.toast(format!(
                "The folder moved, but the move record couldn't be cleared. Restart the app to retry recovery: {e}"
            ));
        }
        Ok(())
    }

    /// Removes a stopped server. Its files stay: `prepare_install_deletion` and `complete_install_deletion` take those too.
    pub fn delete_server(&self, index: usize) {
        let Some(server) = self.server(index) else { return };
        if let Err(why) = self.remove_captured_server(index, &server).map(|()| self.save()) {
            self.toast_error(why);
        }
    }

    pub(crate) fn prepare_install_deletion(&self, server: &Server) -> Result<PreparedDeletion, String> {
        self.check_saving_enabled().map_err(|e| e.to_string())?;
        let folder = Path::new(&server.folder);
        if !folder.is_absolute() {
            return Err("Choose a full install path before deleting files".into());
        }
        let claim = FileClaim::take(&[folder])?;
        let identity = crate::paths::FileId::directory(folder).map_err(|e| format!("The install directory could not be verified: {e}"))?;
        // Asked again just before deleting; asked here too so a preview refuses at once.
        #[cfg(target_os = "linux")]
        if let Some(why) = linux_install_in_use(server) {
            return Err(format!("The install can't be deleted because {why}"));
        }
        Ok(PreparedDeletion {
            server: server.clone(),
            claim,
            identity,
        })
    }

    /// Shifts indexes in the caller's frame, but leaves the durable save and all final disk checks
    /// to the counted worker. Returning the exact index lets the UI update its own indexed data.
    /// `finished` is told once the worker deleted the install (`true`) or kept it (`false`).
    pub(crate) fn complete_install_deletion(
        self: &Arc<Self>,
        plan: PreparedDeletion,
        finished: Option<mpsc::Sender<bool>>,
    ) -> Result<usize, String> {
        self.check_saving_enabled().map_err(|e| e.to_string())?;
        let index = {
            let config = self.config();
            if plan.server.endpoint.is_empty() {
                config
                    .servers
                    .iter()
                    .position(|s| s.endpoint.is_empty() && recovery::input_key(s) == recovery::input_key(&plan.server))
            } else {
                endpoint_index(&config, &plan.server.endpoint)
            }
        }
        .ok_or(LIST_MOVED)?;
        self.remove_captured_server(index, &plan.server)?;
        let engine = self.clone();
        let running = self.settings_zip_started();
        let worker = thread::Builder::new().name("delete-install".into()).spawn(move || {
            let PreparedDeletion { server, claim, identity } = plan;
            let _running = running;
            let kept = |why: String| {
                engine.toast_error(why);
                false
            };
            let deleted = (|| {
                if let Err(error) = engine.try_save() {
                    return kept(format!(
                        "The server was removed from this session, but its files were kept because the settings could not be saved: {error}"
                    ));
                }
                if let Some(why) = engine.install_deletion_blocker(&server.folder) {
                    return kept(format!("The install was kept: {why}"));
                }
                let folder = Path::new(&server.folder);
                if !folder.join("ShooterGame").is_dir() {
                    return kept("The folder was kept because it does not look like a server install".into());
                }
                if install_process(&server).is_some() {
                    return kept("The install was kept because the game or its loader is still running".into());
                }
                #[cfg(target_os = "linux")]
                if let Some(why) = linux_install_in_use(&server) {
                    return kept(format!("The install was kept because {why}"));
                }
                if !claim.still_covers(folder) || !crate::paths::FileId::directory(folder).is_ok_and(|id| id == identity) {
                    return kept("The install was kept because its physical location or identity changed".into());
                }
                #[cfg(not(target_os = "linux"))]
                let removed = fs::remove_dir_all(folder);
                #[cfg(target_os = "linux")]
                let removed = remove_install(folder);
                match removed {
                    Ok(()) => {
                        engine.toast(format!("{}'s install deleted. Files outside it were kept.", server.name));
                        true
                    }
                    Err(e) => kept(format!("Could not delete the install: {e}")),
                }
            })();
            super::transfer::report(finished, deleted);
        });
        if let Err(error) = worker {
            self.toast_error(format!(
                "The server was removed from this session, but install deletion could not start: {error}"
            ));
        }
        Ok(index)
    }

    /// Removes a stopped server identified by its permanent `endpoint`, keeping its files on disk.
    /// Persists settings when saving is enabled, and returns the removed list index.
    pub(crate) fn remove_profile_by_endpoint(&self, endpoint: &str) -> Result<usize, String> {
        let index = {
            let mut config = self.config();
            let index = endpoint_index(&config, endpoint).ok_or(LIST_MOVED)?;
            let mut live = self.live();
            self.remove_at_locked(&mut config, &mut live, index, State::Stopped)?;
            index
        };
        self.save();
        Ok(index)
    }

    /// Prepares install deletion for the server identified by its permanent `endpoint`, checking it
    /// on disk without holding engine locks.
    pub(crate) fn prepare_install_deletion_by_endpoint(&self, endpoint: &str) -> Result<PreparedDeletion, String> {
        let server = {
            let config = self.config();
            let index = endpoint_index(&config, endpoint).ok_or(LIST_MOVED)?;
            config.servers[index].clone()
        };
        self.prepare_install_deletion(&server)
    }

    /// Validates preconditions for moving `endpoint`'s install folder to `target`, without holding
    /// engine locks across disk checks. Returns `(affected_endpoints, other_volume, source_size_bytes, source_identity)`.
    pub(crate) fn preview_move_by_endpoint(&self, endpoint: &str, target: &str) -> Result<(Vec<String>, bool, u64, String), String> {
        let (index, server) = {
            let config = self.config();
            let live = self.live();
            let index = endpoint_index(&config, endpoint).ok_or("No such server")?;
            let entry = live.get(index).ok_or("No such server")?;
            if entry.state != State::Stopped || !entry.free_of_file_work() {
                return Err("Stop the server and wait for its backups or file tasks to finish before moving it".into());
            }
            (index, config.servers[index].clone())
        };
        if server.folder.trim().is_empty() || !Path::new(&server.folder).is_absolute() {
            return Err("This server has no full install folder set".into());
        }
        let source = Path::new(&server.folder);
        let dest = Path::new(target);
        if !source.is_dir() {
            return Err("This server has no install folder on disk to move".into());
        }
        crate::paths::check_transfer_name(dest).map_err(|e| e.to_string())?;
        crate::paths::check_transfer_name(source).map_err(|e| e.to_string())?;
        if transfer::overlap(source, dest) {
            return Err("The new folder can't be inside the server's folder, or hold it".into());
        }
        match fs::symlink_metadata(dest) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(format!("The new folder couldn't be checked: {error}")),
            Ok(_) => return Err("That folder already exists".into()),
        }
        self.check_move_roots(index, &server, dest)?;
        let (listed, tools_inside) = self.move_affected_list(index, &server);
        if tools_inside {
            return Err("SteamCMD or the shared download is inside this folder. Move it somewhere else first".into());
        }
        if let Some(why) = self.stranded_backups(index, &server) {
            return Err(why);
        }
        if !server.cluster_id.is_empty() && server.cluster_follows_install() {
            return Err(
                "Set a shared cluster folder under Launch options first, so cluster data stays where the other servers expect it".into(),
            );
        }
        {
            let live = self.live();
            for &(i, _) in &listed {
                if live.get(i).is_none_or(|l| l.state != State::Stopped || !l.free_of_file_work()) {
                    return Err(if listed.len() == 1 {
                        "Stop the server before moving it".into()
                    } else {
                        "Stop the server and the servers that keep files in its folder, and let their backups finish, before moving it"
                            .into()
                    });
                }
            }
        }
        let identity = crate::paths::FileId::directory(source)
            .map(|id| format!("{id:?}"))
            .map_err(|e| format!("Could not identify the server folder: {e}"))?;
        let other_vol = transfer::other_volume(&server.folder, target);
        let size_bytes = crate::process::folder_size(source);
        let affected = listed.into_iter().map(|(_, ep)| ep).collect();
        Ok((affected, other_vol, size_bytes, identity))
    }

    /// Validates preconditions for removing `endpoint` (and optionally deleting its install files),
    /// returning `(size_bytes, dir_identity)` when `delete_files` is true.
    pub(crate) fn preview_remove_by_endpoint(&self, endpoint: &str, delete_files: bool) -> Result<(u64, Option<String>), String> {
        let server = {
            let config = self.config();
            let live = self.live();
            let index = endpoint_index(&config, endpoint).ok_or("No such server")?;
            if live.get(index).is_none_or(|l| l.state != State::Stopped) {
                return Err("Stop this server first".into());
            }
            if live.iter().skip(index + 1).any(|l| l.state != State::Stopped) {
                return Err("Stop your other servers first, then remove this one".into());
            }
            if live.iter().skip(index).any(|l| !l.free_of_file_work()) {
                return Err("Wait for the backups that are running to finish first".into());
            }
            if !lock(&self.queue).is_empty() || !lock(&self.pending_restarts).is_empty() {
                return Err("Wait for the queued starts and updates to finish first".into());
            }
            config.servers[index].clone()
        };
        if !delete_files {
            return Ok((0, None));
        }
        let prepared = self.prepare_install_deletion(&server)?;
        if let Some(why) = self.install_deletion_blocker(&server.folder) {
            return Err(why);
        }
        let folder = Path::new(&server.folder);
        if !folder.join("ShooterGame").is_dir() {
            return Err("The folder does not look like a server install".into());
        }
        let size_bytes = crate::process::folder_size(folder);
        let dir_id = format!("{:?}", prepared.identity);
        drop(prepared);
        Ok((size_bytes, Some(dir_id)))
    }

    /// Starts install-deletion preparation on a background worker, returning a receiver for the
    /// prepared plan. Dropping the receiver cancels committing the plan.
    pub(crate) fn start_install_deletion_preparation(
        self: &Arc<Self>,
        server: Server,
        on_ready: impl FnOnce() + Send + 'static,
    ) -> Result<mpsc::Receiver<Result<PreparedDeletion, String>>, String> {
        let (tx, reply) = mpsc::channel();
        let engine = self.clone();
        thread::Builder::new()
            .name("install-removal".into())
            .spawn(move || {
                // Dropping the receiver cancels the operation: the plan can never commit on this thread.
                let _ = tx.send(engine.prepare_install_deletion(&server));
                on_ready();
            })
            .map_err(|why| format!("Could not start checking the install: {why}"))?;
        Ok(reply)
    }

    fn remove_captured_server(&self, index: usize, server: &Server) -> Result<(), String> {
        if !self.hold_listed(&[(index, server.endpoint.clone())]) {
            return Err("Stop this server and wait for its file tasks first".into());
        }
        if self
            .server(index)
            .is_none_or(|now| recovery::input_key(&now) != recovery::input_key(server))
        {
            self.release_all(&[index]);
            return Err(LIST_MOVED.into());
        }
        if let Err(error) = self.remove_server_in(index, State::Busy) {
            self.release_all(&[index]);
            return Err(error);
        }
        Ok(())
    }
}

/// Why a Linux install can't be deleted now, if it can't (LINUX_RELEASE_PLAN.md "Open files are not
/// protected on Linux"): unlink succeeds on a file another process has open, so nothing may use the
/// install first. The profile's game unit must provably hold nobody, and no process may run from,
/// work in, map, hold open or name the install, nor be unreadable to this account.
#[cfg(target_os = "linux")]
fn linux_install_in_use(server: &Server) -> Option<String> {
    match crate::linux::cgroup::GameCgroup::of_unit(&server.endpoint) {
        Ok(None) => {}
        Ok(Some(unit)) => {
            if let Err(why) = unit.prove_empty() {
                return Some(format!("its game unit isn't empty: {why}"));
            }
        }
        Err(error) => return Some(format!("its game unit couldn't be checked: {error}")),
    }
    match crate::linux::process::install_users(Path::new(&server.folder)) {
        Ok(users) => users.first().map(|user| format!("process {} {}", user.pid, user.why)),
        Err(error) => Some(format!("the running programs couldn't be checked: {error}")),
    }
}

/// Deletes an install the guard found unused, never following a link or crossing into another
/// filesystem. Each file is removed under a write lease, so one that something opened since the
/// check is kept and the deletion stops there with the reason.
#[cfg(target_os = "linux")]
fn remove_install(folder: &Path) -> io::Result<()> {
    use std::os::fd::AsFd;
    let (Some(parent), Some(leaf)) = (folder.parent(), folder.file_name()) else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "an install can't be a whole filesystem",
        ));
    };
    let parent = fs::File::open(parent)?;
    let top = crate::linux::fs::open_dir(parent.as_fd(), Path::new(leaf))?;
    remove_contents(&top)?;
    drop(top);
    unlink_at(&parent, leaf, true)
}

#[cfg(target_os = "linux")]
fn remove_contents(dir: &std::os::fd::OwnedFd) -> io::Result<()> {
    use std::os::fd::{AsFd, AsRawFd};
    use std::os::unix::fs::FileTypeExt;
    // The names are read through the held descriptor's own entry, never the path again.
    for entry in fs::read_dir(format!("/proc/self/fd/{}", dir.as_raw_fd()))? {
        let entry = entry?;
        let name = entry.file_name();
        let kind = entry.file_type()?;
        if kind.is_dir() {
            let child = crate::linux::fs::open_dir(dir.as_fd(), Path::new(&name))?;
            remove_contents(&child)?;
            drop(child);
            unlink_at(dir, &name, true)?;
        } else if kind.is_file() {
            let file = crate::linux::fs::open_regular(dir.as_fd(), Path::new(&name))?;
            let before = file.metadata()?;
            crate::linux::lease::unlink_file(dir.as_fd(), &name, file, &before)
                .map_err(|error| io::Error::new(error.kind(), format!("{}: {error}", name.to_string_lossy())))?;
        } else if kind.is_symlink() || kind.is_fifo() || kind.is_socket() || kind.is_block_device() || kind.is_char_device() {
            // Removing a link never touches what it points to.
            unlink_at(dir, &name, false)?;
        } else {
            return Err(io::Error::other(format!("{} is of an unknown kind", name.to_string_lossy())));
        }
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn unlink_at(dir: &impl std::os::fd::AsRawFd, name: &std::ffi::OsStr, directory: bool) -> io::Result<()> {
    use std::os::unix::ffi::OsStrExt;
    let name = std::ffi::CString::new(name.as_bytes()).map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "NUL in a file name"))?;
    let flags = if directory { libc::AT_REMOVEDIR } else { 0 };
    // SAFETY: the descriptor is held by the caller and the name is a live C string.
    if unsafe { libc::unlinkat(dir.as_raw_fd(), name.as_ptr(), flags) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::paths::TestDir;

    #[test]
    fn headless_remove_profile_by_endpoint_resists_index_shift_and_persists() {
        let root = TestDir::new("hub-remove-headless");
        let make = |name: &str, endpoint: &str| {
            let folder = root.join(name);
            fs::create_dir_all(folder.join("ShooterGame")).unwrap();
            fs::write(folder.join("ShooterGame").join("marker.txt"), name).unwrap();
            Server {
                name: name.into(),
                endpoint: endpoint.into(),
                folder: folder.to_string_lossy().into_owned(),
                ..Server::default()
            }
        };
        let a = make("Alpha", "ep-a");
        let b = make("Beta", "ep-b");
        let c = make("Gamma", "ep-c");
        let saved_path = root.join("app").join("config.json");
        let engine = Engine::new(
            Config {
                servers: vec![a.clone(), b.clone(), c.clone()],
                ..Config::default()
            },
            false,
        );
        engine.use_test_settings_target(&saved_path);

        // Remove first server, shifting ep-b (1->0) and ep-c (2->1).
        let caller = engine.clone();
        assert_eq!(caller.remove_profile_by_endpoint("ep-a"), Ok(0));
        drop(caller);
        assert!(engine.remove_profile_by_endpoint("ep-a").is_err(), "stale endpoint rejected");
        assert!(engine.remove_profile_by_endpoint("0").is_err(), "numeric alias must not match ep-b");

        // Remove ep-c at its shifted index 1, then drop caller handle.
        let caller = engine.clone();
        assert_eq!(caller.remove_profile_by_endpoint("ep-c"), Ok(1));
        drop(caller);

        // Persisted config.json on disk contains only ep-b, and removed profiles' files stay on disk.
        let persisted: Config = serde_json::from_slice(&fs::read(&saved_path).unwrap()).unwrap();
        let kept: Vec<&str> = persisted.servers.iter().map(|s| s.endpoint.as_str()).collect();
        assert_eq!(kept, ["ep-b"]);
        assert_eq!(
            fs::read_to_string(Path::new(&a.folder).join("ShooterGame/marker.txt")).unwrap(),
            "Alpha"
        );
        assert_eq!(
            fs::read_to_string(Path::new(&c.folder).join("ShooterGame/marker.txt")).unwrap(),
            "Gamma"
        );

        // Nothing runs from it, so its deletion can be prepared on either system.
        assert!(engine.prepare_install_deletion_by_endpoint("ep-b").is_ok());
        assert!(engine.prepare_install_deletion_by_endpoint("missing").is_err());
    }
}
