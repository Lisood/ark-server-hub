//! Copying or moving a whole server, files and all. The files go on a background thread, and the
//! server shows as installing, so the usual Cancel works and nothing can start it halfway.
use super::*;
use crate::paths::host::same_written;
use crate::paths::{self, rename_new, FileId};

/// True when the two paths are on different drives or filesystems, where a rename can't do a move.
#[cfg(windows)]
pub(super) fn other_volume(from: &str, to: &str) -> bool {
    let drive = |path: &str| {
        Path::new(path.trim())
            .components()
            .next()
            .map(|c| c.as_os_str().to_ascii_lowercase())
    };
    drive(from) != drive(to)
}

/// True when the nearest existing ancestors of two absolute paths lie on different mounts or devices.
#[cfg(target_os = "linux")]
pub(super) fn other_volume(from: &str, to: &str) -> bool {
    use std::os::fd::AsFd;
    let (from, to) = (Path::new(from.trim()), Path::new(to.trim()));
    if !from.is_absolute() || !to.is_absolute() || paths::host::refused(from) || paths::host::refused(to) {
        return false;
    }
    let mount_of = |path: &Path| {
        path.ancestors().find_map(|ancestor| {
            let dir = fs::File::open(ancestor).ok()?;
            crate::linux::fs::identity(dir.as_fd()).ok()
        })
    };
    match (mount_of(from), mount_of(to)) {
        (Some(a), Some(b)) => !a.same_mount(b),
        _ => false,
    }
}

#[cfg(not(any(windows, target_os = "linux")))]
pub(super) fn other_volume(_from: &str, _to: &str) -> bool {
    false
}

/// Either folder holds the other, by name or once links are followed. One that can't be followed,
/// as a link to a folder that's gone, counts as overlapping, so nothing is copied into it.
pub(super) fn overlap(a: &Path, b: &Path) -> bool {
    let real = crate::paths::Real::of(a).and_then(|a| Ok((a, crate::paths::Real::of(b)?))).ok();
    contains_folder(a, b) || contains_folder(b, a) || real.is_none_or(|(a, b)| a.overlaps(&b))
}

/// Why a copy can't go in a folder another server has.
const FOLDER_TAKEN: &str = "Another server already uses that folder";

/// What a claim holds its folders for. Backups and starts go on beside each other and one another;
/// anything else (a copy, move, restore or deletion) has its folders to itself.
#[derive(Clone, Copy, PartialEq)]
enum Use {
    Alone,
    Backup,
    Start,
}

/// Folders a copy or move is writing to or taking away, a backup is reading or a start is preparing
/// right now, links followed.
static CLAIMED: Mutex<Vec<(crate::paths::Real, Use)>> = Mutex::new(Vec::new());

const CLAIM_POLL: Duration = Duration::from_millis(200);

/// Folders held for one task until this is dropped, so two transfers can't write into the same new
/// folder, or one into a folder another is taking away. Taken before anything is checked or copied.
pub(crate) struct Claim(Vec<crate::paths::Real>, Use);

/// Tells whoever waits on a background copy, move or deletion whether it ended as asked: `true` only when it
/// did. Nobody waiting is fine, and a sender dropped unsent reads as a failure on the other end.
pub(super) fn report<T>(finished: Option<mpsc::Sender<T>>, ended: T) {
    if let Some(finished) = finished {
        let _ = finished.send(ended);
    }
}

/// The folders as they are on disk. It reads the disk, so it's done before the list is held.
/// A blank path would hold every folder; the checks after a claim refuse it anyway.
fn real_folders<'a>(folders: impl IntoIterator<Item = &'a Path>) -> io::Result<Vec<crate::paths::Real>> {
    folders
        .into_iter()
        .filter(|folder| !folder.as_os_str().to_string_lossy().trim().is_empty())
        .map(|folder| {
            if !folder.is_absolute() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("{} is not a full folder path", folder.display()),
                ));
            }
            crate::paths::Real::of(folder)
                .map_err(|error| io::Error::new(error.kind(), format!("{} can't be checked ({error})", folder.display())))
        })
        .collect()
}

impl Claim {
    /// For a task that must have the folders to itself.
    pub(crate) fn take(folders: &[&Path]) -> Result<Self, String> {
        let real = real_folders(folders.iter().copied()).map_err(|error| error.to_string())?;
        Self::hold(real, Use::Alone)
    }

    /// For a backup, which only keeps out what takes the files away or replaces them.
    pub(crate) fn backup(folders: &[&Path]) -> io::Result<Self> {
        Self::hold(real_folders(folders.iter().copied())?, Use::Backup).map_err(io::Error::other)
    }

    /// For a start, which `writes` the first folders and only uses the `others` where they can be
    /// checked. Waits up to `wait` for whatever holds them, asking `go_on` each time; `go_on` is told
    /// whether only a backup of what it writes is in the way, which after the wait no longer is.
    pub(super) fn start(
        writes: &[PathBuf],
        others: &[PathBuf],
        wait: Duration,
        mut go_on: impl FnMut(bool) -> Result<(), String>,
    ) -> Result<Self, String> {
        let own = real_folders(writes.iter().map(PathBuf::as_path)).map_err(|error| error.to_string())?;
        let others = others.iter().filter_map(|folder| real_folders([folder.as_path()]).ok()).flatten();
        let all: Vec<_> = own.iter().cloned().chain(others).collect();
        let until = Instant::now() + wait;
        loop {
            let last = Instant::now() >= until;
            let backup = match Self::hold(all.clone(), Use::Start) {
                Err(why) if last => return Err(why),
                Err(_) => false,
                Ok(claim) => {
                    let read = lock(&CLAIMED)
                        .iter()
                        .any(|(held, used)| *used == Use::Backup && own.iter().any(|folder| held.overlaps(folder)));
                    if last || !read {
                        return Ok(claim);
                    }
                    true
                }
            };
            go_on(backup)?;
            thread::sleep(CLAIM_POLL);
        }
    }

    fn hold(real: Vec<crate::paths::Real>, used: Use) -> Result<Self, String> {
        let mut claimed = lock(&CLAIMED);
        let clash = |(held, by): &(crate::paths::Real, Use)| {
            (*by == Use::Alone || used == Use::Alone) && real.iter().any(|folder| held.overlaps(folder))
        };
        if claimed.iter().any(clash) {
            return Err("Another copy or move, backup or other task is using that folder. Wait for it to finish first".into());
        }
        claimed.extend(real.iter().map(|folder| (folder.clone(), used)));
        Ok(Self(real, used))
    }

    pub(super) fn still_covers(&self, folder: &Path) -> bool {
        crate::paths::Real::of(folder).is_ok_and(|now| self.0.contains(&now))
    }
}

impl Drop for Claim {
    fn drop(&mut self) {
        let mut claimed = lock(&CLAIMED);
        for folder in &self.0 {
            if let Some(at) = claimed.iter().position(|(held, used)| held == folder && *used == self.1) {
                claimed.remove(at);
            }
        }
    }
}

/// A new folder beside `to` for a copy to fill, named so it can't be anyone else's. Only once every
/// file is in is it renamed to `to`, so a failed copy never leaves a half folder there, and cleaning
/// up after one never touches what's at `to`.
/// `servers` are the install folders in the settings, which a leftover one is never removed as.
fn staging_for(to: &Path, servers: &[String]) -> io::Result<PathBuf> {
    let (Some(parent), Some(name)) = (to.parent(), to.file_name()) else {
        return Err(io::Error::other("that folder can't be copied to"));
    };
    fs::create_dir_all(parent)?;
    let prefix = format!(".{}.hub-copy-", name.to_string_lossy());
    remove_stale_staging(parent, &prefix, servers);
    let staging = parent.join(format!("{prefix}{}", crate::config::new_id()));
    fs::create_dir(&staging)?;
    // This mark stays beside the payload, never in it, so a source file with this name is ordinary data.
    if let Err(error) = fs::write(staging.join(STAGING_MARK), b"") {
        let _ = fs::remove_dir(&staging);
        return Err(error);
    }
    Ok(staging)
}

/// The file inside a folder a copy is still filling. Only a folder holding it is ever cleared as left over.
const STAGING_MARK: &str = ".hub-copy-in-progress";

/// Clears what copies to the same folder left beside it when the app closed halfway. Only a real folder
/// with this app's name for one and its mark inside goes, never one a server in `servers` uses, holds
/// or sits in (such as one recovered and set up as an install), and never one a copy or move here holds.
fn remove_stale_staging(parent: &Path, prefix: &str, servers: &[String]) -> usize {
    let prefix = prefix.to_lowercase();
    remove_unused(staging_in(parent, |name| name.to_lowercase().starts_with(&prefix)), servers)
}

/// The marked folders in `parent` a copy here may have left, whose names `wanted` agrees to.
fn staging_in(parent: &Path, wanted: impl Fn(&str) -> bool) -> Vec<PathBuf> {
    let ours = |name: &str| {
        let id = name.to_lowercase().rsplit_once(".hub-copy-").map(|(_, id)| id.to_string());
        name.starts_with('.') && wanted(name) && id.is_some_and(|id| id.len() == 16 && id.bytes().all(|b| b.is_ascii_hexdigit()))
    };
    let found = fs::read_dir(parent).into_iter().flatten().flatten();
    let named = found.filter(|entry| entry.file_name().to_str().is_some_and(ours) && entry.file_type().is_ok_and(|kind| kind.is_dir()));
    let marked = named.map(|entry| entry.path()).filter(|path| {
        let mark = path.join(STAGING_MARK);
        paths::reject_reparse_root(path).is_ok()
            && paths::reject_reparse_root(&mark).is_ok()
            && fs::symlink_metadata(mark).is_ok_and(|meta| meta.is_file() && meta.len() == 0)
    });
    marked.collect()
}

/// Removes those of `found` no server uses and no task holds. Returns how many went.
fn remove_unused(found: Vec<PathBuf>, servers: &[String]) -> usize {
    let used = |path: &Path| {
        servers.iter().filter(|folder| !folder.trim().is_empty()).any(|folder| {
            let folder = Path::new(folder);
            crate::engine::same_folder(folder, path) || overlap(folder, path)
        })
    };
    let claimed = |path: &Path| {
        let Ok(real) = crate::paths::Real::of(path) else { return true };
        lock(&CLAIMED).iter().any(|(held, _)| held.overlaps(&real))
    };
    found
        .into_iter()
        .filter(|path| !used(path) && !claimed(path))
        .filter(|path| fs::remove_dir_all(path).is_ok())
        .count()
}

/// A server's place in the list, found again by its id, as servers can be removed or added while
/// files copy, and the name can be edited meanwhile. A server with no id yet falls back to name and folder.
#[derive(Clone)]
struct Key {
    endpoint: String,
    name: String,
    folder: String,
}

impl Key {
    fn of(engine: &Engine, index: usize) -> Option<Self> {
        engine.server(index).map(|s| Self {
            endpoint: s.endpoint,
            name: s.name,
            folder: s.folder,
        })
    }

    fn find(&self, engine: &Engine) -> Option<usize> {
        let same = |s: &Server| {
            if self.endpoint.is_empty() {
                s.name == self.name && s.folder == self.folder
            } else {
                s.endpoint == self.endpoint
            }
        };
        engine.config().servers.iter().position(same)
    }
}

impl Engine {
    /// Clears what copies and moves cut off by the app closing left beside the installs. `opened` is when the
    /// app did, so none of it can belong to a copy begun since.
    pub(super) fn clear_stale_copies(&self, opened: SystemTime) {
        let mut parents: Vec<PathBuf> = {
            let config = self.config();
            config
                .servers
                .iter()
                .filter(|s| !s.folder.trim().is_empty())
                .filter_map(|s| Path::new(&s.folder).parent().map(Path::to_path_buf))
                .chain([config.default_servers_folder()])
                .collect()
        };
        parents.sort();
        parents.dedup();
        let before = |path: &PathBuf| {
            fs::symlink_metadata(path)
                .and_then(|meta| meta.created())
                .is_ok_and(|made| made < opened)
        };
        let found: Vec<PathBuf> = parents
            .iter()
            .flat_map(|parent| staging_in(parent, |_| true))
            .filter(before)
            .collect();
        if let Some(servers) = self.staging_kept_by().filter(|_| !found.is_empty()) {
            let removed = remove_unused(found, &servers);
            if removed > 0 {
                write_app_log(
                    "app",
                    &format!("Removed {removed} unfinished copies of servers left from before the app closed"),
                );
            }
        }
    }

