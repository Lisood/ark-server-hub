//! Restores ArkASM's settings database (`Arkasm.db`, or a backup copy named `Arkasm-*.db`).
//! It holds the app-wide settings as JSON. Each server keeps its own `Settings.config` in a
//! folder under the servers folder, which is how ArkASM finds them.
use crate::config::Config;
use rusqlite::{Connection, ErrorCode, OpenFlags};
use serde_json::Value;
use std::path::{Path, PathBuf};

/// A settings file far beyond this has gone wrong.
const MAX_DATABASE: u64 = 64 * 1024 * 1024;

/// The most scheduled messages or console commands taken from a backup.
const MAX_LIST: usize = 200;

/// The longest text taken for one setting; a path or a message is far shorter.
const MAX_TEXT: usize = 1000;

/// The database layout that holds the settings. Layout 1 kept them in MasterSettings.config instead.
const SCHEMA_VERSION: i64 = 2;

/// ArkASM's own program file, to tell when it's still open.
const PROGRAM: &str = "Arkasm_Pro.exe";

/// The lock ArkASM holds while open, so a second copy only brings the first forward.
const LOCK: &str = "d1aa9f94-5d3b-4a83-b6c7-b1c860dd8a4b";

/// Whether ArkASM is open: its lock, or its program for a copy run by another Windows user.
pub fn is_open() -> bool {
    crate::process::lock_held(LOCK) || crate::process::name_running(PROGRAM)
}

/// ArkASM's "Run on startup" uses this task in the root folder to start at sign-in with the highest rights.
const TASK: &str = "Arkasm";

/// What Task Scheduler last said about that task, and whether it is being asked now.
#[derive(Default)]
struct TaskAnswer {
    known: Option<bool>,
    asked: Option<std::time::Instant>,
    asking: bool,
    /// Where it is asked, kept for as long as the app runs.
    asker: crate::background::Background,
}

impl TaskAnswer {
    fn heard(&mut self, found: bool) {
        (self.known, self.asked, self.asking) = (Some(found), Some(std::time::Instant::now()), false);
    }
}

/// How long an answer from Task Scheduler is used before it is asked again.
const TASK_FRESH: std::time::Duration = std::time::Duration::from_secs(60);

/// The longest a removal is waited for, as Task Scheduler can be slow to answer.
const TASK_WAIT: std::time::Duration = std::time::Duration::from_secs(8);

fn task_answer() -> &'static std::sync::Mutex<TaskAnswer> {
    static ANSWER: std::sync::OnceLock<std::sync::Mutex<TaskAnswer>> = std::sync::OnceLock::new();
    ANSWER.get_or_init(Default::default)
}

/// Whether ArkASM starts with Windows, so it would come back after a restart and run the servers too.
/// Asking Task Scheduler starts a program, so this returns what was last heard at once and asks again
/// in the background when that is old. None until the first answer arrives.
pub fn opens_with_windows() -> Option<bool> {
    last_heard(task_answer(), || crate::process::task_exists(TASK))
}

fn last_heard(slot: &'static std::sync::Mutex<TaskAnswer>, ask: impl FnOnce() -> bool + Send + 'static) -> Option<bool> {
    let mut answer = crate::engine::lock(slot);
    if !answer.asking && answer.asked.is_none_or(|at| at.elapsed() >= TASK_FRESH) {
        answer.asking = true;
        answer.asker.run(move |free| {
            let found = ask();
            drop(free);
            crate::engine::lock(slot).heard(found);
        });
    }
    answer.known
}

/// Removes that task, when requested during migration.
/// Gives up waiting after a few seconds, which counts as not removed.
pub fn stop_opening_with_windows() -> bool {
    let (done, wait) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        // A second click finds it gone already, which is what was asked for.
        let removed = crate::process::delete_task(TASK) || !crate::process::task_exists(TASK);
        if removed {
            crate::engine::lock(task_answer()).heard(false);
        }
        let _ = done.send(removed);
    });
    wait.recv_timeout(TASK_WAIT).unwrap_or(false)
}

/// Said when ArkASM has the file locked, so that isn't mistaken for a file that isn't ArkASM's.
const BUSY: &str = "ArkASM has that settings file open right now. Close ArkASM, or wait a moment, and try again.";

const NOT_COPIED: &str = "The settings database couldn't be copied";

struct DatabaseSnapshot(PathBuf);

impl Drop for DatabaseSnapshot {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

impl DatabaseSnapshot {
    fn copy(source: &Path) -> std::io::Result<Self> {
        let folder = std::env::temp_dir().join(format!("arkhub-import-{}", crate::config::new_id()));
        let builder = std::fs::DirBuilder::new();
        #[cfg(unix)]
        let builder = {
            use std::os::unix::fs::DirBuilderExt;
            let mut builder = builder;
            builder.mode(0o700);
            builder
        };
        builder.create(&folder)?;
        let snapshot = Self(folder);
        let mut originals = Vec::new();
        for suffix in ["", "-wal", "-shm", "-journal"] {
            let mut name = source.as_os_str().to_os_string();
            name.push(suffix);
            let path = PathBuf::from(name);
            let stamp = |meta: std::fs::Metadata| Ok::<_, std::io::Error>((meta.len(), meta.modified()?));
            let before = match std::fs::metadata(&path) {
                Ok(meta) => Some(stamp(meta)?),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound && !suffix.is_empty() => None,
                Err(error) => return Err(error),
            };
            if let Some((size, _)) = before {
                if size > MAX_DATABASE || (suffix == "-journal" && size > 0) {
                    return Err(std::io::Error::other("its SQLite journal is too large or still in use"));
                }
            }
            originals.push((path, suffix, before));
        }
        for (path, suffix, before) in &originals {
            if before.is_some() && *suffix != "-journal" {
                let source = std::fs::File::open(path)?;
                let mut dest = std::fs::File::create(snapshot.0.join(format!("Arkasm.db{suffix}")))?;
                let copied = std::io::copy(&mut std::io::Read::take(source, MAX_DATABASE + 1), &mut dest)?;
                if copied > MAX_DATABASE {
                    return Err(std::io::Error::other("the SQLite source grew past the import size limit"));
                }
            }
        }
        for (path, _, before) in originals {
            let after = match std::fs::metadata(path) {
                Ok(meta) => Some((meta.len(), meta.modified()?)),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
                Err(error) => return Err(error),
            };
            if after != before {
                return Err(std::io::Error::other("the SQLite source changed while being copied"));
            }
        }
        Ok(snapshot)
    }
}

/// ArkASM's own settings on this PC, in order of preference: `Arkasm.db`, its
/// backups newest first, then an older ArkASM's `MasterSettings.config` and its `.lastgood` copy.
/// The first one that reads is used.
pub fn on_this_pc() -> Option<PathBuf> {
    first_usable(&home()?)
}

fn first_usable(home: &Path) -> Option<PathBuf> {
    // A busy file is still ArkASM's own, so it is returned for the real reason to be shown, not skipped for an older copy.
    // So is one that changed or held a journal while being copied.
    settings_in(home)
        .into_iter()
        .find(|path| read(path).map_or_else(|e| e == BUSY || e.starts_with(NOT_COPIED), |_| true))
}

/// ArkASM and ASADedicatedManager are Windows programs, so only Windows looks for them on this machine.
/// Elsewhere their settings come from an explicit folder or file.
pub const LOOKED_FOR_HERE: bool = cfg!(windows);

/// ArkASM's settings folder, when it exists on this PC.
pub fn home() -> Option<PathBuf> {
    if !cfg!(windows) {
        return None;
    }
    Some(PathBuf::from(std::env::var_os("LOCALAPPDATA")?).join("Arkasm")).filter(|p| p.is_dir())
}

/// Where a file picker for ArkASM's settings starts: the database backups, or ArkASM's folder if absent.
pub fn picker_folder() -> Option<PathBuf> {
    let home = home()?;
    Some(Some(home.join("DatabaseBackups")).filter(|p| p.is_dir()).unwrap_or(home))
}

/// ArkASM keeps `Arkasm.db`, `DatabaseBackups` and the older `MasterSettings.config` in `%LOCALAPPDATA%\Arkasm`.
fn settings_in(home: &Path) -> Vec<PathBuf> {
    // Backups are named `Arkasm-<UTC yyyyMMdd_HHmmss_fffffff>-<guid>.db`, so the newest sorts last by name.
    let mut backups: Vec<PathBuf> = std::fs::read_dir(home.join("DatabaseBackups"))
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.file_name().is_some_and(|n| n.to_string_lossy().starts_with("Arkasm-"))
                && p.extension().is_some_and(|x| x.eq_ignore_ascii_case("db"))
        })
        .collect();
    backups.sort_by(|a, b| b.file_name().cmp(&a.file_name()));
    let legacy = home.join("MasterSettings.config");
    let last_good = home.join("MasterSettings.config.lastgood");
    std::iter::once(home.join("Arkasm.db"))
        .chain(backups)
        .chain([legacy, last_good])
        .filter(|p| p.is_file())
        .collect()
}

