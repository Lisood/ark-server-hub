//! Right click menus, and the app-wide tools they share with the Home page.
use super::app_settings::{BOT_TAB, REMOTE_TAB, WEB_TAB};
use super::client::Act;
use super::dialogs::Dialog;
use super::theme::*;
use super::{tab_menu, App, Page, TabChange, View, NAV};
use crate::config::{data_dir, unused_copy, Server};
use crate::engine::{lock, State};
use crate::process;
use eframe::egui::Ui;
use std::path::{Path, PathBuf};

const STOP_FIRST: &str = "Stop the server first";
/// How long a look at the disk is trusted while a server's menu stays open.
const DISK_REFRESH: std::time::Duration = std::time::Duration::from_secs(3);

/// Actions that operate on an existing installation need a destination as well as a stopped server.
pub(super) fn maintenance_wait(server: &Server, stopped: bool) -> Option<&'static str> {
    if !stopped {
        Some(STOP_FIRST)
    } else {
        server
            .folder
            .trim()
            .is_empty()
            .then_some("Choose an install folder on Overview first")
    }
}

/// What the disk holds for a server's menu, read off the interface thread as the drive can be slow.
#[derive(Clone, Copy, PartialEq)]
struct Disk {
    installed: bool,
    folders: [bool; 6],
}

#[derive(Default)]
struct DiskLook {
    paths: (String, String, String),
    at: Option<std::time::Instant>,
    busy: bool,
    disk: Option<Disk>,
}

fn menu_folders(server: &Server) -> [(&'static str, PathBuf); 6] {
    [
        ("Install folder", PathBuf::from(&server.folder)),
        ("Settings folder", server.ini_dir()),
        ("Saves folder", server.saves_dir()),
        ("Backups folder", server.backups_dir()),
        ("Mods folder", server.mods_dir()),
        ("Logs folder", server.logs_dir()),
    ]
}

/// Why a copy to the other servers is greyed out.
pub(super) const NO_OTHERS: &str = "There are no other servers to copy to";

/// The newest crash report in a folder.
fn newest_crash(dir: &Path) -> Option<PathBuf> {
    std::fs::read_dir(dir)
        .ok()?
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|e| e == "crashstack"))
        .max_by_key(|p| std::fs::metadata(p).and_then(|m| m.modified()).ok())
}

impl App {
    fn open_file(&self, path: Option<PathBuf>, missing: &str) {
        let Some(file) = path else {
            self.engine.toast_only_with(crate::notices::Tone::Info, missing);
            return;
        };
        let (engine, missing) = (self.engine.clone(), missing.to_owned());
        off_window(move || {
            if file.is_file() {
                crate::desktop::open_path(&file);
            } else {
                engine.toast_only_with(crate::notices::Tone::Info, missing);
                super::redraw::wake();
            }
        });
    }

    /// Opens a folder in the file manager, creating nothing.
    pub(super) fn open_folder(&self, path: &str) {
        let dir = PathBuf::from(path);
        let engine = self.engine.clone();
        off_window(move || {
            if dir.is_dir() {
                crate::desktop::open_path(&dir);
            } else {
                engine.toast_only_with(crate::notices::Tone::Info, "This folder doesn't exist yet");
                super::redraw::wake();
            }
        });
    }

    /// Asks first, because this overwrites part of every other server's setup.
    pub(super) fn copy_to_all(&mut self, index: usize, what: &'static str, copy: fn(&Server, &mut Server)) {
        // None ticked yet, as a copy replaces what the chosen ones have.
        let targets: Vec<_> = self.other_servers(index).into_iter().map(|(i, name)| (i, name, false)).collect();
        if targets.is_empty() {
            self.engine.toast(NO_OTHERS);
            return;
        }
        self.dialog = Some(Dialog::CopyToAll {
            index,
            what,
            copy,
            targets,
            link: true,
        });
    }

    pub(super) fn other_servers(&self, index: usize) -> Vec<(usize, String)> {
        let config = self.engine.config();
        config
            .servers
            .iter()
            .enumerate()
            .filter(|(i, _)| *i != index)
            .map(|(i, s)| (i, s.name.clone()))
            .collect()
    }

