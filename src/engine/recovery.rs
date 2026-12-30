//! Physical file admission for recovery jobs. Settings are sampled under the engine locks; disk
//! lookups happen outside them. A reservation stays alive through the last write or removal.
use super::restore::RecoveryAccess;
use super::*;
use crate::paths::{self, FileId, Real};

/// A same-volume rename cannot be atomic with the settings write. Record enough to reconcile
/// either interruption order without moving an unrelated folder or replacing anything.
#[derive(serde::Serialize, serde::Deserialize)]
pub(super) struct FolderMove {
    endpoint: String,
    from: String,
    to: String,
    from_name: PathBuf,
    to_name: PathBuf,
    install: FileId,
}

const MOVE_RECORD_LIMIT: u64 = 256 * 1024;

fn move_record(settings: &Path) -> PathBuf {
    settings.with_extension("folder-move.json")
}

pub(crate) fn require_no_folder_move(settings: &Path) -> io::Result<()> {
    match fs::symlink_metadata(move_record(settings)) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
        Ok(_) => Err(io::Error::other(
            "An earlier folder move is still recorded. Restart the app to recover it before changing the settings file",
        )),
    }
}

impl FolderMove {
    pub(super) fn new(server: &Server, to: &str) -> io::Result<Self> {
        let from_name = paths::resolved_name(Path::new(&server.folder))?;
        let to_name = paths::resolved_name(Path::new(to))?;
        let install = FileId::directory(&from_name)?;
        Ok(Self {
            endpoint: server.endpoint.clone(),
            from: server.folder.clone(),
            to: to.into(),
            from_name,
            to_name,
            install,
        })
    }

    pub(super) fn record(&self, settings: &Path) -> io::Result<()> {
        if self.endpoint.is_empty() {
            return Err(io::Error::other("The server doesn't have a saved identity"));
        }
        let bytes = serde_json::to_vec(self)?;
        if bytes.len() as u64 > MOVE_RECORD_LIMIT {
            return Err(io::Error::other("The folder move record is too large"));
        }
        crate::config::atomic_write_new_with(&move_record(settings), |file| file.write_all(&bytes))
    }

    /// Check both names through their current parents before acting on the recorded physical names.
    fn check_names(&self) -> io::Result<()> {
        paths::check_transfer_name(Path::new(&self.from))?;
        paths::check_transfer_name(Path::new(&self.to))?;
        let from_now = Real::from_resolved(&paths::resolved_name(Path::new(&self.from))?);
        let to_now = Real::from_resolved(&paths::resolved_name(Path::new(&self.to))?);
        let (from_then, to_then) = (Real::from_resolved(&self.from_name), Real::from_resolved(&self.to_name));
        if from_now != from_then || to_now != to_then || from_now.overlaps(&to_now) {
            return Err(io::Error::other("The folder paths changed or overlap"));
        }
        Ok(())
    }

    pub(super) fn rename(&self, forward: bool) -> io::Result<()> {
        self.check_names()?;
        let (from, to) = if forward {
            (&self.from_name, &self.to_name)
        } else {
            (&self.to_name, &self.from_name)
        };
        if FileId::directory(from)? != self.install {
            return Err(io::Error::other("The folder is not the original server install"));
        }
        paths::rename_new(from, to)
    }

    pub(super) fn cancel(&self) -> io::Result<()> {
        self.check_names()?;
        if FileId::directory(&self.from_name).is_ok_and(|id| id == self.install) {
            return Ok(());
        }
        self.rename(false)
    }

    pub(super) fn clear(settings: &Path) -> io::Result<()> {
        fs::remove_file(move_record(settings))
    }

    fn recover(&self, config: &Config) -> io::Result<bool> {
        let mut profiles = config
            .servers
            .iter()
            .filter(|s| !self.endpoint.is_empty() && s.endpoint == self.endpoint);
        let server = profiles
            .next()
            .filter(|_| profiles.next().is_none())
            .ok_or_else(|| io::Error::other("The saved server identity could not be found uniquely"))?;
        let forward = if server.folder == self.to {
            true
        } else if server.folder == self.from {
            false
        } else {
            return Err(io::Error::other("Neither path matches the saved server folder"));
        };
        self.check_names()?;
        let (expected, other) = if forward {
            (&self.to_name, &self.from_name)
        } else {
            (&self.from_name, &self.to_name)
        };
        if FileId::directory(expected).is_ok_and(|id| id == self.install) {
            return Ok(false);
        }
        // Never try to repair around a file, a junction (including broken ones), or an inaccessible name.
        match fs::symlink_metadata(expected) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
            Ok(_) => {
                return Err(io::Error::other(
                    "The path in settings is occupied by something other than the original install",
                ))
            }
        }
        let relocated = Server {
            folder: other.to_string_lossy().into_owned(),
            ..server.clone()
        };
        if install_process(&relocated).is_some() {
            return Err(io::Error::other("Stop the game before recovering the folder"));
        }
        self.rename(forward)?;
        Ok(true)
    }
}

/// Run before applying a staged settings restore or letting any server start. Only the primary
/// settings are authoritative here; an unreadable/missing primary needs manual reconciliation.
pub(crate) fn recover_folder_move(settings: &Path, config: impl FnOnce() -> Option<Config>) -> Result<Option<String>, String> {
    use std::io::Read;
    let path = move_record(settings);
    if matches!(fs::symlink_metadata(&path), Err(error) if error.kind() == io::ErrorKind::NotFound) {
        return Ok(None);
    }
    let check = || -> io::Result<FolderMove> {
        paths::reject_reparse_root(&path)?;
        if !fs::symlink_metadata(&path)?.is_file() {
            return Err(io::Error::other("The folder move record is not a regular file"));
        }
        let mut bytes = Vec::new();
        fs::File::open(&path)?.take(MOVE_RECORD_LIMIT + 1).read_to_end(&mut bytes)?;
        if bytes.len() as u64 > MOVE_RECORD_LIMIT {
            return Err(io::Error::other("The folder move record is too large"));
        }
        Ok(serde_json::from_slice(&bytes)?)
    };
    let pending = check().map_err(|e| {
        format!(
            "Could not read the interrupted folder move record at {}: {e}. Check the install and settings before clearing the record.",
            path.display()
        )
    })?;
    let recover = || -> io::Result<bool> {
        let config = config().ok_or_else(|| io::Error::other("The primary settings could not be read"))?;
        let repaired = pending.recover(&config)?;
        FolderMove::clear(settings)?;
        Ok(repaired)
    };
    recover().map(|repaired| repaired.then(|| format!("Recovered the server folder after an interrupted move between {} and {}.", pending.from, pending.to)))
        .map_err(|e| format!("Could not recover the interrupted folder move between {} and {}: {e}. Check the saved install path and both folders before clearing the record at {}.", pending.from, pending.to, path.display()))
}

pub(super) fn input_key(server: &Server) -> (&str, &str, &str, bool, &str, &str, &str, &str, &str) {
    (
        &server.endpoint,
        &server.folder,
        &server.map,
        server.custom_map,
        &server.extra_args,
        &server.backup_dir,
        &server.cluster_dir,
        &server.inherited_cluster_dir,
        &server.cluster_id,
    )
}

/// Only the file layout of a start, separate from its process and connection identity.
#[derive(Clone)]
pub(crate) struct RunFiles {
    folder: String,
    map: String,
    custom_map: bool,
    options: String,
    cluster_dir: String,
    cluster_id: String,
}

impl RunFiles {
    pub(crate) fn capture(server: &Server, line: &str) -> Option<Self> {
        let (map, options) = launch::file_options(line)?;
        let custom_map = if map.eq_ignore_ascii_case(&server.map) {
            server.custom_map
        } else {
            !crate::import::MAPS.iter().any(|known| known.eq_ignore_ascii_case(&map))
        };
        let (cluster_id, base) = launch::cluster_place_of(launch::effective_line(line, server), server);
        Some(Self {
            folder: server.folder.clone(),
            map,
            custom_map,
            options,
            cluster_dir: base.to_string_lossy().into_owned(),
            cluster_id,
        })
    }

    fn apply(&self, server: &Server) -> Server {
        Server {
            folder: self.folder.clone(),
            map: self.map.clone(),
            custom_map: self.custom_map,
            extra_args: self.options.clone(),
            cluster_dir: self.cluster_dir.clone(),
            cluster_id: self.cluster_id.clone(),
            ..server.clone()
        }
    }
}

impl Live {
    /// Read the launched map without cloning the full profile on every search frame.
    pub(crate) fn roster_map(&self) -> Option<&str> {
        if self.state != State::Running {
            return None;
        }
        self.recovery_run.as_ref().map(|run| run.map.as_str())
    }
}

/// Keep this adapter as the single point where a planned profile becomes a run-specific one.
pub(crate) fn active_data_profile(server: &Server, live: &Live) -> Result<Option<Server>, String> {
    if !matches!(live.state, State::Starting | State::Running | State::Stopping) {
        return Ok(None);
    }
    if let Some(run) = &live.recovery_run {
        return Ok(Some(run.apply(server)));
    }
    if live.run_binds.as_ref().is_some_and(|binds| binds.guessed) {
        return Err(format!(
            "{}'s running game could not be checked because its launch options are unknown",
            server.name
        ));
    }
    #[cfg(test)]
    if let Some(run) = RunFiles::capture(server, &live.applied_line) {
        return Ok(Some(run.apply(server)));
    }
    Err(format!("{}'s running game has no verified file locations", server.name))
}

type FileProfile = (usize, Server, Result<Option<Server>, String>);

