//! The comparison over a connected host's servers. Everything shown was served by the host for this connection: its
//! INI files, profile settings, smart checks, mod reviews and backup list. Accepted differences and approved cluster
//! standards stay on this PC, unless one is shared with the host's other operators by a confirmed click. A reviewed
//! change goes out as the host's own key edit, with the revision and value it was reviewed against.
//!
//! It keeps rows of its own, as `model::Profile` can only be made by reading local files.
use super::model::{load_allowed, mods_on, save_allowed, Allowed, Change, FileSeen, Found, Key, ModCell, NextMod, Risk, FILES};
use super::standard;
use super::{close_question, escaped, grid, legend, settle_close, shell, summary};
use super::{file_text, finished, lines_text, mod_text, removes_line, sharing_conflict, value_text, worker};
use super::{ChangeId, Columns, Job, View, ROW_EDGES, WAIT};
use crate::catalog::{self, Kind, Setting};
use crate::config::Server;
use crate::engine::{lock, State as RunState};
use crate::remote_host::{segment, Command, Outcome, Session, View as HostView};
use crate::ui::client::{explained, server_from_host, Act as HostAct, Built};
use crate::ui::{dialogs::Dialog, theme::*, App, Page};
use crate::{ini, launch, settings_file};
use chrono::{DateTime, Local, NaiveDate, Utc};
use eframe::egui::{self, Ui};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, Weak};

/// What this window's reads are kept under in the connection's answers. Each has a number of its own, so an answer
/// to a read that was given up on is never taken for a newer one.
const KEY: &str = "compare:";
const OLD_BACKUP_HOURS: i64 = 24;

/// Where this PC keeps the differences accepted for one host. A file each, as saving one drops the entries of servers
/// its own host no longer lists.
fn allowed_path(host: &str) -> PathBuf {
    let name = crate::secure::to_hex(ring::digest::digest(&ring::digest::SHA256, host.as_bytes()).as_ref());
    crate::config::data_dir().join(format!("AcceptedDifferences-{name}.json"))
}

/// A setting as one file has it. `hidden` is one that can hold a credential.
struct Held {
    section: String,
    name: String,
    found: Found,
    hidden: bool,
}

type Lines = BTreeMap<(String, String), Held>;

struct ServedFile {
    installation: Option<String>,
    revision: String,
    lines: Result<Lines, String>,
}

type Served = [ServedFile; 2];

fn served_ini(id: &str, body: &Value, repeatable: &[String]) -> Result<Served, String> {
    if body.get("profileId").is_some_and(|profile| profile != id) {
        return Err("The host answered for a different server. Refresh to try again.".into());
    }
    let installation = match body.get("installationRevision") {
        None => None,
        Some(Value::String(s)) if s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit()) => Some(s.clone()),
        _ => return Err("The host could not identify the installation. Check the server folder and refresh.".into()),
    };
    let mut files = Vec::new();
    for name in FILES {
        let file = &body["files"][name];
        let (Some(revision), Some(text)) = (file["revision"].as_str().filter(|r| !r.trim().is_empty()), file["content"].as_str()) else {
            return Err(format!("The host sent incomplete data for {name}."));
        };
        let lines = if name == FILES[1] && text.trim().is_empty() {
            Err(format!(
                "{name} is still empty. Start the server once so it gets its first settings."
            ))
        } else {
            let mut served = lines(text, repeatable);
            if file["waitingForNextStart"] == true {
                if let Some(disk) = file["diskScalars"].as_str() {
                    for (key, old) in lines(disk, repeatable) {
                        if let Some(next) = served.get_mut(&key) {
                            if !old.hidden && !next.hidden && !next.found.list && old.found.next.len() == 1 && next.found.next.len() == 1 {
                                next.found.disk = old.found.next;
                            }
                        }
                    }
                }
            }
            Ok(served)
        };
        files.push(ServedFile {
            installation: installation.clone(),
            revision: revision.to_owned(),
            lines,
        });
    }
    files.try_into().map_err(|_| "The host sent incomplete settings files.".to_owned())
}

fn lines(text: &str, repeatable: &[String]) -> Lines {
    ini::entries_with(text, repeatable)
        .into_iter()
        .map(|entry| {
            let values: Vec<String> = entry
                .lines
                .iter()
                .filter_map(|line| line.split_once('='))
                .map(|(_, value)| value.trim().to_owned())
                .collect();
            let hidden = values
                .iter()
                .any(|value| value.contains("[hidden]") || settings_file::is_secret(&entry.key, value));
            let held = Held {
                // A disk value is distinct only when confirmed in the host's projection.
                found: Found {
                    next: values.clone(),
                    disk: values,
                    list: entry.list,
                },
                hidden,
                section: entry.section,
                name: entry.key,
            };
            ((held.section.to_lowercase(), held.name.to_lowercase()), held)
        })
        .collect()
}

/// One server as the host's profile settings have it.
struct Column {
    id: String,
    name: String,
    map: String,
    /// Its settings have arrived. Until then nothing is said about its mods, and nothing can be reviewed for it.
    loaded: bool,
    folder: String,
    /// The id and name of each other server whose install folder is the same.
    sharing: Vec<(String, String)>,
    cluster: String,
    /// Settings the profile writes itself, which differ by design.
    managed: HashSet<(String, String)>,
    /// What the next start loads: the host's own list once it has sent one, until then worked out here.
    mods: Vec<NextMod>,
    /// The profile's own mod list, and whether each is switched off.
    chosen: Vec<(u64, bool)>,
    off: Vec<u64>,
    replaced: Vec<u64>,
    mod_names: BTreeMap<u64, String>,
    events: bool,
    /// The settings, and the host's date where events are scheduled. What the host said about the next start holds
    /// only while these stay the same.
    basis: (Option<Value>, Option<NaiveDate>),
}

impl Column {
    fn new(server: &Server, loaded: bool, windows: bool) -> Self {
        let line = launch::arguments(server);
        let chosen = server.mods.iter().map(|id| (*id, server.disabled_mods.contains(id)));
        // Told from the text alone: the folder is on the host, so this PC's disk can't be asked.
        let folder = server.folder.trim().trim_end_matches(['/', '\\']);
        let mut column = Column {
            id: server.endpoint.clone(),
            name: server.name.clone(),
            map: server.map.trim().to_owned(),
            loaded,
            folder: if windows {
                folder.replace('\\', "/").to_lowercase()
            } else {
                folder.to_owned()
            },
            sharing: Vec::new(),
            // The host joins cluster ids whatever their case, so they are one cluster here too.
            cluster: launch::effective_line(&line, server).cluster_id.to_ascii_lowercase(),
            managed: launch::ini_values(server, 0, 0)
                .into_iter()
                .map(|(section, name, _)| (section.to_lowercase(), name.to_lowercase()))
                .collect(),
            mods: Vec::new(),
            chosen: chosen.collect(),
            off: Vec::new(),
            replaced: Vec::new(),
            mod_names: server.mod_names.clone(),
            events: server.schedule_events,
            basis: (None, None),
        };
        column.load(mods_on(&line));
        column
    }

    /// Takes `mods` as what the next start loads.
    fn load(&mut self, mods: Vec<NextMod>) {
        let unused = |off: bool| -> Vec<u64> {
            let left = self
                .chosen
                .iter()
                .filter(|(id, is_off)| *is_off == off && !mods.iter().any(|m| m.id == *id));
            left.map(|(id, _)| *id).collect()
        };
        (self.off, self.replaced) = (unused(true), unused(false));
        self.mods = mods;
    }
}

/// Every server the host lists, in its order.
fn listed(view: &HostView) -> Vec<Column> {
    let date = view.schedule.clock.as_ref().map(|(now, _)| now.date());
    let mut all: Vec<Column> = view
        .servers
        .iter()
        .map(|s| {
            let settings = view.settings.get(&s.id).map(|profile| &profile["settings"]);
            let mut column = Column::new(
                &server_from_host(&s.id, &s.name, &s.map, settings),
                settings.is_some(),
                view.os == "windows",
            );
            column.basis = (settings.cloned(), date.filter(|_| column.events));
            column
        })
        .collect();
    let folders: Vec<(String, String, String)> = all.iter().map(|c| (c.folder.clone(), c.id.clone(), c.name.clone())).collect();
    for column in all.iter_mut().filter(|c| !c.folder.is_empty()) {
        let same = folders
            .iter()
            .filter(|(folder, id, _)| *folder == column.folder && *id != column.id);
        column.sharing = same.map(|(_, id, name)| (id.clone(), name.clone())).collect();
    }
    all
}

fn share_aliases(columns: &mut [Column], served: &BTreeMap<String, Result<Served, String>>) {
    let pin = |id: &str| served.get(id)?.as_ref().ok()?[0].installation.as_deref();
    let peers: Vec<_> = columns
        .iter()
        .filter_map(|c| Some((pin(&c.id)?, c.id.clone(), c.name.clone())))
        .collect();
    for c in columns {
        if let Some(id) = pin(&c.id) {
            for (token, peer, name) in &peers {
                if *token == id && peer != &c.id && !c.sharing.iter().any(|(p, _)| p == peer) {
                    c.sharing.push((peer.clone(), name.clone()));
                }
            }
        }
    }
}

struct Row {
    key: Key,
    section: String,
    name: String,
    setting: Option<&'static Setting>,
    /// One for each column, None where the file couldn't be read. The first is the reference.
    cells: Vec<Option<Found>>,
    same: Vec<bool>,
    search: String,
}

fn same_value(setting: Option<&Setting>, a: &str, b: &str) -> bool {
    let switch = |value: &str| match value.to_ascii_lowercase().as_str() {
        "true" | "yes" | "1" => Some(true),
        "false" | "no" | "0" => Some(false),
        _ => None,
    };
    a == b
        || match setting.map(|setting| setting.kind) {
            Some(Kind::Bool) => switch(a).is_some() && switch(a) == switch(b),
            Some(Kind::Int | Kind::Float) => matches!((a.parse::<f64>(), b.parse::<f64>()), (Ok(a), Ok(b)) if (a - b).abs() < 1e-9),
            _ => false,
        }
}

/// The settings of every column, and how many were left out because one of them can hold a credential.
fn compare(columns: &[Column], served: &BTreeMap<String, Result<Served, String>>) -> (Vec<Row>, usize) {
    let known: HashMap<(&str, String, String), &'static Setting> = catalog::all()
        .iter()
        .map(|s| ((s.file, s.section.to_lowercase(), s.key.to_lowercase()), s))
        .collect();
    let (mut rows, mut hidden) = (Vec::new(), 0);
    for (file, file_name) in FILES.into_iter().enumerate() {
        let read: Vec<Option<&Lines>> = columns
            .iter()
            .map(|c| served.get(&c.id)?.as_ref().ok()?[file].lines.as_ref().ok())
            .collect();
        let keys: BTreeSet<&(String, String)> = read.iter().flatten().flat_map(|lines| lines.keys()).collect();
        for key in keys {
            if file == 1 && (key.0 == "sessionsettings" || columns.iter().any(|c| c.managed.contains(key))) {
                continue;
            }
            let held: Vec<&Held> = read.iter().flatten().filter_map(|lines| lines.get(key)).collect();
            if held.iter().any(|held| held.hidden) {
                hidden += 1;
                continue;
            }
            let Some(first) = held.first() else { continue };
            let setting = known.get(&(file_name, key.0.clone(), key.1.clone())).copied();
            let cells: Vec<Option<Found>> = read
                .iter()
                .map(|lines| lines.map(|lines| lines.get(key).map(|held| held.found.clone()).unwrap_or_default()))
                .collect();
            let matches =
                |a: &Found, b: &Found| a.next.len() == b.next.len() && a.next.iter().zip(&b.next).all(|(a, b)| same_value(setting, a, b));
            let same = cells
                .iter()
                .map(|cell| cells[0].as_ref().zip(cell.as_ref()).is_some_and(|(a, b)| matches(a, b)))
                .collect();
            let label = setting.map_or("", |s| s.label.as_str());
            rows.push(Row {
                key: Key {
                    file,
                    section: key.0.clone(),
                    name: key.1.clone(),
                },
                section: first.section.clone(),
                name: first.name.clone(),
                search: format!("{} {label} {} {file_name}", first.name, first.section).to_lowercase(),
                setting,
                cells,
                same,
            });
        }
    }
    (rows, hidden)
}

/// The change that gives the server at `target` the reference's value, or why it can't be made from here.
fn change(row: &Row, columns: &[Column], target: usize) -> Result<Change, &'static str> {
    let (Some(Some(reference)), Some(Some(other))) = (row.cells.first(), row.cells.get(target)) else {
        return Err("One of these files couldn't be read.");
    };
    if target == 0 || row.same[target] {
        return Err("These already match.");
    }
    if !columns[0].loaded || !columns[target].loaded {
        return Err("The host hasn't sent this server's settings yet.");
    }
    if reference.list || other.list {
        return Err("This setting is a list. Change it on the server's own page.");
    }
    if reference.next.len() > 1 || other.next.len() > 1 {
        return Err("This setting is in a file more than once. Remove the extra lines on the Raw files tab first.");
    }
    let (seen, want) = (other.next.first().cloned(), reference.next.first().cloned());
    let values = || [&seen, &want].into_iter().flatten();
    // The host blanks a value that can hold a credential, so copying a blank could wipe one or overwrite it unseen.
    if values().any(String::is_empty) {
        return Err("A blank can be a value the host hides, so it isn't copied.");
    }
    let plain = row.name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') && !settings_file::is_secret(&row.name, "");
    if !plain || values().any(|value| value.chars().any(char::is_control)) {
        return Err("The host doesn't take this setting by itself. Change it on the Raw files tab.");
    }
    Ok(Change {
        key: row.key.clone(),
        section: row.section.clone(),
        name: row.name.clone(),
        seen,
        want,
        ordered: None,
    })
}

