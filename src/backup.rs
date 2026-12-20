//! World backups: zip the save folder, then prune old automatic backups.
#[cfg(test)]
use crate::paths::scratch;
use chrono::{DateTime, Datelike, Duration, Local, NaiveDateTime, TimeZone, Timelike, Utc};
use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::{self, Read, Seek, Write};
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration as StdDuration, SystemTime, UNIX_EPOCH};
use zip::{
    write::{FullFileOptions, SimpleFileOptions},
    CompressionMethod, ExtraField, ZipWriter,
};

/// This app's settings for a server, inside a backup. Passes through the saves folder on restore.
pub const SETTINGS_FILE: &str = "ServerSettings.json";
const STAMP: &str = "%d.%m.%Y_%H.%M.%S";
const STAMP_LEN: usize = 19;
const MANUAL_SUFFIX: &str = "_Manual.zip";
const JOURNAL_WAIT_MS: u64 = 10000;
const JOURNAL_STEP_MS: u64 = 250;
const UNDO_FILE: &str = "last-restore-undo.zip";
/// A search stops here, newest first, so a short word can't list every file of every backup.
const FOUND_LIMIT: usize = 500;

#[derive(Clone)]
pub struct Retention {
    pub keep_all_hours: i64,
    pub per_day_days: i64,
    pub per_day: u32,
    pub daily_days: i64,
}

pub fn is_manual(path: &Path) -> bool {
    path.to_string_lossy().ends_with(MANUAL_SUFFIX)
}

/// Reads the timestamp out of `Map_dd.MM.yyyy_HH.mm.ss[_Manual].zip`.
pub fn stamp_of(path: &Path) -> Option<DateTime<Local>> {
    let name = path.file_name()?.to_str()?;
    let name = name.strip_suffix(MANUAL_SUFFIX).or_else(|| name.strip_suffix(".zip"))?;
    let stamp = name.get(name.len().checked_sub(STAMP_LEN)?..)?;
    local_time(&Local, parse_stamp(stamp)?)
}

/// A wall clock time as a moment. One the clocks skipped when they went forward is read an hour on,
/// so a backup stamped with it, as on a box in another time zone, is still found.
fn local_time<Z: TimeZone>(zone: &Z, at: NaiveDateTime) -> Option<DateTime<Z>> {
    zone.from_local_datetime(&at)
        .earliest()
        .or_else(|| zone.from_local_datetime(&(at + Duration::hours(1))).earliest())
}

/// Read both day-first and ISO-style archive names. Write day-first dates.
const STAMPS: [&str; 2] = [STAMP, "%Y-%m-%d_%H-%M-%S"];

fn parse_stamp(text: &str) -> Option<NaiveDateTime> {
    STAMPS.iter().find_map(|layout| NaiveDateTime::parse_from_str(text, layout).ok())
}

/// Remove a dated world copy from the save root only if the finished archive
/// contains that world in full and the copy predates the start of the backup.
pub fn remove_rolling_copies(saves: &Path, backup: &Path, since: std::time::SystemTime) -> usize {
    let worlds = backed_up_worlds(backup);
    if worlds.is_empty() {
        return 0;
    }
    let copy_of_world = |path: &Path| {
        let stem = path.file_stem().map(|s| s.to_string_lossy().to_lowercase()).unwrap_or_default();
        worlds
            .iter()
            .any(|world| stem.strip_prefix(world.as_str()).is_some_and(|rest| rest.starts_with('_')))
    };
    let older = |path: &Path| fs::metadata(path).and_then(|m| m.modified()).is_ok_and(|at| at <= since);
    let copies = fs::read_dir(saves).into_iter().flatten().flatten().map(|e| e.path());
    copies
        .filter(|p| p.is_file() && p.extension().is_some_and(|x| x.eq_ignore_ascii_case("ark")) && has_stamp(p))
        .filter(|p| copy_of_world(p) && older(p))
        .filter(|p| fs::remove_file(p).is_ok())
        .count()
}

fn open_zip(path: &Path) -> io::Result<zip::ZipArchive<File>> {
    checked_zip(File::open(path)?)
}

pub(crate) fn checked_zip(file: File) -> io::Result<zip::ZipArchive<File>> {
    let zip = zip::ZipArchive::new(file)?;
    if zip.has_duplicate_names() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "The backup contains duplicate file names",
        ));
    }
    Ok(zip)
}

/// Reject undecodable entries instead of treating an incomplete inventory as a complete backup.
fn zip_names(zip: &zip::ZipArchive<File>) -> io::Result<Vec<std::borrow::Cow<'_, str>>> {
    Ok(zip.file_names().collect::<zip::result::ZipResult<_>>()?)
}

/// Lower case names, without `.ark`, of the worlds stored with some content at the top of a backup.
/// Empty when the zip can't be read, as a cut-short zip has no directory at its end.
fn backed_up_worlds(backup: &Path) -> Vec<String> {
    let Ok(mut zip) = open_zip(backup) else { return Vec::new() };
    let Ok(names) = zip_names(&zip) else { return Vec::new() };
    let names: Vec<String> = names
        .into_iter()
        .filter(|n| !n.contains('/') && n.to_lowercase().ends_with(".ark"))
        .map(std::borrow::Cow::into_owned)
        .collect();
    names
        .into_iter()
        .filter(|n| zip.by_name(n).is_ok_and(|entry| entry.size() > 0))
        .map(|n| n[..n.len() - ".ark".len()].to_lowercase())
        .collect()
}

pub(crate) mod investigation;

/// Backups in `dir`, newest first.
pub fn list(dir: &Path) -> Vec<(PathBuf, DateTime<Local>)> {
    list_sized(dir).into_iter().map(|(path, at, _)| (path, at)).collect()
}

/// The same, with the size of each as the folder listing gives it.
pub fn list_sized(dir: &Path) -> Vec<(PathBuf, DateTime<Local>, u64)> {
    sized(dir, fs::read_dir(dir).into_iter().flatten(), |_| {})
}

pub(crate) fn listing_base(server: &crate::config::Server) -> &Path {
    Path::new(if server.backup_dir.trim().is_empty() {
        &server.folder
    } else {
        &server.backup_dir
    })
}

/// Keep readable archives visible when part of a listing fails. A missing map
/// subfolder is normal before the first backup, but a missing base is not.
pub(crate) fn list_sized_reporting(dir: &Path, base: &Path, mut report: impl FnMut(io::Error)) -> Vec<(PathBuf, DateTime<Local>, u64)> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == io::ErrorKind::NotFound && base.is_dir() => return Vec::new(),
        Err(e) => {
            report(e);
            return Vec::new();
        }
    };
    sized(dir, entries, report)
}

/// The backups among `entries` of `dir`, newest first.
fn sized(
    dir: &Path,
    entries: impl IntoIterator<Item = io::Result<fs::DirEntry>>,
    mut report: impl FnMut(io::Error),
) -> Vec<(PathBuf, DateTime<Local>, u64)> {
    let mut found: Vec<_> = entries
        .into_iter()
        .filter_map(|entry| {
            let e = entry.map_err(&mut report).ok()?;
            let path = dir.join(e.file_name());
            let at = stamp_of(&path)?;
            // An empty zip is only a name taken for a backup still being renamed, or one a crash left.
            let meta = e.metadata().map_err(&mut report).ok()?;
            let size = meta.len();
            (meta.is_file() && size > 0).then_some((path, at, size))
        })
        .collect();
    found.sort_by_key(|(_, at, _)| std::cmp::Reverse(*at));
    found
}

/// The folder in a backup that holds what mods keep for themselves.
const SAVE_GAMES: &str = "SaveGames";

/// What goes into a backup besides the world.
pub struct Contents {
    pub map: String,
    pub advanced: bool,
    pub profiles: bool,
    pub cluster: Option<(String, PathBuf)>,
    pub settings: Vec<(&'static str, PathBuf)>,
    pub mods: Vec<u64>,
    pub save_games: Option<PathBuf>,
    /// This app's settings for the server.
    pub server: Option<String>,
}

/// A save still being written leaves a journal file; wait for it rather than copy a torn save.
fn wait_for_save(saves: &Path) -> io::Result<()> {
    let mut waited = 0;
    while let Some(journal) = save_in_progress(saves)? {
        if waited >= JOURNAL_WAIT_MS {
            return Err(stuck_save(&journal));
        }
        thread::sleep(StdDuration::from_millis(JOURNAL_STEP_MS));
        waited += JOURNAL_STEP_MS;
    }
    Ok(())
}

/// Why `journal` still lies there: the game has it open while it saves, so one nobody has open for
/// writing was left by a server that died, and no wait will clear it.
#[cfg(windows)]
fn stuck_save(journal: &Path) -> io::Error {
    use std::os::windows::fs::OpenOptionsExt;
    const FILE_SHARE_READ: u32 = 1;
    if File::options().read(true).share_mode(FILE_SHARE_READ).open(journal).is_err() {
        return io::Error::other("Backup aborted: save still in progress");
    }
    let name = journal.file_name().unwrap_or_default().to_string_lossy();
    io::Error::other(format!("Backup aborted: a save was cut short and {name} is left. Start the server once so the game repairs the world, or move that file away, then try again"))
}

/// Linux has no share modes to ask whether the game still writes `journal`, so both causes are named.
// shortcut: can't tell a running save from a cut-short one; ask the PR 4 file adapter (leases) instead.
#[cfg(not(windows))]
fn stuck_save(journal: &Path) -> io::Error {
    let name = journal.file_name().unwrap_or_default().to_string_lossy();
    io::Error::other(format!("Backup aborted: {name} is left, so a save is still in progress or was cut short. If the server is stopped, start it once so the game repairs the world, or move that file away, then try again"))
}

fn is_journal(name: &std::ffi::OsStr) -> bool {
    has_suffix_ci(&name.to_string_lossy(), ".ark-journal")
}

/// SQLite appends these suffixes to the actual world name, including its extension's case.
fn sidecar_world(name: &str) -> Option<&str> {
    let (world, suffix) = name.rsplit_once('-')?;
    (has_suffix_ci(world, ".ark") && ["journal", "wal", "shm"].iter().any(|kind| suffix.eq_ignore_ascii_case(kind))).then_some(world)
}

fn sidecar_path(world: &Path, suffix: &str) -> PathBuf {
    let mut path = world.as_os_str().to_owned();
    path.push(suffix);
    PathBuf::from(path)
}

fn save_in_progress(saves: &Path) -> io::Result<Option<PathBuf>> {
    for entry in fs::read_dir(saves)? {
        let entry = entry?;
        if is_journal(&entry.file_name()) {
            return Ok(Some(entry.path()));
        }
    }
    Ok(None)
}

/// Lists the files below `dir`. Links and junctions are only listed in `links`, never followed, so a
/// tree kept elsewhere, or a loop, can't come into a backup. In `out`, the real path of the folder the backup
/// is written to, the backups, their half-made files and the folders of the other backups are left
/// out too, so a backup never holds earlier ones, nor itself.
/// A backup folder below the walked one is left out whole. When the walked folder is the backup
/// folder itself, as the saves are by default, what backups leave there is left out at any depth.
fn walk(dir: &Path, out: Option<&Path>, found: &mut Vec<PathBuf>, links: &mut Vec<PathBuf>) -> io::Result<()> {
    // Only the walk's root is resolved, once: links are never followed, so a folder below it lies
    // just where its names say, and the backup folder is found by comparing names.
    let below = out.and_then(|out| {
        let root = fs::canonicalize(dir).ok()?;
        let rest = out.strip_prefix(&root).ok()?;
        Some(
            rest.components()
                .map(|c| c.as_os_str().to_string_lossy().to_lowercase())
                .collect::<Vec<_>>(),
        )
    });
    let is_out = below.as_ref().is_some_and(Vec::is_empty);
    walk_below(dir, below.as_deref().filter(|rest| !rest.is_empty()), is_out, true, found, links)
}

/// `below` is the backup folder's path from `dir`, by lower case names, when it lies further down;
/// `is_out` says `dir` is inside the backup folder; `top` that `dir` is where the walk began.
fn walk_below(
    dir: &Path,
    below: Option<&[String]>,
    is_out: bool,
    top: bool,
    found: &mut Vec<PathBuf>,
    links: &mut Vec<PathBuf>,
) -> io::Result<()> {
    for entry in fs::read_dir(dir)? {
        // An entry that can't be read must fail the walk, or its files would silently be left out.
        let entry = entry?;
        let kind = entry.file_type()?;
        let path = entry.path();
        if kind.is_dir() {
            let name = entry.file_name().to_string_lossy().to_lowercase();
            let next = match below {
                Some([first, rest @ ..]) if *first == name => Some(rest),
                _ => None,
            };
            // The backup folder itself, and in it the folders the other backups keep.
            if next.is_some_and(<[String]>::is_empty) || (is_out && top && is_backup_output(&path, true)) {
                continue;
            }
            walk_below(&path, next, is_out, false, found, links)?;
        } else if kind.is_symlink() {
            links.push(path);
        } else if !is_out || !is_backup_output(&path, false) {
            found.push(path);
        }
    }
    Ok(())
}

/// What a backup folder holds of its own: zips, the half-made files of one being written, and the
/// folders the settings, player and import backups keep inside it.
fn is_backup_output(path: &Path, dir: bool) -> bool {
    let name = path.file_name().map(|n| n.to_string_lossy().to_lowercase()).unwrap_or_default();
    if dir {
        return [SETTINGS_FOLDER, PLAYER_FOLDER, IMPORT_FOLDER]
            .iter()
            .any(|f| name.eq_ignore_ascii_case(f));
    }
    is_archive(path) || name.ends_with(".part") || name.ends_with(".copy.tmp")
}

/// What a backup folder holds of its own (`is_backup_output`).
pub fn outputs_in(folder: &Path) -> Vec<PathBuf> {
    fs::read_dir(folder)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|entry| is_backup_output(&entry.path(), entry.file_type().is_ok_and(|kind| kind.is_dir())))
        .map(|entry| entry.path())
        .collect()
}

/// A date anywhere in the name marks one of the game's own rolling save copies.
fn has_stamp(path: &Path) -> bool {
    let stem = path.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
    let chars: Vec<char> = stem.chars().collect();
    // chrono reads a number after spaces and, for a year, a sign.
    let begins = |c: char| c.is_ascii_digit() || c.is_whitespace() || matches!(c, '+' | '-');
    chars
        .windows(STAMP_LEN)
        .any(|w| begins(w[0]) && parse_stamp(&w.iter().collect::<String>()).is_some())
}

/// A zip in the saves, at any depth and in any case: never put in a backup, so a wipe must keep it too.
pub fn is_archive(path: &Path) -> bool {
    path.file_name()
        .is_some_and(|n| n.to_string_lossy().to_lowercase().ends_with(".zip"))
}

/// Save files to back up. `everything`, for the backup before
/// a wipe, takes every file of the saves but the zips and this app's settings file, as the wipe
/// deletes what the backup holds. `out` is the real path of the folder the backup is written to.
/// `links` gets the links and junctions left out.
fn pick_files(saves: &Path, what: &Contents, everything: bool, out: Option<&Path>, links: &mut Vec<PathBuf>) -> io::Result<Vec<PathBuf>> {
    let mut all = Vec::new();
    if everything {
        walk(saves, out, &mut all, links)?;
        // A wipe must neither delete an unarchived sidecar nor leave it beside a new world.
        if let Some(path) = all.iter().find(|path| sidecar_world(&path.to_string_lossy()).is_some()) {
            return Err(io::Error::other(format!(
                "Cannot back up for a wipe while {} is present. Let the server finish saving and shut down cleanly first.",
                path.display()
            )));
        }
        all.retain(|path| {
            !is_archive(path)
                && !path
                    .file_name()
                    .is_some_and(|n| n.to_string_lossy().eq_ignore_ascii_case(SETTINGS_FILE))
        });
        return Ok(all);
    }
    if what.advanced {
        walk(saves, out, &mut all, links)?;
    } else {
        // Only the world at the top is wanted, so the folders below are never read.
        for entry in fs::read_dir(saves)? {
            let entry = entry?;
            if entry.file_type()?.is_file() {
                all.push(entry.path());
            }
        }
    }
    let (world, settings_file) = (format!("{}.ark", what.map).to_lowercase(), SETTINGS_FILE.to_lowercase());
    all.retain(|path| {
        let name = path.file_name().map(|n| n.to_string_lossy().to_lowercase()).unwrap_or_default();
        let extension = path.extension().map(|e| e.to_string_lossy().to_lowercase()).unwrap_or_default();
        let wanted = if what.advanced {
            !name.ends_with(".arkrbf") && (what.profiles || !(name.ends_with(".arkprofile") || name.ends_with(".profilebak")))
        } else {
            name == world
        };
        wanted
            && name != settings_file
            && sidecar_world(&name).is_none()
            && !is_archive(path)
            && !name.ends_with(".part")
            && !extension.contains("tmp")
            && !has_stamp(path)
    });
    Ok(all)
}

#[derive(PartialEq, Eq)]
struct WorldVersion {
    size: u64,
    modified: std::time::SystemTime,
    created: Option<std::time::SystemTime>,
    id: Option<crate::paths::FileId>,
    changed: Option<i64>,
    /// SQLite's file header. Its change counter moves with every write, while Windows may not update
    /// the times until the game closes the file.
    header: Vec<u8>,
}

impl WorldVersion {
    fn of(file: &File) -> io::Result<Self> {
        const SQLITE_HEADER: u64 = 100;
        let meta = file.metadata()?;
        let mut header = Vec::new();
        let (mut reader, at) = (file, (&*file).stream_position()?);
        reader.rewind()?;
        io::Read::read_to_end(&mut io::Read::take(reader, SQLITE_HEADER), &mut header)?;
        reader.seek(io::SeekFrom::Start(at))?;
        Ok(Self {
            header,
            size: meta.len(),
            modified: meta.modified()?,
            created: meta.created().ok(),
            id: crate::paths::FileId::of(file).ok(),
            changed: crate::paths::change_time(file).ok(),
        })
    }

