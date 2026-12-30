//! Shared reads and guarded writes of the game's settings files.
use crate::config::Server;
use crate::engine::Engine;
use crate::host::sha256_hex;
use crate::{ini, launch};
use std::cell::Cell;
use std::path::Path;
use std::sync::Arc;
use std::{fs, io};

const PASSWORD_KEYS: [&str; 3] = ["ServerAdminPassword", "ServerPassword", "SpectatorPassword"];
/// The largest settings file an upload may be or a tool may read.
pub(crate) const MAX_INI_BYTES: u64 = 1 << 20;
pub(crate) const RUNNING_LOCK: &str = "Settings are locked while the server is running. Stop it first or send force: true.";
pub(crate) const PENDING_ELSEWHERE: &str = "Another server that uses this settings file has changes waiting for its next start, which would undo this edit. Start or stop that server first, or edit the file in the app.";
pub(crate) const PENDING_MEANWHILE: &str = "The app queued this settings file for the server's next start while the edit was made, which would undo it. Read the settings again and retry.";
/// Why an edit was refused when the settings files, or what waits for them, changed while its safety copy was made.
pub(crate) const FILE_CHANGED: &str = "the settings files changed while their old copy was being kept. Try again.";
/// Why a tool's value holding the placeholder its reads show for a secret (`ipc::Redactor`) is refused.
pub(crate) const REDACTED_VALUE: &str = "This line has hidden text; edit it in the app.";
/// Refuses a tool's edit of a password, a login in a link or the admin list.
pub(crate) const CREDENTIAL_SETTING: &str = "This setting contains credentials or controls administrator access.";
pub(crate) const DUPLICATE_KEY: &str = "so tools can't tell which one to change. Edit it in the app.";

/// Refuses an upload that can't be the file it is meant to replace, so a wrong attachment (a log, an empty
/// file, the other ini) never reaches the live settings. Every settings file has a `[Section]` line, and
/// GameUserSettings.ini always has `[ServerSettings]`, which Game.ini never does.
pub(crate) fn check_ini(file: &str, text: &str) -> Result<(), String> {
    let sections: Vec<String> = ini::rows(text)
        .map(|line| line.trim_end_matches(['\r', '\n']).trim())
        .filter(|l| l.starts_with('[') && l.ends_with(']'))
        .map(|l| l[1..l.len() - 1].trim().to_ascii_lowercase())
        .collect();
    let has = |name: &str| sections.iter().any(|s| s == name);
    let why = if text.contains('\0') {
        "it isn't a text file"
    } else if sections.is_empty() {
        "it has no [Section] line, so it isn't an ini file"
    } else if file == "GameUserSettings.ini" && !has("serversettings") {
        "it has no [ServerSettings] section, so it isn't a GameUserSettings.ini (is it the Game.ini?)"
    } else if file == "Game.ini" && has("serversettings") {
        "it has a [ServerSettings] section, so it looks like a GameUserSettings.ini"
    } else {
        return Ok(());
    };
    Err(format!("{file} was not replaced: {why}"))
}

/// The settings folder, only for a server with a real install folder; a blank one would join onto the manager's own working directory.
fn install_ini_dir(server: &Server) -> Result<std::path::PathBuf, String> {
    if server.folder.trim().is_empty() || !std::path::Path::new(&server.folder).is_absolute() {
        return Err("This server has no install folder set yet".into());
    }
    Ok(server.ini_dir())
}

/// As `store_ini`, only while `commit` still agrees, asked once this upload's turn has come and
/// right before anything is written: the bot may have been switched off while it waited. Without `private`,
/// refused when it would change what `same_protected` compares.
pub(crate) fn store_ini_if(
    engine: &Arc<Engine>,
    chosen: &Server,
    file: &str,
    text: &str,
    private: bool,
    commit: impl Fn() -> Result<(), String>,
) -> Result<String, String> {
    store_ini_with(engine, chosen, file, text, private, commit, &|| {})
}

/// As `store_ini_if`, calling `copied` once the safety copy is made.
pub(crate) fn store_ini_with(
    engine: &Arc<Engine>,
    chosen: &Server,
    file: &str,
    text: &str,
    private: bool,
    commit: impl Fn() -> Result<(), String>,
    copied: &dyn Fn(),
) -> Result<String, String> {
    check_ini(file, text)?;
    commit()?;
    // The download takes a while, and removing an earlier server meanwhile would shift the
    // list, so the server is found again by its own identity rather than by position.
    let find = || {
        let config = engine.config();
        let at = config
            .servers
            .iter()
            .position(|s| same_identity(s, chosen))
            .ok_or("That server is gone")?;
        Ok::<_, String>((at, config.servers[at].endpoint.clone()))
    };
    after_safety_copy(engine, find()?.0, file, copied, |kept, wrote| {
        commit()?;
        let (index, endpoint) = find()?;
        // Held, with the other servers on its install, for the whole write and queue, so a restore, update
        // or move can't run underneath it. Refused while one of those is under way.
        let (held, running) = engine.hold_for_settings(index, &endpoint)?;
        let mut note = String::new();
        let stored = write_held_ini(
            engine,
            index,
            file,
            running,
            None,
            false,
            &commit,
            kept,
            wrote,
            &|| {},
            |old, written| {
                let readable = old.is_ok();
                // An unreadable file was never sent as a download, so an upload is its replacement.
                let old = old.unwrap_or_else(|_| crate::ini::decode(written));
                let next = keep_passwords(text, &old).map_err(|why| format!("{file} was not replaced: {why}"))?;
                if !private {
                    if !same_protected(&old, &next) {
                        return Err(format!("{file} was not replaced. The upload changes a password, a private link or the admin list, and only a Discord administrator can do that here. Download the file again, leave those lines as they are and try once more."));
                    }
                    if let Some((line, why)) = unclear_line(&old, &next) {
                        return Err(format!("{file} was not replaced. Line {line} of the upload {why}, and only a Discord administrator can add that here. Take that line out and try once more, or ask an administrator to upload the file."));
                    }
                }
                if let Some(server) = engine.server(index).filter(|server| waiting_for(server, file)) {
                    let repeatable = engine.config().repeatable_settings.clone();
                    note = replaced_note(&server, file, readable.then_some(old.as_str()), written, &next, &repeatable);
                }
                Ok(next)
            },
        );
        engine.release_settings(&held);
        if !note.is_empty() && !kept.files.is_empty() {
            note.push_str(" The settings backup made just before this upload keeps what was replaced.");
        }
        stored.map(|done| done + &note)
    })
}

/// What an upload's reply adds about the changes that waited for `file` and that it replaced, or nothing. `waiting` is
/// the file as the next start would have found it, None when that couldn't be read, and `next` the upload. It never
/// holds a value, nor the name of a setting that could be private.
fn replaced_note(server: &Server, file: &str, waiting: Option<&str>, disk: &[u8], next: &str, repeatable: &[String]) -> String {
    use crate::ini::Assignments;
    use std::collections::{BTreeMap, BTreeSet};
    const NAMED: usize = 5;
    type Setting = (String, String);
    /// What the game takes from a setting's lines: the last one, or all of a list, where these two marks only add.
    fn used<'a>(all: &BTreeMap<Setting, Assignments<'a>>, setting: &Setting, list: bool) -> Vec<(&'a str, &'a str)> {
        let values = all.get(setting).map_or(&[][..], |held| &held.values);
        let from = if list { 0 } else { values.len().saturating_sub(1) };
        values[from..]
            .iter()
            .map(|(mark, value, _)| (mark.trim_matches(['+', '.']), *value))
            .collect()
    }
    let Some(waiting) = waiting else {
        return " Changes that were waiting for the next start were replaced too. They could not be read, so they are not named.".into();
    };
    let disk = crate::ini::decode(disk);
    let [disk, waiting, next] = [disk.as_str(), waiting, next].map(|text| crate::ini::assignments(text, repeatable));
    let singles: BTreeMap<Setting, &str> = server
        .pending_ini
        .iter()
        .filter(|row| row[0] == file)
        .map(|[_, section, key, value]| {
            let key = key.trim().trim_start_matches(['+', '-', '.', '!']);
            ((section.trim().to_ascii_lowercase(), key.to_ascii_lowercase()), value.trim())
        })
        .collect();
    let (mut names, mut unnamed) = (Vec::new(), 0);
    // Whether the waiting file, apart from the single changes, is on disk already, and differs from the upload.
    let (mut on_disk, mut differs) = (true, false);
    let settings: BTreeSet<_> = disk.keys().chain(waiting.keys()).chain(next.keys()).collect();
    for setting in settings {
        let (section, key) = setting;
        // A start never uses these.
        if crate::config::ManagedPassword::for_ini(file, section, key).is_some() {
            continue;
        }
        let held: Vec<_> = [&waiting, &disk, &next].into_iter().filter_map(|all| all.get(setting)).collect();
        let list = held.iter().any(|held| held.repeated);
        let [before, after, now] = [&disk, &waiting, &next].map(|all| used(all, setting, list));
        let single = singles.get(setting);
        if single.is_none() {
            on_disk &= before == after;
            differs |= after != now;
        }
        let replaced = if list {
            // An entry that waited to be added is gone, or one that waited to be taken out is back.
            let added = |entry: &(&str, &str)| !before.contains(entry) || single == Some(&entry.1);
            after.iter().any(|entry| added(entry) && !now.contains(entry))
                || before.iter().any(|entry| !after.contains(entry) && now.contains(entry))
        } else {
            (single.is_some() || before != after) && after != now
        };
        if !replaced {
            continue;
        }
        let mut lines = held.iter().flat_map(|held| &held.values);
        // As the file writes it, for a name the catalogue doesn't know.
        let key = lines
            .clone()
            .next()
            .and_then(|(_, _, line)| line.split_once('='))
            .map_or("", |(key, _)| key.trim().trim_start_matches(['+', '-', '.', '!']));
        let plain = (1..=60).contains(&key.len()) && key.chars().all(|c| c.is_ascii_alphanumeric() || "_-.[]".contains(c));
        // By the name alone too, as a switch under a private name is no secret itself.
        let private = is_secret(key, "") || lines.any(|(_, value, _)| is_secret(key, value));
        if let Some(known) = crate::catalog::find(file, section, key) {
            names.push(known.label.clone());
        } else if plain && !private {
            names.push(key.to_owned());
        } else {
            unnamed += 1;
        }
    }
    // Saved while the game ran, it is on disk as well as waiting, so which lines were new can't be told.
    let earlier = on_disk && differs && server.pending_files.iter().any(|[name, _]| name == file);
    let earlier = |also: &str| {
        if earlier {
            format!(" {also} replaced an earlier version of the file that was waiting for the next start.")
        } else {
            String::new()
        }
    };
    let total = names.len() + unnamed;
    if total == 0 {
        return earlier("This upload also");
    }
    let more = names.len() > NAMED;
    names.truncate(NAMED);
    if more {
        names.push(format!("{} more", total - NAMED));
    } else if unnamed > 0 {
        names.push(format!(
            "{unnamed} private or unknown setting{}",
            if unnamed == 1 { "" } else { "s" }
        ));
    }
    let last = names.pop().unwrap_or_default();
    let list = if names.is_empty() {
        last
    } else {
        format!("{} and {last}", names.join(", "))
    };
    let changes = if total == 1 {
        "1 change that was".to_owned()
    } else {
        format!("{total} changes that were")
    };
    format!(
        " This upload also replaced {changes} waiting for the next start: {list}.{}",
        earlier("It also")
    )
}

