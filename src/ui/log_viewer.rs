//! Reads any log file by text, with level and source filters for Ark Server Hub entries.
use super::dialogs::{finished_pick, start_pick};
use super::theme::*;
use super::App;
use crate::engine::LogLevel;
use eframe::egui::{self, RichText, Ui};
use std::collections::BTreeSet;
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::Duration;

pub const LOG_TAB: usize = 8;
/// Only the end of a bigger file is read, which keeps memory use small.
const MOST_READ: u64 = 8 * 1024 * 1024;
/// One enormous line would stall the window, so only its start is drawn.
const MOST_DRAWN: usize = 2000;
/// How often an open log is looked at for new lines (`follow_every`). Nothing is drawn unless the file has changed.
const FOLLOW_EVERY: Duration = Duration::from_secs(2);

/// The start of a line that is too long to draw, with a mark where it was cut.
fn drawn(line: &str) -> std::borrow::Cow<'_, str> {
    if line.len() <= MOST_DRAWN {
        return line.into();
    }
    format!("{}…", &line[..line.floor_char_boundary(MOST_DRAWN)]).into()
}

#[derive(Clone, Copy, Default, PartialEq)]
enum LevelFilter {
    #[default]
    All,
    /// Everything but Debug.
    NotDebug,
    Problems,
    Only(LogLevel),
}

impl LevelFilter {
    const OPTIONS: [(Self, &'static str); 7] = [
        (Self::All, "All levels"),
        (Self::NotDebug, "Info and above"),
        (Self::Problems, "Warnings and errors"),
        (Self::Only(LogLevel::Error), "Error"),
        (Self::Only(LogLevel::Warning), "Warning"),
        (Self::Only(LogLevel::Info), "Info"),
        (Self::Only(LogLevel::Debug), "Debug"),
    ];

    fn label(self) -> &'static str {
        Self::OPTIONS
            .iter()
            .find(|(level, _)| *level == self)
            .map_or("All levels", |(_, label)| *label)
    }

    fn matches(self, level: LogLevel) -> bool {
        match self {
            Self::All => true,
            Self::NotDebug => level != LogLevel::Debug,
            Self::Problems => matches!(level, LogLevel::Warning | LogLevel::Error),
            Self::Only(wanted) => level == wanted,
        }
    }
}

#[derive(Default)]
pub struct LogView {
    path: Option<PathBuf>,
    text: String,
    lines: Vec<(usize, usize)>,
    sources: Vec<String>,
    level: LevelFilter,
    /// The sources to show; none picked shows them all.
    source: BTreeSet<String>,
    /// The server names, so one with "] " in it stays whole as a source.
    names: Vec<String>,
    search: String,
    shown: Vec<usize>,
    cut: bool,
    problem: String,
    /// Asks for a frame when the open file changes, so the view follows it.
    follow: Option<Follow>,
    /// The clean up panel, when open: what each server has that could go.
    cleanup: Option<Vec<CleanRow>>,
    /// The folders being looked at off the interface thread.
    scanning: Option<std::sync::mpsc::Receiver<Vec<CleanRow>>>,
    /// The log being read and split into lines off the interface thread. Opening another log replaces it,
    /// so the answer to an earlier choice is never shown.
    loading: Option<(PathBuf, std::sync::mpsc::Receiver<Loaded>)>,
    /// The file that was open when the tab was left.
    reopen: Option<PathBuf>,
}

/// A log read from disk and split into lines, ready to show.
struct Loaded {
    text: String,
    lines: Vec<(usize, usize)>,
    cut: bool,
    problem: String,
    sources: Vec<String>,
    names: Vec<String>,
    /// The file's size and time before it was read, which `Follow` compares against.
    seen: Option<(u64, std::time::SystemTime)>,
}

fn file_stamp(path: &Path) -> Option<(u64, std::time::SystemTime)> {
    let meta = std::fs::metadata(path).ok()?;
    Some((meta.len(), meta.modified().ok()?))
}

/// Watches the log that is open from another thread. When the file changes it reads it there, leaves the
/// result for the page and asks for one frame, then stops. A page nobody is looking at is never redrawn, an idle
/// one is not either, and the 8 MiB read is never on the interface thread.
struct Follow {
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
    ready: std::sync::Arc<std::sync::Mutex<Option<Loaded>>>,
}

/// How often the open log is looked at: slower when the window is drawn in software, as each frame costs the
/// CPU a lot there.
fn follow_every() -> Duration {
    crate::roots::waits()
        .log_follow
        .unwrap_or_else(|| follow_every_for(super::theme::software()))
}

fn follow_every_for(software: bool) -> Duration {
    if software {
        Duration::from_secs(10)
    } else {
        FOLLOW_EVERY
    }
}

impl Follow {
    fn start(ctx: &egui::Context, path: PathBuf, seen: Option<(u64, std::time::SystemTime)>, names: Vec<String>, every: Duration) -> Self {
        use std::sync::{
            atomic::{AtomicBool, Ordering::Relaxed},
            Arc, Mutex,
        };
        let (stop, ready) = (Arc::new(AtomicBool::new(false)), Arc::new(Mutex::new(None)));
        let (stopped, slot, ctx) = (stop.clone(), ready.clone(), ctx.clone());
        std::thread::spawn(move || {
            while !stopped.load(Relaxed) {
                std::thread::sleep(every);
                if !stopped.load(Relaxed) && file_stamp(&path) != seen {
                    let loaded = read_loaded(&path, names);
                    if !stopped.load(Relaxed) {
                        *crate::engine::lock(&slot) = Some(loaded);
                        ctx.request_repaint();
                    }
                    return;
                }
            }
        });
        Self { stop, ready }
    }

    /// What the thread read, once it has.
    fn take(&self) -> Option<Loaded> {
        crate::engine::lock(&self.ready).take()
    }
}

impl Drop for Follow {
    fn drop(&mut self) {
        self.stop.store(true, std::sync::atomic::Ordering::Relaxed);
    }
}

