//! The game's yearly events and when each one runs.
use crate::config::Server;
use chrono::{Datelike, NaiveDate};
use serde::{Deserialize, Serialize};

#[derive(Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct EventRule {
    pub name: String,
    /// A mod ID for mod events, otherwise the name given to `-ActiveEvent`.
    pub code: String,
    pub is_mod: bool,
    pub scheduled: bool,
    pub start: (u32, u32),
    pub end: (u32, u32),
    /// Live settings profile to switch on while the event runs.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub profile_ids: Vec<String>,
    /// Legacy name; migrated to IDs in original list order.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub profile: String,
}

fn rule(name: &str, code: &str, is_mod: bool, start: (u32, u32), end: (u32, u32)) -> EventRule {
    EventRule {
        name: name.into(),
        code: code.into(),
        is_mod,
        scheduled: true,
        start,
        end,
        ..EventRule::default()
    }
}

pub fn defaults() -> Vec<EventRule> {
    vec![
        rule("Love Ascended", "927084", true, (2, 12), (2, 19)),
        rule("Eggcellent Adventure", "877745", true, (4, 16), (4, 30)),
        rule("Anniversary Event", "Birthday", false, (6, 5), (6, 17)),
        rule("Summer Bash", "927091", true, (7, 2), (7, 17)),
        rule("Fear Ascended", "877752", true, (10, 29), (11, 12)),
        rule("Turkey Trial", "927083", true, (11, 25), (12, 8)),
        rule("Winter Wonderland", "927090", true, (12, 19), (1, 5)),
    ]
}

impl EventRule {
    pub fn mod_id(&self) -> Option<u64> {
        if self.is_mod {
            self.code.trim().parse().ok()
        } else {
            None
        }
    }

    pub fn same_kind(&self, other: &Self) -> bool {
        self.is_mod == other.is_mod
            && if self.is_mod {
                self.mod_id().is_some_and(|id| Some(id) == other.mod_id())
            } else {
                self.code == other.code
            }
    }

    /// Days the event runs: from the start day up to, not including, the end day, measured in a leap year so 29 February is a real date.
    /// None for a date that doesn't exist.
    pub fn active_days(&self) -> Option<i64> {
        let start = NaiveDate::from_ymd_opt(2000, self.start.0, self.start.1)?;
        let end = NaiveDate::from_ymd_opt(2000, self.end.0, self.end.1)?;
        // An end before the start is in the next year, which is a whole year (366 days in 2000) later.
        let wrap = if self.end < self.start { 366 } else { 0 };
        Some((end - start).num_days() + wrap)
    }

    /// Runs from the start day up to, not including, the end day. Dates may wrap past new year.
    /// A date that doesn't exist, such as 31 February, never runs.
    pub fn active_on(&self, day: NaiveDate) -> bool {
        if self.active_days().is_none() {
            return false;
        }
        let today = (day.month(), day.day());
        if self.start <= self.end {
            today >= self.start && today < self.end
        } else {
            today >= self.start || today < self.end
        }
    }
}

/// The most days a month has in any year, 29 for February.
pub fn days_in_month(month: u32) -> u32 {
    (28..=31)
        .rev()
        .find(|day| NaiveDate::from_ymd_opt(2000, month, *day).is_some())
        .unwrap_or(31)
}

/// Takes another server's event dates. Each server keeps its own live settings profile, as the
/// profiles of one server mean nothing on another.
pub fn copy_schedule(source: &[EventRule], target: &mut Vec<EventRule>) {
    let copied = source.iter().map(|event| {
        let own = target.iter().find(|mine| mine.same_kind(event));
        EventRule {
            profile: own.map(|mine| mine.profile.clone()).unwrap_or_default(),
            profile_ids: own.map(|mine| mine.profile_ids.clone()).unwrap_or_default(),
            ..event.clone()
        }
    });
    let copied: Vec<EventRule> = copied.collect();
    *target = copied;
}

/// Events that are switched on and running on `day`.
pub fn running(server: &Server, day: NaiveDate) -> Vec<&EventRule> {
    if !server.schedule_events {
        return Vec::new();
    }
    server.events.iter().filter(|e| e.scheduled && e.active_on(day)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_events_length_leaves_out_the_end_day_and_can_cross_new_year() {
        let event = |start, end| EventRule {
            start,
            end,
            ..EventRule::default()
        };
        assert_eq!(event((2, 12), (2, 19)).active_days(), Some(7));
        assert_eq!(event((12, 19), (1, 5)).active_days(), Some(17));
        assert_eq!(event((2, 28), (3, 1)).active_days(), Some(2), "measured in a leap year");
        assert_eq!(event((2, 31), (3, 1)).active_days(), None);
    }

    #[test]
    fn an_impossible_date_never_runs() {
        let event = EventRule {
            start: (2, 31),
            end: (3, 5),
            ..EventRule::default()
        };
        assert!(!event.active_on(day(3, 1)));
        assert_eq!((days_in_month(2), days_in_month(4), days_in_month(12)), (29, 30, 31));
    }

    #[test]
    fn copying_the_schedule_keeps_each_servers_own_profile() {
        let mut source = defaults();
        source[0].start = (1, 1);
        source[0].profile = "theirs".into();
        let mut target = defaults();
        target[0].profile = "mine".into();
        copy_schedule(&source, &mut target);
        assert_eq!(target[0].start, (1, 1));
        assert_eq!(target[0].profile, "mine");
        assert_eq!(target[1].profile, "");
    }

    fn day(month: u32, date: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(2026, month, date).unwrap()
    }

    #[test]
    fn plain_range_ends_before_the_last_day() {
        let summer = &defaults()[3];
        assert!(summer.active_on(day(7, 2)));
        assert!(!summer.active_on(day(7, 17)));
    }

    #[test]
    fn range_can_cross_new_year() {
        let winter = defaults().pop().unwrap();
        assert!(winter.active_on(day(12, 25)));
        assert!(winter.active_on(day(1, 2)));
        assert!(!winter.active_on(day(6, 1)));
    }

    #[test]
    fn nothing_runs_until_scheduling_is_on() {
        let mut s = Server::default();
        s.events[3].scheduled = true;
        assert!(running(&s, day(7, 5)).is_empty());
        s.schedule_events = true;
        assert_eq!(running(&s, day(7, 5)).len(), 1);
    }
}