/// The settings files and what waits for them, as an edit's safety copy keeps them.
#[derive(PartialEq)]
struct Kept {
    dir: std::path::PathBuf,
    folder: std::path::PathBuf,
    files: Vec<(&'static str, Vec<u8>)>,
    queued: crate::config::QueuedEdits,
}

impl Kept {
    fn of(engine: &Engine, index: usize, file: &str) -> Result<Self, String> {
        let current = engine.server(index).ok_or("That server is gone")?;
        let dir = install_ini_dir(&current)?;
        let mut files = Vec::new();
        for name in ["GameUserSettings.ini", "Game.ini"] {
            let path = dir.join(name);
            if path.is_file() {
                files.push((name, ini::read_local(&path).map_err(|e| not_kept(file, e))?));
            }
        }
        let folder = current.backups_dir().join(crate::backup::SETTINGS_FOLDER);
        Ok(Self {
            dir,
            folder,
            files,
            queued: engine.ini_queues(&[index], &[file]),
        })
    }
}

fn not_kept(file: &str, e: std::io::Error) -> String {
    format!("{file} was not replaced: its old copy couldn't be kept in the settings backups ({e})")
}

/// Runs `write` in the settings files' turn once the files are kept, as a reset does: zipped into the settings
/// backups, with what waits for the next start in a note beside them, and nothing changes if that can't be done. A
/// server with neither file has nothing to zip. These copies have their own name, so a few uploads never push out a
/// scheduled one. The backups can be on a slow share and the window waits for the turn, so the copy is made before
/// it, and `write` refuses when the files or what waits for them changed since. It sets `wrote` before it writes;
/// a copy whose edit wrote nothing is deleted, so refusals never push out the copies kept.
fn after_safety_copy(
    engine: &Arc<Engine>,
    index: usize,
    file: &str,
    copied: &dyn Fn(),
    write: impl FnOnce(&Kept, &Cell<bool>) -> Result<String, String>,
) -> Result<String, String> {
    let kept = Kept::of(engine, index, file)?;
    // Never in a folder another server keeps its backups in too, as its copies can't be told apart.
    let prune = engine
        .server(index)
        .is_some_and(|server| engine.settings_keep(index, &server) != usize::MAX);
    let safety = if kept.files.is_empty() {
        None
    } else {
        crate::backup::create_upload_copy(&kept.files, &kept.dir, &kept.folder).map_err(|e| not_kept(file, e))?
    };
    copied();
    let wrote = Cell::new(false);
    let stored = engine
        .keep_queues(&kept.queued, safety.as_deref())
        .map_err(|e| not_kept(file, e))
        .and_then(|()| {
            // Two edits must not write one order to disk and queue the other.
            let _turn = crate::engine::lock(&engine.ini_turn);
            write(&kept, &wrote)
        });
    if let (Some(zip), true) = (&safety, stored.is_err() && !wrote.get()) {
        let _ = crate::backup::delete_backup_file(&kept.folder, zip);
    } else if prune {
        crate::backup::prune_upload_copies(&kept.folder, safety.as_deref());
    }
    stored
}

pub(crate) fn ini_filename(file: &str) -> Option<&'static str> {
    match file {
        "game" => Some("Game.ini"),
        "gus" => Some("GameUserSettings.ini"),
        _ => None,
    }
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SettingEdit {
    file: String,
    section: String,
    key: String,
    value: String,
    #[serde(default)]
    force: bool,
}

impl SettingEdit {
    pub(crate) fn file(&self) -> Result<&'static str, &'static str> {
        let file = ini_filename(&self.file).ok_or("Choose game or gus for file.")?;
        if self.section.is_empty()
            || self.section != self.section.trim()
            || self.section.contains(['[', ']'])
            || self.section.chars().any(char::is_control)
            || self.key.is_empty()
            || !self.key.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_')
            || self.value.chars().any(char::is_control)
            || (file == "Game.ini" && self.section.eq_ignore_ascii_case("ServerSettings"))
        {
            return Err("Send one INI section, key and single-line value for the selected file.");
        }
        if is_secret(&self.key, &self.value) || is_secret(&self.key, "") {
            return Err(CREDENTIAL_SETTING);
        }
        Ok(file)
    }
}

pub(crate) fn edit_setting(
    engine: &Arc<Engine>,
    index: usize,
    chosen: &Server,
    file: &str,
    edit: &SettingEdit,
    pipe: bool,
) -> Result<String, String> {
    if edit.value.contains("[hidden]") {
        return Err(REDACTED_VALUE.into());
    }
    edit_setting_with(engine, index, chosen, file, edit, pipe, &|| {}, &|| {})
}

/// As `edit_setting`, calling `copied` once the safety copy is made, and `written` once the file is on disk and
/// before its queue change is committed.
#[allow(clippy::too_many_arguments)]
pub(crate) fn edit_setting_with(
    engine: &Arc<Engine>,
    index: usize,
    chosen: &Server,
    file: &str,
    edit: &SettingEdit,
    pipe: bool,
    copied: &dyn Fn(),
    written: &dyn Fn(),
) -> Result<String, String> {
    edit_file_with(
        engine,
        index,
        chosen,
        file,
        edit.force,
        if pipe { EditSource::Pipe } else { EditSource::Direct },
        copied,
        written,
        |old, _| {
            let old = old.map_err(|error| format!("Could not read {file}: {error}"))?;
            let next = apply_key(old, file, &edit.section, &edit.key, Some(&edit.value))?;
            check_ini(file, &next)?;
            Ok(next)
        },
    )
}

/// Sets `key` in `section` of `text` to `value`, or removes it with `None`, as a tool's edit may: never a line
/// holding credentials, nor a key the section has more than once.
pub(crate) fn apply_key(mut text: String, file: &str, section: &str, key: &str, value: Option<&str>) -> Result<String, String> {
    let values = ini_values(&text);
    let copies: Vec<_> = values
        .iter()
        .filter(|(_, (found, name), _)| {
            found.as_ref().is_some_and(|found| found.eq_ignore_ascii_case(section)) && name.eq_ignore_ascii_case(key)
        })
        .collect();
    if copies.iter().any(|(_, (_, name), value)| is_secret(name, value)) {
        return Err("This setting contains credentials.".into());
    }
    if copies.len() > 1 {
        return Err(format!("{key} is in [{section}] {} times, {DUPLICATE_KEY}", copies.len()));
    }
    Ok(match value {
        Some(value) => {
            if file == "GameUserSettings.ini" && text.trim().is_empty() && !section.eq_ignore_ascii_case("ServerSettings") {
                text = "[ServerSettings]\r\n".into();
            }
            crate::ini::set(&text, section, key, value)
        }
        None => crate::ini::remove_key(&text, section, key).0,
    })
}

#[derive(Clone, Copy, PartialEq)]
pub(crate) enum EditSource {
    Direct,
    Pipe,
    Host,
}

/// A tool's edit of one settings file of the server at `index`, as `edit_setting_with` makes it: kept in the
/// settings backups first, then written while the server and the others on its files are held, and queued for
/// the next start of a running one. `change` gets the file's text, with what waits for it, and the bytes on
/// disk, and returns the text to write or why nothing is written.
#[allow(clippy::too_many_arguments)]
pub(crate) fn edit_file_with(
    engine: &Arc<Engine>,
    index: usize,
    chosen: &Server,
    file: &str,
    force: bool,
    source: EditSource,
    copied: &dyn Fn(),
    written: &dyn Fn(),
    change: impl FnOnce(std::io::Result<String>, &[u8]) -> Result<String, String>,
) -> Result<String, String> {
    let commit = || {
        if !engine
            .server(index)
            .is_some_and(|current| current.endpoint == chosen.endpoint && current.folder == chosen.folder)
        {
            return Err(crate::engine::LIST_MOVED.into());
        }
        if source == EditSource::Pipe {
            crate::ipc::write_access(engine, chosen, "settings")?;
        }
        Ok(())
    };
    commit()?;
    after_safety_copy(engine, index, file, copied, |kept, wrote| {
        commit()?;
        let (held, running) = engine.hold_for_setting_edit(index, &chosen.endpoint, force)?;
        // Another server on these files writes its own waiting copy at its next start, which would undo this edit.
        // Asked again as the edit commits, as the app may queue one meanwhile.
        let peers: Vec<_> = held.iter().copied().filter(|&i| i != index).collect();
        let waiting_elsewhere = engine
            .config()
            .servers
            .iter()
            .enumerate()
            .any(|(i, s)| peers.contains(&i) && waiting_for(s, file));
        let stored = if waiting_elsewhere {
            Err(PENDING_ELSEWHERE.to_string())
        } else {
            write_held_ini(
                engine,
                index,
                file,
                running,
                Some(&peers),
                source == EditSource::Host,
                &commit,
                kept,
                wrote,
                written,
                change,
            )
        };
        engine.release_settings(&held);
        stored
    })
}

/// The part of `store_ini_if` and `edit_setting` done while the server at `index` and its install are held. `tool`
/// is a tool's edit, with the other servers held for it.
#[allow(clippy::too_many_arguments)]
fn write_held_ini(
    engine: &Arc<Engine>,
    index: usize,
    file: &str,
    running: bool,
    tool: Option<&[usize]>,
    guarded_host: bool,
    commit: &impl Fn() -> Result<(), String>,
    kept: &Kept,
    wrote: &Cell<bool>,
    written_hook: &dyn Fn(),
    edit: impl FnOnce(std::io::Result<String>, &[u8]) -> Result<String, String>,
) -> Result<String, String> {
    // Read again now that it's held, as its folder can't change any more.
    let current = engine.server(index).ok_or("That server is gone")?;
    if !guarded_host && current.ini_guards.contains_key(file) {
        return Err(format!(
            "{file} has a protected edit waiting. Apply or discard it in the desktop app first."
        ));
    }
    let dir = install_ini_dir(&current)?;
    // A server that has no such file yet takes the upload as it is.
    let path = dir.join(file);
    let written = match ini::read_local(&path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
        old => old.map_err(|e| e.to_string())?,
    };
    let old = if guarded_host {
        let disk = (!written.is_empty() || path.is_file()).then_some(written.as_slice());
        match crate::ini_guard::guarded_text(&current, file, disk) {
            Ok(Some(text)) => Ok(text),
            Ok(None) => crate::launch::text_with_waiting(&current, file),
            Err(why) => Err(why),
        }
    } else {
        crate::launch::text_with_waiting(&current, file)
    };
    let text = edit(old, &written)?;
    // The reads are done; the bot may have been switched off meanwhile, so asked again right before
    // anything on disk changes.
    commit()?;
    if engine.config().no_save {
        return Err(format!(
            "{file} was not replaced. Saving settings is switched off until the settings file is recovered"
        ));
    }
    // Asked before the write as well as at the commit, so an edit the app's queue would undo never reaches the disk.
    if let Some(peers) = tool {
        engine
            .ini_edit_conflict(index, file, &current, peers)
            .map_err(|e| format!("{file} was not replaced: {e}"))?;
    }
    // The safety copy is only of the files as they are now.
    if Kept::of(engine, index, file)? != *kept {
        return Err(format!("{file} was not replaced: {FILE_CHANGED}"));
    }
    // A running game rewrites the file on exit, so the upload takes the place of whatever waited for it.
    let mut queue = crate::config::QueuedEdits::default();
    if running {
        // No guard: the edit is on disk already, so the game's rewrite would look like the newer change and win.
        queue.files.push([file.to_string(), text.clone()]);
    }
    wrote.set(true);
    crate::ini::rollback_on_error(&dir, &[file], || {
        std::fs::create_dir_all(&dir)?;
        crate::ini::write_unlocked(&path, &crate::ini::encode_like(&written, &text))?;
        written_hook();
        // Without the saved queue change, the older desktop text could come back at the next start.
        match tool {
            Some(peers) => engine.commit_ini_edit(index, file, &current, peers, queue),
            None => engine.commit_ini_queues(&[index], &[file], queue),
        }
    })
    .map_err(|e| format!("{file} was not replaced: {e}"))?;
    Ok(format!("{file} replaced. Restart the server to use it."))
}

/// Whether anything waits for `file` at the server's next start.
pub(crate) fn waiting_for(server: &Server, file: &str) -> bool {
    server
        .pending_files
        .iter()
        .map(|p| &p[0])
        .chain(server.pending_ini.iter().map(|p| &p[0]))
        .any(|name| name == file)
}

/// True when both are the same server, however the list has moved since one was copied.
pub(crate) fn same_identity(a: &Server, b: &Server) -> bool {
    if a.endpoint.is_empty() || b.endpoint.is_empty() {
        a.folder == b.folder
    } else {
        a.endpoint == b.endpoint
    }
}

pub(crate) fn read_ini(server: &Server, file: &str) -> Result<String, String> {
    read_ini_within(server, file, MAX_INI_BYTES)
}

/// Why `read_ini_within` refused a file over its limit.
pub(crate) const TOO_LARGE: &str = "The settings file is too large.";

/// As `read_ini`, refused with `TOO_LARGE` when the text it starts from, waiting or on disk, is over `most` bytes.
pub(crate) fn read_ini_within(server: &Server, file: &str, most: u64) -> Result<String, String> {
    install_ini_dir(server)?;
    crate::launch::text_with_waiting_within(server, file, most)
        .map(|text| without_passwords(&text))
        .map_err(|error| {
            if error.kind() == std::io::ErrorKind::FileTooLarge {
                TOO_LARGE.into()
            } else {
                format!("Could not read {file}: {error}")
            }
        })
}

/// A role allowed to read settings shouldn't get the server's passwords along with them.
/// Every line is checked, because a file can repeat a key or a section. Nothing else changes, line ends included.
pub(crate) fn without_passwords(text: &str) -> String {
    let lines = crate::ini::rows(text).map(|line| match line.split_once('=') {
        Some((key, value)) if !line.trim_start().starts_with('[') && is_secret(key, value) => format!("{key}={}", line_end(value)),
        _ => line.to_string(),
    });
    lines.collect()
}

fn line_end(line: &str) -> &str {
    &line[line.trim_end_matches(['\r', '\n']).len()..]
}

/// The server's passwords, and what mod sections hold that a role allowed to read settings shouldn't get
/// either: tokens, API keys and webhook links. Judged by the setting's name, as plain values such as creature
/// names (Monkey, TekKey) look like secrets, and by what can only be one in a value. A switch under such a name
/// (bPassiveDefenses) is none. Hiding too much does no harm, as an upload gets it back.
pub(crate) fn is_secret(key: &str, value: &str) -> bool {
    // Unreal settings can carry a list mark before the name (`+Key=`).
    let key = key
        .trim_start_matches([';', '#', ' ', '\t', '\u{feff}', '+', '-', '.', '!', '*', '@', '^'])
        .trim()
        .to_lowercase();
    let value = value.trim().to_lowercase();
    let switch = matches!(value.as_str(), "true" | "false");
    // A list of the game's own names classes ("PrimalItemResource_Token_C"), and only those are left out.
    let class = |at: usize, part: &str| at % 2 == 1 && part.ends_with("_c") && part.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
    let parts = value
        .split('"')
        .enumerate()
        .filter(|(at, part)| !(value.starts_with('(') && class(*at, part)));
    // Without the quotes and spaces that can stand between a name and its value.
    let bare: String = parts
        .map(|(_, part)| part)
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .filter(|c| !c.is_whitespace() && !"'\\".contains(*c))
        .collect();
    let inside = [
        "webhook",
        "hooks.slack.com",
        "key=",
        "key:",
        "pass=",
        "pass:",
        "sig=",
        "signature=",
        "token",
        "pwd",
        "passw",
        "secret",
        "apikey",
        "api_key",
        "bearer",
        "authorization",
    ]
    .iter()
    .any(|word| bare.contains(word));
    let login_in_link = value.split_once("://").is_some_and(|(_, rest)| rest.contains('@'));
    PASSWORD_KEYS.iter().any(|name| key.eq_ignore_ascii_case(name))
        // Even an opaque path can grant access to the list of administrator IDs.
        || key == "adminlisturl"
        || inside
        || login_in_link
        || (crate::ini::hidden_setting(&key, "") && !switch)
}

pub(crate) type IniValue<'a> = (usize, (Option<String>, String), &'a str);

