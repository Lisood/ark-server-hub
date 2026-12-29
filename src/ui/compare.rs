//! Compares this PC's servers with the one on screen: what each one's next start reads from its settings files,
//! and the mods it loads. Files are read off the interface thread, and nothing is written until the operator has
//! reviewed it. Setting changes go through the guarded edit other tools use, mod changes through Copy mods.
mod connected;
mod model;
mod standard;

use super::{dialogs::Dialog, theme::*, App, Page};
use crate::engine::{lock, Engine, State as RunState};
use crate::{launch, settings_file};
use chrono::{DateTime, Local};
use eframe::egui::{self, RichText, Ui};
use model::{Allowed, Change, FileSeen, Finding, Found, Key, Match, ModCell, ModRow, Profile, Relations, Risk, Row, FILES};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::{mpsc, Arc, Mutex};
use std::time::Duration;

// Drafts never enter the review, exception or publish models.
fn draft_value(setting: &crate::catalog::Setting, text: &str) -> String {
    use crate::catalog::Kind;
    if text.len() > 256 * 1024 {
        return "Open the editor to review this large draft.".into();
    }
    let mut in_section = false;
    let mut found = None;
    for line in crate::ini::rows(text) {
        let line = line.trim();
        if line.starts_with('[') {
            in_section = line
                .strip_prefix('[')
                .and_then(|s| s.strip_suffix(']'))
                .is_some_and(|section| section.eq_ignore_ascii_case(setting.section));
        } else if in_section {
            let Some((name, value)) = line.split_once('=') else { continue };
            if !name.trim().eq_ignore_ascii_case(setting.key) {
                continue;
            }
            if found.replace(value.trim()).is_some() {
                return "Repeated key. Review the draft in the editor.".into();
            }
        }
    }
    let Some(raw) = found else { return "Game default".into() };
    let value = match setting.kind {
        Kind::Bool => match raw.to_ascii_lowercase().as_str() {
            "true" | "yes" | "1" => Some("True".into()),
            "false" | "no" | "0" => Some("False".into()),
            _ => None,
        },
        Kind::Int => raw.parse::<i64>().ok().map(|n| n.to_string()),
        Kind::Float => raw.parse::<f64>().ok().filter(|n| n.is_finite()).map(|n| n.to_string()),
        Kind::Text => None,
    };
    value
        .filter(|_| !settings_file::is_secret(setting.key, raw))
        .unwrap_or_else(|| "Cannot compare this value safely.".into())
}

impl App {
    fn comparison_context(&self, ui: &mut Ui, id: &str, setting: &crate::catalog::Setting) {
        use crate::web::calendar;
        let rate = calendar::RATES.iter().any(|(_, key)| setting.key.eq_ignore_ascii_case(key));
        if rate {
            let delivered = if let Some(link) = self.client.as_ref() {
                let view = lock(&link.session.view);
                (view.machine.conn.is_live() && view.servers.iter().any(|s| s.id == id && s.state == "running"))
                    .then(|| view.schedule.profiles.get(id)?.1["deliveredRates"][setting.key].as_f64())
                    .flatten()
                    .filter(|v| v.is_finite() && *v >= 0.)
            } else {
                let config = self.engine.config();
                config
                    .servers
                    .iter()
                    .position(|s| s.endpoint == id)
                    .and_then(|i| calendar::delivered(self.engine.live().get(i), setting.key))
            };
            match delivered {
                Some(value) => ui.label(format!("Last confirmed delivery: {value}. In-game effect unverified.")),
                None => ui.colored_label(MUTED, "No confirmed live delivery for this rate."),
            };
        }
        if self.locked || setting.kind == crate::catalog::Kind::Text || settings_file::is_secret(setting.key, "") {
            return;
        }
        let remote = |read: bool| {
            let link = self.client.as_ref()?;
            let view = lock(&link.session.view);
            let draft = view.ini_draft(id, setting.file)?;
            if !view.machine.conn.is_live() || view.host_id.as_deref() != Some(draft.host_id.as_str()) {
                return None;
            }
            let text = draft.value.as_str()?;
            Some(if read { draft_value(setting, text) } else { String::new() })
        };
        let local = self
            .client
            .is_none()
            .then(|| self.settings.comparison_draft(id, setting.file))
            .flatten();
        if local.is_some() || remote(false).is_some() {
            ui.push_id((id, setting.file, setting.section, setting.key), |ui| {
                ui.collapsing("Compare unsaved draft", |ui| {
                    let Some(value) = local.map(|text| draft_value(setting, text)).or_else(|| remote(true)) else {
                        return;
                    };
                    ui.label(format!("Draft only: {value}"));
                    ui.colored_label(MUTED, "Excluded from next start, shared standards and changes to review.");
                });
            });
        }
    }
}

const GAP: f32 = 8.0;
const NARROWEST_CELL: f32 = 120.0;
/// The space kept clear at each end of a row, inside its band.
const PAD: f32 = 6.0;
/// What the rows don't get of the width: the scroll bar, which takes it from the rows and not from the header, and
/// the space at each end.
const ROW_EDGES: f32 = 16.0 + 2.0 * PAD;
const WAIT: Duration = Duration::from_millis(250);

type Job<T> = mpsc::Receiver<T>;

/// Runs `work` off this thread. Dropping the job drops its answer, as when another server is chosen meanwhile.
fn worker<T: Send + 'static>(ctx: &egui::Context, work: impl FnOnce() -> T + Send + 'static) -> Job<T> {
    let (tx, rx) = mpsc::sync_channel(1);
    let ctx = ctx.clone();
    off_window(move || {
        let _ = tx.send(work());
        ctx.request_repaint();
    });
    rx
}

/// The answer once it is there, or Err when the work ended without one.
fn finished<T>(job: &mut Option<Job<T>>) -> Option<Result<T, ()>> {
    let answer = match job.as_ref()?.try_recv() {
        Ok(answer) => Ok(answer),
        Err(mpsc::TryRecvError::Empty) => return None,
        Err(mpsc::TryRecvError::Disconnected) => Err(()),
    };
    *job = None;
    Some(answer)
}

struct Compared {
    at: DateTime<Local>,
    profiles: Vec<Profile>,
    rows: Vec<Row>,
    hidden: usize,
    mods: Vec<ModRow>,
    allowed: Result<Vec<Allowed>, String>,
    cluster: String,
}

#[derive(Clone, Copy, Default, PartialEq)]
enum View {
    #[default]
    Settings,
    Mods,
    Checks,
}

/// A change's server, and the setting on it.
type ChangeId = (String, Key);

#[derive(Default)]
struct Panel {
    open: bool,
    /// The server the others are compared with, by its id.
    reference: String,
    targets: BTreeSet<String>,
    view: View,
    everything: bool,
    show_accepted: bool,
    filter: String,
    /// The first of the other servers' columns on screen.
    first: usize,
    /// The server whose mod checks are shown.
    checked: usize,
    job: Option<Job<Compared>>,
    found: Option<Compared>,
    problem: Option<String>,
    /// Places in `found.rows` and `found.mods` the filters let through, worked out again once they change.
    shown: Option<[Vec<usize>; 2]>,
    /// Accepted differences, by row and server.
    accepted: HashSet<(usize, usize)>,
    selected: Option<(usize, usize)>,
    review: BTreeMap<ChangeId, Change>,
    applying: Option<Job<Vec<Outcome>>>,
    outcomes: Vec<Outcome>,
    asking: Option<Job<Result<Relations, String>>>,
    relations: Option<Result<Relations, String>>,
    findings: Option<Vec<Vec<Finding>>>,
    allowing: Option<Job<Result<Vec<Allowed>, String>>>,
    standard: standard::State,
    /// A close was asked for with changes still in the review, and hasn't been answered.
    closing: bool,
}

struct Outcome {
    worked: bool,
    text: String,
}

/// The changes reviewed for one server.
struct Batch {
    endpoint: String,
    /// The operator unlocked this server's settings while it runs.
    unlocked: bool,
    changes: Vec<Change>,
    /// A setting that servers sharing this file were reviewed with different values for.
    conflict: Option<String>,
}

fn sharing_conflict(name: &str) -> String {
    format!("Servers that share this file have different values waiting for {name}, so nothing was written. Apply or discard those edits first.")
}

