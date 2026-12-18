//! The player profile and settings file backups, and moving a server's backup folder: the work behind the
//! Backups page's Players, Settings and Options tabs, for this PC's own window and for a host's routes alike.
//! Each takes `keep`, held until the work ends (the page uses it to read its lists again), and `done`, told
//! whether the work succeeded (a host route ends its job with it).

use std::path::{Path, PathBuf};
use std::sync::{mpsc, Arc};

use chrono::{DateTime, Local};

use super::{Engine, FileClaim};
use crate::backup;
use crate::config::Server;

/// A backup's file name as a client may give it: one plain name, nothing that climbs or names another folder.
pub(crate) fn plain_file_name(name: &str) -> Option<&str> {
    let ok = !name.is_empty()
        && name.len() <= 255
        && !name.contains(['/', '\\', ':', '\0'])
        && name != "."
        && name != ".."
        && !name.starts_with('.');
    ok.then_some(name)
}

fn plural(count: usize, word: &str) -> String {
    format!("{count} {word}{}", if count == 1 { "" } else { "s" })
}

fn tell(done: Option<&mpsc::Sender<bool>>, ok: bool) {
    if let Some(done) = done {
        let _ = done.send(ok);
    }
}

impl Engine {
    /// Each player profile backup of `server`, newest first, with its size.
    pub(crate) fn player_backups_of(server: &Server) -> Vec<(backup::PlayerBackup, u64)> {
        backup::list_players_sized(&server.backups_dir().join(backup::PLAYER_FOLDER))
    }

    /// Each settings file backup of `server`, newest first, with its time and size.
    pub(crate) fn settings_backups_of(server: &Server) -> Vec<(PathBuf, DateTime<Local>, u64)> {
        backup::list_settings(&server.backups_dir().join(backup::SETTINGS_FOLDER))
            .into_iter()
            .map(|(path, when)| {
                let size = std::fs::metadata(&path).map_or(0, |m| m.len());
                (path, when, size)
            })
            .collect()
    }

    /// The player backup of `server` with this file name, if it is one of its listed backups.
    pub(crate) fn player_backup_named(server: &Server, name: &str) -> Option<PathBuf> {
        let name = plain_file_name(name)?;
        Self::player_backups_of(server)
            .into_iter()
            .map(|(backup, _)| backup.path)
            .find(|path| path.file_name().is_some_and(|n| n == name))
    }

    /// The settings backup of `server` with this file name, if it is one of its listed backups.
    pub(crate) fn settings_backup_named(server: &Server, name: &str) -> Option<PathBuf> {
        let name = plain_file_name(name)?;
        Self::settings_backups_of(server)
            .into_iter()
            .map(|(path, ..)| path)
            .find(|path| path.file_name().is_some_and(|n| n == name))
    }

    /// Puts one player's profile back from the backup at `path`, saving the current one first. False when the
    /// server isn't stopped and free, or isn't `expected`.
    pub(crate) fn restore_player_backup(
        self: &Arc<Self>,
        index: usize,
        expected: Option<&str>,
        path: PathBuf,
        keep: impl Send + 'static,
        done: Option<mpsc::Sender<bool>>,
    ) -> bool {
        let Some(server) = self.server(index) else { return false };
        let folder = server.backups_dir().join(backup::PLAYER_FOLDER);
        let saves = server.saves_dir();
        self.run_busy_as(index, expected, "Restoring a player profile", move |engine| {
            let _keep = keep;
            let result = (|| {
                if !server.safe_map_name() {
                    return Err("The profile was not restored: the server's world location is not valid".to_string());
                }
                if let Some(why) = engine.saves_refusal(&server) {
                    return Err(format!("The profile was not restored: {why}"));
                }
                let _sharing = engine.hold_saves_until_dropped(index)?;
                backup::restore_player(&path, &saves, &folder)
                    .map(|_| "Player profile restored. The one it replaced was saved first.".to_string())
                    .map_err(|error| format!("The profile was not restored: {error}"))
            })();
            tell(done.as_ref(), result.is_ok());
            result
        })
    }

    /// Puts Game.ini and GameUserSettings.ini back from the settings backup at `path`, keeping the current files
    /// and the edits waiting for the next start. False when the server isn't stopped and free, or isn't `expected`.
    pub(crate) fn restore_settings_backup(
        self: &Arc<Self>,
        index: usize,
        expected: Option<&str>,
        path: PathBuf,
        keep: impl Send + 'static,
        done: Option<mpsc::Sender<bool>>,
    ) -> bool {
        let Some(owner) = self.server(index) else { return false };
        let (ini, folder) = (owner.ini_dir(), owner.backups_dir().join(backup::SETTINGS_FOLDER));
        self.run_busy_as(index, expected, "Restoring settings", move |engine| {
            let _keep = keep;
            let result = restore_settings(engine, index, &owner, &path, &ini, &folder);
            tell(done.as_ref(), result.is_ok());
            result
        })
    }

