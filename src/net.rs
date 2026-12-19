//! Network helpers: public IP lookup and port checks.
use std::net::{IpAddr, Ipv4Addr, TcpListener, ToSocketAddrs, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, OnceLock};
use std::time::{Duration, Instant};
use ureq::Agent;

const IP_SERVICES: [&str; 4] = [
    "https://api.ipify.org/",
    "https://checkip.amazonaws.com/",
    "https://ipv4.icanhazip.com/",
    "https://wtfismyip.com/text",
];
/// How long each of those services gets to answer.
const IP_WAIT: Duration = Duration::from_secs(5);

/// Each call's deadline can end before its HTTP workers'. Don't start a second worker for a
/// service while its first is still active; the other services can answer independently.
struct IpProbe<'a>(&'a AtomicBool);

impl<'a> IpProbe<'a> {
    fn take(active: &'a AtomicBool) -> Option<Self> {
        active
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Relaxed)
            .ok()
            .map(|_| Self(active))
    }
}

impl Drop for IpProbe<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

/// Use the same trust as the Discord gateway for every outgoing HTTPS connection: Windows' own store
/// through native-tls, and on Linux rustls with the bundled web roots, the only TLS built there (see Cargo.toml).
pub(crate) fn platform_tls() -> ureq::tls::TlsConfig {
    use ureq::tls::{RootCerts, TlsConfig, TlsProvider};
    #[cfg(windows)]
    let (provider, roots) = (TlsProvider::NativeTls, RootCerts::PlatformVerifier);
    #[cfg(not(windows))]
    let (provider, roots) = (TlsProvider::Rustls, RootCerts::WebPki);
    TlsConfig::builder().provider(provider).root_certs(roots).build()
}

fn agent(total: Duration, redirects: u32) -> Agent {
    Agent::config_builder()
        .tls_config(platform_tls())
        .https_only(true)
        .max_redirects(redirects)
        .timeout_connect(Some(Duration::from_secs(15)))
        .timeout_global(Some(total))
        .build()
        .into()
}

/// For ordinary web calls. Every call has a time limit, so a stalled service can't hold a thread.
pub fn http() -> &'static Agent {
    static AGENT: OnceLock<Agent> = OnceLock::new();
    AGENT.get_or_init(|| agent(Duration::from_secs(30), 0))
}

