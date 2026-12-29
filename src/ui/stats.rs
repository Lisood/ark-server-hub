//! Live measurements and saved history for one server. No network or disk work on the UI thread.
use super::theme::*;
use super::App;
use crate::config::Server;
use crate::history::ServerStats;
use eframe::egui::{self, RichText, Ui};
use std::sync::Arc;

impl App {
    pub(super) fn server_stats(&mut self, ui: &mut Ui, index: usize) {
        let Some(server) = self.view_of(index) else { return };
        let remote = self.on_client();
        let supported = self.client.as_ref().is_none_or(|link| link.refusal("serverStats").is_none());
        let reading = if remote {
            let state = self.engine.state_of(index).unwrap_or(crate::engine::State::Stopped);
            let answer = self.remote_stats(&server.endpoint, state);
            if supported {
                ui.ctx().request_repaint_after(super::client::stats::refresh_interval(state));
            }
            answer
        } else {
            // A profile can disappear between fetching the shared settings and drawing this frame.
            let config = self.engine.config();
            let Some(current) = config.servers.get(index).filter(|s| s.endpoint == server.endpoint) else {
                return;
            };
            self.engine
                .live()
                .get(index)
                .map(|live| Ok(Arc::new(ServerStats::capture(current, live))))
        };
        egui::ScrollArea::vertical().auto_shrink(false).show(ui, |ui| {
            match &reading {
                Some(Ok(stats)) => live_card(ui, stats, remote),
                Some(Err(reason)) => {
                    banner(ui, WARN, reason, None);
                }
                None => busy_line(ui, RichText::new("Reading server stats…").color(MUTED)),
            }
            // Keep the timeline above details whose height depends on the install path.
            if supported {
                self.history_card(ui, &server.endpoint);
            }
            if self.client.as_ref().is_none_or(|link| link.refusal("startupReview").is_none()) {
                ui.push_id(("startup-review", &server.endpoint), |ui| {
                    ui.collapsing("Since last successful start", |ui| {
                        let review = if remote {
                            match self.remote_startup_review(&server.endpoint) {
                                Some(Ok(lines)) => lines,
                                Some(Err(why)) => {
                                    banner(ui, WARN, &why, None);
                                    return;
                                }
                                None => {
                                    busy_line(ui, RichText::new("Reading host startup history…").color(MUTED));
                                    return;
                                }
                            }
                        } else {
                            Arc::new(super::client::stats::StartupReview {
                                lines: self.engine.startup_comparison(&server),
                                revision: self.engine.empty_start_revision(&server),
                            })
                        };
                        for line in &review.lines {
                            ui.label(line);
                        }
                        if let Some(revision) = review.revision.as_ref().filter(|_| {
                            self.engine.state_of(index) == Some(crate::engine::State::Stopped)
                                && self.client_why("emptyStartOnce").is_none()
                        }) {
                            let key = ui.scope_id().with(("confirm-empty", remote, revision));
                            let mut confirmed = ui.data(|data| data.get_temp::<bool>(key)).unwrap_or(false);
                            ui.colored_label(WARN, "Starting without mods can permanently remove modded items, structures and creatures. Check your backup first.");
                            tick(ui, &mut confirmed, "I have reviewed this server and intend to start without active mods.");
                            if danger_if(ui, confirmed, "Start once without active mods").clicked() {
                                confirmed = false;
                                if remote {
                                    self.client_send(Some(index), super::client::Built::start_empty_once(&server.endpoint, &server.name, revision));
                                } else {
                                    self.engine.start_empty_in_background(index, server.endpoint.clone(), revision.clone());
                                }
                            }
                            ui.data_mut(|data| data.insert_temp(key, confirmed));
                        }
                        ui.label(RichText::new("Changes are clues. Game readiness does not confirm plugin or RCON health.").color(MUTED));
                        ui.horizontal_wrapped(|ui| {
                            use super::Page;
                            for (label, page) in [
                                ("Console", Page::Console), ("Launch options", Page::Launch), ("Mods", Page::Mods),
                                ("Game settings", Page::GameSettings), ("Server plugins", Page::ServerApi),
                                ("Updates and crashes", Page::Updates), ("Backups", Page::Backups),
                            ] {
                                if ui.link(label).clicked() {
                                    self.open_page(page);
                                }
                            }
                        });
                    });
                });
            }
            // Do not mix measurements with unsaved drafts in a connected window.
            let profile = self
                .client
                .as_ref()
                .and_then(|link| link.host_copy.get(&server.endpoint))
                .unwrap_or(&server);
            if self.server_information(ui, profile, reading.as_ref().and_then(|r| r.as_deref().ok())) {
                self.open_page(super::Page::Launch);
            }
        });
    }

