//! Every game setting, grouped and searchable, plus the raw files for experts.
mod document;
mod legacy;
mod merge;
mod workbench;
use super::dialogs::{finished_pick, start_pick, Dialog};
use super::theme::*;
use super::App;
use crate::catalog::{self, Kind, Play, Setting, GROUPS, PRESETS};
use crate::config::Server;
use crate::engine::{IniOutcome, IniStatus, State};
use crate::ini;
use crate::launch;
#[cfg(test)]
use crate::settings_file::prune_outside_copies;
use crate::settings_file::{keep_outside_copy, read_files, slot, write_like_original, Read, Revisions, Stamps, COPIES_KEPT, FILES};
use eframe::egui::containers::menu::MenuButton;
use eframe::egui::text::{CCursor, CCursorRange};
use eframe::egui::{self, RichText, Ui};
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
#[cfg(test)]
use std::time::SystemTime;
use std::time::{Duration, Instant};

const RAW_EDITS_WARNING: &str = "You have unsaved edits on the Raw files tab. Save or discard them to change settings here.";

type TypedRows = Vec<(&'static Setting, String)>;

struct ChosenIni {
    file: &'static str,
    text: String,
    review: IniReview,
}

impl ChosenIni {
    fn read(path: &std::path::Path, server: &Server) -> Result<Self, String> {
        let name = path.file_name().and_then(|n| n.to_str()).unwrap_or_default();
        let file = FILES
            .iter()
            .copied()
            .find(|f| f.eq_ignore_ascii_case(name))
            .ok_or("Choose a file named Game.ini or GameUserSettings.ini")?;
        let text = crate::import::optional_bytes(path, crate::import::MAX_INI)
            .and_then(|bytes| bytes.ok_or_else(|| std::io::Error::other("the selected file is missing")))
            .and_then(|bytes| ini::decode_ansi(&bytes))
            .map_err(|e| format!("Could not read that file: {e}"))?;
        let review = IniReview::inspect(file, &text, server)?;
        Ok(Self { file, text, review })
    }
}

/// Prepared once from the selected bytes. No credentials or URL tokens belong in the preview.
#[derive(Default, PartialEq)]
pub struct IniReview {
    pub lines: usize,
    pub fields: Vec<(&'static str, String, String)>,
    pub opens: bool,
    pub enables_rcon: bool,
}

impl IniReview {
    pub(super) fn approved(&self, approvals: [bool; 2]) -> bool {
        (!self.opens || approvals[0]) && (!self.enables_rcon || approvals[1])
    }

    pub(super) fn inspect(file: &str, text: &str, server: &Server) -> Result<Self, String> {
        let mut review = Self::default();
        let mut section = "";
        let mut source = HashMap::new();
        let mut fields = Vec::new();
        if file == "GameUserSettings.ini" {
            launch::not_held(server).map_err(|e| e.to_string())?;
            // Local URLs are shown as managed, without a host, port or access token.
            fields = launch::ini_values(server, 0, 0);
            let args = launch::arguments(server);
            let effective = launch::effective_line(&args, server);
            for (_, key, value) in &mut fields {
                match *key {
                    "RCONEnabled" => *value = if effective.rcon_enabled { "True" } else { "False" }.into(),
                    "RCONPort" => *value = effective.rcon_port.to_string(),
                    _ => {}
                }
            }
            fields.push(("SessionSettings", "Port", effective.port.to_string()));
            let limit = launch::split_args(&args)
                .into_iter()
                .rev()
                .find_map(|arg| {
                    let (key, value) = arg.split_once('=')?;
                    key.eq_ignore_ascii_case("-WinLiveMaxPlayers")
                        .then(|| value.trim_matches('"').to_owned())
                })
                .unwrap_or_else(|| server.max_players.to_string());
            fields.push(("/Script/Engine.GameSession", "MaxPlayers", limit));
        }
        // Permit custom sections, repeated keys and explicit empty values. Never accept a
        // half-written line, a binary file or a comments-only download as a reset.
        for (number, raw) in text.lines().enumerate() {
            let invalid = || {
                format!(
                    "Check line {} of {file}. Expected a section or a complete key=value setting.",
                    number + 1
                )
            };
            if raw.contains(['\0', '\r', '\u{fffd}']) {
                return Err(invalid());
            }
            let line = raw.trim();
            if line.is_empty() || line.starts_with([';', '#']) || line.starts_with("//") {
                continue;
            }
            if let Some(header) = line.strip_prefix('[') {
                let (name, rest) = header.split_once(']').ok_or_else(invalid)?;
                section = name;
                if section.trim().is_empty() || section.trim() != section || !rest.trim().is_empty() {
                    return Err(invalid());
                }
                continue;
            }
            let (key, value) = line.split_once('=').ok_or_else(invalid)?;
            let (key, value) = (key.trim(), value.trim());
            if section.is_empty() || key.is_empty() || (value.starts_with('(') && value.contains('=') && !value.contains(')')) {
                return Err(invalid());
            }
            review.lines += 1;
            if let Some((_, name, _)) = fields
                .iter()
                .find(|(s, k, _)| k.eq_ignore_ascii_case(key) && s.eq_ignore_ascii_case(section))
            {
                source.insert(*name, value);
            }
        }
        if review.lines == 0 {
            return Err(format!(
                "{file} has no settings. Choose a complete file with a [section] and at least one key=value line."
            ));
        }
        for (_, key, value) in fields {
            let before = source.get(key).copied();
            if key == "ServerPassword" {
                review.opens = before.is_some_and(|v| !v.is_empty()) && value.is_empty();
            }
            if key == "RCONEnabled" {
                review.enables_rcon =
                    value == "True" && !before.is_some_and(|v| matches!(v.to_ascii_lowercase().as_str(), "true" | "on" | "yes" | "1"));
            }
            let display = |v: &str| -> String {
                if v.is_empty() {
                    "Empty".into()
                } else if key.ends_with("Password") || key.to_ascii_lowercase().ends_with("url") || key == "Message" {
                    "Set".into()
                } else {
                    v.chars().take(60).collect()
                }
            };
            let label = match key {
                "ServerPassword" => "Join password",
                "ServerAdminPassword" => "Admin password",
                "RCONEnabled" => "RCON enabled",
                "RCONPort" => "RCON port",
                "SessionName" => "Session name",
                "Message" => "Welcome message",
                "Duration" => "Message duration",
                "Port" => "Game port",
                "MaxPlayers" => "Player limit",
                _ => key,
            };
            review
                .fields
                .push((label, before.map_or_else(|| "Missing".into(), display), display(&value)));
        }
        Ok(review)
    }
}

/// What the page needs to recognize its edit when the host reports back.
struct Staged {
    generation: u64,
    rows: TypedRows,
    whole_file_edit: bool,
}

/// A result a worker leaves for the page to pick up on a later frame.
type Shared<T> = Arc<Mutex<Option<T>>>;

/// The turn bot uploads and tool edits take on the settings files, held while the page writes them or changes what
/// waits for them, so neither lands between a tool's write and its queue change, nor a tool's undo over a save. They
/// hold it only for that write and queue change, so the window waits for it.
pub(super) fn files_turn(engine: &crate::engine::Engine) -> std::sync::MutexGuard<'_, ()> {
    engine.files_turn()
}

/// Completed background resets. A successful reset also supersedes this server's unsaved offers.
#[derive(Clone, Default)]
struct Refresh(Arc<Mutex<HashMap<String, bool>>>);

impl Refresh {
    fn mark(&self, endpoint: &str, replaced: bool) {
        let mut marked = crate::engine::lock(&self.0);
        *marked.entry(endpoint.to_string()).or_default() |= replaced;
    }

    fn take(&self, endpoint: &str) -> Option<bool> {
        crate::engine::lock(&self.0).remove(endpoint)
    }
}

type RowValues = HashMap<(&'static str, &'static str), String>;

struct WaitingCache {
    server: std::sync::Weak<Server>,
    stamp: u64,
    /// Only catalog values are kept. A pending file can contain both passwords.
    values: [Option<RowValues>; 2],
}

fn waiting_values(file: &str, text: &str) -> RowValues {
    let mut sections = HashMap::new();
    let mut values = HashMap::new();
    for row in catalog::all().iter().filter(|row| row.file == file) {
        let pairs = sections.entry(row.section).or_insert_with(|| {
            document::fields(text, row.section)
                .map(|(key, value)| (key.to_ascii_lowercase(), value))
                .collect::<HashMap<_, _>>()
        });
        if let Some(value) = pairs.remove(&row.key.to_ascii_lowercase()) {
            values.insert((row.section, row.key), document::field_value(value));
        }
    }
    values
}

type StoredValues = HashMap<(&'static str, &'static str, &'static str), Option<String>>;
struct CopyServer {
    index: usize,
    name: String,
    stopped: bool,
    configured: bool,
}

impl CopyServer {
    fn can_receive(&self) -> bool {
        self.stopped && self.configured
    }
}

/// The launch option a setting does nothing without, and what is said while that is off and on.
fn needed_flag(key: &str) -> Option<(&'static str, [&'static str; 2])> {
    use super::launch_options::{DESTROY_STRUCTURES, IDLE_KICK};
    match key {
        "KickIdlePlayersPeriod" => Some((
            IDLE_KICK,
            ["This time does nothing while Kick idle players is off.", "Kick idle players is on."],
        )),
        "AutoDestroyOldStructuresMultiplier" => Some((
            DESTROY_STRUCTURES,
            [
                "The multiplier does nothing while Destroy abandoned structures is off.",
                "Destroy abandoned structures is on.",
            ],
        )),
        _ => None,
    }
}

struct PickCache {
    file: usize,
    stamp: u64,
    entries: Vec<(ini::Entry, (String, String))>,
    filter: Option<String>,
    groups: Vec<(String, Vec<usize>)>,
}
impl PickCache {
    fn filter(&mut self, words: String) {
        if self.filter.as_ref() == Some(&words) {
            return;
        }
        let mut sections = HashMap::new();
        self.groups.clear();
        for (index, (entry, (_, key))) in self.entries.iter().enumerate() {
            if !words.is_empty() && !key.contains(&words) && !super::log_viewer::contains_ignore_case(&entry.section, &words) {
                continue;
            }
            let group = *sections.entry(entry.section.to_ascii_lowercase()).or_insert_with(|| {
                self.groups.push((entry.section.clone(), Vec::new()));
                self.groups.len() - 1
            });
            self.groups[group].1.push(index);
        }
        self.filter = Some(words);
    }
}

#[derive(Default)]
pub struct SettingsState {
    pub(super) loaded_for: Option<usize>,
    pub(super) loaded_endpoint: Option<String>,
    text: HashMap<&'static str, String>,
    /// Goes up each time `text` changes (see `text_stamp`).
    text_generation: u64,
    stamps: Stamps,
    revisions: Revisions,
    conflict_reload: bool,
    /// When the files were last looked at. Windows is asked once a second, not every frame.
    stamps_checked: Option<Instant>,
    /// The server whose files are being read in the background, and what the read finds.
    reading: Option<(String, Shared<Read>)>,
    chosen_ini: Option<(String, Shared<Result<ChosenIni, String>>)>,
    /// A look at the files' times that hasn't come back yet.
    checking: Option<Shared<Stamps>>,
    /// Where those looks are made.
    looks: crate::background::Background,
    staged: [Option<Staged>; 2],
    /// Servers whose files the app itself has replaced, so they're read again without calling it an outside change.
    /// By `Server::endpoint`, so one server's job can't make another's page throw away its edits.
    refresh: Refresh,
    /// Which files changed on screen since they were last staged with the host.
    changed: [bool; 2],
    pub(super) group: usize,
    pub(super) filter: String,
    only_changed: bool,
    /// For each setting in the catalog, whether it differs from its default, kept while the files' text stays the same.
    changed_cache: Option<(u64, Vec<bool>)>,
    /// What each drawn setting holds in its file, by file, section and key, kept while the files' text
    /// stays the same, as finding one value reads the whole file.
    stored_cache: (u64, StoredValues),
    /// What waits for the next start, as the rows tell it.
    waiting_cache: Option<WaitingCache>,
    /// Which catalog settings the search words match, kept while the words stay the same.
    search_cache: Option<(String, Vec<bool>)>,
    work: workbench::Workspace,
    encodings: [&'static str; 2],
    raw_file: usize,
    raw_text: String,
    raw_dirty: bool,
    /// The file on the Raw files tab was changed outside the app while its text was unsaved, so discarding reads it again.
    raw_outside: bool,
    find: String,
    match_case: bool,
    whole_word: bool,
    /// Character offsets are shared by the count and Next until the query or file changes.
    matches: Option<Vec<usize>>,
    match_index: usize,
    found: Option<(usize, usize)>,
    /// Puts the cursor back in the find box, so Enter can't replace the selected match.
    refocus_find: bool,
    /// What's being typed in a box, until it's a valid value worth saving.
    drafts: HashMap<&'static str, String>,
    /// What each changed row was set to, by file, until a write has put it there.
    typed: [TypedRows; 2],
    /// What was typed and couldn't be saved, as something outside the app had changed the file, by the server's id.
    /// Kept until it is put back or dismissed.
    left_out: HashMap<String, TypedRows>,
    /// Why a file couldn't be read. Saving stays off, so the real file isn't overwritten.
    read_error: Option<String>,
    /// Copy chosen settings: which file, the search box, what is ticked and which servers get it.
    pick_file: usize,
    pick_filter: String,
    /// Selection belongs to a server even while a fresh read has cleared loaded_endpoint.
    pick_endpoint: Option<String>,
    picked: HashSet<(String, String)>,
    pick_targets: HashSet<usize>,
    /// The file's settings and pre-lowercased keys, kept while the files' text stays the same.
    pick_cache: Option<PickCache>,
    /// The Game data tab's rows.
    pub(super) editors: super::game_editors::EditorState,
    /// The PvE or PvP filter on the Settings list.
    play: Option<Play>,
    /// The page greys its rows itself, for unsaved Raw files text or a file that couldn't be read, rather than the lock doing it.
    greyed_by_page: bool,
    /// The connected host doesn't take changes to these files from here.
    host_keeps: bool,
    /// True while drawing a server without an install folder, so disabled tooltips explain why instead of blaming the lock.
    needs_folder: bool,
    /// Snapshot behind the displayed files. A reply arriving during an edit must not move its base revision.
    host_files: Arc<[super::client::HostIni]>,
    /// The Add a setting form: which file, and what has been typed.
    add_file: usize,
    add_section: String,
    add_key: String,
    add_value: String,
    /// Count duplicate keys only after the file, section or key changes.
    add_existing: Option<(u64, &'static str, String, String, usize)>,
    /// The section box is filled in once, so clearing it stays cleared.
    add_started: bool,
}

/// Every place the term starts, in characters. One pass, as a settings file can be large.
fn match_starts(text: &str, term: &str, match_case: bool, whole_word: bool) -> Vec<usize> {
    if term.is_empty() || term.len() > text.len() {
        return Vec::new();
    }
    let fold = |s: &str| if match_case { None } else { Some(s.to_ascii_lowercase()) };
    let hay = fold(text);
    let needle = fold(term);
    let word = |c: char| c.is_alphanumeric() || c == '_';
    let mut offset = 0;
    let mut character = 0;
    hay.as_deref()
        .unwrap_or(text)
        .match_indices(needle.as_deref().unwrap_or(term))
        .filter_map(|(at, _)| {
            if whole_word && (text[..at].chars().next_back().is_some_and(word) || text[at + term.len()..].chars().next().is_some_and(word))
            {
                return None;
            }
            character += text[offset..at].chars().count();
            offset = at;
            Some(character)
        })
        .take(workbench::MATCH_LIMIT + 1)
        .collect()
}

#[derive(Default)]
pub(super) struct PresetReview {
    revision: u64,
    endpoint: Option<String>,
    rows: Vec<(&'static Setting, String, &'static str, bool)>,
}

impl PresetReview {
    pub(super) fn empty(&self) -> bool {
        !self.rows.iter().any(|row| row.3)
    }

    pub(super) fn show(&mut self, ui: &mut Ui) {
        if self.rows.is_empty() {
            ui.label("This server already uses these rates.");
            return;
        }
        ui.label("Choose the rates to replace. Other settings stay as they are.");
        for (setting, before, after, selected) in &mut self.rows {
            let label = format!("{} from {} to {}", catalog::pretty(setting.key), before, after);
            tick(ui, selected, label).on_hover_ui(|ui| setting_tip(ui, setting));
        }
        if self.empty() {
            ui.colored_label(WARN, "Select at least one rate.");
        }
    }
}

pub(super) fn preset_name(which: usize) -> &'static str {
    PRESETS.get(which).map_or("", |preset| preset.0)
}

pub(super) fn preset_help(which: usize) -> &'static str {
    PRESETS.get(which).map_or("", |preset| preset.1)
}

// Do disk reads, decryption and any three-way merge on the reader thread.
// Never associate a stale whole-file draft with the revision seen after shutdown.
fn read_editor_files(server: &Server) -> Read {
    let mut read = read_files(server);
    if read.error.is_none() {
        for (file, text) in &mut read.texts {
            match crate::ini_guard::prepare(server, file) {
                Ok(Some(prepared)) if prepared.revision == read.revisions[slot(file)] => {
                    let kind = crate::config::WaitingIni::parse(file).expect("editor INI");
                    *text = launch::waiting_entries(prepared.text, kind, &server.pending_ini);
                }
                Ok(Some(_)) => read.error = Some(format!("{file} changed while opening it. Reload settings.")),
                Err(error) => read.error = Some(format!("{file}: {error}")),
                Ok(None) if server.pending_files.iter().any(|item| item[0] == *file) => {
                    if let Some(waiting) = launch::queued_over(server, file, text) {
                        *text = waiting;
                    }
                }
                Ok(None) => {}
            }
        }
    }
    read
}

impl SettingsState {
    fn reset_find(&mut self) {
        self.matches = None;
        self.match_index = 0;
        self.found = None;
    }

    fn find_match(&mut self, previous: bool) {
        let starts = self
            .matches
            .get_or_insert_with(|| match_starts(&self.raw_text, &self.find, self.match_case, self.whole_word));
        if starts.is_empty() {
            self.match_index = 0;
            self.found = None;
            return;
        }
        self.match_index = if previous {
            if self.match_index <= 1 {
                starts.len()
            } else {
                self.match_index - 1
            }
        } else if self.match_index >= starts.len() {
            1
        } else {
            self.match_index + 1
        };
        self.found = starts.get(self.match_index - 1).map(|&at| (at, at + self.find.chars().count()));
    }

    fn forget_offers(&mut self, endpoint: &str, covers: impl Fn(&Setting) -> bool) {
        if let Some(rows) = self.left_out.get_mut(endpoint) {
            rows.retain(|(setting, _)| !covers(setting));
            if rows.is_empty() {
                self.left_out.remove(endpoint);
            }
        }
    }

    pub(super) fn has_offers(&self, endpoint: &str) -> bool {
        self.left_out.contains_key(endpoint)
    }

    pub fn reload(&mut self) {
        self.loaded_for = None;
        self.loaded_endpoint = None;
        self.host_files = Default::default();
        self.staged = Default::default();
        self.waiting_cache = None;
        self.drafts.clear();
        // Anything still on its way was read before whatever made this necessary.
        self.reading = None;
        self.checking = None;
    }

    pub(super) fn focus_compared_setting(&mut self, key: &str) {
        self.play = None;
        self.only_changed = false;
        self.filter = key.to_owned();
    }

    pub(super) fn comparison_draft(&self, endpoint: &str, file: &str) -> Option<&str> {
        if self.loaded_endpoint.as_deref() != Some(endpoint) {
            return None;
        }
        let at = slot(file);
        if at == self.raw_file && self.raw_dirty {
            return Some(&self.raw_text);
        }
        if at != self.raw_file {
            if let Some(other) = &self.work.other {
                return Some(&other.text);
            }
        }
        if self.changed[at] {
            return self.text.get(file).map(String::as_str);
        }
        None
    }

    pub fn raw_unsaved(&self) -> bool {
        self.raw_dirty || self.work.other.is_some()
    }

    #[cfg(test)]
    pub(super) fn draft_for_test(&mut self) {
        self.raw_dirty = true;
    }

    /// True while edits on screen haven't reached the files, such as after a write failed.
    pub fn unsaved(&self) -> bool {
        self.changed.contains(&true) || self.staged.iter().any(Option::is_some)
    }

    pub fn discard_raw(&mut self) {
        self.work.other = None;
        self.work.drop_undo(1 - self.raw_file);
        self.work.joined = [false; 2];
        self.discard_current();
    }

    fn discard_current(&mut self) {
        self.work.joined[self.raw_file] = false;
        self.work.status[self.raw_file] = None;
        self.text_changed();
        self.work.invalidate();
        self.work.drop_undo(self.raw_file);
        self.raw_dirty = false;
        self.reset_find();
        if let Some(text) = self.text.get(FILES[self.raw_file]) {
            self.raw_text.clone_from(text);
        }
    }

    /// The Discard edits button. When the file changed outside the app or a save failed, `text` holds the typed
    /// text a refused save put there, so the file itself is read again.
    fn discard_raw_edits(&mut self) {
        let at = self.raw_file;
        let reload = std::mem::take(&mut self.raw_outside) || self.staged[at].is_some() || self.changed[at];
        self.discard_current();
        if reload {
            self.changed[at] = false;
            self.reload();
        }
    }

    /// True while the Raw files or Game data tab has edits, which are only saved by hand.
    pub fn drafts_unsaved(&self) -> bool {
        self.raw_unsaved() || self.editors.dirty()
    }

    pub fn discard_drafts(&mut self) {
        self.discard_raw();
        self.editors.discard();
    }

    /// A server was removed and the ones after it moved up an index. What the page holds for that server goes,
    /// and what it holds for another moves with it.
    pub fn server_removed(&mut self, index: usize, endpoint: &str) {
        self.left_out.remove(endpoint);
        if self.pick_endpoint.as_deref() == Some(endpoint) {
            self.pick_endpoint = None;
            self.picked.clear();
        }
        self.waiting_cache = None;
        match self.loaded_for {
            Some(at) if at == index => {
                self.changed = [false; 2];
                self.discard_drafts();
                self.reload();
            }
            Some(at) if at > index => self.loaded_for = Some(at - 1),
            _ => {}
        }
        // These go by index too.
        self.reading = None;
        self.pick_targets.clear();
    }

    /// Reads the files off this thread, as the drive can be slow. True once they're in.
    fn read_now(&mut self, server: &Server, index: usize, ctx: &egui::Context) -> bool {
        // A blank folder would resolve to a relative path in the app's working directory.
        // Show defaults without reading another installation or starting a worker.
        if server.folder.trim().is_empty() {
            self.reading = None;
            self.checking = None;
            let empty = Read {
                encodings: ["UTF-8"; 2],
                texts: FILES.into_iter().map(|file| (file, String::new())).collect(),
                error: None,
                stamps: Default::default(),
                revisions: Default::default(),
            };
            self.apply(empty, index, &server.endpoint);
            return true;
        }
        let ready = match &self.reading {
            Some((endpoint, slot)) if *endpoint == server.endpoint => Some(crate::engine::lock(slot).take()),
            _ => None,
        };
        match ready {
            Some(Some(read)) => {
                self.reading = None;
                self.apply(read, index, &server.endpoint);
                true
            }
            Some(None) => false,
            None => {
                let slot: Shared<Read> = Arc::default();
                self.reading = Some((server.endpoint.clone(), slot.clone()));
                let (server, done, ctx) = (server.clone(), slot, ctx.clone());
                std::thread::spawn(move || {
                    let read = read_editor_files(&server);
                    *crate::engine::lock(&done) = Some(read);
                    ctx.request_repaint();
                });
                false
            }
        }
    }

    /// When the files last changed, once a look at them has come back. Windows is asked off this thread.
    fn poll_stamps(&mut self, server: &Server, ctx: &egui::Context) -> Option<Stamps> {
        if server.folder.trim().is_empty() {
            return None;
        }
        if let Some(slot) = &self.checking {
            let found = crate::engine::lock(slot).take();
            if found.is_some() {
                self.checking = None;
            }
            return found;
        }
        if self.stamps_checked.is_none_or(|at| at.elapsed() >= Duration::from_secs(1)) {
            self.stamps_checked = Some(Instant::now());
            let slot: Shared<Stamps> = Arc::default();
            let (server, done, ctx) = (server.clone(), slot.clone(), ctx.clone());
            self.looks.run(move |free| {
                let stamps = launch::ini_stamps(&server);
                drop(free);
                *crate::engine::lock(&done) = Some(stamps);
                ctx.request_repaint();
            });
            self.checking = Some(slot);
        }
        None
    }

    fn apply(&mut self, read: Read, index: usize, endpoint: &str) {
        // The same key can have a very different value on another server.
        if self.pick_endpoint.as_deref() != Some(endpoint) {
            self.pick_endpoint = Some(endpoint.to_owned());
            self.picked.clear();
            self.pick_targets.clear();
        }
        self.staged = Default::default();
        self.typed = Default::default();
        self.read_error = read.error;
        self.drafts.clear();
        self.encodings = read.encodings;
        self.work.reset_session(endpoint);
        self.text.extend(read.texts);
        self.text_changed();
        self.stamps = read.stamps;
        self.revisions = read.revisions;
        self.conflict_reload = false;
        self.stamps_checked = Some(Instant::now());
        self.loaded_for = Some(index);
        self.loaded_endpoint = Some(endpoint.to_owned());
        self.raw_text = self.text[FILES[self.raw_file]].clone();
        self.raw_dirty = false;
        self.raw_outside = false;
        self.reset_find();
    }

    /// On a host's screens: both files as this window shows them, the host's text or this window's draft of
    /// it. Nothing waits to be written here; the drafts are the host's to take.
    fn show_host_files(&mut self, index: usize, endpoint: &str, texts: impl IntoIterator<Item = (&'static str, String)>) {
        self.work.reset_session(endpoint);
        self.encodings = ["Host text"; 2];
        self.staged = Default::default();
        self.typed = Default::default();
        self.changed = [false; 2];
        self.read_error = None;
        self.drafts.clear();
        self.text.clear();
        self.text.extend(texts);
        self.text_changed();
        self.stored_cache.1.clear();
        self.loaded_for = Some(index);
        self.loaded_endpoint = Some(endpoint.to_owned());
        self.raw_text = self.text.get(FILES[self.raw_file]).cloned().unwrap_or_default();
        self.raw_dirty = false;
        self.raw_outside = false;
        self.reset_find();
    }

    pub(super) fn game_ini(&self) -> &str {
        self.text.get("Game.ini").map_or("", String::as_str)
    }

    pub(super) fn game_user_settings_ini(&self) -> &str {
        self.text.get("GameUserSettings.ini").map_or("", String::as_str)
    }

    /// Puts a whole new text in for a file, keeping the Raw files tab in step so saving there can't undo it.
    pub(super) fn replace_file(&mut self, file: &'static str, text: String) {
        self.work.invalidate();
        // A tab with no draft of its own shows this text. A save comes here with a draft, and keeps its undo.
        if !self.dirty_file(slot(file)) {
            self.work.drop_undo(slot(file));
        }
        if !self.raw_dirty && FILES[self.raw_file] == file {
            self.reset_find();
            self.raw_text.clone_from(&text);
        }
        self.record_file_edit(file, text);
    }

    // The raw editor has already scheduled its own reindex. Keep that work and its focus.
    fn record_file_edit(&mut self, file: &'static str, text: String) {
        self.text.insert(file, text);
        self.text_changed();
        self.stored_cache.1.clear();
        self.drafts.clear();
        self.changed[slot(file)] = true;
    }

    #[cfg(test)]
    fn value(&self, setting: &Setting) -> String {
        document::stored_value(self.source(setting.file), setting).unwrap_or_else(|| setting.default.to_string())
    }

    /// Index each known section once per revision instead of walking the file for every row.
    fn differing(&mut self) -> &[bool] {
        let stamp = self.text_stamp();
        if self.changed_cache.as_ref().is_none_or(|(known, _)| *known != stamp) {
            self.check_stored();
            let flags = catalog::all()
                .iter()
                .map(|s| {
                    self.stored_cache
                        .1
                        .get(&(s.file, s.section, s.key))
                        .and_then(Option::as_deref)
                        .is_some_and(|v| !same_as_default(s, v))
                })
                .collect();
            self.changed_cache = Some((stamp, flags));
        }
        self.changed_cache.as_ref().map_or(&[], |(_, flags)| flags)
    }

    /// Stands for the text of both files, so caches built from them know when to start again. Counted, not hashed:
    /// hashing both files on every frame cost more the bigger they were. Everything that changes `text` is in this
    /// file and calls `text_changed`.
    fn text_stamp(&self) -> u64 {
        self.text_generation
    }

    fn text_changed(&mut self) {
        self.text_generation += 1;
    }

    /// Lets go of the remembered values once the text of a file has changed. Called before the rows are drawn.
    fn check_stored(&mut self) {
        let stamp = self.text_stamp();
        if self.stored_cache.0 != stamp || self.stored_cache.1.len() != catalog::all().len() {
            let values = FILES.map(|file| waiting_values(file, self.source(file)));
            let cache = catalog::all()
                .iter()
                .map(|row| {
                    let value = values[slot(row.file)].get(&(row.section, row.key)).cloned();
                    ((row.file, row.section, row.key), value)
                })
                .collect();
            self.stored_cache = (stamp, cache);
        }
    }

    /// The value a setting has in its file, if it's there. Each one is read once and remembered, so a page
    /// of settings doesn't read the whole file again for every row on every frame.
    fn stored(&mut self, setting: &'static Setting) -> Option<String> {
        let key = (setting.file, setting.section, setting.key);
        if let Some(value) = self.stored_cache.1.get(&key) {
            return value.clone();
        }
        let value = document::stored_value(self.source(setting.file), setting);
        self.stored_cache.1.insert(key, value.clone());
        value
    }

    fn set(&mut self, setting: &'static Setting, value: &str) {
        self.work.invalidate();
        if !self.dirty_file(slot(setting.file)) {
            self.work.drop_undo(slot(setting.file));
        }
        remember_typed(&mut self.typed[slot(setting.file)], setting, value.to_string());
        if let Some(text) = self.text.get_mut(setting.file) {
            *text = document::set_scalar(text, setting, value);
            self.text_generation += 1;
            self.stored_cache.1.clear();
            self.changed[slot(setting.file)] = true;
            // Keeps the Raw files tab in step, so saving there can't undo this change.
            if !self.raw_dirty && FILES[self.raw_file] == setting.file {
                self.raw_text.clone_from(text);
                self.reset_find();
            }
        }
    }
}

/// Whether a host sent `value` without what it holds, such as a password.
fn left_out(value: &str) -> bool {
    value.contains("[hidden]")
}

/// Adds a value typed for a setting, in place of an earlier one.
fn remember_typed(typed: &mut Vec<(&'static Setting, String)>, setting: &'static Setting, value: String) {
    typed.retain(|(known, _)| !std::ptr::eq(*known, setting));
    typed.push((setting, value));
}

/// The section a person typed, without the square brackets they may have included.
fn tidy_section(text: &str) -> String {
    text.trim().trim_start_matches('[').trim_end_matches(']').trim().to_string()
}

/// Where most added settings of this file belong.
fn usual_section(file: &str) -> &'static str {
    if file == "Game.ini" {
        "/script/shootergame.shootergamemode"
    } else {
        "ServerSettings"
    }
}

/// How the game reads a switch: True or Yes in any case, or a whole number that isn't zero. Unreal's own
/// bool reading (`TCString::ToBool`, https://docs.unrealengine.com/4.26/API/Runtime/Core/Misc/TCString/index.html)
/// lists those and not "On", so "On" counts as off here too.
fn is_true(value: &str) -> bool {
    let value = value.trim();
    let digits: String = value
        .strip_prefix(['-', '+'])
        .unwrap_or(value)
        .chars()
        .take_while(char::is_ascii_digit)
        .collect();
    value.eq_ignore_ascii_case("true") || value.eq_ignore_ascii_case("yes") || digits.parse::<u64>().is_ok_and(|n| n != 0)
}

/// What a switch's text means when it is True, Yes, False, No or a number; any other word is not known.
fn known_switch(value: &str) -> Option<bool> {
    let value = value.trim();
    let word = |w: &str| value.eq_ignore_ascii_case(w);
    if word("true") || word("yes") {
        Some(true)
    } else if word("false") || word("no") {
        Some(false)
    } else {
        value.parse::<f64>().ok().map(|_| is_true(value))
    }
}

/// Whether a line in the file holds the game's own value. It never does when that value isn't known.
fn same_as_default(setting: &Setting, value: &str) -> bool {
    !setting.unknown_default() && same_meaning(setting, value, setting.default)
}

/// Whether two values of a setting are one. Switches go by what the game reads, so `1` and `True` are one, but a
/// word it doesn't list (`On`, `x`) is compared as the text it is, never taken for False.
fn same_meaning(setting: &Setting, a: &str, b: &str) -> bool {
    match (setting.kind == Kind::Bool, known_switch(a), known_switch(b)) {
        (true, Some(a), Some(b)) => a == b,
        _ => same_value(a, b) || matches!((a.parse(), b.parse()), (Ok(a), Ok(b)) if setting.same_number(a, b)),
    }
}

/// True when two values mean the same, so `1` and `1.0` or `True` and `true` count as unchanged.
fn same_value(a: &str, b: &str) -> bool {
    match (a.parse::<f64>(), b.parse::<f64>()) {
        (Ok(x), Ok(y)) => (x - y).abs() < 1e-9,
        _ => a.eq_ignore_ascii_case(b),
    }
}

/// Whether `text` is a value a number row of this kind can hold. A float row is a multiplier or a length of
/// time, so a negative one is refused, as the game takes it unpredictably.
fn number_fits(kind: Kind, text: &str) -> bool {
    match kind {
        Kind::Float => text.trim().parse::<f64>().is_ok_and(|v| v.is_finite() && v >= 0.0),
        Kind::Int => text.trim().parse::<i64>().is_ok(),
        _ => true,
    }
}

/// Whether the list shows one whole group, as when nothing is searched or filtered. The PvE and PvP filters
/// count, as they hide the group chips and list matching settings from every group.
fn shows_one_group(filter: &str, only_changed: bool, play: Option<Play>) -> bool {
    filter.trim().is_empty() && !only_changed && play.is_none()
}

/// Enough for the search box, the switch and both buttons on one line.
const ONE_ROW_WIDTH: f32 = 600.0;
pub(super) const SETTING_ROW: f32 = 40.0;
/// Shown for a setting with no line in the file, so the game decides.
const GAME_DEFAULT: &str = "Game default";
/// The same where no source gives the game's own value.
const UNKNOWN_DEFAULT: &str = "Game default unknown";
/// Width and height of the button in front of a setting's name.
const ABOUT_BUTTON: f32 = 26.0;
const NOT_IN_FILE: &str = "That setting isn't in the file";
const NOTHING_TO_RESET: &str = "Everything on this page already uses the game default";
pub(super) use workbench::plugin_source;

// All text here comes from the built-in catalogue, never from the open file.
fn setting_summary(ui: &mut Ui, setting: &Setting) {
    let inline = ui.available_width() > 430. && setting.help.values.is_some_and(|v| v.len() <= 38);
    ui.label(setting.help.description);
    ui.horizontal_wrapped(|ui| {
        ui.strong(setting.input_label());
        ui.colored_label(MUTED, setting.default_label());
        if let Some(values) = setting.help.values.filter(|_| inline) {
            ui.label(values);
        }
    });
    if let Some(values) = setting.help.values.filter(|_| !inline) {
        ui.label(values);
    }
}

fn provenance_fields(ui: &mut Ui, provenance: &catalog::Provenance, interactive: bool) {
    ui.colored_label(MUTED, format!("Source   {}", provenance.source_label()));
    ui.colored_label(MUTED, format!("Tested build   {}", provenance.build_label()));
    ui.colored_label(MUTED, format!("Evidence date   {}", provenance.evidence_date_label()));
    ui.label(provenance.default_policy());
    if let Some(note) = provenance.note {
        ui.colored_label(MUTED, note);
    }
    if interactive {
        if let Some(url) = provenance.reference {
            ui.hyperlink_to("Open setting reference", url);
        }
    }
}

fn setting_reference(ui: &mut Ui, setting: &Setting, interactive: bool) {
    ui.monospace(setting.key);
    ui.colored_label(MUTED, format!("{}   [{}]", setting.file, setting.section));
    provenance_fields(ui, &setting.provenance(), interactive);
}

fn unknown_setting_reference(ui: &mut Ui, file: &str, section: &str, key: &str) {
    if !key.is_empty() {
        ui.monospace(key);
    }
    if !section.is_empty() {
        ui.colored_label(MUTED, format!("{file}   [{section}]"));
    } else {
        ui.colored_label(MUTED, file);
    }
    provenance_fields(ui, &catalog::Provenance::UNDOCUMENTED, false);
}

fn undocumented_value_label(setting: &Setting, in_file: bool, value: &str) -> Option<&'static str> {
    if !in_file || document::valid(setting, value) {
        return None;
    }
    if value.trim().is_empty() {
        Some("This line is empty, and what that does isn't known. Choose Reset to use the game default.")
    } else {
        Some("ARK doesn’t list this value for this setting. It stays as it is until you change it or choose Reset.")
    }
}

fn setting_provenance_line(setting: &Setting) -> String {
    format!("{}   {}", setting.provenance().summary_line(), setting.default_label())
}

fn unknown_provenance_line() -> String {
    format!("{}   Game default unknown", catalog::Provenance::UNDOCUMENTED.summary_line())
}

fn setting_tip_with_status(ui: &mut Ui, setting: &Setting, undocumented: Option<&str>) {
    ui.set_max_width(350.);
    if let Some(message) = undocumented {
        ui.colored_label(WARN, message);
    }
    setting_summary(ui, setting);
    ui.separator();
    setting_reference(ui, setting, false);
}

fn setting_tip(ui: &mut Ui, setting: &Setting) {
    setting_tip_with_status(ui, setting, None);
}

/// The list or editor on this page gets the height that is left. When the messages above leave too little of it,
/// the page is made taller than the window and scrolls. Always in a scroll area, so no box loses the keyboard when
/// a message comes or goes.
pub(super) fn with_room(ui: &mut Ui, add: impl FnOnce(&mut Ui)) {
    let left = ui.available_height();
    let height = if left < 440.0 { 680.0 } else { left };
    egui::ScrollArea::vertical().id_salt("with-room").auto_shrink(false).show(ui, |ui| {
        ui.allocate_ui(egui::vec2(ui.available_width(), height), add);
    });
}

/// Game and plugin settings use the same label, focus and value geometry.
pub(super) fn setting_controls<R>(ui: &mut Ui, add: impl FnOnce(&mut Ui) -> R) -> R {
    let layout = egui::Layout::right_to_left(egui::Align::Center);
    ui.allocate_ui_with_layout(egui::Vec2::new(ui.available_width(), SETTING_ROW), layout, |ui| {
        ui.set_min_height(SETTING_ROW);
        add(ui)
    })
    .inner
}

pub(super) fn setting_input(ui: &mut Ui, label: &str, text: &mut String, numeric: bool, valid: bool, locked: bool) -> egui::Response {
    setting_field(ui, label, text, numeric, valid, locked, None)
}

/// `hint` shows in an empty box. A box that can have one keeps one width, so it doesn't move as typing starts.
fn setting_field(
    ui: &mut Ui,
    label: &str,
    text: &mut String,
    numeric: bool,
    valid: bool,
    locked: bool,
    hint: Option<&str>,
) -> egui::Response {
    let width = match (numeric, hint) {
        (true, Some(_)) => 144.0,
        (true, None) => 110.0,
        _ => (ui.available_width() - 420.0).clamp(110.0, 300.0),
    };
    let mut edit = egui::TextEdit::singleline(text)
        .desired_width(width)
        .hint_text(hint.unwrap_or_default());
    if !valid {
        edit = edit.text_color(BAD);
    }
    let response = ui.add_enabled(!locked, edit);
    ui.ctx().accesskit_node_builder(response.id, |node| node.set_label(label));
    response
}

impl App {
    /// Flushes the edits for this page before another operation uses the files.
    pub(super) fn flush_settings(&mut self) -> bool {
        // On a host's screens what was typed is a draft for the host; nothing waits to be written here.
        if self.on_client() {
            return true;
        }
        self.finish_name_edits(None, true);
        let engine = self.engine.clone();
        let turn = engine.files_turn();
        self.finish_write();
        self.write_settings_now(None, &turn)
    }

    fn write_settings_now(&mut self, replacement: Option<(&str, bool)>, turn: &std::sync::MutexGuard<'_, ()>) -> bool {
        if !self.stage_settings(replacement) {
            return false;
        }
        if let Some(endpoint) = self.settings.loaded_endpoint.as_deref().filter(|_| self.settings.unsaved()) {
            self.engine.flush_ini_in_turn(Some(endpoint), turn);
        }
        !self.finish_write() && !self.settings.unsaved()
    }

    /// Takes in the host's result for the exact edit the page staged.
    fn took(&mut self, endpoint: &str, file: &'static str, outcome: IniOutcome) -> bool {
        let at = slot(file);
        let Some(staged) = self.settings.staged[at]
            .as_ref()
            .filter(|staged| staged.generation == outcome.generation)
        else {
            return true;
        };
        if outcome.status == IniStatus::Failed {
            return false;
        }
        match outcome.status {
            IniStatus::Saved => {
                self.settings.stamps[at] = outcome.stamps[at];
                self.settings.revisions[at].clone_from(&outcome.revisions[at]);
                self.settings.typed[at].retain(|(setting, value)| {
                    !staged
                        .rows
                        .iter()
                        .any(|(sent, saved)| std::ptr::eq(*setting, *sent) && value == saved)
                });
                if self.settings.raw_file == at {
                    self.settings.raw_outside = false;
                }
                if staged.whole_file_edit {
                    self.settings.forget_offers(endpoint, |setting| setting.file == file);
                }
            }
            IniStatus::Conflict => {
                self.settings.changed[at] = false;
                let typed = std::mem::take(&mut self.settings.typed[at]);
                if !typed.is_empty() {
                    let kept = self.settings.left_out.entry(endpoint.to_owned()).or_default();
                    typed.into_iter().for_each(|(setting, value)| remember_typed(kept, setting, value));
                }
                if self.settings.raw_dirty && self.settings.raw_file == at {
                    // The raw text stays visible. The next explicit overwrite uses the new base.
                    self.settings.stamps[at] = outcome.stamps[at];
                    self.settings.revisions[at].clone_from(&outcome.revisions[at]);
                    self.settings.raw_outside = true;
                } else {
                    // A same-size edit within one time tick leaves the stamps alone, so the page reads the file itself.
                    self.settings.conflict_reload = true;
                }
            }
            IniStatus::Removed => {
                self.settings.changed[at] = false;
                self.settings.typed[at].clear();
            }
            IniStatus::Failed => unreachable!(),
        }
        self.settings.staged[at] = None;
        outcome.status == IniStatus::Saved
    }

    fn stage_settings(&mut self, replacement: Option<(&str, bool)>) -> bool {
        if !self.settings.changed.contains(&true) || self.on_client() {
            return true;
        }
        let Some(endpoint) = self.settings.loaded_endpoint.clone() else {
            return false;
        };
        let owner = {
            let config = self.engine.config();
            config
                .servers
                .iter()
                .enumerate()
                .find(|(_, server)| server.endpoint == endpoint)
                .map(|(index, server)| (server.clone(), self.engine.state_of(index)))
        };
        let Some((server, state)) = owner else { return false };
        if !self.engine.has_folder(&server) || self.settings.read_error.is_some() {
            self.settings.changed = [false; 2];
            return false;
        }
        // Running servers rewrite their own files. Their changes are also kept for the next start.
        let running = state != Some(State::Stopped);
        let now = Instant::now();
        for file in FILES {
            let at = slot(file);
            if !std::mem::take(&mut self.settings.changed[at]) {
                continue;
            }
            let whole = replacement.filter(|(target, _)| *target == file);
            let whole_file_edit = whole.is_some_and(|(_, whole_file_edit)| whole_file_edit)
                || self.settings.staged[at].as_ref().is_some_and(|staged| staged.whole_file_edit);
            let generation = self.engine.stage_ini(
                now,
                &endpoint,
                file,
                self.settings.text[file].clone(),
                self.settings.revisions.clone(),
                whole.is_some(),
            );
            if running && whole_file_edit {
                self.settings.forget_offers(&endpoint, |setting| setting.file == file);
            }
            self.settings.staged[at] = Some(Staged {
                generation,
                rows: self.settings.typed[at].clone(),
                whole_file_edit,
            });
        }
        true
    }

    /// Manual drafts, failed writes, and offers from conflicts still need the close prompt.
    pub(super) fn settings_would_be_lost(&mut self) -> bool {
        // A host's INI drafts are asked about with its other drafts.
        if self.on_client() {
            return false;
        }
        self.settings.drafts_unsaved()
            || (!self.flush_settings_within(Duration::from_secs(3)) && self.settings.unsaved())
            || self.engine.config().servers.iter().any(|s| self.settings.has_offers(&s.endpoint))
    }

    /// Collects any results without waiting on the drive. Returns whether one failed.
    fn finish_write(&mut self) -> bool {
        if self.settings.staged.iter().all(Option::is_none) {
            return false;
        }
        let Some(endpoint) = self.settings.loaded_endpoint.clone() else {
            return false;
        };
        let mut failed = false;
        for file in FILES {
            if self.settings.staged[slot(file)].is_none() {
                continue;
            }
            if let Some(outcome) = self.engine.take_ini_outcome(&endpoint, file) {
                // A disk check made while the write was in progress can have seen an older version.
                self.settings.checking = None;
                self.settings.stamps_checked = Some(Instant::now());
                failed |= !self.took(&endpoint, file, outcome);
            }
        }
        if self.settings.conflict_reload && !self.settings.unsaved() && !self.settings.raw_unsaved() {
            self.settings.reload();
        }
        failed
    }

    pub(super) fn poll_settings_edits(&mut self, ctx: &egui::Context) {
        self.finish_write();
        if self.settings.staged.iter().any(Option::is_some)
            && self
                .settings
                .loaded_endpoint
                .as_ref()
                .is_some_and(|endpoint| self.engine.ini_edit_waiting(endpoint))
        {
            ctx.request_repaint_after(no_faster(Duration::from_millis(100)));
        }
    }

    /// As `flush_settings`, with the wait on a worker so a stalled drive cannot freeze the close prompt.
    pub(super) fn flush_settings_within(&mut self, limit: Duration) -> bool {
        if self.on_client() {
            return true;
        }
        self.finish_write();
        self.finish_name_edits(None, true);
        if !self.stage_settings(None) {
            return false;
        }
        if !self.settings.unsaved() {
            return true;
        }
        let engine = self.engine.clone();
        let endpoint = self.settings.loaded_endpoint.clone();
        if !crate::host_runtime::within(limit, move || engine.flush_ini_edits(endpoint.as_deref())) {
            return false;
        }
        !self.finish_write() && !self.settings.unsaved()
    }

    /// A running server receives a whole replacement only through its durable next-start queue.
    fn save_file(&mut self, index: usize, file: &'static str, text: String) -> bool {
        self.save_replacement(index, file, text, true)
    }

    fn save_replacement(&mut self, index: usize, file: &'static str, text: String, whole_file_edit: bool) -> bool {
        if self.locked {
            return false;
        }
        if self.on_client() {
            let id = self.settings.loaded_endpoint.clone().unwrap_or_default();
            if let Some(why) = self.client_why_for("iniEdit", &id) {
                self.engine.toast_error(why);
                return false;
            }
            let previous = self.settings.text.get(file).cloned();
            self.settings.replace_file(file, text);
            if self.host_save_file(index, file) {
                return true;
            }
            if let Some(previous) = previous {
                self.settings.replace_file(file, previous);
            }
            return false;
        }
        self.finish_name_edits(None, true);
        let engine = self.engine.clone();
        let turn = engine.files_turn();
        let outside = self.settings.raw_outside;
        self.finish_write();
        if self.settings.raw_dirty && self.settings.raw_outside && !outside {
            return false;
        }
        if self.settings.loaded_endpoint.as_deref().is_none_or(|endpoint| {
            self.engine
                .config()
                .servers
                .get(index)
                .is_none_or(|server| server.endpoint != endpoint)
        }) {
            return false;
        }
        let (text, told) = if whole_file_edit {
            self.keep_waiting(index, file, text)
        } else {
            (text, Vec::new())
        };
        self.settings.replace_file(file, text);
        let saved = self.write_settings_now(Some((file, whole_file_edit)), &turn);
        if saved {
            told.into_iter().for_each(|note| self.engine.toast(note));
        }
        saved
    }

    /// The page shows a file without the single values that wait for its next start, and a whole file takes the place of
    /// everything that waits. So each one whose line was left as shown goes into `typed`. Also what to say once it's saved.
    fn keep_waiting(&self, index: usize, file: &str, typed: String) -> (String, Vec<String>) {
        let shown = self.settings.text.get(file).map_or("", String::as_str);
        let (mut text, mut kept, mut replaced) = (typed.clone(), 0, Vec::new());
        for [_, section, key, waiting] in self
            .engine
            .server(index)
            .iter()
            .flat_map(|server| &server.pending_ini)
            .filter(|row| row[0] == file)
        {
            // A start never uses these.
            if crate::config::ManagedPassword::for_ini(file, section, key).is_some() {
                continue;
            }
            let [before, now] = [shown, &typed].map(|text| ini::get(text, section, key));
            if [&before, &now].iter().any(|value| value.as_deref() == Some(waiting.trim())) {
                continue;
            }
            if before == now {
                text = ini::set(&text, section, key, waiting);
                kept += 1;
            } else {
                replaced.push(catalog::find(file, section, key).map_or(key.clone(), |row| row.label.clone()));
            }
        }
        let mut told = Vec::new();
        if kept > 0 {
            let were = if kept == 1 { "was" } else { "were" };
            told.push(format!("Kept {} that {were} waiting for {file}", plural(kept, "change")));
        }
        if !replaced.is_empty() {
            let what = if replaced.len() > 3 {
                plural(replaced.len(), "setting")
            } else {
                replaced.join(", ")
            };
            told.push(format!("Replaced what was waiting for {what}"));
        }
        (text, told)
    }

    /// Saves a Game.ini another editor built from the text on screen, the way the Raw files tab does.
    pub(super) fn save_game_ini(&mut self, index: usize, text: String) -> bool {
        if self.settings.dirty_file(slot("Game.ini")) {
            self.engine.toast("Save or discard your edits on the Raw files tab first");
            return false;
        }
        if self.settings.read_error.is_some() {
            self.engine.toast("Game.ini couldn't be read, so saving is off");
            return false;
        }
        self.save_file(index, "Game.ini", text)
    }

    /// Why a connected host doesn't let this server's files be changed from here, or None. A lost connection isn't one,
    /// as drafts can still be made then.
    pub(super) fn host_keeps_ini(&self, index: usize) -> Option<String> {
        let link = self.client.as_ref()?;
        let id = self.endpoint_of(index)?;
        let view = crate::engine::lock(&link.session.view);
        if view.machine.conn.reason(Instant::now(), view.machine.last_ok).is_some() {
            return None;
        }
        view.operation_refusal("iniEdit", &link.host_name())
            .or_else(|| view.access_refusal("iniEdit", &id).map(str::to_owned))
    }

    /// Why a greyed row can't be used: missing install folder, the page lock, or the page itself holding the rows still.
    pub(super) fn greyed_reason(&self) -> &'static str {
        if self.settings.host_keeps {
            "This host doesn’t let you change these settings from here"
        } else if self.settings.needs_folder {
            "Choose an install folder on Overview first"
        } else if !self.settings.greyed_by_page {
            "Unlock to change this"
        } else if self.settings.raw_unsaved() {
            "Save or discard your edits on the Raw files tab first"
        } else {
            "The settings files couldn't be read, so saving is off"
        }
    }

    /// Whether the files can be changed now. Raw files edits would be lost, and an unread file would be overwritten.
    fn editable(&mut self) -> bool {
        if self.locked {
            self.engine.toast("Unlock this page to change settings");
            return false;
        }
        if self.settings.raw_unsaved() {
            self.engine.toast("Save or discard your edits on the Raw files tab first");
            return false;
        }
        if self.settings.read_error.is_some() {
            self.engine.toast("The settings files couldn't be read, so saving is off");
            return false;
        }
        true
    }

    /// Takes a setting's line out of its file, so the game uses its own default again. A running
    /// server keeps the change for its next start, and nothing waiting can put the line back.
    fn remove_from_file(&mut self, index: usize, file: &'static str, section: &str, key: &str) -> bool {
        let known = catalog::find(file, section, key);
        let was = known.and_then(|row| document::stored_value(self.settings.source(file), row));
        if self.hidden_by_host(file, section, key) {
            self.engine
                .toast("The host keeps this line hidden, so it can't be changed from here. Change it on the host itself");
            return false;
        }
        if self.settings.dirty_file(slot(file)) && self.settings.work.joined[slot(file)] && !self.locked {
            let (new, gone) = ini::remove_key(self.settings.source(file), section, key);
            if gone > 0 {
                self.settings.change_manual(file, new);
            }
            return gone > 0;
        }
        if self.locked || self.settings.read_error.is_some() || self.settings.dirty_file(slot(file)) {
            return false;
        }
        // The app's own admin and join passwords live in the server's profile and are written to the file at each
        // start. Taking the line out never clears them, as an empty admin password would end the console and
        // safe shutdowns, and an empty join password would open a private server.
        let managed = crate::config::ManagedPassword::for_ini(file, section, key).is_some();
        // A password this server lost isn't started without it, and the line in the file may be all that is left of it.
        if managed && self.engine.server(index).is_some_and(|server| server.start_hold().is_some()) {
            self.engine.toast("This server is waiting for a password that couldn't be read, and this line may be the only copy. Set the password on the Overview page first");
            return false;
        }
        // A running game writes these files again as it stops, and a whole file that waits replaces them at the start.
        let next_start = !self.on_client() && (self.engine.state_of(index) != Some(State::Stopped) || self.file_waits(index, file));
        let text = if next_start {
            None
        } else {
            let Some(from) = self.with_waiting(index, file) else { return false };
            let (text, gone) = ini::remove_key(&from, section, key);
            if gone == 0 {
                self.engine.toast(NOT_IN_FILE);
                return false;
            }
            Some(text)
        };
        let said = known.map(|row| {
            let when = if self.on_client() {
                "goes back to the game default once you save this draft"
            } else if next_start {
                "uses the game default from the next start"
            } else {
                "uses the game default again"
            };
            let was = was.filter(|was| !was.is_empty() && was.chars().count() <= 40 && !crate::settings_file::is_secret(key, was));
            format!(
                "{} {when}.{}",
                row.label,
                was.map(|was| format!(" It was {was}.")).unwrap_or_default()
            )
        });
        // A listed setting is an ordinary edit on a host's screens, which becomes a draft like any other.
        let saved = match text {
            None => self.drop_at_next_start(index, file, section, key),
            Some(text) => {
                self.forget_row(index, file, section, key);
                if known.is_some() && self.on_client() {
                    self.settings.replace_file(file, text);
                    true
                } else {
                    // Whatever waits for this file is in the text already, and is dropped once the save has gone through.
                    self.save_replacement(index, file, text, false)
                }
            }
        };
        if saved {
            self.touched();
            if managed {
                self.engine.toast(format!(
                    "{key} removed from the file. The app writes it back at the next start from this server's saved password"
                ));
            } else {
                self.engine
                    .toast(said.unwrap_or_else(|| format!("{key} removed. The game uses its own value again")));
            }
        }
        saved
    }

    /// The same for the next start, with everything else that waits for the file kept.
    fn drop_at_next_start(&mut self, index: usize, file: &'static str, section: &str, key: &str) -> bool {
        self.finish_name_edits(None, true);
        let engine = self.engine.clone();
        let turn = engine.files_turn();
        self.finish_write();
        let Some(endpoint) = self.settings.loaded_endpoint.clone().filter(|endpoint| {
            engine
                .config()
                .servers
                .get(index)
                .is_some_and(|server| server.endpoint == *endpoint)
        }) else {
            return false;
        };
        if !self.write_settings_now(None, &turn) {
            return false;
        }
        match engine.drop_line_at_next_start(&endpoint, file, section, key, &turn) {
            Ok(Some(next)) => {
                self.forget_row(index, file, section, key);
                self.settings.replace_file(file, next.text);
                // The queue holds it. The file on disk is still the running game's.
                self.settings.changed[slot(file)] = false;
                self.settings.revisions[slot(file)] = next.revision;
                self.settings.stamps[slot(file)] = next.stamps[slot(file)];
                true
            }
            Ok(None) => {
                self.engine.toast(NOT_IN_FILE);
                false
            }
            Err(why) => {
                self.engine.toast_error(why);
                false
            }
        }
    }

    /// Whether a whole file made on this page waits for the next start.
    fn file_waits(&self, index: usize, file: &str) -> bool {
        self.engine
            .config()
            .servers
            .get(index)
            .is_some_and(|server| server.ini_guards.contains_key(file))
    }

    /// The text of a file on screen with everything that waits for its next start in it. None, and said, when the
    /// two can't be put together.
    fn with_waiting(&mut self, index: usize, file: &str) -> Option<String> {
        let shown = self.settings.source(file).to_owned();
        if self.on_client() {
            return Some(shown);
        }
        let server = self.engine.server(index)?;
        match crate::ini_guard::prepare(&server, file) {
            Ok(Some(prepared)) => {
                let kind = crate::config::WaitingIni::parse(file)?;
                Some(launch::waiting_entries(prepared.text, kind, &server.pending_ini))
            }
            Ok(None) => Some(launch::queued_over(&server, file, &shown).unwrap_or(shown)),
            Err(why) => {
                self.engine.toast_error(format!("{file}: {why}"));
                None
            }
        }
    }

    /// A single value goes over a whole file that waits, at the next start. The page's text then isn't what belongs
    /// on disk, so it isn't written there.
    fn leave_to_next_start(&mut self, index: usize, file: &str) {
        if self.file_waits(index, file) {
            self.settings.changed[slot(file)] = false;
            self.settings.typed[slot(file)].clear();
        }
    }

    /// Whether a host left out what this line holds. A file sent back without the line would be refused.
    fn hidden_by_host(&self, file: &str, section: &str, key: &str) -> bool {
        self.on_client() && ini::get(self.settings.source(file), section, key).is_some_and(|value| left_out(&value))
    }

    /// Writes the setting typed into the Add a setting form.
    fn add_custom(&mut self, index: usize) {
        if !self.editable() {
            return;
        }
        let file = FILES[self.settings.add_file.min(1)];
        let (section, key, value) = (
            tidy_section(&self.settings.add_section),
            self.settings.add_key.trim().to_string(),
            self.settings.add_value.trim().to_string(),
        );
        if let Err(why) = ini::check_new(&section, &key, &value) {
            self.engine.toast(why);
            return;
        }
        if let Some(password) = crate::config::ManagedPassword::for_ini(file, &section, &key) {
            self.edit(index, |server| password.set(server, value));
            self.settings.add_key.clear();
            self.settings.add_value.clear();
            self.engine.toast(format!(
                "The {} password was updated for the next start",
                if key.eq_ignore_ascii_case("ServerAdminPassword") {
                    "admin"
                } else {
                    "join"
                }
            ));
            return;
        }
        let repeatable = self.engine.config().repeatable_settings.clone();
        let is_repeatable = ini::repeats(&key, &value) || repeatable.iter().any(|r| r.eq_ignore_ascii_case(&key));
        let current = if is_repeatable {
            let Some(text) = self.with_waiting(index, file) else { return };
            text
        } else {
            self.settings.text.get(file).cloned().unwrap_or_default()
        };
        let current = current.as_str();
        let (text, how) = if is_repeatable && !ini::repeats(&key, &value) {
            let held = ini::entries_with(current, &repeatable).iter().any(|entry| {
                entry.section.eq_ignore_ascii_case(&section)
                    && entry.key.eq_ignore_ascii_case(&key)
                    && entry.lines.iter().any(|line| {
                        line.split_once('=')
                            .is_some_and(|(k, v)| k.trim().eq_ignore_ascii_case(&key) && v.trim().eq_ignore_ascii_case(&value))
                    })
            });
            if held {
                (current.to_string(), ini::Added::Unchanged)
            } else {
                let entry = ini::Entry {
                    section: section.clone(),
                    key: key.clone(),
                    lines: vec![format!("{key}={value}")],
                    list: true,
                };
                (ini::copy_into(current, &[entry]), ini::Added::New)
            }
        } else {
            ini::add_setting(current, &section, &key, &value)
        };
        let matches_key =
            |row: &Setting| row.file == file && row.section.eq_ignore_ascii_case(&section) && row.key.eq_ignore_ascii_case(&key);
        let message = match &how {
            ini::Added::Unchanged => {
                self.engine.toast("The file already has exactly that");
                return;
            }
            ini::Added::New => format!("Added {key} to {file}"),
            ini::Added::Replaced(old) if !ini::hidden_setting(&key, old) && !ini::hidden_setting(&key, &value) => {
                format!("{key} was {old} and is now {value}")
            }
            ini::Added::Replaced(_) => format!("Updated {key} in {file}"),
        };
        self.forget_server_offers(index, matches_key);
        let saved = if is_repeatable {
            // A line in a list can't be replayed with a plain value at the next start, so the whole file is kept.
            self.forget_row(index, file, &section, &key);
            self.save_replacement(index, file, text, false)
        } else if self.on_client() {
            self.settings.replace_file(file, text);
            true
        } else {
            self.finish_name_edits(None, true);
            let engine = self.engine.clone();
            let turn = engine.files_turn();
            self.finish_write();
            let matches_server = self
                .settings
                .loaded_endpoint
                .as_deref()
                .is_some_and(|endpoint| engine.config().servers.get(index).is_some_and(|server| server.endpoint == endpoint));
            if !matches_server {
                false
            } else {
                self.settings.replace_file(file, text);
                if let Some(row) = catalog::all().iter().find(|row| matches_key(row)) {
                    remember_typed(&mut self.settings.typed[slot(file)], row, value.clone());
                }
                if let Some(endpoint) = self.settings.loaded_endpoint.as_deref() {
                    engine.remember_ini_key(endpoint, file, &section, &key, &value, &turn);
                }
                self.leave_to_next_start(index, file);
                self.write_settings_now(None, &turn)
            }
        };
        if saved {
            self.settings.add_key.clear();
            self.settings.add_value.clear();
            self.touched();
            self.engine.toast(message);
        }
    }

    /// Back up both INI files before restoring the defaults for a new server.
    fn reset_everything(&mut self, index: usize, server: &Server) {
        if self.engine.state_of(index) != Some(State::Stopped) {
            self.engine
                .toast("Stop the server first. A running server writes over these files when it shuts down");
            return;
        }
        if !self.editable() {
            return;
        }
        // What's on screen goes to disk first, so the backup holds it.
        if !self.flush_settings() {
            return;
        }
        let owner = server.clone();
        let folder = server.backups_dir().join(crate::backup::SETTINGS_FOLDER);
        let dir = server.ini_dir();
        // Marked by server, so another server's page doesn't read this as its own.
        let (refresh, endpoint) = (self.settings.refresh.clone(), server.endpoint.clone());
        // Held as busy, so the server can't start halfway through, and off this thread as the backup is a zip.
        self.engine.run_busy(index, "Resetting the settings files", move |engine| {
            let sharing = engine.hold_ini_sharing(index)?;
            let indexes: Vec<_> = std::iter::once(index).chain(sharing.iter().copied()).collect();
            // Read on disk, so on the worker rather than the window's thread.
            let keep = engine.settings_keep(index, &owner);
            let reset = ini::rollback_on_error(&dir, &FILES, || {
                let backup = ini::reset_all_with(&dir, &folder, |safety| engine.keep_ini_queues(&indexes, &FILES, safety))?;
                engine.commit_ini_queues(&indexes, &FILES, Default::default())?;
                Ok(backup)
            });
            // Whatever happened, the page has to show what the files hold now.
            refresh.mark(&endpoint, reset.is_ok());
            reset
                .map(|backup| {
                    if let Some(safety) = backup.as_deref() {
                        crate::backup::prune_settings_keeping(&folder, keep, Some(safety));
                    }
                    let saved = if backup.is_some() {
                        "A backup was saved first."
                    } else {
                        "There were no existing INIs to back up."
                    };
                    format!("Both settings files were reset. {saved}")
                })
                .map_err(|error| format!("The reset failed: {error}"))
        });
    }

    fn forget_server_offers(&mut self, index: usize, covers: impl Fn(&Setting) -> bool) {
        if !self.settings.left_out.is_empty() {
            if let Some(server) = self.engine.config().servers.get(index) {
                self.settings.forget_offers(&server.endpoint, covers);
            }
        }
    }

    fn forget_row(&mut self, index: usize, file: &str, section: &str, key: &str) {
        let matches = |row: &Setting| row.file == file && row.section.eq_ignore_ascii_case(section) && row.key.eq_ignore_ascii_case(key);
        self.settings.typed[slot(file)].retain(|(row, _)| !matches(row));
        self.forget_server_offers(index, matches);
    }

    fn change(&mut self, index: usize, setting: &'static Setting, value: &str) {
        // An unread file can't be saved, so an edit to it would only be dropped.
        if self.locked || self.settings.read_error.is_some() {
            return;
        }
        if self.settings.dirty_file(slot(setting.file)) {
            if self.settings.work.joined[slot(setting.file)] {
                let current = self.settings.source(setting.file);
                let next = document::set_scalar(current, setting, value);
                self.settings.change_manual(setting.file, next);
            }
            return;
        }
        // On a host's screens the text changes here and becomes a draft for the host once the page is drawn.
        if self.on_client() {
            if let Some(endpoint) = self.settings.loaded_endpoint.clone().filter(|endpoint| {
                self.engine
                    .config()
                    .servers
                    .get(index)
                    .is_some_and(|server| server.endpoint == *endpoint)
            }) {
                self.settings.forget_offers(&endpoint, |row| std::ptr::eq(row, setting));
                self.settings.set(setting, value);
            }
            return;
        }
        let Some(endpoint) = self.settings.loaded_endpoint.clone() else {
            return;
        };
        let engine = self.engine.clone();
        let turn = engine.files_turn();
        self.finish_write();
        if engine.config().servers.get(index).is_none_or(|server| server.endpoint != endpoint) {
            return;
        }
        self.settings.forget_offers(&endpoint, |row| std::ptr::eq(row, setting));
        self.settings.set(setting, value);
        engine.remember_ini_key(&endpoint, setting.file, setting.section, setting.key, value, &turn);
        self.leave_to_next_start(index, setting.file);
        self.stage_settings(None);
        self.touched();
    }

    /// What the next start reads for a setting, when that differs from `now`, the line in the file or none.
    fn waiting_value(&mut self, index: usize, setting: &'static Setting, now: Option<&str>) -> Option<String> {
        let next = self.next_values(index)?[slot(setting.file)]
            .as_ref()?
            .get(&(setting.section, setting.key))
            .map(String::as_str);
        let same = match (now, next) {
            (Some(now), Some(next)) => same_meaning(setting, next, now),
            (now, next) => now == next,
        };
        (!same).then(|| match next {
            None => GAME_DEFAULT.to_owned(),
            Some("") => "Empty".to_owned(),
            Some(next) => next.to_owned(),
        })
    }

    /// The listed settings the next start reads from each file something waits for. None when nothing waits.
    fn next_values(&mut self, index: usize) -> Option<&[Option<RowValues>; 2]> {
        let server = self.view_of(index)?;
        if server.pending_ini.is_empty() && server.pending_files.is_empty() {
            self.settings.waiting_cache = None;
            return None;
        }
        let stamp = self.settings.text_stamp();
        if !self
            .settings
            .waiting_cache
            .as_ref()
            .is_some_and(|cache| cache.stamp == stamp && cache.server.as_ptr() == Arc::as_ptr(&server))
        {
            let port = self.engine.config().dynamic_port;
            let values = FILES.map(|file| {
                let disk = self.settings.text.get(file).map_or("", String::as_str);
                launch::waiting_over(&server, index, port, file, disk).map(|text| waiting_values(file, &text))
            });
            self.settings.waiting_cache = Some(WaitingCache {
                server: Arc::downgrade(&server),
                stamp,
                values,
            });
        }
        self.settings.waiting_cache.as_ref().map(|cache| &cache.values)
    }

    /// How many of a page's settings have a line of their own, now or waiting for the next start, and how many of
    /// those hold something else than the game's own value.
    pub(super) fn page_lines(&mut self, index: usize, group: usize) -> (usize, usize) {
        let Some((group, _)) = GROUPS.get(group) else { return (0, 0) };
        self.settings.check_stored();
        self.next_values(index);
        let on_client = self.on_client();
        let (mut lines, mut changed) = (0, 0);
        for row in catalog::all().iter().filter(|s| s.group == *group) {
            let waiting = self
                .settings
                .waiting_cache
                .as_ref()
                .and_then(|cache| cache.values[slot(row.file)].as_ref());
            let value = match waiting {
                Some(values) => values.get(&(row.section, row.key)).cloned(),
                None => self.settings.stored(row),
            };
            if let Some(value) = value.filter(|value| !(on_client && left_out(value))) {
                lines += 1;
                changed += usize::from(!same_as_default(row, &value));
            }
        }
        (lines, changed)
    }

    fn setting_row(&mut self, ui: &mut Ui, index: usize, setting: &'static Setting) {
        let stored = self.settings.stored(setting);
        let in_file = stored.is_some();
        let waiting = self.waiting_value(index, setting, stored.as_deref());
        let value = stored.unwrap_or_default();
        let label = &setting.label;
        let modified = in_file && !same_as_default(setting, &value);
        let colour = if modified { ACCENT } else { TEXT };
        let is_switch = setting.kind == Kind::Bool;
        let at = slot(setting.file);
        let locked = self.locked || (self.settings.dirty_file(at) && !self.settings.work.joined[at]);
        let default = setting.default_words();
        let on = if in_file { is_true(&value) } else { default == Some("on") };
        let flipped = if on { "False" } else { "True" };
        // Neither position can be shown as the one in use.
        let undecided = is_switch && !in_file && default.is_none();
        let without_line = match default {
            Some(_) if !is_switch => setting.default_label(),
            Some(_) => GAME_DEFAULT,
            None => UNKNOWN_DEFAULT,
        };
        // Cut off in the box, 5000 would read as 50, so what is too long for it stands beside it.
        let beside = in_file || (!is_switch && without_line.chars().nth(17).is_some());
        let undocumented = undocumented_value_label(setting, in_file, &value);
        let show_help = |ui: &mut Ui| setting_tip_with_status(ui, setting, undocumented);
        // Said first by a screen reader, as whether the owner or the game decides is the point of the row.
        let state = match (in_file, default) {
            (true, _) if is_switch => format!("Set to {}. {}.", if on { "on" } else { "off" }, setting.default_label()),
            (true, _) => format!("{}.", setting.default_label()),
            (false, Some(default)) => format!("{}, {default}.", GAME_DEFAULT),
            (false, None) => format!("{UNKNOWN_DEFAULT}."),
        };
        let why_greyed = if self.settings.dirty_file(at) && !self.settings.work.joined[at] {
            "Join, save or discard the Raw files draft first"
        } else {
            self.greyed_reason()
        };
        setting_controls(ui, |ui| {
            let control = if undecided {
                ui.label(RichText::new(UNKNOWN_DEFAULT).size(scale::SMALL).color(MUTED))
                    .on_hover_ui(show_help);
                // Laid out from the right, so Off is added first.
                let [_, id] = [("Off", "False"), ("On", "True")].map(|(name, value)| {
                    let button = spoken(
                        ui.add_enabled(!locked, egui::Button::new(name)),
                        &format!("{label}, {}", name.to_lowercase()),
                    )
                    .on_hover_ui(show_help)
                    .on_disabled_hover_text(why_greyed);
                    if button.clicked() {
                        self.change(index, setting, value);
                    }
                    button.id
                });
                id
            } else if is_switch {
                let mut shown = on;
                let response = ui
                    .add_enabled_ui(!locked, |ui| {
                        if !in_file {
                            ui.multiply_opacity(0.55);
                        }
                        switch(ui, &mut shown, label)
                    })
                    .inner;
                ui.ctx().accesskit_node_builder(response.id, |node| {
                    node.set_description(if let Some(message) = undocumented {
                        format!(
                            "{message} {} Source: {}. {}",
                            setting.input_error(),
                            setting.reference_name(),
                            setting.evidence()
                        )
                    } else {
                        format!(
                            "{state} {}. Source: {}. {} {}",
                            setting.input_label(),
                            setting.reference_name(),
                            setting.evidence(),
                            setting.help.description
                        )
                    });
                });
                let control = response.id;
                if response.on_hover_ui(show_help).on_disabled_hover_text(why_greyed).changed() {
                    self.change(index, setting, flipped);
                }
                if !in_file {
                    ui.label(RichText::new(GAME_DEFAULT).size(scale::SMALL).color(MUTED))
                        .on_hover_ui(show_help);
                } else if undocumented.is_some() {
                    ui.colored_label(WARN, "Undocumented value").on_hover_ui(show_help);
                }
                control
            } else {
                let mut text = self.settings.drafts.get(setting.key).cloned().unwrap_or_else(|| value.clone());
                let is_valid = |text: &str| document::valid(setting, text);
                let valid_now = is_valid(&text);
                let absent = !in_file && text.is_empty();
                let response = setting_field(
                    ui,
                    label,
                    &mut text,
                    setting.kind != Kind::Text,
                    valid_now || absent,
                    locked,
                    Some(if beside { "" } else { without_line }),
                );
                let valid_after_edit = if response.changed() { is_valid(&text) } else { valid_now };
                let invalid = !(valid_after_edit || !in_file && text.is_empty());
                let error = if in_file && text.trim().is_empty() {
                    "Type a value, or choose Reset for the game default."
                } else {
                    setting.input_error()
                };
                ui.ctx().accesskit_node_builder(response.id, |node| {
                    node.set_description(if invalid {
                        format!("{error} Source: {}. {}", setting.reference_name(), setting.evidence())
                    } else {
                        format!(
                            "{state} {}. Source: {}. {} {}",
                            setting.input_label(),
                            setting.reference_name(),
                            setting.evidence(),
                            setting.help.description
                        )
                    });
                });
                let response = response.on_disabled_hover_text(why_greyed).on_hover_ui(|ui| {
                    if invalid {
                        ui.colored_label(BAD, error);
                    }
                    show_help(ui);
                });
                if invalid {
                    if response.lost_focus() && self.settings.drafts.contains_key(setting.key) {
                        self.engine.toast(format!("{label} kept its last valid value. {error}"));
                    } else if response.has_focus() {
                        ui.colored_label(BAD, "Invalid").on_hover_text(error);
                    } else if !self.settings.drafts.contains_key(setting.key) && undocumented.is_some() {
                        ui.colored_label(WARN, "Undocumented value").on_hover_ui(|ui| {
                            ui.colored_label(BAD, error);
                            show_help(ui);
                        });
                    }
                }
                if response.changed() {
                    if valid_after_edit {
                        self.change(
                            index,
                            setting,
                            if setting.kind == Kind::Text {
                                text.trim_start()
                            } else {
                                text.trim()
                            },
                        );
                    }
                    self.settings.drafts.insert(setting.key, text);
                }
                if response.lost_focus() || (!response.has_focus() && !response.changed()) {
                    self.settings.drafts.remove(setting.key);
                }
                response.id
            };
            if in_file && !(self.on_client() && left_out(&value)) {
                let why = match default {
                    _ if !modified => {
                        "The file has this line with the game’s own value. Reset removes the line. ARK may write the same value back when it starts."
                            .to_owned()
                    }
                    Some(default) => format!("Removes this line, so the game uses its own default: {default}."),
                    None => "Removes this line, so the game uses its own default.".to_owned(),
                };
                let reset = spoken(ui.add_enabled(!locked, egui::Button::new("Reset")), &format!("Reset {label}"))
                    .on_hover_text(why)
                    .on_disabled_hover_text(why_greyed);
                if reset.clicked() {
                    self.settings.drafts.remove(setting.key);
                    self.remove_from_file(index, setting.file, setting.section, setting.key);
                    ui.memory_mut(|m| m.request_focus(control));
                }
            }
            if let Some(next) = &waiting {
                let room = ui.available_width();
                // Reserve space for the setting name, but keep a preview of longer values on wide rows.
                let shown = if room < 410.0 || (room < 540.0 && next.chars().nth(16).is_some()) {
                    "Next start".to_owned()
                } else {
                    let preview: String = next.chars().take(24).collect();
                    format!("{preview} at the next start")
                };
                ui.colored_label(WARN, shown).on_hover_ui(|ui| {
                    ui.label(format!("Value at next start: {next}"));
                    ui.label("The game writes its old value back into the file as it stops.");
                });
            }
            let quiet = waiting.is_none() && undocumented.is_none() && !self.settings.drafts.contains_key(setting.key);
            // A row without a line says it in or beside its control. Where that would cut the name off, it goes under the name.
            let note = quiet && beside;
            let wide = |ui: &Ui, text: &str, size| {
                let font = egui::FontId::proportional(size);
                ui.painter().layout_no_wrap(text.to_owned(), font, TEXT).size().x
            };
            let under = note
                && wide(ui, label, scale::BODY) + wide(ui, setting.default_label(), scale::SMALL) + ABOUT_BUTTON + 24.
                    > ui.available_width();
            let default_note = |ui: &mut Ui| {
                ui.label(RichText::new(setting.default_label()).size(scale::SMALL).color(MUTED))
                    .on_hover_ui(show_help);
            };
            if note && !under {
                default_note(ui);
            }
            if quiet && ui.available_width() >= 530. {
                let input = match setting.domain {
                    catalog::Domain::Count => "Whole number ≥ 0",
                    catalog::Domain::CountOrMinusOne => "Whole number ≥ −1",
                    _ => setting.input_label(),
                };
                ui.label(RichText::new(input).size(scale::SMALL).color(MUTED))
                    .on_hover_ui(show_help);
            }
            ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                let info = spoken(
                    ui.add(egui::Button::new(icon::INFO).frame(false).min_size(egui::Vec2::splat(ABOUT_BUTTON))),
                    &format!("About {label}"),
                );
                let open = egui::Popup::menu(&info)
                    .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside)
                    .show(|ui| {
                        ui.set_width(320.);
                        card_title(ui, label);
                        if let Some(message) = undocumented {
                            ui.colored_label(WARN, message);
                        }
                        setting_summary(ui, setting);
                        ui.separator();
                        setting_reference(ui, setting, true);
                    });
                if open.is_none() {
                    info.on_hover_ui(|ui| {
                        show_help(ui);
                        ui.colored_label(MUTED, "Select for details and references.");
                    });
                } else if ui.input(|i| i.key_pressed(egui::Key::Escape)) {
                    info.request_focus();
                }
                let mut name = egui::Label::new(RichText::new(label.as_str()).color(colour)).truncate();
                if is_switch && !undecided {
                    name = name.sense(egui::Sense::click()).selectable(false);
                }
                let name = if under {
                    let two_lines = ui.vertical(|ui| {
                        ui.spacing_mut().item_spacing.y = 0.;
                        let name = ui.add(name);
                        default_note(ui);
                        name
                    });
                    two_lines.inner
                } else {
                    ui.add(name)
                };
                if name.on_hover_ui(show_help).clicked() && is_switch && !undecided && !locked {
                    self.change(index, setting, flipped);
                }
            });
        });
    }

    /// Applies several setting edits in one files turn and stages the resulting files once.
    /// Returns false when the loaded files no longer belong to `index`.
    pub(super) fn apply_batch(&mut self, index: usize, edits: &[(&'static Setting, &str)]) -> bool {
        if self.locked || self.settings.read_error.is_some() {
            return false;
        }
        let Some(endpoint) = self.settings.loaded_endpoint.clone() else {
            return false;
        };
        if self.on_client() {
            if self
                .engine
                .config()
                .servers
                .get(index)
                .is_none_or(|server| server.endpoint != endpoint)
            {
                return false;
            }
            for &(setting, value) in edits {
                self.settings.drafts.remove(setting.key);
                self.settings.forget_offers(&endpoint, |row| std::ptr::eq(row, setting));
                self.settings.set(setting, value);
            }
            self.draft_host_files(&endpoint, |file| edits.iter().any(|(row, _)| row.file == file));
            return true;
        }
        let engine = self.engine.clone();
        let turn = engine.files_turn();
        self.finish_write();
        if engine.config().servers.get(index).is_none_or(|server| server.endpoint != endpoint) {
            return false;
        }
        for &(setting, value) in edits {
            self.settings.drafts.remove(setting.key);
            self.settings.forget_offers(&endpoint, |row| std::ptr::eq(row, setting));
            self.settings.set(setting, value);
            engine.remember_ini_key(&endpoint, setting.file, setting.section, setting.key, value, &turn);
        }
        for file in FILES {
            self.leave_to_next_start(index, file);
        }
        if !edits.is_empty() {
            self.stage_settings(None);
            self.touched();
        }
        true
    }

    /// Keeps the text on a host's screens as drafts for the host. Confirmation dialogs run after the settings page's
    /// usual draft flush.
    fn draft_host_files(&mut self, endpoint: &str, touched: impl Fn(&str) -> bool) {
        for file in Arc::clone(&self.settings.host_files).iter().filter(|file| touched(file.name)) {
            if let Some(now) = self.settings.text.get(file.name).cloned() {
                self.client_ini_edited(endpoint, file, &now);
            }
        }
    }

    /// Takes one page's settings out of their files, so the game uses its own values.
    pub(super) fn reset_page(&mut self, index: usize, group: usize) {
        if self.engine.state_of(index) != Some(State::Stopped) {
            self.engine
                .toast("Stop the server first. A running server writes over these files when it shuts down");
            return;
        }
        if !self.editable() {
            return;
        }
        // A search or filter shows settings from every group, and none of them is "this page".
        if !shows_one_group(&self.settings.filter, self.settings.only_changed, self.settings.play) {
            self.engine
                .toast("Clear the search and filters first, so the page being reset is the one you see");
            return;
        }
        let Some((group, _)) = GROUPS.get(group) else { return };
        let server = self.engine.server(index);
        // Writing a value here, even the game's own, would be a choice the owner never made.
        let mut reset = 0;
        for file in FILES {
            let Some(from) = self.with_waiting(index, file) else { return };
            let mut replacement: Option<String> = None;
            for row in catalog::all().iter().filter(|s| s.group == *group && s.file == file) {
                if self.hidden_by_host(file, row.section, row.key) {
                    continue;
                }
                let (new, removed) = ini::remove_key(replacement.as_deref().unwrap_or(&from), row.section, row.key);
                let queued = server.as_ref().is_some_and(|s| {
                    s.pending_ini
                        .iter()
                        .any(|p| p[0] == file && p[1].eq_ignore_ascii_case(row.section) && p[2].eq_ignore_ascii_case(row.key))
                });
                if removed != 0 || queued {
                    self.settings.drafts.remove(row.key);
                    self.forget_row(index, file, row.section, row.key);
                    replacement = Some(new);
                    reset += 1;
                }
            }
            if let Some(new) = replacement {
                if self.on_client() {
                    self.settings.replace_file(file, new);
                } else if !self.save_replacement(index, file, new, false) {
                    return;
                }
            }
        }
        if self.on_client() {
            if let Some(endpoint) = self.settings.loaded_endpoint.clone() {
                self.draft_host_files(&endpoint, |_| reset > 0);
            }
        }
        self.forget_server_offers(index, |row| row.group == *group);
        let draft = self.on_client();
        match reset {
            0 => self.engine.toast(NOTHING_TO_RESET),
            1 if draft => self
                .engine
                .toast("1 setting goes back to the game default once you save this draft"),
            _ if draft => self
                .engine
                .toast(format!("{reset} settings go back to the game default once you save this draft")),
            1 => self.engine.toast("1 setting uses the game default again"),
            _ => self.engine.toast(format!("{reset} settings use the game default again")),
        }
        if reset > 0 && !self.on_client() {
            self.touched();
        }
    }

    /// What resetting a page does, for its confirmation.
    pub(super) fn reset_page_text(&mut self, index: usize, group: usize) -> String {
        let (lines, changed) = self.page_lines(index, group);
        let mut text = match lines {
            0 => format!("{NOTHING_TO_RESET}."),
            1 => "Removes 1 line from this page, so the game uses its own default.".to_owned(),
            _ => format!("Removes {lines} lines from this page, so the game uses its own defaults."),
        };
        match changed {
            0 => {}
            _ if lines == 1 => text.push_str(" It has a value you changed."),
            1 => text.push_str(" 1 of them has a value you changed."),
            _ => text.push_str(&format!(" {changed} of them have a value you changed.")),
        }
        text
    }

    fn settings_buttons(&mut self, ui: &mut Ui, index: usize) {
        let raw = self.settings.raw_unsaved();
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            if shows_one_group(&self.settings.filter, self.settings.only_changed, self.settings.play) {
                let stopped = self.engine.state_of(index) == Some(State::Stopped);
                let free = stopped && !self.locked && !raw && self.settings.read_error.is_none();
                let any = !free || self.page_lines(index, self.settings.group).0 > 0;
                let why = if raw {
                    "Save or discard the Raw files drafts first"
                } else if !any {
                    NOTHING_TO_RESET
                } else if stopped {
                    self.greyed_reason()
                } else {
                    "Stop the server first"
                };
                let reset = ui
                    .add_enabled(free && any, egui::Button::new("Reset this page"))
                    .on_disabled_hover_text(why);
                if reset.clicked() {
                    self.dialog = Some(Dialog::ResetPage {
                        index,
                        group: self.settings.group,
                    });
                }
            }
            ui.add_enabled_ui(!self.locked && !raw, |ui| self.presets(ui, index));
        });
    }

    fn presets(&mut self, ui: &mut Ui, index: usize) {
        MenuButton::new("Quick start").config(menu_config()).ui(ui, |ui| {
            for (which, (name, _, _)) in PRESETS.iter().enumerate() {
                if menu_item(ui, name) {
                    self.dialog = Some(self.preset_dialog(index, which));
                }
            }
            menu_line(ui);
            menu_item(ui, "Close");
        });
    }

    fn preset_review(&self, which: usize) -> PresetReview {
        let waiting = self.settings.loaded_for.filter(|_| !self.on_client()).and_then(|index| {
            let server = self.view_of(index)?;
            if server.pending_files.is_empty() && server.pending_ini.is_empty() {
                return None;
            }
            let port = self.engine.config().dynamic_port;
            Some(FILES.map(|file| {
                launch::waiting_over(&server, index, port, file, self.settings.source(file)).map(|text| waiting_values(file, &text))
            }))
        });
        let rows = PRESETS
            .get(which)
            .into_iter()
            .flat_map(|preset| preset.2)
            .filter_map(|(key, value)| {
                let setting = catalog::all().iter().find(|s| s.key == *key)?;
                let before = waiting.as_ref().and_then(|values| values[slot(setting.file)].as_ref()).map_or_else(
                    || document::stored_value(self.settings.source(setting.file), setting),
                    |values| values.get(&(setting.section, setting.key)).cloned(),
                );
                // The game's own value where there is no line, or the value the line has already, would change nothing.
                if before
                    .as_deref()
                    .map_or_else(|| same_as_default(setting, value), |before| same_meaning(setting, before, value))
                {
                    return None;
                }
                Some((setting, before.unwrap_or_else(|| GAME_DEFAULT.to_owned()), *value, true))
            })
            .collect();
        PresetReview {
            revision: self.settings.text_stamp(),
            endpoint: self.settings.loaded_endpoint.clone(),
            rows,
        }
    }

    pub(super) fn preset_dialog(&self, index: usize, which: usize) -> Dialog {
        Dialog::ConfirmPreset {
            index,
            which,
            review: self.preset_review(which),
        }
    }

    #[cfg(test)]
    pub(super) fn apply_preset(&mut self, index: usize, which: usize) {
        self.apply_reviewed_preset(index, which, &self.preset_review(which));
    }

    pub(super) fn apply_reviewed_preset(&mut self, index: usize, which: usize, review: &PresetReview) {
        if review.empty() || !self.editable() {
            return;
        }
        if review.revision != self.settings.text_stamp()
            || review.endpoint != self.settings.loaded_endpoint
            || self
                .preset_review(which)
                .rows
                .iter()
                .map(|r| (&r.1, r.2))
                .ne(review.rows.iter().map(|r| (&r.1, r.2)))
        {
            self.engine.toast("Settings changed. Open Quick start to review the rates again.");
            return;
        }
        let edits: Vec<_> = review.rows.iter().filter(|row| row.3).map(|row| (row.0, row.2)).collect();
        if self.apply_batch(index, &edits) {
            self.engine.toast(format!("{} rates applied", preset_name(which)));
        }
    }

    /// Offers what was typed and left out of a file that something outside the app had changed.
    fn left_out_banner(&mut self, ui: &mut Ui, index: usize, endpoint: &str) {
        let Some(typed) = self.settings.left_out.get(endpoint) else {
            return;
        };
        let names: Vec<String> = typed
            .iter()
            .take(8)
            .map(|(setting, value)| format!("{} {value}", catalog::pretty(setting.key)))
            .collect();
        let more = if typed.len() > names.len() {
            format!(" and {} more", typed.len() - names.len())
        } else {
            String::new()
        };
        let text = format!(
            "{} {} not saved, as something outside this app changed the file first: {}{more}.",
            plural(typed.len(), "change"),
            if typed.len() == 1 { "was" } else { "were" },
            names.join(", ")
        );
        if banner(ui, WARN, &text, Some("Put back")) && self.editable() {
            for (setting, value) in self.settings.left_out.remove(endpoint).unwrap_or_default() {
                self.settings.drafts.remove(setting.key);
                self.change(index, setting, &value);
            }
        }
        if ui.button("Dismiss").on_hover_text("Forgets these changes").clicked() {
            self.settings.left_out.remove(endpoint);
        }
    }

    /// Saving the raw file writes all of it, so a change here would be lost. One place at a time.
    fn settings_tab(&mut self, ui: &mut Ui, index: usize) {
        for (at, file) in FILES.iter().enumerate() {
            if self.settings.dirty_file(at) {
                let joined = self.settings.work.joined[at];
                ui.horizontal_wrapped(|ui| {
                    ui.colored_label(WARN, format!("{file}   Autosave paused for this draft"));
                    if !joined && ui.button("Join draft").clicked() {
                        self.settings.work.joined[at] = true;
                        self.settings.text_changed();
                    }
                    if ui.button("Return to draft").clicked() {
                        self.settings.select_file(at);
                        self.tab = 1;
                    }
                });
            }
        }
        if self.settings.read_error.is_some() {
            // Keep search and scroll available.
            let was = std::mem::replace(&mut self.locked, true);
            self.settings.greyed_by_page = !was;
            self.settings_list(ui, index);
            self.settings.greyed_by_page = false;
            self.locked = was;
        } else {
            self.settings_list(ui, index);
        }
    }

    fn settings_list(&mut self, ui: &mut Ui, index: usize) {
        // A small window can't fit the buttons beside the search box, so they get their own row.
        let one_row = ui.available_width() >= ONE_ROW_WIDTH;
        let mut reset_scroll = false;
        ui.horizontal(|ui| {
            let room = if one_row {
                (ui.available_width() - 454.0).clamp(140.0, 280.0)
            } else {
                (ui.available_width() - 195.0).clamp(100.0, 280.0)
            };
            let focus = self.raw_shortcuts_allowed() && ui.input_mut(|i| i.consume_key(egui::Modifiers::COMMAND, egui::Key::F));
            let search = spoken(
                ui.add(
                    search_field(&mut self.settings.filter)
                        .hint_text("Search settings or effects")
                        .desired_width(room),
                ),
                "Search all settings",
            )
            .on_hover_text("Ctrl+F   Search by name, effect, file or section.");
            if focus {
                search.request_focus();
            }
            reset_scroll |= search.changed();
            reset_scroll |= tick(ui, &mut self.settings.only_changed, "Only what I changed").changed();
            if one_row {
                self.settings_buttons(ui, index);
            }
        });
        if !one_row {
            ui.horizontal(|ui| self.settings_buttons(ui, index));
        }
        let compact_dlc = ui.available_width() < 1070.;
        let previous_group = self.settings.group;
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing.x = 6.0;
            ui.label(RichText::new("Show settings for").color(MUTED));
            let play = self.settings.play;
            if chip(ui, play.is_none(), "All") {
                self.settings.play = None;
            }
            for (which, name) in [(Play::Pve, "PvE"), (Play::Pvp, "PvP")] {
                if chip(ui, play == Some(which), name) {
                    self.settings.play = if play == Some(which) { None } else { Some(which) };
                }
            }
            reset_scroll |= self.settings.play != play;
            if !shows_one_group(&self.settings.filter, self.settings.only_changed, self.settings.play)
                && ui.button("Clear filters").clicked()
            {
                self.settings.filter.clear();
                self.settings.only_changed = false;
                self.settings.play = None;
                reset_scroll = true;
            }
            if compact_dlc && shows_one_group(&self.settings.filter, self.settings.only_changed, self.settings.play) {
                // Without room for both on this line the list goes under it alone, as it says what it is.
                if ui.available_size_before_wrap().x > 250.0 {
                    ui.separator();
                    ui.colored_label(MUTED, "DLCs");
                }
                let selected = if self.settings.group >= catalog::DLC_START {
                    RichText::new(GROUPS[self.settings.group].1).color(ACCENT)
                } else {
                    RichText::new("Choose expansion")
                };
                let menu = egui::ComboBox::from_id_salt("dlc-groups")
                    .selected_text(selected)
                    .width(190.)
                    .height(360.)
                    .show_ui(ui, |ui| {
                        for (i, &(_, name)) in GROUPS.iter().enumerate().skip(catalog::DLC_START) {
                            ui.selectable_value(&mut self.settings.group, i, name);
                        }
                    });
                spoken(menu.response, "Choose DLC settings");
            }
        });
        let term = self.settings.filter.trim().to_lowercase();
        let play = self.settings.play;
        let searching = !term.is_empty() || self.settings.only_changed || play.is_some();
        if !searching {
            for groups in [0..catalog::DLC_START, catalog::DLC_START..GROUPS.len()] {
                if compact_dlc && groups.start == catalog::DLC_START {
                    break;
                }
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing.x = 5.;
                    if groups.start == catalog::DLC_START {
                        ui.colored_label(MUTED, "DLCs");
                    }
                    for i in groups {
                        if chip(ui, self.settings.group == i, GROUPS[i].1) && self.settings.group != i {
                            self.settings.group = i;
                        }
                    }
                });
            }
        }
        if previous_group != self.settings.group {
            self.settings.drafts.clear();
            reset_scroll = true;
        }
        let group = GROUPS[self.settings.group].0;
        if !searching && group == "creatures" {
            ui.horizontal_wrapped(|ui| {
                ui.label(
                    RichText::new("Per-level stats for creatures are on the Game data tab, where each stat has its own row.").color(MUTED),
                );
                if ui.button("Open dino stats").clicked() {
                    self.tab = 2;
                    self.settings.editors.show_dino_stats();
                }
            });
        }
        if self.settings.only_changed {
            self.settings.differing();
        }
        self.settings.check_stored();
        // Matching reads every setting's name, so it is worked out again only when the words change.
        if !term.is_empty() && self.settings.search_cache.as_ref().is_none_or(|(words, _)| *words != term) {
            let hits = catalog::all().iter().map(|setting| setting.matches_search(&term)).collect();
            self.settings.search_cache = Some((term.clone(), hits));
        }
        let mut scroll = egui::ScrollArea::vertical()
            .id_salt(("settings-list", group, searching))
            .auto_shrink(false);
        if reset_scroll {
            scroll = scroll.vertical_scroll_offset(0.0);
        }
        scroll.show(ui, |ui| {
            let mut found: Vec<&'static Setting> = Vec::new();
            let only_changed = self.settings.only_changed;
            let differing = self.settings.changed_cache.as_ref().map_or(&[][..], |(_, flags)| flags.as_slice());
            let hits = self.settings.search_cache.as_ref().map_or(&[][..], |(_, hits)| hits.as_slice());
            for (position, setting) in catalog::all().iter().enumerate() {
                let keep = if searching {
                    let matches = term.is_empty() || hits.get(position).copied().unwrap_or(false);
                    matches
                        && play.is_none_or(|p| catalog::suits(setting, p))
                        && (!only_changed || differing.get(position).copied().unwrap_or(true))
                } else {
                    setting.group == group
                };
                if keep {
                    found.push(setting);
                }
            }
            if searching && !found.is_empty() {
                let note = match play {
                    Some(Play::Pve) => " for PvE across all groups",
                    Some(Play::Pvp) => " for PvP across all groups",
                    None => " across all groups",
                };
                ui.colored_label(MUTED, format!("{}{note}", plural(found.len(), "setting")));
            }
            for block in found.chunk_by(|a, b| a.title == b.title) {
                card(ui, |ui| {
                    card_title(ui, block[0].title);
                    if block[0].group == "dragontopia" {
                        let note = match block[0].key {
                            "ElementalIslandShutdownDurationMultiplier" | "ElementalIslandShutdownFrequencyMultiplier" => {
                                "GameUserSettings.ini    Leave both at Game default for the normal schedule. Duration 0 keeps the island dangerous all the time. Frequency 0 keeps it safe."
                            }
                            "LimitSkyPlatformGeneratorsPerTribe" => "Game.ini    Leave at Game default to use the game’s limit.",
                            _ => "Game.ini    Set how many can be active at once. Leave at Game default to use the game’s limits.",
                        };
                        ui.colored_label(MUTED, note);
                    } else if let Some((flag, notes)) = needed_flag(block[0].key) {
                        let on = self
                            .engine
                            .server(index)
                            .is_some_and(|server| super::launch_options::flag_on(&server.extra_args, flag));
                        ui.horizontal_wrapped(|ui| {
                            ui.colored_label(MUTED, notes[usize::from(on)]);
                            if ui.button("Open Launch options").clicked() {
                                self.open_page(super::Page::Launch);
                            }
                        });
                    } else if catalog::is_dlc(block[0].group) {
                        let first = block[0];
                        let (_, name) = GROUPS.iter().find(|(id, _)| *id == first.group).unwrap();
                        let note = match first.key {
                            "ValgueroMemorialEntries" => "Separate names with semicolons, like Ada;Sam;",
                            "WorldBossKingKaijuSpawnTime" => "Use a 24-hour time, like 19:00:00.",
                            "HexagonRewardMultiplier" | "MaxHexagonsToAward" | "MaxHexagonsPerCharacter" | "bDisableGenesisMissions" => {
                                "From the DevKit. Verify support on your ASA server before relying on these values."
                            }
                            "NumGachasPerTribeForPenalty" => "Use -1 for the Gacha count to turn off the penalty.",
                            "MaxActiveOutposts" => "Leave counts unset to use the server’s limits.",
                            "LimitReplicatorsPerSaddle" => "Use -1 for unlimited counts.",
                            _ => name,
                        };
                        ui.colored_label(MUTED, format!("{}    {note}", first.file));
                    }
                    ui.spacing_mut().item_spacing.y = 0.0;
                    // Only rows inside the scroll viewport are laid out; off-screen rows reserve their fixed
                    // height so scrolling skips widget construction and per-row string allocations.
                    let clip = ui.clip_rect();
                    let width = ui.available_width();
                    for (i, setting) in block.iter().enumerate() {
                        let top = ui.cursor().top();
                        let active = self.settings.drafts.contains_key(setting.key);
                        if !active && (top + SETTING_ROW < clip.top() || top > clip.bottom()) {
                            ui.allocate_space(egui::Vec2::new(width, SETTING_ROW));
                            continue;
                        }
                        if i > 0 {
                            ui.painter().hline(ui.max_rect().x_range(), top, egui::Stroke::new(1.0, LINE));
                        }
                        ui.push_id(setting.key, |ui| self.setting_row(ui, index, setting));
                    }
                });
            }
            if found.is_empty() {
                ui.colored_label(MUTED, "No settings match. Try a name, effect or file, or clear the filters above.");
            }
        });
    }

    fn raw_find(&mut self, ui: &mut Ui) {
        let reverse = ui.input_mut(|i| i.consume_key(egui::Modifiers::SHIFT, egui::Key::F3));
        let forward = ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::F3));
        ui.horizontal_wrapped(|ui| {
            let state = &mut self.settings;
            let focus = ui.input_mut(|i| i.consume_key(egui::Modifiers::COMMAND, egui::Key::F));
            let width = (ui.available_width() - 465.0).clamp(135.0, 240.0);
            let input = ui
                .add(search_field(&mut state.find).hint_text("Find in this file").desired_width(width))
                .on_hover_text("Ctrl+F to search. Enter goes forward and Shift+Enter goes back.");
            if std::mem::take(&mut state.refocus_find) || focus {
                input.request_focus();
            }
            let case = tick(ui, &mut state.match_case, "Match case");
            let word = tick(ui, &mut state.whole_word, "Whole word");
            if input.changed() || case.changed() || word.changed() {
                state.reset_find();
            }
            let enter = input.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
            let ready = !state.find.is_empty();
            let previous = ui
                .add_enabled(ready, egui::Button::new("Previous"))
                .on_hover_text("Shift+Enter")
                .on_disabled_hover_text("Enter text to find");
            let next = ui
                .add_enabled(ready, egui::Button::new("Next"))
                .on_hover_text("Enter")
                .on_disabled_hover_text("Enter text to find");
            if ready && (previous.clicked() || next.clicked() || enter || reverse || forward) {
                state.find_match(previous.clicked() || reverse || (enter && ui.input(|i| i.modifiers.shift)));
                state.refocus_find = true;
            }
            if let Some(starts) = &state.matches {
                if starts.is_empty() {
                    ui.colored_label(WARN, "No matches");
                } else {
                    ui.colored_label(MUTED, format!("{} of {}", state.match_index, starts.len()));
                }
            }
        });
    }

    /// Changes saved there come back through the check for edits made outside this app.
    fn open_in_editor(&self, file: &std::path::Path) {
        if !file.is_file() {
            self.engine
                .toast("This file doesn't exist yet. Start the server once, or save it here first.");
            return;
        }
        let (mode, program, arguments) = {
            let config = self.engine.config();
            (config.editor_mode, config.editor_path.clone(), config.editor_args.clone())
        };
        let started = if mode == 1 {
            crate::desktop::try_open_path(file)
        } else if program.trim().is_empty() {
            self.engine.toast("Choose an editor under App settings first");
            return;
        } else {
            crate::settings_file::open_in_editor(program.trim(), &arguments, file)
        };
        if let Err(error) = started {
            self.engine.toast(format!("Could not open the editor: {error}"));
        }
    }

    fn raw_shortcuts_allowed(&self) -> bool {
        self.dialog.is_none()
            && self.quick_nav.is_none()
            && self.wizard.is_none()
            && self.backups.pending_for.is_none()
            && self.backups.pending_open.is_none()
            && !self.popup_open
    }

    fn raw_tab(&mut self, ui: &mut Ui, index: usize, server: &Server) {
        let running = self.engine.state_of(index) != Some(State::Stopped);
        let has_folder = !server.folder.trim().is_empty();
        let folder_hint = "Choose an install folder on Overview first";
        // A file that couldn't be read can't be saved, so typing there could only be thrown away.
        let locked = self.locked || self.settings.read_error.is_some();
        let compact = ui.available_width() < 920. && has_folder;
        let (at, file, locked) = ui
            .horizontal_wrapped(|ui| {
                for (at, file) in FILES.iter().enumerate() {
                    let label = if self.settings.dirty_file(at) {
                        format!("{file}   Draft")
                    } else if server.pending_files.iter().any(|p| p[0] == *file) || server.pending_ini.iter().any(|p| p[0] == *file) {
                        format!("{file}   Waiting")
                    } else {
                        file.to_string()
                    };
                    if chip(ui, self.settings.raw_file == at, &label) {
                        self.settings.select_file(at);
                    }
                }
                let at = self.settings.raw_file;
                let file = FILES[at];
                let tools = |ui: &mut Ui| {
                    if icon_button_if(ui, has_folder, icon::FOLDER, "Open folder", Look::Plain)
                        .on_disabled_hover_text(folder_hint)
                        .clicked()
                    {
                        self.open_folder(&server.ini_dir().to_string_lossy());
                    }
                    if ActionIcon::Edit
                        .button(ui, has_folder && !self.settings.dirty_file(at), "Open in my editor")
                        .on_hover_text("Choose your editor under App settings")
                        .on_disabled_hover_text(if has_folder {
                            "Save or discard this draft first"
                        } else {
                            folder_hint
                        })
                        .clicked()
                    {
                        self.open_in_editor(&server.ini_dir().join(file));
                    }
                };
                if compact {
                    ui.menu_button("File", tools);
                } else {
                    tools(ui);
                }
                let mut lock = server.lock_ini;
                let hint = "Keep the game from replacing these files while running. They unlock on stop. Applies at next start.";
                let why = self.client_field_refusal("lock_ini");
                let tick = tick_if(ui, !locked && why.is_none(), &mut lock, "Lock files while running").on_hover_text(hint);
                if super::client::explained(tick, why.as_deref()).changed() {
                    self.edit(index, |s| {
                        s.lock_ini = lock;
                        true
                    });
                }
                let locked = locked || (file == "Game.ini" && self.settings.editors.dirty());
                let shortcut = self.raw_shortcuts_allowed() && ui.input_mut(|i| i.consume_key(egui::Modifiers::COMMAND, egui::Key::S));
                let can_save = self.settings.raw_dirty && !locked && self.settings.work.review.is_none();
                let overwrite = can_save && self.settings.raw_outside;
                let empty = self.settings.raw_text.is_empty();
                let save_label = if running { "Save for next start" } else { "Save" };
                let pressed = if overwrite {
                    second_click(ui, ("overwrite-raw", at), "Save", "Overwrite the file")
                } else if can_save && empty {
                    second_click(ui, ("empty-raw", at), "Save empty file", "Clear entire file")
                } else {
                    ui.add_enabled(can_save, styled(save_label, Look::Primary))
                        .on_hover_text("Ctrl+S")
                        .clicked()
                        || (can_save && shortcut)
                };
                if pressed {
                    self.save_raw(index, server, running);
                }
                if overwrite && self.settings.work.review.is_none() && ui.button("Review changes").clicked() {
                    self.start_review(ui.ctx(), server);
                }
                if self.settings.work.other.is_some()
                    && can_save
                    && !overwrite
                    && !empty
                    && !self.settings.work.other.as_ref().is_some_and(|d| d.outside || d.text.is_empty())
                    && !self.settings.editors.dirty()
                    && ui.button("Save all").clicked()
                    && self.save_raw(index, server, running)
                {
                    self.settings.select_file(1 - at);
                    if !self.settings.raw_outside && self.save_raw(index, server, running) {
                        self.settings.select_file(at);
                    }
                }
                if self.settings.raw_dirty && second_click(ui, ("discard-raw", at), "Discard edits", "Discard them") {
                    self.settings.discard_raw_edits();
                }
                if running
                    && ui
                        .add_enabled(
                            can_save && !overwrite && !empty && self.settings.work.other.is_none(),
                            egui::Button::new("Save and restart"),
                        )
                        .clicked()
                    && self.save_raw(index, server, true)
                {
                    self.dialog = Some(Dialog::stop(Some(index), true));
                }
                if locked {
                    ui.colored_label(
                        WARN,
                        if file == "Game.ini" && self.settings.editors.dirty() {
                            "Read-only   Finish Game data edits first"
                        } else {
                            "Read-only"
                        },
                    );
                } else if self.settings.raw_outside {
                    ui.colored_label(BAD, "Conflict   File changed on disk");
                } else if self.settings.raw_dirty {
                    ui.colored_label(WARN, "Unsaved changes   Memory only");
                } else if let Some(status) = self.settings.work.status[at] {
                    ui.colored_label(GOOD, status);
                }
                (at, file, locked)
            })
            .inner;
        if !has_folder && self.settings.raw_text.is_empty() {
            ui.colored_label(MUTED, "Set up the server folder to read this file.");
        } else if self.settings.work.review.is_some() {
            // The draft can't change under an open review.
            self.review_panel(ui, index, server, running, locked);
        } else if self.raw_editor(ui, index, file, locked, Some(server)) {
            self.settings.raw_dirty = self.settings.text.get(file) != Some(&self.settings.raw_text)
                || self.settings.raw_outside
                || self.settings.staged[at].is_some();
            if !self.settings.raw_dirty {
                self.settings.work.joined[at] = false;
            }
            self.settings.text_changed();
        }
    }

    fn save_raw(&mut self, index: usize, server: &Server, running: bool) -> bool {
        let at = self.settings.raw_file;
        let file = FILES[at];
        if !self.settings.raw_dirty {
            return true;
        }
        if !self.settings.raw_text.is_empty() {
            if let Err(why) = crate::settings_file::check_ini(file, &self.settings.raw_text) {
                self.engine.toast_error(why);
                return false;
            }
        }
        if self.on_client() || self.locked {
            return false;
        }
        self.finish_name_edits(None, true);
        let engine = self.engine.clone();
        let turn = engine.files_turn();
        let outside = self.settings.raw_outside;
        self.finish_write();
        if self.settings.loaded_endpoint.as_deref() != Some(server.endpoint.as_str())
            || engine
                .server(index)
                .is_none_or(|s| s.endpoint != server.endpoint || s.folder != server.folder)
            || (!outside && self.settings.raw_outside)
        {
            self.engine.toast_error("The file or server changed. Reopen the review.");
            return false;
        }
        if outside {
            let current = match crate::ini_guard::read(server, file) {
                Ok(bytes) => bytes.as_deref().map(crate::host::sha256_hex),
                Err(why) => {
                    engine.toast_error(format!("Could not check {file} before saving. {why}"));
                    return false;
                }
            };
            if current != self.settings.revisions[at] {
                if current.is_none() {
                    // No disk text to merge. Allow an explicit recreation only while it stays absent.
                    self.settings.revisions[at] = None;
                    engine.toast_error(format!("{file} was deleted. Save again to recreate it from your draft."));
                } else {
                    engine.toast_error(format!("{file} changed again. Review the new changes before saving."));
                }
                return false;
            }
        }
        let kept = if self.settings.raw_outside {
            Some(keep_outside_copy(&server.ini_dir().join(file)))
        } else {
            None
        };
        if let Some(Err(error)) = &kept {
            self.engine
                .toast_error(format!("{file} was not overwritten. The outside copy could not be kept: {error}"));
            return false;
        }
        let previous = self.settings.text.get(file).cloned();
        let (text, told) = self.keep_waiting(index, file, self.settings.raw_text.clone());
        self.settings.replace_file(file, text);
        if !self.write_settings_now(Some((file, true)), &turn) {
            if let Some(base) = previous {
                self.settings.text.insert(file, base);
                self.settings.text_changed();
            }
            self.settings.work.status[at] = Some("Save failed");
            return false;
        }
        self.settings.raw_dirty = false;
        self.settings.work.joined[at] = false;
        if self.settings.raw_text != self.settings.text[file] {
            self.settings.raw_text.clone_from(&self.settings.text[file]);
            self.settings.work.drop_undo(at);
            self.settings.reset_find();
        }
        let message = if running { "Waiting for next start" } else { "Saved to disk" };
        self.settings.work.status[at] = Some(message);
        let note = if matches!(kept, Some(Ok(Some(_)))) {
            format!("   Outside copy kept locally and may contain passwords ({} retained)", COPIES_KEPT)
        } else {
            String::new()
        };
        self.engine.toast(format!("{file}   {message}{note}"));
        told.into_iter().for_each(|note| self.engine.toast(note));
        true
    }

    /// Writes only the picked settings into the other servers' copy of the same file, as a
    /// running server rewrites its files on exit, so only stopped servers are written.
    fn copy_picked(&mut self, file: &'static str, picked: &[ini::Entry], targets: &[usize]) {
        if self.locked {
            return;
        }
        let count = plural(picked.len(), "setting");
        let mut installs: Vec<String> = Vec::new();
        for &to in targets {
            let Some(target) = self.engine.server(to) else { continue };
            if !self.engine.has_folder(&target) {
                continue;
            }
            // Servers on one install share the file, so one job writes it for all of them. Compared without the disk.
            let same = |other: &String| {
                let (a, b) = (std::path::Path::new(other), std::path::Path::new(&target.folder));
                crate::engine::contains_folder(a, b) && crate::engine::contains_folder(b, a)
            };
            if installs.iter().any(same) {
                continue;
            }
            installs.push(target.folder.clone());
            let (picked, count) = (picked.to_vec(), count.clone());
            // Held as busy while the file is written, so it can't start halfway through, and off this thread
            // as the folder can be on a slow drive.
            self.engine.run_busy(to, "Copying settings", move |engine| {
                let path = target.ini_dir().join(file);
                if !path.is_file() {
                    return Err(format!("{} was skipped, as it has no {file} yet", target.name));
                }
                // Servers running from the same install read this file too.
                // Given back when dropped, even if the copy panics.
                let sharing = engine.hold_sharing_until_dropped(to)?;
                {
                    let config = engine.config();
                    for index in std::iter::once(to).chain(sharing.iter().copied()) {
                        let server = config.servers.get(index).ok_or("The list of servers changed. Try again.")?;
                        if server.ini_guards.contains_key(file) {
                            return Err(format!(
                                "Apply or discard the waiting {file} edit on {} before copying settings.",
                                server.name
                            ));
                        }
                    }
                }
                let written = ini::read_text(&path).and_then(|text| write_like_original(&path, &ini::copy_into(&text, &picked)));
                // Something saved while one of them ran could still be waiting, and would undo this at its next start.
                let mut changed = false;
                for index in std::iter::once(to).chain(sharing.iter().copied()).filter(|_| written.is_ok()) {
                    changed |= engine.config().servers.get_mut(index).is_some_and(|s| {
                        let waiting = s.pending_ini.len();
                        let covers = |p: &[String; 4]| {
                            picked
                                .iter()
                                .any(|e| !e.list && e.section.eq_ignore_ascii_case(&p[1]) && e.key.eq_ignore_ascii_case(&p[2]))
                        };
                        s.retain_pending_ini(|p| p[0] != file || !covers(p));
                        let mut changed = s.pending_ini.len() != waiting;
                        for pending in s.pending_files.iter_mut().filter(|p| p[0] == file) {
                            pending[1] = ini::copy_into(&pending[1], &picked);
                            changed = true;
                        }
                        changed
                    });
                }
                let shared = sharing.len();
                drop(sharing);
                written.map_err(|error| format!("Couldn't copy settings to {}: {error}", target.name))?;
                if changed {
                    engine.save();
                }
                let others = if shared == 0 {
                    String::new()
                } else {
                    format!(" and {} on the same install", plural(shared, "other server"))
                };
                Ok(format!("Copied {count} to {}{others}", target.name))
            });
        }
    }

    fn pick_section(&mut self, ui: &mut Ui, others: &[CopyServer]) {
        let file = FILES[self.settings.pick_file.min(1)];
        // The whole text, not its length, so an edit that keeps the length or another server's file is seen.
        // Keys the user marked as repeating under App settings count as lists here, so every line is offered. The
        // set is part of what the list is built from, so changing it builds the list again.
        let repeatable = self.engine.config().repeatable_settings.clone();
        let stamp = {
            use std::hash::{Hash, Hasher};
            let mut hasher = std::collections::hash_map::DefaultHasher::new();
            (self.settings.text_stamp(), &repeatable).hash(&mut hasher);
            hasher.finish()
        };
        if self
            .settings
            .pick_cache
            .as_ref()
            .is_none_or(|c| (c.file, c.stamp) != (self.settings.pick_file, stamp))
        {
            let found: Vec<_> = ini::entries_with(self.settings.text.get(file).map_or("", String::as_str), &repeatable)
                .into_iter()
                .map(|entry| {
                    let lower = entry.key.to_lowercase();
                    {
                        let section = entry.section.clone();
                        (entry, (section, lower))
                    }
                })
                .collect();
            if !self.settings.picked.is_empty() {
                let available: HashSet<_> = found.iter().map(|(_, id)| id).collect();
                self.settings.picked.retain(|id| available.contains(id));
            }
            self.settings.pick_cache = Some(PickCache {
                file: self.settings.pick_file,
                stamp,
                entries: found,
                filter: None,
                groups: Vec::new(),
            });
        }
        let Some(mut cache) = self.settings.pick_cache.take() else {
            return;
        };
        let mut start = false;
        section(ui, "Copy chosen settings", "Tick settings from one file and the servers to give them to. Only those settings are written. The rest of each file stays as it is.", |ui| {
            if others.is_empty() {
                ui.label(RichText::new("Add another server to use this.").color(MUTED));
                return;
            }
            let mut reset_scroll = false;
            ui.horizontal_wrapped(|ui| {
                for (i, name) in FILES.iter().enumerate() {
                    if chip(ui, self.settings.pick_file == i, name) && self.settings.pick_file != i {
                        self.settings.pick_file = i;
                        self.settings.picked.clear();
                    }
                }
                reset_scroll = ui.add(egui::TextEdit::singleline(&mut self.settings.pick_filter).hint_text("Search sections and settings").desired_width(216.0)).changed();
                if !self.settings.pick_filter.is_empty() && ui.button("Clear search").clicked() {
                    self.settings.pick_filter.clear();
                    reset_scroll = true;
                }
            });
            if self.settings.pick_file != cache.file {
                ui.ctx().request_repaint();
                return;
            }
            cache.filter(self.settings.pick_filter.trim().to_lowercase());
            let sections = &cache.groups;
            let found = &cache.entries;
            if sections.is_empty() {
                if found.is_empty() {
                    ui.colored_label(MUTED, "This file has no settings to copy. Try the other file.");
                    return;
                }
                ui.colored_label(MUTED, "No settings match your search. Clear the search to see all settings.");
            }
            let filtered = !self.settings.pick_filter.trim().is_empty();
            let mut list_area = egui::ScrollArea::vertical().id_salt(("pick-settings", file)).max_height(320.0).min_scrolled_height(240.0).auto_shrink([false, true]);
            if reset_scroll {
                list_area = list_area.vertical_scroll_offset(0.0);
            }
            list_area.show(ui, |ui| {
                let clip = ui.clip_rect();
                let row_h = ui.spacing().interact_size.y.max(ui.text_style_height(&egui::TextStyle::Body).ceil());
                let spacing = ui.spacing().item_spacing.y;
                for (name, list) in sections {
                    egui::CollapsingHeader::new(name.as_str()).id_salt(("pick-section", file, name, filtered))
                        .default_open(filtered || sections.len() == 1).show(ui, |ui| {
                        ui.horizontal(|ui| {
                            let ids = |&index:&usize| found[index].1.clone();
                            if ui.button(if filtered { "Select matches" } else { "Select section" }).clicked() {
                                self.settings.picked.extend(list.iter().map(ids));
                            }
                            if ui.button(if filtered { "Clear matches" } else { "Clear section" }).clicked() {
                                list.iter().map(ids).for_each(|id| { self.settings.picked.remove(&id); });
                            }
                        });
                        let width = ui.available_width();
                        for &i in list {let (e,id)=&found[i];
                            let top = ui.cursor().top();
                            if top + row_h + spacing < clip.top() || top > clip.bottom() {
                                ui.allocate_space(egui::Vec2::new(width, row_h));
                                continue;
                            }
                            let mut on=self.settings.picked.contains(id);
                            let label: std::borrow::Cow<'_, str> = if e.list {
                                std::borrow::Cow::Owned(format!("{} ({})", e.key, plural(e.lines.len(), "line")))
                            } else {
                                std::borrow::Cow::Borrowed(&e.key)
                            };
                            if ui.push_id(id, |ui| {ui.style_mut().wrap_mode=Some(egui::TextWrapMode::Truncate);ui.spacing_mut().interact_size.y=row_h;tick(ui,&mut on,label.as_ref()).on_hover_text(label.as_ref())}).inner.changed() {
                                let id=id.clone();
                                if on { self.settings.picked.insert(id) } else { self.settings.picked.remove(&id) };
                            }
                        }
                    });
                }
            });
            ui.add_space(6.0);
            if self.settings.picked.is_empty() {
                ui.colored_label(MUTED, "Select settings above, then choose the destination servers.");
            } else {
                ui.horizontal_wrapped(|ui| {
                    ui.label(format!("{} selected", plural(self.settings.picked.len(), "setting")));
                    if filtered {
                        ui.colored_label(WARN, "Selections outside the search are included.");
                    }
                    if ui.button("Clear selection").clicked() {
                        self.settings.picked.clear();
                    }
                });
            }
            for other in others {
                let mut on = other.can_receive() && self.settings.pick_targets.contains(&other.index);
                let hint = if !other.configured { "Choose an install folder for this server first" } else { "Stop the server first. A running server writes over these files when it shuts down." };
                if tick_if(ui, other.can_receive(), &mut on, &other.name).on_disabled_hover_text(hint).changed() {
                    if on { self.settings.pick_targets.insert(other.index) } else { self.settings.pick_targets.remove(&other.index) };
                }
            }
            let ready = !self.locked && !self.settings.picked.is_empty() && others.iter().any(|s| s.can_receive() && self.settings.pick_targets.contains(&s.index));
            let why_not = if self.locked { "Unlock to change this" } else if self.settings.picked.is_empty() { "Tick at least one setting first" } else { "Tick a server that is stopped first" };
            if ui.add_enabled(ready, styled("Copy chosen settings", Look::Primary)).on_disabled_hover_text(why_not).clicked() {
                start = true;
            }
        });
        if start {
            // Read again, as the cached list may be older than the text.
            let repeatable = self.engine.config().repeatable_settings.clone();
            let fresh = ini::entries_with(self.settings.text.get(file).map_or("", String::as_str), &repeatable);
            let picked: Vec<ini::Entry> = fresh
                .into_iter()
                .filter(|e| self.settings.picked.contains(&(e.section.clone(), e.key.to_lowercase())))
                .collect();
            let targets: Vec<usize> = others
                .iter()
                .filter(|s| s.can_receive() && self.settings.pick_targets.contains(&s.index))
                .map(|s| s.index)
                .collect();
            self.copy_picked(file, &picked, &targets);
        }
        self.settings.pick_cache = Some(cache);
    }

    /// Adding a setting the app doesn't list, and sending every file back to a new server's.
    fn advanced_tab(&mut self, ui: &mut Ui, index: usize, server: &Server) {
        // Engine::has_folder also sends a toast. Painting this tab must never enqueue one per frame.
        let has_folder = !server.folder.trim().is_empty();
        if self.settings.raw_unsaved() {
            banner(ui, WARN, RAW_EDITS_WARNING, None);
        }
        let usable = has_folder && !self.settings.raw_unsaved() && self.settings.read_error.is_none();
        let locked = self.locked;
        let file = FILES[self.settings.add_file.min(1)];
        if !self.settings.add_started {
            self.settings.add_started = true;
            self.settings.add_section = usual_section(file).to_string();
        }
        let mut add_now = false;
        let mut remove_now = None;
        section(ui, "Add a setting", "For a setting this app doesn't list. It is written to the file exactly as you type it, so check the spelling. It takes effect after a restart.", |ui| {
            let stack_picker = ui.available_width() < 660.0;
            form(ui, "add-setting", |ui| {
                field(ui, "File", "Which settings file gets the setting.", |ui| {
                    ui.horizontal(|ui| {
                        for (i, name) in FILES.iter().enumerate() {
                            if chip(ui, self.settings.add_file == i, name) && self.settings.add_file != i {
                                let was_usual = tidy_section(&self.settings.add_section).is_empty() || tidy_section(&self.settings.add_section).eq_ignore_ascii_case(usual_section(file));
                                self.settings.add_file = i;
                                if was_usual {
                                    self.settings.add_section = usual_section(FILES[i]).to_string();
                                }
                            }
                        }
                    });
                });
                field(ui, "Section", "The name in square brackets above the setting, without the brackets. A section the file doesn't have yet is added.", |ui| {
                    let pick = |ui: &mut Ui| {
                        let file = FILES[self.settings.add_file.min(1)];
                        ui.add(egui::TextEdit::singleline(&mut self.settings.add_section).hint_text(usual_section(file)).desired_width(280.0))
                            .on_hover_text(&self.settings.add_section);
                        egui::ComboBox::from_id_salt("add-section").selected_text("Sections in this file").show_ui(ui, |ui| {
                            // Only built while the list is open, as reading the sections goes through the whole file.
                            let mut known = vec![usual_section(file).to_string()];
                            for name in ini::sections(self.settings.text.get(file).map_or("", String::as_str)) {
                                if !known.iter().any(|n| n.eq_ignore_ascii_case(&name)) {
                                    known.push(name);
                                }
                            }
                            for name in &known {
                                if ui.selectable_label(false, name).clicked() {
                                    self.settings.add_section.clone_from(name);
                                }
                            }
                        });
                    };
                    if stack_picker {
                        ui.vertical(pick);
                    } else {
                        ui.horizontal(pick);
                    }
                });
                field(ui, "Setting name", "As the game spells it, with no spaces. For example MyNewSetting.", |ui| {
                    ui.add(egui::TextEdit::singleline(&mut self.settings.add_key).hint_text("Name before the equals sign").desired_width(280.0));
                });
                field(ui, "Value", "What to give it. A line in brackets, such as an override, is added beside the file's other lines of that name.", |ui| {
                    let key = self.settings.add_key.trim();
                    let secret = ini::hidden_setting(key, &self.settings.add_value) || crate::settings_file::is_secret(key, "");
                    ui.add(egui::TextEdit::singleline(&mut self.settings.add_value).password(secret).hint_text("Value after the equals sign").desired_width(280.0));
                });
            });
            // Use the values from this frame, including any change to the file picker.
            let file = FILES[self.settings.add_file.min(1)];
            let section_name = tidy_section(&self.settings.add_section);
            let key = self.settings.add_key.trim();
            let value = self.settings.add_value.trim();
            let check = ini::check_new(&section_name, key, value);
            let typed = !key.is_empty() || !value.is_empty();
            let stamp = self.settings.text_stamp();
            let found = if key.is_empty() {
                0
            } else if let Some((_, _, _, _, count)) = self.settings.add_existing.as_ref().filter(|(revision, name, section, setting, _)| {
                *revision == stamp && *name == file && *section == section_name && setting == key
            }) {
                *count
            } else {
                let count = ini::count_key(self.settings.text.get(file).map_or("", String::as_str), &section_name, key);
                self.settings.add_existing = Some((stamp, file, section_name.clone(), key.to_owned(), count));
                count
            };
            if let (Err(why), true) = (&check, typed) {
                ui.label(RichText::new(*why).color(WARN));
            }
            if !key.is_empty() {
                if let Some(setting) = catalog::find(file, &section_name, key) {
                    ui.colored_label(MUTED, setting_provenance_line(setting))
                        .on_hover_ui(|ui| setting_tip(ui, setting));
                    if !value.is_empty() && !document::valid(setting, value) {
                        ui.colored_label(WARN, format!("Undocumented value for {}. {}", setting.key, setting.input_error()));
                    }
                } else if catalog::DINO_STAT_KEYS.iter().any(|k| key.starts_with(k)) {
                    ui.colored_label(MUTED, "Managed in Game data (Dino stats).");
                } else {
                    ui.colored_label(MUTED, format!("Undocumented setting   {}", unknown_provenance_line()))
                        .on_hover_ui(|ui| unknown_setting_reference(ui, file, &section_name, key));
                }
            }
            ui.horizontal_wrapped(|ui| {
                let why_not = match (&check, usable) {
                    _ if !has_folder => "Choose an install folder on Overview first",
                    _ if locked => "Unlock to change this",
                    (_, false) => "Save or discard your Raw files edits first, or fix the file that couldn't be read",
                    (Err(why), true) => *why,
                    (Ok(()), true) => "",
                };
                add_now = ui.add_enabled(check.is_ok() && usable && !locked, styled("Add setting", Look::Primary)).on_disabled_hover_text(why_not).clicked();
                if found > 0 {
                    ui.label(RichText::new(format!("{} with this name {} in the file.", plural(found, "line"), if found == 1 { "is" } else { "are" })).color(MUTED));
                    let again = if found == 1 { "Yes, remove it".to_string() } else { format!("Yes, remove all {found}") };
                    let target = ("remove-typed-setting", file, &section_name, key, stamp);
                    if usable {
                        if locked {
                            ui.add_enabled(false, egui::Button::new("Remove it from the file"))
                                .on_disabled_hover_text("Unlock to change this");
                        } else if second_click(ui, target, "Remove it from the file", &again) {
                            remove_now = Some((file, section_name.clone(), key.to_owned()));
                        }
                    }
                }
            });
        });
        let stopped = self.engine.state_of(index) == Some(State::Stopped);
        let ready = stopped && usable && !locked;
        let mut reset_now = false;
        section(ui, "Reset all settings files", "Backs up Game.ini and GameUserSettings.ini, then resets both files to their defaults. Your server name, ports, passwords and mods return on the next start. All other custom settings are removed.", |ui| {
            if !stopped {
                ui.label(RichText::new("Stop the server first. A running server writes over these files when it shuts down.").color(MUTED));
            }
            ui.add_enabled_ui(ready, |ui| {
                if ready {
                    reset_now = second_click(ui, "reset-all-files", "Reset all settings files", "Yes, reset both files");
                } else {
                    let why = if !stopped {
                        "Stop the server first"
                    } else if !has_folder {
                        "This server has no folder yet"
                    } else if locked {
                        "Unlock to change this"
                    } else {
                        "Save or discard your Raw files edits first, or fix the file that couldn't be read"
                    };
                    ui.add_enabled(false, egui::Button::new("Reset all settings files")).on_disabled_hover_text(why);
                }
            });
        });
        if add_now {
            self.add_custom(index);
        }
        if let Some((file, section_name, key)) = remove_now {
            self.remove_from_file(index, file, &section_name, &key);
        }
        if reset_now {
            self.reset_everything(index, server);
        }
    }

    fn share_tab(&mut self, ui: &mut Ui, index: usize, needs_folder: bool) {
        let others: Vec<_> = {
            let config = self.engine.config();
            let live = self.engine.live();
            config
                .servers
                .iter()
                .enumerate()
                .filter(|(i, _)| *i != index)
                .map(|(i, s)| CopyServer {
                    index: i,
                    name: s.name.clone(),
                    stopped: live.get(i).is_some_and(|l| l.state == State::Stopped),
                    configured: !s.folder.trim().is_empty(),
                })
                .collect()
        };
        section(
            ui,
            "Copy between servers",
            "Stop the server receiving the copy first. Each server keeps its own ports, name and passwords.",
            |ui| {
                if others.is_empty() {
                    ui.label(RichText::new("Add another server to use this.").color(MUTED));
                } else {
                    let why = if needs_folder {
                        "Choose an install folder on Overview first"
                    } else {
                        "Unlock to change this"
                    };
                    let button = ui.add_enabled(!self.locked, egui::Button::new(super::menus::COPY_GAME_SETTINGS).wrap());
                    if button.on_disabled_hover_text(why).clicked() {
                        self.ask_copy_game_settings(index);
                    }
                }
                // A copy goes to a stopped server only, as a running one writes over its files when it shuts down.
                let stopped = |at: usize| self.engine.state_of(at) == Some(State::Stopped);
                let why = |to_stopped: bool, configured: bool| {
                    if needs_folder || !configured {
                        "Choose an install folder for both servers before copying"
                    } else if self.locked {
                        "Unlock to change this"
                    } else if to_stopped {
                        ""
                    } else {
                        "Stop the server first. A running server writes over these files when it shuts down."
                    }
                };
                let here = stopped(index);
                for other in &others {
                    let name = &other.name;
                    ui.horizontal_wrapped(|ui| {
                        if ui
                            .add_enabled(
                                !self.locked && other.configured && here,
                                egui::Button::new(format!("Copy from {name}")).wrap(),
                            )
                            .on_hover_text(format!("Replace the current server's settings with those from {name}"))
                            .on_disabled_hover_text(why(here, other.configured))
                            .clicked()
                        {
                            self.dialog = Some(Dialog::CopySettings {
                                from: other.index,
                                to: index,
                            });
                        }
                    });
                }
            },
        );
        if !needs_folder && self.settings.read_error.is_none() {
            self.pick_section(ui, &others);
        }
        section(
            ui,
            "Import a settings file",
            "Choose Game.ini or GameUserSettings.ini from another server. Review the changes before replacing the file. This server keeps its own name, passwords and ports.",
            |ui| {
                let readable = self.settings.read_error.is_none();
                if self.settings.chosen_ini.is_some() {
                    ui.label("Checking the selected file…");
                }
                if ui
                    .add_enabled(readable && !self.locked, egui::Button::new("Choose an INI file…"))
                    .on_disabled_hover_text(if needs_folder {
                        "Choose an install folder on Overview first"
                    } else if self.locked {
                        "Unlock to change this"
                    } else {
                        "This server's settings couldn't be read"
                    })
                    .clicked()
                {
                    // Keyed by the server's permanent id: an index goes to whichever server holds it when the choice comes back.
                    let endpoint = self.engine.server(index).map(|s| s.endpoint).unwrap_or_default();
                    start_pick(
                        ui.ctx(),
                        ("settings-import", endpoint),
                        Box::new(|| filtered(picker(), &[("Settings", &["ini"])]).pick_file()),
                    );
                }
            },
        );
    }

    #[cfg(test)]
    fn import_ini(&mut self, index: usize, path: &std::path::Path) {
        let server = self.engine.server(index).unwrap();
        self.review_chosen_ini(index, &server.endpoint, ChosenIni::read(path, &server));
    }

    fn review_chosen_ini(&mut self, index: usize, endpoint: &str, chosen: Result<ChosenIni, String>) {
        if self.locked {
            self.engine.toast("Unlock this page to change settings");
            return;
        }
        match chosen {
            Ok(ChosenIni { file, text, review }) => {
                self.dialog = Some(Dialog::ImportIni {
                    index,
                    endpoint: endpoint.to_owned(),
                    file,
                    text,
                    review: Box::new(review),
                    approvals: [false; 2],
                })
            }
            Err(error) => self.engine.toast(error),
        }
    }

    #[cfg(test)]
    pub(super) fn finish_import(&mut self, index: usize, file: &'static str, text: String) {
        let Some(server) = self.engine.server(index) else { return };
        let Ok(review) = IniReview::inspect(file, &text, &server) else {
            return;
        };
        self.replace_reviewed(index, file, text, &review, [true; 2]);
    }

    pub(super) fn replace_reviewed(&mut self, index: usize, file: &'static str, text: String, review: &IniReview, approvals: [bool; 2]) {
        if self.settings.drafts_unsaved() || self.locked || !review.approved(approvals) {
            return;
        }
        let Some(server) = self.engine.server(index) else { return };
        if IniReview::inspect(file, &text, &server).as_ref() != Ok(review) {
            self.engine
                .toast("The server settings changed. Choose the file again to review the new values.");
            return;
        }
        if self.settings.loaded_endpoint.as_deref() != Some(&server.endpoint) {
            if self.settings.unsaved() && !self.flush_settings() {
                return;
            }
            self.settings.apply(read_files(&server), index, &server.endpoint);
        }
        if self.settings.read_error.is_some() {
            self.engine.toast("Could not read the destination settings. Nothing was imported.");
            return;
        }
        let text = if file == "GameUserSettings.ini" {
            // Apply the same profile overrides now as on startup, including to the queued copy.
            let before = self.settings.text.get(file).map_or("", String::as_str);
            let text = launch::without_foreign_admin_list(text, before, &server);
            launch::with_own_values(text, &server, index, self.engine.config().dynamic_port)
        } else {
            text
        };
        if self.save_file(index, file, text) {
            self.settings.discard_raw();
            self.settings.reload();
            self.engine.toast(format!("{file} imported"));
        }
    }

    pub(super) fn game_settings(&mut self, ui: &mut Ui, index: usize) {
        if self.on_client() {
            self.host_game_settings(ui, index);
            return;
        }
        self.finish_write();
        let Some(server) = self.engine.server(index) else { return };
        // A reset or the like has just replaced the files, so what's on screen is out of date.
        if let Some(replaced) = self.settings.refresh.take(&server.endpoint) {
            if replaced {
                self.settings.left_out.remove(&server.endpoint);
            }
            if self.settings.raw_unsaved() && self.settings.loaded_endpoint.as_deref() == Some(&server.endpoint) {
                // Keep the revision that the manual draft started from. The guarded writer
                // resolves the external change before accepting a replacement.
                self.settings.conflict_reload = true;
                self.engine.toast("Files changed on disk. Your unsaved drafts were kept.");
            } else {
                self.settings.changed = [false; 2];
                self.settings.reload();
            }
        }
        if self.settings.loaded_for != Some(index) || self.settings.loaded_endpoint.as_deref() != Some(&server.endpoint) {
            let waiting = self.engine.ini_edit_waiting(&server.endpoint);
            if waiting {
                ui.ctx().request_repaint_after(no_faster(Duration::from_millis(100)));
            }
            if waiting || !self.settings.read_now(&server, index, ui.ctx()) {
                ui.label(RichText::new("Reading the settings files...").color(MUTED));
                return;
            }
        }
        // Someone edited the files outside this app, so show what's really there. Their times are
        // fetched off this thread, and a save of our own that is still writing would look like that.
        if let Some(stamps) = self.settings.poll_stamps(&server, ui.ctx()) {
            if !self.settings.unsaved() && !self.settings.raw_unsaved() && stamps != self.settings.stamps {
                let state = self.engine.live().get(index).map_or(State::Stopped, |live| live.state);
                match state {
                    // Wait for the writer to finish. Only acknowledge these stamps after rereading the
                    // files, so a rewrite observed during shutdown is still visible after the stop.
                    State::Stopping | State::Busy => {}
                    // Its rewrite while booting is routine, so there's nothing to tell the user.
                    State::Starting => self.settings.reload(),
                    _ => {
                        self.settings.reload();
                        self.engine.toast("Settings files changed on disk, so they were reloaded");
                    }
                }
            }
        }
        // Nothing can be changed until the files are read, which a scanner holding them can stop for a moment.
        if self.settings.loaded_for.is_none() {
            ui.ctx().request_repaint();
            ui.label(RichText::new("Reading the settings files...").color(MUTED));
            return;
        }
        if self
            .settings
            .read_error
            .as_ref()
            .is_some_and(|error| banner(ui, BAD, error, Some("Read again")))
        {
            if self.settings.raw_unsaved() {
                self.engine.toast("Discard your edits on the Raw files tab first");
            } else {
                self.settings.reload();
            }
        }
        self.legacy_conversion(ui, index, &server);
        ui.horizontal_wrapped(|ui| {
            self.operations_compare(ui, index);
            self.breeding_calculator(ui, index);
        });
        // Keyed by endpoint, so the answer reaches the server it was asked for.
        if let Some(path) = finished_pick(ui.ctx(), ("settings-import", server.endpoint.clone())) {
            // A selected path may live on a slow network share. A newer selection supersedes it.
            let slot = Arc::default();
            self.settings.chosen_ini = Some((server.endpoint.clone(), Arc::clone(&slot)));
            let (server, ctx) = (server.clone(), ui.ctx().clone());
            self.settings.looks.run(move |free| {
                let result = ChosenIni::read(&path, &server);
                drop(free);
                *crate::engine::lock(&slot) = Some(result);
                ctx.request_repaint();
            });
        }
        if let Some((endpoint, slot)) = &self.settings.chosen_ini {
            if endpoint != &server.endpoint {
                self.settings.chosen_ini = None;
            } else if self.dialog.is_none() {
                let ready = crate::engine::lock(slot).take();
                if let Some(chosen) = ready {
                    self.settings.chosen_ini = None;
                    self.review_chosen_ini(index, &server.endpoint, chosen);
                }
            }
        }
        let running = self.engine.state_of(index) == Some(State::Running);
        let waiting = server.pending_ini.len() + server.pending_files.len();
        if running && !self.page_locked(index) {
            let text = "The server is running. Changes are kept and take effect after a restart.";
            if banner(ui, WARN, text, (waiting > 0).then_some("See waiting changes")) {
                self.backups.pending_open = Some(index);
            }
        } else if waiting > 0
            && banner(
                ui,
                WARN,
                &format!(
                    "{} waiting for the next start.",
                    if waiting == 1 {
                        "1 change is".to_string()
                    } else {
                        format!("{waiting} changes are")
                    }
                ),
                Some("See waiting changes"),
            )
        {
            self.backups.pending_open = Some(index);
        }
        self.left_out_banner(ui, index, &server.endpoint);
        let needs_folder = server.folder.trim().is_empty();
        if needs_folder && banner(ui, WARN, "Choose an install folder to edit these settings.", Some("Open Overview")) {
            self.open_page(super::Page::Overview);
            return;
        }
        let tab_before = self.tab;
        marked_tabs(
            ui,
            &mut self.tab,
            &["Settings", "Raw files", "Game data", "Copy and import", "Advanced"],
            &[icon::SLIDERS, icon::DOCUMENT, icon::LIST, icon::IMPORT, icon::TOOLS],
        );
        if self.tab != tab_before {
            self.settings.drafts.clear();
        }
        // Keep navigation, search and scrolling available while there is nowhere to save edits.
        let was_locked = self.locked;
        self.locked |= needs_folder;
        self.settings.needs_folder = needs_folder;
        match self.tab {
            0 => self.settings_tab(ui, index),
            1 => self.raw_tab(ui, index, &server),
            2 => {
                // Rows built from an unreadable file could overwrite real settings once the read succeeds.
                self.locked |= self.settings.read_error.is_some();
                self.game_data_tab(ui, index, &server.endpoint);
            }
            _ => {
                egui::ScrollArea::vertical().auto_shrink(false).show(ui, |ui| {
                    if self.tab == 3 {
                        self.share_tab(ui, index, needs_folder);
                    } else {
                        self.advanced_tab(ui, index, &server);
                    }
                });
            }
        }
        self.settings.needs_folder = false;
        self.locked = was_locked;
    }
}

