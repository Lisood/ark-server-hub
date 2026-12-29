//! Source workbench shared by local and connected profiles.
mod guides;
mod search;
mod undo;
use super::document::{self, Document};
use super::*;
use std::ops::Range;

pub(super) const MATCH_LIMIT: usize = 4096;
const PAGE: usize = 160;
const PAGE_BYTES: usize = 512 * 1024;
const ASYNC_BYTES: usize = 128 * 1024;
const REINDEX_DELAY: Duration = Duration::from_millis(150);

type IndexResult = Result<Document, &'static str>;
#[derive(Default)]
struct Indexer {
    worker: crate::background::Background,
    pending: Option<(u64, std::sync::mpsc::Receiver<IndexResult>)>,
    due: Option<Instant>,
    error: Option<&'static str>,
}

pub(super) struct Draft {
    pub text: String,
    pub outside: bool,
    revision: Option<String>,
}

#[derive(Default, PartialEq, Clone, Copy)]
enum Drawer {
    #[default]
    Outline,
    Problems,
    Changes,
    Inspect,
    Replace,
    Insert,
    Launch,
    History,
    Closed,
}
#[derive(Default, PartialEq, Clone, Copy)]
enum Scope {
    Selection,
    Section,
    #[default]
    File,
    Both,
}

struct Replacement {
    at: usize,
    line: usize,
    range: Range<usize>,
    checked: bool,
}

struct ReplacementPreview {
    revision: u64,
    scope: Scope,
    primary_scope: Range<usize>,
    term: String,
    replacement: String,
    case: bool,
    word: bool,
    selection: Range<usize>,
    header: Option<usize>,
    page: usize,
    page_size: usize,
    page_starts: Vec<search::ReplaceCursor>,
    next: Option<search::ReplaceCursor>,
    hits: Vec<Replacement>,
}

struct PendingEdit {
    label: &'static str,
    next: String,
    other: Option<String>,
}

#[derive(Default)]
struct Tab {
    cursor: usize,
    selection: Range<usize>,
    // First line of the current page. Page lengths vary with byte size and edits.
    page: usize,
    back: Vec<usize>,
    pins: HashSet<(String, String)>,
    folded: HashSet<usize>,
    pinned_only: bool,
    // Fixed byte limits for the current page while editing. A paste may add
    // lines. Moving the page boundary mid-edit would make Undo lose neighbours.
    page_window: Option<(usize, Range<usize>)>,
    page_generation: u64,
    // Byte offset within a read-only, oversized source line.
    long_offset: usize,
    // Active windowed plain edit inside a giant line (never overwrites the complete file).
    long_edit: Option<undo::LongLineEdit>,
    // Current page of hunks shown in the Changes drawer.
    hunk_page: usize,
    // Per-document undo/redo journal bounded to 32 MiB.
    undo: undo::DocumentUndo,
    // Last widget undoer cap configured for this tab's active TextEdit.
    undoer_cap: Option<(egui::Id, usize)>,
}

fn push_back(tab: &mut Tab, line: usize) {
    if tab.back.last().copied() != Some(line) {
        tab.back.push(line);
        if tab.back.len() > 32 {
            tab.back.remove(0);
        }
    }
}

fn reveal_line(doc: &Document, tab: &mut Tab, outline: &mut Option<(String, Vec<usize>)>, line: usize) {
    if let Some(header) = doc.lines.get(line).and_then(|l| l.header) {
        if tab.folded.remove(&header) {
            *outline = None;
        }
    }
}

type ComparedLines = Vec<(String, String)>;
type Comparisons = Result<ComparedLines, String>;

fn compare(before: &str, after: &str) -> ComparedLines {
    document::diff(before, after)
        .into_iter()
        .take(128)
        .map(|h| (excerpt(&before[h.old]), excerpt(&after[h.new])))
        .collect()
}

#[derive(Default)]
struct History {
    pending: Option<Shared<Comparisons>>,
    loaded: Option<Comparisons>,
    preview: Option<(usize, ComparedLines)>,
    comparing: Option<(usize, Shared<ComparedLines>)>,
}

