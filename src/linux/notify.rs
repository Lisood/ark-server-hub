//! systemd readiness, watchdog and stop messages (LINUX_RELEASE_PLAN.md "Hub restarts keep intent").
//! Each message is one raw AF_UNIX datagram to `$NOTIFY_SOCKET`, a path or an abstract `@` name.
//! No systemd library is linked, and without `$NOTIFY_SOCKET` nothing is sent.
use std::ffi::OsStr;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::time::Duration;

const NOTIFY_SOCKET: &str = "NOTIFY_SOCKET";
const WATCHDOG_USEC: &str = "WATCHDOG_USEC";
const WATCHDOG_PID: &str = "WATCHDOG_PID";

/// An unconnected datagram socket aimed at the service manager.
pub struct Notifier {
    fd: OwnedFd,
    address: libc::sockaddr_un,
    len: libc::socklen_t,
}

/// What the service manager asked of this process.
pub struct Service {
    pub notifier: Option<Notifier>,
    /// How often systemd expects `WATCHDOG=1`, when it watches this process.
    pub watchdog: Option<Duration>,
}

impl Service {
    /// Reads `$NOTIFY_SOCKET`, `$WATCHDOG_USEC` and `$WATCHDOG_PID`, then removes all three so
    /// SteamCMD, the runner and helpers never inherit them. Call before any thread starts, as
    /// changing the environment is not thread-safe.
    pub fn from_env() -> io::Result<Self> {
        let socket = std::env::var_os(NOTIFY_SOCKET);
        let watchdog = watchdog_interval(
            std::env::var_os(WATCHDOG_USEC).as_deref(),
            std::env::var_os(WATCHDOG_PID).as_deref(),
            std::process::id(),
        );
        std::env::remove_var(NOTIFY_SOCKET);
        std::env::remove_var(WATCHDOG_USEC);
        std::env::remove_var(WATCHDOG_PID);
        let notifier = match socket.filter(|value| !value.is_empty()) {
            Some(value) => Some(Notifier::to(&value)?),
            None => None,
        };
        // A watchdog with nowhere to report cannot be served, and none is expected then.
        let watchdog = watchdog.filter(|_| notifier.is_some());
        Ok(Self { notifier, watchdog })
    }
}

impl Notifier {
    /// A socket for `target`: an absolute path, or `@name` for an abstract socket.
    pub fn to(target: &OsStr) -> io::Result<Self> {
        let bytes = target.as_bytes();
        // SAFETY: zero is valid for each field of sockaddr_un, including its padding and path.
        let mut address: libc::sockaddr_un = unsafe { std::mem::zeroed() };
        address.sun_family = libc::AF_UNIX as libc::sa_family_t;
        let invalid = |why: &str| io::Error::new(io::ErrorKind::InvalidInput, format!("NOTIFY_SOCKET {why}"));
        let (path, abstract_name) = match bytes.first() {
            Some(b'/') => (bytes, false),
            Some(b'@') => (&bytes[1..], true),
            _ => return Err(invalid("must be an absolute path or an @ abstract name")),
        };
        // A pathname keeps its trailing NUL inside sun_path; an abstract name starts with one.
        if path.contains(&0) || path.len() + 1 > address.sun_path.len() || (abstract_name && path.is_empty()) {
            return Err(invalid("is empty, too long or holds a NUL byte"));
        }
        let start = usize::from(abstract_name);
        for (slot, &byte) in address.sun_path[start..].iter_mut().zip(path) {
            *slot = byte as libc::c_char;
        }
        let used = start + path.len() + usize::from(!abstract_name);
        let len = (std::mem::offset_of!(libc::sockaddr_un, sun_path) + used) as libc::socklen_t;
        // SAFETY: socket takes no pointers.
        let fd = unsafe { libc::socket(libc::AF_UNIX, libc::SOCK_DGRAM | libc::SOCK_CLOEXEC, 0) };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: socket returned a new descriptor that nothing else owns.
        let fd = unsafe { OwnedFd::from_raw_fd(fd) };
        Ok(Self { fd, address, len })
    }

    /// Sends newline-separated `KEY=value` assignments as one datagram.
    pub fn send(&self, state: &str) -> io::Result<()> {
        loop {
            // SAFETY: the buffer and address are live for the call and len covers only initialized bytes.
            let sent = unsafe {
                libc::sendto(
                    self.fd.as_raw_fd(),
                    state.as_ptr().cast(),
                    state.len(),
                    libc::MSG_NOSIGNAL,
                    (&raw const self.address).cast(),
                    self.len,
                )
            };
            if sent >= 0 {
                return if sent as usize == state.len() {
                    Ok(())
                } else {
                    Err(io::Error::new(io::ErrorKind::WriteZero, "the notification was cut short"))
                };
            }
            let error = io::Error::last_os_error();
            if error.kind() != io::ErrorKind::Interrupted {
                return Err(error);
            }
        }
    }
}

/// systemd sets `$WATCHDOG_PID` when only one process of the unit is meant to answer.
fn watchdog_interval(usec: Option<&OsStr>, pid: Option<&OsStr>, own: u32) -> Option<Duration> {
    if let Some(pid) = pid {
        if pid.to_str()?.parse::<u32>().ok()? != own {
            return None;
        }
    }
    let usec = usec?.to_str()?.parse::<u64>().ok().filter(|usec| *usec > 0)?;
    Some(Duration::from_micros(usec))
}

