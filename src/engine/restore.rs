//! Host-owned backup restore, undo-restore, and backup player search workflows.
use super::*;
use crate::backup::{self, Pick, Targets};
use crate::config::{HistoryEntry, QueuedEdits};

/// Operator keys have their own grants. Legacy web callers share the per-server
/// and risky-action controls with the pipe, without requiring the CLI to be on.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum RecoveryAccess {
    Direct,
    Legacy,
    Pipe,
}

impl RecoveryAccess {
    pub(crate) fn host(tool_controls: bool) -> Self {
        if tool_controls {
            Self::Legacy
        } else {
            Self::Direct
        }
    }
}

/// Handle to a host-owned restore or undo-restore job.
/// Dropping this handle disconnects the client without cancelling the host job.
pub(crate) struct RestoreHandle {
    pub(crate) done: Arc<AtomicBool>,
    result: mpsc::Receiver<Result<String, String>>,
}

impl RestoreHandle {
    pub(crate) fn try_result(&self) -> Option<Result<String, String>> {
        match self.result.try_recv() {
            Ok(outcome) => Some(outcome),
            Err(mpsc::TryRecvError::Empty) => None,
            Err(mpsc::TryRecvError::Disconnected) => Some(Err("The restore stopped unexpectedly".into())),
        }
    }

    #[cfg(test)]
    pub(crate) fn wait(self) -> Result<String, String> {
        self.result
            .recv()
            .unwrap_or_else(|_| Err("The restore stopped unexpectedly".into()))
    }
}

/// Handle to an in-flight host-owned backup player search.
/// Dropping this handle cancels the search at the next archive.
pub(crate) struct BackupSearch {
    found: mpsc::Receiver<backup::Search>,
    stop: Arc<AtomicBool>,
}

impl BackupSearch {
    #[cfg(test)]
    pub(crate) fn from_parts(found: mpsc::Receiver<backup::Search>, stop: Arc<AtomicBool>) -> Self {
        Self { found, stop }
    }

    #[cfg_attr(not(feature = "desktop"), allow(dead_code))]
    pub(crate) fn try_recv(&self) -> Result<backup::Search, mpsc::TryRecvError> {
        self.found.try_recv()
    }

    pub(crate) fn recv_timeout(&self, timeout: Duration) -> Result<backup::Search, mpsc::RecvTimeoutError> {
        self.found.recv_timeout(timeout)
    }

    pub(crate) fn cancel(&self) {
        self.stop.store(true, Ordering::Relaxed);
    }

    #[cfg(test)]
    pub(crate) fn recv(self) -> Result<backup::Search, mpsc::RecvError> {
        self.found.recv()
    }
}

impl Drop for BackupSearch {
    fn drop(&mut self) {
        self.cancel();
    }
}

struct RestoreHold {
    engine: Arc<Engine>,
    endpoint: String,
    done: Arc<AtomicBool>,
}

impl Drop for RestoreHold {
    fn drop(&mut self) {
        let mut restores = lock(&self.engine.restores);
        if restores.get(&self.endpoint).is_some_and(|held| Arc::ptr_eq(held, &self.done)) {
            restores.remove(&self.endpoint);
        }
        drop(restores);
        self.done.store(true, Ordering::Release);
    }
}

struct SearchHold {
    engine: Arc<Engine>,
    endpoint: String,
    token: u64,
}

impl Drop for SearchHold {
    fn drop(&mut self) {
        let mut searches = lock(&self.engine.backup_searches);
        let remove_entry = searches.get_mut(&self.endpoint).is_some_and(|active| {
            active.remove(&self.token);
            active.is_empty()
        });
        if remove_entry {
            searches.remove(&self.endpoint);
        }
    }
}

fn plural(count: usize, word: &str) -> String {
    format!("{count} {word}{}", if count == 1 { "" } else { "s" })
}

/// Tribes stay in the running world's memory, but these two are only read when they're needed.
pub(crate) fn safe_while_running(file: &str) -> bool {
    !file.contains(['/', '\\']) && (file.ends_with(".arkprofile") || file.ends_with(".arktributetribe"))
}

pub(crate) const PLAYER_ONLINE: &str =
    "This player is online. Restoring their profile now would crash the server. Wait until they have logged out, or stop the server first.";

impl Engine {
    /// Whether the profile `file` belongs to a player on the server at `index` now.
    pub(crate) fn player_online(&self, index: usize, file: &str) -> bool {
        let id = file.split('.').next().unwrap_or_default();
        self.live()
            .get(index)
            .is_some_and(|live| live.players.iter().any(|p| p.id.eq_ignore_ascii_case(id)))
    }
}

/// What a restore says it did, and what Undo can put back: the files it replaced, never the mod list.
/// With no files restored, an older restore's undo is kept, so Undo isn't offered for this one.
pub(crate) fn restored_message(files: usize, mod_list: bool) -> String {
    let undo = match (files, mod_list) {
        (0, false) => "",
        (0, true) => " Undo can't bring back the old mod list.",
        (_, false) => " You can undo this from the Backups page.",
        (_, true) => " You can undo the files from the Backups page, but not the mod list.",
    };
    format!(
        "Restored {}{}.{undo}",
        plural(files, "file"),
        if mod_list { " and the mod list" } else { "" }
    )
}

/// What a player or tribe file in a backup is, in words.
pub(crate) fn found_label(file: &str, history: &[HistoryEntry]) -> String {
    let id = file.rsplit('/').next().unwrap_or(file).split('.').next().unwrap_or(file);
    let who = history
        .iter()
        .find(|h| h.id.eq_ignore_ascii_case(id))
        .map_or(id, |h| h.name.as_str());
    let kind = if file.ends_with(".arkprofile") {
        "Player"
    } else if file.ends_with(".arktribe") {
        "Tribe"
    } else {
        "Uploads"
    };
    format!("{kind}: {who}")
}