fn asset_host(url: &str) -> Option<String> {
    let (authority, _) = url.strip_prefix("https://")?.split_once('/')?;
    let host = authority.strip_suffix(":443").unwrap_or(authority);
    let parsed = url_host(url)?;
    (host.eq_ignore_ascii_case(&parsed)
        && parsed
            .split('.')
            .all(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')))
    .then_some(parsed)
}

/// No credentials on these GETs. Authorize each new location before connecting.
pub(crate) fn asset_get(
    initial: &str,
    allowed: impl Fn(&str) -> bool,
    timeout: Duration,
) -> Result<ureq::http::Response<ureq::Body>, String> {
    asset_get_with(initial, allowed, timeout, AssetRequest::Normal)
}

pub(crate) enum AssetRequest<'a> {
    Normal,
    Project(Option<&'a str>),
    ReleaseAsset,
}

pub(crate) fn asset_get_with(
    initial: &str,
    allowed: impl Fn(&str) -> bool,
    timeout: Duration,
    kind: AssetRequest<'_>,
) -> Result<ureq::http::Response<ureq::Body>, String> {
    let mut url = initial.to_owned();
    let start = Instant::now();
    for _ in 0..=3 {
        if !asset_host(&url).as_deref().is_some_and(&allowed) {
            return Err("The download link isn't on a supported secure server.".into());
        }
        let left = timeout.checked_sub(start.elapsed()).ok_or("The download timed out.")?;
        let mut request = direct_link_agent().get(&url).header("User-Agent", "ark-server-hub");
        if url == initial {
            request = match kind {
                AssetRequest::Project(Some(tag)) => request.header("If-None-Match", tag),
                AssetRequest::ReleaseAsset => request.header("Accept", "application/octet-stream"),
                _ => request,
            };
        }
        let response = request
            .config()
            .https_only(true)
            .timeout_global(Some(left))
            .timeout_recv_response(Some(Duration::from_secs(30)))
            .build()
            .call()
            .map_err(|e| plain_error(&e))?;
        match response.status().as_u16() {
            200 => return Ok(response),
            304 if matches!(kind, AssetRequest::Project(Some(_))) && url == initial => return Ok(response),
            301 | 302 | 303 | 307 | 308 => {
                let location = response
                    .headers()
                    .get("Location")
                    .and_then(|v| v.to_str().ok())
                    .ok_or("The download moved without giving a new address.")?;
                url = if location.starts_with('/') && !location.starts_with("//") {
                    let (authority, _) = url["https://".len()..].split_once('/').expect("checked above");
                    format!("https://{authority}{location}")
                } else {
                    location.to_owned()
                };
            }
            _ => return Err("The server didn't return the requested file.".into()),
        }
    }
    Err("The download redirected too many times.".into())
}

/// Lowercase host of a user-supplied HTTP(S) URL. Reject embedded credentials.
pub(crate) fn url_host(url: &str) -> Option<String> {
    if url.bytes().any(|b| b.is_ascii_control() || b.is_ascii_whitespace()) {
        return None;
    }
    let (scheme, rest) = url.split_once("://")?;
    if !scheme.eq_ignore_ascii_case("http") && !scheme.eq_ignore_ascii_case("https") {
        return None;
    }
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    if authority.contains(['@', '\\']) {
        return None;
    }
    let hostport = authority;
    let valid_port = |port: &str| port.bytes().all(|b| b.is_ascii_digit()) && port.parse::<u16>().is_ok_and(|p| p != 0);
    let host = if let Some(rest) = hostport.strip_prefix('[') {
        let (addr, after) = rest.split_once(']')?;
        if !after.is_empty() {
            let port = after.strip_prefix(':')?;
            if !valid_port(port) {
                return None;
            }
        }
        addr.parse::<std::net::Ipv6Addr>().ok()?;
        addr
    } else if let Some((host, port)) = hostport.rsplit_once(':') {
        if host.contains(':') || !valid_port(port) {
            return None;
        }
        host
    } else {
        hostport
    };
    let host = host.trim_end_matches('.').to_ascii_lowercase();
    (!host.is_empty()).then_some(host)
}

/// Keep self-hosted LAN services available, but reject non-unicast and metadata endpoints.
pub(crate) fn validate_destination(url: &str) -> Result<(), String> {
    let host = url_host(url).ok_or_else(|| "the address isn't valid".to_string())?;
    if host == "metadata.google.internal" || host.parse().is_ok_and(blocked_destination) {
        return Err("that destination isn't allowed".into());
    }
    Ok(())
}

pub(crate) fn blocked_destination(ip: std::net::IpAddr) -> bool {
    match ip.to_canonical() {
        std::net::IpAddr::V4(v4) => {
            let [a, b, ..] = v4.octets();
            // Reject unspecified/zero-net, link-local (169.254/16), CGNAT (100.64/10 incl. Alibaba IMDS 100.100.100.200), multicast, broadcast.
            a == 0 || (a == 100 && (b & 0xc0) == 64) || v4.is_link_local() || v4.is_multicast() || v4.is_broadcast()
        }
        std::net::IpAddr::V6(v6) => {
            v6.is_unspecified() || v6.is_unicast_link_local() || v6.is_multicast() || v6.segments() == [0xfd00, 0xec2, 0, 0, 0, 0, 0, 0x254]
        }
    }
}

/// Check the actual connection candidates, without a separate DNS lookup that could go stale.
/// Local and LAN webhook receivers are supported.
#[derive(Debug)]
struct DestinationResolver;

impl ureq::unversioned::resolver::Resolver for DestinationResolver {
    fn resolve(
        &self,
        uri: &ureq::http::Uri,
        config: &ureq::config::Config,
        timeout: ureq::unversioned::transport::NextTimeout,
    ) -> Result<ureq::unversioned::resolver::ResolvedSocketAddrs, ureq::Error> {
        let addresses = ureq::unversioned::resolver::DefaultResolver::default().resolve(uri, config, timeout)?;
        if addresses.iter().any(|addr| blocked_destination(addr.ip())) {
            return Err(ureq::Error::HostNotFound);
        }
        Ok(addresses)
    }
}

/// For user-supplied webhook and admin-list URLs. Never follow a redirect to a different destination.
pub(crate) fn direct_link_agent() -> &'static ureq::Agent {
    static AGENT: std::sync::OnceLock<ureq::Agent> = std::sync::OnceLock::new();
    AGENT.get_or_init(|| {
        ureq::Agent::with_parts(
            Agent::config_builder()
                .tls_config(platform_tls())
                .timeout_connect(Some(Duration::from_secs(15)))
                .timeout_global(Some(Duration::from_secs(30)))
                .max_redirects(0)
                .build(),
            ureq::unversioned::transport::DefaultConnector::default(),
            DestinationResolver,
        )
    })
}

/// For Epic, with the time limits the original gives it.
pub fn epic() -> &'static Agent {
    static AGENT: OnceLock<Agent> = OnceLock::new();
    AGENT.get_or_init(|| {
        Agent::config_builder()
            .tls_config(platform_tls())
            .timeout_connect(Some(Duration::from_secs(5)))
            .timeout_global(Some(Duration::from_secs(15)))
            .max_redirects(0)
            .build()
            .into()
    })
}