pub(super) fn targets_with_profiles(profiles: &[FileProfile], server: &Server) -> backup::Targets {
    let targets = backup::Targets::of(server);
    let clusters = targets.cluster.join("clusters");
    let own_cluster =
        (!targets.cluster_id.is_empty() && launch::valid_cluster_id(&targets.cluster_id)).then(|| clusters.join(&targets.cluster_id));
    let others = profiles
        .iter()
        .filter(|(_, planned, _)| planned.endpoint != server.endpoint)
        .flat_map(|(_, planned, active)| [Some(planned), active.as_ref().ok().and_then(Option::as_ref)])
        .flatten()
        .flat_map(data_folders)
        .filter(|path| own_cluster.as_ref().is_none_or(|own| !contains_folder(own, path)))
        .collect();
    backup::Targets {
        others: Some(others),
        ..targets
    }
}

/// Where a server as it is set, or as it runs, may keep its world: anywhere on its install when its launch options name a
/// save folder that can't be followed.
pub(super) fn world_place(server: &Server) -> PathBuf {
    if launch::alt_save_unusable(&server.extra_args) {
        PathBuf::from(&server.folder)
    } else {
        server.saves_dir()
    }
}

/// Whether two folders are the same or one lies in the other, as written or on disk.
pub(super) fn overlap(a: &Path, b: &Path) -> bool {
    same_folder(a, b)
        || contains_folder(a, b)
        || contains_folder(b, a)
        || Real::of(b).is_ok_and(|b| paths::compare(a, &b, Real::overlaps).unwrap_or(false))
}

/// Why nothing of `server`'s world may be deleted or overwritten, if so. Reads the disk.
fn saves_refusal(profiles: &[FileProfile], server: &Server) -> Option<String> {
    if launch::alt_save_unusable(&server.extra_args) {
        return Some(UNKNOWN_SAVES.into());
    }
    let (now, old) = server.two_worlds()?;
    let mut unsure = Vec::new();
    for (_, planned, active) in profiles
        .iter()
        .filter(|(_, other, _)| other.endpoint != server.endpoint && !other.folder.trim().is_empty())
    {
        for other in [Some(planned), active.as_ref().ok().and_then(Option::as_ref)]
            .into_iter()
            .flatten()
            .filter(|other| overlap(&world_place(other), &old))
        {
            if !launch::alt_save_unusable(&other.extra_args) {
                // That world is another server's.
                return None;
            }
            unsure.push(other.name.as_str());
        }
        if active.is_err() && overlap(Path::new(&planned.folder), &old) {
            unsure.push(planned.name.as_str());
        }
    }
    unsure.dedup();
    let both = format!("Both {} and {} hold {}.ark", now.display(), old.display(), server.map.trim());
    Some(if unsure.is_empty() {
        format!("{both}. The game saves in the first folder. Check which server owns each world before resolving the duplicate")
    } else {
        format!("{both}, and the second may be in use by {}, whose save folder can't be told. Stop it or correct its launch options, then try again", unsure.join(" and "))
    })
}

/// The roots written by a restore, not including the archive it reads. Undo may contain writes
/// anywhere under Saved (even after a map change), or in the cluster.
fn restore_roots(targets: &backup::Targets, pick: Option<&backup::Pick>) -> Vec<PathBuf> {
    use backup::Pick;
    match pick {
        Some(Pick::One(file)) if file == "Game.ini" || backup::is_user_settings(file) => vec![targets.ini.clone()],
        Some(Pick::One(file)) if file.starts_with("SaveGames/") => vec![targets.save_games.clone()],
        Some(Pick::One(file)) if file.starts_with("clusters/") => vec![targets.cluster.join("clusters").join(&targets.cluster_id)],
        Some(Pick::World | Pick::Players | Pick::Profiles | Pick::Tribes | Pick::Tributes | Pick::One(_)) => vec![targets.saves.clone()],
        Some(Pick::ModData) => vec![targets.save_games.clone()],
        Some(Pick::Cluster) => vec![targets.cluster.join("clusters").join(&targets.cluster_id)],
        Some(Pick::Settings) => vec![targets.ini.clone()],
        Some(Pick::ServerSetup) => vec![targets.save_games.parent().unwrap_or(&targets.save_games).to_path_buf()],
        Some(Pick::Everything) => vec![targets.saves.clone(), targets.ini.clone()],
        None => {
            let mut roots = vec![
                targets.save_games.parent().unwrap_or(&targets.save_games).to_path_buf(),
                targets.saves.clone(),
                targets.ini.clone(),
                targets.save_games.clone(),
            ];
            if !targets.cluster_id.is_empty() && backup::undo_holds_cluster(targets) {
                roots.push(targets.cluster.join("clusters").join(&targets.cluster_id));
            }
            roots
        }
    }
}

fn physical(path: &Path) -> Result<Real, String> {
    if !path.is_absolute() {
        return Err(format!("{} is not a full path", path.display()));
    }
    Real::of(path).map_err(|error| format!("{} could not be checked ({error})", path.display()))
}

fn related(path: &Path, target: &Path, target_real: &Real) -> Result<bool, String> {
    Ok(contains_folder(target, path) || contains_folder(path, target) || physical(path)?.overlaps(target_real))
}

/// True if a move could strand a path that isn't expressed under the source (e.g. a junction into
/// it), and thus won't be rewritten by `moved_path`. Unverifiable paths cannot be moved.
pub(super) fn ambiguous_move(old: &Path, path: &Path) -> Result<bool, String> {
    let real_old = physical(old)?;
    let real_path = physical(path)?;
    Ok(contains_folder(old, path) != real_path.within(&real_old))
}

pub(crate) struct RestoreReservation {
    engine: Arc<Engine>,
    held: Vec<(usize, String)>,
    _files: FileClaim,
    pub(crate) index: usize,
    pub(crate) server: Server,
    pub(crate) targets: backup::Targets,
}

impl Drop for RestoreReservation {
    fn drop(&mut self) {
        let config = self.engine.config();
        let mut live = self.engine.live();
        for (index, id) in &self.held {
            let Some(entry) = live
                .get_mut(*index)
                .filter(|_| config.servers.get(*index).is_some_and(|s| s.endpoint == *id))
            else {
                continue;
            };
            if entry.state == State::Busy {
                entry.state = State::Stopped;
            } else if *index == self.index {
                entry.writing_settings = false;
            }
            if *index == self.index {
                entry.job = None;
            }
        }
    }
}

impl Engine {
    pub(super) fn file_profiles(&self) -> Vec<FileProfile> {
        let config = self.config();
        let live = self.live();
        config
            .servers
            .iter()
            .enumerate()
            .map(|(index, server)| {
                (
                    index,
                    server.clone(),
                    live.get(index).map_or(Ok(None), |entry| active_data_profile(server, entry)),
                )
            })
            .collect()
    }

    /// Why nothing of `server`'s world may be deleted or overwritten, if so. Reads the disk.
    pub(crate) fn saves_refusal(&self, server: &Server) -> Option<String> {
        saves_refusal(&self.file_profiles(), server)
    }

    /// Which run `backup_profile` goes by, or None when the server isn't up and its settings are used as they are.
    pub(crate) fn backup_run(&self, index: usize) -> Option<(u64, State, bool)> {
        let live = self.live();
        let entry = live
            .get(index)
            .filter(|entry| matches!(entry.state, State::Starting | State::Running | State::Stopping))?;
        Some((entry.run_generation, entry.state, entry.recovery_run.is_some()))
    }

    pub(crate) fn backup_profile(&self, index: usize, expected: &str) -> Result<Server, String> {
        let config = self.config();
        let live = self.live();
        let server = config.servers.get(index).filter(|s| s.endpoint == expected).ok_or(LIST_MOVED)?;
        let entry = live.get(index).ok_or(LIST_MOVED)?;
        Ok(active_data_profile(server, entry)?.unwrap_or_else(|| server.clone()))
    }

    pub(crate) fn player_backup_profile(&self, index: usize, expected: &str) -> Result<(Server, u64), String> {
        let config = self.config();
        let live = self.live();
        let server = config.servers.get(index).filter(|s| s.endpoint == expected).ok_or(LIST_MOVED)?;
        let entry = live.get(index).ok_or(LIST_MOVED)?;
        let profile = active_data_profile(server, entry)?.ok_or("The server is not running")?;
        Ok((profile, entry.run_generation))
    }

    pub(crate) fn player_backup_is_current(&self, endpoint: &str, generation: u64, saves: &Path, folder: &Path) -> bool {
        let config = self.config();
        let live = self.live();
        let Some((index, server)) = config.servers.iter().enumerate().find(|(_, s)| s.endpoint == endpoint) else {
            return false;
        };
        let Some(entry) = live
            .get(index)
            .filter(|entry| entry.run_generation == generation && matches!(entry.state, State::Stopped | State::Running | State::Stopping))
        else {
            return false;
        };
        active_data_profile(server, entry).is_ok_and(|active| {
            let server = active.as_ref().unwrap_or(server);
            server.safe_map() && server.saves_dir() == saves && server.backups_dir().join(backup::PLAYER_FOLDER) == folder
        })
    }

    pub(crate) fn backup_file_claim(server: &Server) -> io::Result<FileClaim> {
        let mut roots = vec![server.saves_dir(), server.save_games_dir(), server.ini_dir(), server.backups_dir()];
        if server.include_cluster {
            let (id, base) = launch::cluster_place(server);
            if launch::valid_cluster_id(&id) {
                let clusters_root = base.join("clusters");
                let dir = clusters_root.join(&id);
                crate::paths::ensure_inside(&dir, &clusters_root)?;
                crate::paths::reject_reparse_beneath(&dir, &clusters_root)?;
                roots.push(dir);
            }
        }
        FileClaim::backup(&roots.iter().map(PathBuf::as_path).collect::<Vec<_>>())
    }

