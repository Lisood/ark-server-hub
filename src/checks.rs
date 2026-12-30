//! Smart checks: common mistakes spotted before they cause trouble, each with a one-click fix.
use crate::config::{Config, Server};
use crate::engine::{same_folder, ApiWait, Live, State};
use crate::launch;
use crate::process;
use std::collections::{BTreeMap, HashSet};
use std::path::Path;
use std::time::Instant;

const LOW_DISK: u64 = 20 * 1024 * 1024 * 1024;
/// An overdue timed backup is taken once the server has run 15 minutes, so by now it has been.
const FIRST_BACKUP_BY: std::time::Duration = std::time::Duration::from_secs(30 * 60);
/// What the game's server needs from the Visual C++ runtime.
const RUNTIME_FILES: [&str; 3] = ["vcruntime140.dll", "vcruntime140_1.dll", "msvcp140.dll"];
pub const RUNTIME_LINK: &str = "https://aka.ms/vs/17/release/vc_redist.x64.exe";
pub(crate) const NOTICE_PREFIX: &str = "check:";

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Level {
    Problem,
    Advice,
}

#[derive(Clone, PartialEq, Debug)]
pub enum Fix {
    SetupSteamCmd,
    Install(String),
    NewPassword(String),
    NewPorts(String),
    Update(String),
    Restart(String),
    /// Every running server waiting for a restart, once there is more than one.
    RestartNeeded(Vec<String>),
    GetRuntime,
    /// Starts servers that are stopped.
    Start(Vec<String>),
    /// Updates servers whose automatic update is waiting. An update asked for by hand never waits.
    UpdateAnyway(Vec<String>),
    /// The rest are places to open. The window showing the check opens them itself, so they need no
    /// permission and are never sent to a host. No run opens the newest log.
    OpenLog(String, Option<RunLog>),
    OpenBackups(String),
    OpenBackupOptions(String),
    OpenRemoteCopies,
    OpenMods(String),
    /// The changes that wait for a server's next start.
    OpenWaiting(String),
    OpenAlerts(String),
}

/// Said before a server is updated ahead of its plugins.
pub(crate) const PLUGINS_MAY_NOT_LOAD: &str = "Plugins may not load until ArkAPI supports this build.";
/// The answer to a host's caller asking for a fix that only a window can carry out.
pub(crate) const OPENS_A_PAGE: &str = "This opens a page in the desktop app.";

/// Which run's log to open: when the run began and was seen to end, in milliseconds since 1970, and the name of
/// the file it wrote without `.log`, empty when that isn't known. A later start archives the file under a new name.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct RunLog {
    pub from: i64,
    pub to: i64,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub file: String,
}

impl RunLog {
    /// The newest log of the server that writes `path`, whichever run it is from.
    pub(crate) fn newest(path: &std::path::Path) -> Self {
        Self {
            from: 0,
            to: i64::MAX,
            file: path.file_stem().unwrap_or_default().to_string_lossy().into_owned(),
        }
    }
}

fn world_shrank_text(name: &str, shrank: &crate::backup::Shrank) -> String {
    let was = process::format_bytes(shrank.was);
    match shrank.now {
        0 => format!("{name}'s world of {was} was gone when it started"),
        now => format!("{name}'s world shrank from {was} to {}", process::format_bytes(now)),
    }
}

/// What an owner reads before the new world is kept, in this app and on a connected PC.
pub(crate) fn keep_world_question(name: &str, shrank: &crate::backup::Shrank) -> [String; 2] {
    [
        format!(
            "{}. Keep the new world only if you started it over.",
            world_shrank_text(name, shrank)
        ),
        format!(
            "This uses the normal backup limits again, so later backups can push out those made before {}. If the world was lost, restore one of them instead.",
            shrank.since.format("%a %d %b %H:%M")
        ),
    ]
}

/// The quiet second choice beside a check's button.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Later {
    /// Puts the row away until the same thing happens again.
    Dismiss,
    LeaveStopped,
    /// The smaller world is the right one, so the normal backup limits work again.
    KeepWorld,
    /// Turns the check off in App settings, so it never comes back by itself.
    StopShowing,
}

impl Later {
    pub(crate) fn label(self) -> &'static str {
        match self {
            Later::Dismiss => "Dismiss",
            Later::LeaveStopped => "Leave it stopped",
            Later::KeepWorld => "Keep the new world",
            Later::StopShowing => "Don't show again",
        }
    }
}

/// Lasting causes, the most serious first, by the first part of the check's id: what the web page's card says and
/// the check's quiet link. Their texts hold times and sizes, so other words for one that lasts are no news.
const CAUSES: [(&str, Option<&str>, Option<Later>); 13] = [
    ("crashed", Some("Crashed"), Some(Later::Dismiss)),
    ("crash-loop", Some("Crashed"), None),
    ("start-failed", Some("Didn't start"), Some(Later::Dismiss)),
    ("waiting-conflict", Some("Didn't start"), None),
    ("interrupted", Some("Restart interrupted"), Some(Later::LeaveStopped)),
    ("wrong-map", Some("Wrong map"), Some(Later::Dismiss)),
    ("world-shrank", Some("World shrank"), Some(Later::KeepWorld)),
    ("line-stopped", Some("Update failed"), Some(Later::Dismiss)),
    ("update-failed", Some("Update failed"), None),
    ("api-wait", Some("Update waits for ArkAPI"), None),
    ("backup-space", Some("Backups stopped"), None),
    ("remote-copies", None, None),
    (ALERT_LINKS, None, Some(Later::StopShowing)),
];

fn kind(id: &str) -> &str {
    id.split(':').next().unwrap_or_default()
}

fn cause(id: &str) -> Option<usize> {
    CAUSES.iter().position(|(cause, ..)| *cause == kind(id))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Permission {
    Operate,
    Configure,
    ConfigureCredentials,
    Host,
}

impl Fix {
    pub fn label(&self) -> &'static str {
        match self {
            Fix::SetupSteamCmd => "Set up now",
            Fix::Install(_) => "Install",
            Fix::NewPassword(_) => "Create one",
            Fix::NewPorts(_) => "Fix ports",
            Fix::Update(_) => "Update",
            Fix::Restart(_) => "Restart",
            Fix::RestartNeeded(_) => "Restart these",
            Fix::GetRuntime => "Download",
            Fix::Start(servers) if servers.len() > 1 => "Start them",
            Fix::Start(_) => "Start",
            Fix::UpdateAnyway(_) => "Update anyway",
            Fix::OpenLog(..) => "Open log",
            Fix::OpenBackups(_) => "Open backups",
            Fix::OpenBackupOptions(_) => "Backup options",
            Fix::OpenRemoteCopies => "Remote copies",
            Fix::OpenMods(_) => "Open mods",
            Fix::OpenWaiting(_) => "See waiting changes",
            Fix::OpenAlerts(_) => "Open alerts",
        }
    }

    /// The servers of a fix that can name several.
    pub(crate) fn group(&self) -> &[String] {
        match self {
            Self::RestartNeeded(endpoints) | Self::Start(endpoints) | Self::UpdateAnyway(endpoints) => endpoints,
            _ => &[],
        }
    }

    /// An update asked for by hand never waits, so for one server it is the ordinary one.
    pub(crate) fn plain(self) -> Self {
        match self {
            Self::UpdateAnyway(mut endpoints) if endpoints.len() == 1 => Self::Update(endpoints.remove(0)),
            fix => fix,
        }
    }

    /// Whether this only opens a page of the window that shows it.
    pub(crate) fn opens(&self) -> bool {
        matches!(
            self,
            Self::OpenLog(..)
                | Self::OpenBackups(_)
                | Self::OpenBackupOptions(_)
                | Self::OpenRemoteCopies
                | Self::OpenMods(_)
                | Self::OpenWaiting(_)
                | Self::OpenAlerts(_)
        )
    }

    pub(crate) fn permission(&self) -> Option<Permission> {
        match self {
            // The plan's host set covers SteamCMD; the legacy tools never installed ("Install it in the app first").
            Self::SetupSteamCmd | Self::Install(_) => Some(Permission::Host),
            Self::NewPassword(_) => Some(Permission::ConfigureCredentials),
            Self::NewPorts(_) => Some(Permission::Configure),
            Self::Update(_) | Self::Restart(_) | Self::RestartNeeded(_) | Self::Start(_) | Self::UpdateAnyway(_) => {
                Some(Permission::Operate)
            }
            Self::GetRuntime
            | Self::OpenLog(..)
            | Self::OpenBackups(_)
            | Self::OpenBackupOptions(_)
            | Self::OpenRemoteCopies
            | Self::OpenMods(_)
            | Self::OpenWaiting(_)
            | Self::OpenAlerts(_) => None,
        }
    }

    pub(crate) fn endpoint(&self) -> Option<&str> {
        match self {
            Self::Install(endpoint)
            | Self::NewPassword(endpoint)
            | Self::NewPorts(endpoint)
            | Self::Update(endpoint)
            | Self::Restart(endpoint)
            | Self::OpenLog(endpoint, _)
            | Self::OpenBackups(endpoint)
            | Self::OpenBackupOptions(endpoint)
            | Self::OpenMods(endpoint)
            | Self::OpenWaiting(endpoint)
            | Self::OpenAlerts(endpoint) => Some(endpoint),
            Self::Start(endpoints) | Self::UpdateAnyway(endpoints) => match endpoints.as_slice() {
                [endpoint] => Some(endpoint),
                _ => None,
            },
            _ => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Issue {
    pub id: String,
    pub level: Level,
    pub text: String,
    pub fix: Option<Fix>,
    /// Positions in the configuration snapshot used to run the checks. Empty for app-wide issues.
    pub servers: Vec<usize>,
    /// Other servers the issue is about, in the same snapshot, so a tool that may not see one never hears of it.
    pub peers: Vec<usize>,
}

impl Issue {
    pub(crate) fn later_label(&self) -> Option<&'static str> {
        self.later().map(|later| match later {
            Later::LeaveStopped if self.servers.len() > 1 => "Leave them stopped",
            _ => later.label(),
        })
    }

    pub(crate) fn later(&self) -> Option<Later> {
        // It stands for a failed safety backup, which lasts.
        if kind(&self.id) == "line-stopped" && matches!(self.fix, Some(Fix::OpenBackupOptions(_))) {
            return None;
        }
        cause(&self.id).and_then(|at| CAUSES[at].2)
    }

    /// The servers whose kept reason for being down this tells of.
    pub(crate) fn down_servers(&self) -> Vec<String> {
        match (kind(&self.id), &self.fix) {
            ("crashed" | "start-failed" | "line-stopped", Some(Fix::OpenLog(endpoint, _) | Fix::OpenBackups(endpoint))) => {
                vec![endpoint.clone()]
            }
            ("interrupted", Some(Fix::Start(endpoints))) => endpoints.clone(),
            _ => Vec::new(),
        }
    }

    /// The web card's words for it, and its place among the causes, the most serious first.
    pub(crate) fn phrase(&self) -> Option<(usize, &'static str)> {
        cause(&self.id).and_then(|at| CAUSES[at].1.map(|phrase| (at, phrase)))
    }

    /// Whether other words for the same check are news, as they are for one that quotes a setting.
    pub(crate) fn reworded_is_news(&self) -> bool {
        cause(&self.id).is_none()
    }
}

fn problem(id: impl Into<String>, text: String, fix: Option<Fix>) -> Issue {
    Issue {
        id: id.into(),
        level: Level::Problem,
        text,
        fix,
        servers: Vec::new(),
        peers: Vec::new(),
    }
}

fn advice(id: impl Into<String>, text: String, fix: Option<Fix>) -> Issue {
    Issue {
        id: id.into(),
        level: Level::Advice,
        text,
        fix,
        servers: Vec::new(),
        peers: Vec::new(),
    }
}

fn id_part(value: &str) -> String {
    value.replace('%', "%25").replace(':', "%3A")
}

fn add_endpoints<'a>(id: &mut String, servers: impl Iterator<Item = &'a Server>) {
    let mut endpoints: Vec<_> = servers.map(|server| server.endpoint.as_str()).collect();
    endpoints.sort_unstable();
    for endpoint in endpoints {
        id.push(':');
        id.push_str(&id_part(endpoint));
    }
}

/// Ports one server uses as (is TCP, port), as its launch line sets them: its game port (UDP), its
/// console port (TCP) and its data port (UDP) if it has one. An ASA server binds only its own game
/// port, not the one above it. The console port counts even while it's off, so it can be switched on.
pub(crate) fn ports(s: &Server) -> Vec<(bool, u16)> {
    effective_ports(&launch::effective(s))
}

/// As `ports`, from what a launch line gives the game.
pub(crate) fn effective_ports(launched: &launch::Effective) -> Vec<(bool, u16)> {
    [(false, launched.port), (true, launched.rcon_port)]
        .into_iter()
        .chain(launched.udp_port.map(|p| (false, p)))
        .collect()
}

/// True when two bind addresses overlap, so the same port and protocol on both would collide. A blank
/// address is every address (`launch::effective` turns 0.0.0.0 into blank), so it overlaps each one.
pub(crate) fn same_address(a: &str, b: &str) -> bool {
    a.is_empty() || b.is_empty() || a.eq_ignore_ascii_case(b)
}

/// This app's own TCP listeners on this PC, which a server's console port (TCP too) must keep off.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Page {
    /// Always open while the app runs, on 127.0.0.1 (`web::serve_local`).
    LiveSettings,
    /// Open while switched on with a password it can run with, on 127.0.0.1, or on every address when other devices may connect.
    Web,
}

impl Page {
    pub(crate) const ALL: [Page; 2] = [Page::LiveSettings, Page::Web];

