//! Local, in-memory breeding comparisons. Only the reviewed batch goes to Game settings.
use super::client::HostIni;
use super::theme::{card, card_title, pill, primary, GOOD, LINK, MUTED, WARN};
use super::App;
use crate::web::breeding::{event_rates, from_ini, Rates, Seconds, Species, DEFAULT_SELECTION, KEYS, SPECIES};
use crate::{catalog, config::Server, dynamic, launch, settings_file};
use chrono::{DateTime, Local};
use eframe::egui::{self, Ui};
use std::sync::{Arc, Mutex};

fn duration(Seconds(seconds): Seconds) -> String {
    if seconds < 1.0 {
        return "<1s".into();
    }
    let s = seconds.round() as u64;
    format!("{}h {:02}m {:02}s", s / 3600, s / 60 % 60, s % 60)
}

#[derive(Clone)]
struct Report {
    read_at: DateTime<Local>,
    normal: Rates,
    scenarios: Vec<(String, Result<Rates, String>)>,
    transition: Option<DateTime<Local>>,
}

// The host's INI read already overlays queued changes. It never includes a second
// copy of the underlying files. Keep this path independent of local filesystem APIs.
fn host_pair(files: &[HostIni]) -> Option<[&HostIni; 2]> {
    let [game, user] = files else { return None };
    ([game.name, user.name] == settings_file::FILES && files.iter().all(|file| !file.revision.trim().is_empty())).then_some([game, user])
}

fn host_report([game, user]: [&HostIni; 2]) -> Result<Report, String> {
    let normal = from_ini(&game.content, &user.content)?;
    let label = if game.waiting || user.waiting {
        "Host, next start including queued settings"
    } else {
        "Host, saved rates before live overrides"
    };
    Ok(Report {
        read_at: Local::now(),
        normal,
        scenarios: vec![(label.into(), Ok(normal))],
        transition: None,
    })
}

fn profile_preview(normal: Rates, base: &str, profile: &str) -> Result<Rates, String> {
    // Profile selection is explicit. Do not infer which event is running from
    // this computer's clock or assume the host has the same timezone.
    let source = Server {
        dynamic_base: format!("{base}\n{profile}"),
        ..Server::default()
    };
    event_rates(&source, normal, Local::now())
}

fn snapshot(server: &Server, index: usize, port: u16) -> Result<Report, String> {
    let files = settings_file::read_files(server);
    if let Some(error) = files.error {
        return Err(error);
    }
    let [(_, game), (_, user)] = files.texts.as_slice() else {
        return Err("Both settings files are needed.".into());
    };
    let normal = from_ini(game, user)?;
    let next = settings_file::FILES.map(|file| {
        let text = if file == "Game.ini" { game } else { user };
        launch::waiting_over(server, index, port, file, text)
    });
    let queued = !server.pending_files.is_empty() || !server.pending_ini.is_empty();
    let next_rates = if queued && next.iter().all(Option::is_none) {
        Err("Check the pending settings in Game settings.".into())
    } else {
        from_ini(next[0].as_deref().unwrap_or(game), next[1].as_deref().unwrap_or(user))
    };
    let now = Local::now();
    let mut scenarios = vec![
        ("Saved rates".into(), Ok(normal)),
        ("Next start, before live rates".into(), next_rates),
    ];
    let transition = server.dynamic_enabled.then(|| dynamic::next_change(server, now)).flatten();
    if server.dynamic_enabled {
        for at in std::iter::once(now).chain(transition) {
            let label = dynamic::active_names(server, at)
                .into_iter()
                .next()
                .unwrap_or_else(|| "Always on".into());
            let when = if at == now {
                "Live target".into()
            } else {
                format!("After {}", at.format("%a %d %b %H:%M %Z"))
            };
            scenarios.push((format!("{when}, {label}"), event_rates(server, normal, at)));
        }
    }
    Ok(Report {
        read_at: now,
        normal,
        scenarios,
        transition,
    })
}

#[derive(Default)]
struct Reader {
    worker: crate::background::Background,
    loading: bool,
    result: Option<Result<Report, String>>,
}

#[derive(Clone, Copy, PartialEq)]
enum Review {
    Trial,
    Suggested,
}

