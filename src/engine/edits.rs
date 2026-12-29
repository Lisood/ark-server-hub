//! Debounced operator edits belong to the host, even while no client is connected.
use super::{lock, write_app_log, Engine, State};
use crate::config::Server;
use crate::settings_file::{slot, write_files, Revisions, Stamps, Written};
use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

const SAVE_DELAY: Duration = Duration::from_millis(600);
const HELD_RETRIES: u32 = 5;
type FileKey = (String, &'static str);

#[derive(Default)]
pub(super) struct Edits {
    state: Mutex<Queue>,
    wake: Condvar,
}

#[derive(Default)]
struct Queue {
    pending: BTreeMap<FileKey, Pending>,
    outcomes: HashMap<FileKey, IniOutcome>,
    writing: Option<String>,
    config_due: Option<Instant>,
    generation: u64,
    stopping: bool,
}

#[derive(Clone)]
struct Pending {
    generation: u64,
    due: Option<Instant>,
    text: String,
    /// The files as the edit's page read them. Whether they guard the write is decided when it is written.
    read: Revisions,
    /// The install folder the edit was made for, so it never lands in another one.
    folder: String,
    whole: bool,
    held_retries: u32,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum IniStatus {
    Saved,
    Conflict,
    Failed,
    Removed,
}

pub(crate) struct IniOutcome {
    pub(crate) generation: u64,
    pub(crate) stamps: Stamps,
    pub(crate) revisions: Revisions,
    pub(crate) status: IniStatus,
}

impl Queue {
    fn next_due(&self) -> Option<Instant> {
        self.pending.values().filter_map(|edit| edit.due).chain(self.config_due).min()
    }
}

/// Gives the servers held for an edit back when it ends, however it ends.
struct Claim<'a>(&'a Engine, Vec<usize>);

impl Drop for Claim<'_> {
    fn drop(&mut self) {
        self.0.release_settings(&self.1)
    }
}

/// A settings file as the next start reads it, and the file on disk that was worked out from.
pub(crate) struct NextFile {
    pub(crate) text: String,
    pub(crate) revision: Option<String>,
    pub(crate) stamps: Stamps,
}

impl Engine {
    pub(crate) fn touched(&self, now: Instant) {
        lock(&self.edits.state).config_due = Some(now + SAVE_DELAY);
        self.edits.wake.notify_one();
    }

    #[cfg(feature = "desktop")]
    pub(crate) fn config_edit_due(&self) -> Option<Instant> {
        lock(&self.edits.state).config_due
    }

    pub(crate) fn stage_ini(&self, now: Instant, endpoint: &str, file: &'static str, text: String, read: Revisions, whole: bool) -> u64 {
        let folder = self
            .config()
            .servers
            .iter()
            .find(|server| server.endpoint == endpoint)
            .map(|server| server.folder.clone())
            .unwrap_or_default();
        let mut queue = lock(&self.edits.state);
        queue.generation += 1;
        let generation = queue.generation;
        let key = (endpoint.to_owned(), file);
        let whole = whole || queue.pending.get(&key).is_some_and(|edit| edit.whole);
        queue.pending.insert(
            key,
            Pending {
                generation,
                due: Some(now + SAVE_DELAY),
                text,
                read,
                folder,
                whole,
                held_retries: 0,
            },
        );
        self.edits.wake.notify_one();
        generation
    }

    #[cfg(test)]
    fn ini_pending(&self, endpoint: &str, file: &'static str) -> bool {
        lock(&self.edits.state).pending.contains_key(&(endpoint.to_owned(), file))
    }

    pub(crate) fn take_ini_outcome(&self, endpoint: &str, file: &'static str) -> Option<IniOutcome> {
        lock(&self.edits.state).outcomes.remove(&(endpoint.to_owned(), file))
    }

    pub(crate) fn ini_edit_waiting(&self, endpoint: &str) -> bool {
        let queue = lock(&self.edits.state);
        queue.writing.as_deref() == Some(endpoint) || queue.pending.iter().any(|((id, _), edit)| id == endpoint && edit.due.is_some())
    }

