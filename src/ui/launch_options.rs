//! Network, gameplay and start-up options.
use super::client::explained;
use super::dialogs::Dialog;
use super::theme::*;
use super::{put_back, App};
use crate::config::Server;
use crate::engine::{lock, ApiMode, Engine, State};
use crate::launch;
use crate::process::{PRIORITY_NAMES, PRIORITY_ORDER};
use eframe::egui::{self, RichText, Ui};
use std::borrow::Cow;
use std::sync::Arc;

/// Pre-formatted CPU core labels so servers with 64-128 logical processors don't allocate strings on every frame.
const CPU_LABELS: [&str; 128] = [
    "0", "1", "2", "3", "4", "5", "6", "7", "8", "9", "10", "11", "12", "13", "14", "15", "16", "17", "18", "19", "20", "21", "22", "23",
    "24", "25", "26", "27", "28", "29", "30", "31", "32", "33", "34", "35", "36", "37", "38", "39", "40", "41", "42", "43", "44", "45",
    "46", "47", "48", "49", "50", "51", "52", "53", "54", "55", "56", "57", "58", "59", "60", "61", "62", "63", "64", "65", "66", "67",
    "68", "69", "70", "71", "72", "73", "74", "75", "76", "77", "78", "79", "80", "81", "82", "83", "84", "85", "86", "87", "88", "89",
    "90", "91", "92", "93", "94", "95", "96", "97", "98", "99", "100", "101", "102", "103", "104", "105", "106", "107", "108", "109",
    "110", "111", "112", "113", "114", "115", "116", "117", "118", "119", "120", "121", "122", "123", "124", "125", "126", "127",
];

fn cpu_label(position: usize) -> Cow<'static, str> {
    CPU_LABELS
        .get(position)
        .map_or_else(|| Cow::Owned(position.to_string()), |label| Cow::Borrowed(*label))
}

/// Windows drive-letter (`C:\`, `C:/`) or UNC (`\\server\share`) absolute path, independent of local OS.
fn is_windows_absolute(folder: &str) -> bool {
    let bytes = folder.as_bytes();
    let drive = bytes.len() >= 3 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' && matches!(bytes[2], b'\\' | b'/');
    let unc = folder.starts_with(r"\\") && folder[2..].contains(|c: char| !matches!(c, '\\' | '/'));
    drive || unc
}

/// Checks whether a cluster folder path is absolute for the host OS rather than the desktop's OS.
fn cluster_path_warning(folder: &str, host_os: Option<&str>) -> Option<&'static str> {
    let folder = folder.trim();
    if folder.is_empty() {
        return None;
    }
    match host_os.unwrap_or(std::env::consts::OS) {
        "linux" => (!folder.starts_with('/')).then_some(if host_os.is_some() {
            "Enter a full folder path on the host, such as /srv/ark/cluster."
        } else {
            "Enter a full folder path, such as /srv/ark/cluster."
        }),
        "windows" => (!is_windows_absolute(folder)).then_some(if host_os.is_some() {
            "Enter a full folder path on the host, such as D:\\ArkCluster."
        } else {
            "Enter a full folder path, such as D:\\ArkCluster."
        }),
        _ => (!std::path::Path::new(folder).is_absolute()).then_some("Enter a full folder path."),
    }
}

#[derive(Clone)]
struct LaunchLineCache {
    day: chrono::NaiveDate,
    edits: u64,
    endpoint: String,
    mask: Option<String>,
    warnings: Arc<Vec<String>>,
    shown: Arc<String>,
}

pub(super) const PLATFORMS: [(&str, &str); 4] = [
    ("PC", "PC"),
    ("PS5", "PlayStation 5"),
    ("XSX", "Xbox"),
    ("WINGDK", "Microsoft Store"),
];

/// A random identifier written as 8-4-4-4-12 hex digits, as a version 4 UUID is: 122 random bits, with the
/// version and variant marked, so two servers never get the same ID by chance.
fn uuid_v4(random: [u8; 16]) -> String {
    let mut bytes = random;
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    let hex = crate::secure::to_hex(&bytes);
    format!("{}-{}-{}-{}-{}", &hex[..8], &hex[8..12], &hex[12..16], &hex[16..20], &hex[20..])
}

/// A new cluster ID from the system's secure random generator.
fn new_cluster_id() -> String {
    let mut random = [0u8; 16];
    random.copy_from_slice(&crate::secure::random_bytes(16));
    uuid_v4(random)
}

/// ArkAPI's state for its status label, None until known, and whether installing it is the next step.
pub(super) fn api_pill(installed: Option<bool>, version: &str, latest: Option<&str>) -> (Option<(&'static str, egui::Color32)>, bool) {
    let newer = latest.filter(|_| !version.is_empty()).map(|latest| latest != version);
    match (installed, newer) {
        (None, _) => (None, false),
        (Some(false), _) => (Some(("Not installed", MUTED)), true),
        (Some(true), Some(true)) => (Some(("Update available", ACCENT)), true),
        (Some(true), Some(false)) => (Some(("Up to date", GOOD)), false),
        (Some(true), None) => (Some(("Installed", GOOD)), false),
    }
}

/// The folder to open for ArkAPI: `Win64/ArkApi` when present, otherwise `Win64`.
fn api_folder_to_open(server: &Server) -> std::path::PathBuf {
    let win64 = server.win64();
    let ark_api = win64.join("ArkApi");
    if ark_api.is_dir() {
        ark_api
    } else {
        win64
    }
}

pub(super) const LOAD_PLUGINS: &str = "Load plugins when this server starts";
const CHECKING: &str = "Checking for ArkAPI…";
const FILE_WORK: &str = "Wait for the current file task to finish.";
const NO_FOLDER: &str = "Choose a server folder on Overview first.";

/// Whether ArkAPI is in the server's folder, or None until the disk has first said so.
fn api_installed(ui: &Ui, server: &Server) -> Option<bool> {
    if server.folder.trim().is_empty() {
        return Some(false);
    }
    known_on_disk(ui, server.win64().join("AsaApiLoader.exe"), Entry::File)
}

/// Whether a Version.dll is there, which loads ArkAPI whatever the switch says.
fn api_side_loader(ui: &Ui, server: &Server) -> bool {
    Engine::API_BYPASS_SUPPORTED
        && !server.folder.trim().is_empty()
        && known_on_disk(ui, server.win64().join("Version.dll"), Entry::File) == Some(true)
}

/// Why ArkAPI can't be installed, updated or removed right now.
fn api_change_block(server: &Server, state: State) -> Option<&'static str> {
    if server.folder.trim().is_empty() {
        return Some(NO_FOLDER);
    }
    match state {
        State::Stopped => None,
        State::Stopping => Some("Wait for the server to stop."),
        State::Starting | State::Running => Some("Stop the server first."),
        _ => Some(FILE_WORK),
    }
}

/// How this run was started, or None while a start is still being prepared and `api_mode` is the last run's.
fn launched_mode(entry: &crate::engine::Live) -> Option<ApiMode> {
    (!entry.launching).then_some(entry.api_mode)
}

/// One sentence on whether plugins load, for this run or else the next start.
fn api_outlook(state: State, mode: Option<ApiMode>, on: bool, side_loader: bool) -> (egui::Color32, &'static str) {
    let up = matches!(state, State::Starting | State::Running | State::Stopping);
    match mode {
        None if up => (MUTED, "The server is starting."),
        Some(ApiMode::Bypassed) if up => (WARN, "This run started without plugins."),
        Some(ApiMode::Loader) if up && !on && side_loader => (
            WARN,
            "Running with plugins. Version.dll is in the server's Win64 folder, so the next start can still load them.",
        ),
        Some(ApiMode::Loader) if up && !on => (GOOD, "Running with plugins. The next start won't load them."),
        Some(ApiMode::Loader) if state == State::Starting => (MUTED, "Starting with plugins."),
        Some(ApiMode::Loader) if up => (GOOD, "Running with plugins."),
        Some(ApiMode::Unknown) if up => (MUTED, "The Hub can't tell whether this run loaded plugins."),
        _ if side_loader && (up || !on) => (
            WARN,
            "Version.dll is in the server's Win64 folder, so plugins can still load with this switch off.",
        ),
        Some(ApiMode::Direct) if up && on => (WARN, "This run started without plugins."),
        Some(ApiMode::Direct) if up => (MUTED, "Plugins are off. This run started without them."),
        _ if on => (MUTED, "Plugins load the next time this server starts."),
        _ => (MUTED, "Plugins are off. The server starts without them."),
    }
}

/// Two words on this run, for the figures at the top of the ArkAPI page.
fn api_run(state: State, mode: Option<ApiMode>) -> &'static str {
    match (state, mode) {
        (State::Starting, None) => "Starting",
        (State::Starting | State::Running | State::Stopping, Some(ApiMode::Loader)) => "With plugins",
        (State::Starting | State::Running | State::Stopping, Some(ApiMode::Bypassed | ApiMode::Direct)) => "Without plugins",
        (State::Starting | State::Running | State::Stopping, _) => "Unknown",
        _ => "Not running",
    }
}

#[derive(Clone)]
struct ClusterFolderCache {
    edits: u64,
    endpoint: String,
    cluster_id: String,
    matching: Arc<Vec<std::path::PathBuf>>,
}

/// ASA v101.16 introduced the switch and enabled it on official Dragontopia servers.
fn hexagon_store_option(ui: &mut Ui, extra: &mut String, held: Option<&str>) -> bool {
    let hover = "On the next start, players cannot open the store or spend hexagons. This updates -DisableHexagonStore in Extra arguments.";
    flag_option(ui, extra, "-DisableHexagonStore", ["Disable the Hexagon Store", hover], held)
}

/// The game kicks nobody for idling without this flag, whatever KickIdlePlayersPeriod says:
/// https://ark.wiki.gg/wiki/Server_configuration
pub(super) const IDLE_KICK: &str = "-EnableIdlePlayerKick";
/// The game reads this from the command line only, never from an INI file:
/// https://ark.wiki.gg/wiki/Server_configuration
pub(super) const DESTROY_STRUCTURES: &str = "-AutoDestroyStructures";

pub(super) fn flag_on(extra: &str, flag: &str) -> bool {
    launch::argument_tokens(extra).any(|arg| is_flag(arg, flag))
}

fn is_flag(arg: &str, flag: &str) -> bool {
    let whole = arg.strip_prefix('"').and_then(|s| s.strip_suffix('"'));
    whole.map_or(arg, str::trim).eq_ignore_ascii_case(flag)
}

fn idle_kick_option(ui: &mut Ui, extra: &mut String, held: Option<&str>) -> bool {
    let hover = "From the next start, players who don't move or use anything are kicked after 1 hour, or after the Idle time before a kick set in Game settings. This updates -EnableIdlePlayerKick in Extra arguments.";
    flag_option(ui, extra, IDLE_KICK, ["Kick idle players", hover], held)
}

fn destroy_structures_option(ui: &mut Ui, extra: &mut String, held: Option<&str>) -> bool {
    let hover = "From the next start, structures whose tribe has been away too long are destroyed. Set how long with Auto Destroy Old Structures Multiplier in Game settings. This updates -AutoDestroyStructures in Extra arguments.";
    flag_option(ui, extra, DESTROY_STRUCTURES, ["Destroy abandoned structures", hover], held)
}

