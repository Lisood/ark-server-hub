//! Read-only schedule and public guide projection. Never serialize a profile, a
//! launch line, messages, custom labels or arbitrary dynamic settings.
use crate::{
    backup,
    config::Server,
    dynamic,
    engine::{Engine, Live, State},
    events, schedule, supervise,
};
use chrono::{DateTime, Local, NaiveDate, TimeDelta, TimeZone};
use serde_json::{json, Value};
use std::{sync::Arc, time::Instant};

pub(crate) const RATES: [(&str, &str); 5] = [
    ("XP", "XPMultiplier"),
    ("Harvest", "HarvestAmountMultiplier"),
    ("Taming", "TamingSpeedMultiplier"),
    ("Maturation", "BabyMatureSpeedMultiplier"),
    ("Hatching", "EggHatchSpeedMultiplier"),
];

pub(crate) fn delivered(live: Option<&Live>, key: &str) -> Option<f64> {
    let live = live.filter(|l| l.state == State::Running && l.dynamic_delivery.confirmed())?;
    dynamic::setting_value(live.dynamic_delivery.published()?, key)?
        .parse::<f64>()
        .ok()
        .filter(|v| v.is_finite() && *v >= 0.)
}

/// Calendar dates only. A connected desktop cannot interpret another zone's
/// midnight using Local, particularly across a daylight-saving transition.
pub(crate) fn season_days(rules: &[events::EventRule], today: NaiveDate) -> Vec<(NaiveDate, NaiveDate, &events::EventRule)> {
    let mut out: Vec<(NaiveDate, NaiveDate, &events::EventRule)> = Vec::new();
    for day in today.iter_days().take(7) {
        let mut built_in = false;
        for rule in rules.iter().filter(|e| e.scheduled && e.active_on(day)) {
            if rule.is_mod {
                if rule.mod_id().is_none() {
                    continue;
                }
            } else if std::mem::replace(&mut built_in, true) || !crate::launch::valid_event_code(rule.code.trim()) {
                continue;
            }
            if out.iter().any(|&(_, until, prior)| until > day && std::ptr::eq(prior, rule)) {
                continue;
            }
            // A higher-priority built-in event can interrupt this one. Mods run together.
            let Some(end) = day.iter_days().take(368).find(|d| {
                !rule.active_on(*d)
                    || (!rule.is_mod
                        && rules
                            .iter()
                            .find(|other| other.scheduled && !other.is_mod && other.active_on(*d))
                            .is_none_or(|other| !std::ptr::eq(other, rule)))
            }) else {
                continue;
            };
            out.push((day, end, rule));
        }
    }
    out
}

/// A small UTC offset table for the connected seven-day view. The host owns
/// the time zone, including any changes after the sample. Anchor at midnight
/// so unchanged grants remain identical across profile polls.
#[derive(serde::Serialize, serde::Deserialize)]
pub(crate) struct WeekClock {
    current: i32,
    periods: Vec<(i64, i32)>,
}

impl WeekClock {
    pub(crate) fn host(now: DateTime<Local>) -> Option<Self> {
        Self::build(now.date_naive(), now.offset().local_minus_utc(), |ts| {
            Some(Local.timestamp_opt(ts, 0).single()?.offset().local_minus_utc())
        })
    }

    fn build(day: NaiveDate, current: i32, offset: impl Fn(i64) -> Option<i32>) -> Option<Self> {
        let base = day.and_time(chrono::NaiveTime::MIN).and_utc().timestamp();
        let mut start = base - 2 * 86400;
        let mut last = offset(start)?;
        let mut periods = vec![(start, last)];
        for end in (start + 21600..=base + 9 * 86400).step_by(21600) {
            let next = offset(end)?;
            if next != last {
                // Find the transition to the second, including non-hour shifts.
                let mut high = end;
                while high - start > 1 {
                    let mid = start + (high - start) / 2;
                    if offset(mid)? == last {
                        start = mid;
                    } else {
                        high = mid;
                    }
                }
                periods.push((high, next));
                last = next;
            }
            start = end;
        }
        Some(Self { current, periods })
    }
}

