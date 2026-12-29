//! Rates that change while the server runs, on a timetable or for one-off events.
use super::dialogs::Dialog;
use super::theme::*;
use super::{put_back, App};
use crate::catalog;
use crate::config::{new_id, DynamicProfile, Server, SharedProfile};
use crate::dynamic;
use crate::engine::State;
use eframe::egui::{self, RichText, Ui};
use std::collections::HashSet;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

fn known_colours() -> &'static [&'static str] {
    static KNOWN: OnceLock<Vec<&'static str>> = OnceLock::new();
    KNOWN.get_or_init(|| include_str!("../../assets/colours.txt").lines().collect())
}

#[derive(Clone)]
struct ColourCache {
    source: String,
    chosen: Arc<HashSet<String>>,
    custom: Arc<Vec<String>>,
}

#[derive(Clone)]
struct ProblemsCache {
    source: String,
    problems: Arc<Vec<String>>,
}

#[derive(Clone)]
struct WindowCache {
    minute: i64,
    key: u64,
    text: Option<Arc<String>>,
}

const PREVIEW_REFRESH: Duration = Duration::from_secs(1);
const STATUS_REFRESH: Duration = Duration::from_secs(30);
const PROFILE_KINDS: [&str; 3] = ["The same hours each day", "One period across days", "One time"];
const RATE_MODES: [&str; 3] = ["Not set", "Fixed value", "Multiplier"];

/// Rates start as a multiple of the server's value. The rest only take a fixed value.
const LIVE_SETTINGS: [(&str, &str); 12] = [
    ("XPMultiplier", "x1"),
    ("HarvestAmountMultiplier", "x1"),
    ("TamingSpeedMultiplier", "x1"),
    ("BabyMatureSpeedMultiplier", "x1"),
    ("EggHatchSpeedMultiplier", "x1"),
    ("MatingIntervalMultiplier", "x1"),
    ("BabyCuddleIntervalMultiplier", "x1"),
    ("BabyImprintAmountMultiplier", "x1"),
    ("HexagonRewardMultiplier", "x1"),
    ("TributeItemExpirationSeconds", "86400"),
    ("TributeDinoExpirationSeconds", "86400"),
    ("DynamicColorsetChanceOverride", "0.25"),
];

type ProfileStatus = (Vec<String>, Option<chrono::DateTime<chrono::Local>>, Vec<(String, String)>);