#[derive(Clone, Default)]
struct Comparison {
    reader: Arc<Mutex<Reader>>,
    selected: Option<[bool; SPECIES.len()]>,
    trial: Option<[String; 4]>,
    baseline: Option<Rates>,
    review: Option<Review>,
    host_report: Option<Result<Report, String>>,
    profile: Option<usize>,
}

/// The calculator has its own scroll area so it never squeezes the settings editor.
fn calculator(ui: &mut Ui, key: impl std::hash::Hash + std::fmt::Debug, preview: bool, draw: impl FnOnce(&mut Ui)) {
    let id = ui.make_persistent_id(key);
    let mut open = ui.data(|d| d.get_temp::<bool>(id)).unwrap_or(preview);
    if ui.button("Breeding calculator").clicked() {
        open = true;
    }
    if open {
        use super::theme::{closable_title, modal};
        let shown = modal(ui.ctx(), "breeding-calculator", |ui| {
            let room = ui.ctx().content_rect().size() - egui::vec2(88.0, 162.0);
            ui.set_width(room.x.clamp(250.0, 960.0));
            // Give the scroll area the viewport budget instead of egui's initial floating-area height.
            ui.set_max_height(room.y.clamp(160.0, 660.0) + 48.0);
            if closable_title(ui, "Breeding calculator") {
                ui.close();
            }
            ui.add_space(6.0);
            egui::ScrollArea::vertical()
                .id_salt(id.with("rates"))
                .auto_shrink(false)
                .max_height(room.y.clamp(160.0, 660.0))
                .show(ui, draw);
        });
        open = !shown.should_close();
        ui.data_mut(|d| d.insert_temp(id, open));
    }
}

fn show_rates(ui: &mut Ui, label: &str, rates: Rates, selected: &[&Species]) {
    let [h, g, c, a] = rates.0;
    ui.horizontal_wrapped(|ui| {
        card_title(ui, label);
        ui.colored_label(
            MUTED,
            format!("Hatch / gestation ×{h}    Growth ×{g}    Care interval ×{c}    Amount ×{a}"),
        );
    });
    if let Some(warning) = rates.review_warning() {
        ui.colored_label(WARN, warning);
    }
    let wide = ui.available_width() >= 830.0;
    let headers = [
        "Creature",
        "Egg / gestation",
        "Growth",
        "First care",
        "Chances",
        "Imprint",
        "Time left",
    ];
    let table = ui.next_auto_id();
    let row = |ui: &mut Ui, species: &Species| {
        let f = rates.forecast(species);
        let tone = if f.near_boundary || f.percent < 100.0 || f.available == 0 {
            WARN
        } else {
            GOOD
        };
        let values = [
            duration(f.birth),
            duration(f.mature),
            duration(f.first),
            f.available.to_string(),
            f.imprint_label(),
            if f.available == 0 { "Too late".into() } else { duration(f.margin) },
        ];
        ui.strong(species.name).on_hover_text(species.class);
        for (i, value) in values.into_iter().enumerate() {
            let stage = if species.gestates { "Gestation" } else { "Incubation" };
            let heading = if i == 0 { stage } else { headers[i + 1] };
            let text = if wide { value } else { format!("{heading}  {value}") };
            if i == 4 {
                pill(ui, &text, tone);
            } else if i == 5 && (f.available == 0 || f.near_boundary) {
                ui.colored_label(WARN, text);
            } else {
                ui.label(text).on_hover_text(heading);
            }
        }
    };
    if wide {
        egui::Grid::new(table)
            .striped(true)
            .min_col_width(0.0)
            .spacing([((ui.available_width() - 615.0) / 7.0).clamp(14.0, 48.0), 8.0])
            .show(ui, |ui| {
                for header in headers {
                    ui.colored_label(MUTED, header);
                }
                ui.end_row();
                for species in selected {
                    row(ui, species);
                    ui.end_row();
                }
            });
    } else {
        for species in selected {
            ui.horizontal_wrapped(|ui| row(ui, species));
        }
    }
    for species in selected {
        if rates.forecast(species).near_boundary {
            ui.colored_label(
                WARN,
                format!("{} care falls within 1s of maturity. The count may vary.", species.name),
            );
        }
    }
}

