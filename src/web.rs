//! Optional web page and remote control API. Off until credentials are configured.
use crate::backup;
use crate::config::{held_key, usable_access, ApiKey, Server, CONTROL};
use crate::engine::{lock, After, BackupKind, Engine, Killed, Live, Outcome, State, TrackedWrite, LIST_MOVED, NO_PROCESS};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::{IpAddr, TcpListener, TcpStream};
use std::sync::{mpsc, Arc, LazyLock, Mutex};
use std::thread;
use std::time::{Duration, Instant};

pub(crate) mod breeding;
pub(crate) mod calendar;
pub(crate) mod recovery;
mod server_tools;

const MAX_HEADER_LINES: usize = 64;
const MAX_REQUEST: u64 = 64 * 1024;
const MAX_CONNECTIONS: usize = 32;
/// One address can hold this many of the connections, so it can't take them all.
const MAX_PER_CLIENT: usize = 8;
/// The host routes have their own pool, so they and the old routes and page cannot starve each other.
const MAX_HOST_CONNECTIONS: usize = 32;
const MAX_HOST_PER_CLIENT: usize = 8;
/// A kept-open host route connection waits this long for its next request,
const HOST_KEEP_ALIVE_IDLE: Duration = Duration::from_secs(10);
/// and serves at most this many requests in all.
const HOST_KEEP_ALIVE_MAX_REQUESTS: usize = 64;
/// The Retry-After a client gets when its pool is full.
const POOL_RETRY_AFTER_SECS: u64 = 5;
const CONFLICT: &str = "409 Conflict";
const NOT_FOUND: &str = "404 Not Found";
const BAD_REQUEST: &str = "400 Bad Request";
const FAILED: &str = "500 Internal Server Error";
const UNAVAILABLE: &str = "503 Service Unavailable";
const WRONG_METHOD: &str = "405 Method Not Allowed";
/// Reply statuses for work that goes on after the reply, including a save awaiting confirmation.
/// v2: permanent server ids instead of positions, and started/queued/completed replies instead of
/// v1's blanket "accepted". The paths are unchanged, so tools reach the same addresses.
pub(crate) const API_VERSION: &str = "v2";
const STARTED: &str = "started";
const QUEUED: &str = "queued";
const REQUESTED: &str = "requested";

fn pending_status(status: &str) -> bool {
    matches!(status, STARTED | QUEUED | REQUESTED)
}

/// The `saveworld`, `fullbackup`, and `destroy` actions match ASA Dedicated Manager.
pub(crate) const SERVER_ACTIONS: [&str; 10] = [
    "start",
    "stop",
    "restart",
    "update",
    "kill",
    "rcon",
    "saveworld",
    "fullbackup",
    "destroy",
    "cancel",
];
/// What `GET /api/v1/help` lists.
const HELP: &[(&str, &str, &str)] = &[
    ("GET", "/api/v1/help", "List what this API offers"),
    ("GET", "/api/v1/status", "See API version, network status, the configured restartCountdownMinutes and the effective manualCountdownMinutes for the web page, including rounding and disabled countdowns"),
    ("GET", "/api/v1/servers", "List the servers with their state, players, installed and latest build. Each id is permanent and stays with its server when others are removed; positions are never ids"),
    ("GET", "/api/v1/servers/{id}", "Describe one server, with its installed build, the latest build and whether an update is available. {id} is the id from the list, exactly; folder names and positions are not accepted"),
    ("GET", "/api/v1/servers/{id}/backups", "List a server's backups"),
    ("POST", "/api/v1/servers/{id}/backups/{file}/test", "Test a local backup without restoring it. Repeat with ?job= and the returned job ID to read progress."),
    ("GET", "/api/v1/servers/{id}/breeding", "Preview breeding times using the server's rates or hypothetical hatch, growth, interval and amount values."),
    ("GET", "/api/v1/servers/{id}/calendar", "Review upcoming events and public guide data on the host clock."),
    ("GET", "/api/v1/servers/{id}/startup", "Review startup changes, resolved mod order and the optional empty-list hold."),
    ("POST", "/api/v1/servers/{id}/backups/{file}/restore", "Restore this server's world while stopped. For another server's or a legacy backup, explicitly send {\"allowOtherServer\":true}."),
    ("POST", "/api/v1/servers/{id}/start", "Start a server"),
    ("POST", "/api/v1/servers/{id}/stop", "Stop a server. Optional minutes and reason. Set confirmManualCountdown to true to require minutes to match the current manualCountdownMinutes"),
    ("POST", "/api/v1/servers/{id}/restart", "Restart a server. Optional minutes and reason. Set confirmManualCountdown to true to require minutes to match the current manualCountdownMinutes"),
    ("POST", "/api/v1/servers/{id}/update", "Update the server. Set requireStopped to true to prevent a restart. A running one warns players for minutes (its update warning when absent), saves, stops, updates and starts again, and so do the other running servers on its install, named in alsoRestarting. Cancel on any of them during the countdown calls it off for all"),
    ("POST", "/api/v1/servers/{id}/cancel", "Call off a shutdown countdown that is under way (the server's countdownSeconds shows how long is left)"),
    ("POST", "/api/v1/servers/{id}/{rcon|saveworld|fullbackup|destroy|kill}", "Send a command, request a world save, back up, destroy wild dinos, or force a stop. Started, queued, or requested replies use 202 with accepted true. A requested save is not confirmed on disk yet: lastWorldSave in the server's details gets confirmedAt or failedAt. Completed replies use 200. Console responses report responseComplete separately from the action status"),
    ("POST", "/api/v1/servers/{id}/players/{player}/kick", "Kick an online player"),
    ("POST", "/api/v1/servers/{id}/players/{player}/ban", "Ban a player"),
    ("POST", "/api/v1/servers/{id}/players/{player}/unban", "Lift a player's ban"),
    ("GET", "/api/v1/servers/{id}/players", "List online players and their IDs"),
    ("POST", "/api/v1/servers/{id}/chat", "Send chat with {\"text\":\"message\"}"),
    ("POST", "/api/v1/servers/{id}/broadcast", "Broadcast {\"text\":\"message\"}"),
    ("GET", "/api/v1/servers/{id}/bans", "List banned player IDs"),
    ("GET", "/api/v1/servers/{id}/whitelist", "List whitelisted player IDs"),
    ("POST", "/api/v1/servers/{id}/whitelist", "Edit the whitelist with add and remove arrays of player IDs"),
    ("GET", "/api/v1/servers/{id}/mods", "List configured mods"),
    ("POST", "/api/v1/servers/{id}/mods", "Add an array of mod IDs, remove one ID, or set a mod's disabled flag. Send force: true to override the running lock"),
    ("GET", "/api/v1/servers/{id}/settings?file=game|gus", "Read redacted game settings"),
    ("POST", "/api/v1/servers/{id}/settings", "Set one INI key with file (game or gus), section, key and value. Send force: true to override the running lock"),
    ("GET", "/api/v1/servers/{id}/schedule", "Read the editable schedule fields"),
    ("POST", "/api/v1/servers/{id}/schedule", "Update selected editable schedule fields in the fields object"),
    ("GET", "/api/v1/servers/{id}/checks", "List checks that apply to this server"),
    ("GET", "/api/v1/servers/{id}/history", "Players, CPU (percent of all cores) and memory (bytes) over range=1h, 24h (the default), 7d or 30d, sampled once a minute while running, as at most 301 points holding each stretch's highest values. Times are Unix seconds"),
    ("POST", "/api/v1/servers/{id}/wipe", "Back up and wipe a stopped server. Set confirm to the server ID"),
];
const MAX_MINUTES: u64 = 120;
/// A key's last use is only written down when it is this much newer, so a busy tool doesn't keep rewriting the settings.
const KEY_USE_GAP: i64 = 60;
/// The answer to a key set to Watch only that asks for the host API, which it never reaches.
const WATCH_ONLY_HOST_REFUSAL: &str = "{\"error\":\"watch_only\",\"message\":\"This key is set to Watch only, which can read this Hub's servers but not use its host API. Connecting another Hub to this one needs a key set to Control in App settings, Web page, Access keys.\",\"fields\":[]}";
/// The answer to a key set to Watch only that asks to change something, in the shape both API surfaces use.
const WATCH_ONLY_REFUSAL: &str = "{\"error\":\"watch_only\",\"message\":\"This key is set to Watch only, so it can read but not change anything. Set it to Control in App settings, Web page, Access keys.\",\"fields\":[]}";
/// Past this a restore carries on and the reply says it was accepted, which frees the connection.
const RESTORE_WAIT: Duration = Duration::from_secs(120);
/// Typing or dragging a port passes through others, which shouldn't each be opened.
const PORT_SETTLE: Duration = Duration::from_secs(2);
const REQUEST_LIMIT: Duration = Duration::from_secs(10);
const BIND_RETRY: Duration = Duration::from_secs(30);
/// How often an open page checks its certificate is in date and names this PC's addresses.
const CERTIFICATE_CHECK: Duration = Duration::from_secs(5 * 60);
const MAX_FAILURES: u32 = 5;
const LOCKOUT: Duration = Duration::from_secs(5 * 60);
/// Anyone on the network can try passwords, so one that is accepted from there has to be a long one.
pub const MIN_LAN_PASSWORD: usize = 12;
/// Far longer than anyone types, and far inside the request size limit, so a password always fits.
const MAX_PASSWORD: usize = 1024;
// Fold the dashboard modules into the single script covered by the existing CSP hash.
static PAGE: LazyLock<String> = LazyLock::new(|| {
    include_str!("../assets/web.html").replace(
        "/* HUB_OPERATIONS */",
        concat!(
            include_str!("../assets/operations.js"),
            "\n",
            include_str!("../assets/breeding.js"),
            "\n",
            include_str!("../assets/calendar.js"),
            "\n",
            include_str!("../assets/recovery.js")
        ),
    )
});

/// Why the web page couldn't log in with this password, if it can't. The page sends it in a header,
/// and a browser only puts printable ASCII there and drops spaces at either end, so anything else
/// never arrives as typed. Remote tools that send UTF-8 still can. The page checks the same rule.
pub fn unsendable_password(password: &str) -> Option<&'static str> {
    if password.len() > MAX_PASSWORD {
        Some("That password is too long to send. Use at most 1024 characters.")
    } else if password.chars().any(|c| !(' '..='~').contains(&c)) {
        Some("A browser can only send English letters, digits, spaces and keyboard symbols, so the web page can't log in with this password. Remote tools still can.")
    } else if password.trim() != password {
        Some("A browser drops spaces at the start and end of a password, so the web page can't log in with this one. Remove them.")
    } else {
        None
    }
}

/// Compares two secrets without leaking their contents or length through timing.
pub(crate) fn same(a: &[u8], b: &[u8]) -> bool {
    static KEY: std::sync::OnceLock<ring::hmac::Key> = std::sync::OnceLock::new();
    let key = KEY.get_or_init(|| {
        let mut bytes = [0u8; 32];
        ring::rand::SecureRandom::fill(&ring::rand::SystemRandom::new(), &mut bytes)
            .expect("system RNG unavailable for constant-time comparison");
        ring::hmac::Key::new(ring::hmac::HMAC_SHA256, &bytes)
    });
    let tag_a = ring::hmac::sign(key, a);
    ring::hmac::verify(key, b, tag_a.as_ref()).is_ok()
}

/// Counts open connections, in all and per client address.
pub(crate) struct Slots {
    limit: usize,
    per_client: usize,
    open: Mutex<(usize, HashMap<IpAddr, usize>)>,
}

/// One taken connection slot, handed back when this is dropped, even if the thread panics.
pub(crate) struct Slot {
    slots: Arc<Slots>,
    address: IpAddr,
}

impl Slots {
    pub(crate) fn new(limit: usize, per_client: usize) -> Arc<Self> {
        Arc::new(Self {
            limit,
            per_client,
            open: Mutex::new((0, HashMap::new())),
        })
    }

    /// A slot for this address, or `None` when the server or this address is full.
    pub(crate) fn take(self: &Arc<Self>, address: IpAddr) -> Option<Slot> {
        let mut open = lock(&self.open);
        if open.0 >= self.limit || open.1.get(&address).is_some_and(|n| *n >= self.per_client) {
            return None;
        }
        open.0 += 1;
        *open.1.entry(address).or_insert(0) += 1;
        Some(Slot {
            slots: self.clone(),
            address,
        })
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        let mut open = lock(&self.slots.open);
        open.0 = open.0.saturating_sub(1);
        if let Some(n) = open.1.get_mut(&self.address) {
            *n -= 1;
            if *n == 0 {
                open.1.remove(&self.address);
            }
        }
    }
}

/// Where an open connection is counted: in `handshake` until its first request is read (a TLS handshake
/// included), then in `legacy` for the page and `/api/v1`, or `host` for the host routes.
#[derive(Clone)]
struct ConnectionPools {
    handshake: Arc<Slots>,
    legacy: Arc<Slots>,
    host: Arc<Slots>,
}

impl ConnectionPools {
    fn new() -> Self {
        Self::with_limits((MAX_CONNECTIONS, MAX_PER_CLIENT), (MAX_HOST_CONNECTIONS, MAX_HOST_PER_CLIENT))
    }

    fn with_limits(legacy: (usize, usize), host: (usize, usize)) -> Self {
        Self {
            handshake: Slots::new(legacy.0 + host.0, legacy.1 + host.1),
            legacy: Slots::new(legacy.0, legacy.1),
            host: Slots::new(host.0, host.1),
        }
    }
}

/// What an address has sent lately: each wrong password, and when a right one last came.
#[derive(Default)]
struct Tries {
    wrong: Vec<Instant>,
    right: Option<Instant>,
}

static FAILURES: LazyLock<Mutex<HashMap<IpAddr, Tries>>> = LazyLock::new(|| Mutex::new(HashMap::new()));
const MAX_TRACKED_CLIENTS: usize = 4096;

fn normalize_ip(address: IpAddr) -> IpAddr {
    match address {
        IpAddr::V6(v6) => v6.to_ipv4_mapped().map_or(IpAddr::V6(v6), IpAddr::V4),
        v4 => v4,
    }
}

fn evict_one_failure(all: &mut HashMap<IpAddr, Tries>) {
    let last_activity = |tries: &Tries| tries.wrong.last().copied().into_iter().chain(tries.right).max();
    let victim = all
        .iter()
        .min_by_key(|(_, tries)| (tries.wrong.len() >= MAX_FAILURES as usize, last_activity(tries)))
        .map(|(ip, _)| *ip);
    if let Some(ip) = victim {
        all.remove(&ip);
    }
}

/// Each wrong password counts for `LOCKOUT` from when it was sent, and is then forgotten.
fn forget_old(tries: &mut HashMap<IpAddr, Tries>, now: Instant) {
    let recent = |at: &Instant| now.saturating_duration_since(*at) < LOCKOUT;
    tries.retain(|_, tries| {
        tries.wrong.retain(recent);
        tries.right = tries.right.filter(recent);
        !tries.wrong.is_empty() || tries.right.is_some()
    });
}

fn locked_out(address: IpAddr) -> bool {
    let mut tries = lock(&FAILURES);
    forget_old(&mut tries, Instant::now());
    tries.get(&address).is_some_and(|tries| tries.wrong.len() >= MAX_FAILURES as usize)
}

/// The address connections, lockouts and wrong guesses are counted under. Every loopback address is one
/// client, as any local process can bind its socket to any 127.x.y.z and would otherwise get a new allowance each time.
fn client_key(address: IpAddr) -> IpAddr {
    let address = normalize_ip(address);
    if address.is_loopback() {
        IpAddr::from([127, 0, 0, 1])
    } else {
        address
    }
}

/// Checks a login while holding the failure list, so parallel guesses are counted one at a time and
/// can't all pass the lockout together. None when the address is locked out; otherwise whether `valid`
/// passed. A login that works clears the address's wrong guesses, but not one that was getting in all along: a
/// dashboard that polls would clear them for whoever guesses beside it. Only a request that sent credentials
/// counts as a guess.
fn try_login(address: IpAddr, sent_credentials: bool, valid: impl FnOnce() -> bool) -> Option<bool> {
    try_login_with_operator(address, sent_credentials, false, false, valid)
}

fn try_login_with_operator(
    address: IpAddr,
    sent_credentials: bool,
    operator_attempt: bool,
    operator_valid: bool,
    valid: impl FnOnce() -> bool,
) -> Option<bool> {
    let now = Instant::now();
    let mut all = lock(&FAILURES);
    forget_old(&mut all, now);
    if all.get(&address).is_some_and(|tries| tries.wrong.len() >= MAX_FAILURES as usize) {
        if operator_valid {
            return Some(true);
        }
        if operator_attempt {
            // Keep memory bounded while a locked-out address continues to guess.
            let wrong = &mut all.get_mut(&address).unwrap().wrong;
            wrong.remove(0);
            wrong.push(now);
        }
        return None;
    }
    let valid = operator_valid || valid();
    if valid || sent_credentials {
        if all.len() >= MAX_TRACKED_CLIENTS && !all.contains_key(&address) {
            evict_one_failure(&mut all);
        }
        let tries = all.entry(address).or_default();
        if !valid {
            tries.wrong.push(now);
        } else if tries.right.replace(now).is_none() {
            tries.wrong.clear();
        }
    }
    Some(valid)
}

/// One time limit for a whole request, so a client can't hold a slot by sending a byte at a time.
/// A reply gets the same limit again from its first byte, as the work between (a restore) can take
/// longer than the request did; a client that reads slowly can't hold the slot past it either.
struct Deadline {
    stream: TcpStream,
    ends: Instant,
    limit: Duration,
    responding: bool,
    /// The response gets a fresh budget; TLS writes while reading use the request budget.
    writes_end: Option<Instant>,
}

impl Deadline {
    /// Takes the socket itself: a copy (`try_clone`) is handed on to every program started while it is open, and the
    /// connection then lasts as long as that program.
    fn new(stream: TcpStream, limit: Duration) -> Self {
        Self {
            stream,
            ends: Instant::now() + limit,
            limit,
            responding: false,
            writes_end: None,
        }
    }

    fn start_response(&mut self, request: std::io::Result<Request>) -> std::io::Result<Request> {
        self.responding = true;
        if request.is_ok() && Instant::now() >= self.ends {
            return Err(std::io::ErrorKind::TimedOut.into());
        }
        request
    }

    /// Starts a fresh bounded budget for the next keep-alive request on this connection.
    fn reset(&mut self, read_limit: Duration) {
        self.ends = Instant::now() + read_limit;
        self.responding = false;
        self.writes_end = None;
    }

    /// Sets the socket to wait no longer than the time that is left.
    fn wait_left(&self) -> std::io::Result<()> {
        let left = self.ends.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(std::io::ErrorKind::TimedOut.into());
        }
        self.stream.set_read_timeout(Some(left))
    }

    /// Looks at what the client sent first without taking it.
    fn peek(&self, buffer: &mut [u8]) -> std::io::Result<usize> {
        self.wait_left()?;
        self.stream.peek(buffer)
    }
}

impl Read for Deadline {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        self.wait_left()?;
        self.stream.read(buffer)
    }
}

impl Write for Deadline {
    fn write(&mut self, buffer: &[u8]) -> std::io::Result<usize> {
        let limit = self.limit;
        let ends = if self.responding {
            *self.writes_end.get_or_insert_with(|| Instant::now() + limit)
        } else {
            self.ends
        };
        let left = ends.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(std::io::ErrorKind::TimedOut.into());
        }
        self.stream.set_write_timeout(Some(left))?;
        self.stream.write(buffer)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.stream.flush()
    }
}

/// Decodes standard base64, returning `None` for anything malformed.
fn from_base64(text: &str) -> Option<Vec<u8>> {
    const LETTERS: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let pad = text.bytes().rev().take_while(|&b| b == b'=').count();
    if pad > 2 || (pad > 0 && !text.len().is_multiple_of(4)) {
        return None;
    }
    let body = &text[..text.len() - pad];
    if body.len() % 4 == 1 {
        return None;
    }
    let mut out = Vec::with_capacity(body.len() * 3 / 4);
    let (mut bits, mut count) = (0u32, 0);
    for byte in body.bytes() {
        let value = LETTERS.iter().position(|l| *l == byte)? as u32;
        bits = bits << 6 | value;
        count += 6;
        if count >= 8 {
            count -= 8;
            out.push((bits >> count) as u8);
            bits &= (1 << count) - 1;
        }
    }
    if bits != 0 {
        return None;
    }
    Some(out)
}

/// The active key a Bearer header carries, at the lowest level any usable row holding it has (`held_key`).
fn key_match(header: Option<&str>, keys: &[ApiKey]) -> Option<usize> {
    let token = header?.strip_prefix("Bearer ")?.trim();
    held_key(keys, |key| same(token.as_bytes(), key.key.as_bytes())).filter(|&at| usable_access(keys[at].access))
}

/// The change a signed-in request asks for, for the activity record, or None when it only reads.
fn requested_change(engine: &Engine, request: &Request, who: impl FnOnce() -> String) -> Option<crate::ipc::RemoteChange> {
    if request.method != "POST" {
        return None;
    }
    let (action, server) = if crate::host::api::host_path(&request.path) {
        let (action, id) = crate::host::api::change(&request.path)?;
        let config = engine.config();
        let server = config
            .servers
            .iter()
            .find(|s| !s.endpoint.is_empty() && Some(&s.endpoint) == id.as_ref());
        (action, server.map(|s| (s.name.clone(), s.endpoint.clone())))
    } else {
        let (parts, _) = path_parts(&request.path);
        let ["api", "v1", "servers", id, rest @ ..] = parts.as_slice() else {
            return None;
        };
        let action = match rest {
            [action] if SERVER_ACTIONS.contains(action) || server_tools::CHANGES.contains(action) => (*action).to_owned(),
            ["players", _, action @ ("kick" | "ban" | "unban")] => format!("player {action}"),
            ["backups", _, "restore"] => "backup restore".to_owned(),
            _ => return None,
        };
        (action, server_index(engine, id).map(|(_, s, _)| (s.name, s.endpoint)))
    };
    Some(crate::ipc::RemoteChange {
        who: who(),
        via: "the web",
        action,
        server,
    })
}

/// Why `what` couldn't open `port`. One in use is by far the usual reason, so it gets its own words and what to do.
fn port_failure(what: &str, port: u16, error: &std::io::Error) -> String {
    let why = if error.kind() == std::io::ErrorKind::AddrInUse {
        "another program on this PC already uses it. Choose another port, or close that program".into()
    } else {
        format!("{error}. Choose another port")
    };
    format!("{what} could not use port {port}: {why}")
}

/// Whether this header holds one of the access keys, rather than the web password.
#[cfg(not(target_os = "linux"))]
pub(crate) fn is_access_key(config: &crate::config::Config, header: &str) -> bool {
    key_match(Some(header), &config.api_keys).is_some()
}

/// Who signed in with this header, by the name the owner gave the key. Never any of the key itself.
fn caller_name(config: &crate::config::Config, header: Option<&str>) -> String {
    match key_match(header, &config.api_keys).map(|at| config.api_keys[at].description.trim()) {
        Some("") => "an access key without a name".into(),
        Some(name) => format!("access key \"{name}\""),
        None => "the web password".into(),
    }
}

/// Records when a key was last used, if it was a key that got in.
fn note_key_use(engine: &Engine, header: Option<&str>) {
    let now = chrono::Utc::now().timestamp();
    let stale = {
        let mut config = engine.config();
        let Some(i) = key_match(header, &config.api_keys) else { return };
        let key = &mut config.api_keys[i];
        let stale = now.saturating_sub(key.last_used) >= KEY_USE_GAP;
        if stale {
            key.last_used = now;
        }
        stale
    };
    if stale {
        engine.save();
    }
}

/// Accepts a named key, the web page's token, or a username and password as remote tools send them, and says what
/// the caller may do: a key its own level, the password everything (`CONTROL`).
fn authorised(header: Option<&str>, user: &str, password: &str, keys: &[ApiKey]) -> Option<u8> {
    let key = key_match(header, keys).map(|i| keys[i].access);
    let Some(header) = header.filter(|_| !password.is_empty()) else {
        return key;
    };
    if let Some(token) = header.strip_prefix("Bearer ") {
        return if same(token.trim().as_bytes(), password.as_bytes()) {
            Some(CONTROL)
        } else {
            key
        };
    }
    let encoded = header.strip_prefix("Basic ")?;
    let expected = format!("{user}:{password}");
    from_base64(encoded.trim())
        .is_some_and(|login| same(&login, expected.as_bytes()))
        .then_some(CONTROL)
}

/// Whether the settings let the web page run at all.
pub(crate) fn remote_open(config: &crate::config::Config) -> bool {
    legacy_remote_open(config) || operator_listener(config)
}

fn legacy_remote_open(config: &crate::config::Config) -> bool {
    config.web_enabled && !config.web_password.is_empty() && (!config.web_lan || config.web_password.chars().count() >= MIN_LAN_PASSWORD)
}

#[cfg(target_os = "linux")]
pub(crate) fn operator_listener(config: &crate::config::Config) -> bool {
    config.web_enabled && crate::host::api::operators::has_active(&crate::config::Config::folder())
}

#[cfg(not(target_os = "linux"))]
pub(crate) fn operator_listener(_config: &crate::config::Config) -> bool {
    false
}

/// Whether the settings allow this peer at all, whatever it sends.
fn peer_allowed(config: &crate::config::Config, peer: std::net::IpAddr) -> bool {
    remote_open(config) && (config.web_lan || normalize_ip(peer).is_loopback())
}

/// One check of everything that grants access, made from the current settings right before dispatch: what the
/// caller may do, or `None` when it may not get in.
fn permitted(config: &crate::config::Config, peer: std::net::IpAddr, header: Option<&str>) -> Option<u8> {
    if !legacy_remote_open(config) || !(config.web_lan || normalize_ip(peer).is_loopback()) {
        return None;
    }
    authorised(header, &config.web_user, &config.web_password, &config.api_keys)
}

/// The page's listening socket and the encryption it answers with. Across the network it is
/// always HTTPS; plain HTTP is only ever offered on this PC's own loopback address.
struct Listener {
    socket: TcpListener,
    tls: Option<Arc<rustls::ServerConfig>>,
    /// The certificate `tls` answers with.
    identity: Option<Arc<crate::tls::Identity>>,
    /// Which opening of the page this is, so a certificate check started for an earlier one is never applied to it.
    generation: u64,
}

impl Listener {
    fn bind(host: IpAddr, port: u16, tls: Option<Arc<rustls::ServerConfig>>) -> std::io::Result<Self> {
        static OPENED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        if tls.is_none() && !normalize_ip(host).is_loopback() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "a network address needs encryption",
            ));
        }
        let socket = TcpListener::bind((host, port))?;
        socket.set_nonblocking(true)?;
        let generation = OPENED.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        Ok(Self {
            socket,
            tls,
            identity: None,
            generation,
        })
    }

    /// Applies a finished certificate check, but only one this listener started: one begun for a
    /// listener since closed may carry a certificate made for its addresses, not this one's.
    fn refresh_from(&mut self, started_by: u64, latest: Certificate, now: i64) -> bool {
        started_by != self.generation || self.refresh(latest, now)
    }

    /// Opens the page as the settings ask: on every address with this install's certificate, or on loopback alone.
    fn open(lan: bool, encrypted: bool, port: u16) -> Result<Self, String> {
        if !encrypted {
            return Self::bind(IpAddr::from([127, 0, 0, 1]), port, None).map_err(|error| port_failure("The web page", port, &error));
        }
        // Nothing is listening yet, so waiting here holds up no connection.
        let (identity, tls) = current_certificate()
            .map_err(|error| format!("The web page couldn't set up its encryption, so it isn't open to your network: {error}"))?;
        let host = if lan { [0, 0, 0, 0] } else { [127, 0, 0, 1] };
        let mut listener = Self::bind(IpAddr::from(host), port, Some(tls)).map_err(|error| port_failure("The web page", port, &error))?;
        listener.identity = Some(identity);
        Ok(listener)
    }

    /// Swaps in a newer certificate (renewed, or made for a new address) without closing the socket;
    /// connections already open keep the one they started with. False when the one in use has run
    /// out and no other could be had, so the page should close rather than serve it.
    fn refresh(&mut self, latest: Certificate, now: i64) -> bool {
        if self.tls.is_none() {
            return true;
        }
        match latest {
            Ok((identity, _)) if self.identity.as_ref().is_some_and(|old| old.fingerprint == identity.fingerprint) => true,
            Ok((identity, tls)) => {
                self.tls = Some(tls);
                self.identity = Some(identity);
                true
            }
            Err(error) => {
                crate::engine::write_app_log("app", &format!("The web page's certificate couldn't be renewed: {error}"));
                self.identity.as_ref().is_some_and(|old| !old.expired(now))
            }
        }
    }
}

/// The page's certificate with the TLS settings made from it.
type Certificate = std::io::Result<(Arc<crate::tls::Identity>, Arc<rustls::ServerConfig>)>;

/// The certificate as it should be now. Finding this PC's names can wait on a name lookup.
fn current_certificate() -> Certificate {
    let identity = crate::tls::identity()?;
    let tls = identity.server_config().map_err(std::io::Error::other)?;
    Ok((identity, tls))
}

/// Runs a certificate check on its own thread, so the listener carries on accepting while it waits.
fn check_certificate(check: impl FnOnce() -> Certificate + Send + 'static) -> mpsc::Receiver<Certificate> {
    let (done, result) = mpsc::channel();
    thread::spawn(move || {
        let _ = done.send(check());
    });
    result
}

/// When a failed opening is tried again, for which choice of network and port, and what was last said about it.
/// A choice made after the first is also not opened until it has stood for `PORT_SETTLE`, as a port being dragged or
/// typed passes through others, which shouldn't each be opened (`settled_already` for a loop that waits itself).
#[derive(Default)]
struct BindRetry {
    at: Option<Instant>,
    chosen: (bool, u16),
    started: bool,
    changed_at: Option<Instant>,
    settled_already: bool,
    said: Option<String>,
}

impl BindRetry {
    /// Whether to try now. A different choice than the one that failed is tried once it has settled, not when the
    /// old one's wait is over; the very first choice is tried at once.
    fn due(&mut self, lan: bool, port: u16, now: Instant) -> bool {
        if !self.started || self.chosen != (lan, port) {
            let wait = self.started && !self.settled_already;
            *self = Self {
                chosen: (lan, port),
                started: true,
                changed_at: wait.then_some(now),
                settled_already: self.settled_already,
                ..Self::default()
            };
        }
        self.changed_at.is_none_or(|at| now.duration_since(at) >= PORT_SETTLE) && self.at.is_none_or(|at| now >= at)
    }

    /// Notes a failure and says whether it is news: the first for this choice, or in other words than the last.
    fn failed(&mut self, message: &str, now: Instant) -> bool {
        self.at = Some(now + BIND_RETRY);
        let news = self.said.as_deref() != Some(message);
        if news {
            self.said = Some(message.to_string());
        }
        news
    }

    fn opened(&mut self) {
        *self = Self {
            chosen: self.chosen,
            started: self.started,
            settled_already: self.settled_already,
            ..Self::default()
        };
    }
}

/// A failure toasts when it is news. After that it only keeps its place in the notifications, until the port is free or the setting changes.
fn say_bind_failure(engine: &Engine, retry: &mut BindRetry, message: String) {
    if retry.failed(&message, Instant::now()) {
        engine.toast_error(message);
    } else {
        engine.notify(None, crate::notices::Tone::Bad, &message);
    }
}

/// Someone has logged in on an address of this PC that no certificate was asked to name before.
static ADDRESS_USED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// The certificate is to name an address someone logged in on, and only then: a bare connection proves nothing,
/// and any program could make one to change the fingerprint.
fn note_address(local: std::io::Result<std::net::SocketAddr>, logged_in: bool) {
    if logged_in && local.is_ok_and(|local| crate::tls::want_address(local.ip())) {
        ADDRESS_USED.store(true, std::sync::atomic::Ordering::Release);
    }
}

/// Keeps the web page listening to match the settings, so changes need no app restart.
#[cfg_attr(not(test), allow(dead_code))]
pub fn serve(engine: Arc<Engine>) {
    serve_reporting(engine, None);
}

/// As `serve`, telling `first_pass` once the listener has been opened, refused or found unwanted, so a
/// daemon reports itself ready only after its TLS listener is up.
pub(crate) fn serve_reporting(engine: Arc<Engine>, mut first_pass: Option<mpsc::Sender<()>>) {
    thread::spawn(move || {
        let mut bound: Option<(Listener, bool, u16)> = None;
        let mut retry = BindRetry::default();
        let pools = ConnectionPools::new();
        let mut next_certificate_check = Instant::now() + CERTIFICATE_CHECK;
        // The check under way, with the listener generation that started it.
        let mut checking: Option<(u64, mpsc::Receiver<Certificate>)> = None;
        #[cfg(target_os = "linux")]
        let mut reported_no_credentials = false;
        loop {
            // Only in tests: a test's engine, once it is dropped, leaves nothing to serve. The app's engine is always held.
            if crate::roots::test_run() && Arc::strong_count(&engine) <= 1 {
                return;
            }
            let (wanted, encrypted, lan, port, _enabled) = {
                let config = engine.config();
                let operators = operator_listener(&config);
                (
                    legacy_remote_open(&config) || operators,
                    config.web_lan || operators,
                    config.web_lan,
                    config.web_port,
                    config.web_enabled,
                )
            };
            #[cfg(target_os = "linux")]
            if _enabled && !wanted && !reported_no_credentials {
                crate::engine::write_app_log(
                    "app",
                    "The TLS listener is off. No usable access key or web password is configured.",
                );
            }
            #[cfg(target_os = "linux")]
            {
                reported_no_credentials = _enabled && !wanted;
            }
            if !wanted
                || bound.as_ref().is_some_and(|(listener, was_lan, was_port)| {
                    *was_lan != lan || *was_port != port || listener.tls.is_some() != encrypted
                })
            {
                bound = None;
            }
            if wanted && bound.is_none() && retry.due(lan, port, Instant::now()) {
                match Listener::open(lan, encrypted, port) {
                    Ok(listener) => {
                        bound = Some((listener, lan, port));
                        retry.opened();
                        next_certificate_check = Instant::now() + CERTIFICATE_CHECK;
                        checking = None; // one started for the listener before is no use to this one
                    }
                    Err(message) => say_bind_failure(&engine, &mut retry, message),
                }
            }
            if let Some(first_pass) = first_pass.take() {
                let _ = first_pass.send(());
            }
            // A page left open for months still renews its certificate, and follows a new address. The
            // check runs on its own thread and its result is swapped in when it arrives.
            let now = chrono::Utc::now().timestamp();
            let mut keep = true;
            let new_address = ADDRESS_USED.swap(false, std::sync::atomic::Ordering::AcqRel);
            if new_address || Instant::now() >= next_certificate_check {
                next_certificate_check = Instant::now() + CERTIFICATE_CHECK;
                if let Some((listener, _, _)) = bound.as_ref().filter(|(listener, _, _)| listener.tls.is_some()) {
                    // A check that never answers mustn't leave a lapsed certificate in use.
                    keep = listener.identity.as_ref().is_some_and(|identity| !identity.expired(now));
                    checking = checking
                        .take()
                        .or_else(|| Some((listener.generation, check_certificate(current_certificate))));
                }
            }
            match checking.as_ref().map(|(started_by, result)| (*started_by, result.try_recv())) {
                Some((started_by, Ok(latest))) => {
                    checking = None;
                    if let Some((listener, _, _)) = bound.as_mut().filter(|(listener, _, _)| listener.tls.is_some()) {
                        let before = listener.identity.as_ref().map(|identity| identity.fingerprint.clone());
                        keep &= listener.refresh_from(started_by, latest, now);
                        let after = listener.identity.as_ref().map(|identity| identity.fingerprint.clone());
                        if before.is_some() && before != after {
                            // A browser that trusted the old one warns again, so the operator should hear why, not just find a log line.
                            engine.notify(None, crate::notices::Tone::Info, "The web page has a new certificate, so browsers will warn again. Check the fingerprint in App settings before accepting it.");
                        }
                    }
                }
                Some((_, Err(mpsc::TryRecvError::Disconnected))) => checking = None,
                Some((_, Err(mpsc::TryRecvError::Empty))) | None => {}
            }
            if !keep {
                bound = None; // opening it again says why
            }
            let accepted = bound.as_ref().and_then(|(listener, _, _)| {
                listener
                    .socket
                    .accept()
                    .ok()
                    .map(|(stream, client)| (stream, client, listener.tls.clone()))
            });
            let Some((stream, client, tls)) = accepted else {
                thread::sleep(Duration::from_millis(if wanted { 100 } else { 1000 }));
                continue;
            };
            let Some(handshake_slot) = pools.handshake.take(client_key(client.ip())) else {
                continue; // dropping the stream closes it
            };
            let engine = engine.clone();
            let pools = pools.clone();
            // The TLS handshake runs here too, so a slow or silent client only ever holds its own thread.
            let _ = thread::Builder::new().spawn(move || {
                if stream.set_nonblocking(false).is_ok() {
                    let _ = handle_connection(stream, tls, Limits::new(REQUEST_LIMIT), &engine, &pools, Some(handshake_slot));
                }
            });
        }
    });
}