/// What a click asks for, done once the window has been drawn.
enum Act {
    Refresh,
    OpenSettings(String, Option<&'static str>),
    OpenLists,
    CopyMods(String),
    Allow(usize, usize, bool),
    Review(usize, usize),
    Unreview(ChangeId),
    ReviewRow(usize),
    Apply,
    Requirements,
    Backup(String),
    OpenMods(String),
}

fn allowed_path() -> PathBuf {
    crate::config::data_dir().join("AcceptedDifferences.json")
}

/// Writes each server's reviewed changes, a file at a time, through the same edit a tool makes: a safety copy first,
/// held against the server and the others on its install, and queued for the next start of a running one.
fn apply(engine: &Arc<Engine>, batches: &[Batch]) -> Vec<Outcome> {
    if let Err(text) = engine.refuse_on_client_copy() {
        return vec![Outcome { worked: false, text }];
    }
    let repeatable = engine.config().repeatable_settings.clone();
    let mut out = Vec::new();
    for batch in batches {
        if let Some(name) = &batch.conflict {
            out.push(Outcome {
                worked: false,
                text: sharing_conflict(name),
            });
            continue;
        }
        // A change typed on that server's own page a moment ago lands first, so it is part of what is checked.
        engine.flush_ini_edits(Some(&batch.endpoint));
        let found = {
            let config = engine.config();
            let place = config.servers.iter().position(|s| s.endpoint == batch.endpoint);
            place.map(|index| (index, config.servers[index].clone()))
        };
        let Some((index, server)) = found else {
            out.push(Outcome {
                worked: false,
                text: "A server in this review was removed, so nothing was written for it.".into(),
            });
            continue;
        };
        for (at, file) in FILES.into_iter().enumerate() {
            let changes: Vec<Change> = batch.changes.iter().filter(|change| change.key.file == at).cloned().collect();
            if changes.is_empty() {
                continue;
            }
            let count = plural(changes.len(), "setting");
            let running = engine.state_of(index).is_some_and(|state| state != RunState::Stopped);
            let written = settings_file::edit_file_with(
                engine,
                index,
                &server,
                file,
                batch.unlocked,
                settings_file::EditSource::Direct,
                &|| {},
                &|| {},
                |old, _| {
                    let old = old.map_err(|error| format!("{file} couldn't be read: {error}"))?;
                    model::revise(old, file, &changes, &repeatable)
                },
            );
            let name = &server.name;
            out.push(match written {
                Ok(_) if running => Outcome {
                    worked: true,
                    text: format!("{name}: {count} in {file} will be used at the next start."),
                },
                Ok(_) => Outcome {
                    worked: true,
                    text: format!("{name}: {count} saved to {file}."),
                },
                Err(why) => Outcome {
                    worked: false,
                    text: format!("{name}: {count} in {file} skipped. {why}"),
                },
            });
        }
    }
    out
}

/// A setting's value as a cell shows it.
fn value_text(found: Option<&Found>) -> String {
    let Some(found) = found else { return "Couldn't read".into() };
    let text = match found.next.as_slice() {
        [] => "Game default".to_string(),
        [value] if value.is_empty() => "Empty".into(),
        [value] => value.clone(),
        many => plural(many.len(), "line"),
    };
    if found.next == found.disk {
        text
    } else {
        format!("{text} (waiting)")
    }
}

/// Said on a change that takes a line out instead of writing one.
fn removes_line(name: &str) -> String {
    format!("Removes the line, so {name} uses the game default. Nothing is written until you apply the review.")
}

fn lines_text(values: &[String]) -> String {
    if values.is_empty() {
        "Game default".into()
    } else {
        values.join("\n")
    }
}

fn mod_text(cell: &ModCell) -> String {
    let Some((place, used)) = cell.used else {
        return if cell.off { "Off" } else { "Not used" }.into();
    };
    let mut text = format!("No. {place}");
    if used.passive {
        text.push_str(", passive");
    }
    if used.dev {
        text.push_str(", dev");
    }
    text
}

fn file_text(file: FileSeen) -> String {
    match file {
        FileSeen::Unreadable => "Installed file unknown, as the mods folder couldn't be read".into(),
        FileSeen::Missing => "Not installed".into(),
        FileSeen::Unrecorded => "Installed, but the game hasn't recorded which file".into(),
        FileSeen::File(file) => format!("Installed file {file}"),
    }
}

/// How the columns share the width: the names and the reference always show, with as many others as fit.
struct Columns {
    name: f32,
    cell: f32,
    /// The profiles in the columns after the reference.
    others: Range<usize>,
}

fn columns(width: f32, profiles: usize, first: usize) -> Columns {
    let others = profiles.saturating_sub(1);
    let name = (width * 0.3).clamp(130.0, 260.0);
    let room = (width - name - GAP).max(0.0);
    let fit = (room / (NARROWEST_CELL + GAP)).floor() as usize;
    let fit = fit.saturating_sub(1).clamp(1, others.max(1)).min(others);
    let first = first.min(others - fit);
    Columns {
        name,
        cell: (room / (fit + 1) as f32 - GAP).max(40.0),
        others: first + 1..first + 1 + fit,
    }
}

fn cell(ui: &mut Ui, width: f32, add: impl FnOnce(&mut Ui)) {
    let size = egui::vec2(width, ui.spacing().interact_size.y);
    ui.allocate_ui_with_layout(size, egui::Layout::left_to_right(egui::Align::Center), |ui| {
        ui.set_min_width(width);
        ui.set_max_width(width);
        add(ui);
    });
}

/// The window both comparisons open in: the pop-ups' frame, in the middle at first and free to be dragged after.
fn shell<'open>(ctx: &egui::Context, id: egui::Id, title: String) -> egui::Window<'open> {
    let mut screen = ctx.content_rect();
    screen.min.y += super::title_bar::TITLE_BAR;
    // What is left for the contents: the frame's padding sits around them, and the app's own bars stay clear.
    let room = (screen.size() - egui::vec2(32.0, 24.0)).max(egui::vec2(280.0, 200.0));
    let size = egui::vec2(980.0_f32.min(room.x), 708.0_f32.min(room.y));
    egui::Window::new(title)
        .id(id)
        .frame(modal_frame())
        .collapsible(false)
        .resizable(true)
        .constrain_to(screen)
        .default_pos(screen.center() - size / 2.0)
        .default_size(size)
        .min_size(egui::vec2(320.0_f32.min(room.x), 240.0_f32.min(room.y)))
        .max_size(room)
}

/// Asks before a close throws the review away: true to discard it and close, false to keep reviewing.
fn close_question(ui: &mut Ui, reviewed: usize) -> Option<bool> {
    let text = format!(
        "{} in the review not applied yet. Closing discards the review, and nothing is written.",
        plural(reviewed, "change")
    );
    let mut answer = banner(ui, WARN, &text, Some("Discard and close")).then_some(true);
    if ui.button("Keep reviewing").clicked() {
        answer = Some(false);
    }
    ui.add_space(GAP);
    answer
}

/// Whether the window closes now. A close asked for with changes in the review waits for `close_question`.
fn settle_close(asked: bool, answer: Option<bool>, reviewed: usize, closing: &mut bool) -> bool {
    *closing = reviewed > 0 && answer.is_none() && (*closing || asked);
    answer.unwrap_or(asked && reviewed == 0)
}

/// The headline figures: how much is compared, on screen and waiting in the review.
fn summary(ui: &mut Ui, servers: usize, shown: Option<&[Vec<usize>; 2]>, differing: bool, reviewed: usize) {
    let Some([settings, mods]) = shown else { return };
    let of = |what: &str| format!("{what} {}", if differing { "that differ" } else { "listed" });
    stat_strip(
        ui,
        &[
            (servers.to_string(), "Servers compared".to_owned()),
            (settings.len().to_string(), of("Settings")),
            (mods.len().to_string(), of("Mods")),
            (reviewed.to_string(), "Changes in review".to_owned()),
        ],
    );
}

/// What the colours in the rows mean, and that a value can be chosen.
fn legend(ui: &mut Ui, states: &[(&str, egui::Color32)]) {
    ui.horizontal_wrapped(|ui| {
        ui.colored_label(MUTED, "Select a value for its details and actions.");
        pill(ui, "Reference", ACCENT);
        for (state, colour) in states {
            pill(ui, state, *colour);
        }
    });
}

/// The header and the rows in view. `names` are the servers, the reference first. `name` gives a row's name, and
/// `value` a cell's text, colour and what a screen reader adds. Returns the cell clicked, by its place in `rows`
/// and its server.
#[allow(clippy::too_many_arguments)]
fn grid(
    ui: &mut Ui,
    id: &str,
    names: &[&str],
    shape: &Columns,
    rows: &[usize],
    selected: Option<(usize, usize)>,
    name: impl Fn(usize) -> (String, String),
    value: impl Fn(usize, usize) -> (String, egui::Color32, &'static str),
) -> Option<(usize, usize)> {
    let mut clicked = None;
    let order = || std::iter::once(0).chain(shape.others.clone());
    let height = ui.spacing().interact_size.y;
    // Painted before its row, so the row is drawn over it.
    let band = |ui: &Ui, fill: egui::Color32| {
        let rect = egui::Rect::from_min_size(ui.cursor().min, egui::vec2(ui.available_width(), height));
        ui.painter().rect_filled(rect, 4.0, fill);
    };
    band(ui, CARD);
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = GAP;
        ui.add_space(PAD);
        cell(ui, shape.name, |ui| {
            ui.colored_label(MUTED, "Name");
        });
        for at in order() {
            cell(ui, shape.cell, |ui| {
                // In line with the text of the values below, which are buttons.
                ui.add_space(ui.spacing().button_padding.x);
                let colour = if at == 0 { ACCENT } else { TEXT };
                let label = ui.add(egui::Label::new(RichText::new(names[at]).strong().color(colour)).truncate());
                label.on_hover_text(if at == 0 {
                    format!("{}, the reference the others are compared with", names[at])
                } else {
                    names[at].to_owned()
                });
            });
        }
    });
    // Fit whole rows in the visible part of the outer workspace.
    let stride = height + ui.spacing().item_spacing.y;
    let space = (ui.clip_rect().bottom() - ui.cursor().min.y - GAP).min(300.);
    let visible = (space / stride).floor().max(6.);
    let tall = visible * stride - ui.spacing().item_spacing.y;
    egui::ScrollArea::vertical()
        .id_salt(id)
        .max_height(tall)
        // The window scrolls to the rest of the rows, rather than the list shrinking to what is left of it.
        .min_scrolled_height(tall)
        .auto_shrink([false, true])
        .show_rows(ui, height, rows.len(), |ui, range| {
            for (place, &row) in range.clone().zip(&rows[range]) {
                ui.push_id((id, row), |ui| {
                    if place % 2 == 1 {
                        band(ui, CARD.linear_multiply(0.5));
                    }
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = GAP;
                        ui.add_space(PAD);
                        let (title, hint) = name(row);
                        cell(ui, shape.name, |ui| {
                            let mut words = RichText::new(title.as_str());
                            if selected.is_some_and(|(chosen, _)| chosen == row) {
                                words = words.strong();
                            }
                            ui.add(egui::Label::new(words).truncate()).on_hover_text(hint);
                        });
                        for at in order() {
                            cell(ui, shape.cell, |ui| {
                                let (text, colour, state) = value(row, at);
                                let chosen = selected == Some((row, at));
                                let mut button = egui::Button::selectable(chosen, RichText::new(text.as_str()).color(colour)).truncate();
                                // A value to look at is tinted, so it stands out down a long column.
                                if !chosen && colour != TEXT && colour != MUTED {
                                    button = button.fill(colour.linear_multiply(0.08));
                                }
                                let spoken_text = format!("{title}, {}: {text}. {state}", names[at]);
                                let hover = if state.is_empty() {
                                    text.clone()
                                } else {
                                    format!("{text}\n{state}")
                                };
                                if spoken(ui.add(button), &spoken_text).on_hover_text(hover).clicked() {
                                    clicked = Some((row, at));
                                }
                            });
                        }
                    });
                });
            }
        });
    clicked
}