    pub(crate) fn name(self) -> &'static str {
        match self {
            Page::LiveSettings => "live settings page",
            Page::Web => "web page",
        }
    }

    /// The port and the address it listens on, a blank address being every address.
    pub(crate) fn listens(self, config: &Config) -> (u16, &'static str) {
        match self {
            Page::LiveSettings => (config.dynamic_port, "127.0.0.1"),
            Page::Web => (config.web_port, if config.web_lan { "" } else { "127.0.0.1" }),
        }
    }

    fn open(self, config: &Config) -> bool {
        self == Page::LiveSettings || crate::web::remote_open(config)
    }
}

/// True when a console on `launched`'s address and console port would take connections meant for a
/// listener on `port` at `address`. Windows lets the two bind side by side when one is on a single
/// address, and the more particular one then gets the connections, so both ways round are a clash.
fn console_overlaps(launched: &launch::Effective, port: u16, address: &str) -> bool {
    launched.rcon_port == port && same_address(&launched.multihome, address)
}

/// Which of this app's open pages a server's console would land on, if any. The app reaches a console
/// with no address of its own on 127.0.0.1 (`Effective::rcon_host`), where both pages can listen, so
/// it would talk to its own page instead. A console that's off binds nothing.
pub(crate) fn app_listener(config: &Config, launched: &launch::Effective) -> Option<Page> {
    if !launched.rcon_enabled {
        return None;
    }
    Page::ALL.into_iter().filter(|page| page.open(config)).find(|page| {
        let (port, address) = page.listens(config);
        console_overlaps(launched, port, address)
    })
}

/// The first server whose console would land on `page`, even with that console or the page off now,
/// as either can be switched on. For pointing it out while the page's port is being chosen.
pub(crate) fn console_on_page(config: &Config, page: Page) -> Option<&Server> {
    let (port, address) = page.listens(config);
    let text = port.to_string();
    // Only a server whose profile or launch options name the port can have it, so the others' launch
    // lines aren't built on every frame the page is drawn.
    let named = |s: &&Server| s.rcon_port == port || s.extra_args.contains(&text);
    config
        .servers
        .iter()
        .filter(named)
        .find(|s| console_overlaps(&launch::effective(s), port, address))
}

/// Launch options that change where a server binds. ?RCONPort= is one of the GameUserSettings.ini
/// options the game also takes on the command line (ark.wiki.gg, Server configuration), as this app
/// already relies on for ?RCONEnabled=. The ports also come as flags, as `launch::effective_line` reads them.
const BIND_OPTIONS: [&str; 8] = [
    "?Port",
    "?RCONPort",
    "?RCONEnabled",
    "-port",
    "-RCONPort",
    "-RCONEnabled",
    "-MultiHome",
    "-UDPSocketPort",
];

/// The options from `BIND_OPTIONS` a server's custom launch options set, as (option, value), in order.
fn bind_options(s: &Server) -> Vec<(&'static str, String)> {
    // The launch line keeps map options chained in one piece, such as ?MaxPlayers=10?RCONPort=28000,
    // so each ? starts an option of its own. A flag can hold a ? in its value and stays whole.
    let pieces = launch::custom_args(&s.extra_args).into_iter().flat_map(|arg| {
        if arg.starts_with('?') {
            arg.split('?')
                .filter(|part| !part.is_empty())
                .map(|part| format!("?{part}"))
                .collect()
        } else {
            vec![arg]
        }
    });
    let mut found: Vec<_> = pieces
        .filter_map(|arg| {
            let (key, value) = arg.split_once('=').unwrap_or((&arg, ""));
            let option = BIND_OPTIONS.into_iter().find(|option| option.eq_ignore_ascii_case(key))?;
            Some((option, value.trim_matches('"').trim().to_string()))
        })
        .collect();
    // `launch::arguments` places all map options before the flags, regardless of their
    // interleaving in the text box. Within each group the last valid assignment wins.
    found.sort_by_key(|(name, _)| name.starts_with('-'));
    found
}

/// The address a server really binds (blank for every address) and its ports as (is TCP, port), as its
/// launch line sets them: a custom option from `BIND_OPTIONS` replaces the profile's value, the last
/// one winning, as in `launch::arguments`. The game port and the data port are UDP; only the console is
/// TCP, and only while it is switched on.
pub(crate) fn binds(s: &Server) -> (String, Vec<(bool, u16)>) {
    effective_binds(&launch::effective(s))
}

pub(crate) fn effective_binds(launched: &launch::Effective) -> (String, Vec<(bool, u16)>) {
    let udp = std::iter::once(launched.port).chain(launched.udp_port).map(|p| (false, p));
    let tcp = launched.rcon_enabled.then_some((true, launched.rcon_port));
    (launched.multihome.clone(), udp.chain(tcp).collect())
}

/// True when both servers would bind the same port with the same protocol on the same address.
/// Servers set to different addresses can use the same ports; a blank address means every address.
#[cfg(test)]
pub fn clash(a: &Server, b: &Server) -> bool {
    clash_binds(&launch::effective(a), &launch::effective(b))
}

pub(crate) fn clash_binds(a: &launch::Effective, b: &launch::Effective) -> bool {
    let ((ip_a, mine), (ip_b, theirs)) = (effective_binds(a), effective_binds(b));
    if !same_address(&ip_a, &ip_b) {
        return false;
    }
    mine.iter().any(|e| theirs.contains(e))
}

/// True when a running server would behave differently after a restart.
pub fn needs_restart(server: &Server, live: &Live) -> bool {
    needs_restart_since(server, live.state, &live.applied_line, live.applied_ini)
}

fn needs_restart_since(server: &Server, state: State, line: &str, ini: [Option<std::time::SystemTime>; 2]) -> bool {
    state == State::Running
        && !line.is_empty()
        && (!server.pending_ini.is_empty()
            || !server.pending_files.is_empty()
            || launch::arguments(server) != line
            || launch::ini_stamps(server) != ini)
}

/// Live data needed by checks that can read the disk after the engine locks are released.
pub(crate) struct CheckLive {
    state: State,
    active_binds: Option<launch::Effective>,
    applied_line: String,
    applied_ini: [Option<std::time::SystemTime>; 2],
    newest_backup: Option<Option<chrono::DateTime<chrono::Local>>>,
    uptime: Option<std::time::Duration>,
    update_available: bool,
    down: Option<crate::engine::DownRun>,
    keeps_crashing: Option<u64>,
    world_damaged: bool,
    /// The map it runs, the one it was launched with and which run it is, when they are surely not the same.
    wrong_map: Option<(String, String, u64)>,
    /// When the safety backup before an update failed, and why. Until a backup works.
    backup_failed: Option<(chrono::DateTime<chrono::Local>, String)>,
    /// When the Hub tries the update again by itself, unless that time has come.
    update_retry: Option<chrono::DateTime<chrono::Local>>,
    line_stopped: Option<(chrono::DateTime<chrono::Local>, usize)>,
    api_wait: Option<ApiWait>,
    /// It stays off the new version, as the first installation of Update all didn't come up on it.
    held: bool,
    observed: Instant,
    waiting_conflict: Option<&'static str>,
    shrank: Option<crate::backup::Shrank>,
    no_room: Option<crate::backup::NoRoom>,
}

impl CheckLive {
    pub(crate) fn new(live: &Live, observed: Instant) -> Self {
        let mut snapshot = Self::snapshot(live, observed);
        if live.state == State::Running && live.newest_backup.is_some() {
            snapshot.uptime = live.process.as_ref().and_then(process::Process::age).or(snapshot.uptime);
        }
        snapshot
    }

    pub(crate) fn snapshot(live: &Live, observed: Instant) -> Self {
        let uptime = if live.state == State::Running && live.newest_backup.is_some() {
            live.started.map(|at| observed.saturating_duration_since(at))
        } else {
            None
        };
        let backup_failed = live
            .update_backup_failed
            .clone()
            .filter(|(at, _)| live.update_failed && live.newest_backup.flatten().is_none_or(|newest| newest <= *at));
        // Stopped by a failed backup, it goes with that.
        let line_stopped = live
            .line_stopped
            .filter(|_| live.update_backup_failed.is_none() || backup_failed.is_some());
        Self {
            state: live.state,
            active_binds: live.active_binds().cloned(),
            applied_line: live.applied_line.clone(),
            applied_ini: live.applied_ini,
            newest_backup: live.newest_backup,
            uptime,
            update_available: live.update_available,
            down: live.down,
            keeps_crashing: live.keeps_crashing(),
            world_damaged: live.world_damaged,
            wrong_map: live
                .wrong_map
                .as_ref()
                .filter(|(_, sure)| *sure && matches!(live.state, State::Running | State::Stopping))
                .and_then(|(map, _)| Some((map.clone(), launch::file_options(&live.applied_line)?.0, live.run_event()))),
            backup_failed,
            update_retry: live.next_update_check.and_then(|at| wall_clock(at, observed)),
            line_stopped,
            api_wait: live.api_wait.clone(),
            held: live.first_wait.as_ref().is_some_and(|wait| observed < wait.until),
            observed,
            waiting_conflict: live.waiting_conflict,
            // Down to the last from before it, there is nothing left to decide about the rest.
            shrank: live.shrank.clone().filter(|shrank| !shrank.trimmed),
            no_room: live.no_room.clone(),
        }
    }
}

/// The time of day a moment still to come falls on.
fn wall_clock(at: Instant, observed: Instant) -> Option<chrono::DateTime<chrono::Local>> {
    let left = at.checked_duration_since(observed).filter(|left| !left.is_zero())?;
    Some(chrono::Local::now() + chrono::Duration::from_std(left).ok()?)
}

/// A server whose safety backup failed before an update, and Update all when it stopped there or at one that didn't
/// come up on the new version.
fn update_stops(s: &Server, live: &CheckLive, out: &mut Vec<Issue>) {
    let name = &s.name;
    let backups = || Some(Fix::OpenBackupOptions(s.endpoint.clone()));
    let left = || {
        let now = if matches!(live.state, State::Starting | State::Running) {
            "It runs the old version"
        } else {
            "It is still on the old version"
        };
        let again = match live.update_retry {
            _ if !s.auto_update => String::new(),
            Some(at) => format!(", and the Hub tries again after {}", at.format("%H:%M")),
            None => ", and the Hub tries again soon".to_string(),
        };
        format!("{now}{again}.")
    };
    if let Some((at, others)) = live.line_stopped.filter(|(_, others)| *others > 0) {
        let others = match others {
            1 => "1 other server wasn't touched".to_string(),
            n => format!("{n} other servers weren't touched"),
        };
        // It takes the place of the server's own row, so a failed backup's reason and next try are here too.
        let (text, fix) = if let Some((_, reason)) = &live.backup_failed {
            let text = format!(
                "Update all stopped because {name}'s safety backup failed. {reason} {others}. {}",
                left()
            );
            (text, backups())
        } else {
            let (damaged, open) = if live.world_damaged {
                (crate::supervise::WORLD_DAMAGED, Fix::OpenBackups(s.endpoint.clone()))
            } else {
                ("", Fix::OpenLog(s.endpoint.clone(), None))
            };
            (
                format!("Update all stopped because {name} didn't come up on the new version.{damaged} {others}."),
                Some(open),
            )
        };
        out.push(problem(format!("line-stopped:{}", at.timestamp()), text, fix));
    }
    if let Some((at, reason)) = &live.backup_failed {
        out.push(problem(
            format!("update-failed:{}", at.timestamp()),
            format!("{name} wasn't updated because its safety backup failed. {reason} {}", left()),
            backups(),
        ));
    }
}

/// One row for the servers whose automatic update to one build waits for ArkAPI.
fn api_waits(config: &Config, facts: &[CheckLive], out: &mut Vec<Issue>) {
    let mut waits: BTreeMap<(&str, bool), Vec<usize>> = BTreeMap::new();
    for (index, (server, live)) in config.servers.iter().zip(facts).enumerate() {
        let Some(wait) = live.api_wait.as_ref().filter(|wait| wait.holds(server, live.observed)) else {
            continue;
        };
        if server.installed() && server.auto_update && live.update_available {
            let build = wait.build.as_deref().unwrap_or_default();
            waits.entry((build, wait.until.is_none())).or_default().push(index);
        }
    }
    for ((build, missing), mut servers) in waits {
        servers.sort_by_key(|&index| &config.servers[index].endpoint);
        let (waiting, they) = match servers.as_slice() {
            [index] => (format!("{}'s update is waiting", config.servers[*index].name), "it updates"),
            all => (format!("{} servers' updates are waiting", all.len()), "they update"),
        };
        let text = if missing {
            format!("{waiting}. ArkAPI doesn't support the new game build yet. Players on the new version can't join until {they}.")
        } else {
            let until = servers.iter().filter_map(|&index| {
                let live = &facts[index];
                wall_clock(live.api_wait.as_ref()?.until?, live.observed)
            });
            let after = until.max().map_or(String::new(), |at| {
                let today = at.date_naive() == chrono::Local::now().date_naive();
                format!(" after {}", at.format(if today { "%H:%M" } else { "%b %d at %H:%M" }))
            });
            let they = if servers.len() == 1 { "It updates" } else { "They update" };
            format!("{waiting}. The Hub can't check whether ArkAPI supports the new game build. {they} anyway{after}.")
        };
        let mut id = format!("api-wait:{}", id_part(build));
        add_endpoints(&mut id, servers.iter().map(|&index| &config.servers[index]));
        let endpoints = servers.iter().map(|&index| config.servers[index].endpoint.clone()).collect();
        out.push(Issue {
            servers,
            ..advice(id, text, Some(Fix::UpdateAnyway(endpoints)))
        });
    }
}

/// A running server whose newest whole backup is over two intervals old. One just started gets the time
/// its first backup waits, and one with none at all two intervals of running.
fn backups_behind(s: &Server, live: &CheckLive, now: chrono::DateTime<chrono::Local>) -> Option<String> {
    let newest = live.newest_backup.filter(|_| live.state == State::Running)?;
    let up = live.uptime?;
    let limit = std::time::Duration::from_secs(u64::from(s.backup_period()) * 2 * 60);
    let behind = match newest {
        Some(at) => up >= FIRST_BACKUP_BY && (now - at).to_std().is_ok_and(|age| age > limit),
        None => up > limit,
    };
    behind.then(|| match newest {
        Some(at) => format!(
            "{} was last backed up on {}, over two backup intervals ago. Its console says why",
            s.name,
            at.format("%b %d at %H:%M")
        ),
        None => format!("{} has run for two backup intervals with no backup. Its console says why", s.name),
    })
}

