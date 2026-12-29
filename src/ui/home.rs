//! The start page: every server at a glance, and anything that needs attention.
use super::client::{explained, Act};
use super::dialogs::Dialog;
use super::theme::*;
use super::{wizard, App};
use crate::checks;
use crate::config::Server;
use crate::engine::{Job, Live, State, Waiting};
use crate::mesa::Fetch;
use crate::process;
use eframe::egui::containers::menu::MenuButton;
use eframe::egui::{self, Align, Layout, Margin, RichText, Stroke, Ui, Vec2};
use std::borrow::Cow;
use std::path::Path;
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::time::{Duration, Instant};

/// The all-servers actions that ask first, because they take running servers down.
#[derive(Clone, PartialEq, Debug)]
pub enum Bulk {
    Restart,
    /// Only the running servers whose changes wait for a restart.
    RestartNeeded(Vec<String>),
    /// The servers whose automatic update waits for ArkAPI.
    UpdateAnyway(Vec<String>),
    UpdateRestart,
    UpdateStopped,
}

/// The switches that can be set on every server at once. Each asks first, as it replaces what each server had.
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Switch {
    KeepRunning,
    StopKeeping,
    AutoUpdate,
    StopAutoUpdate,
}

impl Switch {
    const ALL: [Switch; 4] = [Switch::KeepRunning, Switch::StopKeeping, Switch::AutoUpdate, Switch::StopAutoUpdate];

    /// The menu item, for `whom` such as "all servers".
    fn item(self, whom: &str) -> String {
        match self {
            Switch::KeepRunning => format!("Keep {whom} running..."),
            Switch::StopKeeping => format!("Turn off Keep running for {whom}..."),
            Switch::AutoUpdate => format!("Auto update {whom}..."),
            Switch::StopAutoUpdate => format!("Turn off auto update for {whom}..."),
        }
    }

    fn change(self, server: &mut Server) {
        match self {
            Switch::KeepRunning => server.auto_start = true,
            Switch::StopKeeping => server.auto_start = false,
            Switch::AutoUpdate => server.auto_update = true,
            Switch::StopAutoUpdate => server.auto_update = false,
        }
    }

    fn changes(self, server: &Server) -> bool {
        match self {
            Switch::KeepRunning => !server.auto_start,
            Switch::StopKeeping => server.auto_start,
            Switch::AutoUpdate => !server.auto_update,
            Switch::StopAutoUpdate => server.auto_update,
        }
    }

    /// Check the whole selection against the host before creating even the first
    /// draft. Snapshot the exact changes while the view is still locked.
    fn draft_remote(
        self,
        view: &mut crate::remote_host::View,
        cluster: Option<&str>,
        confirmed: &[String],
    ) -> Result<Vec<crate::remote_host::Draft>, &'static str> {
        let (field, value) = match self {
            Switch::KeepRunning => ("auto_start", true),
            Switch::StopKeeping => ("auto_start", false),
            Switch::AutoUpdate => ("auto_update", true),
            Switch::StopAutoUpdate => ("auto_update", false),
        };
        let loading = "Wait for the host to finish loading server settings, then try again.";
        if view.host_id.is_none() {
            return Err(loading);
        }
        let mut expected = confirmed.iter();
        let changed = "The host's server selection has changed. Review the servers and try again.";
        for server in &view.servers {
            let loaded = view.settings.get(&server.id).ok_or(loading)?;
            let settings = &loaded["settings"];
            if let Some(cluster) = cluster {
                if settings["launch_and_map"]["cluster_id"].as_str().ok_or(loading)? != cluster {
                    continue;
                }
            }
            let schedule = &settings["schedule"];
            if schedule["skip_multi"].as_bool().ok_or(loading)? || schedule[field].as_bool().ok_or(loading)? == value {
                continue;
            }
            if !loaded["revisions"]["schedule"].is_string() {
                return Err(loading);
            }
            if view.drafts.iter().any(|d| d.profile_id == server.id) {
                return Err("Save or discard pending edits on the affected servers before changing them together.");
            }
            if expected.next() != Some(&server.id) {
                return Err(changed);
            }
        }
        if expected.next().is_some() {
            return Err(changed);
        }
        let first = view.drafts.len();
        for id in confirmed {
            view.set_draft(id, "schedule", field, value.into());
        }
        view.generation += 1;
        Ok(view.drafts[first..].to_vec())
    }

    /// The question: how many servers change, how many are left out, and which of those that change were rolled
    /// back to an older version.
    fn text(self, changed: usize, left_out: usize, rolled_back: &[String]) -> String {
        let what = match self {
            Switch::KeepRunning => "Any that are stopped start within a few seconds, and they start again by themselves if they stop.",
            Switch::StopKeeping => "They no longer start again by themselves after a crash or a restart of this PC.",
            Switch::AutoUpdate => "They update by themselves when a new version comes out, restarting if they are running.",
            Switch::StopAutoUpdate => {
                "Turning this off cancels any active stop or restart countdown on these servers. Updates during scheduled restarts are controlled separately."
            }
        };
        let mut text = format!("{} will change. {what}", plural(changed, "server"));
        if self == Switch::AutoUpdate && !rolled_back.is_empty() {
            text.push_str(&format!(
                " {} went back to an older version, which the next update would replace.",
                rolled_back.join(", ")
            ));
        }
        if left_out > 0 {
            text.push_str(&format!(
                " {} left out of multi-server commands {} as {}.",
                plural(left_out, "server"),
                if left_out == 1 { "stays" } else { "stay" },
                if left_out == 1 { "it is" } else { "they are" }
            ));
        }
        text
    }
}

impl Bulk {
    fn title(&self) -> &'static str {
        match self {
            Bulk::Restart => "Restart all servers?",
            Bulk::RestartNeeded(_) => "Restart the servers that need it?",
            Bulk::UpdateAnyway(_) => "Update these servers now?",
            Bulk::UpdateRestart => "Reinstall and restart all servers?",
            Bulk::UpdateStopped => "Update all stopped servers?",
        }
    }

    /// What will happen, with how many servers it reaches: `restarting` running ones and `updating` stopped ones.
    fn text(&self, restarting: usize, updating: usize, config: &crate::config::Config) -> String {
        let order = if config.one_restart_at_a_time {
            "They restart one after another, each waiting until the one before is back up."
        } else if !config.one_start_at_a_time {
            "Startup management is off. All selected running servers can go offline together."
        } else if matches!(self, Bulk::UpdateRestart) {
            "They restart in groups. Servers that share an installation go offline together."
        } else {
            "The later ones stay online until there is room to restart them."
        };
        let minutes = config.restart_countdown;
        let warning = if !config.stop_countdown || minutes == 0 {
            "Players get no warning.".to_string()
        } else {
            let mut text = format!("The countdown lasts {}.", plural(minutes as usize, "minute"));
            if let Some(estimate) = config.rolling_warning(restarting, minutes) {
                text.push(' ');
                text.push_str(&estimate);
            }
            if config.skip_countdown_if_empty {
                text.push_str(" Servers confirmed empty can skip it.");
            }
            text
        };
        match self {
            Bulk::Restart if restarting == 0 => "No server is running, so there is nothing to restart.".to_string(),
            Bulk::Restart => format!(
                "{} will restart. {warning} {order} Stopped servers are left alone.",
                plural(restarting, "running server")
            ),
            Bulk::RestartNeeded(_) if restarting == 0 => "No running server needs a restart any more.".to_string(),
            Bulk::RestartNeeded(_) => format!(
                "{} with changes waiting will restart. {warning} {order} The others are left alone.",
                plural(restarting, "running server")
            ),
            Bulk::UpdateAnyway(_) if restarting + updating == 0 => "None of these servers can update right now.".to_string(),
            Bulk::UpdateAnyway(_) => {
                let mut text = String::new();
                if restarting > 0 {
                    text.push_str(&format!(
                        "{} will stop, update and start again. {warning} {order} ",
                        plural(restarting, "running server")
                    ));
                }
                if updating > 0 {
                    text.push_str(&format!(
                        "{} will be updated and stay stopped. ",
                        plural(updating, "stopped server")
                    ));
                }
                text + checks::PLUGINS_MAY_NOT_LOAD
            }
            Bulk::UpdateRestart if restarting + updating == 0 => "No server is installed yet, so there is nothing to update.".to_string(),
            Bulk::UpdateRestart => {
                let mut text = String::new();
                if restarting > 0 {
                    text.push_str(&format!(
                        "{} will stop, install the latest version and start again, even if it is already up to date. {warning} {order} ",
                        plural(restarting, "running server")
                    ));
                }
                if updating > 0 {
                    text.push_str(&format!("{} will be updated and stay stopped.", plural(updating, "stopped server")));
                }
                text.trim_end().to_string()
            }
            Bulk::UpdateStopped if updating == 0 => "No server is stopped and installed, so there is nothing to update.".to_string(),
            Bulk::UpdateStopped => format!(
                "{} will be updated one after another and stay stopped. Running servers are not touched.",
                plural(updating, "stopped server")
            ),
        }
    }

    fn button(&self, restarting: usize, updating: usize) -> String {
        match self {
            Bulk::Restart | Bulk::RestartNeeded(_) => format!("Restart {}", plural(restarting, "server")),
            Bulk::UpdateRestart => format!("Reinstall {}", plural(restarting + updating, "server")),
            Bulk::UpdateStopped | Bulk::UpdateAnyway(_) => format!("Update {}", plural(restarting + updating, "server")),
        }
    }
}

const FACTS_REFRESH: Duration = Duration::from_secs(3);