/// What a pass over a server's ini files and profiles came to. A part not asked for this time is left out.
#[derive(Default)]
struct LiveDone {
    usual: Option<Vec<(&'static str, Option<f64>)>>,
    preview: Option<(Option<String>, Option<String>)>,
    status: Option<ProfileStatus>,
}

#[derive(Clone)]
struct UsesCache {
    edits: u64,
    uses: Arc<Vec<Vec<String>>>,
}

#[derive(Clone)]
struct ProfileProblemsCache {
    key: u64,
    problems: Arc<Vec<String>>,
}

/// The page's background work for one server. Reading the ini files and looking a week ahead can be slow on
/// a busy drive, so they run on a reused background thread; the page only picks up what has been finished.
#[derive(Default)]
struct LiveWork {
    busy: bool,
    /// The newest request made while a pass was running. A newer one replaces it, so typing doesn't queue up passes.
    waiting: Option<(Server, bool, bool)>,
    done: LiveDone,
    worker: crate::background::Background,
}

type SharedLiveWork = std::sync::Arc<std::sync::Mutex<LiveWork>>;

fn live_work(ui: &Ui, endpoint: &str) -> SharedLiveWork {
    let id = ui.make_persistent_id(("live-work", endpoint));
    ui.data_mut(|d| d.get_temp_mut_or_insert_with(id, SharedLiveWork::default).clone())
}

struct ClearBusyOnPanic(SharedLiveWork);

impl Drop for ClearBusyOnPanic {
    fn drop(&mut self) {
        if std::thread::panicking() {
            crate::engine::lock(&self.0).busy = false;
        }
    }
}

/// Asks for a pass over `server`, with the week ahead too when `with_status`. If one is running, this one follows it.
fn ask_live_work(ui: &Ui, work: &SharedLiveWork, server: Server, with_status: bool, on_client: bool) {
    let mut state = crate::engine::lock(work);
    let with_status = with_status || state.waiting.as_ref().is_some_and(|(_, status, _)| *status);
    state.waiting = Some((server, with_status, on_client));
    if state.busy {
        return;
    }
    state.busy = true;
    let (work_ref, ctx) = (work.clone(), ui.ctx().clone());
    state.worker.run(move |done| {
        let _panic_guard = ClearBusyOnPanic(work_ref.clone());
        loop {
            let Some((server, with_status, on_client)) = ({
                let mut state = crate::engine::lock(&work_ref);
                let next = state.waiting.take();
                state.busy = next.is_some();
                next
            }) else {
                drop(done);
                return;
            };
            let now = chrono::Local::now();
            let (usual, preview) = if on_client {
                (Vec::new(), (None, None))
            } else {
                let baseline = dynamic::baseline(&server);
                let usual = baseline.usual_rates();
                let preview = (baseline.render(&server, now), baseline.problem);
                (usual, preview)
            };
            let status = with_status.then(|| {
                (
                    dynamic::active_names(&server, now),
                    dynamic::next_change(&server, now),
                    dynamic::overlaps(&server, now),
                )
            });
            let mut state = crate::engine::lock(&work_ref);
            state.done.usual = Some(usual);
            state.done.preview = Some(preview);
            state.done.status = status.or(state.done.status.take());
            drop(state);
            ctx.request_repaint();
        }
    });
}

fn sync_server_shared(server: &mut Server, shared_profiles: &[SharedProfile]) {
    for profile in server.dynamic_profiles.iter_mut().filter(|p| !p.shared.is_empty()) {
        match shared_profiles.iter().find(|shared| shared.id == profile.shared) {
            Some(shared) => {
                profile.ini.clone_from(&shared.ini);
                profile.tuning.clone_from(&shared.tuning);
            }
            None => profile.shared.clear(),
        }
    }
}

fn shared_profiles_section(
    ui: &mut Ui,
    s: &mut Server,
    shared_profiles: &mut Vec<SharedProfile>,
    uses: &[Vec<String>],
    usual: &[(&'static str, Option<f64>)],
    name_edits: &mut Vec<super::name_edits::NameEdit>,
    on_client: bool,
) -> (bool, bool, Option<String>) {
    let mut changed = false;
    let (mut use_here, mut remove_shared) = (None, None);
    section(
        ui,
        "Shared profiles",
        "Rates kept in one place for all your servers. A timed profile follows one when you pick it under Rates.",
        |ui| {
            if ui.button("Add a shared profile").clicked() {
                let name = unique_name("Shared rates", |name| shared_profiles.iter().any(|p| p.name == name));
                shared_profiles.push(SharedProfile {
                    id: new_id(),
                    name,
                    ini: "XPMultiplier=x2".into(),
                    tuning: String::new(),
                });
                changed = true;
            }
            // Rows split by a line, as a card for each inside this card would be a card in a card.
            for (i, shared) in shared_profiles.iter_mut().enumerate() {
                ui.separator();
                let row_id = ui.make_persistent_id(("shared-profile", &shared.id));
                ui.scope_builder(egui::UiBuilder::new().scope_id(row_id), |ui| {
                    ui.vertical(|ui| {
                        ui.horizontal(|ui| {
                            let target = super::name_edits::NameTarget::Shared(shared.id.clone());
                            super::name_edits::editor(ui, name_edits, target, &shared.name, 240.0);
                            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                let why = on_client.then_some("Open Live settings on the host computer to remove a shared profile.");
                                if super::client::explained(danger_if(ui, !on_client, "Remove"), why).clicked() {
                                    remove_shared = Some(shared.id.clone());
                                }
                                let add = ui.add_enabled(s.dynamic_enabled, egui::Button::new("Use on this server"));
                                if add.on_disabled_hover_text("Turn on live settings first").clicked() {
                                    use_here = Some(i);
                                }
                            });
                        });
                        let used = uses.get(i).filter(|used| !used.is_empty());
                        ui.label(
                            RichText::new(used.map_or_else(
                                || "No server uses this yet.".to_string(),
                                |used| format!("Used by {}", used.join(", ")),
                            ))
                            .color(MUTED),
                        );
                        changed |= rates_editor(ui, &format!("shared-{}", shared.id), &mut shared.ini, &mut shared.tuning, usual);
                    });
                });
            }
        },
    );
    if let Some(shared) = use_here.and_then(|i: usize| shared_profiles.get(i)) {
        let target = super::name_edits::NameTarget::Shared(shared.id.clone());
        let draft = super::name_edits::proposed_name(name_edits, &target, &shared.name);
        let name = unique_name(draft, |name| s.dynamic_profiles.iter().any(|p| p.name == name));
        // Paused, so nothing changes in game until its times are set.
        s.dynamic_profiles.push(DynamicProfile {
            id: new_id(),
            name,
            ini: shared.ini.clone(),
            tuning: shared.tuning.clone(),
            shared: shared.id.clone(),
            paused: true,
            ..DynamicProfile::default()
        });
    }
    // Linking an existing profile edits only this server. It must not draft app-wide settings.
    (changed, use_here.is_some(), remove_shared)
}

fn override_controls(ui: &mut Ui, s: &mut Server, time: &mut (u32, u32)) -> bool {
    let now = chrono::Local::now();
    if let Some(profile) = dynamic::override_profile(s, now) {
        let ends = s
            .dynamic_override_until
            .and_then(|t| chrono::DateTime::from_timestamp(t, 0))
            .map(|t| t.with_timezone(&chrono::Local));
        let text = ends.map_or(String::new(), |t| t.format("%a %H:%M").to_string());
        ui.label(format!("{} is on until {text}", profile.name));
        if ui.button("End override now").clicked() {
            s.dynamic_override_until = None;
            return true;
        }
        return false;
    }
    let mut changed = false;
    let profiles = profile_choices(s);
    if profiles.is_empty() {
        ui.colored_label(MUTED, "Add a timed profile above to use it as an override.");
        return false;
    }
    ui.horizontal_wrapped(|ui| {
        let text = profiles
            .iter()
            .find(|(id, _)| *id == s.dynamic_override_id)
            .map_or("Choose a profile", |(_, name)| name.as_str());
        egui::ComboBox::from_id_salt("override-profile")
            .selected_text(text)
            .width(200.0)
            .show_ui(ui, |ui| {
                for (id, name) in &profiles {
                    changed |= ui.selectable_value(&mut s.dynamic_override_id, id.clone(), name.as_str()).changed();
                }
            });
        let (hours, minutes) = (
            if time.0 == 1 { " hour" } else { " hours" },
            if time.1 == 1 { " minute" } else { " minutes" },
        );
        number(ui, amount(&mut time.0).range(0..=999).suffix(hours));
        number(ui, amount(&mut time.1).range(0..=59).suffix(minutes));
        let ready = s.dynamic_profiles.iter().any(|p| p.id == s.dynamic_override_id) && *time != (0, 0);
        if ui
            .add_enabled(ready, egui::Button::new("Apply override"))
            .on_disabled_hover_text("Choose a profile and a time first")
            .clicked()
        {
            s.dynamic_override_until = Some(now.timestamp() + i64::from(time.0) * 3600 + i64::from(time.1) * 60);
            changed = true;
        }
    });
    changed
}

pub(super) fn profile_choices(s: &Server) -> Vec<(String, String)> {
    s.dynamic_profiles
        .iter()
        .enumerate()
        .map(|(i, profile)| {
            let name = profile.name.trim();
            let label = if name.is_empty() {
                format!("Unnamed profile (#{})", i + 1)
            } else if s
                .dynamic_profiles
                .iter()
                .filter(|p| p.name.trim().eq_ignore_ascii_case(name))
                .count()
                > 1
            {
                format!("{name} (#{})", i + 1)
            } else {
                name.to_string()
            };
            (profile.id.clone(), label)
        })
        .collect()
}

/// One row per rate: whether the text sets it, to what, and what that comes to on this server.
fn rate_table(ui: &mut Ui, id: &str, text: &mut String, usual: &[(&'static str, Option<f64>)]) -> bool {
    let mut changed = false;
    egui::CollapsingHeader::new("Rate table").id_salt(id).show(ui, |ui| {
        egui::Grid::new(id)
            .num_columns(5)
            .striped(true)
            .spacing([14.0, 6.0])
            .show(ui, |ui| {
                for heading in ["Setting", "How", "Value", "Usual", "Result"] {
                    ui.label(RichText::new(heading).small().strong().color(MUTED));
                }
                ui.end_row();
                for (key, default) in dynamic::rates() {
                    let base = usual.iter().find(|(name, _)| *name == key).and_then(|(_, value)| *value);
                    let current = dynamic::setting_value(text, key);
                    let multiplied = !dynamic::fixed_only(key) && current.as_deref().is_some_and(|value| value.starts_with('x'));
                    let mut how = if current.is_none() {
                        0
                    } else if multiplied {
                        2
                    } else {
                        1
                    };
                    let before = how;
                    ui.label(catalog::label(key));
                    egui::ComboBox::from_id_salt((id, key))
                        .width(120.0)
                        .selected_text(RATE_MODES[how])
                        .show_ui(ui, |ui| {
                            ui.selectable_value(&mut how, 0, RATE_MODES[0]);
                            ui.selectable_value(&mut how, 1, RATE_MODES[1]);
                            if !dynamic::fixed_only(key) {
                                ui.selectable_value(&mut how, 2, RATE_MODES[2]);
                            }
                        });
                    if how != before {
                        let usual_text = base.unwrap_or(default).to_string();
                        let value = [None, Some(usual_text.as_str()), Some("x1")][how];
                        *text = dynamic::set_setting(text, key, value);
                        changed = true;
                    }
                    let mut number = dynamic::setting_value(text, key)
                        .map(|value| {
                            if how == 2 {
                                value.strip_prefix('x').unwrap_or(&value).to_string()
                            } else {
                                value
                            }
                        })
                        .unwrap_or_default();
                    let edited = ui
                        .add_enabled(
                            how != 0,
                            egui::TextEdit::singleline(&mut number)
                                .id_salt((id, key, "value"))
                                .desired_width(80.0),
                        )
                        .changed();
                    if edited {
                        let value = if how == 2 {
                            format!("x{}", number.trim_start_matches(['x', 'X']))
                        } else {
                            number
                        };
                        *text = dynamic::set_setting(text, key, Some(&value));
                        changed = true;
                    }
                    ui.label(base.map_or_else(|| format!("{default} (default)"), |value| value.to_string()));
                    let result = dynamic::setting_value(text, key)
                        .map_or_else(String::new, |value| dynamic::effective(key, &value, base.unwrap_or(default)));
                    ui.label(result);
                    ui.end_row();
                }
            });
    });
    changed
}

fn date_box(ui: &mut Ui, date: &mut String, hint: &str) -> bool {
    ui.add(egui::TextEdit::singleline(date).hint_text(hint).desired_width(115.0))
        .changed()
}

/// When a profile runs, which depends on its kind.
fn profile_timing(ui: &mut Ui, profile: &mut DynamicProfile) -> bool {
    let mut changed = false;
    ui.horizontal(|ui| {
        let current = PROFILE_KINDS.get(profile.kind as usize).copied().unwrap_or(PROFILE_KINDS[0]);
        egui::ComboBox::from_id_salt(("profile-kind", &profile.id))
            .width(210.0)
            .selected_text(current)
            .show_ui(ui, |ui| {
                for (kind, name) in PROFILE_KINDS.iter().enumerate() {
                    changed |= ui.selectable_value(&mut profile.kind, kind as u8, *name).changed();
                }
            });
        changed |= tick(ui, &mut profile.paused, "Paused").changed();
    });
    match profile.kind {
        dynamic::KIND_ONE_OFF => {
            ui.horizontal_wrapped(|ui| {
                ui.label("Starts");
                changed |= date_box(ui, &mut profile.start_date, "2026-12-20");
                changed |= time_picker(ui, &mut profile.from);
                ui.label("Ends");
                changed |= date_box(ui, &mut profile.end_date, "2026-12-27");
                changed |= time_picker(ui, &mut profile.to);
            });
            changed |= tick(ui, &mut profile.delete_when_done, "Delete this profile once it has finished").changed();
        }
        dynamic::KIND_JOINED => {
            ui.horizontal(|ui| {
                changed |= ui.selectable_value(&mut profile.monthly, false, "Days of the week").changed();
                changed |= ui.selectable_value(&mut profile.monthly, true, "Days of the month").changed();
            });
            if profile.monthly {
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing.x = 4.0;
                    ui.spacing_mut().button_padding.x = 8.0;
                    for day in 1..=31 {
                        let on = profile.month_days.contains(&day);
                        if chip(ui, on, &day.to_string()) {
                            profile.month_days.retain(|chosen| *chosen != day);
                            if !on {
                                profile.month_days.push(day);
                            }
                            changed = true;
                        }
                    }
                });
            } else {
                changed |= day_picker(ui, &mut profile.days);
            }
            ui.horizontal_wrapped(|ui| {
                ui.label("Starts on the first day at");
                changed |= time_picker(ui, &mut profile.from);
                ui.label("and ends on the last day at");
                changed |= time_picker(ui, &mut profile.to);
            });
            ui.label(
                RichText::new("Days next to each other join into one period. An end at or before the start means the next day.")
                    .color(MUTED),
            );
        }
        _ => {
            changed |= day_picker(ui, &mut profile.days);
            ui.horizontal_wrapped(|ui| {
                ui.label("From");
                changed |= time_picker(ui, &mut profile.from);
                ui.label("to");
                changed |= time_picker(ui, &mut profile.to);
            });
            // Rows of their own, so each choice keeps its label in a narrow window.
            ui.horizontal_wrapped(|ui| {
                ui.label("Day of the month");
                let day =
                    amount(&mut profile.month_day)
                        .range(0..=31)
                        .custom_formatter(|day, _| if day == 0.0 { "Any".into() } else { day.to_string() });
                changed |= number(ui, day).on_hover_text("0 means any day").changed();
            });
            ui.horizontal_wrapped(|ui| {
                ui.label("Only between dates");
                changed |= date_box(ui, &mut profile.start_date, "2026-12-20");
                ui.label("and");
                changed |= date_box(ui, &mut profile.end_date, "2026-12-27");
            });
        }
    }
    let now = chrono::Local::now();
    let minute = now.timestamp() / 60;
    let key = {
        use std::hash::{Hash, Hasher};
        let mut h = std::collections::hash_map::DefaultHasher::new();
        (
            profile.kind,
            profile.paused,
            profile.days,
            profile.monthly,
            profile.month_day,
            &profile.month_days,
            &profile.from,
            &profile.to,
            &profile.start_date,
            &profile.end_date,
        )
            .hash(&mut h);
        h.finish()
    };
    let cache_id = ui.make_persistent_id(("profile-next-window", &profile.id));
    let text = ui
        .data(|d| d.get_temp::<WindowCache>(cache_id))
        .filter(|c| c.minute == minute && c.key == key)
        .map(|c| c.text)
        .unwrap_or_else(|| {
            let text = dynamic::next_window(profile, now).map(|(start, end)| {
                Arc::new(format!(
                    "Next: {} to {}",
                    start.format("%a %-d %b %H:%M"),
                    end.format("%a %-d %b %H:%M")
                ))
            });
            ui.data_mut(|d| {
                d.insert_temp(
                    cache_id,
                    WindowCache {
                        minute,
                        key,
                        text: text.clone(),
                    },
                );
            });
            text
        });
    if let Some(text) = text {
        ui.label(RichText::new(text.as_str()).color(MUTED));
    }
    changed
}

fn show_problems(ui: &mut Ui, id: &str, text: &str) {
    let cache_id = ui.make_persistent_id((id, "live-problems"));
    let problems = ui
        .data(|d| d.get_temp::<ProblemsCache>(cache_id))
        .filter(|c| c.source == text)
        .map(|c| c.problems)
        .unwrap_or_else(|| {
            let problems = Arc::new(dynamic::problems(text));
            ui.data_mut(|d| {
                d.insert_temp(
                    cache_id,
                    ProblemsCache {
                        source: text.to_owned(),
                        problems: Arc::clone(&problems),
                    },
                );
            });
            problems
        });
    for problem in problems.iter() {
        banner(ui, WARN, problem, None);
    }
}

/// `base`, or `base copy` and so on when that's taken.
fn unique_name(base: &str, taken: impl Fn(&str) -> bool) -> String {
    if !taken(base) {
        return base.to_string();
    }
    (1..)
        .map(|n| {
            if n == 1 {
                format!("{base} copy")
            } else {
                format!("{base} copy {n}")
            }
        })
        .find(|name| !taken(name))
        .unwrap_or_else(|| base.to_string())
}

fn new_timed_profile(server: &Server) -> DynamicProfile {
    let mut profile = DynamicProfile {
        id: new_id(),
        ..DynamicProfile::default()
    };
    profile.name = unique_name(&profile.name, |name| {
        server.dynamic_profiles.iter().any(|p| p.name.trim().eq_ignore_ascii_case(name))
    });
    profile
}

/// `text` with `key=start` added, or nothing when `key` already has a line: a second one would win and
/// quietly reset the rate that is set.
fn add_live_setting(text: &str, key: &str, start: &str) -> Option<String> {
    dynamic::setting_value(text, key)
        .is_none()
        .then(|| format!("{}\n{key}={start}", text.trim_end()).trim_start().to_string())
}

/// What the Add a setting list offers: every rate, greyed when `text` already sets it. True when one was added.
fn add_setting_menu(ui: &mut Ui, text: &mut String) -> bool {
    let mut changed = false;
    for (key, start) in LIVE_SETTINGS {
        let added = add_live_setting(text, key, start);
        let button = ui
            .add_enabled(added.is_some(), egui::Button::selectable(false, catalog::label(key)))
            .on_disabled_hover_text("Already set below. Change its value there");
        if let Some(more) = added.filter(|_| button.clicked()) {
            *text = more;
            changed = true;
        }
    }
    changed
}

/// Clickable colours with a filter. A colour missing from the list stays shown, so it can be removed.
fn colour_picker(ui: &mut Ui, id: &str, text: &mut String) -> bool {
    let mut changed = false;
    let key = ui.make_persistent_id((id, "colour-filter"));
    let mut filter: String = ui.data_mut(|data| data.get_temp(key)).unwrap_or_default();
    if ui
        .add(
            egui::TextEdit::singleline(&mut filter)
                .id_salt(key)
                .hint_text("Filter colours")
                .desired_width(220.0),
        )
        .changed()
    {
        ui.data_mut(|data| data.insert_temp(key, filter.clone()));
    }
    let wanted = filter.trim().to_lowercase();
    let known = known_colours();
    let parsed_id = ui.make_persistent_id((id, "colour-parsed"));
    let cached = ui
        .data(|d| d.get_temp::<ColourCache>(parsed_id))
        .filter(|c| c.source == *text)
        .unwrap_or_else(|| {
            let parsed = dynamic::colours(text);
            let chosen: HashSet<String> = parsed.iter().map(|c| (*c).to_string()).collect();
            let custom: Vec<String> = parsed.iter().filter(|c| !known.contains(c)).map(|c| (*c).to_string()).collect();
            let entry = ColourCache {
                source: text.clone(),
                chosen: Arc::new(chosen),
                custom: Arc::new(custom),
            };
            ui.data_mut(|d| d.insert_temp(parsed_id, entry.clone()));
            entry
        });
    let chosen = cached.chosen;
    let custom = cached.custom;
    let width_px = ui.available_width().round() as u32;
    let chips_key = ui.make_persistent_id((id, "colour-chips-height", &wanted, custom.len(), width_px));
    let known_height: Option<f32> = ui.data(|d| d.get_temp(chips_key));
    let top = ui.cursor().top();
    let clip = ui.clip_rect();
    if let Some(height) = known_height.filter(|h| top + *h < clip.top() || top > clip.bottom()) {
        let spacing = ui.spacing().item_spacing.y;
        ui.allocate_space(egui::Vec2::new(ui.available_width(), (height - spacing).max(0.0)));
    } else {
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing = egui::Vec2::splat(4.0);
            ui.spacing_mut().button_padding.x = 8.0;
            for colour in known
                .iter()
                .copied()
                .chain(custom.iter().map(String::as_str))
                .filter(|c| wanted.is_empty() || super::log_viewer::contains_ignore_case(c, &wanted))
            {
                if chip(ui, chosen.contains(colour), colour) {
                    *text = dynamic::toggle_colour(text, colour);
                    changed = true;
                }
            }
        });
        let measured = ui.cursor().top() - top;
        ui.data_mut(|d| d.insert_temp(chips_key, measured));
    }
    changed
}

