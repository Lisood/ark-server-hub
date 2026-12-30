//! Pinned HTTPS transport for hubctl's remote mode.
pub mod download;
use std::fmt;
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{IpAddr, SocketAddr, TcpStream, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::{verify_tls12_signature, verify_tls13_signature, WebPkiSupportedAlgorithms};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{DigitallySignedStruct, SignatureScheme};
use serde::Deserialize;
use serde_json::{json, Value};

use crate::host::capabilities::CapabilityDocument;

const PROBE: &str = "/api/host/capabilities";
const STATUS: &str = "/api/v1/status";
const HELP: &str = "/api/v1/help";
const COUNTDOWN: &str = "restartCountdownMinutes";
const REQUEST_LIMIT: usize = 64 * 1024;
const RESPONSE_LIMIT: usize = 2 * 1024 * 1024;
const HEADER_LINES: usize = 64;
const IO_LIMIT: Duration = Duration::from_secs(10);
const TOKEN_LIMIT: usize = 4096;

#[derive(Debug)]
pub struct Error {
    pub exit: u8,
    pub body: Value,
}

impl Error {
    pub fn new(exit: u8, code: &str, message: impl Into<String>) -> Self {
        Self {
            exit,
            body: json!({"error":code,"message":message.into()}),
        }
    }

    fn invalid(message: impl Into<String>) -> Self {
        Self::new(2, "invalid_request", message)
    }

    fn protocol(message: impl Into<String>) -> Self {
        Self::new(1, "remote_protocol", message)
    }

    fn pin_store(error: io::Error) -> Self {
        Self::new(1, "pin_store", format!("Could not use saved host pin: {error}"))
    }

    fn mismatch(saved: &str, fingerprint: &str, pin_path: &Path) -> Self {
        let mut error = Self::new(
            8,
            "pin_mismatch",
            format!(
                "Host public key pin mismatch. Expected SPKI SHA-256 {saved}. Received SPKI SHA-256 {fingerprint}. A legacy host can change its key when it reissues its certificate. Verify the new pin independently before removing {} to pair again.",
                pin_path.display()
            ),
        );
        error.body["savedFingerprint"] = json!(saved);
        error.body["fingerprint"] = json!(fingerprint);
        error.body["pinFile"] = json!(pin_path.to_string_lossy());
        error
    }

    fn trust_required(fingerprint: &str) -> Self {
        let mut error = Self::new(
            9,
            "trust_required",
            format!("Host public key SHA-256: {fingerprint}. Verify it independently and run again with --trust {fingerprint}."),
        );
        error.body["fingerprint"] = json!(fingerprint);
        error
    }

    fn host_changed(path: &Path) -> Self {
        Self::new(
            10,
            "host_changed",
            format!(
                "Host identity changed. Verify the Hub independently before removing {} to pair its identity again.",
                path.display()
            ),
        )
    }
}

impl From<io::Error> for Error {
    fn from(error: io::Error) -> Self {
        match error.kind() {
            io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock => Self::new(5, "timeout", "Timed out waiting for the remote Hub"),
            kind => {
                let mut failure = Self::new(1, "remote_connection", format!("Remote Hub connection failed: {error}"));
                // Nothing listens at that address: the desktop says "service not running" instead of retrying blind.
                if kind == io::ErrorKind::ConnectionRefused {
                    failure.body["refused"] = json!(true);
                }
                failure
            }
        }
    }
}

#[derive(Debug)]
struct PinMismatch {
    saved: String,
    presented: String,
}

impl fmt::Display for PinMismatch {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("host public key changed")
    }
}

impl std::error::Error for PinMismatch {}

fn handshake_error(error: io::Error, pin_path: &Path) -> Error {
    if let Some(rustls::Error::Other(rustls::OtherError(error))) = error.get_ref().and_then(|error| error.downcast_ref()) {
        if let Some(pin) = error.downcast_ref::<PinMismatch>() {
            return Error::mismatch(&pin.saved, &pin.presented, pin_path);
        }
    }
    error.into()
}

fn fingerprint(cert: &CertificateDer<'_>) -> Result<String, rustls::Error> {
    let spki = rustls::server::ParsedCertificate::try_from(cert)?.subject_public_key_info();
    Ok(sha256(spki.as_ref()))
}

fn sha256(bytes: &[u8]) -> String {
    crate::secure::to_hex(ring::digest::digest(&ring::digest::SHA256, bytes).as_ref())
}

#[derive(Debug)]
struct Verifier {
    saved: Option<String>,
    algorithms: WebPkiSupportedAlgorithms,
}