    pub(super) fn copy_list(&mut self, index: usize, what: &'static str, path: fn(&Server) -> PathBuf) {
        let targets: Vec<_> = self.other_servers(index).into_iter().map(|(i, name)| (i, name, false)).collect();
        if targets.is_empty() {
            self.engine.toast(NO_OTHERS);
            return;
        }
        self.dialog = Some(Dialog::CopyList {
            index,
            what,
            path,
            targets,
        });
    }

    /// Copies a list file to the chosen servers that have a folder: added to theirs, or with `replace` in its place.
    pub(super) fn run_copy_list(&mut self, index: usize, what: &str, path: fn(&Server) -> PathBuf, chosen: &[usize], replace: bool) {
        let Some(source) = self.engine.server(index) else { return };
        let others: Vec<Server> = self
            .engine
            .config()
            .servers
            .iter()
            .enumerate()
            .filter(|(i, _)| *i != index && chosen.contains(i))
            .map(|(_, s)| s.clone())
            .collect();
        self.engine.copy_player_lists(source, others, path, what.to_string(), replace);
    }

    /// Starts a server, and shows its console when the user asked for that.
    pub(super) fn start_server(&mut self, index: usize) {
        if self.client_act(Some(index), Act::Start) {
            return;
        }
        self.engine.start_in_background(index);
        let show = self.engine.config().show_console_on_start;
        if show {
            self.open_server_at(index, Some((Page::Console, 0)));
        }
    }

    pub(super) fn run_copy_to(&mut self, index: usize, what: &str, copy: fn(&Server, &mut Server), chosen: &[usize]) {
        let Some(source) = self.engine.server(index) else { return };
        let mut config = self.engine.config();
        config
            .servers
            .iter_mut()
            .enumerate()
            .filter(|(i, _)| *i != index && chosen.contains(i))
            .for_each(|(_, target)| copy(&source, target));
        let targets = config
            .servers
            .iter()
            .enumerate()
            .filter(|(i, _)| *i != index && chosen.contains(i))
            .map(|(_, target)| target);
        let note = match what {
            super::schedule::WIPE_SCHEDULE => super::schedule::copied_wipe_note(&source, targets),
            super::alerts::ALERTS_COPY => super::alerts::nowhere_note(&config.hooks, targets),
            _ => String::new(),
        };
        drop(config);
        self.profile_touched();
        // Red when it leaves alerts that go nowhere, as a crash there would never be posted.
        let tone = if what == super::alerts::ALERTS_COPY && !note.is_empty() {
            crate::notices::Tone::Bad
        } else {
            crate::notices::Tone::Good
        };
        self.engine
            .toast_only_with(tone, format!("{what} copied to {}{note}", plural(chosen.len(), "server")));
    }

    /// `installed` is None until the disk has first said, and the items that hang on it are grey until then.
    fn power_items(&mut self, ui: &mut Ui, index: usize, installed: Option<bool>, state: State, counting: bool) {
        use super::overview::LOOKING;
        let known = installed.is_some();
        match state {
            State::Stopped if self.engine.waiting_for(index).is_some() => {
                if menu_item(ui, "Cancel queued work") {
                    self.cancel_server_queue(index);
                }
            }
            State::Stopped if installed == Some(false) => {
                let ready = self
                    .engine
                    .config()
                    .servers
                    .get(index)
                    .is_some_and(|server| !server.folder.trim().is_empty());
                if menu_item_if(ui, ready, "Install server", "Choose an install folder on Overview first") {
                    self.engine.update(index, false);
                }
            }
            State::Stopped => {
                if menu_item_if(ui, known, "Start", LOOKING) {
                    self.request_start_server(index);
                }
                if menu_item_if(ui, known, "Update", LOOKING) {
                    self.engine.update(index, false);
                }
                if menu_item_if(ui, known, "Check files", LOOKING) {
                    self.engine.update(index, true);
                }
            }
            State::Running => {
                if menu_item(ui, "Restart...") {
                    self.dialog = Some(Dialog::stop(Some(index), true));
                }
                if menu_item(ui, "Stop...") {
                    self.dialog = Some(Dialog::stop(Some(index), false));
                }
                if menu_item(ui, "Save world") {
                    self.engine.save_world(index);
                }
            }
            State::Stopping if counting => {
                if menu_item(ui, "Cancel countdown") {
                    self.engine.cancel_countdown(index);
                }
            }
            State::Updating | State::Installing => {
                if menu_item(ui, "Cancel") {
                    self.engine.cancel_job(index);
                }
            }
            State::Starting | State::Stopping | State::Busy => {}
        }
        if matches!(state, State::Running | State::Starting | State::Stopping) && menu_danger(ui, true, "Force stop", "") {
            self.dialog = Some(Dialog::Kill(index));
        }
    }

