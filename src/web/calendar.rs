//! Read-only schedule and public guide projection. Never serialize a profile, a
//! launch line, messages, custom labels or arbitrary dynamic settings.
use crate::{
    config::Server,
    dynamic,
    engine::{Engine, Live, State},
    events, schedule, supervise,
};
use chrono::{DateTime, Local, NaiveDate, TimeZone};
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
        let (_, offset) = self.periods.iter().rev().find(|(start, _)| *start <= utc)?;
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
            self.periods.iter().find_map(|&(_, offset)| {
                self.at(nominal - i64::from(offset))
                    .filter(|at| at.offset().local_minus_utc() == offset)
            })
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

fn forecast(s: &Server, now: DateTime<Local>, countdown: u32, live: Vec<(DateTime<Local>, &'static str)>) -> (Vec<Value>, bool) {
    let mut rows = live;
    let dense = s.restart_enabled
        && if s.auto_times {
            s.restarts_per_day > 96
        } else {
            s.manual_times.len() > 96
        };
    let end = now.date_naive() + chrono::Days::new(7);
    if s.restart_enabled && !dense {
        let mut at = now;
        let mut wipe = schedule::wipe_that_will_run(s.next_wipe.as_deref(), true, s.restart_days);
        while let Some(next) = supervise::next_restart(s, at, 0).filter(|d| *d > at && d.date_naive() < end) {
            let warning = schedule::countdown_start(next, countdown);
            if warning > now && warning < next {
                rows.push((warning, "Restart countdown"));
            }
            rows.push((next, "Scheduled restart if running"));
            if Some(next.date_naive()) == wipe {
                rows.push((next, "World wipe if restart runs"));
                wipe = None;
            }
            at = next;
        }
    }
    if s.dynamic_enabled {
        if let Some(at) = dynamic::next_change(s, now) {
            rows.push((at, "Next planned live settings change"));
        }
    }
    rows.retain(|(at, _)| *at >= now && at.date_naive() < end);
    rows.sort_by_key(|(at, _)| *at);
    let rows = rows
        .iter()
        .map(|(at, action)| json!({"at":at.format("%Y-%m-%d %H:%M %:z").to_string(),"action":action}))
        .collect();
    (rows, dense)
}

pub(super) fn preview(engine: &Arc<Engine>, index: usize, expected: &Server) -> Result<Value, String> {
    let now = Local::now();
    let tick = Instant::now();
    let (s, countdown, rates, timers) = {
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
        for (due, label) in [
            (state.next_backup, "Next planned world backup"),
            (
                state.next_settings_backup.filter(|_| s.settings_backup),
                "Next planned settings backup",
            ),
            (
                state.next_dino_wipe.filter(|_| running && s.dino_wipe),
                "Next planned wild dino wipe",
            ),
            (state.next_update_check, "Next Steam check"),
            (
                state
                    .timed_due
                    .filter(|(_, hours)| running && *hours == s.restart_every_hours && *hours > 0)
                    .map(|(due, _)| due),
                "Uptime restart if still running",
            ),
        ] {
            if let Some(due) = due {
                timers.push((now + due.saturating_duration_since(tick), label));
            }
        }
        let rates = RATES
            .into_iter()
            .filter_map(|(label, key)| delivered(Some(state), key).map(|value| json!({"label":label,"value":value})))
            .collect::<Vec<_>>();
        (s.clone(), config.restart_countdown, rates, timers)
    };
    let (rows, partial) = forecast(&s, now, countdown, timers);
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
}