#[cfg(any(feature = "desktop", test))]
impl WeekClock {
    pub(crate) fn at(&self, utc: i64) -> Option<DateTime<chrono::FixedOffset>> {
        let (_, offset) = self
            .periods
            .iter()
            .filter(|(start, _)| *start <= utc)
            .max_by_key(|(start, _)| *start)?;
        chrono::FixedOffset::east_opt(*offset)?.timestamp_opt(utc, 0).single()
    }

    pub(crate) fn sample(&self, wall: chrono::NaiveDateTime) -> Option<DateTime<chrono::FixedOffset>> {
        let at = self.at(wall.and_utc().timestamp() - i64::from(self.current))?;
        (at.offset().local_minus_utc() == self.current).then_some(at)
    }

    /// Match schedule::local_moment. In a fold use the first occurrence.
    /// In a spring gap retry exactly one wall-clock hour later.
    pub(crate) fn resolve(&self, wall: chrono::NaiveDateTime) -> Option<DateTime<chrono::FixedOffset>> {
        [0, 3600].into_iter().find_map(|retry| {
            let nominal = wall.and_utc().timestamp() + retry;
            self.periods
                .iter()
                .filter_map(|&(_, offset)| {
                    self.at(nominal - i64::from(offset))
                        .filter(|at| at.offset().local_minus_utc() == offset)
                })
                .min_by_key(|at| at.timestamp())
        })
    }
}

pub(crate) fn public_mods(s: &Server) -> Vec<u64> {
    let (ids, dev) = crate::launch::applied_mods(&crate::launch::split_args(&crate::launch::arguments(s)));
    ids.into_iter()
        .filter(|id| *id > 0 && !dev.contains(id) && !s.dev_mods.contains(id))
        .collect()
}

pub(crate) fn public_map(s: &Server) -> Option<&str> {
    let map = &s.map;
    (s.safe_map_name()
        && map.len() <= 96
        && map.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
        && ![&s.rcon_password, &s.server_password, &s.webhook_url, &s.multihome_ip]
            .iter()
            .any(|secret| !secret.is_empty() && map.to_ascii_lowercase().contains(&secret.to_ascii_lowercase()))
        && !map.split(|c: char| !c.is_ascii_hexdigit()).any(|word| word.len() >= 24)
        && !map.split(|c: char| !c.is_ascii_digit()).any(|word| word.len() >= 15))
    .then_some(map.as_str())
}

pub(crate) fn public_event<'a>(known: &'a [events::EventRule], rule: &events::EventRule) -> &'a str {
    known
        .iter()
        .find(|other| other.same_kind(rule))
        .map_or("Seasonal event", |other| other.name.as_str())
}

fn public_events(s: &Server, today: NaiveDate) -> Vec<Value> {
    if !s.schedule_events {
        return vec![];
    }
    let known = events::defaults();
    season_days(&s.events, today)
        .into_iter()
        .map(|(from, until, rule)| {
            let label = public_event(&known, rule);
            json!({"event":label,"from":from.to_string(),"until":until.to_string()})
        })
        .collect()
}

#[derive(Default)]
struct RestartLive {
    fixed: Option<DateTime<Local>>,
    waiting: Option<DateTime<Local>>,
    started: Option<DateTime<Local>>,
    handled: Option<i64>,
}

fn dense_restarts(s: &Server) -> bool {
    s.restart_enabled
        && if s.auto_times {
            s.restarts_per_day > 96
        } else {
            s.manual_times.len() > 96
        }
}

fn install_key(folder: &str) -> String {
    let trimmed = folder.trim().trim_end_matches(['/', '\\']);
    if cfg!(windows) || trimmed.starts_with("\\\\") || trimmed.as_bytes().get(1) == Some(&b':') {
        trimmed.replace('/', "\\").to_ascii_lowercase()
    } else {
        trimmed.into()
    }
}

