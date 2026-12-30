//! The guided setup for a new server, or for one already on this PC.
use super::import_review::{drawn, install_list, map_picker, press_once, ImportReview};
use super::theme::*;
use super::App;
use crate::config::{random_password, Server};
use crate::engine::{Engine, Inspected, InstallReview};
use crate::import::{holds_a_server, Install, MAPS};
use crate::process;
use eframe::egui::{self, RichText, Ui};
use std::path::{Path, PathBuf};
use std::sync::{atomic::Ordering, Arc};
use std::time::{Duration, Instant};

/// Roughly what a fresh server takes on disk.
const INSTALL_ROOM: u64 = 15 * 1024 * 1024 * 1024;

/// Said of a new server's folder that holds one. The server in it can be added instead.
const HOLDS_ONE: &str = "This folder already holds an ARK server. Go back and choose Use a server already on this PC.";

/// The answers to who can join a new server.
const EVERY_PLATFORM: &str = "Every platform";
const STEAM_ONLY: &str = "Steam only";

/// The most folder checks left waiting on a drive that doesn't answer. Windows can hold one for a while, and it can't
/// be called off.
const MOST_CHECKS: usize = 3;

/// What a look at a folder, off the interface thread, came to.
enum Checked {
    /// What is in the folder of an existing server.
    Install(Result<Inspected, String>),
    /// Why a new server can't go in its folder, or a port that is free for it.
    Place(Result<u16, &'static str>),
}

/// What to do about a red line, offered under it.
#[derive(Clone, PartialEq)]
enum WayOut {
    /// The server that already uses the folder: its name and endpoint.
    Open(String, String),
    /// The folder of a new server holds one, so add that instead.
    UseFolder,
}

pub struct Wizard {
    reviewing: Option<std::sync::mpsc::Receiver<Checked>>,
    /// The folder of a new server was looked at once more after the review, and is still fine.
    clear: bool,
    /// Its own for each time it is opened, so Ctrl+Z never brings back what was typed for an earlier server.
    serial: u64,
    /// The exact install the operator reviews, and what they settle about it.
    found: Option<(InstallReview, ImportReview)>,
    /// The servers in a folder that holds several, and the folder of the one chosen.
    installs: Vec<Install>,
    chosen: String,
    /// Hands the keyboard to the first thing the step needs an answer to, once it is drawn.
    focus: bool,
    /// The folder is being read once more, as the server couldn't be added.
    again: bool,
    imported: Option<std::sync::mpsc::Receiver<String>>,
    step: usize,
    import: bool,
    name: String,
    map: String,
    players: u32,
    folder: String,
    /// The name and folder last suggested, so a new name moves a folder nobody has edited.
    suggested: (String, String),
    password: String,
    join_password: String,
    /// Whether a new server lets every platform join, as the game itself does, or Steam only.
    every_platform: bool,
    /// The game port free when the last step was reached.
    port: Option<u16>,
    error: String,
    way_out: Option<WayOut>,
    /// Wait until typing pauses before asking Windows about a new path.
    folder_edit: Option<(String, Instant)>,
    /// Asked to move the servers over from ArkASM, which App settings does in one go.
    from_arkasm: bool,
}

impl Wizard {
    #[cfg(test)]
    pub(super) fn is_reading(&self) -> bool {
        self.reviewing.is_some()
    }

    pub(super) fn existing() -> Self {
        let mut wizard = Self::default();
        wizard.start(true);
        wizard
    }

    fn start(&mut self, import: bool) {
        if self.import != import {
            // A previous import path is never a suggested destination for a new install.
            self.folder.clear();
            self.suggested = Default::default();
            self.found = None;
            self.folder_edit = None;
            self.forget_choice();
        }
        self.import = import;
        // A server that is already here needs no questions first: its own files answer them.
        self.step = if import { 2 } else { 1 };
        self.focus = true;
    }

    fn back(&mut self) {
        self.step = if self.import && self.step == 2 { 0 } else { self.step - 1 };
        self.focus = true;
        self.clear_error();
    }

    /// Why the step's button is off, when nothing in the window could make up for it.
    fn can_go_on(&self) -> Result<(), &'static str> {
        if !self.import {
            return Ok(());
        }
        match self.step {
            2 if !self.installs.is_empty() && self.chosen.is_empty() => Err("Every server in this folder is in the Hub already"),
            3 if self.found.as_ref().is_some_and(|(_, review)| review.map.is_empty()) => Err("Choose the map first"),
            _ => Ok(()),
        }
    }

    fn clear_error(&mut self) {
        self.error.clear();
        self.way_out = None;
    }

    /// Says why a new server can't go in its folder, and offers the server that is in it.
    fn refuse_folder(&mut self, problem: &str) {
        self.error = problem.into();
        self.way_out = (problem == HOLDS_ONE).then_some(WayOut::UseFolder);
    }

    /// Another folder was picked, so what was said about the last one no longer counts.
    fn forget_choice(&mut self) {
        self.installs.clear();
        self.chosen.clear();
        self.clear_error();
    }

    fn reviewed(&mut self, checked: Checked) {
        self.reviewing = None;
        // The window of the wait had the keyboard.
        self.focus = true;
        let result = match checked {
            Checked::Install(result) => result,
            Checked::Place(Err(problem)) => {
                self.step = 2;
                return self.refuse_folder(problem);
            }
            Checked::Place(Ok(_)) if self.step == 3 => {
                self.clear = true;
                return;
            }
            Checked::Place(Ok(port)) => {
                self.port = Some(port);
                self.step = 3;
                return;
            }
        };
        self.step = 2;
        let again = std::mem::take(&mut self.again);
        match result {
            Ok(Inspected::Review(read)) => {
                let mut review = ImportReview::new(read.facts.clone(), read.server.name.clone(), read.notes.clone());
                if let Some((before, settled)) = &self.found {
                    if before.server.folder == read.server.folder {
                        review.keep(settled);
                    }
                }
                if again {
                    self.error = "The server wasn't added. Look over what was found and try again.".into();
                }
                if self.installs.is_empty() {
                    self.folder.clone_from(&read.server.folder);
                }
                self.found = Some((*read, review));
                self.step = 3;
            }
            Ok(Inspected::Several(installs)) => {
                self.chosen = installs
                    .iter()
                    .find(|install| !install.taken)
                    .map(|install| install.folder.clone())
                    .unwrap_or_default();
                self.installs = installs;
            }
            Ok(Inspected::Taken { name, endpoint }) => {
                self.error = format!("{name} already uses that folder.");
                self.way_out = Some(WayOut::Open(name, endpoint));
            }
            Err(error) => self.error = error,
        }
    }
}

impl Default for Wizard {
    fn default() -> Self {
        static OPENED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        Self {
            serial: OPENED.fetch_add(1, Ordering::Relaxed),
            reviewing: None,
            clear: false,
            found: None,
            installs: Vec::new(),
            chosen: String::new(),
            focus: false,
            again: false,
            imported: None,
            step: 0,
            import: false,
            name: "My ARK Server".into(),
            map: MAPS[0].into(),
            players: 32,
            folder: String::new(),
            suggested: (String::new(), String::new()),
            password: random_password(),
            join_password: String::new(),
            every_platform: true,
            port: None,
            error: String::new(),
            way_out: None,
            folder_edit: None,
            from_arkasm: false,
        }
    }
}

fn safe_folder_name(name: &str) -> String {
    let cleaned: String = name
        .chars()
        .map(|c| if c.is_alphanumeric() || c == ' ' { c } else { '_' })
        .collect();
    let trimmed = cleaned.trim();
    if trimmed.is_empty() {
        "Server".to_string()
    } else {
        trimmed.to_string()
    }
}

