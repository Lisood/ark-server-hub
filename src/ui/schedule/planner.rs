//! Read-only projection. Only the supervisor owns deadlines and dispatches work.
use super::*;
use crate::{
    dynamic,
    engine::{Engine, Live, State},
    supervise,
};
#[cfg(test)]
use chrono::Timelike;
use chrono::{Days, TimeZone};
use std::{
    collections::HashMap,
    sync::Arc,
    time::{Duration, Instant},
};

type At = DateTime<Local>;
pub(super) const ACTIONS: [&str; 10] = [
    "All actions",
    "Restart",
    "World wipe",
    "Wild dino wipe",
    "Message",
    "Command",
    "Backup",
    "Update check",
    "Yearly event",
    "Live rates",
];
const LIMIT: usize = 32_768;
// The editor allows 24 automatic restarts per day. A corrupt import can ask
// for one every second, making repeated next_restart_at scans quadratic.
fn dense_restarts(s: &Server) -> bool {
    if s.auto_times {
        s.restarts_per_day > 96
    } else {
        s.manual_times.len() > 96
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Action {
    Restart = 1,
    Wipe,
    Dinos,
    Message,
    Command,
    Backup,
    Check,
    Yearly,
    Profile,
}

pub(super) const PAGE_SIZE: usize = 50;
// Leave enough space for the cluster name and action beside the full host timestamp.
const WIDE_ROW: f32 = 720.0;
const TIME_COL: f32 = 172.0;
const BADGE_COL: f32 = 132.0;
const EDIT_COL: f32 = 76.0;
const ROW_RADIUS: u8 = 8;

#[derive(Clone, Copy)]
pub(super) struct ActionStyle {
    pub label: &'static str,
    pub colour: egui::Color32,
    pub danger: bool,
    pub editor_hint: &'static str,
}

impl Action {
    pub(super) fn editor(self) -> (Page, usize) {
        match self {
            Self::Restart => (Page::Schedule, 0),
            Self::Wipe | Self::Dinos => (Page::Schedule, 1),
            Self::Yearly => (Page::Schedule, 2),
            Self::Profile => (Page::Live, 0),
            Self::Message | Self::Command => (Page::Messages, 1),
            Self::Backup => (Page::Backups, 3),
            Self::Check => (Page::Updates, 0),
        }
    }

    pub(super) fn style(self) -> ActionStyle {
        match self {
            Self::Restart => ActionStyle {
                label: ACTIONS[Self::Restart as usize],
                colour: ACCENT,
                danger: false,
                editor_hint: "Open restart schedule",
            },
            Self::Wipe => ActionStyle {
                label: ACTIONS[Self::Wipe as usize],
                colour: BAD,
                danger: true,
                editor_hint: "Open wipe schedule",
            },
            Self::Dinos => ActionStyle {
                label: ACTIONS[Self::Dinos as usize],
                colour: WARN,
                danger: false,
                editor_hint: "Open wild dino wipe schedule",
            },
            Self::Message => ActionStyle {
                label: ACTIONS[Self::Message as usize],
                colour: LINK,
                danger: false,
                editor_hint: "Open scheduled messages",
            },
            Self::Command => ActionStyle {
                label: ACTIONS[Self::Command as usize],
                colour: WARN,
                danger: false,
                editor_hint: "Open scheduled console commands",
            },
            Self::Backup => ActionStyle {
                label: ACTIONS[Self::Backup as usize],
                colour: GOOD,
                danger: false,
                editor_hint: "Open backup schedule",
            },
            Self::Check => ActionStyle {
                label: ACTIONS[Self::Check as usize],
                colour: MUTED,
                danger: false,
                editor_hint: "Open automatic update checks",
            },
            Self::Yearly => ActionStyle {
                label: ACTIONS[Self::Yearly as usize],
                colour: GOOD,
                danger: false,
                editor_hint: "Open seasonal events",
            },
            Self::Profile => ActionStyle {
                label: ACTIONS[Self::Profile as usize],
                colour: LINK,
                danger: false,
                editor_hint: "Open live settings profiles",
            },
        }
    }
}

struct Target {
    endpoint: String,
    label: String,
    map: String,
    cluster: String,
    install: String,
}

struct Row {
    target: usize,
    start: At,
    end: At,
    action: Action,
    detail: String,
    conflict: bool,
}

#[derive(Default)]
struct Forecast {
    targets: Vec<Target>,
    rows: Vec<Row>,
    notes: Vec<(usize, Action, String)>,
    truncated: bool,
}

#[derive(Default)]
struct Timers {
    fixed: Option<At>,
    waiting: Option<At>,
    started: Option<At>,
    handled: Option<i64>,
    uptime: Option<At>,
    backup: Option<At>,
    settings: Option<At>,
    dinos: Option<At>,
    check: Option<At>,
    messages: Vec<Option<At>>,
}

impl Timers {
    fn snapshot(live: &Live, server: &Server, now: At, tick: Instant) -> Self {
        let running = live.state == State::Running;
        let at = |next: Instant| now + next.saturating_duration_since(tick);
        Self {
            // A changed schedule can start partway through a countdown, as in plan_restart.
            fixed: if dense_restarts(server) {
                None
            } else {
                restart_forecast(server, Some(live), now, 0).map(|(due, _)| due)
            },
            waiting: live.scheduled_restart_due.filter(|_| live.restart_wanted.is_some()),
            started: live.started.filter(|_| running).map(|t| now - tick.saturating_duration_since(t)),
            handled: live.restart_handled.map(|due| due.timestamp()),
            uptime: live
                .timed_due
                .filter(|(_, hours)| running && *hours == server.restart_every_hours.min(TIMED_HOURS_MOST))
                .map(|(due, _)| at(due)),
            backup: live.next_backup.filter(|_| running).map(at),
            settings: live.next_settings_backup.map(at),
            dinos: live.next_dino_wipe.filter(|_| running).map(at),
            check: live
                .next_update_check
                .or_else(|| live.last_update_check.map(|t| t + supervise::update_check_wait(server)))
                .map(at),
            messages: if running { live.next_messages.clone() } else { Vec::new() },
        }
    }
}

fn midnight(day: NaiveDate) -> Option<At> {
    let wall = day.and_time(NaiveTime::MIN);
    Local
        .from_local_datetime(&wall)
        .earliest()
        .or_else(|| Local.from_local_datetime(&(wall + TimeDelta::hours(1))).earliest())
}

pub(super) fn week_end(now: At) -> At {
    now.date_naive().checked_add_days(Days::new(7)).and_then(midnight).unwrap_or(now)
}

/// One entry for each yearly event, including a season crossing 1 January.
/// Use the launcher's first built-in event and all valid mod events.
pub(super) fn seasons(server: &Server, now: At) -> Vec<(At, At, &events::EventRule)> {
    if !server.schedule_events {
        return Vec::new();
    }
    season_days(&server.events, now.date_naive())
        .into_iter()
        .filter_map(|(from, until, event)| Some((midnight(from)?.max(now), midnight(until)?, event)))
        .collect()
}

pub(super) use crate::web::calendar::season_days;

impl Forecast {
    fn add(&mut self, action: Action, start: At, end: At, detail: impl Into<String>) {
        if self.rows.len() >= LIMIT {
            self.truncated = true;
            return;
        }
        self.rows.push(Row {
            target: self.targets.len() - 1,
            start,
            end,
            action,
            detail: detail.into(),
            conflict: false,
        });
    }

    fn pending(&mut self, action: Action, text: String) {
        self.notes.push((self.targets.len() - 1, action, text));
    }

    fn project(&mut self, s: &Server, timers: Timers, now: At, countdown: u32, global: Option<&[Message]>) {
        let install = crate::paths::install_label(&s.folder);
        self.targets.push(Target {
            endpoint: s.endpoint.clone(),
            label: s.name.clone(),
            map: s.map.clone(),
            cluster: s.cluster_id.clone(),
            install,
        });
        let until = week_end(now);
        if s.restart_enabled && dense_restarts(s) {
            self.pending(
                Action::Restart,
                "More than 96 daily slots. Review the restart schedule to see individual times.".into(),
            );
        } else if s.restart_enabled {
            let times = restart_offsets(s);
            let mut wipe = schedule::wipe_that_will_run(s.next_wipe.as_deref(), true, s.restart_days);
            if let Some(due) = timers.waiting.filter(|due| (*due).max(now) < until) {
                let clamped = due.max(now);
                self.add(Action::Restart, now, clamped, "Scheduled restart waiting for its turn");
                if wipe == Some(clamped.date_naive()) {
                    self.add(Action::Wipe, clamped, clamped, "Conditional on the waiting restart");
                    wipe = None;
                }
            }
            let mut next = timers.fixed.or_else(|| schedule::next_restart_at(now, &times, s.restart_days, 0));
            let handled = timers.handled.filter(|t| *t < now.timestamp() + 86_400);
            while let Some(due) = next.filter(|at| *at < until && !self.truncated) {
                let start = schedule::countdown_start(due, countdown);
                if due >= now
                    && timers.waiting != Some(due)
                    && handled.is_none_or(|done| due.timestamp() > done)
                    && timers.started.is_none_or(|began| began <= start)
                {
                    self.add(Action::Restart, start.max(now), due, "Scheduled countdown to restart if running");
                    if wipe == Some(due.date_naive()) {
                        self.add(Action::Wipe, due, due, "Only if this scheduled restart runs");
                        wipe = None;
                    }
                }
                let cursor = due.max(now);
                next = schedule::next_restart_at(cursor, &times, s.restart_days, 0).filter(|at| *at > cursor);
            }
        }
        if s.restart_every_hours > 0 {
            let hours = s.restart_every_hours.min(TIMED_HOURS_MOST);
            if let Some(due) = timers.uptime {
                if due < until {
                    self.add(
                        Action::Restart,
                        schedule::countdown_start(due, supervise::TIMED_COUNTDOWN_MINUTES),
                        due,
                        format!("Countdown to restart after {hours} hours of uptime, if still running"),
                    );
                }
            } else {
                self.pending(
                    Action::Restart,
                    format!("After {hours} hours of uptime, waiting for a running timer"),
                );
            }
        }
        for (start, end, rule) in seasons(s, now) {
            self.add(
                Action::Yearly,
                start,
                end,
                format!("{}, calendar window, applied on launch", rule.name),
            );
        }
        if s.dynamic_enabled {
            self.profiles(s, now, until);
        }
        let settings = s
            .settings_backup_minutes
            .clamp(*crate::backup::SETTINGS_MINUTES.start(), *crate::backup::SETTINGS_MINUTES.end());
        let dinos = s.dino_wipe_minutes.clamp(1, schedule::DINO_WIPE_MOST);
        for (action, label, due, minutes, enabled) in [
            (Action::Backup, "World", timers.backup, s.backup_period(), true),
            (Action::Backup, "Settings", timers.settings, settings, s.settings_backup),
            (Action::Dinos, "Wild dinos", timers.dinos, dinos, s.dino_wipe),
            (
                Action::Check,
                "Steam build check only",
                timers.check,
                (supervise::update_check_wait(s).as_secs() / 60) as u32,
                true,
            ),
        ] {
            if !enabled {
                continue;
            }
            let Some(mut at) = due else {
                self.pending(action, format!("{label} every {minutes} min, next due time unknown"));
                continue;
            };
            let interval = TimeDelta::minutes(i64::from(minutes.max(1)));
            if action == Action::Dinos || label == "Settings" {
                at = at.min(now + interval);
            }
            while at < until && !self.truncated {
                self.add(action, at, at, format!("{label}, every {minutes} min if eligible"));
                at += interval;
                // The next check depends on Steam's answer. A wild wipe resets after completion.
                if matches!(action, Action::Dinos | Action::Check) {
                    break;
                }
            }
        }
        if s.pause_messages {
            return;
        }
        let source = if global.is_some() { "Shared" } else { "Server" };
        for (i, m) in global.unwrap_or(&s.messages).iter().enumerate() {
            if m.paused || m.text.trim().is_empty() || m.days & schedule::ALL_DAYS == 0 {
                continue;
            }
            let action = if m.rcon { Action::Command } else { Action::Message };
            let label = format!("{source} #{} {}, if running", i + 1, m.name);
            let fixed = m.fixed_time.then_some(m.time.as_str());
            let mut at = if m.fixed_time {
                schedule::next_message(now, m.minutes, fixed, m.days)
            } else if let Some(due) = timers.messages.get(i).copied().flatten() {
                due.max(now)
            } else {
                self.pending(
                    action,
                    format!("{label}, every {} s, timer not started", schedule::message_gap(m.minutes)),
                );
                continue;
            };
            while at < until && !self.truncated {
                if schedule::allowed(at.weekday(), m.days) {
                    self.add(action, at, at, label.clone());
                }
                let next = schedule::next_message(at, m.minutes, fixed, m.days);
                if next <= at {
                    break;
                }
                at = next;
            }
        }
    }

    fn profiles(&mut self, s: &Server, now: At, until: At) {
        if let Some(expiry) = active_override_expiry(s, now, until) {
            self.add(Action::Profile, expiry, expiry, "Temporary override expires, schedule resumes");
        }
        for (a, b) in dynamic::overlaps(s, now) {
            self.pending(
                Action::Profile,
                format!("Possible overlap within 14 days: {a} and {b}. The calendar shows the winning profile."),
            );
        }
        let mut at = now;
        while at < until && !self.truncated {
            let next = dynamic::next_change(s, at);
            if let Some(name) = dynamic::active_names(s, at).first() {
                let outcome = match next {
                    Some(end) => dynamic::active_names(s, end)
                        .first()
                        .cloned()
                        .unwrap_or_else(|| "baseline".to_string()),
                    None => "no change in view".to_string(),
                };
                self.add(Action::Profile, at.max(now), next.unwrap_or(until), format!("{name} to {outcome}"));
            }
            let Some(end) = next.filter(|t| *t > at) else { break };
            at = end;
        }
    }

    fn finish(&mut self) {
        #[derive(PartialEq, Eq, Hash)]
        enum InstallKey<'a> {
            Install(&'a str),
            Target(usize),
        }

        self.rows.sort_by_key(|row| (row.start, row.action != Action::Restart));
        let mut latest = HashMap::<InstallKey<'_>, usize>::new();
        for i in 0..self.rows.len() {
            let (action, target_idx, start, end) = (self.rows[i].action, self.rows[i].target, self.rows[i].start, self.rows[i].end);
            if !matches!(
                action,
                Action::Restart | Action::Command | Action::Message | Action::Dinos | Action::Backup
            ) {
                continue;
            }
            let target = &self.targets[target_idx];
            let key = if !target.install.is_empty() {
                InstallKey::Install(&target.install)
            } else if !target.endpoint.is_empty() {
                InstallKey::Install(&target.endpoint)
            } else {
                InstallKey::Target(target_idx)
            };
            let previous = latest.get(&key).copied();
            if action == Action::Restart && previous.is_none_or(|j| self.rows[j].end <= end) {
                latest.insert(key, i);
            }
            if let Some(j) = previous.filter(|j| self.rows[*j].end >= start) {
                self.rows[i].conflict = true;
                self.rows[j].conflict = true;
            }
        }
    }
}

fn active_override_expiry(s: &Server, now: At, until: At) -> Option<At> {
    let profile = dynamic::override_profile(s, now)?;
    let expiry = s
        .dynamic_override_until
        .and_then(|ts| Local.timestamp_opt(ts, 0).single())
        .filter(|at| *at > now && *at < until)?;
    if dynamic::active_names(s, now).first() != Some(&profile.name) {
        return None;
    }
    if profile.kind == dynamic::KIND_ONE_OFF
        && profile.delete_when_done
        && !profile.paused
        && dynamic::next_window(profile, now).is_some_and(|(_, stop)| stop <= expiry.naive_local())
    {
        return None;
    }
    Some(expiry)
}

fn forecast(engine: &Engine) -> Forecast {
    let now = Local::now();
    let tick = Instant::now();
    let (servers, messages, timers, countdown) = {
        let config = engine.config();
        let live = engine.live();
        let timers: Vec<_> = config
            .servers
            .iter()
            .enumerate()
            .map(|(i, s)| {
                let entry = live.get(i);
                let mut t = entry.map(|l| Timers::snapshot(l, s, now, tick)).unwrap_or_default();
                t.handled = t.handled.max(config.restarts_handled.get(&s.endpoint).copied());
                t
            })
            .collect();
        (
            config.servers.clone(),
            config.global_messages_enabled.then(|| config.global_messages.clone()),
            timers,
            config.restart_countdown,
        )
    };
    let mut result = Forecast::default();
    for (s, timers) in servers.iter().zip(timers) {
        if result.truncated {
            break;
        }
        result.project(s, timers, now, countdown, messages.as_deref());
    }
    result.finish();
    result
}

pub(super) fn clamp_page(page: usize, total: usize, page_size: usize) -> usize {
    let pages = total.div_ceil(page_size.max(1)).max(1);
    page.min(pages - 1)
}

pub(super) fn entries_label(count: usize) -> String {
    if count == 1 {
        "1 entry".into()
    } else {
        format!("{count} entries")
    }
}

pub(super) fn matches_text(server: &str, raw_map: &str, cluster: &str, map_query: &str, cluster_query: &str) -> bool {
    let map_ok = map_query.is_empty()
        || server.to_lowercase().contains(map_query)
        || raw_map.to_lowercase().contains(map_query)
        || map_name(raw_map).to_lowercase().contains(map_query);
    let cluster_ok = cluster_query.is_empty() || cluster.to_lowercase().contains(cluster_query);
    map_ok && cluster_ok
}

pub(super) fn action_badge(ui: &mut Ui, action: Action) {
    let style = action.style();
    if style.danger {
        named_pill(ui, &format!("{}  {}", icon::WARNING, style.label), style.label, style.colour);
    } else {
        pill(ui, style.label, style.colour);
    }
}

pub(super) struct DaySummary {
    pub date: NaiveDate,
    pub count: usize,
    pub has_wipe: bool,
    pub is_today: bool,
}

pub(super) struct HorizonControls {
    pub refresh: bool,
    pub export: bool,
}

#[allow(clippy::too_many_arguments)]
pub(super) fn horizon_header_and_filters(
    ui: &mut Ui,
    title: &str,
    subtitle: Option<&str>,
    show_refresh: bool,
    notices: &[(Option<egui::Color32>, &str)],
    map: &mut String,
    cluster: &mut String,
    action: &mut usize,
    day: &mut Option<NaiveDate>,
    combo_id: egui::Id,
) -> HorizonControls {
    let mut refresh = false;
    let mut export = false;
    let wide_head = ui.available_width() >= 520.0;
    if wide_head {
        ui.horizontal_top(|ui| {
            let controls_w = if show_refresh { 248.0 } else { 142.0 };
            let title_w = (ui.available_width() - controls_w - ui.spacing().item_spacing.x).max(160.0);
            ui.allocate_ui_with_layout(egui::vec2(title_w, 0.0), egui::Layout::top_down(egui::Align::Min), |ui| {
                ui.set_width(title_w);
                ui.spacing_mut().item_spacing.y = 2.0;
                card_title(ui, title);
                if let Some(sub) = subtitle {
                    ui.add(egui::Label::new(RichText::new(sub).color(MUTED)).wrap());
                }
            });
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Min), |ui| {
                export = icon_button(ui, icon::DOCUMENT, "Export guide", Look::Plain).clicked();
                if show_refresh {
                    refresh = icon_button(ui, icon::REFRESH, "Refresh", Look::Plain).clicked();
                }
            });
        });
    } else {
        card_title(ui, title);
        if let Some(sub) = subtitle {
            ui.add(egui::Label::new(RichText::new(sub).color(MUTED)).wrap());
        }
        ui.horizontal_wrapped(|ui| {
            if show_refresh {
                refresh = icon_button(ui, icon::REFRESH, "Refresh", Look::Plain).clicked();
            }
            export = icon_button(ui, icon::DOCUMENT, "Export guide", Look::Plain).clicked();
        });
    }
    for (tone, text) in notices {
        match tone {
            Some(colour) => {
                banner(ui, *colour, text, None);
            }
            None => {
                ui.add(egui::Label::new(RichText::new(*text).size(scale::SMALL).color(MUTED)).wrap());
            }
        }
    }
    ui.add_space(2.0);
    ui.horizontal_wrapped(|ui| {
        let avail = ui.available_width();
        let map_w = avail.min(190.0);
        let cluster_w = avail.min(130.0);
        let map_edit = ui.add(search_field(map).hint_text("Map or server").desired_width(map_w));
        spoken(map_edit, "Filter by map or server");
        let cluster_edit = ui.add(egui::TextEdit::singleline(cluster).hint_text("Cluster").desired_width(cluster_w));
        spoken(cluster_edit, "Filter by cluster");
        let combo = egui::ComboBox::from_id_salt(combo_id)
            .selected_text(ACTIONS[*action])
            .width(avail.min(144.0))
            .show_ui(ui, |ui| {
                for (i, label) in ACTIONS.iter().enumerate() {
                    ui.selectable_value(action, i, *label);
                }
            });
        spoken(combo.response, &format!("Action filter: {}", ACTIONS[*action]));
        let has_filters = !map.is_empty() || !cluster.is_empty() || *action != 0 || day.is_some();
        if has_filters && ui.button("Clear filters").clicked() {
            map.clear();
            cluster.clear();
            *action = 0;
            *day = None;
        }
    });
    HorizonControls { refresh, export }
}