/// The difference at `target` as it is accepted, or why it can't be.
fn allow(row: &Row, columns: &[Column], target: usize) -> Result<Allowed, &'static str> {
    let (Some(Some(reference)), Some(Some(other))) = (row.cells.first(), row.cells.get(target)) else {
        return Err("One of these files couldn't be read.");
    };
    if target == 0 || row.same[target] {
        return Err("These already match.");
    }
    if reference.next.iter().chain(&other.next).any(String::is_empty) {
        return Err("A blank can be a value the host hides, so a later change to it wouldn't be noticed.");
    }
    Ok(Allowed::new(&columns[0].id, &columns[target].id, &row.key, [reference, other]))
}

/// The changes to one file. Servers on one install have one file, so it is sent for the first of them.
struct Batch {
    id: String,
    file: usize,
    changes: Vec<Change>,
    /// A setting that servers sharing this file were reviewed with different values for.
    conflict: Option<String>,
}

fn batches(columns: &[Column], review: BTreeMap<ChangeId, Change>) -> Vec<Batch> {
    let shares = |a: &str, b: &str| a == b || columns.iter().any(|c| c.id == a && c.sharing.iter().any(|(other, _)| other == b));
    let mut out: Vec<Batch> = Vec::new();
    for ((id, key), change) in review {
        match out.iter_mut().find(|batch| batch.file == key.file && shares(&batch.id, &id)) {
            Some(batch) => {
                let same = batch.changes.iter().find(|kept| kept.key == key).map(|kept| *kept == change);
                match same {
                    None => batch.changes.push(change),
                    Some(true) => {}
                    Some(false) => batch.conflict = Some(change.name),
                }
            }
            None => out.push(Batch {
                id,
                file: key.file,
                changes: vec![change],
                conflict: None,
            }),
        }
    }
    out
}

fn edit_body(batch: &Batch, revision: &str) -> Value {
    let edits: Vec<Value> = batch
        .changes
        .iter()
        .map(|c| json!({"section": c.section, "key": c.name, "value": c.want, "base": c.seen}))
        .collect();
    json!({"file": FILES[batch.file], "baseRevision": revision, "edits": edits})
}

struct ModRow {
    id: u64,
    name: String,
    /// None for a server whose settings haven't arrived.
    cells: Vec<Option<ModCell>>,
}

fn mod_name(columns: &[Column], id: u64) -> String {
    let named = columns
        .iter()
        .find_map(|c| c.mod_names.get(&id))
        .filter(|name| !name.trim().is_empty());
    named.cloned().unwrap_or_else(|| format!("Mod {id}"))
}

fn names(columns: &[Column], ids: &[u64]) -> String {
    let shown: Vec<String> = ids.iter().take(4).map(|id| mod_name(columns, *id)).collect();
    match ids.len().saturating_sub(4) {
        0 => shown.join(", "),
        more => format!("{} and {more} more", shown.join(", ")),
    }
}

/// The mods both lists have whose place among those shared mods differs.
fn reordered(a: &[NextMod], b: &[NextMod]) -> HashSet<u64> {
    let shared = |list: &[NextMod], other: &[NextMod]| -> Vec<u64> {
        let ids = list.iter().map(|m| m.id);
        ids.filter(|id| other.iter().any(|m| m.id == *id)).collect()
    };
    let (left, right) = (shared(a, b), shared(b, a));
    let moved = left.iter().zip(&right).filter(|(a, b)| a != b);
    moved.flat_map(|(a, b)| [*a, *b]).collect()
}

/// What the host says about one server's next mods and the files installed for them.
struct ModReview {
    at: DateTime<Local>,
    notes: Vec<(Risk, String)>,
    files: HashMap<u64, u64>,
    /// What the host's next start loads, in order, by the host's own date. None if an older host didn't send it.
    next: Option<Vec<NextMod>>,
}

type ModReviews = BTreeMap<String, Result<ModReview, String>>;

fn served_review(id: &str, body: &Value) -> Result<ModReview, String> {
    if body["profileId"] != id {
        return Err("The host answered for another server.".into());
    }
    let notes: Vec<String> =
        serde_json::from_value(body["notes"].clone()).map_err(|_| "The host returned an incomplete mod review.".to_owned())?;
    let (emptied, held) = (body["emptyModRisk"] == true, body["holdEmptyMods"] == true);
    let risk = |at: usize, text: &str| match &body["findings"][at] {
        finding if finding["message"] == text && finding["severity"] == "problem" => Risk::Problem,
        finding if finding["message"] == text && finding["severity"] == "warning" => Risk::Warning,
        finding if finding["message"] == text && finding["severity"] == "note" => Risk::Note,
        _ => match at {
            // The host names this one first.
            0 if emptied && held => Risk::Problem,
            0 if emptied => Risk::Warning,
            // Older hosts send these as words only. Worded another way, they are still shown as notes.
            _ if text.contains(" requires missing mod ") || text.contains(" conflicts with mod ") => Risk::Problem,
            _ => Risk::Note,
        },
    };
    let files = body["installedFiles"].as_object().into_iter().flatten();
    let next = |m: &Value| {
        Some(NextMod {
            id: m["id"].as_u64()?,
            passive: m["passive"].as_bool()?,
            dev: m["dev"].as_bool()?,
        })
    };
    Ok(ModReview {
        at: Local::now(),
        notes: notes.into_iter().enumerate().map(|(at, text)| (risk(at, &text), text)).collect(),
        files: files.filter_map(|(id, file)| Some((id.parse().ok()?, file.as_u64()?))).collect(),
        next: body["nextMods"].as_array().and_then(|list| list.iter().map(next).collect()),
    })
}

/// The host's own list of what a server's next start loads, if it sent one.
fn host_next<'a>(reviews: &'a ModReviews, id: &str) -> Option<&'a [NextMod]> {
    reviews.get(id)?.as_ref().ok()?.next.as_deref()
}

/// The file of a mod the host says is installed. It doesn't say why one is missing from its answer.
fn installed(reviews: &ModReviews, id: &str, mod_id: u64) -> FileSeen {
    let review = reviews.get(id).and_then(|review| review.as_ref().ok());
    let file = review.and_then(|review| review.files.get(&mod_id));
    file.map_or(FileSeen::Unreadable, |file| FileSeen::File(*file))
}

fn compare_mods(columns: &[Column], reviews: &ModReviews) -> Vec<ModRow> {
    let Some(reference) = columns.first() else { return Vec::new() };
    let mut seen = HashSet::new();
    let ids: Vec<u64> = columns
        .iter()
        .filter(|c| c.loaded)
        .flat_map(|c| {
            c.mods
                .iter()
                .map(|m| m.id)
                .chain(c.off.iter().copied())
                .chain(c.replaced.iter().copied())
        })
        .filter(|id| seen.insert(*id))
        .collect();
    let moved: Vec<HashSet<u64>> = columns.iter().map(|c| reordered(&reference.mods, &c.mods)).collect();
    let place = |c: &Column, id: u64| c.mods.iter().position(|m| m.id == id).map(|at| (at + 1, c.mods[at]));
    ids.into_iter()
        .map(|id| {
            let first = place(reference, id).map(|(_, m)| m);
            let first_file = installed(reviews, &reference.id, id);
            let cells = columns.iter().zip(&moved).map(|(c, moved)| {
                let used = place(c, id);
                let file = installed(reviews, &c.id, id);
                let other_file = used.is_some() && matches!((first_file, file), (FileSeen::File(a), FileSeen::File(b)) if a != b);
                c.loaded.then(|| ModCell {
                    used,
                    off: c.off.contains(&id),
                    file,
                    differs: reference.loaded && (used.map(|(_, m)| m) != first || moved.contains(&id) || other_file),
                })
            });
            ModRow {
                id,
                name: mod_name(columns, id),
                cells: cells.collect(),
            }
        })
        .collect()
}

type BackupAge = (DateTime<Utc>, i64);

#[derive(Default)]
struct Safety {
    /// The host's own checks about the server: whether each is a problem, and its words.
    checks: Option<Result<Vec<(bool, String)>, String>>,
    /// When the newest backup of the map was made and how many hours old it is by the host's clock.
    backup: Option<Result<Option<BackupAge>, String>>,
}

fn served_checks(id: &str, body: &Value) -> Result<Vec<(bool, String)>, String> {
    let checks = body["checks"].as_array().filter(|_| body["profileId"] == id);
    let checks = checks.ok_or("The host sent an incomplete answer.")?;
    Ok(checks
        .iter()
        .filter(|check| check["appWide"] != true)
        .filter_map(|check| Some((check["level"] == "problem", check["text"].as_str()?.to_owned())))
        .collect())
}

fn newest_backup(id: &str, map: &str, body: &Value) -> Result<Option<BackupAge>, String> {
    let time = |value: &Value| Some(DateTime::parse_from_rfc3339(value.as_str()?).ok()?.with_timezone(&Utc));
    let complete = body["profileId"] == id && body["listingComplete"] == true;
    let (Some(list), Some(now)) = (body["backups"].as_array().filter(|_| complete), time(&body["hostTimeUtc"])) else {
        return Err("The host couldn't list every backup.".into());
    };
    let own = |b: &&Value| {
        b["incomplete"] == false
            && matches!(b["owner"].as_str(), Some("this_server" | "unknown"))
            && b["map"].as_str().is_some_and(|name| name.eq_ignore_ascii_case(map))
    };
    let newest = list.iter().filter(own).filter_map(|b| time(&b["utc"])).max();
    Ok(newest.map(|when| (when, (now - when).num_hours())))
}

/// What to look at before the server at `at` starts. What the host didn't serve is said to be unknown, never fine.
fn findings(columns: &[Column], at: usize, safety: Option<&Safety>, reviews: &ModReviews) -> Vec<(Risk, String)> {
    let (column, reference) = (&columns[at], &columns[0]);
    let mut out = Vec::new();
    if !column.loaded {
        return vec![(
            Risk::Warning,
            "The host hasn't sent this server's settings, so its mods are unknown.".into(),
        )];
    }
    let active = |c: &Column| c.mods.iter().any(|m| !m.passive);
    if !active(column) && (!column.off.is_empty() || !column.replaced.is_empty() || !column.mods.is_empty()) {
        out.push((
            Risk::Warning,
            "The next start has no active mods, though some are listed. Items and creatures from mods can be lost.".into(),
        ));
    }
    if !column.replaced.is_empty() {
        let text = format!(
            "Switched on in the mod list but replaced by Extra arguments: {}.",
            names(columns, &column.replaced)
        );
        out.push((Risk::Warning, text));
    }
    if at > 0 && reference.loaded {
        let only = |a: &Column, b: &Column| -> Vec<u64> {
            let ids = a.mods.iter().map(|m| m.id);
            ids.filter(|id| !b.mods.iter().any(|m| m.id == *id)).collect()
        };
        let (missing, extra) = (only(reference, column), only(column, reference));
        if !missing.is_empty() {
            let text = format!(
                "{} loads these and {} doesn't: {}.",
                reference.name,
                column.name,
                names(columns, &missing)
            );
            out.push((Risk::Warning, text));
        }
        if !extra.is_empty() {
            let text = format!(
                "{} loads these and {} doesn't: {}.",
                column.name,
                reference.name,
                names(columns, &extra)
            );
            out.push((Risk::Warning, text));
        }
        let passive = |m: &&NextMod| reference.mods.iter().any(|r| r.id == m.id && r.passive != m.passive);
        let passive: Vec<u64> = column.mods.iter().filter(passive).map(|m| m.id).collect();
        if !passive.is_empty() {
            let text = format!(
                "Passive on only one of {} and {}: {}.",
                reference.name,
                column.name,
                names(columns, &passive)
            );
            out.push((Risk::Warning, text));
        }
        // A passive mod loads first by itself, so it isn't reported twice.
        let settled = |c: &Column| -> Vec<NextMod> { c.mods.iter().filter(|m| !passive.contains(&m.id)).copied().collect() };
        if !reordered(&settled(reference), &settled(column)).is_empty() {
            out.push((Risk::Warning, format!("The load order differs from {}.", reference.name)));
        }
    }
    for m in &column.mods {
        let FileSeen::File(own) = installed(reviews, &column.id, m.id) else {
            continue;
        };
        let others: Vec<String> = columns
            .iter()
            .filter(|c| c.id != column.id && c.mods.iter().any(|used| used.id == m.id))
            .filter_map(|c| match installed(reviews, &c.id, m.id) {
                FileSeen::File(file) if file != own => Some(format!("{} has {file}", c.name)),
                _ => None,
            })
            .collect();
        if !others.is_empty() {
            let text = format!(
                "{} is file {own} here, while {}. Players can fail to join or transfer.",
                mod_name(columns, m.id),
                others.join(", ")
            );
            out.push((Risk::Warning, text));
        }
    }
    match safety.and_then(|s| s.backup.as_ref()) {
        None => out.push((Risk::Note, "The host hasn't said when this map was last backed up.".into())),
        Some(Err(why)) => out.push((Risk::Note, format!("The newest backup is unknown. {why}"))),
        Some(Ok(None)) => out.push((Risk::Warning, "The host lists no complete world backup of this map.".into())),
        Some(Ok(Some((when, hours)))) => {
            let when = when.with_timezone(&Local).format("%d %b %Y at %H:%M");
            let risk = if *hours >= OLD_BACKUP_HOURS { Risk::Warning } else { Risk::Note };
            out.push((risk, format!("The newest world backup is from {when}, this PC's time.")));
        }
    }
    match safety.and_then(|s| s.checks.as_ref()) {
        None => out.push((Risk::Note, "The host's own checks haven't been read.".into())),
        Some(Err(why)) => out.push((Risk::Note, format!("The host's own checks are unknown. {why}"))),
        Some(Ok(checks)) => out.extend(checks.iter().map(|(problem, text)| {
            let risk = if *problem { Risk::Problem } else { Risk::Warning };
            (risk, text.clone())
        })),
    }
    if reviews.contains_key(&column.id) && host_next(reviews, &column.id).is_none() {
        let text = "The host didn't send the mods of its next start, so the event mods and load order here can be wrong.";
        out.push((Risk::Warning, text.into()));
    }
    match reviews.get(&column.id) {
        None => out.push((Risk::Note, "Waiting for the host's mod review.".into())),
        Some(Err(why)) => out.push((
            Risk::Note,
            format!("Installed files and the last successful start are unknown. {why}"),
        )),
        Some(Ok(review)) => out.extend(review.notes.iter().cloned()),
    }
    out.sort_by_key(|(risk, _)| *risk);
    out
}