/// Why a new server can't be made in `folder`, which can be on a drive that takes long to answer.
fn new_install_problem(engine: &Engine, folder: &str) -> Option<&'static str> {
    if holds_a_server(Path::new(folder)) {
        Some(HOLDS_ONE)
    } else {
        engine
            .folder_owner(folder, None)
            .map(|_| "Another server already uses that folder. Pick a different one.")
    }
}

/// Said while every platform is chosen.
pub(super) const CONSOLE_MODS: &str = "Console players can only join if every mod on the server supports consoles.";

/// The platforms of a new server that everyone can join.
pub(super) fn every_platform() -> Vec<String> {
    super::launch_options::PLATFORMS.map(|(code, _)| code.to_owned()).into()
}

/// The row that asks who can join a new server, here or on a host.
pub(super) fn who_can_join(ui: &mut Ui, every_platform: &mut bool) {
    let help = "Every platform means Steam, PlayStation 5, Xbox and the Microsoft Store. You can change this later in Launch options.";
    field(ui, "Who can join", help, |ui| {
        ui.horizontal_wrapped(|ui| {
            for (every, label) in [(true, EVERY_PLATFORM), (false, STEAM_ONLY)] {
                if chip(ui, *every_platform == every, label) {
                    *every_platform = every;
                }
            }
        });
    });
}

impl App {
    /// The server as the wizard has it.
    fn wizard_server(&self, wizard: &Wizard, game: u16, rcon: u16) -> Server {
        let platforms = if wizard.every_platform && !wizard.import {
            every_platform()
        } else {
            Server::default().platforms
        };
        Server {
            platforms,
            name: wizard.name.trim().to_string(),
            session_name: wizard.name.trim().to_string(),
            map: wizard.map.clone(),
            max_players: wizard.players,
            folder: wizard.folder.trim().to_string(),
            port: game,
            rcon_port: rcon,
            rcon_password: wizard.password.clone(),
            server_password: wizard.join_password.clone(),
            ..Server::default()
        }
    }

    fn wizard_name_taken(&self, name: &str) -> bool {
        self.engine
            .config()
            .servers
            .iter()
            .any(|s| s.name.trim().eq_ignore_ascii_case(name.trim()))
    }

    /// Looks at the folder off the interface thread, as it can be on a slow network drive. One that is given up goes
    /// on until Windows answers, so only a few are ever left.
    fn check_folder(&mut self, wizard: &mut Wizard, check: impl FnOnce(&Engine) -> Checked + Send + 'static) {
        if Arc::strong_count(&self.folder_checks) > MOST_CHECKS {
            wizard.error =
                "Earlier folder checks are still waiting for a drive to answer. Check that it is connected, then try again.".into();
            return;
        }
        let (engine, running) = (self.engine.clone(), self.folder_checks.clone());
        let (send, receive) = std::sync::mpsc::channel();
        match std::thread::Builder::new().name("check-folder".into()).spawn(move || {
            let checked = check(&engine);
            drop(running);
            let _ = send.send(checked);
        }) {
            Ok(_) => wizard.reviewing = Some(receive),
            Err(error) => wizard.error = format!("Could not check this folder. {error}"),
        }
    }

    fn read_install(&mut self, wizard: &mut Wizard) {
        let folder = if wizard.chosen.is_empty() {
            wizard.folder.trim()
        } else {
            &wizard.chosen
        };
        let folder = PathBuf::from(folder);
        self.check_folder(wizard, move |engine| Checked::Install(engine.inspect_install(&folder)));
    }

    fn check_place(&mut self, wizard: &mut Wizard) {
        let folder = wizard.folder.trim().to_owned();
        self.check_folder(wizard, move |engine| {
            Checked::Place(match new_install_problem(engine, &folder) {
                Some(problem) => Err(problem),
                None => Ok(engine.config().free_ports().0),
            })
        });
    }

    /// Adds the server. Returns false when it wasn't, or not yet, so the wizard stays open. The folder of a new one is
    /// looked at once more first, and this is called again when it is still fine.
    fn finish_wizard(&mut self, wizard: &mut Wizard) -> bool {
        // A background import or folder change may have finished while Review was open.
        if !wizard.import {
            let clear = std::mem::take(&mut wizard.clear);
            if self.wizard_name_taken(&wizard.name) {
                wizard.step = 1;
                wizard.error = "Another server already has that name. Pick a different one.".into();
                return false;
            }
            if !clear {
                self.check_place(wizard);
                return false;
            }
        }
        let (game, rcon) = self.engine.config().free_ports();
        let server = self.wizard_server(wizard, game, rcon);
        if wizard.import {
            let settled = match &wizard.found {
                Some((read, review)) => read
                    .settled(&review.name, &review.map, review.save.as_deref())
                    .map(|server| (server, Some(read.fingerprint))),
                None => Ok((server, None)),
            };
            let started = settled.and_then(|(server, expected)| self.engine.start_install_import_reported(server, expected, None));
            match started {
                Ok((_, receipt)) => wizard.imported = Some(receipt),
                Err(error) => wizard.error = error,
            }
            return false;
        }
        let index = match self.engine.add_saved_server(server) {
            Ok((index, _)) => index,
            Err(error) => {
                wizard.error = error;
                return false;
            }
        };
        self.open_server_at(index, Some((super::Page::Overview, 0)));
        self.engine.update(index, false);
        true
    }

    fn step_start(&mut self, ui: &mut Ui, wizard: &mut Wizard) {
        let choice = |ui: &mut Ui, mark: &str, label: &str, look: Look| {
            let button = button_row(ui, &[(&format!("{mark}  {label}"), look)]).remove(0);
            spoken(button, label).clicked()
        };
        if choice(ui, icon::ADD, "Create a new server", Look::Primary) {
            wizard.start(false);
        }
        ui.colored_label(
            MUTED,
            "Download a fresh install with SteamCMD. Allow at least 15 GB for the server.",
        );
        ui.add_space(6.0);
        if choice(ui, icon::FOLDER, "Use a server already on this PC", Look::Plain) {
            wizard.start(true);
        }
        ui.colored_label(MUTED, "Keep the existing folder and review the detected settings before adding it.");
        ui.add_space(6.0);
        if choice(ui, icon::IMPORT, "Import from ArkASM or ASADedicatedManager", Look::Plain) {
            wizard.from_arkasm = true;
        }
        ui.colored_label(MUTED, "Review servers and shared settings from another manager on the Import tab.");
    }

    fn step_details(&mut self, ui: &mut Ui, wizard: &mut Wizard) {
        form(ui, "wizard", |ui| {
            field(ui, "Server name", "Shown in this app and in the game's server list.", |ui| {
                if spoken(wide_text(ui, &mut wizard.name), "Server name").changed() {
                    wizard.clear_error();
                }
            });
            field(ui, "Map", "", |ui| drop(map_picker(ui, "wizard-map", &mut wizard.map)));
            field(ui, "Max players", "", |ui| {
                spoken(number(ui, amount(&mut wizard.players).range(1..=255)), "Max players");
            });
            field(ui, "Join password", "Leave empty to let anyone join.", |ui| {
                password_hinted(ui, &mut wizard.join_password, "Optional", "Join password");
            });
            who_can_join(ui, &mut wizard.every_platform);
        });
        if wizard.every_platform {
            ui.colored_label(MUTED, CONSOLE_MODS);
        }
    }