struct LocalResponse {
    text: String,
    receipt: Option<RateReceipt>,
}

struct RateReceipt {
    address: String,
    endpoint: String,
    generation: u64,
    session: Arc<std::sync::atomic::AtomicBool>,
}

impl LocalResponse {
    /// A generated response alone proves nothing; count it only after the whole write succeeds.
    fn finish(self, engine: &Engine, delivered: bool) {
        if !delivered {
            return;
        }
        if let Some(receipt) = self.receipt {
            let config = engine.config();
            let Some(index) = config.find_endpoint(&receipt.address) else {
                return;
            };
            if !config
                .servers
                .get(index)
                .is_some_and(|server| server.dynamic_enabled && server.endpoint == receipt.endpoint)
            {
                return;
            }
            if let Some(entry) = engine.live().get_mut(index) {
                if entry.can_publish_live_settings()
                    && Arc::ptr_eq(&receipt.session, &entry.cancel)
                    && entry.dynamic_delivery.fetched(receipt.generation, &self.text)
                {
                    entry.dynamic_fetches += 1;
                }
            }
        }
    }
}

/// A server with a name of its own is found by its place in the list only for a game an older version started that
/// way, which is still running and has the address in its settings file until its next start. Otherwise any
/// program on this PC could read every server's list by counting.
fn by_position_allowed(engine: &Engine, address: &str, path: &str) -> Result<(), &'static str> {
    let (index, server) = {
        let config = engine.config();
        let index = config.find_endpoint(address).ok_or(NOT_FOUND)?;
        (index, config.servers.get(index).ok_or(NOT_FOUND)?.clone())
    };
    if server.endpoint.is_empty() || server.endpoint == address {
        return Ok(());
    }
    // One that can't be read is no reason to cut a running game off.
    let given = || {
        crate::ini::read_existing(&server.ini_dir().join("GameUserSettings.ini")).map_or(true, |text| {
            text.contains(&format!("{path}\"")) || text.lines().any(|line| line.trim_end().ends_with(path))
        })
    };
    if engine.state_of(index).is_some_and(|state| state != State::Stopped) && given() {
        Ok(())
    } else {
        Err(NOT_FOUND)
    }
}

/// The text and request identity for one local address, if that address exists.
fn local_file(engine: &Engine, path: &str) -> Result<LocalResponse, &'static str> {
    let (kind, rest) = path.strip_prefix('/').and_then(|path| path.split_once('/')).ok_or(NOT_FOUND)?;
    let suffix = match kind {
        "dynamicconfig" => ".ini",
        "livetuning" => ".json",
        "adminlist" => ".txt",
        _ => return Err(NOT_FOUND),
    };
    let address = rest
        .strip_suffix(suffix)
        .filter(|name| !name.is_empty() && !name.contains('/'))
        .ok_or(NOT_FOUND)?;
    by_position_allowed(engine, address, path)?;
    let config = engine.config();
    let index = config.find_endpoint(address).ok_or(NOT_FOUND)?;
    let server = config.servers.get(index).ok_or(NOT_FOUND)?;
    let mut receipt = None;
    let text = match kind {
        "dynamicconfig" | "livetuning" => {
            // Turning this off withdraws the endpoints immediately. The game may retain what it already read.
            if !server.dynamic_enabled {
                return Err(NOT_FOUND);
            }
            let live = engine.live();
            let entry = live
                .get(index)
                .filter(|entry| entry.can_publish_live_settings())
                .ok_or(UNAVAILABLE)?;
            if kind == "dynamicconfig" {
                let published = entry.dynamic_delivery.published().ok_or(UNAVAILABLE)?;
                receipt = Some(RateReceipt {
                    address: address.to_string(),
                    endpoint: server.endpoint.clone(),
                    generation: entry.dynamic_delivery.generation(),
                    session: entry.cancel.clone(),
                });
                published.to_string()
            } else {
                entry.published_tuning.clone().ok_or(UNAVAILABLE)?
            }
        }
        // Once management is off no one is listed, so a game still polling an old address loses the rights.
        "adminlist" if server.manage_admins => server.admins.join("\n") + "\n",
        "adminlist" => "\n".to_string(),
        _ => return Err(NOT_FOUND),
    };
    Ok(LocalResponse { text, receipt })
}

/// Writes one local reply; only a complete, bodyless GET of dynamic rates acknowledges delivery.
fn respond_local(writer: &mut impl Write, engine: &Engine, request: std::io::Result<Request>) -> std::io::Result<()> {
    let request = match request {
        Ok(request) if request.body.is_empty() => request,
        Ok(_) => return respond(writer, BAD_REQUEST, "text/plain", "bad request"),
        Err(error) if invalid_request(&error) => return respond(writer, BAD_REQUEST, "text/plain", "bad request"),
        Err(error) => return Err(error),
    };
    let Request { method, path, host, .. } = request;
    // Only the game on this PC asks, by address. A page on a name that was rebound to this PC may not read these.
    if !host_allowed(host.as_deref(), "") {
        return respond(writer, "421 Misdirected Request", "text/plain", "unexpected host name");
    }
    let path = path.split_once('?').map_or(path.as_str(), |(path, _)| path);
    let head = method.eq_ignore_ascii_case("HEAD");
    let file = if method.eq_ignore_ascii_case("GET") || head {
        local_file(engine, path)
    } else {
        Err(NOT_FOUND)
    };
    let (status, body) = match &file {
        Ok(file) => ("200 OK", file.text.as_str()),
        Err(status) if *status == UNAVAILABLE => (UNAVAILABLE, "live settings unavailable"),
        Err(_) => (NOT_FOUND, "not found"),
    };
    let kind = if file.is_ok() && path.starts_with("/livetuning/") {
        "application/json"
    } else {
        "text/plain"
    };
    write!(
        writer,
        "HTTP/1.1 {status}\r\nContent-Type: {kind}; charset=utf-8\r\nContent-Length: {}\r\nCache-Control: no-store, no-cache, must-revalidate\r\nPragma: no-cache\r\nConnection: close\r\n\r\n",
        body.len()
    )?;
    if !head {
        writer.write_all(body.as_bytes())?;
    }
    writer.flush()?;
    if let Ok(file) = file {
        file.finish(engine, !head);
    }
    Ok(())
}

/// Serves each server's live settings and admin list to the game. Local only, as only the game needs it.
pub fn serve_local(engine: Arc<Engine>) {
    thread::spawn(move || {
        let mut bound: Vec<(TcpListener, u16)> = Vec::new();
        // This loop waits for a port to settle itself (`changed_at`), so its retries need not.
        let mut retry = BindRetry {
            settled_already: true,
            ..BindRetry::default()
        };
        let mut wanted = engine.config().dynamic_port;
        let mut changed_at: Option<Instant> = None;
        let mut old_ports = std::mem::take(&mut *crate::engine::lock(&engine.old_ports));
        old_ports.sort_unstable();
        old_ports.dedup();
        for port in old_ports.into_iter().filter(|port| *port != wanted) {
            match TcpListener::bind(("127.0.0.1", port)).and_then(|l| l.set_nonblocking(true).map(|()| l)) {
                Ok(listener) => bound.push((listener, port)),
                Err(error) => engine.toast(format!("A running server's live settings port {port} couldn't be opened: {error}")),
            }
        }
        let slots = Slots::new(MAX_CONNECTIONS, MAX_CONNECTIONS);
        loop {
            let port = engine.config().dynamic_port;
            if port != wanted {
                wanted = port;
                changed_at = Some(Instant::now());
            }
            // Running servers keep the address they started with, so an old port stays open for them.
            if engine.live().iter().all(|live| live.state == State::Stopped) {
                bound.retain(|(_, was)| *was == port);
            }
            let settled = changed_at.is_none_or(|at| at.elapsed() >= PORT_SETTLE);
            if settled && !bound.iter().any(|(_, was)| *was == port) && retry.due(false, port, Instant::now()) {
                match TcpListener::bind(("127.0.0.1", port)).and_then(|l| l.set_nonblocking(true).map(|()| l)) {
                    Ok(listener) => {
                        bound.push((listener, port));
                        retry.opened();
                    }
                    Err(error) => say_bind_failure(&engine, &mut retry, port_failure("Live settings", port, &error)),
                }
            }
            let Some((stream, client)) = bound.iter().find_map(|(listener, _)| listener.accept().ok()) else {
                thread::sleep(Duration::from_millis(50));
                continue;
            };
            let Some(slot) = slots.take(client_key(client.ip())) else {
                continue;
            };
            let engine = engine.clone();
            // Each request gets its own thread, so one slow client can't block the game's fetch.
            let _ = thread::Builder::new().spawn(move || {
                let _slot = slot;
                if stream.set_nonblocking(false).is_ok() {
                    let mut timed = Deadline::new(stream, Duration::from_secs(5));
                    let request = read_request(&mut timed);
                    let request = timed.start_response(request);
                    let _ = respond_local(&mut timed, &engine, request);
                }
            });
        }
    });
}

struct Request {
    method: String,
    path: String,
    auth: Option<String>,
    host: Option<String>,
    body: String,
    keep_alive: bool,
}

/// Whether a plain-HTTP page or file may be asked for under this Host. Across the network the page is encrypted
/// for its own names, so a site that rebinds its name to this PC can't get a connection. Over plain HTTP
/// on loopback, only this PC itself is reached by an address, `localhost` or its own name; a hostile site's
/// name is refused, so a script on it can't use the page as if it were its own. A request without a Host
/// (HTTP/1.0 tools) is allowed, as a browser always sends one. `also` are the names the operator allowed
/// (`Config::web_hosts`), as a proxy or tunnel on this PC passes on the name it was asked for.
fn host_allowed(host: Option<&str>, also: &str) -> bool {
    let Some(host) = host.map(str::trim) else { return true };
    let name = host_name(host);
    name.parse::<IpAddr>().is_ok()
        || name == "localhost"
        || name.ends_with(".localhost")
        || std::env::var("COMPUTERNAME").is_ok_and(|own| !own.trim().is_empty() && own.trim().eq_ignore_ascii_case(&name))
        || (!name.is_empty()
            && also
                .split([',', ';', ' '])
                .any(|allowed| host_name(host_of(allowed.trim())) == name))
}

/// The host in an allowed name, which may have been pasted as a whole address.
fn host_of(allowed: &str) -> &str {
    let rest = allowed.split_once("://").map_or(allowed, |(_, rest)| rest);
    rest.split(['/', '?', '#']).next().unwrap_or(rest)
}

/// The name in a Host header, without a port.
fn host_name(host: &str) -> String {
    if host
        .bytes()
        .any(|b| b.is_ascii_whitespace() || b.is_ascii_control() || matches!(b, b'/' | b'\\' | b'@'))
    {
        return String::new();
    }
    let name = match host.strip_prefix('[') {
        Some(rest) => {
            let Some((addr, after)) = rest.split_once(']') else {
                return String::new();
            };
            if !after.is_empty() {
                let Some(port) = after.strip_prefix(':') else {
                    return String::new();
                };
                if port.is_empty() || !port.bytes().all(|b| b.is_ascii_digit()) {
                    return String::new();
                }
            }
            if addr.parse::<std::net::Ipv6Addr>().is_err() {
                return String::new();
            }
            addr
        }
        None => host
            .rsplit_once(':')
            .filter(|(_, port)| !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit()))
            .map_or(host, |(name, _)| name),
    };
    name.trim_end_matches('.').to_ascii_lowercase()
}

/// A refused name is in the log once, so the operator of a proxy finds out which to allow.
fn log_refused_host(host: &str) {
    static TOLD: Mutex<Vec<String>> = Mutex::new(Vec::new());
    let name: String = host_name(host.trim()).chars().take(100).collect();
    let mut told = lock(&TOLD);
    // Bounded, as whoever connects picks the name.
    if told.len() < 16 && !told.contains(&name) {
        crate::engine::write_app_log("app", &format!("The web page was asked for by the name \"{name}\" and refused. If that name is yours, such as a proxy's or tunnel's on this PC, add it in App settings, Web page, Other names."));
        told.push(name);
    }
}

struct BufferedStream<S> {
    inner: S,
    buf: Vec<u8>,
    pos: usize,
}

impl<S> BufferedStream<S> {
    fn new(inner: S) -> Self {
        Self {
            inner,
            buf: Vec::new(),
            pos: 0,
        }
    }

    fn inner_mut(&mut self) -> &mut S {
        &mut self.inner
    }

    fn remaining_buffered(&self) -> usize {
        self.buf.len().saturating_sub(self.pos)
    }
}

impl<S: Read> BufferedStream<S> {
    fn fill(&mut self) -> std::io::Result<usize> {
        if self.pos > 0 {
            self.buf.drain(..self.pos);
            self.pos = 0;
        }
        let mut chunk = [0u8; 4096];
        let n = self.inner.read(&mut chunk)?;
        self.buf.extend_from_slice(&chunk[..n]);
        Ok(n)
    }

    fn read_line_bytes(&mut self, out: &mut Vec<u8>, max_remaining: usize) -> std::io::Result<usize> {
        out.clear();
        let mut total = 0;
        loop {
            let available = &self.buf[self.pos..];
            if !available.is_empty() {
                let limit = available.len().min(max_remaining.saturating_sub(total));
                let slice = &available[..limit];
                if let Some(nl) = slice.iter().position(|&b| b == b'\n') {
                    let take = nl + 1;
                    out.extend_from_slice(&available[..take]);
                    self.pos += take;
                    total += take;
                    return Ok(total);
                }
                out.extend_from_slice(slice);
                self.pos += limit;
                total += limit;
                if total >= max_remaining {
                    return Ok(total);
                }
            }
            if self.fill()? == 0 {
                return Ok(total);
            }
        }
    }

    fn read_exact_bytes(&mut self, mut dest: &mut [u8]) -> std::io::Result<()> {
        while !dest.is_empty() {
            let available = &self.buf[self.pos..];
            if !available.is_empty() {
                let take = available.len().min(dest.len());
                dest[..take].copy_from_slice(&available[..take]);
                self.pos += take;
                dest = &mut dest[take..];
                continue;
            }
            if self.fill()? == 0 {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::UnexpectedEof,
                    "Unexpected EOF reading HTTP body",
                ));
            }
        }
        Ok(())
    }
}

impl<S: Write> Write for BufferedStream<S> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.inner.write(buf)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}

/// `keeps_host` is a connection that may stay open for `/api/host/` routes. Anything else must end where its
/// Content-Length says, as bytes after it are a body sent without one, which would otherwise run as an empty body.
fn read_request_from_buffered(stream: &mut BufferedStream<impl Read>, keeps_host: bool) -> std::io::Result<Option<Request>> {
    use std::io::{Error, ErrorKind};
    let bad = || Error::new(ErrorKind::InvalidData, "Invalid or unsupported HTTP request framing");
    let token = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&b));
    let mut raw = Vec::new();
    let mut used = stream.read_line_bytes(&mut raw, MAX_REQUEST as usize)?;
    if used == 0 {
        return Ok(None);
    }
    let line = std::str::from_utf8(&raw).map_err(|_| bad())?;
    let mut parts = line.strip_suffix("\r\n").ok_or_else(bad)?.split(' ');
    let (Some(method), Some(path), Some(version), None) = (parts.next(), parts.next(), parts.next(), parts.next()) else {
        return Err(bad());
    };
    if !token(method)
        || !path.starts_with('/')
        || !path.bytes().all(|b| b.is_ascii_graphic())
        || !matches!(version, "HTTP/1.0" | "HTTP/1.1")
    {
        return Err(bad());
    }
    let http11 = version == "HTTP/1.1";
    let (method, path) = (method.to_string(), path.to_string());
    let mut auth = None;
    let mut host = None;
    let mut length = None;
    let mut close_requested = false;
    for count in 0..=MAX_HEADER_LINES {
        let rem = (MAX_REQUEST as usize).saturating_sub(used);
        let n = stream.read_line_bytes(&mut raw, rem)?;
        used += n;
        let line = std::str::from_utf8(&raw).map_err(|_| bad())?;
        let line = line.strip_suffix("\r\n").ok_or_else(bad)?;
        if line.is_empty() {
            break;
        }
        let (name, value) = line.split_once(':').ok_or_else(bad)?;
        if count == MAX_HEADER_LINES || !token(name) || value.bytes().any(|b| b.is_ascii_control() && b != b'\t') {
            return Err(bad());
        }
        let value = value.trim_matches([' ', '\t']);
        // This listener only accepts fixed-length bodies. Never let unsupported
        // framing turn a nonempty action into an empty one with different semantics.
        if name.eq_ignore_ascii_case("transfer-encoding") {
            return Err(bad());
        }
        if name.eq_ignore_ascii_case("content-length") {
            if length.is_some() || value.is_empty() || !value.bytes().all(|b| b.is_ascii_digit()) {
                return Err(bad());
            }
            length = Some(value.parse::<usize>().map_err(|_| bad())?);
        } else if name.eq_ignore_ascii_case("authorization") {
            if auth.replace(value.to_string()).is_some() {
                return Err(bad());
            }
        } else if name.eq_ignore_ascii_case("host") {
            if host.replace(value.to_string()).is_some() {
                return Err(bad());
            }
        } else if name.eq_ignore_ascii_case("connection") && value.split(',').any(|part| part.trim().eq_ignore_ascii_case("close")) {
            close_requested = true;
        }
    }
    let keep_alive = http11 && !close_requested;
    // On a kept connection a host route may be followed by the next request, but only once this one has said
    // where it ends: a GET carries no body, and a POST must give its length.
    let pipelined =
        keeps_host && keep_alive && crate::host::api::host_path(&path) && (method == "GET" || (method == "POST" && length.is_some()));
    let length = length.unwrap_or(0);
    if length > MAX_REQUEST as usize - used || (!pipelined && stream.remaining_buffered() > length) {
        return Err(bad());
    }
    let mut bytes = vec![0; length];
    stream.read_exact_bytes(&mut bytes)?;
    let body = String::from_utf8(bytes).map_err(|_| bad())?;
    Ok(Some(Request {
        method,
        path,
        auth,
        host,
        body,
        keep_alive,
    }))
}

fn read_request(stream: &mut impl Read) -> std::io::Result<Request> {
    let mut buffered = BufferedStream::new(stream);
    read_request_from_buffered(&mut buffered, false)?
        .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::UnexpectedEof, "Empty HTTP request"))
}

fn invalid_request(error: &std::io::Error) -> bool {
    matches!(error.kind(), std::io::ErrorKind::InvalidData | std::io::ErrorKind::UnexpectedEof)
}

fn respond_pool_full(stream: &mut impl Write) -> std::io::Result<()> {
    let headers = format!("application/json\r\nRetry-After: {POOL_RETRY_AFTER_SECS}");
    respond(
        stream,
        "429 Too Many Requests",
        &headers,
        "{\"error\":\"too_many_requests\",\"message\":\"Too many concurrent connections. Try again shortly.\"}",
    )
}

/// What a host route reply may offer: how long the connection waits for the next request, and how many more it takes.
#[derive(Clone, Copy)]
struct KeepAlive {
    idle: Duration,
    left: usize,
}

/// The offer a reply makes, if any. Only a host route keeps a connection, only when the client asked for it, and
/// never after a refusal that a client must stop on. Only GET and POST are kept: every reply carries a body, which a
/// HEAD client would not read, leaving it out of step with the stream.
fn kept(request: &Request, offer: Option<KeepAlive>, status: &str) -> Option<KeepAlive> {
    let refused = matches!(status.get(..3), Some("400" | "401" | "421" | "429"));
    let method = matches!(request.method.as_str(), "GET" | "POST");
    offer.filter(|_| request.keep_alive && method && !refused)
}

/// How long one connection may take. `request` covers the first request, a TLS handshake included, and
/// every reply. A `/api/host/` connection that asks to be kept open waits at most `idle` for each next
/// request and serves at most `requests` in all.
#[derive(Clone, Copy)]
struct Limits {
    request: Duration,
    idle: Duration,
    requests: usize,
}

impl Limits {
    fn new(request: Duration) -> Self {
        Self {
            request,
            idle: HOST_KEEP_ALIVE_IDLE,
            requests: HOST_KEEP_ALIVE_MAX_REQUESTS,
        }
    }
}

/// The encrypted page on a loopback port, for tests that need a whole host. Each connection gets the certificate
/// as it is by then, as on the real port.
#[cfg(test)]
pub(crate) fn serve_on_loopback(engine: Arc<Engine>) -> std::net::SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let (engine, (_, tls)) = (engine.clone(), current_certificate().unwrap());
            thread::spawn(move || handle(stream, Some(tls), REQUEST_LIMIT, &engine));
        }
    });
    address
}

/// One connection to the page. The whole exchange, a TLS handshake included, shares one time limit,
/// so a client that stalls anywhere gives its slot back.
#[cfg(test)]
fn handle(stream: TcpStream, tls: Option<Arc<rustls::ServerConfig>>, limit: Duration, engine: &Arc<Engine>) -> std::io::Result<()> {
    handle_connection(stream, tls, Limits::new(limit), engine, &ConnectionPools::new(), None)
}

/// The pool a request is counted in once it has been read: the host routes get their own, so neither the
/// old routes and page nor the new routes can starve the other. None when that pool is full.
fn pool_slot(pools: &ConnectionPools, client: IpAddr, path: &str) -> Option<Slot> {
    if crate::host::api::host_path(path) {
        pools.host.take(client)
    } else {
        pools.legacy.take(client)
    }
}

/// `handshake` is the slot taken when the connection was accepted. It is handed back once the first request
/// has been read and counted in its own pool.
fn handle_connection(
    stream: TcpStream,
    tls: Option<Arc<rustls::ServerConfig>>,
    limits: Limits,
    engine: &Arc<Engine>,
    pools: &ConnectionPools,
    handshake: Option<Slot>,
) -> std::io::Result<()> {
    let address = normalize_ip(stream.peer_addr()?.ip());
    let client = client_key(address);
    let reached = stream.local_addr();
    let mut timed = Deadline::new(stream, limits.request);
    let Some(tls) = tls else {
        // A plain listener is only ever bound to loopback; this keeps it so if that ever changes.
        if !address.is_loopback() {
            return Err(std::io::ErrorKind::PermissionDenied.into());
        }
        let request = read_request(&mut timed);
        let request = timed.start_response(request);
        let _slot = match &request {
            Ok(request) => match pool_slot(pools, client, &request.path) {
                Some(slot) => Some(slot),
                None => return respond_pool_full(&mut timed),
            },
            Err(_) => None,
        };
        drop(handshake);
        return exchange(&mut timed, request, address, true, engine, &mut false);
    };
    // A browser sent to http:// on the encrypted port starts with a word, not a TLS record. It gets
    // a plain answer saying where to go, which carries nothing secret, instead of a reset connection.
    let mut first = [0u8; 1];
    if timed.peek(&mut first)? == 1 && first[0].is_ascii_alphabetic() {
        let request = read_request(&mut timed);
        match timed.start_response(request) {
            #[cfg(target_os = "linux")]
            Ok(request) if address.is_loopback() && crate::host::api::host_path(&request.path) => {
                let (status, body) =
                    crate::host::api::serve(engine, &request.method, &request.path, &request.body, None, true, Some(address))
                        .expect("host route returns a reply");
                return respond(&mut timed, status, "application/json", &body.to_string());
            }
            Err(error) if !invalid_request(&error) => return Err(error),
            _ => {}
        }
        return respond(
            &mut timed,
            BAD_REQUEST,
            "text/plain; charset=utf-8",
            "This page is encrypted. Open it with https:// at the start of the address.",
        );
    }
    let connection = rustls::ServerConnection::new(tls).map_err(std::io::Error::other)?;
    let mut secure = BufferedStream::new(rustls::StreamOwned::new(connection, timed));
    let mut handshake = handshake;
    let (mut host_slot, mut legacy_slot) = (None, None);
    let mut logged_in = false;
    let mut served = 0;
    let quiet = loop {
        served += 1;
        if served > 1 {
            secure.inner_mut().sock.reset(limits.idle);
        }
        let request = match read_request_from_buffered(&mut secure, true) {
            Ok(Some(request)) => Ok(request),
            // A kept-open connection the client closed, or left idle past its time, ends without a reply.
            Ok(None) if served > 1 => break true,
            Err(error) if served > 1 && error.kind() != std::io::ErrorKind::InvalidData => break true,
            Ok(None) => Err(std::io::ErrorKind::UnexpectedEof.into()),
            Err(error) => Err(error),
        };
        let request = secure.inner_mut().sock.start_response(request);
        if let Ok(request) = &request {
            let host = crate::host::api::host_path(&request.path);
            let held = if host { &mut host_slot } else { &mut legacy_slot };
            if held.is_none() {
                match pool_slot(pools, client, &request.path) {
                    Some(slot) => *held = Some(slot),
                    None => {
                        respond_pool_full(&mut secure)?;
                        break false;
                    }
                }
            }
            handshake = None;
        }
        let left = limits.requests.saturating_sub(served);
        let offer = (left > 0).then_some(KeepAlive { idle: limits.idle, left });
        let kept = exchange_kept(&mut secure, request, address, false, engine, &mut logged_in, offer)?;
        if !kept {
            break false;
        }
    };
    drop((handshake, host_slot, legacy_slot));
    note_address(reached, logged_in);
    secure.inner_mut().conn.send_close_notify();
    let flushed = secure.flush();
    if quiet {
        Ok(())
    } else {
        flushed
    }
}

/// `plain` is a connection that isn't encrypted, which is only ever one on loopback. `logged_in` is set once the
/// request has shown a right password or key.
fn exchange(
    stream: &mut impl Write,
    request: std::io::Result<Request>,
    address: IpAddr,
    plain: bool,
    engine: &Arc<Engine>,
    logged_in: &mut bool,
) -> std::io::Result<()> {
    exchange_kept(stream, request, address, plain, engine, logged_in, None).map(|_| ())
}

fn exchange_kept(
    stream: &mut impl Write,
    request: std::io::Result<Request>,
    address: IpAddr,
    plain: bool,
    engine: &Arc<Engine>,
    logged_in: &mut bool,
    offer: Option<KeepAlive>,
) -> std::io::Result<bool> {
    let request = match request {
        Ok(request) => request,
        Err(error) if invalid_request(&error) => {
            respond(stream, BAD_REQUEST, "application/json", "{\"error\":\"invalid_request_framing\"}")?;
            return Ok(false);
        }
        Err(error) => return Err(error),
    };
    if let Some((status, body)) = crate::host::api::socket_only(&request.path) {
        respond(stream, status, "application/json", &body.to_string())?;
        return Ok(false);
    }
    if plain && !host_allowed(request.host.as_deref(), &engine.config().web_hosts) {
        log_refused_host(request.host.as_deref().unwrap_or(""));
        respond(stream, "421 Misdirected Request", "application/json", "{\"error\":\"This page doesn't answer to that host name. Use localhost, or add the name in App settings, Web page, Other names.\"}")?;
        return Ok(false);
    }
    let path = request.path.split('?').next().unwrap_or("");
    #[cfg(target_os = "linux")]
    let operator_attempt = !plain && crate::host::api::operators::bearer(request.auth.as_deref()).is_some();
    #[cfg(not(target_os = "linux"))]
    let operator_attempt = false;
    let head = request.method == "HEAD";
    if !operator_attempt && (request.method == "GET" || head) && matches!(path, "/" | "/index.html") {
        // The login form never navigates. Only same-origin API calls and embedded icons are needed.
        static KIND: LazyLock<String> = LazyLock::new(|| {
            // HTML parsing normalizes CRLF before the browser hashes the script.
            let script = PAGE
                .split_once("<script>")
                .and_then(|(_, rest)| rest.split_once("</script>"))
                .expect("the dashboard has one bundled script")
                .0
                .replace("\r\n", "\n");
            let digest = ring::digest::digest(&ring::digest::SHA256, script.as_bytes());
            format!(
                concat!(
                    "text/html; charset=utf-8\r\nX-Frame-Options: DENY\r\n",
                    "Cross-Origin-Opener-Policy: same-origin\r\nCross-Origin-Resource-Policy: same-origin\r\n",
                    "Content-Security-Policy: frame-ancestors 'none'; base-uri 'none'; form-action 'none'; ",
                    "default-src 'none'; script-src 'sha256-{}'; style-src 'unsafe-inline'; ",
                    "connect-src 'self'; img-src data:; object-src 'none'; frame-src 'none'\r\n",
                    "X-Content-Type-Options: nosniff\r\nReferrer-Policy: no-referrer"
                ),
                crate::hashing::to_base64(digest.as_ref())
            )
        });
        respond_page(stream, head, &KIND, &PAGE)?;
        return Ok(false);
    }
    // Every loopback address is one client, so a local process can't get a new lockout counter by changing its own address.
    let address = client_key(address);
    if locked_out(address) && !operator_attempt {
        respond(
            stream,
            "429 Too Many Requests",
            login_limit_headers(),
            "{\"error\":\"too many wrong passwords, try again later\"}",
        )?;
        return Ok(false);
    }
    // Settings that changed after the connection was accepted refuse it, but that is not a wrong password.
    if !peer_allowed(&engine.config(), address) {
        respond(
            stream,
            "403 Forbidden",
            "application/json",
            "{\"error\":\"remote access is not allowed\"}",
        )?;
        return Ok(false);
    }
    #[cfg(target_os = "linux")]
    let operator = if operator_attempt {
        crate::host::api::operators::authenticate(&crate::config::Config::folder(), request.auth.as_deref(), chrono::Utc::now())
    } else {
        None
    };
    #[cfg(target_os = "linux")]
    let operator_valid = operator.is_some();
    #[cfg(not(target_os = "linux"))]
    let operator_valid = false;
    let legacy = || permitted(&engine.config(), address, request.auth.as_deref()).is_some();
    let login = if operator_attempt {
        try_login_with_operator(address, request.auth.is_some(), true, operator_valid, legacy)
    } else {
        try_login(address, request.auth.is_some(), legacy)
    };
    match login {
        None => {
            if operator_attempt {
                thread::sleep(Duration::from_secs(1));
            }
            respond(
                stream,
                "429 Too Many Requests",
                login_limit_headers(),
                "{\"error\":\"too many wrong passwords, try again later\"}",
            )?;
            return Ok(false);
        }
        Some(false) => {
            thread::sleep(Duration::from_secs(1)); // slows password guessing
            respond(stream, "401 Unauthorized", "application/json", "{\"error\":\"unauthorized\"}")?;
            return Ok(false);
        }
        Some(true) => {}
    }
    let change = requested_change(engine, &request, || {
        #[cfg(target_os = "linux")]
        if let Some(key) = &operator {
            return format!("access key \"{}\"", key.label());
        }
        caller_name(&engine.config(), request.auth.as_deref())
    });
    let note = |status: &str, body: &Value| {
        // A fix that only asks for a confirmation has changed nothing yet.
        if let Some(change) = change.as_ref().filter(|_| body.get("confirmationRequired").is_none()) {
            let status = status.get(..3).and_then(|code| code.parse().ok()).unwrap_or(500);
            change.answered(engine, status, body["error"].as_str().unwrap_or(""));
        }
    };
    // Operator keys reach /api/host/ routes and /api/v1/ routes (GET requires Read, POST requires Operate).
    #[cfg(target_os = "linux")]
    let operator_v1 = match operator.as_ref() {
        Some(key) if crate::host::api::host_path(path) => {
            *logged_in = true;
            let (status, body) = crate::host::api::serve_operator(engine, &request.method, &request.path, &request.body, key, address);
            note(status, &body);
            let keep = kept(&request, offer, status);
            respond_kept(stream, status, "application/json", &body.to_string(), keep)?;
            return Ok(keep.is_some());
        }
        Some(key) if path.starts_with("/api/v1/") && request.method == "GET" && key.reads() => true,
        Some(key) if path.starts_with("/api/v1/") && request.method == "POST" && key.operates() => true,
        Some(_) => {
            *logged_in = true;
            note("403", &json!({ "error": "permission_required" }));
            respond(
                stream,
                "403 Forbidden",
                "application/json",
                "{\"error\":\"permission_required\",\"message\":\"The access key lacks the required permission\",\"fields\":[]}",
            )?;
            return Ok(false);
        }
        None => false,
    };
    #[cfg(not(target_os = "linux"))]
    let operator_v1 = false;
    // Let the dashboard display the effective permissions on its first server list.
    // The POST checks here remain authoritative even if the page has stale information.
    let watch_only = if !operator_v1 {
        note_key_use(engine, request.auth.as_deref());
        // The key-use save is slow; a revocation or a lower level set meanwhile must still stop this request.
        let Some(access) = permitted(&engine.config(), address, request.auth.as_deref()) else {
            respond(stream, "401 Unauthorized", "application/json", "{\"error\":\"unauthorized\"}")?;
            return Ok(false);
        };
        // Before any route is looked at, so a route added later can't be changed by a key that only watches. The host
        // API hands out every setting as it is, for a remote Hub to edit, so it isn't for watching at all.
        let host = crate::host::api::host_path(&request.path);
        if access < CONTROL && (host || !matches!(request.method.as_str(), "GET" | "HEAD")) {
            *logged_in = true;
            let refusal = if host { WATCH_ONLY_HOST_REFUSAL } else { WATCH_ONLY_REFUSAL };
            note("403", &json!({ "error": "watch_only" }));
            respond(stream, "403 Forbidden", "application/json", refusal)?;
            return Ok(false);
        }
        access < CONTROL
    } else {
        #[cfg(target_os = "linux")]
        {
            operator.as_ref().is_some_and(|key| !key.operates())
        }
        #[cfg(not(target_os = "linux"))]
        false
    };
    *logged_in = true;
    if let Some((status, body)) = crate::host::api::serve(
        engine,
        &request.method,
        &request.path,
        &request.body,
        request.auth.as_deref(),
        plain,
        Some(address),
    ) {
        note(status, &body);
        let keep = kept(&request, offer, status);
        respond_kept(stream, status, "application/json", &body.to_string(), keep)?;
        return Ok(keep.is_some());
    }
    #[cfg(target_os = "linux")]
    if request.method == "POST" && !dashboard_post(&request.path) {
        note("403", &json!({ "error": "permission_required" }));
        respond(
            stream,
            "403 Forbidden",
            "application/json",
            r#"{"error":"permission_required","message":"Use the host API with the appropriate permissions for this action."}"#,
        )?;
        return Ok(false);
    }
    #[cfg(target_os = "linux")]
    let auth = operator.as_ref().map(|key| key.dashboard_auth());
    #[cfg(not(target_os = "linux"))]
    let auth = None;
    let may_approve = !watch_only;
    #[cfg(target_os = "linux")]
    let may_approve = may_approve && operator.as_ref().is_none_or(|key| key.configures());
    match route_access(&request, engine, false, false, may_approve, auth) {
        Some(Ok(json)) => {
            // A pending action hasn't finished or been confirmed yet.
            let status = if json["status"].as_str().is_some_and(pending_status) {
                "202 Accepted"
            } else {
                "200 OK"
            };
            note(status, &json);
            let server_list = path_parts(&request.path).0.as_slice() == ["api", "v1", "servers"] && request.method == "GET";
            let kind = if !server_list {
                "application/json"
            } else if watch_only && operator_v1 {
                "application/json\r\nX-Hub-Access: watch\r\nX-Hub-Standard: read"
            } else if watch_only {
                "application/json\r\nX-Hub-Access: watch"
            } else {
                "application/json\r\nX-Hub-Access: control"
            };
            #[cfg(target_os = "linux")]
            let with_download = (server_list && operator.as_ref().is_some_and(|key| key.downloads_backups()))
                .then(|| format!("{kind}\r\nX-Hub-Backup-Download: yes"));
            #[cfg(target_os = "linux")]
            let kind = with_download.as_deref().unwrap_or(kind);
            respond(stream, status, kind, &json.to_string())?;
        }
        Some(Err(refused)) => {
            note(refused.status, &refused.body());
            let allow = if refused.status == WRONG_METHOD { "\r\nAllow: POST" } else { "" };
            respond(
                stream,
                refused.status,
                &format!("application/json{allow}"),
                &refused.body().to_string(),
            )?;
        }
        None => respond(stream, "404 Not Found", "application/json", "{\"error\":\"not found\"}")?,
    }
    Ok(false)
}