/// Binary downloads can follow a CDN redirect, but never downgrade to cleartext.
pub fn download() -> &'static Agent {
    static AGENT: OnceLock<Agent> = OnceLock::new();
    AGENT.get_or_init(|| agent(Duration::from_secs(30 * 60), 10))
}

/// IPv4 only, and only addresses usable on the public Internet.
fn public_ipv4(text: &str) -> Option<Ipv4Addr> {
    let ip: Ipv4Addr = text.trim().parse().ok()?;
    let [a, b, c, d] = ip.octets();
    let reserved = a == 0
        || a >= 224
        || ip.is_private()
        || ip.is_loopback()
        || ip.is_link_local()
        || ip.is_documentation()
        || matches!((a, b, c, d), (100, 64..=127, _, _) | (198, 18..=19, _, _) | (192, 0, 0, 0..=8 | 11..=255) | (192, 88, 99, _));
    (!reserved).then_some(ip)
}

/// Only a majority of at least two independent services can establish an address.
fn agreed_ip(answers: impl IntoIterator<Item = Ipv4Addr>) -> Option<Ipv4Addr> {
    let mut votes = std::collections::HashMap::new();
    let mut total = 0;
    for answer in answers {
        *votes.entry(answer).or_insert(0) += 1;
        total += 1;
    }
    votes
        .into_iter()
        .find_map(|(ip, count)| (count >= 2 && count > total / 2).then_some(ip))
}

/// The address, and whether a majority of services agreed on it. When only one service answered and
/// none disagreed, that answer is still good for showing, but nothing may be restarted on it.
fn vote(answers: &[Ipv4Addr]) -> Option<(Ipv4Addr, bool)> {
    match answers {
        [only] => Some((*only, false)),
        _ => agreed_ip(answers.iter().copied()).map(|ip| (ip, true)),
    }
}

/// Asks the first two services, and the other two only when those don't agree: two that agree already
/// confirm the address, so most looks cost two requests rather than four.
fn two_rounds(ask: impl Fn(std::ops::Range<usize>) -> Vec<Ipv4Addr>) -> Option<(Ipv4Addr, bool)> {
    let mut answers = ask(0..2);
    if !vote(&answers).is_some_and(|(_, confirmed)| confirmed) {
        answers.extend(ask(2..IP_SERVICES.len()));
    }
    vote(&answers)
}

/// Asks services at once within a single wait each round. Whether the address is confirmed says whether it
/// may be acted on: don't schedule a restart based on an outlier, an address from a captive portal, or a
/// result only one service can vouch for.
pub fn public_ip() -> Option<(String, bool)> {
    let found = two_rounds(ask_services).map(|(ip, confirmed)| (ip.to_string(), confirmed));
    // Said once when lookups start failing, not on every retry.
    static FAILING: AtomicBool = AtomicBool::new(false);
    if found.is_some() {
        FAILING.store(false, Ordering::Relaxed);
    } else if !FAILING.swap(true, Ordering::Relaxed) {
        crate::engine::write_app_log("app", "The public IP address couldn't be confirmed by two lookup services");
    }
    found
}

/// The addresses the services in `which` give within one wait.
fn ask_services(which: std::ops::Range<usize>) -> Vec<Ipv4Addr> {
    static AGENT: OnceLock<Agent> = OnceLock::new();
    static ACTIVE: [AtomicBool; IP_SERVICES.len()] = [const { AtomicBool::new(false) }; IP_SERVICES.len()];
    let deadline = Instant::now() + IP_WAIT;
    let (tx, rx) = mpsc::channel();
    for (url, active) in IP_SERVICES[which.clone()].iter().copied().zip(&ACTIVE[which]) {
        let Some(probe) = IpProbe::take(active) else { continue };
        let tx = tx.clone();
        let _ = std::thread::Builder::new().spawn(move || {
            let _probe = probe;
            let text = AGENT
                .get_or_init(|| {
                    Agent::config_builder()
                        .tls_config(platform_tls())
                        .timeout_global(Some(IP_WAIT))
                        .max_redirects(0)
                        .build()
                        .into()
                })
                .get(url)
                .call()
                .ok()
                .filter(|r| r.status().is_success())
                .and_then(|mut r| r.body_mut().with_config().limit(128).read_to_string().ok());
            if let Some(ip) = text.as_deref().and_then(public_ipv4) {
                let _ = tx.send(ip);
            }
        });
    }
    drop(tx);
    std::iter::from_fn(|| rx.recv_timeout(deadline.saturating_duration_since(Instant::now())).ok()).collect()
}

