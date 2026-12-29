//! One server's control room: what it's doing, how to join, and the main actions.
use super::client::pages::Built;
use super::client::{explained, Act};
use super::dialogs::Dialog;
use super::theme::*;
use super::{put_back, App, Page};
use crate::checks;
use crate::config::Server;
use crate::engine::{Job, Live, State};
use crate::eos::Presence;
use crate::import::MAPS;
use crate::process;
use crate::steam;
use eframe::egui::{self, Color32, RichText, Ui};
use std::time::{Duration, Instant};

/// Check now rests this long after a check, the same gap the servers' turns keep.
const CHECK_NOW_GAP: Duration = Duration::from_secs(30);
const BUILD_REFRESH: Duration = Duration::from_secs(10);

pub(super) fn branch_needs_approval(server: &Server, branch: &str) -> bool {
    !steam::branch_is_public(branch)
        && !server
            .steam_auto_branch
            .as_ref()
            .is_some_and(|(folder, approved)| folder == &server.folder && approved.eq_ignore_ascii_case(branch))
}

/// How long a frame trusts what the disk said about whether a running server needs a restart.
const RESTART_CHECK_AGE: Duration = Duration::from_secs(2);
/// A typed install folder not kept yet, for the server with this id.
pub(super) struct FolderDraft {
    pub(super) endpoint: String,
    widget: egui::Id,
    pub(super) text: String,
    /// Drawn this frame: a box on a page no longer shown can't report losing focus.
    drawn: bool,
}

/// Whether a file or folder is there, as `on_disk` says but asked off the interface thread. Until the first
/// answer it counts as there, as Open and Start check again when clicked.
pub(super) fn on_disk_later(ui: &Ui, path: impl AsRef<std::path::Path>, entry: Entry) -> bool {
    known_on_disk(ui, path, entry).unwrap_or(true)
}

/// The short words for a lobby result, here and on Home.
pub(super) fn lobby_status(presence: &Presence) -> (&'static str, Color32) {
    match presence {
        Presence::Listed => ("In the lobby", GOOD),
        Presence::Missing => ("Not in the lobby", WARN),
        Presence::Unknown(_) => ("Couldn't check", MUTED),
    }
}

fn checked_text(age: Duration) -> String {
    match age.as_secs() / 60 {
        0 => "Checked just now".to_string(),
        minutes => format!("Checked {} ago", plural(minutes as usize, "minute")),
    }
}

struct Snapshot {
    state: State,
    online: usize,
    job: Option<Job>,
    cpu: f32,
    memory: u64,
    uptime: Option<u64>,
    next_restart: Option<String>,
    next_countdown: Option<String>,
    timed_restart: Option<u64>,
    next_backup: Option<u64>,
    update_available: bool,
    restart_needed: bool,
    not_responding: bool,
}

/// A saved map as the list shows it: its name, and its mod if it has one.
fn saved_map_label(saved: &crate::config::SavedMap) -> String {
    match saved.mod_id {
        Some(id) => format!("{} (mod {id})", saved.name),
        None => saved.name.clone(),
    }
}

/// Whether the server program is on disk, asked of the disk once a second rather than on every frame.
fn installed(ui: &Ui, server: &Server) -> bool {
    !server.folder.is_empty() && on_disk_later(ui, server.server_exe(), Entry::File)
}

/// What typing in the map mod box does to the saved ID: empty clears it, a number sets it, and
/// anything else (None) leaves it alone so a stray letter doesn't erase it.
fn map_mod_edit(text: &str) -> Option<Option<u64>> {
    let text = text.trim();
    if text.is_empty() {
        Some(None)
    } else {
        text.parse().ok().map(Some)
    }
}

/// Why a greyed field can't be changed right now.
const BUSY_HELP: &str = "This can't change while the server is running or updating.";

/// Why an action that needs to know whether the server is installed waits a moment.
pub(super) const LOOKING: &str = "Looking at the server's files";

impl App {
    fn snapshot(&mut self, ui: &Ui, index: usize, server: &Server) -> Snapshot {
        // This reads the ini files' dates, so it is asked again every couple of seconds, off the interface thread.
        let restart_needed = !self.on_client()
            && asked_later(ui, ("restart-needed", server.endpoint.as_str()), RESTART_CHECK_AGE, || {
                // Copy what the check reads and let go of the lock before it touches the disk.
                let probe = self.engine.live().get(index).map(|l| Live {
                    state: l.state,
                    applied_line: l.applied_line.clone(),
                    applied_ini: l.applied_ini,
                    ..Live::default()
                });
                let server = server.clone();
                move || probe.is_some_and(|probe| checks::needs_restart(&server, &probe))
            })
            .unwrap_or(false);
        // Forecast with the saved host countdown, never an unsaved App settings draft.
        let warning = server.restart_enabled.then(|| self.update_countdown_settings()).flatten();
        let live = self.engine.live();
        // A server a background copy just removed reads as an idle default for the frame it takes to leave.
        let gone = Live::default();
        let l = live.get(index).unwrap_or(&gone);
        let plan = warning.and_then(|(minutes, _)| crate::supervise::restart_forecast(server, Some(l), chrono::Local::now(), minutes));
        Snapshot {
            state: l.state,
            online: self.remote_online(index).unwrap_or(l.players.len()),
            job: l.job.clone(),
            cpu: l.cpu,
            memory: l.memory,
            uptime: l.started.map(|t| t.elapsed().as_secs()),
            next_restart: plan.map(|(restart, _)| restart.format("%a %H:%M").to_string()),
            next_countdown: plan.map(|(_, countdown)| countdown.format("%a %H:%M").to_string()),
            timed_restart: l.timed_restart_in().map(|left| left.as_secs()),
            next_backup: l.next_backup.map(|t| t.saturating_duration_since(Instant::now()).as_secs()),
            update_available: l.update_available,
            not_responding: l.not_responding,
            restart_needed,
        }
    }

    pub(super) fn start_wait_reason(&self) -> Option<String> {
        if self.on_client() {
            self.client_start_wait_reason()
        } else {
            self.engine.start_wait_reason()
        }
    }

    fn waiting_action(&self, index: usize) -> Option<String> {
        if self.on_client() {
            self.client_waiting(index)
        } else {
            self.engine.waiting_for(index).map(str::to_owned)
        }
    }

    /// Local desktop start with mod launch review: routine safe starts proceed immediately,
    /// while mod warnings or an active empty-list hold open the review dialog first.
    pub(super) fn request_start_server(&mut self, index: usize) {
        if self.on_client() {
            self.start_server(index);
            return;
        }
        let Some(server) = self.engine.server(index) else { return };
        if server.start_hold().is_some() {
            self.start_server(index);
            return;
        }
        let findings = self.engine.mod_launch_warnings(&server);
        if findings.is_empty() {
            self.start_server(index);
            return;
        }
        let revision = self.engine.mod_review_revision(&server);
        self.dialog = Some(Dialog::mod_warning(index, &server, findings, revision));
    }