    /// The folders no leftover copy is removed from. None when a running server's aren't known, as it could
    /// keep data in any of them.
    fn staging_kept_by(&self) -> Option<Vec<String>> {
        let profiles = self.file_profiles();
        if profiles.iter().any(|(_, _, active)| active.is_err()) {
            return None;
        }
        let folders = profiles
            .into_iter()
            .flat_map(|(_, s, active)| [Some(s), active.ok().flatten()])
            .flatten()
            .flat_map(|s| data_folders(&s))
            .map(|p| p.to_string_lossy().into_owned());
        let config = self.config();
        Some(
            folders
                .chain([config.steamcmd_path.clone(), config.update_cache().to_string_lossy().into_owned()])
                .collect(),
        )
    }

    /// The backups kept inside the install at `folder`, which a copy of it leaves with the servers they are of.
    fn backups_inside(&self, folder: &str) -> Vec<PathBuf> {
        let root = Path::new(folder);
        let dirs: Vec<PathBuf> = self
            .config()
            .servers
            .iter()
            .map(Server::backups_dir)
            .filter(|dir| contains_folder(root, dir))
            .collect();
        // Written as the copy finds them, whatever slashes and case the setting has.
        let inside = dirs
            .iter()
            .map(|dir| root.join(dir.components().skip(root.components().count()).collect::<PathBuf>()));
        let mut found: Vec<PathBuf> = inside.flat_map(|dir| backup::outputs_in(&dir)).collect();
        found.sort();
        found.dedup();
        found
    }

    /// The server to copy from, once it's stopped and `target` is a new folder outside its own. The
    /// server stays held (Busy) when this succeeds, and the caller must give it back on any later
    /// failure, or the transfer must. When this fails nothing is held.
    fn transfer_source(&self, index: usize, target: &str) -> Result<Server, String> {
        let server = self.server(index).ok_or("No such server")?;
        // Checked and held in one step, so a start can't slip in between and then have its files copied.
        if !self.hold_listed(&[(index, server.endpoint.clone())]) {
            return Err("Stop the server first, and let any backup of it finish".into());
        }
        if self
            .server(index)
            .is_none_or(|current| recovery::input_key(&current) != recovery::input_key(&server))
        {
            self.release_all(&[index]);
            return Err(LIST_MOVED.into());
        }
        let checked = self.check_transfer(&server, target);
        if checked.is_err() {
            self.release_all(&[index]);
        }
        checked.map(|()| server)
    }

