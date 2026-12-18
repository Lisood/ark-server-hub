//! Persisted Linux process identity, live handles for using it safely, and the `/proc` readers the
//! process adapter, the install guard and the cgroup adapter share (LINUX_RELEASE_PLAN.md
//! "Ownership and shutdown").
use serde::{Deserialize, Serialize};
use std::ffi::OsStr;
use std::fs;
use std::io::{self, ErrorKind};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub enum ProcessIdentity {
    #[serde(rename = "linux_process_v1")]
    LinuxV1 {
        pid: libc::pid_t,
        start_time: u64,
        boot_id: String,
    },
}

impl ProcessIdentity {
    /// Record a live process and return a pidfd for use until the caller is done.
    pub fn capture(pid: libc::pid_t) -> io::Result<Option<(Self, OwnedFd)>> {
        let boot_id = boot_id()?;
        Ok(open_live(pid)?.map(|(fd, start_time)| (Self::LinuxV1 { pid, start_time, boot_id }, fd)))
    }

    /// Return a pidfd only for the same live process. Use it for waits and signals.
    /// A dead process, a reused PID or a record from a different boot returns `None`.
    pub fn open(&self) -> io::Result<Option<OwnedFd>> {
        let Self::LinuxV1 {
            pid,
            start_time,
            boot_id: recorded_boot,
        } = self;
        if *recorded_boot != boot_id()? {
            return Ok(None);
        }
        Ok(open_live(*pid)?.and_then(|(fd, seen)| (seen == *start_time).then_some(fd)))
    }
}

pub struct CgroupMembers {
    pub pids: Vec<libc::pid_t>,
    pub hidden: usize,
}

/// Read membership of the cgroup itself. Callers must treat `hidden > 0` as occupied.
pub fn read_cgroup_procs(cgroup: &Path) -> io::Result<CgroupMembers> {
    let text = fs::read_to_string(cgroup.join("cgroup.procs"))?;
    parse_cgroup_procs(&text)
}

fn parse_cgroup_procs(text: &str) -> io::Result<CgroupMembers> {
    let mut pids = Vec::new();
    let mut hidden = 0;
    for line in text.lines() {
        if line == "0" {
            hidden += 1;
        } else {
            let pid = line
                .parse::<libc::pid_t>()
                .ok()
                .filter(|pid| *pid > 0)
                .ok_or_else(|| io::Error::new(ErrorKind::InvalidData, "invalid PID in cgroup.procs"))?;
            pids.push(pid);
        }
    }
    // The kernel can return duplicates during migration or PID reuse.
    pids.sort_unstable();
    pids.dedup();
    Ok(CgroupMembers { pids, hidden })
}

fn boot_id() -> io::Result<String> {
    Ok(fs::read_to_string("/proc/sys/kernel/random/boot_id")?.trim().to_owned())
}

fn open_live(pid: libc::pid_t) -> io::Result<Option<(OwnedFd, u64)>> {
    if pid <= 0 {
        return Err(io::Error::new(ErrorKind::InvalidInput, "process ID must be positive"));
    }
    // SAFETY: pidfd_open takes a pid and zero flags and returns a fresh close-on-exec fd.
    let raw_fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0_i32) };
    if raw_fd < 0 {
        let error = io::Error::last_os_error();
        return if error.raw_os_error() == Some(libc::ESRCH) {
            Ok(None)
        } else {
            Err(error)
        };
    }
    // SAFETY: a successful pidfd_open returns an owned file descriptor.
    let fd = unsafe { OwnedFd::from_raw_fd(raw_fd as libc::c_int) };
    let stat = fs::read(format!("/proc/{pid}/stat"));
    // If the pidfd has exited, /proc may already describe a replacement with the same PID.
    if !is_alive(&fd)? {
        return Ok(None);
    }
    Ok(Some((fd, parse_start_time(&stat?)?)))
}