    fn server_information(&self, ui: &mut Ui, server: &Server, stats: Option<&ServerStats>) -> bool {
        let mut launch = false;
        card(ui, |ui| {
            ui.horizontal_wrapped(|ui| {
                card_title(ui, "Server information");
                launch = ui.link("View port settings").clicked();
            });
            ui.spacing_mut().item_spacing.y = 6.0;
            let row = |ui: &mut Ui, label: &str, value: &str| {
                ui.horizontal_top(|ui| {
                    ui.allocate_ui(egui::vec2(126.0, 0.0), |ui| {
                        ui.set_width(126.0);
                        ui.label(RichText::new(label).color(MUTED));
                    });
                    ui.add(egui::Label::new(value).selectable(true).wrap());
                });
            };
            row(ui, "Map", &map_name(&server.map));
            if !server.session_name.is_empty() {
                row(ui, "Session name", &server.session_name);
            }
            if let Some(s) = stats {
                if !s.version.is_empty() {
                    row(ui, "Game version", &s.version);
                }
                if let Some((build, branch)) = self.installed_build(ui, server).filter(|(id, _)| id != "0") {
                    row(ui, "Steam build", &format!("{build} ({branch})"));
                }
                let mut ports = vec![format!("Game UDP {}", s.game_port)];
                if let Some(port) = s.data_port {
                    ports.push(format!("Data UDP {port}"));
                }
                ports.push(s.console_port.map_or_else(|| "RCON off".into(), |port| format!("RCON TCP {port}")));
                let label = if s.verified_ports { "Active ports" } else { "Configured ports" };
                row(ui, label, &ports.join("     "));
                if !s.verified_ports && s.uptime.is_some() {
                    ui.label(
                        RichText::new("Active ports could not be verified. Launch options may override these settings.")
                            .small()
                            .color(WARN),
                    );
                }
                if !self.on_client() && s.verified_ports {
                    let ip = crate::engine::lock(&self.engine.public_ip).clone();
                    if let Some(ip) = ip {
                        let address = crate::net::shown_endpoint(&ip, s.game_port, self.engine.config().hide_public_ip);
                        row(ui, "Public address", &address);
                    }
                }
            }
            if !server.folder.is_empty() {
                row(ui, "Install folder", &server.folder);
            }
        });
        launch
    }
}

fn live_card(ui: &mut Ui, stats: &ServerStats, remote: bool) {
    card(ui, |ui| {
        let warning = stats.unresponsive || stats.console_down;
        let running = stats.state == crate::engine::State::Running.label();
        let colour = if warning {
            WARN
        } else if running {
            GOOD
        } else {
            MUTED
        };
        ui.spacing_mut().item_spacing.y = 6.0;
        ui.horizontal_wrapped(|ui| {
            card_title(ui, "Current status");
            pill(ui, &stats.state, colour);
            if remote {
                ui.label(RichText::new("From host").color(MUTED).small());
            }
        });
        let measured = stats.uptime.is_some() || stats.memory > 0 || stats.cpu > 0.0 || stats.players > 0;
        if measured {
            let uptime = stats.uptime.map_or_else(
                || "Pending".into(),
                |seconds| {
                    if seconds < 60 {
                        "< 1 min".into()
                    } else {
                        duration_text(seconds)
                    }
                },
            );
            let players = if stats.console_down || stats.unresponsive {
                format!("{} last seen", stats.players)
            } else if stats.capacity == 0 {
                stats.players.to_string()
            } else {
                format!("{} / {}", stats.players, stats.capacity)
            };
            let figures = [
                ("Players", players, ACCENT),
                ("CPU", cpu_text(stats.cpu), LINK),
                ("Memory", crate::process::format_bytes(stats.memory), GOOD),
                ("Uptime", uptime, TEXT),
            ];
            let columns = if ui.available_width() < 560.0 { 2 } else { 4 };
            ui.spacing_mut().item_spacing.x = 24.0;
            for row in figures.chunks(columns) {
                ui.columns(columns, |cells| {
                    for (i, (cell, (label, value, tint))) in cells.iter_mut().zip(row).enumerate() {
                        cell.spacing_mut().item_spacing.y = 2.0;
                        cell.label(RichText::new(*label).color(MUTED).small());
                        cell.add(egui::Label::new(RichText::new(value).size(scale::PAGE).family(semibold()).color(*tint)).wrap());
                        if i > 0 {
                            let rect = cell.min_rect();
                            cell.painter()
                                .vline(rect.left() - 12.0, rect.y_range(), egui::Stroke::new(1.0, LINE));
                        }
                    }
                });
            }
        } else {
            let note = if running || stats.state == crate::engine::State::Starting.label() {
                "Waiting for the first process readings."
            } else {
                "Live readings appear when the server runs. You can still view history."
            };
            ui.label(RichText::new(note).color(MUTED));
        }
        if stats.unresponsive {
            ui.label(RichText::new("The server isn't answering. It may still be saving.").color(WARN));
        } else if stats.console_down {
            ui.label(RichText::new("The console isn't responding. The player count may be out of date.").color(WARN));
        } else if stats.capacity > 0 && stats.players >= stats.capacity as usize {
            ui.label(RichText::new("All player slots are occupied.").color(WARN));
        }
    });
}