impl ServerCertVerifier for Verifier {
    fn verify_server_cert(
        &self,
        cert: &CertificateDer<'_>,
        _: &[CertificateDer<'_>],
        _: &ServerName<'_>,
        _: &[u8],
        _: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        let presented = fingerprint(cert)?;
        if let Some(saved) = &self.saved {
            if *saved != presented {
                return Err(rustls::Error::Other(rustls::OtherError(Arc::new(PinMismatch {
                    saved: saved.clone(),
                    presented,
                }))));
            }
        }
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        msg: &[u8],
        cert: &CertificateDer<'_>,
        sig: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls12_signature(msg, cert, sig, &self.algorithms)
    }

    fn verify_tls13_signature(
        &self,
        msg: &[u8],
        cert: &CertificateDer<'_>,
        sig: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls13_signature(msg, cert, sig, &self.algorithms)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.algorithms.supported_schemes()
    }
}

struct Endpoint {
    authority: String,
    name: ServerName<'static>,
    host: String,
    port: u16,
}

impl Endpoint {
    fn parse(address: &str) -> Result<Self, Error> {
        if address.get(..7).is_some_and(|scheme| scheme.eq_ignore_ascii_case("http://")) {
            return Err(Error::new(
                2,
                "local_transport_required",
                "Use https:// for a remote Hub, or run hubctl without --host for this PC's local endpoint",
            ));
        }
        let address = if address.get(..8).is_some_and(|scheme| scheme.eq_ignore_ascii_case("https://")) {
            &address[8..]
        } else {
            address
        };
        let address = address.strip_suffix('/').unwrap_or(address);
        let invalid = || Error::invalid("Use --host https://HOST:PORT, with brackets around an IPv6 address");
        let (host, port) = if let Some(address) = address.strip_prefix('[') {
            let (host, port) = address.split_once("]:").ok_or_else(invalid)?;
            let host = host.parse::<std::net::Ipv6Addr>().map_err(|_| invalid())?;
            (host.to_string(), port)
        } else {
            let (host, port) = address.split_once(':').ok_or_else(invalid)?;
            (host.to_ascii_lowercase(), port)
        };
        let port = port.parse::<u16>().ok().filter(|port| *port != 0).ok_or_else(invalid)?;
        let name = ServerName::try_from(host.clone()).map_err(|_| invalid())?;
        let authority = match host.parse::<IpAddr>() {
            Ok(address) => SocketAddr::new(address, port).to_string(),
            Err(_) => format!("{host}:{port}"),
        };
        Ok(Self {
            authority,
            name,
            host,
            port,
        })
    }

    fn connect(&self) -> Result<Deadline, Error> {
        let ends = Instant::now() + IO_LIMIT;
        let addresses = match self.host.parse::<IpAddr>() {
            Ok(ip) => vec![SocketAddr::new(ip, self.port)],
            Err(_) => {
                let host = self.host.clone();
                let port = self.port;
                let (resolved, result) = mpsc::sync_channel(1);
                std::thread::Builder::new().name("hubctl DNS".into()).spawn(move || {
                    let addresses = (host.as_str(), port).to_socket_addrs().map(|addresses| addresses.collect());
                    let _ = resolved.send(addresses);
                })?;
                result
                    .recv_timeout(IO_LIMIT)
                    .map_err(|_| io::Error::from(io::ErrorKind::TimedOut))??
            }
        };
        let mut error = io::Error::new(io::ErrorKind::NotFound, "No addresses for the remote Hub");
        for address in addresses {
            match TcpStream::connect_timeout(&address, time_left(ends)?) {
                Ok(stream) => return Ok(Deadline { stream, ends }),
                Err(failure) => error = failure,
            }
        }
        Err(error.into())
    }
}

fn config_home() -> Result<PathBuf, Error> {
    #[cfg(windows)]
    let path = std::env::var_os("APPDATA").map(|dir| PathBuf::from(dir).join("ArkServerHub"));
    #[cfg(not(windows))]
    let path = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .or_else(|| std::env::var_os("HOME").map(|dir| PathBuf::from(dir).join(".config")))
        .map(|dir| dir.join("ark-server-hub"));
    path.filter(|path| path.is_absolute())
        .ok_or_else(|| Error::invalid("Could not locate the per-user config folder"))
}

fn valid_pin(pin: &str) -> bool {
    pin.len() == 64 && pin.bytes().all(|byte| byte.is_ascii_hexdigit())
}

#[cfg(target_os = "linux")]
fn pin_dir(path: &Path, create: bool) -> io::Result<File> {
    use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};

    if create {
        fs::DirBuilder::new().recursive(true).mode(0o700).create(path)?;
    }
    let dir = fs::OpenOptions::new()
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .read(true)
        .open(path)?;
    // SAFETY: geteuid has no pointer arguments and does not change process state.
    let user = unsafe { libc::geteuid() };
    let meta = dir.metadata()?;
    if meta.uid() != user || meta.mode() & 0o077 != 0 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "host-pins directory needs owner-only access",
        ));
    }
    Ok(dir)
}

