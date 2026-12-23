//! Holding stopped servers while their files are used, and giving them back.
use super::*;

impl Engine {
    /// Marks a stopped server busy for slow work. False when it was started meanwhile, as the
    /// person can press Start in the seconds between a stop and the work after it, or when a backup
    /// is reading its files.
    #[cfg(test)]
    pub(super) fn hold_if_stopped(&self, index: usize) -> bool {
        self.hold_all(&[index])
    }

    /// As `hold_if_stopped` for several servers at once: all of them are held, or none is.
    pub(crate) fn hold_all(&self, indexes: &[usize]) -> bool {
        let mut live = self.live();
        if !indexes
            .iter()
            .all(|i| live.get(*i).is_some_and(|l| l.state == State::Stopped && l.free_of_file_work()))
        {
            return false;
        }
        for i in indexes {
            live[*i].state = State::Busy;
        }
        true
    }

    /// Holds the other servers that run from the same install as `index`, as they read the same settings files.
    /// Err when one isn't stopped. Give them back with `release_all`.
    pub(crate) fn hold_sharing(&self, index: usize) -> Result<Vec<usize>, String> {
        self.hold_sharing_by(
            index,
            |s| PathBuf::from(&s.folder),
            "as it runs from the same install and reads the same settings files",
        )
    }

    /// As `hold_sharing`, for an update or rollback, which replaces the program files every profile on
    /// the install runs, so none of them may run or start meanwhile.
    pub(super) fn hold_install(&self, index: usize) -> Result<Vec<usize>, String> {
        self.hold_sharing_by(
            index,
            |s| PathBuf::from(&s.folder),
            "as it runs from the same install, whose files would be replaced under it",
        )
    }

    /// A wipe or player restore needs exclusive access to the save tree, including nested folders.
    pub(super) fn hold_saves(&self, index: usize) -> Result<Vec<usize>, String> {
        let profiles = self.file_profiles();
        let own = profiles.get(index).ok_or(LIST_CHANGED)?.1.saves_dir();
        let mut sharing = Vec::new();
        for (i, planned, active) in profiles {
            if i == index || planned.folder.trim().is_empty() {
                continue;
            }
            let uses = |profile: &Server| transfer::overlap(&own, &recovery::world_place(profile));
            let in_use = match active {
                Ok(run) => run.as_ref().is_some_and(uses),
                Err(_) if transfer::overlap(&own, Path::new(&planned.folder)) => {
                    return Err(format!(
                        "Stop {} first. The save folder its running game uses can't be known until its launch options can be read",
                        planned.name
                    ));
                }
                Err(_) => false,
            };
            if uses(&planned) || in_use {
                sharing.push((i, planned.endpoint, planned.name));
            }
        }
        self.hold_peers(sharing, "as its save folder overlaps this one or could not be determined")
    }

    pub(crate) fn tool_saves_shared_with(&self, server: &Server, forbidden: impl Fn(&Server) -> bool) -> bool {
        let own = server.saves_dir();
        self.file_profiles().into_iter().any(|(_, planned, active)| {
            planned.endpoint != server.endpoint
                && !planned.folder.trim().is_empty()
                && forbidden(&planned)
                && (transfer::overlap(&own, &recovery::world_place(&planned))
                    || match active {
                        Ok(run) => run.as_ref().is_some_and(|run| transfer::overlap(&own, &recovery::world_place(run))),
                        Err(_) => transfer::overlap(&own, Path::new(&planned.folder)),
                    })
        })
    }