impl Panel {
    /// Starts over for another server, with the rest of its cluster chosen.
    fn choose(&mut self, reference: &str, cluster: impl IntoIterator<Item = String>) {
        *self = Panel {
            open: self.open,
            reference: reference.to_string(),
            targets: cluster.into_iter().collect(),
            // Writes under way go on, and still say how they ended.
            applying: self.applying.take(),
            ..Panel::default()
        };
    }

    /// Reads the chosen servers again. What was reviewed belongs to what was read before, so it goes.
    fn read(&mut self, engine: &Arc<Engine>, ctx: &egui::Context) {
        self.review.clear();
        self.selected = None;
        self.problem = None;
        self.standard = standard::State::default();
        let (engine, reference, targets) = (engine.clone(), self.reference.clone(), self.targets.clone());
        self.job = Some(worker(ctx, move || {
            let (sources, port, repeatable) = sources(&engine, &reference, &targets);
            let profiles: Vec<Profile> = sources.iter().map(|source| Profile::read(source, port, &repeatable)).collect();
            let settings = model::compare_settings(&profiles);
            Compared {
                at: Local::now(),
                rows: settings.rows,
                hidden: settings.hidden,
                mods: model::compare_mods(&profiles),
                allowed: model::load_allowed(&allowed_path()),
                cluster: compared_cluster(&sources, &reference, &targets),
                profiles,
            }
        }));
    }

    fn receive(&mut self, engine: &Arc<Engine>, ctx: &egui::Context) {
        match finished(&mut self.job) {
            Some(Ok(found)) => {
                self.found = Some(found);
                self.relations = None;
                self.asking = None;
                self.checked = self
                    .checked
                    .min(self.found.as_ref().map_or(0, |f| f.profiles.len().saturating_sub(1)));
                self.find_accepted();
            }
            Some(Err(())) => self.problem = Some("The comparison stopped unexpectedly. Try again.".into()),
            None => {}
        }
        if let Some(answer) = finished(&mut self.asking) {
            self.relations = Some(answer.unwrap_or_else(|()| Err("The look at CurseForge stopped unexpectedly.".into())));
            self.findings = None;
        }
        match finished(&mut self.allowing) {
            Some(Ok(Ok(allowed))) => {
                if let Some(found) = &mut self.found {
                    found.allowed = Ok(allowed);
                }
                self.find_accepted();
            }
            Some(Ok(Err(why))) => engine.toast_error(why),
            Some(Err(())) => engine.toast_error("The accepted difference couldn't be saved."),
            None => {}
        }
        if let Some(answer) = finished(&mut self.applying) {
            self.outcomes = answer.unwrap_or_else(|()| {
                vec![Outcome {
                    worked: false,
                    text: "Saving stopped unexpectedly. Check each server's settings before trying again.".into(),
                }]
            });
            self.read(engine, ctx);
        }
        let waiting = self.job.is_some() || self.asking.is_some() || self.allowing.is_some() || self.applying.is_some();
        if waiting {
            ctx.request_repaint_after(no_faster(WAIT));
        }
    }

    fn find_accepted(&mut self) {
        self.accepted.clear();
        (self.shown, self.findings) = (None, None);
        let Some(found) = &self.found else { return };
        let Ok(allowed) = &found.allowed else { return };
        if allowed.is_empty() {
            return;
        }
        for (at, row) in found.rows.iter().enumerate() {
            for (target, status) in row.status.iter().enumerate() {
                let open = *status == Match::Same || *status == Match::Unknown;
                if !open && model::allow(row, &found.profiles, target).is_some_and(|this| allowed.contains(&this)) {
                    self.accepted.insert((at, target));
                }
            }
        }
    }

    fn filter_rows(&mut self) {
        let Some(found) = &self.found else { return };
        if self.shown.is_some() {
            return;
        }
        let words = self.filter.trim().to_lowercase();
        let open = |at: usize, row: &Row| {
            let differs = |(target, status): (usize, &Match)| {
                *status != Match::Same && (self.show_accepted || !self.accepted.contains(&(at, target)))
            };
            row.differs() && row.status.iter().enumerate().any(differs)
        };
        let settings = found
            .rows
            .iter()
            .enumerate()
            .filter(|(at, row)| row.has(&words) && (self.everything || open(*at, row)))
            .map(|(at, _)| at)
            .collect();
        let named = |row: &ModRow| {
            let text = format!("{} {}", row.name.to_lowercase(), row.id);
            words.split_whitespace().all(|word| text.contains(word))
        };
        let mods = found
            .mods
            .iter()
            .enumerate()
            .filter(|(_, row)| named(row) && (self.everything || row.cells.iter().any(|cell| cell.differs)))
            .map(|(at, _)| at)
            .collect();
        self.shown = Some([settings, mods]);
    }
}