    /// Start, stop and the rest, on the bar over every page of a server. It sits in a row that
    /// fills from the right, so the main action comes first.
    pub(super) fn server_controls(&mut self, ui: &mut Ui, index: usize) {
        // Drawn on every page of a server on every frame, so only the program's path is copied out, not the whole server.
        let exe = {
            let config = self.engine.config();
            let Some(server) = config.servers.get(index) else { return };
            (!server.folder.trim().is_empty()).then(|| server.server_exe())
        };
        let (state, countdown) = self
            .engine
            .live()
            .get(index)
            .map_or((State::Stopped, None), |l| (l.state, l.countdown));
        // Closer still where the bar is narrow.
        ui.spacing_mut().item_spacing.x = ui.spacing().item_spacing.x.min(8.0);
        // With no folder there is nothing to look at. Until the disk has first said, the buttons stay grey
        // rather than change under the pointer.
        let needs_folder = exe.is_none() && !self.on_client();
        let installed = if self.on_client() {
            // A host's files are on the host, so nothing here looks for them; it refuses a start it can't do.
            Some(true)
        } else {
            match exe.filter(|_| state == State::Stopped) {
                Some(exe) => known_on_disk(ui, exe, Entry::File),
                None => Some(false),
            }
        };
        match state {
            State::Stopped if self.waiting_action(index).is_some() => {
                let name = self.engine.config().servers.get(index).map(|s| s.name.clone());
                if let Some(name) = name {
                    self.cancel_waiting_button(ui, index, &name);
                }
                pill(ui, "Queued", LINK);
            }
            State::Stopped if needs_folder && self.page != super::Page::Overview => {
                if primary(ui, "Set up server")
                    .on_hover_text("Choose an install folder on Overview")
                    .clicked()
                {
                    self.open_page(super::Page::Overview);
                }
            }
            State::Stopped if installed == Some(false) => {
                if icon_button_if(ui, !needs_folder, icon::UPDATE, "Install server", Look::Primary)
                    .on_disabled_hover_text("Choose an install folder on Overview first")
                    .clicked()
                    && !self.client_act(Some(index), Act::Update { validate: false })
                {
                    self.engine.update(index, false);
                }
            }
            State::Stopped => {
                let kept = |app: &Self, operation: &str| {
                    let looking = || installed.is_none().then(|| LOOKING.to_owned());
                    app.host_refusal(operation, index).or_else(looking)
                };
                let why = kept(self, "start");
                let start = icon_button_if(ui, why.is_none(), icon::START, "Start", Look::Primary);
                if explained(start, why.as_deref()).clicked() {
                    self.request_start_server(index);
                }
                let why = kept(self, "update");
                let known = why.is_none();
                let check = if ui.data(|d| d.get_temp::<bool>(egui::Id::unique(super::TIGHT_HEAD))) == Some(true) {
                    ui.add_enabled(known, egui::Button::new("Check files"))
                } else {
                    icon_button_if(ui, known, icon::CHECK_FILES, "Check files", Look::Plain)
                };
                if explained(check, why.as_deref())
                    .on_hover_text("Finds and repairs damaged server files")
                    .clicked()
                    && !self.client_act(Some(index), Act::Update { validate: true })
                {
                    self.engine.update(index, true);
                }
                let update = icon_button_if(ui, known, icon::UPDATE, "Update", Look::Plain);
                if explained(update, why.as_deref()).clicked() && !self.client_act(Some(index), Act::Update { validate: false }) {
                    self.engine.update(index, false);
                }
            }
            State::Running => {
                let why = self.host_refusal("restart", index);
                let restart = icon_button_if(ui, why.is_none(), icon::REFRESH, "Restart", Look::Primary);
                if explained(restart, why.as_deref()).clicked() {
                    self.dialog = Some(Dialog::stop(Some(index), true));
                }
                let why = self.host_refusal("stop", index);
                let stop = icon_button_if(ui, why.is_none(), icon::STOP, "Stop", Look::Plain);
                if explained(stop, why.as_deref()).clicked() {
                    self.dialog = Some(Dialog::stop(Some(index), false));
                }
                let why = self.host_refusal(Act::SaveWorld.operation(), index);
                let save = icon_button_if(ui, why.is_none(), icon::SAVE, "Save world", Look::Plain);
                if explained(save, why.as_deref()).clicked() && !self.client_act(Some(index), Act::SaveWorld) {
                    self.engine.save_world(index);
                }
                self.force_stop(ui, index);
            }
            State::Starting => {
                self.force_stop(ui, index);
                let note = "Starting. This can take a few minutes.";
                if ui.data(|d| d.get_temp::<bool>(egui::Id::unique(super::TIGHT_HEAD))) == Some(true) {
                    ui.label("Starting").on_hover_text(note);
                } else {
                    ui.label(note);
                }
                busy(ui);
            }
            State::Stopping => {
                if let Some(left) = countdown {
                    if primary(ui, "Cancel countdown").clicked() {
                        if self.on_client() {
                            self.client_cancel_countdown(index);
                        } else {
                            self.engine.cancel_countdown(index);
                        }
                    }
                    self.force_stop(ui, index);
                    ui.label(
                        RichText::new(format!("Stopping in {}:{:02}", left / 60, left % 60))
                            .color(WARN)
                            .strong(),
                    );
                } else {
                    // A host doesn't say how long a countdown has left, so its Cancel is offered all through the stop.
                    if self.on_client() && primary(ui, "Cancel countdown").clicked() {
                        self.client_cancel_countdown(index);
                    }
                    self.force_stop(ui, index);
                    ui.label("Saving and shutting down...");
                    busy(ui);
                }
            }
            State::Busy => {
                ui.label("Working, please wait.");
                busy(ui);
            }
            State::Updating | State::Installing => {
                if ui
                    .button("Cancel")
                    .on_hover_text("Steam picks up where it left off next time")
                    .clicked()
                {
                    if self.on_client() {
                        self.client_cancel_update(index);
                    } else {
                        self.engine.cancel_job(index);
                    }
                }
            }
        }
    }

    fn force_stop(&mut self, ui: &mut Ui, index: usize) {
        let why = self.host_refusal("kill", index);
        if explained(danger_if(ui, why.is_none(), "Force stop"), why.as_deref()).clicked() {
            self.dialog = Some(Dialog::Kill(index));
        }
    }