    /// The version while no save has its journal there. The game may keep the world open, so nothing
    /// is denied to it, which could fail its own save.
    fn quiet(world: &Path) -> io::Result<Self> {
        let file = File::open(world)?;
        match fs::symlink_metadata(sidecar_path(world, "-journal")) {
            Ok(_) => return Err(io::Error::other("a world save is in progress")),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        // What a write-ahead log holds can reach the world without moving the header's counter.
        let log = sidecar_path(world, "-wal");
        match fs::symlink_metadata(&log) {
            Ok(meta) if meta.is_file() && meta.len() == 0 => {}
            Ok(_) => {
                return Err(io::Error::other(format!(
                    "{} holds part of the world",
                    log.file_name().unwrap_or_default().to_string_lossy()
                )))
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        Self::of(&file)
    }
}

fn copy_world(source: &Path, temp: &mut File, copy: impl FnOnce(&mut File, &mut File) -> io::Result<u64>) -> io::Result<SystemTime> {
    let unavailable = |e: io::Error| {
        io::Error::new(
            e.kind(),
            format!("could not confirm a stable world: {e}; retry after the save finishes"),
        )
    };
    let before = WorldVersion::quiet(source).map_err(unavailable)?;
    let mut file = File::open(source)?;
    if WorldVersion::of(&file)? != before {
        return Err(io::Error::other("the world changed before the copy; retry the backup"));
    }
    let read = copy(&mut file, temp)?;
    if read != before.size || WorldVersion::of(&file)? != before || WorldVersion::quiet(source).map_err(unavailable)? != before {
        return Err(io::Error::other("the world changed during the copy; retry the backup"));
    }
    Ok(before.modified)
}

// INIs must be decoded before filtering. Bound both disk reads and compressed entries.
const MAX_PORTABLE_INI: u64 = 64 * 1024 * 1024;

fn read_backup_ini(source: &mut impl Read) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    source.take(MAX_PORTABLE_INI + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_PORTABLE_INI {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "INI exceeds the 64 MiB backup limit"));
    }
    Ok(bytes)
}

fn is_ini(path: &Path) -> bool {
    path.extension().is_some_and(|ext| ext.eq_ignore_ascii_case("ini"))
}

pub(crate) fn credential_line(line: &str) -> bool {
    let Some((key, value)) = line.split_once('=') else { return false };
    let key = key.trim_start_matches([';', '#', ' ', '\t', '\u{feff}']).trim();
    let value = value.trim();
    let name = key.trim_start_matches(['+', '-', '.', '!']).to_ascii_lowercase();
    // The display filter intentionally hides any "pass", "token" or "key". In a
    // backup, keep known gameplay settings, still checking the value for credentials.
    let game_setting = match name.as_str() {
        "passivetameintervalmultiplier" | "tokendroprate" => value.parse::<f64>().is_ok_and(f64::is_finite),
        "hotkey" | "keybind" => value.len() <= 64 && value.chars().all(|ch| ch.is_ascii_alphanumeric() || "_ +.-".contains(ch)),
        _ => false,
    };
    if game_setting {
        return crate::settings_file::is_secret("", value);
    }
    // UE also writes class paths (including Blueprint'/Game/...') where the
    // ordinary settings filter only recognizes short class names ending in _C.
    let classes;
    let value = if matches!(
        name.as_str(),
        "configoverrideitemcraftingcosts" | "configoverrideitemmaxquantity" | "configoverridesupplycrateitems"
    ) && value.starts_with('(')
        && value.ends_with(')')
    {
        classes = without_item_classes(value);
        classes.as_str()
    } else {
        value
    };
    if crate::settings_file::is_secret(key, value) || (value.contains("://") && value.to_ascii_lowercase().contains("auth=")) {
        return true;
    }
    let key = key.to_ascii_lowercase().replace(['_', '-', ' ', '\t'], "");
    ["password", "apikey", "accesstoken", "authtoken", "webhookurl", "clientsecret"]
        .iter()
        .any(|name| key.contains(name))
}

fn without_item_classes(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    let mut parts = value.split('"');
    let mut class_list = false;
    while let Some(before) = parts.next() {
        out.push_str(before);
        let Some(class) = parts.next() else { break };
        out.push('"');
        let field = before.rsplit(['(', ',']).next().unwrap_or_default().trim();
        // Supply crate overrides also use arrays of quoted class paths.
        if before.trim() != "," {
            class_list = before.trim_end().strip_suffix('(').is_some_and(|start| {
                start
                    .rsplit(['(', ','])
                    .next()
                    .unwrap_or_default()
                    .trim()
                    .eq_ignore_ascii_case("ItemClassStrings=")
            });
        }
        let single = ["ItemClassString=", "ResourceItemTypeString=", "SupplyCrateClassString="]
            .iter()
            .any(|name| field.eq_ignore_ascii_case(name));
        if !(single || class_list) || !class.chars().all(|ch| ch.is_ascii_alphanumeric() || "_./'".contains(ch)) {
            out.push_str(class);
        }
        out.push('"');
    }
    out
}

/// Insert local assignments after the last matching section. Sectionless settings
/// stay before the first header. Preserve duplicates, including repeated mod keys.
fn with_local_credentials(clean: &str, local: &str) -> String {
    let header = |line: &str| line.trim().starts_with('[');
    let mut ends = HashMap::new();
    let mut section = String::new();
    let mut offset = 0;
    for line in crate::ini::rows(clean) {
        if header(line) {
            ends.insert(section, offset);
            section = line.trim().to_ascii_lowercase();
        }
        offset += line.len();
    }
    ends.insert(section, offset);
    let mut additions = std::collections::BTreeMap::<usize, String>::new();
    let mut section = "";
    let mut at = ends.get("").copied();
    let mut missing = String::new();
    for row in crate::ini::rows(local) {
        let line = row.trim();
        if header(line) {
            section = line;
            at = ends.get(&line.to_ascii_lowercase()).copied();
        } else if !line.starts_with([';', '#']) && credential_line(line) {
            let block = match at {
                Some(offset) => additions.entry(offset).or_default(),
                None => {
                    if !section.is_empty() && section != "[]" {
                        missing.push_str(section);
                        missing.push('\n');
                        section = "";
                    }
                    &mut missing
                }
            };
            block.push_str(row.trim_end_matches(['\r', '\n']));
            block.push('\n');
        }
    }
    if !missing.is_empty() {
        additions.entry(clean.len()).or_default().push_str(&missing);
    }
    let mut out = String::with_capacity(clean.len());
    let mut from = 0;
    for (to, extra) in additions {
        out.push_str(&clean[from..to]);
        if !out.is_empty() && !out.ends_with(['\r', '\n']) {
            out.push('\n');
        }
        out.push_str(&extra);
        from = to;
    }
    out.push_str(&clean[from..]);
    out
}

/// Never copy credentials between installations. Check every assignment, including
/// repeated sections, duplicate keys, comments and mixed-case legacy spellings.
fn portable_ini(bytes: &[u8], destination: Option<&Path>) -> io::Result<Vec<u8>> {
    let text = crate::ini::decode_ansi(bytes)?;
    if text.contains('\0') {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "Unsupported INI encoding"));
    }
    let mut clean = String::with_capacity(text.len());
    for line in crate::ini::rows(&text) {
        if !credential_line(line) {
            clean.push_str(line);
        }
    }
    if let Some(path) = destination {
        let local = match crate::ini::open_regular(path) {
            Ok(mut file) => crate::ini::decode_ansi(&read_backup_ini(&mut file)?)?,
            Err(error) if error.kind() == io::ErrorKind::NotFound => String::new(),
            Err(error) => return Err(error),
        };
        clean = with_local_credentials(&clean, &local);
    }
    if clean == text {
        Ok(bytes.to_vec())
    } else {
        Ok(crate::ini::encode_like(bytes, &clean))
    }
}

/// Stage the file before compression so the live save is only open during the read.
fn add_file(zip: &mut ZipWriter<File>, source: &Path, name: &str, temp: &mut File) -> io::Result<()> {
    if name.split('/').any(|part| sidecar_world(part).is_some()) {
        return Err(io::Error::other("SQLite world sidecars cannot be backed up separately"));
    }
    temp.set_len(0)?;
    temp.rewind()?;
    // Advanced and pre-wipe backups can contain more than the configured map.
    let modified = if has_suffix_ci(name, ".ark") {
        let mut tries = 1;
        loop {
            let error = match copy_world(source, temp, io::copy) {
                Ok(modified) => break modified,
                Err(error) => error,
            };
            if tries == WORLD_TRIES || error.kind() == io::ErrorKind::NotFound {
                return Err(error);
            }
            tries += 1;
            thread::sleep(crate::roots::waits().world_retry_wait);
            temp.set_len(0)?;
            temp.rewind()?;
        }
    } else {
        let mut source = File::open(source)?;
        let modified = source.metadata()?.modified()?;
        if is_ini(Path::new(name)) {
            temp.write_all(&portable_ini(&read_backup_ini(&mut source)?, None)?)?;
        } else {
            io::copy(&mut source, temp)?;
        }
        modified
    };
    if critical_save(name) && temp.metadata()?.len() == 0 {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "the save is empty"));
    }
    temp.rewind()?;
    zip.start_file(name, timed_zip_options(modified)?)?;
    if let Err(error) = io::copy(temp, zip) {
        // Left open, the entry would be finished with what got in, as a shorter file that passes its checksum.
        zip.abort_file()?;
        return Err(error);
    }
    Ok(())
}

/// A save during the copy of the world spoils it, so it is copied again this many times in all.
const WORLD_TRIES: u32 = 3;

/// Use ZIP64 for large worlds and fast compression to limit CPU contention with the server.
fn backup_zip_options<T: zip::write::FileOptionExtension>() -> zip::write::FileOptions<'static, 'static, T> {
    zip::write::FileOptions::default()
        .compression_method(CompressionMethod::Deflated)
        .compression_level(Some(1))
        .large_file(true)
}

fn zip_options() -> SimpleFileOptions {
    backup_zip_options()
}

// DOS ZIP timestamps have two-second precision. This extra field stores signed UTC epoch
// seconds followed by nanoseconds, both little endian, so the destination decides the resolution.
const HUB_MTIME: u16 = 0xa748;

fn timed_zip_options(modified: SystemTime) -> io::Result<FullFileOptions<'static, 'static>> {
    let modified = DateTime::<Utc>::from(modified);
    let local = modified.with_timezone(&Local);
    let dos = u16::try_from(local.year())
        .ok()
        .and_then(|year| {
            zip::DateTime::from_date_and_time(
                year,
                local.month() as u8,
                local.day() as u8,
                local.hour() as u8,
                local.minute() as u8,
                local.second() as u8,
            )
            .ok()
        })
        .unwrap_or_default();
    let mut options: FullFileOptions<'static, 'static> = backup_zip_options().last_modified_time(dos);
    let mut precise = [0; 12];
    precise[..8].copy_from_slice(&modified.timestamp().to_le_bytes());
    precise[8..].copy_from_slice(&modified.timestamp_subsec_nanos().to_le_bytes());
    options.add_extra_field(HUB_MTIME, precise, false)?;
    Ok(options)
}

fn archive_time(seconds: i64, nanos: u32) -> Option<SystemTime> {
    if nanos >= 1_000_000_000 {
        return None;
    }
    let delta = StdDuration::from_secs(seconds.unsigned_abs());
    let whole = if seconds < 0 {
        UNIX_EPOCH.checked_sub(delta)
    } else {
        UNIX_EPOCH.checked_add(delta)
    }?;
    whole.checked_add(StdDuration::from_nanos(u64::from(nanos)))
}

fn entry_modified(entry: &zip::read::ZipFile<'_, File>) -> Option<SystemTime> {
    let bytes = entry.extra_data().unwrap_or_default();
    let mut fields = bytes.as_slice();
    while let Some((header, data)) = fields.split_first_chunk::<4>() {
        let id = u16::from_le_bytes([header[0], header[1]]);
        let size = u16::from_le_bytes([header[2], header[3]]) as usize;
        let Some((data, rest)) = data.split_at_checked(size) else { break };
        if id == HUB_MTIME {
            let time = data
                .split_first_chunk::<8>()
                .and_then(|(seconds, nanos)| archive_time(i64::from_le_bytes(*seconds), u32::from_le_bytes(nanos.try_into().ok()?)));
            if time.is_some() {
                return time;
            }
        }
        fields = rest;
    }
    entry
        .extra_data_fields()
        .find_map(|field| match field {
            ExtraField::Ntfs(field) => {
                let ticks = field.mtime();
                let seconds = (ticks / 10_000_000) as i64 - 11_644_473_600;
                let nanos = (ticks % 10_000_000) as u32 * 100;
                archive_time(seconds, nanos)
            }
            ExtraField::ExtendedTimestamp(field) => {
                let seconds = field.mod_time()? as i32;
                archive_time(i64::from(seconds), 0)
            }
            _ => None,
        })
        .or_else(|| {
            let date = entry.last_modified()?;
            // This is the placeholder in older Hub archives whose source modification time is unknown.
            if date.datepart() == 33 && date.timepart() == 0 {
                return None;
            }
            Local
                .with_ymd_and_hms(
                    date.year().into(),
                    date.month().into(),
                    date.day().into(),
                    date.hour().into(),
                    date.minute().into(),
                    date.second().into(),
                )
                .earliest()
                .map(Into::into)
        })
}

#[cfg(test)]
pub(crate) fn zip_of(
    path: &Path,
    files: impl IntoIterator<Item = (impl AsRef<str>, impl AsRef<[u8]>)>,
    comment: Option<String>,
    options: SimpleFileOptions,
) {
    let mut zip = ZipWriter::new(File::create(path).unwrap());
    if let Some(comment) = comment {
        zip.set_comment(comment).unwrap();
    }
    for (name, bytes) in files {
        zip.start_file(name.as_ref(), options).unwrap();
        zip.write_all(bytes.as_ref()).unwrap();
    }
    zip.finish().unwrap();
}

/// ZipWriter rejects duplicate names, so patch both headers after writing.
#[cfg(test)]
pub(crate) fn duplicate_profile_zip(path: &Path, name: &str) {
    let alias = name.replace(".arkprofile", ".arkprofilX");
    assert_eq!(alias.len(), name.len());
    zip_of(
        path,
        [
            ("TheIsland_WP.ark", b"world".as_slice()),
            (name, b"copy-one".as_slice()),
            (alias.as_str(), b"copy-two".as_slice()),
        ],
        Some("ArkServerHub backup v1 owner=island".into()),
        SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored),
    );
    let mut data = fs::read(path).unwrap();
    let offsets: Vec<_> = data
        .windows(alias.len())
        .enumerate()
        .filter_map(|(i, entry)| (entry == alias.as_bytes()).then_some(i))
        .collect();
    assert_eq!(offsets.len(), 2);
    for offset in offsets {
        data[offset..offset + alias.len()].copy_from_slice(name.as_bytes());
    }
    fs::write(path, data).unwrap();
}

#[cfg(test)]
fn only_world(map: &str) -> Contents {
    Contents {
        map: map.into(),
        advanced: false,
        profiles: false,
        cluster: None,
        settings: Vec::new(),
        mods: Vec::new(),
        save_games: None,
        server: None,
    }
}

/// Older than this, a half-made backup or copy can't belong to a backup still running.
const STALE_PART: StdDuration = StdDuration::from_secs(24 * 60 * 60);
/// Older than this, an empty zip is no backup still being renamed into place.
const STALE_PLACEHOLDER: StdDuration = StdDuration::from_secs(10 * 60);

/// Reads a file name exactly as `create` names files for `map`: `{map}_` (any case), then all of
/// `<stamp>[_Manual]` and `.zip`, `.{n}.part` or `.{n}.copy.tmp`, so `{map}_Event_<stamp>.zip` is
/// not one. Gives the stamp, and whether it is a finished zip rather than a half-made file.
pub fn own_file(name: &str, map: &str) -> Option<(DateTime<Local>, bool)> {
    let rest = name
        .get(map.len()..)
        .filter(|_| name.get(..map.len()).is_some_and(|head| head.eq_ignore_ascii_case(map)))?
        .strip_prefix('_')?;
    let (stem, zip) = match rest.strip_suffix(".zip") {
        Some(stem) => (stem, true),
        None => {
            let staged = rest.strip_suffix(".part").or_else(|| rest.strip_suffix(".copy.tmp"))?;
            let (stem, n) = staged.rsplit_once('.')?;
            (!n.is_empty() && n.bytes().all(|b| b.is_ascii_digit())).then_some((stem, false))?
        }
    };
    let stamp = stem.strip_suffix("_Manual").unwrap_or(stem);
    (stamp.len() == STAMP_LEN).then_some(())?;
    Some((local_time(&Local, parse_stamp(stamp)?)?, zip))
}

/// The time of the newest finished backup zip of `map` in `dir`, manual ones too.
pub fn newest_of_map(dir: &Path, map: &str) -> Option<DateTime<Local>> {
    // An empty zip is no backup, as in `list`: a name taken for one still being renamed, or one a crash left.
    let found = fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.metadata().is_ok_and(|m| m.is_file() && m.len() > 0));
    let names = found.map(|e| e.file_name().to_string_lossy().into_owned());
    names
        .filter_map(|name| own_file(&name, map))
        .filter(|(_, zip)| *zip)
        .map(|(at, _)| at)
        .max()
}

/// The folder set to hold a cluster's data, from that cluster's own `<base>\clusters\<id>`.
fn cluster_base(folder: &Path) -> Option<&Path> {
    folder.parent()?.parent()
}

/// Whether a folder walk's `error` only says the folder itself isn't there (`absent`), and not that
/// something inside it went missing.
fn missing_root_only(absent: bool, error: &io::Error) -> bool {
    absent && error.kind() == io::ErrorKind::NotFound
}

/// Deletes the half-made files earlier backups of `map` left in `folder`, once older than
/// STALE_PART. Earlier versions left the copies read-only. Links and folders are never followed.
fn remove_stale_parts(folder: &Path, map: &str, now: std::time::SystemTime) -> usize {
    let stale = |path: &Path| {
        let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        // A finished name only counts when empty: the place a backup took for its name and a crash left.
        let incomplete = || own_file(&name, &incomplete_of(map));
        let Some((_, zip)) = own_file(&name, map).or_else(incomplete) else {
            return false;
        };
        let limit = if zip { STALE_PLACEHOLDER } else { STALE_PART };
        fs::symlink_metadata(path).is_ok_and(|m| {
            m.is_file()
                && !crate::paths::is_reparse(&m)
                && (!zip || m.len() == 0)
                && m.modified().is_ok_and(|at| now.duration_since(at).is_ok_and(|age| age > limit))
        })
    };
    let found = fs::read_dir(folder).into_iter().flatten().flatten().map(|e| e.path());
    found
        .filter(|path| stale(path))
        .filter(|path| {
            #[cfg(windows)]
            if let Some(meta) = fs::symlink_metadata(path).ok().filter(|meta| meta.is_file()) {
                let mut permissions = meta.permissions();
                #[allow(clippy::permissions_set_readonly_false)] // Windows only: this just clears the read-only attribute
                permissions.set_readonly(false);
                let _ = fs::set_permissions(path, permissions);
            }
            fs::remove_file(path).is_ok()
        })
        .count()
}

/// Marks the name of a backup some files are missing from, after the map: `{map}_Incomplete_<stamp>[_Manual].zip`.
const INCOMPLETE: &str = "Incomplete_";

/// The start of an incomplete backup's name, which `own_file` reads as a map's.
fn incomplete_of(map: &str) -> String {
    format!("{map}_{}", INCOMPLETE.trim_end_matches('_'))
}

/// Whether a backup is named as one some files are missing from: the mark sits exactly between a
/// map and the stamp. `map` is the server's map now, so its own whole backups never count even when
/// its name ends in the mark, while one left by a map used before still does.
pub fn is_incomplete(path: &Path, map: &str) -> bool {
    let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let marked = |of: &str| own_file(&name, &incomplete_of(of)).is_some_and(|(_, zip)| zip);
    if marked(map) {
        return true;
    }
    if own_file(&name, map).is_some() {
        return false;
    }
    name.rsplit_once(&format!("_{INCOMPLETE}"))
        .is_some_and(|(other, _)| !other.is_empty() && marked(other))
}

/// `create_made` for an ordinary backup, giving its path and the files that couldn't be copied.
#[cfg(test)]
pub fn create(saves: &Path, folder: &Path, manual: bool, what: &Contents) -> io::Result<(PathBuf, Vec<String>)> {
    create_made(saves, folder, manual, what, false).map(|made| (made.path, made.failed))
}

/// A backup just made: where it is, the files that couldn't be copied, the files of the saves it
/// holds, and the links and junctions it left out.
pub struct Made {
    pub path: PathBuf,
    pub failed: Vec<String>,
    pub archived: Vec<PathBuf>,
    pub links: Vec<PathBuf>,
}

/// Zips the saves into a new timestamped backup. Any files that couldn't be copied are given each as
/// `name: reason`. With any, the name says it is incomplete, so it never passes for a whole one.
/// `everything` is the backup before a wipe: every file of the saves goes in, and `archived` lists
/// them, so the wipe deletes only what the backup holds.
#[cfg(test)]
pub fn create_made(saves: &Path, folder: &Path, manual: bool, what: &Contents, everything: bool) -> io::Result<Made> {
    create_made_owned(saves, folder, manual, what, everything, "")
}

const BACKUP_OWNER: &[u8] = b"ArkServerHub backup v1 owner=";

/// On Linux the backup folder's root must check out first, and a folder no recorded root holds is recorded after.
pub fn create_made_owned(saves: &Path, folder: &Path, manual: bool, what: &Contents, everything: bool, owner: &str) -> io::Result<Made> {
    crate::paths::host::within_backup_root(folder, true, || create_made_in(saves, folder, manual, what, everything, owner))
}

fn create_made_in(saves: &Path, folder: &Path, manual: bool, what: &Contents, everything: bool, owner: &str) -> io::Result<Made> {
    let _low = crate::process::background();
    fs::create_dir_all(folder)?;
    let out = fs::canonicalize(folder)?;
    remove_stale_parts(folder, &what.map, std::time::SystemTime::now());
    wait_for_save(saves)?;
    let started = Local::now();
    let suffix = if manual { "_Manual" } else { "" };
    let name = |mark: &str, at: DateTime<Local>| folder.join(format!("{}_{mark}{}{suffix}.zip", what.map, at.format(STAMP)));
    let target = name("", started);
    let (partial, copy, archive, mut scratch) =
        backup_scratch(&target, (0..128).map(|_| NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)))?;
    // Renaming last means a failed backup never looks like a finished one, nor an incomplete one like a whole one.
    let made = write_backup(saves, what, archive, &mut scratch, everything, &out, owner).and_then(|(failed, archived, links)| {
        // Read back before it gets a backup's name, so one whose world can't be restored never
        // passes for whole, nor pushes out an older one that can.
        world_reads_back(&partial, &what.map)?;
        let mark = if failed.is_empty() { "" } else { INCOMPLETE };
        Ok(Made {
            path: rename_to_free(&partial, started, |at| name(mark, at))?,
            failed,
            archived,
            links,
        })
    });
    drop(scratch);
    let _ = fs::remove_file(&copy);
    // A full disk or a failed swap must not leave a world-sized half archive behind.
    if made.is_err() {
        let _ = fs::remove_file(&partial);
    }
    made
}

/// Reads the map's world in a written zip through to its end, which checks it against the checksum
/// stored with it, so a backup is only named once its world can come back as it went in.
fn world_reads_back(zip: &Path, map: &str) -> io::Result<()> {
    let mut archive = open_zip(zip)?;
    let world = format!("{map}.ark");
    let name = zip_names(&archive)?
        .into_iter()
        .find(|n| n.eq_ignore_ascii_case(&world))
        .map(std::borrow::Cow::into_owned)
        .ok_or_else(|| io::Error::other(format!("{world} is missing from the backup")))?;
    let mut entry = archive.by_name(&name)?;
    let read = io::copy(&mut entry, &mut io::sink())
        .map_err(|e| io::Error::new(e.kind(), format!("{world} doesn't read back from the backup: {e}")))?;
    if read != entry.size() {
        return Err(io::Error::other(format!("{world} doesn't read back whole from the backup")));
    }
    Ok(())
}