impl App {
    pub(super) fn host_breeding_calculator(&mut self, ui: &mut Ui, index: usize, server: &Server, files: &[HostIni]) {
        let Some(link) = self.client.as_ref() else { return };
        let endpoint = server.endpoint.as_str();
        if self.settings.loaded_for != Some(index) || self.settings.loaded_endpoint.as_deref() != Some(endpoint) {
            return;
        }
        let host = link.salt();
        calculator(ui, ("host-breeding", host, endpoint), false, |ui| {
            if let Some(reason) = self.client_why("iniRead") {
                ui.colored_label(WARN, reason);
                return;
            }
            let Some(pair) = host_pair(files) else {
                ui.colored_label(WARN, "Waiting for both host files and their revisions.");
                return;
            };
            // New revisions invalidate the previous proposal, even if a
            // different setting changed. Never cache the host's file text here.
            let id = ui.make_persistent_id((
                "host-breeding-state",
                host,
                endpoint,
                pair.map(|file| (&file.revision, file.waiting)),
            ));
            let mut state = ui.data_mut(|data| data.get_temp::<Comparison>(id).unwrap_or_default());
            ui.scope(|ui| {
                let mut report = match state.host_report.get_or_insert_with(|| host_report(pair)).clone() {
                    Ok(report) => report,
                    Err(error) => {
                        ui.colored_label(WARN, error);
                        return;
                    }
                };
                ui.small("Uses the host’s last INI reply. Drafts are excluded. Live profile timing is unavailable here.");
                if let Some(source) = self
                    .client
                    .as_ref()
                    .and_then(|link| link.host_copy.get(endpoint))
                    .filter(|s| s.dynamic_enabled)
                {
                    let chosen = state.profile.and_then(|i| source.dynamic_profiles.get(i));
                    let label = chosen.map_or("Always on", |p| p.name.as_str());
                    egui::ComboBox::from_id_salt("breeding-profile")
                        .selected_text(label)
                        .show_ui(ui, |ui| {
                            if ui.selectable_value(&mut state.profile, None, "Always on").changed() {
                                state.review = None;
                            }
                            for (i, profile) in source.dynamic_profiles.iter().enumerate() {
                                if ui.selectable_value(&mut state.profile, Some(i), &profile.name).changed() {
                                    state.review = None;
                                }
                            }
                        });
                    let rates = profile_preview(report.normal, &source.dynamic_base, chosen.map_or("", |p| p.ini.as_str()));
                    report.scenarios.push((format!("Profile preview, {label}"), rates));
                }
                self.breeding_results(ui, index, server, &mut state, report, Some(pair));
            });
            ui.data_mut(|data| data.insert_temp(id, state));
        });
    }

    fn host_breeding_refusal(&self, index: usize, endpoint: &str, pair: [&HostIni; 2]) -> Option<String> {
        let Some(link) = &self.client else {
            return Some("The host has disconnected.".into());
        };
        if let Some(reason) = link.refusal("iniRead").or_else(|| link.refusal("iniEdit")) {
            return Some(reason);
        }
        if self.locked || self.settings.raw_unsaved() || self.settings.unsaved() || self.settings.drafts_unsaved() {
            return Some("Unlock settings and finish pending edits first.".into());
        }
        if self.settings.loaded_for != Some(index)
            || self.settings.loaded_endpoint.as_deref() != Some(endpoint)
            || self.engine.config().servers.get(index).is_none_or(|s| s.endpoint != endpoint)
        {
            return Some("Reopen the selected host profile before reviewing.".into());
        }
        let view = crate::remote_host::lock(&link.session.view);
        if view.host_id.is_none() || !view.servers.iter().any(|server| server.id == endpoint) {
            return Some("Wait for the host to confirm this profile.".into());
        }
        if matches!(view.saves.get(endpoint), Some(crate::remote_host::SaveState::Saving)) {
            return Some("Wait for the host to finish saving.".into());
        }
        if pair.iter().any(|file| view.ini_draft(endpoint, file.name).is_some()) {
            return Some("Save or discard your existing host INI draft before staging breeding rates.".into());
        }
        // A reply can arrive between drawing the editor and approving a proposal.
        let current = view
            .reads
            .get(&crate::remote_host::ini_key(endpoint))
            .and_then(|fetch| fetch.result.as_ref().ok());
        if current.is_none_or(|body| {
            body.get("profileId").is_some_and(|p| p != endpoint)
                || pair
                    .iter()
                    .any(|f| body["files"][f.name]["revision"].as_str() != Some(f.revision.as_str()))
        }) {
            return Some("Host settings changed. Wait for the refreshed comparison.".into());
        }
        None
    }

