//! Settings for the whole app, the Discord bot, the web page and remote consoles.
use super::cli_tools::CLI_TAB;
use super::dialogs::{finished_pick, start_pick};
use super::theme::*;
use super::App;
use crate::bot::COMMANDS;
use crate::config::{usable_access, Config, NamedHook, RconProfile, CONTROL, EDITOR_MODES, TOOL_ACCESS, WATCH_ONLY};
use crate::engine::{lock, ManagerImport};
use crate::rcon::Rcon;
use crate::remote_host::APP_SETTINGS;
use eframe::egui::{self, RichText, Ui};
use std::net::ToSocketAddrs;
use std::sync::mpsc::{self, Receiver};

const UPDATES_OPEN: &str = "app-updates-open";

enum UpdateAction {
    None,
    Check,
    Choose,
    Review,
    Open(String),
}

#[derive(Default)]
pub struct RemoteState {
    selected: usize,
    choose_destination: bool,
    command: String,
    output: Vec<String>,
    reply: Option<Receiver<String>>,
    new_command: String,
}

/// Each host has its own App on the same UI thread. Keep even partially typed
/// credentials and rejected ports with the app that owns the settings.
#[derive(Default)]
pub(super) struct WebDrafts {
    password: Option<String>,
    web: PortDraft,
    live: PortDraft,
}

#[derive(Default)]
struct PortDraft {
    typed: Option<u16>,
    refused: Option<u16>,
}

impl WebDrafts {
    pub(super) fn pending(&self) -> bool {
        self.password.is_some() || self.web.typed.is_some() || self.live.typed.is_some()
    }
}

/// Remote console lines kept on screen; every one is laid out each frame.
const REMOTE_LINES: usize = 200;

impl RemoteState {
    fn poll_reply(&mut self) {
        let Some(reply) = &self.reply else { return };
        let line = match reply.try_recv() {
            Ok(line) => line,
            Err(mpsc::TryRecvError::Empty) => return,
            Err(mpsc::TryRecvError::Disconnected) => "No reply received. Check the server before retrying the command.".into(),
        };
        self.reply = None;
        self.add(line);
    }

    fn add(&mut self, line: String) {
        if self.output.len() >= REMOTE_LINES {
            self.output.remove(0);
        }
        self.output.push(line);
    }
}

type ImportReview = (std::time::Instant, ManagerImport);

/// How many people the picker lists at once. Searching finds the rest.
const MEMBER_ROWS: usize = 50;

/// Shows who a box of IDs means, for IDs Discord has told us about.
fn with_names(response: egui::Response, ids: &[String], known: &[(String, String)]) -> egui::Response {
    if !response.hovered() || ids.is_empty() || known.is_empty() {
        return response;
    }
    let names = ids.iter().map(|id| {
        known
            .iter()
            .find(|(known_id, _)| known_id == id)
            .map_or(id.as_str(), |(_, name)| name.as_str())
    });
    let names = names.collect::<Vec<_>>().join(", ");
    response.on_hover_text(names)
}

fn member_picker(ui: &mut Ui, command: &str, search: &mut String, members: &[(String, String)], taken: &[String]) -> Option<String> {
    let mut picked = None;
    // The default closes on any click, which would shut this as soon as the search box is clicked.
    let picker = egui::ComboBox::from_id_salt(format!("{command}-member"))
        .width(130.0)
        .selected_text("Add a person");
    picker
        .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside)
        .show_ui(ui, |ui| {
            ui.add(egui::TextEdit::singleline(search).hint_text("Search"));
            let term = search.to_lowercase();
            let found = members
                .iter()
                .filter(|(id, name)| !taken.contains(id) && name.to_lowercase().contains(&term));
            let mut shown = 0;
            for (id, name) in found.take(MEMBER_ROWS) {
                shown += 1;
                if ui.selectable_label(false, name).clicked() {
                    picked = Some(id.clone());
                    ui.close();
                }
            }
            if shown == 0 {
                let why = if members.is_empty() {
                    "Connect the bot to load the people on your Discord server"
                } else {
                    "Nobody matches that name"
                };
                ui.label(RichText::new(why).color(MUTED));
            }
        });
    picked
}

/// A chat message gets no useful reply of its own, so the chat log comes back with it.
fn remote_reply(send: impl Fn(&str) -> String, command: &str) -> String {
    let reply = send(command);
    if !reply.starts_with("Failed:")
        && command
            .trim_start()
            .get(.."ServerChat".len())
            .is_some_and(|name| name.eq_ignore_ascii_case("ServerChat"))
    {
        return format!("{reply}\n{}", send("GetChat"));
    }
    reply
}

fn send_remote(profile: &RconProfile, command: &str) -> String {
    let address = (profile.host.trim(), profile.port)
        .to_socket_addrs()
        .ok()
        .and_then(|mut a| a.next());
    let Some(address) = address else {
        return "Failed: that address couldn't be found.".into();
    };
    let reply = Rcon::connect(address, &profile.password).and_then(|mut client| client.command(command));
    reply.unwrap_or_else(|e| format!("Failed: {e}"))
}

/// An empty name uses the server's own link, which no rename touches. Delivery matches names ignoring
/// case (an imported `ops` is the link `Ops`), and where two links share a name it uses the first.
pub(super) fn rules_follow(config: &Config, position: usize, name: &str) -> bool {
    !name.trim().is_empty()
        && !config
            .hooks
            .iter()
            .take(position)
            .any(|hook| crate::webhooks::same_hook_name(&hook.name, name))
}

/// Alerts choose a link by name, so a new name has to reach every alert using the old one.
/// `position` is the link being renamed, already holding `after`.
pub(super) fn rename_hook(config: &mut Config, position: usize, before: &str, after: &str) {
    if !rules_follow(config, position, before) {
        return;
    }
    let rules = config.servers.iter_mut().flat_map(|server| server.alerts.iter_mut());
    rules
        .filter(|rule| crate::webhooks::same_hook_name(&rule.hook, before))
        .for_each(|rule| after.clone_into(&mut rule.hook));
}

/// An alert with no link would fall back to the server's own webhook, a different audience, so it is switched off.
/// `position` is the link that lost `name` (renamed to nothing, or removed).
pub(super) fn switch_off_hook_alerts(config: &mut Config, position: usize, name: &str) {
    if !rules_follow(config, position, name) {
        return;
    }
    let rules = config.servers.iter_mut().flat_map(|server| server.alerts.iter_mut());
    rules
        .filter(|rule| crate::webhooks::same_hook_name(&rule.hook, name))
        .for_each(|rule| {
            rule.hook.clear();
            rule.enabled = false;
        });
}

/// Points every alert with nowhere to go at a saved link. Servers with a link of their own keep it.
fn fill_unset_alerts(config: &mut Config, name: &str) -> usize {
    let servers = config.servers.iter_mut().filter(|server| server.webhook_url.trim().is_empty());
    let rules = servers
        .flat_map(|server| server.alerts.iter_mut())
        .filter(|rule| rule.hook.is_empty());
    rules.map(|rule| name.clone_into(&mut rule.hook)).count()
}

fn repeated_hook_name(names: &mut std::collections::HashSet<String>, name: &str) -> bool {
    !name.trim().is_empty() && !names.insert(name.trim().to_lowercase())
}

/// Whether another program already listens on the web page's port. While the page is on, the app itself
/// holds the port, so nothing is asked then. The port isn't tried on every frame: the answer is kept
/// until the port changes or the page is switched off and on again.
fn web_port_taken(ui: &Ui, port: u16, lan: bool, page_on: bool) -> bool {
    let id = egui::Id::unique("web-port-taken");
    if page_on {
        ui.data_mut(|d| d.remove::<(u16, bool, bool)>(id));
        return false;
    }
    match ui.data(|d| d.get_temp::<(u16, bool, bool)>(id)) {
        Some((checked, was_lan, taken)) if checked == port && was_lan == lan => taken,
        _ => {
            let taken = crate::net::port_in_use(port, lan);
            ui.data_mut(|d| d.insert_temp(id, (port, lan, taken)));
            taken
        }
    }
}

/// The warning for one of this app's pages when a server's console would land on its port, naming the
/// server. Both are TCP on this PC, so they can't both work (`checks::app_listener`).
fn console_on_page(config: &Config, page: crate::checks::Page) -> Option<String> {
    let server = crate::checks::console_on_page(config, page)?;
    let (port, _) = page.listens(config);
    Some(format!(
        "{} uses port {port} as its console port, so the {} and that server's console can't both work. Choose another port.",
        server.name,
        page.name()
    ))
}

fn style_picker(ui: &mut Ui, id: &str, style: &mut u8) -> bool {
    let current = TAB_STYLES.get(*style as usize).copied().unwrap_or(TAB_STYLES[0]);
    let mut changed = false;
    egui::ComboBox::from_id_salt(id)
        .width(280.0)
        .selected_text(current)
        .show_ui(ui, |ui| {
            for (position, name) in TAB_STYLES.iter().enumerate() {
                changed |= ui.selectable_value(style, position as u8, *name).changed();
            }
        });
    changed
}

/// Watch only or Control for a web page key. Hidden isn't offered: a key that may do nothing is revoked instead.
fn key_level_picker(ui: &mut Ui, salt: impl egui::AsIdSalt, level: &mut u8, spoken_as: &str) -> bool {
    let usable = usable_access(*level);
    let current = if usable { TOOL_ACCESS[*level as usize] } else { "No access" };
    let mut changed = false;
    let picker = egui::ComboBox::from_id_salt(salt)
        .width(110.0)
        .selected_text(current)
        .show_ui(ui, |ui| {
            for position in [WATCH_ONLY, CONTROL] {
                changed |= ui.selectable_value(level, position, TOOL_ACCESS[position as usize]).changed();
            }
        });
    let response = if usable {
        picker.response
    } else {
        picker
            .response
            .on_hover_text("This key is refused until you choose Watch only or Control for it.")
    };
    spoken(response, spoken_as);
    changed
}

impl App {
    /// Your own creature and item lists. The Game data editors suggest names from them when you type a class name.
    fn name_lists_section(&mut self, ui: &mut Ui) {
        use super::game_editors::{import_list, list, loaded, manager_window, open_manager, remove_list, ListKind};
        let kinds = [(ListKind::Creatures, "Creatures", "creatures"), (ListKind::Items, "Items", "items")];
        section(ui, "Creature and item lists", "Import your own list from a CSV file. The Game data editors then suggest names as you type a class name and fill it in for you. Nothing is included with the app, and a list stays on this PC.", |ui| {
            for (kind, title, key) in kinds {
                let count = list(kind).len();
                // The first look reads the file off this thread.
                let ready = loaded(kind);
                ui.horizontal_wrapped(|ui| {
                    let problem = super::game_editors::read_problem(kind);
                    let summary = if let Some(why) = &problem { format!("{title}: the list couldn't be read ({why}), trying again...") } else if !ready { format!("{title}: reading the list...") } else if count == 0 { format!("{title}: no list imported") } else { format!("{title}: {count} names") };
                    let text = RichText::new(summary).color(if problem.is_some() { WARN } else if count == 0 { MUTED } else { TEXT });
                    if problem.is_some() {
                        ui.label(text);
                    } else {
                        ui.allocate_ui_with_layout(egui::vec2(194.0, BUTTON_HEIGHT), egui::Layout::left_to_right(egui::Align::Center), |ui| { ui.label(text); });
                    }
                    if ui.button(if count == 0 { "Import a list..." } else { "Replace list..." }).on_hover_text("Choose a CSV file with a Name column and a class name or blueprint path column").clicked() {
                        start_pick(ui.ctx(), ("name-list", key), Box::new(|| filtered(picker(), &[("List files", &["csv", "txt"])]).pick_file()));
                    }
                    if ui.add_enabled(ready, egui::Button::new("Manage")).on_hover_text("Search the list, add names and remove the ones you don't want").clicked() {
                        open_manager(kind, title);
                    }
                    if count == 0 {
                        ui.add_enabled(false, egui::Button::new("Remove list")).on_disabled_hover_text("There is no list to remove");
                    } else if second_click(ui, ("remove-list", key), "Remove list", "Yes, remove it") {
                        remove_list(&self.engine, kind, title);
                    }
                });
            }
        });
        manager_window(ui.ctx(), &self.engine);
        for (kind, title, key) in kinds {
            if let Some(path) = finished_pick(ui.ctx(), ("name-list", key)) {
                // Read and saved off this thread, and the result comes back as a toast.
                import_list(&self.engine, kind, title, path);
            }
        }
    }

