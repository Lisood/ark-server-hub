//! The guided setup for a new server, or for one already on this PC.
use super::theme::*;
use super::App;
use crate::config::{random_password, Server};
use crate::import::{holds_a_server, MAPS};
use crate::process;
use eframe::egui::{self, RichText, Ui};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Roughly what a fresh server takes on disk.
const INSTALL_ROOM: u64 = 15 * 1024 * 1024 * 1024;

type InstallReview = Result<(Server, [u8; 32], Vec<String>), String>;

pub struct Wizard {
    trust_backups: bool,
    reviewing: Option<std::sync::mpsc::Receiver<InstallReview>>,
    /// Its own for each time it is opened, so Ctrl+Z never brings back what was typed for an earlier server.
    serial: u64,
    /// The exact profile the operator reviewed, its source fingerprint and any adjustments.
    found: Option<(Box<Server>, [u8; 32], Vec<String>)>,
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
    steam_busy: Arc<AtomicBool>,
    error: String,
    /// Wait until typing pauses before asking Windows about a new path.
    folder_edit: Option<(String, Instant)>,
    /// Asked to move the servers over from ArkASM, which App settings does in one go.
    from_arkasm: bool,
}

impl Wizard {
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
            self.trust_backups = false;
            self.folder_edit = None;
        }
        self.import = import;
        self.step = 1;
    }

    fn reviewed(&mut self, result: InstallReview) {
        self.reviewing = None;
        self.trust_backups = false;
        match result {
            Ok((server, digest, notes)) => {
                self.folder.clone_from(&server.folder);
                self.found = Some((Box::new(server), digest, notes));
                self.step = 3;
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
            trust_backups: false,
            found: None,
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
            steam_busy: Arc::new(AtomicBool::new(false)),
            error: String::new(),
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

impl App {
    /// The server as the wizard has it.
    fn wizard_server(&self, wizard: &Wizard, game: u16, rcon: u16) -> Server {
        Server {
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

    fn new_install_problem(&self, folder: &str) -> Option<&'static str> {
        let folder = folder.trim();
        if holds_a_server(Path::new(folder)) {
            Some("This folder already holds an ARK server. Go back and choose Use a server already on this PC.")
        } else if self.engine.folder_owner(folder, None).is_some() {
            Some("Another server already uses that folder. Pick a different one.")
        } else {
            let steamcmd = self.engine.config().steamcmd_path.clone();
            (!Path::new(&steamcmd).is_file()).then_some("Set up SteamCMD first")
        }
    }

    /// Adds the server. Returns false when it wasn't, so the wizard stays open to try again.
    fn finish_wizard(&mut self, wizard: &mut Wizard) -> bool {
        // A background import or folder change may have finished while Review was open.
        if !wizard.import {
            if self.wizard_name_taken(&wizard.name) {
                wizard.step = 1;
                wizard.error = "Another server already has that name. Pick a different one.".into();
                return false;
            }
            if let Some(problem) = self.new_install_problem(&wizard.folder) {
                wizard.step = 2;
                wizard.error = problem.into();
                return false;
            }
        }
        let (game, rcon) = self.engine.config().free_ports();
        let server = self.wizard_server(wizard, game, rcon);
        if wizard.import {
            let (server, expected) = wizard
                .found
                .as_ref()
                .map_or((server, None), |(reviewed, digest, _)| (*reviewed.clone(), Some(*digest)));
            match self.engine.start_install_import_reported(server, expected, None) {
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
        if wizard.import {
            ui.label(RichText::new("Select the current map. A different map starts a new world. You can review the detected settings before adding the server.").color(WARN));
        }
        form(ui, "wizard", |ui| {
            field(ui, "Server name", "Shown in this app and in the game's server list.", |ui| {
                if spoken(wide_text(ui, &mut wizard.name), "Server name").changed() {
                    wizard.error.clear();
                }
            });
            field(ui, "Map", "", |ui| {
                let map = egui::ComboBox::from_id_salt("wizard-map")
                    .selected_text(map_name(&wizard.map))
                    .width(220.0)
                    .show_ui(ui, |ui| {
                        for map in MAPS {
                            ui.selectable_value(&mut wizard.map, map.to_string(), map_name(map));
                        }
                    });
                spoken(map.response, "Map");
            });
            field(ui, "Max players", "", |ui| {
                spoken(number(ui, amount(&mut wizard.players).range(1..=255)), "Max players");
            });
            field(ui, "Join password", "Leave empty to let anyone join.", |ui| {
                password_hinted(ui, &mut wizard.join_password, "Optional", "Join password");
            });
        });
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
        if spoken(folder_field(ui, &mut wizard.folder, &mut browse), "Server folder").changed() {
            wizard.error.clear();
        }
        // The picker runs off the interface thread, so the window stays alive while it is up.
        if let Some(path) = pick_folder_later(ui, ("wizard-folder", wizard.serial, wizard.import), browse) {
            wizard.folder = path;
            wizard.error.clear();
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
        if !wizard.import {
            let steamcmd_ready = known_on_disk(ui, &self.engine.config().steamcmd_path, Entry::File);
            ui.add_space(4.0);
            if steamcmd_ready.is_none() {
                ui.label(RichText::new("Looking for SteamCMD").color(MUTED));
            } else if steamcmd_ready == Some(true) {
                pill(ui, "SteamCMD is ready", GOOD);
            } else if wizard.steam_busy.load(Ordering::Relaxed) {
                super::theme::busy_line(ui, "Downloading SteamCMD...");
            } else {
                ui.label("SteamCMD downloads the server from Steam. It takes a few seconds to set up.");
                if ui.button("Set up SteamCMD for me").clicked() {
                    wizard.steam_busy.store(true, Ordering::Relaxed);
                    let flag = wizard.steam_busy.clone();
                    self.engine.setup_steamcmd(move |_| flag.store(false, Ordering::Relaxed));
                }
            }
        }
    }

    fn step_review(&mut self, ui: &mut Ui, wizard: &mut Wizard) {
        // An import's own files decide these.
        let (map, players) = wizard
            .found
            .as_ref()
            .filter(|_| wizard.import)
            .map_or((wizard.map.as_str(), wizard.players), |(s, _, _)| (s.map.as_str(), s.max_players));
        ui.label(RichText::new(format!("{} on {}", wizard.name, map_name(map))).strong());
        ui.horizontal_wrapped(|ui| {
            ui.label(format!("Up to {players} players"));
            if !wizard.import {
                if wizard.join_password.is_empty() {
                    pill(ui, "No join password", MUTED);
                } else {
                    pill(ui, "Join password required", GOOD);
                }
            }
        });
        ui.label(RichText::new(wizard.folder.as_str()).color(MUTED));
        ui.add_space(4.0);
        if wizard.import {
            if let Some((s, _, notes)) = &wizard.found {
                ui.label(crate::import::summary(s, true));
                if !s.backup_dir.is_empty() {
                    ui.label("The account running the Hub needs write access. If the drive is unavailable, backups will fail instead of switching to local saves.");
                    tick(ui, &mut wizard.trust_backups, "I trust this backup location");
                }
                for note in notes {
                    ui.colored_label(WARN, note);
                }
            }
            ui.label("Adding this folder leaves its files in place. Only selected mods will load.");
        } else {
            ui.label("Ports and a secure admin password are set up for you. You can change them later.");
        }
    }

    /// Validates the step and moves on, or leaves an error on screen.
    fn next_step(&mut self, wizard: &mut Wizard) -> bool {
        if wizard.reviewing.is_some() {
            return false;
        }
        wizard.error.clear();
        match wizard.step {
            1 if wizard.name.trim().is_empty() => wizard.error = "Give your server a name".into(),
            1 if self.wizard_name_taken(&wizard.name) => {
                wizard.error = "Another server already has that name. Pick a different one.".into()
            }
            2 if wizard.folder.trim().is_empty() => wizard.error = "Pick a folder".into(),
            // A relative one would mean another folder once the app starts from somewhere else.
            2 if !Path::new(wizard.folder.trim()).is_absolute() => wizard.error = "Choose a full folder path, starting with a drive".into(),
            2 if wizard.import => {
                let (game, rcon) = self.engine.config().free_ports();
                let server = self.wizard_server(wizard, game, rcon);
                let engine = self.engine.clone();
                let (send, receive) = std::sync::mpsc::channel();
                wizard.found = None;
                match std::thread::Builder::new().name("review-install".into()).spawn(move || {
                    let _ = send.send(engine.review_install(server));
                }) {
                    Ok(_) => wizard.reviewing = Some(receive),
                    Err(error) => wizard.error = format!("Could not check this server. {error}"),
                }
                return false;
            }
            2 => {
                if let Some(problem) = self.new_install_problem(&wizard.folder) {
                    wizard.error = problem.into();
                } else {
                    wizard.folder = wizard.folder.trim().to_string();
                }
            }
            3 if wizard.import && !wizard.trust_backups && wizard.found.as_ref().is_some_and(|(s, _, _)| !s.backup_dir.is_empty()) => {
                wizard.error = "Check the backup location and confirm that you trust it.".into();
            }
            3 => return true,
            _ => {}
        }
        if wizard.error.is_empty() {
            wizard.step += 1;
        }
        false
    }

    pub(super) fn show_wizard(&mut self, ctx: &egui::Context) {
        let Some(mut wizard) = self.wizard.take() else { return };
        if let Some(review) = &wizard.reviewing {
            match review.try_recv() {
                Ok(result) => wizard.reviewed(result),
                Err(std::sync::mpsc::TryRecvError::Disconnected) => wizard.reviewed(Err("The check stopped. Try again.".into())),
                Err(std::sync::mpsc::TryRecvError::Empty) => {
                    let shown = modal(ctx, "wizard-review", |ui| {
                        ui.set_width((ctx.content_rect().width() - 80.0).clamp(180.0, 360.0));
                        let close = closable_title(ui, "Reading server settings…");
                        busy(ui);
                        ui.button("Cancel").clicked() || close
                    });
                    if shown.inner || shown.should_close() {
                        wizard.reviewing = None;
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
                Err(std::sync::mpsc::TryRecvError::Disconnected) => wizard.imported = None,
            }
        }
        let mut close = false;
        let mut finish = false;
        let key = ("wizard", wizard.serial);
        modal(ctx, "wizard", |ui| {
            ui.push_id(key, |ui| {
                ui.set_width((ctx.content_rect().width() - 100.0).clamp(180.0, 560.0));
                let titles = ["Add a server", "About your server", "Server folder", "Review your server"];
                close = closable_title(ui, titles[wizard.step]);
                if wizard.step > 0 {
                    ui.horizontal_wrapped(|ui| {
                        ui.label(RichText::new(format!("Step {} of 3", wizard.step)).color(MUTED));
                        pill(ui, if wizard.import { "Existing server" } else { "New installation" }, ACCENT);
                    });
                }
                ui.add_space(6.0);
                // Long import errors can contain paths and several lines of details.
                // Reserve their space so the navigation buttons always stay on screen.
                let error_room = if wizard.error.is_empty() { 0.0 } else { 80.0 };
                let room = (ctx.content_rect().height() - 240.0 - error_room).max(96.0);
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
                        if primary(ui, label).clicked() {
                            finish = self.next_step(&mut wizard);
                        }
                        if ui.button("Back").clicked() {
                            wizard.step -= 1;
                            wizard.error.clear();
                        }
                        close |= ui.button("Not now").clicked();
                    });
                }
            })
        });
        if wizard.from_arkasm {
            self.view = super::View::AppSettings;
            self.tab = super::app_settings::IMPORT_TAB;
            close = true;
        }
        // Escape goes back a step, so one key press can't throw away what's been filled in. A drop-down or a text
        // box takes it first, and so does a pop-up over the wizard, as the close question can be.
        if wizard.reviewing.is_none() && self.escape(ctx) && !self.typing && !self.dialog_up {
            if wizard.step > 0 {
                wizard.step -= 1;
                wizard.error.clear();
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
        let mut wizard = Wizard {
            import: true,
            folder: "Existing server".into(),
            trust_backups: true,
            ..Default::default()
        };
        wizard.start(true);
        assert_eq!(wizard.folder, "Existing server");
        wizard.start(false);
        assert!(wizard.folder.is_empty());
        assert!(!wizard.trust_backups);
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
            (true, 2, "New", &missing, "No ARK server was found"),
            (true, 2, "New", &here, ""),
        ] {
            let (said, at, _) = went(&mut app, import, step, name, folder);
            assert!(
                said.starts_with(error) && said.is_empty() == error.is_empty(),
                "import {import}, step {step}, {name:?}, {folder:?}: {said:?}"
            );
            assert_eq!(at, if error.is_empty() { step + 1 } else { step });
        }
        app.engine.config().steamcmd_path.clear();
        assert_eq!(went(&mut app, false, 2, "New", &fresh).0, "Set up SteamCMD first");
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
        assert!(!app.finish_wizard(&mut wizard));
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
        assert!(!app.next_step(&mut wizard));
        assert_eq!(wizard.step, 3);
        app.engine.config().servers[0].name = "NEW".into();
        assert!(!app.finish_wizard(&mut wizard));
        assert!(wizard.step == 1 && wizard.error.contains("name"));
        wizard.name = "New island".into();
        assert!(!app.next_step(&mut wizard));
        assert!(!app.next_step(&mut wizard));
        assert_eq!(wizard.step, 3);
        app.engine.config().servers[0].folder.clone_from(&wizard.folder);
        assert!(!app.finish_wizard(&mut wizard));
        assert!(wizard.step == 2 && wizard.error.contains("folder"));
        app.engine.config().servers[0].folder.clear();
        assert!(!app.next_step(&mut wizard));
        assert_eq!(wizard.step, 3);
        app.engine.config().steamcmd_path.clear();
        assert!(!app.finish_wizard(&mut wizard));
        assert!(wizard.step == 2 && wizard.error.contains("SteamCMD"));
        assert_eq!(app.engine.config().servers.len(), count);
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
        assert!(!app.finish_wizard(&mut wizard), "the wizard stays open");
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

    #[test]
    fn picking_the_servers_folder_again_imports_the_next_one() {
        let (mut app, root) = installs("several", &["A", "B"]);
        let shared = root.0.to_string_lossy().into_owned();
        let mut added = Vec::new();
        for _ in 0..2 {
            let (error, step, folder) = went(&mut app, true, 2, "New", &shared);
            assert_eq!((error.as_str(), step), ("", 3), "{added:?} were added before");
            app.engine.add_server(Server {
                folder: folder.clone(),
                ..Server::default()
            });
            added.push(folder);
        }
        added.sort();
        assert_eq!(
            added,
            [
                root.0.join("A").to_string_lossy().into_owned(),
                root.0.join("B").to_string_lossy().into_owned()
            ]
        );
        assert_eq!(went(&mut app, true, 2, "New", &shared).0, "Another server already uses that folder");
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
        assert!(said.contains("New on Ragnarok") && said.contains("70 players"), "{said}");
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