#[derive(Clone, Copy, PartialEq)]
enum Read {
    Ini,
    ModReview,
    Requirements,
    Checks,
    Backups,
    /// The cluster's shared review, read only when asked for.
    Standard,
    /// The answer to one confirmed change to it. Kept through a refresh, as it is never sent again.
    Share,
}

impl Read {
    /// The capability it needs, and the end of its path.
    fn route(self) -> (&'static str, &'static str) {
        match self {
            Read::Ini => ("iniRead", "ini"),
            Read::ModReview => ("modReview", "stats/mod-review"),
            Read::Requirements => ("modReview", "stats/mod-requirements"),
            Read::Checks => ("checks", "checks"),
            Read::Backups => ("backups", "backups"),
            Read::Standard => ("standardRead", "standard"),
            Read::Share => ("standardSave", "standard"),
        }
    }
}

/// An edit that was sent, or why it wasn't. Its outcome is looked up in the connection's list of commands.
struct Sent {
    profile: String,
    what: String,
    label: String,
    /// How many commands there were before it.
    from: usize,
    running: bool,
    refused: Option<String>,
}

impl Sent {
    /// The line for it, whether it worked, and whether that is final.
    fn outcome(&self, view: &HostView) -> (String, Option<bool>, bool) {
        let what = &self.what;
        if let Some(why) = &self.refused {
            return (format!("{what}: not sent. {why}"), Some(false), true);
        }
        let mut later = view.commands.iter().skip(self.from);
        match later
            .find(|c| c.profile == self.profile && c.label == self.label)
            .map(|c| &c.outcome)
        {
            None if !view.machine.conn.is_live() => (format!("{what}: not sent. The connection was lost."), Some(false), true),
            None | Some(Outcome::Sending) => (format!("{what}: waiting for the host."), None, false),
            Some(Outcome::Accepted { .. }) if self.running => (format!("{what}: queued for the next start."), Some(true), true),
            Some(Outcome::Accepted { .. }) => (format!("{what}: applied."), Some(true), true),
            Some(Outcome::Failed(why)) => (format!("{what}: not applied. {why}"), Some(false), true),
            Some(Outcome::Unknown) => (
                format!("{what}: no answer came, so it may or may not be applied. Check the values below before trying again."),
                Some(false),
                true,
            ),
        }
    }
}

#[derive(Default)]
struct Panel {
    /// The connection and host everything below came from.
    session: Weak<Mutex<HostView>>,
    host: Option<String>,
    standard: standard::State,
    confirming: Option<standard::Pending>,
    /// The host's shared review of the cluster. Nothing here leaves this PC without a confirmed click.
    shared: standard::Shared,
    open: bool,
    reference: String,
    targets: BTreeSet<String>,
    serial: u64,
    /// The reads without an answer yet, by their key.
    wanted: HashMap<String, (Read, String)>,
    served: BTreeMap<String, Result<Served, String>>,
    safety: BTreeMap<String, Safety>,
    mod_reviews: ModReviews,
    read_at: Option<DateTime<Local>>,
    /// The host view's generation and the host's date the comparison was worked out from. None works it out again.
    built: Option<(u64, Option<NaiveDate>)>,
    columns: Vec<Column>,
    rows: Vec<Row>,
    hidden: usize,
    mods: Vec<ModRow>,
    /// The other servers on the host, by id and name.
    others: Vec<(String, String)>,
    /// The host's date isn't this PC's.
    other_date: bool,
    shown: Option<[Vec<usize>; 2]>,
    view: View,
    everything: bool,
    show_accepted: bool,
    /// The differences accepted on this PC for this host. None until they are read.
    allowed: Option<Result<Vec<Allowed>, String>>,
    allowing: Option<Job<Result<Vec<Allowed>, String>>>,
    /// Those on screen, by row and column.
    accepted: HashSet<(usize, usize)>,
    filter: String,
    first: usize,
    picked: Option<(Key, String)>,
    picked_mod: Option<(u64, String)>,
    checked: String,
    review: BTreeMap<ChangeId, Change>,
    sent: Vec<Sent>,
    /// The files are read again once every edit sent has its outcome.
    reread: bool,
    /// A close was asked for with changes still in the review, and hasn't been answered.
    closing: bool,
}

/// What a click asks for, done once the window has been drawn.
enum Do {
    Refresh,
    Toggle(String),
    Settings(String, Option<&'static str>),
    Mods(String),
    CopyMods(String),
    Backup(String),
    Review(usize, usize),
    ReviewRow(usize),
    Allow(usize, usize, bool),
    Unreview(ChangeId),
    Apply,
}

impl Panel {
    /// Forgets everything that came from another connection or host, or from one that no longer lets this window
    /// read, and what belongs to servers the host no longer lists.
    fn keep_current(&mut self, shared: &Arc<Mutex<HostView>>, view: &HostView) {
        let refused = view.machine.conn.ended();
        let session = Arc::downgrade(shared);
        let same = self.session.ptr_eq(&session) && self.host == view.host_id;
        if !same || refused || (view.machine.conn.is_live() && !view.has_operation("iniRead")) {
            *self = Panel {
                session,
                host: view.host_id.clone(),
                // Never counted again from the start, so an earlier read's answer stays unwanted.
                serial: self.serial,
                ..Panel::default()
            };
            return;
        }
        if !self.columns.is_empty() && self.built.is_some_and(|(generation, _)| generation != view.generation) {
            let current = listed(view);
            if self.columns.iter().any(|old| {
                current
                    .iter()
                    .find(|c| c.id == old.id)
                    .is_none_or(|c| c.folder != old.folder || c.map != old.map)
            }) {
                // Text revisions alone cannot distinguish two identical files on different installs.
                self.columns.clear();
                self.served.clear();
                self.safety.clear();
                self.mod_reviews.clear();
                self.review.clear();
                self.wanted.clear();
                self.rows.clear();
                self.mods.clear();
                self.standard = standard::State::default();
                self.confirming = None;
                self.shared = standard::Shared::default();
                self.shown = None;
                self.built = None;
            }
        }
        let gone = |id: &String| !view.servers.iter().any(|s| s.id == *id);
        if self.targets.iter().any(gone) {
            self.built = None;
            self.targets.retain(|id| !gone(id));
        }
        self.served.retain(|id, _| !gone(id));
        self.safety.retain(|id, _| !gone(id));
        self.mod_reviews.retain(|id, _| !gone(id));
        self.review.retain(|(id, _), _| !gone(id));
        self.wanted.retain(|_, (_, id)| !gone(id));
    }

    fn choose(&mut self, reference: &str, view: &HostView) {
        let all = listed(view);
        let cluster = all
            .iter()
            .find(|c| c.id == reference)
            .map(|c| c.cluster.clone())
            .unwrap_or_default();
        let joined = all
            .iter()
            .filter(|c| !cluster.is_empty() && c.cluster == cluster && c.id != reference);
        *self = Panel {
            session: self.session.clone(),
            host: self.host.take(),
            open: true,
            reference: reference.to_owned(),
            targets: joined.map(|c| c.id.clone()).collect(),
            serial: self.serial,
            allowed: self.allowed.take(),
            allowing: self.allowing.take(),
            ..Panel::default()
        };
    }

    fn ask(&mut self, session: &Session, read: Read, id: &str) {
        self.serial += 1;
        let key = format!("{KEY}{}:{id}", self.serial);
        let (operation, rest) = read.route();
        self.wanted.insert(key.clone(), (read, id.to_owned()));
        session.send(Command::Read {
            key,
            operation,
            path: format!("/api/host/1/profiles/{}/{rest}", segment(id)),
        });
    }

    /// Sends one confirmed change to the shared review, for this host and the reference it was reviewed with. Its
    /// answer is only ever read back, never sent again.
    fn share(&mut self, session: &Session, mut body: Value) {
        let Some(host) = self.host.clone().filter(|_| !self.reference.is_empty()) else {
            return self.shared.saved(Err("The host isn't known, so nothing was sent.".into()));
        };
        self.serial += 1;
        let key = format!("{KEY}{}:{}", self.serial, self.reference);
        body["hostId"] = json!(host);
        body["requestId"] = json!(crate::secure::to_hex(&crate::secure::random_bytes(16)));
        self.wanted.insert(key.clone(), (Read::Share, self.reference.clone()));
        session.send(Command::Preview {
            key,
            operation: "standardSave",
            path: format!("/api/host/1/profiles/{}/standard", segment(&self.reference)),
            body,
        });
    }

    /// Drops the shared review with any read of it still unanswered, so that seeing it again takes a new click.
    fn unshare(&mut self) {
        self.shared.cancel();
        self.wanted.retain(|_, (read, _)| *read != Read::Standard);
    }

    /// Reads every chosen server again. What was reviewed belongs to what was read before, so it goes.
    fn read(&mut self, session: &Session) {
        self.review.clear();
        self.wanted.retain(|_, (read, _)| *read == Read::Share);
        self.safety.clear();
        self.mod_reviews.clear();
        self.reread = false;
        for id in std::iter::once(self.reference.clone()).chain(self.targets.clone()) {
            self.ask(session, Read::Ini, &id);
        }
    }

    fn reading(&self) -> bool {
        self.wanted.values().any(|(read, _)| *read == Read::Ini)
    }

    fn standard_sample(&self) -> standard::Sample {
        let cluster = self.columns.first().map(|c| c.cluster.as_str()).unwrap_or("");
        let same = self.columns.iter().all(|c| {
            c.loaded
                && c.cluster == cluster
                && !c.folder.is_empty()
                && self
                    .served
                    .get(&c.id)
                    .is_some_and(|files| files.as_ref().is_ok_and(|files| files.iter().all(|f| f.lines.is_ok())))
        });
        standard::Sample::new(
            Some(self.host.as_deref().unwrap_or("")),
            if same { cluster } else { "" },
            self.columns
                .iter()
                .map(|c| (c.id.as_str(), c.name.as_str(), host_next(&self.mod_reviews, &c.id))),
            self.rows.iter().map(|r| (&r.key, r.cells.as_slice())),
        )
    }

    /// Takes the answers this window waits for out of the connection's, and drops those it gave up on.
    fn receive(&mut self, view: &mut HostView, repeatable: &[String]) {
        let came: Vec<String> = self.wanted.keys().filter(|key| view.reads.contains_key(*key)).cloned().collect();
        for key in came {
            let (Some((read, id)), Some(answer)) = (self.wanted.remove(&key), view.reads.remove(&key)) else {
                continue;
            };
            match read {
                Read::Ini => {
                    let files = answer.result.and_then(|body| served_ini(&id, &body, repeatable));
                    self.served.insert(id, files);
                    self.read_at = Some(Local::now());
                    self.built = None;
                }
                Read::ModReview | Read::Requirements => {
                    let review = answer.result.and_then(|body| served_review(&id, &body));
                    self.mod_reviews.insert(id, review);
                    self.built = None;
                }
                Read::Checks => {
                    let checks = answer.result.and_then(|body| served_checks(&id, &body));
                    self.safety.entry(id).or_default().checks = Some(checks);
                }
                Read::Backups => {
                    let map = view.servers.iter().find(|s| s.id == id).map_or("", |s| s.map.trim());
                    let backup = answer.result.and_then(|body| newest_backup(&id, map, &body));
                    self.safety.entry(id).or_default().backup = Some(backup);
                }
                Read::Standard => self.shared.read(answer.result),
                Read::Share => self.shared.saved(answer.result),
            }
        }
        view.reads.retain(|key, _| !key.starts_with(KEY) || self.wanted.contains_key(key));
    }

    /// Asks for the mod review of each server compared, once. `refused` is why this host has none.
    fn ask_mod_reviews(&mut self, session: &Session, refused: Option<&str>) {
        let asked = |id: &String| {
            let mut wanted = self.wanted.values();
            self.mod_reviews.contains_key(id) || wanted.any(|(read, of)| matches!(read, Read::ModReview | Read::Requirements) && of == id)
        };
        let ids: Vec<String> = self.columns.iter().map(|c| c.id.clone()).filter(|id| !asked(id)).collect();
        for id in ids {
            match refused {
                None => self.ask(session, Read::ModReview, &id),
                Some(why) => drop(self.mod_reviews.insert(id, Err(why.to_owned()))),
            }
        }
    }

    /// Takes the accepted differences once they are read or saved. Returns why a save failed, which keeps the list.
    fn receive_allowed(&mut self) -> Option<String> {
        let answer = finished(&mut self.allowing)?;
        let answer = answer.unwrap_or_else(|()| Err("Accepted differences couldn't be read or saved.".into()));
        match answer {
            Err(why) if matches!(self.allowed, Some(Ok(_))) => Some(why),
            answer => {
                self.allowed = Some(answer);
                self.find_accepted();
                None
            }
        }
    }

    fn find_accepted(&mut self) {
        self.accepted.clear();
        self.shown = None;
        let Some(Ok(allowed)) = &self.allowed else { return };
        if allowed.is_empty() {
            return;
        }
        for (at, row) in self.rows.iter().enumerate() {
            for target in 1..row.cells.len() {
                if allow(row, &self.columns, target).is_ok_and(|this| allowed.contains(&this)) {
                    self.accepted.insert((at, target));
                }
            }
        }
    }