    fn general_tab(&mut self, ui: &mut Ui, jump: SectionJump) {
        let mut changed = false;
        let mut clear_connection = None;
        let mut update_action = UpdateAction::None;
        let mut setup = false;
        let (mut browse_steamcmd, mut browse_servers) = (false, false);
        let mut login_change = None;
        if self
            .login_saving
            .as_ref()
            .is_some_and(|saving| !matches!(saving.try_recv(), Err(std::sync::mpsc::TryRecvError::Empty)))
        {
            self.login_saving = None;
            self.run_at_login = None;
        }
        let login_free = self.login_saving.is_none();
        if !login_free {
            ui.ctx().request_repaint_after(no_faster(std::time::Duration::from_millis(200)));
        }
        // These ask Windows and can take a moment, so they stay outside the settings lock.
        let at_login = !self.on_client() && *self.run_at_login.get_or_insert_with(crate::process::runs_at_login);
        let admin = !self.on_client() && crate::process::is_elevated();
        // On a host's screens SteamCMD and the servers folder are the host's: they are never looked for here.
        let host = self.client_host_os();
        let startup_supported = self.startup_settings_supported();
        let parallel_supported = self.parallel_starts_supported();
        let countdown_supported = host.is_none() || self.update_countdown_settings().is_some();
        let settings_read_only = self.client_why("appSettingsEdit");
        // An older host doesn't have this check.
        let alert_links_known = self.host_app_fields_available(&["check_alert_links"]);
        // Something to act on comes before anything else.
        let unreadable = self.engine.config().has_unreadable();
        if unreadable {
            section(ui, "Unreadable secrets", "Some saved keys, links or passwords of this app couldn't be read. They are kept as they were and tried again at each start, until you set them again.", |ui| {
                if second_click(ui, "forget-unreadable", "Forget unreadable secrets", "Yes, forget them for good") {
                    self.engine.config().forget_unreadable();
                    changed = true;
                }
            });
        }
        self.display_card(ui, jump);
        {
            let mut c = self.engine.config();
            jump.to(ui, "Starting with Windows");
            section(ui, "Starting with Windows", "", |ui| {
                if host.is_some() {
                    ui.label(RichText::new("Change sign-in options on the Windows PC that runs the app.").color(MUTED));
                    return;
                }
                let mut on = at_login || c.login_task;
                if ui
                    .add_enabled_ui(login_free, |ui| tick(ui, &mut on, "Open this app when I sign in to Windows"))
                    .inner
                    .changed()
                {
                    login_change = Some((on, on && c.login_task));
                }
                if at_login || c.login_task {
                    let mut high = c.login_task;
                    let high_tick = ui
                        .add_enabled_ui(admin && login_free, |ui| {
                            tick(ui, &mut high, "Open it as administrator with no prompt")
                        })
                        .inner;
                    let high_tick = high_tick
                        .on_hover_text("Uses a scheduled task, so Windows doesn't ask at every sign-in")
                        .on_disabled_hover_text("Open this app as administrator to change this");
                    if high_tick.changed() {
                        login_change = Some((true, high));
                    }
                }
            });
            jump.to(ui, "Server files");
            section(ui, "Server files", "", |ui| {
                if settings_read_only.is_some() {
                    ui.disable();
                }
                form(ui, "paths", |ui| {
                    field(ui, "New servers go in", "Leave empty for the default location.", |ui| {
                        let folder = folder_field(ui, &mut c.servers_folder, &mut browse_servers);
                        changed |= spoken(folder, "New servers go in").changed();
                    });
                });
                if host.is_none() && known_on_disk(ui, &c.steamcmd_path, Entry::File) == Some(false) {
                    let busy = self.engine.steamcmd_setup.load(std::sync::atomic::Ordering::Relaxed);
                    ui.horizontal_wrapped(|ui| {
                        ui.label("SteamCMD, Steam's own tool that downloads the server files, isn't set up yet.");
                        setup = ui
                            .add_enabled(!busy, styled("Set up SteamCMD for me", Look::Primary))
                            .on_disabled_hover_text("SteamCMD is being set up")
                            .clicked();
                    });
                }
            });
            if host.is_none() {
                jump.to(ui, "App updates");
                section(ui, "App updates", "", |ui| {
                    changed |= self.app_updates(ui, &mut c, &mut update_action);
                });
            }
        }
        self.apply_update_action(ui.ctx(), update_action);
        if self.advanced_line(ui, jump) {
            let mut c = self.engine.config();
            jump.to(ui, "Starting servers");
            section(
                ui,
                "Starting servers",
                "Applies to manual starts, group starts, restarts and Keep running across all clusters.",
                |ui| {
                    if !startup_supported {
                        ui.label(RichText::new("This host doesn't provide startup queue settings.").color(MUTED));
                        return;
                    }
                    ui.add_enabled_ui(settings_read_only.is_none(), |ui| {
                        let label = if parallel_supported { "Manage startup load" } else { "Start servers one at a time" };
                        changed |= tick(ui, &mut c.one_start_at_a_time, label).changed();
                        if !c.one_start_at_a_time {
                            let warning = if parallel_supported && !c.one_restart_at_a_time {
                                "CPU, memory and launch spacing checks are off. Restart all can take every map offline together."
                            } else if parallel_supported {
                                "CPU, memory and launch spacing checks are off. Servers can load together."
                            } else {
                                "Servers can load together. The memory check is off, so peak memory use may be higher."
                            };
                            ui.label(RichText::new(warning).color(WARN));
                        }
                        ui.add_enabled_ui(c.one_start_at_a_time, |ui| {
                            if parallel_supported {
                                ui.add_enabled_ui(c.start_memory_gib > 0, |ui| ui.horizontal_wrapped(|ui| {
                                    ui.label("Maximum maps loading at once");
                                    let limit = amount(&mut c.max_parallel_starts)
                                        .range(1..=crate::config::MAX_PARALLEL_STARTS)
                                        .on_commit();
                                    changed |= spoken(number(ui, limit), "Maximum simultaneous starts").changed();
                                    ui.label(RichText::new(format!("1 to {}", crate::config::MAX_PARALLEL_STARTS)).color(MUTED));
                                }));
                            }
                            if c.one_start_at_a_time {
                                let pace = if parallel_supported && c.startup_parallelism() > 1 {
                                    "The host learns load times, memory peaks and how many maps it can start together. Starts stay at least 10 seconds apart while loading. More than 3 simultaneous loads require confirmation that every running map is empty."
                                } else {
                                    "The next server can start as soon as the previous one finishes loading or exits."
                                };
                                ui.label(RichText::new(pace).color(MUTED));
                            }
                            ui.horizontal_wrapped(|ui| {
                                ui.label("Minimum available memory");
                                let memory = amount(&mut c.start_memory_gib)
                                    .range(0..=crate::config::MAX_START_MEMORY_GIB)
                                    .on_commit()
                                    .suffix(" GiB");
                                changed |= spoken(number(ui, memory), "Minimum available memory in GiB").changed();
                                let default = crate::config::DEFAULT_START_MEMORY_GIB;
                                if c.start_memory_gib != default && ui.button(format!("Reset to {default} GiB")).clicked() {
                                    c.start_memory_gib = default;
                                    changed = true;
                                }
                            });
                            let help = if c.start_memory_gib == 0 {
                                "Memory check off. Servers still start one at a time."
                            } else {
                                "Starts pause below this limit and resume automatically. Allow room for your largest map and the operating system. Set to 0 to skip the check."
                            };
                            if c.one_start_at_a_time {
                                ui.label(RichText::new(help).color(MUTED));
                            }
                        });
                    });
                    if let Some(why) = &settings_read_only {
                        ui.label(RichText::new(why).color(MUTED));
                    }
                },
            );
            jump.to(ui, "Stopping servers");
            let stop_help = if host.is_some() {
                "What players see and how servers shut down."
            } else {
                ""
            };
            section(ui, "Stopping servers", stop_help, |ui| {
                if let Some(why) = &settings_read_only {
                    ui.label(RichText::new(why).color(MUTED));
                    ui.disable();
                }
                // This PC's own countdown settings are in Stop options, which a host's screens can't open.
                if host.is_some() {
                    form(ui, "stopping", |ui| {
                        field(ui, "Default reason", "Shown to players in the countdown.", |ui| {
                            changed |= ui
                                .add(
                                    egui::TextEdit::singleline(&mut c.shutdown_reason)
                                        .hint_text("Optional")
                                        .desired_width(300.0),
                                )
                                .changed();
                        });
                        if countdown_supported {
                            field(
                                ui,
                                "Countdown for automatic restarts and updates",
                                "How long players get before a scheduled restart or update.",
                                |ui| {
                                    ui.add_enabled_ui(settings_read_only.is_none(), |ui| {
                                        changed |= super::dialogs::countdown_minutes(ui, &mut c.restart_countdown);
                                    });
                                },
                            );
                        }
                    });
                    letters_note(ui, &[c.shutdown_reason.as_str()]);
                    changed |= tick(ui, &mut c.skip_countdown_if_empty, "Skip the countdown when nobody is online").changed();
                    changed |= tick(
                        ui,
                        &mut c.skip_messages_if_empty,
                        "Stay quiet during countdowns when nobody is online",
                    )
                    .changed();
                } else {
                    ui.label(automatic_warning(&c));
                    if ui.button("Countdown and stop options...").clicked() {
                        self.dialog = Some(super::dialogs::Dialog::stop_options());
                    }
                }
                changed |= tick(
                    ui,
                    &mut c.allow_force_kill,
                    "Force stop with players online if the console can't connect",
                )
                .changed();
                if host.is_some() {
                    if countdown_supported {
                        changed |= tick_if(
                            ui,
                            settings_read_only.is_none(),
                            &mut c.stop_countdown,
                            "Use countdowns for stops and game updates on all servers",
                        )
                        .on_disabled_hover_text(settings_read_only.as_deref().unwrap_or_default())
                        .changed();
                    } else {
                        ui.label(RichText::new("Countdown settings are unavailable on this host.").color(MUTED));
                    }
                }
            });
            jump.to(ui, "Restarting servers");
            section(ui, "Restarting servers", "When servers restart on their own.", |ui| {
                if let Some(why) = &settings_read_only {
                    ui.label(RichText::new(why).color(MUTED));
                    ui.disable();
                }
                changed |= tick(ui, &mut c.one_restart_at_a_time, "Restart one server at a time").changed();
                ui.label(RichText::new("Enable this to space out scheduled and memory restarts by up to 4 hours and make Update all wait for each installation to restart.").color(MUTED));
                changed |= tick(ui, &mut c.restart_after_ip_change, "Restart servers when my public address changes").changed();
                form(ui, "restarting", |ui| {
                    field(
                        ui,
                        "Wait after a manual stop",
                        "How long before a server set to keep running starts again. 0 waits until you next start it or reopen this app.",
                        |ui| {
                            changed |= number(ui, amount(&mut c.auto_start_pause_minutes).range(0..=1440).suffix(" min")).changed();
                        },
                    );
                });
            });
            jump.to(ui, "Watching servers");
            section(ui, "Watching servers", "", |ui| {
                ui.add_enabled_ui(settings_read_only.is_none(), |ui| {
                    ui.horizontal(|ui| {
                        ui.label("Warn when a running server stops answering for");
                        changed |= number(ui, amount(&mut c.server_timeout_minutes).range(0..=120).suffix(" min"))
                            .on_hover_text("0 turns this off")
                            .changed();
                    });
                    changed |= tick(
                        ui,
                        &mut c.check_duplicate_sessions,
                        "Warn when two servers have the same session name",
                    )
                    .changed();
                    if alert_links_known {
                        changed |= tick(ui, &mut c.check_alert_links, "Warn when alerts are on but have no working link").changed();
                    }
                    changed |= tick(ui, &mut c.display_ini_changes, "Show changed settings file lines in the console")
                        .on_hover_text("Passwords are hidden")
                        .changed();
                    changed |= tick(
                        ui,
                        &mut c.ini_change_warning,
                        "Warn when a settings file changes while a server runs",
                    )
                    .changed();
                });
                changed |= tick(ui, &mut c.lock_while_running, "Lock setting pages while a server runs").on_hover_text("Values on game settings, launch options and mods can't be changed until you unlock them. Scrolling, tabs and search still work.").changed();
            });
            jump.to(ui, "Server updates");
            let update_help = "For automatic updates, select a server and open Updates and crashes under Automation.";
            section(ui, "Server updates", update_help, |ui| {
                if settings_read_only.is_some() {
                    ui.disable();
                }
                changed |= tick(ui, &mut c.always_validate, "Check all files on every update (slower)").changed();
                changed |= tick(ui, &mut c.redownload_mods_after_update, "Download mods again after a server update").changed();
                changed |= tick(ui, &mut c.shared_cache, "Download updates to a cache, then copy them to each server")
                    .on_hover_text("Each new build downloads once, ahead of time, so servers only need a copy. Uses about one extra server's worth of disk space. Turn this off to update each server straight from Steam.")
                    .changed();
                let cached = c.shared_cache;
                changed |= tick_if(ui, cached, &mut c.smart_copy, "Use Smart Copy").changed();
                ui.label(
                    RichText::new("Only files that changed in the update cache are copied to the server. Needs the cache above.")
                        .color(MUTED),
                );
                changed |= tick(
                    ui,
                    &mut c.update_on_start_all,
                    "Update servers set to auto update when using Start all",
                )
                .changed();
                changed |= tick(ui, &mut c.allow_mod_dev, "Allow dev mode on individual mods")
                    .on_hover_text("For mod makers testing their own mods")
                    .changed();
                ui.horizontal(|ui| {
                    ui.label("Tries before an update gives up");
                    changed |= number(ui, amount(&mut c.update_retries).range(1..=20)).changed();
                });
            });
            drop(c);
            if !self.on_client() {
                jump.to(ui, "Storage locations");
                self.storage_settings(ui);
            }
            let mut c = self.engine.config();
            jump.to(ui, "Server windows and CPU");
            section(ui, "Server windows and CPU", "", |ui| {
                if settings_read_only.is_some() {
                    ui.disable();
                }
                changed |= tick(ui, &mut c.show_console_on_start, "Show the console when I start a server").changed();
                changed |= tick(ui, &mut c.use_cpu_settings, "Use each server's CPU and priority settings").changed();
                ui.label(RichText::new("Off leaves them to Windows. Each server's choices are kept.").color(MUTED));
                form(ui, "launch", |ui| {
                    field(ui, "Server window", "How server windows appear when they start.", |ui| {
                        let current = crate::process::WINDOW_STATES[c.window_state as usize % 3].0;
                        egui::ComboBox::from_id_salt("window-state")
                            .selected_text(current)
                            .show_ui(ui, |ui| {
                                for (i, (name, _)) in crate::process::WINDOW_STATES.iter().enumerate() {
                                    changed |= ui.selectable_value(&mut c.window_state, i as u8, *name).changed();
                                }
                            });
                    });
                });
            });
            jump.to(ui, "SteamCMD");
            section(ui, "SteamCMD", "", |ui| {
                if settings_read_only.is_some() {
                    ui.disable();
                }
                form(ui, "steamcmd", |ui| {
                    field(ui, "SteamCMD program", "The tool that downloads servers from Steam.", |ui| {
                        ui.horizontal(|ui| {
                            let room = (ui.available_width() - 90.0).clamp(120.0, 420.0);
                            let path = ui.add(
                                egui::TextEdit::singleline(&mut c.steamcmd_path)
                                    .hint_text("Choose the SteamCMD executable")
                                    .desired_width(room),
                            );
                            changed |= spoken(path, "SteamCMD program").changed();
                            browse_steamcmd = ui.button("Browse").clicked();
                        });
                    });
                });
            });
            jump.to(ui, "Administrator and certificates");
            section(ui, "Administrator and certificates", "", |ui| {
                if settings_read_only.is_some() {
                    ui.disable();
                }
                changed |= tick(ui, &mut c.run_as_admin, "Always open as administrator")
                    .on_hover_text("Needed to add firewall rules and certificates")
                    .changed();
                changed |= tick(ui, &mut c.check_certificates, "Check for certificates the game needs").changed();
            });
            changed |= self.lookup_cards(ui, &mut c, jump, settings_read_only.is_none(), &mut clear_connection);
            jump.to(ui, "Server list and title bar");
            section(ui, "Server list and title bar", "", |ui| {
                changed |= tick(ui, &mut c.tabs_locked, "Lock the server order on the left").changed();
                form(ui, "names", |ui| {
                    field(ui, "Server tabs show", "", |ui| {
                        changed |= style_picker(ui, "tab-style", &mut c.tab_style)
                    });
                    field(ui, "Title bar shows", "", |ui| {
                        changed |= style_picker(ui, "title-style", &mut c.title_style)
                    });
                });
                ui.label(RichText::new("To keep this window on top of others, use the pin in the title bar.").color(MUTED));
            });
            jump.to(ui, "Editor");
            section(ui, "Editor", "Used when you open a settings file from a server page.", |ui| {
                form(ui, "editor", |ui| {
                    field(ui, "Open settings files with", "", |ui| {
                        let current = EDITOR_MODES.get(c.editor_mode as usize).copied().unwrap_or(EDITOR_MODES[0]);
                        egui::ComboBox::from_id_salt("editor-mode")
                            .width(220.0)
                            .selected_text(current)
                            .show_ui(ui, |ui| {
                                for (position, name) in EDITOR_MODES.iter().enumerate() {
                                    changed |= ui.selectable_value(&mut c.editor_mode, position as u8, *name).changed();
                                }
                            });
                    });
                    if c.editor_mode == 0 {
                        field(ui, "Settings file editor", "The program opened by Open in my editor.", |ui| {
                            changed |= wide_text(ui, &mut c.editor_path).changed()
                        });
                        field(ui, "Editor arguments", "{file} stands for the file.", |ui| {
                            changed |= wide_text(ui, &mut c.editor_args).changed()
                        });
                    }
                });
            });
            drop(c);
            jump.to(ui, "Creature and item lists");
            self.name_lists_section(ui);
        }
        if setup && self.on_client() {
            self.client_send(None, super::client::pages::Built::steamcmd_setup());
        } else if setup {
            self.engine.setup_steamcmd(|_| {});
        }
        if let Some((on, high)) = login_change {
            let had_task = self.engine.config().login_task;
            let engine = self.engine.clone();
            let (done, saving) = std::sync::mpsc::channel();
            self.login_saving = Some(saving);
            // Scheduled task changes can take seconds, which would freeze the window.
            std::thread::spawn(move || {
                if crate::process::set_run_at_login(on, high, had_task) {
                    engine.config().login_task = high;
                    engine.save();
                } else {
                    engine.toast_error("Windows didn't allow that change. Open this app as administrator and try again.");
                }
                let _ = done.send(());
            });
        }
        // On a host's screens the host's folders are listed, and SteamCMD's program is in the folder chosen.
        if let Some(os) = &host {
            if let Some(folder) = pick_folder_later(ui, "steamcmd-folder", browse_steamcmd) {
                let program = if os == "windows" { "steamcmd.exe" } else { "steamcmd.sh" };
                let sep = if os == "windows" { '\\' } else { '/' };
                self.engine.config().steamcmd_path = format!("{}{sep}{program}", folder.trim_end_matches(sep));
                changed = true;
            }
            browse_steamcmd = false;
        }
        // Both pickers run off the interface thread, so the window stays alive while they are up.
        if browse_steamcmd {
            start_pick(
                ui.ctx(),
                "steamcmd-exe",
                Box::new(|| filtered(picker(), &[("SteamCMD", &["exe"])]).pick_file()),
            );
        }
        if let Some(path) = finished_pick(ui.ctx(), "steamcmd-exe") {
            self.engine.config().steamcmd_path = path.to_string_lossy().into_owned();
            changed = true;
        }
        if let Some(path) = pick_folder_later(ui, "servers-folder", browse_servers) {
            self.engine.config().servers_folder = path;
            changed = true;
        }
        if changed {
            self.app_touched();
            if let Some(field) = clear_connection {
                self.clear_host_connection(field);
            }
        }
    }

    pub(super) fn show_app_updates(&self, ctx: &egui::Context) {
        ctx.data_mut(|data| data.insert_temp(egui::Id::unique(UPDATES_OPEN), true));
    }

    pub(super) fn app_updates_window(&mut self, ctx: &egui::Context) {
        let id = egui::Id::unique(UPDATES_OPEN);
        if !ctx.data(|data| data.get_temp::<bool>(id)).unwrap_or(false) {
            return;
        }
        let mut action = UpdateAction::None;
        let window = modal(ctx, "app-updates", |ui| {
            ui.set_width((ctx.content_rect().width() - 72.0).clamp(240.0, 500.0));
            let close = closable_title(ui, "App updates");
            let changed = egui::ScrollArea::vertical()
                .max_height((ctx.content_rect().height() - 185.0).max(100.0))
                .auto_shrink([false, true])
                .show(ui, |ui| self.app_updates(ui, &mut self.engine.config(), &mut action))
                .inner;
            if changed {
                self.touched();
            }
            ui.add_space(6.0);
            button_row(ui, &[("Close", Look::Plain)])[0].clicked() || close
        });
        if window.inner || window.should_close() || matches!(action, UpdateAction::Review | UpdateAction::Choose) {
            ctx.data_mut(|data| data.remove::<bool>(id));
        }
        self.apply_update_action(ctx, action);
    }

    // Both checking and reviewing read the settings. Release the edit lock first.
    fn apply_update_action(&mut self, ctx: &egui::Context, action: UpdateAction) {
        match action {
            UpdateAction::None => {}
            UpdateAction::Check => {
                self.engine.check_app_update_now();
            }
            UpdateAction::Review => self.ask_install(ctx),
            UpdateAction::Choose => self.version_picker.open(ctx),
            UpdateAction::Open(page) => super::title_bar::open_release(ctx, &page),
        }
    }

    fn app_updates(&self, ui: &mut Ui, c: &mut Config, action: &mut UpdateAction) -> bool {
        use crate::config::UPDATE_PROJECT;
        let mut changed = false;
        ui.scope(|ui| {
            let project = c.update_project.trim();
            let automatic = !project.is_empty();
            let custom = automatic && project != UPDATE_PROJECT;
            let valid = !automatic || crate::appupdate::project(project).is_some();
            self.update_status(ui, valid, c.update_test_releases, action);
            if self.app_install.available()
                && matches!(
                    self.app_install.progress().stage,
                    crate::selfupdate::Stage::Idle | crate::selfupdate::Stage::Failed(_)
                )
                && ui
                    .button("Choose version")
                    .on_hover_text("Browse official Windows releases, including betas.")
                    .clicked()
            {
                *action = UpdateAction::Choose;
            }
            ui.add_space(8.0);
            let source = if !valid {
                "Automatic checks are paused until the project is valid.".into()
            } else if automatic {
                format!("Checks {project} at startup and every hour.")
            } else {
                let official = UPDATE_PROJECT;
                format!("Automatic checks are off. Check now looks at {official} once.")
            };
            ui.add(egui::Label::new(RichText::new(source).color(MUTED)).wrap());
            let mut typing_finished = false;
            ui.horizontal_wrapped(|ui| {
                if automatic && ui.button("Turn off automatic checks").clicked() {
                    c.update_project.clear();
                    changed = true;
                    typing_finished = true;
                }
                if (custom || !automatic) && ui.button("Use official project").on_hover_text(UPDATE_PROJECT).clicked() {
                    c.update_project = UPDATE_PROJECT.into();
                    changed = true;
                    typing_finished = true;
                }
            });
            let test = tick(ui, &mut c.update_test_releases, "Include test releases");
            changed |= test.changed();
            let channel = if c.update_test_releases {
                "Includes previews and betas. These may have more bugs."
            } else {
                "Only stable releases will be offered. Turn this on to receive betas."
            };
            ui.label(RichText::new(channel).color(MUTED));
            egui::CollapsingHeader::new("GitHub project").default_open(custom).show(ui, |ui| {
                ui.label("Use a public GitHub repository. Leave blank to turn off automatic checks.");
                let typed = wide_text(ui, &mut c.update_project);
                changed |= typed.changed();
                typing_finished |= typed.lost_focus();
            });
            if !valid {
                ui.label(RichText::new("Enter owner/repository or a github.com link.").color(WARN));
            }
            if changed {
                // Drop obsolete results immediately. Let edits settle before asking GitHub.
                let delay = (!typing_finished && !test.changed()).then_some(std::time::Duration::from_secs(5));
                self.engine.invalidate_app_check(delay);
            } else if typing_finished {
                self.engine.finish_app_source_edit();
            }
        });
        changed
    }

    fn update_status(&self, ui: &mut Ui, valid: bool, previews: bool, action: &mut UpdateAction) {
        use crate::selfupdate::Stage;
        use crate::supervise::AppCheckStatus;
        let progress = self.app_install.progress();
        let status = lock(&self.engine.app_checks).status.clone();
        let offer = lock(&self.engine.app_update)
            .as_ref()
            .map(|r| (r.version.clone(), self.installable(r), r.page.clone()));
        let (label, colour) = match &progress.stage {
            Stage::Installed => ("Ready to install", GOOD),
            Stage::Failed(_) => ("Update failed", BAD),
            Stage::Idle => match &status {
                _ if !valid => ("Check the project", WARN),
                AppCheckStatus::Checking => ("Checking GitHub…", ACCENT),
                AppCheckStatus::Failed(..) => ("Check failed", WARN),
                _ if offer.is_some() => ("Update available", ACCENT),
                AppCheckStatus::Checked(_, None) if !previews => ("No newer stable release", GOOD),
                AppCheckStatus::Checked(_, None) => ("Up to date", GOOD),
                AppCheckStatus::Checked(_, Some(_)) => ("Dismissed", MUTED),
                AppCheckStatus::Idle => ("Not checked yet", MUTED),
            },
            _ => ("Preparing update", ACCENT),
        };
        ui.horizontal_wrapped(|ui| {
            pill(ui, label, colour);
            ui.label(format!("Installed version {}", env!("CARGO_PKG_VERSION")));
        });
        if !matches!(progress.stage, Stage::Idle) {
            let version = &progress.version;
            let button = match &progress.stage {
                Stage::Installed => {
                    ui.label(format!("Version {version} is ready. You choose when to restart."));
                    "Review and restart"
                }
                Stage::Failed(_) => {
                    ui.label(format!("The Hub couldn't prepare version {version}."));
                    "View details"
                }
                _ => {
                    ui.label(super::title_bar::install_step(&progress));
                    if let Stage::Downloading { done, total: total @ 1.. } = progress.stage {
                        ui.add(egui::ProgressBar::new((done as f32 / total as f32).min(1.0)).show_percentage());
                    }
                    "Show progress"
                }
            };
            if ui.add(styled(button, Look::Primary)).clicked() {
                *action = UpdateAction::Review;
            }
            return;
        }
        let checking = matches!(status, AppCheckStatus::Checking);
        match &status {
            AppCheckStatus::Checked(at, version) => {
                ui.label(RichText::new(format!("Last checked {}", at.format("%d %b %H:%M"))).color(MUTED));
                if let Some(version) = version.as_ref().filter(|_| offer.is_none()) {
                    ui.label(format!("Check again to see version {version} or a newer release."));
                }
            }
            AppCheckStatus::Failed(at, error) => {
                ui.add(
                    egui::Label::new(RichText::new(format!("Check failed at {}. {error}", at.format("%d %b %H:%M"))).color(WARN)).wrap(),
                );
            }
            _ => {}
        }
        if let Some((version, installable, _)) = &offer {
            let source = if matches!(status, AppCheckStatus::Failed(..)) {
                "Last known update"
            } else {
                "Available version"
            };
            ui.label(RichText::new(format!("{source} {version}")).strong());
            if !installable {
                ui.label(RichText::new(self.manual_update_reason()).color(WARN));
            }
        }
        ui.horizontal_wrapped(|ui| {
            let check_look = if offer.is_some() { Look::Plain } else { Look::Primary };
            if let Some((_, installable, page)) = offer {
                let label = if installable { "Review update" } else { "Open release page" };
                if ui.add(styled(label, Look::Primary)).clicked() {
                    *action = if installable {
                        UpdateAction::Review
                    } else {
                        UpdateAction::Open(page)
                    };
                }
            }
            if ui.add_enabled(valid && !checking, styled("Check now", check_look)).clicked() {
                *action = UpdateAction::Check;
            }
            if checking {
                busy(ui);
            }
        });
    }

    fn lookup_cards(
        &self,
        ui: &mut Ui,
        c: &mut Config,
        jump: SectionJump,
        can_edit: bool,
        clear_connection: &mut Option<&'static str>,
    ) -> bool {
        let mut changed = false;
        jump.to(ui, "Mod search");
        section(
            ui,
            "Mod search",
            if self.built_in_mod_connection() {
                "Search, downloads and automatic mod updates use ARK's CurseForge connection by default."
            } else {
                "Add a CurseForge API key for search, downloads and automatic mod updates. Without a key, manual ID checks use CFWidget."
            },
            |ui| {
                if !can_edit {
                    ui.disable();
                }
                ui.collapsing("CurseForge access", |ui| {
                    let saved = self.host_connection_hint("curseforge_key");
                    let hint = if self.built_in_mod_connection() {
                        "Optional personal key. Clear it to use the default connection."
                    } else {
                        "Use your own API key. Keep it private."
                    };
                    ui.label(RichText::new(saved.unwrap_or(hint)).color(MUTED));
                    changed |= password(ui, &mut c.curseforge_key, "CurseForge API key").changed();
                    let button = ui.add_enabled(saved.is_some() || !c.curseforge_key.is_empty(), egui::Button::new("Remove key"));
                    if button.on_disabled_hover_text("No key is set").clicked() {
                        c.curseforge_key.clear();
                        if saved.is_some() {
                            *clear_connection = Some("curseforge_key");
                        }
                        changed = true;
                    }
                });
            },
        );
        jump.to(ui, "Epic online lookups");
        section(ui, "Epic online lookups", "Ready to use with ARK's public connection details. Checks running servers in the game's lobby and finds names for banned IDs. No account or setup needed.", |ui| {
            if !can_edit {
                ui.disable();
            }
            let mut answer = lock(&self.engine.eos_test).clone();
            let asking = matches!(answer, Some(None));
            let before = c.eos_keys();
            ui.add_enabled_ui(!asking, |ui| {
                ui.collapsing("Custom connection (advanced)", |ui| {
                    let saved = self.host_connection_hint("eos_client_secret");
                    ui.label(RichText::new(saved.unwrap_or("Leave all three blank to use the built-in connection.")).color(MUTED));
                    form(ui, "eos", |ui| {
                        field(ui, "Client ID", "", |ui| changed |= wide_text(ui, &mut c.eos_client_id).changed());
            field(ui, "Client secret", "", |ui| changed |= password(ui, &mut c.eos_client_secret, "Client secret").changed());
                        field(ui, "Deployment ID", "", |ui| changed |= wide_text(ui, &mut c.eos_deployment).changed());
                    });
                    let custom = saved.is_some() || !c.eos_client_id.is_empty() || !c.eos_client_secret.is_empty() || !c.eos_deployment.is_empty();
                    let button = ui.add_enabled(custom, egui::Button::new("Use built-in connection"));
                    if button.on_disabled_hover_text("Already using the built-in connection").clicked() {
                        c.eos_client_id.clear();
                        c.eos_client_secret.clear();
                        if saved.is_some() {
                            *clear_connection = Some("eos_client_secret");
                        }
                        c.eos_deployment.clear();
                        changed = true;
                    }
                });
            });
            if self.on_client() {
                ui.label(RichText::new("Saved secrets stay on the host. Test the connection there after saving.").color(MUTED));
                return;
            }
            let keys = c.eos_keys();
            if keys != before {
                *lock(&self.engine.eos_test) = None;
                answer = None;
            }
            let custom = !c.eos_client_id.trim().is_empty() || !c.eos_client_secret.trim().is_empty() || !c.eos_deployment.trim().is_empty();
            let source = if !custom { "Using the built-in ARK connection" } else if keys.is_some() { "Using your custom connection" } else { "Complete all three custom fields, or use the built-in connection" };
            ui.label(RichText::new(source).color(if keys.is_some() { MUTED } else { WARN }));
            ui.horizontal_wrapped(|ui| {
                let test = ui.add_enabled(keys.is_some() && !asking, egui::Button::new("Test connection"));
                let why = if asking { "Epic is being asked" } else { "Fill in all three first" };
                if test.on_disabled_hover_text(why).clicked() {
                    if let Some(keys) = keys {
                        self.engine.test_eos(keys);
                    }
                }
                match answer {
                    Some(None) => {
                        super::theme::busy(ui);
                        ui.label(RichText::new("Asking Epic").color(MUTED));
                    }
                    Some(Some(result)) => {
                        let (text, mark, colour) = match result {
                            Ok(text) => (text, icon::CHECK, GOOD),
                            Err(text) => (text, icon::WARNING, WARN),
                        };
                        spoken(ui.add(egui::Label::new(RichText::new(format!("{mark}  {text}")).color(colour)).selectable(false)), &text);
                    }
                    None => {}
                }
            });
        });
        changed
    }

