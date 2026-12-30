use std::io;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

use crate::catalogue::{Safety, Tool, TOOLS, UNTRUSTED};

const VERSIONS: [&str; 4] = ["2026-07-28", "2025-11-25", "2025-06-18", "2025-03-26"];
const PROTOCOL: &str = "io.modelcontextprotocol/protocolVersion";
const CAPABILITIES: &str = "io.modelcontextprotocol/clientCapabilities";
const CLIENT_INFO: &str = "io.modelcontextprotocol/clientInfo";
const SERVER_INFO: &str = "io.modelcontextprotocol/serverInfo";
const TEXT_LIMIT: usize = 64 * 1024;
const POLL_INTERVAL: Duration = Duration::from_secs(2);
pub const HELLO: &str = "/ipc/hello";

#[derive(Clone, Debug, Serialize)]
pub struct PipeRequest {
    v: u8,
    pub(crate) method: &'static str,
    pub path: String,
    pub(crate) body: Value,
    source: &'static str,
    client: String,
    #[serde(skip)]
    pub timeout: Duration,
}

impl PipeRequest {
    fn new(method: &'static str, path: String, body: Value, source: &'static str, client: &str) -> Self {
        // Outlast the hub: 120 s for a restore or wipe, 20 s for a console command, so a command
        // that is still running is never given up on and sent again.
        let seconds = match path.rsplit('/').next() {
            _ if method != "POST" => 10,
            Some("restore" | "wipe") => 125,
            Some("chat" | "broadcast" | "kick" | "ban" | "unban" | "rcon" | "saveworld" | "destroy") => 35,
            _ => 10,
        };
        let timeout = Duration::from_secs(seconds);
        Self {
            v: 1,
            method,
            path,
            body,
            source,
            timeout,
            client: client.chars().filter(|c| !c.is_control()).take(100).collect(),
        }
    }
}

#[derive(Debug, Deserialize)]
#[cfg_attr(not(any(windows, target_os = "linux")), allow(dead_code))]
pub struct PipeReply {
    /// Checked by the shared socket client on Linux before the reply is built.
    #[cfg_attr(target_os = "linux", allow(dead_code))]
    pub v: u8,
    pub status: u16,
    pub body: Value,
}

impl PipeReply {
    pub fn ok(&self) -> bool {
        (200..300).contains(&self.status)
    }

    pub fn message(&self) -> String {
        let error = self.body["error"].as_str().unwrap_or("refused");
        match self.body["message"].as_str() {
            Some(message) => format!("{error}: {message}"),
            None => error.to_owned(),
        }
    }
}

#[derive(Debug)]
#[cfg_attr(not(windows), allow(dead_code))]
pub enum ClientError {
    NotRunning,
    AccessOff,
    Denied,
    #[cfg(target_os = "linux")]
    SocketDenied(String),
    Timeout,
    Busy,
    Invalid(String),
    Internal(String),
    Remote {
        exit: u8,
        body: Value,
    },
}

impl ClientError {
    fn code(&self) -> &str {
        match self {
            Self::NotRunning => "hub_not_running",
            Self::AccessOff => "access_off",
            Self::Denied => "access_denied",
            #[cfg(target_os = "linux")]
            Self::SocketDenied(_) => "access_denied",
            Self::Timeout => "timeout",
            Self::Busy => "busy",
            Self::Invalid(_) => "invalid_request",
            Self::Internal(_) => "internal",
            Self::Remote { body, .. } => body["error"].as_str().unwrap_or("remote_error"),
        }
    }

    pub fn message(&self) -> &str {
        match self {
            #[cfg(not(target_os = "linux"))]
            Self::NotRunning => "Ark Server Hub isn't running",
            // Also when the socket is missing because the runtime folder belongs to a stopped service.
            #[cfg(target_os = "linux")]
            Self::NotRunning => "Ark Server Hub isn't running. Start it with systemctl start ark-server-hub.",
            Self::AccessOff => "Ark Server Hub is running but AI and script access is off in App settings, CLI and MCP",
            Self::Denied => "Ark Server Hub is running under another Windows account",
            #[cfg(target_os = "linux")]
            Self::SocketDenied(message) => message,
            Self::Timeout => "Timed out waiting for Ark Server Hub",
            Self::Busy => "Ark Server Hub is busy. Try again shortly.",
            Self::Invalid(message) | Self::Internal(message) => message,
            Self::Remote { body, .. } => body["message"].as_str().unwrap_or_else(|| self.code()),
        }
    }

    pub fn body(&self) -> Value {
        if let Self::Remote { body, .. } = self {
            return body.clone();
        }
        json!({"error": self.code(), "message": self.message()})
    }
}

pub type Transport<'a> = dyn FnMut(PipeRequest) -> Result<PipeReply, ClientError> + 'a;

pub trait Sink {
    fn send(&mut self, message: Value) -> io::Result<()>;

    fn cancelled(&self) -> bool {
        false
    }

    fn now(&self) -> Instant {
        Instant::now()
    }

    fn pause(&mut self, duration: Duration) {
        std::thread::sleep(duration);
    }
}

/// One message as a line of stdout.
pub fn frame(message: &Value) -> io::Result<String> {
    let mut line = serde_json::to_string(message)?;
    line.push('\n');
    Ok(line)
}

pub fn get(path: &str, source: &'static str, client: &str) -> PipeRequest {
    PipeRequest::new("GET", path.into(), Value::Null, source, client)
}

fn encode(text: &str) -> String {
    use std::fmt::Write;

    let mut encoded = String::new();
    for byte in text.bytes() {
        if byte.is_ascii_alphanumeric() || b"-_.~".contains(&byte) {
            encoded.push(char::from(byte));
        } else {
            let _ = write!(encoded, "%{byte:02X}");
        }
    }
    encoded
}

fn decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hi = (bytes[i + 1] as char).to_digit(16);
            let lo = (bytes[i + 2] as char).to_digit(16);
            if let (Some(hi), Some(lo)) = (hi, lo) {
                out.push(((hi << 4) | lo) as u8);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn encode_segment(text: &str) -> String {
    match text {
        "." => "%2E".to_owned(),
        ".." => "%2E%2E".to_owned(),
        _ => encode(text),
    }
}

fn request(tool: &Tool, args: &Value, source: &'static str, client: &str) -> PipeRequest {
    let mut path = String::new();
    for segment in tool.path.split('/') {
        if segment.is_empty() {
            continue;
        }
        path.push('/');
        if let Some(name) = segment.strip_prefix('{').and_then(|s| s.strip_suffix('}')) {
            path.push_str(&encode_segment(args[name].as_str().unwrap_or_default()));
        } else {
            path.push_str(segment);
        }
    }
    let mut body = Map::new();
    let mut separator = '?';
    for arg in tool.args {
        if tool.path.contains(&format!("{{{}}}", arg.name)) || matches!(arg.name, "wait" | "timeoutSeconds") {
            continue;
        }
        let Some(value) = args.get(arg.name) else {
            continue;
        };
        if tool.method == "GET" {
            path.push(separator);
            path.push_str(arg.name);
            path.push('=');
            let text = value.as_str().map_or_else(|| value.to_string(), str::to_owned);
            path.push_str(&encode(&text));
            separator = '&';
        } else {
            body.insert(arg.name.to_owned(), value.clone());
        }
    }
    let body = if body.is_empty() { Value::Null } else { Value::Object(body) };
    PipeRequest::new(tool.method, path, body, source, client)
}

pub struct Progress<'a> {
    pub sink: &'a mut dyn Sink,
    pub token: Option<&'a Value>,
    tick: u32,
    last: Option<Instant>,
}

impl<'a> Progress<'a> {
    pub fn new(sink: &'a mut dyn Sink, token: Option<&'a Value>) -> Self {
        Self {
            sink,
            token,
            tick: 0,
            last: None,
        }
    }

    fn report(&mut self, message: &str) {
        let Some(token) = self.token else { return };
        let now = self.sink.now();
        if self.last.is_some_and(|last| now.duration_since(last) < Duration::from_secs(1)) || self.sink.cancelled() {
            return;
        }
        self.last = Some(now);
        self.tick += 1;
        let _ = self.sink.send(json!({
            "jsonrpc": "2.0", "method": "notifications/progress",
            "params": {"progressToken": token, "progress": self.tick, "message": message}
        }));
    }

    /// Waits `interval`, or until the deadline when that comes first.
    fn pause(&mut self, deadline: Instant, interval: Duration) -> Result<(), ClientError> {
        self.check(deadline)?;
        let remaining = deadline.saturating_duration_since(self.sink.now());
        self.sink.pause(interval.min(remaining));
        self.check(deadline)
    }

    fn check(&self, deadline: Instant) -> Result<(), ClientError> {
        if self.sink.cancelled() || self.sink.now() >= deadline {
            return Err(ClientError::Timeout);
        }
        Ok(())
    }
}

fn poll(
    transport: &mut Transport<'_>,
    mut request: PipeRequest,
    deadline: Instant,
    progress: &Progress<'_>,
) -> Result<PipeReply, ClientError> {
    progress.check(deadline)?;
    request.timeout = request.timeout.min(deadline.saturating_duration_since(progress.sink.now()));
    transport(request)
}

fn wait_events(
    args: &Value,
    mut request: PipeRequest,
    transport: &mut Transport<'_>,
    progress: &mut Progress<'_>,
) -> Result<PipeReply, ClientError> {
    let deadline = progress.sink.now() + Duration::from_secs(args["timeoutSeconds"].as_u64().unwrap_or(30).min(300));
    let mut from_now = args.get("since").is_none();
    let base = request
        .path
        .split(['?', '&'])
        .filter(|part| !part.starts_with("since="))
        .collect::<Vec<_>>();
    let base = match base.split_first() {
        Some((path, [])) => (*path).to_owned(),
        Some((path, query)) => format!("{path}?{}", query.join("&")),
        None => unreachable!("the event path is present"),
    };
    loop {
        let reply = poll(transport, request.clone(), deadline, progress)?;
        if !reply.ok()
            || (!from_now && (reply.body["missed"] == true || reply.body["events"].as_array().is_some_and(|events| !events.is_empty())))
        {
            return Ok(reply);
        }
        from_now = false;
        let cursor = reply.body["cursor"]
            .as_str()
            .ok_or_else(|| ClientError::Internal("The event reply has no cursor".into()))?;
        let separator = if base.contains('?') { '&' } else { '?' };
        request.path = format!("{base}{separator}since={}", encode(cursor));
        progress.report("Waiting for an event");
        if progress.pause(deadline, POLL_INTERVAL).is_err() {
            if progress.sink.cancelled() {
                return Err(ClientError::Timeout);
            }
            // No event in time: hand back the cursor so the next wait misses nothing in between.
            return Ok(reply);
        }
    }
}