#[cfg(target_os = "linux")]
fn open_pin(path: &Path) -> io::Result<File> {
    use std::os::fd::AsFd;
    use std::os::unix::fs::MetadataExt;

    let dir = pin_dir(path.parent().unwrap(), false)?;
    let pin = crate::linux::fs::open_regular(dir.as_fd(), Path::new(path.file_name().unwrap()))?;
    let meta = pin.metadata()?;
    // SAFETY: geteuid has no pointer arguments.
    if meta.mode() & 0o777 != 0o600 || meta.uid() != unsafe { libc::geteuid() } {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "saved host pin needs mode 0600 and owner match",
        ));
    }
    Ok(pin)
}

#[cfg(not(target_os = "linux"))]
fn open_pin(path: &Path) -> io::Result<File> {
    File::open(path)
}

fn load_pairing_value(path: &Path, limit: usize) -> Result<Option<String>, Error> {
    let file = match open_pin(path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(Error::pin_store(error)),
    };
    let mut value = String::new();
    file.take((limit + 1) as u64).read_to_string(&mut value).map_err(Error::pin_store)?;
    if value.is_empty() || value.len() > limit {
        return Err(Error::pin_store(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid saved host pairing value",
        )));
    }
    Ok(Some(value))
}

fn load_pin(path: &Path) -> Result<Option<String>, Error> {
    let Some(pin) = load_pairing_value(path, 64)? else {
        return Ok(None);
    };
    if !valid_pin(&pin) {
        return Err(Error::pin_store(io::Error::new(io::ErrorKind::InvalidData, "invalid host pin")));
    }
    Ok(Some(pin.to_ascii_lowercase()))
}

fn check_host_id(path: &Path, host_id: Option<&str>) -> Result<(), Error> {
    if host_id == Some("") {
        return Err(Error::protocol("Remote capability document has an empty hostId"));
    }
    if let Some(saved) = load_pairing_value(path, REQUEST_LIMIT)? {
        return if Some(saved.as_str()) == host_id {
            Ok(())
        } else {
            Err(Error::host_changed(path))
        };
    }
    if let Some(host_id) = host_id {
        if let Err(error) = create_pin(path, host_id) {
            return match load_pairing_value(path, REQUEST_LIMIT)? {
                Some(saved) if saved == host_id => Ok(()),
                Some(_) => Err(Error::host_changed(path)),
                None => Err(Error::pin_store(error)),
            };
        }
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn create_pin(path: &Path, pin: &str) -> io::Result<()> {
    use std::os::fd::AsFd;

    let dir = pin_dir(path.parent().unwrap(), true)?;
    crate::linux::fs::create_file(dir.as_fd(), path.file_name().unwrap(), pin.as_bytes(), 0o600)
}

#[cfg(not(target_os = "linux"))]
fn create_pin(path: &Path, pin: &str) -> io::Result<()> {
    // Inherit the per-user AppData ACL. Publish without replacement so a simultaneous pairing cannot silently overwrite a pin.
    use ring::rand::{SecureRandom, SystemRandom};

    let parent = path.parent().unwrap();
    fs::create_dir_all(parent)?;
    let mut nonce = [0u8; 16];
    SystemRandom::new()
        .fill(&mut nonce)
        .map_err(|_| io::Error::other("Could not generate pin staging name"))?;
    let staged = parent.join(format!(".{}.tmp", crate::secure::to_hex(&nonce)));
    let mut file = fs::OpenOptions::new().create_new(true).write(true).open(&staged)?;
    let written = file.write_all(pin.as_bytes()).and_then(|()| file.sync_all());
    drop(file);
    let result = written.and_then(|()| crate::paths::rename_new(&staged, path));
    if result.is_err() {
        let _ = fs::remove_file(staged);
    }
    result
}

/// Forgets the key and the Hub identity remembered for `address`, so the next connection compares them again.
/// Kept while one of `others` is the same address under another name.
pub fn forget(dir: &Path, address: &str, others: &[&str]) -> Result<(), Error> {
    let pin = |address: &str| Client::new(address, None).map(|client| client.with_pin_dir(dir).pin_path);
    let path = pin(address)?;
    if others.iter().any(|other| pin(other).is_ok_and(|other| other == path)) {
        return Ok(());
    }
    let (Some(folder), Some(name)) = (path.parent(), path.file_name().and_then(|name| name.to_str())) else {
        return Ok(());
    };
    let entries = match fs::read_dir(folder) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(Error::pin_store(error)),
    };
    let identities = entries
        .flatten()
        .filter(|entry| entry.file_name().to_str().is_some_and(|file| file.starts_with(&format!("{name}."))))
        .map(|entry| entry.path());
    // The key last: while anything is left behind, the host still counts as known.
    for file in identities.chain([path.clone()]) {
        match fs::remove_file(file) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(Error::pin_store(error)),
            _ => {}
        }
    }
    Ok(())
}

