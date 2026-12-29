//! Rate and tuning payloads offered to the game over its local HTTP endpoints.
use crate::config::{DynamicProfile, Server};
use crate::events;
use crate::ini;
use crate::schedule;
use chrono::{DateTime, Datelike, Days, Local, NaiveDate, NaiveDateTime, NaiveTime, Offset, TimeDelta, TimeZone, Timelike};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant, SystemTime};

/// One period across joined days. Kind 0, the daily window, is what older settings hold.
pub const KIND_JOINED: u8 = 1;
pub const KIND_ONE_OFF: u8 = 2;
/// How far apart the days of one joined period can be looked for.
const JOIN_DAYS: u64 = 70;
const WHOLE_DATE_LENGTH: usize = 10;
const OVERLAP_DAYS: i64 = 14;
const MAX_OVERLAPS: usize = 10;

/// When something starts and ends.
pub type Window = (NaiveDateTime, NaiveDateTime);

fn parse_date(text: &str) -> Option<NaiveDate> {
    NaiveDate::parse_from_str(text.trim(), "%Y-%m-%d").ok()
}

/// Tracks a particular set of rates until the game fetches that exact response.
#[derive(Default)]
pub(crate) struct Delivery {
    generation: u64,
    target: Option<String>,
    profiles: Vec<String>,
    received: bool,
    pub confirmed_profiles: Vec<String>,
}

impl Delivery {
    pub fn target(&mut self, text: String, profiles: Vec<String>) -> u64 {
        if self.target.as_ref() != Some(&text) || self.profiles != profiles {
            self.generation = self.generation.wrapping_add(1);
            self.target = Some(text);
            self.profiles = profiles;
            self.received = false;
        }
        self.generation
    }

    pub fn generation(&self) -> u64 {
        self.generation
    }

    pub fn published(&self) -> Option<&str> {
        self.target.as_deref()
    }

    /// A complete write of the current response, not confirmation of in-game application.
    pub fn fetched(&mut self, generation: u64, text: &str) -> bool {
        if generation != self.generation || self.target.as_deref() != Some(text) {
            return false;
        }
        self.received = true;
        self.confirmed_profiles.clone_from(&self.profiles);
        true
    }

    pub fn confirmed(&self) -> bool {
        self.received
    }

    pub fn clear(&mut self) {
        if self.target.take().is_some() {
            self.generation = self.generation.wrapping_add(1);
        }
        self.profiles.clear();
        self.received = false;
        self.confirmed_profiles.clear();
    }

    /// A stopped game has no rates to reset. An active game must fetch the return first.
    pub fn may_cleanup(&self, stopped: bool) -> bool {
        stopped || self.confirmed()
    }
}

/// Plain descriptions of what's wrong with a timed profile.
pub fn profile_problems(profile: &DynamicProfile) -> Vec<String> {
    // A period across days has no dates of its own to go wrong.
    let dates = if profile.kind == KIND_JOINED {
        Vec::new()
    } else {
        vec![&profile.start_date, &profile.end_date]
    };
    let mut problems: Vec<String> = dates
        .into_iter()
        .filter(|date| !date.trim().is_empty() && parse_date(date).is_none())
        .map(|date| format!("{date} isn't a date like 2026-12-20, so this profile stays off."))
        .collect();
    if profile.kind == KIND_ONE_OFF && problems.is_empty() && one_off_window(profile).is_none() {
        problems.push("This needs a start date and an end after it, so this profile stays off.".to_string());
    }
    let no_days = if profile.monthly {
        profile.month_days.is_empty()
    } else {
        profile.days & schedule::ALL_DAYS == 0
    };
    if profile.kind == KIND_JOINED && no_days {
        problems.push("Choose at least one day, or this profile stays off.".to_string());
    }
    problems
}

fn clock(text: &str) -> Option<NaiveTime> {
    NaiveTime::parse_from_str(text, "%H:%M").ok()
}

/// When a one time profile starts and ends, if that makes sense.
fn one_off_window(profile: &DynamicProfile) -> Option<Window> {
    let start = parse_date(&profile.start_date)?.and_time(clock(&profile.from)?);
    let end = parse_date(&profile.end_date)?.and_time(clock(&profile.to)?);
    (end > start).then_some((start, end))
}

fn day_chosen(profile: &DynamicProfile, date: NaiveDate) -> bool {
    if profile.monthly {
        profile.month_days.contains(&date.day())
    } else {
        schedule::allowed(date.weekday(), profile.days)
    }
}

fn every_day_chosen(profile: &DynamicProfile) -> bool {
    if profile.monthly {
        (1..=31).all(|day| profile.month_days.contains(&day))
    } else {
        profile.days & schedule::ALL_DAYS == schedule::ALL_DAYS
    }
}

/// Runs of chosen days that begin between two dates, each joined into one period. An end time at
/// or before the start time means the next day, so 00:00 to 00:00 covers whole days.
fn joined_windows(profile: &DynamicProfile, first: NaiveDate, last: NaiveDate) -> Vec<Window> {
    let (Some(from), Some(to)) = (clock(&profile.from), clock(&profile.to)) else {
        return Vec::new();
    };
    let mut windows = Vec::new();
    let mut day = first;
    while day <= last {
        let begins = day_chosen(profile, day) && day.pred_opt().is_some_and(|before| !day_chosen(profile, before));
        let mut end = day;
        if begins {
            for _ in 0..JOIN_DAYS {
                match end.succ_opt().filter(|next| day_chosen(profile, *next)) {
                    Some(next) => end = next,
                    None => break,
                }
            }
            let finish = end.and_time(to) + TimeDelta::days(i64::from(to <= from));
            windows.push((day.and_time(from), finish));
        }
        let Some(next) = end.succ_opt() else { break };
        day = next;
    }
    windows
}

/// The stretch of time a profile is in right now, if it's running.
fn running_window(profile: &DynamicProfile, at: NaiveDateTime) -> Option<Window> {
    if profile.paused {
        return None;
    }
    let inside = |window: &Window| window.0 <= at && at < window.1;
    match profile.kind {
        KIND_ONE_OFF => one_off_window(profile).filter(inside),
        KIND_JOINED if every_day_chosen(profile) => Some((NaiveDateTime::MIN, NaiveDateTime::MAX)),
        KIND_JOINED => {
            let today = at.date();
            let first = today.checked_sub_days(Days::new(JOIN_DAYS))?;
            joined_windows(profile, first, today).into_iter().rev().find(inside)
        }
        _ => daily_active(profile, at)
            .then(|| window_start(profile, at))
            .flatten()
            .map(|start| (start, start)),
    }
}

/// The current or next period of a joined or one time profile, for showing to the user.
pub fn next_window(profile: &DynamicProfile, now: DateTime<Local>) -> Option<Window> {
    if profile.paused {
        return None;
    }
    let at = now.naive_local();
    match profile.kind {
        KIND_ONE_OFF => one_off_window(profile).filter(|window| window.1 > at),
        KIND_JOINED if !every_day_chosen(profile) => {
            let first = at.date().checked_sub_days(Days::new(JOIN_DAYS))?;
            let last = at.date().checked_add_days(Days::new(JOIN_DAYS))?;
            joined_windows(profile, first, last).into_iter().find(|window| window.1 > at)
        }
        _ => None,
    }
}

/// True for a one time profile that has finished and asked to be removed.
fn finished(profile: &DynamicProfile, at: NaiveDateTime) -> bool {
    // A date still being typed can read as a past one, so only a whole date counts.
    let whole_dates = [&profile.start_date, &profile.end_date]
        .iter()
        .all(|date| date.trim().len() == WHOLE_DATE_LENGTH);
    profile.kind == KIND_ONE_OFF
        && profile.delete_when_done
        && !profile.paused
        && whole_dates
        && one_off_window(profile).is_some_and(|window| window.1 <= at)
}

pub fn finished_for_cleanup(profile: &DynamicProfile, now: DateTime<Local>) -> bool {
    finished_for_cleanup_in(profile, now)
}

fn finished_for_cleanup_in<Tz: TimeZone>(profile: &DynamicProfile, now: DateTime<Tz>) -> bool {
    finished(profile, now.naive_local())
        && one_off_window(profile).is_some_and(|(_, end)| now.timezone().from_local_datetime(&end).latest().is_none_or(|last| now >= last))
}

/// Every period of a profile that ends after `from` and begins before `until`.
fn windows_between(profile: &DynamicProfile, from: NaiveDateTime, until: NaiveDateTime) -> Vec<Window> {
    if profile.paused {
        return Vec::new();
    }
    let last = until.date();
    let windows: Vec<Window> = match profile.kind {
        KIND_ONE_OFF => one_off_window(profile).into_iter().collect(),
        KIND_JOINED if every_day_chosen(profile) => vec![(NaiveDateTime::MIN, NaiveDateTime::MAX)],
        KIND_JOINED => from
            .date()
            .checked_sub_days(Days::new(JOIN_DAYS))
            .map(|first| joined_windows(profile, first, last))
            .unwrap_or_default(),
        _ => {
            let (Some(start), Some(end)) = (clock(&profile.from), clock(&profile.to)) else {
                return Vec::new();
            };
            // From yesterday, as a window across midnight runs into today. The end minute counts as inside.
            let first = from.date().pred_opt().unwrap_or(from.date());
            first
                .iter_days()
                .take_while(|day| *day <= last)
                .filter(|day| daily_runs_on(profile, *day))
                .map(|day| {
                    (
                        day.and_time(start),
                        day.and_time(end) + TimeDelta::days(i64::from(end < start)) + TimeDelta::minutes(1),
                    )
                })
                .collect()
        }
    };
    windows.into_iter().filter(|window| window.1 > from && window.0 < until).collect()
}