/// The app-wide settings in an ArkASM database, validated before import.
/// Falls back to the last copy ArkASM knew was good.
pub fn read(path: &Path) -> Result<Value, String> {
    let size = std::fs::metadata(path).map_err(|e| unreadable(&e))?.len();
    if size > MAX_DATABASE {
        return Err("That file is too large to be an ArkASM settings backup.".into());
    }
    let mut head = [0; 16];
    let opened = std::fs::File::open(path).map_err(|e| unreadable(&e))?;
    if std::io::Read::read_exact(&mut &opened, &mut head).is_err() || &head != b"SQLite format 3\0" {
        // An older ArkASM's MasterSettings.config holds the same settings as plain JSON.
        let text = std::fs::read_to_string(path).map_err(|e| {
            if e.kind() == std::io::ErrorKind::InvalidData {
                "That file isn't an ArkASM settings backup.".to_string()
            } else {
                unreadable(&e)
            }
        })?;
        return usable(&text).ok_or_else(|| "That file isn't an ArkASM settings file, or its settings are damaged.".into());
    }
    drop(opened);
    let snapshot =
        DatabaseSnapshot::copy(path).map_err(|error| format!("{NOT_COPIED}: {error}. Close ArkASM or choose a database backup."))?;
    let db = Connection::open_with_flags(
        snapshot.0.join("Arkasm.db"),
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(|e| format!("The backup can't be opened: {e}"))?;
    let not_arkasm = |e: rusqlite::Error| match e.sqlite_error_code() {
        Some(ErrorCode::DatabaseBusy | ErrorCode::DatabaseLocked) => BUSY.to_string(),
        // A journal left by a crash, or a file that can't be touched, is the file's state, not a sign it isn't ArkASM's.
        Some(
            ErrorCode::ReadOnly
            | ErrorCode::CannotOpen
            | ErrorCode::SystemIoFailure
            | ErrorCode::PermissionDenied
            | ErrorCode::DiskFull
            | ErrorCode::OutOfMemory,
        ) => {
            format!("That settings file can't be read as it is ({e}). Close ArkASM and try again, or choose a copy from its DatabaseBackups folder.")
        }
        _ => "That file isn't an ArkASM settings backup.".to_string(),
    };
    // ArkASM waits up to 5 seconds for its own writes.
    db.busy_timeout(std::time::Duration::from_secs(5)).map_err(not_arkasm)?;
    let check: String = db.query_row("PRAGMA integrity_check", [], |row| row.get(0)).map_err(not_arkasm)?;
    if !check.eq_ignore_ascii_case("ok") {
        return Err("That backup is damaged, so nothing was changed.".into());
    }
    let version: i64 = db.query_row("PRAGMA user_version", [], |row| row.get(0)).map_err(not_arkasm)?;
    if version == 1 {
        return Err(
            "That backup is from an older ArkASM that kept its settings in MasterSettings.config, so it holds none to restore.".into(),
        );
    }
    if version != SCHEMA_VERSION {
        return Err("That file isn't an ArkASM settings backup this app knows.".into());
    }
    let (created, initialized): (Option<String>, Option<i64>) = db
        .query_row(
            "SELECT CreatedUtc, MasterSettingsInitialized FROM DatabaseMetadata WHERE Id = 1",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .map_err(not_arkasm)?;
    if created.is_none_or(|c| c.trim().is_empty()) || !initialized.is_some_and(|i| (0..=1).contains(&i)) {
        return Err("That backup's own records are damaged, so nothing was changed.".into());
    }
    let (json, last_good): (Option<String>, Option<String>) = db
        .query_row("SELECT Json, LastGoodJson FROM ApplicationSettings WHERE Id = 1", [], |row| {
            Ok((row.get(0)?, row.get(1)?))
        })
        // A fresh ArkASM creates the file before it saves any settings, so no row is not a sign of a different program's file.
        .map_err(|e| {
            if matches!(e, rusqlite::Error::QueryReturnedNoRows) {
                "ArkASM hasn't saved any settings in that file yet, so there is nothing to restore.".to_string()
            } else {
                not_arkasm(e)
            }
        })?;
    [json, last_good]
        .into_iter()
        .flatten()
        .find_map(|text| usable(&text))
        .ok_or_else(|| "The settings in that backup are damaged, so nothing was changed.".into())
}

/// Why a file can't be opened. Another program holding it (sharing violation, lock violation) is ArkASM being open.
fn unreadable(error: &std::io::Error) -> String {
    if matches!(error.raw_os_error(), Some(32 | 33)) {
        BUSY.to_string()
    } else {
        format!("The backup can't be opened: {error}")
    }
}

/// Settings ArkASM itself would load: an object with at least one setting and a servers folder and
/// install folder name that aren't blank.
fn usable(text: &str) -> Option<Value> {
    let value: Value = serde_json::from_str(text.trim_start_matches('\u{feff}')).ok()?;
    let settings = value.as_object().filter(|o| !o.is_empty())?;
    let filled = |key: &str| {
        settings
            .iter()
            .any(|(k, v)| k.eq_ignore_ascii_case(key) && v.as_str().is_some_and(|s| !s.trim().is_empty()))
    };
    (filled("AllServersFolder") && filled("ServerFilesFolderName")).then_some(value)
}

/// Server folders as ArkASM finds them: each folder under the servers folder holding a
/// `Settings.config`, except the shared `Clusters` folder. Returns each install folder.
pub fn server_folders(all_servers: &Path, files_folder: &str) -> Vec<PathBuf> {
    // A backup may name a network share, which can hang when it is listed.
    if !is_local(&all_servers.to_string_lossy()) {
        return Vec::new();
    }
    let files_folder = Some(files_folder.trim())
        .filter(|name| !name.is_empty() && !name.contains(['/', '\\', ':']) && *name != "..")
        .unwrap_or("Server Files");
    let mut found: Vec<PathBuf> = std::fs::read_dir(all_servers)
        .into_iter()
        .flatten()
        .flatten()
        .map(|entry| entry.path())
        .filter(|dir| dir.is_dir() && !dir.file_name().is_some_and(|name| name.eq_ignore_ascii_case("Clusters")))
        .filter(|dir| dir.join("Settings.config").is_file() || dir.join("Settings.config.lastgood").is_file())
        .map(|dir| dir.join(files_folder))
        .collect();
    found.sort();
    found
}

/// A link alerts may go to: a secure web address with a host, and no spaces or control characters.
pub fn secure_link(value: &Value) -> Option<String> {
    let link = value.as_str().map(str::trim)?;
    let host = link
        .strip_prefix("https://")
        .and_then(|rest| rest.split(['/', '?', '#']).next())
        .filter(|host| !host.is_empty())?;
    (!host.is_empty() && !link.chars().any(|c| c.is_control() || c.is_whitespace())).then(|| link.to_string())
}

fn text(value: &Value) -> Option<String> {
    value
        .as_str()
        .map(str::trim)
        .filter(|t| !t.is_empty() && t.len() <= MAX_TEXT && !t.chars().any(char::is_control))
        .map(str::to_string)
}

/// A whole number, as ArkASM reads one: also when the file holds it as text, such as "20".
pub fn uint(value: &Value) -> Option<u64> {
    value.as_u64().or_else(|| value.as_str()?.trim().parse().ok())
}

/// A switch, as ArkASM's JSON reader takes one: true/false, also as text ("True"), or the number 0 or 1.
pub fn flag(value: &Value) -> Option<bool> {
    value.as_bool().or_else(|| match uint(value) {
        Some(n) => (n <= 1).then_some(n == 1),
        None => value.as_str()?.trim().to_ascii_lowercase().parse().ok(),
    })
}

/// One setting, found with the key's case ignored, as ArkASM's JSON reader does. Missing is null.
fn find<'a>(settings: &'a Value, key: &str) -> Option<&'a Value> {
    settings.get(key).or_else(|| {
        settings
            .as_object()?
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(key))
            .map(|(_, v)| v)
    })
}

