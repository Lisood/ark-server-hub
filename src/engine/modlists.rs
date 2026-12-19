//! The mod lists of servers: cleaning, resetting, importing and syncing them.
use super::*;

const READING_MOD_IMPORT: &str = "Reading the mod import";
const IMPORTING_MOD_LIST: &str = "Importing the mod list";
const IMPORTING_MOD_FILES: &str = "Importing mod files";

/// Result of copying mods from one server profile to another.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ModCopyResult {
    pub source_name: String,
    pub target_name: String,
    pub added: usize,
    pub kept: usize,
    pub removed: usize,
    pub skipped: usize,
    pub changed: bool,
    /// True when the target server is currently active (Starting, Running or Stopping), so changes apply after a restart.
    pub target_running: bool,
}

impl ModCopyResult {
    /// Human-readable one-line summary suitable for toasts, CLI output, and API responses.
    pub fn summary(&self, replace: bool) -> String {
        if !self.changed {
            return format!("{} already has the selected mods from {}.", self.target_name, self.source_name);
        }
        let mut parts = Vec::new();
        if self.added > 0 {
            parts.push(format!("{} added", self.added));
        }
        if self.removed > 0 {
            parts.push(format!("{} removed", self.removed));
        }
        if self.kept > 0 {
            parts.push(format!("{} kept", self.kept));
        }
        if self.skipped > 0 {
            parts.push(format!("{} skipped", self.skipped));
        }
        let verb = if replace { "Replaced" } else { "Copied" };
        let detail = if parts.is_empty() {
            "order or flags updated".to_string()
        } else {
            parts.join(", ")
        };
        let restart = if self.target_running {
            " Changes apply after a restart."
        } else {
            ""
        };
        format!("{verb} mods from {} to {} ({detail}).{restart}", self.source_name, self.target_name)
    }
}

pub(crate) enum ModCopyCheckedError<E> {
    NotFound,
    Refused(String),
    SaveFailed(String),
    Check(E),
}

fn mod_import_index(config: &Config, endpoint: &str) -> Option<usize> {
    config.servers.iter().position(|s| !endpoint.is_empty() && s.endpoint == endpoint)
}

struct ModImportHold {
    engine: Arc<Engine>,
    server: Server,
    files: bool,
}

impl Drop for ModImportHold {
    fn drop(&mut self) {
        let mut imports = lock(&self.engine.mod_imports);
        if self.files {
            let config = self.engine.config();
            if let Some(index) = mod_import_index(&config, &self.server.endpoint) {
                self.engine.set_stopped(index);
            }
        }
        imports.remove(&self.server.endpoint);
    }
}

/// Keep the ownership boundary explicit. A concurrent desktop edit to an unrelated
/// field (for example the port) must survive either outcome of persistence.
fn same_mod_settings(left: &Server, right: &Server) -> bool {
    left.mods == right.mods
        && left.disabled_mods == right.disabled_mods
        && left.passive_mods == right.passive_mods
        && left.dev_mods == right.dev_mods
        && left.mod_names == right.mod_names
        && left.auto_managed_mods == right.auto_managed_mods
        && left.clean_mods_on_start == right.clean_mods_on_start
        && left.hold_empty_mods == right.hold_empty_mods
        && left.reset_mods_on_restart == right.reset_mods_on_restart
}

fn publish_mod_settings(target: &mut Server, staged: &mut Server) {
    target.mods = std::mem::take(&mut staged.mods);
    target.disabled_mods = std::mem::take(&mut staged.disabled_mods);
    target.passive_mods = std::mem::take(&mut staged.passive_mods);
    target.dev_mods = std::mem::take(&mut staged.dev_mods);
    target.mod_names = std::mem::take(&mut staged.mod_names);
    target.auto_managed_mods = staged.auto_managed_mods;
    target.clean_mods_on_start = staged.clean_mods_on_start;
    target.hold_empty_mods = staged.hold_empty_mods;
    target.reset_mods_on_restart = staged.reset_mods_on_restart;
}

impl Engine {
    /// Serialize mod writers, validate against a single snapshot and keep tentative
    /// changes private. The edit may only change mod fields of existing profiles.
    pub(crate) fn commit_mod_edit<T, E>(
        &self,
        edit: impl FnOnce(&mut Config, &mut [Live]) -> Result<T, E>,
        save_error: impl FnOnce(String) -> E,
    ) -> Result<T, E> {
        self.commit_mod_edit_with(edit, save_error, |snapshot| self.save_mod_snapshot(snapshot))
    }

