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

/// The year the usual dates were announced for. ARK moves most events a little every year.
/// Dates: https://ark.wiki.gg/wiki/Event_calendar. Community Crunch 511 has the anniversary's extended end, and
/// Community Crunch 536 the winter end.
pub const DATES_YEAR: i32 = 2026;

pub fn defaults() -> Vec<EventRule> {
    vec![
        rule("Love Ascended", "927084", true, (2, 12), (2, 19)),
        rule("Eggcellent Adventure", "877745", true, (4, 1), (4, 15)),
        rule("Anniversary Event", "Birthday", false, (6, 2), (6, 18)),
        rule("Summer Bash", "927091", true, (7, 17), (8, 5)),
        rule("Fear Ascended", "877752", true, (10, 28), (11, 11)),
        rule("Turkey Trial", "927083", true, (11, 25), (12, 1)),
        rule("Winter Wonderland", "927090", true, (12, 22), (1, 11)),
    ]
}

type MonthDay = (u32, u32);

/// The dates versions before Beta 6 filled in, which were those of 2025.
const EARLIER_DATES: [(&str, MonthDay, MonthDay); 6] = [
    ("877745", (4, 16), (4, 30)),
    ("Birthday", (6, 5), (6, 17)),
    ("927091", (7, 2), (7, 17)),
    ("877752", (10, 29), (11, 12)),
    ("927083", (11, 25), (12, 8)),
    ("927090", (12, 19), (1, 5)),
];

/// Gives the events still on an earlier version's own dates the current ones. Dates the owner changed stay, and so
/// does everything else about each event. Returns whether anything changed.
pub fn refresh_dates(events: &mut [EventRule]) -> bool {
    let usual = defaults();
    let mut changed = false;
    for event in events {
        let earlier = EARLIER_DATES
            .iter()
            .any(|(code, start, end)| event.code.trim() == *code && (event.start, event.end) == (*start, *end));
        if let Some(now) = usual.iter().find(|now| earlier && now.same_kind(event)) {
            (event.start, event.end) = (now.start, now.end);
            changed = true;
        }
    }
    changed
}

/// Whether any event has this version's own dates where those of an earlier version differ. A host that runs an
/// earlier one has none.
pub fn has_current_dates(events: &[EventRule]) -> bool {
    let moved = |code: &str| EARLIER_DATES.iter().any(|(earlier, ..)| *earlier == code);
    defaults().iter().filter(|now| moved(&now.code)).any(|now| {
        events
            .iter()
            .any(|event| now.same_kind(event) && (event.start, event.end) == (now.start, now.end))
    })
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
        assert!(summer.active_on(day(7, 17)));
        assert!(!summer.active_on(day(8, 5)));
    }

    #[test]
    fn only_events_still_on_the_earlier_dates_are_moved() {
        // As saved by the versions that shipped the 2025 dates.
        let saved = [
            ("Love Ascended", "927084", true, (2, 12), (2, 19)),
            ("Eggcellent Adventure", "877745", true, (4, 16), (4, 30)),
            ("Anniversary Event", "Birthday", false, (6, 5), (6, 17)),
            ("Summer Bash", "927091", true, (7, 2), (7, 17)),
            ("Fear Ascended", "877752", true, (10, 29), (11, 12)),
            ("Turkey Trial", "927083", true, (11, 25), (12, 8)),
            ("Winter Wonderland", "927090", true, (12, 19), (1, 5)),
        ];
        let mut events: Vec<_> = saved.iter().map(|&(n, c, m, s, e)| rule(n, c, m, s, e)).collect();
        assert!(refresh_dates(&mut events));
        assert!(events == defaults());
        assert!(!refresh_dates(&mut events), "a second pass changes nothing");

        let mut events: Vec<_> = saved.iter().map(|&(n, c, m, s, e)| rule(n, c, m, s, e)).collect();
        events[1].end = (5, 1);
        events[3].scheduled = false;
        events[3].name = "Our summer".into();
        events[3].profile_ids = vec!["rates".into()];
        events[6].code = "123".into();
        assert!(refresh_dates(&mut events));
        assert_eq!(
            (events[1].start, events[1].end),
            ((4, 16), (5, 1)),
            "an end the owner moved keeps its start"
        );
        assert_eq!((events[3].start, events[3].end), ((7, 17), (8, 5)));
        assert!(!events[3].scheduled && events[3].name == "Our summer" && events[3].profile_ids == ["rates"]);
        assert_eq!(
            (events[6].start, events[6].end),
            ((12, 19), (1, 5)),
            "another mod's event isn't ours to move"
        );
    }

    #[test]
    fn an_event_running_today_follows_the_current_dates_over_new_year() {
        let mut winter = vec![rule("Winter Wonderland", "927090", true, (12, 19), (1, 5))];
        assert!(winter[0].active_on(day(12, 24)) && winter[0].active_on(day(12, 20)));
        refresh_dates(&mut winter);
        assert!(winter[0].active_on(day(12, 24)), "an event on now stays on");
        assert!(!winter[0].active_on(day(12, 20)));
        assert!(winter[0].active_on(day(1, 10)) && !winter[0].active_on(day(1, 11)));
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
        assert!(running(&s, day(7, 20)).is_empty());
        s.schedule_events = true;
        assert_eq!(running(&s, day(7, 20)).len(), 1);
    }
}
