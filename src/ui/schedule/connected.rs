//! Connected screens read the last authenticated list and matching saved profiles.
//! The client engine also holds unsaved drafts and defaults. Never forecast from it.
use super::planner::{
    clamp_page, day_card, empty_card, horizon_header_and_filters, horizon_strip, matches_text, notes_card, pager_bar, schedule_row, Action,
    DaySummary, HorizonControls, RowDisplay, PAGE_SIZE,
};
use super::*;
use crate::remote_host::{lock, APP_SETTINGS};
use crate::web::calendar::WeekClock;
use chrono::{Days, FixedOffset, NaiveDateTime};
use serde::Deserialize;
use serde_json::Value;
use std::{collections::HashMap, sync::Arc, time::Duration};

#[derive(Deserialize)]
struct Restarts {
    auto_times: bool,
    restart_time: String,
    restarts_per_day: u32,
    manual_times: Vec<String>,
    restart_days: u8,
}

#[derive(Deserialize)]
struct ModList {
    mods: Vec<u64>,
    dev_mods: Vec<u64>,
    disabled_mods: Vec<u64>,
}

#[derive(Deserialize)]
struct Reminder {
    text: String,
    paused: bool,
    rcon: bool,
    days: u8,
    fixed_time: bool,
    time: String,
    minutes: u32,
}

pub(super) struct Profile {
    pub id: String,
    pub name: String,
    pub map: String,
    pub events: Option<Vec<events::EventRule>>,
    pub mods: Option<Vec<u64>>,
    pub public_map: bool,
    pub rates: [Option<f64>; 5],
    cluster: String,
    install: String,
    edit: bool,
    edit_shared: bool,
    edit_commands: bool,
    slots: Vec<(Action, u8, NaiveTime)>,
    notes: Vec<(Action, String)>,
    wipe: Option<NaiveDate>,
    override_expiry: Option<(i64, crate::config::DynamicProfile)>,
    pub(super) next_live_change: Option<DateTime<FixedOffset>>,
}

pub(super) struct Snapshot {
    pub scope: egui::Id,
    pub maps: Vec<Profile>,
    pub clock: Option<(NaiveDateTime, String)>,
    week: Option<WeekClock>,
    countdown: Option<u32>,
    shared: Option<bool>,
    skipped: usize,
}

fn public_mods(group: &Value) -> Option<Vec<u64>> {
    let mut list = ModList::deserialize(group).ok()?;
    list.mods
        .retain(|id| *id > 0 && !list.dev_mods.contains(id) && !list.disabled_mods.contains(id));
    Some(list.mods)
}

fn install_key(folder: &str) -> String {
    let trimmed = folder.trim().trim_end_matches(['/', '\\']);
    if trimmed.starts_with("\\\\") || trimmed.as_bytes().get(1) == Some(&b':') {
        trimmed.replace('/', "\\").to_ascii_lowercase()
    } else {
        trimmed.into()
    }
}

fn active_override(live: &Value) -> Option<(i64, crate::config::DynamicProfile)> {
    if live["dynamic_enabled"] != true {
        return None;
    }
    let until = live["dynamic_override_until"].as_i64()?;
    let override_id = live["dynamic_override_id"].as_str().unwrap_or_default();
    let override_name = live["dynamic_override"].as_str().unwrap_or_default();
    let profiles = Vec::<crate::config::DynamicProfile>::deserialize(&live["dynamic_profiles"]).ok()?;
    let matched = profiles.into_iter().find(|p| {
        if !override_id.is_empty() {
            p.id == override_id
        } else {
            !override_name.is_empty() && p.name == override_name
        }
    })?;
    Some((until, matched))
}

impl Profile {
    fn read_slots(&mut self, settings: &Value, schedule: &Value, shared: Option<bool>, global: &Value) {
        let rules = &settings["schedule"];
        if rules["restart_enabled"] == true {
            match Restarts::deserialize(rules) {
                Ok(r) if (r.auto_times && r.restarts_per_day <= 96) || (!r.auto_times && r.manual_times.len() <= 96) => {
                    let times = if r.auto_times {
                        NaiveTime::parse_from_str(&r.restart_time, "%H:%M")
                            .map(|time| schedule::spread(time, r.restarts_per_day))
                            .unwrap_or_default()
                    } else {
                        schedule::manual_times(&r.manual_times)
                    };
                    for time in times {
                        self.slots.push((Action::Restart, r.restart_days, NaiveTime::MIN + time));
                    }
                }
                _ => self
                    .notes
                    .push((Action::Restart, "Restart slots unavailable or too numerous.".into())),
            }
        }
        if let Some(hours) = rules["restart_every_hours"].as_u64().filter(|h| *h > 0) {
            let hours = hours.min(u64::from(TIMED_HOURS_MOST));
            self.notes
                .push((Action::Restart, format!("After {hours} h of uptime, timer unavailable")));
        }
        let backups = &settings["backups"];
        let settings_min = backups["settings_backup_minutes"].as_u64().map(|v| {
            v.clamp(
                u64::from(*crate::backup::SETTINGS_MINUTES.start()),
                u64::from(*crate::backup::SETTINGS_MINUTES.end()),
            )
        });
        let dino_min = rules["dino_wipe_minutes"]
            .as_u64()
            .map(|v| v.clamp(1, u64::from(schedule::DINO_WIPE_MOST)));
        let check_min = rules["update_check_minutes"].as_u64().map(|v| {
            if rules["auto_update"] == true && v > 0 {
                v.clamp(60, 1440)
            } else {
                10
            }
        });
        for (action, label, minutes, enabled) in [
            (
                Action::Backup,
                "World backup",
                schedule["backupMinutes"].as_u64().filter(|v| *v > 0),
                true,
            ),
            (Action::Backup, "Settings backup", settings_min, backups["settings_backup"] == true),
            (Action::Dinos, "Wild dinos", dino_min, rules["dino_wipe"] == true),
            (Action::Check, "Steam check", check_min, true),
        ] {
            if let Some(min) = minutes.filter(|v| enabled && *v > 0) {
                self.notes
                    .push((action, format!("{label}, configured every {min} min, next due unknown")));
            }
        }
        if settings["live_settings"]["dynamic_enabled"] == true {
            self.override_expiry = active_override(&settings["live_settings"]);
            if self.next_live_change.is_none() && self.override_expiry.is_none() {
                self.notes
                    .push((Action::Profile, "Live settings enabled, next transition unavailable".into()));
            }
        }
        let messages = &settings["messages"];
        if messages["pause_messages"] != false {
            return;
        }
        let source = match shared {
            Some(true) => global,
            Some(false) => &messages["messages"],
            None => return,
        };
        for (i, m) in source.as_array().into_iter().flatten().enumerate() {
            let Ok(m) = Reminder::deserialize(m) else { continue };
            if m.paused || m.text.trim().is_empty() || m.days & schedule::ALL_DAYS == 0 {
                continue;
            }
            let action = if m.rcon { Action::Command } else { Action::Message };
            if m.fixed_time {
                if let Ok(time) = NaiveTime::parse_from_str(m.time.trim(), "%H:%M") {
                    self.slots.push((action, m.days, time));
                }
            } else {
                self.notes.push((
                    action,
                    format!(
                        "#{}, every {} s on enabled days, next due unknown",
                        i + 1,
                        schedule::message_gap(m.minutes)
                    ),
                ));
            }
        }
    }
}

