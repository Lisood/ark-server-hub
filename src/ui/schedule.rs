//! Everything that happens by itself: restarts, messages, wipes and yearly events.
mod connected;
mod guide;
mod planner;

use super::dialogs::Dialog;
use super::theme::*;
use super::{put_back, App, Page};
use crate::config::{Message, Server};
use crate::events;
use crate::schedule;
use crate::supervise::{
    clock_text, restart_forecast, STARTUP_TIMEOUT_CHOICES, TIMED_HOURS_MOST, UPDATE_CHECK_CHOICES, UPDATE_WARN_CHOICES,
};
use chrono::{DateTime, Datelike, Local, NaiveDate, NaiveTime, TimeDelta};
use eframe::egui::{self, RichText, Ui};

const WIPE_DAYS: [&str; 7] = ["Sunday", "Monday", "Tuesday", "Wednesday", "Thursday", "Friday", "Saturday"];
const MONTHS: [&str; 12] = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];

/// The copies whose question is about more than their name.
pub(super) const RESTART_SCHEDULE: &str = "Restart schedule";
pub(super) const WIPE_SCHEDULE: &str = "Wipe schedule";

/// Said for a connected PC whose app settings aren't in, or can't be read from here.
const COUNTDOWNS_THERE: &str = "The countdowns can't be shown here. Find them in App settings on that PC.";

fn copy_wipe_schedule(source: &Server, target: &mut Server) {
    target.wipe_day = source.wipe_day;
    target.wipe_weeks = source.wipe_weeks;
    target.wipe_frequency = source.wipe_frequency;
    // One set for that date already keeps it. Any other may have been wiped for it.
    if target.next_wipe != source.next_wipe {
        target.next_wipe.clone_from(&source.next_wipe);
        target.skip_due_wipe(Local::now().date_naive());
    }
    if target.next_wipe.is_some() {
        target.restart_days |= schedule::wipe_day_bit(target.wipe_day) | wipe_date(target).map_or(0, day_bit);
    }
}

fn wipe_units(count: u32) -> (&'static str, &'static str) {
    if count == 1 {
        ("week", "month")
    } else {
        ("weeks", "months")
    }
}

fn wipe_date(server: &Server) -> Option<NaiveDate> {
    server
        .next_wipe
        .as_deref()
        .and_then(|date| NaiveDate::parse_from_str(date, "%Y-%m-%d").ok())
}

pub(super) fn day_bit(date: NaiveDate) -> u8 {
    1 << date.weekday().num_days_from_monday()
}

/// Whether the server's next wipe has a scheduled restart to run in, from `now` on.
fn wipe_runs(server: &Server, now: DateTime<Local>, countdown: u32) -> Option<NaiveDate> {
    let date = schedule::wipe_that_will_run(server.next_wipe.as_deref(), server.restart_enabled, server.restart_days)?;
    let times = restart_offsets(server);
    let today = now.date_naive();
    let cutoff = (now + TimeDelta::minutes(i64::from(schedule::round_countdown(countdown)))).date_naive();
    let left = if date < today {
        false
    } else if date <= cutoff {
        schedule::next_restart_at(now, &times, day_bit(date), countdown).is_some_and(|at| at.date_naive() == date)
    } else {
        !times.is_empty()
    };
    left.then_some(date)
}

/// The same, where a date that has passed, has no restart left today or is on a day with none is the date after
/// it: the next restart past it moves it on, and the wipe then runs on that one.
fn coming_wipe(server: &Server, now: DateTime<Local>, countdown: u32) -> Option<NaiveDate> {
    wipe_runs(server, now, countdown).or_else(|| {
        let mut moved = server.clone();
        moved
            .skip_due_wipe(wipe_date(server)?.max(now.date_naive()))
            .then(|| wipe_runs(&moved, now, countdown))?
    })
}

/// Why a wipe set for `date` couldn't run on this server as its restarts are, however they are switched.
pub(super) fn wipe_date_problem(server: &Server, date: NaiveDate, now: DateTime<Local>, countdown: u32) -> Option<String> {
    let times = restart_offsets(server);
    let today = now.date_naive();
    let cutoff = (now + TimeDelta::minutes(i64::from(schedule::round_countdown(countdown)))).date_naive();
    if date < today {
        Some("That date has passed".into())
    } else if times.is_empty() {
        Some("Add a restart time under Restarts first, as the wipe runs during a restart".into())
    } else if date <= cutoff && schedule::next_restart_at(now, &times, day_bit(date), countdown).is_none_or(|at| at.date_naive() != date) {
        Some(if date == today {
            "Today has no scheduled restart left for it to run in, so pick a later date".into()
        } else {
            "That date has no scheduled restart left with enough countdown time, so pick a later date".into()
        })
    } else {
        None
    }
}

/// The next time this month and day come round. None when that date doesn't exist.
pub(super) fn coming_date(today: NaiveDate, (month, day): (u32, u32)) -> Option<NaiveDate> {
    [today.year(), today.year() + 1]
        .into_iter()
        .filter_map(|year| NaiveDate::from_ymd_opt(year, month, day))
        .find(|date| *date >= today)
}

/// What copying `source`'s wipe schedule to `targets` does, a line for each of them, and whether any world is
/// then set to be wiped.
pub(super) fn wipe_copy_lines<'a>(source: &Server, targets: impl IntoIterator<Item = &'a Server>) -> (Vec<String>, bool) {
    let mut wipes = false;
    let lines = targets
        .into_iter()
        .map(|target| {
            let mut after = target.clone();
            copy_wipe_schedule(source, &mut after);
            let name = &target.name;
            match (wipe_date(target), wipe_date(&after)) {
                (_, Some(date)) if restart_offsets(&after).is_empty() => {
                    wipes = true;
                    format!(
                        "{name}: a wipe is set for {}. It has no restart times, and it wipes only once it has one",
                        date_text(date)
                    )
                }
                (_, Some(date)) if !after.restart_enabled => {
                    wipes = true;
                    format!(
                        "{name}: a wipe is set for {}. Its automatic restarts are off, and it wipes only once they are on",
                        date_text(date)
                    )
                }
                (before, Some(date)) => {
                    wipes = true;
                    let moved = before
                        .filter(|before| *before != date)
                        .map_or(String::new(), |before| format!(" instead of {}", date_text(before)));
                    format!("{name}: the world is wiped on {}{moved}", date_text(date))
                }
                (Some(date), None) => format!("{name}: its wipe on {} is cancelled", date_text(date)),
                (None, None) => format!("{name}: no wipes, as now"),
            }
        })
        .collect();
    (lines, wipes)
}

/// Which servers a wipe schedule was copied to with a later date than the one copied, which had come already.
pub(super) fn copied_wipe_note<'a>(source: &Server, targets: impl IntoIterator<Item = &'a Server>) -> String {
    let moved: Vec<&str> = targets
        .into_iter()
        .filter(|target| target.next_wipe != source.next_wipe)
        .map(|target| target.name.as_str())
        .collect();
    if moved.is_empty() {
        String::new()
    } else {
        format!(". The wipe copied is due already, so {} got the date after it", moved.join(" and "))
    }
}

fn update_check_text(minutes: u32) -> String {
    match minutes {
        0 => "Every 10 minutes".into(),
        60 => "Every hour".to_string(),
        m if m % 60 == 0 => format!("Every {} hours", m / 60),
        m => format!("Every {m} minutes"),
    }
}

fn month(number: u32) -> &'static str {
    MONTHS.get(number.wrapping_sub(1) as usize).copied().unwrap_or("")
}

/// A month and day that repeat every year.
pub(super) fn date_picker(ui: &mut Ui, id: (&str, usize), date: &mut (u32, u32)) -> bool {
    let mut changed = false;
    egui::ComboBox::from_id_salt(id)
        .selected_text(month(date.0))
        .width(62.0)
        .show_ui(ui, |ui| {
            for (number, name) in (1..).zip(MONTHS) {
                changed |= ui.selectable_value(&mut date.0, number, name).changed();
            }
        });
    *date = day_after_month_pick(*date, changed);
    // A saved date that doesn't exist is shown as it is; only an edit changes it.
    let drag = amount(&mut date.1).range(1..=events::days_in_month(date.0));
    changed | number(ui, drag).changed()
}

/// Picking another month brings the day into that month; looking at a date changes nothing.
fn day_after_month_pick(date: (u32, u32), month_picked: bool) -> (u32, u32) {
    if month_picked {
        (date.0, date.1.min(events::days_in_month(date.0)))
    } else {
        date
    }
}

/// Shifts a `HH:MM` time forward, wrapping past midnight. Also says how many days it was carried on.
fn shift_time_by_days(text: &str, minutes: i64) -> (i64, String) {
    let (hour, minute) = text.split_once(':').unwrap_or(("4", "0"));
    let total = hour.parse::<i64>().unwrap_or(4) * 60 + minute.parse::<i64>().unwrap_or(0) + minutes;
    let wrapped = total.rem_euclid(1440);
    (total.div_euclid(1440), format!("{:02}:{:02}", wrapped / 60, wrapped % 60))
}

/// The days of a mask moved on by `by` days, Sunday rolling round to Monday.
fn rotate_days(days: u8, by: i64) -> u8 {
    let by = by.rem_euclid(7) as u32;
    let days = days & schedule::ALL_DAYS;
    if by == 0 {
        days
    } else {
        ((days << by) | (days >> (7 - by))) & schedule::ALL_DAYS
    }
}

/// A schedule's days and the times it really restarts at, all moved later by `minutes`. A time pushed past
/// midnight lands on the next day, so each time's days move by its own carry. One set of days can only say
/// it when every time ends up on the same days, so that gives None.
fn shifted_schedule(days: u8, times: &[TimeDelta], minutes: i64) -> Option<(u8, Vec<String>)> {
    let moved: Vec<(u8, TimeDelta)> = times
        .iter()
        .map(|time| {
            let total = time.num_seconds() + minutes * 60;
            (
                rotate_days(days, total.div_euclid(86400)),
                TimeDelta::seconds(total.rem_euclid(86400)),
            )
        })
        .collect();
    let together = moved.first().map_or(days & schedule::ALL_DAYS, |(first, _)| *first);
    if moved.iter().any(|(other, _)| *other != together) {
        return None;
    }
    let mut times: Vec<TimeDelta> = moved.into_iter().map(|(_, time)| time).collect();
    times.sort();
    times.dedup();
    let text = times.into_iter().map(hhmm).collect();
    Some((together, text))
}

fn hhmm(time: TimeDelta) -> String {
    format!("{:02}:{:02}", time.num_hours(), time.num_minutes() % 60)
}

/// The times a server's schedule really restarts at: the evenly spaced ones or the typed list, never both.
fn restart_offsets(source: &Server) -> Vec<TimeDelta> {
    if source.auto_times {
        NaiveTime::parse_from_str(&source.restart_time, "%H:%M")
            .map(|first| schedule::spread(first, source.restarts_per_day))
            .unwrap_or_default()
    } else {
        schedule::manual_times(&source.manual_times)
    }
}

/// What both copies of a restart schedule carry besides its days and times.
fn copy_restart_choices(source: &Server, target: &mut Server) {
    target.restart_enabled = source.restart_enabled;
    target.restarts_per_day = source.restarts_per_day;
    target.auto_times = source.auto_times;
    target.restart_update = source.restart_update;
    target.respawn_after_restart = source.respawn_after_restart;
    target.warning_times.clone_from(&source.warning_times);
}

/// Gives `target` the source's restart schedule as it is.
fn copy_schedule_onto(source: &Server, target: &mut Server) {
    copy_restart_choices(source, target);
    target.restart_days = source.restart_days;
    target.restart_time.clone_from(&source.restart_time);
    target.manual_times.clone_from(&source.manual_times);
}

/// The days of a mask in words.
pub(super) fn days_text(days: u8) -> String {
    const DAYS: [&str; 7] = ["Mon", "Tue", "Wed", "Thu", "Fri", "Sat", "Sun"];
    match days & schedule::ALL_DAYS {
        schedule::ALL_DAYS => "every day".into(),
        0 => "on no day".into(),
        days => DAYS
            .iter()
            .enumerate()
            .filter(|(bit, _)| days & (1 << bit) != 0)
            .map(|(_, day)| *day)
            .collect::<Vec<_>>()
            .join(", "),
    }
}

/// When a server restarts, in words.
fn restarts_text(server: &Server) -> String {
    if !server.restart_enabled {
        return "automatic restarts off".into();
    }
    saved_restarts(server)
}

fn saved_restarts(server: &Server) -> String {
    let times: Vec<String> = restart_offsets(server).into_iter().map(hhmm).collect();
    if times.is_empty() {
        "no restart times".into()
    } else {
        format!("{} at {}", days_text(server.restart_days), times.join(", "))
    }
}

/// What copying a restart schedule does to one server, worked out before it is asked about.
pub(super) struct ScheduleCopy {
    index: usize,
    pub(super) name: String,
    pub(super) endpoint: String,
    before: std::sync::Arc<Server>,
    /// The server with the schedule in place, or why it is left as it is.
    after: Result<Server, String>,
    /// The date of a wipe that isn't set to run now and would be once this is copied.
    pub(super) arms: Option<NaiveDate>,
}