    /// Cache writes and cleanup use the same inventory and include both directions of overlap.
    /// The error names the server whose folders can't be told apart from it.
    pub(super) fn check_cache(&self, cache: &Path) -> Result<(), String> {
        let target = physical(cache)?;
        let (steamcmd, clusters) = {
            let config = self.config();
            (config.steamcmd_path.clone(), config.default_cluster_storage())
        };
        if let Some(clusters) = clusters {
            if related(&clusters, cache, &target)? {
                return Err("The default cluster storage overlaps the shared download".into());
            }
        }
        if !steamcmd.trim().is_empty() && related(Path::new(&steamcmd), cache, &target)? {
            return Err("SteamCMD overlaps the shared download".into());
        }
        for (_, planned, active) in self.file_profiles() {
            for s in [Some(planned), active?].into_iter().flatten() {
                for path in data_folders(&s) {
                    if related(&path, cache, &target).map_err(|why| format!("{}: {why}", s.name))? {
                        return Err(format!("{} uses {}, which overlaps the shared download", s.name, path.display()));
                    }
                }
            }
        }
        Ok(())
    }

    pub(super) fn cache_claim(&self, cache: &Path) -> Result<FileClaim, String> {
        let claim = FileClaim::take(&[cache])?;
        self.check_cache(cache)?;
        crate::paths::reject_reparse_root(cache).map_err(|e| e.to_string())?;
        self.check_selected_cache(cache, true)?;
        Ok(claim)
    }

    pub(super) fn remove_cache_if_safe(&self, cache: &Path, claim: &FileClaim) -> Result<(), String> {
        if self.config().update_cache() != cache {
            return Err("The shared download location changed. Review it before deleting.".into());
        }
        self.check_cache(cache)?;
        crate::paths::reject_reparse_root(cache).map_err(|error| error.to_string())?;
        if !claim.still_covers(cache) {
            return Err("Its physical location changed".into());
        }
        self.check_selected_cache(cache, false)?;
        match fs::remove_dir_all(cache) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error.to_string()),
        }
    }

    /// The shared download's folder, None while it is switched off, or why it can't be used.
    pub(super) fn shared_cache(&self) -> Result<Option<PathBuf>, String> {
        let cache = {
            let config = self.config();
            if !config.shared_cache {
                return Ok(None);
            }
            config.update_cache()
        };
        self.check_cache(&cache).map(|()| Some(cache))
    }

    /// As `shared_cache` for an update of the server at `index`, which is told when it can't be used, as
    /// the update then downloads the whole game for itself.
    pub(super) fn shared_cache_noted(&self, index: usize) -> Option<PathBuf> {
        self.shared_cache().unwrap_or_else(|why| {
            self.note(index, format!("Not using the shared download: {why}"));
            None
        })
    }

    pub(crate) fn file_work_running(&self) -> bool {
        self.import_progress().is_some()
            || !lock(&self.mod_imports).is_empty()
            || self.cache_busy.load(Ordering::Acquire)
            || self.settings_zip_running()
            || self.copy_jobs.load(Ordering::Acquire) > 0
            || self.restore_running(None)
            || self.live().iter().any(|live| {
                // A backup somebody asked for that waits for its turn is still made. The timer's isn't waited for.
                let asked = live
                    .backup_waiting
                    .as_ref()
                    .is_some_and(|waiting| waiting.kind != BackupKind::Timed);
                asked || file_work_in_progress(live)
            })
    }

    pub(super) fn install_deletion_blocker(&self, folder: &str) -> Option<String> {
        self.install_deletion_blocker_besides(folder, "")
    }

    /// As `install_deletion_blocker`, for a server still in the list, whose own files are what is to be deleted.
    pub(super) fn install_deletion_blocker_besides(&self, folder: &str, endpoint: &str) -> Option<String> {
        let (steamcmd, cache, clusters) = {
            let config = self.config();
            (
                config.steamcmd_path.clone(),
                config.update_cache(),
                config.default_cluster_storage(),
            )
        };
        let mut profiles = Vec::new();
        for (_, planned, active) in self.file_profiles() {
            if !endpoint.is_empty() && planned.endpoint == endpoint {
                continue;
            }
            profiles.push(planned);
            match active {
                Ok(Some(active)) => profiles.push(active),
                Ok(None) => {}
                Err(why) => return Some(why),
            }
        }
        let (shared, unchecked) = shares_files(&profiles, folder);
        if shared {
            return Some(
                unchecked
                    .into_iter()
                    .next()
                    .unwrap_or_else(|| "Another server uses files in that folder".into()),
            );
        }
        let target = Path::new(folder);
        let check = |path: &Path| -> Result<bool, String> {
            let real = physical(target)?;
            related(path, target, &real)
        };
        for path in [&cache as &Path, Path::new(&steamcmd)].into_iter().chain(clusters.as_deref()) {
            if !path.as_os_str().is_empty() {
                match check(path) {
                    Ok(true) => return Some("SteamCMD, shared downloads or cluster storage use that folder".into()),
                    Err(why) => return Some(why),
                    Ok(false) => {}
                }
            }
        }
        crate::paths::reject_reparse_root(target).err().map(|e| e.to_string())
    }

    pub(super) fn check_move_roots(&self, index: usize, source: &Server, target: &Path) -> Result<(), String> {
        let old = Path::new(&source.folder);
        let old_real = physical(old)?;
        let target_real = physical(target)?;
        crate::paths::reject_reparse_root(old).map_err(|e| e.to_string())?;
        if old_real.overlaps(&target_real) {
            return Err("The new folder can't overlap the old folder".into());
        }
        for protected in [crate::config::path(), data_dir()] {
            let path = Real::of(&protected).map_err(|e| format!("Could not check the app's own files: {e}"))?;
            if path.within(&old_real) || path.within(&target_real) {
                return Err("The old or new folder contains the app's own settings or data folder".into());
            }
        }
        let (steamcmd, cache, clusters) = {
            let config = self.config();
            if config.no_save {
                return Err("The server cannot move while saving settings is switched off".into());
            }
            (
                config.steamcmd_path.clone(),
                config.update_cache(),
                config.default_cluster_storage(),
            )
        };
        if let Some(clusters) = clusters {
            if related(&clusters, target, &target_real)? || related(&clusters, old, &old_real)? {
                return Err("The default cluster storage overlaps the old or new install".into());
            }
        }
        for tools in [Path::new(&steamcmd), &cache]
            .into_iter()
            .filter(|path| !path.as_os_str().is_empty())
        {
            let tools = std::path::absolute(tools).map_err(|e| format!("Could not check the SteamCMD or cache path: {e}"))?;
            if related(&tools, target, &target_real)? {
                return Err("SteamCMD or the shared download overlaps the new install folder".into());
            }
        }
        for (i, planned, active) in self.file_profiles() {
            let (id, cluster) = launch::cluster_place(&planned);
            let used_cluster = !id.is_empty() && !cluster.as_os_str().is_empty();
            // A cluster override in extra args isn't rewritten by either kind of move.
            let clusters = cluster.join("clusters");
            let has_override = launch::custom_args(&planned.extra_args).iter().any(|arg| {
                arg.split_once('=')
                    .is_some_and(|(name, _)| name.eq_ignore_ascii_case("-ClusterDirOverride"))
            });
            if used_cluster
                && physical(&clusters)?.within(&old_real)
                && (has_override || !contains_folder(old, Path::new(&planned.cluster_dir)))
            {
                return Err(format!(
                    "{}'s effective cluster is inside the old folder. Put it in a separate cluster folder before moving.",
                    planned.name
                ));
            }
            for profile in [Some(planned), active?].into_iter().flatten() {
                let roots = data_folders(&profile);
                for path in roots {
                    if ambiguous_move(old, &path)? {
                        return Err(format!(
                            "{} uses {} through a redirected folder that this move can't safely repoint",
                            profile.name,
                            path.display()
                        ));
                    }
                    if i != index && physical(&path)?.overlaps(&target_real) {
                        return Err(format!(
                            "{} uses {}, which overlaps the new install folder",
                            profile.name,
                            path.display()
                        ));
                    }
                }
            }
        }
        Ok(())
    }

    /// Reserve by permanent endpoint, then give the worker only this reservation's fresh profile.
    /// The caller must not resolve an archive path or destination using an earlier profile clone.
    pub(crate) fn reserve_restore(
        self: &Arc<Self>,
        endpoint: &str,
        pick: Option<&backup::Pick>,
        allow_running: bool,
    ) -> Result<RestoreReservation, String> {
        self.reserve_restore_as(endpoint, pick, allow_running, RecoveryAccess::Direct)
    }

    pub(crate) fn reserve_restore_as(
        self: &Arc<Self>,
        endpoint: &str,
        pick: Option<&backup::Pick>,
        allow_running: bool,
        access: RecoveryAccess,
    ) -> Result<RestoreReservation, String> {
        self.reserve_restore_with(endpoint, pick, allow_running, access, &[])
    }

    pub(crate) fn reserve_tool_restore(self: &Arc<Self>, endpoint: &str) -> Result<RestoreReservation, String> {
        self.reserve_restore_as(endpoint, Some(&backup::Pick::World), false, RecoveryAccess::Pipe)
    }

    /// Retain only layout fingerprints in the Undo manifest. Never persist launch
    /// arguments or absolute paths from sibling profiles there.
    pub(crate) fn survivor_map_keys(&self, affected: &[&str]) -> Result<Vec<String>, String> {
        let config = self.config();
        let mut keys = config
            .servers
            .iter()
            .filter(|s| affected.contains(&s.endpoint.as_str()))
            .map(survivor_map_key)
            .collect::<Vec<_>>();
        if keys.len() != affected.len() {
            return Err(LIST_MOVED.into());
        }
        keys.sort();
        Ok(keys)
    }

    /// Keep all maps whose survivor evidence was reviewed stopped until the write ends.
    pub(crate) fn reserve_survivor_restore(
        self: &Arc<Self>,
        endpoint: &str,
        entry: &str,
        affected: &[&str],
        access: RecoveryAccess,
    ) -> Result<RestoreReservation, String> {
        self.reserve_restore_with(endpoint, Some(&backup::Pick::One(entry.to_owned())), false, access, affected)
    }

    fn reserve_restore_with(
        self: &Arc<Self>,
        endpoint: &str,
        pick: Option<&backup::Pick>,
        allow_running: bool,
        access: RecoveryAccess,
        affected: &[&str],
    ) -> Result<RestoreReservation, String> {
        let restricted = access != RecoveryAccess::Direct;
        if endpoint.is_empty() {
            return Err(LIST_MOVED.into());
        }
        let profiles = self.file_profiles();
        let (index, planned, active) = profiles.iter().find(|(_, s, _)| s.endpoint == endpoint).ok_or(LIST_MOVED)?;
        let active = active.clone()?;
        if active.is_some() && !allow_running {
            return Err("Stop the server before restoring".into());
        }
        if active.is_some() && matches!(pick, Some(backup::Pick::One(file)) if self.player_online(*index, file)) {
            return Err(restore::PLAYER_ONLINE.into());
        }
        let server = active.clone().unwrap_or_else(|| planned.clone());
        if !server.safe_map_name() || !Path::new(&server.folder).is_absolute() {
            return Err("The server's world location is not valid".into());
        }
        let targets = targets_with_profiles(&profiles, &server);
        let roots = restore_roots(&targets, pick);
        let saved = targets.save_games.parent().unwrap_or(&targets.save_games);
        let backup = server.backups_dir();
        physical(&backup)?;
        let claim = FileClaim::take(
            &roots
                .iter()
                .map(PathBuf::as_path)
                .chain([saved, backup.as_path()])
                .collect::<Vec<_>>(),
        )?;
        // A restore that ended while these were claimed left another undo than the one they were worked out from.
        if restore_roots(&targets, pick) != roots {
            return Err(LIST_MOVED.into());
        }
        let guided = if pick.is_none() {
            backup::guided_undo(&targets).map_err(|_| "Unable to read the Undo record. Check the host backup folder.")?
        } else {
            None
        };
        // Read the undo under its file claim: a restore may have replaced it while this one waited.
        if pick.map_or_else(|| backup::undo_holds_saves(&targets), |_| roots.contains(&targets.saves)) {
            if let Some(why) = saves_refusal(&profiles, &server) {
                return Err(if restricted {
                    "The world location is ambiguous. Check the server's save folder before restoring.".into()
                } else {
                    why
                });
            }
        }
        // Mod data and clusters restore whole trees. A reserved alternate folder can put even a stopped peer's world there.
        let cluster = targets.cluster.join("clusters").join(&targets.cluster_id);
        for (_, planned, running) in &profiles {
            for profile in std::iter::once(planned).chain(running.as_ref().ok().and_then(Option::as_ref)) {
                let Some(name @ ("SaveGames" | "clusters")) = launch::reserved_save_tree(&profile.extra_args) else {
                    continue;
                };
                let protected = profile.save_games_dir().with_file_name(name);
                let touches = match pick {
                    Some(_) => roots
                        .iter()
                        .any(|root| (root == &targets.save_games || root == &cluster) && super::transfer::overlap(&protected, root)),
                    None => backup::undo_touches_tree(&targets, &protected),
                };
                if touches {
                    if restricted && !crate::ipc::controls(planned) {
                        return Err(crate::ipc::AFFECTS_HIDDEN_SERVER.into());
                    }
                    return Err(format!(
                        "{} uses {name} for its world. Check its ?AltSaveDirectoryName launch option before restoring here",
                        profile.name
                    ));
                }
            }
        }
        let physical_targets = roots.iter().map(|p| Ok((p, physical(p)?))).collect::<Result<Vec<_>, String>>()?;
        let clusters = targets.cluster.join("clusters");
        let mut peers = Vec::new();
        for (i, other, running) in profiles.iter().filter(|(i, _, _)| i != index) {
            let mut touches = false;
            // Launch options that can't be read or followed may put a run's saves anywhere on its install, and ones
            // that can't be read its cluster anywhere.
            let lost = [Some(other), running.as_ref().ok().and_then(Option::as_ref)]
                .into_iter()
                .flatten()
                .any(|s| launch::alt_save_unusable(&s.extra_args));
            if running.is_err() || lost {
                let install = Path::new(&other.folder);
                touches = running.is_err() && roots.iter().any(|root| contains_folder(&clusters, root));
                for (root, real) in &physical_targets {
                    touches |= !install.as_os_str().is_empty() && related(install, root, real)?;
                }
            }
            for other in [Some(other), running.as_ref().ok().and_then(Option::as_ref)].into_iter().flatten() {
                let other_targets = backup::Targets::of(other);
                for path in data_folders(other)
                    .into_iter()
                    .filter(|path| path.as_path() != Path::new(&other.folder))
                    .chain(
                        // Cluster transfers may live under Saved or under a redirected ID subfolder.
                        (!other_targets.cluster_id.is_empty())
                            .then(|| other_targets.cluster.join("clusters").join(&other_targets.cluster_id)),
                    )
                {
                    for (root, real) in &physical_targets {
                        touches |= related(&path, root, real)?;
                    }
                }
            }
            if touches || affected.contains(&other.endpoint.as_str()) || guided.is_some() {
                peers.push((*i, other.endpoint.clone(), other.name.clone()));
            }
        }
        let mut held = vec![(*index, endpoint.to_string())];
        held.extend(peers.iter().map(|(i, id, _)| (*i, id.clone())));
        let expected_active = active.as_ref().map(input_key);
        {
            let config = self.config();
            let mut live = self.live();
            if config.servers.len() != profiles.len()
                || profiles.iter().zip(&config.servers).any(|((i, before, active_before), now)| {
                    let active_now = live.get(*i).map_or(Ok(None), |entry| active_data_profile(now, entry));
                    input_key(before) != input_key(now)
                        || active_before.as_ref().ok().and_then(Option::as_ref).map(input_key)
                            != active_now.as_ref().ok().and_then(Option::as_ref).map(input_key)
                        || active_before.is_err() != active_now.is_err()
                })
            {
                return Err(LIST_MOVED.into());
            }
            // Access may have been lowered while this waited for the files, so it is asked again where nothing can change it.
            if access == RecoveryAccess::Pipe && !config.cli_enabled {
                return Err(crate::ipc::NO_LONGER_ALLOWED.into());
            }
            if restricted && (!config.cli_allow_risky || !crate::ipc::controls(&config.servers[*index])) {
                return Err(if access == RecoveryAccess::Pipe {
                    crate::ipc::NO_LONGER_ALLOWED.into()
                } else {
                    "Control access and permission for risky actions are required for recovery.".into()
                });
            }
            if restricted && peers.iter().any(|(i, _, _)| !crate::ipc::controls(&config.servers[*i])) {
                return Err(crate::ipc::AFFECTS_HIDDEN_SERVER.into());
            }
            let free = |i| {
                live.get(i)
                    .is_some_and(|entry: &Live| !entry.backing_up && !entry.writing_settings && !entry.settings_zip)
            };
            let busy: Vec<&str> = peers
                .iter()
                .filter(|(i, _, _)| !free(*i) || live[*i].state != State::Stopped)
                .map(|(_, _, peer)| peer.as_str())
                .collect();
            if !busy.is_empty() {
                let (peers, its, it) = (
                    busy.join(" and "),
                    if busy.len() == 1 { "its" } else { "their" },
                    if busy.len() == 1 { "it shares" } else { "they share" },
                );
                return Err(format!(
                    "Stop {peers} and wait for {its} file tasks first: {it} files with this restore"
                ));
            }
            let ready = free(*index)
                && if expected_active.is_some() {
                    live[*index].state == State::Running
                } else {
                    live[*index].state == State::Stopped
                };
            if !ready {
                return Err("Wait for the server's current task to finish before restoring".into());
            }
            for (i, _) in &held {
                if i == index && expected_active.is_some() {
                    live[*i].writing_settings = true;
                } else {
                    live[*i].state = State::Busy;
                }
            }
            live[*index].job = Some(Job::new("Restoring the backup"));
        }
        let reservation = RestoreReservation {
            engine: self.clone(),
            held,
            _files: claim,
            index: *index,
            server,
            targets,
        };
        if let Some(record) = guided {
            // Busy reservations stay alive through this check and the subsequent
            // Undo. Any early return releases them through RestoreReservation.
            let servers = profiles.iter().map(|(_, s, _)| s).collect::<Vec<_>>();
            check_survivor_undo(&servers, &record, &reservation.targets)?;
        }
        Ok(reservation)
    }
}