pub(super) fn snapshot(app: &App) -> Result<Snapshot, &'static str> {
    let link = app.client.as_ref().ok_or("Connect to the host first.")?;
    let view = lock(&link.session.view);
    let host = view
        .host_id
        .as_deref()
        .filter(|id| !id.is_empty())
        .ok_or("Waiting for the host identity.")?;
    if !view.machine.conn.is_live()
        || !view.has_operation("profiles")
        || view.machine.last_ok.is_none_or(|at| at.elapsed() > Duration::from_secs(60))
    {
        return Err("Waiting for a fresh, authorized host list.");
    }
    if view.schedule.version != Some(1) {
        return Err("This host does not report calendar access. Update the host to use the connected calendar and guide.");
    }
    let app_settings = view
        .settings
        .get(APP_SETTINGS)
        .filter(|_| view.has_operation("appSettings") && !view.app_refresh_pending && view.app_load_error.is_none())
        .map_or(&Value::Null, |data| &data["settings"]["app"]);
    let shared = app_settings["global_messages_enabled"]
        .as_bool()
        .filter(|enabled| !enabled || app_settings["global_messages"].is_array());
    let countdown = app_settings["restart_countdown"].as_u64().and_then(|n| u32::try_from(n).ok());
    let mut maps = Vec::new();
    let mut week = None;
    let mut scope = egui::Id::unique((
        "connected-schedule",
        host,
        Arc::as_ptr(&link.session.view) as usize,
        view.schedule.access_since,
    ));
    for s in &view.servers {
        let Some((revisions, grant)) = view.schedule.profiles.get(&s.id) else {
            continue;
        };
        let Some(saved) = view.settings.get(&s.id) else { continue };
        if !grant["canEdit"].is_boolean()
            || view.profile_load_errors.contains_key(&s.id)
            || !revisions.is_object()
            || saved["revisions"] != *revisions
            || !saved["settings"].is_object()
            || saved["hostId"].as_str() != Some(host)
            || saved["id"].as_str() != Some(s.id.as_str())
            || saved["map"].as_str() != Some(s.map.as_str())
        {
            continue;
        }
        if maps.is_empty() {
            week = WeekClock::deserialize(&grant["weekClock"])
                .ok()
                .filter(|table| view.schedule.clock.as_ref().is_some_and(|(now, _)| table.sample(*now).is_some()));
        }
        let settings = &saved["settings"];
        let rules = &settings["schedule"];
        let mut profile = Profile {
            id: s.id.clone(),
            name: s.name.clone(),
            map: s.map.clone(),
            cluster: settings["launch_and_map"]["cluster_id"].as_str().unwrap_or_default().to_string(),
            install: install_key(settings["identity_and_network"]["folder"].as_str().unwrap_or_default()),
            events: match rules["schedule_events"].as_bool() {
                Some(false) => Some(vec![]),
                Some(true) => Vec::deserialize(&rules["events"]).ok(),
                None => None,
            },
            mods: if let Some(ids) = grant.get("publicMods") {
                Vec::<u64>::deserialize(ids).ok().filter(|v| v.iter().all(|id| *id > 0))
            } else {
                public_mods(&settings["mods"])
            },
            public_map: grant.get("publicMap").is_none_or(|m| m.as_str() == Some(s.map.as_str())),
            rates: guide::RATES.map(|(_, key)| {
                grant["deliveredRates"][key]
                    .as_f64()
                    .filter(|rate| s.state == "running" && rate.is_finite() && *rate >= 0.)
            }),
            edit: view.has_operation("profileEdit") && grant["canEdit"] == true,
            edit_shared: view.has_operation("appSettingsEdit") && grant["canEditShared"] == true,
            edit_commands: grant["canEditCommands"] == true,
            slots: vec![],
            notes: vec![],
            wipe: grant["nextWipe"]
                .as_str()
                .and_then(|v| NaiveDate::parse_from_str(v, "%Y-%m-%d").ok()),
            override_expiry: None,
            next_live_change: grant["nextLiveChange"].as_i64().and_then(|ts| {
                let (now, _) = view.schedule.clock.as_ref()?;
                let week = week.as_ref()?;
                let at = week.at(ts)?;
                (at > week.sample(*now)? && at.date_naive() < now.date().checked_add_days(Days::new(7))?).then_some(at)
            }),
        };
        scope = scope.with((&s.id, &s.map, profile.edit, profile.edit_shared, profile.edit_commands));
        if let Some(left) = view.countdowns.get(&s.id) {
            profile.notes.push((
                Action::Restart,
                format!("Stop or restart countdown, {left} s remaining when sampled"),
            ));
        }
        profile.read_slots(settings, grant, shared, &app_settings["global_messages"]);
        maps.push(profile);
    }
    if maps.is_empty() {
        return Err("No authorized profiles have matching saved settings yet.");
    }
    Ok(Snapshot {
        scope,
        skipped: view.servers.len() - maps.len(),
        maps,
        clock: view.schedule.clock.clone(),
        week,
        countdown,
        shared,
    })
}