pub(super) fn horizon_strip(ui: &mut Ui, selected: &mut Option<NaiveDate>, total: usize, any_wipe: bool, days: &[DaySummary]) {
    struct Tile {
        target: Option<NaiveDate>,
        top: String,
        count: usize,
        has_wipe: bool,
        is_today: bool,
        spoken: String,
        hover: String,
    }
    let mut tiles = Vec::with_capacity(days.len() + 1);
    let all_wipe_note = if any_wipe { ", includes world wipe" } else { "" };
    tiles.push(Tile {
        target: None,
        top: "All 7 days".into(),
        count: total,
        has_wipe: any_wipe,
        is_today: false,
        spoken: format!("All 7 days, {}{all_wipe_note}", entries_label(total)),
        hover: format!("Show all seven days ({}{all_wipe_note})", entries_label(total)),
    });
    for d in days {
        let full = d.date.format("%A %-d %b").to_string();
        let wipe_note = if d.has_wipe { ", includes world wipe" } else { "" };
        let today_note = if d.is_today { ", today" } else { "" };
        tiles.push(Tile {
            target: Some(d.date),
            top: d.date.format("%a %-d").to_string(),
            count: d.count,
            has_wipe: d.has_wipe,
            is_today: d.is_today,
            spoken: format!("{full}{today_note}, {}{wipe_note}", entries_label(d.count)),
            hover: format!("{full}{today_note}, {}{wipe_note}", entries_label(d.count)),
        });
    }
    let avail = ui.available_width();
    let gap = 6.0;
    let cols = if avail >= 620.0 {
        8
    } else if avail >= 340.0 {
        4
    } else {
        2
    };
    let tile_w = ((avail - gap * (cols - 1) as f32) / cols as f32).floor().max(72.0);
    let tile_h = 54.0;
    ui.add_space(2.0);
    ui.spacing_mut().item_spacing.y = gap;
    for (row_idx, chunk) in tiles.chunks(cols).enumerate() {
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = gap;
            for (col_idx, tile) in chunk.iter().enumerate() {
                let is_selected = *selected == tile.target;
                let clicked = ui
                    .push_id(("horizon-tile", row_idx, col_idx), |ui| {
                        horizon_tile(
                            ui,
                            tile_w,
                            tile_h,
                            is_selected,
                            &tile.top,
                            tile.count,
                            tile.has_wipe,
                            tile.is_today,
                            &tile.spoken,
                            &tile.hover,
                        )
                    })
                    .inner;
                if clicked {
                    if tile.target.is_some() && is_selected {
                        *selected = None;
                    } else {
                        *selected = tile.target;
                    }
                }
            }
        });
    }
}