fn survivor_map_key(server: &Server) -> String {
    let (cluster, base) = launch::cluster_place(server);
    crate::host::canonical_digest(&serde_json::json!([server.endpoint, server.map, server.saves_dir(), cluster, base]))
}

fn check_survivor_undo(servers: &[&Server], record: &backup::GuidedUndo, targets: &backup::Targets) -> Result<(), String> {
    use crate::paths::{open_scan_dir, ScanDir};
    const STOP: &str =
        "The player restore wasn't undone. A map changed, a folder can't be reached or a transfer may be in progress. Check all servers before you try again.";
    let eos = record
        .entry
        .strip_suffix(".arkprofile")
        .filter(|id| crate::banlist::valid_id(id))
        .ok_or(STOP)?;
    let keys = servers
        .iter()
        .map(|s| survivor_map_key(s))
        .collect::<std::collections::HashSet<_>>();
    if record.maps.is_empty() || record.maps.iter().any(|k| !keys.contains(k)) {
        return Err(STOP.into());
    }
    let start = std::time::Instant::now();
    for server in servers {
        let (cluster, base) = launch::cluster_place(server);
        let invalid = !server.cluster_id.is_empty() && !launch::valid_cluster_id(&server.cluster_id);
        if !server.safe_map() || invalid || (!cluster.is_empty() && !launch::valid_cluster_id(&cluster)) {
            return Err(STOP.into());
        }
        let saves = server.saves_dir();
        let transfers = base.join("clusters").join(&cluster);
        for (dir, root, transfer) in [(&saves, Path::new(&server.folder), false), (&transfers, base.as_path(), true)] {
            if transfer && cluster.is_empty() {
                continue;
            }
            let listing = match open_scan_dir(dir, Some(root)) {
                ScanDir::Readable(entries) => entries,
                ScanDir::Absent => continue,
                _ => return Err(STOP.into()),
            };
            for (index, item) in listing.enumerate() {
                if index >= 50_000 || start.elapsed() >= std::time::Duration::from_secs(7) {
                    return Err(STOP.into());
                }
                let item = item.map_err(|_| STOP)?;
                let name = item.file_name().to_string_lossy().to_ascii_lowercase();
                if transfer {
                    if name.split('.').next().is_some_and(|stem| stem.eq_ignore_ascii_case(eos)) {
                        return Err(STOP.into());
                    }
                } else if name.ends_with(".ark-journal")
                    || name.ends_with(".ark-wal")
                    || (name.eq_ignore_ascii_case(&record.entry)
                        && (server.endpoint != targets.owner
                            || item.path() != targets.saves.join(&record.entry)
                            || !std::fs::symlink_metadata(item.path()).is_ok_and(|m| m.is_file() && !crate::paths::is_reparse(&m))))
                {
                    return Err(STOP.into());
                }
            }
        }
    }
    Ok(())
}

