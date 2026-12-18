//! Next-run maths for restarts and messages. Day mask: Mon=1 .. Sun=64.
use chrono::{DateTime, Datelike, Days, Local, NaiveDate, NaiveDateTime, NaiveTime, TimeDelta, TimeZone, Timelike, Weekday};

pub const ALL_DAYS: u8 = 127;
const MIN_MESSAGE_SECONDS: u64 = 60;
const MAX_MESSAGE_SECONDS: u64 = 86399;

/// The wipe date, but only if a restart will really happen that day, because wipes run during one.
pub fn wipe_that_will_run(next_wipe: Option<&str>, restarts_on: bool, restart_days: u8) -> Option<NaiveDate> {
    let date = NaiveDate::parse_from_str(next_wipe?, "%Y-%m-%d").ok()?;
    (restarts_on && allowed(date.weekday(), restart_days)).then_some(date)
}

/// The restart-day bit for a wipe day, where wipe days count from Sunday and the bits from Monday.
pub fn wipe_day_bit(wipe_day: u8) -> u8 {
    1 << ((wipe_day % 7 + 6) % 7)
}

pub fn allowed(day: Weekday, mask: u8) -> bool {
    mask & (1 << day.num_days_from_monday()) != 0
}

/// A local date and time as a moment. A time the clock skips when it springs forward moves to the
/// same time an hour later, so the day isn't lost.
fn local_moment(at: NaiveDateTime) -> Option<DateTime<Local>> {
    Local
        .from_local_datetime(&at)
        .earliest()
        .or_else(|| Local.from_local_datetime(&(at + TimeDelta::hours(1))).earliest())
}

/// Next time `time` falls on an allowed day after `now`; `None` when no day is allowed.
pub fn next_fixed(now: DateTime<Local>, time: NaiveTime, mask: u8) -> Option<DateTime<Local>> {
    if mask & ALL_DAYS == 0 {
        return None;
    }
    (0..=7).find_map(|offset| {
        let date = now.date_naive().checked_add_days(Days::new(offset))?;
        let at = local_moment(date.and_time(time))?;
        (at > now && allowed(date.weekday(), mask)).then_some(at)
    })
}

/// Restart times as offsets from midnight, evenly spaced from `first`, sorted and without repeats.
pub fn spread(first: NaiveTime, per_day: u32) -> Vec<TimeDelta> {
    const DAY: i64 = 86400;
    // More than one a second means nothing, and a hand-edited count could otherwise loop for ages.
    let per_day = i64::from(per_day.clamp(1, DAY as u32));
    let start = (first - NaiveTime::MIN).num_seconds();
    // Times past midnight wrap round, so each one is checked against its real day.
    let mut times: Vec<TimeDelta> = (0..per_day)
        .map(|i| TimeDelta::seconds((start + DAY / per_day * i).rem_euclid(DAY)))
        .collect();
    times.sort();
    times.dedup();
    times
}

/// The intended restart time of the next countdown that can still begin, looking 30 days ahead.
pub fn next_restart_at(now: DateTime<Local>, times: &[TimeDelta], mask: u8, minutes: u32) -> Option<DateTime<Local>> {
    (0..30).find_map(|offset| {
        let date = now.date_naive().checked_add_days(Days::new(offset))?;
        if !allowed(date.weekday(), mask) {
            return None;
        }
        let midnight = date.and_time(NaiveTime::MIN);
        // The countdown is taken off the real moment of the restart, so a clock change during it
        // still has the restart land at the time set.
        times
            .iter()
            .filter_map(|time| local_moment(midnight + *time))
            .filter(|restart| countdown_start(*restart, minutes) > now)
            .min()
    })
}

/// Subtract from the real moment, so a clock change during the countdown doesn't shift the restart.
pub fn countdown_start(restart: DateTime<Local>, minutes: u32) -> DateTime<Local> {
    restart - TimeDelta::minutes(i64::from(round_countdown(minutes)))
}

#[cfg(test)]
fn next_countdown(now: DateTime<Local>, times: &[TimeDelta], mask: u8, minutes: u32) -> Option<DateTime<Local>> {
    next_restart_at(now, times, mask, minutes).map(|at| countdown_start(at, minutes))
}