#[allow(clippy::too_many_arguments)]
fn horizon_tile(
    ui: &mut Ui,
    width: f32,
    height: f32,
    selected: bool,
    top_text: &str,
    count: usize,
    has_wipe: bool,
    is_today: bool,
    spoken_name: &str,
    hover_text: &str,
) -> bool {
    let (rect, response) = ui.allocate_exact_size(egui::vec2(width, height), egui::Sense::click());
    let response = response.on_hover_cursor(egui::CursorIcon::PointingHand);
    response.widget_info(|| egui::WidgetInfo::selected(egui::Role::Button, ui.is_enabled(), selected, spoken_name));
    let hovered = response.hovered() || response.has_focus();
    let (fill, stroke) = if selected {
        (ACCENT.linear_multiply(0.14), egui::Stroke::new(1.5, ACCENT))
    } else if hovered {
        (HOVER, egui::Stroke::new(1.0, MUTED))
    } else {
        (MAIN, egui::Stroke::new(1.0, LINE))
    };
    let painter = ui.painter();
    painter.rect(rect, ROW_RADIUS, fill, stroke, egui::StrokeKind::Inside);
    if is_today {
        painter.circle_filled(rect.left_top() + egui::vec2(8.0, 8.0), 2.5, ACCENT);
    }
    if has_wipe {
        painter.circle_filled(rect.right_top() + egui::vec2(-8.0, 8.0), 3.5, BAD);
    }
    let top_colour = if selected {
        ACCENT
    } else if count > 0 {
        TEXT
    } else {
        MUTED
    };
    let top_galley = painter.layout_no_wrap(top_text.to_owned(), egui::FontId::new(scale::SMALL, semibold()), top_colour);
    painter.galley(
        egui::pos2(rect.center().x - top_galley.size().x * 0.5, rect.top() + 8.0),
        top_galley,
        top_colour,
    );
    let count_colour = if selected {
        TEXT
    } else if has_wipe {
        BAD
    } else if count > 0 {
        TEXT
    } else {
        MUTED
    };
    let count_galley = painter.layout_no_wrap(count.to_string(), egui::FontId::monospace(scale::LEAD), count_colour);
    painter.galley(
        egui::pos2(
            rect.center().x - count_galley.size().x * 0.5,
            rect.bottom() - count_galley.size().y - 7.0,
        ),
        count_galley,
        count_colour,
    );
    let response = response.on_hover_text(hover_text);
    response.clicked()
}