    fn open_items(&self, ui: &mut Ui, server: &Server, disk: Disk) {
        menu_more(ui, "Open folder or log", |ui| {
            for ((label, folder), exists) in menu_folders(server).into_iter().zip(disk.folders) {
                if menu_item_if(ui, exists, label, "This folder doesn't exist yet") {
                    self.open_folder(&folder.to_string_lossy());
                }
            }
            menu_line(ui);
            if menu_item(ui, "Server log") {
                self.open_file(Some(server.log_file()), "This server has no log yet");
            }
            if menu_item(ui, "Latest crash log") {
                self.open_file(newest_crash(&server.logs_dir()), "No crash logs found");
            }
        });
    }

    /// Whether there is another server to copy settings to.
    pub(super) fn has_other_servers(&self) -> bool {
        self.engine.config().servers.len() > 1
    }

    fn copy_items(&mut self, ui: &mut Ui, index: usize, server: &Server) {
        let ip = lock(&self.engine.public_ip).clone();
        let hide = self.engine.config().hide_public_ip;
        let others = self.other_servers(index);
        menu_more(ui, "Copy", |ui| {
            let mut copied = None;
            let why = if hide {
                "Your public address is hidden. Change this in App settings."
            } else {
                "Your public address isn't known yet"
            };
            if menu_item_if(ui, !hide && ip.is_some(), "Join address", why) {
                copied = ip
                    .as_ref()
                    .map(|ip| crate::net::shown_endpoint(ip, self.engine.binds_of(server).port, hide));
            }
            if menu_item(ui, "Name in the server list") {
                copied = Some(server.session_name.clone());
            }
            if menu_item_if(
                ui,
                !server.folder.trim().is_empty(),
                "Folder path",
                "Choose an install folder on Overview first",
            ) {
                copied = Some(server.folder.clone());
            }
            if let Some(text) = copied {
                ui.ctx().copy_text(text);
                self.engine.toast("Copied");
            }
            if !others.is_empty() {
                menu_line(ui);
                menu_more(ui, "Game settings to", |ui| {
                    // Scrolls when there are many servers, so the list never runs off the screen.
                    eframe::egui::ScrollArea::vertical().max_height(300.0).show(ui, |ui| {
                        for (other, name) in &others {
                            if menu_item(ui, name) {
                                self.dialog = Some(Dialog::CopySettings { from: index, to: *other });
                            }
                        }
                    });
                });
                if server.mods.is_empty() {
                    menu_item_if(ui, false, "Mods to", "This server has no mods to copy");
                } else {
                    menu_more(ui, "Mods to", |ui| {
                        eframe::egui::ScrollArea::vertical().max_height(300.0).show(ui, |ui| {
                            for (other, name) in &others {
                                if menu_item(ui, name) {
                                    if let Some(target_endpoint) = self.engine.server(*other).map(|s| s.endpoint) {
                                        self.dialog = Some(Dialog::copy_mods(*other, target_endpoint, Some(server.endpoint.clone())));
                                    }
                                }
                            }
                        });
                    });
                }
                let with_mods: Vec<(String, String)> = {
                    let config = self.engine.config();
                    config
                        .servers
                        .iter()
                        .enumerate()
                        .filter(|(i, s)| *i != index && !s.mods.is_empty() && !s.endpoint.is_empty())
                        .map(|(_, s)| (s.endpoint.clone(), s.name.clone()))
                        .collect()
                };
                if !with_mods.is_empty() {
                    menu_more(ui, "Mods from", |ui| {
                        eframe::egui::ScrollArea::vertical().max_height(300.0).show(ui, |ui| {
                            for (source_endpoint, name) in &with_mods {
                                if menu_item(ui, name) {
                                    self.dialog = Some(Dialog::copy_mods(index, server.endpoint.clone(), Some(source_endpoint.clone())));
                                }
                            }
                        });
                    });
                }
            }
        });
    }