/// Restart offsets typed by hand as `HH:MM`, skipping anything invalid.
pub fn manual_times(times: &[String]) -> Vec<TimeDelta> {
    let mut list: Vec<TimeDelta> = times
        .iter()
        .filter_map(|t| NaiveTime::parse_from_str(t.trim(), "%H:%M").ok())
        .map(|t| t - NaiveTime::MIN)
        .collect();
    list.sort();
    list.dedup();
    list
}

/// The largest wipe frequency allowed by the scheduler.
pub const WIPE_FREQUENCY_MOST: u32 = 365;

/// Next wipe date: `frequency` weeks or 28-day months ahead, then forward to the chosen day.
/// `day` counts from Sunday = 0.
pub fn next_wipe(today: NaiveDate, day: u8, frequency: u32, weeks: bool) -> NaiveDate {
    // Clamped, as a hand-edited settings file could otherwise overflow the date.
    let days = frequency.clamp(1, WIPE_FREQUENCY_MOST) * if weeks { 7 } else { 28 };
    let today_number = today.weekday().num_days_from_sunday();
    let shift = (u32::from(day % 7) + 7 - today_number) % 7;
    today + TimeDelta::days(i64::from(days + shift))
}

/// Countdown length as the server sees it: above 5 minutes it rounds down to a multiple of 5.
pub fn round_countdown(minutes: u32) -> u32 {
    if minutes > 5 {
        minutes / 5 * 5
    } else {
        minutes
    }
}

/// Seconds from the first countdown message to the second.
pub fn first_gap(minutes: u32) -> u32 {
    match minutes {
        0 | 1 => 10,
        2..=5 => 60,
        _ => 300,
    }
}

/// Seconds to the next countdown message, with `left` seconds remaining.
pub fn next_gap(left: u32) -> u32 {
    match left.div_ceil(60) {
        0 | 1 if left > 10 => 10,
        0 | 1 => 1,
        2..=5 => 60,
        _ => 300,
    }
}

/// The longest wild dino wipe interval, a week.
pub const DINO_WIPE_MOST: u32 = 10080;

/// The chat notice sent before a timed wild dino wipe.
pub const DINO_WIPE_NOTICE: &str = "A destruction of the dinosaurs is in progress you may encounter lags during execution be patient";

/// Split user-entered warning times on commas, semicolons or
/// spaces, whole numbers above 0 only, largest first, no repeats. Bad entries are dropped.
pub fn warning_marks(text: &str) -> Vec<u32> {
    let mut marks: Vec<u32> = text
        .split([',', ';', ' '])
        .filter_map(|part| part.trim().parse().ok())
        .filter(|m| *m > 0)
        .collect();
    marks.sort_unstable_by(|a, b| b.cmp(a));
    marks.dedup();
    marks
}

/// Seconds from `left` to the next custom warning, or `u32::MAX` when none is left.
pub fn next_warning(left: u32, marks: &[u32]) -> u32 {
    let next = marks.iter().map(|m| u64::from(*m) * 60).filter(|s| *s < u64::from(left)).max();
    next.map_or(u32::MAX, |s| left - s as u32)
}

/// Seconds between repeats of a timed message, held to the allowed range.
pub fn message_gap(minutes: u32) -> u64 {
    (u64::from(minutes) * 60).clamp(MIN_MESSAGE_SECONDS, MAX_MESSAGE_SECONDS)
}