    pub(crate) fn has_staged_ini(&self, endpoint: &str, file: &str) -> bool {
        let queue = lock(&self.edits.state);
        queue.writing.as_deref() == Some(endpoint) || queue.pending.keys().any(|(id, name)| id == endpoint && *name == file)
    }

    pub(crate) fn ini_write_in_progress(&self) -> bool {
        lock(&self.edits.state).writing.is_some()
    }

    pub(crate) fn files_turn(&self) -> MutexGuard<'_, ()> {
        #[cfg(test)]
        if let Some(hook) = lock(&self.before_turn).as_mut() {
            hook();
        }
        lock(&self.ini_turn)
    }

    pub(crate) fn start_edit_timer(self: &Arc<Self>) {
        let (engine, edits) = (Arc::downgrade(self), self.edits.clone());
        std::thread::spawn(move || {
            let mut queue = lock(&edits.state);
            while !queue.stopping {
                let now = Instant::now();
                match queue.next_due().map(|due| due.saturating_duration_since(now)) {
                    None => queue = edits.wake.wait(queue).unwrap_or_else(|e| e.into_inner()),
                    Some(left) if !left.is_zero() => {
                        queue = edits.wake.wait_timeout(queue, left).unwrap_or_else(|e| e.into_inner()).0;
                    }
                    Some(_) => {
                        drop(queue);
                        let Some(engine) = engine.upgrade() else { return };
                        engine.tick_edits(now, write_files);
                        drop(engine);
                        queue = lock(&edits.state);
                    }
                }
            }
        });
    }

    pub(crate) fn stop_edit_timer(&self) {
        lock(&self.edits.state).stopping = true;
        self.edits.wake.notify_one();
    }

    fn tick_edits(&self, now: Instant, write: impl FnMut(&Server, &[(&'static str, String)], Option<Revisions>) -> Written) {
        let ini_due = lock(&self.edits.state)
            .pending
            .values()
            .any(|edit| edit.due.is_some_and(|due| due <= now));
        // Settings first: a settings file on a stalled drive must not hold up the other servers' changes.
        let save = {
            let mut queue = lock(&self.edits.state);
            queue.config_due.take_if(|due| *due <= now).is_some()
        };
        if save {
            self.save();
        }
        if ini_due {
            let turn = self.files_turn();
            self.write_ini_edits(now, None, false, &turn, write);
        }
    }

    /// Whether a pending edit is waiting out a file another program holds open.
    pub(crate) fn ini_edits_held(&self) -> bool {
        lock(&self.edits.state).pending.values().any(|edit| edit.held_retries > 0)
    }

    /// Logs each pending edit that is left unwritten, as the host is closing without it.
    pub(crate) fn log_unwritten_edits(&self) {
        for (endpoint, file) in lock(&self.edits.state).pending.keys() {
            write_app_log(
                "settings",
                &format!("A pending {file} edit for profile {endpoint} couldn't be written before closing, so it wasn't kept."),
            );
        }
    }

    pub(crate) fn flush_ini_edits(&self, endpoint: Option<&str>) {
        let turn = self.files_turn();
        self.flush_ini_in_turn(endpoint, &turn);
    }

    pub(crate) fn flush_ini_in_turn(&self, endpoint: Option<&str>, turn: &MutexGuard<'_, ()>) {
        self.write_ini_edits(Instant::now(), endpoint, true, turn, write_files);
    }

    fn write_ini_edits(
        &self,
        now: Instant,
        endpoint: Option<&str>,
        force: bool,
        _turn: &MutexGuard<'_, ()>,
        mut write: impl FnMut(&Server, &[(&'static str, String)], Option<Revisions>) -> Written,
    ) {
        let keys: Vec<_> = lock(&self.edits.state)
            .pending
            .iter()
            .filter(|((id, _), edit)| endpoint.is_none_or(|only| only == id) && (force || edit.due.is_some_and(|due| due <= now)))
            .map(|(key, _)| key.clone())
            .collect();
        for key in keys {
            let (endpoint, file) = (&key.0, key.1);
            let edit = {
                let mut queue = lock(&self.edits.state);
                let Some(edit) = queue
                    .pending
                    .get(&key)
                    .filter(|edit| force || edit.due.is_some_and(|due| due <= now))
                    .cloned()
                else {
                    continue;
                };
                queue.writing = Some(endpoint.clone());
                edit
            };
            // Decided now, not when staged: a server stopped since then no longer rewrites its own files.
            let found = {
                let config = self.config();
                config
                    .servers
                    .iter()
                    .enumerate()
                    .find(|(_, s)| s.endpoint == *endpoint)
                    .map(|(index, s)| {
                        let running = self.state_of(index).is_some_and(|state| state != State::Stopped);
                        (s.clone(), running)
                    })
            };
            let (server, running) = found.map_or((None, false), |(server, running)| (Some(server), running));
            let base = (!running || edit.whole).then(|| edit.read.clone());
            let Some(server) = server else {
                let mut queue = lock(&self.edits.state);
                let generation = queue.pending.remove(&key).map_or(edit.generation, |edit| edit.generation);
                queue.outcomes.insert(
                    key.clone(),
                    IniOutcome {
                        generation,
                        stamps: Default::default(),
                        revisions: Revisions::default(),
                        status: IniStatus::Removed,
                    },
                );
                queue.writing = None;
                drop(queue);
                write_app_log("settings", &format!("Dropped pending {file} edit for removed profile {endpoint}"));
                continue;
            };

            let moved = server.folder != edit.folder;
            let text = [(file, edit.text)];
            let written = if moved {
                Ok(Written {
                    stamps: Default::default(),
                    revisions: Revisions::default(),
                    wrote: [false; 2],
                    skipped: vec![file],
                    held: Vec::new(),
                    error: None,
                })
            } else if server.folder.trim().is_empty() {
                Err(std::io::Error::other(format!("Choose an install folder for {} first", server.name)))
            } else if edit.whole {
                self.save_whole(&server, file, &text[0].1, &edit.read)
            } else if server.ini_guards.contains_key(file) {
                Err(std::io::Error::other(
                    "A protected whole-file edit is waiting. Apply or discard it before changing guided settings.",
                ))
            } else {
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| write(&server, &text, base.clone())))
                    .map_err(|_| std::io::Error::other("the save stopped unexpectedly"))
            }
            .unwrap_or_else(|error| Written {
                stamps: Default::default(),
                revisions: Revisions::default(),
                wrote: [false; 2],
                skipped: Vec::new(),
                held: Vec::new(),
                error: Some(error),
            });
            let at = slot(file);
            let held = written.held.contains(&file);
            let status = if written.wrote[at] {
                IniStatus::Saved
            } else if written.skipped.contains(&file) {
                IniStatus::Conflict
            } else {
                IniStatus::Failed
            };

            let mut queue = lock(&self.edits.state);
            queue.writing = None;
            let current = queue.pending.get_mut(&key).expect("the edit stays pending while writing");
            if current.generation != edit.generation {
                // This write advanced the same base a newer edit was built from.
                if status == IniStatus::Saved && current.read == edit.read {
                    current.read[at].clone_from(&written.revisions[at]);
                }
                continue;
            }
            let mut report = true;
            if status == IniStatus::Failed {
                current.due = None;
                if held && current.held_retries < HELD_RETRIES {
                    current.due = Some(now + Duration::from_millis(500 << current.held_retries));
                    current.held_retries += 1;
                    report = false;
                } else if held {
                    report = current.held_retries == HELD_RETRIES;
                    current.held_retries = HELD_RETRIES + 1;
                }
            } else {
                queue.pending.remove(&key);
            }
            if report {
                queue.outcomes.insert(
                    key.clone(),
                    IniOutcome {
                        generation: edit.generation,
                        stamps: written.stamps,
                        revisions: written.revisions.clone(),
                        status,
                    },
                );
            }
            drop(queue);
            // A forced write can arm a retry while the timer waits for a different deadline.
            self.edits.wake.notify_one();

            if !report {
                continue;
            }
            match status {
                IniStatus::Conflict if moved => self.toast(format!(
                    "Could not save settings: {}'s install folder changed after {file} was edited, so the edit wasn't written to the new one.",
                    server.name
                )),
                IniStatus::Conflict => self.toast(format!(
                    "Could not save settings: {file} changed outside this app. Review the settings page before trying again."
                )),
                IniStatus::Failed if held => self.toast(format!(
                    "Could not save settings: {}'s {file} is still held open. The edit is kept for a later retry.",
                    server.name
                )),
                IniStatus::Failed => self.toast(format!(
                    "Could not save settings: {}",
                    written
                        .error
                        .map_or_else(|| format!("{file} was not written"), |error| error.to_string())
                )),
                IniStatus::Saved | IniStatus::Removed => {}
            }
        }
    }

    /// Keeps a row for the next start, in the same turn as a tool's write and undo.
    pub(crate) fn remember_ini_key(&self, endpoint: &str, file: &str, section: &str, key: &str, value: &str, _turn: &MutexGuard<'_, ()>) {
        let changed = {
            let mut config = self.config();
            let Some((index, server)) = config
                .servers
                .iter_mut()
                .enumerate()
                .find(|(_, server)| server.endpoint == endpoint)
            else {
                return;
            };
            let replaced = server.forget_waiting_key(key);
            let waiting = server.pending_ini.len() + server.pending_files.len();
            server.retain_pending_ini(|row| !(row[0] == file && row[1].eq_ignore_ascii_case(section) && row[2].eq_ignore_ascii_case(key)));
            // A guarded file is only good as it was sealed, so a single value goes over it at the next start instead.
            if self.state_of(index) == Some(State::Stopped) && !server.ini_guards.contains_key(file) {
                for pending in server.pending_files.iter_mut().filter(|pending| pending[0] == file) {
                    pending[1] = crate::ini::set(&pending[1], section, key, value);
                }
                waiting > 0 || replaced
            } else {
                server
                    .pending_ini
                    .push([file.to_owned(), section.to_owned(), key.to_owned(), value.to_owned()]);
                true
            }
        };
        if changed {
            self.touched(Instant::now());
        }
    }

    /// Takes one setting's line out for the next start, for a server that runs or has a whole file waiting. Whatever
    /// else waits stays: the single values still go over the file. None when there is no such line.
    pub(crate) fn drop_line_at_next_start(
        &self,
        endpoint: &str,
        file: &'static str,
        section: &str,
        key: &str,
        _turn: &MutexGuard<'_, ()>,
    ) -> Result<Option<NextFile>, String> {
        let say = |error: std::io::Error| error.to_string();
        let index = self
            .config()
            .servers
            .iter()
            .position(|s| s.endpoint == endpoint)
            .ok_or(super::LIST_MOVED)?;
        let (held, running) = self.hold_for_setting_edit(index, endpoint, true)?;
        let claim = Claim(self, held);
        let peers: Vec<_> = claim.1.iter().copied().filter(|i| *i != index).collect();
        let server = self.server(index).filter(|s| s.endpoint == endpoint).ok_or(super::LIST_MOVED)?;
        self.ini_edit_conflict(index, file, &server, &peers).map_err(say)?;
        let kind = crate::config::WaitingIni::parse(file).ok_or("Unknown settings file")?;
        let old = crate::ini_guard::read(&server, file).map_err(say)?;
        let disk = crate::ini::decode_checked(old.as_deref().unwrap_or_default()).map_err(say)?;
        let prepared = crate::ini_guard::prepare(&server, file).map_err(say)?;
        let whole = server.pending_files.iter().rfind(|row| row[0] == file);
        // A tool's whole file waits without a guard and replaces whatever is on disk, so it stays that way.
        let guarded = prepared.is_some() || whole.is_none();
        let from = match (prepared, whole) {
            (Some(prepared), _) => prepared.text,
            (None, Some(row)) => row[1].trim_start_matches('\u{feff}').to_owned(),
            (None, None) => disk.clone(),
        };
        let (text, gone) = crate::ini::remove_key(&from, section, key);
        let (ours, others): (Vec<_>, Vec<_>) = server
            .pending_ini
            .iter()
            .filter(|row| row[0] == file)
            .cloned()
            .partition(|row| row[1].eq_ignore_ascii_case(section) && row[2].eq_ignore_ascii_case(key));
        if gone == 0 && ours.is_empty() {
            return Ok(None);
        }
        let mut queue = crate::config::QueuedEdits {
            ini: others.clone(),
            ..Default::default()
        };
        if gone > 0 || whole.is_some() {
            if guarded {
                // The game writes the file again as it stops. An edit that can't be added then would keep the server down.
                if running && !crate::ini_guard::follows(&disk, &text) {
                    let alone = crate::ini_guard::follows(&disk, &crate::ini::remove_key(&disk, section, key).0);
                    return Err(if alone {
                        format!(
                            "Stop the server first, or remove the {file} edit under See waiting changes. This can't be added to it safely."
                        )
                    } else {
                        format!("Stop the server first. {file} lists this setting more than once, and the game writes the file again as it stops.")
                    });
                }
                let guard = crate::ini_guard::capture(&server, file, &text, old.as_deref()).map_err(say)?;
                queue.ini_guards.insert(file.into(), guard);
            }
            queue.files.push([file.into(), text.clone()]);
        }
        self.commit_ini_edit(index, file, &server, &peers, queue).map_err(say)?;
        Ok(Some(NextFile {
            text: crate::launch::waiting_entries(text, kind, &others),
            revision: old.as_deref().map(crate::host::sha256_hex),
            stamps: crate::launch::ini_stamps(&server),
        }))
    }

    fn save_whole(&self, server: &Server, file: &'static str, text: &str, expected: &Revisions) -> std::io::Result<Written> {
        use std::io::Error;
        let endpoint = &server.endpoint;
        let index = self
            .config()
            .servers
            .iter()
            .position(|s| &s.endpoint == endpoint)
            .ok_or_else(|| Error::other(super::LIST_MOVED))?;
        let (held, running) = self.hold_for_setting_edit(index, endpoint, true).map_err(Error::other)?;
        let claim = Claim(self, held);
        let peers: Vec<_> = claim.1.iter().copied().filter(|i| *i != index).collect();
        if !self
            .server(index)
            .is_some_and(|s| s.endpoint == *endpoint && s.folder == server.folder)
        {
            return Err(Error::other(super::LIST_MOVED));
        }
        self.ini_edit_conflict(index, file, server, &peers)?;
        let dir = server.ini_dir();
        if let Some(first) = dir.ancestors().find(|parent| parent.exists()) {
            if !first.is_dir() {
                return Err(Error::other(
                    "The INI destination is blocked by a file. Check the installation folder and retry.",
                ));
            }
        }
        let old = match crate::ini_guard::read(server, file) {
            Err(error) if crate::settings_file::held_open(&dir.join(file), &error, false) => {
                return Ok(Written {
                    stamps: crate::launch::ini_stamps(server),
                    revisions: expected.clone(),
                    wrote: [false; 2],
                    skipped: vec![],
                    held: vec![file],
                    error: None,
                })
            }
            result => result?,
        };
        let at = slot(file);
        let mut revisions = expected.clone();
        revisions[at] = old.as_deref().map(crate::host::sha256_hex);
        let mut result = Written {
            stamps: crate::launch::ini_stamps(server),
            revisions,
            wrote: [false; 2],
            skipped: Vec::new(),
            held: Vec::new(),
            error: None,
        };
        if result.revisions[at] != expected[at] {
            result.skipped.push(file);
            return Ok(result);
        }
        let mut queue = crate::config::QueuedEdits::default();
        if running {
            let mut text = text.to_owned();
            // A tool's whole file waits without a guard and replaces whatever is on disk, so a text made from it does too.
            if server.ini_guards.contains_key(file) || !server.pending_files.iter().any(|row| row[0] == file) {
                // The game writes its old values back as it stops, which would pass for a newer change than a single value
                // that waited. So those stay single and go over the file at the start, as the text has them now.
                for row in server.pending_ini.iter().filter(|row| row[0] == file) {
                    let [_, section, key, waiting] = row;
                    if crate::ini::repeats(key, waiting) || crate::config::ManagedPassword::for_ini(file, section, key).is_some() {
                        continue;
                    }
                    let value = crate::ini::get(&text, section, key);
                    text = crate::ini::remove_key(&text, section, key).0;
                    queue
                        .ini
                        .extend(value.map(|value| [file.to_owned(), section.clone(), key.clone(), value]));
                }
                let guard = crate::ini_guard::capture(server, file, &text, old.as_deref())?;
                queue.ini_guards.insert(file.into(), guard);
            }
            queue.files.push([file.into(), text]);
            self.commit_ini_edit(index, file, server, &peers, queue)?;
            result.wrote[at] = true;
        } else {
            let queued = crate::settings_file::waiting_for(server, file);
            if queued {
                self.check_saving_enabled()?
            }
            if let Some(bytes) = old.as_deref() {
                crate::ini_guard::keep_revision(server, file, bytes)?
            }
            let publish = || {
                let written = write_files(server, &[(file, text.into())], Some(expected.clone()));
                if written.wrote[at] && queued {
                    self.commit_ini_edit(index, file, server, &peers, queue)?;
                }
                Ok(written)
            };
            result = if queued {
                crate::ini::rollback_on_error(&dir, &[file], publish)?
            } else {
                publish()?
            };
        }
        Ok(result)
    }
}

impl Drop for Engine {
    fn drop(&mut self) {
        self.stop_edit_timer();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use crate::paths::TestDir;
    use crate::settings_file::read_files;
    use std::path::Path;

    const FILE: &str = "Game.ini";
    const BEFORE: &str = "[Fixture]\r\nValue=old\r\n";
    const AFTER: &str = "[Fixture]\r\nValue=new\r\n";

    fn fixture(root: &Path) -> (Config, Server) {
        let mut config: Config = serde_json::from_str(include_str!("../golden/config_legacy.json")).unwrap();
        let server = &mut config.servers[0];
        assert_eq!(server.endpoint, "ae255ac95a9d041e");
        server.folder = root.to_string_lossy().into_owned();
        let server = server.clone();
        std::fs::create_dir_all(server.ini_dir()).unwrap();
        let mut bytes = vec![0xff, 0xfe];
        bytes.extend(BEFORE.encode_utf16().flat_map(u16::to_le_bytes));
        std::fs::write(server.ini_dir().join(FILE), bytes).unwrap();
        (config, server)
    }

    fn stage(engine: &Engine, server: &Server, now: Instant, text: &str) {
        engine.stage_ini(now, &server.endpoint, FILE, text.into(), read_files(server).revisions, false);
    }

    #[test]
    fn headless_autosave_survives_the_caller_and_matches_the_legacy_desktop_write() {
        let root = TestDir::new("host-autosave");
        let (config, server) = fixture(&root.join("host"));
        let (_, desktop) = fixture(&root.join("desktop"));
        let desktop_base = read_files(&desktop).revisions;
        let written = write_files(&desktop, &[(FILE, AFTER.into())], Some(desktop_base));
        assert!(written.wrote[0], "{:?}", written.error);
        let engine = Engine::new(config, false);
        let target = root.join("config.json");
        engine.use_test_settings_target(&target);
        let now = Instant::now();
        {
            let caller = Arc::clone(&engine);
            stage(&caller, &server, now, AFTER);
            caller.config().shutdown_reason = "headless edit".into();
            caller.touched(now);
        }

        let path = server.ini_dir().join(FILE);
        engine.tick_edits(now + SAVE_DELAY - Duration::from_millis(1), write_files);
        assert!(!target.exists());
        assert_eq!(crate::ini::read_existing(&path).unwrap(), BEFORE);
        engine.tick_edits(now + SAVE_DELAY, write_files);
        assert_eq!(std::fs::read(path).unwrap(), std::fs::read(desktop.ini_dir().join(FILE)).unwrap());
        let saved: Config = serde_json::from_slice(&std::fs::read(target).unwrap()).unwrap();
        assert_eq!(saved.shutdown_reason, "headless edit");
    }

    #[test]
    fn shutdown_flushes_pending_ini_before_the_debounce() {
        let root = TestDir::new("host-autosave-shutdown");
        let (config, server) = fixture(root.as_path());
        let engine = Engine::new(config, false);
        engine.use_test_settings_target(&root.join("config.json"));
        stage(&engine, &server, Instant::now(), AFTER);
        let path = server.ini_dir().join(FILE);
        assert_eq!(crate::ini::read_existing(&path).unwrap(), BEFORE);
        crate::host_runtime::shutdown(&engine, None, Duration::from_secs(3));
        assert_eq!(crate::ini::read_existing(&path).unwrap(), AFTER);
    }

    #[test]
    fn held_edits_back_off_report_once_and_stay_pending() {
        let root = TestDir::new("host-autosave-held");
        let (config, server) = fixture(root.as_path());
        let engine = Engine::new(config, false);
        let start = Instant::now();
        stage(&engine, &server, start, AFTER);
        let mut calls = 0;
        let tick = |now, calls: &mut usize| {
            engine.tick_edits(now, |_, _, _| {
                *calls += 1;
                Written {
                    stamps: [None; 2],
                    revisions: Revisions::default(),
                    wrote: [false; 2],
                    skipped: Vec::new(),
                    held: vec![FILE],
                    error: None,
                }
            });
        };
        let mut due = start + SAVE_DELAY;
        tick(due, &mut calls);
        assert_eq!(calls, 1);
        for attempt in 0..5 {
            assert_eq!(lock(&engine.toasts).len(), 0);
            due += Duration::from_millis(500 << attempt);
            tick(due - Duration::from_millis(1), &mut calls);
            assert_eq!(calls, attempt + 1);
            tick(due, &mut calls);
            assert_eq!(calls, attempt + 2);
        }
        assert_eq!(lock(&engine.toasts).len(), 1);
        tick(due + Duration::from_secs(60), &mut calls);
        assert_eq!(calls, 6);
        assert_eq!(lock(&engine.toasts).len(), 1);
        assert!(engine.ini_pending(&server.endpoint, FILE));
    }

    #[test]
    fn restaging_during_debounce_writes_the_latest_text_once() {
        let root = TestDir::new("host-autosave-restage");
        let (config, server) = fixture(root.as_path());
        let engine = Engine::new(config, false);
        let start = Instant::now();
        let restaged = start + Duration::from_millis(200);
        stage(&engine, &server, start, "obsolete");
        stage(&engine, &server, restaged, AFTER);
        let writes = std::cell::RefCell::new(Vec::new());
        let write = |server: &Server, texts: &[(&'static str, String)], base| {
            writes.borrow_mut().extend_from_slice(texts);
            write_files(server, texts, base)
        };
        engine.tick_edits(start + SAVE_DELAY, write);
        assert!(writes.borrow().is_empty(), "the restage moved the deadline");
        engine.tick_edits(restaged + SAVE_DELAY, write);
        engine.tick_edits(restaged + 2 * SAVE_DELAY, write);
        assert_eq!(*writes.borrow(), [(FILE, AFTER.into())]);
    }

    #[test]
    fn an_edit_staged_while_running_is_guarded_once_the_server_has_stopped() {
        let root = TestDir::new("host-autosave-stopped-since");
        let (config, server) = fixture(root.as_path());
        let engine = Engine::new(config, false);
        let path = server.ini_dir().join(FILE);
        let now = Instant::now();
        engine.live()[0].state = State::Running;
        stage(&engine, &server, now, AFTER);
        // The game stops and an operator edits the file before the write comes round.
        engine.live()[0].state = State::Stopped;
        std::fs::write(&path, "[Fixture]\r\nValue=operator\r\n").unwrap();
        engine.tick_edits(now + SAVE_DELAY, write_files);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "[Fixture]\r\nValue=operator\r\n");
        let outcome = engine.take_ini_outcome(&server.endpoint, FILE).unwrap();
        assert!(outcome.status == IniStatus::Conflict);
        // While it runs, the game's own rewrite is written over, as before.
        engine.live()[0].state = State::Running;
        stage(&engine, &server, now, AFTER);
        std::fs::write(&path, "[Fixture]\r\nValue=game\r\n").unwrap();
        engine.tick_edits(now + SAVE_DELAY, write_files);
        assert_eq!(crate::ini::read_existing(&path).unwrap(), AFTER);
    }

    #[test]
    fn an_edit_never_lands_in_a_folder_the_profile_moved_to() {
        let root = TestDir::new("host-autosave-moved");
        let (config, server) = fixture(&root.join("a"));
        let engine = Engine::new(config, false);
        let now = Instant::now();
        stage(&engine, &server, now, AFTER);
        let moved = root.join("b");
        engine.config().servers[0].folder = moved.to_string_lossy().into_owned();
        engine.tick_edits(now + SAVE_DELAY, write_files);
        assert_eq!(crate::ini::read_existing(&server.ini_dir().join(FILE)).unwrap(), BEFORE);
        assert!(!engine.config().servers[0].ini_dir().join(FILE).exists());
        assert!(engine.take_ini_outcome(&server.endpoint, FILE).unwrap().status == IniStatus::Conflict);
    }

    #[test]
    fn a_due_settings_save_is_written_before_any_settings_file() {
        let root = TestDir::new("host-autosave-config-first");
        let (config, server) = fixture(root.as_path());
        let engine = Engine::new(config, false);
        let target = root.join("config.json");
        engine.use_test_settings_target(&target);
        let now = Instant::now();
        stage(&engine, &server, now, AFTER);
        engine.touched(now);
        engine.tick_edits(now + SAVE_DELAY, |server, texts, base| {
            assert!(target.exists(), "a stalled settings file would have held up the settings");
            write_files(server, texts, base)
        });
    }

    #[cfg(windows)]
    #[test]
    fn shutdown_retries_a_held_file_while_time_is_left() {
        use std::os::windows::fs::OpenOptionsExt;
        let root = TestDir::new("host-autosave-held-shutdown");
        let (config, server) = fixture(root.as_path());
        let engine = Engine::new(config, false);
        engine.use_test_settings_target(&root.join("config.json"));
        let path = server.ini_dir().join(FILE);
        stage(&engine, &server, Instant::now(), AFTER);
        let handle = std::fs::OpenOptions::new().read(true).share_mode(0).open(&path).unwrap();
        let release = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(600));
            drop(handle);
        });
        crate::host_runtime::shutdown(&engine, None, Duration::from_secs(5));
        release.join().unwrap();
        assert_eq!(crate::ini::read_existing(&path).unwrap(), AFTER);
    }

    #[test]
    fn queued_edits_follow_the_endpoint_and_drop_a_removed_profile() {
        let root = TestDir::new("host-autosave-endpoint");
        let (mut config, removed) = fixture(&root.join("removed"));
        config.servers[1].folder = root.join("remaining").to_string_lossy().into_owned();
        let remaining = config.servers[1].clone();
        let engine = Engine::new(config, false);
        let now = Instant::now();
        stage(&engine, &removed, now, AFTER);
        stage(&engine, &remaining, now, AFTER);
        engine.remove_server(0).unwrap();
        engine.tick_edits(now + SAVE_DELAY, write_files);
        assert_eq!(crate::ini::read_existing(&removed.ini_dir().join(FILE)).unwrap(), BEFORE);
        assert_eq!(crate::ini::read_existing(&remaining.ini_dir().join(FILE)).unwrap(), AFTER);
        assert!(!engine.ini_pending(&removed.endpoint, FILE));
    }
}