    pub(crate) fn hold_saves_until_dropped(&self, index: usize) -> Result<Sharing<'_>, String> {
        Ok(Sharing {
            engine: self,
            held: self.hold_saves(index)?,
        })
    }

    /// Holds the other servers whose `place` is the same folder as this one's. `why` ends the refusal.
    fn hold_sharing_by(&self, index: usize, place: impl Fn(&Server) -> PathBuf, why: &str) -> Result<Vec<usize>, String> {
        let (own, others) = {
            let config = self.config();
            let own = config.servers.get(index).map(&place).unwrap_or_default();
            let others: Vec<_> = config
                .servers
                .iter()
                .enumerate()
                .filter(|(i, s)| *i != index && !s.folder.trim().is_empty())
                .map(|(i, s)| (i, s.endpoint.clone(), place(s), s.name.clone()))
                .collect();
            (own, others)
        };
        // Compared once the settings are let go, as it can look at the disk.
        let sharing = others
            .into_iter()
            .filter(|(_, _, other, _)| same_folder(other, &own))
            .map(|(i, id, _, name)| (i, id, name))
            .collect();
        self.hold_peers(sharing, why)
    }

    fn hold_peers(&self, sharing: Vec<(usize, String, String)>, why: &str) -> Result<Vec<usize>, String> {
        let listed: Vec<_> = sharing.iter().map(|(i, id, _)| (*i, id.clone())).collect();
        if self.hold_listed(&listed) {
            return Ok(listed.into_iter().map(|(i, _)| i).collect());
        }
        Err(self.hold_refusal(&sharing, why))
    }

    /// Why servers found sharing couldn't all be held, each for its own reason.
    fn hold_refusal(&self, sharing: &[(usize, String, String)], why: &str) -> String {
        let (config, live) = (self.config(), self.live());
        let (mut stop, mut wait) = (Vec::new(), Vec::new());
        for (i, id, name) in sharing {
            match live.get(*i) {
                _ if config.servers.get(*i).is_none_or(|s| s.endpoint != *id) => return LIST_CHANGED.to_string(),
                Some(l) if l.backing_up => wait.push(format!("{name}'s backup")),
                Some(l) if l.writing_settings => wait.push(format!("{name}'s settings being written")),
                Some(l) if l.settings_zip => wait.push(format!("{name}'s settings backup")),
                Some(l) if l.state == State::Busy => wait.push(format!("{name}'s current task")),
                Some(l) if l.state != State::Stopped => stop.push(name.as_str()),
                _ => {}
            }
        }
        let mut parts = Vec::new();
        if !stop.is_empty() {
            parts.push(format!("Stop {} first, {why}", stop.join(" and ")));
        }
        if !wait.is_empty() {
            parts.push(format!("Wait for {} to finish first", wait.join(" and ")));
        }
        if parts.is_empty() {
            "Something else changed meanwhile. Try again.".to_string()
        } else {
            parts.join(". ")
        }
    }

    /// As `hold_sharing`, given back when what's returned is dropped, so a panic in the work can't leave them held.
    pub(crate) fn hold_sharing_until_dropped(&self, index: usize) -> Result<Sharing<'_>, String> {
        Ok(Sharing {
            engine: self,
            held: self.hold_sharing(index)?,
        })
    }

    /// Settings files can share a physical INI directory even across different install paths.
    pub(crate) fn hold_ini_sharing(&self, index: usize) -> Result<Sharing<'_>, String> {
        let held = self.hold_sharing_by(index, Server::ini_dir, "as it uses the same settings files")?;
        Ok(Sharing { engine: self, held })
    }

    /// Holds the server at `index` (still matching `endpoint` and `folder`) and every peer sharing its
    /// install folder or INI directory for an exclusive settings file conversion. Every held server must
    /// be stopped, free of file work, and not launching; otherwise nothing is held.
    pub(crate) fn hold_for_legacy_conversion(&self, index: usize, endpoint: &str, folder: &str) -> Result<Sharing<'_>, String> {
        let servers = self.config().servers.clone();
        let own = servers
            .get(index)
            .filter(|s| s.endpoint == endpoint && s.folder == folder)
            .ok_or_else(|| LIST_MOVED.to_string())?;
        if own.folder.trim().is_empty() {
            return Err("Choose an install folder first".into());
        }
        let listed: Vec<_> = servers
            .iter()
            .enumerate()
            .filter(|(i, other)| {
                *i == index
                    || (!other.folder.trim().is_empty()
                        && (same_folder(Path::new(&own.folder), Path::new(&other.folder))
                            || crate::ipc::same_tool_path(&own.ini_dir(), &other.ini_dir())))
            })
            .collect();
        let refusal = {
            let config = self.config();
            let mut live = self.live();
            let matches = |s: &Server, old: &Server| s.endpoint == old.endpoint && s.folder == old.folder;
            if config.servers.len() != servers.len()
                || !config.servers.iter().zip(&servers).all(|(s, old)| matches(s, old))
                || !listed.iter().all(|(i, _)| live.get(*i).is_some())
            {
                return Err(LIST_MOVED.into());
            }
            if listed
                .iter()
                .all(|(i, _)| live[*i].state == State::Stopped && live[*i].free_of_file_work() && !live[*i].launching)
            {
                for (i, _) in &listed {
                    live[*i].state = State::Busy;
                }
                return Ok(Sharing {
                    engine: self,
                    held: listed.into_iter().map(|(i, _)| i).collect(),
                });
            }
            if listed.iter().any(|(i, _)| live[*i].launching) {
                Some("The server or another one on its install is starting, which writes the same files. Try again in a moment".into())
            } else {
                None
            }
        };
        if let Some(message) = refusal {
            return Err(message);
        }
        let sharing: Vec<_> = listed.into_iter().map(|(i, s)| (i, s.endpoint.clone(), s.name.clone())).collect();
        Err(self.hold_refusal(&sharing, "as it uses the same settings files"))
    }

    /// Holds the server at `index`, still with id `endpoint`, for writing a whole settings file, with the other
    /// servers on its install, as they read the same files, until `release_settings` of the list returned.
    /// Those that are stopped are held Busy. One that's running is marked `writing_settings`, so no backup,
    /// restore or move can begin on it, even once it stops, and as the game rewrites the files on exit,
    /// the second value says the write must also wait for the next start. Err, with nothing held, when one
    /// of them is busy with file work, such as a backup, restore, update or move.
    pub(crate) fn hold_for_settings(&self, index: usize, endpoint: &str) -> Result<(Vec<usize>, bool), String> {
        self.hold_settings(index, endpoint, None)
    }

    pub(crate) fn hold_for_setting_edit(&self, index: usize, endpoint: &str, force: bool) -> Result<(Vec<usize>, bool), String> {
        self.hold_settings(index, endpoint, Some(force))
    }

    fn hold_settings(&self, index: usize, endpoint: &str, edit: Option<bool>) -> Result<(Vec<usize>, bool), String> {
        let servers = self.config().servers.clone();
        let own = servers.get(index).filter(|s| s.endpoint == endpoint).ok_or(LIST_CHANGED)?;
        let listed: Vec<_> = servers
            .iter()
            .enumerate()
            .filter(|(i, other)| {
                *i == index
                    || (!own.folder.trim().is_empty()
                        && !other.folder.trim().is_empty()
                        && (same_folder(Path::new(&own.folder), Path::new(&other.folder))
                            || (edit.is_some() && crate::ipc::same_tool_path(&own.ini_dir(), &other.ini_dir()))))
            })
            .collect();
        let config = self.config();
        let mut live = self.live();
        let matches = |s: &Server, old: &Server| s.endpoint == old.endpoint && s.folder == old.folder;
        if !listed
            .iter()
            .all(|(i, old)| config.servers.get(*i).is_some_and(|s| matches(s, old)) && live.get(*i).is_some())
            || (edit.is_some()
                && (config.servers.len() != servers.len() || !config.servers.iter().zip(&servers).all(|(s, old)| matches(s, old))))
        {
            return Err(LIST_CHANGED.into());
        }
        let active = |l: &Live| matches!(l.state, State::Starting | State::Running | State::Stopping);
        if listed
            .iter()
            .any(|(i, _)| !live[*i].free_of_file_work() || !(active(&live[*i]) || live[*i].state == State::Stopped))
        {
            return Err("The server or another one on its install is busy with its files, such as a backup, restore, update or move. Try again once that finishes".into());
        }
        // A start writes its own values into the same files until the game is launched.
        if listed.iter().any(|(i, _)| live[*i].launching) {
            return Err("The server or another one on its install is starting, which writes the same files. Try again in a moment".into());
        }
        let running = listed.iter().any(|(i, _)| active(&live[*i]));
        if running && edit == Some(false) && config.lock_while_running {
            return Err(crate::settings_file::RUNNING_LOCK.into());
        }
        for (i, _) in &listed {
            let entry = &mut live[*i];
            if entry.state == State::Stopped {
                entry.state = State::Busy;
            } else {
                entry.writing_settings = true;
            }
        }
        Ok((listed.into_iter().map(|(i, _)| i).collect(), running))
    }

    /// Gives back servers held by `hold_for_settings`.
    pub(crate) fn release_settings(&self, held: &[usize]) {
        let mut live = self.live();
        for i in held {
            let Some(entry) = live.get_mut(*i) else { continue };
            // A marked one was running, so it was never made Busy here.
            if entry.writing_settings {
                entry.writing_settings = false;
            } else if entry.state == State::Busy {
                entry.state = State::Stopped;
            }
        }
    }

    /// Runs mod folder work for `index`. The mods folder belongs to the install, not to one server, so the
    /// other servers on it are held meanwhile and `work` gets every mod they need, to keep. Err, with
    /// nothing done, when one of them isn't stopped.
    pub(crate) fn on_install_mods<T>(&self, index: usize, work: impl FnOnce(&[u64]) -> T) -> Result<T, String> {
        let sharing = self.hold_sharing_until_dropped(index)?;
        self.on_held_install_mods(&sharing, work)
    }

    /// As `on_install_mods`, resolving the profile by stable `endpoint` ID so concurrent list shifts
    /// cannot target another profile.
    pub(crate) fn on_install_mods_as<T>(&self, endpoint: &str, work: impl FnOnce(&[u64]) -> T) -> Result<T, String> {
        let index = self
            .config()
            .servers
            .iter()
            .position(|server| !endpoint.is_empty() && server.endpoint == endpoint)
            .ok_or_else(|| LIST_CHANGED.to_string())?;
        let sharing = self.hold_sharing_until_dropped(index)?;
        if self.config().servers.get(index).is_none_or(|server| server.endpoint != endpoint) {
            return Err(LIST_CHANGED.to_string());
        }
        self.on_held_install_mods(&sharing, work)
    }

    /// As `on_install_mods`, for a caller already holding the other servers on the install, as an update does.
    pub(super) fn on_held_install_mods<T>(&self, held: &[usize], work: impl FnOnce(&[u64]) -> T) -> Result<T, String> {
        // Copied out first, as working out a launch line can look at the disk.
        let others: Vec<Server> = {
            let config = self.config();
            held.iter().filter_map(|i| config.servers.get(*i).cloned()).collect()
        };
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let keep: Vec<u64> = others.iter().flat_map(mods::needed_mods).collect();
            work(&keep)
        }))
        .map_err(|_| "The task stopped unexpectedly".to_string())
    }

    /// As `hold_all`, for servers found by index and `endpoint` id a moment ago. Removing a server shifts the
    /// ones after it, so each must still be at its index, checked under the locks a removal takes, in its order.
    pub(super) fn hold_listed(&self, servers: &[(usize, String)]) -> bool {
        let config = self.config();
        let mut live = self.live();
        let ready = |(i, id): &(usize, String)| {
            config.servers.get(*i).is_some_and(|s| s.endpoint == *id)
                && live.get(*i).is_some_and(|l| l.state == State::Stopped && l.free_of_file_work())
        };
        if !servers.iter().all(ready) {
            return false;
        }
        for (i, _) in servers {
            live[*i].state = State::Busy;
        }
        true
    }

    /// Gives back servers held by `hold_all`.
    pub(crate) fn release_all(&self, indexes: &[usize]) {
        let mut live = self.live();
        for i in indexes {
            if let Some(entry) = live.get_mut(*i).filter(|entry| entry.state == State::Busy) {
                entry.state = State::Stopped;
            }
        }
    }
}