/// Reads the end of the log at `path` and finds its lines and Hub sources, off the interface thread.
fn read_loaded(path: &Path, names: Vec<String>) -> Loaded {
    let seen = file_stamp(path);
    let (text, cut, problem) = match read_end(path, MOST_READ) {
        Ok((text, cut)) => (text, cut, String::new()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => (String::new(), false, "There's nothing in this log yet.".to_string()),
        Err(error) => (String::new(), false, format!("Could not read this log: {error}")),
    };
    let mut lines = Vec::new();
    let mut sources = BTreeSet::new();
    let mut start = 0;
    for line in text.split_inclusive('\n') {
        let content = line.trim_end_matches(['\r', '\n']);
        lines.push((start, start + content.len()));
        if let Some((_, source)) = hub_entry(content, &names) {
            sources.insert(source);
        }
        start += line.len();
    }
    let sources = sources.into_iter().map(str::to_owned).collect();
    Loaded {
        text,
        lines,
        cut,
        problem,
        sources,
        names,
        seen,
    }
}

/// `hub_tags`, except that a source which is one of `names` is taken whole even when it holds "] ".
fn hub_entry<'a>(line: &'a str, names: &[String]) -> Option<(LogLevel, &'a str)> {
    let (level, source) = hub_tags(line)?;
    let rest = &line[source.as_ptr() as usize - line.as_ptr() as usize..];
    let whole = names
        .iter()
        .filter(|name| rest.strip_prefix(name.as_str()).is_some_and(|after| after.starts_with("] ")))
        .max_by_key(|name| name.len());
    Some((level, whole.map_or(source, |name| &rest[..name.len()])))
}

/// Whether `line` holds `lowered` (already lower case) in any case, without making a copy of the line.
pub(super) fn contains_ignore_case(line: &str, lowered: &str) -> bool {
    if !lowered.is_ascii() {
        return line.to_lowercase().contains(lowered);
    }
    let (line, needle) = (line.as_bytes(), lowered.as_bytes());
    let Some((&first, _)) = needle.split_first() else { return true };
    line.windows(needle.len())
        .any(|window| window[0].to_ascii_lowercase() == first && window.eq_ignore_ascii_case(needle))
}

/// The old logs and crash reports one server has.
struct CleanRow {
    name: String,
    dir: PathBuf,
    old: LogFiles,
    old_bytes: u64,
    crash: LogFiles,
    crash_bytes: u64,
}

type LogFiles = std::sync::Arc<std::collections::HashMap<PathBuf, (u64, std::time::SystemTime)>>;

struct ClearLogs {
    name: String,
    dir: PathBuf,
    crash: bool,
    shown: LogFiles,
}

fn log_files(paths: Vec<PathBuf>) -> LogFiles {
    std::sync::Arc::new(
        paths
            .into_iter()
            .filter_map(|path| file_stamp(&path).map(|stamp| (path, stamp)))
            .collect(),
    )
}

/// Looks at every server's log folder. The log a server is writing now is never listed.
fn scan_servers(servers: &[(String, PathBuf)]) -> Vec<CleanRow> {
    servers
        .iter()
        .map(|(name, dir)| {
            let old = log_files(crate::backup::old_server_logs(dir));
            let crash = log_files(crate::backup::crash_logs(dir));
            CleanRow {
                name: name.clone(),
                dir: dir.clone(),
                old_bytes: old.values().map(|stamp| stamp.0).sum(),
                crash_bytes: crash.values().map(|stamp| stamp.0).sum(),
                old,
                crash,
            }
        })
        .collect()
}

/// Only read the header written by `write_app_log_as`. Brackets in game logs, renderer
/// output and the message itself are text, not filter options.
fn hub_tags(line: &str) -> Option<(LogLevel, &str)> {
    const STAMP: &[u8] = b"dddd-dd-dd dd:dd:dd";
    // Lines from before it was written have no offset.
    const OFFSET: &[u8] = b"+dd:dd";
    let is = |text: &str, form: &[u8]| {
        text.bytes().zip(form).all(|(actual, expected)| match expected {
            b'd' => actual.is_ascii_digit(),
            b'+' => matches!(actual, b'+' | b'-'),
            _ => actual == *expected,
        })
    };
    let (stamp, header) = line.split_at_checked(STAMP.len())?;
    if !is(stamp, STAMP) {
        return None;
    }
    let header = header
        .split_at_checked(OFFSET.len())
        .filter(|(offset, _)| is(offset, OFFSET))
        .map_or(header, |(_, header)| header)
        .strip_prefix(' ')?;
    let (level, rest) = header.strip_prefix('[')?.split_once("][")?;
    let level = match level {
        "Info" => LogLevel::Info,
        "Warning" => LogLevel::Warning,
        "Error" => LogLevel::Error,
        "Debug" => LogLevel::Debug,
        _ => return None,
    };
    let (source, _) = rest.split_once("] ")?;
    (!source.trim().is_empty()).then_some((level, source))
}

/// The last `most` bytes of a log as whole lines, and whether the start was left out. UTF-16 and a BOM are read too.
pub(super) fn read_end(path: &Path, most: u64) -> io::Result<(String, bool)> {
    let mut file = File::open(path)?;
    let length = file.metadata()?.len();
    let cut = length > most;
    let mut bytes = Vec::new();
    if cut {
        // A UTF-16 file has to be read from an even offset, and a cut read has lost the BOM that says so.
        let mut bom = [0u8; 2];
        file.read_exact(&mut bom)?;
        let wide = bom == [0xFF, 0xFE] || bom == [0xFE, 0xFF];
        let from = length - most;
        file.seek(SeekFrom::Start(if wide { from + from % 2 } else { from }))?;
        if wide {
            bytes.extend_from_slice(&bom);
        }
    }
    file.take(most).read_to_end(&mut bytes)?;
    let mut text = crate::ini::decode(&bytes);
    if cut {
        // The read began partway through a line.
        let start = text.find('\n').map_or(0, |at| at + 1);
        text.drain(..start);
    }
    Ok((text, cut))
}