/// The permission sets a Linux host's access key can hold, all of which another desktop needs.
pub const KEY_SETS: &[&str] = &[
    "read",
    "operate",
    "configure",
    "files",
    "credentials",
    "host",
    "backuplist",
    "backupdownload",
    "backupverify",
    "backuprestore",
    "backupprune",
    "backupwipe",
];

/// How long the key made with `key_command` works: the longest a host allows.
pub const KEY_DAYS: u64 = 365;

/// The command that makes an access key for another desktop on a Linux host.
pub fn key_command() -> String {
    format!(
        "sudo -u arkhub ark-server-hubctl key create --sets {} --days {KEY_DAYS} --label second-pc",
        KEY_SETS.join(",")
    )
}

fn valid_token(token: &str) -> Result<(), Error> {
    if token.is_empty() || token.len() > TOKEN_LIMIT || !token.bytes().all(|byte| byte.is_ascii_graphic()) {
        return Err(Error::invalid("The Hub token must contain only visible ASCII characters"));
    }
    Ok(())
}

fn credential() -> Result<String, Error> {
    let token = match (std::env::var("ARK_HUB_TOKEN"), std::env::var_os("ARK_HUB_TOKEN_FILE")) {
        (Ok(token), None) => token,
        (Err(std::env::VarError::NotPresent), Some(path)) => {
            let mut token = String::new();
            File::open(path)
                .and_then(|file| file.take(TOKEN_LIMIT as u64 + 1).read_to_string(&mut token))
                .map_err(|error| Error::invalid(format!("Could not read ARK_HUB_TOKEN_FILE: {error}")))?;
            if token.len() > TOKEN_LIMIT {
                return Err(Error::invalid("ARK_HUB_TOKEN_FILE is too large"));
            }
            token.trim_end_matches(['\r', '\n']).to_owned()
        }
        _ => return Err(Error::invalid("Set exactly one of ARK_HUB_TOKEN or ARK_HUB_TOKEN_FILE")),
    };
    valid_token(&token)?;
    Ok(token)
}

fn time_left(ends: Instant) -> io::Result<Duration> {
    let left = ends.saturating_duration_since(Instant::now());
    if left.is_zero() {
        return Err(io::ErrorKind::TimedOut.into());
    }
    Ok(left)
}

struct Deadline {
    stream: TcpStream,
    ends: Instant,
}

impl Read for Deadline {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.stream.set_read_timeout(Some(time_left(self.ends)?))?;
        self.stream.read(buf)
    }
}

impl Write for Deadline {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.stream.set_write_timeout(Some(time_left(self.ends)?))?;
        self.stream.write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.stream.flush()
    }
}

trait TimedStream: Read + Write {
    fn set_budget(&mut self, budget: Duration);
}

impl TimedStream for Deadline {
    fn set_budget(&mut self, budget: Duration) {
        self.ends = Instant::now() + budget;
    }
}

impl TimedStream for rustls::StreamOwned<rustls::ClientConnection, Deadline> {
    fn set_budget(&mut self, budget: Duration) {
        self.sock.set_budget(budget);
    }
}

pub struct Reply {
    pub status: u16,
    pub body: Value,
    retry_after: Option<String>,
}

impl Reply {
    /// An answer that came another way than this client's TLS, such as the Hub's local socket.
    pub fn new(status: u16, body: Value) -> Self {
        Self {
            status,
            body,
            retry_after: None,
        }
    }

    pub fn into_error(mut self) -> Error {
        let code = self.body["error"].as_str();
        let exit = match self.status {
            401 | 403 => 4,
            404 if matches!(code, Some("server_not_found" | "backup_not_found" | "player_not_found")) => 4,
            404 if code == Some("not found") => return Error::new(1, "unsupported", "The remote Hub does not support this operation"),
            408 | 504 => 5,
            409 => 6,
            429 => 7,
            _ => 1,
        };
        if !self.body.is_object() {
            self.body = json!({"error":"remote_protocol","message":format!("Remote Hub returned HTTP {}", self.status)});
        }
        if self.status == 429 {
            if let Some(retry) = self.retry_after {
                let message = self.body["message"]
                    .as_str()
                    .or_else(|| self.body["error"].as_str())
                    .unwrap_or("Rate limited");
                self.body["message"] = json!(format!("{message}. Retry-After: {retry}"));
                self.body["retryAfter"] = json!(retry);
            }
        } else if self.status == 421 {
            if let Some(socket) = self.body["socket"].as_str() {
                self.body["message"] = json!(format!("The plain listener requires the local socket {socket}"));
            }
        }
        Error { exit, body: self.body }
    }

    fn require_ok(self) -> Result<Value, Error> {
        if self.status == 200 {
            Ok(self.body)
        } else {
            Err(self.into_error())
        }
    }
}

fn line_end(line: &[u8]) -> Result<&str, Error> {
    line.strip_suffix(b"\r\n")
        .and_then(|line| std::str::from_utf8(line).ok())
        .ok_or_else(|| Error::protocol("Invalid or oversized remote HTTP headers"))
}

