//! Which events send a message to Discord, Slack or Teams.
use super::menus::NO_OTHERS;
use super::theme::*;
use super::{put_back, App};
use crate::config::{NamedHook, Server};
use crate::webhooks::{self, ALERTS};
use eframe::egui::{self, RichText, Ui};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};

/// The copy whose question and toast say which servers it leaves with nowhere to send.
pub(super) const ALERTS_COPY: &str = "Alerts";

/// The alerts this server has on that go nowhere: no link of its own, or a saved link that is gone.
pub(super) fn unsent(server: &Server, hooks: &[NamedHook]) -> Vec<&'static str> {
    missing_destinations(server, hooks, false, true)
}

fn has_link(url: &str) -> bool {
    match crate::host::api::app_settings::mirror::kept_link_state(url) {
        Some(state) => state == "set",
        None => webhooks::validate_webhook_url(url).is_ok(),
    }
}

fn missing_destinations(server: &Server, hooks: &[NamedHook], saved_default: bool, links_known: bool) -> Vec<&'static str> {
    let goes = |hook: &str| {
        (if hook.trim().is_empty() { saved_default } else { !links_known })
            || webhooks::destination(server, hooks, hook).is_some_and(has_link)
    };
    server
        .alerts
        .iter()
        .zip(ALERTS)
        .filter(|(rule, _)| rule.enabled && !goes(&rule.hook))
        .map(|(_, (_, label))| label)
        .collect()
}

/// Explain what leaves the server for events whose wording is automatic.
fn automatic_message(alert: webhooks::Alert) -> Option<&'static str> {
    use webhooks::Alert::{AdminCommands, Chat, Countdown, Failed, Players};
    match alert {
        Players => Some("Player name and join or leave notice"),
        Chat => Some("Player chat messages"),
        AdminCommands => Some("Commands and matching log lines"),
        Countdown => Some("Time remaining before shutdown"),
        Failed => Some("Details of the failure"),
        _ => None,
    }
}

pub(super) fn copy_alerts(source: &Server, target: &mut Server) {
    target.alerts.clone_from(&source.alerts);
    target.alert_ten_seconds = source.alert_ten_seconds;
    target.alert_folder_name = source.alert_folder_name;
    target.admin_tags.clone_from(&source.admin_tags);
}

/// The same, with the webhook link for a server that has none of its own.
pub(super) fn copy_alerts_and_link(source: &Server, target: &mut Server) {
    copy_alerts(source, target);
    if target.webhook_url.trim().is_empty() {
        target.webhook_url.clone_from(&source.webhook_url);
    }
}

/// Which servers have alerts on that go nowhere, in words for the end of a message, or nothing.
pub(super) fn nowhere_note<'a>(hooks: &[NamedHook], servers: impl IntoIterator<Item = &'a Server>) -> String {
    let missing: Vec<String> = servers
        .into_iter()
        .filter_map(|server| {
            let unsent = unsent(server, hooks);
            (!unsent.is_empty()).then(|| format!("{} ({})", server.name, unsent.join(", ")))
        })
        .collect();
    if missing.is_empty() {
        String::new()
    } else {
        format!(
            ". These alerts have nowhere to go, so they aren't sent: {}. Add a webhook link there",
            missing.join("; ")
        )
    }
}

