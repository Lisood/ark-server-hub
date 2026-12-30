use std::borrow::Cow;
use std::fs;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{mpsc, Arc};
use std::thread;
use std::time::Duration;

use rcgen::PublicKeyData;
use rustls::pki_types::PrivatePkcs8KeyDer;
use serde_json::{json, Value};

const PROBE: &str = "GET /api/host/capabilities HTTP/1.1";
const HELP: &str = "GET /api/v1/help HTTP/1.1";
const STATUS: &str = "GET /api/v1/status HTTP/1.1";
const SERVERS: &str = "GET /api/v1/servers HTTP/1.1";
const STOP: &str = "POST /api/v1/servers/one/stop HTTP/1.1";
const BACKUP: &str = "POST /api/v1/servers/one/fullbackup HTTP/1.1";
const MISSING: &str = r#"{"error":"not found"}"#;
const OLD_STATUS: &str = r#"{"status":"ok","apiVersion":"v2","officialNetworkStatus":"unknown"}"#;
// Method and path fields from the legacy web API.
const OLD_HELP: &str = include_str!("fixtures/host-help-legacy.json");
const NEW: &str = r#"{
    "protocolMajor":1,"protocolMinor":0,"hostId":"fixture","appVersion":"0.0.1","commit":"test",
    "os":"linux","zoneName":"UTC","utcOffsetSeconds":0,"futureField":true,
    "operations":{"restartCountdownMinutes":1,"futureOperation":"shape this client does not know"},
    "limits":{"requestBodyBytes":65536,"connections":32,"eventQueueCapacity":64,"streamHistoryLines":100},
    "features":{"firewallMethod":"other","gameConsoleWindow":false,"cpuPinning":false,"elevation":false,
        "certificateStore":false,"serviceManager":"systemd","unattended":true}
}"#;

struct Reply(u16, Cow<'static, str>, &'static str);

impl Reply {
    fn new(status: u16, body: impl Into<Cow<'static, str>>) -> Self {
        Self(status, body.into(), "")
    }
}

fn identity() -> (Arc<rustls::ServerConfig>, String) {
    let key = rcgen::KeyPair::generate().unwrap();
    let mut params = rcgen::CertificateParams::new(vec!["unrelated-name.example".to_owned()]).unwrap();
    params.not_after = rcgen::date_time_ymd(2001, 1, 1);
    let cert = params.self_signed(&key).unwrap();
    let pin = ring::digest::digest(&ring::digest::SHA256, &key.subject_public_key_info())
        .as_ref()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    let config = rustls::ServerConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(vec![cert.der().clone()], PrivatePkcs8KeyDer::from(key.serialize_der()).into())
        .unwrap();
    (Arc::new(config), pin)
}

#[derive(Debug)]
struct Seen {
    line: String,
    authorization: bool,
    body: Vec<u8>,
}

fn read_request(stream: &mut impl Read) -> io::Result<Option<Seen>> {
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    if reader.read_line(&mut line)? == 0 {
        return Ok(None);
    }
    let mut authorization = false;
    let mut length = 0;
    loop {
        let mut header = String::new();
        if reader.read_line(&mut header)? == 0 || header == "\r\n" {
            break;
        }
        let header = header.to_ascii_lowercase();
        authorization |= header.starts_with("authorization:");
        if let Some(value) = header.strip_prefix("content-length:") {
            length = value.trim().parse().unwrap();
        }
    }
    let mut body = vec![0; length];
    reader.read_exact(&mut body)?;
    Ok(Some(Seen {
        line: line.trim_end().into(),
        authorization,
        body,
    }))
}

fn reply(stream: &mut impl Write, response: Reply) -> io::Result<()> {
    let Reply(status, body, headers) = response;
    write!(
        stream,
        "HTTP/1.1 {status} Stub\r\nContent-Length: {}\r\nConnection: close\r\n{headers}\r\n{body}",
        body.len()
    )?;
    stream.flush()
}

struct Peer {
    address: SocketAddr,
    config: PathBuf,
    pin: String,
    stop: mpsc::Sender<()>,
    worker: Option<thread::JoinHandle<(Vec<Seen>, usize)>>,
    plain: bool,
}

impl Peer {
    fn new(responses: Vec<Reply>) -> Self {
        Self::serve(responses, false, false)
    }