fn login_limit_headers() -> &'static str {
    #[cfg(target_os = "linux")]
    {
        static HEADERS: LazyLock<String> = LazyLock::new(|| format!("application/json\r\nRetry-After: {}", LOCKOUT.as_secs()));
        &HEADERS
    }
    #[cfg(not(target_os = "linux"))]
    "application/json"
}

/// The name remote tools use for a server: its permanent id, which never moves to another server
/// when the list changes. Places shift when an earlier server is removed, so they are never used.
pub(crate) fn api_id(servers: &[Server], index: usize) -> String {
    servers
        .get(index)
        .map_or_else(|| index.to_string(), |server| server.local_name(index))
}

/// The public address while the app hides it, so a bound address that is the same one is masked too.
fn hidden_ip(engine: &Engine, config: &crate::config::Config) -> Option<String> {
    config
        .hide_public_ip
        .then(|| crate::engine::lock(&engine.public_ip).clone())
        .flatten()
}

/// The newest build the update checks have found, however long ago. None until one has answered.
fn latest_known(engine: &Engine) -> Option<String> {
    crate::engine::lock(&engine.latest_build)
        .as_ref()
        .and_then(|(_, latest)| latest.clone())
}

fn server_summary(
    servers: &[Server],
    index: usize,
    live: &Live,
    hidden: Option<&str>,
    latest: Option<&str>,
    installed: Option<&BuildSample>,
) -> Value {
    let server = &servers[index];
    // Where the server really listens: its run's, or its launch options', not the profile's own fields.
    let binds = crate::engine::launched_binds(live.run_binds.as_ref(), live.process.is_some(), server);
    let bound = if hidden == Some(binds.multihome.trim()) {
        crate::net::shown_ip(hidden.unwrap_or_default(), true)
    } else {
        binds.multihome.clone()
    };
    json!({
        "id": api_id(servers, index),
        "name": server.name,
        "sessionName": server.session_name,
        "state": live.state.label(),
        "map": server.map,
        "playerCount": live.players.len(),
        "maxPlayers": server.max_players,
        "cpu": (live.state == State::Running && live.memory > 0).then_some(live.cpu),
        "memory": (live.state == State::Running && live.memory > 0).then_some(live.memory),
        "uptimeSeconds": live.started.map(|started| started.elapsed().as_secs()),
        "countdownSeconds": live.countdown,
        "job": job(live),
        "modCount": server.mods.len(),
        "boundIp": bound,
        "port": binds.port,
        // True when the running server's command line couldn't be read, so port and address are from its settings.
        "bindsGuessed": binds.guessed,
        "folderName": server.folder_name(),
        "gameVersion": server.ark_version,
        "installedBuild": installed.and_then(|sample| sample.id.as_deref()),
        "installedBuildCheckedAt": installed.map(|sample| sample.checked_at.to_rfc3339()),
        "latestBuild": latest,
        "updateAvailable": live.update_available,
        "attention": live.attention.as_ref().map(|(_, phrase)| phrase),
    })
}

/// The check behind a server's short `attention`, for a caller that may read its checks: the full text, how long ago the
/// server went down, and what helps next when the text doesn't say. None when the checks or the server have moved on.
fn attention_detail(issues: &[crate::checks::Issue], config: &crate::config::Config, index: usize, live: &Live) -> Option<Value> {
    use crate::checks::{Fix, Level};
    let (id, _) = live.attention.as_ref()?;
    let issue = issues.iter().find(|issue| issue.id == *id && issue.servers.contains(&index))?;
    let mut parts = id.split(':');
    let kind = parts.next().unwrap_or_default();
    let went_down = matches!(kind, "crashed" | "start-failed" | "interrupted");
    let at = parts.next().filter(|_| went_down).and_then(|at| at.parse::<i64>().ok());
    let mark = config.down_marks.get(&config.servers.get(index)?.endpoint).filter(|_| went_down);
    if went_down {
        // The checks are read again only now and then, and the server can be up, or down for another reason, by now.
        // Several cut short share the latest time, so only what went wrong by itself has the time of its mark.
        let same = mark.is_some_and(|mark| {
            if kind == "interrupted" {
                mark.planned
            } else {
                at.is_none_or(|at| at == mark.at)
            }
        });
        if !same || matches!(live.state, State::Starting | State::Running | State::Stopping) {
            return None;
        }
    }
    let next = match &issue.fix {
        Some(Fix::OpenLog(..)) if kind == "crash-loop" => Some("log"),
        // Another start won't help while ArkAPI has no files for the build.
        Some(Fix::OpenLog(..) | Fix::Start(_)) if mark.is_some_and(|mark| !mark.no_api_build) => Some("start"),
        _ => None,
    };
    Some(json!({
        "level": if issue.level == Level::Problem { "problem" } else { "advice" },
        "text": issue.text,
        "secondsAgo": at.map(|at| chrono::Utc::now().timestamp_millis() - at).filter(|ago| *ago >= 0).map(|ago| ago / 1000),
        "next": next,
    }))
}

fn show_waiting(summary: &mut Value, waiting: &[Option<crate::engine::Waiting>], index: usize, reason: Option<&str>) {
    if let Some(Some(job)) = waiting.get(index) {
        summary["queuedAction"] = json!(job.action);
        summary["queuePosition"] = json!(job.start_position);
        if let Some(reason) = reason {
            summary["startWaitReason"] = json!(reason);
        }
    }
}

pub(crate) fn job(entry: &Live) -> Value {
    json!(entry.job.as_ref().map(|job| json!({ "phase": job.phase, "percent": job.percent })))
}

struct BuildSample {
    id: Option<String>,
    read: Instant,
    checked_at: chrono::DateTime<chrono::Utc>,
}

impl BuildSample {
    fn new(id: Option<String>, read: Instant) -> Self {
        Self {
            id,
            read,
            checked_at: chrono::Utc::now(),
        }
    }
}

#[derive(Default)]
pub(crate) struct BuildCache {
    folders: HashMap<String, BuildSample>,
    refreshing: bool,
    next_scan: Option<Instant>,
}

const BUILD_REFRESH: Duration = Duration::from_secs(30);
/// A sample this new is good enough for one server's details; an older one is read again.
const DETAILS_FRESH: Duration = Duration::from_secs(2);
/// Don't rebuild the set of configured folders for every request from each open page.
const BUILD_SCAN_GAP: Duration = Duration::from_secs(1);

impl BuildCache {
    fn get(&self, server: &Server) -> Option<&BuildSample> {
        self.folders.get(&server.folder)
    }

    fn due(&mut self, servers: &[Server], now: Instant) -> Vec<String> {
        let folders: std::collections::HashSet<&str> = servers
            .iter()
            .map(|s| s.folder.as_str())
            .filter(|folder| !folder.is_empty())
            .collect();
        self.folders.retain(|folder, _| folders.contains(folder.as_str()));
        folders
            .into_iter()
            .filter(|folder| {
                self.folders
                    .get(*folder)
                    .is_none_or(|sample| now.saturating_duration_since(sample.read) >= BUILD_REFRESH)
            })
            .map(str::to_owned)
            .collect()
    }

    fn begin_refresh(&mut self, servers: &[Server], now: Instant) -> Vec<String> {
        if self.refreshing || self.next_scan.is_some_and(|at| now < at) {
            return Vec::new();
        }
        self.next_scan = Some(now + BUILD_SCAN_GAP);
        let due = self.due(servers, now);
        self.refreshing = !due.is_empty();
        due
    }

    /// Share one background refresh across all web clients. A missing manifest is sampled too.
    /// Requests only read the most recent snapshot; a slow or unavailable drive cannot block them.
    fn refresh(engine: &Arc<Engine>, servers: &[Server]) {
        let mut cache = lock(&engine.web_builds);
        let due = cache.begin_refresh(servers, Instant::now());
        if due.is_empty() {
            return;
        }
        let worker = engine.clone();
        if thread::Builder::new()
            .name("web-builds".into())
            .spawn(move || {
                struct Finish<'a>(&'a Mutex<BuildCache>);
                impl Drop for Finish<'_> {
                    fn drop(&mut self) {
                        lock(self.0).refreshing = false;
                    }
                }
                let _finish = Finish(&worker.web_builds);
                for folder in due {
                    let id = crate::steam::installed_build(folder.as_ref());
                    lock(&worker.web_builds)
                        .folders
                        .insert(folder, BuildSample::new(id, Instant::now()));
                }
            })
            .is_err()
        {
            cache.refreshing = false;
        }
    }
}

fn server_details(engine: &Arc<Engine>, target: Target<'_>, pipe: bool) -> Reply {
    // Unless it was read a moment ago (the first look after the app starts has no sample, and one taken
    // before an update finished is stale), read this server's manifest before locking config or live
    // so a one-off check gets the current build.
    let unsampled = !target.server.folder.is_empty()
        && lock(&engine.web_builds)
            .get(target.server)
            .is_none_or(|sample| sample.read.elapsed() >= DETAILS_FRESH);
    if unsampled {
        let sample = BuildSample::new(crate::steam::installed_build(target.server.folder.as_ref()), Instant::now());
        lock(&engine.web_builds).folders.insert(target.server.folder.clone(), sample);
    }
    let config = engine.config();
    let index = (0..config.servers.len()).find(|&index| {
        let server = &config.servers[index];
        server.endpoint == target.server.endpoint && server.folder == target.server.folder && api_id(&config.servers, index) == target.id
    });
    let changed = || {
        target.refuse(
            CONFLICT,
            "server_changed",
            "details",
            "The server's profile or install folder changed. Refresh the server list.",
        )
    };
    let index = index.ok_or_else(changed)?;
    if pipe && !crate::ipc::visible(&config.servers[index]) {
        return Err(no_server(target.id));
    }
    BuildCache::refresh(engine, &config.servers);
    let issues = engine.check_issues();
    let live = engine.live();
    let (server, entry) = (&config.servers[index], live.get(index).ok_or_else(changed)?);
    let latest = latest_known(engine);
    let hidden = hidden_ip(engine, &config);
    let mut details = server_summary(
        &config.servers,
        index,
        entry,
        hidden.as_deref(),
        latest.as_deref(),
        lock(&engine.web_builds).get(server),
    );
    if !pipe {
        let reason = engine.start_wait_reason_for(&config, &live);
        show_waiting(&mut details, &engine.waiting_snapshot(&live), index, reason.as_deref());
        details["attentionDetail"] = json!(attention_detail(&issues, &config, index, entry));
    }
    let players: Vec<_> = entry
        .players
        .iter()
        .map(|p| json!({ "id": p.id, "profileName": p.name, "characterName": p.profile }))
        .collect();
    let mods: Vec<_> = server
        .mods
        .iter()
        .map(|id| json!({ "id": id, "name": server.mod_name(*id) }))
        .collect();
    details["players"] = json!(players);
    details["mods"] = json!(mods);
    // What an update of it while running warns players for, as `Engine::update_warning` reads it.
    details["updateWarningMinutes"] = json!(server.update_warn_minutes.unwrap_or(config.restart_countdown));
    // Neither confirmedAt nor failedAt while the world is still being written.
    details["lastWorldSave"] = attempt_status(entry.last_world_save, "confirmedAt");
    if pipe {
        details["lastFullBackup"] = full_backup_status(entry);
        details["backupInProgress"] = json!(entry.backing_up);
        details["backupWaiting"] = json!(entry.backup_waiting.is_some());
        let update = |(id, (requested, result)): &(String, crate::engine::TrackedWrite)| {
            json!({
                "id": id, "requestedAt": requested.to_rfc3339(), "finishedAt": result.map(|(at, _)| at.to_rfc3339()), "ok": result.map(|(_, ok)| ok),
            })
        };
        details["lastUpdate"] = json!(entry.updates.back().map(update));
        details["updates"] = json!(entry.updates.iter().map(update).collect::<Vec<_>>());
    }
    Ok(details)
}

/// How many updates a tool asked for are remembered per server.
const UPDATES_KEPT: usize = 16;

/// Records how the update a tool asked for ends, whether it ran now or waited behind another job, under the
/// server's id and its own `id`, so a wait for it never takes another update or a stopped server for this one.
pub(crate) fn track_update(
    engine: &Arc<Engine>,
    endpoint: &str,
    id: &str,
    requested: chrono::DateTime<chrono::Local>,
    finished: mpsc::Receiver<bool>,
) {
    let (endpoint, id) = (endpoint.to_string(), id.to_string());
    let mark = move |engine: &Engine, result: Option<(chrono::DateTime<chrono::Local>, bool)>| {
        let config = engine.config();
        let Some(index) = config.servers.iter().position(|s| s.endpoint == endpoint) else {
            return;
        };
        let mut live = engine.live();
        let Some(entry) = live.get_mut(index) else { return };
        match entry.updates.iter_mut().find(|(seen, _)| *seen == id) {
            Some((_, (_, ended))) => *ended = result,
            None if result.is_none() => {
                if entry.updates.len() == UPDATES_KEPT {
                    entry.updates.pop_front();
                }
                entry.updates.push_back((id.clone(), (requested, None)));
            }
            // Pushed out by later requests.
            None => {}
        }
    };
    mark(engine, None);
    let engine = engine.clone();
    thread::spawn(move || {
        // A job called off or never run drops its sender, which counts as not finished.
        let ok = finished.recv().unwrap_or(false);
        // Requests that joined one queued update each hear its one end, under their own ids.
        mark(&engine, Some((chrono::Local::now(), ok)));
    });
}

pub(crate) fn attempt_status(attempt: Option<TrackedWrite>, done_key: &str) -> Value {
    json!(attempt.map(|(requested, result)| {
        let at = |saved: bool| result.filter(|(_, ok)| *ok == saved).map(|(at, _)| at.to_rfc3339());
        json!({ "requestedAt": requested.to_rfc3339(), (done_key): at(true), "failedAt": at(false) })
    }))
}

/// The last full backup a tool asked for, with why it failed when it did.
pub(crate) fn full_backup_status(entry: &Live) -> Value {
    let mut status = attempt_status(entry.last_full_backup, "completedAt");
    if status["failedAt"].is_string() && !entry.full_backup_why.is_empty() {
        status["reason"] = json!(entry.full_backup_why);
    }
    status
}

type ArchiveKey = (std::path::PathBuf, u64, Option<std::time::SystemTime>);
/// Who made each backup, by file, size and time it last changed, so a list of hundreds isn't opened archive by archive on every request.
static OWNERS: LazyLock<Mutex<HashMap<ArchiveKey, Option<String>>>> = LazyLock::new(|| Mutex::new(HashMap::new()));

fn archive_owner(path: &std::path::Path) -> std::io::Result<Option<String>> {
    let meta = std::fs::metadata(path)?;
    let key = (path.to_path_buf(), meta.len(), meta.modified().ok());
    if let Some(owner) = lock(&OWNERS).get(&key) {
        return Ok(owner.clone());
    }
    let owner = backup::archive_owner(path)?;
    let mut owners = lock(&OWNERS);
    // Bounded, as backups come and go; starting again only costs the reads again.
    if owners.len() >= 4096 {
        owners.clear();
    }
    owners.insert(key, owner.clone());
    Ok(owner)
}

/// Whether a tool may learn of an archive in `server`'s backup folder: one it made, one a server tools can see made, or one with no readable owner.
pub(crate) fn tool_sees_archive(engine: &Engine, server: &str, path: &std::path::Path) -> bool {
    match archive_owner(path) {
        Ok(Some(owner)) => {
            owner == server
                || engine
                    .config()
                    .servers
                    .iter()
                    .any(|s| s.endpoint == owner && crate::ipc::visible(s))
        }
        _ => true,
    }
}

/// The backups in a server's folder. Another server's archive is listed only when `shown` allows its owner's id.
fn backups(server: &Server, shown: impl Fn(&str) -> bool) -> Value {
    let list: Vec<_> = backup::list(&server.backups_dir())
        .into_iter()
        .filter_map(|(path, when)| {
            let name = path.file_name().map(|n| n.to_string_lossy().into_owned());
            let owner = match archive_owner(&path) {
                Ok(Some(id)) if id == server.endpoint => "this_server",
                Ok(Some(id)) if !shown(&id) => return None,
                Ok(Some(_)) => "different_server",
                Ok(None) => "unknown",
                Err(_) => "unreadable",
            };
            Some(json!({ "fileName": name, "date": when.to_rfc3339(), "sizeBytes": std::fs::metadata(&path).map_or(0, |m| m.len()), "owner": owner }))
        })
        .collect();
    json!(list)
}

/// Player IDs go straight into console commands, so nothing but plain characters is allowed.
fn safe_player(id: &str) -> bool {
    !id.is_empty() && id.chars().all(|c| c.is_ascii_alphanumeric())
}

/// Which server a reply is about, and what was asked of it.
#[derive(Clone, Copy)]
struct Target<'a> {
    index: usize,
    id: &'a str,
    server: &'a Server,
}

impl Target<'_> {
    fn reply(self, status: &str, action: &str) -> Value {
        let mut reply = json!({ "status": status, "action": action, "id": self.id, "sessionName": self.server.session_name });
        // Version 1 said "accepted" for work that goes on after the reply; tools that look for it still find it.
        if pending_status(status) {
            reply["accepted"] = json!(true);
        }
        reply
    }

    /// The reply for what the request led to: started and queued work goes on after it, so only a
    /// completed one says it's done, with the server's answer when it gave one.
    fn outcome(self, action: &str, outcome: Outcome) -> Value {
        match outcome {
            Outcome::Started => self.reply(STARTED, action),
            Outcome::Queued => self.reply(QUEUED, action),
            Outcome::Completed(response) => {
                let mut done = self.reply("completed", action);
                done["response"] = json!(response);
                done
            }
        }
    }

    fn console_reply(self, action: &str, answer: crate::rcon::Answer) -> Value {
        let mut done = self.outcome(action, Outcome::Completed(answer.text));
        // "completed" describes the API exchange, not the outcome of an arbitrary console command.
        done["responseComplete"] = json!(answer.complete);
        if !answer.complete {
            done["responseWarning"] = json!("The console reply may be incomplete");
        }
        done
    }

    fn save_requested(self) -> Value {
        let mut reply = self.reply(REQUESTED, "saveworld");
        reply["message"] = json!(
            "Save requested. Wait for disk confirmation, as lastWorldSave in the server's details, before copying or stopping the world."
        );
        reply
    }

    fn refuse(self, status: &'static str, code: impl Into<String>, action: &str, message: impl Into<String>) -> Refusal {
        Refusal {
            status,
            error: code.into(),
            message: message.into(),
            about: json!({ "action": action, "id": self.id, "sessionName": self.server.session_name }),
        }
    }
}

const RESTORE_ACTION: &str = "restore_backup";

/// An empty body never opts in. In a JSON object, only one explicit boolean true does.
fn restore_confirmation(body: &str) -> Result<bool, &'static str> {
    #[derive(serde::Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Options {
        #[serde(default)]
        allow_other_server: bool,
    }

    const INVALID: &str = "The request body must be empty or a JSON object with a boolean allowOtherServer";
    if body.is_empty() {
        return Ok(false);
    }
    if !body.trim_start().starts_with('{') {
        return Err(INVALID);
    }
    serde_json::from_str::<Options>(body)
        .map(|options| options.allow_other_server)
        .map_err(|_| INVALID)
}

/// Runs with the server held, so nothing can start it while its files are being replaced. The
/// reply waits for the result, as a remote tool has no other way to learn it.
fn restore(engine: &Arc<Engine>, target: Target, file: &str, allow_other: bool, pipe: bool) -> Reply {
    let refuse = |status, code: &str, message: String| {
        let mut refusal = target.refuse(status, code, RESTORE_ACTION, message);
        refusal.about["backupFileName"] = json!(file);
        refusal.about["restoreType"] = json!("world_state");
        refusal
    };
    let not_found = || refuse(NOT_FOUND, "backup_not_found", "No backup has that name".to_string());
    if !crate::config::single_folder(file) {
        return Err(not_found());
    }
    let reserved = if pipe {
        engine.reserve_tool_restore(&target.server.endpoint)
    } else {
        engine.reserve_restore(&target.server.endpoint, Some(&backup::Pick::World), false)
    };
    let held = reserved.map_err(|why| {
        if pipe && why == crate::ipc::AFFECTS_HIDDEN_SERVER {
            return refuse("403 Forbidden", "affects_hidden_server", why);
        }
        if pipe && why == crate::ipc::NO_LONGER_ALLOWED {
            return refuse("403 Forbidden", "access_changed", why);
        }
        // Keep the not-found response for an unconfigured stopped profile, but decide it
        // from the current profile only after reservation failed, not from the route snapshot.
        let config = engine.config();
        let live = engine.live();
        if config
            .servers
            .get(target.index)
            .is_some_and(|server| server.endpoint == target.server.endpoint && server.folder.trim().is_empty())
            && live.get(target.index).is_some_and(|entry| entry.state == State::Stopped)
        {
            not_found()
        } else {
            refuse(CONFLICT, "restore_rejected", why)
        }
    })?;
    // Only a regular archive in the reserved profile's current backup directory is accepted.
    let folder = held.server.backups_dir();
    let path = backup::list(&folder)
        .into_iter()
        .map(|(path, _)| path)
        .find(|p| p.file_name().is_some_and(|n| n == file))
        .filter(|p| {
            std::fs::symlink_metadata(p).is_ok_and(|m| m.is_file() && !m.is_symlink()) && crate::paths::ensure_inside(p, &folder).is_ok()
        })
        // A tool never learns of an archive made by a server it can't see.
        .filter(|p| !pipe || tool_sees_archive(engine, &held.server.endpoint, p))
        .ok_or_else(not_found)?;
    let (done, result) = mpsc::channel();
    let worker = engine.clone();
    thread::Builder::new()
        .spawn(move || {
            let outcome = backup::restore_owned(&path, &held.targets, &backup::Pick::World, allow_other);
            if outcome.is_ok() {
                worker.accept_world(&held.server);
            }
            drop(held);
            if !pipe {
                match &outcome {
                    Ok(count) => worker.toast(format!("Restored {count} files")),
                    Err(error) => worker.toast(format!("Restore failed: {error}")),
                }
            }
            let _ = done.send(outcome);
        })
        .map_err(|error| refuse(UNAVAILABLE, "restore_unavailable", format!("Could not start the restore: {error}")))?;
    let finished = |status: &str| {
        let mut reply = target.reply(status, RESTORE_ACTION);
        reply["backupFileName"] = json!(file);
        reply["restoreType"] = json!("world_state");
        reply
    };
    match result.recv_timeout(RESTORE_WAIT) {
        Ok(Ok(_)) => Ok(finished("restored")),
        Ok(Err(error)) if !allow_other && error.kind() == std::io::ErrorKind::PermissionDenied && error.raw_os_error().is_none() => {
            Err(refuse(CONFLICT, "backup_owner_confirmation_required", error.to_string()))
        }
        Ok(Err(error)) => Err(refuse(FAILED, "restore_failed", error.to_string())),
        Err(mpsc::RecvTimeoutError::Timeout) => Ok(finished(STARTED)),
        Err(mpsc::RecvTimeoutError::Disconnected) => Err(refuse(
            FAILED,
            "restore_failed",
            "The restore stopped before reporting its result. Check the app before starting the server.".to_string(),
        )),
    }
}

/// Why a request was turned down, and the status that says so.
#[derive(Debug)]
struct Refusal {
    status: &'static str,
    error: String,
    message: String,
    about: Value,
}

impl Refusal {
    fn body(&self) -> Value {
        let mut body = if self.about.is_object() { self.about.clone() } else { json!({}) };
        body["error"] = json!(self.error);
        if !self.message.is_empty() {
            body["message"] = json!(self.message);
        }
        body
    }
}

fn refused(status: &'static str, error: impl Into<String>) -> Refusal {
    Refusal {
        status,
        error: error.into(),
        message: String::new(),
        about: Value::Null,
    }
}

type Reply = Result<Value, Refusal>;

#[cfg(test)]
pub(crate) static BACKUP_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Both transports use the same bounded worker, owner checks and job scope.
pub(crate) fn host_backup_test(
    engine: &Arc<Engine>,
    index: usize,
    server: &Server,
    file: &str,
    query: &str,
) -> Result<Value, (String, String)> {
    recovery::test(engine, index, server, file, query).map_err(|failure| (failure.error, failure.message))
}

pub(crate) use recovery::abandon as abandon_backup_test;

/// The countdown a request asks for: none when absent, else a whole number 0 or more (a float or
/// a string of one is accepted, as other servers' tools send those). None means it can't be read.
pub(crate) fn minutes_from(value: &Value) -> Option<u32> {
    let whole = match value {
        Value::Null => 0,
        Value::Number(n) => n
            .as_u64()
            .or_else(|| n.as_f64().filter(|f| *f >= 0.0 && f.fract() == 0.0).map(|f| f as u64))?,
        Value::String(text) => text.trim().parse().ok()?,
        _ => return None,
    };
    Some(whole.min(MAX_MINUTES) as u32)
}

/// Why a server that is neither running nor stopped can't be updated now.
pub(crate) fn busy_for_update(state: Option<State>) -> String {
    match state {
        Some(State::Starting) => "The server is starting. Update it once it is running".into(),
        Some(State::Stopping) => "The server is stopping or restarting. Update it once it has stopped or is running again".into(),
        Some(State::Updating | State::Installing) => "The server is already being updated".into(),
        Some(State::Busy) => "The server is busy with other work. Update it once that is done".into(),
        _ => LIST_MOVED.into(),
    }
}

// The page uses the API's limit, the manual countdown switch and the same rounding as the worker.
fn manual_countdown(config: &crate::config::Config) -> u32 {
    if config.stop_countdown {
        crate::schedule::round_countdown(config.restart_countdown.min(MAX_MINUTES as u32))
    } else {
        0
    }
}

fn server_action(
    engine: &Arc<Engine>,
    target: Target,
    action: &str,
    body: &str,
    pipe: bool,
    auth: Option<crate::engine::RestartAuth>,
) -> Option<Reply> {
    if !SERVER_ACTIONS.contains(&action) {
        return None;
    }
    // An empty body or `null` means no options. Any options must be a JSON object.
    let parsed = if body.trim().is_empty() {
        Some(Value::Null)
    } else {
        serde_json::from_str::<Value>(body).ok().filter(|v| v.is_object() || v.is_null())
    };
    let Some(body) = parsed else {
        return Some(Err(target.refuse(
            BAD_REQUEST,
            "invalid_json",
            action,
            "The request body must be empty or a JSON object",
        )));
    };
    // No wait unless asked for. The web page asks for its own countdown.
    let Some(minutes) = minutes_from(&body["minutes"]) else {
        return Some(Err(target.refuse(
            BAD_REQUEST,
            "invalid_minutes",
            action,
            "The minutes must be a whole number, 0 or more",
        )));
    };
    let index = target.index;
    let expected = target.server.endpoint.as_str();
    let reason = body["reason"].as_str().unwrap_or("");
    let rejected = |message: String| -> Reply { Err(target.refuse(CONFLICT, format!("{action}_rejected"), action, message)) };
    // The checks below read the place, so a list that moved since gets that reason, not one about
    // whatever server is in the place now.
    if !engine.names(index, expected) {
        return Some(rejected(LIST_MOVED.to_string()));
    }
    // Each side effect checks the id again as it is reserved, so a list that shifted after the
    // lookup refuses rather than reaching the server that moved into this place.
    let outcome = |result: Result<Outcome, String>| -> Reply {
        match result {
            Ok(outcome) => Ok(target.outcome(action, outcome)),
            Err(why) => rejected(why),
        }
    };
    let rcon = |command: &str| -> Reply {
        if !single_command(command) {
            return Err(target.refuse(BAD_REQUEST, "invalid_command", action, "Use a single command of up to 4096 bytes."));
        }
        let run = match engine.active_run(index, expected) {
            Ok(run) => run,
            Err(why) => return rejected(why),
        };
        let answer = engine.rcon_kept(&run, command);
        let clean = crate::ipc::Redactor::with_live_secrets(engine.config().secret_values(), &engine.live());
        match answer {
            Ok(mut answer) => {
                answer.text = clean.text(&answer.text, usize::MAX);
                Ok(target.console_reply(action, answer))
            }
            Err(why) => Err(target.refuse(UNAVAILABLE, "rcon_unavailable", action, clean.text(&why, 4096))),
        }
    };
    let guard = || {
        if let Some(auth) = &auth {
            engine.register_restart_auth(expected, auth.clone());
        }
    };
    let stop = |after: After| -> Reply {
        if let Some(confirmed) = body.get("confirmManualCountdown") {
            if confirmed.as_bool() != Some(true) || body["minutes"].as_u64() != Some(u64::from(minutes)) {
                return Err(target.refuse(
                    BAD_REQUEST,
                    "invalid_confirmation",
                    action,
                    "Confirm the exact minutes shown in the current status",
                ));
            }
            if !engine.stop_from_dashboard(index, expected, minutes, reason, after, Some(manual_countdown), auth.clone()) {
                return rejected(
                    "The server or countdown has changed, or the action is unavailable. Check the server and confirm again.".into(),
                );
            }
            return Ok(target.outcome(action, Outcome::Started));
        }
        if engine.stop_from_dashboard(index, expected, minutes, reason, after, None, auth.clone()) {
            Ok(target.outcome(action, Outcome::Started))
        } else if engine.names(index, expected) {
            rejected(engine.stop_refusal(index, after))
        } else {
            rejected(LIST_MOVED.to_string())
        }
    };
    Some(match action {
        "start" => match engine.start_outcome_guarded(index, Some(expected), None, None, guard) {
            Ok(started) => outcome(Ok(started)),
            Err(why) => {
                if !pipe {
                    crate::engine::write_app_log(
                        &target.server.name,
                        &format!("The web page asked to start it, but it didn't start: {why}"),
                    );
                }
                rejected(why)
            }
        },
        "stop" => stop(After::Nothing),
        "restart" => stop(if pipe && body["update"] == true {
            After::UpdateRestart
        } else {
            After::Restart
        }),
        // A tool calls off an update's countdown for every server it stops only when it controls them all.
        "cancel" => match if pipe {
            engine.cancel_countdown_as_allowed(index, expected, crate::ipc::controls)
        } else {
            Ok(engine.cancel_countdown_as(index, expected))
        } {
            Ok(true) => Ok(target.outcome(action, Outcome::Completed("Countdown cancelled".to_string()))),
            Ok(false) => rejected("There is no shutdown countdown to cancel".to_string()),
            Err(()) => Err(target.refuse("403 Forbidden", "affects_hidden_server", action, crate::ipc::AFFECTS_HIDDEN_SERVER)),
        },
        // Installing downloads about 13 GB, which only the app's own Install button should start.
        "update" if pipe && !target.server.installed() => Err(target.refuse(
            CONFLICT,
            "not_installed",
            action,
            "This server isn't installed yet. Install it in the app first.",
        )),
        "update" if body.get("requireStopped").is_some_and(|v| !v.is_boolean()) => {
            Err(target.refuse(BAD_REQUEST, "invalid_confirmation", action, "Set requireStopped to true or false"))
        }
        "update" if engine.state_of(index) == Some(State::Running) => {
            // An update clicked on a stopped card did not ask permission to restart the install.
            if body["requireStopped"] == true {
                return Some(rejected(
                    "The server has started. Check its status before confirming an update.".into(),
                ));
            }
            let (requested, id) = (chrono::Local::now(), crate::config::new_id());
            let (done, finished) = mpsc::channel();
            let asked = body.get("minutes").map(|_| minutes);
            match engine.update_running_as_authorized(index, expected, asked, pipe, pipe.then_some(done), auth) {
                Ok((counted, also)) => {
                    let mut reply = target.outcome(action, Outcome::Started);
                    reply["minutes"] = json!(counted);
                    reply["restart"] = json!(true);
                    // A tool's request only gets this far when it may control every one of them.
                    reply["alsoRestarting"] = json!(also);
                    if pipe {
                        track_update(engine, expected, &id, requested, finished);
                        reply["requestedAt"] = json!(requested.to_rfc3339());
                        reply["updateId"] = json!(id);
                    }
                    Ok(reply)
                }
                Err(why) if pipe && why == crate::ipc::AFFECTS_HIDDEN_SERVER => {
                    Err(target.refuse("403 Forbidden", "affects_hidden_server", action, why))
                }
                // The server was taken out of the tool's hands meanwhile: hidden now, it isn't there for the tool at
                // all; still shown, it is the usual Watch only refusal.
                Err(why) if pipe && why == crate::ipc::NO_LONGER_ALLOWED => {
                    let shown = engine
                        .config()
                        .servers
                        .iter()
                        .find(|server| server.endpoint == expected)
                        .is_some_and(crate::ipc::visible);
                    Err(if shown {
                        target.refuse("403 Forbidden", "watch_only", action, "This server is set to Watch only.")
                    } else {
                        no_server(target.id)
                    })
                }
                Err(why) => rejected(why),
            }
        }
        "update" if engine.state_of(index) != Some(State::Stopped) => rejected(busy_for_update(engine.state_of(index))),
        "update" if pipe => {
            let (requested, id) = (chrono::Local::now(), crate::config::new_id());
            let (done, finished) = mpsc::channel();
            let result = engine.update_as(index, Some(expected), false, Some(done));
            if result.is_ok() {
                track_update(engine, expected, &id, requested, finished);
            }
            outcome(result).map(|mut reply| {
                reply["requestedAt"] = json!(requested.to_rfc3339());
                reply["updateId"] = json!(id);
                reply
            })
        }
        "update" => outcome(engine.update_as_authorized(index, Some(expected), false, None, auth)),
        "kill" => match engine.kill_as(index, expected) {
            Ok(Killed::Ended) => outcome(Ok(Outcome::Completed("Server killed".to_string()))),
            Ok(Killed::NoProcess) => outcome(Ok(Outcome::Completed(NO_PROCESS.to_string()))),
            Ok(Killed::Refused) => Err(target.refuse(
                FAILED,
                "kill_failed",
                action,
                "Windows refused to stop the server, as it was started with administrator rights",
            )),
            Err(why) => rejected(why),
        },
        "saveworld" => match engine.active_run(index, expected) {
            Err(why) => rejected(why),
            Ok(run) => match engine.request_world_save(run) {
                Ok(_) => Ok(target.save_requested()),
                Err(why) => {
                    let clean = crate::ipc::Redactor::with_live_secrets(engine.config().secret_values(), &engine.live());
                    Err(target.refuse(UNAVAILABLE, "rcon_unavailable", action, clean.text(&why, 4096)))
                }
            },
        },
        "destroy" => outcome(engine.clear_wild_dinos_as(index, expected).map(|()| Outcome::Started)),
        // An operator's full backup takes every save file and is kept until deleted by hand.
        "fullbackup" => {
            let requested = chrono::Local::now();
            outcome(engine.backup_as_at(index, Some(expected), BackupKind::Full, requested, None)).map(|mut reply| {
                if pipe {
                    reply["requestedAt"] = json!(requested.to_rfc3339());
                }
                reply
            })
        }
        _ => match body["command"].as_str().filter(|c| !c.trim().is_empty()) {
            Some(command) => rcon(command),
            None if engine.state_of(index) != Some(State::Running) => rejected("The server isn't running".to_string()),
            None => Err(target.refuse(BAD_REQUEST, "command_required", action, "Send a command")),
        },
    })
}

fn player_action(engine: &Arc<Engine>, target: Target, player: &str, action: &str, pipe: bool) -> Option<Reply> {
    if !["kick", "ban", "unban"].contains(&action) {
        return None;
    }
    let index = target.index;
    let completed = |response: Value| {
        let mut done = target.reply("completed", action);
        done["playerId"] = json!(player);
        done["response"] = response;
        done
    };
    let bad_id = || Err(target.refuse(BAD_REQUEST, "invalid_player_id", action, "A player ID has 32 letters and digits"));
    if !safe_player(player) {
        return Some(bad_id());
    }
    // As for server actions: a moved list says so before any check reads the place.
    if !engine.names(index, &target.server.endpoint) {
        return Some(Err(target.refuse(CONFLICT, format!("{action}_rejected"), action, LIST_MOVED)));
    }
    let online = engine
        .live()
        .get(index)
        .is_some_and(|entry| entry.players.iter().any(|p| p.id.eq_ignore_ascii_case(player)));
    Some(match action {
        "kick" if engine.state_of(index) != Some(State::Running) => {
            Err(target.refuse(CONFLICT, "kick_rejected", action, "The server isn't running"))
        }
        "kick" if !online => Err(target.refuse(NOT_FOUND, "player_not_found", action, "That player isn't connected to this server")),
        "kick" => match engine.active_run(index, &target.server.endpoint) {
            Err(why) => Err(target.refuse(CONFLICT, "kick_rejected", action, why)),
            Ok(run) => {
                let answer = engine.rcon_on(&run, &format!("KickPlayer {player}"));
                let secrets = engine.config().secret_values();
                let clean = crate::ipc::Redactor::with_live_secrets(secrets, &engine.live());
                match answer {
                    Ok(mut reply) => {
                        reply.text = clean.text(&reply.text, usize::MAX);
                        let mut done = target.console_reply(action, reply);
                        done["playerId"] = json!(player);
                        Ok(done)
                    }
                    Err(why) => Err(target.refuse(UNAVAILABLE, "rcon_unavailable", action, clean.text(&why, 4096))),
                }
            }
        },
        _ if !crate::banlist::valid_id(player) => bad_id(),
        _ => {
            let banning = action == "ban";
            let mode = if banning && online { "rcon" } else { "file" };
            let result = engine.change_ban_checked(index, Some(&target.server.endpoint), player, banning, pipe);
            match result {
                Ok(changed) => {
                    let mut done = completed(Value::Null);
                    done["mode"] = json!(mode);
                    done["changed"] = json!(changed);
                    done["alreadyBanned"] = json!(banning && !changed);
                    Ok(done)
                }
                Err(why) => Err(server_tools::write_refusal(target, action, why)),
            }
        }
    })
}