    fn step_folder(&mut self, ui: &mut Ui, wizard: &mut Wizard) {
        if wizard.import {
            ui.label("Pick the folder holding the server. Any folder inside it works too.");
        } else {
            if wizard.suggested.0 != wizard.name && wizard.folder == wizard.suggested.1 {
                let base = self.engine.config().default_servers_folder();
                wizard.folder = base.join(safe_folder_name(&wizard.name)).to_string_lossy().into_owned();
                wizard.suggested = (wizard.name.clone(), wizard.folder.clone());
            }
            ui.label("Choose an install folder with at least 15 GB free. Leave extra space for saves and backups.");
        }
        let mut browse = false;
        let typed = spoken(folder_field(ui, &mut wizard.folder, &mut browse), "Server folder");
        if wizard.focus && drawn(ui) {
            typed.request_focus();
            wizard.focus = false;
        }
        if typed.changed() {
            wizard.forget_choice();
        }
        // The picker runs off the interface thread, so the window stays alive while it is up.
        if let Some(path) = pick_folder_later(ui, ("wizard-folder", wizard.serial, wizard.import), browse) {
            wizard.folder = path;
            wizard.forget_choice();
        }
        let folder = wizard.folder.trim();
        if wizard.folder_edit.as_ref().is_none_or(|(last, _)| last != folder) {
            wizard.folder_edit = Some((folder.to_owned(), Instant::now()));
        }
        let wait = Duration::from_millis(250);
        let free = if !Path::new(folder).is_absolute() {
            None
        } else if wizard.folder_edit.as_ref().is_some_and(|(_, at)| at.elapsed() < wait) {
            ui.ctx().request_repaint_after(no_faster(wait));
            None
        } else {
            asked_later(ui, ("wizard-space", folder), Duration::from_secs(2), || {
                let folder = folder.to_owned();
                move || {
                    crate::arkasm_db::is_local(&folder)
                        .then(|| process::disk_free(Path::new(&folder)))
                        .flatten()
                }
            })
            .flatten()
        };
        if let Some(free) = free {
            ui.label(RichText::new(format!("{} free on this drive", process::format_bytes(free))).color(MUTED));
            if free < INSTALL_ROOM && !wizard.import {
                banner(
                    ui,
                    WARN,
                    "This drive may be too full. A server needs about 15 GB, and more as its world and backups grow.",
                    None,
                );
            }
        }
        if wizard.import {
            ui.label(RichText::new("Nothing is moved, copied or changed.").color(MUTED));
            if !wizard.installs.is_empty() {
                ui.add_space(6.0);
                let before = wizard.chosen.clone();
                install_list(ui, &wizard.installs, &mut wizard.chosen);
                if wizard.chosen != before {
                    wizard.clear_error();
                }
            }
        } else if known_on_disk(ui, &self.engine.config().steamcmd_path, Entry::File) == Some(false) {
            ui.label(RichText::new("SteamCMD, Steam's download tool, is set up for you.").color(MUTED));
        }
    }

    fn step_review(&mut self, ui: &mut Ui, wizard: &mut Wizard) {
        if wizard.import {
            if let Some((_, review)) = &mut wizard.found {
                review.show(ui, &mut wizard.focus);
            }
            return;
        }
        ui.label(RichText::new(format!("{} on {}", wizard.name, map_name(&wizard.map))).strong());
        ui.horizontal_wrapped(|ui| {
            ui.label(format!("Up to {} players", wizard.players));
            if wizard.join_password.is_empty() {
                pill(ui, "No join password", MUTED);
            } else {
                pill(ui, "Join password required", GOOD);
            }
            pill(ui, if wizard.every_platform { EVERY_PLATFORM } else { STEAM_ONLY }, MUTED);
        });
        ui.label(RichText::new(wizard.folder.as_str()).color(MUTED));
        ui.add_space(4.0);
        ui.label("Ports and a secure admin password are set up for you. You can change them later.");
        if let Some(port) = wizard.port {
            ui.label(format!(
                "To let friends outside your home join, forward UDP port {port} on your router. Overview shows this again."
            ));
        }
    }

    /// Validates the step and moves on, or leaves an error on screen.
    fn next_step(&mut self, wizard: &mut Wizard) -> bool {
        if wizard.reviewing.is_some() {
            return false;
        }
        wizard.clear_error();
        match wizard.step {
            1 if wizard.name.trim().is_empty() => wizard.error = "Give your server a name".into(),
            1 if self.wizard_name_taken(&wizard.name) => {
                wizard.error = "Another server already has that name. Pick a different one.".into()
            }
            2 if wizard.folder.trim().is_empty() => wizard.error = "Pick a folder first.".into(),
            // A relative one would mean another folder once the app starts from somewhere else.
            2 if !Path::new(wizard.folder.trim()).is_absolute() => {
                wizard.error = "Choose a full folder path, starting with a drive.".into();
            }
            2 if wizard.import => {
                if wizard.can_go_on().is_ok() {
                    self.read_install(wizard);
                }
            }
            2 => {
                wizard.folder = wizard.folder.trim().to_string();
                self.check_place(wizard);
            }
            3 => {
                let import = wizard.import;
                let review = wizard.found.as_mut().filter(|_| import);
                match review.and_then(|(_, review)| review.problem(|name| self.wizard_name_taken(name))) {
                    Some(problem) => wizard.error = problem.into(),
                    None => return true,
                }
            }
            _ => {}
        }
        if wizard.import {
            // Its next step comes once the folder is read.
            wizard.focus |= wizard.step == 2 && !wizard.error.is_empty();
            return false;
        }
        // The step after the folder comes once that is looked at.
        if wizard.error.is_empty() && wizard.reviewing.is_none() {
            wizard.step += 1;
        }
        false
    }