/// The keep-alive decision. A ping is sent only when every loop it watches has moved since the
/// last ping, so a hung scheduler or host loop stops the pings and systemd ends the process.
pub struct Watchdog {
    interval: Duration,
    seen: Vec<u64>,
    last_ping: std::time::Instant,
    warned: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Beat {
    /// Every loop moved: send `WATCHDOG=1`.
    Ping,
    /// Not yet.
    Wait,
    /// Half the interval passed with these loops (by index) standing still. Said once per stall.
    Stalled(Vec<usize>),
}

impl Watchdog {
    pub fn new(interval: Duration, beats: &[u64], now: std::time::Instant) -> Self {
        Self {
            interval,
            seen: beats.to_vec(),
            last_ping: now,
            warned: false,
        }
    }

    /// How often to look: four times per interval, as systemd advises a ping every half interval.
    pub fn tick(&self) -> Duration {
        (self.interval / 4).max(Duration::from_millis(10))
    }

    pub fn check(&mut self, beats: &[u64], now: std::time::Instant) -> Beat {
        let stalled: Vec<usize> = self
            .seen
            .iter()
            .zip(beats)
            .enumerate()
            .filter(|(_, (seen, beat))| seen == beat)
            .map(|(index, _)| index)
            .collect();
        if stalled.is_empty() {
            self.seen = beats.to_vec();
            self.last_ping = now;
            self.warned = false;
            return Beat::Ping;
        }
        if !self.warned && now.saturating_duration_since(self.last_ping) >= self.interval / 2 {
            self.warned = true;
            return Beat::Stalled(stalled);
        }
        Beat::Wait
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::linux::net::SocketAddrExt;
    use std::os::unix::net::{SocketAddr, UnixDatagram};
    use std::time::Instant;

    fn receive(socket: &UnixDatagram) -> String {
        socket.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let mut buffer = [0; 512];
        let read = socket.recv(&mut buffer).unwrap();
        String::from_utf8(buffer[..read].to_vec()).unwrap()
    }

    #[test]
    fn notifications_reach_a_path_socket_as_single_datagrams() {
        let dir = std::env::temp_dir().join(format!("ash-notify-{}", crate::config::new_id()));
        std::fs::create_dir(&dir).unwrap();
        let path = dir.join("notify");
        let manager = UnixDatagram::bind(&path).unwrap();
        let notifier = Notifier::to(path.as_os_str()).unwrap();
        notifier.send("READY=1\nSTATUS=Serving").unwrap();
        notifier.send("WATCHDOG=1").unwrap();
        assert_eq!(receive(&manager), "READY=1\nSTATUS=Serving");
        assert_eq!(receive(&manager), "WATCHDOG=1");
        // SAFETY: F_GETFD has no third argument and the descriptor is held.
        assert_eq!(unsafe { libc::fcntl(notifier.fd.as_raw_fd(), libc::F_GETFD) }, libc::FD_CLOEXEC);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn notifications_reach_an_abstract_socket() {
        let name = format!("ash-notify-{}", crate::config::new_id());
        let manager = UnixDatagram::bind_addr(&SocketAddr::from_abstract_name(name.as_bytes()).unwrap()).unwrap();
        let notifier = Notifier::to(OsStr::new(&format!("@{name}"))).unwrap();
        notifier.send("STOPPING=1").unwrap();
        assert_eq!(receive(&manager), "STOPPING=1");
    }

    #[test]
    fn a_relative_empty_or_overlong_socket_is_refused() {
        for target in ["relative/notify", "@", "", &format!("/{}", "x".repeat(200))] {
            let error = Notifier::to(OsStr::new(target)).err().unwrap();
            assert_eq!(error.kind(), io::ErrorKind::InvalidInput, "{target:?}");
        }
        assert!(Notifier::to(OsStr::new("vsock:2:1234")).is_err());
    }

    #[test]
    fn the_watchdog_interval_belongs_to_the_named_process_only() {
        let os = |text: &'static str| Some(OsStr::new(text));
        assert_eq!(watchdog_interval(os("30000000"), None, 7), Some(Duration::from_secs(30)));
        assert_eq!(watchdog_interval(os("30000000"), os("7"), 7), Some(Duration::from_secs(30)));
        assert_eq!(watchdog_interval(os("30000000"), os("8"), 7), None);
        assert_eq!(watchdog_interval(os("0"), None, 7), None);
        assert_eq!(watchdog_interval(os("soon"), None, 7), None);
        assert_eq!(watchdog_interval(None, os("7"), 7), None);
    }

    #[test]
    fn the_watchdog_pings_only_when_every_loop_moved_and_names_a_stalled_one_once() {
        let start = Instant::now();
        let interval = Duration::from_secs(8);
        let mut watchdog = Watchdog::new(interval, &[0, 0], start);
        assert_eq!(watchdog.tick(), Duration::from_secs(2));
        // A blind timer would ping here: nothing moved.
        assert_eq!(watchdog.check(&[0, 0], start + Duration::from_secs(2)), Beat::Wait);
        assert_eq!(watchdog.check(&[1, 1], start + Duration::from_secs(3)), Beat::Ping);
        // The host loop moves but the scheduler does not.
        assert_eq!(watchdog.check(&[5, 1], start + Duration::from_secs(5)), Beat::Wait);
        assert_eq!(watchdog.check(&[9, 1], start + Duration::from_secs(7)), Beat::Stalled(vec![1]));
        assert_eq!(watchdog.check(&[12, 1], start + Duration::from_secs(9)), Beat::Wait);
        assert_eq!(watchdog.check(&[13, 2], start + Duration::from_secs(10)), Beat::Ping);
        assert_eq!(watchdog.check(&[13, 2], start + Duration::from_secs(14)), Beat::Stalled(vec![0, 1]));
    }
}