    /// Zips Game.ini and GameUserSettings.ini of the server at `index` into its settings backups, off the caller's
    /// thread, and says how it went in a toast. Reserved in one step with its check, so a settings upload can't
    /// write the files while they're zipped.
    pub(crate) fn create_settings_backup(
        self: &Arc<Self>,
        index: usize,
        endpoint: &str,
        keep: impl Send + 'static,
        done: Option<mpsc::Sender<bool>>,
    ) -> Result<(), String> {
        let mark = self.reserve_settings_zip(index, endpoint)?;
        let server = mark.server.clone();
        let dir = server.ini_dir();
        let files = [
            ("GameUserSettings.ini", dir.join("GameUserSettings.ini")),
            ("Game.ini", dir.join("Game.ini")),
        ];
        let folder = server.backups_dir().join(backup::SETTINGS_FOLDER);
        let engine = self.clone();
        std::thread::spawn(move || {
            // The work's end is told and the file task let go even on a panic, so closing can't wait forever.
            let _keep = keep;
            let _mark = mark;
            let Ok(_files) = FileClaim::take(&[&dir, &folder]) else {
                engine.toast("The settings backup was not made because another file task is using the folder");
                tell(done.as_ref(), false);
                return;
            };
            // Whether another server shares the folder is read on disk, so here and not on the caller's thread.
            let keep = engine.settings_keep(index, &server);
            let result = backup::create_settings(&files, &folder, keep);
            tell(done.as_ref(), matches!(result, Ok(Some(_))));
            engine.toast(match result {
                Ok(Some(_)) => "Settings backed up".to_string(),
                Ok(None) => "Game.ini or GameUserSettings.ini doesn't exist yet, so there was nothing to back up".to_string(),
                Err(error) => format!("The settings backup failed: {error}"),
            });
        });
        Ok(())
    }

    /// Deletes one player or settings backup of a server, off the caller's thread, and says so in a toast.
    pub(crate) fn delete_side_backup(
        self: &Arc<Self>,
        server: &Server,
        path: PathBuf,
        player: bool,
        keep: impl Send + 'static,
        done: Option<mpsc::Sender<bool>>,
    ) {
        let base = server.backups_dir();
        let engine = self.clone();
        std::thread::spawn(move || {
            let _keep = keep;
            let result = if player {
                backup::delete_player_backup(&base.join(backup::PLAYER_FOLDER), &path)
            } else {
                backup::delete_backup_file(&base.join(backup::SETTINGS_FOLDER), &path)
            };
            tell(done.as_ref(), result.is_ok());
            engine.toast(result.map_or_else(|error| format!("Could not delete it: {error}"), |()| "Backup deleted".to_string()));
        });
    }

    /// Points the server at `index` at a new backup folder and takes its backups along, unless another server
    /// shares either folder. False when the server isn't stopped and free, or isn't `expected`.
    pub(crate) fn change_backup_folder_as(
        self: &Arc<Self>,
        index: usize,
        expected: Option<&str>,
        path: String,
        keep: impl Send + 'static,
        done: Option<mpsc::Sender<bool>>,
    ) -> bool {
        self.run_busy_as(index, expected, "Moving backups", move |engine| {
            let _keep = keep;
            let result = change_backup_folder(engine, index, path);
            tell(done.as_ref(), result.is_ok());
            result
        })
    }
}

fn restore_settings(engine: &Arc<Engine>, index: usize, owner: &Server, path: &Path, ini: &Path, folder: &Path) -> Result<String, String> {
    let sharing = engine.hold_ini_sharing(index)?;
    let indexes: Vec<_> = std::iter::once(index).chain(sharing.iter().copied()).collect();
    let keep = engine.settings_keep(index, owner);
    // Edits waiting for the next start would otherwise be written over the restored files.
    let names = backup::entries(path).map_err(|error| format!("The settings backup could not be read: {error}"))?;
    let files: Vec<&str> = ["Game.ini", "GameUserSettings.ini"]
        .into_iter()
        .filter(|file| names.iter().any(|n| n == file))
        .collect();
    // What waited when this backup was made comes back with it. Read, and trusted, before any file changes.
    let note = backup::settings_queue_note(path);
    let earlier = crate::config::QueuedEdits::load(&note).map_err(|error| format!("The settings were not restored, and nothing was changed: the changes that were waiting when this backup was made couldn't be read back ({error}). Delete {} to restore it without them.", note.display()))?;
    let (count, safety) = crate::ini::rollback_on_error(ini, &files, || {
        let restored = backup::restore_settings_keeping_with(path, ini, folder, |safety| engine.keep_ini_queues(&indexes, &files, safety))?;
        engine.commit_ini_queues(&indexes, &files, earlier)?;
        Ok(restored)
    })
    .map_err(|error| format!("The settings were not restored: {error}"))?;
    // A failed commit never reaches here, so the earlier note is still available.
    if safety.as_ref().is_none_or(|safety| backup::settings_queue_note(safety) != note) {
        let _ = std::fs::remove_file(&note);
    }
    if let Some(safety) = safety.as_deref() {
        backup::prune_settings_keeping(folder, keep.max(1).saturating_add(1), Some(safety));
    }
    Ok(format!(
        "Settings restored ({}). The earlier files and displaced waiting changes were kept where available.",
        plural(count, "file")
    ))
}