/// The rates, colours and live tuning of a timed or shared profile.
fn rates_editor(ui: &mut Ui, id: &str, ini: &mut String, tuning: &mut String, usual: &[(&'static str, Option<f64>)]) -> bool {
    let mut changed = ui
        .add(
            egui::TextEdit::multiline(ini)
                .id_salt((id, "ini"))
                .code_editor()
                .desired_rows(3)
                .desired_width(f32::INFINITY),
        )
        .changed();
    changed |= rate_table(ui, &format!("{id}-rates"), ini, usual);
    show_problems(ui, id, ini);
    egui::CollapsingHeader::new("Dino colours").id_salt((id, "colours")).show(ui, |ui| {
        changed |= colour_picker(ui, id, ini);
    });
    egui::CollapsingHeader::new("Live tuning").id_salt((id, "tuning")).show(ui, |ui| {
        ui.label(
            RichText::new(
                "Sent only while this profile is in force, in place of the server's own. Adding the first one needs a server restart.",
            )
            .color(MUTED),
        );
        changed |= ui
            .add(
                egui::TextEdit::multiline(tuning)
                    .id_salt((id, "tuning-text"))
                    .code_editor()
                    .desired_rows(3)
                    .desired_width(f32::INFINITY),
            )
            .changed();
    });
    changed
}

/// Linking replaces a profile's rates, so they're kept to come back to when it's unlinked.
fn link_rates(profile: &mut DynamicProfile, shared: String) {
    if profile.shared.is_empty() && !shared.is_empty() {
        profile.own_rates = Some((profile.ini.clone(), profile.tuning.clone()));
    } else if shared.is_empty() {
        if let Some((ini, tuning)) = profile.own_rates.take() {
            profile.ini = ini;
            profile.tuning = tuning;
        }
    }
    profile.shared = shared;
}

/// Which rates a timed profile uses: its own or a shared profile's.
fn shared_picker(ui: &mut Ui, profile: &mut DynamicProfile, shared: &[SharedProfile]) -> bool {
    let mut picked = profile.shared.clone();
    ui.horizontal(|ui| {
        ui.label("Rates");
        let current = shared
            .iter()
            .find(|p| p.id == profile.shared)
            .map_or("Its own", |p| p.name.as_str());
        egui::ComboBox::from_id_salt(("profile-shared", &profile.id))
            .width(240.0)
            .selected_text(current)
            .show_ui(ui, |ui| {
                ui.selectable_value(&mut picked, String::new(), "Its own");
                for option in shared {
                    ui.selectable_value(&mut picked, option.id.clone(), option.name.as_str());
                }
            });
    });
    let changed = picked != profile.shared;
    if changed {
        link_rates(profile, picked);
    }
    changed
}

impl App {
    fn copy_live_settings(&mut self, index: usize) {
        self.finish_name_edits(None, false);
        self.copy_to_all(index, "Live settings", |source, target| {
            target.dynamic_enabled = source.dynamic_enabled;
            target.dynamic_base.clone_from(&source.dynamic_base);
            target.dynamic_tuning.clone_from(&source.dynamic_tuning);
            // Keep target links only for an unambiguous corresponding profile, never by a name
            // that could now point to a different duplicate. New copies get their own IDs.
            let profiles: Vec<_> = source
                .dynamic_profiles
                .iter()
                .map(|profile| {
                    let mut matches = target.dynamic_profiles.iter().filter(|old| old.name == profile.name);
                    let own = matches.next().filter(|_| matches.next().is_none());
                    let id = if source.dynamic_profiles.iter().filter(|other| other.name == profile.name).count() == 1 {
                        own.map(|p| p.id.clone()).unwrap_or_else(new_id)
                    } else {
                        new_id()
                    };
                    DynamicProfile { id, ..profile.clone() }
                })
                .collect();
            let removed: Vec<_> = target
                .dynamic_profiles
                .iter()
                .filter(|old| !profiles.iter().any(|p| p.id == old.id))
                .map(|old| old.id.clone())
                .collect();
            target.dynamic_profiles = profiles;
            for id in removed {
                target.forget_profile(&id);
            }
        });
    }

    /// Takes what the background pass has worked out, for the server on show.
    fn apply_live_work(&mut self, index: usize, done: LiveDone) {
        let now = Instant::now();
        if let Some(usual) = done.usual {
            self.live_usual = Some((index, now, usual));
        }
        if let Some(preview) = done.preview {
            self.live_preview = Some((index, now, preview.0, preview.1));
        }
        if let Some((names, next, overlaps)) = done.status {
            self.live_status = Some((index, now, names, next));
            self.live_overlaps = overlaps;
        }
    }

    pub(super) fn live_settings(&mut self, ui: &mut Ui, index: usize) {
        let mut changed = false;
        // A profile can arrive before the host's shared rates. Keep the link intact while
        // loading, and show the separate save/discard controls for shared edits here.
        let shared_ready = self.client_app_settings_card(ui)
            && self.client.as_ref().is_none_or(|link| {
                let view = crate::remote_host::lock(&link.session.view);
                view.has_operation("appSettingsEdit")
                    && view
                        .settings
                        .get(crate::remote_host::APP_SETTINGS)
                        .is_some_and(|settings| settings["settings"]["app"]["shared_profiles"].is_array())
            });
        let state = self.engine.state_of(index);
        let running = state == Some(State::Running);
        let extant = matches!(state, Some(State::Starting | State::Running | State::Stopping));
        let on_client = self.on_client();
        // The mirror knows the run state but not the command line or delivery counters.
        let (off_needs_restart, on_needs_restart) = self.engine.live().get(index).map_or((false, false), |live| {
            (
                !on_client && live.live_settings_restart_required(),
                !on_client && running && !live.can_publish_live_settings(),
            )
        });
        let edits = crate::hang::config_edits();
        let Some((base, mut server)) = self.edit_copy(index) else { return };
        let (mut shared_profiles, port) = {
            let config = self.engine.config();
            (config.shared_profiles.clone(), config.dynamic_port)
        };
        let mut shared_dirty = false;
        let uses_cache_id = ui.make_persistent_id("shared-profile-uses");
        let uses = ui
            .data(|d| d.get_temp::<UsesCache>(uses_cache_id))
            .filter(|c| c.edits == edits)
            .map(|c| Arc::clone(&c.uses))
            .unwrap_or_else(|| {
                let config = self.engine.config();
                let computed = Arc::new(config.shared_profiles.iter().map(|p| config.shared_uses(&p.id)).collect::<Vec<_>>());
                ui.data_mut(|d| {
                    d.insert_temp(
                        uses_cache_id,
                        UsesCache {
                            edits,
                            uses: Arc::clone(&computed),
                        },
                    );
                });
                computed
            });
        let endpoint = server.endpoint.clone();
        let work = live_work(ui, &endpoint);
        let done = std::mem::take(&mut crate::engine::lock(&work).done);
        self.apply_live_work(index, done);
        let usual = self
            .live_usual
            .as_ref()
            .filter(|(i, ..)| *i == index)
            .map(|(_, _, rates)| rates.clone())
            .unwrap_or_default();
        let mut copy_all = false;
        let mut refresh_on_host = false;
        egui::ScrollArea::vertical().auto_shrink(false).show(ui, |ui| {
            let s = &mut server;
            let mut see_rates = false;
            let mut see_shared = false;
            let mut see_timed = false;
            let mut see_override = false;
            card(ui, |ui| {
                ui.horizontal_wrapped(|ui| {
                    changed |= tick(ui, &mut s.dynamic_enabled, "Use live settings").changed();
                    if s.dynamic_enabled {
                        see_rates = primary(ui, "View live rates").on_hover_text("Jump to the preview, delivery status and next change").clicked();
                        see_timed = ui.link("Timed profiles").clicked();
                        if !s.dynamic_profiles.is_empty() {
                            see_override = ui.link("Override").clicked();
                        }
                    }
                    if shared_ready {
                        see_shared = ui.link("Shared profiles").on_hover_text("Manage rates shared across servers, even while live settings are off").clicked();
                    }
                });
                let help = match (s.dynamic_enabled, extant) {
                    (false, false) if shared_ready => "Enable before starting the server to adjust rates while it runs. Shared profiles are always available.",
                    (false, false) => "Enable before starting the server to adjust rates while it runs.",
                    (false, true) => "Turn this on and restart the server once. You can then adjust rates while it runs.",
                    (true, false) => "Set the usual rates below. They take effect when the server starts.",
                    (true, true) => "Use Always on for everyday rates and timed profiles for temporary changes.",
                };
                ui.colored_label(MUTED, help);
                if !s.dynamic_profiles.is_empty() {
                    ui.horizontal_wrapped(|ui| {
                        pill(ui, &plural(s.dynamic_profiles.len(), "timed profile"), MUTED);
                        if s.dynamic_paused {
                            pill(ui, "Timed profiles paused", WARN);
                        }
                    });
                }
                if !s.dynamic_enabled && off_needs_restart {
                    banner(ui, WARN, "Restart required: the local rate and tuning URLs are disabled, but this run may still be using values it already read.", None);
                } else if s.dynamic_enabled && on_needs_restart {
                    banner(ui, WARN, "Restart required: this run was started without live settings.", None);
                }
            });
            ui.add_enabled_ui(s.dynamic_enabled, |ui| {
                section(ui, "Always on", "Choose a setting or type one per line. For example, XPMultiplier=x2 doubles XP. Higher breeding rates shorten intervals.", |ui| {
                    egui::ComboBox::from_id_salt("add-setting").selected_text("Add a setting").width(280.0).show_ui(ui, |ui| changed |= add_setting_menu(ui, &mut s.dynamic_base));
                    let edit = egui::TextEdit::multiline(&mut s.dynamic_base).code_editor().hint_text("XPMultiplier=x2").desired_rows(3).desired_width(f32::INFINITY);
                    changed |= ui.add(edit).changed();
                    show_problems(ui, "always-on", &s.dynamic_base);
                    changed |= rate_table(ui, "always-on-rates", &mut s.dynamic_base, &usual);
                });
                if see_timed {
                    ui.scroll_to_cursor(Some(egui::Align::Min));
                }
                section(ui, "Timed profiles", "Only one profile applies at a time. Overrides take priority over events, then the most recently started timed profile.", |ui| {
                    ui.horizontal_wrapped(|ui| {
                        if ui.button("Add a timed profile").clicked() {
                            let profile = new_timed_profile(s);
                            s.dynamic_profiles.push(profile);
                            changed = true;
                        }
                        changed |= tick(ui, &mut s.dynamic_paused, "Pause timed profiles").changed();
                    });
                });
                let (mut remove, mut duplicate) = (None, None);
                for (i, profile) in s.dynamic_profiles.iter_mut().enumerate() {
                    let row_id = ui.make_persistent_id(("timed-profile", &profile.id));
                    ui.scope_builder(egui::UiBuilder::new().scope_id(row_id), |ui| {
                        card(ui, |ui| {
                            ui.horizontal(|ui| {
                                let target = super::name_edits::NameTarget::Profile { server: endpoint.clone(), id: profile.id.clone() };
                                super::name_edits::editor(ui, &mut self.name_edits, target, &profile.name, 240.0);
                                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                    if on_client {
                                        super::client::explained(ui.add_enabled(false, egui::Button::new("Remove")), Some("Open Live settings on the host computer to remove a timed profile."));
                                    } else if remove_button(ui, &profile.id) {
                                        remove = Some(profile.id.clone());
                                    }
                                    if icon_button(ui, icon::COPY, "Copy", Look::Plain).clicked() {
                                        duplicate = Some(i);
                                    }
                                });
                            });
                            changed |= profile_timing(ui, profile);
                            if shared_ready {
                                changed |= shared_picker(ui, profile, &shared_profiles);
                            }
                            if let Some(shared) = shared_profiles.iter().find(|p| p.id == profile.shared) {
                                ui.horizontal_wrapped(|ui| {
                                    ui.colored_label(MUTED, format!("These rates come from {}.", shared.name));
                                    if shared_ready {
                                        see_shared |= ui.link("Edit shared profiles").clicked();
                                    }
                                });
                            } else if !shared_ready && !profile.shared.is_empty() {
                                ui.colored_label(MUTED, "This profile uses shared rates that aren't available from the host yet.");
                            } else {
                                changed |= rates_editor(ui, &format!("profile-{}", profile.id), &mut profile.ini, &mut profile.tuning, &usual);
                                if shared_ready && ui.button("Share these rates").on_hover_text("Moves them to Shared profiles, so other servers can use them").clicked() {
                                    let target = super::name_edits::NameTarget::Profile { server: endpoint.clone(), id: profile.id.clone() };
                                    let draft = super::name_edits::proposed_name(&self.name_edits, &target, &profile.name);
                                    let name = unique_name(draft, |name| shared_profiles.iter().any(|p| p.name == name));
                                    profile.shared = new_id();
                                    shared_profiles.push(SharedProfile { id: profile.shared.clone(), name, ini: profile.ini.clone(), tuning: profile.tuning.clone() });
                                    shared_dirty = true;
                                    changed = true;
                                }
                            }
                            let prob_key = {
                                use std::hash::{Hash, Hasher};
                                let mut h = std::collections::hash_map::DefaultHasher::new();
                                (
                                    profile.kind,
                                    profile.paused,
                                    profile.days,
                                    profile.monthly,
                                    profile.month_day,
                                    &profile.month_days,
                                    &profile.from,
                                    &profile.to,
                                    &profile.start_date,
                                    &profile.end_date,
                                )
                                    .hash(&mut h);
                                h.finish()
                            };
                            let prob_id = ui.make_persistent_id(("profile-problems", &profile.id));
                            let problems = ui
                                .data(|d| d.get_temp::<ProfileProblemsCache>(prob_id))
                                .filter(|c| c.key == prob_key)
                                .map(|c| c.problems)
                                .unwrap_or_else(|| {
                                    let computed = Arc::new(dynamic::profile_problems(profile));
                                    ui.data_mut(|d| {
                                        d.insert_temp(
                                            prob_id,
                                            ProfileProblemsCache {
                                                key: prob_key,
                                                problems: Arc::clone(&computed),
                                            },
                                        );
                                    });
                                    computed
                                });
                            for problem in problems.iter() {
                                banner(ui, WARN, problem, None);
                            }
                        });
                    });
                }
                let mut names: Vec<String> = s.dynamic_profiles.iter().map(|p| p.name.trim().to_ascii_lowercase()).collect();
                names.sort_unstable();
                if names.iter().any(String::is_empty) || names.windows(2).any(|w| w[0] == w[1]) {
                    banner(ui, WARN, "Use distinct names to tell the profiles apart. Existing overrides and event links follow the profile, not its name.", None);
                }
                if let Some(id) = remove {
                    self.dialog = Some(Dialog::RemoveProfile { server: endpoint.clone(), id });
                }
                if let Some(i) = duplicate {
                    let mut copy = s.dynamic_profiles[i].clone();
                    let target = super::name_edits::NameTarget::Profile { server: endpoint.clone(), id: copy.id.clone() };
                    let draft = super::name_edits::proposed_name(&self.name_edits, &target, &copy.name);
                    copy.name = unique_name(&format!("{draft} copy"), |name| s.dynamic_profiles.iter().any(|p| p.name.trim().eq_ignore_ascii_case(name)));
                    copy.id = new_id();
                    s.dynamic_profiles.push(copy);
                    changed = true;
                }
                if see_override {
                    ui.scroll_to_cursor(Some(egui::Align::Min));
                }
                section(ui, "Override", "Run one profile for a set time. It beats events and timed profiles until it ends.", |ui| {
                    changed |= override_controls(ui, s, &mut self.override_time);
                });
                section(ui, "Dino colours", "Click colours to add them to the always-on settings. The game uses them for a quarter of wild dinos unless you set a colour chance. Profiles can have their own.", |ui| {
                    changed |= colour_picker(ui, "always-on", &mut s.dynamic_base);
                });
                section(ui, "Live tuning", "Optional and advanced. Turning tuning on for the first time needs a restart. Live rates below doesn't show whether the game uses it.", |ui| {
                    changed |= ui.add(egui::TextEdit::multiline(&mut s.dynamic_tuning).code_editor().desired_rows(3).desired_width(f32::INFINITY)).changed();
                });
            });
            if see_shared {
                ui.scroll_to_cursor(Some(egui::Align::Min));
            }
            if shared_ready {
                let (shared_changed, linked_here, remove_shared) = shared_profiles_section(ui, s, &mut shared_profiles, &uses, &usual, &mut self.name_edits, on_client);
                shared_dirty |= shared_changed;
                changed |= shared_changed || linked_here;
                if changed {
                    sync_server_shared(s, &shared_profiles);
                }
                if let Some(id) = remove_shared {
                    self.dialog = Some(Dialog::RemoveShared { id });
                }
            }
            let (enabled, local_name) = (s.dynamic_enabled, s.local_name(index));
            let busy = crate::engine::lock(&work).busy;
            let usual_due = !self.live_usual.as_ref().is_some_and(|(i, at, _)| *i == index && at.elapsed() < PREVIEW_REFRESH);
            let preview_due = changed || !self.live_preview.as_ref().is_some_and(|(i, at, ..)| *i == index && at.elapsed() < PREVIEW_REFRESH);
            let status_due = enabled && (changed || !self.live_status.as_ref().is_some_and(|(i, at, _, _)| *i == index && at.elapsed() < STATUS_REFRESH));
            // A whole server is only copied when something needs working out again, not every frame, and
            // not while the last answer is still being worked out unless an edit makes it out of date.
            // Shared profile editors still need baseline rates while this server is off.
            let needs_preview = enabled || !shared_profiles.is_empty();
            if needs_preview && (changed || !busy) && (usual_due || preview_due || status_due) {
                let mut source = s.clone();
                if on_client {
                    source.folder.clear();
                }
                ask_live_work(ui, &work, source, status_due, on_client);
            }
            let preview = self.live_preview.as_ref().filter(|(i, ..)| *i == index);
            let status = self.live_status.as_ref().filter(|(i, ..)| *i == index);
            let next = status.and_then(|(_, _, _, next)| *next);
            if enabled && status.is_some() {
                for (first, second) in &self.live_overlaps {
                    banner(ui, WARN, &format!("{first} and {second} overlap. Only the one that started last applies."), None);
                }
            }
            let planned_names = status.map_or_else(Vec::new, |(_, _, names, _)| names.clone());
            let (fetches, waiting, received_names, rcon_status, baseline_problem) = self.engine.live().get(index)
                .map_or((0, true, Vec::new(), String::new(), None), |live| (
                    live.dynamic_fetches, !live.dynamic_delivery.confirmed(), live.dynamic_delivery.confirmed_profiles.clone(),
                    live.dynamic_status.clone(), live.dynamic_baseline_problem.clone(),
                ));
            if see_rates {
                ui.scroll_to_cursor(Some(egui::Align::Min));
            }
            section(ui, "Live rates", "", |ui| {
                let off = !enabled;
                if !off {
                    let local_problem = (!on_client).then(|| preview.and_then(|(_, _, _, problem)| problem.as_deref())).flatten();
                    if let Some(problem) = baseline_problem.as_deref().or(local_problem) {
                        banner(ui, WARN, problem, None);
                    }
                    ui.label(RichText::new("Rates preview").color(MUTED));
                }
                let text = if off {
                    if off_needs_restart { "Restart the server to clear previously loaded rates." } else { "Live settings are off." }
                } else {
                    preview.and_then(|(_, _, text, _)| text.as_deref()).unwrap_or(if on_client {
                        "The host works out the rates."
                    } else {
                        "No rates preview available yet."
                    })
                };
                ui.label(RichText::new(text).monospace().color(MUTED));
                if !off {
                    form(ui, "live-status", |ui| {
                        field(ui, "Read by the game", "Whether the game has read the newest rates. This doesn't show that it uses them.", |ui| {
                            let text = if on_client {
                                "Delivery history is only available on the host computer.".to_string()
                            } else if !extant {
                                if planned_names.is_empty() { "The server isn't running".to_string() }
                                else { format!("The server isn't running. Scheduled: {}", planned_names.join(", ")) }
                            } else if on_needs_restart {
                                "Waiting for a restart".to_string()
                            } else if waiting {
                                if received_names.is_empty() { "Not the newest rates yet".to_string() }
                                else { format!("Not the newest rates yet. Last read: {}", received_names.join(", ")) }
                            } else if received_names.is_empty() {
                                "The newest rates, with no timed profile".to_string()
                            } else {
                                format!("The newest rates, with {}", received_names.join(", "))
                            };
                            ui.label(text);
                        });
                        field(ui, if on_client { "Next change (local preview)" } else { "Next change" }, "", |ui| {
                            if status.is_none() {
                                ui.label("Checking the schedule…");
                            } else {
                                ui.label(next.map_or_else(|| "Nothing in the next 7 days".to_string(), |at| at.format("%a %-d %b %H:%M").to_string()));
                            }
                        });
                        if !on_client {
                            field(ui, "The game reads", "", |ui| {
                                let address = format!("http://127.0.0.1:{port}/dynamicconfig/{local_name}.ini");
                                // One long word, so it has to be told to wrap or it widens the page.
                                ui.add(egui::Label::new(address).wrap());
                            });
                            field(ui, "Times read", "", |ui| {
                                ui.label(format!("{fetches} since this app started"));
                            });
                        }
                    });
                    if !rcon_status.is_empty() {
                        ui.label(RichText::new(rcon_status).color(MUTED));
                    }
                }
                ui.horizontal_wrapped(|ui| {
                    let refusal = self.client_why("liveRefresh");
                    let why = refusal.as_deref().or_else(|| {
                        if !running || off || on_needs_restart {
                            Some("The server has to be running with live settings on")
                        } else if self.client.as_ref().is_some_and(|link| link.host_copy.get(&endpoint).is_none_or(|saved| !saved.dynamic_enabled)) {
                            Some("Save live settings to the host and restart the server first.")
                        } else {
                            None
                        }
                    });
                    let send = ui.add_enabled(why.is_none(), egui::Button::new("Ask the game to read them now"));
                    if super::client::explained(send, why).clicked() {
                        // A host's server is asked once the page is drawn, as the preview is held until then.
                        if on_client {
                            refresh_on_host = true;
                        } else if !self.engine.refresh_dynamic_as(index, &endpoint) {
                            self.engine.toast("The game wasn't asked. RCON is off, or it is being asked already");
                        }
                    }
                    let copy_why = if on_client {
                        Some("Open Live settings on the host computer to copy settings between servers.")
                    } else {
                        (!self.has_other_servers()).then_some(super::menus::NO_OTHERS)
                    };
                    copy_all = super::client::explained(icon_button_if(ui, copy_why.is_none(), icon::COPY, "Copy to all servers", Look::Plain), copy_why)
                        .on_hover_text("Replaces live settings, including the on/off switch, rates, tuning and timed profiles on other servers")
                        .clicked();
                });
            });
        });
        if shared_dirty {
            self.engine.config().shared_profiles = shared_profiles;
            self.note_client_app_edits();
            changed = true;
        }
        if changed {
            self.keep_edits(index, base, server, true, |before, after, stored| {
                put_back!(
                    before, after => stored;
                    dynamic_enabled, dynamic_base, dynamic_tuning, dynamic_paused,
                    dynamic_profiles, dynamic_override_id, dynamic_override_until
                );
            });
            if shared_dirty {
                self.engine.config().sync_shared();
            }
        } else {
            self.keep_edits(index, base, server, false, |_, _, _| {});
        }
        if copy_all {
            self.copy_live_settings(index);
        }
        if refresh_on_host {
            if let Some(server) = self.engine.server(index).filter(|server| server.endpoint == endpoint) {
                self.client_send(
                    Some(index),
                    super::client::pages::Built::live_refresh(&server.endpoint, &server.name),
                );
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_add_a_setting_list_greys_a_rate_that_is_set_and_adds_the_others() {
        let ctx = egui::Context::default();
        super::super::theme::apply(&ctx);
        let mut text = "XPMultiplier=x3".to_string();
        let screen = egui::vec2(500.0, 600.0);
        let (set, other) = (catalog::label("XPMultiplier"), catalog::label("TamingSpeedMultiplier"));
        let mut draw = |ui: &mut Ui| {
            add_setting_menu(ui, &mut text);
        };
        let frame = crate::ui::tests::draw_headless(&ctx, screen, Vec::new(), &mut draw);
        assert_eq!(
            frame.named(&set).map(|n| n.2),
            Some(true),
            "a rate that already has a line must be greyed"
        );
        assert_eq!(frame.named(&other).map(|n| n.2), Some(false));
        crate::ui::tests::click_named(&ctx, screen, &set, &mut draw);
        crate::ui::tests::click_named(&ctx, screen, &other, &mut draw);
        assert_eq!(
            text, "XPMultiplier=x3\nTamingSpeedMultiplier=x1",
            "clicking the set rate must change nothing"
        );
    }

    #[test]
    fn the_page_s_own_add_a_setting_combo_box_greys_a_rate_that_is_set() {
        let ctx = egui::Context::default();
        super::super::theme::apply(&ctx);
        let mut app = crate::ui::tests::test_app(&ctx);
        {
            let mut config = app.engine.config();
            config.servers[0].dynamic_enabled = true;
            config.servers[0].dynamic_base = "XPMultiplier=x3".into();
        }
        let screen = egui::vec2(1000.0, 1400.0);
        let mut draw = |ui: &mut Ui| app.live_settings(ui, 0);
        let first = crate::ui::tests::draw_headless(&ctx, screen, Vec::new(), &mut draw);
        // The combo box is named by its role, as its text is what it shows and not a name.
        let combo = first
            .nodes
            .iter()
            .filter(|n| n.0 == egui::accesskit::Role::ComboBox)
            .filter_map(|n| n.3)
            .min_by(|a, b| a.min.y.total_cmp(&b.min.y))
            .expect("the Add a setting combo box")
            .center();
        let frame = crate::ui::tests::click_pos(&ctx, screen, combo, &mut draw);
        let (set, other) = (catalog::label("XPMultiplier"), catalog::label("TamingSpeedMultiplier"));
        // The rates table can name the same rate, so the list's entries are the ones greyed or not.
        assert!(
            frame.nodes.iter().any(|n| n.1 == set && n.2),
            "the opened list offers a rate that is already set: {:?}",
            frame
                .nodes
                .iter()
                .map(|n| n.1.as_str())
                .filter(|n| !n.is_empty())
                .collect::<Vec<_>>()
        );
        assert!(
            frame.nodes.iter().any(|n| n.1 == other && !n.2),
            "the opened list lacks a rate that is not set"
        );
    }

    #[test]
    fn adding_a_rate_that_is_already_set_adds_nothing() {
        assert_eq!(
            add_live_setting("XPMultiplier=x3", "XPMultiplier", "x1"),
            None,
            "a later line would win and reset the rate"
        );
        assert_eq!(
            add_live_setting("xpmultiplier=x3\n", "XPMultiplier", "x1"),
            None,
            "a key is matched in any case"
        );
        assert_eq!(
            add_live_setting("XPMultiplier=x3\n", "TamingSpeedMultiplier", "x1").as_deref(),
            Some("XPMultiplier=x3\nTamingSpeedMultiplier=x1")
        );
        assert_eq!(add_live_setting("", "XPMultiplier", "x1").as_deref(), Some("XPMultiplier=x1"));
    }

    #[test]
    fn new_timed_profiles_get_distinct_defaults_and_ids() {
        let mut server = Server::default();
        let first = new_timed_profile(&server);
        assert_eq!(first.name, "Weekend event");
        server.dynamic_profiles.push(first);
        let second = new_timed_profile(&server);
        assert_eq!(second.name, "Weekend event copy");
        assert_ne!(server.dynamic_profiles[0].id, second.id);
        assert!(!second.id.is_empty());
    }

    #[test]
    fn unlinking_a_profile_brings_its_own_rates_back() {
        let mut profile = DynamicProfile {
            ini: "mine".into(),
            tuning: "own".into(),
            ..Default::default()
        };
        link_rates(&mut profile, "a".into());
        (profile.ini, profile.tuning) = ("shared".into(), "shared".into());
        link_rates(&mut profile, "b".into());
        assert_eq!(
            profile.own_rates,
            Some(("mine".to_string(), "own".to_string())),
            "moving between shared profiles keeps them"
        );
        link_rates(&mut profile, String::new());
        assert_eq!(
            (profile.ini.as_str(), profile.tuning.as_str(), profile.shared.as_str()),
            ("mine", "own", "")
        );
    }

    #[test]
    fn idle_live_settings_frame_does_not_bump_config_edits_and_fixed_only_stays_fixed() {
        let ctx = egui::Context::default();
        super::super::theme::apply(&ctx);
        let mut app = crate::ui::tests::test_app(&ctx);
        app.engine.config().servers[0].dynamic_enabled = true;
        let screen = egui::vec2(1000.0, 900.0);
        crate::hang::drawing::rows();
        for _ in 0..3 {
            crate::ui::tests::draw_headless(&ctx, screen, Vec::new(), &mut |ui| app.live_settings(ui, 0));
        }
        let (rows, held) = crate::hang::drawing::rows();
        assert!(
            rows > 0 && held == 0,
            "drawing Live settings must not hold the config lock during layout ({held} of {rows})"
        );
        assert!(
            app.engine.config_edit_due().is_none(),
            "drawing an unchanged Live settings page must not schedule a config save"
        );
        // A fixed-only key whose value starts with 'x' must stay in Fixed mode, not Multiplier.
        let mut text = "ActiveEvent=xmas".to_string();
        let frame = crate::ui::tests::draw_headless(&ctx, screen, Vec::new(), &mut |ui| {
            rate_table(ui, "fixed-only", &mut text, &[]);
        });
        assert_eq!(text, "ActiveEvent=xmas");
        assert!(
            !frame.text.contains("Multiplier"),
            "fixed-only keys must not switch into Multiplier mode: {}",
            frame.text
        );
    }

    #[test]
    fn remote_live_actions_follow_host_support_and_never_report_local_delivery_details() {
        use crate::remote_host::lock;
        use serde_json::json;

        let ctx = egui::Context::default();
        super::super::theme::apply(&ctx);
        let (mut app, _commands) = crate::ui::client::live_host(&["appSettings", "appSettingsEdit"], json!({}));
        let remote = Arc::clone(&app.client.as_ref().unwrap().session.view);
        {
            let mut view = lock(&remote);
            view.settings.get_mut("one").unwrap()["settings"]["live_settings"] = json!({
                "dynamic_enabled": true,
                "dynamic_profiles": [DynamicProfile { id: "timed".into(), name: "Timed".into(), ..Default::default() }]
            });
            view.finish_app_load(Ok(json!({
                "settings": {"app": {"shared_profiles": [{"id":"shared","name":"Shared","ini":"","tuning":""}]}},
                "revisions": {"app":"r1"}
            })));
            view.generation += 1;
        }
        app.sync_mirror();
        let mut draw = || crate::ui::tests::draw_headless(&ctx, egui::vec2(1100.0, 4000.0), Vec::new(), &mut |ui| app.live_settings(ui, 0));
        let frame = draw();
        assert_eq!(frame.named("Copy to all servers").map(|n| n.2), Some(true));
        let removals: Vec<_> = frame.nodes.iter().filter(|n| n.1 == "Remove").map(|n| n.2).collect();
        assert_eq!(removals, [true, true]);
        assert!(!frame.text.contains("127.0.0.1") && !frame.text.contains("times since this app started"));
        assert_eq!(frame.named("Ask the game to read them now").map(|n| n.2), Some(true));
        lock(&remote).operations["liveRefresh"] = json!(1);
        assert_eq!(draw().named("Ask the game to read them now").map(|n| n.2), Some(false));
    }

    #[test]
    fn a_remote_shared_profile_is_requested_and_saved_as_an_app_draft() {
        use crate::remote_host::{lock, Command, Conn, SavedHost, Session, APP_SETTINGS};
        use crate::ui::tests::{click_named, draw_headless, test_app};
        use serde_json::json;

        let ctx = egui::Context::default();
        super::super::theme::apply(&ctx);
        let screen = egui::vec2(1000.0, 800.0);
        let mut app = test_app(&ctx);
        let host: SavedHost = serde_json::from_value(json!({
            "name": "Box", "address": "https://192.0.2.1:8443", "key": ""
        }))
        .unwrap();
        let (session, commands) = Session::detached(host);
        let remote = Arc::clone(&session.view);
        {
            let mut view = lock(&remote);
            view.host_id = Some("box".into());
            view.machine.conn = Conn::Live;
            view.machine.last_ok = Some(Instant::now());
            view.operations = json!({"appSettings": 1, "appSettingsEdit": 1});
        }
        app.client = Some(crate::ui::client::ClientLink::new(session));
        let pending = draw_headless(&ctx, screen, Vec::new(), &mut |ui| app.live_settings(ui, 0));
        assert!(pending.named("Add a shared profile").is_none());
        assert!(matches!(commands.try_recv(), Ok(Command::Load(id)) if id == APP_SETTINGS));
        lock(&remote).finish_app_load(Ok(
            json!({"settings": {"app": {"shared_profiles": []}}, "revisions": {"app": "r1"}}),
        ));
        // Follow the jump link and let the scroll finish before clicking in the shared section.
        let mut draw = |ui: &mut Ui| app.live_settings(ui, 0);
        draw_headless(&ctx, screen, Vec::new(), &mut draw);
        click_named(&ctx, screen, "Shared profiles", &mut draw);
        for _ in 0..6 {
            draw_headless(&ctx, screen, Vec::new(), &mut draw);
        }
        let frame = draw_headless(&ctx, screen, Vec::new(), &mut draw);
        let button = frame.named("Add a shared profile").expect("shared profile button");
        assert!(
            !button.2 && button.3.is_some_and(|r| r.top() >= 0.0 && r.bottom() <= screen.y),
            "{button:?}"
        );
        click_named(&ctx, screen, "Add a shared profile", &mut draw);
        assert_eq!(
            app.engine.config().shared_profiles.len(),
            1,
            "the new profile appears in the editor"
        );
        let view = lock(&remote);
        let draft = view.draft(APP_SETTINGS, "app", "shared_profiles").expect("shared change is kept");
        assert_eq!(draft.value[0]["name"], "Shared rates");
        assert_eq!(draft.base_revision, "r1");
    }

    #[test]
    fn editing_a_linked_shared_profile_syncs_server_and_preview_immediately() {
        let ctx = egui::Context::default();
        super::super::theme::apply(&ctx);
        let mut app = crate::ui::tests::test_app(&ctx);
        let root = crate::paths::own_dir("live-shared-preview");
        let shared_id = "shared-weekend".to_string();
        {
            let mut config = app.engine.config();
            config.shared_profiles.push(SharedProfile {
                id: shared_id.clone(),
                name: "Weekend rates".into(),
                ini: "XPMultiplier=x2".into(),
                tuning: String::new(),
            });
            let s = &mut config.servers[0];
            s.folder = root.0.display().to_string();
            s.dynamic_enabled = true;
            let profile = DynamicProfile {
                id: "timed-1".into(),
                name: "Weekend".into(),
                shared: shared_id.clone(),
                ini: "XPMultiplier=x2".into(),
                ..Default::default()
            };
            s.dynamic_override_id = profile.id.clone();
            s.dynamic_override_until = Some((chrono::Utc::now() + chrono::Duration::hours(2)).timestamp());
            s.dynamic_profiles.push(profile);
        }
        let screen = egui::vec2(1000.0, 2200.0);
        // Settle initial preview.
        let deadline = Instant::now() + Duration::from_secs(60);
        while Instant::now() < deadline {
            crate::ui::tests::draw_headless(&ctx, screen, Vec::new(), &mut |ui| app.live_settings(ui, 0));
            if app.live_preview.is_some() {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        // Edit the shared profile's rates text box directly (the multiline input below "Add a shared profile").
        let before_edit = crate::ui::tests::draw_headless(&ctx, screen, Vec::new(), &mut |ui| app.live_settings(ui, 0));
        let add_shared_y = before_edit
            .named("Add a shared profile")
            .and_then(|n| n.3)
            .expect("Add a shared profile button")
            .min
            .y;
        let ini_box = before_edit
            .nodes
            .iter()
            .filter(|n| n.0 == egui::accesskit::Role::MultilineTextInput)
            .filter_map(|n| n.3)
            .find(|r| r.min.y > add_shared_y)
            .expect("shared profile rates multiline text box")
            .center();
        crate::ui::tests::click_pos(&ctx, screen, ini_box, &mut |ui| app.live_settings(ui, 0));
        crate::ui::tests::draw_headless(
            &ctx,
            screen,
            vec![egui::Event::Text("\nTamingSpeedMultiplier=x4".into())],
            &mut |ui| app.live_settings(ui, 0),
        );
        assert!(
            app.engine.server(0).unwrap().dynamic_profiles[0]
                .ini
                .contains("TamingSpeedMultiplier="),
            "linked server profile must receive the edited shared profile rates immediately"
        );
        // Wait for the immediately queued preview job (not a 30s refresh) to land with the new rate.
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut saw_taming = false;
        while Instant::now() < deadline {
            crate::ui::tests::draw_headless(&ctx, screen, Vec::new(), &mut |ui| app.live_settings(ui, 0));
            if app
                .live_preview
                .as_ref()
                .is_some_and(|(_, _, text, _)| text.as_deref().is_some_and(|t| t.contains("TamingSpeedMultiplier=")))
            {
                saw_taming = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(
            saw_taming,
            "preview must reflect the edited shared profile immediately: {:?}",
            app.live_preview.as_ref().map(|(_, _, text, _)| text)
        );
    }
}