/// IDs to look for: what was typed, and the IDs of anyone in the history with that name.
pub(crate) fn search_words(term: &str, history: &[HistoryEntry]) -> Vec<String> {
    let term = term.trim().to_lowercase();
    let named = |h: &&HistoryEntry| h.name.to_lowercase().contains(&term) || h.profile.to_lowercase().contains(&term);
    let mut words: Vec<String> = history.iter().filter(named).map(|h| h.id.to_lowercase()).collect();
    words.push(term);
    words.retain(|word| !word.is_empty());
    words.sort_unstable();
    words.dedup();
    words
}

/// Keeps what a restore dropped from the edits waiting for the next start, for its Undo. A restore that put back
/// no files leaves an earlier undo in place, so what that one set aside is kept too; any other makes a new undo.
pub(crate) fn keep_set_aside(targets: &Targets, taken: QueuedEdits, restored: usize) -> io::Result<()> {
    let path = targets.queue_note();
    let archive = targets.undo_identity()?;
    let mut note = if restored == 0 {
        QueuedEdits::load_for(&path, &archive)?
    } else {
        QueuedEdits::default()
    };
    note.extend(taken);
    note.archive = archive;
    note.store(&path)
}

/// Run under the restore reservation after Undo is durable but before changing any live file.
/// Exclude other saves until the note is safe and the queue has committed or been put back.
pub(crate) fn set_aside_waiting(engine: &Engine, endpoint: &str, targets: &Targets, settings: &[&str], count: usize) -> io::Result<()> {
    let turn = lock(&engine.save_lock);
    let waiting = engine.take_waiting_for_endpoint(endpoint, settings);
    if waiting.is_empty() {
        return Ok(());
    }
    let saved = engine
        .check_saving_enabled()
        .and_then(|()| keep_set_aside(targets, waiting.clone(), count))
        .and_then(|()| engine.save_in_turn(&turn)?.require_persisted());
    if let Err(error) = saved {
        engine.put_waiting_back(endpoint, waiting)?;
        return Err(io::Error::other(format!(
            "The Hub couldn't save the waiting changes for Undo ({error}). No server files were replaced. Check that settings can be saved, then retry the restore."
        )));
    }
    Ok(())
}

/// Undoes the server's last restore, resolved by permanent endpoint. It runs held, from the server as it is now,
/// so a copy or a move undoes in its own folder.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn undo_last_restore(engine: &Engine, endpoint: &str) -> Result<String, String> {
    let server = engine.server_by_endpoint(endpoint).ok_or("That server is gone")?;
    let targets = engine.restore_targets(&server);
    undo_last_restore_with_targets(engine, endpoint, &targets)
}

fn undo_last_restore_with_targets(engine: &Engine, endpoint: &str, targets: &Targets) -> Result<String, String> {
    // The restore set aside edits waiting for the next start in the settings files it replaced, which the undo
    // archive can't hold as they were never on disk. They come back with the files. The note is read first, as the
    // undo can only be done once: if the note can't be trusted, nothing is touched and the note stays.
    let note = targets.queue_note();
    let waiting = if backup::can_undo(targets) {
        targets
            .undo_identity()
            .and_then(|archive| QueuedEdits::load_for(&note, &archive))
            .map_err(|e| {
                format!(
                    "Undo wasn't done, as the changes that were waiting for the next start couldn't be read back: {e}. Delete {} to undo without them.",
                    note.display()
                )
            })?
    } else {
        Default::default()
    };
    let undone = backup::undo_restore(targets).map_err(|e| format!("Undo failed: {e}"))?;
    // The note goes only once the settings are saved with those edits in them, as until then they exist only in memory.
    let kept = if waiting.is_empty() {
        Ok(())
    } else {
        engine.restore_waiting_for(endpoint, waiting)
    };
    if kept.is_ok() {
        let _ = std::fs::remove_file(&note);
    }
    let world = targets.saves.join(format!("{}.ark", targets.map));
    if let Some(server) = engine
        .server_by_endpoint(endpoint)
        .filter(|_| undone.iter().any(|path| same_folder(path, &world)))
    {
        engine.accept_world(&server);
    }
    // Only server settings this undo put back are applied, never ones an earlier restore left staged.
    if undone.contains(&targets.staged_settings()) {
        engine.apply_restored_settings_for(endpoint)?;
    }
    let unsaved = kept.err().map_or_else(String::new, |e| {
        format!(
            ". The changes that were waiting for the next start are back, but the settings couldn't be saved with them ({e}), so they are also kept in {}",
            note.display()
        )
    });
    Ok(format!("Put back {}{unsaved}", plural(undone.len(), "file")))
}