/// Numbers half-made files, so two backups started in the same second never write into one.
static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

fn backup_scratch(target: &Path, unique: impl IntoIterator<Item = u64>) -> io::Result<(PathBuf, PathBuf, File, File)> {
    fn occupied(path: &Path, error: &io::Error) -> bool {
        error.kind() == io::ErrorKind::AlreadyExists
            || (error.kind() == io::ErrorKind::PermissionDenied && fs::symlink_metadata(path).is_ok())
    }
    for unique in unique {
        let partial = target.with_extension(format!("{unique}.part"));
        let copy = target.with_extension(format!("{unique}.copy.tmp"));
        let archive = match File::create_new(&partial) {
            Ok(file) => file,
            Err(error) if occupied(&partial, &error) => continue,
            Err(error) => return Err(error),
        };
        match File::options().read(true).write(true).create_new(true).open(&copy) {
            Ok(scratch) => return Ok((partial, copy, archive, scratch)),
            Err(error) => {
                drop(archive);
                let _ = fs::remove_file(&partial);
                if !occupied(&copy, &error) {
                    return Err(error);
                }
            }
        }
    }
    Err(io::Error::new(io::ErrorKind::AlreadyExists, "no free backup staging names"))
}

/// Renames the finished `part` to the name `name` gives the first time from `at` on, a second
/// apart, that no file holds yet, so a backup never replaces another made in the same second. The
/// name is taken by creating it empty, which only one backup can do, so none waits on another.
fn rename_to_free(part: &Path, at: DateTime<Local>, name: impl Fn(DateTime<Local>) -> PathBuf) -> io::Result<PathBuf> {
    let mut at = at;
    let path = loop {
        let path = name(at);
        match File::create_new(&path) {
            Ok(_) => break path,
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => at += Duration::seconds(1),
            Err(error) => return Err(error),
        }
    };
    if let Err(error) = fs::rename(part, &path) {
        let _ = fs::remove_file(&path);
        return Err(error);
    }
    Ok(path)
}

/// Where a backup keeps a file from the top of the saves whose name is one it uses itself.
const TOP_OF_SAVES: &str = "SavesTopFolder/";

/// Names at the top of a backup that mean the settings files or the mod list, never a file of the saves.
fn reserved_name(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    !name.contains('/')
        && (name.ends_with(".mods") || ["game.ini", "gameusersettings.ini", "usergamesettings.ini"].contains(&name.as_str()))
}

/// The name a file of the saves has in a backup.
fn entry_name(saves: &Path, path: &Path) -> String {
    let name = path.strip_prefix(saves).unwrap_or(path).to_string_lossy().replace('\\', "/");
    if reserved_name(&name) {
        format!("{TOP_OF_SAVES}{name}")
    } else {
        name
    }
}

/// Writes the backup into `partial`, and gives the files that couldn't be copied, the files of the
/// saves that went in and the links left out. `out` is the real path of the folder the backup is written to.
fn write_backup(
    saves: &Path,
    what: &Contents,
    archive: File,
    copy: &mut File,
    everything: bool,
    out: &Path,
    owner: &str,
) -> io::Result<(Vec<String>, Vec<PathBuf>, Vec<PathBuf>)> {
    let mut zip = ZipWriter::new(archive);
    if !owner.is_empty() {
        zip.set_comment(format!("{}{}", String::from_utf8_lossy(BACKUP_OWNER), owner))?;
    }
    let options = zip_options();
    let mut failed = Vec::new();
    let mut archived = Vec::new();
    let mut links = Vec::new();
    let mut has_world = false;
    // Why a world that was there couldn't be copied, so that isn't reported as no world at all.
    let mut world_error = None;
    // Only the server's own world at the top of the saves counts: not a stray `.ark` in a folder
    // below, nor another map's world beside it, which a backup without this one's mustn't pass for whole.
    let own_world = format!("{}.ark", what.map);
    for path in pick_files(saves, what, everything, Some(out), &mut links)? {
        let name = entry_name(saves, &path);
        let world = name.eq_ignore_ascii_case(&own_world);
        match add_file(&mut zip, &path, &name, copy) {
            // An empty file is not a world worth pushing older backups out for.
            Ok(()) => {
                has_world |= world && copy.metadata().is_ok_and(|m| m.len() > 0);
                archived.push(path);
            }
            Err(error) => {
                if world {
                    world_error = Some(io::Error::new(error.kind(), format!("{name}: {error}")));
                }
                failed.push(format!("{name}: {error}"));
            }
        }
    }
    // A backup without a world must never push out older ones that have it.
    if !has_world {
        return Err(world_error.unwrap_or_else(|| io::Error::other(format!("the world, {own_world}, was not found or is empty"))));
    }
    if !what.mods.is_empty() {
        let ids: Vec<String> = what.mods.iter().map(u64::to_string).collect();
        zip.start_file(format!("{}.mods", what.map), options)?;
        zip.write_all(ids.join("\n").as_bytes())?;
    }
    if let Some(text) = &what.server {
        zip.start_file(SETTINGS_FILE, options)?;
        zip.write_all(text.as_bytes())?;
    } else if !owner.is_empty() && !what.settings.is_empty() {
        failed.push(format!("{SETTINGS_FILE}: the server setup could not be captured"));
    }
    for (name, path) in &what.settings {
        match fs::symlink_metadata(path) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => {
                failed.push(format!("{name}: {error}"));
                continue;
            }
            Ok(meta) if !meta.is_file() => {
                failed.push(format!("{name}: expected a regular file"));
                continue;
            }
            Ok(_) => {}
        }
        if let Err(error) = add_file(&mut zip, path, name, copy) {
            failed.push(format!("{name}: {error}"));
        }
    }
    add_folders(&mut zip, what, copy, out, &mut failed, &mut links);
    zip.finish()?.sync_all()?;
    Ok((failed, archived, links))
}

/// Adds the cluster's folder and the mods' SaveGames, when the backup has them. What a whole backup needs and couldn't
/// get goes in `failed`.
fn add_folders(
    zip: &mut ZipWriter<File>,
    what: &Contents,
    copy: &mut File,
    out: &Path,
    failed: &mut Vec<String>,
    links: &mut Vec<PathBuf>,
) {
    let mut folders: Vec<(String, &PathBuf, bool)> = Vec::new();
    if let Some((id, folder)) = &what.cluster {
        let named_ok = !folder
            .parent()
            .and_then(Path::file_name)
            .is_some_and(|parent| parent.eq_ignore_ascii_case("clusters"))
            || folder
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.eq_ignore_ascii_case(id));
        let valid = crate::launch::valid_cluster_id(id)
            && !crate::paths::host::refused(folder)
            && named_ok
            && folder.parent().is_some_and(|parent| {
                crate::paths::ensure_inside(folder, parent).is_ok() && crate::paths::reject_reparse_beneath(folder, parent).is_ok()
            });
        if valid {
            folders.push((format!("clusters/{id}"), folder, true));
        } else {
            failed.push(format!("clusters/{id}/: unsafe cluster ID or folder"));
        }
    }
    // Keep the world even when mod data is locked, but protect older complete backups.
    if let Some(folder) = &what.save_games {
        folders.push((SAVE_GAMES.to_string(), folder, false));
    }
    for (prefix, folder, cluster) in folders {
        let mut files = Vec::new();
        let absent = matches!(fs::symlink_metadata(folder), Err(e) if e.kind() == io::ErrorKind::NotFound);
        // A backup folder chosen inside one of these must not take earlier backups, or itself, in.
        match walk(folder, Some(out), &mut files, links) {
            Ok(()) => {
                for path in files {
                    let relative = path.strip_prefix(folder).unwrap_or(&path).to_string_lossy().replace('\\', "/");
                    let name = format!("{prefix}/{relative}");
                    if let Err(error) = add_file(zip, &path, &name, copy) {
                        failed.push(format!("{name}: {error}"));
                    }
                }
            }
            // A folder that can't be read, or that loses a part while being read, is missing from the
            // backup, which mustn't pass for complete. An unused SaveGames or cluster folder
            // simply isn't there: the game makes `clusters\<id>` at the first upload, so its absence
            // can't be told from a cluster with nothing in it yet. The folder set to hold it can: one
            // that's gone (a drive not plugged in, a moved share) makes the backup incomplete, and is
            // decided here, before the backup gets its name.
            Err(error) if !missing_root_only(absent, &error) => failed.push(format!("{prefix}/: {error}")),
            Err(_) if cluster && cluster_base(folder).is_some_and(|base| !base.is_dir()) => {
                let base = cluster_base(folder).unwrap_or(folder);
                failed.push(format!("{prefix}/: its folder {} isn't there", base.display()));
            }
            Err(_) => {}
        }
    }
}

/// Reads `backup` back and checks each of `files`, from the saves, is in it just as it is on disk
/// now, by size and checksum, before a wipe deletes them. A file already gone has nothing left to lose.
pub fn verify_archived(backup: &Path, saves: &Path, files: &[PathBuf]) -> io::Result<()> {
    let mut zip = open_zip(backup)?;
    for path in files {
        let mut file = match File::open(path) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        };
        let name = entry_name(saves, path);
        let mut entry = zip
            .by_name(&name)
            .map_err(|_| io::Error::other(format!("{name} is missing from the backup")))?;
        // Read to its end, which checks what is stored against its checksum.
        io::copy(&mut entry, &mut io::sink())
            .map_err(|e| io::Error::new(e.kind(), format!("{name} doesn't read back from the backup: {e}")))?;
        let (size, crc) = (entry.size(), entry.crc32());
        // A rewrite of the same length since it was zipped changes the checksum, if not the size.
        if file.metadata()?.len() != size || checksum(&mut file)? != crc {
            // A sanitized copy cannot recover every byte. Never compare against a
            // sanitized version of the live file to permit a destructive wipe.
            if is_ini(path) {
                file.rewind()?;
                let original = read_backup_ini(&mut file)?;
                if portable_ini(&original, None)? != original {
                    return Err(io::Error::other(format!(
                        "{name} contains credentials excluded from the backup. Move the original to a private location before wiping."
                    )));
                }
            }
            return Err(io::Error::other(format!("{name} changed after it was backed up")));
        }
    }
    Ok(())
}

/// The size and checksum each of `files`, from the saves, has in `backup`, read from its directory,
/// for `remove_if_unchanged`.
pub fn archived_sums(backup: &Path, saves: &Path, files: &[PathBuf]) -> io::Result<HashMap<PathBuf, (u64, u32)>> {
    let mut zip = open_zip(backup)?;
    let mut sums = HashMap::new();
    for path in files {
        let name = entry_name(saves, path);
        let entry = zip
            .by_name(&name)
            .map_err(|_| io::Error::other(format!("{name} is missing from the backup")))?;
        sums.insert(path.clone(), (entry.size(), entry.crc32()));
    }
    Ok(sums)
}

#[cfg(windows)]
#[link(name = "kernel32")]
extern "system" {
    fn SetFileInformationByHandle(file: *mut std::ffi::c_void, class: i32, info: *const std::ffi::c_void, size: u32) -> i32;
}

/// Deletes `path` only while it is still the file a backup holds at `size` and `crc`. It is opened
/// once, letting nobody else write, rename or delete it, checked through that handle, and marked for
/// deleting through the same handle, so a file put in its place meanwhile is never the one deleted.
/// Returns false when it changed, or became a link, and so stays. One already gone counts as deleted.
#[cfg(windows)]
pub fn remove_if_unchanged(path: &Path, size: u64, crc: u32) -> io::Result<bool> {
    remove_through_handle(path, size, crc, true)
}

/// Deletes `path` only while it is still the file a backup holds at `size` and `crc`. It is opened
/// once without following a link, checked through that descriptor, and unlinked under a write lease
/// that proves no other program has it open, once its name is checked again. Returns false when it
/// changed, is a link or not a regular file, or has another name too. One already gone counts as
/// deleted. A file another program has open is the error "file in use", and stays.
/// The lease check misses a same-size rewrite within one timestamp tick, so the caller first makes
/// sure the game is stopped.
#[cfg(target_os = "linux")]
pub fn remove_if_unchanged(path: &Path, size: u64, crc: u32) -> io::Result<bool> {
    use std::os::fd::AsFd;
    use std::os::unix::fs::MetadataExt;
    let (dir, name) = match crate::linux::fs::open_parent(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(true),
        other => other?,
    };
    let mut file = match crate::linux::fs::open_regular(dir.as_fd(), Path::new(name)) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(true),
        // A link put in its place is never followed, and kept, as is a FIFO or other non-file.
        Err(_) if crate::linux::fs::stat_at(dir.as_fd(), name).is_ok_and(|stat| stat.st_mode & libc::S_IFMT != libc::S_IFREG) => {
            return Ok(false)
        }
        Err(error) => return Err(error),
    };
    let before = file.metadata()?;
    if before.len() != size || before.nlink() != 1 || checksum(&mut file)? != crc {
        return Ok(false);
    }
    match crate::linux::lease::unlink_file(dir.as_fd(), name, file, &before) {
        Ok(()) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(true),
        // Changed since it was checked, or its name now leads elsewhere.
        Err(error) if error.kind() == io::ErrorKind::Other => Ok(false),
        Err(error) => Err(error),
    }
}

/// Refused where no descriptor-based check exists.
#[cfg(not(any(windows, target_os = "linux")))]
pub fn remove_if_unchanged(_path: &Path, _size: u64, _crc: u32) -> io::Result<bool> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "Removing a save only while it still matches its backup isn't available on Linux yet",
    ))
}

/// The FILE_BASIC_INFO that SetFileInformationByHandle takes: four times, where 0 leaves one as it
/// is, then the attributes, padded by `repr(C)` to 40 bytes.
#[cfg(windows)]
#[repr(C)]
struct BasicInfo {
    times: [i64; 4],
    attributes: u32,
}

/// As `remove_if_unchanged`. `extended` is false only to try, in tests, the older request that
/// file systems without the newer one (FAT, exFAT, some shares) get.
#[cfg(windows)]
fn remove_through_handle(path: &Path, size: u64, crc: u32, extended: bool) -> io::Result<bool> {
    use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
    use std::os::windows::io::AsRawHandle;
    const GENERIC_READ: u32 = 0x8000_0000;
    const DELETE: u32 = 0x0001_0000;
    const FILE_WRITE_ATTRIBUTES: u32 = 0x100;
    const FILE_SHARE_READ: u32 = 1;
    const FILE_BASIC_INFO: i32 = 0;
    const FILE_DISPOSITION_INFO: i32 = 4;
    const FILE_DISPOSITION_INFO_EX: i32 = 21;
    const FLAG_DELETE: u32 = 1;
    const FLAG_IGNORE_READONLY: u32 = 0x10;
    const READ_ONLY: u32 = 1;
    const NORMAL: u32 = 0x80;
    let open = |access: u32| {
        fs::OpenOptions::new()
            .access_mode(access)
            .share_mode(FILE_SHARE_READ)
            .custom_flags(crate::paths::OPEN_REPARSE_POINT)
            .open(path)
    };
    // Changing the attributes is only needed for a read-only save where the newer request isn't known.
    let opened = match open(GENERIC_READ | DELETE | FILE_WRITE_ATTRIBUTES) {
        Err(error) if error.kind() == io::ErrorKind::PermissionDenied => open(GENERIC_READ | DELETE),
        other => other,
    };
    let mut file = match opened {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(true),
        Err(error) => return Err(error),
    };
    let meta = file.metadata()?;
    // A link put in its place is opened as the link, never followed, and kept.
    if crate::paths::is_reparse(&meta) || !meta.is_file() || meta.len() != size || checksum(&mut file)? != crc {
        return Ok(false);
    }
    let handle = file.as_raw_handle();
    // Read-only saves go too, as deleting by name did; older Windows only knows the plain request.
    let flags: u32 = FLAG_DELETE | FLAG_IGNORE_READONLY;
    let attributes = meta.file_attributes();
    let basic = |attributes: u32| BasicInfo { times: [0; 4], attributes };
    // SAFETY: for each call below, the handle stays open for the call, and each buffer is the layout
    // its class takes: FILE_DISPOSITION_INFO_EX one u32, FILE_DISPOSITION_INFO one byte, and
    // FILE_BASIC_INFO four i64 and a u32, 40 bytes with its padding.
    let set = |class: i32, info: *const std::ffi::c_void, size: usize| unsafe {
        SetFileInformationByHandle(handle, class, info, size as u32) != 0
    };
    let mut marked = extended && set(FILE_DISPOSITION_INFO_EX, std::ptr::from_ref(&flags).cast(), 4);
    if !marked {
        // The plain request refuses a read-only file, so the mark is taken off first, through this
        // same handle. Attributes of 0 would mean "leave them", so a file with none left is normal.
        let cleared = attributes & !READ_ONLY;
        let unlocked = attributes & READ_ONLY == 0
            || set(
                FILE_BASIC_INFO,
                std::ptr::from_ref(&basic(if cleared == 0 { NORMAL } else { cleared })).cast(),
                std::mem::size_of::<BasicInfo>(),
            );
        marked = unlocked && set(FILE_DISPOSITION_INFO, std::ptr::from_ref(&1u8).cast(), 1);
        if !marked {
            let error = io::Error::last_os_error();
            // A file that stays is left read-only, as it was.
            if attributes & READ_ONLY != 0 {
                set(
                    FILE_BASIC_INFO,
                    std::ptr::from_ref(&basic(attributes)).cast(),
                    std::mem::size_of::<BasicInfo>(),
                );
            }
            return Err(error);
        }
    }
    // The file goes when this, the last handle, closes.
    drop(file);
    Ok(true)
}

/// The zip format's CRC-32 of everything `file` holds from where it is read.
fn checksum(file: &mut File) -> io::Result<u32> {
    let mut hasher = crc32fast::Hasher::new();
    let mut buffer = vec![0; 1 << 20];
    loop {
        match io::Read::read(file, &mut buffer)? {
            0 => return Ok(hasher.finalize()),
            read => hasher.update(&buffer[..read]),
        }
    }
}

/// Whether `dir` holds any backup `move_all` would move: world, settings, player profile or import.
pub fn has_backups(dir: &Path) -> bool {
    !list(dir).is_empty()
        || !list_settings(&dir.join(SETTINGS_FOLDER)).is_empty()
        || !list_players(&dir.join(PLAYER_FOLDER)).is_empty()
        || !list_imports(&dir.join(IMPORT_FOLDER)).is_empty()
}

/// The finished `Import_<stamp>.zip` and `Plugins_<stamp>.zip` backups in `folder`.
fn list_imports(folder: &Path) -> Vec<PathBuf> {
    let found = fs::read_dir(folder).into_iter().flatten().flatten().map(|e| e.path());
    found
        .filter(|p| is_import(p) && fs::symlink_metadata(p).is_ok_and(|m| m.is_file() && !crate::paths::is_reparse(&m)))
        .collect()
}

fn is_import(path: &Path) -> bool {
    kept_zip(path) && is_archive(path)
}

/// Moves every backup to a new folder, copying when that folder is on another drive. The settings and
/// player profile backups kept in their own folders inside it go too, or they would vanish from the list.
/// On Linux the roots of both folders must check out before and after, as with a backup disk that
/// isn't mounted nothing may be moved, and a `to` no recorded root holds is recorded after.
pub fn move_all(from: &Path, to: &Path) -> io::Result<usize> {
    crate::paths::host::within_backup_root(from, false, || {
        crate::paths::host::within_backup_root(to, true, || move_all_now(from, to))
    })
}

fn move_all_now(from: &Path, to: &Path) -> io::Result<usize> {
    let [root, settings, players, imports] = read_move_sources(from)?;
    // Prove all source folders can be read before publishing or removing any file.
    fs::create_dir_all(to)?;
    let mut moved = move_files(root.into_iter().filter(|p| stamp_of(p).is_some()).collect(), to, false)?;
    let settings = settings
        .into_iter()
        .filter(|p| stamp_of(p).is_some() && is_settings_backup(p))
        .collect();
    moved += move_files(settings, &to.join(SETTINGS_FOLDER), true)?;
    let players = players.into_iter().filter(|p| parse_player_zip(p).is_some()).collect();
    moved += move_files(players, &to.join(PLAYER_FOLDER), false)?;
    moved += move_files(
        imports.into_iter().filter(|p| is_import(p)).collect(),
        &to.join(IMPORT_FOLDER),
        false,
    )?;
    Ok(moved)
}

pub(crate) fn check_move_source(from: &Path) -> io::Result<()> {
    read_move_sources(from).map(|_| ())
}