/// A switch for a flag in Extra arguments.
/// Keep one source of truth for manually supplied flags, imported profiles and older hosts.
fn flag_option(ui: &mut Ui, extra: &mut String, flag: &str, [label, hover]: [&str; 2], held: Option<&str>) -> bool {
    let mut on = false;
    let mut conflict = false;
    for arg in launch::argument_tokens(extra) {
        on |= is_flag(arg, flag);
        conflict |= arg
            .split_once('=')
            .is_some_and(|(name, _)| name.trim_matches('"').trim().eq_ignore_ascii_case(flag));
    }
    let warning = if conflict {
        Some(format!("In Advanced, use {flag} without the equals sign or a value."))
    } else if !extra.bytes().filter(|&b| b == b'"').count().is_multiple_of(2) {
        Some("Close the unmatched quote in Extra arguments under Advanced first.".to_owned())
    } else {
        None
    };
    let free = warning.is_none() && held.is_none();
    let switched = explained(tick_if(ui, free, &mut on, label).on_hover_text(hover), held).changed();
    if let Some(reason) = warning {
        ui.colored_label(WARN, reason);
    }
    if switched {
        if on {
            if !extra.is_empty() && !extra.ends_with(char::is_whitespace) {
                extra.push(' ');
            }
            extra.push_str(flag);
        } else {
            // Remove every spelling of the flag so duplicates cannot turn it back on.
            *extra = launch::argument_tokens(extra)
                .filter(|arg| !is_flag(arg, flag))
                .collect::<Vec<_>>()
                .join(" ");
        }
    }
    switched
}

/// `cpu_why` is why the cores can't be chosen on this host at all, `held` why this access key can't change any of it.
fn cpu_section(
    ui: &mut Ui,
    s: &mut Server,
    cores: &[u32],
    running: bool,
    use_cpu: bool,
    on_client: bool,
    [cpu_why, held]: [Option<&str>; 2],
) -> (bool, Option<(u64, Vec<u32>, u8)>) {
    let mut changed = false;
    let mut apply_cpu = None;
    section(
        ui,
        "Performance",
        if use_cpu {
            ""
        } else {
            "Turned off in App settings, so Windows decides."
        },
        |ui| {
            ui.add_enabled_ui(use_cpu, |ui| {
                form(ui, "performance", |ui| {
                    field(ui, "Priority", "Higher gives the server more of your PC's attention.", |ui| {
                        let current = PRIORITY_NAMES.get(s.priority as usize).copied().unwrap_or(PRIORITY_NAMES[0]);
                        let picker = ui.add_enabled_ui(held.is_none(), |ui| {
                            egui::ComboBox::from_id_salt("priority")
                                .selected_text(current)
                                .show_ui(ui, |ui| {
                                    for level in PRIORITY_ORDER {
                                        changed |= ui
                                            .selectable_value(&mut s.priority, level, PRIORITY_NAMES[level as usize])
                                            .changed();
                                    }
                                })
                                .response
                        });
                        explained(picker.inner, held);
                    });
                });
                if s.priority == 3 {
                    ui.label(RichText::new("Realtime can make the rest of your PC stop responding. High is safer.").color(WARN));
                }
                ui.add_space(4.0);
                ui.label("CPU cores the server may use");
                if let Some(why) = cpu_why {
                    ui.label(RichText::new(why).color(MUTED));
                } else {
                    let mut ticks = crate::process::ticked_cpus(s.cpu_mask, &s.cpu_extra, cores);
                    let mut edited = false;
                    let chips_key =
                        ui.make_persistent_id(("cpu-chips-height", &s.endpoint, ticks.len(), ui.available_width().round() as u32));
                    let known_height: Option<f32> = ui.data(|d| d.get_temp(chips_key));
                    let top = ui.cursor().top();
                    let clip = ui.clip_rect();
                    if let Some(height) = known_height.filter(|h| top + *h < clip.top() || top > clip.bottom()) {
                        let spacing = ui.spacing().item_spacing.y;
                        ui.allocate_space(egui::Vec2::new(ui.available_width(), (height - spacing).max(0.0)));
                    } else {
                        ui.horizontal_wrapped(|ui| {
                            ui.spacing_mut().item_spacing.x = 4.0;
                            ui.spacing_mut().button_padding.x = 8.0;
                            if held.is_some() {
                                ui.disable();
                            }
                            for (position, tick) in ticks.iter_mut().enumerate() {
                                let label = cpu_label(position);
                                if chip(ui, *tick, label.as_ref()) {
                                    *tick = !*tick;
                                    edited = true;
                                }
                            }
                        });
                        let measured = ui.cursor().top() - top;
                        ui.data_mut(|d| d.insert_temp(chips_key, measured));
                    }
                    // Said in words, as the cores themselves have no room for it.
                    if let Some(why) = held {
                        ui.label(RichText::new(why).color(MUTED));
                    }
                    ui.horizontal(|ui| {
                        let mut button = |text| explained(ui.add_enabled(held.is_none(), egui::Button::new(text)), held);
                        if button("All").on_hover_text("Let the server use every core").clicked() {
                            ticks.iter_mut().for_each(|tick| *tick = true);
                            edited = true;
                        }
                        if button("Invert").on_hover_text("Swap the ticked and unticked cores").clicked() {
                            ticks.iter_mut().for_each(|tick| *tick = !*tick);
                            edited = true;
                        }
                        if button("Clear").on_hover_text("Untick every core except the first").clicked() {
                            ticks.iter_mut().enumerate().for_each(|(position, tick)| *tick = position == 0);
                            edited = true;
                        }
                    });
                    let refused_id = ui.make_persistent_id("cpu-refused");
                    if edited {
                        let saved = crate::process::cpu_choice(cores, &ticks);
                        if let Some((mask, extra)) = &saved {
                            (s.cpu_mask, s.cpu_extra) = (*mask, extra.clone());
                            changed = true;
                        }
                        ui.data_mut(|data| data.insert_temp(refused_id, saved.is_none()));
                    }
                    let used = ticks.iter().filter(|tick| **tick).count();
                    if ui.data(|data| data.get_temp::<bool>(refused_id)).unwrap_or(false) {
                        ui.label(RichText::new("Keep at least one core ticked.").color(WARN));
                    } else if used == ticks.len() {
                        ui.label(RichText::new("The server may use every core.").small().color(MUTED));
                    } else {
                        ui.label(
                            RichText::new(format!("The server may use {used} of {} cores.", ticks.len()))
                                .small()
                                .color(MUTED),
                        );
                    }
                    // Settings made on a bigger PC can name cores this one lacks.
                    if let Some(note) = crate::process::missing_note(cores, s.cpu_mask, &s.cpu_extra, running) {
                        ui.label(RichText::new(note).small().color(WARN));
                    }
                }
                let can_apply = running && !on_client;
                let apply = ui.add_enabled(can_apply, egui::Button::new("Apply to the running server now"));
                let why_apply = if let Some(why) = held {
                    why
                } else if on_client {
                    "The host applies CPU settings when you save your changes."
                } else {
                    "Start the server first. Your choices are also applied at every start."
                };
                if apply.on_disabled_hover_text(why_apply).clicked() {
                    apply_cpu = Some((s.cpu_mask, s.cpu_extra.clone(), s.priority));
                }
            });
        },
    );
    (changed, apply_cpu)
}

impl App {
    /// Looks the addresses up away from the window, as that can wait on the network.
    fn load_addresses(&mut self) {
        let (sender, receiver) = std::sync::mpsc::channel();
        let started = std::thread::Builder::new().name("server-addresses".into()).spawn(move || {
            let _ = sender.send(crate::net::server_addresses());
            super::redraw::wake();
        });
        match started {
            Ok(_) => self.ip_loading = Some(receiver),
            Err(e) => self.engine.toast_error(format!("Could not start the address lookup: {e}")),
        }
    }