#[derive(Default)]
pub(super) struct Workspace {
    pub other: Option<Draft>,
    pub joined: [bool; 2],
    pub status: [Option<&'static str>; 2],
    /// The open review of an outside edit against the draft on screen.
    pub review: Option<super::merge::Review>,
    pub legacy: super::legacy::Conversion,
    session: String,
    generation: u64,
    revision: u64,
    tab: [Tab; 2],
    document: Option<Document>,
    indexer: Indexer,
    outline: Option<(String, Vec<usize>)>,
    drawer: Drawer,
    query: String,
    insert: String,
    insert_limit: Option<(&'static Setting, String)>,
    inspect: Option<(usize, String)>,
    navigate: Option<&'static Setting>,
    catalogue: Option<(String, Vec<&'static Setting>)>,
    whitespace: bool,
    hide_indent_guides: bool,
    find_visible: bool,
    focus_source: bool,
    // The source editor as last drawn, so Undo and Redo keys reach the journal only from there.
    source_id: Option<egui::Id>,
    indent_tab: bool,
    focus_insert: bool,
    goto: String,
    go_focus: bool,
    no_wrap: bool,
    plain: bool,
    replace: String,
    scope: Scope,
    preview: Option<ReplacementPreview>,
    search: Option<search::PagedSearch>,
    oversized: Option<undo::OversizedEdit>,
    replace_all_error: Option<&'static str>,
    launch: Option<Comparisons>,
    launching: Option<Shared<Comparisons>>,
    comparisons: crate::background::Background,
    history: History,
    screenshot: bool,
}

impl Workspace {
    /// The text of this file was replaced from outside its journal, so no patch in it applies any more.
    /// A new editor id leaves egui's own undo snapshots of the old text behind.
    pub fn drop_undo(&mut self, at: usize) {
        let tab = &mut self.tab[at];
        tab.undo.clear();
        tab.undoer_cap = None;
        tab.page_generation += 1;
    }

    pub fn invalidate(&mut self) {
        self.revision += 1;
        // A review is of one draft of one file as it stood.
        self.review = None;
        for tab in &mut self.tab {
            tab.page_window = None;
            tab.long_offset = 0;
            tab.long_edit = None;
        }
        self.document = None;
        self.indexer.due = None;
        self.indexer.error = None;
        self.outline = None;
        self.preview = None;
        self.search = None;
        self.oversized = None;
        self.replace_all_error = None;
        self.inspect = None;
        self.insert_limit = None;
        self.launch = None;
        self.history.preview = None;
        self.launching = None;
        self.history.comparing = None;
    }

    pub fn reset_session(&mut self, endpoint: &str) {
        self.history = History::default();
        if self.session != endpoint {
            *self = Self {
                session: endpoint.into(),
                generation: self.generation + 1,
                screenshot: self.screenshot,
                ..Default::default()
            };
        } else {
            self.generation += 1;
            self.legacy = Default::default();
            for tab in &mut self.tab {
                tab.undo.clear();
                tab.undoer_cap = None;
                tab.hunk_page = 0;
            }
            self.invalidate();
        }
    }
}

impl SettingsState {
    pub(in crate::ui) fn screenshot_ini(&mut self) {
        self.raw_file = slot("GameUserSettings.ini");
        self.work.screenshot = true;
    }

    pub(super) fn dirty_file(&self, at: usize) -> bool {
        if self.raw_file == at {
            self.raw_dirty
        } else {
            self.work.other.is_some()
        }
    }

    pub(super) fn select_file(&mut self, at: usize) {
        if self.raw_file == at {
            return;
        }
        self.work.history = History::default();
        let target = self.work.other.take();
        if self.raw_dirty {
            self.work.other = Some(Draft {
                text: std::mem::take(&mut self.raw_text),
                outside: self.raw_outside,
                revision: self.revisions[self.raw_file].clone(),
            });
        }
        self.raw_file = at;
        self.raw_dirty = target.is_some();
        self.raw_outside = target.as_ref().is_some_and(|d| d.outside || d.revision != self.revisions[at]);
        self.raw_text = target
            .map(|draft| draft.text)
            .unwrap_or_else(|| self.text.get(FILES[at]).cloned().unwrap_or_default());
        self.reset_find();
        self.work.invalidate();
    }

    pub(super) fn source(&self, file: &str) -> &str {
        if self.work.joined[slot(file)] {
            self.working(slot(file))
        } else {
            self.text.get(file).map_or("", String::as_str)
        }
    }
    fn working(&self, at: usize) -> &str {
        if self.raw_file == at {
            &self.raw_text
        } else if let Some(other) = &self.work.other {
            &other.text
        } else {
            self.text.get(FILES[at]).map_or("", String::as_str)
        }
    }

    /// Coalesce rapid edits. Only one immutable snapshot is in flight. Stale results
    /// cannot install a document against another tab, server, or edit generation.
    fn poll_index(&mut self, ctx: &egui::Context, file: &'static str, remote: bool, repeatable: impl FnOnce() -> Vec<String>) {
        let indexer = &mut self.work.indexer;
        if let Some((rev, rx)) = &indexer.pending {
            let result = match rx.try_recv() {
                Ok(result) => result,
                Err(std::sync::mpsc::TryRecvError::Empty) => return,
                Err(_) => Err("Could not index this file. Reload to try again."),
            };
            if *rev == self.work.revision {
                match result {
                    Ok(doc) => {
                        self.work.document = Some(doc);
                        indexer.due = None;
                    }
                    Err(why) => indexer.error = Some(why),
                }
            }
            indexer.pending = None;
        }
        if indexer.error.is_some() || (self.work.document.is_some() && indexer.due.is_none()) {
            return;
        }
        if let Some(when) = indexer.due {
            if let Some(delay) = when.checked_duration_since(Instant::now()) {
                ctx.request_repaint_after(delay);
                return;
            }
        }
        let base = if remote {
            self.host_files.iter().find(|f| f.name == file).map_or("", |f| f.content.as_str())
        } else {
            self.text.get(file).map_or("", String::as_str)
        };
        let repeatable = repeatable();
        if self.raw_text.len().max(base.len()) < ASYNC_BYTES {
            self.work.document = Some(Document::build(file, &self.raw_text, base, &repeatable));
            indexer.due = None;
            return;
        }
        let (tx, rx) = std::sync::mpsc::channel();
        let (text, base, ctx) = (self.raw_text.clone(), base.to_owned(), ctx.clone());
        indexer.pending = Some((self.work.revision, rx));
        indexer.worker.run(move |free| {
            const LIMIT: usize = 200_000;
            let result = if [&text, &base]
                .into_iter()
                .any(|s| s.len() > LIMIT && ini::rows(s).nth(LIMIT).is_some())
            {
                Err("This file exceeds 200,000 lines. Use Open in my editor for the complete file.")
            } else {
                Ok(Document::build(file, &text, &base, &repeatable))
            };
            drop(free);
            let _ = tx.send(result);
            ctx.request_repaint();
        });
    }

    fn locate_setting(&mut self, setting: &'static Setting, repeatable: &[String]) {
        self.select_file(slot(setting.file));
        if self.work.document.is_none() && self.raw_text.len() >= ASYNC_BYTES {
            self.work.navigate = Some(setting);
            return;
        }
        let doc = self.work.document.get_or_insert_with(|| {
            Document::build(
                setting.file,
                &self.raw_text,
                self.text.get(setting.file).map_or("", String::as_str),
                repeatable,
            )
        });
        if let Some(line) = doc.lines.iter().rfind(|l| l.setting.is_some_and(|s| std::ptr::eq(s, setting))) {
            let start = line.character + self.raw_text[line.bytes.start..line.value.start].chars().count();
            self.found = Some((start, start + self.raw_text[line.value.clone()].chars().count()));
            self.work.drawer = Drawer::Inspect;
            self.work.focus_source = true;
        } else {
            self.work.insert = setting.key.to_owned();
            self.work.insert_limit = None;
            self.work.drawer = Drawer::Insert;
            self.work.focus_insert = true;
        }
    }

    pub(super) fn change_manual(&mut self, file: &str, text: String) {
        self.work.drop_undo(slot(file));
        self.put_draft(file, text);
    }

    /// `change_manual` for an edit its caller has recorded in the journal of that file.
    fn put_draft(&mut self, file: &str, text: String) {
        let at = slot(file);
        self.work.invalidate();
        self.text_changed();
        self.reset_find();
        if self.raw_file == at {
            self.raw_text = text;
            self.raw_dirty = true;
        } else if let Some(draft) = self.work.other.as_mut() {
            draft.text = text;
        } else {
            self.work.other = Some(Draft {
                text,
                outside: false,
                revision: self.revisions[at].clone(),
            });
        }
    }
}

pub(super) fn safe_row(row: &str) -> String {
    if document::sensitive(row) {
        return "Sensitive line hidden".into();
    }
    row.trim_end_matches(['\r', '\n']).chars().take(240).collect()
}
fn excerpt(text: &str) -> String {
    let mut display = ini::rows(text).take(6).map(safe_row).collect::<Vec<_>>();
    if ini::rows(text).nth(6).is_some() {
        display.push("…".into());
    }
    display.join("\n")
}
#[cfg(test)]
fn replacements(text: &str, term: &str, case: bool, word: bool, at: usize, scope: Range<usize>) -> Vec<Replacement> {
    let mut hits = Vec::new();
    if term.is_empty() || term.contains(['\r', '\n']) || scope.is_empty() {
        return hits;
    }
    let mut offset = 0;
    let needle = if case { term.to_owned() } else { term.to_ascii_lowercase() };
    let is_word = |c: char| c.is_alphanumeric() || c == '_';
    for (line, row) in ini::rows(text).enumerate() {
        let start = offset;
        offset += row.len();
        if start >= scope.end {
            break;
        }
        if offset <= scope.start {
            continue;
        }
        let from = start.max(scope.start);
        let Some(part) = text.get(from..offset.min(scope.end)) else {
            continue;
        };
        let folded = (!case).then(|| part.to_ascii_lowercase());
        let mut matches = folded.as_deref().unwrap_or(part).match_indices(needle.as_str()).peekable();
        if matches.peek().is_none() || document::sensitive(row) {
            continue;
        }
        for (i, _) in matches {
            let range = from + i..from + i + term.len();
            if word
                && (text[..range.start].chars().next_back().is_some_and(is_word) || text[range.end..].chars().next().is_some_and(is_word))
            {
                continue;
            }
            hits.push(Replacement {
                at,
                line: line + 1,
                range,
                checked: true,
            });
            if hits.len() > MATCH_LIMIT {
                return hits;
            }
        }
    }
    hits
}
const MAX_REPLACED_BYTES: usize = 16 << 20;

fn replacements_fit(len: usize, hits: &[Replacement], at: usize, replacement: &str) -> bool {
    let mut bytes = len;
    let mut end = 0;
    for hit in hits.iter().filter(|h| h.at == at && h.checked) {
        if hit.range.start < end || hit.range.end > len {
            return false;
        }
        bytes = bytes - hit.range.len() + replacement.len();
        end = hit.range.end;
    }
    end == 0 || bytes <= MAX_REPLACED_BYTES
}

fn apply_replacements(text: &str, hits: &[Replacement], at: usize, replacement: &str) -> Option<String> {
    let mut result = String::new();
    let mut end = 0;
    for hit in hits.iter().filter(|h| h.at == at && h.checked) {
        result.push_str(text.get(end..hit.range.start)?);
        result.push_str(replacement);
        end = hit.range.end;
        if result.len() > MAX_REPLACED_BYTES {
            return None;
        }
    }
    if end == 0 {
        return None;
    }
    result.push_str(text.get(end..)?);
    (result.len() <= MAX_REPLACED_BYTES).then_some(result)
}

impl SettingsState {
    fn drawer(&mut self, ui: &mut Ui, doc: &Document, locked: bool, server: Option<&Server>, open_data: &mut bool) -> Option<String> {
        let remote = server.is_none();
        let at = self.raw_file;
        let file = FILES[at];
        let text = &self.raw_text;
        let tab = &mut self.work.tab[at];
        let current = doc.line_at(tab.cursor);
        let mut next = None;
        let mut jump = None;
        match self.work.drawer {
            Drawer::Outline => {
                card_title(ui, "Outline");
                ui.add(
                    search_field(&mut self.work.query)
                        .hint_text("Filter sections or keys")
                        .desired_width(f32::INFINITY),
                );
                if !tab.pins.is_empty() && tick(ui, &mut tab.pinned_only, "Pinned only").changed() {
                    self.work.outline = None;
                }
                let filter = self.work.query.trim().to_ascii_lowercase();
                if !filter.is_empty() {
                    if self.work.catalogue.as_ref().is_none_or(|(old, _)| old != &filter) {
                        let mut results: Vec<_> = catalog::all().iter().filter(|s| s.matches_search(&filter)).collect();
                        results.sort_by_key(|s| (!s.key.to_ascii_lowercase().starts_with(&filter), s.file != file));
                        self.work.catalogue = Some((filter.clone(), results));
                    }
                    let matches = &self.work.catalogue.as_ref().unwrap().1;
                    let count = matches.iter().filter(|s| !remote || s.file == file).count();
                    if count > 0 {
                        ui.menu_button(format!("Catalogue ({count})"), |ui| {
                            ui.set_max_width(380.);
                            ui.label(if remote { "Current file" } else { "Both files" });
                            egui::ScrollArea::vertical().max_height(290.).show(ui, |ui| {
                                for &s in matches.iter().filter(|s| !remote || s.file == file) {
                                    if ui.link(s.key).on_hover_ui(|ui| setting_tip(ui, s)).clicked() {
                                        self.work.navigate = Some(s);
                                        ui.close();
                                    }
                                    ui.colored_label(MUTED, format!("{}   {}", s.file, setting_provenance_line(s)));
                                }
                            });
                        });
                    }
                }
                if self.work.outline.as_ref().is_none_or(|(previous, _)| previous != &filter) {
                    let mut rows = Vec::new();
                    let mut visible = true;
                    let mut included = false;
                    for (i, l) in doc.lines.iter().enumerate() {
                        if l.key.is_empty() {
                            continue;
                        }
                        let key = &text[l.key.clone()];
                        if l.header == Some(i) {
                            visible = !tab.folded.contains(&i);
                            included = !filter.is_empty() && key.to_ascii_lowercase().contains(&filter);
                        }
                        if filter.is_empty() {
                            if !visible && l.header != Some(i) {
                                continue;
                            }
                        } else if !included && !key.to_ascii_lowercase().contains(&filter) {
                            continue;
                        }
                        if tab.pinned_only {
                            let section = l.header.map_or("", |h| &text[doc.lines[h].key.clone()]);
                            if !tab.pins.contains(&(section.to_ascii_lowercase(), key.to_ascii_lowercase())) {
                                continue;
                            }
                        }
                        rows.push(i);
                    }
                    self.work.outline = Some((filter, rows));
                }
                let rows = &self.work.outline.as_ref().unwrap().1;
                let mut refresh = false;
                if rows.is_empty() {
                    let unfiltered = self.work.query.trim().is_empty();
                    ui.colored_label(
                        MUTED,
                        if unfiltered {
                            "This file has no settings yet."
                        } else {
                            "No matching keys or sections."
                        },
                    );
                }
                ui.spacing_mut().item_spacing.y = 2.;
                egui::ScrollArea::vertical()
                    .auto_shrink([false, false])
                    .id_salt("outline")
                    .show_rows(ui, BUTTON_HEIGHT, rows.len(), |ui, range| {
                        for &i in &rows[range] {
                            let row = &doc.lines[i];
                            let header = row.header == Some(i);
                            let key = &text[row.key.clone()];
                            let section = row.header.map_or("", |h| &text[doc.lines[h].key.clone()]);
                            let identity = (section.to_ascii_lowercase(), key.to_ascii_lowercase());
                            let pinned = tab.pins.contains(&identity);
                            let colour = if i == current {
                                ACCENT
                            } else if header {
                                LINK
                            } else {
                                TEXT
                            };
                            let mut label = key.chars().take(70).collect::<String>();
                            if row.occurrence > 1 {
                                label.push_str(&format!("   {}", row.occurrence));
                            }
                            ui.push_id(i, |ui| {
                                ui.horizontal(|ui| {
                                    let mark = if header {
                                        if tab.folded.contains(&i) {
                                            "+"
                                        } else {
                                            "−"
                                        }
                                    } else if pinned {
                                        icon::PINNED
                                    } else {
                                        icon::PIN
                                    };
                                    let action = if header {
                                        "Expand or collapse"
                                    } else if pinned {
                                        "Unpin"
                                    } else {
                                        "Pin"
                                    };
                                    let title = format!("{action} {label}");
                                    let button =
                                        egui::Button::new(RichText::new(mark).color(if pinned { ACCENT } else { MUTED })).frame(false);
                                    if spoken(ui.add_sized([BUTTON_HEIGHT, BUTTON_HEIGHT], button), &title)
                                        .on_hover_text(title)
                                        .clicked()
                                    {
                                        refresh = true;
                                        if header {
                                            if !tab.folded.remove(&i) {
                                                tab.folded.insert(i);
                                            }
                                        } else if !tab.pins.remove(&identity) {
                                            tab.pins.insert(identity);
                                        } else if tab.pins.is_empty() {
                                            tab.pinned_only = false;
                                        }
                                    }
                                    let name = if header { format!("[{label}]") } else { label };
                                    if ui
                                        .add(
                                            egui::Label::new(RichText::new(name).color(colour))
                                                .truncate()
                                                .sense(egui::Sense::click()),
                                        )
                                        .on_hover_ui(|ui| {
                                            ui.strong(format!("Line {}", i + 1));
                                            if let Some(s) = row.setting {
                                                let raw_value = &text[row.value.clone()];
                                                let secret = crate::settings_file::is_secret(key, raw_value)
                                                    || crate::backup::credential_line(&text[row.bytes.clone()]);
                                                setting_tip_with_status(
                                                    ui,
                                                    s,
                                                    undocumented_value_label(s, true, raw_value).filter(|_| !secret),
                                                );
                                            } else if !header {
                                                if catalog::DINO_STAT_KEYS.iter().any(|k| key.starts_with(k)) {
                                                    ui.colored_label(MUTED, "Managed in Game data (Dino stats).");
                                                } else {
                                                    unknown_setting_reference(ui, file, section, key);
                                                }
                                            }
                                        })
                                        .clicked()
                                    {
                                        jump = Some(i);
                                        if !header {
                                            self.work.drawer = Drawer::Inspect;
                                        }
                                    }
                                })
                            });
                        }
                    });
                if refresh {
                    self.work.outline = None;
                }
            }
            Drawer::Problems => {
                ui.strong("Review settings");
                if doc.problems.is_empty() {
                    ui.colored_label(GOOD, "No issues found by the INI checks.");
                }
                if !locked && !doc.duplicates.is_empty() {
                    ui.label("Repeated catalogue settings");
                    ui.horizontal_wrapped(|ui| {
                        for (name, first) in [("Keep first", true), ("Keep last", false)] {
                            if ui
                                .button(name)
                                .on_hover_text("Edit the draft, then review Changes before saving. Lists and unknown keys stay untouched.")
                                .clicked()
                            {
                                next = Some(doc.deduplicate(text, first));
                                self.work.drawer = Drawer::Changes;
                            }
                        }
                    });
                }
                let row_h = ui.spacing().interact_size.y.max(24.) + ui.text_style_height(&egui::TextStyle::Small) + 4.;
                egui::ScrollArea::vertical()
                    .auto_shrink([false, false])
                    .id_salt("issues")
                    .show_rows(ui, row_h, doc.problems.len(), |ui, range| {
                        for &i in &doc.problems[range] {
                            let row = &doc.lines[i];
                            let raw_key = &text[row.key.clone()];
                            let raw_value = &text[row.value.clone()];
                            let secret = crate::settings_file::is_secret(raw_key, raw_value)
                                || crate::backup::credential_line(&text[row.bytes.clone()]);
                            let section_name = row.header.map_or("", |h| &text[doc.lines[h].key.clone()]);
                            let issue_text = row.issue.unwrap_or_default();
                            let undocumented = row
                                .setting
                                .and_then(|s| undocumented_value_label(s, true, raw_value))
                                .filter(|_| !secret);
                            let is_key_line = !secret && !raw_key.is_empty() && row.header != Some(i);
                            let dino = is_key_line && catalog::DINO_STAT_KEYS.iter().any(|k| raw_key.starts_with(k));
                            let title = if secret {
                                format!("{}     Sensitive line hidden   {issue_text}", i + 1)
                            } else if let Some(setting) = row.setting {
                                if undocumented.is_some() {
                                    format!("{}     {}   Undocumented value   {issue_text}", i + 1, setting.key)
                                } else {
                                    format!("{}     {}   {issue_text}", i + 1, setting.key)
                                }
                            } else if is_key_line {
                                let short_key: String = raw_key.chars().take(48).collect();
                                format!("{}     {short_key}   {issue_text}", i + 1)
                            } else {
                                format!("{}     {issue_text}", i + 1)
                            };
                            let meta = if let Some(setting) = row.setting {
                                setting_provenance_line(setting)
                            } else if dino {
                                "Managed in Game data (Dino stats).".to_owned()
                            } else if is_key_line {
                                format!("Undocumented setting   {}", unknown_provenance_line())
                            } else {
                                format!("INI syntax check   {}", catalog::Provenance::UNDOCUMENTED.summary_line())
                            };
                            let hover = |ui: &mut Ui| {
                                if let Some(setting) = row.setting {
                                    setting_tip_with_status(ui, setting, undocumented);
                                } else if dino {
                                    ui.label("Managed in Game data (Dino stats).");
                                } else if is_key_line {
                                    unknown_setting_reference(ui, file, section_name, raw_key);
                                } else {
                                    ui.strong(issue_text);
                                    ui.colored_label(MUTED, "INI syntax check   No setting provenance.");
                                }
                            };
                            ui.push_id(("issue", i), |ui| {
                                ui.allocate_ui_with_layout(
                                    egui::vec2(ui.available_width(), row_h),
                                    egui::Layout::top_down(egui::Align::Min),
                                    |ui| {
                                        ui.set_min_height(row_h);
                                        ui.spacing_mut().item_spacing.y = 1.;
                                        let issue = ui
                                            .add(egui::Button::new(RichText::new(title).color(LINK)).truncate().frame(false))
                                            .on_hover_ui(hover);
                                        ui.ctx().accesskit_node_builder(issue.id, |node| {
                                            node.set_description(meta.clone());
                                        });
                                        if issue.clicked() {
                                            jump = Some(i);
                                        }
                                        ui.add(egui::Label::new(RichText::new(meta).size(scale::SMALL).color(MUTED)).truncate())
                                            .on_hover_ui(hover);
                                    },
                                );
                            });
                        }
                    });
            }
            Drawer::Changes => {
                ui.horizontal_wrapped(|ui| {
                    ui.strong("Unsaved changes");
                    if !doc.hunks.is_empty() {
                        if ui.button("Previous change").clicked() {
                            if let Some(idx) = guides::prev_hunk(&doc.hunks, current) {
                                tab.hunk_page = guides::hunk_page_for(idx, guides::HUNK_PAGE_SIZE);
                                jump = Some(doc.hunks[idx].line);
                            }
                        }
                        if ui.button("Next change").clicked() {
                            if let Some(idx) = guides::next_hunk(&doc.hunks, current) {
                                tab.hunk_page = guides::hunk_page_for(idx, guides::HUNK_PAGE_SIZE);
                                jump = Some(doc.hunks[idx].line);
                            }
                        }
                    }
                });
                if doc.hunks.is_empty() {
                    ui.colored_label(MUTED, "No differences from the base.");
                }
                let base = if remote {
                    self.host_files.iter().find(|f| f.name == file).map_or("", |f| f.content.as_str())
                } else {
                    self.text.get(file).map_or("", String::as_str)
                };
                let pages = guides::hunk_page_count(doc.hunks.len(), guides::HUNK_PAGE_SIZE);
                tab.hunk_page = tab.hunk_page.min(pages.saturating_sub(1));
                let range = guides::hunk_page_range(doc.hunks.len(), tab.hunk_page, guides::HUNK_PAGE_SIZE);
                if pages > 1 {
                    ui.horizontal_wrapped(|ui| {
                        ui.colored_label(MUTED, format!("Changes {}–{} of {}", range.start + 1, range.end, doc.hunks.len()));
                        if ui.add_enabled(tab.hunk_page > 0, egui::Button::new("Previous page")).clicked() {
                            tab.hunk_page -= 1;
                        }
                        if ui.add_enabled(tab.hunk_page + 1 < pages, egui::Button::new("Next page")).clicked() {
                            tab.hunk_page += 1;
                        }
                    });
                }
                egui::ScrollArea::vertical()
                    .auto_shrink([false, false])
                    .id_salt(("diff", tab.hunk_page))
                    .show(ui, |ui| {
                        for h in &doc.hunks[range] {
                            let (Some(before), Some(after)) = (base.get(h.old.clone()), text.get(h.new.clone())) else {
                                ui.colored_label(WARN, "The file changed. Reload before reviewing changes.");
                                break;
                            };
                            ui.horizontal(|ui| {
                                if ui.link(format!("Line {}", h.line + 1)).clicked() {
                                    jump = Some(h.line);
                                }
                                if ui.add_enabled(!locked, egui::Button::new("Revert")).clicked() {
                                    let mut value = text.clone();
                                    value.replace_range(h.new.clone(), before);
                                    next = Some(value);
                                }
                            });
                            if !h.old.is_empty() {
                                ui.colored_label(BAD, format!("− {}", excerpt(before)));
                            }
                            if !h.new.is_empty() {
                                ui.colored_label(GOOD, format!("+ {}", excerpt(after)));
                            }
                            ui.separator();
                        }
                    });
            }
            Drawer::Inspect => {
                let compact = ui.available_width() > 360. || ui.available_height() < 260.;
                if compact {
                    ui.spacing_mut().item_spacing.y = 3.;
                }
                if let Some(l) = doc.lines.get(current).filter(|l| !l.key.is_empty() && l.header != Some(current)) {
                    let key = &text[l.key.clone()];
                    let value = &text[l.value.clone()];
                    let section_name = l.header.map_or("", |h| &text[doc.lines[h].key.clone()]);
                    let secret = crate::settings_file::is_secret(key, value) || crate::backup::credential_line(&text[l.bytes.clone()]);
                    let dino_stat = l.setting.is_none() && catalog::DINO_STAT_KEYS.iter().any(|k| key.starts_with(k));
                    let undocumented = l.setting.and_then(|s| undocumented_value_label(s, true, value)).filter(|_| !secret);
                    ui.horizontal_wrapped(|ui| {
                        ui.label(
                            RichText::new(format!("Line {}", current + 1))
                                .color(ACCENT)
                                .size(scale::SMALL)
                                .family(semibold()),
                        );
                        if let Some(s) = l.setting {
                            card_title(ui, &catalog::pretty(s.key));
                        } else {
                            ui.monospace(key);
                        }
                    });
                    if let Some(s) = l.setting {
                        setting_summary(ui, s);
                    } else if dino_stat {
                        ui.colored_label(MUTED, "Managed in Game data (Dino stats).");
                    } else {
                        ui.colored_label(WARN, "Undocumented setting");
                    }
                    if let Some(issue) = l.issue {
                        if undocumented.is_some() {
                            ui.colored_label(WARN, format!("Undocumented value   {issue}"));
                        } else {
                            ui.colored_label(WARN, issue);
                        }
                    } else if let Some(message) = undocumented {
                        ui.colored_label(WARN, message);
                    }
                    if secret {
                        ui.colored_label(WARN, "Sensitive value   Edit in source only");
                    } else if !locked {
                        let field = self.work.inspect.get_or_insert_with(|| (current, value.to_owned()));
                        if field.0 != current {
                            *field = (current, value.to_owned());
                        }
                        // The side panel needs a separate row for its slider. A nested
                        // horizontal slider can expand a wrapped row beyond the clip.
                        let mut value_and_actions = |ui: &mut Ui| {
                            let mut submit = false;
                            if l.setting.is_some_and(|s| s.kind == Kind::Bool) {
                                if known_switch(&field.1).is_none() {
                                    for choice in ["False", "True"] {
                                        if ui.button(format!("Set {choice}")).clicked() {
                                            field.1 = choice.into();
                                        }
                                    }
                                } else {
                                    let mut on = is_true(&field.1);
                                    if tick(ui, &mut on, "Enabled").changed() {
                                        field.1 = if on { "True" } else { "False" }.into();
                                    }
                                }
                            } else {
                                let label = ui.label("Value");
                                let edit = ui
                                    .add(egui::TextEdit::singleline(&mut field.1).desired_width(if compact {
                                        130.
                                    } else {
                                        ui.available_width()
                                    }))
                                    .labelled_by(label.id);
                                submit = edit.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                                if !compact && l.setting.is_some_and(|s| s.key == "HarvestAmountMultiplier") {
                                    if let Ok(mut number) = field.1.parse::<f64>() {
                                        if (0.0..=10.0).contains(&number)
                                            && ui
                                                .add(egui::Slider::new(&mut number, 0.0..=10.0).step_by(0.1).suffix("×"))
                                                .on_hover_text("Quick adjustment only. Type a value above to go beyond 10×.")
                                                .changed()
                                        {
                                            field.1 = number.to_string();
                                        }
                                    }
                                }
                            }
                            let mut actions = |ui: &mut Ui| {
                                let valid = l.setting.is_none_or(|s| document::valid(s, &field.1));
                                if let Some(s) = l.setting.filter(|s| !valid && l.issue != Some(s.input_error())) {
                                    ui.colored_label(BAD, s.input_error());
                                }
                                let replacement = match l.setting.map(|s| s.kind) {
                                    Some(Kind::Float | Kind::Int | Kind::Bool) => field.1.trim(),
                                    Some(Kind::Text) => field.1.trim_start(),
                                    None => field.1.as_str(),
                                };
                                let can_apply = valid && replacement != value;
                                if ui.add_enabled(can_apply, styled("Apply to draft", Look::Primary)).clicked() || (submit && can_apply) {
                                    let mut updated = text.clone();
                                    updated.replace_range(l.value.clone(), replacement);
                                    let start = l.character + text[l.bytes.start..l.value.start].chars().count();
                                    self.found = Some((start, start + replacement.chars().count()));
                                    self.work.focus_source = true;
                                    next = Some(updated);
                                }
                                if l.setting.is_some()
                                    && ui
                                        .button("Remove line")
                                        .on_hover_text("Takes this line out of the draft, so the game uses its own default.")
                                        .clicked()
                                {
                                    let mut updated = text.clone();
                                    updated.replace_range(l.bytes.clone(), "");
                                    next = Some(updated);
                                }
                            };
                            if compact {
                                actions(ui);
                            } else {
                                ui.horizontal_wrapped(actions);
                            }
                        };
                        if compact {
                            ui.horizontal_wrapped(value_and_actions);
                        } else {
                            value_and_actions(ui);
                        }
                    } else {
                        ui.colored_label(MUTED, format!("Read-only value   {}", value.chars().take(80).collect::<String>()));
                    }
                    if !secret {
                        if let Some(setting) = l.setting {
                            if let Some(s) = server {
                                let queued = s.pending_ini.iter().rev().find(|entry| {
                                    entry[0] == file
                                        && setting.section.eq_ignore_ascii_case(&entry[1])
                                        && setting.key.eq_ignore_ascii_case(&entry[2])
                                });
                                if let Some(row) = queued {
                                    if !crate::settings_file::is_secret(key, &row[3]) {
                                        ui.colored_label(
                                            WARN,
                                            format!("Waiting for next start   {}", row[3].chars().take(72).collect::<String>()),
                                        );
                                    }
                                } else if s.pending_files.iter().any(|r| r[0] == file) {
                                    ui.colored_label(WARN, "This file is queued for next start.");
                                }
                            }
                        }
                    }
                    let mut details = |ui: &mut Ui| {
                        if locked {
                            ui.colored_label(MUTED, "This file is read-only.");
                        } else if remote {
                            ui.label("Save the draft to the host. Most changes take effect on the next start.");
                        } else {
                            ui.label("Save the draft. Most changes take effect on the next start.");
                        }
                        if let Some(setting) = l.setting {
                            setting_reference(ui, setting, true);
                            if setting.key == "HarvestAmountMultiplier" {
                                ui.separator();
                                ui.strong("Related setting");
                                ui.label("HarvestHealthMultiplier controls how many hits a resource survives.");
                            }
                        } else if dino_stat {
                            if ui.button("Open in Game data").clicked() {
                                *open_data = true;
                            }
                        } else {
                            unknown_setting_reference(ui, file, section_name, key);
                        }
                        if !locked && !secret && l.setting.is_none() {
                            ui.collapsing("Remove this setting", |ui| {
                                ui.label("Without this line the game can use its own default. Other occurrences will stay.");
                                if second_click(ui, ("drop-line", current), "Remove line", "Remove this occurrence") {
                                    let mut updated = text.clone();
                                    updated.replace_range(l.bytes.clone(), "");
                                    next = Some(updated);
                                }
                            });
                        }
                    };
                    if compact {
                        if let Some(setting) = l.setting {
                            let provenance = setting.provenance();
                            ui.colored_label(MUTED, setting_provenance_line(setting));
                            if !provenance.documented_default {
                                ui.colored_label(MUTED, provenance.default_policy());
                            }
                        } else if !dino_stat {
                            ui.colored_label(MUTED, unknown_provenance_line());
                        }
                        ui.collapsing("Details", details);
                    } else {
                        ui.separator();
                        details(ui);
                    }
                } else {
                    ui.colored_label(MUTED, "Place the caret on a setting to inspect it.");
                }
            }
            Drawer::Insert if self.work.insert_limit.is_some() => {
                let (s, mut value) = self.work.insert_limit.take().unwrap();
                if s.file == file && !locked && !doc.lines.iter().any(|l| l.setting.is_some_and(|v| std::ptr::eq(s, v))) {
                    ui.spacing_mut().item_spacing.y = 4.;
                    let label = ui.strong(catalog::pretty(s.key));
                    setting_summary(ui, s);
                    let (valid, cancel) = ui
                        .horizontal_wrapped(|ui| {
                            let edit = ui
                                .add(
                                    egui::TextEdit::singleline(&mut value)
                                        .hint_text(match s.kind {
                                            Kind::Text => "Ada;Sam;",
                                            Kind::Int => "Whole number",
                                            Kind::Bool => "True or False",
                                            Kind::Float => "Number",
                                        })
                                        .desired_width(130.),
                                )
                                .labelled_by(label.id);
                            if std::mem::take(&mut self.work.focus_insert) {
                                edit.request_focus();
                            }
                            let valid = document::valid(s, &value);
                            let submit = edit.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                            if ui.add_enabled(valid, styled("Add to draft", Look::Primary)).clicked() || (valid && submit) {
                                next = Some(ini::set(text, s.section, s.key, value.trim()));
                                self.work.drawer = Drawer::Changes;
                            }
                            (valid, ui.button("Cancel").clicked())
                        })
                        .inner;
                    if !value.is_empty() && !valid {
                        ui.colored_label(BAD, s.input_error());
                    }
                    ui.separator();
                    setting_reference(ui, s, true);
                    if cancel {
                        self.work.focus_insert = true;
                    } else if next.is_none() {
                        self.work.insert_limit = Some((s, value));
                    }
                }
            }
            Drawer::Insert => {
                ui.strong("Insert a setting");
                let search = ui.add(
                    search_field(&mut self.work.insert)
                        .hint_text("Search the catalogue")
                        .desired_width(f32::INFINITY),
                );
                if std::mem::take(&mut self.work.focus_insert) {
                    search.request_focus();
                }
                let prefix = self.work.insert.to_ascii_lowercase();
                let section = doc
                    .lines
                    .get(current)
                    .and_then(|l| l.header)
                    .map_or("", |i| &text[doc.lines[i].key.clone()]);
                let mut suggestions = catalog::all()
                    .iter()
                    .filter(|s| s.file == file && s.matches_search(&prefix))
                    .collect::<Vec<_>>();
                suggestions.sort_by_key(|s| {
                    (
                        !s.key.to_ascii_lowercase().starts_with(&prefix),
                        !s.section.eq_ignore_ascii_case(section),
                    )
                });
                let row_h = ui.spacing().interact_size.y.max(24.) + ui.text_style_height(&egui::TextStyle::Small) + 4.;
                egui::ScrollArea::vertical()
                    .auto_shrink([false, false])
                    .id_salt("insert")
                    .show_rows(ui, row_h, suggestions.len(), |ui, range| {
                        for &s in &suggestions[range] {
                            let found = doc.lines.iter().rposition(|l| l.setting.is_some_and(|v| std::ptr::eq(s, v)));
                            let verb = if found.is_some() {
                                "Jump to"
                            } else if s.unknown_default() && s.kind == Kind::Text {
                                "Enter names"
                            } else if s.unknown_default() {
                                "Enter a value"
                            } else {
                                "Add to draft"
                            };
                            let meta = setting_provenance_line(s);
                            let hover = |ui: &mut Ui| {
                                ui.strong(verb);
                                setting_tip(ui, s);
                            };
                            ui.push_id(("insert", s.key), |ui| {
                                ui.allocate_ui_with_layout(
                                    egui::vec2(ui.available_width(), row_h),
                                    egui::Layout::top_down(egui::Align::Min),
                                    |ui| {
                                        ui.set_min_height(row_h);
                                        ui.spacing_mut().item_spacing.y = 1.;
                                        let action = ui
                                            .add_enabled(
                                                !locked || found.is_some(),
                                                egui::Button::new(RichText::new(s.key).color(LINK)).truncate().frame(false),
                                            )
                                            .on_hover_ui(hover);
                                        ui.ctx().accesskit_node_builder(action.id, |node| {
                                            node.set_role(egui::Role::Button);
                                            node.set_label(s.key);
                                            node.set_description(format!("{verb}. {meta}"));
                                        });
                                        if action.clicked() {
                                            if let Some(i) = found {
                                                jump = Some(i);
                                                self.work.drawer = Drawer::Inspect;
                                            } else if !locked && s.unknown_default() {
                                                self.work.insert_limit = Some((s, String::new()));
                                                self.work.focus_insert = true;
                                            } else if !locked {
                                                next = Some(ini::set(text, s.section, s.key, s.default));
                                                self.work.drawer = Drawer::Changes;
                                            }
                                        }
                                        ui.add(egui::Label::new(RichText::new(meta).size(scale::SMALL).color(MUTED)).truncate())
                                            .on_hover_ui(hover);
                                    },
                                );
                            });
                        }
                    });
            }
            Drawer::Launch => {
                ui.strong("Next start   Profile overrides");
                ui.label("Compared with this draft. Sensitive values are hidden.");
                match &self.work.launch {
                    Some(Ok(changes)) => {
                        if changes.is_empty() {
                            ui.colored_label(GOOD, "No additional changes.");
                        }
                        egui::ScrollArea::vertical()
                            .auto_shrink([false, false])
                            .id_salt("launch")
                            .show(ui, |ui| {
                                for (old, new) in changes {
                                    if !old.is_empty() {
                                        ui.colored_label(BAD, format!("− {old}"));
                                    }
                                    if !new.is_empty() {
                                        ui.colored_label(GOOD, format!("+ {new}"));
                                    }
                                    ui.separator();
                                }
                            });
                    }
                    Some(Err(why)) => {
                        ui.colored_label(BAD, why);
                    }
                    None => {
                        ui.label("Preparing preview…");
                    }
                }
            }
            Drawer::History => {
                ui.strong("Saved revisions");
                ui.label("Compare a previous version with this draft. Changes require a separate save.");
                let history = &mut self.work.history;
                if let Some((which, slot)) = &history.comparing {
                    let done = crate::engine::lock(slot).take();
                    if let Some(changes) = done {
                        history.preview = Some((*which, changes));
                        history.comparing = None;
                    } else {
                        ui.label("Comparing revision…");
                    }
                }
                match &history.loaded {
                    Some(Err(error)) => {
                        ui.colored_label(BAD, error);
                    }
                    Some(Ok(files)) => {
                        if files.is_empty() {
                            ui.colored_label(MUTED, "No revisions kept for this file yet.");
                        }
                        egui::ScrollArea::vertical()
                            .auto_shrink([false, false])
                            .id_salt("revisions")
                            .show(ui, |ui| {
                                for (which, (label, content)) in files.iter().enumerate() {
                                    ui.push_id(which, |ui| {
                                        if ui
                                            .add_enabled(history.comparing.is_none(), egui::Link::new(label.as_str()))
                                            .clicked()
                                        {
                                            let slot: Shared<Vec<(String, String)>> = Arc::default();
                                            history.preview = None;
                                            history.comparing = Some((which, slot.clone()));
                                            let (before, after, ctx) = (text.clone(), content.clone(), ui.ctx().clone());
                                            self.work.comparisons.run(move |free| {
                                                let changes = compare(&before, &after);
                                                drop(free);
                                                *crate::engine::lock(&slot) = Some(changes);
                                                ctx.request_repaint();
                                            });
                                        }
                                        if let Some((_, changes)) = history.preview.as_ref().filter(|(selected, _)| *selected == which) {
                                            if changes.is_empty() {
                                                ui.colored_label(MUTED, "Matches the open draft.");
                                            } else {
                                                if !locked && second_click(ui, ("restore", which), "Restore to draft", "Replace this draft")
                                                {
                                                    next = Some(content.clone());
                                                    self.work.drawer = Drawer::Changes;
                                                }
                                                for (old, new) in changes {
                                                    if !old.is_empty() {
                                                        ui.colored_label(BAD, format!("− {old}"));
                                                    }
                                                    if !new.is_empty() {
                                                        ui.colored_label(GOOD, format!("+ {new}"));
                                                    }
                                                }
                                            }
                                        }
                                    });
                                }
                            });
                    }
                    None => {
                        ui.label("Reading protected copies…");
                    }
                }
            }
            Drawer::Replace | Drawer::Closed => {}
        }
        if let Some(i) = jump {
            self.work.focus_source = true;
            push_back(tab, current);
            reveal_line(doc, tab, &mut self.work.outline, i);
            let start = doc.lines.get(i).map_or_else(|| text.chars().count(), |l| l.character);
            self.found = Some(
                if let Some(l) = doc
                    .lines
                    .get(i)
                    .filter(|l| self.work.drawer == Drawer::Inspect && !l.value.is_empty())
                {
                    let a = l.character + text[l.bytes.start..l.value.start].chars().count();
                    (a, a + text[l.value.clone()].chars().count())
                } else {
                    (start, start)
                },
            );
        }
        next
    }

    fn paged_search_bar(&mut self, ui: &mut Ui) {
        if self.find.is_empty()
            || self.matches.is_none()
            || self
                .work
                .search
                .as_ref()
                .is_some_and(|s| !s.matches_query(self.work.revision, &self.find, self.match_case, self.whole_word))
        {
            self.work.search = None;
        }
        if self.work.search.is_none() && self.matches.as_ref().is_some_and(|m| m.len() > MATCH_LIMIT) {
            let (paged, starts) = search::PagedSearch::start(
                self.work.revision,
                &self.raw_text,
                &self.find,
                self.match_case,
                self.whole_word,
                MATCH_LIMIT,
            );
            if !starts.is_empty() {
                let clamped = self.match_index.clamp(1, starts.len());
                self.match_index = clamped;
                if let Some(&at) = starts.get(clamped - 1) {
                    self.found = Some((at, at + self.find.chars().count()));
                }
                self.matches = Some(starts);
                self.work.search = Some(paged);
            }
        }
        let Some(paged) = self.work.search.as_mut().filter(|p| p.is_paged()) else {
            return;
        };
        let mut loaded = None;
        ui.horizontal_wrapped(|ui| {
            let base = paged.global_offset();
            let first = base + 1;
            let last = base + paged.current_count;
            let more = if paged.has_next() { "+" } else { "" };
            let active = base + self.match_index.max(1);
            ui.colored_label(
                WARN,
                format!(
                    "Paged search, page {}, matches {first}–{last}{more} (match {active})",
                    paged.page + 1
                ),
            );
            if ui.add_enabled(paged.has_prev(), egui::Button::new("Previous match page")).clicked() {
                loaded = paged.prev_page(&self.raw_text);
            }
            if ui.add_enabled(paged.has_next(), egui::Button::new("Next match page")).clicked() {
                loaded = paged.next_page(&self.raw_text);
            }
        });
        if let Some(starts) = loaded {
            if let Some(&at) = starts.first() {
                self.match_index = 1;
                self.found = Some((at, at + self.find.chars().count()));
                self.refocus_find = true;
            }
            self.matches = Some(starts);
        }
    }

    fn undo_current(&mut self) -> bool {
        let at = self.raw_file;
        let Some(cursor) = self.work.tab[at].undo.undo(&mut self.raw_text) else {
            return false;
        };
        self.work.tab[at].cursor = cursor;
        self.work.tab[at].page_window = None;
        self.work.tab[at].page_generation += 1;
        self.found = Some((cursor, cursor));
        true
    }

    fn redo_current(&mut self) -> bool {
        let at = self.raw_file;
        let Some(cursor) = self.work.tab[at].undo.redo(&mut self.raw_text) else {
            return false;
        };
        self.work.tab[at].cursor = cursor;
        self.work.tab[at].page_window = None;
        self.work.tab[at].page_generation += 1;
        self.found = Some((cursor, cursor));
        true
    }

    fn apply_guarded_edit(&mut self, edit: PendingEdit) -> bool {
        let at = self.raw_file;
        let primary_changed = edit.next != self.raw_text;
        let cursor = self.work.tab[at].cursor;
        let primary_diff = if primary_changed {
            undo::UndoPatch::try_diff(&self.raw_text, &edit.next, cursor, cursor, self.work.tab[at].undo.budget())
        } else {
            undo::EditDiff::Unchanged
        };
        // The other file is compared where it lies, and only when this edit reaches it.
        let other_cursor = self.work.tab[1 - at].cursor;
        let other_diff = if let Some(other_next) = &edit.other {
            undo::UndoPatch::try_diff(
                self.working(1 - at),
                other_next,
                other_cursor,
                other_cursor,
                self.work.tab[1 - at].undo.budget(),
            )
        } else {
            undo::EditDiff::Unchanged
        };
        let other_changed = !matches!(other_diff, undo::EditDiff::Unchanged);
        if !primary_changed && !other_changed {
            return false;
        }
        let oversized = match (&primary_diff, &other_diff) {
            (undo::EditDiff::Oversized { needed, budget }, _) => Some((*needed, *budget)),
            (_, undo::EditDiff::Oversized { needed, budget }) => Some((*needed, *budget)),
            _ => None,
        };
        if let Some((needed_bytes, budget_bytes)) = oversized {
            self.work.oversized = Some(undo::OversizedEdit {
                revision: self.work.revision,
                file_slot: at,
                label: edit.label.into(),
                next_text: edit.next,
                other_next: edit.other.filter(|_| other_changed),
                needed_bytes,
                budget_bytes,
                checkpointing: None,
                error: None,
            });
            return false;
        }
        if let undo::EditDiff::Fits(patch) = primary_diff {
            self.work.tab[at].undo.record(patch);
        }
        if let undo::EditDiff::Fits(patch) = other_diff {
            self.work.tab[1 - at].undo.record(patch);
        }
        if let Some(other_next) = edit.other.filter(|_| other_changed) {
            self.put_draft(FILES[1 - at], other_next);
        }
        if primary_changed {
            self.raw_text = edit.next;
            self.work.tab[at].page_window = None;
            self.work.tab[at].page_generation += 1;
            true
        } else {
            false
        }
    }

    fn oversized_banner(&mut self, ui: &mut Ui, server: Option<&Server>, locked: bool) -> bool {
        let at = self.raw_file;
        let invalid = self
            .work
            .oversized
            .as_ref()
            .is_some_and(|o| o.revision != self.work.revision || o.file_slot != at);
        if invalid {
            self.work.oversized = None;
        }
        if let Some(done) = self
            .work
            .oversized
            .as_ref()
            .and_then(|o| o.checkpointing.as_ref())
            .and_then(|slot| crate::engine::lock(slot).take())
        {
            match done {
                Ok(()) => {
                    if let Some(pending) = self.work.oversized.take() {
                        self.work.drop_undo(at);
                        self.work.history = History::default();
                        if let Some(other_next) = pending.other_next {
                            self.change_manual(FILES[1 - at], other_next);
                        }
                        if pending.next_text != self.raw_text {
                            self.raw_text = pending.next_text;
                            self.work.tab[at].page_window = None;
                            self.work.tab[at].page_generation += 1;
                            self.work.drawer = Drawer::Changes;
                            return true;
                        }
                    }
                }
                Err(why) => {
                    if let Some(pending) = self.work.oversized.as_mut() {
                        pending.checkpointing = None;
                        pending.error = Some(format!("Could not save protected checkpoint: {why}. Edit was not applied."));
                    }
                }
            }
        }
        let Some(pending) = self.work.oversized.as_ref() else {
            return false;
        };
        let mut cancel = false;
        let mut start_checkpoint = false;
        let hard_refused = pending.next_text.is_empty() && pending.other_next.is_none() && pending.error.is_some();
        let busy = pending.checkpointing.is_some();
        // The copies are of the text as it is now, which is what Undo would have brought back.
        let recoverable = undo::checkpoint_recoverable(
            std::iter::once(self.raw_text.len()).chain(pending.other_next.as_ref().map(|_| self.working(1 - at).len())),
        );
        egui::Frame::new()
            .fill(INPUT)
            .stroke(egui::Stroke::new(1., WARN))
            .inner_margin(egui::Margin::symmetric(8, 6))
            .corner_radius(PANEL_RADIUS)
            .show(ui, |ui| {
                ui.colored_label(
                    WARN,
                    format!(
                        "{} needs {} of undo history (limit: {} per document).",
                        pending.label,
                        undo::format_bytes(pending.needed_bytes),
                        undo::format_bytes(pending.budget_bytes),
                    ),
                );
                if let Some(err) = &pending.error {
                    ui.colored_label(BAD, err);
                }
                if busy {
                    ui.horizontal(|ui| {
                        ui.spinner();
                        ui.label("Saving protected checkpoint…");
                    });
                } else {
                    ui.horizontal_wrapped(|ui| {
                        if !hard_refused {
                            if server.is_some() && !recoverable {
                                ui.colored_label(
                                    MUTED,
                                    format!(
                                        "No checkpoint is offered: History opens copies up to {}, so one of this file could not be restored. Narrow this edit or cancel.",
                                        undo::format_bytes(undo::MAX_CHECKPOINT_BYTES)
                                    ),
                                );
                            } else if server.is_some() {
                                if ui
                                    .add_enabled(!locked, styled("Save checkpoint & apply", Look::Primary))
                                    .on_hover_text(
                                        "Save a protected revision copy in History, clear undo for this file, and apply the edit.",
                                    )
                                    .clicked()
                                {
                                    start_checkpoint = true;
                                }
                            } else {
                                ui.colored_label(
                                    MUTED,
                                    "Protected local checkpoints are unavailable on a connected host. Narrow this edit or cancel.",
                                );
                            }
                        }
                        if ui.button("Cancel edit").clicked() {
                            cancel = true;
                        }
                    });
                }
            });
        if cancel {
            self.work.oversized = None;
        } else if start_checkpoint && recoverable {
            if let Some(server) = server.cloned() {
                let slot: Shared<Result<(), String>> = Arc::default();
                let file = FILES[at];
                let primary_bytes = self.raw_text.as_bytes().to_vec();
                let other_file = FILES[1 - at];
                let other_bytes = self
                    .work
                    .oversized
                    .as_ref()
                    .and_then(|o| o.other_next.as_ref())
                    .map(|_| self.working(1 - at).as_bytes().to_vec());
                let ctx = ui.ctx().clone();
                if let Some(pending) = self.work.oversized.as_mut() {
                    pending.error = None;
                    pending.checkpointing = Some(slot.clone());
                }
                self.looks.run(move |free| {
                    let result = crate::ini_guard::keep_revision(&server, file, &primary_bytes)
                        .and_then(|()| {
                            if let Some(bytes) = &other_bytes {
                                crate::ini_guard::keep_revision(&server, other_file, bytes)
                            } else {
                                Ok(())
                            }
                        })
                        .map_err(|e| e.to_string());
                    drop(free);
                    *crate::engine::lock(&slot) = Some(result);
                    ctx.request_repaint();
                });
            }
        }
        false
    }

    fn replace_drawer(&mut self, ui: &mut Ui, doc: &Document, locked: bool, remote: bool) -> Option<PendingEdit> {
        ui.strong("Replace matches");
        let at = self.raw_file;
        let selection = self.work.tab[at].selection.clone();
        let cursor = self.work.tab[at].cursor;
        if ui
            .add(
                egui::TextEdit::singleline(&mut self.work.replace)
                    .desired_width(f32::INFINITY)
                    .hint_text("Replace with…"),
            )
            .changed()
        {
            self.work.preview = None;
            self.work.replace_all_error = None;
        }
        ui.horizontal_wrapped(|ui| {
            for (s, label) in [
                (Scope::Selection, "Selection"),
                (Scope::Section, "Section"),
                (Scope::File, "File"),
                (Scope::Both, "Both files"),
            ] {
                if s == Scope::Both && (remote || self.editors.dirty()) {
                    continue;
                }
                if chip(ui, self.work.scope == s, label) {
                    self.work.scope = s;
                    self.work.preview = None;
                    self.work.replace_all_error = None;
                }
            }
        });
        if self.work.scope == Scope::Both && (remote || self.editors.dirty()) {
            self.work.scope = Scope::File;
            self.work.preview = None;
            self.work.replace_all_error = None;
        }
        let active = !locked && !self.find.is_empty();
        // Track the selection or section header without scanning the file on idle frames.
        let header = doc.lines.get(doc.line_at(cursor)).and_then(|line| line.header);
        if ui.add_enabled(active, egui::Button::new("Preview replacements")).clicked() {
            let revision = self.work.revision;
            let primary_scope = match self.work.scope {
                Scope::Selection => document::byte(&self.raw_text, selection.start)..document::byte(&self.raw_text, selection.end),
                Scope::Section => doc.section(doc.line_at(cursor), self.raw_text.len()),
                _ => 0..self.raw_text.len(),
            };
            let other = self.working(1 - at);
            let mut targets = vec![search::ReplaceTarget {
                at,
                text: &self.raw_text,
                scope: primary_scope.clone(),
            }];
            if self.work.scope == Scope::Both {
                targets.push(search::ReplaceTarget {
                    at: 1 - at,
                    text: other,
                    scope: 0..other.len(),
                });
            }
            let first_cursor = search::ReplaceCursor::default();
            let page = search::scan_replacement_page(
                &targets,
                &self.find,
                self.match_case,
                self.whole_word,
                first_cursor,
                search::DEFAULT_REPLACE_PAGE,
            );
            self.work.replace_all_error = None;
            self.work.preview = Some(ReplacementPreview {
                revision,
                scope: self.work.scope,
                primary_scope,
                term: self.find.clone(),
                replacement: self.work.replace.clone(),
                case: self.match_case,
                word: self.whole_word,
                selection: selection.clone(),
                header,
                page: 0,
                page_size: search::DEFAULT_REPLACE_PAGE,
                page_starts: vec![first_cursor],
                next: page.next,
                hits: page.hits,
            });
        }
        let other_len = self.working(1 - at).len();
        let stale = {
            let preview = self.work.preview.as_ref()?;
            preview.revision != self.work.revision
                || preview.scope != self.work.scope
                || (self.work.scope == Scope::Selection && preview.selection != selection)
                || (self.work.scope == Scope::Section && preview.header != header)
                || preview.term != self.find
                || preview.case != self.match_case
                || preview.word != self.whole_word
                || preview.replacement != self.work.replace
        };
        if stale {
            ui.colored_label(WARN, "Search changed. Preview again.");
            return None;
        }
        let mut prev_page = false;
        let mut next_page = false;
        let mut apply_page = false;
        let mut apply_all = false;
        let mut jump_line = None;
        {
            let preview = self.work.preview.as_mut().unwrap();
            let paged = preview.page > 0 || preview.next.is_some();
            if paged {
                let more = if preview.next.is_some() { ", more available" } else { "" };
                ui.colored_label(WARN, format!("Page {}, {} shown{more}", preview.page + 1, preview.hits.len()));
                ui.horizontal_wrapped(|ui| {
                    if ui.add_enabled(preview.page > 0, egui::Button::new("Previous page")).clicked() {
                        prev_page = true;
                    }
                    if ui.add_enabled(preview.next.is_some(), egui::Button::new("Next page")).clicked() {
                        next_page = true;
                    }
                });
            }
            if !preview.hits.is_empty() {
                ui.horizontal_wrapped(|ui| {
                    if ui.button("All on page").clicked() {
                        for hit in &mut preview.hits {
                            hit.checked = true;
                        }
                    }
                    if ui.button("None").clicked() {
                        for hit in &mut preview.hits {
                            hit.checked = false;
                        }
                    }
                });
            }
            let hits = &mut preview.hits;
            let replacement = &preview.replacement;
            let count = hits.iter().filter(|r| r.checked).count();
            let oversized = count.saturating_mul(replacement.len()) > 8 * 1024 * 1024
                || !replacements_fit(self.raw_text.len(), hits, at, replacement)
                || !replacements_fit(other_len, hits, 1 - at, replacement);
            if oversized {
                ui.colored_label(WARN, "Replacement too large. Narrow the search.");
            }
            if let Some(why) = self.work.replace_all_error {
                ui.colored_label(WARN, why);
            }
            let apply_label = if paged {
                format!("Apply {count} on page")
            } else {
                format!("Apply {count} to draft")
            };
            ui.horizontal_wrapped(|ui| {
                if ui
                    .add_enabled(active && count > 0 && !oversized, styled(&apply_label, Look::Primary))
                    .clicked()
                {
                    apply_page = true;
                }
                if paged
                    && ui
                        .add_enabled(active, egui::Button::new("Replace all pages"))
                        .on_hover_text("Replaces every match in this scope on every page, ticked or not.")
                        .clicked()
                {
                    apply_all = true;
                }
            });
            if paged {
                ui.colored_label(MUTED, "The ticks choose matches on this page only. Replace all pages ignores them.");
            }
            egui::ScrollArea::vertical()
                .id_salt(("matches", preview.page))
                .show_rows(ui, 25., hits.len(), |ui, range| {
                    for hit in &mut hits[range] {
                        ui.push_id((hit.at, hit.range.start), |ui| {
                            ui.horizontal(|ui| {
                                tick(ui, &mut hit.checked, format!("{}   Line {}", FILES[hit.at], hit.line));
                                if hit.at == at && ui.link("Go").clicked() {
                                    jump_line = Some(hit.line.saturating_sub(1));
                                }
                            });
                        });
                    }
                });
        }
        if let Some(line) = jump_line {
            let tab = &mut self.work.tab[at];
            let current = doc.line_at(tab.cursor);
            push_back(tab, current);
            reveal_line(doc, tab, &mut self.work.outline, line);
            if let Some(target) = doc.lines.get(line) {
                self.found = Some((target.character, target.character));
                self.work.focus_source = true;
            }
        }
        if prev_page || next_page {
            let nav = self.work.preview.as_ref().and_then(|preview| {
                let target_page = if prev_page {
                    preview.page.checked_sub(1)?
                } else {
                    preview.page + 1
                };
                let cursor = if prev_page {
                    *preview.page_starts.get(target_page)?
                } else {
                    preview.next?
                };
                Some((
                    target_page,
                    cursor,
                    preview.scope,
                    preview.primary_scope.clone(),
                    preview.term.clone(),
                    preview.case,
                    preview.word,
                    preview.page_size,
                ))
            });
            if let Some((target_page, cursor, scope, primary_scope, term, case, word, page_size)) = nav {
                let other = self.working(1 - at);
                let mut targets = vec![search::ReplaceTarget {
                    at,
                    text: &self.raw_text,
                    scope: primary_scope,
                }];
                if scope == Scope::Both {
                    targets.push(search::ReplaceTarget {
                        at: 1 - at,
                        text: other,
                        scope: 0..other.len(),
                    });
                }
                let scanned = search::scan_replacement_page(&targets, &term, case, word, cursor, page_size);
                if let Some(preview) = self.work.preview.as_mut() {
                    preview.page = target_page;
                    if preview.page_starts.len() == target_page {
                        preview.page_starts.push(cursor);
                    } else if let Some(slot) = preview.page_starts.get_mut(target_page) {
                        *slot = cursor;
                    }
                    preview.next = scanned.next;
                    preview.hits = scanned.hits;
                }
                self.work.replace_all_error = None;
            }
            return None;
        }
        if apply_all {
            let (scope, primary_scope, term, replacement, case, word) = {
                let preview = self.work.preview.as_ref().unwrap();
                (
                    preview.scope,
                    preview.primary_scope.clone(),
                    preview.term.clone(),
                    preview.replacement.clone(),
                    preview.case,
                    preview.word,
                )
            };
            let other = self.working(1 - at);
            let mut targets = vec![search::ReplaceTarget {
                at,
                text: &self.raw_text,
                scope: primary_scope,
            }];
            if scope == Scope::Both {
                targets.push(search::ReplaceTarget {
                    at: 1 - at,
                    text: other,
                    scope: 0..other.len(),
                });
            }
            match search::replace_all_scoped(&targets, &term, &replacement, case, word, MAX_REPLACED_BYTES) {
                Ok(outcome) if outcome.count > 0 => {
                    self.work.preview = None;
                    self.work.replace_all_error = None;
                    self.work.drawer = Drawer::Changes;
                    return Some(PendingEdit {
                        label: "Replace all pages",
                        next: outcome.primary.unwrap_or_else(|| self.raw_text.clone()),
                        other: outcome.secondary,
                    });
                }
                Ok(_) => return None,
                Err(why) => {
                    self.work.replace_all_error = Some(why);
                    return None;
                }
            }
        }
        if !apply_page {
            return None;
        }
        let (next, other_next) = {
            let preview = self.work.preview.as_ref().unwrap();
            let other = self
                .work
                .other
                .as_ref()
                .map(|d| d.text.as_str())
                .or_else(|| self.text.get(FILES[1 - at]).map(String::as_str))
                .unwrap_or_default();
            (
                apply_replacements(&self.raw_text, &preview.hits, at, &preview.replacement),
                apply_replacements(other, &preview.hits, 1 - at, &preview.replacement),
            )
        };
        if next.is_none() && other_next.is_none() {
            return None;
        }
        self.work.preview = None;
        self.work.replace_all_error = None;
        self.work.drawer = Drawer::Changes;
        Some(PendingEdit {
            label: "Replace matches",
            next: next.unwrap_or_else(|| self.raw_text.clone()),
            other: other_next,
        })
    }
}

fn highlight(ui: &Ui, buffer: &dyn egui::TextBuffer, width: f32) -> Arc<egui::Galley> {
    source_layout(ui, buffer, width, false)
}
fn source_layout(ui: &Ui, buffer: &dyn egui::TextBuffer, width: f32, json: bool) -> Arc<egui::Galley> {
    let text = buffer.as_str();
    let mut job = egui::text::LayoutJob::default();
    job.wrap.max_width = width;
    let font = egui::TextStyle::Monospace.resolve(ui.style());
    let mut append = |s: &str, color| {
        job.append(
            s,
            0.0,
            egui::TextFormat {
                font_id: font.clone(),
                color,
                ..Default::default()
            },
        );
    };
    if json {
        // Highlight tokens without parsing, reformatting or dropping unfinished input.
        let mut tokens = text.char_indices().peekable();
        while let Some((start, ch)) = tokens.next() {
            let color = match ch {
                '"' => {
                    let mut escaped = false;
                    for (_, c) in tokens.by_ref() {
                        if !escaped && c == '"' {
                            break;
                        }
                        escaped = !escaped && c == '\\';
                    }
                    let end = tokens.peek().map_or(text.len(), |p| p.0);
                    if text[end..].trim_start().starts_with(':') {
                        LINK
                    } else {
                        TEXT
                    }
                }
                '{' | '}' | '[' | ']' => ACCENT,
                ':' | ',' => MUTED,
                _ if ch.is_whitespace() => {
                    while tokens.next_if(|(_, c)| c.is_whitespace()).is_some() {}
                    TEXT
                }
                _ => {
                    while tokens
                        .next_if(|(_, c)| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
                        .is_some()
                    {}
                    GOOD
                }
            };
            let end = tokens.peek().map_or(text.len(), |p| p.0);
            append(&text[start..end], color);
        }
        return ui.painter().layout_job(job);
    }
    for row in ini::rows(text) {
        let trimmed = row.trim_start();
        if trimmed.starts_with('[') {
            append(row, ACCENT);
        } else if trimmed.starts_with([';', '#']) || trimmed.starts_with("//") {
            append(row, MUTED);
        } else if let Some((key, value)) = row.split_once('=') {
            append(key, LINK);
            append("=", MUTED);
            let v = value.trim();
            append(
                value,
                if known_switch(v).is_some() || v.parse::<f64>().is_ok() {
                    GOOD
                } else {
                    TEXT
                },
            );
        } else {
            append(row, TEXT);
        }
    }
    ui.painter().layout_job(job)
}

fn source_frame<R>(ui: &mut Ui, height: f32, draw: impl FnOnce(&mut Ui, f32) -> (R, bool)) -> R {
    let frame = egui::Frame::new()
        .fill(INPUT)
        .inner_margin(egui::Margin::symmetric(4, 6))
        .stroke(egui::Stroke::new(1., LINE))
        .corner_radius(PANEL_RADIUS)
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            draw(ui, (height - 14.).max(40.))
        });
    let (result, focused) = frame.inner;
    if focused {
        ui.painter().rect_stroke(
            frame.response.rect,
            PANEL_RADIUS,
            egui::Stroke::new(1., ACCENT),
            egui::StrokeKind::Inside,
        );
    }
    result
}

pub(in crate::ui) fn plugin_source(
    ui: &mut Ui,
    id: egui::Id,
    text: &mut String,
    json: bool,
    first_line: usize,
    height: f32,
) -> egui::Response {
    source_frame(ui, height, |ui, height| {
        egui::ScrollArea::vertical()
            .id_salt(("plugin-source", id))
            .max_height(height)
            .auto_shrink(false)
            .show(ui, |ui| {
                let origin = ui.cursor().min;
                let mut layout = |ui: &Ui, buffer: &dyn egui::TextBuffer, width: f32| source_layout(ui, buffer, width, json);
                let output = ui
                    .horizontal_top(|ui| {
                        ui.add_space(54.);
                        egui::TextEdit::multiline(text)
                            .id(id)
                            .frame(egui::Frame::NONE)
                            .code_editor()
                            .lock_focus(false)
                            .desired_width(ui.available_width())
                            .desired_rows(9)
                            .layouter(&mut layout)
                            .show(ui)
                    })
                    .inner;
                let mut index = 0;
                let selected = output.cursor_range.map(|cursor| cursor.primary.index.0);
                for (i, row) in ini::rows(output.galley.text()).enumerate() {
                    let pos = output
                        .galley
                        .pos_from_cursor(CCursor::new(index))
                        .translate(output.galley_pos.to_vec2());
                    if pos.top() > ui.clip_rect().bottom() {
                        break;
                    }
                    let end = index + row.chars().count();
                    if pos.bottom() >= ui.clip_rect().top() {
                        let active = selected.is_some_and(|n| n >= index && (n < end || end == n && !row.ends_with('\n')));
                        ui.painter().text(
                            egui::pos2(origin.x + 50., pos.center().y),
                            egui::Align2::RIGHT_CENTER,
                            (first_line + i).to_string(),
                            egui::TextStyle::Monospace.resolve(ui.style()),
                            if active { ACCENT } else { MUTED },
                        );
                    }
                    index = end;
                }
                let focused = output.response.has_focus();
                (egui::Response::clone(&output.response), focused)
            })
            .inner
    })
}

impl App {
    pub(super) fn raw_editor(&mut self, ui: &mut Ui, index: usize, file: &'static str, locked: bool, server: Option<&Server>) -> bool {
        let shortcuts = self.raw_shortcuts_allowed();
        let remote = server.is_none();
        let at = slot(file);
        let state = &mut self.settings;
        state.poll_index(ui.ctx(), file, remote, || self.engine.config().repeatable_settings.clone());
        if let Some(error) = state.work.indexer.error {
            ui.colored_label(WARN, error);
            return false;
        }
        let Some(mut doc) = state.work.document.take() else {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label("Indexing sections and settings…");
            });
            return false;
        };
        let refreshing = state.work.indexer.due.is_some();
        if std::mem::take(&mut state.work.screenshot) {
            if let Some(l) = doc
                .lines
                .iter()
                .find(|l| l.setting.is_some_and(|s| s.key == "HarvestAmountMultiplier"))
            {
                state.work.tab[at].cursor = l.character;
                state.found = Some((l.character, l.character));
                state.work.drawer = Drawer::Inspect;
            }
        }
        if shortcuts && ui.input_mut(|i| i.consume_key(egui::Modifiers::COMMAND, egui::Key::I)) {
            state.work.drawer = if state.work.drawer == Drawer::Inspect {
                Drawer::Closed
            } else {
                Drawer::Inspect
            };
        }
        if shortcuts && ui.input_mut(|i| i.consume_key(egui::Modifiers::COMMAND, egui::Key::F)) {
            state.work.find_visible = true;
            state.refocus_find = true;
        }
        if shortcuts && ui.input(|i| i.key_pressed(egui::Key::F3)) && !state.find.is_empty() {
            state.work.find_visible = true;
        }
        if shortcuts && ui.input_mut(|i| i.consume_key(egui::Modifiers::COMMAND, egui::Key::H)) {
            state.work.drawer = Drawer::Replace;
            state.refocus_find = true;
        }
        if shortcuts && ui.input_mut(|i| i.consume_key(egui::Modifiers::COMMAND, egui::Key::G)) {
            state.work.go_focus = true;
        }
        if shortcuts && ui.input_mut(|i| i.consume_key(egui::Modifiers::COMMAND, egui::Key::Space)) {
            state.work.drawer = Drawer::Insert;
            state.work.insert_limit = None;
            state.work.focus_insert = true;
        }
        if shortcuts && ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape)) {
            if state.work.drawer == Drawer::Insert && state.work.insert_limit.take().is_some() {
                state.work.focus_insert = true;
            } else {
                if !state.work.find_visible || state.work.drawer == Drawer::Replace {
                    state.work.drawer = Drawer::Closed;
                }
                state.work.find_visible = false;
                state.work.focus_source = true;
            }
        }
        let mut history_changed = false;
        // Applied after the source is drawn, like the footer's buttons, so it is never laid out from an index
        // of the text as it was.
        let (mut do_undo, mut do_redo) = (false, false);
        // Taken before the source editor sees them, so its own undo can never disagree with the journal.
        // Any other focused widget keeps its keys.
        let focus = ui.memory(|m| m.focused());
        let in_source = focus.is_some() && focus == state.work.source_id;
        if shortcuts && (in_source || (focus.is_none() && !locked && !refreshing)) {
            if ui.input_mut(|i| {
                i.consume_key(egui::Modifiers::SHIFT | egui::Modifiers::COMMAND, egui::Key::Z)
                    || i.consume_key(egui::Modifiers::COMMAND, egui::Key::Y)
            }) {
                do_redo = !locked;
            } else if ui.input_mut(|i| i.consume_key(egui::Modifiers::COMMAND, egui::Key::Z)) {
                do_undo = !locked;
            }
        }
        // The editor gets a new id with each step, so it is given the focus back.
        let refocus = in_source && (do_undo || do_redo);
        let mut next: Option<PendingEdit> = None;
        let compact = ui.available_width() < 910.;
        ui.horizontal_wrapped(|ui| {
            for (drawer, label) in [
                (Drawer::Outline, "Outline".to_owned()),
                (Drawer::Inspect, "Inspect".into()),
                (Drawer::Insert, "Insert".into()),
                (Drawer::Problems, format!("Problems   {}", doc.problems.len())),
                (Drawer::Changes, format!("Changes   {}", doc.hunks.len())),
            ] {
                if compact && drawer == Drawer::Insert {
                    continue;
                }
                if drawer == Drawer::Problems {
                    ui.separator();
                }
                let on = state.work.drawer == drawer;
                if chip(ui, on, &label) {
                    state.work.drawer = if on { Drawer::Closed } else { drawer };
                    if state.work.drawer == Drawer::Insert {
                        state.work.insert_limit = None;
                        state.work.focus_insert = true;
                    }
                    state.work.launch = None;
                    state.work.launching = None;
                }
            }
            ui.separator();
            if chip(ui, state.work.find_visible || state.work.drawer == Drawer::Replace, "Find") {
                if state.work.drawer == Drawer::Replace {
                    state.work.drawer = Drawer::Closed;
                }
                state.work.find_visible = !state.work.find_visible;
                state.refocus_find = state.work.find_visible;
            }
            if chip(ui, state.work.drawer == Drawer::Replace, "Replace") {
                state.work.drawer = if state.work.drawer == Drawer::Replace {
                    Drawer::Closed
                } else {
                    Drawer::Replace
                };
                state.refocus_find = state.work.drawer == Drawer::Replace;
            }
            ui.menu_button("Tools", |ui| {
                if compact || !remote {
                    for (drawer, label) in [
                        (Drawer::Insert, "Insert a setting"),
                        (Drawer::Launch, "Next start"),
                        (Drawer::History, "History"),
                    ] {
                        if (if drawer == Drawer::Insert { compact } else { !remote }) && ui.button(label).clicked() {
                            state.work.drawer = drawer;
                            if drawer == Drawer::Insert {
                                state.work.insert_limit = None;
                                state.work.focus_insert = true;
                            }
                            state.work.launch = None;
                            state.work.launching = None;
                            ui.close();
                        }
                    }
                    ui.separator();
                }
                if ui.button("Focus source").clicked() {
                    state.work.drawer = Drawer::Closed;
                    state.work.focus_source = true;
                    state.work.find_visible = false;
                    ui.close();
                }
                let mut wrap = !state.work.no_wrap;
                if tick(ui, &mut wrap, "Wrap lines").changed() {
                    state.work.no_wrap = !wrap;
                }
                let mut guides = !state.work.hide_indent_guides;
                if tick(ui, &mut guides, "Indent guides").changed() {
                    state.work.hide_indent_guides = !guides;
                }
                tick(ui, &mut state.work.plain, "Plain text");
                tick(ui, &mut state.work.whitespace, "Show spaces and tabs");
                tick(ui, &mut state.work.indent_tab, "Tab inserts indentation");
                ui.separator();
                let undo_used = state.work.tab[at].undo.total_bytes();
                let undo_budget = state.work.tab[at].undo.budget();
                let undo_tip = format!(
                    "Document undo history: {} / {}",
                    undo::format_bytes(undo_used),
                    undo::format_bytes(undo_budget)
                );
                if ui
                    .add_enabled(
                        !locked && !refreshing && state.work.tab[at].undo.can_undo(),
                        egui::Button::new("Undo"),
                    )
                    .on_hover_text(undo_tip.as_str())
                    .clicked()
                {
                    do_undo = true;
                    ui.close();
                }
                if ui
                    .add_enabled(
                        !locked && !refreshing && state.work.tab[at].undo.can_redo(),
                        egui::Button::new("Redo"),
                    )
                    .on_hover_text(undo_tip.as_str())
                    .clicked()
                {
                    do_redo = true;
                    ui.close();
                }
                if !doc.hunks.is_empty() {
                    let cur = doc.line_at(state.work.tab[at].cursor);
                    if ui.add_enabled(!refreshing, egui::Button::new("Previous change")).clicked() {
                        if let Some(idx) = guides::prev_hunk(&doc.hunks, cur) {
                            let target = doc.hunks[idx].line;
                            let tab = &mut state.work.tab[at];
                            push_back(tab, cur);
                            reveal_line(&doc, tab, &mut state.work.outline, target);
                            tab.hunk_page = guides::hunk_page_for(idx, guides::HUNK_PAGE_SIZE);
                            if let Some(to) = doc.lines.get(target) {
                                state.found = Some((to.character, to.character));
                                state.work.focus_source = true;
                            }
                        }
                        ui.close();
                    }
                    if ui.add_enabled(!refreshing, egui::Button::new("Next change")).clicked() {
                        if let Some(idx) = guides::next_hunk(&doc.hunks, cur) {
                            let target = doc.hunks[idx].line;
                            let tab = &mut state.work.tab[at];
                            push_back(tab, cur);
                            reveal_line(&doc, tab, &mut state.work.outline, target);
                            tab.hunk_page = guides::hunk_page_for(idx, guides::HUNK_PAGE_SIZE);
                            if let Some(to) = doc.lines.get(target) {
                                state.found = Some((to.character, to.character));
                                state.work.focus_source = true;
                            }
                        }
                        ui.close();
                    }
                }
                ui.separator();
                ui.label("Ctrl+F   Find     F3   Next match");
                ui.label("Ctrl+H   Replace     Ctrl+G   Go to line");
                ui.label("Ctrl+Space   Insert     Ctrl+S   Save");
                ui.label("Ctrl+I   Inspect setting");
                ui.label("Esc   Return to source");
                ui.separator();
                let i = doc.line_at(state.work.tab[at].cursor);
                for op in ["Comment", "Duplicate", "Move up", "Move down"] {
                    if ui.add_enabled(!locked && !refreshing, egui::Button::new(op)).clicked() {
                        next = document::line_edit(&state.raw_text, &doc, i, op).map(|edited| PendingEdit {
                            label: op,
                            next: edited,
                            other: None,
                        });
                        ui.close();
                    }
                }
            });
        });
        if state.raw_text.is_empty() && !locked && ui.button(format!("Start with [{}]", usual_section(file))).clicked() {
            next = Some(PendingEdit {
                label: "Start section",
                next: format!("[{}]\r\n", usual_section(file)),
                other: None,
            });
        }
        if !refreshing && state.work.drawer == Drawer::Launch && state.work.launch.is_none() {
            if let Some(slot) = &state.work.launching {
                let done = crate::engine::lock(slot).take();
                if let Some(result) = done {
                    state.work.launch = Some(result);
                    state.work.launching = None;
                }
            } else if let Some(server) = server.cloned() {
                let slot: Shared<Comparisons> = Arc::default();
                state.work.launching = Some(slot.clone());
                let (text, ctx) = (state.raw_text.clone(), ui.ctx().clone());
                let port = self.engine.config().dynamic_port;
                state.work.comparisons.run(move |free| {
                    let result = launch::preview_ini(&server, file, &text, index, port).map(|preview| compare(&text, &preview));
                    drop(free);
                    *crate::engine::lock(&slot) = Some(result);
                    ctx.request_repaint();
                });
            } else {
                state.work.drawer = Drawer::Closed;
            }
        }
        if state.work.drawer == Drawer::History && !remote {
            let history = &mut state.work.history;
            if let Some(slot) = &history.pending {
                let done = crate::engine::lock(slot).take();
                if let Some(done) = done {
                    history.loaded = Some(done);
                    history.pending = None;
                }
            } else if history.loaded.is_none() {
                if let Some(server) = server.cloned() {
                    let slot: Shared<Comparisons> = Arc::default();
                    let ctx = ui.ctx().clone();
                    history.pending = Some(slot.clone());
                    state.looks.run(move |free| {
                        let result = crate::ini_guard::history(&server, file);
                        drop(free);
                        *crate::engine::lock(&slot) = Some(result);
                        ctx.request_repaint();
                    });
                }
            }
        } else {
            state.work.history = History::default();
            if state.work.drawer == Drawer::History {
                state.work.drawer = Drawer::Closed;
            }
        }
        if state.work.find_visible || state.work.drawer == Drawer::Replace {
            self.raw_find(ui);
            self.settings.paged_search_bar(ui);
        }
        let state = &mut self.settings;
        if state.oversized_banner(ui, server, locked) {
            history_changed = true;
        }
        let mut open_data = false;
        let width = ui.available_width();
        let available = ui.available_height().min(ui.clip_rect().bottom() - ui.cursor().min.y);
        let footer = if width < 540. || doc.large {
            BUTTON_HEIGHT * 2.0 + 30.
        } else {
            BUTTON_HEIGHT + 22.
        };
        let height = (available - footer).max(104.);
        let mut source_changed = false;
        let narrow = width < 760.;
        let show_panel = state.work.drawer != Drawer::Closed;
        let dual = width >= 1100. && state.work.drawer == Drawer::Inspect;
        let panel_width = if narrow { width } else { (width * 0.25).clamp(240., 360.) };
        let panel_height = if !narrow {
            height
        } else if state.work.drawer == Drawer::Inspect || (state.work.drawer == Drawer::Insert && state.work.insert_limit.is_some()) {
            (height * 0.48).min(195.)
        } else {
            (height * 0.48).min(190.)
        };
        let right_panel = show_panel && !narrow && state.work.drawer != Drawer::Outline;
        let mut draw = |ui: &mut Ui| {
            ui.set_max_height(height);
            if dual {
                ui.allocate_ui_with_layout(
                    egui::vec2(panel_width, panel_height),
                    egui::Layout::top_down(egui::Align::Min),
                    |ui| {
                        ui.set_width(panel_width);
                        ui.set_max_height(panel_height);
                        if refreshing {
                            ui.label("Updating outline…");
                            return;
                        }
                        state.work.drawer = Drawer::Outline;
                        state.drawer(ui, &doc, locked, server, &mut open_data);
                        state.work.drawer = Drawer::Inspect;
                    },
                );
                ui.separator();
            }
            let panel = |ui: &mut Ui, state: &mut SettingsState, next: &mut Option<PendingEdit>, open_data: &mut bool, updating: bool| {
                ui.allocate_ui_with_layout(
                    egui::vec2(panel_width, panel_height),
                    egui::Layout::top_down(egui::Align::Min),
                    |ui| {
                        ui.set_width(panel_width);
                        ui.set_max_height(panel_height);
                        if refreshing || updating {
                            ui.label("Updating settings…");
                            return;
                        }
                        let limit = state.work.drawer == Drawer::Insert && state.work.insert_limit.is_some();
                        let change = if state.work.drawer == Drawer::Inspect || limit {
                            egui::ScrollArea::vertical()
                                .id_salt(("inspector", limit))
                                .auto_shrink(false)
                                .show(ui, |ui| state.drawer(ui, &doc, locked, server, open_data))
                                .inner
                                .map(|text| PendingEdit {
                                    label: "Setting edit",
                                    next: text,
                                    other: None,
                                })
                        } else if state.work.drawer == Drawer::Replace {
                            state.replace_drawer(ui, &doc, locked, remote)
                        } else {
                            let label = match state.work.drawer {
                                Drawer::History => "Restore revision",
                                Drawer::Changes => "Revert change",
                                Drawer::Problems => "Deduplicate settings",
                                _ => "Draft edit",
                            };
                            state.drawer(ui, &doc, locked, server, open_data).map(|text| PendingEdit {
                                label,
                                next: text,
                                other: None,
                            })
                        };
                        if change.is_some() {
                            *next = change;
                        }
                    },
                );
            };
            if show_panel && !right_panel {
                panel(ui, state, &mut next, &mut open_data, false);
                ui.separator();
            }
            let source_height = if narrow && show_panel {
                (height - panel_height - 24.).max(56.)
            } else {
                height
            };
            let source_width = if right_panel {
                (ui.available_width() - panel_width - 3. * ui.spacing().item_spacing.x - 8.).max(180.)
            } else {
                ui.available_width()
            };
            ui.allocate_ui_with_layout(
                egui::vec2(source_width, source_height),
                egui::Layout::top_down(egui::Align::Min),
                |ui| {
                    ui.set_width(source_width);
                    source_changed = source_frame(ui, source_height, |ui, height| source(ui, state, &doc, locked, height));
                },
            );
            if right_panel {
                ui.separator();
                // Reserve the same panel while TextEdit's new buffer is awaiting fresh spans.
                panel(ui, state, &mut next, &mut open_data, source_changed);
                if source_changed {
                    ui.ctx().request_repaint();
                }
            }
        };
        if narrow {
            ui.allocate_ui_with_layout(egui::vec2(width, height), egui::Layout::top_down(egui::Align::Min), &mut draw);
        } else {
            ui.allocate_ui_with_layout(egui::vec2(width, height), egui::Layout::left_to_right(egui::Align::Min), &mut draw);
        }
        if open_data {
            state.editors.which = 4;
            self.tab = 2;
        }
        let tab = &mut state.work.tab[at];
        let line = doc.line_at(tab.cursor);
        let column = tab.cursor.saturating_sub(doc.lines.get(line).map_or(0, |l| l.character)) + 1;
        ui.horizontal_wrapped(|ui| {
            if refreshing {
                ui.colored_label(MUTED, "Updating line numbers and checks…");
                return;
            }
            ui.monospace(format!("Ln {}  Col {}", line + 1, column));
            let go = spoken(
                ui.add(
                    egui::TextEdit::singleline(&mut state.work.goto)
                        .desired_width(102.)
                        .hint_text("Go to line"),
                ),
                "Go to line",
            )
            .on_hover_text("Ctrl+G focuses this field. Enter a line number and press Enter.");
            if std::mem::take(&mut state.work.go_focus) {
                go.request_focus();
            }
            if go.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                if let Some(target) = guides::clamp_goto_line(&state.work.goto, doc.lines.len()) {
                    if let Some(to) = doc.lines.get(target) {
                        push_back(tab, line);
                        reveal_line(&doc, tab, &mut state.work.outline, target);
                        state.found = Some((to.character, to.character));
                        state.work.focus_source = true;
                        state.work.goto.clear();
                    }
                }
            }
            if ui
                .add_enabled(!tab.back.is_empty(), egui::Button::new("Back"))
                .on_hover_text("Return to your previous line")
                .on_disabled_hover_text("Jump to another line to enable Back.")
                .clicked()
            {
                if let Some(target) = tab.back.pop() {
                    if let Some(to) = doc.lines.get(target) {
                        reveal_line(&doc, tab, &mut state.work.outline, target);
                        state.found = Some((to.character, to.character));
                    }
                }
            }
            if !locked && (tab.undo.can_undo() || tab.undo.can_redo()) {
                let tip = format!(
                    "Undo history: {} / {}",
                    undo::format_bytes(tab.undo.total_bytes()),
                    undo::format_bytes(tab.undo.budget())
                );
                if ui
                    .add_enabled(!source_changed && tab.undo.can_undo(), egui::Button::new("Undo"))
                    .on_hover_text(tip.as_str())
                    .clicked()
                {
                    do_undo = true;
                }
                if ui
                    .add_enabled(!source_changed && tab.undo.can_redo(), egui::Button::new("Redo"))
                    .on_hover_text(tip.as_str())
                    .clicked()
                {
                    do_redo = true;
                }
            }
            ui.colored_label(
                MUTED,
                format!(
                    "{} lines     {}     {}     {} bytes",
                    doc.lines.len(),
                    state.encodings[at],
                    doc.endings,
                    state.raw_text.len()
                ),
            );
            if doc.large {
                ui.colored_label(WARN, "Paged source");
                let next_line = tab.page_window.as_ref().map_or(doc.lines.len(), |(_, bytes)| {
                    doc.lines.partition_point(|l| l.bytes.start < bytes.end)
                });
                if ui
                    .add_enabled(!source_changed && tab.page > 0, egui::Button::new("Previous page"))
                    .clicked()
                {
                    // A jump or paste can leave a short page before this one.
                    // End it exactly at the current start so Next returns here.
                    let end = doc.lines[tab.page].bytes.start;
                    tab.page = previous_page(&doc, tab.page);
                    tab.page_window = Some((tab.page, doc.lines[tab.page].bytes.start..end));
                    tab.long_edit = None;
                    tab.page_generation += 1;
                }
                if ui
                    .add_enabled(!source_changed && next_line < doc.lines.len(), egui::Button::new("Next page"))
                    .clicked()
                {
                    tab.page = next_line;
                    tab.long_edit = None;
                }
            }
        });
        let typed = source_changed;
        // A step taken in the frame the text changed would be against the wrong text.
        if !typed && ((do_undo && state.undo_current()) || (do_redo && state.redo_current())) {
            history_changed = true;
            state.work.focus_source |= refocus;
        }
        if history_changed {
            source_changed = true;
        }
        if let Some(edit) = next.filter(|_| !locked && !source_changed) {
            if state.apply_guarded_edit(edit) {
                source_changed = true;
            } else if state.work.oversized.is_some() {
                ui.ctx().request_repaint();
            }
        }
        if source_changed {
            let jump = if !typed { state.found.take() } else { None };
            state.reset_find();
            state.found = jump;
            // Only typing keeps its page. Any other change was drawn from an index of the text before it.
            let window = state.work.tab[at].page_window.take().filter(|_| typed);
            let long_offset = if typed { state.work.tab[at].long_offset } else { 0 };
            let long_edit = if typed { state.work.tab[at].long_edit.take() } else { None };
            state.work.invalidate();
            state.work.tab[at].page_window = window;
            state.work.tab[at].long_offset = long_offset;
            state.work.tab[at].long_edit = long_edit;
            if typed && state.raw_text.len() >= ASYNC_BYTES {
                // Only the current, fixed page window is editable during the debounce.
                // No cached source span can be used for an edit until indexing finishes.
                state.work.document = Some(doc);
                state.work.indexer.due = Some(Instant::now() + REINDEX_DELAY);
                ui.ctx().request_repaint_after(REINDEX_DELAY);
            }
        } else {
            state.work.document = Some(std::mem::take(&mut doc));
            if let Some(setting) = state.work.navigate.take() {
                state.locate_setting(setting, &self.engine.config().repeatable_settings);
                ui.ctx().request_repaint();
            }
        }
        source_changed
    }
}