fn read_move_sources(from: &Path) -> io::Result<[Vec<PathBuf>; 4]> {
    // Linux's `reachable` refuses the folders inside one not made yet, and there are none to read.
    let not_made = cfg!(not(windows)) && fs::symlink_metadata(from).is_err();
    let root = move_inputs(from)?;
    if not_made {
        return Ok([root, Vec::new(), Vec::new(), Vec::new()]);
    }
    let read = |sub| move_inputs(&from.join(sub));
    Ok([root, read(SETTINGS_FOLDER)?, read(PLAYER_FOLDER)?, read(IMPORT_FOLDER)?])
}

fn move_inputs(dir: &Path) -> io::Result<Vec<PathBuf>> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error)
            if error.kind() == io::ErrorKind::NotFound
                && matches!(fs::symlink_metadata(dir), Err(e) if e.kind() == io::ErrorKind::NotFound)
                && crate::paths::resolve(dir).is_ok()
                && crate::paths::reachable(dir) =>
        {
            return Ok(Vec::new())
        }
        Err(error) => return Err(error),
    };
    let mut files = Vec::new();
    for entry in entries {
        let entry = entry?;
        let meta = entry.metadata()?;
        if meta.is_file() && meta.len() > 0 {
            files.push(entry.path());
        }
    }
    Ok(files)
}

/// Never replace an archive that appeared after preflight, including when the
/// final operation publishes a copy across volumes. Only an orphan note may be replaced.
fn move_one(path: &Path, target: &Path, replace_note: bool) -> io::Result<()> {
    let publish = |source: &Path| {
        if replace_note {
            fs::rename(source, target)
        } else {
            crate::paths::rename_new(source, target)
        }
    };
    if let Err(error) = publish(path) {
        if error.kind() == io::ErrorKind::AlreadyExists {
            return Err(error);
        }
        // A copy cut short must never sit under a backup's name, or it could be picked for a restore.
        // Numbered as a backup's own half-made file is, so one a crash leaves is cleared like those.
        let part = target.with_extension(format!("{}.part", NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)));
        let mut file = private_backup_file(&part)?;
        let copied = crate::ini::open_regular(path)
            .and_then(|mut source| io::copy(&mut source, &mut file))
            .and_then(|_| file.sync_all());
        drop(file);
        if let Err(error) = copied.and_then(|()| publish(&part)) {
            let _ = fs::remove_file(&part);
            return Err(error);
        }
        fs::remove_file(path)?;
    }
    Ok(())
}

/// Whether `target` is another file holding just what `path` does, as a move leaves them when it
/// copied `path` but couldn't delete it. One file under two names is not.
fn already_copied(path: &Path, target: &Path) -> io::Result<bool> {
    let (mut a, mut b) = (File::open(path)?, File::open(target)?);
    let (Ok(one), Ok(other)) = (crate::paths::FileId::of(&a), crate::paths::FileId::of(&b)) else {
        return Ok(false);
    };
    if one == other || a.metadata()?.len() != b.metadata()?.len() {
        return Ok(false);
    }
    // Removing the source requires exact equality, even for a CRC32 collision.
    let (mut left, mut right) = (vec![0; 65536], vec![0; 65536]);
    loop {
        let n = a.read(&mut left)?;
        if n == 0 {
            return Ok(b.read(&mut right[..1])? == 0);
        }
        b.read_exact(&mut right[..n])?;
        if left[..n] != right[..n] {
            return Ok(false);
        }
    }
}

/// `notes` moves each settings backup's queue note with it, as the edits in it belong to that backup alone.
fn move_files(files: Vec<PathBuf>, to: &Path, notes: bool) -> io::Result<usize> {
    if files.is_empty() {
        return Ok(0);
    }
    fs::create_dir_all(to)?;
    let mut moved = 0;
    for path in files {
        let Some(name) = path.file_name() else { continue };
        let target = to.join(name);
        let copied = target.try_exists()?;
        if copied && !already_copied(&path, &target)? {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                format!(
                    "A backup named {} already exists in {}. Both copies were kept.",
                    name.to_string_lossy(),
                    to.display()
                ),
            ));
        }
        // The note first, so a backup is never left in the new folder without the edits that go with it.
        let (note, new_note) = (settings_queue_note(&path), settings_queue_note(&target));
        let move_note = notes && note.is_file();
        let drop_orphan = notes && !copied && !move_note && new_note.is_file();
        if move_note || drop_orphan {
            if let Err(error) = crate::config::QueuedEdits::protect_foreign_note(&new_note) {
                if !move_note || fs::read(&note)? != fs::read(&new_note)? {
                    return Err(error);
                }
            }
        }
        if move_note {
            move_one(&note, &new_note, new_note.try_exists()?)?;
        } else if drop_orphan {
            // A note there with no backup of its own is an orphan, and would attach unrelated edits to this one.
            fs::remove_file(&new_note)?;
        }
        if let Err(error) = if copied {
            fs::remove_file(&path)
        } else {
            move_one(&path, &target, false)
        } {
            if move_note && new_note.is_file() {
                let _ = move_one(&new_note, &note, false);
            }
            return Err(error);
        }
        moved += 1;
    }
    Ok(moved)
}

/// Backups of the files a copy into the server replaced live in this folder inside its backup
/// folder, apart from the world backups, which they can't be restored as.
pub const IMPORT_FOLDER: &str = "ImportBackups";

pub(crate) const PLUGIN_RECOVERY_WARNING: &str =
    "Plugin files are backed up unchanged. The recovery ZIP in ImportBackups can contain passwords and API keys. Keep it private.";

/// Zips `files`, each named by its path below `root`, into a new `Import_<stamp>.zip` in the
/// import folder inside `folder`, before a copy replaces them. A file that can't be read fails it
/// all, and the finished zip is read back to check every file is in it before it gets its name.
pub fn create_import(root: &Path, files: &[PathBuf], folder: &Path, keep: usize) -> io::Result<PathBuf> {
    crate::paths::host::within_backup_root(folder, true, || {
        let made = zip_kept(root, files, folder, IMPORT_NAME)?;
        prune_imports(&folder.join(IMPORT_FOLDER), &made, keep);
        Ok(made)
    })
}

/// As `create_import`, for what a removed Server API's plugins kept. Under a name of its own, so the imports'
/// pruning never takes one.
pub fn create_plugins(root: &Path, files: &[PathBuf], folder: &Path) -> io::Result<PathBuf> {
    crate::paths::host::within_backup_root(folder, true, || zip_kept(root, files, folder, PLUGINS_NAME))
}

const IMPORT_NAME: &str = "Import_";
const PLUGINS_NAME: &str = "Plugins_";

/// A zip in the import folder, in either name.
fn kept_zip(path: &Path) -> bool {
    path.file_name()
        .is_some_and(|n| [IMPORT_NAME, PLUGINS_NAME].iter().any(|name| n.to_string_lossy().starts_with(name)))
}

#[cfg(windows)]
pub(crate) mod private_archive;

/// Exclusively create a private recovery artifact or plugin manifest.
pub(crate) fn protected_file(path: &Path) -> io::Result<File> {
    #[cfg(windows)]
    {
        private_archive::create(path)
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        File::options().read(true).write(true).create_new(true).mode(0o600).open(path)
    }
}

fn private_backup_file(path: &Path) -> io::Result<File> {
    // Cross-volume moves use the same numbered .part names as new archives.
    #[cfg(windows)]
    if kept_zip(path) {
        return private_archive::create(path);
    }
    let mut options = File::options();
    options.create_new(true).read(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.open(path)
}

fn private_backup_scratch(target: &Path, unique: impl IntoIterator<Item = u64>) -> io::Result<(PathBuf, File)> {
    for unique in unique {
        let partial = target.with_extension(format!("{unique}.part"));
        match private_backup_file(&partial) {
            Ok(file) => return Ok((partial, file)),
            Err(error)
                if error.kind() == io::ErrorKind::AlreadyExists
                    || (error.kind() == io::ErrorKind::PermissionDenied && fs::symlink_metadata(&partial).is_ok()) =>
            {
                continue;
            }
            Err(error) => return Err(error),
        }
    }
    Err(io::Error::new(io::ErrorKind::AlreadyExists, "no free import staging names"))
}

fn zip_kept(root: &Path, files: &[PathBuf], folder: &Path, start: &str) -> io::Result<PathBuf> {
    let _low = crate::process::background();
    let imports = folder.join(IMPORT_FOLDER);
    crate::paths::ensure_inside(&imports, folder)?;
    let folder = imports;
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(&folder)?;
    let meta = fs::symlink_metadata(&folder)?;
    if !meta.is_dir() || crate::paths::is_reparse(&meta) {
        return Err(io::Error::other("ImportBackups must be a real directory, not a link"));
    }
    remove_stale_import_parts(&folder, std::time::SystemTime::now());
    let started = Local::now();
    let name = |at: DateTime<Local>| folder.join(format!("{start}{}.zip", at.format(STAMP)));
    let target = name(started);
    let (partial, file) = private_backup_scratch(&target, (0..128).map(|_| NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)))?;
    let made = write_import(root, files, file, start == IMPORT_NAME).and_then(|()| rename_to_free(&partial, started, name));
    if made.is_err() {
        let _ = fs::remove_file(&partial);
    }
    made
}

/// How many import backups a server keeps, as each can hold a whole world.
pub const IMPORT_KEEP: usize = 3;

/// Deletes the half-made import zips a copy that died left, once untouched for STALE_PLACEHOLDER, so
/// never one still being written.
fn remove_stale_import_parts(folder: &Path, now: std::time::SystemTime) -> usize {
    let stale = |path: &Path| {
        let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        kept_zip(path)
            && name.ends_with(".part")
            && fs::symlink_metadata(path).is_ok_and(|m| {
                m.is_file()
                    && m.modified()
                        .is_ok_and(|at| now.duration_since(at).is_ok_and(|age| age > STALE_PLACEHOLDER))
            })
    };
    let found = fs::read_dir(folder).into_iter().flatten().flatten().map(|e| e.path());
    found
        .filter(|path| stale(path))
        .filter(|path| fs::remove_file(path).is_ok())
        .count()
}

/// Keeps the newest `keep` import backups by the time in their names. `made` always stays and counts.
fn prune_imports(folder: &Path, made: &Path, keep: usize) -> usize {
    let stamp = |path: &Path| parse_stamp(path.file_name()?.to_str()?.strip_prefix("Import_")?.strip_suffix(".zip")?);
    let mut found: Vec<_> = list_imports(folder)
        .into_iter()
        .filter(|p| p != made && fs::metadata(p).is_ok_and(|m| m.len() > 0))
        .filter_map(|p| Some((stamp(&p)?, p)))
        .collect();
    found.sort_by_key(|file| std::cmp::Reverse(file.0));
    found
        .into_iter()
        .skip(keep.max(1) - 1)
        .filter(|(_, path)| fs::remove_file(path).is_ok())
        .count()
}

fn write_import(root: &Path, files: &[PathBuf], output: File, redact_ini: bool) -> io::Result<()> {
    let mut zip = ZipWriter::new(output);
    let mut names = Vec::new();
    for path in files {
        let relative = path
            .strip_prefix(root)
            .map_err(|_| io::Error::other("Backup input outside the server folder"))?;
        if relative.as_os_str().is_empty()
            || !relative.components().all(|part| {
                matches!(part, std::path::Component::Normal(name) if name.to_str().is_some_and(crate::paths::valid_transfer_component))
            })
        {
            return Err(io::Error::other("Invalid file name in the backup"));
        }
        crate::paths::ensure_inside(path, root)?;
        if crate::paths::is_linked_file(path)? {
            return Err(io::Error::other("Cannot back up a linked file"));
        }
        let name = relative.to_string_lossy().replace('\\', "/");
        let mut file = crate::ini::open_regular(path).map_err(|e| io::Error::new(e.kind(), format!("{name}: {e}")))?;
        zip.start_file(name.as_str(), timed_zip_options(file.metadata()?.modified()?)?)?;
        // A folder import can also overwrite the only copy of an opaque plugin configuration.
        let mut components = relative.iter();
        let plugin = ["ShooterGame", "Binaries", "Win64", "ArkApi"]
            .iter()
            .all(|part| components.next().is_some_and(|name| name.eq_ignore_ascii_case(part)));
        if redact_ini && is_ini(path) && !plugin {
            zip.write_all(&portable_ini(&read_backup_ini(&mut file)?, None)?)?;
        } else {
            io::copy(&mut file, &mut zip)?;
        }
        names.push(name);
    }
    let file = zip.finish()?;
    file.sync_all()?;
    let written = checked_zip(file)?;
    match names.iter().find(|name| written.index_for_name(name).is_none()) {
        Some(missing) => Err(io::Error::other(format!("{missing} is missing from the backup"))),
        None => Ok(()),
    }
}

/// The automatic backups of `map` in `dir` that retention may delete, newest first: whole ones named
/// exactly as `create` names them for this map. Any other dated zip, another map's or one some files
/// are missing from, is never deleted, nor takes the place of a whole backup. Nor is one that doesn't
/// open as a zip, as a damaged file can't stand in for a backup that can be restored.
/// Each comes with the server that made it, as `made_by` reads it.
fn prunable(
    dir: &Path,
    map: &str,
    mut made_by: impl FnMut(&Path) -> io::Result<Option<String>>,
) -> Vec<(PathBuf, DateTime<Local>, Option<String>)> {
    let own = |path: &Path| {
        path.file_name()
            .and_then(|n| n.to_str())
            .and_then(|n| own_file(n, map))
            .is_some_and(|(_, zip)| zip)
    };
    list(dir)
        .into_iter()
        .filter(|(p, _)| !is_manual(p) && own(p))
        .filter_map(|(path, at)| {
            let by = made_by(&path).ok()?;
            Some((path, at, by))
        })
        .collect()
}

/// Removes the oldest automatic backups of `map` beyond `max`. Manual backups and the newest automatic
/// one, even with a hand-edited limit of 0, are never removed. `made`, the backup just made, always
/// stays and counts toward `max`, even when the clock going back an hour gave it an older looking name.
#[cfg(test)]
pub fn prune_simple(dir: &Path, map: &str, max: usize, made: &Path) -> io::Result<usize> {
    prune_simple_owned(dir, map, max, made, None)
}

#[cfg(test)]
pub fn prune_simple_owned(dir: &Path, map: &str, max: usize, made: &Path, owner: Option<&str>) -> io::Result<usize> {
    prune_complete(dir, map, &Limit::Newest(max), made, owner, |_| {})
}

/// Inventory optional components separately. A mod list alone does not contain
/// the mods' saved state. Read the ZIP directory only, never decompress its files.
pub(crate) fn components<'a>(files: impl Iterator<Item = &'a str>) -> std::collections::BTreeSet<&'static str> {
    files
        .filter_map(|name| {
            if is_user_settings(name) {
                Some("GameUserSettings.ini")
            } else if name == "Game.ini" {
                Some("Game.ini")
            } else if name.starts_with("SaveGames/") && !name.ends_with('/') {
                Some("mod saves")
            } else if !name.contains('/') && name.ends_with(".mods") {
                Some("mod list")
            } else if name.starts_with("clusters/") && !name.ends_with('/') {
                Some("cluster data")
            } else {
                None
            }
        })
        .collect()
}

/// Preserve the most recent complete copy of an optional component that vanished,
/// even with a keep-one policy. Once it returns the normal limits apply again.
pub(crate) fn prune_complete(
    dir: &Path,
    map: &str,
    limit: &Limit,
    made: &Path,
    owner: Option<&str>,
    mut warn: impl FnMut(String),
) -> io::Result<usize> {
    crate::paths::host::within_backup_root(dir, false, || {
        let mut inventory = HashMap::new();
        let all = retained(dir, map, owner, |path| {
            inspect_owner(path, |zip| {
                if owner.is_some() {
                    inventory.insert(path.to_owned(), components(zip_names(zip)?.iter().map(AsRef::as_ref)));
                }
                Ok(())
            })
        });
        let mut delete = match limit {
            Limit::Newest(max) => {
                let others = (*max).max(1) - usize::from(!is_manual(made));
                all.iter()
                    .map(|(p, _)| p)
                    .filter(|p| *p != made)
                    .skip(others)
                    .cloned()
                    .collect::<HashSet<_>>()
            }
            Limit::Tiers(policy, period) => delete_set(&all, Local::now(), policy, *period),
        };
        delete.remove(made);
        if !delete.is_empty() && owner.is_some() {
            let mut covered = match inventory.remove(made) {
                Some(parts) => parts,
                None => components(zip_names(&open_zip(made)?)?.iter().map(AsRef::as_ref)),
            };
            for (path, _) in &all {
                if path == made {
                    continue;
                }
                let Some(found) = inventory.remove(path) else { continue };
                let missing = found.difference(&covered).copied().collect::<Vec<_>>();
                if !missing.is_empty() && delete.remove(path) {
                    warn(format!(
                        "Kept {} beyond the backup limit because the new backup has no {}.",
                        path.display(),
                        missing.join(", ")
                    ));
                }
                covered.extend(found);
            }
        }
        remove_all(all.into_iter().map(|(path, _)| path).filter(|path| delete.contains(path)))
    })
}

/// What retention counts and may delete: `prunable` backups `owner` made. One dated later than now
/// was made while the clock ran ahead, and waits for its time rather than push out newer ones.
fn retained(
    dir: &Path,
    map: &str,
    owner: Option<&str>,
    made_by: impl FnMut(&Path) -> io::Result<Option<String>>,
) -> Vec<(PathBuf, DateTime<Local>)> {
    // Backups made in one second are named a second apart (`rename_to_free`), so a little ahead is fine.
    let latest = Local::now() + Duration::minutes(1);
    let mine = |by: Option<&str>| owner.is_none_or(|owner| !owner.is_empty() && by == Some(owner));
    prunable(dir, map, made_by)
        .into_iter()
        .filter(|(_, at, by)| *at <= latest && mine(by.as_deref()))
        .map(|(path, at, _)| (path, at))
        .collect()
}

/// Deletes what it can. An archive that won't go doesn't keep the others; the error names the first.
fn remove_all(paths: impl Iterator<Item = PathBuf>) -> io::Result<usize> {
    let (mut removed, mut first) = (0, None);
    for path in paths {
        match fs::remove_file(&path) {
            Ok(()) => removed += 1,
            Err(error) => first = first.or(Some(io::Error::new(error.kind(), format!("{}: {error}", path.display())))),
        }
    }
    first.map_or(Ok(removed), Err)
}

/// How many of its automatic backups a server keeps: a number, or by age, with the minutes between them.
pub enum Limit {
    Newest(usize),
    Tiers(Retention, u32),
}

/// Deletes `owner`'s automatic incomplete backups of `map` that `limit` has no place for among all its
/// automatic ones, but only those older than `made`, a whole backup just made: until then each may hold
/// the only copy of the world as it was. Whole ones are counted, never touched.
pub fn prune_incomplete(dir: &Path, map: &str, limit: &Limit, made: &Path, owner: &str) -> io::Result<usize> {
    crate::paths::host::within_backup_root(dir, false, || {
        let whole = made
            .file_name()
            .and_then(|n| n.to_str())
            .and_then(|n| own_file(n, map))
            .filter(|(_, zip)| *zip);
        let Some((protected, _)) = whole else { return Ok(0) };
        let incomplete = retained(dir, &incomplete_of(map), Some(owner), made_by);
        let mut all = retained(dir, map, Some(owner), made_by);
        all.extend(incomplete.iter().cloned());
        all.sort_by_key(|(_, at)| std::cmp::Reverse(*at));
        let over: HashSet<PathBuf> = match limit {
            Limit::Newest(most) => all.into_iter().skip((*most).max(1)).map(|(path, _)| path).collect(),
            Limit::Tiers(policy, period) => delete_set(&all, Local::now(), policy, *period),
        };
        remove_all(
            incomplete
                .into_iter()
                .filter(|(path, at)| *at < protected && over.contains(path))
                .map(|(path, _)| path),
        )
    })
}

/// The fewest incomplete backups a server keeps while nothing whole is newer.
const INCOMPLETE_FEWEST: usize = 10;

/// After an automatic incomplete backup, `made`: keeps the newest `most` of `owner`'s of `map`, and never fewer than
/// INCOMPLETE_FEWEST, or all of them without one. Nothing whole may be newer, but one file that can never be read
/// mustn't fill the drive. Gives how many were deleted, and how many are left and their size.
pub fn limit_incomplete(dir: &Path, map: &str, most: Option<usize>, made: &Path, owner: &str) -> io::Result<(usize, usize, u64)> {
    crate::paths::host::within_backup_root(dir, false, || {
        let all: Vec<PathBuf> = retained(dir, &incomplete_of(map), Some(owner), made_by)
            .into_iter()
            .map(|(path, _)| path)
            .collect();
        let most = most.map_or(usize::MAX, |most| most.max(INCOMPLETE_FEWEST));
        let over: Vec<PathBuf> = all.iter().filter(|path| *path != made).skip(most - 1).cloned().collect();
        // Oldest first.
        let gone = remove_all(over.iter().rev().cloned())?;
        let left: Vec<&PathBuf> = all.iter().filter(|path| !over.contains(path)).collect();
        Ok((
            gone,
            left.len(),
            left.iter().filter_map(|path| fs::metadata(path).ok()).map(|meta| meta.len()).sum(),
        ))
    })
}