/// A web error as plain words that never repeat the address that was called, as some addresses hold a secret.
pub fn plain_error(error: &ureq::Error) -> String {
    match error {
        ureq::Error::StatusCode(code) => format!("status {code}"),
        ureq::Error::BadUri(_) | ureq::Error::Http(_) | ureq::Error::RequireHttpsOnly(_) => "the address isn't valid".to_string(),
        // Transport errors can contain paths, proxy credentials and partial URLs.
        // Only report known categories and numbers, even for malformed addresses.
        ureq::Error::Timeout(_) => "the request timed out".into(),
        ureq::Error::HostNotFound => "the host could not be resolved or is blocked".into(),
        ureq::Error::ConnectionFailed => "the connection failed".into(),
        ureq::Error::RedirectFailed | ureq::Error::TooManyRedirects => "the redirect failed".into(),
        ureq::Error::BodyExceedsLimit(limit) => format!("the response exceeded {limit} bytes"),
        ureq::Error::InvalidProxyUrl | ureq::Error::ConnectProxyFailed(_) => "the proxy connection failed".into(),
        ureq::Error::Io(error) => format!("could not read or write the link ({})", error.kind()),
        ureq::Error::Tls(_) => "the secure connection failed".into(),
        #[cfg(windows)]
        ureq::Error::NativeTls(_) => "the secure connection failed".into(),
        #[cfg(not(windows))]
        ureq::Error::Rustls(_) => "the secure connection failed".into(),
        _ => "the request failed".into(),
    }
}

/// The start of Windows' adapter record, which is all this reads. `GetAdaptersInfo` lists IPv4 addresses only.
#[cfg(windows)]
#[repr(C)]
struct AddressText {
    next: *mut AddressText,
    address: [u8; 16],
    mask: [u8; 16],
    context: u32,
}

#[cfg(windows)]
#[repr(C)]
struct AdapterInfo {
    next: *mut AdapterInfo,
    combo_index: u32,
    name: [u8; 260],
    description: [u8; 132],
    address_length: u32,
    hardware: [u8; 8],
    index: u32,
    kind: u32,
    dhcp: u32,
    current: *mut AddressText,
    addresses: AddressText,
}

#[cfg(windows)]
#[link(name = "iphlpapi")]
extern "system" {
    fn GetAdaptersInfo(info: *mut AdapterInfo, size: *mut u32) -> u32;
}

/// An address as Windows writes it into a record, if it is one a server could use: not loopback, not the
/// 0.0.0.0 of an unplugged adapter and not one Windows made up when a network gave it none.
fn usable_address(text: &[u8]) -> Option<String> {
    let text = std::str::from_utf8(&text[..text.iter().position(|b| *b == 0).unwrap_or(text.len())]).ok()?;
    let ip: Ipv4Addr = text.trim().parse().ok()?;
    (!ip.is_loopback() && !ip.is_link_local() && !ip.is_unspecified()).then(|| ip.to_string())
}

/// Every IPv4 address on this PC's network adapters, straight from Windows.
#[cfg(windows)]
fn adapter_ips() -> Vec<String> {
    const OVERFLOW: u32 = 111;
    let mut size = 0u32;
    // Eight-byte units, so the records inside are aligned.
    let mut buffer: Vec<u64> = Vec::new();
    for _ in 0..3 {
        // SAFETY: the buffer holds at least `size` bytes, and Windows fills it with a linked list inside it.
        let result = unsafe {
            GetAdaptersInfo(
                if buffer.is_empty() {
                    std::ptr::null_mut()
                } else {
                    buffer.as_mut_ptr().cast()
                },
                &mut size,
            )
        };
        match result {
            0 if buffer.len() * size_of::<u64>() < size_of::<AdapterInfo>() => break,
            0 => {
                let mut found = Vec::new();
                let mut adapter: *const AdapterInfo = buffer.as_ptr().cast();
                // SAFETY: each pointer is null or points at a record inside the buffer Windows just filled.
                unsafe {
                    while !adapter.is_null() {
                        let mut address: *const AddressText = &(*adapter).addresses;
                        while !address.is_null() {
                            found.extend(usable_address(&(*address).address));
                            address = (*address).next;
                        }
                        adapter = (*adapter).next;
                    }
                }
                return found;
            }
            OVERFLOW => buffer = vec![0u64; (size as usize).div_ceil(8).max(1)],
            _ => break,
        }
    }
    Vec::new()
}