fn page_end(doc: &Document, first: usize) -> usize {
    let Some(line) = doc.lines.get(first) else { return 0 };
    let cap = line.bytes.start + PAGE_BYTES;
    doc.lines[first..]
        .iter()
        .take(PAGE)
        .take_while(|l| l.bytes.end <= cap)
        .last()
        .unwrap_or(line)
        .bytes
        .end
}

fn previous_page(doc: &Document, first: usize) -> usize {
    let last = first.min(doc.lines.len());
    if last == 0 {
        return 0;
    }
    let end = doc.lines[last - 1].bytes.end;
    let count = doc.lines[..last]
        .iter()
        .rev()
        .take(PAGE)
        .take_while(|l| end - l.bytes.start <= PAGE_BYTES)
        .count();
    last - count.max(1)
}

const PREVIEW_BYTES: usize = 8192;

fn preview_range(line: &str, offset: usize) -> Range<usize> {
    let start = line.floor_char_boundary(offset.min(line.len()));
    start..line.floor_char_boundary(start.saturating_add(PREVIEW_BYTES).min(line.len()))
}

/// The most of a long line the plain editor holds. It lays out all of its text on every frame, and a paste
/// can grow the part being edited as far as the undo budget.
const MAX_PART_BYTES: usize = 8 * PREVIEW_BYTES;