/// "at 14:02", with the day when it isn't today.
fn at_time(ms: i64, now: chrono::DateTime<chrono::Local>) -> String {
    let at = chrono::DateTime::from_timestamp_millis(ms).map_or(now, |at| at.with_timezone(&chrono::Local));
    let day = if at.date_naive() == now.date_naive() { "at" } else { "on %b %d at" };
    at.format(&format!("{day} %H:%M")).to_string()
}

/// The key of the notice for the wrong map of the run `event`.
pub(crate) fn wrong_map_notice(event: u64, s: &Server) -> String {
    let mut key = format!("{NOTICE_PREFIX}wrong-map:{event}");
    add_endpoints(&mut key, std::iter::once(s));
    key
}

/// The second button of a row: beside the backups of a damaged world the log of that run, and beside the log of a
/// server that is down its start.
pub(crate) fn also(config: &Config, issue: &Issue) -> Option<Fix> {
    match (kind(&issue.id), &issue.fix) {
        ("crashed" | "start-failed" | "crash-loop" | "line-stopped", Some(Fix::OpenBackups(endpoint))) => {
            let log = config.down_marks.get(endpoint).and_then(|mark| mark.log.clone());
            Some(Fix::OpenLog(endpoint.clone(), log))
        }
        ("crashed" | "start-failed", Some(Fix::OpenLog(endpoint, _))) => Some(Fix::Start(vec![endpoint.clone()])),
        _ => None,
    }
}

/// Why the server at `index` is down and stays down, or shouldn't stay up. One that Keep running starts again has no row, unless it keeps crashing.
fn down_issue(config: &Config, index: usize, live: &CheckLive, now: chrono::DateTime<chrono::Local>) -> Option<Issue> {
    let s = config.servers.get(index)?;
    let name = &s.name;
    if let Some((map, launched, event)) = &live.wrong_map {
        let names = [map, launched].map(|map| crate::import::shown_map(map));
        let text = format!(
            "{name} loaded {} instead of {}. A mod can cause this. Stop the server before players build on the wrong map.",
            names[0], names[1]
        );
        return Some(problem(format!("wrong-map:{event}"), text, Some(Fix::OpenMods(s.endpoint.clone()))));
    }
    if s.auto_start {
        let minutes = live.keeps_crashing?;
        let damaged = if live.world_damaged { crate::supervise::WORLD_DAMAGED } else { "" };
        let text = format!("{name} keeps crashing soon after it starts. The Hub tries again every {minutes} minutes.{damaged}");
        let open = if live.world_damaged {
            Fix::OpenBackups(s.endpoint.clone())
        } else {
            Fix::OpenLog(s.endpoint.clone(), None)
        };
        return Some(problem("crash-loop", text, Some(open)));
    }
    let mark = config.down_marks.get(&s.endpoint)?;
    if matches!(live.state, State::Starting | State::Running | State::Stopping) || !live.down?.tells(mark) {
        return None;
    }
    if mark.planned {
        return interrupted(config, &[index], now);
    }
    let (id, mut text) = if mark.early {
        let cause = if mark.no_api_build && !mark.world_damaged {
            crate::supervise::NO_API_BUILD
        } else {
            ""
        };
        let closed = crate::supervise::closed_early(mark.ran);
        ("start-failed", format!("{name} didn't start. {closed}{cause}"))
    } else {
        ("crashed", format!("{name} crashed {} and is stopped.", at_time(mark.at, now)))
    };
    let open = if mark.world_damaged {
        text.push_str(crate::supervise::WORLD_DAMAGED);
        Fix::OpenBackups(s.endpoint.clone())
    } else {
        Fix::OpenLog(s.endpoint.clone(), mark.log.clone())
    };
    Some(problem(format!("{id}:{}", mark.at), text, Some(open)))
}

/// The row for restarts of `servers` cut short by this app closing. Its id and `servers` are still to be completed.
fn interrupted(config: &Config, servers: &[usize], now: chrono::DateTime<chrono::Local>) -> Option<Issue> {
    let cut: Vec<_> = servers
        .iter()
        .filter_map(|&index| config.servers.get(index))
        .filter_map(|server| Some((server, config.down_marks.get(&server.endpoint)?)))
        .collect();
    let latest = cut.iter().map(|(_, mark)| mark.at).max()?;
    let work = if cut.iter().all(|(_, mark)| mark.update) {
        "update"
    } else {
        "restart"
    };
    let at = at_time(latest, now);
    let text = match cut.as_slice() {
        [(server, _)] => format!("{} is stopped. Ark Server Hub closed during its {work} {at}.", server.name),
        _ => format!(
            "{} servers are stopped. Ark Server Hub closed during their {work}s {at}.",
            cut.len()
        ),
    };
    let start = Fix::Start(cut.iter().map(|(server, _)| server.endpoint.clone()).collect());
    Some(problem(format!("interrupted:{latest}"), text, Some(start)))
}

/// The checks a caller may hear of: a tool none about a server set to Hidden.
pub(crate) fn heard_by(config: &Config, issues: &[Issue], tool: bool) -> Vec<Issue> {
    if tool {
        issues.iter().filter_map(|issue| seen_by_tools(config, issue)).collect()
    } else {
        issues.to_vec()
    }
}

/// `issue` as a tool may hear of it. One naming a server set to Hidden is left out, but a row for several cut-short
/// restarts goes on for those it may see.
fn seen_by_tools(config: &Config, issue: &Issue) -> Option<Issue> {
    let sees = |index: &usize| config.servers.get(*index).is_some_and(crate::ipc::visible);
    if issue.servers.iter().chain(&issue.peers).all(sees) {
        return Some(issue.clone());
    }
    let servers: Vec<usize> = issue.servers.iter().copied().filter(|index| sees(index)).collect();
    let mut seen = match kind(&issue.id) {
        "interrupted" => interrupted(config, &servers, chrono::Local::now())?,
        "api-wait" => updates_waiting(config, issue, &servers)?,
        "backup-space" => backups_stopped(config, issue, &servers)?,
        ALERT_LINKS => alert_links(config, &servers)?,
        _ => return None,
    };
    if !issue.id.starts_with(BACKUP_SPACE) {
        add_endpoints(&mut seen.id, servers.iter().map(|&index| &config.servers[index]));
    }
    seen.servers = servers;
    Some(seen)
}

/// The row `issue` for several updates that wait for ArkAPI, for only `servers` of them.
fn updates_waiting(config: &Config, issue: &Issue, servers: &[usize]) -> Option<Issue> {
    let (_, rest) = issue.text.split_once(" updates are waiting")?;
    let text = match servers {
        [] => return None,
        [index] => {
            let rest = rest.replace("they update", "it updates").replace("They update", "It updates");
            format!("{}'s update is waiting{rest}", config.servers[*index].name)
        }
        all => format!("{} servers' updates are waiting{rest}", all.len()),
    };
    let build = issue.id.split(':').nth(1)?;
    let endpoints = servers.iter().map(|&index| config.servers[index].endpoint.clone()).collect();
    Some(advice(format!("api-wait:{build}"), text, Some(Fix::UpdateAnyway(endpoints))))
}

/// The row `issue` for several servers whose backups don't fit on one drive, for only `servers` of them.
fn backups_stopped(config: &Config, issue: &Issue, servers: &[usize]) -> Option<Issue> {
    let first = &config.servers[*servers.first()?];
    let whose = match servers {
        [_] => first.name.clone(),
        all => format!("{} servers", all.len()),
    };
    let all = format!("for {} servers.", issue.servers.len());
    let text = issue.text.replacen(&all, &format!("for {whose}."), 1);
    let fix = Fix::OpenBackupOptions(first.endpoint.clone());
    Some(problem(issue.id.clone(), text, Some(fix)))
}

/// One row for restarts cut short on more than three servers, which one closing of this app causes.
fn group_interrupted(config: &Config, issues: &mut Vec<Issue>, now: chrono::DateTime<chrono::Local>) {
    let mut cut: Vec<usize> = issues
        .iter()
        .filter(|issue| kind(&issue.id) == "interrupted")
        .map(|issue| issue.servers[0])
        .collect();
    if cut.len() <= 3 {
        return;
    }
    cut.sort_by_key(|&index| &config.servers[index].endpoint);
    let Some(mut group) = interrupted(config, &cut, now) else { return };
    add_endpoints(&mut group.id, cut.iter().map(|&index| &config.servers[index]));
    group.servers = cut;
    issues.retain(|issue| kind(&issue.id) != "interrupted");
    issues.push(group);
}

pub(crate) fn server_issues(config: &Config, index: usize, s: &Server, all_live: &[CheckLive], out: &mut Vec<Issue>) {
    let start = out.len();
    server_findings(config, index, s, all_live, out);
    for issue in &mut out[start..] {
        issue.servers.push(index);
        add_endpoints(&mut issue.id, std::iter::once(s));
        add_endpoints(&mut issue.id, issue.peers.iter().map(|&peer| &config.servers[peer]));
    }
}

fn server_findings(config: &Config, index: usize, s: &Server, all_live: &[CheckLive], out: &mut Vec<Issue>) {
    let live = all_live.get(index);
    let name = &s.name;
    let endpoint = || s.endpoint.clone();
    out.extend(live.and_then(|live| down_issue(config, index, live, chrono::Local::now())));
    if !s.installed() {
        if live.is_none_or(|l| !l.state.is_steam_job()) {
            out.push(problem(
                "install",
                format!("{name} isn't installed yet"),
                Some(Fix::Install(endpoint())),
            ));
        }
        return;
    }
    if let Some(hold) = s.start_hold() {
        out.push(problem("start-hold", hold, None));
    }
    // Gone once the edit is, as nothing stands in the way of the next start then.
    let conflict = live
        .filter(|live| live.state == State::Stopped)
        .and_then(|live| live.waiting_conflict);
    if let Some(file) = conflict.filter(|file| s.ini_guards.contains_key(*file)) {
        let text = format!(
            "{name} didn't start. {file} changed after you edited it, so the edit that waits for the next start can't be added to it. Remove that edit, then start the server."
        );
        out.push(problem("waiting-conflict", text, Some(Fix::OpenWaiting(endpoint()))));
    }
    if let Some(shrank) = live.and_then(|live| live.shrank.as_ref()) {
        // The old size stays the same however the app came to know of it. The time of the first smaller backup may not.
        let id = format!("world-shrank:{}", shrank.was);
        let what = world_shrank_text(name, shrank);
        let since = shrank.since.format("%a %d %b %H:%M");
        // There is no window here to answer in.
        let ends = if cfg!(feature = "desktop") {
            ""
        } else {
            " If you did, choose Keep the new world on a connected PC, or they go after 30 days."
        };
        out.push(problem(
            id,
            format!("{what}, so its older backups are being kept. If you didn't start it over, restore one made before {since}.{ends}"),
            Some(Fix::OpenBackups(endpoint())),
        ));
    }
    if let Some(no_room) = live.and_then(|live| live.no_room.as_ref()) {
        out.push(problem(
            format!("{BACKUP_SPACE}{}", id_part(&no_room.drive)),
            backup_space_text(name, &no_room.drive, no_room.free, no_room.need),
            Some(Fix::OpenBackupOptions(endpoint())),
        ));
    }
    let proposed = launch::effective(s);
    // The console as the launch line has it, which the launch options can switch on or off.
    if s.rcon_password.is_empty() && proposed.rcon_enabled {
        let text = format!("{name} has no admin password, so the console and safe shutdowns won't work");
        out.push(problem("admin-password", text, Some(Fix::NewPassword(endpoint()))));
    }
    // New profile ports wouldn't help where the launch options set the port.
    let port_problem = |id, text: String, names: &[&str]| {
        let mut set: Vec<&str> = bind_options(s)
            .into_iter()
            .map(|(option, _)| option)
            .filter(|option| names.contains(option))
            .collect();
        set.dedup();
        if set.is_empty() {
            problem(id, text, Some(Fix::NewPorts(endpoint())))
        } else {
            problem(
                id,
                format!("{text}. Its launch options set {}, so change the port there", set.join(", ")),
                None,
            )
        }
    };
    let peers = |clash: &dyn Fn(usize, &Server) -> bool| -> Vec<usize> {
        config
            .servers
            .iter()
            .enumerate()
            .filter(|(i, o)| *i != index && clash(*i, o))
            .map(|(i, _)| i)
            .collect()
    };
    let clashes = peers(&|i, other| {
        let active = all_live.get(i).and_then(|live| live.active_binds.as_ref());
        active.map_or_else(
            || clash_binds(&proposed, &launch::effective(other)),
            |active| clash_binds(&proposed, active),
        )
    });
    if !clashes.is_empty() {
        let issue = port_problem(
            "port-clash",
            format!("{name} shares a port with another server"),
            &["?Port", "?RCONPort", "-port", "-RCONPort", "-UDPSocketPort"],
        );
        out.push(Issue { peers: clashes, ..issue });
    }
    if let Some(page) = app_listener(config, &proposed) {
        let text = format!(
            "{name}'s console port {} is this app's {} port, so the app couldn't reach its console",
            proposed.rcon_port,
            page.name()
        );
        out.push(port_problem("app-port-clash", text, &["?RCONPort", "-RCONPort"]));
    }
    // The game is still given these, while every check here goes by the port it would have had without.
    let mut invalid = HashSet::new();
    for (n, (option, value)) in bind_options(s)
        .into_iter()
        .filter(|(option, value)| option.to_ascii_lowercase().ends_with("port") && value.parse::<u16>().map_or(true, |port| port == 0))
        .filter(|(option, value)| invalid.insert((*option, value.clone())))
        .enumerate()
    {
        out.push(problem(
            // Numbered, not named by the typed value, which can hold a link whose path is its password.
            format!("invalid-port:{option}:{n}"),
            format!("{name}'s launch options set {option}={value}, which isn't a port from 1 to 65535"),
            None,
        ));
    }
    for (id, warning) in launch::option_findings(s) {
        out.push(advice(id, format!("{name}'s launch options: {warning}"), None));
    }
    // The console is TCP and the data port UDP, so only the game's own port can collide with it.
    if let Some((port, options)) = own_udp_conflict(s, &proposed) {
        let text = format!("{name}'s data port {port} is the same as its game port");
        if options.is_empty() {
            out.push(problem("own-udp", text, Some(Fix::NewPorts(endpoint()))));
        } else {
            out.push(problem(
                "own-udp",
                format!(
                    "{text}. Change {} under custom launch options or choose non-overlapping profile ports",
                    options.join(", ")
                ),
                None,
            ));
        }
    }
    let same = |o: &Server| !o.folder.trim().is_empty() && same_folder(Path::new(o.folder.trim()), Path::new(s.folder.trim()));
    let sharing = peers(&|_, o| same(o));
    if !sharing.is_empty() {
        // Another map or save folder keeps the worlds apart, but not the settings files.
        let what = if peers(&|_, o| same(o) && same_folder(&o.saves_dir(), &s.saves_dir())).is_empty() {
            "they use the same server settings files and only one of them can run at a time"
        } else {
            "they'd overwrite each other's world"
        };
        out.push(Issue {
            peers: sharing,
            ..problem(
                "shared-folder",
                format!("{name} shares its folder with another server, so {what}"),
                None,
            )
        });
    }
    let sharing = if s.backup_dir.trim().is_empty() {
        Vec::new()
    } else {
        peers(&|_, o| same_folder(&o.backups_dir(), &s.backups_dir()))
    };
    if !sharing.is_empty() {
        out.push(Issue {
            peers: sharing,
            ..problem(
                "shared-backups",
                format!("{name} shares a backup folder with another server on the same map, so they'd delete each other's backups"),
                None,
            )
        });
    }
    if let Some(text) = live.and_then(|l| backups_behind(s, l, chrono::Local::now())) {
        out.push(problem("backup-overdue", text, None));
    }
    // Whatever the game does with them can't be undone, so nobody should forget one is armed.
    if s.wipe_tinker_exploit || s.wipe_tinker_exploit_no_dinos || s.clear_item_traits {
        out.push(advice(
            "armed-wipe",
            format!("{name} is set to run a one-time wipe at its next start. See Launch options"),
            None,
        ));
    }
    if let Some(live) = live {
        update_stops(s, live, out);
    }
    if live.is_some_and(|l| l.update_available) {
        let scheduled = || crate::supervise::restart_forecast(s, None, chrono::Local::now(), 0).is_some();
        out.push(advice(
            "update",
            if live.is_some_and(|l| l.held) && (s.auto_update || (s.restart_update && scheduled())) {
                format!("An update is available for {name}. It waits because another server didn't come up on the new version. Choose Update to install it anyway.")
            } else {
                format!("An update is available for {name}")
            },
            Some(Fix::Update(endpoint())),
        ));
    }
    if live.is_some_and(|l| needs_restart_since(s, l.state, &l.applied_line, l.applied_ini)) {
        out.push(advice(
            "restart",
            format!("{name} needs a restart to use your latest changes"),
            Some(Fix::Restart(endpoint())),
        ));
    }
}

