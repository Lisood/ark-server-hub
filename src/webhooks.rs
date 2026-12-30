//! Posts server events to Discord, Slack or Teams webhooks.
use crate::config::{NamedHook, Server, StopTexts, STOP_START};
#[cfg(test)]
use crate::net::blocked_destination;
use crate::net::{direct_link_agent, url_host};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// Links that couldn't be reached, and when to try them again. A short network fault must not silence alerts for good.
static PAUSED: Mutex<BTreeMap<String, Instant>> = Mutex::new(BTreeMap::new());
const PAUSE: Duration = Duration::from_secs(10 * 60);
/// A link that can't be reached is first paused this long, then twice as long for each failure in a row, up to `PAUSE`.
const PAUSE_FIRST: Duration = Duration::from_secs(30);
/// Per link: failures in a row, and alerts skipped while it was paused. Cleared by a post that goes through.
static TROUBLE: Mutex<BTreeMap<String, (u32, u32)>> = Mutex::new(BTreeMap::new());
const MAX_TROUBLE: usize = 256;
const WORKER_IDLE: Duration = Duration::from_secs(60);

fn pause_for(failures: u32) -> Duration {
    PAUSE_FIRST.saturating_mul(1u32 << failures.saturating_sub(1).min(5)).min(PAUSE)
}

type Job = Box<dyn FnOnce() + Send>;
/// One worker per link, so alerts to a link leave in the order they were raised.
static WORKERS: Mutex<BTreeMap<String, std::sync::mpsc::Sender<Job>>> = Mutex::new(BTreeMap::new());

fn in_order(link: &str, job: Job) {
    let mut workers = crate::engine::lock(&WORKERS);
    let mut job = Some(job);
    // A worker that died (a job panicked) or exited after being idle is replaced once.
    for _ in 0..2 {
        let worker = workers.entry(link.to_string()).or_insert_with(|| {
            let (queue, jobs) = std::sync::mpsc::channel::<Job>();
            let link_key = link.to_string();
            let _ = std::thread::Builder::new().spawn(move || loop {
                match jobs.recv_timeout(WORKER_IDLE) {
                    Ok(job) => job(),
                    Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                        let mut workers = crate::engine::lock(&WORKERS);
                        match jobs.try_recv() {
                            Ok(job) => {
                                drop(workers);
                                job();
                            }
                            Err(_) => {
                                workers.remove(&link_key);
                                return;
                            }
                        }
                    }
                    Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => return,
                }
            });
            queue
        });
        match worker.send(job.take().expect("job is kept until it is sent")) {
            Ok(()) => return,
            Err(failed) => {
                job = Some(failed.0);
                workers.remove(link);
            }
        }
    }
    if let Some(job) = job {
        let _ = std::thread::Builder::new().spawn(job);
    }
}
/// Links Discord is rate limiting, and until when. Alerts to them wait this out and are then sent.
static LIMITED: Mutex<BTreeMap<String, Instant>> = Mutex::new(BTreeMap::new());
/// How many times one alert is posted while Discord keeps answering 429.
const RATE_LIMIT_TRIES: usize = 3;
/// The longest a rate limit pauses a link, whatever Discord asks for.
const RATE_LIMIT_CAP: Duration = Duration::from_secs(60);
/// Used when a rate limit names no wait.
const RATE_LIMIT_DEFAULT: Duration = Duration::from_secs(5);
const DISCORD_DESCRIPTION: usize = 4096;

const INFO: u32 = 3_447_003;
const JOIN: u32 = 3_066_993;
const LEAVE: u32 = 15_158_332;
const BUSY: u32 = 15_844_367;
const RED: &str = "\u{1F534}";
const GREEN: &str = "\u{1F7E2}";
const YELLOW: &str = "\u{1F7E1}";
const BLUE: &str = "\u{1F535}";
const PURPLE: &str = "\u{1F7E3}";

#[derive(Clone, Copy, PartialEq)]
pub enum Tone {
    Info,
    Join,
    Leave,
    Busy,
}

/// What can trigger an alert; the order matches `Server::alerts`.
#[derive(Clone, Copy, PartialEq)]
pub enum Alert {
    Starting,
    Running,
    Stopping,
    Stopped,
    Updating,
    Players,
    Chat,
    AdminCommands,
    Countdown,
    NotResponding,
    /// Something nobody may be watching for went wrong: a crash, a failed backup, restart start or update.
    Failed,
}

pub const ALERTS: [(Alert, &str); 11] = [
    (Alert::Starting, "Server starting"),
    (Alert::Running, "Server is up"),
    (Alert::Stopping, "Server shutting down"),
    (Alert::Stopped, "Server stopped"),
    (Alert::Updating, "Server updating"),
    (Alert::Players, "Players join or leave"),
    (Alert::Chat, "Chat messages"),
    (Alert::AdminCommands, "Admin commands"),
    (Alert::Countdown, "Shutdown countdown"),
    (Alert::NotResponding, "Server not responding"),
    (Alert::Failed, "Crashes and failures"),
];
/// Where the shutdown countdown is among `ALERTS`.
pub const COUNTDOWN: usize = 8;

#[derive(Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct AlertRule {
    pub enabled: bool,
    pub message: String,
    /// Name of a saved webhook; empty means the server's own link.
    pub hook: String,
}

pub fn default_rules() -> Vec<AlertRule> {
    let messages = [
        "Startup in progress",
        "Ready for players",
        "Shutdown in progress",
        "Server offline",
        "Update in progress",
        "",
        "",
        "",
        "",
        "No response from the server",
        "",
    ];
    let on = [true, true, true, true, true, false, false, false, true, true, true];
    messages
        .iter()
        .zip(on)
        .map(|(message, enabled)| AlertRule {
            enabled,
            message: (*message).to_string(),
            hook: String::new(),
        })
        .collect()
}

/// The heading and colour an alert goes out with.
fn look(kind: Alert, tone: Tone) -> (&'static str, Tone) {
    match kind {
        Alert::Starting | Alert::Stopping | Alert::Countdown => ("Server Alert", Tone::Busy),
        Alert::Running => ("Server Alert", Tone::Join),
        Alert::Stopped | Alert::NotResponding | Alert::Failed => ("Server Alert", Tone::Leave),
        Alert::Updating => ("Server Alert", tone),
        Alert::Players => ("Player Alert", tone),
        Alert::Chat => ("Chat Message", tone),
        Alert::AdminCommands => ("Admin Command", tone),
    }
}

/// The plain wording of an alert, and the fuller line Discord shows when there is one.
fn wording(kind: Alert, tone: Tone, server: &str, message: &str) -> (String, Option<String>) {
    let state_line = |icon: &str| Some(format!("{icon} **{server}**\n{message}"));
    match kind {
        Alert::Players => {
            let (icon, verb) = if tone == Tone::Leave { (RED, "left") } else { (GREEN, "joined") };
            (format!("{message} {verb}"), Some(format!("{icon} **{server}** · {message} {verb}")))
        }
        Alert::Starting | Alert::Stopping => (message.to_string(), state_line(YELLOW)),
        Alert::Running => (message.to_string(), state_line(GREEN)),
        Alert::Stopped => (message.to_string(), state_line(RED)),
        Alert::Updating => (message.to_string(), state_line(BLUE)),
        Alert::NotResponding => (message.to_string(), state_line(PURPLE)),
        Alert::Failed => (message.to_string(), Some(format!("{RED} **{server}**: {message}"))),
        Alert::Chat | Alert::AdminCommands | Alert::Countdown => (message.to_string(), None),
    }
}