/// The Game settings page on a host's screens: both files read from the host, every edit kept as a draft for
/// it, and saved through its INI route against the revision it was read at. Nothing reads or writes this PC's
/// files; the Copy and import and Advanced tabs are this PC's own and aren't shown.
impl App {
    fn host_game_settings(&mut self, ui: &mut Ui, index: usize) {
        let Some(server) = self.engine.server(index) else { return };
        let id = server.endpoint.clone();
        let host = self.client_host();
        let files: Arc<[super::client::HostIni]> = match self.client_ini(index) {
            None => {
                busy_line(ui, RichText::new(format!("Reading the settings files from {host}...")).color(MUTED));
                return;
            }
            Some(Err(why)) => {
                banner(ui, BAD, &format!("{host} couldn't read the settings files: {why}"), None);
                return;
            }
            Some(Ok(files)) => files.into(),
        };
        let fresh = self.settings.loaded_for != Some(index) || self.settings.loaded_endpoint.as_deref() != Some(id.as_str());
        // Presets and page resets can edit the previous frame's files before this read arrives.
        if !fresh && self.settings.changed.contains(&true) {
            let previous = Arc::clone(&self.settings.host_files);
            for file in previous.iter() {
                if !self.settings.changed[slot(file.name)] {
                    continue;
                }
                if let Some(now) = self.settings.text.get(file.name).cloned() {
                    self.client_ini_edited(&id, file, &now);
                }
            }
        }
        let partial = files.len() != FILES.len();
        let coverage_changed = files.len() != self.settings.host_files.len()
            || files
                .iter()
                .any(|file| !self.settings.host_files.iter().any(|previous| previous.name == file.name));
        if partial {
            for file in FILES.iter().filter(|name| !files.iter().any(|f| f.name == **name)) {
                banner(
                    ui,
                    WARN,
                    &format!("Review the protected waiting changes for {file} on {host} to unlock this file."),
                    None,
                );
            }
            if let Some(available) = files.first() {
                self.settings.raw_file = slot(available.name);
            }
        }
        let active = FILES[self.settings.raw_file];
        let old = self.settings.host_files.iter().find(|f| f.name == active);
        let current = files.iter().find(|f| f.name == active);
        let changed_base = old.map(|f| (&f.revision, &f.content)) != current.map(|f| (&f.revision, &f.content));
        self.settings.host_files = Arc::clone(&files);
        if fresh
            || coverage_changed
            || current.is_none_or(|file| {
                self.settings
                    .text
                    .get(active)
                    .is_none_or(|now| !self.client_ini_matches(&id, file, now))
            })
        {
            let shown: Vec<_> = files.iter().map(|file| (file.name, self.client_ini_text(&id, file))).collect();
            self.settings.show_host_files(index, &id, shown);
        } else {
            if changed_base {
                self.settings.work.invalidate();
            }
            for file in files.iter().filter(|f| f.name != active) {
                if self
                    .settings
                    .text
                    .get(file.name)
                    .is_none_or(|now| !self.client_ini_matches(&id, file, now))
                {
                    let text = self.client_ini_text(&id, file);
                    self.settings.text.insert(file.name, text);
                    self.settings.text_changed();
                    // The tab not on screen shows this text, and its journal is of the text before.
                    self.settings.work.drop_undo(slot(file.name));
                    self.settings
                        .drafts
                        .retain(|key, _| !catalog::all().iter().any(|row| row.file == file.name && row.key == *key));
                }
            }
        }
        if files.is_empty() {
            return;
        }
        let running = self.engine.state_of(index) == Some(State::Running);
        let was_locked = self.locked;
        let kept = self.host_keeps_ini(index);
        self.settings.host_keeps = kept.is_some();
        self.locked |= kept.is_some();
        if let Some(why) = kept {
            banner(ui, WARN, &format!("You can only look at these settings from here. {why}"), None);
        } else if running && !self.page_locked(index) {
            banner(
                ui,
                WARN,
                &format!("The server is running on {host}. A saved change is kept there and takes effect after a restart."),
                None,
            );
        } else if files.iter().any(|file| file.waiting) {
            banner(ui, WARN, &format!("Changes wait on {host} for the server's next start."), None);
        }
        if partial {
            self.host_raw_tab(ui, index, &files);
        } else {
            ui.horizontal_wrapped(|ui| {
                self.operations_connected(ui, index);
                self.host_breeding_calculator(ui, index, &server, &files);
            });
            self.left_out_banner(ui, index, &id);
            if self.tab > 2 {
                self.tab = 0;
            }
            let tab_before = self.tab;
            marked_tabs(
                ui,
                &mut self.tab,
                &["Settings", "Raw files", "Game data"],
                &[icon::SLIDERS, icon::DOCUMENT, icon::LIST],
            );
            if self.tab != tab_before {
                self.settings.drafts.clear();
            }
            match self.tab {
                0 => self.settings_tab(ui, index),
                1 => self.host_raw_tab(ui, index, &files),
                _ => self.game_data_tab(ui, index, &id),
            }
        }
        self.settings.host_keeps = false;
        self.locked = was_locked;
        // Persist only edited files. A host reply received during this frame must never be reflected back as a local edit.
        for file in files
            .iter()
            .filter(|file| self.settings.changed[slot(file.name)])
            .collect::<Vec<_>>()
        {
            if let Some(now) = self.settings.text.get(file.name).cloned() {
                self.client_ini_edited(&id, file, &now);
            }
        }
        self.settings.changed = [false; 2];
        self.settings.typed = Default::default();
    }