/// Every `key=value` line of an ini: its number, its section and key in lower case, and its value as written.
pub(crate) fn ini_values(text: &str) -> Vec<IniValue<'_>> {
    let mut section = None;
    // Use the same offsets as keep_passwords, including mixed CR, LF and CRLF endings.
    crate::ini::rows(text)
        .map(|line| line.trim_end_matches(['\r', '\n']))
        .enumerate()
        .filter_map(|(at, line)| {
            if line.trim_start().starts_with('[') {
                section = Some(line.trim().trim_matches(|c| c == '[' || c == ']').to_lowercase());
                return None;
            }
            let (key, value) = line.split_once('=')?;
            Some((at, (section.clone(), key.trim().to_lowercase()), value))
        })
        .collect()
}

/// Whether both texts hold the same protected settings: the ones `is_secret` names, with the same values in the
/// same sections and order. Whoever may edit other settings but not these is refused when they differ.
pub(crate) fn same_protected(old: &str, new: &str) -> bool {
    fn protected(text: &str) -> impl Iterator<Item = (usize, (Option<String>, String), &str)> {
        let mut counts = std::collections::BTreeMap::new();
        ini_values(text).into_iter().filter_map(move |(_, setting, value)| {
            let occurrence = counts.entry(setting.clone()).or_insert(0);
            *occurrence += 1;
            is_secret(&setting.1, value).then_some((*occurrence, setting, value))
        })
    }
    // A backslash at the end of a line can carry it on to the next, which would hide a name split over two.
    let joined = |text: &str| text.replace("\\\r\n", "").replace("\\\n", "").replace("\\\r", "");
    let (old_joined, new_joined) = (joined(old), joined(new));
    let same = protected(old).eq(protected(new)) && protected(&old_joined).eq(protected(&new_joined));
    same
}

/// The first line `new` adds to `old`, by number, that the game may read as something else than the Hub does, which
/// could change a protected setting past `same_protected`, and what is wrong with it. Lines the file already has are
/// left alone wherever they are.
pub(crate) fn unclear_line(old: &str, new: &str) -> Option<(usize, &'static str)> {
    let lines = |text| crate::ini::rows(text).map(|line: &str| line.trim_end_matches(['\r', '\n']));
    let mut had = std::collections::BTreeMap::new();
    for line in lines(old) {
        *had.entry(line).or_insert(0usize) += 1;
    }
    // Unreal can end a line at `|`. Server names often hold one, so only what it would change counts.
    let split = |text: &str| text.replace('|', "\n");
    let hides = !same_protected(&split(old), &split(new));
    lines(new).zip(1..).find_map(|(line, number)| {
        if let Some(left) = had.get_mut(line).filter(|left| **left > 0) {
            *left -= 1;
            return None;
        }
        let section = line.strip_prefix('[').and_then(|line| line.strip_suffix(']'));
        let why = if line.trim_start().starts_with('[') && section.is_none_or(|name| name.is_empty() || name.contains(['[', ']'])) {
            "looks like a section but isn't written as [Name]"
        } else if line.contains(['{', '}']) {
            "holds { or }, which can join lines together"
        } else if line.to_lowercase().contains("adminlisturl") {
            "names the admin list"
        } else if hides && line.contains('|') {
            "holds | and could change a password, a private link or the admin list"
        } else {
            return None;
        };
        Some((number, why))
    })
}

/// A download has its secrets blanked, so a blank one in an upload means "unchanged", not "remove". A setting
/// can repeat, so each blank gets back the value the download hid at that place. When that place can't be told
/// for sure, as when one of several is gone or a shown one is blank, the upload is refused.
pub(crate) fn keep_passwords(new: &str, old: &str) -> Result<String, String> {
    let mut old_copies: std::collections::BTreeMap<_, Vec<&str>> = Default::default();
    for (_, setting, value) in ini_values(old) {
        old_copies.entry(setting).or_default().push(value);
    }
    let mut new_copies: std::collections::BTreeMap<_, Vec<(usize, &str)>> = Default::default();
    for (at, setting, value) in ini_values(new) {
        new_copies.entry(setting).or_default().push((at, value));
    }
    let blank = |value: &str| value.trim().is_empty();
    let mut restored = std::collections::BTreeMap::new();
    for (setting, now) in new_copies {
        let Some(copies) = old_copies.get(&setting) else { continue };
        let was_blank: Vec<bool> = copies.iter().map(|value| blank(value) || is_secret(&setting.1, value)).collect();
        let hidden: Vec<&str> = copies
            .iter()
            .zip(&was_blank)
            .filter(|(_, hid)| **hid)
            .map(|(value, _)| *value)
            .collect();
        let lines: Vec<usize> = now.iter().filter(|(_, value)| blank(value)).map(|(at, _)| *at).collect();
        if lines.is_empty() || hidden.iter().all(|value| blank(value)) {
            continue;
        }
        let same_places = now.iter().map(|(_, value)| blank(value)).eq(was_blank.iter().copied());
        // Shown copies are all still there, so none of them is a blank one now, and others were only added.
        let shown = || {
            copies
                .iter()
                .zip(&was_blank)
                .filter(|(_, hid)| !**hid)
                .map(|(value, _)| value.trim())
        };
        let typed = || now.iter().map(|(_, value)| value.trim());
        let only_added = shown().next().is_some()
            && lines.len() == hidden.len()
            && shown().all(|value| typed().filter(|now| *now == value).count() >= shown().filter(|old| *old == value).count());
        if same_places || only_added {
            restored.extend(lines.into_iter().zip(hidden));
        } else if lines.len() == now.len() && copies.iter().all(|value| value == &copies[0]) {
            restored.extend(lines.into_iter().map(|at| (at, copies[0])));
        } else {
            let key = crate::ini::rows(new)
                .nth(lines[0])
                .and_then(|line| line.split_once('='))
                .map_or("a setting", |(key, _)| key.trim());
            return Err(format!("the old file has {} hidden values for {key} and the upload leaves {} blank, so which to keep can't be told. Leave every one blank and the lines between them as they were, or type the ones to keep and take the blank lines out", hidden.len(), lines.len()));
        }
    }
    let lines = crate::ini::rows(new)
        .enumerate()
        .map(|(at, line)| match (restored.get(&at), line.split_once('=')) {
            (Some(value), Some((key, _))) => format!("{key}={value}{}", line_end(line)),
            _ => line.to_string(),
        });
    Ok(lines.collect())
}

pub(crate) const FILES: [&str; 2] = ["Game.ini", "GameUserSettings.ini"];

pub(crate) type Stamps = [Option<std::time::SystemTime>; 2];
/// SHA-256 of each existing file's bytes. A missing file has no hash.
pub(crate) type Revisions = [Option<String>; 2];