/// Undoes the %xx escapes in part of a web address.
pub(crate) fn decoded(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut at = 0;
    while at < bytes.len() {
        let pair = (bytes[at] == b'%')
            .then(|| text.get(at + 1..at + 3))
            .flatten()
            .and_then(|hex| u8::from_str_radix(hex, 16).ok());
        out.push(pair.unwrap_or(bytes[at]));
        at += if pair.is_some() { 3 } else { 1 };
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Servers are named by their permanent id alone. Never by number, as removing a server would hand its
/// number to the next, and never by folder, as an id that is gone, whatever form it had, could be
/// spelled like another server's folder. The place, a copy and the id come from one look at the
/// settings, and every side effect checks the id again as it is reserved.
pub(crate) fn server_index(engine: &Engine, id: &str) -> Option<(usize, Server, String)> {
    let config = engine.config();
    let servers = &config.servers;
    let name = decoded(id);
    let index = (0..servers.len()).find(|index| api_id(servers, *index) == name)?;
    Some((index, servers[index].clone(), api_id(servers, index)))
}

pub(crate) fn single_command(command: &str) -> bool {
    command.len() <= 4096 && !command.contains(['\r', '\n', '\0']) && !command.trim().is_empty()
}

#[cfg(any(target_os = "linux", test))]
fn dashboard_post(path: &str) -> bool {
    matches!(
        path_parts(path).0.as_slice(),
        [
            "api",
            "v1",
            "servers",
            _,
            "start" | "stop" | "restart" | "update" | "kill" | "cancel"
        ] | ["api", "v1", "servers", _, "players", _, "kick"]
            | ["api", "v1", "servers", _, "backups", _, "test"]
    )
}

#[cfg(test)]
fn route(request: &Request, engine: &Arc<Engine>) -> Option<Reply> {
    route_with(request, engine, false)
}

pub(crate) fn path_parts(path: &str) -> (Vec<&str>, &str) {
    let (path, query) = path.split_once('?').unwrap_or((path, ""));
    (path.split('/').filter(|p| !p.is_empty()).collect(), query)
}

#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn missing_server(id: &str) -> Value {
    no_server(id).body()
}

fn no_server(id: &str) -> Refusal {
    Refusal {
        about: json!({ "id": decoded(id) }),
        ..refused(NOT_FOUND, "server_not_found")
    }
}

/// Dispatch without HTTP authentication after IPC has checked the caller's access.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn dispatch(engine: &Arc<Engine>, method: &str, path: &str, body: &str, administrator: bool) -> (u16, Value) {
    let request = Request {
        method: method.into(),
        path: path.into(),
        auth: None,
        host: None,
        body: body.into(),
        keep_alive: false,
    };
    match route_access(&request, engine, !administrator, administrator, administrator, None) {
        Some(Ok(body)) => (
            if body["status"].as_str().is_some_and(pending_status) {
                202
            } else {
                200
            },
            body,
        ),
        Some(Err(why)) => (why.status.get(..3).and_then(|code| code.parse().ok()).unwrap_or(500), why.body()),
        None => (404, json!({ "error": "not found" })),
    }
}

#[cfg(test)]
fn route_with(request: &Request, engine: &Arc<Engine>, pipe: bool) -> Option<Reply> {
    route_access(request, engine, pipe, false, false, None)
}

fn route_access(
    request: &Request,
    engine: &Arc<Engine>,
    pipe: bool,
    administrator: bool,
    may_approve: bool,
    auth: Option<crate::engine::RestartAuth>,
) -> Option<Reply> {
    let (parts, query) = path_parts(&request.path);
    if (pipe || administrator) && request.method == "GET" {
        match parts.as_slice() {
            ["ipc", "hello"] => return Some(Ok(crate::ipc::hello(engine, administrator))),
            ["ipc", "events"] => return Some(crate::ipc::feed(engine, query, administrator).map_err(|id| no_server(&id))),
            _ => {}
        }
    }
    let tail = parts.strip_prefix(&["api", "v1"])?;
    let method = request.method.as_str();
    match (method, tail) {
        ("GET", ["status"]) => {
            let (configured, manual) = {
                let config = engine.config();
                (config.restart_countdown, manual_countdown(&config))
            };
            return Some(Ok(
                json!({ "status": "ok", "apiVersion": API_VERSION, "officialNetworkStatus": engine.official_status(), "restartCountdownMinutes": configured, "manualCountdownMinutes": manual }),
            ));
        }
        // Behind the same login as everything else, so the API's shape isn't shown to strangers.
        ("GET", ["help"]) => {
            return Some(Ok(
                json!({ "endpoints": HELP.iter().map(|(method, path, about)| json!({ "method": method, "path": path, "description": about })).collect::<Vec<_>>() }),
            ))
        }
        ("GET", ["servers"]) => {
            let latest = latest_known(engine);
            let config = engine.config();
            BuildCache::refresh(engine, &config.servers);
            let issues = engine.check_issues();
            let live = engine.live();
            let hidden = hidden_ip(engine, &config);
            // Queue positions count all maps, including ones hidden from tools.
            let waiting = if pipe { Vec::new() } else { engine.waiting_snapshot(&live) };
            let reason = if waiting.iter().any(Option::is_some) {
                engine.start_wait_reason_for(&config, &live)
            } else {
                None
            };
            let builds = lock(&engine.web_builds);
            let list: Vec<_> = config
                .tab_order()
                .into_iter()
                .filter_map(|index| {
                    if pipe && !crate::ipc::visible(&config.servers[index]) {
                        return None;
                    }
                    let entry = live.get(index)?;
                    let mut summary = server_summary(
                        &config.servers,
                        index,
                        entry,
                        hidden.as_deref(),
                        latest.as_deref(),
                        builds.get(&config.servers[index]),
                    );
                    show_waiting(&mut summary, &waiting, index, reason.as_deref());
                    if !pipe {
                        summary["attentionDetail"] = json!(attention_detail(&issues, &config, index, entry));
                    }
                    Some(summary)
                })
                .collect();
            return Some(Ok(json!(list)));
        }
        _ => {}
    }
    let ["servers", id, rest @ ..] = tail else { return None };
    if !pipe && !administrator && matches!(rest, ["log" | "health"]) {
        return None;
    }
    let Some((index, server, name)) = server_index(engine, id) else {
        return Some(Err(no_server(id)));
    };
    if pipe && !crate::ipc::visible(&server) {
        return Some(Err(no_server(id)));
    }
    let target = Target {
        index,
        id: &name,
        server: &server,
    };
    if pipe && method == "POST" && !crate::ipc::controls(&server) {
        return Some(Err(target.refuse(
            "403 Forbidden",
            "watch_only",
            rest.last().copied().unwrap_or("change"),
            "This server is set to Watch only.",
        )));
    }
    if let [action] = rest {
        if let Some(reply) = server_tools::route(engine, target, method, action, query, &request.body, pipe) {
            return Some(reply);
        }
    }
    match (method, rest) {
        ("GET", []) => Some(server_details(engine, target, pipe)),
        ("GET", ["startup"]) if !pipe => {
            let changes: Vec<_> = engine.startup_comparison(&server).into_iter().take(512).collect();
            let next_mods = crate::launch::resolved_mods(&crate::launch::arguments(&server));
            let ready_mods = engine.last_ready_mods(&server);
            let empty_mod_risk = engine.empty_mod_risk(&server);
            let Some((_, current, _)) = server_index(engine, id)
                .filter(|(_, s, _)| s.endpoint == server.endpoint && s.map == server.map && s.folder == server.folder)
            else {
                return Some(Err(no_server(id)));
            };
            let empty_start_revision = (may_approve && (administrator || auth.is_some() || crate::ipc::controls(&current)))
                .then(|| engine.empty_start_revision(&current))
                .flatten();
            Some(Ok(json!({
                "id": target.id,
                "changes": changes,
                "nextMods": next_mods,
                "readyMods": ready_mods,
                "holdEmptyMods": server.hold_empty_mods,
                "emptyModRisk": empty_mod_risk,
                "emptyStartRevision": empty_start_revision,
            })))
        }
        ("GET", [action @ ("breeding" | "calendar")]) if !pipe => {
            let result = if *action == "breeding" {
                breeding::preview(&server, query)
            } else {
                calendar::preview(engine, index, &server)
            };
            if server_index(engine, id)
                .is_none_or(|(_, s, _)| s.endpoint != server.endpoint || s.map != server.map || s.folder != server.folder)
            {
                return Some(Err(no_server(id)));
            }
            Some(
                result
                    .map(|mut value| {
                        value["id"] = target.id.into();
                        value
                    })
                    .map_err(|why| target.refuse(BAD_REQUEST, "preview_unavailable", action, why)),
            )
        }
        ("POST", ["backups", file, "test"]) if !pipe && request.body.is_empty() => {
            Some(recovery::test(engine, index, &server, &decoded(file), query))
        }
        ("GET", [action @ ("log" | "health")]) if pipe || administrator => Some(
            crate::ipc::server_read(engine, index, &server, &name, action, query, administrator)
                .ok_or_else(|| target.refuse(CONFLICT, "server_changed", action, "The server changed. Refresh the server list.")),
        ),
        ("GET", ["history"]) => Some(history(engine, target, id, query, pipe)),
        ("GET", ["backups"]) => Some(
            engine
                .backup_profile(index, &server.endpoint)
                .map(|profile| {
                    // A tool never learns of an archive made by a server it can't see.
                    let visible: Vec<_> = engine
                        .config()
                        .servers
                        .iter()
                        .filter(|s| crate::ipc::visible(s))
                        .map(|s| s.endpoint.clone())
                        .collect();
                    backups(&profile, |owner| !pipe || visible.iter().any(|id| id == owner))
                })
                .map_err(|why| target.refuse(CONFLICT, "backup_location_unknown", "list_backups", why)),
        ),
        ("POST", ["backups", file, "restore"]) => Some(match restore_confirmation(&request.body) {
            Ok(allow_other) => restore(engine, target, &decoded(file), allow_other, pipe),
            Err(why) => Err(target.refuse(BAD_REQUEST, "invalid_json", RESTORE_ACTION, why)),
        }),
        ("POST", ["players", player, action]) => player_action(engine, target, player, action, pipe),
        ("POST", [action]) => server_action(engine, target, action, &request.body, pipe, auth),
        (_, [action]) if SERVER_ACTIONS.contains(action) => Some(Err(refused(WRONG_METHOD, "method_not_allowed"))),
        _ => None,
    }
}

/// The server's players, CPU and memory over a range, read off the settings and live locks. Only times and those
/// three, as a Watch only key may read it; a failure says nothing of where the file is.
/// `asked` is the id as the request wrote it, looked up again just as the first time.
fn history(engine: &Engine, target: Target, asked: &str, query: &str, pipe: bool) -> Reply {
    let range = crate::ipc::query_value(query, "range").unwrap_or("24h");
    let seconds = crate::history::range_seconds(range)
        .ok_or_else(|| target.refuse(BAD_REQUEST, "invalid_range", "history", "Choose 1h, 24h, 7d or 30d for range."))?;
    let now = chrono::Utc::now().timestamp();
    let read = engine
        .history
        .read(&target.server.endpoint, seconds, crate::history::CHART_POINTS, now);
    // The read can take a while: a server removed, or hidden from tools, meanwhile is answered as one never there.
    let still = server_index(engine, asked)
        .is_some_and(|(_, current, _)| current.endpoint == target.server.endpoint && (!pipe || crate::ipc::visible(&current)));
    if !still {
        return Err(no_server(asked));
    }
    let chart = read.map_err(|_| {
        target.refuse(
            "503 Service Unavailable",
            "history_unavailable",
            "history",
            "The history can't be read right now. Try again in a minute.",
        )
    })?;
    let mut reply = chart.to_json(range);
    if !pipe && crate::ipc::query_value(query, "events") == Some("1") {
        reply["events"] = chart.markers.iter().map(|m| json!({"at":m.at, "label":m.description()})).collect();
    }
    reply["id"] = target.id.into();
    Ok(reply)
}

/// The page, or for HEAD only the headers a GET would get.
fn respond_page(stream: &mut impl Write, head: bool, kind: &str, page: &str) -> std::io::Result<()> {
    let body = if head { "" } else { page };
    let reply = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: {kind}\r\nCache-Control: no-store\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        page.len()
    );
    stream.write_all(reply.as_bytes())?;
    stream.flush()
}

/// Writes the reply in one piece, so over TLS it goes as few records rather than one per fragment.
fn respond(stream: &mut impl Write, status: &str, kind: &str, body: &str) -> std::io::Result<()> {
    respond_kept(stream, status, kind, body, None)
}