/// What the dashboard says while Windows draws the window on the CPU and the app fetches Mesa to
/// do it faster: the colour, the words and the button, if there is anything to say. `restart_now` is
/// whether the app can close and reopen at once without losing anything.
fn mesa_banner(fetch: &Fetch, hidden: bool, restart_now: bool) -> Option<(egui::Color32, String, Option<&'static str>)> {
    let slow = "Windows is drawing this window on the CPU, so it is slow for now. Mesa draws it about ten times faster";
    match fetch {
        Fetch::Idle => None,
        Fetch::Downloading(done) => Some((
            ACCENT,
            format!(
                "{slow}, and is downloading: {} of {}.",
                process::format_bytes(*done),
                process::format_bytes(crate::mesa::DOWNLOAD_SIZE)
            ),
            None,
        )),
        Fetch::Unpacking => Some((ACCENT, format!("{slow}, and is being unpacked."), None)),
        Fetch::Ready if restart_now => Some((
            GOOD,
            "Mesa is downloaded. Restart the app now and this window is drawn about ten times faster. Running servers keep running."
                .to_string(),
            Some("Restart now"),
        )),
        Fetch::Ready => Some((
            GOOD,
            "Mesa is downloaded. Close the app and open it again, and this window is drawn about ten times faster.".to_string(),
            None,
        )),
        Fetch::Failed(_) if hidden => None,
        Fetch::Failed(why) => Some((
            WARN,
            format!("{slow}, but it couldn't be downloaded: {why}. The app tries again each time it opens."),
            Some("Try again"),
        )),
    }
}

/// True when the app can close and reopen at once and lose nothing: servers outlive it, but a
/// countdown, job, backup, start, stop, queue or unsaved settings file would not.
fn restart_loses_nothing(live: &[Live], queued: usize, raw_unsaved: bool) -> bool {
    !raw_unsaved
        && queued == 0
        && live.iter().all(|l| {
            matches!(l.state, State::Stopped | State::Running)
                && l.countdown.is_none()
                && l.job.is_none()
                && !crate::engine::file_work_in_progress(l)
        })
}
/// Server table columns. The server's name takes what's left.
const STATE_COLUMN: f32 = 122.0;
const ONLINE_COLUMN: f32 = 76.0;
const CPU_COLUMN: f32 = 52.0;
const MEMORY_COLUMN: f32 = 84.0;
const SERVER_ROW: f32 = 44.0;
/// Space around a table's contents, sideways and up and down.
const TABLE_MARGIN: (i8, i8) = (14, 6);

/// A fixed width table cell. Numbers go to its right edge so they line up.
fn cell(ui: &mut Ui, width: f32, height: f32, align: Align, add: impl FnOnce(&mut Ui)) {
    let layout = if align == Align::Max {
        Layout::right_to_left(Align::Center)
    } else {
        Layout::left_to_right(Align::Center)
    };
    ui.allocate_ui_with_layout(Vec2::new(width, height), layout, |ui| {
        ui.set_min_size(Vec2::new(width, height));
        add(ui);
    });
}

fn button_width(ui: &Ui, text: &str) -> f32 {
    let font = egui::TextStyle::Button.resolve(ui.style());
    let width = ui.painter().layout_no_wrap(text.to_owned(), font, TEXT).size().x;
    (width + 2.0 * ui.spacing().button_padding.x).ceil()
}

const BULK_BUTTONS: [(&str, &str); 4] = [
    (icon::START, "Start all"),
    (icon::STOP, "Stop all"),
    (icon::REFRESH, "Restart all"),
    (icon::UPDATE, "Update all"),
];

/// Measure after Add server. Drop the four marks together before making the toolbar wrap.
fn bulk_icons_fit(ui: &Ui, cancel: &str) -> bool {
    let gap = ui.spacing().item_spacing.x;
    let mut width = button_width(ui, "More");
    for (mark, text) in BULK_BUTTONS {
        width += button_width(ui, &format!("{mark}  {text}")) + gap;
    }
    if !cancel.is_empty() {
        width += button_width(ui, cancel) + gap;
    }
    width <= ui.available_size_before_wrap().x
}

/// Keep the menu at the same right edge in every state. At the smallest page, take
/// space from the gaps and padding so even Cancel countdown stays beside Open.
fn table_columns(ui: &mut Ui) -> f32 {
    if ui.available_width() < 860.0 {
        ui.spacing_mut().item_spacing.x = 4.0;
        ui.spacing_mut().button_padding.x = 6.0;
    }
    let gap = ui.spacing().item_spacing.x;
    let running = button_width(ui, "Restart") + gap + button_width(ui, "Stop");
    let starting = button_width(ui, "Force stop") + gap + BUTTON_HEIGHT;
    let power = running.max(starting).max(button_width(ui, "Cancel countdown"));
    let actions = power + button_width(ui, "Open") + 2.0 * gap + MENU_SLOT;
    let others = STATE_COLUMN + ONLINE_COLUMN + CPU_COLUMN + MEMORY_COLUMN + actions;
    (ui.available_width() - f32::from(TABLE_MARGIN.0) * 2.0 - others - gap * 5.0).max(80.0)
}

const MENU_SLOT: f32 = 44.0;

pub(super) type ServerStatus = (Cow<'static, str>, egui::Color32, Option<State>);

/// A queue position or a problem takes the place of the normal process state.
/// The dashboard and rail must agree, including when the process is unresponsive.
pub(super) fn server_status(state: State, waiting: Option<&Waiting>, not_responding: bool, needs_folder: bool) -> ServerStatus {
    if let Some(job) = waiting.filter(|_| state == State::Stopped) {
        let label = match job.start_position {
            Some(position) => format!("Queued #{position}").into(),
            None if job.action == "update" => "Update queued".into(),
            None => "Queued".into(),
        };
        (label, LINK, None)
    } else if not_responding {
        ("Not responding".into(), BAD, None)
    } else if needs_folder && state == State::Stopped {
        ("Needs folder".into(), WARN, None)
    } else {
        (state.label().into(), state_colour(state), Some(state))
    }
}

pub(super) fn status_mark(painter: &egui::Painter, centre: egui::Pos2, status: &ServerStatus, back: egui::Color32) {
    if let Some(state) = status.2 {
        state_mark(painter, centre, state, back);
    } else {
        painter.circle_filled(centre, 7.0, back);
        painter.rect_filled(egui::Rect::from_center_size(centre, Vec2::splat(8.0)), 1.0, status.1);
    }
}

fn state_pill(ui: &mut Ui, status: &ServerStatus) {
    ui.allocate_ui_with_layout(Vec2::new(STATE_COLUMN, 22.0), Layout::left_to_right(Align::Center), |ui| {
        ui.spacing_mut().item_spacing.x = 5.0;
        let (rect, _) = ui.allocate_exact_size(Vec2::splat(14.0), egui::Sense::hover());
        status_mark(ui.painter(), rect.center(), status, CARD);
        pill(ui, &status.0, status.1);
    });
}

type HomeDiskFacts = (Vec<bool>, Option<String>, String);

/// One background disk check at a time; keep the last result while it runs.
#[derive(Default)]
pub struct HomeFacts {
    checked: Option<Instant>,
    identities: Vec<(String, String)>,
    pending: Option<Receiver<HomeFacts>>,
    installed: Vec<bool>,
    /// The least free space on any drive holding a server, and that drive.
    free: Option<u64>,
    drive: String,
}

struct Row {
    index: usize,
    id: egui::Id,
    waiting: Option<Waiting>,
    skip_multi: bool,
    name: String,
    map: String,
    cluster: String,
    max: u32,
    state: State,
    not_responding: bool,
    online: usize,
    /// None until the disk has first said.
    installed: Option<bool>,
    needs_folder: bool,
    job: Option<Job>,
    countdown: Option<u32>,
    update_available: bool,
    tool_access: Option<&'static str>,
    lobby: Option<crate::eos::Presence>,
    cpu: f32,
    memory: u64,
}

impl Row {
    fn can_start_in_group(&self) -> bool {
        self.state == State::Stopped && self.installed == Some(true) && !self.skip_multi && self.waiting.is_none()
    }
}

impl HomeFacts {
    fn shown(&self, home: bool) -> Option<HomeDiskFacts> {
        home.then(|| (self.installed.clone(), self.free.map(process::format_bytes), self.drive.clone()))
    }
}

/// The drive a folder is on, such as `D:`, or nothing for one without a letter.
fn drive_of(folder: &str) -> String {
    folder.chars().take(2).collect::<String>().to_ascii_uppercase()
}

/// The least free space across the drives holding `folders`, and which drive that is.
fn lowest_free<'a>(folders: impl Iterator<Item = &'a str>, free: impl Fn(&str) -> Option<u64>) -> Option<(u64, String)> {
    let mut drives: Vec<(String, &str)> = Vec::new();
    for folder in folders.filter(|folder| !folder.trim().is_empty()) {
        let drive = drive_of(folder);
        // A folder on the network has no letter to go by, so each is asked about.
        if !drive.ends_with(':') || !drives.iter().any(|(known, _)| *known == drive) {
            drives.push((drive, folder));
        }
    }
    let lowest = drives
        .into_iter()
        .filter_map(|(drive, folder)| Some((free(folder)?, drive)))
        .min_by_key(|(free, _)| *free)?;
    Some((lowest.0, if lowest.1.ends_with(':') { lowest.1 } else { String::new() }))
}

impl App {
    pub(super) fn refresh_home_facts(&mut self, ctx: &egui::Context) {
        self.refresh_home_facts_with(ctx, process::disk_free);
    }