    fn commit_mod_edit_with<T, E>(
        &self,
        edit: impl FnOnce(&mut Config, &mut [Live]) -> Result<T, E>,
        save_error: impl FnOnce(String) -> E,
        persist: impl FnOnce(&mut Config) -> io::Result<()>,
    ) -> Result<T, E> {
        let turn = lock(&self.save_lock);
        let (mut proposed, changed, result) = {
            let mut config = self.config();
            let mut proposed = config.clone();
            let result = edit(&mut proposed, &mut self.live())?;
            let changed: Vec<_> = config
                .servers
                .iter()
                .zip(&proposed.servers)
                .enumerate()
                .filter(|(_, (before, after))| !same_mod_settings(before, after))
                .map(|(index, (before, _))| (index, before.clone()))
                .collect();
            if changed.is_empty() {
                return Ok(result);
            }
            if proposed.no_save {
                for (index, _) in changed {
                    publish_mod_settings(&mut config.servers[index], &mut proposed.servers[index]);
                }
                return Ok(result);
            }
            (proposed, changed, result)
        };

        if let Err(error) = persist(&mut proposed) {
            return Err(save_error(format!("Could not persist mod settings: {error}")));
        }
        let mut config = self.config();
        // Desktop edits and removals can happen while the disk is busy. Validate all
        // destinations before publishing any part of a multi-server edit.
        let destinations: Option<Vec<_>> = changed
            .iter()
            .map(|(index, before)| {
                let current = mod_import_index(&config, &before.endpoint)?;
                let server = &config.servers[current];
                (server.folder == before.folder && same_mod_settings(server, before)).then_some((current, *index))
            })
            .collect();
        let Some(destinations) = destinations else {
            drop(config);
            let mut message = "Server or mod settings changed during the save. Review the current list before retrying.".to_string();
            if let Err(error) = self.save_in_turn(&turn) {
                message.push_str(&format!(" Could not save the newer settings: {error}"));
            }
            return Err(save_error(message));
        };
        for (current, index) in destinations {
            publish_mod_settings(&mut config.servers[current], &mut proposed.servers[index]);
        }
        Ok(result)
    }

    /// Deletes the files of mods a stopped server no longer uses, keeping those the other servers on its install need.
    pub fn clean_mods(self: &Arc<Self>, index: usize) {
        let Some(server) = self.server(index) else { return };
        self.run_busy_as(index, Some(&server.endpoint), "Cleaning the mods folder", move |engine| {
            let server = engine.server(index).ok_or(LIST_CHANGED)?;
            let cleaned = engine
                .on_install_mods(index, |others| mods::clean_folder(&server, others))
                .and_then(|done| done)
                .map_err(|why| format!("Nothing was deleted. {why}"))?;
            let removed = cleaned.removed.len();
            for path in &cleaned.removed {
                engine.note(index, format!("Removed unused mod folder {}", path.display()));
            }
            if cleaned.failures.is_empty() {
                return Ok(if removed == 0 {
                    "No unused mod folders to remove".into()
                } else {
                    format!("Removed {removed} unused mod folders")
                });
            }
            for (path, error) in &cleaned.failures {
                engine.note(index, format!("Could not remove {}: {error}", path.display()));
            }
            Err(format!(
                "Removed {removed} unused mod folders; {} couldn't be fully removed. See the server log for paths.",
                cleaned.failures.len()
            ))
        });
    }

    /// Deletes a stopped server's mod files so it downloads fresh copies, keeping those the other servers on its install need.
    pub fn reset_mods(self: &Arc<Self>, index: usize, endpoint: &str) {
        self.run_busy_as(index, Some(endpoint), "Deleting mod files", move |engine| {
            match engine
                .on_install_mods(index, |others| {
                    let server = engine.server(index).ok_or(LIST_CHANGED)?;
                    mods::reset_all(&server, others)
                })
                .and_then(|done| done)
            {
                Err(why) => Err(format!("Nothing was deleted. {why}")),
                Ok((removed, 0)) => Ok(format!("Removed {removed} mod folders")),
                Ok((removed, left)) => Err(format!("Removed {removed} mod folders, but {left} couldn't be deleted")),
            }
        });
    }