impl ScheduleCopy {
    /// Works out the copy: moved later by `minutes`, or exactly as it is with None. A wipe that runs now keeps
    /// its restart day, and a server whose wipe would no longer run is left alone.
    fn plan(
        index: usize,
        source: &Server,
        target: std::sync::Arc<Server>,
        minutes: Option<i64>,
        now: DateTime<Local>,
        countdown: u32,
    ) -> Self {
        let mut after = (*target).clone();
        let fits = minutes.is_none_or(|minutes| stagger_onto(source, &mut after, minutes));
        if minutes.is_none() {
            copy_schedule_onto(source, &mut after);
        }
        let (set, runs) = (wipe_runs(&target, now, countdown), coming_wipe(&target, now, countdown));
        if let Some(date) = runs {
            after.restart_days |= day_bit(date) | (target.restart_days & schedule::wipe_day_bit(target.wipe_day));
        }
        let then = coming_wipe(&after, now, countdown);
        // One that runs on its own date has to go on doing so, not only on the date after it.
        let lost = runs.filter(|_| then.is_none() || (set.is_some() && wipe_runs(&after, now, countdown).is_none()));
        let after = if !fits {
            // Some times past midnight and some not, on chosen days, can't be kept as one schedule.
            Err("some of the times cross midnight and others do not".to_string())
        } else if let Some(date) = lost {
            Err(format!("its wipe on {} would no longer run", date_text(date)))
        } else {
            Ok(after)
        };
        let arms = then.filter(|_| runs != then && after.is_ok());
        Self {
            index,
            name: target.name.clone(),
            endpoint: target.endpoint.clone(),
            before: target,
            after,
            arms,
        }
    }

    /// A line for the question: what changes, and what it was.
    pub(super) fn line(&self) -> String {
        match &self.after {
            Ok(after) => {
                let (was, now) = (restarts_text(&self.before), restarts_text(after));
                let wipe = self
                    .arms
                    .map_or(String::new(), |date| format!(". Its world is then wiped on {}", date_text(date)));
                if was == now {
                    format!("{}: {now}, as now{wipe}", self.name)
                } else {
                    format!("{}: {now}. Now {was}{wipe}", self.name)
                }
            }
            Err(why) => format!("{}: left as it is, as {why}", self.name),
        }
    }

    pub(super) fn copies(&self) -> bool {
        self.after.is_ok()
    }
}

/// The most minutes apart `targets` servers can restart without one sharing a time with another or with the
/// source, and 0 when none is enough. None when nothing restarts.
pub(super) fn widest_gap(source: &Server, targets: usize) -> Option<u32> {
    let times: Vec<i64> = restart_offsets(source).iter().map(TimeDelta::num_minutes).collect();
    let next = times.iter().skip(1).copied().chain(times.first().map(|first| first + 1440));
    let closest = times.iter().zip(next).map(|(time, next)| next - time).min()?;
    Some(((closest - 1) / targets.max(1) as i64).max(0) as u32)
}

/// Gives `target` the source's restart schedule moved later by `minutes`. False, and `target` untouched,
/// when some of the times cross midnight and others don't, as one schedule can't hold that.
fn stagger_onto(source: &Server, target: &mut Server, minutes: i64) -> bool {
    let times = restart_offsets(source);
    if times.is_empty() {
        // Nothing restarts at any time, so nothing moves and nothing crosses midnight. The target is
        // still given the same state, or an enabled one would keep running its old schedule.
        copy_schedule_onto(source, target);
        return true;
    }
    let Some((days, shifted)) = shifted_schedule(source.restart_days, &times, minutes) else {
        return false;
    };
    copy_restart_choices(source, target);
    target.restart_days = days;
    // Only the list in use is moved: the other one is not part of what restarts, and has no days of its own.
    if source.auto_times {
        target.restart_time = shift_time_by_days(&source.restart_time, minutes).1;
    } else {
        target.manual_times = shifted;
    }
    true
}

/// The first warning is at countdown start. Custom times replace only the later steps.
fn scheduled_warning_preview(text: &str, countdown: Option<u32>) -> (String, egui::Color32) {
    let mut marks = schedule::warning_marks(text);
    if marks.is_empty() {
        return ("Enter positive whole minutes. The standard steps apply until then.".into(), WARN);
    }
    let list = |times: &[u32]| times.iter().map(u32::to_string).collect::<Vec<_>>().join(", ");
    let Some(start) = countdown.map(schedule::round_countdown) else {
        return (
            format!(
                "Requested warnings with {} min left. The host sets the countdown length.",
                list(&marks)
            ),
            MUTED,
        );
    };
    if start == 0 {
        return ("The scheduled restart countdown is zero, so there are no warnings.".into(), WARN);
    }
    let skipped = marks[0] > start;
    marks.retain(|&m| m < start);
    marks.insert(0, start);
    let mut summary = format!("Planned warnings with {} min left.", list(&marks));
    if skipped {
        summary.push_str(" Earlier steps fall outside the countdown and are skipped.");
    }
    (summary, if skipped { WARN } else { MUTED })
}

fn update_warning(ui: &mut Ui, s: &mut Server, index: usize, countdown: Option<u32>) -> bool {
    let mut changed = false;
    field(
        ui,
        "Warn players",
        "How long players get a countdown before a running server stops to install an update.",
        |ui| {
            let warn_text = |minutes: Option<u32>| match minutes {
                None => countdown
                    .map(schedule::round_countdown)
                    .map_or_else(|| "Same as restarts".into(), |minutes| format!("Same as restarts ({minutes} min)")),
                Some(0) => "No warning".to_string(),
                Some(minutes) => format!("{} min before", schedule::round_countdown(minutes)),
            };
            let warning = egui::ComboBox::from_id_salt(("update-warn", index))
                .selected_text(warn_text(s.update_warn_minutes))
                .show_ui(ui, |ui| {
                    for minutes in std::iter::once(None).chain(UPDATE_WARN_CHOICES.into_iter().map(Some)) {
                        changed |= ui
                            .selectable_value(&mut s.update_warn_minutes, minutes, warn_text(minutes))
                            .changed();
                    }
                });
            spoken(warning.response, "Warn players");
        },
    );
    changed
}

/// The same warning in a sentence, where it is only shown.
fn update_warning_text(warning: Option<u32>, restarts: Option<u32>) -> String {
    match (warning, restarts) {
        (None, None) => "same as restarts".into(),
        (None, Some(minutes)) => format!("same as restarts ({} min)", schedule::round_countdown(minutes)),
        (Some(0), _) => "no warning".into(),
        (Some(minutes), _) => format!("{} min", schedule::round_countdown(minutes)),
    }
}

fn automatic_updates(ui: &mut Ui, s: &mut Server, index: usize, countdown: Option<u32>) -> bool {
    let mut changed = false;
    section(
        ui,
        "Automatic game updates",
        "When enabled, the Hub installs new versions and restarts this server if it’s running.",
        |ui| {
            changed |= tick(ui, &mut s.auto_update, "Install game updates automatically")
                .on_hover_text("Turning this off cancels any active stop or restart countdown on this server.")
                .changed();
            form(ui, "auto-update-form", |ui| {
                if s.auto_update {
                    field(ui, "Look for updates", "How often the Hub checks for a new game version.", |ui| {
                        let current = update_check_text((crate::supervise::update_check_wait(s).as_secs() / 60) as u32);
                        let check = egui::ComboBox::from_id_salt(("update-check", index))
                            .selected_text(current)
                            .show_ui(ui, |ui| {
                                for minutes in std::iter::once(0).chain(UPDATE_CHECK_CHOICES) {
                                    changed |= ui
                                        .selectable_value(&mut s.update_check_minutes, minutes, update_check_text(minutes))
                                        .changed();
                                }
                            });
                        spoken(check.response, "Look for updates");
                    });
                }
                changed |= update_warning(ui, s, index, countdown);
            });
            ui.label(RichText::new("The warning also applies to manual updates and restarts for mod updates.").color(MUTED));
        },
    );
    changed
}

/// What a mod update does to this server, read from settings that are changed under Mods.
fn mod_updates_text(server: &Server, fetches: bool, checked: bool, holds: bool) -> String {
    if server.mods.iter().all(|id| server.disabled_mods.contains(id)) {
        return "No mods are selected.".into();
    }
    if !fetches {
        return "Mod downloads are off, so mods aren't updated.".into();
    }
    let mut text = match (server.restart_on_mod_update, checked) {
        (true, true) => "Restarts when a mod updates.",
        (true, false) => "Would restart when a mod updates, but mod checks are paused.",
        (false, _) => "Doesn't restart when a mod updates. New versions load at the next start.",
    }
    .to_owned();
    if holds {
        text.push_str(" Checks for missing mods before a start.");
    }
    text
}

/// Where the Overview shortcut to Crash recovery leaves its request.
fn crash_jump() -> egui::Id {
    screen_id("show-crash-recovery")
}

#[derive(Default)]
struct CrashEdits {
    changed: bool,
    /// Keep running was turned on, which ends the wait after a manual stop.
    pause_ended: bool,
    /// The wait for every server was asked for.
    open_wait: bool,
}

/// `read_only` is true where the wait can't be changed from here. `shown` puts the first control in focus.
fn staying_up(ui: &mut Ui, s: &mut Server, index: usize, pause_minutes: Option<u32>, read_only: bool, shown: bool) -> CrashEdits {
    let mut done = CrashEdits::default();
    let CrashEdits {
        changed,
        pause_ended,
        open_wait,
    } = &mut done;
    section(ui, "Crash recovery", "", |ui| {
        let keep = tick(ui, &mut s.auto_start, "Keep this server running");
        if shown {
            keep.request_focus();
        }
        if keep.changed() {
            *changed = true;
            if s.auto_start {
                *pause_ended = true;
            }
        }
        let wait = match pause_minutes {
            None => "Starts this server again if it stops. The host’s wait after a manual stop is unavailable.".to_owned(),
            Some(0) => "After a crash the Hub starts this server again. After a manual stop it waits until you start it or reopen the Hub."
                .to_owned(),
            Some(minutes) => format!(
                "After a crash the Hub starts this server again. After a manual stop it waits {} before starting it again.",
                plural(minutes as usize, "minute")
            ),
        };
        ui.label(RichText::new(wait).color(MUTED));
        form(ui, "stuck-start-form", |ui| {
            field(ui, "Restart a stuck start", "If the server has not finished starting after this long, it is stopped and started again, once. Leave it off for big worlds that start slowly.", |ui| {
                let timeout_text = |minutes| if minutes == 0 { "Off".into() } else { format!("After {minutes} min") };
                let timeout = egui::ComboBox::from_id_salt(("startup-timeout", index)).selected_text(timeout_text(s.startup_timeout_minutes)).show_ui(ui, |ui| {
                    for minutes in std::iter::once(0).chain(STARTUP_TIMEOUT_CHOICES) {
                        *changed |= ui.selectable_value(&mut s.startup_timeout_minutes, minutes, timeout_text(minutes)).changed();
                    }
                });
                spoken(timeout.response, "Restart a stuck start");
            });
        });
        if pause_minutes.is_some() {
            *open_wait = ui
                .link(if read_only {
                    "View the manual stop wait for all servers"
                } else {
                    "Change the manual stop wait for all servers"
                })
                .clicked();
        }
    });
    done
}

impl App {
    /// Opens Updates and crashes at Crash recovery.
    pub(super) fn open_crash_recovery(&mut self, ui: &Ui) {
        self.open_page(Page::Updates);
        ui.data_mut(|d| d.insert_temp(crash_jump(), true));
    }

    /// The mod options have one home, under Mods. This says how they stand and leads there.
    fn mod_updates(&mut self, ui: &mut Ui, index: usize) {
        let Some(server) = self.view_of(index) else { return };
        if self.host_leaves_out(&server.endpoint, "mods", "restart_on_mod_update") {
            return;
        }
        let holds = server.hold_empty_mods && self.client.as_ref().is_none_or(|link| link.refusal("holdEmptyMods").is_none());
        let checked = self.mod_checks_available() != Some(false);
        let text = mod_updates_text(&server, self.mods.fetches(&server), checked, holds);
        section(ui, "Mod updates", "", |ui| {
            ui.label(text);
            if spoken(ui.button("Open Mods"), "Open Mods for mod updates").clicked() {
                self.open_page(Page::Mods);
                self.mods.show_updates();
            }
        });
    }

    fn open_stop_options(&mut self, ui: &mut Ui) {
        if self.on_client() {
            self.open_general_section(ui.ctx(), "Stopping servers");
        } else {
            self.dialog = Some(Dialog::stop_options());
        }
    }

    pub(super) fn messages_page(&mut self, ui: &mut Ui, index: usize) {
        self.tab = self.tab.min(1);
        marked_tabs(
            ui,
            &mut self.tab,
            &["Warnings", "Scheduled messages"],
            &[icon::WARNING, icon::MESSAGES],
        );
        self.messages_tab = self.tab;
        if self.tab == 0 {
            self.warnings_tab(ui, index);
        } else {
            self.scheduled_messages_tab(ui, index);
        }
    }