    fn check_transfer(&self, server: &Server, target: &str) -> Result<(), String> {
        if install_process(server).is_some() {
            return Err("Stop the server first".into());
        }
        let (from, to) = (Path::new(&server.folder), Path::new(target));
        if server.folder.trim().is_empty() || !from.is_dir() {
            return Err("This server has no files to copy yet. Install it first".into());
        }
        paths::check_transfer_name(to).map_err(|e| e.to_string())?;
        match fs::symlink_metadata(to) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(format!("The new folder couldn't be checked: {error}")),
            Ok(_) => return Err("That folder already exists".into()),
        }
        if overlap(from, to) {
            return Err("The new folder can't be inside the server's folder, or hold it".into());
        }
        // A stale lock would carry over as read-only files, and block removing the old folder.
        crate::ini::set_locked(&server.ini_dir(), false);
        Ok(())
    }

    /// Runs the file copy for `work`, which shows as installing. `others` stay busy meanwhile. Both stay
    /// held until `done` has committed or undone the transfer, so nothing starts or touches the files halfway.
    /// `done` gets where `work` is in the list once the copy ends, if it's still there. The files go into a
    /// folder of the copy's own, put at `to` only once all of them copied (`Ok`), so on any other result
    /// nothing is at `to` that this copy made. `claim` is let go last. `cancel` ends it, as the job's own Cancel does.
    #[allow(clippy::too_many_arguments)]
    fn copy_in_background(
        self: &Arc<Self>,
        work: usize,
        others: &[usize],
        from: String,
        to: String,
        skip: Vec<PathBuf>,
        claim: Claim,
        cancel: Arc<AtomicBool>,
        done: impl FnOnce(&Arc<Self>, Option<usize>, io::Result<()>, bool, &Claim, Option<FileId>) + Send + 'static,
    ) {
        let keys: Vec<Key> = others.iter().copied().chain([work]).filter_map(|i| Key::of(self, i)).collect();
        let work_key = Key::of(self, work);
        {
            let mut live = self.live();
            for i in others {
                if let Some(entry) = live.get_mut(*i) {
                    entry.state = State::Busy;
                }
            }
            if let Some(entry) = live.get_mut(work) {
                entry.state = State::Installing;
                entry.job = Some(Job::new("Copying files"));
                entry.cancel_job = cancel.clone();
            }
        }
        let engine = self.clone();
        thread::spawn(move || {
            // An unchecked launch could keep data in any old staging folder. Don't clear any.
            let protected = engine.staging_kept_by().unwrap_or_else(|| {
                Path::new(&to)
                    .parent()
                    .map(|parent| vec![parent.to_string_lossy().into_owned()])
                    .unwrap_or_default()
            });
            let (from_path, to_path) = (Path::new(&from), Path::new(&to));
            let checked = |path: &Path| {
                if claim.still_covers(path) {
                    Ok(())
                } else {
                    Err(io::Error::other("The physical location of the transfer changed"))
                }
            };
            let destination = (|| -> io::Result<PathBuf> {
                checked(from_path)?;
                checked(to_path)?;
                fs::create_dir_all(to_path.parent().ok_or_else(|| io::Error::other("The new folder has no parent"))?)?;
                let actual = paths::resolved_name(to_path)?;
                checked(&actual)?;
                Ok(actual)
            })();
            let staging = destination
                .as_ref()
                .map_err(|e| io::Error::new(e.kind(), e.to_string()))
                .and_then(|path| staging_for(path, &protected));
            let mut copied = staging
                .as_ref()
                .map_err(|e| io::Error::new(e.kind(), e.to_string()))
                .and_then(|staging| {
                    let payload = staging.join("payload");
                    fs::create_dir(&payload)?;
                    let failed = steam::copy_install(from_path, &payload, &skip, &cancel, |stage| {
                        if let Some(i) = work_key.as_ref().and_then(|key| key.find(&engine)) {
                            engine.apply_stage(i, stage);
                        }
                    })?;
                    if failed.is_empty() {
                        Ok(())
                    } else {
                        Err(io::Error::other(steam::not_copied(&failed)))
                    }
                });
            let mut receipt = None;
            if let Ok(staging) = &staging {
                if copied.is_ok() {
                    let publish = || -> io::Result<Option<FileId>> {
                        if cancel.load(Ordering::Relaxed) {
                            return Err(io::Error::other("cancelled"));
                        }
                        checked(from_path)?;
                        checked(to_path)?;
                        paths::reject_reparse_root(staging)?;
                        let payload = staging.join("payload");
                        paths::reject_reparse_root(&payload)?;
                        let id = FileId::directory(&payload).ok();
                        rename_new(&payload, destination.as_ref().expect("staging requires a destination"))?;
                        Ok(id)
                    };
                    copied = publish()
                        .map(|id| receipt = id)
                        .map_err(|e| io::Error::new(e.kind(), format!("the finished copy couldn't be put at {to}: {e}")));
                }
                if paths::reject_reparse_root(staging).is_ok() {
                    let _ = fs::remove_dir_all(staging);
                }
            }
            let places = |engine: &Engine| keys.iter().filter_map(|key| key.find(engine)).collect::<Vec<usize>>();
            {
                // Held, but no longer installing: the files are done, the follow-up work isn't.
                let places = places(&engine);
                let mut live = engine.live();
                for i in places {
                    if let Some(entry) = live.get_mut(i) {
                        entry.state = State::Busy;
                        entry.job = None;
                    }
                }
            }
            let work = work_key.and_then(|key| key.find(&engine));
            let cancelled = cancel.load(Ordering::Relaxed);
            // A failure in the follow-up must still give the servers back.
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                done(&engine, work, copied, cancelled, &claim, receipt)
            }));
            // Found again, as the follow-up may have removed one of them or moved them in the list.
            engine.release_all(&places(&engine));
            drop(claim);
        });
    }

    #[cfg(test)]
    #[cfg(windows)]
    pub fn copy_server(self: &Arc<Self>, index: usize, name: &str, folder: &str, with_files: bool) -> Result<(), String> {
        self.copy_server_unless(index, name, folder, with_files, &Arc::default())
    }

    /// Copies a stopped server identified by its permanent `endpoint`, with its own ports.
    /// With `with_files`, the install is copied to `folder` in the background, and `finished` is told
    /// once the copy is added and saved (`true`) or failed (`false`). Otherwise the new server starts
    /// with an empty install and is saved before returning, and `finished` is not used.
    pub(crate) fn copy_server_by_endpoint(
        self: &Arc<Self>,
        endpoint: &str,
        name: &str,
        folder: &str,
        with_files: bool,
        off: &Arc<AtomicBool>,
        finished: Option<mpsc::Sender<bool>>,
    ) -> Result<(), String> {
        self.copy_server_inner(0, Some(endpoint), name, folder, with_files, off, finished)?;
        self.toast(if with_files {
            "Copying the server in the background"
        } else {
            "Copied the settings. Press Install to download the server for the copy."
        });
        Ok(())
    }

    /// Moves a stopped server identified by its permanent `endpoint` across folders or drives by
    /// copying the install before deleting the source. `finished` is told once the saved settings name
    /// the new folder (`true`) or the move failed (`false`).
    pub(crate) fn move_server_by_endpoint(
        self: &Arc<Self>,
        endpoint: &str,
        target: &str,
        off: &Arc<AtomicBool>,
        finished: Option<mpsc::Sender<bool>>,
    ) -> Result<(), String> {
        let prepared = self.prepare_move_server(0, Some(endpoint), target, off)?;
        self.run_move_server(prepared, off, remove_old_install, finished);
        Ok(())
    }

    /// Moves a stopped server identified by its permanent `endpoint` to `target`: renames in place
    /// on the same drive/filesystem, or copies in the background and deletes the source across them.
    /// `finished` is told how the move ended, in the background or, for a rename, before this returns.
    pub(crate) fn move_install_by_endpoint(
        self: &Arc<Self>,
        endpoint: &str,
        target: &str,
        off: &Arc<AtomicBool>,
        finished: Option<mpsc::Sender<bool>>,
    ) -> Result<(), String> {
        let target = target.trim().to_string();
        let old = {
            let config = self.config();
            let index = endpoint_index(&config, endpoint).ok_or(LIST_MOVED)?;
            config.servers[index].folder.clone()
        };
        if other_volume(&old, &target) {
            self.move_server_by_endpoint(endpoint, &target, off, finished)
                .map(|()| self.toast("Copying the server to its new folder"))
        } else {
            let moved = self.move_folder_by_endpoint(endpoint, &target, off);
            report(finished, moved.is_ok());
            moved.map(|()| self.toast("Server folder moved"))
        }
    }

    /// Copies a stopped server with its own ports. With `with_files`, the install is copied to
    /// `folder` in the background. Otherwise the new server starts with an empty install.
    /// Cancellation before publication leaves the source and target as they were. The file copy takes
    /// `off` as its cancel too, so what was called off just as that began is undone.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn copy_server_unless(
        self: &Arc<Self>,
        index: usize,
        name: &str,
        folder: &str,
        with_files: bool,
        off: &Arc<AtomicBool>,
    ) -> Result<(), String> {
        self.copy_server_inner(index, None, name, folder, with_files, off, None)
    }

    #[allow(clippy::too_many_arguments)]
    fn copy_server_inner(
        self: &Arc<Self>,
        index: usize,
        endpoint: Option<&str>,
        name: &str,
        folder: &str,
        with_files: bool,
        off: &Arc<AtomicBool>,
        finished: Option<mpsc::Sender<bool>>,
    ) -> Result<(), String> {
        let (name, folder) = (name.trim().to_string(), folder.trim().to_string());
        if name.is_empty() {
            return Err("Give the copy a name".into());
        }
        let resolve = |fallback: usize| -> Result<usize, String> {
            match endpoint {
                Some(id) => endpoint_index(&self.config(), id).ok_or_else(|| LIST_MOVED.into()),
                None => Ok(fallback),
            }
        };
        // Held before the folder is looked at, so another copy or move can't take it meanwhile.
        let picked = self.server(resolve(index)?).ok_or("No such server")?;
        if endpoint.is_some_and(|id| picked.endpoint != id) {
            return Err(LIST_MOVED.into());
        }
        let claim = if with_files {
            Some(Claim::take(&[Path::new(&folder), Path::new(&picked.folder)])?)
        } else {
            None
        };
        let index = resolve(index)?;
        let source = if with_files {
            self.transfer_source(index, &folder)?
        } else {
            self.server(index).ok_or("No such server")?
        };
        if (with_files || endpoint.is_some()) && recovery::input_key(&source) != recovery::input_key(&picked) {
            if with_files {
                self.release_all(&[index]);
            }
            return Err(LIST_MOVED.into());
        }
        if let Err(why) = self.copy_profile(&source, &name, &folder) {
            if with_files {
                self.release_all(&[index]);
            }
            return Err(why.into());
        }
        let Some(claim) = claim else {
            self.add_copy_unless(&source, &name, &folder, off)?;
            return self
                .save_copy()
                .map_err(|e| format!("{name} was added, but the settings couldn't be saved: {e}"));
        };
        // The source's undo and staged settings are its own, not the copy's.
        let mut own = backup::own_files(Path::new(&source.folder), std::slice::from_ref(&source.endpoint));
        own.extend(self.backups_inside(&source.folder));
        if off.load(Ordering::Relaxed) {
            self.release_all(&[index]);
            return Err(TRANSFER_OFF.into());
        }
        // The copy only joins the list once its files are all in place, so a failure leaves no server
        // pointing at a missing folder. Meanwhile the source shows the copying and its Cancel.
        self.copy_in_background(
            index,
            &[],
            source.folder.clone(),
            folder.clone(),
            own,
            claim,
            off.clone(),
            move |engine, _, copied, cancelled, _, _| {
                if let Err(error) = copied {
                    engine.toast(if cancelled {
                        "Copy cancelled".to_string()
                    } else {
                        format!("Copy failed and was undone: {error}")
                    });
                    return report(finished, false);
                }
                // Checked again, as a server may have taken the name, folder or ports while the files copied.
                let ready = match engine.add_copy(&source, &name, &folder) {
                    Ok(_) => match engine.save_copy() {
                        Ok(()) => {
                            engine.toast(format!("{name} is ready"));
                            true
                        }
                        Err(error) => {
                            engine.toast(format!(
                                "{name} was copied and added, but the settings couldn't be saved, so it may be gone after a restart: {error}"
                            ));
                            false
                        }
                    },
                    Err(why) => {
                        engine.toast(format!(
                            "The files were copied to {folder}, but no server was added for them: {why}. Import that folder to use it"
                        ));
                        false
                    }
                };
                report(finished, ready);
            },
        );
        Ok(())
    }

    fn save_copy(&self) -> io::Result<()> {
        let turn = lock(&self.save_lock);
        self.save_in_turn(&turn)?.require_persisted()
    }

    /// Whether a copy of `source` named `name` in `folder` can be added: not when a server has that name or folder.
    fn copy_profile(&self, source: &Server, name: &str, folder: &str) -> Result<(), &'static str> {
        if self.folder_taken(folder) {
            return Err(FOLDER_TAKEN);
        }
        let busy = self.running_ports();
        Self::profile_in(&self.config(), source, name, folder, &busy).map(drop)
    }

    /// As `copy_profile`, then adds it, checked and added in one hold of the settings, so two copies finishing
    /// together can't both take the same name or ports. Returns where it went in the list.
    fn add_copy(&self, source: &Server, name: &str, folder: &str) -> Result<usize, &'static str> {
        self.add_copy_unless(source, name, folder, &AtomicBool::new(false))
    }

    fn add_copy_unless(&self, source: &Server, name: &str, folder: &str, off: &AtomicBool) -> Result<usize, &'static str> {
        if self.folder_taken(folder) {
            return Err(FOLDER_TAKEN);
        }
        let busy = self.running_ports();
        let mut config = self.config();
        if off.load(Ordering::Relaxed) {
            return Err(TRANSFER_OFF);
        }
        let mut copy = Self::profile_in(&config, source, name, folder, &busy)?;
        copy.tab_order = config.servers.iter().map(|s| s.tab_order + 1).max().unwrap_or(0);
        #[cfg(target_os = "linux")]
        let entry = {
            let mut entry = Live::default();
            let omitted = copy.omit_unreadable_copy_fields();
            if !omitted.is_empty() {
                entry.note(format!(
                    "Some settings could not be copied. Set them again if needed. {}",
                    omitted.join(", ")
                ));
            }
            entry
        };
        #[cfg(not(target_os = "linux"))]
        let entry = Live::default();
        copy.endpoint = crate::config::new_id();
        copy.tool_access = 0;
        copy.inherited_cluster_dir.clone_from(&config.default_cluster_dir);
        config.servers.push(copy);
        self.live().push(entry);
        Ok(config.servers.len() - 1)
    }

    /// Whether another server's folder is `folder` on disk, though written another way or reached
    /// through a junction. The folders are copied out first, so the disk is read without the settings
    /// held; `profile_in` then checks them as written under the lock. One that can't be resolved is
    /// left to that check.
    fn folder_taken(&self, folder: &str) -> bool {
        let folders: Vec<String> = self
            .config()
            .servers
            .iter()
            .map(|s| s.folder.clone())
            .filter(|f| !f.trim().is_empty())
            .collect();
        let Ok(wanted) = crate::paths::Real::of(Path::new(folder)) else {
            return false;
        };
        folders
            .iter()
            .any(|other| crate::paths::Real::of(Path::new(other)).is_ok_and(|other| other == wanted))
    }

    /// `busy` are the ports running servers were started on, which a pending edit to their settings doesn't free.
    fn profile_in(config: &Config, source: &Server, name: &str, folder: &str, busy: &[(bool, u16)]) -> Result<Server, &'static str> {
        let mut copy = source.clone();
        if config.servers.iter().any(|s| s.name.eq_ignore_ascii_case(name)) {
            return Err("A server with that name already exists");
        }
        if config.servers.iter().any(|s| same_written(&s.folder, folder)) {
            return Err(FOLDER_TAKEN);
        }
        // Fresh ports, with the source server's port options dropped so they can't replace them at launch.
        launch::give_copy_ports(config, &mut copy, busy);
        copy.name = name.to_string();
        copy.session_name = name.to_string();
        copy.folder = folder.to_string();
        copy.backup_dir.clear();
        copy.auto_start = false;
        // Consent to launch without plugins belongs to the original profile.
        copy.api_cache_fallback = false;
        copy.skip_due_wipe(Local::now().date_naive());
        Ok(copy)
    }

    /// Why the old folder can't simply go once its files have moved, if it can't.
    fn move_blocker(&self, index: usize, old: &str) -> Option<&'static str> {
        let config = self.config();
        let live = self.live();
        let old = Path::new(old);
        let inside = |path: &str| !path.trim().is_empty() && contains_folder(old, Path::new(path));
        for (i, other) in config.servers.iter().enumerate().filter(|(i, _)| *i != index) {
            if !same_written(&other.folder, &old.to_string_lossy()) && inside(&other.folder) {
                return Some("Another server is installed inside this folder. Move that one out first");
            }
            let busy = live.get(i).is_some_and(|l| l.state != State::Stopped);
            if busy && (inside(&other.backup_dir) || inside(&other.cluster_dir)) {
                return Some("Another server that's running keeps its cluster or backups in this folder. Stop it first");
            }
        }
        if inside(&config.steamcmd_path) || contains_folder(old, &config.update_cache()) {
            return Some("SteamCMD or the shared download is inside this folder. Move it somewhere else first");
        }
        None
    }

    #[cfg(test)]
    pub fn move_server(self: &Arc<Self>, index: usize, target: &str) -> Result<(), String> {
        self.move_server_unless(index, target, &Arc::default())
    }

    /// Moves a stopped server across folders or drives by copying the install before deleting the
    /// source. Cancellation works as in `copy_server_unless`.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn move_server_unless(self: &Arc<Self>, index: usize, target: &str, off: &Arc<AtomicBool>) -> Result<(), String> {
        let prepared = self.prepare_move_server(index, None, target, off)?;
        self.run_move_server(prepared, off, remove_old_install, None);
        Ok(())
    }

    fn prepare_move_server(
        self: &Arc<Self>,
        index: usize,
        endpoint: Option<&str>,
        target: &str,
        off: &Arc<AtomicBool>,
    ) -> Result<PreparedMove, String> {
        self.check_saving_enabled().map_err(|error| error.to_string())?;
        let target = target.trim().to_string();
        let resolve = |fallback: usize| -> Result<usize, String> {
            match endpoint {
                Some(id) => endpoint_index(&self.config(), id).ok_or_else(|| LIST_MOVED.into()),
                None => Ok(fallback),
            }
        };
        // The new folder, and the old one that goes once the files are across, are held before either is looked at.
        let picked = self.server(resolve(index)?).ok_or("No such server")?;
        if endpoint.is_some_and(|id| picked.endpoint != id) {
            return Err(LIST_MOVED.into());
        }
        let old = &picked.folder;
        paths::check_transfer_name(Path::new(old)).map_err(|e| e.to_string())?;
        paths::check_transfer_name(Path::new(&target)).map_err(|e| e.to_string())?;
        let claim = Claim::take(&[Path::new(&target), Path::new(old)])?;
        let original = FileId::directory(Path::new(old)).map_err(|e| format!("Could not identify the server folder: {e}"))?;
        let index = resolve(index)?;
        let source = self.transfer_source(index, &target)?;
        if recovery::input_key(&source) != recovery::input_key(&picked) {
            self.release_all(&[index]);
            return Err("The server's folder changed meanwhile. Try again".into());
        }
        if let Err(why) = self.check_move_roots(index, &source, Path::new(&target)) {
            self.release_all(&[index]);
            return Err(why);
        }
        if let Some(why) = self.stranded_backups(index, &source) {
            self.release_all(&[index]);
            return Err(why);
        }
        let (listed, tools_inside) = self.move_affected_list(index, &source);
        // Every profile on this install moves with it, this one included, as a move by renaming takes them too.
        let sharing: Vec<(String, String)> = {
            let folders: Vec<(String, String)> = self
                .config()
                .servers
                .iter()
                .map(|s| (s.endpoint.clone(), s.folder.clone()))
                .collect();
            listed
                .iter()
                .filter_map(|(i, id)| folders.get(*i).filter(|(now, _)| now == id))
                .filter(|(_, folder)| same_folder(Path::new(folder), Path::new(&source.folder)))
                .cloned()
                .collect()
        };
        let own_cluster = self
            .config()
            .servers
            .iter()
            .any(|s| !s.cluster_id.is_empty() && s.cluster_follows_install() && sharing.iter().any(|(id, _)| *id == s.endpoint));
        let refusal = if tools_inside {
            Some("SteamCMD or the shared download is inside this folder. Move it somewhere else first")
        } else if own_cluster {
            Some("Set a shared cluster folder under Launch options first, so cluster data stays where the other servers expect it")
        } else {
            self.move_blocker(index, &source.folder)
                .or_else(|| off.load(Ordering::Relaxed).then_some(TRANSFER_OFF))
        };
        // Servers with a cluster or backups in the folder stay held until the old folder is gone, so
        // nothing they write after their files were copied is removed with it.
        let listed: Vec<_> = listed.into_iter().filter(|(i, _)| *i != index).collect();
        let others: Vec<_> = listed.iter().map(|(i, _)| *i).collect();
        let refusal = refusal.or_else(|| {
            (!self.hold_listed(&listed))
                .then_some("Stop the servers that keep files in this folder, and let their backups finish, before moving it")
        });
        if let Some(why) = refusal {
            self.release_all(&[index]);
            return Err(why.into());
        }
        let release_held = |others: &[usize]| {
            let mut all = others.to_vec();
            all.push(index);
            self.release_all(&all);
        };
        if self
            .server(index)
            .is_none_or(|current| recovery::input_key(&current) != recovery::input_key(&source))
        {
            release_held(&others);
            return Err("The server's folder changed meanwhile. Try again".into());
        }
        let (now, tools) = self.move_affected_list(index, &source);
        if tools || now.iter().any(|profile| profile.0 != index && !listed.contains(profile)) {
            release_held(&others);
            return Err("Another server or SteamCMD started using the old folder. The install was not moved.".into());
        }
        // Desktop moves can bypass the preview. Check after every affected sibling is held so no
        // plugin change on a sibling can race the copy, which omits private plugin files.
        let profiles = self.config().servers.clone();
        if let Some(why) = removal::copying_move_store_blocker(&source, &profiles) {
            release_held(&others);
            return Err(why);
        }
        if off.load(Ordering::Relaxed) {
            release_held(&others);
            return Err(TRANSFER_OFF.into());
        }
        let old = source.folder.clone();
        let held_ids: Vec<_> = listed.into_iter().map(|(_, id)| id).chain([source.endpoint]).collect();
        Ok(PreparedMove {
            index,
            others,
            old,
            target,
            picked_endpoint: picked.endpoint,
            sharing,
            held_ids,
            claim,
            original,
        })
    }

    /// Runs a prepared move in the background. `finished` is told `true` once the saved settings name the new
    /// folder, whether or not the old one could then go, and `false` on every way it stops before that.
    fn run_move_server(
        self: &Arc<Self>,
        prepared: PreparedMove,
        off: &Arc<AtomicBool>,
        remove_old: impl FnOnce(&Path) -> io::Result<()> + Send + 'static,
        finished: Option<mpsc::Sender<bool>>,
    ) {
        self.run_move_server_with(prepared, off, || {}, remove_old, finished);
    }

    fn run_move_server_with(
        self: &Arc<Self>,
        prepared: PreparedMove,
        off: &Arc<AtomicBool>,
        before_remove: impl FnOnce() + Send + 'static,
        remove_old: impl FnOnce(&Path) -> io::Result<()> + Send + 'static,
        finished: Option<mpsc::Sender<bool>>,
    ) {
        let PreparedMove {
            index,
            others,
            old,
            target,
            picked_endpoint,
            sharing,
            held_ids,
            claim,
            original,
        } = prepared;
        self.copy_in_background(index, &others, old.clone(), target.clone(), Vec::new(), claim, off.clone(), move |engine, index, copied, cancelled, claim, receipt| {
            // What to say, and whether the server now uses the new folder.
            let (said, moved) = (|| -> (String, bool) {
                let Some(index) = index.filter(|_| copied.is_ok()) else {
                    return (
                        match copied {
                            Ok(()) => format!("The server was removed during the move; the original folder and the copy at {target} were kept"),
                            Err(_) if cancelled => "Move cancelled. Nothing was changed".to_string(),
                            Err(error) => format!("Move failed, and nothing was changed: {error}"),
                        },
                        false,
                    );
                };
                let turn = lock(&engine.save_lock);
                let source_is_original = || {
                    claim.still_covers(Path::new(&old)) && FileId::directory(Path::new(&old)).is_ok_and(|id| id == original)
                };
                let target_is_copy = || {
                    claim.still_covers(Path::new(&target)) && receipt.as_ref().is_some_and(|expected| {
                        FileId::directory(Path::new(&target)).is_ok_and(|id| id == *expected)
                    })
                };
                if !source_is_original() || !target_is_copy() {
                    return (format!("Move stopped because the old or new folder changed; the copy at {target} was kept"), false);
                }
                let Some(current) = engine.server(index).filter(|s| s.endpoint == picked_endpoint && s.folder == old) else {
                    return (format!("Move stopped because the server's install folder changed; the copy at {target} was kept"), false);
                };
                if install_process(&current).is_some() {
                    return (format!("Move stopped because the game is running in the old folder. The copy at {target} was kept"), false);
                }
                if let Err(why) = engine.check_move_roots(index, &current, Path::new(&target)) {
                    return (format!("Move stopped: {why}. The copy at {target} was kept"), false);
                }
                // Snapshot profiles before their folder paths move to `target`, so both the pre-save
                // and pre-delete checks inspect the original tree and every profile that lived in it.
                let pre_move_profiles = engine.config().servers.clone();
                if let Some(why) = removal::copying_move_store_blocker(&current, &pre_move_profiles) {
                    return (format!("Move stopped: {why}. The copy at {target} was kept"), false);
                }
                let (before, after) = {
                    let mut config = engine.config();
                    let before = folders_of(&config.servers);
                    if let Some(stored) = config.servers.get_mut(index) {
                        stored.folder.clone_from(&target);
                    }
                    // One pointed elsewhere during the copy stays there.
                    for stored in config.servers.iter_mut().filter(|s| sharing.iter().any(|(id, folder)| *id == s.endpoint && *folder == s.folder)) {
                        stored.folder.clone_from(&target);
                    }
                    // Other servers can share a cluster or backup folder that lived inside this one.
                    // A profile added or changed during the copy stays where it is; the final inventory
                    // keeps the old folder in that case, rather than moving its files out from under it.
                    for stored in config.servers.iter_mut().filter(|server| held_ids.contains(&server.endpoint)) {
                        for path in [&mut stored.backup_dir, &mut stored.cluster_dir] {
                            if let Some(moved) = moved_path(path, &old, &target) {
                                *path = moved;
                            }
                        }
                    }
                    (before, folders_of(&config.servers))
                };
                // The old folder may only go once the saved settings name the new one. The copy stays too, as
                // a save made meanwhile by something else may already name it.
                if let Err(error) = engine.save_in_turn(&turn).and_then(crate::config::SaveOutcome::require_persisted) {
                    put_back_folders(&mut engine.config().servers, &before, &after);
                    return (format!("Move failed: the settings couldn't be saved ({error}). The server still uses {old}, and the copy at {target} was kept"), false);
                }
                drop(turn);
                before_remove();
                if let Some(why) = engine.install_deletion_blocker(&old) {
                    return (format!("Moved. The old folder was kept: {why}"), true);
                }
                if !Path::new(&old).join("ShooterGame").is_dir() {
                    return ("Moved. The old folder was kept because it no longer looks like a server install".to_string(), true);
                }
                if !source_is_original() || !target_is_copy() {
                    return ("Moved. The old folder was kept because the old or new folder could no longer be verified".to_string(), true);
                }
                if install_process(&current).is_some() {
                    return ("Moved. The old folder was kept because the game is running there".to_string(), true);
                }
                #[cfg(target_os = "linux")]
                if let Some(why) = linux_install_in_use(&current) {
                    return (format!("Moved. The old folder was kept because {why}"), true);
                }
                // Config paths already moved to `target`, so recheck the original tree using
                // `current` (`old`) and the pre-move profile snapshot alongside current profiles.
                let mut check_profiles = pre_move_profiles;
                check_profiles.extend(engine.config().servers.iter().cloned());
                if let Some(why) = removal::copying_move_store_blocker(&current, &check_profiles) {
                    return (format!("Moved. The old folder was kept: {why}"), true);
                }
                (
                    match remove_old(Path::new(&old)) {
                        Ok(()) => "Server moved, and the old folder removed".to_string(),
                        Err(error) => format!("Server moved, but the old folder couldn't be fully removed: {error}"),
                    },
                    true,
                )
            })();
            engine.toast(said);
            report(finished, moved);
        });
    }
}