/// How many automatic backups in `dir` the limits count, and how many are never deleted, as nothing
/// shows that `owner` made them of `map`, or they are damaged or dated in the future.
pub fn automatic_counts(dir: &Path, map: &str, owner: &str) -> (usize, usize) {
    let counted = retained(dir, map, Some(owner), made_by_remembered).len();
    let incomplete = retained(dir, &incomplete_of(map), Some(owner), made_by_remembered).len();
    let found = list(dir);
    let all = found.iter().filter(|(path, _)| !is_manual(path)).count();
    // Archives gone from this folder needn't be remembered.
    let present: HashSet<&Path> = found.iter().map(|(there, _)| there.as_path()).collect();
    let mut known = crate::engine::lock(&MADE_BY);
    known.retain(|path, _| path.parent() != Some(dir) || present.contains(path.as_path()));
    (counted, all.saturating_sub(counted + incomplete))
}

#[cfg(test)]
thread_local! {
    static ARCHIVES_READ: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// What `made_by` read of an archive while it had this size and time.
type Remembered = HashMap<PathBuf, (u64, std::time::SystemTime, Option<String>)>;
static MADE_BY: std::sync::LazyLock<std::sync::Mutex<Remembered>> = std::sync::LazyLock::new(Default::default);

/// As `made_by`, but an archive whose size and time haven't changed isn't opened again. Only for
/// showing: a deletion reads the archive itself. One that can't be read isn't remembered.
fn made_by_remembered(path: &Path) -> io::Result<Option<String>> {
    let meta = fs::metadata(path)?;
    let (size, modified) = (meta.len(), meta.modified()?);
    let known = || crate::engine::lock(&MADE_BY);
    if let Some((_, _, by)) = known().get(path).filter(|(s, at, _)| *s == size && *at == modified) {
        return Ok(by.clone());
    }
    let by = made_by(path)?;
    known().insert(path.to_path_buf(), (size, modified, by.clone()));
    Ok(by)
}

/// The server that made a backup, for deleting it. Unmarked backups still store the
/// server's settings, which hold its id. Anything else tells nothing about who made it. An error
/// means it doesn't open as a zip. Little more than the directory at its end is read.
fn made_by(path: &Path) -> io::Result<Option<String>> {
    inspect_owner(path, |_| Ok(()))
}

fn inspect_owner(path: &Path, inspect: impl FnOnce(&zip::ZipArchive<File>) -> io::Result<()>) -> io::Result<Option<String>> {
    #[cfg(test)]
    ARCHIVES_READ.with(|n| n.set(n.get() + 1));
    const MOST: u64 = 16 << 20;
    let mut archive = open_zip(path)?;
    inspect(&archive)?;
    if !archive.comment().is_empty() {
        return Ok(owner_of(archive.comment()).map(str::to_owned));
    }
    let Ok(entry) = archive.by_name(SETTINGS_FILE) else {
        return Ok(None);
    };
    let settings = serde_json::from_reader::<_, serde_json::Value>(io::Read::take(entry, MOST));
    Ok(settings.ok().and_then(|s| s["endpoint"].as_str().map(str::to_owned)))
}

/// Settings file backups live in this folder inside the server's backup folder, kept apart from world backups.
pub const SETTINGS_FOLDER: &str = "ConfigBackups";
/// Allowed interval in minutes and number of settings archives to keep.
pub const SETTINGS_MINUTES: std::ops::RangeInclusive<u32> = 5..=1440;
pub const SETTINGS_KEEP: std::ops::RangeInclusive<u32> = 1..=100;
const SETTINGS_PREFIX: &str = "ConfigBackup_";

/// `ConfigBackup_yyyy-MM-dd_HH-mm-ss.zip`.
#[cfg(test)]
pub fn settings_name(at: DateTime<Local>) -> String {
    format!("{SETTINGS_PREFIX}{}.zip", at.format(STAMPS[1]))
}

/// Copies of what Discord uploads replaced are named apart, so they and the settings backups never push each other out.
const UPLOAD_PREFIX: &str = "ConfigUpload_";
const UPLOADS_KEPT: usize = 10;

fn named(path: &Path, prefix: &str) -> bool {
    path.file_name().is_some_and(|n| n.to_string_lossy().starts_with(prefix))
}

fn is_settings_backup(path: &Path) -> bool {
    named(path, SETTINGS_PREFIX) || named(path, UPLOAD_PREFIX)
}

/// Zips the given files into `folder` under a new settings backup name, then deletes the oldest beyond
/// `keep`. Skip the backup if any input is missing. Returns the new file.
pub fn create_settings(files: &[(&str, PathBuf)], folder: &Path, keep: usize) -> io::Result<Option<PathBuf>> {
    for (_, path) in files {
        match fs::symlink_metadata(path) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error),
            Ok(meta) if !meta.is_file() => return Err(io::Error::other(format!("{} is not a regular file", path.display()))),
            Ok(_) => {}
        }
    }
    let files = files
        .iter()
        .map(|(name, path)| {
            let mut file = File::open(path)?;
            let modified = file.metadata()?.modified()?;
            Ok((*name, (read_backup_ini(&mut file)?, modified)))
        })
        .collect::<io::Result<Vec<_>>>()?;
    let entries = files
        .iter()
        .map(|(name, (bytes, modified))| (*name, bytes.as_slice(), Some(*modified)))
        .collect::<Vec<_>>();
    let made = zip_settings(&entries, folder, SETTINGS_PREFIX)?;
    if made.is_some() {
        prune_settings_keeping(folder, keep, made.as_deref());
    }
    Ok(made)
}

/// As `create_settings`, for the files as an upload read them before replacing one. Deletes nothing (`prune_upload_copies`).
pub(crate) fn create_upload_copy(files: &[(&str, Vec<u8>)], dir: &Path, folder: &Path) -> io::Result<Option<PathBuf>> {
    // Each file's time where it lives, so a restore of this copy puts it back too.
    let entries = files
        .iter()
        .map(|(name, bytes)| {
            (
                *name,
                bytes.as_slice(),
                fs::metadata(dir.join(name)).and_then(|m| m.modified()).ok(),
            )
        })
        .collect::<Vec<_>>();
    zip_settings(&entries, folder, UPLOAD_PREFIX)
}

/// Keeps the newest few copies made by uploads, `made` among them.
pub(crate) fn prune_upload_copies(folder: &Path, made: Option<&Path>) -> usize {
    prune_named(UPLOAD_PREFIX, folder, UPLOADS_KEPT, made)
}

/// One at a time, so two jobs can't both pick the same free name.
static SETTINGS_BUSY: std::sync::Mutex<()> = std::sync::Mutex::new(());

type SettingsBackupFile<'a> = (&'a str, &'a [u8], Option<SystemTime>);

/// Zips the settings files into `out`.
fn write_settings_zip<W: Write + Seek>(out: W, files: &[SettingsBackupFile<'_>]) -> io::Result<()> {
    let mut zip = ZipWriter::new(out);
    for (name, bytes, modified) in files {
        if let Some(modified) = modified {
            zip.start_file(*name, timed_zip_options(*modified)?)?;
        } else {
            zip.start_file(*name, zip_options())?;
        }
        if is_ini(Path::new(name)) {
            zip.write_all(&portable_ini(bytes, None)?)?;
        } else {
            zip.write_all(bytes)?;
        }
    }
    zip.finish()?;
    Ok(())
}

/// The settings backup folder inside a server's backup folder. On Linux it is held through a
/// descriptor opened without following links, so a link by its name never carries the settings,
/// which hold passwords, or their pruning anywhere else.
struct SettingsFolder {
    #[cfg(target_os = "linux")]
    dir: std::os::fd::OwnedFd,
}

impl SettingsFolder {
    #[cfg(target_os = "linux")]
    fn open(folder: &Path, create: bool) -> io::Result<Self> {
        use std::os::fd::AsFd;
        if create {
            if let Some(parent) = folder.parent().filter(|parent| !parent.as_os_str().is_empty()) {
                fs::create_dir_all(parent)?;
            }
        }
        let (parent, name) = crate::linux::fs::open_parent(folder)?;
        Ok(Self {
            dir: crate::linux::fs::child_dir(parent.as_fd(), name, create)?,
        })
    }

    #[cfg(not(target_os = "linux"))]
    fn open(folder: &Path, create: bool) -> io::Result<Self> {
        if create {
            fs::create_dir_all(folder)?;
        }
        Ok(Self {})
    }

    #[cfg(target_os = "linux")]
    fn vacant(&self, path: &Path) -> io::Result<bool> {
        use std::os::fd::AsFd;
        match crate::linux::fs::stat_at(self.dir.as_fd(), path.file_name().ok_or(io::ErrorKind::InvalidInput)?) {
            Ok(_) => Ok(false),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(true),
            Err(error) => Err(error),
        }
    }

    #[cfg(not(target_os = "linux"))]
    fn vacant(&self, path: &Path) -> io::Result<bool> {
        match fs::symlink_metadata(path) {
            Ok(_) => Ok(false),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(true),
            Err(error) => Err(error),
        }
    }

    /// Writes a new zip of `files` under `path`'s name, failing if the name is taken.
    #[cfg(target_os = "linux")]
    fn write_zip(&self, path: &Path, files: &[SettingsBackupFile<'_>]) -> io::Result<()> {
        use std::os::fd::AsFd;
        let mut zip = io::Cursor::new(Vec::new());
        write_settings_zip(&mut zip, files)?;
        let name = path.file_name().ok_or(io::ErrorKind::InvalidInput)?;
        crate::linux::fs::publish_at(self.dir.as_fd(), name, zip.get_ref(), 0o600, false, |_| Ok(()))
    }

    #[cfg(not(target_os = "linux"))]
    fn write_zip(&self, path: &Path, files: &[SettingsBackupFile<'_>]) -> io::Result<()> {
        crate::config::atomic_write_new_with(path, |file| write_settings_zip(file, files))
    }

    /// The backups in `folder`, newest first. On Linux a `folder` that is a link holds none.
    #[cfg(target_os = "linux")]
    fn list(folder: &Path) -> Vec<(PathBuf, DateTime<Local>)> {
        use std::os::fd::AsFd;
        let entries = Self::open(folder, false).and_then(|held| crate::linux::fs::entries(held.dir.as_fd()));
        sized(folder, entries.into_iter().flatten().map(Ok), |_| {})
            .into_iter()
            .map(|(path, at, _)| (path, at))
            .collect()
    }

    #[cfg(not(target_os = "linux"))]
    fn list(folder: &Path) -> Vec<(PathBuf, DateTime<Local>)> {
        list(folder)
    }

    #[cfg(target_os = "linux")]
    fn remove(&self, path: &Path) -> io::Result<()> {
        use std::os::fd::AsFd;
        remove_settings_backup(self.dir.as_fd(), path.file_name().ok_or(io::ErrorKind::InvalidInput)?)
    }

    #[cfg(not(target_os = "linux"))]
    fn remove(&self, path: &Path) -> io::Result<()> {
        remove_settings_backup(path)
    }
}

fn zip_settings(files: &[SettingsBackupFile<'_>], folder: &Path, prefix: &str) -> io::Result<Option<PathBuf>> {
    crate::paths::host::within_backup_root(folder, false, || zip_settings_now(files, folder, prefix))
}

fn zip_settings_now(files: &[SettingsBackupFile<'_>], folder: &Path, prefix: &str) -> io::Result<Option<PathBuf>> {
    let _one = crate::engine::lock(&SETTINGS_BUSY);
    let held = SettingsFolder::open(folder, true)?;
    // The name only has whole seconds, so a second backup in the same second takes the next free one
    // rather than replacing the first.
    let now = Local::now();
    let mut made = None;
    for seconds in 0..4096 {
        let path = folder.join(format!("{prefix}{}.zip", (now + Duration::seconds(seconds)).format(STAMPS[1])));
        // A note under this name may be all that remains of a previous backup. Leave it alone.
        if held.vacant(&path)? && held.vacant(&settings_queue_note(&path))? {
            match held.write_zip(&path, files) {
                Ok(()) => {
                    made = Some(path);
                    break;
                }
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
                Err(error) => return Err(error),
            }
        }
    }
    let path = made.ok_or_else(|| io::Error::new(io::ErrorKind::AlreadyExists, "no free settings backup name"))?;
    Ok(Some(path))
}

/// Deletes the oldest settings backups beyond `keep`; one that won't delete is left and the rest still go.
#[cfg(test)]
pub fn prune_settings(folder: &Path, keep: usize) -> usize {
    prune_settings_keeping(folder, keep, None)
}

/// As `prune_settings`, but `made`, the backup just made, always stays and counts toward `keep`, as the
/// clock going back can make it look older than the rest.
pub(crate) fn prune_settings_keeping(folder: &Path, keep: usize, made: Option<&Path>) -> usize {
    prune_named(SETTINGS_PREFIX, folder, keep, made)
}

fn prune_named(prefix: &str, folder: &Path, keep: usize, made: Option<&Path>) -> usize {
    if keep == usize::MAX {
        return 0;
    }
    let _one = crate::engine::lock(&SETTINGS_BUSY);
    let Ok(held) = SettingsFolder::open(folder, false) else {
        return 0;
    };
    let found = SettingsFolder::list(folder).into_iter().filter(|(p, _)| named(p, prefix));
    let (kept, rest): (Vec<_>, Vec<_>) = found.partition(|(p, _)| Some(p.as_path()) == made);
    let room = if kept.is_empty() { keep } else { keep.saturating_sub(1) };
    // A backup's queue note goes with it, once the backup itself has.
    rest.into_iter().skip(room).filter(|(path, _)| held.remove(path).is_ok()).count()
}

/// Deletes a settings backup, then its queue note, which is only removed once the backup is gone.
#[cfg(not(target_os = "linux"))]
fn remove_settings_backup(path: &Path) -> io::Result<()> {
    fs::remove_file(path)?;
    let _ = fs::remove_file(settings_queue_note(path));
    Ok(())
}

/// Deletes the backup `name` in `dir`, then its queue note, which is only removed once the backup is
/// gone. The backup is opened without following a link and unlinked under a write lease, so one
/// another program has open stays ("file in use"), as Windows keeps it.
#[cfg(target_os = "linux")]
fn remove_settings_backup(dir: std::os::fd::BorrowedFd<'_>, name: &std::ffi::OsStr) -> io::Result<()> {
    let file = crate::linux::fs::open_regular(dir, Path::new(name))?;
    let before = file.metadata()?;
    crate::linux::lease::unlink_file(dir, name, file, &before)?;
    let _ = crate::linux::fs::unlink_at(dir, settings_queue_note(Path::new(name)).as_os_str());
    Ok(())
}

/// Deletes the backup `file` and its queue note, as `remove_settings_backup`. One in the settings
/// backup folder goes through `SettingsFolder`, so that folder is never a link that is followed.
#[cfg(target_os = "linux")]
fn remove_backup_file(file: &Path) -> io::Result<()> {
    use std::os::fd::AsFd;
    let folder = file
        .parent()
        .filter(|folder| folder.file_name() == Some(std::ffi::OsStr::new(SETTINGS_FOLDER)));
    if let Some(folder) = folder {
        return SettingsFolder::open(folder, false)?.remove(file);
    }
    let (dir, name) = crate::linux::fs::open_parent(file)?;
    remove_settings_backup(dir.as_fd(), name)
}

#[cfg(not(target_os = "linux"))]
fn remove_backup_file(file: &Path) -> io::Result<()> {
    remove_settings_backup(file)
}

/// Estimate the archive budget for all three tiers at the configured cadence.
/// Use wide arithmetic so even extreme settings cannot wrap to a small limit.
pub fn policy_maximum(r: &Retention, period_minutes: u32) -> usize {
    let minutes = u128::from(period_minutes.max(1));
    let runs = |span: u128| span.div_ceil(minutes);
    let recent = runs(r.keep_all_hours.max(0) as u128 * 60);
    let samples = runs(24 * 60).min(u128::from(r.per_day));
    let capacity = recent + samples * r.per_day_days.max(0) as u128 + r.daily_days.max(0) as u128;
    usize::try_from(capacity).unwrap_or(usize::MAX)
}

/// Map a local wall-clock second to one of N windows. Integer arithmetic
/// keeps the first second of a new window on the correct side of the boundary.
fn slot(at: DateTime<Local>, per_day: u32) -> u32 {
    at.num_seconds_from_midnight() * per_day.clamp(1, 1440) / 86_400
}

/// Process complete time windows before using spare capacity for older archives.
/// The input is newest first. If that invariant fails, defer pruning.
fn delete_set(items: &[(PathBuf, DateTime<Local>)], now: DateTime<Local>, r: &Retention, period_minutes: u32) -> HashSet<PathBuf> {
    if items.windows(2).any(|pair| pair[0].1 < pair[1].1) {
        return HashSet::new();
    }

    // Compare elapsed time instead of calculating calendar cutoffs. A very large
    // window includes every representable timestamp, even across clock changes.
    let window = |seconds| Duration::try_seconds(seconds).unwrap_or(Duration::MAX);
    let hours = r.keep_all_hours.max(0).saturating_mul(3600);
    let add_days = |base: i64, days: i64| base.saturating_add(days.max(0).saturating_mul(86_400));
    let sampled = add_days(hours, r.per_day_days);
    let recent_end = window(hours);
    let sampled_end = window(sampled);
    let daily_end = window(add_days(sampled, r.daily_days));

    let mut room = policy_maximum(r, period_minutes);
    let mut windows = HashSet::new();
    let mut remove = HashSet::new();
    for (index, (path, at)) in items.iter().enumerate() {
        let age = now.signed_duration_since(*at);
        let keep = if age <= recent_end {
            true
        } else if age <= sampled_end {
            windows.insert((at.date_naive(), Some(slot(*at, r.per_day))))
        } else if age <= daily_end {
            windows.insert((at.date_naive(), None))
        } else {
            room > 0
        };

        if keep || index == 0 {
            room = room.saturating_sub(1);
        } else {
            remove.insert(path.clone());
        }
    }
    remove
}

/// Only `map`'s whole automatic backups count or go, as in `prune_simple`. `made`, the backup just
/// made, always stays, as the clock going back an hour can make it look older.
#[cfg(test)]
pub fn prune_tiered(dir: &Path, map: &str, r: &Retention, period_minutes: u32, made: &Path) -> io::Result<usize> {
    prune_tiered_owned(dir, map, r, period_minutes, made, None)
}

#[cfg(test)]
pub fn prune_tiered_owned(
    dir: &Path,
    map: &str,
    r: &Retention,
    period_minutes: u32,
    made: &Path,
    owner: Option<&str>,
) -> io::Result<usize> {
    prune_complete(dir, map, &Limit::Tiers(r.clone(), period_minutes), made, owner, |_| {})
}

/// Check the original name before enclosed_name can strip a drive prefix or normalize a path.
fn ordinary_zip_file(entry: &zip::read::ZipFile<'_, File>) -> io::Result<bool> {
    Ok(entry.is_file()
        && entry.unix_mode().is_none_or(|mode| matches!(mode & 0o170_000, 0 | 0o100_000))
        && entry.name()?.split(['/', '\\']).all(crate::paths::valid_transfer_component))
}

/// Full installations may contain large maps and many player profiles. Bound
/// extraction before writing files or preparing an undo, including ZIP64 sizes.
fn check_expansion(zip: &mut zip::ZipArchive<File>) -> io::Result<()> {
    if zip.len() > 500_000 {
        return Err(io::Error::other("Too many files in the backup"));
    }
    let mut left = 256_u64 << 30;
    for index in 0..zip.len() {
        let entry = zip.by_index(index)?;
        if entry.size() > left
            || entry.size() > (64_u64 << 30)
            || (entry.size() > (256_u64 << 20) && entry.size() > entry.compressed_size().saturating_mul(1000))
        {
            return Err(io::Error::other("The backup is too large to extract safely"));
        }
        left -= entry.size();
    }
    Ok(())
}

#[cfg(test)]
pub fn extract(archive: &Path, target: &Path, skip: impl Fn(&str) -> bool) -> io::Result<()> {
    extract_file(File::open(archive)?, target, skip)
}

pub(crate) fn extract_file(file: File, target: &Path, skip: impl Fn(&str) -> bool) -> io::Result<()> {
    let mut zip = checked_zip(file)?;
    check_expansion(&mut zip)?;
    fs::create_dir_all(target)?;
    for i in 0..zip.len() {
        let mut entry = zip.by_index(i)?;
        if !ordinary_zip_file(&entry)? {
            continue;
        }
        let Some(name) = entry.enclosed_name() else { continue };
        if skip(&name.to_string_lossy()) {
            continue;
        }
        let path = target.join(&name);
        crate::paths::ensure_inside(&path, target)?;
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        // Beside the target first, so a cut-short unpack never leaves half a program under its name.
        write_zip_entry(&mut entry, &path)?;
    }
    Ok(())
}

/// What to bring back from a backup.
#[derive(Clone, PartialEq)]
pub enum Pick {
    Everything,
    World,
    Players,
    Profiles,
    Tribes,
    Tributes,
    One(String),
    Settings,
    Cluster,
    ModData,
    ServerSetup,
}

/// Every file name stored in a backup.
pub fn entries(backup: &Path) -> io::Result<Vec<String>> {
    let zip = open_zip(backup)?;
    Ok(zip_names(&zip)?.into_iter().map(std::borrow::Cow::into_owned).collect())
}

/// True for any spelling of the undo file Windows would treat as the same file: other letter case,
/// a leading `./`, or trailing dots and spaces. A backup must never replace the undo it is made with.
fn is_undo_name(name: &str) -> bool {
    let parts: Vec<&str> = name.split('/').filter(|p| !p.is_empty() && *p != ".").collect();
    parts.len() == 1 && parts[0].trim_end_matches(['.', ' ']).eq_ignore_ascii_case(UNDO_FILE)
}

fn is_player_file(name: &str) -> bool {
    PLAYER_EXTENSIONS.iter().any(|e| name.ends_with(e))
}

const PLAYER_EXTENSIONS: [&str; 5] = [".arkprofile", ".arktribe", ".arktributetribe", ".profilebak", ".tribebak"];

fn critical_save(name: &str) -> bool {
    has_suffix_ci(name, ".ark") || PLAYER_EXTENSIONS.iter().any(|ext| has_suffix_ci(name, ext))
}

/// True when a file in a backup belongs to that choice.
pub fn would_restore(name: &str, pick: &Pick) -> bool {
    !is_undo_name(name) && picked(name, pick)
}

/// True for the spare the game keeps beside a profile or tribe, which comes back with it.
fn is_spare_of(name: &str, file: &str) -> bool {
    [(".arkprofile", ".profilebak"), (".arktribe", ".tribebak")]
        .iter()
        .any(|(main, spare)| file.strip_suffix(main).is_some_and(|stem| name.strip_suffix(spare) == Some(stem)))
}

/// The game's user settings file. Older backups stored it as `UserGameSettings.ini`, which still restores.
pub fn is_user_settings(name: &str) -> bool {
    name.eq_ignore_ascii_case("GameUserSettings.ini") || name.eq_ignore_ascii_case("UserGameSettings.ini")
}

fn strip_prefix_ci<'a>(text: &'a str, prefix: &str) -> Option<&'a str> {
    text.get(..prefix.len())
        .filter(|head| head.eq_ignore_ascii_case(prefix))
        .and_then(|_| text.get(prefix.len()..))
}

fn has_suffix_ci(text: &str, suffix: &str) -> bool {
    text.len() >= suffix.len()
        && text.is_char_boundary(text.len() - suffix.len())
        && text[text.len() - suffix.len()..].eq_ignore_ascii_case(suffix)
}

fn picked(name: &str, pick: &Pick) -> bool {
    match pick {
        // Restoring one server must leave the cluster's shared data intact.
        Pick::Everything => {
            !has_suffix_ci(name, ".mods")
                && strip_prefix_ci(name, "SaveGames/").is_none()
                && strip_prefix_ci(name, "clusters/").is_none()
                && !name.eq_ignore_ascii_case(SETTINGS_FILE)
        }
        Pick::World => !name.contains(['/', '\\']) && has_suffix_ci(name, ".ark"),
        Pick::Players => is_player_file(name),
        Pick::Profiles => name.ends_with(".arkprofile") || name.ends_with(".profilebak"),
        Pick::Tribes => name.ends_with(".arktribe") || name.ends_with(".tribebak"),
        Pick::Tributes => name.ends_with(".arktributetribe"),
        Pick::One(file) => name == file || is_spare_of(name, file),
        Pick::Settings => name.eq_ignore_ascii_case("Game.ini") || is_user_settings(name),
        Pick::Cluster => strip_prefix_ci(name, "clusters/").is_some(),
        Pick::ModData => strip_prefix_ci(name, "SaveGames/").is_some(),
        Pick::ServerSetup => name.eq_ignore_ascii_case(SETTINGS_FILE),
    }
}

/// A player or tribe file found in a backup.
pub struct Found {
    pub backup: PathBuf,
    pub when: DateTime<Local>,
    pub file: String,
    pub size: u64,
    /// Who it is, for showing. The search only knows file names.
    pub who: String,
}

#[derive(Default)]
pub struct Search {
    pub found: Vec<Found>,
    pub unreadable: usize,
    pub cut_short: bool,
}

fn matches_search(name: &str, words: &[String]) -> bool {
    let file = name.rsplit('/').next().unwrap_or(name).to_lowercase();
    [".arkprofile", ".arktribe", ".arktributetribe"].iter().any(|e| file.ends_with(e))
        && words.iter().any(|word| !word.is_empty() && file.contains(word.as_str()))
}

/// Looks through every backup, newest first, for player and tribe files named with these lower case words,
/// until `stop` is set.
pub fn find_player(dir: &Path, words: &[String], stop: &std::sync::atomic::AtomicBool) -> Search {
    find_player_among(dir, words, stop, |_| true)
}

/// As `find_player`, but only in backups whose recorded owner `permitted` accepts. The others are skipped before
/// their names are read, so they neither fill the result limit nor count as unreadable.
pub fn find_player_among(
    dir: &Path,
    words: &[String],
    stop: &std::sync::atomic::AtomicBool,
    permitted: impl Fn(Option<&str>) -> bool,
) -> Search {
    let mut search = Search::default();
    for (backup, when) in list(dir) {
        if stop.load(std::sync::atomic::Ordering::Relaxed) {
            search.cut_short = true;
            return search;
        }
        let Ok(mut zip) = open_zip(&backup) else {
            search.unreadable += 1;
            continue;
        };
        if !permitted(owner_of(zip.comment())) {
            continue;
        }
        let Ok(names) = zip_names(&zip) else {
            search.unreadable += 1;
            continue;
        };
        let names: Vec<String> = names
            .into_iter()
            .filter(|name| matches_search(name, words))
            .map(std::borrow::Cow::into_owned)
            .collect();
        for file in names {
            if search.found.len() == FOUND_LIMIT {
                search.cut_short = true;
                return search;
            }
            let size = zip.by_name(&file).map_or(0, |entry| entry.size());
            search.found.push(Found {
                backup: backup.clone(),
                when,
                file,
                size,
                who: String::new(),
            });
        }
    }
    search
}

/// The mod list saved in a backup, if it has one.
pub fn mod_list(backup: &Path) -> io::Result<Option<Vec<u64>>> {
    let mut archive = open_zip(backup)?;
    // Only the list at the top, where `create` writes it, never a mod's own file of that kind below.
    let Some(name) = zip_names(&archive)?
        .into_iter()
        .find(|name| !name.contains('/') && name.ends_with(".mods"))
        .map(std::borrow::Cow::into_owned)
    else {
        return Ok(None);
    };
    const MOST: u64 = 1 << 20;
    let mut text = String::new();
    // A mod list is a line per id, so a bigger entry is a decompression bomb, not a list.
    let entry = archive.by_name(&name)?;
    if entry.size() > MOST {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("{name} is too big to be a mod list"),
        ));
    }
    let size = entry.size();
    io::Read::read_to_string(&mut io::Read::take(entry, size + 1), &mut text)?;
    if text.len() as u64 != size {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "The mod list size does not match the backup",
        ));
    }
    // A damaged list must never replace the mods in use with what little of it can be read.
    let lines = text.lines().map(str::trim).filter(|line| !line.is_empty());
    let ids = lines
        .map(|line| {
            line.parse::<u64>().ok().filter(|id| *id > 0).ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!(
                        "{name} has a line that isn't a mod id: {}",
                        line.chars().take(40).collect::<String>()
                    ),
                )
            })
        })
        .collect::<io::Result<Vec<u64>>>()?;
    if ids.is_empty() {
        return Err(io::Error::new(io::ErrorKind::InvalidData, format!("{name} holds no mod ids")));
    }
    Ok(Some(ids))
}