fn is_alive(fd: &OwnedFd) -> io::Result<bool> {
    let mut poll = libc::pollfd {
        fd: fd.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    loop {
        // SAFETY: poll receives one valid pollfd and a zero timeout.
        match unsafe { libc::poll(&mut poll, 1, 0) } {
            0 => return Ok(true),
            1 if poll.revents & (libc::POLLIN | libc::POLLHUP) != 0 => return Ok(false),
            -1 => {
                let error = io::Error::last_os_error();
                if error.kind() != ErrorKind::Interrupted {
                    return Err(error);
                }
            }
            _ => return Err(io::Error::other("unexpected pidfd polling event")),
        }
    }
}

fn parse_start_time(stat: &[u8]) -> io::Result<u64> {
    stat_field(stat, 22)
}

/// Field `number` (as proc(5) counts them, from 3) of a `/proc/<pid>/stat` line.
fn stat_field<T: std::str::FromStr>(stat: &[u8], number: usize) -> io::Result<T> {
    let invalid = || io::Error::new(ErrorKind::InvalidData, format!("missing or invalid field {number} in /proc stat"));
    // comm can contain parentheses, spaces and non-UTF-8 bytes. The fields after it cannot
    // contain a closing parenthesis. Their first token is field 3 (state).
    let end = stat.iter().rposition(|&byte| byte == b')').ok_or_else(invalid)?;
    let field = stat[end + 1..]
        .split(u8::is_ascii_whitespace)
        .filter(|part| !part.is_empty())
        .nth(number.checked_sub(3).ok_or_else(invalid)?)
        .ok_or_else(invalid)?;
    std::str::from_utf8(field)
        .ok()
        .and_then(|text| text.parse().ok())
        .ok_or_else(invalid)
}

/// What one read of `/proc/<pid>/stat` says about a process.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Stat {
    pub parent: libc::pid_t,
    /// User and system time, in clock ticks.
    pub cpu_ticks: u64,
    /// Clock ticks after boot (`CLOCK_BOOTTIME`).
    pub start_time: u64,
}

fn parse_stat(stat: &[u8]) -> io::Result<Stat> {
    Ok(Stat {
        parent: stat_field(stat, 4)?,
        cpu_ticks: stat_field::<u64>(stat, 14)?.saturating_add(stat_field(stat, 15)?),
        start_time: stat_field(stat, 22)?,
    })
}

/// Reads `/proc/<pid>/stat`. Without a pidfd held and checked after the read it may describe a
/// process that has since been replaced, so use `LiveProcess::stat` for one that must be the same.
pub fn read_stat(pid: libc::pid_t) -> io::Result<Stat> {
    parse_stat(&fs::read(format!("/proc/{pid}/stat"))?)
}

/// Clock ticks per second, as `/proc` counts CPU and start times.
pub fn ticks_per_second() -> u64 {
    // SAFETY: sysconf takes a plain name and returns -1 on failure.
    let ticks = unsafe { libc::sysconf(libc::_SC_CLK_TCK) };
    u64::try_from(ticks).ok().filter(|ticks| *ticks > 0).unwrap_or(100)
}