impl LogView {
    pub fn is_open(&self) -> bool {
        self.path.is_some() || self.loading.is_some()
    }

    /// Lets go of the file's text once the tab is left, keeping which file it was and its filters.
    pub fn put_away(&mut self) {
        let was = std::mem::take(self);
        let previous = was.path.or(was.reopen);
        self.reopen = was.loading.map(|(path, _)| path).or_else(|| previous.clone());
        if self.reopen == previous {
            (self.level, self.source) = (was.level, was.source);
        }
        self.search = was.search;
    }

    #[cfg(test)]
    pub fn open_for_test(&mut self, path: &Path, search: &str) {
        (self.reopen, self.search) = (Some(path.to_path_buf()), search.to_string());
    }

    #[cfg(test)]
    pub fn chosen_for_test(&self) -> (Option<PathBuf>, String) {
        (self.path.clone(), self.search.clone())
    }

    fn line(&self, index: usize) -> &str {
        let (start, end) = self.lines[index];
        &self.text[start..end]
    }

    /// Starts reading `path` on another thread. What is on screen stays until the new text is ready.
    fn start_load(&mut self, ctx: &egui::Context, path: PathBuf, names: Vec<String>) {
        let (sender, receiver) = std::sync::mpsc::channel();
        let (ctx, read) = (ctx.clone(), path.clone());
        std::thread::spawn(move || {
            let _ = sender.send(read_loaded(&read, names));
            ctx.request_repaint();
        });
        self.loading = Some((path, receiver));
    }

    /// Shows a finished read, if there is one, and starts watching the file for the next change. The watcher's own
    /// read counts too, unless a read that was asked for is still on its way, which then wins.
    fn take_loaded(&mut self, ctx: &egui::Context) {
        let followed = self.follow.as_ref().and_then(Follow::take);
        let ready = self.loading.as_ref().map(|(_, receiver)| receiver.try_recv());
        match ready {
            Some(Ok(loaded)) => {
                if let Some((path, _)) = self.loading.take() {
                    self.adopt(ctx, path, loaded);
                }
            }
            Some(Err(std::sync::mpsc::TryRecvError::Disconnected)) => {
                self.loading = None;
                self.problem = "Reading stopped. Try Refresh.".to_owned();
            }
            _ => {
                if let (Some(loaded), None, Some(path)) = (followed, &self.loading, self.path.as_ref()) {
                    self.adopt(ctx, path.clone(), loaded);
                }
            }
        }
    }

    fn adopt(&mut self, ctx: &egui::Context, path: PathBuf, loaded: Loaded) {
        self.adopt_with(ctx, path, loaded, super::redraw::frame_log(), follow_every());
    }

    fn adopt_with(&mut self, ctx: &egui::Context, path: PathBuf, loaded: Loaded, frame_log: bool, every: Duration) {
        let seen = loaded.seen;
        self.show_loaded(path.clone(), loaded);
        // Drawing writes to hub.log when frame logging is on, so following it would feed itself.
        self.follow = (!frame_log).then(|| Follow::start(ctx, path, seen, self.names.clone(), every));
    }

    fn show_loaded(&mut self, path: PathBuf, loaded: Loaded) {
        if self.path.as_ref().or(self.reopen.as_ref()) != Some(&path) {
            self.level = LevelFilter::All;
            self.source.clear();
        }
        self.reopen = None;
        self.path = Some(path);
        let Loaded {
            text,
            lines,
            cut,
            problem,
            sources,
            names,
            ..
        } = loaded;
        (self.text, self.lines, self.cut, self.problem, self.sources, self.names) = (text, lines, cut, problem, sources, names);
        self.apply();
    }

    #[cfg(test)]
    fn load(&mut self, path: PathBuf) {
        self.load_with_names(path, Vec::new());
    }

    #[cfg(test)]
    fn load_with_names(&mut self, path: PathBuf, names: Vec<String>) {
        let loaded = read_loaded(&path, names);
        self.show_loaded(path, loaded);
    }

    fn has_tag_filter(&self) -> bool {
        self.level != LevelFilter::All || !self.source.is_empty()
    }

    fn clear_filters(&mut self) {
        self.search.clear();
        self.level = LevelFilter::All;
        self.source.clear();
    }

    fn apply(&mut self) {
        let term = self.search.trim().to_lowercase();
        let filter_tags = self.has_tag_filter();
        if term.is_empty() && !filter_tags {
            self.shown.clear();
            self.shown.extend(0..self.lines.len());
            return;
        }
        let mut keep_entry = false;
        self.shown = (0..self.lines.len())
            .filter(|&index| {
                let line = self.line(index);
                if filter_tags {
                    if let Some((level, source)) = hub_entry(line, &self.names) {
                        keep_entry = self.level.matches(level) && (self.source.is_empty() || self.source.contains(source));
                    }
                    // A line without a header (a stack frame, the message under a panic) follows the entry above it.
                }
                (!filter_tags || keep_entry) && contains_ignore_case(line, &term)
            })
            .collect();
    }

