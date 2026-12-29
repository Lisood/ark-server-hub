//! Talk to the server: live output, chat, stored logs and commands.
use super::client::Act;
use super::theme::*;
use super::App;
use crate::checks::RunLog;
use crate::engine::{app_log_path, State};
use eframe::egui::text_selection::LabelSelectionState;
use eframe::egui::{self, RichText, Ui};
use std::collections::{HashMap, VecDeque};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::time::{Duration, Instant, SystemTime};

const QUICK: [(&str, &str); 6] = [
    ("Save world", "SaveWorld"),
    ("List players", "ListPlayers"),
    ("Destroy wild dinos", "DestroyWildDinos"),
    ("Chat log", "GetChat"),
    ("Day", "SetTimeOfDay 08:00"),
    ("Night", "SetTimeOfDay 21:00"),
];
const MAX_LOG_BYTES: u64 = 2 * 1024 * 1024;
/// The most characters of one line that are laid out. A log can hold a line near the size of the whole tail,
/// and laying that out would stall a drawing that has no graphics card to help.
const MAX_LINE_CHARS: usize = 4000;
const LOG_LIST_REFRESH: Duration = Duration::from_secs(5);
const OUTPUT_TEXT_SIZE: f32 = scale::CODE;
const OUTPUT_LINE_GAP: f32 = 2.0;
/// Commands Up and Down can bring back.
const HISTORY_KEPT: usize = 100;

#[derive(Default)]
pub struct ConsoleState {
    /// Whose console this is, by the server's `endpoint`. Indexes move when a server is removed, and profiles can share a folder.
    endpoint: String,
    pub(super) command: String,
    history: Vec<String>,
    position: Option<usize>,
    /// What was typed before Up went into the history, so Down can bring it back.
    draft: String,
    /// A log search should never hide incoming chat or the response to a command.
    filters: [String; 3],
    output: OutputLines,
    log_text: String,
    /// The start of the log was left out because it is large.
    log_cut: bool,
    /// Why the log could not be read, shown in place of its text.
    log_problem: String,
    log_name: String,
    log_path: Option<PathBuf>,
    pub(super) say: String,
    /// Where the lines matching the filter sit in `log_text`, rebuilt only when either changes.
    log_lines: Vec<Range<usize>>,
    shown: (String, String),
    log_list: Vec<PathBuf>,
    /// Invalidate the picker immediately if the install folder changes on the same profile.
    listed_dir: Option<PathBuf>,
    log_list_at: Option<Instant>,
    /// The folder listing being read off the interface thread, with the log looked for, if one was: None is none there.
    log_list_pending: Option<mpsc::Receiver<LogListing>>,
    /// The run whose log is to be opened once the listing finds it. No run is the newest log.
    wanted_log: Option<Option<RunLog>>,
    /// Nothing was found for it.
    log_missing: Option<&'static str>,
    /// How often a log was opened for someone, so each time it shows its end. Kept from server to server.
    logs_opened: u32,
    /// Where that listing is read. Kept from server to server.
    log_lister: crate::background::Background,
    /// The log being read off the interface thread. Choosing another log replaces it, so an old read is never shown.
    log_loading: Option<mpsc::Receiver<std::io::Result<(String, bool)>>>,
}

/// The lines of an output that pass the filter, by their place in it, and the height each is taken to have.
#[derive(Default)]
struct OutputLines {
    /// What they were worked out from: the lines' own number and how many there were, and the rest as `refresh` has it.
    of: (u64, usize, bool, bool, u32, u32),
    filter: String,
    shown: Vec<usize>,
    heights: Vec<f32>,
}

impl OutputLines {
    /// Works them out again when anything they depend on has changed, and says whether it did.
    #[allow(clippy::too_many_arguments)]
    fn refresh(&mut self, lines: &VecDeque<String>, at: u64, chat: bool, stamps: bool, filter: &str, per_row: f32, row: f32) -> bool {
        let of = (at, lines.len(), chat, stamps, per_row.to_bits(), row.to_bits());
        if self.of == of && self.filter == filter {
            return false;
        }
        (self.of, self.filter) = (of, filter.to_string());
        self.shown = (0..lines.len())
            .filter(|i| super::log_viewer::contains_ignore_case(line_text(&lines[*i], stamps), filter))
            .collect();
        self.heights = self
            .shown
            .iter()
            .map(|i| {
                (line_text(&lines[*i], stamps).chars().take(MAX_LINE_CHARS + 3).count() as f32 / per_row)
                    .ceil()
                    .max(1.0)
                    * row
                    + OUTPUT_LINE_GAP
            })
            .collect();
        true
    }
}

/// A line as the output shows it.
fn line_text(line: &str, stamps: bool) -> &str {
    if stamps {
        line
    } else {
        without_time(line)
    }
}

impl ConsoleState {
    /// Puts this console away and brings back the one for `endpoint`. Log text is left behind, as it can be megabytes.
    pub(super) fn switch_to(&mut self, endpoint: String, kept: &mut HashMap<String, ConsoleState>) {
        let log_lister = std::mem::take(&mut self.log_lister);
        let logs_opened = self.logs_opened;
        let old = std::mem::take(self);
        if !old.endpoint.is_empty() {
            let later = Self {
                command: old.command,
                history: old.history,
                position: old.position,
                draft: old.draft,
                filters: old.filters,
                say: old.say,
                ..Default::default()
            };
            kept.insert(old.endpoint, later);
        }
        *self = kept.remove(&endpoint).unwrap_or_default();
        self.endpoint = endpoint;
        self.log_lister = log_lister;
        self.logs_opened = logs_opened;
    }

    pub(super) fn is_of(&self, endpoint: &str) -> bool {
        self.endpoint == endpoint
    }

    /// Has the Log files tab find and open the log of `run`, or the newest one.
    pub(super) fn want_log(&mut self, run: Option<RunLog>) {
        self.put_log_away();
        // A listing under way wasn't told to look for it.
        (self.log_list_pending, self.log_list_at, self.log_missing) = Default::default();
        self.filters[2].clear();
        self.wanted_log = Some(run);
    }

    /// Drops the log file on screen once the Console page is left, as it can be megabytes.
    pub(super) fn put_log_away(&mut self) -> bool {
        if self.log_name.is_empty() && self.log_text.capacity() == 0 {
            return false;
        }
        (
            self.log_text,
            self.log_lines,
            self.log_name,
            self.log_path,
            self.shown,
            self.log_loading,
        ) = Default::default();
        (self.log_cut, self.log_problem) = Default::default();
        true
    }

    /// Up and Down through the commands sent before. The text being typed is kept for Down to bring back.
    fn browse(&mut self, up: bool) {
        let count = self.history.len();
        if up && count > 0 {
            if self.position.is_none() {
                self.draft = std::mem::take(&mut self.command);
            }
            let at = self.position.map_or(count - 1, |p| p.saturating_sub(1));
            self.position = Some(at);
            self.command = self.history[at].clone();
        } else if !up && self.position.is_some() {
            self.position = self.position.map(|p| p + 1).filter(|p| *p < count);
            self.command = self
                .position
                .map_or_else(|| std::mem::take(&mut self.draft), |p| self.history[p].clone());
        }
    }