/// Time since boot, the clock `/proc` start times count on, including time suspended.
pub fn since_boot() -> io::Result<std::time::Duration> {
    // SAFETY: an all-zero timespec is valid, and clock_gettime writes one through a live pointer.
    let mut now: libc::timespec = unsafe { std::mem::zeroed() };
    // SAFETY: as above.
    if unsafe { libc::clock_gettime(libc::CLOCK_BOOTTIME, &mut now) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(std::time::Duration::new(
        u64::try_from(now.tv_sec).unwrap_or(0),
        u32::try_from(now.tv_nsec).unwrap_or(0),
    ))
}

/// A live process held by pidfd, with the start time read while it was certainly that process.
/// Signals go through the pidfd, so a reused PID is never signalled, and every `/proc` read is
/// checked against the pidfd afterwards, so a read of a replacement is never returned.
#[derive(Debug)]
pub struct LiveProcess {
    fd: OwnedFd,
    pid: libc::pid_t,
    start_time: u64,
}

impl LiveProcess {
    /// None when no process has this PID.
    pub fn open(pid: libc::pid_t) -> io::Result<Option<Self>> {
        Ok(open_live(pid)?.map(|(fd, start_time)| Self { fd, pid, start_time }))
    }

    pub fn pid(&self) -> libc::pid_t {
        self.pid
    }

    /// Clock ticks after boot, which with the PID and boot names this process for good.
    pub fn start_time(&self) -> u64 {
        self.start_time
    }

    /// Whether it still runs. An exited process that nobody reaped yet counts as ended.
    pub fn alive(&self) -> bool {
        is_alive(&self.fd).unwrap_or(false)
    }

    /// Sends `signal` through the pidfd. False when the process had already ended.
    pub fn signal(&self, signal: libc::c_int) -> io::Result<bool> {
        // SAFETY: pidfd_send_signal takes the live pidfd, a signal number, a null info and no flags.
        let result = unsafe {
            libc::syscall(
                libc::SYS_pidfd_send_signal,
                self.fd.as_raw_fd(),
                signal,
                std::ptr::null::<libc::siginfo_t>(),
                0_u32,
            )
        };
        if result == 0 {
            return Ok(true);
        }
        let error = io::Error::last_os_error();
        if error.raw_os_error() == Some(libc::ESRCH) {
            Ok(false)
        } else {
            Err(error)
        }
    }

    /// Reads `/proc/<pid>/<name>`. None when the process ended, so the text may be a replacement's.
    pub fn read(&self, name: &str) -> io::Result<Option<Vec<u8>>> {
        let read = fs::read(format!("/proc/{}/{name}", self.pid));
        self.checked(read)
    }

    /// Where `/proc/<pid>/<name>` links to (`exe`, `cwd`, `fd/3`), checked as `read` is.
    pub fn link(&self, name: &str) -> io::Result<Option<PathBuf>> {
        let read = fs::read_link(format!("/proc/{}/{name}", self.pid));
        self.checked(read)
    }

    /// The file `/proc/<pid>/<name>` reaches, checked as `read` is.
    pub fn metadata(&self, name: &str) -> io::Result<Option<fs::Metadata>> {
        let read = fs::metadata(format!("/proc/{}/{name}", self.pid));
        self.checked(read)
    }

    pub fn stat(&self) -> io::Result<Option<Stat>> {
        self.read("stat")?.map(|stat| parse_stat(&stat)).transpose()
    }

    /// The cgroup v2 path of this live process, checked against the pidfd so a replacement's path is never returned.
    pub fn cgroup(&self) -> io::Result<Option<PathBuf>> {
        self.read("cgroup")?
            .map(|bytes| {
                let text = std::str::from_utf8(&bytes).map_err(|_| io::Error::new(ErrorKind::InvalidData, "non-UTF-8 /proc cgroup"))?;
                parse_cgroup(text)
            })
            .transpose()
    }

    fn checked<T>(&self, read: io::Result<T>) -> io::Result<Option<T>> {
        // A dead process never comes back, so one still alive after the read was the one read.
        if !self.alive() {
            return Ok(None);
        }
        read.map(Some)
    }
}

/// Every PID `/proc` lists, in no particular order.
pub fn all_pids() -> io::Result<Vec<libc::pid_t>> {
    Ok(fs::read_dir("/proc")?
        .filter_map(|entry| entry.ok()?.file_name().to_str()?.parse::<libc::pid_t>().ok())
        .filter(|pid| *pid > 0)
        .collect())
}

/// The cgroup v2 path of a process, relative to the cgroup mount (`/proc/<pid>/cgroup`, line `0::`).
pub fn cgroup_of(pid: libc::pid_t) -> io::Result<PathBuf> {
    parse_cgroup(&fs::read_to_string(format!("/proc/{pid}/cgroup"))?)
}

fn parse_cgroup(text: &str) -> io::Result<PathBuf> {
    let path = text
        .lines()
        .find_map(|line| line.strip_prefix("0::"))
        .ok_or_else(|| io::Error::new(ErrorKind::Unsupported, "the process is in no cgroup v2 hierarchy"))?;
    Ok(PathBuf::from(path.trim_start_matches('/')))
}

/// The arguments of `/proc/<pid>/cmdline`. Wine rewrites it to the Windows command line.
pub fn arguments(cmdline: &[u8]) -> Vec<&OsStr> {
    cmdline
        .split(|byte| *byte == 0)
        .filter(|part| !part.is_empty())
        .map(OsStr::from_bytes)
        .collect()
}

/// The file name at the end of a path in either spelling (`/srv/x/a.exe` or `Z:\srv\x\a.exe`).
pub fn last_name(path: &OsStr) -> &OsStr {
    let bytes = path.as_bytes();
    let start = bytes.iter().rposition(|byte| matches!(byte, b'/' | b'\\')).map_or(0, |at| at + 1);
    OsStr::from_bytes(&bytes[start..])
}

/// The effective uid of a process, from `/proc/<pid>/status`, or None for a zombie: it has released
/// its memory and files, and with no memory the kernel shows its fd folder as root's.
fn effective_uid(pid: libc::pid_t) -> io::Result<Option<libc::uid_t>> {
    let status = fs::read_to_string(format!("/proc/{pid}/status"))?;
    if status
        .lines()
        .any(|line| line.starts_with("State:\tZ") || line.starts_with("State:\tX"))
    {
        // A leader that ended while other threads run shows Z too: those threads may hold install
        // files the leader's own entries no longer show, so it can't be judged.
        return match fs::read_dir(format!("/proc/{pid}/task")).map(Iterator::count) {
            Ok(tasks) if tasks <= 1 => Ok(None),
            Ok(_) => Err(io::Error::new(ErrorKind::ResourceBusy, "its leader ended but other threads run")),
            Err(error) => Err(error),
        };
    }
    status
        .lines()
        .find_map(|line| line.strip_prefix("Uid:"))
        .and_then(|ids| ids.split_whitespace().nth(1)?.parse().ok())
        .map(Some)
        .ok_or_else(|| io::Error::new(ErrorKind::InvalidData, "no Uid line in /proc status"))
}

/// The device and inode of every file `/proc/<pid>/maps` names, which for a Windows program
/// under Wine includes the program itself and its DLLs.
fn mapped_files(maps: &[u8]) -> Vec<(u64, u64, &OsStr)> {
    maps.split(|byte| *byte == b'\n')
        .filter_map(|line| {
            let mut fields = line.splitn(6, |byte| *byte == b' ');
            let (_, _, _, device, inode) = (fields.next()?, fields.next()?, fields.next()?, fields.next()?, fields.next()?);
            let inode: u64 = std::str::from_utf8(inode).ok()?.parse().ok().filter(|inode| *inode != 0)?;
            let (major, minor) = std::str::from_utf8(device).ok()?.split_once(':')?;
            let device = libc::makedev(u32::from_str_radix(major, 16).ok()?, u32::from_str_radix(minor, 16).ok()?);
            let path = fields.next().map_or(&[][..], |rest| rest.trim_ascii_start());
            Some((device, inode, OsStr::from_bytes(path)))
        })
        .collect()
}

/// Whether `/proc/<pid>/maps` holds the file with this device and inode.
pub fn maps_hold(maps: &[u8], device: u64, inode: u64) -> bool {
    mapped_files(maps).iter().any(|(dev, ino, _)| (*dev, *ino) == (device, inode))
}

/// The processes among `pids` with `file` open, by device and inode. Processes that ended or
/// whose descriptors can't be read are left out.
pub fn fd_holders(pids: &[libc::pid_t], device: u64, inode: u64) -> Vec<libc::pid_t> {
    pids.iter()
        .copied()
        .filter(|pid| {
            fs::read_dir(format!("/proc/{pid}/fd")).is_ok_and(|entries| {
                entries
                    .filter_map(Result::ok)
                    .any(|entry| fs::metadata(entry.path()).is_ok_and(|meta| (meta.dev(), meta.ino()) == (device, inode)))
            })
        })
        .collect()
}

/// A process the install guard found using an install, and how.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct InstallUser {
    pub pid: libc::pid_t,
    pub why: &'static str,
}