    /// From where the address shows to the switch that hides it.
    pub(super) fn address_switch_button(&mut self, ui: &mut Ui) {
        let button = ui.button("Hide or show my address");
        if button.on_hover_text("Opens Display on the General tab").clicked() {
            self.open_general_section(ui.ctx(), "Display");
        }
    }

    /// These are this window's own, so a host's screens show them whatever the host answers.
    fn display_card(&mut self, ui: &mut Ui, jump: SectionJump) {
        let mut changed = false;
        let (title, hidden) = if self.on_client() {
            (
                "Display on this PC",
                "Hides public addresses across all hosts viewed on this PC. Address lookups continue on the host.",
            )
        } else {
            (
                "Display",
                "Shows stars in the app and in copied join addresses. The Hub still checks your public IP with external services every 10 minutes.",
            )
        };
        let mut c = self.engine.config();
        let scale_before = c.ui_scale;
        jump.to(ui, "Display");
        section(ui, title, "", |ui| {
            // The size is only taken when the handle is let go, as the window rescales with it and the handle would move under the pointer.
            let (id, mut size) = (ui.make_persistent_id("text-size-drag"), c.ui_scale);
            if let Some(held) = ui.data(|d| d.get_temp::<f32>(id)) {
                size = held;
            }
            let slider = ui
                .horizontal_wrapped(|ui| {
                    let slider = ui.add(
                        egui::Slider::new(&mut size, 0.75..=1.75)
                            .text("Text size")
                            .step_by(0.05)
                            .custom_formatter(|size, _| format!("{:.0}%", size * 100.0))
                            .custom_parser(|typed| {
                                typed
                                    .trim()
                                    .trim_end_matches('%')
                                    .trim()
                                    .parse::<f64>()
                                    .ok()
                                    .map(|percent| percent / 100.0)
                            }),
                    );
                    if ui
                        .add_enabled((size - 1.0).abs() > f32::EPSILON, egui::Button::new("Reset text size"))
                        .clicked()
                    {
                        size = 1.0;
                    }
                    slider
                })
                .inner;
            if slider.dragged() {
                ui.data_mut(|d| d.insert_temp(id, size));
            } else {
                ui.data_mut(|d| d.remove::<f32>(id));
                if (size - c.ui_scale).abs() > f32::EPSILON {
                    c.ui_scale = size;
                    changed = true;
                }
            }
            if ui.ctx().zoom_factor() < c.ui_scale - 0.01 {
                ui.label(RichText::new("The window is too small for this size. Make it bigger to see the text grow.").color(MUTED));
            }
            changed |= tick(ui, &mut c.hide_public_ip, "Hide my public address")
                .on_hover_text(hidden)
                .changed();
        });
        let scale = c.ui_scale;
        drop(c);
        if (scale - scale_before).abs() > f32::EPSILON {
            ui.ctx().set_zoom_factor(scale);
        }
        if changed {
            self.app_touched();
        }
    }

