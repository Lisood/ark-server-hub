//! The ArkAPI of an install: adding, updating and removing it.
use super::*;

fn api_restart_allowed(current: &Server, original: &Server, entry: &Live, version: &str) -> bool {
    current.endpoint == original.endpoint
        && current.folder == original.folder
        && current.use_server_api
        && current.auto_update_api
        && current.auto_update
        && current.api_version == original.api_version
        && !current.api_version.eq_ignore_ascii_case(version)
        && entry.api_mode == ApiMode::Loader
        && entry.api_problem.is_none()
        && entry.api_latest.as_deref() == Some(version)
        && entry.api_failed.as_ref().is_none_or(|failed| !failed.eq_ignore_ascii_case(version))
}

fn pending_update<'a>(
    entry: &'a Live,
    cancel: &Arc<AtomicBool>,
    current: &Server,
    original: &Server,
) -> Option<&'a Arc<steam::PreparedApi>> {
    let (owner, ready) = entry.prepared_api.as_ref()?;
    (Arc::ptr_eq(owner, cancel)
        && Arc::ptr_eq(&entry.cancel, cancel)
        && !cancel.load(Ordering::Relaxed)
        && current.start_hold().is_none()
        && api_restart_allowed(current, original, entry, &ready.version))
    .then_some(ready)
}

impl Engine {
    /// Installs the newest ArkAPI next to the server program.
    pub fn install_api(self: &Arc<Self>, index: usize) {
        let Some(server) = self.server(index) else { return };
        if !self.has_folder(&server) {
            return;
        }
        if self.live().get(index).is_some_and(|l| l.state != State::Stopped) {
            self.toast("Stop the server before changing ArkAPI");
            return;
        }
        self.run_busy(index, "Installing ArkAPI", move |engine| {
            engine
                .install_api_quietly(index, &server)
                .inspect_err(|error| engine.note(index, error.clone()))
        });
    }

    pub(crate) fn prepare_api_restart(self: &Arc<Self>, index: usize, server: &Server, generation: u64, release: &steam::ApiRelease) {
        let prepared = match steam::PreparedApi::download(release).and_then(|ready| ready.bind(&server.win64())) {
            Ok(ready) => Arc::new(ready),
            Err(error) => {
                self.with_profile_live(index, server, |entry| {
                    if entry.run_generation == generation {
                        let message = format!(
                            "ArkAPI wasn't updated, and the server kept running. {}.",
                            error.trim_end_matches('.')
                        );
                        entry.note(&message);
                        entry.api_problem = Some(message);
                        entry.next_api_check = Some(Instant::now() + FAILED_UPDATE_WAIT);
                    }
                });
                return;
            }
        };
        if !self.api_update_ready(index, server) || self.session_ending() {
            return;
        }
        let after = After::ApiUpdateRestart;
        let mut replaced = None;
        self.stop_checked_at_with_token(
            index,
            Some(&server.endpoint),
            (self.countdown_minutes(self.restart_countdown(), after), None),
            "for an ArkAPI update",
            after,
            |entry, current, cancel| {
                let Some(current) = current else { return false };
                if entry.state != State::Running
                    || entry.run_generation != generation
                    || !api_restart_allowed(current, server, entry, &prepared.version)
                    || current.start_hold().is_some()
                {
                    return false;
                }
                replaced = entry.prepared_api.replace((cancel.clone(), prepared));
                true
            },
        );
        drop(replaced); // Delete any superseded ZIP outside the live lock.
    }

    pub(super) fn api_stop_ready(&self, index: usize, server: &Server, run: &RunKey, cancel: &Arc<AtomicBool>) -> bool {
        let pending = || {
            let config = self.config();
            let current = config.servers.get(index)?;
            let live = self.live();
            let entry = live.get(index)?;
            if entry.state != State::Stopping || !run.matches(entry) {
                return None;
            }
            pending_update(entry, cancel, current, server).cloned()
        };
        let Some(ready) = pending() else { return false };
        // Hashing can take time. Recheck the same stop, release and consent after all disk work.
        ready.verify().is_ok()
            && ready.check_ownership(&server.win64()).is_ok()
            && self.api_update_ready(index, server)
            && !self.session_ending()
            && pending().is_some_and(|still| Arc::ptr_eq(&ready, &still))
    }

