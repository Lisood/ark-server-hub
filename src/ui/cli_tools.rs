//! Local command line and MCP access, shared servers and recent requests.
use super::theme::*;
use super::{App, View};
use crate::config::{Server, TOOL_ACCESS};
use crate::engine::{lock, ToolEvent, ToolTone, ToolsState};
use crate::mcp_settings::mcp_settings;
use eframe::egui::{self, Align, Layout, RichText, Ui};
use std::path::PathBuf;
use std::sync::OnceLock;

pub const CLI_TAB: usize = 7;

const CLIENTS: [(&str, &str, &str); 5] = [
    (
        "Claude Desktop",
        "claude-desktop",
        "Paste into claude_desktop_config.json, which you can open from Developer settings.",
    ),
    (
        "Claude Code",
        "claude-code",
        "Run the first line in PowerShell, or put the JSON in your project's .mcp.json.",
    ),
    ("Cursor", "cursor", "Paste into .cursor/mcp.json in your project or home folder."),
    ("VS Code", "vscode", "Paste into .vscode/mcp.json in your workspace."),
    ("Codex", "codex", "Paste into .codex/config.toml in your home folder."),
];

fn server_name(server: &Server) -> &str {
    if server.name.trim().is_empty() {
        "Unnamed server"
    } else {
        &server.name
    }
}

/// `held` is why the choice can't be changed from here.
pub(super) fn access_picker(ui: &mut Ui, server: &mut Server, held: Option<&str>) -> bool {
    let current = TOOL_ACCESS.get(server.tool_access as usize).copied().unwrap_or(TOOL_ACCESS[0]);
    let mut changed = false;
    let endpoint = server.endpoint.clone();
    let picker = ui.add_enabled_ui(held.is_none(), |ui| {
        egui::ComboBox::from_id_salt(("tool-access", &endpoint))
            .width(160.0)
            .selected_text(current)
            .show_ui(ui, |ui| {
                for (position, name) in TOOL_ACCESS.iter().enumerate() {
                    changed |= ui.selectable_value(&mut server.tool_access, position as u8, *name).changed();
                }
            })
            .response
    });
    let picker = spoken(picker.inner, &format!("AI and script access for {}", server_name(server)));
    super::client::explained(picker, held);
    changed
}

impl App {
    pub(super) fn open_cli_tab(&mut self) {
        self.view = View::AppSettings;
        self.tab = CLI_TAB;
    }