#[derive(Clone, Default)]
struct Filters {
    map: String,
    cluster: String,
    action: usize,
    day: Option<NaiveDate>,
    page: usize,
}

struct Entry {
    target: usize,
    action: Action,
    start: Option<DateTime<FixedOffset>>,
    at: Option<DateTime<FixedOffset>>,
    until: Option<NaiveDate>,
    detail: String,
    conflict: bool,
}

impl Snapshot {
    fn edit_denial(&self, profile: &Profile, action: Action) -> Option<&'static str> {
        if action == Action::Command && !profile.edit_commands {
            Some("Your host access cannot edit console commands.")
        } else if matches!(action, Action::Message | Action::Command) && self.shared == Some(true) {
            (!profile.edit_shared).then_some("Your host access cannot edit shared messages.")
        } else {
            (!profile.edit).then_some("Your host access is read-only for this profile.")
        }
    }

    fn may_edit(&self, profile: &Profile, action: Action) -> bool {
        self.edit_denial(profile, action).is_none()
    }

    fn entries(&self) -> Vec<Entry> {
        let mut rows = vec![];
        for (target, p) in self.maps.iter().enumerate() {
            let mut add = |action, start, at, detail| {
                rows.push(Entry {
                    target,
                    action,
                    start,
                    at,
                    until: None,
                    detail,
                    conflict: false,
                })
            };
            for (action, note) in &p.notes {
                add(*action, None, None, note.clone());
            }
            let Some((now, _)) = &self.clock else {
                for (action, mask, time) in &p.slots {
                    let days = ["Mon", "Tue", "Wed", "Thu", "Fri", "Sat", "Sun"]
                        .iter()
                        .enumerate()
                        .filter_map(|(day, name)| (mask & (1 << day) != 0).then_some(*name))
                        .collect::<Vec<_>>()
                        .join(", ");
                    if !days.is_empty() {
                        add(*action, None, None, format!("{days} at {} host time", time.format("%H:%M")));
                    }
                }
                continue;
            };
            // Older hosts return wall times without future offsets. Preserve their
            // dates and suppress offset labels instead of consulting the client zone.
            let week = self.week.as_ref();
            let sample = week.and_then(|w| w.sample(*now)).unwrap_or_else(|| now.and_utc().fixed_offset());
            let resolve = |wall: NaiveDateTime| match week {
                Some(w) => w.resolve(wall),
                None => Some(wall.and_utc().fixed_offset()),
            };
            let end_day = now.date().checked_add_days(Days::new(7)).unwrap_or(now.date());
            let mut restarts = std::collections::BTreeSet::new();
            for day in now.date().iter_days().take(7) {
                for &(action, mask, time) in &p.slots {
                    let Some(at) = resolve(day.and_time(time)) else { continue };
                    if !schedule::allowed(day.weekday(), mask) {
                        continue;
                    }
                    // Two slots may collapse to one instant in a spring gap.
                    // Distinct messages and commands still run independently.
                    if action == Action::Restart && !restarts.insert(at) {
                        continue;
                    }
                    if at <= sample {
                        continue;
                    }
                    let (start, detail) = if action == Action::Restart {
                        match self.countdown.map(schedule::round_countdown) {
                            None => (at, "Countdown unknown".into()),
                            Some(0) => (at, "No countdown".into()),
                            Some(n) => week.and_then(|w| w.at(at.timestamp() - i64::from(n) * 60)).map_or_else(
                                || (at, format!("Configured countdown {n} min")),
                                |begin| (begin, format!("Planned countdown from {}", begin.format("%a %d %H:%M %:z"))),
                            ),
                        }
                    } else if self.shared == Some(true) {
                        (at, "Shared, if running".into())
                    } else {
                        (at, "Server, if running".into())
                    };
                    add(action, Some(start.max(sample)), Some(at), detail);
                }
            }
            if let Some(at) = restarts.iter().copied().find(|at| *at > sample && Some(at.date_naive()) == p.wipe) {
                add(Action::Wipe, Some(at), Some(at), "Only if the scheduled restart runs".into());
            }
            if let Some(at) = p
                .next_live_change
                .filter(|t| p.override_expiry.as_ref().is_none_or(|(ts, _)| *ts != t.timestamp()))
            {
                add(Action::Profile, Some(at), Some(at), "Next planned live settings change".into());
            }
            if let Some((ts, ref profile)) = p.override_expiry {
                if let Some(expiry) = week.and_then(|w| w.at(ts)).filter(|at| *at > sample && at.date_naive() < end_day) {
                    let finished_by_expiry = profile.kind == crate::dynamic::KIND_ONE_OFF
                        && profile.delete_when_done
                        && !profile.paused
                        && profile.start_date.trim().len() == 10
                        && profile.end_date.trim().len() == 10
                        && NaiveDate::parse_from_str(profile.start_date.trim(), "%Y-%m-%d")
                            .ok()
                            .zip(NaiveTime::parse_from_str(profile.from.trim(), "%H:%M").ok())
                            .zip(
                                NaiveDate::parse_from_str(profile.end_date.trim(), "%Y-%m-%d")
                                    .ok()
                                    .zip(NaiveTime::parse_from_str(profile.to.trim(), "%H:%M").ok()),
                            )
                            .is_some_and(|((sd, st), (ed, et))| {
                                let start = sd.and_time(st);
                                let stop = ed.and_time(et);
                                stop > start && stop <= expiry.naive_local()
                            });
                    if !finished_by_expiry {
                        add(
                            Action::Profile,
                            Some(expiry),
                            Some(expiry),
                            "Temporary override expires, schedule resumes".into(),
                        );
                    }
                }
            }
            for (from, until, event) in planner::season_days(p.events.as_deref().unwrap_or_default(), now.date()) {
                let at = resolve(from.and_time(NaiveTime::MIN));
                rows.push(Entry {
                    target,
                    action: Action::Yearly,
                    start: at,
                    at,
                    until: Some(until),
                    detail: format!("{}, until {until}, applies on launch", event.name),
                    conflict: false,
                });
            }
        }
        rows.sort_by_key(|r| (r.at.is_none(), r.at, r.action != Action::Restart));
        #[derive(PartialEq, Eq, Hash)]
        enum InstallKey<'a> {
            Install(&'a str),
            Target(usize),
        }
        let mut order: Vec<usize> = (0..rows.len())
            .filter(|&i| rows[i].at.is_some() && matches!(rows[i].action, Action::Restart | Action::Command | Action::Message))
            .collect();
        order.sort_by_key(|&i| (rows[i].start.or(rows[i].at), rows[i].action != Action::Restart));
        let mut latest = HashMap::<InstallKey<'_>, usize>::new();
        for i in order {
            let Some(end) = rows[i].at else { continue };
            let (action, target_idx, start) = (rows[i].action, rows[i].target, rows[i].start.unwrap_or(end));
            let p = &self.maps[target_idx];
            let key = if !p.install.is_empty() {
                InstallKey::Install(&p.install)
            } else {
                InstallKey::Target(target_idx)
            };
            let previous = latest.get(&key).copied();
            if action == Action::Restart && previous.is_none_or(|j| rows[j].at.is_none_or(|at| at <= end)) {
                latest.insert(key, i);
            }
            if let Some(j) = previous.filter(|j| rows[*j].at.is_some_and(|at| at >= start)) {
                rows[i].conflict = true;
                rows[j].conflict = true;
            }
        }
        rows
    }
}

