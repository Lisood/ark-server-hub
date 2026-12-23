//! What the comparison and the mod checks work out, apart from how they are drawn. Values that can hold a
//! credential are dropped as a file is read, so nothing made from them can show or keep one.
use crate::catalog::{self, Kind, Setting};
use crate::config::Server;
use crate::{ini, launch, mods, settings_file};
use chrono::{DateTime, Local};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::Path;
use std::sync::Mutex;

pub(super) const FILES: [&str; 2] = ["Game.ini", "GameUserSettings.ini"];
/// A backup older than this is pointed out before a mod change.
const OLD_BACKUP_HOURS: i64 = 24;

/// One setting in either file. The section and name are in lower case, as the game ignores it.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub(super) struct Key {
    /// Its place in `FILES`.
    pub file: usize,
    pub section: String,
    pub name: String,
}

/// What one server has for a setting, each line's value in file order. Empty is not set, which is not the same
/// as a default written out.
#[derive(Clone, Debug, Default, PartialEq)]
pub(super) struct Found {
    pub next: Vec<String>,
    pub disk: Vec<String>,
    /// It repeats by design, so a copy can't replace one line.
    pub list: bool,
}

struct Line {
    section: String,
    name: String,
    values: Vec<String>,
    list: bool,
}

type Lines = BTreeMap<(String, String), Line>;

fn lines(text: &str, repeatable: &[String]) -> Lines {
    ini::entries_with(text, repeatable)
        .into_iter()
        .map(|entry| {
            let values = entry
                .lines
                .iter()
                .filter_map(|line| line.split_once('='))
                .map(|(_, value)| value.trim().to_string())
                .collect();
            let key = (entry.section.to_lowercase(), entry.key.to_lowercase());
            let line = Line {
                section: entry.section,
                name: entry.key,
                values,
                list: entry.list,
            };
            (key, line)
        })
        .collect()
}

#[derive(Default)]
struct Settings {
    found: BTreeMap<(String, String), (String, String, Found)>,
    hidden: HashSet<(String, String)>,
    ambiguous_points: bool,
}

const POINTS: &str = "OverridePlayerLevelEngramPoints";
const MODE: &str = "/script/shootergame.shootergamemode";

fn ambiguous_points(text: &str) -> bool {
    ini::rows(text)
        .map(str::trim)
        .filter(|line| line.starts_with('[') && line.trim_matches(['[', ']']).eq_ignore_ascii_case(MODE))
        .nth(1)
        .is_some()
        || ini::in_section(text, MODE).any(|line| {
            let key = line.split_once('=').map_or(line, |pair| pair.0).trim();
            key.starts_with(['+', '-', '!', '.']) && key.trim_start_matches(['+', '-', '!', '.']).trim().eq_ignore_ascii_case(POINTS)
        })
}

/// Replace just the reviewed entries, retaining the spelling and bytes of
/// unrelated keys (including any with the same prefix), comments and endings.
fn replace_points(text: &str, values: &[String]) -> String {
    let mut out = String::with_capacity(text.len());
    let mut inside = false;
    let mut placed = false;
    let append = |out: &mut String, newline: &str| {
        for value in values {
            out.push_str(POINTS);
            out.push('=');
            out.push_str(value);
            out.push_str(newline);
        }
    };
    let mut newline = if text.contains("\r\n") {
        "\r\n"
    } else if text.contains('\r') {
        "\r"
    } else {
        "\n"
    };
    for row in ini::rows(text) {
        let line = row.trim();
        if line.starts_with('[') {
            inside = line.trim_matches(['[', ']']).eq_ignore_ascii_case(MODE);
            out.push_str(row);
            if inside && !values.is_empty() {
                if row.ends_with("\r\n") {
                    newline = "\r\n";
                } else if row.ends_with('\r') {
                    newline = "\r";
                } else if row.ends_with('\n') {
                    newline = "\n";
                } else {
                    out.push_str(newline);
                }
                append(&mut out, newline);
                placed = true;
            }
        } else if !(inside && line.split_once('=').is_some_and(|(key, _)| key.trim().eq_ignore_ascii_case(POINTS))) {
            out.push_str(row);
        }
    }
    if !placed && !values.is_empty() {
        if !out.is_empty() && !out.ends_with(['\r', '\n']) {
            out.push_str(newline);
        }
        out.push_str(&format!("[{MODE}]{newline}"));
        append(&mut out, newline);
    }
    out
}

fn settings(disk: &str, next: &str, repeatable: &[String]) -> Settings {
    let mut out = Settings {
        ambiguous_points: ambiguous_points(next),
        ..Settings::default()
    };
    let mut on_disk = lines(disk, repeatable);
    let mut waiting = lines(next, repeatable);
    let keys: BTreeSet<_> = on_disk.keys().chain(waiting.keys()).cloned().collect();
    for key in keys {
        let (disk, next) = (on_disk.remove(&key), waiting.remove(&key));
        let every = [&disk, &next];
        let secret = every
            .iter()
            .filter_map(|line| line.as_ref())
            .any(|line| line.values.iter().any(|value| settings_file::is_secret(&line.name, value)));
        if secret {
            out.hidden.insert(key);
            continue;
        }
        let list = every.iter().filter_map(|line| line.as_ref()).any(|line| line.list);
        let Some((section, name)) = next
            .as_ref()
            .or(disk.as_ref())
            .map(|line| (line.section.clone(), line.name.clone()))
        else {
            continue;
        };
        let found = Found {
            next: next.map(|line| line.values).unwrap_or_default(),
            disk: disk.map(|line| line.values).unwrap_or_default(),
            list,
        };
        out.found.insert(key, (section, name, found));
    }
    out
}

pub(super) use crate::launch::{resolved_mods as mods_on, ResolvedMod as NextMod};

/// An earlier start to hold the next one against, and how to name it.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct Baseline {
    pub label: &'static str,
    pub mods: Vec<NextMod>,
}