/// Every IPv4 address on this machine's interfaces, from the kernel's routing tables.
#[cfg(not(windows))]
fn adapter_ips() -> Vec<String> {
    std::fs::read_to_string("/proc/net/fib_trie").map_or_else(|_| Vec::new(), |text| local_addresses(&text))
}

/// The machine's own addresses in `/proc/net/fib_trie`: each `|-- a.b.c.d` followed by `/32 host LOCAL`.
#[cfg(any(not(windows), test))]
fn local_addresses(fib_trie: &str) -> Vec<String> {
    let mut found = Vec::new();
    let mut last = None;
    for line in fib_trie.lines().map(str::trim_start) {
        if let Some(ip) = line.strip_prefix("|-- ") {
            last = Some(ip.trim());
        } else if line.starts_with("/32 host LOCAL") {
            found.extend(last.and_then(|ip| usable_address(ip.as_bytes())));
        }
    }
    found
}

/// IPv4 addresses the server can bind to with MultiHome, excluding loopback and link-local addresses.
/// The public address belongs to the router. Looking up this PC's name is the fallback and can wait
/// on the network, so call this off the window's thread.
pub fn server_addresses() -> Vec<String> {
    let mut found = adapter_ips();
    if found.is_empty() {
        let name = std::env::var("COMPUTERNAME").unwrap_or_default();
        let named = (name.as_str(), 0)
            .to_socket_addrs()
            .map(Iterator::collect::<Vec<_>>)
            .unwrap_or_default();
        found = named
            .into_iter()
            .filter_map(|address| match address.ip() {
                IpAddr::V4(ip) if !ip.is_loopback() && !ip.is_link_local() && !ip.is_unspecified() => Some(ip.to_string()),
                _ => None,
            })
            .collect();
    }
    unique(found)
}

/// The list with each address once, in the order first seen.
pub(crate) fn unique(addresses: Vec<String>) -> Vec<String> {
    let mut choices: Vec<String> = Vec::new();
    for address in addresses {
        if !choices.contains(&address) {
            choices.push(address);
        }
    }
    choices
}

/// Ports that browsers refuse to connect to, so a web page there can't be opened (6000 to 6063, used by X11).
pub fn browsers_block(port: u16) -> bool {
    (6000..=6063).contains(&port)
}

/// True when another program already listens on this port on this PC, found by briefly taking it.
/// With `all_addresses` the page would listen on the network too, so that is tried as well.
pub fn port_in_use(port: u16, all_addresses: bool) -> bool {
    TcpListener::bind(("127.0.0.1", port)).is_err() || (all_addresses && TcpListener::bind(("0.0.0.0", port)).is_err())
}

/// True when something on this PC already uses this port, found by briefly taking it on every address,
/// and on the server's own address (MultiHome) too when it has one: Windows lets a bind to one address
/// succeed beside a program on every address, and the other way round. The game's ports are UDP and the
/// console TCP. Err when the server's address can't be used here; a name is never looked up.
/// A console with no address of its own is also tried on 127.0.0.1, where this app reaches it
/// (`Effective::rcon_host`) and its own pages listen: a program there would take those connections.
pub fn in_use(ip: &str, tcp: bool, port: u16) -> Result<bool, String> {
    let take = |address: IpAddr| {
        if tcp {
            TcpListener::bind((address, port)).map(drop)
        } else {
            UdpSocket::bind((address, port)).map(drop)
        }
    };
    if take(Ipv4Addr::UNSPECIFIED.into()).is_err() {
        return Ok(true);
    }
    if ip.is_empty() {
        return Ok(tcp && take(Ipv4Addr::LOCALHOST.into()).is_err());
    }
    let address: IpAddr = ip.parse().map_err(|_| format!("The server address {ip} isn't an IP address"))?;
    match take(address) {
        Ok(()) => Ok(false),
        Err(error) if error.kind() == std::io::ErrorKind::AddrNotAvailable => {
            Err(format!("The server address {ip} isn't one of this PC's addresses"))
        }
        Err(_) => Ok(true),
    }
}

/// What shows in place of this PC's public address while it's hidden.
const HIDDEN_IP: &str = "*.*.*.*";

/// The public address as it may be shown or copied. `hide` is the app-wide option.
pub fn shown_ip(ip: &str, hide: bool) -> String {
    if hide {
        HIDDEN_IP.to_string()
    } else {
        ip.to_string()
    }
}