/// Copies of the chosen servers, the reference first. Which ones share an install is asked of the disk, so this
/// runs off the interface thread and holds no lock while it asks.
fn sources(engine: &Engine, reference: &str, targets: &BTreeSet<String>) -> (Vec<model::Source>, u16, Vec<String>) {
    let (servers, order, port, repeatable, running) = {
        let config = engine.config();
        let live = engine.live();
        let running: Vec<_> = live
            .iter()
            .map(|entry| (entry.state != RunState::Stopped && !entry.applied_line.is_empty()).then(|| entry.applied_line.clone()))
            .collect();
        (
            config.servers.clone(),
            config.tab_order(),
            config.dynamic_port,
            config.repeatable_settings.clone(),
            running,
        )
    };
    let mut chosen = Vec::new();
    for index in order {
        let Some(server) = servers.get(index) else { continue };
        if server.endpoint.is_empty() || (server.endpoint != reference && !targets.contains(&server.endpoint)) {
            continue;
        }
        let twins = servers
            .iter()
            .filter(|other| other.endpoint != server.endpoint && one_install(&other.folder, &server.folder));
        chosen.push(model::Source {
            index,
            server: server.clone(),
            sharing: twins.map(|other| other.name.clone()).collect(),
            running: running.get(index).cloned().flatten(),
            ready: engine.last_ready_mods(server),
        });
    }
    chosen.sort_by_key(|source| source.server.endpoint != reference);
    (chosen, port, repeatable)
}

fn compared_cluster(sources: &[model::Source], reference: &str, targets: &BTreeSet<String>) -> String {
    if sources.len() != targets.len() + 1 || sources[0].server.endpoint != reference {
        return String::new();
    }
    let cluster = launch::effective(&sources[0].server).cluster_id;
    if sources[1..]
        .iter()
        .all(|s| targets.contains(&s.server.endpoint) && launch::effective(&s.server).cluster_id.eq_ignore_ascii_case(&cluster))
    {
        cluster
    } else {
        String::new()
    }
}

fn local_sample(cluster: &str, profiles: &[Profile], rows: &[Row]) -> standard::Sample {
    standard::Sample::new(
        None,
        cluster,
        profiles
            .iter()
            .map(|p| (p.endpoint.as_str(), p.name.as_str(), Some(p.mods.as_slice()))),
        rows.iter().map(|r| (&r.key, r.cells.as_slice())),
    )
}

fn reread_standard(engine: &Engine, reference: &str, targets: &BTreeSet<String>) -> Result<standard::Sample, String> {
    if engine.refuse_on_client_copy().is_err() {
        return Err("The local server list is no longer available.".into());
    }
    let (sources, port, repeatable) = sources(engine, reference, targets);
    let cluster = compared_cluster(&sources, reference, targets);
    let profiles: Vec<_> = sources.iter().map(|s| Profile::read(s, port, &repeatable)).collect();
    Ok(local_sample(&cluster, &profiles, &model::compare_settings(&profiles).rows))
}

impl App {
    /// A row on the Game settings page that opens the comparison, and the window itself. For this PC's own servers.
    pub(super) fn operations_compare(&mut self, ui: &mut Ui, index: usize) {
        if self.engine.refuse_on_client_copy().is_err() {
            return;
        }
        let Some(server) = self.view_of(index) else { return };
        if server.endpoint.is_empty() {
            return;
        }
        // Kept by the window rather than the app, as nothing else needs it.
        let shared: Arc<Mutex<Panel>> = ui.data_mut(|data| {
            data.get_temp_mut_or_insert_with::<Arc<Mutex<Panel>>>(egui::Id::unique("cluster-compare"), Arc::<Mutex<Panel>>::default)
                .clone()
        });
        let mut panel = lock(&shared);
        let ctx = ui.ctx().clone();
        let opened = ui
            .button("Compare servers and check mods")
            .on_hover_text("Shows how this server's settings and mods differ from the rest of its cluster.")
            .clicked();
        if opened || std::mem::take(&mut self.preview_compare) {
            (panel.open, panel.closing) = (true, false);
        }
        if !panel.open {
            return;
        }
        if panel.reference != server.endpoint {
            let cluster = self.cluster_of(&server.endpoint);
            panel.choose(&server.endpoint, cluster);
        }
        if panel.found.is_none() && panel.job.is_none() && panel.problem.is_none() {
            panel.read(&self.engine, &ctx);
        }
        panel.receive(&self.engine, &ctx);
        panel.filter_rows();

        let (mut open, mut answer, mut acts) = (true, None, Vec::new());
        let id = egui::Id::unique("cluster-compare-window");
        shell(&ctx, id, format!("Compare {}", server.name))
            .open(&mut open)
            .show(&ctx, |ui| {
                // Above the scrolling part, so it is seen wherever that has been scrolled to.
                if panel.closing {
                    answer = close_question(ui, panel.review.len());
                }
                egui::ScrollArea::vertical()
                    .auto_shrink(false)
                    .show(ui, |ui| self.compare_window(ui, &mut panel, &mut acts));
            });
        // A comparison can cover the underlying page's lock banner on small screens.
        let asked = !open || (self.dialog.is_none() && escaped(&ctx));
        let reviewed = panel.review.len();
        let open = !settle_close(asked, answer, reviewed, &mut panel.closing);
        panel.open = open;
        if !open {
            // The rows of a big cluster aren't kept for a window that is closed.
            (panel.found, panel.job, panel.shown, panel.problem) = (None, None, None, None);
            panel.review.clear();
        }
        for act in acts {
            self.compare_act(&mut panel, &ctx, act);
        }
    }

    /// The other servers of the cluster this one really joins, by what each is launched with.
    fn cluster_of(&self, endpoint: &str) -> Vec<String> {
        let config = self.engine.config();
        let cluster = |id: &str| {
            config
                .servers
                .iter()
                .find(|s| s.endpoint == id)
                .map(|s| launch::effective(s).cluster_id)
        };
        let own = cluster(endpoint).unwrap_or_default();
        if own.is_empty() {
            return Vec::new();
        }
        config
            .servers
            .iter()
            .filter(|s| !s.endpoint.is_empty() && s.endpoint != endpoint && launch::effective(s).cluster_id.eq_ignore_ascii_case(&own))
            .map(|s| s.endpoint.clone())
            .collect()
    }

    fn compare_window(&self, ui: &mut Ui, panel: &mut Panel, acts: &mut Vec<Act>) {
        let (reference, others): (String, Vec<(String, String)>) = {
            let config = self.engine.config();
            let order = config.tab_order();
            let listed = order.into_iter().filter_map(|index| config.servers.get(index));
            let reference = config.servers.iter().find(|s| s.endpoint == panel.reference);
            let others = listed
                .filter(|s| !s.endpoint.is_empty() && s.endpoint != panel.reference)
                .map(|s| (s.endpoint.clone(), s.name.clone()))
                .collect();
            (reference.map(|s| s.name.clone()).unwrap_or_default(), others)
        };
        ui.horizontal_wrapped(|ui| {
            ui.colored_label(MUTED, "Reference");
            pill(ui, &reference, ACCENT);
            ui.colored_label(
                MUTED,
                if others.is_empty() {
                    "Add another server to compare with."
                } else {
                    "Compare with"
                },
            );
            for (endpoint, name) in &others {
                if chip(ui, panel.targets.contains(endpoint), name) {
                    if !panel.targets.remove(endpoint) {
                        panel.targets.insert(endpoint.clone());
                    }
                    acts.push(Act::Refresh);
                }
            }
        });
        ui.horizontal_wrapped(|ui| {
            if panel.job.is_some() {
                busy(ui);
                ui.label("Reading settings and mods...");
            } else if ui.button("Refresh").clicked() {
                acts.push(Act::Refresh);
            }
            if let Some(found) = &panel.found {
                let note = format!("Read at {}. Shows what each next start uses.", found.at.format("%H:%M:%S"));
                ui.colored_label(MUTED, note);
            }
        });
        if let Some(problem) = &panel.problem {
            banner(ui, BAD, problem, None);
        }
        if self.settings.raw_unsaved() {
            banner(ui, WARN, "Unsaved edits on the Raw files tab aren't part of this.", None);
        }
        for outcome in &panel.outcomes {
            ui.colored_label(if outcome.worked { GOOD } else { BAD }, &outcome.text);
        }
        if panel.applying.is_some() {
            busy_line(ui, "Saving the reviewed changes...");
        }
        // Taken out while it is drawn, so the filters beside it can change.
        let Some(found) = panel.found.take() else { return };
        let differing = !panel.everything && panel.filter.trim().is_empty();
        summary(ui, found.profiles.len(), panel.shown.as_ref(), differing, panel.review.len());
        if panel.job.is_none() && panel.problem.is_none() && panel.applying.is_none() && acts.is_empty() {
            ui.collapsing("Cluster standard", |ui| {
                let sample = local_sample(&found.cluster, &found.profiles, &found.rows);
                let engine = self.engine.clone();
                let reference = panel.reference.clone();
                let targets = panel.targets.clone();
                panel
                    .standard
                    .show(ui, sample, move || reread_standard(&engine, &reference, &targets));
            });
        }
        ui.horizontal_wrapped(|ui| {
            for (view, name) in [(View::Settings, "Settings"), (View::Mods, "Mods"), (View::Checks, "Mod checks")] {
                if chip(ui, panel.view == view, name) && panel.view != view {
                    panel.view = view;
                    panel.selected = None;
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
                    (panel.shown, panel.selected) = (None, None);
                }
            }
        });
        match panel.view {
            View::Settings => self.compare_settings(ui, panel, &found, acts),
            View::Mods => self.compare_mods(ui, panel, &found, acts),
            View::Checks => self.compare_checks(ui, panel, &found, acts),
        }
        panel.found = Some(found);
        if panel.shown.is_none() {
            ui.ctx().request_repaint();
        }
    }