    fn refresh_home_facts_with(&mut self, ctx: &egui::Context, disk_free: fn(&Path) -> Option<u64>) {
        if self.on_client() {
            // A host's folders are on the host, so nothing here looks at them; the host refuses a start it can't do.
            let count = self.engine.config().servers.len();
            self.home_facts.installed = vec![true; count];
            self.home_facts.free = None;
            return;
        }
        // Compared in place, so nothing is built on the frames where nothing has changed.
        let same = {
            let config = self.engine.config();
            let known = &self.home_facts.identities;
            known.len() == config.servers.len()
                && known
                    .iter()
                    .zip(&config.servers)
                    .all(|((endpoint, folder), s)| *endpoint == s.endpoint && *folder == s.folder)
        };
        if !same {
            // Disk facts are valid only for the profiles and folders that were checked.
            self.home_facts.identities = self
                .engine
                .config()
                .servers
                .iter()
                .map(|s| (s.endpoint.clone(), s.folder.clone()))
                .collect();
            self.home_facts.checked = None;
            self.home_facts.installed.clear();
            self.home_facts.free = None;
        }
        if let Some(pending) = &self.home_facts.pending {
            match pending.try_recv() {
                Ok(facts) => {
                    self.home_facts.pending = None;
                    if self.home_facts.checked.is_some() && facts.identities == self.home_facts.identities {
                        self.home_facts = facts;
                    }
                }
                Err(TryRecvError::Empty) => {
                    // What is on screen was let go of, so its answer is looked for even if it is the same again.
                    if self.home_facts.checked.is_none() {
                        ctx.request_repaint_after(no_faster(Duration::from_secs(1)));
                    }
                    return;
                }
                // It broke. Asked again when the next one is due, not at once, which would be on every frame.
                Err(TryRecvError::Disconnected) => {
                    self.home_facts.pending = None;
                    self.home_facts.checked = Some(Instant::now());
                }
            }
        }
        if self.home_facts.checked.is_some_and(|at| at.elapsed() < FACTS_REFRESH) {
            return;
        }
        let (sender, receiver) = mpsc::channel();
        self.home_facts.pending = Some(receiver);
        self.home_facts.checked = Some(Instant::now());
        let engine = self.engine.clone();
        let home = self.view == super::View::Home;
        let (before, ctx) = (self.home_facts.shown(home), ctx.clone());
        off_window(move || {
            let servers = engine.config().servers.clone();
            // No engine lock is held during any file or drive access.
            let lowest = lowest_free(servers.iter().map(|s| s.folder.as_str()), |folder| disk_free(Path::new(folder)));
            let facts = HomeFacts {
                identities: servers.iter().map(|s| (s.endpoint.clone(), s.folder.clone())).collect(),
                installed: servers.iter().map(Server::installed).collect(),
                free: lowest.as_ref().map(|(free, _)| *free),
                drive: lowest.map(|(_, drive)| drive).unwrap_or_default(),
                checked: Some(Instant::now()),
                ..HomeFacts::default()
            };
            // An answer that shows nothing new is picked up by the next frame there is, as one of its own would
            // double every frame of an idle window.
            let changed = facts.shown(home) != before;
            let _ = sender.send(facts);
            if changed {
                ctx.request_repaint();
            }
        });
    }

    fn rows(&self) -> Vec<Row> {
        let remote = self.client.as_ref().map(|link| {
            let view = crate::engine::lock(&link.session.view);
            (view.waiting.clone(), Self::remote_group_starts(&view))
        });
        let config = self.engine.config();
        let live = self.engine.live();
        let (mut waiting, eligible) = match remote {
            Some((mut jobs, eligible)) => (
                config.servers.iter().map(|server| jobs.remove(&server.endpoint)).collect(),
                Some(eligible),
            ),
            None => (self.engine.waiting_snapshot(&live), None),
        };
        config
            .tab_order()
            .into_iter()
            .map(|index| (index, &config.servers[index], &live[index]))
            .map(|(index, s, l)| Row {
                index,
                id: egui::Id::unique(("dashboard-server", std::sync::Arc::as_ptr(&self.engine), &s.endpoint)),
                waiting: waiting[index].take(),
                skip_multi: s.skip_multi || eligible.as_ref().is_some_and(|ids| !ids.contains(&s.endpoint)),
                name: s.name.clone(),
                map: s.map.clone(),
                cluster: s.cluster_id.clone(),
                max: s.max_players,
                state: l.state,
                not_responding: l.not_responding,
                online: self.remote_online(index).unwrap_or(l.players.len()),
                installed: self.home_facts.installed.get(index).copied(),
                needs_folder: !self.on_client() && s.folder.trim().is_empty(),
                job: l.job.clone(),
                countdown: l.countdown,
                update_available: l.update_available,
                tool_access: if !config.cli_enabled {
                    None
                } else if crate::ipc::controls(s) {
                    Some("AI can control")
                } else if crate::ipc::visible(s) {
                    Some("AI can watch")
                } else {
                    None
                },
                lobby: l.listing.as_ref().map(|found| found.presence.clone()),
                cpu: l.cpu,
                memory: l.memory,
            })
            .collect()
    }