    fn arrange_items(&mut self, ui: &mut Ui, index: usize) {
        let order = self.engine.config().tab_order();
        let position = order.iter().position(|i| *i == index).unwrap_or(0);
        let mut locked = self.engine.config().tabs_locked;
        menu_more(ui, "Arrange", |ui| {
            if menu_toggle(ui, "Lock server order", &mut locked) {
                self.engine.config().tabs_locked = locked;
                self.touched();
            }
            if locked {
                return;
            }
            menu_line(ui);
            match tab_menu(ui, index, position, order.len()) {
                Some(TabChange::Move(server, to)) => self.engine.config().move_tab(server, to),
                Some(TabChange::SortByName) => self.engine.config().sort_tabs_by_name(),
                None => return,
            }
            self.touched();
        });
    }

    /// Asks for the copy's name and folder, and whether its files come too.
    pub(super) fn ask_copy_server(&mut self, index: usize, server: &Server, with_files: bool) {
        let (names, folders): (Vec<String>, Vec<String>) = {
            let config = self.engine.config();
            config.servers.iter().map(|s| (s.name.clone(), s.folder.clone())).unzip()
        };
        // A trailing slash would put "copy" inside the server's own folder.
        let folder = crate::config::free_copy(&server.folder, &folders).unwrap_or_default();
        self.dialog = Some(Dialog::CopyServer {
            index,
            name: unused_copy(&server.name, &names),
            folder,
            with_files,
            asked: Default::default(),
        });
    }

    fn maintenance_items(&mut self, ui: &mut Ui, index: usize, server: &Server, installed: bool, stopped: bool) {
        let wait = maintenance_wait(server, stopped);
        menu_more(ui, "Maintenance", |ui| {
            if menu_item_if(ui, wait.is_none(), "Move or rename folder...", wait.unwrap_or_default()) {
                self.dialog = Some(Dialog::MoveFolder {
                    index,
                    target: server.folder.clone(),
                    asked: Default::default(),
                });
            }
            if menu_item_if(ui, stopped, "Copy server...", STOP_FIRST) {
                self.ask_copy_server(index, server, Path::new(&server.folder).is_dir());
            }
            if menu_item_if(ui, wait.is_none(), "Clear stuck downloads...", wait.unwrap_or_default()) {
                self.dialog = Some(Dialog::ClearDownloads(index));
            }
            if installed && menu_item_if(ui, stopped, "Roll back version...", STOP_FIRST) {
                self.dialog = Some(Dialog::Rollback {
                    index,
                    manifest: String::new(),
                    stop_auto: server.auto_update,
                });
            }
            menu_line(ui);
            if menu_item(ui, "Log event monitor...") {
                self.dialog = Some(Dialog::Monitor { index, players: false });
            }
            if menu_item(ui, "Connected players monitor...") {
                self.dialog = Some(Dialog::Monitor { index, players: true });
            }
        });
    }