fn job_message(body: &Value) -> String {
    if let Some(phase) = body["job"]["phase"].as_str() {
        if let Some(percent) = body["job"]["percent"].as_f64() {
            return format!("{phase} {percent:.0}%");
        }
        return phase.to_owned();
    }
    if let Some(seconds) = body["countdownSeconds"].as_u64().filter(|seconds| *seconds > 0) {
        return format!("Shutdown in {seconds}s");
    }
    body["state"].as_str().unwrap_or("Waiting for the server").to_owned()
}

/// How long to wait before repeating a read that failed but may be repeated: one whose reply was lost,
/// or one a remote Hub refused with 429, which arrives as an error over `--host`. Reads change nothing, so
/// a wait keeps reading until its deadline.
fn read_again_after(error: &ClientError) -> Option<Duration> {
    let ClientError::Remote { exit, body } = error else {
        return None;
    };
    if lost_reply(error) {
        return Some(POLL_INTERVAL);
    }
    if *exit != 7 && body["error"] != "rate_limited" {
        return None;
    }
    let asked = body["retryAfter"]
        .as_u64()
        .or_else(|| body["retryAfter"].as_str().and_then(|text| text.trim().parse().ok()));
    Some(asked.map_or(POLL_INTERVAL, |seconds| Duration::from_secs(seconds).max(POLL_INTERVAL)))
}

/// The host may have accepted a mutation whose result this client never saw. Nothing is sent again.
/// The caller gets the ids to look the result up, rather than a bare error it might answer by sending
/// the action a second time.
fn outcome_unknown(cause: Value, server: &str, request_id: Option<&str>, job_id: Option<&str>) -> Value {
    let mut body = if cause.is_object() { cause } else { json!({}) };
    let code = body["error"].as_str().unwrap_or("remote_error").to_owned();
    let reason = body["message"].as_str().unwrap_or(&code).trim_end_matches('.').to_owned();
    let accepted = match job_id {
        Some(job) => format!("The host accepted this request as job {job}, but its result isn't known."),
        None => "The host may have accepted this request.".to_owned(),
    };
    body["error"] = json!(code);
    body["message"] = json!(format!(
        "{reason}. {accepted} Check the server's state before trying again, because sending it again can repeat the action."
    ));
    body["outcome"] = json!("unknown");
    body["id"] = json!(server);
    if let Some(request_id) = request_id {
        body["requestId"] = json!(request_id);
    }
    if let Some(job_id) = job_id {
        body["jobId"] = json!(job_id);
    }
    body
}