    fn filter_bar(&mut self, ui: &mut Ui) {
        let mut changed = false;
        ui.horizontal_wrapped(|ui| {
            filter_field(ui, "Search", 200.0, |ui, label, width| {
                changed |= ui
                    .add(search_field(&mut self.search).hint_text("Search log text").desired_width(width))
                    .labelled_by(label)
                    .changed();
            });
            if !self.sources.is_empty() || self.has_tag_filter() {
                filter_field(ui, "Level", 174.0, |ui, label, width| {
                    let before = self.level;
                    egui::ComboBox::from_id_salt("log-level")
                        .width(width)
                        .truncate()
                        .selected_text(before.label())
                        .show_ui(ui, |ui| {
                            for (level, label) in LevelFilter::OPTIONS {
                                ui.selectable_value(&mut self.level, level, label);
                            }
                        })
                        .response
                        .labelled_by(label)
                        .on_hover_text(before.label());
                    changed |= before != self.level;
                });
                filter_field(ui, "Source", 168.0, |ui, label, width| {
                    let current = match self.source.len() {
                        0 => "All sources".to_owned(),
                        1 => self.source.iter().next().cloned().unwrap_or_default(),
                        count => format!("{count} sources"),
                    };
                    // Stays open while sources are ticked, so several can be picked in one go.
                    let picker = egui::ComboBox::from_id_salt("log-source")
                        .width(width)
                        .height(264.0)
                        .truncate()
                        .selected_text(current.as_str())
                        .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside)
                        .show_ui(ui, |ui| {
                            if ui.selectable_label(self.source.is_empty(), "All sources").clicked() && !self.source.is_empty() {
                                self.source.clear();
                                changed = true;
                            }
                            for source in &self.sources {
                                let selected = self.source.contains(source);
                                if ui
                                    .add(egui::Button::selectable(selected, source.as_str()).truncate())
                                    .on_hover_text(source)
                                    .clicked()
                                {
                                    if !self.source.remove(source) {
                                        self.source.insert(source.clone());
                                    }
                                    changed = true;
                                }
                            }
                        });
                    picker.response.labelled_by(label).on_hover_text(current.as_str());
                });
            }
            let filtering = self.has_tag_filter() || !self.search.is_empty();
            if ui.add_enabled(filtering, egui::Button::new("Clear filters")).clicked() {
                self.clear_filters();
                changed = true;
            }
        });
        if changed {
            self.apply();
        }
    }
}

/// Reserve space for the label and its control together so they wrap as one item.
fn filter_field(ui: &mut Ui, label: &str, width: f32, field: impl FnOnce(&mut Ui, egui::Id, f32)) {
    let font = egui::TextStyle::Body.resolve(ui.style());
    let label_width = ui
        .painter()
        .layout_no_wrap(label.to_owned(), font, ui.visuals().text_color())
        .size()
        .x
        .ceil();
    let row_width = ui.max_rect().width();
    let heading = label_width + ui.spacing().item_spacing.x;
    let width = width.min((row_width - heading).max(0.0));
    let size = egui::vec2(heading + width, ui.spacing().interact_size.y);
    ui.allocate_ui_with_layout(size, egui::Layout::left_to_right(egui::Align::Center), |ui| {
        let label = ui.label(label);
        field(ui, label.id, width);
    });
}

/// Only delete files from the confirmed scan that are still eligible and unchanged.
fn clear_then_scan(folders: &[(String, PathBuf)], clear: Option<ClearLogs>) -> (Option<String>, Vec<CleanRow>) {
    let said = clear.map(|ClearLogs { name, dir, crash, shown }| {
        if !folders.iter().any(|(server, folder)| server == &name && folder == &dir) {
            return format!("{name}: the log folder changed. Nothing was deleted.");
        }
        let mut fresh = if crash {
            crate::backup::crash_logs(&dir)
        } else {
            crate::backup::old_server_logs(&dir)
        };
        fresh.retain(|path| shown.get(path).is_some_and(|stamp| file_stamp(path) == Some(*stamp)));
        let (done, freed) = crate::backup::remove_files(&fresh);
        format!(
            "{name}: deleted {}, freed {}",
            plural(done, "file"),
            crate::process::format_bytes(freed)
        )
    });
    (said, scan_servers(folders))
}

impl App {
    fn server_names(&self) -> Vec<String> {
        self.engine.config().servers.iter().map(|s| s.name.clone()).collect()
    }

    fn server_log_folders(&self) -> Vec<(String, PathBuf)> {
        self.engine
            .config()
            .servers
            .iter()
            .filter(|s| !s.folder.trim().is_empty())
            .map(|s| (s.name.clone(), s.logs_dir()))
            .collect()
    }

    /// Looks at the log folders on another thread, as a big or sleeping drive would freeze the window.
    fn start_scan(&mut self, ctx: &egui::Context, clear: Option<ClearLogs>) {
        let folders = self.server_log_folders();
        let (sender, receiver) = std::sync::mpsc::channel();
        self.logs.scanning = Some(receiver);
        let (engine, ctx) = (self.engine.clone(), ctx.clone());
        std::thread::spawn(move || {
            let (said, rows) = clear_then_scan(&folders, clear);
            if let Some(text) = said {
                engine.toast(text);
            }
            let _ = sender.send(rows);
            ctx.request_repaint();
        });
    }

    /// Clears old server logs and crash reports. Each button asks twice, and the log a running server
    /// is writing is never among them.
    fn cleanup_panel(&mut self, ui: &mut Ui) {
        match self.logs.scanning.as_ref().map(std::sync::mpsc::Receiver::try_recv) {
            Some(Ok(rows)) => {
                self.logs.cleanup = Some(rows);
                self.logs.scanning = None;
            }
            // The scan ended without an answer, so stop waiting for one.
            Some(Err(std::sync::mpsc::TryRecvError::Disconnected)) => self.logs.scanning = None,
            _ => {}
        }
        let scanning = self.logs.scanning.is_some();
        if scanning {
            ui.ctx().request_repaint_after(no_faster(std::time::Duration::from_millis(250)));
        }
        let Some(rows) = self.logs.cleanup.as_ref() else { return };
        let mut clear = None;
        section(ui, "Clean up server logs", "The log a server is writing now is never touched. This app's own log keeps its newest 15 files from the last 30 days by itself.", |ui| {
            if scanning {
                ui.label(RichText::new("Looking at the log folders").color(MUTED));
            } else if rows.is_empty() {
                let hint = if self.engine.config().servers.is_empty() {
                    "There are no servers yet."
                } else {
                    "No server log folders to scan. Choose an install folder in Overview."
                };
                ui.label(RichText::new(hint).color(MUTED));
            }
            for (row_idx, row) in rows.iter().enumerate() {
                ui.label(RichText::new(&row.name).strong());
                for (crash, files, bytes, none, button) in [(false, &row.old, row.old_bytes, "No old logs to clear.", "Clear old logs"), (true, &row.crash, row.crash_bytes, "No crash logs.", "Clear crash logs")] {
                    ui.horizontal_wrapped(|ui| {
                        if files.is_empty() {
                            ui.label(RichText::new(none).color(MUTED));
                            return;
                        }
                        ui.label(format!("{}, {}", plural(files.len(), if crash { "crash log" } else { "old log" }), crate::process::format_bytes(bytes)));
                        let again = format!("Click again to delete {}", plural(files.len(), "file"));
                        if !scanning && second_click(ui, ("clear-logs", row_idx, &row.dir, crash, files.len()), button, &again) {
                            clear = Some(ClearLogs { name: row.name.clone(), dir: row.dir.clone(), crash, shown: files.clone() });
                        }
                    });
                }
                ui.add_space(4.0);
            }
        });
        if clear.is_some() {
            let ctx = ui.ctx().clone();
            self.start_scan(&ctx, clear);
        }
    }