    fn status_card(&mut self, ui: &mut Ui, index: usize, server: &Server, now: &Snapshot) {
        let build = self.installed_build(ui, server);
        let has_token = !self.engine.config().discord_token.is_empty();
        let bot = if has_token {
            crate::engine::lock(&self.engine.bot_status).clone()
        } else {
            String::new()
        };
        card(ui, |ui| {
            if let Some(job) = &now.job {
                job_view(ui, job);
            }
            if now.not_responding
                && banner(
                    ui,
                    BAD,
                    "This server isn't answering. It may be frozen, or still busy saving.",
                    Some("Open log"),
                )
            {
                self.open_place(&crate::checks::Fix::OpenLog(server.endpoint.clone(), None));
            }
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = egui::Vec2::new(28.0, 12.0);
                fact_tile(ui, "Players", &format!("{} / {}", now.online, server.max_players));
                fact_tile(ui, "Map", &map_name(&server.map));
                if let Some(seconds) = now.uptime {
                    fact_tile(ui, "Uptime", &duration_text(seconds));
                    let [cpu, memory] = load_texts(now.cpu, now.memory);
                    fact_tile(ui, "CPU", &cpu);
                    fact_tile(ui, "Memory", &memory);
                }
                if let Some(next) = &now.next_restart {
                    fact_tile(ui, "Next scheduled restart", next);
                }
                if let Some(next) = &now.next_countdown {
                    fact_tile(ui, "Countdown starts", next);
                }
                if let Some(seconds) = now.timed_restart {
                    fact_tile(ui, "Next timed restart", &format!("in {}", duration_text(seconds)));
                }
                if let Some(seconds) = now.next_backup.filter(|_| now.state == State::Running) {
                    fact_tile(ui, "Next backup", &format!("in {}", duration_text(seconds)));
                }
                if !server.ark_version.is_empty() {
                    fact_tile(ui, "Game version", &server.ark_version);
                }
                if let Some((build, branch)) = build.as_ref().filter(|(build, _)| build != "0") {
                    fact_tile(ui, "Build", &format!("{build} ({branch})"));
                }
                if let Some(date) =
                    crate::schedule::wipe_that_will_run(server.next_wipe.as_deref(), server.restart_enabled, server.restart_days)
                {
                    fact_tile(ui, "Next wipe", &date.format("%A %-d %B %Y").to_string());
                }
                if !bot.is_empty() {
                    fact_tile(ui, "Discord bot", &bot);
                }
            });
            if let Some((_, branch)) = build.as_ref().filter(|(_, branch)| !steam::branch_is_public(branch)) {
                ui.horizontal_wrapped(|ui| {
                    if branch_needs_approval(server, branch) {
                        ui.label("Automatic updates are paused for this branch.");
                        if ui.button("Keep this branch").clicked() {
                            if let Some(profile) = self
                                .engine
                                .config()
                                .servers
                                .get_mut(index)
                                .filter(|profile| profile.endpoint == server.endpoint && profile.folder == server.folder)
                            {
                                profile.steam_auto_branch = Some((server.folder.clone(), branch.clone()));
                            }
                            self.engine.save_soon();
                        }
                    }
                    if ui
                        .add_enabled(now.state == State::Stopped, egui::Button::new("Switch to stable"))
                        .on_disabled_hover_text("Stop the server before switching branches")
                        .clicked()
                    {
                        if self.on_client() {
                            self.client_send(Some(index), Built::switch_to_public(&server.endpoint, &server.name));
                        } else {
                            self.engine.switch_to_public(index, &server.endpoint);
                        }
                    }
                });
            }
            ui.separator();
            ui.horizontal_wrapped(|ui| {
                ui.label(RichText::new("Automation").strong());
                // Wrap each shortcut as one click target. A link can straddle two rows,
                // leaving its accessible centre outside the clickable text.
                let shortcut = |ui: &mut Ui, label: String| {
                    ui.add(
                        egui::Button::new(RichText::new(label).color(LINK))
                            .wrap_mode(egui::TextWrapMode::Extend)
                            .frame(false),
                    )
                    .clicked()
                };
                let on_off = |on| if on { "on" } else { "off" };
                let updates = if server.auto_update && build.as_ref().is_some_and(|(_, branch)| branch_needs_approval(server, branch)) {
                    "paused"
                } else {
                    on_off(server.auto_update)
                };
                let restarts = if server.restart_enabled && now.next_restart.is_none() {
                    "no forecast"
                } else {
                    on_off(server.restart_enabled)
                };
                for (label, page) in [
                    (format!("Auto updates: {updates}"), Page::Updates),
                    (format!("Scheduled restarts: {restarts}"), Page::Schedule),
                ] {
                    if shortcut(ui, label) {
                        self.open_page(page);
                    }
                }
                if shortcut(ui, format!("Keep running: {}", on_off(server.auto_start))) {
                    self.open_crash_recovery(ui);
                }
                if shortcut(ui, format!("Backups: every {} min", server.backup_period())) {
                    self.open_backup_schedule();
                }
            });
        });
    }

    fn join_card(&mut self, ui: &mut Ui, server: &Server) {
        let ip = match self.client_host_facts(false) {
            Some(facts) => facts.public.filter(|address| !address.trim().is_empty()),
            None => crate::engine::lock(&self.engine.public_ip).clone(),
        };
        // Don't give players a name or port that only exists in this window's draft.
        let server = self
            .client
            .as_ref()
            .and_then(|link| link.host_copy.get(&server.endpoint))
            .unwrap_or(server);
        let hide = self.engine.config().hide_public_ip;
        let binds = self.engine.binds_of(server);
        section(ui, "How players join", "", |ui| {
            if !server.session_name.trim().is_empty() {
                ui.horizontal_wrapped(|ui| {
                    ui.label(format!("Search for \"{}\" in the Unofficial list.", server.session_name));
                    if icon_button(ui, icon::COPY, "Copy server name", Look::Plain).clicked() {
                        ui.ctx().copy_text(server.session_name.clone());
                        self.engine.toast("Server name copied");
                    }
                });
            }
            match &ip {
                Some(ip) => drop(ui.horizontal_wrapped(|ui| {
                    ui.label("Direct connection");
                    let address = crate::net::shown_endpoint(ip, binds.port, hide);
                    ui.label(RichText::new(address.as_str()).monospace().strong());
                    if icon_button_if(ui, !hide, icon::COPY, "Copy address", Look::Plain)
                        .on_disabled_hover_text("Your public address is hidden. Change this in App settings.")
                        .clicked()
                    {
                        ui.ctx().copy_text(address);
                        self.engine.toast("Copied");
                    }
                })),
                None if self.on_client() => drop(ui.label(format!(
                    "For a direct connection, use the host's public address on port {}.",
                    binds.port
                ))),
                None => drop(ui.label(format!("For a direct connection, use your public address on port {}.", binds.port))),
            }
            // Whether the game needs the data port reachable is unconfirmed. Listing it is safe either way.
            let forward = match binds.udp_port {
                Some(data) => format!(
                    "Forward UDP ports {} and {data} on your router so others can reach you.",
                    binds.port
                ),
                None => format!("Forward UDP port {} on your router so others can reach you.", binds.port),
            };
            ui.label(RichText::new(forward).color(MUTED));
            if self.on_client() {
                ui.label(
                    RichText::new(
                        "These are the host's saved settings. A running server may still use its previous name or ports until it restarts.",
                    )
                    .color(MUTED),
                );
            } else if binds.guessed {
                ui.label(RichText::new("These ports are from the profile; the running server's ports couldn't be verified.").color(WARN));
            }
        });
    }

    /// Whether Epic has this server in the list players search in the game.
    fn lobby_card(&mut self, ui: &mut Ui, index: usize, server: &Server) {
        // A client mirror has no lobby results. Checking it locally would use this
        // computer's public address and Epic connection for somebody else's server.
        if self.on_client() {
            ui.label(RichText::new("Check the Epic lobby on the host computer.").color(MUTED));
            return;
        }
        let (running, listing, checked, checking, unknown) = match self.engine.live().get(index) {
            Some(live) => (
                live.state == State::Running,
                live.listing.clone(),
                live.listing_checked,
                live.listing_checking,
                live.listing_unknown.clone(),
            ),
            None => return,
        };
        let (has_keys, warn_duplicates, hide_ip) = {
            let config = self.engine.config();
            (config.eos_keys().is_some(), config.check_duplicate_sessions, config.hide_public_ip)
        };
        if !running && has_keys {
            ui.horizontal_wrapped(|ui| {
                ui.label(RichText::new("Epic lobby").strong());
                ui.label(RichText::new("Checks the in-game listing every 5 minutes while the server runs.").color(MUTED));
            });
            return;
        }
        let binds = self.engine.binds_of(server);
        let mut open_settings = false;
        section(
            ui,
            "Epic lobby",
            "Checks every 5 minutes that players can find this server in the game.",
            |ui| {
                ui.horizontal(|ui| {
                    match &listing {
                        Some(found) => {
                            let (text, colour) = lobby_status(&found.presence);
                            pill(ui, text, colour);
                        }
                        None if !has_keys => pill(ui, "Custom connection incomplete", WARN),
                        None => pill(ui, "Waiting for the first check", MUTED),
                    }
                    if let Some(when) = checked {
                        ui.label(RichText::new(checked_text(when.elapsed())).small().color(MUTED));
                    }
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if checking {
                            busy(ui);
                        } else if running && has_keys {
                            let recent = checked.is_some_and(|when| when.elapsed() < CHECK_NOW_GAP);
                            let button = ui.add_enabled(!recent, egui::Button::new("Check now"));
                            if button.on_disabled_hover_text("Just checked. Try again in a few seconds").clicked() {
                                self.engine.check_listing_now(index);
                            }
                        }
                    });
                });
                match listing.as_ref().map(|found| &found.presence) {
                    Some(Presence::Listed) if !binds.guessed => drop(ui.label(
                        RichText::new(format!("Players can find \"{}\" on port {}.", server.session_name, binds.port)).color(MUTED),
                    )),
                    Some(Presence::Missing) => drop(
                        ui.label(
                            RichText::new(
                                "It can take a few minutes after a start. If it stays like this, check the ports on your router.",
                            )
                            .color(MUTED),
                        ),
                    ),
                    Some(Presence::Unknown(why)) => drop(ui.label(RichText::new(format!("{why}.")).color(MUTED))),
                    None if !has_keys => {
                        open_settings = banner(
                            ui,
                            LINK,
                            "Complete your custom Epic connection in App settings, or switch back to the built-in connection.",
                            Some("Open settings"),
                        )
                    }
                    _ => {}
                }
                // The last result stays shown; the latest check's trouble is said beside it.
                if let Some(why) = unknown
                    .as_ref()
                    .filter(|_| !matches!(listing.as_ref().map(|found| &found.presence), Some(Presence::Unknown(_))))
                {
                    ui.label(
                        RichText::new(format!(
                            "The latest check couldn't tell ({why}), so this is the last result it could read."
                        ))
                        .color(WARN),
                    );
                }
                if let Some(found) = listing.as_ref().filter(|found| warn_duplicates && !found.others.is_empty()) {
                    let places: Vec<String> = found
                        .others
                        .iter()
                        .map(|(ip, port)| crate::net::shown_endpoint(ip, *port, hide_ip))
                        .collect();
                    banner(ui, WARN, &format!("This session name is also listed at {}. Names must be unique, or your server may not show up and players may time out. Pick another name and restart.", places.join(", ")), None);
                }
            },
        );
        if open_settings {
            self.view = super::View::AppSettings;
            self.tab = 0;
        }
    }

    fn basics(&mut self, ui: &mut Ui, index: usize, active: bool, installed: bool) {
        let folder_why = self.client_field_refusal("folder");
        let access_why = self.client_field_refusal("tool_access");
        section(ui, "Basics", "", |ui| {
            let mut changed = false;
            let mut browse = false;
            let (mut admin_set, mut join_set, mut gave_up) = (false, false, false);
            let Some((base, mut server)) = self.edit_copy(index) else { return };
            let s = &mut server;
            // The picker belongs to this server, not to its place in the list, which moves when another is removed.
            let endpoint = s.endpoint.clone();
            let cli_enabled = self.engine.config().cli_enabled;
            form(ui, "basics", |ui| {
                field(ui, "Name in this app", "", |ui| changed |= wide_text(ui, &mut s.name).changed());
                field(ui, "Name in the server list", "What players see in the game.", |ui| {
                    changed |= wide_text(ui, &mut s.session_name).changed()
                });
                if cli_enabled {
                    field(
                        ui,
                        "AI and script access",
                        "What AI assistants and your scripts may do with this server. Risky actions are set in App settings, CLI and MCP.",
                        |ui| {
                            changed |= super::cli_tools::access_picker(ui, s, access_why.as_deref());
                        },
                    );
                }
                if installed {
                    // Typing a new path here wouldn't move anything, and the app would offer a fresh install.
                    field(ui, "Install folder", "To change this, use Move or rename folder below.", |ui| {
                        let shown = ui.add(egui::Label::new(RichText::new(s.folder.as_str()).color(MUTED)).truncate());
                        cut_hover(ui, shown, &s.folder, egui::TextStyle::Body.resolve(ui.style()));
                    });
                } else {
                    field(
                        ui,
                        "Install folder",
                        if active { BUSY_HELP } else { "Where the server will be installed." },
                        |ui| {
                            // A draft until its box loses focus, so a path on its way to another is never refused
                            // or saved. `finish_folder_draft` keeps it at the end of the frame.
                            let draft = self.folder_draft.as_ref().filter(|draft| draft.endpoint == endpoint);
                            let mut text = draft.map_or_else(|| s.folder.clone(), |draft| draft.text.clone());
                            let free = !active && folder_why.is_none();
                            let edit = ui.add_enabled_ui(free, |ui| folder_field(ui, &mut text, &mut browse)).inner;
                            let edit = super::client::explained(edit, folder_why.as_deref());
                            if edit.changed() || draft.is_some() {
                                self.folder_draft = Some(FolderDraft {
                                    endpoint: endpoint.clone(),
                                    widget: edit.id,
                                    text,
                                    drawn: true,
                                });
                            }
                        },
                    );
                }
                field(
                    ui,
                    "Map",
                    if active {
                        BUSY_HELP
                    } else {
                        "Changing the map starts a separate world. Your old world stays on disk."
                    },
                    |ui| {
                        ui.add_enabled_ui(!active, |ui| {
                            ui.horizontal(|ui| {
                                // The switch after it needs room too, so the row stays inside the card.
                                let width = (ui.available_width() - 150.0).clamp(120.0, 220.0);
                                if s.custom_map {
                                    changed |= ui
                                        .add(egui::TextEdit::singleline(&mut s.map).hint_text("Map name").desired_width(width))
                                        .changed();
                                } else {
                                    egui::ComboBox::from_id_salt("map")
                                        .selected_text(map_name(&s.map))
                                        .width(width)
                                        .show_ui(ui, |ui| {
                                            for map in MAPS {
                                                changed |= ui.selectable_value(&mut s.map, map.to_string(), map_name(map)).changed();
                                            }
                                        });
                                }
                                if tick(ui, &mut s.custom_map, "Custom map").changed() {
                                    changed = true;
                                    if !s.custom_map && !MAPS.contains(&s.map.as_str()) {
                                        s.map = MAPS[0].to_string();
                                    }
                                }
                            });
                        });
                    },
                );
                if s.custom_map {
                    field(ui, "Map's mod ID", "The CurseForge mod that holds this map, if it has one.", |ui| {
                        let saved = s.map_mod.map_or(String::new(), |id| id.to_string());
                        let draft_key = format!("map-mod-{}", s.endpoint);
                        let box_id = ui.make_persistent_id(("map-mod-box", &s.endpoint));
                        let focused = ui.ctx().memory(|m| m.has_focus(box_id));
                        let text = self.text_drafts.entry(draft_key).or_insert_with(|| saved.clone());
                        if !focused && map_mod_edit(text).is_some_and(|id| id != s.map_mod) {
                            *text = saved;
                        }
                        if ui.add(egui::TextEdit::singleline(text).id(box_id).desired_width(140.0)).changed() {
                            if let Some(id) = map_mod_edit(text) {
                                s.map_mod = id;
                                changed = true;
                            }
                        }
                        if !text.trim().is_empty() && map_mod_edit(text).is_none() {
                            ui.label(RichText::new("Mod IDs are numbers").color(BAD));
                        }
                    });
                    changed |= self.saved_maps_field(ui, s, active);
                }
                // The server keeps its old password until it restarts, so this waits until it's stopped.
                let help = if active {
                    "Stop the server to change this."
                } else {
                    "Used for the console and for safe shutdowns."
                };
                field(ui, "Admin password", help, |ui| {
                    // It's needed for logging in as admin in the game, so it can always be read.
                    if active {
                        password_view(ui, &s.rcon_password, "Admin password");
                    } else {
                        ui.horizontal(|ui| {
                            if password_beside(ui, &mut s.rcon_password, 66.0, "Admin password").changed() {
                                admin_set = true;
                                changed = true;
                            }
                            if ui.button("New").on_hover_text("Create a strong password").clicked() {
                                s.rcon_password = crate::config::random_password();
                                admin_set = true;
                                changed = true;
                            }
                        });
                    }
                });
                field(ui, "Join password", "Leave empty to let anyone join.", |ui| {
                    if password(ui, &mut s.server_password, "Join password").changed() {
                        join_set = true;
                        changed = true;
                    }
                });
                if let Some(hold) = s.start_hold() {
                    field(ui, "Starting is held", "", |ui| {
                        ui.vertical(|ui| {
                            ui.label(RichText::new(hold).color(WARN));
                            if second_click(
                                ui,
                                ("start-without", endpoint.as_str()),
                                "Start without it",
                                "Yes, start without it",
                            ) {
                                gave_up = true;
                                changed = true;
                            }
                        });
                    });
                }
                field(
                    ui,
                    "Message of the day",
                    "Shown to players when they join. It can have several lines.",
                    |ui| {
                        let width = ui.available_width().min(420.0);
                        changed |= ui
                            .add(egui::TextEdit::multiline(&mut s.motd).desired_rows(3).desired_width(width))
                            .changed();
                    },
                );
                field(ui, "Show it for", "", |ui| {
                    changed |= number(ui, amount(&mut s.motd_seconds).range(1..=600).suffix(" seconds")).changed();
                });
            });
            self.keep_edits(index, base, server, changed, |before, after, stored| {
                put_back!(before, after => stored; name, session_name, tool_access, map, custom_map, map_mod, saved_maps, rcon_password, server_password, motd, motd_seconds);
                // What the boxes also settle on the stored server, past the text in them.
                if admin_set {
                    stored.password_set("rcon_password");
                }
                if join_set {
                    stored.password_set("server_password");
                }
                if gave_up {
                    stored.give_up_missing();
                }
            });
            // The picker runs off the interface thread, so the window stays alive while it is up.
            // The server may have moved in the list, been removed, or started installing while the box was open.
            if let Some(path) = pick_folder_later(ui, ("install-folder", endpoint.as_str()), browse) {
                if self.folder_draft.as_ref().is_some_and(|draft| draft.endpoint == endpoint) {
                    self.folder_draft = None;
                }
                self.engine.set_folder_later(endpoint, path);
            }
        });
    }

    fn saved_maps_field(&mut self, ui: &mut Ui, s: &mut Server, active: bool) -> bool {
        let mut changed = false;
        let help = if active {
            BUSY_HELP
        } else {
            "Keep the custom maps you use, then pick one to switch to it. Each map has its own world on disk."
        };
        field(ui, "Saved maps", help, |ui| {
            ui.add_enabled_ui(!active, |ui| {
                ui.horizontal_wrapped(|ui| {
                    let current = s.saved_maps.iter().position(|m| m.name.eq_ignore_ascii_case(s.map.trim()));
                    let shown = match current {
                        Some(position) => saved_map_label(&s.saved_maps[position]),
                        None if s.saved_maps.is_empty() => "No saved maps yet".to_string(),
                        None => "Pick a saved map".to_string(),
                    };
                    let mut pick: Option<usize> = None;
                    egui::ComboBox::from_id_salt("saved-maps")
                        .selected_text(shown)
                        .width((ui.available_width() - 190.0).clamp(120.0, 220.0))
                        .show_ui(ui, |ui| {
                            for (position, saved) in s.saved_maps.iter().enumerate() {
                                if ui.selectable_label(current == Some(position), saved_map_label(saved)).clicked() {
                                    pick = Some(position);
                                }
                            }
                        });
                    if let Some(position) = pick {
                        if s.pick_map(position) {
                            changed = true;
                            self.text_drafts.remove(&format!("map-mod-{}", s.endpoint));
                        } else {
                            self.engine.toast_only_with(
                                crate::notices::Tone::Info,
                                "That saved map's name can't be used. Remove it from the list.",
                            );
                        }
                    }
                    let save_text = if current.is_some() { "Update" } else { "Save this map" };
                    let save_tip = "Adds the map and mod ID above to your list, or updates the mod ID if the map is there already";
                    if ui.button(save_text).on_hover_text(save_tip).clicked() {
                        match s.save_map() {
                            Ok(true) => {
                                changed = true;
                                self.engine.toast("Map saved to your list");
                            }
                            Ok(false) => {
                                changed = true;
                                self.engine.toast("Saved map updated");
                            }
                            Err(why) => self.engine.toast(why),
                        }
                    }
                    let forget = ui.add_enabled(current.is_some(), egui::Button::new("Remove from list"));
                    if forget
                        .on_hover_text("Takes the map off your list. The map in use and its world stay as they are.")
                        .clicked()
                    {
                        if let Some(position) = current {
                            changed |= s.forget_map(position);
                            self.engine.toast("Map removed from your list");
                        }
                    }
                });
            });
        });
        changed
    }

    /// Keeps a typed install folder once its box has lost focus or gone from the screen, as with Enter, a
    /// click elsewhere or another page, through the same check as Browse, on a worker. None keeps it
    /// whatever the focus, as when the app closes.
    pub(super) fn finish_folder_draft(&mut self, ctx: Option<&egui::Context>) {
        let Some(mut draft) = self.folder_draft.take() else { return };
        // A host's install folder is its own: it is never typed here, and nothing here moves it.
        if self.on_client() {
            return;
        }
        if draft.drawn && ctx.is_some_and(|ctx| ctx.memory(|memory| memory.has_focus(draft.widget))) {
            draft.drawn = false;
            self.folder_draft = Some(draft);
            return;
        }
        self.engine.set_folder_later(draft.endpoint, draft.text);
    }

    /// The installed build, read from disk now and then rather than on every frame, and off the interface thread.
    pub(super) fn installed_build(&self, ui: &Ui, server: &Server) -> Option<(String, String)> {
        if self.on_client() || server.folder.is_empty() {
            return None;
        }
        asked_later(
            ui,
            ("build", server.endpoint.as_str(), server.folder.as_str()),
            BUILD_REFRESH,
            || {
                let folder = server.folder.clone();
                move || steam::installed_build_and_branch(folder.as_ref())
            },
        )
        .flatten()
    }

    fn manage(&mut self, ui: &mut Ui, index: usize, server: &Server, stopped: bool) {
        let wait = super::menus::maintenance_wait(server, stopped);
        section(ui, "Manage", "", |ui| {
            ui.horizontal_wrapped(|ui| {
                let exists = on_disk_later(ui, &server.folder, Entry::Folder);
                if icon_button_if(ui, exists, icon::FOLDER, "Open install folder", Look::Plain)
                    .on_disabled_hover_text("The folder doesn't exist yet")
                    .clicked()
                {
                    self.open_folder(&server.folder);
                }
                if icon_button(ui, icon::COPY, "Copy server...", Look::Plain)
                    .on_hover_text("New server with the same settings, and its files too once it is stopped")
                    .clicked()
                {
                    self.ask_copy_server(index, server, false);
                }
                let import = ui
                    .add_enabled(wait.is_none(), egui::Button::new("Copy files from a server..."))
                    .on_hover_text("Fills this server from another install on this PC")
                    .on_disabled_hover_text(wait.unwrap_or_default());
                let preview_id = ui.make_persistent_id(("import-files-preview", &server.endpoint));
                if let Some(picked) = pick_folder_later(ui, ("import-files", server.endpoint.as_str()), import.clicked()) {
                    ui.data_mut(|data| data.insert_temp(preview_id, (Instant::now(), picked)));
                }
                if let Some((at, picked)) = ui.data(|data| data.get_temp::<(Instant, String)>(preview_id)) {
                    match asked_later(ui, (preview_id, at), Duration::MAX, || {
                        let engine = self.engine.clone();
                        move || engine.preview_file_import(std::path::Path::new(&picked))
                    }) {
                        None => {
                            busy(ui);
                        }
                        Some(result) => {
                            ui.data_mut(|data| data.remove::<(Instant, String)>(preview_id));
                            match result {
                                Ok(preview) => {
                                    self.dialog = Some(Dialog::ImportFiles {
                                        endpoint: server.endpoint.clone(),
                                        source: preview.source,
                                        without_saves: true,
                                        problem: preview.problem,
                                        details: preview.details,
                                        fingerprint: preview.fingerprint,
                                    })
                                }
                                Err(error) => self.engine.toast_error(error),
                            }
                        }
                    }
                }
                let moved = ui
                    .add_enabled(wait.is_none(), egui::Button::new("Move or rename folder..."))
                    .on_disabled_hover_text(wait.unwrap_or_default());
                if moved.clicked() {
                    self.dialog = Some(Dialog::MoveFolder {
                        index,
                        target: server.folder.clone(),
                        asked: Default::default(),
                    });
                }
                let clear = ui.add_enabled(wait.is_none(), egui::Button::new("Clear stuck downloads"));
                if clear.on_disabled_hover_text(wait.unwrap_or_default()).clicked() {
                    self.dialog = Some(Dialog::ClearDownloads(index));
                }
            });
            ui.add_space(4.0);
            ui.horizontal_wrapped(|ui| {
                if danger_if(ui, wait.is_none(), "Wipe world")
                    .on_disabled_hover_text(wait.unwrap_or_default())
                    .clicked()
                {
                    self.dialog = Some(Dialog::Wipe(index));
                }
                if danger_if(ui, stopped, "Remove from app...")
                    .on_disabled_hover_text("Stop the server first")
                    .clicked()
                {
                    self.dialog = Some(Dialog::remove(index, server));
                }
            });
        });
    }

    pub(super) fn overview(&mut self, ui: &mut Ui, index: usize) {
        let Some(server) = self.view_of(index) else { return };
        let now = self.snapshot(ui, index, &server);
        egui::ScrollArea::vertical().auto_shrink(false).show(ui, |ui| {
            let action = if now.state == State::Running {
                "Update and restart"
            } else {
                "Update now"
            };
            // While it's updating or stopping, the button would only line up a second update.
            let waiting = self.waiting_action(index);
            let can_update = waiting.is_none() && matches!(now.state, State::Stopped | State::Running);
            if now.update_available && can_update && banner(ui, WARN, "A game update is available", Some(action)) {
                self.apply_fix(ui.ctx(), checks::Fix::Update(server.endpoint.clone()));
            }
            if now.restart_needed && banner(ui, WARN, "Restart the server to use your latest changes", Some("Restart")) {
                self.apply_fix(ui.ctx(), checks::Fix::Restart(server.endpoint.clone()));
            }
            // A host runs its own smart checks; they show here with their fixes.
            self.client_checks(ui, index);
            if let Some(waiting) = waiting {
                let mut text = format!("Queued to {waiting}.");
                if waiting != "update" && now.state == State::Stopped {
                    if let Some(reason) = self.start_wait_reason() {
                        text.push(' ');
                        text.push_str(&reason);
                    }
                }
                let cancel = (now.state != State::Stopped && self.client_why("cancelQueued").is_none()).then_some("Cancel");
                if banner(ui, LINK, &text, cancel) {
                    self.cancel_server_queue(index);
                }
            }
            self.status_card(ui, index, &server, &now);
            let setup = !self.on_client() && now.state == State::Stopped && server.folder.trim().is_empty();
            if setup {
                banner(ui, LINK, "Choose an install folder below, then select Install server.", None);
            } else {
                self.join_card(ui, &server);
                self.lobby_card(ui, index, &server);
            }
            // Asked here, as the settings stay locked all through that section and a drive can be slow.
            // On a host's screens the folder is the host's: it shows as text and is never checked here.
            let installed = self.on_client() || installed(ui, &server);
            self.basics(ui, index, now.state != State::Stopped, installed);
            if setup {
                self.join_card(ui, &server);
                self.lobby_card(ui, index, &server);
            }
            if self.on_client() {
                self.client_manage(ui, index, now.state == State::Stopped);
            } else {
                self.manage(ui, index, &server, now.state == State::Stopped);
                // A host's servers' history is kept on the host.
                self.history_card(ui, &server.endpoint);
            }
        });
    }
}