pub fn get<'a>(settings: &'a Value, key: &str) -> &'a Value {
    static NULL: Value = Value::Null;
    find(settings, key).unwrap_or(&NULL)
}

pub(crate) fn number<T: TryFrom<u64>>(value: &Value, range: std::ops::RangeInclusive<u64>) -> Option<T> {
    uint(value).filter(|n| range.contains(n)).and_then(|n| T::try_from(n).ok())
}

pub fn is_local(path: &str) -> bool {
    crate::import::check_host_path(Path::new(path)).is_ok()
        && !path.starts_with(r"\\")
        && !path.starts_with("//")
        && !crate::process::on_network_drive(path)
}

pub(crate) fn unmapped(settings: &Value, servers: bool) -> Vec<String> {
    let app = [
        "AllServersFolder",
        "SteamCmdFolderPath",
        "SteamCmdExePath",
        "ExternalConfigEditorPath",
    ];
    let installs = ["ServerFilesFolderName", "LastActiveServerFolderPath"];
    app.into_iter()
        .chain(installs.into_iter().filter(|_| servers))
        .filter_map(|key| {
            let raw = get(settings, key).as_str()?;
            crate::import::foreign_path(Path::new(raw.trim())).then(|| format!("{key}: {raw}"))
        })
        .collect()
}

/// A folder or file path only counts if it's a full path on this PC, as a backup may come from another
/// one. A network path is refused before it is looked at, as an unreachable one can hang for a long time.
fn existing(value: &Value, file: bool) -> Option<String> {
    text(value).filter(|path| {
        is_local(path)
            && if file {
                Path::new(path).is_file()
            } else {
                Path::new(path).is_dir()
            }
    })
}

/// A number the file holds in `range`. When it holds one that is out of range or not a number, `label` goes into `skipped`.
fn taken<T: TryFrom<u64>>(
    s: &Value,
    key: &str,
    label: &'static str,
    range: std::ops::RangeInclusive<u64>,
    skipped: &mut Vec<&'static str>,
) -> Option<T> {
    let found = number(get(s, key), range);
    if found.is_none() && !get(s, key).is_null() {
        skip(skipped, label);
    }
    found
}

fn skip(skipped: &mut Vec<&'static str>, label: &'static str) {
    if !skipped.contains(&label) {
        skipped.push(label);
    }
}

enum ImportedList<T> {
    Absent,
    Valid(Vec<T>),
    Invalid,
}

fn imported_list<T>(settings: &Value, key: &str, parse: impl FnMut(&Value) -> Option<T>) -> ImportedList<T> {
    let Some(value) = find(settings, key) else {
        return ImportedList::Absent;
    };
    let Some(items) = value.as_array().filter(|items| items.len() <= MAX_LIST) else {
        return ImportedList::Invalid;
    };
    items
        .iter()
        .map(parse)
        .collect::<Option<Vec<_>>>()
        .map_or(ImportedList::Invalid, ImportedList::Valid)
}

/// The paths in the settings that are really on this PC. Looking them up waits on the disks, so a
/// caller holding the configuration lock can do this first and pass the result to `apply_found`.
pub struct Found {
    steamcmd: Option<String>,
    servers_folder: Option<String>,
    editor: Option<String>,
    /// The settings are ArkASM's own on this PC, rather than a file someone picked.
    own: bool,
}

/// `own` says the settings are ArkASM's own on this PC. Only those may name the program that opens settings files:
/// a file from someone else could name any program here, with any arguments.
pub fn look(s: &Value, own: bool) -> Found {
    // ArkASM saves the folder; the program is always steamcmd.exe in it, and a blank folder means
    // its own SteamCmd folder, or C:\SteamCmd when that path has non-English letters.
    let folder = text(get(s, "SteamCmdFolderPath")).map(std::path::PathBuf::from).or_else(|| {
        let own = home()?.join("SteamCmd");
        Some(if own.to_string_lossy().is_ascii() {
            own
        } else {
            Path::new("C:\\SteamCmd").to_path_buf()
        })
    });
    let steamcmd = folder.map(|f| Value::from(f.join("steamcmd.exe").to_string_lossy().into_owned()));
    // Only SteamCMD itself, as the app runs this program.
    let steamcmd = steamcmd
        .iter()
        .chain([get(s, "SteamCmdExePath")])
        .find_map(|v| existing(v, true))
        .filter(|p| Path::new(p).file_name().is_some_and(|n| n.eq_ignore_ascii_case("steamcmd.exe")));
    // A program it names runs when a file is opened, so only one that is on this PC is taken.
    Found {
        steamcmd,
        servers_folder: existing(get(s, "AllServersFolder"), false),
        editor: existing(get(s, "ExternalConfigEditorPath"), true),
        own,
    }
}