fn restore_backup(
    engine: &Arc<Engine>,
    endpoint: &str,
    path: &Path,
    pick: Pick,
    allow_other: bool,
    access: RecoveryAccess,
) -> Result<String, String> {
    let allow_running = matches!(&pick, Pick::One(file) if safe_while_running(file));
    let held = engine.reserve_restore_as(endpoint, Some(&pick), allow_running, access)?;
    let targets = &held.targets;
    let folder = held.server.backups_dir();
    if !path.parent().is_some_and(|parent| same_folder(parent, &folder))
        || !fs::symlink_metadata(path).is_ok_and(|m| m.is_file() && !m.is_symlink())
        || crate::paths::ensure_inside(path, &folder).is_err()
    {
        return Err("That archive is not in this server's current backup folder. Refresh the list and try again.".into());
    }
    if !allow_other && backup::archive_owner(path).map_err(|e| e.to_string())?.as_deref() != Some(held.server.endpoint.as_str()) {
        return Err(
            "This backup was made by another server or has no recorded owner. Confirm that you want to use it on this server.".into(),
        );
    }
    // A mod list that can't be read stops the restore before anything changes, rather than
    // quietly bringing back the mod data without it.
    let mods = if matches!(pick, Pick::ModData) {
        backup::mod_list(path).map_err(|e| format!("Restore failed: the saved mod list couldn't be read: {e}"))?
    } else {
        None
    };
    if mods.is_some() && engine.config().no_save {
        return Err("The mod list cannot be saved while settings are read-only. No files were restored.".into());
    }
    let setup = pick == Pick::ServerSetup;
    if setup {
        engine.stage_settings_for(&held.server.endpoint)?;
    }
    let restored = backup::restore_owned_with(path, targets, &pick, allow_other, |settings, count| {
        set_aside_waiting(engine, &held.server.endpoint, targets, settings, count)
    });
    if matches!(pick, Pick::World | Pick::Everything) && restored.as_ref().is_ok_and(|count| *count > 0) {
        engine.accept_world(&held.server);
    }
    if setup && restored.as_ref().is_ok_and(|count| *count > 0) {
        engine.apply_restored_settings_for(&held.server.endpoint)?;
    }
    let mod_list = mods.is_some();
    if let (Ok(count), Some(mut mods)) = (&restored, mods) {
        let mut ids = std::collections::HashSet::new();
        mods.retain(|id| ids.insert(*id));
        engine
            .commit_mod_edit(
                |config, _| {
                    if config.no_save {
                        return Err("Settings are read-only.".to_string());
                    }
                    let stored = config
                        .servers
                        .iter_mut()
                        .find(|s| s.endpoint == held.server.endpoint)
                        .ok_or(LIST_MOVED)?;
                    // ID-only archives keep local flags for retained mods. New IDs start clean.
                    let retained = stored
                        .mods
                        .iter()
                        .copied()
                        .filter(|id| ids.contains(id))
                        .collect::<std::collections::HashSet<_>>();
                    stored.mod_names.retain(|id, _| retained.contains(id));
                    stored.disabled_mods.retain(|id| retained.contains(id));
                    stored.dev_mods.retain(|id| retained.contains(id));
                    stored.passive_mods.retain(|id| retained.contains(id));
                    stored.mods = mods;
                    Ok(())
                },
                |message| message,
            )
            .map_err(|message: String| {
                if *count == 0 {
                    format!("The mod list could not be saved. The previous list is unchanged. {message}")
                } else {
                    format!("Restored {count} files, but the mod list could not be saved. The previous list is unchanged. {message}")
                }
            })?;
    }
    let count = restored.map_err(|e| format!("Restore failed: {e}"))?;
    if count == 0 && !mod_list {
        return Err("Nothing in the backup matched the selected restore".into());
    }
    Ok(restored_message(count, mod_list))
}

impl Engine {
    fn begin_restore(self: &Arc<Self>, endpoint: &str) -> Result<(RestoreHold, Server), String> {
        if endpoint.is_empty() {
            return Err(LIST_MOVED.into());
        }
        let server = self.server_by_endpoint(endpoint).ok_or(LIST_MOVED)?;
        let mut restores = lock(&self.restores);
        if restores.contains_key(endpoint) {
            return Err("Wait for the current restore to finish".into());
        }
        let done = Arc::new(AtomicBool::new(false));
        restores.insert(endpoint.to_string(), done.clone());
        Ok((
            RestoreHold {
                engine: self.clone(),
                endpoint: endpoint.to_string(),
                done,
            },
            server,
        ))
    }

