#![cfg(all(target_os = "linux", feature = "headless"))]

use rustls::pki_types::{CertificateDer, ServerName};
use serde_json::{json, Value};
use std::{
    fs,
    io::{self, BufRead, BufReader, Read, Write},
    net::{Ipv4Addr, TcpListener, TcpStream},
    os::unix::{
        fs::{symlink, PermissionsExt},
        net::UnixStream,
        process::CommandExt,
    },
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::Arc,
    thread,
    time::{Duration, Instant},
};

const IDENTITY: &str = "/api/host/1/identity";
const MINT: &str = "/api/host/1/operator-keys";
const PROFILES: &str = "/api/host/1/profiles";
const CAPABILITIES: &str = "/api/host/capabilities";

#[cfg(target_os = "linux")]
#[test]
fn the_shipped_hub_unit_allows_contained_opens() {
    let unit = include_str!("../packaging/linux/ark-server-hub.service");
    assert_eq!(
        unit.lines().find(|line| line.starts_with("RestrictSUIDSGID=")),
        Some("RestrictSUIDSGID=no"),
        "systemd filters openat2 when RestrictSUIDSGID is enabled"
    );
}

struct Fixture {
    dir: PathBuf,
    exe: PathBuf,
    uid: u32,
    gid: u32,
}

impl Fixture {
    fn new() -> Self {
        let dir = Path::new("/tmp").join(format!("ash-hubd-{}", random_id()));
        fs::create_dir(&dir).unwrap();
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o755)).unwrap();
        let mut exe = PathBuf::from(env!("CARGO_BIN_EXE_ark-server-hubd"));
        // SAFETY: geteuid and getegid take no arguments.
        let (uid, gid) = unsafe { (libc::geteuid(), libc::getegid()) };
        let (uid, gid) = if uid == 0 {
            // The WSL gate can run as root, while hubd refuses root. Use the nobody UID/GID
            // without changing local accounts or making the checkout traversable.
            let accessible = dir.join("hubd");
            fs::copy(exe, &accessible).unwrap();
            fs::set_permissions(&accessible, fs::Permissions::from_mode(0o755)).unwrap();
            exe = accessible;
            (65_534, 65_534)
        } else {
            (uid, gid)
        };
        let fixture = Self { dir, exe, uid, gid };
        for name in ["state", "run"] {
            let dir = fixture.dir.join(name);
            fs::create_dir(&dir).unwrap();
            fs::set_permissions(&dir, fs::Permissions::from_mode(if name == "run" { 0o750 } else { 0o700 })).unwrap();
            std::os::unix::fs::chown(&dir, Some(uid), Some(gid)).unwrap();
        }
        fixture
    }

    fn state(&self) -> PathBuf {
        self.dir.join("state")
    }

    fn socket(&self) -> PathBuf {
        self.dir.join("run/control.sock")
    }

    fn command(&self) -> Command {
        let mut command = Command::new(&self.exe);
        command
            .env("RUNTIME_DIRECTORY", self.dir.join("run"))
            .env("ARK_HUB_TEST_RUN", "1")
            .env("TZ", ":Australia/Sydney")
            .env_remove("STATE_DIRECTORY");
        // SAFETY: geteuid has no arguments.
        if unsafe { libc::geteuid() } == 0 {
            command.uid(self.uid).gid(self.gid);
        }
        command
    }

    fn daemon(&self) -> Command {
        let mut command = self.command();
        command.arg("--data-root").arg(self.state());
        command
    }

    fn start(&self) -> Daemon {
        let mut child = Daemon(self.daemon().stdout(Stdio::null()).stderr(Stdio::piped()).spawn().unwrap());
        until(|| {
            assert!(child.0.try_wait().unwrap().is_none(), "hubd exited before opening the socket");
            UnixStream::connect(self.socket()).is_ok()
        });
        child
    }

    fn request(&self, method: &str, path: &str, body: Value) -> Value {
        self.request_json(method, path, &body.to_string())
    }

    fn request_json(&self, method: &str, path: &str, body: &str) -> Value {
        let mut stream = UnixStream::connect(self.socket()).unwrap();
        stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        writeln!(
            stream,
            r#"{{"v":1,"method":{method:?},"path":{path:?},"body":{body},"source":"cli","client":"hubd integration"}}"#
        )
        .unwrap();
        let mut reply = String::new();
        BufReader::new(stream).read_line(&mut reply).unwrap();
        serde_json::from_str(&reply).unwrap()
    }

    fn write_state(&self, name: &str, bytes: impl AsRef<[u8]>, mode: u32) -> PathBuf {
        let path = self.state().join(name);
        fs::write(&path, bytes).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(mode)).unwrap();
        std::os::unix::fs::chown(&path, Some(self.uid), Some(self.gid)).unwrap();
        path
    }

    fn web_port(&self, enabled: bool) -> u16 {
        let port = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap().local_addr().unwrap().port();
        self.write_state("config.json", json!({"web_port":port, "web_enabled":enabled}).to_string(), 0o600);
        port
    }

    fn mint(&self, set: &str) -> Value {
        let capabilities = self.request("GET", CAPABILITIES, Value::Null);
        self.request(
            "POST",
            MINT,
            json!({
                "hostId":capabilities["body"]["hostId"], "requestId":set, "sets":[set], "expiresInDays":1, "label":set
            }),
        )
    }

    fn https(&self, port: u16, cert: CertificateDer<'static>) -> impl Fn(&str, &str, Option<&str>) -> (u16, Value) {
        let mut roots = rustls::RootCertStore::empty();
        roots.add(cert).unwrap();
        let config = Arc::new(
            rustls::ClientConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
                .with_safe_default_protocol_versions()
                .unwrap()
                .with_root_certificates(roots)
                .with_no_client_auth(),
        );
        let address = (Ipv4Addr::LOCALHOST, port);
        self.listening(port);
        move |method, path, token| {
            let tcp = TcpStream::connect(address).unwrap();
            tcp.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            let client = rustls::ClientConnection::new(config.clone(), ServerName::try_from("localhost").unwrap()).unwrap();
            send(&mut rustls::StreamOwned::new(client, tcp), method, path, token).unwrap()
        }
    }

    /// Waits for the listener a newly active key opens, which also writes its certificate.
    fn listening(&self, port: u16) {
        // The fixture releases its port before hubd can bind it. Allow the listener's
        // 30-second retry if the port was briefly busy during startup.
        let cert = self.state().join("web-certificate.json");
        wait_for(&format!("TLS listener on port {port}"), || {
            cert.is_file() && TcpStream::connect((Ipv4Addr::LOCALHOST, port)).is_ok()
        });
    }

    /// One TLS connection to the listener that trusts its certificate, for several requests.
    fn tls(&self, port: u16) -> rustls::StreamOwned<rustls::ClientConnection, TcpStream> {
        self.listening(port);
        let mut roots = rustls::RootCertStore::empty();
        roots.add(self.certificate()).unwrap();
        let config = rustls::ClientConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_root_certificates(roots)
            .with_no_client_auth();
        let tcp = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).unwrap();
        tcp.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let client = rustls::ClientConnection::new(Arc::new(config), ServerName::try_from("localhost").unwrap()).unwrap();
        rustls::StreamOwned::new(client, tcp)
    }

    fn certificate(&self) -> CertificateDer<'static> {
        let cert: Value = serde_json::from_slice(&fs::read(self.state().join("web-certificate.json")).unwrap()).unwrap();
        let hex = cert["certificate"].as_str().unwrap();
        CertificateDer::from(
            (0..hex.len())
                .step_by(2)
                .map(|i| u8::from_str_radix(&hex[i..i + 2], 16).unwrap())
                .collect::<Vec<_>>(),
        )
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.dir).unwrap();
    }
}