    fn compare_pages(ui: &mut Ui, panel: &mut Panel, profiles: &[Profile]) -> Columns {
        let shape = columns(ui.available_width() - ROW_EDGES, profiles.len(), panel.first);
        let others = profiles.len().saturating_sub(1);
        let fit = shape.others.len();
        panel.first = shape.others.start.saturating_sub(1);
        if fit < others {
            ui.horizontal_wrapped(|ui| {
                if ui.add_enabled(panel.first > 0, egui::Button::new("Previous servers")).clicked() {
                    panel.first = panel.first.saturating_sub(fit);
                }
                if ui
                    .add_enabled(panel.first + fit < others, egui::Button::new("Next servers"))
                    .clicked()
                {
                    panel.first = (panel.first + fit).min(others - fit);
                }
                let last = shape.others.end - 1;
                ui.colored_label(MUTED, format!("Servers {} to {last} of {others}", shape.others.start));
            });
        }
        shape
    }

    fn compare_settings(&self, ui: &mut Ui, panel: &mut Panel, found: &Compared, acts: &mut Vec<Act>) {
        let profiles = &found.profiles;
        for profile in profiles {
            let mut problems = (0..FILES.len()).filter_map(|file| profile.problem(file)).collect::<Vec<_>>();
            problems.dedup();
            for problem in problems {
                ui.colored_label(BAD, format!("{}: {problem}", profile.name));
            }
        }
        if let Err(why) = &found.allowed {
            ui.colored_label(WARN, why);
        }
        let Some([rows, _]) = panel.shown.clone() else { return };
        let mut note = "Names, ports and other settings each profile owns aren't compared.".to_string();
        if found.hidden > 0 {
            note.push_str(&format!(
                " {} that can hold a credential left out.",
                plural(found.hidden, "setting")
            ));
        }
        if rows.is_empty() {
            ui.label(if panel.everything || !panel.filter.trim().is_empty() {
                "No settings match."
            } else if profiles.len() < 2 {
                "Choose a server to compare with."
            } else {
                "No differences in the settings that could be read."
            });
            ui.colored_label(MUTED, note);
            self.compare_review(ui, panel, found, acts);
            return;
        }
        let shape = Self::compare_pages(ui, panel, profiles);
        let name = |at: usize| {
            let row = &found.rows[at];
            let hint = format!("{}\n[{}]\n{}", row.name, row.section, FILES[row.key.file]);
            (row.setting.map_or_else(|| row.name.clone(), |s| s.label.clone()), hint)
        };
        let value = |at: usize, target: usize| {
            let row = &found.rows[at];
            let (colour, state) = match row.status[target] {
                _ if target == 0 => (TEXT, ""),
                _ if panel.accepted.contains(&(at, target)) => (GOOD, "Accepted difference"),
                Match::Same => (MUTED, "Same"),
                Match::DefaultOnly => (LINK, "One uses the game default, the other has the same value in its file"),
                Match::Different => (WARN, "Different"),
                Match::Unknown => (BAD, "Unknown"),
            };
            (value_text(row.cells[target].as_ref()), colour, state)
        };
        legend(
            ui,
            &[
                ("Same", MUTED),
                ("Different", WARN),
                ("Same as default", LINK),
                ("Accepted", GOOD),
                ("Unknown", BAD),
            ],
        );
        let names: Vec<&str> = profiles.iter().map(|profile| profile.name.as_str()).collect();
        if let Some(picked) = grid(ui, "compare-settings", &names, &shape, &rows, panel.selected, name, value) {
            panel.selected = Some(picked);
        }
        ui.colored_label(MUTED, format!("{}. {note}", plural(rows.len(), "setting")));
        if let Some((at, target)) = panel.selected {
            self.compare_cell(ui, panel, found, (at, target), acts);
        }
        self.compare_review(ui, panel, found, acts);
    }

    /// The chosen cell in full: what is on disk, what the next start reads, and what can be done about it.
    fn compare_cell(&self, ui: &mut Ui, panel: &Panel, found: &Compared, (at, target): (usize, usize), acts: &mut Vec<Act>) {
        let (Some(row), Some(profile)) = (found.rows.get(at), found.profiles.get(target)) else {
            return;
        };
        card(ui, |ui| {
            card_title(ui, &format!("{} on {}", row.name, profile.name));
            ui.colored_label(MUTED, format!("{}, section [{}]", FILES[row.key.file], row.section));
            if target > 0 {
                let reference = value_text(row.cells[0].as_ref());
                ui.colored_label(MUTED, format!("Reference, {}: {reference}", found.profiles[0].name));
            }
            match &row.cells[target] {
                None => {
                    ui.colored_label(BAD, profile.problem(row.key.file).unwrap_or("This file couldn't be read."));
                }
                Some(value) => {
                    egui::ScrollArea::vertical()
                        .id_salt("compare-cell")
                        .max_height(110.0)
                        .auto_shrink([false, true])
                        .show(ui, |ui| {
                            ui.label(format!("Next start: {}", lines_text(&value.next)));
                            if value.next != value.disk {
                                ui.label(format!("In the file now: {}", lines_text(&value.disk)));
                            }
                        });
                }
            }
            if let Some(setting) = row.setting {
                ui.colored_label(MUTED, setting.default_label());
                self.comparison_context(ui, &profile.endpoint, setting);
            }
            if !profile.sharing.is_empty() {
                ui.colored_label(WARN, format!("This file is shared with {}.", profile.sharing.join(", ")));
            }
            let change = model::change(row, target);
            let differs = !matches!(row.status[target], Match::Same | Match::Unknown);
            ui.horizontal_wrapped(|ui| {
                if target > 0 {
                    let chosen = panel.review.contains_key(&(profile.endpoint.clone(), row.key.clone()));
                    let accepted = panel.accepted.contains(&(at, target));
                    let ready = change.is_ok() && !chosen && !accepted && !self.locked;
                    let why = match &change {
                        Err(why) => *why,
                        Ok(_) if accepted => "Stop accepting this difference first.",
                        Ok(_) if chosen => "Already in the review below.",
                        Ok(_) => "Unlock to change this",
                    };
                    let hover = match &change {
                        Ok(change) if change.want.is_none() => removes_line(&profile.name),
                        _ => "Nothing is written until you apply the review.".to_owned(),
                    };
                    if ui
                        .add_enabled(ready, egui::Button::new("Add to review"))
                        .on_hover_text(hover)
                        .on_disabled_hover_text(why)
                        .clicked()
                    {
                        acts.push(Act::Review(at, target));
                    }
                    let can_accept = differs && found.allowed.is_ok() && panel.allowing.is_none();
                    let text = if accepted { "Stop accepting" } else { "Accept difference" };
                    if ui
                        .add_enabled(can_accept, egui::Button::new(text))
                        .on_hover_text("An accepted difference is hidden until either value changes.")
                        .clicked()
                    {
                        acts.push(Act::Allow(at, target, !accepted));
                    }
                } else if ui
                    .add_enabled(!self.locked && row.differs(), egui::Button::new("Review for every server"))
                    .on_hover_text("Adds each server whose value differs. Nothing is written until you apply the review.")
                    .clicked()
                {
                    acts.push(Act::ReviewRow(at));
                }
                if ui.button("Open its settings").clicked() {
                    acts.push(Act::OpenSettings(profile.endpoint.clone(), row.setting.map(|s| s.key)));
                }
                if row.cells.iter().flatten().any(|found| found.list) && ui.button("Copy lists").clicked() {
                    acts.push(Act::OpenLists);
                }
            });
        });
    }