/// Follows a host job from `/api/host/1/` until it ends. `unknown` means the host can't tell whether it acted.
/// A read that fails is repeated until the deadline, and a wait that ends without the job's result says so
/// with the job and request ids.
/// `countdown` is how long the job waits before its work begins, such as a running server's update warning.
pub fn wait_host_job(
    id: &str,
    (job_id, request_id): (&str, Option<&str>),
    countdown: Duration,
    identity: (&'static str, &str),
    transport: &mut Transport<'_>,
    progress: &mut Progress<'_>,
) -> Result<PipeReply, ClientError> {
    let path = format!("/api/host/1/jobs/{}", encode_segment(job_id));
    let deadline = progress.sink.now() + Duration::from_secs(600) + countdown;
    let unknown = |status: u16, cause: Value| PipeReply {
        v: 1,
        status,
        body: outcome_unknown(cause, id, request_id, Some(job_id)),
    };
    let mut interval = POLL_INTERVAL;
    let mut failure = None;
    loop {
        let polled = progress
            .pause(deadline, interval)
            .and_then(|()| poll(transport, get(&path, identity.0, identity.1), deadline, progress));
        interval = POLL_INTERVAL;
        let reply = match polled {
            Ok(reply) => reply,
            Err(error) if progress.sink.cancelled() => return Err(error),
            Err(error) => {
                if let Some(wait) = read_again_after(&error) {
                    interval = wait;
                    failure = Some(error.body());
                    continue;
                }
                let cause = match error {
                    // The deadline passed: report the reads' own failure if they never recovered.
                    ClientError::Timeout => {
                        let minutes = 10 + countdown.as_secs() / 60;
                        let message = format!("The host job didn't finish within {minutes} minutes");
                        failure.unwrap_or_else(|| json!({"error": "timeout", "message": message}))
                    }
                    error => error.body(),
                };
                return Ok(unknown(504, cause));
            }
        };
        if reply.status == 429 {
            failure = Some(reply.body);
            continue;
        }
        if !reply.ok() {
            return Ok(unknown(reply.status, reply.body));
        }
        failure = None;
        let (status, error, message) = match reply.body["job"]["state"].as_str().unwrap_or_default() {
            "succeeded" => return Ok(reply),
            "failed" => {
                let why = reply.body["job"]["message"].as_str().unwrap_or("The host job failed");
                (500, "job_failed", why)
            }
            "cancelled" => (409, "job_cancelled", "The host job was cancelled"),
            "unknown" => (
                500,
                "job_unknown",
                "The host can't tell whether the job finished. Check the server before trying again.",
            ),
            state => {
                progress.report(if state.is_empty() { "Waiting for the host" } else { state });
                continue;
            }
        };
        let mut body = json!({"error": error, "message": message, "id": id, "jobId": job_id, "job": reply.body["job"]});
        if let Some(request_id) = request_id {
            body["requestId"] = json!(request_id);
        }
        return Ok(PipeReply { v: 1, status, body });
    }
}

fn wait_job(
    tool: &Tool,
    args: &Value,
    accepted: PipeReply,
    identity: (&'static str, &str),
    transport: &mut Transport<'_>,
    progress: &mut Progress<'_>,
) -> Result<PipeReply, ClientError> {
    let id = args["id"].as_str().unwrap_or_default();
    // An update of a running server begins only once its countdown is over.
    let restarts = accepted.body["restart"] == true;
    let countdown = match restarts {
        true => Duration::from_secs(accepted.body["minutes"].as_u64().unwrap_or(0).min(120) * 60),
        false => Duration::ZERO,
    };
    if let Some(job_id) = accepted.body["jobId"].as_str().filter(|job| !job.is_empty()) {
        let request_id = accepted.body["requestId"].as_str();
        return wait_host_job(id, (job_id, request_id), countdown, identity, transport, progress);
    }
    let path = format!("/api/v1/servers/{}", encode_segment(id));
    let deadline = progress.sink.now() + Duration::from_secs(600) + countdown;
    let mut interval = POLL_INTERVAL;
    loop {
        progress.pause(deadline, interval)?;
        interval = POLL_INTERVAL;
        let reply = match poll(transport, get(&path, identity.0, identity.1), deadline, progress) {
            Ok(reply) => reply,
            Err(error) => match read_again_after(&error) {
                Some(wait) if !progress.sink.cancelled() => {
                    interval = wait;
                    continue;
                }
                _ => return Err(error),
            },
        };
        // A refused status read isn't the action's result, and a caller retrying it would send the action again.
        if reply.status == 429 {
            continue;
        }
        if !reply.ok() {
            return Ok(reply);
        }
        let body = &reply.body;
        let state = body["state"].as_str().unwrap_or_default();
        let active = !body["job"].is_null() || body["countdownSeconds"].as_u64().unwrap_or(0) > 0;
        let done = match tool.name {
            // This request's own update, found by the id the hub gave it. It may have waited behind another
            // job, been followed by others, or failed in SteamCMD. Requests that joined one queued update
            // each have its one result under their own ids.
            "update_server" if accepted.body["updateId"].is_string() => {
                let ours = body["updates"]
                    .as_array()
                    .and_then(|updates| updates.iter().find(|update| update["id"] == accepted.body["updateId"]));
                let Some(update) = ours else {
                    return Ok(PipeReply {
                        v: 1,
                        status: 500,
                        body: json!({
                            "error": "update_unknown", "message": "The app no longer knows how this update ended. Its console says.", "action": "update", "id": id
                        }),
                    });
                };
                if update["ok"] == false {
                    return Ok(PipeReply {
                        v: 1,
                        status: 500,
                        body: json!({
                            "error": "update_failed", "message": "The server update didn't finish. Its console says why.", "action": "update", "id": id
                        }),
                    });
                }
                update["ok"] == true
            }
            // Without an update id, an update that restarts the server is done once it is back up.
            "start_server" | "restart_server" => state == "Running" && !active,
            "update_server" if restarts => state == "Running" && !active,
            "stop_server" | "update_server" => state == "Stopped" && !active,
            "backup_server"
                if accepted.body["requestedAt"].is_string() && body["lastFullBackup"]["requestedAt"] == accepted.body["requestedAt"] =>
            {
                let backup = &body["lastFullBackup"];
                if !backup["failedAt"].is_null() {
                    let message = match backup["reason"].as_str() {
                        Some(why) => format!("The server backup failed: {}", why.strip_prefix("Backup failed: ").unwrap_or(why)),
                        None => "The server backup failed".into(),
                    };
                    return Ok(PipeReply {
                        v: 1,
                        status: 500,
                        body: json!({
                            "error": "backup_failed", "message": message, "action": "fullbackup", "id": id
                        }),
                    });
                }
                !backup["completedAt"].is_null()
            }
            _ => false,
        };
        if done {
            return Ok(reply);
        }
        if tool.name == "start_server" && state == "Stopped" && !active && accepted.body["status"] != "queued" {
            return Ok(PipeReply {
                v: 1,
                status: 500,
                body: json!({
                    "error": "start_failed", "message": "The server stopped before it finished starting", "action": "start", "id": id
                }),
            });
        }
        progress.report(&job_message(body));
    }
}

pub fn invoke(
    tool: &Tool,
    args: &Value,
    identity: (&'static str, &str),
    transport: &mut Transport<'_>,
    progress: &mut Progress<'_>,
) -> Result<PipeReply, ClientError> {
    let request = request(tool, args, identity.0, identity.1);
    if progress.sink.cancelled() {
        return Err(ClientError::Timeout);
    }
    if tool.name == "wait_for_event" {
        return wait_events(args, request, transport, progress);
    }
    let reply = transport(request)?;
    if reply.status == 202 && args["wait"] == true {
        return wait_job(tool, args, reply, identity, transport, progress);
    }
    Ok(reply)
}

/// What a remote MCP session knows about the paired host from its probe.
#[derive(Clone, Debug, Default)]
pub struct HostCaps {
    /// The capability document, or `None` for a pre-port Hub that only has `/api/v1`.
    pub capabilities: Option<Value>,
    /// A peer this client may only read from, such as an `apiVersion` v1 Hub.
    pub read_only: bool,
    /// The tools an access key set to Watch only never gets an answer from. Empty for any other peer.
    pub refused: Vec<&'static str>,
}

impl HostCaps {
    fn host_id(&self) -> Option<&str> {
        self.capabilities
            .as_ref()
            .and_then(|caps| caps["hostId"].as_str())
            .filter(|id| !id.is_empty())
    }

    fn has(&self, operation: &str) -> bool {
        self.capabilities
            .as_ref()
            .and_then(|caps| caps["operations"].get(operation))
            .and_then(Value::as_u64)
            == Some(1)
    }
}

/// A pinned, authenticated connection to a remote Hub for `hubctl --host <address> mcp`.
pub trait RemoteHost {
    fn caps(&mut self) -> Result<HostCaps, ClientError>;
    fn v1(&mut self, method: &'static str, path: &str, body: &Value, timeout: Duration) -> Result<PipeReply, ClientError>;
    fn host(
        &mut self,
        operation: &str,
        method: &'static str,
        path: &str,
        body: &Value,
        timeout: Duration,
    ) -> Result<PipeReply, ClientError>;
    fn request_id(&mut self) -> Result<String, ClientError>;
}

fn reply(status: u16, body: Value) -> PipeReply {
    PipeReply { v: 1, status, body }
}

/// The connection closed or timed out after the request may have been sent, so the host may have acted.
fn lost_reply(error: &ClientError) -> bool {
    matches!(error, ClientError::Remote { body, .. } if matches!(body["error"].as_str(), Some("remote_connection" | "timeout")))
}

/// Sends a host mutation under one request id. The host records the id before acting and answers a repeat
/// with the first result, so one resend after a lost reply still has a single effect. When even that
/// leaves the result unknown, nothing more is sent and the reply carries the request id instead.
fn host_mutation(
    remote: &mut dyn RemoteHost,
    operation: &str,
    server: &str,
    path: &str,
    mut body: Value,
    timeout: Duration,
) -> Result<PipeReply, ClientError> {
    let request_id = remote.request_id()?;
    body["requestId"] = json!(request_id);
    let first = remote.host(operation, "POST", path, &body, timeout);
    let resent = matches!(&first, Err(error) if lost_reply(error));
    let result = if resent {
        remote.host(operation, "POST", path, &body, timeout)
    } else {
        first
    };
    match result {
        Ok(reply) if reply.body["error"] == "request_in_progress" => Ok(PipeReply {
            body: outcome_unknown(reply.body, server, Some(&request_id), None),
            ..reply
        }),
        Ok(mut reply) => {
            if reply.body.is_object() && reply.body.get("requestId").is_none() {
                reply.body["requestId"] = json!(request_id);
            }
            Ok(reply)
        }
        Err(error) if resent => {
            let exit = if let ClientError::Remote { exit, .. } = &error { *exit } else { 1 };
            Err(ClientError::Remote {
                exit,
                body: outcome_unknown(error.body(), server, Some(&request_id), None),
            })
        }
        Err(error) => Err(error),
    }
}

fn countdown_minutes(remote: &mut dyn RemoteHost, caps: &HostCaps, timeout: Duration) -> Result<u64, ClientError> {
    let missing = || ClientError::Invalid("This Hub does not provide restartCountdownMinutes. Supply minutes".into());
    if caps.capabilities.is_some() && !caps.has("restartCountdownMinutes") {
        return Err(missing());
    }
    let status = remote.v1("GET", "/api/v1/status", &Value::Null, timeout)?;
    if !status.ok() {
        return Err(ClientError::Remote {
            exit: if matches!(status.status, 401 | 403) { 4 } else { 1 },
            body: status.body,
        });
    }
    status.body["restartCountdownMinutes"]
        .as_u64()
        .filter(|minutes| *minutes <= 120)
        .ok_or_else(missing)
}

/// Whether an update asked of a remote Hub restarts the running server `id` (as sent) with no warning to its
/// players, as a zero-minute restart would. A Hub that doesn't say its update warning counts as none.
fn update_unwarned(remote: &mut dyn RemoteHost, id: &str, timeout: Duration) -> Result<bool, ClientError> {
    let details = remote.v1("GET", &format!("/api/v1/servers/{id}"), &Value::Null, timeout)?;
    // Unread, it might be: so nothing is sent, and the caller hears why.
    if !details.ok() {
        return Err(ClientError::Remote {
            exit: if matches!(details.status, 401 | 403) { 4 } else { 1 },
            body: details.body,
        });
    }
    Ok(details.body["state"] == "Running" && details.body["updateWarningMinutes"].as_u64().is_none_or(|minutes| minutes == 0))
}

/// Serves one MCP tool request on a remote Hub. Over the local pipe or socket the hub applies the tool
/// controls, while a remote Hub applies the operator key's permission sets, so this side keeps the
/// per-request confirmation and the explicit countdown. Lifecycle and backup actions the host advertises
/// go to `/api/host/1/` with the host id and a request id. The rest use the existing `/api/v1` routes.
pub fn remote_exchange(remote: &mut dyn RemoteHost, mut request: PipeRequest) -> Result<PipeReply, ClientError> {
    let caps = remote.caps()?;
    let path = request.path.split('?').next().unwrap_or_default().to_owned();
    let parts: Vec<&str> = path.split('/').filter(|part| !part.is_empty()).collect();
    if request.method == "GET" {
        return match parts.as_slice() {
            ["ipc", "hello"] => Ok(reply(
                200,
                json!({"controlServers": u8::from(!caps.read_only), "allowRisky": !caps.read_only, "refused": caps.refused}),
            )),
            ["ipc", "events"] if caps.refused.is_empty() => Ok(reply(
                404,
                json!({"error": "unsupported", "message": "Events are only available over the local socket or pipe"}),
            )),
            ["api", "host", "1", "jobs", _] => remote.host("jobs", "GET", &request.path, &Value::Null, request.timeout),
            _ => remote.v1("GET", &request.path, &request.body, request.timeout),
        };
    }
    let ["api", "v1", "servers", id, tail @ ..] = parts.as_slice() else {
        return remote.v1(request.method, &request.path, &request.body, request.timeout);
    };
    // Refused there with the reason, before asking for minutes or a confirmation that wouldn't help.
    if caps.read_only {
        return remote.v1(request.method, &request.path, &request.body, request.timeout);
    }
    let server = decode(id);
    if matches!(*id, "." | "..") || matches!(server.as_str(), "" | "." | "..") {
        return Err(ClientError::Invalid("Invalid server id".into()));
    }
    let countdown = matches!(tail, ["stop" | "restart"]);
    if countdown && request.body.get("minutes").is_none_or(Value::is_null) {
        let minutes = countdown_minutes(remote, &caps, request.timeout)?;
        if !request.body.is_object() {
            request.body = json!({});
        }
        request.body["minutes"] = json!(minutes);
    }
    let zero_minutes = countdown
        && match request.body.get("minutes") {
            Some(Value::Number(n)) => n.as_u64() == Some(0) || n.as_f64() == Some(0.0),
            Some(Value::String(text)) => text.trim().parse::<u64>().ok() == Some(0),
            Some(Value::Null) | None => true,
            _ => false,
        };
    let confirmed = request.body["confirm"].as_str() == Some(server.as_str());
    let risky = matches!(tail, ["kill" | "rcon" | "destroy" | "wipe"] | ["backups", _, "restore"])
        || zero_minutes
        || (!confirmed && tail == ["update"] && update_unwarned(remote, id, request.timeout)?);
    if risky && !confirmed {
        return Ok(reply(
            428,
            json!({
                "error": "confirmation_required", "message": "Set confirm to the server id to request this action.",
                "action": tail.last().copied().unwrap_or_default(), "id": server,
            }),
        ));
    }
    let host = |operation: &str| caps.host_id().filter(|_| caps.has(operation)).map(str::to_owned);
    let profile = format!("/api/host/1/profiles/{id}");
    let mutation = match tail {
        ["start"] => host("start").map(|host_id| ("start", "start", json!({"hostId": host_id}))),
        ["update"] => host("update").map(|host_id| ("update", "update", json!({"hostId": host_id}))),
        // The host restart has no update-first option, so that request stays on /api/v1.
        [action @ ("stop" | "restart")] if request.body["update"] != true => host(action).map(|host_id| {
            let mut body = json!({"hostId": host_id, "minutes": request.body["minutes"]});
            if let Some(reason) = request.body.get("reason") {
                body["reason"] = reason.clone();
            }
            (*action, *action, body)
        }),
        ["fullbackup"] => {
            host("backupCreate").map(|host_id| ("backupCreate", "backups/create", json!({"hostId": host_id, "kind": "full"})))
        }
        _ => None,
    };
    match mutation {
        Some((operation, route, body)) => host_mutation(remote, operation, &server, &format!("{profile}/{route}"), body, request.timeout),
        None => remote.v1(request.method, &request.path, &request.body, request.timeout),
    }
}

#[derive(Default)]
pub struct Session {
    client: Option<String>,
    initialized: bool,
    remote: bool,
}

pub enum Incoming {
    Ignore,
    Cancel(Value),
    Reply(Value),
    Work(Call),
}

pub struct Call {
    pub id: Value,
    modern: bool,
    client: String,
    work: Work,
}

enum Work {
    List,
    /// The last part is the reply that asks for a confirmation, on a remote call that lacks only that.
    Tool(&'static Tool, Value, Option<Value>, Option<Value>),
}

pub fn error(id: &Value, code: i32, message: &str) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}})
}

fn server_info() -> Value {
    json!({"name": "ark-server-hub", "title": "Ark Server Hub", "version": env!("CARGO_PKG_VERSION")})
}

fn result(id: &Value, modern: bool, mut result: Value) -> Value {
    if modern {
        result["resultType"] = json!("complete");
        result["_meta"] = json!({SERVER_INFO: server_info()});
    }
    json!({"jsonrpc": "2.0", "id": id, "result": result})
}

fn private_cache(result: &mut Value) {
    result["ttlMs"] = json!(0);
    result["cacheScope"] = json!("private");
}

fn valid_id(id: &Value) -> bool {
    id.is_string() || id.is_i64() || id.is_u64()
}

fn client_name(data: &Value) -> String {
    let name = data["name"].as_str().filter(|text| !text.is_empty()).unwrap_or("MCP client");
    match data["version"].as_str().filter(|text| !text.is_empty()) {
        Some(version) => format!("{name} {version}"),
        None => name.to_owned(),
    }
}

impl Session {
    /// A session with a Hub on another PC, whose access key may not be allowed to make changes.
    pub fn remote() -> Self {
        Self {
            remote: true,
            ..Self::default()
        }
    }

    pub fn prepare(&mut self, message: Value) -> Incoming {
        let id = message.get("id");
        let Some(method) = message["method"]
            .as_str()
            .filter(|_| message["jsonrpc"] == "2.0" && id.is_none_or(valid_id))
        else {
            return Incoming::Reply(error(
                id.filter(|id| valid_id(id)).unwrap_or(&Value::Null),
                -32600,
                "Invalid request",
            ));
        };
        let params = &message["params"];
        if message.get("params").is_some() && !params.is_object() {
            return id.map_or(Incoming::Ignore, |id| {
                Incoming::Reply(error(id, -32602, "params must be an object"))
            });
        }
        let meta = &params["_meta"];
        let Some(id) = id else {
            return match method {
                "notifications/initialized" if self.client.is_some() => {
                    self.initialized = true;
                    Incoming::Ignore
                }
                "notifications/cancelled" if valid_id(&params["requestId"]) => Incoming::Cancel(params["requestId"].clone()),
                _ => Incoming::Ignore,
            };
        };
        let invalid = |message| Incoming::Reply(error(id, -32602, message));
        if method == "initialize" {
            let Some(version) = params["protocolVersion"].as_str() else {
                return invalid("initialize requires a protocolVersion");
            };
            if self.client.is_some() {
                return invalid("This process has already received initialize");
            }
            let version = if VERSIONS[1..].contains(&version) { version } else { VERSIONS[1] };
            self.client = Some(client_name(&params["clientInfo"]));
            return Incoming::Reply(result(
                id,
                false,
                json!({
                    "protocolVersion": version, "capabilities": {"tools": {}},
                    "serverInfo": server_info(), "instructions": UNTRUSTED
                }),
            ));
        }
        let modern = method == "server/discover"
            || self.client.is_none()
            || [PROTOCOL, CAPABILITIES, CLIENT_INFO].iter().any(|key| meta.get(*key).is_some());
        if modern {
            let Some(version) = meta[PROTOCOL].as_str() else {
                return invalid("Missing or invalid protocolVersion in params._meta");
            };
            if version != VERSIONS[0] {
                let mut reply = error(id, -32022, "Unsupported protocol version");
                reply["error"]["data"] = json!({"supported": VERSIONS, "requested": version});
                return Incoming::Reply(reply);
            }
            if !meta[CAPABILITIES].is_object() {
                return invalid("Missing or invalid clientCapabilities in params._meta");
            }
        } else if !self.initialized && method != "ping" {
            return invalid("Send notifications/initialized before making tool requests");
        }
        let work = match method {
            "server/discover" => {
                let mut discovery = json!({"capabilities": {"tools": {}}, "supportedVersions": VERSIONS, "instructions": UNTRUSTED});
                private_cache(&mut discovery);
                return Incoming::Reply(result(id, modern, discovery));
            }
            "ping" => return Incoming::Reply(result(id, modern, json!({}))),
            "tools/list" => Work::List,
            "tools/call" => {
                let Some(tool) = TOOLS.iter().find(|tool| params["name"] == tool.name) else {
                    return invalid("Unknown tool");
                };
                let args = params.get("arguments").cloned().unwrap_or_else(|| json!({}));
                if !args.is_object() {
                    return invalid("arguments must be an object");
                }
                let token = meta.get("progressToken");
                if token.is_some_and(|token| !valid_id(token)) {
                    return invalid("Invalid progressToken");
                }
                // A tool error rather than -32602, so the model sees the reason and can correct its call.
                let mut unconfirmed = None;
                if let Err(message) = tool.validate(&args) {
                    let text = format!("invalid_arguments: {message}");
                    let body = json!({"error": "invalid_arguments", "message": message});
                    let refusal = tool_result(body, Some(text), modern, false);
                    let mut confirmed = args.clone();
                    confirmed["confirm"] = args["id"].clone();
                    if !self.remote || tool.validate(&confirmed).is_err() {
                        return Incoming::Reply(result(id, modern, refusal));
                    }
                    unconfirmed = Some(refusal);
                }
                Work::Tool(tool, args, token.cloned(), unconfirmed)
            }
            _ => return Incoming::Reply(error(id, -32601, "Unknown method")),
        };
        let client = if modern {
            client_name(&meta[CLIENT_INFO])
        } else {
            self.client.clone().unwrap_or_default()
        };
        Incoming::Work(Call {
            id: id.clone(),
            modern,
            client,
            work,
        })
    }
}

/// Whether `hello` says that the access key never gets an answer from `tool`.
fn refused(hello: &PipeReply, tool: &Tool) -> bool {
    hello.body["refused"]
        .as_array()
        .is_some_and(|names| names.iter().any(|name| name == tool.name))
}

fn list_tools(client: &str, modern: bool, transport: &mut Transport<'_>) -> Value {
    let hello = transport(get(HELLO, "mcp", client)).ok().filter(PipeReply::ok);
    let tools: Vec<_> = TOOLS
        .iter()
        .filter(|tool| {
            let Some(hello) = &hello else { return true };
            let control = hello.body["controlServers"].as_u64().unwrap_or(0) > 0;
            match tool.safety {
                Safety::Read => !refused(hello, tool),
                Safety::Control => control,
                Safety::Risky => control && hello.body["allowRisky"] == true,
            }
        })
        .map(Tool::definition)
        .collect();
    let mut list = json!({"tools": tools});
    if modern {
        private_cache(&mut list);
    }
    list
}

fn cap_text(mut text: String, note: &str) -> String {
    if text.len() > TEXT_LIMIT {
        let cut = text.floor_char_boundary(TEXT_LIMIT - note.len());
        text.truncate(cut);
        text.push_str(note);
    }
    text
}

const FULL_REPLY: &str = "\n[Text truncated. structuredContent has the full reply.]";

/// Only a log drops its oldest lines from both blocks; any other reply, settings among them, keeps every
/// line in structuredContent and cuts only the text block.
fn tool_result(mut body: Value, error: Option<String>, modern: bool, log: bool) -> Value {
    let failed = error.is_some();
    let mut text = error.unwrap_or_default();
    if !failed {
        text = body.to_string();
        if log && text.len() > TEXT_LIMIT {
            let mut drop_bytes = text.len() - TEXT_LIMIT + 80;
            if let Some(lines) = body.get_mut("lines").and_then(Value::as_array_mut) {
                let dropped = lines
                    .iter()
                    .take_while(|line| {
                        let trim = drop_bytes > 0;
                        drop_bytes = drop_bytes.saturating_sub(line.to_string().len() + 1);
                        trim
                    })
                    .count();
                lines.drain(..dropped);
                body["truncated"] = json!(format!("Omitted {dropped} oldest log lines"));
                text = body.to_string();
            }
        }
    }
    let text = cap_text(text, FULL_REPLY);
    // Older MCP schemas require structuredContent to be an object.
    if !modern && !body.is_object() {
        body = json!({"items": body});
    }
    json!({"content": [{"type": "text", "text": text}], "structuredContent": body, "isError": failed})
}

impl Call {
    pub fn handle(self, transport: &mut Transport<'_>, sink: &mut dyn Sink) -> io::Result<()> {
        if sink.cancelled() {
            return Ok(());
        }
        let outcome = match self.work {
            Work::List => Ok(list_tools(&self.client, self.modern, transport)),
            // A key that never gets this is told so below, as a confirmation wouldn't help it.
            Work::Tool(tool, _, _, Some(refusal))
                if !transport(get(HELLO, "mcp", &self.client)).is_ok_and(|hello| refused(&hello, tool)) =>
            {
                Ok(refusal)
            }
            Work::Tool(tool, args, token, _) => {
                let mut progress = Progress::new(sink, token.as_ref());
                match invoke(tool, &args, ("mcp", &self.client), transport, &mut progress) {
                    Ok(reply) => {
                        let error = (!reply.ok()).then(|| reply.message());
                        let log = tool.name == "read_server_log";
                        Ok(tool_result(reply.body, error, self.modern, log))
                    }
                    Err(error @ ClientError::Internal(_)) => Err(error),
                    Err(error) => Ok(tool_result(
                        error.body(),
                        Some(format!("{}: {}", error.code(), error.message())),
                        self.modern,
                        false,
                    )),
                }
            }
        };
        if sink.cancelled() {
            return Ok(());
        }
        sink.send(match outcome {
            Ok(body) => result(&self.id, self.modern, body),
            Err(error_value) => {
                eprintln!("{}", error_value.message());
                error(&self.id, -32603, "Internal error")
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    struct Buffer<'a> {
        messages: Vec<Value>,
        time: Instant,
        cancelled: &'a Cell<bool>,
    }

    impl Sink for Buffer<'_> {
        fn send(&mut self, message: Value) -> io::Result<()> {
            self.messages.push(message);
            Ok(())
        }

        fn cancelled(&self) -> bool {
            self.cancelled.get()
        }

        fn now(&self) -> Instant {
            self.time
        }

        fn pause(&mut self, duration: Duration) {
            self.time += duration;
        }
    }

    fn handle(session: &mut Session, message: Value, transport: &mut Transport<'_>, cancelled: &Cell<bool>) -> Vec<Value> {
        let mut sink = Buffer {
            messages: Vec::new(),
            time: Instant::now(),
            cancelled,
        };
        match session.prepare(message) {
            Incoming::Reply(reply) => sink.send(reply).unwrap(),
            Incoming::Work(call) => call.handle(transport, &mut sink).unwrap(),
            Incoming::Ignore | Incoming::Cancel(_) => {}
        }
        sink.messages
    }

    fn rpc(method: &str, params: Value) -> Value {
        json!({"jsonrpc": "2.0", "id": 17, "method": method, "params": params})
    }

    fn meta() -> Value {
        json!({PROTOCOL: VERSIONS[0], CAPABILITIES: {}, CLIENT_INFO: {"name": "Test client", "version": "2"}})
    }

    fn call(name: &str, arguments: Value) -> Value {
        rpc("tools/call", json!({"name": name, "arguments": arguments, "_meta": meta()}))
    }

    fn reply(status: u16, body: Value) -> Result<PipeReply, ClientError> {
        Ok(PipeReply { v: 1, status, body })
    }

    fn unavailable(_: PipeRequest) -> Result<PipeReply, ClientError> {
        Err(ClientError::NotRunning)
    }

    fn dispatch(message: Value, transport: &mut Transport<'_>) -> Vec<Value> {
        handle(&mut Session::default(), message, transport, &Cell::new(false))
    }

    #[test]
    fn legacy_initializes_negotiates_and_pings() {
        for version in VERSIONS.into_iter().chain(["unknown"]) {
            let mut session = Session::default();
            let mut run = |message| handle(&mut session, message, &mut unavailable, &Cell::new(false));
            let init = run(rpc(
                "initialize",
                json!({
                    "protocolVersion": version, "capabilities": {}, "clientInfo": {"name": "Test client", "version": "1"}
                }),
            ));
            let expected = if VERSIONS[1..].contains(&version) { version } else { VERSIONS[1] };
            assert_eq!(init[0]["result"]["protocolVersion"], expected);
            assert!(init[0]["result"].get("resultType").is_none());
            assert_eq!(run(rpc("ping", json!({})))[0]["result"], json!({}));
            assert!(run(json!({"jsonrpc": "2.0", "method": "notifications/initialized"})).is_empty());
            assert!(run(rpc("tools/list", json!({})))[0]["result"]["tools"].is_array());
        }
    }

    #[test]
    fn modern_requests_require_metadata_and_discover_the_server() {
        let discover = |meta| rpc("server/discover", json!({"_meta": meta}));
        assert_eq!(dispatch(rpc("tools/list", json!({})), &mut unavailable)[0]["error"]["code"], -32602);
        assert_eq!(
            dispatch(discover(json!({PROTOCOL: VERSIONS[0]})), &mut unavailable)[0]["error"]["code"],
            -32602
        );
        let wrong = dispatch(discover(json!({PROTOCOL: "2099-01-01", CAPABILITIES: {}})), &mut unavailable);
        assert_eq!(wrong[0]["error"]["code"], -32022);
        assert_eq!(wrong[0]["error"]["data"]["supported"], json!(VERSIONS));
        let discovered = &dispatch(discover(meta()), &mut unavailable)[0]["result"];
        assert_eq!(discovered["capabilities"], json!({"tools": {}}));
        assert_eq!(discovered["resultType"], "complete");
        assert_eq!(discovered["cacheScope"], "private");
        assert_eq!(discovered["ttlMs"], 0);
        assert_eq!(discovered["instructions"], UNTRUSTED);
        assert_eq!(discovered["_meta"][SERVER_INFO]["name"], "ark-server-hub");
    }

    #[test]
    fn tools_list_obeys_hello_and_lists_everything_when_offline() {
        let list = |transport: &mut Transport<'_>| {
            let values = dispatch(rpc("tools/list", json!({"_meta": meta()})), transport);
            assert_eq!(values[0]["result"]["cacheScope"], "private");
            assert_eq!(values[0]["result"]["ttlMs"], 0);
            values[0]["result"]["tools"].as_array().unwrap().clone()
        };
        for (control, risky, expected) in [(0, true, 15), (1, false, 31), (1, true, 36)] {
            let tools = list(&mut |request| {
                assert_eq!(request.path, HELLO);
                assert_eq!(request.client, "Test client 2");
                reply(200, json!({"servers": 2, "controlServers": control, "allowRisky": risky}))
            });
            assert_eq!(tools.len(), expected);
            assert_eq!(tools[0]["name"], "list_servers");
            assert_eq!(
                tools[0]["annotations"],
                json!({
                    "readOnlyHint": true, "destructiveHint": false, "idempotentHint": true, "openWorldHint": false
                })
            );
        }
        assert_eq!(list(&mut unavailable).len(), TOOLS.len());
    }

    #[test]
    fn rpc_and_schema_errors_do_not_reach_the_pipe() {
        let mut never = |_| panic!("invalid requests must be refused before dispatch");
        for (message, code) in [
            (json!({"jsonrpc": "1.0", "id": 17}), -32600),
            (rpc("unknown", json!({"_meta": meta()})), -32601),
            (call("unknown_tool", json!({})), -32602),
            (call("get_server", json!("s")), -32602),
        ] {
            assert_eq!(dispatch(message, &mut never)[0]["error"]["code"], code);
        }
    }

    #[test]
    fn argument_errors_are_tool_errors_the_model_can_read() {
        let mut never = |_| panic!("invalid arguments must be refused before dispatch");
        for (name, arguments) in [
            ("read_server_log", json!({"id": "s", "lines": 501})),
            ("get_server", json!({"id": 1})),
            ("send_chat", json!({"id": "s", "text": "x", "extra": true})),
            ("wipe_world", json!({"id": "s", "confirm": "different"})),
            ("wipe_world", json!({"id": "s"})),
            ("edit_mods", json!({"id": "s", "add": [1], "remove": 2})),
            ("stop_server", json!({"id": "s", "minutes": 0})),
        ] {
            let reply = &dispatch(call(name, arguments), &mut never)[0];
            let result = &reply["result"];
            assert_eq!(result["isError"], true, "{reply}");
            assert_eq!(result["structuredContent"]["error"], "invalid_arguments");
            assert!(result["content"][0]["text"].as_str().unwrap().starts_with("invalid_arguments: "));
        }
        let result = &dispatch(call("list_servers", json!({})), &mut |_| {
            Err(ClientError::Invalid("The request exceeds 64 KiB".into()))
        })[0]["result"];
        assert_eq!(result["isError"], true);
        assert_eq!(result["structuredContent"]["error"], "invalid_request");
    }

    #[test]
    fn tool_errors_preserve_refusals_and_explain_an_offline_hub() {
        let refused = json!({"error": "watch_only", "message": "This server is watch only", "id": "s", "action": "start"});
        let result = &dispatch(call("start_server", json!({"id": "s"})), &mut |_| reply(403, refused.clone()))[0]["result"];
        assert_eq!(result["isError"], true);
        assert_eq!(result["structuredContent"], refused);
        assert_eq!(result["content"][0]["text"], "watch_only: This server is watch only");

        let result = &dispatch(call("list_servers", json!({})), &mut unavailable)[0]["result"];
        assert_eq!(result["isError"], true);
        assert_eq!(
            result["content"][0]["text"],
            format!("hub_not_running: {}", ClientError::NotRunning.message())
        );
    }

    #[test]
    fn requests_encode_segments_and_only_send_body_arguments() {
        let args = json!({"id": "main#1", "confirm": "main#1", "file": r"save 50%.zip"});
        let result = dispatch(call("restore_backup", args), &mut |request| {
            assert_eq!(request.timeout, Duration::from_secs(125));
            assert_eq!(
                serde_json::to_value(request).unwrap(),
                json!({
                    "v": 1, "method": "POST", "path": "/api/v1/servers/main%231/backups/save%2050%25.zip/restore",
                    "body": {"confirm": "main#1"}, "source": "mcp", "client": "Test client 2"
                })
            );
            reply(200, json!({"status": "restored"}))
        });
        assert_eq!(result[0]["result"]["isError"], false);
    }

    #[test]
    fn console_and_restore_requests_outlast_the_hub_timeouts() {
        let timeout = |method, path: &str| PipeRequest::new(method, path.into(), Value::Null, "mcp", "t").timeout;
        for path in [
            "/api/v1/servers/s/chat",
            "/api/v1/servers/s/broadcast",
            "/api/v1/servers/s/players/p/kick",
            "/api/v1/servers/s/players/p/ban",
            "/api/v1/servers/s/players/p/unban",
            "/api/v1/servers/s/rcon",
            "/api/v1/servers/s/saveworld",
            "/api/v1/servers/s/destroy",
        ] {
            // The hub's RCON wait is 20 s plus a 5 s login.
            assert!(timeout("POST", path) >= Duration::from_secs(35), "{path}");
        }
        // The hub waits 120 s for a restore.
        assert!(timeout("POST", "/api/v1/servers/s/backups/b.zip/restore") > Duration::from_secs(120));
        assert!(timeout("POST", "/api/v1/servers/s/wipe") > Duration::from_secs(120));
        assert_eq!(timeout("GET", "/api/v1/servers/chat"), Duration::from_secs(10));
        assert_eq!(timeout("POST", "/api/v1/servers/s/start"), Duration::from_secs(10));
    }

    #[test]
    fn progress_needs_a_token_and_increases_until_the_reply() {
        for token in [None, Some(json!("download"))] {
            let mut request = call("start_server", json!({"id": "s", "wait": true}));
            if let Some(token) = &token {
                request["params"]["_meta"]["progressToken"] = token.clone();
            }
            let mut calls = 0;
            let messages = dispatch(request, &mut |request| {
                calls += 1;
                match calls {
                    1 => {
                        assert_eq!(request.path, "/api/v1/servers/s/start");
                        assert!(request.body.is_null());
                        reply(202, json!({"status": "started"}))
                    }
                    2 | 3 => {
                        assert_eq!(request.path, "/api/v1/servers/s");
                        reply(200, json!({"state": "Starting", "job": {"phase": "Downloading", "percent": 42}}))
                    }
                    _ => reply(200, json!({"state": "Running", "job": null})),
                }
            });
            assert_eq!(calls, 4);
            assert_eq!(messages.last().unwrap()["result"]["structuredContent"]["state"], "Running");
            let notes = &messages[..messages.len() - 1];
            if let Some(token) = token {
                assert_eq!(notes.len(), 2);
                for (index, note) in notes.iter().enumerate() {
                    assert_eq!(note["method"], "notifications/progress");
                    assert_eq!(note["params"]["progressToken"], token);
                    assert_eq!(note["params"]["progress"], index + 1);
                    assert_eq!(note["params"]["message"], "Downloading 42%");
                }
            } else {
                assert!(notes.is_empty());
            }
        }
    }

    #[test]
    fn cancelled_work_emits_no_reply() {
        let mut session = Session::default();
        let note = json!({"jsonrpc": "2.0", "method": "notifications/cancelled", "params": {"requestId": 17}});
        assert!(matches!(session.prepare(note), Incoming::Cancel(id) if id == json!(17)));
        let cancelled = Cell::new(false);
        let result = handle(
            &mut session,
            call("list_servers", json!({})),
            &mut |_| {
                cancelled.set(true);
                reply(200, json!([]))
            },
            &cancelled,
        );
        assert!(result.is_empty());
    }

    #[test]
    fn oversized_log_drops_oldest_lines_and_wire_text_stays_on_one_line() {
        let lines: Vec<_> = (0..300).map(|index| format!("{index} {}\n", "é".repeat(240))).collect();
        let result = &dispatch(call("read_server_log", json!({"id": "s"})), &mut |_| {
            reply(200, json!({"lines": lines}))
        })[0];
        let body = &result["result"]["structuredContent"];
        let text = result["result"]["content"][0]["text"].as_str().unwrap();
        assert!(text.len() <= TEXT_LIMIT);
        assert!(body["truncated"].as_str().unwrap().contains("oldest log lines"));
        let kept = body["lines"].as_array().unwrap();
        assert!(kept.len() < lines.len());
        assert_eq!(kept.last().unwrap(), lines.last().unwrap().as_str());
        assert_eq!(&serde_json::from_str::<Value>(text).unwrap(), body);
        assert!(cap_text("é".repeat(TEXT_LIMIT), "\n[Text truncated]").len() <= TEXT_LIMIT);

        let wire = frame(result).unwrap() + &frame(&json!({"text": "\n\r"})).unwrap();
        let lines: Vec<_> = wire.lines().collect();
        assert_eq!(lines.len(), 2);
        assert!(lines.iter().all(|line| serde_json::from_str::<Value>(line).is_ok()));
    }

    #[test]
    fn event_wait_advances_the_cursor_and_preserves_the_client() {
        let mut paths = Vec::new();
        let result = dispatch(
            call("wait_for_event", json!({"since": "boot.0", "server": "s", "limit": 2})),
            &mut |request| {
                assert_eq!(request.client, "Test client 2");
                assert_eq!(request.source, "mcp");
                paths.push(request.path);
                if paths.len() == 1 {
                    reply(200, json!({"cursor": "boot.7", "events": [], "missed": false}))
                } else {
                    reply(200, json!({"cursor": "boot.8", "events": [{"seq": 8}], "missed": false}))
                }
            },
        );
        assert_eq!(
            paths,
            [
                "/ipc/events?since=boot.0&limit=2&server=s",
                "/ipc/events?limit=2&server=s&since=boot.7"
            ]
        );
        assert_eq!(result[0]["result"]["structuredContent"]["cursor"], "boot.8");
    }

    #[test]
    fn event_wait_without_events_returns_the_cursor_instead_of_an_error() {
        let mut polls = 0;
        let result = dispatch(call("wait_for_event", json!({"timeoutSeconds": 5})), &mut |_| {
            polls += 1;
            reply(200, json!({"cursor": format!("boot.{polls}"), "events": [], "missed": false}))
        });
        let result = &result[0]["result"];
        assert_eq!(result["isError"], false, "{result}");
        assert_eq!(result["structuredContent"]["events"], json!([]));
        assert_eq!(result["structuredContent"]["cursor"], format!("boot.{polls}"));
        assert!(polls >= 2);
    }

    #[test]
    fn backup_wait_tracks_the_request_timestamp_and_reports_failure() {
        let mut attempts = 0;
        let output = dispatch(call("backup_server", json!({"id": "s", "wait": true})), &mut |_| {
            attempts += 1;
            match attempts {
                1 => reply(202, json!({"requestedAt": "now"})),
                2 => reply(
                    200,
                    json!({"state": "Running", "lastFullBackup": {"requestedAt": "old", "completedAt": "old"}}),
                ),
                _ => reply(
                    200,
                    json!({"state": "Running", "lastFullBackup": {"requestedAt": "now", "failedAt": "later", "reason": "Backup failed: Drive C: is full"}}),
                ),
            }
        });
        assert_eq!(attempts, 3);
        let told = &output[0]["result"]["structuredContent"];
        assert_eq!(told["error"], "backup_failed");
        assert_eq!(told["message"], "The server backup failed: Drive C: is full");
    }

    #[test]
    fn a_rate_limited_status_read_repeats_only_the_read() {
        let mut posts = 0;
        let mut attempts = 0;
        let output = dispatch(call("start_server", json!({"id": "s", "wait": true})), &mut |request| {
            attempts += 1;
            if request.method == "POST" {
                posts += 1;
                return reply(202, json!({"status": "started"}));
            }
            match attempts {
                2 => reply(429, json!({"error": "rate_limited", "message": "Too many requests."})),
                _ => reply(200, json!({"state": "Running"})),
            }
        });
        let result = &output[0]["result"];
        assert_eq!(result["isError"], false, "{result}");
        assert_eq!((posts, attempts), (1, 3));
    }

    #[test]
    fn update_wait_ignores_an_earlier_update_and_reports_failure() {
        let mut attempts = 0;
        let output = dispatch(call("update_server", json!({"id": "s", "wait": true})), &mut |_| {
            attempts += 1;
            let earlier =
                json!({"id": "a", "requestedAt": "2026-11-26T09:00:00+11:00", "finishedAt": "2026-11-26T09:30:00+11:00", "ok": true});
            let ours = |finished: Value, ok: Value| json!({"id": "b", "requestedAt": "2026-11-26T10:00:00+11:00", "finishedAt": finished, "ok": ok});
            match attempts {
                1 => reply(202, json!({"status": "queued", "updateId": "b"})),
                2 => reply(
                    200,
                    json!({"state": "Stopped", "updates": [earlier, ours(Value::Null, Value::Null)]}),
                ),
                3 => reply(
                    200,
                    json!({"state": "Stopped", "updates": [earlier, ours(json!("2026-11-26T10:02:00+11:00"), json!(false))]}),
                ),
                // An update pushed out of the hub's list, or one a restarted hub never heard of.
                _ => reply(200, json!({"state": "Stopped", "updates": [earlier]})),
            }
        });
        assert_eq!(attempts, 3);
        let result = &output[0]["result"];
        assert_eq!(result["isError"], true, "{result}");
        assert_eq!(result["structuredContent"]["error"], "update_failed");
        let output = dispatch(call("update_server", json!({"id": "s", "wait": true})), &mut |request| {
            if request.method == "POST" {
                reply(202, json!({"status": "queued", "updateId": "gone"}))
            } else {
                reply(200, json!({"state": "Stopped", "updates": []}))
            }
        });
        assert_eq!(output[0]["result"]["structuredContent"]["error"], "update_unknown");
    }

    #[test]
    fn reg_f2_a_running_update_wait_lasts_through_its_countdown() {
        // 15 minutes of countdown, then the update: well past the usual 10-minute wait, polled every 2 seconds.
        let polls_before_done = (15 * 60 + 120) / 2;
        let mut polls = 0;
        let output = dispatch(call("update_server", json!({"id": "s", "wait": true})), &mut |request| {
            if request.method == "POST" {
                return reply(202, json!({"status": "started", "updateId": "u", "minutes": 15, "restart": true}));
            }
            polls += 1;
            let ok = if polls > polls_before_done { json!(true) } else { Value::Null };
            reply(
                200,
                json!({"state": "Stopping", "updates": [{"id": "u", "requestedAt": "2026-12-02T10:00:00+11:00", "ok": ok}]}),
            )
        });
        let result = &output[0]["result"];
        assert_ne!(result["isError"], true, "{result}");
        assert_eq!(polls, polls_before_done + 1);
    }

    #[test]
    fn coalesced_update_waits_share_the_one_result() {
        // Two requests joined one queued update; the hub records its one result under each request's id.
        let finished = "2026-11-26T10:05:00+11:00";
        let update = |id: &str, finished: Value, ok: Value| json!({"id": id, "requestedAt": "2026-11-26T10:00:00+11:00", "finishedAt": finished, "ok": ok});
        for id in ["first", "second"] {
            let mut attempts = 0;
            let output = dispatch(call("update_server", json!({"id": "s", "wait": true})), &mut |_| {
                attempts += 1;
                match attempts {
                    1 => reply(202, json!({"status": "queued", "updateId": id})),
                    2 => reply(
                        200,
                        json!({"state": "Updating", "job": {"phase": "Updating"}, "updates": [update("first", Value::Null, Value::Null), update("second", Value::Null, Value::Null)]}),
                    ),
                    _ => reply(
                        200,
                        json!({"state": "Stopped", "updates": [update("first", json!(finished), json!(true)), update("second", json!(finished), json!(true))]}),
                    ),
                }
            });
            assert_eq!(attempts, 3, "{id}");
            let result = &output[0]["result"];
            assert_eq!(result["isError"], false, "{result}");
        }
    }

    #[test]
    fn update_wait_keeps_its_own_result_once_a_later_update_starts() {
        let (requested, done, later) = (
            "2026-11-26T10:00:00+11:00",
            "2026-11-26T10:05:00+11:00",
            "2026-11-26T10:06:00+11:00",
        );
        let mut attempts = 0;
        let output = dispatch(call("update_server", json!({"id": "s", "wait": true})), &mut |_| {
            attempts += 1;
            let ours = |finished: Value, ok: Value| json!({"id": "a", "requestedAt": requested, "finishedAt": finished, "ok": ok});
            match attempts {
                1 => reply(202, json!({"status": "queued", "requestedAt": requested, "updateId": "a"})),
                2 => reply(
                    200,
                    json!({"state": "Updating", "job": {"phase": "Updating"}, "lastUpdate": ours(Value::Null, Value::Null), "updates": [ours(Value::Null, Value::Null)]}),
                ),
                // Ours ended well, and another update asked for since has started.
                3 => {
                    let started = json!({"id": "b", "requestedAt": done, "finishedAt": null, "ok": null});
                    reply(
                        200,
                        json!({"state": "Updating", "job": {"phase": "Updating"}, "lastUpdate": started, "updates": [ours(json!(done), json!(true)), started]}),
                    )
                }
                _ => {
                    let failed = json!({"id": "b", "requestedAt": done, "finishedAt": later, "ok": false});
                    reply(
                        200,
                        json!({"state": "Stopped", "lastUpdate": failed, "updates": [ours(json!(done), json!(true)), failed]}),
                    )
                }
            }
        });
        let result = &output[0]["result"];
        assert_eq!(result["isError"], false, "{result}");
        assert_eq!(attempts, 3);
    }

    #[test]
    fn oversized_settings_keep_every_line_in_structured_content() {
        let lines: Vec<_> = (0..400).map(|index| format!("Key{index}={}", "x".repeat(240))).collect();
        let result = &dispatch(call("get_settings", json!({"id": "s", "file": "game"})), &mut |_| {
            reply(200, json!({"lines": lines}))
        })[0]["result"];
        assert_eq!(result["structuredContent"]["lines"], json!(lines));
        assert!(result["structuredContent"].get("truncated").is_none());
        let text = result["content"][0]["text"].as_str().unwrap();
        assert!(text.len() <= TEXT_LIMIT);
        assert!(text.ends_with(FULL_REPLY), "{}", &text[text.len() - 80..]);
    }

    /// A remote host that records requests, commits each request id once and can lose replies after
    /// committing. A job read past the scripted states loses its reply.
    #[derive(Default)]
    struct FakeHost {
        caps: HostCaps,
        countdown: Option<u64>,
        lost_replies: u32,
        in_progress: bool,
        committed: Vec<String>,
        seen: Vec<(String, String, Value)>,
        jobs: Vec<&'static str>,
        ids: u32,
        /// The details of every server, when set, and the status they come with (200 when none).
        server: Value,
        server_status: Option<u16>,
    }

    impl RemoteHost for FakeHost {
        fn caps(&mut self) -> Result<HostCaps, ClientError> {
            Ok(self.caps.clone())
        }

        fn v1(&mut self, method: &'static str, path: &str, body: &Value, _: Duration) -> Result<PipeReply, ClientError> {
            self.seen.push(("v1".into(), format!("{method} {path}"), body.clone()));
            if path == "/api/v1/status" {
                return reply(200, json!({"status": "ok", "restartCountdownMinutes": self.countdown}));
            }
            if method == "GET" && path.starts_with("/api/v1/servers/") && !self.server.is_null() {
                return reply(self.server_status.unwrap_or(200), self.server.clone());
            }
            reply(200, json!({"ok": true}))
        }

        fn host(&mut self, operation: &str, method: &'static str, path: &str, body: &Value, _: Duration) -> Result<PipeReply, ClientError> {
            self.seen.push((operation.into(), format!("{method} {path}"), body.clone()));
            let lost = || ClientError::Remote {
                exit: 1,
                body: json!({"error": "remote_connection", "message": "Remote Hub connection failed: early eof"}),
            };
            if method == "GET" {
                return match if self.jobs.is_empty() { "lost" } else { self.jobs.remove(0) } {
                    "lost" => Err(lost()),
                    "limited" => Err(ClientError::Remote {
                        exit: 7,
                        body: json!({"error": "rate_limited", "message": "Too many requests. Retry-After: 30", "retryAfter": "30"}),
                    }),
                    state => reply(200, json!({"hostId": "host-1", "job": {"id": "job-1", "state": state}})),
                };
            }
            let id = body["requestId"].as_str().unwrap().to_owned();
            let repeat = self.committed.contains(&id);
            if !repeat {
                self.committed.push(id);
            }
            if self.lost_replies > 0 {
                self.lost_replies -= 1;
                return Err(lost());
            }
            if repeat && self.in_progress {
                return reply(
                    409,
                    json!({"error": "request_in_progress", "message": "The request already started and its result is unavailable", "fields": []}),
                );
            }
            reply(202, json!({"hostId": "host-1", "jobId": format!("job-{}", self.committed.len())}))
        }

        fn request_id(&mut self) -> Result<String, ClientError> {
            self.ids += 1;
            Ok(format!("request-{}", self.ids))
        }
    }

    fn current_host() -> FakeHost {
        let operations: Map<String, Value> = [
            "start",
            "stop",
            "restart",
            "update",
            "backupCreate",
            "jobs",
            "restartCountdownMinutes",
        ]
        .into_iter()
        .map(|operation| (operation.to_owned(), json!(1)))
        .collect();
        FakeHost {
            caps: HostCaps {
                capabilities: Some(json!({"hostId": "host-1", "operations": operations})),
                read_only: false,
                refused: Vec::new(),
            },
            countdown: Some(7),
            ..FakeHost::default()
        }
    }

    fn remote_call(host: &mut FakeHost, name: &str, arguments: Value) -> Value {
        let output = dispatch(call(name, arguments), &mut |request| remote_exchange(&mut *host, request));
        output.last().unwrap()["result"].clone()
    }

    #[test]
    fn remote_start_resends_once_after_a_lost_reply_and_the_host_acts_once() {
        let mut host = FakeHost {
            lost_replies: 1,
            jobs: vec!["running", "succeeded"],
            ..current_host()
        };
        let result = remote_call(&mut host, "start_server", json!({"id": "the island", "wait": true}));
        assert_eq!(result["isError"], false, "{result}");
        assert_eq!(result["structuredContent"]["job"]["state"], "succeeded");
        assert_eq!(host.committed, ["request-1"]);
        let start = (
            "start".to_owned(),
            "POST /api/host/1/profiles/the%20island/start".to_owned(),
            json!({"hostId": "host-1", "requestId": "request-1"}),
        );
        let job = ("jobs".to_owned(), "GET /api/host/1/jobs/job-1".to_owned(), Value::Null);
        assert_eq!(host.seen, [start.clone(), start, job.clone(), job]);
    }

    #[test]
    fn remote_stop_sends_explicit_minutes_and_a_zero_countdown_needs_confirmation() {
        let mut host = current_host();
        let result = remote_call(&mut host, "stop_server", json!({"id": "s", "reason": "patch"}));
        assert_eq!(result["isError"], false, "{result}");
        assert_eq!(host.seen[0].1, "GET /api/v1/status");
        assert_eq!(
            host.seen[1],
            (
                "stop".to_owned(),
                "POST /api/host/1/profiles/s/stop".to_owned(),
                json!({"hostId": "host-1", "minutes": 7, "reason": "patch", "requestId": "request-1"})
            )
        );

        // A saved countdown of zero is a force stop, so it needs the same confirmation as minutes 0.
        let mut host = FakeHost {
            countdown: Some(0),
            ..current_host()
        };
        let result = remote_call(&mut host, "restart_server", json!({"id": "s"}));
        assert_eq!(result["structuredContent"]["error"], "confirmation_required");
        assert!(host.committed.is_empty());
        let result = remote_call(&mut host, "restart_server", json!({"id": "s", "minutes": 0, "confirm": "s"}));
        assert_eq!(result["isError"], false, "{result}");
        assert_eq!(host.seen.last().unwrap().1, "POST /api/host/1/profiles/s/restart");
        assert_eq!(host.seen.last().unwrap().2["minutes"], 0);

        // The host restart can't update first, so that one keeps the /api/v1 route and body.
        let result = remote_call(&mut host, "restart_server", json!({"id": "s", "minutes": 3, "update": true}));
        assert_eq!(result["isError"], false, "{result}");
        assert_eq!(
            host.seen.last().unwrap(),
            &(
                "v1".to_owned(),
                "POST /api/v1/servers/s/restart".to_owned(),
                json!({"minutes": 3, "update": true})
            )
        );
    }

    #[test]
    fn reg_f2_a_remote_update_that_restarts_without_warning_needs_confirmation() {
        let mut host = FakeHost {
            server: json!({"state": "Running", "updateWarningMinutes": 0}),
            ..current_host()
        };
        let result = remote_call(&mut host, "update_server", json!({"id": "s"}));
        assert_eq!(result["structuredContent"]["error"], "confirmation_required", "{result}");
        assert!(host.committed.is_empty());
        let result = remote_call(&mut host, "update_server", json!({"id": "s", "confirm": "s"}));
        assert_eq!(result["isError"], false, "{result}");
        assert_eq!(host.seen.last().unwrap().1, "POST /api/host/1/profiles/s/update");
        // A details read the Hub turned away is a refusal, not a pass: nothing is sent.
        let mut host = FakeHost {
            server: json!({"error": "rate_limited", "message": "Too many requests"}),
            server_status: Some(429),
            ..current_host()
        };
        let result = remote_call(&mut host, "update_server", json!({"id": "s"}));
        assert_eq!(result["isError"], true, "{result}");
        assert!(host.committed.is_empty());
        // With a warning, or a stopped server, nobody is restarted unwarned.
        for server in [json!({"state": "Running", "updateWarningMinutes": 5}), json!({"state": "Stopped"})] {
            let mut host = FakeHost { server, ..current_host() };
            let result = remote_call(&mut host, "update_server", json!({"id": "s"}));
            assert_eq!(result["isError"], false, "{result}");
        }
    }

    #[test]
    fn reg_f2_waits_follow_a_running_update_through_its_countdown_to_the_end() {
        // A host job begins its update only after the countdown, so its wait lasts that much longer.
        let polls_before_done = (15 * 60 + 120) / 2;
        let mut polls = 0;
        let output = dispatch(call("update_server", json!({"id": "s", "wait": true})), &mut |request| {
            if request.method == "POST" {
                return reply(
                    202,
                    json!({"hostId": "h", "jobId": "j", "result": "started", "minutes": 15, "restart": true}),
                );
            }
            polls += 1;
            let state = if polls > polls_before_done { "succeeded" } else { "running" };
            reply(200, json!({"job": {"id": "j", "state": state}}))
        });
        assert_ne!(output[0]["result"]["isError"], true, "{}", output[0]);
        assert_eq!(polls, polls_before_done + 1);
        // A hub that gives no update id: done once the server is back up, not while it is down.
        let mut states = ["Stopping", "Stopped", "Updating", "Starting", "Running"].into_iter();
        let output = dispatch(call("update_server", json!({"id": "s", "wait": true})), &mut |request| {
            if request.method == "POST" {
                return reply(202, json!({"status": "started", "minutes": 1, "restart": true}));
            }
            reply(200, json!({"state": states.next().unwrap_or("Running")}))
        });
        assert_ne!(output[0]["result"]["isError"], true, "{}", output[0]);
        assert_eq!(states.next(), None, "it waited for the start");
    }

    #[test]
    fn remote_risky_actions_need_the_server_id_as_confirmation() {
        let mut host = current_host();
        // The tool arguments already refuse another value, before the transport is reached.
        for (name, arguments) in [
            ("kill_server", json!({"id": "s", "confirm": "other"})),
            ("send_rcon", json!({"id": "s", "confirm": "S", "command": "SaveWorld"})),
            ("restore_backup", json!({"id": "s", "file": "a.zip"})),
        ] {
            let result = remote_call(&mut host, name, arguments);
            assert_eq!(result["structuredContent"]["error"], "invalid_arguments", "{name}");
        }
        // The transport checks again, as the local hub does, for a request that reaches it without one.
        for path in [
            "/api/v1/servers/s/kill",
            "/api/v1/servers/s/rcon",
            "/api/v1/servers/s/destroy",
            "/api/v1/servers/s/wipe",
            "/api/v1/servers/s/backups/a.zip/restore",
        ] {
            let request = PipeRequest::new("POST", path.into(), json!({"confirm": "S"}), "mcp", "Test client");
            let refused = remote_exchange(&mut host, request).unwrap();
            assert_eq!(
                (refused.status, &refused.body["error"]),
                (428, &json!("confirmation_required")),
                "{path}"
            );
            assert_eq!(refused.body["id"], "s");
        }
        assert!(host.seen.is_empty());
        let result = remote_call(&mut host, "kill_server", json!({"id": "s", "confirm": "s"}));
        assert_eq!(result["isError"], false, "{result}");
        assert_eq!(
            host.seen,
            [("v1".to_owned(), "POST /api/v1/servers/s/kill".to_owned(), json!({"confirm": "s"}))]
        );
    }

    #[test]
    fn remote_backup_and_unknown_job_outcome() {
        let mut host = FakeHost {
            jobs: vec!["unknown"],
            ..current_host()
        };
        let result = remote_call(&mut host, "backup_server", json!({"id": "s", "wait": true}));
        assert_eq!(result["structuredContent"]["error"], "job_unknown", "{result}");
        assert_eq!(
            host.seen[0],
            (
                "backupCreate".to_owned(),
                "POST /api/host/1/profiles/s/backups/create".to_owned(),
                json!({"hostId": "host-1", "kind": "full", "requestId": "request-1"})
            )
        );
    }

    #[test]
    fn remote_pre_port_hub_uses_v1_and_a_read_only_one_lists_only_reads() {
        let mut host = FakeHost {
            countdown: None,
            ..FakeHost::default()
        };
        let result = remote_call(&mut host, "start_server", json!({"id": "s"}));
        assert_eq!(result["isError"], false, "{result}");
        assert_eq!(host.seen[0].1, "POST /api/v1/servers/s/start");
        let result = remote_call(&mut host, "stop_server", json!({"id": "s"}));
        assert_eq!(result["structuredContent"]["error"], "invalid_request");
        assert!(result["structuredContent"]["message"].as_str().unwrap().contains("Supply minutes"));
        assert_eq!(host.seen.len(), 2);
        let result = remote_call(&mut host, "get_events", json!({}));
        assert_eq!(result["structuredContent"]["error"], "unsupported");

        host.caps.read_only = true;
        let listed = dispatch(rpc("tools/list", json!({"_meta": meta()})), &mut |request| {
            remote_exchange(&mut host, request)
        });
        let tools = listed[0]["result"]["tools"].as_array().unwrap();
        let reads = TOOLS.iter().filter(|tool| tool.safety == Safety::Read).count();
        assert_eq!(tools.len(), reads);
    }

    #[test]
    fn remote_wait_reads_the_job_again_after_a_lost_or_limited_read() {
        let mut host = FakeHost {
            jobs: vec!["lost", "limited", "running", "lost", "succeeded"],
            ..current_host()
        };
        let result = remote_call(&mut host, "backup_server", json!({"id": "s", "wait": true}));
        assert_eq!(result["isError"], false, "{result}");
        assert_eq!(result["structuredContent"]["job"]["state"], "succeeded");
        assert_eq!(host.committed, ["request-1"]);
        let posts = host.seen.iter().filter(|(_, line, _)| line.starts_with("POST")).count();
        assert_eq!((posts, host.seen.len()), (1, 6));

        let limited = ClientError::Remote {
            exit: 7,
            body: json!({"error": "rate_limited", "retryAfter": "30"}),
        };
        assert_eq!(read_again_after(&limited), Some(Duration::from_secs(30)));
        let unstated = ClientError::Remote {
            exit: 7,
            body: json!({"error": "rate_limited"}),
        };
        assert_eq!(read_again_after(&unstated), Some(POLL_INTERVAL));
        let refused = ClientError::Remote {
            exit: 4,
            body: json!({"error": "unauthorized"}),
        };
        assert_eq!(read_again_after(&refused), None);
        assert_eq!(read_again_after(&ClientError::Timeout), None);
    }

    #[test]
    fn remote_unknown_outcomes_carry_the_request_id_and_send_nothing_more() {
        // Both sends lose their reply.
        let mut host = FakeHost {
            lost_replies: 2,
            ..current_host()
        };
        let result = remote_call(&mut host, "start_server", json!({"id": "s", "wait": true}));
        let body = &result["structuredContent"];
        assert_eq!(result["isError"], true, "{result}");
        assert_eq!(
            (&body["error"], &body["outcome"], &body["requestId"], &body["id"]),
            (&json!("remote_connection"), &json!("unknown"), &json!("request-1"), &json!("s"))
        );
        assert!(body["message"].as_str().unwrap().contains("before trying again"), "{body}");
        assert_eq!(host.seen.len(), 2);

        // The resend finds the first still running.
        let mut host = FakeHost {
            lost_replies: 1,
            in_progress: true,
            ..current_host()
        };
        let result = remote_call(&mut host, "start_server", json!({"id": "s"}));
        let body = &result["structuredContent"];
        assert_eq!(result["isError"], true, "{result}");
        assert_eq!(
            (&body["error"], &body["requestId"]),
            (&json!("request_in_progress"), &json!("request-1"))
        );
        assert_eq!(host.seen.len(), 2);

        // Every job read fails until the deadline.
        let mut host = current_host();
        let result = remote_call(&mut host, "backup_server", json!({"id": "s", "wait": true}));
        let body = &result["structuredContent"];
        assert_eq!(result["isError"], true, "{result}");
        assert_eq!(
            (&body["error"], &body["jobId"], &body["requestId"], &body["outcome"]),
            (&json!("remote_connection"), &json!("job-1"), &json!("request-1"), &json!("unknown"))
        );
        assert_eq!(host.committed, ["request-1"]);
        let posts = host.seen.iter().filter(|(_, line, _)| line.starts_with("POST")).count();
        assert_eq!(posts, 1);
        assert!(host.seen.len() > 200, "{}", host.seen.len());

        // A job the host can't account for keeps job_unknown, now with the request id.
        let mut host = FakeHost {
            jobs: vec!["unknown"],
            ..current_host()
        };
        let result = remote_call(&mut host, "start_server", json!({"id": "s", "wait": true}));
        let body = &result["structuredContent"];
        assert_eq!((&body["error"], &body["requestId"]), (&json!("job_unknown"), &json!("request-1")));
    }

    #[test]
    fn remote_stop_requires_confirmation_for_string_float_and_null_zero_minutes_and_blocks_dot_segments() {
        let mut host = current_host();
        for body in [json!({"minutes": "0"}), json!({"minutes": " 0 "}), json!({"minutes": 0.0})] {
            let req = PipeRequest::new("POST", "/api/v1/servers/s/stop".into(), body.clone(), "mcp", "Test");
            let refused = remote_exchange(&mut host, req).unwrap();
            assert_eq!(
                (refused.status, refused.body["error"].as_str()),
                (428, Some("confirmation_required")),
                "{body}"
            );
        }
        // Null minutes is treated as omitted and populated from host countdown (7 here, or 0 requiring confirmation).
        let mut zero_host = FakeHost {
            countdown: Some(0),
            ..current_host()
        };
        let req = PipeRequest::new("POST", "/api/v1/servers/s/stop".into(), json!({"minutes": null}), "mcp", "Test");
        let refused = remote_exchange(&mut zero_host, req).unwrap();
        assert_eq!(
            (refused.status, refused.body["error"].as_str()),
            (428, Some("confirmation_required"))
        );

        // Dot segments are percent-encoded in requests and refused in remote_exchange.
        let tool = TOOLS.iter().find(|t| t.name == "start_server").unwrap();
        assert_eq!(
            request(tool, &json!({"id": ".."}), "mcp", "Test").path,
            "/api/v1/servers/%2E%2E/start"
        );
        assert_eq!(request(tool, &json!({"id": "."}), "mcp", "Test").path, "/api/v1/servers/%2E/start");
        for bad in [
            "/api/v1/servers/../start",
            "/api/v1/servers/%2E%2E/start",
            "/api/v1/servers/./start",
        ] {
            let req = PipeRequest::new("POST", bad.into(), Value::Null, "mcp", "Test");
            assert!(matches!(remote_exchange(&mut host, req), Err(ClientError::Invalid(_))), "{bad}");
        }
        assert!(host.seen.is_empty());
    }
}