    fn serve(responses: Vec<Reply>, rotate: bool, plain: bool) -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let config = std::env::temp_dir().join(format!(
            "ark-hub-remote-tests-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&config).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let (cert, pin) = identity();
        let changed = rotate.then(|| identity().0);
        let (stop, stopped) = mpsc::channel();
        let worker = thread::spawn(move || {
            let mut responses = responses.into_iter();
            let mut seen = Vec::new();
            let mut connections = 0;
            for stream in listener.incoming() {
                let mut stream = stream.unwrap();
                if stopped.try_recv().is_ok() {
                    break;
                }
                connections += 1;
                stream.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
                stream.set_write_timeout(Some(Duration::from_secs(3))).unwrap();
                if plain {
                    let _ = answer(&mut stream, &mut responses, &mut seen);
                } else {
                    let cert = if seen.is_empty() {
                        &cert
                    } else {
                        changed.as_ref().unwrap_or(&cert)
                    };
                    let conn = rustls::ServerConnection::new(cert.clone()).unwrap();
                    let mut stream = rustls::StreamOwned::new(conn, stream);
                    let _ = answer(&mut stream, &mut responses, &mut seen);
                    stream.conn.send_close_notify();
                    let _ = stream.flush();
                }
            }
            (seen, connections)
        });
        Self {
            address,
            config,
            pin,
            stop,
            worker: Some(worker),
            plain,
        }
    }

    fn run(&self, trust: Option<&str>, command: &[&str]) -> Output {
        let mut cli = Command::new(env!("CARGO_BIN_EXE_ark-server-hubctl"));
        let scheme = if self.plain { "http" } else { "https" };
        cli.env("APPDATA", &self.config)
            .env("XDG_CONFIG_HOME", &self.config)
            .env("ARK_HUB_TOKEN", "test-only-token")
            .env_remove("ARK_HUB_TOKEN_FILE")
            .args(["--host", &format!("{scheme}://{}", self.address)]);
        if let Some(trust) = trust {
            cli.args(["--trust", trust]);
        }
        cli.args(command).arg("--json").output().unwrap()
    }

    /// Runs `--host <peer> mcp`, sending each tools/call only after the previous reply arrived.
    fn mcp(&self, trust: Option<&str>, calls: &[(&str, Value)]) -> Vec<Value> {
        let mut cli = Command::new(env!("CARGO_BIN_EXE_ark-server-hubctl"));
        cli.env("APPDATA", &self.config)
            .env("XDG_CONFIG_HOME", &self.config)
            .env("ARK_HUB_TOKEN", "test-only-token")
            .env_remove("ARK_HUB_TOKEN_FILE")
            .args(["--host", &format!("https://{}", self.address)]);
        if let Some(trust) = trust {
            cli.args(["--trust", trust]);
        }
        let mut child = cli.arg("mcp").stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().unwrap();
        let mut stdin = child.stdin.take().unwrap();
        let mut stdout = BufReader::new(child.stdout.take().unwrap());
        let mut exchange = |id: usize, method: &str, params: Value| {
            writeln!(stdin, "{}", json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params})).unwrap();
            if method == "initialize" {
                writeln!(stdin, "{}", json!({"jsonrpc": "2.0", "method": "notifications/initialized"})).unwrap();
            }
            loop {
                let mut line = String::new();
                assert_ne!(stdout.read_line(&mut line).unwrap(), 0, "MCP ended before replying to {method}");
                let message: Value = serde_json::from_str(&line).unwrap();
                if message["id"] == id {
                    return message["result"].clone();
                }
            }
        };
        let init = json!({"protocolVersion": "2025-11-25", "capabilities": {}, "clientInfo": {"name": "remote fixture", "version": "1"}});
        assert_eq!(exchange(0, "initialize", init)["serverInfo"]["name"], "ark-server-hub");
        let results = calls
            .iter()
            .enumerate()
            .map(|(index, (name, arguments))| match *name {
                "tools/list" => exchange(index + 1, name, json!({})),
                _ => exchange(index + 1, "tools/call", json!({"name": name, "arguments": arguments})),
            })
            .collect();
        drop(stdin);
        assert!(child.wait().unwrap().success());
        results
    }

    fn end(&mut self) -> (Vec<Seen>, usize) {
        let worker = self.worker.take().unwrap();
        self.stop.send(()).unwrap();
        TcpStream::connect(self.address).unwrap();
        worker.join().unwrap()
    }
}