    pub(crate) fn mod_import_progress(&self, endpoint: &str) -> Option<&'static str> {
        lock(&self.mod_imports).get(endpoint).copied()
    }

    fn begin_mod_import(self: &Arc<Self>, endpoint: &str, label: &'static str) -> Result<ModImportHold, String> {
        let mut imports = lock(&self.mod_imports);
        if imports.contains_key(endpoint) {
            return Err("A mod import is already in progress for this server.".into());
        }
        let config = self.config();
        let index = mod_import_index(&config, endpoint).ok_or(LIST_CHANGED)?;
        let files = label == IMPORTING_MOD_FILES;
        if files {
            let mut live = self.live();
            let entry = live.get_mut(index).ok_or(LIST_CHANGED)?;
            if entry.state != State::Stopped || !entry.free_of_file_work() {
                return Err("Stop the server and wait for its backup or current task to finish first.".into());
            }
            entry.state = State::Busy;
            entry.job = Some(Job::new(label));
        }
        imports.insert(endpoint.into(), label);
        Ok(ModImportHold {
            engine: self.clone(),
            server: config.servers[index].clone(),
            files,
        })
    }

    pub(crate) fn preview_mod_import(
        self: &Arc<Self>,
        endpoint: &str,
        source: mods::ModImportSource,
    ) -> Result<mpsc::Receiver<Result<mods::ModImportPreview, String>>, String> {
        let hold = self.begin_mod_import(endpoint, READING_MOD_IMPORT)?;
        let (send, receive) = mpsc::channel();
        thread::Builder::new()
            .name("mod-import-preview".into())
            .spawn(move || {
                let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| source.inspect(&hold.server)))
                    .unwrap_or_else(|_| Err("Reading the mod import stopped unexpectedly.".into()));
                drop(hold);
                let _ = send.send(result);
            })
            .map_err(|error| format!("Could not start reading the mod import: {error}"))?;
        Ok(receive)
    }

    fn run_mod_import(
        self: &Arc<Self>,
        endpoint: &str,
        label: &'static str,
        work: impl FnOnce(&Engine, &Server) -> Result<String, String> + Send + 'static,
    ) -> Result<thread::JoinHandle<Result<String, String>>, String> {
        let hold = self.begin_mod_import(endpoint, label)?;
        thread::Builder::new()
            .name("mod-import".into())
            .spawn(move || {
                let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| work(&hold.engine, &hold.server)))
                    .unwrap_or_else(|_| Err("The mod import stopped unexpectedly.".into()));
                use crate::notices::Tone;
                let (tone, message) = match &result {
                    Ok(message) => (Tone::Good, message.clone()),
                    Err(error) => (Tone::Bad, error.clone()),
                };
                hold.engine.notify(Some(&hold.server), tone, &message);
                hold.engine.toast_only_with(tone, message);
                result
            })
            .map_err(|error| format!("Could not start the mod import: {error}"))
    }

    /// Takes or replaces a profile's list without touching its installed mod files.
    pub(crate) fn import_mod_list(
        self: &Arc<Self>,
        endpoint: &str,
        unlocked: Option<&str>,
        list: Vec<(u64, String)>,
        marks: mods::ModMarks,
        replace: bool,
        scanned_install: Option<String>,
    ) -> Result<thread::JoinHandle<Result<String, String>>, String> {
        let unlocked = unlocked.map(str::to_owned);
        self.run_mod_import(endpoint, IMPORTING_MOD_LIST, move |engine, server| {
            engine.commit_mod_edit(
                |config, live| {
                    let index = mod_import_index(config, &server.endpoint).ok_or(LIST_CHANGED)?;
                    if scanned_install
                        .as_ref()
                        .is_some_and(|folder| *folder != config.servers[index].folder)
                    {
                        return Err("The install folder changed. Run Find mods on disk again.".into());
                    }
                    if !can_change_mod_list(config, live, index, unlocked.as_deref()) {
                        return Err("The server is busy or its settings are locked. No mods were imported.".into());
                    }
                    mods::import_marked_list(&mut config.servers[index], &list, &marks, replace);
                    Ok(())
                },
                |why| why,
            )?;
            let verb = if scanned_install.is_some() { "Found" } else { "Imported" };
            let message = format!("{verb} {} mod{}", list.len(), if list.len() == 1 { "" } else { "s" });
            Ok(message)
        })
    }

    pub(crate) fn start_mod_copy(
        self: &Arc<Self>,
        from: &str,
        to: &str,
        unlocked: Option<&str>,
        options: mods::ModCopyOptions,
        revision: String,
    ) -> Result<thread::JoinHandle<Result<String, String>>, String> {
        let from = from.to_owned();
        let unlocked = unlocked.map(str::to_owned);
        self.run_mod_import(to, "Copying mods", move |engine, target| {
            engine
                .copy_mods_between_checked(&from, &target.endpoint, unlocked.as_deref(), options, |source, destination| {
                    if mods::mod_copy_revision(source, destination, options) != revision {
                        return Err(format!(
                            "Mods changed before copying to {}. Review the new preview and try again.",
                            target.name
                        ));
                    }
                    Ok(())
                })
                .map(|result| result.summary(options.replace))
                .map_err(|error| match error {
                    ModCopyCheckedError::NotFound => LIST_MOVED.into(),
                    ModCopyCheckedError::Refused(why) | ModCopyCheckedError::SaveFailed(why) | ModCopyCheckedError::Check(why) => why,
                })
        })
    }

    #[cfg(test)]
    pub(crate) fn copy_mods_between(
        &self,
        from_endpoint: &str,
        to_endpoint: &str,
        unlocked: Option<&str>,
        options: mods::ModCopyOptions,
    ) -> Result<ModCopyResult, String> {
        self.copy_mods_between_checked(from_endpoint, to_endpoint, unlocked, options, |_, _| {
            Ok::<(), std::convert::Infallible>(())
        })
        .map_err(|error| match error {
            ModCopyCheckedError::NotFound => LIST_MOVED.into(),
            ModCopyCheckedError::Refused(why) | ModCopyCheckedError::SaveFailed(why) => why,
            ModCopyCheckedError::Check(never) => match never {},
        })
    }

    /// Validate both profiles under the same save turn as the edit.
    pub(crate) fn copy_mods_between_checked<E>(
        &self,
        from_endpoint: &str,
        to_endpoint: &str,
        unlocked: Option<&str>,
        options: mods::ModCopyOptions,
        check: impl FnOnce(&Server, &Server) -> Result<(), E>,
    ) -> Result<ModCopyResult, ModCopyCheckedError<E>> {
        if from_endpoint.trim().is_empty() || to_endpoint.trim().is_empty() {
            return Err(ModCopyCheckedError::NotFound);
        }
        if from_endpoint == to_endpoint {
            return Err(ModCopyCheckedError::Refused("Cannot copy mods from a server onto itself.".into()));
        }
        let (source_name, target_name, target_running, preview) = self.commit_mod_edit(
            |config, live| {
                let from_index = mod_import_index(config, from_endpoint).ok_or(ModCopyCheckedError::NotFound)?;
                let to_index = mod_import_index(config, to_endpoint).ok_or(ModCopyCheckedError::NotFound)?;
                check(&config.servers[from_index], &config.servers[to_index]).map_err(ModCopyCheckedError::Check)?;
                let target_state = live.get(to_index).map(|entry| entry.state).unwrap_or(State::Stopped);
                let target_running = matches!(target_state, State::Starting | State::Running | State::Stopping);
                if !can_change_mod_list(config, live, to_index, unlocked) {
                    let target_name = &config.servers[to_index].name;
                    return Err(ModCopyCheckedError::Refused(if target_running {
                        format!("{target_name} is running and settings are locked. Unlock settings or stop it first.")
                    } else {
                        format!("Wait for {target_name}'s current task to finish before copying mods.")
                    }));
                }
                let source = config.servers[from_index].clone();
                if !source.mods.iter().any(|id| *id > 0) {
                    return Err(ModCopyCheckedError::Refused(format!("{} has no mods to copy.", source.name)));
                }
                let target_name = config.servers[to_index].name.clone();
                let preview = mods::copy_mods_into(&source, &mut config.servers[to_index], options);
                if preview.selected_count == 0 {
                    return Err(ModCopyCheckedError::Refused(format!(
                        "No mods on {} match the selected copy options.",
                        source.name
                    )));
                }
                Ok((source.name, target_name, target_running, preview))
            },
            ModCopyCheckedError::SaveFailed,
        )?;
        if preview.would_change {
            let target_index = mod_import_index(&self.config(), to_endpoint);
            if let Some(index) = target_index {
                let verb = if options.replace { "Replaced" } else { "Copied" };
                self.note(
                    index,
                    format!(
                        "{verb} mods from {source_name}: {} added, {} kept, {} removed",
                        preview.added.len(),
                        preview.kept.len(),
                        preview.removed.len()
                    ),
                );
            }
        }
        Ok(ModCopyResult {
            source_name,
            target_name,
            added: preview.added.len(),
            kept: preview.kept.len(),
            removed: preview.removed.len(),
            skipped: preview.skipped.len(),
            changed: preview.would_change,
            target_running,
        })
    }

    pub(crate) fn sync_mod_lists(
        &self,
        endpoint: &str,
        targets: &[String],
        unlocked: Option<&str>,
        replace: bool,
    ) -> (usize, usize, usize) {
        let mut config = self.config();
        Self::sync_mod_lists_in(&mut config, &self.live(), endpoint, targets, unlocked, false, replace)
    }

    /// Return changed, unchanged and skipped counts for distinct requested IDs.
    pub(crate) fn sync_mod_lists_in(
        config: &mut Config,
        live: &[Live],
        endpoint: &str,
        targets: &[String],
        unlocked: Option<&str>,
        force: bool,
        replace: bool,
    ) -> (usize, usize, usize) {
        let targets: std::collections::HashSet<_> = targets.iter().collect();
        let Some(source) = config
            .servers
            .iter()
            .find(|s| s.endpoint == endpoint && !endpoint.is_empty())
            .filter(|s| s.mods.iter().any(|id| *id > 0))
            .cloned()
        else {
            return (0, 0, targets.len());
        };
        let mut changed = 0;
        let mut unchanged = 0;
        for id in targets.iter().copied().filter(|id| !id.is_empty() && id.as_str() != endpoint) {
            let Some(index) = mod_import_index(config, id) else { continue };
            let target_unlocked = if force { Some(id.as_str()) } else { unlocked };
            if can_change_mod_list(config, live, index, target_unlocked) {
                let target = &mut config.servers[index];
                let before = target.clone();
                mods::sync_into(&source, target, replace);
                if same_mod_settings(target, &before) {
                    unchanged += 1;
                } else {
                    changed += 1;
                }
            }
        }
        (changed, unchanged, targets.len() - changed - unchanged)
    }

    pub(crate) fn import_mod_files(
        self: &Arc<Self>,
        endpoint: &str,
        source: PathBuf,
        list: Vec<(u64, String)>,
        replace: bool,
    ) -> Result<thread::JoinHandle<Result<String, String>>, String> {
        self.run_mod_import(endpoint, IMPORTING_MOD_FILES, move |engine, server| {
            let skipped = engine.import_mod_files_held(&server.endpoint, &source, &list, replace)?;
            let left = if skipped == 0 {
                String::new()
            } else {
                format!(". {skipped} had no files there, or other files here already, and were left for the game to fetch")
            };
            Ok(format!(
                "Imported {} mods and verified the files of {}{left}",
                list.len(),
                list.len() - skipped
            ))
        })
    }

    pub(super) fn import_mod_files_held(
        &self,
        endpoint: &str,
        source: &Path,
        list: &[(u64, String)],
        replace: bool,
    ) -> Result<usize, String> {
        let (index, server) = {
            let config = self.config();
            let index = mod_import_index(&config, endpoint).ok_or(LIST_CHANGED)?;
            if self
                .live()
                .get(index)
                .is_none_or(|entry| entry.state != State::Busy || entry.settings_zip)
            {
                return Err("Wait for the server's current file work to finish.".into());
            }
            (index, config.servers[index].clone())
        };
        let dest = mods::import_root(Path::new(&server.folder))?;
        let source = mods::import_root(source)?;
        let _claim = transfer::Claim::take(&[&dest, &source])?;
        let siblings = Sharing {
            engine: self,
            held: self.hold_install(index)?,
        };
        let profiles: Vec<_> = self
            .config()
            .servers
            .iter()
            .enumerate()
            .filter(|(i, s)| s.endpoint != endpoint && !siblings.contains(i) && !s.folder.trim().is_empty())
            .map(|(_, s)| (s.name.clone(), s.folder.clone()))
            .collect();
        let root = crate::paths::Real::of(&dest).map_err(|error| error.to_string())?;
        // Catch any sharing or nested profile the reservation didn't cover before touching the install.
        for (name, folder) in profiles {
            if crate::paths::compare(Path::new(&folder), &root, |a, b| a.overlaps(b)).unwrap_or(false) {
                return Err(format!("{name} now shares or overlaps this install. No mods were imported."));
            }
        }
        mods::copy_installed(&source, &dest, list, || {
            self.save_mod_import(endpoint, &server.folder, |stored| {
                mods::import_list(stored, list, replace);
            })
        })
    }

    /// File import calls this after publishing the verified payloads and library, and rolls them back on error.
    fn save_mod_import(&self, endpoint: &str, expected_folder: &str, apply: impl Fn(&mut Server)) -> io::Result<()> {
        let _turn = lock(&self.save_lock);
        let mut proposed = {
            let config = self.config();
            let index = mod_import_index(&config, endpoint).ok_or_else(|| io::Error::other(LIST_CHANGED))?;
            if !crate::paths::host::same_written(&config.servers[index].folder, expected_folder) {
                return Err(io::Error::other(LIST_CHANGED));
            }
            let mut proposed = config.clone();
            apply(&mut proposed.servers[index]);
            proposed
        };
        self.save_mod_snapshot(&mut proposed)?;
        // Add to the live profile's current list in case another setting was edited during the save.
        let mut config = self.config();
        let index = mod_import_index(&config, endpoint).ok_or_else(|| io::Error::other(LIST_CHANGED))?;
        apply(&mut config.servers[index]);
        Ok(())
    }

    fn save_mod_snapshot(&self, proposed: &mut Config) -> io::Result<()> {
        #[cfg(test)]
        if self.fail_saves.load(Ordering::SeqCst) {
            return Err(io::Error::other("saving is switched off in this test"));
        }
        if proposed.no_save {
            return Err(io::Error::other("settings cannot be saved in this mode"));
        }
        proposed.forget_replaced();
        #[cfg(test)]
        let test_target = lock(&self.test_settings_target).clone();
        #[cfg(test)]
        let saved = match test_target {
            Some(target) => proposed.save_for_test(&target),
            None => proposed.save(),
        };
        #[cfg(not(test))]
        let saved = proposed.save();
        saved?.require_persisted()
    }

    /// Takes every mod off a stopped server's list and deletes their files, but those the other servers on its
    /// install need. The list is only cleared once the server and its install are held, so a refusal changes nothing.
    pub fn remove_all_mods(self: &Arc<Self>, index: usize) {
        let Some(server) = self.server(index) else { return };
        self.run_busy_as(index, Some(&server.endpoint), "Deleting mod files", move |engine| {
            let server = engine.server(index).ok_or(LIST_CHANGED)?;
            let (removed, left) = engine
                .on_install_mods(index, |others| mods::remove_all(&server, others))
                .and_then(|done| done)
                .map_err(|why| format!("Nothing was changed. {why}"))?;
            // Found by its id, though a held server can't move in the list.
            if let Some(stored) = engine.config().servers.iter_mut().find(|s| s.endpoint == server.endpoint) {
                stored.mods.clear();
                stored.disabled_mods.clear();
                stored.passive_mods.clear();
                stored.dev_mods.clear();
            }
            engine.save();
            match left {
                0 => Ok(format!("All mods removed, and {removed} mod folders deleted")),
                left => Err(format!(
                    "The mod list was cleared and {removed} mod folders deleted, but {left} couldn't be deleted"
                )),
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mods::ModCopyOptions;
    use crate::paths::TestDir;

    fn sample_source() -> Server {
        Server {
            name: "The Island".into(),
            endpoint: "src".into(),
            map: "TheIsland_WP".into(),
            folder: r"C:\Servers\Island".into(),
            mods: vec![101, 202, 303, 404],
            passive_mods: vec![202],
            disabled_mods: vec![303],
            dev_mods: vec![404],
            mod_names: [
                (101, "Structures Plus".into()),
                (202, "Cosmetics".into()),
                (303, "Disabled Mod".into()),
                (404, "Dev Test".into()),
            ]
            .into(),
            ..Server::default()
        }
    }

    fn copy_fixture(root: &TestDir) -> Arc<Engine> {
        let target = Server {
            name: "Target".into(),
            endpoint: "dst".into(),
            mods: vec![999],
            ..Server::default()
        };
        let engine = Engine::new(
            Config {
                servers: vec![sample_source(), target],
                ..Config::default()
            },
            false,
        );
        engine.use_test_settings_target(&root.join("config.json"));
        engine
    }

    #[test]
    fn staged_mod_save_keeps_tentative_edits_private_and_serializes_waiting_writer() {
        let root = TestDir::new("hub-mod-copy-blocked");
        let engine = copy_fixture(&root);
        let writer = engine.clone();
        let (entered, blocked) = mpsc::channel();
        let (release, wait) = mpsc::channel();
        let first = thread::spawn(move || {
            writer.commit_mod_edit_with(
                |config, _| {
                    config.servers[1].mods = vec![123];
                    Ok(())
                },
                |why| why,
                |staged| {
                    assert_eq!(staged.servers[1].mods, [123]);
                    entered.send(()).unwrap();
                    wait.recv_timeout(std::time::Duration::from_secs(10)).unwrap();
                    Err(io::Error::other("test disk failure"))
                },
            )
        });
        blocked.recv_timeout(std::time::Duration::from_secs(10)).unwrap();
        assert_eq!(engine.server(1).unwrap().mods, [999]);
        engine.config().servers[1].port = 7812;
        let options = ModCopyOptions::default();
        let revision = mods::mod_copy_revision(&engine.server(0).unwrap(), &engine.server(1).unwrap(), options);
        let copy = engine.start_mod_copy("src", "dst", None, options, revision.clone()).unwrap();
        assert_eq!(engine.mod_import_progress("dst"), Some("Copying mods"));
        assert!(engine.start_mod_copy("src", "dst", None, options, revision).is_err());
        assert_eq!(engine.server(1).unwrap().mods, [999]);
        release.send(()).unwrap();
        assert!(first.join().unwrap().unwrap_err().contains("test disk failure"));
        copy.join().unwrap().unwrap();
        assert!(engine.mod_import_progress("dst").is_none());
        let saved: Config = serde_json::from_slice(&fs::read(root.join("config.json")).unwrap()).unwrap();
        for target in [engine.server(1).unwrap(), saved.servers[1].clone()] {
            assert_eq!(target.port, 7812);
            assert_eq!(target.mods, [999, 101, 202, 303, 404]);
        }
    }

    #[test]
    fn desktop_worker_rejects_stale_source_target_and_filter_without_writing() {
        let root = TestDir::new("hub-mod-copy-stale");
        let engine = copy_fixture(&root);
        let options = ModCopyOptions {
            replace: true,
            ..Default::default()
        };
        let revision = mods::mod_copy_revision(&engine.server(0).unwrap(), &engine.server(1).unwrap(), options);
        let attempt = |opts| {
            let worker = engine.start_mod_copy("src", "dst", None, opts, revision.clone()).unwrap();
            assert!(worker.join().unwrap().unwrap_err().contains("changed"));
            assert!(!root.join("config.json").exists());
        };
        engine.config().servers[0].disabled_mods.push(101);
        attempt(options);
        engine.config().servers[0].disabled_mods.pop();
        engine.config().servers[1].mods.push(555);
        attempt(options);
        assert_eq!(engine.server(1).unwrap().mods, [999, 555]);
        engine.config().servers[1].mods.pop();
        attempt(ModCopyOptions {
            include_passive: false,
            ..options
        });
        engine
            .start_mod_copy("src", "dst", None, options, revision)
            .unwrap()
            .join()
            .unwrap()
            .unwrap();
        assert_eq!(engine.server(1).unwrap().mods, [101, 202, 303, 404]);
    }

    #[test]
    fn staged_mod_save_never_publishes_into_a_recreated_target() {
        let root = TestDir::new("hub-mod-copy-recreated");
        let engine = copy_fixture(&root);
        let result = engine.commit_mod_edit_with(
            |config, _| {
                config.servers[1].mods = vec![123];
                Ok(())
            },
            |why| why,
            |staged| {
                engine.save_mod_snapshot(staged)?;
                engine.config().servers[1] = Server {
                    endpoint: "new-destination".into(),
                    mods: vec![321],
                    ..Server::default()
                };
                Ok(())
            },
        );
        assert!(result.unwrap_err().contains("changed"));
        let saved: Config = serde_json::from_slice(&fs::read(root.join("config.json")).unwrap()).unwrap();
        assert_eq!(saved.servers[1].mods, [321]);
        assert_eq!(engine.server(1).unwrap().mods, [321]);
    }

    #[test]
    fn copy_mods_between_works_across_maps_without_folder_and_persists() {
        let root = TestDir::new("hub-mod-copy-persist");
        let saved_path = root.join("config.json");
        let source = sample_source();
        // Newly created Dragontopia server with no install folder yet.
        let target = Server {
            name: "Dragontopia".into(),
            endpoint: "drg".into(),
            map: "Dragontopia_WP".into(),
            folder: String::new(),
            ..Server::default()
        };
        let engine = Engine::new(
            Config {
                servers: vec![source, target],
                ..Config::default()
            },
            false,
        );
        engine.use_test_settings_target(&saved_path);

        let result = engine.copy_mods_between("src", "drg", None, ModCopyOptions::default()).unwrap();
        assert_eq!(result.added, 4);
        assert_eq!(result.kept, 0);
        assert_eq!(result.removed, 0);
        assert_eq!(result.skipped, 0);
        assert!(result.changed);
        assert!(!result.target_running);

        let persisted: Config = serde_json::from_slice(&fs::read(&saved_path).unwrap()).unwrap();
        let saved_target = &persisted.servers[1];
        assert_eq!(saved_target.mods, [101, 202, 303, 404]);
        assert_eq!(saved_target.passive_mods, [202]);
        assert_eq!(saved_target.disabled_mods, [303]);
        assert_eq!(saved_target.dev_mods, [404]);
        assert_eq!(saved_target.mod_names[&101], "Structures Plus");

        // Second identical copy is a no-op and does not even touch disk.
        engine.fail_saves.store(true, Ordering::SeqCst);
        let noop = engine.copy_mods_between("src", "drg", None, ModCopyOptions::default()).unwrap();
        assert!(!noop.changed);
        assert_eq!(noop.kept, 4);
        assert_eq!(noop.added, 0);
    }

    #[test]
    fn copy_mods_between_enforces_guards_running_lock_shared_folder_no_save_and_rollback() {
        let root = TestDir::new("hub-mod-copy-guards");
        let saved_path = root.join("config.json");
        let source = sample_source();
        let target = Server {
            name: "Dragontopia".into(),
            endpoint: "drg".into(),
            // Shared install folder is allowed for mod list copy (unlike Copy Settings).
            folder: source.folder.clone(),
            mods: vec![999],
            mod_names: [(999, "Existing".into())].into(),
            ..Server::default()
        };
        let empty = Server {
            name: "Empty".into(),
            endpoint: "emp".into(),
            ..Server::default()
        };
        let engine = Engine::new(
            Config {
                lock_while_running: true,
                servers: vec![source, target, empty],
                ..Config::default()
            },
            false,
        );
        engine.use_test_settings_target(&saved_path);

        // Same server, missing server, empty source, and filtered-out source are refused.
        assert!(engine
            .copy_mods_between("src", "src", None, ModCopyOptions::default())
            .unwrap_err()
            .contains("onto itself"));
        assert_eq!(
            engine
                .copy_mods_between("missing", "drg", None, ModCopyOptions::default())
                .unwrap_err(),
            LIST_MOVED
        );
        assert!(engine
            .copy_mods_between("emp", "drg", None, ModCopyOptions::default())
            .unwrap_err()
            .contains("no mods to copy"));
        // Even with replace: true, empty source never wipes target.
        assert!(engine
            .copy_mods_between(
                "emp",
                "drg",
                None,
                ModCopyOptions {
                    replace: true,
                    ..ModCopyOptions::default()
                }
            )
            .is_err());
        assert_eq!(engine.config().servers[1].mods, [999]);

        // Busy target refused.
        engine.live()[1].state = State::Busy;
        assert!(engine
            .copy_mods_between("src", "drg", None, ModCopyOptions::default())
            .unwrap_err()
            .contains("current task"));

        // Running target with lock_while_running refused without unlock, succeeds when unlocked.
        engine.live()[1].state = State::Running;
        assert!(engine
            .copy_mods_between("src", "drg", None, ModCopyOptions::default())
            .unwrap_err()
            .contains("locked"));

        // Save failure rolls back in-memory state cleanly.
        engine.fail_saves.store(true, Ordering::SeqCst);
        let save_err = engine
            .copy_mods_between("src", "drg", Some("drg"), ModCopyOptions::default())
            .unwrap_err();
        assert!(save_err.contains("persist"), "{save_err}");
        assert_eq!(
            engine.config().servers[1].mods,
            [999],
            "in-memory state rolled back on save failure"
        );

        // Succeeds when unlocked and save works; reports target_running == true.
        engine.fail_saves.store(false, Ordering::SeqCst);
        let opts = ModCopyOptions {
            replace: true,
            include_passive: false,
            include_disabled: false,
            include_dev: true,
        };
        let res = engine.copy_mods_between("src", "drg", Some("drg"), opts).unwrap();
        assert!(res.changed);
        assert!(res.target_running);
        assert_eq!((res.added, res.removed, res.skipped), (2, 1, 2));
        assert_eq!(engine.config().servers[1].mods, [101, 404]);

        // no_save mode succeeds in memory without writing to disk.
        let no_save_path = root.join("never-written.json");
        let mem_engine = Engine::new(
            Config {
                no_save: true,
                servers: vec![
                    sample_source(),
                    Server {
                        name: "MemTarget".into(),
                        endpoint: "mem".into(),
                        ..Server::default()
                    },
                ],
                ..Config::default()
            },
            false,
        );
        mem_engine.use_test_settings_target(&no_save_path);
        let mem = mem_engine.copy_mods_between("src", "mem", None, ModCopyOptions::default()).unwrap();
        assert!(mem.changed);
        assert_eq!(mem_engine.config().servers[1].mods, [101, 202, 303, 404]);
        assert!(!no_save_path.exists());
    }
}