/// Where a file in a backup belongs on disk.
pub struct Targets {
    /// The game's `Saved\SaveGames`. Its parent, `Saved`, holds every target but the cluster folder.
    pub save_games: PathBuf,
    pub saves: PathBuf,
    pub map: String,
    pub ini: PathBuf,
    pub cluster: PathBuf,
    /// The cluster the server is launched in now, blank for none. Only that cluster's data is restored.
    pub cluster_id: String,
    /// Bind undo to the server that performed the restore, even after a profile is cloned.
    pub owner: String,
    /// The folders other servers keep their installs, backups and cluster data in. A junction in this
    /// server's folders may lead a restore elsewhere, as to saves on another drive, but never into these.
    /// None refuses every junction that leads out.
    pub others: Option<Vec<PathBuf>>,
}

impl Targets {
    pub fn of(server: &crate::config::Server) -> Self {
        let (cluster_id, cluster) = crate::launch::cluster_place(server);
        Self {
            save_games: server.save_games_dir(),
            saves: server.saves_dir(),
            map: server.map.clone(),
            ini: server.ini_dir(),
            cluster,
            cluster_id,
            owner: server.endpoint.clone(),
            others: None,
        }
    }

    fn saved(&self) -> &Path {
        self.save_games.parent().unwrap_or(&self.save_games)
    }

    /// The folder a target is in, by name, and the rest of its path. An undo keeps these rather than the
    /// whole path, so it puts files back in the server it belongs to after a copy or a move.
    fn relative(&self, path: &Path) -> io::Result<(&'static str, PathBuf)> {
        if let Ok(rest) = path.strip_prefix(&self.cluster) {
            if starts_clusters(rest) {
                return Ok(("cluster", rest.to_path_buf()));
            }
        }
        for (root, base) in [("saved", self.saved()), ("cluster", self.cluster.as_path())] {
            if let Ok(rest) = path.strip_prefix(base) {
                return Ok((root, rest.to_path_buf()));
            }
        }
        Err(io::Error::other(format!("{} is outside the server's folders", path.display())))
    }

    /// The other way round, refusing anything that would leave that folder.
    fn absolute(&self, root: &str, rest: &Path) -> io::Result<PathBuf> {
        let base = match root {
            "saved" => self.saved(),
            "cluster" => self.cluster.as_path(),
            _ => return Err(io::Error::other("The undo doesn't say where its files belong")),
        };
        if rest.as_os_str().is_empty() || !rest.components().all(|part| matches!(part, std::path::Component::Normal(_))) {
            return Err(io::Error::other("The undo names a file outside the server's folders"));
        }
        // Cluster data is only ever in its `clusters` folder. Without a cluster folder set, the rest of
        // that folder holds other installs, which an undo must never reach.
        if root == "cluster" && !starts_clusters(rest) {
            return Err(io::Error::other(
                "The undo names a file in the cluster folder that isn't cluster data",
            ));
        }
        Ok(base.join(rest))
    }

    /// Refuses a write to `path` that a junction or link in the server's folders would carry out of
    /// its own `Saved` or cluster tree (or into another server's folders).
    fn check_physical(&self, path: &Path) -> io::Result<()> {
        let (root, _) = self.relative(path)?;
        let base = if root == "saved" { self.saved() } else { self.cluster.as_path() };
        match &self.others {
            Some(others) => crate::paths::ensure_lands_clear(path, base, others),
            None => crate::paths::ensure_inside(path, base).and_then(|()| crate::paths::reject_reparse_beneath(path, base)),
        }
    }

    fn place(&self, name: &str) -> PathBuf {
        if name.eq_ignore_ascii_case("Game.ini") {
            self.ini.join("Game.ini")
        } else if name.eq_ignore_ascii_case(SETTINGS_FILE) {
            self.staged_settings()
        } else if is_user_settings(name) {
            self.ini.join("GameUserSettings.ini")
        } else if let Some(rest) = strip_prefix_ci(name, "clusters/") {
            self.cluster.join("clusters").join(rest)
        } else if let Some(rest) = strip_prefix_ci(name, "SaveGames/") {
            self.save_games.join(rest)
        } else if let Some(rest) = strip_prefix_ci(name, TOP_OF_SAVES).filter(|rest| reserved_name(rest)) {
            self.saves.join(rest)
        } else {
            self.saves.join(name)
        }
    }

    // The undo and the staged server settings sit in Saved, not the map's folder, as a setup
    // restore can change the map or its save folder and Undo must still find both. Their names
    // carry the server's id, as servers sharing one install share its Saved folder.
    fn owned(&self, name: &str) -> PathBuf {
        self.saved().join(owned_name(&self.owner, name))
    }

    fn undo_file(&self) -> PathBuf {
        self.owned(UNDO_FILE)
    }

    /// Where versions before this one left the undo.
    fn legacy_undo_file(&self) -> PathBuf {
        self.saves.join(UNDO_FILE)
    }

    pub(crate) fn found_undo(&self) -> Option<PathBuf> {
        [self.undo_file(), self.legacy_undo_file()].into_iter().find(|file| file.is_file())
    }

    /// Where the server's own settings wait between a restore, or its undo, and being put into effect.
    pub fn staged_settings(&self) -> PathBuf {
        self.owned(SETTINGS_FILE)
    }

    /// Where a restore leaves the edits waiting for the next start that it dropped, for the undo it makes. Any
    /// restore that makes a new undo replaces its note, so the note only goes with the undo that is there.
    pub fn queue_note(&self) -> PathBuf {
        self.staged_settings().with_extension("queue.json")
    }

    /// Which undo archive is there: the token written into it when it was made, or for one made before that its
    /// size and time. A queue note keeps this, so one that was left by a different undo is never taken for this one's.
    /// Err when the archive is there but can't be read: falling back to its size and time then could pass a note
    /// over as another undo's and lose the edits in it, so the undo waits instead.
    pub fn undo_identity(&self) -> io::Result<String> {
        let Some(file) = self.found_undo() else { return Ok(String::new()) };
        let archive = zip::ZipArchive::new(File::open(&file)?).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
        let token = String::from_utf8_lossy(archive.comment()).into_owned();
        if !token.is_empty() {
            return Ok(token);
        }
        let meta = fs::metadata(file)?;
        let nanos = meta
            .modified()
            .ok()
            .and_then(|at| at.duration_since(std::time::UNIX_EPOCH).ok())
            .map_or(0, |age| age.as_nanos());
        Ok(format!("{}:{nanos}", meta.len()))
    }
}

/// `name` with the server's id added, so servers sharing one install keep their own file.
fn owned_name(id: &str, name: &str) -> String {
    let id: String = id.chars().filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_')).collect();
    let (stem, extension) = name.rsplit_once('.').unwrap_or((name, ""));
    if id.is_empty() {
        name.to_string()
    } else {
        format!("{stem}-{id}.{extension}")
    }
}

/// This app's undo and staged server settings in an install, in Saved and in each map's folder, for
/// the servers with these ids and as earlier versions named them. They belong to the server that made
/// them, and an undo holds world data, so a copy into another server or an import, with or without
/// saves, leaves them out. Only these exact names count, so a user's own file that looks alike stays.
pub fn own_files(install: &Path, ids: &[String]) -> Vec<PathBuf> {
    let names: Vec<String> = std::iter::once("")
        .chain(ids.iter().map(String::as_str))
        .flat_map(|id| {
            let undo = owned_name(id, UNDO_FILE);
            let part = Path::new(&undo).with_extension("part").to_string_lossy().into_owned();
            let settings = owned_name(id, SETTINGS_FILE);
            // The note a restore keeps for its undo holds whole settings files, which belong to this server too.
            let note = Path::new(&settings).with_extension("queue.json").to_string_lossy().into_owned();
            [undo, part, settings, note]
        })
        .map(|name| name.to_lowercase())
        .collect();
    let saved = install.join("ShooterGame").join("Saved");
    let maps = fs::read_dir(saved.join("SavedArks"))
        .into_iter()
        .flatten()
        .flatten()
        .map(|entry| entry.path());
    let files = std::iter::once(saved.clone())
        .chain(maps)
        .flat_map(|folder| fs::read_dir(folder).into_iter().flatten().flatten().map(|entry| entry.path()));
    // Any server's queue note, as whole settings files in it can hold passwords and a sibling's isn't the copy's.
    let note = |name: &str| name.starts_with("serversettings") && name.ends_with(".queue.json");
    // The launch record of any server of the install (`launch::launch_record`) names that server's
    // own process, so no copy takes one.
    let launch_record = |name: &str| name.starts_with("serverhublaunch-") && name.ends_with(".txt");
    files
        .filter(|path| {
            path.is_file()
                && path.file_name().is_some_and(|name| {
                    let name = name.to_string_lossy().to_lowercase();
                    names.contains(&name) || note(&name) || (path.parent() == Some(saved.as_path()) && launch_record(&name))
                })
        })
        .collect()
}

/// Writes a file beside its target and swaps it in, so a failure leaves the old file whole.
fn write_copy(source: &mut impl io::Read, dest: &mut File, modified: Option<SystemTime>, expected: Option<u64>) -> io::Result<()> {
    let copied = io::copy(source, dest)?;
    if expected.is_some_and(|size| size != copied) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "The file size does not match the ZIP directory",
        ));
    }
    if let Some(modified) = modified {
        // Restoring intact file bytes must not fail when an archive timestamp is out of range for the target FS.
        let _ = dest.set_modified(modified);
    }
    Ok(())
}

fn replace_file(source: &mut impl io::Read, path: &Path, modified: Option<SystemTime>) -> io::Result<()> {
    crate::ini::unlocked(path, || {
        crate::config::atomic_write_with(path, |file| write_copy(source, file, modified, None))
    })
}

fn write_zip_entry(entry: &mut zip::read::ZipFile<'_, File>, path: &Path) -> io::Result<()> {
    let modified = entry_modified(entry);
    let size = entry.size();
    crate::config::atomic_write_with(path, |file| {
        write_copy(&mut entry.take(size.saturating_add(1)), file, modified, Some(size))
    })
}

/// Verifies `path` and its existing parent stay strictly inside `targets`'s root without crossing
/// symlinks or mounts, using `openat2(RESOLVE_BENEATH | RESOLVE_NO_SYMLINKS)` on Linux.
fn verify_parent_beneath(targets: &Targets, path: &Path) -> io::Result<()> {
    targets.check_physical(path)?;
    match fs::symlink_metadata(path) {
        Ok(meta) if crate::paths::is_reparse(&meta) => {
            return Err(io::Error::other(format!("{} is a link and was refused", path.display())));
        }
        Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
        _ => {}
    }
    #[cfg(target_os = "linux")]
    {
        use std::os::fd::AsFd;
        let (root, rest) = targets.relative(path)?;
        let base = if root == "saved" {
            targets.saved()
        } else {
            targets.cluster.as_path()
        };
        if let Some(rel_parent) = rest.parent().filter(|p| !p.as_os_str().is_empty()) {
            let base_dir = File::open(base)?;
            let _ = crate::linux::fs::open_dir(base_dir.as_fd(), rel_parent)?;
        }
    }
    Ok(())
}

/// Opens an existing file for `write_undo` without ever following symlinks or crossing mounts.
fn open_undo_source(targets: &Targets, path: &Path, root: &str, rest: &Path) -> io::Result<Option<File>> {
    match fs::symlink_metadata(path) {
        Ok(meta) if crate::paths::is_reparse(&meta) => {
            return Err(io::Error::other(format!(
                "{} is a link and was refused while making the undo archive",
                path.display()
            )));
        }
        Ok(meta) if !meta.is_file() => return Ok(None),
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
        Ok(_) => {}
    }
    #[cfg(target_os = "linux")]
    {
        use std::os::fd::AsFd;
        let base = if root == "saved" {
            targets.saved()
        } else {
            targets.cluster.as_path()
        };
        let base_dir = match File::open(base) {
            Ok(dir) => dir,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error),
        };
        match crate::linux::fs::open_regular(base_dir.as_fd(), rest) {
            Ok(file) => Ok(Some(file)),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error),
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (targets, root, rest);
        match crate::ini::open_regular(path) {
            Ok(file) => Ok(Some(file)),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error),
        }
    }
}

fn replace_entry(entry: &mut zip::read::ZipFile<'_, File>, path: &Path) -> io::Result<()> {
    if is_ini(path) {
        let bytes = read_backup_ini(entry)?;
        if bytes.len() as u64 != entry.size() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "The INI size does not match the ZIP directory",
            ));
        }
        let bytes = portable_ini(&bytes, Some(path))?;
        return replace_file(&mut bytes.as_slice(), path, entry_modified(entry));
    }
    crate::ini::unlocked(path, || write_zip_entry(entry, path))
}

/// Restores and undos of one server take turns, as two at once would share its undo file.
/// A live player restore runs without holding its server, so this is what keeps it
/// apart. A restore or undo of cluster files also takes the cluster folder's turn, as servers share it.
/// Every folder a restore needs is taken at once, so two can never each hold what the other waits for.
static RESTORING: std::sync::Mutex<Vec<PathBuf>> = std::sync::Mutex::new(Vec::new());
static RESTORE_DONE: std::sync::Condvar = std::sync::Condvar::new();

/// The folders a restore or undo is working in, given back when it's dropped.
struct RestoreTurn(Vec<PathBuf>);