    /// Works the comparison out again once every file has arrived, or once the host's settings changed.
    fn build(&mut self, view: &HostView) {
        // A new day on the host doesn't change the view's generation.
        let host_date = view.schedule.clock.as_ref().map(|(now, _)| now.date());
        if self.reading() || self.built == Some((view.generation, host_date)) {
            return;
        }
        let mut all = listed(view);
        all.sort_by_key(|c| c.id != self.reference);
        self.others = all
            .iter()
            .filter(|c| c.id != self.reference)
            .map(|c| (c.id.clone(), c.name.clone()))
            .collect();
        share_aliases(&mut all, &self.served);
        all.retain(|c| c.id == self.reference || self.targets.contains(&c.id));
        (self.rows, self.hidden) = compare(&all, &self.served);
        // What the host said about a mod list that has changed since is no longer about the next start.
        for old in &self.columns {
            let Some(now) = all.iter().find(|c| c.id == old.id) else { continue };
            if now.basis != old.basis || now.map != old.map {
                self.safety.remove(&old.id);
                self.mod_reviews.remove(&old.id);
                self.wanted
                    .retain(|_, (read, of)| matches!(read, Read::Ini | Read::Share) || *of != old.id);
            }
        }
        for column in &mut all {
            if let Some(next) = host_next(&self.mod_reviews, &column.id) {
                column.load(next.to_vec());
            }
        }
        self.mods = compare_mods(&all, &self.mod_reviews);
        self.other_date = host_date.is_some_and(|date| date != Local::now().date_naive());
        self.columns = all;
        self.built = Some((view.generation, host_date));
        let (rows, columns) = (&self.rows, &self.columns);
        self.review.retain(|(id, key), kept| {
            let row = rows.iter().find(|row| row.key == *key);
            let target = columns.iter().position(|c| c.id == *id);
            row.zip(target)
                .is_some_and(|(row, target)| change(row, columns, target).is_ok_and(|now| now == *kept))
        });
        self.find_accepted();
    }

    fn filter_rows(&mut self) {
        if self.shown.is_some() {
            return;
        }
        let words = self.filter.trim().to_lowercase();
        let has = |text: &str| words.split_whitespace().all(|word| text.contains(word));
        let settings = self.rows.iter().enumerate();
        let open = |at: usize, row: &Row| {
            let mut same = row.same.iter().enumerate();
            same.any(|(target, same)| !same && (self.show_accepted || !self.accepted.contains(&(at, target))))
        };
        let settings = settings.filter(|(at, row)| has(&row.search) && (self.everything || open(*at, row)));
        let mods = self.mods.iter().enumerate().filter(|(_, row)| {
            has(&format!("{} {}", row.name.to_lowercase(), row.id))
                && (self.everything || row.cells.iter().any(|cell| cell.as_ref().is_none_or(|cell| cell.differs)))
        });
        self.shown = Some([settings.map(|(at, _)| at).collect(), mods.map(|(at, _)| at).collect()]);
    }

    fn add_to_review(&mut self, at: usize, targets: impl Iterator<Item = usize>) {
        let Some(row) = self.rows.get(at) else { return };
        for target in targets.filter(|target| !self.accepted.contains(&(at, *target))) {
            if let (Some(column), Ok(change)) = (self.columns.get(target), change(row, &self.columns, target)) {
                self.review.insert((column.id.clone(), row.key.clone()), change);
            }
        }
    }
}

/// The servers' names, the reference first, as the shared grid heads its columns.
fn headings(columns: &[Column]) -> Vec<&str> {
    columns.iter().map(|column| column.name.as_str()).collect()
}

/// The columns that fit, with buttons to the others.
fn pages(ui: &mut Ui, panel: &mut Panel) -> Columns {
    let shape = super::columns(ui.available_width() - ROW_EDGES, panel.columns.len(), panel.first);
    let (others, fit) = (panel.columns.len().saturating_sub(1), shape.others.len());
    panel.first = shape.others.start.saturating_sub(1);
    if fit < others {
        ui.horizontal_wrapped(|ui| {
            let back = ui.add_enabled(panel.first > 0, egui::Button::new("Previous servers"));
            let on = ui.add_enabled(panel.first + fit < others, egui::Button::new("Next servers"));
            if back.clicked() {
                panel.first = panel.first.saturating_sub(fit);
            } else if on.clicked() {
                panel.first = (panel.first + fit).min(others - fit);
            }
            let last = shape.others.end - 1;
            ui.colored_label(MUTED, format!("Servers {} to {last} of {others}", shape.others.start));
        });
    }
    shape
}

/// A button that is off with `why` as its reason.
fn button(ui: &mut Ui, text: &str, why: Option<&str>) -> bool {
    explained(ui.add_enabled(why.is_none(), egui::Button::new(text)), why).clicked()
}

// One active comparison per desktop. keep_current clears the previous session before
// reading replies, including when the same connection changes hosts and then comes back.
fn panel_for(ctx: &egui::Context) -> Arc<Mutex<Panel>> {
    ctx.data_mut(|data| {
        let id = egui::Id::unique("connected-compare");
        data.get_temp_mut_or_insert_with::<Arc<Mutex<Panel>>>(id, Arc::<Mutex<Panel>>::default)
            .clone()
    })
}

impl App {
    /// The comparison of a connected host's servers: the button that opens it, and its window.
    pub(in crate::ui) fn operations_connected(&mut self, ui: &mut Ui, index: usize) {
        let Some(link) = self.client.as_ref() else { return };
        let (repeatable, server) = {
            let config = self.engine.config();
            (
                config.repeatable_settings.clone(),
                config.servers.get(index).map(|s| (s.endpoint.clone(), s.name.clone())),
            )
        };
        let Some((id, name)) = server.filter(|(id, _)| !id.is_empty()) else {
            return;
        };
        let (shared, salt, offline) = (link.session.view.clone(), link.salt(), link.refusal("iniRead"));
        let ctx = ui.ctx().clone();
        let state = panel_for(&ctx);
        let mut panel = lock(&state);
        panel.keep_current(&shared, &lock(&shared));
        let opens = egui::Button::new("Compare servers and check mods");
        let opens = explained(ui.add_enabled(offline.is_none(), opens), offline.as_deref());
        if opens
            .on_hover_text("Shows how this server's settings and mods differ from the rest of its cluster.")
            .clicked()
        {
            (panel.open, panel.closing) = (true, false);
        }
        if !panel.open {
            // Also clears away answers that came after the window was closed.
            panel.receive(&mut lock(&shared), &repeatable);
            return;
        }
        if panel.reference != id {
            panel.choose(&id, &lock(&shared));
        }
        panel.receive(&mut lock(&shared), &repeatable);
        if offline.is_none() {
            let settled = panel.reread && {
                let view = lock(&shared);
                panel.sent.iter().all(|sent| sent.outcome(&view).2)
            };
            let unread = panel.served.is_empty() && panel.wanted.is_empty();
            if let Some(link) = self.client.as_ref().filter(|_| settled || unread) {
                panel.read(&link.session);
            }
        }
        panel.build(&lock(&shared));
        if offline.is_some() || !panel.open {
            // What was read or proposed before the connection dropped needs a new click on the host as it is now.
            panel.unshare();
            if panel.confirming.take().is_some() {
                self.engine
                    .toast_error("Cluster standard was not saved. Reconnect and review it again.");
            }
        } else if panel.confirming.is_some()
            && !panel.reading()
            && !panel
                .wanted
                .values()
                .any(|(read, _)| matches!(read, Read::ModReview | Read::Requirements))
        {
            if let Some(request) = panel.confirming.take() {
                let fresh = panel.standard_sample();
                panel.standard.submit(&ctx, request, move || Ok(fresh));
            }
        }
        if let Some(why) = panel.receive_allowed() {
            self.engine.toast_error(why);
        }
        let unread = panel.allowed.is_none() && panel.allowing.is_none();
        if let Some(host) = panel.host.clone().filter(|_| unread) {
            panel.allowing = Some(worker(&ctx, move || load_allowed(&allowed_path(&host))));
        }
        panel.filter_rows();

        let (mut open, mut answer, mut todo) = (true, None, Vec::new());
        let window = egui::Id::unique(("connected-compare-window", salt));
        shell(&ctx, window, format!("Compare {name} on {}", self.client_host()))
            .open(&mut open)
            .show(&ctx, |ui| {
                // Above the scrolling part, so it is seen wherever that has been scrolled to.
                if panel.closing {
                    answer = close_question(ui, panel.review.len());
                }
                egui::ScrollArea::vertical()
                    .auto_shrink(false)
                    .show(ui, |ui| self.connected_window(ui, &mut panel, offline.as_deref(), &mut todo));
            });
        for act in todo {
            self.connected_act(&mut panel, &ctx, act);
        }
        let asked = !open || (self.dialog.is_none() && escaped(&ctx));
        let reviewed = panel.review.len();
        if settle_close(asked, answer, reviewed, &mut panel.closing) {
            let (session, host, serial) = (panel.session.clone(), panel.host.take(), panel.serial);
            let (allowed, allowing) = (panel.allowed.take(), panel.allowing.take());
            *panel = Panel {
                session,
                host,
                serial,
                allowed,
                allowing,
                ..Panel::default()
            };
        } else if !panel.wanted.is_empty() || panel.reread || panel.allowing.is_some() {
            ctx.request_repaint_after(no_faster(WAIT));
        }
    }

    /// Why nothing can be added to or sent from the review now.
    fn connected_hold(&self, panel: &Panel) -> Option<String> {
        if self.locked {
            return Some("Unlock to change this".into());
        }
        let busy = panel.reading() || panel.reread;
        self.client_why("iniEdit")
            .or_else(|| busy.then(|| "Wait for the current work to finish".to_owned()))
    }

    /// Why the mods of `id` can't be copied from the reference now. An unsaved mod edit here would make the preview
    /// differ from the lists the host copies.
    fn connected_mods_hold(&self, panel: &Panel, id: &str) -> Option<String> {
        if self.locked {
            return Some("Unlock to change this".into());
        }
        let drafted = self.client.as_ref().is_some_and(|link| {
            let view = lock(&link.session.view);
            let touches = |profile: &str| profile == id || profile == panel.reference;
            view.drafts.iter().any(|d| d.group == "mods" && touches(&d.profile_id))
        });
        self.client_mods_copy_refusal(crate::mods::ModCopyOptions::default())
            .or_else(|| self.client_mods_copy_kept(&panel.reference, id))
            .or_else(|| drafted.then(|| "Save or discard the mod edits on these servers first.".to_owned()))
    }

    fn connected_window(&self, ui: &mut Ui, panel: &mut Panel, offline: Option<&str>, todo: &mut Vec<Do>) {
        let waiting = panel.reading() || panel.reread;
        ui.horizontal_wrapped(|ui| {
            if let Some(reference) = panel.columns.first() {
                ui.colored_label(MUTED, "Reference");
                pill(ui, &reference.name, ACCENT);
            }
            if !panel.others.is_empty() {
                ui.colored_label(MUTED, "Compare with");
            } else if !waiting {
                ui.colored_label(MUTED, "No other server on this host to compare with.");
            }
            for (id, name) in &panel.others {
                if chip(ui, panel.targets.contains(id), name) && offline.is_none() && !panel.reread {
                    todo.push(Do::Toggle(id.clone()));
                }
            }
        });
        ui.horizontal_wrapped(|ui| {
            if waiting && offline.is_none() {
                busy(ui);
                ui.label("Waiting for the host...");
            } else if button(ui, "Refresh", offline) {
                todo.push(Do::Refresh);
            }
            if let Some(at) = panel.read_at {
                let note = format!("Read from the host at {}. Shows what each next start uses.", at.format("%H:%M:%S"));
                ui.colored_label(MUTED, note);
            }
        });
        if let Some(why) = offline {
            banner(ui, WARN, why, None);
        }
        if let Some(link) = self.client.as_ref() {
            let view = lock(&link.session.view);
            for sent in &panel.sent {
                let (text, worked, _) = sent.outcome(&view);
                ui.colored_label(worked.map_or(MUTED, |worked| if worked { GOOD } else { BAD }), text);
            }
            let compared = |id: &str| panel.columns.iter().any(|c| c.id == id);
            if view.drafts.iter().any(|d| compared(&d.profile_id)) {
                ui.colored_label(WARN, "Edits in this app that aren't saved to the host yet aren't part of this.");
            }
        }
        if panel.columns.is_empty() {
            return;
        }
        let differing = !panel.everything && panel.filter.trim().is_empty();
        summary(ui, panel.columns.len(), panel.shown.as_ref(), differing, panel.review.len());
        if let Some(link) = self.client.as_ref().filter(|_| offline.is_none()) {
            ui.collapsing("Cluster standard", |ui| {
                if panel.confirming.is_some() || panel.reading() {
                    busy_line(ui, "Checking the host settings and mod list…");
                    return;
                }
                if !panel.review.is_empty() || panel.reread {
                    ui.label("Finish reviewing changes before saving a standard.");
                    return;
                }
                let refusal = link.refusal("modReview");
                panel.ask_mod_reviews(&link.session, refusal.as_deref());
                if panel
                    .wanted
                    .values()
                    .any(|(read, _)| matches!(read, Read::ModReview | Read::Requirements))
                {
                    busy_line(ui, "Reading the host's next-start mods…");
                    return;
                }
                let sample = panel.standard_sample();
                panel.standard.draw(ui, sample.clone(), &mut panel.confirming);
                if panel.confirming.is_some() {
                    panel.read(&link.session);
                    panel.ask_mod_reviews(&link.session, refusal.as_deref());
                    return;
                }
                if let Some(why) = link.refusal("standardRead") {
                    panel.unshare();
                    ui.colored_label(MUTED, format!("Sharing with other operators: {why}"));
                    return;
                }
                let waiting = panel.wanted.values().any(|(read, _)| matches!(read, Read::Standard | Read::Share));
                let hold = if self.locked {
                    Some("Unlock to change this".to_owned())
                } else {
                    link.refusal("standardSave")
                };
                let (publish, host) = (panel.standard.offer(), panel.host.clone().unwrap_or_default());
                match panel.shared.draw(ui, &sample, &host, publish, waiting, hold.as_deref()) {
                    Some(standard::Ask::Read) => {
                        let id = panel.reference.clone();
                        panel.ask(&link.session, Read::Standard, &id);
                    }
                    Some(standard::Ask::Save(body)) => panel.share(&link.session, body),
                    None => {}
                }
            });
        }
        ui.horizontal_wrapped(|ui| {
            for (view, name) in [(View::Settings, "Settings"), (View::Mods, "Mods"), (View::Checks, "Mod checks")] {
                if chip(ui, panel.view == view, name) {
                    panel.view = view;
                }
            }
            if panel.view != View::Checks {
                let hint = if panel.view == View::Mods {
                    "Mod name or ID"
                } else {
                    "Name, file or section"
                };
                let search = ui.add(search_field(&mut panel.filter).hint_text(hint).desired_width(190.0));
                let mut changed = spoken(search, "Filter the comparison").changed();
                let mut only = !panel.everything;
                if tick(ui, &mut only, "Differences only").changed() {
                    panel.everything = !only;
                    changed = true;
                }
                if panel.view == View::Settings && !panel.accepted.is_empty() {
                    changed |= tick(ui, &mut panel.show_accepted, "Show accepted").changed();
                }
                if changed {
                    panel.shown = None;
                    ui.ctx().request_repaint();
                }
            }
        });
        if panel.view != View::Settings {
            let guessed = |c: &&Column| c.loaded && host_next(&panel.mod_reviews, &c.id).is_none();
            let guessed: Vec<&Column> = panel.columns.iter().filter(guessed).collect();
            if !guessed.is_empty() {
                let names: Vec<&str> = guessed.iter().map(|c| c.name.as_str()).collect();
                let names = names.join(", ");
                let text =
                    format!("The host hasn't sent the next start's mods for {names}. Event mods and load order are worked out on this PC.");
                ui.colored_label(WARN, text);
            }
            if panel.other_date && guessed.iter().any(|c| c.events) {
                ui.colored_label(
                    WARN,
                    "Event mods are worked out for this PC's date, which isn't the host's date now.",
                );
            }
        }
        if panel.view != View::Settings && offline.is_none() {
            if let Some(link) = self.client.as_ref() {
                panel.ask_mod_reviews(&link.session, link.refusal("modReview").as_deref());
            }
        }
        match panel.view {
            View::Settings => self.connected_settings(ui, panel, todo),
            View::Mods => self.connected_mods(ui, panel, todo),
            View::Checks => self.connected_checks(ui, panel, todo),
        }
    }