/// Where in its line the read-only preview takes over once an edited part of `len` bytes, starting `start`
/// bytes into the line, has outgrown the editor: just before the caret, `caret` bytes into the part.
fn outgrown_part(len: usize, start: usize, caret: usize) -> Option<usize> {
    (len > MAX_PART_BYTES).then(|| start.saturating_add(caret.min(len)).saturating_sub(80))
}

struct PasteGuard<'a> {
    full: &'a str,
    revision: u64,
    file_slot: usize,
    budget: usize,
    window_start: usize,
    buffer: &'a str,
    local_selection: Range<usize>,
}

fn intercept_oversized_paste(ui: &Ui, editor_id: egui::Id, guard: PasteGuard<'_>) -> Option<undo::OversizedEdit> {
    if !ui.memory(|m| m.has_focus(editor_id)) {
        return None;
    }
    let full = guard.full;
    let sel_start = document::byte(guard.buffer, guard.local_selection.start);
    let sel_end = document::byte(guard.buffer, guard.local_selection.end);
    let abs_start = full.floor_char_boundary(guard.window_start.saturating_add(sel_start).min(full.len()));
    let abs_end = full.floor_char_boundary(guard.window_start.saturating_add(sel_end).min(full.len()).max(abs_start));
    let removed_len = abs_end - abs_start;
    let pasted = ui.input(|i| {
        i.events.iter().find_map(|event| match event {
            egui::Event::Paste(text) => {
                let needed = removed_len.saturating_add(text.len());
                let next_total = full.len().saturating_sub(removed_len).saturating_add(text.len());
                (needed > guard.budget || next_total as u64 > ini::MAX_LOCAL_BYTES).then(|| text.clone())
            }
            _ => None,
        })
    })?;
    ui.input_mut(|i| i.events.retain(|event| !matches!(event, egui::Event::Paste(_))));
    let needed_bytes = removed_len.saturating_add(pasted.len());
    let next_total = full.len().saturating_sub(removed_len).saturating_add(pasted.len());
    if next_total as u64 > ini::MAX_LOCAL_BYTES {
        return Some(undo::OversizedEdit {
            revision: guard.revision,
            file_slot: guard.file_slot,
            label: "Paste".into(),
            next_text: String::new(),
            other_next: None,
            needed_bytes,
            budget_bytes: guard.budget,
            checkpointing: None,
            error: Some("Paste exceeds the 64 MiB local file limit and was refused.".into()),
        });
    }
    let mut next_text = String::with_capacity(next_total);
    next_text.push_str(&full[..abs_start]);
    next_text.push_str(&pasted);
    next_text.push_str(&full[abs_end..]);
    Some(undo::OversizedEdit {
        revision: guard.revision,
        file_slot: guard.file_slot,
        label: "Paste".into(),
        next_text,
        other_next: None,
        needed_bytes,
        budget_bytes: guard.budget,
        checkpointing: None,
        error: None,
    })
}