/// Every other process that runs from, works in, maps or holds open anything under `install`, or
/// whose command line names it in either spelling. A process of this account (or any, as root)
/// that can't be read counts too, as it might. Another account's processes can only be judged by
/// their command line, and install roots are 0700 so they can't run from one without root.
pub fn install_users(install: &Path) -> io::Result<Vec<InstallUser>> {
    let root = fs::canonicalize(install)?;
    let own = std::process::id();
    // SAFETY: geteuid has no arguments.
    let me = unsafe { libc::geteuid() };
    let mut pending = all_pids()?;
    pending.retain(|&pid| u32::try_from(pid) != Ok(own));
    let mut users = scan_install_users(
        pending,
        |pid| uses_install(pid, &root, me),
        || {
            std::thread::sleep(std::time::Duration::from_millis(20));
        },
    )?;
    // Distinct primary groups hide game descriptors from the Hub. Resolve unknowns via the
    // unit's probe helper, or fall back to its verified launch record during startup/teardown
    // so an unrelated starting/stopping sibling never poisons other installs.
    filter_unreadable_users(
        &mut users,
        |pid| super::cgroup::GameCgroup::of_process(pid).ok(),
        |group| super::game_probe::ask(group, super::game_probe::Check::Install(root.clone())),
        |group| {
            let id = super::game::unit_instance(group.path())?;
            if super::cgroup::GameCgroup::of_unit(&id).ok().flatten().as_ref() != Some(group) {
                return None;
            }
            super::game::unit_shares_install(&id, &root)
        },
    );
    Ok(users)
}