fn answer(stream: &mut (impl Read + Write), responses: &mut impl Iterator<Item = Reply>, seen: &mut Vec<Seen>) -> io::Result<()> {
    if let Some(request) = read_request(stream)? {
        seen.push(request);
        let response = responses
            .next()
            .unwrap_or_else(|| Reply::new(500, r#"{"error":"unexpected request"}"#));
        // Status 0 stands for a host that acted and then lost the connection before replying.
        if response.0 != 0 {
            reply(stream, response)?;
        }
    }
    Ok(())
}

impl Drop for Peer {
    fn drop(&mut self) {
        if self.worker.is_some() {
            self.end();
        }
        fs::remove_dir_all(&self.config).unwrap();
    }
}

fn check(output: Output, code: i32) -> Value {
    let said = [&output.stdout, &output.stderr].map(|text| String::from_utf8_lossy(text));
    assert_eq!(output.status.code(), Some(code), "{said:?}");
    serde_json::from_slice(&output.stdout).unwrap()
}

fn assert_requests(peer: &mut Peer, expected: &[&str]) -> Vec<Seen> {
    let (seen, connections) = peer.end();
    assert_eq!(connections, expected.len());
    assert_eq!(seen.iter().map(|request| request.line.as_str()).collect::<Vec<_>>(), expected);
    assert!(seen.iter().all(|request| request.authorization));
    seen
}

#[test]
fn remote_new_host_probes_first_and_sends_explicit_default_minutes() {
    let mut peer = Peer::new(vec![
        Reply::new(200, NEW),
        Reply::new(200, r#"{"restartCountdownMinutes":9}"#),
        Reply::new(200, "{}"),
    ]);
    check(peer.run(Some(&peer.pin), &["stop", "one"]), 0);
    let seen = assert_requests(&mut peer, &[PROBE, STATUS, STOP]);
    assert_eq!(serde_json::from_slice::<Value>(&seen[2].body).unwrap(), json!({"minutes":9}));
}

#[test]
fn remote_pre_port_uses_recorded_help_and_honours_grouped_paths() {
    let mut peer = Peer::new(vec![
        Reply::new(404, MISSING),
        Reply::new(200, OLD_HELP),
        Reply::new(200, OLD_STATUS),
        Reply::new(200, "{}"),
    ]);
    check(peer.run(Some(&peer.pin), &["backup", "one"]), 0);
    assert_requests(&mut peer, &[PROBE, HELP, STATUS, BACKUP]);
}

#[test]
fn remote_pre_port_v1_is_read_only() {
    let mut peer = Peer::new(vec![
        Reply::new(404, MISSING),
        Reply::new(200, OLD_HELP),
        Reply::new(200, r#"{"apiVersion":"v1"}"#),
    ]);
    assert_eq!(
        check(peer.run(Some(&peer.pin), &["stop", "one", "--minutes", "3"]), 1)["error"],
        "unsupported"
    );
    assert_requests(&mut peer, &[PROBE, HELP, STATUS]);
}

const WATCH_ONLY: &str = r#"{"error":"watch_only","message":"This key is set to Watch only, which can read this Hub's servers but not use its host API.","fields":[]}"#;
/// The routes of a current Hub that these tests ask for.
const NEW_HELP: &str = r#"{"endpoints":[
    {"method":"GET","path":"/api/v1/help"},{"method":"GET","path":"/api/v1/status"},{"method":"GET","path":"/api/v1/servers"},
    {"method":"GET","path":"/api/v1/servers/{id}/backups"},{"method":"GET","path":"/api/v1/servers/{id}/checks"},
    {"method":"GET","path":"/api/v1/servers/{id}/players"},{"method":"GET","path":"/api/v1/servers/{id}/bans"},
    {"method":"GET","path":"/api/v1/servers/{id}/whitelist"},{"method":"GET","path":"/api/v1/servers/{id}/mods"},
    {"method":"GET","path":"/api/v1/servers/{id}/settings?file=game|gus"},{"method":"GET","path":"/api/v1/servers/{id}/schedule"},
    {"method":"GET","path":"/api/v1/servers/{id}/history"},{"method":"GET","path":"/api/v1/servers/{id}"},{"method":"POST","path":"/api/v1/servers/{id}/stop"},
    {"method":"POST","path":"/api/v1/servers/{id}/{rcon|saveworld|fullbackup|destroy|kill}"}]}"#;

fn watching() -> [Reply; 2] {
    [Reply::new(403, WATCH_ONLY), Reply::new(200, NEW_HELP)]
}

#[test]
fn remote_watch_only_key_reads_over_v1() {
    let mut peer = Peer::new(watching().into_iter().chain([Reply::new(200, "[]")]).collect());
    check(peer.run(Some(&peer.pin), &["servers"]), 0);
    assert_requests(&mut peer, &[PROBE, HELP, SERVERS]);
    for (command, path, body) in [
        (&["players", "one"][..], "players", r#"{"players":[]}"#),
        (&["checks", "one"], "checks", r#"{"checks":[]}"#),
        (&["check", "list", "one"], "checks", r#"{"checks":[]}"#),
        (&["bans", "one"], "bans", r#"{"bans":[]}"#),
        (&["whitelist", "one"], "whitelist", r#"{"whitelist":[]}"#),
        (&["mods", "one"], "mods", r#"{"mods":[]}"#),
        (&["settings", "one", "--file", "game"], "settings?file=game", r#"{"settings":[]}"#),
        (&["schedule", "one"], "schedule", r#"{"schedule":{}}"#),
        (&["stats", "one"], "history", r#"{"points":[]}"#),
    ] {
        let mut peer = Peer::new(watching().into_iter().chain([Reply::new(200, body)]).collect());
        check(peer.run(Some(&peer.pin), command), 0);
        assert_requests(&mut peer, &[PROBE, HELP, &format!("GET /api/v1/servers/one/{path} HTTP/1.1")]);
    }
    for (command, path) in [(&["status"][..], "status"), (&["status", "one"], "servers/one")] {
        let mut peer = Peer::new(watching().into_iter().chain([Reply::new(200, r#"{"status":"ok"}"#)]).collect());
        check(peer.run(Some(&peer.pin), command), 0);
        assert_requests(&mut peer, &[PROBE, HELP, &format!("GET /api/v1/{path} HTTP/1.1")]);
    }
    // This one asks for the host's fuller list first, then starts again.
    let replies = watching()
        .into_iter()
        .chain(watching())
        .chain([Reply::new(200, r#"{"backups":[]}"#)]);
    let mut peer = Peer::new(replies.collect());
    check(peer.run(Some(&peer.pin), &["backups", "one"]), 0);
    let read = "GET /api/v1/servers/one/backups HTTP/1.1";
    assert_requests(&mut peer, &[PROBE, HELP, PROBE, HELP, read]);
}

#[test]
fn remote_check_list_stays_unsupported_for_a_control_key_on_a_hub_without_it() {
    for replies in [
        vec![Reply::new(200, NEW)],
        vec![Reply::new(404, MISSING), Reply::new(200, NEW_HELP), Reply::new(200, OLD_STATUS)],
    ] {
        let asked = replies.len();
        let mut peer = Peer::new(replies);
        let body = check(peer.run(Some(&peer.pin), &["check", "list", "one"]), 1);
        assert_eq!(body["error"], "unsupported");
        assert_requests(&mut peer, &[PROBE, HELP, STATUS][..asked]);
    }
}

#[test]
fn remote_watch_only_key_is_told_why_and_sends_no_change() {
    for command in [
        &["stop", "one"][..],
        &["stop", "one", "--minutes", "3"],
        &["kill", "one", "--yes"],
        &["backup", "one"],
        &["stop", "one", "--minutes", "0", "--yes"],
        // Before asking for a confirmation that wouldn't help.
        &["stop", "one", "--minutes", "0"],
        &["kill", "one"],
        &["bulk", "stop-all"],
        &["whitelist", "edit", "one", "--add", r#"["0123456789abcdef0123456789abcdef"]"#],
        // Reads that only the host API has.
        &["logs", "one"],
        &["log", "one"],
        &["facts"],
        &["capabilities"],
        &["backup", "settings", "one"],
        // Reads that no route the Hub lists has.
        &["health", "one"],
        &["log", "--all"],
        &["events"],
    ] {
        let mut peer = Peer::new(watching().into());
        let body = check(peer.run(Some(&peer.pin), command), 4);
        assert_eq!(body["error"], "watch_only", "{command:?}: {body}");
        let message = body["message"].as_str().unwrap();
        assert!(
            message.contains("Watch only") && message.contains("Control"),
            "{command:?}: {message}"
        );
        let (seen, _) = peer.end();
        assert!(seen.iter().all(|request| request.line.starts_with("GET ")), "{command:?}: {seen:?}");
        assert!(seen.len() <= 2, "{command:?}: {seen:?}");
    }
    // Another refusal is still only that.
    let mut peer = Peer::new(vec![Reply::new(403, r#"{"error":"forbidden","message":"No"}"#)]);
    assert_eq!(check(peer.run(Some(&peer.pin), &["servers"]), 4)["error"], "forbidden");
    assert_requests(&mut peer, &[PROBE]);
}

#[test]
fn remote_watch_only_key_neither_needs_nor_loses_the_saved_host_id() {
    let changed = NEW.replace("\"fixture\"", "\"other-fixture\"");
    let mut replies = vec![Reply::new(200, NEW), Reply::new(200, "[]")];
    replies.extend(watching());
    replies.extend([Reply::new(200, "[]"), Reply::new(200, changed)]);
    let mut peer = Peer::new(replies);
    check(peer.run(Some(&peer.pin), &["servers"]), 0);
    check(peer.run(None, &["servers"]), 0);
    let body = check(peer.run(None, &["stop", "one", "--minutes", "1"]), 10);
    assert_eq!(body["error"], "host_changed");
    assert_requests(&mut peer, &[PROBE, SERVERS, PROBE, HELP, SERVERS, PROBE]);

    // One that was never paired with a Control key leaves no ID behind.
    let mut peer = Peer::new(watching().into_iter().chain([Reply::new(200, "[]")]).collect());
    check(peer.run(Some(&peer.pin), &["servers"]), 0);
    let mut folders = vec![peer.config.clone()];
    let mut files = Vec::new();
    while let Some(folder) = folders.pop() {
        for entry in fs::read_dir(folder).unwrap().map(|entry| entry.unwrap().path()) {
            if entry.is_dir() {
                folders.push(entry);
            } else {
                files.push(entry);
            }
        }
    }
    assert_eq!(files.len(), 1, "only the pin: {files:?}");
    peer.end();
}

#[test]
fn remote_mcp_with_a_watch_only_key_reads_and_refuses_changes() {
    let mut replies: Vec<_> = watching().into();
    replies.push(Reply::new(200, "[]"));
    let mut peer = Peer::new(replies);
    let pin = peer.pin.clone();
    let results = peer.mcp(
        Some(&pin),
        &[
            ("list_servers", json!({})),
            ("stop_server", json!({"id": "one"})),
            ("kill_server", json!({"id": "one", "confirm": "one"})),
            ("get_events", json!({})),
            ("server_health", json!({"id": "one"})),
            ("tools/list", json!({})),
        ],
    );
    assert_ne!(results[0]["isError"], true, "{}", results[0]);
    let listed: Vec<_> = results[5]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|tool| tool["name"].as_str().unwrap())
        .collect();
    for (tool, offered) in [
        ("list_servers", true),
        ("list_checks", true),
        ("get_settings", true),
        ("read_server_log", false),
        ("server_health", false),
        ("get_events", false),
        ("wait_for_event", false),
        ("stop_server", false),
    ] {
        assert_eq!(listed.contains(&tool), offered, "{tool}: {listed:?}");
    }
    for result in &results[1..5] {
        assert_eq!(result["isError"], true);
        assert_eq!(result["structuredContent"]["error"], "watch_only", "{result}");
    }
    assert_requests(&mut peer, &[PROBE, HELP, SERVERS]);
}

#[test]
fn remote_mcp_says_watch_only_before_it_asks_to_confirm() {
    let calls = [
        ("stop_server", json!({"id": "one", "minutes": 0})),
        ("restart_server", json!({"id": "one", "minutes": 0})),
        ("kill_server", json!({"id": "one"})),
    ];
    let mut peer = Peer::new(watching().into());
    let pin = peer.pin.clone();
    for result in peer.mcp(Some(&pin), &calls) {
        assert_eq!(result["isError"], true);
        assert_eq!(result["structuredContent"]["error"], "watch_only", "{result}");
    }
    assert_requests(&mut peer, &[PROBE, HELP]);
    // A Control key is still asked, and no change is sent.
    let mut peer = Peer::new(vec![Reply::new(200, NEW)]);
    let pin = peer.pin.clone();
    for result in peer.mcp(Some(&pin), &calls) {
        assert_eq!(result["structuredContent"]["error"], "invalid_arguments", "{result}");
    }
    let (seen, _) = peer.end();
    assert!(seen.iter().all(|request| request.line.starts_with("GET ")), "{seen:?}");
}

#[test]
fn remote_stops_after_login_failure_or_rate_limit() {
    for (response, code, error, retry_after) in [
        (Reply::new(401, r#"{"error":"unauthorized"}"#), 4, "unauthorized", Value::Null),
        (
            Reply(429, r#"{"error":"rate limited"}"#.into(), "Retry-After: 23\r\n"),
            7,
            "rate limited",
            json!("23"),
        ),
    ] {
        let mut peer = Peer::new(vec![response]);
        let body = check(peer.run(Some(&peer.pin), &["servers"]), code);
        assert_eq!(body["error"], error);
        assert_eq!(body["retryAfter"], retry_after);
        assert_requests(&mut peer, &[PROBE]);
    }
}

#[test]
fn remote_only_exact_not_found_means_unsupported_and_never_retries_a_mutation() {
    for error in ["not found", "server_not_found", "backup_not_found", "player_not_found"] {
        let mut peer = Peer::new(vec![
            Reply::new(200, NEW),
            Reply::new(
                404,
                match error {
                    "not found" => MISSING,
                    "server_not_found" => r#"{"error":"server_not_found"}"#,
                    "backup_not_found" => r#"{"error":"backup_not_found"}"#,
                    _ => r#"{"error":"player_not_found"}"#,
                },
            ),
        ]);
        let (code, expected) = if error == "not found" { (1, "unsupported") } else { (4, error) };
        assert_eq!(
            check(peer.run(Some(&peer.pin), &["stop", "one", "--minutes", "3"]), code)["error"],
            expected
        );
        assert_requests(&mut peer, &[PROBE, STOP]);
    }
    let mut peer = Peer::new(vec![Reply::new(404, r#"{"error":"server_not_found"}"#)]);
    assert_eq!(check(peer.run(Some(&peer.pin), &["servers"]), 4)["error"], "server_not_found");
    assert_requests(&mut peer, &[PROBE]);
}

#[test]
fn remote_first_use_requires_matching_trust_then_reuses_saved_pin() {
    let mut peer = Peer::new(vec![
        Reply::new(200, NEW),
        Reply::new(200, "[]"),
        Reply::new(200, NEW),
        Reply::new(200, "[]"),
    ]);
    for trust in [None, Some("0000000000000000000000000000000000000000000000000000000000000000")] {
        let body = check(peer.run(trust, &["servers"]), 9);
        assert_eq!(body["error"], "trust_required");
        assert_eq!(body["fingerprint"], peer.pin);
        assert!(fs::read_dir(&peer.config).unwrap().next().is_none());
    }
    check(peer.run(Some(&peer.pin), &["servers"]), 0);
    let conflict = check(peer.run(Some(&"0".repeat(64)), &["servers"]), 8);
    assert_eq!(conflict["error"], "pin_mismatch");
    assert_eq!(conflict["savedFingerprint"], peer.pin);
    check(peer.run(None, &["servers"]), 0);
    let (seen, connections) = peer.end();
    assert_eq!(connections, 6);
    assert_eq!(
        seen.iter().map(|request| request.line.as_str()).collect::<Vec<_>>(),
        [PROBE, SERVERS, PROBE, SERVERS]
    );
    assert!(seen.iter().all(|request| request.authorization));
}

#[test]
fn remote_pin_mismatch_refuses_before_authorization() {
    let mut peer = Peer::serve(vec![Reply::new(200, NEW)], true, false);
    let first = check(peer.run(Some(&peer.pin), &["servers"]), 8);
    assert_eq!(first["error"], "pin_mismatch");
    assert_eq!(first["savedFingerprint"], peer.pin);
    let new = first["fingerprint"].as_str().unwrap();
    assert_eq!(new.len(), 64);
    assert_ne!(new, peer.pin);
    assert_eq!(check(peer.run(Some(new), &["servers"]), 8)["savedFingerprint"], peer.pin);
    let (seen, connections) = peer.end();
    assert_eq!(connections, 2);
    assert_eq!(seen.len(), 1, "{seen:?}");
    assert!(seen[0].authorization);
}

#[test]
fn remote_old_peer_requires_minutes_before_sending_a_stop() {
    let mut peer = Peer::new(vec![
        Reply::new(404, MISSING),
        Reply::new(200, OLD_HELP),
        Reply::new(200, OLD_STATUS),
    ]);
    assert_eq!(check(peer.run(Some(&peer.pin), &["stop", "one"]), 2)["error"], "invalid_request");
    assert_requests(&mut peer, &[PROBE, HELP, STATUS]);
}

#[test]
fn remote_plain_http_is_refused_without_connecting() {
    let mut peer = Peer::serve(vec![Reply::new(401, r#"{"error":"unauthorized"}"#)], false, true);
    let body = check(peer.run(None, &["servers"]), 2);
    assert_eq!(body["error"], "local_transport_required");
    let message = body["message"].as_str().unwrap();
    assert!(message.contains("https://"));
    assert!(message.contains("without --host"));
    let (seen, connections) = peer.end();
    assert_eq!(connections, 0);
    assert!(seen.is_empty());
}

#[test]
fn remote_saved_pin_refuses_changed_host_id_before_mutating() {
    let changed = NEW.replace("\"fixture\"", "\"other-fixture\"");
    for response in [Reply::new(200, changed), Reply::new(404, MISSING)] {
        let mut peer = Peer::new(vec![Reply::new(200, NEW), Reply::new(200, "[]"), response]);
        check(peer.run(Some(&peer.pin), &["servers"]), 0);
        let body = check(peer.run(None, &["stop", "one", "--minutes", "1"]), 10);
        assert_eq!(body["error"], "host_changed");
        assert_requests(&mut peer, &[PROBE, SERVERS, PROBE]);
    }
}

#[cfg(target_os = "linux")]
#[test]
fn remote_pin_file_is_owner_only() {
    use std::os::unix::fs::PermissionsExt;

    let mut peer = Peer::new(vec![Reply::new(200, NEW), Reply::new(200, "[]")]);
    check(peer.run(Some(&peer.pin), &["servers"]), 0);
    let pins = peer.config.join("ark-server-hub").join("host-pins");
    let files = fs::read_dir(pins).unwrap().map(|entry| entry.unwrap().path()).collect::<Vec<_>>();
    assert_eq!(files.len(), 2);
    for file in files {
        assert_eq!(fs::metadata(&file).unwrap().permissions().mode() & 0o777, 0o600);
        if file.extension().is_some_and(|ext| ext == "host-id") {
            assert_eq!(fs::read_to_string(&file).unwrap(), "fixture");
        } else {
            assert_eq!(fs::read_to_string(file).unwrap(), peer.pin);
        }
    }
    assert_requests(&mut peer, &[PROBE, SERVERS]);
}

#[test]
fn remote_new_host_kill_and_backup_use_host_routes_with_request_ids() {
    let caps = NEW.replace(
        r#""restartCountdownMinutes":1,"#,
        r#""restartCountdownMinutes":1,"kill":1,"backupCreate":1,"#,
    );
    let plan = r#"{"hostId":"fixture","plan":{"id":"plan-kill","operation":"kill","warnings":[],
        "targets":{"profileId":"one","name":"One","state":"running","playersOnline":0}}}"#;
    let mut peer = Peer::new(vec![
        Reply::new(200, caps.clone()),
        Reply::new(200, plan),
        Reply::new(202, r#"{"hostId":"fixture","jobId":"job-kill"}"#),
        Reply::new(200, caps),
        Reply::new(202, r#"{"hostId":"fixture","jobId":"job-backup"}"#),
    ]);
    assert_eq!(
        check(peer.run(Some(&peer.pin), &["kill", "one", "--yes", "--confirm", "One"]), 0)["jobId"],
        "job-kill"
    );
    assert_eq!(check(peer.run(None, &["backup", "one"]), 0)["jobId"], "job-backup");
    let seen = assert_requests(
        &mut peer,
        &[
            PROBE,
            "POST /api/host/1/profiles/one/kill/preview HTTP/1.1",
            "POST /api/host/1/profiles/one/kill/execute HTTP/1.1",
            PROBE,
            "POST /api/host/1/profiles/one/backups/create HTTP/1.1",
        ],
    );
    let body = |index: usize| serde_json::from_slice::<Value>(&seen[index].body).unwrap();
    assert_eq!(body(1), json!({"hostId":"fixture"}));
    assert_eq!(body(2)["planId"], "plan-kill");
    assert_eq!(body(4)["kind"], "full");
    for index in [2, 4] {
        assert_eq!(body(index)["hostId"], "fixture");
        assert_eq!(body(index)["requestId"].as_str().unwrap().len(), 32);
    }
}

#[test]
fn remote_pre_port_kill_keeps_its_v1_path_and_confirmation() {
    let mut peer = Peer::new(vec![
        Reply::new(404, MISSING),
        Reply::new(200, OLD_HELP),
        Reply::new(200, OLD_STATUS),
        Reply::new(200, "{}"),
        Reply::new(404, MISSING),
        Reply::new(200, OLD_HELP),
        Reply::new(200, r#"{"apiVersion":"v1"}"#),
    ]);
    check(peer.run(Some(&peer.pin), &["kill", "one", "--yes"]), 0);
    // A host without protocol negotiation is read-only: nothing is sent after its status.
    assert_eq!(check(peer.run(None, &["kill", "one", "--yes"]), 1)["error"], "unsupported");
    let seen = assert_requests(
        &mut peer,
        &[PROBE, HELP, STATUS, "POST /api/v1/servers/one/kill HTTP/1.1", PROBE, HELP, STATUS],
    );
    assert_eq!(serde_json::from_slice::<Value>(&seen[3].body).unwrap(), json!({"confirm":"one"}));
}

#[test]
fn remote_mcp_resends_a_lost_host_reply_under_the_same_request_id() {
    let caps = NEW.replace(r#""restartCountdownMinutes":1"#, r#""restartCountdownMinutes":1,"start":1"#);
    let mut peer = Peer::new(vec![
        Reply::new(200, caps),
        Reply::new(0, ""),
        Reply::new(202, r#"{"hostId":"fixture","jobId":"job-1","result":"started"}"#),
    ]);
    let results = peer.mcp(Some(&peer.pin.clone()), &[("start_server", json!({"id": "one"}))]);
    assert_eq!(results[0]["isError"], false, "{}", results[0]);
    assert_eq!(results[0]["structuredContent"]["jobId"], "job-1");
    let start = "POST /api/host/1/profiles/one/start HTTP/1.1";
    let seen = assert_requests(&mut peer, &[PROBE, start, start]);
    let first: Value = serde_json::from_slice(&seen[1].body).unwrap();
    assert_eq!(first["hostId"], "fixture");
    assert_eq!(first["requestId"].as_str().unwrap().len(), 32);
    assert_eq!(seen[1].body, seen[2].body);
}

#[test]
fn remote_mcp_pairs_only_with_the_trusted_pin_and_refuses_a_changed_key() {
    let mut peer = Peer::serve(vec![Reply::new(200, NEW)], true, false);
    let wrong = "0".repeat(64);
    let refused = peer.mcp(Some(&wrong), &[("list_servers", json!({}))]);
    assert_eq!(refused[0]["structuredContent"]["error"], "trust_required");
    assert_eq!(refused[0]["structuredContent"]["fingerprint"], peer.pin);
    assert!(fs::read_dir(&peer.config).unwrap().next().is_none());
    // The pinned key is accepted for the probe. The host then presents another key, which is refused
    // before the credential is sent, on this call and the next.
    let pin = peer.pin.clone();
    let results = peer.mcp(Some(&pin), &[("list_servers", json!({})), ("get_server", json!({"id": "one"}))]);
    for result in results {
        assert_eq!(result["isError"], true);
        assert_eq!(result["structuredContent"]["error"], "pin_mismatch");
        assert_eq!(result["structuredContent"]["savedFingerprint"], pin);
    }
    let (seen, connections) = peer.end();
    assert_eq!(connections, 4);
    assert_eq!(seen.iter().map(|request| request.line.as_str()).collect::<Vec<_>>(), [PROBE]);
}

#[test]
fn remote_mcp_wait_survives_a_lost_job_read_without_sending_the_backup_again() {
    let caps = NEW.replace(
        r#""restartCountdownMinutes":1"#,
        r#""restartCountdownMinutes":1,"backupCreate":1,"jobs":1"#,
    );
    let mut peer = Peer::new(vec![
        Reply::new(200, caps),
        Reply::new(202, r#"{"hostId":"fixture","jobId":"job-b"}"#),
        Reply::new(0, ""),
        Reply::new(200, r#"{"hostId":"fixture","job":{"id":"job-b","state":"succeeded"}}"#),
    ]);
    let results = peer.mcp(Some(&peer.pin.clone()), &[("backup_server", json!({"id": "one", "wait": true}))]);
    assert_eq!(results[0]["isError"], false, "{}", results[0]);
    assert_eq!(results[0]["structuredContent"]["job"]["state"], "succeeded");
    let read = "GET /api/host/1/jobs/job-b HTTP/1.1";
    assert_requests(
        &mut peer,
        &[PROBE, "POST /api/host/1/profiles/one/backups/create HTTP/1.1", read, read],
    );
}

#[test]
fn remote_mcp_start_with_both_replies_lost_reports_its_request_id() {
    let caps = NEW.replace(r#""restartCountdownMinutes":1"#, r#""restartCountdownMinutes":1,"start":1"#);
    let mut peer = Peer::new(vec![Reply::new(200, caps), Reply::new(0, ""), Reply::new(0, "")]);
    let results = peer.mcp(Some(&peer.pin.clone()), &[("start_server", json!({"id": "one"}))]);
    let body = &results[0]["structuredContent"];
    assert_eq!(results[0]["isError"], true, "{}", results[0]);
    assert_eq!(body["outcome"], "unknown");
    assert_eq!(body["id"], "one");
    let start = "POST /api/host/1/profiles/one/start HTTP/1.1";
    let seen = assert_requests(&mut peer, &[PROBE, start, start]);
    let sent: Value = serde_json::from_slice(&seen[1].body).unwrap();
    assert_eq!(sent["requestId"].as_str().unwrap().len(), 32);
    assert_eq!(body["requestId"], sent["requestId"]);
    assert_eq!(seen[1].body, seen[2].body);
}

#[test]
fn remote_client_accepts_responses_above_64kib_and_rejects_above_2mib() {
    let large_padding = "x".repeat(96 * 1024);
    let large_body = json!({"servers": [{"id": "one", "name": large_padding}]}).to_string();
    assert!(large_body.len() > 64 * 1024);

    let mut peer = Peer::new(vec![Reply::new(200, NEW), Reply::new(200, large_body)]);
    let body = check(peer.run(Some(&peer.pin), &["servers"]), 0);
    assert_eq!(body["servers"][0]["id"], "one");
    assert_requests(&mut peer, &[PROBE, SERVERS]);

    let oversized = "y".repeat(2 * 1024 * 1024 + 64);
    let mut peer = Peer::new(vec![Reply::new(200, NEW), Reply::new(200, oversized)]);
    let body = check(peer.run(Some(&peer.pin), &["servers"]), 1);
    assert_eq!(body["error"], "remote_protocol");
    assert_requests(&mut peer, &[PROBE, SERVERS]);
}