    fn spawn_restore_job(
        self: &Arc<Self>,
        endpoint: &str,
        work: impl FnOnce(&Arc<Self>, &Server) -> Result<String, String> + Send + 'static,
    ) -> Result<RestoreHandle, String> {
        let (hold, server) = self.begin_restore(endpoint)?;
        let done = hold.done.clone();
        let (tx, result) = mpsc::channel();
        let engine = self.clone();
        thread::Builder::new()
            .name("restore".into())
            .spawn(move || {
                let hold = hold;
                let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| work(&engine, &server)))
                    .unwrap_or_else(|_| Err("The restore stopped unexpectedly".into()));
                match &outcome {
                    Ok(message) => engine.toast_only_with(crate::notices::Tone::Good, message.clone()),
                    Err(why) => {
                        let target = engine.server_by_endpoint(&server.endpoint).unwrap_or_else(|| server.clone());
                        engine.notify(Some(&target), crate::notices::Tone::Bad, why);
                        engine.toast_only_with(crate::notices::Tone::Bad, why.clone());
                    }
                }
                drop(hold);
                let _ = tx.send(outcome);
            })
            .map_err(|error| format!("Could not start the restore: {error}"))?;
        Ok(RestoreHandle { done, result })
    }

    fn backup_profile_for(&self, endpoint: &str) -> Result<Server, String> {
        if endpoint.is_empty() {
            return Err(LIST_MOVED.into());
        }
        let config = self.config();
        let live = self.live();
        let index = config.servers.iter().position(|s| s.endpoint == endpoint).ok_or(LIST_MOVED)?;
        let server = &config.servers[index];
        let entry = live.get(index).ok_or(LIST_MOVED)?;
        Ok(active_data_profile(server, entry)?.unwrap_or_else(|| server.clone()))
    }

    /// Whether a host-owned restore or undo-restore is running for `endpoint`, or for any server when `None`.
    pub(crate) fn restore_running(&self, endpoint: Option<&str>) -> bool {
        let restores = lock(&self.restores);
        match endpoint {
            Some(endpoint) => restores.contains_key(endpoint),
            None => !restores.is_empty(),
        }
    }

    /// Starts a backup restore on the host for `endpoint`. Dropping the returned handle disconnects
    /// without cancelling the host job.
    pub(crate) fn start_restore_as(
        self: &Arc<Self>,
        endpoint: &str,
        path: PathBuf,
        pick: Pick,
        allow_other: bool,
        access: RecoveryAccess,
    ) -> Result<RestoreHandle, String> {
        self.spawn_restore_job(endpoint, move |engine, server| {
            restore_backup(engine, &server.endpoint, &path, pick, allow_other, access)
        })
    }

    /// Starts an undo-restore on the host for `endpoint`. Dropping the returned handle disconnects
    /// without cancelling the host job.
    pub(crate) fn start_undo_restore_as(self: &Arc<Self>, endpoint: &str, access: RecoveryAccess) -> Result<RestoreHandle, String> {
        self.spawn_restore_job(endpoint, move |engine, server| {
            let held = engine.reserve_restore_as(&server.endpoint, None, false, access)?;
            undo_last_restore_with_targets(engine, &held.server.endpoint, &held.targets)
        })
    }

    #[cfg(any(test, feature = "desktop"))]
    pub(crate) fn start_restore(
        self: &Arc<Self>,
        endpoint: &str,
        path: PathBuf,
        pick: Pick,
        allow_other: bool,
    ) -> Result<RestoreHandle, String> {
        self.start_restore_as(endpoint, path, pick, allow_other, RecoveryAccess::Direct)
    }

    #[cfg(any(test, feature = "desktop"))]
    pub(crate) fn start_undo_restore(self: &Arc<Self>, endpoint: &str) -> Result<RestoreHandle, String> {
        self.start_undo_restore_as(endpoint, RecoveryAccess::Direct)
    }

    pub(crate) fn start_restore_task(
        self: &Arc<Self>,
        endpoint: &str,
        work: impl FnOnce(&Arc<Self>, &Server) -> Result<String, String> + Send + 'static,
    ) -> Result<RestoreHandle, String> {
        self.spawn_restore_job(endpoint, work)
    }

    /// Searches a server's backups on a host worker for players or tribes matching `term`,
    /// resolved by permanent `endpoint`. Dropping the returned handle cancels the search.
    pub(crate) fn search_backups(self: &Arc<Self>, endpoint: &str, term: &str) -> Result<BackupSearch, String> {
        self.search_backups_among(endpoint, term, None)
    }

    /// Keep restricted searches in the same cancellation registry and apply the
    /// visibility snapshot before an archive can consume any of the hit limit.
    pub(crate) fn search_backups_among(
        self: &Arc<Self>,
        endpoint: &str,
        term: &str,
        permitted: Option<std::collections::HashSet<String>>,
    ) -> Result<BackupSearch, String> {
        let server = self.backup_profile_for(endpoint)?;
        let words = search_words(term, &server.history);
        let (sender, receiver) = mpsc::channel();
        let stop = Arc::new(AtomicBool::new(false));
        let token = next_scan_token();
        lock(&self.backup_searches)
            .entry(server.endpoint.clone())
            .or_default()
            .insert(token, stop.clone());
        let hold = SearchHold {
            engine: self.clone(),
            endpoint: server.endpoint.clone(),
            token,
        };
        let stopped = stop.clone();
        thread::Builder::new()
            .name("backup-search".into())
            .spawn(move || {
                let hold = hold;
                let search = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    let dir = server.backups_dir();
                    let base = backup::listing_base(&server);
                    let mut search = match permitted {
                        Some(visible) => {
                            backup::find_player_among(&dir, base, &words, &stopped, |owner| owner.is_none_or(|id| visible.contains(id)))
                        }
                        None => backup::find_player(&dir, base, &words, &stopped),
                    };
                    for item in &mut search.found {
                        item.who = found_label(&item.file, &server.history);
                    }
                    search
                }));
                drop(hold);
                if let Ok(search) = search {
                    let _ = sender.send(search);
                }
            })
            .map_err(|error| format!("Could not start the backup search: {error}"))?;
        Ok(BackupSearch { found: receiver, stop })
    }

    /// Whether a backup player search is currently running on the host for `endpoint`.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn backup_search_running(&self, endpoint: &str) -> bool {
        lock(&self.backup_searches).get(endpoint).is_some_and(|active| !active.is_empty())
    }

    /// Signals any active backup player searches for `endpoint` to stop at the next archive.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn cancel_backup_searches(&self, endpoint: &str) {
        if let Some(active) = lock(&self.backup_searches).get(endpoint) {
            for stop in active.values() {
                stop.store(true, Ordering::Relaxed);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::paths::{own_dir, OwnDir};

    fn make_server(root: &Path, id: &str, map: &str) -> Server {
        Server {
            name: format!("Server {id}"),
            endpoint: id.into(),
            map: map.into(),
            folder: root.join(id).to_string_lossy().into_owned(),
            ..Server::default()
        }
    }

    fn wait_until(done: impl Fn() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(60);
        while !done() {
            assert!(Instant::now() < deadline, "timed out waiting for host job");
            thread::sleep(Duration::from_millis(10));
        }
    }

    fn make_backup_zip(server: &Server, name: &str, files: &[(&str, &[u8])]) -> PathBuf {
        let dir = server.backups_dir();
        fs::create_dir_all(&dir).unwrap();
        let archive = dir.join(name);
        backup::zip_of(
            &archive,
            files.iter().copied(),
            Some(format!("ArkServerHub backup v1 owner={}", server.endpoint)),
            zip::write::SimpleFileOptions::default(),
        );
        archive
    }

    #[test]
    fn restoring_one_ini_preserves_other_queues_on_disk_and_undo() {
        let root = own_dir("restore-shared-queues");
        let mut alpha = make_server(&root, "alpha", "TheIsland_WP");
        let mut beta = make_server(&root, "beta", "Ragnarok_WP");
        beta.folder = alpha.folder.clone();
        let mut other = make_server(&root, "other", "TheIsland_WP");
        for server in [&mut alpha, &mut beta, &mut other] {
            server.pending_ini = vec![["Game.ini".into(), "S".into(), "Name".into(), server.endpoint.clone()]];
            server.pending_files = vec![["GameUserSettings.ini".into(), "[S]\nRate=8\n".into()]];
        }
        let archive = make_backup_zip(
            &alpha,
            "TheIsland_WP_01.01.2026_00.00.00.zip",
            &[("Game.ini", b"[S]\nRate=2\n"), ("GameUserSettings.ini", b"[S]\nRate=3\n")],
        );
        let servers = vec![alpha, beta, other];
        let settings = root.join("app").join("config.json");
        let engine = Engine::new(
            Config {
                servers: servers.clone(),
                ..Default::default()
            },
            false,
        );
        engine.use_test_settings_target(&settings);
        engine.try_save().unwrap();
        engine
            .start_restore("alpha", archive, Pick::One("Game.ini".into()), false)
            .unwrap()
            .wait()
            .unwrap();
        let saved = Config::read_for_test(&settings);
        assert_eq!(saved.servers.len(), 3);
        for (index, server) in saved.servers.iter().enumerate() {
            assert_eq!(server.pending_files, servers[index].pending_files);
            if index == 2 {
                assert_eq!(server.pending_ini, servers[index].pending_ini);
            } else {
                assert!(server.pending_ini.is_empty());
            }
        }
        engine.start_undo_restore("alpha").unwrap().wait().unwrap();
        let saved = Config::read_for_test(&settings);
        for (server, original) in saved.servers.iter().zip(&servers) {
            assert_eq!(server.pending_files, original.pending_files);
            assert_eq!(server.pending_ini, original.pending_ini);
        }
    }

    #[test]
    fn restore_waits_for_persistence_and_survives_reopen_retry_start_and_undo() {
        for disabled in [false, true] {
            let root = own_dir(if disabled { "restore-read-only" } else { "restore-save-failure" });
            let mut server = make_server(&root, "alpha", "TheIsland_WP");
            let waiting = [["Game.ini".to_string(), "S".into(), "Rate".into(), "9".into()]];
            let whole = [["GameUserSettings.ini".to_string(), "[S]\nRate=8\n".into()]];
            let settings = root.join("app").join("config.json");
            let targets = Targets::of(&server);
            fs::create_dir_all(&targets.ini).unwrap();
            let game = targets.ini.join("Game.ini");
            let user = targets.ini.join("GameUserSettings.ini");
            fs::write(&game, "[S]\nRate=0\n").unwrap();
            fs::write(&user, "[S]\nRate=1\n").unwrap();
            let old = make_backup_zip(&server, "TheIsland_WP_01.01.2026_00.00.00.zip", &[("Game.ini", b"[S]\nRate=1\n")]);
            let archive = make_backup_zip(
                &server,
                "TheIsland_WP_02.01.2026_00.00.00.zip",
                &[("Game.ini", b"[S]\nRate=2\n"), ("UserGameSettings.ini", b"[S]\nRate=3\n")],
            );
            server.pending_ini = waiting.to_vec();
            let engine = Engine::new(
                Config {
                    servers: vec![server],
                    ..Default::default()
                },
                false,
            );
            engine.use_test_settings_target(&settings);
            engine.start_restore("alpha", old, Pick::Settings, false).unwrap().wait().unwrap();
            let undo = targets.undo_identity().unwrap();
            let note = fs::read(targets.queue_note()).unwrap();
            {
                let mut cfg = engine.config();
                cfg.servers[0].pending_ini = waiting.to_vec();
                cfg.servers[0].pending_files = whole.to_vec();
            }
            engine.try_save().unwrap();
            let before = fs::read(&settings).unwrap();
            engine.config().no_save = disabled;
            engine.fail_saves.store(!disabled, Ordering::SeqCst);
            let why = engine
                .start_restore("alpha", archive.clone(), Pick::Settings, false)
                .unwrap()
                .wait()
                .unwrap_err();
            assert!(why.contains("No server files were replaced"), "{why}");
            assert_eq!(engine.config().servers[0].pending_ini, waiting);
            assert_eq!(engine.config().servers[0].pending_files, whole);
            assert_eq!(fs::read(&settings).unwrap(), before);
            assert_eq!(fs::read_to_string(&game).unwrap(), "[S]\nRate=1\n");
            assert_eq!(fs::read_to_string(&user).unwrap(), "[S]\nRate=1\n");
            assert_eq!(targets.undo_identity().unwrap(), undo);
            assert_eq!(fs::read(targets.queue_note()).unwrap(), note);
            drop(engine);

            let reopen = || {
                let engine = Engine::new(Config::read_for_test(&settings), false);
                engine.use_test_settings_target(&settings);
                engine
            };
            let engine = reopen();
            assert_eq!(engine.config().servers[0].pending_ini, waiting);
            assert_eq!(engine.config().servers[0].pending_files, whole);
            engine
                .start_restore("alpha", archive, Pick::Settings, false)
                .unwrap()
                .wait()
                .unwrap();
            drop(engine);
            let engine = reopen();
            let current = engine.server(0).unwrap();
            assert!(current.pending_files.is_empty() && current.pending_ini.is_empty());
            crate::launch::apply_ini(&current, 0, 8765).unwrap();
            let rate = |file: &Path| crate::ini::get(&fs::read_to_string(file).unwrap(), "S", "Rate").unwrap();
            assert_eq!(rate(&game), "2");
            assert_eq!(rate(&user), "3");
            engine.start_undo_restore("alpha").unwrap().wait().unwrap();
            drop(engine);
            let engine = reopen();
            let original = engine.server(0).unwrap();
            assert_eq!(original.pending_ini, waiting);
            assert_eq!(original.pending_files, whole);
            assert_eq!(rate(&game), "1");
            assert_eq!(rate(&user), "1");
            crate::launch::apply_ini(&original, 0, 8765).unwrap();
            assert_eq!(rate(&game), "9");
            assert_eq!(rate(&user), "8");
        }
    }

    #[test]
    fn headless_restore_and_undo_survive_client_disconnect_and_match_desktop() {
        let root: OwnDir = own_dir("headless-restore-undo");
        let waiting = [["Game.ini".to_string(), "S".to_string(), "Rate".to_string(), "5".to_string()]];
        let mut server = make_server(&root, "alpha", "TheIsland_WP");
        server.pending_ini = waiting.to_vec();
        server.session_name = "Live Name".into();
        server.next_wipe = Some("2099-05-01".into());
        let saved_config = root.join("app").join("config.json");
        let engine = Engine::new(
            Config {
                servers: vec![server.clone()],
                no_save: false,
                ..Config::default()
            },
            false,
        );
        engine.use_test_settings_target(&saved_config);

        let targets = Targets::of(&server);
        fs::create_dir_all(&targets.saves).unwrap();
        fs::create_dir_all(&targets.ini).unwrap();
        fs::write(targets.saves.join("TheIsland_WP.ark"), b"played-world").unwrap();
        fs::write(targets.ini.join("Game.ini"), "[S]\nRate=1\n").unwrap();

        let archive = make_backup_zip(
            &server,
            "TheIsland_WP_01.01.2026_00.00.00.zip",
            &[("TheIsland_WP.ark", b"backup-world"), ("Game.ini", b"[S]\nRate=2\n")],
        );

        // Start restore on headless host and drop the client handle immediately.
        let handle = engine.start_restore(&server.endpoint, archive, Pick::Everything, false).unwrap();
        drop(handle);

        wait_until(|| !engine.restore_running(Some(&server.endpoint)) && engine.state_of(0) == Some(State::Stopped));
        assert_eq!(fs::read(targets.saves.join("TheIsland_WP.ark")).unwrap(), b"backup-world");
        assert!(engine.world_mark(&server).is_some(), "a restored world is no world lost");
        engine.config().world_marks.clear();
        assert_eq!(fs::read_to_string(targets.ini.join("Game.ini")).unwrap(), "[S]\nRate=2\n");
        assert!(engine.config().servers[0].pending_ini.is_empty());
        assert!(targets.queue_note().is_file(), "displaced edits kept in note for undo");
        assert!(backup::can_undo(&targets));
        let persisted: Config = serde_json::from_slice(&fs::read(&saved_config).unwrap()).unwrap();
        assert!(persisted.servers[0].pending_ini.is_empty());

        // Start undo-restore on headless host and drop the client handle immediately.
        let undo_handle = engine.start_undo_restore(&server.endpoint).unwrap();
        drop(undo_handle);

        wait_until(|| !engine.restore_running(Some(&server.endpoint)) && engine.state_of(0) == Some(State::Stopped));
        assert_eq!(fs::read(targets.saves.join("TheIsland_WP.ark")).unwrap(), b"played-world");
        assert!(engine.world_mark(&server).is_some(), "nor is one an undo put back");
        assert_eq!(fs::read_to_string(targets.ini.join("Game.ini")).unwrap(), "[S]\nRate=1\n");
        assert_eq!(engine.config().servers[0].pending_ini, waiting);
        assert!(!targets.queue_note().exists(), "note removed once saved");
        let persisted: Config = serde_json::from_slice(&fs::read(&saved_config).unwrap()).unwrap();
        assert_eq!(persisted.servers[0].pending_ini, waiting);

        // ServerSetup restore also persists after disconnect and keeps live next_wipe.
        let mut backed_up_setup = server.clone();
        backed_up_setup.session_name = "Old Session".into();
        backed_up_setup.next_wipe = Some("2098-01-01".into());
        let setup_json = backed_up_setup.settings_json().unwrap();
        let setup_archive = make_backup_zip(
            &server,
            "TheIsland_WP_02.01.2026_00.00.00.zip",
            &[(backup::SETTINGS_FILE, setup_json.as_bytes())],
        );
        let setup_handle = engine
            .start_restore(&server.endpoint, setup_archive, Pick::ServerSetup, false)
            .unwrap();
        drop(setup_handle);
        wait_until(|| !engine.restore_running(Some(&server.endpoint)) && engine.state_of(0) == Some(State::Stopped));
        assert_eq!(engine.config().servers[0].session_name, "Old Session");
        assert_eq!(engine.config().servers[0].next_wipe.as_deref(), Some("2099-05-01"));
        assert!(!targets.staged_settings().exists());
        let persisted: Config = serde_json::from_slice(&fs::read(&saved_config).unwrap()).unwrap();
        assert_eq!(persisted.servers[0].session_name, "Old Session");

        // Undoing the ServerSetup restore brings the live session name back after disconnect.
        let undo_setup = engine.start_undo_restore(&server.endpoint).unwrap();
        drop(undo_setup);
        wait_until(|| !engine.restore_running(Some(&server.endpoint)) && engine.state_of(0) == Some(State::Stopped));
        assert_eq!(engine.config().servers[0].session_name, "Live Name");
        let persisted: Config = serde_json::from_slice(&fs::read(&saved_config).unwrap()).unwrap();
        assert_eq!(persisted.servers[0].session_name, "Live Name");
    }

    #[test]
    fn restoring_a_mod_list_reports_persistence_failure_with_or_without_files() {
        for with_files in [false, true] {
            let root = own_dir(if with_files { "mod-restore-mixed" } else { "mod-restore-list" });
            let mut server = make_server(&root, "moddy", "TheIsland_WP");
            server.mods = vec![111];
            let engine = Engine::new(
                Config {
                    servers: vec![server.clone()],
                    no_save: false,
                    ..Config::default()
                },
                false,
            );
            let saved_config = root.join("app").join("config.json");
            engine.use_test_settings_target(&saved_config);
            engine.save();
            let mut files: Vec<(&str, &[u8])> = vec![("TheIsland_WP.mods", b"222\n")];
            if with_files {
                files.push(("SaveGames/example.sav", b"saved"));
            }
            let archive = make_backup_zip(&server, "TheIsland_WP_01.01.2026_00.00.00.zip", &files);
            engine.fail_saves.store(true, Ordering::SeqCst);
            let error = restore_backup(&engine, &server.endpoint, &archive, Pick::ModData, false, RecoveryAccess::Direct).unwrap_err();
            assert!(error.contains("mod list could not be saved"), "{error}");
            assert_eq!(error.contains("Restored 1"), with_files, "{error}");
            assert_eq!(server.save_games_dir().join("example.sav").exists(), with_files);
            assert_eq!(engine.config().servers[0].mods, vec![111]);
            let persisted: Config = serde_json::from_slice(&fs::read(&saved_config).unwrap()).unwrap();
            assert_eq!(persisted.servers[0].mods, vec![111]);
        }
    }

    #[test]
    fn headless_restore_mod_list_survives_client_disconnect_and_persists() {
        let root: OwnDir = own_dir("headless-restore-mods");
        let mut server = make_server(&root, "moddy", "TheIsland_WP");
        server.mods = vec![111, 222];
        server.disabled_mods = vec![111, 222];
        server.dev_mods = vec![111];
        server.passive_mods = vec![111];
        server.mod_names.insert(111, "Old mod".into());
        let saved_config = root.join("app").join("config.json");
        let engine = Engine::new(
            Config {
                servers: vec![server.clone()],
                no_save: false,
                ..Config::default()
            },
            false,
        );
        engine.use_test_settings_target(&saved_config);
        let archive = make_backup_zip(
            &server,
            "TheIsland_WP_01.01.2026_00.00.00.zip",
            &[("TheIsland_WP.mods", b"222\n333\n")],
        );
        let handle = engine.start_restore(&server.endpoint, archive, Pick::ModData, false).unwrap();
        drop(handle);
        wait_until(|| !engine.restore_running(Some(&server.endpoint)) && engine.state_of(0) == Some(State::Stopped));
        assert_eq!(engine.config().servers[0].mods, vec![222, 333]);
        let persisted: Config = serde_json::from_slice(&fs::read(&saved_config).unwrap()).unwrap();
        assert_eq!(persisted.servers[0].mods, vec![222, 333]);
        assert_eq!(persisted.servers[0].disabled_mods, vec![222]);
        assert!(persisted.servers[0].dev_mods.is_empty());
        assert!(persisted.servers[0].passive_mods.is_empty());
        assert!(!persisted.servers[0].mod_names.contains_key(&111));
        let toasts = lock(&engine.toasts);
        assert!(
            toasts.iter().any(|t| t.text.contains("Undo can't bring back the old mod list.")),
            "{toasts:?}"
        );
    }

    #[test]
    fn headless_backup_player_search_matches_name_id_and_profile_and_handles_cancel_and_disconnect() {
        let root: OwnDir = own_dir("headless-player-search");
        let mut server = make_server(&root, "searcher", "TheIsland_WP");
        server.history = Arc::new(vec![
            HistoryEntry {
                name: "Rex".into(),
                profile: "Chomper".into(),
                id: "0002abc".into(),
                ..HistoryEntry::default()
            },
            HistoryEntry {
                name: "Mia".into(),
                profile: "Sky".into(),
                id: "0003def".into(),
                ..HistoryEntry::default()
            },
        ]);
        let engine = Engine::new(
            Config {
                servers: vec![server.clone()],
                no_save: true,
                ..Config::default()
            },
            false,
        );
        make_backup_zip(
            &server,
            "TheIsland_WP_01.01.2026_00.00.00.zip",
            &[
                ("0002abc.arkprofile", b"profile-bytes"),
                ("0002abc.arktributetribe", b"upload-bytes"),
                ("555.arktribe", b"tribe-bytes"),
            ],
        );

        // Search by account name
        let by_name = engine.search_backups(&server.endpoint, "rex").unwrap().recv().unwrap();
        assert_eq!(by_name.found.len(), 2);
        let labels: Vec<&str> = by_name.found.iter().map(|f| f.who.as_str()).collect();
        assert!(labels.contains(&"Player: Rex") && labels.contains(&"Uploads: Rex"), "{labels:?}");

        // Search by in-game profile name
        let by_profile = engine.search_backups(&server.endpoint, "chomper").unwrap().recv().unwrap();
        assert_eq!(by_profile.found.len(), 2);

        // Search by tribe ID
        let by_id = engine.search_backups(&server.endpoint, "555").unwrap().recv().unwrap();
        assert_eq!(by_id.found.len(), 1);
        assert_eq!(by_id.found[0].who, "Tribe: 555");

        // Explicit cancellation and client disconnect clean up host tracking without panicking.
        let search = engine.search_backups(&server.endpoint, "rex").unwrap();
        search.cancel();
        drop(search);
        wait_until(|| !engine.backup_search_running(&server.endpoint));

        let search = engine.search_backups(&server.endpoint, "rex").unwrap();
        engine.cancel_backup_searches(&server.endpoint);
        drop(search);
        wait_until(|| !engine.backup_search_running(&server.endpoint));
    }

    #[test]
    fn restore_and_undo_follow_endpoint_across_index_shifts_and_removals() {
        let root: OwnDir = own_dir("restore-endpoint-shift");
        let waiting = [["Game.ini".to_string(), "S".to_string(), "Rate".to_string(), "9".to_string()]];
        let mut alpha = make_server(&root, "alpha", "TheIsland_WP");
        alpha.session_name = "Alpha Original".into();
        alpha.mods = vec![10];
        let mut beta = make_server(&root, "beta", "Ragnarok_WP");
        beta.session_name = "Beta Live".into();
        beta.mods = vec![20];
        beta.pending_ini = waiting.to_vec();

        let saved_config = root.join("app").join("config.json");
        let engine = Engine::new(
            Config {
                servers: vec![alpha.clone(), beta.clone()],
                no_save: false,
                ..Config::default()
            },
            false,
        );
        engine.use_test_settings_target(&saved_config);

        let beta_targets = Targets::of(&beta);
        fs::create_dir_all(&beta_targets.saves).unwrap();
        fs::create_dir_all(&beta_targets.ini).unwrap();
        fs::write(beta_targets.saves.join("Ragnarok_WP.ark"), b"beta-live").unwrap();
        fs::write(beta_targets.ini.join("Game.ini"), "[S]\nRate=1\n").unwrap();

        let mut beta_old = beta.clone();
        beta_old.session_name = "Beta Restored".into();
        let setup_json = beta_old.settings_json().unwrap();
        let archive = make_backup_zip(
            &beta,
            "Ragnarok_WP_01.01.2026_00.00.00.zip",
            &[
                ("Ragnarok_WP.ark", b"beta-backup"),
                ("Game.ini", b"[S]\nRate=2\n"),
                (backup::SETTINGS_FILE, setup_json.as_bytes()),
            ],
        );

        // Stage beta's settings while beta is at index 1, then remove alpha so beta shifts to index 0.
        engine.stage_settings_for("beta").unwrap();
        engine.remove_server(0).unwrap();
        assert_eq!(engine.config().servers[0].endpoint, "beta");

        // Applying staged settings by endpoint follows beta to index 0.
        engine.config().servers[0].session_name = "Changed".into();
        engine.apply_restored_settings_for("beta").unwrap();
        assert_eq!(engine.config().servers[0].session_name, "Beta Live");

        // Re-add alpha at index 0 (shifting beta back to index 1) and run restore/undo by endpoint.
        engine.config().servers.insert(0, alpha.clone());
        engine.live().insert(0, Live::default());
        assert_eq!(engine.config().servers[1].endpoint, "beta");

        // Restore beta while alpha is at index 0.
        engine
            .start_restore("beta", archive, Pick::Everything, false)
            .unwrap()
            .wait()
            .unwrap();
        assert_eq!(fs::read(beta_targets.saves.join("Ragnarok_WP.ark")).unwrap(), b"beta-backup");
        assert!(engine.config().servers[1].pending_ini.is_empty());
        assert_eq!(engine.config().servers[0].session_name, "Alpha Original");

        // Remove alpha so beta shifts to index 0 again, then undo beta's restore by endpoint!
        engine.remove_server(0).unwrap();
        engine.start_undo_restore("beta").unwrap().wait().unwrap();
        assert_eq!(fs::read(beta_targets.saves.join("Ragnarok_WP.ark")).unwrap(), b"beta-live");
        assert_eq!(engine.config().servers[0].pending_ini, waiting);

        // Removing beta makes every endpoint operation fail cleanly without touching a replacement server.
        engine.config().servers[0] = alpha.clone();
        assert!(engine.stage_settings_for("beta").is_err());
        assert!(engine.apply_restored_settings_for("beta").is_err());
        assert!(engine.restore_waiting_for("beta", QueuedEdits::default()).is_err());
        assert!(engine.start_undo_restore("beta").is_err());
        assert!(engine.search_backups("beta", "rex").is_err());
        assert_eq!(engine.config().servers[0].session_name, "Alpha Original");
    }

    #[test]
    fn duplicate_restore_on_same_endpoint_is_rejected_by_host() {
        let root: OwnDir = own_dir("restore-dup-endpoint");
        let server = make_server(&root, "alpha", "TheIsland_WP");
        let engine = Engine::new(
            Config {
                servers: vec![server.clone()],
                no_save: true,
                ..Config::default()
            },
            false,
        );
        lock(&engine.restores).insert("alpha".into(), Arc::new(AtomicBool::new(false)));
        assert!(engine.restore_running(Some("alpha")));
        assert!(engine.restore_running(None));
        assert!(engine.start_restore("alpha", root.join("missing.zip"), Pick::World, false).is_err());
        assert!(engine.start_undo_restore("alpha").is_err());
        lock(&engine.restores).remove("alpha");
        assert!(!engine.restore_running(Some("alpha")));
    }
}