/// One server as it was read: never its launch line or its files' text.
pub(super) struct Profile {
    pub endpoint: String,
    pub name: String,
    pub map: String,
    /// Other servers on the same install, which share its files.
    pub sharing: Vec<String>,
    settings: [Result<Settings, String>; 2],
    managed: HashSet<(String, String)>,
    pub mods: Vec<NextMod>,
    /// In the profile's list but switched off.
    pub off: Vec<u64>,
    /// Switched on in the profile, yet not on its launch line.
    pub replaced: Vec<u64>,
    /// Mods of seasonal events that aren't running now.
    event_mods: Vec<u64>,
    pub names: BTreeMap<u64, String>,
    pub inventory: Result<HashMap<u64, Option<u64>>, String>,
    pub baseline: Option<Baseline>,
    pub backup: Option<DateTime<Local>>,
    fetches: bool,
    clears: bool,
}

/// What `Profile::read` needs, copied out so no lock is held while the disk is read.
#[derive(Clone)]
pub(super) struct Source {
    pub index: usize,
    pub server: Server,
    pub sharing: Vec<String>,
    /// The line of the run being followed, when there is one.
    pub running: Option<String>,
    pub ready: Option<Vec<NextMod>>,
}

impl Profile {
    pub fn read(source: &Source, port: u16, repeatable: &[String]) -> Self {
        let Source {
            index,
            server,
            sharing,
            running,
            ready,
        } = source;
        let line = launch::arguments(server);
        let next = mods_on(&line);
        let ids: HashSet<u64> = next.iter().map(|m| m.id).collect();
        let baseline = ready
            .as_ref()
            .map(|mods| Baseline {
                label: "the last successful start",
                mods: mods.clone(),
            })
            .or_else(|| match running.as_deref().filter(|line| !line.trim().is_empty()) {
                Some(line) => Some(Baseline {
                    label: "the run going on now",
                    mods: mods_on(line),
                }),
                None => launch::launch_record_contents(server).map(|(_, line, _)| Baseline {
                    label: "the last recorded start",
                    mods: mods_on(&line),
                }),
            });
        let chosen = |off: bool| {
            let pick = move |id: &&u64| server.disabled_mods.contains(id) == off;
            server.mods.iter().filter(pick).copied().collect::<Vec<u64>>()
        };
        Profile {
            endpoint: server.endpoint.clone(),
            name: server.name.clone(),
            map: server.map.trim().to_string(),
            sharing: sharing.clone(),
            settings: FILES.map(|file| read_settings(server, *index, port, file, repeatable)),
            managed: launch::ini_values(server, *index, port)
                .into_iter()
                .map(|(section, name, _)| (section.to_lowercase(), name.to_lowercase()))
                .collect(),
            off: chosen(true).into_iter().filter(|id| !ids.contains(id)).collect(),
            replaced: chosen(false).into_iter().filter(|id| !ids.contains(id)).collect(),
            event_mods: server
                .events
                .iter()
                .filter_map(|event| event.mod_id())
                .filter(|id| !ids.contains(id))
                .collect(),
            mods: next,
            names: server.mod_names.clone(),
            inventory: mods::inventory(server),
            baseline,
            backup: crate::backup::newest_of_map(&server.backups_dir(), &server.map),
            fetches: launch::fetches_mods(server),
            clears: server.clean_mods_on_start || server.reset_mods_on_restart,
        }
    }

    pub fn problem(&self, file: usize) -> Option<&str> {
        self.settings[file].as_ref().err().map(String::as_str)
    }

    pub fn seen(&self, id: u64) -> FileSeen {
        match &self.inventory {
            Err(_) => FileSeen::Unreadable,
            Ok(have) => match have.get(&id) {
                None => FileSeen::Missing,
                Some(None) => FileSeen::Unrecorded,
                Some(Some(file)) => FileSeen::File(*file),
            },
        }
    }

    /// The installed files of the mods the next start loads.
    pub fn files(&self) -> impl Iterator<Item = u64> + '_ {
        self.mods.iter().filter_map(|m| match self.seen(m.id) {
            FileSeen::File(file) => Some(file),
            _ => None,
        })
    }
}