/// Stay within Discord's budget without splitting a Unicode scalar. Leave room for a notice
/// whenever the text sent is incomplete.
pub(crate) fn discord_text<'a>(text: &'a str, budget: usize, notice: &str) -> (std::borrow::Cow<'a, str>, bool) {
    let (notice, keep) = budget
        .checked_sub(notice.encode_utf16().count())
        .map_or(("", budget), |keep| (notice, keep));
    let mut units = 0;
    let mut end = 0;
    for (at, c) in text.char_indices() {
        units += c.len_utf16();
        if units > budget {
            return (format!("{}{notice}", text[..end].trim_end()).into(), true);
        }
        if units <= keep {
            end = at + c.len_utf8();
        }
    }
    (text.into(), false)
}

pub(crate) fn validate_webhook_url(url: &str) -> Result<(), String> {
    crate::net::validate_destination(url)?;
    if url.get(..7).is_some_and(|scheme| scheme.eq_ignore_ascii_case("http://"))
        && (slack_like(url)
            || url_host(url).is_some_and(|host| {
                ["discord.com", "discordapp.com"]
                    .iter()
                    .any(|domain| host == *domain || host.ends_with(&format!(".{domain}")))
            }))
    {
        return Err("use HTTPS for this webhook".into());
    }
    Ok(())
}

fn slack_like(url: &str) -> bool {
    url_host(url).is_some_and(|host| {
        host == "hooks.slack.com"
            || host == "office.com"
            || host.ends_with(".office.com")
            || host == "logic.azure.com"
            || host.ends_with(".logic.azure.com")
    })
}

/// Backslash-escapes what Discord reads as Markdown, so a player's text or name shows as typed and can't make a link.
/// Inside a bare link `_` and `#` are part of it, and a backslash there would open another address.
pub(crate) fn escape_markdown(text: &str) -> String {
    let mut in_link = false;
    text.char_indices().fold(String::with_capacity(text.len()), |mut out, (at, c)| {
        in_link = (in_link && !c.is_whitespace())
            || ["http://", "https://"].iter().any(|start| {
                text.as_bytes()[at..]
                    .get(..start.len())
                    .is_some_and(|here| here.eq_ignore_ascii_case(start.as_bytes()))
            });
        if "\\*_~`|>[]()#".contains(c) && !(in_link && "_#".contains(c)) {
            out.push('\\');
        }
        out.push(c);
        out
    })
}

/// What a player typed or is called is escaped for Discord's Markdown; the operator's own wording is left alone.
fn player_text<'a>(kind: Alert, url: &str, text: &'a str) -> std::borrow::Cow<'a, str> {
    if matches!(kind, Alert::Players | Alert::Chat | Alert::AdminCommands) && !slack_like(url) {
        escape_markdown(text).into()
    } else {
        text.into()
    }
}

/// A failure's text for a channel others read: no full paths of this PC, only their last names, and not which
/// secret is missing. The bell and hub.log have it all.
fn failure_text(text: &str) -> String {
    let unread = crate::config::UNREAD;
    let text = match text.find(unread) {
        Some(at) => {
            let named = text[..at].rfind(": ").map_or(0, |colon| colon + 2);
            format!("{}A saved secret{}", &text[..named], &text[at..])
        }
        None => text.to_string(),
    };
    without_folders(&text)
}

const SEPARATORS: [char; 2] = ['\\', '/'];

/// Where the last folder of a path ends, in the text from its start on, which may say more after it. A slash in those
/// words ("and/or", "3/4", "I/O", "DOMAIN\user") is none of the path's.
fn last_separator(text: &str) -> Option<usize> {
    /// The files a failure names. A folder's name with a dot in it is no file.
    const KINDS: [&str; 20] = [
        "acf",
        "ark",
        "arkprofile",
        "arktribe",
        "bak",
        "bat",
        "cmd",
        "dll",
        "exe",
        "ini",
        "json",
        "lnk",
        "lock",
        "log",
        "pak",
        "pdb",
        "tmp",
        "txt",
        "vdf",
        "zip",
    ];
    let backslashes = matches!(text.as_bytes().get(2), Some(b'\\')) || text.starts_with(r"\\");
    let mut last: Option<usize> = None;
    for (at, separator) in text.match_indices(['\\', '/']) {
        // Since the folder before it: a whole file name, or more words than a folder's name has.
        let since = &text[last.map_or(0, |last| last + 1)..at];
        let file_named = since.match_indices('.').any(|(dot, _)| {
            let rest = &since[dot + 1..];
            let kind = rest.chars().take_while(char::is_ascii_alphanumeric).count();
            KINDS.iter().any(|known| known.eq_ignore_ascii_case(&rest[..kind])) && rest[kind..].starts_with([' ', ',', ';', ')'])
        });
        let left = since.rsplit(char::is_whitespace).next().unwrap_or_default();
        let right = text[at + 1..].split(|c: char| !c.is_alphanumeric()).next().unwrap_or_default();
        let short = left.len() < since.len() && (1..=3).contains(&left.chars().count()) && (1..=3).contains(&right.chars().count());
        // A file of any other kind, when the account is named as whose doing it is: not a folder's name that happens
        // to hold a dot and a "by", nor with another file or folder after it, as an account has none.
        let after = text[at + 1..]
            .split(char::is_whitespace)
            .next()
            .unwrap_or_default()
            .trim_end_matches('.');
        let told = since[..since.len() - left.len()].strip_suffix(" by ").filter(|told| {
            ["held", "opened", "owned", "used", "locked"]
                .iter()
                .any(|doing| told.ends_with(&format!(" {doing}")))
        });
        let by_account = !after.contains(['.', '\\', '/'])
            && told.is_some_and(|told| {
                told.match_indices('.').any(|(dot, _)| {
                    let rest = &told[dot + 1..];
                    let kind = rest.chars().take_while(char::is_ascii_alphanumeric).count();
                    kind > 1 && !rest.starts_with(|c: char| c.is_ascii_digit()) && rest[kind..].starts_with([' ', ',', ';', ')'])
                })
            });
        let words = match separator {
            // A domain's name ahead of it, after a file's name.
            "\\" => {
                (file_named || by_account)
                    && left.len() < since.len()
                    && !left.is_empty()
                    && !left.contains(|c: char| SEPARATORS.contains(&c) || c.is_lowercase())
            }
            _ if backslashes => file_named || short || since.matches(' ').count() > 2,
            _ => file_named && short,
        };
        if !words {
            last = Some(at);
        }
    }
    last
}