fn filter_unreadable_users(
    users: &mut Vec<InstallUser>,
    mut group_of: impl FnMut(libc::pid_t) -> Option<super::cgroup::GameCgroup>,
    mut probe: impl FnMut(&super::cgroup::GameCgroup) -> Option<bool>,
    mut shares_install: impl FnMut(&super::cgroup::GameCgroup) -> Option<bool>,
) {
    let mut checked = std::collections::HashMap::new();
    users.retain(|user| {
        if user.why != UNREADABLE {
            return true;
        }
        let Some(group) = group_of(user.pid) else {
            return true;
        };
        let busy = *checked.entry(group.path().to_owned()).or_insert_with(|| match probe(&group) {
            Some(busy) => busy,
            None => shares_install(&group) != Some(false),
        });
        busy || group_of(user.pid).as_ref() != Some(&group)
    });
}

fn scan_install_users(
    mut pending: Vec<libc::pid_t>,
    mut inspect: impl FnMut(libc::pid_t) -> io::Result<Option<&'static str>>,
    mut wait: impl FnMut(),
) -> io::Result<Vec<InstallUser>> {
    // An exec or exit can make /proc temporarily unreadable. Retry together so
    // isolated units cost one grace period, while every unknown still blocks removal.
    let mut users = Vec::new();
    for attempt in 0..=25 {
        if pending.is_empty() {
            break;
        }
        if attempt != 0 {
            wait();
        }
        let mut retry = Vec::new();
        for pid in pending {
            match inspect(pid)? {
                Some(UNREADABLE) if attempt < 25 => retry.push(pid),
                Some(why) => users.push(InstallUser { pid, why }),
                None => {}
            }
        }
        pending = retry;
    }
    users.sort_by_key(|user| user.pid);
    Ok(users)
}

const UNREADABLE: &str = "can't be read";

pub(super) fn uses_install(pid: libc::pid_t, root: &Path, me: libc::uid_t) -> io::Result<Option<&'static str>> {
    // A process that ends while it is looked at no longer uses anything.
    let gone = |error: &io::Error| matches!(error.raw_os_error(), Some(libc::ENOENT | libc::ESRCH));
    let uid = match effective_uid(pid) {
        Ok(Some(uid)) => uid,
        Ok(None) => return Ok(None),
        Err(error) if gone(&error) => return Ok(None),
        Err(error) if error.kind() == ErrorKind::ResourceBusy => return Ok(Some(UNREADABLE)),
        Err(error) => return Err(error),
    };
    let readable = me == 0 || uid == me;
    match fs::read(format!("/proc/{pid}/cmdline")) {
        Ok(line) if arguments(&line).iter().any(|arg| names_path(arg, root)) => return Ok(Some("names the install on its command line")),
        Ok(_) => {}
        Err(error) if gone(&error) => return Ok(None),
        Err(_) if readable => return Ok(Some(UNREADABLE)),
        Err(_) => {}
    }
    if !readable {
        return Ok(None);
    }
    let under = |link: &Path| {
        let bytes = link.as_os_str().as_bytes();
        let bytes = bytes.strip_suffix(b" (deleted)").unwrap_or(bytes);
        Path::new(OsStr::from_bytes(bytes)).starts_with(root)
    };
    let unreadable = |error: io::Error| -> Option<&'static str> { (!gone(&error)).then_some(UNREADABLE) };
    for (name, why) in [
        ("exe", "runs a program from the install"),
        ("cwd", "works in the install"),
        ("root", "runs inside the install"),
    ] {
        match fs::read_link(format!("/proc/{pid}/{name}")) {
            Ok(link) if under(&link) => return Ok(Some(why)),
            Ok(_) => {}
            // Kernel threads and zombies have no program or folder.
            Err(error) => {
                if let Some(why) = unreadable(error) {
                    return Ok(Some(why));
                }
            }
        }
    }
    match fs::read(format!("/proc/{pid}/maps")) {
        Ok(maps) if mapped_files(&maps).iter().any(|(_, _, path)| under(Path::new(path))) => {
            return Ok(Some("has a file of the install loaded"))
        }
        Ok(_) => {}
        Err(error) => {
            if let Some(why) = unreadable(error) {
                return Ok(Some(why));
            }
        }
    }
    match fs::read_dir(format!("/proc/{pid}/fd")) {
        Ok(entries) => {
            for entry in entries.filter_map(Result::ok) {
                if fs::read_link(entry.path()).is_ok_and(|link| under(&link)) {
                    return Ok(Some("has a file of the install open"));
                }
            }
        }
        Err(error) => {
            if let Some(why) = unreadable(error) {
                return Ok(Some(why));
            }
        }
    }
    Ok(None)
}