fn read_settings(server: &Server, index: usize, port: u16, file: &str, repeatable: &[String]) -> Result<Settings, String> {
    if !Path::new(server.folder.trim()).is_absolute() {
        return Err("No install folder is set.".into());
    }
    let disk = match ini::read_local(&server.ini_dir().join(file)) {
        Ok(bytes) => ini::decode_checked(&bytes).map_err(|error| format!("{file} couldn't be read: {error}"))?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(error) => return Err(format!("{file} couldn't be read: {error}")),
    };
    let next = match launch::waiting_over(server, index, port, file, &disk) {
        Some(text) => text,
        None if settings_file::waiting_for(server, file) => return Err(format!("The changes waiting for {file} couldn't be read.")),
        // A blank file gets a new server's settings at its first start, which only the start's own preview knows.
        None if disk.trim().is_empty() => launch::preview_ini(server, file, &disk, index, port).unwrap_or_default(),
        None => disk.clone(),
    };
    Ok(settings(&disk, &next, repeatable))
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum Match {
    Same,
    /// One leaves it out and the other writes the default, so the game most likely reads the same.
    DefaultOnly,
    Different,
    Unknown,
}

pub(super) struct Row {
    pub key: Key,
    pub section: String,
    pub name: String,
    pub setting: Option<&'static Setting>,
    /// One for each profile, None where its file couldn't be read. The first is the reference.
    pub cells: Vec<Option<Found>>,
    pub status: Vec<Match>,
    search: String,
}

impl Row {
    pub fn differs(&self) -> bool {
        self.status.iter().any(|status| *status != Match::Same)
    }

    pub fn has(&self, words: &str) -> bool {
        words.split_whitespace().all(|word| self.search.contains(word))
    }
}

/// True, Yes and 1 are one value to the game. Any other word is compared as the text it is.
fn switch(value: &str) -> Option<bool> {
    match value.to_ascii_lowercase().as_str() {
        "true" | "yes" | "1" => Some(true),
        "false" | "no" | "0" => Some(false),
        _ => None,
    }
}

/// Only a setting the catalogue knows the kind of can be written two ways and still be one value.
fn same_value(setting: Option<&Setting>, a: &str, b: &str) -> bool {
    if a == b {
        return true;
    }
    match setting.map(|setting| setting.kind) {
        Some(Kind::Bool) => switch(a).is_some_and(|on| switch(b) == Some(on)),
        Some(Kind::Int | Kind::Float) => match (a.parse::<f64>(), b.parse::<f64>()) {
            (Ok(x), Ok(y)) => (x - y).abs() < 1e-9,
            _ => false,
        },
        _ => false,
    }
}

fn matching(setting: Option<&Setting>, reference: &Found, other: &Found) -> Match {
    let (a, b) = (&reference.next, &other.next);
    if a.len() == b.len() && a.iter().zip(b).all(|(a, b)| same_value(setting, a, b)) {
        return Match::Same;
    }
    if let (Some(known), [], [value]) | (Some(known), [value], []) = (setting, a.as_slice(), b.as_slice()) {
        if !known.implicit_default() && same_value(setting, value, known.default) {
            return Match::DefaultOnly;
        }
    }
    Match::Different
}

pub(super) struct SettingRows {
    pub rows: Vec<Row>,
    /// Left out because a value can hold a credential on one of the servers.
    pub hidden: usize,
}

/// Every setting on any of `profiles`, the first being the reference. What each profile owns, such as its name,
/// ports and admin list, is left out, as it differs by design.
pub(super) fn compare_settings(profiles: &[Profile]) -> SettingRows {
    let known: HashMap<(&str, String, String), &'static Setting> = catalog::all()
        .iter()
        .map(|s| ((s.file, s.section.to_lowercase(), s.key.to_lowercase()), s))
        .collect();
    let (mut rows, mut hidden_count) = (Vec::new(), 0);
    for (file, file_name) in FILES.iter().enumerate() {
        let read = || profiles.iter().filter_map(move |p| p.settings[file].as_ref().ok());
        let hidden: HashSet<&(String, String)> = read().flat_map(|s| &s.hidden).collect();
        hidden_count += hidden.len();
        let keys: BTreeSet<&(String, String)> = read().flat_map(|s| s.found.keys()).collect();
        for key in keys {
            let owned = file == 1 && (key.0 == "sessionsettings" || profiles.iter().any(|p| p.managed.contains(key)));
            if owned || hidden.contains(key) {
                continue;
            }
            let Some((section, name, _)) = read().find_map(|s| s.found.get(key)) else {
                continue;
            };
            let setting = known.get(&(*file_name, key.0.clone(), key.1.clone())).copied();
            let cells: Vec<Option<Found>> = profiles
                .iter()
                .map(|p| {
                    let settings = p.settings[file].as_ref().ok()?;
                    if file == 0 && key.0 == MODE && key.1.eq_ignore_ascii_case(POINTS) && settings.ambiguous_points {
                        return None;
                    }
                    Some(settings.found.get(key).map(|(_, _, found)| found.clone()).unwrap_or_default())
                })
                .collect();
            let status = (0..cells.len())
                .map(|at| match (&cells[0], &cells[at]) {
                    _ if at == 0 => Match::Same,
                    (Some(reference), Some(other)) => matching(setting, reference, other),
                    _ => Match::Unknown,
                })
                .collect();
            let label = setting.map_or("", |s| s.label.as_str());
            rows.push(Row {
                key: Key {
                    file,
                    section: key.0.clone(),
                    name: key.1.clone(),
                },
                search: format!("{name} {label} {section} {file_name}").to_lowercase(),
                section: section.clone(),
                name: name.clone(),
                setting,
                cells,
                status,
            });
        }
    }
    SettingRows {
        rows,
        hidden: hidden_count,
    }
}

/// One reviewed change to one server's setting. None is not set.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct Change {
    pub key: Key,
    pub section: String,
    pub name: String,
    /// What the server had when this was reviewed. Anything else by the time it is written stops the write.
    pub seen: Option<String>,
    pub want: Option<String>,
    /// Exact target and reference sequences. Duplicates occupy distinct levels.
    pub ordered: Option<[Vec<String>; 2]>,
}

/// The change that gives the server at `target` the reference's value, or why it can't be made here.
pub(super) fn change(row: &Row, target: usize) -> Result<Change, &'static str> {
    let (Some(Some(reference)), Some(Some(other))) = (row.cells.first(), row.cells.get(target)) else {
        return Err("One of these files couldn't be read.");
    };
    if target == 0 || row.status[target] == Match::Same {
        return Err("These already match.");
    }
    let ordered = row.key.file == 0 && row.key.section == MODE && row.key.name.eq_ignore_ascii_case(POINTS);
    if ordered {
        if [&reference.next, &other.next].iter().any(|entries| {
            entries.len() > 4096
                || entries
                    .iter()
                    .any(|n| !n.bytes().all(|b| b.is_ascii_digit()) || n.parse::<u32>().is_err())
        }) {
            return Err("Review the engram points on the Raw files tab. Only lists of up to 4,096 whole numbers can be copied here.");
        }
    } else if reference.list || other.list {
        return Err("This setting is a list. Copy it from the Copy and import tab.");
    }
    if !ordered && (reference.next.len() > 1 || other.next.len() > 1) {
        return Err("This setting is in a file more than once. Remove the extra lines on the Raw files tab first.");
    }
    Ok(Change {
        key: row.key.clone(),
        section: row.section.clone(),
        name: row.name.clone(),
        seen: other.next.first().cloned(),
        want: reference.next.first().cloned(),
        ordered: ordered.then(|| [other.next.clone(), reference.next.clone()]),
    })
}