    fn stage_host_breeding(
        &mut self,
        index: usize,
        endpoint: &str,
        pair: [&HostIni; 2],
        edits: &[(&'static catalog::Setting, &str)],
    ) -> Result<(), String> {
        if let Some(reason) = self.host_breeding_refusal(index, endpoint, pair) {
            return Err(reason);
        }
        if self.settings.game_ini() != pair[0].content
            || self.settings.game_user_settings_ini() != pair[1].content
            || !self.apply_batch(index, edits)
        {
            return Err("The host editor changed. Reopen the comparison.".into());
        }
        Ok(())
    }

    pub(super) fn breeding_calculator(&mut self, ui: &mut Ui, index: usize) {
        if self.client.is_some() {
            return;
        }
        let Some(endpoint) = self
            .settings
            .loaded_endpoint
            .clone()
            .filter(|_| self.settings.loaded_for == Some(index))
        else {
            return;
        };
        calculator(ui, ("breeding", &endpoint), self.preview_breeding, |ui| {
            let Some(server) = self.engine.server(index).filter(|s| s.endpoint == endpoint) else {
                return;
            };
            let id = ui.make_persistent_id(("breeding-state", &endpoint, &server.folder, &server.map));
            let mut state = ui.data_mut(|data| data.get_temp::<Comparison>(id).unwrap_or_default());
            ui.scope(|ui| {
                let mut reader = crate::engine::lock(&state.reader);
                if reader.loading {
                    ui.label("Reading saved and queued breeding settings…");
                    return;
                }
                let changed = reader
                    .result
                    .as_ref()
                    .and_then(|r| r.as_ref().ok())
                    .and_then(|r| r.transition)
                    .is_some_and(|at| at <= Local::now());
                if reader.result.is_none() || changed || ui.button("Refresh rates from files and schedules").clicked() {
                    let shared = state.reader.clone();
                    let ctx = ui.ctx().clone();
                    let port = self.engine.config().dynamic_port;
                    reader.loading = true;
                    state.review = None;
                    reader.worker.run(move |done| {
                        let result = snapshot(&server, index, port);
                        drop(done);
                        let mut reader = crate::engine::lock(&shared);
                        reader.result = Some(result);
                        reader.loading = false;
                        drop(reader);
                        ctx.request_repaint();
                    });
                    ui.label("Reading breeding settings…");
                    return;
                }
                let report = reader.result.clone();
                drop(reader);
                match report {
                    Some(Ok(report)) => self.breeding_results(ui, index, &server, &mut state, report, None),
                    Some(Err(error)) => {
                        ui.colored_label(WARN, error);
                    }
                    None => {}
                }
            });
            ui.data_mut(|data| data.insert_temp(id, state));
        });
    }

    fn breeding_results(
        &mut self,
        ui: &mut Ui,
        index: usize,
        server: &Server,
        state: &mut Comparison,
        report: Report,
        host: Option<[&HostIni; 2]>,
    ) {
        ui.horizontal_wrapped(|ui| {
            card_title(ui, &server.name);
            pill(ui, "Estimates", LINK);
            ui.colored_label(MUTED, format!("Rates read {}", report.read_at.format("%d %b %H:%M:%S")));
        });
        ui.label("Choose creatures to compare their growth and care windows. Try different rates below before reviewing changes.");
        ui.small(
            "Standard variants only. Builds and mods are unverified. Assumes constant rates and immediate care. Actual imprint can vary.",
        );
        if let Some(change) = report.transition {
            ui.colored_label(
                WARN,
                format!(
                    "Profile changes {}. Compare the separate schedules below. Mid-growth effects are unknown.",
                    change.format("%d %b %H:%M %Z")
                ),
            );
        }
        if state.baseline != Some(report.normal) {
            state.baseline = Some(report.normal);
            state.trial = None;
            state.review = None;
        }
        let checked = state
            .selected
            .get_or_insert_with(|| std::array::from_fn(|i| DEFAULT_SELECTION & (1 << i) != 0));
        ui.horizontal_wrapped(|ui| {
            for (enabled, species) in checked.iter_mut().zip(&SPECIES) {
                if ui.selectable_label(*enabled, species.name).on_hover_text(species.class).clicked() {
                    *enabled = !*enabled;
                    state.review = None;
                }
            }
        });
        let selected: Vec<_> = SPECIES
            .iter()
            .zip(*checked)
            .filter_map(|(s, checked)| checked.then_some(s))
            .collect();
        let Some(shortest) = selected.iter().copied().min_by(|a, b| a.mature.0.total_cmp(&b.mature.0)) else {
            ui.label("Select a creature to compare schedules.");
            return;
        };
        let unchanged = host.is_none()
            && report
                .scenarios
                .get(1)
                .is_some_and(|(_, r)| r.as_ref().ok() == Some(&report.normal));
        for (i, (label, scenario)) in report.scenarios.iter().enumerate() {
            if unchanged && i == 1 {
                continue;
            }
            match scenario {
                Ok(rates) => card(ui, |ui| {
                    show_rates(ui, label, *rates, &selected);
                    if unchanged && i == 0 {
                        ui.colored_label(MUTED, "Next start uses the same rates before live overrides.");
                    }
                }),
                Err(error) => {
                    ui.colored_label(WARN, format!("{label}, {error}"));
                }
            }
        }
        ui.add_space(6.0);
        card_title(ui, "Try different rates");
        ui.small("First care is measured from birth. Time left is the gap between the last care and maturity.");
        let trial = state.trial.get_or_insert_with(|| report.normal.values());
        ui.horizontal_wrapped(|ui| {
            for (i, (label, rates)) in report.scenarios.iter().enumerate() {
                if unchanged && i == 1 {
                    continue;
                }
                if let Ok(rates) = rates {
                    if ui.button(format!("Try {label}")).clicked() {
                        *trial = rates.values();
                        state.review = None;
                    }
                }
            }
        });
        ui.horizontal_wrapped(|ui| {
            for (i, label) in ["Hatch", "Growth", "Interval", "Amount"].iter().enumerate() {
                ui.label(*label).on_hover_text(KEYS[i]);
                if ui
                    .add(egui::TextEdit::singleline(&mut trial[i]).desired_width(62.0).char_limit(24))
                    .changed()
                {
                    state.review = None;
                }
            }
        });
        let rates = match Rates::parse(trial) {
            Ok(rates) => rates,
            Err(error) => {
                ui.colored_label(WARN, error);
                return;
            }
        };
        card(ui, |ui| show_rates(ui, "Trial rates", rates, &selected));
        let forecast = rates.forecast(shortest);
        ui.label(format!(
            "{} matures first. Growth leaves {} for a first care interval of {}.",
            shortest.name,
            duration(forecast.mature),
            duration(forecast.first)
        ));
        let suggested = rates.suggested(shortest);
        ui.horizontal_wrapped(|ui| {
            if primary(ui, "Review trial rates").clicked() {
                state.review = Some(Review::Trial);
            }
            if suggested != rates && ui.button("Review shorter care interval").clicked() {
                state.review = Some(Review::Suggested);
            }
            if state.review.is_some() && ui.button("Cancel review").clicked() {
                state.review = None;
            }
        });
        let Some(review) = state.review else { return };
        ui.group(|ui| {
            let proposal = match review {
                Review::Suggested => {
                    ui.label("The trial interval is shortened to leave at least 5% of growth after first care.");
                    show_rates(ui, "Suggested settings", suggested, &selected);
                    suggested
                }
                Review::Trial => {
                    ui.strong("Trial settings");
                    rates
                }
            };
            if let Some(warning) = proposal.review_warning() {
                ui.colored_label(WARN, warning);
                return;
            }
            let values = proposal.values();
            let mut edits = Vec::new();
            for i in proposal.changes_from(report.normal) {
                let key = KEYS[i];
                ui.monospace(format!("{key}   {} to {}", report.normal.0[i], values[i]));
                let Some(setting) = catalog::all().iter().find(|s| s.key == key && s.file == "Game.ini") else {
                    ui.colored_label(WARN, "This rate has no guided Game.ini setting.");
                    return;
                };
                edits.push((setting, values[i].as_str()));
            }
            if edits.is_empty() {
                ui.label("These values already match the snapshot.");
                return;
            }
            if let Some(pair) = host {
                if let Some(reason) = self.host_breeding_refusal(index, &server.endpoint, pair) {
                    ui.colored_label(WARN, reason);
                    return;
                }
                ui.small("Review the Game.ini draft before saving it to the host. Live profiles can override these rates.");
                if ui.button(format!("Stage draft for {}", self.client_host())).clicked() {
                    match self.stage_host_breeding(index, &server.endpoint, pair, &edits) {
                        Err(reason) => {
                            self.engine.toast_error(reason);
                        }
                        Ok(()) => {
                            state.review = None;
                            self.engine.toast("Breeding rates added to the host Game.ini draft.");
                        }
                    }
                }
                return;
            }
            if self.locked
                || self.settings.raw_unsaved()
                || self.settings.unsaved()
                || self.settings.drafts_unsaved()
                || !server.pending_files.is_empty()
                || !server.pending_ini.is_empty()
                || self.engine.state_of(index) != Some(crate::engine::State::Stopped)
            {
                ui.label("To apply, stop the server, unlock settings and finish pending edits. Refresh before reviewing.");
                return;
            }
            ui.small("Game settings autosaves these changes. Live profiles can override them.");
            if !ui.button("Apply listed changes to Game.ini").clicked() {
                return;
            }
            if from_ini(self.settings.game_ini(), self.settings.game_user_settings_ini()).ok() != Some(report.normal) {
                self.engine.toast("Game settings changed. Refresh the rates before applying.");
            } else if self.apply_batch(index, &edits) {
                state.review = None;
                self.engine.toast("Breeding rates staged. Refresh after Game settings saves.");
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn calculator_can_be_opened_and_closed_without_leaving_settings() {
        use crate::ui::tests::{click_named, draw_headless};
        for width in [520.0, 1280.0] {
            let ctx = egui::Context::default();
            crate::ui::theme::apply(&ctx);
            let size = egui::vec2(width, 740.0);
            let mut draw = |ui: &mut Ui| {
                calculator(ui, "test-profile", false, |ui| {
                    card(ui, |ui| show_rates(ui, "Saved rates", Rates([8.0, 10.0, 0.1, 1.0]), &[&SPECIES[0]]));
                });
            };
            click_named(&ctx, size, "Breeding calculator", &mut draw);
            let opened = draw_headless(&ctx, size, vec![], &mut draw);
            assert!(
                opened.text.contains("Saved rates") && opened.text.contains("First care"),
                "{}",
                opened.text
            );
            let close = opened.named("Close").unwrap().3.unwrap();
            assert!(close.right() <= width && close.top() >= 0.0, "{close:?}");
            click_named(&ctx, size, "Close", &mut draw);
            let closed = draw_headless(&ctx, size, vec![], &mut draw);
            assert!(closed.named("Close").is_none());
        }
    }

    #[test]
    fn host_uses_only_the_served_overlay_and_explicit_profiles() {
        let mut files = settings_file::FILES.map(|name| HostIni {
            name,
            revision: "g1".into(),
            content: String::new(),
            waiting: false,
        });
        files[0].content = "[/Script/ShooterGame.ShooterGameMode]\nBabyMatureSpeedMultiplier=7".into();
        files[0].waiting = true;
        let report = host_report(host_pair(&files).unwrap()).unwrap();
        assert_eq!(report.normal.0[1], 7.0);
        assert_eq!(report.scenarios.len(), 1);
        assert!(report.scenarios[0].0.contains("queued"));
        assert_eq!(report.transition, None);
        let rates = profile_preview(report.normal, "BabyMatureSpeedMultiplier=x2", "BabyMatureSpeedMultiplier=x3").unwrap();
        assert_eq!(rates.0[1], 21.0);
        assert!(host_pair(&files[..1]).is_none());
        files[1].revision.clear();
        assert!(host_pair(&files).is_none());
    }

    #[test]
    fn connected_approval_is_a_revision_bound_draft_and_never_saves_itself() {
        use crate::remote_host::{lock, Command, Fetched};
        use crate::ui::tests::{draw_headless, TALL};
        use serde_json::json;
        let (mut app, commands) = crate::ui::client::live_host(&["iniRead", "iniEdit"], json!({}));
        let ctx = egui::Context::default();
        let session = app.client.as_ref().unwrap().session.view.clone();
        let reply = json!({"profileId":"one", "files":{
            "Game.ini":{"revision":"g1","content":"[/Script/ShooterGame.ShooterGameMode]\nBabyMatureSpeedMultiplier=3\n"},
            "GameUserSettings.ini":{"revision":"u1","content":""}
        }});
        lock(&session).reads.insert(
            "ini:one".into(),
            Fetched {
                at: std::time::Instant::now(),
                result: Ok(reply.clone()),
            },
        );
        let files = app.client_ini(0).unwrap().unwrap();
        let pair = host_pair(&files).unwrap();
        draw_headless(&ctx, TALL, vec![], &mut |ui| app.game_settings(ui, 0));
        let edits = [(catalog::all().iter().find(|s| s.key == KEYS[1]).unwrap(), "5")];
        app.locked = true;
        assert!(app.stage_host_breeding(0, "one", pair, &edits).is_err());
        app.locked = false;
        assert!(app.stage_host_breeding(1, "one", pair, &edits).is_err());
        lock(&session).operations = json!({"iniRead":1});
        assert!(app.stage_host_breeding(0, "one", pair, &edits).is_err());
        lock(&session).operations = json!({"iniRead":1,"iniEdit":1});
        let mut changed = reply.clone();
        changed["files"]["GameUserSettings.ini"]["revision"] = json!("u2");
        lock(&session).reads.get_mut("ini:one").unwrap().result = Ok(changed);
        assert!(app.stage_host_breeding(0, "one", pair, &edits).is_err());
        lock(&session).reads.get_mut("ini:one").unwrap().result = Ok(reply);
        app.stage_host_breeding(0, "one", pair, &edits).unwrap();
        draw_headless(&ctx, TALL, vec![], &mut |ui| app.game_settings(ui, 0));
        assert!(app.stage_host_breeding(0, "one", pair, &edits).is_err());
        let view = lock(&session);
        let draft = view.ini_draft("one", "Game.ini").unwrap();
        assert_eq!(draft.base_revision, "g1");
        assert!(draft.value.as_str().unwrap().contains("BabyMatureSpeedMultiplier=5"));
        assert!(!commands
            .try_iter()
            .any(|command| matches!(command, Command::Save(_) | Command::Call(_))));
    }

    // Regression fixtures for the published base data, pending observed ASA build results.
    #[test]
    fn base_schedules_and_classes() {
        let normal = from_ini("", "").unwrap();
        assert_eq!(normal, Rates([1.0; 4]));
        for (species, (birth, growth, opportunities)) in SPECIES.iter().zip([
            ("4h 59m 59s", "92h 35m 33s", 11),
            ("49h 59m 46s", "243h 59m 09s", 30),
            ("2h 56m 27s", "54h 27m 58s", 6),
            ("4h 10m 38s", "48h 43m 59s", 6),
            ("0h 50m 00s", "15h 25m 56s", 1),
            ("1h 59m 59s", "37h 02m 13s", 4),
            ("3h 50m 45s", "71h 13m 30s", 8),
            ("4h 10m 38s", "48h 43m 59s", 6),
        ]) {
            let f = normal.forecast(species);
            assert_eq!(duration(f.birth), birth);
            assert_eq!(duration(f.mature), growth);
            assert_eq!(f.available, opportunities);
            assert_eq!(f.first, Seconds(28800.0));
        }
        for key in KEYS {
            assert!(catalog::all().iter().any(|row| row.key == key && row.file == "Game.ini"));
        }
    }
}