/// The next send time for a timed message. With no valid day or time it waits ten years.
pub fn next_message(now: DateTime<Local>, minutes: u32, fixed: Option<&str>, mask: u8) -> DateTime<Local> {
    let never = now + TimeDelta::days(3650);
    match fixed {
        Some(text) => NaiveTime::parse_from_str(text.trim(), "%H:%M")
            .ok()
            .and_then(|time| next_fixed(now, time, mask))
            .unwrap_or(never),
        None if mask & ALL_DAYS == 0 => never,
        None => {
            let next = now + TimeDelta::seconds(message_gap(minutes) as i64);
            next.with_second(0).and_then(|t| t.with_nanosecond(0)).unwrap_or(next)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_wipe_only_counts_if_a_restart_happens_that_day() {
        let thursday = Some("2026-11-05");
        assert!(wipe_that_will_run(thursday, true, wipe_day_bit(4)).is_some());
        assert!(wipe_that_will_run(thursday, false, wipe_day_bit(4)).is_none());
        assert!(wipe_that_will_run(thursday, true, wipe_day_bit(5)).is_none());
        assert!(wipe_that_will_run(None, true, wipe_day_bit(4)).is_none());
    }

    #[test]
    fn wipe_days_map_onto_restart_days() {
        assert!(allowed(Weekday::Sun, wipe_day_bit(0)));
        assert!(allowed(Weekday::Mon, wipe_day_bit(1)));
        assert!(allowed(Weekday::Thu, wipe_day_bit(4)));
        assert!(!allowed(Weekday::Fri, wipe_day_bit(4)));
    }

    #[test]
    fn no_days_means_never() {
        let t = NaiveTime::from_hms_opt(4, 0, 0).unwrap();
        assert!(next_fixed(Local::now(), t, 0).is_none());
    }

    #[test]
    fn next_is_in_the_future_on_an_allowed_day() {
        let t = NaiveTime::from_hms_opt(4, 0, 0).unwrap();
        let now = Local::now();
        let mask = 1 << now.weekday().num_days_from_monday();
        let next = next_fixed(now, t, mask).unwrap();
        assert!(next > now);
        assert!(allowed(next.weekday(), mask));
    }

    #[test]
    fn countdown_rules() {
        assert_eq!(round_countdown(17), 15);
        assert_eq!(round_countdown(4), 4);
        assert_eq!(first_gap(15), 300);
        assert_eq!(first_gap(5), 60);
        assert_eq!(first_gap(1), 10);
        assert_eq!(next_gap(900), 300);
        assert_eq!(next_gap(300), 60);
        assert_eq!(next_gap(60), 10);
        assert_eq!(next_gap(10), 1);
        assert_eq!(spread(NaiveTime::MIN, 4).len(), 4);
    }

    #[test]
    fn countdown_starts_early_so_the_restart_is_on_time() {
        let now = Local.with_ymd_and_hms(2026, 11, 4, 3, 0, 0).unwrap();
        let times = spread(NaiveTime::from_hms_opt(4, 0, 0).unwrap(), 1);
        let start = next_countdown(now, &times, ALL_DAYS, 15).unwrap();
        assert_eq!(start, Local.with_ymd_and_hms(2026, 11, 4, 3, 45, 0).unwrap());
        assert!(next_countdown(now, &times, 0, 15).is_none());
    }

    #[test]
    fn a_restart_lands_on_time_when_the_clock_changes_during_its_countdown() {
        // Every clock change in this PC's own zone; with none there is nothing to check.
        for n in 0..=365u64 {
            let date = NaiveDate::from_ymd_opt(2026, 1, 1).unwrap().checked_add_days(Days::new(n)).unwrap();
            let Some(change) = (1..24).find(|h| {
                let at = |hour| {
                    Local
                        .from_local_datetime(&date.and_hms_opt(hour, 0, 0).unwrap())
                        .earliest()
                        .map(|t| t.offset().local_minus_utc())
                };
                at(*h - 1).is_some() && at(*h) != at(*h - 1)
            }) else {
                continue;
            };
            let restart = NaiveTime::from_hms_opt(change, 30, 0).unwrap();
            let before = Local
                .from_local_datetime(&date.pred_opt().unwrap().and_hms_opt(12, 0, 0).unwrap())
                .earliest()
                .unwrap();
            let start = next_countdown(before, &[restart - NaiveTime::MIN], ALL_DAYS, 90).unwrap();
            let lands = local_moment(date.and_time(restart)).unwrap();
            assert_eq!(
                lands - start,
                TimeDelta::minutes(90),
                "the countdown is 90 real minutes before the restart"
            );
        }
    }

    #[test]
    fn wipe_dates_land_on_the_chosen_day() {
        let wednesday = NaiveDate::from_ymd_opt(2026, 11, 4).unwrap();
        let next = next_wipe(wednesday, 4, 2, true);
        assert_eq!(next, NaiveDate::from_ymd_opt(2026, 11, 19).unwrap());
        assert_eq!(next.weekday(), Weekday::Thu);
        assert_eq!(next_wipe(wednesday, 3, 1, false), wednesday + TimeDelta::days(28));
    }

    #[test]
    fn hand_edited_numbers_cannot_overflow_or_loop() {
        assert_eq!(wipe_day_bit(255), wipe_day_bit(255 % 7));
        assert_eq!(wipe_day_bit(7), wipe_day_bit(0));
        assert_eq!(spread(NaiveTime::MIN, u32::MAX).len(), 86_400);
        assert_eq!(spread(NaiveTime::MIN, 0).len(), 1);
    }

    #[test]
    fn typed_message_times_may_have_spaces() {
        let now = Local.with_ymd_and_hms(2026, 11, 4, 10, 0, 30).unwrap();
        assert_eq!(
            next_message(now, 5, Some(" 12:00 "), ALL_DAYS),
            Local.with_ymd_and_hms(2026, 11, 4, 12, 0, 0).unwrap()
        );
    }

    #[test]
    fn a_time_the_clock_skips_still_happens_that_day() {
        // Looks for a spring forward day in this PC's own zone. With no clock changes there is nothing to check.
        let gap = (1..=365u64).find_map(|n| {
            let date = NaiveDate::from_ymd_opt(2026, 1, 1)?.checked_add_days(Days::new(n))?;
            let missing = (0..24).find_map(|h| {
                NaiveTime::from_hms_opt(h, 30, 0).filter(|t| Local.from_local_datetime(&date.and_time(*t)).earliest().is_none())
            })?;
            Some((date, missing))
        });
        let Some((date, time)) = gap else { return };
        let before = Local
            .from_local_datetime(&date.pred_opt().unwrap().and_hms_opt(12, 0, 0).unwrap())
            .earliest()
            .unwrap();
        let next = next_fixed(before, time, ALL_DAYS).unwrap();
        assert_eq!(next.date_naive(), date, "the skipped day still gets its run");
        let counted = next_countdown(before, &[time - NaiveTime::MIN], ALL_DAYS, 0).unwrap();
        assert_eq!(counted.date_naive(), date);
    }

    #[test]
    fn hand_typed_times_are_cleaned_up() {
        let times = manual_times(&["04:00".into(), "bad".into(), " 01:30".into(), "04:00".into()]);
        assert_eq!(times, [TimeDelta::minutes(90), TimeDelta::minutes(240)]);
    }

    #[test]
    fn warning_times_are_read_like_the_original() {
        assert_eq!(warning_marks("60,30;10 5, 1"), [60, 30, 10, 5, 1]);
        assert_eq!(warning_marks("1, 5,x,0,-3,5,10"), [10, 5, 1]);
        assert!(warning_marks("").is_empty() && warning_marks("abc, 0").is_empty());
    }

    #[test]
    fn custom_warnings_replace_the_standard_steps() {
        let marks = warning_marks("10,5,1");
        // A 15 minute countdown says 15, then waits for 10, 5 and 1 minutes left.
        assert_eq!(next_warning(900, &marks), 300);
        assert_eq!(next_warning(600, &marks), 300);
        assert_eq!(next_warning(300, &marks), 240);
        assert_eq!(next_warning(60, &marks), u32::MAX);
        assert_eq!(next_warning(900, &[]), u32::MAX);
    }

    #[test]
    fn message_timing() {
        let now = Local.with_ymd_and_hms(2026, 11, 4, 10, 0, 30).unwrap();
        assert_eq!(message_gap(0), 60);
        assert_eq!(message_gap(100_000), 86399);
        assert_eq!(
            next_message(now, 5, None, ALL_DAYS),
            Local.with_ymd_and_hms(2026, 11, 4, 10, 5, 0).unwrap()
        );
        assert_eq!(
            next_message(now, 5, Some("12:00"), ALL_DAYS),
            Local.with_ymd_and_hms(2026, 11, 4, 12, 0, 0).unwrap()
        );
        assert!(next_message(now, 5, None, 0) > now + TimeDelta::days(3000));
    }
}