    fn warnings_tab(&mut self, ui: &mut Ui, index: usize) {
        let Some((base, mut server)) = self.edit_copy(index) else { return };
        let defaults = self.update_countdown_settings();
        let mut changed = false;
        let s = &mut server;
        let scroll = egui::ScrollArea::vertical().id_salt("player-warnings").auto_shrink(false);
        scroll.show(ui, |ui| {
            section(ui, "Countdowns for all servers", "", |ui| {
                if let Some((minutes, enabled)) = defaults {
                    ui.label(format!(
                        "Scheduled and high-memory restarts: {} min",
                        schedule::round_countdown(minutes)
                    ));
                    ui.label(format!("Timed restarts: {} min (fixed)", crate::supervise::TIMED_COUNTDOWN_MINUTES));
                    if !enabled {
                        ui.label(RichText::new("Countdowns are off for stops and updates, even if a warning is set below.").color(WARN));
                    } else {
                        ui.label("Countdowns are on for stops and updates.");
                    }
                    let label = if self.client_why("appSettingsEdit").is_some() {
                        "View countdowns for all servers"
                    } else {
                        "Edit countdowns for all servers"
                    };
                    if ui.button(label).clicked() {
                        self.open_stop_options(ui);
                    }
                } else {
                    ui.label(RichText::new(COUNTDOWNS_THERE).color(MUTED));
                }
            });
            section(ui, "This server", "", |ui| {
                ui.horizontal_wrapped(|ui| {
                    let restarts = defaults.map(|(minutes, _)| minutes);
                    ui.label(format!(
                        "Before an update: {}",
                        update_warning_text(s.update_warn_minutes, restarts)
                    ));
                    if spoken(ui.link("Change"), "Change the warning before updates").clicked() {
                        self.open_page(Page::Updates);
                    }
                });
                ui.horizontal_wrapped(|ui| {
                    ui.label("Scheduled restart warnings (minutes left)");
                    let steps = ui.add(
                        egui::TextEdit::singleline(&mut s.warning_times)
                            .hint_text("Standard steps")
                            .desired_width(160.0),
                    );
                    changed |= spoken(steps, "Scheduled restart warnings in minutes")
                        .on_hover_text("Separate minutes with commas, semicolons or spaces. Leave empty for the standard steps.")
                        .changed();
                });
                if s.warning_times.trim().is_empty() {
                    ui.label(RichText::new("Leave blank for standard warnings, or enter minutes such as 10, 5, 1.").color(MUTED));
                } else {
                    let (preview, colour) = scheduled_warning_preview(&s.warning_times, defaults.map(|(minutes, _)| minutes));
                    ui.label(RichText::new(preview).color(colour));
                }
            });
            section(
                ui,
                "Chat notices",
                "How restart notices, dino wipe notices and timed chat messages reach players.",
                |ui| {
                    changed |= tick(ui, &mut s.advanced_messages, "Send restart and dino notices as on-screen messages").changed();
                    ui.label(
                        RichText::new(
                            "Needs the Advanced Messages Ascended plugin on the server. Without it, players won't see these notices.",
                        )
                        .color(MUTED),
                    );
                },
            );
        });
        self.keep_edits(index, base, server, changed, |before, after, stored| {
            put_back!(before, after => stored; warning_times, advanced_messages);
        });
    }

    pub(super) fn updates_page(&mut self, ui: &mut Ui, index: usize) {
        let Some((base, mut server)) = self.edit_copy(index) else { return };
        let defaults = self.update_countdown_settings();
        let pause_minutes = self.saved_start_pause();
        let (changed, pause_ended) = egui::ScrollArea::vertical()
            .auto_shrink(false)
            .show(ui, |ui| {
                if !server.rollback_manifest.is_empty() {
                    banner(
                        ui,
                        WARN,
                        "This server was rolled back. The next game update will replace the older version.",
                        None,
                    );
                }
                if self
                    .installed_build(ui, &server)
                    .is_some_and(|(_, branch)| super::overview::branch_needs_approval(&server, &branch))
                    && banner(
                        ui,
                        WARN,
                        "Automatic updates are paused until you choose a Steam branch in Overview.",
                        Some("Open overview"),
                    )
                {
                    self.open_page(Page::Overview);
                }
                if defaults.is_none() {
                    ui.label(RichText::new(COUNTDOWNS_THERE).color(MUTED));
                } else if matches!(defaults, Some((_, false)))
                    && banner(
                        ui,
                        WARN,
                        "Countdowns are off in Stop options. Players won’t get a warning before an update.",
                        Some("Stop options"),
                    )
                {
                    self.open_stop_options(ui);
                }
                let mut changed = automatic_updates(ui, &mut server, index, defaults.map(|(minutes, _)| minutes));
                self.mod_updates(ui, index);
                let shown = ui.data_mut(|d| d.remove_temp::<bool>(crash_jump())).is_some();
                let top = ui.cursor().min;
                let read_only = self.client_why("appSettingsEdit").is_some();
                let crash = staying_up(ui, &mut server, index, pause_minutes, read_only, shown);
                changed |= crash.changed;
                if crash.open_wait {
                    self.open_general_section(ui.ctx(), "Restarting servers");
                }
                if shown {
                    let bottom = egui::pos2(ui.max_rect().right(), ui.cursor().min.y);
                    ui.scroll_to_rect(egui::Rect::from_min_max(top, bottom), None);
                }
                ui.horizontal_wrapped(|ui| {
                    if ui
                        .button("Open restart schedule")
                        .on_hover_text("Configure updates during scheduled restarts separately.")
                        .clicked()
                    {
                        self.open_page(Page::Schedule);
                    }
                    if ui.link("Edit player warnings").clicked() {
                        self.open_page(Page::Messages);
                    }
                });
                (changed, crash.pause_ended)
            })
            .inner;
        let cancel = (base.auto_update && !server.auto_update && !self.on_client()).then(|| base.endpoint.clone());
        let resume = (pause_ended && !self.on_client()).then(|| base.endpoint.clone());
        self.keep_edits(index, base, server, changed, |before, after, stored| {
            put_back!(before, after => stored; auto_update, update_check_minutes, update_warn_minutes, auto_start, startup_timeout_minutes);
        });
        // A remote host cancels its own countdown when it receives the edit.
        if let Some(endpoint) = cancel {
            self.engine.cancel_countdown_as(index, &endpoint);
        }
        // It ends its own wait after a manual stop then too.
        if let Some(endpoint) = resume {
            self.engine.end_auto_start_pause_as(&endpoint);
        }
    }

    fn restarts_tab(&mut self, ui: &mut Ui, index: usize) {
        let mut changed = false;
        // Read before the settings are locked: where both are held, the settings are locked first and the live state second.
        let waiting = self.engine.live().get(index).is_some_and(|l| l.restart_blocked);
        let timed_left = self.engine.live().get(index).and_then(|l| l.timed_restart_in());
        if waiting {
            ui.label(RichText::new("Waiting for another server's restart. It restarts once that server is back up.").color(WARN));
        }
        let defaults = self.update_countdown_settings();
        if matches!(defaults, Some((_, false)))
            && banner(
                ui,
                WARN,
                "Countdowns are switched off in Stop options for stops and updates. Scheduled, timed and high-memory restarts still use their own countdowns.",
                Some("Stop options"),
            )
        {
            self.open_stop_options(ui);
        }
        let Some((base, mut server)) = self.edit_copy(index) else { return };
        let s = &mut server;
        section(
            ui,
            "Automatic restarts",
            "Players get a warning, and the countdown starts early so the restart is on time.",
            |ui| {
                changed |= tick(ui, &mut s.restart_enabled, "Restart on a schedule").changed();
                let scheduled = s.restart_enabled;
                if !scheduled {
                    let saved = if s.restart_days & schedule::ALL_DAYS == 0 {
                        "no restart days selected".to_owned()
                    } else {
                        saved_restarts(s)
                    };
                    ui.label(RichText::new(format!("Saved schedule: {saved}")).color(MUTED));
                }
                let mut settings = |ui: &mut Ui| {
                    ui.add_enabled_ui(scheduled, |ui| {
                        changed |= day_picker(ui, &mut s.restart_days);
                        changed |= tick(ui, &mut s.auto_times, "Space restarts evenly through the day").changed();
                        if s.auto_times {
                            ui.horizontal_wrapped(|ui| {
                                ui.label("First restart");
                                changed |= time_picker(ui, &mut s.restart_time);
                                ui.label("Restarts a day");
                                changed |= number(ui, amount(&mut s.restarts_per_day).range(1..=24)).changed();
                            });
                        } else {
                            let mut remove = None;
                            let count = s.manual_times.len();
                            for (i, time) in s.manual_times.iter_mut().enumerate() {
                                ui.horizontal(|ui| {
                                    changed |= time_picker(ui, time);
                                    // A duplicate time can move into the same position when another row is removed.
                                    if remove_button(ui, (&s.endpoint, count, i, time.as_str())) {
                                        remove = Some(i);
                                    }
                                });
                            }
                            if let Some(i) = remove {
                                s.manual_times.remove(i);
                                changed = true;
                            }
                            if icon_button(ui, icon::ADD, "Add a time", Look::Plain).clicked() {
                                s.manual_times.push("04:00".into());
                                changed = true;
                            }
                        }
                        changed |= tick(ui, &mut s.restart_update, "Update the server during restarts").changed();
                        if s.restart_enabled {
                            let Some((countdown, _)) = defaults else {
                                ui.label(RichText::new(COUNTDOWNS_THERE).color(MUTED));
                                return;
                            };
                            let next = restart_forecast(s, self.engine.live().get(index), Local::now(), countdown);
                            let missing = if restart_offsets(s).is_empty() {
                                "No restart is planned. Add a valid restart time."
                            } else {
                                "No restart is planned. Pick at least one day."
                            };
                            if let Some((restart, start)) = next {
                                ui.label(RichText::new(format!("Next scheduled restart: {}", when_text(Some(restart)))).color(GOOD));
                                ui.label(format!("Countdown starts: {}", when_text(Some(start))));
                            } else {
                                ui.label(RichText::new(missing).color(WARN));
                            }
                        }
                    });
                };
                if scheduled {
                    settings(ui);
                } else {
                    ui.collapsing("Review saved restart settings", settings);
                }
                ui.horizontal_wrapped(|ui| {
                    if ui.link("Automatic game update settings").clicked() {
                        self.open_page(Page::Updates);
                    }
                    if ui.link("Edit player warnings").clicked() {
                        self.open_page(Page::Messages);
                    }
                    let dinos = if s.respawn_after_restart {
                        "Replace wild dinos after each scheduled restart: on"
                    } else {
                        "Wild dino wipes"
                    };
                    if ui.link(dinos).clicked() {
                        self.tab = 1;
                    }
                });
            },
        );
        section(
            ui,
            "Timed restarts",
            "The timer starts each time the server starts, including after a scheduled restart.",
            |ui| {
                let mut on = s.restart_every_hours > 0;
                ui.horizontal(|ui| {
                    if tick(ui, &mut on, "Restart after a set number of hours").changed() {
                        s.restart_every_hours = if on { 6 } else { 0 };
                        changed = true;
                    }
                    if on {
                        changed |= number(ui, amount(&mut s.restart_every_hours).range(1..=TIMED_HOURS_MOST).suffix(" hours")).changed();
                    }
                });
                if on {
                    ui.label(RichText::new("Players get warnings at 30, 15, 10, 5, 4, 3, 2 and 1 minutes remaining.").color(MUTED));
                    match timed_left {
                        Some(left) => ui.label(RichText::new(format!("Next timed restart in {}", clock_text(left))).color(GOOD)),
                        None => ui.label(RichText::new("The count starts when the server is running").color(MUTED)),
                    };
                }
            },
        );
        section(
            ui,
            "High memory use",
            "Restarts the server, with the usual warnings, if it keeps using too much memory.",
            |ui| {
                let mut on = s.memory_restart_gb > 0;
                if tick(ui, &mut on, "Restart when memory use stays high").changed() {
                    s.memory_restart_gb = if on { 35 } else { 0 };
                    changed = true;
                }
                if on {
                    form(ui, "memory", |ui| {
                        field(
                            ui,
                            "Restart above",
                            "Counts once the server stays over this for 30 seconds. Around 35 GB is a common limit.",
                            |ui| {
                                changed |= number(ui, amount(&mut s.memory_restart_gb).range(1..=512).suffix(" GB")).changed();
                            },
                        );
                    });
                }
            },
        );
        let cluster = s.cluster_id.clone();
        self.keep_edits(index, base, server, changed, |before, after, stored| {
            put_back!(before, after => stored; restart_enabled, restart_days, auto_times, restart_time, restarts_per_day, manual_times, restart_update, restart_every_hours, memory_restart_gb);
        });
        if self.on_client() {
            ui.colored_label(
                MUTED,
                "To copy or stagger restart schedules, open Restarts & Events on the host computer.",
            );
            return;
        }
        let (others, in_cluster) = {
            let config = self.engine.config();
            (
                config.servers.len() > 1,
                !cluster.is_empty()
                    && config
                        .servers
                        .iter()
                        .enumerate()
                        .any(|(i, other)| i != index && other.cluster_id == cluster),
            )
        };
        section(
            ui,
            "Stagger other servers",
            "Copy this schedule to your other servers, each starting later, so they don't all restart at once.",
            |ui| {
                if !others {
                    ui.colored_label(MUTED, super::menus::NO_OTHERS);
                    return;
                }
                ui.horizontal_wrapped(|ui| {
                    number(ui, amount(&mut self.schedule_gap).range(1..=120).suffix(" min apart"));
                    if icon_button(ui, icon::COPY, "Copy to all servers", Look::Plain).clicked() {
                        self.dialog = Some(Dialog::Stagger {
                            index,
                            cluster_only: false,
                        });
                    }
                    if icon_button(ui, icon::COPY, "Copy exactly to...", Look::Plain)
                        .on_hover_text("The same times, with no gap between servers")
                        .clicked()
                    {
                        self.copy_schedule(index);
                    }
                    if icon_button_if(ui, in_cluster, icon::COPY, "Copy to this cluster", Look::Plain)
                        .on_disabled_hover_text(if cluster.is_empty() {
                            "This server isn't in a cluster"
                        } else {
                            "No other servers are in this cluster"
                        })
                        .clicked()
                    {
                        self.dialog = Some(Dialog::Stagger { index, cluster_only: true });
                    }
                });
            },
        );
    }

    fn copy_schedule(&mut self, index: usize) {
        // The copy itself is `copy_schedules`, as what it does to each server is shown first.
        self.copy_to_all(index, RESTART_SCHEDULE, copy_schedule_onto);
    }

    /// What copying the restart schedule of `index` exactly does to the servers in `chosen`.
    pub(super) fn exact_copies(&mut self, index: usize, chosen: &[usize]) -> Vec<ScheduleCopy> {
        self.plan_copies(index, chosen.iter().map(|i| (*i, None)).collect())
    }