fn read_bytes(path: &Path) -> io::Result<Option<Vec<u8>>> {
    match ini::read_local(path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

/// What reading a server's two settings files found.
pub(crate) struct Read {
    pub(crate) encodings: [&'static str; 2],
    pub(crate) texts: Vec<(&'static str, String)>,
    pub(crate) error: Option<String>,
    pub(crate) stamps: Stamps,
    pub(crate) revisions: Revisions,
}

/// Reads both files, which can be slow on a network drive or while a scanner has them open.
pub(crate) fn read_files(server: &Server) -> Read {
    let dir = server.ini_dir();
    let mut error = None;
    let mut revisions = Revisions::default();
    let mut encodings = ["New · UTF-8"; 2];
    let texts = FILES
        .iter()
        .map(|file| {
            let text = match read_bytes(&dir.join(file)) {
                Ok(Some(bytes)) => {
                    revisions[slot(file)] = Some(sha256_hex(&bytes));
                    encodings[slot(file)] = ini::encoding(&bytes);
                    match ini::decode_checked(&bytes) {
                        Ok(text) if !text.contains('\0') => text,
                        _ => {
                            // Named, never read as such: only a reviewed conversion decodes it.
                            if ini::is_legacy(&bytes) {
                                encodings[slot(file)] = ini::LEGACY;
                            }
                            error = Some(format!(
                                "{file} contains invalid text or unsupported encoding. Saving is off to prevent data loss."
                            ));
                            String::new()
                        }
                    }
                }
                Ok(None) => String::new(),
                Err(e) => {
                    error = Some(format!("{file} couldn't be read, so saving is off: {e}"));
                    String::new()
                }
            };
            (*file, text)
        })
        .collect();
    Read {
        encodings,
        texts,
        error,
        stamps: launch::ini_stamps(server),
        revisions,
    }
}

/// Where a file's flags and times are kept.
pub(crate) fn slot(file: &str) -> usize {
    usize::from(file == FILES[1])
}

/// Shown in place of any sensitive row in a legacy conversion preview.
pub(crate) const LEGACY_REDACTED: &str = "Sensitive line hidden";
const LEGACY_PREVIEW_CHARS: usize = 240;

/// One legacy file as an explicit conversion would leave it, bound to the bytes that were read.
pub(crate) struct LegacyPreview {
    pub(crate) file: &'static str,
    pub(crate) revision: String,
    pub(crate) legacy: ini::Legacy,
}

fn legacy_path(server: &Server, file: &str) -> Result<std::path::PathBuf, String> {
    if server.folder.trim().is_empty() {
        return Err("Choose an install folder first".into());
    }
    let (root, path) = (Path::new(&server.folder), server.ini_dir().join(file));
    crate::paths::ensure_inside(&path, root)
        .and_then(|()| crate::paths::reject_reparse_beneath(&path, root))
        .map_err(|e| format!("{file}: {e}"))?;
    Ok(path)
}

/// Splits raw bytes into rows matching `ini::rows`: CRLF is one ending, and lone CR or LF each end a row.
fn byte_rows(mut bytes: &[u8]) -> impl Iterator<Item = &[u8]> {
    std::iter::from_fn(move || {
        if bytes.is_empty() {
            return None;
        }
        match bytes.iter().position(|&b| b == b'\r' || b == b'\n') {
            Some(at) => {
                let row = &bytes[..at];
                let step = 1 + usize::from(bytes[at] == b'\r' && bytes.get(at + 1) == Some(&b'\n'));
                bytes = &bytes[at + step..];
                Some(row)
            }
            None => {
                let row = bytes;
                bytes = &[];
                Some(row)
            }
        }
    })
}

fn is_undefined_win1252(byte: u8) -> bool {
    matches!(byte, 0x81 | 0x8d | 0x8f | 0x90 | 0x9d)
}

fn focus_char(raw_row: &[u8]) -> usize {
    raw_row
        .iter()
        .position(|&b| is_undefined_win1252(b))
        .or_else(|| raw_row.iter().position(|&b| !b.is_ascii()))
        .unwrap_or(0)
}

fn excerpt_legacy_row(content: &str, raw_row: &[u8]) -> String {
    let total = raw_row.len();
    debug_assert_eq!(content.chars().count(), total);
    if total <= LEGACY_PREVIEW_CHARS {
        return content.to_string();
    }
    let focus = focus_char(raw_row);
    let start = if focus < LEGACY_PREVIEW_CHARS - 60 {
        0
    } else {
        focus.saturating_sub(60).min(total - LEGACY_PREVIEW_CHARS)
    };
    let end = start + LEGACY_PREVIEW_CHARS;
    let has_prefix = start > 0;
    let has_suffix = end < total;
    let body_start = start + usize::from(has_prefix);
    let body_end = end - usize::from(has_suffix);
    let mut out = String::new();
    if has_prefix {
        out.push('…');
    }
    out.extend(content.chars().skip(body_start).take(body_end - body_start));
    if has_suffix {
        out.push('…');
    }
    out
}

fn legacy_sensitive_row(row: &str) -> bool {
    crate::backup::credential_line(row)
        || match row.split_once('=') {
            Some((key, value)) => is_secret(key.trim(), value.trim()),
            None => is_secret("", row),
        }
}

fn build_legacy_preview(bytes: &[u8]) -> Option<ini::Legacy> {
    if !ini::is_legacy(bytes) {
        return None;
    }
    let decoded = ini::decode_ansi(bytes).ok()?;
    let mut count = 0;
    let mut undefined_count = 0;
    let mut utf8_count = 0;
    let mut undefined_lines = Vec::new();
    let mut utf8_lines = Vec::new();
    let mut regular_lines = Vec::new();
    for (at, (raw_row, text_row)) in byte_rows(bytes).zip(ini::rows(&decoded)).enumerate() {
        if raw_row.is_ascii() {
            continue;
        }
        let undefined = raw_row.iter().any(|&b| is_undefined_win1252(b));
        let utf8 = std::str::from_utf8(raw_row).is_ok();
        count += 1;
        undefined_count += usize::from(undefined);
        utf8_count += usize::from(utf8);
        let bucket = if undefined {
            &mut undefined_lines
        } else if utf8 {
            &mut utf8_lines
        } else {
            &mut regular_lines
        };
        if bucket.len() < ini::LEGACY_LINES {
            let content = text_row.trim_end_matches(['\r', '\n']);
            // Redact on the full row before excerpting so a secret past the window cannot hide itself.
            let text = if legacy_sensitive_row(content) {
                LEGACY_REDACTED.to_string()
            } else {
                excerpt_legacy_row(content, raw_row)
            };
            bucket.push(ini::LegacyLine {
                line: at + 1,
                text,
                undefined,
                utf8,
            });
        }
    }
    let mut lines = undefined_lines;
    for extra in [utf8_lines, regular_lines] {
        let space = ini::LEGACY_LINES.saturating_sub(lines.len());
        if space == 0 {
            break;
        }
        lines.extend(extra.into_iter().take(space));
    }
    Some(ini::Legacy {
        text: String::new(),
        count,
        undefined: undefined_count,
        utf8: utf8_count,
        lines,
    })
}

fn legacy_pending_error(server: &Server, file: &str, own: bool, staged: bool) -> Option<String> {
    if !(waiting_for(server, file) || server.ini_guards.contains_key(file) || staged) {
        return None;
    }
    Some(if own {
        format!("{file} has pending changes waiting for this server's next start. Apply or discard them before converting.")
    } else {
        format!(
            "{file} was not converted because {} has pending changes waiting for its next start on the same settings files.",
            server.name
        )
    })
}

/// Reads `file` as Windows-1252 for review. Nothing is written.
pub(crate) fn preview_legacy(server: &Server, file: &'static str) -> Result<LegacyPreview, String> {
    let bytes = ini::read_local(&legacy_path(server, file)?).map_err(|e| format!("{file} couldn't be read: {e}"))?;
    let legacy = build_legacy_preview(&bytes).ok_or_else(|| format!("{file} doesn't need converting. Read the settings again."))?;
    Ok(LegacyPreview {
        file,
        revision: sha256_hex(&bytes),
        legacy,
    })
}

/// Guarded conversion of a previewed Windows-1252 settings file to UTF-8.
/// Holds the files turn and every server sharing this install or INI directory (refusing if any is running
/// or busy), refuses if any held server has pending changes for `file`, and keeps a private byte-exact backup.
pub(crate) fn convert_legacy_guarded(
    engine: &Engine,
    index: usize,
    endpoint: &str,
    folder: &str,
    file: &'static str,
    revision: &str,
) -> Result<std::path::PathBuf, String> {
    let _turn = engine.files_turn();
    let held = engine.hold_for_legacy_conversion(index, endpoint, folder)?;
    let (server, candidates) = {
        let config = engine.config();
        let mut candidates = Vec::with_capacity(held.len());
        for &at in &*held {
            let Some(candidate) = config.servers.get(at) else {
                return Err(crate::engine::LIST_MOVED.into());
            };
            candidates.push((at == index, candidate.clone()));
        }
        let server = config
            .servers
            .get(index)
            .filter(|now| now.endpoint == endpoint && now.folder == folder)
            .cloned()
            .ok_or_else(|| format!("{file} was not converted, as its server changed or is running. Preview it again."))?;
        (server, candidates)
    };
    for (own, candidate) in &candidates {
        let staged = engine.has_staged_ini(&candidate.endpoint, file);
        if let Some(error) = legacy_pending_error(candidate, file, *own, staged) {
            return Err(error);
        }
    }
    convert_legacy(&server, file, revision)
}

/// Rewrites the previewed Windows-1252 bytes as UTF-8 and returns the private byte-exact backup kept beside the file.
/// The caller holds the files turn and every server sharing this install or INI directory.
pub(crate) fn convert_legacy(server: &Server, file: &'static str, revision: &str) -> Result<std::path::PathBuf, String> {
    convert_legacy_with(
        server,
        file,
        revision,
        |copy, original| {
            use io::Write;
            let mut out = crate::backup::protected_file(copy)?;
            out.write_all(original)?;
            out.sync_all()
        },
        |path, new, original| {
            ini::write_unlocked_with(path, new, || {
                crate::config::atomic_write_once(path, new, true, || match ini::read_local(path) {
                    Ok(now) if now == original => Ok(()),
                    Ok(_) => Err(io::Error::other("the settings file changed before replacement")),
                    Err(error) => Err(error),
                })
            })
        },
    )
}

/// `backup` writes the copy and `publish` replaces the file with the new bytes, given the original ones to recheck.
fn convert_legacy_with(
    server: &Server,
    file: &'static str,
    revision: &str,
    backup: impl FnOnce(&Path, &[u8]) -> io::Result<()>,
    publish: impl FnOnce(&Path, &[u8], &[u8]) -> io::Result<()>,
) -> Result<std::path::PathBuf, String> {
    if let Some(error) = legacy_pending_error(server, file, true, false) {
        return Err(error);
    }
    let path = legacy_path(server, file)?;
    let original = ini::read_local(&path).map_err(|e| format!("{file} couldn't be read: {e}"))?;
    if sha256_hex(&original) != revision {
        return Err(format!(
            "{file} changed after the preview, so it was not converted. Preview it again."
        ));
    }
    let legacy = ini::legacy_preview(&original).ok_or_else(|| format!("{file} doesn't need converting. Read the settings again."))?;
    if legacy.undefined > 0 {
        return Err(format!(
            "{file} has bytes that Windows-1252 gives no character, so it was not converted."
        ));
    }
    let new = legacy.text.into_bytes();
    if new.len() as u64 > ini::MAX_LOCAL_BYTES {
        return Err(format!("{file} would exceed the size limit as UTF-8, so it was not converted."));
    }
    let copy = path.with_file_name(format!(
        "{}.windows-1252-{}.ini",
        file.trim_end_matches(".ini"),
        chrono::Local::now().format("%Y%m%d-%H%M%S")
    ));
    let kept = backup(&copy, &original).and_then(|()| match ini::read_local(&copy) {
        Ok(kept) if kept == original => Ok(()),
        Ok(_) => Err(io::Error::other("the backup does not match the file")),
        Err(error) => Err(error),
    });
    if let Err(error) = kept {
        // A name already taken is someone else's file.
        if error.kind() != io::ErrorKind::AlreadyExists {
            let _ = fs::remove_file(&copy);
        }
        return Err(format!("{file} was not converted, as its backup could not be saved: {error}"));
    }
    let published = publish(&path, &new, &original);
    let now = ini::read_local(&path).ok();
    match (published, now.as_deref()) {
        (Ok(()), Some(now)) if now == new.as_slice() => Ok(copy),
        (Err(error), Some(now)) if now == original.as_slice() => {
            let _ = fs::remove_file(&copy);
            Err(format!("{file} was not converted: {error}"))
        }
        // Only bytes this conversion wrote are put back. Anything else is another program's and stays.
        (Err(error), Some(now)) if now == new.as_slice() => {
            match ini::write_unlocked(&path, &original).and_then(|()| ini::read_local(&path)) {
                Ok(back) if back == original => {
                    let _ = fs::remove_file(&copy);
                    Err(format!("{file} was not converted and is as it was: {error}"))
                }
                _ => Err(format!(
                    "{file} could not be put back after a failed conversion: {error}. The original is kept as {}",
                    copy.display()
                )),
            }
        }
        (result, _) => Err(format!(
            "{file} could not be verified after converting{}. The original is kept as {}",
            result.err().map_or_else(String::new, |error| format!(": {error}")),
            copy.display()
        )),
    }
}

/// What a save of the edited files did.
pub(crate) struct Written {
    /// When the files last changed, afterwards.
    pub(crate) stamps: Stamps,
    /// The revision committed for each saved file, or observed for each conflict.
    pub(crate) revisions: Revisions,
    pub(crate) wrote: [bool; 2],
    /// Edited files left alone, as something outside this app changed them after they were read.
    pub(crate) skipped: Vec<&'static str>,
    /// Edited files another program held open, so they weren't written yet. Their edits stay pending for a retry.
    pub(crate) held: Vec<&'static str>,
    /// What stopped the save part way.
    pub(crate) error: Option<std::io::Error>,
}

/// Writes the edited files from the text on screen, leaving any file whose bytes changed since `base` alone.
/// Without `base`, as for a server that rewrites its own files, each is written over what it holds now.
pub(crate) fn write_files(server: &Server, texts: &[(&'static str, String)], base: Option<Revisions>) -> Written {
    let dir = server.ini_dir();
    let root = Path::new(&server.folder);
    let check = if server.folder.trim().is_empty() {
        Ok(())
    } else {
        crate::paths::ensure_inside(&dir, root).and_then(|()| crate::paths::reject_reparse_beneath(&dir, root))
    };
    let mut done = Written {
        stamps: Stamps::default(),
        revisions: Revisions::default(),
        wrote: [false; 2],
        skipped: Vec::new(),
        held: Vec::new(),
        error: check.and_then(|()| fs::create_dir_all(&dir)).err(),
    };
    for (file, text) in texts {
        let at = slot(file);
        if done.error.is_some() {
            break;
        }
        let path = dir.join(file);
        if !server.folder.trim().is_empty() {
            if let Err(error) = crate::paths::ensure_inside(&path, root).and_then(|()| crate::paths::reject_reparse_beneath(&path, root)) {
                done.error = Some(error);
                break;
            }
        }
        match write_file(&path, text, base.as_ref().map(|base| base[at].as_deref())) {
            Ok(FileWrite::Saved(revision)) => {
                done.revisions[at] = Some(revision);
                done.wrote[at] = true;
            }
            Ok(FileWrite::Changed(revision)) => {
                done.revisions[at] = revision;
                done.skipped.push(file);
            }
            Ok(FileWrite::Held) => done.held.push(file),
            Err(error) => done.error = Some(error),
        }
    }
    done.stamps = launch::ini_stamps(server);
    done
}

enum FileWrite {
    Saved(String),
    Changed(Option<String>),
    Held,
}

fn write_file(path: &Path, text: &str, base: Option<Option<&str>>) -> io::Result<FileWrite> {
    let old = match read_bytes(path) {
        Err(error) if held_open(path, &error, false) => return Ok(FileWrite::Held),
        other => other?,
    };
    let revision = old.as_deref().map(sha256_hex);
    if base.is_some_and(|base| revision.as_deref() != base) {
        return Ok(FileWrite::Changed(revision));
    }
    let bytes = ini::encode_like(old.as_deref().unwrap_or_default(), text);
    if text.contains('\0') || bytes.len() as u64 > ini::MAX_LOCAL_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "The edited settings exceed the size limit or contain a NUL character",
        ));
    }
    if old.as_deref() == Some(bytes.as_slice()) {
        return Ok(FileWrite::Saved(revision.unwrap()));
    }
    let (changed, publishing, mut held) = (std::cell::RefCell::new(None), std::cell::Cell::new(false), false);
    let decide = |latest: io::Result<Option<Vec<u8>>>, held: &mut bool| {
        let latest = match latest {
            Ok(bytes) => bytes.as_deref().map(sha256_hex),
            Err(error) => {
                *held = held_open(path, &error, false);
                return Err(error);
            }
        };
        // Unguarded, as for a running server, the game's own rewrite meanwhile is written over too.
        if base.is_some() && latest != revision {
            *changed.borrow_mut() = Some(latest);
            return Err(io::Error::other("the settings file changed before replacement"));
        }
        publishing.set(true);
        Ok(())
    };
    let result = ini::write_unlocked_with(path, &bytes, || {
        // Linux has no share modes, so a read lease proves no other program writes the file while
        // its bytes are checked and the new file is swapped in, all on descriptors.
        #[cfg(target_os = "linux")]
        if old.is_some() {
            use std::os::fd::AsFd;
            let (dir, name) = crate::linux::fs::open_parent(path)?;
            let result = crate::linux::fs::replace_unwritten(dir.as_fd(), name, &bytes, |file| {
                let read = ini::bounded_bytes(file).map(Some);
                decide(read, &mut held)
            });
            held |= result.as_ref().is_err_and(|error| error.kind() == io::ErrorKind::WouldBlock);
            return result;
        }
        let result = crate::config::atomic_write_once(path, &bytes, old.is_some(), || decide(read_bytes(path), &mut held));
        held |= publishing.get() && result.as_ref().is_err_and(|error| held_open(path, error, true));
        result
    });
    if let Some(latest) = changed.into_inner() {
        return Ok(FileWrite::Changed(latest));
    }
    match result {
        Ok(()) if read_bytes(path)?.as_deref() == Some(bytes.as_slice()) => Ok(FileWrite::Saved(sha256_hex(&bytes))),
        Ok(()) => Err(io::Error::other(
            "The saved settings could not be verified. Refresh before retrying.",
        )),
        Err(_) if held => Ok(FileWrite::Held),
        Err(error) if publishing.get() && old.is_none() && error.kind() == io::ErrorKind::AlreadyExists => {
            Ok(FileWrite::Changed(read_bytes(path)?.as_deref().map(sha256_hex)))
        }
        Err(error) => Err(error),
    }
}

#[cfg(windows)]
pub(crate) fn held_open(path: &Path, error: &io::Error, publishing: bool) -> bool {
    use std::os::windows::fs::OpenOptionsExt;
    const ACCESS_DENIED: i32 = 5;
    const SHARING_VIOLATION: i32 = 32;
    const DELETE: u32 = 0x0001_0000;

    match error.raw_os_error() {
        Some(SHARING_VIOLATION) => true,
        // MoveFileExW also reports access denied for a read-only file or an ACL refusal.
        // A DELETE open can distinguish a share mode that denied the replacement.
        Some(ACCESS_DENIED) if publishing && fs::metadata(path).is_ok_and(|m| m.is_file() && !m.permissions().readonly()) => {
            fs::OpenOptions::new()
                .access_mode(DELETE)
                .open(path)
                .is_err_and(|e| e.raw_os_error() == Some(SHARING_VIOLATION))
        }
        _ => false,
    }
}

// Spec "Open files are not protected on Linux": a reader's open file does not stop a replacement. On
// Linux the lease in `write_file` names a writer's as "file in use" instead of an OS sharing error.
#[cfg(not(windows))]
pub(crate) fn held_open(_path: &Path, _error: &io::Error, _publishing: bool) -> bool {
    false
}

/// Writes `text` in the encoding the file has now (UTF-16 or a BOM kept), as the app's other ini edits do, so
/// text in a game-saved UTF-16 file isn't turned into bytes the game may read differently.
pub(crate) fn write_like_original(path: &std::path::Path, text: &str) -> std::io::Result<()> {
    crate::paths::reject_reparse_root(path)?;
    let original = match ini::read_local(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == io::ErrorKind::NotFound => Vec::new(),
        Err(error) => return Err(error),
    };
    ini::write_unlocked(path, &ini::encode_like(&original, text))
}

/// How many of the copies `keep_outside_copy` makes are kept for one file. They hold the file's passwords as
/// plain text, so the older ones are deleted.
pub(crate) const COPIES_KEPT: usize = 5;

/// Copies the file beside itself as `name.changed-outside-<time>.ext`, so what another program wrote isn't lost to an
/// overwrite, and deletes the older copies of this kind beyond the newest `COPIES_KEPT`. None when the file isn't
/// there, as there is nothing to keep.
pub(crate) fn keep_outside_copy(path: &std::path::Path) -> std::io::Result<Option<std::path::PathBuf>> {
    if !path.exists() {
        return Ok(None);
    }
    let stem = path.file_stem().map_or_else(String::new, |s| s.to_string_lossy().into_owned());
    let ext = path.extension().map_or_else(String::new, |e| format!(".{}", e.to_string_lossy()));
    let copy = path.with_file_name(format!(
        "{stem}.changed-outside-{}{ext}",
        chrono::Local::now().format("%Y%m%d-%H%M%S")
    ));
    std::fs::copy(path, &copy)?;
    prune_outside_copies(path, &copy, COPIES_KEPT);
    // Only said to be kept if it is there.
    Ok(copy.exists().then_some(copy))
}

/// Deletes all but the newest `keep` of the copies `keep_outside_copy` made beside `path`, and no other file: the
/// name has to be exactly `stem.changed-outside-YYYYMMDD-HHMMSS.ext`.
pub(crate) fn prune_outside_copies(path: &std::path::Path, just_made: &std::path::Path, keep: usize) {
    let (Some(dir), Some(stem)) = (path.parent(), path.file_stem().map(|s| s.to_string_lossy().into_owned())) else {
        return;
    };
    let ext = path.extension().map_or_else(String::new, |e| format!(".{}", e.to_string_lossy()));
    let prefix = format!("{stem}.changed-outside-");
    let made_here = |name: &str| {
        name.strip_prefix(&prefix)
            .and_then(|rest| rest.strip_suffix(&ext))
            .is_some_and(|time| {
                time.len() == 15
                    && time
                        .bytes()
                        .enumerate()
                        .all(|(at, b)| if at == 8 { b == b'-' } else { b.is_ascii_digit() })
            })
    };
    let just_made = just_made.file_name().map(|n| n.to_string_lossy().into_owned());
    let mut copies: Vec<String> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|name| made_here(name) && Some(name) != just_made.as_ref())
        .collect();
    // The time is in the name, most significant first, so the newest sort last. The copy just made is never one of
    // them, whatever the clock says (it may have been set back), and takes one of the places.
    copies.sort();
    let older = copies.len().saturating_sub(keep.saturating_sub(1));
    for name in &copies[..older] {
        let _ = std::fs::remove_file(dir.join(name));
    }
}

/// The editor's command line, with the file in quotes so spaces in its path are safe.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn editor_arguments(template: &str, file: &std::path::Path) -> String {
    let quoted = format!("\"{}\"", file.display());
    if template.contains("{file}") {
        template.replace("\"{file}\"", "{file}").replace("{file}", &quoted)
    } else {
        format!("{template} {quoted}").trim_start().to_string()
    }
}

/// Starts the person's editor on `file`, the arguments passed as one Windows command line, as typed.
#[cfg(windows)]
pub(crate) fn open_in_editor(program: &str, template: &str, file: &std::path::Path) -> std::io::Result<std::process::Child> {
    use std::os::windows::process::CommandExt;
    std::process::Command::new(program)
        .raw_arg(editor_arguments(template, file))
        .spawn()
}

/// Refused on Linux: the editor setting is a Windows command line, and opening files belongs to the
/// client's one opener (spec "Opening and browsing", PR 6b).
#[cfg(not(windows))]
pub(crate) fn open_in_editor(_program: &str, _template: &str, _file: &std::path::Path) -> std::io::Result<std::process::Child> {
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "an external editor can only be opened on Windows for now",
    ))
}