    /// Starts reading the end of the log at `path` on another thread. The old text stays on screen for a refresh of
    /// the same log, and goes for a different one. Whatever was being read before is dropped.
    fn load_log(&mut self, ctx: &egui::Context, name: String, path: PathBuf) {
        if self.log_path.as_ref() != Some(&path) {
            self.log_text.clear();
            self.log_lines.clear();
            (self.log_cut, self.log_problem) = Default::default();
            self.shown.0.clear();
        }
        let (sender, receiver) = mpsc::channel();
        self.log_loading = Some(receiver);
        self.log_name = name;
        self.log_path = Some(path.clone());
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let _ = sender.send(super::log_viewer::read_end(&path, MAX_LOG_BYTES));
            ctx.request_repaint();
        });
    }

    /// Keeps a sent command for Up and Down, dropping the oldest so days of typing can't grow it for ever.
    fn remember(&mut self, command: String) {
        // Consecutive repeats are kept once.
        if self.history.last() == Some(&command) {
            return;
        }
        if self.history.len() >= HISTORY_KEPT {
            self.history.remove(0);
        }
        self.history.push(command);
    }
}

/// What's left of `text` after a fixed pattern, where 0 stands for any digit.
fn after_shape<'a>(text: &'a str, shape: &str) -> Option<&'a str> {
    let head = text.get(..shape.len())?;
    head.bytes()
        .zip(shape.bytes())
        .all(|(t, s)| if s == b'0' { t.is_ascii_digit() } else { t == s })
        .then(|| &text[shape.len()..])
}

/// A console line without this app's clock, the game's stamp or its frame number.
fn without_time(line: &str) -> &str {
    let line = after_shape(line, "[00:00:00] ")
        .or_else(|| after_shape(line, "[00:00] "))
        .unwrap_or(line);
    let line = line.trim_start_matches('\u{feff}');
    let Some(rest) = after_shape(line.trim_start(), "[0000.00.00-00.00.00:000]") else {
        return line;
    };
    let frame = rest.strip_prefix('[').and_then(|r| r.split_once(']')).filter(|(n, _)| {
        let digits = n.trim_start();
        !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit())
    });
    frame.map_or(rest, |(_, text)| text)
}

/// A line cut to `MAX_LINE_CHARS` characters, at a character boundary, with dots where it was cut.
fn clipped(line: &str) -> std::borrow::Cow<'_, str> {
    // A line with fewer bytes than the limit can't have more characters, so most need no counting.
    if line.len() <= MAX_LINE_CHARS {
        return line.into();
    }
    match line.char_indices().nth(MAX_LINE_CHARS) {
        Some((end, _)) => format!("{}...", &line[..end]).into(),
        None => line.into(),
    }
}

/// Which lines reach the part of the list on screen, and the space above and below them.
fn visible_lines(heights: &[f32], top: f32, bottom: f32) -> (Range<usize>, f32, f32) {
    let mut y = 0.0;
    let (mut first, mut above) = (heights.len(), 0.0);
    let mut last = heights.len();
    for (line, height) in heights.iter().enumerate() {
        if first == heights.len() && y + height > top {
            (first, above) = (line, y);
        }
        y += height;
        if y >= bottom {
            last = line + 1;
            break;
        }
    }
    let below: f32 = heights[last..].iter().sum();
    (first.min(last)..last, above, below)
}

/// A folder's logs for the picker, and the one looked for.
type LogListing = (Vec<PathBuf>, Option<Option<PathBuf>>);
type DatedLog = (Option<SystemTime>, PathBuf);
type DatedLogs = Vec<DatedLog>;

/// How far a file's time may lie outside its run, as some drives keep it to two seconds.
const FILE_TIME_SLACK: i64 = 2000;

fn millis(at: SystemTime) -> i64 {
    chrono::DateTime::<chrono::Local>::from(at).timestamp_millis()
}

/// The files in `logs` and its Archive for the picker, newest first, and the log of the `wanted` run with a crash log
/// of the same run right after it.
fn list_logs(logs: &Path, wanted: Option<&Option<RunLog>>) -> LogListing {
    let live = log_files(logs);
    let archive = log_files(&logs.join("Archive"));
    let is = |path: &Path, extension: &str| path.extension().is_some_and(|ext| ext.eq_ignore_ascii_case(extension));
    let within = |at: &Option<SystemTime>, run: &RunLog| {
        at.is_some_and(|at| (run.from.saturating_sub(FILE_TIME_SLACK)..=run.to.saturating_add(FILE_TIME_SLACK)).contains(&millis(at)))
    };
    let all = || live.iter().chain(&archive);
    let newest = |of: &dyn Fn(&DatedLog) -> bool| all().filter(|file| of(file)).max_by_key(|(at, _)| *at);
    // The game's own logs are named after the game, and the archive adds the time of the rename.
    let named = |path: &Path, name: &str| {
        let stem = path.file_stem().unwrap_or_default().to_string_lossy();
        is(path, "log")
            && match name {
                "" => stem.starts_with("ShooterGame"),
                name => stem
                    .strip_prefix(name)
                    .is_some_and(|rest| rest.is_empty() || rest.starts_with("-backup-")),
            }
    };
    let found = wanted.map(|run| match run {
        Some(run) => newest(&|(at, path)| named(path, &run.file) && within(at, run)),
        None => newest(&|(_, path)| named(path, "")),
    });
    let crash = found.flatten().and_then(|_| {
        let run = wanted?.as_ref().filter(|run| run.to < i64::MAX)?;
        newest(&|(at, path)| is(path, "crashstack") && within(at, run))
    });
    let mut files: Vec<PathBuf> = live.iter().chain(archive.iter().take(10)).map(|(_, path)| path.clone()).collect();
    if let Some((_, log)) = found.flatten() {
        let with = [Some(log), crash.map(|(_, path)| path)];
        files.retain(|path| !with.contains(&Some(path)));
        files.splice(0..0, with.into_iter().flatten().cloned());
    }
    files.push(app_log_path());
    let found = found.map(|found| found.map(|(_, path)| path.clone()));
    (files, found)
}

fn log_files(dir: &Path) -> DatedLogs {
    let mut files: Vec<_> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| {
            let path = entry.path();
            let ext = path.extension()?.to_str()?;
            if !(ext.eq_ignore_ascii_case("log") || ext.eq_ignore_ascii_case("crashstack")) {
                return None;
            }
            // Read each timestamp once, from the directory entry where possible. Comparing paths
            // by calling metadata in the comparator makes large network folders especially slow.
            let metadata = entry.metadata().ok();
            if metadata.as_ref().is_some_and(|m| m.is_dir()) {
                return None;
            }
            Some((metadata.and_then(|m| m.modified().ok()), path))
        })
        .collect();
    files.sort_unstable_by(|(a, p), (b, q)| b.cmp(a).then_with(|| p.cmp(q)));
    files
}