    /// What staggering the other servers, or those of its cluster, after `index` does.
    pub(super) fn staggered_copies(&mut self, index: usize, cluster_only: bool) -> Vec<ScheduleCopy> {
        let targets: Vec<usize> = {
            let config = self.engine.config();
            let Some(source) = config.servers.get(index) else {
                return Vec::new();
            };
            config
                .servers
                .iter()
                .enumerate()
                .filter(|(i, s)| *i != index && (!cluster_only || s.cluster_id == source.cluster_id))
                .map(|(i, _)| i)
                .collect()
        };
        let gap = i64::from(self.schedule_gap);
        self.plan_copies(
            index,
            targets.into_iter().zip(1..).map(|(i, place)| (i, Some(gap * place))).collect(),
        )
    }

    fn plan_copies(&mut self, index: usize, targets: Vec<(usize, Option<i64>)>) -> Vec<ScheduleCopy> {
        let Some(source) = self.view_of(index) else { return Vec::new() };
        let countdown = self.update_countdown_settings().map(|(minutes, _)| minutes);
        targets
            .into_iter()
            .filter_map(|(i, minutes)| {
                let target = self.view_of(i)?;
                // Without a saved host countdown, copies are safe only for profiles with no world wipe.
                if countdown.is_none() && target.next_wipe.is_some() {
                    return Some(ScheduleCopy {
                        index: i,
                        name: target.name.clone(),
                        endpoint: target.endpoint.clone(),
                        before: target,
                        after: Err("the host countdown is unavailable to check its world wipe".into()),
                        arms: None,
                    });
                }
                Some(ScheduleCopy::plan(
                    i,
                    &source,
                    target,
                    minutes,
                    Local::now(),
                    countdown.unwrap_or_default(),
                ))
            })
            .collect()
    }

    /// Carries out the copies that were shown, and names the servers left as they are.
    pub(super) fn copy_schedules(&mut self, copies: Vec<ScheduleCopy>) {
        if copies.is_empty() {
            self.engine.toast("There are no other servers to copy this to");
            return;
        }
        let (mut count, mut left) = (0, Vec::new());
        for ScheduleCopy {
            index,
            name,
            endpoint,
            before,
            after,
            ..
        } in copies
        {
            match after {
                Ok(after) => {
                    // A server that moved in the list, or whose wipe changed meanwhile, isn't what was asked about.
                    let mut config = self.engine.config();
                    let Some(stored) = config
                        .servers
                        .get_mut(index)
                        .filter(|s| s.endpoint == endpoint && s.next_wipe == before.next_wipe)
                    else {
                        left.push(format!("{name} was left as it is, as it changed meanwhile"));
                        continue;
                    };
                    put_back!(before, after => stored; restart_enabled, restart_days, restart_time, restarts_per_day, auto_times, manual_times, restart_update, respawn_after_restart, warning_times);
                    count += 1;
                }
                Err(why) => left.push(format!("{name} was left as it is, as {why}")),
            }
        }
        if count > 0 {
            self.profile_touched();
        }
        let left_out = left.iter().map(|text| format!(". {text}")).collect::<String>();
        self.engine.toast(format!("Updated {}{left_out}", plural(count, "server")));
    }

    fn scheduled_messages_tab(&mut self, ui: &mut Ui, index: usize) {
        let shared_ready =
            self.client_app_settings_card(ui) && self.host_app_fields_available(&["global_messages_enabled", "global_messages"]);
        let shared_editable = shared_ready && self.client_why("appSettingsEdit").is_none();
        let mut changed = false;
        let next = self
            .engine
            .live()
            .get(index)
            .filter(|live| live.state == crate::engine::State::Running)
            .map(|live| live.next_messages.clone())
            .unwrap_or_default();
        let (mut global_on, mut global) = if shared_ready {
            let config = self.engine.config();
            (config.global_messages_enabled, config.global_messages.clone())
        } else {
            (false, Vec::new())
        };
        let Some((base, mut server)) = self.edit_copy(index) else { return };
        let read = (global_on, global.clone());
        let s = &mut server;
        let mut copy = false;
        let scroll = egui::ScrollArea::vertical().id_salt("scheduled-messages").auto_shrink(false);
        scroll.show(ui, |ui| {
            section(ui, "This server", "", |ui| {
                changed |= tick(ui, &mut s.pause_messages, "Pause messages on this server").changed();
                if s.pause_messages {
                    ui.label(RichText::new("Sending is paused on this server, including shared messages.").color(WARN));
                }
                if self.on_client() {
                    ui.colored_label(MUTED, "To copy messages between servers, open Player messages on the host computer.");
                    return;
                }
                let empty = s.messages.is_empty();
                let label = if empty { "Clear other servers' individual messages..." } else { "Copy this server's messages to all servers" };
                copy = ui
                    .add_enabled(
                        self.has_other_servers(),
                        egui::Button::new(label),
                    )
                    .on_disabled_hover_text(super::menus::NO_OTHERS)
                    .on_hover_text(if s.messages.is_empty() {
                        "Copying an empty list clears the individual schedules on other servers."
                    } else {
                        "Replaces other servers' individual messages. The shared schedule stays unchanged."
                    })
                    .clicked();
            });
            let next = if s.pause_messages || !shared_ready { &[][..] } else { &next[..] };
            let (own_times, shared_times) = if global_on { (&[][..], next) } else { (next, &[][..]) };
            if global_on {
                ui.label(
                    RichText::new("All servers use the shared list below. Turn it off to send this server's own messages.").color(WARN),
                );
            }
            if global_on {
                if !s.messages.is_empty() {
                    ui.collapsing(
                        format!("Review {} saved for this server", plural(s.messages.len(), "message")),
                        |ui| {
                            ui.add_enabled_ui(false, |ui| {
                                message_list(ui, &mut s.messages, own_times);
                            });
                        },
                    );
                }
            } else {
                ui.push_id(("server-messages", &s.endpoint), |ui| {
                    changed |= message_list(ui, &mut s.messages, own_times)
                });
            }
            ui.add_space(8.0);
            if !shared_ready {
                ui.colored_label(MUTED, "The shared schedule is unavailable. A shared schedule on the host may override this server’s messages.");
                return;
            }
            if !shared_editable {
                ui.colored_label(MUTED, "The shared schedule is read-only on this host.");
                ui.disable();
            }
            section(
                ui,
                "Every server",
                "A shared schedule replaces each server’s own messages while enabled.",
                |ui| {
                    let _ = tick(ui, &mut global_on, "Send these on all servers instead of each server's own");
                    if global_on && global.is_empty() {
                        ui.label(RichText::new("The shared schedule is empty. No server will send scheduled messages until you add one or turn sharing off.").color(WARN));
                    }
                },
            );
            if global_on {
                ui.push_id("shared-messages", |ui| message_list(ui, &mut global, shared_times));
            }
        });
        // Only what was edited here, as the list for every server may have changed meanwhile.
        let shared_changed = global_on != read.0 || global != read.1;
        if shared_editable && shared_changed {
            let mut config = self.engine.config();
            if global_on != read.0 {
                config.global_messages_enabled = global_on;
            }
            if global != read.1 {
                config.global_messages = global;
            }
            drop(config);
            self.app_touched();
        }
        self.keep_edits(
            index,
            base,
            server,
            changed,
            |before, after, stored| put_back!(before, after => stored; pause_messages, messages),
        );
        if copy {
            self.copy_to_all(index, "Scheduled messages", |source, target| {
                target.messages.clone_from(&source.messages)
            });
        }
    }

    fn wipes_tab(&mut self, ui: &mut Ui, index: usize) {
        let mut changed = false;
        let countdown = self.update_countdown_settings().map(|(minutes, _)| minutes);
        let Some((base, mut server)) = self.edit_copy(index) else { return };
        let s = &mut server;
        section(
            ui,
            "Wild dinos",
            "Only wild dinos are replaced. The timer runs while the server is up and warns players first.",
            |ui| {
                changed |= tick(ui, &mut s.dino_wipe, "Clear wild dinos on a timer").changed();
                ui.add_enabled_ui(s.dino_wipe, |ui| {
                    ui.horizontal(|ui| {
                        ui.label("Every");
                        changed |= number(
                            ui,
                            amount(&mut s.dino_wipe_minutes)
                                .range(1..=schedule::DINO_WIPE_MOST)
                                .suffix(" minutes"),
                        )
                        .changed();
                    });
                });
                ui.add_enabled_ui(s.restart_enabled, |ui| {
                    changed |= tick(ui, &mut s.respawn_after_restart, "Replace all wild dinos after a scheduled restart").changed();
                });
                if !s.restart_enabled {
                    ui.label(RichText::new("Turn on scheduled restarts to replace wild dinos after each one.").color(MUTED));
                }
            },
        );
        section(
            ui,
            "World wipe schedule",
            "On wipe day, the scheduled restart resets the world. Backups are kept. Each month here lasts 28 days.",
            |ui| {
                let draft_id = ui.make_persistent_id(("wipe-draft", s.endpoint.clone()));
                type Draft = (u8, u32, bool, Option<(u32, u32)>);
                type SavedDraft = ((u8, u32, bool, Option<String>), Draft);
                // The last is the month and day picked for the next wipe, when one was.
                let saved: Draft = (s.wipe_day, s.wipe_frequency, s.wipe_weeks, None);
                let saved_key = (s.wipe_day, s.wipe_frequency, s.wipe_weeks, s.next_wipe.clone());
                let mut draft: Draft = ui
                    .data(|d| d.get_temp::<SavedDraft>(draft_id))
                    .filter(|(known, _)| *known == saved_key)
                    .map_or(saved, |(_, draft)| draft);
                let active_wipe = wipe_date(s);
                let today = Local::now().date_naive();
                form(ui, "wipes", |ui| {
                    field(ui, "Wipe on", "", |ui| {
                        egui::ComboBox::from_id_salt("wipe-day")
                            .selected_text(WIPE_DAYS[draft.0 as usize % 7])
                            .show_ui(ui, |ui| {
                                for (i, day) in WIPE_DAYS.iter().enumerate() {
                                    ui.selectable_value(&mut draft.0, i as u8, *day);
                                }
                            });
                    });
                    field(ui, "Every", "A month counts as 28 days.", |ui| {
                        ui.horizontal(|ui| {
                            number(ui, amount(&mut draft.1).range(1..=schedule::WIPE_FREQUENCY_MOST));
                            let (weeks, months) = wipe_units(draft.1);
                            if chip(ui, draft.2, weeks) {
                                draft.2 = true;
                            }
                            if chip(ui, !draft.2, months) {
                                draft.2 = false;
                            }
                        });
                    });
                    if let Some(date) = active_wipe {
                        field(
                            ui,
                            "Next wipe",
                            "The next time this date comes round. The ones after it follow the choices above.",
                            |ui| {
                                ui.horizontal(|ui| {
                                    let mut picked = draft.3.unwrap_or((date.month(), date.day()));
                                    if date_picker(ui, ("next-wipe", index), &mut picked) {
                                        draft.3 = (picked != (date.month(), date.day())).then_some(picked);
                                    }
                                });
                            },
                        );
                    }
                });
                // With wipes running, a new day, frequency or date waits for Confirm, as it moves a live date.
                let mut apply = draft != saved && active_wipe.is_none();
                if draft != saved && active_wipe.is_some() {
                    let date = match draft.3 {
                        Some(picked) => coming_date(today, picked),
                        None => Some(schedule::next_wipe(today, draft.0, draft.1, draft.2)),
                    };
                    let problem = date.map_or_else(
                        || Some("That date doesn't exist".to_string()),
                        |date| match countdown {
                            Some(minutes) => wipe_date_problem(s, date, Local::now(), minutes),
                            None => Some("The host countdown is unavailable to check this wipe date".into()),
                        },
                    );
                    if let Some(problem) = &problem {
                        ui.label(RichText::new(format!("{problem}.")).color(BAD));
                    } else if let Some(date) = date {
                        ui.label(RichText::new(format!("Confirm moves the next wipe to {}.", date_text(date))).color(WARN));
                    }
                    let days = schedule::wipe_day_bit(draft.0) | date.map_or(0, day_bit); // a wipe needs a restart that day
                    let added = days & !s.restart_days;
                    if added != 0 {
                        ui.label(RichText::new(format!("This also enables restarts on {}.", days_text(added))).color(WARN));
                    }
                    ui.horizontal(|ui| {
                        if ui.button("Put back").clicked() {
                            draft = saved;
                        }
                        let again = date.map_or(String::new(), |date| format!("Wipe on {}", date_text(date)));
                        if danger_twice(
                            ui,
                            ("move-wipe", &s.endpoint, draft, date),
                            problem.is_none(),
                            "Confirm",
                            &again,
                            problem.as_deref().unwrap_or_default(),
                        ) {
                            apply = true;
                            s.next_wipe = date.map(|date| date.format("%Y-%m-%d").to_string());
                            s.restart_days |= days;
                        }
                    });
                }
                if apply {
                    (s.wipe_day, s.wipe_frequency, s.wipe_weeks, _) = draft;
                    draft.3 = None;
                    changed = true;
                }
                let mut cancelled = false;
                // The profile API serves recurrence fields but not next_wipe. A missing
                // date here says nothing about whether the host has already armed a wipe.
                match wipe_date(s) {
                    _ if self.on_client() => {
                        ui.colored_label(MUTED, "These settings control how often wipes repeat. To check the next date, start, cancel or copy a wipe schedule, open Wipes on the host computer.");
                    }
                    Some(date) => {
                        let (weeks, months) = wipe_units(s.wipe_frequency);
                        let unit = if s.wipe_weeks { weeks } else { months };
                        ui.label(format!(
                            "Wipes on {}s, every {} {unit}",
                            WIPE_DAYS[s.wipe_day as usize % 7],
                            s.wipe_frequency
                        ));
                        ui.label(RichText::new(format!("Next wipe: {}", date_text(date))).color(WARN));
                        let blocked = if !s.restart_enabled {
                            Some("Turn on automatic restarts, or the wipe won't run.")
                        } else if restart_offsets(s).is_empty() {
                            Some("No restart time is set. Add a time before the wipe can run.")
                        } else if !schedule::allowed(date.weekday(), s.restart_days) {
                            Some("Restarts are off on that day, so the wipe won't run. Turn that day on under Restarts.")
                        } else {
                            None
                        };
                        if let Some(why) = blocked {
                            if banner(ui, WARN, why, Some("Review restarts")) {
                                self.tab = 0;
                            }
                        }
                        if ui.button("Cancel wipes").clicked() {
                            s.next_wipe = None;
                            cancelled = true;
                            changed = true;
                        }
                    }
                    None => {
                        let date = schedule::next_wipe(today, s.wipe_day, s.wipe_frequency, s.wipe_weeks);
                        ui.label(
                            RichText::new(format!(
                                "Suggested first wipe: {}. You can change this before confirming.",
                                date_text(date)
                            ))
                            .color(MUTED),
                        );
                        let no_time = restart_offsets(s).is_empty();
                        if !s.restart_enabled || no_time {
                            let why = if no_time {
                                "Set a restart time before scheduling a wipe."
                            } else {
                                "Automatic restarts are off. Wipes need a scheduled restart to run."
                            };
                            if banner(ui, WARN, why, Some("Review restarts")) {
                                self.tab = 0;
                            }
                        }
                        // Red like the question it opens, as a wipe deletes the world.
                        if danger(ui, "Start wiping on this schedule").clicked() {
                            self.dialog = Some(Dialog::StartWipes { index, first: None });
                        }
                    }
                }
                if cancelled || draft == (s.wipe_day, s.wipe_frequency, s.wipe_weeks, None) {
                    ui.data_mut(|d| d.remove::<SavedDraft>(draft_id));
                } else {
                    let current_key = (s.wipe_day, s.wipe_frequency, s.wipe_weeks, s.next_wipe.clone());
                    ui.data_mut(|d| d.insert_temp(draft_id, (current_key, draft)));
                }
            },
        );
        self.keep_edits(
            index,
            base,
            server,
            changed,
            |before, after, stored| put_back!(before, after => stored; wipe_day, wipe_frequency, wipe_weeks, next_wipe, restart_days, dino_wipe, dino_wipe_minutes, respawn_after_restart),
        );
        if !self.on_client()
            && ui
                .add_enabled(
                    self.has_other_servers(),
                    egui::Button::new("Copy the world wipe schedule to all servers"),
                )
                .on_disabled_hover_text(super::menus::NO_OTHERS)
                .clicked()
        {
            self.copy_to_all(index, WIPE_SCHEDULE, copy_wipe_schedule);
        }
    }