    pub(super) fn cli_tab(&mut self, ui: &mut Ui) {
        ui.spacing_mut().item_spacing.y = 6.0;
        if self.on_client() {
            self.host_cli_tab(ui);
            return;
        }
        // Only what is shown, not the names seen this run.
        let (state, clients, last_request, recent) = {
            let tools = lock(&self.engine.tools);
            (
                tools.state.clone(),
                tools.clients.len(),
                tools.last_request.clone(),
                tools.recent.clone(),
            )
        };
        let mut changed = false;
        let mut config = self.engine.config();
        let (mut watching, mut controlling) = (0usize, 0usize);
        for server in &config.servers {
            if crate::ipc::controls(server) {
                controlling += 1;
            } else if crate::ipc::visible(server) {
                watching += 1;
            }
        }
        section(
            ui,
            "Command line and MCP",
            "Tools connect on this PC only, as your Windows user, while the app is open.",
            |ui| {
                ui.horizontal_wrapped(|ui| {
                    changed |= tick(ui, &mut config.cli_enabled, "Let AI assistants and scripts connect").changed();
                    let (word, colour) = match &state {
                        ToolsState::Off => ("Off", MUTED),
                        ToolsState::Listening => ("Listening", GOOD),
                        ToolsState::Failed(_) => ("Couldn't start", WARN),
                    };
                    pill(ui, word, colour);
                    let connected = if clients == 0 {
                        "No tools connected".into()
                    } else {
                        format!("{} connected", plural(clients, "tool"))
                    };
                    ui.label(RichText::new(connected).color(MUTED));
                });
                if let ToolsState::Failed(reason) = &state {
                    ui.label(RichText::new(reason).color(WARN));
                }
                if let Some((at, client)) = &last_request {
                    ui.horizontal_wrapped(|ui| {
                        ui.label(RichText::new("Last request at").color(MUTED));
                        ui.label(RichText::new(at.format("%H:%M").to_string()).monospace().color(MUTED));
                        ui.label(RichText::new(format!("from {client}")).color(MUTED));
                    });
                }
                if config.cli_enabled {
                    ui.label(RichText::new("Turning this off disconnects every tool at once.").color(MUTED));
                } else {
                    ui.label(RichText::new("Choose server permissions below before allowing tools to connect.").color(MUTED));
                }
                if config.cli_enabled && !config.servers.is_empty() && watching + controlling == 0 {
                    ui.label(RichText::new("No servers are shared yet, so tools see nothing. Choose some below.").color(WARN));
                }
            },
        );
        section(ui, "Servers tools can use", "Hidden servers don't exist for tools. Watch only lets them read status, players and logs. Control lets them start, stop, restart, update and back up.", |ui| {
            if config.servers.is_empty() {
                ui.label(RichText::new("Add a server first.").color(MUTED));
            } else {
                let hidden = config.servers.len() - watching - controlling;
                ui.horizontal_wrapped(|ui| {
                    pill(ui, &format!("Hidden  {hidden}"), MUTED);
                    pill(ui, &format!("Watch only  {watching}"), if watching > 0 { TEXT } else { MUTED });
                    pill(ui, &format!("Control  {controlling}"), if controlling > 0 { WARN } else { MUTED });
                });
            }
            for index in config.tab_order() {
                let server = &mut config.servers[index];
                ui.allocate_ui_with_layout(egui::vec2(ui.available_width().min(580.0), BUTTON_HEIGHT), Layout::right_to_left(Align::Center), |ui| {
                    changed |= access_picker(ui, server, None);
                    ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                        let name = server_name(server);
                        let label = ui.add(egui::Label::new(name).truncate());
                        cut_hover(ui, label, name, egui::TextStyle::Body.resolve(ui.style()));
                    });
                });
            }
        });
        section(ui, "Risky actions", "", |ui| {
            changed |= tick(
                ui,
                &mut config.cli_allow_risky,
                "Also let tools force stop, wipe, restore backups and send console commands on servers they control",
            )
            .changed();
            if config.cli_allow_risky {
                ui.label(
                    RichText::new("These actions can permanently delete a world. Check notifications to see when a tool uses them.")
                        .color(WARN),
                );
            }
        });
        drop(config);
        if changed {
            self.touched();
        }

        self.connect_assistant(ui);
        section(ui, "Recent activity", "From tools, the web and Discord, newest first.", |ui| {
            if recent.is_empty() {
                ui.label(RichText::new("No activity to show since the app started.").color(MUTED));
            }
            // shortcut: in-memory list, lost on restart. Each server's console and hub.log keep the record.
            for event in &recent {
                ui.horizontal_wrapped(|ui| {
                    ui.label(RichText::new(event.at.format("%H:%M").to_string()).monospace().color(MUTED));
                    let colour = match event.tone {
                        ToolTone::Good => TEXT,
                        ToolTone::Bad => BAD,
                        ToolTone::Warn => WARN,
                    };
                    ui.label(RichText::new(&event.text).color(colour));
                });
            }
        });
    }

    /// The host shares its policy, but tool activity and the assistant executable belong to its own machine.
    fn host_cli_tab(&mut self, ui: &mut Ui) {
        let Some(link) = &self.client else { return };
        let (enabled, risky) = {
            let view = lock(&link.session.view);
            let Some(served) = view.settings.get(crate::remote_host::APP_SETTINGS) else {
                return;
            };
            let fields = &served["settings"]["app"];
            (fields["cli_enabled"].is_boolean(), fields["cli_allow_risky"].is_boolean())
        };
        if !enabled && !risky {
            banner(ui, MUTED, "This host doesn't share command line or MCP settings.", None);
            return;
        }
        let refusal = self.client_why("appSettingsEdit");
        let mut changed = false;
        let mut config = self.engine.config();
        section(
            ui,
            "Command line and MCP",
            "Tools connect on the host. Check connections, recent activity and assistant setup on that machine.",
            |ui| {
                if let Some(why) = &refusal {
                    ui.label(RichText::new(why).color(MUTED));
                }
                ui.add_enabled_ui(refusal.is_none(), |ui| {
                    if enabled {
                        changed |= tick(ui, &mut config.cli_enabled, "Let AI assistants and scripts connect").changed();
                    }
                    if risky {
                        changed |= tick(
                            ui,
                            &mut config.cli_allow_risky,
                            "Also let tools force stop, wipe, restore backups and send console commands on servers they control",
                        )
                        .changed();
                        if config.cli_allow_risky {
                            ui.colored_label(WARN, "These actions can permanently delete a world.");
                        }
                    }
                });
                // A profile has its own revisions and save button. The app settings save cannot apply profile edits.
                ui.label(
                    "With tools enabled, open a server’s Overview and use AI and script access under Basics. Save each server separately.",
                );
            },
        );
        drop(config);
        if changed {
            self.note_client_app_edits();
        }
    }

    fn connect_assistant(&self, ui: &mut Ui) {
        static ARKHUB: OnceLock<Option<PathBuf>> = OnceLock::new();
        let exe = ARKHUB
            .get_or_init(|| std::env::current_exe().ok().map(|exe| exe.with_file_name("arkhub.exe")))
            .as_deref();
        section(
            ui,
            "Connect an AI assistant",
            "These settings hold this program's full path. Copy them again if you move the app folder.",
            |ui| {
                let hint_id = ui.make_persistent_id("mcp-copy-hint");
                if exe.is_some_and(|path| known_on_disk(ui, path, Entry::File) == Some(false)) {
                    ui.colored_label(
                        WARN,
                        "Put arkhub.exe in the same folder as the Hub before starting an assistant. You can still copy its settings now.",
                    );
                }
                ui.label("Copy settings for");
                ui.add_enabled_ui(exe.is_some(), |ui| {
                    let columns = if ui.available_width() >= 600.0 {
                        CLIENTS.len()
                    } else if ui.available_width() >= 360.0 {
                        3
                    } else {
                        2
                    };
                    let buttons = CLIENTS.map(|(name, _, _)| (name, Look::Plain));
                    for (row, labels) in CLIENTS.chunks(columns).zip(buttons.chunks(columns)) {
                        for (&(name, client, hint), button) in row.iter().zip(button_row(ui, labels)) {
                            let button = spoken(button, &format!("Copy MCP settings for {name}")).on_hover_text(hint);
                            if let Some(exe) = exe.filter(|_| button.clicked()) {
                                ui.ctx().copy_text(mcp_settings(exe, client));
                                ui.data_mut(|data| data.insert_temp(hint_id, (name, hint)));
                                self.engine.toast(if client == "claude-code" {
                                    "Command copied"
                                } else {
                                    "MCP settings copied"
                                });
                            }
                        }
                    }
                });
                if let Some((name, hint)) = ui.data(|data| data.get_temp::<(&str, &str)>(hint_id)) {
                    ui.horizontal_wrapped(|ui| {
                        pill(ui, name, GOOD);
                        ui.label(RichText::new(hint).color(MUTED));
                    });
                }
                if let Some(exe) = exe {
                    let path = exe.to_string_lossy();
                    // One row high: a layout centred on the height left would push the row down a tall window.
                    let row = egui::vec2(ui.available_width(), BUTTON_HEIGHT);
                    ui.allocate_ui_with_layout(row, Layout::right_to_left(Align::Center), |ui| {
                        if spoken(icon_button(ui, icon::COPY, "Copy", Look::Plain), "Copy command line program path").clicked() {
                            ui.ctx().copy_text(path.to_string());
                            self.engine.toast("Path copied");
                        }
                        ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                            ui.label("Program");
                            let label = ui.add(egui::Label::new(RichText::new(path.as_ref()).monospace()).truncate());
                            cut_hover(ui, label, &path, egui::TextStyle::Monospace.resolve(ui.style()));
                        });
                    });
                    ui.label(RichText::new("Run it with a command such as servers or start. Add help to list them all.").color(MUTED));
                } else {
                    ui.label(RichText::new("Couldn't find this program's folder.").color(WARN));
                }
            },
        );
    }

    pub(super) fn preview_cli(&mut self) {
        let mut config = self.engine.config();
        config.cli_enabled = true;
        config.cli_allow_risky = true;
        for (server, access) in config.servers.iter_mut().zip([2, 1]) {
            server.tool_access = access;
        }
        drop(config);
        let at = chrono::Local::now();
        let mut status = lock(&self.engine.tools);
        status.state = ToolsState::Listening;
        status.clients = vec!["Claude Desktop".into(), "Cursor".into()];
        status.last_request = Some((at, "Claude Desktop".into()));
        status.recent = [
            ("Claude Desktop backed up The Island PvE through MCP.", ToolTone::Good),
            (
                "Cursor asked to restart Ragnarok Cluster, which is set to Watch only.",
                ToolTone::Warn,
            ),
            ("The Island PvE couldn't answer a console command.", ToolTone::Bad),
        ]
        .into_iter()
        .enumerate()
        .map(|(i, (text, tone))| ToolEvent {
            at: at - chrono::TimeDelta::minutes(i as i64),
            text: text.into(),
            tone,
        })
        .collect();
    }
}