    /// The server for the open menu, which is drawn on every frame. It is kept until an edit is made here, or for
    /// half a second, as the engine's own threads can change a server too.
    fn menu_copy(&self, ui: &Ui, index: usize) -> Option<std::sync::Arc<Server>> {
        type Kept = (usize, Option<std::time::Instant>, std::time::Instant, std::sync::Arc<Server>);
        let id = eframe::egui::Id::unique("server-menu-copy");
        let due = self.engine.config_edit_due();
        let kept = ui
            .data(|d| d.get_temp::<Kept>(id))
            .filter(|(i, dirty, at, _)| *i == index && *dirty == due && at.elapsed() < std::time::Duration::from_millis(500));
        if let Some((.., server)) = kept {
            return Some(server);
        }
        let server = std::sync::Arc::new(self.engine.server(index)?);
        ui.data_mut(|d| d.insert_temp::<Kept>(id, (index, due, std::time::Instant::now(), server.clone())));
        Some(server)
    }

    /// The last look at the disk for this server's menu, started again on another thread when it is old.
    /// None until the first one lands.
    fn menu_disk(ui: &Ui, server: &std::sync::Arc<Server>) -> Option<Disk> {
        use std::sync::{Arc, Mutex};
        if server.folder.trim().is_empty() {
            return Some(Disk {
                installed: false,
                folders: [false; 6],
            });
        }
        let id = eframe::egui::Id::unique(("server-menu-disk", &server.endpoint));
        let paths = (server.folder.clone(), server.backup_dir.clone(), server.cluster_dir.clone());
        let slot: Arc<Mutex<DiskLook>> = ui.data_mut(|d| d.get_temp_mut_or_insert_with(id, Arc::<Mutex<DiskLook>>::default).clone());
        let mut look = lock(&slot);
        if look.paths != paths {
            *look = DiskLook {
                paths: paths.clone(),
                ..DiskLook::default()
            };
        }
        if !look.busy && look.at.is_none_or(|at| at.elapsed() > DISK_REFRESH) {
            look.busy = true;
            /// Ends the look however it went, so one that panicked is taken again later.
            struct Looking(Arc<Mutex<DiskLook>>, (String, String, String));
            impl Drop for Looking {
                fn drop(&mut self) {
                    let mut look = lock(&self.0);
                    // A look for paths since changed leaves `busy` to the newer one.
                    if look.paths == self.1 {
                        (look.at, look.busy) = (Some(std::time::Instant::now()), false);
                    }
                }
            }
            let (looking, server, ctx) = (Looking(slot.clone(), paths.clone()), server.clone(), ui.ctx().clone());
            off_window(move || {
                let mut folders = [false; 6];
                for (seen, (_, folder)) in folders.iter_mut().zip(menu_folders(&server)) {
                    *seen = folder.is_dir();
                }
                let disk = Disk {
                    installed: server.installed(),
                    folders,
                };
                let changed = {
                    let mut look = lock(&looking.0);
                    look.paths == paths && look.disk.replace(disk) != Some(disk)
                };
                drop(looking);
                if changed {
                    ctx.request_repaint();
                }
            });
        }
        look.disk
    }