/// `old` with `changes` made, or why none were: a value that moved on since the review stops them all.
pub(super) fn revise(old: String, file: &str, changes: &[Change], repeatable: &[String]) -> Result<String, String> {
    if file == FILES[1] && old.trim().is_empty() {
        return Err(format!(
            "{file} is still empty. Start the server once so it gets its first settings."
        ));
    }
    let mut current = lines(&old, repeatable);
    for change in changes {
        let now = current.remove(&(change.key.section.clone(), change.key.name.clone()));
        let values = now.map(|line| line.values).unwrap_or_default();
        let stale = match &change.ordered {
            Some([seen, _]) => file != FILES[0] || ambiguous_points(&old) || &values != seen,
            None => values.len() > 1 || values.first() != change.seen.as_ref(),
        };
        if stale {
            return Err(format!("{} changed since you reviewed it. Refresh the comparison.", change.name));
        }
        if change
            .want
            .as_ref()
            .is_some_and(|value| settings_file::is_secret(&change.name, value))
        {
            return Err(format!("{} can hold a credential, so it isn't copied.", change.name));
        }
    }
    let mut text = old;
    for change in changes {
        text = if let Some([_, want]) = &change.ordered {
            replace_points(&text, want)
        } else {
            settings_file::apply_key(text, file, &change.section, &change.name, change.want.as_deref())?
        };
    }
    settings_file::check_ini(file, &text)?;
    Ok(text)
}

/// A difference the operator accepted. It holds only while both values stay as they were.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(super) struct Allowed {
    reference: String,
    target: String,
    key: Key,
    values: [Vec<String>; 2],
}

#[derive(Default, Serialize, Deserialize)]
struct AllowedFile {
    version: u32,
    allowed: Vec<Allowed>,
}

const ALLOWED_VERSION: u32 = 1;
const MOST_ALLOWED: usize = 5000;
/// Held while the file is read, changed and written back, so two windows can't drop each other's entry.
static SAVING: Mutex<()> = Mutex::new(());

impl Allowed {
    pub fn new(reference: &str, target: &str, key: &Key, values: [&Found; 2]) -> Self {
        Allowed {
            reference: reference.to_string(),
            target: target.to_string(),
            key: key.clone(),
            values: values.map(|found| found.next.clone()),
        }
    }
}

pub(super) fn allow(row: &Row, profiles: &[Profile], target: usize) -> Option<Allowed> {
    let (Some(reference), Some(other)) = (row.cells.first()?, row.cells.get(target)?) else {
        return None;
    };
    (target != 0).then(|| Allowed::new(&profiles[0].endpoint, &profiles[target].endpoint, &row.key, [reference, other]))
}

pub(super) fn load_allowed(path: &Path) -> Result<Vec<Allowed>, String> {
    let text = match std::fs::read(path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(format!("Accepted differences couldn't be read: {error}")),
    };
    let file: AllowedFile = serde_json::from_slice(&text).map_err(|error| format!("Accepted differences couldn't be read: {error}"))?;
    if file.version != ALLOWED_VERSION {
        return Err("Accepted differences were saved by another version of this app, so they were left alone.".into());
    }
    Ok(file.allowed)
}