struct Daemon(Child);

impl Drop for Daemon {
    fn drop(&mut self) {
        if self.0.try_wait().unwrap().is_none() {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
}

fn random_id() -> String {
    use ring::rand::{SecureRandom, SystemRandom};
    let mut bytes = [0; 12];
    SystemRandom::new().fill(&mut bytes).unwrap();
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

#[track_caller]
fn until(mut ready: impl FnMut() -> bool) {
    let start = Instant::now();
    while !ready() {
        assert!(start.elapsed() < Duration::from_secs(10), "hubd did not become ready");
        thread::sleep(Duration::from_millis(25));
    }
}

/// `ark-server-hubctl mcp` on stdio. Each request waits for its reply, since calls in flight end with stdin.
struct Mcp {
    child: Child,
    stdin: Option<std::process::ChildStdin>,
    stdout: BufReader<std::process::ChildStdout>,
    next: u64,
}

impl Mcp {
    fn start(mut command: Command) -> Self {
        let mut child = command.arg("mcp").stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().unwrap();
        let stdin = child.stdin.take();
        let stdout = BufReader::new(child.stdout.take().unwrap());
        let mut mcp = Self {
            child,
            stdin,
            stdout,
            next: 0,
        };
        let init = json!({"protocolVersion": "2025-11-25", "capabilities": {}, "clientInfo": {"name": "hubd integration", "version": "1"}});
        assert_eq!(mcp.call("initialize", init)["serverInfo"]["name"], "ark-server-hub");
        let stdin = mcp.stdin.as_mut().unwrap();
        writeln!(stdin, "{}", json!({"jsonrpc": "2.0", "method": "notifications/initialized"})).unwrap();
        mcp
    }

    fn call(&mut self, method: &str, params: Value) -> Value {
        self.next += 1;
        let id = self.next;
        let stdin = self.stdin.as_mut().unwrap();
        writeln!(stdin, "{}", json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params})).unwrap();
        loop {
            let mut line = String::new();
            assert_ne!(
                self.stdout.read_line(&mut line).unwrap(),
                0,
                "MCP ended before replying to {method}"
            );
            let mut message: Value = serde_json::from_str(&line).unwrap();
            assert_eq!(message["jsonrpc"], "2.0", "{method}: {message}");
            if message.get("id").is_none() && message["method"].as_str().is_some_and(|name| name.starts_with("notifications/")) {
                continue;
            }
            // This fixture issues one request at a time. A different reply ID is never pending.
            assert_eq!(message["id"], id, "unexpected reply to {method}: {message}");
            assert!(message.get("error").is_none(), "{method} request {id} failed: {message}");
            assert!(message["result"].is_object(), "missing result for {method}: {message}");
            return message["result"].take();
        }
    }

    fn tool(&mut self, name: &str, arguments: Value) -> Value {
        self.call("tools/call", json!({"name": name, "arguments": arguments}))
    }

    fn end(mut self) {
        drop(self.stdin.take());
        assert!(self.child.wait().unwrap().success());
    }
}

fn hubctl(fixture: &Fixture, exe: &Path, config: &str) -> Command {
    let home = fixture.dir.join(config);
    if !home.exists() {
        fs::create_dir(&home).unwrap();
        fs::set_permissions(&home, fs::Permissions::from_mode(0o700)).unwrap();
        std::os::unix::fs::chown(&home, Some(fixture.uid), Some(fixture.gid)).unwrap();
    }
    let mut command = Command::new(exe);
    // SAFETY: geteuid has no arguments. Match the socket owner, including in the root-run WSL gate.
    if unsafe { libc::geteuid() } == 0 {
        command.uid(fixture.uid).gid(fixture.gid);
    }
    command
        .env("RUNTIME_DIRECTORY", fixture.dir.join("run"))
        .env("XDG_CONFIG_HOME", home)
        .env_remove("ARK_HUB_TOKEN")
        .env_remove("ARK_HUB_TOKEN_FILE");
    command
}

fn send(stream: &mut (impl Read + Write), method: &str, path: &str, token: Option<&str>) -> io::Result<(u16, Value)> {
    send_kept(stream, method, path, token, false).map(|(status, _, body)| (status, body))
}

/// One request; with `keep` the connection is not asked to close. Returns the status, the lowercased
/// Connection header and the body. The reply is read by its length so the connection can take another.
fn send_kept(
    stream: &mut (impl Read + Write),
    method: &str,
    path: &str,
    token: Option<&str>,
    keep: bool,
) -> io::Result<(u16, String, Value)> {
    write!(stream, "{method} {path} HTTP/1.1\r\nHost: localhost\r\n")?;
    if !keep {
        write!(stream, "Connection: close\r\n")?;
    }
    if let Some(token) = token {
        write!(stream, "Authorization: Bearer {token}\r\n")?;
    }
    write!(stream, "Content-Length: 0\r\n\r\n")?;
    stream.flush()?;
    let mut head = Vec::new();
    let mut byte = [0];
    while !head.ends_with(b"\r\n\r\n") {
        stream.read_exact(&mut byte)?;
        head.push(byte[0]);
    }
    let head = String::from_utf8(head).unwrap().to_ascii_lowercase();
    let status = head.split_whitespace().nth(1).unwrap().parse().unwrap();
    let field = |name: &str| {
        head.lines()
            .find_map(|line| line.strip_prefix(name).map(|value| value.trim().to_owned()))
    };
    let mut body = vec![0; field("content-length:").unwrap().parse().unwrap()];
    stream.read_exact(&mut body)?;
    Ok((status, field("connection:").unwrap_or_default(), serde_json::from_slice(&body)?))
}

fn assert_refused_without_writing(fixture: &Fixture, tz: &str, exit: i32) -> String {
    let mut child = Daemon(
        fixture
            .daemon()
            .env("TZ", tz)
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    until(|| child.0.try_wait().unwrap().is_some() || fixture.socket().exists());
    assert!(!fixture.socket().exists(), "hubd opened its socket instead of refusing startup");
    let status = child.0.wait().unwrap();
    let mut stderr = String::new();
    child.0.stderr.take().unwrap().read_to_string(&mut stderr).unwrap();
    assert_eq!(status.code(), Some(exit), "{stderr}");
    assert!(!fixture.state().join("hub.lock").exists());
    assert!(!fixture.socket().exists());
    stderr
}

#[test]
fn invalid_named_zone_exits_with_66_before_writing() {
    let fixture = Fixture::new();
    assert_refused_without_writing(&fixture, "Invalid/ArkHubTest", 66);
    assert_eq!(fs::read_dir(fixture.state()).unwrap().count(), 0);
}

#[test]
fn newer_host_sqlite_and_operator_schemas_exit_with_65_before_writing() {
    let fixture = Fixture::new();
    let dir = fixture.state();
    for (name, text) in [
        ("host.json", r#"{"schemaVersion":2}"#),
        ("operators.json", r#"{"schema":2,"keys":[]}"#),
    ] {
        let path = dir.join(name);
        fs::write(&path, text).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        std::os::unix::fs::chown(&path, Some(fixture.uid), Some(fixture.gid)).unwrap();
        assert_refused_without_writing(&fixture, "Etc/UTC", 65);
        assert_eq!(fs::read_to_string(&path).unwrap(), text);
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 1);
        fs::remove_file(path).unwrap();
    }
    let path = dir.join("host-state.sqlite3");
    let db = rusqlite::Connection::open(&path).unwrap();
    db.pragma_update(None, "user_version", 2).unwrap();
    drop(db);
    std::os::unix::fs::chown(&path, Some(fixture.uid), Some(fixture.gid)).unwrap();
    assert_refused_without_writing(&fixture, "Etc/UTC", 65);
    assert_eq!(fs::read_dir(&dir).unwrap().count(), 1);
}

#[test]
fn an_unresolved_state_directory_exits_with_67() {
    let fixture = Fixture::new();
    let mut daemon = Daemon(
        fixture
            .command()
            .current_dir(&fixture.dir)
            .env("APPDATA", fixture.state())
            .env("LOCALAPPDATA", fixture.state())
            .env_remove("ARK_HUB_TEST_RUN")
            .env_remove("ARK_HUB_DATA_ROOT")
            .env("STATE_DIRECTORY", "relative")
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    until(|| daemon.0.try_wait().unwrap().is_some());
    let status = daemon.0.wait().unwrap();
    let mut stderr = String::new();
    daemon.0.stderr.take().unwrap().read_to_string(&mut stderr).unwrap();
    assert_eq!(status.code(), Some(67), "{stderr}");
    assert!(stderr.contains("STATE_DIRECTORY"));
    assert!(!fixture.socket().exists());
    assert_eq!(fs::read_dir(fixture.state()).unwrap().count(), 0);
}

#[test]
fn group_or_other_writable_state_exits_with_67_before_writing() {
    for mode in [0o770, 0o702] {
        let fixture = Fixture::new();
        fs::set_permissions(fixture.state(), fs::Permissions::from_mode(mode)).unwrap();
        let stderr = assert_refused_without_writing(&fixture, "Etc/UTC", 67);
        assert!(stderr.contains("writable only by its owner"), "{stderr}");
        assert_eq!(fs::read_dir(fixture.state()).unwrap().count(), 0);
    }
}

#[test]
fn symlink_state_directory_exits_with_67_before_writing() {
    let fixture = Fixture::new();
    let directory = fixture.dir.join("real-state");
    fs::rename(fixture.state(), &directory).unwrap();
    symlink(&directory, fixture.state()).unwrap();
    let stderr = assert_refused_without_writing(&fixture, "Etc/UTC", 67);
    assert!(stderr.contains("data folder"), "{stderr}");
    assert_eq!(fs::read_dir(directory).unwrap().count(), 0);
}

#[test]
fn unreadable_or_invalid_operators_exit_with_67_before_writing() {
    for (contents, mode) in [
        (r#"{"schema":1,"keys":[]}"#, 0o000),
        ("{", 0o600),
        (r#"{"schema":1,"keys":false}"#, 0o600),
    ] {
        let fixture = Fixture::new();
        fixture.write_state("operators.json", contents, mode);
        let stderr = assert_refused_without_writing(&fixture, "Etc/UTC", 67);
        assert!(stderr.contains("Operator credentials"), "{stderr}");
        assert_eq!(fs::read_dir(fixture.state()).unwrap().count(), 1);
    }
}

#[test]
fn readable_operators_with_wrong_mode_are_refused_only_at_runtime() {
    let fixture = Fixture::new();
    fixture.write_state("operators.json", r#"{"schema":1,"keys":[]}"#, 0o644);
    let _daemon = fixture.start();
    let reply = fixture.mint("read");
    assert_eq!(reply["body"]["error"], "state_unavailable");
    assert!(reply["body"]["message"].as_str().unwrap().contains("mode 0600"));
}

#[test]
fn active_operator_key_does_not_open_disabled_web_listener() {
    let fixture = Fixture::new();
    let port = fixture.web_port(false);
    let _daemon = fixture.start();
    assert_eq!(fixture.mint("read")["status"], 202);
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline {
        assert!(TcpStream::connect((Ipv4Addr::LOCALHOST, port)).is_err());
        thread::sleep(Duration::from_millis(25));
    }
}

#[test]
fn operate_only_key_can_probe_capabilities_but_cannot_read_profiles() {
    let fixture = Fixture::new();
    let port = fixture.web_port(true);
    let _daemon = fixture.start();
    assert_eq!(fixture.request("GET", IDENTITY, Value::Null)["status"], 200);
    let key = fixture.mint("operate");
    assert_eq!(key["status"], 202);
    let https = fixture.https(port, fixture.certificate());
    let token = key["body"]["token"].as_str();
    assert_eq!(https("GET", CAPABILITIES, token).0, 200);
    assert_eq!(https("GET", PROFILES, token).0, 403);
    assert_eq!(https("GET", "/api/v1/status", token).0, 403);
}

#[test]
fn valid_operator_key_on_forbidden_path_does_not_increment_lockout() {
    let fixture = Fixture::new();
    let port = fixture.web_port(true);
    let _daemon = fixture.start();
    assert_eq!(fixture.request("GET", IDENTITY, Value::Null)["status"], 200);
    let key = fixture.mint("read");
    assert_eq!(key["status"], 202);
    let https = fixture.https(port, fixture.certificate());
    let token = key["body"]["token"].as_str();
    assert_eq!(https("GET", PROFILES, token).0, 200);
    let wrong = "0".repeat(64);
    for _ in 0..4 {
        assert_eq!(https("GET", PROFILES, Some(&wrong)).0, 401);
    }
    for path in ["/outside-api", "/"] {
        let (status, body) = https("GET", path, token);
        assert_eq!(status, 403);
        assert_eq!(body["error"], "permission_required");
    }
    assert_eq!(https("GET", PROFILES, None).0, 401);
    assert_eq!(https("GET", PROFILES, Some(&wrong)).0, 401);
    assert_eq!(https("GET", PROFILES, None).0, 429);
    assert_eq!(https("GET", "/outside-api", token).0, 403);
}

#[test]
fn socket_host_mutation_rejects_duplicate_fields_before_validating_values() {
    let fixture = Fixture::new();
    let _daemon = fixture.start();
    let reply = fixture.request_json(
        "POST",
        "/api/host/1/profiles/unknown/kill/preview",
        r#"{"hostId":null,"hostId":"wrong"}"#,
    );
    assert_eq!(reply["status"], 400);
    assert_eq!(reply["body"]["error"], "invalid_request");
    assert_eq!(reply["body"]["message"], "Body must be a single JSON object with unique fields");
}

#[test]
fn socket_identity_and_single_use_mint_bootstrap_a_pinned_tls_listener() {
    let fixture = Fixture::new();
    let address = (Ipv4Addr::LOCALHOST, 0);
    let port = TcpListener::bind(address).unwrap().local_addr().unwrap().port();
    let address = (Ipv4Addr::LOCALHOST, port);
    let settings = fixture.state().join("config.json");
    fs::write(
        &settings,
        json!({"web_port":port, "web_enabled":true, "web_password":"legacy-plain-example"}).to_string(),
    )
    .unwrap();
    std::os::unix::fs::chown(&settings, Some(fixture.uid), Some(fixture.gid)).unwrap();
    let mut daemon = fixture.start();
    assert!(
        TcpStream::connect(address).is_err(),
        "a stored plaintext web password did not enable TLS"
    );
    let identity = fixture.request("GET", IDENTITY, Value::Null);
    assert_eq!(identity["status"], 200, "{identity}");
    let pin = identity["body"]["spkiSha256"].as_str().unwrap();
    assert_eq!(pin.len(), 64);
    let body = json!({
        "hostId":identity["body"]["hostId"], "requestId":"bootstrap", "sets":["read"], "expiresInDays":1, "label":"Read-only fixture"
    });
    let mut invalid = body.clone();
    invalid["sets"] = json!(["invalid"]);
    assert_eq!(fixture.request("POST", MINT, invalid)["status"], 400);
    let mut invalid = body.clone();
    invalid["unknown"] = json!(true);
    assert_eq!(fixture.request("POST", MINT, invalid)["status"], 400);
    let minted = fixture.request("POST", MINT, body.clone());
    assert_eq!(minted["status"], 202);
    let token = minted["body"]["token"].as_str().unwrap();
    let replay = fixture.request("POST", MINT, body);
    assert_eq!(replay["status"], 202);
    assert_eq!(replay["body"]["id"], minted["body"]["id"]);
    assert!(replay["body"]["token"].is_null());
    let operators = fs::read_to_string(fixture.state().join("operators.json")).unwrap();
    assert!(!operators.contains(token));
    assert_eq!(
        serde_json::from_str::<Value>(&operators).unwrap()["keys"].as_array().unwrap().len(),
        1
    );
    let cert = fixture.certificate();
    let parsed = rustls::server::ParsedCertificate::try_from(&cert).unwrap();
    let digest = ring::digest::digest(&ring::digest::SHA256, parsed.subject_public_key_info().as_ref());
    assert_eq!(pin, digest.as_ref().iter().map(|b| format!("{b:02x}")).collect::<String>());
    let https = fixture.https(port, cert);
    assert_eq!(https("GET", PROFILES, Some(token)).0, 200);
    assert_eq!(
        https("POST", "/api/host/1/profiles/unknown/stop", Some(token)).1["error"],
        "permission_required"
    );
    assert_eq!(https("GET", PROFILES, Some(&"0".repeat(64))).0, 401);
    // The read set also covers the /api/v1 reads that hubctl status and server reads use; v1 changes stay closed.
    assert_eq!(https("GET", "/api/v1/status", Some(token)).0, 200);
    assert_eq!(https("GET", "/api/v1/servers", Some(token)).0, 200);
    assert_eq!(
        https("POST", "/api/v1/servers/unknown/stop", Some(token)).1["error"],
        "permission_required"
    );
    assert_eq!(https("GET", IDENTITY, None), (404, json!({"error":"not found"})));
    assert_eq!(https("POST", MINT, Some(token)), (404, json!({"error":"not found"})));
    let mut tcp = TcpStream::connect(address).unwrap();
    assert_eq!(send(&mut tcp, "GET", PROFILES, None).unwrap().0, 421);
    // With the one wrong key above, five failures reach the lockout.
    for _ in 0..4 {
        assert_eq!(https("GET", PROFILES, Some(&"0".repeat(64))).0, 401);
    }
    assert_eq!(https("GET", PROFILES, None).0, 429);
    assert_eq!(https("GET", PROFILES, Some(&"0".repeat(64))).0, 429);
    assert_eq!(https("GET", PROFILES, Some(token)).0, 200);
    assert_eq!(fixture.request("GET", IDENTITY, Value::Null)["status"], 200);
    let state = fs::read(fixture.state().join("host-state.sqlite3")).unwrap();
    assert!(!state.windows(token.len()).any(|bytes| bytes == token.as_bytes()));
    // SAFETY: This PID belongs to the child we started, and we wait for it below.
    assert_eq!(unsafe { libc::kill(daemon.0.id() as libc::pid_t, libc::SIGTERM) }, 0);
    until(|| daemon.0.try_wait().unwrap().is_some());
    assert!(daemon.0.wait().unwrap().success());
    assert!(!fixture.socket().exists());
}

#[test]
fn operator_keys_are_listed_rotated_and_revoked_over_the_socket_only() {
    let fixture = Fixture::new();
    let port = fixture.web_port(true);
    let _daemon = fixture.start();
    let capabilities = fixture.request("GET", CAPABILITIES, Value::Null)["body"].clone();
    for operation in ["operatorKeys", "operatorKeyCreate", "operatorKeyRevoke", "operatorKeyRotate"] {
        assert_eq!(capabilities["operations"][operation], 1, "{operation}");
    }
    let host = capabilities["hostId"].clone();
    let minted = fixture.request(
        "POST",
        MINT,
        json!({"hostId":host, "requestId":"mint", "sets":["read", "operate"], "expiresInDays":2, "label":"Ops"}),
    );
    assert_eq!(minted["status"], 202, "{minted}");
    let id = minted["body"]["id"].as_str().unwrap().to_owned();
    let first = minted["body"]["token"].as_str().unwrap().to_owned();
    let listed = fixture.request("GET", MINT, Value::Null);
    assert_eq!(listed["status"], 200, "{listed}");
    let keys = listed["body"]["keys"].as_array().unwrap();
    assert_eq!(keys.len(), 1);
    assert_eq!(keys[0]["id"], id.as_str());
    assert_eq!(keys[0]["label"], "Ops");
    assert_eq!(keys[0]["sets"], json!(["read", "operate"]));
    assert!(keys[0]["token"].is_null() && keys[0]["expires"].is_string() && keys[0]["created"].is_string());
    assert!(!listed.to_string().contains(&first));

    fixture.listening(port);
    let https = fixture.https(port, fixture.certificate());
    let (revoke, rotate) = (format!("{MINT}/{id}/revoke"), format!("{MINT}/{id}/rotate"));
    // Over TLS the credential routes do not exist, even for a valid key.
    for (method, path) in [("GET", MINT), ("POST", revoke.as_str()), ("POST", rotate.as_str())] {
        assert_eq!(
            https(method, path, Some(&first)),
            (404, json!({"error":"not found"})),
            "{method} {path}"
        );
    }
    // The operate set reaches the /api/v1 changes, and the advertised API version is unchanged.
    let (status, body) = https("GET", "/api/v1/status", Some(&first));
    assert_eq!((status, &body["apiVersion"]), (200, &json!("v2")), "{body}");
    let (status, body) = https("POST", "/api/v1/servers/unknown/stop", Some(&first));
    assert_eq!((status, &body["error"]), (404, &json!("server_not_found")), "{body}");

    let body = json!({"hostId":host, "requestId":"rotate", "expiresInDays":3});
    let rotated = fixture.request("POST", &rotate, body.clone());
    assert_eq!(rotated["status"], 202, "{rotated}");
    assert_eq!(rotated["body"]["id"], id.as_str());
    let second = rotated["body"]["token"].as_str().unwrap().to_owned();
    assert_eq!(second.len(), 64);
    assert_ne!(second, first);
    assert_eq!(https("GET", PROFILES, Some(&first)).0, 401, "the old token stops at once");
    assert_eq!(https("GET", PROFILES, Some(&second)).0, 200);
    let replay = fixture.request("POST", &rotate, body);
    assert_eq!(replay["status"], 202);
    assert!(replay["body"]["token"].is_null(), "a replay never repeats a token");
    assert_eq!(https("GET", PROFILES, Some(&second)).0, 200, "a replay does not rotate again");
    let stored = fs::read_to_string(fixture.state().join("operators.json")).unwrap();
    assert!(!stored.contains(&first) && !stored.contains(&second));

    // A revocation ends a connection that is being kept open. Another key keeps the listener open.
    let other = fixture.mint("read");
    assert_eq!(other["status"], 202);
    let mut kept = fixture.tls(port);
    let (status, connection, _) = send_kept(&mut kept, "GET", PROFILES, Some(&second), true).unwrap();
    assert_eq!((status, connection.as_str()), (200, "keep-alive"));
    let body = json!({"hostId":host, "requestId":"revoke"});
    let revoked = fixture.request("POST", &revoke, body.clone());
    assert_eq!(revoked["status"], 202, "{revoked}");
    assert_eq!(revoked["body"]["revoked"], true);
    let (status, connection, _) = send_kept(&mut kept, "GET", PROFILES, Some(&second), true).unwrap();
    assert_eq!((status, connection.as_str()), (401, "close"));
    assert_eq!(https("GET", PROFILES, Some(&second)).0, 401);
    assert_eq!(
        fixture.request("POST", &revoke, body)["status"],
        202,
        "a replay returns the same result"
    );
    let again = fixture.request("POST", &revoke, json!({"hostId":host, "requestId":"revoke-again"}));
    assert_eq!(again["body"]["error"], "operation_refused", "{again}");
    let keys = fixture.request("GET", MINT, Value::Null)["body"]["keys"].clone();
    assert_eq!(keys.as_array().unwrap().len(), 1);
    assert_eq!(keys[0]["id"], other["body"]["id"]);
}

#[test]
fn a_kept_tls_connection_serves_several_host_requests() {
    let fixture = Fixture::new();
    let port = fixture.web_port(true);
    let _daemon = fixture.start();
    let key = fixture.mint("read");
    let token = key["body"]["token"].as_str();
    let mut kept = fixture.tls(port);
    for path in [CAPABILITIES, PROFILES, PROFILES] {
        let (status, connection, _) = send_kept(&mut kept, "GET", path, token, true).unwrap();
        assert_eq!((status, connection.as_str()), (200, "keep-alive"), "{path}");
    }
    let (status, connection, body) = send_kept(&mut kept, "GET", "/api/v1/status", token, true).unwrap();
    assert_eq!((status, connection.as_str()), (200, "close"), "{body}");
    // A malformed Bearer value counts as a wrong password toward the address's lockout.
    fixture.listening(port);
    let https = fixture.https(port, fixture.certificate());
    for _ in 0..5 {
        assert_eq!(https("GET", PROFILES, Some("not-a-token")).0, 401);
    }
    assert_eq!(https("GET", PROFILES, Some(&"0".repeat(64))).0, 429);
    assert_eq!(https("GET", PROFILES, token).0, 200, "a valid new key still works");
}

/// Sends a socket request, waits until its change is `done`, then closes the connection without reading the reply.
fn drop_reply(fixture: &Fixture, path: &str, body: &Value, done: impl FnMut() -> bool) {
    let mut stream = UnixStream::connect(fixture.socket()).unwrap();
    writeln!(
        stream,
        r#"{{"v":1,"method":"POST","path":{path:?},"body":{body},"source":"cli","client":"hubd integration"}}"#
    )
    .unwrap();
    wait_for(path, done);
}

/// Like `until`, with room for a loaded machine and the step that did not finish in the message.
fn wait_for(what: &str, mut ready: impl FnMut() -> bool) {
    let start = Instant::now();
    while !ready() {
        assert!(start.elapsed() < Duration::from_secs(60), "{what} did not finish");
        thread::sleep(Duration::from_millis(25));
    }
}

/// The same request again until the first one has finished, then its reply.
fn replay(fixture: &Fixture, path: &str, body: &Value) -> Value {
    let mut reply = Value::Null;
    wait_for(path, || {
        reply = fixture.request("POST", path, body.clone());
        reply["body"]["error"] != "request_in_progress"
    });
    reply
}

#[test]
fn operator_key_changes_whose_reply_was_lost_replay_with_one_effect() {
    let fixture = Fixture::new();
    let _daemon = fixture.start();
    let host = fixture.request("GET", CAPABILITIES, Value::Null)["body"]["hostId"].clone();
    let file = fixture.state().join("operators.json");
    let stored = || serde_json::from_slice::<Value>(&fs::read(&file).unwrap()).unwrap();

    let mint = json!({"hostId":host, "requestId":"lost-mint", "sets":["read"], "expiresInDays":1, "label":"Lost"});
    drop_reply(&fixture, MINT, &mint, || file.exists());
    let minted = replay(&fixture, MINT, &mint);
    assert_eq!(minted["status"], 202, "{minted}");
    assert!(minted["body"]["token"].is_null(), "the lost token is never sent again");
    assert_eq!(stored()["keys"].as_array().unwrap().len(), 1, "one key, not two");
    let id = minted["body"]["id"].as_str().unwrap().to_owned();

    let path = format!("{MINT}/{id}/rotate");
    let rotate = json!({"hostId":host, "requestId":"lost-rotate"});
    let before = stored()["keys"][0]["sha256"].clone();
    drop_reply(&fixture, &path, &rotate, || stored()["keys"][0]["sha256"] != before);
    let rotated = replay(&fixture, &path, &rotate);
    assert_eq!(rotated["status"], 202, "{rotated}");
    assert!(rotated["body"]["token"].is_null());
    let after = stored()["keys"][0]["sha256"].clone();
    assert_eq!(replay(&fixture, &path, &rotate)["status"], 202);
    assert_eq!(stored()["keys"][0]["sha256"], after, "and happened once");

    let path = format!("{MINT}/{id}/revoke");
    let revoke = json!({"hostId":host, "requestId":"lost-revoke"});
    drop_reply(&fixture, &path, &revoke, || stored()["keys"] == json!([]));
    let revoked = replay(&fixture, &path, &revoke);
    assert_eq!(
        revoked["status"], 202,
        "a replay answers with the first result, not a missing key: {revoked}"
    );
    assert_eq!(revoked["body"]["revoked"], true);
    assert_eq!(stored()["keys"], json!([]));
}

#[test]
fn hubctl_mcp_serves_tools_over_the_socket_and_over_pinned_tls() {
    let fixture = Fixture::new();
    let port = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap().local_addr().unwrap().port();
    let address = format!("https://127.0.0.1:{port}");
    let server = json!({"name": "MCP fixture", "endpoint": "mcp-fixture", "tool_access": 2});
    let settings = json!({"web_port": port, "web_enabled": true, "cli_enabled": false, "servers": [server]});
    fixture.write_state("config.json", settings.to_string(), 0o600);

    // Like hubd, hubctl needs an executable outside a root-only checkout when demoted.
    let mut exe = PathBuf::from(env!("CARGO_BIN_EXE_ark-server-hubctl"));
    // SAFETY: geteuid has no arguments.
    if unsafe { libc::geteuid() } == 0 {
        let accessible = fixture.dir.join("ark-server-hubctl");
        fs::copy(&exe, &accessible).unwrap();
        fs::set_permissions(&accessible, fs::Permissions::from_mode(0o755)).unwrap();
        exe = accessible;
    }
    let client = |name: &str| hubctl(&fixture, &exe, name);
    // Client settings start this program, locally or against the paired host.
    let config = |args: &[&str]| -> Value {
        let output = client("client").args(args).output().unwrap();
        assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
        serde_json::from_slice(&output.stdout).unwrap()
    };
    assert_eq!(
        config(&["mcp", "config", "claude-desktop"])["mcpServers"]["ark-server-hub"],
        json!({"command": exe, "args": ["mcp"]})
    );
    assert_eq!(
        config(&["mcp", "config", "cursor", "--host", &address])["mcpServers"]["ark-server-hub"],
        json!({"command": exe, "args": ["--host", address, "mcp"]})
    );

    // With hubd stopped a tool says how to start it.
    let mut offline = Mcp::start(client("client"));
    let result = offline.tool("list_servers", json!({}));
    assert_eq!(result["structuredContent"]["error"], "hub_not_running", "{result}");
    assert!(result["content"][0]["text"]
        .as_str()
        .unwrap()
        .contains("systemctl start ark-server-hub"));
    offline.end();

    let _daemon = fixture.start();
    // This account owns the socket, so it is an administrator: tools work with CLI access off.
    let mut local = Mcp::start(client("client"));
    let tools = local.call("tools/list", json!({}));
    assert!(
        tools["tools"].as_array().unwrap().iter().any(|tool| tool["name"] == "start_server"),
        "{tools}"
    );
    let listed = local.tool("list_servers", json!({}));
    assert_eq!(listed["isError"], false, "{listed}");
    assert_eq!(listed["structuredContent"]["items"][0]["id"], "mcp-fixture", "{listed}");
    assert!(listed["content"][0]["text"].as_str().unwrap().contains("mcp-fixture"), "{listed}");
    local.end();

    // Over TLS with an operator key, pinned to the key the socket reports.
    let identity = fixture.request("GET", IDENTITY, Value::Null);
    let pin = identity["body"]["spkiSha256"].as_str().unwrap().to_owned();
    let minted = fixture.request(
        "POST",
        MINT,
        json!({"hostId": identity["body"]["hostId"], "requestId": "mcp", "sets": ["read", "operate"], "expiresInDays": 1, "label": "mcp"}),
    );
    assert_eq!(minted["status"], 202, "{minted}");
    let token = minted["body"]["token"].as_str().unwrap().to_owned();
    fixture.listening(port);
    let remote = |config: &str, trust: &str| {
        let mut command = client(config);
        command.env("ARK_HUB_TOKEN", &token).args(["--host", &address, "--trust", trust]);
        command
    };
    let mut paired = Mcp::start(remote("client", &pin));
    let listed = paired.tool("list_servers", json!({}));
    assert_eq!(listed["isError"], false, "{listed}");
    assert_eq!(listed["structuredContent"]["items"][0]["id"], "mcp-fixture", "{listed}");
    assert!(listed["content"][0]["text"].as_str().unwrap().contains("mcp-fixture"), "{listed}");
    let status = paired.tool("get_server", json!({"id": "mcp-fixture"}));
    assert_eq!(status["isError"], false, "{status}");
    assert_eq!(status["structuredContent"]["id"], "mcp-fixture", "{status}");
    // A force stop still needs the server id as confirmation, checked before anything is sent.
    let refused = paired.tool("stop_server", json!({"id": "mcp-fixture", "minutes": 0}));
    assert_eq!(refused["structuredContent"]["error"], "invalid_arguments", "{refused}");
    paired.end();

    // Another pin is refused before the key is sent, and nothing is saved.
    let mut wrong = Mcp::start(remote("other-client", &"0".repeat(64)));
    let refused = wrong.tool("list_servers", json!({}));
    assert_eq!(refused["structuredContent"]["error"], "trust_required", "{refused}");
    assert_eq!(refused["structuredContent"]["fingerprint"], pin);
    wrong.end();
    assert!(fs::read_dir(fixture.dir.join("other-client")).unwrap().next().is_none());
}