fn source(ui: &mut Ui, state: &mut SettingsState, doc: &Document, locked: bool, height: f32) -> (bool, bool) {
    let at = state.raw_file;
    let tab = &mut state.work.tab[at];
    let refreshing = state.work.indexer.due.is_some();
    let found = if refreshing { None } else { state.found.take() };
    if let Some((start, _)) = found {
        tab.cursor = start;
        if doc.large
            && !tab.page_window.as_ref().is_some_and(|(first, range)| {
                *first == tab.page && doc.lines.get(doc.line_at(start)).is_some_and(|l| range.contains(&l.bytes.start))
            })
        {
            tab.page = doc.line_at(start);
        }
    }
    tab.page = if doc.large {
        tab.page.min(doc.lines.len().saturating_sub(1))
    } else {
        0
    };
    let first = tab.page;
    let first_char = doc.lines.get(first).map_or(0, |l| l.character);
    let start = doc.lines.get(first).map_or(0, |l| l.bytes.start);
    let end = if doc.large { page_end(doc, first) } else { state.raw_text.len() };
    if doc.large
        && tab.page_window.as_ref().is_none_or(|(p, r)| {
            *p != first
                || r.start != start
                || r.is_empty()
                || state.raw_text.get(r.clone()).is_none()
                || (!refreshing && r.len() > PAGE_BYTES && end < r.end)
        })
    {
        tab.page_window = Some((tab.page, start..end));
        tab.long_offset = 0;
        tab.long_edit = None;
        tab.page_generation += 1;
    } else if !doc.large {
        tab.page_window = None;
        tab.long_edit = None;
    }
    let range = tab.page_window.as_ref().map_or(start..end, |(_, r)| r.clone());
    let end = range.end;
    let identity = (
        "ini-source",
        &state.work.session,
        state.work.generation,
        at,
        tab.page,
        tab.page_generation,
    );
    if state.raw_text.get(range.clone()).is_none() {
        ui.colored_label(MUTED, "Updating the line index…");
        return (false, false);
    }
    if end - start > PAGE_BYTES {
        // Never pass a multi-megabyte line to egui's text layout or let a
        // partial preview overwrite the complete file.
        if let Some((a, _)) = found {
            let line = &state.raw_text[range.clone()];
            let byte = line.char_indices().nth(a.saturating_sub(first_char)).map_or(line.len(), |(i, _)| i);
            tab.long_offset = byte.saturating_sub(80);
            tab.long_edit = None;
        }
        if tab.long_edit.as_ref().is_some_and(|e| {
            e.line_start != range.start
                || e.abs_range.start < range.start
                || e.abs_range.end > range.end
                || state.raw_text.get(e.abs_range.clone()).is_none()
        }) {
            tab.long_edit = None;
        }
        let line = &state.raw_text[range.clone()];
        let shown = preview_range(line, tab.long_offset);
        let editing = !locked && tab.long_edit.is_some();
        ui.colored_label(
            WARN,
            if editing {
                "Windowed plain edit of one part of this long line. Only this slice can change; the rest of the file stays untouched."
            } else {
                "This long line is read-only. Edit this part in plain mode, use Find and Replace, or open it in your editor."
            },
        );
        let mut start_edit = false;
        let mut stop_edit = false;
        let mut nav_offset = None;
        ui.horizontal_wrapped(|ui| {
            let view_start = tab.long_edit.as_ref().map_or(shown.start, |e| e.abs_range.start - range.start);
            let view_end = tab.long_edit.as_ref().map_or(shown.end, |e| e.abs_range.end - range.start);
            if ui.add_enabled(view_start > 0, egui::Button::new("Previous part")).clicked() {
                nav_offset = Some(line.ceil_char_boundary(view_start.saturating_sub(PREVIEW_BYTES)));
            }
            if ui.add_enabled(view_end < line.len(), egui::Button::new("Next part")).clicked() {
                nav_offset = Some(view_end);
            }
            if !locked {
                if editing {
                    if ui.button("Done editing part").clicked() {
                        stop_edit = true;
                    }
                } else if ui.add_enabled(!refreshing, egui::Button::new("Edit this part")).clicked() {
                    start_edit = true;
                }
            }
            ui.colored_label(MUTED, format!("Bytes {}–{} of {}", view_start + 1, view_end, line.len()));
        });
        if let Some(next_offset) = nav_offset {
            tab.long_offset = next_offset;
            tab.long_edit = None;
            return (false, false);
        }
        if stop_edit {
            tab.long_edit = None;
            return (false, false);
        }
        if start_edit {
            let prefix_chars = line[..shown.start].chars().count();
            tab.page_generation += 1;
            tab.long_edit = Some(undo::LongLineEdit {
                line_start: range.start,
                abs_range: (range.start + shown.start)..(range.start + shown.end),
                prefix_chars,
                generation: tab.page_generation,
            });
            state.work.focus_source = true;
        }
        if !locked {
            if let Some(mut edit) = tab.long_edit.take() {
                let abs_range = edit.abs_range.clone();
                let before_slice = state.raw_text[abs_range.clone()].to_owned();
                let mut slice_buf = before_slice.clone();
                let edit_identity = (
                    "long-edit",
                    &state.work.session,
                    state.work.generation,
                    at,
                    tab.page,
                    edit.generation,
                    abs_range.start,
                );
                let editor_id = ui.make_persistent_id(edit_identity);
                state.work.source_id = Some(editor_id);
                let cursor_before = tab.cursor;
                let base_char = first_char + edit.prefix_chars;
                if let Some(oversized) = intercept_oversized_paste(
                    ui,
                    editor_id,
                    PasteGuard {
                        full: &state.raw_text,
                        revision: state.work.revision,
                        file_slot: at,
                        budget: tab.undo.budget(),
                        window_start: abs_range.start,
                        buffer: &slice_buf,
                        local_selection: tab.selection.start.saturating_sub(base_char)..tab.selection.end.saturating_sub(base_char),
                    },
                ) {
                    state.work.oversized = Some(oversized);
                    ui.ctx().request_repaint();
                }
                undo::bound_widget_undoer(
                    ui.ctx(),
                    editor_id,
                    slice_buf.len(),
                    tab.undo.remaining_budget(),
                    &mut tab.undoer_cap,
                );
                let (slice_changed, focused) = egui::ScrollArea::vertical()
                    .id_salt((edit_identity, "scroll"))
                    .max_height((height - 96.).max(40.))
                    .show(ui, |ui| {
                        let output = egui::TextEdit::multiline(&mut slice_buf)
                            .id(editor_id)
                            .frame(egui::Frame::NONE)
                            .code_editor()
                            .lock_focus(state.work.indent_tab)
                            .desired_width(ui.available_width())
                            .show(ui);
                        let label = format!(
                            "Plain editor for bytes {} to {} of line {}",
                            abs_range.start - range.start + 1,
                            abs_range.end - range.start,
                            first + 1
                        );
                        ui.ctx().accesskit_node_builder(output.response.id, |node| {
                            node.set_label(label);
                        });
                        if std::mem::take(&mut state.work.focus_source) {
                            output.response.request_focus();
                        }
                        if let Some(selection) = output.cursor_range {
                            let a = base_char + selection.primary.index.0;
                            let b = base_char + selection.secondary.index.0;
                            tab.cursor = a;
                            tab.selection = a.min(b)..a.max(b);
                        }
                        (output.response.changed(), output.response.has_focus())
                    })
                    .inner;
                if slice_changed && slice_buf != before_slice {
                    match undo::UndoPatch::try_window_diff(
                        abs_range.start,
                        &before_slice,
                        &slice_buf,
                        cursor_before,
                        tab.cursor,
                        tab.undo.budget(),
                    ) {
                        undo::EditDiff::Fits(patch) => {
                            if undo::apply_long_line_slice(&mut state.raw_text, &mut edit, &mut tab.page_window, &slice_buf).is_ok() {
                                tab.undo.record(patch);
                                let caret = document::byte(&slice_buf, tab.cursor.saturating_sub(base_char));
                                match outgrown_part(slice_buf.len(), abs_range.start - range.start, caret) {
                                    // The edit is in the file and the journal. The part is read-only again from here.
                                    Some(offset) => tab.long_offset = offset,
                                    None => tab.long_edit = Some(edit),
                                }
                                return (true, focused);
                            }
                        }
                        undo::EditDiff::Oversized { needed, budget } => {
                            let mut next_text = state.raw_text.clone();
                            next_text.replace_range(abs_range, &slice_buf);
                            state.work.oversized = Some(undo::OversizedEdit {
                                revision: state.work.revision,
                                file_slot: at,
                                label: "Giant-line edit".into(),
                                next_text,
                                other_next: None,
                                needed_bytes: needed,
                                budget_bytes: budget,
                                checkpointing: None,
                                error: None,
                            });
                            ui.ctx().request_repaint();
                            tab.long_edit = Some(edit);
                            return (false, focused);
                        }
                        undo::EditDiff::Unchanged => {}
                    }
                }
                tab.long_edit = Some(edit);
                return (false, focused);
            }
        }
        let line = &state.raw_text[range];
        egui::ScrollArea::vertical()
            .id_salt((identity, shown.start))
            .max_height((height - 90.).max(40.))
            .show(ui, |ui| {
                ui.add(
                    egui::Label::new(egui::RichText::new(&line[shown]).monospace())
                        .wrap()
                        .selectable(true),
                );
            });
        return (false, false);
    }
    let mut window = if doc.large {
        Some(state.raw_text[range.clone()].to_owned())
    } else {
        None
    };
    let editor_id = ui.make_persistent_id(identity);
    state.work.source_id = Some(editor_id);
    let cursor_before = tab.cursor;
    if !locked {
        let preview_buf = window.as_deref().unwrap_or(&state.raw_text);
        if let Some(oversized) = intercept_oversized_paste(
            ui,
            editor_id,
            PasteGuard {
                full: &state.raw_text,
                revision: state.work.revision,
                file_slot: at,
                budget: tab.undo.budget(),
                window_start: range.start,
                buffer: preview_buf,
                local_selection: tab.selection.start.saturating_sub(first_char)..tab.selection.end.saturating_sub(first_char),
            },
        ) {
            state.work.oversized = Some(oversized);
            ui.ctx().request_repaint();
        }
        undo::bound_widget_undoer(
            ui.ctx(),
            editor_id,
            preview_buf.len(),
            tab.undo.remaining_budget(),
            &mut tab.undoer_cap,
        );
    }
    let before_small = (!locked && !doc.large && ui.input(|i| !i.events.is_empty())).then(|| state.raw_text.clone());
    let buffer = window.as_mut().unwrap_or(&mut state.raw_text);
    let wrap = !state.work.no_wrap;
    let width = ui.available_width();
    let gutter = if state.work.plain { 0. } else { 54. };
    let editor_width = (width - gutter - 18.).max(60.);
    let scroll = if wrap {
        egui::ScrollArea::vertical()
    } else {
        egui::ScrollArea::both()
    };
    let (changed, focused) = scroll
        .id_salt(identity)
        .max_height(height)
        .auto_shrink(false)
        .show(ui, |ui| {
            let origin = ui.cursor().min;
            let mut highlight = highlight;
            let mut readonly = buffer.as_str();
            let mut editor = if locked {
                egui::TextEdit::multiline(&mut readonly)
            } else {
                egui::TextEdit::multiline(buffer)
            };
            if !state.work.plain {
                editor = editor.layouter(&mut highlight);
            }
            let mut output = ui
                .horizontal_top(|ui| {
                    ui.add_space(gutter);
                    editor
                        .id(editor_id)
                        .frame(egui::Frame::NONE)
                        .hint_text("Paste INI settings or start a section.")
                        .code_editor()
                        .lock_focus(state.work.indent_tab)
                        .desired_width(if wrap { editor_width } else { f32::INFINITY })
                        .desired_rows(((height - 16.) / ui.text_style_height(&egui::TextStyle::Monospace)).max(3.) as usize)
                        .show(ui)
                })
                .inner;
            if std::mem::take(&mut state.work.focus_source) {
                output.response.request_focus();
            }
            if let Some((a, b)) = found {
                tab.selection = a.min(b)..a.max(b);
                let range = CCursorRange::two(
                    CCursor::new(a.saturating_sub(first_char)),
                    CCursor::new(b.saturating_sub(first_char)),
                );
                output.state.cursor.set_char_range(Some(range));
                output.state.clone().store(ui.ctx(), output.response.id);
                let target = output
                    .galley
                    .pos_from_cursor(CCursor::new(a.saturating_sub(first_char)))
                    .translate(output.galley_pos.to_vec2());
                ui.scroll_to_rect(target, Some(egui::Align::Center));
            } else if let Some(selection) = output.cursor_range {
                let a = first_char + selection.primary.index.0;
                let b = first_char + selection.secondary.index.0;
                tab.cursor = a;
                tab.selection = a.min(b)..a.max(b);
            }
            if !state.work.plain && !refreshing && !output.response.changed() {
                let visible = ui.clip_rect();
                let font = egui::TextStyle::Monospace.resolve(ui.style());
                let active = doc.line_at(tab.cursor);
                let last = doc.lines.partition_point(|l| l.bytes.start < end);
                let shown = &doc.lines[first..last];
                // Avoid a linear walk through thousands of wrapped lines on each repaint.
                let offset = shown
                    .partition_point(|l| {
                        output.galley.pos_from_cursor(CCursor::new(l.character - first_char)).bottom() + output.galley_pos.y < visible.top()
                    })
                    .saturating_sub(1);
                let (guide_base, guide_step, guide_indents, active_guide, space_width) = if !state.work.hide_indent_guides {
                    let base = (first + offset).saturating_sub(16).max(first);
                    let limit = (first + offset + 160).min(last);
                    let mut slices = Vec::with_capacity(limit.saturating_sub(base));
                    let mut indents = Vec::with_capacity(limit.saturating_sub(base));
                    for l in &doc.lines[base..limit] {
                        let raw = output
                            .galley
                            .text()
                            .get((l.bytes.start - start)..(l.bytes.end - start))
                            .unwrap_or_default();
                        slices.push(raw);
                        indents.push(guides::measure_indent(raw, guides::TAB_WIDTH));
                    }
                    let step = guides::detect_indent_step(slices);
                    let active_col = active
                        .checked_sub(base)
                        .and_then(|rel| guides::active_guide_column(&indents, rel, step));
                    let space = ui.painter().layout_no_wrap(" ".into(), font.clone(), TEXT).size().x.max(4.0);
                    (base, step, indents, active_col, space)
                } else {
                    (first, 0, Vec::new(), None, 0.0)
                };
                for (i, l) in doc.lines.iter().enumerate().take(last).skip(first + offset) {
                    let p = output
                        .galley
                        .pos_from_cursor(CCursor::new(l.character - first_char))
                        .translate(output.galley_pos.to_vec2());
                    if p.bottom() < visible.top() {
                        continue;
                    }
                    if p.top() > visible.bottom() {
                        break;
                    }
                    let local = l.character - first_char;
                    let cell = |column: usize| {
                        output
                            .galley
                            .pos_from_cursor(CCursor::new(local + column))
                            .translate(output.galley_pos.to_vec2())
                    };
                    let raw = output
                        .galley
                        .text()
                        .get((l.bytes.start - start)..(l.bytes.end - start))
                        .unwrap_or_default();
                    if !state.work.hide_indent_guides && guide_step > 0 {
                        if let Some(rel) = i.checked_sub(guide_base) {
                            let cols = guides::effective_indent(&guide_indents, rel);
                            for col in guides::guide_columns(cols, guide_step) {
                                let x = p.left() + col as f32 * space_width + 0.5;
                                if x < output.response.rect.right() {
                                    let stroke = if active_guide == Some(col) && (i == active || cols >= col + guide_step) {
                                        egui::Stroke::new(1., ACCENT.gamma_multiply(0.35))
                                    } else {
                                        egui::Stroke::new(1., LINE.gamma_multiply(0.75))
                                    };
                                    ui.painter().vline(x, p.y_range(), stroke);
                                }
                            }
                        }
                    }
                    if i == active {
                        ui.painter().hline(
                            output.response.rect.x_range(),
                            p.bottom(),
                            egui::Stroke::new(1., ACCENT.gamma_multiply(0.42)),
                        );
                        if let Some((a, b)) = document::matching_pair(raw, tab.cursor.saturating_sub(l.character)) {
                            for col in [a, b] {
                                let start = cell(col);
                                let width = (cell(col + 1).left() - start.left()).max(5.);
                                ui.painter().rect_filled(
                                    egui::Rect::from_min_size(start.min, egui::vec2(width, start.height())),
                                    1.,
                                    ACCENT.gamma_multiply(0.25),
                                );
                            }
                        }
                    }
                    if state.work.whitespace {
                        for (col, c) in raw.chars().take(512).enumerate().filter(|(_, c)| matches!(c, ' ' | '\t')) {
                            let r = cell(col);
                            let width = (cell(col + 1).left() - r.left()).max(5.);
                            if c == ' ' {
                                ui.painter()
                                    .circle_filled(egui::pos2(r.left() + width * 0.5, r.center().y), 1., MUTED);
                            } else {
                                ui.painter()
                                    .hline(r.left() + 1.0..=r.left() + width - 1., r.center().y, egui::Stroke::new(1., MUTED));
                            }
                        }
                    }
                    let color = if active == i {
                        ACCENT
                    } else if l.issue.is_some() {
                        WARN
                    } else if l.changed {
                        GOOD
                    } else {
                        MUTED
                    };
                    let mark = if l.issue.is_some() {
                        "!"
                    } else if l.changed {
                        "+"
                    } else {
                        ""
                    };
                    ui.painter().text(
                        egui::pos2(origin.x + gutter - 4., p.center().y),
                        egui::Align2::RIGHT_CENTER,
                        format!("{mark}{}", i + 1),
                        font.clone(),
                        color,
                    );
                }
            }
            (!locked && output.response.changed(), output.response.has_focus())
        })
        .inner;
    if changed {
        if let Some(window) = window {
            if let undo::EditDiff::Fits(patch) = undo::UndoPatch::try_window_diff(
                range.start,
                &state.raw_text[range.clone()],
                &window,
                cursor_before,
                tab.cursor,
                tab.undo.budget(),
            ) {
                tab.undo.record(patch);
            }
            tab.page_window = Some((tab.page, range.start..range.start + window.len()));
            state.raw_text.replace_range(range, &window);
        } else if let Some(before) = before_small {
            if let undo::EditDiff::Fits(patch) =
                undo::UndoPatch::try_diff(&before, &state.raw_text, cursor_before, tab.cursor, tab.undo.budget())
            {
                tab.undo.record(patch);
            }
        }
    }
    (changed, focused)
}
#[cfg(test)]
mod tests {
    use super::*;
    fn large_ini() -> String {
        let mut text = String::with_capacity(1 << 20);
        for i in 0..10_000 {
            let end = ((i + 1) * (1 << 20)) / 10_000;
            let prefix = if i == 0 {
                "[ServerSettings]".to_owned()
            } else {
                format!("ModRate{i}={i}")
            };
            text.push_str(&prefix);
            text.extend(std::iter::repeat_n(' ', end - 1 - text.len()));
            text.push('\n');
        }
        assert_eq!(text.len(), 1 << 20);
        text
    }