/// Whether a command-line argument names `root` or something under it, as a Linux path or as
/// Wine's `Z:\` spelling of one (any case, as Windows paths are).
fn names_path(arg: &OsStr, root: &Path) -> bool {
    let arg = arg.as_bytes();
    let unix = root.as_os_str().as_bytes();
    let windows: Vec<u8> = b"z:"
        .iter()
        .copied()
        .chain(
            unix.iter()
                .map(|byte| if *byte == b'/' { b'\\' } else { byte.to_ascii_lowercase() }),
        )
        .collect();
    let lower = arg.to_ascii_lowercase();
    contains_path(arg, unix) || contains_path(&lower, &windows)
}

/// Whether `path` occurs in `text` as a whole path or a folder of one, not as the start of a longer name.
fn contains_path(text: &[u8], path: &[u8]) -> bool {
    !path.is_empty()
        && (0..text.len().saturating_sub(path.len() - 1))
            .any(|at| text[at..].starts_with(path) && matches!(text.get(at + path.len()), None | Some(b'/' | b'\\' | b'"' | b' ' | b'?')))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::{self, Command};

    #[test]
    fn stat_comm_can_contain_parentheses_spaces_and_non_utf8() {
        let mut stat = b"123 (a ) ( test \xff) S ".to_vec();
        stat.extend((4..=23).map(|field| field.to_string()).collect::<Vec<_>>().join(" ").bytes());
        assert_eq!(parse_start_time(&stat).unwrap(), 22);
        assert!(parse_start_time(b"123 (incomplete) S").is_err());
    }

    #[test]
    fn own_identity_is_live_and_round_trips_in_tagged_form() {
        let pid = process::id().try_into().unwrap();
        let (identity, fd) = ProcessIdentity::capture(pid).unwrap().unwrap();
        assert!(is_alive(&fd).unwrap());
        assert!(identity.open().unwrap().is_some());

        let value = serde_json::to_value(&identity).unwrap();
        let ProcessIdentity::LinuxV1 { start_time, boot_id, .. } = &identity;
        assert_eq!(
            value,
            serde_json::json!({"linux_process_v1": {"pid": pid, "start_time": start_time, "boot_id": boot_id}})
        );
        assert_eq!(serde_json::from_value::<ProcessIdentity>(value.clone()).unwrap(), identity);
        assert!(serde_json::from_value::<ProcessIdentity>(value["linux_process_v1"].clone()).is_err());

        #[derive(Deserialize)]
        struct LegacyRecord {
            #[serde(rename = "pid")]
            _pid: libc::pid_t,
        }
        assert!(serde_json::from_value::<LegacyRecord>(value).is_err());
    }

    #[test]
    fn wrong_boot_or_start_time_counts_as_stopped() {
        let pid = process::id().try_into().unwrap();
        let (identity, _) = ProcessIdentity::capture(pid).unwrap().unwrap();
        let ProcessIdentity::LinuxV1 { start_time, boot_id, .. } = identity;
        let wrong_boot = ProcessIdentity::LinuxV1 {
            pid,
            start_time,
            boot_id: "another-boot".into(),
        };
        let wrong_start = ProcessIdentity::LinuxV1 {
            pid,
            start_time: start_time + 1,
            boot_id,
        };
        assert!(wrong_boot.open().unwrap().is_none());
        assert!(wrong_start.open().unwrap().is_none());
    }

    #[test]
    fn killed_child_counts_as_stopped() {
        let mut child = Command::new("sleep").arg("60").spawn().unwrap();
        let captured = ProcessIdentity::capture(child.id().try_into().unwrap());
        let killed = child.kill();
        child.wait().unwrap();
        killed.unwrap();
        let (identity, fd) = captured.unwrap().unwrap();
        assert!(!is_alive(&fd).unwrap());
        assert!(identity.open().unwrap().is_none());
    }

    #[test]
    fn own_cgroup_lists_own_pid() {
        let memberships = fs::read_to_string("/proc/self/cgroup").unwrap();
        let path = memberships.lines().find_map(|line| line.strip_prefix("0::/")).unwrap();
        let members = read_cgroup_procs(&Path::new("/sys/fs/cgroup").join(path)).unwrap();
        assert!(members.pids.contains(&process::id().try_into().unwrap()));
    }

    #[test]
    fn stat_gives_the_parent_cpu_time_and_start() {
        let mut stat = b"7 (x) S ".to_vec();
        stat.extend((4..=23).map(|field| field.to_string()).collect::<Vec<_>>().join(" ").bytes());
        assert_eq!(
            parse_stat(&stat).unwrap(),
            Stat {
                parent: 4,
                cpu_ticks: 14 + 15,
                start_time: 22
            }
        );
        let own = read_stat(process::id().try_into().unwrap()).unwrap();
        // SAFETY: getppid has no arguments.
        assert_eq!(own.parent, unsafe { libc::getppid() });
    }

    #[test]
    fn a_cgroup_v2_line_names_the_path_below_the_mount() {
        assert_eq!(
            parse_cgroup("0::/system.slice/system-ark\\x2dhub\\x2dgame.slice/ark-hub-game@a.service\n").unwrap(),
            Path::new("system.slice/system-ark\\x2dhub\\x2dgame.slice/ark-hub-game@a.service")
        );
        assert!(parse_cgroup("12:cpu:/x\n").is_err(), "cgroup v1 only");
    }

    #[test]
    fn maps_give_device_inode_and_path_and_names_take_either_spelling() {
        let maps = b"5555-5556 r--p 00000000 fd:01 1234                       /srv/a b/ArkAscendedServer.exe\n\
                     7777-7778 rw-p 00000000 00:00 0 \n7f00-7f01 r-xp 00000000 103:02 99 /usr/lib/libc.so.6 (deleted)\n";
        let files = mapped_files(maps);
        assert_eq!(files.len(), 2, "anonymous memory has no file");
        assert_eq!(
            files[0],
            (libc::makedev(0xfd, 1), 1234, OsStr::new("/srv/a b/ArkAscendedServer.exe"))
        );
        assert!(maps_hold(maps, libc::makedev(0x103, 2), 99) && !maps_hold(maps, libc::makedev(0xfd, 1), 99));
        assert_eq!(last_name(OsStr::new("Z:\\srv\\x\\ArkAscendedServer.exe")), "ArkAscendedServer.exe");
        assert_eq!(last_name(OsStr::new("/srv/x/steamcmd")), "steamcmd");
        let root = Path::new("/srv/ark/One");
        for named in [
            "/srv/ark/One",
            "/srv/ark/One/ShooterGame",
            "Z:\\SRV\\ark\\one\\ShooterGame\\x.exe",
            "\"/srv/ark/One\"",
        ] {
            assert!(names_path(OsStr::new(named), root), "{named}");
        }
        for other in ["/srv/ark/OneMore", "/srv/ark", "Z:\\srv\\ark\\Two", "One"] {
            assert!(!names_path(OsStr::new(other), root), "{other}");
        }
        assert_eq!(arguments(b"a\0b c\0\0"), [OsStr::new("a"), OsStr::new("b c")]);
    }

    #[test]
    fn install_guard_retries_unreadable_processes_together_and_fails_closed() {
        let mut waits = 0;
        let mut transient = true;
        let found = scan_install_users(
            vec![3, 2, 1],
            |pid| {
                if pid == 2 && !std::mem::take(&mut transient) {
                    return Ok(None);
                }
                Ok(Some(UNREADABLE))
            },
            || waits += 1,
        )
        .unwrap();
        assert_eq!(waits, 25);
        assert_eq!(
            found,
            [InstallUser { pid: 1, why: UNREADABLE }, InstallUser { pid: 3, why: UNREADABLE }]
        );
    }

    #[test]
    fn the_install_guard_sees_every_way_a_process_uses_an_install() {
        use std::io::{BufRead, BufReader};
        use std::process::Stdio;
        let root = crate::paths::TestDir::new("install-guard");
        let install = root.join("install");
        fs::create_dir_all(install.join("Saved")).unwrap();
        fs::write(install.join("Saved").join("world.ark"), "world").unwrap();
        let ready = |mut child: std::process::Child| {
            let mut line = String::new();
            BufReader::new(child.stdout.take().unwrap()).read_line(&mut line).unwrap();
            assert_eq!(line.trim(), "ready");
            child
        };
        let users = || install_users(&install).unwrap();
        // An ended child not yet reaped holds nothing, though the kernel hides its descriptors.
        let mut zombie = Command::new("true").spawn().unwrap();
        let zombied =
            |child: &std::process::Child| fs::read_to_string(format!("/proc/{}/status", child.id())).is_ok_and(|s| s.contains("State:\tZ"));
        while !zombied(&zombie) {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert_eq!(users(), [], "nothing uses it");
        zombie.wait().unwrap();
        let cases = [
            (
                Command::new("sh")
                    .args(["-c", "echo ready; exec sleep 30"])
                    .current_dir(&install)
                    .stdout(Stdio::piped())
                    .spawn()
                    .unwrap(),
                "works in the install",
            ),
            (
                // The shell keeps its own command line while it waits to read.
                Command::new("sh")
                    .args(["-c", "exec 3<\"$0\"; echo ready; read -r _"])
                    .arg(install.join("Saved").join("world.ark"))
                    .stdin(Stdio::piped())
                    .stdout(Stdio::piped())
                    .spawn()
                    .unwrap(),
                "names the install on its command line",
            ),
            (
                Command::new("sh")
                    .args(["-c", "exec 3<Saved/world.ark; cd /; echo ready; exec sleep 30"])
                    .current_dir(&install)
                    .stdout(Stdio::piped())
                    .spawn()
                    .unwrap(),
                "has a file of the install open",
            ),
        ];
        for (child, why) in cases {
            let mut child = ready(child);
            let pid = libc::pid_t::try_from(child.id()).unwrap();
            assert!(users().contains(&InstallUser { pid, why }), "{why}: {:?}", users());
            child.kill().unwrap();
            child.wait().unwrap();
        }
        assert_eq!(users(), [], "a process that ended uses nothing");
        assert!(install_users(&root.join("missing")).is_err(), "a missing install can't be judged");
    }

    #[test]
    fn zero_pid_marks_a_hidden_cgroup_member() {
        let members = parse_cgroup_procs("0\n").unwrap();
        assert!(members.pids.is_empty());
        assert_eq!(members.hidden, 1);
    }

    #[test]
    fn unreadable_sibling_starting_or_stopping_only_blocks_its_own_install() {
        use super::super::cgroup::GameCgroup;
        let unrelated = GameCgroup::at("/sys/fs/cgroup/system.slice/ark-hub-game@other.service");
        let same = GameCgroup::at("/sys/fs/cgroup/system.slice/ark-hub-game@same.service");
        let unknown = GameCgroup::at("/sys/fs/cgroup/system.slice/ark-hub-game@broken.service");
        let probed_busy = GameCgroup::at("/sys/fs/cgroup/system.slice/ark-hub-game@busy.service");
        let probed_idle = GameCgroup::at("/sys/fs/cgroup/system.slice/ark-hub-game@idle.service");

        let mut users = vec![
            InstallUser { pid: 10, why: UNREADABLE },
            InstallUser { pid: 11, why: UNREADABLE },
            InstallUser { pid: 12, why: UNREADABLE },
            InstallUser { pid: 13, why: UNREADABLE },
            InstallUser { pid: 14, why: UNREADABLE },
            InstallUser {
                pid: 15,
                why: "works in the install",
            },
        ];
        filter_unreadable_users(
            &mut users,
            |pid| match pid {
                10 => Some(unrelated.clone()),
                11 => Some(same.clone()),
                12 => Some(unknown.clone()),
                13 => Some(probed_busy.clone()),
                14 => Some(probed_idle.clone()),
                _ => None,
            },
            |group| {
                if group == &probed_busy {
                    Some(true)
                } else if group == &probed_idle {
                    Some(false)
                } else {
                    None
                }
            },
            |group| {
                if group == &unrelated {
                    Some(false)
                } else if group == &same {
                    Some(true)
                } else {
                    None
                }
            },
        );
        let pids: Vec<_> = users.into_iter().map(|u| u.pid).collect();
        assert_eq!(pids, [11, 12, 13, 15]);
    }
}