/// Copies the app-wide settings ArkASM keeps into this app's. Anything missing or invalid stays as it is.
/// Returns what the file held that couldn't be taken, in words for the person.
pub fn apply_found(config: &mut Config, s: &Value, found: &Found) -> Vec<&'static str> {
    let mut skipped: Vec<&'static str> = Vec::new();
    // Its "allow LAN" switch isn't taken: opening the web page to the network stays a choice made here.
    let flags: [(&str, &mut bool, bool); 20] = [
        ("CheckDuplicateSessionNames", &mut config.check_duplicate_sessions, false),
        ("ShowOutputWindowWhenStartingServer", &mut config.show_console_on_start, false),
        ("SkipCountDownIfEmptyServer", &mut config.skip_countdown_if_empty, false),
        ("SkipCountdownMsgWhenServerEmpty", &mut config.skip_messages_if_empty, false),
        ("AllowModsDevMode", &mut config.allow_mod_dev, false),
        ("MultiDoCountDown", &mut config.stop_countdown, false),
        ("MultiCountdownServerChat", &mut config.countdown_chat, false),
        ("MultiCountdownBroadcast", &mut config.countdown_broadcast, false),
        ("MultiAutoUpdate", &mut config.stop_update, false),
        ("RestApiEnabled", &mut config.web_enabled, false),
        ("AlwaysValidate", &mut config.always_validate, false),
        ("EnableCpuAffinity", &mut config.use_cpu_settings, false),
        ("EnablePreReleases", &mut config.update_test_releases, false),
        ("AutoStartBot", &mut config.bot_enabled, false),
        ("AutoRestartAfterIpChange", &mut config.restart_after_ip_change, false),
        ("CheckCertificatesOnStart", &mut config.check_certificates, false),
        ("ForceDeleteModsAfterServerUpdate", &mut config.redownload_mods_after_update, false),
        ("AllowAutoForceKill", &mut config.allow_force_kill, false),
        ("UseSmartCopy", &mut config.smart_copy, false),
        ("UnlockTabs", &mut config.tabs_locked, true),
    ];
    // LockUI is left out: ArkASM never reads it and always locks while a server runs.
    let apply_flag = |key, field: &mut bool, inverted, skipped: &mut Vec<_>| {
        let value = get(s, key);
        match flag(value) {
            Some(on) => *field = on != inverted,
            None if !value.is_null() => skip(skipped, "switches that aren't on or off"),
            None => {}
        }
    };
    for (key, field, inverted) in flags {
        apply_flag(key, field, inverted, &mut skipped);
    }
    if config.voice_countdowns() {
        // Said with the import rather than at the next start.
        config.countdowns_were_silent = false;
        skip(
            &mut skipped,
            "countdowns with neither server chat nor broadcast on (server chat is on)",
        );
    }
    // Applied after the countdown fix so the skipped notes keep their order.
    apply_flag("DisplayIniFileChanges", &mut config.display_ini_changes, false, &mut skipped);
    apply_flag("ShowIniFileChangedWarning", &mut config.ini_change_warning, false, &mut skipped);
    if let Some(path) = &found.steamcmd {
        config.steamcmd_path.clone_from(path);
    } else if !get(s, "SteamCmdFolderPath").is_null() || !get(s, "SteamCmdExePath").is_null() {
        skip(&mut skipped, "the SteamCMD location (not on this PC)");
    }
    if let Some(path) = &found.servers_folder {
        config.servers_folder.clone_from(path);
    } else if !get(s, "AllServersFolder").is_null() {
        skip(&mut skipped, "the servers folder (not on this PC)");
    }
    if let Some(n) = taken(s, "ServerUpdateRetries", "the number of update tries", 1..=20, &mut skipped) {
        config.update_retries = n;
    }
    if let Some(n) = taken(s, "MultiShutdownTime", "the stop countdown", 1..=120, &mut skipped) {
        config.stop_minutes = n;
    }
    if let Some(n) = taken(s, "DailyRestartCountdownMinutes", "the restart countdown", 1..=120, &mut skipped) {
        config.restart_countdown = n;
    }
    if let Some(n) = taken(
        s,
        "ReEnableAutoRestartAfter",
        "the wait after a manual stop",
        0..=1440,
        &mut skipped,
    ) {
        config.auto_start_pause_minutes = n;
    }
    if let Some(n) = taken(s, "ServerTimoutMinutes", "the server timeout", 0..=120, &mut skipped) {
        config.server_timeout_minutes = n;
    }
    // Check both proposed listeners together: a port the other listener is giving up is available.
    let dynamic_in_use = "the live settings port (already in use)";
    let web_in_use = "the web page port (already in use)";
    let mut port = |key, bad, used| {
        taken::<u16>(s, key, bad, 1024..=65535, &mut skipped).filter(|port| {
            if config.server_uses_port(*port) {
                skip(&mut skipped, used);
                false
            } else {
                true
            }
        })
    };
    let mut dynamic = port(
        "DynamicConfigLocalHttpPort",
        "the live settings port (not a usable port)",
        dynamic_in_use,
    )
    .filter(|p| *p != config.dynamic_port);
    let mut web = port("RestApiPort", "the web page port (not a usable port)", web_in_use).filter(|p| *p != config.web_port);
    if dynamic.unwrap_or(config.dynamic_port) == web.unwrap_or(config.web_port) {
        if dynamic.take().is_some() {
            skip(&mut skipped, dynamic_in_use);
        }
        if web.take().is_some() {
            skip(&mut skipped, web_in_use);
        }
    }
    (config.dynamic_port, config.web_port) = (dynamic.unwrap_or(config.dynamic_port), web.unwrap_or(config.web_port));
    // TabStyle and TitleBarStyle are ArkASM's look; this app keeps its own.
    if let Some(n) = taken(
        s,
        "ConfigEditorMode",
        "the settings file editor choice",
        0..=crate::config::EDITOR_MODES.len() as u64 - 1,
        &mut skipped,
    ) {
        config.editor_mode = n;
    }
    if let Some(reason) = text(get(s, "MultiShutDownReason")) {
        config.shutdown_reason = reason;
    }
    for (key, field) in [
        ("StdShutDownMessage1", &mut config.stop_texts.start),
        ("StdShutDownMessage2", &mut config.stop_texts.end),
        ("StdShutDownMinutes", &mut config.stop_texts.minutes),
        ("StdShutDownSeconds", &mut config.stop_texts.seconds),
    ] {
        if let Some(value) = text(get(s, key)) {
            *field = value;
        }
    }
    let (editor, arguments) = (
        text(get(s, "ExternalConfigEditorPath")),
        text(get(s, "ExternalConfigEditorArguments")),
    );
    if !found.own {
        if editor.is_some() || arguments.is_some() {
            skip(
                &mut skipped,
                "the settings file editor (only from ArkASM's own settings on this PC)",
            );
        }
    } else {
        if let Some(arguments) = arguments {
            config.editor_args = arguments;
        }
        if let Some(path) = &found.editor {
            config.editor_path.clone_from(path);
        } else if editor.is_some() {
            skip(&mut skipped, "the settings file editor (not on this PC)");
        }
    }
    if let Some(channel) = uint(get(s, "StatusChannelId")).filter(|id| *id != 0) {
        config.status_channel = channel.to_string();
    }
    let list = |key: &str| -> Option<Vec<String>> { Some(get(s, key).as_array()?.iter().filter_map(text).take(MAX_LIST).collect()) };
    // ArkASM can pad command presets with blank strings. A malformed list must not erase presets.
    match imported_list(s, "RconCommandsList", |item| {
        if item.as_str().is_some_and(|s| s.trim().is_empty()) {
            Some(None)
        } else {
            text(item).map(Some)
        }
    }) {
        ImportedList::Valid(commands) => config.rcon_commands = commands.into_iter().flatten().collect(),
        ImportedList::Invalid => skip(&mut skipped, "the RCON command presets (invalid or over 200)"),
        ImportedList::Absent => {}
    }
    if let Some(names) = list("ExcludedSettingDuplicates") {
        config.repeatable_settings = names;
    }
    let valid_messages = match imported_list(s, "ScheduledMessages", crate::import::imported_message) {
        ImportedList::Valid(messages) => {
            config.global_messages = messages;
            true
        }
        ImportedList::Absent => true,
        ImportedList::Invalid => {
            skip(&mut skipped, "some scheduled messages (empty, invalid or over 200)");
            false
        }
    };
    match flag(get(s, "GlobalScheduledMessages")) {
        Some(on) if valid_messages || !on => config.global_messages_enabled = on,
        // Do not enable old commands when the newly imported list couldn't be read.
        Some(_) => {}
        None if !get(s, "GlobalScheduledMessages").is_null() => skip(&mut skipped, "switches that aren't on or off"),
        None => {}
    }
    // Its saved webhook links, which each server's alerts name. One named like a link here replaces that link.
    let mut bad_links = false;
    for entry in get(s, "WebHookUrls")
        .as_array()
        .map_or(&[][..], Vec::as_slice)
        .iter()
        .take(MAX_LIST)
    {
        let (Some(name), Some(url)) = (text(get(entry, "Name")), secure_link(get(entry, "Url"))) else {
            bad_links = true;
            continue;
        };
        match config.hooks.iter_mut().find(|h| h.name.eq_ignore_ascii_case(&name)) {
            Some(hook) => hook.url = url,
            None => config.hooks.push(crate::config::NamedHook {
                name,
                url,
                ..Default::default()
            }),
        }
    }
    if bad_links {
        skip(&mut skipped, "some webhook links (no name, or not a secure web address)");
    }
    skipped
}