    fn event_row(ui: &mut Ui, s: &mut Server, i: usize, today: NaiveDate, profiles: &[(String, String)], changed: &mut bool) {
        let events_on = s.schedule_events;
        let event = &mut s.events[i];
        ui.horizontal_wrapped(|ui| {
            // Keep both date columns aligned even when event names differ in length.
            let column = if ui.available_width() >= 560.0 {
                (ui.available_width() - 380.0).min(200.0)
            } else {
                ui.available_width()
            };
            ui.allocate_ui_with_layout(
                egui::vec2(column, ui.spacing().interact_size.y),
                egui::Layout::left_to_right(egui::Align::Center),
                |ui| {
                    ui.set_min_width(column);
                    *changed |= tick(ui, &mut event.scheduled, event.name.as_str()).changed();
                },
            );
            *changed |= date_picker(ui, ("event-start", i), &mut event.start);
            ui.label("to");
            *changed |= date_picker(ui, ("event-end", i), &mut event.end);
            match event.active_days() {
                Some(0) => ui.label(RichText::new("Pick different dates. This event has no days to run.").color(WARN)),
                Some(days) => ui.label(RichText::new(plural(days as usize, "day")).color(MUTED)),
                None => ui.label(RichText::new("This date doesn't exist, so the event won't run").color(BAD)),
            };
            if event.scheduled && events_on && event.active_on(today) {
                pill(ui, "Scheduled today", GOOD);
            }
            if !profiles.is_empty() {
                let selected = event
                    .profile_ids
                    .iter()
                    .find_map(|id| profiles.iter().find(|(profile, _)| profile == id));
                let text = selected.map_or("No live profile", |(_, name)| name.as_str());
                egui::ComboBox::from_id_salt(("event-profile", i))
                    .selected_text(text)
                    .show_ui(ui, |ui| {
                        if ui.selectable_label(selected.is_none(), "No live profile").clicked() && !event.profile_ids.is_empty() {
                            event.profile_ids.clear();
                            *changed = true;
                        }
                        for (id, name) in profiles {
                            if ui
                                .selectable_label(selected.is_some_and(|(picked, _)| picked == id), name)
                                .clicked()
                                && (event.profile_ids.len() != 1 || event.profile_ids[0] != *id)
                            {
                                event.profile_ids = vec![id.clone()];
                                *changed = true;
                            }
                        }
                    });
            }
        });
    }

    fn events_tab(&mut self, ui: &mut Ui, index: usize) {
        let mut changed = false;
        let mut reset = false;
        let today = Local::now().date_naive();
        let Some((base, mut server)) = self.edit_copy(index) else { return };
        let s = &mut server;
        section(
            ui,
            "Yearly events",
            "The server adds each event at the first restart in its date range and removes it at the first restart on or after the end date.",
            |ui| {
                changed |= tick(ui, &mut s.schedule_events, "Run events automatically").changed();
                let enabled = s.schedule_events;
                let scheduled = s.events.iter().filter(|event| event.scheduled && event.active_days().is_some_and(|days| days > 0));
                if let Some((date, event)) = scheduled.filter_map(|event| Some((coming_date(today, event.start)?, event))).min_by_key(|(date, _)| *date) {
                    let label = if enabled { "Next start date" } else { "Next date on the saved calendar" };
                    ui.label(RichText::new(format!("{label}: {}, {}", event.name, date_text(date))).color(MUTED));
                } else if enabled {
                    ui.label(RichText::new("No start dates in the next year. Check which events and dates are selected.").color(WARN));
                }
                let mut dates = |ui: &mut Ui| {
                    ui.add_enabled_ui(enabled, |ui| {
                        let profiles = super::live_settings::profile_choices(s);
                        for i in 0..s.events.len() {
                            Self::event_row(ui, s, i, today, &profiles, &mut changed);
                        }
                        let mut note = "ARK moves most events a little each year, so check the announcement.".to_owned();
                        // A host can be an earlier version, with last year's.
                        if !self.on_client() || events::has_current_dates(&s.events) {
                            note = format!("The usual dates are from {}. {note}", events::DATES_YEAR);
                        }
                        ui.label(RichText::new(note).color(MUTED));
                        if !self.on_client() {
                            reset |= ui.button(format!("Reset to the {} dates", events::DATES_YEAR)).clicked();
                        }
                    });
                };
                if enabled {
                    dates(ui);
                } else {
                    ui.collapsing("Review yearly event dates", dates);
                }
            },
        );
        section(
            ui,
            "Run an event yourself",
            "Pick an event to run at the next restart. This selection is separate from the Mods list.",
            |ui| {
                if s.schedule_events {
                    ui.label(
                        RichText::new("Turn off Run events automatically to use this. An event picked here doesn't run while it is on.")
                            .color(MUTED),
                    );
                }
                ui.add_enabled_ui(!s.schedule_events, |ui| {
                    changed |= manual_event(ui, s);
                });
                let always_enabled = s
                    .events
                    .iter()
                    .filter_map(events::EventRule::mod_id)
                    .any(|id| s.mods.contains(&id) && !s.disabled_mods.contains(&id));
                if always_enabled
                    && banner(
                        ui,
                        WARN,
                        "An event mod is also enabled in Mods. Disable it there if you only want it during the event.",
                        Some("Review mods"),
                    )
                {
                    self.open_page(super::Page::Mods);
                }
            },
        );
        self.keep_edits(
            index,
            base,
            server,
            changed,
            |before, after, stored| put_back!(before, after => stored; schedule_events, events, active_event, manual_event_mod),
        );
        if reset {
            self.dialog = Some(Dialog::ResetEvents(index));
        }
        if self.on_client() {
            ui.colored_label(
                MUTED,
                "To reset event dates or copy the calendar, open Events on the host computer.",
            );
            return;
        }
        if ui
            .add_enabled(
                self.has_other_servers(),
                egui::Button::new("Copy the event schedule to all servers"),
            )
            .on_disabled_hover_text(super::menus::NO_OTHERS)
            .clicked()
        {
            self.copy_to_all(index, "Event schedule", |source, target| {
                target.schedule_events = source.schedule_events;
                events::copy_schedule(&source.events, &mut target.events);
            });
        }
    }

    pub(super) fn schedule_page(&mut self, ui: &mut Ui, index: usize) {
        if self.on_client() && self.client_why("profiles").is_some() {
            self.tab = self.tab.min(2);
            marked_tabs(
                ui,
                &mut self.tab,
                &["Restarts", "Wipes", "Events"],
                &[icon::REFRESH, icon::WARNING, icon::SCHEDULE],
            );
        } else {
            self.tab = self.tab.min(4);
            marked_tabs(
                ui,
                &mut self.tab,
                &["Restarts", "Wipes", "Events", "Calendar", "Export guide"],
                &[icon::REFRESH, icon::WARNING, icon::SCHEDULE, icon::SCHEDULE, icon::DOCUMENT],
            );
        }
        let tab = [Self::restarts_tab, Self::wipes_tab, Self::events_tab, planner::show, guide::show][self.tab];
        egui::ScrollArea::vertical().id_salt(self.tab).auto_shrink(false).show(ui, |ui| {
            if self.on_client() && self.tab >= 3 {
                connected::show(self, ui, index);
            } else {
                tab(self, ui, index);
            }
        });
    }
}

/// Editable list of timed messages. Returns true when anything changed.
fn message_list(ui: &mut Ui, messages: &mut Vec<Message>, next: &[Option<DateTime<Local>>]) -> bool {
    let mut changed = false;
    let mut remove = None;
    let mut add = false;
    let count = messages.len();
    let empty = count == 0;
    if empty {
        card(ui, |ui| {
            ui.label(
                RichText::new("No messages yet. Add a chat message, broadcast or console command, then choose when it runs.").color(MUTED),
            );
            add = icon_button(ui, icon::ADD, "Add a message", Look::Primary).clicked();
        });
    }
    for (i, message) in messages.iter_mut().enumerate() {
        ui.push_id(i, |ui| {
            card(ui, |ui| {
                ui.horizontal(|ui| {
                    let name = ui.add(egui::TextEdit::singleline(&mut message.name).hint_text("Name").desired_width(120.0));
                    changed |= spoken(name, &format!("Message {} name", i + 1)).changed();
                    let hint = if message.rcon { "Console command" } else { "Message to players" };
                    let content = ui.add(
                        egui::TextEdit::singleline(&mut message.text)
                            .hint_text(hint)
                            .desired_width((ui.available_width() - 90.0).max(80.0)),
                    );
                    changed |= spoken(content, &format!("{hint} {}", i + 1)).changed();
                    // Even identical rows must ask again after a removal. An edit can also
                    // turn the same text into a different action, such as a console command.
                    if remove_button(
                        ui,
                        (
                            count,
                            i,
                            &message.name,
                            &message.text,
                            &message.time,
                            message.minutes,
                            message.days,
                            message.fixed_time,
                            message.broadcast,
                            message.rcon,
                            message.send_immediately,
                            message.paused,
                        ),
                    ) {
                        remove = Some(i);
                    }
                });
                letters_note(ui, &[message.text.as_str()]);
                ui.horizontal_wrapped(|ui| {
                    changed |= tick(ui, &mut message.fixed_time, "At a set time").changed();
                    if message.fixed_time {
                        changed |= time_picker(ui, &mut message.time);
                    } else {
                        ui.label("Every");
                        changed |= number(ui, amount(&mut message.minutes).range(1..=1439).suffix(" min")).changed();
                        changed |= tick(ui, &mut message.send_immediately, "Also when the server comes up").changed();
                    }
                    changed |= tick(ui, &mut message.rcon, "Send as a console command").changed();
                    if !message.rcon {
                        changed |= tick(ui, &mut message.broadcast, "Send as a broadcast (big on-screen message)").changed();
                    }
                    changed |= tick(ui, &mut message.paused, "Paused").changed();
                    if message.text.trim().is_empty() {
                        ui.label(RichText::new("Enter text to start sending.").color(MUTED));
                    } else if message.days & schedule::ALL_DAYS == 0 {
                        ui.label(RichText::new("Choose at least one day to send this.").color(WARN));
                    } else if let Some(at) = next.get(i).copied().flatten().filter(|_| !message.paused) {
                        ui.label(RichText::new(format!("Next: {}", when_text(Some(at)))).color(MUTED));
                    }
                });
                changed |= day_picker(ui, &mut message.days);
            });
        });
    }
    if let Some(i) = remove {
        messages.remove(i);
        changed = true;
    }
    if !empty {
        add = icon_button(ui, icon::ADD, "Add a message", Look::Primary).clicked();
    }
    if add {
        messages.push(Message::default());
        changed = true;
    }
    changed
}