    pub(super) fn install_api_now(&self, index: usize, server: &Server, cancel: &Arc<AtomicBool>) {
        let ready = {
            let config = self.config();
            let Some(current) = config.servers.get(index) else { return };
            if current.endpoint != server.endpoint || current.folder != server.folder {
                return;
            }
            let mut live = self.live();
            let Some(entry) = live.get_mut(index) else { return };
            if entry.state != State::Busy || !Arc::ptr_eq(&entry.cancel, cancel) || cancel.load(Ordering::Relaxed) {
                return;
            }
            if entry.prepared_api.is_none() {
                None
            } else if pending_update(entry, cancel, current, server).is_none() {
                entry.note("The prepared ArkAPI update is no longer current. Keeping the installed version.");
                return;
            } else {
                entry.prepared_api.take().map(|(_, ready)| ready)
            }
        };
        let Some(ready) = ready else {
            self.fail(
                Some(index),
                "ArkAPI install failed because the prepared update was lost. Starting with the installed version.",
            );
            return;
        };
        match self.install_api_with(index, server, |win64| ready.install(win64)) {
            Ok(message) => self.toast(message),
            Err(error) => {
                self.fail(Some(index), &error);
            }
        }
    }

    /// Whether the API could be installed if this server stopped now: not while another profile on its
    /// install is up or at work, which would refuse it once players were already off. Said once.
    pub(crate) fn api_update_ready(&self, index: usize, server: &Server) -> bool {
        const WHAT: &str = "server API wait";
        let others: Vec<usize> = self.on_install(&server.folder).into_iter().filter(|i| *i != index).collect();
        let busy: Vec<usize> = {
            let live = self.live();
            others
                .into_iter()
                .filter(|i| live.get(*i).is_some_and(|l| l.state != State::Stopped || !l.free_of_file_work()))
                .collect()
        };
        if busy.is_empty() {
            self.worked(&server.endpoint, WHAT);
            return true;
        }
        let names: Vec<String> = busy.into_iter().filter_map(|i| self.server(i).map(|s| s.name)).collect();
        self.fail_once(
            &server.endpoint,
            WHAT,
            &format!("The ArkAPI update waits, as {} uses the same install", names.join(" and ")),
        );
        false
    }

    fn install_api_quietly(&self, index: usize, server: &Server) -> Result<String, String> {
        self.install_api_with(index, server, steam::install_server_api)
    }