impl App {
    /// `stamps` is read by the caller, as the settings are never locked while holding the live state.
    fn output(&mut self, ui: &mut Ui, index: usize, height: f32, chat: bool, stamps: bool) {
        let height = height.max(80.0);
        // Ignore surrounding whitespace and case when filtering output.
        let filter = self.console.filters[usize::from(chat)].trim().to_lowercase();
        egui::Frame::new().fill(INPUT).corner_radius(10).inner_margin(10).show(ui, |ui| {
            // Each server's output and chat keep their own place, and opening the page goes back to the
            // newest line.
            let salt = ("output", index, chat);
            let id = ui.make_persistent_id(salt);
            let pass = ui.ctx().cumulative_pass_nr();
            ui.ctx().data_mut(|d| {
                let shown_last_pass = d.get_temp::<u64>(id.with("drawn")).is_some_and(|last| last + 1 >= pass);
                d.insert_temp(id.with("drawn"), pass);
                if !shown_last_pass {
                    d.remove::<egui::scroll_area::State>(id);
                }
            });
            egui::ScrollArea::vertical()
                .id_salt(salt)
                .max_height(height)
                .stick_to_bottom(true)
                .auto_shrink(false)
                .show_viewport(ui, |ui, viewport| {
                    // A selection can run past the screen, so while there is one every line stays in place.
                    // Only a press that began in the output counts, or clicking Send would lay out the whole log and
                    // make the lines above the view jump from their estimated heights to their real ones.
                    let view = ui.clip_rect();
                    let selecting = ui.input(|i| i.pointer.primary_down() && i.pointer.press_origin().is_some_and(|at| view.contains(at)))
                        || ui
                            .ctx()
                            .with_plugin(|state: &mut LabelSelectionState| state.has_selection())
                            .unwrap_or(false);
                    // Laying out every line costs tens of megabytes, so the rest get an estimated height.
                    let font = egui::FontId::monospace(OUTPUT_TEXT_SIZE);
                    let (glyph, row) = ui.ctx().fonts_mut(|fonts| (fonts.glyph_width(&font, 'M'), fonts.row_height(&font)));
                    let per_row = (ui.available_width() / glyph.max(1.0)).max(1.0);
                    // The live state is locked only to copy out what is drawn, never while drawing.
                    let (empty, nothing_matches, drawn, first, above, below) = {
                        let live = self.engine.live();
                        let Some(entry) = live.get(index) else { return };
                        let (lines, at) = if chat {
                            (&entry.chat, entry.lines_at[1])
                        } else {
                            (&entry.log, entry.lines_at[0])
                        };
                        let empty = lines.is_empty().then(|| match (chat, entry.state == State::Stopped) {
                            (true, _) if self.on_client() => {
                                "Incoming chat is only shown on the host. Use Chat log in Live output to request recent messages."
                            }
                            (true, true) => "Chat shows here once the server is running.",
                            (true, false) => "No chat yet. Messages players send show here.",
                            (false, true) => "Start the server to see its output here.",
                            (false, false) => "Waiting for the server's first lines.",
                        });
                        let output = &mut self.console.output;
                        output.refresh(lines, at, chat, stamps, &filter, per_row, row);
                        let shown = &output.shown;
                        let drawn = |shown: &[usize]| {
                            shown
                                .iter()
                                .map(|i| clipped(line_text(&lines[*i], stamps)).into_owned())
                                .collect::<Vec<String>>()
                        };
                        let nothing_matches = shown.is_empty() && !lines.is_empty();
                        if selecting {
                            (empty, nothing_matches, drawn(shown), 0, 0.0, 0.0)
                        } else {
                            let (range, above, below) = visible_lines(&output.heights, viewport.min.y, viewport.max.y);
                            (empty, nothing_matches, drawn(&shown[range.clone()]), range.start, above, below)
                        }
                    };
                    if let Some(empty) = empty {
                        card_title(ui, if chat { "Player chat" } else { "Live server output" });
                        ui.label(RichText::new(empty).color(MUTED));
                        if chat {
                            ui.label(RichText::new("Say posts in chat. Broadcast puts a notice on every player's screen.").color(MUTED));
                        }
                        ui.horizontal_wrapped(|ui| {
                            if chat && icon_button(ui, icon::PEOPLE, "View players", Look::Plain).clicked() {
                                self.open_page(super::Page::Players);
                            }
                            if !self.on_client() && icon_button(ui, icon::FOLDER, "Browse log files", Look::Plain).clicked() {
                                self.tab = 2;
                            }
                        });
                    }
                    ui.spacing_mut().item_spacing.y = OUTPUT_LINE_GAP;
                    if nothing_matches {
                        ui.label(RichText::new("Nothing matches this filter.").color(MUTED));
                    }
                    ui.add_space(above);
                    // A line keeps its id whether or not the lines above it are drawn, as a selection is held by id and
                    // the press that starts one is matched to the line that was under it on the last frame.
                    ui.skip_ahead_auto_ids(first);
                    for line in &drawn {
                        ui.add(egui::Label::new(RichText::new(line.as_str()).monospace().size(OUTPUT_TEXT_SIZE)).wrap());
                    }
                    ui.add_space(below);
                });
        });
    }

    fn time_stamps(&self, index: usize) -> bool {
        self.engine.config().servers.get(index).is_none_or(|s| s.console_timestamps)
    }