    #[test]
    fn oversized_line_preview_keeps_unicode_boundaries_and_never_writes_a_partial_page() {
        let ctx = egui::Context::default();
        crate::ui::theme::apply(&ctx);
        let base = format!("Key={}tail\r\n", "龍🦕".repeat(80_000));
        let mut byte = 0;
        while byte < base.len() {
            let part = preview_range(&base, byte);
            assert_eq!(part.start, byte);
            assert!(part.end > byte && part.len() <= PREVIEW_BYTES);
            byte = part.end;
        }
        let doc = Document::build(FILES[0], &base, &base, &[]);
        let cursor = base.chars().count() - 6;
        let mut state = SettingsState {
            raw_text: base.clone(),
            found: Some((cursor, cursor + 4)),
            ..Default::default()
        };
        let frame = crate::ui::tests::draw_headless(&ctx, egui::vec2(900., 650.), vec![egui::Event::Paste("oops".into())], &mut |ui| {
            assert!(!source(ui, &mut state, &doc, false, 580.).0);
        });
        assert!(frame.text.contains("tail"));
        assert_eq!(state.raw_text, base);
    }

    #[test]
    fn ime_composition_commits_once_in_a_paged_draft() {
        let ctx = egui::Context::default();
        crate::ui::theme::apply(&ctx);
        let base = large_ini();
        let doc = Document::build(FILES[0], &base, &base, &[]);
        let mut state = SettingsState {
            raw_text: base.clone(),
            ..Default::default()
        };
        state.work.focus_source = true;
        state.work.tab[0].page = PAGE;
        for events in [
            vec![],
            vec![egui::Event::Ime(egui::ImeEvent::Preedit {
                text: "りゅう".into(),
                active_range_chars: None,
            })],
            vec![egui::Event::Ime(egui::ImeEvent::Commit("龍".into()))],
        ] {
            crate::ui::tests::draw_headless(&ctx, egui::vec2(900., 650.), events, &mut |ui| {
                source(ui, &mut state, &doc, false, 580.);
            });
        }
        assert_eq!(state.raw_text.matches('龍').count(), 1);
        assert!(state.raw_text.find('龍').unwrap() >= doc.lines[PAGE].bytes.start);
        assert_eq!(state.raw_text.replace('龍', ""), base);
    }

    #[test]
    fn reindexed_pages_do_not_repeat_or_skip_lines_after_a_multiline_paste() {
        let ctx = egui::Context::default();
        crate::ui::theme::apply(&ctx);
        let base = large_ini();
        let edited = base.replacen("ModRate3=3", "ModRate3=3\nModRate_extra=π\nMore=2", 1);
        let doc = Document::build(FILES[0], &edited, &base, &[]);
        assert!(doc.large);
        let mut state = SettingsState {
            raw_text: edited,
            ..Default::default()
        };
        state.work.tab[0].page_window = Some((0, 0..doc.lines[PAGE + 2].bytes.start));
        let original_generation = state.work.tab[0].page_generation;
        for page in [0, PAGE + 2] {
            state.work.tab[0].page = page;
            crate::ui::tests::draw_headless(&ctx, egui::vec2(900., 650.), vec![], &mut |ui| {
                assert!(!source(ui, &mut state, &doc, false, 580.).0);
            });
            if page == 0 {
                assert_eq!(state.work.tab[0].page_generation, original_generation);
            }
            let end = if page == 0 { PAGE + 2 } else { page + PAGE };
            assert_eq!(
                state.work.tab[0].page_window,
                Some((page, doc.lines[page].bytes.start..doc.lines[end].bytes.start))
            );
        }
    }