/// Timed profiles that run at the same time in the next two weeks, found by comparing when each
/// one starts and ends. That's allowed, but only one of them applies, which is worth knowing.
pub fn overlaps(server: &Server, now: DateTime<Local>) -> Vec<(String, String)> {
    let mut found: Vec<(String, String)> = Vec::new();
    if server.dynamic_paused {
        return found;
    }
    let from = now.naive_local();
    // Profiles with no window in the period, such as a paused one, have nothing to overlap.
    let windows: Vec<(&String, Vec<Window>)> = server
        .dynamic_profiles
        .iter()
        .map(|p| (&p.name, windows_between(p, from, from + TimeDelta::days(OVERLAP_DAYS))))
        .filter(|(_, w)| !w.is_empty())
        .collect();
    for (i, (first_name, first)) in windows.iter().enumerate() {
        for (second_name, second) in &windows[i + 1..] {
            if found.len() < MAX_OVERLAPS && first.iter().any(|a| second.iter().any(|b| a.0 < b.1 && b.0 < a.1)) {
                let pair = ((*first_name).clone(), (*second_name).clone());
                if !found.contains(&pair) {
                    found.push(pair);
                }
            }
        }
    }
    found
}

fn daily_active(profile: &DynamicProfile, now: NaiveDateTime) -> bool {
    let (Some(from), Some(to)) = (clock(&profile.from), clock(&profile.to)) else {
        return false;
    };
    let time = NaiveTime::from_hms_opt(now.hour(), now.minute(), 0).unwrap_or(from);
    let inside = if from <= to {
        time >= from && time <= to
    } else {
        time >= from || time <= to
    };
    if !inside {
        return false;
    }
    // A window across midnight belongs to the day it began, so the days and dates chosen are
    // checked on that day: Monday 22:00 to 02:00 runs until Tuesday morning.
    let began = if time >= from {
        now.date()
    } else {
        now.date().pred_opt().unwrap_or(now.date())
    };
    daily_runs_on(profile, began)
}

/// Whether a daily window that begins on this date is allowed by the dates, day of the month and days chosen.
fn daily_runs_on(profile: &DynamicProfile, began: NaiveDate) -> bool {
    // A date that can't be read turns the profile off, rather than removing the limit.
    let within =
        |text: &str, ok: fn(NaiveDate, NaiveDate) -> bool| text.trim().is_empty() || parse_date(text).is_some_and(|date| ok(began, date));
    if !within(&profile.start_date, |began, date| began >= date) || !within(&profile.end_date, |began, date| began <= date) {
        return false;
    }
    if profile.month_day != 0 && began.day() != profile.month_day {
        return false;
    }
    schedule::allowed(began.weekday(), profile.days)
}

/// Shorter intervals mean a faster rate, so an event divides these instead of multiplying.
const DIVIDED: [&str; 2] = ["MatingIntervalMultiplier", "BabyCuddleIntervalMultiplier"];
const WHOLE_NUMBERS: [&str; 2] = ["TributeItemExpirationSeconds", "TributeDinoExpirationSeconds"];
/// Settings the game keeps until told otherwise, with the value each has if the ini files don't
/// say. Publishing them is what puts rates back to normal when an event ends.
const NORMAL_RATES: [(&str, f64); 11] = [
    ("XPMultiplier", 1.0),
    ("HarvestAmountMultiplier", 1.0),
    ("TamingSpeedMultiplier", 1.0),
    ("BabyMatureSpeedMultiplier", 1.0),
    ("EggHatchSpeedMultiplier", 1.0),
    ("MatingIntervalMultiplier", 1.0),
    ("BabyCuddleIntervalMultiplier", 1.0),
    ("BabyImprintAmountMultiplier", 1.0),
    ("HexagonRewardMultiplier", 1.0),
    ("TributeItemExpirationSeconds", 86400.0),
    ("TributeDinoExpirationSeconds", 86400.0),
];
const NEXT_CHANGE_MINUTES: i64 = 7 * 24 * 60;
const COLOURS: &str = "DynamicColorset";
const COLOUR_CHANCE: &str = "DynamicColorsetChanceOverride";

fn is_rate(key: &str) -> bool {
    NORMAL_RATES.iter().any(|(rate, _)| rate.eq_ignore_ascii_case(key))
}

/// A setting this module checks the value of, as opposed to any other line a profile carries.
fn checked_key(key: &str) -> bool {
    is_rate(key) || fixed_only(key)
}

/// A rate that isn't a number, such as one still being typed, is left out so the usual value
/// goes instead. This asks the same question the warnings do (`defect`), so a line the interface
/// calls invalid is never published, and a bare rate name, which assigns nothing, isn't sent either.
fn sendable(line: &str) -> bool {
    match line.split_once('=') {
        // Any key with a value the warnings reject, such as `OtherRate=x0`, stays out. An `x` factor that reached here
        // wasn't turned into a rate (`resolve` declined it), so on a rate it isn't a value either.
        Some((key, value)) => defect(key.trim(), value.trim()).is_none() && !(is_rate(key.trim()) && value.trim().starts_with('x')),
        None => !checked_key(line.trim()),
    }
}

/// What is wrong with one `key=value` assignment, in plain words, if anything.
fn defect(key: &str, value: &str) -> Option<String> {
    if key.eq_ignore_ascii_case(COLOUR_CHANCE) {
        (!value.parse::<f64>().is_ok_and(|v| (0.0..=1.0).contains(&v)))
            .then(|| "The colour chance must be between 0.0 and 1.0.".to_string())
    } else if key.eq_ignore_ascii_case(COLOURS) {
        value
            .split(',')
            .all(|c| c.trim().is_empty())
            .then(|| "The colour set needs at least one colour.".to_string())
    } else if WHOLE_NUMBERS.iter().any(|rate| rate.eq_ignore_ascii_case(key)) {
        (!value.parse::<i64>().is_ok_and(|v| v >= 0)).then(|| format!("{key} must be a whole number of seconds, 0 or more."))
    } else if let Some(factor) = value
        .strip_prefix('x')
        .filter(|factor| is_rate(key) || factor.parse::<f64>().is_ok())
    {
        (!factor.parse::<f64>().is_ok_and(|v| v.is_finite() && v > 0.0)).then(|| format!("{key} needs a number above zero after the x."))
    } else if is_rate(key) && !value.parse::<f64>().is_ok_and(|v| v.is_finite() && v >= 0.0) {
        Some(format!("{key} needs a number, 0 or more."))
    } else {
        None
    }
}

pub fn fixed_only(key: &str) -> bool {
    WHOLE_NUMBERS
        .iter()
        .chain([&COLOURS, &COLOUR_CHANCE])
        .any(|fixed| fixed.eq_ignore_ascii_case(key))
}

fn divided(key: &str) -> bool {
    DIVIDED.iter().any(|rate| rate.eq_ignore_ascii_case(key))
}

/// Turns `Key=x2` into a rate twice as good as the server's usual value for that key.
fn resolve(line: &str, base: &dyn Fn(&str) -> Option<f64>) -> String {
    let Some((key, value)) = line.split_once('=') else {
        return line.to_string();
    };
    let Some(factor) = value.trim().strip_prefix('x').and_then(|v| v.parse::<f64>().ok()) else {
        return line.to_string();
    };
    let name = key.trim();
    // "inf" and "NaN" parse as numbers but would send the game nonsense.
    if fixed_only(name) || !factor.is_finite() || factor <= 0.0 {
        return line.to_string();
    }
    let usual = base(name).unwrap_or(1.0);
    let value = if divided(name) { usual / factor } else { usual * factor };
    // A huge product or quotient overflows to infinity, which the game can't use.
    if !value.is_finite() {
        return line.to_string();
    }
    format!("{key}={value}")
}

/// Plain descriptions of lines the game wouldn't be able to use.
pub fn problems(text: &str) -> Vec<String> {
    let mut found = Vec::new();
    for line in text.lines() {
        match line.split_once('=') {
            Some((key, value)) => found.extend(defect(key.trim(), value.trim())),
            // A setting named with no value assigns nothing, and isn't sent.
            None if checked_key(line.trim()) => found.push(format!("{} needs a value, as in {0}=1.", line.trim())),
            None => {}
        }
    }
    found
}

/// The colours chosen in these settings.
pub fn colours(text: &str) -> Vec<&str> {
    setting_value_ref(text, COLOURS)
        .into_iter()
        .flat_map(|value| value.split(','))
        .map(str::trim)
        .filter(|c| !c.is_empty())
        .collect()
}

/// Adds or removes one colour. With none left the line goes too, as the game needs at least one.
pub fn toggle_colour(text: &str, colour: &str) -> String {
    let mut chosen = colours(text);
    if chosen.contains(&colour) {
        chosen.retain(|c| *c != colour);
    } else {
        chosen.push(colour);
    }
    let value = (!chosen.is_empty()).then(|| chosen.join(","));
    set_setting(text, COLOURS, value.as_deref())
}

/// The value a block of settings gives `key`. Later lines win, as they do in the game.
pub fn setting_value(text: &str, key: &str) -> Option<String> {
    setting_value_ref(text, key).map(str::to_string)
}

fn setting_value_ref<'a>(text: &'a str, key: &str) -> Option<&'a str> {
    let lines = text.lines().rev().filter_map(|line| line.split_once('='));
    lines
        .into_iter()
        .find(|(name, _)| name.trim().eq_ignore_ascii_case(key))
        .map(|(_, value)| value.trim())
}

/// Sets or clears one setting, leaving every other line as it was.
pub fn set_setting(text: &str, key: &str, value: Option<&str>) -> String {
    let same = |line: &&str| line.split_once('=').is_some_and(|(name, _)| name.trim().eq_ignore_ascii_case(key));
    let mut lines: Vec<String> = Vec::new();
    let mut placed = value.is_none();
    for line in text.lines() {
        if !same(&line) {
            lines.push(line.to_string());
        } else if let Some(value) = value.filter(|_| !placed) {
            lines.push(format!("{key}={value}"));
            placed = true;
        }
    }
    if let Some(value) = value.filter(|_| !placed) {
        lines.push(format!("{key}={value}"));
    }
    lines.join("\n")
}