    fn connected_settings(&self, ui: &mut Ui, panel: &mut Panel, todo: &mut Vec<Do>) {
        for column in &panel.columns {
            match panel.served.get(&column.id) {
                Some(Err(why)) => drop(ui.colored_label(BAD, format!("{}: {why}", column.name))),
                Some(Ok(files)) => {
                    for why in files.iter().filter_map(|file| file.lines.as_ref().err()) {
                        ui.colored_label(BAD, format!("{}: {why}", column.name));
                    }
                }
                None => drop(ui.colored_label(MUTED, format!("{}: its settings files haven't been read.", column.name))),
            }
        }
        if let Some(Err(why)) = &panel.allowed {
            ui.colored_label(WARN, why);
        }
        let Some([rows, _]) = panel.shown.clone() else { return };
        let mut note = "Names, ports and other settings each profile owns aren't compared.".to_owned();
        if panel.hidden > 0 {
            note.push_str(&format!(
                " {} that can hold a credential left out.",
                plural(panel.hidden, "setting")
            ));
        }
        if rows.is_empty() {
            ui.label(if panel.everything || !panel.filter.trim().is_empty() {
                "No settings match."
            } else if panel.columns.len() < 2 {
                "Choose a server to compare with."
            } else {
                "No differences in the settings that could be read."
            });
            ui.colored_label(MUTED, note);
            self.connected_review(ui, panel, todo);
            return;
        }
        let shape = pages(ui, panel);
        let picked = panel.picked.as_ref().and_then(|(key, id)| {
            let row = panel.rows.iter().position(|row| row.key == *key)?;
            Some((row, panel.columns.iter().position(|c| c.id == *id)?))
        });
        let name = |at: usize| {
            let row = &panel.rows[at];
            let hint = format!("{}\n[{}]\n{}", row.name, row.section, FILES[row.key.file]);
            (row.setting.map_or_else(|| row.name.clone(), |s| s.label.clone()), hint)
        };
        let value = |at: usize, target: usize| {
            let row = &panel.rows[at];
            let (colour, state) = match (&row.cells[target], row.same[target]) {
                (None, _) => (BAD, "Unknown"),
                _ if target == 0 => (TEXT, ""),
                _ if row.cells[0].is_none() => (BAD, "The first server's value is unknown"),
                (_, true) => (MUTED, "Same"),
                _ if panel.accepted.contains(&(at, target)) => (GOOD, "Accepted difference"),
                (_, false) => (WARN, "Different"),
            };
            (value_text(row.cells[target].as_ref()), colour, state)
        };
        legend(ui, &[("Same", MUTED), ("Different", WARN), ("Accepted", GOOD), ("Unknown", BAD)]);
        let names = headings(&panel.columns);
        if let Some((row, target)) = grid(ui, "connected-settings", &names, &shape, &rows, picked, name, value) {
            panel.picked = Some((panel.rows[row].key.clone(), panel.columns[target].id.clone()));
        }
        ui.colored_label(MUTED, format!("{}. {note}", plural(rows.len(), "setting")));
        if let Some((at, target)) = picked {
            self.connected_cell(ui, panel, at, target, todo);
        }
        self.connected_review(ui, panel, todo);
    }

    fn connected_cell(&self, ui: &mut Ui, panel: &Panel, at: usize, target: usize, todo: &mut Vec<Do>) {
        let (row, column) = (&panel.rows[at], &panel.columns[target]);
        let hold = self.connected_hold(panel);
        card(ui, |ui| {
            card_title(ui, &format!("{} on {}", row.name, column.name));
            ui.colored_label(MUTED, format!("{}, section [{}]", FILES[row.key.file], row.section));
            if target > 0 {
                let reference = value_text(row.cells[0].as_ref());
                ui.colored_label(MUTED, format!("Reference, {}: {reference}", panel.columns[0].name));
            }
            match &row.cells[target] {
                None => drop(ui.colored_label(BAD, "The host couldn't serve this file.")),
                Some(found) => {
                    let area = egui::ScrollArea::vertical().id_salt("connected-cell").max_height(110.0);
                    area.auto_shrink([false, true]).show(ui, |ui| {
                        ui.label(format!("Next start: {}", lines_text(&found.next)));
                        if found.disk != found.next {
                            ui.label(format!("In the file now: {}", lines_text(&found.disk)));
                        }
                    });
                }
            }
            if let Some(setting) = row.setting {
                ui.colored_label(MUTED, setting.default_label());
                self.comparison_context(ui, &column.id, setting);
            }
            sharing_line(ui, column);
            ui.horizontal_wrapped(|ui| {
                if target > 0 {
                    let chosen = panel.review.contains_key(&(column.id.clone(), row.key.clone()));
                    let accepted = panel.accepted.contains(&(at, target));
                    let change = change(row, &panel.columns, target);
                    let why = match &change {
                        Err(why) => Some(*why),
                        Ok(_) if accepted => Some("Stop accepting this difference first."),
                        Ok(_) if chosen => Some("Already in the review below."),
                        Ok(_) => hold.as_deref(),
                    };
                    let mut add = explained(ui.add_enabled(why.is_none(), egui::Button::new("Add to review")), why);
                    if change.is_ok_and(|change| change.want.is_none()) {
                        add = add.on_hover_text(removes_line(&column.name));
                    }
                    if add.clicked() {
                        todo.push(Do::Review(at, target));
                    }
                    let why = match &panel.allowed {
                        _ if panel.allowing.is_some() => Some("Wait for the current work to finish"),
                        None => Some("Accepted differences haven't been read yet."),
                        Some(Err(why)) => Some(why.as_str()),
                        Some(Ok(_)) => allow(row, &panel.columns, target).err(),
                    };
                    let text = if accepted { "Stop accepting" } else { "Accept difference" };
                    if button(ui, text, why) {
                        todo.push(Do::Allow(at, target, !accepted));
                    }
                    if accepted {
                        ui.colored_label(MUTED, "Accepted on this PC only, until either value changes.");
                    }
                } else if row.same.iter().any(|same| !same) && button(ui, "Review for every server", hold.as_deref()) {
                    todo.push(Do::ReviewRow(at));
                }
                if ui.button("Open its settings").clicked() {
                    todo.push(Do::Settings(column.id.clone(), row.setting.map(|s| s.key)));
                }
            });
        });
    }

    fn connected_review(&self, ui: &mut Ui, panel: &Panel, todo: &mut Vec<Do>) {
        if panel.review.is_empty() {
            return;
        }
        let hold = self.connected_hold(panel);
        card(ui, |ui| {
            card_title(ui, "Changes to review");
            ui.colored_label(MUTED, "Nothing is sent to the host until you apply these.");
            let words = |value: &Option<String>| value.clone().unwrap_or_else(|| "Game default".into());
            let area = egui::ScrollArea::vertical().id_salt("connected-review").max_height(180.0);
            area.auto_shrink([false, true]).show(ui, |ui| {
                for (id, change) in &panel.review {
                    let Some(column) = panel.columns.iter().find(|c| c.id == id.0) else {
                        continue;
                    };
                    ui.push_id(id, |ui| {
                        ui.horizontal_wrapped(|ui| {
                            if ui.button("Remove").clicked() {
                                todo.push(Do::Unreview(id.clone()));
                            }
                            let (seen, want) = (words(&change.seen), words(&change.want));
                            ui.label(format!("{}: {} changes from {seen} to {want}", column.name, change.name));
                            sharing_line(ui, column);
                        });
                    });
                }
            });
            let text = format!("Apply {} on {}", plural(panel.review.len(), "change"), self.client_host());
            let apply = ui.add_enabled(hold.is_none(), styled(&text, Look::Primary));
            let apply =
                apply.on_hover_text("The host makes a safety copy of each file first. A running server uses the changes after a restart.");
            if explained(apply, hold.as_deref()).clicked() {
                todo.push(Do::Apply);
            }
        });
    }

    fn connected_mods(&self, ui: &mut Ui, panel: &mut Panel, todo: &mut Vec<Do>) {
        for column in panel.columns.iter().filter(|c| !c.loaded) {
            ui.colored_label(WARN, format!("{}: the host hasn't sent its settings yet.", column.name));
        }
        if panel.columns.iter().any(|c| !matches!(panel.mod_reviews.get(&c.id), Some(Ok(_)))) {
            ui.colored_label(
                WARN,
                "Installed files aren't known for every server here, so they aren't all compared.",
            );
        }
        let Some([_, rows]) = panel.shown.clone() else { return };
        if rows.is_empty() {
            ui.label(if panel.mods.is_empty() {
                "No mods are listed for the servers that could be read."
            } else if panel.everything || !panel.filter.trim().is_empty() {
                "No mods match."
            } else {
                "No differences in the mods of the servers that could be read."
            });
            return;
        }
        let shape = pages(ui, panel);
        let picked = panel.picked_mod.as_ref().and_then(|(mod_id, id)| {
            let row = panel.mods.iter().position(|row| row.id == *mod_id)?;
            Some((row, panel.columns.iter().position(|c| c.id == *id)?))
        });
        let name = |at: usize| (panel.mods[at].name.clone(), format!("Mod ID {}", panel.mods[at].id));
        let value = |at: usize, target: usize| match &panel.mods[at].cells[target] {
            None => ("Unknown".to_owned(), BAD, "Unknown"),
            Some(cell) if target == 0 => (mod_text(cell), TEXT, ""),
            Some(cell) if !panel.columns[0].loaded => (mod_text(cell), BAD, "The first server's mods are unknown"),
            Some(cell) if cell.differs => (mod_text(cell), WARN, "Different"),
            Some(cell) => (mod_text(cell), MUTED, "Same"),
        };
        legend(ui, &[("Same", MUTED), ("Different", WARN), ("Unknown", BAD)]);
        let names = headings(&panel.columns);
        if let Some((row, target)) = grid(ui, "connected-mods", &names, &shape, &rows, picked, name, value) {
            panel.picked_mod = Some((panel.mods[row].id, panel.columns[target].id.clone()));
        }
        ui.colored_label(
            MUTED,
            "Shows the load order of the next start, with event mods and Extra arguments. An installed file doesn't prove the game loaded it.",
        );
        let Some((at, target)) = picked else { return };
        let column = &panel.columns[target];
        card(ui, |ui| {
            card_title(ui, &format!("{} on {}", panel.mods[at].name, column.name));
            let mod_cell = panel.mods[at].cells[target].as_ref();
            ui.label(mod_cell.map_or_else(|| "Unknown".to_owned(), mod_text));
            let file = mod_cell.map_or(FileSeen::Unreadable, |cell| cell.file);
            ui.label(match (panel.mod_reviews.get(&column.id), file) {
                (Some(Ok(review)), FileSeen::File(_)) => format!("{}, read at {}", file_text(file), review.at.format("%H:%M:%S")),
                (Some(Err(why)), _) => format!("Installed file unknown. {why}"),
                _ => "Installed file unknown.".to_owned(),
            });
            self.connected_mod_buttons(ui, panel, target, todo);
        });
    }