    pub(super) fn show_wizard(&mut self, ctx: &egui::Context) {
        let Some(mut wizard) = self.wizard.take() else { return };
        press_once(ctx);
        if let Some(review) = &wizard.reviewing {
            match review.try_recv() {
                Ok(result) => wizard.reviewed(result),
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    wizard.reviewing = None;
                    wizard.error = "The check stopped. Try again.".into();
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => {
                    let shown = modal(ctx, "wizard-review", |ui| {
                        ui.set_width((ctx.content_rect().width() - 80.0).clamp(180.0, 360.0));
                        let title = if wizard.import {
                            "Reading server settings…"
                        } else {
                            "Checking the folder…"
                        };
                        let close = closable_title(ui, title);
                        busy(ui);
                        ui.button("Cancel").clicked() || close
                    });
                    if shown.inner || shown.should_close() {
                        wizard.reviewing = None;
                        wizard.focus = true;
                    }
                    self.wizard = Some(wizard);
                    ctx.request_repaint_after(no_faster(Duration::from_millis(100)));
                    return;
                }
            }
        }
        if let Some(receipt) = &wizard.imported {
            match receipt.try_recv() {
                Ok(endpoint) => {
                    let index = self.engine.config().servers.iter().position(|server| server.endpoint == endpoint);
                    if let Some(index) = index {
                        self.open_server_at(index, Some((super::Page::Overview, 0)));
                    }
                    return;
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => {
                    let shown = modal(ctx, "wizard-import", |ui| {
                        ui.set_width((ctx.content_rect().width() - 80.0).clamp(180.0, 360.0));
                        let close = closable_title(ui, "Adding the server…");
                        busy(ui);
                        ui.label(RichText::new("You can close this window. Setup will continue in the background.").color(MUTED));
                        ui.button("Close").clicked() || close
                    });
                    if !shown.inner && !shown.should_close() {
                        self.wizard = Some(wizard);
                        ctx.request_repaint_after(no_faster(Duration::from_millis(100)));
                    }
                    return;
                }
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    wizard.imported = None;
                    // The notice says why. What was reviewed may be what changed, so it is read afresh.
                    wizard.again = true;
                    self.read_install(&mut wizard);
                }
            }
        }
        if wizard.clear {
            if !self.finish_wizard(&mut wizard) {
                wizard.focus = true;
                self.wizard = Some(wizard);
                ctx.request_repaint();
            }
            return;
        }
        let mut close = false;
        let mut finish = false;
        let mut way_out = None;
        let key = ("wizard", wizard.serial);
        modal(ctx, "wizard", |ui| {
            ui.push_id(key, |ui| {
                ui.set_width((ctx.content_rect().width() - 100.0).clamp(180.0, 560.0));
                let titles = ["Add a server", "About your server", "Server folder", "Review your server"];
                close = closable_title(ui, titles[wizard.step]);
                if wizard.step > 0 {
                    ui.horizontal_wrapped(|ui| {
                        let (step, steps) = if wizard.import { (wizard.step - 1, 2) } else { (wizard.step, 3) };
                        ui.label(RichText::new(format!("Step {step} of {steps}")).color(MUTED));
                        pill(ui, if wizard.import { "Existing server" } else { "New installation" }, ACCENT);
                    });
                }
                ui.add_space(6.0);
                // Long import errors can contain paths and several lines of details.
                // Reserve their space so the navigation buttons always stay on screen.
                let error_room = if wizard.error.is_empty() { 0.0 } else { 80.0 };
                let room = (ctx.content_rect().height() - 240.0 - error_room).max(96.0);
                let drawn_step = wizard.step;
                egui::ScrollArea::vertical()
                    .id_salt(("setup-step", wizard.import, wizard.step))
                    .max_height(room)
                    .min_scrolled_height(room)
                    .show(ui, |ui| match wizard.step {
                        0 => self.step_start(ui, &mut wizard),
                        1 => self.step_details(ui, &mut wizard),
                        2 => self.step_folder(ui, &mut wizard),
                        _ => self.step_review(ui, &mut wizard),
                    });
                if !wizard.error.is_empty() {
                    egui::ScrollArea::vertical()
                        .id_salt(("setup-error", wizard.step))
                        .max_height(error_room)
                        .min_scrolled_height(error_room)
                        .show(ui, |ui| {
                            ui.add(egui::Label::new(RichText::new(wizard.error.as_str()).color(BAD)).wrap());
                            way_out = match &wizard.way_out {
                                Some(way @ WayOut::Open(name, _)) => ui
                                    .button(format!("Open {}", super::dialogs::button_name(name)))
                                    .clicked()
                                    .then(|| way.clone()),
                                Some(WayOut::UseFolder) => ui.button("Use that server").clicked().then_some(WayOut::UseFolder),
                                None => None,
                            };
                        });
                }
                ui.add_space(8.0);
                // Not now on the left, then Back, and the step forward on the right.
                // On step 0 (non-destructive chooser), don't auto-focus "Not now" so Enter never dismisses it unexpectedly.
                if wizard.step == 0 {
                    ui.allocate_ui_with_layout(
                        egui::vec2(ui.available_width(), BUTTON_HEIGHT),
                        egui::Layout::right_to_left(egui::Align::Center),
                        |ui| {
                            close |= ui.button("Not now").clicked();
                        },
                    );
                } else {
                    super::dialogs::actions(ui, |ui| {
                        let label = match (wizard.step, wizard.import) {
                            (3, true) => "Add server",
                            (3, false) => "Create and install",
                            _ => "Continue",
                        };
                        let off = wizard.can_go_on().err();
                        let go = ui.add_enabled(off.is_none(), styled(label, Look::Primary));
                        // Right after a choice on the first step this is still that step's frame, and the next has other widgets.
                        if wizard.focus && wizard.step == drawn_step && drawn(ui) {
                            go.request_focus();
                            wizard.focus = false;
                        }
                        if super::client::explained(go, off).clicked() {
                            finish = self.next_step(&mut wizard);
                        }
                        if ui.button("Back").clicked() {
                            wizard.back();
                        }
                        close |= ui.button("Not now").clicked();
                    });
                }
            })
        });
        match way_out {
            Some(WayOut::Open(_, endpoint)) => {
                let index = self.engine.config().servers.iter().position(|server| server.endpoint == endpoint);
                if let Some(index) = index {
                    self.open_server_at(index, Some((super::Page::Overview, 0)));
                }
                close = true;
            }
            Some(WayOut::UseFolder) => {
                let folder = std::mem::take(&mut wizard.folder);
                wizard.start(true);
                wizard.folder = folder;
            }
            None => {}
        }
        if wizard.from_arkasm {
            self.view = super::View::AppSettings;
            self.tab = super::app_settings::IMPORT_TAB;
            close = true;
        }
        // Escape goes back a step, so one key press can't throw away what's been filled in. A drop-down or a text
        // box takes it first, and so does a pop-up over the wizard, as the close question can be.
        if wizard.reviewing.is_none() && self.escape(ctx) && !self.typing && !self.dialog_up {
            if wizard.step > 0 {
                wizard.back();
            } else {
                close = true;
            }
        }
        // A focused button already takes Enter as a click, and holding the key mustn't race through.
        let enter = ctx.input(|i| {
            i.events.iter().any(|e| {
                matches!(
                    e,
                    egui::Event::Key {
                        key: egui::Key::Enter,
                        pressed: true,
                        repeat: false,
                        ..
                    }
                )
            })
        });
        if wizard.step > 0 && !finish && !close && enter && !self.dialog_up && ctx.memory(|m| m.focused().is_none()) {
            finish = self.next_step(&mut wizard);
        }
        if finish && !close {
            if !self.finish_wizard(&mut wizard) {
                self.wizard = Some(wizard);
            }
        } else if !close {
            self.wizard = Some(wizard);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::import::among;
    use crate::paths::{own_dir, OwnDir};

    #[test]
    fn imported_server_waits_for_unsaved_edits_without_leaving_the_editor() {
        use crate::ui::{tests::test_app, Page, View};
        let ctx = egui::Context::default();
        let mut app = test_app(&ctx);
        app.open_server(0);
        app.open_page(Page::GameSettings);
        app.tab = 1;
        app.settings.loaded_for = Some(0);
        app.settings.draft_for_test();
        let (send, receipt) = std::sync::mpsc::channel();
        send.send(app.engine.config().servers[1].endpoint.clone()).unwrap();
        app.wizard = Some(Wizard {
            imported: Some(receipt),
            ..Default::default()
        });
        app.show_wizard(&ctx);
        assert!(matches!(app.dialog, Some(crate::ui::dialogs::Dialog::UnsavedRaw { .. })));
        assert!(app.view == View::Server(0) && app.page == Page::GameSettings && app.tab == 1);
        assert!(app.settings.drafts_unsaved());
        crate::ui::tests::draw_headless(&ctx, crate::ui::tests::TALL, Vec::new(), &mut |ui| app.show_dialog(ui.ctx()));
        crate::ui::tests::click_named(&ctx, crate::ui::tests::TALL, "Discard them", &mut |ui| app.show_dialog(ui.ctx()));
        assert!(app.view == View::Server(1) && app.page == Page::Overview && app.tab == 0);
        assert!(!app.settings.drafts_unsaved());
    }

    #[test]
    fn a_new_server_lets_every_platform_join_unless_steam_only_is_chosen() {
        use crate::ui::tests::{click_named, test_app, TALL};
        let ctx = egui::Context::default();
        let mut app = test_app(&ctx);
        let mut wizard = Wizard::default();
        wizard.start(false);
        assert_eq!(app.wizard_server(&wizard, 7777, 27020).platforms, ["PC", "PS5", "XSX", "WINGDK"]);
        click_named(&ctx, TALL, "Steam only", &mut |ui| app.step_details(ui, &mut wizard));
        assert_eq!(app.wizard_server(&wizard, 7777, 27020).platforms, ["PC"]);
        // One that is already here, and settings saved without the field, stay as they were.
        assert_eq!(app.wizard_server(&Wizard::existing(), 7777, 27020).platforms, ["PC"]);
        assert_eq!(serde_json::from_str::<Server>("{}").unwrap().platforms, ["PC"]);
    }

    #[test]
    fn setup_labels_the_inputs_and_keeps_actions_visible_after_a_long_error() {
        use crate::ui::tests::{draw_headless, test_app};
        let ctx = egui::Context::default();
        super::super::theme::apply(&ctx);
        let mut app = test_app(&ctx);
        let size = egui::vec2(860.0, 620.0);
        app.wizard = Some(Wizard {
            step: 1,
            error: "A very long error message.\n".repeat(40),
            ..Default::default()
        });
        let mut draw = |ui: &mut Ui| app.show_wizard(ui.ctx());
        for _ in 0..3 {
            draw_headless(&ctx, size, Vec::new(), &mut draw);
        }
        let shown = draw_headless(&ctx, size, Vec::new(), &mut draw);
        for name in ["Server name", "Map", "Max players", "Continue", "Back", "Not now"] {
            let rect = shown.named(name).unwrap_or_else(|| panic!("missing {name}")).3.unwrap();
            assert!(rect.top() >= 0.0 && rect.bottom() <= size.y, "{name}: {rect:?}");
        }
    }

    #[test]
    fn closing_a_server_check_returns_to_setup_and_closing_setup_adds_nothing() {
        use crate::ui::tests::{click_named, draw_headless, test_app};
        let ctx = egui::Context::default();
        super::super::theme::apply(&ctx);
        let mut app = test_app(&ctx);
        let size = egui::vec2(940.0, 600.0);
        let before = app.engine.config().servers.len();
        let (_checking, review) = std::sync::mpsc::channel();
        app.wizard = Some(Wizard {
            step: 1,
            name: "My setup".into(),
            reviewing: Some(review),
            ..Default::default()
        });
        let close = |app: &mut App| {
            let mut draw = |ui: &mut Ui| app.show_wizard(ui.ctx());
            for _ in 0..3 {
                draw_headless(&ctx, size, Vec::new(), &mut draw);
            }
            click_named(&ctx, size, "Close", &mut draw);
        };
        close(&mut app);
        let wizard = app.wizard.as_ref().unwrap();
        assert!(wizard.reviewing.is_none());
        assert_eq!(wizard.name, "My setup");
        close(&mut app);
        assert!(app.wizard.is_none());
        assert_eq!(app.engine.config().servers.len(), before);
    }

    #[test]
    fn switching_setup_paths_forgets_the_other_folder_and_trust() {
        let mut review = ImportReview::new(Default::default(), "Existing".into(), Vec::new());
        review.trust_backups = true;
        let read = InstallReview {
            server: Server::default(),
            fingerprint: [0; 32],
            notes: Vec::new(),
            facts: Default::default(),
        };
        let mut wizard = Wizard {
            import: true,
            folder: "Existing server".into(),
            found: Some((read, review)),
            ..Default::default()
        };
        wizard.start(true);
        assert_eq!(wizard.folder, "Existing server");
        wizard.start(false);
        assert!(wizard.folder.is_empty());
        assert!(wizard.found.is_none(), "the trust goes with what it was given to");
        assert_eq!(wizard.step, 1);
        wizard.folder = "New server".into();
        wizard.start(true);
        assert!(wizard.folder.is_empty());
    }

    #[test]
    fn folder_names_are_safe() {
        assert_eq!(safe_folder_name("My: Server/1"), "My_ Server_1");
        assert_eq!(safe_folder_name("  "), "Server");
    }

    /// A folder of its own holding an install in each of `names`, and the app to add them to.
    fn installs(name: &str, names: &[&str]) -> (App, OwnDir) {
        let root = own_dir(name);
        for install in names {
            let server = Server {
                folder: root.0.join(install).to_string_lossy().into_owned(),
                ..Server::default()
            };
            std::fs::create_dir_all(server.win64()).unwrap();
            std::fs::create_dir_all(server.ini_dir()).unwrap();
            std::fs::write(server.server_exe(), "").unwrap();
            std::fs::write(
                server.ini_dir().join("GameUserSettings.ini"),
                "[ServerSettings]\nServerPassword=locked\n[/Script/Engine.GameSession]\nMaxPlayers=70\n",
            )
            .unwrap();
        }
        let app = crate::ui::tests::test_app(&egui::Context::default());
        let steamcmd = root.0.join("steamcmd.exe");
        std::fs::write(&steamcmd, "").unwrap();
        app.engine.config().steamcmd_path = steamcmd.to_string_lossy().into_owned();
        (app, root)
    }

    /// The error left by going on from `step` with this folder, and the step and folder it came to.
    fn went(app: &mut App, import: bool, step: usize, name: &str, folder: &str) -> (String, usize, String) {
        let mut wizard = Wizard {
            import,
            step,
            name: name.into(),
            folder: folder.into(),
            ..Wizard::default()
        };
        app.next_step(&mut wizard);
        if let Some(review) = wizard.reviewing.take() {
            wizard.reviewed(review.recv_timeout(Duration::from_secs(10)).unwrap());
        }
        (wizard.error, wizard.step, wizard.folder)
    }

    #[test]
    fn each_step_refuses_what_it_should() {
        let (mut app, root) = installs("steps", &["Here"]);
        let taken = root.0.join("Taken").to_string_lossy().into_owned();
        app.engine.config().servers[1].folder.clone_from(&taken);
        let here = root.0.join("Here").to_string_lossy().into_owned();
        let fresh = root.0.join("Fresh").to_string_lossy().into_owned();
        let missing = root.0.join("Nothing").to_string_lossy().into_owned();
        for (import, step, name, folder, error) in [
            (false, 1, "  ", fresh.as_str(), "Give your server a name"),
            (false, 1, "ragnarok cluster ", &fresh, "Another server already has that name"),
            (false, 1, "New", &fresh, ""),
            (false, 2, "New", "  ", "Pick a folder"),
            (false, 2, "New", "Servers/Island", "Choose a full folder path"),
            (false, 2, "New", &taken, "Another server already uses that folder"),
            (false, 2, "New", &here, "This folder already holds an ARK server"),
            (false, 2, "New", &fresh, ""),
            (true, 2, "New", "", "Pick a folder"),
            (true, 2, "New", "Servers/Island", "Choose a full folder path"),
            (
                true,
                2,
                "New",
                &missing,
                "That folder can't be found. Check that its drive is connected.",
            ),
            (true, 2, "New", &taken, "That folder can't be found."),
            (true, 2, "New", &here, ""),
        ] {
            let (said, at, _) = went(&mut app, import, step, name, folder);
            assert!(
                said.starts_with(error) && said.is_empty() == error.is_empty(),
                "import {import}, step {step}, {name:?}, {folder:?}: {said:?}"
            );
            assert_eq!(at, if error.is_empty() { step + 1 } else { step });
        }
        // A missing SteamCMD stops nothing, as the install downloads it.
        app.engine.config().steamcmd_path.clear();
        assert_eq!(went(&mut app, false, 2, "New", &fresh), (String::new(), 3, fresh));
    }

    #[test]
    fn new_install_stays_in_review_if_the_server_cannot_be_saved() {
        let (mut app, root) = installs("wizard-save-retry", &[]);
        app.engine.use_test_settings_target(&root.0.join("config.json"));
        app.engine.config().no_save = true;
        let folder = root.0.join("New");
        let mut wizard = Wizard {
            step: 3,
            name: "New".into(),
            folder: folder.to_string_lossy().into_owned(),
            ..Wizard::default()
        };
        let count = app.engine.config().servers.len();
        assert!(!finished(&mut app, &mut wizard));
        assert_eq!(app.engine.config().servers.len(), count);
        assert_eq!(wizard.step, 3);
        assert!(wizard.error.contains("couldn't be saved"));
        assert!(!folder.exists());
    }

    #[test]
    fn new_install_rechecks_the_name_folder_and_steamcmd_after_review() {
        let (mut app, root) = installs("wizard-new-review", &[]);
        let mut wizard = Wizard {
            step: 2,
            name: "New".into(),
            folder: root.0.join("New").to_string_lossy().into_owned(),
            ..Wizard::default()
        };
        let count = app.engine.config().servers.len();
        go_on(&mut app, &mut wizard);
        assert_eq!(wizard.step, 3);
        app.engine.config().servers[0].name = "NEW".into();
        assert!(!finished(&mut app, &mut wizard));
        assert!(wizard.step == 1 && wizard.error.contains("name"));
        wizard.name = "New island".into();
        go_on(&mut app, &mut wizard);
        go_on(&mut app, &mut wizard);
        assert_eq!(wizard.step, 3);
        app.engine.config().servers[0].folder.clone_from(&wizard.folder);
        assert!(!finished(&mut app, &mut wizard));
        assert!(wizard.step == 2 && wizard.error.contains("folder"));
        app.engine.config().servers[0].folder.clear();
        go_on(&mut app, &mut wizard);
        assert_eq!(wizard.step, 3);
        assert_eq!(app.engine.config().servers.len(), count);
        // SteamCMD going missing meanwhile is no reason to stop: the install downloads it.
        app.engine.config().steamcmd_path.clear();
        assert_eq!(new_install_problem(&app.engine, &wizard.folder), None);
    }

    #[test]
    fn a_new_server_is_never_made_over_an_install() {
        let (mut app, root) = installs("over", &["Old"]);
        let old = root.0.join("Old").to_string_lossy().into_owned();
        let ini = Server {
            folder: old.clone(),
            ..Server::default()
        }
        .ini_dir()
        .join("GameUserSettings.ini");
        let before = std::fs::read(&ini).unwrap();
        let separator = std::path::MAIN_SEPARATOR;
        for folder in [old.clone(), format!("{old}{separator}ShooterGame"), format!(" {old}{separator} ")] {
            assert!(
                went(&mut app, false, 2, "New", &folder)
                    .0
                    .contains("Use a server already on this PC"),
                "{folder}"
            );
        }
        // Put there after the folder was checked.
        let mut wizard = Wizard {
            step: 3,
            name: "New".into(),
            folder: old,
            ..Wizard::default()
        };
        let count = app.engine.config().servers.len();
        assert!(!finished(&mut app, &mut wizard), "the wizard stays open");
        assert!(wizard.step == 2 && wizard.error == HOLDS_ONE, "{}", wizard.error);
        assert_eq!(app.engine.config().servers.len(), count);
        assert_eq!(std::fs::read(&ini).unwrap(), before);
        // A folder beside other servers is a new one's usual place.
        assert_eq!(went(&mut app, false, 2, "New", &root.0.to_string_lossy()).0, "");
    }

    #[test]
    fn an_install_straight_on_a_drive_isnt_the_whole_drive() {
        let root = Path::new(if cfg!(windows) { "D:\\" } else { "/" });
        assert!(!among(root, &root.join("Servers/New")));
        assert!(among(root, root));
        assert!(among(root, &root.join("ShooterGame/Saved")));
        assert!(among(&root.join("Old"), &root.join("Old/New")));
    }

    #[test]
    fn the_folder_stored_is_the_one_checked() {
        let (mut app, root) = installs("trim", &[]);
        let folder = root.0.join("New").to_string_lossy().into_owned();
        let (error, _, stored) = went(&mut app, false, 2, "New", &format!("  {folder} \n"));
        assert_eq!((error.as_str(), stored.as_str()), ("", folder.as_str()));
    }

    /// The setup for a server that is here, with `folder` read.
    fn read(app: &mut App, folder: &Path) -> Wizard {
        let mut wizard = Wizard::existing();
        wizard.folder = folder.to_string_lossy().into_owned();
        go_on(app, &mut wizard);
        wizard
    }

    fn go_on(app: &mut App, wizard: &mut Wizard) {
        assert!(!app.next_step(wizard));
        if let Some(review) = wizard.reviewing.take() {
            wizard.reviewed(review.recv_timeout(Duration::from_secs(10)).unwrap());
        }
    }

    /// The last step of a new server, with the look at its folder that comes first. Whether the server was added.
    fn finished(app: &mut App, wizard: &mut Wizard) -> bool {
        assert!(!app.finish_wizard(wizard), "nothing is added before the folder is looked at");
        if let Some(check) = wizard.reviewing.take() {
            wizard.reviewed(check.recv_timeout(Duration::from_secs(10)).unwrap());
        }
        wizard.clear && app.finish_wizard(wizard)
    }

    #[test]
    fn a_folder_that_does_not_answer_never_holds_the_window_up() {
        let (mut app, root) = installs("slow-folder", &[]);
        let folder = root.0.join("New").to_string_lossy().into_owned();
        let mut wizard = Wizard {
            step: 2,
            name: "New".into(),
            folder: folder.clone(),
            suggested: ("New".into(), String::new()),
            ..Wizard::default()
        };
        // Both steps that need to know about the folder ask for it elsewhere.
        assert!(!app.next_step(&mut wizard));
        assert!(wizard.reviewing.take().is_some() && wizard.step == 2);
        wizard.step = 3;
        let count = app.engine.config().servers.len();
        assert!(!app.finish_wizard(&mut wizard));
        assert!(wizard.reviewing.take().is_some() && wizard.error.is_empty());
        let settled = |app: &App| {
            let started = Instant::now();
            while Arc::strong_count(&app.folder_checks) > 1 {
                assert!(started.elapsed() < Duration::from_secs(10));
                std::thread::sleep(Duration::from_millis(5));
            }
        };
        settled(&app);

        // A share that never answers, given up on again and again.
        let ctx = egui::Context::default();
        apply(&ctx);
        let mut held = Vec::new();
        for _ in 0..MOST_CHECKS {
            let (answer, share) = std::sync::mpsc::channel::<()>();
            held.push(answer);
            app.check_folder(&mut wizard, move |_| {
                let _ = share.recv();
                Checked::Place(Ok(7777))
            });
            app.wizard = Some(wizard);
            let mut draw = |ui: &mut Ui| app.show_wizard(ui.ctx());
            for _ in 0..3 {
                crate::ui::tests::draw_headless(&ctx, WINDOW, Vec::new(), &mut draw);
            }
            let shown = crate::ui::tests::draw_headless(&ctx, WINDOW, Vec::new(), &mut draw);
            assert!(shown.text.contains("Checking the folder"), "{}", shown.text);
            crate::ui::tests::click_named(&ctx, WINDOW, "Cancel", &mut draw);
            wizard = app.wizard.take().unwrap();
            assert!(wizard.reviewing.is_none() && wizard.step == 3 && wizard.folder == folder);
        }
        assert!(!app.finish_wizard(&mut wizard));
        assert!(wizard.reviewing.is_none(), "no more are left waiting");
        assert!(
            wizard.error.starts_with("Earlier folder checks are still waiting"),
            "{}",
            wizard.error
        );
        assert_eq!(app.engine.config().servers.len(), count);
        // Once Windows gives up on them, it works again.
        drop(held);
        settled(&app);
        wizard.step = 2;
        wizard.clear_error();
        go_on(&mut app, &mut wizard);
        assert_eq!((wizard.step, wizard.error.as_str()), (3, ""));
    }

    /// Everything under `folder`, to tell whether anything was written.
    fn files(folder: &Path) -> Vec<(PathBuf, Option<Vec<u8>>)> {
        let mut all = Vec::new();
        for entry in std::fs::read_dir(folder).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                all.extend(files(&path));
                all.push((path, None));
            } else {
                all.push((path.clone(), Some(std::fs::read(path).unwrap())));
            }
        }
        all.sort();
        all
    }