/// The rates live settings can change, with the default each one has.
pub fn rates() -> impl Iterator<Item = (&'static str, f64)> {
    NORMAL_RATES.into_iter()
}

/// What a setting's value comes to, given the server's usual one.
pub fn effective(key: &str, value: &str, usual: f64) -> String {
    let line = resolve(&format!("{key}={value}"), &|_| Some(usual));
    line.split_once('=').map_or(String::new(), |(_, value)| value.to_string())
}

/// How old a settings file's time must be before a copy of it is trusted. Windows' file times only
/// move every few milliseconds, so a file written twice in quick succession could keep its time.
const SETTLED: Duration = Duration::from_secs(2);
const RECHECK_BASELINE: Duration = Duration::from_secs(60);
type Stamp = (SystemTime, u64);
type IniPair = [String; 2];

#[derive(Clone)]
struct KeptBaseline {
    root: PathBuf,
    stamps: [Option<Stamp>; 2],
    texts: Arc<IniPair>,
    read_at: Instant,
    /// When a file that was here was first found gone.
    missing_since: Option<Instant>,
}

/// The last complete settings files of each install.
static KEPT: Mutex<Vec<KeptBaseline>> = Mutex::new(Vec::new());

pub(crate) struct Baseline {
    texts: Option<Arc<IniPair>>,
    pub problem: Option<String>,
}

impl Baseline {
    /// Values for the UI only when the baseline exists (`None` for one rate means its game default).
    pub fn usual_rates(&self) -> Vec<(&'static str, Option<f64>)> {
        self.texts.as_ref().map_or_else(Vec::new, |texts| {
            NORMAL_RATES
                .iter()
                .map(|(key, _)| (*key, usual_value(&texts[0], &texts[1], key)))
                .collect()
        })
    }

    pub fn render(&self, server: &Server, now: DateTime<Local>) -> Option<String> {
        let texts = self.texts.as_ref()?;
        Some(render_with(server, now, &|key| usual_value(&texts[0], &texts[1], key)))
    }
}

/// A known-missing file can use game defaults. An unreadable file or a dangling link cannot.
fn ini_stamp(path: &Path) -> io::Result<Option<Stamp>> {
    match std::fs::metadata(path) {
        Ok(meta) if meta.is_file() => Ok(Some((meta.modified()?, meta.len()))),
        Ok(_) => Err(io::Error::other("not a regular file")),
        Err(error) if error.kind() == io::ErrorKind::NotFound => match std::fs::symlink_metadata(path) {
            Err(missing) if missing.kind() == io::ErrorKind::NotFound => Ok(None),
            _ => Err(error),
        },
        Err(error) => Err(error),
    }
}

fn read_baseline(root: &Path, previous: Option<&mut KeptBaseline>) -> Result<KeptBaseline, String> {
    let files = [root.join("GameUserSettings.ini"), root.join("Game.ini")];
    let get_stamp = |path: &Path| ini_stamp(path).map_err(|error| format!("{}: {error}", path.display()));
    let stamps = [get_stamp(&files[0])?, get_stamp(&files[1])?];
    let now = SystemTime::now();
    if let Some(last) = previous {
        match (0..files.len()).find(|i| last.stamps[*i].is_some() && stamps[*i].is_none()) {
            // Gone for a moment while it's replaced, or deleted: one that stays gone counts as empty.
            Some(i) if last.missing_since.get_or_insert_with(Instant::now).elapsed() < RECHECK_BASELINE => {
                return Err(format!("{} is missing", files[i].display()));
            }
            Some(_) => {}
            None => last.missing_since = None,
        }
        if last.stamps == stamps
            && last.read_at.elapsed() < RECHECK_BASELINE
            && stamps
                .iter()
                .flatten()
                .all(|(at, _)| now.duration_since(*at).is_ok_and(|age| age >= SETTLED))
        {
            return Ok(last.clone());
        }
    }
    let read = |i: usize| -> Result<String, String> {
        let path = &files[i];
        if stamps[i].is_some() {
            ini::read_existing(path).map_err(|error| format!("{}: {error}", path.display()))
        } else {
            Ok(String::new())
        }
    };
    let texts = [read(0)?, read(1)?];
    for (i, path) in files.iter().enumerate() {
        if get_stamp(path)? != stamps[i] {
            return Err(format!("{} changed while the settings files were being read", path.display()));
        }
    }
    Ok(KeptBaseline {
        root: root.to_path_buf(),
        stamps,
        texts: Arc::new(texts),
        read_at: Instant::now(),
        missing_since: None,
    })
}

/// Keep only complete INI pairs, scoped to the resolved physical settings directory. A move or a
/// redirected/unreachable directory cannot borrow a different install's last-known values.
pub(crate) fn baseline(server: &Server) -> Baseline {
    if !Path::new(&server.folder).is_absolute() {
        return Baseline {
            texts: None,
            problem: Some("Rates are unavailable until the server has an absolute install folder.".into()),
        };
    }
    let dir = server.ini_dir();
    let root = match std::fs::canonicalize(&dir) {
        Ok(root) => root,
        // A server that has never started has no settings folder yet, so the game's own values count. A link on the
        // way to it that leads nowhere is not that.
        Err(_)
            if matches!(ini_stamp(&dir), Ok(None))
                && Path::new(&server.folder).is_dir()
                && dir
                    .ancestors()
                    .take_while(|up| up.starts_with(&server.folder))
                    .all(|up| std::fs::symlink_metadata(up).is_err() || std::fs::metadata(up).is_ok()) =>
        {
            return Baseline {
                texts: Some(Arc::default()),
                problem: None,
            };
        }
        Err(error) => {
            return Baseline {
                texts: None,
                problem: Some(format!("Rates are unavailable: {}: {error}", dir.display())),
            };
        }
    };
    let mut previous = KEPT
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .iter()
        .find(|entry| entry.root == root)
        .cloned();
    match read_baseline(&root, previous.as_mut()) {
        Ok(good) => {
            let texts = good.texts.clone();
            let mut kept = KEPT.lock().unwrap_or_else(PoisonError::into_inner);
            kept.retain(|entry| entry.root != root);
            if kept.len() >= 64 {
                kept.remove(0);
            }
            kept.push(good);
            Baseline {
                texts: Some(texts),
                problem: None,
            }
        }
        Err(problem) => {
            if let Some(entry) = KEPT
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .iter_mut()
                .find(|entry| entry.root == root)
            {
                entry.missing_since = previous.as_ref().and_then(|last| last.missing_since);
            }
            let lead = if previous.is_some() {
                "Rates are using the last readable INI values"
            } else {
                "Rates are unavailable"
            };
            Baseline {
                texts: previous.map(|good| good.texts),
                problem: Some(format!("{lead}: {problem}")),
            }
        }
    }
}

pub(crate) fn usual_value(user: &str, game: &str, key: &str) -> Option<f64> {
    ini::get(user, "ServerSettings", key)
        .or_else(|| ini::get(game, "/script/shootergame.shootergamemode", key))
        .and_then(|v| v.parse::<f64>().ok())
        .filter(|v| v.is_finite())
}

/// The name of the profile in force, if any.
pub fn active_names(server: &Server, now: DateTime<Local>) -> Vec<String> {
    profile_in_force(server, now)
        .map(|profile| profile.name.clone())
        .into_iter()
        .collect()
}

/// The next actual boundary within a week. A temporary override can expire between clock minutes.
/// Checks clock boundaries, midnight, override expiry and offset changes (a wall time can reoccur
/// or be skipped).
pub fn next_change(server: &Server, now: DateTime<Local>) -> Option<DateTime<Local>> {
    next_change_in(server, now)
}

fn next_change_in<Tz: TimeZone>(server: &Server, now: DateTime<Tz>) -> Option<DateTime<Tz>> {
    if server.dynamic_profiles.is_empty() {
        return None;
    }
    let current = profile_in_force_at(server, now.naive_local(), now.timestamp()).map(std::ptr::from_ref);
    let mut times = vec![NaiveTime::MIN];
    for time in server
        .dynamic_profiles
        .iter()
        .flat_map(|p| [&p.from, &p.to])
        .filter_map(|text| clock(text))
    {
        // A window lasts through the minute it ends in, so what follows is the change.
        times.extend([time, time + TimeDelta::minutes(1)]);
    }
    times.sort();
    times.dedup();
    let zone = now.timezone();
    let end = now.clone() + TimeDelta::minutes(NEXT_CHANGE_MINUTES);
    let mut candidates = Vec::new();
    let mut add = |at: DateTime<Tz>| {
        if at > now && at <= end {
            candidates.push(at);
        }
    };
    let today = now.date_naive();
    let last = end.date_naive();
    let first = today.pred_opt().unwrap_or(today);
    for date in first.iter_days().take_while(|date| *date <= last) {
        for &time in &times {
            match zone.from_local_datetime(&date.and_time(time)) {
                chrono::LocalResult::Single(at) => add(at),
                chrono::LocalResult::Ambiguous(first, last) => {
                    add(first);
                    add(last);
                }
                chrono::LocalResult::None => {} // The forward jump itself is checked below.
            }
        }
    }
    if let Some(until) = server.dynamic_override_until.and_then(|until| DateTime::from_timestamp(until, 0)) {
        add(until.with_timezone(&zone));
    }
    // An offset transition can enter or leave a window without landing on an ordinary boundary.
    // Probe hourly (local-zone transitions are hours/months apart) and narrow to the first sampled minute.
    let minute_start = now.clone() - TimeDelta::seconds(now.second() as i64) - TimeDelta::nanoseconds(now.nanosecond() as i64);
    let at_step = |minute| minute_start.clone() + TimeDelta::minutes(minute);
    let offset = |minute| at_step(minute).offset().fix();
    let mut before = 0;
    let mut old = offset(before);
    for after in (60..=NEXT_CHANGE_MINUTES).step_by(60) {
        let new = offset(after);
        if old != new {
            let (mut low, mut high) = (before, after);
            while high - low > 1 {
                let middle = (low + high) / 2;
                if offset(middle) == old {
                    low = middle;
                } else {
                    high = middle;
                }
            }
            add(at_step(high));
        }
        (before, old) = (after, new);
    }
    candidates.sort_unstable();
    candidates.dedup();
    candidates
        .into_iter()
        .find(|at| profile_in_force_at(server, at.naive_local(), at.timestamp()).map(std::ptr::from_ref) != current)
}