pub(super) fn day_card(
    ui: &mut Ui,
    date: NaiveDate,
    today: Option<NaiveDate>,
    count: usize,
    has_wipe: bool,
    add_rows: impl FnOnce(&mut Ui),
) {
    card(ui, |ui| {
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing = egui::vec2(8.0, 4.0);
            card_title(ui, &date.format("%A, %-d %b").to_string());
            if today == Some(date) {
                pill(ui, "Today", ACCENT);
            } else if today.and_then(|t| t.checked_add_days(Days::new(1))) == Some(date) {
                pill(ui, "Tomorrow", LINK);
            }
            if has_wipe {
                named_pill(ui, &format!("{}  World wipe", icon::WARNING), "Includes world wipe", BAD);
            }
            ui.label(RichText::new(entries_label(count)).size(scale::SMALL).color(MUTED));
        });
        ui.add_space(4.0);
        ui.spacing_mut().item_spacing.y = 6.0;
        add_rows(ui);
    });
}

pub(super) fn notes_card(ui: &mut Ui, title: &str, subtitle: Option<&str>, count: usize, has_wipe: bool, add_rows: impl FnOnce(&mut Ui)) {
    card(ui, |ui| {
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing = egui::vec2(8.0, 4.0);
            card_title(ui, title);
            if has_wipe {
                named_pill(ui, &format!("{}  World wipe", icon::WARNING), "Includes world wipe", BAD);
            }
            ui.label(RichText::new(entries_label(count)).size(scale::SMALL).color(MUTED));
        });
        if let Some(sub) = subtitle {
            ui.add(egui::Label::new(RichText::new(sub).size(scale::SMALL).color(MUTED)).wrap());
        }
        ui.add_space(4.0);
        ui.spacing_mut().item_spacing.y = 6.0;
        add_rows(ui);
    });
}

pub(super) struct RowDisplay<'a> {
    pub id_salt: usize,
    pub primary_time: &'a str,
    pub secondary_time: Option<&'a str>,
    pub muted_time: bool,
    pub action: Action,
    pub server: &'a str,
    pub map: &'a str,
    pub cluster: &'a str,
    pub detail: &'a str,
    pub conflict: Option<&'a str>,
    pub edit_denial: Option<&'a str>,
}

pub(super) fn schedule_row(ui: &mut Ui, row: &RowDisplay<'_>) -> bool {
    let style = row.action.style();
    let (fill, stroke) = if style.danger {
        (BAD.linear_multiply(0.08), egui::Stroke::new(1.0, BAD.linear_multiply(0.45)))
    } else if row.conflict.is_some() {
        (MAIN, egui::Stroke::new(1.0, WARN.linear_multiply(0.45)))
    } else {
        (MAIN, egui::Stroke::new(1.0, LINE))
    };
    let mut clicked = false;
    ui.push_id(("cal-row", row.id_salt), |ui| {
        let shown = egui::Frame::new()
            .fill(fill)
            .stroke(stroke)
            .corner_radius(ROW_RADIUS)
            .inner_margin(egui::Margin::symmetric(12, 8))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                let avail = ui.available_width();
                let gap = 12.0;
                if avail >= WIDE_ROW {
                    ui.horizontal_top(|ui| {
                        ui.spacing_mut().item_spacing.x = gap;
                        ui.allocate_ui_with_layout(egui::vec2(TIME_COL, 0.0), egui::Layout::top_down(egui::Align::Min), |ui| {
                            ui.set_width(TIME_COL);
                            ui.spacing_mut().item_spacing.y = 2.0;
                            paint_time(ui, row.primary_time, row.secondary_time, row.muted_time);
                        });
                        ui.allocate_ui_with_layout(egui::vec2(BADGE_COL, 0.0), egui::Layout::top_down(egui::Align::Min), |ui| {
                            ui.set_width(BADGE_COL);
                            ui.add_space(1.0);
                            action_badge(ui, row.action);
                        });
                        let detail_w = (avail - TIME_COL - BADGE_COL - EDIT_COL - gap * 3.0).max(120.0);
                        ui.allocate_ui_with_layout(egui::vec2(detail_w, 0.0), egui::Layout::top_down(egui::Align::Min), |ui| {
                            ui.set_width(detail_w);
                            ui.spacing_mut().item_spacing.y = 3.0;
                            paint_server_and_detail(ui, row, style);
                        });
                        clicked = edit_button(ui, style, row.server, row.edit_denial);
                    });
                } else {
                    ui.spacing_mut().item_spacing.y = 6.0;
                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing = egui::vec2(8.0, 4.0);
                        paint_time_inline(ui, row.primary_time, row.secondary_time, row.muted_time);
                        action_badge(ui, row.action);
                        clicked = edit_button(ui, style, row.server, row.edit_denial);
                    });
                    paint_server_and_detail(ui, row, style);
                }
            });
        if style.danger {
            let rect = shown.response.rect;
            ui.painter()
                .vline(rect.left() + 1.5, rect.y_range().shrink(4.0), egui::Stroke::new(3.0, BAD));
        }
    });
    clicked
}

fn paint_time(ui: &mut Ui, primary: &str, secondary: Option<&str>, muted: bool) {
    let primary_colour = if muted { MUTED } else { TEXT };
    ui.add(
        egui::Label::new(
            RichText::new(primary)
                .font(egui::FontId::monospace(scale::CODE))
                .color(primary_colour),
        )
        .wrap(),
    );
    if let Some(sec) = secondary {
        ui.add(egui::Label::new(RichText::new(sec).font(egui::FontId::monospace(scale::SMALL)).color(MUTED)).wrap());
    }
}

fn paint_time_inline(ui: &mut Ui, primary: &str, secondary: Option<&str>, muted: bool) {
    let primary_colour = if muted { MUTED } else { TEXT };
    ui.label(
        RichText::new(primary)
            .font(egui::FontId::monospace(scale::CODE))
            .color(primary_colour),
    );
    if let Some(sec) = secondary {
        ui.label(RichText::new(sec).font(egui::FontId::monospace(scale::SMALL)).color(MUTED));
    }
}