fn own_udp_conflict(s: &Server, binds: &launch::Effective) -> Option<(u16, Vec<&'static str>)> {
    let udp = binds.udp_port.filter(|port| *port == binds.port)?;
    let options = bind_options(s);
    let source = |port: u16, names: &[&str]| {
        options
            .iter()
            .rev()
            .find(|(option, value)| names.contains(option) && value.parse() == Ok(port))
            .map(|(option, _)| *option)
    };
    Some((
        udp,
        source(udp, &["-UDPSocketPort"])
            .into_iter()
            .chain(source(binds.port, &["?Port", "-port"]))
            .collect(),
    ))
}

/// Two servers with one session name can't be told apart in the game's server list.
fn duplicate_sessions(servers: &[Server], out: &mut Vec<Issue>) {
    let mut sessions = BTreeMap::<_, Vec<usize>>::new();
    for (index, server) in servers.iter().enumerate() {
        let session = server.session_name.trim().to_lowercase();
        if session.is_empty() {
            continue;
        }
        sessions.entry(session).or_default().push(index);
    }
    for mut group in sessions.into_values().filter(|group| group.len() > 1) {
        group.sort_by_key(|&index| &servers[index].endpoint);
        let names: Vec<_> = group.iter().map(|&index| servers[index].name.as_str()).collect();
        let names = names.join(if group.len() == 2 { " and " } else { ", " });
        let mut id = String::from("session-name");
        add_endpoints(&mut id, group.iter().map(|&index| &servers[index]));
        out.push(Issue {
            servers: group,
            ..advice(
                id,
                format!("{names} have the same session name, so players can't tell them apart"),
                None,
            )
        });
    }
}

pub(crate) const ALERT_LINKS: &str = "alert-links";

/// One row for all of `servers` that have an alert on with nowhere to go. It leads to the first one's Alerts, from
/// where they can be copied to the others.
fn alert_links(config: &Config, servers: &[usize]) -> Option<Issue> {
    let servers: Vec<usize> = servers
        .iter()
        .copied()
        .filter(|&index| crate::webhooks::has_unsent(&config.servers[index], &config.hooks))
        .collect();
    let first = &config.servers[*servers.first()?];
    let who = match servers.len() {
        1 => format!("{} has", first.name),
        count => format!("{count} servers have"),
    };
    let text = format!("{who} alerts turned on without a working webhook link, so they aren't sent. Add a link or turn them off.");
    Some(Issue {
        servers,
        ..advice(ALERT_LINKS, text, Some(Fix::OpenAlerts(first.endpoint.clone())))
    })
}

const BACKUP_SPACE: &str = "backup-space:";

pub(crate) fn backup_space_text(whose: &str, drive: &str, free: u64, need: u64) -> String {
    let [free, need] = [free, need].map(process::format_bytes);
    format!("World backups have stopped for {whose}. {drive} has {free} free and a backup needs about {need}.")
}

/// Leaves one row for the servers whose backups don't fit on the same drive.
fn join_backup_space(config: &Config, facts: &[CheckLive], out: &mut Vec<Issue>) {
    let mut drives: Vec<(&str, Vec<usize>)> = Vec::new();
    for issue in out.iter().filter(|issue| issue.id.starts_with(BACKUP_SPACE)) {
        let index = issue.servers[0];
        let Some(no_room) = facts.get(index).and_then(|live| live.no_room.as_ref()) else {
            continue;
        };
        match drives.iter_mut().find(|(drive, _)| *drive == no_room.drive) {
            Some((_, servers)) => servers.push(index),
            None => drives.push((&no_room.drive, vec![index])),
        }
    }
    for (drive, servers) in drives.into_iter().filter(|(_, servers)| servers.len() > 1) {
        let rooms = || servers.iter().filter_map(|&index| facts[index].no_room.as_ref());
        let free = rooms().map(|room| room.free).min().unwrap_or_default();
        let need = rooms().map(|room| room.need).max().unwrap_or_default();
        out.retain(|issue| !(issue.id.starts_with(BACKUP_SPACE) && servers.contains(&issue.servers[0])));
        let fix = Fix::OpenBackupOptions(config.servers[servers[0]].endpoint.clone());
        // Without the servers in its id, so one more of them is no new alarm.
        let id = format!("{BACKUP_SPACE}{}", id_part(drive));
        let text = backup_space_text(&format!("{} servers", servers.len()), drive, free, need);
        out.push(Issue {
            servers,
            ..problem(id, text, Some(fix))
        });
    }
}

/// The drive `folder` is on, as low space is reported.
pub(crate) fn drive_name(folder: &Path) -> Option<String> {
    #[cfg(unix)]
    if let Some((_, mount)) = unix_mount(folder) {
        return Some(mount);
    }
    drive_label(folder)
}