    /// Every other profile on the install is held meanwhile, as its API files are the ones replaced.
    pub(super) fn install_api_with(
        &self,
        index: usize,
        server: &Server,
        install: impl FnOnce(&Path) -> Result<String, String>,
    ) -> Result<String, String> {
        let held = match self.hold_install(index) {
            Ok(held) => Sharing { engine: self, held },
            // Nothing was tried, so this release is tried again later (`api_update_ready`).
            Err(error) => {
                if let Some(entry) = self.live().get_mut(index) {
                    entry.next_api_check = Some(Instant::now() + FAILED_UPDATE_WAIT);
                }
                return Err(format!("ArkAPI install failed: {error}"));
            }
        };
        let installed = if install_process(server).is_some() {
            Err("A server or loader on this install is still running".into())
        } else {
            // A panic counts as a failed install, so what comes after it still happens.
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| install(&server.win64())))
                .unwrap_or_else(|_| Err("it stopped unexpectedly".into()))
        };
        match installed {
            Ok(version) => {
                {
                    let mut config = self.config();
                    let mut live = self.live();
                    for i in std::iter::once(index).chain(held.iter().copied()) {
                        if let Some(stored) = config.servers.get_mut(i) {
                            stored.api_version.clone_from(&version);
                        }
                        if let Some(entry) = live.get_mut(i) {
                            entry.api_failed = None;
                            entry.api_problem = None;
                            entry.api_latest = Some(version.clone());
                        }
                    }
                }
                drop(held);
                self.save();
                let message = format!("ArkAPI {version} installed");
                self.note(index, message.clone());
                Ok(message)
            }
            Err(error) => {
                if let Some(entry) = self.live().get_mut(index) {
                    entry.next_api_check = Some(Instant::now() + FAILED_UPDATE_WAIT);
                    // The version last found is the one that was being installed.
                    entry.api_failed.clone_from(&entry.api_latest);
                }
                Err(format!("ArkAPI install failed: {error}"))
            }
        }
    }

    /// As `install_api` for a host route, on the server with this id: Err when it can't begin, else `done` is
    /// told whether it installed.
    pub(crate) fn install_api_as(self: &Arc<Self>, endpoint: &str, done: std::sync::mpsc::Sender<bool>) -> Result<(), String> {
        let (index, server) = {
            let config = self.config();
            let index = super::endpoint_index(&config, endpoint).ok_or("Profile not found")?;
            (index, config.servers[index].clone())
        };
        if server.folder.trim().is_empty() {
            return Err("Choose an install folder first".into());
        }
        if self.live().get(index).is_some_and(|l| l.state != State::Stopped) {
            return Err("Stop the server before changing ArkAPI".into());
        }
        let began = self.run_busy_as(index, Some(endpoint), "Installing ArkAPI", move |engine| {
            let result = engine
                .install_api_quietly(index, &server)
                .inspect_err(|error| engine.note(index, error.clone()));
            let _ = done.send(result.is_ok());
            result
        });
        if began {
            Ok(())
        } else {
            Err("Stop the server and wait for its current work to finish first".into())
        }
    }

    /// As `remove_api` for a host route, on the server with this id: `done` is told whether it was removed.
    pub(crate) fn remove_api_as(self: &Arc<Self>, endpoint: &str, done: std::sync::mpsc::Sender<bool>) -> Result<(), String> {
        let (index, server) = {
            let config = self.config();
            let index = super::endpoint_index(&config, endpoint).ok_or("Profile not found")?;
            (index, config.servers[index].clone())
        };
        let engine = self.clone();
        thread::Builder::new()
            .name("server-api-remove".into())
            .spawn(move || {
                let result = engine.remove_api_on_install(index, &server, install_process, steam::remove_server_api);
                let _ = done.send(result.is_ok());
                match result {
                    Ok(count) => engine.note(index, format!("ArkAPI removed. Disabled for {count} profile(s) on this install.")),
                    Err(error) => engine.note(index, error),
                }
            })
            .map(drop)
            .map_err(|error| format!("The removal could not start: {error}"))
    }

    /// The confirmation captures the profile and install, not just its position in the list.
    pub(crate) fn remove_api(self: &Arc<Self>, index: usize, server: Server) {
        let engine = self.clone();
        thread::spawn(move || {
            let result = engine.remove_api_on_install(index, &server, install_process, steam::remove_server_api);
            engine.toast(match result {
                Ok(count) => format!("ArkAPI removed. Disabled for {count} profile(s) on this install. The console says where its plugin data was backed up."),
                Err(error) => error,
            });
        });
    }

    pub(super) fn remove_api_on_install(
        &self,
        index: usize,
        server: &Server,
        running: impl FnOnce(&Server) -> Option<u32>,
        remove: impl FnOnce(&Path) -> io::Result<()>,
    ) -> Result<usize, String> {
        let held = self.hold_api_install(index, server, running)?;
        let win64 = server.win64();
        let _lock = if win64.is_dir() {
            let guard = crate::plugins::lock(&win64)?;
            steam::recover_server_api(&win64).map_err(|e| e.to_string())?;
            crate::plugins::recover(&win64)?;
            for name in crate::plugins::managed_names(&win64)? {
                if win64.join("ArkApi/Plugins").join(&name).try_exists().map_err(|e| e.to_string())? {
                    return Err(format!(
                        "Turn off {name} in Server plugins before removing ArkAPI. This keeps its program, settings and data."
                    ));
                }
            }
            Some(guard)
        } else {
            None
        };
        self.finish_api_removal(index, server, held, remove)
    }

    pub(crate) fn plugin_profiles(&self, win64: &Path) -> Result<Vec<String>, String> {
        // Keep large pending INI documents out of the scan. Resolve paths after releasing the config lock.
        let servers: Vec<_> = self
            .config()
            .servers
            .iter()
            .filter(|s| !s.folder.trim().is_empty())
            .map(|s| (s.name.clone(), s.win64()))
            .collect();
        let root = crate::paths::Real::of(win64).map_err(|e| e.to_string())?;
        let mut names = Vec::new();
        for (name, path) in servers {
            if crate::paths::Real::of(&path).map_err(|e| e.to_string())? == root {
                names.push(name);
            }
        }
        Ok(names)
    }

    #[cfg(feature = "desktop")]
    pub(crate) fn repair_plugins(
        &self,
        index: usize,
        expected_win64: &Path,
        profiles: &[String],
        reviewed: &str,
    ) -> Result<String, String> {
        use crate::plugins;
        let server = self.server(index).ok_or(LIST_MOVED)?;
        if !cfg!(windows) || server.folder.trim().is_empty() || server.win64() != expected_win64 {
            return Err(LIST_MOVED.into());
        }
        let _held = self.hold_api_install(index, &server, install_process)?;
        let _lock = plugins::lock(expected_win64)?;
        if self.plugin_profiles(expected_win64)? != profiles
            || install_process(&server).is_some()
            || plugins::pending_recovery(expected_win64)?.as_deref() != Some(reviewed)
        {
            return Err(
                "The installation, running processes or recovery record changed. Scan again and check every server that uses this folder."
                    .into(),
            );
        }
        steam::recover_server_api(expected_win64).map_err(|e| e.to_string())?;
        plugins::recover(expected_win64)?;
        Ok("Recovered the interrupted plugin change. Check Plugins and History before starting the server.".into())
    }

    #[cfg(feature = "desktop")]
    pub(crate) fn rebind_plugin_store(
        &self,
        index: usize,
        endpoint: &str,
        root: &Path,
        reviewed: Option<&crate::plugins::rebind::Review>,
    ) -> Result<crate::plugins::rebind::Review, String> {
        use crate::plugins;
        self.refuse_on_client_copy()?;
        let server = self.server(index).ok_or(LIST_MOVED)?;
        if !cfg!(windows) || server.endpoint != endpoint || server.folder.trim().is_empty() || server.win64() != root {
            return Err(LIST_MOVED.into());
        }
        let held = self.hold_api_install(index, &server, install_process)?;
        let _lock = plugins::lock(root)?;
        let profiles = || {
            let config = self.config();
            held.iter()
                .map(|&i| {
                    let profile = config.servers.get(i).ok_or(LIST_MOVED)?;
                    Ok((profile.endpoint.clone(), profile.name.clone(), profile.folder.clone()))
                })
                .collect::<Result<Vec<_>, String>>()
        };
        let before = profiles()?;
        let plan = plugins::rebind::inspect(root, before.clone())?;
        if profiles()? != before || install_process(&server).is_some() {
            return Err("The profiles or running processes changed. Stop all servers and review the restored installation again.".into());
        }
        plan.finish(root, reviewed)
    }

    pub(crate) fn commit_plugin(
        &self,
        index: usize,
        expected_win64: &Path,
        revision: &str,
        action: &crate::plugins::Action,
    ) -> Result<String, String> {
        use crate::plugins::Action;
        if !cfg!(windows) {
            return Err("Server plugins require a local Windows install".into());
        }
        let server = self.server(index).ok_or(LIST_MOVED)?;
        if server.folder.trim().is_empty() || server.win64() != expected_win64 {
            return Err(LIST_MOVED.into());
        }
        let stage = matches!(action, Action::StageConfig { .. } | Action::DiscardConfig { .. });
        let _held = if stage {
            None
        } else {
            Some(self.hold_api_install(index, &server, install_process)?)
        };
        self.commit_held_plugin(index, &server, revision, action)
    }

    pub(super) fn commit_held_plugin(
        &self,
        index: usize,
        server: &Server,
        revision: &str,
        action: &crate::plugins::Action,
    ) -> Result<String, String> {
        use crate::plugins::{self, Action};
        let root = server.win64();
        let expected_win64 = root.as_path();
        let stage = matches!(action, Action::StageConfig { .. } | Action::DiscardConfig { .. });
        let _lock = plugins::lock(expected_win64)?;
        if !self
            .server(index)
            .is_some_and(|s| s.endpoint == server.endpoint && s.win64() == expected_win64 && s.api_version == server.api_version)
        {
            return Err(LIST_MOVED.into());
        }
        if !stage {
            if install_process(server).is_some() {
                return Err("Stop the server and its ArkAPI loader first".into());
            }
            steam::recover_server_api(expected_win64).map_err(|e| e.to_string())?;
            plugins::recover(expected_win64)?;
        }
        if let Action::Install { sha256, .. } = action {
            crate::plugin_feed::allow_digest(sha256)?;
        }
        plugins::apply(expected_win64, &server.api_version, revision, action)
    }

    fn hold_api_install(&self, index: usize, server: &Server, running: impl FnOnce(&Server) -> Option<u32>) -> Result<Sharing<'_>, String> {
        if server.folder.trim().is_empty() {
            return Err("Choose an install folder first".into());
        }
        let snapshot: Vec<_> = self
            .config()
            .servers
            .iter()
            .map(|s| (s.endpoint.clone(), s.folder.clone()))
            .collect();
        if snapshot
            .get(index)
            .is_none_or(|(id, folder)| *id != server.endpoint || *folder != server.folder)
        {
            return Err(LIST_MOVED.into());
        }
        // Both the install root and the Win64 directory can be shared through an alias.
        let resolve =
            |path: &Path| crate::paths::Real::of(path).map_err(|e| format!("Could not verify the install at {}: {e}", path.display()));
        let root = resolve(Path::new(&server.folder))?;
        let binaries = resolve(&server.win64())?;
        let mut indexes = vec![index];
        for (i, (_, folder)) in snapshot
            .iter()
            .enumerate()
            .filter(|(i, (_, folder))| *i != index && !folder.trim().is_empty())
        {
            let sibling = Server {
                folder: folder.clone(),
                ..Server::default()
            };
            if resolve(Path::new(folder))? == root || resolve(&sibling.win64())? == binaries {
                indexes.push(i);
            }
        }
        let held = {
            let config = self.config();
            if !config
                .servers
                .iter()
                .map(|s| (&s.endpoint, &s.folder))
                .eq(snapshot.iter().map(|(id, folder)| (id, folder)))
            {
                return Err(LIST_MOVED.into());
            }
            if !self.hold_all(&indexes) {
                return Err(
                    "Stop every profile on this install and wait for its current work to finish before changing ArkAPI or plugins".into(),
                );
            }
            Sharing {
                engine: self,
                held: indexes,
            }
        };
        if running(server).is_some() {
            return Err("An unmanaged server or loader on this install is still running. Stop it before changing ArkAPI or plugins".into());
        }
        Ok(held)
    }

    fn finish_api_removal(
        &self,
        index: usize,
        server: &Server,
        held: Sharing<'_>,
        remove: impl FnOnce(&Path) -> io::Result<()>,
    ) -> Result<usize, String> {
        // What the plugins keep there (settings, and databases such as shop points) goes with it, so it's backed up
        // first, or nothing is removed. Not pruned, as someone may want it back much later.
        let mut kept = Vec::new();
        let plugins = server.win64().join("ArkApi");
        if plugins
            .try_exists()
            .map_err(|error| format!("The plugins' folder couldn't be checked, so nothing was removed: {error}"))?
        {
            let recovery = server.backups_dir().join(backup::IMPORT_FOLDER);
            let inside = crate::paths::Real::of(&recovery)
                .and_then(|target| Ok(target.within(&crate::paths::Real::of(&plugins)?)))
                .map_err(|error| format!("The backup folder couldn't be checked, so nothing was removed: {error}"))?;
            if inside {
                return Err(
                    "Choose a backup folder outside ArkApi first. The current folder would be deleted, so nothing was removed.".into(),
                );
            }
            files_under(&plugins, &mut kept)
                .map_err(|error| format!("The plugins' files couldn't be listed, so nothing was removed: {error}"))?;
            kept.retain(|path| {
                !["dll", "pdb"]
                    .iter()
                    .any(|ext| path.extension().is_some_and(|found| found.eq_ignore_ascii_case(ext)))
            });
        }
        if !kept.is_empty() {
            let zip = backup::create_plugins(Path::new(&server.folder), &kept, &server.backups_dir())
                .map_err(|error| format!("The plugins' settings and data couldn't be backed up, so nothing was removed: {error}"))?;
            self.note(
                index,
                format!("ArkAPI's plugin settings and data were backed up to {}", zip.display()),
            );
        }
        let turn = lock(&self.save_lock);
        let original = {
            let mut config = self.config();
            held.iter()
                .map(|&i| {
                    let stored = &mut config.servers[i];
                    let old = (
                        i,
                        stored.use_server_api,
                        stored.auto_update_api,
                        std::mem::take(&mut stored.api_cache_fallback),
                        std::mem::take(&mut stored.api_version),
                    );
                    stored.use_server_api = false;
                    stored.auto_update_api = false;
                    old
                })
                .collect::<Vec<_>>()
        };
        // Persist the switch before removing files. If deletion only partly succeeds, leaving
        // the loader disabled is safer than starting or auto-updating a broken API install.
        if let Err(error) = self.save_in_turn(&turn).and_then(crate::config::SaveOutcome::require_persisted) {
            let mut config = self.config();
            for (i, use_api, auto_update, fallback, version) in original {
                let stored = &mut config.servers[i];
                stored.use_server_api = use_api;
                stored.auto_update_api = auto_update;
                stored.api_cache_fallback = fallback;
                stored.api_version = version;
            }
            return Err(format!("Could not save the launch settings; no ArkAPI files were removed: {error}"));
        }
        drop(turn);
        remove(&server.win64()).map_err(|error| format!("Could not fully remove ArkAPI, so Load plugins stays off: {error}"))?;
        Ok(held.len())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(windows)]
    #[test]
    fn prepared_api_is_bound_to_the_reserved_stop_and_current_profile() {
        let server = Server {
            endpoint: "api-owner".into(),
            auto_update: true,
            auto_update_api: true,
            use_server_api: true,
            ..Server::default()
        };
        let owner = Arc::new(AtomicBool::new(false));
        let other = Arc::new(AtomicBool::new(false));
        let mut entry = Live {
            api_mode: ApiMode::Loader,
            api_latest: Some("2.11".into()),
            prepared_api: Some((owner.clone(), Arc::new(steam::PreparedApi::test_update()))),
            cancel: owner.clone(),
            ..Live::default()
        };
        assert!(pending_update(&entry, &owner, &server, &server).is_some());
        let mut changed = server.clone();
        changed.auto_update_api = false;
        assert!(pending_update(&entry, &owner, &changed, &server).is_none());
        changed = server.clone();
        changed.folder.push_str("other");
        assert!(pending_update(&entry, &owner, &changed, &server).is_none());
        entry.cancel = other.clone();
        assert!(pending_update(&entry, &owner, &server, &server).is_none());
        assert!(pending_update(&entry, &other, &server, &server).is_none());
        entry.cancel = owner.clone();
        owner.store(true, Ordering::Relaxed);
        assert!(pending_update(&entry, &owner, &server, &server).is_none());
    }

    #[test]
    fn api_update_restart_needs_a_current_loader_run_and_fresh_release() {
        let server = Server {
            auto_update: true,
            auto_update_api: true,
            use_server_api: true,
            ..Server::default()
        };
        let mut live = Live {
            api_mode: ApiMode::Loader,
            api_latest: Some("2.11".into()),
            ..Live::default()
        };
        let allowed = |s: &Server, entry: &Live| api_restart_allowed(s, &server, entry, "2.11");
        assert!(allowed(&server, &live));
        let mut changed = server.clone();
        changed.auto_update_api = false;
        assert!(!allowed(&changed, &live));
        for mode in [ApiMode::Bypassed, ApiMode::Direct, ApiMode::Unknown] {
            live.api_mode = mode;
            assert!(!allowed(&server, &live));
        }
        live.api_mode = ApiMode::Loader;
        live.api_problem = Some("offline".into());
        assert!(!allowed(&server, &live));
        live.api_problem = None;
        live.api_latest = Some("2.12".into());
        assert!(!allowed(&server, &live));
    }
}