fn format_connected_time(
    at: Option<DateTime<FixedOffset>>,
    until: Option<NaiveDate>,
    group_date: Option<NaiveDate>,
    has_week: bool,
    has_clock: bool,
) -> (String, Option<String>, bool) {
    let Some(at) = at else {
        let label = if has_clock { "Pending" } else { "Recurring" };
        return (label.into(), None, true);
    };
    let time_fmt = if has_week { "%H:%M %:z" } else { "%H:%M" };
    let date_time_fmt = if has_week { "%d %b %H:%M %:z" } else { "%d %b %H:%M" };
    let primary = match group_date {
        Some(day) if at.date_naive() == day => at.format(time_fmt).to_string(),
        Some(_) => format!("From {}", at.format(date_time_fmt)),
        None => at.format(date_time_fmt).to_string(),
    };
    let secondary = until.map(|end| format!("until {}", end.format("%d %b")));
    (primary, secondary, false)
}

pub(super) fn show(app: &mut App, ui: &mut Ui, index: usize) {
    if app.tab == 3 {
        // Shares the existing per-host app-settings refresh and permissions.
        let _ = app.update_countdown_settings();
    }
    let saved = match snapshot(app) {
        Ok(data) => data,
        Err(why) => {
            card(ui, |ui| {
                card_title(ui, "Host calendar");
                banner(ui, WARN, why, None);
            });
            return;
        }
    };
    if app.tab == 4 {
        if saved.skipped > 0 {
            ui.colored_label(MUTED, "Only authorized profiles with current saved settings are included.");
        }
        ui.push_id(saved.scope, |ui| guide::render(app, ui, index, Some(&saved)));
        return;
    }
    let subtitle = saved
        .clock
        .as_ref()
        .map(|(now, zone)| format!("Host sample {}, {zone}, seven calendar days", now.format("%Y-%m-%d %H:%M")));
    let mut notices: Vec<(Option<egui::Color32>, &str)> = Vec::new();
    if saved.clock.is_some() {
        if saved.week.is_some() {
            notices.push((
                None,
                "Host offsets include daylight-saving changes. Actual times depend on uptime and overrides.",
            ));
        } else {
            notices.push((
                None,
                "Saved wall-clock times. Daylight-saving changes can skip or repeat times. Check the host for exact deadlines, overrides and overlap warnings.",
            ));
        }
    } else {
        notices.push((
            Some(WARN),
            "Host clock unavailable. Showing recurring rules without projected dates.",
        ));
    }
    if saved.skipped > 0 {
        notices.push((None, "Only authorized profiles with current saved settings are included."));
    }
    if saved.shared.is_none() {
        notices.push((
            None,
            "Message and command times are hidden until the host confirms whether it uses shared messages.",
        ));
    }
    let id = saved.scope.with("calendar-filters");
    let mut f = ui.ctx().data(|d| d.get_temp::<Filters>(id)).unwrap_or_default();
    let filter_before = (f.map.clone(), f.cluster.clone(), f.action, f.day);
    let today = saved.clock.as_ref().map(|(now, _)| now.date());
    let week_days: Vec<NaiveDate> = today.map(|t| t.iter_days().take(7).collect()).unwrap_or_default();
    if f.day.is_some_and(|day| !week_days.contains(&day)) {
        f.day = None;
    }
    let all_entries = saved.entries();
    let on_day = |row: &Entry, day: NaiveDate| {
        row.at
            .is_some_and(|t| t.date_naive() == day || (t.date_naive() < day && row.until.is_some_and(|end| day < end)))
    };
    let mut rows: Vec<&Entry> = Vec::new();
    let mut controls = HorizonControls {
        refresh: false,
        export: false,
    };
    card(ui, |ui| {
        controls = horizon_header_and_filters(
            ui,
            "Host calendar",
            subtitle.as_deref(),
            false,
            &notices,
            &mut f.map,
            &mut f.cluster,
            &mut f.action,
            &mut f.day,
            id.with("action"),
        );
        let (map, cluster) = (f.map.to_lowercase(), f.cluster.to_lowercase());
        rows = all_entries
            .iter()
            .filter(|row| {
                let p = &saved.maps[row.target];
                (f.action == 0 || f.action == row.action as usize) && matches_text(&p.name, &p.map, &p.cluster, &map, &cluster)
            })
            .collect();
        if let Some(today_date) = today {
            let any_wipe = rows.iter().any(|r| r.action == Action::Wipe);
            let summaries: Vec<DaySummary> = week_days
                .iter()
                .map(|&d| {
                    let mut count = 0;
                    let mut has_wipe = false;
                    for r in &rows {
                        if on_day(r, d) {
                            count += 1;
                            has_wipe |= r.action == Action::Wipe;
                        }
                    }
                    DaySummary {
                        date: d,
                        count,
                        has_wipe,
                        is_today: d == today_date,
                    }
                })
                .collect();
            horizon_strip(ui, &mut f.day, rows.len(), any_wipe, &summaries);
        } else {
            f.day = None;
        }
        ui.add_space(2.0);
        ui.add(
            egui::Label::new(
                RichText::new("Use Edit on any authorized row to open its schedule.")
                    .size(scale::SMALL)
                    .color(MUTED),
            )
            .wrap(),
        );
    });
    if controls.export {
        app.tab = 4;
    }
    if (f.map.as_str(), f.cluster.as_str(), f.action, f.day)
        != (filter_before.0.as_str(), filter_before.1.as_str(), filter_before.2, filter_before.3)
    {
        f.page = 0;
    }
    if let Some(day) = f.day {
        rows.retain(|row| on_day(row, day));
    }
    let has_filters = !f.map.is_empty() || !f.cluster.is_empty() || f.action != 0 || f.day.is_some();
    f.page = clamp_page(f.page, rows.len(), PAGE_SIZE);
    pager_bar(ui, "connected-pager-top", &mut f.page, rows.len(), PAGE_SIZE);
    let mut open: Option<(String, Action)> = None;
    let has_week = saved.week.is_some();
    let has_clock = saved.clock.is_some();
    if rows.is_empty() {
        if empty_card(ui, "No entries in this view.", false, has_filters) {
            f.map.clear();
            f.cluster.clear();
            f.action = 0;
            f.day = None;
            f.page = 0;
        }
    } else {
        let page_start = f.page * PAGE_SIZE;
        let page_rows: Vec<(usize, &Entry)> = rows.iter().copied().enumerate().skip(page_start).take(PAGE_SIZE).collect();
        let render_entries =
            |ui: &mut Ui, group_date: Option<NaiveDate>, items: &[(usize, &Entry)], open: &mut Option<(String, Action)>| {
                for &(row_idx, row) in items {
                    let p = &saved.maps[row.target];
                    let (primary, secondary, muted_time) = format_connected_time(row.at, row.until, group_date, has_week, has_clock);
                    let display = RowDisplay {
                        id_salt: row_idx,
                        primary_time: &primary,
                        secondary_time: secondary.as_deref(),
                        muted_time,
                        action: row.action,
                        server: &p.name,
                        map: &p.map,
                        cluster: &p.cluster,
                        detail: &row.detail,
                        conflict: row
                            .conflict
                            .then_some("Overlaps a restart on this installation. Execution order and downtime are uncertain."),
                        edit_denial: saved.edit_denial(p, row.action),
                    };
                    if schedule_row(ui, &display) {
                        *open = Some((p.id.clone(), row.action));
                    }
                }
            };
        if let Some(selected_day) = f.day {
            let has_wipe = page_rows.iter().any(|(_, r)| r.action == Action::Wipe);
            day_card(ui, selected_day, today, page_rows.len(), has_wipe, |ui| {
                render_entries(ui, Some(selected_day), &page_rows, &mut open);
            });
        } else {
            let mut cursor = 0;
            while cursor < page_rows.len() {
                let group_date = page_rows[cursor].1.at.map(|dt| dt.date_naive());
                let mut end = cursor + 1;
                while end < page_rows.len() && page_rows[end].1.at.map(|dt| dt.date_naive()) == group_date {
                    end += 1;
                }
                let slice = &page_rows[cursor..end];
                let has_wipe = slice.iter().any(|(_, r)| r.action == Action::Wipe);
                match group_date {
                    Some(date) => {
                        day_card(ui, date, today, slice.len(), has_wipe, |ui| {
                            render_entries(ui, Some(date), slice, &mut open);
                        });
                    }
                    None => {
                        let (title, sub) = if has_clock {
                            (
                                "Pending and recurring notes",
                                Some("Rules without a fixed timestamp in the seven-day horizon."),
                            )
                        } else {
                            ("Recurring rules", None)
                        };
                        notes_card(ui, title, sub, slice.len(), has_wipe, |ui| {
                            render_entries(ui, None, slice, &mut open);
                        });
                    }
                }
                cursor = end;
            }
        }
    }
    pager_bar(ui, "connected-pager-bottom", &mut f.page, rows.len(), PAGE_SIZE);
    if let Some((profile_id, action)) = open {
        let fresh = snapshot(app).is_ok_and(|new| {
            new.scope == saved.scope
                && new.shared == saved.shared
                && new.maps.iter().any(|other| other.id == profile_id && new.may_edit(other, action))
        });
        // Resolve only the navigation index from the live client mirror.
        let index = app.engine.config().servers.iter().position(|s| s.endpoint == profile_id);
        if let Some(index) = index.filter(|_| fresh) {
            app.open_server_at(index, Some(action.editor()));
        } else {
            app.engine.toast("Host access changed. Refresh the calendar.");
        }
    }
    ui.ctx().data_mut(|d| d.insert_temp(id, f));
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use crate::remote_host::{Conn, ScheduleFeed};
    use serde_json::json;

    pub(in crate::ui::schedule) fn setup() -> App {
        let (app, _commands) = crate::ui::client::live_host(&["profiles", "profileEdit", "appSettings"], json!({}));
        let shared = app.client.as_ref().unwrap().session.view.clone();
        let mut view = lock(&shared);
        let saved = view.settings.get_mut("one").unwrap();
        saved["hostId"] = json!("stub-host");
        saved["id"] = json!("one");
        saved["map"] = json!("TheIsland_WP");
        saved["settings"]["schedule"] = json!({
            "restart_enabled":true, "auto_times":false,"restart_days":127,"restart_time":"02:00","restarts_per_day":1,
            "manual_times":["03:15"], "schedule_events":true, "events":events::defaults()
        });
        saved["settings"]["mods"] = json!({"mods":[1,2,3],"dev_mods":[2],"disabled_mods":[3]});
        let revisions = saved["revisions"].clone();
        view.schedule = ScheduleFeed::from_list(&json!({
            "hostTimeUtc":"2026-12-31T15:00:00Z", "utcOffsetSeconds":36000,"zoneName":"Australia/Brisbane",
            "scheduleVersion":1, "profiles":[{"id":"one","revisions":revisions}],
            "schedules":{"one":{"canEdit":false,"nextWipe":"2027-01-01","deliveredRates":{"XPMultiplier":2.5,"TamingSpeedMultiplier":-8.0}}}
        }));
        app
    }

    #[test]
    fn connected_uses_host_dates_and_saved_fields_without_local_fallback() {
        let app = setup();
        app.engine.config().servers[0].mods = vec![42];
        let saved = snapshot(&app).unwrap();
        assert_eq!(saved.maps.len(), 1);
        assert_eq!(saved.maps[0].rates, [Some(2.5), None, None, None, None]);
        assert_eq!(saved.maps[0].mods, Some(vec![1]));
        assert!(!saved.may_edit(&saved.maps[0], Action::Restart));
        let entries = saved.entries();
        let wipe = entries.iter().find(|e| e.action == Action::Wipe).unwrap();
        assert_eq!(wipe.at.unwrap().format("%Y-%m-%d %H:%M").to_string(), "2027-01-01 03:15");
        assert_eq!(entries.iter().filter(|e| e.action == Action::Restart).count(), 7);
        assert!(entries
            .iter()
            .any(|e| e.action == Action::Yearly && e.detail.contains("Winter Wonderland")));
        let shared = &app.client.as_ref().unwrap().session.view;
        lock(shared).schedule.clock = None;
        let untimed = snapshot(&app).unwrap().entries();
        assert!(untimed.iter().all(|r| r.at.is_none()));
        assert!(untimed.iter().any(|r| r.detail.contains("03:15")));
    }

    #[test]
    fn an_armed_wipe_uses_the_next_restart_after_a_missed_slot() {
        let mut saved = snapshot(&setup()).unwrap();
        let day = NaiveDate::from_ymd_opt(2027, 1, 1).unwrap();
        saved.clock = Some((day.and_hms_opt(8, 0, 0).unwrap(), "Test".into()));
        saved.maps[0].wipe = Some(day);
        saved.maps[0].slots = [2, 14]
            .map(|hour| (Action::Restart, 127, NaiveTime::from_hms_opt(hour, 0, 0).unwrap()))
            .to_vec();
        let rows = saved.entries();
        let wipe = rows.iter().find(|r| r.action == Action::Wipe).unwrap();
        assert_eq!(wipe.at.unwrap().format("%Y-%m-%d %H:%M").to_string(), "2027-01-01 14:00");
    }

    #[test]
    fn host_transition_applies_to_countdown_and_wipe_and_never_replays_a_fold() {
        let app = setup();
        let mut saved = snapshot(&app).unwrap();
        let spring = NaiveDate::from_ymd_opt(2027, 3, 14).unwrap();
        let transition = spring.and_hms_opt(7, 0, 0).unwrap().and_utc().timestamp();
        saved.week = Some(serde_json::from_value(json!({"current":-18000,"periods":[[0,-18000],[transition,-14400]]})).unwrap());
        saved.clock = Some((spring.and_hms_opt(0, 15, 0).unwrap(), "Test".into()));
        saved.countdown = Some(62);
        saved.maps[0].slots = vec![(Action::Restart, 127, NaiveTime::from_hms_opt(2, 30, 0).unwrap())];
        saved.maps[0]
            .slots
            .push((Action::Restart, 127, NaiveTime::from_hms_opt(3, 30, 0).unwrap()));
        saved.maps[0].wipe = Some(spring);
        let rows = saved.entries();
        let restart = rows.iter().find(|r| r.action == Action::Restart).unwrap();
        assert_eq!(restart.at.unwrap().timestamp(), transition + 1800);
        assert_eq!(rows.iter().filter(|r| r.action == Action::Restart && r.at == restart.at).count(), 1);
        saved.maps[0].slots.pop();
        assert!(restart.detail.contains("01:30 -05:00"));
        assert_eq!(rows.iter().find(|r| r.action == Action::Wipe).unwrap().at, restart.at);

        let fall = NaiveDate::from_ymd_opt(2027, 11, 7).unwrap();
        let transition = fall.and_hms_opt(6, 0, 0).unwrap().and_utc().timestamp();
        saved.week = Some(serde_json::from_value(json!({"current":-18000,"periods":[[0,-14400],[transition,-18000]]})).unwrap());
        saved.clock = Some((fall.and_hms_opt(1, 5, 0).unwrap(), "Test".into()));
        saved.maps[0].slots[0].2 = NaiveTime::from_hms_opt(1, 30, 0).unwrap();
        saved.maps[0].wipe = Some(fall);
        assert!(!saved
            .entries()
            .iter()
            .any(|r| matches!(r.action, Action::Restart | Action::Wipe) && r.at.is_some_and(|at| at.date_naive() == fall)));
    }

    #[test]
    fn missing_or_revoked_calendar_read_never_reuses_saved_profiles() {
        let app = setup();
        let shared = &app.client.as_ref().unwrap().session.view;
        lock(shared).profile_load_errors.insert("one".into(), "failed".into());
        assert!(snapshot(&app).is_err());
        lock(shared).profile_load_errors.clear();
        lock(shared).settings.get_mut("one").unwrap()["hostId"] = json!("another-host");
        assert!(snapshot(&app).is_err());
        lock(shared).settings.get_mut("one").unwrap()["hostId"] = json!("stub-host");
        lock(shared).schedule.profiles.get_mut("one").unwrap().0 = json!({"schedule":"changed"});
        assert!(snapshot(&app).is_err());
        lock(shared).schedule = ScheduleFeed::from_list(&json!({"profiles":[{"id":"one"}]}));
        assert!(snapshot(&app).err().unwrap().contains("Update the host"));
        lock(shared).machine.conn = Conn::Denied("revoked".into());
        assert!(snapshot(&app).is_err());
    }

    #[test]
    fn connected_tabs_use_authorized_names_and_mask_addresses() {
        use crate::ui::tests::{draw_headless, TALL};
        let ctx = egui::Context::default();
        crate::ui::theme::apply(&ctx);
        let mut app = setup();
        app.page = Page::Schedule;
        for tab in [3, 4] {
            app.tab = tab;
            let frame = draw_headless(&ctx, TALL, vec![], &mut |ui| app.schedule_page(ui, 0));
            assert!(frame.text.contains("The Island"), "{}", frame.text);
            assert!(!frame.text.contains("Ragnarok") && !frame.text.contains("Include a public join address"));
        }
    }

    #[test]
    fn edit_denial_matches_may_edit_and_explains_each_restriction() {
        let mut saved = snapshot(&setup()).unwrap();
        let profile = &mut saved.maps[0];
        profile.edit = false;
        profile.edit_shared = false;
        profile.edit_commands = false;
        saved.shared = Some(true);
        assert!(saved
            .edit_denial(&saved.maps[0], Action::Restart)
            .is_some_and(|w| w.contains("read-only")));
        assert!(saved
            .edit_denial(&saved.maps[0], Action::Message)
            .is_some_and(|w| w.contains("shared messages")));
        assert!(saved
            .edit_denial(&saved.maps[0], Action::Command)
            .is_some_and(|w| w.contains("console commands")));
        assert!(!saved.may_edit(&saved.maps[0], Action::Restart));

        saved.maps[0].edit = true;
        assert!(saved.may_edit(&saved.maps[0], Action::Restart));
        assert!(saved.edit_denial(&saved.maps[0], Action::Restart).is_none());
        assert!(!saved.may_edit(&saved.maps[0], Action::Message));
        assert!(!saved.may_edit(&saved.maps[0], Action::Command));

        saved.maps[0].edit_shared = true;
        assert!(saved.may_edit(&saved.maps[0], Action::Message));
        assert!(!saved.may_edit(&saved.maps[0], Action::Command));

        saved.maps[0].edit_commands = true;
        assert!(saved.may_edit(&saved.maps[0], Action::Command));
    }

    #[test]
    fn connected_calendar_preserves_disabled_permissions_wipes_narrow_layout_and_clockless_rules() {
        use crate::ui::tests::{click_named, draw_headless, TALL};
        let ctx = egui::Context::default();
        crate::ui::theme::apply(&ctx);
        let mut app = setup();
        app.page = Page::Schedule;
        app.tab = 3;

        let readonly = draw_headless(&ctx, TALL, vec![], &mut |ui| show(&mut app, ui, 0));
        assert!(readonly.text.contains("Host calendar"), "{}", readonly.text);
        assert!(readonly.text.contains("Australia/Brisbane"), "{}", readonly.text);
        assert!(readonly.text.contains("All 7 days"), "{}", readonly.text);
        assert!(readonly.text.contains("World wipe"), "{}", readonly.text);
        assert!(
            readonly.named("Edit World wipe for The Island (unavailable)").is_some_and(|n| n.2),
            "read-only wipe Edit button must be disabled"
        );
        assert!(readonly.named("Edit World wipe for The Island").is_none());

        let narrow_size = egui::vec2(460.0, 900.0);
        let narrow = draw_headless(&ctx, narrow_size, vec![], &mut |ui| show(&mut app, ui, 0));
        assert!(narrow.text.contains("Host calendar"), "{}", narrow.text);
        for (role, name, _, rect) in &narrow.nodes {
            if *role == egui::accesskit::Role::Button {
                if let Some(r) = rect.filter(|_| !name.is_empty()) {
                    assert!(r.right() <= narrow_size.x + 2.0, "button {name:?} overflowed narrow width: {r:?}");
                }
            }
        }

        {
            let shared = &app.client.as_ref().unwrap().session.view;
            lock(shared).schedule.profiles.get_mut("one").unwrap().1["canEdit"] = json!(true);
        }
        let editable = draw_headless(&ctx, TALL, vec![], &mut |ui| show(&mut app, ui, 0));
        assert!(
            editable.named("Edit World wipe for The Island").is_some_and(|n| !n.2),
            "authorized wipe Edit button must be enabled"
        );
        click_named(&ctx, TALL, "Edit World wipe for The Island", &mut |ui| show(&mut app, ui, 0));
        assert!(
            app.page == Page::Schedule && app.tab == 1,
            "clicking Edit World wipe should open Wipes tab"
        );

        app.tab = 3;
        {
            let shared = &app.client.as_ref().unwrap().session.view;
            lock(shared).schedule.clock = None;
        }
        let clockless = draw_headless(&ctx, TALL, vec![], &mut |ui| show(&mut app, ui, 0));
        assert!(clockless.text.contains("Host clock unavailable"), "{}", clockless.text);
        assert!(clockless.text.contains("Recurring rules"), "{}", clockless.text);
        assert!(!clockless.text.contains("All 7 days"), "{}", clockless.text);
    }

    #[test]
    fn connected_calendar_detects_shared_install_conflicts_and_clamps_intervals() {
        let mut saved = snapshot(&setup()).unwrap();
        let day = NaiveDate::from_ymd_opt(2028, 2, 28).unwrap();
        saved.clock = Some((day.and_hms_opt(12, 0, 0).unwrap(), "UTC".into()));
        saved.week = Some(serde_json::from_value(json!({"current":0,"periods":[[0,0]]})).unwrap());
        saved.countdown = Some(15);
        saved.maps[0].install = install_key("C:/Shared/ASA/");
        saved.maps[0].wipe = Some(NaiveDate::from_ymd_opt(2028, 2, 29).unwrap());
        saved.maps[0].slots = vec![(Action::Restart, 127, NaiveTime::from_hms_opt(4, 0, 0).unwrap())];
        let sibling = Profile {
            id: "two".into(),
            name: "Sibling".into(),
            map: "ScorchedEarth_WP".into(),
            events: Some(vec![]),
            mods: Some(vec![]),
            public_map: true,
            rates: [None; 5],
            cluster: String::new(),
            install: install_key("c:\\shared\\asa"),
            edit: false,
            edit_shared: false,
            edit_commands: false,
            slots: vec![(Action::Restart, 127, NaiveTime::from_hms_opt(4, 10, 0).unwrap())],
            notes: vec![],
            wipe: None,
            override_expiry: None,
            next_live_change: None,
        };
        saved.maps.push(sibling);
        let rows = saved.entries();
        assert!(rows.iter().any(|r| r.target == 0 && r.action == Action::Restart && r.conflict));
        assert!(rows.iter().any(|r| r.target == 1 && r.action == Action::Restart && r.conflict));
        let wipe = rows.iter().find(|r| r.action == Action::Wipe).unwrap();
        assert_eq!(wipe.at.unwrap().format("%Y-%m-%d %H:%M").to_string(), "2028-02-29 04:00");

        // Clamped scheduler intervals: auto_update=false uses 10 min, uptime clamps at 24 h.
        let mut profile = Profile {
            id: "three".into(),
            name: "Rules".into(),
            map: "TheIsland_WP".into(),
            events: None,
            mods: None,
            public_map: true,
            rates: [None; 5],
            cluster: String::new(),
            install: String::new(),
            edit: false,
            edit_shared: false,
            edit_commands: false,
            slots: vec![],
            notes: vec![],
            wipe: None,
            override_expiry: None,
            next_live_change: None,
        };
        profile.read_slots(
            &json!({
                "schedule": {
                    "restart_enabled": false,
                    "restart_every_hours": 48,
                    "dino_wipe": true,
                    "dino_wipe_minutes": 0,
                    "auto_update": false,
                    "update_check_minutes": 180
                },
                "backups": {
                    "settings_backup": true,
                    "settings_backup_minutes": 1
                },
                "live_settings": { "dynamic_enabled": false },
                "messages": { "pause_messages": true }
            }),
            &json!({ "backupMinutes": 30 }),
            Some(false),
            &Value::Null,
        );
        assert!(profile.notes.iter().any(|(_, n)| n.contains("After 24 h of uptime")));
        assert!(profile
            .notes
            .iter()
            .any(|(_, n)| n.contains("Steam check, configured every 10 min")));
        assert!(profile
            .notes
            .iter()
            .any(|(_, n)| n.contains("Settings backup, configured every 5 min")));
        assert!(profile.notes.iter().any(|(_, n)| n.contains("Wild dinos, configured every 1 min")));
    }

    #[test]
    fn connected_override_expiry_uses_host_clock_and_skips_finished_one_off() {
        let mut saved = snapshot(&setup()).unwrap();
        let day = NaiveDate::from_ymd_opt(2027, 1, 9).unwrap();
        let sample = day.and_hms_opt(12, 0, 0).unwrap();
        let expiry_ts = day.and_hms_opt(13, 30, 0).unwrap().and_utc().timestamp();
        saved.clock = Some((sample, "UTC".into()));
        saved.week = Some(serde_json::from_value(json!({"current":0,"periods":[[0,0]]})).unwrap());
        saved.maps[0].override_expiry = Some((
            expiry_ts,
            crate::config::DynamicProfile {
                id: "ov-1".into(),
                name: "Weekend".into(),
                ..Default::default()
            },
        ));
        let rows = saved.entries();
        let expiry = rows
            .iter()
            .find(|r| r.action == Action::Profile && r.detail.contains("Temporary override expires"))
            .unwrap();
        assert_eq!(expiry.at.unwrap().format("%Y-%m-%d %H:%M").to_string(), "2027-01-09 13:30");

        // A one-off profile with delete_when_done that already ended before expiry does not emit expiry.
        saved.maps[0].override_expiry = Some((
            expiry_ts,
            crate::config::DynamicProfile {
                id: "ov-2".into(),
                name: "DoneOnce".into(),
                kind: crate::dynamic::KIND_ONE_OFF,
                delete_when_done: true,
                start_date: "2027-01-09".into(),
                end_date: "2027-01-09".into(),
                from: "10:00".into(),
                to: "11:00".into(),
                ..Default::default()
            },
        ));
        let rows = saved.entries();
        assert!(!rows
            .iter()
            .any(|r| r.action == Action::Profile && r.detail.contains("Temporary override expires")));
    }
}