    fn save_world(root: &Path, install: &str, map: &str) {
        let folder = root.join(install).join("ShooterGame/Saved/SavedArks").join(map);
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(folder.join(format!("{map}.ark")), "world").unwrap();
    }

    const WINDOW: egui::Vec2 = egui::vec2(860.0, 620.0);

    #[test]
    fn a_folder_with_several_servers_asks_which_one() {
        let (mut app, root) = installs("several", &["A", "B", "C"]);
        let path = |name: &str| root.0.join(name).to_string_lossy().into_owned();
        app.engine.add_server(Server {
            folder: path("A"),
            ..Server::default()
        });
        let wizard = read(&mut app, &root.0);
        assert_eq!((wizard.step, wizard.error.as_str()), (2, ""), "none is taken without asking");
        assert_eq!(wizard.installs.len(), 3);
        assert!(wizard.installs[0].taken && !wizard.installs[1].taken);
        assert_eq!(wizard.chosen, path("B"), "the first that is free");
        app.wizard = Some(wizard);
        let ctx = egui::Context::default();
        apply(&ctx);
        let mut draw = |ui: &mut Ui| app.show_wizard(ui.ctx());
        for _ in 0..3 {
            crate::ui::tests::draw_headless(&ctx, WINDOW, Vec::new(), &mut draw);
        }
        let shown = crate::ui::tests::draw_headless(&ctx, WINDOW, Vec::new(), &mut draw);
        assert!(shown.text.contains("This folder holds 3 servers. Choose one."), "{}", shown.text);
        assert!(shown.text.contains("Already in the Hub"));
        assert!(shown.named("Choose server: A").unwrap().2, "one in the Hub can't be chosen");
        crate::ui::tests::click_named(&ctx, WINDOW, "Choose server: C", &mut draw);
        let mut wizard = app.wizard.take().unwrap();
        assert_eq!(wizard.chosen, path("C"));
        go_on(&mut app, &mut wizard);
        assert_eq!(wizard.step, 3, "{}", wizard.error);
        assert_eq!(wizard.found.as_ref().unwrap().0.server.folder, path("C"));
        wizard.back();
        assert_eq!((wizard.step, wizard.installs.len()), (2, 3), "the choice is still there");
        assert_eq!(wizard.folder, root.0.to_string_lossy());
        for name in ["B", "C"] {
            app.engine.add_server(Server {
                folder: path(name),
                ..Server::default()
            });
        }
        let mut wizard = read(&mut app, &root.0);
        assert!(wizard.chosen.is_empty() && wizard.can_go_on().is_err());
        assert!(!app.next_step(&mut wizard) && wizard.reviewing.is_none());
    }