    fn compare_review(&self, ui: &mut Ui, panel: &Panel, found: &Compared, acts: &mut Vec<Act>) {
        if panel.review.is_empty() {
            return;
        }
        card(ui, |ui| {
            card_title(ui, "Changes to review");
            ui.colored_label(MUTED, "Nothing is written until you apply these.");
            let shown = |value: &Option<String>| value.clone().unwrap_or_else(|| "Game default".into());
            egui::ScrollArea::vertical()
                .id_salt("compare-review")
                .max_height(180.0)
                .auto_shrink([false, true])
                .show(ui, |ui| {
                    for (id, change) in &panel.review {
                        let Some(profile) = found.profiles.iter().find(|p| p.endpoint == id.0) else {
                            continue;
                        };
                        ui.push_id(id, |ui| {
                            ui.horizontal_wrapped(|ui| {
                                if ui.button("Remove").clicked() {
                                    acts.push(Act::Unreview(id.clone()));
                                }
                                let text = if let Some([seen, want]) = &change.ordered {
                                    let sequence = |values: &[String]| {
                                        if values.is_empty() {
                                            "Game default".into()
                                        } else {
                                            values.join(", ")
                                        }
                                    };
                                    format!(
                                        "{}: Replace all engram points in level order\nCurrent: {}\nAfter applying: {}",
                                        profile.name,
                                        sequence(seen),
                                        sequence(want)
                                    )
                                } else {
                                    format!(
                                        "{}: {} changes from {} to {}",
                                        profile.name,
                                        change.name,
                                        shown(&change.seen),
                                        shown(&change.want)
                                    )
                                };
                                ui.label(text);
                                if !profile.sharing.is_empty() {
                                    ui.colored_label(WARN, format!("Also changes {}", profile.sharing.join(", ")));
                                }
                            });
                        });
                    }
                });
            let ready = !self.locked && panel.applying.is_none() && panel.job.is_none();
            let text = format!("Apply {}", plural(panel.review.len(), "change"));
            if ui
                .add_enabled(ready, styled(&text, Look::Primary))
                .on_hover_text("Makes a safety copy of each file first. A running server uses the changes after a restart.")
                .on_disabled_hover_text(if self.locked {
                    "Unlock to change this"
                } else {
                    "Wait for the current work to finish"
                })
                .clicked()
            {
                acts.push(Act::Apply);
            }
        });
    }

    fn compare_mods(&self, ui: &mut Ui, panel: &mut Panel, found: &Compared, acts: &mut Vec<Act>) {
        let profiles = &found.profiles;
        let Some([_, rows]) = panel.shown.clone() else { return };
        if rows.is_empty() {
            ui.label(if found.mods.is_empty() {
                "None of these servers use mods."
            } else if profiles.len() < 2 && panel.filter.trim().is_empty() {
                "Choose a server to compare with, or turn off Differences only."
            } else if panel.everything || !panel.filter.trim().is_empty() {
                "No mods match."
            } else {
                "No differences in the mods or the installed files that could be read."
            });
            return;
        }
        let shape = Self::compare_pages(ui, panel, profiles);
        let name = |at: usize| (found.mods[at].name.clone(), format!("Mod ID {}", found.mods[at].id));
        let value = |at: usize, target: usize| {
            let cell = &found.mods[at].cells[target];
            let (colour, state) = match (target, cell.differs) {
                (0, _) => (TEXT, ""),
                (_, true) => (WARN, "Different"),
                (_, false) => (MUTED, "Same"),
            };
            (mod_text(cell), colour, state)
        };
        legend(ui, &[("Same", MUTED), ("Different", WARN)]);
        let names: Vec<&str> = profiles.iter().map(|profile| profile.name.as_str()).collect();
        if let Some(picked) = grid(ui, "compare-mods", &names, &shape, &rows, panel.selected, name, value) {
            panel.selected = Some(picked);
        }
        ui.colored_label(
            MUTED,
            "Shows the load order of the next start, with event mods and Extra arguments. An installed file doesn't prove the game loaded it.",
        );
        let Some((at, target)) = panel.selected else { return };
        let (Some(row), Some(profile)) = (found.mods.get(at), profiles.get(target)) else {
            return;
        };
        card(ui, |ui| {
            card_title(ui, &format!("{} on {}", row.name, profile.name));
            ui.label(mod_text(&row.cells[target]));
            ui.label(file_text(row.cells[target].file));
            if target > 0 && row.cells[target].differs {
                ui.colored_label(
                    MUTED,
                    format!(
                        "{}: {}, {}",
                        profiles[0].name,
                        mod_text(&row.cells[0]),
                        file_text(row.cells[0].file).to_lowercase()
                    ),
                );
            }
            if !profile.sharing.is_empty() {
                ui.colored_label(MUTED, format!("Mod files are shared with {}.", profile.sharing.join(", ")));
            }
            ui.horizontal_wrapped(|ui| {
                if target > 0
                    && ui
                        .add_enabled(!self.locked, egui::Button::new("Review copying mods"))
                        .on_hover_text("Opens Copy mods, which shows every change before it is made.")
                        .on_disabled_hover_text("Unlock to change this")
                        .clicked()
                {
                    acts.push(Act::CopyMods(profile.endpoint.clone()));
                }
                if ui.button("Open its mods").clicked() {
                    acts.push(Act::OpenMods(profile.endpoint.clone()));
                }
            });
        });
    }

    fn compare_checks(&self, ui: &mut Ui, panel: &mut Panel, found: &Compared, acts: &mut Vec<Act>) {
        let profiles = &found.profiles;
        let relations = panel.relations.as_ref().and_then(|answer| answer.as_ref().ok());
        let findings = panel.findings.get_or_insert_with(|| {
            (0..profiles.len())
                .map(|at| model::safety(profiles, at, relations, found.at))
                .collect()
        });
        ui.horizontal_wrapped(|ui| {
            for (at, profile) in profiles.iter().enumerate() {
                let count = findings[at].iter().filter(|finding| finding.risk != Risk::Note).count();
                let text = if count == 0 {
                    profile.name.clone()
                } else {
                    format!("{} ({count})", profile.name)
                };
                if chip(ui, panel.checked == at, &text) {
                    panel.checked = at;
                }
            }
        });
        let Some((profile, list)) = profiles.get(panel.checked).zip(findings.get(panel.checked)) else {
            return;
        };
        card(ui, |ui| {
            card_title(ui, &format!("Before {} starts", profile.name));
            ui.colored_label(
                MUTED,
                format!(
                    "{}, {} in the next start",
                    map_name(&profile.map),
                    plural(profile.mods.len(), "mod")
                ),
            );
            for finding in list {
                let (word, colour) = match finding.risk {
                    Risk::Problem => ("Problem", BAD),
                    Risk::Warning => ("Check", WARN),
                    Risk::Note => ("Note", MUTED),
                };
                ui.horizontal_wrapped(|ui| {
                    pill(ui, word, colour);
                    ui.label(&finding.text);
                });
            }
            if !list.iter().any(|finding| finding.risk != Risk::Note) {
                ui.colored_label(MUTED, "Nothing else stood out in what could be read.");
            }
            match &panel.relations {
                None => ui.colored_label(MUTED, "What each mod requires hasn't been looked up."),
                Some(Ok(_)) => ui.colored_label(MUTED, "Requirements are CurseForge's for the exact files installed."),
                Some(Err(why)) => ui.colored_label(WARN, format!("What each mod requires is unknown. {why}")),
            };
            if panel.asking.is_some() {
                busy_line(ui, "Asking CurseForge...");
            }
            ui.horizontal_wrapped(|ui| {
                if ui.button("Review mods").clicked() {
                    acts.push(Act::OpenMods(profile.endpoint.clone()));
                }
                if ui
                    .add_enabled(!self.locked, egui::Button::new("Back up now"))
                    .on_hover_text("Backs up this server. Refresh once the backup has finished.")
                    .on_disabled_hover_text("Unlock to change this")
                    .clicked()
                {
                    acts.push(Act::Backup(profile.endpoint.clone()));
                }
                let files = profiles.iter().any(|p| p.files().next().is_some());
                if ui
                    .add_enabled(files && panel.asking.is_none(), egui::Button::new("Look up requirements"))
                    .on_hover_text("Asks CurseForge which mods the installed files require or conflict with.")
                    .on_disabled_hover_text("Needs an installed mod file the game has recorded")
                    .clicked()
                {
                    acts.push(Act::Requirements);
                }
            });
        });
    }