    pub(super) fn launch_options(&mut self, ui: &mut Ui, index: usize) {
        if let Some(loading) = &self.ip_loading {
            match loading.try_recv() {
                Ok(addresses) => {
                    self.ip_choices = addresses;
                    self.ip_loading = None;
                }
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    self.ip_loading = None;
                    self.engine
                        .toast_error("The server address lookup stopped. Select Refresh to try again.");
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => {}
            }
        }
        // On a host's screens the addresses and cores are the host's, as it reports them; never this PC's.
        let facts = self.client_host_facts(false);
        if let Some(facts) = &facts {
            self.ip_choices.clone_from(&facts.addresses);
        }
        let pc = facts.as_ref().map_or_else(|| "this PC".to_owned(), |facts| facts.name.clone());
        let looking = facts.as_ref().map_or(self.ip_loading.is_some(), |facts| !facts.read);
        let mut refresh_addresses = facts.is_none() && self.ip_choices.is_empty() && self.ip_loading.is_none() && !self.ip_looked;
        let mut changed = false;
        let mut browse = false;
        // The app reaches a running server through these, so changing them mid-run would cut it off.
        let state = self.engine.state_of(index);
        let (stopped, running) = (state == Some(State::Stopped), state == Some(State::Running));
        // Read before the settings are locked: where both are held, the settings are locked first and the live state second.
        let public = match &facts {
            Some(facts) => facts.public.clone(),
            None => lock(&self.engine.public_ip).clone(),
        };
        let cores: Vec<u32> = match &facts {
            Some(facts) => facts.cores.clone(),
            None => crate::process::cpus().iter().map(|cpu| cpu.index()).collect(),
        };
        let mut apply_cpu = None;
        let mut want_udp = false;
        let locked = self.locked;
        let on_client = self.on_client();
        let cpu_why = self.client_field_why("cpu_mask");
        let [cpu_held, firewall_held, cluster_held, extra_held] =
            ["cpu_mask", "firewall_rule", "cluster_dir", "extra_args"].map(|field| self.client_field_refusal(field));
        // Read shared settings without taking a mutable borrow, so scrolling doesn't bump `config_edits`.
        let (use_cpu, hide) = {
            let config = self.engine.config();
            (config.use_cpu_settings, config.hide_public_ip)
        };
        let edits = crate::hang::config_edits();
        let Some((base, mut server)) = self.edit_copy(index) else { return };
        let endpoint = server.endpoint.clone();
        // Keep section navigation available even when running locks the actual settings.
        let sections = ["Network", "Players", "Cluster", "Gameplay", "Performance", "Advanced", "Wipes"];
        let mut jump = jump_bar(ui, &sections).map(|i| sections[i]);
        if (server.wipe_tinker_exploit || server.wipe_tinker_exploit_no_dinos || server.clear_item_traits)
            && banner(ui, WARN, "A one-time wipe will run at the next start.", Some("Review wipes"))
        {
            jump = Some("Wipes");
        }
        let anchor = |ui: &mut Ui, label| {
            if jump == Some(label) {
                ui.scroll_to_cursor(Some(egui::Align::Min));
            }
        };
        egui::ScrollArea::vertical().auto_shrink(false).show(ui, |ui| {
            let s = &mut server;
            // Inside the scroll area, so the wheel and scrollbar still work while the values are locked.
            ui.add_enabled_ui(!locked, |ui| {
            anchor(ui, "Network");
            section(ui, "Network", if stopped { "Give each server its own ports. Leave Server IP on Automatic unless you need a specific network adapter." } else { "Stop the server to change network settings." }, |ui| {
              ui.add_enabled_ui(stopped, |ui| {
                // The form reserves 194 points for its label column and gap.
                let ip_width = ((ui.available_width() - 310.0) / 2.0).clamp(96.0, 150.0);
                form(ui, "network", |ui| {
                    field(ui, "Game port", "Players connect here (UDP).", |ui| changed |= number(ui, amount(&mut s.port).range(1024..=65535)).changed());
                    field(ui, "Console port (RCON)", "How this app talks to the running server, for commands and safe shutdowns.", |ui| changed |= number(ui, amount(&mut s.rcon_port).range(1024..=65535)).changed());
                    field(ui, "Data port (UDP)", "Optional. Passed to the game as -UDPSocketPort, for Steam networking. Give each server its own, such as 27015, 27016 and so on. It can't match any server's game port or data port.", |ui| {
                        ui.horizontal(|ui| {
                            let mut set = s.udp_port.is_some();
                            if tick(ui, &mut set, "Use a custom data port").changed() {
                                // A free one is looked for only now, below, not on every frame.
                                want_udp = set;
                                if !set {
                                    s.udp_port = None;
                                    changed = true;
                                }
                            }
                            if let Some(port) = s.udp_port.as_mut() {
                                changed |= number(ui, amount(port).range(1024..=65535)).changed();
                            }
                        });
                    });
                    field(ui, "Server IP", "Only for PCs with several network addresses. Usually left empty.", |ui| ui.vertical(|ui| {
                        ui.horizontal_wrapped(|ui| {
                            let masked = hide && public.as_deref().is_some_and(|ip| ip == s.multihome_ip.trim());
                            changed |= ui.add(egui::TextEdit::singleline(&mut s.multihome_ip).hint_text("Automatic").desired_width(ip_width).password(masked)).changed();
                            let picker = egui::ComboBox::from_id_salt("server-ip").width(ip_width).selected_text("Choose IP").show_ui(ui, |ui| {
                                for address in &self.ip_choices {
                                    let shown = if hide && public.as_deref() == Some(address.as_str()) { crate::net::shown_ip(address, true) } else { address.clone() };
                                    changed |= ui.selectable_value(&mut s.multihome_ip, address.clone(), shown).changed();
                                }
                                if self.ip_choices.is_empty() {
                                    ui.label(RichText::new(if looking { "Looking for addresses…" } else { "No addresses found. Try Refresh." }).color(MUTED));
                                }
                                ui.separator();
                                changed |= ui.selectable_value(&mut s.multihome_ip, String::new(), "Automatic").changed();
                            });
                            picker.response.on_hover_ui(|ui| {
                                ui.label(format!("The game can only use an address that belongs to {pc}. Your public address belongs to your router, so it isn't offered here."));
                            });
                            if ui.add_enabled(self.ip_loading.is_none(), egui::Button::new(if self.ip_loading.is_some() { "Looking…" } else { "Refresh" })).on_hover_ui(|ui| {
                                ui.label(format!("Look for {pc}'s addresses again"));
                            }).on_disabled_hover_text("Still looking").clicked() {
                                refresh_addresses = true;
                            }
                        });
                        // Shown for information only, and only when it isn't one of this PC's own addresses.
                        if let Some(ip) = public.as_deref().filter(|ip| !self.ip_choices.iter().any(|own| own == ip)) {
                            ui.label(RichText::new(format!("Your public address is {}. Players use it to reach you. It can't go in this box.", crate::net::shown_ip(ip, hide))).small().color(MUTED));
                        }
                    }).inner);
                });
                if [s.port, s.rcon_port].into_iter().chain(s.udp_port).any(|port| port < 1024) {
                    ui.label(RichText::new("A port under 1024 is kept for Windows and other services. Pick one from 1024 up.").color(WARN));
                }
                // Windows' dynamic range, which any program's connection can be given a port from.
                if [s.port, s.rcon_port].into_iter().chain(s.udp_port).any(|port| port >= 49152) {
                    ui.label(RichText::new("Windows gives ports from 49152 up to other programs, so a server on one can fail to start. A lower port is safer.").color(WARN));
                }
                changed |= tick(ui, &mut s.rcon_enabled, "Allow console access (needed for safe shutdowns)").changed();
                // A host that can't open game ports itself keeps the stored value and says why instead.
                match self.client_field_why("firewall_rule") {
                    Some(why) => drop(ui.label(RichText::new(why).color(MUTED))),
                    None => {
                        let held = firewall_held.as_deref();
                        let rule = tick_if(ui, held.is_none(), &mut s.firewall_rule, "Add a Windows Firewall rule on start");
                        changed |= explained(rule, held).changed();
                    }
                }
              });
            });
            anchor(ui, "Players");
            section(ui, "Players", "", |ui| {
                form(ui, "players", |ui| {
                    field(ui, "Max players", "", |ui| changed |= number(ui, amount(&mut s.max_players).range(1..=255)).changed());
                });
                ui.label("Who can join (choose one or more)");
                ui.horizontal_wrapped(|ui| {
                    for (code, label) in PLATFORMS {
                        let on = s.platforms.iter().any(|p| p == code);
                        // At least one has to stay on, or nobody could join.
                        let last = on && !s.platforms.iter().any(|p| p != code);
                        let clicked = chip(ui, on, label);
                        if clicked && last {
                            self.engine.toast("At least one has to stay on, or nobody could join");
                        }
                        if clicked && !last {
                            s.platforms.retain(|p| p != code);
                            if !on {
                                s.platforms.push(code.to_string());
                            }
                            changed = true;
                        }
                    }
                });
                changed |= tick(ui, &mut s.battleye, "Use BattlEye anti-cheat").on_hover_text("Blocks known cheats. Players need BattlEye installed to join.").changed();
            });
            anchor(ui, "Cluster");
            section(ui, "Cluster", "Link servers so players can move characters and dinos between them.", |ui| {
                // Leave room for the labelled Copy button and the longer Replace it confirmation.
                let id_width = (ui.available_width() - 406.0).clamp(104.0, 320.0);
                form(ui, "cluster", |ui| {
                    field(ui, "Cluster ID", "Use the same ID on every server in the cluster. Leave empty for no cluster.", |ui| {
                        ui.horizontal(|ui| {
                            changed |= ui.add(egui::TextEdit::singleline(&mut s.cluster_id).desired_width(id_width).hint_text("No cluster")).changed();
                            if !s.cluster_id.trim().is_empty() && icon_button(ui, icon::COPY, "Copy ID", Look::Plain)
                                .on_hover_text("Copy the cluster ID to use on another server").clicked() {
                                ui.ctx().copy_text(s.cluster_id.clone());
                                self.engine.toast("Cluster ID copied");
                            }
                            // A cluster ID that is already set links servers, so replacing it asks for a second click.
                            let made = if s.cluster_id.trim().is_empty() {
                                ui.button("New ID").on_hover_text("Makes a random ID. Copy it to every other server in the cluster.").clicked()
                            } else {
                                second_click(ui, ("new-cluster-id", &s.endpoint, &s.cluster_id), "New ID", "Replace it")
                            };
                            if made {
                                s.cluster_id = new_cluster_id();
                                changed = true;
                            }
                        });
                    });
                    field(ui, "Shared folder", "Leave empty for the host default. ARK adds clusters and the cluster ID.", |ui| {
                        ui.vertical(|ui| {
                            let held = cluster_held.as_deref();
                            let edit = ui.add_enabled_ui(held.is_none(), |ui| folder_field(ui, &mut s.cluster_dir, &mut browse)).inner;
                            changed |= explained(edit, held).changed();
                            if s.cluster_dir.trim().is_empty() && !s.inherited_cluster_dir.is_empty() {
                                ui.label(RichText::new(format!("Using {}", s.inherited_cluster_dir)).color(MUTED));
                            }
                        });
                    });
                });
                if let Some(warning) = cluster_path_warning(&s.cluster_dir, self.client_host_os().as_deref()) {
                    ui.label(RichText::new(warning).color(WARN));
                }
                if !s.cluster_id.trim().is_empty() && s.cluster_dir.trim().is_empty() && !s.inherited_cluster_dir.is_empty() {
                    let cluster_cache_id = ui.make_persistent_id("cluster-folder-cache");
                    let matching = ui
                        .data(|d| d.get_temp::<ClusterFolderCache>(cluster_cache_id))
                        .filter(|c| c.edits == edits && c.endpoint == s.endpoint && c.cluster_id == s.cluster_id)
                        .map(|c| Arc::clone(&c.matching))
                        .unwrap_or_else(|| {
                            let found: Vec<std::path::PathBuf> = {
                                let config = self.engine.config();
                                config
                                    .servers
                                    .iter()
                                    .enumerate()
                                    .filter(|(i, member)| *i != index && member.cluster_id == s.cluster_id)
                                    .map(|(_, member)| crate::launch::cluster_place(member).1)
                                    .collect::<std::collections::BTreeSet<_>>()
                                    .into_iter()
                                    .collect()
                            };
                            let found = Arc::new(found);
                            ui.data_mut(|d| {
                                d.insert_temp(
                                    cluster_cache_id,
                                    ClusterFolderCache {
                                        edits,
                                        endpoint: s.endpoint.clone(),
                                        cluster_id: s.cluster_id.clone(),
                                        matching: Arc::clone(&found),
                                    },
                                );
                            });
                            found
                        });
                    if matching.len() > 1 {
                        ui.colored_label(WARN, "Servers with this cluster ID use different folders. Check each member before starting.");
                    } else if let Some(path) = matching.first().filter(|path| !path.as_os_str().is_empty() && path.as_path() != std::path::Path::new(&s.inherited_cluster_dir)) {
                        ui.colored_label(WARN, format!("Other members use {}. Transfers need the same folder.", path.display()));
                        let held = cluster_held.as_deref();
                        let button = egui::Button::new("Use the existing cluster folder");
                        if explained(ui.add_enabled(held.is_none(), button), held).clicked() {
                            s.cluster_dir = path.display().to_string();
                            changed = true;
                        }
                    }
                }
            });
            anchor(ui, "Gameplay");
            section(ui, "Gameplay", "", |ui| {
                changed |= tick(ui, &mut s.force_respawn_dinos, "Replace all wild dinos on every start").changed();
                changed |= tick(ui, &mut s.no_wild_babies, "No wild babies").changed();
                changed |= hexagon_store_option(ui, &mut s.extra_args, extra_held.as_deref());
                changed |= idle_kick_option(ui, &mut s.extra_args, extra_held.as_deref());
                changed |= destroy_structures_option(ui, &mut s.extra_args, extra_held.as_deref());
                let mut colours = s.event_colour_chance.is_some();
                if tick(ui, &mut colours, "Change how often event colours appear on dinos").changed() {
                    s.event_colour_chance = colours.then_some(0.5);
                    changed = true;
                }
                if let Some(chance) = s.event_colour_chance.as_mut() {
                    changed |= ui.add(egui::Slider::new(chance, 0.0..=1.0).text("chance")).changed();
                }
            });
            anchor(ui, "Performance");
            let why = [cpu_why, cpu_held.as_deref()];
            let (cpu_changed, cpu_request) = cpu_section(ui, s, &cores, running, use_cpu, on_client, why);
            changed |= cpu_changed;
            apply_cpu = cpu_request;
            // Memoize option warnings and the rendered command line so scrolling doesn't rebuild them every frame.
            let mask = public.as_deref().filter(|_| hide);
            let day=chrono::Local::now().date_naive();
            ui.ctx().request_repaint_after(std::time::Duration::from_secs(30));
            let cache_id = ui.make_persistent_id("launch-line-cache");
            let cached: Option<LaunchLineCache> = (!changed)
                .then(|| ui.data(|d| d.get_temp::<LaunchLineCache>(cache_id)))
                .flatten()
                .filter(|c| c.day == day && c.edits == edits && c.endpoint == s.endpoint && c.mask.as_deref() == mask);
            anchor(ui, "Advanced");
            section(ui, "Advanced", "Extra arguments, server commands and automatic mod downloads.", |ui| {
                let mut extra_changed = false;
                form(ui, "advanced", |ui| {
                    field(ui, "Extra arguments", "Added to the command line. Each starts with a dash or a question mark. A matching option is replaced.", |ui| {
                    let held = extra_held.as_deref();
                    if launch::has_password_option(&s.extra_args) {
                        let button = egui::Button::new("Remove password arguments");
                        if explained(ui.add_enabled(held.is_none(), button), held).clicked() {
                            s.extra_args = launch::clean_extra_args(&s.extra_args);
                            extra_changed = true;
                        }
                    } else {
                        let mut draft = s.extra_args.clone();
                        let edit = ui.add_enabled_ui(held.is_none(), |ui| wide_text(ui, &mut draft)).inner;
                        let edit = explained(spoken(edit, "Extra arguments"), held);
                        if edit.changed() {
                            if launch::has_password_option(&draft) {
                                ui.memory_mut(|memory| memory.surrender_focus(edit.id));
                                ui.ctx().request_discard("rejected password argument");
                                self.engine.toast("Password argument rejected. Set admin and join passwords on Overview.");
                            } else {
                                s.extra_args = draft;
                                extra_changed = true;
                            }
                        }
                    }
                        changed |= extra_changed;
                        let warnings = if !extra_changed {
                            cached.as_ref().map(|c| Arc::clone(&c.warnings))
                        } else {
                            None
                        }
                        .unwrap_or_else(|| Arc::new(launch::option_warnings(s)));
                        for warning in warnings.iter() {
                            ui.label(RichText::new(warning).small().color(WARN));
                        }
                    });
                    field(ui, "Command when a countdown starts", "Sent to the console.", |ui| changed |= wide_text(ui, &mut s.countdown_command).changed());
                    field(ui, "Command before stopping", "Sent just before the world saves.", |ui| changed |= wide_text(ui, &mut s.shutdown_command).changed());
                });
                changed |= tick(ui, &mut s.auto_managed_mods, "Let the server download its own mods").changed();
                changed |= tick(ui, &mut s.no_game_analytics, "Turn off game analytics").changed();
                changed |= tick(ui, &mut s.no_hang_detection, "Do not stop the server for a slow start").on_hover_text("Normally the server shuts itself down if starting takes over 45 minutes. Helps with big saves or slow PCs.").changed();
                changed |= tick(ui, &mut s.no_anti_speed_hack, "Turn off speed hack detection").on_hover_text("Speed hack detection is on by default. Tick this to switch it off.").changed();
                changed |= tick(ui, &mut s.clamp_item_quality, "Cap item and blueprint quality").on_hover_text("Applies the quality caps from your GameUserSettings.ini to spawned and tinkered items.").changed();
                changed |= tick(ui, &mut s.broadcast_mod, "Use a broadcast mod for broadcasts").changed();
                if s.broadcast_mod {
                    form(ui, "broadcast", |ui| {
                        field(ui, "Mod ID", "Added to the server if it's missing.", |ui| changed |= number(ui, amount(&mut s.broadcast_mod_id)).changed());
                        field(ui, "Command", "Sent with your message after it.", |ui| changed |= wide_text(ui, &mut s.broadcast_command).changed());
                    });
                }
                changed |= tick(ui, &mut s.hide_from_status, "Leave this server off the Discord status board").changed();
                changed |= tick(ui, &mut s.omit_start, "Leave the word start out of the command line").changed();
                changed |= tick(ui, &mut s.skip_multi, "Leave this server out of Start all, Stop all and Update all").changed();
                ui.add_space(4.0);
                ui.label(RichText::new("Command line").small().strong().color(MUTED));
                // Masked like the Server IP box, as the line holds that address too.
                let shown = if !changed {
                    cached.as_ref().map(|c| Arc::clone(&c.shown))
                } else {
                    None
                }
                .unwrap_or_else(|| {
                    let warnings = Arc::new(launch::option_warnings(s));
                    let shown = Arc::new(launch::shown_line(&launch::arguments(s), mask));
                    if !changed {
                        ui.data_mut(|d| {
                            d.insert_temp(
                                cache_id,
                                LaunchLineCache {
                                    edits,
                                    day,
                                    endpoint: s.endpoint.clone(),
                                    mask: mask.map(str::to_owned),
                                    warnings,
                                    shown: Arc::clone(&shown),
                                },
                            );
                        });
                    }
                    shown
                });
                ui.add(egui::Label::new(RichText::new(shown.as_str()).monospace().size(scale::SMALL).color(MUTED)).wrap());
            });
            anchor(ui, "Wipes");
            section(ui, "One-time wipes", "Back up the world first. Each selected action runs once at the next start, then switches off.", |ui| {
                changed |= tick(ui, &mut s.wipe_tinker_exploit, "Wipe items and creatures made with the tinker exploit").on_hover_text("Uses official limits unless GameUserSettings.ini says otherwise.").changed();
                changed |= tick(ui, &mut s.wipe_tinker_exploit_no_dinos, "Wipe tinker exploit items only, skip creatures").on_hover_text("Starts faster than the full wipe above.").changed();
                changed |= tick(ui, &mut s.clear_item_traits, "Clear all item traits").on_hover_text("Removes traits gained through an exploit.").changed();
                if s.wipe_tinker_exploit && s.wipe_tinker_exploit_no_dinos {
                    ui.colored_label(WARN, "Both wipes are selected. Turn off the first option to keep creatures.");
                }
            });
            });
        });
        let write_edits = changed && !self.locked;
        self.keep_edits(index, base, server, write_edits, |before, after, stored| {
            put_back!(
                before, after => stored;
                port, rcon_port, udp_port, multihome_ip, rcon_enabled, firewall_rule,
                max_players, platforms, battleye, cluster_id, cluster_dir,
                force_respawn_dinos, no_wild_babies, event_colour_chance,
                priority, cpu_mask, cpu_extra,
                extra_args, countdown_command, shutdown_command,
                auto_managed_mods, no_game_analytics, no_hang_detection, no_anti_speed_hack,
                clamp_item_quality, wipe_tinker_exploit, wipe_tinker_exploit_no_dinos, clear_item_traits,
                broadcast_mod, broadcast_mod_id, broadcast_command,
                hide_from_status, omit_start, skip_multi
            );
        });
        let mut extra_changed = false;
        if want_udp && !self.locked {
            // Not a port a running server still uses from before an edit, either.
            let busy = self.engine.running_ports();
            let mut config = self.engine.config();
            let free = config.free_udp_port(&busy);
            if let Some(s) = config
                .servers
                .get_mut(index)
                .filter(|s| s.endpoint == endpoint && s.udp_port.is_none())
            {
                s.udp_port = Some(free);
                extra_changed = true;
            }
        }
        // A host applies CPU settings to its own running server when it takes the edit.
        if let Some((mask, extra, priority)) = apply_cpu.filter(|_| !self.locked && !self.on_client()) {
            if self.engine.config().servers.get(index).is_some_and(|s| s.endpoint == endpoint) {
                self.engine.apply_cpu(index, mask, &extra, priority);
            }
        }
        // Keyed by the server, not its place in the list, so a result never lands on a neighbour.
        if let Some(path) = pick_folder_later(ui, ("cluster-folder", endpoint.as_str()), browse && !self.locked).filter(|_| !self.locked) {
            if let Some(s) = self.engine.config().servers.iter_mut().find(|s| s.endpoint == endpoint) {
                s.cluster_dir = path;
                extra_changed = true;
            }
        }
        if refresh_addresses {
            self.ip_looked = true;
            if self.on_client() {
                self.client_host_facts(true);
            } else {
                self.load_addresses();
            }
        }
        if extra_changed && !self.locked {
            self.profile_touched();
        }
    }