#[cfg(test)]
mod tests {
    fn ini_server(name: &str) -> (crate::paths::OwnDir, crate::config::Server) {
        let root = crate::paths::own_dir(name);
        let server = crate::config::Server {
            folder: root.to_string_lossy().into_owned(),
            ..Default::default()
        };
        std::fs::create_dir_all(server.ini_dir()).unwrap();
        (root, server)
    }

    #[test]
    fn legacy_conversion_is_explicit_exact_and_backed_up() {
        use super::*;
        let (_root, server) = ini_server("legacy-convert");
        let path = server.ini_dir().join(FILES[1]);
        let original = b"[ServerSettings]\r\nSessionName=Caf\xe9 \x93Ark\x94\r\n; plain\r\nB=1".to_vec();
        fs::write(&path, &original).unwrap();
        let read = read_files(&server);
        assert_eq!(read.encodings[1], ini::LEGACY);
        assert!(read.error.is_some() && read.texts[1].1.is_empty(), "nothing is guessed on a read");
        let names = || {
            let mut names: Vec<_> = fs::read_dir(server.ini_dir()).unwrap().flatten().map(|e| e.file_name()).collect();
            names.sort();
            names
        };
        let before = names();
        let preview = preview_legacy(&server, FILES[1]).unwrap();
        assert_eq!((preview.legacy.count, preview.legacy.undefined, preview.legacy.utf8), (1, 0, 0));
        assert_eq!(
            (preview.legacy.lines[0].line, preview.legacy.lines[0].text.as_str()),
            (2, "SessionName=Café “Ark”")
        );
        assert_eq!(names(), before, "a cancelled preview leaves nothing");
        assert_eq!(fs::read(&path).unwrap(), original);
        let copy = convert_legacy(&server, FILES[1], &preview.revision).unwrap();
        assert_eq!(fs::read(&copy).unwrap(), original, "the backup is byte-exact");
        #[cfg(windows)]
        crate::backup::private_archive::verify(&fs::File::open(&copy).unwrap()).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(fs::metadata(&copy).unwrap().permissions().mode() & 0o777, 0o600);
        }
        assert_eq!(
            fs::read(&path).unwrap(),
            "[ServerSettings]\r\nSessionName=Café “Ark”\r\n; plain\r\nB=1".as_bytes(),
            "only the encoding changes"
        );
        let read = read_files(&server);
        assert!(read.error.is_none() && read.encodings[1] == "UTF-8");
        assert!(preview_legacy(&server, FILES[1]).is_err(), "UTF-8 is never converted");
    }

    #[test]
    fn a_failed_legacy_conversion_leaves_the_original_bytes() {
        use super::*;
        let (_root, server) = ini_server("legacy-fail");
        let path = server.ini_dir().join(FILES[0]);
        let original = b"[S]\nName=Caf\xe9\n".to_vec();
        fs::write(&path, &original).unwrap();
        let revision = sha256_hex(&original);
        let full = || io::Error::from(io::ErrorKind::StorageFull);
        let alone = || fs::read_dir(server.ini_dir()).unwrap().count() == 1 && fs::read(&path).unwrap() == original;
        // The drive fills while the backup is written.
        let error = convert_legacy_with(
            &server,
            FILES[0],
            &revision,
            |copy, bytes| {
                fs::write(copy, &bytes[..3])?;
                Err(full())
            },
            |_, _, _| panic!("nothing is replaced without a backup"),
        )
        .unwrap_err();
        assert!(error.contains("backup") && alone(), "{error}");
        // It fills before the replacement is published.
        let error = convert_legacy_with(
            &server,
            FILES[0],
            &revision,
            |copy, bytes| fs::write(copy, bytes),
            |_, _, _| Err(full()),
        )
        .unwrap_err();
        assert!(alone(), "{error}");
        // The replacement lands and the write still fails: the original is put back.
        let error = convert_legacy_with(
            &server,
            FILES[0],
            &revision,
            |copy, bytes| fs::write(copy, bytes),
            |path, new, _| {
                fs::write(path, new)?;
                Err(full())
            },
        )
        .unwrap_err();
        assert!(error.contains("as it was") && alone(), "{error}");
        // Bytes with no Windows-1252 character are shown, not converted.
        let odd = b"[S]\nName=\x81\n";
        fs::write(&path, odd).unwrap();
        let preview = preview_legacy(&server, FILES[0]).unwrap();
        assert_eq!(preview.legacy.undefined, 1);
        assert!(convert_legacy(&server, FILES[0], &preview.revision).is_err());
        assert_eq!(fs::read(&path).unwrap(), odd);
        // Another program's bytes are never rolled over, and a stale preview converts nothing.
        fs::write(&path, &original).unwrap();
        let error = convert_legacy_with(
            &server,
            FILES[0],
            &revision,
            |copy, bytes| fs::write(copy, bytes),
            |path, _, _| {
                fs::write(path, "[S]\nName=other\n")?;
                Err(full())
            },
        )
        .unwrap_err();
        assert_eq!(fs::read(&path).unwrap(), b"[S]\nName=other\n", "{error}");
        assert!(convert_legacy(&server, FILES[0], &revision)
            .unwrap_err()
            .contains("changed after the preview"));
    }

    #[test]
    fn legacy_preview_handles_cr_only_rows_and_redacts_before_truncation() {
        use super::*;
        let (_root, server) = ini_server("legacy-cr-redact");
        let path = server.ini_dir().join(FILES[1]);
        let mut raw = Vec::new();
        raw.extend_from_slice(b"[ServerSettings]\r");
        raw.extend_from_slice(b"SessionName=Caf\xe9\r");
        raw.extend_from_slice(b"ServerAdminPassword=topsecret\xe9\r");
        raw.extend_from_slice(b"MixedUtf8=Caf\xc3\xa9\r");
        raw.extend_from_slice(b"LongMod=Caf\xe9");
        raw.extend_from_slice(&[b'x'; 250]);
        raw.extend_from_slice(b"?token=late-secret\r");
        raw.extend_from_slice(b"; Caf\xe9 ");
        raw.extend_from_slice(&[b'y'; 250]);
        raw.extend_from_slice(b" https://user:pass@example.invalid");
        fs::write(&path, &raw).unwrap();

        let preview = preview_legacy(&server, FILES[1]).unwrap();
        assert!(preview.legacy.text.is_empty(), "preview does not retain raw unredacted file text");
        assert_eq!((preview.legacy.count, preview.legacy.undefined, preview.legacy.utf8), (5, 0, 1));
        assert_eq!(preview.legacy.lines.len(), 5);
        // The UTF-8 row on line 4 is detected despite CR-only separators and prioritized first.
        assert_eq!(
            (
                preview.legacy.lines[0].line,
                preview.legacy.lines[0].utf8,
                preview.legacy.lines[0].text.as_str()
            ),
            (4, true, "MixedUtf8=CafÃ©")
        );
        let by_line = |n: usize| preview.legacy.lines.iter().find(|row| row.line == n).unwrap();
        assert_eq!(by_line(2).text, "SessionName=Café");
        for sensitive_line in [3, 5, 6] {
            assert_eq!(by_line(sensitive_line).text, LEGACY_REDACTED, "line {sensitive_line}");
        }
        for row in &preview.legacy.lines {
            for leaked in ["topsecret", "late-secret", "user:pass", "xxxx", "yyyy"] {
                assert!(!row.text.contains(leaked), "leaked {leaked:?} in {:?}", row.text);
            }
        }
    }

    #[test]
    fn legacy_preview_prioritizes_uncertain_lines_and_characters() {
        use super::*;
        let (_root, server) = ini_server("legacy-priority");
        let path = server.ini_dir().join(FILES[0]);
        let mut raw = Vec::new();
        raw.extend_from_slice(b"[S]\n");
        for i in 0..205 {
            raw.extend_from_slice(format!("Plain{i:03}=Caf").as_bytes());
            raw.push(0xe9);
            raw.push(b'\n');
        }
        raw.extend_from_slice(b"LateUtf8=Caf\xc3\xa9\n");
        raw.extend_from_slice(b"LateUndefined=Caf\x81\n");
        fs::write(&path, &raw).unwrap();

        let preview = preview_legacy(&server, FILES[0]).unwrap();
        assert_eq!((preview.legacy.count, preview.legacy.undefined, preview.legacy.utf8), (207, 1, 1));
        assert_eq!(preview.legacy.lines.len(), ini::LEGACY_LINES);
        assert_eq!((preview.legacy.lines[0].line, preview.legacy.lines[0].undefined), (208, true));
        assert_eq!((preview.legacy.lines[1].line, preview.legacy.lines[1].utf8), (207, true));

        // Within a single long line, excerpting centers on uncertain/non-ASCII characters past column 240.
        let mut long = Vec::new();
        long.extend_from_slice(b"LongPlain=");
        long.extend_from_slice(&[b'a'; 260]);
        long.extend_from_slice(b"Caf\xe9End\n");
        long.extend_from_slice(b"LongUndefined=Caf\xe9");
        long.extend_from_slice(&[b'b'; 260]);
        long.extend_from_slice(b"Bad\x81End\n");
        fs::write(&path, &long).unwrap();

        let preview = preview_legacy(&server, FILES[0]).unwrap();
        assert_eq!(preview.legacy.lines.len(), 2);
        assert!(preview.legacy.lines[0].undefined && preview.legacy.lines[0].line == 2);
        assert!(preview.legacy.lines[0].text.chars().count() <= LEGACY_PREVIEW_CHARS);
        assert!(
            preview.legacy.lines[0].text.contains("Bad\u{81}End"),
            "expected undefined byte window, got {:?}",
            preview.legacy.lines[0].text
        );
        assert_eq!(preview.legacy.lines[1].line, 1);
        assert!(preview.legacy.lines[1].text.chars().count() <= LEGACY_PREVIEW_CHARS);
        assert!(
            preview.legacy.lines[1].text.contains("CaféEnd"),
            "expected non-ASCII window, got {:?}",
            preview.legacy.lines[1].text
        );
    }

    #[test]
    fn guarded_legacy_conversion_blocks_shared_install_and_pending_changes() {
        use super::*;
        use crate::config::Config;
        use crate::engine::State;

        let (root, base) = ini_server("legacy-guarded");
        let folder = root.to_string_lossy().into_owned();
        let path = base.ini_dir().join(FILES[1]);
        let original = b"[ServerSettings]\r\nSessionName=Caf\xe9\r\n".to_vec();
        fs::write(&path, &original).unwrap();
        let preview = preview_legacy(&base, FILES[1]).unwrap();

        let make_engine = |primary: Server, peer: Server| {
            Engine::new(
                Config {
                    no_save: true,
                    servers: vec![primary, peer],
                    ..Default::default()
                },
                false,
            )
        };
        let profile = |endpoint: &str, name: &str| Server {
            endpoint: endpoint.into(),
            name: name.into(),
            folder: folder.clone(),
            ..Server::default()
        };

        // Peer running on the same install blocks conversion.
        let engine = make_engine(profile("primary", "Primary"), profile("peer", "Peer"));
        engine.live()[1].state = State::Running;
        let err = convert_legacy_guarded(&engine, 0, "primary", &folder, FILES[1], &preview.revision).unwrap_err();
        assert!(err.contains("Peer"), "{err}");
        assert_eq!(fs::read(&path).unwrap(), original);
        assert_eq!(engine.state_of(0), Some(State::Stopped));

        // Peer busy with file work blocks conversion.
        engine.live()[1].state = State::Stopped;
        engine.live()[1].backing_up = true;
        let err = convert_legacy_guarded(&engine, 0, "primary", &folder, FILES[1], &preview.revision).unwrap_err();
        assert!(err.contains("Peer"), "{err}");
        assert_eq!(fs::read(&path).unwrap(), original);
        engine.live()[1].backing_up = false;

        // Pending file, pending INI, or INI guard on primary blocks conversion.
        let mut p = profile("primary", "Primary");
        p.pending_files.push([FILES[1].into(), "[ServerSettings]\n".into()]);
        let engine = make_engine(p, profile("peer", "Peer"));
        assert!(convert_legacy_guarded(&engine, 0, "primary", &folder, FILES[1], &preview.revision)
            .unwrap_err()
            .contains("pending changes"));

        let mut p = profile("primary", "Primary");
        p.pending_ini
            .push([FILES[1].into(), "ServerSettings".into(), "X".into(), "1".into()]);
        let engine = make_engine(p, profile("peer", "Peer"));
        assert!(convert_legacy_guarded(&engine, 0, "primary", &folder, FILES[1], &preview.revision)
            .unwrap_err()
            .contains("pending changes"));

        let mut p = profile("primary", "Primary");
        p.ini_guards.insert(FILES[1].into(), "guard".into());
        let engine = make_engine(p, profile("peer", "Peer"));
        assert!(convert_legacy_guarded(&engine, 0, "primary", &folder, FILES[1], &preview.revision)
            .unwrap_err()
            .contains("pending changes"));

        // Pending file or in-memory staged edit on a peer sharing the install blocks conversion.
        let mut peer = profile("peer", "Peer");
        peer.pending_files.push([FILES[1].into(), "[ServerSettings]\n".into()]);
        let engine = make_engine(profile("primary", "Primary"), peer);
        let err = convert_legacy_guarded(&engine, 0, "primary", &folder, FILES[1], &preview.revision).unwrap_err();
        assert!(err.contains("Peer") && err.contains("pending changes"), "{err}");

        let engine = make_engine(profile("primary", "Primary"), profile("peer", "Peer"));
        engine.stage_ini(
            std::time::Instant::now(),
            "peer",
            FILES[1],
            "[ServerSettings]\n".into(),
            Revisions::default(),
            false,
        );
        let err = convert_legacy_guarded(&engine, 0, "primary", &folder, FILES[1], &preview.revision).unwrap_err();
        assert!(err.contains("Peer") && err.contains("pending changes"), "{err}");

        // Wrong endpoint or folder is refused.
        assert!(convert_legacy_guarded(&engine, 0, "other", &folder, FILES[1], &preview.revision).is_err());
        assert_eq!(fs::read(&path).unwrap(), original);

        // When both servers are stopped and idle (pending edit only on the other file), conversion succeeds and releases holds.
        let mut other_pending = profile("peer", "Peer");
        other_pending.pending_files.push([FILES[0].into(), "[S]\n".into()]);
        let engine = make_engine(profile("primary", "Primary"), other_pending);
        let copy = convert_legacy_guarded(&engine, 0, "primary", &folder, FILES[1], &preview.revision).unwrap();
        assert_eq!(fs::read(&copy).unwrap(), original);
        assert_eq!(fs::read(&path).unwrap(), "[ServerSettings]\r\nSessionName=Café\r\n".as_bytes());
        assert_eq!(
            (engine.state_of(0), engine.state_of(1)),
            (Some(State::Stopped), Some(State::Stopped))
        );
    }

    #[test]
    fn same_size_external_edit_with_restored_mtime_conflicts() {
        use super::*;
        use std::fs::{self, FileTimes, OpenOptions};

        let (_root, server) = ini_server("ini-restored-mtime");
        let path = server.ini_dir().join(FILES[0]);
        fs::write(&path, "[S]\nA=1\n").unwrap();
        let read = read_files(&server);
        fs::write(&path, "[S]\nA=2\n").unwrap();
        OpenOptions::new()
            .write(true)
            .open(&path)
            .unwrap()
            .set_times(FileTimes::new().set_modified(read.stamps[0].unwrap()))
            .unwrap();
        assert_eq!(launch::ini_stamps(&server), read.stamps);
        let result = write_files(
            &server,
            &[(FILES[0], "[S]\nA=3\n".into()), (FILES[1], "[S]\nB=3\n".into())],
            Some(read.revisions),
        );
        assert_eq!(result.skipped, [FILES[0]]);
        assert_eq!(result.wrote, [false, true]);
        assert_eq!(fs::read(&path).unwrap(), b"[S]\nA=2\n");
    }

    #[test]
    fn a_running_servers_save_writes_over_the_games_own_rewrite() {
        let (_root, server) = ini_server("ini-running-rewrite");
        let path = server.ini_dir().join(FILES[0]);
        fs::write(&path, "[S]\nA=1\n").unwrap();
        let _read = read_files(&server);
        fs::write(&path, "[S]\nA=1\nB=2\n").unwrap();
        let result = write_files(&server, &[(FILES[0], "[S]\nA=3\n".into())], None);
        assert_eq!((result.wrote, result.skipped.len()), ([true, false], 0));
        assert_eq!(fs::read(&path).unwrap(), b"[S]\nA=3\n");
    }

    #[test]
    fn missing_and_empty_ini_have_distinct_revisions() {
        let (_root, server) = ini_server("ini-missing-empty");
        let game = server.ini_dir().join(FILES[0]);
        let user = server.ini_dir().join(FILES[1]);
        fs::write(&user, b"").unwrap();
        let read = read_files(&server);
        let empty = sha256_hex(b"");
        assert_eq!(read.revisions, [None, Some(empty.clone())]);
        fs::write(&game, b"").unwrap();
        fs::remove_file(&user).unwrap();

        let result = write_files(&server, &[(FILES[0], "new".into()), (FILES[1], "new".into())], Some(read.revisions));
        assert_eq!(result.skipped, FILES);
        assert_eq!(result.revisions, [Some(empty), None]);
        assert_eq!(fs::read(&game).unwrap(), b"");
        assert!(!user.exists());
    }

    #[test]
    fn unchanged_save_keeps_the_original_bytes_and_mtime() {
        use super::*;
        use std::fs::{self, FileTimes, OpenOptions};
        use std::time::{Duration, UNIX_EPOCH};

        let (_root, server) = ini_server("ini-no-op");
        let path = server.ini_dir().join(FILES[0]);
        let old = b"\xEF\xBB\xBF[S]\r\nA=1\r\n";
        fs::write(&path, old).unwrap();
        let mtime = UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        OpenOptions::new()
            .write(true)
            .open(&path)
            .unwrap()
            .set_times(FileTimes::new().set_modified(mtime))
            .unwrap();
        let read = read_files(&server);
        let same = ini::set(&read.texts[0].1, "S", "A", "1");
        let result = write_files(&server, &[(FILES[0], same)], Some(read.revisions));
        assert_eq!(result.wrote, [true, false], "{:?}", result.error);
        assert_eq!(fs::read(&path).unwrap(), old);
        assert_eq!(fs::metadata(&path).unwrap().modified().unwrap(), mtime);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_ini_can_be_replaced_while_another_process_has_it_open() {
        use super::*;
        use std::io::Read;
        use std::process::{Command, Stdio};

        let (_root, server) = ini_server("ini-linux-open");
        let path = server.ini_dir().join(FILES[0]);
        let old = b"[S]\nA=1\n";
        fs::write(&path, old).unwrap();
        let read = read_files(&server);
        let mut holder = Command::new("sh")
            .args(["-c", r#"exec 3<"$1" || exit; printf R; read -r _ || :; cat <&3"#, "hold-ini"])
            .arg(&path)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut ready = [0];
        holder.stdout.as_mut().unwrap().read_exact(&mut ready).unwrap();
        assert_eq!(ready, *b"R");

        let result = write_files(&server, &[(FILES[0], "[S]\nA=2\n".into())], Some(read.revisions));
        let previously_opened = holder.wait_with_output().unwrap();
        assert!(previously_opened.status.success());
        assert_eq!(previously_opened.stdout, old);
        assert!(result.held.is_empty());
        assert_eq!(result.wrote, [true, false], "{:?}", result.error);
        assert_eq!(fs::read(&path).unwrap(), b"[S]\nA=2\n");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_ini_a_writer_holding_the_file_keeps_the_edit_pending() {
        use super::*;
        use std::io::{BufRead, BufReader};
        use std::process::{Command, Stdio};

        let (_root, server) = ini_server("ini-linux-writer");
        let path = server.ini_dir().join(FILES[0]);
        fs::write(&path, b"[S]\nA=1\n").unwrap();
        let read = read_files(&server);
        let mut writer = Command::new("sh")
            .args(["-ec", r#"exec 3>>"$1"; printf 'ready\n'; read -r _"#, "hold-ini"])
            .arg(&path)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut line = String::new();
        BufReader::new(writer.stdout.as_mut().unwrap()).read_line(&mut line).unwrap();
        assert_eq!(line.trim_end(), "ready");

        let result = write_files(&server, &[(FILES[0], "[S]\nA=2\n".into())], Some(read.revisions.clone()));
        let _ = writer.kill();
        let _ = writer.wait();
        assert!(result.error.is_none(), "{:?}", result.error);
        assert_eq!(result.held, [FILES[0]]);
        assert_eq!(result.wrote, [false, false]);
        assert_eq!(fs::read(&path).unwrap(), b"[S]\nA=1\n");
        let names: Vec<_> = fs::read_dir(server.ini_dir()).unwrap().map(|e| e.unwrap().file_name()).collect();
        assert_eq!(names, [FILES[0]], "no staging file is left");

        // Once the writer is gone the same edit goes through.
        let result = write_files(&server, &[(FILES[0], "[S]\nA=2\n".into())], Some(read.revisions));
        assert_eq!(result.wrote, [true, false], "{:?}", result.error);
        assert_eq!(fs::read(&path).unwrap(), b"[S]\nA=2\n");
    }

    #[cfg(windows)]
    #[test]
    fn windows_ini_share_mode_error_codes() {
        use super::*;
        use std::fs::{self, OpenOptions};
        use std::os::windows::fs::OpenOptionsExt;

        let (_root, server) = ini_server("ini-share-codes");
        let path = server.ini_dir().join(FILES[0]);
        fs::write(&path, b"[S]\nA=1\n").unwrap();
        for (share, expected_read_code) in [(0, Some(32)), (3, None)] {
            let _open = OpenOptions::new().read(true).share_mode(share).open(&path).unwrap();
            let read_code = fs::read(&path).err().and_then(|e| e.raw_os_error());
            let replace = crate::config::atomic_write_once(&path, b"probe", true, || Ok(())).unwrap_err();
            assert_eq!(read_code, expected_read_code, "share_mode={share}");
            assert_eq!(replace.raw_os_error(), Some(5), "share_mode={share}");
            assert!(held_open(&path, &replace, true));
        }
        let denied = io::Error::from_raw_os_error(5);
        assert!(!held_open(&path, &denied, true));
        let original = fs::metadata(&path).unwrap().permissions();
        let mut readonly = original.clone();
        readonly.set_readonly(true);
        fs::set_permissions(&path, readonly).unwrap();
        let replace = crate::config::atomic_write_once(&path, b"probe", true, || Ok(())).unwrap_err();
        assert_eq!(replace.raw_os_error(), Some(5));
        assert!(!held_open(&path, &replace, true));
        fs::set_permissions(&path, original).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn windows_ini_share_modes_are_held_until_the_handle_closes() {
        use super::*;
        use std::fs::{self, OpenOptions};
        use std::os::windows::fs::OpenOptionsExt;

        let (_root, server) = ini_server("ini-share-modes");
        let path = server.ini_dir().join(FILES[0]);
        let old = b"[S]\nA=1\n";
        let edits = [(FILES[0], "[S]\nA=2\n".into()), (FILES[1], "[S]\nB=2\n".into())];
        for share in [0, 3] {
            fs::write(&path, old).unwrap();
            fs::write(server.ini_dir().join(FILES[1]), "[S]\nB=1\n").unwrap();
            let read = read_files(&server);
            let open = OpenOptions::new().read(true).share_mode(share).open(&path).unwrap();
            let result = write_files(&server, &edits, Some(read.revisions.clone()));
            let error_code = result.error.as_ref().and_then(std::io::Error::raw_os_error);
            drop(open);
            assert_eq!(fs::read(&path).unwrap(), old);
            assert_eq!(result.held, [FILES[0]], "result for share_mode={share}: {error_code:?}");
            assert!(result.error.is_none());
            assert_eq!(result.wrote, [false, true]);
            assert_eq!(fs::read(server.ini_dir().join(FILES[1])).unwrap(), edits[1].1.as_bytes());
            let result = write_files(&server, &edits[..1], Some(read.revisions));
            assert_eq!(result.wrote, [true, false]);
            assert_eq!(fs::read(&path).unwrap(), edits[0].1.as_bytes());
        }
    }

    use super::*;

    #[test]
    fn redaction_and_restore_agree_on_mixed_endings_and_commented_links() {
        let raw = "[ServerSettings]\rServerAdminPassword=private\r\n;AdminListURL=https://example.com/private\nPort=7777";
        let masked = without_passwords(raw);
        assert_eq!(masked, "[ServerSettings]\rServerAdminPassword=\r\n;AdminListURL=\nPort=7777");
        assert_eq!(keep_passwords(&masked, raw).unwrap(), raw);
    }

    #[test]
    fn a_download_hides_mod_secrets_and_an_upload_gets_them_back() {
        let old = "[ServerSettings]\nXPMultiplier=1\n[SomeMod]\nDiscordWebhook=https://discord.com/api/webhooks/1/abcd\nApiKey=k-123\nBotToken=t-9\nColor=red\n";
        let shown = without_passwords(old);
        for secret in ["abcd", "k-123", "t-9"] {
            assert!(!shown.contains(secret), "{secret} reached the download: {shown}");
        }
        assert!(shown.contains("XPMultiplier=1") && shown.contains("Color=red"));
        assert_eq!(
            keep_passwords(&shown.replace("XPMultiplier=1", "XPMultiplier=2"), old).unwrap(),
            old.replace("XPMultiplier=1", "XPMultiplier=2")
        );
        assert_eq!(
            keep_passwords("[SomeMod]\nApiKey=new\nColor=\n", old).unwrap(),
            "[SomeMod]\nApiKey=new\nColor=\n",
            "a typed value stays, and a blank plain one isn't filled in"
        );
    }

    #[test]
    fn a_game_list_is_shown_unless_a_value_in_it_is_named_as_a_secret() {
        for shown in [
            "(ItemClassString=\"PrimalItemResource_Token_C\",Quantity=(MaxItemQuantity=5))",
            "(Class = \"Bearer_C\")",
            "(ResourceItemTypeString=\"Password_C\",Other=\"PrimalItem_TekKey_C\")",
            "(EngramClassName=\"EngramEntry_SecretDoor_C\",EngramHidden=True)",
        ] {
            assert!(!is_secret("ConfigOverrideItemMaxQuantity", shown), "{shown}");
        }
        let hidden = [
            "(Json=\"{\\\"token\\\":\\\"t\\\"}\")",
            "('token':'t')",
            "(Header=\"Bearer t\")",
            "(TokenValue=\"t\")",
            "(Key = \"t\")",
            "(Pass = \"t\")",
            "(Json=\"{\\\"token\\\":\\\"t_C\\\"}\")",
            "(\"key\" : \"t\")",
            "(Header=\"Bearer t_C\")",
            "(Token=\"t_C\")",
            "(Class=\"Wood_C\",Token=\"t\")",
            "(Name=\"Secret_Base\",Level=3)",
            "(Url=\"x\",Token=\"t9\")",
            "(\"token\": \"t9\")",
            "(PWD:t9)",
            "(ApiKey = \"t9\")",
            "(Passwd=t9)",
            "(Key=t9)",
            "(Link=\"https://discord.com/api/webhooks/1/t\")",
            "(Db=\"mysql://u:p@h\")",
            "-passw t9",
            "run pass=t9",
            "pass:t9",
            "Bearer t9",
            "Authorization t9",
            "https://x/?a=1&sig=t9",
            "a token t9",
        ];
        let sent: Vec<_> = hidden.into_iter().filter(|value| !is_secret("Setting", value)).collect();
        assert!(sent.is_empty(), "{sent:#?}");
    }

    #[test]
    fn a_blank_is_only_filled_where_it_must_be_the_hidden_one() {
        let old = "[S]\nX=1\nLinks=plain\nLinks=https://discord.com/api/webhooks/9/w\n";
        let hidden = "https://discord.com/api/webhooks/9/w";
        let upload = |lines: &str| keep_passwords(&format!("[S]\nX=2\n{lines}"), old);
        for unclear in [
            "Links=\nLinks=typed\n",
            "Links=\n",
            "Links=\nLinks=\n",
            "Links=typed\nLinks=\nLinks=new\n",
        ] {
            assert!(
                upload(unclear).is_err(),
                "{unclear:?} may be the plain one blanked: {:?}",
                upload(unclear)
            );
        }
        for (clear, kept) in [
            ("Links=plain\nLinks=\n", format!("Links=plain\nLinks={hidden}\n")),
            ("Links=typed\nLinks=\n", format!("Links=typed\nLinks={hidden}\n")),
            (
                "Links=plain\nLinks=new\nLinks=\n",
                format!("Links=plain\nLinks=new\nLinks={hidden}\n"),
            ),
            ("Links=typed\n", "Links=typed\n".into()),
        ] {
            assert_eq!(upload(clear).unwrap(), format!("[S]\nX=2\n{kept}"), "{clear:?}");
        }
        assert!(
            keep_passwords("[S]\nToken=typed\nToken=\n", "[S]\nToken=old\n").is_err(),
            "typed over, with a blank of its own"
        );
        assert_eq!(
            keep_passwords("[S]\nToken=\nToken=\n", "[S]\nToken=old\n").unwrap(),
            "[S]\nToken=old\nToken=old\n"
        );
    }

    #[test]
    fn shared_settings_protect_private_links_and_restore_them_after_edits() {
        let old = concat!(
            "[ServerSettings]\r\n",
            " AdminListUrl =\"https://example.invalid/private/admins.txt\"\r\n",
            "XPMultiplier=1\r\n",
            "[Mod]\r\n",
            "Feed=https://example.invalid/feed?X-Amz-Signature=fixture\r\n",
            "Homepage=https://example.invalid/info\r\n",
        );
        let shown = without_passwords(old);
        assert_eq!(
            shown,
            concat!(
                "[ServerSettings]\r\n",
                " AdminListUrl =\r\n",
                "XPMultiplier=1\r\n",
                "[Mod]\r\n",
                "Feed=\r\n",
                "Homepage=https://example.invalid/info\r\n",
            )
        );
        assert_eq!(
            keep_passwords(&shown.replace("Multiplier=1", "Multiplier=2"), old).unwrap(),
            old.replace("Multiplier=1", "Multiplier=2")
        );
    }

    #[test]
    fn shared_settings_hide_the_admin_password() {
        let text = without_passwords("[ServerSettings]\nServerAdminPassword=secret\nServerAdminPassword=again\nX=1\n[Other]\nserverpassword=hunter\nSpectatorPassword=hidden\n");
        assert!(!text.contains("secret") && !text.contains("again") && !text.contains("hunter") && !text.contains("hidden"));
        assert!(text.contains("X=1"));
    }

    #[test]
    fn an_edited_download_keeps_the_servers_passwords() {
        let old = "[ServerSettings]\nServerAdminPassword=secret\nX=1\n";
        let downloaded = without_passwords(old);
        let edited = downloaded.replace("X=1", "X=2");
        assert_eq!(
            keep_passwords(&edited, old).unwrap(),
            "[ServerSettings]\nServerAdminPassword=secret\nX=2\n"
        );
        assert_eq!(
            keep_passwords("[A]\nX=2\r\n", old).unwrap(),
            "[A]\nX=2\r\n",
            "nothing blank, so the upload is kept byte for byte"
        );
        assert_eq!(
            keep_passwords("ServerAdminPassword=new\n", old).unwrap(),
            "ServerAdminPassword=new\n"
        );
        assert_eq!(
            keep_passwords("ServerPassword=\n", old).unwrap(),
            "ServerPassword=\n",
            "no old value to keep"
        );
    }

    #[test]
    fn a_blank_password_gets_back_the_value_the_game_reads() {
        let old = "[ServerSettings]\nServerAdminPassword=first\nServerAdminPassword=second\n[Other]\nServerPassword=elsewhere\n";
        let kept = keep_passwords(&without_passwords(old), old).unwrap();
        assert_eq!(
            crate::ini::get(&kept, "ServerSettings", "ServerAdminPassword").as_deref(),
            Some("second"),
            "the last copy is the one in force"
        );
        assert_eq!(crate::ini::get(&kept, "Other", "ServerPassword").as_deref(), Some("elsewhere"));
        let moved = keep_passwords("[ServerSettings]\nServerPassword=\n", old).unwrap();
        assert_eq!(
            moved, "[ServerSettings]\nServerPassword=\n",
            "another section's value isn't borrowed"
        );
    }

    #[test]
    fn a_server_is_known_by_its_endpoint_not_its_place() {
        let (a, b) = (
            Server {
                endpoint: "a".into(),
                ..Server::default()
            },
            Server {
                endpoint: "b".into(),
                ..Server::default()
            },
        );
        assert!(same_identity(&a, &a.clone()) && !same_identity(&a, &b));
        let (x, y) = (
            Server {
                folder: "X".into(),
                ..Server::default()
            },
            Server {
                folder: "Y".into(),
                ..Server::default()
            },
        );
        assert!(
            same_identity(&x, &x.clone()) && !same_identity(&x, &y),
            "without an endpoint the folder tells them apart"
        );
    }

    #[test]
    fn check_ini_handles_lone_cr_line_endings() {
        assert!(check_ini("GameUserSettings.ini", "[ServerSettings]\rDifficultyOffset=1.0").is_ok());
        assert!(check_ini("Game.ini", "[ServerSettings]\rX=1").is_err());
    }

    #[test]
    fn write_files_refuses_redirected_ini_dir_and_write_like_original_propagates_read_errors() {
        let dir = crate::paths::own_dir("settings-reparse");
        let (install, outside) = (dir.join("server"), dir.join("outside"));
        fs::create_dir_all(install.join("ShooterGame").join("Saved").join("Config")).unwrap();
        fs::create_dir_all(&outside).unwrap();
        let server = Server {
            folder: install.to_string_lossy().into_owned(),
            ..Server::default()
        };
        #[cfg(windows)]
        let linked = crate::paths::junction(&server.ini_dir(), &outside);
        #[cfg(unix)]
        let linked = std::os::unix::fs::symlink(&outside, server.ini_dir()).is_ok();
        if linked {
            let written = write_files(&server, &[("Game.ini", "[A]\nX=1\n".into())], None);
            assert!(written.error.is_some(), "write_files must refuse redirected ini_dir");
            assert!(!outside.join("Game.ini").exists());
        }
        // A directory at the target path is a non-NotFound read error; write_like_original must fail instead of falling back to empty bytes.
        let as_dir = dir.join("not-a-file.ini");
        fs::create_dir_all(&as_dir).unwrap();
        assert!(write_like_original(&as_dir, "[A]\nX=1\n").is_err());
    }
}