/// Chooses one event to run by hand. Mod events add their mod; the others use the event flag.
fn manual_event(ui: &mut Ui, s: &mut Server) -> bool {
    let mut chosen = s.events.iter().position(|e| {
        if e.is_mod {
            e.mod_id().is_some_and(|id| Some(id) == s.manual_event_mod)
        } else {
            !s.active_event.is_empty() && e.code == s.active_event
        }
    });
    let current = chosen.map(|i| s.events[i].name.clone()).or_else(|| {
        s.manual_event_mod
            .map(|id| format!("Event mod {id}"))
            .or_else(|| (!s.active_event.is_empty()).then(|| s.active_event.clone()))
    });
    let mut changed = false;
    egui::ComboBox::from_id_salt("manual-event")
        .selected_text(current.as_deref().unwrap_or("No event"))
        .show_ui(ui, |ui| {
            if ui.selectable_label(current.is_none(), "No event").clicked() {
                changed = current.is_some();
                chosen = None;
            }
            for (i, event) in s.events.iter().enumerate() {
                if (!event.is_mod || event.mod_id().is_some()) && ui.selectable_value(&mut chosen, Some(i), &event.name).changed() {
                    changed = true;
                }
            }
        });
    if !changed {
        return false;
    }
    s.active_event.clear();
    s.manual_event_mod = None;
    if let Some(event) = chosen.map(|i| &s.events[i]) {
        if event.is_mod {
            s.manual_event_mod = event.mod_id();
        } else {
            s.active_event.clone_from(&event.code);
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::supervise::next_restart;

    #[test]
    fn calendar_and_guide_require_profiles_and_start_with_masked_addresses() {
        use crate::ui::tests::{draw_headless, test_app, TALL};
        let ctx = egui::Context::default();
        let mut app = test_app(&ctx);
        app.page = Page::Schedule;
        app.tab = 4;
        app.engine.config().hide_public_ip = true;
        let frame = draw_headless(&ctx, TALL, Vec::new(), &mut |ui| app.schedule_page(ui, 0));
        assert!(frame.text.contains("Community guide"));
        assert!(frame.text.contains("Address masking is on"));
        assert!(!frame.text.contains("Include a public join address"));
        let (mut remote, _commands) = crate::ui::client::live_host(&[], serde_json::json!({}));
        remote.page = Page::Schedule;
        remote.tab = 4;
        let frame = draw_headless(&ctx, TALL, Vec::new(), &mut |ui| remote.schedule_page(ui, 0));
        assert!(!frame.text.contains("Export guide") && !frame.text.contains("Community guide"));
        assert!(remote.tab < 3);
    }

    #[test]
    fn a_host_still_on_last_years_dates_is_not_said_to_have_this_years() {
        use crate::ui::tests::{draw_headless, TALL};
        let ctx = egui::Context::default();
        crate::ui::theme::apply(&ctx);
        let (mut app, _commands) = crate::ui::client::live_host(&[], serde_json::json!({}));
        app.engine.config().servers[0].schedule_events = true;
        app.page = Page::Schedule;
        app.tab = 2;
        let says = |app: &mut App| {
            let text = draw_headless(&ctx, TALL, Vec::new(), &mut |ui| app.page_body(ui, 0)).text;
            assert!(text.contains("ARK moves most events a little each year"), "{text}");
            text.contains("The usual dates are from 2026")
        };
        assert!(says(&mut app));
        for (at, start, end) in [
            (1, (4, 16), (4, 30)),
            (2, (6, 5), (6, 17)),
            (3, (7, 2), (7, 17)),
            (4, (10, 29), (11, 12)),
            (5, (11, 25), (12, 8)),
            (6, (12, 19), (1, 5)),
        ] {
            let mut config = app.engine.config();
            (config.servers[0].events[at].start, config.servers[0].events[at].end) = (start, end);
        }
        assert!(!says(&mut app));
    }

    #[test]
    fn remote_automation_does_not_offer_unavailable_dialogs_or_guess_a_first_wipe() {
        use crate::ui::tests::{draw_headless, TALL};
        let ctx = egui::Context::default();
        crate::ui::theme::apply(&ctx);
        let (mut app, _commands) = crate::ui::client::live_host(&[], serde_json::json!({}));
        app.engine.config().servers[0].schedule_events = true;
        for (page, tab, missing) in [
            (Page::Schedule, 0, "Copy to all servers"),
            (Page::Schedule, 1, "Start wiping on this schedule"),
            (Page::Schedule, 2, "Reset to the 2026 dates"),
            (Page::Messages, 1, "Clear other servers' individual messages..."),
            (Page::Alerts, 0, "Copy these alerts to all servers"),
        ] {
            app.page = page;
            app.tab = tab;
            let frame = draw_headless(&ctx, TALL, Vec::new(), &mut |ui| app.page_body(ui, 0));
            assert!(frame.named(missing).is_none(), "{missing}");
            if page == Page::Schedule && tab == 1 {
                assert!(!frame.text.contains("Suggested first wipe"));
                assert!(frame.text.contains("how often wipes repeat"), "{}", frame.text);
                assert!(frame.named("Clear wild dinos on a timer").is_some());
            }
        }
    }

    #[test]
    fn changing_shared_messages_does_not_submit_unrelated_server_edits() {
        use crate::remote_host::{lock, APP_SETTINGS};
        use crate::ui::tests::{click_named, TALL};
        use serde_json::json;
        let ctx = egui::Context::default();
        crate::ui::theme::apply(&ctx);
        let (mut app, _commands) = crate::ui::client::live_host(&["appSettings", "appSettingsEdit"], json!({}));
        let remote = app.client.as_ref().unwrap().session.view.clone();
        lock(&remote).finish_app_load(Ok(json!({
            "settings":{"app":{"global_messages_enabled":false,"global_messages":[]}},
            "revisions":{"app":"a1"}
        })));
        app.sync_mirror();
        // A mirror field that differs from the last read must stay outside the app draft.
        app.engine.config().servers[0].port = 7799;
        click_named(&ctx, TALL, "Send these on all servers instead of each server's own", &mut |ui| {
            app.scheduled_messages_tab(ui, 0)
        });
        let view = lock(&remote);
        assert_eq!(view.drafts.len(), 1);
        assert_eq!(
            view.draft(APP_SETTINGS, "app", "global_messages_enabled").unwrap().value,
            json!(true)
        );
    }

    #[test]
    fn scheduled_warning_preview_includes_the_start_once_and_excludes_unreachable_steps() {
        let (preview, colour) = scheduled_warning_preview("5, 15, 30, 1, 5", Some(17));
        assert!(preview.contains("15, 5, 1") && !preview.contains("30"), "{preview}");
        assert_eq!(colour, WARN);
        assert_eq!(
            scheduled_warning_preview("1", Some(15)),
            ("Planned warnings with 15, 1 min left.".into(), MUTED)
        );
        assert_eq!(scheduled_warning_preview("bad", Some(15)).1, WARN);
        assert_eq!(scheduled_warning_preview("5", Some(0)).1, WARN);
        assert!(scheduled_warning_preview("10 5", None).0.contains("10, 5"));
    }

    #[test]
    fn staggered_times_wrap_past_midnight() {
        assert_eq!(shift_time_by_days("04:00", 30), (0, "04:30".to_string()));
        assert_eq!(shift_time_by_days("23:50", 20), (1, "00:10".to_string()));
        assert_eq!(shift_time_by_days("00:10", -20), (-1, "23:50".to_string()));
    }

    #[test]
    fn only_picking_a_month_moves_the_day() {
        assert_eq!(day_after_month_pick((2, 31), false), (2, 31), "a loaded date is left as saved");
        assert_eq!(day_after_month_pick((2, 31), true), (2, 29));
        assert_eq!(day_after_month_pick((3, 31), true), (3, 31));
    }

    #[test]
    fn staggering_across_midnight_moves_the_days_too() {
        let monday = 0b000_0001;
        let at = |text: &str| schedule::manual_times(&[text.to_string()])[0];
        let list = |texts: &[&str]| -> Vec<TimeDelta> { texts.iter().map(|t| at(t)).collect() };
        let words = |texts: &[&str]| texts.iter().map(|t| t.to_string()).collect::<Vec<_>>();
        // Monday 23:50 plus 20 minutes is Tuesday 00:10, not Monday morning.
        assert_eq!(
            shifted_schedule(monday, &list(&["23:50"]), 20),
            Some((0b000_0010, words(&["00:10"])))
        );
        // Sunday rolls round to Monday.
        assert_eq!(
            shifted_schedule(0b100_0000, &list(&["23:50", "23:55"]), 20),
            Some((monday, words(&["00:10", "00:15"])))
        );
        // Times that stay in their day leave the days alone.
        assert_eq!(
            shifted_schedule(monday, &list(&["04:00", "12:00"]), 30),
            Some((monday, words(&["04:30", "12:30"])))
        );
        // Only one of two times crossing midnight can't be said with one set of days, unless every day is on.
        assert_eq!(shifted_schedule(monday, &list(&["23:50", "12:00"]), 20), None);
        assert_eq!(
            shifted_schedule(schedule::ALL_DAYS, &list(&["23:50", "12:00"]), 20),
            Some((schedule::ALL_DAYS, words(&["00:10", "12:20"])))
        );
        assert_eq!(shifted_schedule(monday, &[], 20), Some((monday, Vec::new())));
    }

    #[test]
    fn w1_a_copied_wipe_date_is_never_due_already() {
        let today = Local::now().date_naive();
        for (date, due) in [(today.to_string(), true), ("2026-01-01".into(), true), ("2099-01-01".into(), false)] {
            let source = Server {
                next_wipe: Some(date.clone()),
                ..Server::default()
            };
            let mut target = Server::default();
            copy_wipe_schedule(&source, &mut target);
            let copied = target.next_wipe.unwrap();
            assert_eq!((copied > today.to_string(), copied != date), (true, due), "{date}");
        }
    }

    #[test]
    fn l1_copying_a_due_wipe_keeps_those_set_for_it_and_names_the_rest() {
        let today = Local::now().date_naive().to_string();
        let source = Server {
            name: "Source".into(),
            next_wipe: Some(today.clone()),
            ..Server::default()
        };
        let mut same = Server {
            name: "Same".into(),
            next_wipe: Some(today.clone()),
            ..Server::default()
        };
        let mut wiped = Server {
            name: "Wiped".into(),
            next_wipe: Some("2099-01-01".into()),
            ..Server::default()
        };
        let mut off = Server {
            name: "Off".into(),
            ..Server::default()
        };
        for target in [&mut same, &mut wiped, &mut off] {
            copy_wipe_schedule(&source, target);
        }
        assert_eq!(same.next_wipe, source.next_wipe, "its own wipe today still goes ahead");
        assert!(wiped.next_wipe > source.next_wipe && off.next_wipe > source.next_wipe);
        let note = copied_wipe_note(&source, [&same, &wiped, &off]);
        assert!(note.contains("Wiped and Off") && !note.contains("Same"), "{note}");
        assert_eq!(copied_wipe_note(&source, [&same]), "");
        assert_eq!(copied_wipe_note(&Server::default(), [&Server::default()]), "");
    }

    #[test]
    fn copying_wipes_adds_only_the_needed_restart_day() {
        let sunday = schedule::wipe_day_bit(0);
        let wednesday = schedule::wipe_day_bit(3);
        let mut source = Server {
            next_wipe: Some("2099-11-08".into()),
            wipe_day: 0,
            restart_days: sunday,
            wipe_frequency: 3,
            ..Server::default()
        };
        let mut target = Server {
            restart_days: wednesday,
            restart_enabled: true,
            restart_time: "07:00".into(),
            ..Server::default()
        };
        copy_wipe_schedule(&source, &mut target);
        assert_eq!(target.restart_days, wednesday | sunday);
        assert!(target.restart_enabled);
        assert_eq!(target.restart_time, "07:00");
        assert_eq!(target.next_wipe, source.next_wipe);
        assert_eq!(target.wipe_frequency, 3);
        source.next_wipe = None;
        source.wipe_day = 4;
        copy_wipe_schedule(&source, &mut target);
        assert_eq!(target.restart_days, wednesday | sunday, "an inactive wipe does not add a restart");
        assert!(target.next_wipe.is_none());
    }

    use crate::ui::tests::{click_named, click_pos, confirm_named, dialog_frames, draw_headless, test_app, TALL};

    /// A date at least a week off, its restart-day bit, and the bit of the day after it.
    fn wipe_friday() -> (NaiveDate, u8, u8) {
        let date = schedule::next_wipe(Local::now().date_naive(), 5, 1, true);
        (date, schedule::wipe_day_bit(5), schedule::wipe_day_bit(6))
    }

    /// Two servers: the first restarts daily at 04:00 but on Fridays, the second on Fridays at 05:00 with a wipe set for one.
    fn wiping_pair(app: &mut App) -> (NaiveDate, u8) {
        let (date, friday, _) = wipe_friday();
        let mut config = app.engine.config();
        let source = Server {
            restart_enabled: true,
            restart_days: schedule::ALL_DAYS & !friday,
            auto_times: false,
            manual_times: vec!["04:00".into()],
            ..config.servers[0].clone()
        };
        config.servers[0] = source;
        let target = &mut config.servers[1];
        (target.restart_enabled, target.restart_days, target.auto_times) = (true, friday, false);
        target.manual_times = vec!["05:00".into()];
        (target.wipe_day, target.next_wipe) = (5, Some(date.to_string()));
        (date, friday)
    }

    fn tick_all(app: &mut App) {
        if let Some(Dialog::CopyToAll { targets, .. }) = &mut app.dialog {
            targets.iter_mut().for_each(|target| target.2 = true);
        }
    }

    fn open_copy(app: &mut App, staggered: bool) {
        if staggered {
            app.stagger_now();
        } else {
            app.copy_schedule(0);
        }
        tick_all(app);
    }

    #[test]
    fn a_copied_schedule_keeps_the_restart_day_of_a_wipe_that_is_set() {
        for staggered in [false, true] {
            let ctx = egui::Context::default();
            let mut app = test_app(&ctx);
            let (date, friday) = wiping_pair(&mut app);
            if staggered {
                app.dialog = Some(Dialog::Stagger {
                    index: 0,
                    cluster_only: false,
                });
            } else {
                app.copy_schedule(0);
                tick_all(&mut app);
            }
            let (said, _) = confirm_named(&ctx, &mut app, "Copy");
            let target = app.engine.server(1).unwrap();
            assert_eq!(target.manual_times, [if staggered { "04:30" } else { "04:00" }], "copied");
            assert_eq!(
                target.restart_days,
                schedule::ALL_DAYS,
                "the wipe on {date} keeps its restart day (staggered: {staggered})"
            );
            assert_ne!(target.restart_days & friday, 0);
            assert!(
                said.contains("Ragnarok Cluster") && said.contains("Now Fri at 05:00"),
                "the days replaced are named: {said}"
            );
        }
    }

    #[test]
    fn a_schedule_that_would_strand_a_wipe_is_not_copied_there() {
        for staggered in [false, true] {
            for no_times in [false, true] {
                let ctx = egui::Context::default();
                let mut app = test_app(&ctx);
                wiping_pair(&mut app);
                {
                    let source = &mut app.engine.config().servers[0];
                    source.restart_enabled = no_times;
                    if no_times {
                        source.manual_times.clear();
                    }
                }
                open_copy(&mut app, staggered);
                let drawn = dialog_frames(&ctx, &mut app);
                // Whatever the pop-up offers is pressed.
                if drawn.named("Copy").is_some_and(|node| !node.2) {
                    confirm_named(&ctx, &mut app, "Copy");
                }
                let target = app.engine.server(1).unwrap();
                assert!(
                    target.restart_enabled && target.manual_times == ["05:00"],
                    "left alone (staggered: {staggered}, no times: {no_times})"
                );
                assert!(
                    drawn.text.contains("wipe") && drawn.text.contains("no longer run"),
                    "{}",
                    drawn.text
                );
            }
        }
    }

    #[test]
    fn a_schedule_that_would_set_a_wipe_running_says_so_and_asks_twice() {
        for staggered in [false, true] {
            let ctx = egui::Context::default();
            let mut app = test_app(&ctx);
            let (date, _) = wiping_pair(&mut app);
            app.engine.config().servers[0].restart_days = schedule::ALL_DAYS;
            app.engine.config().servers[1].restart_enabled = false;
            open_copy(&mut app, staggered);
            let before = dialog_frames(&ctx, &mut app);
            click_named(&ctx, TALL, "Copy", &mut |ui| app.show_dialog(ui.ctx()));
            assert!(
                !app.engine.config().servers[1].restart_enabled,
                "one click sets no wipe running (staggered: {staggered})"
            );
            assert!(
                before.text.contains(&format!(
                    "Ragnarok Cluster: every day at {}",
                    if staggered { "04:30" } else { "04:00" }
                )),
                "{}",
                before.text
            );
            assert!(
                before.text.contains(&date_text(date)) && before.text.contains("wipe running on Ragnarok Cluster"),
                "{}",
                before.text
            );
            let armed = dialog_frames(&ctx, &mut app);
            let again = armed
                .nodes
                .iter()
                .find(|node| node.1.contains("wipe 1 server"))
                .expect("the armed button says wipe")
                .1
                .clone();
            click_named(&ctx, TALL, &again, &mut |ui| app.show_dialog(ui.ctx()));
            assert!(app.engine.config().servers[1].restart_enabled);
        }
    }

    #[test]
    fn a_past_wipe_date_still_counts_as_a_wipe_the_copy_sets_running() {
        let yesterday = Local::now().date_naive() - TimeDelta::days(1);
        for staggered in [false, true] {
            let ctx = egui::Context::default();
            let mut app = test_app(&ctx);
            wiping_pair(&mut app);
            app.engine.config().servers[0].restart_days = schedule::ALL_DAYS;
            let next = {
                let target = &mut app.engine.config().servers[1];
                (target.restart_enabled, target.next_wipe) = (false, Some(yesterday.to_string()));
                schedule::next_wipe(Local::now().date_naive(), target.wipe_day, target.wipe_frequency, target.wipe_weeks)
            };
            open_copy(&mut app, staggered);
            let said = dialog_frames(&ctx, &mut app).text;
            assert!(
                said.contains("wipe running on Ragnarok Cluster") && said.contains(&date_text(next)),
                "staggered {staggered}: {said}"
            );
            let (_, again) = confirm_named(&ctx, &mut app, "Copy");
            assert!(again.is_some_and(|again| again.contains("wipe 1 server")));
        }
    }

    #[test]
    fn a_coming_date_on_a_day_the_copy_leaves_off_still_counts_as_a_wipe() {
        // A Wednesday was picked for the next wipe of a server that wipes on Fridays.
        let date = schedule::next_wipe(Local::now().date_naive(), 3, 1, true);
        let wednesday = schedule::wipe_day_bit(3);
        let target = Server {
            name: "T".into(),
            wipe_day: 5,
            wipe_weeks: true,
            wipe_frequency: 1,
            next_wipe: Some(date.to_string()),
            auto_times: false,
            manual_times: vec!["05:00".into()],
            ..Server::default()
        };
        let source = Server {
            restart_enabled: true,
            restart_days: schedule::ALL_DAYS & !wednesday,
            auto_times: false,
            manual_times: vec!["04:00".into()],
            ..Server::default()
        };
        for minutes in [None, Some(30)] {
            let copy = ScheduleCopy::plan(1, &source, std::sync::Arc::new(target.clone()), minutes, Local::now(), 0);
            let friday = schedule::next_wipe(date, 5, 1, true);
            assert_eq!(copy.arms, Some(friday), "{minutes:?}: {}", copy.line());
        }
        // With restarts off it stays dormant, and that is no wipe set running.
        let off = Server {
            restart_enabled: false,
            ..source
        };
        let copy = ScheduleCopy::plan(1, &off, std::sync::Arc::new(target), None, Local::now(), 0);
        assert!(copy.copies() && copy.arms.is_none(), "{}", copy.line());
    }

    #[test]
    fn a_past_wipe_date_keeps_the_day_it_is_moved_on_to() {
        let today = Local::now().date_naive();
        for staggered in [false, true] {
            for date in [today - TimeDelta::days(1), today] {
                let ctx = egui::Context::default();
                let mut app = test_app(&ctx);
                let (_, friday) = wiping_pair(&mut app);
                {
                    let target = &mut app.engine.config().servers[1];
                    // Today has nothing left to run it in, as its day is off.
                    target.next_wipe = Some(date.to_string());
                    target.restart_days = if date == today {
                        (schedule::ALL_DAYS & !day_bit(today)) | friday
                    } else {
                        friday
                    };
                    if date == today {
                        target.manual_times = vec!["00:00".into()];
                    }
                }
                open_copy(&mut app, staggered);
                confirm_named(&ctx, &mut app, "Copy");
                let target = app.engine.server(1).unwrap();
                assert_eq!(target.manual_times, [if staggered { "04:30" } else { "04:00" }], "copied");
                assert_ne!(
                    target.restart_days & friday,
                    0,
                    "the wipe moved on to a Friday keeps that day (staggered {staggered}, {date})"
                );
            }
        }
    }

    #[test]
    fn a_wipe_the_copy_would_run_today_is_said() {
        let now = Local::now();
        let target = Server {
            name: "T".into(),
            wipe_day: 5,
            next_wipe: Some(now.date_naive().to_string()),
            ..Server::default()
        };
        let midnight = now
            .date_naive()
            .and_time(NaiveTime::MIN)
            .and_local_timezone(Local)
            .earliest()
            .unwrap();
        let source = Server {
            restart_enabled: true,
            restart_days: schedule::ALL_DAYS,
            auto_times: false,
            manual_times: vec!["23:00".into()],
            ..Server::default()
        };
        let copy = ScheduleCopy::plan(1, &source, std::sync::Arc::new(target.clone()), None, midnight, 0);
        assert_eq!(copy.arms, Some(now.date_naive()), "{}", copy.line());
        // One that runs today and would only run on its next date is left alone.
        let running = Server {
            restart_enabled: true,
            restart_days: schedule::ALL_DAYS,
            auto_times: false,
            manual_times: vec!["23:30".into()],
            ..target
        };
        let early = Server {
            manual_times: vec!["01:00".into()],
            ..source
        };
        let noon = midnight + TimeDelta::hours(12);
        let copy = ScheduleCopy::plan(1, &early, std::sync::Arc::new(running), None, noon, 0);
        assert!(!copy.copies() && copy.line().contains("no longer run"), "{}", copy.line());
    }

    #[test]
    fn a_server_with_no_restart_times_is_not_said_to_be_wiped() {
        let (date, ..) = wipe_friday();
        let source = Server {
            wipe_day: 5,
            next_wipe: Some(date.to_string()),
            ..Server::default()
        };
        let target = Server {
            name: "Bare".into(),
            restart_enabled: true,
            auto_times: false,
            manual_times: vec![],
            ..Server::default()
        };
        let (lines, wipes) = wipe_copy_lines(&source, [&target]);
        assert!(
            wipes && lines[0].contains("no restart times") && !lines[0].contains("is wiped"),
            "{lines:?}"
        );
    }

    #[test]
    fn changing_a_wipe_preview_requires_a_new_confirmation() {
        let ctx = egui::Context::default();
        let mut app = test_app(&ctx);
        let (date, _, _) = wipe_friday();
        app.engine.config().servers[0].next_wipe = Some(date.to_string());
        app.copy_to_all(0, WIPE_SCHEDULE, copy_wipe_schedule);
        tick_all(&mut app);
        dialog_frames(&ctx, &mut app);
        click_named(&ctx, TALL, "Copy", &mut |ui| app.show_dialog(ui.ctx()));
        assert!(dialog_frames(&ctx, &mut app).text.contains("Copy, and wipe"));
        app.engine.config().servers[0].next_wipe = Some((date + TimeDelta::days(7)).to_string());
        app.profile_touched();
        assert!(dialog_frames(&ctx, &mut app).named("Copy").is_some());
        assert!(app.engine.config().servers[1].next_wipe.is_none());
    }

    #[test]
    fn copying_wipes_names_each_server_its_date_and_asks_twice() {
        let ctx = egui::Context::default();
        let mut app = test_app(&ctx);
        app.engine.add_server(Server {
            name: "Aberration".into(),
            endpoint: crate::config::new_id(),
            ..Server::default()
        });
        let (date, friday, _) = wipe_friday();
        {
            let mut config = app.engine.config();
            (config.servers[0].wipe_day, config.servers[0].next_wipe) = (5, Some(date.to_string()));
            config.servers[1].restart_enabled = true;
        }
        app.copy_to_all(0, "Wipe schedule", copy_wipe_schedule);
        let drawn = dialog_frames(&ctx, &mut app);
        assert!(
            drawn.named("Copy").is_some_and(|node| node.2),
            "no server is ticked until one is chosen"
        );
        tick_all(&mut app);
        let said = dialog_frames(&ctx, &mut app).text;
        assert!(
            said.contains(&format!("Ragnarok Cluster: the world is wiped on {}", date_text(date))),
            "{said}"
        );
        assert!(
            said.contains(&format!("Aberration: a wipe is set for {}", date_text(date))) && said.contains("deletes the world"),
            "{said}"
        );
        click_named(&ctx, TALL, "Copy", &mut |ui| app.show_dialog(ui.ctx()));
        assert!(app.engine.config().servers[1].next_wipe.is_none(), "one click sets no wipe");
        let armed = dialog_frames(&ctx, &mut app);
        let again = armed
            .nodes
            .iter()
            .find(|node| node.1.contains("wipe 2 servers"))
            .expect("the armed button says wipe")
            .1
            .clone();
        click_named(&ctx, TALL, &again, &mut |ui| app.show_dialog(ui.ctx()));
        let config = app.engine.config();
        assert_eq!(config.servers[1].next_wipe, Some(date.to_string()));
        assert_ne!(config.servers[1].restart_days & friday, 0);
    }

    #[test]
    fn cancelling_wipes_by_a_copy_is_said() {
        let source = Server::default();
        let (date, ..) = wipe_friday();
        let wiping = Server {
            name: "Wiping".into(),
            next_wipe: Some(date.to_string()),
            ..Server::default()
        };
        let (lines, wipes) = wipe_copy_lines(&source, [&wiping]);
        assert!(!wipes && lines[0].contains("Wiping") && lines[0].contains("cancelled"), "{lines:?}");
    }

    #[test]
    fn a_gap_that_wraps_round_is_warned_about() {
        let source = Server {
            restart_enabled: true,
            auto_times: true,
            restart_time: "04:00".into(),
            restarts_per_day: 4,
            ..Server::default()
        };
        assert_eq!(
            widest_gap(&source, 6),
            Some(59),
            "60 minutes would bring the sixth back to the source's times"
        );
        assert_eq!(widest_gap(&source, 5), Some(71));
        let daily = Server {
            restarts_per_day: 1,
            ..source.clone()
        };
        assert_eq!(widest_gap(&daily, 12), Some(119));
        let typed = Server {
            auto_times: false,
            manual_times: vec!["04:00".into(), "04:10".into()],
            ..source.clone()
        };
        assert_eq!(widest_gap(&typed, 20), Some(0));
        assert_eq!(
            widest_gap(
                &Server {
                    manual_times: vec![],
                    ..typed
                },
                2
            ),
            None
        );
        let ctx = egui::Context::default();
        let mut app = test_app(&ctx);
        app.engine.config().servers[0] = Server {
            restarts_per_day: 24,
            name: "The Island PvE".into(),
            ..source
        };
        app.schedule_gap = 60;
        app.stagger_now();
        let said = dialog_frames(&ctx, &mut app).text;
        assert!(said.contains("59 minutes apart is the most"), "{said}");
    }

    #[test]
    fn both_copies_carry_the_same_choices_and_no_mod_option() {
        for staggered in [false, true] {
            let source = Server {
                restart_enabled: true,
                respawn_after_restart: true,
                warning_times: "60,5".into(),
                restart_update: true,
                reset_mods_on_restart: true,
                manual_times: vec!["04:00".into()],
                ..Server::default()
            };
            let mut target = Server::default();
            if staggered {
                assert!(stagger_onto(&source, &mut target, 30));
            } else {
                copy_schedule_onto(&source, &mut target);
            }
            assert!(target.respawn_after_restart && target.restart_update, "staggered: {staggered}");
            assert_eq!(target.warning_times, "60,5", "staggered: {staggered}");
            assert!(!target.reset_mods_on_restart, "a Mods page option (staggered: {staggered})");
        }
    }

    /// Clicks the button `name` that is `nth` from the top of the page.
    fn click_nth(ctx: &egui::Context, name: &str, nth: usize, draw: &mut dyn FnMut(&mut Ui)) {
        let mut found: Vec<egui::Pos2> = draw_headless(ctx, TALL, Vec::new(), draw)
            .nodes
            .iter()
            .filter(|node| node.1 == name)
            .filter_map(|node| node.3)
            .map(|rect| rect.center())
            .collect();
        found.sort_by(|a, b| a.y.total_cmp(&b.y));
        click_pos(ctx, TALL, found[nth], draw);
    }

    #[test]
    fn a_first_click_on_remove_does_not_pass_to_another_row() {
        for messages in [false, true] {
            let ctx = egui::Context::default();
            let mut app = test_app(&ctx);
            {
                let server = &mut app.engine.config().servers[0];
                (server.restart_enabled, server.auto_times) = (true, false);
                server.manual_times = ["01:00", "02:00", "03:00", "03:00"].map(String::from).to_vec();
                server.messages = ["one", "two", "three", "three"]
                    .map(|text| Message {
                        text: text.into(),
                        ..Message::default()
                    })
                    .to_vec();
            }
            let mut draw = |ui: &mut Ui| {
                if messages {
                    app.scheduled_messages_tab(ui, 0)
                } else {
                    app.schedule_page(ui, 0)
                }
            };
            click_nth(&ctx, "Remove", 2, &mut draw);
            click_nth(&ctx, "Remove", 1, &mut draw);
            for _ in 0..4 {
                draw_headless(&ctx, TALL, Vec::new(), &mut draw);
            }
            // The second row's armed button is the upper of the two.
            click_nth(&ctx, "Remove it", 0, &mut draw);
            let left = draw_headless(&ctx, TALL, Vec::new(), &mut draw);
            assert_eq!(
                left.nodes.iter().filter(|node| node.1 == "Remove").count(),
                3,
                "the row now third isn't armed (messages: {messages})"
            );
            let server = app.engine.server(0).unwrap();
            assert_eq!(server.manual_times.len() + server.messages.len(), 7, "only the second row went");
        }
    }

    #[test]
    fn the_first_wipe_can_be_set_for_a_chosen_day() {
        let ctx = egui::Context::default();
        let mut app = test_app(&ctx);
        let soon = Local::now().date_naive() + TimeDelta::days(2);
        {
            let server = &mut app.engine.config().servers[0];
            (server.restart_enabled, server.restart_days, server.auto_times) = (true, 0, true);
        }
        app.dialog = Some(Dialog::StartWipes {
            index: 0,
            first: Some((soon.month(), soon.day())),
        });
        let (said, again) = confirm_named(&ctx, &mut app, "Start wiping");
        assert!(
            said.contains("Start wiping The Island PvE?") && said.contains(&date_text(soon)) && said.contains("also enables restarts on"),
            "{said}"
        );
        assert_eq!(again.as_deref(), Some("Wipe The Island PvE"));
        let server = app.engine.server(0).unwrap();
        assert_eq!(server.next_wipe, Some(soon.to_string()));
        assert_ne!(server.restart_days & day_bit(soon), 0, "it needs a restart that day");
        assert_eq!(
            coming_date(NaiveDate::from_ymd_opt(2026, 11, 25).unwrap(), (2, 29)),
            None,
            "neither year has one"
        );
        assert_eq!(
            coming_date(NaiveDate::from_ymd_opt(2026, 11, 25).unwrap(), (1, 3)),
            NaiveDate::from_ymd_opt(2027, 1, 3)
        );
        let late = Server {
            restart_enabled: true,
            auto_times: false,
            manual_times: vec!["00:00".into()],
            ..Server::default()
        };
        let today = Local::now();
        assert!(
            wipe_date_problem(&late, today.date_naive(), today, 0).is_some(),
            "nothing is left of today for it"
        );
    }

    #[test]
    fn the_settings_are_not_held_while_the_schedule_pages_are_laid_out() {
        let ctx = egui::Context::default();
        let mut app = test_app(&ctx);
        for tab in 0..4 {
            app.tab = tab;
            crate::hang::drawing::rows();
            draw_headless(&ctx, TALL, Vec::new(), &mut |ui| {
                if tab < 3 {
                    app.schedule_page(ui, 0)
                } else {
                    app.scheduled_messages_tab(ui, 0)
                }
            });
            let (rows, held) = crate::hang::drawing::rows();
            assert!(
                rows > 0 && held == 0,
                "tab {tab}: {held} of {rows} rows were laid out with the settings held"
            );
        }
        // What is ticked still reaches the settings, and a change made meanwhile by something else is kept.
        app.tab = 0;
        draw_headless(&ctx, TALL, Vec::new(), &mut |ui| app.schedule_page(ui, 0));
        app.engine.config().servers[0].next_wipe = Some("2099-01-01".into());
        let was = app.engine.server(0).unwrap().restart_enabled;
        click_named(&ctx, TALL, "Restart on a schedule", &mut |ui| app.schedule_page(ui, 0));
        let server = app.engine.server(0).unwrap();
        assert_eq!((server.restart_enabled, server.next_wipe.as_deref()), (!was, Some("2099-01-01")));
    }

    #[test]
    fn moving_a_live_wipe_asks_twice() {
        let ctx = egui::Context::default();
        let mut app = test_app(&ctx);
        let (date, friday, _) = wipe_friday();
        {
            let server = &mut app.engine.config().servers[0];
            (server.wipe_day, server.next_wipe) = (5, Some(date.to_string()));
            (server.wipe_weeks, server.wipe_frequency) = (true, 1);
            (server.restart_enabled, server.restart_days, server.auto_times) = (true, friday, true);
        }
        app.tab = 1;
        let page = |app: &mut App| drop(draw_headless(&ctx, TALL, Vec::new(), &mut |ui| app.schedule_page(ui, 0)));
        page(&mut app);
        click_named(&ctx, TALL, "month", &mut |ui| app.schedule_page(ui, 0));
        click_named(&ctx, TALL, "Confirm", &mut |ui| app.schedule_page(ui, 0));
        assert_eq!(
            app.engine.server(0).unwrap().next_wipe,
            Some(date.to_string()),
            "one click moves no wipe"
        );
        for _ in 0..4 {
            page(&mut app);
        }
        let moved = schedule::next_wipe(Local::now().date_naive(), 5, 1, false);
        click_named(&ctx, TALL, &format!("Wipe on {}", date_text(moved)), &mut |ui| {
            app.schedule_page(ui, 0)
        });
        assert_eq!(app.engine.server(0).unwrap().next_wipe, Some(moved.to_string()));
    }

    #[test]
    fn countdowns_switched_off_for_every_stop_are_said_on_the_schedule() {
        let ctx = egui::Context::default();
        let mut app = test_app(&ctx);
        let page = |app: &mut App| draw_headless(&ctx, TALL, Vec::new(), &mut |ui| app.schedule_page(ui, 0)).text;
        assert!(!page(&mut app).contains("Countdowns are switched off"));
        app.engine.config().stop_countdown = false;
        assert!(page(&mut app).contains("Countdowns are switched off in Stop options"));
        click_named(&ctx, TALL, "Stop options", &mut |ui| app.schedule_page(ui, 0));
        assert!(matches!(app.dialog, Some(Dialog::Stop(_))));
    }

    impl App {
        fn stagger_now(&mut self) {
            self.dialog = Some(Dialog::Stagger {
                index: 0,
                cluster_only: false,
            });
        }
    }

    /// The first nine restarts from a fixed Sunday midnight, as the scheduler works them out.
    fn restarts_in_a_fortnight(server: &Server) -> Vec<DateTime<Local>> {
        use chrono::TimeZone;
        let mut at = Local.with_ymd_and_hms(2031, 1, 5, 0, 0, 0).unwrap();
        let mut found = Vec::new();
        while let Some(next) = next_restart(server, at, 0).filter(|_| found.len() < 9) {
            found.push(next);
            at = next;
        }
        found
    }

    #[test]
    fn an_empty_schedule_is_copied_not_called_a_midnight_crossing() {
        let source = Server {
            restart_enabled: false,
            auto_times: false,
            manual_times: vec![],
            restart_days: 0b000_0101,
            ..Server::default()
        };
        let mut target = Server {
            restart_enabled: true,
            auto_times: true,
            restart_time: "05:00".into(),
            ..Server::default()
        };
        assert!(stagger_onto(&source, &mut target, 20), "nothing to move is not a failure");
        assert!(!target.restart_enabled && !target.auto_times && target.manual_times.is_empty());
        assert_eq!(target.restart_days, 0b000_0101);
        assert!(
            next_restart(&target, Local::now(), 0).is_none(),
            "the target no longer runs its old schedule"
        );
    }

    #[test]
    fn stagger_uses_the_times_the_scheduler_uses() {
        let monday = 0b000_0001;
        // Evenly spaced twice a day from 11:50 is 11:50 and 23:50 on Mondays; the typed list is not in use.
        let generated = Server {
            restart_enabled: true,
            restart_days: monday,
            auto_times: true,
            restart_time: "11:50".into(),
            restarts_per_day: 2,
            manual_times: vec![],
            ..Server::default()
        };
        let mut target = Server::default();
        assert!(
            !stagger_onto(&generated, &mut target, 20),
            "12:10 Monday and 00:10 Tuesday can't share one set of days"
        );
        assert!(!target.restart_enabled, "an unrepresentable shift leaves the target as it was");
        // A representable manual shift is not blocked by the unused base time, which would cross midnight.
        let manual = Server {
            restart_enabled: true,
            restart_days: monday,
            auto_times: false,
            restart_time: "23:50".into(),
            manual_times: vec!["12:00".into()],
            ..Server::default()
        };
        assert!(stagger_onto(&manual, &mut target, 20));
        assert_eq!(target.manual_times, ["12:20"]);
        // A pair that all crosses midnight moves to Tuesday, and the scheduler agrees.
        let late = Server {
            manual_times: vec!["23:50".into()],
            restart_time: "04:00".into(),
            ..manual
        };
        assert!(stagger_onto(&late, &mut target, 20));
        assert_eq!(target.restart_days, 0b000_0010);
        let moved = restarts_in_a_fortnight(&target);
        assert!(!moved.is_empty());
        assert!(
            moved
                .iter()
                .all(|at| at.weekday() == chrono::Weekday::Tue && at.format("%H:%M").to_string() == "00:10"),
            "{moved:?}"
        );
        // The generated mode shifts its first time and keeps the count.
        let evening = Server {
            restart_time: "20:00".into(),
            restarts_per_day: 3,
            ..generated
        };
        let mut copy = Server::default();
        assert!(stagger_onto(&evening, &mut copy, 30));
        let was: Vec<_> = restarts_in_a_fortnight(&evening)
            .iter()
            .map(|at| *at + TimeDelta::minutes(30))
            .collect();
        assert_eq!(restarts_in_a_fortnight(&copy), was);
    }

    #[test]
    fn wipe_date_problem_handles_midnight_wraparound_for_countdown() {
        use chrono::TimeZone;
        let now = Local.with_ymd_and_hms(2026, 6, 10, 23, 50, 0).single().unwrap();
        let tomorrow = NaiveDate::from_ymd_opt(2026, 6, 11).unwrap();
        let server = Server {
            restart_enabled: true,
            restart_days: day_bit(tomorrow),
            auto_times: false,
            manual_times: vec!["00:05".into()],
            ..Server::default()
        };
        assert!(
            wipe_date_problem(&server, tomorrow, now, 30).is_some(),
            "00:05 tomorrow with 30m countdown at 23:50 today has already missed its window"
        );
        assert!(
            wipe_date_problem(&server, tomorrow, now, 10).is_none(),
            "00:05 tomorrow with 10m countdown at 23:50 today still fits"
        );
    }

    #[test]
    fn cancelling_wipes_clears_pending_wipe_draft() {
        let ctx = egui::Context::default();
        let mut app = test_app(&ctx);
        let (date, friday, _) = wipe_friday();
        {
            let server = &mut app.engine.config().servers[0];
            (server.wipe_day, server.next_wipe) = (5, Some(date.to_string()));
            (server.wipe_weeks, server.wipe_frequency) = (true, 1);
            (server.restart_enabled, server.restart_days, server.auto_times) = (true, friday, true);
        }
        app.tab = 1;
        draw_headless(&ctx, TALL, Vec::new(), &mut |ui| app.schedule_page(ui, 0));
        click_named(&ctx, TALL, "month", &mut |ui| app.schedule_page(ui, 0));
        let before_cancel = draw_headless(&ctx, TALL, Vec::new(), &mut |ui| app.schedule_page(ui, 0));
        assert!(before_cancel.named("Confirm").is_some(), "unconfirmed draft should show Confirm");
        click_named(&ctx, TALL, "Cancel wipes", &mut |ui| app.schedule_page(ui, 0));
        assert!(app.engine.server(0).unwrap().next_wipe.is_none());
        let after_cancel = draw_headless(&ctx, TALL, Vec::new(), &mut |ui| app.schedule_page(ui, 0));
        assert!(
            after_cancel.named("Confirm").is_none() && after_cancel.named("Start wiping on this schedule").is_some(),
            "cancelling wipes must clear the stale unconfirmed draft"
        );
    }
}