pub(crate) fn file_work_in_progress(live: &Live) -> bool {
    live.backing_up || live.settings_zip || live.writing_settings || live.state == State::Busy || live.state.is_steam_job()
}

pub(crate) fn removal_preview(server: &Server) -> Vec<(PathBuf, bool)> {
    let install = Path::new(&server.folder);
    if !install.is_absolute() {
        return Vec::new();
    }
    let cluster = launch::cluster_place(server);
    let mut roots = vec![server.saves_dir(), server.save_games_dir(), server.backups_dir()];
    if !cluster.0.is_empty() {
        roots.push(cluster.1.join("clusters").join(cluster.0));
    }
    roots.dedup();
    roots
        .into_iter()
        .map(|path| {
            // A link from inside the install to external data is removed, not its external data.
            let removed = contains_folder(install, &path) && crate::paths::within(&path, install).unwrap_or(false);
            (path, removed)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::paths::TestDir;

    struct Fixture(TestDir);

    impl Fixture {
        fn new() -> Self {
            let root = TestDir::new("hub-recovery");
            fs::create_dir(&root).unwrap();
            Self(root)
        }

        fn server(&self, id: &str) -> Server {
            let folder = self.0.join(id);
            fs::create_dir_all(folder.join("ShooterGame")).unwrap();
            Server {
                endpoint: id.into(),
                name: id.into(),
                folder: folder.to_string_lossy().into_owned(),
                map: "TheIsland_WP".into(),
                ..Server::default()
            }
        }

        fn engine(&self, servers: Vec<Server>) -> Arc<Engine> {
            Engine::new(
                Config {
                    servers,
                    shared_cache: true,
                    servers_folder: self.0.to_string_lossy().into_owned(),
                    ..Config::default()
                },
                false,
            )
        }
    }

    #[cfg(windows)]
    #[test]
    fn interrupted_same_volume_move_follows_the_primary_settings() {
        let root = Fixture::new();
        let server = root.server("original");
        let old = Path::new(&server.folder);
        let new = root.0.join("new");
        let settings = root.0.join("config.json");
        fs::write(old.join("world.ark"), "original world").unwrap();
        let config = |server| {
            Some(Config {
                servers: vec![server],
                ..Config::default()
            })
        };

        // Crash after the rename, before the settings commit: put the same directory back.
        let pending = FolderMove::new(&server, &new.to_string_lossy()).unwrap();
        pending.record(&settings).unwrap();
        pending.rename(true).unwrap();
        assert!(recover_folder_move(&settings, || config(server.clone())).unwrap().is_some());
        assert_eq!(fs::read_to_string(old.join("world.ark")).unwrap(), "original world");
        assert!(!new.exists() && !move_record(&settings).exists());

        // Crash after the settings commit, before clearing the intent: keep the committed path.
        pending.record(&settings).unwrap();
        pending.rename(true).unwrap();
        let moved = Server {
            folder: new.to_string_lossy().into_owned(),
            ..server.clone()
        };
        assert!(recover_folder_move(&settings, || config(moved)).unwrap().is_none());
        assert_eq!(fs::read_to_string(new.join("world.ark")).unwrap(), "original world");
        assert!(!old.exists() && !move_record(&settings).exists());
    }

    #[cfg(windows)]
    #[test]
    fn interrupted_move_never_renames_a_replacement_or_overwrites_an_occupied_path() {
        let root = Fixture::new();
        let server = root.server("original");
        let old = Path::new(&server.folder);
        let new = root.0.join("new");
        let settings = root.0.join("config.json");
        let config = || {
            Some(Config {
                servers: vec![server.clone()],
                ..Config::default()
            })
        };
        let pending = FolderMove::new(&server, &new.to_string_lossy()).unwrap();
        pending.record(&settings).unwrap();
        assert!(require_no_folder_move(&settings).is_err());
        pending.rename(true).unwrap();
        fs::create_dir(old).unwrap();
        fs::write(old.join("keep.txt"), "unrelated").unwrap();
        assert!(recover_folder_move(&settings, config).unwrap_err().contains("occupied"));
        assert!(old.join("keep.txt").is_file() && new.join("ShooterGame").is_dir());

        // Don't move a different folder now occupying the destination, even with nothing at old.
        fs::rename(old, root.0.join("keep")).unwrap();
        fs::rename(&new, root.0.join("moved-again")).unwrap();
        fs::create_dir_all(new.join("ShooterGame")).unwrap();
        assert!(recover_folder_move(&settings, config)
            .unwrap_err()
            .contains("original server install"));
        assert!(!old.exists() && new.is_dir() && move_record(&settings).is_file());
    }

    #[cfg(windows)]
    #[test]
    fn delete_protects_redirected_world_and_mod_saves_without_shared_backups() {
        let root = Fixture::new();
        let owner = root.server("install");
        let other = Server {
            backup_dir: root.0.join("other-backups").to_string_lossy().into_owned(),
            ..root.server("other")
        };
        let inside = Path::new(&owner.folder).join("world");
        fs::create_dir_all(&inside).unwrap();
        fs::create_dir_all(other.saves_dir().parent().unwrap()).unwrap();
        assert!(crate::paths::junction(&other.saves_dir(), &inside));
        let engine = root.engine(vec![other.clone()]);
        assert!(engine.install_deletion_blocker(&owner.folder).is_some());
        fs::remove_dir(other.saves_dir()).unwrap();
        assert!(crate::paths::junction(&other.save_games_dir(), &inside));
        assert!(engine.install_deletion_blocker(&owner.folder).is_some());
        fs::remove_dir(other.save_games_dir()).unwrap();
        assert!(engine.install_deletion_blocker(&owner.folder).is_none());
    }

    #[cfg(windows)]
    #[test]
    fn moves_refuse_install_aliases_and_effective_cluster_dependencies() {
        let root = Fixture::new();
        let source = root.server("source");
        let target = root.0.join("moved");
        let alias = root.0.join("alias");
        assert!(crate::paths::junction(&alias, Path::new(&source.folder)));
        let sibling = Server {
            folder: alias.to_string_lossy().into_owned(),
            ..root.server("other")
        };
        let engine = root.engine(vec![source.clone(), sibling.clone()]);
        assert!(engine.move_server(0, &target.to_string_lossy()).is_err());
        assert!(engine.move_folder(0, &target.to_string_lossy()).is_err());
        fs::remove_dir(&alias).unwrap();
        let cluster = Server {
            extra_args: format!("-clusterID=old -ClusterDirOverride=\"{}\"", source.folder),
            ..root.server("remote")
        };
        let engine = root.engine(vec![source.clone(), cluster]);
        assert!(engine.move_server(0, &target.to_string_lossy()).is_err());
        assert!(Path::new(&source.folder).is_dir() && !target.exists());

        // The current profile no longer has the override, but its active run still does.
        let pending = root.server("active");
        let running = Server {
            extra_args: format!("-clusterID=old -ClusterDirOverride=\"{}\"", source.folder),
            ..pending.clone()
        };
        let engine = root.engine(vec![source.clone(), pending]);
        {
            let mut live = engine.live();
            live[1].state = State::Running;
            let line = launch::arguments(&running);
            live[1].recovery_run = RunFiles::capture(&running, &line);
            live[1].applied_line = line;
            live[1].run_binds = Some(launch::effective(&running));
        }
        assert!(engine.move_folder(0, &target.to_string_lossy()).is_err());
        assert!(engine.move_server(0, &target.to_string_lossy()).is_err());
        assert!(Path::new(&source.folder).is_dir() && !target.exists());
    }

    #[cfg(windows)]
    #[test]
    fn o05_cache_mutations_refuse_active_overrides_and_planned_save_junctions() {
        let root = Fixture::new();
        let server = root.server("server");
        let cache = root.0.join("UpdateCache");
        fs::create_dir_all(cache.join("world")).unwrap();
        let old = Server {
            extra_args: format!("-clusterID=old -ClusterDirOverride=\"{}\"", cache.display()),
            ..server.clone()
        };
        let engine = root.engine(vec![server.clone()]);
        assert!(engine.shared_cache().unwrap().is_some());
        let cache_claim = engine.cache_claim(&cache).unwrap();
        {
            let mut live = engine.live();
            live[0].state = State::Running;
            live[0].applied_line = launch::arguments(&old);
            live[0].recovery_run = RunFiles::capture(&old, &live[0].applied_line);
            live[0].run_binds = Some(launch::effective(&old));
        }
        assert!(engine.remove_cache_if_safe(&cache, &cache_claim).is_err() && cache.join("world").is_dir());
        drop(cache_claim);
        assert!(engine.cache_claim(&cache).is_err(), "validation and deletion share this admission");
        assert!(engine.shared_cache().is_err(), "normal downloads use the same inventory");
        engine.live()[0].state = State::Stopped;
        fs::create_dir_all(server.save_games_dir().parent().unwrap()).unwrap();
        assert!(crate::paths::junction(&server.save_games_dir(), &cache.join("world")));
        assert!(engine.cache_claim(&cache).is_err());
    }

    #[test]
    fn backup_uses_the_launched_map_and_world_after_an_edit() {
        let root = Fixture::new();
        let server = Server {
            extra_args: "?AltSaveDirectoryName=NextWorld".into(),
            map: "TheCenter_WP".into(),
            max_backups: 1,
            ..root.server("server")
        };
        let active = Server {
            extra_args: "?AltSaveDirectoryName=RunningWorld".into(),
            map: "TheIsland_WP".into(),
            ..server.clone()
        };
        for (s, text) in [(&server, "not running"), (&active, "live world")] {
            fs::create_dir_all(s.saves_dir()).unwrap();
            fs::write(s.saves_dir().join(format!("{}.ark", s.map)), text).unwrap();
        }
        let engine = root.engine(vec![server.clone()]);
        {
            let mut live = engine.live();
            live[0].state = State::Running;
            live[0].run_binds = Some(launch::effective(&active));
            live[0].applied_line = launch::arguments(&active);
            live[0].recovery_run = RunFiles::capture(&active, &live[0].applied_line);
        }
        assert!(engine.backup_blocking(0, &server, true, false));
        let (archive, _) = backup::list(&active.backups_dir()).pop().unwrap();
        let names = backup::entries(&archive).unwrap();
        assert!(names.iter().any(|name| name == "TheIsland_WP.ark"));
        assert!(backup::list(&server.backups_dir()).is_empty());
        let (player, _) = engine.player_backup_profile(0, &server.endpoint).unwrap();
        assert_eq!(player.saves_dir(), active.saves_dir());
    }

    #[test]
    fn why_the_shared_download_is_off_is_told() {
        let root = Fixture::new();
        let server = root.server("server");
        let odd = Server {
            name: "Odd".into(),
            backup_dir: "backups".into(),
            ..root.server("odd")
        };
        let engine = root.engine(vec![server, odd]);
        let text = engine.read_cache_status();
        assert!(text.contains("Odd") && text.contains("is not a full path"), "{text}");
    }

    #[test]
    fn undoing_a_world_restore_leaves_the_cluster_alone() {
        let root = Fixture::new();
        let cluster = root.0.join("shared").to_string_lossy().into_owned();
        let member = |id: &str| Server {
            cluster_id: "C1".into(),
            cluster_dir: cluster.clone(),
            include_cluster: true,
            ..root.server(id)
        };
        let (own, peers) = (member("own"), [member("one"), member("two")]);
        fs::create_dir_all(own.saves_dir()).unwrap();
        fs::write(own.saves_dir().join("TheIsland_WP.ark"), "world").unwrap();
        let data = Path::new(&cluster).join("clusters").join("C1");
        fs::create_dir_all(&data).unwrap();
        fs::write(data.join("upload"), "cluster").unwrap();
        let engine = root.engine(vec![own.clone(), peers[0].clone(), peers[1].clone()]);
        assert!(engine.backup_blocking(0, &own, true, false));
        let (archive, _) = backup::list(&own.backups_dir()).pop().unwrap();
        for (i, peer) in peers.iter().enumerate() {
            let mut live = engine.live();
            live[i + 1].state = State::Running;
            live[i + 1].applied_line = launch::arguments(peer);
            live[i + 1].recovery_run = RunFiles::capture(peer, &live[i + 1].applied_line);
            live[i + 1].run_binds = Some(launch::effective(peer));
        }
        let targets = engine.restore_targets(&own);
        backup::restore_owned(&archive, &targets, &backup::Pick::World, false).unwrap();
        let held = engine.reserve_restore("own", None, false);
        assert!(held.is_ok(), "{:?}", held.err());
        drop(held);
        // The undo of a cluster restore still needs them all stopped, and names them together.
        backup::restore_owned(&archive, &targets, &backup::Pick::Cluster, false).unwrap();
        let why = engine.reserve_restore("own", None, false).err().unwrap();
        assert!(why.contains("one") && why.contains("two"), "{why}");
    }

    #[test]
    fn legacy_recovery_rechecks_peers_and_risky_actions_without_requiring_the_cli() {
        let root = Fixture::new();
        let mut own = root.server("own");
        own.tool_access = crate::config::CONTROL;
        let mut peer = own.clone();
        peer.endpoint = "peer".into();
        peer.tool_access = crate::config::WATCH_ONLY;
        fs::create_dir_all(own.saves_dir()).unwrap();
        let engine = root.engine(vec![own.clone(), peer]);
        {
            let mut cfg = engine.config();
            cfg.cli_enabled = false;
            cfg.cli_allow_risky = true;
        }
        let reserve = || engine.reserve_restore_as("own", Some(&backup::Pick::World), false, RecoveryAccess::Legacy);
        assert_eq!(reserve().err().as_deref(), Some(crate::ipc::AFFECTS_HIDDEN_SERVER));
        assert_eq!(
            engine.wipe_with_access(0, &own, RecoveryAccess::Legacy, || ()).unwrap_err(),
            crate::ipc::AFFECTS_HIDDEN_SERVER
        );
        engine.config().servers[1].tool_access = crate::config::CONTROL;
        let held = reserve();
        assert!(held.is_ok(), "{:?}", held.err());
        drop(held);
        assert!(engine.reserve_tool_restore("own").is_err());
        engine.config().cli_allow_risky = false;
        assert!(reserve().is_err());
        engine.config().cli_allow_risky = true;
        engine.config().servers[0].tool_access = crate::config::WATCH_ONLY;
        assert!(reserve().is_err());
    }

    #[test]
    fn an_unreadable_run_blocks_only_restores_it_may_share_files_with() {
        let root = Fixture::new();
        let cluster = root.0.join("shared").to_string_lossy().into_owned();
        let own = Server {
            cluster_id: "C1".into(),
            cluster_dir: cluster,
            ..root.server("own")
        };
        let other = root.server("other");
        fs::create_dir_all(own.saves_dir()).unwrap();
        let engine = root.engine(vec![own, other.clone()]);
        {
            let mut live = engine.live();
            live[1].state = State::Running;
            live[1].run_binds = Some(launch::Effective {
                guessed: true,
                ..launch::effective(&other)
            });
        }
        let held = engine.reserve_restore("own", Some(&backup::Pick::World), false);
        assert!(held.is_ok(), "{:?}", held.err());
        drop(held);
        assert!(
            engine.reserve_restore("own", Some(&backup::Pick::Cluster), false).is_err(),
            "its launch options may put it in any cluster"
        );
        let folder = engine.server(0).unwrap().folder;
        engine.config().servers[1].folder = folder;
        assert!(
            engine.reserve_restore("own", Some(&backup::Pick::World), false).is_err(),
            "nor can its save folder be told on the same install"
        );
    }

    #[test]
    fn an_on_disk_repair_marker_disables_smart_copy_without_a_rollback_manifest() {
        let root = Fixture::new();
        let server = root.server("server");
        let install = Path::new(&server.folder);
        assert!(repair_copy_mode(true, false, steam::needs_repair(install)));
        steam::mark_repair(install).unwrap();
        assert!(server.rollback_manifest.is_empty());
        assert!(!repair_copy_mode(true, false, steam::needs_repair(install)));
    }

    #[test]
    fn a_copying_transfer_blocks_world_and_settings_backups() {
        let root = Fixture::new();
        let server = root.server("server");
        let engine = root.engine(vec![server.clone()]);
        let _files = FileClaim::take(&[Path::new(&server.folder), &root.0.join("moved")]).unwrap();
        engine.live()[0].state = State::Installing;
        assert!(engine.backup_as(0, Some(&server.endpoint), BackupKind::Full).is_err());
        assert!(engine.reserve_settings_zip(0, &server.endpoint).is_err());
        assert!(
            Engine::backup_file_claim(&server).is_err(),
            "a sibling or delayed worker cannot enter the physical source either"
        );
        assert!(!engine.live()[0].backing_up && !engine.live()[0].settings_zip);
    }

    #[cfg(windows)]
    #[test]
    fn world_restore_refuses_a_running_siblings_active_save_junction() {
        let root = Fixture::new();
        let own = root.server("own");
        let peer = root.server("peer");
        let active = Server {
            extra_args: "?AltSaveDirectoryName=Previous".into(),
            ..peer.clone()
        };
        fs::create_dir_all(own.saves_dir()).unwrap();
        fs::create_dir_all(active.saves_dir().parent().unwrap()).unwrap();
        assert!(crate::paths::junction(&active.saves_dir(), &own.saves_dir()));
        let engine = root.engine(vec![own.clone(), peer]);
        {
            let mut live = engine.live();
            live[1].state = State::Running;
            live[1].run_binds = Some(launch::effective(&active));
            live[1].applied_line = launch::arguments(&active);
            live[1].recovery_run = RunFiles::capture(&active, &live[1].applied_line);
        }
        assert!(engine.reserve_restore(&own.endpoint, Some(&backup::Pick::World), false).is_err());
        assert_eq!(engine.state_of(0), Some(State::Stopped));
        engine.live()[1].state = State::Stopped;
        let held = engine.reserve_restore(&own.endpoint, Some(&backup::Pick::World), false).unwrap();
        assert!(engine.file_work_running());
        drop(held);
        assert!(!engine.file_work_running());
    }

    #[test]
    fn a_player_who_is_online_is_never_restored() {
        let root = Fixture::new();
        let server = root.server("server");
        fs::create_dir_all(server.saves_dir()).unwrap();
        let engine = root.engine(vec![server.clone()]);
        {
            let mut live = engine.live();
            live[0].state = State::Running;
            live[0].run_binds = Some(launch::effective(&server));
            live[0].applied_line = launch::arguments(&server);
            live[0].recovery_run = RunFiles::capture(&server, &live[0].applied_line);
            live[0].players.push(crate::logwatch::Player {
                name: "Rex".into(),
                id: "0002ABCD".into(),
                profile: String::new(),
            });
        }
        let one = |file: &str| {
            engine
                .reserve_restore(&server.endpoint, Some(&backup::Pick::One(file.into())), true)
                .err()
        };
        assert_eq!(one("0002abcd.arkprofile").as_deref(), Some(restore::PLAYER_ONLINE));
        assert_eq!(one("0002abce.arkprofile"), None, "somebody else, who is logged out");
        engine.live()[0].players.clear();
        assert_eq!(one("0002abcd.arkprofile"), None);
    }

    #[test]
    fn removal_previews_the_external_backup_as_retained() {
        let root = Fixture::new();
        let server = Server {
            backup_dir: root.0.join("external-backups").to_string_lossy().into_owned(),
            ..root.server("server")
        };
        let preview = removal_preview(&server);
        assert!(preview.contains(&(server.saves_dir(), true)));
        assert!(preview.contains(&(server.backups_dir(), false)));
    }

    /// Writes a world and gives its path.
    fn world_in(server: &Server, folder: &str) -> PathBuf {
        let folder = Path::new(&server.folder).join("ShooterGame").join("Saved").join(folder);
        fs::create_dir_all(&folder).unwrap();
        let world = folder.join("TheIsland_WP.ark");
        fs::write(&world, "world").unwrap();
        world
    }

    #[cfg(windows)]
    #[test]
    fn a_wipe_under_an_alt_save_folder_takes_that_world_and_no_other() {
        for alt in ["plain", "a/b", "c\\d"] {
            let root = Fixture::new();
            let server = Server {
                extra_args: format!("?AltSaveDirectoryName={alt}"),
                backup_dir: root.0.join("backups").to_string_lossy().into_owned(),
                ..root.server("server")
            };
            let (own, usual) = (
                world_in(&server, &format!("{alt}/TheIsland_WP")),
                world_in(&server, "SavedArks/TheIsland_WP"),
            );
            let engine = root.engine(vec![server.clone()]);
            engine.wipe_now(0).unwrap();
            assert!(!own.exists(), "{alt}: the server's own world is wiped");
            assert!(usual.exists(), "{alt}: a world the server doesn't use stays");
        }
    }

    #[test]
    fn an_alt_save_folder_that_cant_be_followed_backs_up_wipes_and_restores_nothing() {
        for alt in ["..\\Shared", "a/../b", "a//b", "C:x", "/a", "a/...", ""] {
            let root = Fixture::new();
            let server = Server {
                extra_args: format!("?AltSaveDirectoryName={alt}"),
                backup_dir: root.0.join("backups").to_string_lossy().into_owned(),
                ..root.server("server")
            };
            let usual = world_in(&server, "SavedArks/TheIsland_WP");
            let engine = root.engine(vec![server.clone()]);
            assert!(engine.wipe_now(0).is_err(), "{alt}");
            assert!(usual.exists(), "{alt}: the map's usual world isn't this server's");
            assert!(
                engine.reserve_restore("server", Some(&backup::Pick::World), false).is_err(),
                "{alt}"
            );
            assert!(engine.backup_picked(0, &server, true, false, false, false, None).is_none(), "{alt}");
        }
    }

    #[cfg(windows)]
    #[test]
    fn a_world_in_the_old_and_the_real_alt_folder_is_never_guessed_between() {
        let root = Fixture::new();
        let server = Server {
            extra_args: "?AltSaveDirectoryName=plain".into(),
            backup_dir: root.0.join("backups").to_string_lossy().into_owned(),
            ..root.server("server")
        };
        let (own, old) = (world_in(&server, "plain/TheIsland_WP"), world_in(&server, "SavedArks/plain"));
        let engine = root.engine(vec![server.clone()]);
        let wiped = engine.wipe_now(0).unwrap_err();
        assert!(wiped.contains("SavedArks") && own.exists() && old.exists(), "{wiped}");
        let restored = engine.reserve_restore("server", Some(&backup::Pick::World), false).err().unwrap();
        assert!(restored.contains("SavedArks"), "{restored}");
        fs::remove_file(old).unwrap();
        assert!(engine.reserve_restore("server", Some(&backup::Pick::World), false).is_ok());
        engine.wipe_now(0).unwrap();
        assert!(!own.exists());
    }

    /// A server on the install of `server`, with its own id and launch options.
    fn beside(server: &Server, id: &str, map: &str, extra_args: &str) -> Server {
        Server {
            endpoint: id.into(),
            name: id.into(),
            map: map.into(),
            extra_args: extra_args.into(),
            ..server.clone()
        }
    }

    /// Marks the server at `index` up with this launch line.
    fn running(engine: &Engine, index: usize, line: &str) {
        let server = engine.server(index).unwrap();
        let mut live = engine.live();
        live[index].state = State::Running;
        live[index].applied_line = line.into();
        live[index].recovery_run = RunFiles::capture(&server, line);
        live[index].run_binds = Some(launch::effective_line(line, &server));
    }

    #[cfg(windows)]
    #[test]
    fn a_world_another_server_uses_is_never_called_this_ones() {
        let root = Fixture::new();
        let backups = root.0.join("backups").to_string_lossy().into_owned();
        let server = Server {
            extra_args: "?AltSaveDirectoryName=TheCenter_WP".into(),
            backup_dir: backups,
            ..root.server("server")
        };
        let (own, theirs) = (
            world_in(&server, "TheCenter_WP/TheIsland_WP"),
            world_in(&server, "SavedArks/TheCenter_WP"),
        );
        // Its world is in SavedArks\TheCenter_WP, with a file of this one's name beside it.
        let engine = root.engine(vec![server.clone(), beside(&server, "center", "TheCenter_WP", "")]);
        assert!(engine.reserve_restore("server", Some(&backup::Pick::World), false).is_ok());
        engine.wipe_now(0).unwrap();
        assert!(!own.exists() && theirs.exists());
        // One whose place can't be told may use it, so nothing is done and nobody is told to move it.
        world_in(&server, "TheCenter_WP/TheIsland_WP");
        let engine = root.engine(vec![
            server.clone(),
            beside(&server, "lost", "TheCenter_WP", "?AltSaveDirectoryName=..\\x"),
        ]);
        for why in [
            engine.wipe_now(0).unwrap_err(),
            engine.reserve_restore("server", Some(&backup::Pick::World), false).err().unwrap(),
        ] {
            assert!(why.contains("lost") && !why.contains("Move"), "{why}");
        }
        let engine = root.engine(vec![server.clone(), beside(&server, "unread", "Extinction_WP", "")]);
        engine.live()[1].state = State::Running;
        engine.live()[1].applied_line = "?".into();
        for why in [
            engine.wipe_now(0).unwrap_err(),
            engine.reserve_restore("server", Some(&backup::Pick::World), false).err().unwrap(),
        ] {
            assert!(why.contains("unread") && !why.contains("Move"), "{why}");
        }
        assert!(own.exists() && theirs.exists());
    }

    #[cfg(windows)]
    #[test]
    fn one_world_reached_twice_is_one() {
        let root = Fixture::new();
        let server = Server {
            extra_args: "?AltSaveDirectoryName=plain".into(),
            backup_dir: root.0.join("backups").to_string_lossy().into_owned(),
            ..root.server("server")
        };
        let own = world_in(&server, "plain/TheIsland_WP");
        let saved = Path::new(&server.folder).join("ShooterGame").join("Saved");
        fs::create_dir_all(saved.join("SavedArks")).unwrap();
        assert!(crate::paths::junction(
            &saved.join("SavedArks").join("plain"),
            &saved.join("plain").join("TheIsland_WP")
        ));
        let engine = root.engine(vec![server]);
        assert!(engine.reserve_restore("server", Some(&backup::Pick::World), false).is_ok());
        engine.wipe_now(0).unwrap();
        assert!(!own.exists());
    }

    #[cfg(windows)]
    #[test]
    fn a_wipe_holds_a_server_whose_saves_lie_in_the_same_tree() {
        for (mine, theirs) in [("x", "x/TheIsland_WP"), ("x/TheIsland_WP", "x")] {
            let root = Fixture::new();
            let server = Server {
                extra_args: format!("?AltSaveDirectoryName={mine}"),
                backup_dir: root.0.join("backups").to_string_lossy().into_owned(),
                ..root.server("server")
            };
            // The folder one of them keeps its world in is below the other's.
            let map = if mine == "x" { "TheCenter_WP" } else { "TheIsland_WP" };
            let peer = beside(&server, "peer", map, &format!("?AltSaveDirectoryName={theirs}"));
            let own = world_in(&server, &format!("{mine}/TheIsland_WP"));
            let peer_world = world_in(&peer, &format!("{theirs}/{map}"));
            let engine = root.engine(vec![server.clone(), peer.clone()]);
            assert!(contains_folder(&server.saves_dir(), &peer.saves_dir()) || contains_folder(&peer.saves_dir(), &server.saves_dir()));
            running(&engine, 1, &format!("start {map}?Port=1?AltSaveDirectoryName={theirs} -log"));
            let why = engine.wipe_now(0).unwrap_err();
            assert!(why.contains("peer") && own.exists(), "{why}");
            assert!(engine.reserve_restore("server", Some(&backup::Pick::World), false).is_err());
            engine.live()[1].state = State::Stopped;
            assert_eq!(engine.hold_saves(0), Ok(vec![1]));
            assert_eq!(engine.state_of(1), Some(State::Busy), "held while it is wiped");
            engine.release_all(&[1]);
            if mine == "x" {
                let _ = engine.wipe_now(0);
                assert!(peer_world.exists(), "the stopped peer keeps its own nested world");
            }
        }
    }

    #[test]
    fn a_wipe_goes_by_the_map_a_server_was_started_with() {
        let root = Fixture::new();
        let server = Server {
            backup_dir: root.0.join("backups").to_string_lossy().into_owned(),
            ..root.server("server")
        };
        let own = world_in(&server, "SavedArks/TheIsland_WP");
        // Its map was changed while it runs, with no option anywhere.
        let engine = root.engine(vec![server.clone(), beside(&server, "peer", "TheCenter_WP", "")]);
        running(&engine, 1, "start TheIsland_WP?Port=1 -log");
        let why = engine.wipe_now(0).unwrap_err();
        assert!(why.contains("peer") && own.exists(), "{why}");
    }

    #[test]
    fn a_server_whose_place_cant_be_followed_counts_as_anywhere_on_its_install() {
        let root = Fixture::new();
        let server = Server {
            backup_dir: root.0.join("backups").to_string_lossy().into_owned(),
            ..root.server("server")
        };
        let own = world_in(&server, "SavedArks/TheIsland_WP");
        let lost = beside(&server, "lost", "TheCenter_WP", "?AltSaveDirectoryName=..\\Saved\\SavedArks");
        let away = Server {
            folder: root.server("away").folder,
            ..beside(&server, "away", "TheCenter_WP", "?AltSaveDirectoryName=..\\x")
        };
        let engine = root.engine(vec![server.clone(), lost, away]);
        running(&engine, 2, "start TheCenter_WP?Port=2?AltSaveDirectoryName=..\\x -log");
        assert_eq!(
            engine.hold_saves(0),
            Ok(vec![1]),
            "held while stopped, and one on another install isn't in the way"
        );
        engine.live()[1].state = State::Stopped;
        running(
            &engine,
            1,
            "start TheCenter_WP?Port=1?AltSaveDirectoryName=..\\Saved\\SavedArks -log",
        );
        let why = engine.wipe_now(0).unwrap_err();
        assert!(why.contains("lost") && !why.contains("away") && own.exists(), "{why}");
        let why = engine.reserve_restore("server", Some(&backup::Pick::World), false).err().unwrap();
        assert!(why.contains("lost"), "{why}");
        // Its option was corrected since, but it still runs with the old one.
        engine.config().servers[1].extra_args = "?AltSaveDirectoryName=other".into();
        assert!(engine.wipe_now(0).unwrap_err().contains("lost"));
        assert!(engine
            .reserve_restore("server", Some(&backup::Pick::World), false)
            .err()
            .unwrap()
            .contains("lost"));
        assert!(own.exists());
    }

    #[test]
    fn only_what_touches_the_world_is_refused_and_a_setup_can_be_undone() {
        let root = Fixture::new();
        let plain = Server {
            backup_dir: root.0.join("backups").to_string_lossy().into_owned(),
            ..root.server("server")
        };
        world_in(&plain, "SavedArks/TheIsland_WP");
        let engine = root.engine(vec![plain.clone()]);
        assert!(engine.backup_blocking(0, &plain, true, false));
        let (archive, _) = backup::list(&plain.backups_dir()).pop().unwrap();
        {
            let held = engine.reserve_restore("server", Some(&backup::Pick::ServerSetup), false).unwrap();
            assert_eq!(
                backup::restore_owned(&archive, &held.targets, &backup::Pick::ServerSetup, false).unwrap(),
                1
            );
        }
        for option in ["?AltSaveDirectoryName=..\\x", "?AltSaveDirectoryName="] {
            engine.config().servers[0].extra_args = option.into();
            for pick in [
                backup::Pick::Settings,
                backup::Pick::ModData,
                backup::Pick::ServerSetup,
                backup::Pick::One("Game.ini".into()),
            ] {
                let held = engine.reserve_restore("server", Some(&pick), false);
                assert!(held.is_ok(), "{option}: {:?}", held.err());
            }
            for pick in [
                backup::Pick::World,
                backup::Pick::Everything,
                backup::Pick::Players,
                backup::Pick::One("1.arkprofile".into()),
            ] {
                let why = engine.reserve_restore("server", Some(&pick), false).err().unwrap();
                assert!(why.contains("?AltSaveDirectoryName"), "{why}");
            }
            assert!(engine.wipe_now(0).unwrap_err().contains("?AltSaveDirectoryName"));
            assert!(engine
                .backup_picked(0, &engine.server(0).unwrap(), true, false, false, false, None)
                .is_none());
            assert!(engine.live()[0]
                .log
                .iter()
                .any(|line| line.contains("No backup was made") && line.contains("?AltSaveDirectoryName")));
        }
        let held = engine
            .reserve_restore("server", None, false)
            .unwrap_or_else(|why| panic!("the setup can be undone: {why}"));
        assert_eq!(backup::undo_restore(&held.targets).unwrap().len(), 1);
        drop(held);
        // An undo that holds a world still goes by where it is.
        engine.config().servers[0].extra_args.clear();
        {
            let held = engine.reserve_restore("server", Some(&backup::Pick::World), false).unwrap();
            assert_eq!(
                backup::restore_owned(&archive, &held.targets, &backup::Pick::World, false).unwrap(),
                1
            );
        }
        engine.config().servers[0].extra_args = "?AltSaveDirectoryName=..\\x".into();
        assert!(engine
            .reserve_restore("server", None, false)
            .err()
            .unwrap()
            .contains("?AltSaveDirectoryName"));
    }

    #[test]
    fn a_rollback_is_refused_and_an_update_says_there_is_no_backup() {
        let root = Fixture::new();
        let server = Server {
            extra_args: "?AltSaveDirectoryName=..\\x".into(),
            backup_dir: root.0.join("backups").to_string_lossy().into_owned(),
            ..root.server("server")
        };
        fs::create_dir_all(server.win64()).unwrap();
        fs::write(server.server_exe(), "").unwrap();
        let config = Config {
            servers: vec![server.clone()],
            servers_folder: root.0.to_string_lossy().into_owned(),
            update_retries: 1,
            steamcmd_path: root.0.join("steamcmd.exe").to_string_lossy().into_owned(),
            no_save: true,
            ..Config::default()
        };
        fs::write(&config.steamcmd_path, "").unwrap();
        let engine = Engine::new(config, false);
        engine.rollback(0, "123".into(), true);
        let until = std::time::Instant::now() + std::time::Duration::from_secs(20);
        while engine.state_of(0) != Some(State::Stopped) && std::time::Instant::now() < until {
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        let said: Vec<String> = lock(&engine.toasts).iter().map(|t| t.text.clone()).collect();
        assert!(
            said.iter().any(|t| t.contains("was not rolled back") && t.contains("backup")),
            "{said:?}"
        );
        let told = |engine: &Engine| {
            lock(&engine.notices)
                .list()
                .iter()
                .filter(|n| n.text.contains("No backup was made") && n.text.contains("?AltSaveDirectoryName"))
                .count()
        };
        assert_eq!(told(&engine), 1, "why, where somebody sees it");
        let engine = Engine::new(engine.config().clone(), false);
        engine.update_blocking(0, &server, false);
        assert_eq!(told(&engine), 1, "an update has no backup either");
    }

    #[test]
    fn a_mod_data_restore_cannot_write_through_a_reserved_world_folder() {
        let root = Fixture::new();
        let server = Server {
            extra_args: "?AltSaveDirectoryName=SaveGames".into(),
            ..root.server("server")
        };
        let peer = beside(&server, "peer", "TheCenter_WP", "");
        let engine = root.engine(vec![server, peer]);
        assert!(engine.reserve_restore("server", Some(&backup::Pick::ModData), false).is_err());
        assert!(engine.reserve_restore("server", Some(&backup::Pick::ServerSetup), false).is_ok());
        assert!(engine.reserve_restore("peer", Some(&backup::Pick::ModData), false).is_err());
    }

    #[test]
    fn targets_with_profiles_keeps_other_clusters_in_others_and_rejects_traversal_cluster_id() {
        let root = Fixture::new();
        let cluster_base = root.0.join("shared-clusters");
        let shared = cluster_base.to_string_lossy().into_owned();
        let one = Server {
            cluster_id: "alpha".into(),
            cluster_dir: shared.clone(),
            include_cluster: true,
            ..root.server("one")
        };
        let peer_same = Server {
            cluster_id: "alpha".into(),
            cluster_dir: shared.clone(),
            include_cluster: true,
            ..root.server("peer-same")
        };
        let peer_other = Server {
            cluster_id: "beta".into(),
            cluster_dir: shared.clone(),
            include_cluster: true,
            ..root.server("peer-other")
        };
        let profiles: Vec<FileProfile> = vec![(0, one.clone(), Ok(None)), (1, peer_same, Ok(None)), (2, peer_other, Ok(None))];
        let targets = targets_with_profiles(&profiles, &one);
        let others = targets.others.unwrap();
        assert!(
            others.iter().any(|p| p == &cluster_base.join("clusters").join("beta")),
            "another server's cluster must remain protected in others: {others:?}"
        );
        assert!(
            !others.iter().any(|p| p == &cluster_base.join("clusters").join("alpha")),
            "own shared cluster is allowed"
        );
        // Traversal cluster_id must never be archived by backup_picked.
        let mut evil = one;
        evil.cluster_id = "../secret".into();
        let world_dir = evil.saves_dir();
        fs::create_dir_all(&world_dir).unwrap();
        fs::write(world_dir.join("TheIsland_WP.ark"), "world").unwrap();
        let engine = root.engine(vec![evil.clone()]);
        assert!(engine.backup_picked(0, &evil, true, false, false, false, None).is_none());
    }
}