fn paint_server_and_detail(ui: &mut Ui, row: &RowDisplay<'_>, style: ActionStyle) {
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing = egui::vec2(8.0, 2.0);
        ui.add(egui::Label::new(RichText::new(row.server).family(semibold()).color(TEXT)).wrap());
        let friendly = map_name(row.map);
        if !friendly.is_empty() && friendly != row.server {
            let map_label = ui.add(egui::Label::new(RichText::new(&friendly).size(scale::SMALL).color(MUTED)).wrap());
            if friendly != row.map {
                let _ = map_label.on_hover_text(row.map);
            }
        }
        if !row.cluster.is_empty() {
            ui.add(egui::Label::new(RichText::new(format!("Cluster {}", row.cluster)).size(scale::SMALL).color(MUTED)).wrap());
        }
    });
    if !row.detail.is_empty() {
        let colour = if style.danger { TEXT } else { MUTED };
        ui.add(egui::Label::new(RichText::new(row.detail).color(colour)).wrap());
    }
    if let Some(warning) = row.conflict {
        ui.horizontal_top(|ui| {
            ui.spacing_mut().item_spacing.x = 6.0;
            let (slot, _) = ui.allocate_exact_size(egui::vec2(scale::BODY, scale::BODY), egui::Sense::hover());
            ui.painter().text(
                slot.center(),
                egui::Align2::CENTER_CENTER,
                icon::WARNING,
                egui::FontId::proportional(scale::SMALL),
                WARN,
            );
            ui.add(egui::Label::new(RichText::new(warning).size(scale::SMALL).color(WARN)).wrap());
        });
    }
}

fn edit_button(ui: &mut Ui, style: ActionStyle, server: &str, denial: Option<&str>) -> bool {
    let enabled = denial.is_none();
    let button = styled("Edit", Look::Plain).min_size(egui::vec2(EDIT_COL, BUTTON_HEIGHT));
    let response = ui.add_enabled(enabled, button);
    match denial {
        None => spoken(response, &format!("Edit {} for {server}", style.label))
            .on_hover_text(style.editor_hint)
            .clicked(),
        Some(why) => {
            let response = spoken(response, &format!("Edit {} for {server} (unavailable)", style.label));
            response.ctx.accesskit_node_builder(response.id, |node| node.set_description(why));
            let _ = response.on_disabled_hover_text(why);
            false
        }
    }
}

pub(super) fn pager_bar(ui: &mut Ui, id_salt: &str, page: &mut usize, total: usize, page_size: usize) {
    if total <= page_size {
        return;
    }
    let total_pages = total.div_ceil(page_size);
    *page = clamp_page(*page, total, page_size);
    let start = *page * page_size + 1;
    let end = ((*page + 1) * page_size).min(total);
    ui.push_id(id_salt, |ui| {
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing.x = 8.0;
            let prev = ui.add_enabled(*page > 0, styled(&format!("{}  Previous", icon::CHEVRON_LEFT), Look::Plain));
            if spoken(prev, "Previous page").clicked() {
                *page = page.saturating_sub(1);
            }
            ui.label(RichText::new(format!("Page {} of {total_pages}", *page + 1)).family(semibold()));
            let next = ui.add_enabled(
                *page + 1 < total_pages,
                styled(&format!("Next  {}", icon::CHEVRON_RIGHT), Look::Plain),
            );
            if spoken(next, "Next page").clicked() && *page + 1 < total_pages {
                *page += 1;
            }
            ui.label(
                RichText::new(format!("Showing {start} to {end} of {total}"))
                    .size(scale::SMALL)
                    .color(MUTED),
            );
        });
    });
}

pub(super) fn empty_card(ui: &mut Ui, message: &str, loading: bool, has_filters: bool) -> bool {
    let mut clear = false;
    card(ui, |ui| {
        if loading {
            busy_line(ui, RichText::new(message).color(MUTED));
        } else {
            ui.add(egui::Label::new(RichText::new(message).color(MUTED)).wrap());
            if has_filters && ui.button("Clear filters").clicked() {
                clear = true;
            }
        }
    });
    clear
}

fn format_local_range(start: At, end: At, group_date: NaiveDate) -> (String, Option<String>) {
    let primary = if start.date_naive() == group_date {
        start.format("%H:%M %:z").to_string()
    } else {
        format!("From {}", start.format("%d %b %H:%M %:z"))
    };
    let secondary = if end > start {
        if end.date_naive() == group_date && start.date_naive() == group_date {
            if end.offset() == start.offset() {
                Some(format!("to {}", end.format("%H:%M")))
            } else {
                Some(format!("to {}", end.format("%H:%M %:z")))
            }
        } else {
            Some(format!("to {}", end.format("%d %b %H:%M %:z")))
        }
    } else {
        None
    };
    (primary, secondary)
}

#[derive(Clone, Default)]
struct Calendar {
    map: String,
    cluster: String,
    action: usize,
    day: Option<NaiveDate>,
    page: usize,
    last: Option<Instant>,
    busy: bool,
    result: Arc<Forecast>,
}