impl App {
    pub(super) fn alerts_page(&mut self, ui: &mut Ui, index: usize) {
        let links_known = self.client_app_settings_card(ui) && self.host_app_fields_available(&["hooks"]);
        let hooks = self.engine.config().hooks.clone();
        let Some((base, mut server)) = self.edit_copy(index) else { return };
        let s = &mut server;
        let mut changed = false;
        let mut test = None;
        let mut copy = false;
        let on_client = self.on_client();
        let saved_default = self.host_secret_set(&s.endpoint, "webhook_url");
        egui::ScrollArea::vertical().auto_shrink(false).show(ui, |ui| {
            section(ui, "Webhook link", "A webhook is a link your chat app gives you so this app can post to a channel. Paste it here.", |ui| {
                if saved_default && s.webhook_url.is_empty() {
                    ui.label(RichText::new("Webhook saved on the host. Leave blank to keep it.").color(MUTED));
                }
                ui.horizontal_wrapped(|ui| {
                    changed |= password_hinted(ui, &mut s.webhook_url, "Paste your webhook link", "Webhook link").changed();
                    let id = ui.make_persistent_id(("test-webhook", &s.endpoint));
                    let sending = ui.data(|d| d.get_temp::<Arc<AtomicBool>>(id)).is_some_and(|busy| busy.load(Ordering::Relaxed));
                    let can_test = !on_client && !s.webhook_url.trim().is_empty();
                    let why = if on_client {
                        "Webhook tests run on the host"
                    } else {
                        "Paste a link first"
                    };
                    if sending {
                        busy_line(ui, "Sending test…");
                    } else if ActionIcon::Send.button(ui, can_test, "Send a test").on_disabled_hover_text(why).clicked() {
                        let busy = Arc::new(AtomicBool::new(true));
                        ui.data_mut(|d| d.insert_temp(id, busy.clone()));
                        test = Some((s.webhook_url.clone(), s.name.clone(), busy));
                    }
                });
            });
            if s.alerts.len() < ALERTS.len() {
                s.alerts.resize(ALERTS.len(), Default::default());
            }
            let enabled = s.alerts.iter().take(ALERTS.len()).filter(|rule| rule.enabled).count();
            let unsent = missing_destinations(s, &hooks, saved_default, links_known);
            if enabled == 0 {
                banner(ui, MUTED, "Alerts are off. Choose the events you want to send below.", None);
            } else if !saved_default && s.webhook_url.trim().is_empty() && !s.alerts.iter().any(|rule| rule.enabled && !rule.hook.trim().is_empty()) {
                let next = if hooks.is_empty() { "Paste a webhook link above." } else { "Paste a link above or choose saved links below." };
                banner(ui, WARN, &format!("{} enabled but missing a destination. {next}", plural(enabled, "alert")), None);
            } else if !unsent.is_empty() {
                banner(ui, WARN, &format!("Check the destination for {}. Choose a working link for each event below.", unsent.join(", ")), None);
            }
            section(ui, "What to send", "", |ui| {
                if !on_client && webhooks::paused(&s.webhook_url) {
                    ui.label(RichText::new("Alerts to this link are paused for a few minutes because it couldn't be reached. Send a test or change the link to start them again now.").color(WARN));
                }
                let width = ui.available_width();
                let destinations = !hooks.is_empty() || s.alerts.iter().any(|rule| !rule.hook.is_empty());
                let filter_id = ui.make_persistent_id(("alerts-missing", &s.endpoint));
                let mut missing_only = ui.data(|data| data.get_temp::<bool>(filter_id)).unwrap_or(false);
                if destinations && !unsent.is_empty() && unsent.len() < ALERTS.len() {
                    if tick(ui, &mut missing_only, format!("Only show alerts without a destination ({})", unsent.len())).changed() {
                        ui.data_mut(|data| data.insert_temp(filter_id, missing_only));
                    }
                } else if missing_only {
                    missing_only = false;
                    ui.data_mut(|data| data.remove::<bool>(filter_id));
                }
                let compact = width < 660.0 && destinations;
                let show_column = destinations && !compact;
                let message_width = (width - if show_column { 405.0 } else { 230.0 }).clamp(110.0, 360.0);
                egui::Grid::new(("alerts", compact, destinations)).num_columns(if show_column { 3 } else { 2 }).spacing([12.0, 8.0]).show(ui, |ui| {
                    ui.label(RichText::new(format!("Event ({enabled} of {} on)", ALERTS.len())).small().strong().color(MUTED));
                    ui.label(RichText::new("Message").small().strong().color(MUTED));
                    if show_column {
                        ui.label(RichText::new("Destination").small().strong().color(MUTED));
                    }
                    ui.end_row();
                    for (i, (_, label)) in ALERTS.iter().enumerate() {
                        if missing_only && !unsent.contains(label) {
                            continue;
                        }
                        let rule = &mut s.alerts[i];
                        ui.push_id(("alert-switch", &s.endpoint, i), |ui| {
                            changed |= tick(ui, &mut rule.enabled, *label).changed();
                        });
                        if let Some(description) = automatic_message(ALERTS[i].0) {
                            ui.allocate_ui_with_layout(
                                egui::vec2(message_width, ui.spacing().interact_size.y),
                                egui::Layout::left_to_right(egui::Align::Center),
                                |ui| {
                                    ui.add(egui::Label::new(RichText::new(description).color(MUTED)).truncate())
                                        .on_hover_text(description);
                                },
                            );
                        } else {
                            let id = ui.make_persistent_id(("alert-message", &s.endpoint, i));
                            let message = ui.add_sized([message_width, ui.spacing().interact_size.y], egui::TextEdit::singleline(&mut rule.message).id(id));
                            ui.ctx().accesskit_node_builder(message.id, |node| node.set_label(format!("{label} message")));
                            changed |= message.changed();
                        }
                        if !destinations {
                            ui.end_row();
                            continue;
                        }
                        // A name that matches no saved link sends nothing, so it is flagged here rather than left looking fine.
                        let missing = links_known && !rule.hook.trim().is_empty() && hooks.iter().find(|hook| webhooks::same_hook_name(&hook.name, &rule.hook)).is_none_or(|hook| !has_link(&hook.url));
                        if compact {
                            ui.end_row();
                            ui.label(RichText::new("Destination").small().color(MUTED));
                        }
                        if !links_known && !rule.hook.trim().is_empty() {
                            ui.label(RichText::new(&rule.hook).color(MUTED)).on_hover_text("Saved links are unavailable on this host.");
                        } else if hooks.is_empty() && !missing {
                            ui.label(if compact { "This server's link" } else { "" });
                        } else {
                            let text = if rule.hook.trim().is_empty() { "This server's link".to_string() } else if missing { format!("{} (missing, not sent)", rule.hook) } else { rule.hook.clone() };
                            ui.horizontal(|ui| {
                                egui::ComboBox::from_id_salt(("hook", i)).width(156.0).truncate().selected_text(RichText::new(&text).color(if missing { WARN } else { ui.visuals().text_color() })).show_ui(ui, |ui| {
                                    changed |= ui.selectable_value(&mut rule.hook, String::new(), "This server's link").changed();
                                    for hook in &hooks {
                                        changed |= ui.selectable_value(&mut rule.hook, hook.name.clone(), hook.name.as_str()).changed();
                                    }
                                }).response.on_hover_text(text);
                            });
                        }
                        ui.end_row();
                    }
                });
                ui.label(RichText::new("Save more links under App settings to send different alerts to different channels.").color(MUTED));
            });
            section(ui, "Options", "", |ui| {
                changed |= tick(ui, &mut s.alert_ten_seconds, "Include the last 10 seconds of the countdown").changed();
                changed |= tick(ui, &mut s.alert_folder_name, "Use the folder name instead of the server name in alerts").changed();
                form(ui, "alert-options", |ui| {
                    field(ui, "Extra log words", "Log lines with any of these words, separated by commas, are sent with admin commands.", |ui| {
                        changed |= wide_text(ui, &mut s.admin_tags).changed();
                    });
                });
            });
            if on_client {
                ui.colored_label(MUTED, "To copy alerts between servers, open Alerts on the host computer.");
            } else if icon_button_if(ui, self.has_other_servers(), icon::COPY, "Copy these alerts to all servers", Look::Plain).on_disabled_hover_text(NO_OTHERS).clicked() {
                copy = true;
            }
        });
        self.keep_edits(index, base, server, changed, |before, after, stored| put_back!(before, after => stored; webhook_url, alerts, alert_ten_seconds, alert_folder_name, admin_tags));
        if copy {
            self.copy_to_all(index, ALERTS_COPY, copy_alerts);
        }
        if let Some((url, name, busy)) = test {
            struct ClearBusy(Arc<AtomicBool>);
            impl Drop for ClearBusy {
                fn drop(&mut self) {
                    self.0.store(false, Ordering::Relaxed);
                }
            }
            let (engine, ctx) = (self.engine.clone(), ui.ctx().clone());
            std::thread::spawn(move || {
                let _clear = ClearBusy(busy);
                let sent = webhooks::test(&url, &name);
                drop(_clear);
                engine.toast(sent.map_or_else(
                    |e| format!("The test failed: {e}"),
                    |()| format!("Test sent for {name}. Check your channel."),
                ));
                ctx.request_repaint();
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unreadable_host_links_are_flagged_even_when_the_marker_is_present() {
        let mut config = crate::config::Config::default();
        crate::host::api::app_settings::mirror::apply(
            &mut config,
            &serde_json::json!({
                "settings":{"app":{"hooks":[{"name":"Broken","url":"unreadable","at":0},{"name":"Saved","url":"set","at":1}]}}
            }),
        );
        assert!(!has_link(&config.hooks[0].url));
        assert!(has_link(&config.hooks[1].url));
    }

    #[test]
    fn missing_or_blank_saved_destinations_do_not_fall_back_to_the_server_link() {
        let mut server = Server {
            webhook_url: "https://example.invalid/default".into(),
            alerts: vec![Default::default()],
            ..Default::default()
        };
        server.alerts[0].enabled = true;
        server.alerts[0].hook = "Team".into();
        let mut hook = NamedHook {
            name: "team".into(),
            url: "  ".into(),
            ..Default::default()
        };
        assert_eq!(unsent(&server, &[]), [ALERTS[0].1]);
        assert_eq!(unsent(&server, std::slice::from_ref(&hook)), [ALERTS[0].1]);
        hook.url = "http://hooks.slack.com/services/fixture".into();
        assert_eq!(unsent(&server, std::slice::from_ref(&hook)), [ALERTS[0].1]);
        hook.url = "https://example.invalid/team".into();
        assert!(unsent(&server, &[hook]).is_empty());
    }
}