    fn connected_mod_buttons(&self, ui: &mut Ui, panel: &Panel, target: usize, todo: &mut Vec<Do>) {
        let id = &panel.columns[target].id;
        ui.horizontal_wrapped(|ui| {
            if target > 0 {
                let why = self.connected_mods_hold(panel, id);
                if button(ui, "Review copying mods", why.as_deref()) {
                    todo.push(Do::CopyMods(id.clone()));
                }
            }
            if ui.button("Open its mods").clicked() {
                todo.push(Do::Mods(id.clone()));
            }
            if panel.view == View::Checks {
                let why = if self.locked {
                    Some("Unlock to change this".to_owned())
                } else {
                    self.client_why_for("backupCreate", id)
                };
                if button(ui, "Back up now", why.as_deref()) {
                    todo.push(Do::Backup(id.clone()));
                }
            }
        });
    }

    fn connected_checks(&self, ui: &mut Ui, panel: &mut Panel, todo: &mut Vec<Do>) {
        ui.horizontal_wrapped(|ui| {
            for column in &panel.columns {
                if chip(ui, panel.checked == column.id, &column.name) {
                    panel.checked.clone_from(&column.id);
                }
            }
        });
        let at = panel.columns.iter().position(|c| c.id == panel.checked).unwrap_or(0);
        let id = panel.columns[at].id.clone();
        panel.checked.clone_from(&id);
        // Asked for the server on screen only, as a long backup list takes the host a while.
        if !panel.safety.contains_key(&id) {
            if let Some(link) = self.client.as_ref().filter(|link| link.refusal("iniRead").is_none()) {
                let mut safety = Safety::default();
                for read in [Read::Checks, Read::Backups] {
                    match link.refusal_for(read.route().0, &id) {
                        None => panel.ask(&link.session, read, &id),
                        Some(why) if read == Read::Checks => safety.checks = Some(Err(why)),
                        Some(why) => safety.backup = Some(Err(why)),
                    }
                }
                panel.safety.insert(id.clone(), safety);
            }
        }
        card(ui, |ui| {
            let column = &panel.columns[at];
            card_title(ui, &format!("Before {} starts", column.name));
            if column.loaded {
                let text = format!("{}, {} in the next start", map_name(&column.map), plural(column.mods.len(), "mod"));
                ui.colored_label(MUTED, text);
            }
            if panel.wanted.values().any(|(read, of)| *read != Read::Ini && *of == id) {
                busy_line(ui, "Asking the host...");
            }
            for (risk, text) in findings(&panel.columns, at, panel.safety.get(&id), &panel.mod_reviews) {
                let (word, colour) = match risk {
                    Risk::Problem => ("Problem", BAD),
                    Risk::Warning => ("Check", WARN),
                    Risk::Note => ("Note", MUTED),
                };
                ui.horizontal_wrapped(|ui| {
                    pill(ui, word, colour);
                    ui.label(text);
                });
            }
            self.connected_mod_buttons(ui, panel, at, todo);
            if let Some(link) = self.client.as_ref().filter(|link| link.refusal("modReview").is_none()) {
                let busy = panel
                    .wanted
                    .values()
                    .any(|(r, of)| matches!(r, Read::ModReview | Read::Requirements) && *of == id);
                if button(ui, "Check installed files with CurseForge", busy.then_some("Waiting for the host")) {
                    panel.ask(&link.session, Read::Requirements, &id);
                }
            }
        });
    }

    fn connected_act(&mut self, panel: &mut Panel, ctx: &egui::Context, act: Do) {
        let place = |app: &App, id: &str| app.engine.config().servers.iter().position(|s| s.endpoint == id);
        match act {
            Do::Refresh => {
                panel.sent.clear();
                if let Some(link) = self.client.as_ref() {
                    panel.read(&link.session);
                }
            }
            Do::Toggle(id) => {
                panel.built = None;
                if panel.targets.remove(&id) {
                    panel.served.remove(&id);
                    panel.safety.remove(&id);
                    panel.mod_reviews.remove(&id);
                    panel.review.retain(|(of, _), _| *of != id);
                    panel.wanted.retain(|_, (_, of)| *of != id);
                } else if let Some(link) = self.client.as_ref() {
                    panel.ask(&link.session, Read::Ini, &id);
                    panel.targets.insert(id);
                }
            }
            Do::Settings(id, _) | Do::Mods(id) if place(self, &id).is_none() => {
                self.engine.toast_error("That server is no longer on the host.");
            }
            Do::Settings(id, key) => {
                self.connected_open(panel, &id, Page::GameSettings);
                if let Some(key) = key.filter(|_| !panel.open) {
                    self.settings.focus_compared_setting(key);
                }
            }
            Do::Mods(id) => self.connected_open(panel, &id, Page::Mods),
            Do::CopyMods(id) => {
                if let Some(index) = place(self, &id).filter(|_| self.connected_mods_hold(panel, &id).is_none()) {
                    self.dialog = Some(Dialog::copy_mods(index, id, Some(panel.reference.clone())));
                }
            }
            Do::Backup(id) => {
                if let Some(index) = place(self, &id).filter(|_| !self.locked) {
                    self.client_act(Some(index), HostAct::Backup);
                }
            }
            Do::Review(at, target) if self.connected_hold(panel).is_none() => panel.add_to_review(at, target..target + 1),
            Do::ReviewRow(at) if self.connected_hold(panel).is_none() => panel.add_to_review(at, 1..panel.columns.len()),
            Do::Review(..) | Do::ReviewRow(_) => {}
            Do::Allow(at, target, on) => self.connected_allow(panel, ctx, at, target, on),
            Do::Unreview(id) => drop(panel.review.remove(&id)),
            Do::Apply => self.connected_apply(panel),
        }
    }

    /// Keeps or forgets an accepted difference on this PC. Nothing is sent to the host.
    fn connected_allow(&self, panel: &mut Panel, ctx: &egui::Context, at: usize, target: usize, on: bool) {
        let ready = matches!(panel.allowed, Some(Ok(_))) && panel.allowing.is_none();
        let (Some(link), Some(host)) = (self.client.as_ref(), panel.host.clone().filter(|_| ready)) else {
            return;
        };
        let Some(row) = panel.rows.get(at) else { return };
        let Ok(item) = allow(row, &panel.columns, target) else { return };
        let servers: HashSet<String> = lock(&link.session.view).servers.iter().map(|s| s.id.clone()).collect();
        if on {
            let id = (panel.columns[target].id.clone(), row.key.clone());
            panel.review.remove(&id);
        }
        panel.allowing = Some(worker(ctx, move || save_allowed(&allowed_path(&host), &item, on, &servers)));
    }

    fn connected_open(&mut self, panel: &mut Panel, id: &str, page: Page) {
        let index = self.engine.config().servers.iter().position(|s| s.endpoint == id);
        if index.is_some_and(|index| self.open_server_at(index, Some((page, 0)))) {
            panel.open = false;
        }
    }