    pub(super) fn server_api_page(&mut self, ui: &mut Ui, index: usize) {
        if self.on_client() {
            // The host's own install, which it reads, installs and removes itself.
            egui::ScrollArea::vertical()
                .auto_shrink(false)
                .show(ui, |ui| self.client_server_api(ui, index));
            return;
        }
        if Engine::API_BYPASS_SUPPORTED && self.plugin_manager(ui, index) {
            return;
        }
        egui::ScrollArea::vertical()
            .auto_shrink(false)
            .show(ui, |ui| self.server_api(ui, index));
    }

    /// Saves one ArkAPI switch, unless the profile or its folder changed while it was drawn.
    fn set_api_option(&mut self, index: usize, server: &Server, set: impl FnOnce(&mut Server)) {
        let mut config = self.engine.config();
        let Some(s) = config
            .servers
            .get_mut(index)
            .filter(|s| s.endpoint == server.endpoint && s.folder == server.folder)
        else {
            return;
        };
        set(s);
        drop(config);
        self.touched();
    }

    /// The ArkAPI card above the plugin list. True when the user asks for the ArkAPI tab.
    /// `plugins_on` is whether any plugin is turned on.
    pub(super) fn arkapi_strip(&mut self, ui: &mut Ui, index: usize, plugins_on: bool) -> bool {
        let Some(server) = self.view_of(index) else { return false };
        let Some((state, mode, problem)) = self
            .engine
            .live()
            .get(index)
            .map(|entry| (entry.state, launched_mode(entry), entry.api_problem.clone()))
        else {
            return false;
        };
        let installed = api_installed(ui, &server);
        let proxy = api_side_loader(ui, &server);
        let mut options = false;
        card(ui, |ui| {
            let text = if installed == Some(false) {
                let reason = api_change_block(&server, state);
                let mut notes = vec![(MUTED, "A free add-on that loads plugins when your server starts.")];
                if server.use_server_api {
                    notes[0] = (
                        WARN,
                        "This server is set to load plugins, so it can't start until ArkAPI is installed.",
                    );
                }
                notes.extend(reason.map(|reason| (MUTED, reason)));
                let badge = |painter: &egui::Painter, rect| paint_mark(painter, rect, icon::API, false);
                item_head(ui, badge, "Plugins need ArkAPI", None, &notes, 124.0, |ui| {
                    if ui
                        .add_enabled(reason.is_none(), styled("Install ArkAPI", Look::Primary))
                        .on_disabled_hover_text(reason.unwrap_or_default())
                        .clicked()
                    {
                        self.engine.install_api(index);
                    }
                })
            } else {
                // Drawn while the disk is still being asked too, so nothing moves when it answers.
                let on = server.use_server_api;
                let up = matches!(state, State::Starting | State::Running | State::Stopping);
                let outlook = if installed.is_none() {
                    (MUTED, CHECKING)
                } else if plugins_on && !on && !proxy && (!up || mode == Some(ApiMode::Direct)) {
                    (WARN, "Load plugins is off, so your plugins won't load. Turn it on here.")
                } else {
                    api_outlook(state, mode, on, proxy)
                };
                let held = if installed.is_none() {
                    Some(CHECKING)
                } else {
                    (state == State::Busy || state.is_steam_job()).then_some(FILE_WORK)
                };
                let title = format!("ArkAPI {}", server.api_version);
                let badge = |painter: &egui::Painter, rect| paint_mark(painter, rect, icon::API, on);
                let mut changed = false;
                let mut set = on;
                let text = item_head(ui, badge, title.trim_end(), None, &[outlook], 146.0, |ui| {
                    changed = ui
                        .add_enabled_ui(held.is_none(), |ui| switch(ui, &mut set, LOAD_PLUGINS))
                        .inner
                        .on_hover_text(LOAD_PLUGINS)
                        .on_disabled_hover_text(held.unwrap_or_default())
                        .changed();
                    ui.add(egui::Label::new(RichText::new("Load plugins").color(MUTED)).selectable(false));
                });
                if changed {
                    self.set_api_option(index, &server, |s| s.use_server_api = set);
                }
                text
            };
            let open = spoken(ui.interact(text, ui.scope_id().with("arkapi"), egui::Sense::click()), "Open ArkAPI")
                .on_hover_text("Update, remove or repair ArkAPI")
                .on_hover_cursor(egui::CursorIcon::PointingHand);
            if open.has_focus() {
                ui.painter()
                    .rect_stroke(text.expand(3.), 5., egui::Stroke::new(1., ACCENT), egui::StrokeKind::Inside);
            }
            options = open.clicked();
        });
        if let Some(problem) = &problem {
            options |= banner(ui, WARN, problem, Some("See ArkAPI"));
        }
        options
    }