    #[test]
    fn one_world_needs_no_question_and_nothing_is_written_before_the_last_step() {
        let (mut app, root) = installs("one-world", &["Ragnarok Ünïted"]);
        save_world(&root.0, "Ragnarok Ünïted", "Ragnarok_WP");
        app.engine.use_test_settings_target(&root.0.join("state").join("config.json"));
        app.engine.config().no_save = false;
        let before = files(&root.0);
        let count = app.engine.config().servers.len();
        let mut wizard = read(&mut app, &root.0.join("Ragnarok Ünïted"));
        assert_eq!(wizard.step, 3, "{}", wizard.error);
        let review = &wizard.found.as_ref().unwrap().1;
        assert_eq!((review.name.as_str(), review.map.as_str()), ("Ragnarok Ünïted", "Ragnarok_WP"));
        assert_eq!(review.facts.map_note, "Found from its world");
        // Out by every step, as Back, Not now and Escape do it.
        wizard.back();
        assert_eq!(wizard.step, 2);
        assert!(!wizard.folder.is_empty());
        wizard.back();
        assert_eq!(wizard.step, 0);
        assert_eq!(files(&root.0), before, "reading and going back write nothing");
        assert_eq!(app.engine.config().servers.len(), count);

        let mut wizard = read(&mut app, &root.0.join("Ragnarok Ünïted"));
        assert!(app.next_step(&mut wizard), "{}", wizard.error);
        assert!(!app.finish_wizard(&mut wizard));
        let endpoint = wizard.imported.take().unwrap().recv_timeout(Duration::from_secs(10)).unwrap();
        let added = app
            .engine
            .config()
            .servers
            .iter()
            .find(|s| s.endpoint == endpoint)
            .cloned()
            .unwrap();
        assert_eq!((added.map.as_str(), added.max_players), ("Ragnarok_WP", 70));
        assert_eq!(added.session_name, "Ragnarok Ünïted", "the files held none");
        assert!(!added.rcon_password.is_empty(), "a new admin password was made");
        assert_eq!(added.server_password, "locked");
    }