/// The drive or filesystem root label of `folder` for low-space reporting.
fn drive_label(folder: &Path) -> Option<String> {
    let root = folder.ancestors().last()?;
    let raw = root.to_string_lossy();
    if raw.is_empty() {
        return None;
    }
    if raw == "/" {
        return Some("/".to_string());
    }
    let normalized = raw.replace('/', "\\");
    let trimmed = normalized
        .strip_prefix(r"\\?\UNC\")
        .map(|rest| format!(r"\\{rest}"))
        .unwrap_or_else(|| normalized.strip_prefix(r"\\?\").unwrap_or(&normalized).to_string());
    let label = trimmed.trim_end_matches('\\').to_uppercase();
    (!label.is_empty()).then_some(label)
}

#[cfg(unix)]
fn unix_mount(folder: &Path) -> Option<(u64, String)> {
    use std::os::unix::fs::MetadataExt;
    let existing = folder
        .ancestors()
        .find(|ancestor| !ancestor.as_os_str().is_empty() && ancestor.exists())?;
    let dev = std::fs::metadata(existing).ok()?.dev();
    let mut mount = existing;
    while let Some(parent) = mount.parent().filter(|parent| !parent.as_os_str().is_empty()) {
        match std::fs::metadata(parent) {
            Ok(meta) if meta.dev() == dev => mount = parent,
            _ => break,
        }
    }
    Some((dev, mount.to_string_lossy().into_owned()))
}

/// The drives holding servers, their backups or SteamCMD and the shared download that are low on
/// space, each once.
fn low_drives(config: &Config, free: impl Fn(&Path) -> Option<u64>) -> Vec<String> {
    let servers = config.servers.iter().filter(|s| !s.folder.trim().is_empty());
    let folders = servers.flat_map(|s| [Path::new(&s.folder).to_path_buf(), s.backups_dir()]);
    let mut low: Vec<String> = Vec::new();
    #[cfg(unix)]
    let mut seen_devs: Vec<u64> = Vec::new();
    for folder in folders.chain([Path::new(&config.steamcmd_path).to_path_buf(), config.update_cache()]) {
        #[cfg(unix)]
        if let Some((dev, mount)) = unix_mount(&folder) {
            if !seen_devs.contains(&dev) && !low.contains(&mount) && free(&folder).is_some_and(|free| free < LOW_DISK) {
                seen_devs.push(dev);
                low.push(mount);
            }
            continue;
        }
        let Some(root) = drive_label(&folder) else {
            continue;
        };
        if !low.contains(&root) && free(&folder).is_some_and(|free| free < LOW_DISK) {
            low.push(root);
        }
    }
    low
}

fn lacks_runtime(system: &Path) -> bool {
    RUNTIME_FILES.iter().any(|file| !system.join(file).is_file())
}

/// Everything worth the user's attention right now.
#[cfg(test)]
pub fn issues_at(config: &Config, live: &[Live], observed: Instant) -> Vec<Issue> {
    let facts: Vec<_> = live.iter().map(|live| CheckLive::new(live, observed)).collect();
    issues_with_facts(config, &facts)
}

/// The web page's password. `operators` is true while operator keys keep the listener open (Linux): then an empty
/// password only means no legacy logins, and the page does start.
fn web_password_issue(config: &Config, operators: bool) -> Option<Issue> {
    if config.web_enabled && config.web_password.is_empty() && !operators {
        Some(problem(
            "web-password",
            "The web page is on but has no password, so it won't start".into(),
            None,
        ))
    } else if config.web_enabled
        && !config.web_password.is_empty()
        && config.web_lan
        && config.web_password.chars().count() < crate::web::MIN_LAN_PASSWORD
    {
        Some(problem(
            "web-password",
            format!(
                "The web page needs a password of at least {} characters to be used over your network",
                crate::web::MIN_LAN_PASSWORD
            ),
            None,
        ))
    } else {
        None
    }
}

/// Run on an immutable snapshot after releasing the configuration and live locks.
pub(crate) fn issues_for_engine(engine: &crate::engine::Engine, config: &Config, facts: &[CheckLive]) -> Vec<Issue> {
    let mut issues = issues_with_facts(config, facts);
    for (index, server) in config.servers.iter().enumerate() {
        if engine.last_ready_mods(server).is_none() {
            continue;
        }
        // Use the proposed command, including event and passive mods. Smart
        // checks don't probe the mod library or contact providers in the UI.
        let next = crate::launch::resolved_mods(&crate::launch::arguments(server));
        let findings = engine.proposed_mod_findings(server, &next, None);
        let mut issue = if !findings.iter().any(|finding| finding.code == "empty") {
            let mut warnings = findings.iter().filter(|finding| finding.severity == "warning");
            let Some(first) = warnings.next() else { continue };
            let more = warnings.count();
            let suffix = if more == 0 {
                String::new()
            } else {
                format!(" and {more} more changes")
            };
            advice(
                "mod-changes",
                format!(
                    "{}: {}{suffix}. Review Mods and back up the world before restarting.",
                    server.name, first.message
                ),
                None,
            )
        } else if server.hold_empty_mods {
            problem(
                "empty-mods",
                format!(
                    "{} will be held because all active mods disappeared. Review Mods before restarting.",
                    server.name
                ),
                None,
            )
        } else {
            advice(
                "empty-mods",
                format!(
                    "{} last started with active mods. Its next start has none and will proceed. Review Mods and back up the world first.",
                    server.name
                ),
                None,
            )
        };
        issue.servers.push(index);
        add_endpoints(&mut issue.id, std::iter::once(server));
        issues.push(issue);
    }
    #[cfg(feature = "desktop")]
    issues.extend(engine.offsite.trouble().map(|trouble| {
        problem(
            "remote-copies",
            format!("{} {}.", trouble.headline(), trouble.reason),
            Some(Fix::OpenRemoteCopies),
        )
    }));
    issues
}

pub(crate) fn issues_with_facts(config: &Config, facts: &[CheckLive]) -> Vec<Issue> {
    let mut out = Vec::new();
    // ArkASM restarts, updates and backs up its servers by itself, so the two would fight over the same ones.
    if crate::arkasm_db::is_open() {
        out.push(problem("arkasm-open", "ArkASM is still open. Close it and turn off its start with Windows, so it and this app don't both restart, update or back up the same servers. Servers it left running are picked up when you reopen this app.".into(), None));
    }
    let system = std::env::var_os("SystemRoot").map(|root| Path::new(&root).join("System32"));
    if config.servers.iter().any(Server::installed) && system.is_some_and(|system| lacks_runtime(&system)) {
        out.push(problem(
            "runtime",
            "The Visual C++ runtime is missing, so servers will close as soon as they start".into(),
            Some(Fix::GetRuntime),
        ));
    }
    if !Path::new(&config.steamcmd_path).is_file() {
        out.push(problem(
            "steamcmd",
            "SteamCMD isn't set up, so servers can't be installed or updated".into(),
            Some(Fix::SetupSteamCmd),
        ));
    }
    out.extend(web_password_issue(config, crate::web::operator_listener(config)));
    for (index, server) in config.servers.iter().enumerate() {
        server_issues(config, index, server, facts, &mut out);
    }
    let mut waiting: Vec<_> = out
        .iter()
        .filter(|i| matches!(i.fix, Some(Fix::Restart(_))))
        .map(|i| i.servers[0])
        .collect();
    if waiting.len() > 1 {
        waiting.sort_by_key(|&index| &config.servers[index].endpoint);
        let mut id = String::from("restart-group");
        add_endpoints(&mut id, waiting.iter().map(|&index| &config.servers[index]));
        out.push(Issue {
            servers: waiting.clone(),
            ..advice(
                id,
                format!("{} servers need a restart to use your latest changes", waiting.len()),
                Some(Fix::RestartNeeded(
                    waiting.iter().map(|&index| config.servers[index].endpoint.clone()).collect(),
                )),
            )
        });
    }
    api_waits(config, facts, &mut out);
    if config.check_duplicate_sessions {
        duplicate_sessions(&config.servers, &mut out);
    }
    if config.check_alert_links {
        out.extend(alert_links(config, &(0..config.servers.len()).collect::<Vec<_>>()));
    }
    join_backup_space(config, facts, &mut out);
    // A drive that stops backups has its own row, which says more.
    let stopped: Vec<String> = config
        .servers
        .iter()
        .zip(facts)
        .filter(|(_, live)| live.no_room.is_some())
        .filter_map(|(server, _)| drive_name(&server.backups_dir()))
        .collect();
    for drive in low_drives(config, process::disk_free)
        .into_iter()
        .filter(|drive| !stopped.contains(drive))
    {
        out.push(advice(
            format!("low-drive:{}", id_part(&drive)),
            format!("Drive {drive} has under 20 GB free, which can stop updates and backups"),
            None,
        ));
    }
    group_interrupted(config, &mut out, chrono::Local::now());
    drop_covered(&mut out);
    out.sort_by_key(|i| i.level != Level::Problem);
    out
}

/// Leaves one row for one cause: a check goes when another that says more shows for all of its servers.
fn drop_covered(issues: &mut Vec<Issue>) {
    let covers: Vec<(&[&str], Vec<usize>)> = issues
        .iter()
        .filter_map(|issue| {
            let covered: &[&str] = match kind(&issue.id) {
                "line-stopped" if matches!(issue.fix, Some(Fix::OpenBackupOptions(_))) => &["update-failed"],
                "line-stopped" => &["crashed", "crash-loop", "start-failed", "update-failed"],
                "start-failed" => &["update-failed"],
                "waiting-conflict" => &["start-failed"],
                "update-failed" => &["update", "backup-space"],
                "api-wait" => &["update"],
                _ => return None,
            };
            Some((covered, issue.servers.clone()))
        })
        .collect();
    issues.retain(|issue| {
        !covers
            .iter()
            .any(|(covered, servers)| covered.contains(&kind(&issue.id)) && issue.servers.iter().all(|server| servers.contains(server)))
    });
}

#[cfg(test)]
mod tests {
    #[test]
    fn alerts_with_nowhere_to_go_are_one_row_for_every_server() {
        const LINK: &str = "https://discord.example/api/webhooks/0/fixture";
        let mut config = Config::default();
        let rows = |config: &Config| -> Vec<Issue> {
            let live: Vec<_> = config.servers.iter().map(|_| Live::default()).collect();
            let all = issues_at(config, &live, Instant::now());
            all.into_iter().filter(|issue| issue.id == ALERT_LINKS).collect()
        };
        assert!(rows(&config).is_empty(), "a new Hub with no server yet");

        let server = |endpoint: &str, tool_access: u8| Server {
            name: endpoint.to_uppercase(),
            endpoint: endpoint.into(),
            tool_access,
            ..Server::default()
        };
        config.servers = vec![server("a", 2), server("b", 0), server("c", 2)];
        let found = rows(&config);
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(found[0].servers, [0, 1, 2]);
        assert!(found[0].text.starts_with("3 servers have alerts turned on"), "{}", found[0].text);
        assert_eq!(found[0].fix, Some(Fix::OpenAlerts("a".into())));
        let told = seen_by_tools(&config, &found[0]).unwrap();
        assert_eq!(told.servers, [0, 2], "the hidden one isn't counted");
        assert!(told.text.starts_with("2 servers have"), "{}", told.text);

        // A link of its own, and every alert off.
        config.servers[0].webhook_url = LINK.into();
        config.servers[1].alerts.iter_mut().for_each(|rule| rule.enabled = false);
        let found = rows(&config);
        assert_eq!(found[0].servers, [2]);
        assert!(found[0].text.starts_with("C has alerts turned on"), "{}", found[0].text);
        assert_eq!(found[0].fix, Some(Fix::OpenAlerts("c".into())));

        // A saved link counts only while it is there and can be used.
        for rule in &mut config.servers[2].alerts {
            rule.hook = "Raids".into();
        }
        for (url, works) in [(None, false), (Some(""), false), (Some("not a link"), false), (Some(LINK), true)] {
            config.hooks = url
                .map(|url| crate::config::NamedHook {
                    name: "raids".into(),
                    url: url.into(),
                    ..Default::default()
                })
                .into_iter()
                .collect();
            assert_eq!(rows(&config).is_empty(), works, "{url:?}");
        }
        config.hooks.clear();
        config.check_alert_links = false;
        assert!(rows(&config).is_empty(), "put away for good");
    }

    #[test]
    fn a_server_that_is_down_says_why_until_it_runs_again() {
        use crate::config::DownMark;
        let server = |endpoint: &str| Server {
            name: endpoint.to_uppercase(),
            endpoint: endpoint.into(),
            ..Server::default()
        };
        let mut config = Config {
            servers: ["a", "b", "c", "d"].map(server).to_vec(),
            check_alert_links: false,
            ..Config::default()
        };
        let mut live: Vec<_> = (0..4).map(|_| Live::default()).collect();
        let rows = |config: &Config, live: &[Live]| -> Vec<(String, String, Option<Fix>)> {
            issues_at(config, live, Instant::now())
                .into_iter()
                .filter(|issue| cause(&issue.id).is_some())
                .map(|issue| (issue.id, issue.text, issue.fix))
                .collect()
        };
        let at = chrono::Local::now().timestamp_millis();
        let time = chrono::Local::now().format("%H:%M").to_string();
        let log = Some(RunLog {
            from: 1,
            to: at,
            file: "ShooterGame".into(),
        });
        let crash = DownMark {
            at,
            ran: 40,
            log: log.clone(),
            ..DownMark::default()
        };
        config.down_marks.insert("a".into(), crash.clone());
        assert!(rows(&config, &live).is_empty(), "before the servers left running were picked up");
        live[0].down = Some(crate::engine::DownRun::here(0));
        let open = Some(Fix::OpenLog("a".into(), log.clone()));
        assert_eq!(
            rows(&config, &live),
            [(
                format!("crashed:{at}:a"),
                format!("A crashed at {time} and is stopped."),
                open.clone()
            )]
        );
        let early = DownMark {
            early: true,
            no_api_build: true,
            ..crash
        };
        config.down_marks.insert("a".into(), early);
        let text = "A didn't start. The game closed 40 seconds after it was started. ArkAPI doesn't support this game build yet.";
        assert_eq!(
            rows(&config, &live),
            [(format!("start-failed:{at}:a"), text.to_owned(), open.clone())]
        );
        // Its log says the world is damaged, so the way on is its backups, with the log beside them.
        for (early, id, told) in [
            (
                true,
                "start-failed",
                "A didn't start. The game closed 40 seconds after it was started.".to_owned(),
            ),
            (false, "crashed", format!("A crashed at {time} and is stopped.")),
        ] {
            let mark = config.down_marks.get_mut("a").unwrap();
            (mark.early, mark.world_damaged) = (early, true);
            let text = format!("{told} Its log says the world save is damaged. Restore a backup.");
            assert_eq!(
                rows(&config, &live),
                [(format!("{id}:{at}:a"), text.clone(), Some(Fix::OpenBackups("a".into())))]
            );
            let row = problem(format!("{id}:{at}:a"), text, Some(Fix::OpenBackups("a".into())));
            assert_eq!(also(&config, &row), open);
            let row = Issue { fix: open.clone(), ..row };
            assert_eq!(also(&config, &row), Some(Fix::Start(vec!["a".into()])), "with a whole world");
            assert_eq!(row.down_servers(), ["a"], "putting it away still forgets why it is down");
        }
        config.servers[0].auto_start = true;
        assert!(rows(&config, &live).is_empty(), "Keep running starts it again");
        live[0].quick_deaths = crate::supervise::QUICK_DEATHS_MOST;
        live[0].quick_death_wait = std::time::Duration::from_secs(10_800);
        assert_eq!(rows(&config, &live)[0].0, "crash-loop:a");
        assert!(rows(&config, &live)[0].1.ends_with("The Hub tries again every 180 minutes."));
        live[0].world_damaged = true;
        assert!(rows(&config, &live)[0].1.ends_with("Restore a backup."));
        assert_eq!(rows(&config, &live)[0].2, Some(Fix::OpenBackups("a".into())));
        live[0].world_damaged = false;

        config.servers[0].auto_start = false;
        let cut = |update: bool| DownMark {
            at,
            planned: true,
            update,
            ..DownMark::default()
        };
        config.down_marks.clear();
        for (index, id) in ["a", "b", "c"].into_iter().enumerate() {
            config.down_marks.insert(id.into(), cut(index == 0));
            live[index].down = Some(crate::engine::DownRun::here(0));
        }
        assert!(rows(&config, &live).is_empty(), "restarts under way are no trouble");
        for entry in &mut live {
            entry.down = Some(crate::engine::DownRun::before(0));
        }
        let shown = rows(&config, &live);
        assert_eq!(shown.len(), 3);
        assert_eq!(
            shown[0].1,
            format!("A is stopped. Ark Server Hub closed during its update at {time}.")
        );
        assert_eq!(
            shown[1].1,
            format!("B is stopped. Ark Server Hub closed during its restart at {time}.")
        );
        config.down_marks.insert("d".into(), cut(false));
        let all = ["a", "b", "c", "d"].map(String::from).to_vec();
        assert_eq!(
            rows(&config, &live),
            [(
                format!("interrupted:{at}:a:b:c:d"),
                format!("4 servers are stopped. Ark Server Hub closed during their restarts at {time}."),
                Some(Fix::Start(all))
            )]
        );
        let group = issues_at(&config, &live, Instant::now())
            .into_iter()
            .find(|issue| issue.servers.len() == 4)
            .unwrap();
        assert_eq!(group.later_label(), Some("Leave them stopped"));
        live[3].state = State::Starting;
        assert_eq!(rows(&config, &live).len(), 3, "it starts");
    }

    #[test]
    fn a_row_for_several_waiting_updates_reaches_a_tool_without_its_hidden_server() {
        let server = |endpoint: &str, tool_access| Server {
            name: endpoint.to_uppercase(),
            endpoint: endpoint.into(),
            tool_access,
            ..Server::default()
        };
        let mut config = Config {
            servers: vec![server("a", 2), server("b", 0), server("c", 2)],
            ..Config::default()
        };
        let wait = |text: &str| Issue {
            servers: vec![0, 1, 2],
            ..advice(
                "api-wait:7:a:b:c",
                text.into(),
                Some(Fix::UpdateAnyway(["a", "b", "c"].map(String::from).into())),
            )
        };
        let missing = wait("3 servers' updates are waiting. ArkAPI doesn't support the new game build yet. Players on the new version can't join until they update.");
        let heard = |config: &Config, issue: &Issue| heard_by(config, std::slice::from_ref(issue), true).pop();
        let told = heard(&config, &missing).unwrap();
        assert_eq!((told.id.as_str(), told.servers.as_slice()), ("api-wait:7:a:c", [0, 2].as_slice()));
        assert!(told.text.starts_with("2 servers' updates are waiting. ") && told.text.ends_with("until they update."));
        assert_eq!(told.fix, Some(Fix::UpdateAnyway(vec!["a".into(), "c".into()])));
        config.servers[2].tool_access = 0;
        let told = heard(&config, &missing).unwrap();
        assert!(
            told.text.starts_with("A's update is waiting. ") && told.text.ends_with("until it updates."),
            "{}",
            told.text
        );
        let unknown = wait("3 servers' updates are waiting. The Hub can't check whether ArkAPI supports the new game build. They update anyway after 14:00.");
        assert!(heard(&config, &unknown).unwrap().text.ends_with("It updates anyway after 14:00."));
        config.servers[0].tool_access = 0;
        assert_eq!(heard(&config, &missing), None);
    }

    #[test]
    fn a_row_for_several_stopped_backups_reaches_a_tool_without_its_hidden_server() {
        let server = |endpoint: &str, tool_access| Server {
            name: endpoint.to_uppercase(),
            endpoint: endpoint.into(),
            tool_access,
            ..Server::default()
        };
        let mut config = Config {
            servers: vec![server("a", 0), server("b", 1), server("c", 2)],
            ..Config::default()
        };
        let row = |whose: &str, endpoint: &str, servers: &[usize]| Issue {
            servers: servers.to_vec(),
            ..problem(
                "backup-space:D%3A",
                backup_space_text(whose, "D:", 1, 5),
                Some(Fix::OpenBackupOptions(endpoint.into())),
            )
        };
        let all = [row("3 servers", "a", &[0, 1, 2])];
        assert_eq!(heard_by(&config, &all, true), [row("2 servers", "b", &[1, 2])]);
        config.servers[1].tool_access = 0;
        assert_eq!(heard_by(&config, &all, true), [row("C", "c", &[2])]);
        config.servers[2].tool_access = 0;
        assert!(heard_by(&config, &all, true).is_empty());
    }

    #[test]
    fn one_cause_shows_one_row() {
        let row = |id: &str, servers: &[usize]| Issue {
            servers: servers.to_vec(),
            ..problem(id, String::new(), None)
        };
        let left = |mut issues: Vec<Issue>| {
            drop_covered(&mut issues);
            issues.into_iter().map(|issue| issue.id).collect::<Vec<_>>()
        };
        assert_eq!(
            left(vec![row("api-wait:7:a:b", &[0, 1]), row("update:a", &[0]), row("update:c", &[2])]),
            ["api-wait:7:a:b", "update:c"]
        );
        assert_eq!(
            left(vec![
                row("crashed:1:a", &[0]),
                row("start-failed:2:b", &[1]),
                row("line-stopped:3:a", &[0])
            ]),
            ["start-failed:2:b", "line-stopped:3:a"]
        );
        assert_eq!(
            left(vec![row("update-failed:a", &[0]), row("start-failed:2:a", &[0])]),
            ["start-failed:2:a"]
        );
        assert_eq!(
            left(vec![
                row("update-failed:a", &[0]),
                row("backup-space:a", &[0]),
                row("backup-space:b", &[1])
            ]),
            ["update-failed:a", "backup-space:b"]
        );
        // A line that stopped at a backup says nothing about a crash since.
        let mut backup = row("line-stopped:3:a", &[0]);
        backup.fix = Some(Fix::OpenBackupOptions("a".into()));
        assert_eq!(
            left(vec![row("crashed:4:a", &[0]), row("update-failed:a", &[0]), backup.clone()]),
            ["crashed:4:a", "line-stopped:3:a"]
        );
        assert_eq!(backup.later(), None, "the reason for the failed backup would go with it");
        assert_eq!(row("line-stopped:3:a", &[0]).later(), Some(Later::Dismiss));
    }

    /// Three servers on installs of their own, each running with an update waiting.
    fn waiting_updates(root: &Path) -> (Config, Vec<Live>) {
        let servers: Vec<_> = ["Alpha", "Beta", "Gamma"]
            .map(|name| Server {
                name: name.into(),
                endpoint: name.to_lowercase(),
                folder: root.join(name).to_string_lossy().into_owned(),
                auto_update: true,
                use_server_api: true,
                ..Server::default()
            })
            .into();
        for server in &servers {
            std::fs::create_dir_all(server.win64()).unwrap();
            std::fs::write(server.server_exe(), "").unwrap();
        }
        let live = servers.iter().map(|_| Live {
            state: State::Running,
            update_available: true,
            ..Live::default()
        });
        let live = live.collect();
        let config = Config {
            servers,
            ..Config::default()
        };
        (config, live)
    }

    /// The rows about updates, as (id, text).
    fn update_rows(config: &Config, live: &[Live]) -> Vec<(String, String)> {
        let about = ["line-stopped", "update-failed", "api-wait", "update"];
        let rows = issues(config, live).into_iter().filter(|issue| about.contains(&kind(&issue.id)));
        rows.map(|issue| (issue.id, issue.text)).collect()
    }

    #[test]
    fn a_failed_safety_backup_has_one_row_until_a_backup_works() {
        let root = crate::paths::own_dir("check-update-backup");
        let (mut config, mut live) = waiting_updates(&root.0);
        config.servers.truncate(1);
        live.truncate(1);
        let failed = chrono::Local::now();
        let retry = Instant::now() + std::time::Duration::from_secs(3 * 60 * 60);
        live[0].update_failed = true;
        live[0].next_update_check = Some(retry);
        live[0].update_backup_failed = Some((failed, "Drive D: is full.".into()));
        let id = format!("update-failed:{}:alpha", failed.timestamp());
        let rows = update_rows(&config, &live);
        assert_eq!((rows.len(), &rows[0].0), (1, &id), "{rows:?}");
        let start = "Alpha wasn't updated because its safety backup failed. Drive D: is full. It runs the old version, and the Hub tries again after ";
        assert!(rows[0].1.starts_with(start), "{rows:?}");

        config.servers[0].auto_update = false;
        live[0].state = State::Stopped;
        assert!(update_rows(&config, &live)[0].1.ends_with("full. It is still on the old version."));

        // Update all stopped there, which says more.
        live[0].line_stopped = Some((failed, 1));
        let rows = update_rows(&config, &live);
        assert_eq!(rows.len(), 1, "{rows:?}");
        assert_eq!(
            rows[0].1,
            "Update all stopped because Alpha's safety backup failed. Drive D: is full. 1 other server wasn't touched. It is still on the old version."
        );
        config.servers[0].auto_update = true;
        assert!(update_rows(&config, &live)[0].1.contains("version, and the Hub tries again after "));

        live[0].newest_backup = Some(Some(failed + chrono::Duration::minutes(1)));
        config.servers[0].auto_update = false;
        assert_eq!(update_rows(&config, &live)[0].0, "update:alpha", "only the update is left");
    }

    #[test]
    fn update_all_that_stopped_says_where_and_opens_the_log() {
        let root = crate::paths::own_dir("check-line-stopped");
        let (config, mut live) = waiting_updates(&root.0);
        live[1].update_available = false;
        live[1].line_stopped = Some((chrono::Local::now(), 2));
        let found = issues(&config, &live);
        let row = found.iter().find(|issue| kind(&issue.id) == "line-stopped").unwrap();
        assert_eq!(
            row.text,
            "Update all stopped because Beta didn't come up on the new version. 2 other servers weren't touched."
        );
        assert_eq!((row.level, &row.fix), (Level::Problem, &Some(Fix::OpenLog("beta".into(), None))));
        live[1].world_damaged = true;
        let found = issues(&config, &live);
        let row = found.iter().find(|issue| kind(&issue.id) == "line-stopped").unwrap();
        assert!(row.text.contains(crate::supervise::WORLD_DAMAGED), "{}", row.text);
        assert_eq!(row.fix, Some(Fix::OpenBackups("beta".into())));
        assert_eq!(also(&config, row), Some(Fix::OpenLog("beta".into(), None)));
        // Nobody was left without the update, so its own crash or failed start says it all.
        live[1].line_stopped = Some((chrono::Local::now(), 0));
        assert!(issues(&config, &live).iter().all(|issue| kind(&issue.id) != "line-stopped"));
    }

    #[test]
    fn updates_waiting_for_arkapi_share_one_row_and_a_button() {
        let root = crate::paths::own_dir("check-api-wait");
        let (mut config, mut live) = waiting_updates(&root.0);
        let now = Instant::now();
        let wait = |until| ApiWait {
            build: Some("7".into()),
            until,
            missing: None,
            checked: now,
            peers: false,
            told: true,
        };
        live[0].api_wait = Some(wait(None));
        live[1].api_wait = Some(wait(None));
        live[2].api_wait = Some(wait(Some(now + std::time::Duration::from_secs(60 * 60))));
        let found = issues(&config, &live);
        let rows: Vec<_> = found.iter().filter(|issue| kind(&issue.id) == "api-wait").collect();
        assert_eq!(rows.len(), 2, "{found:?}");
        let unknown = "Gamma's update is waiting. The Hub can't check whether ArkAPI supports the new game build. It updates anyway after ";
        assert!(rows[0].text.starts_with(unknown), "{rows:?}");
        assert_eq!(
            (rows[1].id.as_str(), rows[1].text.as_str(), rows[1].servers.as_slice()),
            (
                "api-wait:7:alpha:beta",
                "2 servers' updates are waiting. ArkAPI doesn't support the new game build yet. Players on the new version can't join until they update.",
                [0, 1].as_slice()
            )
        );
        assert_eq!(rows[1].fix, Some(Fix::UpdateAnyway(vec!["alpha".into(), "beta".into()])));
        assert!(found.iter().all(|issue| kind(&issue.id) != "update"), "said once");

        // A time on another day says which day.
        live[2].api_wait = Some(wait(Some(now + std::time::Duration::from_secs(30 * 60 * 60))));
        let day = (chrono::Local::now() + chrono::Duration::hours(30))
            .format("anyway after %b %d at ")
            .to_string();
        assert!(update_rows(&config, &live).iter().any(|(_, text)| text.contains(&day)));

        // Plugins off, an update by hand only and an update that has gone in each end it.
        config.servers[0].use_server_api = false;
        config.servers[1].auto_update = false;
        live[2].update_available = false;
        let left: Vec<_> = update_rows(&config, &live).into_iter().map(|(id, _)| id).collect();
        assert_eq!(left, ["update:alpha", "update:beta"]);
    }

    #[test]
    fn an_update_that_waits_for_the_first_installation_says_so_beside_its_button() {
        let root = crate::paths::own_dir("check-first-wait");
        let (mut config, mut live) = waiting_updates(&root.0);
        let wait = |until| crate::engine::FirstWait {
            endpoint: "gamma".into(),
            build: Some("7".into()),
            until,
        };
        live[0].first_wait = Some(wait(Instant::now() + std::time::Duration::from_secs(60 * 60)));
        live[1].first_wait = Some(wait(Instant::now()));
        let text = |config: &Config, live: &[Live], at: usize| update_rows(config, live)[at].1.clone();
        let held = "An update is available for Alpha. It waits because another server didn't come up on the new version. Choose Update to install it anyway.";
        assert_eq!(text(&config, &live, 0), held);
        assert_eq!(text(&config, &live, 1), "An update is available for Beta", "that wait is over");
        let alpha = &mut config.servers[0];
        (alpha.auto_update, alpha.restart_update, alpha.restart_enabled) = (false, true, false);
        let plain = "An update is available for Alpha";
        assert_eq!(text(&config, &live, 0), plain, "its restart schedule is off");
        config.servers[0].restart_enabled = true;
        assert_eq!(text(&config, &live, 0), held);
        config.servers[0].restart_days = 0;
        assert_eq!(text(&config, &live, 0), plain, "a schedule without a day");
    }

    #[test]
    fn a_web_page_kept_open_by_operator_keys_is_not_called_unstarted() {
        let on = Config {
            web_enabled: true,
            web_lan: true,
            ..Config::default()
        };
        let said = |operators| web_password_issue(&on, operators).map(|issue| issue.text);
        assert_eq!(
            said(false).as_deref(),
            Some("The web page is on but has no password, so it won't start")
        );
        assert_eq!(said(true), None, "operator keys keep the page open without a password");
    }

    use super::*;

    #[test]
    fn a_smaller_world_and_a_full_backup_drive_say_what_is_kept_and_what_is_needed() {
        let dir = crate::paths::own_dir("check-backups");
        let servers = ["Alpha", "Beta", "Gamma"].map(|name| {
            let server = Server {
                name: name.into(),
                endpoint: name.to_lowercase(),
                folder: dir.0.join(name).to_string_lossy().into_owned(),
                ..Server::default()
            };
            std::fs::create_dir_all(server.win64()).unwrap();
            std::fs::write(server.server_exe(), "").unwrap();
            server
        });
        let config = Config {
            servers: servers.into(),
            ..Config::default()
        };
        let mut live: Vec<Live> = (0..3).map(|_| Live::default()).collect();
        let found = |live: &[Live], kind: &str| -> Vec<Issue> {
            let start = format!("{kind}:");
            issues(&config, live)
                .into_iter()
                .filter(|issue| issue.id.starts_with(&start))
                .collect()
        };
        assert!(found(&live, "world-shrank").is_empty() && found(&live, "backup-space").is_empty());

        let shrank = crate::backup::Shrank {
            was: 412 << 20,
            now: 38 << 20,
            since: chrono::Local::now(),
            kept: 0,
            trimmed: false,
            at_start: false,
            dinos: false,
        };
        live[0].shrank = Some(shrank.clone());
        let rows = found(&live, "world-shrank");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].id, format!("world-shrank:{}:alpha", 412 << 20));
        let text = format!(
            "Alpha's world shrank from 412.0 MB to 38.0 MB, so its older backups are being kept. If you didn't start it over, restore one made before {}.",
            shrank.since.format("%a %d %b %H:%M")
        );
        let ends = rows[0].text.strip_prefix(&text).unwrap();
        assert_eq!(
            ends.contains("30 days"),
            !cfg!(feature = "desktop"),
            "without a window it says how it ends"
        );
        assert_eq!(rows[0].fix, Some(Fix::OpenBackups("alpha".into())));
        assert_eq!(rows[0].later(), Some(Later::KeepWorld));
        live[0].shrank = Some(crate::backup::Shrank { trimmed: true, ..shrank });
        assert!(found(&live, "world-shrank").is_empty(), "nothing is left to decide after a month");

        let room = |free: u64, need: u64| crate::backup::NoRoom {
            drive: "Drive Q:".into(),
            free: free << 30,
            need: need << 30,
        };
        live[1].no_room = Some(room(2, 4));
        let one = found(&live, "backup-space");
        assert_eq!(one.len(), 1);
        assert_eq!(
            one[0].text,
            "World backups have stopped for Beta. Drive Q: has 2.0 GB free and a backup needs about 4.0 GB."
        );
        assert_eq!(
            (one[0].fix.clone(), one[0].later()),
            (Some(Fix::OpenBackupOptions("beta".into())), None)
        );
        live[2].no_room = Some(room(1, 5));
        let two = found(&live, "backup-space");
        assert_eq!(two.len(), 1, "one row for the drive");
        assert_eq!(
            two[0].text,
            "World backups have stopped for 2 servers. Drive Q: has 1.0 GB free and a backup needs about 5.0 GB."
        );
        assert_eq!(two[0].servers, [1, 2]);
        live[0].no_room = Some(room(1, 5));
        assert_eq!(found(&live, "backup-space")[0].id, two[0].id, "one more server is no new alarm");
    }

    fn issues(config: &Config, live: &[Live]) -> Vec<Issue> {
        issues_at(config, live, Instant::now())
    }

    #[test]
    fn smart_check_fix_stays_with_the_same_server_after_reorder_and_rename() {
        let mut config = Config {
            servers: ["alpha", "beta"]
                .map(|id| Server {
                    name: id.into(),
                    endpoint: id.into(),
                    ..Server::default()
                })
                .into(),
            ..Config::default()
        };
        let install = |config: &Config, name: &str| {
            let issue = issues(config, &[]).into_iter().find(|issue| issue.text.starts_with(name)).unwrap();
            (issue.id, issue.fix)
        };
        let before = install(&config, "alpha");
        assert_eq!(before, ("install:alpha".into(), Some(Fix::Install("alpha".into()))));
        config.servers.swap(0, 1);
        config.servers[1].name = "renamed".into();
        assert_eq!(before, install(&config, "renamed"));
    }

    #[test]
    fn every_runtime_file_is_needed() {
        let dir = std::env::temp_dir().join(format!("hub-runtime-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        assert!(lacks_runtime(&dir));
        for file in &RUNTIME_FILES[..2] {
            std::fs::write(dir.join(file), "").unwrap();
        }
        assert!(lacks_runtime(&dir));
        std::fs::write(dir.join(RUNTIME_FILES[2]), "").unwrap();
        assert!(!lacks_runtime(&dir));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_newest_backup_two_intervals_old_is_pointed_out() {
        let server = Server {
            name: "Island".into(),
            backup_minutes: 60,
            ..Server::default()
        };
        let now = chrono::Local::now();
        let old = |minutes: i64| Some(Some(now - chrono::TimeDelta::minutes(minutes)));
        let started = Instant::now();
        let up = |minutes: u64| started + std::time::Duration::from_secs(minutes * 60);
        let found = |state, observed, newest_backup| {
            let live = Live {
                state,
                started: Some(started),
                newest_backup,
                ..Live::default()
            };
            backups_behind(&server, &CheckLive::new(&live, observed), now).is_some()
        };
        assert!(found(State::Running, up(45), old(130)));
        assert!(!found(State::Running, up(45), old(110)), "not two intervals yet");
        assert!(
            !found(State::Running, up(5), old(130)),
            "just started, so its first backup isn't due"
        );
        assert!(!found(State::Stopped, up(45), old(130)), "nothing to back up while it is down");
        assert!(!found(State::Running, up(45), None), "not looked for yet");
        assert!(found(State::Running, up(130), Some(None)), "up two intervals with no backup at all");
        assert!(!found(State::Running, up(45), Some(None)));
    }

    #[test]
    fn servers_sharing_a_session_name_are_pointed_out() {
        let server = |name: &str, session: &str| Server {
            name: name.into(),
            session_name: session.into(),
            ..Server::default()
        };
        let servers = [
            server("A", "My Island"),
            server("B", " my island "),
            server("C", "Other"),
            server("D", ""),
        ];
        let mut out = Vec::new();
        duplicate_sessions(&servers, &mut out);
        assert_eq!(out.len(), 1);
        assert!(out[0].text.contains("A and B"));
    }

    fn installed() -> (Server, std::path::PathBuf) {
        let root = std::env::temp_dir().join(format!("hub-check-{}-{:?}", std::process::id(), std::thread::current().id()));
        let server = Server {
            folder: root.to_string_lossy().into_owned(),
            rcon_password: "x".into(),
            ..Server::default()
        };
        std::fs::create_dir_all(server.win64()).unwrap();
        std::fs::write(server.server_exe(), "").unwrap();
        (server, root)
    }

    #[test]
    fn missing_steamcmd_and_install_are_problems_with_fixes() {
        let config = Config {
            servers: vec![Server::default()],
            ..Config::default()
        };
        let found = issues(&config, &[]);
        assert!(found.iter().any(|i| i.fix == Some(Fix::SetupSteamCmd)));
        assert!(found
            .iter()
            .any(|i| i.fix == Some(Fix::Install(config.servers[0].endpoint.clone()))));
    }

    #[test]
    fn asa_game_ports_next_to_each_other_dont_clash() {
        // An ASA server binds only its own game port, not the one above it as ARK: Survival Evolved did.
        let a = Server {
            port: 7777,
            ..Server::default()
        };
        let b = Server {
            port: 7778,
            rcon_port: 1,
            ..Server::default()
        };
        assert!(!clash(&a, &b));
        assert!(
            clash(
                &a,
                &Server {
                    port: 7777,
                    rcon_port: 2,
                    ..Server::default()
                }
            ),
            "the same game port"
        );
        assert!(
            !ports(&a).contains(&(false, 7778)) && !binds(&a).1.contains(&(false, 7778)),
            "nothing on the port above"
        );
    }

    #[test]
    fn a_cluster_on_consecutive_game_ports_has_no_port_problems() {
        let (base, root) = installed();
        let server = |name: &str, port, rcon| Server {
            name: name.into(),
            port,
            rcon_port: rcon,
            ..base.clone()
        };
        // Each its own folder, so the only thing the two could share is a port.
        let (a, b) = (server("A", 27509, 27519), server("B", 27510, 27520));
        let b = Server {
            folder: format!("{}-b", a.folder),
            ..b
        };
        std::fs::create_dir_all(b.win64()).unwrap();
        std::fs::write(b.server_exe(), "").unwrap();
        assert!(!clash(&a, &b));
        let found = issues(
            &Config {
                servers: vec![a, b.clone()],
                ..Config::default()
            },
            &[],
        );
        assert!(
            !found.iter().any(|i| i.text.contains("port")),
            "{:?}",
            found.iter().map(|i| &i.text).collect::<Vec<_>>()
        );
        std::fs::remove_dir_all(root).unwrap();
        std::fs::remove_dir_all(&b.folder).unwrap();
    }

    #[test]
    fn a_game_port_on_another_servers_console_port_doesnt_clash() {
        // The game port is UDP and the console TCP, so one number can serve both.
        let a = Server {
            port: 27510,
            rcon_port: 27520,
            ..Server::default()
        };
        let b = Server {
            port: 27509,
            rcon_port: 27510,
            ..Server::default()
        };
        assert!(!clash(&a, &b));
        assert!(ports(&a).contains(&(false, 27510)) && ports(&b).contains(&(true, 27510)));
    }

    #[test]
    fn the_data_port_clashes_with_game_console_and_data_ports_of_any_server() {
        let a = Server {
            port: 7777,
            rcon_port: 27020,
            udp_port: Some(27015),
            ..Server::default()
        };
        let other = |port, rcon, udp| Server {
            port,
            rcon_port: rcon,
            udp_port: udp,
            ..Server::default()
        };
        assert!(clash(&a, &other(7779, 27021, Some(27015))), "same data port");
        assert!(!clash(&a, &other(7779, 27015, None)), "their console is TCP, my data port is UDP");
        assert!(clash(&a, &other(27015, 27021, None)), "their game port");
        assert!(!clash(&a, &other(27014, 27021, None)), "the port above their game port is free");
        assert!(!clash(&a, &other(7779, 27021, Some(7778))), "my game port's neighbour is free");
        assert!(clash(&a, &other(7779, 27021, Some(7777))), "my game port");
        assert!(!clash(&a, &other(7779, 27021, Some(27016))));
        assert!(!clash(&a, &other(7779, 27021, None)));
    }

    #[test]
    fn ports_and_addresses_set_in_the_launch_options_are_the_ones_checked() {
        let a = Server {
            port: 7777,
            rcon_port: 27020,
            ..Server::default()
        };
        let b = Server {
            port: 7790,
            rcon_port: 27030,
            ..Server::default()
        };
        let custom = |args: &str| Server {
            extra_args: args.into(),
            ..a.clone()
        };
        assert!(clash(&custom("?Port=7790"), &b), "a custom game port on theirs");
        assert!(!clash(&custom("?Port=7791"), &b), "a custom game port next to theirs");
        assert!(!clash(&custom("?Port=7795"), &b));
        let on = |s: &Server, ip: &str| Server {
            multihome_ip: ip.into(),
            ..s.clone()
        };
        assert!(
            !clash(&custom("-MultiHome=10.0.0.2"), &on(&a, "10.0.0.1")),
            "separate adapters, one set in the launch options"
        );
        assert!(clash(&custom("-UDPSocketPort=7790"), &b), "a custom data port on their game port");
        assert!(
            !clash(&custom("-UDPSocketPort=7791"), &b),
            "a custom data port on the port above their game port"
        );
        assert!(clash(&custom("?RCONPort=27030"), &b), "a custom console port on theirs");
        assert!(
            clash(&custom("?MaxPlayers=10?RCONPort=27030"), &b),
            "chained after another map option"
        );
        // Start probes the same list: a program on the game port is seen, and one on the port above isn't probed.
        let held = std::net::UdpSocket::bind("0.0.0.0:0").unwrap();
        let taken = held.local_addr().unwrap().port();
        let (ip, ports) = binds(&Server {
            port: taken,
            rcon_enabled: false,
            ..a.clone()
        });
        assert!(ports.iter().any(|(tcp, port)| crate::net::in_use(&ip, *tcp, *port) == Ok(true)));
        let (_, below) = binds(&Server {
            port: taken - 1,
            rcon_enabled: false,
            ..a.clone()
        });
        assert!(!below.contains(&(false, taken)), "{below:?}");
    }

    #[test]
    fn a_console_switched_on_in_the_launch_options_is_checked() {
        let a = Server {
            port: 7777,
            rcon_port: 27030,
            rcon_enabled: false,
            extra_args: "?RCONEnabled=True".into(),
            ..Server::default()
        };
        let b = Server {
            port: 7790,
            rcon_port: 27030,
            ..Server::default()
        };
        assert!(clash(&a, &b));
        assert!(
            !clash(
                &Server {
                    extra_args: String::new(),
                    ..a.clone()
                },
                &b
            ),
            "off without it"
        );
    }

    #[test]
    fn every_address_overlaps_each_single_address() {
        let a = Server {
            port: 7777,
            rcon_port: 27020,
            ..Server::default()
        };
        let on = |ip: &str, args: &str| Server {
            multihome_ip: ip.into(),
            extra_args: args.into(),
            ..a.clone()
        };
        assert!(clash(&on("0.0.0.0", ""), &on("10.0.0.1", "")));
        assert!(clash(&on("", "-MultiHome=0.0.0.0"), &on("10.0.0.1", "")));
        assert!(!clash(&on("10.0.0.2", ""), &on("10.0.0.1", "")));
    }

    #[test]
    fn fix_ports_is_not_offered_when_the_launch_options_set_the_port() {
        let root = std::env::temp_dir().join(format!("hub-option-port-{}", std::process::id()));
        let s = Server {
            name: "Custom".into(),
            folder: root.to_string_lossy().into_owned(),
            port: 7777,
            extra_args: "?Port=7790".into(),
            ..Server::default()
        };
        std::fs::create_dir_all(s.win64()).unwrap();
        std::fs::write(s.server_exe(), "").unwrap();
        let other = Server {
            port: 7790,
            rcon_port: 27030,
            ..Server::default()
        };
        let found = issues(
            &Config {
                servers: vec![s.clone(), other],
                ..Config::default()
            },
            &[],
        );
        let clash = found
            .iter()
            .find(|i| i.text.starts_with("Custom shares a port"))
            .expect("the clash is reported");
        assert_eq!(clash.fix, None, "new profile ports wouldn't change the port the launch options set");
        assert!(clash.text.contains("?Port"), "{}", clash.text);
        let plain = Server {
            extra_args: String::new(),
            port: 7790,
            endpoint: "plain".into(),
            ..s
        };
        let found = issues(
            &Config {
                servers: vec![
                    plain,
                    Server {
                        port: 7790,
                        rcon_port: 27030,
                        ..Server::default()
                    },
                ],
                ..Config::default()
            },
            &[],
        );
        assert!(
            found.iter().any(|i| i.fix == Some(Fix::NewPorts("plain".into()))),
            "a clash from the profile's own ports keeps its fix"
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn only_enabled_console_ports_and_the_same_protocol_and_address_clash() {
        let a = Server {
            port: 7777,
            rcon_port: 27020,
            ..Server::default()
        };
        let other = |rcon, enabled: bool, ip: &str| Server {
            port: 7790,
            rcon_port: rcon,
            rcon_enabled: enabled,
            multihome_ip: ip.into(),
            ..Server::default()
        };
        assert!(clash(&a, &other(27020, true, "")), "same console port");
        assert!(!clash(&a, &other(27020, false, "")), "their console is off");
        assert!(
            !clash(
                &Server {
                    rcon_enabled: false,
                    ..a.clone()
                },
                &other(27020, true, "")
            ),
            "my console is off"
        );
        let a_udp = Server {
            udp_port: Some(27020),
            ..other(1, true, "")
        };
        assert!(!clash(&a, &a_udp), "TCP console and UDP data port");
        let on = |ip: &str| Server {
            multihome_ip: ip.into(),
            ..a.clone()
        };
        assert!(!clash(&on("10.0.0.1"), &on("10.0.0.2")), "different addresses");
        assert!(clash(&on("10.0.0.1"), &on("10.0.0.1")));
        assert!(clash(&on("10.0.0.1"), &on("")), "a blank address is every address");
    }

    #[test]
    fn a_console_port_on_the_apps_own_pages_is_reported() {
        let (server, root) = installed();
        let config = |rcon_port, rcon_enabled| Config {
            web_port: 8766,
            dynamic_port: 8765,
            web_enabled: true,
            web_password: "a long enough password".into(),
            servers: vec![Server {
                rcon_port,
                rcon_enabled,
                ..server.clone()
            }],
            ..Config::default()
        };
        let found = |c: &Config| issues(c, &[]).into_iter().find(|i| i.text.contains("console port"));
        let live = found(&config(8765, true)).expect("the live settings port is reported");
        assert!(
            live.text.contains("live settings") && live.fix == Some(Fix::NewPorts(server.endpoint.clone())),
            "{}",
            live.text
        );
        let web = found(&config(8766, true)).expect("the web page port is reported");
        assert!(web.text.contains("web page"), "{}", web.text);
        assert!(found(&config(8766, false)).is_none(), "a console that's off binds nothing");
        assert!(found(&config(27020, true)).is_none());
        assert!(
            found(&Config {
                web_enabled: false,
                ..config(8766, true)
            })
            .is_none(),
            "the web page is off, so nothing listens there"
        );
        // Set in the launch options, so new profile ports wouldn't help.
        let custom = Config {
            servers: vec![Server {
                extra_args: "?RCONPort=8765".into(),
                ..server.clone()
            }],
            ..config(27020, true)
        };
        let issue = found(&custom).expect("a console port from the launch options is checked");
        assert!(issue.fix.is_none() && issue.text.contains("?RCONPort"), "{}", issue.text);
        // A console on an address of its own is reached there, beside pages on 127.0.0.1 alone.
        let own_address = |rcon_port, web_lan| Config {
            web_lan,
            servers: vec![Server {
                rcon_port,
                multihome_ip: "10.0.0.5".into(),
                ..server.clone()
            }],
            ..config(rcon_port, true)
        };
        assert!(
            found(&own_address(8765, false)).is_none(),
            "the live settings page is on 127.0.0.1 only"
        );
        assert!(
            found(&own_address(8766, false)).is_none(),
            "so is the web page, while other devices can't connect"
        );
        assert!(
            found(&own_address(8766, true)).is_some_and(|i| i.text.contains("web page")),
            "but not once it listens on every address"
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn mod04_pri408_custom_options_the_app_cannot_follow_are_reported() {
        let (server, root) = installed();
        let told = |extra: &str, words: &str| {
            issues(
                &Config {
                    servers: vec![Server {
                        extra_args: extra.into(),
                        ..server.clone()
                    }],
                    ..Config::default()
                },
                &[],
            )
            .iter()
            .any(|i| i.text.contains(words))
        };
        for bad in ["?Port=77777", "?Port=abc", "-port=", "?RCONPort=0", "-UDPSocketPort=x"] {
            assert!(told(bad, "isn't a port"), "{bad}");
        }
        for good in ["?Port=7790", "-UDPSocketPort=27016", "?RCONEnabled=True -MultiHome=10.0.0.1"] {
            assert!(!told(good, "isn't a port"), "{good}");
        }
        assert!(told("ServerPVE=True", "command line: ServerPVE."));
        assert!(!told("-NoDinos ?ServerPVE=True", "command line"));
        for bad in ["?AltSaveDirectoryName=..\\Shared", "?ServerPVE=True?altsavedirectoryname=a/../b"] {
            assert!(told(bad, "save folder") && !told(bad, "map name"), "{bad}");
        }
        // One below another is followed, as the game does (seen live).
        for good in ["?AltSaveDirectoryName=MyMap", "?AltSaveDirectoryName=a/b"] {
            assert!(!told(good, "save folder"), "{good}");
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_data_port_on_the_servers_own_ports_is_reported() {
        let (mut server, root) = installed();
        server.udp_port = Some(server.port);
        let config = Config {
            servers: vec![server],
            ..Config::default()
        };
        assert!(issues(&config, &[])
            .iter()
            .any(|i| i.text.contains("data port") && i.fix == Some(Fix::NewPorts(config.servers[0].endpoint.clone()))));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn data_port_diagnostics_follow_effective_overrides_and_name_the_source() {
        let (mut server, root) = installed();
        server.port = 7777;
        server.udp_port = Some(7777);
        server.extra_args = "-UDPSocketPort=7990".into();
        let mut config = Config {
            servers: vec![server],
            ..Config::default()
        };
        assert!(!issues(&config, &[]).iter().any(|i| i.text.contains("data port")));
        config.servers[0].udp_port = None;
        config.servers[0].extra_args = "-port=7990 ?Port=7995 -UDPSocketPort=7991".into();
        assert!(
            !issues(&config, &[]).iter().any(|i| i.text.contains("data port")),
            "the port above the game port is free"
        );
        config.servers[0].extra_args = "-port=7990 ?Port=7995 -UDPSocketPort=7990".into();
        let found = issues(&config, &[]);
        let issue = found.iter().find(|i| i.text.contains("data port 7990")).unwrap();
        assert!(issue.text.contains("-port") && issue.text.contains("-UDPSocketPort"));
        assert!(!issue.text.contains("?Port"));
        assert_eq!(issue.fix, None);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_blank_password_warning_follows_the_console_the_launch_options_set() {
        let (mut server, root) = installed();
        server.rcon_password.clear();
        let warned = |s: &Server| {
            issues(
                &Config {
                    servers: vec![s.clone()],
                    ..Config::default()
                },
                &[],
            )
            .iter()
            .any(|i| i.fix == Some(Fix::NewPassword(s.endpoint.clone())))
        };
        assert!(
            warned(&Server {
                rcon_enabled: false,
                extra_args: "?RCONEnabled=True".into(),
                ..server.clone()
            }),
            "switched on in the launch options"
        );
        assert!(
            !warned(&Server {
                rcon_enabled: true,
                extra_args: "?RCONEnabled=False".into(),
                ..server
            }),
            "switched off in the launch options"
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_blank_password_and_clashing_ports_are_reported() {
        let (mut server, root) = installed();
        server.rcon_password.clear();
        let config = Config {
            servers: vec![
                Server {
                    endpoint: "a".into(),
                    ..server.clone()
                },
                Server {
                    endpoint: "b".into(),
                    ..server
                },
            ],
            ..Config::default()
        };
        let found = issues(&config, &[]);
        assert!(found.iter().any(|i| i.fix == Some(Fix::NewPassword("a".into()))));
        assert!(found.iter().any(|i| i.fix == Some(Fix::NewPorts("b".into()))));
        assert!(found.iter().any(|i| i.text.contains("same session name")));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn cached_sup21_port_issues_are_as_working_each_pair_out_afresh_would_give() {
        let (server, root) = installed();
        let with = |name: &str, port, rcon_port, extra: &str| Server {
            name: name.into(),
            session_name: name.into(),
            port,
            rcon_port,
            extra_args: extra.into(),
            ..server.clone()
        };
        let servers = vec![
            with("A", 7777, 27020, ""),
            with("B", 7779, 27021, ""),
            with("C", 7781, 27022, "?Port=7777"),
            with("D", 7783, 27021, "-MultiHome=10.0.0.2"),
            with("E", 7785, 27023, "?RCONPort=27020"),
            with("F", 7787, 27024, "?RCONEnabled=False"),
            Server {
                rcon_password: String::new(),
                ..with("G", 7789, 27025, "")
            },
            Server {
                rcon_password: String::new(),
                ..with("H", 7791, 27026, "?RCONEnabled=False")
            },
        ];
        let config = Config {
            servers,
            ..Config::default()
        };
        let mut shared = 0;
        for (i, s) in config.servers.iter().enumerate() {
            let mut out = Vec::new();
            server_issues(&config, i, s, &[], &mut out);
            let clashes = config.servers.iter().enumerate().any(|(j, other)| j != i && clash(s, other));
            assert_eq!(out.iter().any(|issue| issue.text.contains("shares a port")), clashes, "{}", s.name);
            assert_eq!(
                out.iter().any(|issue| issue.text.contains("no admin password")),
                s.rcon_password.is_empty() && launch::effective(s).rcon_enabled,
                "{}",
                s.name
            );
            shared += usize::from(clashes);
        }
        assert!((2..8).contains(&shared), "some share a port and some don't: {shared}");
        std::fs::remove_dir_all(root).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn every_drive_servers_and_backups_use_is_checked_for_space() {
        let server = |folder: &str, backups: &str| Server {
            folder: folder.into(),
            backup_dir: backups.into(),
            ..Server::default()
        };
        let config = Config {
            servers: vec![
                server("C:\\Ark\\One", "D:\\Backups"),
                server("e:/Ark/Two", "d:\\Other"),
                server("", ""),
            ],
            steamcmd_path: "F:\\steamcmd\\steamcmd.exe".into(),
            ..Config::default()
        };
        let low = |drives: &str| {
            let drives = drives.to_uppercase();
            let free = move |path: &Path| {
                Some(if drives.contains(&path.to_string_lossy().to_uppercase()[..1]) {
                    1
                } else {
                    LOW_DISK
                })
            };
            low_drives(&config, free)
        };
        assert_eq!(low("D"), ["D:"], "a full backup drive, named once");
        assert_eq!(low("E"), ["E:"], "another server's drive, however it is written");
        assert_eq!(low("F"), ["F:"], "the download's drive");
        assert!(low("X").is_empty());
    }

    #[test]
    fn one_folder_written_two_ways_is_still_shared() {
        let (server, root) = installed();
        let backups = root.join("backups");
        std::fs::create_dir_all(&backups).unwrap();
        let backups = backups.to_string_lossy();
        let (a_backups, b_backups) = if cfg!(windows) {
            (backups.to_uppercase(), format!("{}\\", backups.to_lowercase()))
        } else {
            (backups.into_owned(), format!("{}/backups/.", root.display()))
        };
        let a = Server {
            name: "A".into(),
            backup_dir: a_backups,
            ..server.clone()
        };
        let b = Server {
            name: "B".into(),
            folder: format!("{}/", server.folder.replace('\\', "/")),
            backup_dir: b_backups,
            ..server
        };
        let words = |a: &Server, b: &Server| {
            let config = Config {
                servers: vec![a.clone(), b.clone()],
                ..Config::default()
            };
            let found = issues(&config, &[]);
            let row = found.into_iter().find(|i| i.id.starts_with("shared-folder")).unwrap();
            row.text.split_once(", so ").unwrap().1.to_owned()
        };
        assert_eq!(words(&a, &b), "they'd overwrite each other's world");
        let other_map = Server {
            map: "Ragnarok_WP".into(),
            ..b.clone()
        };
        assert_eq!(
            words(&a, &other_map),
            "they use the same server settings files and only one of them can run at a time"
        );
        let found = issues(
            &Config {
                servers: vec![a, b],
                ..Config::default()
            },
            &[],
        );
        assert!(found.iter().any(|i| i.text.contains("shares its folder")), "{found:?}");
        assert!(found.iter().any(|i| i.text.contains("shares a backup folder")), "{found:?}");
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_web_page_that_cannot_open_holds_no_port() {
        let console = launch::effective(&Server {
            rcon_port: 8766,
            ..Server::default()
        });
        let config = |password: &str, web_lan| Config {
            web_enabled: true,
            web_port: 8766,
            web_password: password.into(),
            web_lan,
            ..Config::default()
        };
        assert_eq!(app_listener(&config("", false), &console), None, "no password, so nothing listens");
        assert_eq!(app_listener(&config("short", true), &console), None, "too short for other devices");
        assert_eq!(app_listener(&config("short", false), &console), Some(Page::Web));
    }

    #[test]
    fn servers_waiting_for_a_restart_are_offered_one_together() {
        let (server, root) = installed();
        let servers: Vec<Server> = ["A", "B", "C"]
            .map(|name| Server {
                name: name.into(),
                ..server.clone()
            })
            .to_vec();
        let mut live: Vec<Live> = servers
            .iter()
            .map(|s| Live {
                state: State::Running,
                applied_line: launch::arguments(s),
                applied_ini: launch::ini_stamps(s),
                ..Live::default()
            })
            .collect();
        let offered = |live: &[Live]| {
            issues(
                &Config {
                    servers: servers.clone(),
                    ..Config::default()
                },
                live,
            )
            .into_iter()
            .find(|i| matches!(i.fix, Some(Fix::RestartNeeded(_))))
        };
        live[0].applied_line.push_str(" -old");
        assert!(offered(&live).is_none(), "one has its own button");
        live[2].applied_line.push_str(" -old");
        assert!(
            offered(&live).is_some_and(|i| i.text.starts_with("2 servers")),
            "only the ones that need it are counted"
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn an_armed_one_time_switch_is_pointed_out() {
        let (server, root) = installed();
        let found = |s: Server| {
            issues(
                &Config {
                    servers: vec![s],
                    ..Config::default()
                },
                &[],
            )
            .into_iter()
            .any(|i| i.text.contains("at its next start"))
        };
        assert!(found(Server {
            clear_item_traits: true,
            ..server.clone()
        }));
        assert!(!found(server));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn drive_label_preserves_unix_root_and_normalizes_windows_drives() {
        assert_eq!(drive_label(Path::new("/")).as_deref(), Some("/"));
        assert_eq!(drive_label(Path::new("/srv/ark/island")).as_deref(), Some("/"));
        assert_eq!(drive_label(Path::new("")), None);
        #[cfg(windows)]
        {
            assert_eq!(drive_label(Path::new(r"c:\Games\Ark")).as_deref(), Some("C:"));
            assert_eq!(drive_label(Path::new(r"\\?\C:\Games\Ark")).as_deref(), Some("C:"));
            assert_eq!(drive_label(Path::new("d:/Servers/Island")).as_deref(), Some("D:"));
        }
        let config = Config {
            servers: vec![Server {
                folder: "/srv/ark/island".into(),
                ..Server::default()
            }],
            ..Config::default()
        };
        let low = low_drives(&config, |path| (path == Path::new("/srv/ark/island")).then_some(LOW_DISK - 1));
        assert_eq!(low, vec!["/"]);
    }
}
