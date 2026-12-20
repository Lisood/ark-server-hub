//! Smart checks: common mistakes spotted before they cause trouble, each with a one-click fix.
use crate::config::{Config, Server};
use crate::engine::{same_folder, Live, State};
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
        }
    }

    pub(crate) fn permission(&self) -> Option<Permission> {
        match self {
            // The plan's host set covers SteamCMD; the legacy tools never installed ("Install it in the app first").
            Self::SetupSteamCmd | Self::Install(_) => Some(Permission::Host),
            Self::NewPassword(_) => Some(Permission::ConfigureCredentials),
            Self::NewPorts(_) => Some(Permission::Configure),
            Self::Update(_) | Self::Restart(_) | Self::RestartNeeded(_) => Some(Permission::Operate),
            Self::GetRuntime => None,
        }
    }

    pub(crate) fn endpoint(&self) -> Option<&str> {
        match self {
            Self::Install(endpoint)
            | Self::NewPassword(endpoint)
            | Self::NewPorts(endpoint)
            | Self::Update(endpoint)
            | Self::Restart(endpoint) => Some(endpoint),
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
        Self {
            state: live.state,
            active_binds: live.active_binds().cloned(),
            applied_line: live.applied_line.clone(),
            applied_ini: live.applied_ini,
            newest_backup: live.newest_backup,
            uptime,
            update_available: live.update_available,
        }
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
        out.push(Issue {
            peers: sharing,
            ..problem(
                "shared-folder",
                format!("{name} shares its folder with another server, so they'd overwrite each other's world"),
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
    if live.is_some_and(|l| l.update_available) {
        out.push(advice(
            "update",
            format!("An update is available for {name}"),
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
    if config.check_duplicate_sessions {
        duplicate_sessions(&config.servers, &mut out);
    }
    for drive in low_drives(config, process::disk_free) {
        out.push(advice(
            format!("low-drive:{}", id_part(&drive)),
            format!("Drive {drive} has under 20 GB free, which can stop updates and backups"),
            None,
        ));
    }
    out.sort_by_key(|i| i.level != Level::Problem);
    out
}

#[cfg(test)]
mod tests {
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