    #[test]
    fn several_worlds_are_asked_about_and_a_choice_survives_reading_again() {
        let (mut app, root) = installs("two-worlds", &["A"]);
        save_world(&root.0, "A", "Ragnarok_WP");
        save_world(&root.0, "A", "TheIsland_WP");
        let mut wizard = read(&mut app, &root.0.join("A"));
        assert_eq!(wizard.step, 3, "{}", wizard.error);
        assert!(wizard.found.as_ref().unwrap().1.map.is_empty(), "never chosen for the owner");
        assert_eq!(wizard.can_go_on(), Err("Choose the map first"));
        assert!(!app.next_step(&mut wizard));
        assert_eq!(wizard.error, "Choose the map first");
        app.wizard = Some(wizard);
        let ctx = egui::Context::default();
        apply(&ctx);
        let mut draw = |ui: &mut Ui| app.show_wizard(ui.ctx());
        for _ in 0..3 {
            crate::ui::tests::draw_headless(&ctx, WINDOW, Vec::new(), &mut draw);
        }
        let shown = crate::ui::tests::draw_headless(&ctx, WINDOW, Vec::new(), &mut draw);
        assert!(shown.named("Add server").unwrap().2, "it is off until a map is chosen");
        assert!(shown.text.contains("This folder holds 2 worlds. Choose the one this server plays."));
        let focused = ctx.memory(|m| m.focused()).and_then(|id| ctx.read_response(id)).map(|r| r.rect);
        assert_eq!(focused, shown.named("Map").unwrap().3, "the question has the keyboard");

        let mut wizard = app.wizard.take().unwrap();
        let review = &mut wizard.found.as_mut().unwrap().1;
        review.map = "TheIsland_WP".into();
        review.name = "Mine".into();
        wizard.back();
        go_on(&mut app, &mut wizard);
        let review = &wizard.found.as_ref().unwrap().1;
        assert_eq!((review.map.as_str(), review.name.as_str()), ("TheIsland_WP", "Mine"));
        assert!(app.next_step(&mut wizard), "{}", wizard.error);
    }

    #[test]
    fn a_folder_already_in_the_hub_offers_to_open_its_server() {
        let (mut app, root) = installs("taken", &["A"]);
        app.engine.config().servers[1].folder = root.0.join("A").to_string_lossy().into_owned();
        let wizard = read(&mut app, &root.0.join("A"));
        assert_eq!(
            (wizard.step, wizard.error.as_str()),
            (2, "Ragnarok Cluster already uses that folder.")
        );
        app.wizard = Some(wizard);
        let ctx = egui::Context::default();
        apply(&ctx);
        let mut draw = |ui: &mut Ui| app.show_wizard(ui.ctx());
        for _ in 0..3 {
            crate::ui::tests::draw_headless(&ctx, WINDOW, Vec::new(), &mut draw);
        }
        crate::ui::tests::click_named(&ctx, WINDOW, "Open Ragnarok Cluster", &mut draw);
        assert!(app.wizard.is_none() && app.view == crate::ui::View::Server(1));
    }