    fn compare_act(&mut self, panel: &mut Panel, ctx: &egui::Context, act: Act) {
        let place = |app: &App, endpoint: &str| app.engine.config().servers.iter().position(|s| s.endpoint == endpoint);
        match act {
            Act::Refresh => {
                panel.outcomes.clear();
                panel.read(&self.engine, ctx);
            }
            Act::OpenSettings(endpoint, key) => {
                if let Some(index) = place(self, &endpoint) {
                    if self.open_server_at(index, Some((Page::GameSettings, 0))) {
                        if let Some(key) = key {
                            self.settings.focus_compared_setting(key);
                        }
                        panel.open = false;
                    }
                }
            }
            Act::OpenLists => {
                self.tab = 3;
                panel.open = false;
            }
            Act::OpenMods(endpoint) => {
                if let Some(index) = place(self, &endpoint) {
                    if self.open_server_at(index, Some((Page::Mods, 0))) {
                        panel.open = false;
                    }
                }
            }
            Act::CopyMods(endpoint) => {
                if let Some(index) = place(self, &endpoint).filter(|_| !self.locked) {
                    self.dialog = Some(Dialog::copy_mods(index, endpoint, Some(panel.reference.clone())));
                }
            }
            Act::Backup(endpoint) => {
                if let Some(index) = place(self, &endpoint).filter(|_| !self.locked) {
                    let kind = crate::engine::BackupKind::Manual;
                    if let Err(why) = self.engine.backup_as(index, Some(&endpoint), kind) {
                        self.engine.toast_error(why);
                    }
                }
            }
            Act::Review(at, target) => self.add_to_review(panel, at, target..target + 1),
            Act::ReviewRow(at) => {
                let servers = panel.found.as_ref().map_or(0, |found| found.profiles.len());
                self.add_to_review(panel, at, 1..servers.max(1));
            }
            Act::Unreview(id) => {
                panel.review.remove(&id);
            }
            Act::Allow(at, target, on) => self.accept_difference(panel, ctx, at, target, on),
            Act::Apply => self.apply_comparison_review(panel, ctx),
            Act::Requirements => {
                let Some(found) = &panel.found else { return };
                let files: Vec<u64> = found.profiles.iter().flat_map(Profile::files).collect();
                let key = self.engine.config().curseforge_key.clone();
                panel.asking = Some(worker(ctx, move || crate::mods::file_relations(&key, &files)));
            }
        }
    }

    fn add_to_review(&self, panel: &mut Panel, at: usize, targets: Range<usize>) {
        if self.locked {
            return;
        }
        let Some(found) = &panel.found else { return };
        let Some(row) = found.rows.get(at) else { return };
        for target in targets {
            if panel.accepted.contains(&(at, target)) {
                continue;
            }
            if let (Some(profile), Ok(change)) = (found.profiles.get(target), model::change(row, target)) {
                panel.review.insert((profile.endpoint.clone(), row.key.clone()), change);
            }
        }
    }

    fn accept_difference(&self, panel: &mut Panel, ctx: &egui::Context, at: usize, target: usize, on: bool) {
        let Some(found) = &panel.found else { return };
        let Some(item) = found.rows.get(at).and_then(|row| model::allow(row, &found.profiles, target)) else {
            return;
        };
        let servers: HashSet<String> = {
            let config = self.engine.config();
            if config.no_save {
                drop(config);
                self.engine
                    .toast_error("Saving settings is switched off, so this difference can't be accepted.");
                return;
            }
            config.servers.iter().map(|s| s.endpoint.clone()).collect()
        };
        if on {
            let id = (found.profiles[target].endpoint.clone(), found.rows[at].key.clone());
            panel.review.remove(&id);
        }
        panel.allowing = Some(worker(ctx, move || model::save_allowed(&allowed_path(), &item, on, &servers)));
    }

    fn apply_comparison_review(&self, panel: &mut Panel, ctx: &egui::Context) {
        if self.locked || panel.applying.is_some() || panel.review.is_empty() {
            return;
        }
        let (engine, unlocked) = (self.engine.clone(), self.unlocked.clone());
        let review = std::mem::take(&mut panel.review);
        panel.outcomes.clear();
        panel.applying = Some(worker(ctx, move || apply(&engine, &batches(&engine, unlocked.as_deref(), review))));
    }
}

/// Whether two profiles' install folders are one, so they share their settings files. It can ask the disk.
fn one_install(a: &str, b: &str) -> bool {
    let (a, b) = (a.trim(), b.trim());
    !a.is_empty() && !b.is_empty() && crate::engine::same_folder(Path::new(a), Path::new(b))
}

/// The reviewed changes by server. Servers on one install have one file, so it is written for the first of them.
/// `unlocked` is the server whose settings the operator unlocked while it runs.
fn batches(engine: &Engine, unlocked: Option<&str>, review: BTreeMap<ChangeId, Change>) -> Vec<Batch> {
    let places: HashMap<String, (String, bool)> = {
        let config = engine.config();
        let place = |(index, s): (usize, &crate::config::Server)| {
            let open = unlocked == Some(s.local_name(index).as_str());
            (s.endpoint.clone(), (s.folder.clone(), open))
        };
        config.servers.iter().enumerate().map(place).collect()
    };
    let folder_of = |endpoint: &str| places.get(endpoint).map_or("", |(folder, _)| folder.as_str());
    let mut batches: Vec<Batch> = Vec::new();
    for ((endpoint, _), change) in review {
        let same = |batch: &Batch| batch.endpoint == endpoint || one_install(folder_of(&batch.endpoint), folder_of(&endpoint));
        match batches.iter().position(same) {
            Some(at) => {
                let batch = &mut batches[at];
                let same = batch.changes.iter().find(|kept| kept.key == change.key).map(|kept| *kept == change);
                match same {
                    None => batch.changes.push(change),
                    Some(true) => {}
                    Some(false) => batch.conflict = Some(change.name),
                }
            }
            None => batches.push(Batch {
                unlocked: places.get(&endpoint).is_some_and(|(_, open)| *open),
                endpoint,
                changes: vec![change],
                conflict: None,
            }),
        }
    }
    batches
}

#[cfg(test)]
mod tests {
    use super::*;

    const USER: &str = "GameUserSettings.ini";