fn restart_live(s: &Server, state: &Live, now: DateTime<Local>, tick: Instant, saved_handled: Option<i64>) -> RestartLive {
    let running = state.state == State::Running;
    RestartLive {
        fixed: if dense_restarts(s) {
            None
        } else {
            supervise::restart_forecast(s, Some(state), now, 0).map(|(due, _)| due)
        },
        waiting: state.scheduled_restart_due.filter(|_| state.restart_wanted.is_some()),
        started: state.started.filter(|_| running).map(|t| now - tick.saturating_duration_since(t)),
        handled: state.restart_handled.map(|due| due.timestamp()).max(saved_handled),
    }
}

struct RestartWindow {
    warning: DateTime<Local>,
    start: DateTime<Local>,
    due: DateTime<Local>,
    waiting: bool,
}

fn restart_windows(s: &Server, live: &RestartLive, now: DateTime<Local>, countdown: u32, end: NaiveDate) -> (Vec<RestartWindow>, bool) {
    let dense = dense_restarts(s);
    if !s.restart_enabled || dense {
        return (Vec::new(), dense);
    }
    let mut windows = Vec::new();
    if let Some(due) = live.waiting.filter(|d| (*d).max(now).date_naive() < end) {
        let clamped = due.max(now);
        windows.push(RestartWindow {
            warning: now,
            start: now,
            due: clamped,
            waiting: true,
        });
    }
    let mut next = live.fixed.or_else(|| supervise::next_restart(s, now, 0));
    let handled = live.handled.filter(|t| *t < now.timestamp() + 86_400);
    while let Some(due) = next.filter(|d| d.date_naive() < end) {
        let warning = schedule::countdown_start(due, countdown);
        if due >= now
            && live.waiting != Some(due)
            && handled.is_none_or(|done| due.timestamp() > done)
            && live.started.is_none_or(|began| began <= warning)
        {
            windows.push(RestartWindow {
                warning,
                start: warning.max(now),
                due,
                waiting: false,
            });
        }
        let cursor = due.max(now);
        next = supervise::next_restart(s, cursor, 0).filter(|d| *d > cursor);
    }
    (windows, false)
}