    /// Sends the text on screen of `file` to the host now, as its draft.
    fn host_save_file(&mut self, index: usize, file: &'static str) -> bool {
        let Some(id) = self.engine.config().servers.get(index).map(|s| s.endpoint.clone()) else {
            return false;
        };
        if let Some(why) = self.client_why_for("iniEdit", &id) {
            self.engine.toast_error(why);
            return false;
        }
        if self.settings.loaded_endpoint.as_deref() != Some(&id) {
            self.engine
                .toast_error("The selected server changed. Reopen Game settings before saving.");
            return false;
        }
        let files = Arc::clone(&self.settings.host_files);
        let Some(host_file) = files.iter().find(|f| f.name == file) else {
            return false;
        };
        let Some(text) = self.settings.text.get(file).cloned() else {
            return false;
        };
        self.client_ini_edited(&id, host_file, &text);
        self.client_ini_save(&id, file);
        true
    }

    /// The Raw files tab on a host's screens: the text is the draft, saved to the host or discarded.
    fn host_raw_tab(&mut self, ui: &mut Ui, index: usize, files: &[super::client::HostIni]) {
        let host = self.client_host();
        let locked = self.locked;
        let before = self.settings.raw_file;
        ui.horizontal_wrapped(|ui| {
            for (i, file) in FILES.iter().enumerate() {
                if !files.iter().any(|f| f.name == *file) {
                    continue;
                }
                if chip(ui, self.settings.raw_file == i, file) {
                    self.settings.raw_file = i;
                }
            }
        });
        if before != self.settings.raw_file {
            self.settings.raw_text = self.settings.text.get(FILES[self.settings.raw_file]).cloned().unwrap_or_default();
            self.settings.reset_find();
            self.settings.work.invalidate();
        }
        let file = FILES[self.settings.raw_file];
        let Some(host_file) = files.iter().find(|f| f.name == file) else {
            return;
        };
        let Some(id) = self.settings.loaded_endpoint.clone() else { return };
        let drafted = self.settings.text.get(file).is_some_and(|text| *text != host_file.content);
        let (mut save, mut discard) = (false, false);
        ui.horizontal_wrapped(|ui| {
            let why = if locked {
                Some(self.greyed_reason().to_owned())
            } else if !drafted {
                Some("Nothing has changed yet".to_owned())
            } else {
                self.client_why_for("iniEdit", &id)
            };
            let label = format!("Save to {host}");
            save = super::client::explained(ui.add_enabled(why.is_none(), styled(&label, Look::Primary)), why.as_deref()).clicked()
                || (why.is_none()
                    && self.raw_shortcuts_allowed()
                    && ui.input_mut(|i| i.consume_key(egui::Modifiers::COMMAND, egui::Key::S)));
            if drafted && second_click(ui, ("discard-host-raw", file), "Discard edits", "Discard them") {
                discard = true;
            }
            if drafted {
                ui.label(RichText::new(format!("Not saved to {host} yet")).color(WARN));
            }
        });
        self.host_ini_context(ui, &id, host_file);
        if self.raw_editor(ui, index, file, locked, None) {
            self.settings.record_file_edit(file, self.settings.raw_text.clone());
        }
        if discard {
            self.client_ini_discard(&id, file);
        } else if save {
            self.host_save_file(index, file);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::settings_file::editor_arguments;

    #[test]
    fn the_editor_never_quotes_a_file_twice() {
        let file = std::path::Path::new("C:/A/Game.ini");
        assert_eq!(editor_arguments("\"{file}\" -x", file), "\"C:/A/Game.ini\" -x");
    }

    #[test]
    fn the_editor_gets_a_quoted_file() {
        let file = std::path::Path::new("C:/My Servers/Game.ini");
        assert_eq!(editor_arguments("{file}", file), "\"C:/My Servers/Game.ini\"");
        assert_eq!(editor_arguments("  ", file), "\"C:/My Servers/Game.ini\"");
        assert_eq!(editor_arguments("-n {file} -x", file), "-n \"C:/My Servers/Game.ini\" -x");
        assert_eq!(
            editor_arguments("\"{file}\"", file),
            "\"C:/My Servers/Game.ini\"",
            "a template that already quotes it"
        );
        assert_eq!(
            editor_arguments("-n", file),
            "-n \"C:/My Servers/Game.ini\"",
            "the file is never left out"
        );
    }

    #[test]
    fn find_goes_round_and_respects_the_options() {
        let mut state = SettingsState {
            raw_text: "Rate=1\nrate=2\nRates=3".into(),
            find: "rate".into(),
            ..Default::default()
        };
        state.find_match(true);
        assert_eq!(state.found, Some((14, 18)));
        state.find_match(false);
        assert_eq!(state.found, Some((0, 4)));
        assert_eq!(state.matches.as_deref(), Some(&[0, 7, 14][..]));
        state.match_case = true;
        state.reset_find();
        state.find_match(false);
        assert_eq!(state.found, Some((7, 11)));
        state.whole_word = true;
        state.match_case = false;
        state.reset_find();
        for start in [0, 7, 0] {
            state.find_match(false);
            assert_eq!(state.found, Some((start, start + 4)));
        }
        for start in [7, 0, 7] {
            state.find_match(true);
            assert_eq!(state.found, Some((start, start + 4)));
        }
        state.find = "Rate".into();
        state.match_case = true;
        state.reset_find();
        state.find_match(false);
        state.find_match(false);
        assert_eq!(state.found, Some((0, 4)));
        state.replace_file(FILES[state.raw_file], "Été=2\nRate=3".into());
        assert!(state.matches.is_none());
        state.find_match(false);
        assert_eq!(state.found, Some((6, 10)));
        state.find = "nothing".into();
        state.reset_find();
        state.find_match(true);
        assert_eq!(state.match_index, 0);
        state.find_match(false);
        assert_eq!(state.found, None);
    }

    #[test]
    fn clearing_a_successful_search_restores_the_group_and_removes_the_play_filter() {
        use crate::ui::tests::{click_named, draw_headless, TALL};
        let ctx = egui::Context::default();
        let (mut app, _root, _) = app_with_files(&ctx, "clear-settings-filters");
        app.settings.filter = "PvE".into();
        app.settings.play = Some(Play::Pve);
        let mut draw = |ui: &mut Ui| app.settings_list(ui, 0);
        for _ in 0..3 {
            draw_headless(&ctx, TALL, Vec::new(), &mut draw);
        }
        let result = click_named(&ctx, TALL, "Clear filters", &mut draw);
        assert!(app.settings.filter.is_empty() && app.settings.play.is_none());
        assert!(result.named("Reset this page").is_some());
    }

    #[test]
    fn raw_file_shortcuts_need_an_install_folder() {
        use crate::ui::tests::{draw_headless, test_app, TALL};
        let ctx = egui::Context::default();
        let mut app = test_app(&ctx);
        let mut server = app.engine.server(0).unwrap();
        server.folder.clear();
        app.locked = true;
        let frame = draw_headless(&ctx, TALL, Vec::new(), &mut |ui| app.raw_tab(ui, 0, &server));
        for action in ["Open folder", "Open in my editor"] {
            assert!(frame.named(action).is_some_and(|node| node.2), "{action}");
        }
    }

    #[test]
    fn raw_workspace_keeps_the_status_visible_and_paste_stays_in_its_tab() {
        use crate::ui::tests::{click_pos, draw_headless};
        let ctx = egui::Context::default();
        crate::ui::theme::apply(&ctx);
        let (mut app, _root, dir) = app_with_files(&ctx, "ini-workspace");
        let server = app.engine.server(0).unwrap();
        let original = std::fs::read(dir.join("Game.ini")).unwrap();
        let size = egui::vec2(1144., 760.);
        let mut draw = |ui: &mut Ui| app.raw_tab(ui, 0, &server);
        let frame = draw_headless(&ctx, size, vec![], &mut draw);
        let bottom = frame.named("Back").and_then(|node| node.3).expect("footer");
        assert!(bottom.bottom() <= size.y, "status clipped at {bottom:?}");
        click_pos(&ctx, size, egui::pos2(650., 320.), &mut draw);
        draw_headless(&ctx, size, vec![egui::Event::Paste("PasteDelta=Δ\n".into())], &mut draw);
        assert!(app.settings.raw_dirty && app.settings.raw_text.contains("PasteDelta=Δ"));
        app.settings.select_file(1);
        assert!(!app.settings.raw_dirty && app.settings.raw_unsaved());
        app.settings.select_file(0);
        assert!(app.settings.raw_text.contains("PasteDelta=Δ"));
        assert_eq!(std::fs::read(dir.join("Game.ini")).unwrap(), original);
    }

    #[test]
    fn search_is_disclosed_on_demand_and_escape_returns_to_source() {
        use crate::ui::tests::draw_headless;
        let ctx = egui::Context::default();
        let (mut app, _root, _) = app_with_files(&ctx, "ini-keys");
        let server = app.engine.server(0).unwrap();
        let size = egui::vec2(1100., 760.);
        let mut draw = |ui: &mut Ui| app.raw_tab(ui, 0, &server);
        let key = |key, modifiers| egui::Event::Key {
            key,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers,
        };
        assert!(!draw_headless(&ctx, size, vec![], &mut draw).text.contains("Whole word"));
        let open = draw_headless(&ctx, size, vec![key(egui::Key::F, egui::Modifiers::COMMAND)], &mut draw);
        assert!(open.text.contains("Whole word"));
        let closed = draw_headless(&ctx, size, vec![key(egui::Key::Escape, egui::Modifiers::NONE)], &mut draw);
        assert!(!closed.text.contains("Whole word"));
        draw_headless(&ctx, size, vec![egui::Event::Paste("OnlySource=1\n".into())], &mut draw);
        assert!(app.settings.raw_text.contains("OnlySource=1"));
        assert!(app.settings.find.is_empty());
    }

    #[test]
    fn guided_join_updates_only_the_value_span_in_a_parked_draft() {
        let ctx = egui::Context::default();
        let (mut app, _root, dir) = app_with_files(&ctx, "ini-join");
        let rate = catalog::all().iter().find(|s| s.key == "HarvestAmountMultiplier").unwrap();
        let base = std::fs::read(dir.join(rate.file)).unwrap();
        app.settings.change_manual(
            rate.file,
            "[ServerSettings]\r\n  HarvestAmountMultiplier = 2  ; rate\n+Mod=X".into(),
        );
        app.settings.work.joined[slot(rate.file)] = true;
        app.change(0, rate, "3");
        assert_eq!(
            app.settings.source(rate.file),
            "[ServerSettings]\r\n  HarvestAmountMultiplier = 3  ; rate\n+Mod=X"
        );
        assert!(!app.settings.unsaved());
        assert_eq!(std::fs::read(dir.join(rate.file)).unwrap(), base);
    }

    #[test]
    fn a_typed_section_loses_its_brackets_and_each_file_has_a_usual_one() {
        assert_eq!(tidy_section(" [ServerSettings] "), "ServerSettings");
        assert_eq!(
            tidy_section("/script/shootergame.shootergamemode"),
            "/script/shootergame.shootergamemode"
        );
        assert_eq!(usual_section("Game.ini"), "/script/shootergame.shootergamemode");
        assert_eq!(usual_section("GameUserSettings.ini"), "ServerSettings");
    }

    #[test]
    fn equal_values_in_different_forms_count_as_unchanged() {
        assert!(same_value("1", "1.0"));
        assert!(same_value("True", "true"));
        assert!(!same_value("2", "1"));
    }

    #[test]
    fn the_changed_list_is_worked_out_again_only_when_a_file_changes() {
        let first = &catalog::all()[0];
        let mut state = SettingsState::default();
        state.text.insert(first.file, String::new());
        assert!(!state.differing()[0], "a setting that isn't in the file is at its default");
        let stamp = state.changed_cache.as_ref().map(|(stamp, _)| *stamp);
        state.differing();
        assert_eq!(state.changed_cache.as_ref().map(|(stamp, _)| *stamp), stamp);
        let other = if first.default == "7777" { "7778" } else { "7777" };
        state.set(first, other);
        assert!(state.differing()[0], "a changed file is read again");
    }

    /// An app whose first server has both settings files in a folder of its own, read onto the page.
    fn app_with_files(ctx: &egui::Context, name: &str) -> (App, crate::paths::OwnDir, std::path::PathBuf) {
        app_with_files_on(ctx, name, 0)
    }

    /// The same, for the server at `index`.
    fn app_with_files_on(ctx: &egui::Context, name: &str, index: usize) -> (App, crate::paths::OwnDir, std::path::PathBuf) {
        let mut app = crate::ui::tests::test_app(ctx);
        let root = crate::paths::own_dir(name);
        app.engine.config().servers[index].folder = root.to_string_lossy().into_owned();
        let server = app.engine.server(index).unwrap();
        std::fs::create_dir_all(server.ini_dir()).unwrap();
        std::fs::write(server.ini_dir().join("Game.ini"), "[/script/shootergame.shootergamemode]\nA=1\n").unwrap();
        std::fs::write(server.ini_dir().join("GameUserSettings.ini"), "[ServerSettings]\nB=1\n").unwrap();
        app.settings.apply(read_files(&server), index, &server.endpoint);
        (app, root, server.ini_dir())
    }

    fn line(path: &std::path::Path, setting: &Setting) -> Option<String> {
        ini::get(&std::fs::read_to_string(path).unwrap(), setting.section, setting.key)
    }

    #[test]
    fn what_was_just_typed_for_the_source_is_in_a_copy_of_its_settings() {
        use crate::ui::dialogs::Dialog;
        use crate::ui::tests::confirm_named;
        let ctx = egui::Context::default();
        let rate = catalog::all().iter().find(|s| s.key == "XPMultiplier").unwrap();
        for several in [false, true] {
            let (mut app, root, _) = app_with_files(&ctx, &format!("copy-typed-{several}"));
            app.engine.use_test_settings_target(&root.join("app").join("config.json"));
            app.engine.config().servers[1].folder = root.join("other").to_string_lossy().into_owned();
            app.change(0, rate, "7");
            app.dialog = Some(if several {
                Dialog::CopyGameSettings {
                    index: 0,
                    targets: vec![(1, "Other".into(), true)],
                }
            } else {
                Dialog::CopySettings { from: 0, to: 1 }
            });
            confirm_named(&ctx, &mut app, if several { "Copy" } else { "Copy settings" });
            let copy = app.engine.server(1).unwrap().ini_dir().join(rate.file);
            let end = Instant::now() + Duration::from_secs(20);
            while !copy.exists() || app.engine.file_work_running() {
                assert!(Instant::now() < end, "{:?}", crate::engine::lock(&app.engine.toasts));
                std::thread::sleep(Duration::from_millis(10));
            }
            assert_eq!(line(&copy, rate).as_deref(), Some("7"), "several: {several}");
        }
    }

    #[test]
    fn a_source_whose_typed_edits_cant_be_saved_is_not_copied() {
        let ctx = egui::Context::default();
        let rate = catalog::all().iter().find(|s| s.key == "XPMultiplier").unwrap();
        let (mut app, root, dir) = app_with_files(&ctx, "copy-typed-conflict");
        app.engine.config().servers[1].folder = root.join("other").to_string_lossy().into_owned();
        app.change(0, rate, "7");
        write_outside(&dir.join(rate.file), "[ServerSettings]\nXPMultiplier=5\n");
        app.dialog = Some(crate::ui::dialogs::Dialog::CopySettings { from: 0, to: 1 });
        crate::ui::tests::confirm_named(&ctx, &mut app, "Copy settings");
        let told = "What you typed for The Island PvE couldn't be saved, so its settings weren't copied or replaced";
        let toasts = crate::engine::lock(&app.engine.toasts);
        assert!(toasts.iter().any(|toast| toast.text == told), "{toasts:?}");
        drop(toasts);
        assert_eq!(app.engine.state_of(1), Some(State::Stopped), "no copy began");
        assert!(!app.engine.server(1).unwrap().ini_dir().exists());
    }

    #[test]
    fn dlc_controls_round_trip_and_reset_only_the_selected_expansion() {
        use catalog::Domain;
        let (mut app, _root, dir) = app_with_files(&egui::Context::default(), "dlc-round-trip");
        let mut edits = Vec::new();
        for row in catalog::all()
            .iter()
            .filter(|s| catalog::is_dlc(s.group) && s.group != "dragontopia")
        {
            let value = match row.domain {
                Domain::Clock => "03:42:15",
                Domain::Names => "Ada;Émile;",
                Domain::CountOrMinusOne if row.default != "-1" => "-1",
                Domain::CountOrMinusOne | Domain::Count => "27",
                Domain::Standard if row.default == "True" => "False",
                Domain::Standard => "True",
                _ => "0.75",
            };
            assert!(row.unknown_default() || document::valid(row, row.default), "{}", row.key);
            assert!(document::valid(row, value) && !same_as_default(row, value), "{}", row.key);
            assert!(row.help.reference.is_some());
            assert!(line(&dir.join(row.file), row).is_none());
            app.change(0, row, value);
            edits.push((row, value));
        }
        assert_eq!(edits.len(), 52);
        assert!(app.flush_settings());
        let server = app.engine.server(0).unwrap();
        app.settings.apply(read_files(&server), 0, &server.endpoint);
        for &(row, value) in &edits {
            assert_eq!(app.settings.value(row), value, "{}", row.key);
            assert_eq!(line(&dir.join(row.file), row).as_deref(), Some(value), "{}", row.key);
            assert!(!app.settings.source(FILES[1 - slot(row.file)]).contains(row.key), "{}", row.key);
        }
        for (index, &(group, _)) in GROUPS.iter().enumerate().skip(catalog::DLC_START + 1) {
            app.reset_page(0, index);
            assert!(app.flush_settings());
            for &(row, value) in &edits {
                let expected = (!GROUPS[..=index].iter().any(|(id, _)| *id == row.group)).then_some(value);
                assert_eq!(
                    line(&dir.join(row.file), row).as_deref(),
                    expected,
                    "{} after resetting {group}",
                    row.key
                );
            }
        }
        assert!(std::fs::read_to_string(dir.join("Game.ini")).unwrap().contains("A=1"));
        assert!(std::fs::read_to_string(dir.join("GameUserSettings.ini")).unwrap().contains("B=1"));
    }

    #[test]
    fn dlc_raw_and_guided_validation_agree_and_keep_memorial_comments() {
        for (key, good, bad) in [
            (
                "ValgueroMemorialEntries",
                "Ada;Sam;",
                vec!["", ";", "Ada;;Bob;", "Ada; Bob;", "Ada\nInjected=1"],
            ),
            (
                "WorldBossKingKaijuSpawnTime",
                "23:59:59",
                vec!["24:00:00", "00:60:00", "01:01:60", "01:01", "+1:00:00"],
            ),
            ("MaxActiveOutposts", "0", vec!["-1", "1.5", "2147483648", ""]),
            ("LimitReplicatorsPerSaddle", "-1", vec!["-2", "-1.5", "2147483648"]),
            ("MaxCosmoWeaponAmmo", "-1", vec!["-2", "-0.5", "NaN"]),
            ("ArmadoggoDeathCooldown", "0.1", vec!["0", "-1", "inf"]),
            ("YoungIceFoxDeathCooldown", "3600", vec!["0", "-1", "1e99"]),
            ("EnemyAccessBunkerHPThreshold", "1", vec!["-1", "1.1", "25"]),
            ("HexagonCostMultiplier", "0", vec!["-1", "NaN", "1e99"]),
        ] {
            let row = catalog::all().iter().find(|s| s.key == key).unwrap();
            let text = format!("[{}]\r\n{key}={good} ; keep\r\n", row.section);
            assert_eq!(waiting_values(row.file, &text)[&(row.section, row.key)], good);
            for (raw, expected) in [
                (" ; note", ""),
                ("  # note", ""),
                ("#fragment", "#fragment"),
                (" Ada;Sam; ; note", "Ada;Sam;"),
            ] {
                let sample = format!("{text}{key}={raw}\r\n");
                assert_eq!(document::stored_value(&sample, row).as_deref(), Some(expected));
                assert_eq!(waiting_values(row.file, &sample)[&(row.section, row.key)], expected);
            }
            let doc = document::Document::build(row.file, &text, &text, &[]);
            assert!(document::valid(row, good) && doc.lines[1].issue.is_none(), "{key}");
            assert_eq!(doc.lines[1].setting.unwrap().key, key);
            assert_eq!(
                document::set_scalar(&text, row, "new"),
                format!("[{}]\r\n{key}=new ; keep\r\n", row.section)
            );
            for value in bad {
                assert!(!document::valid(row, value), "{key}={value}");
                // A pasted newline is forbidden in a guided field. In raw text it starts another key.
                if value.contains('\n') {
                    continue;
                }
                let text = format!("[{}]\n{key}={value}", row.section);
                assert!(
                    document::Document::build(row.file, &text, &text, &[]).lines[1].issue.is_some(),
                    "{key}={value}"
                );
            }
        }
    }

    #[test]
    fn dlc_chips_open_the_correct_settings_at_both_widths_without_writing() {
        use crate::ui::tests::click_named;
        for width in [720., 1150.] {
            let ctx = egui::Context::default();
            super::super::theme::apply(&ctx);
            let (mut app, _root, dir) = app_with_files(&ctx, "dlc-nav");
            for &(id, name) in &GROUPS[catalog::DLC_START..] {
                if width < 1070. {
                    click_named(&ctx, egui::vec2(width, 660.), "Choose DLC settings", &mut |ui| {
                        app.settings_list(ui, 0)
                    });
                }
                let frame = click_named(&ctx, egui::vec2(width, 660.), name, &mut |ui| app.settings_list(ui, 0));
                let row = catalog::all().iter().find(|s| s.group == id).unwrap();
                assert_eq!(GROUPS[app.settings.group].0, id);
                assert!(frame.text.contains(row.title), "{name} at {width}: {}", frame.text);
                assert!(line(&dir.join(row.file), row).is_none());
                assert!(!app.settings.unsaved());
            }
        }
    }

    #[test]
    fn dragontopia_round_trips_both_files_and_reset_removes_only_overrides() {
        let ctx = egui::Context::default();
        let (mut app, _root, dir) = app_with_files(&ctx, "dt-round-trip");
        let group = GROUPS.iter().position(|(id, _)| *id == "dragontopia").unwrap();
        let rows = catalog::all().iter().filter(|s| s.group == "dragontopia").collect::<Vec<_>>();
        assert_eq!(rows.len(), 8);
        for &row in &rows {
            let multiplier = row.key.starts_with("ElementalIslandShutdown");
            assert!(row.matches_search("dragontopia") && row.matches_search(&row.key.to_ascii_lowercase()));
            assert!(!row.help.description.is_empty());
            assert!(catalog::suits(row, Play::Pve) && catalog::suits(row, Play::Pvp));
            assert!(line(&dir.join(row.file), row).is_none());
            if multiplier {
                assert_eq!((row.file, row.section), ("GameUserSettings.ini", "ServerSettings"));
                assert!(row.kind == Kind::Float && document::valid(row, "0.75"));
                assert!(!document::valid(row, "1e99"));
            } else {
                assert_eq!((row.file, row.section), ("Game.ini", "/script/shootergame.shootergamemode"));
                assert!(row.unknown_default() && row.kind == Kind::Int);
                assert!(!document::valid(row, "1.2") && !document::valid(row, "2147483648"));
            }
            for invalid in ["", "NaN", "-1", "junk"] {
                assert!(!document::valid(row, invalid));
            }
            app.change(0, row, if multiplier { "0.75" } else { "3" });
        }
        assert!(app.flush_settings());
        let server = app.engine.server(0).unwrap();
        app.settings.apply(read_files(&server), 0, &server.endpoint);
        for &row in &rows {
            let expected = if row.unknown_default() { "3" } else { "0.75" };
            assert_eq!(app.settings.value(row), expected);
            assert_eq!(line(&dir.join(row.file), row).as_deref(), Some(expected));
            assert!(ini::get(app.settings.source(FILES[1 - slot(row.file)]), row.section, row.key).is_none());
        }
        app.reset_page(0, group);
        assert!(app.flush_settings());
        for row in rows {
            assert_eq!(line(&dir.join(row.file), row), None, "{}", row.key);
        }
        assert!(std::fs::read_to_string(dir.join("Game.ini")).unwrap().contains("A=1"));
        assert!(std::fs::read_to_string(dir.join("GameUserSettings.ini")).unwrap().contains("B=1"));
    }

    #[test]
    fn dragontopia_reset_drops_pending_limits_and_preserves_unrelated_waiting_values() {
        let ctx = egui::Context::default();
        let (mut app, _root, dir) = saving_app(&ctx, "dt-pending");
        let group = GROUPS.iter().position(|(id, _)| *id == "dragontopia").unwrap();
        let row = catalog::all()
            .iter()
            .find(|r| r.group == "dragontopia" && r.unknown_default())
            .unwrap();
        app.engine.config().servers[0].pending_ini = vec![
            [row.file, row.section, row.key, "7"].map(str::to_owned),
            [row.file, row.section, "AnotherSetting", "45"].map(str::to_owned),
        ];
        app.reset_page(0, group);
        assert!(app.flush_settings());
        let server = app.engine.server(0).unwrap();
        let disk = std::fs::read_to_string(dir.join(row.file)).unwrap();
        let next = launch::queued_over(&server, row.file, &disk).unwrap_or(disk);
        assert!(ini::get(&next, row.section, row.key).is_none());
        assert_eq!(ini::get(&next, row.section, "AnotherSetting").as_deref(), Some("45"));
    }

    #[test]
    fn guided_help_opens_without_toggling_or_writing_a_setting() {
        use crate::ui::tests::{click_named, draw_headless};
        let ctx = egui::Context::default();
        super::super::theme::apply(&ctx);
        let (mut app, _root, dir) = app_with_files(&ctx, "about-switch");
        let row = catalog::all().iter().find(|s| s.key == "ShowFloatingDamageText").unwrap();
        let before = line(&dir.join(row.file), row);
        let size = egui::vec2(630., 550.);
        let mut draw = |ui: &mut Ui| app.setting_row(ui, 0, row);
        click_named(&ctx, size, &format!("About {}", catalog::pretty(row.key)), &mut draw);
        let frame = draw_headless(&ctx, size, Vec::new(), &mut draw);
        assert!(frame.text.contains(row.help.description), "{}", frame.text);
        assert!(frame.text.contains(row.input_label()));
        assert!(frame.text.contains("Open setting reference"));
        assert!(!app.settings.unsaved());
        assert_eq!(line(&dir.join(row.file), row), before);
    }

    #[test]
    fn guided_search_shortcut_finds_effects_across_groups_without_editing() {
        use crate::ui::tests::draw_headless;
        let ctx = egui::Context::default();
        super::super::theme::apply(&ctx);
        let (mut app, _root, _dir) = app_with_files(&ctx, "guided-search-focus");
        let size = egui::vec2(880., 640.);
        let mut draw = |ui: &mut Ui| app.settings_list(ui, 0);
        let find = egui::Event::Key {
            key: egui::Key::F,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::COMMAND,
        };
        draw_headless(&ctx, size, vec![find], &mut draw);
        let frame = draw_headless(&ctx, size, vec![egui::Event::Text("wood trees".into())], &mut draw);
        assert!(frame.text.contains("Harvest Amount Multiplier"), "{}", frame.text);
        assert_eq!(app.settings.filter, "wood trees");
        assert!(!app.settings.unsaved());
    }

    #[test]
    fn dragontopia_guided_search_does_not_create_implicit_values() {
        let ctx = egui::Context::default();
        super::super::theme::apply(&ctx);
        let (mut app, _root, dir) = app_with_files(&ctx, "dt-search");
        app.settings.filter = "Dragontopia".into();
        let frame = crate::ui::tests::draw_headless(&ctx, egui::vec2(980., 1100.), Vec::new(), &mut |ui| app.settings_list(ui, 0));
        for row in catalog::all().iter().filter(|row| row.group == "dragontopia") {
            assert!(frame.text.contains(&catalog::pretty(row.key)), "{}", row.key);
            assert!(line(&dir.join(row.file), row).is_none());
        }
        assert!(!app.settings.unsaved());
        let text = "[/Script/ShooterGame.ShooterGameMode]\r\nmaxactivedtgoldislands=4 ; keep\r\nMaxActiveDTAttackOutposts=3.5\r\n";
        let doc = document::Document::build("Game.ini", text, text, &[]);
        assert!(doc.lines[1].issue.is_none() && doc.lines[2].issue.is_some());
        let setting = doc.lines[1].setting.unwrap();
        assert_eq!(document::set_scalar(text, setting, "5"), text.replace("=4", "=5"));
    }

    #[test]
    fn picked_settings_survive_a_refresh_but_do_not_follow_another_server() {
        let (mut app, _root, _) = app_with_files(&egui::Context::default(), "picked-refresh");
        let server = app.engine.server(0).unwrap();
        let picked = ("ServerSettings".to_owned(), "b".to_owned());
        app.settings.picked.insert(picked.clone());
        app.settings.pick_targets.insert(1);
        app.settings.reload();
        app.settings.apply(read_files(&server), 0, &server.endpoint);
        assert!(app.settings.picked.contains(&picked));
        assert!(app.settings.pick_targets.contains(&1));
        app.settings.reload();
        app.settings.apply(read_files(&server), 1, "different-endpoint");
        assert!(app.settings.picked.is_empty());
        assert!(app.settings.pick_targets.is_empty());
    }

    use crate::ui::tests::paused;

    fn tool_edit(key: &str) -> crate::settings_file::SettingEdit {
        serde_json::from_value(serde_json::json!({
            "file": "game", "section": "/script/shootergame.shootergamemode", "key": key, "value": "2", "force": true,
        }))
        .unwrap()
    }

    /// An app saving for real, into its own settings file.
    fn saving_app(ctx: &egui::Context, name: &str) -> (App, crate::paths::OwnDir, std::path::PathBuf) {
        let (app, root, dir) = app_with_files(ctx, name);
        app.engine.config().no_save = false;
        app.engine.use_test_settings_target(&root.join("settings.json"));
        (app, root, dir)
    }

    #[test]
    fn a_page_save_waits_for_a_tool_and_refuses_a_stale_or_undurable_queue() {
        let ctx = egui::Context::default();
        for fail in [false, true] {
            let (mut app, _root, dir) = saving_app(&ctx, "tool-turns");
            app.engine.live()[0].state = State::Running;
            let original = std::fs::read_to_string(dir.join("Game.ini")).unwrap();
            app.engine.fail_saves.store(fail, std::sync::atomic::Ordering::SeqCst);
            let (written, on_disk) = std::sync::mpsc::channel();
            let (engine, server, path) = (app.engine.clone(), app.engine.server(0).unwrap(), dir.join("Game.ini"));
            // The tool has written the file and holds the files' turn for its queue change.
            let (tool, go) = paused(move |pause| {
                crate::settings_file::edit_setting_with(&engine, 0, &server, "Game.ini", &tool_edit("B"), false, &|| {}, &|| {
                    written.send(std::fs::read_to_string(&path).unwrap()).unwrap();
                    pause();
                })
            });
            let edited = on_disk.recv().unwrap();
            // It goes on only once the page asks for the turn, so the page is seen waiting for it.
            *crate::engine::lock(&app.engine.before_turn) = Some(Box::new(move || {
                let _ = go.send(());
            }));
            let draft = "[/script/shootergame.shootergamemode]\nA=5\n".to_owned();
            assert!(
                !app.save_file(0, "Game.ini", draft),
                "the stale base or failed durable save must refuse the page edit"
            );
            *crate::engine::lock(&app.engine.before_turn) = None;
            let result = tool.join().unwrap();
            assert_eq!(result.is_ok(), !fail, "{result:?}");
            assert_eq!(
                std::fs::read_to_string(dir.join("Game.ini")).unwrap(),
                if fail { original } else { edited }
            );
            let waiting = app.engine.server(0).unwrap().pending_files;
            if fail {
                assert!(waiting.is_empty());
            } else {
                assert_eq!(waiting.len(), 1);
                assert_eq!(waiting[0][0], "Game.ini");
                assert!(waiting[0][1].contains("B=2") && !waiting[0][1].contains("A=5"));
            }
        }
    }

    #[test]
    fn a_change_kept_for_the_next_start_waits_out_a_tool_write() {
        let ctx = egui::Context::default();
        let (mut app, _clean, dir) = saving_app(&ctx, "remember-turn");
        app.engine.live()[0].state = State::Running;
        let taming = catalog::all().iter().find(|s| s.key == "TamingSpeedMultiplier").unwrap();
        // A tool's write and queue change, which hold the files' turn until the window asks for it.
        let engine = app.engine.clone();
        let (tool, go) = paused(move |pause| {
            let _turn = crate::engine::lock(&engine.ini_turn);
            pause();
        });
        *crate::engine::lock(&app.engine.before_turn) = Some(Box::new(move || {
            let _ = go.send(());
        }));
        app.change(0, taming, "9");
        assert!(app.flush_settings());
        let queued: Vec<_> = app.engine.config().servers[0]
            .pending_ini
            .iter()
            .map(|p| (p[2].clone(), p[3].clone()))
            .collect();
        assert_eq!(
            queued,
            [(taming.key.to_string(), "9".to_string())],
            "kept once the tool's turn was over"
        );
        assert_eq!(line(&dir.join(taming.file), taming).as_deref(), Some("9"));
        tool.join().unwrap();
    }

    #[test]
    fn a_bot_upload_making_its_safety_copy_holds_up_no_save_and_is_refused_after_one() {
        let ctx = egui::Context::default();
        let (mut app, _clean, dir) = saving_app(&ctx, "upload-copy");
        let rate = catalog::all().iter().find(|s| s.key == "XPMultiplier").unwrap();
        let (engine, server) = (app.engine.clone(), app.engine.server(0).unwrap());
        let copies = server.backups_dir().join(crate::backup::SETTINGS_FOLDER);
        // A slow share: the upload stays in its safety copy until told to go on.
        let (upload, go) = paused(move |pause| {
            crate::settings_file::store_ini_with(
                &engine,
                &server,
                "Game.ini",
                "[/script/shootergame.shootergamemode]\nC=3\n",
                true,
                || Ok(()),
                pause,
            )
        });
        app.change(0, rate, "7");
        assert!(app.flush_settings(), "the page saves meanwhile");
        assert_eq!(line(&dir.join(rate.file), rate).as_deref(), Some("7"));
        drop(go);
        let refused = upload.join().unwrap().unwrap_err();
        assert!(refused.ends_with(crate::settings_file::FILE_CHANGED), "{refused}");
        assert_eq!(
            std::fs::read_to_string(dir.join("Game.ini")).unwrap(),
            "[/script/shootergame.shootergamemode]\nA=1\n"
        );
        assert!(
            crate::backup::list_settings(&copies).is_empty(),
            "the refused upload's copy is gone"
        );
        assert_eq!(line(&dir.join(rate.file), rate).as_deref(), Some("7"));
    }

    #[test]
    fn closing_while_a_tool_edit_makes_its_safety_copy_saves_the_page_edits() {
        let ctx = egui::Context::default();
        let (mut app, _clean, dir) = saving_app(&ctx, "close-copy");
        let rate = catalog::all().iter().find(|s| s.key == "XPMultiplier").unwrap();
        let (engine, server) = (app.engine.clone(), app.engine.server(0).unwrap());
        let (tool, go) = paused(move |pause| {
            crate::settings_file::edit_setting_with(&engine, 0, &server, "Game.ini", &tool_edit("B"), false, pause, &|| {})
        });
        app.change(0, rate, "7");
        app.keep_for_close();
        assert_eq!(line(&dir.join(rate.file), rate).as_deref(), Some("7"), "the edits are in the file");
        drop(go);
        let refused = tool.join().unwrap().unwrap_err();
        assert!(refused.ends_with(crate::settings_file::FILE_CHANGED), "{refused}");
    }

    /// Another program writes the file, a little later than anything the app wrote.
    fn write_outside(path: &std::path::Path, text: &str) {
        std::fs::write(path, text).unwrap();
        let later = SystemTime::now() + Duration::from_secs(60);
        std::fs::File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(later)
            .unwrap();
    }

    impl App {
        /// Uses the same row as the Settings page, on the running server supplied by the live rig.
        pub(crate) fn live_xp_row_across_stop(engine: Arc<crate::engine::Engine>, stop: impl FnOnce()) -> String {
            use crate::ui::tests::{click_pos, draw_headless, test_app, TALL};
            let ctx = egui::Context::default();
            let mut app = test_app(&ctx);
            app.engine = engine;
            assert_eq!(app.engine.state_of(0), Some(State::Running));
            let server = app.engine.server(0).unwrap();
            let rate = catalog::all().iter().find(|s| s.key == "XPMultiplier").unwrap();
            app.settings.apply(read_files(&server), 0, &server.endpoint);
            assert!(app.settings.read_error.is_none());
            let before = app.settings.value(rate);
            let desired = if same_value(&before, "7.125") { "7.625" } else { "7.125" };
            let mut draw = |ui: &mut Ui| app.setting_row(ui, 0, rate);
            let row = draw_headless(&ctx, TALL, Vec::new(), &mut draw);
            let at = row
                .nodes
                .iter()
                .find(|node| node.0 == egui::accesskit::Role::TextInput)
                .and_then(|node| node.3)
                .expect("editable XP field")
                .center();
            click_pos(&ctx, TALL, at, &mut draw);
            let select = egui::Event::Key {
                key: egui::Key::A,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::COMMAND,
            };
            draw_headless(&ctx, TALL, vec![select, egui::Event::Text(desired.into())], &mut draw);
            assert_eq!(app.settings.value(rate), desired, "the field received the edit");
            assert!(app.flush_settings(), "the running server's INI accepted the edit");
            let queued = |app: &App| {
                app.engine.config().servers[0]
                    .pending_ini
                    .iter()
                    .any(|row| row[0] == rate.file && row[1] == rate.section && row[2] == rate.key && row[3] == desired)
            };
            assert!(queued(&app), "the row queued the same value for the next start");
            stop();
            assert_eq!(app.engine.state_of(0), Some(State::Stopped));
            assert!(queued(&app), "the queue survived the stop");
            let from_disk = ini::read_text(&server.ini_dir().join(rate.file)).unwrap();
            let disk = ini::get(&from_disk, rate.section, rate.key).unwrap_or_else(|| rate.default.to_owned());
            let stamps = launch::ini_stamps(&server);
            let deadline = Instant::now() + Duration::from_secs(60);
            loop {
                draw_headless(&ctx, TALL, Vec::new(), &mut |ui| app.game_settings(ui, 0));
                if app.settings.loaded_for == Some(0) && app.settings.stamps == stamps && app.settings.value(rate) == disk {
                    break;
                }
                assert!(Instant::now() < deadline, "the page must reload the stopped server's settings");
                std::thread::sleep(Duration::from_millis(50));
            }
            assert!(app.settings.read_error.is_none());
            let row = draw_headless(&ctx, TALL, Vec::new(), &mut |ui| app.setting_row(ui, 0, rate));
            let said = row.text.lines().find(|line| line.contains("at the next start"));
            let expected = (!same_meaning(rate, &disk, desired)).then(|| format!("{desired} at the next start"));
            assert_eq!(said, expected.as_deref(), "the rendered row must agree with disk and queue");
            format!("UI3-26 PASS: XP before={before}, typed and queued while running={desired}, disk after stop={disk}, row={said:?}")
        }
    }

    #[test]
    fn a_write_that_never_ends_doesnt_hold_the_close() {
        let ctx = egui::Context::default();
        let (mut app, _root, dir) = app_with_files(&ctx, "pri412");
        let edit = |app: &mut App, text: &str| {
            app.settings.text.insert("Game.ini", text.to_string());
            app.settings.changed[slot("Game.ini")] = true;
        };
        edit(&mut app, "[/script/shootergame.shootergamemode]\nA=2\n");
        assert!(
            app.flush_settings_within(Duration::from_secs(10)),
            "a drive that answers gets the edits"
        );
        assert!(std::fs::read_to_string(dir.join("Game.ini")).unwrap().contains("A=2"));
        // An autosave cannot take its turn on a share that has gone away.
        let engine = app.engine.clone();
        let turn = engine.files_turn();
        edit(&mut app, "[/script/shootergame.shootergamemode]\nA=3\n");
        let began = Instant::now();
        assert!(!app.flush_settings_within(Duration::from_millis(300)));
        app.keep_for_close();
        assert!(app.settings_would_be_lost(), "so the close asks first");
        assert!(began.elapsed() < Duration::from_secs(18), "{:?}", began.elapsed());
        drop(turn);
        assert!(app.flush_settings());
        assert!(std::fs::read_to_string(dir.join("Game.ini")).unwrap().contains("A=3"));
    }

    #[test]
    fn saving_one_settings_file_never_writes_the_other_over_an_outside_edit() {
        let ctx = egui::Context::default();
        let (mut app, _root, dir) = app_with_files(&ctx, "one-file");
        let (game, user) = (dir.join("Game.ini"), dir.join("GameUserSettings.ini"));
        let text = ini::set(app.settings.game_ini(), "/script/shootergame.shootergamemode", "A", "2");
        app.settings.replace_file("Game.ini", text);
        write_outside(&user, "[ServerSettings]\nB=outside\n");
        assert!(app.flush_settings());
        assert!(
            std::fs::read_to_string(&user).unwrap().contains("B=outside"),
            "saving Game.ini must leave GameUserSettings.ini alone"
        );
        assert!(std::fs::read_to_string(&game).unwrap().contains("A=2"));
        // An edit built on the text read before the outside change can't be written over it either.
        let text = ini::set(&app.settings.text["GameUserSettings.ini"], "ServerSettings", "C", "1");
        app.settings.replace_file("GameUserSettings.ini", text);
        assert!(!app.flush_settings(), "the edit wasn't saved, so it must not be reported as saved");
        let now = std::fs::read_to_string(&user).unwrap();
        assert!(now.contains("B=outside") && !now.contains("C=1"), "{now}");
        assert!(
            !app.settings.unsaved(),
            "the dropped edit must not keep the page waiting on a save that can't happen"
        );
    }

    #[test]
    fn saving_from_the_page_keeps_a_utf16_files_encoding() {
        let ctx = egui::Context::default();
        let (mut app, _root, dir) = app_with_files(&ctx, "keeps-utf16");
        let user = dir.join("GameUserSettings.ini");
        let wide: Vec<u8> = [0xFF, 0xFE]
            .into_iter()
            .chain(
                "[ServerSettings]\r\nSessionName=Caf\u{e9}\r\n"
                    .encode_utf16()
                    .flat_map(u16::to_le_bytes),
            )
            .collect();
        std::fs::write(&user, &wide).unwrap();
        let server = app.engine.server(0).unwrap();
        app.settings.apply(read_files(&server), 0, &server.endpoint);
        let text = ini::set(&app.settings.text["GameUserSettings.ini"], "ServerSettings", "B", "2");
        app.settings.replace_file("GameUserSettings.ini", text);
        assert!(app.flush_settings());
        let bytes = std::fs::read(&user).unwrap();
        assert!(bytes.starts_with(&[0xFF, 0xFE]), "the BOM and UTF-16 are kept");
        let back = ini::decode(&bytes);
        assert!(back.contains("Caf\u{e9}") && back.contains("B=2"), "{back}");
    }

    #[test]
    fn the_copies_of_an_outside_file_are_few_and_nothing_else_is_deleted() {
        let dir = crate::paths::own_dir("outside-copies");
        let game = dir.0.join("Game.ini");
        assert!(
            keep_outside_copy(&game).unwrap().is_none(),
            "no file, so nothing was kept and none is claimed"
        );
        std::fs::write(&game, "[S]\nA=1\n").unwrap();
        let mine: Vec<String> = (1..=8).map(|n| format!("Game.changed-outside-20260101-0000{n:02}.ini")).collect();
        let others = [
            "Game.changed-outside-notes.ini",
            "Game.changed-outside-20260101-000001.ini.txt",
            "GameUserSettings.changed-outside-20260101-000001.ini",
            "mine.ini",
        ];
        for name in mine.iter().map(String::as_str).chain(others) {
            std::fs::write(dir.0.join(name), "x").unwrap();
        }
        let copy = keep_outside_copy(&game).unwrap().expect("a copy");
        let mut left: Vec<String> = std::fs::read_dir(&dir.0)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        left.sort();
        let ours: Vec<&String> = left
            .iter()
            .filter(|n| n.starts_with("Game.changed-outside-2"))
            .filter(|n| n.ends_with(".ini") && n.len() == "Game.changed-outside-20260101-000001.ini".len())
            .collect();
        assert_eq!(ours.len(), COPIES_KEPT, "the older copies must go: {left:?}");
        assert!(
            ours.iter().any(|n| copy.file_name().is_some_and(|c| c.to_string_lossy() == **n)),
            "the new copy is among the kept"
        );
        assert!(
            !left.contains(&mine[0]) && left.contains(&mine[7]),
            "the oldest goes first: {left:?}"
        );
        for name in others {
            assert!(left.iter().any(|n| n == name), "{name} is not one of ours and must stay");
        }
    }

    #[test]
    fn the_copy_just_made_is_never_pruned_even_when_the_clock_was_set_back() {
        let dir = crate::paths::own_dir("outside-clock");
        let game = dir.0.join("Game.ini");
        std::fs::write(&game, "x").unwrap();
        for n in 1..=8 {
            std::fs::write(dir.0.join(format!("Game.changed-outside-20300101-0000{n:02}.ini")), "x").unwrap();
        }
        // Dated before all the others, as after a clock set back.
        let made = dir.0.join("Game.changed-outside-20200101-000000.ini");
        std::fs::write(&made, "x").unwrap();
        prune_outside_copies(&game, &made, COPIES_KEPT);
        let left = std::fs::read_dir(&dir.0)
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().starts_with("Game.changed-outside-"))
            .count();
        assert!(made.exists(), "the copy just made was deleted");
        assert_eq!(left, COPIES_KEPT, "the copy just made takes one of the places");
        assert!(
            keep_outside_copy(&game).unwrap().is_some_and(|copy| copy.exists()),
            "a copy is only said to be kept when it is there"
        );
    }

    #[test]
    fn save_on_the_raw_files_tab_asks_twice_after_an_outside_change_and_keeps_the_other_file() {
        let ctx = egui::Context::default();
        super::super::theme::apply(&ctx);
        let (mut app, _root, dir) = app_with_files(&ctx, "raw-two-clicks");
        let game = dir.join("Game.ini");
        let typed = "[/script/shootergame.shootergamemode]\nA=typed\n".to_string();
        (app.settings.raw_file, app.settings.raw_text, app.settings.raw_dirty) = (0, typed.clone(), true);
        write_outside(&game, "[/script/shootergame.shootergamemode]\nA=outside\n");
        assert!(
            !app.save_file(0, "Game.ini", typed),
            "the first, refused save is what tells the page the file changed"
        );
        assert!(app.settings.raw_outside);
        let server = app.engine.server(0).unwrap();
        let screen = egui::vec2(1000.0, 900.0);
        let mut draw = |ui: &mut Ui| app.raw_tab(ui, 0, &server);
        let first = crate::ui::tests::click_named(&ctx, screen, "Save", &mut draw);
        assert!(
            first.named("Overwrite the file").is_some(),
            "the first click on Save did not ask: {:?}",
            first
                .nodes
                .iter()
                .map(|n| n.1.as_str())
                .filter(|n| !n.is_empty())
                .collect::<Vec<_>>()
        );
        assert!(
            std::fs::read_to_string(&game).unwrap().contains("A=outside"),
            "the first click wrote the file"
        );
        crate::ui::tests::click_named(&ctx, screen, "Overwrite the file", &mut draw);
        assert!(
            std::fs::read_to_string(&game).unwrap().contains("A=typed"),
            "the second click did not save"
        );
        let copies: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().starts_with("Game.changed-outside-"))
            .collect();
        assert_eq!(copies.len(), 1, "the other program's file was not kept");
        assert!(std::fs::read_to_string(copies[0].path()).unwrap().contains("A=outside"));
    }