    /// The line that what is set once and left alone sits behind, with the way to each of its sections.
    /// Returns whether it is open.
    fn advanced_line(&self, ui: &mut Ui, jump: SectionJump) -> bool {
        let id = screen_id("general-advanced");
        let was = ui.data(|d| d.get_temp::<bool>(id)).unwrap_or_default();
        let mut open = was;
        ui.add_space(4.0);
        ui.horizontal(|ui| {
            let title = RichText::new("Advanced").family(semibold()).size(scale::LEAD);
            let line = egui::CollapsingHeader::new(title).id_salt(id).open(Some(was)).show(ui, |_| {});
            open ^= spoken(line.header_response, "Advanced settings").clicked();
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let picked = SectionJump::picker(ui, !self.on_client());
                ui.label(RichText::new("Jump to").color(MUTED));
                if !picked.0.is_empty() {
                    // From the next frame, as the list takes the keyboard with it when it closes.
                    ui.data_mut(|d| d.insert_temp(screen_id("help-section"), picked));
                    ui.ctx().request_repaint();
                }
            });
        });
        let what = if self.on_client() {
            "Starting, stopping, updates, CPU, lookups and editors."
        } else {
            "Starting, stopping, updates, storage, CPU, lookups and editors."
        };
        ui.label(RichText::new(what).color(MUTED));
        open |= SECTIONS.iter().any(|s| s.advanced && s.name == jump.0);
        if open != was {
            ui.data_mut(|d| d.insert_temp(id, open));
            ui.ctx().request_repaint();
        }
        open
    }

    fn bot_tab(&mut self, ui: &mut Ui) {
        let saved_token = self.host_secret_set(APP_SETTINGS, "discord_token");
        let on_client = self.on_client();
        let status = lock(&self.engine.bot_status).clone();
        let mut changed = false;
        let mut lookup_error = None;
        let mut c = self.engine.config();
        let app_id = lock(&self.engine.bot_app_id).clone();
        let (mut update_commands, mut remove_commands) = (false, false);
        section(
            ui,
            "Discord bot",
            "Control servers from Discord with commands like /status and /start.",
            |ui| {
                form(ui, "bot", |ui| {
                    field(ui, "Bot token", "From the Discord developer portal.", |ui| {
                        changed |= password(ui, &mut c.discord_token, "Discord bot token").changed()
                    });
                    field(ui, "Your Discord server ID", "Required. The bot ignores commands from every other Discord server. In Discord, turn on Developer Mode under Settings, Advanced, then right click your server and choose Copy Server ID.", |ui| {
                    changed |= ui.text_edit_singleline(&mut c.bot_guild).changed();
                });
                });
                if saved_token && c.discord_token.is_empty() {
                    ui.label(RichText::new("Bot token saved on the host. Leave blank to keep it.").color(MUTED));
                }
                if c.bot_enabled && c.discord_token.trim().is_empty() && !saved_token {
                    ui.colored_label(WARN, "Enter a bot token to connect to Discord.");
                } else if c.bot_enabled && !crate::bot::valid_guild(c.bot_guild.trim()) {
                    ui.colored_label(WARN, "Enter a valid Discord server ID before the bot can accept commands.");
                }
                ui.horizontal_wrapped(|ui| {
                    changed |= tick(ui, &mut c.bot_enabled, "Connect the bot").changed();
                    if !on_client {
                        pill(ui, &status, if status == "Connected" { GOOD } else { MUTED });
                    }
                });
                if (c.discord_token.trim().is_empty() && !saved_token) || !crate::bot::valid_guild(c.bot_guild.trim()) {
                    ui.collapsing("How to set up the bot", |ui| {
                        ui.set_max_width(ui.available_width().min(HELP_WIDTH));
                        ui.label(DISCORD_GUIDE);
                    });
                }
                if !app_id.is_empty() {
                    ui.horizontal_wrapped(|ui| {
                        if icon_button(ui, icon::COPY, "Copy invite link", Look::Plain).clicked() {
                            ui.ctx().copy_text(crate::bot::invite_link(&app_id));
                            self.engine.toast("Invite link copied");
                        }
                        update_commands = ui.button("Update slash commands").clicked();
                        remove_commands = ui.button("Remove slash commands").clicked();
                    });
                }
                let (token, guild) = (c.discord_token.trim(), c.bot_guild.trim());
                // Channels and roles only mean anything for the Discord server they came from.
                if self.discord_lists_for.0 != token || self.discord_lists_for.1 != guild {
                    self.discord_lists_for = (token.to_owned(), guild.to_owned());
                    self.discord_lists = None;
                    self.discord_loading = None;
                }
                if let Some(loading) = self.discord_loading.take() {
                    match loading.try_recv() {
                        Ok(Ok(lists)) => self.discord_lists = Some(lists),
                        Ok(Err(error)) => {
                            let error = if token.is_empty() {
                                error
                            } else {
                                error.replace(token, "[hidden]")
                            };
                            lookup_error = Some(format!("Could not load Discord channels and roles: {error}"));
                        }
                        Err(mpsc::TryRecvError::Empty) => self.discord_loading = Some(loading),
                        Err(mpsc::TryRecvError::Disconnected) => {
                            lookup_error = Some("The Discord lookup stopped. Try loading channels and roles again.".into());
                        }
                    }
                }
                let ready = !token.is_empty() && crate::bot::valid_guild(guild) && self.discord_loading.is_none();
                ui.horizontal_wrapped(|ui| {
                    let load = ui
                        .add_enabled(ready, egui::Button::new("Load channels and roles"))
                        .on_disabled_hover_text(if self.discord_loading.is_some() {
                            "Already loading channels and roles"
                        } else {
                            "Needs the bot token and your Discord server ID"
                        });
                    if load.clicked() {
                        let (sender, receiver) = std::sync::mpsc::channel();
                        let (token, guild) = self.discord_lists_for.clone();
                        let ctx = ui.ctx().clone();
                        let started = std::thread::Builder::new().name("discord-lists".into()).spawn(move || {
                            let _ = sender.send(crate::bot::load_lists(&token, &guild));
                            ctx.request_repaint();
                        });
                        match started {
                            Ok(_) => self.discord_loading = Some(receiver),
                            Err(error) => lookup_error = Some(format!("Could not start the Discord lookup: {error}")),
                        }
                    }
                    if self.discord_loading.is_some() {
                        super::theme::busy(ui);
                    } else if let Some(lists) = &self.discord_lists {
                        ui.colored_label(
                            MUTED,
                            format!(
                                "Loaded {} and {}",
                                plural(lists.channels.len(), "channel"),
                                plural(lists.roles.len(), "role")
                            ),
                        );
                    }
                });
                form(ui, "bot-channel", |ui| {
                    field(
                        ui,
                        "Status channel ID",
                        "The bot keeps one live status message here. Leave empty for none.",
                        |ui| changed |= ui.text_edit_singleline(&mut c.status_channel).changed(),
                    );
                    if let Some(lists) = &self.discord_lists {
                        field(ui, "Choose a channel", "", |ui| {
                            let current = lists.channels.iter().find(|(id, _)| *id == c.status_channel).map_or(
                                if c.status_channel.trim().is_empty() {
                                    "None"
                                } else {
                                    "Channel ID not in list"
                                },
                                |(_, label)| label.as_str(),
                            );
                            egui::ComboBox::from_id_salt("status-channel")
                                .width(280.0)
                                .truncate()
                                .selected_text(current)
                                .show_ui(ui, |ui| {
                                    changed |= ui.selectable_value(&mut c.status_channel, String::new(), "None").changed();
                                    for (id, label) in &lists.channels {
                                        changed |= ui.selectable_value(&mut c.status_channel, id.clone(), label).changed();
                                    }
                                });
                        });
                    }
                    field(ui, "Server labels", "Names shown on Discord.", |ui| {
                        let current = if c.bot_folder_and_name {
                            2
                        } else if c.bot_folder_names {
                            1
                        } else {
                            0
                        };
                        let mut selected = current;
                        let labels = ["Server name", "Folder name", "[Folder] Server name"];
                        let result = egui::ComboBox::from_id_salt("bot-server-labels")
                            .width(280.0)
                            .selected_text(labels[current])
                            .show_ui(ui, |ui| {
                                for (index, label) in labels.into_iter().enumerate() {
                                    ui.selectable_value(&mut selected, index, label);
                                }
                            });
                        spoken(result.response, "Server labels on Discord");
                        if selected != current {
                            c.bot_folder_names = selected == 1;
                            c.bot_folder_and_name = selected == 2;
                            changed = true;
                        }
                    });
                });
            },
        );
        section(
            ui,
            "Who can use what",
            "Server administrators can use everything. Pick roles and people to allow others, or type their IDs separated by commas.",
            |ui| {
                let lists = self.discord_lists.as_ref();
                let role_names = lists.map_or(&[][..], |lists| &lists.roles);
                let members = lists.and_then(|lists| lists.members.as_deref()).unwrap_or(&[]);
                if lists.is_some_and(|lists| lists.members.is_none()) {
                    ui.label(RichText::new("Discord didn't list the people here. If Server Members Intent is off for your bot in Discord's developer portal, turn it on, then connect again.").color(MUTED));
                }
                // The two ID boxes give way when the page is narrow, so the pickers and the rest stay reachable.
                let id_box = ((ui.available_width() - 90.0 - 2.0 * 130.0 - 4.0 * 14.0) / 2.0).clamp(70.0, 150.0);
                egui::Grid::new("permissions").num_columns(5).spacing([14.0, 8.0]).show(ui, |ui| {
                    ui.label(RichText::new("Command").small().strong().color(MUTED));
                    ui.label(RichText::new("Role IDs").small().strong().color(MUTED));
                    ui.label(RichText::new("User IDs").small().strong().color(MUTED));
                    ui.label("");
                    ui.label("");
                    ui.end_row();
                    for command in COMMANDS {
                        ui.label(format!("/{command}"));
                        let grant = c.bot_permissions.entry(command.to_string()).or_default();
                        let roles_key = format!("{command}-roles");
                        let roles = self.text_drafts.entry(roles_key).or_insert_with(|| grant.roles.join(", "));
                        let roles_box = with_names(
                            ui.add_sized([id_box, 28.0], egui::TextEdit::singleline(roles)),
                            &grant.roles,
                            role_names,
                        );
                        if roles_box.changed() {
                            grant.roles = split_ids(roles);
                            changed = true;
                        } else if !roles_box.has_focus() && split_ids(roles) != grant.roles {
                            *roles = grant.roles.join(", ");
                        }
                        let users_key = format!("{command}-users");
                        let users = self.text_drafts.entry(users_key).or_insert_with(|| grant.users.join(", "));
                        let users_box = with_names(
                            ui.add_sized([id_box, 28.0], egui::TextEdit::singleline(users)),
                            &grant.users,
                            members,
                        );
                        if users_box.changed() {
                            grant.users = split_ids(users);
                            changed = true;
                        } else if !users_box.has_focus() && split_ids(users) != grant.users {
                            *users = grant.users.join(", ");
                        }
                        if !role_names.is_empty() {
                            let mut picked = None;
                            egui::ComboBox::from_id_salt(format!("{command}-role"))
                                .width(130.0)
                                .selected_text("Add a role")
                                .show_ui(ui, |ui| {
                                    for (id, name) in role_names.iter().filter(|(id, _)| !grant.roles.contains(id)) {
                                        if ui.selectable_label(false, name).clicked() {
                                            picked = Some(id.clone());
                                        }
                                    }
                                });
                            if let Some(id) = picked {
                                grant.roles.push(id);
                                self.text_drafts.insert(format!("{command}-roles"), grant.roles.join(", "));
                                changed = true;
                            }
                        }
                        if !members.is_empty() {
                            let search = self.text_drafts.entry("member-search".to_string()).or_default();
                            if let Some(id) = member_picker(ui, command, search, members, &grant.users) {
                                grant.users.push(id);
                                self.text_drafts.insert(format!("{command}-users"), grant.users.join(", "));
                                changed = true;
                            }
                        }
                        ui.end_row();
                    }
                });
            },
        );
        c.bot_permissions.retain(|_, g| !g.roles.is_empty() || !g.users.is_empty());
        drop(c);
        // Keep failures in the bell and log. Reporting them must happen outside the config lock.
        if let Some(error) = lookup_error {
            self.engine.toast_error(error);
        }
        if (remove_commands || update_commands) && self.on_client() {
            self.client_send(None, super::client::pages::Built::bot_commands(remove_commands));
            (remove_commands, update_commands) = (false, false);
        }
        if remove_commands {
            crate::bot::remove_commands(&self.engine);
        }
        if update_commands {
            crate::bot::update_commands(&self.engine);
        }
        if changed {
            self.app_touched();
        }
    }

    fn web_tab(&mut self, ui: &mut Ui) {
        let host_password = self.host_secret_set(APP_SETTINGS, "web_password");
        let mut changed = false;
        // Trying the port binds sockets, so it is asked with the values from the start of the frame, outside the settings lock.
        let (port, lan, page_on, live_port) = {
            let c = self.engine.config();
            (c.web_port, c.web_lan, c.web_enabled, c.dynamic_port)
        };
        // Asked before the settings are locked, as it takes the live state.
        let running = self.engine.running_ports();
        // Tried on this PC: a host's port is the host's to check.
        let on_host = self.client.as_ref().map(super::client::ClientLink::host_name);
        let host_is_linux = self.client_host_os().is_some_and(|os| os.eq_ignore_ascii_case("linux"));
        // Trouble the first card already explains, so the other Hub's block leaves it at that.
        let mut said_above = false;
        let mut open_tools = false;
        let port_taken = on_host.is_none() && web_port_taken(ui, port, lan, page_on);
        let mut c = self.engine.config();
        section(
            ui,
            "Web page",
            "Control your servers from a browser on this PC or your network.",
            |ui| {
                changed |= tick(ui, &mut c.web_enabled, "Turn on the web page").changed();
                form(ui, "web", |ui| {
                    field(ui, "Username", "Remote tools log in with this and the password.", |ui| {
                        changed |= ui.text_edit_singleline(&mut c.web_user).changed()
                    });
                    field(
                        ui,
                        "Other hostnames",
                        "Optional. Host names a proxy or tunnel on this PC passes on, such as ark.example.com. Any other name is refused.",
                        |ui| changed |= ui.text_edit_singleline(&mut c.web_hosts).changed(),
                    );
                    field(ui, "Password", "Required. The page won't start without one.", |ui| {
                        ui.horizontal(|ui| {
                            // A password the page couldn't send is kept as an unsaved draft, so the saved one
                            // stays in use and typing can carry on to one that works.
                            let mut typed = self.web_drafts.password.take().unwrap_or_else(|| c.web_password.clone());
                            let mut draft = None;
                            // Taken once the box no longer has the focus, not on each key, as every half-typed
                            // password would be the live one (and shut the page on a network, being too short).
                            // Escape throws it away. Leaving the tab or closing the app takes it too (`settle_web_drafts`),
                            // unless it is empty or too short for the network, which would leave the page off at the next start.
                            let boxed = password_hinted(ui, &mut typed, "Required to start the page", "Web page password");
                            let escaped = ui.input(|i| i.key_pressed(egui::Key::Escape));
                            match password_step(boxed.has_focus(), escaped, &typed, &c.web_password) {
                                PasswordStep::Take => {
                                    c.web_password = typed;
                                    changed = true;
                                }
                                PasswordStep::Hold => draft = Some(typed),
                                PasswordStep::Same | PasswordStep::Cancel => {}
                            }
                            let generate = if !host_password && c.web_password.is_empty() && draft.is_none() {
                                ui.button("Generate password").clicked()
                            } else {
                                second_click(ui, "generate-web-password", "Generate password", "Replace password?")
                            };
                            if generate {
                                c.web_password = crate::config::random_password();
                                draft = None;
                                changed = true;
                            }
                            self.web_drafts.password = draft;
                        });
                    });
                });
                if let Some(draft) = &self.web_drafts.password {
                    if let Some(problem) = crate::web::unsendable_password(draft) {
                        ui.colored_label(
                            WARN,
                            format!("The old password still works. This change can't be saved because {problem}"),
                        );
                    } else if on_host.is_some() {
                        ui.colored_label(
                            MUTED,
                            "Press Enter to finish editing, then save to the host. Escape cancels this edit.",
                        );
                    } else {
                        ui.colored_label(
                            MUTED,
                            "Press Enter or click away to use the new password. Escape cancels this edit.",
                        );
                    }
                }
                changed |= tick(ui, &mut c.web_lan, "Let other devices on my network connect").changed();
                let retained = host_password && c.web_password.is_empty();
                if retained {
                    ui.label(RichText::new("Password saved on the host. Leave blank to keep it.").color(MUTED));
                    if c.web_lan {
                        ui.colored_label(
                            MUTED,
                            format!(
                                "Network access requires at least {} characters. This window can’t check the saved password’s length.",
                                crate::web::MIN_LAN_PASSWORD
                            ),
                        );
                    }
                }
                if !retained && c.web_lan && c.web_password.chars().count() < crate::web::MIN_LAN_PASSWORD {
                    ui.label(
                        RichText::new(format!(
                            "Over a network the password needs at least {} characters.",
                            crate::web::MIN_LAN_PASSWORD
                        ))
                        .color(WARN),
                    );
                }
                let password_problem = crate::web::unsendable_password(&c.web_password);
                if let Some(problem) = password_problem {
                    ui.label(RichText::new(problem).color(WARN));
                }
                let long_enough = retained || !c.web_lan || c.web_password.chars().count() >= crate::web::MIN_LAN_PASSWORD;
                ui.horizontal(|ui| {
                    ui.label("Port");
                    changed |= port_box(ui, &mut c.web_port, port, &running, &mut self.web_drafts.web, "Web page port");
                });
                refused_note(ui, self.web_drafts.web.refused, "web page", &running);
                let blocked = crate::net::browsers_block(c.web_port);
                if blocked {
                    banner(
                        ui,
                        WARN,
                        "Browsers refuse to open ports 6000 to 6063, so the page couldn't be reached on this one. Choose another port.",
                        None,
                    );
                }
                let conflict = console_on_page(&c, crate::checks::Page::Web);
                said_above = blocked || port_taken || conflict.is_some() || password_problem.is_some();
                if let Some(warning) = &conflict {
                    banner(ui, WARN, warning, None);
                } else if port_taken {
                    banner(
                        ui,
                        WARN,
                        "Another program on this PC already uses this port, so the page couldn't start on it. Choose another port.",
                        None,
                    );
                }
                if c.web_enabled
                    && (retained || !c.web_password.is_empty())
                    && long_enough
                    && !blocked
                    && !port_taken
                    && conflict.is_none()
                    && password_problem.is_none()
                {
                    // Over the network the page is HTTPS only; on this PC alone it stays plain HTTP.
                    let scheme = if c.web_lan { "https" } else { "http" };
                    if on_host.is_none() {
                        let address = format!("{scheme}://localhost:{}", c.web_port);
                        ui.horizontal_wrapped(|ui| {
                            ui.label(RichText::new(&address).monospace());
                            if icon_button(ui, icon::COPY, "Copy address", Look::Plain).clicked() {
                                ui.ctx().copy_text(address);
                                self.engine.toast("Web address copied");
                            }
                            ui.label(RichText::new("Remote tools use /api/v1 at this address.").color(MUTED));
                        });
                    } else {
                        ui.label(format!(
                            "Once the web page starts on the host, open {scheme}://localhost:{} there.",
                            c.web_port
                        ));
                    }
                    if c.web_lan {
                        ui.label(RichText::new("On other devices, replace localhost with the server PC’s network address.").color(MUTED));
                    }
                    if c.web_lan && on_host.is_some() {
                        ui.colored_label(
                            MUTED,
                            "Check the certificate fingerprint in Web page settings on the host before signing in.",
                        );
                    } else if c.web_lan {
                        match crate::tls::fingerprint() {
                            Some(fingerprint) => {
                                ui.label(RichText::new("Browsers warn the first time because the page uses its own certificate. Check that the browser's SHA-256 fingerprint is:").color(MUTED));
                                ui.horizontal_wrapped(|ui| {
                                    ui.label(RichText::new(&fingerprint).monospace());
                                    if spoken(icon_button(ui, icon::COPY, "Copy", Look::Plain), "Copy certificate fingerprint").clicked() {
                                        ui.ctx().copy_text(fingerprint.clone());
                                    }
                                });
                                ui.label(RichText::new("It changes when the certificate is renewed or made again for a new network address, and browsers then warn again. Check it each time.").color(MUTED));
                            }
                            None => {
                                ui.label(
                                    RichText::new(
                                        "The page's certificate is being set up. Its fingerprint shows here once the page is open.",
                                    )
                                    .color(MUTED),
                                );
                            }
                        }
                    }
                } else if c.web_enabled && c.web_password.is_empty() && !retained {
                    ui.label(RichText::new("The page won't start until it has a password.").color(WARN));
                }
                if c.web_lan {
                    ui.label(RichText::new("Over your network the page is encrypted, but anyone on it can try passwords, so don't open it to the internet.").color(WARN));
                } else {
                    ui.label(
                        RichText::new("With network access off, the page is available only on the server PC when running.").color(MUTED),
                    );
                }
            },
        );
        section(ui, "Access keys", "Give each tool or person their own key, so you can cut one off without changing the password. Keys work while the web page is on, and are sent in the Authorization header as Bearer and the key.", |ui| {
            if let Some(host) = &on_host {
                ui.label(RichText::new(if host_is_linux {
                    format!("Make keys on {host} with ark-server-hubctl key create.")
                } else {
                    format!("Make keys on {host} itself, in App settings under Web page.")
                }).color(MUTED));
                return;
            }
            let (name_id, new_id, ask_id) = (egui::Id::unique("api-key-name"), egui::Id::unique("api-key-new"), egui::Id::unique("api-key-revoke"));
            let level_id = egui::Id::unique("api-key-level");
            let mut name: String = ui.data_mut(|d| d.get_temp(name_id)).unwrap_or_default();
            let mut level: u8 = ui.data_mut(|d| d.get_temp(level_id)).unwrap_or(WATCH_ONLY);
            // Keep only the key's display ID in temporary state, never a second copy of the credential.
            let issued = ui.data_mut(|d| d.get_temp::<egui::Id>(new_id));
            if let Some(issued) = issued.and_then(|id| c.api_keys.iter().find(|k| egui::Id::unique(&k.key) == id)) {
                let key = &issued.key;
                ui.label(RichText::new("Copy this key now. It disappears when you leave this tab or switch windows.").color(WARN));
                ui.horizontal_wrapped(|ui| {
                    // A selectable label also publishes the secret in its child text runs.
                    let font = egui::TextStyle::Monospace.resolve(ui.style());
                    let galley = ui.painter().layout(key.clone(), font, TEXT, ui.available_width());
                    let (rect, _) = ui.allocate_exact_size(galley.size(), egui::Sense::hover());
                    ui.painter().galley(rect.min, galley, TEXT);
                    if spoken(icon_button(ui, icon::COPY, "Copy", Look::Plain), "Copy access key").clicked() {
                        ui.ctx().copy_text(key.clone());
                        self.engine.toast("Key copied");
                    }
                    if ui.button("Done").clicked() {
                        ui.data_mut(|d| d.remove::<egui::Id>(new_id));
                    }
                });
            }
            ui.horizontal_wrapped(|ui| {
                let description = ui.add(egui::TextEdit::singleline(&mut name).hint_text("What this key is for").char_limit(crate::config::MAX_KEY_NAME));
                spoken(description, "New key description");
                key_level_picker(ui, "api-key-new-level", &mut level, "Access for the new key");
                if ActionIcon::Key.button(ui, !name.trim().is_empty(), "Make a key").on_disabled_hover_text("Describe who or what will use this key first").clicked() {
                    if let Some(mut made) = crate::config::new_api_key(&name) {
                        made.access = level;
                        ui.data_mut(|d| d.insert_temp(new_id, egui::Id::unique(&made.key)));
                        c.api_keys.push(made);
                        name.clear();
                        level = WATCH_ONLY;
                        changed = true;
                    }
                }
            });
            ui.data_mut(|d| {
                d.insert_temp(name_id, name);
                d.insert_temp(level_id, level);
            });
            for line in [
                "Watch only: can read status, players and settings, with passwords left out.",
                "Control: can also start, stop, update and change settings, and is needed to connect another Hub.",
                "A connected Hub can run and set up your servers. App settings, adding servers, SteamCMD and ArkAPI stay on this PC.",
            ] {
                ui.label(RichText::new(line).color(MUTED));
            }
            let when = |seconds: i64| match chrono::DateTime::from_timestamp(seconds, 0).filter(|_| seconds > 0) {
                Some(time) => time.with_timezone(&chrono::Local).format("%-d %b %Y, %H:%M").to_string(),
                None => "Never".to_string(),
            };
            let asking: Option<egui::Id> = ui.data_mut(|d| d.get_temp(ask_id));
            let (mut revoke, mut set_level) = (None, None);
            if c.api_keys.is_empty() {
                ui.label(RichText::new("No keys yet.").color(MUTED));
            } else {
                let name_width = (ui.available_width() - 595.0).clamp(80.0, 300.0);
                egui::Grid::new("api-keys").num_columns(5).spacing([12.0, 8.0]).show(ui, |ui| {
                    for title in ["Description", "Access", "Made", "Last used", ""] {
                        ui.label(RichText::new(title).color(MUTED));
                    }
                    ui.end_row();
                    for (i, key) in c.api_keys.iter().enumerate() {
                        let key_id = egui::Id::unique(&key.key);
                        let description = &key.description;
                        let label = ui.add_sized([name_width, BUTTON_HEIGHT], egui::Label::new(description).truncate());
                        cut_hover(ui, label, description, egui::TextStyle::Body.resolve(ui.style()));
                        let mut access = key.access;
                        if key_level_picker(ui, ("api-key-level", i), &mut access, &format!("Access for the key {description}")) {
                            set_level = Some((i, access));
                        }
                        ui.label(when(key.created));
                        ui.label(when(key.last_used));
                        if asking == Some(key_id) {
                            ui.horizontal(|ui| {
                                if ui.button("Keep").clicked() {
                                    ui.data_mut(|d| d.remove::<egui::Id>(ask_id));
                                }
                                if danger(ui, "Revoke it").clicked() {
                                    revoke = Some(i);
                                }
                            });
                        } else if danger(ui, "Revoke").clicked() {
                            ui.data_mut(|d| d.insert_temp(ask_id, key_id));
                        }
                        ui.end_row();
                    }
                });
            }
            if !said_above {
                open_tools = connect_another_hub(ui, &c);
            }
            // Applied to the settings the page reads, so the key's next request already has this level.
            if let Some((i, access)) = set_level.filter(|(i, _)| *i < c.api_keys.len()) {
                c.api_keys[i].access = access;
                changed = true;
            }
            if let Some(i) = revoke.filter(|i| *i < c.api_keys.len()) {
                let revoked = c.api_keys.remove(i);
                ui.data_mut(|d| {
                    d.remove::<egui::Id>(ask_id);
                    if d.get_temp::<egui::Id>(new_id) == Some(egui::Id::unique(&revoked.key)) {
                        d.remove::<egui::Id>(new_id);
                    }
                });
                changed = true;
            }
        });
        section(ui, "Live settings address", "The game fetches live settings and admin lists from this port on this PC. Running servers use the old port until they restart.", |ui| {
            ui.horizontal(|ui| {
                ui.label("Port");
                changed |= port_box(ui, &mut c.dynamic_port, live_port, &running, &mut self.web_drafts.live, "Live settings port");
            });
            refused_note(ui, self.web_drafts.live.refused, "live settings page", &running);
            if c.dynamic_port == c.web_port {
                banner(ui, WARN, "This is the same port as the web page, so only one of them can work.", None);
            }
            if let Some(warning) = console_on_page(&c, crate::checks::Page::LiveSettings) {
                banner(ui, WARN, &warning, None);
            }
        });
        drop(c);
        if changed {
            self.app_touched();
        }
        if open_tools {
            self.open_cli_tab();
        }
    }

    /// Bringing settings and servers over from other server managers.
    fn import_tab(&mut self, ui: &mut Ui) {
        if self.on_client() {
            self.client_import_tab(ui);
            return;
        }
        let progress = self.engine.import_progress();
        if let Some(progress) = progress {
            ui.horizontal(|ui| {
                busy(ui);
                ui.label(progress);
            });
        }
        let choice = egui::Id::unique("import-manager-choice");
        let (mut ark, mut servers) = ui.ctx().data(|d| d.get_temp::<(bool, bool)>(choice)).unwrap_or((true, true));
        section(
            ui,
            "Switch from another server manager",
            "Close the old manager first. You’ll review the changes before importing. Servers stay in their current folders.",
            |ui| {
                ui.horizontal_wrapped(|ui| {
                    if chip(ui, ark, "ArkASM") {
                        ark = true;
                    }
                    if chip(ui, !ark, "ASADedicatedManager") {
                        ark = false;
                    }
                });
                ui.add_space(6.0);
                if ark {
                    ui.label("Choose Arkasm.db, an Arkasm-*.db backup or MasterSettings.config. Matching app settings and scheduled messages will be replaced.");
                    tick(ui, &mut servers, "Also add servers from ArkASM’s servers folder");
                } else {
                    ui.label("Choose the folder containing profils.json. We’ll check its servers, the web port and the first available Discord bot. Network access stays unchanged.");
                }
                if ark && crate::arkasm_db::LOOKED_FOR_HERE {
                    if asked_later(ui, "arkasm-open", std::time::Duration::from_secs(2), || crate::arkasm_db::is_open) == Some(true) {
                        banner(ui, WARN, "ArkASM is open. Close it before importing, so its settings are fully saved and it doesn't also run your servers.", None);
                    }
                    let task = crate::arkasm_db::opens_with_windows();
                    if task.is_none() {
                        // Drawn again soon, as the first answer is on its way.
                        ui.ctx().request_repaint_after(no_faster(std::time::Duration::from_millis(250)));
                    }
                    if task == Some(true)
                        && banner(
                            ui,
                            WARN,
                            "ArkASM starts with Windows, so after a restart it would run your servers alongside this app.",
                            Some("Stop ArkASM starting with Windows"),
                        )
                    {
                        let engine = self.engine.clone();
                        std::thread::spawn(move || {
                            if crate::arkasm_db::stop_opening_with_windows() {
                                engine.toast("ArkASM no longer starts with Windows.");
                            } else {
                                engine.toast_error("Windows didn't allow that. Open this app as administrator, or untick Run on startup in ArkASM's preferences.");
                            }
                        });
                    }
                }
                ui.add_enabled_ui(progress.is_none(), |ui| {
                    ui.horizontal_wrapped(|ui| {
                        let find = if ark {
                            "Find ArkASM on this PC"
                        } else {
                            "Find ASADedicatedManager on this PC"
                        };
                        if crate::arkasm_db::LOOKED_FOR_HERE && primary(ui, find).clicked() {
                            review_import(
                                ui.ctx(),
                                if ark {
                                    ManagerImport::ArkAsm { path: None, servers }
                                } else {
                                    ManagerImport::AsaDedicatedManager(None)
                                },
                            );
                        }
                        if ark {
                            if ui.button("Choose ArkASM file…").clicked() {
                                start_pick(
                                    ui.ctx(),
                                    if servers { "arkasm-db" } else { "arkasm-settings" },
                                    Box::new(|| arkasm_picker().pick_file()),
                                );
                            }
                            if crate::arkasm_db::LOOKED_FOR_HERE
                                && icon_button(ui, icon::FOLDER, "Open ArkASM folder", Look::Plain).clicked()
                            {
                                match crate::arkasm_db::home() {
                                    Some(home) => self.open_folder(&home.to_string_lossy()),
                                    None => self.engine.toast("ArkASM’s folder wasn’t found on this PC."),
                                }
                            }
                        } else if ui.button("Choose ASADedicatedManager folder…").clicked() {
                            start_pick(
                                ui.ctx(),
                                "asadm-folder",
                                Box::new(|| picker().set_title("Choose the folder containing profils.json").pick_folder()),
                            );
                        }
                    });
                });
            },
        );
        ui.ctx().data_mut(|d| d.insert_temp(choice, (ark, servers)));
        section(ui, "Only need one server or a game settings file?", "", |ui| {
            if ui
                .add_enabled(
                    progress.is_none() && self.wizard.is_none(),
                    egui::Button::new("Use a server already on this PC"),
                )
                .on_disabled_hover_text("Finish the current import first")
                .clicked()
            {
                self.wizard = Some(super::wizard::Wizard::existing());
            }
            ui.label("For Game.ini or GameUserSettings.ini, open that server’s Game settings and choose Copy and import.");
        });
    }

    /// Runs an import whose file was chosen, whichever page is open by the time the picker closes.
    pub(super) fn finish_import_picks(&mut self, ctx: &egui::Context) {
        if let Some(path) = finished_pick(ctx, "arkasm-settings") {
            review_import(
                ctx,
                ManagerImport::ArkAsm {
                    path: Some(path),
                    servers: false,
                },
            );
        }
        if let Some(path) = finished_pick(ctx, "asadm-folder") {
            review_import(ctx, ManagerImport::AsaDedicatedManager(Some(path)));
        }
        if let Some(path) = finished_pick(ctx, "arkasm-db") {
            review_import(
                ctx,
                ManagerImport::ArkAsm {
                    path: Some(path),
                    servers: true,
                },
            );
        }
        let running = egui::Id::unique("manager-import-submitted");
        if ctx.data(|d| d.get_temp::<bool>(running)).unwrap_or(false) {
            if self.engine.import_progress().is_some() {
                ctx.request_repaint_after(no_faster(std::time::Duration::from_millis(100)));
            } else {
                self.text_drafts.clear();
                ctx.data_mut(|d| d.remove::<bool>(running));
            }
        }
        let id = egui::Id::unique("manager-import-review");
        let Some((at, request)) = ctx.data(|d| d.get_temp::<ImportReview>(id)) else {
            return;
        };
        if self.dialog.is_some() {
            return;
        }
        let mut submit = None;
        let shown = modal(ctx, "manager-import-preview", |ui| {
            ui.set_width(560.0_f32.min((ctx.content_rect().width() - 80.0).max(180.0)));
            let close = closable_title(ui, "Review import");
            match asked_later(ui, at, std::time::Duration::MAX, || {
                let (engine, request) = (self.engine.clone(), request.clone());
                move || engine.preview_manager_import(&request)
            }) {
                None => {
                    busy(ui);
                }
                Some(Err(error)) => {
                    ui.colored_label(WARN, error);
                }
                Some(Ok(preview)) => {
                    ui.strong(preview.settings);
                    ui.label("Current app settings will be saved in settings history. Existing servers stay unchanged.");
                    ui.label(format!("{} servers to add", preview.servers.len()));
                    egui::ScrollArea::vertical()
                        .max_height((ctx.content_rect().height() - 310.0).max(100.0))
                        .show(ui, |ui| {
                            for line in &preview.details {
                                ui.label(line);
                            }
                            for path in &preview.unmapped {
                                ui.colored_label(WARN, format!("Skipped until mapped: {path}"));
                            }
                        });
                    if !preview.servers.is_empty() {
                        ui.label("Only selected mods are enabled. Check maps and launch options before starting.");
                    }
                    let confirmed = if preview.custom_backups {
                        let key = id.with(("trust-import-backups", at, preview.fingerprint));
                        let mut trust = ui.ctx().data(|d| d.get_temp::<bool>(key)).unwrap_or_default();
                        tick(ui, &mut trust, "I trust the backup locations shown above");
                        ui.ctx().data_mut(|d| d.insert_temp(key, trust));
                        trust
                    } else {
                        true
                    };
                    let label = if preview.servers.is_empty() {
                        "Import app settings only"
                    } else {
                        "Import servers and settings"
                    };
                    if ui.add_enabled_ui(confirmed, |ui| primary(ui, label)).inner.clicked() {
                        submit = Some(preview.fingerprint);
                    }
                }
            }
            ui.button("Cancel").clicked() || close
        });
        if shown.inner || shown.should_close() {
            ctx.data_mut(|d| d.remove::<ImportReview>(id));
            return;
        }
        if submit.is_some() {
            match self.engine.start_manager_import_reported(request, submit, None) {
                Ok(_) => {
                    ctx.data_mut(|d| d.insert_temp(running, true));
                    ctx.request_repaint();
                }
                Err(error) => self.engine.toast_error(error),
            }
            ctx.data_mut(|d| d.remove::<ImportReview>(id));
        }
    }

    fn tools_tab(&mut self, ui: &mut Ui) {
        if self.on_client() {
            self.client_tools_tab(ui);
            return;
        }
        if self.offsite.tools_open {
            if icon_button(ui, icon::CHEVRON_LEFT, "Back to tools", Look::Plain).clicked() {
                self.offsite.tools_open = false;
                ui.scroll_to_cursor(Some(egui::Align::Min));
            }
            self.offsite.show(ui, &self.engine.offsite, None);
            if matches!(self.offsite.handoff.take(), Some(super::offsite::Handoff::Settings)) {
                self.dialog = Some(super::dialogs::Dialog::settings_history());
            }
            return;
        }
        let (cache, data) = (self.engine.config().update_cache(), crate::config::data_dir());
        section(
            ui,
            "Shared download",
            "Servers update from this one copy, so the game only downloads once.",
            |ui| {
                ui.label(self.engine.cache_status());
                let path = cache.to_string_lossy();
                let label = ui.add(egui::Label::new(RichText::new(path.as_ref()).color(MUTED)).truncate());
                cut_hover(ui, label, &path, egui::TextStyle::Body.resolve(ui.style()));
                let busy = self.engine.cache_working();
                let present = known_on_disk(ui, &cache, Entry::Folder);
                ui.horizontal_wrapped(|ui| {
                    if ui
                        .add_enabled(!busy, egui::Button::new("Check shared files"))
                        .on_disabled_hover_text("A check or download is already running")
                        .clicked()
                    {
                        self.engine.validate_cache();
                    }
                    if busy
                        && ui
                            .button("Stop")
                            .on_hover_text("Stops the check or download under way. Steam carries on from there next time.")
                            .clicked()
                    {
                        self.engine.stop_cache_work();
                    }
                    if icon_button(ui, icon::COPY, "Copy folder path", Look::Plain).clicked() {
                        ui.ctx().copy_text(path.to_string());
                        self.engine.toast("Folder path copied");
                    }
                    if ui
                        .add_enabled(present == Some(true), egui::Button::new("Open folder"))
                        .on_disabled_hover_text("The shared download folder is not available yet")
                        .clicked()
                    {
                        self.open_folder(&path);
                    }
                    if danger_if(ui, !busy && present == Some(true), "Delete shared download")
                        .on_disabled_hover_text(if busy {
                            "Stop the check or download first"
                        } else if present.is_none() {
                            "Checking for the shared download folder"
                        } else {
                            "No shared download folder to delete"
                        })
                        .on_hover_text("Frees space. It downloads again next time.")
                        .clicked()
                    {
                        self.dialog = Some(super::dialogs::Dialog::DeleteCache);
                    }
                });
            },
        );
        section(ui, "Network", "", |ui| {
            let hide = self.engine.config().hide_public_ip;
            let address = self.engine.public_ip_shown();
            let ip = address.as_ref().map_or_else(
                || "Not known yet".to_string(),
                |(ip, sure)| {
                    crate::net::shown_ip(ip, hide)
                        + if *sure {
                            ""
                        } else {
                            " (not confirmed, only one lookup service answered)"
                        }
                },
            );
            ui.horizontal_wrapped(|ui| {
                ui.label(format!("Public address: {ip}"));
                if icon_button(ui, icon::REFRESH, "Refresh address", Look::Plain).clicked() {
                    *lock(&self.engine.next_ip_check) = None;
                    self.engine.toast("Checking your public address");
                }
                if !hide {
                    if let Some((ip, true)) = &address {
                        if icon_button(ui, icon::COPY, "Copy address", Look::Plain).clicked() {
                            ui.ctx().copy_text(ip.to_string());
                            self.engine.toast("Public address copied");
                        }
                    }
                }
                self.address_switch_button(ui);
            });
        });
        section(
            ui,
            "Earlier settings",
            "Copies of this app's settings are kept for at least 3 days, in case a change goes wrong.",
            |ui| {
                if ui.button("Go back to earlier settings...").clicked() {
                    self.dialog = Some(super::dialogs::Dialog::settings_history());
                }
                if icon_button(ui, icon::HOSTS, "Remote copies", Look::Plain)
                    .on_hover_text("Upload Hub settings and server profiles, or manage remote backups")
                    .clicked()
                {
                    self.offsite.open_tools();
                    ui.ctx().request_repaint();
                }
            },
        );
        section(
            ui,
            "Settings that may repeat",
            "Remove duplicate lines leaves these alone. One per line.",
            |ui| {
                let mut c = self.engine.config();
                let text = self
                    .text_drafts
                    .entry("repeatable".to_string())
                    .or_insert_with(|| c.repeatable_settings.join("\n"));
                let box_resp = ui.add(
                    egui::TextEdit::multiline(text)
                        .code_editor()
                        .desired_rows(5)
                        .desired_width(f32::INFINITY),
                );
                if box_resp.changed() {
                    c.repeatable_settings = text.lines().map(str::trim).filter(|l| !l.is_empty()).map(str::to_string).collect();
                    drop(c);
                    self.touched();
                } else if !box_resp.has_focus() {
                    let parsed: Vec<&str> = text.lines().map(str::trim).filter(|l| !l.is_empty()).collect();
                    if parsed.len() != c.repeatable_settings.len() || parsed.iter().zip(&c.repeatable_settings).any(|(a, b)| *a != b) {
                        *text = c.repeatable_settings.join("\n");
                    }
                }
            },
        );
        section(ui, "About", "", |ui| {
            ui.label(format!("Ark Server Hub {}", env!("CARGO_PKG_VERSION")));
            ui.label(
                RichText::new(format!(
                    "Running as administrator: {}",
                    if crate::process::is_elevated() { "yes" } else { "no" }
                ))
                .color(MUTED),
            );
            ui.horizontal(|ui| {
                if icon_button(ui, icon::FOLDER, "Open app folder", Look::Plain).clicked() {
                    self.open_folder(&data.to_string_lossy());
                }
                if ui.button("Open logs folder").clicked() {
                    self.open_folder(&data.join("Logs").to_string_lossy());
                }
            });
        });
    }

    fn hooks_tab(&mut self, ui: &mut Ui) {
        let mut changed = false;
        let mut removed = None;
        // On a host's screens a link is kept by the host and never shown here, so it is tested there.
        let on_client = self.on_client();
        let can_test = self.client_why("linkTest").is_none();
        let unsaved_links = self
            .client
            .as_ref()
            .is_some_and(|link| lock(&link.session.view).draft(APP_SETTINGS, "app", "hooks").is_some());
        let mut test_on_host: Option<String> = None;
        let mut c = self.engine.config();
        section(
            ui,
            "Saved webhook links",
            "Name a link, paste its webhook URL and send a test. Then choose it on a server’s Alerts page.",
            |ui| {
                let mut remove_link = None;
                let mut unset = None;
                let focus = ui.make_persistent_id("new-hook-name");
                let added = ui.data_mut(|d| d.remove_temp::<usize>(focus));
                let mut names = std::collections::HashSet::new();
                let proposed: Vec<String> = c
                    .hooks
                    .iter()
                    .enumerate()
                    .map(|(i, hook)| {
                        super::name_edits::proposed_name(&self.name_edits, &super::name_edits::NameTarget::Hook(i), &hook.name).to_string()
                    })
                    .collect();
                for (i, hook) in c.hooks.iter_mut().enumerate() {
                    let row_id = ui.make_persistent_id(("hook-row", i));
                    ui.scope_builder(egui::UiBuilder::new().scope_id(row_id), |ui| {
                        let mut duplicate = false;
                        ui.horizontal_wrapped(|ui| {
                            let target = super::name_edits::NameTarget::Hook(i);
                            let name_width = (ui.available_width() - 480.0).clamp(160.0, 240.0);
                            let field = super::name_edits::editor(ui, &mut self.name_edits, target.clone(), &hook.name, name_width);
                            if added == Some(i) {
                                field.request_focus();
                                field.scroll_to_me(None);
                            }
                            let name = super::name_edits::proposed_name(&self.name_edits, &target, &hook.name).to_string();
                            duplicate = repeated_hook_name(&mut names, &name);
                            let conflicts = !name.trim().is_empty()
                                && proposed
                                    .iter()
                                    .enumerate()
                                    .any(|(j, other)| j != i && crate::webhooks::same_hook_name(other, &name));
                            // Hidden, as the link lets anyone post to the channel: a screenshot or a stream would give it away.
                            let who = if name.trim().is_empty() {
                                format!("link {}", i + 1)
                            } else {
                                name.clone()
                            };
                            let label = format!("Webhook link for {who}");
                            if let Some(state) = crate::host::api::app_settings::mirror::kept_link_state(&hook.url) {
                                let hint = if state == "set" { "Saved on host" } else { "Unreadable on host" };
                                let mut replacement = String::new();
                                if password_hinted(ui, &mut replacement, hint, &label).changed() && !replacement.trim().is_empty() {
                                    hook.url = replacement;
                                    changed = true;
                                }
                            } else {
                                changed |= password_hinted(ui, &mut hook.url, "Link", &label).changed();
                            }
                            let unreadable = crate::host::api::app_settings::mirror::kept_link_state(&hook.url) == Some("unreadable");
                            let usable = !name.trim().is_empty() && !hook.url.trim().is_empty() && !unreadable;
                            let reason = if duplicate || conflicts {
                                "Give this link a unique name first"
                            } else if unreadable {
                                "The host can't read this link. Paste a replacement and save it to the host."
                            } else {
                                "Needs a name and a link"
                            };
                            let fill = ui
                                .add_enabled(!on_client && usable && !duplicate && !conflicts, egui::Button::new("Use for unset alerts"))
                                .on_hover_text("Sends alerts here on servers with no link of their own")
                                .on_disabled_hover_text(if on_client { "Assign links on each server's Alerts page, or apply to all on the host." } else { reason });
                            if fill.clicked() {
                                unset = Some(name.clone());
                            }
                            let saved = !on_client || (!unsaved_links && name == hook.name
                                && crate::host::api::app_settings::mirror::saved_link(&hook.url, i));
                            let test_hint = if !can_test { "Testing links is unavailable on this host" }
                                else if usable && !saved { "Save your alert links to the host before testing" }
                                else { reason };
                            if ui
                                .add_enabled(usable && can_test && saved && !(on_client && (duplicate || conflicts)), egui::Button::new("Test"))
                                .on_disabled_hover_text(test_hint)
                                .clicked()
                                && {
                                    if on_client {
                                        test_on_host = Some(name.clone());
                                    }
                                    !on_client
                                }
                            {
                                let (engine, url) = (self.engine.clone(), hook.url.clone());
                                std::thread::spawn(move || {
                                    let sent = crate::webhooks::test(&url, &name);
                                    engine.toast(sent.map_or_else(
                                        |e| format!("The test failed: {e}"),
                                        |()| "Test sent. Check your channel.".to_string(),
                                    ));
                                });
                            }
                            if remove_button(ui, (i, &who)) {
                                remove_link = Some(i);
                            }
                        });
                        if duplicate {
                            ui.colored_label(
                                WARN,
                                "An earlier link has this name. Give this link a unique name so alerts reach the right channel.",
                            );
                        }
                        if on_client && unsaved_links && hook.url.trim().is_empty() {
                            ui.colored_label(WARN, "Saving a blank URL removes any address the host has stored for this link.");
                        }
                        if !on_client && crate::webhooks::paused(&hook.url) {
                            ui.label(RichText::new("Alerts to this link are paused for a few minutes because it couldn't be reached. Test it to start them again now.").color(WARN));
                        }
                    });
                }
                if let Some(name) = unset {
                    let count = fill_unset_alerts(&mut c, &name);
                    self.engine.toast(format!("{name} now takes {}", plural(count, "alert")));
                    changed = true;
                }
                if let Some(i) = remove_link {
                    // On a host's screens the removal is a draft until it is saved to the host.
                    if on_client {
                        removed = Some(i);
                    } else {
                        self.dialog = Some(super::dialogs::Dialog::RemoveHook(i));
                    }
                }
                let look = if c.hooks.is_empty() { Look::Primary } else { Look::Plain };
                if ui.add(styled("Add a link", look)).clicked() {
                    ui.data_mut(|d| d.insert_temp(focus, c.hooks.len()));
                    c.hooks.push(NamedHook::default());
                    changed = true;
                }
            },
        );
        drop(c);
        if let Some(name) = test_on_host {
            self.client_send(None, super::client::pages::Built::link_test(&name));
        }
        if let Some(at) = removed {
            self.remove_hook(at);
        }
        if changed {
            self.app_touched();
        }
    }

    /// A web password or a port typed and left without its box losing focus (the tab or page was changed) is taken
    /// once the tab isn't shown, if the page can use it, and a password it can't send is said so. Called every frame.
    pub(super) fn settle_web_tab(&mut self) {
        if self.view != super::View::AppSettings || self.tab != WEB_TAB {
            self.settle_web_drafts(true);
        }
    }

    /// Commit pending input when leaving the tab or closing with a field still focused.
    pub(super) fn settle_web_drafts(&mut self, say: bool) {
        if let Some(draft) = self.web_drafts.password.take() {
            // Blanking a write-only host field cancels a staged replacement.
            let cancel_replacement = self.on_client() && draft.is_empty();
            let mut c = self.engine.config();
            match password_step(false, false, &draft, &c.web_password) {
                // Leaving or closing is not a decision: a password that would keep the page from opening at the
                // next unattended start (none, or too short with the network on) is not taken, and a click away is.
                PasswordStep::Take if !cancel_replacement && !keeps_page_open(&draft, c.web_lan) => {
                    drop(c);
                    let why = "it is empty or too short for the network, so the page would not open at the next start";
                    if say {
                        self.engine.toast(format!(
                            "The web password you typed was not used, so the old one still works: {why}"
                        ));
                    } else {
                        crate::engine::write_app_log("app", &format!("The web password typed when the app closed was not used: {why}."));
                    }
                }
                PasswordStep::Take => {
                    c.web_password = draft;
                    drop(c);
                    self.app_touched();
                }
                PasswordStep::Hold => {
                    drop(c);
                    let why = crate::web::unsendable_password(&draft).unwrap_or("it can't be used");
                    if say {
                        self.engine.toast(format!(
                            "The web password you typed was not used, so the old one still works: {why}"
                        ));
                    }
                }
                PasswordStep::Same | PasswordStep::Cancel => {}
            }
        }
        for live in [false, true] {
            let field = if live {
                &mut self.web_drafts.live
            } else {
                &mut self.web_drafts.web
            };
            let Some(draft) = field.typed.take() else { continue };
            // Asked before the settings are locked, as it takes the live state.
            let running = self.engine.running_ports();
            let mut c = self.engine.config();
            let port = if live { &mut c.dynamic_port } else { &mut c.web_port };
            let taken = page_port_move(*port, draft, &running);
            field.refused = (taken != draft).then_some(draft);
            let moved = taken != *port;
            *port = taken;
            drop(c);
            if moved {
                self.app_touched();
            }
        }
    }

    pub(super) fn remove_hook(&mut self, at: usize) {
        // Rows below this one move up, and would show the Show state of the one that went.
        hide_passwords();
        {
            let mut c = self.engine.config();
            if at >= c.hooks.len() {
                return;
            }
            let gone = c.hooks.remove(at).name;
            // Even if a later link shares the name, the rules were this one's and must not slide to its audience.
            switch_off_hook_alerts(&mut c, at, &gone);
        }
        self.touched();
    }

    fn remote_tab(&mut self, ui: &mut Ui) {
        self.remote.poll_reply();
        let mut changed = false;
        let mut c = self.engine.config();
        section(
            ui,
            "RCON connections",
            "RCON sends the admin password and commands without encryption. Use localhost, a VPN or an encrypted tunnel. Keep the RCON port off the public internet.",
            |ui| {
                let mut remove = None;
                let focus = ui.make_persistent_id("new-rcon-name");
                let added = ui.data_mut(|d| d.remove_temp::<usize>(focus));
                for (i, profile) in c.rcon_profiles.iter_mut().enumerate() {
                    let row_id = ui.make_persistent_id(("rcon-profile", i));
                    ui.scope_builder(egui::UiBuilder::new().scope_id(row_id), |ui| {
                        entry_row(ui, |ui| {
                            let name_width = (ui.available_width() - 520.0).clamp(150.0, 220.0);
                            ui.horizontal_wrapped(|ui| {
                                let field = ui.add(
                                    egui::TextEdit::singleline(&mut profile.name)
                                        .hint_text("Name")
                                        .desired_width(name_width),
                                );
                                if added == Some(i) {
                                    field.request_focus();
                                    field.scroll_to_me(None);
                                }
                                changed |= spoken(field, &format!("RCON connection {} name", i + 1)).changed();
                                let address = ui.add(
                                    egui::TextEdit::singleline(&mut profile.host)
                                        .hint_text("Address")
                                        .desired_width(170.0),
                                );
                                changed |= spoken(address, &format!("RCON connection {} address", i + 1)).changed();
                                ui.label("Port");
                                let port = number(ui, amount(&mut profile.port).range(1..=65535));
                                changed |= spoken(port, &format!("RCON connection {} port", i + 1)).changed();
                                if profile.port == 0 {
                                    ui.label(RichText::new("Port 0 can't be reached").color(WARN));
                                }
                                let who = if profile.name.trim().is_empty() {
                                    format!("server {}", i + 1)
                                } else {
                                    profile.name.clone()
                                };
                                ui.push_id("password", |ui| {
                                    changed |= password_hinted(ui, &mut profile.password, "Password", &format!("Password for {who}")).changed();
                                });
                                if remove_button(ui, ("server", i, &profile.name, &profile.host, profile.port)) {
                                    remove = Some(i);
                                }
                            });
                        });
                    });
                }
                if let Some(i) = remove {
                    c.rcon_profiles.remove(i);
                    hide_passwords();
                    if self.remote.selected > i {
                        self.remote.selected -= 1;
                    } else if self.remote.selected == i && !self.remote.command.trim().is_empty() {
                        // Keep the typed command, but never redirect it to whichever server moves up.
                        self.remote.choose_destination = true;
                    }
                    self.remote.selected = self.remote.selected.min(c.rcon_profiles.len().saturating_sub(1));
                    changed = true;
                }
                let look = if c.rcon_profiles.is_empty() { Look::Primary } else { Look::Plain };
                if ui.add(styled("Add RCON connection", look)).clicked() {
                    ui.data_mut(|d| d.insert_temp(focus, c.rcon_profiles.len()));
                    c.rcon_profiles.push(RconProfile {
                        port: 27020,
                        ..RconProfile::default()
                    });
                    changed = true;
                }
            },
        );
        section(ui, "Saved commands", "Shown as buttons on every server's console.", |ui| {
            let (mut remove, mut swap) = (None, None);
            let count = c.rcon_commands.len();
            for i in 0..count {
                ui.horizontal_wrapped(|ui| {
                    let field = ui.add(egui::TextEdit::singleline(&mut c.rcon_commands[i]).desired_width(320.0));
                    changed |= spoken(field, &format!("Saved command {}", i + 1)).changed();
                    if ui.add_enabled(i > 0, egui::Button::new("Up")).clicked() {
                        swap = Some((i, i - 1));
                    }
                    if ui.add_enabled(i + 1 < count, egui::Button::new("Down")).clicked() {
                        swap = Some((i, i + 1));
                    }
                    if remove_button(ui, ("command", i, &c.rcon_commands[i])) {
                        remove = Some(i);
                    }
                });
            }
            if let Some((a, b)) = swap {
                c.rcon_commands.swap(a, b);
                changed = true;
            }
            if let Some(i) = remove {
                c.rcon_commands.remove(i);
                changed = true;
            }
            ui.horizontal(|ui| {
                let input = ui.add(
                    egui::TextEdit::singleline(&mut self.remote.new_command)
                        .hint_text("New command")
                        .desired_width(280.0),
                );
                let enter = input.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                let valid = !self.remote.new_command.trim().is_empty();
                let save = ui
                    .add_enabled(valid, egui::Button::new("Save"))
                    .on_disabled_hover_text("Enter a command first");
                if (save.clicked() || enter) && valid {
                    c.rcon_commands.push(std::mem::take(&mut self.remote.new_command));
                    changed = true;
                }
                if enter {
                    input.request_focus();
                }
            });
        });
        if !c.rcon_profiles.is_empty() {
            self.remote.selected = self.remote.selected.min(c.rcon_profiles.len() - 1);
            section(ui, "Send a command", "", |ui| {
                let name = |i: usize| {
                    let name = c.rcon_profiles[i].name.trim();
                    if name.is_empty() {
                        format!("Server {}", i + 1)
                    } else {
                        name.to_owned()
                    }
                };
                ui.horizontal_wrapped(|ui| {
                    ui.label("Send to");
                    let destination = egui::ComboBox::from_id_salt("remote-server")
                        .width(210.0)
                        .truncate()
                        .selected_text(if self.remote.choose_destination {
                            "Choose a connection".into()
                        } else {
                            name(self.remote.selected)
                        })
                        .show_ui(ui, |ui| {
                            for (i, profile) in c.rcon_profiles.iter().enumerate() {
                                let label = if profile.host.trim().is_empty() {
                                    name(i)
                                } else {
                                    format!("{}  {}:{}", name(i), profile.host.trim(), profile.port)
                                };
                                if ui
                                    .selectable_label(!self.remote.choose_destination && self.remote.selected == i, label)
                                    .clicked()
                                {
                                    self.remote.selected = i;
                                    self.remote.choose_destination = false;
                                }
                            }
                        });
                    spoken(destination.response, "Send to RCON connection");
                    egui::ComboBox::from_id_salt("remote-saved")
                        .width(170.0)
                        .selected_text("Saved commands")
                        .show_ui(ui, |ui| {
                            if c.rcon_commands.is_empty() {
                                ui.colored_label(MUTED, "Save a command above first");
                            }
                            for command in &c.rcon_commands {
                                if ui.selectable_label(false, command).clicked() {
                                    self.remote.command.clone_from(command);
                                }
                            }
                        });
                });
                let profile = &c.rcon_profiles[self.remote.selected];
                if self.remote.choose_destination {
                    ui.colored_label(WARN, "The selected connection was removed. Choose a destination before sending.");
                } else if !profile.host.trim().is_empty() {
                    ui.colored_label(MUTED, format!("Destination  {}:{}", profile.host.trim(), profile.port));
                }
                ui.horizontal_wrapped(|ui| {
                    let input = ui.add(
                        egui::TextEdit::singleline(&mut self.remote.command)
                            .hint_text("Command")
                            .desired_width((ui.available_width() - 200.0).max(160.0)),
                    );
                    let enter = input.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                    let waiting = self.remote.reply.is_some();
                    let reason = if waiting {
                        "Waiting for the last reply"
                    } else if self.remote.choose_destination {
                        "Choose a connection first"
                    } else if profile.host.trim().is_empty() || profile.port == 0 {
                        "Enter the server address and port above"
                    } else if self.remote.command.trim().is_empty() {
                        "Enter or choose a command"
                    } else {
                        ""
                    };
                    let send = ActionIcon::Send
                        .button(ui, reason.is_empty(), "Send")
                        .on_disabled_hover_text(reason);
                    if (send.clicked() || enter) && reason.is_empty() {
                        let command = self.remote.command.clone();
                        let target = name(self.remote.selected);
                        let profile = profile.clone();
                        let (tx, rx) = mpsc::channel();
                        let ctx = ui.ctx().clone();
                        let sent = std::thread::Builder::new().name("remote-console".into()).spawn(move || {
                            let reply = remote_reply(|text| send_remote(&profile, text), &command);
                            let _ = tx.send(format!("[{target}] {reply}"));
                            ctx.request_repaint();
                        });
                        match sent {
                            Ok(_) => {
                                let command = std::mem::take(&mut self.remote.command);
                                self.remote.add(format!("[{}] > {command}", name(self.remote.selected)));
                                self.remote.reply = Some(rx);
                            }
                            Err(error) => self.remote.add(format!("Could not send the command: {error}")),
                        }
                    }
                    if enter {
                        input.request_focus();
                    }
                    if ui
                        .add_enabled(!self.remote.output.is_empty(), egui::Button::new("Clear replies"))
                        .clicked()
                    {
                        self.remote.output.clear();
                    }
                    if waiting {
                        super::theme::busy(ui);
                    }
                });
                drop(c);
                letters_note(ui, &[self.remote.command.as_str()]);
                if self.remote.output.is_empty() {
                    ui.label(
                        RichText::new("Replies show here. Pick a server, type a command such as ListPlayers and press Enter.").color(MUTED),
                    );
                } else {
                    egui::ScrollArea::vertical()
                        .id_salt("remote-replies")
                        .max_height(240.0)
                        .stick_to_bottom(true)
                        .show(ui, |ui| {
                            for line in &self.remote.output {
                                ui.label(RichText::new(line).monospace());
                            }
                        });
                }
            });
        } else {
            drop(c);
        }
        if changed && !self.on_client() {
            self.touched();
        }
    }

    pub(super) fn open_general_section(&mut self, ctx: &egui::Context, section: &'static str) {
        self.view = super::View::AppSettings;
        self.tab = 0;
        ctx.data_mut(|d| d.insert_temp(screen_id("help-section"), SectionJump(section)));
    }

    pub(super) fn app_settings(&mut self, ui: &mut Ui) {
        let help_jump = screen_id("help-section");
        ui.label(RichText::new("App settings").heading().strong());
        let hint = match self.tab {
            super::log_viewer::LOG_TAB if self.on_client() => "Log files and filtering are available on the host computer.",
            super::log_viewer::LOG_TAB => "Filter the log by text, level or source. Scroll sideways to read long lines.",
            HELP_TAB => "Find a task, setting or symptom. Open a guide for steps and shortcuts.",
            REMOTE_TAB if self.on_client() => "Connections run from this PC. Profiles and commands here last for this host session.",
            IMPORT_TAB | 5 if self.on_client() => "These actions run on the connected host.",
            // The page itself says that they are being read, or that they can't be.
            _ if !self.client_app_settings_in() => "",
            _ if self.on_client() && self.client_why("appSettingsEdit").is_some() => "Host settings are read-only.",
            _ if self.on_client() => "Save changes to the connected host when you’re ready.",
            IMPORT_TAB => "Choose a manager to import from, or add one existing installation below.",
            5 if self.offsite.tools_open => "Manage uploads on this computer or decrypt a downloaded backup.",
            5 => "Check shared files, manage remote copies or recover earlier settings.",
            REMOTE_TAB => "Connect to a server outside this app or save commands for your server consoles.",
            _ => "Changes save automatically.",
        };
        if !hint.is_empty() {
            ui.label(RichText::new(hint).color(MUTED));
        }
        ui.add_space(6.0);
        marked_tabs(ui, &mut self.tab, &TABS, &TAB_ICONS);
        // The log scrolls by itself, and only the lines in view are drawn.
        if self.tab == super::log_viewer::LOG_TAB {
            self.log_viewer_tab(ui);
            return;
        }
        if self.tab == HELP_TAB {
            use super::help::Target;
            let has_servers = !self.engine.config().servers.is_empty();
            if let Some(target) = super::help::show(ui, !self.on_client(), has_servers) {
                match target {
                    Target::Tab(tab) => self.tab = tab,
                    Target::Server(page, tab) => self.open_guide_task(page, tab, target.name()),
                    Target::General(name) => self.open_general_section(ui.ctx(), name),
                }
                ui.ctx().request_repaint();
            }
            return;
        }
        // Keep navigation and independent tools available even on older or restricted hosts.
        if self.tab == 5 && self.offsite.tools_open && !self.on_client() {
            self.tools_tab(ui);
            return;
        }
        let area = egui::ScrollArea::vertical()
            .id_salt(("settings-page", self.tab, self.tab == 5 && self.offsite.tools_open))
            .auto_shrink(false);
        let host_settings = self.on_client() && !matches!(self.tab, REMOTE_TAB | 5 | IMPORT_TAB);
        if host_settings && self.tab == 0 && !self.client_app_settings_in() {
            area.show(ui, |ui| {
                // The other sections are the host's, so a jump to one waits for its settings.
                let jump = SectionJump::take(ui, help_jump, |name| name == "Display");
                self.display_card(ui, jump);
                match self.client_app_settings_refused() {
                    Some(host) => {
                        let why = format!("App settings for {host} can only be opened on that PC.");
                        ui.label(RichText::new(why).color(MUTED));
                    }
                    None => drop(self.client_app_settings_card(ui)),
                }
            });
            return;
        }
        if host_settings && !self.client_app_settings_card(ui) {
            return;
        }
        let read_only = host_settings && self.tab != 0 && self.client_why("appSettingsEdit").is_some();
        area.show(ui, |ui| {
            if read_only {
                ui.disable();
            }
            match self.tab {
                0 => {
                    // Loading or retrying the host settings can take several frames.
                    let jump = SectionJump::take(ui, help_jump, |_| true);
                    self.general_tab(ui, jump);
                }
                BOT_TAB => self.bot_tab(ui),
                WEB_TAB => self.web_tab(ui),
                3 => self.hooks_tab(ui),
                REMOTE_TAB => self.remote_tab(ui),
                5 => self.tools_tab(ui),
                IMPORT_TAB => self.import_tab(ui),
                CLI_TAB => self.cli_tab(ui),
                _ => {}
            }
        });
    }
}