fn active_override_expiry(s: &Server, now: DateTime<Local>, end: NaiveDate) -> Option<DateTime<Local>> {
    let profile = dynamic::override_profile(s, now)?;
    let expiry = s
        .dynamic_override_until
        .and_then(|ts| Local.timestamp_opt(ts, 0).single())
        .filter(|at| *at > now && at.date_naive() < end)?;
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

fn forecast(
    s: &Server,
    now: DateTime<Local>,
    countdown: u32,
    restart: &RestartLive,
    sibling_restarts: &[(DateTime<Local>, DateTime<Local>)],
    live: Vec<(DateTime<Local>, &'static str)>,
) -> (Vec<Value>, bool) {
    let mut rows: Vec<(DateTime<Local>, &'static str, bool)> = live.into_iter().map(|(at, action)| (at, action, false)).collect();
    let end = now.date_naive() + chrono::Days::new(7);
    let (windows, dense) = restart_windows(s, restart, now, countdown, end);
    let mut wipe = schedule::wipe_that_will_run(s.next_wipe.as_deref(), s.restart_enabled, s.restart_days);
    for RestartWindow {
        warning,
        start,
        due,
        waiting,
    } in windows
    {
        let overlaps = sibling_restarts
            .iter()
            .any(|&(other_start, other_end)| start <= other_end && other_start <= due);
        if waiting {
            rows.push((due, "Scheduled restart waiting for its turn", overlaps));
        } else {
            if warning > now && warning < due {
                rows.push((warning, "Restart countdown", overlaps));
            }
            rows.push((due, "Scheduled restart if running", overlaps));
        }
        if Some(due.date_naive()) == wipe {
            rows.push((due, "World wipe if restart runs", false));
            wipe = None;
        }
    }
    if s.dynamic_enabled {
        let expiry = active_override_expiry(s, now, end);
        if let Some(at) = expiry {
            rows.push((at, "Temporary override expires", false));
        }
        let mut at = now;
        let mut emitted = 0usize;
        while emitted < 256 {
            let Some(next) = dynamic::next_change(s, at).filter(|t| *t > at && t.date_naive() < end) else {
                break;
            };
            if expiry != Some(next) {
                rows.push((next, "Next planned live settings change", false));
            }
            at = next;
            emitted += 1;
        }
    }
    rows.retain(|(at, _, _)| *at >= now && at.date_naive() < end);
    rows.sort_by_key(|(at, _, _)| *at);
    let rows = rows
        .iter()
        .map(|(at, action, conflict)| {
            let mut item = json!({"at":at.format("%Y-%m-%d %H:%M %:z").to_string(),"action":action});
            if *conflict {
                item["conflict"] = json!(true);
            }
            item
        })
        .collect();
    (rows, dense)
}

pub(super) fn preview(engine: &Arc<Engine>, index: usize, expected: &Server) -> Result<Value, String> {
    let now = Local::now();
    let tick = Instant::now();
    let end = now.date_naive() + chrono::Days::new(7);
    let (s, countdown, rates, timers, restart, sibling_restarts) = {
        let config = engine.config();
        let live = engine.live();
        let s = config
            .servers
            .get(index)
            .filter(|s| s.endpoint == expected.endpoint && s.map == expected.map && s.folder == expected.folder)
            .ok_or("The server changed. Refresh the list.")?;
        let state = live.get(index).ok_or("The server state is unavailable.")?;
        let mut timers = Vec::new();
        let running = state.state == State::Running;
        let settings_cap = TimeDelta::minutes(i64::from(
            s.settings_backup_minutes
                .clamp(*backup::SETTINGS_MINUTES.start(), *backup::SETTINGS_MINUTES.end()),
        ));
        let dino_cap = TimeDelta::minutes(i64::from(s.dino_wipe_minutes.clamp(1, schedule::DINO_WIPE_MOST)));
        let update_due = state
            .next_update_check
            .or_else(|| state.last_update_check.map(|t| t + supervise::update_check_wait(s)));
        let timed_hours = s.restart_every_hours.min(supervise::TIMED_HOURS_MOST);
        for (due, label, cap) in [
            (state.next_backup.filter(|_| running), "Next planned world backup", None),
            (
                state.next_settings_backup.filter(|_| s.settings_backup),
                "Next planned settings backup",
                Some(settings_cap),
            ),
            (
                state.next_dino_wipe.filter(|_| running && s.dino_wipe),
                "Next planned wild dino wipe",
                Some(dino_cap),
            ),
            (update_due, "Next Steam check", None),
            (
                state
                    .timed_due
                    .filter(|(_, hours)| running && s.restart_every_hours > 0 && *hours == timed_hours)
                    .map(|(due, _)| due),
                "Uptime restart if still running",
                None,
            ),
        ] {
            if let Some(due) = due {
                let projected = now + due.saturating_duration_since(tick);
                let projected = cap.map_or(projected, |limit| projected.min(now + limit));
                timers.push((projected, label));
            }
        }
        let restart = restart_live(s, state, now, tick, config.restarts_handled.get(&s.endpoint).copied());
        let my_install = install_key(&s.folder);
        let mut sibling_restarts = Vec::new();
        if !my_install.is_empty() {
            for (other_index, other) in config.servers.iter().enumerate() {
                if other_index == index || other.hide_from_status || install_key(&other.folder) != my_install {
                    continue;
                }
                let Some(other_state) = live.get(other_index) else {
                    continue;
                };
                let other_live = restart_live(other, other_state, now, tick, config.restarts_handled.get(&other.endpoint).copied());
                let (windows, _) = restart_windows(other, &other_live, now, config.restart_countdown, end);
                sibling_restarts.extend(windows.into_iter().map(|window| (window.start, window.due)));
            }
        }
        let rates = RATES
            .into_iter()
            .filter_map(|(label, key)| delivered(Some(state), key).map(|value| json!({"label":label,"value":value})))
            .collect::<Vec<_>>();
        (s.clone(), config.restart_countdown, rates, timers, restart, sibling_restarts)
    };
    let (rows, partial) = forecast(&s, now, countdown, &restart, &sibling_restarts, timers);
    let mods = public_mods(&s).into_iter().map(|id| id.to_string()).collect::<Vec<_>>();
    Ok(json!({
        "map":public_map(&s),"hostTime":now.format("%Y-%m-%d %H:%M %:z").to_string(),
        "events":public_events(&s,now.date_naive()),"mods":mods,"rates":rates,"calendar":rows,"partial":partial,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_offsets_resolve_gaps_folds_and_countdowns_in_real_time() {
        let day = NaiveDate::from_ymd_opt(2027, 3, 14).unwrap();
        let change = day.and_hms_opt(7, 0, 0).unwrap().and_utc().timestamp();
        let table = WeekClock::build(day, -18000, |t| Some(if t < change { -18000 } else { -14400 })).unwrap();
        let restored: WeekClock = serde_json::from_value(json!(&table)).unwrap();
        let due = restored.resolve(day.and_hms_opt(2, 30, 0).unwrap()).unwrap();
        assert_eq!(due.format("%H:%M %:z").to_string(), "03:30 -04:00");
        let start = restored.at(due.timestamp() - 3600).unwrap();
        assert_eq!(start.format("%H:%M %:z").to_string(), "01:30 -05:00");

        let day = NaiveDate::from_ymd_opt(2027, 11, 7).unwrap();
        let change = day.and_hms_opt(6, 0, 0).unwrap().and_utc().timestamp();
        let table = WeekClock::build(day, -18000, |t| Some(if t < change { -14400 } else { -18000 })).unwrap();
        let due = table.resolve(day.and_hms_opt(1, 30, 0).unwrap()).unwrap();
        assert_eq!(due.timestamp(), change - 1800);
        assert!(due < table.sample(day.and_hms_opt(1, 10, 0).unwrap()).unwrap());
    }

    #[test]
    fn public_events_hide_operator_names_and_handle_new_year() {
        let today = NaiveDate::from_ymd_opt(2026, 12, 31).unwrap();
        let mut s = Server {
            schedule_events: true,
            events: events::defaults(),
            map: "TheIsland_WP".into(),
            ..Default::default()
        };
        for item in &mut s.events {
            item.name = "private webhook".into();
        }
        let rows = public_events(&s, today);
        assert_eq!(
            rows,
            vec![json!({"event":"Winter Wonderland","from":"2026-12-31","until":"2027-01-05"})]
        );
        assert_eq!(public_map(&s), Some("TheIsland_WP"));
        s.rcon_password = ["Ice", "Brick"].concat();
        s.map = "icebrick_WP".into();
        assert_eq!(public_map(&s), None);
        s.map = "C:/private".into();
        assert_eq!(public_map(&s), None);
    }

    #[test]
    fn calendar_never_serializes_host_secrets_or_message_bodies() {
        let mut s = Server {
            endpoint: "internal-profile".into(),
            map: "TheIsland_WP".into(),
            rcon_password: "private-secret".into(),
            mods: vec![11, 22],
            dev_mods: vec![22],
            ..Default::default()
        };
        s.messages.push(crate::config::Message {
            text: "do not include".into(),
            ..Default::default()
        });
        let engine = Engine::new(
            crate::config::Config {
                servers: vec![s.clone()],
                no_save: true,
                ..Default::default()
            },
            false,
        );
        let data = preview(&engine, 0, &s).unwrap();
        assert_eq!(data["mods"], json!(["11"]));
        for secret in ["private-secret", "internal-profile", "do not include"] {
            assert!(!data.to_string().contains(secret));
        }
        s.endpoint = "different".into();
        assert!(preview(&engine, 0, &s).is_err());
    }

    #[test]
    fn handled_or_fresh_slot_moves_wipe_to_next_remaining_restart_and_never_spills_day() {
        let day = NaiveDate::from_ymd_opt(2028, 2, 29).unwrap();
        let now = Local.with_ymd_and_hms(2028, 2, 29, 1, 55, 0).earliest().unwrap();
        let s = Server {
            restart_enabled: true,
            auto_times: false,
            restart_days: schedule::ALL_DAYS,
            manual_times: vec!["02:00".into(), "14:00".into()],
            next_wipe: Some(day.to_string()),
            ..Default::default()
        };
        let two_am = Local.with_ymd_and_hms(2028, 2, 29, 2, 0, 0).earliest().unwrap();
        let fresh = RestartLive {
            started: Some(Local.with_ymd_and_hms(2028, 2, 29, 1, 52, 0).earliest().unwrap()),
            ..Default::default()
        };
        let (rows, partial) = forecast(&s, now, 10, &fresh, &[], vec![]);
        assert!(!partial);
        let wipe = rows.iter().find(|r| r["action"] == "World wipe if restart runs").unwrap();
        assert!(wipe["at"].as_str().unwrap().starts_with("2028-02-29 14:00"), "{wipe}");
        assert!(!rows.iter().any(|r| r["at"].as_str().unwrap().starts_with("2028-02-29 02:00")));

        let handled = RestartLive {
            handled: Some(two_am.timestamp()),
            ..Default::default()
        };
        let (rows, _) = forecast(&s, now, 10, &handled, &[], vec![]);
        let wipe = rows.iter().find(|r| r["action"] == "World wipe if restart runs").unwrap();
        assert!(wipe["at"].as_str().unwrap().starts_with("2028-02-29 14:00"), "{wipe}");

        // If the only remaining slot on wipe day is handled, no wipe is projected on the next day.
        let both_handled = RestartLive {
            handled: Some(Local.with_ymd_and_hms(2028, 2, 29, 14, 0, 0).earliest().unwrap().timestamp()),
            ..Default::default()
        };
        let (rows, _) = forecast(&s, now, 10, &both_handled, &[], vec![]);
        assert!(!rows.iter().any(|r| r["action"] == "World wipe if restart runs"));
    }

    #[test]
    fn shared_install_conflict_flags_overlap_without_leaking_siblings_or_hidden_profiles() {
        let base = Server {
            endpoint: "alpha".into(),
            map: "TheIsland_WP".into(),
            folder: "C:/Servers/Shared/".into(),
            restart_enabled: true,
            auto_times: false,
            restart_days: schedule::ALL_DAYS,
            manual_times: vec!["04:00".into()],
            ..Default::default()
        };
        let visible_sibling = Server {
            endpoint: "secret-sibling-id".into(),
            name: "Secret Sibling Name".into(),
            map: "Ragnarok_WP".into(),
            folder: "c:\\servers\\shared".into(),
            manual_times: vec!["04:05".into()],
            ..base.clone()
        };
        let hidden_sibling = Server {
            endpoint: "hidden-sibling".into(),
            name: "Hidden Sibling".into(),
            hide_from_status: true,
            manual_times: vec!["04:05".into()],
            ..base.clone()
        };
        let engine = Engine::new(
            crate::config::Config {
                servers: vec![base.clone(), visible_sibling],
                restart_countdown: 10,
                no_save: true,
                ..Default::default()
            },
            false,
        );
        let data = preview(&engine, 0, &base).unwrap();
        let text = data.to_string();
        assert!(!text.contains("Secret Sibling") && !text.contains("secret-sibling-id") && !text.contains("Ragnarok_WP"));
        assert!(data["calendar"]
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row["action"] == "Scheduled restart if running" && row["conflict"] == true));
        // Preview must remain read-only and never schedule extra jobs or timers.
        assert!(engine.live()[0].restart_wanted.is_none());
        assert!(engine.live()[0].next_restart.is_none());

        let hidden_engine = Engine::new(
            crate::config::Config {
                servers: vec![base.clone(), hidden_sibling],
                restart_countdown: 10,
                no_save: true,
                ..Default::default()
            },
            false,
        );
        let hidden_data = preview(&hidden_engine, 0, &base).unwrap();
        assert!(!hidden_data["calendar"]
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row["conflict"] == true));
    }

    #[test]
    fn live_settings_transitions_omit_finished_override_and_hide_profile_names() {
        let now = Local.with_ymd_and_hms(2027, 1, 9, 12, 0, 0).earliest().unwrap();
        let timed = crate::config::DynamicProfile {
            name: "SecretTimed".into(),
            days: schedule::ALL_DAYS,
            from: "11:00".into(),
            to: "14:59".into(),
            ..Default::default()
        };
        let boost = crate::config::DynamicProfile {
            name: "SecretBoost".into(),
            days: 0,
            ..Default::default()
        };
        let s = Server {
            dynamic_enabled: true,
            dynamic_profiles: vec![timed, boost],
            dynamic_override: "SecretBoost".into(),
            dynamic_override_until: Some((now + TimeDelta::seconds(1817)).timestamp()),
            ..Default::default()
        };
        for second in [10, 40] {
            let boundary = dynamic::next_change(&s, now + TimeDelta::seconds(second)).unwrap();
            assert_eq!(boundary.timestamp(), s.dynamic_override_until.unwrap());
            assert_eq!(dynamic::next_change(&s, boundary), Some(now + TimeDelta::hours(3)));
        }
        let (rows, _) = forecast(&s, now, 10, &RestartLive::default(), &[], vec![]);
        let text = json!(&rows).to_string();
        assert!(!text.contains("SecretTimed") && !text.contains("SecretBoost"));
        assert!(rows.iter().any(|r| r["action"] == "Temporary override expires"));
        assert!(rows.iter().any(|r| r["action"] == "Next planned live settings change"));

        // A finished delete-when-done one-off override is no longer in force.
        let finished = crate::config::DynamicProfile {
            name: "DoneOnce".into(),
            kind: dynamic::KIND_ONE_OFF,
            delete_when_done: true,
            start_date: "2027-01-09".into(),
            end_date: "2027-01-09".into(),
            from: "10:00".into(),
            to: "11:00".into(),
            ..Default::default()
        };
        let expired_override = Server {
            dynamic_enabled: true,
            dynamic_profiles: vec![finished],
            dynamic_override: "DoneOnce".into(),
            dynamic_override_until: Some((now + TimeDelta::hours(2)).timestamp()),
            ..Default::default()
        };
        let (rows, _) = forecast(&expired_override, now, 10, &RestartLive::default(), &[], vec![]);
        assert!(!rows.iter().any(|r| r["action"] == "Temporary override expires"));
    }

    #[test]
    fn week_clock_handles_half_hour_dst_and_unsorted_periods() {
        let day = NaiveDate::from_ymd_opt(2027, 10, 3).unwrap();
        let change = day.and_hms_opt(15, 30, 0).unwrap().and_utc().timestamp() - 86400;
        let table = WeekClock::build(day, 37800, |t| Some(if t < change { 37800 } else { 39600 })).unwrap();
        let gap = table.resolve(day.and_hms_opt(2, 15, 0).unwrap()).unwrap();
        assert_eq!(gap.format("%H:%M %:z").to_string(), "03:15 +11:00");

        let fall = NaiveDate::from_ymd_opt(2027, 11, 7).unwrap();
        let change = fall.and_hms_opt(6, 0, 0).unwrap().and_utc().timestamp();
        let reversed: WeekClock = serde_json::from_value(json!({
            "current": -14400,
            "periods": [[change, -18000], [0, -14400]]
        }))
        .unwrap();
        // Even with reversed period order, resolve must pick the first occurrence in the fold.
        let due = reversed.resolve(fall.and_hms_opt(1, 30, 0).unwrap()).unwrap();
        assert_eq!(due.timestamp(), change - 1800);
        assert!(due > reversed.sample(fall.and_hms_opt(1, 10, 0).unwrap()).unwrap());
        assert_eq!(reversed.at(change + 1800).unwrap().format("%H:%M %:z").to_string(), "01:30 -05:00");
    }
}