    #[test]
    fn a_new_server_over_an_install_can_become_that_servers_import() {
        let (mut app, root) = installs("use-it", &["A"]);
        let folder = root.0.join("A").to_string_lossy().into_owned();
        let mut wizard = Wizard {
            step: 2,
            folder: folder.clone(),
            suggested: ("My ARK Server".into(), String::new()),
            ..Wizard::default()
        };
        go_on(&mut app, &mut wizard);
        app.wizard = Some(wizard);
        let ctx = egui::Context::default();
        apply(&ctx);
        let mut draw = |ui: &mut Ui| app.show_wizard(ui.ctx());
        for _ in 0..3 {
            crate::ui::tests::draw_headless(&ctx, WINDOW, Vec::new(), &mut draw);
        }
        crate::ui::tests::click_named(&ctx, WINDOW, "Use that server", &mut draw);
        let wizard = app.wizard.as_ref().unwrap();
        assert!(wizard.import && wizard.step == 2 && wizard.error.is_empty());
        assert_eq!(wizard.folder, folder);
    }

    #[test]
    fn a_server_that_could_not_be_added_is_read_again() {
        let (mut app, root) = installs("changed", &["A"]);
        save_world(&root.0, "A", "Ragnarok_WP");
        // Saving works, so only the changed files can be what stops it.
        app.engine.use_test_settings_target(&root.0.join("state").join("config.json"));
        app.engine.config().no_save = false;
        let mut wizard = read(&mut app, &root.0.join("A"));
        wizard.found.as_mut().unwrap().1.name = "Mine".into();
        // The game writes its settings while the review is open.
        let ini = Path::new(&wizard.folder).join("ShooterGame/Saved/Config/WindowsServer/GameUserSettings.ini");
        std::fs::write(ini, "[/Script/Engine.GameSession]\nMaxPlayers=12\n").unwrap();
        let count = app.engine.config().servers.len();
        assert!(!app.finish_wizard(&mut wizard));
        app.wizard = Some(wizard);
        let ctx = egui::Context::default();
        apply(&ctx);
        let started = Instant::now();
        while app
            .wizard
            .as_ref()
            .is_some_and(|w| w.imported.is_some() || w.reviewing.is_some() || w.error.is_empty())
        {
            assert!(started.elapsed() < Duration::from_secs(10));
            crate::ui::tests::draw_headless(&ctx, WINDOW, Vec::new(), &mut |ui| app.show_wizard(ui.ctx()));
            std::thread::sleep(Duration::from_millis(10));
        }
        let wizard = app.wizard.as_ref().unwrap();
        assert_eq!(app.engine.config().servers.len(), count);
        assert_eq!(wizard.error, "The server wasn't added. Look over what was found and try again.");
        let (_, review) = wizard.found.as_ref().unwrap();
        assert_eq!((wizard.step, review.facts.players, review.name.as_str()), (3, 12, "Mine"));
        let told: Vec<String> = crate::engine::lock(&app.engine.toasts).iter().map(|t| t.text.clone()).collect();
        assert!(told.iter().any(|t| t.contains("Settings changed after preview")), "{told:?}");
    }

    #[test]
    fn a_world_a_start_script_named_is_the_one_the_server_starts_on() {
        let (mut app, root) = installs("scripted", &["A"]);
        let world = root.0.join("A/ShooterGame/Saved/MyWorld/Ragnarok_WP/Ragnarok_WP.ark");
        std::fs::create_dir_all(world.parent().unwrap()).unwrap();
        std::fs::write(&world, "world").unwrap();
        app.engine.use_test_settings_target(&root.0.join("state").join("config.json"));
        app.engine.config().no_save = false;
        let wizard = read(&mut app, &root.0.join("A"));
        assert_eq!(wizard.step, 3, "{}", wizard.error);
        assert!(wizard.can_go_on().is_err(), "it is asked about");
        app.wizard = Some(wizard);
        let ctx = egui::Context::default();
        apply(&ctx);
        let mut draw = |ui: &mut Ui| app.show_wizard(ui.ctx());
        for _ in 0..3 {
            crate::ui::tests::draw_headless(&ctx, WINDOW, Vec::new(), &mut draw);
        }
        let shown = crate::ui::tests::draw_headless(&ctx, WINDOW, Vec::new(), &mut draw);
        assert!(
            shown.text.contains("A world was found in the save folder MyWorld."),
            "{}",
            shown.text
        );
        let mut wizard = app.wizard.take().unwrap();
        let review = &mut wizard.found.as_mut().unwrap().1;
        (review.map, review.save) = ("Ragnarok_WP".into(), Some("MyWorld".into()));
        // Back and forth keeps it.
        wizard.back();
        go_on(&mut app, &mut wizard);
        assert_eq!(wizard.found.as_ref().unwrap().1.save.as_deref(), Some("MyWorld"));
        assert!(app.next_step(&mut wizard), "{}", wizard.error);
        assert!(!app.finish_wizard(&mut wizard));
        let endpoint = wizard.imported.take().unwrap().recv_timeout(Duration::from_secs(10)).unwrap();
        let config = app.engine.config();
        let added = config.servers.iter().find(|s| s.endpoint == endpoint).unwrap();
        assert_eq!(added.extra_args, "?AltSaveDirectoryName=MyWorld");
        assert!(added.saves_dir().join("Ragnarok_WP.ark").is_file());
    }

    #[test]
    fn the_review_shows_what_the_imports_own_files_say() {
        let (mut app, root) = installs("review", &["A"]);
        std::fs::write(root.0.join("Settings.config"), r#"{"ServerMap":"Ragnarok_WP"}"#).unwrap();
        let mut wizard = Wizard {
            import: true,
            step: 2,
            name: "New".into(),
            folder: root.0.join("A").to_string_lossy().into_owned(),
            ..Wizard::default()
        };
        app.next_step(&mut wizard);
        if let Some(review) = wizard.reviewing.take() {
            wizard.reviewed(review.recv_timeout(Duration::from_secs(10)).unwrap());
        }
        assert_eq!(wizard.step, 3, "{}", wizard.error);
        app.wizard = Some(wizard);
        let ctx = egui::Context::default();
        apply(&ctx);
        ctx.enable_accesskit();
        let mut said = String::new();
        for _ in 0..3 {
            let mut output = ctx.run_ui(egui::RawInput::default(), |ui| app.show_wizard(ui.ctx()));
            output.textures_delta.clear();
            said = output
                .platform_output
                .accesskit_update
                .unwrap()
                .nodes
                .iter()
                .filter_map(|(_, node)| node.value().map(str::to_string))
                .collect::<Vec<_>>()
                .join("\n");
        }
        let imported_map = "Map, Ragnarok, from ArkASM";
        assert!(said.contains(imported_map) && said.contains("Players, Up to 70"), "{said}");
        assert!(said.contains("Join password, Set") && !said.contains("locked"), "{said}");
    }

    #[test]
    fn an_import_stops_when_its_settings_file_cant_be_read() {
        let ctx = egui::Context::default();
        let mut app = crate::ui::tests::test_app(&ctx);
        let root = own_dir("import-unreadable");
        let mut wizard = Wizard {
            import: true,
            folder: root.0.to_string_lossy().into_owned(),
            ..Wizard::default()
        };
        // A folder where the file should be can't be read, like a file another program holds.
        let ini = Server {
            folder: wizard.folder.clone(),
            ..Server::default()
        }
        .ini_dir();
        std::fs::create_dir_all(ini.join("GameUserSettings.ini")).unwrap();
        let before = app.engine.config().servers.len();
        assert!(!app.finish_wizard(&mut wizard));
        assert!(wizard.imported.take().unwrap().recv_timeout(Duration::from_secs(5)).is_err());
        assert_eq!(
            app.engine.config().servers.len(),
            before,
            "a server added now would start with a blank join password"
        );
    }
}