fn review_import(ctx: &egui::Context, request: ManagerImport) {
    ctx.data_mut(|data| data.insert_temp(egui::Id::unique("manager-import-review"), (std::time::Instant::now(), request)));
}

/// The page's tabs, which the `_TAB` numbers are places in (`LOG_TAB` too).
pub(super) const TABS: [&str; 10] = [
    "General",
    "Discord bot",
    "Web page",
    "Alert links",
    "Remote console",
    "Tools",
    "Import",
    "CLI and MCP",
    "Logs",
    "Help",
];
pub(super) const TAB_ICONS: [&str; TABS.len()] = [
    icon::SETTINGS,
    icon::MESSAGES,
    icon::WEB,
    icon::ALERTS,
    icon::CONSOLE,
    icon::TOOLS,
    icon::IMPORT,
    icon::API,
    icon::LOGS,
    icon::HELP,
];
pub(super) const BOT_TAB: usize = 1;
pub(super) const WEB_TAB: usize = 2;
pub(super) const REMOTE_TAB: usize = 4;
pub(super) const IMPORT_TAB: usize = 6;
pub(super) const HELP_TAB: usize = 9;
const HELP_WIDTH: f32 = 720.0;

/// A section of the General tab. Help and quick search open one by its name.
pub(super) struct GeneralSection {
    pub(super) name: &'static str,
    /// What else quick search finds it by.
    pub(super) keywords: &'static str,
    /// Under the Advanced line, not on the first screen.
    advanced: bool,
}