/// Adds or takes away one accepted difference, and drops those of servers that are gone.
pub(super) fn save_allowed(path: &Path, item: &Allowed, on: bool, servers: &HashSet<String>) -> Result<Vec<Allowed>, String> {
    let _turn = crate::engine::lock(&SAVING);
    let mut allowed = load_allowed(path)?;
    let same_place = |a: &Allowed| a.reference == item.reference && a.target == item.target && a.key == item.key;
    allowed.retain(|a| !same_place(a) && servers.contains(&a.reference) && servers.contains(&a.target));
    if on {
        if allowed.len() >= MOST_ALLOWED {
            return Err("Too many differences are accepted already. Remove some first.".into());
        }
        allowed.push(item.clone());
    }
    let file = AllowedFile {
        version: ALLOWED_VERSION,
        allowed,
    };
    let text = serde_json::to_vec_pretty(&file).map_err(|error| error.to_string())?;
    // A PC that only connects to other hosts may have no data folder yet.
    let folder = path.parent().map_or(Ok(()), std::fs::create_dir_all);
    let saved = folder.and_then(|()| crate::config::atomic_write(path, &text));
    saved.map_err(|error| format!("The accepted difference couldn't be saved: {error}"))?;
    Ok(file.allowed)
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum FileSeen {
    Unreadable,
    Missing,
    /// The folder is there, but the game's library doesn't say which file it is.
    Unrecorded,
    File(u64),
}

#[derive(Debug)]
pub(super) struct ModCell {
    /// Its place in the load order, from 1, and how it loads.
    pub used: Option<(usize, NextMod)>,
    pub off: bool,
    pub file: FileSeen,
    pub differs: bool,
}

#[derive(Debug)]
pub(super) struct ModRow {
    pub id: u64,
    pub name: String,
    pub cells: Vec<ModCell>,
}

/// The mods both lists have whose place among those shared mods differs.
fn reordered(a: &[NextMod], b: &[NextMod]) -> HashSet<u64> {
    let shared = |list: &[NextMod], other: &[NextMod]| -> Vec<u64> {
        let other: HashSet<u64> = other.iter().map(|m| m.id).collect();
        list.iter().map(|m| m.id).filter(|id| other.contains(id)).collect()
    };
    let (left, right) = (shared(a, b), shared(b, a));
    left.iter()
        .zip(&right)
        .filter(|(a, b)| a != b)
        .flat_map(|(a, b)| [*a, *b])
        .collect()
}

pub(super) fn mod_name(profiles: &[Profile], id: u64) -> String {
    profiles
        .iter()
        .find_map(|p| p.names.get(&id))
        .filter(|name| !name.trim().is_empty())
        .map_or_else(|| format!("Mod {id}"), Clone::clone)
}

/// Every mod any of `profiles` loads or keeps switched off, in the reference's load order first.
pub(super) fn compare_mods(profiles: &[Profile]) -> Vec<ModRow> {
    let Some(reference) = profiles.first() else { return Vec::new() };
    let mut seen = HashSet::new();
    let ids: Vec<u64> = profiles
        .iter()
        .flat_map(|p| {
            p.mods
                .iter()
                .map(|m| m.id)
                .chain(p.off.iter().copied())
                .chain(p.replaced.iter().copied())
        })
        .filter(|id| seen.insert(*id))
        .collect();
    let moved: Vec<HashSet<u64>> = profiles.iter().map(|p| reordered(&reference.mods, &p.mods)).collect();
    let places: Vec<HashMap<u64, (usize, NextMod)>> = profiles
        .iter()
        .map(|p| p.mods.iter().enumerate().map(|(at, m)| (m.id, (at + 1, *m))).collect())
        .collect();
    ids.into_iter()
        .map(|id| {
            let first = places[0].get(&id).copied();
            let first_file = reference.seen(id);
            let cells = profiles
                .iter()
                .enumerate()
                .map(|(at, p)| {
                    let used = places[at].get(&id).copied();
                    let file = p.seen(id);
                    let loads_differently = used.map(|(_, m)| m) != first.map(|(_, m)| m);
                    let other_file = matches!((first_file, file), (FileSeen::File(a), FileSeen::File(b)) if a != b);
                    ModCell {
                        used,
                        off: p.off.contains(&id),
                        file,
                        differs: loads_differently || moved[at].contains(&id) || (used.is_some() && other_file),
                    }
                })
                .collect();
            ModRow {
                id,
                name: mod_name(profiles, id),
                cells,
            }
        })
        .collect()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Risk {
    Problem,
    Warning,
    Note,
}

#[derive(Debug, PartialEq)]
pub(super) struct Finding {
    pub risk: Risk,
    pub text: String,
}

pub(super) type Relations = HashMap<u64, Vec<mods::Relation>>;

/// The names of `ids`, the first few in full.
fn listed(profiles: &[Profile], ids: &[u64]) -> String {
    const SHOWN: usize = 4;
    let names: Vec<String> = ids.iter().take(SHOWN).map(|id| mod_name(profiles, *id)).collect();
    match ids.len().saturating_sub(SHOWN) {
        0 => names.join(", "),
        more => format!("{} and {more} more", names.join(", ")),
    }
}

/// What to look at before the server at `at` starts with the mods it has chosen now. Each names what it was told
/// from. Anything that couldn't be read is said to be unknown, never fine.
pub(super) fn safety(profiles: &[Profile], at: usize, relations: Option<&Relations>, now: DateTime<Local>) -> Vec<Finding> {
    let profile = &profiles[at];
    let mut out = Vec::new();
    let mut add = |risk, text: String| out.push(Finding { risk, text });
    let next: HashMap<u64, NextMod> = profile.mods.iter().map(|m| (m.id, *m)).collect();

    if let Some(before) = &profile.baseline {
        let label = before.label;
        let active = |mods: &[NextMod]| mods.iter().filter(|m| !m.passive).count();
        let (gone, ended): (Vec<u64>, Vec<u64>) = before
            .mods
            .iter()
            .map(|m| m.id)
            .filter(|id| !next.contains_key(id))
            .partition(|id| !profile.event_mods.contains(id));
        if active(&before.mods) > 0 && active(&profile.mods) == 0 {
            let count = active(&before.mods);
            add(
                Risk::Problem,
                format!("The next start has no active mods. There were {count} in {label}. Items and creatures from them can be lost."),
            );
        } else if !gone.is_empty() {
            let names = listed(profiles, &gone);
            add(
                Risk::Warning,
                format!("In {label} but not in the next start: {names}. Their items and creatures can be lost."),
            );
        }
        if !ended.is_empty() {
            add(
                Risk::Note,
                format!(
                    "Left out because their scheduled event isn't running: {}.",
                    listed(profiles, &ended)
                ),
            );
        }
        let passive: Vec<u64> = before
            .mods
            .iter()
            .filter(|m| !m.passive && next.get(&m.id).is_some_and(|n| n.passive))
            .map(|m| m.id)
            .collect();
        if !passive.is_empty() {
            add(Risk::Warning, format!("Passive since {label}: {}.", listed(profiles, &passive)));
        }
        // A mod turned passive moves to the front by itself, so it isn't reported twice.
        let settled = |mods: &[NextMod]| -> Vec<NextMod> { mods.iter().filter(|m| !passive.contains(&m.id)).copied().collect() };
        if !reordered(&settled(&before.mods), &settled(&profile.mods)).is_empty() {
            add(Risk::Warning, format!("The load order changed since {label}."));
        }
    } else {
        add(
            Risk::Note,
            "No earlier start is recorded, so only the mods and files there now were checked.".into(),
        );
    }

    if !profile.replaced.is_empty() {
        add(
            Risk::Warning,
            format!(
                "Switched on in the mod list but replaced by Extra arguments: {}.",
                listed(profiles, &profile.replaced)
            ),
        );
    }

    let with = |seen: FileSeen| -> Vec<u64> { profile.mods.iter().map(|m| m.id).filter(|id| profile.seen(*id) == seen).collect() };
    match &profile.inventory {
        Err(why) if !profile.mods.is_empty() => add(Risk::Warning, format!("Installed mod files are unknown, as {why}.")),
        Err(_) => {}
        Ok(_) => {
            let missing = with(FileSeen::Missing);
            if !missing.is_empty() {
                let names = listed(profiles, &missing);
                if profile.fetches {
                    add(Risk::Note, format!("Not installed yet, so the next start downloads them: {names}."));
                } else {
                    add(
                        Risk::Problem,
                        format!("Not installed, and automatic mod downloads are off: {names}."),
                    );
                }
            }
            let unrecorded = with(FileSeen::Unrecorded);
            if !unrecorded.is_empty() {
                add(
                    Risk::Note,
                    format!(
                        "The game hasn't recorded which file is installed for {}.",
                        listed(profiles, &unrecorded)
                    ),
                );
            }
        }
    }
    if profile.clears && !profile.mods.is_empty() {
        add(
            Risk::Note,
            "This server is set to clear its mod files, so a start can download them again.".into(),
        );
    }

    if let Some(relations) = relations {
        let mut unknown = 0;
        for m in &profile.mods {
            let known = match profile.seen(m.id) {
                FileSeen::File(file) => relations.get(&file),
                _ => None,
            };
            let Some(known) = known else {
                unknown += 1;
                continue;
            };
            let name = mod_name(profiles, m.id);
            for relation in known.iter().filter(|relation| relation.mod_id != m.id) {
                let other = mod_name(profiles, relation.mod_id);
                let loaded = next.contains_key(&relation.mod_id);
                match (relation.kind, loaded) {
                    (3, false) => add(
                        Risk::Problem,
                        format!("{name} requires {other}, which the next start doesn't load."),
                    ),
                    (5, true) => add(
                        Risk::Problem,
                        format!("{name} is listed as incompatible with {other}, and the next start loads both."),
                    ),
                    (2, false) => add(Risk::Note, format!("{name} can also use {other}, which is optional.")),
                    _ => {}
                }
            }
        }
        if unknown > 0 {
            add(
                Risk::Note,
                format!("CurseForge gave no requirements for the installed file of {unknown} of these mods."),
            );
        }
    }

    for m in &profile.mods {
        let FileSeen::File(own) = profile.seen(m.id) else { continue };
        let others: Vec<String> = profiles
            .iter()
            .enumerate()
            .filter(|(other, p)| *other != at && p.mods.iter().any(|used| used.id == m.id))
            .filter_map(|(_, p)| match p.seen(m.id) {
                FileSeen::File(file) if file != own => Some(format!("{} has {file}", p.name)),
                _ => None,
            })
            .collect();
        if !others.is_empty() {
            let name = mod_name(profiles, m.id);
            add(
                Risk::Warning,
                format!(
                    "{name} is file {own} here, while {}. Players can fail to join or transfer.",
                    others.join(", ")
                ),
            );
        }
    }

    if !profile.mods.is_empty() || profile.baseline.as_ref().is_some_and(|b| !b.mods.is_empty()) {
        match profile.backup {
            None => add(Risk::Warning, "No world backup of this map was found.".into()),
            Some(when) if (now - when).num_hours() >= OLD_BACKUP_HOURS => add(
                Risk::Warning,
                format!("The newest world backup is from {}.", when.format("%d %b %Y at %H:%M")),
            ),
            Some(_) => {}
        }
    }
    out.sort_by_key(|finding| finding.risk);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const GAME: &str = "/script/shootergame.shootergamemode";

    fn profile(name: &str) -> Profile {
        Profile {
            endpoint: name.to_string(),
            name: name.to_string(),
            map: "TheIsland_WP".into(),
            sharing: Vec::new(),
            settings: [Ok(Settings::default()), Ok(Settings::default())],
            managed: HashSet::new(),
            mods: Vec::new(),
            off: Vec::new(),
            replaced: Vec::new(),
            event_mods: Vec::new(),
            names: BTreeMap::new(),
            inventory: Ok(HashMap::new()),
            baseline: None,
            backup: Some(Local::now()),
            fetches: true,
            clears: false,
        }
    }

    fn with_user(name: &str, text: &str) -> Profile {
        let mut made = profile(name);
        made.settings[1] = Ok(settings(text, text, &[]));
        made
    }

    fn active(ids: &[u64]) -> Vec<NextMod> {
        let make = |id: &u64| NextMod {
            id: *id,
            passive: false,
            dev: false,
        };
        ids.iter().map(make).collect()
    }

    fn row<'a>(rows: &'a [Row], name: &str) -> &'a Row {
        rows.iter().find(|row| row.name.eq_ignore_ascii_case(name)).expect("the row")
    }

    #[test]
    fn values_are_matched_by_kind_and_a_written_default_is_not_the_same_as_none() {
        let a = with_user(
            "a",
            "[ServerSettings]\nXPMultiplier=2\nAllowFlyerCarryPvE=True\nMyMod=1\nHarvestAmountMultiplier=3\n",
        );
        let b = with_user(
            "b",
            "[serversettings]\nxpmultiplier=2.0\nAllowFlyerCarryPvE=1\nMyMod=1.0\nTamingSpeedMultiplier=1\n",
        );
        let rows = compare_settings(&[a, b]).rows;
        assert_eq!(row(&rows, "XPMultiplier").status[1], Match::Same);
        assert_eq!(row(&rows, "AllowFlyerCarryPvE").status[1], Match::Same);
        assert_eq!(
            row(&rows, "MyMod").status[1],
            Match::Different,
            "an unknown key is compared as text"
        );
        assert_eq!(row(&rows, "HarvestAmountMultiplier").status[1], Match::Different);
        let taming = row(&rows, "TamingSpeedMultiplier");
        assert_eq!(taming.status[1], Match::DefaultOnly);
        assert!(taming.differs());
    }

    #[test]
    fn credentials_never_reach_a_row_even_when_only_one_server_has_one() {
        let a = with_user("a", "[ServerSettings]\nServerAdminPassword=hunter2\n[MyMod]\nLink=plain\n");
        let b = with_user("b", "[MyMod]\nLink=https://discord.com/api/webhooks/1/abc\n");
        let compared = compare_settings(&[a, b]);
        assert!(compared.rows.is_empty(), "both keys are left out of every column");
        assert_eq!(compared.hidden, 2);
    }

    #[test]
    fn an_unreadable_file_is_unknown_and_never_a_difference_to_copy() {
        let a = with_user("a", "[ServerSettings]\nXPMultiplier=2\n");
        let mut b = profile("b");
        b.settings[1] = Err("locked".into());
        let rows = compare_settings(&[a, b]).rows;
        assert_eq!(rows[0].status[1], Match::Unknown);
        assert!(rows[0].cells[1].is_none());
        assert!(change(&rows[0], 1).is_err());
    }

    #[test]
    fn a_reviewed_change_is_refused_once_the_value_moved_on() {
        let a = with_user("a", "[ServerSettings]\nXPMultiplier=2\n");
        let b = with_user("b", "[ServerSettings]\nXPMultiplier=5\nOther=1\n");
        let rows = compare_settings(&[a, b]).rows;
        let change = change(row(&rows, "XPMultiplier"), 1).unwrap();
        let file = FILES[1];
        let done = revise(
            "[ServerSettings]\nXPMultiplier=5\nOther=1\n".into(),
            file,
            std::slice::from_ref(&change),
            &[],
        )
        .unwrap();
        assert_eq!(
            done, "[ServerSettings]\nXPMultiplier=2\nOther=1\n",
            "nothing else in the file moves"
        );
        assert!(revise(
            "[ServerSettings]\nXPMultiplier=6\n".into(),
            file,
            std::slice::from_ref(&change),
            &[]
        )
        .is_err());
        assert!(revise(
            "[ServerSettings]\nXPMultiplier=5\nXPMultiplier=5\n".into(),
            file,
            std::slice::from_ref(&change),
            &[]
        )
        .is_err());
        assert!(
            revise(String::new(), file, &[change], &[]).is_err(),
            "a first start fills a blank file"
        );
    }

    #[test]
    fn a_setting_the_reference_leaves_out_is_removed_and_lists_are_not_copied_here() {
        let mut a = profile("a");
        let mut b = profile("b");
        let list = format!("[{GAME}]\nPreventDinoTameClassNames=Rex\n");
        a.settings[0] = Ok(settings(&list, &list, &[]));
        let text = format!("[{GAME}]\nMatingIntervalMultiplier=0.5\n");
        b.settings[0] = Ok(settings(&text, &text, &[]));
        let rows = compare_settings(&[a, b]).rows;
        let gone = change(row(&rows, "MatingIntervalMultiplier"), 1).unwrap();
        assert_eq!((gone.seen.as_deref(), gone.want.as_deref()), (Some("0.5"), None));
        assert!(!revise(text, FILES[0], &[gone], &[]).unwrap().contains("MatingIntervalMultiplier"));
        assert!(change(row(&rows, "PreventDinoTameClassNames"), 1).is_err());
    }

    #[test]
    fn reviewed_engram_points_replace_the_exact_sequence_or_refuse_a_stale_or_ambiguous_target() {
        let list = format!("[{GAME}]\n{POINTS}=2\n{POINTS}=2\n{POINTS}=1\n");
        let target = format!("[{GAME}]\r; keep\r{POINTS}=3\r{POINTS}Extra=7\r{POINTS}=1\r[Other]\n{POINTS}=8");
        let review = |source: &str, target: &str| {
            let mut a = profile("a");
            let mut b = profile("b");
            a.settings[0] = Ok(settings(source, source, &[]));
            b.settings[0] = Ok(settings(target, target, &[]));
            change(row(&compare_settings(&[a, b]).rows, POINTS), 1)
        };
        let changes = [review(&list, &target).unwrap()];
        let apply = |s: String| revise(s, FILES[0], &changes, &[]);
        assert_eq!(
            apply(target.clone()).unwrap(),
            format!("[{GAME}]\r{POINTS}=2\r{POINTS}=2\r{POINTS}=1\r; keep\r{POINTS}Extra=7\r[Other]\n{POINTS}=8")
        );
        assert!(apply(target.replacen("=1", "=5", 1)).is_err());
        assert!(apply(target.replace("; keep", &format!("!{POINTS}=ClearArray"))).is_err());
        assert!(review(&format!("{list}+{POINTS}=4"), &target).is_err());
        assert!(review(&format!("{list}[{GAME}]"), &target).is_err());
        assert!(review(&list.replace("=2", "=-2"), &target).is_err());
        assert!(revise(String::new(), FILES[0], &[review(&list, "").unwrap()], &[])
            .unwrap()
            .ends_with(&format!("{POINTS}=1\n")));
        assert_eq!(
            revise(list.clone(), FILES[0], &[review("", &list).unwrap()], &[]).unwrap(),
            format!("[{GAME}]\n")
        );
    }

    #[test]
    fn the_next_start_is_compared_and_a_waiting_change_is_told_from_the_disk() {
        let made = settings("[ServerSettings]\nXPMultiplier=1\n", "[ServerSettings]\nXPMultiplier=3\n", &[]);
        let (_, _, found) = made.found.values().next().unwrap();
        assert_eq!((found.disk[0].as_str(), found.next[0].as_str()), ("1", "3"));
    }

    #[test]
    fn an_accepted_difference_reopens_when_a_value_changes_and_goes_with_its_server() {
        let root = crate::paths::own_dir("compare-allowed");
        let path = root.join("allowed.json");
        let make = |value: &str| {
            let profiles = [
                with_user("a", "[ServerSettings]\nXPMultiplier=2\n"),
                with_user("b", &format!("[ServerSettings]\nXPMultiplier={value}\n")),
            ];
            let rows = compare_settings(&profiles).rows;
            allow(&rows[0], &profiles, 1).unwrap()
        };
        let both: HashSet<String> = ["a", "b"].map(String::from).into();
        save_allowed(&path, &make("5"), true, &both).unwrap();
        let kept = load_allowed(&path).unwrap();
        assert!(kept.contains(&make("5")));
        assert!(!kept.contains(&make("6")), "a new value is a new difference");
        let only: HashSet<String> = ["a".to_string()].into();
        assert!(save_allowed(&path, &make("5"), false, &only).unwrap().is_empty());
        std::fs::write(&path, r#"{"version":9,"allowed":[]}"#).unwrap();
        assert!(save_allowed(&path, &make("5"), true, &both).is_err());
        assert!(
            std::fs::read_to_string(&path).unwrap().contains("\"version\":9"),
            "a newer file is left alone"
        );
    }

    #[test]
    fn the_launch_line_decides_the_mods_and_their_order() {
        let server = Server {
            mods: vec![10, 20, 30],
            disabled_mods: vec![20],
            passive_mods: vec![30],
            schedule_events: false,
            ..Server::default()
        };
        let found = mods_on(&launch::arguments(&server));
        assert_eq!(
            found.iter().map(|m| (m.id, m.passive)).collect::<Vec<_>>(),
            [(30, true), (10, false)]
        );
        let replaced = Server {
            extra_args: "-mods=99".into(),
            passive_mods: Vec::new(),
            ..server
        };
        assert_eq!(mods_on(&launch::arguments(&replaced)), active(&[99]));
    }

    #[test]
    fn workload_12_maps_with_200_mods_keeps_reference_order_and_distinct_additions() {
        let profiles: Vec<_> = (0..12u64)
            .map(|i| {
                let mut p = profile(&format!("Map-{i}"));
                let mut ids: Vec<_> = (1..=180).chain((201 + i * 20)..(221 + i * 20)).collect();
                ids[..180].rotate_left(i as usize);
                p.mods = active(&ids);
                p
            })
            .collect();
        let started = std::time::Instant::now();
        let rows = compare_mods(&profiles);
        let elapsed = started.elapsed();
        assert_eq!(rows.len(), 180 + 12 * 20);
        assert!(rows.iter().take(200).map(|r| r.id).eq(profiles[0].mods.iter().map(|m| m.id)));
        assert!(rows.iter().all(|r| r.cells.len() == 12 && !r.cells[0].differs));
        assert!(rows[..180].iter().all(|r| r.cells[1..].iter().all(|c| c.differs)));
        let started = std::time::Instant::now();
        let matches = rows.iter().filter(|r| r.name.contains("Mod 44")).count();
        eprintln!(
            "12 maps × 200 mods: compare {elapsed:?}, cached name filter {:?}",
            started.elapsed()
        );
        assert_eq!(matches, 2); // 44 and 440
    }

    #[test]
    fn mods_differ_by_use_order_and_installed_file() {
        let (mut a, mut b) = (profile("a"), profile("b"));
        a.mods = active(&[1, 2, 3, 4]);
        b.mods = active(&[2, 1, 4]);
        a.inventory = Ok([(1, Some(10)), (2, Some(20)), (4, Some(40))].into());
        b.inventory = Ok([(1, Some(10)), (2, Some(20)), (4, Some(41))].into());
        let rows = compare_mods(&[a, b]);
        assert_eq!(
            rows.iter().map(|row| row.cells[1].differs).collect::<Vec<_>>(),
            [true, true, true, true]
        );
        assert_eq!(rows[2].cells[1].used, None);
        let (mut a, mut b) = (profile("a"), profile("b"));
        (a.mods, b.mods) = (active(&[1, 2, 3]), active(&[1, 3]));
        let rows = compare_mods(&[a, b]);
        assert!(!rows[2].cells[1].differs, "a mod left out before it doesn't move the next one");
    }

    fn risks(profile: Profile, relations: Option<&Relations>) -> Vec<Finding> {
        safety(&[profile], 0, relations, Local::now())
    }

    fn has(found: &[Finding], risk: Risk, text: &str) -> bool {
        found.iter().any(|finding| finding.risk == risk && finding.text.contains(text))
    }

    #[test]
    fn a_list_that_became_empty_is_a_problem_and_an_ended_event_is_not() {
        let before = |ids: &[u64]| {
            Some(Baseline {
                label: "the last recorded start",
                mods: active(ids),
            })
        };
        let mut emptied = profile("a");
        emptied.baseline = before(&[1, 2]);
        assert!(has(&risks(emptied, None), Risk::Problem, "no active mods"));
        let mut event = profile("a");
        (event.baseline, event.mods, event.event_mods) = (before(&[1, 9]), active(&[1]), vec![9]);
        event.inventory = Ok([(1, Some(10))].into());
        let found = risks(event, None);
        assert!(has(&found, Risk::Note, "scheduled event"));
        assert!(found.iter().all(|finding| finding.risk == Risk::Note), "{found:?}");
        let mut moved = profile("a");
        (moved.baseline, moved.mods) = (before(&[1, 2]), active(&[2, 1]));
        assert!(has(&risks(moved, None), Risk::Warning, "load order"));
    }

    #[test]
    fn missing_files_are_a_problem_only_when_the_start_will_not_fetch_them() {
        let mut fetches = profile("a");
        fetches.mods = active(&[7]);
        assert!(has(&risks(fetches, None), Risk::Note, "downloads them"));
        let mut kept = profile("a");
        (kept.mods, kept.fetches) = (active(&[7]), false);
        assert!(has(&risks(kept, None), Risk::Problem, "automatic mod downloads are off"));
        let mut unreadable = profile("a");
        (unreadable.mods, unreadable.inventory) = (active(&[7]), Err("the mods folder couldn't be read".into()));
        let found = risks(unreadable, None);
        assert!(has(&found, Risk::Warning, "unknown"));
        assert!(
            !has(&found, Risk::Note, "downloads them"),
            "an unreadable folder isn't an empty one"
        );
    }

    #[test]
    fn requirements_come_only_from_the_exact_installed_file() {
        let make = || {
            let mut made = profile("a");
            made.mods = active(&[1, 2]);
            made.inventory = Ok([(1, Some(10)), (2, Some(20))].into());
            made
        };
        let relation = |mod_id, kind| mods::Relation { mod_id, kind };
        let known: Relations = [(10, vec![relation(3, 3), relation(2, 5), relation(4, 2)]), (20, Vec::new())].into();
        let found = risks(make(), Some(&known));
        assert!(has(&found, Risk::Problem, "requires Mod 3"));
        assert!(has(&found, Risk::Problem, "incompatible with Mod 2"));
        assert!(has(&found, Risk::Note, "optional"));
        let newer: Relations = [(11, vec![relation(3, 3)])].into();
        let found = risks(make(), Some(&newer));
        assert!(!has(&found, Risk::Problem, ""), "another file's needs say nothing about this one");
        assert!(has(&found, Risk::Note, "2 of these mods"));
    }

    #[test]
    fn maps_with_other_files_and_old_backups_are_pointed_out() {
        let (mut a, mut b) = (profile("a"), profile("b"));
        (a.mods, b.mods) = (active(&[1]), active(&[1]));
        a.inventory = Ok([(1, Some(10))].into());
        b.inventory = Ok([(1, Some(11))].into());
        a.backup = Some(Local::now() - chrono::TimeDelta::days(3));
        let found = safety(&[a, b], 0, None, Local::now());
        assert!(has(&found, Risk::Warning, "b has 11"));
        assert!(has(&found, Risk::Warning, "newest world backup"));
    }
}