/// What SteamCMD is doing: the stage, a progress bar, and how much is left.
pub(super) fn job_view(ui: &mut Ui, job: &Job) {
    ui.horizontal(|ui| {
        ui.label(RichText::new(job.phase.as_str()).strong());
        if let Some(percent) = job.percent {
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.label(RichText::new(format!("{percent:.1}%")).family(semibold()).size(scale::LEAD));
            });
        }
    });
    match job.percent {
        Some(percent) => drop(ui.add(egui::ProgressBar::new(percent / 100.0).fill(LINK).desired_height(10.0))),
        None => drop(busy_bar(ui)),
    }
    let mut details = Vec::new();
    if job.total > 0 {
        details.push(format!(
            "{} of {}",
            process::format_bytes(job.done),
            process::format_bytes(job.total)
        ));
    }
    if job.bytes_per_second > 0.0 {
        details.push(format!("{}/s", process::format_bytes(job.bytes_per_second as u64)));
    }
    if let Some(seconds) = job.seconds_left() {
        details.push(format!("about {} left", duration_text(seconds)));
    }
    if !details.is_empty() {
        ui.label(RichText::new(details.join(", ")).color(MUTED));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remote_join_uses_the_hosts_address_and_saved_profile_and_keeps_lobby_checks_on_the_host() {
        use crate::remote_host::{lock, Fetched, SavedHost, Session};
        use crate::ui::tests::{draw_headless, test_app, TALL};

        let ctx = egui::Context::default();
        let mut app = test_app(&ctx);
        let host = SavedHost::new("Box", "https://192.0.2.1:8443", "operator-key-fixture").unwrap();
        let (session, _commands) = Session::detached(host);
        lock(&session.view).reads.insert(
            "facts".into(),
            Fetched {
                at: std::time::Instant::now(),
                result: Ok(serde_json::json!({"publicAddress": "203.0.113.14"})),
            },
        );
        let mut link = crate::ui::client::ClientLink::new(session);
        let mut profile = app.engine.server(0).unwrap();
        profile.session_name = "Saved Island".into();
        profile.port = 7777;
        link.host_copy.insert(profile.endpoint.clone(), profile.clone());
        app.client = Some(link);
        app.engine.config().hide_public_ip = false;
        app.engine.live()[0].state = State::Running;
        profile.session_name = "Draft Island".into();
        profile.port = 9999;
        let drawn = draw_headless(&ctx, TALL, vec![], &mut |ui| {
            app.join_card(ui, &profile);
            app.lobby_card(ui, 0, &profile);
        });
        assert!(drawn.text.contains("Saved Island"));
        assert!(drawn.text.contains("203.0.113.14:7777"));
        assert!(!drawn.text.contains("Draft Island"));
        assert!(drawn.named("Check now").is_none());
    }

    #[test]
    fn join_and_forwarding_use_active_binds_until_the_server_stops() {
        let server = Server {
            port: 7777,
            extra_args: "?Port=7781 -UDPSocketPort=7790".into(),
            ..Server::default()
        };
        let run = crate::launch::effective(&server);
        let edited = Server {
            extra_args: "?Port=7881 -UDPSocketPort=7890".into(),
            ..server
        };
        let address = |running| {
            let binds = crate::engine::launched_binds(Some(&run), running, &edited);
            // Forwarding names only the game port, the one players join on.
            (crate::net::shown_endpoint("203.0.113.9", binds.port, false), binds.port)
        };
        assert_eq!(address(true), ("203.0.113.9:7781".to_string(), 7781));
        assert_eq!(address(false), ("203.0.113.9:7881".to_string(), 7881));
    }

    #[test]
    fn a_typed_folder_is_kept_when_its_box_goes_before_it_reports_losing_focus() {
        let ctx = egui::Context::default();
        let mut app = super::super::tests::test_app(&ctx);
        let root = crate::paths::own_dir("folder-draft");
        let (owned, typed) = (
            root.0.join("owned").to_string_lossy().into_owned(),
            root.0.join("typed").to_string_lossy().into_owned(),
        );
        let endpoint = {
            let mut config = app.engine.config();
            // The test app starts from this PC's own settings, which a test must never write.
            config.no_save = true;
            config.servers[0].folder.clone_from(&owned);
            config.servers[1].endpoint.clone()
        };
        app.engine.live()[1].state = State::Stopped;
        let folder = |app: &App| app.engine.config().servers[1].folder.clone();
        let settled = |app: &App, want: &str| {
            let began = Instant::now();
            while folder(app) != want && began.elapsed() < Duration::from_secs(5) {
                std::thread::sleep(Duration::from_millis(10));
            }
            folder(app)
        };
        let draft = |text: &str| {
            Some(FolderDraft {
                endpoint: endpoint.clone(),
                widget: egui::Id::unique("folder-box"),
                text: text.into(),
                drawn: false,
            })
        };
        // Another page is up, so the box wasn't drawn this frame and never said it lost focus.
        app.folder_draft = draft(&typed);
        app.finish_folder_draft(Some(&ctx));
        assert!(app.folder_draft.is_none());
        assert_eq!(settled(&app, &typed), typed, "kept, by a worker");
        // It goes through the same check as Browse.
        app.folder_draft = draft(&owned);
        app.finish_folder_draft(Some(&ctx));
        std::thread::sleep(Duration::from_millis(300));
        assert_eq!(folder(&app), typed, "another server's folder is refused");
    }

    #[test]
    fn the_settings_are_not_held_while_the_basics_and_alerts_are_laid_out() {
        use crate::ui::tests::{click_named, draw_headless, test_app, TALL};
        let ctx = egui::Context::default();
        let mut app = test_app(&ctx);
        app.engine.config().servers[0].custom_map = true;
        for alerts in [false, true] {
            crate::hang::drawing::rows();
            draw_headless(&ctx, TALL, Vec::new(), &mut |ui| {
                if alerts {
                    app.alerts_page(ui, 0)
                } else {
                    app.basics(ui, 0, false, false)
                }
            });
            let (rows, held) = crate::hang::drawing::rows();
            assert!(
                rows > 2 && held == 0,
                "alerts {alerts}: {held} of {rows} rows were laid out with the settings held"
            );
        }
        // What is changed still reaches the settings.
        click_named(&ctx, TALL, "New", &mut |ui| app.basics(ui, 0, false, false));
        assert!(!app.engine.server(0).unwrap().rcon_password.is_empty());
        click_named(&ctx, TALL, "Custom map", &mut |ui| app.basics(ui, 0, false, false));
        assert!(!app.engine.server(0).unwrap().custom_map);
        let was = app.engine.server(0).unwrap().alerts[6].enabled;
        click_named(&ctx, TALL, "Chat messages", &mut |ui| app.alerts_page(ui, 0));
        assert_eq!(app.engine.server(0).unwrap().alerts[6].enabled, !was);
    }

    #[test]
    fn a_stray_letter_in_the_map_mod_box_leaves_the_saved_id_alone() {
        assert_eq!(map_mod_edit("123456"), Some(Some(123_456)));
        assert_eq!(map_mod_edit(" 42 "), Some(Some(42)));
        assert_eq!(map_mod_edit(""), Some(None), "empty clears it");
        assert_eq!(map_mod_edit("  "), Some(None));
        assert_eq!(map_mod_edit("12a"), None);
        assert_eq!(map_mod_edit("-5"), None);
    }

    #[test]
    fn new_admin_password_marks_password_set_and_map_mod_draft_resyncs() {
        use crate::ui::tests::{click_named, draw_headless, test_app, TALL};
        let ctx = egui::Context::default();
        let mut app = test_app(&ctx);
        {
            let mut config = app.engine.config();
            config.servers[0].rcon_password.clear();
            config.servers[0].from_ini.push("rcon_password".into());
            config.servers[0].custom_map = true;
            config.servers[0].map_mod = Some(111);
        }
        click_named(&ctx, TALL, "New", &mut |ui| app.basics(ui, 0, false, false));
        let server = app.engine.server(0).unwrap();
        assert!(!server.rcon_password.is_empty());
        assert!(
            !server.from_ini.iter().any(|f| f == "rcon_password"),
            "New button must call password_set for rcon_password"
        );

        // External change to map_mod must resync the unfocused draft text.
        app.engine.config().servers[0].map_mod = Some(222);
        app.touched();
        let drawn = draw_headless(&ctx, TALL, Vec::new(), &mut |ui| app.basics(ui, 0, false, false));
        assert!(drawn.text.contains("222"), "{}", drawn.text);
    }

    #[test]
    fn routine_safe_start_proceeds_without_warning_while_mod_changes_open_review_dialog() {
        let ctx = egui::Context::default();
        let dir = crate::paths::own_dir("overview-start-mod-review");
        let folder = dir.0.join("srv");
        std::fs::create_dir_all(&folder).unwrap();

        // 1. No baseline yet: routine safe start is not obstructed by a mod warning dialog.
        let mut safe_app = crate::ui::tests::test_app(&ctx);
        safe_app.engine.config().servers[0].folder = folder.display().to_string();
        safe_app.request_start_server(0);
        assert!(safe_app.dialog.is_none());

        // 2. Baseline matches (or only adds a new mod): routine safe start is not obstructed.
        let mut same_app = crate::ui::tests::test_app(&ctx);
        same_app.engine.config().servers[0].folder = folder.display().to_string();
        same_app.engine.config().servers[0].mods = vec![18, 25];
        let server = same_app.engine.server(0).unwrap();
        same_app.engine.seed_modded_ready_run(&server);
        same_app.request_start_server(0);
        assert!(same_app.dialog.is_none());

        // 3. Removing an active mod opens the local desktop mod warning dialog with a bound revision.
        let mut warn_app = crate::ui::tests::test_app(&ctx);
        warn_app.engine.config().servers[0].folder = folder.display().to_string();
        warn_app.engine.config().servers[0].mods = vec![25];
        let server = warn_app.engine.server(0).unwrap();
        warn_app.engine.seed_modded_ready_run(&server);
        warn_app.request_start_server(0);
        assert!(matches!(
            &warn_app.dialog,
            Some(Dialog::ModWarning {
                index: 0,
                findings,
                revision: Some(_),
                hold_empty_mods: false,
                ..
            }) if findings.iter().any(|f| f.code == "removed" && f.severity == "warning")
        ));

        // 4. Opt-in empty-list hold opens the dialog with a problem-severity empty finding.
        warn_app.dialog = None;
        warn_app.engine.config().servers[0].mods.clear();
        warn_app.engine.config().servers[0].hold_empty_mods = true;
        warn_app.request_start_server(0);
        assert!(matches!(
            &warn_app.dialog,
            Some(Dialog::ModWarning {
                index: 0,
                findings,
                revision: Some(_),
                hold_empty_mods: true,
                ..
            }) if findings.iter().any(|f| f.code == "empty" && f.severity == "problem")
        ));
    }
}