    pub(super) fn log_viewer_tab(&mut self, ui: &mut Ui) {
        if self.on_client() {
            let available = !self.engine.config().servers.is_empty() && self.client_why("logs").is_none();
            if available {
                if banner(ui, MUTED, "View recent server output in Console.", Some("Open Console")) {
                    self.open_guide_task(super::Page::Console, 0, "Console");
                }
            } else {
                banner(ui, MUTED, "Open Logs on the host computer to view or clean up log files.", None);
            }
            return;
        }
        if !self.logs.is_open() {
            let path = self.logs.reopen.clone().unwrap_or_else(crate::engine::app_log_path);
            let names = self.server_names();
            self.logs.start_load(ui.ctx(), path, names);
        }
        self.logs.take_loaded(ui.ctx());
        // The picker runs off the interface thread; this tab is drawn every frame, so it is polled here.
        if let Some(path) = finished_pick(ui.ctx(), "log-file") {
            let names = self.server_names();
            self.logs.start_load(ui.ctx(), path, names);
        }
        ui.horizontal_wrapped(|ui| {
            if icon_button(ui, icon::FOLDER, "Open a log file", Look::Plain).clicked() {
                start_pick(
                    ui.ctx(),
                    "log-file",
                    Box::new(|| filtered(picker(), &[("Log files", &["log", "txt"])]).pick_file()),
                );
            }
            if ui
                .add_enabled(
                    self.logs.path.is_some() && self.logs.loading.is_none(),
                    egui::Button::new("Refresh"),
                )
                .clicked()
            {
                if let Some(path) = self.logs.path.clone() {
                    let names = self.server_names();
                    self.logs.start_load(ui.ctx(), path, names);
                }
            }
            let label = if self.logs.cleanup.is_some() {
                "Hide clean up"
            } else {
                "Clean up server logs"
            };
            if ui
                .button(label)
                .on_hover_text("Delete old server logs and crash reports to free space")
                .clicked()
            {
                if self.logs.cleanup.is_some() {
                    (self.logs.cleanup, self.logs.scanning) = (None, None);
                } else {
                    self.logs.cleanup = Some(Vec::new());
                    let ctx = ui.ctx().clone();
                    self.start_scan(&ctx, None);
                }
            }
        });
        if let Some(path) = &self.logs.path {
            let path = path.to_string_lossy();
            ui.add(egui::Label::new(RichText::new(path.as_ref()).color(MUTED)).truncate())
                .on_hover_text(path.as_ref());
        }
        if self.logs.cleanup.is_some() {
            egui::ScrollArea::vertical()
                .id_salt("log-cleanup")
                .max_height((ui.available_height() * 0.38).clamp(110.0, 280.0))
                .auto_shrink([false, true])
                .show(ui, |ui| self.cleanup_panel(ui));
        }
        ui.add_space(6.0);
        self.logs.filter_bar(ui);

        let logs = &self.logs;
        let reading = logs.loading.is_some();
        let mut newest = false;
        if !logs.shown.is_empty() || (!reading && logs.problem.is_empty()) {
            ui.horizontal_wrapped(|ui| {
                if reading {
                    ui.label(RichText::new("Reading log file…").color(MUTED));
                } else {
                    ui.label(RichText::new(format!("Showing {} of {}", logs.shown.len(), plural(logs.lines.len(), "line"))).color(MUTED));
                    if logs.follow.is_some() {
                        pill(ui, "Following file", GOOD);
                    }
                    if !logs.shown.is_empty() {
                        newest = ui
                            .button("Jump to latest")
                            .on_hover_text("Scroll to the newest matching line and follow new entries")
                            .clicked();
                    }
                }
                if logs.cut {
                    ui.label(RichText::new("Only the end of this large file is loaded.").color(WARN));
                }
            });
        }
        egui::Frame::new().fill(INPUT).corner_radius(10).inner_margin(10).show(ui, |ui| {
            if logs.shown.is_empty() {
                ui.set_min_size(ui.available_size().max(egui::Vec2::ZERO));
                let empty = if reading {
                    "Reading log file…"
                } else if !logs.problem.is_empty() {
                    &logs.problem
                } else if logs.lines.is_empty() {
                    "This log file is empty."
                } else {
                    "No lines match. Try a different search or clear the filters."
                };
                ui.label(RichText::new(empty).color(MUTED));
                return;
            }
            let row = ui.text_style_height(&egui::TextStyle::Monospace);
            ui.spacing_mut().item_spacing.y = 3.0;
            let mut scroll = egui::ScrollArea::both()
                .id_salt(("log-viewer-body", &logs.path))
                .auto_shrink(false)
                .stick_to_bottom(true);
            if newest {
                scroll = scroll.vertical_scroll_offset((row + ui.spacing().item_spacing.y) * logs.shown.len() as f32);
            }
            scroll.show_rows(ui, row, logs.shown.len(), |ui, rows| {
                for index in &logs.shown[rows] {
                    let line = logs.line(*index);
                    let tone = match hub_tags(line) {
                        Some((LogLevel::Error, _)) => BAD,
                        Some((LogLevel::Warning, _)) => WARN,
                        Some((LogLevel::Debug, _)) => MUTED,
                        _ => TEXT,
                    };
                    ui.add(egui::Label::new(RichText::new(drawn(line)).monospace().color(tone)).extend());
                }
            });
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn view(text: &str) -> LogView {
        // A folder of its own each time: tests run side by side, and a shared name made one remove another's file.
        let dir = crate::paths::own_dir("logview");
        let path = dir.0.join("test.log");
        std::fs::write(&path, text).unwrap();
        let mut log = LogView::default();
        log.load(path);
        log
    }

    #[test]
    fn only_hub_headers_supply_a_level_and_source() {
        let stamp = "2026-11-20 01:37:13";
        assert_eq!(
            hub_tags(&format!("{stamp} [Info][The Center [PvE]] [50%] Downloading")),
            Some((LogLevel::Info, "The Center [PvE]"))
        );
        assert_eq!(hub_tags(&format!("{stamp} [Debug][frames] ")), Some((LogLevel::Debug, "frames")));
        // Accept timestamps both with and without a UTC offset.
        for offset in ["+10:00", "-03:30"] {
            assert_eq!(
                hub_tags(&format!("{stamp}{offset} [Info][app] text")),
                Some((LogLevel::Info, "app"))
            );
        }
        assert_eq!(hub_tags(&format!("{stamp}10:00 [Info][app] text")), None);
        for not_a_header in [
            "[2026.11.20-01.37.13:000][  0]LogServer: ready".into(),
            format!("{stamp} [2048][numthreads(1, 1, 1)] output"),
            format!("{stamp} [TheIsland][app] output"),
            format!("{stamp} [Warning] [TheIsland] not a header"),
            format!("{stamp} [Info][] message"),
            "renderer: [numthreads(64, 1, 1)]".into(),
            "some text [Warning][Server 1] hello".into(),
        ] {
            assert_eq!(hub_tags(&not_a_header), None, "{not_a_header}");
        }
    }

    #[test]
    fn clearing_removes_only_what_was_asked_and_the_scan_follows() {
        let dir = crate::paths::own_dir("log-clean");
        let dir = &dir.0;
        for file in ["ShooterGame.log", "ShooterGame-backup-1.log", "a.crashstack"] {
            std::fs::write(dir.join(file), "x").unwrap();
        }
        let folders = [("One".to_string(), dir.clone())];
        let (said, rows) = clear_then_scan(&folders, None);
        assert!(said.is_none() && rows[0].old.len() == 1 && rows[0].crash.len() == 1);
        std::fs::write(dir.join("new.crashstack"), "new").unwrap();
        let clear = ClearLogs {
            name: "One".into(),
            dir: dir.clone(),
            crash: true,
            shown: rows[0].crash.clone(),
        };
        let (said, rows) = clear_then_scan(&folders, Some(clear));
        assert!(said.unwrap().starts_with("One: deleted 1 file"));
        assert_eq!(rows[0].crash.len(), 1);
        assert!(rows[0].crash.contains_key(&dir.join("new.crashstack")));
        assert_eq!(rows[0].old.len(), 1, "the old log stays");
        std::fs::write(dir.join("new.crashstack"), "updated").unwrap();
        let clear = ClearLogs {
            name: "One".into(),
            dir: dir.clone(),
            crash: true,
            shown: rows[0].crash.clone(),
        };
        let (said, rows) = clear_then_scan(&folders, Some(clear));
        assert!(said.unwrap().starts_with("One: deleted 0 files"));
        assert_eq!(rows[0].crash_bytes, 7);
        assert!(dir.join("ShooterGame.log").exists());
    }

    #[test]
    fn level_source_and_search_combine_and_clear_restores_every_line() {
        let mut log = view(concat!(
            "[2026.11.20-01.37.13:000][0]LogServer: ready\n",
            "2026-11-20 01:37:13 [Info][TheIsland] Backup started\n",
            "2026-11-20 01:37:14 [Warning][TheIsland] Backup delayed\n",
            "2026-11-20 01:37:15 [Error][TheIsland] Backup failed\n",
            "    0: more detail\n",
            "[numthreads(64, 1, 1)] output\n",
            "2026-11-20 01:37:16 [Error][Center] Backup failed\n",
            "2026-11-20 01:37:17 [Debug][frames] [1] output\n",
        ));
        assert_eq!(log.sources, ["Center", "TheIsland", "frames"]);
        assert_eq!(log.shown.len(), 8);
        log.level = LevelFilter::Problems;
        log.source = ["TheIsland".to_string()].into();
        log.apply();
        // The line under the Error entry has no header, so it follows that entry.
        assert_eq!(log.shown, [2, 3, 4, 5]);
        log.search = "  BACKUP FAILED ".into();
        log.apply();
        assert_eq!(log.shown, [3]);
        log.level = LevelFilter::Only(LogLevel::Warning);
        log.apply();
        assert!(log.shown.is_empty());
        log.clear_filters();
        log.apply();
        assert_eq!(log.shown.len(), 8);
    }

    #[test]
    fn raw_log_is_searchable_without_creating_filter_options() {
        let mut log = view("[2026.11.20-01.37.13:130][0]LogServer: ready\r\n[numthreads(1, 1, 1)] details\n");
        assert!(log.sources.is_empty());
        assert_eq!(log.shown, [0, 1]);
        assert!(log.line(0).ends_with("ready"));
        log.search = "NUMTHREADS".into();
        log.apply();
        assert_eq!(log.shown, [1]);
    }

    #[test]
    fn a_large_source_list_does_not_remove_structured_filters() {
        let text: String = (0..64).map(|n| format!("2026-11-20 01:37:13 [Info][Server {n}] ready\n")).collect();
        let mut log = view(&text);
        assert_eq!(log.sources.len(), 64);
        log.source = ["Server 42".to_string()].into();
        log.apply();
        assert_eq!(log.shown, [42]);
    }

    #[test]
    fn filter_bar_stays_within_the_view_at_normal_and_narrow_widths() {
        let source = "A very long server name ".repeat(5);
        let mut log = view(&format!("2026-11-20 01:37:13 [Warning][{source}] Backup delayed\n"));
        log.level = LevelFilter::Problems;
        log.source = [source].into();
        for (width, rows) in [(960.0, 1.0), (480.0, 3.0)] {
            let ctx = egui::Context::default();
            super::super::theme::apply(&ctx);
            let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(width, 300.0));
            let input = egui::RawInput {
                screen_rect: Some(screen),
                ..Default::default()
            };
            ctx.run_ui(input, |ui| {
                log.filter_bar(ui);
                let rect = ui.min_rect();
                let row_height = ui.spacing().interact_size.y + ui.spacing().item_spacing.y;
                assert!(screen.contains_rect(rect), "the filter bar is clipped at {width}: {rect:?}");
                assert!(
                    rect.height() <= rows * row_height,
                    "the filter bar takes too many rows at {width}: {rect:?}"
                );
            })
            .textures_delta
            .clear();
        }
    }

    #[test]
    fn refreshing_keeps_filters_but_a_different_file_only_keeps_search() {
        let mut log = view("2026-11-20 01:37:13 [Error][TheIsland] Backup failed\n");
        let path = log.path.clone().unwrap();
        let fresh = |log: &mut LogView, path: PathBuf| {
            let text = "2026-11-20 01:37:14 [Warning][Center] Backup delayed";
            log.show_loaded(
                path,
                Loaded {
                    text: text.into(),
                    lines: vec![(0, text.len())],
                    cut: false,
                    problem: String::new(),
                    sources: vec!["Center".into()],
                    names: Vec::new(),
                    seen: None,
                },
            );
        };
        log.level = LevelFilter::Problems;
        log.source = ["TheIsland".to_string()].into();
        log.search = "backup".into();
        fresh(&mut log, path.clone());
        assert!(log.level == LevelFilter::Problems);
        assert!(log.source.contains("TheIsland"));
        assert!(log.shown.is_empty());
        log.put_away();
        assert!(!log.is_open());
        fresh(&mut log, path.clone());
        assert!(log.level == LevelFilter::Problems);
        assert!(log.source.contains("TheIsland"));
        assert!(log.shown.is_empty());
        fresh(&mut log, path.with_file_name("other.log"));
        assert!(!log.has_tag_filter());
        assert_eq!(log.search, "backup");
        assert_eq!(log.shown, [0]);
    }

    #[test]
    fn a_missing_log_says_so() {
        let mut log = LogView::default();
        log.load(std::env::temp_dir().join("hub-no-such-log.log"));
        assert!(log.is_open() && !log.problem.is_empty() && log.shown.is_empty());
    }

    #[test]
    fn a_large_file_shows_whole_lines_from_its_end() {
        let dir = crate::paths::own_dir("logview-big");
        let path = dir.0.join("big.log");
        let line = "0123456789012345678901234567890\n";
        std::fs::write(&path, line.repeat((MOST_READ as usize / line.len()) + 10)).unwrap();
        let (text, cut) = read_end(&path, MOST_READ).unwrap();
        assert!(cut && text.len() as u64 <= MOST_READ);
        assert!(text.starts_with("0123"));
    }

    #[test]
    fn a_line_without_a_header_follows_the_entry_above_it() {
        let mut log = view("2026-11-20 01:37:13 [Info][app] fine\n2026-11-20 01:37:14 [Error][app] Something went wrong: panicked at src\\x.rs:1:2:\nthe message itself\n2026-11-20 01:37:15 [Info][app] fine\n");
        log.level = LevelFilter::Only(LogLevel::Error);
        log.apply();
        assert_eq!(log.shown, [1, 2], "the line under the panic header went missing");
        log.level = LevelFilter::All;
        log.source = ["app".to_string()].into();
        log.apply();
        assert_eq!(log.shown, [0, 1, 2, 3]);
    }

    #[test]
    fn info_and_above_hides_debug_and_sources_combine() {
        let mut log = view("2026-11-20 01:37:13 [Debug][frames] a\n2026-11-20 01:37:14 [Info][One] b\n2026-11-20 01:37:15 [Warning][Two] c\n2026-11-20 01:37:16 [Info][Three] d\n");
        log.level = LevelFilter::NotDebug;
        log.apply();
        assert_eq!(log.shown, [1, 2, 3]);
        log.source = ["One".to_string(), "Two".to_string()].into();
        log.apply();
        assert_eq!(log.shown, [1, 2]);
    }

    #[test]
    fn a_server_name_with_a_bracket_stays_whole() {
        let names = vec!["[EU] Island".to_string(), "[EU] Center".to_string(), "Island".to_string()];
        let guard = crate::paths::own_dir("logview-names");
        let path = guard.0.join("test.log");
        std::fs::write(&path, "2026-11-20 01:37:13 [Info][[EU] Island] a\n2026-11-20 01:37:14 [Info][[EU] Center] b\n2026-11-20 01:37:15 [Info][Island] c\n2026-11-20 01:37:16 [Info][[EU] Gone] d\n").unwrap();
        let mut log = LogView::default();
        log.load_with_names(path, names);
        assert_eq!(log.sources, ["Island", "[EU", "[EU] Center", "[EU] Island"]);
        log.source = ["[EU] Island".to_string()].into();
        log.apply();
        assert_eq!(log.shown, [0]);
    }

    #[test]
    fn a_utf16_log_reads_as_text_whole_or_cut() {
        let guard = crate::paths::own_dir("logview-wide");
        let wide = |text: &str| -> Vec<u8> {
            [0xFF, 0xFE]
                .into_iter()
                .chain(text.encode_utf16().flat_map(u16::to_le_bytes))
                .collect()
        };
        let path = guard.0.join("wide.log");
        std::fs::write(&path, wide("hello\r\nworld\r\n")).unwrap();
        assert_eq!(read_end(&path, MOST_READ).unwrap(), ("hello\r\nworld\r\n".to_string(), false));
        std::fs::write(&path, wide(&"0123456789\n".repeat(20))).unwrap();
        let (text, cut) = read_end(&path, 101).unwrap();
        assert!(
            cut && text.starts_with("0123456789\n") && text.len() <= 51 && !text.contains('\0'),
            "{text:?}"
        );
    }

    #[test]
    fn a_long_line_is_marked_where_it_was_cut() {
        assert_eq!(drawn("short"), "short");
        let long = "é".repeat(MOST_DRAWN);
        let shown = drawn(&long);
        assert!(shown.ends_with('…') && shown.len() <= MOST_DRAWN + '…'.len_utf8());
        // The tab draws it that way: the page's own line is cut and marked.
        let ctx = egui::Context::default();
        super::super::theme::apply(&ctx);
        let mut app = crate::ui::tests::test_app(&ctx);
        let mut log = view(&format!("2026-11-20 01:37:13 [Info][app] {}\n", "x".repeat(MOST_DRAWN * 2)));
        std::mem::swap(&mut app.logs, &mut log);
        let screen = egui::vec2(1000.0, 600.0);
        let frame = crate::ui::tests::draw_headless(&ctx, screen, Vec::new(), &mut |ui| app.log_viewer_tab(ui));
        assert!(
            frame.text.contains('…'),
            "a line over {MOST_DRAWN} bytes shows no mark that it was cut"
        );
        assert!(!frame.text.contains(&"x".repeat(MOST_DRAWN + 100)), "the whole line was laid out");
    }

    #[test]
    fn search_ignores_case_without_copying_the_line() {
        assert!(contains_ignore_case("Backup FAILED at 3", "failed"));
        assert!(!contains_ignore_case("Backup", "backups"));
        assert!(contains_ignore_case("", ""));
        assert!(contains_ignore_case("Zażółć", "zażółć"), "a term that is not ASCII still matches");
        // Typing in the search runs through every line of an 8 MiB log: one allocation per line is the stall.
        let text: String = (0..5000)
            .map(|n| format!("2026-11-20 01:37:13 [Info][app] Backup finished number {n}\n"))
            .collect();
        let mut log = view(&text);
        log.search = "  FINISHED NUMBER 4999".into();
        let before = crate::ui::tests::allocations_now();
        log.apply();
        let made = crate::ui::tests::allocations_now() - before;
        assert_eq!(log.shown, [4999]);
        assert!(made < 100, "searching 5000 lines made {made} allocations");
    }

    #[test]
    fn the_watcher_is_slower_with_software_drawing_and_is_not_started_with_the_frame_log_on() {
        assert_eq!(follow_every_for(false), FOLLOW_EVERY);
        assert_eq!(follow_every_for(true), Duration::from_secs(10));
        let dir = crate::paths::own_dir("logview-adopt");
        let path = dir.0.join("a.log");
        std::fs::write(&path, "one\n").unwrap();
        let ctx = egui::Context::default();
        let every = Duration::from_millis(100);
        let mut log = LogView::default();
        log.adopt_with(&ctx, path.clone(), read_loaded(&path, Vec::new()), true, every);
        assert!(
            log.follow.is_none() && log.lines.len() == 1,
            "with the frame log on the log is shown but not followed"
        );
        log.adopt_with(&ctx, path.clone(), read_loaded(&path, Vec::new()), false, every);
        assert!(log.follow.is_some(), "without it the log is followed");
    }

    #[test]
    fn the_open_log_follows_its_file_and_the_watcher_does_the_reading() {
        let guard = crate::paths::own_dir("logview-follow");
        let path = guard.0.join("follow.log");
        std::fs::write(&path, "one\n").unwrap();
        let ctx = egui::Context::default();
        super::super::theme::apply(&ctx);
        let mut app = crate::ui::tests::test_app(&ctx);
        app.logs.start_load(&ctx, path.clone(), Vec::new());
        let screen = egui::vec2(1000.0, 600.0);
        let lines = |app: &mut App| {
            crate::ui::tests::draw_headless(&ctx, screen, Vec::new(), &mut |ui| app.log_viewer_tab(ui));
            app.logs.lines.len()
        };
        let start = std::time::Instant::now();
        while lines(&mut app) == 0 && start.elapsed() < std::time::Duration::from_secs(5) {
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        assert_eq!(app.logs.lines.len(), 1, "the log was never read");
        std::thread::sleep(std::time::Duration::from_millis(150));
        assert_eq!(lines(&mut app), 1, "nothing changed, so nothing is read again");
        std::fs::write(&path, "one\ntwo\n").unwrap();
        while lines(&mut app) < 2 && start.elapsed() < std::time::Duration::from_secs(5) {
            assert!(app.logs.loading.is_none(), "the interface thread started a read of its own");
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        let now = app.logs.lines.len();
        assert_eq!(now, 2, "the new line was not shown");
    }

    #[test]
    fn server_log_folders_skips_empty_folders_and_take_loaded_handles_disconnect() {
        let ctx = egui::Context::default();
        let mut app = crate::ui::tests::test_app(&ctx);
        app.engine.config().servers[0].folder = "   ".into();
        app.engine.config().servers[1].folder = "/srv/ark".into();
        let folders = app.server_log_folders();
        assert_eq!(folders.len(), 1);
        assert_eq!(folders[0].0, app.engine.config().servers[1].name);

        let (tx, rx) = std::sync::mpsc::channel();
        drop(tx);
        app.logs.loading = Some((PathBuf::from("gone.log"), rx));
        app.logs.take_loaded(&ctx);
        assert!(app.logs.loading.is_none());
        assert!(!app.logs.problem.is_empty());
    }
}