    fn server_api(&mut self, ui: &mut Ui, index: usize) {
        let Some(server) = self.engine.server(index) else { return };
        let (latest, problem, state, mode, generation, waiting, game_update) = {
            let live = self.engine.live();
            let Some(entry) = live.get(index) else { return };
            let waiting = if entry.update_due(&server) {
                Some("Finish the pending game update first.")
            } else if entry.after_stop || entry.start_retry.is_some() || entry.restart_wanted.is_some() || entry.bulk_restart.is_some() {
                Some("Wait for the pending start or restart to finish.")
            } else {
                None
            };
            (
                entry.api_latest.clone(),
                entry.api_problem.clone(),
                entry.state,
                launched_mode(entry),
                entry.run_generation,
                waiting,
                entry.update_available,
            )
        };
        let has_folder = !server.folder.trim().is_empty();
        let installed = api_installed(ui, &server);
        let folder_exists = has_folder && super::overview::on_disk_later(ui, server.win64(), Entry::Folder);
        let proxy = api_side_loader(ui, &server);
        let file_work = state == State::Busy || state.is_steam_job();
        let blocked = api_change_block(&server, state);
        let mut use_api = server.use_server_api;
        let mut update_api = server.auto_update_api;
        let mut fallback = server.api_cache_fallback;

        if !has_folder && banner(ui, WARN, NO_FOLDER, Some("Open Overview")) {
            self.open_page(super::Page::Overview);
            return;
        }
        if let Some(problem) = &problem {
            banner(ui, WARN, problem, None);
        }
        let missing = installed == Some(false) && has_folder;
        card(ui, |ui| {
            // Newer releases are only looked for while plugins load, and a failed check leaves the old answer behind.
            let known = latest.as_deref().filter(|_| server.use_server_api && problem.is_none());
            let (status, install_next) = api_pill(installed, &server.api_version, known);
            let badge = |painter: &egui::Painter, rect| paint_mark(painter, rect, icon::API, installed == Some(true));
            let task = if installed == Some(false) { "install" } else { "update or remove" };
            let wait = blocked
                .filter(|_| has_folder)
                .map(|why| format!("To {task} ArkAPI, {}", why.to_lowercase()));
            let mut notes = vec![(MUTED, "A free add-on that loads plugins when your server starts.")];
            if missing && use_api {
                notes.push((
                    WARN,
                    "This server can't start until ArkAPI is installed. Install it, or turn off Load plugins below.",
                ));
            }
            notes.extend(wait.as_deref().map(|wait| (MUTED, wait)));
            let reason = blocked.or_else(|| installed.is_none().then_some(CHECKING));
            item_head(ui, badge, "ArkAPI", status, &notes, 210.0, |ui| {
                row_menu(ui, "arkapi-tools", "ArkAPI", |ui| {
                    if menu_item_if(ui, folder_exists, "Open folder", "The folder doesn't exist yet") {
                        let folder = api_folder_to_open(&server);
                        self.open_folder(&folder.to_string_lossy());
                    }
                    if installed == Some(true) && menu_danger(ui, reason.is_none(), "Remove...", reason.unwrap_or_default()) {
                        self.dialog = Some(Dialog::RemoveApi(index, Box::new(server.clone())));
                    }
                });
                let label = if installed == Some(false) {
                    "Install ArkAPI"
                } else {
                    "Update ArkAPI"
                };
                let look = if install_next { Look::Primary } else { Look::Plain };
                if icon_button_if(ui, reason.is_none(), icon::UPDATE, label, look)
                    .on_hover_text("Downloads the newest release and installs it over this one.")
                    .on_disabled_hover_text(reason.unwrap_or_default())
                    .clicked()
                {
                    self.engine.install_api(index);
                }
            });
            // Drawn while the disk is still being asked too, so nothing below moves when it answers.
            if installed != Some(false) && has_folder {
                ui.separator();
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing.x = 28.0;
                    let version = if server.api_version.is_empty() {
                        "Unknown"
                    } else {
                        &server.api_version
                    };
                    fact_tile(ui, "Installed", version);
                    let newest = if server.use_server_api {
                        latest.as_deref().unwrap_or("Not checked yet")
                    } else {
                        "Not checked"
                    };
                    fact_tile(ui, "Newest", newest);
                    fact_tile(ui, "This run", api_run(state, mode));
                });
            }
        });
        section(ui, "When the server starts", "", |ui| {
            let outlook = api_outlook(state, mode, use_api, proxy);
            let outlook = if missing { &[][..] } else { &[outlook][..] };
            if option_switch(ui, !file_work, &mut use_api, LOAD_PLUGINS, outlook)
                .on_disabled_hover_text(FILE_WORK)
                .changed()
            {
                self.set_api_option(index, &server, |s| s.use_server_api = use_api);
            }
            ui.separator();
            let mut notes = vec![(
                MUTED,
                "Checks every 30 minutes. A running server restarts to install an update, after its usual warning.",
            )];
            if update_api && !use_api {
                notes.push((WARN, "ArkAPI won't update itself while plugins are off."));
            }
            if update_api && !server.auto_update {
                notes.push((
                    WARN,
                    "ArkAPI won't update itself until automatic game updates are on. Turn those on in Updates and crashes.",
                ));
            }
            if option_switch(ui, !file_work, &mut update_api, "Update ArkAPI automatically", &notes)
                .on_disabled_hover_text(FILE_WORK)
                .changed()
            {
                self.set_api_option(index, &server, |s| s.auto_update_api = update_api);
            }
        });

        let id = ui.make_persistent_id(("skip-api", &server.endpoint, &server.folder, generation));
        let manual = Engine::API_BYPASS_SUPPORTED && use_api && !proxy;
        let game_missing = manual && has_folder && known_on_disk(ui, server.server_exe(), Entry::File) == Some(false);
        let blocked = blocked
            .or(waiting)
            .or(game_missing.then_some("Install the game server on Overview first."));
        if !manual || blocked.is_some() {
            ui.data_mut(|d| d.remove::<std::time::Instant>(id));
        }
        let start = Engine::API_BYPASS_SUPPORTED && (proxy || manual || fallback);
        let check = Engine::API_BYPASS_SUPPORTED && installed == Some(true);
        if start || check {
            section(ui, "If the server won't start", "", |ui| {
                if proxy {
                    banner(
                    ui,
                    WARN,
                    "The Hub can't start this server without plugins while Version.dll is in its Win64 folder. That file can load them by itself.",
                    None,
                );
                }
                if manual {
                    self.api_start_once(ui, index, &server, generation, id, blocked);
                    ui.separator();
                }
                if manual || fallback {
                    let mut notes = Vec::new();
                    if !manual {
                        notes.push((
                            WARN,
                            if proxy {
                                "This is paused while Version.dll is there."
                            } else {
                                "This is paused while plugins are off."
                            },
                        ));
                    } else {
                        notes.push((MUTED, "For ArkAPI 2.11. If it can't download the files it needs after at least 3 tries over 5 minutes, and has no working copy, the Hub stops the server and starts it once without plugins."));
                        if fallback && !launch::armed_one_shots(&server).is_empty() {
                            notes.push((WARN, "This is paused while one-time launch options are selected."));
                        } else if fallback && server.auto_start {
                            notes.push((
                                MUTED,
                                "If that start fails too, Keep running pauses until you start the server yourself.",
                            ));
                        }
                    }
                    if option_switch(
                        ui,
                        !file_work,
                        &mut fallback,
                        "If ArkAPI gets stuck, try once without plugins",
                        &notes,
                    )
                    .on_disabled_hover_text(FILE_WORK)
                    .changed()
                    {
                        self.set_api_option(index, &server, |s| s.api_cache_fallback = fallback);
                    }
                }
                if check {
                    if manual || fallback {
                        ui.separator();
                    }
                    self.api_health_panel(ui, &server, file_work, game_update);
                }
            });
        }
        if installed == Some(false) && ui.link("Looking for CurseForge mods? Open Mods").clicked() {
            self.open_page(super::Page::Mods);
        }
    }

    fn api_health_panel(&self, ui: &mut Ui, server: &Server, busy: bool, update: bool) {
        use crate::engine::api_health::Health;
        let (checking, last) = self.engine.api_health_status(server);
        const TITLE: &str = "Download check";
        let help = "ArkAPI downloads files made for your exact game version. If it gets stuck, check whether those downloads work.";
        let why_not = if !crate::engine::api_health::downloads_cache(&server.api_version) {
            Some("This check needs ArkAPI 2.11 or later, and the Hub hasn't confirmed that this server has it.")
        } else if busy {
            Some("Waiting for the current file task to finish.")
        } else {
            None
        };
        if let Some(why) = why_not {
            option_row(ui, TITLE, &[(MUTED, help), (MUTED, why)], 0.0, |_| {});
            return;
        }
        if checking {
            option_row(ui, TITLE, &[(MUTED, help)], 150.0, |ui| {
                ui.label("Checking…");
                self::busy(ui);
            });
            ui.ctx().request_repaint_after(no_faster(std::time::Duration::from_millis(300)));
            return;
        }
        let current = last.as_ref().filter(|r| !r.expired());
        let (colour, label) = match current.map(|r| r.state) {
            Some(Health::Healthy) => (GOOD, "Downloads work"),
            Some(Health::Degraded) => (WARN, "Some downloads work"),
            Some(Health::CacheOnly) => (WARN, "Downloads don't work, but this server has its own copy"),
            Some(Health::Unavailable) => (BAD, "Downloads don't work"),
            Some(Health::Unknown) => (MUTED, "Couldn't tell"),
            None if last.is_some() => (MUTED, "The last result is out of date"),
            None => (MUTED, "Not checked yet"),
        };
        let result = match &last {
            Some(r) => format!("{label}. Checked at {}.", r.checked.format("%H:%M:%S")),
            None => format!("{label}."),
        };
        let mut notes = vec![(MUTED, help), (colour, result.as_str())];
        notes.extend(current.and_then(|report| report.problem).map(|problem| (WARN, problem)));
        let pressed = option_row(ui, TITLE, &notes, 100.0, |ui| {
            ui.button("Check now")
                .on_hover_text("Tests a full download without installing it. This can use up to 64 MB for each download site.")
                .clicked()
        });
        if pressed {
            self.engine.check_api_health(server, true);
        }
        let Some(report) = current else { return };
        if report.hash.is_empty() {
            return;
        }
        if update {
            ui.colored_label(WARN, "A game update is available. Check again after you install it.");
        }
        let good = report.mirrors.iter().filter(|m| m.result.is_ok()).count();
        if !report.mirrors.is_empty() {
            let summary = if report.mirrors.iter().any(|m| m.verified) {
                "A full download was tested and is good."
            } else if good > 0 {
                "The files are there. Choose Check now to test a full download."
            } else if report.local {
                "ArkAPI may still start with the copy on this server."
            } else {
                "ArkAPI may get stuck when the server starts."
            };
            ui.colored_label(MUTED, summary);
        }
        if report.skipped {
            ui.colored_label(WARN, "Custom download sites were not tested.");
        }
        ui.collapsing("Details", |ui| {
            ui.label(format!("Game build: {}", report.build.as_deref().unwrap_or("unknown")));
            ui.label(if report.local {
                "Copy on this server: checked and good"
            } else {
                "Copy on this server: none that works"
            });
            if !report.mirrors.is_empty() {
                ui.label(format!("Download sites working: {good} of {}", report.mirrors.len()));
            }
            for mirror in &report.mirrors {
                let detail = match &mirror.result {
                    Ok(()) if mirror.verified => "Full download tested",
                    Ok(()) => "File found",
                    Err(why) => why.as_str(),
                };
                ui.label(format!("{}  {detail} ({} ms)", mirror.host, mirror.ms));
            }
            ui.colored_label(MUTED, format!("Game SHA-256: {}", report.hash));
        });
    }

    fn api_start_once(&self, ui: &mut Ui, index: usize, server: &Server, generation: u64, id: egui::Id, blocked: Option<&str>) {
        const EFFECT: &str = "Plugins for permissions, protections and the economy will be off while it runs.";
        let confirmation = ui.data(|d| d.get_temp::<std::time::Instant>(id));
        let remaining = confirmation.and_then(|at| std::time::Duration::from_secs(30).checked_sub(at.elapsed()));
        if let Some((at, remaining)) = confirmation.zip(remaining) {
            ui.ctx().request_repaint_after(remaining);
            let title = format!("Start {} without plugins this one time?", server.name);
            let notes = [(MUTED, "The next normal start loads them again."), (WARN, EFFECT)];
            let (cancel, start) = option_row(ui, &title, &notes, 260.0, |ui| {
                let start = danger(ui, "Start without plugins").clicked();
                (ui.button("Cancel").clicked(), start)
            });
            // The second half of a double click on the first button is not a decision.
            let start = start && at.elapsed() >= std::time::Duration::from_millis(300);
            if cancel || start {
                ui.data_mut(|d| d.remove::<std::time::Instant>(id));
            }
            if start {
                self.engine.request_api_bypass(index, server.clone(), generation);
            }
            return;
        }
        if confirmation.is_some() {
            ui.data_mut(|d| d.remove::<std::time::Instant>(id));
        }
        let mut notes = vec![
            (
                MUTED,
                "This shows whether ArkAPI or a plugin is the cause. The next normal start loads plugins again.",
            ),
            (MUTED, EFFECT),
        ];
        notes.extend(blocked.map(|why| (MUTED, why)));
        let pressed = option_row(ui, "Try a start without plugins", &notes, 200.0, |ui| {
            ui.add_enabled(blocked.is_none(), styled("Start once without plugins", Look::Plain))
                .on_disabled_hover_text(blocked.unwrap_or_default())
                .clicked()
        });
        if pressed {
            ui.data_mut(|d| d.insert_temp(id, std::time::Instant::now()));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::ui::tests::{draw_headless, test_app, TALL};

    #[test]
    fn hexagon_store_switch_edits_the_actual_launch_line_and_respects_manual_flags() {
        use crate::ui::tests::click_named;
        let ctx = egui::Context::default();
        let mut app = test_app(&ctx);
        let other = r#"?Foo=2 -Title="keep -DisableHexagonStore here" -DisableHexagonStoreTest"#;
        let screen = egui::vec2(1200., 2400.);
        let toggle = |app: &mut App| {
            // Let the form grid settle before taking the switch's pointer coordinates.
            crate::ui::tests::draw_headless(&ctx, screen, Vec::new(), &mut |ui| app.launch_options(ui, 0));
            click_named(&ctx, screen, "Disable the Hexagon Store", &mut |ui| app.launch_options(ui, 0));
            app.engine.server(0).unwrap()
        };
        app.ip_looked = true;
        app.engine.config().servers[0].extra_args = other.into();
        let server = toggle(&mut app);
        assert_eq!(server.extra_args, format!("{other} -DisableHexagonStore"));
        assert_eq!(
            launch::argument_tokens(&launch::arguments(&server))
                .filter(|&a| a == "-DisableHexagonStore")
                .count(),
            1
        );
        assert_eq!(toggle(&mut app).extra_args, other);
        app.engine.config().servers[0].extra_args = format!(r#""-disablehexagonstore" {other} -DISABLEHEXAGONSTORE"#);
        assert_eq!(toggle(&mut app).extra_args, other);
    }

    #[test]
    fn idle_kick_adds_the_flag_the_game_needs_and_leaves_the_store_switch_alone() {
        let ctx = egui::Context::default();
        let mut server = crate::config::Server {
            extra_args: "-DisableHexagonStore".into(),
            ..Default::default()
        };
        for expected in ["-DisableHexagonStore -EnableIdlePlayerKick", "-DisableHexagonStore"] {
            crate::ui::tests::click_named(&ctx, TALL, "Kick idle players", &mut |ui| {
                idle_kick_option(ui, &mut server.extra_args, None);
            });
            assert_eq!(server.extra_args, expected);
            assert_eq!(flag_on(&server.extra_args, IDLE_KICK), expected.contains("Idle"));
            let started = launch::arguments(&server);
            let kicks = launch::argument_tokens(&started).any(|arg| arg == "-EnableIdlePlayerKick");
            assert_eq!(kicks, expected.contains("Idle"), "{started}");
        }
    }

    #[test]
    fn destroying_abandoned_structures_is_a_launch_option_and_off_removes_every_copy() {
        let ctx = egui::Context::default();
        let mut server = crate::config::Server::default();
        let click = |extra: &mut String| {
            crate::ui::tests::click_named(&ctx, TALL, "Destroy abandoned structures", &mut |ui| {
                destroy_structures_option(ui, extra, None);
            });
        };
        click(&mut server.extra_args);
        let started = launch::arguments(&server);
        assert!(
            launch::argument_tokens(&started).any(|arg| arg == "-AutoDestroyStructures"),
            "{started}"
        );
        // As an import or the owner may have written it.
        server.extra_args = "-autodestroystructures -NoAI -AutoDestroyStructures".into();
        click(&mut server.extra_args);
        assert_eq!(server.extra_args, "-NoAI");
    }

    #[test]
    fn hexagon_store_leaves_ambiguous_arguments_for_manual_review() {
        let ctx = egui::Context::default();
        for line in ["-DisableHexagonStore=False", "-Title=\"unclosed"] {
            let mut extra = line.to_string();
            let drawn = crate::ui::tests::click_named(&ctx, TALL, "Disable the Hexagon Store", &mut |ui| {
                assert!(!hexagon_store_option(ui, &mut extra, None));
            });
            assert!(drawn.text.contains("Advanced"));
            assert_eq!(extra, line);
        }
    }

    #[test]
    fn a_saved_port_or_countdown_outside_its_range_is_kept_and_warned_about() {
        let ctx = egui::Context::default();
        let mut app = test_app(&ctx);
        (app.engine.config().servers[0].port, app.engine.config().restart_countdown) = (80, 0);
        app.engine.config().rcon_profiles = vec![crate::config::RconProfile {
            port: 0,
            ..Default::default()
        }];
        let said = draw_headless(&ctx, TALL, Vec::new(), &mut |ui| app.launch_options(ui, 0)).text;
        assert!(said.contains("A port under 1024") && said.contains("80"), "{said}");
        app.open_general_section(&ctx, "Stopping servers");
        let said = draw_headless(&ctx, TALL, Vec::new(), &mut |ui| app.app_settings(ui)).text;
        assert!(said.contains("Players get no warning before"), "{said}");
        app.tab = 4;
        let said = draw_headless(&ctx, TALL, Vec::new(), &mut |ui| app.app_settings(ui)).text;
        assert!(said.contains("Port 0 can't be reached"), "{said}");
        let config = app.engine.config();
        assert_eq!(
            (config.servers[0].port, config.restart_countdown, config.rcon_profiles[0].port),
            (80, 0, 0),
            "and nothing is changed by looking"
        );
    }

    fn api_profile(app: &mut App, name: &str) -> crate::paths::OwnDir {
        let dir = crate::paths::own_dir(name);
        let mut config = app.engine.config();
        let server = &mut config.servers[0];
        server.use_server_api = true;
        server.folder = dir.0.to_string_lossy().into_owned();
        std::fs::create_dir_all(server.win64()).unwrap();
        std::fs::write(server.server_exe(), b"game").unwrap();
        std::fs::write(server.win64().join("AsaApiLoader.exe"), b"loader").unwrap();
        dir
    }

    #[cfg(windows)]
    #[test]
    fn api_health_check_is_read_only_and_explains_disabled_downloads() {
        let ctx = egui::Context::default();
        let mut app = test_app(&ctx);
        let _dir = api_profile(&mut app, "api-health");
        app.engine.config().servers[0].api_version = "2.11".into();
        let server = app.engine.server(0).unwrap();
        std::fs::write(
            server.win64().join("config.json"),
            br#"{"settings":{"AutomaticCacheDownload":{"Enable":false}}}"#,
        )
        .unwrap();
        let mut draw = |ui: &mut Ui| app.api_health_panel(ui, &server, false, true);
        let before = draw_headless(&ctx, TALL, Vec::new(), &mut draw);
        assert!(before.text.contains("Not checked yet"));
        crate::ui::tests::click_named(&ctx, TALL, "Check now", &mut draw);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while app.engine.api_health_status(&server).0 {
            assert!(std::time::Instant::now() < deadline);
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let after = draw_headless(&ctx, TALL, Vec::new(), &mut draw);
        assert!(
            after.text.contains("downloads are turned off in its config.json") && after.text.contains("game update is available"),
            "{}",
            after.text
        );
        assert!(app.engine.server(0).unwrap().use_server_api);
        assert!(!app.engine.server(0).unwrap().api_cache_fallback);
        assert_eq!(app.engine.state_of(0), Some(State::Stopped));
        let busy = draw_headless(&ctx, TALL, Vec::new(), &mut |ui| app.api_health_panel(ui, &server, true, false));
        assert!(busy.named("Check now").is_none());
    }

    #[test]
    fn api_bypass_confirmation_is_for_one_stopped_run() {
        if !Engine::API_BYPASS_SUPPORTED {
            return;
        }
        let ctx = egui::Context::default();
        let mut app = test_app(&ctx);
        let _dir = api_profile(&mut app, "api-confirm");
        let page = |app: &mut App| draw_headless(&ctx, TALL, Vec::new(), &mut |ui| app.server_api_page(ui, 0));
        let action = "Start once without plugins";
        let confirm = "Start without plugins";
        let armed = crate::ui::tests::click_named(&ctx, TALL, action, &mut |ui| app.server_api_page(ui, 0));
        assert!(armed.named(confirm).is_some(), "{}", armed.text);
        assert!(armed.text.contains("protections"));
        assert!(armed.text.contains(&app.engine.server(0).unwrap().name));
        let cancelled = crate::ui::tests::click_named(&ctx, TALL, "Cancel", &mut |ui| app.server_api_page(ui, 0));
        assert!(cancelled.named(confirm).is_none());
        assert!(cancelled.named(action).is_some());
        let armed = crate::ui::tests::click_named(&ctx, TALL, action, &mut |ui| app.server_api_page(ui, 0));
        assert!(armed.named(confirm).is_some());
        assert_eq!(app.engine.state_of(0), Some(State::Stopped));
        app.engine.live()[0].state = State::Busy;
        assert!(page(&mut app).named(confirm).is_none());
        app.engine.live()[0].state = State::Stopped;
        assert!(page(&mut app).named(confirm).is_none());
        app.engine.config().servers[0].auto_update = true;
        app.engine.live()[0].update_available = true;
        let pending = page(&mut app);
        assert!(pending.named(action).unwrap().2);
        assert!(pending.text.contains("Finish the pending game update first."));
        app.engine.live()[0].update_available = false;
        let armed = crate::ui::tests::click_named(&ctx, TALL, action, &mut |ui| app.server_api_page(ui, 0));
        assert!(armed.named(confirm).is_some());
        app.engine.live()[0].run_generation += 1;
        assert!(page(&mut app).named(confirm).is_none());
        app.engine.live()[0].state = State::Running;
        let running = page(&mut app);
        assert!(running.named(action).unwrap().2);
        assert!(running.text.contains("Stop the server first."));
        let server = app.engine.server(0).unwrap();
        assert!(server.use_server_api && !server.api_cache_fallback);
    }

    #[test]
    fn a_row_switches_from_its_text_and_a_double_click_never_confirms() {
        if !Engine::API_BYPASS_SUPPORTED {
            return;
        }
        let ctx = egui::Context::default();
        let mut app = test_app(&ctx);
        let _dir = api_profile(&mut app, "api-rows");
        let drawn = draw_headless(&ctx, TALL, Vec::new(), &mut |ui| app.server_api_page(ui, 0));
        let switch = drawn.centre("Update ArkAPI automatically");
        let text = egui::pos2(60.0, switch.y);
        crate::ui::tests::click_pos(&ctx, TALL, text, &mut |ui| app.server_api_page(ui, 0));
        assert!(app.engine.server(0).unwrap().auto_update_api);
        app.engine.live()[0].state = State::Busy;
        crate::ui::tests::click_pos(&ctx, TALL, text, &mut |ui| app.server_api_page(ui, 0));
        assert!(
            app.engine.server(0).unwrap().auto_update_api,
            "a switch that is off limits ignores its text too"
        );

        app.engine.live()[0].state = State::Stopped;
        let confirm = "Start without plugins";
        let page = &mut |ui: &mut Ui| app.server_api_page(ui, 0);
        crate::ui::tests::click_named(&ctx, TALL, "Start once without plugins", page);
        // Slower than the guard's 300 ms on a loaded PC proves nothing, so only a quick click counts.
        let since = std::time::Instant::now();
        let after = crate::ui::tests::click_named(&ctx, TALL, confirm, page);
        assert!(after.named(confirm).is_some() || since.elapsed() > std::time::Duration::from_millis(200));
    }

    #[test]
    fn api_confirmation_fits_a_narrow_page_and_cancels_when_disabled() {
        if !Engine::API_BYPASS_SUPPORTED {
            return;
        }
        let ctx = egui::Context::default();
        let mut app = test_app(&ctx);
        let _dir = api_profile(&mut app, "api-narrow");
        let size = egui::vec2(380.0, 1000.0);
        let confirm = "Start without plugins";
        let armed = crate::ui::tests::click_named(&ctx, size, "Start once without plugins", &mut |ui| app.server_api_page(ui, 0));
        let button = armed.named(confirm).unwrap().3.unwrap();
        let cancel = armed.named("Cancel").unwrap().3.unwrap();
        let option = armed.named("If ArkAPI gets stuck, try once without plugins").unwrap().3.unwrap();
        for rect in [button, cancel, option] {
            assert!(rect.left() >= 0.0 && rect.right() <= size.x, "{rect:?}");
        }
        assert!(!button.intersects(cancel));
        app.engine.config().servers[0].use_server_api = false;
        let disabled = draw_headless(&ctx, size, Vec::new(), &mut |ui| app.server_api_page(ui, 0));
        assert!(disabled.named(confirm).is_none());
        app.engine.config().servers[0].use_server_api = true;
        let enabled = draw_headless(&ctx, size, Vec::new(), &mut |ui| app.server_api_page(ui, 0));
        assert!(enabled.named(confirm).is_none());
    }

    #[test]
    fn automatic_recovery_explains_when_it_is_paused_and_can_be_switched_off() {
        if !Engine::API_BYPASS_SUPPORTED {
            return;
        }
        let ctx = egui::Context::default();
        let mut app = test_app(&ctx);
        let option = "If ArkAPI gets stuck, try once without plugins";
        let action = "Start once without plugins";
        {
            let mut config = app.engine.config();
            config.servers[0].use_server_api = true;
            config.servers[0].folder.clear();
        }
        let draw = |app: &mut App| draw_headless(&ctx, TALL, Vec::new(), &mut |ui| app.server_api(ui, 0));
        let start = draw(&mut app);
        assert!(start.named(action).unwrap().2);
        assert!(start.text.contains("Choose a server folder"));
        assert!(start.text.contains("5 minutes") && start.text.contains("ArkAPI 2.11"));
        let click = |app: &mut App, label| crate::ui::tests::click_named(&ctx, TALL, label, &mut |ui| app.server_api(ui, 0));
        click(&mut app, option);
        assert!(app.engine.server(0).unwrap().api_cache_fallback);
        let paused = click(&mut app, "Load plugins when this server starts");
        assert!(paused.text.contains("paused while plugins are off"));
        assert!(paused.named(action).is_none());
        assert!(!paused.named(option).unwrap().2);
        click(&mut app, option);
        let server = app.engine.server(0).unwrap();
        assert!(!server.api_cache_fallback && !server.use_server_api);
        assert!(draw(&mut app).named(option).is_none());
    }

    #[test]
    fn recovery_explains_missing_game_and_dll_loader_without_changing_consent() {
        if !Engine::API_BYPASS_SUPPORTED {
            return;
        }
        for proxy in [false, true] {
            let ctx = egui::Context::default();
            let mut app = test_app(&ctx);
            let _dir = api_profile(&mut app, if proxy { "api-dll" } else { "api-missing" });
            app.engine.config().servers[0].api_cache_fallback = true;
            let server = app.engine.server(0).unwrap();
            if proxy {
                std::fs::write(server.win64().join("Version.dll"), b"proxy").unwrap();
            } else {
                std::fs::remove_file(server.server_exe()).unwrap();
            }
            let expected = if proxy {
                "paused while Version.dll"
            } else {
                "Install the game server"
            };
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
            loop {
                let page = draw_headless(&ctx, TALL, Vec::new(), &mut |ui| app.server_api_page(ui, 0));
                if page.text.contains(expected) {
                    assert!(page.named("Start once without plugins").is_none_or(|node| node.2));
                    assert!(app.engine.server(0).unwrap().api_cache_fallback);
                    break;
                }
                assert!(std::time::Instant::now() < deadline, "{}", page.text);
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
        }
    }

    #[test]
    fn reg_1222_o3_an_old_answer_gives_no_verdict() {
        let ctx = egui::Context::default();
        let mut app = test_app(&ctx);
        let _dir = api_profile(&mut app, "api-verdict");
        app.engine.config().servers[0].api_version = "2.10".into();
        let mut settled = |load: bool, latest: &str, problem: Option<&str>| {
            app.engine.config().servers[0].use_server_api = load;
            app.engine.live()[0].api_latest = Some(latest.into());
            app.engine.live()[0].api_problem = problem.map(Into::into);
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            loop {
                let drawn = draw_headless(&ctx, TALL, Vec::new(), &mut |ui| app.server_api(ui, 0));
                // Greyed until the disk has said whether ArkAPI is there.
                if drawn.named("Update ArkAPI").is_some_and(|button| !button.2) {
                    return drawn.text;
                }
                assert!(std::time::Instant::now() < deadline, "{}", drawn.text);
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
        };
        assert!(settled(true, "2.10", None).contains("Up to date"));
        assert!(settled(true, "2.12", None).contains("Update available"));
        for latest in ["2.10", "2.12"] {
            let off = settled(false, latest, None);
            assert!(!off.contains("Up to date") && !off.contains("Update available"), "{off}");
            assert!(off.contains("Not checked") && !off.contains("2.12"), "{off}");
            let failed = settled(true, latest, Some("GitHub couldn't be reached"));
            assert!(!failed.contains("Up to date") && !failed.contains("Update available"), "{failed}");
        }
    }

    #[test]
    fn the_strip_offers_one_next_step_and_writes_only_on_a_click() {
        let ctx = egui::Context::default();
        let mut app = test_app(&ctx);
        let _dir = api_profile(&mut app, "api-strip");
        app.engine.config().servers[0].use_server_api = false;
        let server = app.engine.server(0).unwrap();
        std::fs::remove_file(server.win64().join("AsaApiLoader.exe")).unwrap();
        fn settle(ctx: &egui::Context, app: &mut App, expected: &str) -> crate::ui::tests::Drawn {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            loop {
                let drawn = draw_headless(ctx, TALL, Vec::new(), &mut |ui| assert!(!app.arkapi_strip(ui, 0, false)));
                if drawn.text.contains(expected) {
                    return drawn;
                }
                assert!(std::time::Instant::now() < deadline, "{}", drawn.text);
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
        }
        let missing = settle(&ctx, &mut app, "Plugins need ArkAPI");
        assert!(!missing.named("Install ArkAPI").unwrap().2 && missing.named(LOAD_PLUGINS).is_none());
        app.engine.live()[0].state = State::Running;
        let running = settle(&ctx, &mut app, "Stop the server first.");
        assert!(running.named("Install ArkAPI").unwrap().2);

        app.engine.live()[0].state = State::Stopped;
        std::fs::write(server.win64().join("AsaApiLoader.exe"), b"loader").unwrap();
        settle(&ctx, &mut app, "Plugins are off. The server starts without them.");
        assert!(!app.engine.server(0).unwrap().use_server_api, "looking changes nothing");
        crate::ui::tests::click_named(&ctx, TALL, LOAD_PLUGINS, &mut |ui| {
            app.arkapi_strip(ui, 0, false);
        });
        assert!(app.engine.server(0).unwrap().use_server_api);
        settle(&ctx, &mut app, "Plugins load the next time this server starts.");
        let mut asked = false;
        crate::ui::tests::click_named(&ctx, TALL, "Open ArkAPI", &mut |ui| asked |= app.arkapi_strip(ui, 0, false));
        assert!(asked);

        app.engine.live()[0].state = State::Busy;
        let busy = settle(&ctx, &mut app, "ArkAPI");
        assert!(busy.named(LOAD_PLUGINS).unwrap().2, "file work holds the switch");
    }

    #[test]
    fn the_strip_says_when_plugins_wait_for_a_switch_that_is_off() {
        const OFF: &str = "Load plugins is off, so your plugins won't load.";
        let ctx = egui::Context::default();
        let mut app = test_app(&ctx);
        let _dir = api_profile(&mut app, "api-strip-off");
        app.engine.config().servers[0].use_server_api = false;
        let draw = |app: &mut App, plugins_on| {
            draw_headless(&ctx, TALL, Vec::new(), &mut |ui| {
                app.arkapi_strip(ui, 0, plugins_on);
            })
        };
        let first = draw(&mut app, true);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let mut off = draw(&mut app, true);
        while off.text.contains(CHECKING) {
            assert!(std::time::Instant::now() < deadline, "{}", off.text);
            std::thread::sleep(std::time::Duration::from_millis(20));
            off = draw(&mut app, true);
        }
        assert_eq!(first.centre(LOAD_PLUGINS), off.centre(LOAD_PLUGINS), "the answer moves nothing");
        assert!(off.text.contains(OFF), "{}", off.text);
        let calm = draw(&mut app, false).text;
        assert!(calm.contains("Plugins are off.") && !calm.contains(OFF), "{calm}");

        app.engine.live()[0].state = State::Running;
        app.engine.live()[0].api_mode = ApiMode::Loader;
        let loaded = draw(&mut app, true).text;
        assert!(
            loaded.contains("The next start won't load them.") && !loaded.contains(OFF),
            "{loaded}"
        );
        app.engine.live()[0].api_mode = ApiMode::Direct;
        assert!(draw(&mut app, true).text.contains(OFF));
        app.engine.config().servers[0].use_server_api = true;
        assert!(!draw(&mut app, true).text.contains(OFF));
    }

    #[test]
    fn a_switch_is_not_saved_to_a_profile_that_changed_while_it_was_drawn() {
        let ctx = egui::Context::default();
        let mut app = test_app(&ctx);
        let drawn = app.engine.server(0).unwrap();
        app.engine.config().servers[0].folder = "elsewhere".into();
        app.set_api_option(0, &drawn, |s| s.use_server_api = !s.use_server_api);
        assert_eq!(app.engine.server(0).unwrap().use_server_api, drawn.use_server_api);
    }

    #[test]
    fn the_plugin_sentence_follows_this_run_and_never_hides_a_side_loader() {
        let says = |state, mode, on, side| api_outlook(state, mode, on, side).1;
        use ApiMode::{Bypassed, Direct, Loader, Unknown};
        for mode in [Bypassed, Direct] {
            let (colour, text) = api_outlook(State::Running, Some(mode), true, false);
            assert_eq!((colour, text), (WARN, "This run started without plugins."));
        }
        assert_eq!(says(State::Running, Some(Loader), true, true), "Running with plugins.");
        assert!(says(State::Running, Some(Loader), false, false).contains("next start won't"));
        assert!(says(State::Running, Some(Loader), false, true).contains("Version.dll"));
        assert!(says(State::Running, Some(Unknown), true, false).contains("can't tell"));
        // The last run's mode says nothing about a start that is still being prepared, or about the next one.
        assert_eq!(says(State::Starting, None, true, false), "The server is starting.");
        assert!(says(State::Stopped, Some(Bypassed), true, false).contains("next time"));
        for (state, on) in [(State::Stopped, false), (State::Running, false), (State::Running, true)] {
            assert!(says(state, Some(Direct), on, true).contains("Version.dll"));
        }
    }

    #[test]
    fn automatic_updates_name_only_what_is_missing() {
        let ctx = egui::Context::default();
        let mut app = test_app(&ctx);
        for (game, api) in [(false, false), (false, true), (true, false), (true, true)] {
            {
                let mut config = app.engine.config();
                let s = &mut config.servers[0];
                (s.auto_update, s.use_server_api, s.auto_update_api) = (game, api, true);
            }
            let said = draw_headless(&ctx, TALL, Vec::new(), &mut |ui| app.server_api(ui, 0)).text;
            assert_eq!(said.contains("automatic game updates are on"), !game, "{said}");
            assert_eq!(said.contains("while plugins are off."), !api, "{said}");
        }
    }

    #[test]
    fn the_greyed_api_ticks_say_why() {
        let ctx = egui::Context::default();
        let mut app = test_app(&ctx);
        app.engine.live()[0].state = State::Busy;
        let page = |app: &mut App, events| draw_headless(&ctx, TALL, events, &mut |ui| app.server_api_page(ui, 0));
        for name in ["Load plugins when this server starts", "Update ArkAPI automatically"] {
            let at = page(&mut app, Vec::new()).centre(name);
            page(&mut app, vec![egui::Event::PointerMoved(at)]);
            let mut said = String::new();
            for _ in 0..20 {
                said = page(&mut app, Vec::new()).text;
            }
            assert!(said.contains("Wait for the current file task to finish"), "{name}: {said}");
            page(&mut app, vec![egui::Event::PointerGone]);
        }
    }

    #[test]
    fn open_api_folder_stays_enabled_while_server_is_running_or_locked() {
        let dir = crate::paths::own_dir("api-open-folder");
        let ctx = egui::Context::default();
        let mut app = test_app(&ctx);
        app.engine.config().servers[0].folder = dir.0.to_string_lossy().into_owned();
        let server = app.engine.server(0).unwrap();
        let win64 = server.win64();
        let ark_api = win64.join("ArkApi");
        std::fs::create_dir_all(&win64).unwrap();
        assert_eq!(api_folder_to_open(&server), win64);
        std::fs::create_dir_all(&ark_api).unwrap();
        std::fs::write(win64.join("AsaApiLoader.exe"), b"loader").unwrap();
        assert_eq!(api_folder_to_open(&server), ark_api);

        let settle = |app: &mut App| {
            let mut drawn = draw_headless(&ctx, TALL, Vec::new(), &mut |ui| app.server_api_page(ui, 0));
            for _ in 0..25 {
                std::thread::sleep(std::time::Duration::from_millis(10));
                drawn = draw_headless(&ctx, TALL, Vec::new(), &mut |ui| app.server_api_page(ui, 0));
            }
            drawn
        };
        // The same click shuts it again.
        let open_menu = |app: &mut App| crate::ui::tests::click_named(&ctx, TALL, "More for ArkAPI", &mut |ui| app.server_api_page(ui, 0));

        for state in [State::Running, State::Starting, State::Stopping, State::Busy] {
            app.engine.live()[0].state = state;
            app.locked = true;
            let drawn = settle(&mut app);
            assert!(
                drawn.named("Update ArkAPI").is_some_and(|node| node.2),
                "Update is disabled while {state:?}"
            );
            let menu = open_menu(&mut app);
            assert!(
                menu.named("Remove...").is_some_and(|node| node.2),
                "Remove is disabled while {state:?}"
            );
            assert!(
                menu.named("Open folder").is_some_and(|node| !node.2),
                "Open folder stays enabled while {state:?}"
            );
            open_menu(&mut app);
        }

        // With no folder on disk, Open folder disables once the background probe lands.
        app.engine.config().servers[0].folder = dir.0.join("missing").to_string_lossy().into_owned();
        app.engine.live()[0].state = State::Stopped;
        app.locked = false;
        settle(&mut app);
        let menu = open_menu(&mut app);
        assert!(
            menu.named("Open folder").is_some_and(|node| node.2),
            "Open folder disables when neither ArkApi nor Win64 exists"
        );
    }

    #[test]
    fn a_linux_cluster_folder_is_checked_on_the_hosts_terms() {
        assert_eq!(cluster_path_warning(" /srv/ark/cluster ", Some("linux")), None);
        assert_eq!(cluster_path_warning("", Some("linux")), None);
        for folder in ["relative", r"D:\ArkCluster"] {
            assert!(cluster_path_warning(folder, Some("linux")).unwrap().contains("/srv/ark/cluster"));
        }
        #[cfg(windows)]
        assert_eq!(cluster_path_warning(r"D:\ArkCluster", Some("windows")), None);
    }

    #[test]
    fn a_cluster_id_is_a_version_4_uuid() {
        assert_eq!(uuid_v4([0xff; 16]), "ffffffff-ffff-4fff-bfff-ffffffffffff");
        assert_eq!(uuid_v4([0; 16]), "00000000-0000-4000-8000-000000000000");
    }

    #[test]
    fn new_ids_have_the_shape_and_differ() {
        let (a, b) = (new_cluster_id(), new_cluster_id());
        assert_ne!(a, b);
        let lengths: Vec<usize> = a.split('-').map(str::len).collect();
        assert_eq!(lengths, [8, 4, 4, 4, 12]);
        assert!(a.chars().all(|c| c == '-' || (c.is_ascii_hexdigit() && !c.is_ascii_uppercase())));
        assert_eq!(a.as_bytes()[14], b'4', "the version digit");
        assert!(matches!(a.as_bytes()[19], b'8' | b'9' | b'a' | b'b'), "the variant digit");
    }

    #[test]
    fn duplicate_platform_entries_cannot_leave_zero_platforms_selected() {
        let ctx = egui::Context::default();
        let mut app = test_app(&ctx);
        app.engine.config().servers[0].platforms = vec!["PC".into(), "PC".into()];
        let screen = egui::vec2(1000.0, 2000.0);
        crate::ui::tests::draw_headless(&ctx, screen, Vec::new(), &mut |ui| app.launch_options(ui, 0));
        crate::engine::lock(&app.engine.toasts).clear();
        crate::ui::tests::click_named(&ctx, screen, "PC", &mut |ui| app.launch_options(ui, 0));
        let platforms = app.engine.server(0).unwrap().platforms;
        assert!(
            !platforms.is_empty(),
            "clicking the only unique platform must not leave zero platforms selected"
        );
        assert!(
            crate::engine::lock(&app.engine.toasts)
                .iter()
                .any(|t| t.text.contains("At least one has to stay on")),
            "refusing the last unique platform must explain why"
        );
    }

    #[test]
    fn cluster_path_warning_validates_against_target_host_os() {
        assert_eq!(cluster_path_warning(r"D:\ArkCluster", Some("windows")), None);
        assert_eq!(cluster_path_warning(r"\\nas\ark\cluster", Some("windows")), None);
        assert!(cluster_path_warning("/srv/ark/cluster", Some("windows")).is_some());
        assert!(cluster_path_warning("relative/cluster", Some("windows")).is_some());
        assert_eq!(cluster_path_warning("/srv/ark/cluster", Some("linux")), None);
        assert!(cluster_path_warning(r"D:\ArkCluster", Some("linux")).is_some());
        assert_eq!(cluster_path_warning("   ", Some("windows")), None);
    }
}