    /// Everything you can do to one server, for right clicking it anywhere.
    pub(super) fn server_menu(&mut self, ui: &mut Ui, index: usize) {
        if self.on_client() {
            self.client_server_menu(ui, index);
            return;
        }
        let Some(server) = self.menu_copy(ui, index) else { return };
        let look = Self::menu_disk(ui, &server);
        // A click on one of the rest checks again before acting.
        let disk = look.unwrap_or(Disk {
            installed: true,
            folders: [true; 6],
        });
        let installed = disk.installed;
        let (state, counting, status) = {
            let live = self.engine.live();
            let Some(entry) = live.get(index) else { return };
            let jobs = self.engine.waiting_snapshot(&live);
            let status = super::home::server_status(
                entry.state,
                jobs[index].as_ref(),
                entry.not_responding,
                server.folder.trim().is_empty(),
            );
            (entry.state, entry.countdown.is_some(), status)
        };
        let stopped = state == State::Stopped;
        menu_header(ui, &server.name, &status.0, status.1);
        menu_line(ui);
        self.power_items(ui, index, look.map(|disk| disk.installed), state, counting);
        let wait = super::backups::backup_wait(Some(state));
        if installed && menu_item_if(ui, wait.is_none(), "Back up now", wait.unwrap_or_default()) {
            self.engine.backup_now(index, true);
        }
        menu_line(ui);
        if menu_item(ui, "Open server") {
            self.open_server(index);
        }
        menu_more(ui, "Go to", |ui| {
            for (page, label, mark) in NAV.iter().flat_map(|(_, pages)| pages.iter()) {
                if menu_destination(ui, label, mark) {
                    self.open_server_at(index, Some((*page, 0)));
                }
            }
        });
        self.open_items(ui, &server, disk);
        self.copy_items(ui, index, &server);
        self.arrange_items(ui, index);
        menu_line(ui);
        let (mut keep, mut update) = (server.auto_start, server.auto_update);
        if menu_toggle(ui, "Keep running", &mut keep) {
            self.edit(index, |s| {
                s.auto_start = keep;
                true
            });
            if keep {
                self.engine.end_auto_start_pause(index);
            }
        }
        if menu_toggle(ui, "Auto update", &mut update) {
            self.edit(index, |s| {
                s.auto_update = update;
                true
            });
            if !update {
                self.engine.auto_update_switched_off(index);
            }
        }
        menu_line(ui);
        self.maintenance_items(ui, index, &server, installed, stopped);
        let wait = maintenance_wait(&server, stopped);
        if menu_danger(ui, wait.is_none(), "Wipe world...", wait.unwrap_or_default()) {
            self.dialog = Some(Dialog::Wipe(index));
        }
        if menu_danger(ui, stopped, "Remove from app...", STOP_FIRST) {
            self.dialog = Some(Dialog::remove(index, &server));
        }
    }

    fn debug_text(&self) -> String {
        // Copied out first: installed() reads the disk, which mustn't happen under the locks.
        let rows: Vec<(Server, &str, usize)> = {
            let config = self.engine.config();
            let live = self.engine.live();
            config
                .servers
                .iter()
                .zip(live.iter())
                .map(|(server, entry)| (server.clone(), entry.state.label(), entry.players.len()))
                .collect()
        };
        let mut text = format!(
            "Ark Server Hub {}\nAdministrator: {}\nApp folder: {}\n",
            env!("CARGO_PKG_VERSION"),
            process::is_elevated(),
            data_dir().display()
        );
        for (server, state, players) in rows {
            text += &format!("{}: {state}, {players} players, installed: {}\n", server.name, server.installed());
        }
        text
    }