    /// Sends the reviewed changes, one edit for each file. The host checks the key's permission, the lock on a running
    /// server, and that each value is still the one reviewed.
    fn connected_apply(&mut self, panel: &mut Panel) {
        if panel.review.is_empty() || self.connected_hold(panel).is_some() {
            return;
        }
        let Some(shared) = self.client.as_ref().map(|link| link.session.view.clone()) else {
            return;
        };
        let host = self.client_host();
        panel.sent.clear();
        for batch in batches(&panel.columns, std::mem::take(&mut panel.review)) {
            let Some(column) = panel.columns.iter().find(|c| c.id == batch.id) else {
                continue;
            };
            let file = FILES[batch.file];
            let what = format!("{}: {} in {file}", column.name, plural(batch.changes.len(), "setting"));
            let index = self.engine.config().servers.iter().position(|s| s.endpoint == batch.id);
            let revision = panel.served.get(&batch.id).and_then(|files| files.as_ref().ok());
            let drafted = {
                let view = lock(&shared);
                let sharing = column.sharing.iter().map(|(id, _)| id);
                std::iter::once(&batch.id)
                    .chain(sharing)
                    .any(|id| view.ini_draft(id, file).is_some())
            };
            let refused = if let Some(name) = &batch.conflict {
                Some(sharing_conflict(name))
            } else if drafted {
                Some(format!("Save or discard the edits to {file} in this app first."))
            } else if index.is_none() || revision.is_none() {
                Some("This server changed on the host. Refresh the comparison.".into())
            } else {
                self.client_why_for("iniEdit", &batch.id)
            };
            let built = Built {
                operation: "iniEdit",
                what: format!("Change {what}"),
                path: format!("/api/host/1/profiles/{}/ini", segment(&batch.id)),
                body: {
                    let mut body = edit_body(&batch, revision.map_or("", |files| &files[batch.file].revision));
                    if let Some(pin) = revision.and_then(|f| f[batch.file].installation.as_deref()) {
                        body["installationRevision"] = serde_json::json!(pin);
                    }
                    body
                },
                preview: None,
                survivor: None,
                verb: "Apply",
            };
            let running = index.and_then(|index| self.engine.state_of(index)) != Some(RunState::Stopped);
            let sent = Sent {
                label: format!("{} on {host}", built.what),
                profile: batch.id,
                what,
                from: lock(&shared).commands.len(),
                running,
                refused,
            };
            if sent.refused.is_none() {
                self.client_send(index, built);
            }
            panel.sent.push(sent);
        }
        panel.reread = true;
    }
}

fn sharing_line(ui: &mut Ui, column: &Column) {
    if !column.sharing.is_empty() {
        let names: Vec<&str> = column.sharing.iter().map(|(_, name)| name.as_str()).collect();
        ui.colored_label(WARN, format!("This file is shared with {}.", names.join(", ")));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::remote_host::{Conn, Fetched};
    use crate::ui::tests::{draw_headless, TALL};
    use std::sync::mpsc::Receiver;
    use std::time::Instant;

    const ALL: &[&str] = &[
        "profiles",
        "iniRead",
        "iniEdit",
        "checks",
        "backups",
        "modCopy",
        "modCopyRevision",
        "modReview",
    ];

    fn ini(id: &str, user: &str) -> Value {
        json!({"profileId": id, "files": {
            "Game.ini": {"revision": format!("game-{id}"), "content": ""},
            "GameUserSettings.ini": {"revision": format!("user-{id}"), "content": user}}})
    }

    /// Two stopped servers of one cluster on a live host. `folders` are their install folders.
    fn host(operations: &[&str], folders: [&str; 2]) -> (App, Receiver<Command>, Arc<Mutex<HostView>>) {
        let (mut app, commands) = crate::ui::client::live_host(operations, json!({}));
        let shared = app.client.as_ref().unwrap().session.view.clone();
        {
            let mut view = lock(&shared);
            for (id, folder) in ["one", "two"].into_iter().zip(folders) {
                let settings = json!({"settings": {
                        "identity_and_network": {"folder": folder},
                        "launch_and_map": {"cluster_id": "home"},
                        "mods": {"mods": [101, 102]}},
                    "revisions": {}});
                view.settings.insert(id.into(), settings);
            }
            for server in &mut view.servers {
                server.state = "stopped".into();
            }
            view.generation += 1;
        }
        app.sync_mirror();
        (app, commands, shared)
    }

    fn draw(app: &mut App, ctx: &egui::Context) {
        draw_headless(ctx, TALL, Vec::new(), &mut |ui| app.operations_connected(ui, 0));
    }

    fn panel(_app: &App, ctx: &egui::Context) -> Arc<Mutex<Panel>> {
        panel_for(ctx)
    }

    /// The key and path of each read sent, and the path and body of each change.
    type Requests = (Vec<(String, String)>, Vec<(String, Value)>);

    fn sent(commands: &Receiver<Command>) -> Requests {
        let (mut reads, mut calls) = (Vec::new(), Vec::new());
        for command in commands.try_iter() {
            match command {
                Command::Read { key, path, .. } => reads.push((key, path)),
                Command::Call(call) => calls.push((call.path, call.body)),
                _ => {}
            }
        }
        (reads, calls)
    }

    fn answer(shared: &Mutex<HostView>, key: &str, result: Result<Value, String>) {
        let at = Instant::now();
        lock(shared).reads.insert(key.to_owned(), Fetched { at, result });
    }

    /// Opens the window and answers its reads with these texts of GameUserSettings.ini.
    fn opened(app: &mut App, ctx: &egui::Context, commands: &Receiver<Command>, shared: &Mutex<HostView>, texts: [&str; 2]) {
        draw(app, ctx);
        lock(&panel(app, ctx)).open = true;
        draw(app, ctx);
        let (reads, calls) = sent(commands);
        assert!(calls.is_empty());
        assert_eq!(reads.len(), 2, "one read for each server of the cluster");
        for (key, path) in reads {
            let at = usize::from(path.contains("/two/"));
            answer(shared, &key, Ok(ini(["one", "two"][at], texts[at])));
        }
        draw(app, ctx);
    }

    fn row(panel: &Panel, name: &str) -> usize {
        panel.rows.iter().position(|row| row.name == name).expect("the setting")
    }

    /// The key, path and body of everything sent about the shared review. A read has no body.
    fn shared_calls(commands: &Receiver<Command>) -> Vec<(String, String, Value)> {
        let calls = commands.try_iter().filter_map(|command| match command {
            Command::Read { key, path, .. } => Some((key, path, Value::Null)),
            Command::Preview { key, path, body, .. } => Some((key, path, body)),
            _ => None,
        });
        calls.filter(|(_, path, _)| path.ends_with("/standard")).collect()
    }

    #[test]
    fn a_cluster_still_being_read_is_not_called_a_lone_server() {
        let ctx = egui::Context::default();
        let (mut app, _commands, _shared) = host(ALL, ["/srv/one", "/srv/two"]);
        draw(&mut app, &ctx);
        lock(&panel(&app, &ctx)).open = true;
        draw(&mut app, &ctx);
        let frame = draw_headless(&ctx, TALL, Vec::new(), &mut |ui| app.operations_connected(ui, 0));
        assert!(frame.text.contains("Waiting for the host") && !frame.text.contains("No other server"));
    }

    #[test]
    fn the_shared_review_is_asked_only_on_request_sent_once_and_dropped_with_its_host() {
        let ctx = egui::Context::default();
        let operations = [ALL, &["standardRead", "standardSave"][..]].concat();
        let (mut app, commands, shared) = host(&operations, ["/srv/one", "/srv/two"]);
        opened(&mut app, &ctx, &commands, &shared, [THREE, ONE]);
        draw(&mut app, &ctx);
        assert!(shared_calls(&commands).is_empty(), "private until asked");
        let state = panel(&app, &ctx);
        fn session(app: &App) -> &Session {
            &app.client.as_ref().unwrap().session
        }
        lock(&state).ask(session(&app), Read::Standard, "one");
        let read = shared_calls(&commands);
        assert_eq!(read.len(), 1);
        assert_eq!(read[0].1, "/api/host/1/profiles/one/standard");
        assert!(read[0].2.is_null());

        let reviewed = json!({"baseRevision": "r", "action": "publish", "standard": {"fields": [], "mods": null}});
        lock(&state).share(session(&app), reviewed.clone());
        let saved = shared_calls(&commands);
        assert_eq!(saved.len(), 1);
        assert_eq!(saved[0].1, "/api/host/1/profiles/one/standard");
        let body = saved[0].2.as_object().unwrap();
        assert_eq!(body.len(), 5, "the host, a request id and what was reviewed, nothing else");
        assert_eq!(body["hostId"], "stub-host");
        let id = body["requestId"].as_str().unwrap();
        assert!(id.len() == 32 && id.bytes().all(|b| b.is_ascii_hexdigit()));
        for part in ["baseRevision", "action", "standard"] {
            assert_eq!(body[part], reviewed[part]);
        }
        // A refresh keeps waiting for the save's answer, and a failed save is not sent again.
        lock(&state).read(session(&app));
        assert!(lock(&state).wanted.values().any(|(read, _)| *read == Read::Share));
        answer(&shared, &saved[0].0, Err("No answer".into()));
        draw(&mut app, &ctx);
        draw(&mut app, &ctx);
        assert!(shared_calls(&commands).iter().all(|(_, _, body)| body.is_null()));
        assert!(!lock(&state).wanted.values().any(|(read, _)| *read == Read::Share));

        // An answer that comes after the host changed belongs to nothing here.
        lock(&state).share(session(&app), reviewed.clone());
        let late = shared_calls(&commands);
        assert_eq!(late.len(), 1);
        lock(&shared).host_id = Some("other-host".into());
        draw(&mut app, &ctx);
        assert!(lock(&state).wanted.is_empty());
        answer(&shared, &late[0].0, Ok(json!({"version": 9})));
        draw(&mut app, &ctx);
        assert!(!lock(&shared).reads.keys().any(|key| key.starts_with(KEY)));
        lock(&state).host = None;
        lock(&state).share(session(&app), reviewed);
        assert!(shared_calls(&commands).is_empty(), "nothing is sent to a host that isn't known");
    }

    #[test]
    fn a_shared_review_asked_before_the_connection_dropped_is_not_shown_after_it() {
        let ctx = egui::Context::default();
        let operations = [ALL, &["standardRead", "standardSave"][..]].concat();
        let (mut app, commands, shared) = host(&operations, ["/srv/one", "/srv/two"]);
        opened(&mut app, &ctx, &commands, &shared, [THREE, ONE]);
        let state = panel(&app, &ctx);
        lock(&state).ask(&app.client.as_ref().unwrap().session, Read::Standard, "one");
        let read = shared_calls(&commands);
        assert_eq!(read.len(), 1);
        lock(&shared).machine.conn = Conn::Stale { since: Instant::now() };
        draw(&mut app, &ctx);
        assert!(lock(&state).wanted.values().all(|(read, _)| *read != Read::Standard));
        lock(&shared).machine.conn = Conn::Live;
        answer(&shared, &read[0].0, Ok(json!({})));
        draw(&mut app, &ctx);
        assert!(!lock(&shared).reads.contains_key(&read[0].0), "the late answer is dropped");
        assert!(shared_calls(&commands).is_empty(), "and nothing is read without a new click");
    }

    #[test]
    fn cluster_ids_that_differ_only_in_case_are_one_cluster() {
        let ctx = egui::Context::default();
        let (mut app, commands, shared) = host(ALL, ["/srv/one", "/srv/two"]);
        {
            let mut view = lock(&shared);
            view.settings.get_mut("two").unwrap()["settings"]["launch_and_map"]["cluster_id"] = json!("HOME");
            view.generation += 1;
        }
        opened(&mut app, &ctx, &commands, &shared, [THREE, ONE]);
        let state = panel(&app, &ctx);
        let panel = lock(&state);
        assert!(panel.targets.contains("two"));
        assert!(panel.columns.len() == 2 && panel.columns[0].cluster == panel.columns[1].cluster);
    }

    #[test]
    fn queued_rates_show_confirmed_disk_values_separately() {
        let mut body = ini("one", THREE);
        let file = &mut body["files"][FILES[1]];
        file["waitingForNextStart"] = Value::Bool(true);
        file["diskScalars"] = Value::String("[ServerSettings]\nXPMultiplier=1\n".into());
        let files = served_ini("one", &body, &[]).unwrap();
        let found = &files[1].lines.as_ref().unwrap().values().next().unwrap().found;
        assert_eq!(found.next, ["3"]);
        assert_eq!(found.disk, ["1"]);
    }

    #[test]
    fn host_installation_tokens_group_aliases_and_refuse_unknown_roots() {
        let (_, _, shared) = host(ALL, ["/srv/one", "/srv/two"]);
        let mut columns = listed(&lock(&shared));
        assert!(columns[0].sharing.is_empty());
        let mut served = BTreeMap::new();
        for id in ["one", "two"] {
            let mut body = ini(id, THREE);
            body["installationRevision"] = Value::Null;
            assert!(served_ini(id, &body, &[]).is_err());
            body["installationRevision"] = Value::String("a".repeat(64));
            served.insert(id.into(), served_ini(id, &body, &[]));
        }
        share_aliases(&mut columns, &served);
        assert_eq!(columns[0].sharing[0].0, "two");
        assert_eq!(columns[1].sharing[0].0, "one");
    }

    const THREE: &str = "[ServerSettings]\nXPMultiplier=3\n";
    const ONE: &str = "[ServerSettings]\nXPMultiplier=1\nMine=7\n";

    #[test]
    fn a_reviewed_change_is_sent_once_as_the_hosts_key_edit_with_what_was_reviewed() {
        let ctx = egui::Context::default();
        let (mut app, commands, shared) = host(ALL, ["/srv/one", "/srv/two"]);
        opened(&mut app, &ctx, &commands, &shared, [THREE, ONE]);
        let state = panel(&app, &ctx);
        let at = row(&lock(&state), "XPMultiplier");
        app.connected_act(&mut lock(&state), &ctx, Do::Review(at, 1));
        assert!(sent(&commands).1.is_empty(), "a review sends nothing");
        app.connected_act(&mut lock(&state), &ctx, Do::Apply);
        app.connected_act(&mut lock(&state), &ctx, Do::Apply);
        let body = json!({"file": "GameUserSettings.ini", "baseRevision": "user-two",
            "edits": [{"section": "ServerSettings", "key": "XPMultiplier", "value": "3", "base": "1"}]});
        assert_eq!(sent(&commands).1, [("/api/host/1/profiles/two/ini".to_owned(), body)]);
        assert!(lock(&state).review.is_empty());
        draw(&mut app, &ctx);
        assert!(sent(&commands).0.is_empty(), "the files are read again only once the host answered");
    }

    #[test]
    fn servers_on_one_install_are_written_once_and_an_unsaved_edit_here_stops_it() {
        let ctx = egui::Context::default();
        let (mut app, commands, shared) = host(ALL, ["/srv/one", "/srv/two"]);
        opened(&mut app, &ctx, &commands, &shared, [THREE, ONE]);
        let state = panel(&app, &ctx);
        let change = {
            let panel = lock(&state);
            change(&panel.rows[row(&panel, "XPMultiplier")], &panel.columns, 1).unwrap()
        };
        {
            let mut panel = lock(&state);
            panel.columns[1].sharing = vec![("three".into(), "Third".into())];
            panel.review.insert(("two".into(), change.key.clone()), change);
            assert!(lock(&shared).set_ini_draft("three", "GameUserSettings.ini", "r", "a", "b"));
        }
        app.connected_act(&mut lock(&state), &ctx, Do::Apply);
        assert!(sent(&commands).1.is_empty());
        assert!(lock(&state).sent[0]
            .refused
            .as_ref()
            .is_some_and(|why| why.contains("Save or discard")));

        let (_, _, shared) = host(ALL, ["/srv/ark", "/srv/ark/"]);
        let columns = listed(&lock(&shared));
        assert_eq!(columns[0].sharing[0].0, "two");
        let key = Key {
            file: 1,
            section: "s".into(),
            name: "k".into(),
        };
        let change = Change {
            key: key.clone(),
            section: "S".into(),
            name: "K".into(),
            seen: None,
            want: Some("1".into()),
            ordered: None,
        };
        let review = ["one", "two"].map(|id| ((id.to_owned(), key.clone()), change.clone()));
        let once = batches(&columns, review.clone().into_iter().collect());
        assert_eq!((once.len(), once[0].changes.len()), (1, 1));
        assert!(once[0].conflict.is_none());
        let mut review = review;
        review[1].1.seen = Some("2".into());
        let clash = batches(&columns, review.into_iter().collect());
        assert!(
            clash.len() == 1 && clash[0].conflict.is_some(),
            "two readings of one file are never settled by a guess"
        );
    }

    #[test]
    fn an_answer_that_is_late_or_for_another_server_is_never_shown() {
        let ctx = egui::Context::default();
        let (mut app, commands, shared) = host(ALL, ["/srv/one", "/srv/two"]);
        draw(&mut app, &ctx);
        let state = panel(&app, &ctx);
        lock(&state).open = true;
        draw(&mut app, &ctx);
        let early = sent(&commands).0;
        app.connected_act(&mut lock(&state), &ctx, Do::Refresh);
        let reads = sent(&commands).0;
        for (key, path) in &early {
            answer(&shared, key, Ok(ini(if path.contains("/two/") { "two" } else { "one" }, THREE)));
        }
        draw(&mut app, &ctx);
        assert!(lock(&state).served.is_empty(), "answers to the reads given up on");
        assert!(lock(&shared).reads.is_empty(), "and they aren't kept");
        for (key, _) in &reads {
            answer(&shared, key, Ok(ini("one", THREE)));
        }
        draw(&mut app, &ctx);
        let panel = lock(&state);
        assert!(panel.served["one"].is_ok() && panel.served["two"].is_err());
        assert!(panel.rows[row(&panel, "XPMultiplier")].cells[1].is_none());
        assert!(change(&panel.rows[row(&panel, "XPMultiplier")], &panel.columns, 1).is_err());
    }

    #[test]
    fn switching_install_paths_discards_even_identical_reviewed_files() {
        let ctx = egui::Context::default();
        let (mut app, commands, shared) = host(ALL, ["/srv/one", "/srv/two"]);
        opened(&mut app, &ctx, &commands, &shared, [THREE, ONE]);
        let state = panel(&app, &ctx);
        let at = row(&lock(&state), "XPMultiplier");
        app.connected_act(&mut lock(&state), &ctx, Do::Review(at, 1));
        assert_eq!(lock(&state).review.len(), 1);
        {
            let mut view = lock(&shared);
            view.settings.get_mut("two").unwrap()["settings"]["identity_and_network"]["folder"] = json!("/srv/new");
            view.generation += 1;
        }
        draw(&mut app, &ctx);
        let panel = lock(&state);
        assert!(panel.review.is_empty() && panel.served.is_empty() && panel.mod_reviews.is_empty());
        assert!(panel.wanted.values().any(|(kind, id)| *kind == Read::Ini && id == "two"));
        assert!(sent(&commands).1.is_empty());
    }

    #[test]
    fn a_revoked_key_clears_what_was_read_and_a_lost_connection_or_permission_sends_nothing() {
        let ctx = egui::Context::default();
        let (mut app, commands, shared) = host(ALL, ["/srv/one", "/srv/two"]);
        opened(&mut app, &ctx, &commands, &shared, [THREE, ONE]);
        let state = panel(&app, &ctx);
        let at = row(&lock(&state), "XPMultiplier");
        app.connected_act(&mut lock(&state), &ctx, Do::Review(at, 1));
        assert_eq!(lock(&state).review.len(), 1);
        lock(&shared).operations["iniEdit"] = json!(0);
        app.connected_act(&mut lock(&state), &ctx, Do::Apply);
        lock(&shared).operations["iniEdit"] = json!(1);
        lock(&shared).machine.conn = Conn::Stale { since: Instant::now() };
        app.connected_act(&mut lock(&state), &ctx, Do::Apply);
        draw(&mut app, &ctx);
        assert_eq!(lock(&state).review.len(), 1, "a dropped connection keeps the review");
        lock(&shared).machine.conn = Conn::Denied("revoked".into());
        draw(&mut app, &ctx);
        let panel = lock(&state);
        assert!(!panel.open && panel.served.is_empty() && panel.rows.is_empty() && panel.review.is_empty());
        let (reads, calls) = sent(&commands);
        assert!(reads.is_empty() && calls.is_empty());
    }

    #[test]
    fn a_value_the_host_may_hide_is_never_shown_or_copied() {
        let ctx = egui::Context::default();
        let (mut app, commands, shared) = host(ALL, ["/srv/one", "/srv/two"]);
        let first = "[ServerSettings]\nServerAdminPassword=\n[Mod]\nLink=\nNote=[hidden]\nTwice=1\nTwice=2\nGone=5\n";
        let second = "[ServerSettings]\nXPMultiplier=1\n[Mod]\nLink=plain\nNote=x\nTwice=1\n";
        opened(&mut app, &ctx, &commands, &shared, [first, second]);
        let state = panel(&app, &ctx);
        let panel = lock(&state);
        assert!(!panel
            .rows
            .iter()
            .any(|row| ["Note", "ServerAdminPassword"].contains(&row.name.as_str())));
        let change = |name: &str| change(&panel.rows[row(&panel, name)], &panel.columns, 1);
        assert!(change("Link").is_err_and(|why| why.contains("blank")));
        assert!(change("Twice").is_err());
        assert_eq!(
            change("XPMultiplier").unwrap().want,
            None,
            "not set on the first, so it is taken out"
        );
        assert_eq!(change("Gone").unwrap().seen, None);
    }

    #[test]
    fn mod_checks_name_the_difference_and_never_take_an_incomplete_backup_list_for_none() {
        let (_app, _commands, shared) = host(ALL, ["/srv/one", "/srv/two"]);
        lock(&shared).settings.get_mut("two").unwrap()["settings"]["mods"] = json!({"mods": [102, 101], "disabled_mods": []});
        let columns = listed(&lock(&shared));
        let has = |list: &[(Risk, String)], text: &str| list.iter().any(|(_, line)| line.contains(text));
        let found = findings(&columns, 1, None, &ModReviews::new());
        assert!(has(&found, "load order differs") && has(&found, "hasn't said when"));
        assert!(compare_mods(&columns, &ModReviews::new())[0].cells[1].as_ref().unwrap().differs);

        let mut body = json!({"profileId": "two", "listingComplete": false, "hostTimeUtc": "2026-12-19T10:00:00Z", "backups": [
            {"utc": "2026-12-19T09:00:00Z", "map": "Ragnarok_WP", "incomplete": true, "owner": "this_server"},
            {"utc": "2026-12-19T08:00:00Z", "map": "TheIsland_WP", "incomplete": false, "owner": "this_server"},
            {"utc": "2026-12-19T07:00:00Z", "map": "Ragnarok_WP", "incomplete": false, "owner": "different_server"},
            {"utc": "2026-12-17T10:00:00Z", "map": "Ragnarok_WP", "incomplete": false, "owner": "this_server"}]});
        assert!(newest_backup("two", "Ragnarok_WP", &body).is_err());
        body["listingComplete"] = json!(true);
        assert_eq!(newest_backup("two", "Ragnarok_WP", &body).unwrap().unwrap().1, 48);
        assert!(newest_backup("one", "Ragnarok_WP", &body).is_err(), "another server's list");
        assert_eq!(newest_backup("two", "Aberration_WP", &body), Ok(None));
    }

    #[test]
    fn every_view_draws_and_the_checks_ask_only_for_the_server_on_screen() {
        let ctx = egui::Context::default();
        let (mut app, commands, shared) = host(ALL, ["/srv/one", "/srv/two"]);
        opened(&mut app, &ctx, &commands, &shared, [THREE, ONE]);
        let state = panel(&app, &ctx);
        for view in [View::Settings, View::Mods, View::Checks] {
            {
                let mut panel = lock(&state);
                panel.view = view;
                panel.everything = true;
                panel.shown = None;
                panel.picked = panel.rows.first().map(|row| (row.key.clone(), "two".into()));
                panel.picked_mod = Some((101, "two".into()));
            }
            draw(&mut app, &ctx);
            draw(&mut app, &ctx);
        }
        let paths: Vec<String> = sent(&commands).0.into_iter().map(|(_, path)| path).collect();
        assert_eq!(
            paths,
            [
                "/api/host/1/profiles/one/stats/mod-review",
                "/api/host/1/profiles/two/stats/mod-review",
                "/api/host/1/profiles/one/checks",
                "/api/host/1/profiles/one/backups",
            ]
        );
    }

    /// Draws until what this PC keeps for the host has been read or saved.
    fn settle(app: &mut App, ctx: &egui::Context) {
        let (state, began) = (panel(app, ctx), Instant::now());
        loop {
            draw(app, ctx);
            {
                let panel = lock(&state);
                if panel.allowed.is_some() && panel.allowing.is_none() {
                    return;
                }
            }
            assert!(began.elapsed().as_secs() < 20, "the accepted differences never came");
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }

    #[test]
    fn an_accepted_difference_is_kept_for_its_host_only_and_reopens_when_a_value_changes() {
        // Two hosts whose servers have the same ids. Their names keep other tests out of these files.
        let open = |host_id: &str, second: &str| {
            let ctx = egui::Context::default();
            let (mut app, commands, shared) = host(ALL, ["/srv/one", "/srv/two"]);
            lock(&shared).host_id = Some(host_id.into());
            opened(&mut app, &ctx, &commands, &shared, [THREE, second]);
            settle(&mut app, &ctx);
            (app, ctx, commands)
        };
        let (mut app, ctx, commands) = open("accepting-host", ONE);
        let state = panel(&app, &ctx);
        let at = row(&lock(&state), "XPMultiplier");
        app.connected_act(&mut lock(&state), &ctx, Do::Review(at, 1));
        app.connected_act(&mut lock(&state), &ctx, Do::Allow(at, 1, true));
        settle(&mut app, &ctx);
        {
            let panel = lock(&state);
            assert!(panel.accepted.contains(&(at, 1)) && panel.review.is_empty());
            assert!(!panel.shown.as_ref().unwrap()[0].contains(&at), "hidden among the differences");
        }
        app.connected_act(&mut lock(&state), &ctx, Do::ReviewRow(at));
        assert!(lock(&state).review.is_empty(), "a review of every server leaves it alone");
        assert!(sent(&commands).1.is_empty(), "the host is never told");

        let accepted = |host_id: &str, second: &str| {
            let (app, ctx, _commands) = open(host_id, second);
            let state = panel(&app, &ctx);
            let panel = lock(&state);
            let at = row(&panel, "XPMultiplier");
            panel.accepted.contains(&(at, 1))
        };
        assert!(accepted("accepting-host", ONE), "it is there in a new window");
        assert!(!accepted("accepting-host", "[ServerSettings]\nXPMultiplier=2\n"));
        assert!(!accepted("another-host", ONE));

        app.connected_act(&mut lock(&state), &ctx, Do::Allow(at, 1, false));
        settle(&mut app, &ctx);
        assert!(lock(&state).accepted.is_empty());
    }

    #[test]
    fn a_review_is_dropped_once_the_difference_it_was_made_from_is_gone() {
        let ctx = egui::Context::default();
        let (mut app, commands, shared) = host(ALL, ["/srv/one", "/srv/two"]);
        opened(&mut app, &ctx, &commands, &shared, [THREE, ONE]);
        let state = panel(&app, &ctx);
        let at = row(&lock(&state), "XPMultiplier");
        app.connected_act(&mut lock(&state), &ctx, Do::Review(at, 1));
        let mut panel = lock(&state);
        panel.built = None;
        panel.build(&lock(&shared));
        assert_eq!(panel.review.len(), 1, "the same comparison keeps it");
        panel.served.insert("two".into(), served_ini("two", &ini("two", THREE), &[]));
        panel.built = None;
        panel.build(&lock(&shared));
        assert!(panel.review.is_empty());
    }

    #[test]
    fn installed_files_are_compared_and_an_old_mod_review_goes_with_its_list() {
        let ctx = egui::Context::default();
        let (mut app, commands, shared) = host(ALL, ["/srv/one", "/srv/two"]);
        opened(&mut app, &ctx, &commands, &shared, [THREE, ONE]);
        let state = panel(&app, &ctx);
        lock(&state).view = View::Mods;
        draw(&mut app, &ctx);
        for (key, path) in sent(&commands).0 {
            let second = path.contains("/two/");
            let (id, file) = if second { ("two", 11) } else { ("one", 10) };
            let body = json!({"profileId": id, "notes": ["All active mods disappeared."], "installedFiles": {"101": file},
                "emptyModRisk": second, "holdEmptyMods": true});
            answer(&shared, &key, Ok(body));
        }
        draw(&mut app, &ctx);
        {
            let panel = lock(&state);
            let differs = |id: u64| {
                let row = panel.mods.iter().find(|row| row.id == id).unwrap();
                row.cells[1].as_ref().unwrap().differs
            };
            assert!(differs(101));
            assert!(!differs(102), "an unknown file isn't a difference");
            let found = findings(&panel.columns, 1, None, &panel.mod_reviews);
            let has = |risk: Risk, text: &str| found.iter().any(|(r, line)| *r == risk && line.contains(text));
            assert!(has(Risk::Warning, "is file 11 here"));
            assert!(has(Risk::Problem, "All active mods"));
        }
        {
            let mut view = lock(&shared);
            view.settings.get_mut("two").unwrap()["settings"]["mods"] = json!({"mods": [102]});
            view.generation += 1;
        }
        draw(&mut app, &ctx);
        assert!(!lock(&state).mod_reviews.contains_key("two"));
        let paths: Vec<String> = sent(&commands).0.into_iter().map(|(_, path)| path).collect();
        assert_eq!(
            paths,
            ["/api/host/1/profiles/two/stats/mod-review"],
            "only the changed one is asked again"
        );
    }

    /// Opens the mods view and answers each mod review with `body`, told whether it is for the second server.
    fn reviewed(app: &mut App, ctx: &egui::Context, commands: &Receiver<Command>, shared: &Mutex<HostView>, body: impl Fn(bool) -> Value) {
        opened(app, ctx, commands, shared, [THREE, ONE]);
        lock(&panel(app, ctx)).view = View::Mods;
        draw(app, ctx);
        let reads = sent(commands).0;
        assert_eq!(reads.len(), 2);
        for (key, path) in reads {
            let second = path.contains("/two/");
            let mut body = body(second);
            body["profileId"] = json!(if second { "two" } else { "one" });
            body["notes"] = json!([]);
            answer(shared, &key, Ok(body));
        }
        draw(app, ctx);
    }

    #[test]
    fn the_hosts_own_next_mods_decide_event_mods_and_order() {
        let ctx = egui::Context::default();
        let (mut app, commands, shared) = host(ALL, ["/srv/one", "/srv/two"]);
        reviewed(&mut app, &ctx, &commands, &shared, |second| {
            let mods: &[u64] = if second { &[102, 101, 900] } else { &[101, 102] };
            let next: Vec<Value> = mods.iter().map(|id| json!({"id": id, "passive": false, "dev": false})).collect();
            json!({"nextMods": next, "installedFiles": {"101": 10}})
        });
        let state = panel(&app, &ctx);
        {
            let panel = lock(&state);
            let cell = |id: u64| panel.mods.iter().find(|row| row.id == id).unwrap().cells[1].as_ref().unwrap();
            assert_eq!(cell(900).used.map(|(at, _)| at), Some(3), "an event mod only the host knows of");
            assert!(cell(900).differs && cell(101).differs);
            assert_eq!(cell(101).file, FileSeen::File(10));
            let found = findings(&panel.columns, 1, None, &panel.mod_reviews);
            let has = |text: &str| found.iter().any(|(_, line)| line.contains(text));
            assert!(has("load order differs") && has("Mod 900") && !has("didn't send the mods"));
        }
        // The host's list isn't the one worked out here, which is no reason to ask for it again.
        for _ in 0..3 {
            lock(&shared).generation += 1;
            draw(&mut app, &ctx);
        }
        assert!(sent(&commands).0.is_empty());
        assert_eq!(lock(&state).columns[1].mods.len(), 3);

        // Turning events on, or a new day on the host, can change its list when the one worked out here stays the same.
        let asked_again = |app: &mut App| {
            draw(app, &ctx);
            let paths: Vec<String> = sent(&commands).0.into_iter().map(|(_, path)| path).collect();
            assert_eq!(paths, ["/api/host/1/profiles/two/stats/mod-review"]);
        };
        {
            let mut view = lock(&shared);
            view.settings.get_mut("two").unwrap()["settings"]["schedule"] = json!({"schedule_events": true});
            view.generation += 1;
        }
        asked_again(&mut app);
        let noon = NaiveDate::from_ymd_opt(2026, 12, 24).unwrap().and_hms_opt(12, 0, 0).unwrap();
        lock(&shared).schedule.clock = Some((noon, "UTC".into()));
        asked_again(&mut app);
    }

    #[test]
    fn an_empty_next_list_is_an_answer_and_a_missing_one_is_flagged() {
        let ctx = egui::Context::default();
        let (mut app, commands, shared) = host(ALL, ["/srv/one", "/srv/two"]);
        reviewed(&mut app, &ctx, &commands, &shared, |second| {
            let mut body = json!({"installedFiles": {"101": 10}});
            if second {
                body["nextMods"] = json!([]);
            }
            body
        });
        let state = panel(&app, &ctx);
        let panel = lock(&state);
        let flagged = |at: usize| {
            let found = findings(&panel.columns, at, None, &panel.mod_reviews);
            found.iter().any(|(_, line)| line.contains("didn't send the mods"))
        };
        assert!(panel.columns[1].mods.is_empty() && !flagged(1));
        assert_eq!(panel.columns[1].replaced, [101, 102]);
        assert!(panel.columns[0].mods.len() == 2 && flagged(0));
        assert_eq!(
            installed(&panel.mod_reviews, "one", 101),
            FileSeen::File(10),
            "the file IDs are kept"
        );

        let broken = json!({"profileId": "one", "notes": [], "nextMods": [{"id": "x"}], "installedFiles": {"101": 10}});
        let broken = served_review("one", &broken).unwrap();
        assert!(
            broken.next.is_none() && broken.files[&101] == 10,
            "a list that can't be read isn't an empty one"
        );
    }
}