pub(super) fn show(app: &mut App, ui: &mut Ui, _: usize) {
    let now = Local::now();
    let today = now.date_naive();
    let id = egui::Id::unique("host-calendar");
    let mut state = ui.ctx().data(|d| d.get_temp::<Calendar>(id)).unwrap_or_default();
    let result = state.result.clone();
    let filter_before = (state.map.clone(), state.cluster.clone(), state.action, state.day);
    let week_days: Vec<NaiveDate> = today.iter_days().take(7).collect();
    if state.day.is_some_and(|d| !week_days.contains(&d)) {
        state.day = None;
    }
    let subtitle = format!("Host time {}, next seven calendar days", now.format("%H:%M %:z"));
    let mut notices: Vec<(Option<egui::Color32>, &str)> = Vec::new();
    if result.truncated {
        notices.push((Some(WARN), "Dense schedule. Only a partial forecast is shown."));
    }
    let on_day = |r: &Row, d| {
        r.start.date_naive() <= d
            && (r.end.date_naive() > d || (r.end.date_naive() == d && (r.end.time() != NaiveTime::MIN || r.start == r.end)))
    };
    let mut filtered_rows: Vec<&Row> = Vec::new();
    let mut selected_targets: Vec<bool> = Vec::new();
    let mut controls = HorizonControls {
        refresh: false,
        export: false,
    };
    card(ui, |ui| {
        controls = horizon_header_and_filters(
            ui,
            "7-day schedule",
            Some(&subtitle),
            true,
            &notices,
            &mut state.map,
            &mut state.cluster,
            &mut state.action,
            &mut state.day,
            egui::Id::unique("calendar-action"),
        );
        let map = state.map.to_lowercase();
        let cluster = state.cluster.to_lowercase();
        selected_targets = result
            .targets
            .iter()
            .map(|t| matches_text(&t.label, &t.map, &t.cluster, &map, &cluster))
            .collect();
        filtered_rows = result
            .rows
            .iter()
            .filter(|r| selected_targets[r.target] && (state.action == 0 || state.action == r.action as usize))
            .collect();
        let any_wipe = filtered_rows.iter().any(|r| r.action == Action::Wipe);
        let summaries: Vec<DaySummary> = week_days
            .iter()
            .map(|&d| {
                let mut count = 0;
                let mut has_wipe = false;
                for r in &filtered_rows {
                    if on_day(r, d) {
                        count += 1;
                        has_wipe |= r.action == Action::Wipe;
                    }
                }
                DaySummary {
                    date: d,
                    count,
                    has_wipe,
                    is_today: d == today,
                }
            })
            .collect();
        horizon_strip(ui, &mut state.day, filtered_rows.len(), any_wipe, &summaries);
        ui.add_space(2.0);
        ui.add(
            egui::Label::new(
                RichText::new("Use Edit on any row to open its schedule. End times exclude downtime. Rates use override, yearly event, then latest timed start. A tie goes to the last profile.")
                    .size(scale::SMALL)
                    .color(MUTED),
            )
            .wrap(),
        );
    });
    if controls.refresh {
        state.last = None;
    }
    if controls.export {
        app.tab = 4;
    }
    if (state.map.as_str(), state.cluster.as_str(), state.action, state.day)
        != (filter_before.0.as_str(), filter_before.1.as_str(), filter_before.2, filter_before.3)
    {
        state.page = 0;
    }
    if let Some(day) = state.day {
        filtered_rows.retain(|r| on_day(r, day));
    }
    let has_filters = !state.map.is_empty() || !state.cluster.is_empty() || state.action != 0 || state.day.is_some();
    state.page = clamp_page(state.page, filtered_rows.len(), PAGE_SIZE);
    pager_bar(ui, "calendar-pager-top", &mut state.page, filtered_rows.len(), PAGE_SIZE);
    let mut open = None;
    let loading = state.last.is_none() || (state.busy && result.rows.is_empty());
    if filtered_rows.is_empty() {
        let message = if loading {
            "Reading schedules…"
        } else {
            "No timed entries in this view."
        };
        if empty_card(ui, message, loading, has_filters) {
            state.map.clear();
            state.cluster.clear();
            state.action = 0;
            state.day = None;
            state.page = 0;
        }
    } else {
        let page_start = PAGE_SIZE * state.page;
        let page_rows: Vec<(usize, &Row)> = filtered_rows.iter().copied().enumerate().skip(page_start).take(PAGE_SIZE).collect();
        let conflict_note = "Overlaps a restart on this installation. Execution order and downtime are uncertain.";
        let render_group = |ui: &mut Ui, group_date: NaiveDate, items: &[(usize, &Row)], open: &mut Option<(String, (Page, usize))>| {
            let has_wipe = items.iter().any(|(_, r)| r.action == Action::Wipe);
            day_card(ui, group_date, Some(today), items.len(), has_wipe, |ui| {
                for &(row_idx, row) in items {
                    let t = &result.targets[row.target];
                    let (primary, secondary) = format_local_range(row.start, row.end, group_date);
                    let display = RowDisplay {
                        id_salt: row_idx,
                        primary_time: &primary,
                        secondary_time: secondary.as_deref(),
                        muted_time: false,
                        action: row.action,
                        server: &t.label,
                        map: &t.map,
                        cluster: &t.cluster,
                        detail: &row.detail,
                        conflict: row.conflict.then_some(conflict_note),
                        edit_denial: None,
                    };
                    if schedule_row(ui, &display) {
                        *open = Some((t.endpoint.clone(), row.action.editor()));
                    }
                }
            });
        };
        if let Some(selected_day) = state.day {
            render_group(ui, selected_day, &page_rows, &mut open);
        } else {
            let mut cursor = 0;
            while cursor < page_rows.len() {
                let group_date = page_rows[cursor].1.start.date_naive();
                let mut end = cursor + 1;
                while end < page_rows.len() && page_rows[end].1.start.date_naive() == group_date {
                    end += 1;
                }
                render_group(ui, group_date, &page_rows[cursor..end], &mut open);
                cursor = end;
            }
        }
    }
    pager_bar(ui, "calendar-pager-bottom", &mut state.page, filtered_rows.len(), PAGE_SIZE);
    let notes: Vec<(usize, &(usize, Action, String))> = result
        .notes
        .iter()
        .enumerate()
        .filter(|(_, (target, action, _))| {
            selected_targets.get(*target).copied().unwrap_or(false) && (state.action == 0 || state.action == *action as usize)
        })
        .collect();
    if !notes.is_empty() {
        let has_wipe = notes.iter().any(|(_, (_, action, _))| *action == Action::Wipe);
        notes_card(
            ui,
            "Additional schedule notes",
            Some("Rules without a fixed timestamp in the seven-day horizon."),
            notes.len(),
            has_wipe,
            |ui| {
                for (note_idx, (target, action, note)) in &notes {
                    let t = &result.targets[*target];
                    let display = RowDisplay {
                        id_salt: usize::MAX - *note_idx,
                        primary_time: "Pending",
                        secondary_time: None,
                        muted_time: true,
                        action: *action,
                        server: &t.label,
                        map: &t.map,
                        cluster: &t.cluster,
                        detail: note,
                        conflict: None,
                        edit_denial: None,
                    };
                    if schedule_row(ui, &display) {
                        open = Some((t.endpoint.clone(), action.editor()));
                    }
                }
            },
        );
    }
    if let Some((endpoint, editor)) = open {
        let index = app.engine.config().servers.iter().position(|s| s.endpoint == endpoint);
        if let Some(index) = index {
            app.open_server_at(index, Some(editor));
        }
    }
    let refresh = !state.busy && state.last.is_none_or(|t| t.elapsed() >= Duration::from_secs(5));
    state.busy |= refresh;
    ui.ctx().data_mut(|d| {
        // Keep a result delivered during this frame.
        if let Some(previous) = d.get_temp::<Calendar>(id).filter(|p| !p.busy && !refresh && state.busy) {
            state.last = previous.last;
            state.result = previous.result;
            state.busy = false;
        }
        d.insert_temp(id, state);
    });
    if refresh {
        let engine = app.engine.clone();
        let ctx = ui.ctx().clone();
        std::thread::spawn(move || {
            let result = Arc::new(forecast(&engine));
            ctx.data_mut(|d| {
                let calendar = d.get_temp_mut_or_default::<Calendar>(id);
                calendar.result = result;
                calendar.last = Some(Instant::now());
                calendar.busy = false;
            });
            ctx.request_repaint();
        });
    }
    ui.ctx().request_repaint_after(Duration::from_secs(5));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::DynamicProfile;

    fn at(y: i32, m: u32, d: u32) -> At {
        Local.with_ymd_and_hms(y, m, d, 12, 0, 0).earliest().unwrap()
    }

    #[test]
    fn active_season_crosses_new_year_and_leap_day_is_real() {
        let mut s = Server {
            schedule_events: true,
            events: events::defaults(),
            ..Server::default()
        };
        let now = at(2027, 1, 2);
        let winter = seasons(&s, now);
        assert_eq!(winter.len(), 1);
        assert_eq!(winter[0].0, now);
        assert_eq!(winter[0].1.date_naive(), at(2027, 1, 11).date_naive());
        s.events = vec![events::EventRule {
            code: "Birthday".into(),
            scheduled: true,
            start: (2, 29),
            end: (3, 1),
            ..Default::default()
        }];
        assert_eq!(seasons(&s, at(2028, 2, 25))[0].0.day(), 29);
        assert!(seasons(&s, at(2027, 2, 25)).is_empty());
    }

    #[test]
    fn shared_commands_and_world_wipes_follow_fixed_restart_eligibility() {
        let now = at(2028, 2, 28);
        let mut s = Server {
            restart_enabled: true,
            restart_time: "00:05".into(),
            restart_days: schedule::ALL_DAYS,
            next_wipe: Some("2028-02-29".into()),
            folder: "one".into(),
            ..Default::default()
        };
        let mut all = Forecast::default();
        all.project(&s, Timers::default(), now, 10, None);
        assert_eq!(all.rows.iter().filter(|r| r.action == Action::Wipe).count(), 1);
        let first = all.rows.iter().find(|r| r.action == Action::Restart).unwrap();
        assert_eq!(first.start.day(), 28);
        assert_eq!(first.end, supervise::next_restart(&s, now, 10).unwrap());
        s.restart_enabled = false;
        let commands = [Message {
            text: "server-only".into(),
            rcon: true,
            days: schedule::ALL_DAYS,
            fixed_time: true,
            time: "00:03".into(),
            ..Default::default()
        }];
        all.project(&s, Timers::default(), now, 10, Some(&commands));
        all.finish();
        assert!(all.rows.iter().any(|r| r.action == Action::Command && r.conflict));
        assert!(all.rows.iter().all(|r| !r.detail.contains("server-only")));
        assert_eq!(all.rows.iter().filter(|r| r.action == Action::Wipe).count(), 1);
        assert_eq!(s.next_wipe.as_deref(), Some("2028-02-29"));
        s.pause_messages = true;
        let mut paused = Forecast::default();
        paused.project(&s, Timers::default(), now, 10, Some(&commands));
        assert!(paused.rows.iter().all(|r| r.action != Action::Command));
    }

    #[test]
    fn profile_winner_matches_live_precedence_then_returns_to_baseline() {
        let now = at(2027, 1, 9);
        let base = DynamicProfile {
            name: "Timed".into(),
            days: schedule::ALL_DAYS,
            from: "11:00".into(),
            to: "14:59".into(),
            ..Default::default()
        };
        let other = DynamicProfile {
            name: "Special".into(),
            days: 0,
            ..Default::default()
        };
        let s = Server {
            dynamic_enabled: true,
            dynamic_profiles: vec![base, other],
            dynamic_override: "Special".into(),
            dynamic_override_until: Some((now + TimeDelta::minutes(30)).timestamp()),
            ..Default::default()
        };
        let mut all = Forecast::default();
        all.project(&s, Timers::default(), now, 10, None);
        assert!(all
            .rows
            .iter()
            .any(|r| r.detail == "Special to Timed" && r.start == now && r.end.minute() == 30));
        assert!(all.rows.iter().any(|r| r.detail == "Timed to baseline" && r.end.hour() == 15));
    }

    #[test]
    fn calendar_uses_scheduler_instants_through_local_clock_changes() {
        let first = NaiveDate::from_ymd_opt(2028, 1, 1).unwrap();
        for day in first.iter_days().take(366) {
            let Some(now) = midnight(day) else { continue };
            if now.offset() == (now + TimeDelta::hours(24)).offset() {
                continue;
            }
            for hour in [1, 2, 3] {
                let s = Server {
                    restart_enabled: true,
                    restart_days: schedule::ALL_DAYS,
                    restart_time: format!("{hour:02}:30"),
                    ..Default::default()
                };
                let mut all = Forecast::default();
                all.project(&s, Timers::default(), now, 10, None);
                let first = all.rows.iter().find(|r| r.action == Action::Restart).unwrap();
                assert_eq!(first.end, supervise::next_restart(&s, now, 10).unwrap());
                assert_eq!(first.end - first.start, TimeDelta::minutes(10));
            }
        }
    }

    #[test]
    fn format_local_range_preserves_timezone_and_handles_multiday_and_selected_day() {
        let start = Local.with_ymd_and_hms(2027, 1, 2, 2, 45, 0).earliest().unwrap();
        let same_day_end = Local.with_ymd_and_hms(2027, 1, 2, 3, 0, 0).earliest().unwrap();
        let next_day_end = Local.with_ymd_and_hms(2027, 1, 5, 0, 0, 0).earliest().unwrap();
        let offset = start.format("%:z").to_string();

        let (primary, secondary) = format_local_range(start, same_day_end, start.date_naive());
        assert_eq!(primary, format!("02:45 {offset}"));
        assert_eq!(secondary.as_deref(), Some("to 03:00"));

        let (point_primary, point_secondary) = format_local_range(start, start, start.date_naive());
        assert_eq!(point_primary, format!("02:45 {offset}"));
        assert_eq!(point_secondary, None);

        let (multi_primary, multi_secondary) = format_local_range(start, next_day_end, start.date_naive());
        assert_eq!(multi_primary, format!("02:45 {offset}"));
        assert!(multi_secondary.as_deref().is_some_and(|s| s.starts_with("to 05 Jan 00:00 ")));

        let later_day = NaiveDate::from_ymd_opt(2027, 1, 3).unwrap();
        let (ongoing_primary, ongoing_secondary) = format_local_range(start, next_day_end, later_day);
        assert_eq!(ongoing_primary, format!("From 02 Jan 02:45 {offset}"));
        assert!(ongoing_secondary.as_deref().is_some_and(|s| s.starts_with("to 05 Jan 00:00 ")));
    }

    #[test]
    fn action_styles_flag_dangerous_wipes_and_cover_every_action() {
        let all = [
            Action::Restart,
            Action::Wipe,
            Action::Dinos,
            Action::Message,
            Action::Command,
            Action::Backup,
            Action::Check,
            Action::Yearly,
            Action::Profile,
        ];
        for action in all {
            let style = action.style();
            assert_eq!(style.label, ACTIONS[action as usize]);
            assert!(!style.editor_hint.is_empty());
            assert_eq!(style.danger, action == Action::Wipe);
            if action == Action::Wipe {
                assert_eq!(style.colour, BAD);
            }
        }
    }

    #[test]
    fn clamp_page_and_text_matching_support_friendly_map_names() {
        assert_eq!(clamp_page(0, 0, PAGE_SIZE), 0);
        assert_eq!(clamp_page(4, 0, PAGE_SIZE), 0);
        assert_eq!(clamp_page(4, 50, PAGE_SIZE), 0);
        assert_eq!(clamp_page(4, 51, PAGE_SIZE), 1);
        assert_eq!(clamp_page(1, 120, PAGE_SIZE), 1);

        assert!(matches_text("Main PvE", "TheIsland_WP", "Alpha", "the island", ""));
        assert!(matches_text("Main PvE", "TheIsland_WP", "Alpha", "theisland_wp", ""));
        assert!(matches_text("Main PvE", "TheIsland_WP", "Alpha", "main pve", "alp"));
        assert!(!matches_text("Main PvE", "TheIsland_WP", "Alpha", "ragnarok", ""));
        assert!(!matches_text("Main PvE", "TheIsland_WP", "Alpha", "", "beta"));
    }

    #[test]
    fn workload_5000_occurrences_keeps_exact_paging_and_filtered_totals() {
        use crate::ui::tests::{draw_headless, test_app, TALL};
        let ctx = egui::Context::default();
        crate::ui::theme::apply(&ctx);
        let mut app = test_app(&ctx);
        let base = midnight(Local::now().date_naive()).unwrap() + TimeDelta::hours(1);
        let mut forecast = Forecast::default();
        for i in 0..12 {
            forecast.targets.push(Target {
                endpoint: format!("e{i}"),
                label: format!("Server {i:02}"),
                map: "TheIsland_WP".into(),
                cluster: format!("Group {}", i % 2),
                install: format!("install{i}"),
            });
        }
        for i in (0..5000).rev() {
            let start = base + TimeDelta::minutes(i);
            forecast.rows.push(Row {
                target: (i % 12) as usize,
                start,
                end: start + TimeDelta::minutes(5),
                action: Action::Restart,
                detail: "Scheduled restart".into(),
                conflict: false,
            });
        }
        let started = Instant::now();
        forecast.finish();
        let elapsed = started.elapsed();
        let result = Arc::new(forecast);
        let mut draw = |cluster: &str, expected: &str| {
            ctx.data_mut(|d| {
                d.insert_temp(
                    egui::Id::unique("host-calendar"),
                    Calendar {
                        cluster: cluster.into(),
                        last: Some(Instant::now()),
                        result: result.clone(),
                        ..Default::default()
                    },
                )
            });
            let start = Instant::now();
            let view = draw_headless(&ctx, TALL, vec![], &mut |ui| show(&mut app, ui, 0));
            let time = start.elapsed();
            assert!(view.text.contains(expected), "expected {expected}");
            time
        };
        let cold = draw("", "Showing 1 to 50 of 5000");
        let cached = draw("", "Page 1 of 100");
        let filtered = draw("Group 1", "Showing 1 to 50 of 2500");
        eprintln!("5,000 occurrences: sort and conflicts {elapsed:?}, first draw {cold:?}, cached {cached:?}, filtered {filtered:?}");
    }

    #[test]
    fn planner_calendar_renders_horizon_groups_wipes_narrow_paging_and_edit_navigation() {
        use crate::ui::tests::{click_named, draw_headless, test_app, TALL};
        let ctx = egui::Context::default();
        crate::ui::theme::apply(&ctx);
        let mut app = test_app(&ctx);
        app.page = Page::Schedule;
        app.tab = 3;
        let endpoint = app.engine.config().servers[0].endpoint.clone();
        let now = Local::now();
        let today = now.date_naive();
        let tomorrow = today.checked_add_days(Days::new(1)).unwrap();
        let mut seeded = Forecast {
            targets: vec![Target {
                endpoint,
                label: "The Island PvE".into(),
                map: "TheIsland_WP".into(),
                cluster: "Main".into(),
                install: "one".into(),
            }],
            rows: Vec::new(),
            notes: vec![(0, Action::Restart, "After 12 hours of uptime, waiting for a running timer".into())],
            truncated: false,
        };
        let base_today = midnight(today).unwrap() + TimeDelta::hours(1);
        for i in 0..52 {
            let start = base_today + TimeDelta::minutes(i * 5);
            seeded.rows.push(Row {
                target: 0,
                start,
                end: start + TimeDelta::minutes(15),
                action: Action::Restart,
                detail: "Scheduled countdown to restart if running".into(),
                conflict: i == 0,
            });
        }
        let base_tomorrow = midnight(tomorrow).unwrap() + TimeDelta::hours(3);
        seeded.rows.push(Row {
            target: 0,
            start: base_tomorrow,
            end: base_tomorrow,
            action: Action::Wipe,
            detail: "Only if this scheduled restart runs".into(),
            conflict: false,
        });
        let id = egui::Id::unique("host-calendar");
        ctx.data_mut(|d| {
            d.insert_temp(
                id,
                Calendar {
                    last: Some(Instant::now()),
                    result: Arc::new(seeded),
                    ..Default::default()
                },
            );
        });

        let wide = draw_headless(&ctx, TALL, vec![], &mut |ui| show(&mut app, ui, 0));
        assert!(wide.text.contains("7-day schedule"), "{}", wide.text);
        assert!(wide.text.contains("All 7 days"), "{}", wide.text);
        assert!(wide.text.contains("Today"), "{}", wide.text);
        assert!(wide.text.contains("The Island PvE"), "{}", wide.text);
        assert!(wide.text.contains("Overlaps a restart on this installation"), "{}", wide.text);
        assert!(wide.text.contains("Page 1 of 2"), "{}", wide.text);
        assert!(wide.text.contains("Showing 1 to 50 of 53"), "{}", wide.text);
        assert!(
            wide.named("Previous page").is_some_and(|n| n.2),
            "Previous must be disabled on page 1"
        );
        assert!(wide.named("Next page").is_some_and(|n| !n.2), "Next must be enabled on page 1");
        assert!(wide.named("Edit Restart for The Island PvE").is_some_and(|n| !n.2));

        let page2 = click_named(&ctx, TALL, "Next page", &mut |ui| show(&mut app, ui, 0));
        assert!(page2.text.contains("Page 2 of 2"), "{}", page2.text);
        assert!(page2.text.contains("Showing 51 to 53 of 53"), "{}", page2.text);
        assert!(page2.text.contains("World wipe"), "{}", page2.text);
        assert!(page2.named("Next page").is_some_and(|n| n.2), "Next must be disabled on last page");

        let tomorrow_tile = page2
            .nodes
            .iter()
            .find(|n| n.1.contains("includes world wipe") && !n.1.starts_with("All 7 days"))
            .expect("tomorrow day tile with world wipe")
            .1
            .clone();
        let filtered = click_named(&ctx, TALL, &tomorrow_tile, &mut |ui| show(&mut app, ui, 0));
        assert!(!filtered.text.contains("Page 2 of 2"), "selecting a day must reset paging");
        assert!(filtered.text.contains("World wipe"), "{}", filtered.text);
        assert!(filtered.text.contains("Additional schedule notes"), "{}", filtered.text);
        assert!(filtered.named("Edit World wipe for The Island PvE").is_some());

        let narrow_size = egui::vec2(460.0, 900.0);
        let narrow = draw_headless(&ctx, narrow_size, vec![], &mut |ui| show(&mut app, ui, 0));
        assert!(narrow.text.contains("7-day schedule"), "{}", narrow.text);
        assert!(narrow.text.contains("World wipe"), "{}", narrow.text);
        for (role, name, _, rect) in &narrow.nodes {
            if *role == egui::accesskit::Role::Button {
                if let Some(r) = rect.filter(|_| !name.is_empty()) {
                    assert!(r.right() <= narrow_size.x + 2.0, "button {name:?} overflowed narrow width: {r:?}");
                }
            }
        }

        click_named(&ctx, TALL, "Edit World wipe for The Island PvE", &mut |ui| show(&mut app, ui, 0));
        assert!(app.page == Page::Schedule && app.tab == 1, "Edit World wipe should open Wipes tab");
    }

    #[test]
    fn missed_wipe_slot_advances_to_next_remaining_restart_and_waiting_uses_stop_day() {
        let now = Local.with_ymd_and_hms(2028, 2, 29, 1, 55, 0).earliest().unwrap();
        let s = Server {
            restart_enabled: true,
            auto_times: false,
            restart_days: schedule::ALL_DAYS,
            manual_times: vec!["02:00".into(), "14:00".into()],
            next_wipe: Some("2028-02-29".into()),
            ..Default::default()
        };
        let mut fresh = Forecast::default();
        fresh.project(
            &s,
            Timers {
                started: Some(Local.with_ymd_and_hms(2028, 2, 29, 1, 52, 0).earliest().unwrap()),
                ..Default::default()
            },
            now,
            10,
            None,
        );
        let wipe = fresh.rows.iter().find(|r| r.action == Action::Wipe).unwrap();
        assert_eq!(wipe.start.hour(), 14);
        assert_eq!(wipe.start.day(), 29);

        // Waiting restart scheduled yesterday evening that runs after midnight wipes today, not yesterday.
        let after_midnight = Local.with_ymd_and_hms(2028, 3, 1, 0, 5, 0).earliest().unwrap();
        let yesterday_due = Local.with_ymd_and_hms(2028, 2, 29, 23, 55, 0).earliest().unwrap();
        let mut delayed = Forecast::default();
        delayed.project(
            &s,
            Timers {
                waiting: Some(yesterday_due),
                ..Default::default()
            },
            after_midnight,
            10,
            None,
        );
        assert!(delayed.rows.iter().all(|r| r.action != Action::Wipe));

        let mut wipe_today = s.clone();
        wipe_today.next_wipe = Some("2028-03-01".into());
        let mut carried = Forecast::default();
        carried.project(
            &wipe_today,
            Timers {
                waiting: Some(yesterday_due),
                ..Default::default()
            },
            after_midnight,
            10,
            None,
        );
        let wipe = carried.rows.iter().find(|r| r.action == Action::Wipe).unwrap();
        assert_eq!(wipe.start, after_midnight);
        assert_eq!(carried.rows.iter().filter(|r| r.action == Action::Wipe).count(), 1);
    }

    #[test]
    fn finished_override_is_suppressed_and_unconfigured_servers_do_not_falsely_conflict() {
        let now = Local.with_ymd_and_hms(2027, 1, 9, 12, 0, 0).earliest().unwrap();
        let finished = DynamicProfile {
            name: "DoneOnce".into(),
            kind: dynamic::KIND_ONE_OFF,
            delete_when_done: true,
            start_date: "2027-01-09".into(),
            end_date: "2027-01-09".into(),
            from: "10:00".into(),
            to: "11:00".into(),
            ..Default::default()
        };
        let s = Server {
            dynamic_enabled: true,
            dynamic_profiles: vec![finished],
            dynamic_override: "DoneOnce".into(),
            dynamic_override_until: Some((now + TimeDelta::hours(2)).timestamp()),
            ..Default::default()
        };
        let mut all = Forecast::default();
        all.project(&s, Timers::default(), now, 10, None);
        assert!(all.rows.iter().all(|r| !r.detail.contains("Temporary override expires")));

        // Two unconfigured servers with empty folder and empty endpoint must not collide.
        let unconfigured = Server {
            restart_enabled: true,
            auto_times: false,
            restart_days: schedule::ALL_DAYS,
            manual_times: vec!["04:00".into()],
            ..Default::default()
        };
        let mut separate = Forecast::default();
        separate.project(&unconfigured, Timers::default(), now, 10, None);
        separate.project(&unconfigured, Timers::default(), now, 10, None);
        separate.finish();
        assert!(separate.rows.iter().all(|r| !r.conflict));

        // A dino wipe or backup overlapping a restart on a shared install is flagged as a conflict.
        let shared = Server {
            folder: "C:/Shared".into(),
            dino_wipe: true,
            dino_wipe_minutes: 1440,
            ..unconfigured
        };
        let mut overlapping = Forecast::default();
        let overlap_at = Local.with_ymd_and_hms(2027, 1, 10, 3, 55, 0).earliest().unwrap();
        overlapping.project(&shared, Timers::default(), now, 10, None);
        overlapping.project(
            &Server {
                restart_enabled: false,
                ..shared
            },
            Timers {
                dinos: Some(overlap_at),
                backup: Some(overlap_at),
                ..Default::default()
            },
            now,
            10,
            None,
        );
        overlapping.finish();
        assert!(overlapping.rows.iter().any(|r| r.action == Action::Dinos && r.conflict));
        assert!(overlapping.rows.iter().any(|r| r.action == Action::Backup && r.conflict));
    }

    #[test]
    fn planner_forecast_is_read_only_and_never_schedules_extra_jobs() {
        let server = Server {
            endpoint: "alpha".into(),
            restart_enabled: true,
            auto_times: false,
            restart_days: schedule::ALL_DAYS,
            manual_times: vec!["03:00".into()],
            ..Default::default()
        };
        let engine = Engine::new(
            crate::config::Config {
                servers: vec![server],
                no_save: true,
                ..Default::default()
            },
            false,
        );
        let first = forecast(&engine);
        let second = forecast(&engine);
        assert_eq!(first.rows.len(), second.rows.len());
        assert!(engine.live()[0].next_restart.is_none());
        assert!(engine.live()[0].restart_wanted.is_none());
    }
}