fn without_folders(text: &str) -> String {
    let text = text.replace(r"\\?\UNC\", r"\\").replace(r"\\?\", "");
    let bytes = text.as_bytes();
    let begins = |at: &usize| {
        let (rest, at) = (&bytes[*at..], *at);
        let drive = rest.len() > 2 && rest[0].is_ascii_alphabetic() && rest[1] == b':' && matches!(rest[2], b'\\' | b'/');
        let before = at.checked_sub(1).map(|at| bytes[at]);
        // Not the "//" of a link, which follows its colon.
        let slashes = rest.starts_with(b"//") && !matches!(before, Some(b'/' | b':'));
        let share = (rest.starts_with(br"\\") || slashes) && rest.get(2).is_some_and(|next| !matches!(next, b'\\' | b'/' | b' '));
        let unix = rest.starts_with(b"/")
            && !rest.starts_with(b"//")
            // A byte before a slash can be the tail of a UTF-8 character in a username.
            && text[..at].chars().next_back().is_none_or(|c| c.is_whitespace() || matches!(c, '"' | '\'' | '(' | '[' | '='))
            && text[at + 1..]
                .split(|c: char| c.is_whitespace() || matches!(c, '"' | '<' | '>' | '|' | '?' | '*' | ':' | '\r' | '\n'))
                .next()
                .is_some_and(|segment| segment.contains('/'));
        ((drive || share) && before.is_none_or(|before| !before.is_ascii_alphanumeric() && before != b'\\')) || unix
    };
    let begun: Vec<usize> = (0..bytes.len()).filter(begins).collect();
    let mut out = String::with_capacity(text.len());
    let mut done = 0;
    for (number, &at) in begun.iter().enumerate() {
        out.push_str(&text[done..at]);
        // Up to what no path can hold, so a name with spaces is still all of it.
        let limit = begun.get(number + 1).copied().unwrap_or(text.len());
        let start = if text[at..].starts_with('/') { at + 1 } else { at + 2 };
        done = text[start..limit]
            .find(['"', '<', '>', '|', '?', '*', ':', '\r', '\n'])
            .map_or(limit, |end| start + end);
        let path = &text[at..done];
        let (folder, name) = last_separator(path).map_or(("", path), |cut| (&path[..cut], &path[cut + 1..]));
        // One that ends in a separator is named by the folder it names.
        out.push_str(if name.is_empty() || name.starts_with(char::is_whitespace) {
            folder.rsplit(SEPARATORS).next().unwrap_or_default()
        } else {
            ""
        });
        out.push_str(name);
    }
    out.push_str(&text[done..]);
    out
}

fn payload(url: &str, title: &str, server: &str, message: &str, tone: Tone, rich: Option<&str>) -> (Value, bool) {
    let text = format!("**{server}**: {message}");
    if slack_like(url) {
        // Player chat ends up here, and Slack treats <!channel> as a real ping.
        (
            json!({ "text": text.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;") }),
            false,
        )
    } else {
        let color = match tone {
            Tone::Info => INFO,
            Tone::Join => JOIN,
            Tone::Leave => LEAVE,
            Tone::Busy => BUSY,
        };
        let (description, truncated) = discord_text(rich.unwrap_or(&text), DISCORD_DESCRIPTION, "\n\n[Alert truncated]");
        (
            json!({
                "username": "Ark Server Hub",
                "allowed_mentions": { "parse": [] },
                "embeds": [{ "title": title, "description": description, "color": color, "timestamp": chrono::Local::now().to_rfc3339() }]
            }),
            truncated,
        )
    }
}

/// Sends and waits, for telling the user whether their link works.
pub fn test(url: &str, server: &str) -> Result<(), String> {
    validate_webhook_url(url)?;
    let (body, _) = payload(url, "Server Alert", server, "This is a test alert", Tone::Info, None);
    // The link holds a secret, which some errors repeat, so only a plain reason is kept.
    let response = direct_link_agent()
        .post(url)
        .send_json(&body)
        .map_err(|e| crate::net::plain_error(&e))?;
    let status = response.status().as_u16();
    if (300..400).contains(&status) {
        return Err(format!("the link redirected (status {status})"));
    }
    crate::engine::lock(&PAUSED).remove(url);
    crate::engine::lock(&TROUBLE).remove(url);
    Ok(())
}

pub fn paused(url: &str) -> bool {
    held_until(&PAUSED, url).is_some() || held_until(&LIMITED, url).is_some()
}

/// When a pause or rate limit on `url` in `links` runs out, while it hasn't yet.
fn held_until(links: &Mutex<BTreeMap<String, Instant>>, url: &str) -> Option<Instant> {
    crate::engine::lock(links).get(url).copied().filter(|until| Instant::now() < *until)
}

/// Keeps a failed send in the app's log. A link that can't be reached is paused, as retrying only piles up:
/// briefly at first, as a network blip passes, longer for each failure in a row. One Discord has
/// refused for good (deleted, or a wrong token) is paused for the longest time.
fn failed(url: &str, server: &str, error: &ureq::Error) {
    let gone = matches!(error, ureq::Error::StatusCode(401 | 403 | 404));
    if let ureq::Error::StatusCode(code) = error {
        if !gone && !(300..400).contains(code) {
            crate::engine::write_app_log(server, &format!("An alert was refused with status {code}"));
            return;
        }
    }
    let streak = {
        let mut trouble = crate::engine::lock(&TROUBLE);
        if trouble.len() >= MAX_TROUBLE && !trouble.contains_key(url) {
            let paused = crate::engine::lock(&PAUSED);
            let now = Instant::now();
            trouble.retain(|link, _| paused.get(link).is_some_and(|until| *until > now));
            if trouble.len() >= MAX_TROUBLE {
                trouble.clear();
            }
        }
        let entry = trouble.entry(url.to_string()).or_default();
        entry.0 = entry.0.saturating_add(1);
        entry.0
    };
    let wait = if gone { PAUSE } else { pause_for(streak) };
    let first = {
        let mut links = crate::engine::lock(&PAUSED);
        let now = Instant::now();
        links.retain(|_, until| *until > now);
        links.insert(url.to_string(), now + wait).is_none()
    };
    if first {
        // The link holds a secret, and some errors repeat it.
        let reason = if gone {
            format!(
                "The service refused it ({}). Replace it under Alerts",
                crate::net::plain_error(error)
            )
        } else if let ureq::Error::StatusCode(code @ 300..=399) = error {
            format!("The link redirected (status {code}). Use a direct link under Alerts")
        } else {
            crate::net::plain_error(error)
        };
        crate::engine::write_app_log(
            server,
            &format!("Alerts to this link are paused for {} seconds: {reason}", wait.as_secs()),
        );
    }
}

/// How long Discord wants a link left alone: the Retry-After header or else the JSON `retry_after`
/// (both in seconds, maybe fractional), kept between one second and a minute.
pub fn retry_wait(header: Option<&str>, body: Option<&Value>) -> Duration {
    let seconds = header
        .and_then(|text| text.trim().parse::<f64>().ok())
        .or_else(|| body.and_then(|json| json["retry_after"].as_f64()))
        .filter(|seconds| seconds.is_finite() && *seconds >= 0.0);
    seconds
        .map_or(RATE_LIMIT_DEFAULT, |seconds| {
            Duration::from_secs_f64(seconds.min(RATE_LIMIT_CAP.as_secs_f64()))
        })
        .clamp(Duration::from_secs(1), RATE_LIMIT_CAP)
}

/// Holds back sends to a rate limited link. A longer pause already running stays.
fn rate_limited(url: &str, server: &str, wait: Duration) {
    let until = Instant::now() + wait;
    let mut links = crate::engine::lock(&LIMITED);
    let now = Instant::now();
    links.retain(|_, until| *until > now);
    if links.get(url).is_some_and(|longer| *longer >= until) {
        return;
    }
    links.insert(url.to_string(), until);
    drop(links);
    crate::engine::write_app_log(
        server,
        &format!("Discord is limiting alerts, so this link waits {} seconds", wait.as_secs()),
    );
}

/// Keeps alerts that were dropped in the app's log, as errors, at most once a minute.
fn dropped(server: &str, why: &str, message: &str) {
    static LAST: Mutex<Option<Instant>> = Mutex::new(None);
    static SKIPPED: AtomicUsize = AtomicUsize::new(0);
    let due = {
        let mut last = crate::engine::lock(&LAST);
        let now = Instant::now();
        let due = last.is_none_or(|at| now.duration_since(at) >= Duration::from_secs(60));
        if due {
            *last = Some(now);
        }
        due
    };
    if !due {
        SKIPPED.fetch_add(1, Ordering::Relaxed);
        return;
    }
    let more = SKIPPED.swap(0, Ordering::Relaxed);
    let extra = if more > 0 {
        format!(", and {more} more since the last note")
    } else {
        String::new()
    };
    crate::engine::write_app_log_as(
        crate::engine::LogLevel::Error,
        server,
        &format!("An alert was dropped, as {why}: {message}{extra}"),
    );
}

/// How many alerts wait for each link, the one being posted included.
static WAITING: Mutex<BTreeMap<String, usize>> = Mutex::new(BTreeMap::new());
/// The most alerts that wait for one link. Each link has its own places, so one never takes another's. One waiting
/// is a small closure, not a thread.
const MAX_WAITING: usize = 64;

/// One place among those waiting for `url`, given back when dropped.
struct Turn {
    url: String,
}

impl Turn {
    fn take(url: &str) -> Option<Self> {
        let mut links = crate::engine::lock(&WAITING);
        let count = links.entry(url.to_string()).or_default();
        if *count >= MAX_WAITING {
            return None;
        }
        *count += 1;
        Some(Self { url: url.to_string() })
    }
}

impl Drop for Turn {
    fn drop(&mut self) {
        let mut links = crate::engine::lock(&WAITING);
        if let Some(count) = links.get_mut(&self.url) {
            *count -= 1;
            if *count == 0 {
                links.remove(&self.url);
            }
        }
    }
}

/// Counts an alert that isn't sent as its link is paused, to be told of when the pause ends.
fn skip_paused(url: &str) -> bool {
    let paused = held_until(&PAUSED, url).is_some();
    if paused {
        let mut trouble = crate::engine::lock(&TROUBLE);
        let entry = trouble.entry(url.to_string()).or_default();
        entry.1 = entry.1.saturating_add(1);
    }
    paused
}

struct Post {
    url: String,
    server: String,
    message: String,
    body: Value,
    truncated: bool,
}

impl Post {
    /// Sends it once. True when Discord's rate limit turned it away.
    fn limited(&self) -> bool {
        // Statuses are read here, as the error form of a 429 drops its Retry-After.
        match direct_link_agent()
            .post(&self.url)
            .config()
            .http_status_as_error(false)
            .build()
            .send_json(&self.body)
        {
            Ok(mut response) => {
                let status = response.status().as_u16();
                if status == 429 {
                    let header = response
                        .headers()
                        .get("retry-after")
                        .and_then(|v| v.to_str().ok())
                        .map(str::to_string);
                    let json = response.body_mut().with_config().limit(8192).read_json::<Value>().ok();
                    rate_limited(&self.url, &self.server, retry_wait(header.as_deref(), json.as_ref()));
                    return true;
                } else if status >= 300 {
                    failed(&self.url, &self.server, &ureq::Error::StatusCode(status));
                } else {
                    crate::engine::lock(&TROUBLE).remove(&self.url);
                    if self.truncated && response.status().is_success() {
                        crate::engine::write_app_log(
                            &self.server,
                            "Discord received a shortened alert because the full message exceeded its description limit",
                        );
                    }
                }
            }
            Err(error) => failed(&self.url, &self.server, &error),
        }
        false
    }

    /// A 429 says when to try again (https://docs.discord.com/developers/topics/rate-limits: "rely on the
    /// Retry-After header or retry_after field to determine when to retry"), so it waits and goes again.
    fn wait_and_send(&self) {
        for _ in 0..RATE_LIMIT_TRIES {
            if let Some(until) = held_until(&LIMITED, &self.url) {
                std::thread::sleep(until.saturating_duration_since(Instant::now()));
            }
            // It may have been paused while this one waited behind others.
            if skip_paused(&self.url) || !self.limited() {
                return;
            }
        }
        dropped(
            &self.server,
            &format!("Discord limited its link {RATE_LIMIT_TRIES} times in a row"),
            &self.message,
        );
    }
}

/// Sends in the background so a slow webhook can never stall the app.
pub fn send(url: &str, title: &str, server: &str, message: &str, tone: Tone, rich: Option<&str>) {
    // Only a link that can't be reached drops alerts; a rate limited one is waited out below.
    if url.is_empty() || skip_paused(url) {
        return;
    }
    if validate_webhook_url(url).is_err() {
        failed(url, server, &ureq::Error::BadUri(String::new()));
        return;
    }
    let skipped = crate::engine::lock(&TROUBLE)
        .get_mut(url)
        .map_or(0, |trouble| std::mem::take(&mut trouble.1));
    if skipped > 0 {
        crate::engine::write_app_log(server, &format!("{skipped} alerts to this link were skipped while it was paused"));
    }
    let Some(turn) = Turn::take(url) else {
        dropped(server, &format!("{MAX_WAITING} alerts already wait for its link"), message);
        return;
    };
    let (body, truncated) = payload(url, title, server, message, tone, rich);
    let post = Post {
        url: url.to_string(),
        server: server.to_string(),
        message: message.to_string(),
        body,
        truncated,
    };
    in_order(
        url,
        Box::new(move || {
            let _turn = turn;
            post.wait_and_send();
        }),
    );
}

fn rule(server: &Server, kind: Alert) -> Option<&AlertRule> {
    let index = ALERTS.iter().position(|(alert, _)| *alert == kind)?;
    server.alerts.get(index).filter(|rule| rule.enabled)
}

/// Whether an alert of this kind would be posted anywhere now: not to a link paused as it can't be reached.
pub fn reaches(server: &Server, hooks: &[NamedHook], kind: Alert) -> bool {
    rule(server, kind)
        .and_then(|rule| destination(server, hooks, &rule.hook))
        .is_some_and(|url| validate_webhook_url(url).is_ok() && held_until(&PAUSED, url).is_none())
}

pub fn is_on(server: &Server, kind: Alert) -> bool {
    rule(server, kind).is_some()
}

/// True for a countdown line the server repeated into chat, which players' chat alerts shouldn't carry.
pub fn countdown_echo(line: &str, alert_on: bool, ten_seconds: bool, counting: bool, texts: &StopTexts, reason: &str) -> bool {
    let tick = line
        .strip_prefix("SERVER: ")
        .and_then(|rest| rest.strip_suffix("..."))
        .is_some_and(|number| number.parse::<u32>().is_ok());
    if counting && !(alert_on && ten_seconds) && tick {
        return true;
    }
    if alert_on {
        return false;
    }
    if line == "SERVER: Shutdown cancelled!" {
        return true;
    }
    let found = |part: &str| part.trim().is_empty() || line.contains(part.trim());
    let seconds = !texts.seconds.trim().is_empty() && line.ends_with(texts.seconds.trim());
    // A reason typed for this one stop isn't the saved one, so only the rest can be matched then.
    let start = Some(texts.start.trim()).filter(|text| !text.is_empty()).unwrap_or(STOP_START);
    line.starts_with("SERVER: ") && line.contains(start) && (counting || seconds || found(reason)) && (seconds || found(&texts.end))
}

/// Whether two saved-link names are the same link. Delivery, rename and removal all compare names this way.
pub fn same_hook_name(a: &str, b: &str) -> bool {
    a.trim().to_lowercase() == b.trim().to_lowercase()
}

/// Where an alert whose rule selects `selector` goes. An empty selector means the server's own link. A name
/// that matches no saved link goes nowhere (`None`): the server's link is another audience, so it is not a fallback.
pub fn destination<'a>(server: &'a Server, hooks: &'a [NamedHook], selector: &str) -> Option<&'a str> {
    if selector.trim().is_empty() {
        return Some(&server.webhook_url);
    }
    hooks.iter().find(|h| same_hook_name(&h.name, selector)).map(|h| h.url.as_str())
}

/// Whether an alert this server has on goes nowhere: no link, or one that is gone or can't be used.
pub(crate) fn has_unsent(server: &Server, hooks: &[NamedHook]) -> bool {
    server
        .alerts
        .iter()
        .take(ALERTS.len())
        .any(|rule| rule.enabled && destination(server, hooks, &rule.hook).is_none_or(|url| validate_webhook_url(url).is_err()))
}

/// Notes once per server and name, not on every alert, that an alert names a link that doesn't exist.
fn unresolved(server: &str, name: &str) {
    static NOTED: Mutex<Option<std::collections::HashSet<(String, String)>>> = Mutex::new(None);
    let key = (server.to_string(), name.trim().to_lowercase());
    let mut guard = crate::engine::lock(&NOTED);
    let noted = guard.get_or_insert_with(Default::default);
    // Bounded: past this many distinct names the set starts over, which only repeats a note.
    if noted.len() >= 256 {
        noted.clear();
    }
    if !noted.insert(key) {
        return;
    }
    drop(guard);
    crate::engine::write_app_log(
        server,
        &format!(
            "An alert wasn't sent: it uses the saved link \"{}\", which no longer exists. Pick another link under Alerts.",
            name.trim()
        ),
    );
}

/// Where `alert` would post, for sending one post to servers that share a link.
#[cfg_attr(not(feature = "desktop"), allow(dead_code))]
pub(crate) fn link<'a>(server: &'a Server, hooks: &'a [NamedHook], kind: Alert) -> Option<&'a str> {
    destination(server, hooks, &rule(server, kind)?.hook)
}

/// Fires one alert if the server has it switched on. `text` replaces the rule's own message.
pub fn alert(server: &Server, hooks: &[NamedHook], kind: Alert, text: Option<&str>, tone: Tone) {
    let Some(rule) = rule(server, kind) else { return };
    let Some(url) = destination(server, hooks, &rule.hook) else {
        unresolved(&server.name, &rule.hook);
        return;
    };
    let folder = std::path::Path::new(&server.folder)
        .file_name()
        .map(|n| n.to_string_lossy().into_owned());
    let name = folder.filter(|_| server.alert_folder_name).unwrap_or_else(|| server.name.clone());
    let (title, tone) = look(kind, tone);
    let failure = text.filter(|_| kind == Alert::Failed).map(failure_text);
    let text = failure.as_deref().or(text);
    let (message, rich) = wording(kind, tone, &name, &player_text(kind, url, text.unwrap_or(&rule.message)));
    send(url, title, &name, &message, tone, rich.as_deref());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_unresolved_link_name_is_not_sent_to_the_server_link() {
        let server = Server {
            webhook_url: "https://example.org/default".into(),
            ..Server::default()
        };
        let hooks = vec![NamedHook {
            name: "Ops".into(),
            url: "https://example.org/ops".into(),
            ..NamedHook::default()
        }];
        assert_eq!(
            destination(&server, &hooks, ""),
            Some("https://example.org/default"),
            "an empty choice is the server's link"
        );
        assert_eq!(destination(&server, &hooks, "  "), Some("https://example.org/default"));
        assert_eq!(
            destination(&server, &hooks, "ops"),
            Some("https://example.org/ops"),
            "names match ignoring case"
        );
        assert_eq!(
            destination(&server, &hooks, "Removed"),
            None,
            "a missing name must not reach the default audience"
        );
        assert_eq!(destination(&server, &[], "Ops"), None);
    }

    #[test]
    fn countdown_lines_stay_out_of_chat_alerts_unless_asked_for() {
        let texts = StopTexts::default();
        let long = "SERVER: This server will stop in 5 minutes to update. Log out now to protect your progress.";
        let short = "SERVER: This server will stop in 30 seconds";
        assert!(countdown_echo("SERVER: Shutdown cancelled!", false, false, false, &texts, ""));
        assert!(
            countdown_echo(long, false, false, true, &texts, "saved reason"),
            "the reason here was typed for this stop"
        );
        assert!(!countdown_echo(long, false, false, false, &texts, "saved reason"));
        assert!(countdown_echo(short, false, false, false, &texts, "saved reason"));
        assert!(
            !countdown_echo(long, true, false, true, &texts, ""),
            "the countdown alert keeps them"
        );
        assert!(countdown_echo("SERVER: 10...", true, false, true, &texts, ""));
        assert!(countdown_echo("SERVER: 9...", true, false, true, &texts, ""));
        assert!(countdown_echo("SERVER: 9...", false, true, true, &texts, ""));
        assert!(!countdown_echo("SERVER: 9...", true, true, true, &texts, ""));
        assert!(
            !countdown_echo("SERVER: 9...", true, false, false, &texts, ""),
            "only during a countdown"
        );
        assert!(!countdown_echo("Rex: see you soon", false, false, true, &texts, ""));
        assert!(
            !countdown_echo("Bob: wait...", false, false, true, &texts, ""),
            "a player's line of the same length"
        );
        let blank = StopTexts {
            start: String::new(),
            end: String::new(),
            ..StopTexts::default()
        };
        assert!(
            !countdown_echo("SERVER: Saving", false, false, false, &blank, ""),
            "blank wording doesn't match everything"
        );
    }

    #[test]
    fn a_link_that_cant_be_reached_is_paused_and_its_secret_stays_out_of_the_log() {
        let url = "https://example.invalid/pause-test";
        assert!(!paused(url));
        failed(url, "Island", &ureq::Error::StatusCode(500));
        assert!(!paused(url), "a server error is only logged");
        failed(url, "Island", &ureq::Error::BadUri(url.to_string()));
        assert!(paused(url));
        crate::engine::lock(&PAUSED).insert(url.to_string(), Instant::now());
        assert!(!paused(url), "the pause runs out");
        crate::engine::lock(&PAUSED).remove(url);
        crate::engine::lock(&TROUBLE).remove(url);
    }

    #[test]
    fn a_blip_pauses_a_link_briefly_and_only_repeated_failures_lengthen_it() {
        let secs = |failures| pause_for(failures).as_secs();
        assert_eq!((secs(1), secs(2), secs(3), secs(5)), (30, 60, 120, 480));
        assert_eq!((secs(6), secs(50), secs(u32::MAX)), (600, 600, 600), "never past ten minutes");
        let url = "https://example.invalid/blip-test";
        failed(url, "Island", &ureq::Error::BadUri(url.to_string()));
        let until = *crate::engine::lock(&PAUSED).get(url).unwrap();
        assert!(
            until <= Instant::now() + Duration::from_secs(30),
            "the first failure pauses for 30 seconds"
        );
        crate::engine::lock(&PAUSED).remove(url);
        // The pause ended, and a second failure straight after pauses twice as long.
        failed(url, "Island", &ureq::Error::BadUri(url.to_string()));
        assert!(*crate::engine::lock(&PAUSED).get(url).unwrap() > Instant::now() + Duration::from_secs(30));
        crate::engine::lock(&PAUSED).remove(url);
        crate::engine::lock(&TROUBLE).remove(url);
    }

    #[test]
    fn a_link_discord_refuses_for_good_is_paused() {
        for code in [401, 403, 404] {
            let url = format!("https://example.invalid/refused-{code}");
            failed(&url, "Island", &ureq::Error::StatusCode(code));
            assert!(paused(&url), "{code}");
            assert!(
                *crate::engine::lock(&PAUSED).get(&url).unwrap() > Instant::now() + Duration::from_secs(9 * 60),
                "the longest pause"
            );
            crate::engine::lock(&PAUSED).remove(&url);
            crate::engine::lock(&TROUBLE).remove(&url);
        }
    }

    #[test]
    fn alerts_to_one_link_leave_in_the_order_they_were_raised() {
        // The first is turned away once, so later ones would overtake it on threads of their own.
        let limited = "HTTP/1.1 429 Too Many Requests\r\nRetry-After: 1\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
        let (url, server) = stand_in(vec![limited, OK, OK, OK, OK], Duration::from_millis(20), Duration::from_secs(8));
        for n in 0..4 {
            send(&url, "Server Alert", "Island", &format!("alert {n}"), Tone::Info, None);
        }
        let order: Vec<_> = server
            .join()
            .unwrap()
            .iter()
            .map(|body| (0..4).find(|n| body.contains(&format!("alert {n}"))))
            .collect();
        assert_eq!(order, [Some(0), Some(0), Some(1), Some(2), Some(3)]);
    }

    #[test]
    fn a_dead_link_never_takes_the_places_of_a_healthy_one() {
        // It accepts connections and never answers, as a stalled service does.
        let dead = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let dead_url = format!("http://{}/hook", dead.local_addr().unwrap());
        for _ in 0..40 {
            send(&dead_url, "Server Alert", "Dead link test", "Bob joined", Tone::Info, None);
        }
        let (healthy, server) = stand_in(vec![OK], Duration::ZERO, Duration::from_secs(5));
        send(&healthy, "Server Alert", "Island", "Server stopped unexpectedly", Tone::Leave, None);
        assert_eq!(
            server.join().unwrap().len(),
            1,
            "the crash alert to the healthy link is sent at once"
        );
    }

    #[test]
    fn alerts_queued_behind_a_failure_are_skipped_and_it_counts_once() {
        let (url, server) = stand_in(vec!["", OK, OK, OK, OK, OK], Duration::from_millis(500), Duration::from_secs(3));
        for n in 0..6 {
            send(&url, "Server Alert", "Island", &format!("alert {n}"), Tone::Info, None);
        }
        let bodies = server.join().unwrap();
        let trouble = crate::engine::lock(&TROUBLE).get(&url).copied();
        crate::engine::lock(&PAUSED).remove(&url);
        crate::engine::lock(&TROUBLE).remove(&url);
        assert_eq!(bodies.len(), 1, "those queued when it failed are not tried too: {bodies:?}");
        assert_eq!(
            trouble,
            Some((1, 5)),
            "one failure in a row, so 30 seconds, and five skipped alerts to report"
        );
    }

    #[test]
    fn a_players_text_cannot_make_a_link_or_formatting_in_discord() {
        let discord = "https://discord.com/api/webhooks/1/abc";
        let chat = player_text(
            Alert::Chat,
            discord,
            "[Free ARK skins](https://phish.example) **hi** _x_ `y` ~~z~~ ||s|| # h > q",
        );
        assert_eq!(
            chat,
            "\\[Free ARK skins\\]\\(https://phish.example\\) \\*\\*hi\\*\\* \\_x\\_ \\`y\\` \\~\\~z\\~\\~ \\|\\|s\\|\\| \\# h \\> q"
        );
        assert_eq!(player_text(Alert::Players, discord, "Bad**Name"), "Bad\\*\\*Name");
        let linked = player_text(
            Alert::Chat,
            discord,
            "_see_ https://ark.example/my_base_map#part_2 now_ and [x](https://evil.example/a_b)",
        );
        assert_eq!(
            linked, "\\_see\\_ https://ark.example/my_base_map#part_2 now\\_ and \\[x\\]\\(https://evil.example/a_b\\)",
            "a bare link still opens what was typed, and no text can hide one"
        );
        assert_eq!(
            player_text(Alert::Chat, "https://hooks.slack.com/services/x", "[a](b)"),
            "[a](b)",
            "Slack has its own escaping"
        );
        assert_eq!(
            player_text(Alert::Starting, discord, "**Booting up**"),
            "**Booting up**",
            "the operator's own wording keeps its formatting"
        );
    }

    #[test]
    fn retry_after_comes_from_the_header_then_the_body_and_is_capped() {
        let body = json!({ "retry_after": 2.5 });
        assert_eq!(retry_wait(Some("7"), Some(&body)), Duration::from_secs(7));
        assert_eq!(retry_wait(None, Some(&body)), Duration::from_millis(2500));
        assert_eq!(retry_wait(Some("soon"), Some(&body)), Duration::from_millis(2500));
        assert_eq!(retry_wait(Some("3600"), None), RATE_LIMIT_CAP);
        assert_eq!(retry_wait(Some("0"), None), Duration::from_secs(1));
        assert_eq!(retry_wait(Some("-4"), None), RATE_LIMIT_DEFAULT);
        assert_eq!(retry_wait(Some("NaN"), None), RATE_LIMIT_DEFAULT);
        assert_eq!(retry_wait(None, None), RATE_LIMIT_DEFAULT);
    }

    #[test]
    fn a_rate_limit_pauses_the_link_without_cutting_a_longer_pause_short() {
        let url = "https://example.invalid/rate-test";
        rate_limited(url, "Island", Duration::from_secs(30));
        assert!(paused(url));
        let first = *crate::engine::lock(&LIMITED).get(url).unwrap();
        rate_limited(url, "Island", Duration::from_secs(2));
        assert_eq!(*crate::engine::lock(&LIMITED).get(url).unwrap(), first);
        crate::engine::lock(&LIMITED).remove(url);
    }

    #[test]
    fn each_alert_has_its_own_colour_and_heading() {
        let colour = |kind: Alert, tone: Tone| {
            let (title, tone) = look(kind, tone);
            (
                title,
                payload("https://discord.com/api/webhooks/1/x", title, "A", "up", tone, None).0["embeds"][0]["color"]
                    .as_u64()
                    .unwrap(),
            )
        };
        assert_eq!(colour(Alert::Starting, Tone::Info), ("Server Alert", u64::from(BUSY)));
        assert_eq!(colour(Alert::Running, Tone::Info), ("Server Alert", u64::from(JOIN)));
        assert_eq!(colour(Alert::Stopped, Tone::Info), ("Server Alert", u64::from(LEAVE)));
        assert_eq!(colour(Alert::Players, Tone::Join), ("Player Alert", u64::from(JOIN)));
        assert_eq!(colour(Alert::Chat, Tone::Info).0, "Chat Message");
    }

    #[test]
    fn discord_gets_the_fuller_line_and_everyone_else_the_plain_one() {
        let (plain, rich) = wording(Alert::Players, Tone::Join, "Island", "Rex");
        assert_eq!(plain, "Rex joined");
        assert_eq!(rich.as_deref(), Some("\u{1F7E2} **Island** · Rex joined"));
        assert_eq!(wording(Alert::Players, Tone::Leave, "Island", "Rex").0, "Rex left");
        let (_, rich) = wording(Alert::Running, Tone::Join, "Island", "Ready for players");
        assert_eq!(rich.as_deref(), Some("\u{1F7E2} **Island**\nReady for players"));
        assert_eq!(wording(Alert::Chat, Tone::Info, "Island", "hi").1, None);
        let (discord, _) = payload("https://discord.com/api/webhooks/1/x", "T", "A", "up", Tone::Info, Some("rich"));
        assert_eq!(discord["embeds"][0]["description"], "rich");
        let (slack, _) = payload("https://hooks.slack.com/services/x", "T", "A", "up", Tone::Info, Some("rich"));
        assert_eq!(slack["text"], "**A**: up");
    }

    #[test]
    fn picks_the_shape_from_the_url() {
        let (discord, _) = payload("https://discord.com/api/webhooks/1/x", "Server Alert", "A", "up", Tone::Join, None);
        assert_eq!(discord["embeds"][0]["color"], JOIN);
        let (slack, _) = payload("https://hooks.slack.com/services/x", "Server Alert", "A", "up", Tone::Info, None);
        assert_eq!(slack["text"], "**A**: up");
        let (ping, _) = payload(
            "https://hooks.slack.com/services/x",
            "Server Alert",
            "A",
            "<!channel>",
            Tone::Info,
            None,
        );
        assert_eq!(ping["text"], "**A**: &lt;!channel&gt;");
    }

    #[test]
    fn discord_budgets_the_final_description_and_marks_truncation() {
        let url = "https://discord.com/api/webhooks/1/x";
        let boundary = "😀".repeat(DISCORD_DESCRIPTION / 2);
        let (exact, truncated) = payload(url, "T", "A", "B", Tone::Info, Some(&boundary));
        assert_eq!(exact["embeds"][0]["description"], boundary);
        assert!(!truncated);
        let name = "α".repeat(4000);
        let message = "😀".repeat(200);
        let formatted = format!("**{name}** {message}");
        for rich in [None, Some(formatted.as_str())] {
            let (body, truncated) = payload(url, "T", &name, &message, Tone::Info, rich);
            let description = body["embeds"][0]["description"].as_str().unwrap();
            assert!(truncated && description.ends_with("[Alert truncated]"));
            assert!(description.encode_utf16().count() <= DISCORD_DESCRIPTION);
        }
    }

    #[test]
    fn every_alert_has_a_rule() {
        assert_eq!(default_rules().len(), ALERTS.len());
    }

    #[test]
    fn invalid_and_redirecting_alerts_allow_fallback_until_corrected() {
        let mut server = Server {
            webhook_url: "http://[fd00:ec2::254]/blocked".into(),
            ..Server::default()
        };
        assert!(!reaches(&server, &[], Alert::Failed));
        let url = "https://example.invalid/redirect-paused";
        server.webhook_url = url.into();
        failed(url, "Island", &ureq::Error::StatusCode(307));
        assert!(!reaches(&server, &[], Alert::Failed));
        crate::engine::lock(&PAUSED).remove(url);
        crate::engine::lock(&TROUBLE).remove(url);
    }

    #[test]
    fn a_paused_link_reaches_nobody() {
        let url = "https://example.invalid/reaches-test";
        let server = Server {
            webhook_url: url.into(),
            ..Server::default()
        };
        assert!(reaches(&server, &[], Alert::Failed));
        crate::engine::lock(&PAUSED).insert(url.to_string(), Instant::now() + PAUSE);
        assert!(!reaches(&server, &[], Alert::Failed), "so a crash posts as stopped instead");
        crate::engine::lock(&PAUSED).remove(url);
    }

    /// The body of one HTTP request read from `stream`.
    fn read_request(stream: &mut std::net::TcpStream) -> String {
        use std::io::Read;
        stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let (mut data, mut buf) = (Vec::new(), [0u8; 4096]);
        loop {
            let read = stream.read(&mut buf).unwrap_or(0);
            if read == 0 {
                return String::from_utf8_lossy(&data).into_owned();
            }
            data.extend_from_slice(&buf[..read]);
            let text = String::from_utf8_lossy(&data).into_owned();
            if let Some(end) = text.find("\r\n\r\n") {
                let length = text[..end]
                    .lines()
                    .find_map(|line| {
                        line.to_ascii_lowercase()
                            .strip_prefix("content-length:")
                            .and_then(|v| v.trim().parse::<usize>().ok())
                    })
                    .unwrap_or(0);
                if data.len() >= end + 4 + length {
                    return text[end + 4..].to_string();
                }
            }
        }
    }

    const OK: &str = "HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n";

    /// A stand-in for a webhook service. It gives each post in turn the next of `replies` (an empty one hangs
    /// up without an answer) after `wait`, and hands back the bodies it got within `within`.
    fn stand_in(replies: Vec<&'static str>, wait: Duration, within: Duration) -> (String, std::thread::JoinHandle<Vec<String>>) {
        use std::io::Write;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let url = format!("http://{}/hook", listener.local_addr().unwrap());
        let server = std::thread::spawn(move || {
            let mut bodies = Vec::new();
            let deadline = Instant::now() + within;
            for reply in replies {
                let mut stream = loop {
                    match listener.accept() {
                        Ok((stream, _)) => break stream,
                        Err(_) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(10)),
                        Err(_) => return bodies,
                    }
                };
                stream.set_nonblocking(false).unwrap();
                bodies.push(read_request(&mut stream));
                std::thread::sleep(wait);
                let _ = stream.write_all(reply.as_bytes());
            }
            bodies
        });
        (url, server)
    }

    #[test]
    fn a_posted_failure_names_no_folder_of_this_pc_and_no_secret() {
        let (url, posts) = stand_in(vec![OK, OK, OK], Duration::ZERO, Duration::from_secs(5));
        let server = Server {
            name: "Island".into(),
            webhook_url: url,
            missing_secrets: vec!["The join password".into(), "The waiting change to SpectatorPassword".into()],
            ..Server::default()
        };
        let hold = server.start_hold().unwrap();
        for text in [
            r"Backup failed: C:\Users\Pat Doe\ark\Saved\Map.ark: denied".to_string(),
            hold.clone(),
            format!("Didn't start: {hold}"),
        ] {
            alert(&server, &[], Alert::Failed, Some(&text), Tone::Leave);
        }
        let posts = posts.join().unwrap();
        assert!(
            posts[0].contains("Backup failed: Map.ark: denied") && !posts[0].contains("Pat"),
            "{}",
            posts[0]
        );
        for post in &posts[1..] {
            assert!(
                post.contains("A saved secret")
                    && post.contains("Island isn't started")
                    && !post.contains("join password")
                    && !post.contains("Spectator"),
                "{post}"
            );
        }
        assert!(posts[2].contains("Didn't start: A saved secret"), "{}", posts[2]);
    }

    #[test]
    fn the_named_place_of_an_alert_is_its_own() {
        assert!(ALERTS[COUNTDOWN].0 == Alert::Countdown);
        // The alerts the page shows no message box for.
        let own: Vec<usize> = (0..ALERTS.len())
            .filter(|i| matches!(ALERTS[*i].0, Alert::Players | Alert::Chat | Alert::AdminCommands | Alert::Countdown))
            .collect();
        assert_eq!(own, (5..=8).collect::<Vec<usize>>());
    }

    #[test]
    fn every_kind_of_path_is_cut_to_its_name_and_other_text_stays() {
        for (text, posted) in [
            ("Backup failed: /home/José/ark/Saved/Map.ark", "Backup failed: Map.ark"),
            ("Failed: /home/pat (host)/ark/Saved/Game.ini", "Failed: Game.ini"),
            ("Failed: /数据/a-b_/files/Game.ini", "Failed: Game.ini"),
            ("see https://[::1]/a/b", "see https://[::1]/a/b"),
            (r"from C:\a b\c.zip to D:/e/f g.zip, done", "from c.zip to f g.zip, done"),
            (
                r"C:\Users\m\x.ini couldn't be read and/or written",
                "x.ini couldn't be read and/or written",
            ),
            (r"C:\Users\m\x.ini is open, 3/4 done", "x.ini is open, 3/4 done"),
            (r"C:\Users\m\x.ini is held by DOMAIN\user", r"x.ini is held by DOMAIN\user"),
            (r"C:\Users\Pat.B Roe\x.ini is open", "x.ini is open"),
            (r"C:\Users\m\my.ini files\a b\x.ini", "x.ini"),
            ("//nas/Ark Share/x.ini is open", "x.ini is open"),
            ("copied to //nas/share/", "copied to share"),
            ("half // half", "half // half"),
            (r"failed:C:\Users\m\x.ini", "failed:x.ini"),
            (r"C:\Users\m\ark I/O error", "ark I/O error"),
            (
                r"C:\Users\m\ark couldn't be opened for reading/writing",
                "ark couldn't be opened for reading/writing",
            ),
            ("D:/Users/m/x.zip is missing and/or damaged", "x.zip is missing and/or damaged"),
            ("C:/Users/Al.B Roe/ark/x.ini is open", "x.ini is open"),
            (r"C:/Users/Pat Doe/ark\Saved\x.ini", "x.ini"),
            (r"C:\Users\Pat Doe/ark/x.ini", "x.ini"),
            (r"\\nas\Ark Share\x.ini couldn't be read", "x.ini couldn't be read"),
            (r"\\?\C:\Users\m\x.ini (os error 5)", "x.ini (os error 5)"),
            (r"\\?\UNC\nas\share\x.ini", "x.ini"),
            (r#"cannot open "C:\Users\m\x.ini" now"#, r#"cannot open "x.ini" now"#),
            (r"no space on D:\ now", "no space on D: now"),
            (r"C:\Users\m\ark\ is missing", "ark is missing"),
            (r"C:\Users\m\x.ini: C:\Users\m\y.ini: é", "x.ini: y.ini: é"),
            (
                "see https://example.org/a/b at 10:30, 3/4 done",
                "see https://example.org/a/b at 10:30, 3/4 done",
            ),
            ("Server stopped unexpectedly", "Server stopped unexpectedly"),
        ] {
            assert_eq!(without_folders(text), posted, "{text}");
        }
    }

    #[test]
    fn a_file_of_any_kind_before_an_account_keeps_the_words_between() {
        for (text, posted) in [
            (r"C:\Users\m\x.sav is held by DOMAIN\user", r"x.sav is held by DOMAIN\user"),
            (r"C:\Users\m\world.bin, opened by PC-7\svc", r"world.bin, opened by PC-7\svc"),
            (
                r"\\nas\share\x.profilebak is owned by NT-AUTHORITY\system",
                r"x.profilebak is owned by NT-AUTHORITY\system",
            ),
            // Still folders: no file before it, no account, or a folder's own name.
            (r"C:\Users\m\made by ACME\x.ini", "x.ini"),
            (r"C:\Users\J.R SMITH\x.ini is open", "x.ini is open"),
            (r"C:\Users\v1.2 files\stored by acme\x.ini", "x.ini"),
            (r"C:\Users\m\x.sav files\ARK\y.ini", "y.ini"),
            (r"C:\Users\m\v1.2 mods by ACME\x.ini", "x.ini"),
            (r"C:\Users\m\v1.2 mods by ACME\my file.ini is open", "my file.ini is open"),
            (r"C:\Users\m\Al.B maps held by ACME\x.ini", "x.ini"),
            (r"C:\Users\m\x.sav packs by ACME\readme", "readme"),
            (r"\\nas\v1.2 mods by ACME\x.ini couldn't be read", "x.ini couldn't be read"),
            (r"C:\v1.2 used by ACME\sub\x.ini", "x.ini"),
        ] {
            assert_eq!(without_folders(text), posted, "{text}");
        }
    }

    #[test]
    fn a_rate_limited_alert_is_sent_again_after_retry_after() {
        use std::io::Write;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let url = format!("http://{}/hook", listener.local_addr().unwrap());
        let limited = r#"{"message": "You are being rate limited.", "retry_after": 1.0, "global": false}"#;
        let replies = [
            format!("HTTP/1.1 429 Too Many Requests\r\nRetry-After: 1\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{limited}", limited.len()),
            "HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n".to_string(),
        ];
        let server = std::thread::spawn(move || {
            let mut bodies = Vec::new();
            let deadline = Instant::now() + Duration::from_secs(10);
            for reply in replies {
                let mut stream = loop {
                    match listener.accept() {
                        Ok((stream, _)) => break stream,
                        Err(_) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(20)),
                        Err(_) => return bodies,
                    }
                };
                stream.set_nonblocking(false).unwrap();
                bodies.push(read_request(&mut stream));
                stream.write_all(reply.as_bytes()).unwrap();
            }
            bodies
        });
        send(&url, "Server Alert", "Island", "Server offline", Tone::Leave, None);
        let bodies = server.join().unwrap();
        assert_eq!(
            bodies.len(),
            2,
            "the alert Discord limited is posted again once retry_after has passed"
        );
        assert_eq!(bodies[0], bodies[1]);
    }

    #[test]
    fn one_limited_link_never_takes_the_places_of_a_healthy_one() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let healthy = format!("http://{}/hook", listener.local_addr().unwrap());
        // Nothing is posted to it: its limit outlasts the test.
        let limited = "http://127.0.0.1:9/limited-test";
        crate::engine::lock(&LIMITED).insert(limited.to_string(), Instant::now() + Duration::from_secs(20));
        for _ in 0..MAX_WAITING + 8 {
            send(limited, "Server Alert", "Limited test", "Bob joined", Tone::Info, None);
        }
        send(&healthy, "Server Alert", "Island", "Server stopped unexpectedly", Tone::Leave, None);
        let began = Instant::now();
        let mut arrived = false;
        while !arrived && began.elapsed() < Duration::from_secs(5) {
            arrived = listener.accept().is_ok();
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(arrived, "the healthy link's alert is sent at once");
        crate::engine::flush_app_log();
        let log = std::fs::read_to_string(crate::engine::app_log_path()).unwrap_or_default();
        assert!(
            log.lines()
                .any(|line| line.contains("[Error][Limited test]") && line.contains("dropped")),
            "an alert that can't wait is named as lost in hub.log"
        );
    }

    #[test]
    fn webhook_urls_reject_redirects_bad_schemes_link_local_and_host_spoofing() {
        for bad in [
            "ftp://example.com/hook",
            "file:///etc/passwd",
            "http://169.254.169.254/latest/meta-data/",
            "http://[::ffff:169.254.169.254]/latest/meta-data/",
            "http://[fe80::1]/hook",
            "http://[fd00:ec2::254]/hook",
            "http://metadata.google.internal/hook",
            "http://0.1.2.3/hook",
            "http://224.0.0.1/hook",
            "http://[ff02::1]/hook",
            "http://discord.com/api/webhooks/1/test",
            "http://hooks.slack.com/services/fixture",
            "http://0.0.0.0/hook",
            "http://[::]/hook",
            "https://example.com/with space",
            "https://example.com:65536/hook",
            "https://[::1]:0/hook",
            "https://user@example.com/hook",
        ] {
            assert!(validate_webhook_url(bad).is_err(), "{bad}");
            assert!(test(bad, "Island").is_err(), "{bad}");
        }
        assert!(blocked_destination("::ffff:169.254.1.1".parse().unwrap()));
        assert!(!blocked_destination("192.168.1.10".parse().unwrap()));
        assert!(!blocked_destination("::1".parse().unwrap()));
        assert!(slack_like("https://hooks.slack.com/services/a/b"));
        assert!(slack_like("HTTPS://HOOKS.SLACK.COM/services/a/b"));
        assert!(slack_like("https://foo.webhook.office.com/webhookb2/x"));
        assert!(!slack_like("https://discord.com/api/webhooks/1/hooks.slack.com"));
        assert!(!slack_like("https://evil.example/?office.com"));

        let redirect =
            "HTTP/1.1 307 Temporary Redirect\r\nLocation: http://127.0.0.1:9/secret\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
        let (url, server) = stand_in(vec![redirect], Duration::ZERO, Duration::from_secs(5));
        let err = test(&url, "Island").unwrap_err();
        let _ = server.join().unwrap();
        assert!(err.contains("redirected"), "{err}");

        assert_eq!(
            without_folders("Backup failed: /home/pat/ark/Saved/Map.ark: denied"),
            "Backup failed: Map.ark: denied"
        );
        assert_eq!(
            without_folders("failed: /var/lib/ark-server-hub/My Saves/Game.ini"),
            "failed: Game.ini"
        );
        assert_eq!(without_folders("run /help or 3/4"), "run /help or 3/4");
    }
}