    /// App-wide helpers from the Home page's More menu.
    pub(super) fn tools_menu(&mut self, ui: &mut Ui) {
        // This PC's own tools; a host's screens leave them out.
        if self.on_client() {
            return;
        }
        menu_more(ui, "Tools", |ui| {
            if menu_item(ui, "Check the shared download") {
                self.engine.validate_cache();
            }
            if menu_item(ui, "Stop options...") {
                self.dialog = Some(Dialog::stop_options());
            }
            if menu_item(ui, "Refresh public address") {
                *lock(&self.engine.next_ip_check) = None;
                self.engine.toast("Checking your public address");
            }
            if menu_item(ui, "Check for app updates") {
                self.show_app_updates(ui.ctx());
                if matches!(self.app_install.progress().stage, crate::selfupdate::Stage::Idle) {
                    self.engine.check_app_update_now();
                }
            }
            menu_line(ui);
            if menu_item(ui, "Log viewer") {
                self.view = View::AppSettings;
                self.tab = super::log_viewer::LOG_TAB;
            }
            if menu_item(ui, "Open app logs") {
                self.open_folder(&data_dir().join("Logs").to_string_lossy());
            }
            if menu_item(ui, "Open SteamCMD log") {
                let steamcmd = PathBuf::from(&self.engine.config().steamcmd_path);
                let log = steamcmd.parent().map(|folder| folder.join("logs").join("content_log.txt"));
                self.open_file(log, "No SteamCMD log found");
            }
            if menu_item(ui, "Copy debug info") {
                ui.ctx().copy_text(self.debug_text());
                self.engine.toast("Copied");
            }
            menu_line(ui);
            for (label, tab) in [
                ("Remote console", REMOTE_TAB),
                ("Discord bot", BOT_TAB),
                ("Web page and API", WEB_TAB),
                ("CLI and MCP", super::cli_tools::CLI_TAB),
                ("App settings", 0),
            ] {
                if menu_item(ui, label) {
                    self.view = View::AppSettings;
                    self.tab = tab;
                }
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn copying_alerts_does_not_reset_restart_or_message_timers() {
        let ctx = eframe::egui::Context::default();
        let mut app = super::super::tests::test_app(&ctx);
        let due = chrono::Local::now() + chrono::TimeDelta::minutes(1);
        for entry in app.engine.live().iter_mut().take(2) {
            entry.next_messages = vec![Some(due)];
            entry.next_restart = Some(due);
        }
        app.run_copy_to(0, "Alerts", |_, target| target.alert_ten_seconds = true, &[1]);
        assert!(app.engine.config().servers[1].alert_ten_seconds);
        for entry in app.engine.live().iter().take(2) {
            assert_eq!(entry.next_messages, [Some(due)]);
            assert_eq!(entry.next_restart, Some(due));
        }
    }

    #[test]
    fn server_copy_menu_offers_mods_to_and_mods_from() {
        let ctx = eframe::egui::Context::default();
        let mut app = super::super::tests::test_app(&ctx);
        app.screenshot = None;
        let (from, to) = {
            let mut config = app.engine.config();
            config.servers[0].mods = vec![42];
            (config.servers[0].endpoint.clone(), config.servers[1].endpoint.clone())
        };
        let s0 = app.engine.server(0).unwrap();
        let s1 = app.engine.server(1).unwrap();

        // Source server has Copy -> Mods to (enabled) and Game settings to.
        let drawn = super::super::tests::draw_headless(&ctx, super::super::tests::TALL, Vec::new(), &mut |ui| {
            app.copy_items(ui, 0, &s0);
        });
        assert!(drawn.named("Copy").is_some());

        // Open Copy -> Mods to -> Ragnarok Cluster from server 0.
        super::super::tests::click_named(&ctx, super::super::tests::TALL, "Copy", &mut |ui| {
            app.copy_items(ui, 0, &s0);
        });
        super::super::tests::click_named(&ctx, super::super::tests::TALL, "Mods to", &mut |ui| {
            app.copy_items(ui, 0, &s0);
        });
        super::super::tests::click_named(&ctx, super::super::tests::TALL, "Ragnarok Cluster", &mut |ui| {
            app.copy_items(ui, 0, &s0);
        });
        assert!(matches!(
            &app.dialog,
            Some(Dialog::CopyMods { index: 1, endpoint, from: Some(src), .. })
                if endpoint == &to && src == &from
        ));

        // Open Copy -> Mods from -> The Island PvE from empty server 1.
        app.dialog = None;
        super::super::tests::click_named(&ctx, super::super::tests::TALL, "Copy", &mut |ui| {
            app.copy_items(ui, 1, &s1);
        });
        super::super::tests::click_named(&ctx, super::super::tests::TALL, "Mods from", &mut |ui| {
            app.copy_items(ui, 1, &s1);
        });
        super::super::tests::click_named(&ctx, super::super::tests::TALL, "The Island PvE", &mut |ui| {
            app.copy_items(ui, 1, &s1);
        });
        assert!(matches!(
            &app.dialog,
            Some(Dialog::CopyMods { index: 1, endpoint, from: Some(src), .. })
                if endpoint == &to && src == &from
        ));
    }

    #[test]
    fn the_newest_crash_log_is_found() {
        let dir = crate::paths::own_dir("crash");
        assert_eq!(newest_crash(&dir.0), None);
        std::fs::write(dir.0.join("ShooterGame.log"), "").unwrap();
        std::fs::write(dir.0.join("one.crashstack"), "").unwrap();
        assert_eq!(newest_crash(&dir.0), Some(dir.0.join("one.crashstack")));
    }
}