/// A reply that keeps the connection open for another request when `keep` offers it.
fn respond_kept(stream: &mut impl Write, status: &str, kind: &str, body: &str, keep: Option<KeepAlive>) -> std::io::Result<()> {
    let connection = match keep {
        Some(keep) => format!(
            "keep-alive\r\nKeep-Alive: timeout={}, max={}",
            keep.idle.as_secs().max(1),
            keep.left
        ),
        None => "close".into(),
    };
    let reply = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {kind}\r\nX-Content-Type-Options: nosniff\r\nCache-Control: no-store\r\nContent-Length: {}\r\nConnection: {connection}\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(reply.as_bytes())?;
    stream.flush()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::WATCH_ONLY;

    #[test]
    fn a_port_being_dragged_waits_and_a_new_port_ends_a_failed_ones_wait() {
        let start = Instant::now();
        let mut wait = BindRetry::default();
        assert!(wait.due(false, 8080, start), "the first open is at once");
        assert!(!wait.due(false, 8081, start + Duration::from_millis(100)), "a port on the way");
        assert!(!wait.due(false, 8082, start + Duration::from_millis(900)), "still moving");
        assert!(wait.due(false, 8082, start + Duration::from_millis(900) + PORT_SETTLE), "settled");
        let failed = start + Duration::from_secs(10);
        wait.failed("could not use 8082", failed);
        assert!(
            !wait.due(false, 8082, failed + Duration::from_secs(5)),
            "the same port waits out its retry"
        );
        assert!(
            !wait.due(false, 8083, failed + Duration::from_secs(6)),
            "another port settles first"
        );
        assert!(
            wait.due(false, 8083, failed + Duration::from_secs(6) + PORT_SETTLE),
            "but is not held back by the failed one's wait"
        );
        assert!(wait.due(false, 8083, failed + BIND_RETRY));
        // The live settings loop settles a port itself, so its retries don't wait a second time.
        let mut local = BindRetry {
            settled_already: true,
            ..BindRetry::default()
        };
        assert!(
            local.due(false, 9000, start) && local.due(false, 9001, start),
            "a new port is at once there"
        );
    }

    #[test]
    fn serve_opens_a_new_port_after_the_settle_even_when_the_one_before_it_failed() {
        let engine = Engine::new(
            crate::config::Config {
                servers: vec![Server::default()],
                no_save: true,
                ..Default::default()
            },
            false,
        );
        // A port something else holds, and one that is free.
        let held = TcpListener::bind("127.0.0.1:0").unwrap();
        let busy = held.local_addr().unwrap().port();
        let good = {
            let probe = TcpListener::bind("127.0.0.1:0").unwrap();
            probe.local_addr().unwrap().port()
        };
        {
            let mut config = engine.config();
            config.web_enabled = true;
            config.web_lan = false;
            config.web_password = "a-good-password-1".into();
            config.web_port = busy;
        }
        serve(engine.clone());
        std::thread::sleep(Duration::from_millis(800));
        engine.config().web_port = good;
        let start = Instant::now();
        let opened = loop {
            if std::net::TcpStream::connect_timeout(&std::net::SocketAddr::from(([127, 0, 0, 1], good)), Duration::from_millis(200)).is_ok()
            {
                break true;
            }
            if start.elapsed() > PORT_SETTLE + Duration::from_secs(4) {
                break false;
            }
            std::thread::sleep(Duration::from_millis(100));
        };
        assert!(
            opened,
            "the page was not opened on the new port within its settle: the failed port's {BIND_RETRY:?} wait was kept"
        );
    }

    #[test]
    fn connection_slots_are_capped_per_client_and_freed_on_drop() {
        let slots = Slots::new(4, 2);
        let (a, b): (IpAddr, IpAddr) = ("10.0.0.1".parse().unwrap(), "10.0.0.2".parse().unwrap());
        let first = slots.take(a).unwrap();
        let _second = slots.take(a).unwrap();
        assert!(slots.take(a).is_none(), "one address is full");
        let _other = slots.take(b).unwrap();
        drop(first);
        let _again = slots.take(a).unwrap();
        let _fourth = slots.take(b).unwrap();
        assert!(slots.take(b).is_none(), "the server is full");
        drop(_fourth);
        let held = slots.take(b).unwrap();
        let panicked = std::thread::spawn(move || {
            let _slot = held;
            panic!("a handler failed");
        });
        assert!(panicked.join().is_err());
        assert_eq!(lock(&slots.open).0, 3, "the panicking thread gave its slot back");
        assert!(slots.take(b).is_some());
    }

    #[test]
    fn minutes_must_be_a_whole_number_or_absent() {
        let read = |text: &str| minutes_from(&serde_json::from_str::<Value>(text).unwrap());
        assert_eq!(minutes_from(&Value::Null), Some(0), "absent");
        assert_eq!(read("null"), Some(0));
        assert_eq!(read("15"), Some(15));
        assert_eq!(read("15.0"), Some(15));
        assert_eq!(read("\"15\""), Some(15));
        assert_eq!(read("\" 15 \""), Some(15));
        assert_eq!(read("9999"), Some(MAX_MINUTES as u32));
        for bad in ["-1", "1.5", "\"soon\"", "true", "[]", "{}"] {
            assert_eq!(read(bad), None, "{bad}");
        }
    }

    #[test]
    fn only_unambiguous_complete_http_requests_reach_routing() {
        let read = |input: &str| read_request(&mut input.as_bytes());
        let body = r#"{"minutes":15}"#;
        let valid = format!("POST /api/v1/action HTTP/1.1\r\nContent-Length: {}\r\n\r\n{body}", body.len());
        assert_eq!(read(&valid).unwrap().body, body);
        assert!(read("POST /api/v1/action HTTP/1.1\r\n\r\n").unwrap().body.is_empty());
        for headers in [
            "Transfer-Encoding: chunked\r\n",
            "Content-Length: invalid\r\n",
            "Content-Length: 0\r\nContent-Length: 0\r\n",
            "Content-Length: 0\r\nTransfer-Encoding: chunked\r\n",
            "Content-Length: 0, 0\r\n",
            "Content-Length: +0\r\n",
            "Content-Length : 0\r\n",
            "Content-Length: 65536\r\n",
            "Content-Length: 1\r\n",
        ] {
            assert!(
                read(&format!("POST /api/v1/action HTTP/1.1\r\n{headers}\r\n")).is_err(),
                "{headers:?}"
            );
        }
        assert!(read("POST /api/v1/action HTTP/1.1\r\nContent-Length: 0\r\n").is_err());
        let header = "X-Example: 1\r\n";
        let too_many = format!("GET / HTTP/1.1\r\n{}\r\n", header.repeat(MAX_HEADER_LINES + 1));
        assert!(read(&too_many).is_err());
    }

    #[test]
    fn a_body_or_tls_write_cannot_continue_past_the_request_budget() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let mut client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (stream, _) = listener.accept().unwrap();
        let mut timed = Deadline::new(stream, REQUEST_LIMIT);
        client.write_all(b"x").unwrap();
        timed.ends = Instant::now();
        let timed_out = std::io::ErrorKind::TimedOut;
        assert_eq!(
            timed.read(&mut [0]).unwrap_err().kind(),
            timed_out,
            "even queued body bytes are late"
        );
        assert_eq!(timed.write(b"handshake").unwrap_err().kind(), timed_out);
        assert!(matches!(timed.start_response(Ok(request("GET", "/", ""))), Err(error) if error.kind() == timed_out));
        timed.write_all(b"reply").expect("response writes have their own budget");
    }

    #[test]
    fn comparing_handles_different_lengths() {
        assert!(same(b"abc", b"abc"));
        assert!(!same(b"abc", b"abcd"));
        assert!(!same(b"", b"a"));
    }

    #[test]
    fn repeated_wrong_passwords_lock_an_address_out() {
        let address: IpAddr = "203.0.113.5".parse().unwrap();
        assert!(!locked_out(address));
        for _ in 0..MAX_FAILURES {
            assert_eq!(try_login(address, true, || false), Some(false));
        }
        assert!(locked_out(address));
    }

    #[test]
    fn a_good_login_clears_the_wrong_guesses_and_parallel_guesses_are_counted_one_at_a_time() {
        let address: IpAddr = "203.0.113.17".parse().unwrap();
        for _ in 0..MAX_FAILURES - 1 {
            try_login(address, true, || false);
        }
        assert_eq!(try_login(address, true, || true), Some(true));
        assert!(
            !locked_out(address),
            "the operator got in, so a stale key from the same address isn't a lockout"
        );
        assert_eq!(try_login(address, false, || false), Some(false));
        assert!(!locked_out(address), "a request with no credentials isn't a guess");
        for _ in 0..MAX_FAILURES - 1 {
            try_login(address, true, || false);
        }
        assert_eq!(
            try_login(address, true, || true),
            Some(true),
            "the count started again from nothing"
        );
        // Eight guesses at once: only the allowed number are looked at.
        let other: IpAddr = "203.0.113.18".parse().unwrap();
        let looked_at = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let guesses: Vec<_> = (0..MAX_PER_CLIENT)
            .map(|_| {
                let looked_at = looked_at.clone();
                thread::spawn(move || {
                    try_login(other, true, || {
                        looked_at.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        false
                    })
                })
            })
            .collect();
        let refused = guesses
            .into_iter()
            .map(|guess| guess.join().unwrap())
            .filter(Option::is_none)
            .count();
        assert_eq!(
            (looked_at.load(std::sync::atomic::Ordering::SeqCst), refused),
            (MAX_FAILURES as usize, MAX_PER_CLIENT - MAX_FAILURES as usize)
        );
    }

    #[test]
    fn every_loopback_address_is_one_client() {
        let (a, b): (IpAddr, IpAddr) = ("127.0.0.2".parse().unwrap(), "127.200.3.4".parse().unwrap());
        assert_eq!(client_key(a), client_key(b));
        let lan: IpAddr = "192.168.1.9".parse().unwrap();
        assert_eq!(client_key(lan), lan);
        let slots = Slots::new(32, 2);
        let _first = slots.take(client_key(a)).unwrap();
        let _second = slots.take(client_key(b)).unwrap();
        assert!(
            slots.take(client_key("127.9.9.9".parse().unwrap())).is_none(),
            "a new 127.x address gets no new allowance"
        );
        // A wrong password from one 127.x address is counted for this PC, not for that address.
        let engine = page_engine();
        let mut reply = Vec::new();
        exchange(
            &mut reply,
            read_request(&mut "GET /api/v1/servers HTTP/1.1\r\nAuthorization: Bearer wrong\r\n\r\n".as_bytes()),
            a,
            true,
            &engine,
            &mut false,
        )
        .unwrap();
        assert!(String::from_utf8(reply).unwrap().starts_with("HTTP/1.1 401 "));
        let mut failures = lock(&FAILURES);
        assert!(failures.contains_key(&client_key(a)) && !failures.contains_key(&a));
        failures.remove(&client_key(a));
    }

    /// The page switched on with the password `secret`, on this PC only.
    fn page_engine() -> Arc<Engine> {
        Engine::new(
            crate::config::Config {
                servers: vec![Server::default()],
                web_enabled: true,
                web_password: "secret".into(),
                no_save: true,
                ..Default::default()
            },
            false,
        )
    }

    #[test]
    fn a_dashboard_that_polls_never_clears_the_guesses_made_beside_it() {
        // Both come from one address, as everyone behind a proxy on this PC does.
        let address: IpAddr = "203.0.113.19".parse().unwrap();
        assert_eq!(try_login(address, true, || true), Some(true), "the dashboard logs in");
        let looked_at = (0..20)
            .filter(|_| {
                let guess = try_login(address, true, || false).is_some();
                let _ = try_login(address, true, || true); // its next poll
                guess
            })
            .count();
        assert_eq!(
            looked_at, MAX_FAILURES as usize,
            "a guesser gets the usual few tries however often the dashboard asks"
        );
        // Each wrong one is forgotten by its own age, so one that is kept up never lasts for ever.
        let (early, late) = (Instant::now(), Instant::now() + Duration::from_secs(200));
        let mut tries = HashMap::from([(
            address,
            Tries {
                wrong: vec![early, late],
                right: Some(early),
            },
        )]);
        forget_old(&mut tries, early + LOCKOUT);
        assert!(tries[&address].wrong == [late] && tries[&address].right.is_none());
        forget_old(&mut tries, late + LOCKOUT);
        assert!(tries.is_empty());
    }

    #[test]
    fn only_a_login_asks_for_a_certificate_that_names_its_address() {
        let engine = page_engine();
        let ask = |auth: &str| {
            let mut logged_in = false;
            let wire = format!("GET /api/v1/servers HTTP/1.1\r\nAuthorization: Bearer {auth}\r\n\r\n");
            exchange(
                &mut Vec::new(),
                read_request(&mut wire.as_bytes()),
                "127.0.0.1".parse().unwrap(),
                false,
                &engine,
                &mut logged_in,
            )
            .unwrap();
            logged_in
        };
        let asked = || ADDRESS_USED.swap(false, std::sync::atomic::Ordering::AcqRel);
        let (lan, loopback) = (Ok("192.168.77.1:8766".parse().unwrap()), Ok("127.0.0.2:8766".parse().unwrap()));
        note_address(lan, ask("wrong"));
        assert!(!asked(), "anyone can connect");
        lock(&FAILURES).remove(&"127.0.0.1".parse().unwrap());
        note_address(loopback, ask("secret"));
        assert!(!asked(), "any program on this PC can use 127.0.0.2");
        note_address(Ok("192.168.77.1:8766".parse().unwrap()), ask("secret"));
        assert!(asked());
        note_address(Ok("192.168.77.1:8766".parse().unwrap()), ask("secret"));
        assert!(!asked(), "once each");
    }

    #[cfg(any(windows, target_os = "linux"))]
    #[test]
    fn a_name_the_operator_allowed_reaches_the_plain_page_and_no_other_does() {
        let engine = page_engine();
        let ask = |host: &str| {
            let mut out = Vec::new();
            exchange(
                &mut out,
                read_request(&mut format!("GET / HTTP/1.1\r\nHost: {host}\r\n\r\n").as_bytes()),
                "127.0.0.1".parse().unwrap(),
                true,
                &engine,
                &mut false,
            )
            .unwrap();
            String::from_utf8(out).unwrap()
        };
        let refused = ask("ark.example.ts.net");
        assert!(
            refused.starts_with("HTTP/1.1 421 ") && refused.contains("App settings"),
            "the answer says what to do: {refused}"
        );
        engine.config().web_hosts = "Ark.Example.ts.net, games.lan:8443 other.example".into();
        for host in [
            "ark.example.ts.net",
            "ARK.example.ts.net:443",
            "ark.example.ts.net.",
            "games.lan",
            "other.example:1",
        ] {
            assert!(ask(host).starts_with("HTTP/1.1 200 "), "{host}");
        }
        for host in [
            "evil.example",
            "example.ts.net",
            "ark.example.ts.net.evil.example",
            "xark.example.ts.net",
            "",
            ",",
        ] {
            assert!(ask(host).starts_with("HTTP/1.1 421 "), "{host:?}");
        }
        // Pasted from the address bar.
        engine.config().web_hosts = "https://Ark.example.com:8443/some/page?x=1, http://plain.example".into();
        assert!(["ark.example.com", "plain.example"]
            .iter()
            .all(|host| ask(host).starts_with("HTTP/1.1 200 ")));
        assert!(["https", "some", "page"].iter().all(|host| ask(host).starts_with("HTTP/1.1 421 ")));
        engine.config().web_hosts = "Ark.Example.ts.net, games.lan:8443 other.example".into();
        // The game's own files have no password, and only the game asks, by address.
        let mut reply = Vec::new();
        local_reply(&mut reply, &engine, "GET /adminlist/0.txt HTTP/1.1\r\nHost: ark.example.ts.net\r\n").unwrap();
        assert!(String::from_utf8(reply).unwrap().starts_with("HTTP/1.1 421 "));
        let mut saved = serde_json::to_value(&*engine.config()).unwrap();
        assert_eq!(saved["web_hosts"], "Ark.Example.ts.net, games.lan:8443 other.example");
        saved.as_object_mut().unwrap().remove("web_hosts");
        let older: crate::config::Config = serde_json::from_value(saved).unwrap();
        assert!(
            older.web_hosts.is_empty() && serde_json::to_value(&older).unwrap().get("web_hosts").is_none(),
            "a file without it loads, and gains nothing"
        );
    }

    #[test]
    fn a_position_names_a_server_only_for_a_game_that_was_started_with_it() {
        let root = std::env::temp_dir().join(format!("hub-web-net15-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let engine = live_rates_engine();
        let ini = {
            let mut config = engine.config();
            let server = &mut config.servers[0];
            server.folder = root.to_string_lossy().into_owned();
            server.manage_admins = true;
            server.admins = vec!["76561198000000001".into()];
            server.ini_dir().join("GameUserSettings.ini")
        };
        std::fs::create_dir_all(ini.parent().unwrap()).unwrap();
        let paths = ["/adminlist/0.txt", "/dynamicconfig/0.ini", "/livetuning/0.json"];
        let served = || paths.map(|path| local_file(&engine, path).is_ok());
        assert_eq!(served(), [true; 3], "a server with no name of its own is known by its place");
        engine.config().servers[0].endpoint = "abcdef".into();
        // Started by this version: its settings file holds its own name.
        std::fs::write(
            &ini,
            "[ServerSettings]\nAdminListURL=\"http://127.0.0.1:8765/adminlist/abcdef.txt\"\n",
        )
        .unwrap();
        assert_eq!(
            served(),
            [false; 3],
            "any program on this PC could read every admin list by counting"
        );
        assert!(local_file(&engine, "/adminlist/abcdef.txt").is_ok());
        // Started by an older version and still running: it keeps what it was given until its next start.
        std::fs::write(&ini, "[ServerSettings]\nCustomDynamicConfigUrl=\"http://127.0.0.1:8765/dynamicconfig/0.ini\"\nCustomLiveTuningUrl=\"http://127.0.0.1:8765/livetuning/0.json\"\nAdminListURL=\"http://127.0.0.1:8765/adminlist/0.txt\"\n").unwrap();
        assert_eq!(served(), [true; 3], "a running game keeps its live settings");
        engine.live()[0].state = State::Stopped;
        assert_eq!(
            local_file(&engine, "/adminlist/0.txt").err(),
            Some(NOT_FOUND),
            "nothing running asks for it"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    fn page_reply(wire: &str, plain: bool) -> String {
        let mut out = Vec::new();
        exchange(
            &mut out,
            read_request(&mut wire.as_bytes()),
            "127.0.0.1".parse().unwrap(),
            plain,
            &engine(),
            &mut false,
        )
        .unwrap();
        String::from_utf8(out).unwrap()
    }

    #[test]
    fn a_plain_page_and_the_local_files_answer_only_to_this_pcs_own_names() {
        for host in [
            None,
            Some("localhost:8080"),
            Some("LOCALHOST"),
            Some("127.0.0.1:8765"),
            Some("[::1]:8080"),
            Some("192.168.1.5"),
            Some("app.localhost:1"),
        ] {
            assert!(host_allowed(host, ""), "{host:?}");
        }
        for host in [
            "evil.example",
            "evil.example:8080",
            "127.0.0.1.evil.example:8080",
            "localhost.evil.example",
            "",
        ] {
            assert!(!host_allowed(Some(host), ""), "{host:?}");
        }
        let rebound = "GET / HTTP/1.1\r\nHost: evil.example:8080\r\n\r\n";
        assert!(
            page_reply(rebound, true).starts_with("HTTP/1.1 421 "),
            "a site that rebound its name to this PC gets nothing"
        );
        let api = "GET /api/v1/servers HTTP/1.1\r\nHost: evil.example\r\nAuthorization: Bearer x\r\n\r\n";
        assert!(page_reply(api, true).starts_with("HTTP/1.1 421 "));
        assert!(
            page_reply(rebound, false).starts_with("HTTP/1.1 200 "),
            "across the network the certificate already stops that, and a DNS name may be used"
        );
        let engine = live_rates_engine();
        let mut reply = Vec::new();
        local_reply(&mut reply, &engine, "GET /adminlist/0.txt HTTP/1.1\r\nHost: evil.example:8765\r\n").unwrap();
        assert!(String::from_utf8(reply).unwrap().starts_with("HTTP/1.1 421 "));
        let mut reply = Vec::new();
        local_reply(&mut reply, &engine, "GET /adminlist/0.txt HTTP/1.1\r\nHost: 127.0.0.1:8765\r\n").unwrap();
        assert!(
            String::from_utf8(reply).unwrap().starts_with("HTTP/1.1 200 "),
            "the game asks by address"
        );
    }

    #[test]
    fn the_page_answers_a_query_string_index_html_and_head() {
        for wire in [
            "GET /?v=2 HTTP/1.1\r\n\r\n",
            "GET /index.html HTTP/1.1\r\n\r\n",
            "GET /? HTTP/1.1\r\n\r\n",
        ] {
            let reply = page_reply(wire, true);
            assert!(
                reply.starts_with("HTTP/1.1 200 OK\r\n") && reply.ends_with(PAGE.as_str()),
                "{wire:?}"
            );
            assert!(reply.contains("\r\nCache-Control: no-store\r\n"));
        }
        let head = page_reply("HEAD / HTTP/1.1\r\n\r\n", true);
        assert!(head.starts_with("HTTP/1.1 200 OK\r\n") && head.contains(&format!("Content-Length: {}\r\n", PAGE.len())));
        assert!(head.ends_with("\r\n\r\n"), "headers only");
        assert!(head.contains("\r\nCache-Control: no-store\r\n"));
        let policy = head
            .lines()
            .find_map(|line| line.strip_prefix("Content-Security-Policy: "))
            .unwrap();
        for rule in [
            "default-src 'none'",
            "frame-ancestors 'none'",
            "base-uri 'none'",
            "form-action 'none'",
            "connect-src 'self'",
            "img-src data:",
        ] {
            assert!(policy.split("; ").any(|directive| directive == rule), "{rule}");
        }
        assert_eq!(PAGE.matches("<script>").count(), 1);
        assert!(policy.contains("script-src 'sha256-"));
        let get = page_reply("GET / HTTP/1.1\r\n\r\n", true);
        assert!(get.contains(&format!("\r\nContent-Security-Policy: {policy}\r\n")));
        assert!(
            page_reply("GET /api/v1/status HTTP/1.1\r\n\r\n", true).starts_with("HTTP/1.1 403 "),
            "the API is still behind its settings and login"
        );
    }

    #[test]
    fn a_port_in_use_is_told_with_what_to_do() {
        let held = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = held.local_addr().unwrap().port();
        let why = Listener::open(false, false, port).err().unwrap();
        assert_eq!(
            why,
            format!("The web page could not use port {port}: another program on this PC already uses it. Choose another port, or close that program")
        );
        let other = port_failure("Live settings", 5, &std::io::Error::other("no such address"));
        assert_eq!(other, "Live settings could not use port 5: no such address. Choose another port");
    }

    #[test]
    fn a_busy_port_is_told_once_and_a_new_choice_is_tried_once_it_has_settled() {
        let t = Instant::now();
        let mut retry = BindRetry::default();
        assert!(retry.due(false, 8080, t));
        assert!(retry.failed("The web page could not use port 8080", t), "the first failure is news");
        assert!(!retry.due(false, 8080, t + Duration::from_secs(10)), "not yet");
        assert!(retry.due(false, 8080, t + BIND_RETRY));
        assert!(
            !retry.failed("The web page could not use port 8080", t + BIND_RETRY),
            "the same words again only keep the notice"
        );
        assert!(retry.failed("Another reason", t + BIND_RETRY), "other words are news");
        // The operator picks another port: it is tried when it has settled (a port being dragged passes through
        // others), not when the old one's wait is over. The two asserts below wait for that.
        assert!(!retry.due(false, 9090, t + BIND_RETRY));
        assert!(retry.due(false, 9090, t + BIND_RETRY + PORT_SETTLE));
        assert!(retry.failed("The web page could not use port 9090", t + BIND_RETRY + PORT_SETTLE));
        assert!(!retry.due(false, 9090, t + BIND_RETRY + PORT_SETTLE + Duration::from_secs(1)));
        let switched = t + BIND_RETRY + PORT_SETTLE + Duration::from_secs(2);
        assert!(!retry.due(true, 9090, switched));
        assert!(
            retry.due(true, 9090, switched + PORT_SETTLE),
            "so is the network switch, once it has settled"
        );
        retry.opened();
        assert!(retry.due(true, 9090, t));
    }

    #[test]
    fn a_blank_or_null_body_means_no_options_as_in_0_1_0() {
        let engine = ided(&["a"]);
        let error = |body: &str| match route(&request("POST", "/api/v1/servers/a/kill", body), &engine).unwrap() {
            Ok(_) => String::new(),
            Err(refused) => refused.error,
        };
        for body in ["", " \r\n", "null", " null\n"] {
            assert_ne!(error(body), "invalid_json", "{body:?}");
        }
        for body in ["[]", "5", "\"x\"", "{bad", "true"] {
            assert_eq!(error(body), "invalid_json", "{body:?}");
        }
    }

    #[test]
    fn one_servers_build_is_current_on_the_first_look_and_after_an_update() {
        let root = std::env::temp_dir().join(format!("hub-web-dif305-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("steamapps")).unwrap();
        let installed = |build: &str| {
            std::fs::write(
                root.join("steamapps").join("appmanifest_2430930.acf"),
                format!("\"AppState\"\n{{\n\t\"buildid\"\t\t\"{build}\"\n}}\n"),
            )
            .unwrap()
        };
        let engine = engine();
        {
            let mut config = engine.config();
            config.servers[0].folder = root.to_string_lossy().into_owned();
            config.servers[0].endpoint = "abc".into();
        }
        let look = || {
            route(&request("GET", "/api/v1/servers/abc", ""), &engine)
                .unwrap()
                .unwrap_or_else(|_| panic!("refused"))["installedBuild"]
                .clone()
        };
        installed("100");
        assert_eq!(look(), "100", "the first look after the app starts");
        installed("200");
        lock(&engine.web_builds)
            .folders
            .values_mut()
            .for_each(|sample| sample.read = Instant::now().checked_sub(DETAILS_FRESH).unwrap());
        assert_eq!(look(), "200", "just after an update");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_backups_owner_is_read_once_per_file_version() {
        let root = crate::paths::scratch("owner");
        let path = root.join("a.zip");
        crate::backup::zip_of(&path, [("x", b"hello")], None, zip::write::SimpleFileOptions::default());
        assert_eq!(archive_owner(&path).unwrap(), None);
        let meta = std::fs::metadata(&path).unwrap();
        // Same size and time, but no longer a zip: only an answer kept from before can still succeed.
        std::fs::write(&path, vec![0u8; meta.len() as usize]).unwrap();
        std::fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(meta.modified().unwrap())
            .unwrap();
        assert_eq!(archive_owner(&path).unwrap(), None, "answered without opening the archive again");
        std::fs::write(&path, b"a different file altogether").unwrap();
        assert!(archive_owner(&path).is_err(), "a changed file is read again");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_countdown_under_way_is_shown_and_can_be_cancelled_from_the_api() {
        let engine = ided(&["a"]);
        let post = |engine: &Arc<Engine>| route(&request("POST", "/api/v1/servers/a/cancel", ""), engine).unwrap();
        assert_eq!(post(&engine).unwrap_err().status, CONFLICT, "nothing to cancel");
        {
            let mut live = engine.live();
            live[0].state = State::Stopping;
            live[0].countdown = Some(42);
        }
        let list = route(&request("GET", "/api/v1/servers", ""), &engine).unwrap().unwrap();
        assert_eq!(list[0]["countdownSeconds"], 42);
        let status = route(&request("GET", "/api/v1/status", ""), &engine).unwrap().unwrap();
        assert_eq!(status["restartCountdownMinutes"], engine.config().restart_countdown);
        assert_eq!(post(&engine).unwrap()["status"], "completed");
        assert!(
            engine.live()[0].cancel.load(std::sync::atomic::Ordering::Relaxed),
            "the countdown was called off"
        );
        assert!(
            route(&request("GET", "/api/v1/servers/a/cancel", ""), &engine).unwrap().is_err(),
            "only POST"
        );
    }

    #[test]
    fn a_password_the_page_cant_send_is_named_at_setup() {
        for fine in ["", "correct horse battery", "Sym-bols!~{}", &crate::config::random_password()] {
            assert_eq!(unsendable_password(fine), None, "{fine:?}");
        }
        for unsendable in ["pässwort", "密码密码", "tab\there", "emoji\u{1F995}"] {
            assert!(
                unsendable_password(unsendable).unwrap().contains("English letters"),
                "{unsendable:?}"
            );
        }
        assert!(
            unsendable_password(&"x".repeat(MAX_PASSWORD + 1)).unwrap().contains("too long"),
            "far inside the request limit"
        );
        assert_eq!(unsendable_password(&"x".repeat(MAX_PASSWORD)), None);
        for padded in [" leading", "trailing ", " both "] {
            assert!(unsendable_password(padded).unwrap().contains("start and end"), "{padded:?}");
        }
        // The page applies the same rule before it sends anything.
        assert!(PAGE.contains(r"/^[\x20-\x7E]*$/"));
    }

    #[test]
    fn password_rules() {
        assert_eq!(authorised(Some("Bearer secret"), "admin", "secret", &[]), Some(CONTROL));
        assert!(authorised(Some("Bearer wrong!"), "admin", "secret", &[]).is_none());
        assert!(authorised(None, "admin", "secret", &[]).is_none());
        assert!(
            authorised(Some("Bearer "), "admin", "", &[]).is_none(),
            "an empty password must never match"
        );
    }

    #[test]
    fn named_keys_work_until_revoked() {
        let mut config = crate::config::Config::default();
        assert!(crate::config::new_api_key("  ").is_none(), "a key needs a description");
        let key = crate::config::new_api_key("Monitoring").unwrap();
        assert_eq!((key.description.as_str(), key.key.len(), key.last_used), ("Monitoring", 32, 0));
        let bearer = format!("Bearer {}", key.key);
        config.api_keys.push(key);
        assert_eq!(
            authorised(Some(&bearer), "admin", "secret", &config.api_keys),
            Some(WATCH_ONLY),
            "a key works beside a password"
        );
        assert_eq!(authorised(Some(&bearer), "admin", "", &config.api_keys), Some(WATCH_ONLY));
        assert_eq!(
            authorised(Some("Bearer secret"), "admin", "secret", &config.api_keys),
            Some(CONTROL),
            "the password still works"
        );
        assert!(authorised(Some("Bearer not-the-key"), "admin", "secret", &config.api_keys).is_none());
        assert!(
            authorised(Some("Bearer "), "admin", "secret", &[ApiKey::default()]).is_none(),
            "an empty key never matches"
        );
        config.api_keys.clear();
        assert!(
            authorised(Some(&bearer), "admin", "secret", &config.api_keys).is_none(),
            "a revoked key is refused"
        );
    }

    #[test]
    fn an_accepted_request_is_checked_against_the_settings_as_they_are_now() {
        let mut config = crate::config::Config {
            web_enabled: true,
            web_password: "secret".into(),
            web_user: "admin".into(),
            ..Default::default()
        };
        let (header, local, lan) = (
            Some("Bearer secret"),
            std::net::IpAddr::from([127, 0, 0, 1]),
            std::net::IpAddr::from([192, 168, 1, 5]),
        );
        assert_eq!(permitted(&config, local, header), Some(CONTROL));
        assert!(permitted(&config, lan, header).is_none(), "LAN access is off");
        config.web_lan = true;
        config.web_password = "a much longer secret".into();
        assert!(
            permitted(&config, lan, header).is_none(),
            "the password changed after the request was accepted"
        );
        assert!(peer_allowed(&config, lan), "LAN is on, so this peer is a policy match");
        config.web_lan = false;
        assert!(!peer_allowed(&config, lan), "a policy refusal is not a wrong password");
        config.web_lan = true;
        config.web_enabled = false;
        assert!(
            permitted(&config, local, Some("Bearer a much longer secret")).is_none(),
            "remote access was switched off"
        );
    }

    #[test]
    fn a_bound_address_that_is_the_public_one_is_masked_when_hidden() {
        let servers = vec![Server {
            multihome_ip: "203.0.113.9".into(),
            ..Server::default()
        }];
        let live = Live::default();
        assert_eq!(
            server_summary(&servers, 0, &live, Some("203.0.113.9"), None, None)["boundIp"],
            "*.*.*.*"
        );
        assert_eq!(server_summary(&servers, 0, &live, None, None, None)["boundIp"], "203.0.113.9");
        assert_eq!(
            server_summary(&servers, 0, &live, Some("198.51.100.1"), None, None)["boundIp"],
            "203.0.113.9"
        );
    }

    #[test]
    fn status_shows_the_port_and_address_the_launch_options_set() {
        let servers = vec![Server {
            port: 7777,
            multihome_ip: "10.0.0.5".into(),
            extra_args: "?Port=7790 -MultiHome=10.0.0.6".into(),
            ..Server::default()
        }];
        let summary = server_summary(&servers, 0, &Live::default(), None, None, None);
        assert_eq!(
            (summary["port"].clone(), summary["boundIp"].clone()),
            (json!(7790), json!("10.0.0.6"))
        );
    }

    #[test]
    fn a_key_is_checked_in_constant_time_and_blank_keys_are_never_made() {
        assert!(crate::config::new_api_key("   ").is_none(), "an empty description is refused");
        let key = crate::config::new_api_key("  Dashboard ").unwrap();
        assert_eq!((key.description.as_str(), key.key.len(), key.last_used), ("Dashboard", 32, 0));
        assert!(same(key.key.as_bytes(), key.key.as_bytes()) && !same(key.key.as_bytes(), b"short"));
    }

    #[test]
    fn help_lists_every_action() {
        let engine = engine();
        let help = route(&request("GET", "/api/v1/help", ""), &engine).unwrap().unwrap().to_string();
        assert!(SERVER_ACTIONS.iter().all(|a| help.contains(a)));
        assert!(HELP.iter().all(|(_, path, _)| path.starts_with("/api/v1/")));
    }

    #[test]
    fn username_and_password_logins_work() {
        // "admin:secret"
        assert_eq!(authorised(Some("Basic YWRtaW46c2VjcmV0"), "admin", "secret", &[]), Some(CONTROL));
        assert!(authorised(Some("Basic YWRtaW46c2VjcmV0"), "other", "secret", &[]).is_none());
        assert!(authorised(Some("Basic !!!"), "admin", "secret", &[]).is_none());
        assert_eq!(from_base64("aGk=").unwrap(), b"hi");
    }

    /// Serves one connection on loopback with the page's own handler.
    fn one_connection(
        engine: Arc<Engine>,
        tls: Option<Arc<rustls::ServerConfig>>,
        limit: Duration,
    ) -> (std::net::SocketAddr, thread::JoinHandle<std::io::Result<()>>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = thread::spawn(move || {
            let (stream, _) = listener.accept()?;
            stream.set_write_timeout(Some(limit))?;
            handle(stream, tls, limit, &engine)
        });
        (address, server)
    }

    #[cfg(windows)]
    #[test]
    #[ignore = "requires Docker Desktop running Linux containers"]
    fn linux_client_reads_windows_hub_over_https() {
        let identity = crate::tls::tests::throwaway();
        let tls = identity.server_config().unwrap();
        let password = crate::config::random_password();
        let config = crate::config::Config {
            servers: vec![Server::default()],
            web_enabled: true,
            web_lan: true,
            web_password: password.clone(),
            ..Default::default()
        };
        let engine = Engine::new(config, false);
        let (address, server) = one_connection(engine, Some(tls), REQUEST_LIMIT);
        let certificate = crate::secure::to_hex(&identity.certificate);
        let client = r#"
import http.client, json, os, socket, ssl, sys
tls = ssl.create_default_context(cadata=bytes.fromhex(sys.argv[2]))
with socket.create_connection(("host.docker.internal", int(sys.argv[1])), timeout=10) as tcp:
    with tls.wrap_socket(tcp, server_hostname="localhost") as conn:
        password = os.environ["HUB_TEST_API_PASSWORD"]
        conn.sendall(f"GET /api/v1/status HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer {password}\r\nConnection: close\r\n\r\n".encode())
        response = http.client.HTTPResponse(conn)
        response.begin()
        assert response.status == 200, response.status
        assert json.load(response)["status"] == "ok"
"#;
        let output = std::process::Command::new("docker")
            .args([
                "run",
                "--rm",
                "-e",
                "HUB_TEST_API_PASSWORD",
                "python@sha256:9ef1a599f863231c3d91e941389bfdc4a2d6070557243d54df1a4e57015b960e",
                "python3",
                "-c",
                client,
                &address.port().to_string(),
                &certificate,
            ])
            .env("HUB_TEST_API_PASSWORD", password)
            .output()
            .expect("start Linux HTTPS client");
        assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
        server.join().unwrap().unwrap();
    }

    /// A client that trusts only this certificate.
    fn trusting(certificate: &[u8]) -> Arc<rustls::ClientConfig> {
        let mut roots = rustls::RootCertStore::empty();
        roots.add(rustls::pki_types::CertificateDer::from(certificate.to_vec())).unwrap();
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        Arc::new(
            rustls::ClientConfig::builder_with_provider(provider)
                .with_safe_default_protocol_versions()
                .unwrap()
                .with_root_certificates(roots)
                .with_no_client_auth(),
        )
    }

    fn https(address: std::net::SocketAddr, name: &str, client: Arc<rustls::ClientConfig>, request: &str) -> std::io::Result<String> {
        let name = rustls::pki_types::ServerName::try_from(name.to_string()).unwrap();
        let connection = rustls::ClientConnection::new(client, name).map_err(std::io::Error::other)?;
        let socket = TcpStream::connect(address)?;
        socket.set_read_timeout(Some(Duration::from_secs(10)))?;
        let mut stream = rustls::StreamOwned::new(connection, socket);
        stream.write_all(request.as_bytes())?;
        let mut reply = String::new();
        stream.read_to_string(&mut reply)?;
        Ok(reply)
    }

    #[test]
    fn https_round_trip_with_the_pages_certificate() {
        let identity = crate::tls::tests::throwaway();
        let tls = identity.server_config().unwrap();
        let password = "a long enough password";
        let config = crate::config::Config {
            servers: vec![Server::default()],
            web_enabled: true,
            web_lan: true,
            web_password: password.into(),
            ..Default::default()
        };
        let engine = Engine::new(config, false);
        for name in ["localhost", "127.0.0.1"] {
            let (address, server) = one_connection(engine.clone(), Some(tls.clone()), REQUEST_LIMIT);
            let request = format!("GET /api/v1/status HTTP/1.1\r\nHost: {name}\r\nAuthorization: Bearer {password}\r\n\r\n");
            let reply = https(address, name, trusting(&identity.certificate), &request).unwrap();
            assert!(
                reply.starts_with("HTTP/1.1 200 OK\r\n") && reply.contains("\"status\":\"ok\""),
                "{name}: {reply}"
            );
            server.join().unwrap().unwrap();
        }
        // A browser given some other certificate refuses it at the handshake, before any password is sent.
        let other = crate::tls::tests::throwaway();
        let (address, server) = one_connection(engine.clone(), Some(tls), REQUEST_LIMIT);
        assert!(https(address, "localhost", trusting(&other.certificate), "GET / HTTP/1.1\r\n\r\n").is_err());
        assert!(server.join().unwrap().is_err());
    }

    #[test]
    fn plain_http_to_the_encrypted_port_fails_cleanly() {
        let tls = crate::tls::tests::throwaway().server_config().unwrap();
        let (address, server) = one_connection(engine(), Some(tls.clone()), REQUEST_LIMIT);
        let mut socket = TcpStream::connect(address).unwrap();
        socket.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        socket
            .write_all(b"GET /api/v1/servers HTTP/1.1\r\nAuthorization: Bearer secret\r\n\r\n")
            .unwrap();
        let mut reply = String::new();
        socket.read_to_string(&mut reply).unwrap();
        assert!(
            reply.starts_with("HTTP/1.1 400 Bad Request\r\n") && reply.contains("https://"),
            "{reply}"
        );
        assert!(!reply.contains("\"id\""), "nothing from the API over plain HTTP");
        server.join().unwrap().unwrap();
        // Bytes that are neither HTTP nor a TLS hello end the connection with no answer, once its limit is up.
        let (address, server) = one_connection(engine(), Some(tls), Duration::from_secs(1));
        let mut socket = TcpStream::connect(address).unwrap();
        socket.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        socket.write_all(&[0x16, 3, 1, 0, 4, 9, 9, 9, 9]).unwrap();
        let mut reply = Vec::new();
        let _ = socket.read_to_end(&mut reply);
        assert!(!reply.starts_with(b"HTTP/"));
        assert!(server.join().unwrap().is_err());
    }

    #[test]
    fn a_stalled_handshake_gives_its_connection_up() {
        let tls = crate::tls::tests::throwaway().server_config().unwrap();
        for sent in [&[][..], &[0x16][..]] {
            let (address, server) = one_connection(engine(), Some(tls.clone()), Duration::from_millis(300));
            let mut socket = TcpStream::connect(address).unwrap();
            socket.write_all(sent).unwrap();
            let started = Instant::now();
            assert!(server.join().unwrap().is_err(), "{sent:?}");
            assert!(started.elapsed() < Duration::from_secs(5), "{sent:?}");
        }
    }

    const POOL_PASSWORD: &str = "a long enough password";

    fn password_engine() -> Arc<Engine> {
        Engine::new(
            crate::config::Config {
                servers: vec![Server::default()],
                web_enabled: true,
                web_lan: true,
                web_password: POOL_PASSWORD.into(),
                ..Default::default()
            },
            false,
        )
    }

    /// Serves one TLS connection with the given limits and pools.
    fn one_pooled_connection(
        engine: Arc<Engine>,
        tls: Arc<rustls::ServerConfig>,
        limits: Limits,
        pools: ConnectionPools,
    ) -> (std::net::SocketAddr, thread::JoinHandle<std::io::Result<()>>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = thread::spawn(move || {
            let (stream, _) = listener.accept()?;
            handle_connection(stream, Some(tls), limits, &engine, &pools, None)
        });
        (address, server)
    }

    fn kept_stream(address: std::net::SocketAddr, certificate: &[u8]) -> rustls::StreamOwned<rustls::ClientConnection, TcpStream> {
        let name = rustls::pki_types::ServerName::try_from("localhost").unwrap();
        let connection = rustls::ClientConnection::new(trusting(certificate), name).unwrap();
        let socket = TcpStream::connect(address).unwrap();
        socket.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        rustls::StreamOwned::new(connection, socket)
    }

    /// Reads one reply by its Content-Length, leaving the connection open for the next.
    fn read_reply(stream: &mut impl Read) -> String {
        let mut head = Vec::new();
        let mut byte = [0];
        while !head.ends_with(b"\r\n\r\n") {
            stream.read_exact(&mut byte).unwrap();
            head.push(byte[0]);
        }
        let head = String::from_utf8(head).unwrap();
        let length = head
            .lines()
            .find_map(|line| {
                line.to_ascii_lowercase()
                    .strip_prefix("content-length:")
                    .map(|n| n.trim().parse().unwrap())
            })
            .unwrap();
        let mut body = vec![0; length];
        stream.read_exact(&mut body).unwrap();
        head + &String::from_utf8(body).unwrap()
    }

    fn ask(path: &str, close: bool) -> String {
        let close = if close { "Connection: close\r\n" } else { "" };
        format!("GET {path} HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer {POOL_PASSWORD}\r\n{close}\r\n")
    }

    #[test]
    fn host_routes_keep_a_tls_connection_for_a_bounded_number_of_requests() {
        let identity = crate::tls::tests::throwaway();
        let tls = identity.server_config().unwrap();
        let limits = Limits {
            request: REQUEST_LIMIT,
            idle: Duration::from_secs(5),
            requests: 4,
        };
        let (address, server) = one_pooled_connection(password_engine(), tls.clone(), limits, ConnectionPools::new());
        let mut stream = kept_stream(address, &identity.certificate);
        for left in [3, 2] {
            stream.write_all(ask("/api/host/1/unknown", false).as_bytes()).unwrap();
            let reply = read_reply(&mut stream);
            assert!(reply.starts_with("HTTP/1.1 404 Not Found\r\n"), "{reply}");
            assert!(
                reply.contains(&format!("Connection: keep-alive\r\nKeep-Alive: timeout=5, max={left}\r\n")),
                "{reply}"
            );
        }
        // The old routes keep their one request per connection.
        stream.write_all(ask("/api/v1/status", false).as_bytes()).unwrap();
        let reply = read_reply(&mut stream);
        assert!(
            reply.starts_with("HTTP/1.1 200 OK\r\n") && reply.contains("Connection: close\r\n"),
            "{reply}"
        );
        server.join().unwrap().unwrap();

        // The last request a connection may serve, and a client that asks to close, both close.
        for (limits, close) in [(Limits { requests: 1, ..limits }, false), (limits, true)] {
            let (address, server) = one_pooled_connection(password_engine(), tls.clone(), limits, ConnectionPools::new());
            let mut stream = kept_stream(address, &identity.certificate);
            stream.write_all(ask("/api/host/1/unknown", close).as_bytes()).unwrap();
            let reply = read_reply(&mut stream);
            assert!(reply.contains("Connection: close\r\n"), "{reply}");
            server.join().unwrap().unwrap();
        }

        // A kept connection left idle is closed and its thread ends.
        let idle = Limits {
            idle: Duration::from_millis(300),
            ..limits
        };
        let (address, server) = one_pooled_connection(password_engine(), tls, idle, ConnectionPools::new());
        let mut stream = kept_stream(address, &identity.certificate);
        stream.write_all(ask("/api/host/1/unknown", false).as_bytes()).unwrap();
        assert!(read_reply(&mut stream).contains("Connection: keep-alive\r\n"));
        let started = Instant::now();
        server.join().unwrap().unwrap();
        assert!(started.elapsed() < Duration::from_secs(5));
        let mut rest = Vec::new();
        let _ = stream.read_to_end(&mut rest);
        assert!(rest.is_empty());
    }

    #[test]
    fn a_kept_connection_takes_pipelined_host_requests_but_never_a_body_without_its_length() {
        let identity = crate::tls::tests::throwaway();
        let tls = identity.server_config().unwrap();
        let limits = Limits::new(REQUEST_LIMIT);
        // Two host requests sent together are both answered on the one connection.
        let (address, server) = one_pooled_connection(password_engine(), tls.clone(), limits, ConnectionPools::new());
        let mut stream = kept_stream(address, &identity.certificate);
        let pair = ask("/api/host/1/unknown", false) + &ask("/api/host/1/unknown", true);
        stream.write_all(pair.as_bytes()).unwrap();
        let first = read_reply(&mut stream);
        assert!(
            first.starts_with("HTTP/1.1 404 Not Found\r\n") && first.contains("Connection: keep-alive\r\n"),
            "{first}"
        );
        let second = read_reply(&mut stream);
        assert!(
            second.starts_with("HTTP/1.1 404 Not Found\r\n") && second.contains("Connection: close\r\n"),
            "{second}"
        );
        server.join().unwrap().unwrap();

        // Bytes after a request that did not say where it ends are refused, as on the shipped listener. The old routes
        // never take a following request, and a host POST must give its length before one may follow it.
        let auth = format!("Host: localhost\r\nAuthorization: Bearer {POOL_PASSWORD}\r\n");
        for request in [
            format!("POST /api/v1/servers/unknown/restart HTTP/1.1\r\n{auth}\r\n{{\"minutes\":5}}"),
            format!("POST /api/host/1/unknown HTTP/1.1\r\n{auth}\r\n{{\"minutes\":5}}"),
            format!("POST /api/host/1/unknown HTTP/1.1\r\n{auth}\r\n") + &ask("/api/host/1/unknown", true),
            format!("GET /api/v1/status HTTP/1.1\r\n{auth}\r\n") + &ask("/api/v1/status", true),
            format!("GET /api/host/1/unknown HTTP/1.1\r\n{auth}Connection: close\r\n\r\n") + &ask("/api/host/1/unknown", true),
        ] {
            let (address, server) = one_pooled_connection(password_engine(), tls.clone(), limits, ConnectionPools::new());
            let reply = https(address, "localhost", trusting(&identity.certificate), &request).unwrap();
            assert!(
                reply.starts_with(&format!("HTTP/1.1 {BAD_REQUEST}\r\n")) && reply.contains("invalid_request_framing"),
                "{request}: {reply}"
            );
            server.join().unwrap().unwrap();
        }
        // A host POST that gives its length may be followed by the next request.
        let (address, server) = one_pooled_connection(password_engine(), tls, limits, ConnectionPools::new());
        let mut stream = kept_stream(address, &identity.certificate);
        let post = format!("POST /api/host/1/unknown HTTP/1.1\r\n{auth}Content-Length: 2\r\n\r\n{{}}");
        stream.write_all((post + &ask("/api/host/1/unknown", true)).as_bytes()).unwrap();
        let reply = read_reply(&mut stream);
        assert!(reply.contains("Connection: keep-alive\r\n"), "{reply}");
        let reply = read_reply(&mut stream);
        assert!(reply.contains("Connection: close\r\n"), "{reply}");
        server.join().unwrap().unwrap();
    }

    #[test]
    fn dashboard_mutations_are_limited_to_page_controls() {
        for command in ["settings", "schedule", "destroy", "rcon", "players/user/ban", "restore"] {
            assert!(!dashboard_post(&format!("/api/v1/servers/a/{command}")));
        }
        for command in ["start", "restart", "stop", "kill", "cancel", "update", "players/user/kick"] {
            assert!(dashboard_post(&format!("/api/v1/servers/a/{command}")));
        }
        assert!(single_command("ListPlayers"));
        for input in ["a\nb", "a\rb", "a\0b", &"a".repeat(4097)] {
            assert!(!single_command(input));
        }
    }

    #[test]
    fn only_get_and_post_keep_a_host_route_connection() {
        let identity = crate::tls::tests::throwaway();
        let tls = identity.server_config().unwrap();
        for method in ["HEAD", "PUT", "DELETE", "OPTIONS"] {
            let (address, server) =
                one_pooled_connection(password_engine(), tls.clone(), Limits::new(REQUEST_LIMIT), ConnectionPools::new());
            let mut stream = kept_stream(address, &identity.certificate);
            let request =
                format!("{method} /api/host/1/unknown HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer {POOL_PASSWORD}\r\n\r\n");
            stream.write_all(request.as_bytes()).unwrap();
            let reply = read_reply(&mut stream);
            assert!(
                reply.contains("Connection: close\r\n") && !reply.contains("Keep-Alive"),
                "{method}: {reply}"
            );
            server.join().unwrap().unwrap();
        }
    }

    #[test]
    fn a_full_pool_answers_429_with_retry_after_and_the_other_pool_still_serves() {
        let identity = crate::tls::tests::throwaway();
        let tls = identity.server_config().unwrap();
        let pools = ConnectionPools::with_limits((1, 1), (1, 1));
        let local = IpAddr::from([127, 0, 0, 1]);
        for (full, refused, served) in [
            (&pools.legacy, "/api/v1/status", "/api/host/1/unknown"),
            (&pools.host, "/api/host/1/unknown", "/api/v1/status"),
        ] {
            let held = full.take(local).unwrap();
            let (address, server) = one_pooled_connection(password_engine(), tls.clone(), Limits::new(REQUEST_LIMIT), pools.clone());
            let reply = https(address, "localhost", trusting(&identity.certificate), &ask(refused, true)).unwrap();
            assert!(reply.starts_with("HTTP/1.1 429 Too Many Requests\r\n"), "{refused}: {reply}");
            assert!(reply.contains(&format!("Retry-After: {POOL_RETRY_AFTER_SECS}\r\n")), "{reply}");
            server.join().unwrap().unwrap();
            let (address, server) = one_pooled_connection(password_engine(), tls.clone(), Limits::new(REQUEST_LIMIT), pools.clone());
            let reply = https(address, "localhost", trusting(&identity.certificate), &ask(served, true)).unwrap();
            assert!(!reply.starts_with("HTTP/1.1 429"), "{served}: {reply}");
            server.join().unwrap().unwrap();
            drop(held);
            let (address, server) = one_pooled_connection(password_engine(), tls.clone(), Limits::new(REQUEST_LIMIT), pools.clone());
            let reply = https(address, "localhost", trusting(&identity.certificate), &ask(refused, true)).unwrap();
            assert!(!reply.starts_with("HTTP/1.1 429"), "a freed slot serves again: {reply}");
            server.join().unwrap().unwrap();
        }
        assert_eq!(lock(&pools.legacy.open).0 + lock(&pools.host.open).0, 0, "every slot came back");
    }

    #[test]
    fn wrong_or_malformed_operator_tokens_count_toward_the_lockout() {
        let address: IpAddr = "203.0.113.40".parse().unwrap();
        // A well-formed token that matches no key, then a malformed one that is checked as a password.
        for _ in 0..MAX_FAILURES - 1 {
            assert_eq!(try_login_with_operator(address, true, true, false, || false), Some(false));
        }
        assert_eq!(try_login(address, true, || false), Some(false));
        assert!(locked_out(address));
        assert_eq!(
            try_login_with_operator(address, true, true, false, || panic!("checked a password")),
            None
        );
        assert_eq!(try_login(address, true, || panic!("checked a password while locked out")), None);
        assert_eq!(
            try_login_with_operator(address, true, true, true, || panic!("checked a password")),
            Some(true),
            "a valid operator key still works from a locked-out address"
        );
    }

    #[test]
    fn an_open_listener_swaps_in_a_renewed_certificate() {
        let (old, new) = (Arc::new(crate::tls::tests::throwaway()), Arc::new(crate::tls::tests::throwaway()));
        let mut listener = Listener::bind(IpAddr::from([127, 0, 0, 1]), 0, Some(old.server_config().unwrap())).unwrap();
        listener.identity = Some(old.clone());
        let now = chrono::Utc::now().timestamp();
        assert!(listener.refresh(Ok((new.clone(), new.server_config().unwrap())), now));
        assert_eq!(listener.identity.as_ref().unwrap().fingerprint, new.fingerprint);
        let in_use = listener.tls.clone().unwrap();
        assert!(listener.refresh(Ok((new.clone(), new.server_config().unwrap())), now));
        assert!(
            Arc::ptr_eq(&in_use, listener.tls.as_ref().unwrap()),
            "the same certificate isn't rebuilt"
        );
        // New connections are answered with the renewed one.
        let (address, server) = one_connection(engine(), listener.tls.clone(), REQUEST_LIMIT);
        assert!(https(address, "localhost", trusting(&new.certificate), "GET / HTTP/1.1\r\n\r\n")
            .unwrap()
            .starts_with("HTTP/1.1 200 OK\r\n"));
        server.join().unwrap().unwrap();
        // When no new one can be had, a certificate still in date carries on and a lapsed one closes the page.
        assert!(listener.refresh(Err(std::io::Error::other("can't save")), now));
        listener.identity = Some(Arc::new(crate::tls::tests::expired()));
        assert!(!listener.refresh(Err(std::io::Error::other("can't save")), now));
    }

    #[test]
    fn a_check_started_for_an_earlier_listener_is_never_applied() {
        let (old, stale, current) = (
            Arc::new(crate::tls::tests::throwaway()),
            Arc::new(crate::tls::tests::throwaway()),
            Arc::new(crate::tls::tests::throwaway()),
        );
        let earlier = Listener::bind(IpAddr::from([127, 0, 0, 1]), 0, Some(old.server_config().unwrap())).unwrap();
        let mut listener = Listener::bind(IpAddr::from([127, 0, 0, 1]), 0, Some(current.server_config().unwrap())).unwrap();
        listener.identity = Some(current.clone());
        assert_ne!(earlier.generation, listener.generation, "each opening is told apart");
        let now = chrono::Utc::now().timestamp();
        // The earlier listener's check finishes after this one opened, with a certificate for its old addresses.
        assert!(listener.refresh_from(earlier.generation, Ok((stale.clone(), stale.server_config().unwrap())), now));
        assert_eq!(
            listener.identity.as_ref().unwrap().fingerprint,
            current.fingerprint,
            "a stale check changes nothing"
        );
        // Nor does a stale failure close it.
        listener.identity = Some(Arc::new(crate::tls::tests::expired()));
        assert!(listener.refresh_from(earlier.generation, Err(std::io::Error::other("can't save")), now));
        listener.identity = Some(current.clone());
        // Its own check is applied.
        assert!(listener.refresh_from(listener.generation, Ok((stale.clone(), stale.server_config().unwrap())), now));
        assert_eq!(listener.identity.as_ref().unwrap().fingerprint, stale.fingerprint);
    }

    #[test]
    fn a_slow_certificate_check_never_holds_up_the_listener() {
        let (answer, stalled) = mpsc::channel::<()>();
        let pending = check_certificate(move || {
            let _ = stalled.recv_timeout(Duration::from_secs(10)); // a name lookup that stalls
            Err(std::io::Error::other("the lookup timed out"))
        });
        // Had the call waited for the lookup, its answer would be here by now.
        assert!(
            matches!(pending.try_recv(), Err(mpsc::TryRecvError::Empty)),
            "the loop carries on while it runs"
        );
        answer.send(()).unwrap();
        assert!(
            pending.recv_timeout(Duration::from_secs(10)).unwrap().is_err(),
            "the answer still arrives to be swapped in"
        );
    }

    #[test]
    fn a_client_that_wont_read_cannot_hold_the_reply() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let mut client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (stream, _) = listener.accept().unwrap();
        let limit = Duration::from_millis(300);
        let mut timed = Deadline::new(stream, limit);
        timed.start_response(Ok(request("GET", "/", ""))).unwrap();
        timed.write_all(b"HTTP/1.1 200 OK\r\n").unwrap();
        // Windows takes a lot into its buffers on loopback, so what is checked is the socket's own limit,
        // on the handle that writes: Windows keeps it per handle, so the one set on `stream` never reached it.
        assert!(
            timed.stream.write_timeout().unwrap().is_some_and(|left| left <= limit),
            "a blocked write waits only for what is left of the reply's time"
        );
        thread::sleep(limit + Duration::from_millis(50));
        assert_eq!(
            timed.write_all(b"more").unwrap_err().kind(),
            std::io::ErrorKind::TimedOut,
            "the reply's time is used up"
        );
        // Reads cannot reset the response budget.
        client.write_all(b"x").unwrap();
        timed.ends = Instant::now() + REQUEST_LIMIT; // the request's own time is a separate limit
        timed.read_exact(&mut [0u8; 1]).unwrap();
        assert_eq!(timed.write_all(b"again").unwrap_err().kind(), std::io::ErrorKind::TimedOut);
    }

    #[test]
    fn the_network_is_never_offered_plain_http() {
        for host in [IpAddr::from([0, 0, 0, 0]), IpAddr::from([192, 168, 1, 5])] {
            assert_eq!(
                Listener::bind(host, 0, None).err().map(|e| e.kind()),
                Some(std::io::ErrorKind::PermissionDenied),
                "{host}"
            );
        }
        let local = Listener::bind(IpAddr::from([127, 0, 0, 1]), 0, None).unwrap();
        assert!(local.tls.is_none());
        // Plain HTTP still works on this PC alone.
        let address = local.socket.local_addr().unwrap();
        let mut client = TcpStream::connect(address).unwrap();
        client.write_all(b"GET / HTTP/1.1\r\n\r\n").unwrap();
        let accepted = loop {
            match local.socket.accept() {
                Ok((stream, _)) => break stream,
                Err(_) => thread::sleep(Duration::from_millis(10)),
            }
        };
        accepted.set_nonblocking(false).unwrap();
        handle(accepted, None, REQUEST_LIMIT, &engine()).unwrap();
        let mut reply = String::new();
        client.read_to_string(&mut reply).unwrap();
        assert!(reply.starts_with("HTTP/1.1 200 OK\r\n"));
    }

    fn request(method: &str, path: &str, body: &str) -> Request {
        Request {
            method: method.into(),
            path: path.into(),
            auth: None,
            host: None,
            body: body.into(),
            keep_alive: false,
        }
    }

    #[test]
    fn pipe_reads_are_unavailable_over_rest() {
        let engine = engine();
        let id = api_id(&engine.config().servers, 0);
        for path in [
            "/ipc/hello".into(),
            "/ipc/events".into(),
            format!("/api/v1/servers/{id}/log"),
            format!("/api/v1/servers/{id}/health"),
        ] {
            assert!(route(&request("GET", &path, ""), &engine).is_none(), "{path}");
        }
    }

    // The Linux dashboard controls running servers. Configuration changes there
    // require the host API, even for the dashboard password or a Control key.
    fn check_mod_write(engine: &Engine, reply: &str, expected: &[u64]) {
        if cfg!(target_os = "linux") {
            assert!(
                reply.starts_with("HTTP/1.1 403 Forbidden\r\n") && reply.contains("permission_required"),
                "{reply}"
            );
            assert!(engine.config().servers[0].mods.is_empty());
        } else {
            assert!(reply.starts_with("HTTP/1.1 200 OK\r\n"), "{reply}");
            assert_eq!(engine.config().servers[0].mods, expected);
        }
    }

    #[test]
    fn server_management_rest_requires_login_and_respects_the_platform_permissions() {
        let engine = Engine::new(
            crate::config::Config {
                servers: vec![Server {
                    tool_access: 0,
                    ..Server::default()
                }],
                web_enabled: true,
                web_lan: true,
                web_password: "fixture-rest-password".into(),
                cli_enabled: false,
                no_save: true,
                ..Default::default()
            },
            false,
        );
        let id = api_id(&engine.config().servers, 0);
        let path = format!("/api/v1/servers/{id}/mods");
        let send = |auth: Option<&str>| {
            let mut request = request("POST", &path, r#"{"add":[101]}"#);
            request.auth = auth.map(str::to_owned);
            request.host = Some("localhost".into());
            let mut reply = Vec::new();
            exchange(&mut reply, Ok(request), "192.0.2.49".parse().unwrap(), true, &engine, &mut false).unwrap();
            String::from_utf8(reply).unwrap()
        };
        assert!(send(None).starts_with("HTTP/1.1 401 Unauthorized\r\n"));
        assert!(engine.config().servers[0].mods.is_empty());
        check_mod_write(&engine, &send(Some("Bearer fixture-rest-password")), &[101]);
    }

    const KEYS_PASSWORD: &str = "fixture-keys-password";

    /// The page open to the network with a password and two keys: `(engine, watch key, control key)`.
    fn keyed_engine() -> (Arc<Engine>, String, String) {
        let watch = crate::config::new_api_key("Dashboard").unwrap();
        let control = ApiKey {
            access: CONTROL,
            ..crate::config::new_api_key("Bot").unwrap()
        };
        let keys = (watch.key.clone(), control.key.clone());
        let engine = Engine::new(
            crate::config::Config {
                servers: vec![Server::default()],
                web_enabled: true,
                web_lan: true,
                web_password: KEYS_PASSWORD.into(),
                api_keys: vec![watch, control],
                no_save: true,
                ..Default::default()
            },
            false,
        );
        (engine, keys.0, keys.1)
    }

    /// One request through the real request path, as `peer` sends it with `token` as the Bearer.
    fn send_as(engine: &Arc<Engine>, peer: &str, plain: bool, method: &str, path: &str, token: &str) -> String {
        let mut request = request(method, path, "{}");
        request.auth = Some(format!("Bearer {token}"));
        request.host = Some("localhost".into());
        let mut reply = Vec::new();
        exchange(&mut reply, Ok(request), peer.parse().unwrap(), plain, engine, &mut false).unwrap();
        String::from_utf8(reply).unwrap()
    }

    fn watch_refused(reply: &str) -> bool {
        reply.starts_with("HTTP/1.1 403 Forbidden\r\n") && reply.contains("\"error\":\"watch_only\"") && reply.contains("Watch only")
    }

    #[test]
    fn changes_over_the_web_are_noted_by_the_keys_name_and_nothing_that_was_sent() {
        let (engine, watch, control) = keyed_engine();
        engine.config().api_keys.iter_mut().for_each(|key| {
            key.description = if key.access == CONTROL { "Phone" } else { "Wall screen" }.into();
        });
        let peer = "198.51.100.62";
        let id = api_id(&engine.config().servers, 0);
        let recent = || {
            let tools = lock(&engine.tools);
            tools.recent.iter().map(|event| event.text.clone()).collect::<Vec<_>>()
        };
        send_as(&engine, peer, true, "GET", "/api/v1/servers", &control);
        send_as(
            &engine,
            peer,
            true,
            "POST",
            &format!("/api/v1/servers/{id}/backups/x.zip/test"),
            &control,
        );
        assert!(recent().is_empty(), "reading changes nothing");
        send_as(&engine, peer, true, "POST", &format!("/api/v1/servers/{id}/kill"), &watch);
        assert!(
            recent()[0].ends_with("Refused kill (watch_only) from access key \"Wall screen\" through the web"),
            "{}",
            recent()[0]
        );
        let mut typed = request("POST", &format!("/api/v1/servers/{id}/rcon"), r#"{"command":"SetSecret hunter2"}"#);
        typed.auth = Some(format!("Bearer {control}"));
        typed.host = Some("localhost".into());
        exchange(&mut Vec::new(), Ok(typed), peer.parse().unwrap(), true, &engine, &mut false).unwrap();
        assert!(recent()[0].contains("rcon"), "{}", recent()[0]);
        assert!(recent()[0].contains("access key \"Phone\""), "{}", recent()[0]);
        send_as(&engine, peer, false, "POST", "/api/host/1/bulk/stop-all/execute", &watch);
        assert!(recent()[0].starts_with("Refused bulk stop-all (watch_only)"), "{}", recent()[0]);
        let all = recent().join("\n");
        assert!(
            !all.contains("hunter2") && !all.contains(control.as_str()) && !all.contains(watch.as_str()),
            "{all}"
        );
    }

    #[test]
    fn every_listed_change_is_one_the_activity_record_names() {
        let (engine, ..) = keyed_engine();
        for (_, path, _) in HELP
            .iter()
            .filter(|(method, path, _)| *method == "POST" && !path.ends_with("/test"))
        {
            let (head, last) = path.rsplit_once('/').unwrap();
            for action in last.trim_matches(['{', '}']).split('|') {
                let request = request("POST", &format!("{head}/{action}"), "");
                assert!(requested_change(&engine, &request, String::new).is_some(), "{head}/{action}");
            }
        }
    }

    #[test]
    fn reg_f3_a_watch_only_key_reads_but_changes_nothing_on_either_surface() {
        let (engine, watch, control) = keyed_engine();
        let peer = "198.51.100.61";
        for (key, access) in [(&watch, "watch"), (&control, "control")] {
            let reply = send_as(&engine, peer, true, "GET", "/api/v1/servers", key);
            assert!(reply.contains(&format!("\r\nX-Hub-Access: {access}\r\n")));
        }
        let id = api_id(&engine.config().servers, 0);
        let player = "0123456789abcdef0123456789abcdef";
        // Every POST the API lists, with each of the commands one line stands for.
        let mut posts: Vec<String> = HELP
            .iter()
            .filter(|(method, ..)| *method == "POST")
            .flat_map(|(_, path, _)| {
                let path = path
                    .replace("{id}", &id)
                    .replace("{file}", "backup.zip")
                    .replace("{player}", player);
                match path.rsplit_once('/') {
                    Some((head, last)) if last.starts_with('{') => last
                        .trim_matches(['{', '}'])
                        .split('|')
                        .map(|action| format!("{head}/{action}"))
                        .collect(),
                    _ => vec![path],
                }
            })
            .collect();
        for named in ["update", "wipe", "kill", "start", "restart"] {
            assert!(posts.contains(&format!("/api/v1/servers/{id}/{named}")), "{named} is walked");
        }
        // A route nobody has written yet is refused the same way.
        posts.push(format!("/api/v1/servers/{id}/something-new"));
        for path in &posts {
            let reply = send_as(&engine, peer, true, "POST", path, &watch);
            assert!(watch_refused(&reply), "POST {path}: {reply}");
        }
        for method in ["PUT", "DELETE", "PATCH", "OPTIONS"] {
            let path = format!("/api/v1/servers/{id}/stop");
            assert!(watch_refused(&send_as(&engine, peer, true, method, &path, &watch)), "{method}");
        }
        // Every POST of the host API, over the encrypted page as a remote Hub sends it.
        let p = "/api/host/1/profiles/x";
        let host_posts = [
            "/api/host/1/settings/edit".to_string(),
            "/api/host/1/profiles/import/preview".into(),
            "/api/host/1/profiles/import/execute".into(),
            "/api/host/1/profiles/create".into(),
            "/api/host/1/jobs/x/cancel".into(),
            "/api/host/1/questions/x/answer".into(),
            "/api/host/1/bulk/stop-all/preview".into(),
            "/api/host/1/bulk/stop-all/execute".into(),
            "/api/host/1/bulk/restart-all/preview".into(),
            "/api/host/1/bulk/restart-all/execute".into(),
            "/api/host/1/bulk/update-all/preview".into(),
            "/api/host/1/bulk/update-all/execute".into(),
            "/api/host/1/bulk/kill-all/preview".into(),
            "/api/host/1/bulk/kill-all/execute".into(),
            "/api/host/1/transfers".into(),
            "/api/host/1/transfers/x/chunk".into(),
            "/api/host/1/transfers/x/finalize".into(),
            "/api/host/1/transfers/x/cancel".into(),
            "/api/host/1/queue/cancel".into(),
            "/api/host/1/steamcmd/setup".into(),
            "/api/host/1/bot/commands".into(),
            "/api/host/1/settings/links/test".into(),
            "/api/host/1/cache/validate".into(),
            "/api/host/1/cache/stop".into(),
            "/api/host/1/cache/delete/preview".into(),
            "/api/host/1/cache/delete/execute".into(),
            "/api/host/1/public-address/refresh".into(),
            "/api/host/1/settings/history/restore/preview".into(),
            "/api/host/1/settings/history/restore/execute".into(),
            "/api/host/1/something-new".into(),
        ]
        .into_iter()
        .chain(
            [
                "countdown/cancel",
                "server-api/install",
                "server-api/remove/preview",
                "server-api/remove/execute",
                "import-files/preview",
                "import-files/execute",
                "edit",
                "rename",
                "start",
                "update",
                "stop",
                "restart",
                "kill/preview",
                "kill/execute",
                "checks/c/fix",
                "mods/add",
                "mods/remove",
                "mods/update",
                "mods/copy",
                "mods/import",
                "mods/clean/preview",
                "mods/clean/execute",
                "mods/reset/preview",
                "mods/reset/execute",
                "mods/delete-cache/preview",
                "mods/delete-cache/execute",
                "backups/create",
                "backups/player-search",
                "backups/restore/preview",
                "backups/restore/execute",
                "backups/undo-restore/preview",
                "backups/undo-restore/execute",
                "wipe/preview",
                "wipe/execute",
                "backups/prune/preview",
                "backups/prune/execute",
                "players/kick",
                "players/ban",
                "players/unban",
                "players/message",
                "players/whitelist",
                "bans",
                "admins",
                "rcon",
                "ini",
                "folder",
                "copy",
                "settings-copy",
                "move/preview",
                "move/execute",
                "remove/preview",
                "remove/execute",
                "backups/players/restore/preview",
                "backups/players/restore/execute",
                "backups/settings/restore/preview",
                "backups/settings/restore/execute",
                "backups/players/delete/preview",
                "backups/players/delete/execute",
                "backups/settings/delete/preview",
                "backups/settings/delete/execute",
                "backups/settings/create",
                "backups/folder/preview",
                "backups/folder/execute",
                "queue/cancel",
                "update/cancel",
                "live/refresh",
                "branch/public",
            ]
            .map(|rest| format!("{p}/{rest}")),
        );
        for path in host_posts {
            let reply = send_as(&engine, peer, false, "POST", &path, &watch);
            assert!(watch_refused(&reply), "POST {path}: {reply}");
        }
        assert!(engine.config().servers[0].mods.is_empty(), "nothing changed");
        // Reads of /api/v1 still answer.
        for path in [
            "/api/v1/servers".to_string(),
            format!("/api/v1/servers/{id}"),
            format!("/api/v1/servers/{id}/mods"),
            "/api/v1/help".into(),
        ] {
            let reply = send_as(&engine, peer, true, "GET", &path, &watch);
            assert!(reply.starts_with("HTTP/1.1 200 OK\r\n"), "GET {path}: {reply}");
        }
        assert!(!watch_refused(&send_as(&engine, peer, true, "HEAD", "/api/v1/servers", &watch)));
        // A watch key that is refused a change is not a wrong password, however often it asks.
        assert!(lock(&FAILURES)
            .get(&peer.parse().unwrap())
            .is_none_or(|tries| tries.wrong.is_empty()));
        assert!(send_as(&engine, peer, true, "GET", "/api/v1/servers", &watch).starts_with("HTTP/1.1 200 OK\r\n"));
        lock(&FAILURES).remove(&peer.parse().unwrap());
    }

    #[test]
    fn reg_f3_a_watch_only_key_never_reaches_the_host_api() {
        let (engine, watch, control) = keyed_engine();
        let peer = "198.51.100.65";
        let id = "fixture-profile";
        let reads = [
            ("GET", "/api/host/1/profiles".to_string()),
            ("GET", format!("/api/host/1/profiles/{id}?include=settings")),
            ("GET", format!("/api/host/1/profiles/{id}/logs")),
            ("GET", format!("/api/host/1/profiles/{id}/ini?file=game")),
            ("GET", "/api/host/capabilities".into()),
            ("HEAD", "/api/host/1/profiles".into()),
        ];
        for plain in [true, false] {
            for (method, path) in &reads {
                let reply = send_as(&engine, peer, plain, method, path, &watch);
                assert!(
                    watch_refused(&reply) && reply.contains("needs a key set to Control"),
                    "{method} {path}: {reply}"
                );
            }
        }
        // A Control key and the password are let through to the host API as before, which on this transport says
        // to use the encrypted page.
        for token in [control.as_str(), KEYS_PASSWORD] {
            for (method, path) in &reads {
                let reply = send_as(&engine, peer, true, method, path, token);
                assert!(reply.starts_with("HTTP/1.1 421 "), "{method} {path}: {reply}");
                if *method == "GET" {
                    assert!(reply.contains("local_transport_required"), "{method} {path}: {reply}");
                }
            }
        }
        let api = api_id(&engine.config().servers, 0);
        assert!(send_as(&engine, peer, true, "GET", &format!("/api/v1/servers/{api}"), &watch).starts_with("HTTP/1.1 200 OK\r\n"));
        lock(&FAILURES).remove(&peer.parse().unwrap());
    }

    #[test]
    fn reg_f3_control_keys_and_the_password_keep_dashboard_rights_and_a_new_level_applies_at_once() {
        let (engine, _, control) = keyed_engine();
        let peer = "198.51.100.62";
        let id = api_id(&engine.config().servers, 0);
        let mods = format!("/api/v1/servers/{id}/mods");
        let add = |token: &str, id: u64| {
            let mut request = request("POST", &mods, &format!("{{\"add\":[{id}]}}"));
            request.auth = Some(format!("Bearer {token}"));
            request.host = Some("localhost".into());
            let mut reply = Vec::new();
            exchange(&mut reply, Ok(request), peer.parse().unwrap(), true, &engine, &mut false).unwrap();
            String::from_utf8(reply).unwrap()
        };
        check_mod_write(&engine, &add(&control, 101), &[101]);
        check_mod_write(&engine, &add(KEYS_PASSWORD, 102), &[101, 102]);
        // Past the gate to the host API on both counts.
        for token in [control.as_str(), KEYS_PASSWORD] {
            let reply = send_as(&engine, peer, true, "POST", "/api/host/1/profiles/x/wipe/execute", token);
            assert!(reply.contains("local_transport_required"), "{reply}");
        }
        // Set to Watch only in the settings: the very next request has it.
        engine.config().api_keys[1].access = WATCH_ONLY;
        assert!(watch_refused(&add(&control, 103)));
        assert!(send_as(&engine, peer, true, "GET", &mods, &control).starts_with("HTTP/1.1 200 OK\r\n"));
        engine.config().api_keys[1].access = CONTROL;
        check_mod_write(&engine, &add(&control, 103), &[101, 102, 103]);
        lock(&FAILURES).remove(&peer.parse().unwrap());
    }

    #[test]
    fn reg_f3_a_secret_saved_twice_gets_its_lowest_level_in_either_order() {
        let twin = |access: u8| ApiKey {
            key: "fixture-twin-key".into(),
            access,
            ..ApiKey::default()
        };
        let bearer = Some("Bearer fixture-twin-key");
        for order in [[WATCH_ONLY, CONTROL], [CONTROL, WATCH_ONLY]] {
            let keys = order.map(twin);
            assert_eq!(authorised(bearer, "admin", "secret", &keys), Some(WATCH_ONLY), "{order:?}");
        }
        // A row that can't be used neither lowers a usable one nor stands in for it.
        for order in [[0, CONTROL], [CONTROL, 0]] {
            assert_eq!(authorised(bearer, "admin", "secret", &order.map(twin)), Some(CONTROL), "{order:?}");
        }
        assert!(authorised(bearer, "admin", "secret", &[twin(0), twin(7)]).is_none());
        assert_eq!(
            authorised(
                Some("Bearer secret"),
                "admin",
                "secret",
                &[ApiKey {
                    key: "secret".into(),
                    ..twin(WATCH_ONLY)
                }]
            ),
            Some(CONTROL),
            "a key that is also the web password is whoever holds the password"
        );
    }

    #[test]
    fn reg_f3_a_key_from_before_levels_retains_dashboard_control_through_the_request_path() {
        // A key as an earlier version saved it: sealed, with no level.
        let sealed = serde_json::to_value(crate::config::Config {
            api_keys: vec![ApiKey {
                key: "fixture-older-key".into(),
                ..ApiKey::default()
            }],
            ..Default::default()
        })
        .unwrap()["api_keys"][0]["key"]
            .clone();
        let old = json!({
            "servers": [{}], "web_enabled": true, "web_lan": true, "web_password": "", "no_save": true,
            "api_keys": [{ "description": "Bot", "key": sealed, "created": 1700000000, "last_used": 0 }],
        });
        let mut config: crate::config::Config = serde_json::from_value(old).unwrap();
        assert_eq!(
            (config.api_keys[0].key.as_str(), config.api_keys[0].access),
            ("fixture-older-key", CONTROL)
        );
        (config.web_password, config.no_save) = (KEYS_PASSWORD.into(), true);
        let engine = Engine::new(config, false);
        let peer = "198.51.100.64";
        let id = api_id(&engine.config().servers, 0);
        let mut request = request("POST", &format!("/api/v1/servers/{id}/mods"), r#"{"add":[104]}"#);
        request.auth = Some("Bearer fixture-older-key".into());
        request.host = Some("localhost".into());
        let mut reply = Vec::new();
        exchange(&mut reply, Ok(request), peer.parse().unwrap(), true, &engine, &mut false).unwrap();
        let reply = String::from_utf8(reply).unwrap();
        check_mod_write(&engine, &reply, &[104]);
        lock(&FAILURES).remove(&peer.parse().unwrap());
    }

    #[test]
    fn reg_f3_a_lower_level_applies_to_the_next_request_on_a_kept_connection() {
        let identity = crate::tls::tests::throwaway();
        let limits = Limits {
            request: REQUEST_LIMIT,
            idle: Duration::from_secs(5),
            requests: 4,
        };
        let (engine, _, control) = keyed_engine();
        let (address, server) = one_pooled_connection(engine.clone(), identity.server_config().unwrap(), limits, ConnectionPools::new());
        let mut stream = kept_stream(address, &identity.certificate);
        // A host route nobody has written, so the reply comes before the host's own state is opened.
        let wire =
            format!("POST /api/host/1/unknown HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer {control}\r\nContent-Length: 0\r\n\r\n");
        stream.write_all(wire.as_bytes()).unwrap();
        let first = read_reply(&mut stream);
        assert!(
            first.starts_with("HTTP/1.1 404 ") && first.contains("Connection: keep-alive\r\n"),
            "{first}"
        );
        engine.config().api_keys[1].access = WATCH_ONLY;
        stream.write_all(wire.as_bytes()).unwrap();
        let second = read_reply(&mut stream);
        assert!(watch_refused(&second), "the same connection's next request: {second}");
        server.join().unwrap().unwrap();
    }

    #[test]
    fn reg_f3_a_key_without_a_level_it_can_use_is_refused_everything() {
        let (engine, watch, _) = keyed_engine();
        let peer = "198.51.100.63";
        for level in [0, 7] {
            engine.config().api_keys[0].access = level;
            for method in ["GET", "POST"] {
                let reply = send_as(&engine, peer, true, method, "/api/v1/servers", &watch);
                assert!(
                    reply.starts_with("HTTP/1.1 401 Unauthorized\r\n"),
                    "level {level} {method}: {reply}"
                );
            }
            let keys = engine.config().api_keys.clone();
            assert!(authorised(Some(&format!("Bearer {watch}")), "admin", "", &keys).is_none());
            note_key_use(&engine, Some(&format!("Bearer {watch}")));
            assert_eq!(engine.config().api_keys[0].last_used, 0, "a key that can't get in is never used");
        }
        lock(&FAILURES).remove(&peer.parse().unwrap());
    }

    fn engine() -> Arc<Engine> {
        Engine::new(
            crate::config::Config {
                servers: vec![Server::default()],
                ..Default::default()
            },
            false,
        )
    }

    #[test]
    fn startup_read_is_bound_to_the_server_and_legacy_edits_cannot_change_the_hold() {
        let engine = engine();
        let id = api_id(&engine.config().servers, 0);
        let path = format!("/api/v1/servers/{id}");
        let get = || route(&request("GET", &format!("{path}/startup"), ""), &engine).unwrap().unwrap();
        let before = get();
        assert_eq!(before["id"], id);
        assert_eq!(before["holdEmptyMods"], false);
        assert!(before["readyMods"].is_null());
        assert_eq!(before["emptyModRisk"], false);
        let set = |body: &str| route(&request("POST", &format!("{path}/mods"), body), &engine).unwrap();
        assert!(set(r#"{"holdEmptyMods":true,"add":[9]}"#).is_err());
        assert!(set(r#"{"holdEmptyMods":true,"force":true}"#).is_err());
        assert!(set(r#"{"holdEmptyMods":true}"#).is_err());
        assert!(engine.server(0).unwrap().mods.is_empty());
        assert_eq!(get()["holdEmptyMods"], false);
    }

    #[test]
    fn a_tool_schedule_edit_is_checked_against_the_schedule_it_changes() {
        let control = (crate::config::TOOL_ACCESS.len() - 1) as u8;
        let folder = std::env::temp_dir().join(crate::config::new_id()).to_string_lossy().into_owned();
        let servers = [("one", control), ("hidden", 0)].map(|(endpoint, tool_access)| Server {
            endpoint: endpoint.into(),
            folder: folder.clone(),
            tool_access,
            ..Server::default()
        });
        let engine = Engine::new(
            crate::config::Config {
                cli_enabled: true,
                cli_allow_risky: true,
                no_save: true,
                servers: servers.into(),
                ..Default::default()
            },
            false,
        );
        let id = api_id(&engine.config().servers, 0);
        let edit = |checked: &Server, fields: Value| {
            let target = Target {
                index: 0,
                id: &id,
                server: checked,
            };
            server_tools::route(
                &engine,
                target,
                "POST",
                "schedule",
                "",
                &json!({ "fields": fields }).to_string(),
                true,
            )
            .unwrap()
            .map(|_| ())
            .map_err(|refusal| refusal.error)
        };
        // As the route checked the server, before the app armed a wipe.
        let checked = engine.server(0).unwrap();
        engine.config().servers[0].next_wipe = Some("2040-01-01".into());
        assert_eq!(
            edit(&checked, json!({ "restart_time": "04:00" })),
            Err("confirmation_required".into())
        );
        assert_eq!(engine.server(0).unwrap().restart_time, Server::default().restart_time);
        // Auto start with auto update on can update the install the hidden server shares, whenever auto update came on.
        engine.config().servers[0].next_wipe = None;
        let checked = engine.server(0).unwrap();
        engine.config().servers[0].auto_update = true;
        assert_eq!(edit(&checked, json!({ "auto_start": true })), Err("affects_hidden_server".into()));
        assert!(!engine.server(0).unwrap().auto_start);
        engine.config().servers[1].tool_access = control;
        assert_eq!(edit(&engine.server(0).unwrap(), json!({ "auto_start": true })), Ok(()));
    }

    #[test]
    fn rest_settings_read_has_no_tool_size_limit() {
        let engine = engine();
        let root = std::env::temp_dir().join(crate::config::new_id());
        engine.config().servers[0].folder = root.to_string_lossy().into_owned();
        let path = engine.server(0).unwrap().ini_dir().join("Game.ini");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(
            &path,
            format!("[/script/shootergame.shootergamemode]\r\nX={}\r\n", "x".repeat(1 << 20)),
        )
        .unwrap();
        let path = format!("/api/v1/servers/{}/settings?file=game", api_id(&engine.config().servers, 0));
        assert!(route(&request("GET", &path, ""), &engine).unwrap().is_ok());
        std::fs::remove_dir_all(root).unwrap();
    }

    fn live_rates_engine() -> Arc<Engine> {
        let engine = engine();
        {
            let mut config = engine.config();
            config.servers[0].dynamic_enabled = true;
            config.servers[0].rcon_enabled = false;
        }
        {
            let mut live = engine.live();
            live[0].state = State::Running;
            live[0].applied_line = "Map?listen -UseDynamicConfig".into();
            live[0].dynamic_delivery.target("XPMultiplier=3\n".into(), Vec::new());
            live[0].published_tuning = Some("{\"tuning\":1}".into());
        }
        engine
    }

    fn local_reply(writer: &mut impl Write, engine: &Engine, line: &str) -> std::io::Result<()> {
        let wire = format!("{line}\r\n");
        respond_local(writer, engine, read_request(&mut wire.as_bytes()))
    }

    #[test]
    fn only_a_complete_response_from_this_run_acknowledges_live_rates() {
        let engine = live_rates_engine();
        let file = local_file(&engine, "/dynamicconfig/0.ini").unwrap();
        let text = file.text.clone();
        file.finish(&engine, false);
        assert_eq!(engine.live()[0].dynamic_fetches, 0, "a failed write is not a fetch");
        assert!(!engine.live()[0].dynamic_delivery.confirmed());

        let file = local_file(&engine, "/dynamicconfig/0.ini").unwrap();
        file.finish(&engine, true);
        assert!(
            engine.live()[0].dynamic_delivery.confirmed(),
            "normal polling suffices with RCON off"
        );

        let old_run = local_file(&engine, "/dynamicconfig/0.ini").unwrap();
        {
            let mut live = engine.live();
            live[0].cancel = Arc::new(std::sync::atomic::AtomicBool::new(false));
            live[0].dynamic_delivery.clear();
            live[0].dynamic_delivery.target(text, Vec::new());
        }
        old_run.finish(&engine, true);
        assert_eq!(
            engine.live()[0].dynamic_fetches,
            1,
            "a previous run's response cannot count for the new run"
        );
        assert!(!engine.live()[0].dynamic_delivery.confirmed());
    }

    #[test]
    fn local_get_counts_delivery_but_head_only_returns_headers() {
        let engine = live_rates_engine();
        let text = local_file(&engine, "/dynamicconfig/0.ini").unwrap().text;
        let mut early_head = Vec::new();
        local_reply(&mut early_head, &engine, "HEAD /dynamicconfig/0.ini HTTP/1.1\r\n").unwrap();
        assert!(!engine.live()[0].dynamic_delivery.confirmed());
        let mut reply = Vec::new();
        local_reply(&mut reply, &engine, "gEt /dynamicconfig/0.ini?refresh=1 HTTP/1.0\r\n").unwrap();
        let reply = String::from_utf8(reply).unwrap();
        let (headers, body) = reply.split_once("\r\n\r\n").unwrap();
        assert!(headers.starts_with("HTTP/1.1 200 OK\r\n"));
        assert!(headers.contains(&format!("Content-Length: {}\r\n", text.len())));
        assert!(headers.contains("Cache-Control: no-store, no-cache, must-revalidate\r\n"));
        assert!(headers.contains("Pragma: no-cache\r\n"));
        assert_eq!(body, text);
        assert_eq!(engine.live()[0].dynamic_fetches, 1);
        assert!(engine.live()[0].dynamic_delivery.confirmed());

        let mut head = Vec::new();
        local_reply(&mut head, &engine, "hEaD /dynamicconfig/0.ini HTTP/1.1\r\n").unwrap();
        let head = String::from_utf8(head).unwrap();
        assert_eq!(head, format!("{headers}\r\n\r\n"));
        assert_eq!(engine.live()[0].dynamic_fetches, 1, "HEAD cannot acknowledge rates");
    }

    #[test]
    fn local_invalid_requests_cannot_acknowledge_rates() {
        let engine = live_rates_engine();
        for (line, status) in [
            ("POST /dynamicconfig/0.ini HTTP/1.1\r\n", NOT_FOUND),
            ("garbage /dynamicconfig/0.ini HTTP/1.1\r\n", NOT_FOUND),
            ("GET /dynamicconfig/0.ini\r\n", BAD_REQUEST),
            ("GET /dynamicconfig/0.ini HTTP/1.1 extra\r\n", BAD_REQUEST),
            ("GET /dynamicconfig/0.ini HTTP/2.0\r\n", BAD_REQUEST),
            ("GET dynamicconfig/0.ini HTTP/1.1\r\n", BAD_REQUEST),
            ("GET /dynamicconfig/0.json HTTP/1.1\r\n", NOT_FOUND),
        ] {
            let mut reply = Vec::new();
            local_reply(&mut reply, &engine, line).unwrap();
            assert!(String::from_utf8(reply).unwrap().starts_with(&format!("HTTP/1.1 {status}\r\n")));
            assert_eq!(engine.live()[0].dynamic_fetches, 0, "{line}");
        }
    }

    #[test]
    fn local_rates_reject_incomplete_headers_and_request_bodies_without_acknowledging() {
        let engine = live_rates_engine();
        let start = "GET /dynamicconfig/0.ini HTTP/1.1\r\n";
        for rest in [
            "",
            "Host: localhost\r\n",
            "Content-Length: 2\r\n\r\nx",
            "Content-Length: 1\r\n\r\nx",
        ] {
            let wire = format!("{start}{rest}");
            let request = read_request(&mut wire.as_bytes());
            let mut reply = Vec::new();
            respond_local(&mut reply, &engine, request).unwrap();
            assert!(
                String::from_utf8(reply).unwrap().starts_with("HTTP/1.1 400 Bad Request\r\n"),
                "{rest:?}"
            );
            assert!(!engine.live()[0].dynamic_delivery.confirmed());
        }
    }

    #[test]
    fn other_local_files_do_not_acknowledge_rates_and_lengths_use_utf8_bytes() {
        let engine = live_rates_engine();
        engine.config().servers[0].admins = vec!["é".into()];
        engine.config().servers[0].manage_admins = true;
        for path in ["/livetuning/0.json?refresh=1", "/adminlist/0.txt"] {
            let mut reply = Vec::new();
            local_reply(&mut reply, &engine, &format!("GET {path} HTTP/1.1\r\n")).unwrap();
            let reply = String::from_utf8(reply).unwrap();
            let (headers, body) = reply.split_once("\r\n\r\n").unwrap();
            assert!(headers.starts_with("HTTP/1.1 200 OK\r\n"));
            assert!(headers.contains(&format!("Content-Length: {}\r\n", body.len())));
            if path.starts_with("/adminlist") {
                assert_eq!(body, "é\n");
                assert!(headers.contains("Content-Length: 3\r\n"));
                assert!(headers.contains("Content-Type: text/plain; charset=utf-8\r\n"));
            } else {
                assert!(headers.contains("Content-Type: application/json; charset=utf-8\r\n"));
            }
            assert_eq!(engine.live()[0].dynamic_fetches, 0);
            assert!(!engine.live()[0].dynamic_delivery.confirmed());
        }
    }

    #[test]
    fn disabled_local_rates_and_tuning_stop_serving_during_the_same_run() {
        let engine = live_rates_engine();
        let in_flight = local_file(&engine, "/dynamicconfig/0.ini").unwrap();
        engine.config().servers[0].dynamic_enabled = false;
        for path in ["/dynamicconfig/0.ini", "/livetuning/0.json"] {
            let mut reply = Vec::new();
            local_reply(&mut reply, &engine, &format!("GET {path} HTTP/1.1\r\n")).unwrap();
            let reply = String::from_utf8(reply).unwrap();
            assert!(reply.starts_with("HTTP/1.1 404 Not Found\r\n"));
            assert!(!reply.contains("XPMultiplier") && !reply.contains("{\"tuning\":"));
        }
        in_flight.finish(&engine, true);
        let live = engine.live();
        assert!(!live[0].dynamic_delivery.confirmed());
        assert!(live[0].live_settings_restart_required());
    }

    #[test]
    fn a_local_get_with_no_safe_rate_baseline_is_not_a_delivery() {
        let engine = live_rates_engine();
        engine.live()[0].dynamic_delivery.clear();
        let mut reply = Vec::new();
        local_reply(&mut reply, &engine, "GET /dynamicconfig/0.ini HTTP/1.1\r\n").unwrap();
        assert!(String::from_utf8(reply)
            .unwrap()
            .starts_with("HTTP/1.1 503 Service Unavailable\r\n"));
        assert!(!engine.live()[0].dynamic_delivery.confirmed());
    }

    #[test]
    fn an_unmanaged_server_gets_an_empty_admin_list() {
        let engine = engine();
        engine.config().servers[0].admins = vec!["76561198000000001".into()];
        engine.config().servers[0].manage_admins = false;
        assert_eq!(
            local_file(&engine, "/adminlist/0.txt").unwrap().text,
            "\n",
            "an address left in the game's settings must not hand out the stored IDs"
        );
        engine.config().servers[0].manage_admins = true;
        assert_eq!(local_file(&engine, "/adminlist/0.txt").unwrap().text, "76561198000000001\n");
    }

    #[test]
    fn a_failed_local_body_write_cannot_acknowledge_rates() {
        let engine = live_rates_engine();
        let mut head = Vec::new();
        local_reply(&mut head, &engine, "HEAD /dynamicconfig/0.ini HTTP/1.1\r\n").unwrap();
        let length = local_file(&engine, "/dynamicconfig/0.ini").unwrap().text.len();
        let mut storage = vec![0; head.len() + length - 1];
        assert!(local_reply(&mut storage.as_mut_slice(), &engine, "GET /dynamicconfig/0.ini HTTP/1.1\r\n").is_err());
        assert_eq!(engine.live()[0].dynamic_fetches, 0);
    }

    #[test]
    fn a_watch_only_client_finds_its_reads_in_the_help() {
        let help = route(&request("GET", "/api/v1/help", ""), &engine()).unwrap().unwrap();
        let peer = crate::host_client::Peer::watching(&help).unwrap();
        assert!(peer.check("GET", "/api/v1/servers").is_ok());
        let one = "/api/v1/servers/{id}";
        assert!(peer.check("GET", one).is_ok());
        for read in [
            "backups",
            "players",
            "bans",
            "whitelist",
            "mods",
            "settings",
            "schedule",
            "checks",
            "history",
        ] {
            assert!(peer.check("GET", &format!("{one}/{read}")).is_ok(), "{read}");
        }
        for change in ["start", "stop", "kill", "mods", "settings", "wipe"] {
            let refusal = peer.check("POST", &format!("{one}/{change}")).unwrap_err();
            assert_eq!(refusal.body["error"], "watch_only", "{change}");
        }
    }

    #[test]
    fn the_list_says_why_a_server_is_down_only_to_who_may_read_its_checks() {
        use crate::checks::{Fix, Issue, Level};
        let engine = engine();
        let endpoint = engine.config().servers[0].endpoint.clone();
        engine.config().servers[0].tool_access = WATCH_ONLY;
        let ask = |path: &str, pipe: bool| {
            let mut request = request("GET", path, "");
            request.auth = None;
            let reply = if pipe {
                route_access(&request, &engine, true, false, false, None)
            } else {
                route(&request, &engine)
            };
            let reply = reply.unwrap().unwrap();
            if reply.is_array() {
                reply.get(0).cloned().unwrap_or_default()
            } else {
                reply
            }
        };
        let paths = ["/api/v1/servers", "/api/v1/servers/0"];
        for path in paths {
            assert!(ask(path, false)["attentionDetail"].is_null());
        }
        let show = |id: &str, level: Level, text: &str, fix: Option<Fix>, phrase: &'static str| {
            engine.set_check_issues_for_test(vec![Issue {
                id: id.into(),
                level,
                text: text.into(),
                fix,
                servers: vec![0],
                peers: vec![],
            }]);
            engine.live()[0].attention = Some((id.into(), phrase));
        };
        let mark = crate::config::DownMark {
            at: chrono::Utc::now().timestamp_millis() - 90_000,
            ..Default::default()
        };
        let at = mark.at;
        engine.config().down_marks.insert(endpoint.clone(), mark.clone());
        let log = Some(Fix::OpenLog(endpoint.clone(), None));
        let text = "A didn't start. The game closed 40 seconds after it was started.";
        show(&format!("start-failed:{at}:a"), Level::Problem, text, log.clone(), "Didn't start");
        for path in paths {
            let server = ask(path, false);
            assert_eq!(server["attention"], "Didn't start");
            let detail = &server["attentionDetail"];
            assert_eq!(
                (&detail["level"], &detail["text"], &detail["next"]),
                (&json!("problem"), &json!(text), &json!("start"))
            );
            assert!((90..120).contains(&detail["secondsAgo"].as_i64().unwrap()), "{detail}");
            let tool = ask(path, true);
            assert_eq!(tool["attention"], "Didn't start");
            assert!(
                tool.get("attentionDetail").is_none(),
                "a local tool gets no more than before: {tool}"
            );
        }
        engine.config().servers[0].tool_access = 0;
        assert!(ask(paths[0], true).is_null(), "a tool hears nothing of a Hidden server");
        // Another start won't help while ArkAPI has no files for this build, or while the world is damaged.
        engine.config().down_marks.insert(
            endpoint.clone(),
            crate::config::DownMark {
                no_api_build: true,
                ..mark.clone()
            },
        );
        assert!(ask(paths[0], false)["attentionDetail"]["next"].is_null());
        engine.config().down_marks.insert(endpoint.clone(), mark);
        show(
            &format!("crashed:{at}:a"),
            Level::Problem,
            "x",
            Some(Fix::OpenBackups(endpoint)),
            "Crashed",
        );
        assert!(ask(paths[0], false)["attentionDetail"]["next"].is_null());
        // One that is started again by itself has no single time, and its log is what helps.
        show("crash-loop", Level::Problem, "x", log, "Crashed");
        let detail = ask(paths[0], false)["attentionDetail"].clone();
        assert!(detail["secondsAgo"].is_null());
        assert_eq!(detail["next"], "log");
        show("api-wait:1", Level::Advice, "x", None, "Update waits for ArkAPI");
        assert_eq!(ask(paths[0], false)["attentionDetail"]["level"], "advice");
        // The checks moved on since the mark: the short words stand alone.
        engine.set_check_issues_for_test(Vec::new());
        let server = ask(paths[0], false);
        assert_eq!(server["attention"], "Update waits for ArkAPI");
        assert!(server["attentionDetail"].is_null());
    }

    /// The reason the list gives for the one server, whose check has the id `id`.
    fn reason(engine: &Arc<Engine>, id: &str, servers: Vec<usize>) -> Value {
        engine.set_check_issues_for_test(vec![crate::checks::Issue {
            id: id.into(),
            level: crate::checks::Level::Problem,
            text: "x".into(),
            fix: Some(crate::checks::Fix::Start(vec!["a".into()])),
            servers,
            peers: vec![],
        }]);
        engine.live()[0].attention = Some((id.into(), "Crashed"));
        let list = route(&request("GET", "/api/v1/servers", ""), engine).unwrap().unwrap();
        list[0]["attentionDetail"].clone()
    }

    fn mark(engine: &Arc<Engine>, at: i64, planned: bool) {
        let mut config = engine.config();
        let endpoint = config.servers[0].endpoint.clone();
        let mark = crate::config::DownMark {
            at,
            planned,
            ..Default::default()
        };
        config.down_marks.insert(endpoint, mark);
    }

    #[test]
    fn a_reason_from_an_earlier_moment_is_not_shown() {
        let engine = engine();
        let at = chrono::Utc::now().timestamp_millis() - 90_000;
        for (id, planned) in [(format!("crashed:{at}:a"), false), (format!("interrupted:{at}:a"), true)] {
            mark(&engine, at, planned);
            assert_eq!(reason(&engine, &id, vec![0])["text"], "x");
            for state in [State::Starting, State::Running, State::Stopping] {
                engine.live()[0].state = state;
                assert!(reason(&engine, &id, vec![0]).is_null(), "{id} {state:?}");
            }
            engine.live()[0].state = State::Stopped;
            assert!(reason(&engine, &id, vec![1, 2]).is_null(), "{id}: the check names other servers");
            mark(&engine, at + 1000, false);
            assert!(reason(&engine, &id, vec![0]).is_null(), "{id}: it failed again since");
            engine.config().down_marks.clear();
            assert!(reason(&engine, &id, vec![0]).is_null(), "{id}: it is no longer down");
        }
    }

    #[test]
    fn a_reason_is_as_old_as_its_check_says_or_has_no_age() {
        let engine = engine();
        let at = chrono::Utc::now().timestamp_millis() - 90_000;
        // Several cut short share one sentence with the latest time. This server's own stop was earlier.
        mark(&engine, at - 600_000, true);
        let detail = reason(&engine, &format!("interrupted:{at}:a:b"), vec![0, 1]);
        assert!((90..120).contains(&detail["secondsAgo"].as_i64().unwrap()), "{detail}");
        assert_eq!(detail["next"], "start");
        // The clock was set back since, or the check gives no time.
        let ahead = chrono::Utc::now().timestamp_millis() + 600_000;
        for id in [format!("interrupted:{ahead}:a"), "interrupted:a".into()] {
            let detail = reason(&engine, &id, vec![0]);
            assert!(detail["secondsAgo"].is_null() && detail["text"] == "x", "{id}: {detail}");
        }
    }

    #[test]
    fn api_reports_builds_update_state_and_the_official_status() {
        let engine = engine();
        let status = route(&request("GET", "/api/v1/status", ""), &engine).unwrap().unwrap();
        assert!(status["officialNetworkStatus"].is_null(), "nothing read yet");
        *crate::engine::lock(&engine.official_status) = Some(("Online".into(), Instant::now()));
        let status = route(&request("GET", "/api/v1/status", ""), &engine).unwrap().unwrap();
        assert_eq!(status["officialNetworkStatus"], "Online");
        let details = route(&request("GET", "/api/v1/servers/0", ""), &engine).unwrap().unwrap();
        assert!(
            details["installedBuild"].is_null() && details["latestBuild"].is_null(),
            "nothing is known yet"
        );
        assert_eq!(details["updateAvailable"], false);
        assert!(details["attention"].is_null());
        engine.live()[0].attention = Some(("crashed:1:secret".into(), "Crashed"));
        let marked = route(&request("GET", "/api/v1/servers", ""), &engine).unwrap().unwrap();
        assert_eq!(marked[0]["attention"], "Crashed", "the words only");
        *crate::engine::lock(&engine.latest_build) = Some((Instant::now(), Some("777".into())));
        engine.live()[0].update_available = true;
        for path in ["/api/v1/servers/0", "/api/v1/servers"] {
            let reply = route(&request("GET", path, ""), &engine).unwrap().unwrap();
            let server = if reply.is_array() { reply[0].clone() } else { reply };
            assert_eq!(server["latestBuild"], "777", "{path}");
            assert_eq!(server["updateAvailable"], true, "{path}");
        }
        let help = route(&request("GET", "/api/v1/help", ""), &engine).unwrap().unwrap().to_string();
        assert!(help.contains("latest build"));
    }

    #[test]
    fn api_lists_and_describes_servers() {
        let engine = engine();
        assert_eq!(
            route(&request("GET", "/api/v1/status", ""), &engine).unwrap().unwrap()["status"],
            "ok"
        );
        let list = route(&request("GET", "/api/v1/servers", ""), &engine).unwrap().unwrap();
        assert_eq!(list.as_array().unwrap().len(), 1, "a bare list");
        assert_eq!(list[0]["id"], "0", "no folder, so the number");
        assert_eq!(list[0]["playerCount"], 0);
        let details = route(&request("GET", "/api/v1/servers/0", ""), &engine).unwrap().unwrap();
        assert_eq!(details["port"], 7777);
        assert_eq!(
            route(&request("GET", "/api/v1/servers/9", ""), &engine)
                .unwrap()
                .unwrap_err()
                .status,
            NOT_FOUND
        );
        assert!(route(&request("GET", "/other", ""), &engine).is_none());
    }

    #[test]
    fn api_says_why_it_refused() {
        let engine = engine();
        let status = |method: &str, path: &str, body: &str| route(&request(method, path, body), &engine).unwrap().unwrap_err().status;
        assert_eq!(status("POST", "/api/v1/servers/0/stop", ""), CONFLICT);
        assert_eq!(status("POST", "/api/v1/servers/0/kill", ""), CONFLICT);
        assert_eq!(status("POST", "/api/v1/servers/0/rcon", "{\"command\":\"x\"}"), CONFLICT);
        assert_eq!(status("POST", "/api/v1/servers/0/players/abc/kick", ""), CONFLICT);
        assert_eq!(status("POST", "/api/v1/servers/0/players/abc/ban", ""), "400 Bad Request");
        assert_eq!(status("GET", "/api/v1/servers/0/start", ""), WRONG_METHOD);
        assert_eq!(
            status("POST", "/api/v1/servers/0/saveworld", ""),
            CONFLICT,
            "nothing to save while stopped"
        );
        assert_eq!(status("POST", "/api/v1/servers/0/destroy", ""), CONFLICT);
        assert_eq!(status("GET", "/api/v1/servers/0/fullbackup", ""), WRONG_METHOD);
        engine.live()[0].backing_up = true;
        assert_eq!(status("POST", "/api/v1/servers/0/fullbackup", ""), CONFLICT, "one backup at a time");
        engine.live()[0].backing_up = false;
        // A running server's update restarts it; one still starting is turned away.
        engine.live()[0].state = State::Starting;
        assert_eq!(status("POST", "/api/v1/servers/0/update", ""), CONFLICT);
        engine.live()[0].state = State::Running;
        assert_eq!(status("POST", "/api/v1/servers/0/players/abc/kick", ""), NOT_FOUND);
    }

    #[test]
    fn api_refusals_carry_the_originals_codes() {
        let engine = engine();
        let code = |path: &str, body: &str| route(&request("POST", path, body), &engine).unwrap().unwrap_err().body();
        let stop = code("/api/v1/servers/0/stop", "");
        assert_eq!(
            (&stop["error"], &stop["action"], &stop["id"]),
            (&json!("stop_rejected"), &json!("stop"), &json!("0"))
        );
        assert_eq!(code("/api/v1/servers/0/stop", "{bad")["error"], "invalid_json");
        assert_eq!(code("/api/v1/servers/0/players/x;y/kick", "")["error"], "invalid_player_id");
        assert_eq!(code("/api/v1/servers/0/players/abc/ban", "")["error"], "invalid_player_id");
        assert_eq!(code("/api/v1/servers/0/backups/none.zip/restore", "")["error"], "backup_not_found");
        assert_eq!(code("/api/v1/servers/9/stop", "")["error"], "server_not_found");
        engine.live()[0].state = State::Running;
        assert_eq!(code("/api/v1/servers/0/rcon", "{}")["error"], "command_required");
        assert_eq!(code("/api/v1/servers/0/backups/none.zip/restore", "")["error"], "restore_rejected");
    }

    #[test]
    fn web_list_and_details_show_the_same_queue_and_clear_it_on_cancel() {
        let engine = ided(&["north"]);
        engine.config().servers[0].tool_access = WATCH_ONLY;
        lock(&engine.queue).push_back(crate::engine::Queued::Start(0));
        let get = |path: &str| {
            route(&request("GET", path, ""), &engine)
                .unwrap()
                .unwrap_or_else(|_| panic!("refused"))
        };
        for row in [get("/api/v1/servers")[0].clone(), get("/api/v1/servers/north")] {
            assert_eq!(row["queuedAction"], "start");
            assert_eq!(row["queuePosition"], 1);
        }
        for path in ["/api/v1/servers", "/api/v1/servers/north"] {
            let (status, body) = dispatch(&engine, "GET", path, "", false);
            assert_eq!(status, 200);
            assert!(
                !body.to_string().contains("queuePosition"),
                "tools must not reveal hidden queue entries"
            );
        }
        engine.cancel_waiting(0);
        assert!(get("/api/v1/servers")[0].get("queuedAction").is_none());
        {
            let mut live = engine.live();
            live[0].state = State::Running;
            live[0].cpu = 1.25;
            live[0].memory = 8 << 30;
        }
        for row in [get("/api/v1/servers")[0].clone(), get("/api/v1/servers/north")] {
            assert_eq!(row["cpu"], 1.25);
            assert_eq!(row["memory"], 8_u64 << 30);
        }
        engine.live()[0].state = State::Stopped;
        assert!(get("/api/v1/servers")[0]["memory"].is_null());
    }

    #[test]
    fn servers_go_by_their_id_alone() {
        let named = |folder: &str, id: &str| Server {
            folder: folder.into(),
            endpoint: id.into(),
            ..Server::default()
        };
        let servers = vec![
            named("C:/a/Island One", "id-a"),
            named("C:/b/Twin", "id-b"),
            named("C:/c/twin", "id-c"),
            named("C:/d/1", "id-d"),
        ];
        assert_eq!(api_id(&servers, 0), "id-a");
        assert_eq!(api_id(&servers, 9), "9", "a server removed mid-request");
        let engine = Engine::new(
            crate::config::Config {
                servers,
                ..Default::default()
            },
            false,
        );
        let index = |id: &str| server_index(&engine, id).map(|(index, _, _)| index);
        assert_eq!(index("id-c"), Some(2));
        assert_eq!(index("Island%20One"), None, "a folder name is never an id");
        assert_eq!(index("2"), None, "a place is never an id");
        assert_eq!(index("1"), None, "a folder called 1 isn't server 1 either");
        assert_eq!(index("twin"), None, "two servers answer to that");
        assert_eq!(decoded("a%2Fb%zz%"), "a/b%zz%");
    }

    fn ided(ids: &[&str]) -> Arc<Engine> {
        let servers = ids
            .iter()
            .map(|id| Server {
                endpoint: (*id).into(),
                ..Server::default()
            })
            .collect();
        Engine::new(
            crate::config::Config {
                servers,
                no_save: true,
                ..Default::default()
            },
            false,
        )
    }

    /// Servers named by id, each installed in the folder given, with a 5-minute restart countdown that
    /// counts down even with nobody on. The folders are returned to be kept until the test ends.
    fn installed(servers: &[(&str, &str)]) -> (Arc<Engine>, Vec<crate::paths::TestDir>) {
        let mut dirs: Vec<(String, crate::paths::TestDir)> = Vec::new();
        let servers = servers
            .iter()
            .map(|(id, folder)| {
                if !dirs.iter().any(|(name, _)| name == folder) {
                    dirs.push((folder.to_string(), crate::paths::TestDir::new(&format!("f2-{folder}"))));
                }
                let dir = &dirs.iter().find(|(name, _)| name == folder).unwrap().1;
                let server = Server {
                    endpoint: (*id).into(),
                    name: (*id).into(),
                    folder: dir.to_string_lossy().into_owned(),
                    ..Server::default()
                };
                std::fs::create_dir_all(server.server_exe().parent().unwrap()).unwrap();
                std::fs::write(server.server_exe(), "").unwrap();
                server
            })
            .collect();
        let engine = Engine::new(
            crate::config::Config {
                servers,
                restart_countdown: 5,
                skip_countdown_if_empty: false,
                // Any file stands in for SteamCMD, as nothing here runs it.
                steamcmd_path: std::env::current_exe().unwrap().to_string_lossy().into_owned(),
                no_save: true,
                ..Default::default()
            },
            false,
        );
        (engine, dirs.into_iter().map(|(_, dir)| dir).collect())
    }

    fn update_after_stop(engine: &Engine, index: usize) -> bool {
        let live = engine.live();
        live[index].state == State::Stopping && live[index].stop_after == Some(After::UpdateRestart) && live[index].in_countdown
    }

    /// Waits for a stop's thread to close the countdown that was called off. With no game behind these
    /// servers nothing is left to resume, so the state stays as it was.
    fn countdown_over(engine: &Engine, index: usize) -> bool {
        let deadline = Instant::now() + std::time::Duration::from_secs(10);
        while Instant::now() < deadline {
            if !engine.live()[index].in_countdown {
                return true;
            }
            thread::sleep(std::time::Duration::from_millis(20));
        }
        false
    }

    #[test]
    fn manual_countdown_is_effective_and_checked_again_under_the_stop_lock() {
        let (engine, _dirs) = installed(&[("a", "one")]);
        engine.live()[0].state = State::Running;
        let post = |action: &str, body: &str| route(&request("POST", &format!("/api/v1/servers/a/{action}"), body), &engine).unwrap();
        let policy = |enabled, configured| {
            {
                let mut config = engine.config();
                config.stop_countdown = enabled;
                config.restart_countdown = configured;
            }
            let status = route(&request("GET", "/api/v1/status", ""), &engine).unwrap().unwrap();
            status["manualCountdownMinutes"].clone()
        };
        for (enabled, configured, minutes) in [
            (false, 15, 0),
            (true, 0, 0),
            (true, 5, 5),
            (true, 7, 5),
            (true, 15, 15),
            (true, 999, 120),
        ] {
            assert_eq!(policy(enabled, configured), json!(minutes));
        }
        let five = r#"{"minutes":5,"confirmManualCountdown":true}"#;
        assert_eq!(policy(false, 15), json!(0));
        assert_eq!(post("stop", five).unwrap_err().status, CONFLICT);
        assert_eq!(post("stop", r#"{"confirmManualCountdown":true}"#).unwrap_err().status, BAD_REQUEST);
        assert_eq!(policy(true, 7), json!(5));
        assert_eq!(
            post("restart", r#"{"minutes":0,"confirmManualCountdown":true}"#)
                .unwrap_err()
                .status,
            CONFLICT
        );
        assert_eq!(engine.live()[0].state, State::Running);
        engine.live()[0].state = State::Starting;
        assert_eq!(post("stop", five).unwrap_err().status, CONFLICT);
        engine.live()[0].state = State::Running;
        assert_eq!(post("restart", five).unwrap()["status"], STARTED);
        assert!(engine.live()[0].in_countdown);
        assert_eq!(post("cancel", "").unwrap()["status"], "completed");
        assert!(countdown_over(&engine, 0));
    }

    #[test]
    fn reg_f2_a_running_server_updates_through_a_countdown_restart_that_cancel_calls_off() {
        let (engine, _dirs) = installed(&[("a", "one"), ("b", "two")]);
        engine.live()[0].state = State::Running;
        let post = |action: &str, body: &str| route(&request("POST", &format!("/api/v1/servers/a/{action}"), body), &engine).unwrap();
        let reply = post("update", "").unwrap();
        assert_eq!((&reply["status"], &reply["accepted"]), (&json!(STARTED), &json!(true)), "{reply}");
        assert_eq!(
            (&reply["minutes"], &reply["restart"]),
            (&json!(5), &json!(true)),
            "the restart countdown"
        );
        assert!(reply.get("updateId").is_none(), "the page doesn't track it");
        assert!(update_after_stop(&engine, 0), "counted down to stop, update and start again");
        // Called off during the countdown, nothing is updated or started.
        assert_eq!(post("cancel", "").unwrap()["status"], "completed");
        assert!(countdown_over(&engine, 0));
        assert!(!crate::engine::lock(&engine.queue).iter().any(|queued| queued.index() == 0));
        // A countdown asked for is used, and whoever waits on the update hears it never began.
        engine.live()[0].state = State::Running;
        let (done, result) = mpsc::channel();
        assert_eq!(engine.update_running_as(0, "a", Some(2), false, Some(done)), Ok((2, Vec::new())));
        assert!(update_after_stop(&engine, 0));
        assert_eq!(post("cancel", "").unwrap()["status"], "completed");
        assert_eq!(
            result.recv_timeout(std::time::Duration::from_secs(10)),
            Err(mpsc::RecvTimeoutError::Disconnected)
        );
        assert!(crate::engine::lock(&engine.restart_waiters).waiting.is_empty());
    }

    #[test]
    fn reg_f2_a_stopped_server_updates_as_before_and_a_busy_one_is_told_why_not() {
        let (engine, _dirs) = installed(&[("a", "one"), ("b", "two")]);
        // Another update runs, so this one waits in line, as an update of a stopped server always did.
        engine.live()[1].state = State::Updating;
        let post = || route(&request("POST", "/api/v1/servers/a/update", ""), &engine).unwrap();
        let reply = post().unwrap();
        assert_eq!(reply["status"], QUEUED, "{reply}");
        assert!(reply.get("restart").is_none());
        assert_eq!(engine.live()[0].state, State::Stopped);
        crate::engine::lock(&engine.queue).clear();
        for (state, words) in [
            (State::Starting, "is starting"),
            (State::Stopping, "is stopping"),
            (State::Updating, "already being updated"),
            (State::Installing, "already being updated"),
            (State::Busy, "busy with other work"),
        ] {
            engine.live()[0].state = state;
            let refused = post().unwrap_err();
            assert_eq!(refused.status, CONFLICT, "{state:?}");
            assert!(refused.message.contains(words), "{state:?}: {}", refused.message);
            assert_eq!(engine.live()[0].state, state, "nothing began");
        }
    }

    #[test]
    fn reg_f2_a_running_update_stops_its_install_peers_with_it_and_a_tool_never_reaches_a_hidden_one() {
        let (engine, _dirs) = installed(&[("a", "shared"), ("b", "shared"), ("c", "other")]);
        for entry in engine.live().iter_mut() {
            entry.state = State::Running;
        }
        engine.config().servers[0].tool_access = CONTROL;
        // "b" shares the install and is hidden from tools: a tool can't restart it as a side effect.
        engine.config().servers[1].tool_access = 0;
        let refused = engine.update_running_as(0, "a", None, true, None).unwrap_err();
        assert_eq!(refused, crate::ipc::AFFECTS_HIDDEN_SERVER);
        assert!(
            engine.live().iter().all(|entry| entry.state == State::Running),
            "nothing was stopped"
        );
        // Watch only is no better.
        engine.config().servers[1].tool_access = 1;
        assert_eq!(
            engine.update_running_as(0, "a", None, true, None).unwrap_err(),
            crate::ipc::AFFECTS_HIDDEN_SERVER
        );
        // A peer still starting holds it back for everyone.
        engine.live()[1].state = State::Starting;
        let refused = route(&request("POST", "/api/v1/servers/a/update", ""), &engine)
            .unwrap()
            .unwrap_err();
        assert!(
            refused.message.contains("b runs from the same install and is starting"),
            "{}",
            refused.message
        );
        assert_eq!(engine.live()[0].state, State::Running);
        // From the page, which sends an empty object, both on the install go down together with the longer
        // warning, and the reply names the other; the other install stays up.
        engine.live()[1].state = State::Running;
        // a's own warning is shorter than b's, so only b's gives the five minutes below.
        engine.config().servers[0].update_warn_minutes = Some(3);
        engine.config().servers[1].update_warn_minutes = Some(9);
        let reply = route(&request("POST", "/api/v1/servers/a/update", "{}"), &engine).unwrap().unwrap();
        // Nine minutes are asked for; the countdown goes in steps of five past five, so players get five.
        assert_eq!((&reply["minutes"], &reply["alsoRestarting"]), (&json!(5), &json!(["b"])));
        assert!(update_after_stop(&engine, 0) && update_after_stop(&engine, 1));
        // Both stops count down from those five minutes, not a's three.
        let deadline = Instant::now() + std::time::Duration::from_secs(10);
        let first = || {
            let live = engine.live();
            live[0].countdown.zip(live[1].countdown)
        };
        while first().is_none() && Instant::now() < deadline {
            thread::sleep(std::time::Duration::from_millis(10));
        }
        let (a, b) = first().expect("both stops count down");
        assert!((5 * 60 - 5..=5 * 60).contains(&a) && (5 * 60 - 5..=5 * 60).contains(&b), "{a} {b}");
        assert_eq!(engine.live()[2].state, State::Running);
        // Cancelled from b's card, the whole update is called off.
        route(&request("POST", "/api/v1/servers/b/cancel", ""), &engine).unwrap().unwrap();
        assert!(countdown_over(&engine, 0) && countdown_over(&engine, 1));
    }

    #[test]
    fn a_stopped_card_cannot_restart_a_server_that_started_since_the_poll() {
        let (engine, _dirs) = installed(&[("a", "one")]);
        engine.live()[0].state = State::Running;
        let update = |body| {
            route(&request("POST", "/api/v1/servers/a/update", body), &engine)
                .unwrap()
                .unwrap_err()
                .status
        };
        assert_eq!(update(r#"{"requireStopped":true}"#), CONFLICT);
        assert_eq!(update(r#"{"requireStopped":"true"}"#), BAD_REQUEST);
        assert_eq!(engine.live()[0].state, State::Running);
    }

    #[test]
    fn reg_f2_a_watch_only_key_cannot_update_a_running_server_and_a_control_key_can() {
        let (engine, watch, control) = keyed_engine();
        let root = crate::paths::TestDir::new("f2-keys");
        {
            let mut config = engine.config();
            config.servers[0].folder = root.to_string_lossy().into_owned();
            config.skip_countdown_if_empty = false;
            config.restart_countdown = 5;
        }
        let exe = engine.server(0).unwrap().server_exe();
        std::fs::create_dir_all(exe.parent().unwrap()).unwrap();
        std::fs::write(&exe, "").unwrap();
        engine.live()[0].state = State::Running;
        let id = api_id(&engine.config().servers, 0);
        let path = format!("/api/v1/servers/{id}/update");
        let peer = "198.51.100.62";
        assert!(watch_refused(&send_as(&engine, peer, true, "POST", &path, &watch)));
        assert_eq!(engine.live()[0].state, State::Running, "a Watch only key changed nothing");
        let reply = send_as(&engine, peer, true, "POST", &path, &control);
        assert!(reply.starts_with("HTTP/1.1 202 Accepted\r\n"), "{reply}");
        assert!(reply.contains("\"restart\":true"), "{reply}");
        assert!(update_after_stop(&engine, 0));
        assert!(send_as(&engine, peer, true, "POST", &format!("/api/v1/servers/{id}/cancel"), &control).starts_with("HTTP/1.1 200 OK\r\n"));
        assert!(countdown_over(&engine, 0));
    }

    #[test]
    fn details_rejoin_by_endpoint_and_folder_after_indices_shift() {
        let engine = ided(&["a", "b", "c"]);
        for (i, server) in engine.config().servers.iter_mut().enumerate() {
            server.folder = format!("install-{i}");
            lock(&engine.web_builds)
                .folders
                .insert(server.folder.clone(), BuildSample::new(Some(format!("build-{i}")), Instant::now()));
        }
        let (index, server, id) = server_index(&engine, "b").unwrap();
        let target = Target {
            index,
            id: &id,
            server: &server,
        };
        engine.remove_server(0).unwrap();
        let details = server_details(&engine, target, false).unwrap();
        assert_eq!(details["id"], "b");
        assert_eq!(details["installedBuild"], "build-1");
        assert!(details["installedBuildCheckedAt"].is_string());
        let list = route(&request("GET", "/api/v1/servers", ""), &engine).unwrap().unwrap();
        assert_eq!(list[0]["installedBuild"], "build-1");
        assert_eq!(list[1]["installedBuild"], "build-2");
        engine.config().servers[0].folder = "moved".into();
        assert_eq!(server_details(&engine, target, false).unwrap_err().status, CONFLICT);
    }

    #[test]
    fn build_samples_including_missing_manifests_are_reused_until_expiry() {
        let now = Instant::now();
        let servers = vec![
            Server {
                folder: "shared".into(),
                ..Server::default()
            };
            2
        ];
        let mut cache = BuildCache::default();
        assert_eq!(cache.due(&servers, now), ["shared"]);
        cache.folders.insert("shared".into(), BuildSample::new(None, now));
        cache.folders.insert("removed".into(), BuildSample::new(Some("old".into()), now));
        assert!(cache.due(&servers, now + Duration::from_secs(5)).is_empty());
        assert!(!cache.folders.contains_key("removed"));
        assert_eq!(cache.due(&servers, now + BUILD_REFRESH), ["shared"]);
    }

    #[test]
    fn the_details_say_how_the_last_world_save_went() {
        let engine = ided(&["a"]);
        let save = || route(&request("GET", "/api/v1/servers/a", ""), &engine).unwrap().unwrap()["lastWorldSave"].clone();
        assert!(save().is_null());
        let at = chrono::Local::now();
        engine.live()[0].last_world_save = Some((at, None));
        assert!(
            save()["requestedAt"].is_string() && save()["confirmedAt"].is_null() && save()["failedAt"].is_null(),
            "still being written"
        );
        engine.live()[0].last_world_save = Some((at, Some((at, true))));
        assert!(save()["confirmedAt"].is_string() && save()["failedAt"].is_null());
        engine.live()[0].last_world_save = Some((at, Some((at, false))));
        assert!(save()["confirmedAt"].is_null() && save()["failedAt"].is_string());
    }

    #[test]
    fn build_cache_rechecks_configured_folders_once_per_scan_gap() {
        let mut cache = BuildCache::default();
        let now = Instant::now();
        assert!(cache.begin_refresh(&[], now).is_empty());
        let servers = [Server {
            folder: "new-install".into(),
            ..Default::default()
        }];
        assert!(cache.begin_refresh(&servers, now).is_empty());
        let next = now + BUILD_SCAN_GAP;
        assert_eq!(cache.begin_refresh(&servers, next), vec![String::from("new-install")]);
        assert!(
            cache.begin_refresh(&servers, next + BUILD_SCAN_GAP).is_empty(),
            "only one refresh can run"
        );
    }

    #[test]
    fn console_reply_marks_completeness_without_misusing_accepted() {
        let server = Server::default();
        let target = Target {
            index: 0,
            id: "test",
            server: &server,
        };
        let incomplete = target.console_reply(
            "rcon",
            crate::rcon::Answer {
                text: "part".into(),
                complete: false,
            },
        );
        assert_eq!(incomplete["status"], "completed");
        assert!(
            incomplete["accepted"].is_null(),
            "legacy accepted is reserved for asynchronous actions"
        );
        assert_eq!(incomplete["responseComplete"], false);
        assert_eq!(incomplete["response"], "part");
        assert!(incomplete["responseWarning"].is_string());
        let complete = target.console_reply(
            "rcon",
            crate::rcon::Answer {
                text: "whole".into(),
                complete: true,
            },
        );
        assert_eq!(complete["responseComplete"], true);
        assert!(complete["responseWarning"].is_null());
    }

    #[test]
    fn a_web_save_request_is_pending_and_not_reported_complete() {
        let server = Server::default();
        let target = Target {
            index: 0,
            id: "test",
            server: &server,
        };
        let reply = target.save_requested();
        assert_eq!(reply["action"], "saveworld");
        assert_eq!(reply["status"], "requested");
        assert_eq!(reply["accepted"], true);
        assert!(reply["status"].as_str().is_some_and(pending_status));
        assert!(reply["message"].as_str().unwrap().contains("Wait for disk confirmation"));
    }

    #[test]
    fn a_cached_id_never_reaches_the_server_that_moved_into_its_place() {
        let engine = ided(&["a", "b", "c"]);
        let list = route(&request("GET", "/api/v1/servers", ""), &engine).unwrap().unwrap();
        let ids: Vec<&str> = list.as_array().unwrap().iter().map(|s| s["id"].as_str().unwrap()).collect();
        assert_eq!(ids, ["a", "b", "c"], "the permanent id is published");
        // A request resolved "b" at place 1, then "a" was removed and "c" moved into that place.
        let (index, b, name) = server_index(&engine, "b").unwrap();
        engine.remove_server(0).unwrap();
        engine.live()[1].state = State::Running;
        let target = Target {
            index,
            id: &name,
            server: &b,
        };
        for action in ["kill", "stop", "restart", "saveworld", "destroy", "fullbackup"] {
            let refused = server_action(&engine, target, action, "", false, None).unwrap().unwrap_err();
            assert_eq!(refused.status, CONFLICT, "{action}");
            assert_eq!(refused.message, LIST_MOVED, "{action}");
        }
        {
            let live = engine.live();
            assert_eq!(live[1].state, State::Running, "c was not stopped");
            assert!(
                !live[1].cancel.load(std::sync::atomic::Ordering::Relaxed) && !live[1].backing_up,
                "c was not touched"
            );
        }
        assert!(server_index(&engine, "1").is_none(), "the old place doesn't name anything");
        engine.live()[1].state = State::Stopped;
        let refused = player_action(&engine, target, "0123456789abcdef0123456789abcdef", "ban", false)
            .unwrap()
            .unwrap_err();
        assert_eq!(refused.message, LIST_MOVED);
        assert_eq!(
            server_action(&engine, target, "update", "", false, None)
                .unwrap()
                .unwrap_err()
                .message,
            LIST_MOVED
        );
    }

    #[test]
    fn a_gone_id_never_falls_back_to_a_folder_spelled_the_same() {
        let named = |folder: &str, id: &str| Server {
            folder: folder.into(),
            endpoint: id.into(),
            ..Server::default()
        };
        // "1111222233334444" was removed; another server's folder happens to have that name.
        let engine = Engine::new(
            crate::config::Config {
                servers: vec![named("C:/x/1111222233334444", "aaaabbbbccccdddd")],
                no_save: true,
                ..Default::default()
            },
            false,
        );
        assert!(server_index(&engine, "1111222233334444").is_none());
        assert_eq!(server_index(&engine, "aaaabbbbccccdddd").map(|(index, _, _)| index), Some(0));
        // An older id of any form, such as a name-like one, could be spelled like a folder too.
        let engine = Engine::new(
            crate::config::Config {
                servers: vec![named("C:/x/Island", "aaaabbbbccccdddd")],
                no_save: true,
                ..Default::default()
            },
            false,
        );
        assert!(
            server_index(&engine, "Island").is_none(),
            "a gone legacy id spelled like this server's folder"
        );
    }

    #[test]
    fn api_v2_says_so_and_keeps_accepted_for_older_tools() {
        let engine = ided(&["a"]);
        assert_eq!(
            route(&request("GET", "/api/v1/status", ""), &engine).unwrap().unwrap()["apiVersion"],
            "v2"
        );
        let help = route(&request("GET", "/api/v1/help", ""), &engine).unwrap().unwrap().to_string();
        assert!(
            help.contains("id is permanent") && help.contains("accepted true"),
            "the help explains ids and replies"
        );
        engine.live()[0].state = State::Starting;
        let stop = route(&request("POST", "/api/v1/servers/a/stop", ""), &engine).unwrap().unwrap();
        assert_eq!((&stop["status"], &stop["accepted"]), (&json!(STARTED), &json!(true)));
        let kill = route(&request("POST", "/api/v1/servers/a/kill", ""), &engine).unwrap().unwrap();
        assert!(kill.get("accepted").is_none(), "a completed action isn't merely accepted");
        assert!(PAGE.contains("e.accepted"), "the page reads the new fields");
    }

    #[test]
    fn a_moved_list_gets_that_reason_not_one_about_the_server_in_its_place() {
        let engine = ided(&["a", "b", "c"]);
        let (index, b, name) = server_index(&engine, "b").unwrap();
        engine.remove_server(0).unwrap();
        // "c" moved into b's old place and is running, which used to give "stop it first" and similar.
        engine.live()[index].state = State::Running;
        let target = Target {
            index,
            id: &name,
            server: &b,
        };
        assert_eq!(
            server_action(&engine, target, "update", "", false, None)
                .unwrap()
                .unwrap_err()
                .message,
            LIST_MOVED
        );
        assert_eq!(
            server_action(&engine, target, "rcon", "{}", false, None)
                .unwrap()
                .unwrap_err()
                .message,
            LIST_MOVED
        );
        assert_eq!(
            player_action(&engine, target, "abc", "kick", false).unwrap().unwrap_err().message,
            LIST_MOVED
        );
        assert_eq!(
            engine.clear_wild_dinos_as(index, "b"),
            Err(LIST_MOVED.to_string()),
            "a wipe of the old id reserves nothing"
        );
        assert!(!engine.live()[index].backing_up);
    }

    #[test]
    fn a_full_backup_leaves_out_files_a_running_server_holds() {
        let root = std::env::temp_dir().join(format!("hub-web-full-held-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let server = Server {
            folder: root.to_string_lossy().into_owned(),
            endpoint: "a".into(),
            ..Server::default()
        };
        let saves = server.saves_dir();
        std::fs::create_dir_all(saves.join("sub")).unwrap();
        let map = &server.map;
        let held = [
            format!("{map}.ark.tmp"),
            format!("{map}.ark.part"),
            format!("{map}.arkrbf"),
            format!("{map}_19.11.2026_10.00.00.ark"),
        ];
        for file in held
            .iter()
            .cloned()
            .chain([format!("{map}.ark"), "0002abcd.arkprofile".into(), "1234.arktribe".into()])
        {
            std::fs::write(saves.join(file), b"save").unwrap();
        }
        let engine = Engine::new(
            crate::config::Config {
                servers: vec![server.clone()],
                no_save: true,
                ..Default::default()
            },
            false,
        );
        assert!(engine.backup_blocking(0, &server, true, true), "the backup is good");
        let made = backup::list(&server.backups_dir());
        let names: Vec<String> = made
            .first()
            .map(|(path, _)| {
                zip::ZipArchive::new(std::fs::File::open(path).unwrap())
                    .unwrap()
                    .file_names()
                    .map(|name| name.unwrap().to_lowercase())
                    .collect()
            })
            .unwrap_or_default();
        let _ = std::fs::remove_dir_all(&root);
        for file in &held {
            assert!(
                !names.iter().any(|n| n.ends_with(&file.to_lowercase())),
                "{file} is left out: {names:?}"
            );
        }
        for wanted in [
            format!("{map}.ark").to_lowercase(),
            "0002abcd.arkprofile".into(),
            "1234.arktribe".into(),
        ] {
            assert!(names.iter().any(|n| n.ends_with(&wanted)), "{wanted} is in it: {names:?}");
        }
    }

    #[test]
    fn a_refused_request_is_never_reported_as_accepted() {
        let engine = ided(&["a"]);
        let status = |action: &str| route(&request("POST", &format!("/api/v1/servers/a/{action}"), ""), &engine).unwrap();
        // No install folder, so the engine takes no work for these.
        for action in ["update", "fullbackup"] {
            let refused = status(action).unwrap_err();
            assert_eq!(refused.status, CONFLICT, "{action}");
            assert!(refused.message.contains("install folder"), "{action}: {}", refused.message);
        }
        // Still starting, so the stop needs no console and the test sends nothing anywhere.
        engine.live()[0].state = State::Starting;
        let stop = status("stop").unwrap();
        assert_eq!(stop["status"], STARTED, "a stop goes on after the reply");
        assert_eq!(engine.live()[0].state, State::Stopping);
        let kill = status("kill").unwrap();
        // Still starting with no process yet: nothing was ended, and the reply says so.
        assert_eq!((&kill["status"], &kill["response"]), (&json!("completed"), &json!(NO_PROCESS)));
    }

    #[test]
    fn a_remote_full_backup_takes_every_save_file_and_is_kept() {
        let root = std::env::temp_dir().join(format!("hub-web-full-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        // Simple backups, profiles left out and only one backup kept: a full backup must ignore all three.
        let server = Server {
            folder: root.to_string_lossy().into_owned(),
            endpoint: "a".into(),
            max_backups: 1,
            ..Server::default()
        };
        let saves = server.saves_dir();
        std::fs::create_dir_all(&saves).unwrap();
        for file in [format!("{}.ark", server.map), "0002abcd.arkprofile".into(), "1234.arktribe".into()] {
            std::fs::write(saves.join(file), b"save").unwrap();
        }
        let engine = Engine::new(
            crate::config::Config {
                servers: vec![server.clone()],
                no_save: true,
                ..Default::default()
            },
            false,
        );
        let started = route(&request("POST", "/api/v1/servers/a/fullbackup", ""), &engine)
            .unwrap()
            .unwrap();
        assert_eq!(started["status"], STARTED);
        let begun = Instant::now();
        while engine.live()[0].backing_up && begun.elapsed() < Duration::from_secs(30) {
            thread::sleep(Duration::from_millis(50));
        }
        let status = attempt_status(engine.live()[0].last_full_backup, "completedAt");
        assert!(status["requestedAt"].is_string());
        assert!(status["completedAt"].is_string());
        assert!(status["failedAt"].is_null());
        let made = backup::list(&server.backups_dir());
        let names: Vec<String> = made
            .first()
            .map(|(path, _)| {
                zip::ZipArchive::new(std::fs::File::open(path).unwrap())
                    .unwrap()
                    .file_names()
                    .map(|name| name.unwrap().to_lowercase())
                    .collect()
            })
            .unwrap_or_default();
        let kept = made.first().is_some_and(|(path, _)| path.to_string_lossy().contains("_Manual"));
        let _ = std::fs::remove_dir_all(&root);
        assert_eq!(made.len(), 1, "one backup was made");
        assert!(kept, "an operator's full backup is not one the timer may prune");
        assert!(names.iter().any(|n| n.ends_with(".arkprofile")), "players are in it: {names:?}");
        assert!(names.iter().any(|n| n.ends_with(".arktribe")), "tribes are in it: {names:?}");
    }

    #[test]
    fn api_refuses_bad_input() {
        let engine = engine();
        let bad = route(&request("POST", "/api/v1/servers/0/players/x;DoExit/kick", ""), &engine).unwrap();
        assert!(bad.is_err(), "a player ID can't carry a second command");
        let no_command = route(&request("POST", "/api/v1/servers/0/rcon", "{}"), &engine).unwrap();
        assert!(no_command.is_err());
        let restore = route(&request("POST", "/api/v1/servers/0/backups/..%2Fsecret/restore", ""), &engine).unwrap();
        assert!(restore.is_err());
        assert!(route(&request("POST", "/api/v1/servers/0/format-disk", ""), &engine).is_none());
    }

    #[test]
    fn web_restore_requires_a_single_explicit_boolean_to_allow_another_owner() {
        assert_eq!(restore_confirmation(""), Ok(false));
        assert_eq!(restore_confirmation("{}"), Ok(false));
        assert_eq!(restore_confirmation(r#"{"allowOtherServer":false}"#), Ok(false));
        assert_eq!(restore_confirmation(r#"{"allowOtherServer":true}"#), Ok(true));

        let engine = engine();
        let path = "/api/v1/servers/0/backups/none.zip/restore";
        for body in [
            " ",
            "null",
            "[true]",
            r#"{"allowOtherServer":"true"}"#,
            r#"{"allowOtherServer":false,"allowOtherServer":true}"#,
            r#"{"allowOtherServer":true"#,
        ] {
            let refused = route(&request("POST", path, body), &engine).unwrap().unwrap_err();
            assert_eq!((refused.status, refused.error.as_str()), (BAD_REQUEST, "invalid_json"), "{body:?}");
        }
    }

    #[test]
    fn web_restore_resolves_the_profile_again_after_a_move_with_external_backups() {
        let root = std::env::temp_dir().join(format!("hub-web-moved-{}", crate::config::new_id()));
        let before = Server {
            endpoint: "permanent-id".into(),
            map: "Map".into(),
            folder: root.join("before").to_string_lossy().into_owned(),
            backup_dir: root.join("external").to_string_lossy().into_owned(),
            ..Server::default()
        };
        let after = Server {
            folder: root.join("after").to_string_lossy().into_owned(),
            ..before.clone()
        };
        for (profile, contents) in [(&before, "old install"), (&after, "new install")] {
            std::fs::create_dir_all(profile.saves_dir()).unwrap();
            std::fs::write(profile.saves_dir().join("Map.ark"), contents).unwrap();
        }
        let backups = before.backups_dir();
        std::fs::create_dir_all(&backups).unwrap();
        let name = "Map_01.01.2026_00.00.00.zip";
        crate::backup::zip_of(
            &backups.join(name),
            [("Map.ark", b"archived world")],
            None,
            zip::write::SimpleFileOptions::default(),
        );
        let engine = Engine::new(
            crate::config::Config {
                servers: vec![after.clone()],
                ..Default::default()
            },
            false,
        );
        let target = Target {
            index: 0,
            id: &before.endpoint,
            server: &before,
        };
        let refused = restore(&engine, target, name, false, false).unwrap_err();
        assert_eq!(refused.error, "backup_owner_confirmation_required");
        let target = Target {
            index: 0,
            id: &before.endpoint,
            server: &before,
        };
        assert_eq!(restore(&engine, target, name, true, false).unwrap()["status"], "restored");
        let mark = engine.world_mark(&after).expect("a restored world is no world lost");
        assert_eq!(mark.size, "archived world".len() as u64);
        assert_eq!(std::fs::read_to_string(before.saves_dir().join("Map.ark")).unwrap(), "old install");
        assert_eq!(
            std::fs::read_to_string(after.saves_dir().join("Map.ark")).unwrap(),
            "archived world"
        );
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn a_tool_schedule_edit_says_why_it_was_refused() {
        let engine = ided(&["a"]);
        engine.config().cli_enabled = true;
        // The tool looked while it could still control the server.
        let mut seen = engine.server(0).unwrap();
        seen.tool_access = 2;
        let edit = |seen: &Server, body: &str| {
            server_tools::route(
                &engine,
                Target {
                    index: 0,
                    id: "a",
                    server: seen,
                },
                "POST",
                "schedule",
                "",
                body,
                true,
            )
            .unwrap()
            .unwrap_err()
        };
        let later = r#"{"fields":{"restart_time":"04:00"}}"#;
        let lost = edit(&seen, later);
        assert_eq!((lost.status, lost.error.as_str()), ("403 Forbidden", "access_changed"));
        engine.config().servers[0].tool_access = 2;
        let moved = edit(
            &Server {
                folder: "elsewhere".into(),
                ..seen.clone()
            },
            later,
        );
        assert_eq!(moved.status, CONFLICT);
        let invalid = edit(&seen, r#"{"fields":{"restart_time":"25:00"}}"#);
        assert_eq!((invalid.status, invalid.error.as_str()), (BAD_REQUEST, "invalid_schedule"));
    }

    /// A minute ago, server `north` had 3 players on, and a server no longer listed had some too.
    fn with_history(engine: &Engine, dir: &std::path::Path) {
        engine.history.keep_at(dir.join("history.db"));
        let sample = crate::history::Sample {
            players: 3,
            cpu: 12.5,
            memory: 4096,
        };
        let at = chrono::Utc::now().timestamp() - 60;
        engine.history.record(at, &[("north".into(), sample), ("gone".into(), sample)]);
    }

    fn body_of(reply: &str) -> Value {
        serde_json::from_str(reply.split_once("\r\n\r\n").unwrap().1).unwrap()
    }

    #[test]
    fn reg_f5_a_watch_only_key_reads_a_servers_history_and_changes_nothing() {
        let dir = crate::paths::TestDir::new("hub-web-history");
        let (engine, watch, _) = keyed_engine();
        engine.config().servers[0].endpoint = "north".into();
        with_history(&engine, &dir);
        let peer = "198.51.100.62";
        let get = |path: &str| send_as(&engine, peer, true, "GET", path, &watch);
        let reply = get("/api/v1/servers/north/history?range=1h");
        assert!(reply.starts_with("HTTP/1.1 200 OK\r\n"), "{reply}");
        let body = body_of(&reply);
        let mut keys: Vec<_> = body.as_object().unwrap().keys().cloned().collect();
        keys.sort();
        assert_eq!(
            keys,
            [
                "average",
                "from",
                "id",
                "latest",
                "peak",
                "points",
                "range",
                "samples",
                "stepSeconds",
                "to"
            ],
            "times and the three values only"
        );
        assert_eq!(
            (body["id"].as_str(), body["range"].as_str(), body["samples"].as_u64()),
            (Some("north"), Some("1h"), Some(1))
        );
        assert_eq!(body["latest"], json!({ "players": 3.0, "cpu": 12.5, "memory": 4096.0 }));
        assert_eq!(body_of(&get("/api/v1/servers/north/history"))["range"], "24h", "a day unless asked");
        let extended = body_of(&get("/api/v1/servers/north/history?range=1h&events=1"));
        let events = extended["events"].as_array().unwrap();
        assert_eq!(events.len(), 1);
        let at = events[0]["at"].as_i64().unwrap();
        let step = body["stepSeconds"].as_i64().unwrap();
        assert_eq!(body["points"][0]["at"], at / step * step);
        let marker = crate::history::Marker::new(at, crate::history::Kind::PlayerPeak);
        assert_eq!(events[0]["label"], marker.description());
        for bad in ["2h", "1H", "", "24h%20", "-1h"] {
            let reply = get(&format!("/api/v1/servers/north/history?range={bad}"));
            assert!(reply.starts_with("HTTP/1.1 400 Bad Request\r\n"), "{bad}: {reply}");
            assert_eq!(body_of(&reply)["error"], "invalid_range", "{bad}");
        }
        assert!(watch_refused(&send_as(
            &engine,
            peer,
            true,
            "POST",
            "/api/v1/servers/north/history",
            &watch
        )));
        // Rows kept for a server no longer listed are never read back.
        let gone = get("/api/v1/servers/gone/history?range=1h");
        assert!(gone.starts_with("HTTP/1.1 404"), "{gone}");
        assert!(!gone.contains("samples") && !gone.contains("points"), "{gone}");
        assert!(HELP
            .iter()
            .any(|(method, path, _)| (*method, *path) == ("GET", "/api/v1/servers/{id}/history")));
    }

    #[test]
    fn reg_f5_a_hidden_servers_history_is_not_found_by_tools_like_its_other_reads() {
        let dir = crate::paths::TestDir::new("hub-pipe-history");
        let engine = ided(&["north"]);
        with_history(&engine, &dir);
        let read = |path: &str| dispatch(&engine, "GET", path, "", false);
        engine.config().servers[0].tool_access = 0;
        let hidden = read("/api/v1/servers/north/history?range=1h");
        assert_eq!(hidden, read("/api/v1/servers/north"), "the same answer as for the server itself");
        assert_eq!(hidden.0, 404);
        assert_eq!(
            read("/api/v1/servers/north/history?range=bogus"),
            hidden,
            "not even whether the range is good"
        );
        engine.config().servers[0].tool_access = WATCH_ONLY;
        let (status, body) = read("/api/v1/servers/north/history?range=1h");
        assert_eq!((status, body["samples"].as_u64()), (200, Some(1)));
        assert_eq!(read("/api/v1/servers/gone/history?range=1h").0, 404);
    }

    #[test]
    fn reg_f5_a_months_history_is_one_bounded_reply() {
        let dir = crate::paths::TestDir::new("hub-history-bound");
        let engine = ided(&["north"]);
        with_history(&engine, &dir);
        let now = chrono::Utc::now().timestamp();
        {
            let db = rusqlite::Connection::open(dir.join("history.db")).unwrap();
            db.execute_batch("BEGIN").unwrap();
            for minute in 2..=30 * 24 * 60 {
                db.execute(
                    "INSERT INTO samples SELECT id, ?1, 70, 123, 21000000000 FROM servers WHERE endpoint = 'north'",
                    [now - minute * 60],
                )
                .unwrap();
            }
            db.execute_batch("COMMIT").unwrap();
        }
        let (status, body) = dispatch(&engine, "GET", "/api/v1/servers/north/history?range=30d", "", true);
        assert_eq!(status, 200);
        assert!(body["samples"].as_u64().unwrap() >= 43_000, "{}", body["samples"]);
        let points = body["points"].as_array().unwrap().len();
        assert!(points <= crate::history::CHART_POINTS + 1, "{points} points");
        let size = body.to_string().len();
        assert!(size < 64 * 1024, "{size} bytes");
    }

    #[test]
    fn reg_f5_a_history_read_that_outlives_its_server_answers_as_if_it_was_never_there() {
        let dir = crate::paths::TestDir::new("hub-history-outlived");
        let engine = ided(&["north", "south"]);
        with_history(&engine, &dir);
        engine.config().servers[0].tool_access = WATCH_ONLY;
        let (entered_tx, entered) = std::sync::mpsc::channel();
        let (go_tx, go) = std::sync::mpsc::channel::<()>();
        let go = std::sync::Mutex::new(go);
        *lock(&engine.history.before_read) = Some(Box::new(move || {
            entered_tx.send(()).unwrap();
            let _ = lock(&go).recv();
        }));
        let ask = |administrator: bool| {
            let engine = engine.clone();
            std::thread::spawn(move || dispatch(&engine, "GET", "/api/v1/servers/north/history?range=1h", "", administrator))
        };
        // Hidden from tools while a tool's read waits.
        let reading = ask(false);
        entered.recv_timeout(Duration::from_secs(5)).unwrap();
        engine.config().servers[0].tool_access = 0;
        go_tx.send(()).unwrap();
        let hidden = reading.join().unwrap();
        assert_eq!(
            hidden,
            dispatch(&engine, "GET", "/api/v1/servers/north", "", false),
            "as for the server itself"
        );
        assert_eq!(hidden.0, 404);
        // Removed while the page's read waits.
        let reading = ask(true);
        entered.recv_timeout(Duration::from_secs(5)).unwrap();
        engine.live().remove(0);
        engine.config().servers.remove(0);
        go_tx.send(()).unwrap();
        let (status, body) = reading.join().unwrap();
        assert_eq!((status, body["error"].as_str()), (404, Some("server_not_found")), "{body}");
        assert!(
            !body.to_string().contains("sessionName") && !body.to_string().contains("samples"),
            "{body}"
        );
    }

    #[test]
    fn reg_f5_an_id_with_a_percent_in_it_is_looked_up_again_as_it_was_asked() {
        let dir = crate::paths::TestDir::new("hub-history-percent");
        let engine = ided(&["north%41", "south"]);
        engine.history.keep_at(dir.join("history.db"));
        let sample = crate::history::Sample {
            players: 3,
            cpu: 12.5,
            memory: 4096,
        };
        engine
            .history
            .record(chrono::Utc::now().timestamp() - 60, &[("north%41".into(), sample)]);
        let path = "/api/v1/servers/north%2541/history?range=1h";
        let (status, body) = dispatch(&engine, "GET", path, "", true);
        assert_eq!((status, body["samples"].as_u64()), (200, Some(1)), "still there: {body}");

        let (entered_tx, entered) = std::sync::mpsc::channel();
        let (go_tx, go) = std::sync::mpsc::channel::<()>();
        let go = std::sync::Mutex::new(go);
        *lock(&engine.history.before_read) = Some(Box::new(move || {
            entered_tx.send(()).unwrap();
            let _ = lock(&go).recv();
        }));
        let reading = {
            let engine = engine.clone();
            std::thread::spawn(move || dispatch(&engine, "GET", path, "", true))
        };
        entered.recv_timeout(Duration::from_secs(5)).unwrap();
        engine.live().remove(0);
        engine.config().servers.remove(0);
        go_tx.send(()).unwrap();
        let vanished = reading.join().unwrap();
        assert_eq!(
            vanished,
            dispatch(&engine, "GET", "/api/v1/servers/north%2541", "", true),
            "the ordinary answer"
        );
        assert_eq!(vanished.1["id"], "north%41", "{}", vanished.1);
    }

    #[test]
    fn host_base64_ipv4_mapped_and_security_headers_are_enforced() {
        // Malformed bracketed hosts and trailing suffixes must never pass host_allowed.
        for bad in [
            "[::1]evil.example",
            "[::1]:notaport",
            "[localhost]",
            "[127.0.0.1]",
            "127.0.0.1:",
            "localhost/evil",
            "localhost@evil.example",
        ] {
            assert!(!host_allowed(Some(bad), ""), "{bad}");
        }
        assert!(host_allowed(Some("[::1]:8443"), ""));

        // IPv4-mapped IPv6 addresses normalize to their IPv4 equivalents.
        let mapped_loopback: IpAddr = "::ffff:127.0.0.1".parse().unwrap();
        assert_eq!(client_key(mapped_loopback), IpAddr::from([127, 0, 0, 1]));
        let mapped_lan: IpAddr = "::ffff:192.168.1.5".parse().unwrap();
        assert_eq!(client_key(mapped_lan), "192.168.1.5".parse::<IpAddr>().unwrap());

        // Malformed base64 padding and non-zero leftover bits are rejected.
        for bad in ["=====", "a", "aG=", "aGk===", "YWRtaW46c2VjcmV0A", "aGl="] {
            assert!(from_base64(bad).is_none(), "{bad}");
        }
        assert_eq!(from_base64("aGk=").unwrap(), b"hi");

        // Page and API replies carry nosniff / cache-control / referrer hardening headers.
        let page = page_reply("GET / HTTP/1.1\r\nHost: localhost\r\n\r\n", true);
        assert!(page.contains("X-Content-Type-Options: nosniff\r\n"));
        assert!(page.contains("Referrer-Policy: no-referrer\r\n"));

        let (engine, watch, _) = keyed_engine();
        let reply = send_as(&engine, "198.51.100.70", true, "GET", "/api/v1/servers/", &watch);
        assert!(reply.contains("X-Hub-Access: watch\r\n"), "{reply}");
        assert!(reply.contains("X-Content-Type-Options: nosniff\r\n"), "{reply}");
        assert!(reply.contains("Cache-Control: no-store\r\n"), "{reply}");
        lock(&FAILURES).remove(&"198.51.100.70".parse().unwrap());
    }

    fn https_exchange(
        engine: &Arc<Engine>,
        tls: &Arc<rustls::ServerConfig>,
        certificate: &[u8],
        method: &str,
        path: &str,
        token: Option<&str>,
        body: &str,
    ) -> String {
        let (address, server) = one_connection(engine.clone(), Some(tls.clone()), REQUEST_LIMIT);
        let auth = token.map_or_else(String::new, |token| format!("Authorization: Bearer {token}\r\n"));
        let length = if method == "POST" || !body.is_empty() {
            format!("Content-Length: {}\r\n", body.len())
        } else {
            String::new()
        };
        let wire = format!("{method} {path} HTTP/1.1\r\nHost: localhost\r\n{auth}{length}Connection: close\r\n\r\n{body}");
        let reply = https(address, "localhost", trusting(certificate), &wire).unwrap();
        server.join().unwrap().unwrap();
        reply
    }

    #[test]
    fn o1_to_o10_web_endpoints_enforce_http_auth_watch_only_and_host_boundaries() {
        let _guard = lock(&BACKUP_TEST_LOCK);
        let root = crate::paths::TestDir::new("hub-web-o1-o10-http");
        let backups_dir = root.join("backups");
        std::fs::create_dir_all(&backups_dir).unwrap();
        let (engine, watch, control) = keyed_engine();
        {
            let mut config = engine.config();
            config.servers = vec![
                Server {
                    endpoint: "alpha".into(),
                    name: "Alpha".into(),
                    map: "Island_WP".into(),
                    folder: root.to_string_lossy().into_owned(),
                    backup_dir: backups_dir.to_string_lossy().into_owned(),
                    mods: vec![111, 222],
                    dev_mods: vec![222],
                    tool_access: CONTROL,
                    rcon_password: "synthetic-rcon-secret".into(),
                    server_password: "synthetic-join-secret".into(),
                    webhook_url: "https://example.invalid/hook-secret".into(),
                    ..Server::default()
                },
                Server {
                    endpoint: "hidden".into(),
                    name: "Hidden".into(),
                    map: "Island_WP".into(),
                    folder: root.to_string_lossy().into_owned(),
                    backup_dir: backups_dir.to_string_lossy().into_owned(),
                    tool_access: 0,
                    ..Server::default()
                },
            ];
            let mut live = engine.live();
            live.resize_with(config.servers.len(), Live::default);
        }
        let ini_dir = engine.server(0).unwrap().ini_dir();
        std::fs::create_dir_all(&ini_dir).unwrap();
        std::fs::write(
            ini_dir.join("Game.ini"),
            "[/Script/ShooterGame.ShooterGameMode]\nBabyMatureSpeedMultiplier=4\nPrivateKey=synthetic-ini-secret\n",
        )
        .unwrap();
        let backups_dir = engine.config().servers[0].backups_dir();
        std::fs::create_dir_all(&backups_dir).unwrap();
        let alpha_zip = "Island_WP_25.11.2026_13.04.00_Manual.zip";
        let hidden_zip = "Island_WP_25.11.2026_13.05.00_Manual.zip";
        backup::zip_of(
            &backups_dir.join(alpha_zip),
            [("Island_WP.ark", "save")],
            Some("ArkServerHub backup v1 owner=alpha".into()),
            zip::write::SimpleFileOptions::default(),
        );
        backup::zip_of(
            &backups_dir.join(hidden_zip),
            [("Island_WP.ark", "save")],
            Some("ArkServerHub backup v1 owner=hidden".into()),
            zip::write::SimpleFileOptions::default(),
        );
        engine.history.keep_at(root.join("history.db"));
        engine.history.mark("alpha", crate::history::Kind::Start);
        let sample = crate::history::Sample {
            players: 2,
            cpu: 10.0,
            memory: 2048,
        };
        engine.history.record(
            chrono::Utc::now().timestamp() - 60,
            &[("alpha".into(), sample), ("hidden".into(), sample)],
        );

        let identity = crate::tls::tests::throwaway();
        let tls = identity.server_config().unwrap();
        let call = |method: &str, path: &str, token: Option<&str>, body: &str| {
            https_exchange(&engine, &tls, &identity.certificate, method, path, token, body)
        };

        // Unauthenticated requests are rejected before reaching any new endpoint.
        let unauth = call("GET", "/api/v1/servers/alpha/startup", None, "");
        assert!(unauth.starts_with("HTTP/1.1 401 Unauthorized\r\n"), "{unauth}");

        // Watch-only keys may read O1/O2/O3/O5/O7/O8/O9 /api/v1 projections without leaking secrets.
        let original = engine.server(0).unwrap();
        {
            let mut config = engine.config();
            let server = &mut config.servers[0];
            server.mods.clear();
            server.dev_mods.clear();
            server.hold_empty_mods = true;
            engine.seed_modded_ready_run(server);
        }
        let allowed = call("GET", "/api/v1/servers/alpha/startup", Some(&control), "");
        assert!(body_of(&allowed)["emptyStartRevision"].is_string(), "{allowed}");
        let startup = call("GET", "/api/v1/servers/alpha/startup", Some(&watch), "");
        assert!(startup.starts_with("HTTP/1.1 200 OK\r\n"), "{startup}");
        let startup_json = body_of(&startup);
        assert_eq!(startup_json["id"], "alpha");
        assert!(startup_json["emptyStartRevision"].is_null());
        assert!(startup_json["nextMods"].is_array());
        engine.config().servers[0].tool_access = WATCH_ONLY;
        let restricted = call("GET", "/api/v1/servers/alpha/startup", Some(&control), "");
        assert!(restricted.starts_with("HTTP/1.1 200 OK\r\n"), "{restricted}");
        assert!(body_of(&restricted)["emptyStartRevision"].is_null());
        engine.config().servers[0] = original;

        let breeding = call("GET", "/api/v1/servers/alpha/breeding?growth=8&species=1", Some(&watch), "");
        assert!(breeding.starts_with("HTTP/1.1 200 OK\r\n"), "{breeding}");
        let breeding_json = body_of(&breeding);
        assert_eq!(breeding_json["id"], "alpha");
        assert_eq!(breeding_json["scenarios"][0]["rates"][1], 4.0);
        assert_eq!(breeding_json["scenarios"][2]["rates"][1], 8.0);
        assert!(!breeding.contains("synthetic-"));

        let calendar = call("GET", "/api/v1/servers/alpha/calendar", Some(&watch), "");
        assert!(calendar.starts_with("HTTP/1.1 200 OK\r\n"), "{calendar}");
        let calendar_json = body_of(&calendar);
        assert_eq!(calendar_json["id"], "alpha");
        assert_eq!(calendar_json["map"], "Island_WP");
        assert_eq!(calendar_json["mods"], json!(["111"]));
        assert!(!calendar.contains("synthetic-"));

        let history = call("GET", "/api/v1/servers/alpha/history?range=1h&events=1", Some(&watch), "");
        assert!(history.starts_with("HTTP/1.1 200 OK\r\n"), "{history}");
        let history_json = body_of(&history);
        assert!(history_json["events"].as_array().is_some_and(|events| !events.is_empty()));

        // Watch-only keys cannot POST to any new /api/v1 route or reach any O1-O10 /api/host/ route.
        let test_path = format!("/api/v1/servers/alpha/backups/{alpha_zip}/test");
        for path in [
            "/api/v1/servers/alpha/startup".to_string(),
            "/api/v1/servers/alpha/breeding".into(),
            "/api/v1/servers/alpha/calendar".into(),
            test_path.clone(),
            format!("{test_path}?job=0123456789abcdef"),
            format!("{test_path}?cancel=0123456789abcdef"),
        ] {
            let reply = call("POST", &path, Some(&watch), "");
            assert!(watch_refused(&reply), "POST {path}: {reply}");
        }
        for (method, path, body) in [
            ("GET", "/api/host/1/profiles", ""),
            ("GET", "/api/host/1/profiles/alpha/stats/startup", ""),
            ("GET", "/api/host/1/profiles/alpha/stats/mod-review", ""),
            ("GET", "/api/host/1/profiles/alpha/stats/mod-requirements", ""),
            ("GET", "/api/host/1/profiles/alpha/players/history", ""),
            ("GET", "/api/host/1/profiles/alpha/ini?file=game", ""),
            ("POST", "/api/host/1/players/investigate", "{}"),
            ("POST", "/api/host/1/profiles/alpha/mods/copy", "{}"),
            ("POST", "/api/host/1/profiles/alpha/mods/update", "{}"),
            ("POST", "/api/host/1/profiles/alpha/start", "{}"),
            ("POST", "/api/host/1/profiles/alpha/ini", "{}"),
        ] {
            let reply = call(method, path, Some(&watch), body);
            assert!(
                watch_refused(&reply) && reply.contains("needs a key set to Control"),
                "{method} {path}: {reply}"
            );
        }

        // O4 web backup test rejects GET and non-empty POST bodies, runs with Control, and rejects other owners.
        assert!(call("GET", &test_path, Some(&control), "").starts_with("HTTP/1.1 404 "));
        assert!(call("POST", &test_path, Some(&control), "{}").starts_with("HTTP/1.1 404 "));
        let start_job = |path: &str| {
            let deadline = Instant::now() + Duration::from_secs(60);
            loop {
                let reply = call("POST", path, Some(&control), "");
                if reply.starts_with("HTTP/1.1 409 ") && reply.contains("\"error\":\"test_busy\"") && Instant::now() < deadline {
                    thread::sleep(Duration::from_millis(10));
                    continue;
                }
                assert!(reply.starts_with("HTTP/1.1 202 Accepted\r\n"), "{path}: {reply}");
                return body_of(&reply)["jobId"].as_str().unwrap().to_owned();
            }
        };
        let wait_job = |path: &str, job_id: &str| {
            let poll = format!("{path}?job={job_id}");
            let deadline = Instant::now() + Duration::from_secs(60);
            loop {
                let reply = call("POST", &poll, Some(&control), "");
                assert!(reply.starts_with("HTTP/1.1 200 OK\r\n"), "{poll}: {reply}");
                let json = body_of(&reply);
                if json["status"] != "running" {
                    return json;
                }
                assert!(Instant::now() < deadline);
                thread::sleep(Duration::from_millis(10));
            }
        };

        let job_id = start_job(&test_path);
        // A Watch-only key cannot poll or cancel an active Control job; another server cannot poll it either.
        assert!(watch_refused(&call("POST", &format!("{test_path}?job={job_id}"), Some(&watch), "")));
        assert!(watch_refused(&call(
            "POST",
            &format!("{test_path}?cancel={job_id}"),
            Some(&watch),
            ""
        )));
        let wrong_server = call(
            "POST",
            &format!("/api/v1/servers/hidden/backups/{alpha_zip}/test?job={job_id}"),
            Some(&control),
            "",
        );
        assert!(wrong_server.starts_with("HTTP/1.1 404 Not Found\r\n"), "{wrong_server}");
        let done = wait_job(&test_path, &job_id);
        assert_eq!(
            (&done["status"], &done["verified"], &done["files"]),
            (&json!("completed"), &json!(true), &json!(1))
        );
        assert!(!done.to_string().contains(alpha_zip));

        // Testing a backup tagged for a different (hidden) profile in the shared backup directory fails ownership.
        let hidden_test_path = format!("/api/v1/servers/alpha/backups/{hidden_zip}/test");
        let foreign_job = start_job(&hidden_test_path);
        let foreign = wait_job(&hidden_test_path, &foreign_job);
        assert_eq!((&foreign["status"], &foreign["verified"]), (&json!("failed"), &json!(false)));

        // Downgrading the Control key to Watch-only takes effect immediately on the next request.
        engine.config().api_keys[1].access = WATCH_ONLY;
        assert!(watch_refused(&call(
            "POST",
            &format!("{test_path}?job={job_id}"),
            Some(&control),
            "",
        )));
    }

    #[test]
    fn o1_to_o10_pipe_and_startup_recheck_hide_restricted_or_removed_profiles() {
        let root = crate::paths::TestDir::new("hub-web-o1-o10-pipe");
        let backups_dir = root.join("backups");
        std::fs::create_dir_all(&backups_dir).unwrap();
        let make = |endpoint: &str, tool_access: u8| Server {
            endpoint: endpoint.into(),
            name: endpoint.into(),
            map: "Island_WP".into(),
            folder: root.to_string_lossy().into_owned(),
            backup_dir: backups_dir.to_string_lossy().into_owned(),
            tool_access,
            ..Server::default()
        };
        let engine = Engine::new(
            crate::config::Config {
                servers: vec![make("hidden", 0), make("watch", WATCH_ONLY), make("control", CONTROL)],
                no_save: true,
                ..Default::default()
            },
            false,
        );
        let backups_dir = engine.config().servers[2].backups_dir();
        std::fs::create_dir_all(&backups_dir).unwrap();
        let alpha_zip = "Island_WP_25.11.2026_13.04.00_Manual.zip";
        let hidden_zip = "Island_WP_25.11.2026_13.05.00_Manual.zip";
        backup::zip_of(
            &backups_dir.join(alpha_zip),
            [("Island_WP.ark", "save")],
            Some("ArkServerHub backup v1 owner=control".into()),
            zip::write::SimpleFileOptions::default(),
        );
        backup::zip_of(
            &backups_dir.join(hidden_zip),
            [("Island_WP.ark", "save")],
            Some("ArkServerHub backup v1 owner=hidden".into()),
            zip::write::SimpleFileOptions::default(),
        );
        engine.history.keep_at(root.join("history.db"));
        engine.history.mark("hidden", crate::history::Kind::Start);
        engine.history.mark("watch", crate::history::Kind::Start);
        let sample = crate::history::Sample {
            players: 1,
            cpu: 5.0,
            memory: 1024,
        };
        engine.history.record(
            chrono::Utc::now().timestamp() - 60,
            &[("hidden".into(), sample), ("watch".into(), sample)],
        );

        let missing = dispatch(&engine, "GET", "/api/v1/servers/hidden", "", false);
        assert_eq!((missing.0, missing.1["error"].as_str()), (404, Some("server_not_found")));
        let hidden_test = format!("/api/v1/servers/hidden/backups/{hidden_zip}/test");
        for (method, path) in [
            ("GET", "/api/v1/servers/hidden/startup"),
            ("GET", "/api/v1/servers/hidden/breeding"),
            ("GET", "/api/v1/servers/hidden/calendar"),
            ("GET", "/api/v1/servers/hidden/history?range=1h&events=1"),
            ("GET", "/api/v1/servers/hidden/checks"),
            ("POST", hidden_test.as_str()),
        ] {
            assert_eq!(dispatch(&engine, method, path, "", false), missing, "{method} {path}");
        }

        // Watch-only tool server cannot POST backup tests and gets no web-only history events overlay.
        let (status, body) = dispatch(
            &engine,
            "POST",
            &format!("/api/v1/servers/watch/backups/{alpha_zip}/test"),
            "",
            false,
        );
        assert_eq!((status, body["error"].as_str()), (403, Some("watch_only")), "{body}");
        let (status, body) = dispatch(&engine, "GET", "/api/v1/servers/watch/history?range=1h&events=1", "", false);
        assert_eq!(status, 200);
        assert!(body.get("events").is_none(), "pipe omits web-only events overlay: {body}");

        // A visible tool server listing a shared backup directory never learns about a hidden server's archive.
        let (status, list) = dispatch(&engine, "GET", "/api/v1/servers/control/backups", "", false);
        assert_eq!(status, 200);
        let listed = list.to_string();
        assert!(listed.contains(alpha_zip) && !listed.contains(hidden_zip), "{listed}");

        // Removing a profile makes startup return 404 server_not_found instead of stale data.
        assert_eq!(dispatch(&engine, "GET", "/api/v1/servers/control/startup", "", true).0, 200);
        engine.remove_server(2).unwrap();
        let removed = dispatch(&engine, "GET", "/api/v1/servers/control/startup", "", true);
        assert_eq!((removed.0, removed.1["error"].as_str()), (404, Some("server_not_found")));
    }
}