struct PreparedMove {
    index: usize,
    others: Vec<usize>,
    old: String,
    target: String,
    picked_endpoint: String,
    sharing: Vec<(String, String)>,
    held_ids: Vec<String>,
    claim: Claim,
    original: FileId,
}

#[cfg(not(target_os = "linux"))]
fn remove_old_install(folder: &Path) -> io::Result<()> {
    fs::remove_dir_all(folder)
}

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

#[cfg(target_os = "linux")]
fn remove_old_install(folder: &Path) -> io::Result<()> {
    use std::os::fd::AsFd;
    let (Some(parent), Some(leaf)) = (folder.parent(), folder.file_name()) else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "an install can't be a whole filesystem",
        ));
    };
    let parent = fs::File::open(parent)?;
    let top = crate::linux::fs::open_dir(parent.as_fd(), Path::new(leaf))?;
    remove_old_contents(&top)?;
    drop(top);
    unlink_at(&parent, leaf, true)
}

#[cfg(target_os = "linux")]
fn remove_old_contents(dir: &std::os::fd::OwnedFd) -> io::Result<()> {
    use std::os::fd::{AsFd, AsRawFd};
    use std::os::unix::fs::FileTypeExt;
    for entry in fs::read_dir(format!("/proc/self/fd/{}", dir.as_raw_fd()))? {
        let entry = entry?;
        let name = entry.file_name();
        let kind = entry.file_type()?;
        if kind.is_dir() {
            let child = crate::linux::fs::open_dir(dir.as_fd(), Path::new(&name))?;
            remove_old_contents(&child)?;
            drop(child);
            unlink_at(dir, &name, true)?;
        } else if kind.is_file() {
            let file = crate::linux::fs::open_regular(dir.as_fd(), Path::new(&name))?;
            let before = file.metadata()?;
            crate::linux::lease::unlink_file(dir.as_fd(), &name, file, &before)
                .map_err(|error| io::Error::new(error.kind(), format!("{}: {error}", name.to_string_lossy())))?;
        } else if kind.is_symlink() || kind.is_fifo() || kind.is_socket() || kind.is_block_device() || kind.is_char_device() {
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
    use crate::engine::tests::within;
    use crate::paths::TestDir;

    fn installed(root: &Path, name: &str) -> Server {
        let server = Server {
            name: name.into(),
            folder: root.join(name).to_string_lossy().into_owned(),
            ..Server::default()
        };
        fs::create_dir_all(Path::new(&server.folder).join("ShooterGame")).unwrap();
        server
    }

    #[test]
    fn saving_disabled_refuses_both_moves_and_keeps_setup_restore_staged() {
        let root = TestDir::new("hub-no-save");
        let server = installed(&root, "one");
        let engine = Engine::new(
            Config {
                servers: vec![server.clone()],
                no_save: true,
                ..Config::default()
            },
            false,
        );
        let new = root.join("two");
        assert!(engine.move_folder(0, &new.to_string_lossy()).is_err());
        assert!(engine.move_server(0, &new.to_string_lossy()).is_err());
        assert!(Path::new(&server.folder).is_dir() && !new.exists());
        let stage = crate::backup::Targets::of(&server).staged_settings();
        fs::create_dir_all(stage.parent().unwrap()).unwrap();
        let restored = Server {
            max_players: server.max_players + 1,
            ..server.clone()
        }
        .settings_json()
        .unwrap();
        fs::write(&stage, &restored).unwrap();
        assert!(engine.apply_restored_settings(0).is_err());
        assert_eq!(engine.server(0).unwrap().max_players, server.max_players);
        assert_eq!(fs::read_to_string(&stage).unwrap(), restored);
    }

    #[test]
    fn copying_a_server_keeps_arkapi_but_requires_fresh_bypass_consent() {
        let source = Server {
            use_server_api: true,
            api_cache_fallback: true,
            ..Server::default()
        };
        let copy = Engine::profile_in(&Config::default(), &source, "second", "second-folder", &[]).unwrap();
        assert!(copy.use_server_api);
        assert!(!copy.api_cache_fallback);
        assert!(source.api_cache_fallback);
    }

    #[test]
    fn w1_a_copied_servers_wipe_is_never_due_already() {
        let today = Local::now().date_naive().to_string();
        for (date, due) in [(today.clone(), true), ("2099-01-01".into(), false)] {
            let source = Server {
                name: "one".into(),
                folder: "C:\\hub-w1-one".into(),
                next_wipe: Some(date.clone()),
                ..Server::default()
            };
            let copy = Engine::profile_in(&Config::default(), &source, "two", "C:\\hub-w1-two", &[]).unwrap();
            let copied = copy.next_wipe.unwrap();
            assert_eq!((copied > today, copied != date), (true, due), "{date}");
        }
    }

    #[test]
    fn a_copy_target_must_be_new_and_apart_from_the_source() {
        let root = TestDir::new("hub-transfer");
        let source = installed(&root, "one");
        let engine = Engine::new(
            Config {
                servers: vec![source.clone()],
                ..Config::default()
            },
            false,
        );
        let inside = Path::new(&source.folder).join("copy");
        assert!(engine.transfer_source(0, &inside.to_string_lossy()).is_err(), "inside the source");
        assert!(
            engine.transfer_source(0, &root.to_string_lossy()).is_err(),
            "holds the source, and exists"
        );
        let sneaky = format!("{}\\..\\one\\copy", source.folder);
        assert!(engine.transfer_source(0, &sneaky).is_err(), "a .. can't hide the source");
        assert!(engine.transfer_source(0, "relative\\copy").is_err());
        assert_eq!(engine.state_of(0), Some(State::Stopped), "a refusal holds nothing");
        assert!(engine.transfer_source(0, &root.join("two").to_string_lossy()).is_ok());
        assert_eq!(engine.state_of(0), Some(State::Busy), "the source is held once it passes");
        assert!(
            engine.transfer_source(0, &root.join("two").to_string_lossy()).is_err(),
            "a second transfer can't take it too"
        );
        engine.live()[0].state = State::Running;
        assert!(engine.transfer_source(0, &root.join("two").to_string_lossy()).is_err(), "running");
    }

    #[test]
    fn a_move_never_takes_another_servers_files_with_it() {
        let root = TestDir::new("hub-move");
        let source = Server {
            folder: root.join("one").to_string_lossy().into_owned(),
            ..Server::default()
        };
        let nested = Server {
            folder: root.join("one").join("two").to_string_lossy().into_owned(),
            ..Server::default()
        };
        let engine = Engine::new(
            Config {
                servers: vec![source.clone(), nested],
                ..Config::default()
            },
            false,
        );
        assert!(engine.move_blocker(0, &source.folder).is_some(), "a server installed inside");
        let backups = Server {
            folder: root.join("three").to_string_lossy().into_owned(),
            backup_dir: root.join("one").join("b").to_string_lossy().into_owned(),
            ..Server::default()
        };
        let engine = Engine::new(
            Config {
                servers: vec![source.clone(), backups],
                ..Config::default()
            },
            false,
        );
        assert!(
            engine.move_blocker(0, &source.folder).is_none(),
            "a stopped server's backups move along"
        );
        engine.live()[1].state = State::Running;
        assert!(engine.move_blocker(0, &source.folder).is_some(), "a running server's backups don't");
    }

    /// Waits for a background transfer to give the server back.
    fn wait_until_free(engine: &Engine, index: usize) {
        assert!(
            within(Duration::from_secs(30), || engine.state_of(index) == Some(State::Stopped)),
            "the transfer never finished"
        );
    }

    #[cfg(windows)]
    #[test]
    fn a_move_keeps_the_old_folder_until_the_new_place_is_saved() {
        let root = TestDir::new("hub-move-save");
        let source = Server {
            endpoint: "one".into(),
            ..installed(&root, "one")
        };
        let engine = Engine::new(
            Config {
                servers: vec![source.clone()],
                ..Config::default()
            },
            false,
        );
        engine.fail_saves.store(true, Ordering::SeqCst);
        let target = root.join("two").to_string_lossy().into_owned();
        engine.move_server(0, &target).unwrap();
        wait_until_free(&engine, 0);
        assert!(
            Path::new(&source.folder).join("ShooterGame").is_dir(),
            "a copying move keeps the old folder"
        );
        assert_eq!(engine.server(0).unwrap().folder, source.folder, "and still points at it");
        assert!(engine.move_folder(0, &target).is_err(), "a renaming move says it failed");
        assert!(Path::new(&source.folder).join("ShooterGame").is_dir(), "and puts the folder back");
        assert_eq!(engine.server(0).unwrap().folder, source.folder);
    }

    #[cfg(windows)]
    #[test]
    fn a_move_holds_the_servers_that_keep_files_in_the_folder() {
        let root = TestDir::new("hub-move-hold");
        let source = Server {
            endpoint: "one".into(),
            ..installed(&root, "one")
        };
        let cluster = Path::new(&source.folder).join("cluster").to_string_lossy().into_owned();
        let other = Server {
            endpoint: "two".into(),
            cluster_dir: cluster,
            ..installed(&root, "two")
        };
        let engine = Engine::new(
            Config {
                servers: vec![source, other],
                ..Config::default()
            },
            false,
        );
        let target = root.join("moved").to_string_lossy().into_owned();
        engine.live()[1].backing_up = true;
        assert!(engine.move_server(0, &target).is_err(), "not while the other server backs up");
        assert_eq!(engine.state_of(0), Some(State::Stopped), "a refusal holds nothing");
        engine.live()[1].backing_up = false;
        // Checked before the move starts: once it does, the copy can finish before a check here.
        assert!(
            engine.move_affected(0, &engine.server(0).unwrap()).0.contains(&1),
            "the other server is held while its cluster moves"
        );
        engine.move_server(0, &target).unwrap();
        wait_until_free(&engine, 0);
        wait_until_free(&engine, 1);
        assert!(engine.server(1).unwrap().cluster_dir.starts_with(&target));
    }

    #[cfg(windows)]
    #[test]
    fn a_move_that_cant_be_saved_deletes_neither_folder() {
        let root = TestDir::new("hub-move-keep");
        let source = Server {
            endpoint: "one".into(),
            ..installed(&root, "one")
        };
        fs::write(Path::new(&source.folder).join("ShooterGame").join("world.ark"), "world").unwrap();
        let engine = Engine::new(
            Config {
                servers: vec![source.clone()],
                ..Config::default()
            },
            false,
        );
        engine.fail_saves.store(true, Ordering::SeqCst);
        let target = root.join("two");
        engine.move_server(0, &target.to_string_lossy()).unwrap();
        wait_until_free(&engine, 0);
        // A save made meanwhile by something else may already name the copy.
        assert!(target.join("ShooterGame").join("world.ark").is_file(), "the copy is kept");
        assert!(Path::new(&source.folder).join("ShooterGame").is_dir(), "and so is the old folder");
    }

    #[cfg(windows)]
    #[test]
    fn a_failed_move_puts_back_only_the_paths_it_changed() {
        let root = TestDir::new("hub-move-back");
        let source = Server {
            endpoint: "one".into(),
            ..installed(&root, "one")
        };
        let target = root.join("moved").to_string_lossy().into_owned();
        let waiting = root.join("unrelated-backups").to_string_lossy().into_owned();
        let other = Server {
            endpoint: "two".into(),
            backup_dir: waiting.clone(),
            ..installed(&root, "two")
        };
        let engine = Engine::new(
            Config {
                servers: vec![source, other],
                ..Config::default()
            },
            false,
        );
        engine.fail_saves.store(true, Ordering::SeqCst);
        engine.move_server(0, &target).unwrap();
        wait_until_free(&engine, 0);
        assert_eq!(engine.server(1).unwrap().backup_dir, waiting, "a copying move");
        let _ = fs::remove_dir_all(&target);
        assert!(engine.move_folder(0, &target).is_err());
        assert_eq!(engine.server(1).unwrap().backup_dir, waiting, "a renaming move");
    }

    #[test]
    fn a_move_cannot_take_a_planned_backup_folder() {
        let root = TestDir::new("hub-move-planned");
        let source = Server {
            endpoint: "one".into(),
            ..installed(&root, "one")
        };
        let target = root.join("moved");
        let other = Server {
            endpoint: "two".into(),
            backup_dir: target.join("backups").to_string_lossy().into_owned(),
            ..installed(&root, "two")
        };
        let engine = Engine::new(
            Config {
                servers: vec![source.clone(), other],
                ..Config::default()
            },
            false,
        );
        assert!(engine.move_server(0, &target.to_string_lossy()).is_err());
        assert!(engine.move_folder(0, &target.to_string_lossy()).is_err());
        assert!(Path::new(&source.folder).is_dir() && !target.exists());
    }

    #[test]
    fn a_move_holds_a_server_whose_map_backups_land_in_the_folder() {
        let root = TestDir::new("hub-move-map");
        let other = Server {
            endpoint: "two".into(),
            backup_dir: root.to_string_lossy().into_owned(),
            folder: root.join("two").to_string_lossy().into_owned(),
            ..Server::default()
        };
        // Its backups go in a folder named after its map, inside its backup folder setting.
        let source = Server {
            endpoint: "one".into(),
            folder: other.backups_dir().to_string_lossy().into_owned(),
            ..Server::default()
        };
        let engine = Engine::new(
            Config {
                servers: vec![source.clone(), other],
                ..Config::default()
            },
            false,
        );
        assert!(engine.move_affected(0, &source).0.contains(&1));
    }

    #[test]
    fn a_move_is_refused_when_it_would_hide_another_servers_backups() {
        let root = TestDir::new("hub-move-strand");
        let other = Server {
            name: "Other".into(),
            endpoint: "two".into(),
            backup_dir: root.to_string_lossy().into_owned(),
            ..installed(&root, "two")
        };
        // The setting stays outside the folder, so a move can't take it along.
        let source = Server {
            endpoint: "one".into(),
            ..installed(&root, &other.backups_dir().file_name().unwrap().to_string_lossy())
        };
        let engine = Engine::new(
            Config {
                servers: vec![source.clone(), other],
                ..Config::default()
            },
            false,
        );
        let target = root.join("moved").to_string_lossy().into_owned();
        for moved in [engine.move_server(0, &target), engine.move_folder(0, &target)] {
            let why = moved.expect_err("the move must be refused");
            assert!(why.contains("Other") && why.contains("backup folder"), "{why}");
        }
        assert_eq!(engine.state_of(0), Some(State::Stopped), "a refusal holds nothing");
        assert!(Path::new(&source.folder).join("ShooterGame").is_dir() && !Path::new(&target).exists());
    }

    #[cfg(windows)]
    #[test]
    fn no_other_save_lands_inside_a_renaming_move() {
        let root = TestDir::new("hub-move-turn");
        let source = Server {
            endpoint: "one".into(),
            ..installed(&root, "one")
        };
        let engine = Engine::new(
            Config {
                servers: vec![source],
                ..Config::default()
            },
            false,
        );
        engine.use_test_settings_target(&root.join("settings").join("config.json"));
        let target = root.join("moved");
        // Another save is under way, so the move must wait for it before changing anything.
        let other_save = lock(&engine.save_lock);
        let mover = {
            let (engine, target) = (engine.clone(), target.to_string_lossy().into_owned());
            thread::spawn(move || engine.move_folder(0, &target))
        };
        for _ in 0..25 {
            assert!(!target.exists(), "the folder moved while another save could still land");
            thread::sleep(Duration::from_millis(20));
        }
        drop(other_save);
        mover.join().unwrap().unwrap();
        assert!(target.join("ShooterGame").is_dir());
    }

    #[cfg(windows)]
    #[test]
    fn a_copy_or_an_import_leaves_the_sources_undo_and_staged_settings_behind() {
        let root = TestDir::new("hub-copy-own");
        let source = Server {
            endpoint: "src".into(),
            ..installed(&root, "source")
        };
        let saved = Path::new(&source.folder).join("ShooterGame").join("Saved");
        let map = saved.join("SavedArks").join("Map");
        fs::create_dir_all(&map).unwrap();
        let own = [
            saved.join("last-restore-undo-src.zip"),
            saved.join("ServerSettings-src.json"),
            map.join("last-restore-undo.zip"),
        ];
        for file in own.iter().chain([&map.join("Map.ark")]) {
            fs::write(file, "data").unwrap();
        }
        let dest = Server {
            endpoint: "dest".into(),
            ..installed(&root, "dest")
        };
        let engine = Engine::new(
            Config {
                servers: vec![dest.clone(), source.clone()],
                ..Config::default()
            },
            false,
        );
        engine
            .import_files(&engine.server(0).unwrap().endpoint, PathBuf::from(&source.folder), false)
            .unwrap();
        wait_until_free(&engine, 0);
        let copy = root.join("copy");
        engine.copy_server(1, "Copy", &copy.to_string_lossy(), true).unwrap();
        wait_until_free(&engine, 2);
        for into in [Path::new(&dest.folder), copy.as_path()] {
            assert!(
                into.join("ShooterGame")
                    .join("Saved")
                    .join("SavedArks")
                    .join("Map")
                    .join("Map.ark")
                    .is_file(),
                "the world comes along"
            );
            for file in &own {
                let there = into.join(file.strip_prefix(&source.folder).unwrap());
                assert!(!there.exists(), "{} belongs to the source", there.display());
            }
        }
    }

    #[cfg(windows)]
    #[test]
    fn a_transfer_holds_its_folder_and_never_replaces_one() {
        let root = TestDir::new("hub-transfer-claim");
        let source = Server {
            endpoint: "one".into(),
            ..installed(&root, "one")
        };
        fs::write(Path::new(&source.folder).join("ShooterGame").join("world.ark"), "world").unwrap();
        fs::write(Path::new(&source.folder).join(STAGING_MARK), "a source file, not a staging marker").unwrap();
        let engine = Engine::new(
            Config {
                servers: vec![source],
                ..Config::default()
            },
            false,
        );
        engine.fail_saves.store(true, Ordering::SeqCst);
        let target = root.join("two");
        // Another transfer, from another install, already writes there.
        let other = Claim::take(&[&target]).unwrap();
        let why = engine
            .copy_server(0, "Copy", &target.to_string_lossy(), true)
            .expect_err("the folder is taken");
        assert!(why.contains("Another copy or move"), "{why}");
        assert!(
            engine.move_server(0, &target.join("inside").to_string_lossy()).is_err(),
            "nor a folder inside it"
        );
        assert!(engine.move_folder(0, &target.to_string_lossy()).is_err(), "nor a renaming move");
        assert_eq!(engine.state_of(0), Some(State::Stopped), "a refusal holds nothing");
        drop(other);
        // Putting a finished copy in place never replaces a folder that turned up there meanwhile.
        let (staged, theirs) = (root.join("staged"), root.join("theirs"));
        fs::create_dir_all(staged.join("mine")).unwrap();
        fs::create_dir_all(theirs.join("keep")).unwrap();
        assert!(rename_new(&staged, &theirs).is_err());
        assert!(theirs.join("keep").is_dir() && staged.join("mine").is_dir());
        // FAILED, so the reason is kept by the filters a full run is read through.
        engine
            .copy_server(0, "Copy", &target.to_string_lossy(), true)
            .unwrap_or_else(|why| panic!("FAILED: the copy was refused: {why}"));
        wait_until_free(&engine, 0);
        assert!(
            target.join("ShooterGame").is_dir(),
            "FAILED: the copy is put in place once it's done: {:?}",
            lock(&engine.toasts)
        );
        assert_eq!(
            fs::read_to_string(target.join(STAGING_MARK)).unwrap(),
            "a source file, not a staging marker"
        );
        let left: Vec<_> = fs::read_dir(&root)
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().contains(".hub-copy-"))
            .collect();
        assert!(left.is_empty(), "no copy folder is left behind");
    }

    #[cfg(windows)]
    #[test]
    fn a_retry_clears_what_an_earlier_copy_left_beside_the_folder() {
        let root = TestDir::new("hub-transfer-stale");
        let source = Server {
            endpoint: "one".into(),
            ..installed(&root, "one")
        };
        fs::write(Path::new(&source.folder).join("ShooterGame").join("world.ark"), "world").unwrap();
        // A half copy recovered by hand and set up as a server, mark and all.
        let recovered = root.join(".copy.hub-copy-00000000000000aa");
        fs::create_dir_all(recovered.join("ShooterGame")).unwrap();
        fs::write(recovered.join(STAGING_MARK), "").unwrap();
        let in_use = Server {
            endpoint: "two".into(),
            name: "Recovered".into(),
            folder: recovered.to_string_lossy().into_owned(),
            ..Server::default()
        };
        let engine = Engine::new(
            Config {
                servers: vec![source, in_use],
                ..Config::default()
            },
            false,
        );
        engine.fail_saves.store(true, Ordering::SeqCst);
        // The app closed while copying here before.
        let stale = root.join(".Copy.hub-copy-0123456789abcdef");
        fs::create_dir_all(stale.join("ShooterGame")).unwrap();
        fs::write(stale.join(STAGING_MARK), "").unwrap();
        let notes = root.join(".copy.hub-copy-notes");
        fs::create_dir_all(&notes).unwrap();
        // Named like one, but without the mark: someone's own folder.
        let unmarked = root.join(".copy.hub-copy-fedcba9876543210");
        fs::create_dir_all(&unmarked).unwrap();
        engine.copy_server(0, "Copy", &root.join("copy").to_string_lossy(), true).unwrap();
        wait_until_free(&engine, 0);
        assert!(!stale.exists(), "the half copy left from before is gone");
        assert!(notes.is_dir(), "a folder that only looks alike stays");
        assert!(unmarked.is_dir(), "and so does one with the name but not the mark");
        assert!(recovered.join("ShooterGame").is_dir(), "and one a server uses");
        assert!(root.join("copy").join("ShooterGame").join("world.ark").is_file());
        assert!(!root.join("copy").join(STAGING_MARK).exists(), "the finished copy carries no mark");
    }

    #[test]
    fn a_copy_cannot_take_a_server_folder_written_another_way() {
        let root = TestDir::new("hub-copy-alias");
        let source = Server {
            endpoint: "one".into(),
            ..installed(&root, "one")
        };
        let engine = Engine::new(
            Config {
                servers: vec![source.clone()],
                ..Config::default()
            },
            false,
        );
        // A copy without files, into the source's own folder by another name.
        if !crate::paths::junction(&root.join("alias"), Path::new(&source.folder)) {
            eprintln!("skipped: couldn't make a junction");
            return;
        }
        assert_eq!(
            engine.add_copy(&source, "Twin", &root.join("alias").to_string_lossy()),
            Err(FOLDER_TAKEN)
        );
        assert_eq!(
            engine.copy_profile(&source, "Twin", &root.join("alias").to_string_lossy()).err(),
            Some(FOLDER_TAKEN)
        );
        assert!(engine.add_copy(&source, "Twin", &root.join("elsewhere").to_string_lossy()).is_ok());
        fs::remove_dir(root.join("alias")).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn a_copy_is_added_in_one_step_and_a_failed_save_is_said() {
        let root = TestDir::new("hub-copy-save");
        let source = Server {
            endpoint: "one".into(),
            ..installed(&root, "one")
        };
        fs::write(Path::new(&source.folder).join("ShooterGame").join("world.ark"), "world").unwrap();
        let engine = Engine::new(
            Config {
                servers: vec![source.clone()],
                ..Config::default()
            },
            false,
        );
        let folder = root.join("copy").to_string_lossy().into_owned();
        assert!(engine.add_copy(&source, "Twin", &folder).is_ok());
        assert!(
            engine.add_copy(&source, "twin", &root.join("other").to_string_lossy()).is_err(),
            "a second copy finishing can't take the name"
        );
        assert!(engine.add_copy(&source, "Third", &folder).is_err(), "nor the folder");
        let (a, b) = (engine.server(0).unwrap(), engine.server(1).unwrap());
        assert_ne!(a.port, b.port);
        engine.fail_saves.store(true, Ordering::SeqCst);
        assert!(engine
            .copy_server(0, "Bare", &root.join("bare").to_string_lossy(), false)
            .is_err_and(|why| why.contains("couldn't be saved")));
        engine.copy_server(0, "Full", &root.join("full").to_string_lossy(), true).unwrap();
        wait_until_free(&engine, 0);
        let toasts: Vec<String> = lock(&engine.toasts).iter().map(|t| t.text.clone()).collect();
        assert!(
            toasts.iter().any(|t| t.contains("Full") && t.contains("couldn't be saved")),
            "{toasts:?}"
        );
        assert!(!toasts.iter().any(|t| t.contains("is ready")), "{toasts:?}");
    }

    #[cfg(windows)]
    #[test]
    fn a_copy_never_says_ready_when_saving_is_switched_off() {
        let root = TestDir::new("hub-copy-nosave");
        let source = Server {
            endpoint: "one".into(),
            ..installed(&root, "one")
        };
        fs::write(Path::new(&source.folder).join("ShooterGame").join("world.ark"), "world").unwrap();
        // As after a recovery that couldn't read the settings file safely.
        let engine = Engine::new(
            Config {
                servers: vec![source],
                no_save: true,
                ..Config::default()
            },
            false,
        );
        assert!(engine
            .copy_server(0, "Bare", &root.join("bare").to_string_lossy(), false)
            .is_err_and(|why| why.contains("switched off")));
        engine.copy_server(0, "Full", &root.join("full").to_string_lossy(), true).unwrap();
        wait_until_free(&engine, 0);
        let toasts: Vec<String> = lock(&engine.toasts).iter().map(|t| t.text.clone()).collect();
        assert!(
            toasts.iter().any(|t| t.contains("Full") && t.contains("switched off")),
            "{toasts:?}"
        );
        assert!(!toasts.iter().any(|t| t.contains("is ready")), "{toasts:?}");
    }

    #[cfg(windows)]
    #[test]
    fn a_failed_copy_never_leaves_a_server_behind() {
        use std::os::windows::fs::OpenOptionsExt;
        let root = TestDir::new("hub-copy-fail");
        let source = Server {
            endpoint: "one".into(),
            ..installed(&root, "one")
        };
        let world = Path::new(&source.folder).join("ShooterGame").join("world.ark");
        fs::write(&world, "world").unwrap();
        let engine = Engine::new(
            Config {
                servers: vec![source],
                ..Config::default()
            },
            false,
        );
        engine.fail_saves.store(true, Ordering::SeqCst);
        // Queued work used to block taking a failed copy's server back out.
        lock(&engine.queue).push_back(Queued::Restart(0));
        // Opened with no sharing, so the copy can't read it.
        let held = fs::OpenOptions::new().read(true).share_mode(0).open(&world).unwrap();
        let target = root.join("copy");
        engine.copy_server(0, "Copy", &target.to_string_lossy(), true).unwrap();
        wait_until_free(&engine, 0);
        drop(held);
        assert_eq!(engine.config().servers.len(), 1, "no server points at a copy that failed");
        assert!(!target.exists());
        lock(&engine.queue).clear();
    }

    #[test]
    fn a_copy_leaves_out_only_the_files_this_app_names() {
        let root = TestDir::new("hub-copy-names");
        let source = Server {
            endpoint: "src".into(),
            ..installed(&root, "source")
        };
        let saved = Path::new(&source.folder).join("ShooterGame").join("Saved");
        fs::create_dir_all(&saved).unwrap();
        let own = [
            saved.join("last-restore-undo-src.zip"),
            saved.join("ServerSettings-src.json"),
            saved.join("ServerSettings.json"),
        ];
        let users = [
            saved.join("ServerSettingsOverrides.json"),
            saved.join("last-restore-undo-notes.zip"),
        ];
        for file in own.iter().chain(&users) {
            fs::write(file, "data").unwrap();
        }
        let dest = Server {
            endpoint: "dest".into(),
            ..installed(&root, "dest")
        };
        let engine = Engine::new(
            Config {
                servers: vec![dest.clone(), source.clone()],
                ..Config::default()
            },
            false,
        );
        engine
            .import_files(&engine.server(0).unwrap().endpoint, PathBuf::from(&source.folder), true)
            .unwrap();
        wait_until_free(&engine, 0);
        let there = |file: &PathBuf| Path::new(&dest.folder).join(file.strip_prefix(&source.folder).unwrap());
        assert!(
            users.iter().all(|file| there(file).is_file()),
            "files of the user's own that only look alike come along"
        );
        assert!(own.iter().all(|file| !there(file).exists()));
    }

    #[test]
    fn a_copy_without_saves_leaves_out_a_world_in_an_alt_save_folder() {
        let root = TestDir::new("hub-copy-alt");
        let source = Server {
            endpoint: "src".into(),
            map: "TheIsland_WP".into(),
            extra_args: "?AltSaveDirectoryName=plain".into(),
            ..installed(&root, "source")
        };
        let saves = Path::new("ShooterGame").join("Saved").join("plain").join("TheIsland_WP");
        fs::create_dir_all(Path::new(&source.folder).join(&saves)).unwrap();
        fs::write(Path::new(&source.folder).join(&saves).join("TheIsland_WP.ark"), "world").unwrap();
        let old_map = saves.parent().unwrap().join("TheCenter_WP/TheCenter_WP.ark");
        let old_world = Path::new(&source.folder).join(&old_map);
        fs::create_dir_all(old_world.parent().unwrap()).unwrap();
        fs::write(old_world, "older map").unwrap();
        fs::write(
            Path::new(&source.folder).join("ShooterGame").join("Saved").join("notes.txt"),
            "mine",
        )
        .unwrap();
        let dest = Server {
            endpoint: "dest".into(),
            ..installed(&root, "dest")
        };
        let engine = Engine::new(
            Config {
                servers: vec![dest.clone(), source.clone()],
                ..Config::default()
            },
            false,
        );
        engine
            .import_files(&engine.server(0).unwrap().endpoint, PathBuf::from(&source.folder), true)
            .unwrap();
        wait_until_free(&engine, 0);
        assert!(
            Path::new(&dest.folder)
                .join("ShooterGame")
                .join("Saved")
                .join("notes.txt")
                .is_file(),
            "the rest comes along"
        );
        assert!(!Path::new(&dest.folder).join(&saves).exists(), "its saved world doesn't");
        assert!(
            !Path::new(&dest.folder).join(old_map).exists(),
            "other maps in the same save folder stay with the source"
        );
    }

    #[test]
    fn an_import_preserves_a_world_inside_the_games_logs() {
        let root = TestDir::new("hub-import-reserved");
        let source = installed(&root, "source");
        let dest = Server {
            endpoint: "dest".into(),
            extra_args: "?AltSaveDirectoryName=Logs".into(),
            ..installed(&root, "dest")
        };
        let relative = Path::new("ShooterGame/Saved/Logs/TheIsland_WP/TheIsland_WP.ark");
        for (server, bytes) in [(&source, "source"), (&dest, "destination")] {
            let path = Path::new(&server.folder).join(relative);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, bytes).unwrap();
        }
        let engine = Engine::new(
            Config {
                servers: vec![dest.clone()],
                ..Config::default()
            },
            false,
        );
        engine.use_test_settings_target(&root.join("config.json"));
        engine
            .import_files(&engine.server(0).unwrap().endpoint, source.folder.into(), false)
            .unwrap();
        wait_until_free(&engine, 0);
        assert_eq!(fs::read_to_string(Path::new(&dest.folder).join(relative)).unwrap(), "destination");
    }

    #[test]
    fn a_copying_move_without_preview_preserves_the_plugin_store_and_releases_the_server() {
        let root = TestDir::new("hub-plugin-copy-refusal");
        let source = installed(&root, "one");
        let store = source.win64().join(".hub-plugins");
        fs::create_dir_all(&store).unwrap();
        let journal = store.join("intent.json");
        fs::write(&journal, b"interrupted").unwrap();
        let engine = Engine::new(
            Config {
                servers: vec![source.clone()],
                ..Config::default()
            },
            false,
        );
        let target = root.join("moved");
        let error = engine.move_server(0, &target.to_string_lossy()).unwrap_err();
        assert!(error.to_ascii_lowercase().contains("plugin"), "{error}");
        assert_eq!(fs::read(&journal).unwrap(), b"interrupted");
        assert!(!target.exists());
        assert_eq!(engine.server(0).unwrap().folder, source.folder);
        wait_until_free(&engine, 0);
    }

    #[test]
    fn a_copying_move_refuses_store_after_holding_siblings_and_releases_all() {
        let root = TestDir::new("hub-plugin-copy-siblings");
        let source = Server {
            endpoint: "one".into(),
            ..installed(&root, "one")
        };
        let sibling = Server {
            endpoint: "two".into(),
            cluster_dir: Path::new(&source.folder).join("cluster").to_string_lossy().into_owned(),
            ..installed(&root, "two")
        };
        let journal = source.win64().join(".hub-plugins").join("intent.json");
        fs::create_dir_all(journal.parent().unwrap()).unwrap();
        fs::write(&journal, b"interrupted").unwrap();
        let engine = Engine::new(
            Config {
                servers: vec![source.clone(), sibling],
                ..Config::default()
            },
            false,
        );
        engine.use_test_settings_target(&root.join("app").join("config.json"));
        let target = root.join("moved");
        // While a sibling is busy, sibling holding refuses first and releases the source.
        engine.live()[1].backing_up = true;
        let busy_err = engine.move_server(0, &target.to_string_lossy()).unwrap_err();
        assert!(busy_err.contains("backups finish"), "{busy_err}");
        assert_eq!(engine.state_of(0), Some(State::Stopped));
        engine.live()[1].backing_up = false;
        // Once siblings can be held, the post-hold store check refuses and releases every held server.
        let store_err = engine.move_server(0, &target.to_string_lossy()).unwrap_err();
        assert!(store_err.contains("unfinished plugin change"), "{store_err}");
        assert_eq!(engine.state_of(0), Some(State::Stopped));
        assert_eq!(engine.state_of(1), Some(State::Stopped));
        assert!(!target.exists());
        assert_eq!(fs::read(&journal).unwrap(), b"interrupted");
    }

    #[test]
    fn a_copying_move_stops_before_saving_if_a_plugin_store_appears_before_commit() {
        let root = TestDir::new("hub-plugin-copy-pre-commit");
        let source = Server {
            endpoint: "one".into(),
            ..installed(&root, "one")
        };
        fs::write(Path::new(&source.folder).join("ShooterGame").join("world.ark"), "world").unwrap();
        let engine = Engine::new(
            Config {
                servers: vec![source.clone()],
                ..Config::default()
            },
            false,
        );
        engine.use_test_settings_target(&root.join("app").join("config.json"));
        let target = root.join("moved");
        let (done_tx, done_rx) = mpsc::channel();
        let held = lock(&engine.save_lock);
        engine
            .move_server_by_endpoint("one", &target.to_string_lossy(), &Arc::default(), Some(done_tx))
            .unwrap();
        assert!(
            within(Duration::from_secs(30), || target.join("ShooterGame").join("world.ark").is_file()),
            "copy never published"
        );
        let journal = source.win64().join(".hub-plugins").join("intent.json");
        fs::create_dir_all(journal.parent().unwrap()).unwrap();
        fs::write(&journal, b"late").unwrap();
        drop(held);
        assert_eq!(done_rx.recv_timeout(Duration::from_secs(30)), Ok(false));
        wait_until_free(&engine, 0);
        assert_eq!(engine.server(0).unwrap().folder, source.folder);
        assert!(Path::new(&source.folder).join("ShooterGame").join("world.ark").is_file());
        assert_eq!(fs::read(&journal).unwrap(), b"late");
        let toasts: Vec<String> = lock(&engine.toasts).iter().map(|t| t.text.clone()).collect();
        assert!(
            toasts
                .iter()
                .any(|t| t.contains("Move stopped") && t.contains("unfinished plugin change")),
            "{toasts:?}"
        );
    }

    #[test]
    fn a_copying_move_keeps_the_old_tree_if_a_plugin_store_appears_before_source_deletion() {
        let root = TestDir::new("hub-plugin-copy-late-store");
        let source = Server {
            endpoint: "one".into(),
            ..installed(&root, "one")
        };
        fs::write(Path::new(&source.folder).join("ShooterGame").join("world.ark"), "world").unwrap();
        let engine = Engine::new(
            Config {
                servers: vec![source.clone()],
                ..Config::default()
            },
            false,
        );
        engine.use_test_settings_target(&root.join("app").join("config.json"));
        let target = root.join("moved");
        let target_str = target.to_string_lossy().into_owned();
        let prepared = engine.prepare_move_server(0, None, &target_str, &Arc::default()).unwrap();
        let removed_called = Arc::new(AtomicBool::new(false));
        let removed_flag = removed_called.clone();
        let before_engine = engine.clone();
        let before_source = source.clone();
        let before_target = target_str.clone();
        let (done_tx, done_rx) = mpsc::channel();
        engine.run_move_server_with(
            prepared,
            &Arc::default(),
            move || {
                assert_eq!(
                    before_engine.server(0).unwrap().folder,
                    before_target,
                    "config paths already moved before the pre-delete recheck"
                );
                let journal = before_source.win64().join(".hub-plugins").join("intent.json");
                fs::create_dir_all(journal.parent().unwrap()).unwrap();
                fs::write(&journal, b"late").unwrap();
            },
            move |_| {
                removed_flag.store(true, Ordering::SeqCst);
                Ok(())
            },
            Some(done_tx),
        );
        assert_eq!(done_rx.recv_timeout(Duration::from_secs(30)), Ok(true));
        wait_until_free(&engine, 0);
        assert!(!removed_called.load(Ordering::SeqCst), "old tree must not be deleted");
        assert!(Path::new(&source.folder).join("ShooterGame").join("world.ark").is_file());
        assert_eq!(fs::read(source.win64().join(".hub-plugins").join("intent.json")).unwrap(), b"late");
        assert_eq!(engine.server(0).unwrap().folder, target_str);
        assert!(target.join("ShooterGame").join("world.ark").is_file());
        let toasts: Vec<String> = lock(&engine.toasts).iter().map(|t| t.text.clone()).collect();
        assert!(
            toasts
                .iter()
                .any(|t| t.contains("old folder was kept") && t.contains("unfinished plugin change")),
            "{toasts:?}"
        );
    }

    #[cfg(windows)]
    #[test]
    fn a_copying_move_takes_every_profile_on_the_install_along() {
        let root = TestDir::new("hub-pri101");
        let source = Server {
            endpoint: "one".into(),
            ..installed(&root, "one")
        };
        let twin = Server {
            name: "twin".into(),
            endpoint: "two".into(),
            backup_dir: Path::new(&source.folder).join("twin-backups").display().to_string(),
            ..source.clone()
        };
        let apart = Server {
            endpoint: "three".into(),
            ..installed(&root, "three")
        };
        let engine = Engine::new(
            Config {
                servers: vec![source.clone(), twin, apart.clone()],
                ..Config::default()
            },
            false,
        );
        let target = root.join("moved").to_string_lossy().into_owned();
        engine.move_server(0, &target).unwrap();
        (0..2).for_each(|i| wait_until_free(&engine, i));
        assert_eq!(
            [0, 1, 2].map(|i| engine.server(i).unwrap().folder),
            [target.clone(), target.clone(), apart.folder],
            "the install isn't split in two"
        );
        assert!(engine.server(1).unwrap().backup_dir.starts_with(&target));
        assert!(
            !Path::new(&source.folder).exists(),
            "nothing uses the old folder any more: {:?}",
            lock(&engine.toasts)
        );
    }

    #[cfg(windows)]
    #[test]
    fn a_copy_leaves_the_sources_backups_behind() {
        let root = TestDir::new("hub-bak17");
        let source = Server {
            endpoint: "one".into(),
            map: "TheIsland_WP".into(),
            ..installed(&root, "one")
        };
        let saves = source.saves_dir();
        fs::create_dir_all(saves.join(backup::SETTINGS_FOLDER)).unwrap();
        fs::write(saves.join(backup::SETTINGS_FOLDER).join("Settings.zip"), "zip").unwrap();
        for file in ["TheIsland_WP.ark", "player.arkprofile", "TheIsland_WP_2026-01-01_00-00-00.zip"] {
            fs::write(saves.join(file), "data").unwrap();
        }
        let engine = Engine::new(
            Config {
                servers: vec![source.clone()],
                ..Config::default()
            },
            false,
        );
        engine.fail_saves.store(true, Ordering::SeqCst);
        engine.copy_server(0, "Copy", &root.join("copy").to_string_lossy(), true).unwrap();
        wait_until_free(&engine, 0);
        let copied = Server {
            folder: root.join("copy").to_string_lossy().into_owned(),
            ..source
        }
        .saves_dir();
        assert!(
            copied.join("TheIsland_WP.ark").is_file() && copied.join("player.arkprofile").is_file(),
            "the world comes along"
        );
        assert!(
            !copied.join("TheIsland_WP_2026-01-01_00-00-00.zip").exists(),
            "its whole backup history doesn't"
        );
        assert!(!copied.join(backup::SETTINGS_FOLDER).exists());
        assert!(saves.join("TheIsland_WP_2026-01-01_00-00-00.zip").is_file());
    }

    #[test]
    fn a_copy_cut_off_by_the_app_closing_is_cleared_when_it_opens() {
        let root = TestDir::new("hub-bak19");
        let server = Server {
            endpoint: "one".into(),
            ..installed(&root, "one")
        };
        let left = |name: &str, marked: bool| {
            let folder = root.join(name);
            fs::create_dir_all(folder.join("payload")).unwrap();
            if marked {
                fs::write(folder.join(STAGING_MARK), "").unwrap();
            }
            folder
        };
        let (stale, unmarked) = (
            left(".given up.hub-copy-0123456789abcdef", true),
            left(".mine.hub-copy-0123456789abcdef", false),
        );
        let in_use = left(".used.hub-copy-0123456789abcdef", true);
        let recovered = Server {
            name: "two".into(),
            endpoint: "two".into(),
            folder: in_use.display().to_string(),
            ..Server::default()
        };
        let engine = Engine::new(
            Config {
                servers: vec![server, recovered],
                no_save: true,
                ..Config::default()
            },
            false,
        );
        thread::sleep(Duration::from_millis(50));
        let opened = SystemTime::now();
        thread::sleep(Duration::from_millis(50));
        let since = left(".begun.hub-copy-0123456789abcdef", true);
        engine.clear_stale_copies(opened);
        assert!(!stale.exists(), "nothing else would ever clear it");
        assert!(
            unmarked.is_dir() && in_use.is_dir() && since.is_dir(),
            "someone's own, one in use and one begun since stay"
        );
    }

    #[test]
    fn headless_copy_server_with_and_without_files_persists_after_caller_disconnect() {
        let root = TestDir::new("hub-copy-headless");
        let dummy = Server {
            name: "Dummy".into(),
            endpoint: "dummy".into(),
            ..installed(&root, "dummy")
        };
        let source = Server {
            name: "Island".into(),
            endpoint: "src".into(),
            map: "TheIsland_WP".into(),
            auto_start: true,
            ..installed(&root, "source")
        };
        let saves = source.saves_dir();
        fs::create_dir_all(&saves).unwrap();
        fs::write(saves.join("TheIsland_WP.ark"), "world-data").unwrap();
        fs::write(saves.join("TheIsland_WP_2026-01-01_00-00-00.zip"), "backup-zip").unwrap();
        let saved_root = Path::new(&source.folder).join("ShooterGame").join("Saved");
        fs::write(saved_root.join("last-restore-undo-src.zip"), "undo").unwrap();

        let saved_path = root.join("app").join("config.json");
        let engine = Engine::new(
            Config {
                servers: vec![dummy, source.clone()],
                ..Config::default()
            },
            false,
        );
        engine.use_test_settings_target(&saved_path);

        // Shift index of "src" from 1 -> 0.
        engine.remove_server(0).unwrap();
        assert!(
            engine
                .copy_server_by_endpoint("0", "Bad", &root.join("bad").to_string_lossy(), false, &Arc::default(), None)
                .is_err(),
            "numeric index aliases must not match endpoints"
        );

        // Copy without files, then disconnect caller handle.
        let empty_dir = root.join("empty-copy");
        let caller = engine.clone();
        caller
            .copy_server_by_endpoint("src", "EmptyCopy", &empty_dir.to_string_lossy(), false, &Arc::default(), None)
            .unwrap();
        drop(caller);
        assert!(!empty_dir.exists(), "copy without files starts empty");
        let persisted: Config = serde_json::from_slice(&fs::read(&saved_path).unwrap()).unwrap();
        assert_eq!(persisted.servers.len(), 2);
        let empty_copy = persisted.servers.iter().find(|s| s.name == "EmptyCopy").unwrap();
        assert_ne!(empty_copy.endpoint, "src");
        assert!(!empty_copy.endpoint.is_empty());
        assert_ne!(empty_copy.port, source.port);
        assert_ne!(empty_copy.rcon_port, source.rcon_port);
        assert!(!empty_copy.auto_start);

        // Copy with files while save_lock is held; drop caller handle before completion.
        let full_dir = root.join("full-copy");
        let held = lock(&engine.save_lock);
        let caller = engine.clone();
        caller
            .copy_server_by_endpoint("src", "FullCopy", &full_dir.to_string_lossy(), true, &Arc::default(), None)
            .unwrap();
        assert_ne!(engine.state_of(0), Some(State::Stopped));
        drop(caller);
        drop(held);
        wait_until_free(&engine, 0);

        let persisted: Config = serde_json::from_slice(&fs::read(&saved_path).unwrap()).unwrap();
        assert_eq!(persisted.servers.len(), 3, "toasts: {:?}", lock(&engine.toasts));
        let full_copy = persisted.servers.iter().find(|s| s.name == "FullCopy").unwrap();
        assert_eq!(full_copy.folder, full_dir.to_string_lossy());
        assert_ne!(full_copy.endpoint, "src");
        assert_ne!(full_copy.port, source.port);
        assert_ne!(full_copy.port, empty_copy.port);
        assert_eq!(
            fs::read_to_string(full_copy.saves_dir().join("TheIsland_WP.ark")).unwrap(),
            "world-data"
        );
        assert!(!full_copy.saves_dir().join("TheIsland_WP_2026-01-01_00-00-00.zip").exists());
        assert!(!full_dir
            .join("ShooterGame")
            .join("Saved")
            .join("last-restore-undo-src.zip")
            .exists());
        assert!(
            !fs::read_dir(&*root)
                .unwrap()
                .flatten()
                .any(|e| e.file_name().to_string_lossy().contains(".hub-copy-")),
            "no staging dir left behind"
        );
    }

    #[test]
    fn headless_move_server_same_volume_and_cross_volume_persists_after_caller_disconnect() {
        let root = TestDir::new("hub-move-headless");
        let dummy = Server {
            name: "Dummy".into(),
            endpoint: "dummy".into(),
            ..installed(&root, "dummy")
        };
        let mover = Server {
            name: "Mover".into(),
            endpoint: "mover".into(),
            ..installed(&root, "mover")
        };
        fs::write(Path::new(&mover.folder).join("ShooterGame").join("world.ark"), "world-bytes").unwrap();
        let peer_cluster = Path::new(&mover.folder).join("cluster").to_string_lossy().into_owned();
        let peer = Server {
            name: "Peer".into(),
            endpoint: "peer".into(),
            cluster_dir: peer_cluster,
            ..installed(&root, "peer")
        };

        let saved_path = root.join("app").join("config.json");
        let engine = Engine::new(
            Config {
                servers: vec![dummy, mover.clone(), peer],
                ..Config::default()
            },
            false,
        );
        engine.use_test_settings_target(&saved_path);

        // Shift indexes: mover 1->0, peer 2->1.
        engine.remove_server(0).unwrap();

        // 1. Same-volume rename via move_install_by_endpoint.
        let renamed = root.join("renamed");
        let caller = engine.clone();
        caller
            .move_install_by_endpoint("mover", &renamed.to_string_lossy(), &Arc::default(), None)
            .unwrap();
        drop(caller);
        assert!(!Path::new(&mover.folder).exists(), "old folder renamed away");
        assert_eq!(
            fs::read_to_string(renamed.join("ShooterGame").join("world.ark")).unwrap(),
            "world-bytes"
        );
        assert!(!saved_path.with_extension("folder-move.json").exists(), "move record cleared");
        let persisted: Config = serde_json::from_slice(&fs::read(&saved_path).unwrap()).unwrap();
        assert_eq!(persisted.servers[0].folder, renamed.to_string_lossy());
        assert_eq!(persisted.servers[1].cluster_dir, renamed.join("cluster").to_string_lossy());

        // 2. Cross-volume/copy move via move_server_by_endpoint with caller disconnected in-flight.
        let copied_target = root.join("copied-move");
        let held = lock(&engine.save_lock);
        let caller = engine.clone();
        caller
            .move_server_by_endpoint("mover", &copied_target.to_string_lossy(), &Arc::default(), None)
            .unwrap();
        assert_ne!(engine.state_of(0), Some(State::Stopped));
        drop(caller);
        drop(held);
        wait_until_free(&engine, 0);
        wait_until_free(&engine, 1);

        assert!(
            !renamed.exists(),
            "previous folder removed after persisted save: {:?}",
            lock(&engine.toasts)
        );
        assert_eq!(
            fs::read_to_string(copied_target.join("ShooterGame").join("world.ark")).unwrap(),
            "world-bytes"
        );
        let persisted: Config = serde_json::from_slice(&fs::read(&saved_path).unwrap()).unwrap();
        assert_eq!(persisted.servers[0].folder, copied_target.to_string_lossy());
        assert_eq!(persisted.servers[1].cluster_dir, copied_target.join("cluster").to_string_lossy());

        // 3. Cross-mount auto-dispatch check.
        #[cfg(target_os = "linux")]
        {
            let shm_root = PathBuf::from("/dev/shm").join(format!("arkhub-xdev-{}", crate::config::new_id()));
            struct Cleanup(PathBuf);
            impl Drop for Cleanup {
                fn drop(&mut self) {
                    let _ = fs::remove_dir_all(&self.0);
                }
            }
            if Path::new("/dev/shm").is_dir() && fs::create_dir_all(&shm_root).is_ok() {
                let _cleanup = Cleanup(shm_root.clone());
                let shm_target = shm_root.join("moved-on-shm");
                if super::other_volume(&copied_target.to_string_lossy(), &shm_target.to_string_lossy()) {
                    let caller = engine.clone();
                    caller
                        .move_install_by_endpoint("mover", &shm_target.to_string_lossy(), &Arc::default(), None)
                        .unwrap();
                    drop(caller);
                    wait_until_free(&engine, 0);
                    wait_until_free(&engine, 1);
                    assert!(!copied_target.exists(), "cross-mount source removed");
                    assert_eq!(
                        fs::read_to_string(shm_target.join("ShooterGame").join("world.ark")).unwrap(),
                        "world-bytes"
                    );
                    let persisted: Config = serde_json::from_slice(&fs::read(&saved_path).unwrap()).unwrap();
                    assert_eq!(persisted.servers[0].folder, shm_target.to_string_lossy());
                }
            }
        }
        #[cfg(windows)]
        {
            assert!(super::other_volume("C:\\Ark\\One", "D:\\Ark\\One"));
            assert!(!super::other_volume("C:\\Ark\\One", "c:/Ark/Two"));
        }
    }
}