    fn find(key: &str) -> &'static Setting {
        catalog::all().iter().find(|s| s.key == key).unwrap()
    }

    #[test]
    fn a_setting_without_a_line_shows_what_the_game_does_and_reading_it_writes_nothing() {
        use crate::ui::tests::{click_named, draw_headless};
        let ctx = egui::Context::default();
        super::super::theme::apply(&ctx);
        let (mut app, _root, dir) = app_with_files(&ctx, "game-default-rows");
        let (on, off) = (find("AllowThirdPersonPlayer"), find("ShowFloatingDamageText"));
        let (known, unknown) = (find("XPMultiplier"), find("DifficultyOffset"));
        for width in [500., 1000.] {
            for row in [on, off, known, unknown] {
                let frame = draw_headless(&ctx, egui::vec2(width, 200.), vec![], &mut |ui| app.setting_row(ui, 0, row));
                assert!(frame.text.contains(GAME_DEFAULT), "{} at {width}: {}", row.key, frame.text);
                assert!(frame.named(&format!("Reset {}", row.label)).is_none(), "{}", row.key);
                assert!(!frame.text.contains("Remove"), "{}", frame.text);
            }
        }
        let wide = |app: &mut App, row| draw_headless(&ctx, egui::vec2(1000., 200.), vec![], &mut |ui| app.setting_row(ui, 0, row)).text;
        assert!(wide(&mut app, known).contains("Game default: 1"));
        assert!(!wide(&mut app, on).contains("Game default:"), "a switch says it once");
        assert!(app.flush_settings() && !app.settings.unsaved());
        assert_eq!(line(&dir.join(on.file), on), None, "looking at the page wrote a value");

        // The first click is a choice against the game's own value, for a switch the game has on as well.
        click_named(&ctx, egui::vec2(1000., 200.), &on.label, &mut |ui| app.setting_row(ui, 0, on));
        assert_eq!(app.settings.stored(on).as_deref(), Some("False"));
        assert!(wide(&mut app, on).contains("Game default: on"));
    }

    #[test]
    fn reset_takes_the_line_out_with_one_click_and_says_what_it_held() {
        use crate::ui::tests::{click_named, draw_headless};
        let ctx = egui::Context::default();
        super::super::theme::apply(&ctx);
        let (mut app, _root, dir) = saving_app(&ctx, "reset-row");
        let (rate, size) = (find("XPMultiplier"), egui::vec2(1000., 200.));
        let at = catalog::all().iter().position(|s| std::ptr::eq(s, rate)).unwrap();
        for (value, state, says) in [
            ("2.5", State::Stopped, "XP Multiplier uses the game default again. It was 2.5."),
            // The owner can write down the game's own value, and take it out again.
            ("1", State::Stopped, "XP Multiplier uses the game default again. It was 1."),
            (
                "3",
                State::Running,
                "XP Multiplier uses the game default from the next start. It was 3.",
            ),
        ] {
            app.change(0, rate, value);
            assert!(app.flush_settings());
            assert_eq!(app.settings.differing()[at], value != "1", "{value}");
            app.engine.live()[0].state = state;
            crate::engine::lock(&app.engine.toasts).clear();
            click_named(&ctx, size, "Reset XP Multiplier", &mut |ui| app.setting_row(ui, 0, rate));
            assert_eq!(app.settings.stored(rate), None, "{value}");
            let toasts: Vec<String> = crate::engine::lock(&app.engine.toasts).drain(..).map(|t| t.text).collect();
            assert!(toasts.iter().any(|t| t == says), "{toasts:?}");
            let frame = draw_headless(&ctx, size, vec![], &mut |ui| app.setting_row(ui, 0, rate));
            assert!(frame.named("Reset XP Multiplier").is_none());
            assert!(ctx.memory(|m| m.focused()).is_some(), "the keyboard stays on the row");
            assert!(!app.settings.differing()[at]);
            if state == State::Stopped {
                assert_eq!(line(&dir.join(rate.file), rate), None, "{value}");
            }
        }
    }

    #[test]
    fn resets_and_edits_on_a_running_server_all_reach_its_next_start() {
        const GUS: &str = "GameUserSettings.ini";
        const GAME: &str =
            "[ServerSettings]\r\nXPMultiplier=2.5\r\nTamingSpeedMultiplier=3\r\nHarvestAmountMultiplier=2\r\nbHasSavedGame=False\r\n";
        let ctx = egui::Context::default();
        let reopen = |app: &mut App| {
            assert!(app.flush_settings());
            let server = app.engine.server(0).unwrap();
            let read = read_editor_files(&server);
            assert_eq!(read.error, None);
            app.settings.apply(read, 0, &server.endpoint);
        };
        let cases: [&[(&str, Option<&str>)]; 8] = [
            &[("XPMultiplier", None)],
            &[("TamingSpeedMultiplier", Some("9")), ("XPMultiplier", None)],
            &[("XPMultiplier", None), ("TamingSpeedMultiplier", Some("9"))],
            &[("XPMultiplier", None), ("HarvestAmountMultiplier", None)],
            &[("XPMultiplier", Some("4")), ("XPMultiplier", None)],
            &[("XPMultiplier", None), ("XPMultiplier", Some("4"))],
            // Not in the file yet, so the wait is all that holds it.
            &[
                ("MaxTamedDinos", Some("70")),
                ("XPMultiplier", None),
                ("HarvestAmountMultiplier", Some("5")),
            ],
            &[("XPMultiplier", None), ("MaxTamedDinos", Some("70")), ("MaxTamedDinos", None)],
        ];
        for (at, steps) in cases.iter().enumerate() {
            for (reopened, stopped_between) in [(false, false), (true, false), (true, true)] {
                let what = format!("case {at}, reopened {reopened}, stopped {stopped_between}");
                let (mut app, _root, dir) = saving_app(&ctx, "reset-running");
                let path = dir.join(GUS);
                std::fs::write(&path, GAME).unwrap();
                reopen(&mut app);
                app.engine.live()[0].state = State::Running;
                let mut want: HashMap<&str, Option<&str>> = HashMap::new();
                for (step, &(key, value)) in steps.iter().enumerate() {
                    if step > 0 && stopped_between {
                        app.engine.live()[0].state = State::Stopped;
                    }
                    if step > 0 && reopened {
                        assert!(app.flush_settings(), "{what}");
                        // The game has written the values it started with again, for the last time as it stopped.
                        if step == 1 || !stopped_between {
                            std::fs::write(&path, GAME.replace("bHasSavedGame=False", "bHasSavedGame=True")).unwrap();
                        }
                        reopen(&mut app);
                    }
                    let row = find(key);
                    match value {
                        Some(value) => app.change(0, row, value),
                        None => assert!(app.remove_from_file(0, GUS, row.section, key), "{what}: {key}"),
                    }
                    assert_eq!(app.settings.stored(row).as_deref(), value, "{what}: the page shows {key}");
                    want.insert(key, value);
                }
                reopen(&mut app);
                for (&key, &value) in &want {
                    let row = find(key);
                    let shown = app.waiting_value(
                        0,
                        row,
                        app.settings
                            .source(GUS)
                            .lines()
                            .find_map(|l| l.strip_prefix(key)?.strip_prefix('='))
                            .map(str::to_owned)
                            .as_deref(),
                    );
                    assert!(shown.is_none() || shown.as_deref() == value, "{what}: {key} {shown:?}");
                }
                app.engine.live()[0].state = State::Stopped;
                if !stopped_between || steps.len() == 1 {
                    // At shutdown the game writes back what it ran with, in its own digits, and what it noted itself.
                    let written = GAME
                        .replace("=2.5", "=2.500000")
                        .replace("bHasSavedGame=False", "bHasSavedGame=True");
                    std::fs::write(&path, written).unwrap();
                }
                let server = app.engine.server(0).unwrap();
                launch::apply_ini(&server, 0, 27015).unwrap_or_else(|why| panic!("{what}: {why}"));
                let next = std::fs::read_to_string(&path).unwrap();
                for (key, value) in [
                    ("TamingSpeedMultiplier", "3"),
                    ("HarvestAmountMultiplier", "2"),
                    ("XPMultiplier", "2.500000"),
                ] {
                    want.entry(key).or_insert(Some(value));
                }
                for (key, value) in &want {
                    let now = ini::get(&next, "ServerSettings", key);
                    assert!(
                        now.as_deref() == *value || (*key == "XPMultiplier" && value.is_some() && now.is_some()),
                        "{what}: {key} is {now:?}"
                    );
                }
                if !stopped_between {
                    assert_eq!(
                        ini::get(&next, "ServerSettings", "bHasSavedGame").as_deref(),
                        Some("True"),
                        "{what}"
                    );
                }
            }
        }
    }

    #[test]
    fn a_raw_files_save_on_a_running_server_keeps_what_waited_before_it() {
        const GUS: &str = "GameUserSettings.ini";
        const GAME: &str = "[ServerSettings]\r\nXPMultiplier=2.5\r\nTamingSpeedMultiplier=3\r\nbHasSavedGame=False\r\n";
        let ctx = egui::Context::default();
        let (taming, dinos) = (find("TamingSpeedMultiplier"), find("MaxTamedDinos"));
        let reopen = |app: &mut App| {
            let server = app.engine.server(0).unwrap();
            app.settings.apply(read_editor_files(&server), 0, &server.endpoint);
        };
        for first in ["edit", "edit, the game saves", "reset, edit back", "a tool"] {
            let (mut app, _root, dir) = saving_app(&ctx, "raw-after-edit");
            let path = dir.join(GUS);
            std::fs::write(&path, GAME).unwrap();
            reopen(&mut app);
            app.engine.live()[0].state = State::Running;
            if first == "a tool" {
                let server = app.engine.server(0).unwrap();
                let edit = serde_json::json!({"file": "gus", "section": "ServerSettings", "key": taming.key, "value": "9", "force": true});
                let edit = serde_json::from_value(edit).unwrap();
                crate::settings_file::edit_setting(&app.engine, 0, &server, GUS, &edit, false).unwrap();
                reopen(&mut app);
            } else {
                if first.starts_with("reset") {
                    assert!(app.remove_from_file(0, GUS, taming.section, taming.key));
                }
                app.change(0, taming, "9");
                app.change(0, dinos, "70");
                assert!(app.flush_settings());
            }
            if first.ends_with("saves") {
                std::fs::write(&path, GAME).unwrap();
                reopen(&mut app);
            }
            let text = ini::remove_key(app.settings.source(GUS), "ServerSettings", "XPMultiplier").0;
            assert!(app.save_file(0, GUS, text), "{first}");
            std::fs::write(&path, GAME.replace("False", "True")).unwrap();
            app.engine.live()[0].state = State::Stopped;
            launch::apply_ini(&app.engine.server(0).unwrap(), 0, 27015).unwrap_or_else(|why| panic!("{first}: {why}"));
            assert_eq!(line(&path, taming).as_deref(), Some("9"), "{first}");
            assert_eq!(line(&path, find("XPMultiplier")), None, "{first}");
            if first != "a tool" {
                assert_eq!(line(&path, dinos).as_deref(), Some("70"), "{first}");
                let noted = ini::get(&std::fs::read_to_string(&path).unwrap(), "ServerSettings", "bHasSavedGame");
                assert_eq!(noted.as_deref(), Some("True"), "{first}");
            }
        }
    }

    #[test]
    fn a_raw_files_save_loses_nothing_that_waited_and_says_what_it_replaced() {
        const GUS: &str = "GameUserSettings.ini";
        const GAME: &str = "[ServerSettings]\r\nXPMultiplier=2.5\r\nTamingSpeedMultiplier=3\r\n";
        const KEPT: &str = "Kept 1 change that was waiting for GameUserSettings.ini";
        const REPLACED: &str = "Replaced what was waiting for Taming Speed Multiplier";
        let ctx = egui::Context::default();
        let (xp, taming, dinos) = (find("XPMultiplier"), find("TamingSpeedMultiplier"), find("MaxTamedDinos"));
        // What waits, the line the owner changes (None takes it out), what the next start reads there, and what is said.
        type Case = (
            Option<(&'static Setting, &'static str)>,
            (&'static Setting, Option<&'static str>),
            Option<&'static str>,
            Option<&'static str>,
        );
        let cases: [Case; 7] = [
            (None, (xp, Some("4")), Some("3"), None),
            (Some((taming, "9")), (xp, Some("4")), Some("9"), Some(KEPT)),
            (Some((dinos, "70")), (xp, None), Some("70"), Some(KEPT)),
            (Some((taming, "9")), (taming, Some("5")), Some("5"), Some(REPLACED)),
            (Some((taming, "9")), (taming, Some("9")), Some("9"), None),
            (Some((taming, "9")), (taming, None), None, Some(REPLACED)),
            // The line on screen holds what waits already, so there is nothing to tell.
            (Some((taming, "3")), (taming, Some("5")), Some("5"), None),
        ];
        for (at, (waits, (row, typed), next, says)) in cases.into_iter().enumerate() {
            for (state, outside) in [(State::Stopped, false), (State::Stopped, true), (State::Running, false)] {
                let what = format!("case {at}, {state:?}, changed on disk {outside}");
                let (mut app, _root, dir) = saving_app(&ctx, "raw-stopped");
                let path = dir.join(GUS);
                std::fs::write(&path, GAME).unwrap();
                let server = app.engine.server(0).unwrap();
                app.settings.apply(read_editor_files(&server), 0, &server.endpoint);
                let queue: Vec<_> = waits
                    .iter()
                    .map(|(row, value)| [GUS, row.section, row.key, value].map(str::to_owned))
                    .collect();
                app.engine.config().servers[0].pending_ini.clone_from(&queue);
                app.engine.live()[0].state = state;
                app.settings.select_file(slot(GUS));
                let mine = match typed {
                    Some(value) => ini::set(GAME, row.section, row.key, value),
                    None => ini::remove_key(GAME, row.section, row.key).0,
                };
                (app.settings.raw_text, app.settings.raw_dirty) = (mine.clone(), true);
                let running = state == State::Running;
                if outside {
                    let theirs = format!("{GAME}bHasSavedGame=True\r\n");
                    write_outside(&path, &theirs);
                    assert!(!app.save_raw(0, &server, running), "{what}");
                    assert!(app.settings.raw_outside && app.settings.raw_text == mine, "{what}");
                    assert_eq!(std::fs::read_to_string(&path).unwrap(), theirs, "{what}");
                    assert_eq!(app.engine.server(0).unwrap().pending_ini, queue, "{what}");
                }
                crate::engine::lock(&app.engine.toasts).clear();
                assert!(app.save_raw(0, &server, running), "{what}");
                let toasts: Vec<String> = crate::engine::lock(&app.engine.toasts).drain(..).map(|t| t.text).collect();
                let told: Vec<&str> = toasts.iter().map(String::as_str).filter(|t| t.contains("waiting for ")).collect();
                assert_eq!(told, Vec::from_iter(says), "{what}: {toasts:?}");

                let watched = waits.map_or(taming, |(row, _)| row);
                assert_eq!(
                    ini::get(&app.settings.raw_text, watched.section, watched.key).as_deref(),
                    next,
                    "{what}"
                );
                assert!(!app.settings.raw_dirty && app.settings.raw_text == app.settings.text[GUS], "{what}");
                let server = app.engine.server(0).unwrap();
                if running {
                    app.engine.live()[0].state = State::Stopped;
                    launch::apply_ini(&server, 0, 27015).unwrap();
                } else {
                    assert!(!crate::settings_file::waiting_for(&server, GUS), "{what}");
                }
                assert_eq!(line(&path, watched).as_deref(), next, "{what}");
                if !std::ptr::eq(row, watched) {
                    assert_eq!(line(&path, row).as_deref(), typed, "{what}: what was typed");
                }
            }
        }
    }

    #[test]
    fn a_whole_file_from_elsewhere_keeps_what_waits_and_a_waiting_reset_stays_out() {
        const GUS: &str = "GameUserSettings.ini";
        const GAME: &str = "[ServerSettings]\r\nXPMultiplier=2.5\r\nTamingSpeedMultiplier=3\r\n";
        let ctx = egui::Context::default();
        let (xp, taming) = (find("XPMultiplier"), find("TamingSpeedMultiplier"));
        for reset in [false, true] {
            let (mut app, _root, dir) = saving_app(&ctx, "raw-whole");
            let path = dir.join(GUS);
            std::fs::write(&path, GAME).unwrap();
            let reopen = |app: &mut App| {
                let server = app.engine.server(0).unwrap();
                app.settings.apply(read_editor_files(&server), 0, &server.endpoint);
            };
            reopen(&mut app);
            app.engine.live()[0].state = State::Running;
            app.change(0, taming, "9");
            assert!(app.flush_settings());
            if reset {
                assert!(app.remove_from_file(0, GUS, xp.section, xp.key));
            }
            // The game writes its own values back as it stops.
            std::fs::write(&path, GAME).unwrap();
            app.engine.live()[0].state = State::Stopped;
            reopen(&mut app);
            let text = ini::set(app.settings.source(GUS), "ServerSettings", "MaxTamedDinos", "70");
            assert!(app.save_file(0, GUS, text));
            assert!(!crate::settings_file::waiting_for(&app.engine.server(0).unwrap(), GUS));
            assert_eq!(line(&path, taming).as_deref(), Some("9"), "reset {reset}");
            assert_eq!(line(&path, xp).as_deref(), (!reset).then_some("2.5"), "reset {reset}");
            assert_eq!(line(&path, find("MaxTamedDinos")).as_deref(), Some("70"), "reset {reset}");
        }
    }

    #[test]
    fn a_reset_that_could_not_follow_the_game_asks_for_a_stop_and_changes_nothing() {
        let ctx = egui::Context::default();
        let (mut app, _root, dir) = saving_app(&ctx, "reset-doubled");
        let row = find("XPMultiplier");
        let path = dir.join(row.file);
        std::fs::write(&path, "[ServerSettings]\nXPMultiplier=2\nXPMultiplier=3\n").unwrap();
        let server = app.engine.server(0).unwrap();
        app.settings.apply(read_editor_files(&server), 0, &server.endpoint);
        app.engine.live()[0].state = State::Running;
        assert!(!app.remove_from_file(0, row.file, row.section, row.key));
        let server = app.engine.server(0).unwrap();
        assert!(server.pending_files.is_empty() && server.ini_guards.is_empty());
        assert_eq!(app.settings.stored(row).as_deref(), Some("3"));
        let toasts: Vec<String> = crate::engine::lock(&app.engine.toasts).drain(..).map(|t| t.text).collect();
        assert!(toasts.iter().any(|t| t.starts_with("Stop the server first")), "{toasts:?}");
        app.engine.live()[0].state = State::Stopped;
        assert!(app.remove_from_file(0, row.file, row.section, row.key));
        assert_eq!(line(&path, row), None);
    }

    #[test]
    fn a_row_says_the_games_own_value_or_that_nobody_knows_it_at_every_width() {
        use crate::ui::tests::{click_named, draw_headless};
        let ctx = egui::Context::default();
        super::super::theme::apply(&ctx);
        let (mut app, _root, _) = app_with_files(&ctx, "default-widths");
        let (known, switch, unknown) = (find("XPMultiplier"), find("AllowThirdPersonPlayer"), find("DifficultyOffset"));
        let undecided = find("ForceAllowCaveFlyers");
        let draw =
            |app: &mut App, width: f32, row| draw_headless(&ctx, egui::vec2(width, 200.), vec![], &mut |ui| app.setting_row(ui, 0, row));
        for written in [false, true] {
            for (row, value) in [(known, "2.5"), (switch, "False"), (unknown, "0.5"), (undecided, "True")] {
                if written {
                    app.settings.set(row, value);
                }
            }
            for width in [1000., 720., 500.] {
                let text = draw(&mut app, width, known).text;
                assert!(text.contains("Game default: 1"), "{written} {width}: {text}");
                let text = draw(&mut app, width, switch).text;
                let says = if written { "Game default: on" } else { GAME_DEFAULT };
                assert!(text.contains(says), "{written} {width}: {text}");
                for row in [unknown, undecided] {
                    let text = draw(&mut app, width, row).text;
                    assert!(text.contains("Game default unknown"), "{} {written} {width}: {text}", row.key);
                }
            }
        }
        // Nowhere is it cut off: half of 5000 is another number.
        fn cut(shape: &egui::Shape) -> Option<String> {
            match shape {
                egui::Shape::Text(text) if text.galley.elided && text.galley.text().starts_with(GAME_DEFAULT) => {
                    Some(text.galley.text().to_owned())
                }
                egui::Shape::Vec(shapes) => shapes.iter().find_map(cut),
                _ => None,
            }
        }
        let (mut app, _root, _) = app_with_files(&ctx, "default-whole");
        for row in catalog::all() {
            for width in [720., 500.] {
                let input = egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(width, 200.))),
                    ..Default::default()
                };
                let mut output = ctx.run_ui(input, |ui| app.setting_row(ui, 0, row));
                output.textures_delta.clear();
                let short = output.shapes.iter().find_map(|clipped| cut(&clipped.shape));
                assert_eq!(short, None, "{} at {width}", row.key);
            }
        }
        // The smallest window leaves a row this much room. A changed setting still shows its whole name there.
        for (key, value) in [
            ("DifficultyOffset", "1"),
            ("NightTimeSpeedScale", "2"),
            ("TamingSpeedMultiplier", "1.0"),
            ("KickIdlePlayersPeriod", "900"),
            ("AllowThirdPersonPlayer", "False"),
        ] {
            let row = find(key);
            app.settings.set(row, value);
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(494., 200.))),
                ..Default::default()
            };
            let mut output = ctx.run_ui(input, |ui| app.setting_row(ui, 0, row));
            output.textures_delta.clear();
            let mut names = 0;
            for clipped in &output.shapes {
                if let egui::Shape::Text(text) = &clipped.shape {
                    assert!(!text.galley.elided, "{}", text.galley.text());
                    names += usize::from(text.galley.text() == row.label);
                }
            }
            assert_eq!(names, 1, "{key}");
        }
        // Without a known value neither position is shown as the one in use.
        let (mut app, _root, _) = app_with_files(&ctx, "default-undecided");
        let frame = draw(&mut app, 720., undecided);
        assert!(frame.named(&undecided.label).is_none(), "{}", frame.text);
        let size = egui::vec2(720., 200.);
        for (name, wrote) in [("off", "False"), ("on", "True")] {
            click_named(&ctx, size, &format!("{}, {name}", undecided.label), &mut |ui| {
                app.setting_row(ui, 0, undecided)
            });
            assert_eq!(app.settings.stored(undecided).as_deref(), Some(wrote));
            assert!(draw(&mut app, 720., undecided).named(&undecided.label).is_some());
            assert!(app.remove_from_file(0, undecided.file, undecided.section, undecided.key));
        }
    }

    #[test]
    fn a_line_the_host_keeps_hidden_has_no_reset_and_does_not_hold_up_the_others() {
        use crate::ui::tests::{draw_headless, TALL};
        let ctx = egui::Context::default();
        super::super::theme::apply(&ctx);
        let (mut app, _commands) = crate::ui::client::live_host(&["iniRead", "iniEdit"], serde_json::json!({}));
        let hidden = "[ServerSettings]\nAdminListURL=[hidden]\nKickIdlePlayersPeriod=60\n";
        crate::remote_host::lock(&app.client.as_ref().unwrap().session.view).reads.insert(
            "ini:one".into(),
            crate::remote_host::Fetched {
                at: Instant::now(),
                result: Ok(serde_json::json!({"files": {
                    "Game.ini": {"revision": "g", "content": ""},
                    "GameUserSettings.ini": {"revision": "u", "content": hidden}
                }})),
            },
        );
        let community = GROUPS.iter().position(|(id, _)| *id == "community").unwrap();
        app.settings.group = community;
        let frame = draw_headless(&ctx, TALL, Vec::new(), &mut |ui| app.game_settings(ui, 0));
        let reset = |key| format!("Reset {}", find(key).label);
        assert!(frame.named(&reset("KickIdlePlayersPeriod")).is_some(), "{}", frame.text);
        assert!(frame.named(&reset("AdminListURL")).is_none());
        app.engine.live()[0].state = State::Stopped;
        assert!(app.reset_page_text(0, community).contains("Removes 1 line"));
        app.reset_page(0, community);
        assert_eq!(
            app.settings.source("GameUserSettings.ini"),
            "[ServerSettings]\nAdminListURL=[hidden]\n"
        );
        // Nothing on the host has changed yet.
        assert!(crate::engine::lock(&app.engine.toasts)
            .iter()
            .any(|t| t.text.contains("once you save this draft")));
        crate::engine::lock(&app.engine.toasts).clear();
        assert!(!app.remove_from_file(0, "GameUserSettings.ini", "ServerSettings", "AdminListURL"));
        assert!(app.settings.source("GameUserSettings.ini").contains("AdminListURL"));
        assert!(!crate::engine::lock(&app.engine.toasts)
            .iter()
            .any(|t| t.text.contains("game default")));
    }

    #[test]
    fn a_value_the_game_wrote_back_is_not_something_you_changed() {
        let ctx = egui::Context::default();
        let (mut app, _root, _) = app_with_files(&ctx, "written-back");
        // As the server writes them, with the digits of its own number type.
        for (key, value, changed) in [
            ("XPMultiplier", "1", false),
            ("XPMultiplier", "1.000000", false),
            ("OxygenSwimSpeedStatMultiplier", "1", false),
            ("ElementalIslandShutdownFrequencyMultiplier", "1.66666663", false),
            ("ElementalIslandShutdownFrequencyMultiplier", "1.7", true),
            ("AllowThirdPersonPlayer", "True", false),
            ("AllowThirdPersonPlayer", "False", true),
            ("DifficultyOffset", "1", true),
        ] {
            let Some(at) = catalog::all().iter().position(|s| s.key == key) else {
                continue;
            };
            app.settings.set(&catalog::all()[at], value);
            assert_eq!(app.settings.differing()[at], changed, "{key}={value}");
        }
    }

    #[test]
    fn the_idle_time_says_when_the_switch_it_needs_is_off() {
        use crate::ui::tests::{click_named, draw_headless, TALL};
        let ctx = egui::Context::default();
        super::super::theme::apply(&ctx);
        let (mut app, _root, _) = app_with_files(&ctx, "idle-note");
        app.settings.group = GROUPS.iter().position(|(id, _)| *id == "community").unwrap();
        let off = "does nothing while Kick idle players is off";
        assert!(draw_headless(&ctx, TALL, vec![], &mut |ui| app.settings_list(ui, 0))
            .text
            .contains(off));
        app.engine.config().servers[0].extra_args = "-enableidleplayerkick".into();
        assert!(!draw_headless(&ctx, TALL, vec![], &mut |ui| app.settings_list(ui, 0))
            .text
            .contains(off));
        click_named(&ctx, TALL, "Open Launch options", &mut |ui| app.settings_list(ui, 0));
        assert!(app.page == crate::ui::Page::Launch);
    }

    #[test]
    fn a_search_for_automatic_demolition_leads_to_its_launch_option() {
        use crate::ui::tests::{click_named, draw_headless, TALL};
        let ctx = egui::Context::default();
        super::super::theme::apply(&ctx);
        let (mut app, _root, _) = app_with_files(&ctx, "demolition-note");
        app.settings.filter = "AutoDestroyStructures".into();
        let off = "does nothing while Destroy abandoned structures is off";
        let text = draw_headless(&ctx, TALL, vec![], &mut |ui| app.settings_list(ui, 0)).text;
        assert!(text.contains(off), "{text}");
        app.engine.config().servers[0].extra_args = "-NoAI -autodestroystructures".into();
        let text = draw_headless(&ctx, TALL, vec![], &mut |ui| app.settings_list(ui, 0)).text;
        assert!(
            !text.contains(off) && text.contains("Destroy abandoned structures is on."),
            "{text}"
        );
        click_named(&ctx, TALL, "Open Launch options", &mut |ui| app.settings_list(ui, 0));
        assert!(app.page == crate::ui::Page::Launch);
    }

    #[test]
    fn a_missing_line_and_a_waiting_value_are_told_apart() {
        let ctx = egui::Context::default();
        let (mut app, _root, _) = saving_app(&ctx, "waiting-default");
        let rate = find("XPMultiplier");
        app.engine.config().servers[0].pending_ini = vec![[rate.file, rate.section, rate.key, "1"].map(str::to_owned)];
        assert_eq!(app.waiting_value(0, rate, None).as_deref(), Some("1"), "a line will be there");
        assert_eq!(app.waiting_value(0, rate, Some("1.0")), None);
        app.engine.config().servers[0].pending_ini.clear();
        app.engine.config().servers[0].pending_files = vec![[rate.file.to_owned(), "[ServerSettings]\nB=1\n".to_owned()]];
        app.settings.waiting_cache = None;
        assert_eq!(app.waiting_value(0, rate, Some("1")).as_deref(), Some(GAME_DEFAULT));
        assert_eq!(app.waiting_value(0, rate, None), None);
    }

    #[test]
    fn a_preset_leaves_out_what_the_game_already_does() {
        let ctx = egui::Context::default();
        let (mut app, _root, _) = app_with_files(&ctx, "preset-default");
        let review = app.preset_review(1);
        assert_eq!(review.rows.len(), 6);
        assert!(
            review.rows.iter().all(|row| row.1 == GAME_DEFAULT),
            "a missing line says the game decides"
        );
        app.dialog = Some(app.preset_dialog(0, 1));
        let shown = crate::ui::tests::dialog_frames(&ctx, &mut app).text;
        assert!(
            shown.contains("XP Multiplier from Game default to 2"),
            "the review says what changes: {shown}"
        );
        app.dialog = None;
        // The normal rates are what the game does by itself, so only a line that says otherwise is left to change.
        assert!(app.preset_review(0).rows.is_empty());
        app.settings.set(find("XPMultiplier"), "2");
        assert_eq!(app.preset_review(0).rows.len(), 1);
        // Nor is a line that already says the same, as the game writes it.
        app.settings.set(find("TamingSpeedMultiplier"), "1.000000");
        app.settings.set(find("HarvestAmountMultiplier"), "1");
        assert_eq!(app.preset_review(0).rows.len(), 1);
    }

    #[test]
    fn a_switch_row_and_reset_page_read_the_way_the_game_does() {
        let ctx = egui::Context::default();
        super::super::theme::apply(&ctx);
        let (mut app, _root, _) = app_with_files(&ctx, "switch-row");
        let at = catalog::all()
            .iter()
            .position(|s| s.kind == Kind::Bool && s.default.eq_ignore_ascii_case("false"))
            .expect("a switch that is off by default");
        let setting = &catalog::all()[at];
        let screen = egui::vec2(1000.0, 400.0);
        let reset = format!("Reset {}", setting.label);
        let resets = |app: &mut App| {
            crate::ui::tests::draw_headless(&ctx, screen, Vec::new(), &mut |ui| app.setting_row(ui, 0, setting))
                .named(&reset)
                .is_some()
        };
        assert!(!resets(&mut app), "there is no line to take out");
        for (value, modified) in [
            ("1", true),
            ("0", false),
            ("Yes", true),
            ("On", true),
            ("x", true),
            ("False", false),
            ("no", false),
        ] {
            app.settings.set(setting, value);
            // "1" and "Yes" are on, so they differ from a default that is off; "0", "no" and False are off.
            let on = known_switch(value) == Some(true);
            assert!(resets(&mut app), "a line can be taken out whatever it says: {value:?}");
            assert_eq!(app.settings.differing()[at], modified, "the row for {value:?}: {on}");
        }
        // Reset this page takes the line out, also when it says what the game does by itself.
        let group = GROUPS.iter().position(|(name, _)| *name == setting.group).unwrap();
        for value in ["no", "On"] {
            app.settings.set(setting, value);
            app.reset_page(0, group);
            assert_eq!(app.settings.stored(setting), None, "{value:?} is still in the file");
        }
    }

    #[test]
    fn a_switch_reads_the_way_the_game_does() {
        for on in ["True", "true", "YES", "1", " 1 ", "2", "-1"] {
            assert!(is_true(on), "{on}");
        }
        for off in ["False", "no", "0", "", "off", "On", "x"] {
            assert!(!is_true(off), "{off}");
        }
        let switch = catalog::all()
            .iter()
            .find(|s| s.kind == Kind::Bool && s.default.eq_ignore_ascii_case("false"))
            .expect("a switch that is off by default");
        assert!(
            same_as_default(switch, "0") && same_as_default(switch, "False") && !same_as_default(switch, "1"),
            "1 is on, as the game reads it"
        );
    }

    #[test]
    fn a_negative_multiplier_is_refused_and_a_search_with_a_space_is_still_a_search() {
        assert!(number_fits(Kind::Float, " 1.5 ") && number_fits(Kind::Float, "0"));
        assert!(!number_fits(Kind::Float, "-3") && !number_fits(Kind::Float, "nan"));
        assert!(number_fits(Kind::Int, "-3"), "a whole number row is as it was");
        assert!(shows_one_group("  ", false, None), "spaces alone are no search");
        assert!(!shows_one_group(" rate ", false, None));
    }

    #[test]
    fn remove_it_from_the_file_never_clears_the_apps_passwords() {
        let ctx = egui::Context::default();
        let (mut app, _root, dir) = app_with_files(&ctx, "remove-password");
        let user = dir.join("GameUserSettings.ini");
        let text = ini::set(
            &app.settings.text["GameUserSettings.ini"],
            "ServerSettings",
            "ServerAdminPassword",
            "from-file",
        );
        let text = ini::set(&text, "ServerSettings", "ServerPassword", "join-from-file");
        std::fs::write(&user, &text).unwrap();
        {
            let mut config = app.engine.config();
            config.servers[0].rcon_password = "admin-secret".into();
            config.servers[0].server_password = "join-secret".into();
        }
        let server = app.engine.server(0).unwrap();
        app.settings.apply(read_files(&server), 0, &server.endpoint);
        assert!(app.remove_from_file(0, "GameUserSettings.ini", "ServerSettings", "ServerAdminPassword"));
        assert!(app.remove_from_file(0, "GameUserSettings.ini", "ServerSettings", "ServerPassword"));
        let config = app.engine.config();
        assert_eq!(
            (config.servers[0].rcon_password.as_str(), config.servers[0].server_password.as_str()),
            ("admin-secret", "join-secret"),
            "the app's passwords are not the file's lines"
        );
        drop(config);
        let now = std::fs::read_to_string(&user).unwrap();
        assert!(
            !now.contains("ServerAdminPassword") && !now.contains("ServerPassword"),
            "the lines are out of the file: {now}"
        );
        // A password this server lost isn't started without it, and the line may be all that is left of it.
        std::fs::write(&user, &text).unwrap();
        {
            let mut config = app.engine.config();
            config.servers[0].rcon_password.clear();
            config.servers[0].missing_secrets = vec!["The admin password".into()];
        }
        let server = app.engine.server(0).unwrap();
        app.settings.apply(read_files(&server), 0, &server.endpoint);
        assert!(app.engine.server(0).unwrap().start_hold().is_some());
        assert!(
            !app.remove_from_file(0, "GameUserSettings.ini", "ServerSettings", "ServerAdminPassword"),
            "the line is the stand-in password and stays"
        );
        assert!(std::fs::read_to_string(&user).unwrap().contains("ServerAdminPassword=from-file"));
    }

    #[test]
    fn an_outside_edit_is_reviewed_and_merged_and_a_second_one_returns_to_review() {
        let ctx = egui::Context::default();
        super::super::theme::apply(&ctx);
        let (mut app, _root, dir) = app_with_files(&ctx, "raw-review");
        let game = dir.join("Game.ini");
        let server = app.engine.server(0).unwrap();
        // An encoding mark, Windows line ends, a comment and a repeated key, as another editor saved them.
        let saved =
            |a: &str, c: &str| format!("\u{feff}[/script/shootergame.shootergamemode]\r\n; note\r\nA={a}\r\nB=1\r\nB=2\r\nC={c}\r\n");
        std::fs::write(&game, saved("1", "1")).unwrap();
        app.settings.apply(read_files(&server), 0, &server.endpoint);
        let typed = app.settings.text["Game.ini"].replace("A=1", "A=typed").replace("C=1", "C=typed");
        (app.settings.raw_file, app.settings.raw_text, app.settings.raw_dirty) = (0, typed, true);
        write_outside(&game, &saved("1", "outside\r\nD=new"));
        assert!(!app.save_raw(0, &server, false) && app.settings.raw_outside, "the save is refused");
        write_outside(&game, &saved("1", "outside again\r\nD=new"));
        for _ in 0..2 {
            assert!(
                !app.save_raw(0, &server, false),
                "repeating Save must not approve a fresh disk revision"
            );
        }
        assert_eq!(std::fs::read_to_string(&game).unwrap(), saved("1", "outside again\r\nD=new"));
        write_outside(&game, &saved("1", "outside\r\nD=new"));
        app.settings.begin_review(&server).load(read_editor_files(&server));
        let drawn = crate::ui::tests::draw_headless(&ctx, egui::vec2(1000.0, 900.0), Vec::new(), &mut |ui| {
            app.review_panel(ui, 0, &server, false, false)
        })
        .text;
        assert!(
            ["Keep disk", "C=typed", "C=outside", "A=typed"]
                .iter()
                .all(|shown| drawn.contains(shown)),
            "{drawn}"
        );
        assert!(!app.apply_review(&ctx, 0, &server, false), "an open conflict saves nothing");
        assert_eq!(std::fs::read_to_string(&game).unwrap(), saved("1", "outside\r\nD=new"));
        let keep_disk = |app: &mut App| {
            let review = app.settings.work.review.as_mut().expect("the review stays open");
            assert!(review.error.is_none());
            let mut asked = 0;
            for part in &mut review.parts {
                if let merge::Change::Conflict(keep) = &mut part.change {
                    *keep = Some(merge::Version::Disk);
                    asked += 1;
                }
            }
            asked
        };
        assert_eq!(keep_disk(&mut app), 1, "only the line both changed is asked about");
        // The file changes again before the merge is saved.
        write_outside(&game, &saved("1", "outside\r\nD=newer"));
        assert!(
            !app.apply_review(&ctx, 0, &server, false),
            "the second outside edit is not written over"
        );
        assert_eq!(std::fs::read_to_string(&game).unwrap(), saved("1", "outside\r\nD=newer"));
        assert!(
            app.settings.raw_dirty && app.settings.raw_text.contains("A=typed") && app.settings.raw_text.contains("D=new\r\n"),
            "the merged draft is intact"
        );
        assert!(app.settings.work.review.is_some(), "it returns to review");
        app.settings.begin_review(&server).load(read_editor_files(&server));
        assert_eq!(keep_disk(&mut app), 0, "the edits no longer overlap");
        assert!(app.apply_review(&ctx, 0, &server, false));
        assert_eq!(
            std::fs::read_to_string(&game).unwrap(),
            saved("typed", "outside\r\nD=newer"),
            "both edits, the mark, the line ends and every other line are on disk"
        );
        assert!(!app.settings.raw_dirty && !app.settings.raw_outside && app.settings.work.review.is_none());
        assert!(
            !std::fs::read_dir(&dir)
                .unwrap()
                .flatten()
                .any(|e| e.file_name().to_string_lossy().contains("changed-outside")),
            "nothing on disk was left out, so no copy is needed"
        );
    }

    #[test]
    fn save_on_raw_files_after_an_outside_change_works_when_pressed_again() {
        let ctx = egui::Context::default();
        let (mut app, _root, dir) = app_with_files(&ctx, "raw-outside");
        let game = dir.join("Game.ini");
        let typed = "[/script/shootergame.shootergamemode]\nA=typed\n".to_string();
        (app.settings.raw_file, app.settings.raw_text, app.settings.raw_dirty) = (0, typed.clone(), true);
        write_outside(&game, "[/script/shootergame.shootergamemode]\nA=outside\n");
        assert!(
            !app.save_file(0, "Game.ini", typed.clone()),
            "the first Save is refused: the file changed"
        );
        assert!(
            app.settings.raw_dirty && app.settings.raw_text == typed,
            "the typed text is still on screen"
        );
        assert!(
            app.settings.raw_outside,
            "the page must know the file changed outside, so Save asks twice"
        );
        let kept = keep_outside_copy(&game).unwrap().expect("the file is there, so a copy is made");
        assert!(
            kept != game && std::fs::read_to_string(&kept).unwrap().contains("A=outside"),
            "the other program's file is copied aside: {kept:?}"
        );
        assert!(
            app.save_file(0, "Game.ini", typed.clone()),
            "Save, pressed again, must overwrite the file on purpose"
        );
        assert!(std::fs::read_to_string(&game).unwrap().contains("A=typed"));
        // Discarding after an outside change reads the file again, not the text a refused save put in.
        write_outside(&game, "[/script/shootergame.shootergamemode]\nA=outside\n");
        (app.settings.raw_text, app.settings.raw_dirty) = ("[/script/shootergame.shootergamemode]\nA=second\n".into(), true);
        assert!(!app.save_file(0, "Game.ini", app.settings.raw_text.clone()));
        app.settings.discard_raw_edits();
        assert!(
            !app.settings.raw_dirty && app.settings.loaded_for.is_none(),
            "the page reads the file again"
        );
    }

    #[test]
    fn a_row_says_what_waits_for_the_next_start() {
        let ctx = egui::Context::default();
        super::super::theme::apply(&ctx);
        let (mut app, _root, _) = app_with_files(&ctx, "waits-row");
        let rate = catalog::all().iter().find(|s| s.key == "XPMultiplier").unwrap();
        let says = |app: &mut App| {
            let text =
                crate::ui::tests::draw_headless(&ctx, egui::vec2(1000.0, 400.0), Vec::new(), &mut |ui| app.setting_row(ui, 0, rate)).text;
            text.lines().find(|line| line.contains("at the next start")).map(str::to_string)
        };
        let wait = |app: &App, whole: Option<&str>, edits: &[(&str, &str)]| {
            let server = &mut app.engine.config().servers[0];
            server.pending_files = whole.map(|text| [rate.file.to_string(), text.to_string()]).into_iter().collect();
            server.pending_ini = edits
                .iter()
                .map(|(key, value)| [rate.file.into(), rate.section.into(), (*key).into(), (*value).into()])
                .collect();
        };
        app.settings.set(rate, "2");
        assert_eq!(says(&mut app), None, "nothing waits");
        wait(&app, None, &[(rate.key, "3")]);
        assert_eq!(says(&mut app).as_deref(), Some("3 at the next start"));
        app.settings.set(rate, "3.0");
        assert_eq!(says(&mut app), None, "the file holds it already");
        app.settings.set(rate, "2");
        assert_eq!(
            says(&mut app).as_deref(),
            Some("3 at the next start"),
            "the game wrote its old value back"
        );
        wait(&app, None, &[(rate.key, "3"), ("xpmultiplier", "5")]);
        assert_eq!(
            says(&mut app).as_deref(),
            Some("5 at the next start"),
            "the last one counts, as at the start"
        );
        wait(&app, Some("[ServerSettings]\nXPMultiplier=4\n"), &[]);
        assert_eq!(says(&mut app).as_deref(), Some("4 at the next start"));
        wait(&app, Some("[ServerSettings]\nXPMultiplier=4\n"), &[(rate.key, "6")]);
        assert_eq!(says(&mut app).as_deref(), Some("6 at the next start"));
        wait(&app, Some("[ServerSettings]\n"), &[]);
        assert_eq!(
            says(&mut app),
            Some("Game default at the next start".to_string()),
            "a file without it leaves the game its default"
        );
        wait(&app, None, &[("TamingSpeedMultiplier", "9")]);
        assert_eq!(says(&mut app), None, "another setting's");
    }

    #[test]
    fn one_servers_finished_reset_never_refreshes_another_servers_page() {
        let refresh = Refresh::default();
        refresh.mark("a", true);
        refresh.mark("a", false);
        assert_eq!(refresh.take("b"), None, "B's page must not read A's mark");
        assert_eq!(refresh.take("a"), Some(true), "a completed reset replaced A's files");
        assert_eq!(refresh.take("a"), None, "once");
        refresh.mark("a", false);
        assert_eq!(refresh.take("a"), Some(false), "a failed reset preserves any offers");
    }

    #[test]
    fn values_typed_before_a_file_changed_outside_can_be_put_back() {
        use crate::ui::tests::{click_named, draw_headless, TALL};
        let ctx = egui::Context::default();
        super::super::theme::apply(&ctx);
        let (mut app, _root, dir) = app_with_files(&ctx, "pri413");
        app.screenshot = None;
        let rate = catalog::all().iter().find(|s| s.key == "XPMultiplier").unwrap();
        let user = dir.join(rate.file);
        let said = format!("{} 7", catalog::pretty(rate.key));
        for (put_back, outside) in [(true, "first"), (false, "second")] {
            app.change(0, rate, "7");
            write_outside(&user, &format!("[ServerSettings]\nB={outside}\n"));
            assert!(!app.flush_settings(), "the other program's change stays");
            let until = Instant::now() + Duration::from_secs(10);
            let mut text = String::new();
            while Instant::now() < until && !(app.settings.loaded_for == Some(0) && app.settings.text[rate.file].contains(outside)) {
                text = draw_headless(&ctx, TALL, Vec::new(), &mut |ui| app.game_settings(ui, 0)).text;
                std::thread::sleep(Duration::from_millis(10));
            }
            text.push_str(&draw_headless(&ctx, TALL, Vec::new(), &mut |ui| app.game_settings(ui, 0)).text);
            assert!(text.replace('\n', " ").contains(&said), "what was typed is still there: {text}");
            assert!(app.settings_would_be_lost(), "so the close asks first");
            assert_eq!(app.settings.value(rate), rate.default, "the page shows the file");
            click_named(&ctx, TALL, if put_back { "Put back" } else { "Dismiss" }, &mut |ui| {
                app.game_settings(ui, 0)
            });
            assert!(app.flush_settings());
            let now = std::fs::read_to_string(&user).unwrap();
            assert!(
                now.contains(&format!("B={outside}")) && now.contains("XPMultiplier=7") == put_back,
                "{now}"
            );
            assert!(!app.settings_would_be_lost());
            assert!(draw_headless(&ctx, TALL, Vec::new(), &mut |ui| app.game_settings(ui, 0))
                .named("Put back")
                .is_none());
        }
        // A value that was saved isn't offered when a later one can't be.
        app.change(0, rate, "8");
        assert!(app.flush_settings());
        let taming = catalog::all().iter().find(|s| s.key == "TamingSpeedMultiplier").unwrap();
        app.change(0, taming, "9");
        write_outside(&user, "[ServerSettings]\nB=third\n");
        assert!(!app.flush_settings());
        let left = &app.settings.left_out[&app.engine.server(0).unwrap().endpoint];
        assert_eq!(
            left.iter()
                .map(|(setting, value)| (setting.key, value.as_str()))
                .collect::<Vec<_>>(),
            [("TamingSpeedMultiplier", "9")]
        );
    }

    #[test]
    fn close_after_typing_asks_about_the_conflict_it_just_found() {
        let ctx = egui::Context::default();
        let (mut app, _root, dir) = app_with_files(&ctx, "pri413-close");
        app.screenshot = None;
        let rate = catalog::all().iter().find(|s| s.key == "XPMultiplier").unwrap();
        app.change(0, rate, "7");
        write_outside(&dir.join(rate.file), "[ServerSettings]\nXPMultiplier=5\n");
        let mut raw = egui::RawInput::default();
        raw.viewports
            .entry(egui::ViewportId::ROOT)
            .or_default()
            .events
            .push(egui::ViewportEvent::Close);
        ctx.run_ui(raw, |ui| app.confirm_close(ui.ctx())).textures_delta.clear();
        assert!(
            matches!(app.dialog, Some(Dialog::ConfirmClose)),
            "closing before autosave must offer to keep the edit"
        );
    }

    #[test]
    fn newer_edits_retire_only_the_offers_they_replace() {
        use crate::ui::tests::{draw_headless, TALL};
        let ctx = egui::Context::default();
        let (mut app, _root, dir) = app_with_files(&ctx, "pri413-newer");
        let rate = catalog::all().iter().find(|s| s.key == "XPMultiplier").unwrap();
        let taming = catalog::all().iter().find(|s| s.key == "TamingSpeedMultiplier").unwrap();
        let server = app.engine.server(0).unwrap();
        app.change(0, rate, "7");
        app.change(0, taming, "9");
        write_outside(&dir.join(rate.file), "[ServerSettings]\nXPMultiplier=5\n");
        assert!(!app.flush_settings());
        app.settings.apply(read_files(&server), 0, &server.endpoint);
        app.change(0, rate, "8");
        assert!(app.flush_settings());
        let banner = draw_headless(&ctx, TALL, Vec::new(), &mut |ui| app.left_out_banner(ui, 0, &server.endpoint));
        assert!(
            !banner.text.contains(&format!("{} 7", catalog::pretty(rate.key))),
            "a newer edit retired the XP offer"
        );
        assert!(banner.text.contains(&format!("{} 9", catalog::pretty(taming.key))));
        assert!(app.save_file(0, rate.file, "[ServerSettings]\nTamingSpeedMultiplier=3\n".into()));
        assert!(!app.settings_would_be_lost(), "the whole-file save superseded the other offer");
    }

    #[test]
    fn an_import_conflict_keeps_the_rows_it_would_replace() {
        let ctx = egui::Context::default();
        let (mut app, _root, dir) = app_with_files(&ctx, "pri413-import");
        let rate = catalog::all().iter().find(|s| s.key == "XPMultiplier").unwrap();
        let server = app.engine.server(0).unwrap();
        app.change(0, rate, "7");
        let path = dir.join(rate.file);
        let outside = "[ServerSettings]\nXPMultiplier=5\n";
        write_outside(&path, outside);
        let imported = "[ServerSettings]\nXPMultiplier=3\n";
        app.finish_import(0, rate.file, imported.into());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), outside);
        let rows = &app.settings.left_out[&server.endpoint];
        assert_eq!(
            rows.iter().map(|(row, value)| (row.key, value.as_str())).collect::<Vec<_>>(),
            [(rate.key, "7")]
        );

        app.settings.apply(read_files(&server), 0, &server.endpoint);
        app.change(0, rate, "8");
        app.finish_import(0, rate.file, imported.into());
        assert_eq!(
            ini::get(&std::fs::read_to_string(path).unwrap(), rate.section, rate.key).as_deref(),
            Some("3")
        );
        assert!(app.settings.typed[slot(rate.file)].is_empty());
        assert!(!app.settings.has_offers(&server.endpoint));
    }

    #[test]
    fn only_unwritten_rows_survive_a_raw_conflict_and_discard() {
        use crate::ui::tests::{draw_headless, TALL};
        let ctx = egui::Context::default();
        let (mut app, _root, dir) = app_with_files(&ctx, "pri413-raw");
        let rate = catalog::all().iter().find(|s| s.key == "XPMultiplier").unwrap();
        let taming = catalog::all().iter().find(|s| s.key == "TamingSpeedMultiplier").unwrap();
        let server = app.engine.server(0).unwrap();
        app.change(0, rate, "7");
        app.engine.flush_ini_edits(Some(&server.endpoint));
        app.change(0, taming, "9");
        write_outside(&dir.join(rate.file), "[ServerSettings]\nXPMultiplier=5\n");
        app.settings.raw_file = slot(rate.file);
        app.settings.raw_dirty = true;
        assert!(!app.flush_settings());
        app.settings.discard_raw_edits();
        app.settings.apply(read_files(&server), 0, &server.endpoint);
        let banner = draw_headless(&ctx, TALL, Vec::new(), &mut |ui| app.left_out_banner(ui, 0, &server.endpoint));
        assert!(
            banner.text.contains(&format!("{} 9", catalog::pretty(taming.key))),
            "discarding raw edits preserves the unsaved row"
        );
        assert!(
            !banner.text.contains(&format!("{} 7", catalog::pretty(rate.key))),
            "the earlier autosave already saved XP"
        );
    }

    #[test]
    fn managed_admin_rows_agree_with_the_start() {
        use crate::ui::tests::{draw_headless, TALL};
        let ctx = egui::Context::default();
        let (mut app, _root, dir) = app_with_files(&ctx, "ui326-admin");
        let url = catalog::all().iter().find(|s| s.key == "AdminListURL").unwrap();
        let interval = catalog::all().iter().find(|s| s.key == "UpdateAllowedCheatersInterval").unwrap();
        app.settings.set(interval, "30");
        app.engine.config().servers[0].manage_admins = true;
        app.engine.config().servers[0].pending_files =
            vec![[url.file.into(), "[ServerSettings]\nUpdateAllowedCheatersInterval=600\n".into()]];
        let text = |app: &mut App, setting: &'static Setting| {
            draw_headless(&ctx, TALL, Vec::new(), &mut |ui| app.setting_row(ui, 0, setting)).text
        };
        let server = app.engine.server(0).unwrap();
        launch::apply_ini(&server, 0, app.engine.config().dynamic_port).unwrap();
        let next = std::fs::read_to_string(dir.join(url.file)).unwrap();
        let actual: String = ini::get(&next, url.section, url.key).unwrap().chars().take(24).collect();
        assert!(
            text(&mut app, url).contains(&format!("{actual} at the next start")),
            "the start writes the managed URL even when the queued file omits it"
        );
        assert!(
            !text(&mut app, interval).contains("at the next start"),
            "the start keeps the managed interval at 30"
        );
        app.engine.config().servers[0]
            .pending_ini
            .push([url.file.into(), interval.section.into(), interval.key.into(), "91".into()]);
        assert!(text(&mut app, interval).contains("91 at the next start"));
        app.engine.config().servers[0]
            .pending_ini
            .push(["Game.ini".into(), "".into(), "Example".into(), "1".into()]);
        let server = app.engine.server(0).unwrap();
        assert_eq!(
            launch::apply_ini(&server, 0, app.engine.config().dynamic_port).unwrap_err().kind(),
            std::io::ErrorKind::InvalidData
        );
        assert!(
            !text(&mut app, interval).contains("at the next start"),
            "an invalid entry in the other file prevents all writes"
        );
        app.engine.config().servers[0].pending_files.clear();
        app.engine.config().servers[0].pending_ini.clear();
        text(&mut app, url);
        assert!(
            app.settings.waiting_cache.is_none(),
            "applying or dropping the queue releases its cached server and files"
        );
    }

    #[test]
    fn the_live_probe_types_and_renders_the_xp_row() {
        let ctx = egui::Context::default();
        let (app, _root, dir) = app_with_files(&ctx, "ui326-live-row");
        app.engine.live()[0].state = State::Running;
        let observed = App::live_xp_row_across_stop(app.engine.clone(), || {
            app.engine.live()[0].state = State::Stopped;
            write_outside(&dir.join("GameUserSettings.ini"), "[ServerSettings]\nXPMultiplier=2.5\n");
        });
        assert!(observed.contains("7.125 at the next start"));
    }

    #[test]
    fn reg_polling_the_file_times_reuses_one_thread() {
        let ctx = egui::Context::default();
        let (mut app, _root, _dir) = app_with_files(&ctx, "mem-ui-stamps");
        let server = app.engine.server(0).unwrap();
        let before = crate::background::started_here();
        for _ in 0..5 {
            let deadline = Instant::now() + Duration::from_secs(60);
            while app.settings.poll_stamps(&server, &ctx).is_none() {
                assert!(Instant::now() < deadline, "the file times never came back");
                std::thread::sleep(Duration::from_millis(5));
            }
            // As though a second had passed.
            app.settings.stamps_checked = None;
        }
        assert_eq!(crate::background::started_here() - before, 1, "one thread for every look");
    }

    #[test]
    fn a_rewrite_seen_while_stopping_is_reloaded_once_stopped() {
        use crate::ui::tests::{draw_headless, TALL};
        let ctx = egui::Context::default();
        let (mut app, _root, dir) = app_with_files(&ctx, "ui326-stop-poll");
        let server = app.engine.server(0).unwrap();
        let before = app.settings.stamps;
        app.engine.live()[0].state = State::Stopping;
        write_outside(&dir.join("GameUserSettings.ini"), "[ServerSettings]\nXPMultiplier=2.5\n");
        let after = launch::ini_stamps(&server);
        app.settings.checking = Some(Arc::new(Mutex::new(Some(after))));
        draw_headless(&ctx, TALL, Vec::new(), &mut |ui| app.game_settings(ui, 0));
        assert_eq!(app.settings.stamps, before, "the file hasn't been read yet");
        app.engine.live()[0].state = State::Stopped;
        app.settings.checking = Some(Arc::new(Mutex::new(Some(after))));
        draw_headless(&ctx, TALL, Vec::new(), &mut |ui| app.game_settings(ui, 0));
        assert!(app.settings.loaded_for.is_none(), "the page now requests the rewritten file");
    }

    #[test]
    fn a_pending_reload_does_not_offer_put_back_on_the_stale_page() {
        use crate::ui::tests::{draw_headless, TALL};
        let ctx = egui::Context::default();
        let (mut app, _root, dir) = app_with_files(&ctx, "pri413-reload");
        let rate = catalog::all().iter().find(|s| s.key == "XPMultiplier").unwrap();
        let server = app.engine.server(0).unwrap();
        app.change(0, rate, "7");
        write_outside(&dir.join(rate.file), "[ServerSettings]\nXPMultiplier=5\n");
        assert!(!app.flush_settings());
        app.settings.checking = Some(Arc::new(Mutex::new(Some(launch::ini_stamps(&server)))));
        let page = draw_headless(&ctx, TALL, Vec::new(), &mut |ui| app.game_settings(ui, 0));
        assert!(
            page.named("Put back").is_none(),
            "stale rows cannot accept a click while the reload starts"
        );
        app.settings.apply(read_files(&server), 0, &server.endpoint);
        let page = draw_headless(&ctx, TALL, Vec::new(), &mut |ui| app.game_settings(ui, 0));
        assert!(page.named("Put back").is_some());
    }

    #[test]
    fn removing_a_row_supersedes_it_before_a_conflicting_save() {
        use crate::ui::tests::{draw_headless, TALL};
        let ctx = egui::Context::default();
        let (mut app, _root, dir) = app_with_files(&ctx, "pri413-remove");
        let rate = catalog::all().iter().find(|s| s.key == "XPMultiplier").unwrap();
        let taming = catalog::all().iter().find(|s| s.key == "TamingSpeedMultiplier").unwrap();
        let server = app.engine.server(0).unwrap();
        app.change(0, rate, "7");
        app.change(0, taming, "9");
        write_outside(&dir.join(rate.file), "[ServerSettings]\nB=outside\n");
        assert!(!app.remove_from_file(0, rate.file, rate.section, rate.key));
        app.settings.apply(read_files(&server), 0, &server.endpoint);
        let banner = draw_headless(&ctx, TALL, Vec::new(), &mut |ui| app.left_out_banner(ui, 0, &server.endpoint));
        assert!(banner.text.contains(&format!("{} 9", catalog::pretty(taming.key))));
        assert!(
            !banner.text.contains(&format!("{} 7", catalog::pretty(rate.key))),
            "Reset superseded the earlier typed value"
        );
    }

    #[test]
    fn reset_this_page_is_off_wherever_the_list_is_not_one_group() {
        assert!(shows_one_group("", false, None));
        assert!(!shows_one_group("rate", false, None));
        assert!(!shows_one_group("", true, None));
        assert!(
            !shows_one_group("", false, Some(Play::Pve)),
            "the PvE and PvP filters list settings from every group"
        );
        let ctx = egui::Context::default();
        let (mut app, _root, _) = app_with_files(&ctx, "reset-filtered");
        let first = &catalog::all()[0];
        let moved = if first.default == "7777" { "7778" } else { "7777" };
        app.settings.set(first, moved);
        let group = GROUPS.iter().position(|(name, _)| *name == first.group).unwrap();
        app.settings.play = Some(Play::Pvp);
        app.reset_page(0, group);
        assert_eq!(
            app.settings.value(first),
            moved,
            "a filtered list isn't the page, so nothing is reset"
        );
        app.settings.play = None;
        app.reset_page(0, group);
        assert!(same_value(&app.settings.value(first), first.default));
    }

    #[test]
    fn a_whole_file_save_that_does_not_happen_keeps_the_waiting_edits() {
        let ctx = egui::Context::default();
        let (mut app, _root, dir) = saving_app(&ctx, "queue-kept");
        let section = "/script/shootergame.shootergamemode";
        let waiting = [["Game.ini".to_string(), section.to_string(), "A".to_string(), "9".to_string()]];
        app.engine.config().servers[0].pending_ini = waiting.to_vec();
        // Something outside the app changed the file after it was read, so the save is refused.
        write_outside(&dir.join("Game.ini"), &format!("[{section}]\nA=outside\n"));
        let text = ini::set(app.settings.game_ini(), section, "A", "2");
        assert!(!app.save_file(0, "Game.ini", text.clone()));
        assert_eq!(
            app.engine.config().servers[0].pending_ini,
            waiting,
            "no saved replacement, so the old edits stay"
        );
        // Read again, the same save goes through and takes the older edits with it.
        let server = app.engine.server(0).unwrap();
        app.settings.apply(read_files(&server), 0, &server.endpoint);
        assert!(app.save_file(0, "Game.ini", text));
        assert!(app.engine.config().servers[0].pending_ini.is_empty());
    }

    #[test]
    fn a_file_that_was_written_drops_its_waiting_edits_even_if_the_other_file_failed() {
        let ctx = egui::Context::default();
        let (mut app, _root, dir) = saving_app(&ctx, "queue-per-file");
        let section = "/script/shootergame.shootergamemode";
        let mine = ["Game.ini".to_string(), section.to_string(), "A".to_string(), "9".to_string()];
        let other = [
            "GameUserSettings.ini".to_string(),
            "ServerSettings".to_string(),
            "B".to_string(),
            "9".to_string(),
        ];
        app.engine.config().servers[0].pending_ini = vec![mine, other.clone()];
        // The other file has an edit on screen too, but something outside changed it, so only it is refused.
        let edited = ini::set(&app.settings.text["GameUserSettings.ini"], "ServerSettings", "C", "1");
        app.settings.replace_file("GameUserSettings.ini", edited);
        write_outside(&dir.join("GameUserSettings.ini"), "[ServerSettings]\nB=outside\n");
        let text = ini::set(app.settings.game_ini(), section, "A", "2");
        assert!(!app.save_file(0, "Game.ini", text), "the other file wasn't saved");
        assert!(std::fs::read_to_string(dir.join("Game.ini")).unwrap().contains("A=2"));
        assert_eq!(
            app.engine.config().servers[0].pending_ini,
            [other],
            "Game.ini's edit would replay over what was just saved; the other file's stays"
        );
    }

    #[test]
    fn a_retry_that_lands_a_whole_file_clears_what_waited_for_it() {
        let ctx = egui::Context::default();
        let (mut app, root, dir) = saving_app(&ctx, "queue-retry");
        let section = "/script/shootergame.shootergamemode";
        let waiting = [["Game.ini".to_string(), section.to_string(), "A".to_string(), "9".to_string()]];
        app.engine.config().servers[0].pending_ini = waiting.to_vec();
        // The folder can't be written while a file stands where it should be.
        let (game, aside) = (root.join("ShooterGame"), root.join("aside"));
        std::fs::rename(&game, &aside).unwrap();
        std::fs::write(&game, "").unwrap();
        let text = ini::set(app.settings.game_ini(), section, "A", "2");
        assert!(!app.save_file(0, "Game.ini", text));
        assert_eq!(app.engine.config().servers[0].pending_ini, waiting, "kept while nothing is saved");
        std::fs::remove_file(&game).unwrap();
        std::fs::rename(&aside, &game).unwrap();
        // Not the save that asked: the generic retry, as the autosave or leaving the page makes it.
        assert!(app.flush_settings());
        assert!(std::fs::read_to_string(dir.join("Game.ini")).unwrap().contains("A=2"));
        assert!(
            app.engine.config().servers[0].pending_ini.is_empty(),
            "the old edit would replay over what was just saved"
        );
    }

    #[test]
    fn a_held_ini_that_gave_up_keeps_its_typed_rows() {
        let ctx = egui::Context::default();
        let (mut app, _root, _) = app_with_files(&ctx, "ini-held-page");
        let rate = catalog::all().iter().find(|s| s.key == "XPMultiplier").unwrap();
        app.change(0, rate, "7");
        assert!(app.stage_settings(None));
        let at = slot(rate.file);
        let endpoint = app.engine.server(0).unwrap().endpoint;
        let generation = app.settings.staged[at].as_ref().unwrap().generation;
        let outcome = IniOutcome {
            generation,
            stamps: Default::default(),
            revisions: Revisions::default(),
            status: IniStatus::Failed,
        };
        assert!(!app.took(&endpoint, rate.file, outcome));
        assert_eq!(app.settings.typed[at][0].1, "7");
        assert!(app.settings.staged[at].is_some());
    }

    #[test]
    fn an_older_autosave_finishing_does_not_clear_a_newer_whole_file_saves_queue() {
        let ctx = egui::Context::default();
        let (mut app, _root, _) = saving_app(&ctx, "queue-generation");
        let waiting = [[
            "Game.ini".to_string(),
            "/script/shootergame.shootergamemode".to_string(),
            "A".to_string(),
            "9".to_string(),
        ]];
        app.engine.config().servers[0].pending_ini = waiting.to_vec();
        let endpoint = app.engine.server(0).unwrap().endpoint;
        app.settings.replace_file("Game.ini", "[S]\nA=2\n".into());
        assert!(app.stage_settings(Some(("Game.ini", true))));
        let generation = app.settings.staged[0].as_ref().unwrap().generation;
        assert!(app.took(
            &endpoint,
            "Game.ini",
            IniOutcome {
                generation: generation - 1,
                stamps: Default::default(),
                revisions: Revisions::default(),
                status: IniStatus::Saved,
            }
        ));
        assert_eq!(app.engine.config().servers[0].pending_ini, waiting);
        assert!(app.settings.staged[0].is_some());
        assert!(app.flush_settings());
        assert!(app.engine.config().servers[0].pending_ini.is_empty());
        assert!(app.settings.staged[0].is_none());
    }

    #[test]
    fn a_running_servers_whole_file_waits_for_its_next_start_only_after_a_checked_read() {
        let ctx = egui::Context::default();
        let (mut app, root, _) = saving_app(&ctx, "queue-running");
        app.engine.live()[0].state = State::Running;
        // The folder can't be written while a file stands where it should be.
        let (game, aside) = (root.join("ShooterGame"), root.join("aside"));
        std::fs::rename(&game, &aside).unwrap();
        std::fs::write(&game, "").unwrap();
        let text = ini::set(app.settings.game_ini(), "/script/shootergame.shootergamemode", "A", "2");
        assert!(!app.save_file(0, "Game.ini", text.clone()));
        assert!(app.engine.config().servers[0].pending_files.is_empty());
        app.engine.live()[0].state = State::Stopped;
        std::fs::remove_file(&game).unwrap();
        std::fs::rename(&aside, &game).unwrap();
    }

    #[test]
    fn running_raw_save_queues_a_durable_copy_without_rewriting_disk() {
        let ctx = egui::Context::default();
        let (mut app, root, dir) = saving_app(&ctx, "queue-only");
        app.engine.live()[0].state = State::Running;
        let path = dir.join("Game.ini");
        let before = std::fs::read(&path).unwrap();
        let text = ini::set(app.settings.game_ini(), usual_section("Game.ini"), "A", "7");
        assert!(app.save_file(0, "Game.ini", text.clone()));
        assert_eq!(std::fs::read(&path).unwrap(), before);
        let server = app.engine.server(0).unwrap();
        assert_eq!(server.pending_files, [["Game.ini".to_string(), text.clone()]]);
        assert_eq!(launch::queued_over(&server, "Game.ini", "stale"), Some(text));
        assert!(root.join("settings.json").is_file());
    }

    #[test]
    fn editor_reopens_a_waiting_file_with_shutdown_changes_and_rejects_conflicts() {
        let ctx = egui::Context::default();
        let (mut app, _root, dir) = saving_app(&ctx, "reopen-guard");
        let file = "Game.ini";
        let path = dir.join(file);
        let before = std::fs::read_to_string(&path).unwrap();
        app.engine.live()[0].state = State::Running;
        assert!(app.save_file(0, file, before.replace("A=1", "A=2")));
        app.engine.live()[0].state = State::Stopped;
        let server = app.engine.server(0).unwrap();
        std::fs::write(&path, before.replace("A=1", "A=9")).unwrap();
        assert!(read_editor_files(&server).error.is_some());
        std::fs::write(&path, format!("{before}B=9\n")).unwrap();
        let read = read_editor_files(&server);
        assert_eq!(read.error, None);
        app.settings.apply(read, 0, &server.endpoint);
        let draft = app.settings.game_ini().to_owned();
        assert!(draft.contains("A=2") && draft.contains("B=9"));
        assert!(app.save_file(0, file, format!("{draft}C=7\n")));
        let disk = std::fs::read_to_string(path).unwrap();
        assert!(disk.contains("A=2") && disk.contains("B=9") && disk.contains("C=7"));
    }

    #[test]
    fn guarded_file_survives_guided_batch_and_shared_copies() {
        let ctx = egui::Context::default();
        let (mut app, _root, dir) = saving_app(&ctx, "guard-key");
        let file = "Game.ini";
        let path = dir.join(file);
        let before = std::fs::read_to_string(&path).unwrap();
        app.engine.live()[0].state = State::Running;
        let draft = before.replace("A=1", "A=2");
        assert!(app.save_file(0, file, draft.clone()));
        app.engine.live()[0].state = State::Stopped;
        let row = catalog::all().iter().find(|s| s.file == file).unwrap();
        // A single value waits beside the guarded file, which stays as it was sealed, and goes over it at the start.
        let waits = |app: &App| {
            app.engine
                .server(0)
                .unwrap()
                .pending_ini
                .iter()
                .map(|row| row[3].clone())
                .collect::<Vec<_>>()
        };
        app.change(0, row, "7");
        assert_eq!(waits(&app), ["7"]);
        assert!(app.apply_batch(0, &[(row, "8")]));
        assert_eq!(waits(&app), ["8"]);
        assert_eq!(app.settings.stored(row).as_deref(), Some("8"));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), before);
        let shared = app.engine.server(0).unwrap().folder;
        app.engine.config().servers[1].folder = shared;
        for target in [0, 1] {
            app.copy_picked(file, &ini::entries("[Other]\nC=7\n"), &[target]);
            let waited = Instant::now();
            while app.engine.state_of(target) != Some(State::Stopped) {
                assert!(waited.elapsed() < Duration::from_secs(20));
                std::thread::sleep(Duration::from_millis(10));
            }
            assert_eq!(std::fs::read_to_string(&path).unwrap(), before);
            assert_eq!(
                crate::ini_guard::prepare(&app.engine.server(0).unwrap(), file)
                    .unwrap()
                    .unwrap()
                    .text,
                draft
            );
        }
    }

    #[test]
    fn a_broken_import_leaves_the_queue_raw_draft_and_destination_untouched() {
        let ctx = egui::Context::default();
        let (mut app, root, dir) = saving_app(&ctx, "reject-settings-import");
        let name = "Game.ini";
        let chosen = root.join(name);
        let path = dir.join(name);
        let before = std::fs::read(&path).unwrap();
        let queued = vec![[name.to_owned(), "[Mod]\nRate=7\n".to_owned()]];
        app.engine.config().servers[0].pending_files.clone_from(&queued);
        app.settings.raw_file = slot(name);
        app.settings.raw_dirty = true;
        app.settings.raw_text = "[Mod]\nUnsaved=3".into();
        for invalid in [
            &b""[..],
            b" \r\n",
            b"; ignore=1\n# comments",
            b"[Mod]\n",
            b"[Mod]\nGood=1\n[Broken",
            b"[Mod]\nMissingValue",
            b"[Mod]\nRate=(Value=5",
            b"[Mod]\nNUL=\0",
            b"\xff\xfea",
            b"\xef\xbb\xbf[Mod]\nBad=\xe9",
        ] {
            std::fs::write(&chosen, invalid).unwrap();
            app.import_ini(0, &chosen);
            assert!(app.dialog.is_none());
            assert_eq!(std::fs::read(&path).unwrap(), before);
            assert_eq!(app.engine.config().servers[0].pending_files, queued);
            assert!(app.settings.raw_dirty);
            assert_eq!(app.settings.raw_text, "[Mod]\nUnsaved=3");
        }
        std::fs::write(&chosen, b"[CustomMod]\r\nLabel=Caf\xe9\r\n").unwrap();
        app.import_ini(0, &chosen);
        let Some(Dialog::ImportIni {
            text, review, approvals, ..
        }) = app.dialog.take()
        else {
            panic!("valid legacy INI")
        };
        assert_eq!(review.lines, 1);
        assert_eq!(text, "[CustomMod]\r\nLabel=Café\r\n");
        app.replace_reviewed(0, name, text.clone(), &review, approvals);
        assert_eq!(std::fs::read(&path).unwrap(), before);
        assert_eq!(app.engine.config().servers[0].pending_files, queued);
        assert!(app.settings.raw_dirty, "even a valid import may not discard unsaved work");
        app.settings.discard_raw();
        app.replace_reviewed(0, name, text, &review, approvals);
        assert_eq!(
            ini::get(&ini::read_text(&path).unwrap(), "CustomMod", "Label").as_deref(),
            Some("Café")
        );
    }

    #[test]
    fn an_ini_replacement_reviews_access_and_preserves_it_through_two_starts() {
        let ctx = egui::Context::default();
        for state in [State::Stopped, State::Running] {
            let (mut app, root, dir) = saving_app(&ctx, "review-ini-access");
            let file = "GameUserSettings.ini";
            let path = dir.join(file);
            let before = std::fs::read(&path).unwrap();
            let chosen = root.join(file);
            {
                let mut config = app.engine.config();
                let s = &mut config.servers[0];
                s.session_name = "LocalSession".into();
                s.rcon_enabled = true;
                s.rcon_port = 27711;
                s.rcon_password = "local-fixture".into();
                s.server_password.clear();
                s.extra_args.clear();
            }
            app.engine.live()[0].state = state;
            std::fs::write(&chosen, b"[SessionSettings]\nSessionName=Other\n[ServerSettings]\nServerPassword=join-fixture\nServerAdminPassword=admin-fixture\nRCONEnabled=False\nRCONPort=27222\nCustom=Caf\xe9\nCustom=Second\n").unwrap();
            app.import_ini(0, &chosen);
            let Some(Dialog::ImportIni {
                text, review, approvals, ..
            }) = app.dialog.take()
            else {
                panic!("expected review")
            };
            assert!(!review.approved(approvals));
            assert!(review.fields.contains(&("Join password", "Set".into(), "Empty".into())));
            assert!(review.fields.contains(&("RCON port", "27222".into(), "27711".into())));
            assert!(review
                .fields
                .iter()
                .all(|(_, from, to)| !from.contains("fixture") && !to.contains("fixture")));
            for partial in [[true, false], [false, true]] {
                app.replace_reviewed(0, file, text.clone(), &review, partial);
                assert_eq!(std::fs::read(&path).unwrap(), before);
                assert!(app.engine.config().servers[0].pending_files.is_empty());
            }
            app.engine.config().servers[0].rcon_port = 27712;
            app.replace_reviewed(0, file, text.clone(), &review, [true; 2]);
            assert_eq!(std::fs::read(&path).unwrap(), before);
            app.engine.config().servers[0].rcon_port = 27711;
            app.replace_reviewed(0, file, text, &review, [true; 2]);
            let mut server = app.engine.server(0).unwrap();
            assert_eq!(server.pending_files.is_empty(), state == State::Stopped);
            for pass in 0..=2 {
                if pass > 0 {
                    let applied = server.clone();
                    launch::apply_ini(&applied, 0, 8765).unwrap();
                    server.acknowledge_files(&applied);
                    assert!(server.pending_files.is_empty() && server.ini_guards.is_empty());
                }
                let saved = if pass == 0 && state == State::Running {
                    assert_eq!(std::fs::read(&path).unwrap(), before);
                    launch::queued_over(&server, file, "").expect("reviewed import queued")
                } else {
                    ini::read_text(&path).unwrap()
                };
                let value = |key| ini::get(&saved, "ServerSettings", key);
                assert!(value("ServerPassword").as_deref() == Some(""));
                assert!(value("ServerAdminPassword").as_deref() == Some("local-fixture"));
                assert_eq!(value("RCONEnabled").as_deref(), Some("True"));
                assert_eq!(value("RCONPort").as_deref(), Some("27711"));
                assert_eq!(ini::get(&saved, "SessionSettings", "SessionName").as_deref(), Some("LocalSession"));
                assert!(saved.contains("Custom=Café") && saved.contains("Custom=Second"));
            }
            app.engine.live()[0].state = State::Stopped;
        }
    }

    #[test]
    fn a_chosen_file_that_vanished_is_never_offered_as_an_empty_replacement() {
        let ctx = egui::Context::default();
        let (mut app, root, _) = app_with_files(&ctx, "import-gone");
        let chosen = root.join("Game.ini");
        app.import_ini(0, &chosen);
        assert!(app.dialog.is_none(), "there is nothing to replace the file with");
        assert!(crate::engine::lock(&app.engine.toasts).iter().any(|t| t.contains("Could not read")));
        std::fs::write(&chosen, "[S]\nRate=3\n").unwrap();
        app.import_ini(0, &chosen);
        let endpoint = app.engine.server(0).unwrap().endpoint;
        match &app.dialog {
            Some(Dialog::ImportIni {
                endpoint: for_server,
                text,
                ..
            }) => assert!(*for_server == endpoint && text == "[S]\nRate=3\n"),
            _ => panic!("the file exists, so it is offered"),
        }
    }

    #[test]
    fn nothing_is_changed_or_reported_applied_while_a_file_could_not_be_read() {
        let ctx = egui::Context::default();
        let (mut app, _root, _) = app_with_files(&ctx, "read-error");
        app.settings.read_error = Some("Game.ini couldn't be read, so saving is off: denied".into());
        let before = app.settings.text.clone();
        crate::engine::lock(&app.engine.toasts).clear();
        app.apply_preset(0, 0);
        app.reset_page(0, 0);
        let toasts: Vec<String> = crate::engine::lock(&app.engine.toasts).drain(..).map(|t| t.text).collect();
        assert!(
            !toasts.iter().any(|t| t.contains("applied") || t.contains("game default")),
            "{toasts:?}"
        );
        assert!(
            !app.settings.unsaved() && app.settings.text == before,
            "an edit that can't be saved must not be made"
        );
    }

    #[test]
    fn edits_the_drive_would_not_take_hold_up_closing_and_removing_another_server() {
        let ctx = egui::Context::default();
        let (mut app, root, _) = app_with_files_on(&ctx, "unsaved", 1);
        let text = ini::set(app.settings.game_ini(), "/script/shootergame.shootergamemode", "A", "2");
        app.settings.replace_file("Game.ini", text);
        // The folder can't be written while a file stands where it should be.
        let (game, aside) = (root.join("ShooterGame"), root.join("aside"));
        std::fs::rename(&game, &aside).unwrap();
        std::fs::write(&game, "").unwrap();
        assert!(app.settings_would_be_lost(), "closing must ask first");
        assert!(!app.remove_profile(0), "removing another server must wait for the save");
        assert_eq!(app.engine.config().servers.len(), 2);
        assert!(app.settings.unsaved());
        // Once it can be written, removing the other server keeps this one's draft with it.
        std::fs::remove_file(&game).unwrap();
        std::fs::rename(&aside, &game).unwrap();
        app.settings.raw_file = 1;
        app.settings.raw_text = "[ServerSettings]\nDraft=1\n".into();
        app.settings.raw_dirty = true;
        assert!(app.remove_profile(0));
        assert_eq!(
            app.settings.loaded_for,
            Some(0),
            "the page's edits follow their server to its new place"
        );
        assert!(app.settings.raw_dirty && app.settings.raw_text.contains("Draft=1"));
        assert!(!app.settings.unsaved(), "{:?}", crate::engine::lock(&app.engine.toasts));
    }

    #[test]
    fn advanced_without_a_folder_does_not_queue_toasts_while_drawing() {
        let ctx = egui::Context::default();
        let (mut app, _root, _) = app_with_files(&ctx, "advanced-no-folder");
        let mut server = app.engine.server(0).unwrap();
        server.folder.clear();
        app.engine.live()[0].state = State::Stopped;
        crate::engine::lock(&app.engine.toasts).clear();
        for _ in 0..3 {
            ctx.run_ui(Default::default(), |ui| app.advanced_tab(ui, 0, &server))
                .textures_delta
                .clear();
        }
        assert!(crate::engine::lock(&app.engine.toasts).is_empty());
    }

    #[test]
    fn remote_file_edits_keep_the_displayed_revision_when_a_new_read_arrives() {
        use crate::ui::tests::{draw_headless, TALL};
        let ctx = egui::Context::default();
        let (mut app, _commands) = crate::ui::client::live_host(&["iniRead", "iniEdit"], serde_json::json!({}));
        let reply = |app: &App, rev: &str| {
            let files = serde_json::json!({"files": {
                "Game.ini": {"revision": rev, "content": format!("Game {rev}")},
                "GameUserSettings.ini": {"revision": rev, "content": format!("User {rev}")}
            }});
            crate::remote_host::lock(&app.client.as_ref().unwrap().session.view).reads.insert(
                "ini:one".into(),
                crate::remote_host::Fetched {
                    at: Instant::now(),
                    result: Ok(files),
                },
            );
        };
        app.tab = 1;
        reply(&app, "r1");
        draw_headless(&ctx, TALL, Vec::new(), &mut |ui| app.game_settings(ui, 0));
        app.settings.replace_file("GameUserSettings.ini", "User edit".into());
        reply(&app, "r2");
        assert!(!app.host_save_file(1, "Game.ini"), "never save to another profile");
        assert!(app.save_game_ini(0, "Game edit".into()));
        draw_headless(&ctx, TALL, Vec::new(), &mut |ui| app.game_settings(ui, 0));
        let view = crate::remote_host::lock(&app.client.as_ref().unwrap().session.view);
        for (name, kind) in [("Game.ini", "Game"), ("GameUserSettings.ini", "User")] {
            let draft = view.ini_draft("one", name).expect("edited file");
            assert_eq!(draft.base_revision, "r1");
            assert_eq!(draft.base, format!("{kind} r1"));
            assert_eq!(draft.value, format!("{kind} edit"));
        }
    }

    #[test]
    fn game_data_waits_for_a_successful_read_before_accepting_edits() {
        use crate::ui::tests::{draw_headless, TALL};
        let ctx = egui::Context::default();
        let (mut app, _root, _) = app_with_files(&ctx, "game-data-read-error");
        app.tab = 2;
        for failed in [true, false] {
            app.settings.read_error = failed.then(|| "Could not read Game.ini".into());
            let frame = draw_headless(&ctx, TALL, Vec::new(), &mut |ui| app.game_settings(ui, 0));
            assert_eq!(frame.named("Add replacement").map(|node| node.2), Some(failed));
            assert!(!app.locked);
        }
    }

    #[test]
    fn the_raw_files_tab_takes_no_typing_while_a_file_could_not_be_read() {
        let ctx = egui::Context::default();
        let (mut app, _root, _) = app_with_files(&ctx, "raw-read-error");
        app.settings.read_error = Some("Game.ini couldn't be read, so saving is off: denied".into());
        app.tab = 1;
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1000.0, 800.0));
        let at = egui::pos2(400.0, 500.0);
        let press = |pressed| egui::Event::PointerButton {
            pos: at,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        };
        for events in [
            vec![],
            vec![egui::Event::PointerMoved(at)],
            vec![press(true)],
            vec![press(false)],
            vec![egui::Event::Text("x".into())],
            vec![],
        ] {
            let input = egui::RawInput {
                screen_rect: Some(screen),
                events,
                ..Default::default()
            };
            ctx.run_ui(input, |ui| app.game_settings(ui, 0)).textures_delta.clear();
        }
        assert!(
            !app.settings.raw_dirty && !app.settings.raw_text.contains('x'),
            "edits there could only be thrown away"
        );
    }

    #[test]
    fn removing_a_server_but_keeping_its_files_waits_for_its_unsaved_edits() {
        let ctx = egui::Context::default();
        let (mut app, root, _) = app_with_files_on(&ctx, "unsaved-own", 1);
        let text = ini::set(app.settings.game_ini(), "/script/shootergame.shootergamemode", "A", "2");
        app.settings.replace_file("Game.ini", text);
        let (game, aside) = (root.join("ShooterGame"), root.join("aside"));
        std::fs::rename(&game, &aside).unwrap();
        std::fs::write(&game, "").unwrap();
        assert!(
            !app.remove_profile(1),
            "its files stay, so the edits meant for them must not be lost quietly"
        );
        assert_eq!(app.engine.config().servers.len(), 2);
        assert!(app.settings.unsaved());
        std::fs::remove_file(&game).unwrap();
        std::fs::rename(&aside, &game).unwrap();
    }

    #[test]
    fn removing_a_profile_with_a_raw_draft_needs_consent_and_leaves_files_intact() {
        let ctx = egui::Context::default();
        let (mut app, _root, dir) = app_with_files(&ctx, "raw-removal-draft");
        let file = dir.join("Game.ini");
        let on_disk = std::fs::read(&file).unwrap();
        app.settings.raw_file = 0;
        app.settings.raw_text = "[ServerSettings]\nDraft=1\n".into();
        app.settings.raw_dirty = true;
        assert!(!app.remove_profile(0));
        assert!(app.settings.raw_unsaved() && app.settings.raw_text.contains("Draft=1"));
        assert!(app.remove_profile_confirmed(0, true));
        assert!(!app.settings.raw_unsaved());
        assert_eq!(
            std::fs::read(&file).unwrap(),
            on_disk,
            "keeping files does not silently write an unsaved draft"
        );
    }

    #[test]
    fn prepared_install_removal_rechecks_drafts_and_clears_them_only_after_commit_at_the_current_index() {
        let ctx = egui::Context::default();
        let mut app = super::super::tests::test_app(&ctx);
        let server = app.engine.server(1).unwrap();
        app.settings.loaded_for = Some(1);
        app.settings.raw_dirty = true;
        app.settings.raw_text = "[ServerSettings]\nDraft=1\n".into();
        // The original index isn't the index of the removal anymore.
        let removed = app.engine.server(0).unwrap().endpoint;
        app.engine.remove_server(0).unwrap();
        app.settings.server_removed(0, &removed);
        assert!(app
            .finish_install_removal(&server, false, |_| panic!("new drafts must not be lost"))
            .is_err());
        assert!(app
            .finish_install_removal(&server, true, |_| Err("install changed".into()))
            .is_err());
        assert!(app.settings.raw_unsaved() && app.settings.raw_text.contains("Draft=1"));
        assert_eq!(app.engine.server(0).unwrap().endpoint, server.endpoint);
        app.finish_install_removal(&server, true, |engine| {
            engine.remove_server(0)?;
            Ok(0)
        })
        .unwrap();
        assert!(!app.settings.raw_unsaved() && app.settings.loaded_for.is_none());
        assert!(app.engine.server(0).is_none());
    }

    #[test]
    fn copying_chosen_settings_to_two_servers_on_one_install_writes_their_file_once() {
        let ctx = egui::Context::default();
        let (mut app, _root, dir) = app_with_files_on(&ctx, "pick-both", 1);
        let shared = app.engine.config().servers[1].folder.clone();
        app.engine.config().servers[0].folder = shared;
        crate::engine::lock(&app.engine.toasts).clear();
        app.copy_picked("GameUserSettings.ini", &ini::entries("[ServerSettings]\nB=7\n"), &[0, 1]);
        let waited = Instant::now();
        while [0, 1].iter().any(|i| app.engine.state_of(*i) != Some(State::Stopped)) && waited.elapsed() < Duration::from_secs(20) {
            std::thread::sleep(Duration::from_millis(10));
        }
        let now = std::fs::read_to_string(dir.join("GameUserSettings.ini")).unwrap();
        assert_eq!(ini::get(&now, "ServerSettings", "B").as_deref(), Some("7"));
        let toasts: Vec<String> = crate::engine::lock(&app.engine.toasts).drain(..).map(|t| t.text).collect();
        assert!(!toasts.iter().any(|t| t.contains("Stop")), "nothing is running: {toasts:?}");
    }

    #[test]
    fn copying_chosen_settings_waits_for_every_server_that_runs_from_the_same_install() {
        let ctx = egui::Context::default();
        let (mut app, _root, dir) = app_with_files_on(&ctx, "pick-shared", 1);
        let shared = app.engine.config().servers[1].folder.clone();
        app.engine.config().servers[0].folder = shared;
        app.engine.live()[0].state = State::Running;
        app.copy_picked("GameUserSettings.ini", &ini::entries("[ServerSettings]\nB=7\n"), &[1]);
        let waited = Instant::now();
        while app.engine.state_of(1) != Some(State::Stopped) && waited.elapsed() < Duration::from_secs(20) {
            std::thread::sleep(Duration::from_millis(10));
        }
        let now = std::fs::read_to_string(dir.join("GameUserSettings.ini")).unwrap();
        assert_eq!(
            ini::get(&now, "ServerSettings", "B").as_deref(),
            Some("1"),
            "the running server reads this same file"
        );
        app.engine.live()[0].state = State::Stopped;
    }

    #[test]
    fn copying_chosen_settings_holds_each_server_while_it_writes_off_this_thread() {
        let ctx = egui::Context::default();
        let (mut app, _root, dir) = app_with_files_on(&ctx, "pick", 1);
        let user = dir.join("GameUserSettings.ini");
        // Large enough that the write is still going when the call returns.
        let filler: String = (0..100_000).map(|n| format!("Setting{n}=1\n")).collect();
        std::fs::write(&user, format!("[ServerSettings]\nB=1\n{filler}")).unwrap();
        let picked = ini::entries("[ServerSettings]\nB=7\n");
        app.copy_picked("GameUserSettings.ini", &picked, &[1]);
        assert_eq!(
            app.engine.state_of(1),
            Some(State::Busy),
            "a start must not slip in while the file is written"
        );
        let waited = Instant::now();
        while app.engine.state_of(1) != Some(State::Stopped) && waited.elapsed() < Duration::from_secs(20) {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(
            ini::get(&std::fs::read_to_string(&user).unwrap(), "ServerSettings", "B").as_deref(),
            Some("7")
        );
    }

    #[test]
    fn an_imported_settings_file_never_brings_another_servers_admin_list() {
        let ctx = egui::Context::default();
        let mut app = super::super::tests::test_app(&ctx);
        let root = crate::paths::own_dir("pri502-import");
        let dir = {
            let mut config = app.engine.config();
            config.servers[0].folder = root.display().to_string();
            config.servers[0].ini_dir()
        };
        std::fs::create_dir_all(&dir).unwrap();
        let imported = |link: &str| format!("[ServerSettings]\r\nXPMultiplier=2\r\nAdminListURL={link}\r\n");
        app.finish_import(0, "GameUserSettings.ini", imported("http://127.0.0.1:8765/adminlist/other.txt"));
        assert!(app.settings.text["GameUserSettings.ini"].contains("XPMultiplier=2"));
        assert_eq!(
            std::fs::read_to_string(dir.join("GameUserSettings.ini")).unwrap(),
            app.settings.text["GameUserSettings.ini"]
        );
        assert!(
            !app.settings.text["GameUserSettings.ini"].contains("AdminListURL"),
            "that server's admins would be admins here"
        );
        app.finish_import(0, "GameUserSettings.ini", imported("https://example.com/admins.txt"));
        assert!(
            app.settings.text["GameUserSettings.ini"].contains("example.com"),
            "a list from elsewhere is the operator's own"
        );
    }

    #[test]
    fn discard_raw_edits_reloads_after_failed_save_and_clears_stale_drafts() {
        let ctx = egui::Context::default();
        let (mut app, root, dir) = app_with_files(&ctx, "raw-failed-discard");
        let rate = catalog::all().iter().find(|s| s.key == "XPMultiplier").unwrap();
        let game_path = dir.join("Game.ini");
        let before = std::fs::read_to_string(&game_path).unwrap();
        // Make Game.ini unwriteable by swapping ShooterGame with a file.
        let (game, aside) = (root.join("ShooterGame"), root.join("aside"));
        std::fs::rename(&game, &aside).unwrap();
        std::fs::write(&game, "").unwrap();
        app.settings.raw_file = 0;
        app.settings.raw_text = "[/script/shootergame.shootergamemode]\nA=failed\n".into();
        app.settings.raw_dirty = true;
        assert!(!app.save_file(0, "Game.ini", app.settings.raw_text.clone()));
        assert!(app.settings.staged[0].is_some());
        app.settings.discard_raw_edits();
        assert!(!app.settings.raw_dirty);
        assert!(app.settings.loaded_for.is_none(), "discard after failed save reloads from disk");
        assert!(app.settings.staged[0].is_none());
        std::fs::remove_file(&game).unwrap();
        std::fs::rename(&aside, &game).unwrap();
        let server = app.engine.server(0).unwrap();
        app.settings.apply(read_files(&server), 0, &server.endpoint);
        assert_eq!(app.settings.text["Game.ini"], before);

        // Stale drafts clear on preset, replace_file, reload, and show_host_files.
        app.settings.drafts.insert(rate.key, "bad".into());
        app.apply_preset(0, 1);
        assert!(!app.settings.drafts.contains_key(rate.key));

        app.settings.drafts.insert(rate.key, "bad".into());
        app.settings
            .show_host_files(0, &server.endpoint, [("GameUserSettings.ini", "[ServerSettings]\n".into())]);
        assert!(app.settings.drafts.is_empty());

        app.settings.drafts.insert(rate.key, "bad".into());
        app.settings.reload();
        assert!(app.settings.drafts.is_empty());
    }

    #[test]
    fn preset_exclusions_keep_other_rates_and_stale_reviews_change_nothing() {
        let ctx = egui::Context::default();
        let (mut app, _root, _) = app_with_files(&ctx, "preset-review");
        let mut review = app.preset_review(1);
        let xp = review.rows[0].0;
        let taming = review.rows[1].0;
        let old_xp = app.settings.value(xp);
        review.rows[0].3 = false;
        app.apply_reviewed_preset(0, 1, &review);
        assert_eq!(app.settings.value(xp), old_xp);
        assert_eq!(app.settings.value(taming), "3");
        let prior = app.preset_review(2);
        app.settings.set(taming, "7");
        app.apply_reviewed_preset(0, 2, &prior);
        assert_eq!(app.settings.value(taming), "7");
        assert_eq!(app.settings.value(xp), old_xp);
    }

    #[test]
    fn reset_page_refuses_running_server_and_endpoint_mismatch_never_toasts() {
        let ctx = egui::Context::default();
        let (mut app, _root, _) = app_with_files(&ctx, "reset-guards");
        let rate = catalog::all().iter().find(|s| s.key == "XPMultiplier").unwrap();
        let group = GROUPS.iter().position(|(name, _)| *name == rate.group).unwrap();
        app.settings.set(rate, "9");
        app.engine.live()[0].state = State::Running;
        crate::engine::lock(&app.engine.toasts).clear();
        app.reset_page(0, group);
        assert_eq!(app.settings.value(rate), "9", "running server must not reset page");
        assert!(
            crate::engine::lock(&app.engine.toasts)
                .iter()
                .any(|t| t.text.contains("Stop the server first")),
            "running server should explain why reset was refused"
        );
        app.engine.live()[0].state = State::Stopped;
        app.settings.loaded_endpoint = Some("other-server".into());
        crate::engine::lock(&app.engine.toasts).clear();
        app.apply_preset(0, 0);
        app.reset_page(0, group);
        let toasts: Vec<String> = crate::engine::lock(&app.engine.toasts).drain(..).map(|t| t.text).collect();
        assert!(
            !toasts.iter().any(|t| t.contains("applied") || t.contains("game default")),
            "mismatched endpoint must not toast success: {toasts:?}"
        );
    }

    #[test]
    fn guided_about_and_rows_show_provenance_no_default_and_undocumented_values() {
        use crate::ui::tests::{click_named, draw_headless};
        let ctx = egui::Context::default();
        super::super::theme::apply(&ctx);
        let (mut app, _root, dir) = app_with_files(&ctx, "guided-provenance");
        let size = egui::vec2(760., 620.);

        let dragontopia = catalog::all().iter().find(|s| s.key == "MaxActiveDTGoldIslands").unwrap();
        let mut draw_dt = |ui: &mut Ui| app.setting_row(ui, 0, dragontopia);
        click_named(&ctx, size, &format!("About {}", dragontopia.label), &mut draw_dt);
        let dt_frame = draw_headless(&ctx, size, Vec::new(), &mut draw_dt);
        for expected in [
            "Source   hypernatrema.com",
            "Tested build   ASA 103.5 (build 27513674)",
            "Evidence date   19 Dec 2026",
            "Gameplay effect unverified",
            "Game default unknown",
            "Open setting reference",
        ] {
            assert!(dt_frame.text.contains(expected), "missing {expected} in:\n{}", dt_frame.text);
        }
        assert!(line(&dir.join(dragontopia.file), dragontopia).is_none());
        assert!(!app.settings.unsaved());

        let no_source = catalog::all().iter().find(|s| s.key == "bChatShowSteamName").unwrap();
        let ctx_ns = egui::Context::default();
        super::super::theme::apply(&ctx_ns);
        let mut draw_ns = |ui: &mut Ui| app.setting_row(ui, 0, no_source);
        click_named(&ctx_ns, size, &format!("About {}", no_source.label), &mut draw_ns);
        let ns_frame = draw_headless(&ctx_ns, size, Vec::new(), &mut draw_ns);
        for expected in [
            "Source   Not documented",
            "Tested build   Not documented",
            "Evidence date   Not documented",
        ] {
            assert!(ns_frame.text.contains(expected), "missing {expected} in:\n{}", ns_frame.text);
        }
        assert!(!ns_frame.text.contains("Open setting reference"));

        let devkit = catalog::all().iter().find(|s| s.key == "bDisableGenesisMissions").unwrap();
        let ctx_dk = egui::Context::default();
        super::super::theme::apply(&ctx_dk);
        let mut draw_dk = |ui: &mut Ui| app.setting_row(ui, 0, devkit);
        click_named(&ctx_dk, size, &format!("About {}", devkit.label), &mut draw_dk);
        let dk_frame = draw_headless(&ctx_dk, size, Vec::new(), &mut draw_dk);
        for expected in [
            "Source   hypernatrema.com",
            "Tested build   Not documented",
            "Evidence date   Not documented",
            "DevKit reference only",
        ] {
            assert!(dk_frame.text.contains(expected), "missing {expected} in:\n{}", dk_frame.text);
        }

        // Stored undocumented switch and numeric values are flagged visibly without overwriting them.
        let switch_row = catalog::all().iter().find(|s| s.key == "EnablePvPGamma").unwrap();
        let user_text = "[ServerSettings]\nEnablePvPGamma=On\n".to_owned();
        let game_text = "[/script/shootergame.shootergamemode]\nMaxActiveDTGoldIslands=-5\n".to_owned();
        app.settings.text.insert("GameUserSettings.ini", user_text.clone());
        app.settings.text.insert("Game.ini", game_text.clone());
        app.settings.text_changed();
        app.settings.stored_cache.1.clear();

        let ctx_vals = egui::Context::default();
        super::super::theme::apply(&ctx_vals);
        let switch_frame = draw_headless(&ctx_vals, size, Vec::new(), &mut |ui| app.setting_row(ui, 0, switch_row));
        assert!(switch_frame.text.contains("Undocumented value"), "{}", switch_frame.text);
        assert_eq!(app.settings.text["GameUserSettings.ini"], user_text);

        let num_frame = draw_headless(&ctx_vals, size, Vec::new(), &mut |ui| app.setting_row(ui, 0, dragontopia));
        assert!(num_frame.text.contains("Undocumented value"), "{}", num_frame.text);
        assert_eq!(app.settings.text["Game.ini"], game_text);
    }

    #[test]
    fn preset_and_group_edits_preserve_unrelated_settings_and_unknown_defaults() {
        let ctx = egui::Context::default();
        let (mut app, _root, dir) = app_with_files(&ctx, "preset-group-preserve");
        let unknown_default = catalog::all().iter().find(|s| s.key == "MaxActiveDTGoldIslands").unwrap();
        let unrelated = catalog::all().iter().find(|s| s.key == "HarvestHealthMultiplier").unwrap();
        app.change(0, unrelated, "4.5");
        assert!(app.flush_settings());

        let mut review = app.preset_review(1);
        review.rows[0].3 = false;
        app.apply_reviewed_preset(0, 1, &review);
        assert!(app.flush_settings());

        assert_eq!(line(&dir.join(unrelated.file), unrelated).as_deref(), Some("4.5"));
        assert!(line(&dir.join(unknown_default.file), unknown_default).is_none());
        assert!(std::fs::read_to_string(dir.join("Game.ini")).unwrap().contains("A=1"));
        assert!(std::fs::read_to_string(dir.join("GameUserSettings.ini")).unwrap().contains("B=1"));
    }

    #[test]
    fn add_custom_honors_user_repeatable_settings() {
        let ctx = egui::Context::default();
        let (mut app, _root, dir) = app_with_files(&ctx, "custom-repeatable");
        app.engine.config().repeatable_settings.push("CustomRepeatKey".into());
        app.settings.add_file = 0;
        app.settings.add_section = "/script/shootergame.shootergamemode".into();
        app.settings.add_key = "CustomRepeatKey".into();
        app.settings.add_value = "first".into();
        app.add_custom(0);
        app.settings.add_key = "CustomRepeatKey".into();
        app.settings.add_value = "second".into();
        app.add_custom(0);
        let on_disk = std::fs::read_to_string(dir.join("Game.ini")).unwrap();
        assert!(
            on_disk.contains("CustomRepeatKey=first") && on_disk.contains("CustomRepeatKey=second"),
            "{on_disk}"
        );
    }
}