const fn general_section(advanced: bool, name: &'static str, keywords: &'static str) -> GeneralSection {
    GeneralSection { name, keywords, advanced }
}

/// In the order they are drawn.
pub(super) const SECTIONS: [GeneralSection; 18] = [
    general_section(false, "Display", "text size zoom font bigger smaller hide my public ip address"),
    general_section(
        false,
        "Starting with Windows",
        "autostart startup sign in login boot open administrator",
    ),
    general_section(
        false,
        "Server files",
        "install folder steamcmd new servers go in default location path",
    ),
    general_section(false, "App updates", "beta version check test releases"),
    general_section(
        true,
        "Starting servers",
        "memory ram queue parallel one at a time startup load maximum maps start all",
    ),
    general_section(
        true,
        "Stopping servers",
        "countdown reason force stop warn warning players shutdown",
    ),
    general_section(
        true,
        "Restarting servers",
        "one at a time my public ip address changes keep running wait manual",
    ),
    general_section(
        true,
        "Watching servers",
        "not answering lock pages ini same session name warn changed file alerts webhook link",
    ),
    general_section(
        true,
        "Server updates",
        "download cache smart copy check all files validate tries retries mods dev mode start all",
    ),
    general_section(true, "Storage locations", "drive steam cache cluster folder transfers"),
    general_section(true, "Server windows and CPU", "priority show console window minimized"),
    general_section(true, "SteamCMD", "steam program path folder"),
    general_section(true, "Administrator and certificates", "admin elevated always open as check"),
    general_section(true, "Mod search", "curseforge api key"),
    general_section(true, "Epic online lookups", "eos epic lobby custom connection client id secret"),
    general_section(
        true,
        "Server list and title bar",
        "tab names order lock keep window always on top pin",
    ),
    general_section(true, "Editor", "notepad ini program open settings files with"),
    general_section(true, "Creature and item lists", "csv names import a list manage"),
];

/// How long players are warned before what this app does on its own, as Stop options has it.
fn automatic_warning(config: &Config) -> String {
    match config.restart_countdown {
        _ if !config.stop_countdown => "Countdowns are off for stops and game updates.".into(),
        0 => "Players get no warning before automatic restarts and updates.".into(),
        minutes => format!(
            "Players get {} of warning before automatic restarts and updates.",
            plural(crate::schedule::round_countdown(minutes) as usize, "minute")
        ),
    }
}