fn read_reply(stream: &mut impl TimedStream, wait: Duration) -> Result<Reply, Error> {
    stream.set_budget(wait);
    let mut line = vec![0];
    stream.read_exact(&mut line)?;
    stream.set_budget(IO_LIMIT);
    let mut reader = BufReader::new(stream);
    let mut headers = reader.by_ref().take(REQUEST_LIMIT as u64 - 1);
    headers.read_until(b'\n', &mut line)?;
    let status = line_end(&line)?
        .strip_prefix("HTTP/1.1 ")
        .and_then(|status| status.split(' ').next())
        .filter(|status| status.len() == 3)
        .and_then(|status| status.parse::<u16>().ok())
        .filter(|status| (200..600).contains(status))
        .ok_or_else(|| Error::protocol("Invalid remote HTTP status"))?;
    let mut length = None;
    let mut retry_after = None;
    for _ in 0..HEADER_LINES {
        line.clear();
        headers.read_until(b'\n', &mut line)?;
        let line = line_end(&line)?;
        if line.is_empty() {
            let mut body = vec![0; length.ok_or_else(|| Error::protocol("Remote reply lacks Content-Length"))?];
            reader.read_exact(&mut body)?;
            let body = match serde_json::from_slice(&body) {
                Ok(body) => body,
                Err(_) if status >= 400 => json!({"error":"remote_http_error","message":String::from_utf8_lossy(&body)}),
                Err(_) => return Err(Error::protocol("Remote Hub sent an invalid JSON reply")),
            };
            return Ok(Reply { status, body, retry_after });
        }
        let (name, value) = line.split_once(':').ok_or_else(|| Error::protocol("Invalid remote HTTP header"))?;
        let value = value.trim();
        if name.eq_ignore_ascii_case("Content-Length") {
            if length.is_some() {
                return Err(Error::protocol("Remote reply has duplicate Content-Length"));
            }
            length = Some(
                value
                    .parse::<usize>()
                    .ok()
                    .filter(|value| *value <= RESPONSE_LIMIT)
                    .ok_or_else(|| Error::protocol("Invalid or oversized remote HTTP body"))?,
            );
        } else if name.eq_ignore_ascii_case("Transfer-Encoding") {
            return Err(Error::protocol("Remote reply uses unsupported Transfer-Encoding"));
        } else if name.eq_ignore_ascii_case("Retry-After") && !value.is_empty() && !value.chars().any(char::is_control) {
            retry_after = Some(value.to_owned());
        }
    }
    Err(Error::protocol("Remote reply has too many HTTP headers"))
}

fn send(
    stream: &mut impl TimedStream,
    authority: &str,
    method: &str,
    path: &str,
    token: &str,
    body: &Value,
    wait: Duration,
) -> Result<Reply, Error> {
    if !matches!(method, "GET" | "POST") || !path.starts_with('/') || !path.bytes().all(|byte| byte.is_ascii_graphic()) {
        return Err(Error::invalid("Invalid remote HTTP request"));
    }
    let body = if body.is_null() { String::new() } else { body.to_string() };
    let head = format!(
        "{method} {path} HTTP/1.1\r\nHost: {authority}\r\nConnection: close\r\nAuthorization: Bearer {token}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n",
        body.len()
    );
    if head.len() + body.len() > REQUEST_LIMIT {
        return Err(Error::invalid("Remote request exceeds 64 KiB"));
    }
    stream.write_all(head.as_bytes())?;
    stream.write_all(body.as_bytes())?;
    stream.flush()?;
    read_reply(stream, wait)
}

#[derive(Deserialize)]
struct Route {
    method: String,
    path: String,
}

impl Route {
    fn matches(&self, method: &str, path: &str) -> bool {
        let mut advertised = self.path.split('?').next().unwrap_or_default().split('/');
        let mut actual = path.split('?').next().unwrap_or_default().split('/');
        self.method == method
            && loop {
                match (advertised.next(), actual.next()) {
                    (None, None) => break true,
                    (Some(pattern), Some(value)) if pattern == value => {}
                    (Some(pattern), Some(value)) => {
                        let Some(part) = pattern.strip_prefix('{').and_then(|pattern| pattern.strip_suffix('}')) else {
                            break false;
                        };
                        if value.is_empty() || (part.contains('|') && !part.split('|').any(|option| option == value)) {
                            break false;
                        }
                    }
                    _ => break false,
                }
            }
    }
}

pub struct Peer {
    legacy_routes: Option<Vec<Route>>,
    legacy_read_only: bool,
    /// The Hub keeps its host API from this access key, which can only read.
    watch_only: bool,
    countdown: Option<Value>,
    capabilities: Option<Value>,
}