    #[test]
    fn a_background_result_cannot_replace_a_newer_revision() {
        let ctx = egui::Context::default();
        let mut s = SettingsState {
            raw_text: large_ini(),
            ..Default::default()
        };
        s.poll_index(&ctx, FILES[0], false, Vec::new);
        assert!(s.work.indexer.pending.is_some());
        s.change_manual(FILES[0], "[Mod]\nTest=5".to_owned());
        let deadline = Instant::now() + Duration::from_secs(60);
        while s.work.document.is_none() {
            s.poll_index(&ctx, FILES[0], false, Vec::new);
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(2));
        }
        assert_eq!(s.work.document.as_ref().unwrap().lines.len(), 2);
    }

    #[test]
    #[ignore = "large INI benchmark, run in release mode with --ignored --nocapture"]
    fn large_ini_release_probe() {
        let ctx = egui::Context::default();
        crate::ui::theme::apply(&ctx);
        for mib in [16, 64] {
            let mut row = String::from("Rate=hit");
            row.extend(std::iter::repeat_n(' ', 1023 - row.len()));
            row.push('\n');
            let text = row.repeat(mib * 1024);
            let mut state = SettingsState {
                raw_text: text,
                ..Default::default()
            };
            let start = Instant::now();
            let doc = Document::build(FILES[0], &state.raw_text, &state.raw_text, &[]);
            let indexed = start.elapsed();
            assert_eq!(doc.lines.len(), mib * 1024);
            crate::ui::tests::draw_headless(&ctx, egui::vec2(900., 650.), vec![], &mut |ui| {
                assert!(!source(ui, &mut state, &doc, false, 580.).0);
            });
            let rendered = start.elapsed();
            let hits = replacements(&state.raw_text, "hit", false, false, 0, 0..state.raw_text.len());
            assert_eq!(hits.len(), MATCH_LIMIT + 1);
            assert_eq!(state.raw_text.len(), mib << 20);
            println!(
                "{mib} MiB, index {indexed:?}, through first frame {rendered:?}, dense search {:?}",
                start.elapsed() - rendered
            );
        }
    }

    #[test]
    #[ignore = "Headless timing probe. Run with --ignored --nocapture in release mode."]
    fn ini_one_mib_ten_thousand_lines() {
        use crate::ui::tests::{draw_headless, test_app};
        let ctx = egui::Context::default();
        crate::ui::theme::apply(&ctx);
        let mut app = test_app(&ctx);
        let server = app.engine.server(0).unwrap();
        let file = FILES[0];
        let base = large_ini();
        let text = base.replacen("ModRate1=1", "ModRate1=2", 1);
        let mut indexing = Vec::new();
        for _ in 0..10 {
            let start = Instant::now();
            let doc = Document::build(file, &text, &base, &[]);
            indexing.push(start.elapsed());
            assert_eq!(doc.lines.len(), 10_000);
            assert_eq!(doc.hunks.len(), 1);
            app.settings.work.document = Some(doc);
        }
        app.settings.text.insert(file, base);
        app.settings.raw_text = text;
        app.settings.work.focus_source = true;
        let mut times = Vec::with_capacity(1000);
        let mut changes = 0;
        let size = egui::vec2(1144., 760.);
        for n in 0..=1000 {
            let event = if n == 0 {
                vec![]
            } else if n % 5 == 0 {
                vec![egui::Event::Text("x".into())]
            } else {
                vec![
                    egui::Event::PointerMoved(egui::pos2(630., 390.)),
                    egui::Event::MouseWheel {
                        unit: egui::MouseWheelUnit::Point,
                        phase: egui::TouchPhase::Move,
                        source: egui::MouseWheelSource::Wheel,
                        delta: egui::vec2(0., if n % 100 < 50 { 35. } else { -35. }),
                        modifiers: egui::Modifiers::NONE,
                    },
                ]
            };
            let start = Instant::now();
            let mut edited = false;
            draw_headless(&ctx, size, event, &mut |ui| {
                edited |= app.raw_editor(ui, 0, file, false, Some(&server));
            });
            changes += usize::from(edited);
            if n > 0 {
                times.push(start.elapsed());
            }
        }
        times.sort_unstable();
        indexing.sort_unstable();
        println!("1 MiB 10k lines, 1k headless AccessKit frames including {changes} edits: p50 {:?}, p95 {:?}, max {:?}. 10 indexes p50 {:?}, max {:?}.",times[499],times[949],times[999],indexing[4],indexing[9]);
        assert_eq!(changes, 200);
    }

    #[test]
    fn drafts_and_conflicts_follow_their_file() {
        let mut s = SettingsState::default();
        s.text.insert(FILES[0], "[A]\n".into());
        s.text.insert(FILES[1], "[B]\n".into());
        s.change_manual(FILES[0], "[A]\na=1".into());
        s.raw_outside = true;
        s.select_file(1);
        assert!(s.drafts_unsaved() && !s.raw_dirty && !s.raw_outside);
        s.change_manual(FILES[1], "[B]\nb=2".into());
        s.select_file(0);
        assert!(s.raw_outside && s.raw_text.ends_with("a=1"));
        s.discard_current();
        s.select_file(1);
        assert!(s.raw_dirty && !s.raw_outside && s.raw_text.ends_with("b=2"));
        s.discard_drafts();
        assert!(!s.drafts_unsaved());
    }
    #[test]
    fn scoped_replacements_skip_earlier_and_sensitive_hits_before_limiting() {
        let mut text = "Key=hit\n".repeat(MATCH_LIMIT + 1);
        let start = text.len();
        text.push_str("ServerAdminPassword=hit\n;ServerPassword=hit\nURL=https://example.org/?token=hit\nRate=hit\n");
        let hits = replacements(&text, "hit", true, true, 0, start..text.len());
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].line, MATCH_LIMIT + 5);
        assert!(apply_replacements(&text, &hits, 0, "ok").unwrap().ends_with("token=hit\nRate=ok\n"));
        assert!(replacements("xhit", "hit", true, true, 0, 1..4).is_empty());
    }

    #[test]
    fn pages_fit_the_byte_budget_and_keep_whole_rows() {
        let text = format!("Key={}\n", "x".repeat(8192)).repeat(PAGE);
        let doc = Document::build(FILES[0], &text, &text, &[]);
        let end = page_end(&doc, 0);
        let next = doc.lines.partition_point(|l| l.bytes.start < end);
        assert!(end <= PAGE_BYTES && next > 0 && next < PAGE);
        assert_eq!(doc.lines[next].bytes.start, end);
        assert_eq!(previous_page(&doc, next), 0);
        assert!(page_end(&doc, next) > end);
    }

    #[test]
    fn stale_diff_ranges_do_not_panic_when_the_base_shrinks() {
        let ctx = egui::Context::default();
        crate::ui::theme::apply(&ctx);
        let mut state = SettingsState {
            raw_text: "A=2".into(),
            ..Default::default()
        };
        state.work.drawer = Drawer::Changes;
        let doc = Document::build(FILES[0], &state.raw_text, "A=100", &[]);
        crate::ui::tests::draw_headless(&ctx, egui::vec2(600., 400.), vec![], &mut |ui| {
            assert!(state.drawer(ui, &doc, false, None, &mut false).is_none());
        });
    }

    #[test]
    fn replacement_preserves_unicode_unticked_matches_and_mixed_endings() {
        let t = "Δ=1\r\nΔ=2\nΔ=3";
        let mut hits = replacements(t, "Δ", true, true, 0, 0..t.len());
        assert_eq!(hits.len(), 3);
        assert_eq!(hits[1].line, 2);
        hits[1].checked = false;
        assert_eq!(apply_replacements(t, &hits, 0, "A").unwrap(), "A=1\r\nΔ=2\nA=3");
        assert!(replacements(t, "", true, true, 0, 0..t.len()).is_empty());
        assert_eq!(replacements(t, "Δ", true, true, 0, 6..10).len(), 1);
        // Include the untouched tail in the limit before applying either draft.
        let mut both = replacements("a", "a", true, true, 0, 0..1);
        both.extend(replacements("a", "a", true, true, 1, 0..1));
        assert!(replacements_fit(1, &both, 0, "bb"));
        assert!(!replacements_fit(MAX_REPLACED_BYTES, &both, 1, "bb"));
        both[1].checked = false;
        assert!(replacements_fit(MAX_REPLACED_BYTES, &both, 1, "bb"));
    }
    #[test]
    fn inspector_explains_known_settings_without_echoing_secrets_or_guessing_custom_keys() {
        use crate::ui::tests::draw_headless;
        let ctx = egui::Context::default();
        crate::ui::theme::apply(&ctx);
        let mut state = SettingsState {
            raw_file: slot("GameUserSettings.ini"),
            raw_text: "[ServerSettings]\nHarvestAmountMultiplier=12.5\nServerAdminPassword=private-test-credential\n[Custom]\nHarvestAmountMultiplier=12.5".into(),
            ..Default::default()
        };
        state.work.drawer = Drawer::Inspect;
        let doc = Document::build("GameUserSettings.ini", &state.raw_text, &state.raw_text, &[]);
        let rate = doc.lines[1].setting.unwrap();
        for width in [280., 610.] {
            for line in [1, 2, 4] {
                state.work.tab[state.raw_file].cursor = doc.lines[line].character;
                let frame = draw_headless(&ctx, egui::vec2(width, 640.), vec![], &mut |ui| {
                    assert!(state.drawer(ui, &doc, true, None, &mut false).is_none());
                });
                assert!(!frame.text.contains("private-test-credential"));
                assert_eq!(frame.text.contains(rate.help.description), line == 1, "{}", frame.text);
                assert_eq!(frame.text.contains(rate.input_label()), line == 1);
                assert_eq!(frame.text.contains(rate.default_label()), line == 1);
            }
        }
    }

    #[test]
    fn inspector_repairs_unknown_switch_and_trims_numeric_edits_without_touching_comments() {
        use crate::ui::tests::click_named;
        let ctx = egui::Context::default();
        crate::ui::theme::apply(&ctx);
        let mut state = SettingsState {
            raw_file: slot("GameUserSettings.ini"),
            raw_text: "[ServerSettings]\nEnablePvPGamma=On ; keep\nHarvestAmountMultiplier=2  # keep".into(),
            ..Default::default()
        };
        state.work.drawer = Drawer::Inspect;
        let doc = Document::build("GameUserSettings.ini", &state.raw_text, &state.raw_text, &[]);
        let size = egui::vec2(580., 470.);
        state.work.tab[state.raw_file].cursor = doc.lines[1].character;
        click_named(&ctx, size, "Set False", &mut |ui| {
            assert!(state.drawer(ui, &doc, false, None, &mut false).is_none());
        });
        for (line, before, after) in [(1, "=On ;", "=False ;"), (2, "=2  #", "=3.5  #")] {
            state.work.tab[state.raw_file].cursor = doc.lines[line].character;
            if line == 2 {
                state.work.inspect = Some((line, " 3.5 ".into()));
            }
            let mut edited = None;
            click_named(&ctx, size, "Apply to draft", &mut |ui| {
                if let Some(next) = state.drawer(ui, &doc, false, None, &mut false) {
                    edited = Some(next);
                }
            });
            assert_eq!(edited.unwrap(), state.raw_text.replace(before, after));
        }
    }

    #[test]
    fn dragontopia_raw_insert_needs_a_valid_explicit_limit() {
        use crate::ui::tests::{click_named, draw_headless};
        let ctx = egui::Context::default();
        crate::ui::theme::apply(&ctx);
        let size = egui::vec2(510., 600.);
        let mut s = SettingsState::default();
        let limit = catalog::all()
            .iter()
            .find(|s| s.key == "MaxActiveDTTrenchDragonNestOutposts")
            .unwrap();
        let doc = Document::build(limit.file, "", "", &[]);
        s.locate_setting(limit, &[]);
        let mut edited = None;
        click_named(&ctx, size, limit.key, &mut |ui| {
            assert!(s.drawer(ui, &doc, false, None, &mut false).is_none());
        });
        for invalid in ["", "-2", "1.5", "2147483648"] {
            s.work.insert_limit.as_mut().unwrap().1 = invalid.into();
            let frame = draw_headless(&ctx, size, vec![], &mut |ui| {
                assert!(s.drawer(ui, &doc, false, None, &mut false).is_none());
            });
            assert!(frame.named("Add to draft").unwrap().2);
            if !invalid.is_empty() {
                assert!(frame.text.contains(limit.input_error()));
            }
        }
        click_named(&ctx, size, "Cancel", &mut |ui| {
            assert!(s.drawer(ui, &doc, false, None, &mut false).is_none());
        });
        assert!(s.work.insert_limit.is_none());
        click_named(&ctx, size, limit.key, &mut |ui| {
            assert!(s.drawer(ui, &doc, false, None, &mut false).is_none());
        });
        assert!(s.work.insert_limit.as_ref().unwrap().1.is_empty());
        s.work.insert_limit.as_mut().unwrap().1 = "4".into();
        click_named(&ctx, size, "Add to draft", &mut |ui| {
            if let Some(next) = s.drawer(ui, &doc, false, None, &mut false) {
                edited = Some(next);
            }
        });
        assert_eq!(ini::get(&edited.unwrap(), limit.section, limit.key).as_deref(), Some("4"));
    }

    #[test]
    fn catalogue_jump_selects_only_the_target_token_and_preserves_other_drafts() {
        let mut s = SettingsState::default();
        let setting = catalog::all().iter().find(|s| s.key == "HarvestAmountMultiplier").unwrap();
        s.text.insert(
            setting.file,
            "[ServerSettings]\r\n; Δ\nHarvestAmountMultiplier = 2.2  ; test".into(),
        );
        s.raw_file = 1 - slot(setting.file);
        s.change_manual(FILES[s.raw_file], "[Mod]\nCustom=1".into());
        s.locate_setting(setting, &[]);
        assert!(s.work.drawer == Drawer::Inspect);
        assert!(s.work.other.as_ref().unwrap().text.ends_with("Custom=1"));
        let (start, end) = s.found.unwrap();
        assert_eq!(s.raw_text.chars().skip(start).take(end - start).collect::<String>(), "2.2");
        let absent = catalog::all().iter().find(|s| s.key == "XPMultiplier").unwrap();
        s.locate_setting(absent, &[]);
        assert!(s.work.drawer == Drawer::Insert);
        assert!(!s.raw_dirty);
    }

    #[test]
    fn excerpts_hide_both_commented_and_nested_credentials() {
        for line in [
            "ServerAdminPassword=abc",
            ";ServerPassword=abc",
            "URL=https://example.org/?token=abc",
        ] {
            assert!(!excerpt(line).contains("abc"));
        }
    }

    #[test]
    fn paged_search_scans_beyond_match_limit_and_navigates_both_directions() {
        use crate::ui::tests::{click_named, draw_headless};
        let extra = 25;
        let mut text = String::from("Δ=skip\n");
        for i in 0..(MATCH_LIMIT + extra) {
            text.push_str(&format!("Key{i}=Hit\n"));
        }
        let (mut paged, page1) = search::PagedSearch::start(1, &text, "hit", false, true, MATCH_LIMIT);
        assert_eq!(page1.len(), MATCH_LIMIT);
        assert!(paged.is_paged());
        assert!(!paged.has_prev());
        assert!(paged.has_next());

        let page2 = paged.next_page(&text).unwrap();
        assert_eq!(page2.len(), extra);
        assert!(paged.has_prev());
        assert!(!paged.has_next());
        let first_on_page2 = page2[0];
        assert_eq!(text.chars().skip(first_on_page2).take(3).collect::<String>(), "Hit");
        assert!(first_on_page2 > *page1.last().unwrap());

        let back = paged.prev_page(&text).unwrap();
        assert_eq!(back, page1);
        assert!(!paged.has_prev());
        assert!(paged.has_next());

        let ctx = egui::Context::default();
        crate::ui::theme::apply(&ctx);
        let mut state = SettingsState {
            raw_text: text,
            find: "hit".into(),
            whole_word: true,
            ..Default::default()
        };
        state.find_match(false);
        assert_eq!(state.matches.as_ref().unwrap().len(), MATCH_LIMIT + 1);
        let size = egui::vec2(760., 120.);
        let frame = draw_headless(&ctx, size, vec![], &mut |ui| {
            state.paged_search_bar(ui);
        });
        assert!(frame.text.contains("Paged search"));
        assert_eq!(state.matches.as_ref().unwrap().len(), MATCH_LIMIT);

        click_named(&ctx, size, "Next match page", &mut |ui| {
            state.paged_search_bar(ui);
        });
        assert_eq!(state.matches.as_ref().unwrap().len(), extra);
        assert_eq!(state.found.unwrap().0, first_on_page2);

        click_named(&ctx, size, "Previous match page", &mut |ui| {
            state.paged_search_bar(ui);
        });
        assert_eq!(state.matches.as_ref().unwrap().len(), MATCH_LIMIT);
        assert_eq!(state.found.unwrap().0, page1[0]);
    }

    #[test]
    fn paged_replacement_handles_matches_beyond_cap_and_skips_secrets() {
        let mut primary = String::new();
        for i in 0..(MATCH_LIMIT + 12) {
            if i == 10 {
                primary.push_str("ServerAdminPassword=hit\n");
            }
            if i == MATCH_LIMIT + 2 {
                primary.push_str("URL=https://example.org/?token=hit\n");
            }
            primary.push_str(&format!("Rate{i}=hit\n"));
        }
        let secondary = ";ServerPassword=hit\nOther=hit\n";
        let targets = [
            search::ReplaceTarget {
                at: 0,
                text: &primary,
                scope: 0..primary.len(),
            },
            search::ReplaceTarget {
                at: 1,
                text: secondary,
                scope: 0..secondary.len(),
            },
        ];

        let p1 = search::scan_replacement_page(&targets, "hit", true, true, search::ReplaceCursor::default(), MATCH_LIMIT);
        assert_eq!(p1.hits.len(), MATCH_LIMIT);
        assert!(p1.next.is_some());
        let p2 = search::scan_replacement_page(&targets, "hit", true, true, p1.next.unwrap(), MATCH_LIMIT);
        assert_eq!(p2.hits.len(), 13);
        assert!(p2.next.is_none());
        assert_eq!(p2.hits.last().unwrap().at, 1);
        assert_eq!(p2.hits.last().unwrap().line, 2);

        let all = search::replace_all_scoped(&targets, "hit", "ok", true, true, MAX_REPLACED_BYTES).unwrap();
        assert_eq!(all.count, MATCH_LIMIT + 13);
        let updated_primary = all.primary.unwrap();
        let updated_secondary = all.secondary.unwrap();
        assert!(updated_primary.contains("ServerAdminPassword=hit\n"));
        assert!(updated_primary.contains("URL=https://example.org/?token=hit\n"));
        assert!(updated_primary.contains(&format!("Rate{}=ok\n", MATCH_LIMIT + 11)));
        assert_eq!(updated_secondary, ";ServerPassword=hit\nOther=ok\n");

        assert!(search::replace_all_scoped(&targets, "hit", "ok", true, true, 16).is_err());
    }

    #[test]
    fn indentation_guides_handle_spaces_tabs_blank_bridging_and_active_level() {
        let rows = ["[ServerSettings]\n", "  A=1\n", "    B=2\n", "\n", "    C=3\n", "\tD=4\n", "E=5\n"];
        assert_eq!(guides::detect_indent_step(rows), 2);
        assert_eq!(guides::detect_indent_step(["[A]\n", "    Key=1\n"]), 4);

        let indents: Vec<_> = rows.iter().map(|r| guides::measure_indent(r, guides::TAB_WIDTH)).collect();
        assert_eq!(indents[1], guides::LineIndent { columns: 2, blank: false });
        assert_eq!(indents[2], guides::LineIndent { columns: 4, blank: false });
        assert!(indents[3].blank);
        assert_eq!(indents[5], guides::LineIndent { columns: 4, blank: false });

        assert_eq!(guides::effective_indent(&indents, 3), 4);
        let stops: Vec<_> = guides::guide_columns(4, 2).collect();
        assert_eq!(stops, vec![0, 2]);
        assert_eq!(guides::active_guide_column(&indents, 2, 2), Some(2));
        assert_eq!(guides::active_guide_column(&indents, 0, 2), None);

        let ctx = egui::Context::default();
        crate::ui::theme::apply(&ctx);
        let text = rows.concat();
        let doc = Document::build(FILES[0], &text, &text, &[]);
        let mut state = SettingsState {
            raw_text: text,
            ..Default::default()
        };
        crate::ui::tests::draw_headless(&ctx, egui::vec2(700., 400.), vec![], &mut |ui| {
            assert!(!source(ui, &mut state, &doc, false, 320.).0);
        });
    }

    #[test]
    fn bounded_diff_navigation_pages_past_128_hunks_and_reveals_folded_sections() {
        use crate::ui::tests::{click_named, draw_headless};
        let mut base = String::from("[Sec]\n");
        let mut draft = String::from("[Sec]\n");
        for i in 0..150 {
            base.push_str(&format!("Same{i}=0\nDiff{i}=old\n"));
            draft.push_str(&format!("Same{i}=0\nDiff{i}=new\n"));
        }
        let doc = Document::build(FILES[0], &draft, &base, &[]);
        assert_eq!(doc.hunks.len(), 150);
        assert_eq!(guides::hunk_page_count(150, guides::HUNK_PAGE_SIZE), 3);
        assert_eq!(guides::hunk_page_range(150, 2, guides::HUNK_PAGE_SIZE), 128..150);
        assert_eq!(guides::next_hunk(&doc.hunks, 0), Some(0));
        assert_eq!(guides::prev_hunk(&doc.hunks, 0), Some(149));
        assert_eq!(guides::clamp_goto_line("999999", doc.lines.len()), Some(doc.lines.len() - 1));
        assert_eq!(guides::clamp_goto_line("0", doc.lines.len()), None);

        let ctx = egui::Context::default();
        crate::ui::theme::apply(&ctx);
        let mut state = SettingsState {
            raw_text: draft,
            ..Default::default()
        };
        state.text.insert(FILES[0], base);
        state.work.drawer = Drawer::Changes;
        state.work.tab[0].folded.insert(0);
        let size = egui::vec2(420., 520.);
        let frame = draw_headless(&ctx, size, vec![], &mut |ui| {
            assert!(state.drawer(ui, &doc, false, None, &mut false).is_none());
        });
        assert!(frame.text.contains("Changes 1–64 of 150"));

        click_named(&ctx, size, "Next page", &mut |ui| {
            assert!(state.drawer(ui, &doc, false, None, &mut false).is_none());
        });
        assert_eq!(state.work.tab[0].hunk_page, 1);

        click_named(&ctx, size, "Previous change", &mut |ui| {
            assert!(state.drawer(ui, &doc, false, None, &mut false).is_none());
        });
        assert_eq!(state.work.tab[0].hunk_page, 2);
        assert!(!state.work.tab[0].folded.contains(&0));
        assert_eq!(state.found.unwrap().0, doc.lines[doc.hunks[149].line].character);
    }

    #[test]
    fn document_undo_enforces_byte_budget_evicts_oldest_and_guards_oversized_edits() {
        use crate::ui::tests::{click_named, draw_headless};
        let mut journal = undo::DocumentUndo::with_budget(32);
        let mut text = String::from("Key=α\n");
        let p1 = match undo::UndoPatch::try_diff(&text, "Key=β\n", 4, 5, journal.budget()) {
            undo::EditDiff::Fits(p) => p,
            _ => panic!("small edit must fit"),
        };
        text = "Key=β\n".into();
        assert!(journal.record(p1));
        assert!(journal.total_bytes() <= 32);

        let big = "x".repeat(40);
        assert!(matches!(
            undo::UndoPatch::try_diff(&text, &big, 0, 0, journal.budget()),
            undo::EditDiff::Oversized { .. }
        ));
        assert_eq!(journal.undo(&mut text), Some(4));
        assert_eq!(text, "Key=α\n");
        assert_eq!(journal.redo(&mut text), Some(5));
        assert_eq!(text, "Key=β\n");

        // Evict oldest entries rather than exceeding the byte budget.
        for n in 0..20 {
            let next = format!("Key={n:04}\n");
            if let undo::EditDiff::Fits(patch) = undo::UndoPatch::try_diff(&text, &next, 0, 0, journal.budget()) {
                assert!(journal.record(patch));
                text = next;
                assert!(journal.total_bytes() <= journal.budget());
            }
        }
        assert!(undo::widget_max_undos(PAGE_BYTES, undo::MAX_UNDO_BYTES) <= 64);

        let ctx = egui::Context::default();
        crate::ui::theme::apply(&ctx);
        let mut state = SettingsState {
            raw_text: "A=1\n".into(),
            ..Default::default()
        };
        state.work.tab[0].undo = undo::DocumentUndo::with_budget(16);
        let applied = state.apply_guarded_edit(PendingEdit {
            label: "Replace matches",
            next: "B".repeat(64),
            other: None,
        });
        assert!(!applied);
        assert_eq!(state.raw_text, "A=1\n");
        assert!(state.work.oversized.is_some());

        let size = egui::vec2(640., 220.);
        let frame = draw_headless(&ctx, size, vec![], &mut |ui| {
            assert!(!state.oversized_banner(ui, None, false));
        });
        assert!(frame.text.contains("Cancel edit"));
        assert!(!frame.text.contains("Save checkpoint & apply"));

        click_named(&ctx, size, "Cancel edit", &mut |ui| {
            assert!(!state.oversized_banner(ui, None, false));
        });
        assert!(state.work.oversized.is_none());
        assert_eq!(state.raw_text, "A=1\n");
    }

    #[test]
    fn giant_line_windowed_plain_edit_splices_only_slice_and_preserves_full_file() {
        use crate::ui::tests::{click_named, draw_headless};
        let ctx = egui::Context::default();
        crate::ui::theme::apply(&ctx);
        let base = format!("Head={}Tail\r\n", "龍🦕".repeat(80_000));
        let doc = Document::build(FILES[0], &base, &base, &[]);
        let mut state = SettingsState {
            raw_text: base.clone(),
            ..Default::default()
        };
        let size = egui::vec2(900., 650.);
        click_named(&ctx, size, "Edit this part", &mut |ui| {
            assert!(!source(ui, &mut state, &doc, false, 580.).0);
        });
        assert!(state.work.tab[0].long_edit.is_some());

        // Focus frame, then insert text into the windowed slice.
        draw_headless(&ctx, size, vec![], &mut |ui| {
            assert!(!source(ui, &mut state, &doc, false, 580.).0);
        });
        let mut changed = false;
        draw_headless(&ctx, size, vec![egui::Event::Text("X".into())], &mut |ui| {
            changed = source(ui, &mut state, &doc, false, 580.).0;
        });
        assert!(changed);
        assert_eq!(state.raw_text.len(), base.len() + 1);
        assert!(state.raw_text.ends_with("Tail\r\n"));
        assert!(state.raw_text.starts_with("XHead=") || state.raw_text.contains('X'));
        assert!(state.undo_current());
        assert_eq!(state.raw_text, base);

        let mut edit = undo::LongLineEdit {
            line_start: 0,
            abs_range: std::ops::Range { start: 10, end: 5 },
            prefix_chars: 0,
            generation: 1,
        };
        let mut full = String::from("abcdef");
        assert!(undo::apply_long_line_slice(&mut full, &mut edit, &mut None, "Z").is_err());
        assert_eq!(full, "abcdef");
    }

    /// Both files loaded and clean, with a step in each journal and an edit waiting on a checkpoint.
    fn stepped() -> SettingsState {
        let mut s = SettingsState::default();
        s.text.insert(FILES[0], "[A]\na=1\n".into());
        s.text.insert(FILES[1], "[B]\nb=1\n".into());
        s.raw_text = s.text[FILES[0]].clone();
        for tab in &mut s.work.tab {
            assert!(tab.undo.record(undo::UndoPatch {
                start: 0,
                removed: "x".into(),
                inserted: "[".into(),
                cursor_before: 0,
                cursor_after: 1,
            }));
        }
        s.work.oversized = Some(undo::OversizedEdit {
            revision: s.work.revision,
            file_slot: 0,
            label: "Paste".into(),
            next_text: "big".into(),
            other_next: None,
            needed_bytes: 1,
            budget_bytes: 0,
            checkpointing: None,
            error: None,
        });
        s
    }

    fn undoable(s: &SettingsState) -> [bool; 2] {
        [0, 1].map(|at| s.work.tab[at].undo.can_undo())
    }

    #[test]
    fn text_replaced_outside_the_journal_drops_undo_for_its_tab_and_the_waiting_edit() {
        let mut s = stepped();
        s.raw_text.push_str("typed");
        s.raw_dirty = true;
        let editor = s.work.tab[0].page_generation;
        s.discard_current();
        assert_eq!(undoable(&s), [false, true]);
        assert!(s.work.tab[0].page_generation > editor, "the widget's own undo goes with its id");
        assert!(s.work.tab[0].undoer_cap.is_none() && s.work.oversized.is_none());
        assert_eq!(s.raw_text, "[A]\na=1\n");

        // The draft of the tab not on screen goes too.
        let mut s = stepped();
        s.work.other = Some(Draft {
            text: "[B]\nmine\n".into(),
            outside: false,
            revision: None,
        });
        s.discard_raw();
        assert_eq!(undoable(&s), [false, false]);

        // A whole new text for a file reaches the tab showing it, on screen or not.
        let mut s = stepped();
        s.replace_file(FILES[1], "[B]\nb=9\n".into());
        assert_eq!(undoable(&s), [true, false]);
        assert!(s.work.oversized.is_none());
        s.replace_file(FILES[0], "[A]\na=9\n".into());
        assert_eq!(undoable(&s), [false, false]);
        assert_eq!(s.raw_text, "[A]\na=9\n");

        // A save puts the draft in as the file's text. A draft is not replaced, so its steps still apply.
        let mut s = stepped();
        s.raw_text = "[A]\na=2\n".into();
        s.raw_dirty = true;
        s.work.other = Some(Draft {
            text: "[B]\nmine\n".into(),
            outside: false,
            revision: None,
        });
        s.replace_file(FILES[0], "[A]\na=2\n".into());
        s.replace_file(FILES[1], "[B]\nb=9\n".into());
        assert_eq!(undoable(&s), [true, true]);

        let mut s = stepped();
        let setting = catalog::all().iter().find(|row| row.file == FILES[1]).unwrap();
        s.set(setting, "1");
        assert_eq!(undoable(&s), [true, false]);

        let mut s = stepped();
        s.change_manual(FILES[1], "[B]\nb=9\n".into());
        assert_eq!(undoable(&s), [true, false]);
        s.change_manual(FILES[0], "[A]\na=9\n".into());
        assert_eq!(undoable(&s), [false, false]);
    }

    #[test]
    fn an_edit_of_both_files_keeps_each_journal_and_leaves_an_untouched_file_alone() {
        let mut s = stepped();
        s.work.oversized = None;
        assert!(s.apply_guarded_edit(PendingEdit {
            label: "Replace matches",
            next: "[A]\na=2\n".into(),
            other: Some("[B]\nb=2\n".into()),
        }));
        assert_eq!(s.working(1), "[B]\nb=2\n");
        s.select_file(1);
        assert!(s.undo_current());
        assert_eq!(s.raw_text, "[B]\nb=1\n");
        assert!(s.work.tab[1].undo.can_undo(), "the steps before the edit are still there");

        // Too large to undo: the file the edit does not change is neither copied nor checkpointed.
        let mut s = stepped();
        s.work.oversized = None;
        s.work.tab[0].undo = undo::DocumentUndo::with_budget(4);
        assert!(!s.apply_guarded_edit(PendingEdit {
            label: "Replace all pages",
            next: "B".repeat(64),
            other: Some("[B]\nb=1\n".into()),
        }));
        assert!(s.work.oversized.as_ref().is_some_and(|waiting| waiting.other_next.is_none()));
        assert!(s.work.other.is_none());
    }

    #[test]
    fn a_checkpoint_is_only_offered_for_text_history_can_open() {
        let limit = undo::MAX_CHECKPOINT_BYTES;
        assert!(undo::checkpoint_recoverable([limit]));
        assert!(undo::checkpoint_recoverable([limit, 1]));
        assert!(!undo::checkpoint_recoverable([limit + 1]));
        assert!(!undo::checkpoint_recoverable([1, limit + 1]), "the other file is copied too");
    }

    #[test]
    fn a_part_grown_by_a_paste_goes_back_to_the_preview_with_the_edit_kept() {
        use crate::ui::tests::{click_named, draw_headless};
        assert_eq!(outgrown_part(MAX_PART_BYTES, 100, 50), None);
        assert_eq!(outgrown_part(MAX_PART_BYTES + 1, 1000, 500), Some(1420));
        assert_eq!(outgrown_part(MAX_PART_BYTES + 1, 0, 10), Some(0));

        let ctx = egui::Context::default();
        crate::ui::theme::apply(&ctx);
        let base = format!("Head={}Tail\r\n", "龍🦕".repeat(80_000));
        let doc = Document::build(FILES[0], &base, &base, &[]);
        let mut state = SettingsState {
            raw_text: base.clone(),
            ..Default::default()
        };
        let size = egui::vec2(900., 650.);
        click_named(&ctx, size, "Edit this part", &mut |ui| {
            assert!(!source(ui, &mut state, &doc, false, 580.).0);
        });
        draw_headless(&ctx, size, vec![], &mut |ui| {
            assert!(!source(ui, &mut state, &doc, false, 580.).0);
        });
        let mut changed = false;
        draw_headless(&ctx, size, vec![egui::Event::Paste("y".repeat(MAX_PART_BYTES))], &mut |ui| {
            changed = source(ui, &mut state, &doc, false, 580.).0;
        });
        assert!(changed);
        assert_eq!(state.raw_text.len(), base.len() + MAX_PART_BYTES);
        assert!(state.work.tab[0].long_edit.is_none(), "the editor never holds the grown part");
        assert!(state.undo_current());
        assert_eq!(state.raw_text, base);
    }

    #[test]
    fn undo_keys_in_the_source_step_the_journal_the_footer_shows() {
        use crate::ui::tests::{draw_headless, test_app};
        let ctx = egui::Context::default();
        crate::ui::theme::apply(&ctx);
        let mut app = test_app(&ctx);
        let server = app.engine.server(0).unwrap();
        let file = FILES[0];
        let base = "[S]\nA=1\n";
        app.settings.raw_file = 0;
        app.settings.text.insert(file, base.into());
        app.settings.raw_text = base.into();
        app.settings.work.invalidate();
        app.settings.work.focus_source = true;
        let size = egui::vec2(1144., 760.);
        let key = |key| egui::Event::Key {
            key,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::COMMAND,
        };
        let frame = |app: &mut App, events: Vec<egui::Event>| {
            draw_headless(&ctx, size, events, &mut |ui| {
                app.raw_editor(ui, 0, file, false, Some(&server));
            });
        };
        frame(&mut app, vec![]);
        frame(&mut app, vec![]);
        frame(&mut app, vec![egui::Event::Text("x".into())]);
        assert_ne!(app.settings.raw_text, base);
        frame(&mut app, vec![]);
        assert!(app.settings.work.source_id.is_some());
        assert_eq!(ctx.memory(|m| m.focused()), app.settings.work.source_id);

        frame(&mut app, vec![key(egui::Key::Z)]);
        assert_eq!(app.settings.raw_text, base);
        let journal = &app.settings.work.tab[0].undo;
        assert!(
            journal.can_redo() && !journal.can_undo(),
            "the editor's own undo would have added a step"
        );

        // The editor has a new id after a step, and the keys still reach it.
        frame(&mut app, vec![]);
        frame(&mut app, vec![]);
        assert_eq!(ctx.memory(|m| m.focused()), app.settings.work.source_id);
        frame(&mut app, vec![key(egui::Key::Y)]);
        assert_ne!(app.settings.raw_text, base);
        assert!(app.settings.work.tab[0].undo.can_undo());
    }

    #[test]
    fn workbench_provenance_is_consistent_across_insert_inspect_and_diagnostics() {
        use crate::ui::tests::{click_named, draw_headless};
        let ctx = egui::Context::default();
        crate::ui::theme::apply(&ctx);
        let size = egui::vec2(960., 620.);

        // Insertion list and explicit no-default insertion form.
        let limit = catalog::all().iter().find(|s| s.key == "MaxActiveDTGoldIslands").unwrap();
        let empty_doc = Document::build(limit.file, "", "", &[]);
        let mut insert_state = SettingsState::default();
        insert_state.locate_setting(limit, &[]);
        let list_frame = draw_headless(&ctx, size, vec![], &mut |ui| {
            assert!(insert_state.drawer(ui, &empty_doc, false, None, &mut false).is_none());
        });
        for expected in [
            "Source: hypernatrema.com",
            "Tested build: ASA 103.5 (build 27513674)",
            "Evidence date: 19 Dec 2026",
            "Game default unknown",
        ] {
            assert!(
                list_frame.text.contains(expected),
                "insert list missing {expected}:\n{}",
                list_frame.text
            );
        }

        click_named(&ctx, size, limit.key, &mut |ui| {
            assert!(insert_state.drawer(ui, &empty_doc, false, None, &mut false).is_none());
        });
        let form_frame = draw_headless(&ctx, size, vec![], &mut |ui| {
            assert!(insert_state.drawer(ui, &empty_doc, false, None, &mut false).is_none());
        });
        assert!(form_frame.named("Add to draft").unwrap().2);
        for expected in [
            "Source   hypernatrema.com",
            "Tested build   ASA 103.5 (build 27513674)",
            "Evidence date   19 Dec 2026",
            "Gameplay effect unverified",
            "Game default unknown",
            "Open setting reference",
        ] {
            assert!(
                form_frame.text.contains(expected),
                "insert form missing {expected}:\n{}",
                form_frame.text
            );
        }

        // Inspection across compact and side-panel widths: known tested, DevKit, undocumented value and custom key.
        let game_text = concat!(
            "[/script/shootergame.shootergamemode]\n",
            "MaxActiveDTGoldIslands=-5\n",
            "bDisableGenesisMissions=True\n",
            "CustomOption=\"unclosed\n",
            "ServerAdminPassword=\"private-diagnostic-secret\n",
        );
        let mut game_state = SettingsState {
            raw_file: slot("Game.ini"),
            raw_text: game_text.into(),
            ..Default::default()
        };
        game_state.work.drawer = Drawer::Inspect;
        let game_doc = Document::build("Game.ini", &game_state.raw_text, &game_state.raw_text, &[]);

        for width in [280., 610.] {
            // Line 1: tested Dragontopia limit with undocumented value and no documented default.
            game_state.work.tab[game_state.raw_file].cursor = game_doc.lines[1].character;
            let frame = draw_headless(&ctx, egui::vec2(width, 1024.), vec![], &mut |ui| {
                assert!(game_state.drawer(ui, &game_doc, false, None, &mut false).is_none());
            });
            assert!(frame.text.contains("Undocumented value"), "w={width}:\n{}", frame.text);
            assert!(frame.text.contains("hypernatrema.com"), "w={width}:\n{}", frame.text);
            assert!(frame.text.contains("ASA 103.5 (build 27513674)"), "w={width}:\n{}", frame.text);
            assert!(frame.text.contains("19 Dec 2026"), "w={width}:\n{}", frame.text);
            assert!(frame.text.contains("Game default unknown"), "w={width}:\n{}", frame.text);
            assert!(frame.named("Remove line").is_some(), "w={width}");

            // Line 2: Genesis DevKit setting with unknown build/date.
            game_state.work.tab[game_state.raw_file].cursor = game_doc.lines[2].character;
            let devkit_frame = draw_headless(&ctx, egui::vec2(width, 1024.), vec![], &mut |ui| {
                assert!(game_state.drawer(ui, &game_doc, false, None, &mut false).is_none());
            });
            assert!(devkit_frame.text.contains("hypernatrema.com"), "w={width}:\n{}", devkit_frame.text);
            assert!(devkit_frame.text.contains("Not documented"), "w={width}:\n{}", devkit_frame.text);
            assert!(
                devkit_frame.text.contains("DevKit reference only"),
                "w={width}:\n{}",
                devkit_frame.text
            );

            // Line 3: Custom undocumented key.
            game_state.work.tab[game_state.raw_file].cursor = game_doc.lines[3].character;
            let custom_frame = draw_headless(&ctx, egui::vec2(width, 1024.), vec![], &mut |ui| {
                assert!(game_state.drawer(ui, &game_doc, false, None, &mut false).is_none());
            });
            assert!(
                custom_frame.text.contains("Undocumented setting"),
                "w={width}:\n{}",
                custom_frame.text
            );
            assert!(custom_frame.text.contains("Not documented"), "w={width}:\n{}", custom_frame.text);
            assert!(
                custom_frame.text.contains("Behaviour not documented."),
                "w={width}:\n{}",
                custom_frame.text
            );
        }

        // Diagnostics drawer shows consistent provenance for known and custom lines and hides secrets.
        game_state.work.drawer = Drawer::Problems;
        let problems_frame = draw_headless(&ctx, size, vec![], &mut |ui| {
            assert!(game_state.drawer(ui, &game_doc, false, None, &mut false).is_none());
        });
        assert!(!problems_frame.text.contains("private-diagnostic-secret"));
        assert!(!problems_frame.text.contains("ServerAdminPassword"));
        for expected in [
            "MaxActiveDTGoldIslands",
            "Undocumented value",
            "Source: hypernatrema.com",
            "Tested build: ASA 103.5 (build 27513674)",
            "Evidence date: 19 Dec 2026",
            "Game default unknown",
            "CustomOption",
            "Undocumented setting",
            "Source: Not documented",
        ] {
            assert!(
                problems_frame.text.contains(expected),
                "problems drawer missing {expected}:\n{}",
                problems_frame.text
            );
        }
    }
}
