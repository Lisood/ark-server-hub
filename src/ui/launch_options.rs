//! Network, gameplay and start-up options.
use super::dialogs::Dialog;
use super::theme::*;
use super::{put_back, App};
use crate::config::Server;
use crate::engine::{lock, Engine, State};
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

const PLATFORMS: [(&str, &str); 4] = [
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

pub(super) fn api_status(installed: bool, api_version: &str) -> String {
    if !installed {
        "Not installed".into()
    } else if api_version.is_empty() {
        "Installed".into()
    } else {
        format!("Installed: {api_version}")
    }
}

/// The folder to open for Ark Server API: `Win64/ArkApi` when present, otherwise `Win64`.
fn api_folder_to_open(server: &Server) -> std::path::PathBuf {
    let win64 = server.win64();
    let ark_api = win64.join("ArkApi");
    if ark_api.is_dir() {
        ark_api
    } else {
        win64
    }
}

#[derive(Clone)]
struct ClusterFolderCache {
    edits: u64,
    endpoint: String,
    cluster_id: String,
    matching: Arc<Vec<std::path::PathBuf>>,
}

/// Keep one source of truth for manually supplied flags, imported profiles and older hosts.
/// ASA v101.16 introduced the switch and enabled it on official Dragontopia servers.
fn hexagon_store_option(ui: &mut Ui, extra: &mut String) -> bool {
    const FLAG: &str = "-DisableHexagonStore";
    let bare = |arg: &str| {
        let whole = arg.strip_prefix('"').and_then(|s| s.strip_suffix('"'));
        whole.map_or(arg, str::trim).eq_ignore_ascii_case(FLAG)
    };
    let mut disabled = false;
    let mut conflict = false;
    for arg in launch::argument_tokens(extra) {
        disabled |= bare(arg);
        conflict |= arg
            .split_once('=')
            .is_some_and(|(name, _)| name.trim_matches('"').trim().eq_ignore_ascii_case(FLAG));
    }
    let warning = if conflict {
        Some("In Advanced, use -DisableHexagonStore without the equals sign or a value.")
    } else if !extra.bytes().filter(|&b| b == b'"').count().is_multiple_of(2) {
        Some("Close the unmatched quote in Extra arguments under Advanced first.")
    } else {
        None
    };
    let switched = tick_if(ui, warning.is_none(), &mut disabled, "Disable the Hexagon Store")
        .on_hover_text(
            "On the next start, players cannot open the store or spend hexagons. This updates -DisableHexagonStore in Extra arguments.",
        )
        .changed();
    if let Some(reason) = warning {
        ui.colored_label(WARN, reason);
    }
    if switched {
        if disabled {
            if !extra.is_empty() && !extra.ends_with(char::is_whitespace) {
                extra.push(' ');
            }
            extra.push_str(FLAG);
        } else {
            // Remove every spelling of the flag so duplicates cannot turn it back on.
            *extra = launch::argument_tokens(extra)
                .filter(|arg| !bare(arg))
                .collect::<Vec<_>>()
                .join(" ");
        }
    }
    switched
}

fn cpu_section(
    ui: &mut Ui,
    s: &mut Server,
    cores: &[u32],
    running: bool,
    use_cpu: bool,
    on_client: bool,
    cpu_why: Option<&str>,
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
                        egui::ComboBox::from_id_salt("priority").selected_text(current).show_ui(ui, |ui| {
                            for level in PRIORITY_ORDER {
                                changed |= ui
                                    .selectable_value(&mut s.priority, level, PRIORITY_NAMES[level as usize])
                                    .changed();
                            }
                        });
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
                    ui.horizontal(|ui| {
                        if ui.button("All").on_hover_text("Let the server use every core").clicked() {
                            ticks.iter_mut().for_each(|tick| *tick = true);
                            edited = true;
                        }
                        if ui.button("Invert").on_hover_text("Swap the ticked and unticked cores").clicked() {
                            ticks.iter_mut().for_each(|tick| *tick = !*tick);
                            edited = true;
                        }
                        if ui.button("Clear").on_hover_text("Untick every core except the first").clicked() {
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
                let why_apply = if on_client {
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
                    None => changed |= tick(ui, &mut s.firewall_rule, "Add a Windows Firewall rule on start").changed(),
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
                            changed |= folder_field(ui, &mut s.cluster_dir, &mut browse).changed();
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
                        if ui.button("Use the existing cluster folder").clicked() {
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
                changed |= hexagon_store_option(ui, &mut s.extra_args);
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
            let (cpu_changed, cpu_request) = cpu_section(ui, s, &cores, running, use_cpu, on_client, cpu_why);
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
                    if launch::has_password_option(&s.extra_args) {
                        if ui.button("Remove password arguments").clicked() {
                            s.extra_args = launch::clean_extra_args(&s.extra_args);
                            extra_changed = true;
                        }
                    } else {
                        let mut draft = s.extra_args.clone();
                        let edit = wide_text(ui, &mut draft);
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
        let mut changed = false;
        egui::ScrollArea::vertical()
            .auto_shrink(false)
            .show(ui, |ui| self.server_api(ui, index, &mut changed));
        if changed {
            self.touched();
        }
    }

    fn server_api(&mut self, ui: &mut Ui, index: usize, changed: &mut bool) {
        let Some(server) = self.engine.server(index) else { return };
        let (latest, problem, state, generation, waiting, game_update) = {
            let live = self.engine.live();
            let Some(entry) = live.get(index) else { return };
            let waiting = if entry.update_available && server.auto_update {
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
                entry.run_generation,
                waiting,
                entry.update_available,
            )
        };
        let win64 = server.win64();
        let has_folder = !server.folder.trim().is_empty();
        let installed = if has_folder {
            known_on_disk(ui, win64.join("AsaApiLoader.exe"), Entry::File)
        } else {
            Some(false)
        };
        let folder_exists = has_folder && super::overview::on_disk_later(ui, &win64, Entry::Folder);
        let proxy = Engine::API_BYPASS_SUPPORTED && has_folder && known_on_disk(ui, win64.join("Version.dll"), Entry::File) == Some(true);
        let file_work = state == State::Busy || state.is_steam_job();
        let wait = "Wait for the current file task to finish";
        let stop_reason = match state {
            State::Stopped => None,
            State::Stopping => Some("Wait for the server to stop."),
            State::Starting | State::Running => Some("Stop the server first."),
            _ => Some(wait),
        };
        let folder_reason = (!has_folder).then_some("Choose a server folder on Overview first.");
        let mut use_api = server.use_server_api;
        let mut update_api = server.auto_update_api;
        let mut fallback = server.api_cache_fallback;

        if let Some(reason) = folder_reason {
            if banner(ui, WARN, reason, Some("Open Overview")) {
                self.open_page(super::Page::Overview);
                return;
            }
        }
        section(
            ui,
            "Ark Server API",
            "Install ArkAPI to load plugins when the server starts.",
            |ui| {
                ui.horizontal_wrapped(|ui| {
                    match installed {
                        None => {
                            busy(ui);
                            ui.label("Checking installation…");
                        }
                        Some(found) => {
                            let status = api_status(found, &server.api_version);
                            pill(ui, &status, if found { GOOD } else { MUTED });
                            if found {
                                ui.label(if use_api {
                                    "Enabled for normal starts"
                                } else {
                                    "Disabled for normal starts"
                                });
                            }
                        }
                    }
                    if let Some(latest) = &latest {
                        ui.colored_label(MUTED, format!("Latest: {latest}"));
                    }
                });
                if has_folder {
                    if let Some(why) = stop_reason {
                        ui.colored_label(MUTED, format!("To change the installation, {}", why.to_lowercase()));
                    }
                }
                if let Some(problem) = &problem {
                    ui.colored_label(WARN, problem);
                }
                ui.horizontal_wrapped(|ui| {
                    let label = if installed == Some(true) {
                        "Update ArkAPI"
                    } else {
                        "Install ArkAPI"
                    };
                    let reason = folder_reason
                        .or(stop_reason)
                        .or_else(|| installed.is_none().then_some("Checking installation…"));
                    // Leave room for Remove when the installation probe finishes.
                    // A new row here would move the confirmation under the pointer.
                    let roomy = ui.available_width() >= 400.0;
                    let install = if roomy {
                        icon_button_if(ui, reason.is_none(), icon::UPDATE, label, Look::Primary)
                    } else {
                        ui.add_enabled(reason.is_none(), styled(label, Look::Primary))
                    };
                    if install.on_disabled_hover_text(reason.unwrap_or_default()).clicked() {
                        self.engine.install_api(index);
                    }
                    let open = if roomy {
                        icon_button_if(ui, folder_exists, icon::FOLDER, "Open folder", Look::Plain)
                    } else {
                        ui.add_enabled(folder_exists, egui::Button::new("Open folder"))
                    };
                    if open
                        .on_hover_text("Open the ArkAPI folder in Explorer")
                        .on_disabled_hover_text("The folder doesn't exist yet")
                        .clicked()
                    {
                        let folder = api_folder_to_open(&server);
                        self.open_folder(&folder.to_string_lossy());
                    }
                    if installed == Some(true)
                        && danger_if(ui, reason.is_none(), "Remove")
                            .on_disabled_hover_text(reason.unwrap_or_default())
                            .clicked()
                    {
                        self.dialog = Some(Dialog::RemoveApi(index, Box::new(server.clone())));
                    }
                });
                ui.separator();
                ui.add_enabled_ui(!file_work, |ui| {
                    tick(ui, &mut use_api, "Use ArkAPI on normal starts").on_disabled_hover_text(wait);
                    tick(ui, &mut update_api, "Install ArkAPI updates automatically")
                        .on_hover_text("Checks every 30 minutes. Requires automatic game updates.")
                        .on_disabled_hover_text(wait);
                });
                if has_folder && use_api && installed == Some(false) {
                    ui.colored_label(
                        WARN,
                        "Install ArkAPI before a normal start, or turn off “Use ArkAPI on normal starts”.",
                    );
                }
                if update_api && (!server.auto_update || !use_api) {
                    ui.colored_label(
                        MUTED,
                        "Automatic ArkAPI updates need both ArkAPI and automatic game updates turned on.",
                    );
                }
                if proxy {
                    ui.colored_label(WARN, "Version.dll can load ArkAPI even when the setting is off. The Hub cannot start without plugins while this file is present.");
                } else if !use_api && installed == Some(true) {
                    ui.colored_label(
                        MUTED,
                        "Normal starts will skip ArkAPI until you turn it back on. Your plugins stay installed.",
                    );
                }
            },
        );

        if installed == Some(false) && ui.link("Looking for CurseForge mods? Open Mods").clicked() {
            self.open_page(super::Page::Mods);
            return;
        }
        let id = ui.make_persistent_id(("skip-api", &server.endpoint, &server.folder, generation));
        let manual = Engine::API_BYPASS_SUPPORTED && use_api && !proxy;
        let game_missing = manual && has_folder && known_on_disk(ui, server.server_exe(), Entry::File) == Some(false);
        let blocked = stop_reason
            .or(folder_reason)
            .or(waiting)
            .or(game_missing.then_some("Install the game server on Overview first."));
        if !manual || blocked.is_some() {
            ui.data_mut(|d| d.remove::<std::time::Instant>(id));
        }
        if Engine::API_BYPASS_SUPPORTED && (manual || fallback) {
            section(ui, "Startup recovery", "", |ui| {
                if manual {
                    ui.colored_label(
                        WARN,
                        "Without ArkAPI, plugin permissions, protections and economy features are unavailable.",
                    );
                    self.api_start_once(ui, index, &server, generation, id, blocked);
                    ui.separator();
                }
                tick_if(ui, !file_work, &mut fallback, "Automatically retry once without ArkAPI").on_disabled_hover_text(wait);
                if !manual {
                    ui.colored_label(
                        MUTED,
                        if proxy {
                            "Automatic recovery is paused while Version.dll is present."
                        } else {
                            "Automatic recovery is paused while ArkAPI is off."
                        },
                    );
                } else {
                    ui.colored_label(MUTED, "If ArkAPI 2.11 can’t download the files it needs and has no verified local copy, the Hub stops the stalled server and retries without plugins. This requires at least 3 failed attempts over 5 minutes.");
                    if fallback && !launch::armed_one_shots(&server).is_empty() {
                        ui.colored_label(WARN, "Automatic recovery is paused while one-time launch options are selected.");
                    } else if fallback && server.auto_start {
                        ui.colored_label(
                            MUTED,
                            "If that start fails, Keep running pauses until you start the server manually.",
                        );
                    }
                }
            });
        }

        if Engine::API_BYPASS_SUPPORTED && installed == Some(true) {
            self.api_health_panel(ui, &server, file_work, game_update);
        }

        // Keep drawing and starting separate from the settings lock. Only write the switches the user changed.
        if (use_api, update_api, fallback) != (server.use_server_api, server.auto_update_api, server.api_cache_fallback) {
            let mut config = self.engine.config();
            let Some(s) = config
                .servers
                .get_mut(index)
                .filter(|s| s.endpoint == server.endpoint && s.folder == server.folder)
            else {
                return;
            };
            if use_api != server.use_server_api {
                s.use_server_api = use_api;
            }
            if update_api != server.auto_update_api {
                s.auto_update_api = update_api;
            }
            if fallback != server.api_cache_fallback {
                s.api_cache_fallback = fallback;
            }
            *changed = true;
        }
    }

    fn api_health_panel(&self, ui: &mut Ui, server: &Server, busy: bool, update: bool) {
        use crate::engine::api_health::Health;
        let (checking, last) = self.engine.api_health_status(server);
        let supported = server.api_version == "2.11";
        section(ui, "ArkAPI CDN health", "", |ui| {
            if !supported {
                ui.colored_label(MUTED, "Cache checks require a confirmed ArkAPI 2.11 installation.");
                return;
            }
            if busy {
                ui.colored_label(MUTED, "Waiting for the current file task to finish.");
                return;
            }
            if checking {
                ui.horizontal_wrapped(|ui| {
                    super::theme::busy(ui);
                    ui.label("Checking cache files and download mirrors…");
                });
                ui.ctx().request_repaint_after(no_faster(std::time::Duration::from_millis(300)));
                return;
            }
            let current = last.as_ref().filter(|r| !r.expired());
            let (color, label) = match current.map(|r| r.state).unwrap_or(Health::Unknown) {
                Health::Healthy => (GOOD, "Healthy"),
                Health::Degraded => (WARN, "Degraded"),
                Health::CacheOnly => (WARN, "Local cache only"),
                Health::Unavailable => (BAD, "Unavailable"),
                Health::Unknown => (MUTED, "Unknown"),
            };
            ui.horizontal_wrapped(|ui| {
                if ui
                    .button("Check now")
                    .on_hover_text("Verify a full archive without installing it. This can download up to 64 MB per mirror.")
                    .clicked()
                {
                    self.engine.check_api_health(server, true);
                }
                ui.colored_label(color, RichText::new(label).strong());
                if let Some(r) = &last {
                    ui.colored_label(MUTED, format!("Last checked {}", r.checked.format("%H:%M:%S")));
                }
            });
            let Some(report) = current else {
                ui.colored_label(MUTED, "Check whether ArkAPI can download the cache for the installed game build.");
                return;
            };
            if let Some(problem) = report.problem {
                ui.colored_label(WARN, problem);
            }
            if report.hash.is_empty() {
                return;
            }
            let build = report.build.as_deref().unwrap_or("unknown");
            let local = if report.local {
                "Local cache verified"
            } else {
                "No verified local cache"
            };
            ui.label(format!("Installed build {build}. {local}."));
            if update {
                ui.colored_label(
                    WARN,
                    "A game update is available. Check again after updating to test the new build.",
                );
            }
            if !report.mirrors.is_empty() {
                let good = report.mirrors.iter().filter(|m| m.result.is_ok()).count();
                let summary = if report.mirrors.iter().any(|m| m.verified) {
                    "Full archive verified."
                } else if good > 0 {
                    "ZIP headers checked. Select Check now to verify the full download."
                } else if report.local {
                    "ArkAPI may still start using the local cache."
                } else {
                    "ArkAPI may wait for a download during startup."
                };
                ui.colored_label(MUTED, format!("{good} of {} mirrors available. {summary}", report.mirrors.len()));
                if report.skipped {
                    ui.colored_label(WARN, "Custom mirrors were not tested.");
                }
                ui.collapsing("Mirror details", |ui| {
                    for mirror in &report.mirrors {
                        let detail = match &mirror.result {
                            Ok(()) if mirror.verified => "Archive verified",
                            Ok(()) => "ZIP header available",
                            Err(why) => why.as_str(),
                        };
                        ui.label(format!("{}  {detail} ({} ms)", mirror.host, mirror.ms));
                    }
                    ui.colored_label(MUTED, format!("Game SHA-256: {}", report.hash));
                });
            }
        });
    }

    fn api_start_once(&self, ui: &mut Ui, index: usize, server: &Server, generation: u64, id: egui::Id, blocked: Option<&str>) {
        let confirmation = ui.data(|d| d.get_temp::<std::time::Instant>(id));
        let remaining = confirmation.and_then(|at| std::time::Duration::from_secs(30).checked_sub(at.elapsed()));
        if let Some(remaining) = remaining {
            ui.ctx().request_repaint_after(remaining);
            ui.label(format!(
                "Start {} without ArkAPI for this session? Your normal startup setting stays on.",
                server.name
            ));
            ui.horizontal_wrapped(|ui| {
                let cancel = ui.button("Cancel").clicked();
                let start = danger_if(ui, true, "Confirm start without ArkAPI").clicked();
                if cancel || start {
                    ui.data_mut(|d| d.remove::<std::time::Instant>(id));
                }
                if start {
                    self.engine.request_api_bypass(index, server.clone(), generation);
                }
            });
        } else {
            if confirmation.is_some() {
                ui.data_mut(|d| d.remove::<std::time::Instant>(id));
            }
            ui.horizontal_wrapped(|ui| {
                if ui
                    .add_enabled(blocked.is_none(), egui::Button::new("Start once without ArkAPI"))
                    .on_disabled_hover_text(blocked.unwrap_or_default())
                    .clicked()
                {
                    ui.data_mut(|d| d.insert_temp(id, std::time::Instant::now()));
                }
                ui.colored_label(MUTED, blocked.unwrap_or("Your next normal start still uses ArkAPI."));
            });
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
    fn hexagon_store_leaves_ambiguous_arguments_for_manual_review() {
        let ctx = egui::Context::default();
        for line in ["-DisableHexagonStore=False", "-Title=\"unclosed"] {
            let mut extra = line.to_string();
            let drawn = crate::ui::tests::click_named(&ctx, TALL, "Disable the Hexagon Store", &mut |ui| {
                assert!(!hexagon_store_option(ui, &mut extra));
            });
            assert!(drawn.text.contains("Advanced"));
            assert_eq!(extra, line);
        }
    }

    #[test]
    fn api_status_shows_the_version_only_when_installed_and_known() {
        assert_eq!(api_status(false, "1.2.3"), "Not installed");
        assert_eq!(api_status(true, "1.2.3"), "Installed: 1.2.3");
        assert_eq!(api_status(true, ""), "Installed");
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
        app.tab = 0;
        let said = draw_headless(&ctx, TALL, Vec::new(), &mut |ui| app.app_settings(ui)).text;
        assert!(said.contains("players get no warning"), "{said}");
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
        assert!(before.text.contains("Unknown"));
        crate::ui::tests::click_named(&ctx, TALL, "Check now", &mut draw);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while app.engine.api_health_status(&server).0 {
            assert!(std::time::Instant::now() < deadline);
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let after = draw_headless(&ctx, TALL, Vec::new(), &mut draw);
        assert!(
            after.text.contains("downloads are disabled") && after.text.contains("game update is available"),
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
        let action = "Start once without ArkAPI";
        let confirm = "Confirm start without ArkAPI";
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
    fn api_confirmation_fits_a_narrow_page_and_cancels_when_disabled() {
        if !Engine::API_BYPASS_SUPPORTED {
            return;
        }
        let ctx = egui::Context::default();
        let mut app = test_app(&ctx);
        let _dir = api_profile(&mut app, "api-narrow");
        let size = egui::vec2(380.0, 1000.0);
        let confirm = "Confirm start without ArkAPI";
        let armed = crate::ui::tests::click_named(&ctx, size, "Start once without ArkAPI", &mut |ui| app.server_api_page(ui, 0));
        let button = armed.named(confirm).unwrap().3.unwrap();
        let cancel = armed.named("Cancel").unwrap().3.unwrap();
        let option = armed.named("Automatically retry once without ArkAPI").unwrap().3.unwrap();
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
        let option = "Automatically retry once without ArkAPI";
        let action = "Start once without ArkAPI";
        {
            let mut config = app.engine.config();
            config.servers[0].use_server_api = true;
            config.servers[0].folder.clear();
        }
        let draw = |app: &mut App| draw_headless(&ctx, TALL, Vec::new(), &mut |ui| app.server_api(ui, 0, &mut false));
        let start = draw(&mut app);
        assert!(start.named(action).unwrap().2);
        assert!(start.text.contains("Choose a server folder"));
        assert!(start.text.contains("5 minutes") && start.text.contains("ArkAPI 2.11"));
        let click = |app: &mut App, label| crate::ui::tests::click_named(&ctx, TALL, label, &mut |ui| app.server_api(ui, 0, &mut false));
        click(&mut app, option);
        assert!(app.engine.server(0).unwrap().api_cache_fallback);
        let paused = click(&mut app, "Use ArkAPI on normal starts");
        assert!(paused.text.contains("paused while ArkAPI is off"));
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
                    assert!(page.named("Start once without ArkAPI").is_none_or(|node| node.2));
                    assert!(app.engine.server(0).unwrap().api_cache_fallback);
                    break;
                }
                assert!(std::time::Instant::now() < deadline, "{}", page.text);
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
        }
    }

    #[test]
    fn the_greyed_api_ticks_say_why() {
        let ctx = egui::Context::default();
        let mut app = test_app(&ctx);
        app.engine.live()[0].state = State::Busy;
        let page = |app: &mut App, events| draw_headless(&ctx, TALL, events, &mut |ui| app.server_api_page(ui, 0));
        for name in ["Use ArkAPI on normal starts", "Install ArkAPI updates automatically"] {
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

        for state in [State::Running, State::Starting, State::Stopping, State::Busy] {
            app.engine.live()[0].state = state;
            app.locked = true;
            let drawn = settle(&mut app);
            assert!(
                drawn.named("Update ArkAPI").is_some_and(|node| node.2),
                "Update is disabled while {state:?}"
            );
            assert!(
                drawn.named("Remove").is_some_and(|node| node.2),
                "Remove is disabled while {state:?}"
            );
            assert!(
                drawn.named("Open folder").is_some_and(|node| !node.2),
                "Open folder stays enabled while {state:?}"
            );
        }

        // With no folder on disk, Open folder disables once the background probe lands.
        app.engine.config().servers[0].folder = dir.0.join("missing").to_string_lossy().into_owned();
        app.engine.live()[0].state = State::Stopped;
        app.locked = false;
        let drawn = settle(&mut app);
        assert!(
            drawn.named("Open folder").is_some_and(|node| node.2),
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