/// The same privacy rule applies to join links and addresses in duplicate-listing warnings.
pub fn shown_endpoint(ip: &str, port: u16, hide: bool) -> String {
    if !hide && ip.parse::<std::net::Ipv6Addr>().is_ok() {
        format!("[{ip}]:{port}")
    } else {
        format!("{}:{port}", shown_ip(ip, hide))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn api_requests_and_external_asset_hosts_are_restricted() {
        assert!(http().config().https_only());
        assert_eq!(http().config().max_redirects(), 0);
        assert_eq!(
            asset_host("https://Media.ForgeCDN.net:443/path").as_deref(),
            Some("media.forgecdn.net")
        );
        assert!(asset_host("https://bad%2etrusted.test/file").is_none());
        for url in [
            "https://user@trusted.test/x",
            "http://trusted.test/x",
            "https://trusted.test.evil/x",
            "https://trusted.test:123/x",
        ] {
            assert!(asset_get(url, |host| host == "trusted.test", Duration::from_secs(1))
                .unwrap_err()
                .contains("secure server"));
        }
    }

    #[test]
    fn https_uses_the_same_platform_trust_as_the_gateway() {
        for client in [http(), epic(), download()] {
            let tls = client.config().tls_config();
            #[cfg(windows)]
            {
                assert_eq!(tls.provider(), ureq::tls::TlsProvider::NativeTls);
                assert!(matches!(tls.root_certs(), ureq::tls::RootCerts::PlatformVerifier));
            }
            // Linux builds ureq with rustls only; asking it for native-tls panics on every HTTPS call.
            #[cfg(not(windows))]
            {
                assert_eq!(tls.provider(), ureq::tls::TlsProvider::Rustls);
                assert!(matches!(tls.root_certs(), ureq::tls::RootCerts::WebPki));
            }
            assert!(!tls.disable_verification());
        }
    }

    #[cfg(windows)]
    /// The isolated Windows guest supplies a loopback HTTPS server, then trusts its certificate.
    #[test]
    #[ignore]
    fn windows_trust() {
        let trusted = match std::env::var("ASH_REL19_TRUST").as_deref() {
            Ok("trusted") => true,
            Ok("untrusted") => false,
            _ => panic!("supply the guest certificate state in ASH_REL19_TRUST"),
        };
        let response = http().get("https://127.0.0.1:18443/verify").call();
        if trusted {
            let mut response = response.unwrap();
            assert_eq!(response.status(), 200);
            assert_eq!(response.body_mut().read_to_string().unwrap(), "rel19");
        } else {
            assert!(matches!(response, Err(ureq::Error::NativeTls(_))), "{response:?}");
        }
        println!("Windows trusted the loopback HTTPS endpoint: {trusted}");
    }

    #[test]
    fn a_link_after_a_multibyte_character_is_hidden_without_panicking() {
        let error = ureq::Error::Io(std::io::Error::other("\u{201c}https://example.test/secret-token\u{201d} failed"));
        let text = plain_error(&error);
        assert!(!text.contains("secret-token") && text.contains("the link"), "{text}");
    }

    #[test]
    fn package_downloads_require_tls_and_private_links_never_redirect() {
        assert!(download().config().https_only());
        assert_eq!(direct_link_agent().config().max_redirects(), 0);
    }

    #[test]
    fn network_errors_never_echo_url_fragments_or_proxy_details() {
        for detail in ["https://example.invalid/a'b/private", "proxy private:1234", "broken URL: /private"] {
            let error = ureq::Error::Io(std::io::Error::other(detail));
            assert!(!plain_error(&error).contains("private"));
        }
    }

    #[test]
    fn each_address_is_listed_once_in_the_order_found() {
        let found = vec!["192.168.1.5".to_string(), "10.0.0.2".to_string(), "192.168.1.5".to_string()];
        assert_eq!(unique(found), ["192.168.1.5", "10.0.0.2"]);
    }

    #[test]
    fn only_addresses_a_server_could_use_are_kept() {
        let record = |text: &str| {
            let mut bytes = [0u8; 16];
            bytes[..text.len()].copy_from_slice(text.as_bytes());
            bytes
        };
        assert_eq!(usable_address(&record("192.168.1.5")).as_deref(), Some("192.168.1.5"));
        for refused in ["0.0.0.0", "127.0.0.1", "169.254.3.4", "", "nonsense"] {
            assert_eq!(usable_address(&record(refused)), None, "{refused}");
        }
    }

    #[test]
    fn linux_lists_its_own_addresses_from_the_routing_tables() {
        // Shaped as /proc/net/fib_trie: the Main and Local tables both list each own address.
        let tables = "Main:\n  +-- 0.0.0.0/0 3 0 5\n     |-- 0.0.0.0\n        /0 universe UNICAST\n     +-- 127.0.0.0/8 2 0 2\n        +-- 127.0.0.0/31 1 0 0\n           |-- 127.0.0.1\n              /32 host LOCAL\n     |-- 192.168.1.0\n        /24 link UNICAST\n     |-- 192.168.1.20\n        /32 host LOCAL\n     |-- 192.168.1.255\n        /32 link BROADCAST\nLocal:\n     |-- 192.168.1.20\n        /32 host LOCAL\n     |-- 10.8.0.2\n        /32 host LOCAL\n     |-- 169.254.9.9\n        /32 host LOCAL\n";
        assert_eq!(
            unique(local_addresses(tables)),
            ["192.168.1.20", "10.8.0.2"],
            "loopback, link-local, networks and broadcasts are left out"
        );
        assert!(local_addresses("").is_empty());
    }

    #[test]
    fn a_console_port_held_on_this_pc_alone_is_in_use() {
        // The app's own pages listen on 127.0.0.1, and the app reaches a console with no address of its own on
        // 127.0.0.1 too. Windows lets the game take every address beside such a listener, after which the app's
        // console connections reach the listener instead, so the probe must see it.
        let held = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = held.local_addr().unwrap().port();
        assert_eq!(in_use("", true, port), Ok(true));
    }

    #[test]
    fn a_console_connection_left_waiting_after_a_stop_doesnt_hold_the_port() {
        // A server that stops closes the app's console connection first, so its end waits out TIME_WAIT on
        // 127.0.0.1 and the console port. A restart straight after must not see that as the port in use.
        use std::io::Read;
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let mut app = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
        let (game, _) = listener.accept().unwrap();
        game.shutdown(std::net::Shutdown::Both).unwrap();
        drop(game);
        let _ = app.read(&mut [0u8; 1]);
        drop(app);
        drop(listener);
        assert_eq!(in_use("", true, port), Ok(false));
    }

    #[test]
    fn browsers_refuse_ports_6000_to_6063() {
        assert!(browsers_block(6000) && browsers_block(6063) && browsers_block(6045));
        assert!(!browsers_block(5999) && !browsers_block(6064) && !browsers_block(8080));
    }

    #[test]
    fn a_port_someone_listens_on_counts_as_in_use() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        assert!(port_in_use(port, false));
        drop(listener);
        assert!(!port_in_use(port, false) && !port_in_use(port, true));
        let wide = TcpListener::bind("0.0.0.0:0").unwrap();
        assert!(
            port_in_use(wide.local_addr().unwrap().port(), true),
            "a listener on every address counts"
        );
    }

    #[test]
    fn this_pcs_own_addresses_are_real_ones() {
        for address in server_addresses() {
            let ip: std::net::Ipv4Addr = address.parse().unwrap();
            assert!(!ip.is_loopback() && !ip.is_link_local());
        }
    }

    #[test]
    fn ip_answers_need_a_routable_majority() {
        let one = public_ipv4(" 1.1.1.1\r\n").unwrap();
        let two = public_ipv4("8.8.8.8").unwrap();
        for invalid in [
            "203.0.113.9",
            "<html>error</html>",
            "2001:db8::1",
            "100.64.1.2",
            "10.1.2.3",
            "127.0.0.1",
            "169.254.1.2",
            "224.0.0.1",
            "0.0.0.0",
            "255.255.255.255",
        ] {
            assert_eq!(public_ipv4(invalid), None, "{invalid}");
        }
        assert_eq!(agreed_ip([one]), None);
        assert_eq!(agreed_ip([one, two, one, two]), None);
        assert_eq!(agreed_ip([two, one, one]), Some(one));
    }

    #[test]
    fn the_other_ip_services_are_only_asked_when_the_first_two_dont_agree() {
        let (one, two) = (Ipv4Addr::new(1, 1, 1, 1), Ipv4Addr::new(8, 8, 8, 8));
        let rounds = |answers: [Vec<Ipv4Addr>; 2]| {
            let asked = std::cell::RefCell::new(Vec::new());
            let found = two_rounds(|which| {
                asked.borrow_mut().push(which.clone());
                if which.start == 0 {
                    answers[0].clone()
                } else {
                    answers[1].clone()
                }
            });
            (found, asked.into_inner())
        };
        assert_eq!(
            rounds([vec![one, one], vec![two, two]]),
            (Some((one, true)), std::iter::once(0..2).collect::<Vec<_>>()),
            "two that agree confirm it"
        );
        assert_eq!(rounds([vec![one, two], vec![one]]), (Some((one, true)), vec![0..2, 2..4]));
        assert_eq!(
            rounds([vec![one], vec![]]),
            (Some((one, false)), vec![0..2, 2..4]),
            "one answer is shown, never acted on"
        );
        assert_eq!(rounds([vec![], vec![one, one]]), (Some((one, true)), vec![0..2, 2..4]));
        assert_eq!(rounds([vec![one, two], vec![one, two]]).0, None, "no majority");
    }

    #[test]
    fn one_answering_service_gives_an_address_to_show_but_not_to_act_on() {
        let one = public_ipv4("1.1.1.1").unwrap();
        let two = public_ipv4("8.8.8.8").unwrap();
        assert_eq!(vote(&[one]), Some((one, false)), "three lookup hosts blocked, one answered");
        assert_eq!(vote(&[two, one, one]), Some((one, true)));
        assert_eq!(vote(&[one, two]), None, "two that disagree prove nothing");
        assert_eq!(vote(&[]), None);
    }

    #[test]
    fn an_unfinished_ip_probe_only_blocks_its_own_service() {
        let first = AtomicBool::new(false);
        let second = AtomicBool::new(false);
        let pending = IpProbe::take(&first).unwrap();
        assert!(IpProbe::take(&first).is_none());
        assert!(IpProbe::take(&second).is_some());
        drop(pending);
        assert!(IpProbe::take(&first).is_some());
    }

    #[test]
    fn epic_returns_redirects_without_following_them() {
        use std::io::{Read, Write};
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            let mut request = [0; 1024];
            assert!(stream.read(&mut request).unwrap() > 0);
            write!(
                stream,
                "HTTP/1.1 302 Found\r\nLocation: http://{address}/elsewhere\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            )
            .unwrap();
        });
        let response = epic().get(format!("http://{address}/start")).call();
        server.join().unwrap();
        assert_eq!(response.unwrap().status(), 302);
    }

    #[test]
    fn a_program_on_every_address_is_seen_from_a_server_on_one() {
        let listener = TcpListener::bind("0.0.0.0:0").unwrap();
        assert_eq!(in_use("127.0.0.1", true, listener.local_addr().unwrap().port()), Ok(true));
        // A free port, an address that isn't this PC's, and a name, which is never looked up.
        let free = UdpSocket::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        assert_eq!(in_use("127.0.0.1", false, free), Ok(false));
        assert!(in_use("203.0.113.9", false, free).unwrap_err().contains("isn't one of this PC's"));
        assert!(in_use("server.example", false, free).unwrap_err().contains("isn't an IP address"));
    }

    #[test]
    fn sees_a_port_in_use() {
        let listener = TcpListener::bind("0.0.0.0:0").unwrap();
        assert_eq!(in_use("", true, listener.local_addr().unwrap().port()), Ok(true));
    }

    #[test]
    fn blocked_destination_rejects_cgnat_imds_range() {
        for addr in ["100.64.0.1", "100.100.100.200", "100.127.255.254", "::ffff:100.100.100.200"] {
            assert!(blocked_destination(addr.parse().unwrap()), "{addr} must be blocked");
        }
        for addr in ["100.63.255.254", "100.128.0.1", "192.168.1.10"] {
            assert!(!blocked_destination(addr.parse().unwrap()), "{addr} must be allowed");
        }
    }
}

#[cfg(test)]
mod mask_tests {
    use super::*;

    #[test]
    fn the_public_address_is_masked_only_when_asked() {
        assert_eq!(shown_ip("203.0.113.9", false), "203.0.113.9");
        let hidden = format!("{}:7777", shown_ip("203.0.113.9", true));
        assert_eq!(hidden, "*.*.*.*:7777");
        assert!(!hidden.contains("203"));
    }

    #[test]
    fn duplicate_endpoints_use_the_same_mask_as_join_addresses() {
        let others = [("203.0.113.9", 7778), ("203.0.113.10", 7780), ("2001:db8::1", 7782)];
        let shown = |hide| others.iter().map(|(ip, port)| shown_endpoint(ip, *port, hide)).collect::<Vec<_>>();
        assert_eq!(shown(true), ["*.*.*.*:7778", "*.*.*.*:7780", "*.*.*.*:7782"]);
        assert_eq!(shown(false), ["203.0.113.9:7778", "203.0.113.10:7780", "[2001:db8::1]:7782"]);
    }
}