/// Resolve a one-shot jump while laying out the cards. Their heights change with
/// text size, storage drafts and platform, so cached offsets would go stale.
#[derive(Clone, Copy, Default)]
struct SectionJump(&'static str);

impl SectionJump {
    /// The section asked for, once, if this page has it now. A pop-up keeps the keyboard from what is under it, and
    /// quick search still counts as one for a frame after it closes, so the jump waits until it is gone.
    fn take(ui: &Ui, id: egui::Id, here: impl FnOnce(&str) -> bool) -> Self {
        let asked = ui.data(|d| d.get_temp::<Self>(id)).unwrap_or_default();
        if asked.0.is_empty() || !here(asked.0) {
            return Self::default();
        }
        if ui.memory(|m| m.top_modal_layer().is_some()) {
            ui.ctx().request_repaint_after(no_faster(std::time::Duration::from_millis(100)));
            return Self::default();
        }
        // What has the keyboard gives it up first, as egui passes over it when it is also what the jump is to reach.
        if let Some(held) = ui.memory(|m| m.focused()) {
            ui.memory_mut(|m| m.surrender_focus(held));
            ui.ctx().request_repaint();
            return Self::default();
        }
        ui.data_mut(|d| d.remove::<Self>(id));
        asked
    }

    /// Lists what is under Advanced. The rest is in view already.
    fn picker(ui: &mut Ui, local: bool) -> Self {
        let mut selected = Self::default();
        let picker = egui::ComboBox::from_id_salt("general-section")
            .selected_text("Jump to section")
            .width(202.0)
            .show_ui(ui, |ui| {
                for section in SECTIONS.iter().filter(|s| s.advanced) {
                    if super::help::Target::General(section.name).available(local) && ui.selectable_label(false, section.name).clicked() {
                        selected = Self(section.name);
                    }
                }
            });
        spoken(picker.response, "Jump to section");
        selected
    }

    /// Before a section is drawn: scrolls to it and gives its first control the keyboard when it is the one asked for.
    fn to(self, ui: &mut Ui, name: &str) {
        if self.0 != name {
            return;
        }
        ui.scroll_to_cursor(Some(egui::Align::Min));
        let here = egui::Rect::from_min_size(ui.cursor().min, egui::Vec2::ZERO);
        let before = ui.scope_id().with("jumped-here");
        ui.memory_mut(|m| {
            m.request_focus(before);
            m.move_focus(egui::FocusDirection::Next);
        });
        // Passes the keyboard on to whatever is drawn next, and is gone from the next frame.
        ui.interact(here, before, egui::Sense::focusable_noninteractive());
    }
}

const DISCORD_GUIDE: &str = "Create an application at discord.com/developers, add a bot and copy its token. Paste the token into the Discord bot tab and turn on Connect the bot. When it says Connected, copy the invite link, open it in your browser and pick your Discord server. Then enter that server's ID in the same tab, because the bot ignores every other Discord server.";

/// The port a page may move to: `wanted`, unless a running server has it for its console, as the page would
/// take over that console's address on this PC and the server's commands and safe stop would reach the page.
fn page_port_move(old: u16, wanted: u16, running: &[(bool, u16)]) -> u16 {
    if wanted != old && running.contains(&(true, wanted)) {
        old
    } else {
        wanted
    }
}

/// Whether the web page opens with this password: it has one, and enough of one for the network when that is on.
fn keeps_page_open(password: &str, lan: bool) -> bool {
    !password.is_empty() && (!lan || password.chars().count() >= crate::web::MIN_LAN_PASSWORD)
}

/// What typed text is as a port: a whole number the box then limits to its range (so 70000 is the highest port, not
/// 7000). Anything else, such as the first digit of a longer number, is nothing yet, rather than the nearest port
/// (which a one-digit 9 would make 1024).
fn typed_port(text: &str) -> Option<f64> {
    text.trim().parse::<u64>().ok().filter(|port| *port >= 1024).map(|port| port as f64)
}

/// A port box for a page the app serves. A port a running server uses for its console is refused. What is typed is
/// a draft until the box is let go (or the tab is left, or the app closed), not taken on each key, as typing 27020
/// passes through 2702; Escape drops it; dragging takes each step. `name` is what a screen reader says.
fn port_box(ui: &mut Ui, port: &mut u16, old: u16, running: &[(bool, u16)], field: &mut PortDraft, name: &str) -> bool {
    if ui.input(|i| i.key_pressed(egui::Key::Escape)) {
        field.typed = None;
    }
    let mut shown = field.typed.unwrap_or(*port);
    // Set by the box each time its text is read: whether what is typed now is a port at all.
    let reads = std::cell::Cell::new(None::<bool>);
    let response = number(
        ui,
        amount(&mut shown).range(1024..=65535).custom_parser(|text| {
            let port = typed_port(text);
            reads.set(Some(port.is_some()));
            port
        }),
    );
    ui.ctx().accesskit_node_builder(response.id, |node| node.set_label(name));
    if reads.get() == Some(false) {
        // The text no longer is a port (the number was deleted back to a digit or two), so the draft that an
        // earlier, longer text made no longer stands: leaving the box takes the port as it was.
        shown = *port;
    }
    if response.has_focus() {
        field.typed = (shown != *port).then_some(shown);
        return false;
    }
    field.typed = None;
    if shown == *port {
        return false;
    }
    let wanted = shown;
    *port = page_port_move(old, wanted, running);
    field.refused = (*port != wanted).then_some(wanted);
    *port != old
}

/// Says why a port was refused by `port_box`, while it is the one last tried. Only the number is compared, not
/// the address the console listens on, so it says the number is in use.
fn refused_note(ui: &mut Ui, refused: Option<u16>, page: &str, running: &[(bool, u16)]) {
    if let Some(port) = refused.filter(|port| running.contains(&(true, *port))) {
        banner(ui, WARN, &format!("Port {port} is also the console port of a server that is running, so the {page} stays where it was. Stop that server first, or choose another port."), None);
    }
}

/// What to do with the web password box's text.
#[derive(Debug, PartialEq)]
enum PasswordStep {
    /// Nothing new.
    Same,
    /// Still being typed, or one the page can't send: kept as a draft, and the saved one stays in use.
    Hold,
    /// The box has been let go of and the text can be sent: it becomes the live password.
    Take,
    /// Escape: the text is dropped.
    Cancel,
}

fn password_step(has_focus: bool, escaped: bool, typed: &str, saved: &str) -> PasswordStep {
    if typed == saved {
        PasswordStep::Same
    } else if escaped {
        PasswordStep::Cancel
    } else if has_focus || crate::web::unsendable_password(typed).is_some() {
        PasswordStep::Hold
    } else {
        PasswordStep::Take
    }
}

fn split_ids(text: &str) -> Vec<String> {
    text.split(',')
        .map(|id| id.trim().to_string())
        .filter(|id| !id.is_empty())
        .collect()
}

/// A file picker for ArkASM's settings files, starting in its backups when ArkASM is on this PC.
fn arkasm_picker() -> rfd::FileDialog {
    let dialog = filtered(picker(), &[("ArkASM settings", &["db", "config", "lastgood"])]);
    match crate::arkasm_db::picker_folder() {
        Some(folder) => dialog.set_directory(folder),
        None => dialog,
    }
}

/// The address and connection fingerprint another PC's Hub asks for, or the one thing to do before there are any.
/// Says whether the person asked for the tab that opens servers to it.
fn connect_another_hub(ui: &mut Ui, c: &Config) -> bool {
    ui.add_space(8.0);
    card_title(ui, "Connect another Hub");
    let first = if !c.web_enabled {
        Some("Turn on the web page above to connect another Hub.".to_owned())
    } else if !c.web_lan {
        Some("Turn on Let other devices on my network connect to connect another Hub.".to_owned())
    } else if c.web_password.chars().count() < crate::web::MIN_LAN_PASSWORD {
        Some(format!(
            "Set a password of at least {} characters above first.",
            crate::web::MIN_LAN_PASSWORD
        ))
    } else {
        None
    };
    if let Some(first) = first {
        ui.label(RichText::new(first).color(MUTED));
        return false;
    }
    let Some(fingerprint) = crate::tls::connection_fingerprint() else {
        ui.label(RichText::new("The fingerprint shows here once the page is open.").color(MUTED));
        return false;
    };
    let kept = c.servers.iter().filter(|server| !crate::ipc::controls(server)).count();
    let open_tools = kept > 0
        && banner(
            ui,
            WARN,
            &format!(
                "{kept} of {} can't be fully managed from another Hub yet. In CLI and MCP, set each server you want to manage there to Control.",
                plural(c.servers.len(), "server")
            ),
            Some("Open CLI and MCP"),
        );
    // Finding them can wait on the network.
    let addresses = asked_later(ui, "own-addresses", std::time::Duration::from_secs(60), || {
        crate::net::server_addresses
    });
    let addresses = addresses.map(|found| private_addresses(&found, c.web_port));
    form(ui, "connect-another-hub", |ui| {
        field(ui, "Address", "", |ui| {
            ui.vertical(|ui| match addresses.as_deref() {
                None => drop(ui.label(RichText::new("Looking for this PC's network address").color(MUTED))),
                Some([]) => drop(ui.label(format!("Use this PC's network address and port {}.", c.web_port))),
                Some(addresses) => {
                    for address in addresses {
                        ui.horizontal(|ui| {
                            ui.label(RichText::new(address).monospace());
                            let name = if addresses.len() == 1 {
                                "Copy address for another Hub".to_owned()
                            } else {
                                format!("Copy address {address} for another Hub")
                            };
                            if spoken(icon_button(ui, icon::COPY, "Copy", Look::Plain), &name).clicked() {
                                ui.ctx().copy_text(address.clone());
                            }
                        });
                    }
                }
            });
        });
        field(ui, "Connection fingerprint", "", |ui| {
            ui.horizontal(|ui| {
                ui.label(super::hosts::fingerprint_text(&fingerprint));
                if spoken(icon_button(ui, icon::COPY, "Copy", Look::Plain), "Copy connection fingerprint").clicked() {
                    ui.ctx().copy_text(fingerprint.clone());
                }
            });
        });
    });
    for line in [
        "The other PC shows this fingerprint once, before it sends the key. It must match exactly.",
        "If the other PC can't reach this address, open Windows Security, Firewall & network protection, then Allow an app through firewall. Choose Change settings and tick Ark Server Hub under Private.",
        "Then open Windows Settings, Network & internet, and choose Wi-Fi or Ethernet. Under Network profile type, choose Private network if you trust the devices on it.",
    ] {
        ui.label(RichText::new(line).color(MUTED));
    }
    open_tools
}

/// The web page's address on each of this PC's home or office networks. Never a public one.
fn private_addresses(found: &[String], port: u16) -> Vec<String> {
    found
        .iter()
        .filter(|address| address.parse::<std::net::Ipv4Addr>().is_ok_and(|ip| ip.is_private()))
        .take(3)
        .map(|address| format!("https://{address}:{port}"))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn connecting_another_hub_names_the_one_thing_still_to_do() {
        use crate::ui::tests::{draw_headless, TALL};
        let ready = Config {
            web_enabled: true,
            web_lan: true,
            web_password: "correct horse battery".into(),
            ..Config::default()
        };
        let said = |c: &Config| {
            draw_headless(&egui::Context::default(), TALL, vec![], &mut |ui| {
                connect_another_hub(ui, c);
            })
            .text
        };
        for (config, text) in [
            (
                Config {
                    web_enabled: false,
                    ..ready.clone()
                },
                "Turn on the web page above to connect another Hub.",
            ),
            (
                Config {
                    web_lan: false,
                    ..ready.clone()
                },
                "Turn on Let other devices on my network connect to connect another Hub.",
            ),
            (
                Config {
                    web_password: "short".into(),
                    ..ready.clone()
                },
                "Set a password of at least 12 characters above first.",
            ),
        ] {
            let text_shown = said(&config);
            assert!(
                text_shown.contains(text) && !text_shown.contains("Connection fingerprint"),
                "{text_shown}"
            );
        }
        let _ = crate::tls::identity().unwrap();
        let text = said(&ready);
        let fingerprint = crate::tls::connection_fingerprint().unwrap();
        assert!(text.replace(['\n', ' '], "").contains(&fingerprint), "{text}");
        assert!(!text.contains("SPKI") && !text.contains("SHA-256"), "{text}");
    }

    #[test]
    fn connecting_another_hub_counts_the_servers_it_cant_manage_yet_and_opens_where_that_is_set() {
        use crate::ui::tests::{click_named, draw_headless, TALL};
        let server = |tool_access| crate::config::Server {
            tool_access,
            ..Default::default()
        };
        let mut config = Config {
            web_enabled: true,
            web_lan: true,
            web_password: "correct horse battery".into(),
            servers: vec![server(0), server(crate::config::WATCH_ONLY), server(crate::config::CONTROL)],
            ..Config::default()
        };
        let _ = crate::tls::identity().unwrap();
        let ctx = egui::Context::default();
        let mut opened = false;
        let mut draw = |ui: &mut Ui| opened |= connect_another_hub(ui, &config);
        let text = draw_headless(&ctx, TALL, vec![], &mut draw).text;
        assert!(text.contains("2 of 3 servers can't be fully managed"), "{text}");
        for part in [
            "Allow an app through firewall",
            "tick Ark Server Hub under Private",
            "Network profile type",
        ] {
            assert!(text.contains(part), "{part}: {text}");
        }
        click_named(&ctx, TALL, "Open CLI and MCP", &mut draw);
        assert!(opened);
        assert_eq!(config.servers[0].tool_access, 0, "the owner chooses");
        for left in [vec![], vec![server(crate::config::CONTROL)]] {
            config.servers = left;
            let text = draw_headless(&ctx, TALL, vec![], &mut |ui| {
                connect_another_hub(ui, &config);
            })
            .text;
            assert!(!text.contains("fully managed"), "{text}");
        }
    }

    #[test]
    fn only_home_and_office_addresses_are_offered_to_another_hub() {
        let found = [
            "8.8.8.8",
            "192.168.1.20",
            "fe80::1",
            "169.254.3.4",
            "10.0.0.5",
            "172.16.0.9",
            "192.168.2.2",
        ]
        .map(str::to_owned);
        assert_eq!(
            private_addresses(&found, 8766),
            ["https://192.168.1.20:8766", "https://10.0.0.5:8766", "https://172.16.0.9:8766"]
        );
        assert!(private_addresses(&found[..1], 8766).is_empty());
    }

    #[test]
    fn app_update_controls_distinguish_a_one_time_check_from_automatic_checks() {
        use crate::supervise::AppCheckStatus;
        use crate::ui::tests::{click_named, draw_headless, test_app};
        let ctx = egui::Context::default();
        let app = test_app(&ctx);
        let size = egui::vec2(820.0, 500.0);
        let clicks = std::cell::Cell::new(0);
        let mut draw = |ui: &mut Ui| {
            let mut requested = UpdateAction::None;
            app.app_updates(ui, &mut app.engine.config(), &mut requested);
            if matches!(requested, UpdateAction::Check) {
                clicks.set(clicks.get() + 1);
            }
        };
        app.engine.config().update_project.clear();
        let view = click_named(&ctx, size, "Check now", &mut draw);
        assert!(view.text.contains("Automatic checks are off"));
        assert_eq!(clicks.get(), 1);
        assert!(app.engine.config().update_project.is_empty());
        click_named(&ctx, size, "Use official project", &mut draw);
        assert_eq!(app.engine.config().update_project, crate::config::UPDATE_PROJECT);
        app.engine.config().update_test_releases = false;
        lock(&app.engine.app_checks).status = AppCheckStatus::Checked(chrono::Local::now(), None);
        let view = draw_headless(&ctx, size, Vec::new(), &mut draw);
        assert!(view.text.contains("No newer stable release") && view.text.contains("receive betas"));
        click_named(&ctx, size, "Include test releases", &mut draw);
        assert!(app.engine.config().update_test_releases);
        assert!(matches!(lock(&app.engine.app_checks).status, AppCheckStatus::Idle));
        lock(&app.engine.app_checks).status = AppCheckStatus::Checking;
        let view = draw_headless(&ctx, size, Vec::new(), &mut draw);
        assert!(view.named("Check now").unwrap().2);
        lock(&app.engine.app_checks).status = AppCheckStatus::Failed(chrono::Local::now(), "offline".into());
        let view = draw_headless(&ctx, size, Vec::new(), &mut draw);
        assert!(!view.named("Check now").unwrap().2 && view.text.contains("offline"));
        click_named(&ctx, size, "Turn off automatic checks", &mut draw);
        assert!(app.engine.config().update_project.is_empty());
        assert!(matches!(lock(&app.engine.app_checks).status, AppCheckStatus::Idle));
        app.engine.config().update_project = "not a project".into();
        let view = draw_headless(&ctx, size, Vec::new(), &mut draw);
        assert!(view.named("Check now").unwrap().2 && view.text.contains("owner/repository"));
    }

    #[test]
    fn a_page_port_a_server_uses_for_its_console_is_pointed_out() {
        use crate::checks::Page;
        let server = |name: &str, port, rcon_port, extra: &str| crate::config::Server {
            name: name.into(),
            port,
            rcon_port,
            rcon_enabled: false,
            extra_args: extra.into(),
            ..Default::default()
        };
        let servers = vec![
            server("Island", 8766, 27020, ""),
            server("Center", 7778, 8765, ""),
            server("Ragnarok", 7779, 27021, "?RCONPort=9000"),
            server("Valguero", 7780, 9001, "-MultiHome=10.0.0.5"),
        ];
        let config = |web_port, web_lan| Config {
            servers: servers.clone(),
            dynamic_port: 8765,
            web_port,
            web_lan,
            web_enabled: false,
            ..Config::default()
        };
        let warning = console_on_page(&config(8766, false), Page::LiveSettings).expect("Center's console port");
        assert!(
            warning.contains("Center") && warning.contains("8765") && warning.contains("live settings page"),
            "{warning}"
        );
        assert_eq!(
            console_on_page(&config(8766, false), Page::Web),
            None,
            "Island's game port is UDP, the page TCP"
        );
        let web = console_on_page(&config(9000, false), Page::Web)
            .expect("a console port set in the launch options counts, with the console and the page both off");
        assert!(web.contains("Ragnarok") && web.contains("web page"), "{web}");
        assert_eq!(
            console_on_page(&config(27021, false), Page::Web),
            None,
            "Ragnarok's launch options moved its console off 27021"
        );
        // A console on one address of its own lands on the web page only when the page listens on every address.
        assert_eq!(
            console_on_page(&config(9001, false), Page::Web),
            None,
            "the page on 127.0.0.1 alone"
        );
        assert!(
            console_on_page(&config(9001, true), Page::Web).is_some_and(|w| w.contains("Valguero")),
            "the page on every address"
        );
    }

    #[test]
    fn a_page_does_not_move_onto_a_running_servers_console_port() {
        let running = [(false, 7777), (true, 27020)];
        assert_eq!(page_port_move(8080, 27020, &running), 8080, "TCP port of a running console");
        assert_eq!(page_port_move(8080, 7777, &running), 7777, "a game port is UDP");
        assert_eq!(page_port_move(27020, 27020, &running), 27020, "already there: nothing is moved");
        assert_eq!(page_port_move(8080, 27020, &[]), 27020);
    }

    #[test]
    fn each_named_tab_is_at_its_own_place() {
        assert_eq!(
            [
                TABS[BOT_TAB],
                TABS[WEB_TAB],
                TABS[REMOTE_TAB],
                TABS[IMPORT_TAB],
                TABS[CLI_TAB],
                TABS[super::super::log_viewer::LOG_TAB]
            ],
            ["Discord bot", "Web page", "Remote console", "Import", "CLI and MCP", "Logs"]
        );
    }

    fn settings_page(app: &mut App, tab: usize, ctx: &egui::Context, events: Vec<egui::Event>) -> crate::ui::tests::Drawn {
        app.view = super::super::View::AppSettings;
        app.tab = tab;
        crate::ui::tests::draw_headless(ctx, egui::vec2(1100.0, 1700.0), events, &mut |ui| app.draw(ui))
    }

    fn key(key: egui::Key) -> Vec<egui::Event> {
        vec![
            egui::Event::Key {
                key,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            },
            egui::Event::Key {
                key,
                physical_key: None,
                pressed: false,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            },
        ]
    }

    fn append_web_password(app: &mut App, ctx: &egui::Context, text: &str) {
        click(ctx, app, WEB_TAB, "Web page password");
        // The click puts the caret at a position that depends on the font's glyph widths.
        let mut events = key(egui::Key::End);
        events.push(egui::Event::Text(text.into()));
        settings_page(app, WEB_TAB, ctx, events);
        settings_page(app, WEB_TAB, ctx, Vec::new());
    }

    fn click(ctx: &egui::Context, app: &mut App, tab: usize, name: &str) {
        let at = settings_page(app, tab, ctx, Vec::new()).centre(name);
        click_at(ctx, app, tab, at);
    }

    fn click_at(ctx: &egui::Context, app: &mut App, tab: usize, at: egui::Pos2) {
        crate::ui::tests::click_pos(ctx, egui::vec2(1100.0, 1700.0), at, &mut |ui| {
            app.view = super::super::View::AppSettings;
            app.tab = tab;
            app.draw(ui);
        });
    }

    #[test]
    fn general_server_path_inputs_have_accessible_names() {
        let ctx = egui::Context::default();
        super::super::theme::apply(&ctx);
        let mut app = crate::ui::tests::test_app(&ctx);
        app.open_general_section(&ctx, "SteamCMD");
        let frame = settings_page(&mut app, 0, &ctx, Vec::new());
        for name in ["SteamCMD program", "New servers go in"] {
            assert!(
                frame.nodes.iter().any(|n| n.0 == egui::accesskit::Role::TextInput && n.1 == name),
                "{name}"
            );
        }
    }

    #[test]
    fn guide_search_finds_words_across_title_and_body_and_clears() {
        let ctx = egui::Context::default();
        super::super::theme::apply(&ctx);
        let mut app = crate::ui::tests::test_app(&ctx);
        click(&ctx, &mut app, HELP_TAB, "Search guides");
        settings_page(&mut app, HELP_TAB, &ctx, vec![egui::Event::Text("MOVING   ArkASM".into())]);
        let results = settings_page(&mut app, HELP_TAB, &ctx, Vec::new());
        assert!(results.text.contains("Moving from another manager"), "{}", results.text);
        assert!(!results.text.contains("Setting up a server"));
        // Let the destination render on the frame after release. The settings
        // field helper pins its requested tab on every frame.
        crate::ui::tests::click_named(&ctx, egui::vec2(1100.0, 1700.0), "Open Import", &mut |ui| app.draw(ui));
        assert_eq!(app.tab, IMPORT_TAB);
        click(&ctx, &mut app, HELP_TAB, "Clear");
        assert!(settings_page(&mut app, HELP_TAB, &ctx, Vec::new())
            .text
            .contains("Setting up a server"));
    }

    #[test]
    fn help_can_jump_to_a_general_section_and_recover_from_an_empty_search() {
        let ctx = egui::Context::default();
        super::super::theme::apply(&ctx);
        let mut app = crate::ui::tests::test_app(&ctx);
        click(&ctx, &mut app, HELP_TAB, "Search guides");
        let empty = settings_page(&mut app, HELP_TAB, &ctx, vec![egui::Event::Text("zzzzzzz".into())]);
        assert!(empty.text.contains("No matching guides"));
        click(&ctx, &mut app, HELP_TAB, "Clear");
        click(&ctx, &mut app, HELP_TAB, "Search guides");
        settings_page(&mut app, HELP_TAB, &ctx, vec![egui::Event::Text("startup queue".into())]);
        let id = egui::Id::unique("help-section");
        let mut destination = None;
        crate::ui::tests::click_named(&ctx, egui::vec2(1100.0, 1700.0), "Open Starting servers", &mut |ui| {
            if let Some(section) = ctx.data_mut(|d| d.get_temp::<SectionJump>(id)) {
                destination = Some(section.0);
            }
            app.draw(ui);
        });
        assert_eq!(app.tab, 0);
        assert_eq!(destination, Some("Starting servers"));
        assert!(ctx.data_mut(|d| d.get_temp::<SectionJump>(id)).is_none());
    }

    #[test]
    fn discord_lookup_failure_reaches_notifications_without_the_token() {
        let ctx = egui::Context::default();
        super::super::theme::apply(&ctx);
        let mut app = crate::ui::tests::test_app(&ctx);
        let token = "test-bot-token";
        app.engine.config().discord_token = token.into();
        app.discord_lists_for = (token.into(), app.engine.config().bot_guild.trim().into());
        let (send, receive) = mpsc::channel();
        app.discord_loading = Some(receive);
        assert!(send.send(Err(format!("lookup failed for {token}"))).is_ok());
        settings_page(&mut app, BOT_TAB, &ctx, Vec::new());
        assert!(app.discord_loading.is_none());
        let notices = lock(&app.engine.notices);
        let notice = notices
            .list()
            .iter()
            .find(|notice| notice.text.contains("lookup failed for"))
            .unwrap();
        assert!(notice.tone == crate::notices::Tone::Bad);
        assert!(!notice.text.contains(token));
    }

    #[test]
    fn generating_over_a_saved_web_password_requires_confirmation() {
        let ctx = egui::Context::default();
        super::super::theme::apply(&ctx);
        let mut app = crate::ui::tests::test_app(&ctx);
        let saved = crate::config::random_password();
        app.engine.config().web_password = saved.clone();
        click(&ctx, &mut app, WEB_TAB, "Generate password");
        assert_eq!(app.engine.config().web_password, saved);
        settings_page(&mut app, WEB_TAB, &ctx, Vec::new()).centre("Replace password?");
    }

    #[test]
    fn a_typed_web_password_waits_for_the_box_to_be_let_go_and_escape_drops_it() {
        let ctx = egui::Context::default();
        super::super::theme::apply(&ctx);
        let mut app = crate::ui::tests::test_app(&ctx);
        app.engine.config().web_password = "old-password-1".into();
        let saved = |app: &App| app.engine.config().web_password.clone();
        // Typing: each key is a draft, never the live password.
        append_web_password(&mut app, &ctx, "X");
        assert_eq!(saved(&app), "old-password-1", "a half-typed password went live");
        // The tab is changed with the box still holding the focus: lost_focus never fires, but the text is not lost.
        settings_page(&mut app, 0, &ctx, Vec::new());
        assert_eq!(saved(&app), "old-password-1X", "a password typed and left by another tab was lost");
        // Escape drops what is typed.
        append_web_password(&mut app, &ctx, "Y");
        settings_page(&mut app, WEB_TAB, &ctx, key(egui::Key::Escape));
        settings_page(&mut app, WEB_TAB, &ctx, Vec::new());
        settings_page(&mut app, 0, &ctx, Vec::new());
        assert_eq!(saved(&app), "old-password-1X", "Escape kept a half-typed password");
    }

    #[test]
    fn a_port_typed_into_a_page_is_taken_at_the_end_and_refused_on_a_running_consoles_port() {
        let ctx = egui::Context::default();
        super::super::theme::apply(&ctx);
        let mut app = crate::ui::tests::test_app(&ctx);
        let server = app.engine.server(0).unwrap();
        {
            let mut live = app.engine.live();
            live[0].state = crate::engine::State::Running;
            live[0].run_binds = Some(crate::launch::effective(&server));
        }
        let busy = app
            .engine
            .running_ports()
            .into_iter()
            .find(|(tcp, _)| *tcp)
            .map(|(_, port)| port)
            .expect("a running console port");
        let start = app.engine.config().web_port;
        let type_in = |app: &mut App, digits: &str| {
            click(&ctx, app, WEB_TAB, "Web page port");
            for digit in digits.chars() {
                settings_page(app, WEB_TAB, &ctx, vec![egui::Event::Text(digit.to_string())]);
                assert_eq!(
                    app.engine.config().web_port,
                    start,
                    "the page moved to a port on the way to {digits}"
                );
            }
            settings_page(app, WEB_TAB, &ctx, key(egui::Key::Enter));
            settings_page(app, WEB_TAB, &ctx, Vec::new())
        };
        let frame = type_in(&mut app, &busy.to_string());
        assert_eq!(
            app.engine.config().web_port,
            start,
            "the page moved onto a running server's console port"
        );
        assert!(
            frame.text.contains("also the console port of a server that is running"),
            "no reason was given: {}",
            frame.text
        );
        type_in(&mut app, "9191");
        assert_eq!(app.engine.config().web_port, 9191, "a free port is taken once typed");
    }

    /// Marks the first server as running, and gives its console port.
    fn running_console(app: &App) -> u16 {
        let server = app.engine.server(0).unwrap();
        {
            let mut live = app.engine.live();
            live[0].state = crate::engine::State::Running;
            live[0].run_binds = Some(crate::launch::effective(&server));
        }
        app.engine
            .running_ports()
            .into_iter()
            .find(|(tcp, _)| *tcp)
            .map(|(_, port)| port)
            .expect("a running console port")
    }

    fn type_into(app: &mut App, ctx: &egui::Context, name: &str, text: &str) {
        click(ctx, app, WEB_TAB, name);
        settings_page(app, WEB_TAB, ctx, vec![egui::Event::Text(text.into())]);
        settings_page(app, WEB_TAB, ctx, Vec::new());
    }

    #[test]
    fn a_port_typed_and_left_with_the_tab_is_taken_and_a_busy_one_refused() {
        let ctx = egui::Context::default();
        super::super::theme::apply(&ctx);
        let mut app = crate::ui::tests::test_app(&ctx);
        type_into(&mut app, &ctx, "Web page port", "9191");
        assert_ne!(app.engine.config().web_port, 9191, "a port still being typed went live");
        settings_page(&mut app, 0, &ctx, Vec::new());
        assert_eq!(app.engine.config().web_port, 9191, "a port typed and left with the tab was lost");
        let start = app.engine.config().web_port;
        let busy = running_console(&app);
        type_into(&mut app, &ctx, "Live settings port", &busy.to_string());
        settings_page(&mut app, 0, &ctx, Vec::new());
        assert_ne!(
            app.engine.config().dynamic_port,
            busy,
            "the live settings page moved onto a running server's console port"
        );
        assert_eq!(app.engine.config().web_port, start);
        let frame = settings_page(&mut app, WEB_TAB, &ctx, Vec::new());
        assert!(
            frame.text.contains("also the console port of a server that is running"),
            "no reason was given on coming back: {}",
            frame.text
        );
    }

    #[test]
    fn escape_drops_a_half_typed_port_and_one_digit_is_not_taken_for_1024() {
        let ctx = egui::Context::default();
        super::super::theme::apply(&ctx);
        let mut app = crate::ui::tests::test_app(&ctx);
        let start = app.engine.config().web_port;
        // Escape throws away what was typed, as it does for the password.
        type_into(&mut app, &ctx, "Web page port", "9191");
        settings_page(&mut app, WEB_TAB, &ctx, key(egui::Key::Escape));
        settings_page(&mut app, WEB_TAB, &ctx, Vec::new());
        settings_page(&mut app, 0, &ctx, Vec::new());
        assert_eq!(app.engine.config().web_port, start, "Escape kept a half-typed port");
        // The first digit of a longer number is not a port, and is not the nearest one either.
        type_into(&mut app, &ctx, "Web page port", "9");
        settings_page(&mut app, 0, &ctx, Vec::new());
        assert_eq!(app.engine.config().web_port, start, "one digit became a port");
        assert_eq!(
            (typed_port("9"), typed_port("1023"), typed_port("70000"), typed_port(" 9191 ")),
            (None, None, Some(70000.0), Some(9191.0))
        );
    }

    #[test]
    fn a_port_over_the_top_is_the_highest_and_deleting_back_to_nothing_drops_the_draft() {
        let ctx = egui::Context::default();
        super::super::theme::apply(&ctx);
        let mut app = crate::ui::tests::test_app(&ctx);
        let start = app.engine.config().web_port;
        // 70000 passes through 7000, and must not stop there.
        type_into(&mut app, &ctx, "Web page port", "70000");
        settings_page(&mut app, 0, &ctx, Vec::new());
        assert_eq!(app.engine.config().web_port, 65535, "70000 was taken as 7000");
        // 9191 typed, then deleted back to 9: the draft that 9191 made no longer stands.
        let backspaces = |n: usize| (0..n).flat_map(|_| key(egui::Key::Backspace)).collect::<Vec<_>>();
        let before = app.engine.config().web_port;
        type_into(&mut app, &ctx, "Web page port", "9191");
        settings_page(&mut app, WEB_TAB, &ctx, backspaces(3));
        settings_page(&mut app, WEB_TAB, &ctx, Vec::new());
        settings_page(&mut app, 0, &ctx, Vec::new());
        assert_eq!(
            app.engine.config().web_port,
            before,
            "a port deleted back to a digit still took the earlier draft"
        );
        let _ = start;
    }

    #[test]
    fn clearing_a_host_password_replacement_before_leaving_drops_only_that_draft() {
        let (mut app, _commands) = crate::ui::client::live_host(&["appSettings", "appSettingsEdit"], serde_json::json!({}));
        lock(&app.client.as_ref().unwrap().session.view).finish_app_load(Ok(serde_json::json!({
            "settings": {"app": {"web_lan":true}, "passwords":{"web_password":"set"}},
            "revisions":{"app":"a1","passwords":"p1"}
        })));
        let ctx = egui::Context::default();
        super::super::theme::apply(&ctx);
        let draw = |app: &mut App| {
            crate::ui::tests::draw_headless(&ctx, egui::vec2(1100.0, 1000.0), vec![], &mut |ui| app.draw_client(ui, &ctx));
        };
        app.view = crate::ui::View::AppSettings;
        app.tab = HELP_TAB;
        draw(&mut app);
        let has_draft = |app: &App| {
            lock(&app.client.as_ref().unwrap().session.view)
                .draft(APP_SETTINGS, "passwords", "web_password")
                .is_some()
        };
        app.web_drafts.password = Some("example-only-123".into());
        assert!(!app.client_close_blockers().is_empty());
        draw(&mut app);
        assert!(has_draft(&app));
        app.web_drafts.password = Some(String::new());
        draw(&mut app);
        assert!(!has_draft(&app));
        assert!(app.host_secret_set(APP_SETTINGS, "web_password"));
    }

    #[test]
    fn general_jump_waits_for_the_host_and_is_scoped_to_its_screen() {
        let (mut app, _commands) = crate::ui::client::live_host(&["appSettings"], serde_json::json!({}));
        let ctx = egui::Context::default();
        super::super::theme::apply(&ctx);
        let salt = egui::Id::unique("test-host");
        let key = egui::Id::unique("help-section").with(salt);
        let frame = |app: &mut App, start: bool| {
            set_screen_salt(Some(salt));
            crate::ui::tests::draw_headless(&ctx, egui::vec2(1100.0, 800.0), vec![], &mut |ui| {
                if start {
                    app.open_general_section(ui.ctx(), "Stopping servers");
                }
                app.app_settings(ui);
            });
            set_screen_salt(None);
        };
        frame(&mut app, true);
        assert!(ctx.data(|d| d.get_temp::<SectionJump>(screen_id("help-section"))).is_none());
        assert_eq!(ctx.data(|d| d.get_temp::<SectionJump>(key)).unwrap().0, "Stopping servers");
        lock(&app.client.as_ref().unwrap().session.view).finish_app_load(Ok(serde_json::json!({
            "settings":{"app":{"stop_minutes":5}}, "revisions":{"app":"a1"}
        })));
        frame(&mut app, false);
        assert!(ctx.data(|d| d.get_temp::<SectionJump>(key)).is_none());
    }

    #[test]
    fn web_drafts_stay_with_the_app_that_received_the_input() {
        let ctx = egui::Context::default();
        let mut local = crate::ui::tests::test_app(&ctx);
        let mut other = crate::ui::tests::test_app(&ctx);
        let before = {
            let c = local.engine.config();
            (c.web_password.clone(), c.web_port, c.dynamic_port)
        };
        other.web_drafts.password = Some("example-only-123".into());
        other.web_drafts.web.typed = Some(17891);
        other.web_drafts.live.typed = Some(17892);
        local.settle_web_tab();
        let c = local.engine.config();
        assert_eq!((c.web_password.clone(), c.web_port, c.dynamic_port), before);
        drop(c);
        assert!(other.web_drafts.pending());
        other.settle_web_drafts(true);
        let c = other.engine.config();
        assert_eq!(c.web_password, "example-only-123");
        assert_eq!((c.web_port, c.dynamic_port), (17891, 17892));
        assert!(!other.web_drafts.pending());
    }

    #[test]
    fn leaving_or_closing_never_takes_an_empty_or_too_short_password() {
        let ctx = egui::Context::default();
        super::super::theme::apply(&ctx);
        let mut app = crate::ui::tests::test_app(&ctx);
        app.engine.config().web_password = "old-password-12345".into();
        // Cleared: the page would be off at the next start, and nobody told.
        app.web_drafts.password = Some(String::new());
        settings_page(&mut app, 0, &ctx, Vec::new());
        assert_eq!(
            app.engine.config().web_password,
            "old-password-12345",
            "leaving the tab took an empty password"
        );
        app.web_drafts.password = Some(String::new());
        eframe::App::on_exit(&mut app, None);
        assert_eq!(
            app.engine.config().web_password,
            "old-password-12345",
            "closing took an empty password"
        );
        // Too short for the network, which is on.
        app.engine.config().web_lan = true;
        app.web_drafts.password = Some("short".into());
        eframe::App::on_exit(&mut app, None);
        assert_eq!(
            app.engine.config().web_password,
            "old-password-12345",
            "closing took one too short for the network"
        );
        // With the network off a short one is a password, and is taken.
        app.engine.config().web_lan = false;
        app.web_drafts.password = Some("short".into());
        settings_page(&mut app, 0, &ctx, Vec::new());
        assert_eq!(app.engine.config().web_password, "short");
        assert!(keeps_page_open("twelve chars", true) && !keeps_page_open("eleven char", true) && !keeps_page_open("", false));
    }

    #[test]
    fn closing_the_app_takes_a_password_and_a_port_still_being_typed() {
        let ctx = egui::Context::default();
        super::super::theme::apply(&ctx);
        let mut app = crate::ui::tests::test_app(&ctx);
        app.engine.config().web_password = "old-password-1".into();
        append_web_password(&mut app, &ctx, "X");
        assert_eq!(
            app.engine.config().web_password,
            "old-password-1",
            "the password was taken before the app closed"
        );
        eframe::App::on_exit(&mut app, None);
        assert_eq!(
            app.engine.config().web_password,
            "old-password-1X",
            "a password still being typed was lost when the app closed"
        );
        // The box that holds the focus one at a time, as the other would take it by losing it.
        type_into(&mut app, &ctx, "Web page port", "9191");
        assert_ne!(app.engine.config().web_port, 9191, "the port was taken before the app closed");
        eframe::App::on_exit(&mut app, None);
        assert_eq!(
            app.engine.config().web_port,
            9191,
            "a port still being typed was lost when the app closed"
        );
    }

    #[test]
    fn enter_and_a_click_elsewhere_both_take_a_typed_password_and_one_it_cannot_send_is_said_so() {
        let ctx = egui::Context::default();
        super::super::theme::apply(&ctx);
        let mut app = crate::ui::tests::test_app(&ctx);
        app.engine.config().web_password = "old-password-1".into();
        let saved = |app: &App| app.engine.config().web_password.clone();
        append_web_password(&mut app, &ctx, "X");
        settings_page(&mut app, WEB_TAB, &ctx, key(egui::Key::Enter));
        settings_page(&mut app, WEB_TAB, &ctx, Vec::new());
        assert_eq!(saved(&app), "old-password-1X", "Enter did not take the password");
        append_web_password(&mut app, &ctx, "Y");
        let away = egui::pos2(1090.0, 1690.0);
        click_at(&ctx, &mut app, WEB_TAB, away);
        assert_eq!(saved(&app), "old-password-1XY", "a click elsewhere did not take the password");
        // One the page can't send is not used, and leaving the tab says so.
        append_web_password(&mut app, &ctx, "\u{e9}");
        settings_page(&mut app, 0, &ctx, Vec::new());
        assert_eq!(saved(&app), "old-password-1XY");
        let said = |app: &App| {
            app.toasts.iter().any(|t| t.toast.text.contains("was not used"))
                || crate::engine::lock(&app.engine.toasts)
                    .iter()
                    .any(|t| t.text.contains("was not used"))
        };
        assert!(said(&app), "leaving the tab with a password the page can't send said nothing");
    }

    #[test]
    fn removing_a_remote_console_profile_hides_the_password_that_moves_up() {
        let ctx = egui::Context::default();
        super::super::theme::apply(&ctx);
        let mut app = crate::ui::tests::test_app(&ctx);
        {
            let mut config = app.engine.config();
            config.rcon_commands.clear();
            config.rcon_profiles = ["A", "B"]
                .map(|name| RconProfile {
                    name: name.into(),
                    host: "10.0.0.2".into(),
                    port: 27020,
                    password: format!("secret-{name}"),
                    ..RconProfile::default()
                })
                .to_vec();
        }
        let frame = settings_page(&mut app, 4, &ctx, Vec::new());
        assert!(frame.named("Password for A").is_some(), "the profile password boxes have no name");
        click(&ctx, &mut app, 4, "Show Password for A");
        assert!(settings_page(&mut app, 4, &ctx, Vec::new()).named("Hide Password for A").is_some());
        app.remote.command = "SaveWorld".into();
        click(&ctx, &mut app, 4, "Remove");
        click(&ctx, &mut app, 4, "Remove it");
        let after = settings_page(&mut app, 4, &ctx, Vec::new());
        assert_eq!(app.engine.config().rcon_profiles.len(), 1, "the profile was not removed");
        assert!(
            app.remote.choose_destination,
            "a command intended for A must not be redirected to B"
        );
        assert_eq!(app.remote.command, "SaveWorld");
        assert!(
            after.named("Show Password for B").is_some(),
            "removing a profile showed the next one's password"
        );
    }

    #[test]
    fn a_link_stays_hidden_when_the_row_above_goes_and_every_box_has_a_name() {
        let ctx = egui::Context::default();
        super::super::theme::apply(&ctx);
        let mut app = crate::ui::tests::test_app(&ctx);
        app.engine.config().hooks = ["A", "B"]
            .map(|name| NamedHook {
                name: name.into(),
                url: format!("https://hooks.invalid/{name}"),
                ..NamedHook::default()
            })
            .to_vec();
        let frame = settings_page(&mut app, 3, &ctx, Vec::new());
        assert!(
            frame.named("Webhook link for A").is_some() && frame.named("Webhook link for B").is_some(),
            "the link boxes have no name for a screen reader"
        );
        click(&ctx, &mut app, 3, "Show Webhook link for A");
        assert!(
            settings_page(&mut app, 3, &ctx, Vec::new())
                .named("Hide Webhook link for A")
                .is_some(),
            "Show did not show"
        );
        app.remove_hook(0);
        let after = settings_page(&mut app, 3, &ctx, Vec::new());
        assert!(
            after.named("Show Webhook link for B").is_some(),
            "removing a row showed the next row's secret"
        );
    }

    #[test]
    fn a_half_typed_web_password_is_not_the_live_one() {
        assert_eq!(password_step(true, false, "newpass", "old"), PasswordStep::Hold, "still typing");
        assert_eq!(
            password_step(false, false, "newpass", "old"),
            PasswordStep::Take,
            "the box lacks the focus, by Enter, a click or another tab"
        );
        assert_eq!(password_step(false, false, "old", "old"), PasswordStep::Same, "nothing new");
        assert_eq!(
            password_step(false, false, "has \u{e9}", "old"),
            PasswordStep::Hold,
            "a password the page can't send stays a draft"
        );
        assert_eq!(
            password_step(false, true, "newpass", "old"),
            PasswordStep::Cancel,
            "Escape never commits a half-typed one"
        );
    }

    #[test]
    fn remote_console_releases_send_when_the_reply_worker_stops() {
        let (send, receive) = mpsc::channel();
        let mut remote = RemoteState {
            reply: Some(receive),
            ..Default::default()
        };
        remote.poll_reply();
        assert!(remote.reply.is_some());
        drop(send);
        remote.poll_reply();
        assert!(remote.reply.is_none());
        assert!(remote.output[0].contains("No reply"));
    }

    #[test]
    fn remote_console_keeps_only_the_newest_lines() {
        let mut remote = RemoteState::default();
        (0..REMOTE_LINES * 10).for_each(|i| remote.add(i.to_string()));
        assert_eq!(remote.output.len(), REMOTE_LINES);
        assert_eq!(
            remote.output.last().map(String::as_str),
            Some((REMOTE_LINES * 10 - 1).to_string().as_str())
        );
    }

    #[test]
    fn unset_alerts_take_a_saved_link_and_others_are_left_alone() {
        use crate::config::Server;
        let mut own = Server {
            webhook_url: "https://example.org/own".into(),
            ..Server::default()
        };
        own.alerts[0].hook = String::new();
        let mut none = Server::default();
        none.alerts[0].hook = "Chosen".into();
        let total = none.alerts.len();
        let mut config = Config {
            servers: vec![own, none],
            ..Config::default()
        };
        assert_eq!(fill_unset_alerts(&mut config, "Staff"), total - 1);
        assert!(
            config.servers[0].alerts.iter().all(|rule| rule.hook.is_empty()),
            "it has its own link"
        );
        assert_eq!(config.servers[1].alerts[0].hook, "Chosen", "a choice already made stays");
        assert_eq!(config.servers[1].alerts[1].hook, "Staff");
    }

    #[test]
    fn a_chat_message_brings_the_chat_log_back_with_it() {
        let send = |text: &str| format!("<{text}>");
        assert_eq!(remote_reply(send, "ListPlayers"), "<ListPlayers>");
        assert_eq!(remote_reply(send, "ServerChat hello"), "<ServerChat hello>\n<GetChat>");
        assert_eq!(remote_reply(send, "ServerChatTo player hi"), "<ServerChatTo player hi>\n<GetChat>");
        assert_eq!(
            remote_reply(|_| "Failed: no route".to_string(), "ServerChat hello"),
            "Failed: no route"
        );
    }

    #[test]
    fn renaming_a_link_keeps_the_alerts_that_use_it() {
        let mut config = Config {
            servers: vec![crate::config::Server::default()],
            ..Config::default()
        };
        config.servers[0].alerts[0].hook = "Old".into();
        config.servers[0].alerts[1].hook = "Other".into();
        rename_hook(&mut config, 0, "Old", "New");
        assert_eq!(
            (config.servers[0].alerts[0].hook.as_str(), config.servers[0].alerts[1].hook.as_str()),
            ("New", "Other")
        );
    }

    #[test]
    fn rename_follows_the_name_delivery_resolves() {
        let mut config = Config {
            servers: vec![crate::config::Server::default()],
            ..Config::default()
        };
        config.servers[0].alerts[0].hook = "ops".into();
        config.servers[0].alerts[1].hook = " OPS ".into();
        config.servers[0].alerts[2].hook = "Other".into();
        rename_hook(&mut config, 0, "Ops", "Staff");
        let hooks: Vec<_> = config.servers[0].alerts.iter().take(3).map(|rule| rule.hook.as_str()).collect();
        assert_eq!(hooks, ["Staff", "Staff", "Other"]);
        config.servers[0].alerts[3].hook = String::new();
        rename_hook(&mut config, 0, "", "Staff");
        assert!(
            config.servers[0].alerts[3].hook.is_empty(),
            "an empty name is the server's own link"
        );
    }

    #[test]
    fn renaming_a_second_link_of_the_same_name_leaves_the_first_ones_rules() {
        let hook = |name: &str| NamedHook {
            name: name.into(),
            ..NamedHook::default()
        };
        // Link 1 was `ops` and is being renamed to Staff; `Ops` (link 0) comes first, so rules named Ops are its.
        let mut config = Config {
            servers: vec![crate::config::Server::default()],
            hooks: vec![hook("Ops"), hook("Staff")],
            ..Config::default()
        };
        config.servers[0].alerts[0].hook = "Ops".into();
        rename_hook(&mut config, 1, "ops", "Staff");
        assert_eq!(config.servers[0].alerts[0].hook, "Ops", "still the first link's");
        // Renaming the first one moves them.
        config.hooks[0].name = "Players".into();
        rename_hook(&mut config, 0, "Ops", "Players");
        assert_eq!(config.servers[0].alerts[0].hook, "Players");
    }

    #[test]
    fn clearing_a_second_link_of_the_same_name_leaves_the_first_ones_alerts_on() {
        let hook = |name: &str| NamedHook {
            name: name.into(),
            ..NamedHook::default()
        };
        let mut config = Config {
            servers: vec![crate::config::Server::default()],
            hooks: vec![hook("Ops"), hook("")],
            ..Config::default()
        };
        config.servers[0].alerts[0].hook = "Ops".into();
        config.servers[0].alerts[0].enabled = true;
        // Link 1 was `ops` and has just been emptied.
        switch_off_hook_alerts(&mut config, 1, "ops");
        assert!(
            config.servers[0].alerts[0].enabled && config.servers[0].alerts[0].hook == "Ops",
            "the first link still serves it"
        );
        // Emptying the first one strands them: they must not slide to a later link's audience.
        config.hooks[1].name = "ops".into();
        switch_off_hook_alerts(&mut config, 0, "Ops");
        assert!(!config.servers[0].alerts[0].enabled && config.servers[0].alerts[0].hook.is_empty());
    }

    #[test]
    fn removing_a_link_switches_off_its_alerts_instead_of_using_the_server_link() {
        let mut config = Config {
            servers: vec![crate::config::Server {
                webhook_url: "https://example.org/default".into(),
                ..Default::default()
            }],
            ..Config::default()
        };
        config.servers[0].alerts[7].enabled = true;
        config.servers[0].alerts[7].hook = "Staff".into();
        config.servers[0].alerts[8].enabled = true;
        config.servers[0].alerts[9].hook = "staff".into();
        config.servers[0].alerts[9].enabled = true;
        switch_off_hook_alerts(&mut config, 0, "Staff");
        let rule = &config.servers[0].alerts[7];
        assert!(!(rule.enabled && rule.hook.is_empty()), "must not fall back to the server link");
        assert!(!config.servers[0].alerts[9].enabled, "a differently cased name is the same link");
        switch_off_hook_alerts(&mut config, 0, "");
        assert!(
            config.servers[0].alerts[8].enabled,
            "a blank row's name must not touch rules using the server link"
        );
    }

    #[test]
    fn links_sharing_a_name_are_spotted() {
        let has_repeated_names = |hooks: &[NamedHook]| {
            let mut names = std::collections::HashSet::new();
            hooks.iter().any(|hook| repeated_hook_name(&mut names, &hook.name))
        };
        let hook = |name: &str| NamedHook {
            name: name.into(),
            ..NamedHook::default()
        };
        assert!(has_repeated_names(&[hook("Staff"), hook(" staff ")]));
        assert!(!has_repeated_names(&[hook("Staff"), hook("Players"), hook(""), hook("")]));
    }

    #[test]
    fn id_lists_ignore_gaps() {
        assert_eq!(split_ids("1, 2,,3 "), ["1", "2", "3"]);
    }

    #[test]
    fn pending_duplicate_hook_name_disables_unset_alerts_on_first_row() {
        let ctx = egui::Context::default();
        super::super::theme::apply(&ctx);
        let mut app = crate::ui::tests::test_app(&ctx);
        app.engine.config().hooks = ["Ops", "Staff"]
            .map(|name| NamedHook {
                name: name.into(),
                url: format!("https://hooks.invalid/{name}"),
                ..NamedHook::default()
            })
            .to_vec();
        // Start renaming row 0 to match row 1 (case-insensitive) while keeping focus in row 0's name box.
        let frame = settings_page(&mut app, 3, &ctx, Vec::new());
        let first_box = frame
            .nodes
            .iter()
            .filter(|n| n.0 == egui::accesskit::Role::TextInput)
            .filter_map(|n| n.3)
            .min_by(|a, b| a.min.y.total_cmp(&b.min.y))
            .unwrap();
        click_at(&ctx, &mut app, 3, first_box.center());
        settings_page(
            &mut app,
            3,
            &ctx,
            vec![
                egui::Event::Key {
                    key: egui::Key::A,
                    physical_key: None,
                    pressed: true,
                    repeat: false,
                    modifiers: egui::Modifiers::COMMAND,
                },
                egui::Event::Text("staff".into()),
            ],
        );
        let after = settings_page(&mut app, 3, &ctx, Vec::new());
        let buttons: Vec<_> = after.nodes.iter().filter(|n| n.1 == "Use for unset alerts").collect();
        assert_eq!(buttons.len(), 2);
        assert!(buttons[0].2, "row 0 conflicts with row 1 and must be disabled");
        assert!(buttons[1].2, "row 1 duplicates row 0 and must be disabled");
    }

    #[test]
    fn bot_and_repeatable_drafts_resync_when_config_changes_externally() {
        let ctx = egui::Context::default();
        super::super::theme::apply(&ctx);
        let mut app = crate::ui::tests::test_app(&ctx);
        {
            let mut config = app.engine.config();
            let grant = config.bot_permissions.entry("start".into()).or_default();
            grant.roles = vec!["111".into()];
            grant.users = vec!["222".into()];
            config.repeatable_settings = vec!["Alpha".into()];
        }
        settings_page(&mut app, BOT_TAB, &ctx, Vec::new());
        settings_page(&mut app, 5, &ctx, Vec::new());
        assert_eq!(app.text_drafts.get("start-roles").map(String::as_str), Some("111"));
        assert_eq!(app.text_drafts.get("repeatable").map(String::as_str), Some("Alpha"));

        // External update (e.g. history restore or remote host sync).
        {
            let mut config = app.engine.config();
            config.bot_permissions.get_mut("start").unwrap().roles = vec!["999".into()];
            config.repeatable_settings = vec!["Beta".into(), "Gamma".into()];
        }
        settings_page(&mut app, BOT_TAB, &ctx, Vec::new());
        settings_page(&mut app, 5, &ctx, Vec::new());
        assert_eq!(app.text_drafts.get("start-roles").map(String::as_str), Some("999"));
        assert_eq!(app.text_drafts.get("repeatable").map(String::as_str), Some("Beta\nGamma"));
    }

    #[test]
    fn hook_warning_above_keeps_later_row_password_visibility() {
        let ctx = egui::Context::default();
        super::super::theme::apply(&ctx);
        let mut app = crate::ui::tests::test_app(&ctx);
        app.engine.config().hooks = ["A", "B", "C"]
            .map(|name| NamedHook {
                name: name.into(),
                url: format!("https://hooks.invalid/{name}"),
                ..NamedHook::default()
            })
            .to_vec();
        let frame = settings_page(&mut app, 3, &ctx, Vec::new());
        let mut shows: Vec<_> = frame
            .nodes
            .iter()
            .filter(|n| n.1.starts_with("Show Webhook link for "))
            .filter_map(|n| n.3)
            .collect();
        shows.sort_by(|a, b| a.min.y.total_cmp(&b.min.y));
        assert_eq!(shows.len(), 3);
        click_at(&ctx, &mut app, 3, shows[2].center());
        assert_eq!(
            settings_page(&mut app, 3, &ctx, Vec::new())
                .nodes
                .iter()
                .filter(|n| n.1.starts_with("Hide Webhook link for "))
                .count(),
            1
        );

        // Make row 1 duplicate row 0 so the duplicate warning banner appears above row 2.
        app.engine.config().hooks[1].name = "A".into();
        let after = settings_page(&mut app, 3, &ctx, Vec::new());
        assert!(after.text.contains("An earlier link has this name"));
        assert_eq!(
            after.nodes.iter().filter(|n| n.1.starts_with("Hide Webhook link for ")).count(),
            1,
            "adding a warning on row 1 must not shift row 2's password visibility id"
        );
    }
}