fn restore_turn(folders: &[&Path]) -> RestoreTurn {
    let folders: Vec<PathBuf> = folders.iter().map(|folder| folder.to_path_buf()).collect();
    let mut busy = crate::engine::lock(&RESTORING);
    while folders.iter().any(|folder| busy.contains(folder)) {
        busy = RESTORE_DONE.wait(busy).unwrap_or_else(std::sync::PoisonError::into_inner);
    }
    busy.extend(folders.iter().cloned());
    RestoreTurn(folders)
}

impl Drop for RestoreTurn {
    fn drop(&mut self) {
        let mut busy = crate::engine::lock(&RESTORING);
        for folder in &self.0 {
            if let Some(at) = busy.iter().position(|held| held == folder) {
                busy.swap_remove(at);
            }
        }
        RESTORE_DONE.notify_all();
    }
}

/// The turn for a restore or undo of these files: the server's, and the cluster folder's when some
/// of them are in it rather than the server's own folders.
fn turn_for<'a>(targets: &Targets, paths: impl Iterator<Item = &'a PathBuf>) -> RestoreTurn {
    if touches_cluster(targets, paths) {
        restore_turn(&[targets.saved(), &targets.cluster])
    } else {
        restore_turn(&[targets.saved()])
    }
}

/// Refuses cluster data from a cluster other than `current`, the one the server is launched in now.
/// Its transfers would land in that other cluster's folder, which other servers may still use, so a
/// backup made before the cluster changed doesn't come back into the new one either.
fn cluster_matches(name: &str, current: &str) -> io::Result<()> {
    let Some(rest) = strip_prefix_ci(name, "clusters/") else {
        return Ok(());
    };
    let from = rest.split('/').next().unwrap_or_default();
    if current.trim().is_empty() {
        return Err(io::Error::other(format!(
            "This backup's cluster data is for cluster {from}, but this server isn't in a cluster now, so nothing was restored"
        )));
    }
    if !from.eq_ignore_ascii_case(current.trim()) {
        return Err(io::Error::other(format!(
            "This backup's cluster data is for cluster {from}, but this server is now in cluster {current}, so nothing was restored"
        )));
    }
    Ok(())
}

fn touches_cluster<'a>(targets: &Targets, mut paths: impl Iterator<Item = &'a PathBuf>) -> bool {
    paths.any(|path| targets.relative(path).is_ok_and(|(root, _)| root == "cluster"))
}

fn starts_clusters(path: &Path) -> bool {
    path.iter().next().is_some_and(|part| part.eq_ignore_ascii_case("clusters"))
}

pub(crate) fn owner_of(comment: &[u8]) -> Option<&str> {
    std::str::from_utf8(comment.strip_prefix(BACKUP_OWNER)?)
        .ok()
        .filter(|owner| !owner.is_empty())
}

pub(crate) fn archive_owner(path: &Path) -> io::Result<Option<String>> {
    let archive = open_zip(path)?;
    Ok(owner_of(archive.comment()).map(str::to_owned))
}

/// Restores the picked files. Everything they replace is saved first, and the undo file is
/// finished before any live file changes, so a failure can always be undone.
#[cfg(test)]
pub fn restore(backup: &Path, targets: &Targets, pick: &Pick) -> io::Result<usize> {
    restore_owned(backup, targets, pick, true)
}

pub fn restore_owned(backup: &Path, targets: &Targets, pick: &Pick, allow_other: bool) -> io::Result<usize> {
    restore_owned_with(backup, targets, pick, allow_other, |_, _| Ok(()))
}

/// Commit the queue for the exact destinations picked from this open archive. Reopening it to
/// infer settings by name would allow a changed ZIP or failed listing to bypass the queue save.
pub(crate) fn restore_owned_with(
    backup: &Path,
    targets: &Targets,
    pick: &Pick,
    allow_other: bool,
    save_queue: impl FnOnce(&[&str], usize) -> io::Result<()>,
) -> io::Result<usize> {
    restore_open_archive(open_zip(backup)?, targets, pick, None, allow_other, save_queue)
}

/// Keep the same opened file from the survivor evidence check through extraction.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub(crate) struct ArchiveStamp(crate::paths::FileId, i64, u64);

impl ArchiveStamp {
    pub(crate) fn read(file: &File) -> io::Result<Self> {
        Ok(Self(
            crate::paths::FileId::of(file)?,
            crate::paths::change_time(file)?,
            file.metadata()?.len(),
        ))
    }

    pub(crate) fn reopen(&self, path: &Path) -> io::Result<File> {
        let mut options = File::options();
        options.read(true);
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            options.share_mode(1); // No writes or replacement while restoring.
        }
        let metadata = fs::symlink_metadata(path)?;
        if !metadata.is_file() || crate::paths::is_reparse(&metadata) {
            return Err(io::Error::other("The backup path changed. Scan and verify it again."));
        }
        let file = options.open(path)?;
        if Self::read(&file)? != *self {
            return Err(io::Error::other("The backup changed. Scan and verify it again."));
        }
        Ok(file)
    }
}

#[derive(serde::Serialize, serde::Deserialize)]
pub(crate) struct GuidedUndo {
    pub entry: String,
    pub size: u64,
    pub crc: u32,
    pub maps: Vec<String>,
}

pub(crate) fn guided_undo(targets: &Targets) -> io::Result<Option<GuidedUndo>> {
    let Some(path) = targets.found_undo() else { return Ok(None) };
    targets.check_physical(&path)?;
    let mut manifest = read_undo_manifest(&mut open_zip(&path)?)?;
    Ok(serde_json::from_value(
        manifest.get_mut("guided").map(serde_json::Value::take).unwrap_or_default(),
    )?)
}

pub(crate) fn restore_survivor(file: File, targets: &Targets, entry: &str, size: u64, crc: u32, maps: Vec<String>) -> io::Result<()> {
    let mut archive = checked_zip(file)?;
    {
        let profile = archive.by_name(entry)?;
        if !has_suffix_ci(entry, ".arkprofile")
            || !crate::paths::valid_transfer_component(entry)
            || size == 0
            || size > 64 * 1024 * 1024
            || profile.size() != size
            || profile.crc32() != crc
            || io::copy(&mut profile.take(size + 1), &mut io::sink())? != size
        {
            return Err(io::Error::other("The reviewed survivor entry changed. Scan again."));
        }
    }
    let guided = GuidedUndo {
        entry: entry.into(),
        size,
        crc,
        maps,
    };
    let count = restore_open_archive(archive, targets, &Pick::One(entry.into()), Some(&guided), false, |_, _| Ok(()))?;
    if count != 1 {
        return Err(io::Error::other("The selected survivor was not restored."));
    }
    Ok(())
}

fn restore_open_archive(
    mut archive: zip::ZipArchive<File>,
    targets: &Targets,
    pick: &Pick,
    guided: Option<&GuidedUndo>,
    allow_other: bool,
    save_queue: impl FnOnce(&[&str], usize) -> io::Result<()>,
) -> io::Result<usize> {
    check_expansion(&mut archive)?;
    if !allow_other && owner_of(archive.comment()) != Some(targets.owner.as_str()) {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "This backup was made by a different server or has no recorded owner. Confirm that you want to restore it to this server.",
        ));
    }
    let mut chosen = Vec::new();
    let mut destinations = HashSet::new();
    let world = format!("{}.ark", targets.map);
    let single_world = match pick {
        Pick::World => Some(world.as_str()),
        Pick::One(file) if has_suffix_ci(file, ".ark") => Some(file.as_str()),
        _ => None,
    };
    for i in 0..archive.len() {
        let entry = archive.by_index(i)?;
        if !ordinary_zip_file(&entry)? {
            continue;
        }
        let Some(safe) = entry.enclosed_name() else { continue };
        let name = safe.to_string_lossy().replace('\\', "/");
        // A world alone can be incomplete if the archive also contains uncheckpointed pages.
        // Never install a sidecar itself, even without its world or as a parent directory.
        if single_world.is_some_and(|file| sidecar_world(&name).is_some_and(|base| base.eq_ignore_ascii_case(file)))
            && (has_suffix_ci(&name, "-journal") || (has_suffix_ci(&name, "-wal") && entry.size() > 0))
        {
            return Err(io::Error::other(format!(
                "The world may need {name} for recovery. Choose a backup made after a clean save."
            )));
        }
        // Normal Backups restores include companion spares. Guided recovery has
        // approval for just the one reviewed, checksum-verified archive member.
        if guided.map_or_else(|| picked(&name, pick), |exact| entry.name().is_ok_and(|raw| raw == exact.entry)) && !is_undo_name(&name) {
            if *pick == Pick::World && !name.eq_ignore_ascii_case(&world) {
                continue;
            }
            if name.split('/').any(|part| sidecar_world(part).is_some()) {
                return Err(io::Error::other(format!(
                    "Cannot restore a SQLite world sidecar: {name}. Choose a backup made after a clean save."
                )));
            }
            if entry.size() == 0 && critical_save(&name) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("The backup contains an empty save: {name}"),
                ));
            }
            cluster_matches(&name, &targets.cluster_id)?;
            let path = targets.place(&name);
            // Different archive names can resolve to the same file, including legacy settings names.
            if (*pick == Pick::World && !chosen.is_empty()) || !destinations.insert(crate::paths::host::key(&path)) {
                return Err(io::Error::other(format!(
                    "The backup would replace {} more than once",
                    path.display()
                )));
            }
            chosen.push((i, path));
        }
    }
    // Nothing to bring back mustn't cost the undo of the last real restore.
    if chosen.is_empty() {
        if *pick == Pick::World {
            return Err(io::Error::other(format!("The backup has no nonempty {world} at its top level")));
        }
        return Ok(0);
    }
    let _turn = turn_for(targets, chosen.iter().map(|(_, path)| path));
    let undo_file = targets.undo_file();
    let note = targets.queue_note();
    // Every place is checked on disk before anything is written, the undo included.
    let unfinished = undo_file.with_extension("part");
    let legacy_undo = targets.legacy_undo_file();
    let beside: Vec<PathBuf> = chosen.iter().flat_map(|(_, path)| sidecars(path)).collect();
    for (_, path) in &chosen {
        if path
            .ancestors()
            .skip(1)
            .any(|parent| destinations.contains(&crate::paths::host::key(parent)))
        {
            return Err(io::Error::other(format!(
                "The backup uses a file as a folder for {}",
                path.display()
            )));
        }
    }
    drop(destinations);
    for path in chosen
        .iter()
        .map(|(_, path)| path)
        .chain(&beside)
        .chain([&undo_file, &legacy_undo, &note, &unfinished, &targets.saves])
    {
        targets.check_physical(path)?;
    }
    crate::config::QueuedEdits::protect_foreign_note(&note)?;
    fs::create_dir_all(&targets.saves)?;
    // After the worlds, so an undo puts each world back before the journal that goes with it.
    let replaced: Vec<&PathBuf> = chosen.iter().map(|(_, path)| path).chain(&beside).collect();
    let settings: Vec<_> = ["Game.ini", "GameUserSettings.ini"]
        .into_iter()
        .filter(|file| {
            let dest = targets.ini.join(file);
            chosen.iter().any(|(_, path)| *path == dest)
        })
        .collect();
    let made = write_undo(&replaced, targets, &unfinished, guided).and_then(|()| {
        if settings.is_empty() {
            fs::rename(&unfinished, &undo_file)?;
            let _ = fs::remove_file(&note);
            Ok(())
        } else {
            install_settings_undo(&unfinished, &undo_file, &note, || save_queue(&settings, chosen.len()))
        }
    });
    if made.is_err() {
        // A full disk must not leave a save-sized half file in the saves folder.
        let _ = fs::remove_file(&unfinished);
    }
    made?;
    // An older version's undo would otherwise turn up again once this one is used.
    if legacy_undo != undo_file && fs::symlink_metadata(&legacy_undo).is_ok_and(|m| m.is_file() && !crate::paths::is_reparse(&m)) {
        let _ = fs::remove_file(&legacy_undo);
    }
    let recovery = |error: io::Error| {
        if !settings.is_empty() && note.is_file() {
            io::Error::other(format!(
                "{error}. Use Undo last restore on the Backups page to recover the waiting changes before starting the server."
            ))
        } else {
            error
        }
    };
    let aside = set_aside(chosen.iter().map(|(_, path)| path)).map_err(recovery)?;
    for (done, (i, path)) in chosen.iter().enumerate() {
        let parent = path.parent().map_or(Ok(()), fs::create_dir_all);
        if let Err(error) = parent
            .and_then(|()| verify_parent_beneath(targets, path))
            .and_then(|()| replace_entry(&mut archive.by_index(*i)?, path))
        {
            put_back(&aside[done..]);
            if done == 0 {
                return Err(recovery(error));
            }
            // Never PermissionDenied, which says the backup is another server's.
            return Err(io::Error::other(format!(
                "it stopped after {done} of {} files, at {}: {error}. The files before it were already replaced, so the server's files are now a mix. Use Undo last restore on the Backups page to go back before starting it",
                chosen.len(), path.display()
            )));
        }
    }
    Ok(chosen.len())
}

/// Keep the preceding Undo and its note together until the new queue is on disk. Both moves
/// stay within one directory, even for a multi-gigabyte world. No live files have changed yet.
fn install_settings_undo(unfinished: &Path, undo: &Path, note: &Path, save_queue: impl FnOnce() -> io::Result<()>) -> io::Result<()> {
    let suffix = crate::secure::to_hex(&crate::secure::random_bytes(12));
    let mut previous = Vec::new();
    let mut installed = false;
    let result = (|| {
        for path in [undo, note] {
            match fs::symlink_metadata(path) {
                Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                Err(e) => return Err(e),
                Ok(meta) if !meta.is_file() => return Err(io::Error::other("The previous Undo path isn't a regular file")),
                Ok(_) => {}
            }
            let kept = path.with_extension(format!("{suffix}.previous"));
            fs::rename(path, &kept)?;
            previous.push((path, kept));
        }
        fs::rename(unfinished, undo)?;
        installed = true;
        save_queue()
    })();
    if let Err(error) = result {
        if installed {
            let _ = fs::remove_file(note);
            let _ = fs::remove_file(undo);
        }
        let mut failures = Vec::new();
        for (path, kept) in previous {
            if let Err(why) = fs::rename(&kept, path) {
                failures.push(format!("{} ({why})", kept.display()));
            }
        }
        if !failures.is_empty() {
            return Err(io::Error::other(format!(
                "{error}. Previous Undo files could not be moved back from {}",
                failures.join(", ")
            )));
        }
        return Err(error);
    }
    for (_, kept) in previous {
        let _ = fs::remove_file(kept);
    }
    Ok(())
}

/// What SQLite leaves beside the world `path` when a save is cut short. It finds them by name alone
/// and replays them into whatever world lies there (https://www.sqlite.org/howtocorrupt.html, 1.4).
fn sidecars(path: &Path) -> Vec<PathBuf> {
    if !path.extension().is_some_and(|x| x.eq_ignore_ascii_case("ark")) {
        return Vec::new();
    }
    // One that can't be looked at counts as there, so setting it aside fails before the world changes.
    let there = |path: &PathBuf| !matches!(fs::symlink_metadata(path), Err(e) if e.kind() == io::ErrorKind::NotFound);
    ["-journal", "-wal", "-shm"]
        .into_iter()
        .map(|suffix| sidecar_path(path, suffix))
        .filter(there)
        .collect()
}

/// Renames what lies beside each of `worlds` out of the game's reach, and gives for each the old and
/// new names. The stamp in the new one keeps it out of backups. If one won't go, none do.
fn set_aside<'a>(worlds: impl Iterator<Item = &'a PathBuf>) -> io::Result<Vec<Vec<(PathBuf, PathBuf)>>> {
    let mut all = Vec::new();
    for world in worlds {
        all.push(Vec::new());
        for path in sidecars(world) {
            let name = path.file_name().unwrap_or_default().to_string_lossy().into_owned();
            match rename_to_free(&path, Local::now(), |at| {
                path.with_file_name(format!("{name}_{}.aside", at.format(STAMP)))
            }) {
                Ok(moved) => all.last_mut().expect("the current world has a move list").push((path, moved)),
                Err(error) => {
                    put_back(&all);
                    return Err(io::Error::other(format!(
                        "{name}, left by a save that was cut short, couldn't be moved aside, so nothing was replaced: {error}"
                    )));
                }
            }
        }
    }
    Ok(all)
}

/// Gives worlds that weren't replaced after all what was set aside for them.
fn put_back(aside: &[Vec<(PathBuf, PathBuf)>]) {
    for (path, moved) in aside.iter().flatten() {
        if fs::symlink_metadata(path).is_err() {
            let _ = fs::rename(moved, path);
        }
    }
}

/// Zips the files a restore would replace, with a list of where each came from.
fn write_undo(replaced: &[&PathBuf], targets: &Targets, unfinished: &Path, guided: Option<&GuidedUndo>) -> io::Result<()> {
    // A fresh file, never one already there, as a link left under that name would take the write elsewhere.
    let _ = fs::remove_file(unfinished);
    let mut undo = ZipWriter::new(File::options().write(true).create_new(true).open(unfinished)?);
    // A token of its own, so a queue note can say which undo it goes with whatever the file's size and time are.
    undo.set_comment(crate::secure::to_hex(&crate::secure::random_bytes(12)))?;
    let mut manifest = Vec::new();
    for (number, path) in replaced.iter().enumerate() {
        let (root, rest) = targets.relative(path)?;
        let existed = if let Some(mut source) = open_undo_source(targets, path, root, &rest)? {
            undo.start_file(format!("files/{number}"), timed_zip_options(source.metadata()?.modified()?)?)?;
            if is_ini(path) {
                undo.write_all(&portable_ini(&read_backup_ini(&mut source)?, None)?)?;
            } else {
                io::copy(&mut source, &mut undo)?;
            }
            true
        } else {
            false
        };
        manifest.push(serde_json::json!({ "in": root, "path": rest, "existed": existed, "index": number }));
    }
    let has_cluster = manifest.iter().any(|item| item["in"] == "cluster");
    let cluster_path = if has_cluster {
        Some(crate::paths::resolve(&targets.cluster.join("clusters").join(&targets.cluster_id))?)
    } else {
        None
    };
    let mut manifest = serde_json::json!({ "owner": targets.owner, "cluster": targets.cluster, "clusterPath": cluster_path, "clusterId": targets.cluster_id, "files": manifest });
    if let Some(record) = guided {
        manifest["guided"] = serde_json::to_value(record)?;
    }
    undo.start_file("manifest.json", zip_options())?;
    undo.write_all(serde_json::to_string(&manifest)?.as_bytes())?;
    undo.finish()?.sync_all()
}

/// How long ago the restore that can be undone happened. None when that can't be told.
pub fn undo_age(targets: &Targets) -> Option<std::time::Duration> {
    let modified = targets
        .found_undo()
        .map(fs::metadata)
        .and_then(|m| m.and_then(|m| m.modified()).ok());
    modified.and_then(|at| at.elapsed().ok())
}

/// Whether undoing the last restore changes cluster files, which an undo that can't be read may.
pub(crate) fn undo_holds_cluster(targets: &Targets) -> bool {
    undo_holds(targets, |root, path| root != "saved" || starts_clusters(path))
}

/// Whether undoing it changes files of a world: anything in a folder below Saved but the settings, mod data or cluster.
pub(crate) fn undo_holds_saves(targets: &Targets) -> bool {
    undo_holds(targets, |root, path| {
        root == "saved"
            && path.components().count() > 1
            && !["Config", "SaveGames", "clusters"]
                .iter()
                .any(|folder| path.iter().next().is_some_and(|first| first.eq_ignore_ascii_case(folder)))
    })
}

pub(crate) fn undo_touches_tree(targets: &Targets, folder: &Path) -> bool {
    undo_holds(targets, |root, path| {
        targets
            .absolute(root, path)
            .and_then(|path| crate::paths::within(&path, folder))
            .unwrap_or(true)
    })
}

const MAX_UNDO_MANIFEST: u64 = 16 << 20;

fn read_undo_manifest(archive: &mut zip::ZipArchive<File>) -> io::Result<serde_json::Value> {
    let mut text = String::new();
    let entry = archive.by_name("manifest.json")?;
    if entry.size() > MAX_UNDO_MANIFEST {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "The undo manifest is too large"));
    }
    io::Read::read_to_string(&mut io::Read::take(entry, MAX_UNDO_MANIFEST + 1), &mut text)?;
    if text.len() as u64 > MAX_UNDO_MANIFEST {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "The undo manifest is too large"));
    }
    Ok(serde_json::from_str(&text)?)
}

fn undo_holds(targets: &Targets, what: impl Fn(&str, &Path) -> bool) -> bool {
    let Some(file) = targets.found_undo() else { return false };
    let read = || -> io::Result<serde_json::Value> { read_undo_manifest(&mut open_zip(&file)?) };
    // An older version's list has whole paths, which can lie anywhere.
    read().map_or(true, |manifest| {
        manifest["files"].as_array().is_none_or(|items| {
            items.iter().any(|item| {
                item["in"]
                    .as_str()
                    .is_none_or(|root| item["path"].as_str().is_none_or(|path| what(root, Path::new(path))))
            })
        })
    })
}