    pub(super) fn local_console_problem(&self, index: usize) -> Option<&'static str> {
        if self.on_client() {
            return None;
        }
        let live = self.engine.live();
        let binds = live.get(index)?.active_binds()?;
        if !binds.rcon_enabled {
            Some("Console access is off for this run. Enable it in Launch options and restart the server.")
        } else if binds.guessed {
            Some("The console address could not be verified. Restart the server from this app.")
        } else {
            None
        }
    }

    /// Why the console can't be used yet, for greyed buttons and the empty boxes.
    fn console_refusal(&self, index: usize) -> Option<String> {
        match self.engine.state_of(index) {
            Some(State::Running) => self
                .local_console_problem(index)
                .map(str::to_owned)
                .or_else(|| self.client_why("rcon")),
            Some(State::Starting) => Some("Wait for it to finish starting".into()),
            _ => Some("Start the server first".into()),
        }
    }

    /// Sends a console command: here through this PC's own console, on a host's screens as that host's RCON.
    fn send_console(&mut self, index: usize, command: String) {
        if !self.client_act(Some(index), Act::Rcon(command.clone())) {
            self.engine.send_command(index, command);
        }
    }

    fn command_line(&mut self, ui: &mut Ui, index: usize) {
        let refusal = self.console_refusal(index);
        let running = refusal.is_none();
        let why = refusal.as_deref().unwrap_or_default();
        ui.horizontal_wrapped(|ui| {
            for (label, command) in QUICK {
                if ui
                    .add_enabled(running, egui::Button::new(label))
                    .on_disabled_hover_text(why)
                    .clicked()
                {
                    if command == "DestroyWildDinos" {
                        if let Some(server) = self.engine.server(index) {
                            self.dialog = Some(super::dialogs::Dialog::ConfirmDinoWipe {
                                index,
                                endpoint: server.endpoint,
                            });
                        }
                    } else if command == "SaveWorld" {
                        if !self.client_act(Some(index), Act::SaveWorld) {
                            self.engine.save_world(index);
                        }
                    } else {
                        self.send_console(index, command.to_string());
                    }
                }
            }
            let saved = self.engine.config().rcon_commands.clone();
            for command in saved {
                let button = ui
                    .add_enabled(running, egui::Button::new(command.as_str()))
                    .on_hover_text("Click to send. Right click to add to it first.")
                    .on_disabled_hover_text(why);
                if button.secondary_clicked() {
                    self.console.command.clone_from(&command);
                    self.console.position = None;
                }
                if button.clicked() {
                    self.send_console(index, command);
                }
            }
        });
        ui.horizontal(|ui| {
            let hint = if running {
                "Type a command, Up and Down for earlier ones"
            } else {
                why
            };
            let input = ui.add_enabled(
                running,
                egui::TextEdit::singleline(&mut self.console.command)
                    .hint_text(hint)
                    .desired_width((ui.available_width() - 98.0).max(80.0)),
            );
            if input.changed() {
                self.console.position = None;
            }
            if input.has_focus() {
                let (up, down) = ui.input(|i| (i.key_pressed(egui::Key::ArrowUp), i.key_pressed(egui::Key::ArrowDown)));
                if up || down {
                    self.console.browse(up);
                }
            }
            let enter = input.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
            let can_send = running && !self.console.command.trim().is_empty();
            let send =
                ActionIcon::Send
                    .button(ui, can_send, "Send")
                    .on_disabled_hover_text(if running { "Type a command first" } else { why });
            if can_send && (send.clicked() || enter) {
                let command = std::mem::take(&mut self.console.command);
                self.console.remember(command.clone());
                self.console.position = None;
                self.send_console(index, command);
                input.request_focus();
            }
        });
        letters_note(ui, &[self.console.command.as_str()]);
    }

    fn chat_line(&mut self, ui: &mut Ui, index: usize) {
        let refusal = self.console_refusal(index);
        let running = refusal.is_none();
        let why = refusal.as_deref().unwrap_or_default();
        ui.horizontal(|ui| {
            let hint = if running { "Message all players" } else { why };
            let input = ui.add_enabled(
                running,
                egui::TextEdit::singleline(&mut self.console.say)
                    .hint_text(hint)
                    .desired_width((ui.available_width() - 222.0).max(80.0)),
            );
            let enter = input.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
            let text = self.console.say.trim().to_string();
            let why = if running { "Type a message first" } else { why };
            if (icon_button_if(ui, running && !text.is_empty(), icon::MESSAGES, "Say", Look::Plain)
                .on_hover_text("Shows in the chat box")
                .on_disabled_hover_text(why)
                .clicked()
                || enter)
                && running
                && !text.is_empty()
            {
                self.send_console(index, format!("ServerChat {text}"));
                self.console.say.clear();
                input.request_focus();
            }
            if ActionIcon::Broadcast
                .button(ui, running && !text.is_empty(), "Broadcast")
                .on_hover_text("Shows across every player's screen")
                .on_disabled_hover_text(why)
                .clicked()
            {
                if let Some(server) = self.engine.server(index) {
                    self.send_console(index, crate::launch::broadcast(&server, &text));
                }
                self.console.say.clear();
            }
        });
        letters_note(ui, &[self.console.say.as_str()]);
    }

    fn logs_tab(&mut self, ui: &mut Ui, index: usize) {
        let Some(server) = self.engine.server(index) else { return };
        let logs = (!server.folder.trim().is_empty()).then(|| server.logs_dir());
        if self.console.listed_dir != logs {
            self.console.log_list_pending = None;
            self.console.log_list_at = None;
            self.console.log_list.clear();
            self.console.listed_dir = logs.clone();
        }
        let archive = server.logs_dir().join("Archive");
        let file_name = |path: &Path| {
            let name = path.file_name().unwrap_or_default().to_string_lossy();
            if path.parent() == Some(archive.as_path()) {
                format!("Archive / {name}")
            } else {
                name.into_owned()
            }
        };
        if let Some(result) = self.console.log_list_pending.as_ref().map(mpsc::Receiver::try_recv) {
            match result {
                Ok((files, found)) => {
                    match found {
                        Some(Some(path)) => {
                            self.console.wanted_log = None;
                            self.console.logs_opened += 1;
                            self.console.load_log(ui.ctx(), file_name(&path), path);
                        }
                        Some(None) => {
                            self.console.log_missing = Some(match self.console.wanted_log.take().flatten() {
                                Some(run) if run.from > 0 => "No log file from that run was found.",
                                _ => "This server hasn't written a log yet.",
                            });
                        }
                        None => {}
                    }
                    self.console.log_list = files;
                    self.console.log_list_at = Some(Instant::now());
                    self.console.log_list_pending = None;
                }
                Err(mpsc::TryRecvError::Disconnected) => {
                    // Keep the previous choices and retry on the normal interval.
                    self.console.log_list_at = Some(Instant::now());
                    self.console.log_list_pending = None;
                    if self.console.log_list.is_empty() {
                        self.console.log_list.push(app_log_path());
                    }
                }
                Err(mpsc::TryRecvError::Empty) => {}
            }
        }
        if logs.is_none() {
            if self.console.wanted_log.take().is_some() {
                self.console.log_missing = Some("This server hasn't written a log yet.");
            }
            // Never search relative to the app's working directory for an unconfigured server.
            if self.console.log_list.is_empty() {
                self.console.log_list.push(app_log_path());
            }
        } else if self.console.log_list_pending.is_none() && self.console.log_list_at.is_none_or(|at| at.elapsed() > LOG_LIST_REFRESH) {
            // Read on another thread, so a slow drive never freezes the window.
            let (sender, receiver) = mpsc::channel();
            self.console.log_list_pending = Some(receiver);
            let logs = server.logs_dir();
            let ctx = ui.ctx().clone();
            let wanted = self.console.wanted_log.clone();
            self.console.log_lister.run(move |free| {
                let listing = list_logs(&logs, wanted.as_ref());
                drop(free);
                let _ = sender.send(listing);
                ctx.request_repaint();
            });
        }
        if let Some(read) = self.console.log_loading.as_ref().and_then(|rx| match rx.try_recv() {
            Ok(result) => Some(result),
            Err(mpsc::TryRecvError::Empty) => None,
            Err(mpsc::TryRecvError::Disconnected) => Some(Err(std::io::Error::other("Reading stopped. Try Refresh."))),
        }) {
            (self.console.log_text, self.console.log_cut, self.console.log_problem) = match read {
                Ok((text, cut)) => (text, cut, String::new()),
                Err(error) => (String::new(), false, format!("Could not read this log: {error}")),
            };
            self.console.log_loading = None;
            self.console.shown.0.clear();
        }
        let files = std::mem::take(&mut self.console.log_list);
        ui.horizontal_wrapped(|ui| {
            let controls = if self.console.log_name.is_empty() { 275.0 } else { 370.0 };
            let width = (ui.available_width() - controls).clamp(140.0, 440.0);
            egui::ComboBox::from_id_salt("logs")
                .width(width)
                .truncate()
                .selected_text(if self.console.log_name.is_empty() {
                    "Choose a log"
                } else {
                    &self.console.log_name
                })
                .show_ui(ui, |ui| {
                    if files.is_empty() {
                        busy_line(ui, "Finding log files…");
                    }
                    for path in &files {
                        let name = file_name(path);
                        if ui
                            .selectable_label(self.console.log_path.as_ref() == Some(path), name.as_str())
                            .on_hover_ui(|ui| {
                                ui.label(path.display().to_string());
                            })
                            .clicked()
                        {
                            self.console.load_log(ui.ctx(), name, path.clone());
                        }
                    }
                });
            if !self.console.log_name.is_empty()
                && icon_button_if(ui, self.console.log_loading.is_none(), icon::REFRESH, "Refresh", Look::Plain).clicked()
            {
                if let Some(path) = self.console.log_path.clone() {
                    let name = self.console.log_name.clone();
                    self.console.load_log(ui.ctx(), name, path);
                }
            }
            if icon_button(ui, icon::IMPORT, "Open a file...", Look::Plain).clicked() {
                let picker: super::dialogs::Picker = Box::new(|| {
                    super::theme::filtered(super::theme::picker(), &[("Log files", &["log"]), ("All files", &["*"])]).pick_file()
                });
                super::dialogs::start_pick(ui.ctx(), ("console-log-file", server.endpoint.clone()), picker);
            }
            if let Some(path) = super::dialogs::finished_pick(ui.ctx(), ("console-log-file", server.endpoint.clone())) {
                self.console.load_log(ui.ctx(), file_name(&path), path);
            }
            if let Some(path) = &logs {
                if icon_button(ui, icon::FOLDER, "Open logs folder", Look::Plain).clicked() {
                    self.open_folder(&path.to_string_lossy());
                }
            }
        });
        self.console.log_list = files;
        let filter = self.console.filters[2].trim().to_lowercase();
        let wanted = (self.console.log_name.clone(), filter.clone());
        if self.console.shown != wanted {
            let text = &self.console.log_text;
            let lines = text.lines().filter(|l| super::log_viewer::contains_ignore_case(l, &filter));
            let start_of = |line: &str| line.as_ptr() as usize - text.as_ptr() as usize;
            self.console.log_lines = lines.map(|line| start_of(line)..start_of(line) + line.len()).collect();
            self.console.shown = wanted;
        }
        let lines = &self.console.log_lines;
        if self.console.wanted_log.is_some() {
            busy_line(ui, "Finding the log…");
            return;
        }
        if self.console.log_name.is_empty() {
            if let Some(missing) = self.console.log_missing {
                ui.label(RichText::new(missing).color(WARN));
            }
            section(
                ui,
                "Read a saved log",
                "Choose a log above or open a file from another folder. You can filter its lines once it opens.",
                |ui| {
                    if logs.is_none() {
                        ui.label(RichText::new("Only the app log is listed until you choose a server install folder.").color(MUTED));
                    } else if self.console.log_list.len() == 1 && self.console.log_list_pending.is_none() {
                        ui.label(RichText::new("No server logs found yet. The app log is still available.").color(MUTED));
                    }
                    ui.horizontal_wrapped(|ui| {
                        if ui.button("Read app log").clicked() {
                            let path = app_log_path();
                            self.console.load_log(ui.ctx(), file_name(&path), path);
                        }
                        if logs.is_none() && ui.button("Open Overview").clicked() {
                            self.open_page(super::Page::Overview);
                        }
                    });
                },
            );
            return;
        } else if self.console.log_loading.is_some() && lines.is_empty() {
            ui.label(RichText::new(format!("{}: reading...", self.console.log_name)).color(MUTED));
        } else if !self.console.log_problem.is_empty() {
            ui.label(RichText::new(format!("{}: {}", self.console.log_name, self.console.log_problem)).color(WARN));
        } else {
            ui.horizontal_wrapped(|ui| {
                let status = if self.console.log_loading.is_some() {
                    "Refreshing…".to_owned()
                } else if self.console.log_text.is_empty() {
                    "This log is empty.".to_owned()
                } else if lines.is_empty() {
                    "Nothing matches this filter.".to_owned()
                } else {
                    plural(lines.len(), "line")
                };
                ui.label(RichText::new(format!("{}: {status}", self.console.log_name)).color(MUTED));
                if self.console.log_cut {
                    ui.label(RichText::new("Only the end of this large file is loaded.").color(WARN));
                }
            });
        }
        egui::Frame::new().fill(INPUT).corner_radius(10).inner_margin(10).show(ui, |ui| {
            // Only the visible rows are laid out, so a huge log stays quick. The rows are given the height a
            // line really takes, with no gap, as the list's height and what is in view are worked out from it.
            ui.spacing_mut().item_spacing.y = 0.0;
            let row = ui
                .ctx()
                .fonts_mut(|fonts| fonts.row_height(&egui::FontId::monospace(OUTPUT_TEXT_SIZE)));
            egui::ScrollArea::both()
                .id_salt(("console-log-body", &self.console.log_path, self.console.logs_opened))
                .auto_shrink(false)
                .stick_to_bottom(true)
                .show_rows(ui, row, lines.len(), |ui, rows| {
                    for line in &lines[rows] {
                        let line = &self.console.log_text[line.clone()];
                        ui.add(egui::Label::new(RichText::new(clipped(line)).monospace().size(OUTPUT_TEXT_SIZE)).extend());
                    }
                });
        });
    }

    pub(super) fn console_page(&mut self, ui: &mut Ui, index: usize) {
        marked_tabs(
            ui,
            &mut self.tab,
            &["Live output", "Chat", "Log files"],
            &[icon::CONSOLE, icon::MESSAGES, icon::LOGS],
        );
        let (down, has_lines) = {
            let live = self.engine.live();
            let Some(l) = live.get(index) else { return };
            (
                l.state == State::Running && l.console_down,
                if self.tab == 0 { !l.log.is_empty() } else { !l.chat.is_empty() },
            )
        };
        if self.tab == 2 && self.on_client() {
            if banner(
                ui,
                MUTED,
                "Log files stay on the host. View live output here to see the newest server lines.",
                Some("View live output"),
            ) {
                self.tab = 0;
            }
            return;
        }
        if self.tab == 2 && self.console.log_name.is_empty() {
            self.logs_tab(ui, index);
            return;
        }
        if let Some(why) = self.local_console_problem(index).filter(|_| self.tab < 2) {
            banner(ui, WARN, why, None);
        } else if self.tab < 2 && down {
            banner(ui, WARN, "The console isn't answering right now, so commands may not reach the server. This can happen during a save, and it clears by itself.", None);
        }
        let mut stamps = self.time_stamps(index);
        ui.horizontal_wrapped(|ui| {
            let tab = self.tab.min(2);
            let filter = &mut self.console.filters[tab];
            let width = (ui.available_width() - if tab < 2 { 350.0 } else { 120.0 }).clamp(125.0, 280.0);
            ui.add(
                search_field(filter)
                    .id(ui.make_persistent_id(("console-filter", &self.console.endpoint, tab)))
                    .hint_text(["Filter live output", "Filter chat", "Filter this log"][tab])
                    .desired_width(width),
            );
            if !filter.is_empty() && ui.button("Clear filter").clicked() {
                filter.clear();
            }
            if self.tab < 2
                && tick(ui, &mut stamps, "Time stamps")
                    .on_hover_text("Show the time at the start of each line")
                    .changed()
            {
                self.edit(index, |s| {
                    s.console_timestamps = stamps;
                    true
                });
            }
            // The host replaces its full log on each poll. Clearing this copy
            // would make the same lines reappear a few seconds later.
            if self.tab < 2
                && !self.on_client()
                && ui
                    .add_enabled(
                        has_lines,
                        egui::Button::new(if self.tab == 0 { "Clear output" } else { "Clear chat" }),
                    )
                    .on_hover_text("Clears this view. Saved log files are unchanged.")
                    .on_disabled_hover_text("There are no lines to clear")
                    .clicked()
            {
                if let Some(entry) = self.engine.live().get_mut(index) {
                    if self.tab == 0 {
                        entry.clear_log();
                    } else {
                        entry.clear_chat();
                    }
                }
            }
        });
        match self.tab {
            0 => {
                // Drawn first, so however much the buttons wrap, the box and Send stay on screen.
                egui::Panel::bottom("console-input")
                    .frame(egui::Frame::NONE)
                    .show_separator_line(false)
                    .show(ui, |ui| {
                        ui.add_space(8.0);
                        self.command_line(ui, index);
                    });
                self.output(ui, index, ui.available_height() - 20.0, false, stamps);
            }
            1 => {
                // The note below the box needs a line of its own.
                let below = if self.console.say.is_ascii() { 66.0 } else { 94.0 };
                self.output(ui, index, ui.available_height() - below, true, stamps);
                self.chat_line(ui, index);
            }
            _ => self.logs_tab(ui, index),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disabled_or_unverified_console_keeps_the_draft_for_the_next_run() {
        use crate::ui::tests::{draw_headless, test_app, TALL};
        let ctx = egui::Context::default();
        let mut app = test_app(&ctx);
        let mut binds = crate::launch::effective(&app.engine.server(0).unwrap());
        app.engine.live()[0].state = State::Running;
        app.console.say = "Welcome".into();
        for (enabled, guessed) in [(false, false), (true, true), (true, false)] {
            binds.rcon_enabled = enabled;
            binds.guessed = guessed;
            app.engine.live()[0].run_binds = Some(binds.clone());
            let disabled = !enabled || guessed;
            let commands = draw_headless(&ctx, TALL, vec![], &mut |ui| app.command_line(ui, 0));
            assert_eq!(commands.named("Save world").unwrap().2, disabled);
            let chat = draw_headless(&ctx, TALL, vec![], &mut |ui| app.chat_line(ui, 0));
            assert_eq!(chat.named("Say").unwrap().2, disabled);
            assert_eq!(chat.named("Broadcast").unwrap().2, disabled);
            assert_eq!(app.console.say, "Welcome");
        }
    }

    #[test]
    fn disconnected_host_keeps_command_and_chat_drafts_and_disables_sending() {
        use crate::remote_host::{SavedHost, Session};
        use crate::ui::tests::{draw_headless, test_app, TALL};
        let ctx = egui::Context::default();
        let mut app = test_app(&ctx);
        app.engine.live()[0].state = State::Running;
        let host = SavedHost::new("Box", "https://192.0.2.1:8443", "operator-key-fixture").unwrap();
        let (session, _commands) = Session::detached(host);
        app.client = Some(crate::ui::client::ClientLink::new(session));
        app.console.command = "ListPlayers".into();
        app.console.say = "Hello".into();
        let commands = draw_headless(&ctx, TALL, vec![], &mut |ui| app.command_line(ui, 0));
        assert!(commands.named("Save world").is_some_and(|node| node.2));
        let chat = draw_headless(&ctx, TALL, vec![], &mut |ui| app.chat_line(ui, 0));
        assert!(chat.named("Say").is_some_and(|node| node.2));
        assert_eq!(app.console.command, "ListPlayers");
        assert_eq!(app.console.say, "Hello");
    }

    #[test]
    fn an_unconfigured_server_offers_the_app_log_without_listing_relative_paths() {
        use crate::ui::tests::{draw_headless, test_app, TALL};
        let ctx = egui::Context::default();
        let mut app = test_app(&ctx);
        app.engine.config().servers[0].folder.clear();
        app.console.listed_dir = Some("old-folder".into());
        app.console.log_list.push("old.log".into());
        let drawn = draw_headless(&ctx, TALL, vec![], &mut |ui| app.logs_tab(ui, 0));
        assert!(drawn.named("Read app log").is_some());
        assert!(drawn.named("Open logs folder").is_none());
        assert!(app.console.log_list_pending.is_none());
        assert_eq!(app.console.log_list, vec![app_log_path()]);
    }

    #[test]
    fn a_stopped_log_reader_releases_refresh() {
        use crate::ui::tests::{draw_headless, test_app, TALL};
        let ctx = egui::Context::default();
        let mut app = test_app(&ctx);
        app.engine.config().servers[0].folder.clear();
        app.console.log_name = "last.log".into();
        app.console.log_path = Some("last.log".into());
        app.console.log_loading = Some(mpsc::channel().1);
        let drawn = draw_headless(&ctx, TALL, vec![], &mut |ui| app.logs_tab(ui, 0));
        assert!(app.console.log_loading.is_none());
        assert!(app.console.log_problem.contains("Reading stopped"));
        assert!(drawn.named("Refresh").is_some_and(|node| !node.2));
    }

    #[test]
    fn cached_ui312_the_kept_lines_show_as_working_them_out_afresh_would() {
        use crate::ui::tests::{draw_headless, test_app};
        let ctx = egui::Context::default();
        let mut app = test_app(&ctx);
        let (mut chat, mut stamps, mut index, mut width) = (false, true, 0, 700.0);
        let mut seen = Vec::new();
        for step in 0..12 {
            match step {
                1 => {
                    (0..60).for_each(|n| app.engine.live()[0].note(format!("[2026.11.06-12.00.01:123][  0]line {n} {}", "word ".repeat(n))))
                }
                2 => app.console.filters[0] = "LINE 1".into(),
                3 => stamps = false,
                4 => width = 420.0,
                5 => app.console.filters[0] = "nothing has this".into(),
                6 => app.console.filters[0].clear(),
                // The log rolls: as many lines as before, the oldest gone.
                7 => (0..2000).for_each(|n| app.engine.live()[0].note(format!("more {n}"))),
                8 => app.engine.live()[0].note("the newest line"),
                9 => {
                    app.console.filters[0] = "log search must not hide chat".into();
                    app.engine.live()[0].chat("Rex: hi".into());
                    chat = true;
                }
                10 => index = 1,
                11 => {
                    (chat, index) = (false, 0);
                    app.engine.live()[0].clear_log();
                }
                _ => {}
            }
            let frame = |app: &mut App| {
                draw_headless(&ctx, egui::vec2(width, 500.0), Vec::new(), &mut |ui| {
                    app.output(ui, index, 400.0, chat, stamps)
                })
            };
            // Past the frames the list takes to settle at its newest line.
            for _ in 0..4 {
                frame(&mut app);
            }
            let kept = frame(&mut app);
            app.console.output = OutputLines::default();
            let afresh = frame(&mut app);
            assert_eq!((&kept.text, &kept.nodes), (&afresh.text, &afresh.nodes), "step {step}");
            seen.push(kept.text);
        }
        assert!(
            seen[1].contains("line 59")
                && seen[2].contains("line 1")
                && !seen[2].contains("line 59")
                && seen[5].contains("Nothing matches")
        );
        assert!(
            seen[7].contains("more 1999")
                && seen[8].contains("the newest line")
                && seen[9].contains("Rex: hi")
                && seen[11].contains("Start the server")
        );
        // Nothing is worked out again until something changes.
        let lines: VecDeque<String> = (0..2000).map(|n| format!("[12:00:01] line {n}")).collect();
        let mut output = OutputLines::default();
        assert!(output.refresh(&lines, 7, false, true, "1", 80.0, 16.0));
        assert!(!output.refresh(&lines, 7, false, true, "1", 80.0, 16.0));
        assert!(
            output.refresh(&lines, 8, false, true, "1", 80.0, 16.0)
                && output.refresh(&lines, 8, false, true, "2", 80.0, 16.0)
                && output.refresh(&lines, 8, false, true, "2", 81.0, 16.0)
        );
    }

    #[test]
    fn time_stamps_come_off_without_touching_other_text() {
        let game = "[12:00:01] [2026.11.06-12.00.01:123][  0]Server: hello";
        assert_eq!(without_time(game), "Server: hello");
        assert_eq!(without_time("\u{feff}[2026.11.06-12.00.01:123]No frame"), "No frame");
        assert_eq!(without_time("[2026.11.06-12.00.01:123][tag]kept"), "[tag]kept");
        assert_eq!(without_time("[2026.11.06-12.00.01:123][ 12 ]kept"), "[ 12 ]kept");
        assert_eq!(without_time("\u{feff}plain"), "plain");
        assert_eq!(without_time("[12:00:01] > ListPlayers"), "> ListPlayers");
        assert_eq!(without_time("[12:00] Rex: hi"), "Rex: hi");
        assert_eq!(without_time("[not a time] text"), "[not a time] text");
        assert_eq!(without_time("[12:00:01] "), "");
        assert_eq!(without_time("[12:0é"), "[12:0é");
    }

    #[test]
    fn a_very_long_line_is_cut_at_a_character_boundary() {
        assert_eq!(clipped("short"), "short");
        let exact = "a".repeat(MAX_LINE_CHARS);
        assert_eq!(clipped(&exact), exact.as_str(), "a line at the limit is left whole");
        let long = format!("{exact}tail");
        assert_eq!(clipped(&long), format!("{exact}..."));
        // Two-byte characters, where the byte limit falls in the middle of one.
        let wide = "\u{e9}".repeat(MAX_LINE_CHARS + 500);
        let cut = clipped(&wide);
        assert_eq!(cut.chars().count(), MAX_LINE_CHARS + 3);
        assert!(cut.ends_with("\u{e9}..."));
        // Fewer characters than the limit but more bytes is not cut.
        let few = "\u{e9}".repeat(MAX_LINE_CHARS - 1);
        assert_eq!(clipped(&few), few.as_str());
        assert_eq!(clipped(""), "");
    }

    #[test]
    fn each_server_gets_its_own_console_back() {
        let mut kept = HashMap::new();
        let mut console = ConsoleState::default();
        console.switch_to("a".into(), &mut kept);
        console.command = "typed".into();
        console.filters = ["live".into(), "chat".into(), "log".into()];
        console.history.push("first".into());
        console.log_text = "a big log".into();
        console.switch_to("b".into(), &mut kept);
        assert!(console.command.is_empty() && console.history.is_empty());
        assert!(console.filters.iter().all(String::is_empty));
        console.switch_to("a".into(), &mut kept);
        assert_eq!((console.command.as_str(), console.history.len()), ("typed", 1));
        assert_eq!(console.filters, ["live", "chat", "log"]);
        assert!(console.log_text.is_empty(), "log text isn't kept");
        assert_eq!(console.endpoint, "a");
    }

    #[test]
    fn switching_servers_mid_history_preserves_the_unsent_command() {
        let mut kept = HashMap::new();
        let mut console = ConsoleState::default();
        console.switch_to("a".into(), &mut kept);
        console.remember("ListPlayers".into());
        console.command = "Broadcast restart in".into();
        console.browse(true);
        console.switch_to("b".into(), &mut kept);
        assert!(console.command.is_empty() && console.draft.is_empty());
        console.switch_to("a".into(), &mut kept);
        assert_eq!(console.command, "ListPlayers");
        console.browse(false);
        assert_eq!(console.command, "Broadcast restart in");
    }

    #[test]
    fn leaving_the_console_drops_the_open_log() {
        let mut console = ConsoleState {
            log_text: "x".repeat(1 << 20),
            log_name: "a.log".into(),
            log_lines: vec![0..1, 1..2],
            history: vec!["saveworld".into()],
            ..Default::default()
        };
        console.put_log_away();
        assert!(console.log_text.capacity() == 0 && console.log_lines.capacity() == 0 && console.log_name.is_empty());
        assert_eq!(console.history, ["saveworld"], "typed commands stay");
    }

    #[test]
    fn command_history_keeps_only_the_newest() {
        let mut console = ConsoleState::default();
        (0..HISTORY_KEPT * 10).for_each(|i| console.remember(i.to_string()));
        assert_eq!(console.history.len(), HISTORY_KEPT);
        assert_eq!(
            console.history.last().map(String::as_str),
            Some((HISTORY_KEPT * 10 - 1).to_string().as_str())
        );
        for command in ["saveworld", "saveworld", "listplayers", "saveworld"] {
            console.remember(command.into());
        }
        let newest: Vec<_> = console.history.iter().rev().take(3).map(String::as_str).collect();
        assert_eq!(
            newest,
            ["saveworld", "listplayers", "saveworld"],
            "only a repeat of the last command is skipped"
        );
    }

    #[test]
    fn up_and_down_give_back_what_was_being_typed() {
        let mut console = ConsoleState {
            history: vec!["one".into(), "two".into()],
            command: "half typed".into(),
            ..Default::default()
        };
        console.browse(false);
        assert_eq!(
            console.command, "half typed",
            "Down with nothing to go back to leaves the box alone"
        );
        console.browse(true);
        assert_eq!(console.command, "two");
        console.browse(true);
        assert_eq!(console.command, "one");
        console.browse(false);
        assert_eq!(console.command, "two");
        console.browse(false);
        assert_eq!((console.command.as_str(), console.position), ("half typed", None));
    }

    #[test]
    fn log_list_accepts_mixed_case_files_and_skips_folders() {
        let dir = crate::paths::own_dir("console-log-list");
        for name in ["old.LOG", "test.cRashStack", "settings.ini"] {
            std::fs::write(dir.0.join(name), b"sample").unwrap();
        }
        std::fs::create_dir(dir.0.join("folder.log")).unwrap();
        let files: Vec<_> = log_files(&dir.0).into_iter().map(|(_, path)| path).collect();
        assert_eq!(files.len(), 2);
        assert!(files.contains(&dir.0.join("old.LOG")));
        assert!(files.contains(&dir.0.join("test.cRashStack")));
    }

    #[test]
    fn a_runs_log_is_found_under_its_archived_name_and_never_another_runs() {
        let dir = crate::paths::own_dir("console-run-log");
        let archive = dir.0.join("Archive");
        std::fs::create_dir(&archive).unwrap();
        let write = |path: PathBuf, seconds: u64| {
            let file = std::fs::File::create(&path).unwrap();
            file.set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(seconds)).unwrap();
            path
        };
        let run = |from: i64, to: i64, file: &str| {
            Some(RunLog {
                from: from * 1000,
                to: to * 1000,
                file: file.into(),
            })
        };
        assert_eq!(list_logs(&dir.0, Some(&None)).1, Some(None), "it never wrote one");
        let live = write(dir.0.join("ShooterGame.log"), 9000);
        let twin = write(dir.0.join("ShooterGame_2.log"), 9500);
        write(dir.0.join("Other.log"), 9900);
        let crash = write(dir.0.join("Dump.crashstack"), 1999);
        let first = write(archive.join("ShooterGame-backup-2026.12.01-10.00.00.log"), 2000);
        for n in 0..12 {
            write(archive.join(format!("ShooterGame-backup-2026.12.02-10.00.{n:02}.log")), 3000 + n);
        }

        let found = |run: Option<RunLog>| list_logs(&dir.0, Some(&run)).1.unwrap();
        let (files, log) = list_logs(&dir.0, Some(&run(1000, 2001, "ShooterGame")));
        assert_eq!(log, Some(Some(first.clone())), "though older than the ten listed");
        assert_eq!(files[..2], [first.clone(), crash], "with its crash log next");
        assert_eq!(found(run(8000, 9100, "ShooterGame")), Some(live.clone()));
        assert_eq!(
            found(run(8000, 9600, "ShooterGame_2")),
            Some(twin.clone()),
            "the profile sharing the folder"
        );
        assert_eq!(found(run(1000, 2001, "")), Some(first), "the file wasn't known");
        assert_eq!(found(run(4000, 5000, "ShooterGame")), None, "that run left none");
        assert_eq!(found(Some(RunLog::newest(&live))), Some(live));
        assert_eq!(found(None), Some(twin));
        assert_eq!(list_logs(&dir.0, None).1, None, "nothing was asked for");
    }

    #[test]
    fn an_old_log_says_it_was_cut_and_starts_on_a_whole_line() {
        let guard = crate::paths::own_dir("console-tail");
        let dir = guard.0.clone();
        let path = dir.join("big.log");
        // A little over the 2 MiB the tab reads, so its first line is cut and is not a whole one.
        std::fs::write(&path, "0123456789\n".repeat(MAX_LOG_BYTES as usize / 11 + 1000)).unwrap();
        let ctx = egui::Context::default();
        super::super::theme::apply(&ctx);
        let mut app = crate::ui::tests::test_app(&ctx);
        let screen = egui::vec2(1000.0, 600.0);
        let show = |app: &mut App, path: PathBuf, name: &str| {
            app.console.load_log(&ctx, name.to_string(), path);
            let start = Instant::now();
            loop {
                let frame = crate::ui::tests::draw_headless(&ctx, screen, Vec::new(), &mut |ui| app.logs_tab(ui, 0));
                if app.console.log_loading.is_none() || start.elapsed() > Duration::from_secs(10) {
                    return frame;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
        };
        let frame = show(&mut app, path, "big.log");
        assert!(
            app.console.log_cut && app.console.log_text.starts_with("0123456789\n"),
            "the first line is whole: {:?}",
            &app.console.log_text[..20]
        );
        assert!(frame.text.contains("Only the end of this large file is loaded."), "{}", frame.text);
        let frame = show(&mut app, dir.join("none.log"), "none.log");
        assert!(
            frame.text.contains("Could not read this log"),
            "a log that can't be read looks like an empty one: {}",
            frame.text
        );
    }

    #[test]
    fn only_lines_on_screen_are_drawn_and_the_rest_keep_their_space() {
        let heights = [10.0; 100];
        let (range, above, below) = visible_lines(&heights, 205.0, 245.0);
        assert_eq!(range, 20..25);
        assert_eq!((above, below), (200.0, 750.0));
        let (range, above, below) = visible_lines(&heights, 0.0, 30.0);
        assert_eq!((range, above, below), (0..3, 0.0, 970.0));
        let (range, _, below) = visible_lines(&heights, 960.0, 1000.0);
        assert_eq!((range, below), (96..100, 0.0));
        assert_eq!(visible_lines(&heights, 0.0, 5000.0).0, 0..100, "a short list is drawn whole");
        assert_eq!(visible_lines(&[], 0.0, 100.0).0, 0..0);
        assert_eq!(
            visible_lines(&heights, 5000.0, 5100.0).0,
            100..100,
            "scrolled past a list that shrank"
        );
    }
}