    /// Two servers of one cluster, each with a GameUserSettings.ini in a folder of its own.
    fn cluster(ctx: &egui::Context, name: &str, texts: [&str; 2]) -> (App, crate::paths::OwnDir) {
        let app = crate::ui::tests::test_app(ctx);
        let root = crate::paths::own_dir(name);
        for (at, text) in texts.into_iter().enumerate() {
            let dir = {
                let mut config = app.engine.config();
                let server = &mut config.servers[at];
                server.folder = root.join(at.to_string()).to_string_lossy().into_owned();
                server.cluster_id = "one".into();
                server.ini_dir()
            };
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join(USER), text).unwrap();
        }
        app.engine.config().no_save = false;
        app.engine.use_test_settings_target(&root.join("settings.json"));
        (app, root)
    }

    fn on_disk(app: &App, at: usize) -> String {
        std::fs::read_to_string(app.engine.server(at).unwrap().ini_dir().join(USER)).unwrap()
    }

    /// Reads the cluster now, with every difference in `name` reviewed.
    fn reviewed(app: &App, name: &str) -> BTreeMap<ChangeId, Change> {
        let endpoints: Vec<String> = app.engine.config().servers.iter().map(|s| s.endpoint.clone()).collect();
        let targets = endpoints[1..].iter().cloned().collect();
        let (sources, port, repeatable) = sources(&app.engine, &endpoints[0], &targets);
        let profiles: Vec<Profile> = sources.iter().map(|source| Profile::read(source, port, &repeatable)).collect();
        assert_eq!(profiles[0].endpoint, endpoints[0], "the reference comes first");
        let rows = model::compare_settings(&profiles).rows;
        let row = rows.iter().find(|row| row.name == name).expect("the setting");
        (1..profiles.len())
            .filter_map(|target| {
                Some((
                    (profiles[target].endpoint.clone(), row.key.clone()),
                    model::change(row, target).ok()?,
                ))
            })
            .collect()
    }

    #[test]
    fn a_reviewed_setting_reaches_only_the_target_and_only_that_line() {
        let ctx = egui::Context::default();
        let first = "[ServerSettings]\nXPMultiplier=3\n";
        let (app, _root) = cluster(&ctx, "compare-apply", [first, "[ServerSettings]\nXPMultiplier=1\nMine=7\n"]);
        let batches = batches(&app.engine, None, reviewed(&app, "XPMultiplier"));
        assert_eq!(
            on_disk(&app, 1),
            "[ServerSettings]\nXPMultiplier=1\nMine=7\n",
            "a review writes nothing"
        );
        let done = apply(&app.engine, &batches);
        assert!(done.iter().all(|outcome| outcome.worked), "{}", done[0].text);
        assert_eq!(on_disk(&app, 1), "[ServerSettings]\nXPMultiplier=3\nMine=7\n");
        assert_eq!(on_disk(&app, 0), first);
    }

    #[test]
    fn a_file_changed_since_the_review_is_left_alone() {
        let ctx = egui::Context::default();
        let texts = ["[ServerSettings]\nXPMultiplier=3\n", "[ServerSettings]\nXPMultiplier=1\n"];
        let (app, _root) = cluster(&ctx, "compare-stale", texts);
        let batches = batches(&app.engine, None, reviewed(&app, "XPMultiplier"));
        let newer = "[ServerSettings]\nXPMultiplier=9\n";
        std::fs::write(app.engine.server(1).unwrap().ini_dir().join(USER), newer).unwrap();
        let done = apply(&app.engine, &batches);
        assert!(!done[0].worked && done[0].text.contains("changed since"), "{}", done[0].text);
        assert_eq!(on_disk(&app, 1), newer);
    }

    #[test]
    fn a_locked_running_server_is_refused_and_an_unlocked_one_gets_it_at_its_next_start() {
        let ctx = egui::Context::default();
        let texts = ["[ServerSettings]\nXPMultiplier=3\n", "[ServerSettings]\nXPMultiplier=1\n"];
        let (app, _root) = cluster(&ctx, "compare-running", texts);
        app.engine.config().lock_while_running = true;
        app.engine.live()[1].state = RunState::Running;
        let mut batches = batches(&app.engine, None, reviewed(&app, "XPMultiplier"));
        assert!(!apply(&app.engine, &batches)[0].worked);
        assert_eq!(on_disk(&app, 1), texts[1]);
        batches[0].unlocked = true;
        let done = apply(&app.engine, &batches);
        assert!(done[0].worked && done[0].text.contains("next start"), "{}", done[0].text);
        assert!(settings_file::waiting_for(&app.engine.server(1).unwrap(), USER));
    }

    #[test]
    fn servers_on_one_install_are_written_once() {
        let ctx = egui::Context::default();
        let texts = ["[ServerSettings]\nXPMultiplier=3\n", "[ServerSettings]\nXPMultiplier=1\n"];
        let (app, _root) = cluster(&ctx, "compare-shared", texts);
        {
            let mut config = app.engine.config();
            let mut twin = config.servers[1].clone();
            twin.endpoint = crate::config::new_id();
            config.servers.push(twin);
        }
        let review = reviewed(&app, "XPMultiplier");
        assert_eq!(review.len(), 2);
        let written = batches(&app.engine, None, review.clone());
        assert_eq!((written.len(), written[0].changes.len()), (1, 1));

        let mut review = review;
        review.values_mut().next_back().unwrap().seen = Some("9".into());
        let done = apply(&app.engine, &batches(&app.engine, None, review));
        assert!(
            done.len() == 1 && !done[0].worked,
            "two readings of one file are never settled by a guess"
        );
        assert_eq!(on_disk(&app, 1), texts[1]);
    }

    #[test]
    fn draft_projection_is_scalar_only_and_never_guesses_at_ambiguous_values() {
        let xp = crate::catalog::all().iter().find(|s| s.key == "XPMultiplier").unwrap();
        assert_eq!(
            draft_value(xp, "[Other]\nXPMultiplier=1\r[ServerSettings]\rxpmultiplier=2.50"),
            "2.5"
        );
        assert_eq!(draft_value(xp, "[Other]\nXPMultiplier=4"), "Game default");
        assert!(draft_value(xp, "[ServerSettings]\nXPMultiplier=1\nxpmultiplier=3").contains("Repeated"));
        assert!(!draft_value(xp, "[ServerSettings]\nXPMultiplier=private").contains("private"));
        assert!(draft_value(xp, &"a".repeat(256 * 1024 + 1)).contains("large draft"));
    }

    #[test]
    fn narrow_windows_keep_the_names_the_reference_and_one_more() {
        let narrow = columns(420.0, 12, 0);
        assert_eq!(narrow.others, 1..2);
        let wide = columns(1000.0, 12, 99);
        assert!(
            wide.others.len() > 2 && wide.others.end == 12,
            "the last page ends at the last server"
        );
        assert!(columns(1000.0, 1, 0).others.is_empty());
        for (shape, width) in [(narrow, 420.0), (wide, 1000.0)] {
            let used = shape.name + (shape.others.len() + 1) as f32 * (shape.cell + GAP);
            assert!(used <= width + 0.5, "{used} of {width}");
        }
    }

    #[test]
    fn a_close_with_changes_in_the_review_waits_for_an_answer() {
        let mut closing = false;
        assert!(
            settle_close(true, None, 0, &mut closing) && !closing,
            "nothing to lose closes at once"
        );
        assert!(
            !settle_close(true, None, 2, &mut closing) && closing,
            "a review is asked about first"
        );
        assert!(
            !settle_close(false, None, 2, &mut closing) && closing,
            "the question stays until it is answered"
        );
        assert!(
            !settle_close(false, Some(false), 2, &mut closing) && !closing,
            "keeping the review keeps the window"
        );
        closing = true;
        assert!(settle_close(false, Some(true), 2, &mut closing) && !closing);
        closing = true;
        assert!(
            !settle_close(false, None, 0, &mut closing) && !closing,
            "an applied review leaves nothing to ask"
        );
    }

    #[test]
    fn the_window_draws_each_view_from_a_comparison() {
        let ctx = egui::Context::default();
        let texts = ["[ServerSettings]\nXPMultiplier=3\n", "[ServerSettings]\nXPMultiplier=1\n"];
        let (mut app, _root) = cluster(&ctx, "compare-window", texts);
        app.engine.config().servers[0].mods = vec![101];
        let size = egui::vec2(1200.0, 900.0);
        let shared: Arc<Mutex<Panel>> = ctx.data_mut(|data| {
            data.get_temp_mut_or_insert_with::<Arc<Mutex<Panel>>>(egui::Id::unique("cluster-compare"), Arc::<Mutex<Panel>>::default)
                .clone()
        });
        lock(&shared).open = true;
        let began = std::time::Instant::now();
        while lock(&shared).found.is_none() {
            crate::ui::tests::draw_headless(&ctx, size, Vec::new(), &mut |ui| app.operations_compare(ui, 0));
            assert!(began.elapsed() < Duration::from_secs(20), "the comparison never came");
            std::thread::sleep(Duration::from_millis(10));
        }
        for view in [View::Settings, View::Mods, View::Checks] {
            lock(&shared).view = view;
            for _ in 0..3 {
                crate::ui::tests::draw_headless(&ctx, size, Vec::new(), &mut |ui| app.operations_compare(ui, 0));
            }
        }
        let panel = lock(&shared);
        assert_eq!(panel.found.as_ref().unwrap().profiles.len(), 2, "the cluster is chosen by itself");
        assert_eq!(panel.shown.as_ref().unwrap()[0].len(), 1);
        assert!(panel.findings.as_ref().unwrap()[0].iter().any(|finding| finding.risk == Risk::Note));
        drop(panel);

        // Filtering the grid must not hide pending changes or remove their controls.
        {
            let mut panel = lock(&shared);
            panel.view = View::Settings;
            panel.review = reviewed(&app, "XPMultiplier");
            panel.filter = "no-such-setting".into();
            panel.shown = None;
        }
        let filtered = crate::ui::tests::draw_headless(&ctx, size, vec![], &mut |ui| app.operations_compare(ui, 0));
        assert!(filtered.text.contains("No settings match."), "{}", filtered.text);
        assert!(filtered.named("Apply 1 change").is_some(), "{}", filtered.text);
        assert_eq!(on_disk(&app, 1), texts[1]);
    }
}