    /// One table of servers, with a heading row so the figures need no labels of their own.
    fn server_table(&mut self, ui: &mut Ui, members: &[&Row]) {
        egui::Frame::new()
            .fill(CARD)
            .stroke(Stroke::new(1.0, LINE))
            .corner_radius(PANEL_RADIUS)
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.spacing_mut().item_spacing.y = 0.0;
                let name_width = table_columns(ui);
                let heading = |text: &str| RichText::new(text).small().color(MUTED);
                let top = egui::Frame::new()
                    .inner_margin(Margin::symmetric(TABLE_MARGIN.0, TABLE_MARGIN.1))
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.horizontal(|ui| {
                            cell(ui, name_width, 16.0, Align::Min, |ui| drop(ui.label(heading("Server"))));
                            cell(ui, STATE_COLUMN, 16.0, Align::Min, |ui| drop(ui.label(heading("State"))));
                            cell(ui, ONLINE_COLUMN, 16.0, Align::Max, |ui| drop(ui.label(heading("Online"))));
                            cell(ui, CPU_COLUMN, 16.0, Align::Max, |ui| drop(ui.label(heading("CPU"))));
                            cell(ui, MEMORY_COLUMN, 16.0, Align::Max, |ui| drop(ui.label(heading("Memory"))));
                        });
                    });
                let rect = top.response.rect;
                ui.painter().hline(rect.x_range(), rect.bottom(), Stroke::new(1.0, LINE));
                // Skip laying out server rows scrolled outside the viewport; keep exact row heights so
                // scrollbars and menu targeting remain unchanged on large clusters.
                let clip = ui.clip_rect();
                let width = ui.available_width();
                let width_px = width.round() as u32;
                let row_kind = |row: &Row| -> u8 {
                    let has_note = (row.countdown.is_some() && row.state == State::Stopping)
                        || (row.state == State::Running && row.waiting.is_some())
                        || row.update_available;
                    match (row.tool_access.is_some(), has_note) {
                        (false, _) => 0,
                        (true, false) => 1,
                        (true, true) => 2,
                    }
                };
                for (i, row) in members.iter().enumerate() {
                    let row_top = ui.cursor().top();
                    let kind = row_kind(row);
                    let height_key = ui.make_persistent_id(("home-row-height", kind, width_px));
                    let known: Option<f32> = if row.job.is_none() {
                        ui.data(|d| d.get_temp(height_key))
                    } else {
                        let job_key = ui.make_persistent_id(("home-job-row-height", row.index, width_px));
                        ui.data(|d| d.get_temp(job_key))
                    };
                    if let Some(height) = known.filter(|h| row_top + *h < clip.top() || row_top > clip.bottom()) {
                        let (_, skipped) = ui.allocate_space(Vec2::new(width, height));
                        self.card_rects.push(skipped);
                        continue;
                    }
                    // A salt alone still mixes in the row position. Keep the same menu and
                    // keyboard focus when a tab moves or another row scrolls out of view.
                    ui.scope_builder(egui::UiBuilder::new().scope_id(row.id), |ui| {
                        self.server_row(ui, row, name_width, i + 1 == members.len());
                    });
                    let measured = ui.cursor().top() - row_top;
                    if row.job.is_none() {
                        ui.data_mut(|d| d.insert_temp(height_key, measured));
                    } else {
                        let job_key = ui.make_persistent_id(("home-job-row-height", row.index, width_px));
                        ui.data_mut(|d| d.insert_temp(job_key, measured));
                    }
                }
            });
        ui.add_space(2.0);
    }

    fn server_row(&mut self, ui: &mut Ui, row: &Row, name_width: f32, last: bool) {
        let back = ui.painter().add(egui::Shape::Noop);
        let area = ui.scope_builder(egui::UiBuilder::new().sense(egui::Sense::click()), |ui| {
            // Selectable text would take the right click for itself.
            ui.style_mut().interaction.selectable_labels = false;
            self.server_row_body(ui, row, name_width);
        });
        let rect = area.response.rect;
        if area.response.contains_pointer() {
            ui.painter().set(back, egui::Shape::rect_filled(rect.shrink(3.0), 6, HOVER));
        }
        // The line under each server doubles as how full it is, so it reads down the table.
        let bottom = rect.bottom() - 1.0;
        if !last {
            ui.painter().hline(rect.x_range(), bottom, Stroke::new(1.0, LINE));
        }
        if row.online > 0 {
            let full = rect.left() + rect.width() * (row.online as f32 / row.max.max(1) as f32).min(1.0);
            ui.painter().hline(
                rect.left()..=full,
                bottom,
                Stroke::new(2.0, if row.state == State::Running { GOOD } else { MUTED }),
            );
        }
        // Names and the line under them are cut to fit the table, so the whole of it is here.
        let response = area.response.on_hover_ui(|ui| {
            ui.set_max_width(320.0);
            ui.label(RichText::new(&row.name).strong());
            ui.label(RichText::new(map_name(&row.map)).color(MUTED));
            if row.waiting.is_none() || row.state != State::Stopped {
                let (status, colour, _) = server_status(row.state, row.waiting.as_ref(), row.not_responding, row.needs_folder);
                ui.colored_label(colour, status.as_ref());
            }
            if let Some(job) = &row.waiting {
                let position = job.start_position.map(|n| format!(" #{n}")).unwrap_or_default();
                ui.label(RichText::new(format!("Queued{position} to {}", job.action)).color(LINK));
            }
            if let Some((text, colour)) = row
                .lobby
                .as_ref()
                .filter(|_| row.state == State::Running)
                .map(super::overview::lobby_status)
            {
                ui.label(RichText::new(text).color(colour));
            }
            ui.label(RichText::new("Double click to open, right click for more").color(MUTED));
        });
        self.card_rects.push(response.rect);
        if response.double_clicked() {
            self.open_server(row.index);
        }
        area_menu(&response, |ui| self.server_menu(ui, row.index));
    }

    fn server_row_body(&mut self, ui: &mut Ui, row: &Row, name_width: f32) {
        let figure = |text: String, running: bool| RichText::new(text).monospace().color(if running { TEXT } else { MUTED });
        let up = row.state == State::Running;
        let waiting = row.waiting.as_ref().filter(|_| up);
        let note = if let Some(left) = row.countdown.filter(|_| row.state == State::Stopping) {
            Some(format!("Stopping in {}:{:02}", left / 60, left % 60))
        } else if let Some(job) = waiting {
            Some(format!("Waiting to {}", job.action))
        } else if row.update_available {
            Some(format!("{}  Update available", icon::UPDATE))
        } else {
            None
        };
        let height = match (row.tool_access, &note) {
            (None, _) => SERVER_ROW,
            (Some(_), None) => 46.0,
            (Some(_), Some(_)) => 64.0,
        };
        egui::Frame::new()
            .inner_margin(Margin::symmetric(TABLE_MARGIN.0, TABLE_MARGIN.1))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal(|ui| {
                    cell(ui, name_width, height, Align::Min, |ui| {
                        if name_width >= 170.0 {
                            let (rect, _) = ui.allocate_exact_size(Vec2::splat(34.0), egui::Sense::hover());
                            paint_badge(ui.painter(), rect, &row.name, true);
                        }
                        ui.vertical(|ui| {
                            ui.spacing_mut().item_spacing.y = 0.0;
                            let font = egui::FontId::new(scale::LEAD, semibold());
                            let shown = ui.add(egui::Label::new(RichText::new(&row.name).font(font.clone())).truncate());
                            cut_hover(ui, shown, &row.name, font);
                            let small = egui::FontId::proportional(scale::SMALL);
                            let mut line = egui::text::LayoutJob::simple_singleline(map_name(&row.map).to_string(), small.clone(), MUTED);
                            // Its own colour and a gap set it apart, so it needs no separator mark.
                            if let Some((text, colour)) = row.lobby.as_ref().filter(|_| up).map(super::overview::lobby_status) {
                                let gap = if ui.available_width() < 150.0 { 6.0 } else { 14.0 };
                                line.append(text, gap, egui::TextFormat::simple(small, colour));
                            }
                            ui.add(egui::Label::new(line).truncate());
                        });
                    });
                    cell(ui, STATE_COLUMN, height, Align::Min, |ui| {
                        let status = server_status(row.state, row.waiting.as_ref(), row.not_responding, row.needs_folder);
                        if note.is_none() && row.tool_access.is_none() {
                            state_pill(ui, &status);
                            return;
                        }
                        ui.vertical(|ui| {
                            ui.spacing_mut().item_spacing.y = 2.0;
                            state_pill(ui, &status);
                            if let Some(note) = note {
                                let colour = if waiting.is_some() { LINK } else { WARN };
                                let text = note.strip_prefix(icon::UPDATE).unwrap_or(&note).trim_start();
                                spoken(
                                    ui.add(egui::Label::new(RichText::new(&note).small().color(colour)).truncate()),
                                    text,
                                );
                            }
                            if let Some(access) = row.tool_access {
                                pill(ui, access, MUTED);
                            }
                        });
                    });
                    cell(ui, ONLINE_COLUMN, height, Align::Max, |ui| {
                        drop(ui.label(figure(format!("{} / {}", row.online, row.max), up)))
                    });
                    let [cpu, memory] = load_texts(row.cpu, if up { row.memory } else { 0 });
                    cell(ui, CPU_COLUMN, height, Align::Max, |ui| drop(ui.label(figure(cpu, up))));
                    cell(ui, MEMORY_COLUMN, height, Align::Max, |ui| drop(ui.label(figure(memory, up))));
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        let padding = std::mem::replace(&mut ui.spacing_mut().button_padding.x, 12.0);
                        row_menu(ui, row.id, &row.name, |ui| self.server_menu(ui, row.index));
                        ui.spacing_mut().button_padding.x = padding;
                        if ui.button("Open").clicked() {
                            self.open_server(row.index);
                        }
                        // A press on Cancel must not land on Start if the update ends before release.
                        let actions = (
                            std::mem::discriminant(&row.state),
                            row.waiting.as_ref().map(|job| &job.action),
                            row.needs_folder,
                            row.installed,
                            row.countdown.is_some(),
                        );
                        ui.push_id(actions, |ui| match row.state {
                            State::Stopped if row.waiting.is_some() => {
                                self.cancel_waiting_button(ui, row.index, &row.name);
                            }
                            State::Stopped if row.needs_folder => {
                                if primary(ui, "Set up")
                                    .on_hover_text("Choose the install folder on Overview")
                                    .clicked()
                                {
                                    self.open_server_at(row.index, Some((super::Page::Overview, 0)));
                                }
                            }
                            State::Stopped if row.installed == Some(false) => {
                                if primary(ui, "Install").clicked() && !self.client_act(Some(row.index), Act::Update { validate: false }) {
                                    self.engine.update(row.index, false);
                                }
                            }
                            State::Stopped => {
                                let why = self
                                    .host_refusal("start", row.index)
                                    .or_else(|| row.installed.is_none().then(|| super::overview::LOOKING.to_owned()));
                                let start = ui.add_enabled(why.is_none(), styled("Start", Look::Primary));
                                if explained(start, why.as_deref()).clicked() {
                                    self.request_start_server(row.index);
                                }
                            }
                            State::Running => {
                                let why = self.host_refusal("stop", row.index);
                                let stop = ui.add_enabled(why.is_none(), egui::Button::new("Stop"));
                                if explained(stop, why.as_deref()).clicked() {
                                    self.dialog = Some(Dialog::stop(Some(row.index), false));
                                }
                                if waiting.is_some() {
                                    self.cancel_waiting_button(ui, row.index, &row.name);
                                } else {
                                    let why = self.host_refusal("restart", row.index);
                                    let restart = ui.add_enabled(why.is_none(), egui::Button::new("Restart"));
                                    if explained(restart, why.as_deref()).clicked() {
                                        self.dialog = Some(Dialog::stop(Some(row.index), true));
                                    }
                                }
                            }
                            State::Updating | State::Installing => {
                                if ui.button("Cancel").clicked() {
                                    if self.on_client() {
                                        self.client_cancel_update(row.index);
                                    } else {
                                        self.engine.cancel_job(row.index);
                                    }
                                }
                            }
                            State::Starting => {
                                let why = self.host_refusal("kill", row.index);
                                if explained(danger_if(ui, why.is_none(), "Force stop"), why.as_deref()).clicked() {
                                    self.dialog = Some(Dialog::Kill(row.index));
                                }
                                busy(ui);
                            }
                            State::Stopping if row.countdown.is_some() => {
                                if ui.button("Cancel countdown").clicked() {
                                    if self.on_client() {
                                        self.client_cancel_countdown(row.index);
                                    } else {
                                        self.engine.cancel_countdown(row.index);
                                    }
                                }
                            }
                            _ => {
                                busy(ui);
                            }
                        });
                    });
                });
                if let Some(job) = &row.job {
                    ui.add_space(4.0);
                    super::overview::job_view(ui, job);
                }
            });
    }

    pub(super) fn cancel_waiting_button(&mut self, ui: &mut Ui, index: usize, name: &str) {
        let why = self.client_why("cancelQueued");
        let label = format!("Cancel queued work for {name}");
        let button = ui.add_enabled(why.is_none(), egui::Button::new("Cancel"));
        if spoken(button, &label)
            .on_hover_text(label)
            .on_disabled_hover_text(why.unwrap_or_default())
            .clicked()
        {
            self.cancel_server_queue(index);
        }
    }

    pub(super) fn cancel_server_queue(&mut self, index: usize) {
        if self.on_client() {
            self.client_cancel_waiting(index);
        } else {
            self.engine.cancel_waiting(index);
        }
    }

    /// Why the host of the server at `index` can't be asked for `operation` now, or None. Always None on this PC.
    pub(super) fn host_refusal(&self, operation: &str, index: usize) -> Option<String> {
        if !self.on_client() {
            return None;
        }
        let id = self.engine.config().servers.get(index)?.endpoint.clone();
        self.client_why_for(operation, &id)
    }

    fn cluster_heading(&mut self, ui: &mut Ui, cluster: &str, members: &[&Row]) {
        ui.horizontal(|ui| {
            ui.label(
                RichText::new(format!("Cluster {cluster} ({})", plural(members.len(), "server")))
                    .small()
                    .strong()
                    .color(MUTED),
            );
            // Greyed out when pressing would change nothing, as with the buttons for every server.
            let idle = members.iter().any(|r| r.state == State::Stopped && r.installed != Some(false));
            let active = members.iter().any(|r| matches!(r.state, State::Running | State::Starting));
            let why = self.client_why("start");
            let ready = why.is_none() && members.iter().any(|r| r.can_start_in_group());
            if ui
                .add_enabled(ready, egui::Button::new("Start"))
                .on_disabled_hover_text(if let Some(why) = why {
                    why
                } else if members.iter().any(|row| row.installed.is_none()) {
                    super::overview::LOOKING.into()
                } else {
                    "No server in this cluster is ready to start".into()
                })
                .clicked()
                && !self.client_start_all(Some(cluster))
            {
                self.engine
                    .start_all_known(Some(cluster), &self.home_facts.identities, &self.home_facts.installed);
            }
            let why = self.client_why("bulkStopAll");
            if ui
                .add_enabled(active && why.is_none(), egui::Button::new("Stop"))
                .on_disabled_hover_text(why.as_deref().unwrap_or("No server in this cluster is running"))
                .clicked()
            {
                self.dialog = Some(Dialog::stop_cluster(cluster));
            }
            let why = self.client_why("bulkUpdateAll");
            if ui
                .add_enabled((idle || active) && why.is_none(), egui::Button::new("Update"))
                .on_disabled_hover_text(why.as_deref().unwrap_or("No server in this cluster is installed yet"))
                .clicked()
            {
                self.ask_update_all(Some(cluster));
            }
            MenuButton::new("More").config(menu_config()).ui(ui, |ui| {
                for switch in Switch::ALL {
                    if menu_item(ui, &switch.item("these servers")) {
                        self.dialog = Some(Dialog::SwitchAll {
                            switch,
                            cluster: Some(cluster.to_string()),
                        });
                    }
                }
                menu_line(ui);
                let why = self.client_why("bulkKillAll");
                if menu_danger(ui, why.is_none(), "Force stop cluster", why.as_deref().unwrap_or_default()) {
                    self.dialog = Some(Dialog::KillCluster(cluster.to_string()));
                }
            });
        });
    }

    /// The confirm step for a switch set on every server, or every one of a cluster, but those left out of
    /// multi-server commands. True once it should close.
    pub(super) fn switch_all_dialog(&mut self, ui: &mut Ui, switch: Switch, cluster: Option<&str>) -> bool {
        let meant = |s: &Server| cluster.is_none_or(|c| s.cluster_id == c);
        let (changed, left_out, rolled_back) = {
            let config = self.engine.config();
            let group = || config.servers.iter().filter(|s| meant(s));
            let changing = || group().filter(|s| !s.skip_multi && switch.changes(s));
            let rolled_back: Vec<String> = changing()
                .filter(|s| !s.rollback_manifest.is_empty())
                .map(|s| s.name.clone())
                .collect();
            // Only those it would have changed are worth a word.
            (
                changing().count(),
                group().filter(|s| s.skip_multi && switch.changes(s)).count(),
                rolled_back,
            )
        };
        let whom = cluster.map_or("all servers".to_string(), |c| format!("cluster {c}"));
        let on_host = self
            .client
            .as_ref()
            .map(|link| format!(" on {}", link.host_name()))
            .unwrap_or_default();
        let title = format!("{}{on_host}?", switch.item(&whom).trim_end_matches('.'));
        if self.on_client() {
            if closable_title(ui, title) {
                return true;
            }
        } else {
            dialog_title(ui, title);
        }
        ui.label(switch.text(changed, left_out, &rolled_back));
        let mut close = false;
        super::dialogs::actions(ui, |ui| {
            // Keeping them running is worth pressing with nothing to change, as it ends a pause left by stopping one.
            let label = format!("Change {}", plural(changed, "server"));
            let (enabled, label) = if switch == Switch::KeepRunning && !self.on_client() {
                (true, "Keep them running")
            } else {
                (changed > 0, label.as_str())
            };
            let pressed = ui.add_enabled(enabled, styled(label, Look::Primary)).clicked();
            if pressed && self.on_client() {
                // On a host's screens each server's switch becomes a draft for the host, saved at once.
                close = self.client_switch_all(switch, cluster);
            } else if pressed {
                // Auto update switched off here calls off a countdown just as the server's own switch does.
                self.engine.change_servers(|s| !s.skip_multi && meant(s), |s| switch.change(s));
                if switch == Switch::KeepRunning {
                    self.engine.end_auto_start_pauses(cluster);
                }
                self.touched();
                self.engine.toast(format!("Done for {whom}"));
                close = true;
            }
            close |= ui.button("Cancel").clicked();
        });
        close
    }

    /// On a host's screens: each server the switch changes gets it as a draft for the host, and every one of them is
    /// saved to the host at once.
    fn client_switch_all(&mut self, switch: Switch, cluster: Option<&str>) -> bool {
        let Some(link) = self.client.as_ref() else { return false };
        if let Some(why) = self.client_why("profileEdit") {
            self.engine.toast_error(why);
            return false;
        }
        let changing: Vec<String> = self
            .engine
            .config()
            .servers
            .iter()
            .filter(|s| !s.skip_multi && cluster.is_none_or(|c| s.cluster_id == c) && switch.changes(s))
            .map(|s| s.endpoint.clone())
            .collect();
        if self.locked || changing.is_empty() {
            return false;
        }
        let result = switch.draft_remote(&mut crate::remote_host::lock(&link.session.view), cluster, &changing);
        let drafts = match result {
            Ok(drafts) => drafts,
            Err(why) => {
                self.engine.toast_error(why);
                return false;
            }
        };
        link.session.send(crate::remote_host::Command::PersistDrafts);
        for draft in drafts {
            link.session.send(crate::remote_host::Command::SaveSwitch(Box::new(
                crate::remote_host::DashboardSwitch {
                    draft,
                    cluster: cluster.map(str::to_owned),
                },
            )));
        }
        true
    }

    /// The dashboard's More menu on a host's screens: the same changes to every server, each sent to the host.
    fn client_more_menu(&mut self, ui: &mut Ui, idle: bool, active: bool) {
        for switch in Switch::ALL {
            if menu_item(ui, &switch.item("all servers")) {
                self.dialog = Some(Dialog::SwitchAll { switch, cluster: None });
            }
        }
        menu_line(ui);
        if menu_item_if(
            ui,
            idle || active,
            "Reinstall all, even if current...",
            "No server is installed yet",
        ) {
            self.dialog = Some(Dialog::Bulk {
                kind: Bulk::UpdateRestart,
                cluster: None,
            });
        }
        if menu_item_if(ui, idle, "Update all stopped servers...", "No server is stopped") {
            self.dialog = Some(Dialog::Bulk {
                kind: Bulk::UpdateStopped,
                cluster: None,
            });
        }
        menu_line(ui);
        use super::client::pages::Built;
        if menu_item(ui, "Cancel all countdowns") {
            self.client_cancel_countdowns();
        }
        for (label, kind) in [
            ("Cancel waiting updates", "updates"),
            ("Cancel waiting starts", "starts"),
            ("Cancel waiting restarts", "restarts"),
        ] {
            let why = self.client_why("cancelQueue");
            if menu_item_if(ui, why.is_none(), label, why.as_deref().unwrap_or_default()) {
                self.client_send(None, Built::cancel_queue(kind, label));
            }
        }
        menu_line(ui);
        let why = self.client_why("bulkKillAll");
        if menu_danger(ui, why.is_none(), "Force stop all", why.as_deref().unwrap_or_default()) {
            self.dialog = Some(Dialog::KillAll);
        }
    }

    /// The questions of the dashboard's menus that change every server, on a host's screens. True once closed.
    pub(super) fn client_home_dialog(&mut self, ctx: &egui::Context, dialog: &Dialog) -> bool {
        use super::client::pages::Built;
        match dialog {
            Dialog::KillAll => drop(self.client_send(None, Built::kill_all(None))),
            Dialog::KillCluster(cluster) => drop(self.client_send(None, Built::kill_all(Some(cluster)))),
            Dialog::SwitchAll { switch, cluster } => {
                let (switch, cluster) = (*switch, cluster.clone());
                let mut close = false;
                let shown = modal(ctx, "host-switch-all", |ui| {
                    ui.set_width(460.0);
                    close = self.switch_all_dialog(ui, switch, cluster.as_deref());
                });
                return close || shown.should_close();
            }
            Dialog::Bulk {
                kind: Bulk::UpdateStopped,
                cluster,
            } => {
                let host = self.client.as_ref().map(|link| link.host_name()).unwrap_or_default();
                let stopped: Vec<usize> = {
                    let config = self.engine.config();
                    let live = self.engine.live();
                    config
                        .servers
                        .iter()
                        .zip(live.iter())
                        .enumerate()
                        .filter(|(_, (s, l))| {
                            l.state == State::Stopped && !s.skip_multi && cluster.as_deref().is_none_or(|c| s.cluster_id == c)
                        })
                        .map(|(index, _)| index)
                        .collect()
                };
                let mut answer = None;
                let shown = modal(ctx, "host-update-stopped", |ui| {
                    ui.set_width(460.0);
                    if closable_title(ui, format!("Update {} on {host}?", plural(stopped.len(), "stopped server"))) {
                        answer = Some(false);
                        return;
                    }
                    ui.label("Each is updated on the host, one after another. Running servers are left as they are.");
                    let verb = format!("Update on {host}");
                    let buttons = button_row(ui, &[("Cancel", Look::Plain), (verb.as_str(), Look::Primary)]);
                    if buttons[1].clicked() {
                        answer = Some(true);
                    } else if buttons[0].clicked() {
                        answer = Some(false);
                    }
                });
                if answer == Some(true) {
                    for index in stopped {
                        self.client_act(Some(index), Act::Update { validate: false });
                    }
                }
                return answer.is_some() || shown.should_close();
            }
            _ => return false,
        }
        true
    }

    /// `idle` and `active` come from the rows the page was just built from: some server is ready to start, some is running.
    fn more_menu(&mut self, ui: &mut Ui, idle: bool, active: bool) {
        if self.on_client() {
            self.client_more_menu(ui, idle, active);
            return;
        }
        for switch in Switch::ALL {
            if menu_item(ui, &switch.item("all servers")) {
                self.dialog = Some(Dialog::SwitchAll { switch, cluster: None });
            }
        }
        menu_line(ui);
        if menu_item_if(
            ui,
            idle || active,
            "Reinstall all, even if current...",
            "No server is installed yet",
        ) {
            self.dialog = Some(Dialog::Bulk {
                kind: Bulk::UpdateRestart,
                cluster: None,
            });
        }
        if menu_item_if(ui, idle, "Update all stopped servers...", "No server is stopped and installed") {
            self.dialog = Some(Dialog::Bulk {
                kind: Bulk::UpdateStopped,
                cluster: None,
            });
        }
        menu_line(ui);
        if menu_item(ui, "Cancel all countdowns") {
            self.engine.cancel_countdowns();
            self.engine.toast("Countdowns cancelled");
        }
        if menu_item(ui, "Cancel waiting updates") {
            self.engine.cancel_queued(true);
            self.engine.toast("Waiting updates cancelled");
        }
        if menu_item(ui, "Cancel waiting starts") {
            self.engine.cancel_queued(false);
            self.engine.toast("Waiting starts cancelled");
        }
        if menu_item(ui, "Cancel waiting restarts") {
            self.engine.cancel_restarts();
            self.engine.toast("Waiting restarts cancelled");
        }
        menu_line(ui);
        if menu_item(ui, "Open servers folder") {
            let folder = self.engine.config().default_servers_folder();
            self.open_folder(&folder.to_string_lossy());
        }
        self.tools_menu(ui);
        menu_line(ui);
        if menu_danger(ui, true, "Force stop all", "") {
            self.dialog = Some(Dialog::KillAll);
        }
    }

    /// How many servers a bulk action reaches: the running ones it restarts and the stopped ones it only updates.
    fn bulk_counts(&self, kind: &Bulk, cluster: Option<&str>) -> (usize, usize) {
        let restarting = self.engine.count_in_states(cluster, &[State::Running, State::Starting]);
        match kind {
            Bulk::Restart => (restarting, 0),
            Bulk::RestartNeeded(endpoints) => (self.engine.check_restart_count(endpoints), 0),
            Bulk::UpdateAnyway(endpoints) => {
                let states: Vec<_> = {
                    let config = self.engine.config();
                    let live = self.engine.live();
                    let asked = |server: &Server| endpoints.contains(&server.endpoint);
                    config
                        .servers
                        .iter()
                        .zip(live.iter())
                        .filter(|(server, _)| asked(server))
                        .map(|(_, entry)| entry.state)
                        .collect()
                };
                let count = |state| states.iter().filter(|at| **at == state).count();
                (count(State::Running), count(State::Stopped))
            }
            Bulk::UpdateRestart => (restarting, self.stopped_installed_count(cluster)),
            Bulk::UpdateStopped => (0, self.stopped_installed_count(cluster)),
        }
    }

    /// Stopped servers an all-servers action reaches that are installed, by what the last background check
    /// of the disk found, so counting never waits on a drive. Only the click itself looks at the disk again.
    fn stopped_installed_count(&self, cluster: Option<&str>) -> usize {
        // Taken apart from the state check, as the settings and the live state are locked in a set order elsewhere.
        let group: Vec<usize> = {
            let config = self.engine.config();
            config
                .tab_order()
                .into_iter()
                .filter(|i| !config.servers[*i].skip_multi && cluster.is_none_or(|c| config.servers[*i].cluster_id == c))
                .collect()
        };
        group
            .into_iter()
            .filter(|i| self.engine.state_of(*i) == Some(State::Stopped) && self.home_facts.installed.get(*i).copied().unwrap_or(true))
            .count()
    }

    /// The confirm step for the buttons that restart or update every server. True once it should close.
    pub(super) fn bulk_dialog(&mut self, ui: &mut Ui, kind: &Bulk, cluster: Option<&str>) -> bool {
        // Counting looks at each server's files, so it is done about once a second, not every frame. The restarts
        // needed are known already, and counted anew, so the number is always the one the button acts on.
        let id = ui.make_persistent_id(("bulk-counts", std::mem::discriminant(kind), cluster));
        let now = ui.input(|i| i.time);
        let cached = ui
            .data(|d| d.get_temp::<(f64, (usize, usize))>(id))
            .filter(|(at, _)| now - at < 1.0 && !matches!(kind, Bulk::RestartNeeded(_)));
        let (restarting, updating) = cached.map_or_else(
            || {
                let counts = self.bulk_counts(kind, cluster);
                ui.data_mut(|d| d.insert_temp(id, (now, counts)));
                counts
            },
            |(_, counts)| counts,
        );
        ui.ctx().request_repaint_after(no_faster(Duration::from_secs(1)));
        dialog_title(ui, kind.title());
        ui.label(kind.text(restarting, updating, &self.engine.config()));
        let mut close = false;
        // Like every pop-up: the main button is added first and lands on the right, Cancel left of it.
        super::dialogs::actions(ui, |ui| {
            if danger_if(ui, restarting + updating > 0, &kind.button(restarting, updating)).clicked() {
                match kind {
                    Bulk::Restart => self.engine.restart_all(cluster, false),
                    Bulk::RestartNeeded(endpoints) | Bulk::UpdateAnyway(endpoints) => {
                        let fix = if matches!(kind, Bulk::UpdateAnyway(_)) {
                            checks::Fix::UpdateAnyway(endpoints.clone())
                        } else {
                            checks::Fix::RestartNeeded(endpoints.clone())
                        };
                        if let Err(error) = self.engine.apply_check_fix(&fix, |_| true, crate::engine::CheckConfirmation::Group) {
                            self.engine.toast(error);
                        }
                    }
                    Bulk::UpdateRestart => self.engine.restart_all(cluster, true),
                    Bulk::UpdateStopped => self.engine.update_stopped(cluster),
                }
                close = true;
            }
            close |= ui.button("Cancel").clicked();
        });
        close
    }

    /// Asks first when this would stop servers players are on.
    pub(super) fn ask_update_all(&mut self, cluster: Option<&str>) {
        if self.client_act(
            None,
            Act::UpdateAll {
                cluster: cluster.map(str::to_owned),
                at_once: false,
            },
        ) {
            return;
        }
        if self.engine.update_all_asks_steam(cluster) {
            return;
        }
        match self.engine.running_to_update(cluster) {
            0 => self.engine.update_all_as(cluster, true),
            running => {
                self.dialog = Some(Dialog::UpdateAll {
                    cluster: cluster.map(str::to_string),
                    running,
                    one_first: self.engine.updates_several_installs(cluster).then_some(true),
                })
            }
        }
    }

    pub(super) fn home(&mut self, ui: &mut Ui) {
        self.card_rects.clear();
        let rows = self.rows();
        let help = if rows.is_empty() {
            ""
        } else if rows.iter().any(|row| row.needs_folder && row.state == State::Stopped) {
            "Choose Set up beside a server to select its install folder."
        } else {
            "Open a server to manage it, or use Go to (Ctrl+K) to find a server or task."
        };
        page_title(ui, "Server dashboard", help);
        let fetch = if self.mesa_tip { crate::mesa::state() } else { Fetch::Idle };
        let hidden = self.engine.config().mesa_tip_hidden;
        let restart_now = fetch == Fetch::Ready && {
            let (queued, raw_unsaved) = (self.engine.queued(), self.settings.drafts_unsaved() || self.settings.unsaved());
            !self.file_work_running()
                && self.update_lost_on_close().is_none()
                && restart_loses_nothing(&self.engine.live(), queued, raw_unsaved)
        };
        if let Some((colour, text, action)) = mesa_banner(&fetch, hidden, restart_now) {
            if banner(ui, colour, &text, action) {
                if restart_now && !self.file_work_running() {
                    // Nothing is lost, so the close warning about leaving the app closed doesn't apply.
                    self.reopen = true;
                    self.close_confirmed = true;
                    ui.ctx().send_viewport_cmd(egui::ViewportCommand::Close);
                } else if fetch != Fetch::Ready {
                    crate::mesa::fetch_in_background(super::redraw::wake);
                }
            }
            if matches!(fetch, Fetch::Failed(_)) {
                ui.horizontal(|ui| {
                    ui.hyperlink_to("Get Mesa by hand", crate::mesa::DOWNLOAD_PAGE).on_hover_text(
                        "Put opengl32.dll and libgallium_wgl.dll from its x64 folder in a folder named mesa beside ark-server-hub.exe",
                    );
                    if ui.link("Don't show this again").clicked() {
                        self.engine.config().mesa_tip_hidden = true;
                        self.engine.save_soon();
                    }
                });
            }
        }
        if self.broke > 0
            && banner(
                ui,
                BAD,
                "Something went wrong in the background, so part of the app may have stopped working. Servers keep running.",
                Some("Restart the app"),
            )
        {
            self.reopen = true;
            ui.ctx().send_viewport_cmd(egui::ViewportCommand::Close);
        }
        if rows.is_empty() {
            card(ui, |ui| {
                let remote = if let Some(link) = &self.client {
                    use crate::remote_host::Conn;
                    let conn = crate::engine::lock(&link.session.view).machine.conn.clone();
                    if !conn.is_live() {
                        let host = link.host_name();
                        let status = match conn {
                            Conn::Connecting => format!("Connecting to {host}…"),
                            Conn::Reconnecting { .. } => format!("Reconnecting to {host}…"),
                            _ => format!("Server list unavailable for {host}"),
                        };
                        card_title(ui, &status);
                        return;
                    }
                    !link.session.host.is_this_pc()
                } else {
                    false
                };
                if ui.available_width() >= 820.0 {
                    let art = if remote { Art::RemoteHost } else { Art::FirstServer };
                    art.beside(ui, 96.0);
                }
                // Beside a button that can't be pressed, being asked to add one here leads nowhere.
                if remote && self.client_why("profileImport").is_some() {
                    let host = self.client.as_ref().map(|link| link.host_name()).unwrap_or_default();
                    card_title(ui, &format!("{host} has no servers yet"));
                    let help = format!("Open Ark Server Hub on {host} and choose Add server there. The server then shows up here.");
                    ui.label(RichText::new(help).color(MUTED));
                    return;
                }
                card_title(
                    ui,
                    if remote {
                        "Add a server on this host"
                    } else {
                        "Add your first server"
                    },
                );
                let help = if remote {
                    "Create a new server or import an existing one on this host. Review the settings before adding it."
                } else {
                    "Start a new world or import a server you already have. You can review the settings before adding it."
                };
                ui.label(RichText::new(help).color(MUTED));
                ui.horizontal_wrapped(|ui| {
                    self.add_server_button(ui);
                    MenuButton::new("More")
                        .config(menu_config())
                        .ui(ui, |ui| self.more_menu(ui, false, false));
                });
            });
            return;
        }
        ui.horizontal_wrapped(|ui| {
            self.add_server_button(ui);
            let waiting = if self.on_client() {
                self.client_waiting_count()
            } else {
                rows.iter().filter(|row| row.waiting.is_some()).count()
            };
            let cancel = if waiting > 0 {
                format!("Cancel all waiting ({waiting})")
            } else {
                String::new()
            };
            let icons = bulk_icons_fit(ui, &cancel);
            let [start, stop, restart, update] = BULK_BUTTONS;
            let action = |ui: &mut Ui, enabled, (mark, text): (&str, &str)| {
                if icons {
                    icon_button_if(ui, enabled, mark, text, Look::Plain)
                } else {
                    ui.add_enabled(enabled, egui::Button::new(text))
                }
            };
            // Start before Stop, as on each server, and the menu of the rest last.
            let idle = rows.iter().any(|r| r.state == State::Stopped && r.installed != Some(false));
            let active = rows.iter().any(|r| matches!(r.state, State::Running | State::Starting));
            let why = self.client_why("start");
            if action(ui, why.is_none() && rows.iter().any(Row::can_start_in_group), start)
                .on_hover_text("Queue stopped servers in tab order. The host controls startup pacing in App settings.")
                .on_disabled_hover_text(if let Some(why) = why {
                    why
                } else if rows.iter().any(|row| row.installed.is_none()) {
                    super::overview::LOOKING.into()
                } else {
                    "No server is ready to start".into()
                })
                .clicked()
                && !self.client_start_all(None)
            {
                self.engine
                    .start_all_known(None, &self.home_facts.identities, &self.home_facts.installed);
            }
            let why = self.client_why("bulkStopAll");
            if action(ui, active && why.is_none(), stop)
                .on_disabled_hover_text(why.as_deref().unwrap_or("No server is running"))
                .clicked()
            {
                self.dialog = Some(Dialog::stop(None, false));
            }
            let why = self.client_why("bulkRestartAll");
            if action(ui, active && why.is_none(), restart)
                .on_hover_text("Restart the running servers using your countdown and startup settings")
                .on_disabled_hover_text(why.as_deref().unwrap_or("No server is running"))
                .clicked()
            {
                self.dialog = Some(Dialog::Bulk {
                    kind: Bulk::Restart,
                    cluster: None,
                });
            }
            let why = self.client_why("bulkUpdateAll");
            if action(ui, (idle || active) && why.is_none(), update)
                .on_hover_text(if self.engine.config().shared_cache {
                    "Downloads the update once and copies it to each outdated installation."
                } else {
                    "Updates outdated installations and restarts affected running servers."
                })
                .on_disabled_hover_text(why.as_deref().unwrap_or("No server is installed yet"))
                .clicked()
            {
                self.ask_update_all(None);
            }
            let why = self.client_why("cancelQueue");
            if waiting > 0
                && ui
                    .add_enabled(why.is_none(), egui::Button::new(cancel))
                    .on_hover_text("Cancel queued starts, updates and restarts. A stop already counting down will still finish.")
                    .on_disabled_hover_text(why.unwrap_or_default())
                    .clicked()
            {
                if self.on_client() {
                    self.client_send(None, super::client::pages::Built::cancel_queue("all", "Cancel every waiting job"));
                } else {
                    self.engine.cancel_queue();
                }
            }
            MenuButton::new("More")
                .config(menu_config())
                .ui(ui, |ui| self.more_menu(ui, idle, active));
        });
        if let Some(reason) = self.start_wait_reason() {
            let action = self.startup_settings_supported().then_some("Startup settings");
            if banner(ui, LINK, &reason, action) {
                self.open_general_section(ui.ctx(), "Starting servers");
            }
        }
        egui::ScrollArea::vertical().auto_shrink(false).show(ui, |ui| {
            let running = rows.iter().filter(|r| r.state == State::Running).count();
            let online: usize = rows.iter().map(|r| r.online).sum();
            let mut figures = vec![
                (format!("{running} / {}", rows.len()), "servers running".to_string()),
                (online.to_string(), "players online".to_string()),
            ];
            if let Some(free) = self.home_facts.free {
                let drive = &self.home_facts.drive;
                let label = if drive.is_empty() {
                    "free disk space".to_string()
                } else {
                    format!("free on drive {}", drive.trim_end_matches(':'))
                };
                figures.push((process::format_bytes(free), label));
            }
            // Copied first, so the address lock isn't held while the settings are locked.
            let public = crate::engine::lock(&self.engine.public_ip).clone();
            if let Some(ip) = public {
                figures.push((
                    crate::net::shown_ip(&ip, self.engine.config().hide_public_ip),
                    "public address".to_string(),
                ));
            }
            stat_strip(ui, &figures);
            if let Some(status) = self.engine.official_status() {
                ui.label(RichText::new(format!("Official network: {status}")).small().color(MUTED));
            }
            // Stable ordering keeps tab order inside each cluster. Walk the groups once instead of
            // scanning every server again for each heading.
            let mut ordered: Vec<&Row> = rows.iter().collect();
            ordered.sort_by_key(|row| (row.cluster.is_empty(), row.cluster.as_str()));
            for members in ordered.chunk_by(|a, b| a.cluster == b.cluster) {
                let cluster = members[0].cluster.as_str();
                if !cluster.is_empty() {
                    self.cluster_heading(ui, cluster, members);
                } else if members.len() != rows.len() {
                    ui.label(RichText::new("Other servers").small().strong().color(MUTED));
                }
                self.server_table(ui, members);
            }
        });
    }

    fn add_server_button(&mut self, ui: &mut Ui) {
        let why = self.client_why("profileImport");
        let add = icon_button_if(ui, why.is_none(), icon::ADD, "Add server", Look::Primary);
        if explained(add, why.as_deref()).clicked() {
            if self.on_client() {
                self.client_open_import(3);
            } else {
                self.wizard = Some(wizard::Wizard::default());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn remote_bulk_switch_checks_every_target_before_staging_only_the_confirmed_changes() {
        use crate::remote_host::{RemoteServer, View};
        use serde_json::json;

        let mut view = View {
            host_id: Some("host".into()),
            ..View::default()
        };
        for id in ["one", "two", "excluded", "other"] {
            view.servers.push(RemoteServer {
                id: id.into(),
                name: id.into(),
                map: String::new(),
                state: "stopped".into(),
                players: 0,
            });
            let cluster = if id == "other" { "B" } else { "A" };
            view.settings.insert(
                id.into(),
                json!({"settings": {
                    "launch_and_map": {"cluster_id": cluster},
                    "schedule": {"skip_multi": id == "excluded", "auto_update": false}
                }, "revisions": {"schedule": "r1"}}),
            );
        }
        let ids = ["one".into(), "two".into()];
        let stage = |view: &mut View| Switch::AutoUpdate.draft_remote(view, Some("A"), &ids);
        let missing = view.settings.remove("two").unwrap();
        assert!(stage(&mut view).is_err());
        assert!(view.drafts.is_empty());
        view.settings.insert("two".into(), missing);
        assert!(view.set_draft("two", "identity_and_network", "port", json!(7779)));
        assert!(stage(&mut view).is_err());
        assert_eq!(view.drafts.len(), 1);
        assert_eq!(view.drafts[0].field, "port");
        view.drafts.clear();
        assert!(Switch::AutoUpdate.draft_remote(&mut view, None, &ids).is_err());
        assert!(view.drafts.is_empty());
        assert!(view.set_draft("other", "identity_and_network", "port", json!(7781)));
        let queued = stage(&mut view).unwrap();
        assert_eq!(queued.len(), 2);
        assert_eq!(queued, view.drafts[1..]);
        assert_eq!(view.drafts[0].profile_id, "other");
        for id in &ids {
            assert_eq!(view.draft(id, "schedule", "auto_update").unwrap().value, true);
        }
    }

    #[test]
    fn a_dashboard_press_cannot_cross_a_change_in_server_state() {
        use crate::ui::tests::{draw_headless, test_app, TALL};
        let ctx = egui::Context::default();
        let mut app = test_app(&ctx);
        let mut row = app.rows().remove(0);
        let mut frame = |state, events| {
            row.state = state;
            draw_headless(&ctx, TALL, events, &mut |ui| app.server_row_body(ui, &row, 180.0))
        };
        let pos = frame(State::Updating, vec![]).named("Cancel").unwrap().3.unwrap().center();
        let press = |pressed| egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        };
        frame(State::Updating, vec![egui::Event::PointerMoved(pos)]);
        frame(State::Updating, vec![press(true)]);
        let changed = frame(State::Running, vec![]);
        assert!(changed.named("Stop").unwrap().3.unwrap().contains(pos));
        frame(State::Running, vec![press(false)]);
        assert!(app.dialog.is_none());
    }

    #[test]
    fn dashboard_status_never_marks_a_problem_as_healthy() {
        let start = Waiting {
            action: "start".into(),
            start_position: Some(2),
        };
        let update = Waiting {
            action: "update".into(),
            start_position: None,
        };
        assert_eq!(
            server_status(State::Stopped, Some(&start), false, true),
            ("Queued #2".into(), LINK, None)
        );
        assert_eq!(
            server_status(State::Stopped, Some(&update), false, false),
            ("Update queued".into(), LINK, None)
        );
        assert_eq!(
            server_status(State::Stopped, None, false, true),
            ("Needs folder".into(), WARN, None)
        );
        assert_eq!(
            server_status(State::Running, Some(&update), true, false),
            ("Not responding".into(), BAD, None)
        );
        // A queued job on a running server is a separate note, not its process state.
        assert_eq!(
            server_status(State::Running, Some(&update), false, false),
            ("Running".into(), GOOD, Some(State::Running))
        );
    }

    #[test]
    fn dashboard_toolbar_reserves_room_for_the_queue_before_adding_icons() {
        let ctx = egui::Context::default();
        apply(&ctx);
        let mut frame = ctx.run_ui(egui::RawInput::default(), |ui| {
            let cancel = "Cancel all waiting (12)";
            ui.set_width(1200.0);
            ui.horizontal_wrapped(|ui| {
                assert!(bulk_icons_fit(ui, cancel));
                ui.add_space(600.0);
                assert!(bulk_icons_fit(ui, ""));
                assert!(!bulk_icons_fit(ui, cancel));
                ui.add_space(300.0);
                assert!(!bulk_icons_fit(ui, ""));
            });
        });
        frame.textures_delta.clear();
    }

    #[test]
    fn the_mesa_banner_follows_the_download() {
        assert_eq!(mesa_banner(&Fetch::Idle, false, true), None);
        let (colour, text, action) = mesa_banner(&Fetch::Downloading(12 * 1024 * 1024), false, true).unwrap();
        assert!(
            colour == ACCENT
                && action.is_none()
                && text.contains(&process::format_bytes(12 * 1024 * 1024))
                && text.contains(&process::format_bytes(crate::mesa::DOWNLOAD_SIZE)),
            "{text}"
        );
        assert!(mesa_banner(&Fetch::Unpacking, false, true).unwrap().1.contains("unpacked"));
        // Good news shows even when the failure note was hidden.
        let (colour, text, action) = mesa_banner(&Fetch::Ready, true, true).unwrap();
        assert!(
            colour == GOOD && action == Some("Restart now") && text.contains("Running servers keep running"),
            "{text}"
        );
        // A restart would lose something, so the manual route with its warning is described instead.
        let (colour, text, action) = mesa_banner(&Fetch::Ready, false, false).unwrap();
        assert!(colour == GOOD && action.is_none() && text.contains("open it again"), "{text}");
        let failed = Fetch::Failed("status 404".to_string());
        for restart_now in [false, true] {
            let (colour, text, action) = mesa_banner(&failed, false, restart_now).unwrap();
            assert!(
                colour == WARN && action == Some("Try again") && text.contains("status 404"),
                "{text}"
            );
            assert_eq!(mesa_banner(&failed, true, restart_now), None);
        }
    }

    #[test]
    fn mesa_restart_is_offered_only_when_nothing_is_lost() {
        let at = |state| Live { state, ..Live::default() };
        assert!(restart_loses_nothing(&[], 0, false));
        assert!(restart_loses_nothing(&[at(State::Running), at(State::Stopped)], 0, false));
        for busy in [State::Starting, State::Stopping, State::Updating, State::Installing, State::Busy] {
            assert!(!restart_loses_nothing(&[at(State::Running), at(busy)], 0, false), "{busy:?}");
        }
        assert!(!restart_loses_nothing(
            &[Live {
                countdown: Some(60),
                ..at(State::Running)
            }],
            0,
            false
        ));
        assert!(!restart_loses_nothing(
            &[Live {
                job: Some(Job::new("Downloading")),
                ..at(State::Stopped)
            }],
            0,
            false
        ));
        assert!(!restart_loses_nothing(
            &[Live {
                backing_up: true,
                ..at(State::Running)
            }],
            0,
            false
        ));
        assert!(!restart_loses_nothing(&[at(State::Stopped)], 1, false));
        assert!(!restart_loses_nothing(&[at(State::Stopped)], 0, true));
    }

    #[test]
    fn mesa_restart_waits_for_an_independent_settings_zip() {
        let live = Live {
            state: State::Running,
            settings_zip: true,
            ..Live::default()
        };
        assert!(!live.backing_up);
        assert!(!restart_loses_nothing(&[live], 0, false));
    }

    #[test]
    fn bulk_confirms_say_how_many_servers_they_reach() {
        let mut settings = crate::config::Config {
            one_restart_at_a_time: true,
            restart_countdown: 15,
            ..Default::default()
        };
        let restart = Bulk::Restart.text(3, 0, &settings);
        assert!(restart.starts_with("3 running servers will restart."), "{restart}");
        assert!(restart.contains("15 minutes") && restart.contains("one after another, each waiting"));
        assert!(restart.contains("all 3 servers can take up to 45 minutes"));
        settings.one_restart_at_a_time = false;
        settings.one_start_at_a_time = false;
        settings.stop_countdown = false;
        let none = Bulk::Restart.text(2, 0, &settings);
        assert!(none.contains("no warning") && !none.contains("15 minutes"), "{none}");
        assert!(none.contains("go offline together") && !none.contains("stay online"));
        settings.one_start_at_a_time = true;
        settings.stop_countdown = true;
        settings.restart_countdown = 0;
        assert!(Bulk::Restart.text(2, 0, &settings).contains("no warning"));
        settings.restart_countdown = 1;
        settings.skip_countdown_if_empty = true;
        let alone = Bulk::Restart.text(1, 0, &settings);
        assert!(
            alone.contains("1 minute.") && alone.contains("until there is room") && alone.contains("can skip"),
            "{alone}"
        );
        let both = Bulk::UpdateRestart.text(2, 1, &settings);
        assert!(both.contains("share an installation"));
        assert!(
            both.contains("2 running servers will stop") && both.contains("1 stopped server will be updated and stay stopped"),
            "{both}"
        );
        assert!(Bulk::UpdateRestart.text(0, 4, &settings).starts_with("4 stopped servers"));
        assert!(Bulk::UpdateStopped
            .text(0, 2, &settings)
            .starts_with("2 stopped servers will be updated"));
        assert!(Bulk::Restart.text(0, 0, &settings).starts_with("No server"));
        assert_eq!(Bulk::Restart.button(3, 0), "Restart 3 servers");
        assert_eq!(Bulk::UpdateRestart.button(2, 1), "Reinstall 3 servers");
        assert_eq!(Bulk::UpdateStopped.button(0, 1), "Update 1 server");
        for kind in [Bulk::Restart, Bulk::UpdateRestart, Bulk::UpdateStopped] {
            assert!(kind.title().ends_with('?'));
        }
    }

    fn waiting() -> (App, mpsc::Sender<HomeFacts>) {
        let mut app = App::with_context(&egui::Context::default(), Some(PathBuf::from("unused.png")), None);
        let identities = app
            .engine
            .config()
            .servers
            .iter()
            .map(|s| (s.endpoint.clone(), s.folder.clone()))
            .collect();
        let (sender, receiver) = mpsc::channel();
        app.home_facts = HomeFacts {
            identities,
            checked: Some(Instant::now() - FACTS_REFRESH),
            pending: Some(receiver),
            ..HomeFacts::default()
        };
        (app, sender)
    }

    #[test]
    fn the_headline_is_the_drive_with_the_least_room() {
        let free = |folder: &str| match &folder[..2] {
            "C:" => Some(500),
            "D:" => Some(20),
            _ => None,
        };
        let asked = std::cell::Cell::new(0);
        let counted = |folder: &str| {
            asked.set(asked.get() + 1);
            free(folder)
        };
        let folders = ["C:/One", "", "c:/Two", "D:/Three", "Z:/Gone"];
        assert_eq!(lowest_free(folders.into_iter(), counted), Some((20, "D:".into())));
        assert_eq!(asked.get(), 3, "each drive once");
        assert_eq!(lowest_free(["Z:/Gone"].into_iter(), free), None);
        let share = |_: &str| Some(7);
        assert_eq!(
            lowest_free(["//box/share"].into_iter(), share),
            Some((7, String::new())),
            "a share has no letter to show"
        );
    }

    /// Draws nothing, but takes the facts in as a frame does, and waits for the check that starts.
    fn facts_frame(app: &mut App, ctx: &egui::Context) {
        // egui tells of a request only once a frame has gone by since the last one.
        for _ in 0..3 {
            ctx.run_ui(egui::RawInput::default(), |_| {}).textures_delta.clear();
        }
        app.home_facts.checked = app.home_facts.checked.map(|_| Instant::now() - FACTS_REFRESH);
        // Other tests can move the real drive across a displayed free-space boundary.
        let fixed_space = |_: &Path| Some(10_u64 << 30);
        app.refresh_home_facts_with(ctx, fixed_space);
        for _ in 0..500 {
            if app.home_facts.pending.is_none() {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
            app.refresh_home_facts_with(ctx, fixed_space);
        }
        assert!(app.home_facts.pending.is_none(), "the check never answered");
        // It asks for its frame just after it answers.
        std::thread::sleep(Duration::from_millis(100));
    }

    #[test]
    fn a_check_that_finds_the_same_asks_for_no_frame_and_one_that_differs_does() {
        let ctx = egui::Context::default();
        let mut app = super::super::tests::test_app(&ctx);
        let root = crate::paths::own_dir("home-install-facts");
        app.engine.config().servers[0].folder = root.0.to_string_lossy().into_owned();
        let asked = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let count = asked.clone();
        ctx.set_request_repaint_callback(move |_| {
            count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        });
        let frames = || asked.swap(0, std::sync::atomic::Ordering::SeqCst);
        // Past the frames egui draws again by itself at first.
        facts_frame(&mut app, &ctx);
        app.home_facts = HomeFacts::default();
        frames();
        facts_frame(&mut app, &ctx);
        assert!(frames() > 0, "the first answer is shown at once");
        facts_frame(&mut app, &ctx);
        frames();
        for _ in 0..3 {
            facts_frame(&mut app, &ctx);
        }
        assert_eq!(frames(), 0, "the same again is no reason to draw");
        let server = app.engine.server(0).unwrap();
        std::fs::create_dir_all(server.win64()).unwrap();
        std::fs::write(server.server_exe(), "").unwrap();
        facts_frame(&mut app, &ctx);
        assert!(frames() > 0, "the newly installed server is drawn");
        app.refresh_home_facts(&ctx);
        assert_eq!(app.home_facts.installed.first(), Some(&true));
    }

    #[test]
    fn a_check_that_breaks_isnt_started_again_on_every_frame() {
        let (mut app, sender) = waiting();
        drop(sender);
        for _ in 0..5 {
            app.refresh_home_facts(&egui::Context::default());
            assert!(app.home_facts.pending.is_none(), "started again at once");
        }
        assert!(app.home_facts.checked.is_some(), "and again when the next is due");
    }

    #[test]
    fn a_slow_home_check_never_waits_or_starts_another_check() {
        let (mut app, sender) = waiting();
        app.home_facts.free = Some(123);
        for _ in 0..10 {
            app.refresh_home_facts(&egui::Context::default());
        }
        assert_eq!(app.home_facts.free, Some(123), "keep the previous result while checking");
        assert!(
            sender
                .send(HomeFacts {
                    identities: app.home_facts.identities.clone(),
                    checked: Some(Instant::now()),
                    free: Some(456),
                    ..HomeFacts::default()
                })
                .is_ok(),
            "the original worker must still own the one pending check"
        );
        app.refresh_home_facts(&egui::Context::default());
        assert_eq!(app.home_facts.free, Some(456));
        assert!(app.home_facts.pending.is_none());
    }

    #[test]
    fn a_moved_or_replaced_server_discards_old_disk_facts() {
        for replacement in [false, true] {
            let (mut app, sender) = waiting();
            app.home_facts.installed = vec![true];
            let old_identities = app.home_facts.identities.clone();
            if replacement {
                app.engine.config().servers[0].endpoint.push_str("-replacement");
            } else {
                app.engine.config().servers[0].folder.push_str("-moved");
            }
            app.refresh_home_facts(&egui::Context::default());
            assert!(app.home_facts.installed.is_empty());
            assert!(sender
                .send(HomeFacts {
                    identities: old_identities,
                    checked: Some(Instant::now()),
                    free: Some(123),
                    ..HomeFacts::default()
                })
                .is_ok());
            app.refresh_home_facts(&egui::Context::default());
            assert_ne!(app.home_facts.free, Some(123), "old server results cannot become current");
        }
    }
}