impl Peer {
    /// A Hub reached over `/api/v1` alone, by the routes its help lists.
    fn from_help(help: &Value) -> Result<Self, Error> {
        let routes = serde_json::from_value(help["endpoints"].clone())
            .map_err(|error| Error::protocol(format!("Invalid remote HELP response: {error}")))?;
        Ok(Self {
            legacy_routes: Some(routes),
            legacy_read_only: false,
            watch_only: false,
            countdown: None,
            capabilities: None,
        })
    }

    /// The same for an access key set to Watch only.
    pub(crate) fn watching(help: &Value) -> Result<Self, Error> {
        Ok(Self {
            watch_only: true,
            ..Self::from_help(help)?
        })
    }

    /// Why this key gets no change and nothing of the host API, or None for a key that does.
    pub fn watch_only_refusal(&self) -> Option<Error> {
        self.watch_only.then(|| {
            Error::new(
                4,
                "watch_only",
                "This access key is set to Watch only, so it can read servers but not do this. Use a key set to Control. Keys are made on the server PC in App settings, Web page, Access keys.",
            )
        })
    }

    pub fn capabilities(&self) -> Option<&Value> {
        self.capabilities.as_ref()
    }

    pub fn has_operation(&self, operation: &str) -> bool {
        self.capabilities
            .as_ref()
            .and_then(|caps| caps["operations"].get(operation))
            .and_then(Value::as_u64)
            == Some(1)
    }

    pub fn check(&self, method: &str, path: &str) -> Result<(), Error> {
        let listed = path.starts_with("/api/v1/")
            && self
                .legacy_routes
                .as_ref()
                .is_none_or(|routes| routes.iter().any(|route| route.matches(method, path)));
        if let Some(refusal) = self.watch_only_refusal().filter(|_| method != "GET" || !listed) {
            return Err(refusal);
        }
        if self.legacy_read_only && method != "GET" {
            return Err(Error::new(
                1,
                "unsupported",
                "The remote Hub API uses position-based IDs and only supports reads from this client",
            ));
        }
        if !listed {
            return Err(Error::new(
                1,
                "unsupported",
                format!("The remote Hub does not advertise {method} {path}"),
            ));
        }
        Ok(())
    }

    pub fn countdown_minutes(&self) -> Result<u64, Error> {
        self.countdown
            .as_ref()
            .and_then(Value::as_u64)
            .filter(|minutes| *minutes <= 120)
            .ok_or_else(|| Error::invalid("This Hub does not provide restartCountdownMinutes. Supply --minutes"))
    }
}

/// What the reply to a player search in a host's backups says besides its hits, in the words of the desktop's own search.
pub struct SearchNotes {
    /// Why not every backup was searched. A host from before `folder` was sent doesn't say.
    pub folder: Option<&'static str>,
    /// Said instead of hits.
    pub nobody: Option<&'static str>,
    pub unreadable: Option<String>,
}

impl SearchNotes {
    /// `older` is said when nothing was found by a host that doesn't tell how much it looked at.
    pub fn of(reply: &Value, older: &'static str) -> Self {
        let looked = reply["folder"].as_str().unwrap_or_default();
        let unreadable = reply["unreadableArchives"].as_u64().filter(|count| *count > 0);
        let empty = reply["results"].as_array().is_none_or(Vec::is_empty);
        Self {
            folder: match looked {
                "closed" => Some("The backup folder on the server PC can't be opened, so no backup was searched. Connect its drive or network share there, then search again."),
                "partly" => Some("Part of the backup folder on the server PC couldn't be read, so some backups weren't searched. Check its drive or network share there, then search again."),
                _ => None,
            },
            nobody: match looked {
                _ if !empty => None,
                "closed" => None,
                "none" => Some("This server has no backups yet."),
                "partly" => Some("No backup that could be read has anyone by that name or ID. Names only work for players the Hub has seen join, so try the ID."),
                "whole" if unreadable.is_some() => Some("No backup that could be read has anyone by that name or ID. Names only work for players the Hub has seen join, so try the ID."),
                "whole" => Some("No backup has anyone by that name or ID. Names only work for players the Hub has seen join, so try the ID."),
                _ => Some(older),
            },
            unreadable: unreadable.map(|count| format!("{count} backup{} couldn't be read.", if count == 1 { "" } else { "s" })),
        }
    }
}

pub struct Client {
    endpoint: Endpoint,
    trust: Option<String>,
    pin_path: PathBuf,
    /// The desktop's saved operator key. None reads ARK_HUB_TOKEN or ARK_HUB_TOKEN_FILE, as hubctl does.
    token: Option<String>,
}

impl Client {
    pub fn new(address: &str, trust: Option<&str>) -> Result<Self, Error> {
        let endpoint = Endpoint::parse(address)?;
        if trust.is_some_and(|trust| !valid_pin(trust)) {
            return Err(Error::invalid("--trust needs a 64-digit hexadecimal SHA-256 fingerprint"));
        }
        let pin_path = config_home()?.join("host-pins").join(sha256(endpoint.authority.as_bytes()));
        Ok(Self {
            endpoint,
            trust: trust.map(str::to_ascii_lowercase),
            pin_path,
            token: None,
        })
    }