pub fn can_undo(targets: &Targets) -> bool {
    targets.found_undo().is_some()
}

/// Puts everything back as it was before the last restore, in the server `targets` describes now.
/// Returns the files it put back or removed.
pub fn undo_restore(targets: &Targets) -> io::Result<Vec<PathBuf>> {
    // The cluster folder's turn is known only once the undo is read, so it's read again with both.
    let mut with_cluster = false;
    loop {
        let _turn = if with_cluster {
            restore_turn(&[targets.saved(), &targets.cluster])
        } else {
            restore_turn(&[targets.saved()])
        };
        if let Some(undone) = undo_in_turn(targets, with_cluster)? {
            return Ok(undone);
        }
        with_cluster = true;
    }
}

/// Where the files of an older version's undo, with whole paths, go back to: used only where they lie in this
/// server's folders.
fn legacy_places(targets: &Targets, items: &[serde_json::Value]) -> io::Result<Vec<PathBuf>> {
    let place = |item: &serde_json::Value| {
        let path = Path::new(item["path"].as_str().unwrap_or_default());
        if path == targets.saves.join(SETTINGS_FILE) {
            return Ok(targets.staged_settings());
        }
        let (root, rest) = targets.relative(path)?;
        targets.absolute(root, &rest)
    };
    items.iter().map(place).collect()
}

/// The files of an undo this version made and where they go back to: only those of this server, and of its cluster
/// where that is still the one the restore changed.
fn manifest_places<'a>(targets: &Targets, manifest: &'a serde_json::Value) -> io::Result<(&'a Vec<serde_json::Value>, Vec<PathBuf>)> {
    if manifest["owner"].as_str() != Some(targets.owner.as_str()) {
        return Err(io::Error::other(
            "That restore was made by another server, such as the one this was copied from",
        ));
    }
    let items = manifest["files"]
        .as_array()
        .ok_or_else(|| io::Error::other("The undo doesn't list its files"))?;
    let mut cluster_entries = false;
    let places = items
        .iter()
        .map(|item| {
            let root = item["in"].as_str().unwrap_or_default();
            let rest = Path::new(item["path"].as_str().unwrap_or_default());
            cluster_entries |= root == "cluster" || (root == "saved" && starts_clusters(rest));
            targets.absolute(root, rest)
        })
        .collect::<io::Result<Vec<PathBuf>>>()?;
    if cluster_entries {
        let recorded = manifest["clusterPath"].as_str().map(Path::new);
        if manifest["clusterId"]
            .as_str()
            .is_none_or(|id| !id.eq_ignore_ascii_case(&targets.cluster_id))
            || recorded.is_none_or(|path| {
                !crate::paths::Real::of(&targets.cluster.join("clusters").join(&targets.cluster_id))
                    .is_ok_and(|now| now == crate::paths::Real::from_resolved(path))
            })
        {
            return Err(io::Error::other(
                "The cluster changed or its identity was not recorded by that restore, so it can't be undone",
            ));
        }
    }
    Ok((items, places))
}

/// Undoes the last restore while holding its turn, or returns None when it needs the cluster folder's too.
fn undo_in_turn(targets: &Targets, with_cluster: bool) -> io::Result<Option<Vec<PathBuf>>> {
    let file = targets
        .found_undo()
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "There is no restore to undo"))?;
    targets.check_physical(&file)?;
    let mut archive = open_zip(&file)?;
    check_expansion(&mut archive)?;
    let manifest = read_undo_manifest(&mut archive)?;
    // Every place is checked before any file changes.
    let (items, places) = if let Some(items) = manifest.as_array() {
        (items, legacy_places(targets, items)?)
    } else {
        manifest_places(targets, &manifest)?
    };
    if !with_cluster && touches_cluster(targets, places.iter()) {
        return Ok(None);
    }
    // Resolved again now, on disk, as a folder may have been redirected since the restore.
    for path in &places {
        for base in [targets.saved(), targets.cluster.as_path()] {
            if let Ok(rest) = path.strip_prefix(base) {
                if starts_clusters(rest) {
                    cluster_matches(&rest.to_string_lossy().replace('\\', "/"), &targets.cluster_id)?;
                    // Legacy absolute records must still name the same cluster location.
                    if !path.starts_with(targets.cluster.join("clusters")) {
                        return Err(io::Error::other(
                            "The cluster folder has changed since that restore, so it can't be undone",
                        ));
                    }
                }
            }
        }
        targets.check_physical(path)?;
    }
    if let Some(value) = manifest.get("guided") {
        let guided: GuidedUndo = serde_json::from_value(value.clone())?;
        let current = targets.saves.join(&guided.entry);
        if places.len() != 1 || places[0] != current || !crate::paths::valid_transfer_component(&guided.entry) {
            return Err(io::Error::other("The survivor Undo no longer matches this map."));
        }
        let mut profile = File::open(current)?;
        if profile.metadata()?.len() != guided.size || checksum(&mut profile)? != guided.crc {
            return Err(io::Error::other(
                "The recovered survivor has changed. Investigate again before replacing it.",
            ));
        }
    }
    // Any journal there now goes with the world being taken away again.
    let aside = set_aside(places.iter())?;
    for (done, (item, path)) in items.iter().zip(&places).enumerate() {
        let put = if item["existed"].as_bool().unwrap_or(false) {
            let name = format!("files/{}", item["index"].as_u64().unwrap_or(0));
            path.parent()
                .map_or(Ok(()), fs::create_dir_all)
                .and_then(|()| verify_parent_beneath(targets, path))
                .and_then(|()| {
                    archive
                        .by_name(&name)
                        .map_err(io::Error::from)
                        .and_then(|mut entry| replace_entry(&mut entry, path))
                })
        } else {
            verify_parent_beneath(targets, path).and_then(|()| {
                if fs::symlink_metadata(path).is_ok_and(|m| m.is_file() && !crate::paths::is_reparse(&m)) {
                    fs::remove_file(path)
                } else {
                    Ok(())
                }
            })
        };
        if let Err(error) = put {
            put_back(&aside[done..]);
            return Err(error);
        }
    }
    drop(archive);
    fs::remove_file(file)?;
    Ok(Some(places))
}

/// Settings backups, newest first, for the list on the Backups page.
pub fn list_settings(folder: &Path) -> Vec<(PathBuf, DateTime<Local>)> {
    SettingsFolder::list(folder)
        .into_iter()
        .filter(|(p, _)| is_settings_backup(p))
        .collect()
}

/// Brings the two settings files back from a settings backup. The files as they are now are zipped
/// first, so a wrong pick can be undone.
/// Returns how many files came back.
#[cfg(test)]
pub fn restore_settings(archive: &Path, ini_dir: &Path, folder: &Path, keep: usize) -> io::Result<usize> {
    let (count, safety) = restore_settings_keeping_with(archive, ini_dir, folder, |_| Ok(()))?;
    if let Some(safety) = safety.as_deref() {
        prune_settings_keeping(folder, keep.max(1).saturating_add(1), Some(safety));
    }
    Ok(count)
}

/// Makes the safety ZIP, calls `before_write` with its path, then restores the INIs. Does not
/// prune: the caller must be able to keep the restore archive and notes if its queue commit fails.
pub(crate) fn restore_settings_keeping_with(
    archive: &Path,
    ini_dir: &Path,
    folder: &Path,
    before_write: impl FnOnce(Option<&Path>) -> io::Result<()>,
) -> io::Result<(usize, Option<PathBuf>)> {
    let mut zip = open_zip(archive)?;
    check_expansion(&mut zip)?;
    let wanted = ["GameUserSettings.ini", "Game.ini"];
    let inside: Vec<&str> = wanted.iter().copied().filter(|name| zip.index_for_name(name).is_some()).collect();
    if inside.is_empty() {
        return Err(io::Error::other("That backup holds no settings files"));
    }
    // Only the files that exist are saved, so one present file is never lost because the other is missing.
    for name in wanted {
        crate::paths::ensure_inside(&ini_dir.join(name), ini_dir)?;
    }
    let current: Vec<(&str, PathBuf)> = wanted
        .iter()
        .map(|name| (*name, ini_dir.join(name)))
        .filter(|(_, path)| path.is_file())
        .collect();
    let safety = if current.is_empty() {
        None
    } else {
        create_settings(&current, folder, usize::MAX)?
    };
    before_write(safety.as_deref())?;
    fs::create_dir_all(ini_dir)?;
    for name in &inside {
        replace_entry(&mut zip.by_name(name)?, &ini_dir.join(name))?;
    }
    Ok((inside.len(), safety))
}

/// Where the edits waiting for the next start that restoring over a settings backup dropped are kept, beside
/// the backup of the files it replaced.
pub fn settings_queue_note(backup: &Path) -> PathBuf {
    backup.with_extension("queue.json")
}

/// Deletes one backup file, but only a zip that sits directly in `folder`.
pub fn delete_backup_file(folder: &Path, file: &Path) -> io::Result<()> {
    let inside = file.parent() == Some(folder) && stamp_of(file).is_some();
    if !inside {
        return Err(io::Error::other("That file is not one of this server's backups"));
    }
    remove_backup_file(file)
}

/// Deletes one player zip, but only one that sits directly in `folder` and reads as a player backup.
pub fn delete_player_backup(folder: &Path, file: &Path) -> io::Result<()> {
    if file.parent() != Some(folder) || parse_player_zip(file).is_none() {
        return Err(io::Error::other("That file is not one of this server's player backups"));
    }
    fs::remove_file(file)
}

/// Player profile backups live in this folder inside the server's backup folder.
pub const PLAYER_FOLDER: &str = "PlayerProfile";
/// Number of archives to keep per player.
pub const PLAYER_KEEP: std::ops::RangeInclusive<u32> = 1..=100;
pub const PLAYER_KEEP_DEFAULT: u32 = 10;
/// Allow the game to finish writing the profile after a join or departure.
pub const PLAYER_SETTLE_SECONDS: u64 = 20;
/// Retry a busy profile within a bounded window.
const PLAYER_READ_TRIES: u32 = 4;
const PLAYER_READ_WAIT_MS: u64 = 5000;
const PLAYER_STAMP: &str = "%Y%m%d%H%M%S";

/// Makes a player's name safe to use as a file name. Every character
/// Windows won't take becomes an underscore. A dash goes too, because the name is parsed back out
/// of a dash separated file name.
pub fn clean_file_name(name: &str) -> String {
    let cleaned: String = name
        .chars()
        .map(|c| if c.is_control() || "<>:\"/\\|?*-".contains(c) { '_' } else { c })
        .collect();
    let cleaned = cleaned.trim().trim_end_matches('.').to_string();
    if cleaned.is_empty() {
        "Player".into()
    } else {
        cleaned
    }
}

/// Only a plain id is used to build a path, so an odd one from a log line can't reach another folder.
pub fn player_id_ok(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
        && crate::paths::valid_transfer_component(id)
}

/// `status-yyyyMMddHHmmss-name-id.zip`. The status is
/// `connect` or `disconnect`.
pub fn player_zip_name(status: &str, at: DateTime<Local>, name: &str, id: &str) -> String {
    format!("{status}-{}-{}-{id}.zip", at.format(PLAYER_STAMP), clean_file_name(name))
}

/// One zip of a player's profile.
#[derive(Clone, Debug, PartialEq)]
pub struct PlayerBackup {
    pub path: PathBuf,
    pub status: String,
    pub at: Option<DateTime<Local>>,
    pub name: String,
    pub id: String,
}

/// Reads a player zip's name back: four or more
/// dash separated parts, the id last and the name in between.
pub fn parse_player_zip(path: &Path) -> Option<PlayerBackup> {
    let file = path.file_name()?.to_str()?.strip_suffix(".zip")?;
    let parts: Vec<&str> = file.split('-').collect();
    if parts.len() < 4 || !player_id_ok(parts[parts.len() - 1]) {
        return None;
    }
    let at = NaiveDateTime::parse_from_str(parts[1], PLAYER_STAMP)
        .ok()
        .and_then(|t| local_time(&Local, t));
    Some(PlayerBackup {
        path: path.to_path_buf(),
        status: parts[0].to_string(),
        at,
        name: parts[2..parts.len() - 1].join("-"),
        id: parts[parts.len() - 1].to_string(),
    })
}

/// Every player zip in the folder, newest first.
pub fn list_players(folder: &Path) -> Vec<PlayerBackup> {
    list_players_sized(folder).into_iter().map(|(backup, _)| backup).collect()
}

/// The same, with the size of each as the folder listing gives it.
pub fn list_players_sized(folder: &Path) -> Vec<(PlayerBackup, u64)> {
    let found = fs::read_dir(folder)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| Some((parse_player_zip(&e.path())?, e.metadata().ok()?.len())));
    let mut found: Vec<(PlayerBackup, u64)> = found.filter(|(_, size)| *size > 0).collect();
    found.sort_by_cached_key(|(b, _)| std::cmp::Reverse((b.at, b.path.clone())));
    found
}

/// The file in the saves folder that a player zip is made from.
pub fn profile_file(saves: &Path, id: &str) -> PathBuf {
    saves.join(format!("{id}.arkprofile"))
}

/// Zips one player's profile into `folder`, then trims that player's zips to `keep`. Nothing is
/// made when the player's `.arkprofile` file is missing.
pub fn create_player(saves: &Path, folder: &Path, status: &str, name: &str, id: &str, keep: usize) -> io::Result<Option<PathBuf>> {
    if !player_id_ok(id) {
        return Ok(None);
    }
    let source = profile_file(saves, id);
    if !source.is_file() {
        return Ok(None);
    }
    let (bytes, modified) = read_busy_file(&source)?;
    // An empty profile holds no character, so it must never push out a zip that has one.
    if bytes.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "the profile file is empty, so it was not backed up",
        ));
    }
    fs::create_dir_all(folder)?;
    let started = Local::now();
    let zip_name = |at: DateTime<Local>| folder.join(player_zip_name(status, at, name, id));
    let part = zip_name(started).with_extension(format!("{}.part", NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)));
    let mut zip = ZipWriter::new(File::create_new(&part)?);
    let written = (|| {
        zip.start_file(format!("{id}.arkprofile"), timed_zip_options(modified)?)?;
        zip.write_all(&bytes)?;
        zip.finish()?.sync_all()?;
        rename_to_free(&part, started, zip_name)
    })();
    let path = match written {
        Ok(path) => path,
        Err(error) => {
            let _ = fs::remove_file(&part);
            return Err(error);
        }
    };
    prune_player_keeping(folder, id, keep, Some(&path));
    Ok(Some(path))
}

fn read_timed_file(path: &Path) -> io::Result<(Vec<u8>, SystemTime)> {
    let mut file = File::open(path)?;
    let modified = file.metadata()?.modified()?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    Ok((bytes, modified))
}

fn read_busy_file(path: &Path) -> io::Result<(Vec<u8>, SystemTime)> {
    let mut tries = 0;
    loop {
        match read_timed_file(path) {
            Ok(file) => return Ok(file),
            Err(error) => {
                tries += 1;
                if tries >= PLAYER_READ_TRIES || error.kind() == io::ErrorKind::NotFound {
                    return Err(error);
                }
                thread::sleep(StdDuration::from_millis(PLAYER_READ_WAIT_MS));
            }
        }
    }
}

/// Which of a player's zips go: the oldest beyond `keep`, as `DeleteOldPlayerProfileBackups` does.
/// Other players' zips are never touched, and the newest one always stays.
/// `made`, the zip just made, always stays and counts toward `keep`, as the clock going back can make
/// it look older than the rest.
pub fn player_zips_to_prune(all: &[PlayerBackup], id: &str, keep: usize, made: Option<&Path>) -> Vec<PathBuf> {
    let theirs = all.iter().filter(|b| b.id == id);
    let room = if made.is_some_and(|made| all.iter().any(|b| b.id == id && b.path == made)) {
        keep.max(1) - 1
    } else {
        keep.max(1)
    };
    theirs
        .filter(|b| Some(b.path.as_path()) != made)
        .skip(room)
        .map(|b| b.path.clone())
        .collect()
}

#[cfg(test)]
pub fn prune_player(folder: &Path, id: &str, keep: usize) -> usize {
    prune_player_keeping(folder, id, keep, None)
}

fn prune_player_keeping(folder: &Path, id: &str, keep: usize, made: Option<&Path>) -> usize {
    player_zips_to_prune(&list_players(folder), id, keep, made)
        .into_iter()
        .filter(|p| fs::remove_file(p).is_ok())
        .count()
}

fn player_entry_id(name: &str) -> Option<&str> {
    name.strip_suffix(".arkprofile").filter(|id| player_id_ok(id))
}

/// Puts a player's profile back. The one it replaces is zipped first, so the swap can be reversed.
pub fn restore_player(zip_path: &Path, saves: &Path, folder: &Path) -> io::Result<usize> {
    let info = parse_player_zip(zip_path).ok_or_else(|| io::Error::other("That is not a player profile backup"))?;
    let mut zip = open_zip(zip_path)?;
    if zip.len() != 1 {
        return Err(io::Error::other("The backup must contain only the selected player's profile"));
    }
    let mut entry = zip.by_index(0)?;
    if player_entry_id(&entry.name()?) != Some(info.id.as_str()) {
        return Err(io::Error::other("The profile in the backup belongs to a different player"));
    }
    if !ordinary_zip_file(&entry)? || entry.size() == 0 || entry.size() > 512 << 20 {
        return Err(io::Error::other(
            "The backed up player profile is empty, too large or isn't a regular file",
        ));
    }
    let path = profile_file(saves, &info.id);
    crate::paths::ensure_inside(&path, saves)?;
    fs::create_dir_all(saves)?;
    // An empty profile has nothing to save first, and mustn't stop the good one coming back.
    match create_player(saves, folder, "restore", &info.name, &info.id, usize::MAX) {
        Err(error) if error.kind() == io::ErrorKind::InvalidData && fs::metadata(&path).is_ok_and(|m| m.len() == 0) => {}
        other => {
            other?;
        }
    }
    replace_entry(&mut entry, &path)?;
    Ok(1)
}

/// The app's own log keeps this many files, newest first, and nothing older than this many days.
pub const LOGS_KEPT: usize = 50;
pub const LOG_DAYS: u64 = 30;

/// Deletes files in `dir` named `prefix...log` beyond the newest `keep`, and any older than `days`.
/// A file that won't delete is left. Returns how many went.
pub fn prune_logs(dir: &Path, prefix: &str, keep: usize, days: u64, now: std::time::SystemTime) -> usize {
    let mut found: Vec<(PathBuf, std::time::SystemTime)> = fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            name.starts_with(prefix) && name.ends_with(".log")
        })
        .filter_map(|e| {
            let meta = e.metadata().ok()?;
            // The last write, not the creation: a rotated log keeps the creation time of the file it was.
            Some((e.path(), meta.modified().or_else(|_| meta.created()).ok()?))
        })
        .collect();
    found.sort_by_key(|(_, at)| std::cmp::Reverse(*at));
    let cutoff = now.checked_sub(StdDuration::from_secs(days.saturating_mul(24 * 3600)));
    let going = found
        .iter()
        .enumerate()
        .filter(|(i, (_, at))| *i >= keep || cutoff.is_some_and(|cutoff| *at < cutoff));
    going.filter(|(_, (path, _))| fs::remove_file(path).is_ok()).count()
}

/// Old server logs: the archived copies and any other `.log` beside the live one. The files the
/// game is writing now are never listed, so clearing is safe while the server runs.
pub fn old_server_logs(logs_dir: &Path) -> Vec<PathBuf> {
    let is_log = |p: &PathBuf| p.is_file() && p.extension().is_some_and(|e| e.eq_ignore_ascii_case("log"));
    let live = |p: &PathBuf| {
        p.file_name()
            .is_some_and(|n| n.eq_ignore_ascii_case("ShooterGame.log") || n.eq_ignore_ascii_case("ShooterGame_2.log"))
    };
    let beside = fs::read_dir(logs_dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|p| is_log(p) && !live(p));
    let archived = fs::read_dir(logs_dir.join("Archive"))
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(is_log);
    beside.chain(archived).collect()
}

/// Crash reports the game left beside its logs.
pub fn crash_logs(logs_dir: &Path) -> Vec<PathBuf> {
    let is_crash = |p: &PathBuf| p.is_file() && p.extension().is_some_and(|e| e.eq_ignore_ascii_case("crashstack"));
    fs::read_dir(logs_dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(is_crash)
        .collect()
}

/// Deletes files, returning how many went and how many bytes they held.
pub fn remove_files(files: &[PathBuf]) -> (usize, u64) {
    let mut done = (0, 0);
    for file in files {
        let size = fs::metadata(file).map_or(0, |m| m.len());
        if fs::remove_file(file).is_ok() {
            done = (done.0 + 1, done.1 + size);
        }
    }
    done
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod player_and_log_tests;

#[cfg(test)]
mod review_tests;