/// The override in force right now, if it hasn't run out.
pub fn override_profile(server: &Server, now: DateTime<Local>) -> Option<&DynamicProfile> {
    override_profile_at(server, now.timestamp())
}

fn override_profile_at(server: &Server, timestamp: i64) -> Option<&DynamicProfile> {
    let until = server.dynamic_override_until?;
    if timestamp >= until {
        return None;
    }
    server.dynamic_profiles.iter().find(|p| {
        if server.dynamic_override_id.is_empty() {
            p.name == server.dynamic_override
        } else {
            p.id == server.dynamic_override_id
        }
    })
}

/// When a running timed profile's current window began.
fn window_start(profile: &DynamicProfile, now: NaiveDateTime) -> Option<NaiveDateTime> {
    let from = clock(&profile.from)?;
    let today = now.date();
    // A window that crosses midnight and hasn't reached today's start began yesterday.
    let day = if from <= now.time() { today } else { today.pred_opt()? };
    Some(day.and_time(from))
}

/// The one profile that applies: an override, then an event, then the timed profile that started
/// last. On a tie the later one in the list wins.
fn profile_in_force(server: &Server, now: DateTime<Local>) -> Option<&DynamicProfile> {
    profile_in_force_at(server, now.naive_local(), now.timestamp())
}

fn profile_in_force_at(server: &Server, at: NaiveDateTime, timestamp: i64) -> Option<&DynamicProfile> {
    let all = &server.dynamic_profiles;
    override_profile_at(server, timestamp)
        .filter(|profile| !finished(profile, at))
        .or_else(|| {
            let events = events::running(server, at.date());
            events.iter().find_map(|event| {
                if event.profile_ids.is_empty() {
                    all.iter()
                        .find(|p| !p.name.is_empty() && p.name == event.profile && !finished(p, at))
                } else {
                    event
                        .profile_ids
                        .iter()
                        .find_map(|id| all.iter().find(|p| p.id == *id && !finished(p, at)))
                }
            })
        })
        .or_else(|| {
            if server.dynamic_paused {
                return None;
            }
            all.iter()
                .filter_map(|p| running_window(p, at).map(|window| (window.0, p)))
                .max_by_key(|(start, _)| *start)
                .map(|(_, p)| p)
        })
}

pub(crate) fn render_with(server: &Server, now: DateTime<Local>, base: &dyn Fn(&str) -> Option<f64>) -> String {
    let mut lines: Vec<String> = std::iter::once(server.dynamic_base.as_str())
        .chain(profile_in_force(server, now).map(|profile| profile.ini.as_str()))
        .flat_map(str::lines)
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(|line| resolve(line, base))
        .filter(|line| sendable(line))
        .collect();
    for (key, default) in NORMAL_RATES {
        // Only an assignment that goes out holds the default back; a bare name is not one.
        let set = lines
            .iter()
            .any(|line| line.split_once('=').is_some_and(|(name, _)| name.trim().eq_ignore_ascii_case(key)));
        if set {
            continue;
        }
        // The game keeps an old value until told otherwise, so even a default has to go out.
        let value = base(key).unwrap_or(default);
        lines.push(if WHOLE_NUMBERS.contains(&key) {
            format!("{key}={}", value as i64)
        } else {
            format!("{key}={value}")
        });
    }
    lines.into_iter().map(|line| line + "\n").collect()
}