#[cfg(test)]
mod tests {
    use super::*;

    pub fn apply(config: &mut Config, s: &Value) -> Vec<&'static str> {
        apply_found(config, s, &look(s, true))
    }

    #[test]
    fn reg_asking_task_scheduler_again_reuses_one_thread() {
        let slot: &'static std::sync::Mutex<TaskAnswer> = Box::leak(Box::default());
        let before = crate::background::started_here();
        for _ in 0..4 {
            last_heard(slot, || true);
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
            while crate::engine::lock(slot).asking {
                assert!(std::time::Instant::now() < deadline, "Task Scheduler was never asked");
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            // As though a minute had passed.
            crate::engine::lock(slot).asked = None;
        }
        assert_eq!(last_heard(slot, || true), Some(true));
        assert_eq!(crate::background::started_here() - before, 1, "one thread for every ask");
    }

    #[test]
    fn switches_are_read_as_arkasm_reads_them() {
        let read = |v: Value| flag(&v);
        assert_eq!(
            (
                read(true.into()),
                read(" True ".into()),
                read("false".into()),
                read(1.into()),
                read(0.into())
            ),
            (Some(true), Some(true), Some(false), Some(true), Some(false))
        );
        assert_eq!((read("yes".into()), read(2.into()), read(Value::Null)), (None, None, None));
    }

    #[test]
    fn app_settings_carry_over_and_bad_values_are_left_alone() {
        let s = serde_json::json!({
            "SteamCmdFolderPath": "Z:\\nowhere", "SteamCmdExePath": "Z:\\nowhere\\steamcmd.exe",
            "MultiShutdownTime": 10, "DailyRestartCountdownMinutes": 17, "ReEnableAutoRestartAfter": 20,
            "RestApiPort": 80, "DynamicConfigLocalHttpPort": 8770, "TitleBarStyle": 6, "TabStyle": 99,
            "UnlockTabs": false, "LockUI": true, "StdShutDownMessage1": "Shutting down the server in",
            "MultiShutDownReason": "  for maintenance ", "RconCommandsList": ["ServerChat", "", "SaveWorld"],
            "ScheduledMessages": [{"name": "Shop", "message": "Press F1", "interval": "02:00:00", "daysMask": 127, "paused": true, "broadcast": false, "rcon": false}, {"message": "Quick", "interval": "00:00:30", "useFixedTime": false}],
        });
        let mut config = Config::default();
        let (steamcmd, web, look) = (
            config.steamcmd_path.clone(),
            config.web_port,
            (config.title_style, config.tab_style),
        );
        apply(&mut config, &s);
        assert_eq!(config.steamcmd_path, steamcmd, "a path not on this PC is skipped");
        let other = std::env::temp_dir().join(format!("ash-arkasm-other-{}.exe", std::process::id()));
        std::fs::write(&other, "").unwrap();
        apply(
            &mut config,
            &serde_json::json!({ "SteamCmdFolderPath": "Z:\\nowhere", "SteamCmdExePath": other.to_string_lossy() }),
        );
        assert_eq!(config.steamcmd_path, steamcmd, "only steamcmd.exe is taken");
        std::fs::remove_file(&other).unwrap();
        let dir = std::env::temp_dir().join(format!("ash-arkasm-steamcmd-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("steamcmd.exe"), "").unwrap();
        apply(&mut config, &serde_json::json!({ "SteamCmdFolderPath": dir.to_string_lossy() }));
        assert_eq!(
            config.steamcmd_path,
            dir.join("steamcmd.exe").to_string_lossy(),
            "the saved folder is where SteamCMD is"
        );
        std::fs::remove_dir_all(&dir).unwrap();
        config.steamcmd_path = steamcmd.clone();
        assert_eq!(
            (config.stop_minutes, config.restart_countdown, config.auto_start_pause_minutes),
            (10, 17, 20)
        );
        assert_eq!((config.web_port, config.dynamic_port), (web, 8770), "a system port is refused");
        assert_eq!((config.title_style, config.tab_style), look, "this app keeps its own look");
        assert!(config.tabs_locked && config.lock_while_running);
        assert_eq!(config.stop_texts.start, "Shutting down the server in");
        assert_eq!(config.shutdown_reason, "for maintenance");
        assert_eq!(config.rcon_commands, ["ServerChat", "SaveWorld"]);
        assert_eq!(config.global_messages.len(), 2);
        assert_eq!(
            config.global_messages[1].minutes, 60,
            "an interval under a minute goes back to an hour"
        );
        assert_eq!(
            (config.global_messages[0].text.as_str(), config.global_messages[0].minutes),
            ("Press F1", 120)
        );
    }

    #[test]
    fn keys_in_any_case_and_numbers_as_text_are_read() {
        let s = serde_json::json!({ "multishutdowntime": "25", "RESTAPIPORT": " 8123 ", "StatusChannelId": "123456789012345678", "ServerUpdateRetries": 50, "ServerTimoutMinutes": "300" });
        let mut config = Config::default();
        let retries = config.update_retries;
        apply(&mut config, &s);
        assert_eq!((config.stop_minutes, config.web_port), (25, 8123));
        assert_eq!(config.status_channel, "123456789012345678");
        assert_eq!(config.update_retries, retries, "more tries than the page allows");
        assert_ne!(config.server_timeout_minutes, 300);
        assert!(get(&s, "nothing").is_null());
    }

    #[test]
    fn what_could_not_be_taken_is_reported() {
        let mut config = Config::default();
        let s = serde_json::json!({ "ServerUpdateRetries": 50, "RestApiPort": 80, "MultiShutdownTime": 10, "LockUI": "maybe", "CheckDuplicateSessionNames": [1],
            "AllServersFolder": "Z:\\nowhere", "ScheduledMessages": [{"message": "ok", "interval": "01:00:00"}, {"message": ""}, 7], "StdShutDownMessage1": "x".repeat(MAX_TEXT + 1) });
        let before = (config.stop_texts.start.clone(), config.update_retries);
        let skipped = apply(&mut config, &s);
        assert_eq!(
            skipped,
            [
                "switches that aren't on or off",
                "the servers folder (not on this PC)",
                "the number of update tries",
                "the web page port (not a usable port)",
                "some scheduled messages (empty, invalid or over 200)"
            ]
        );
        assert_eq!(
            (config.stop_texts.start, config.update_retries, config.stop_minutes),
            (before.0, before.1, 10),
            "what is left out stays as it was"
        );
        assert!(
            apply(&mut Config::default(), &serde_json::json!([1, 2])).is_empty(),
            "settings that aren't an object hold nothing to skip"
        );
    }

    #[test]
    fn empty_lists_clear_imports_but_absent_and_invalid_lists_do_not() {
        let mut config = Config {
            global_messages: vec![crate::config::Message {
                text: "SaveWorld".into(),
                rcon: true,
                ..Default::default()
            }],
            rcon_commands: vec!["SaveWorld".into()],
            ..Config::default()
        };
        config.global_messages_enabled = false;
        assert!(apply(&mut config, &serde_json::json!({})).is_empty());
        assert_eq!(config.global_messages.len(), 1);
        assert_eq!(config.rcon_commands, ["SaveWorld"]);
        assert_eq!(
            apply(
                &mut config,
                &serde_json::json!({
                    "ScheduledMessages": null, "GlobalScheduledMessages": true, "RconCommandsList": ["KickPlayer", 7]
                })
            )
            .len(),
            2
        );
        assert!(
            !config.global_messages_enabled,
            "a malformed import must not enable saved RCON commands"
        );
        assert_eq!(config.global_messages[0].text, "SaveWorld");
        assert_eq!(config.rcon_commands, ["SaveWorld"]);
        assert!(apply(
            &mut config,
            &serde_json::json!({
                "scheduledmessages": [], "GlobalScheduledMessages": true, "RconCommandsList": []
            })
        )
        .is_empty());
        assert!(config.global_messages_enabled);
        assert!(config.global_messages.is_empty() && config.rcon_commands.is_empty());
    }

    #[test]
    fn listeners_can_swap_but_not_overlap_or_take_a_server_port() {
        let mut config = Config {
            dynamic_port: 8765,
            web_port: 8766,
            ..Config::default()
        };
        assert!(apply(
            &mut config,
            &serde_json::json!({
                "DynamicConfigLocalHttpPort": 8766, "RestApiPort": 8765
            })
        )
        .is_empty());
        assert_eq!((config.dynamic_port, config.web_port), (8766, 8765));
        assert_eq!(
            apply(
                &mut config,
                &serde_json::json!({
                    "DynamicConfigLocalHttpPort": 8790, "RestApiPort": 8790
                })
            )
            .len(),
            2
        );
        assert_eq!((config.dynamic_port, config.web_port), (8766, 8765));
        let mut on_console = config.clone();
        on_console.servers.push(crate::config::Server {
            extra_args: "?RCONPort=8790".into(),
            ..Default::default()
        });
        assert_eq!(
            apply(
                &mut on_console,
                &serde_json::json!({
                    "DynamicConfigLocalHttpPort": 8790, "RestApiPort": 8766
                })
            )
            .len(),
            2
        );
        assert_eq!((on_console.dynamic_port, on_console.web_port), (8766, 8765));
        // Both pages are TCP and a game port UDP, so a server's game port leaves them free.
        config.servers.push(crate::config::Server {
            extra_args: "?Port=8790".into(),
            ..Default::default()
        });
        assert!(apply(&mut config, &serde_json::json!({ "DynamicConfigLocalHttpPort": 8790 })).is_empty());
        assert_eq!((config.dynamic_port, config.web_port), (8790, 8765));
    }

    /// A whole ArkASM install as it sits on disk: the database with its settings row, and a server folder with
    /// its Settings.config, ini files and a save, all brought in the way the Restore button does.
    #[test]
    fn a_whole_arkasm_install_migrates_and_its_files_are_untouched() {
        let root = std::env::temp_dir().join(format!("ash-arkasm-trial-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let install = root.join("Island").join("Server Files");
        let ini = install.join("ShooterGame").join("Saved").join("Config").join("WindowsServer");
        std::fs::create_dir_all(&ini).unwrap();
        std::fs::create_dir_all(install.join("ShooterGame").join("Saved").join("SavedArks").join("TheIsland_WP")).unwrap();
        std::fs::write(
            install
                .join("ShooterGame")
                .join("Saved")
                .join("SavedArks")
                .join("TheIsland_WP")
                .join("TheIsland_WP.ark"),
            "save",
        )
        .unwrap();
        let game_user = "[ServerSettings]\r\nServerAdminPassword=ini-admin\r\nServerPassword=join-pw\r\nRCONPort=27020\r\n[SessionSettings]\r\nSessionName=My Island\r\n[/Script/Engine.GameSession]\r\nMaxPlayers=40\r\n";
        std::fs::write(ini.join("GameUserSettings.ini"), game_user).unwrap();
        std::fs::write(
            ini.join("Game.ini"),
            "[/script/shootergame.shootergamemode]\r\nMatingIntervalMultiplier=0.5\r\n",
        )
        .unwrap();
        let backups = root.join("Elsewhere");
        let server = serde_json::json!({
            "ServerMap": "TheIsland_WP", "ServerPort": 7790, "RconPort": 27050, "RconPassword": "arkasm-admin", "MaxPlayers": 70, "ClusterID": "mycluster",
            "ServerMods": [{"Name": "Structures Plus", "Id": "731604", "Size": 5, "devMode": false}, {"Name": "Super Spyglass", "Id": "1404697612"}, {"Name": "Dino Storage", "Id": "1010222"}],
            "UserCommandLine": "-GBUsageToForceRestart=35 ?ServerPVE=true -usedynamicconfig", "OverrideDefaultBackupsLocation": true, "AltSaveDirectoryName": backups.to_string_lossy(),
            "MaxBackups": 50, "BackupsPeriodMinutes": 30, "AutoUpdate": true, "DailyRestartScheduleEnabled": true, "DailyRestartHour": 4, "DailyRestartMinute": 0,
            "WebhookURL": "https://old.example/hook", "WebhooksEnabled": true, "WebHooksSendCountdownMessages": true,
            "WebhookStartMsg": {"Message": "Is Now Starting Up", "WebHookName": "Main", "Enabled": true},
            "WebhookRunningMsg": {"Message": "Is Up", "WebHookName": "Main", "Enabled": false},
            "WebhookGlobalChatMsg": {"Message": "", "WebHookName": "Chat", "Enabled": true},
        });
        std::fs::write(root.join("Island").join("Settings.config"), server.to_string()).unwrap();
        let master = serde_json::json!({
            "AllServersFolder": root.to_string_lossy(), "ServerFilesFolderName": "Server Files", "MultiShutdownTime": 15,
            "WebHookUrls": [{"Name": "Main", "Url": "https://discord.com/api/webhooks/1/a"}, {"Name": "Chat", "Url": "http://insecure"}],
        });
        let db = root.join("Arkasm.db");
        let conn = Connection::open(&db).unwrap();
        conn.execute_batch("CREATE TABLE DatabaseMetadata (Id INTEGER PRIMARY KEY CHECK (Id = 1), CreatedUtc TEXT NOT NULL, MasterSettingsInitialized INTEGER NOT NULL DEFAULT 0);
            CREATE TABLE ApplicationSettings (Id INTEGER PRIMARY KEY CHECK (Id = 1), Json TEXT NOT NULL, LastGoodJson TEXT NOT NULL, UpdatedUtc TEXT NOT NULL); PRAGMA user_version = 2;").unwrap();
        conn.execute("INSERT INTO DatabaseMetadata VALUES (1, '2026-11-04T04:30:47Z', 0)", [])
            .unwrap();
        assert!(
            read(&db).unwrap_err().contains("hasn't saved any settings"),
            "a fresh ArkASM's empty database"
        );
        conn.execute("INSERT INTO ApplicationSettings VALUES (1, ?1, ?1, '')", [master.to_string()])
            .unwrap();
        drop(conn);

        let settings = read(&db).unwrap();
        let mut config = Config::default();
        let skipped = apply(&mut config, &settings);
        assert_eq!(skipped, ["some webhook links (no name, or not a secure web address)"]);
        assert_eq!(
            (config.stop_minutes, config.hooks.len(), config.hooks[0].name.as_str()),
            (15, 1, "Main")
        );
        let folders = server_folders(Path::new(&config.servers_folder), "Server Files");
        assert_eq!(folders, std::slice::from_ref(&install));
        let mut s = crate::config::Server {
            folder: install.to_string_lossy().into_owned(),
            ..Default::default()
        };
        crate::import::adopt_install(&mut s).unwrap();
        assert_eq!(
            (s.map.as_str(), s.port, s.rcon_port, s.max_players),
            ("TheIsland_WP", 7790, 27050, 70)
        );
        assert_eq!(
            (s.session_name.as_str(), s.rcon_password.as_str(), s.server_password.as_str()),
            ("My Island", "arkasm-admin", "join-pw")
        );
        assert_eq!(
            (s.mods.as_slice(), s.mod_name(1404697612).as_str()),
            (&[731604, 1404697612, 1010222][..], "Super Spyglass")
        );
        assert_eq!(
            (s.cluster_id.as_str(), s.cluster_dir.as_str()),
            ("mycluster", root.to_string_lossy().as_ref())
        );
        assert_eq!(
            s.extra_args, "-GBUsageToForceRestart=35 ?ServerPVE=true",
            "the dynamic switch is the app's own"
        );
        assert_eq!(
            (s.backups_dir(), s.max_backups, s.backup_minutes),
            (backups.join("TheIsland_WP"), 50, 30)
        );
        assert!(s.auto_update && s.restart_enabled && s.restart_time == "04:00");
        assert!(s.webhook_url.is_empty(), "the old single link isn't used by ArkASM now");
        let rules: Vec<_> = s.alerts.iter().map(|r| (r.enabled, r.hook.as_str())).collect();
        assert_eq!(
            (rules[0], rules[1], rules[6], rules[8]),
            ((true, "Main"), (false, "Main"), (true, "Chat"), (true, "Chat"))
        );
        assert_eq!(
            std::fs::read_dir(s.saves_dir()).unwrap().count(),
            1,
            "the save is where the app looks"
        );
        assert_eq!(
            std::fs::read_to_string(ini.join("GameUserSettings.ini")).unwrap(),
            game_user,
            "the ini is only read"
        );
        assert!(std::fs::read_to_string(ini.join("Game.ini"))
            .unwrap()
            .contains("MatingIntervalMultiplier=0.5"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_locked_or_unreadable_file_is_not_called_the_wrong_kind() {
        assert_eq!(unreadable(&std::io::Error::from_raw_os_error(32)), BUSY);
        assert!(unreadable(&std::io::Error::from_raw_os_error(2)).contains("can't be opened"));
        let empty = std::env::temp_dir().join(format!("ash-arkasm-empty-{}.db", std::process::id()));
        std::fs::write(&empty, "").unwrap();
        assert!(read(&empty).unwrap_err().contains("isn't an ArkASM"), "an empty file");
        std::fs::remove_file(&empty).unwrap();
    }

    #[test]
    fn finds_arkasms_settings_in_the_order_arkasm_trusts_them() {
        let home = std::env::temp_dir().join(format!("ash-arkasm-home-{}", std::process::id()));
        let backups = home.join("DatabaseBackups");
        std::fs::create_dir_all(&backups).unwrap();
        assert!(settings_in(&home).is_empty());
        for name in [
            "Arkasm-20261114_211836_0000000-b.db",
            "Arkasm-20261115_090000_0000000-a.db",
            "Other.db",
            "arkasm-x.db",
        ] {
            std::fs::write(backups.join(name), "").unwrap();
        }
        for name in ["Arkasm.db", "MasterSettings.config", "MasterSettings.config.lastgood"] {
            std::fs::write(home.join(name), "").unwrap();
        }
        let names: Vec<String> = settings_in(&home)
            .iter()
            .map(|p| p.file_name().unwrap().to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            names,
            [
                "Arkasm.db",
                "Arkasm-20261115_090000_0000000-a.db",
                "Arkasm-20261114_211836_0000000-b.db",
                "MasterSettings.config",
                "MasterSettings.config.lastgood"
            ]
        );
        std::fs::write(
            home.join("MasterSettings.config"),
            r#"{"MultiShutdownTime":7,"AllServersFolder":"J:\\Servers","ServerFilesFolderName":"Server Files"}"#,
        )
        .unwrap();
        assert_eq!(
            read(&home.join("MasterSettings.config")).unwrap()["MultiShutdownTime"],
            7,
            "an older ArkASM's plain settings file reads too"
        );
        assert!(read(&home.join("MasterSettings.config.lastgood")).is_err());
        std::fs::remove_dir_all(&home).unwrap();
    }

    #[test]
    fn reads_the_settings_table_and_finds_servers_like_arkasm() {
        let root = std::env::temp_dir().join(format!("hub-arkasm-db-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        for (folder, file) in [
            ("TheIsland", "Settings.config"),
            ("Ragnarok", "Settings.config.lastgood"),
            ("Clusters", "Settings.config"),
            ("Empty", ""),
        ] {
            std::fs::create_dir_all(root.join(folder)).unwrap();
            if !file.is_empty() {
                std::fs::write(root.join(folder).join(file), "{}").unwrap();
            }
        }
        assert_eq!(
            server_folders(&root, "Server Files"),
            [
                root.join("Ragnarok").join("Server Files"),
                root.join("TheIsland").join("Server Files")
            ]
        );
        assert!(
            server_folders(Path::new(r"\nas\share\Servers"), "Server Files").is_empty(),
            "a network share isn't listed"
        );
        assert!(server_folders(Path::new("relative"), "Server Files").is_empty());
        assert_eq!(
            server_folders(&root, "..")[0],
            root.join("Ragnarok").join("Server Files"),
            "the folder name can't climb out"
        );

        let path = root.join("Arkasm-test.db");
        let db = Connection::open(&path).unwrap();
        db.execute_batch(
            "CREATE TABLE DatabaseMetadata (Id INTEGER PRIMARY KEY CHECK (Id = 1), CreatedUtc TEXT NOT NULL, MasterSettingsInitialized INTEGER NOT NULL DEFAULT 0);
            INSERT INTO DatabaseMetadata (Id, CreatedUtc) VALUES (1, ' ');
            CREATE TABLE ApplicationSettings (Id INTEGER PRIMARY KEY CHECK (Id = 1), Json TEXT NOT NULL, LastGoodJson TEXT NOT NULL, UpdatedUtc TEXT NOT NULL); PRAGMA user_version = 1;",
        )
        .unwrap();
        db.execute(
            "INSERT INTO ApplicationSettings VALUES (1, ?1, ?2, '')",
            [
                r#"{"MultiShutdownTime":5,"AllServersFolder":" "}"#,
                r#"{"MultiShutdownTime":12,"allserversfolder":"J:\\Servers","ServerFilesFolderName":"Server Files"}"#,
            ],
        )
        .unwrap();
        assert!(
            read(&path).unwrap_err().contains("MasterSettings.config"),
            "layout 1 holds no settings"
        );
        db.execute_batch("PRAGMA user_version = 2;").unwrap();
        assert!(read(&path).unwrap_err().contains("records"), "a blank creation time");
        db.execute_batch("UPDATE DatabaseMetadata SET CreatedUtc = '2026-11-14T21:18:36Z', MasterSettingsInitialized = 2;")
            .unwrap();
        assert!(read(&path).unwrap_err().contains("records"), "the settings flag is 0 or 1");
        db.execute_batch("UPDATE DatabaseMetadata SET MasterSettingsInitialized = 1;")
            .unwrap();
        drop(db);
        assert_eq!(
            read(&path).unwrap()["MultiShutdownTime"],
            12,
            "settings without a servers folder fall back to the last good copy"
        );
        std::fs::write(root.join("plain.db"), "hello").unwrap();
        assert!(read(&root.join("plain.db")).is_err());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn server_import_keeps_a_database_in_use_over_an_older_backup() {
        let dir = crate::paths::TestDir::new("arkasm-in-use-pick");
        std::fs::create_dir_all(dir.join("DatabaseBackups")).unwrap();
        let current = dir.join("Arkasm.db");
        for path in [&current, &dir.join("DatabaseBackups").join("Arkasm-20200101_000000_0000000-a.db")] {
            let db = Connection::open(path).unwrap();
            db.execute_batch(
                "CREATE TABLE DatabaseMetadata (Id INTEGER PRIMARY KEY, CreatedUtc TEXT, MasterSettingsInitialized INTEGER);
                 INSERT INTO DatabaseMetadata VALUES (1, '2026-11-14T21:18:36Z', 1);
                 CREATE TABLE ApplicationSettings (Id INTEGER PRIMARY KEY, Json TEXT, LastGoodJson TEXT);
                 PRAGMA user_version = 2;",
            )
            .unwrap();
            db.execute(
                "INSERT INTO ApplicationSettings VALUES (1, ?1, '')",
                [r#"{"MultiShutdownTime":12,"AllServersFolder":"C:\\Servers"}"#],
            )
            .unwrap();
        }
        // A write in progress: the current database must be reported, not passed over for an older copy.
        std::fs::write(dir.join("Arkasm.db-journal"), b"in progress").unwrap();
        assert_eq!(first_usable(&dir), Some(current));
    }

    #[test]
    fn server_import_reads_arkasm_wal_without_touching_source() {
        let dir = crate::paths::TestDir::new("arkasm-wal-import");
        std::fs::create_dir_all(&*dir).unwrap();
        let path = dir.join("Arkasm.db");
        let wal = dir.join("Arkasm.db-wal");
        let shm = dir.join("Arkasm.db-shm");
        let db = Connection::open(&path).unwrap();
        db.execute_batch(
            "CREATE TABLE DatabaseMetadata (Id INTEGER PRIMARY KEY, CreatedUtc TEXT, MasterSettingsInitialized INTEGER);
             INSERT INTO DatabaseMetadata VALUES (1, '2026-11-14T21:18:36Z', 1);
             CREATE TABLE ApplicationSettings (Id INTEGER PRIMARY KEY, Json TEXT, LastGoodJson TEXT);
             PRAGMA user_version = 2;
             PRAGMA locking_mode = EXCLUSIVE;
             PRAGMA journal_mode = WAL;",
        )
        .unwrap();
        db.execute(
            "INSERT INTO ApplicationSettings VALUES (1, ?1, '')",
            [r#"{"MultiShutdownTime":12,"AllServersFolder":"C:\\Servers","ServerFilesFolderName":"Server Files"}"#],
        )
        .unwrap();
        let files = (std::fs::read(&path).unwrap(), std::fs::read(&wal).unwrap());
        assert!(!shm.exists());
        assert_eq!(read(&path).unwrap()["MultiShutdownTime"], 12);
        assert_eq!(std::fs::read(&path).unwrap(), files.0);
        assert_eq!(std::fs::read(&wal).unwrap(), files.1);
        assert!(!shm.exists());
    }

    #[test]
    fn an_import_never_leaves_countdowns_silent() {
        let s = serde_json::json!({ "MultiCountdownServerChat": false, "MultiCountdownBroadcast": false });
        let mut config = Config::default();
        let skipped = apply_found(&mut config, &s, &look(&s, false));
        assert!(config.countdown_chat && !config.countdowns_were_silent);
        assert!(skipped.iter().any(|what| what.contains("server chat is on")), "{skipped:?}");
        let broadcast = serde_json::json!({ "MultiCountdownServerChat": false, "MultiCountdownBroadcast": true });
        assert!(apply_found(&mut config, &broadcast, &look(&broadcast, false)).is_empty());
        assert!(
            !config.countdown_chat && config.countdown_broadcast,
            "a choice that reaches players is taken"
        );
    }

    #[test]
    fn only_arkasms_own_settings_may_name_the_editor() {
        // Any program that is on every PC stands in for one a stranger's file would name.
        let program = std::env::current_exe().unwrap().to_string_lossy().into_owned();
        let s = serde_json::json!({ "ExternalConfigEditorPath": program, "ExternalConfigEditorArguments": "/c something & rem {file}", "MultiShutdownTime": 10 });
        let mut config = Config::default();
        let before = (config.editor_path.clone(), config.editor_args.clone());
        let skipped = apply_found(&mut config, &s, &look(&s, false));
        assert_eq!(
            (config.editor_path.clone(), config.editor_args.clone()),
            before,
            "a picked file changes neither"
        );
        assert!(
            skipped.iter().any(|what| what.contains("settings file editor")),
            "and it is said: {skipped:?}"
        );
        assert_eq!(config.stop_minutes, 10, "the rest is taken");
        let arguments = serde_json::json!({ "ExternalConfigEditorArguments": "/c something" });
        apply_found(&mut config, &arguments, &look(&arguments, false));
        assert_eq!(config.editor_args, before.1);
        assert!(apply_found(&mut config, &s, &look(&s, true)).is_empty());
        assert_eq!(
            (config.editor_path, config.editor_args),
            (program, "/c something & rem {file}".to_string())
        );
    }

    #[test]
    fn the_startup_task_is_unknown_until_task_scheduler_answers() {
        let slot: &'static std::sync::Mutex<TaskAnswer> = Box::leak(Box::default());
        let (go, wait) = std::sync::mpsc::channel::<()>();
        assert_eq!(last_heard(slot, move || wait.recv().is_ok()), None, "not a no");
        go.send(()).unwrap();
        for _ in 0..500 {
            if crate::engine::lock(slot).known.is_some() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert_eq!(last_heard(slot, || unreachable!()), Some(true));
    }
}