    /// Sends this key instead of the one in the environment.
    pub fn with_token(mut self, token: &str) -> Result<Self, Error> {
        valid_token(token)?;
        self.token = Some(token.to_owned());
        Ok(self)
    }

    /// The two files a connection leaves behind: the accepted key and the identity of the Hub behind it.
    #[cfg(all(test, feature = "desktop"))]
    pub(crate) fn save_pin_for_test(&self) {
        fs::create_dir_all(self.pin_path.parent().unwrap()).unwrap();
        let pin = "a".repeat(64);
        fs::write(&self.pin_path, &pin).unwrap();
        fs::write(self.pin_path.with_extension(format!("{pin}.host-id")), "fixture").unwrap();
    }

    /// Keeps the pins in `dir/host-pins` instead of the per-user config folder, so a desktop with its own data
    /// root never reads or writes the real one.
    pub fn with_pin_dir(mut self, dir: &Path) -> Self {
        let name = self.pin_path.file_name().map(PathBuf::from).unwrap_or_default();
        self.pin_path = dir.join("host-pins").join(name);
        self
    }

    fn request(&self, method: &str, path: &str, body: &Value, wait: Duration) -> Result<(Reply, String), Error> {
        let pin_path = &self.pin_path;
        let saved = load_pin(pin_path)?;
        if let (Some(saved), Some(explicit)) = (&saved, &self.trust) {
            if saved != explicit {
                let mut failure = Error::mismatch(saved, explicit, pin_path);
                failure.body["message"] = json!("The supplied trust pin conflicts with the saved host pin. No connection was made.");
                return Err(failure);
            }
        }
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let verifier = Verifier {
            saved: saved.clone(),
            algorithms: provider.signature_verification_algorithms,
        };
        let config = rustls::ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .map_err(|error| Error::protocol(error.to_string()))?
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(verifier))
            .with_no_client_auth();
        let mut conn = rustls::ClientConnection::new(Arc::new(config), self.endpoint.name.clone())
            .map_err(|error| Error::protocol(error.to_string()))?;
        let mut socket = self.endpoint.connect()?;
        while conn.is_handshaking() {
            conn.complete_io(&mut socket).map_err(|error| handshake_error(error, pin_path))?;
        }
        let pin = if let Some(saved) = saved {
            saved
        } else {
            let cert = conn
                .peer_certificates()
                .and_then(|certs| certs.first())
                .ok_or_else(|| Error::protocol("Remote Hub did not provide a certificate"))?;
            let presented = fingerprint(cert).map_err(|error| Error::protocol(error.to_string()))?;
            if self.trust.as_deref() != Some(presented.as_str()) {
                return Err(Error::trust_required(&presented));
            }
            if let Err(error) = create_pin(pin_path, &presented) {
                // Another CLI may have paired while this connection was handshaking.
                match load_pin(pin_path)? {
                    Some(saved) if saved == presented => {}
                    Some(saved) => return Err(Error::mismatch(&saved, &presented, pin_path)),
                    None => return Err(Error::pin_store(error)),
                }
            }
            presented
        };
        let token = match &self.token {
            Some(token) => token.clone(),
            None => credential()?,
        };
        let mut stream = rustls::StreamOwned::new(conn, socket);
        let reply = send(&mut stream, &self.endpoint.authority, method, path, &token, body, wait)?;
        Ok((reply, pin))
    }

    pub fn probe(&self, need_countdown: bool) -> Result<Peer, Error> {
        self.probe_peer(need_countdown, true)
    }

    /// For a caller that works through the host API alone: a Watch only key is refused at once.
    pub fn probe_host(&self) -> Result<Peer, Error> {
        self.probe_peer(false, false)
    }

    fn probe_peer(&self, need_countdown: bool, over_v1: bool) -> Result<Peer, Error> {
        let (reply, pin) = self.request("GET", PROBE, &Value::Null, IO_LIMIT)?;
        // The sidecar belongs to the key that authenticated this probe. Existing pin files stay readable.
        let id_path = self.pin_path.with_extension(format!("{pin}.host-id"));
        let watching = over_v1 && reply.status == 403 && reply.body["error"] == "watch_only";
        if watching || reply.status == 404 && reply.body["error"] == "not found" {
            // This key isn't told the host ID, so there is none to compare. The saved one stays for a key that is, and
            // the TLS key it belongs to was matched above.
            if !watching {
                check_host_id(&id_path, None)?;
            }
            let help = self.request("GET", HELP, &Value::Null, IO_LIMIT)?.0.require_ok()?;
            if watching {
                // The version and the countdown matter only to a change, which this key can't make.
                return Peer::watching(&help);
            }
            let mut peer = Peer::from_help(&help)?;
            peer.check("GET", STATUS)?;
            let status = self.request("GET", STATUS, &Value::Null, IO_LIMIT)?.0.require_ok()?;
            peer.legacy_read_only = match status["apiVersion"].as_str() {
                Some("v2") => false,
                Some("v1") => true,
                _ => return Err(Error::protocol("Unrecognized remote Hub API version")),
            };
            peer.countdown = status.get(COUNTDOWN).cloned();
            return Ok(peer);
        }
        let body = reply.require_ok()?;
        let document = CapabilityDocument::parse_for_read(&body.to_string(), &[COUNTDOWN])
            .map_err(|error| Error::protocol(format!("Invalid remote capability document: {error}")))?;
        check_host_id(&id_path, Some(&document.host_id))?;
        let countdown = if need_countdown && document.operations.get(COUNTDOWN) == Some(&1) {
            self.request("GET", STATUS, &Value::Null, IO_LIMIT)?
                .0
                .require_ok()?
                .get(COUNTDOWN)
                .cloned()
        } else {
            None
        };
        Ok(Peer {
            legacy_routes: None,
            legacy_read_only: false,
            watch_only: false,
            countdown,
            capabilities: Some(body),
        })
    }

    pub fn exchange(&self, peer: &Peer, method: &str, path: &str, body: &Value, wait: Duration) -> Result<Reply, Error> {
        peer.check(method, path)?;
        if method == "POST"
            && matches!(path.rsplit('/').next(), Some("stop" | "restart"))
            && body["minutes"].as_u64().is_none_or(|minutes| minutes > 120)
        {
            return Err(Error::invalid("Supply explicit --minutes between 0 and 120"));
        }
        let (reply, _) = self.request(method, path, body, wait)?;
        if let (Some(expected), Some(got)) = (
            peer.capabilities().and_then(|caps| caps["hostId"].as_str()),
            reply.body["hostId"].as_str(),
        ) {
            if got != expected {
                return Err(Error::new(
                    1,
                    "host_mismatch",
                    format!("The remote host identity changed from {expected} to {got}"),
                ));
            }
        }
        match reply.status {
            401 | 404 | 421 | 429 => Err(reply.into_error()),
            _ => Ok(reply),
        }
    }

    pub fn exchange_host(
        &self,
        peer: &Peer,
        operation: &str,
        method: &str,
        path: &str,
        body: &Value,
        wait: Duration,
    ) -> Result<Reply, Error> {
        if let Some(refusal) = peer.watch_only_refusal() {
            return Err(refusal);
        }
        if !peer.has_operation(operation) || !path.starts_with("/api/host/1/") {
            return Err(Error::new(
                1,
                "unsupported",
                format!("The remote Hub does not advertise host operation {operation}"),
            ));
        }
        let (reply, _) = self.request(method, path, body, wait)?;
        if let (Some(expected), Some(got)) = (
            peer.capabilities().and_then(|caps| caps["hostId"].as_str()),
            reply.body["hostId"].as_str(),
        ) {
            if got != expected {
                return Err(Error::new(
                    1,
                    "host_mismatch",
                    format!("The remote host identity changed from {expected} to {got}"),
                ));
            }
        }
        match reply.status {
            401 | 404 | 421 | 429 => Err(reply.into_error()),
            _ => Ok(reply),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn probe_document_is_available_without_opening_host_routes() {
        let document = json!({"hostId": "known", "futureField": 42});
        let mut peer = Peer {
            legacy_routes: None,
            legacy_read_only: false,
            watch_only: false,
            countdown: None,
            capabilities: Some(document.clone()),
        };
        assert_eq!(peer.capabilities(), Some(&document));
        assert!(peer.check("GET", PROBE).is_err());
        peer.capabilities = None;
        assert!(peer.capabilities().is_none());
    }

    #[test]
    fn pin_mismatch_message_names_expected_and_received_spki() {
        let expected = "a".repeat(64);
        let received = "b".repeat(64);
        let failure = Error::mismatch(&expected, &received, Path::new("fixture"));
        let message = failure.body["message"].as_str().unwrap();
        assert!(message.contains(&format!("Expected SPKI SHA-256 {expected}")));
        assert!(message.contains(&format!("Received SPKI SHA-256 {received}")));
    }

    #[test]
    fn endpoint_parse_handles_case_insensitive_schemes() {
        for raw in ["http://example.com:8787", "HTTP://example.com:8787", "Http://127.0.0.1:8787"] {
            let err = Endpoint::parse(raw).err().expect("http scheme must be rejected");
            assert_eq!(err.body["error"], "local_transport_required", "{raw}");
        }
        let ep = Endpoint::parse("HTTPS://Example.COM:8787/").expect("HTTPS scheme should parse");
        assert_eq!(ep.host, "example.com");
        assert_eq!(ep.port, 8787);
        assert_eq!(ep.authority, "example.com:8787");
    }
}