/// The live tuning to send: the profile in force's own, or else the server's.
pub fn tuning(server: &Server, now: DateTime<Local>) -> &str {
    profile_in_force(server, now)
        .map(|profile| profile.tuning.as_str())
        .filter(|text| !text.trim().is_empty())
        .unwrap_or(&server.dynamic_tuning)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn active(profile: &DynamicProfile, now: DateTime<Local>) -> bool {
        running_window(profile, now.naive_local()).is_some()
    }

    #[test]
    fn polling_alone_acknowledges_the_matching_rates_and_allows_cleanup() {
        let mut delivery = Delivery::default();
        let event = delivery.target("XPMultiplier=3\n".into(), vec!["Weekend".into()]);
        assert!(delivery.fetched(event, "XPMultiplier=3\n"));
        assert!(delivery.confirmed(), "a matching HTTP response needs no RCON refresh");
        let normal = delivery.target("XPMultiplier=1\n".into(), Vec::new());
        assert!(!delivery.confirmed(), "the event's fetch does not confirm normal rates");
        assert!(!delivery.may_cleanup(false));
        assert_eq!(delivery.confirmed_profiles, vec!["Weekend"]);
        assert!(
            !delivery.fetched(event, "XPMultiplier=1\n"),
            "a request begun before the reset is stale"
        );
        assert!(
            !delivery.fetched(normal, "XPMultiplier=3\n"),
            "another payload cannot confirm the reset"
        );
        assert!(delivery.fetched(normal, "XPMultiplier=1\n"));
        assert!(delivery.may_cleanup(false));
        assert!(delivery.confirmed_profiles.is_empty());
    }

    #[test]
    fn another_edit_or_a_new_run_invalidates_an_outstanding_confirmation() {
        let mut delivery = Delivery::default();
        let old = delivery.target("XPMultiplier=1\n".into(), Vec::new());
        assert!(delivery.fetched(old, "XPMultiplier=1\n"));
        let new = delivery.target("XPMultiplier=2\n".into(), Vec::new());
        assert!(!delivery.fetched(old, "XPMultiplier=1\n"));
        assert!(!delivery.confirmed());
        assert!(!delivery.may_cleanup(false));
        assert!(delivery.may_cleanup(true), "a stopped game has no live rates to reset");
        delivery.clear();
        assert!(!delivery.fetched(old, "XPMultiplier=1\n"));
        assert!(!delivery.fetched(new, "XPMultiplier=2\n"));
    }

    #[test]
    fn an_expired_profile_stays_saved_but_stops_sending_its_rates() {
        let profile = DynamicProfile {
            name: "Once".into(),
            kind: KIND_ONE_OFF,
            delete_when_done: true,
            start_date: "2026-11-07".into(),
            end_date: "2026-11-07".into(),
            from: "10:00".into(),
            to: "11:00".into(),
            ini: "XPMultiplier=3".into(),
            ..DynamicProfile::default()
        };
        let server = Server {
            dynamic_profiles: vec![profile],
            dynamic_override: "Once".into(),
            dynamic_override_until: Some(at(7, 13, 0).timestamp()),
            ..Server::default()
        };
        assert_eq!(active_names(&server, at(7, 10, 30)), vec!["Once"]);
        assert!(active_names(&server, at(7, 12, 0)).is_empty());
        assert!(render_with(&server, at(7, 12, 0), &|_| None).contains("XPMultiplier=1\n"));
        assert_eq!(server.dynamic_profiles.len(), 1, "reset delivery must be confirmed before cleanup");
    }

    fn at(day: u32, hour: u32, minute: u32) -> DateTime<Local> {
        Local.with_ymd_and_hms(2026, 11, day, hour, minute, 0).unwrap()
    }

    fn period(days: u8, from: &str, to: &str) -> DynamicProfile {
        DynamicProfile {
            kind: KIND_JOINED,
            days,
            from: from.into(),
            to: to.into(),
            ..DynamicProfile::default()
        }
    }

    #[test]
    fn chosen_days_join_into_one_long_period() {
        // 2026-11-06 is a Friday. Friday to Sunday, 18:00 until 23:00 on the last day.
        let weekend = period(16 + 32 + 64, "18:00", "23:00");
        assert!(!active(&weekend, at(6, 17, 59)));
        assert!(active(&weekend, at(6, 18, 0)));
        assert!(active(&weekend, at(7, 4, 0)), "the night between is part of it");
        assert!(active(&weekend, at(8, 22, 59)));
        assert!(!active(&weekend, at(8, 23, 0)));
        assert!(!active(&weekend, at(9, 12, 0)));
    }

    #[test]
    fn an_end_at_or_before_the_start_means_the_next_day() {
        let whole_days = period(32, "00:00", "00:00");
        assert!(active(&whole_days, at(7, 0, 0)) && active(&whole_days, at(7, 23, 59)));
        assert!(!active(&whole_days, at(8, 0, 0)));
        let every_day = period(schedule::ALL_DAYS, "10:00", "11:00");
        assert!(active(&every_day, at(7, 3, 0)), "every day chosen never stops");
    }

    #[test]
    fn days_of_the_month_can_join_too() {
        let start = DynamicProfile {
            monthly: true,
            month_days: vec![1, 2],
            ..period(0, "12:00", "12:00")
        };
        assert!(active(&start, at(1, 12, 0)) && active(&start, at(3, 11, 59)));
        assert!(!active(&start, at(3, 12, 0)) && !active(&start, at(5, 12, 0)));
    }

    #[test]
    fn a_one_time_profile_runs_once_and_can_clean_up_after_itself() {
        let once = DynamicProfile {
            kind: KIND_ONE_OFF,
            start_date: "2026-11-06".into(),
            end_date: "2026-11-08".into(),
            from: "18:00".into(),
            to: "23:00".into(),
            ..DynamicProfile::default()
        };
        assert!(!active(&once, at(6, 17, 0)) && active(&once, at(7, 12, 0)) && !active(&once, at(8, 23, 0)));
        assert!(!finished_for_cleanup(&once, at(9, 0, 0)), "it stays unless asked");
        let tidy = DynamicProfile {
            delete_when_done: true,
            ..once.clone()
        };
        assert!(!finished_for_cleanup(&tidy, at(8, 22, 0)) && finished_for_cleanup(&tidy, at(8, 23, 0)));
        let half_typed = DynamicProfile {
            end_date: "2026-11-8".into(),
            ..tidy.clone()
        };
        assert!(
            !finished_for_cleanup(&half_typed, at(9, 0, 0)),
            "a date being edited must not delete the profile"
        );
        assert!(!finished_for_cleanup(&DynamicProfile { paused: true, ..tidy }, at(9, 0, 0)));
        let backwards = DynamicProfile {
            end_date: "2026-11-01".into(),
            ..once
        };
        assert!(!active(&backwards, at(7, 12, 0)));
        assert_eq!(profile_problems(&backwards).len(), 1);
    }

    #[test]
    fn a_paused_profile_stays_off_and_problems_are_reported() {
        let paused = DynamicProfile {
            paused: true,
            ..period(schedule::ALL_DAYS, "00:00", "00:00")
        };
        assert!(!active(&paused, at(7, 12, 0)));
        assert_eq!(profile_problems(&period(0, "10:00", "11:00")).len(), 1);
    }

    #[test]
    fn the_next_period_is_found_and_overlaps_are_pointed_out() {
        let weekend = period(32 + 64, "10:00", "20:00");
        let window = next_window(&weekend, at(4, 12, 0)).unwrap();
        assert_eq!(
            (window.0.date(), window.1.date()),
            (at(7, 0, 0).date_naive(), at(8, 0, 0).date_naive())
        );
        assert_eq!(next_window(&DynamicProfile::default(), at(4, 12, 0)), None);
        let named = |name: &str, profile: DynamicProfile| DynamicProfile {
            name: name.into(),
            ..profile
        };
        let server = Server {
            dynamic_profiles: vec![
                named("A", weekend.clone()),
                named("B", weekend),
                named("C", period(1, "10:00", "11:00")),
            ],
            ..Server::default()
        };
        assert_eq!(overlaps(&server, at(4, 12, 0)), [("A".to_string(), "B".to_string())]);
    }

    #[test]
    fn short_daily_windows_that_overlap_are_found_whatever_the_minute() {
        let named = |name: &str, from: &str, to: &str| DynamicProfile {
            name: name.into(),
            kind: 0,
            days: schedule::ALL_DAYS,
            from: from.into(),
            to: to.into(),
            ..DynamicProfile::default()
        };
        let server = Server {
            dynamic_profiles: vec![
                named("A", "12:10", "12:20"),
                named("B", "12:15", "12:30"),
                named("C", "13:00", "13:05"),
            ],
            ..Server::default()
        };
        for (hour, minute) in [(9, 0), (9, 17), (12, 0), (12, 15), (23, 59)] {
            assert_eq!(
                overlaps(&server, at(4, hour, minute)),
                [("A".to_string(), "B".to_string())],
                "{hour}:{minute}"
            );
        }
    }

    #[test]
    fn only_one_profile_applies_and_the_latest_to_start_wins() {
        let timed = |name: &str, from: &str| DynamicProfile {
            name: name.into(),
            ini: format!("XPMultiplier={}", from.len()),
            from: from.into(),
            to: "23:59".into(),
            days: schedule::ALL_DAYS,
            ..DynamicProfile::default()
        };
        let (early, late) = (timed("Early", "08:00"), timed("Late", "11:00"));
        let noon = saturday_noon();
        let server = Server {
            dynamic_profiles: vec![late.clone(), early.clone()],
            ..Server::default()
        };
        assert_eq!(active_names(&server, noon), ["Late"], "order in the list doesn't matter here");
        let tied = Server {
            dynamic_profiles: vec![timed("First", "08:00"), timed("Second", "08:00")],
            ..Server::default()
        };
        assert_eq!(active_names(&tied, noon), ["Second"], "a tie goes to the later entry");

        let overnight = DynamicProfile {
            to: "13:00".into(),
            ..timed("Overnight", "22:00")
        };
        let crossing = Server {
            dynamic_profiles: vec![overnight, early],
            ..Server::default()
        };
        assert_eq!(
            active_names(&crossing, noon),
            ["Early"],
            "last night's start is older than this morning's"
        );
    }

    #[test]
    fn an_override_beats_an_event_and_an_event_beats_a_timed_profile() {
        let profile = |name: &str| DynamicProfile {
            name: name.into(),
            from: "00:00".into(),
            to: "23:59".into(),
            days: schedule::ALL_DAYS,
            ..DynamicProfile::default()
        };
        let mut server = Server {
            schedule_events: true,
            dynamic_profiles: vec![profile("Timed"), profile("Summer"), profile("Boost")],
            ..Server::default()
        };
        server.events[3].scheduled = true;
        server.events[3].profile = "Summer".into();
        let july = Local.with_ymd_and_hms(2026, 7, 20, 12, 0, 0).unwrap();
        assert_eq!(active_names(&server, july), ["Summer"]);
        server.dynamic_override = "Boost".into();
        server.dynamic_override_until = Some(july.timestamp() + 60);
        assert_eq!(active_names(&server, july), ["Boost"]);
    }

    #[test]
    fn live_tuning_follows_the_profile_in_force() {
        let timed = DynamicProfile {
            name: "Evening".into(),
            tuning: "{\"a\":1}".into(),
            from: "18:00".into(),
            to: "20:00".into(),
            days: schedule::ALL_DAYS,
            ..DynamicProfile::default()
        };
        let plain = DynamicProfile {
            name: "Morning".into(),
            from: "08:00".into(),
            to: "13:00".into(),
            days: schedule::ALL_DAYS,
            ..DynamicProfile::default()
        };
        let server = Server {
            dynamic_tuning: "{}".into(),
            dynamic_profiles: vec![timed, plain],
            ..Server::default()
        };
        let noon = saturday_noon();
        assert_eq!(tuning(&server, noon), "{}", "a profile with none leaves the server's in place");
        assert_eq!(tuning(&server, noon + TimeDelta::hours(7)), "{\"a\":1}");
        assert_eq!(tuning(&server, noon + TimeDelta::hours(10)), "{}");
    }

    #[test]
    fn a_half_typed_rate_is_reported_and_never_sent() {
        assert_eq!(problems("XPMultiplier=").len(), 1);
        assert_eq!(problems("XPMultiplier=abc").len(), 1);
        assert_eq!(
            problems("XPMultiplier=inf\nTamingSpeedMultiplier=xNaN").len(),
            2,
            "inf and NaN parse but aren't usable"
        );
        assert!(!sendable("XPMultiplier=inf"));
        assert_eq!(resolve("XPMultiplier=xinf", &no_base), "XPMultiplier=xinf");
        assert!(problems("XPMultiplier=1.5\nXPMultiplier=x2\nOtherSetting=abc").is_empty());
        let server = Server {
            dynamic_base: "XPMultiplier=\nTamingSpeedMultiplier=x0\nOtherSetting=abc".into(),
            ..Server::default()
        };
        let text = render_with(&server, saturday_noon(), &no_base);
        assert!(
            text.contains("XPMultiplier=1\n") && !text.contains("XPMultiplier=\n"),
            "the usual value goes instead"
        );
        assert!(text.contains("TamingSpeedMultiplier=1\n") && !text.contains("x0"));
        assert!(text.contains("OtherSetting=abc\n"), "only known rates are checked");
    }

    #[test]
    fn a_bare_name_or_fractional_expiration_is_neither_sent_nor_holds_back_the_default() {
        assert!(!sendable("XPMultiplier"));
        assert!(!sendable("TributeItemExpirationSeconds=100.5"));
        assert!(sendable("TributeItemExpirationSeconds=100"));
        assert!(sendable("# a note") && sendable("OtherSetting"), "other lines are not checked");
        assert_eq!(problems("XPMultiplier").len(), 1, "the warning and the filter agree");
        let server = Server {
            dynamic_base: "XPMultiplier\nTributeItemExpirationSeconds=100.5\nDynamicColorsetChanceOverride=7".into(),
            ..Server::default()
        };
        let text = render_with(&server, saturday_noon(), &no_base);
        assert!(text.contains("XPMultiplier=1\n"), "the usual rate still goes out: {text}");
        assert!(text.contains("TributeItemExpirationSeconds=86400\n") && !text.contains("100.5"));
        assert!(
            !text.contains("DynamicColorsetChanceOverride"),
            "an invalid colour chance isn't published either"
        );
        assert!(!text.lines().any(|line| line == "XPMultiplier"), "a bare name isn't published");
    }

    #[test]
    fn every_line_the_warnings_reject_is_also_kept_out_of_the_published_text() {
        for line in [
            "OtherRate=x0",
            "OtherRate=xNaN",
            "TributeItemExpirationSeconds=x2",
            "DynamicColorset= ,",
            "XPMultiplier=x0",
        ] {
            assert_eq!(problems(line).len(), 1, "{line} is warned about");
            assert!(!sendable(&resolve(line, &no_base)), "{line} must not be published");
        }
        assert!(sendable(&resolve("OtherSetting=xray9", &no_base)) == problems("OtherSetting=xray9").is_empty());
        let server = Server {
            dynamic_base: "TributeItemExpirationSeconds=x2\nOtherRate=x0".into(),
            ..Server::default()
        };
        let text = render_with(&server, saturday_noon(), &no_base);
        assert!(
            text.contains("TributeItemExpirationSeconds=86400\n") && !text.contains("172800") && !text.contains("OtherRate"),
            "{text}"
        );
    }

    #[test]
    fn one_setting_can_be_changed_without_touching_the_others() {
        let text = "# note\nXPMultiplier=2\nTamingSpeedMultiplier=3\nXPMultiplier=4";
        assert_eq!(setting_value(text, "xpmultiplier").as_deref(), Some("4"), "the last line wins");
        assert_eq!(setting_value(text, "Nothing"), None);
        assert_eq!(
            set_setting(text, "XPMultiplier", Some("x2")),
            "# note\nXPMultiplier=x2\nTamingSpeedMultiplier=3"
        );
        assert_eq!(set_setting(text, "XPMultiplier", None), "# note\nTamingSpeedMultiplier=3");
        assert_eq!(set_setting("", "XPMultiplier", Some("2")), "XPMultiplier=2");
    }

    #[test]
    fn rates_that_overflow_or_come_from_a_bad_ini_are_never_sent() {
        assert_eq!(resolve("XPMultiplier=x1e300", &|_| Some(1e300)), "XPMultiplier=x1e300");
        assert!(!sendable("XPMultiplier=x1e300"));
        assert_eq!(
            usual_value(
                "[ServerSettings]
XPMultiplier=inf
",
                "",
                "XPMultiplier"
            ),
            None
        );
        assert_eq!(
            usual_value(
                "[ServerSettings]
XPMultiplier=NaN
",
                "",
                "XPMultiplier"
            ),
            None
        );
        assert_eq!(
            usual_value(
                "[ServerSettings]
XPMultiplier=2.5
",
                "",
                "XPMultiplier"
            ),
            Some(2.5)
        );
    }

    #[test]
    fn the_table_shows_what_a_value_comes_to() {
        assert_eq!(effective("XPMultiplier", "x2", 1.5), "3");
        assert_eq!(effective("XPMultiplier", "4", 1.5), "4");
        assert_eq!(effective("MatingIntervalMultiplier", "x2", 1.0), "0.5");
        assert_eq!(
            effective("TributeDinoExpirationSeconds", "x2", 100.0),
            "x2",
            "these only take a fixed value"
        );
    }

    #[test]
    fn an_overnight_profile_follows_the_day_it_began() {
        // 2026-11-09 is a Monday. Monday 22:00 to 02:00 ends on Tuesday morning.
        let monday_night = DynamicProfile {
            name: "Night".into(),
            from: "22:00".into(),
            to: "02:00".into(),
            days: 1,
            ..DynamicProfile::default()
        };
        assert!(!active(&monday_night, at(9, 1, 0)), "Monday morning belongs to Sunday night");
        assert!(active(&monday_night, at(9, 22, 0)));
        assert!(active(&monday_night, at(9, 23, 59)));
        assert!(active(&monday_night, at(10, 0, 30)), "past midnight, it carries on");
        assert!(active(&monday_night, at(10, 2, 0)));
        assert!(!active(&monday_night, at(10, 2, 1)));
        assert!(!active(&monday_night, at(10, 22, 0)));
        let ends_monday = DynamicProfile {
            end_date: "2026-11-09".into(),
            ..monday_night.clone()
        };
        assert!(active(&ends_monday, at(10, 1, 0)), "the end date is the day it began");
        let on_the_ninth = DynamicProfile {
            month_day: 9,
            days: schedule::ALL_DAYS,
            ..monday_night
        };
        assert!(active(&on_the_ninth, at(10, 1, 0)) && !active(&on_the_ninth, at(9, 1, 0)));
    }

    #[test]
    fn rate_names_match_whatever_their_case() {
        assert_eq!(
            resolve("matingintervalmultiplier=x2", &|_| Some(1.0)),
            "matingintervalmultiplier=0.5"
        );
        assert_eq!(
            resolve("BABYCUDDLEINTERVALMULTIPLIER=x4", &|_| Some(1.0)),
            "BABYCUDDLEINTERVALMULTIPLIER=0.25"
        );
        assert_eq!(
            resolve("tributeitemexpirationseconds=x2", &|_| Some(100.0)),
            "tributeitemexpirationseconds=x2"
        );
        assert_eq!(problems("tributeitemexpirationseconds=1.5").len(), 1);
    }

    #[test]
    fn the_next_change_matches_looking_minute_by_minute() {
        let slow = |server: &Server, now: DateTime<Local>| {
            let current = active_names(server, now);
            (1..=NEXT_CHANGE_MINUTES)
                .map(|minutes| now - TimeDelta::seconds(now.second() as i64) + TimeDelta::minutes(minutes))
                .find(|at| active_names(server, *at) != current)
        };
        let night = DynamicProfile {
            name: "Night".into(),
            from: "22:00".into(),
            to: "02:30".into(),
            days: 1 | 4,
            ..DynamicProfile::default()
        };
        let weekend = DynamicProfile {
            name: "Weekend".into(),
            kind: KIND_JOINED,
            from: "18:00".into(),
            to: "23:00".into(),
            days: 16 | 32 | 64,
            ..DynamicProfile::default()
        };
        let once = DynamicProfile {
            name: "Once".into(),
            kind: KIND_ONE_OFF,
            start_date: "2026-11-11".into(),
            end_date: "2026-11-12".into(),
            from: "09:15".into(),
            to: "10:45".into(),
            ..DynamicProfile::default()
        };
        let dated = DynamicProfile {
            name: "Dated".into(),
            from: "06:00".into(),
            to: "07:00".into(),
            days: schedule::ALL_DAYS,
            start_date: "2026-11-13".into(),
            ..DynamicProfile::default()
        };
        let mut server = Server {
            dynamic_profiles: vec![night, weekend, once, dated],
            ..Server::default()
        };
        server.dynamic_override = "Once".into();
        server.dynamic_override_until = Some(at(8, 5, 5).timestamp());
        for start in [
            at(7, 12, 0),
            at(8, 0, 0),
            at(8, 21, 59),
            at(9, 1, 10),
            at(10, 23, 30),
            at(11, 9, 14),
            at(11, 9, 16),
            at(12, 12, 0),
            at(14, 3, 0),
        ] {
            for seconds in [0, 37] {
                let now = start + TimeDelta::seconds(seconds);
                assert_eq!(next_change(&server, now), slow(&server, now), "from {now}");
            }
        }
    }

    #[test]
    fn the_next_change_is_when_a_profile_starts_or_ends() {
        let window = DynamicProfile {
            name: "Evening".into(),
            from: "18:00".into(),
            to: "20:00".into(),
            days: schedule::ALL_DAYS,
            ..DynamicProfile::default()
        };
        let server = Server {
            dynamic_profiles: vec![window],
            ..Server::default()
        };
        let noon = saturday_noon();
        assert!(active_names(&server, noon).is_empty());
        let start = next_change(&server, noon).unwrap();
        assert_eq!(start.format("%H:%M").to_string(), "18:00");
        assert_eq!(active_names(&server, start), ["Evening"]);
        assert_eq!(next_change(&server, start).unwrap().format("%H:%M").to_string(), "20:01");
        assert_eq!(next_change(&Server::default(), noon), None, "nothing is scheduled");
    }

    // A deterministic one-transition zone, independent of the test runner's Windows time zone.
    #[derive(Clone, Copy, Debug)]
    struct TestZone {
        transition: NaiveDateTime,
        before: chrono::FixedOffset,
        after: chrono::FixedOffset,
    }

    #[derive(Clone, Copy, Debug)]
    struct TestOffset(TestZone, chrono::FixedOffset);

    impl Offset for TestOffset {
        fn fix(&self) -> chrono::FixedOffset {
            self.1
        }
    }

    impl TimeZone for TestZone {
        type Offset = TestOffset;

        fn from_offset(offset: &TestOffset) -> Self {
            offset.0
        }

        fn offset_from_local_date(&self, local: &NaiveDate) -> chrono::LocalResult<TestOffset> {
            self.offset_from_local_datetime(&local.and_time(NaiveTime::MIN))
        }

        fn offset_from_local_datetime(&self, local: &NaiveDateTime) -> chrono::LocalResult<TestOffset> {
            let matches = |offset: chrono::FixedOffset| {
                local
                    .checked_sub_signed(TimeDelta::seconds(i64::from(offset.local_minus_utc())))
                    .is_some_and(|utc| self.offset_from_utc_datetime(&utc).1 == offset)
            };
            match (matches(self.before), matches(self.after)) {
                (true, true) => chrono::LocalResult::Ambiguous(TestOffset(*self, self.before), TestOffset(*self, self.after)),
                (true, false) => chrono::LocalResult::Single(TestOffset(*self, self.before)),
                (false, true) => chrono::LocalResult::Single(TestOffset(*self, self.after)),
                (false, false) => chrono::LocalResult::None,
            }
        }

        fn offset_from_utc_date(&self, utc: &NaiveDate) -> TestOffset {
            self.offset_from_utc_datetime(&utc.and_time(NaiveTime::MIN))
        }

        fn offset_from_utc_datetime(&self, utc: &NaiveDateTime) -> TestOffset {
            TestOffset(*self, if *utc < self.transition { self.before } else { self.after })
        }
    }

    fn transition(month: u32, day: u32, hour: u32, before: i32, after: i32) -> TestZone {
        TestZone {
            transition: NaiveDate::from_ymd_opt(2026, month, day).unwrap().and_hms_opt(hour, 0, 0).unwrap(),
            before: chrono::FixedOffset::east_opt(before * 3600).unwrap(),
            after: chrono::FixedOffset::east_opt(after * 3600).unwrap(),
        }
    }

    #[test]
    fn forecast_checks_both_occurrences_and_the_offset_jump_itself() {
        let timeline = |from: &str, to: &str| Server {
            dynamic_profiles: vec![DynamicProfile {
                from: from.into(),
                to: to.into(),
                days: schedule::ALL_DAYS,
                ..DynamicProfile::default()
            }],
            ..Server::default()
        };
        let fall = transition(11, 1, 6, -4, -5);
        let utc = |delta| fall.from_utc_datetime(&(fall.transition + TimeDelta::minutes(delta)));
        let repeated = timeline("01:10", "01:20");
        assert_eq!(next_change_in(&repeated, utc(-50)), Some(utc(-39)), "first 01:10 through 01:20");
        assert_eq!(
            next_change_in(&repeated, utc(-39)),
            Some(utc(10)),
            "second 01:10 after the first window ended"
        );
        assert_eq!(next_change_in(&repeated, utc(10)), Some(utc(21)), "second 01:20 end minute");
        assert_eq!(
            next_change_in(&timeline("00:00", "01:20"), utc(-5)),
            Some(utc(0)),
            "the jump reenters this window"
        );

        let spring = transition(3, 8, 7, -5, -4);
        let utc = |delta| spring.from_utc_datetime(&(spring.transition + TimeDelta::minutes(delta)));
        assert_eq!(
            next_change_in(&timeline("02:10", "03:15"), utc(-10)),
            Some(utc(0)),
            "the skipped start becomes active at the jump"
        );
        assert_eq!(
            next_change_in(&timeline("01:30", "02:20"), utc(-10)),
            Some(utc(0)),
            "the skipped end becomes inactive at the jump"
        );
    }

    #[test]
    fn one_time_profile_is_not_deleted_during_the_first_repeated_hour() {
        let fall = transition(11, 1, 6, -4, -5);
        let utc = |delta| fall.from_utc_datetime(&(fall.transition + TimeDelta::minutes(delta)));
        let profile = DynamicProfile {
            kind: KIND_ONE_OFF,
            start_date: "2026-11-01".into(),
            end_date: "2026-11-01".into(),
            from: "01:10".into(),
            to: "01:20".into(),
            delete_when_done: true,
            ..DynamicProfile::default()
        };
        assert!(
            !finished_for_cleanup_in(&profile, utc(-30)),
            "01:30 before the fallback is not final"
        );
        assert!(running_window(&profile, utc(10).naive_local()).is_some(), "second 01:10");
        assert!(finished_for_cleanup_in(&profile, utc(20)), "second 01:20");
    }

    #[test]
    fn legacy_resolution_keeps_the_first_override_and_ordered_eligible_event_profiles() {
        let mut server: Server = serde_json::from_str(
            r#"{
            "dynamic_profiles": [
                {"name":"Weekend event", "kind":2, "start_date":"2026-11-07", "end_date":"2026-11-07",
                 "from":"10:00", "to":"11:00", "delete_when_done":true, "ini":"XPMultiplier=3"},
                {"name":"Weekend event", "ini":"XPMultiplier=4"},
                {"name":" Weekend event", "ini":"XPMultiplier=5"}
            ],
            "dynamic_paused":true, "schedule_events":true, "dynamic_override":"Weekend event"
        }"#,
        )
        .unwrap();
        server.events[4].profile = "Weekend event".into();
        server.dynamic_override_until = Some(at(7, 15, 0).timestamp());
        for (now, ini) in [(at(7, 10, 30), "XPMultiplier=3"), (at(7, 12, 0), "XPMultiplier=4")] {
            assert_eq!(profile_in_force(&server, now).unwrap().ini, ini, "legacy name resolution");
        }
        assert!(server.fix_live_settings());
        assert!(!server.fix_live_settings(), "normalization is idempotent");
        let first = server.dynamic_profiles[0].id.clone();
        let second = server.dynamic_profiles[1].id.clone();
        assert_ne!(first, second);
        assert_eq!(server.dynamic_override_id, first);
        assert_eq!(server.events[4].profile_ids, [first.clone(), second.clone()]);
        assert_eq!(profile_in_force(&server, at(7, 12, 0)).unwrap().id, second);
        server.schedule_events = false;
        assert!(
            profile_in_force(&server, at(7, 12, 0)).is_none(),
            "an expired override does not fall back to a duplicate"
        );
        server.schedule_events = true;
        server.dynamic_profiles[1].name = "Another name".into();
        let mut saved: Server = serde_json::from_str(&serde_json::to_string(&server).unwrap()).unwrap();
        assert!(!saved.fix_live_settings());
        assert_eq!(profile_in_force(&saved, at(7, 12, 0)).unwrap().name, "Another name");
        saved.dynamic_profiles.remove(1);
        saved.forget_profile(&second);
        assert_eq!(saved.events[4].profile_ids, std::slice::from_ref(&first));
        assert_eq!(saved.dynamic_override_id, first);
        assert_eq!(profile_in_force(&saved, at(7, 10, 30)).unwrap().ini, "XPMultiplier=3");
    }

    #[test]
    fn unreadable_dates_keep_a_profile_off_and_are_reported() {
        let now = Local::now();
        let profile = DynamicProfile {
            from: "00:00".into(),
            to: "23:59".into(),
            days: 127,
            start_date: "20/12/2026".into(),
            ..DynamicProfile::default()
        };
        assert!(!active(&profile, now));
        assert_eq!(profile_problems(&profile).len(), 1);
        let fine = DynamicProfile {
            start_date: String::new(),
            ..profile
        };
        assert!(active(&fine, now));
        assert!(profile_problems(&fine).is_empty());
    }

    #[test]
    fn overrides_beat_timed_profiles_until_they_run_out() {
        let now = Local::now();
        let timed = DynamicProfile {
            name: "Timed".into(),
            ini: "XPMultiplier=2".into(),
            from: "00:00".into(),
            to: "23:59".into(),
            days: 127,
            ..DynamicProfile::default()
        };
        let boost = DynamicProfile {
            name: "Boost".into(),
            ini: "XPMultiplier=5".into(),
            from: "00:00".into(),
            to: "00:00".into(),
            days: 0,
            ..DynamicProfile::default()
        };
        let mut server = Server {
            dynamic_profiles: vec![timed, boost],
            ..Server::default()
        };
        let rendered = |s: &Server| render_with(s, now, &|_| None);
        assert!(rendered(&server).starts_with("XPMultiplier=2\n"));
        server.dynamic_paused = true;
        assert!(rendered(&server).starts_with("XPMultiplier=1\n"), "paused means normal rates");
        server.dynamic_paused = false;
        server.dynamic_override = "Boost".into();
        server.dynamic_override_until = Some(now.timestamp() + 60);
        assert!(rendered(&server).starts_with("XPMultiplier=5\n"));
        server.dynamic_override_until = Some(now.timestamp() - 1);
        assert!(rendered(&server).starts_with("XPMultiplier=2\n"));
    }

    #[test]
    fn events_shorten_intervals_and_leave_fixed_settings_alone() {
        let base = |_: &str| Some(1.0);
        assert_eq!(resolve("MatingIntervalMultiplier=x2", &base), "MatingIntervalMultiplier=0.5");
        assert_eq!(
            resolve("DynamicColorsetChanceOverride=x2", &base),
            "DynamicColorsetChanceOverride=x2"
        );
        assert_eq!(resolve("XPMultiplier=x0", &base), "XPMultiplier=x0");
    }

    #[test]
    fn unusable_lines_are_reported() {
        assert!(
            problems("XPMultiplier=x2\nDynamicColorsetChanceOverride=0.25\nTributeDinoExpirationSeconds=86400\nDynamicColorset=Red")
                .is_empty()
        );
        assert_eq!(
            problems("DynamicColorsetChanceOverride=1.5\nDynamicColorset= ,\nTributeItemExpirationSeconds=1.5\nXPMultiplier=x0").len(),
            4
        );
    }

    #[test]
    fn colours_toggle_on_and_off() {
        let one = toggle_colour("XPMultiplier=x2", "Red");
        assert_eq!(one, "XPMultiplier=x2\nDynamicColorset=Red");
        let two = toggle_colour(&one, "Blue");
        assert_eq!(colours(&two), ["Red", "Blue"]);
        assert_eq!(toggle_colour(&toggle_colour(&two, "Blue"), "Red"), "XPMultiplier=x2");
    }

    #[test]
    fn colour_picker_edits_the_same_last_case_insensitive_assignment() {
        let mixed = "DYNAMICCOLORSET=Blue\nXPMultiplier=x2\n dynamiccolorset = Red ";
        let server = Server {
            dynamic_base: mixed.into(),
            ..Server::default()
        };
        let published = render_with(&server, saturday_noon(), &no_base);
        assert_eq!(setting_value(&published, "DynamicColorset").as_deref(), Some("Red"));
        assert_eq!(colours(mixed), ["Red"]);
        assert_eq!(
            toggle_colour(mixed, "Red"),
            "XPMultiplier=x2",
            "removes all case variants, not just the winner"
        );
        assert_eq!(colours(&toggle_colour(mixed, "Green")), ["Red", "Green"]);
    }

    #[test]
    fn transient_read_error_reuses_only_the_same_roots_last_complete_baseline() {
        let temp = std::env::temp_dir().join(format!("hub-baseline-{}", crate::config::new_id()));
        let marked = |leaf: &str| Server {
            folder: temp.join(leaf).to_string_lossy().into_owned(),
            endpoint: "same-profile".into(),
            dynamic_base: "XPMultiplier=x2".into(),
            ..Server::default()
        };
        let first = marked("first");
        let other = marked("other");
        for server in [&first, &other] {
            std::fs::create_dir_all(server.ini_dir()).unwrap();
        }
        let file = first.ini_dir().join("GameUserSettings.ini");
        std::fs::write(&file, "[ServerSettings]\nXPMultiplier=3\n").unwrap();
        let good = baseline(&first);
        assert!(good.problem.is_none());
        assert!(good.render(&first, saturday_noon()).unwrap().starts_with("XPMultiplier=6\n"));
        std::fs::remove_file(&file).unwrap();
        assert!(baseline(&first)
            .render(&first, saturday_noon())
            .unwrap()
            .starts_with("XPMultiplier=6\n"));
        // A directory at the file path deterministically fails on any OS, even for an administrator.
        std::fs::create_dir(&file).unwrap();
        std::fs::create_dir(other.ini_dir().join("GameUserSettings.ini")).unwrap();
        let retry = baseline(&first);
        assert!(retry.problem.unwrap().contains("last readable"));
        assert!(baseline(&first)
            .render(&first, saturday_noon())
            .unwrap()
            .starts_with("XPMultiplier=6\n"));
        let unknown = baseline(&other);
        assert!(unknown.problem.unwrap().contains("unavailable"));
        assert!(
            baseline(&other).render(&other, saturday_noon()).is_none(),
            "same endpoint after a move is not the same baseline"
        );
        std::fs::remove_dir(&file).unwrap();
        std::fs::write(file, "[ServerSettings]\nXPMultiplier=4\n").unwrap();
        assert!(baseline(&first)
            .render(&first, saturday_noon())
            .unwrap()
            .starts_with("XPMultiplier=8\n"));
        std::fs::remove_dir_all(&temp).unwrap();
    }
    fn saturday_noon() -> DateTime<Local> {
        Local.with_ymd_and_hms(2026, 11, 7, 12, 0, 0).unwrap()
    }

    fn no_base(_: &str) -> Option<f64> {
        None
    }

    #[test]
    fn rates_go_back_to_normal_when_nothing_is_active() {
        let ini = |key: &str| (key == "XPMultiplier").then_some(2.5);
        let quiet = render_with(&Server::default(), saturday_noon(), &ini);
        assert!(quiet.contains("XPMultiplier=2.5\n"), "the ini value is the normal one");
        assert!(quiet.contains("TamingSpeedMultiplier=1\n"), "and the default fills the gaps");
        assert!(quiet.contains("TributeDinoExpirationSeconds=86400\n"));

        let event = DynamicProfile {
            ini: "TamingSpeedMultiplier=3".into(),
            ..DynamicProfile::default()
        };
        let server = Server {
            dynamic_profiles: vec![event],
            ..Server::default()
        };
        let busy = render_with(&server, saturday_noon(), &ini);
        assert!(busy.contains("TamingSpeedMultiplier=3\n"));
        assert_eq!(busy.matches("TamingSpeedMultiplier").count(), 1);
        assert!(busy.contains("XPMultiplier=2.5\n"), "a profile leaves other rates alone");
        assert!(
            busy.contains("HarvestAmountMultiplier=1\n"),
            "an ended profile's rate must not stick"
        );
    }

    #[test]
    fn profile_applies_only_inside_its_window() {
        let weekend = DynamicProfile {
            ini: "XPMultiplier=2.0".into(),
            ..DynamicProfile::default()
        };
        let server = Server {
            dynamic_base: "XPMultiplier=1".into(),
            dynamic_profiles: vec![weekend],
            ..Server::default()
        };
        assert!(render_with(&server, saturday_noon(), &no_base).starts_with("XPMultiplier=1\nXPMultiplier=2.0\n"));
        let monday = Local.with_ymd_and_hms(2026, 11, 9, 12, 0, 0).unwrap();
        let normal = render_with(&server, monday, &no_base);
        assert!(normal.starts_with("XPMultiplier=1\n") && !normal.contains("XPMultiplier=2.0"));
    }

    #[test]
    fn window_can_cross_midnight() {
        let late = DynamicProfile {
            from: "22:00".into(),
            to: "02:00".into(),
            days: schedule::ALL_DAYS,
            ..DynamicProfile::default()
        };
        assert!(!active(&late, saturday_noon()));
        assert!(active(&late, Local.with_ymd_and_hms(2026, 11, 7, 23, 0, 0).unwrap()));
    }

    #[test]
    fn one_off_dates_limit_a_profile() {
        let once = DynamicProfile {
            start_date: "2026-12-01".into(),
            days: schedule::ALL_DAYS,
            ..DynamicProfile::default()
        };
        assert!(!active(&once, saturday_noon()));
    }

    #[test]
    fn a_monthly_profile_runs_on_its_day() {
        let monthly = DynamicProfile {
            month_day: 7,
            days: schedule::ALL_DAYS,
            ..DynamicProfile::default()
        };
        assert!(active(&monthly, saturday_noon()));
        let other = DynamicProfile { month_day: 8, ..monthly };
        assert!(!active(&other, saturday_noon()));
    }

    #[test]
    fn multipliers_scale_the_usual_value() {
        assert_eq!(resolve("XPMultiplier=x2", &|_| Some(1.5)), "XPMultiplier=3");
        assert_eq!(resolve("XPMultiplier=x2", &no_base), "XPMultiplier=2");
        assert_eq!(resolve("Name=xavier", &no_base), "Name=xavier");
    }

    #[test]
    fn an_event_can_switch_a_profile_on() {
        let mut server = Server {
            schedule_events: true,
            ..Server::default()
        };
        server.events[3].scheduled = true;
        server.events[3].profile = "Summer".into();
        server.dynamic_profiles.push(DynamicProfile {
            name: "Summer".into(),
            ini: "XPMultiplier=3".into(),
            days: 0,
            ..DynamicProfile::default()
        });
        let july = Local.with_ymd_and_hms(2026, 7, 20, 12, 0, 0).unwrap();
        assert!(render_with(&server, july, &no_base).starts_with("XPMultiplier=3\n"));
    }

    #[test]
    fn a_settings_file_that_stays_gone_falls_back_to_the_game_defaults() {
        let temp = std::env::temp_dir().join(format!("hub-cfg08-{}", crate::config::new_id()));
        let server = Server {
            folder: temp.to_string_lossy().into_owned(),
            dynamic_base: "XPMultiplier=x2".into(),
            ..Server::default()
        };
        std::fs::create_dir_all(server.ini_dir()).unwrap();
        let file = server.ini_dir().join("GameUserSettings.ini");
        std::fs::write(&file, "[ServerSettings]\nXPMultiplier=3\n").unwrap();
        let rates = || baseline(&server).render(&server, saturday_noon()).unwrap();
        assert!(rates().starts_with("XPMultiplier=6\n"));
        std::fs::remove_file(&file).unwrap();
        assert!(
            rates().starts_with("XPMultiplier=6\n"),
            "a file being replaced is gone for a moment"
        );
        assert!(baseline(&server).problem.unwrap().contains("missing"));
        let root = std::fs::canonicalize(server.ini_dir()).unwrap();
        let age = |by: Duration| {
            let mut kept = KEPT.lock().unwrap();
            let entry = kept.iter_mut().find(|entry| entry.root == root).unwrap();
            entry.missing_since = Some(entry.missing_since.expect("when it went is remembered").checked_sub(by).unwrap());
        };
        age(RECHECK_BASELINE / 2);
        assert!(rates().starts_with("XPMultiplier=6\n"));
        age(RECHECK_BASELINE);
        assert!(
            rates().starts_with("XPMultiplier=2\n"),
            "it was deleted, so the game's own value counts"
        );
        assert!(baseline(&server).problem.is_none());
        // Back and gone again starts the wait again.
        std::fs::write(&file, "[ServerSettings]\nXPMultiplier=4\n").unwrap();
        assert!(rates().starts_with("XPMultiplier=8\n"));
        std::fs::remove_file(&file).unwrap();
        assert!(rates().starts_with("XPMultiplier=8\n"));
        std::fs::remove_dir_all(&temp).unwrap();
    }

    #[test]
    fn a_server_that_never_started_previews_the_game_defaults() {
        let temp = std::env::temp_dir().join(format!("hub-pri209-{}", crate::config::new_id()));
        let server = Server {
            folder: temp.to_string_lossy().into_owned(),
            dynamic_base: "XPMultiplier=x2".into(),
            ..Server::default()
        };
        assert!(
            baseline(&server).problem.is_some(),
            "an install that can't be reached is still unknown"
        );
        std::fs::create_dir_all(&temp).unwrap();
        let fresh = baseline(&server);
        assert_eq!(fresh.problem, None);
        assert!(fresh.render(&server, saturday_noon()).unwrap().starts_with("XPMultiplier=2\n"));
        std::fs::create_dir_all(server.ini_dir()).unwrap();
        std::fs::write(server.ini_dir().join("GameUserSettings.ini"), "[ServerSettings]\nXPMultiplier=3\n").unwrap();
        assert!(baseline(&server)
            .render(&server, saturday_noon())
            .unwrap()
            .starts_with("XPMultiplier=6\n"));
        std::fs::remove_dir_all(&temp).unwrap();
    }

    #[test]
    fn a_text_value_that_starts_with_x_is_no_rate() {
        assert!(problems("SomeTextSetting=xmas").is_empty() && sendable("SomeTextSetting=xmas"));
        assert_eq!(problems("XPMultiplier=xmas").len(), 1, "a rate still needs a number");
        assert_eq!(problems("OtherRate=x-1").len(), 1, "and so does anything that is one");
    }

    #[test]
    fn negative_rates_and_expiration_seconds_are_rejected() {
        assert_eq!(problems("XPMultiplier=-5").len(), 1);
        assert!(!sendable("XPMultiplier=-5"));
        assert_eq!(problems("TributeItemExpirationSeconds=-10").len(), 1);
        assert!(!sendable("TributeItemExpirationSeconds=-10"));
        assert!(problems("XPMultiplier=0\nTributeItemExpirationSeconds=0").is_empty());
        assert!(sendable("XPMultiplier=0"));
        assert!(sendable("TributeItemExpirationSeconds=0"));
    }
}