/// Moves the backups of the server at `index` to `path` and saves the new folder. Refused when another server
/// keeps its backups for this map there, or when the new folder lies inside what backups copy.
pub(crate) fn change_backup_folder(engine: &Engine, index: usize, path: String) -> Result<String, String> {
    if !path.is_empty() {
        crate::import::check_host_path(Path::new(&path))?;
        if path.chars().any(char::is_control) || Path::new(&path).components().any(|c| c == std::path::Component::ParentDir) {
            return Err("Choose a full backup folder without parent directory references or control characters.".into());
        }
        #[cfg(windows)]
        crate::paths::check_transfer_name(&Path::new(&path).join("Archive")).map_err(|e| e.to_string())?;
    }
    engine
        .check_saving_enabled()
        .map_err(|error| format!("The backup folder was not changed: {error}"))?;
    let mut server = engine.server(index).ok_or("That server is gone")?;
    let from = server.backups_dir();
    let old = server.clone();
    server.backup_dir = path.clone();
    let to = server.backups_dir();
    let _files = FileClaim::take(&[&from, &to])?;
    backup::check_move_source(&from).map_err(|e| format!("The backup folder was not changed: {e}"))?;
    let shared_from = engine.shares_backups(index, &old);
    if let Some(other) = engine.shares_backups(index, &server) {
        return Err(format!(
            "{other} keeps its backups for this map in {}, so the backup folder was not changed. Choose another folder.",
            to.display()
        ));
    }
    if let Some(input) = backed_up_folder_holding(&server, &to) {
        return Err(format!("{} is inside {}, which backups copy, so each backup would hold the ones before it. The backup folder was not changed. Choose another folder.", to.display(), input.display()));
    }
    let moved = if from == to || shared_from.is_some() {
        0
    } else {
        backup::move_all(&from, &to).map_err(|error| {
            format!(
                "The backup folder was not changed. Backups may now be in {} and {}: {error}",
                from.display(),
                to.display()
            )
        })?
    };
    let turn = super::lock(&engine.save_lock);
    if let Some(stored) = engine.config().servers.get_mut(index) {
        stored.backup_dir = path;
    }
    if let Err(error) = engine.save_in_turn(&turn).and_then(crate::config::SaveOutcome::require_persisted) {
        if moved == 0 {
            if let Some(stored) = engine.config().servers.get_mut(index) {
                stored.backup_dir = old.backup_dir;
            }
            return Err(format!(
                "The backup folder was not changed because settings could not be saved: {error}"
            ));
        }
        return Err(format!(
            "Moved {} to {}, but settings could not be saved ({error}). Save settings before restarting.",
            plural(moved, "backup"),
            to.display()
        ));
    }
    drop(turn);
    Ok(match shared_from {
        Some(other) if from != to => format!("Backup folder changed. The old backups stayed in {}, as {other} keeps its backups there too and whose is whose can't be told apart.", from.display()),
        _ => format!("Backup folder changed. Moved {}.", plural(moved, "backup")),
    })
}

/// The folder a backup copies whole that `to` lies in, if any: the mods' saves, or the cluster's
/// when its data is backed up, found as the backup finds it, launch options and all. By real paths,
/// so a link or another spelling can't hide it; a path that can't be resolved counts as inside.
pub(crate) fn backed_up_folder_holding(server: &Server, to: &Path) -> Option<PathBuf> {
    let mut copied = vec![server.save_games_dir()];
    let (cluster_id, cluster_base) = crate::launch::cluster_place(server);
    if server.include_cluster && !cluster_id.is_empty() {
        copied.push(cluster_base.join("clusters").join(&cluster_id));
    }
    copied.into_iter().find(|folder| crate::paths::within(to, folder).unwrap_or(true))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::Ordering;

    #[test]
    fn change_backup_folder_refuses_when_saving_is_disabled_and_surfaces_save_failure() {
        let root = crate::paths::own_dir("side-backup-save");
        let server = Server {
            name: "Alpha".into(),
            endpoint: "alpha".into(),
            folder: root.join("alpha").to_string_lossy().into_owned(),
            ..Server::default()
        };
        let from = server.backups_dir();
        std::fs::create_dir_all(&from).unwrap();
        let archive = from.join(format!("{}_01.11.2026_10.00.00.zip", server.map));
        std::fs::write(&archive, b"backup").unwrap();
        let dest = root.join("moved").to_string_lossy().into_owned();

        let engine = Engine::new(
            crate::config::Config {
                servers: vec![server],
                no_save: true,
                ..Default::default()
            },
            false,
        );
        assert!(change_backup_folder(&engine, 0, dest.clone()).is_err());
        assert!(archive.exists(), "no_save must not move backups before refusing");
        assert!(engine.config().servers[0].backup_dir.is_empty());

        engine.config().no_save = false;
        engine.fail_saves.store(true, Ordering::SeqCst);
        let err = change_backup_folder(&engine, 0, dest).unwrap_err();
        assert!(err.contains("could not be saved"), "{err}");
    }
}
