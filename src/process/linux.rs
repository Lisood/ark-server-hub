//! Linux process control. A process is held by pidfd with its start time, so a reused PID is never
//! read, adopted or signalled (src/linux/process.rs). Lookups walk `/proc` and match a program by
//! device and inode: as the running executable of a native program, or, for a Windows program under
//! Wine, as a file its process maps whose command line names it. The game's own unit cgroup answers
//! for the processes of one run (src/linux/cgroup.rs).
use crate::linux::cgroup::GameCgroup;
use crate::linux::process::{self as proc_fs, LiveProcess};
use std::collections::HashSet;
use std::ffi::OsStr;
use std::io::{self, ErrorKind};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::process::Command;
use std::sync::Arc;
use std::time::{Duration, Instant};

#[path = "common.rs"]
mod common;
pub use common::*;

/// A live process held by pidfd, with a private CPU sampling cursor for each copy.
#[derive(Clone)]
pub struct Process {
    live: Arc<LiveProcess>,
    last_cpu: u64,
    last_sample: std::time::Instant,
}

impl Process {
    /// The arguments it was started with, joined by spaces, with any that hold a space quoted. Wine
    /// shows a Windows program's own command line here.
    pub fn command_line(&self) -> Option<String> {
        let line = self.live.read("cmdline").ok()??;
        let parts: Vec<String> = proc_fs::arguments(&line)
            .into_iter()
            .map(|arg| {
                let arg = arg.to_string_lossy();
                if arg.contains(' ') && !arg.contains('"') {
                    format!("\"{arg}\"")
                } else {
                    arg.into_owned()
                }
            })
            .collect();
        (!parts.is_empty()).then(|| parts.join(" "))
    }

    /// None when no process has this id.
    pub fn open(pid: u32) -> Option<Self> {
        let live = LiveProcess::open(libc::pid_t::try_from(pid).ok()?).ok()??;
        Some(Self {
            live: Arc::new(live),
            last_cpu: 0,
            last_sample: std::time::Instant::now(),
        })
    }

    /// A pidfd needs no rights over the process, so watching is the same as opening. Whether a
    /// kill is allowed is the kernel's answer at the time.
    pub fn open_or_watch(pid: u32) -> Option<Self> {
        Self::open(pid)
    }

    pub fn pid(&self) -> u32 {
        u32::try_from(self.live.pid()).unwrap_or(0)
    }

    pub fn alive(&self) -> bool {
        self.live.alive()
    }

    /// Whether the process is gone or now going: SIGKILL through the pidfd, so a process that has
    /// ended and whose id was given to another is never touched.
    pub fn kill(&self) -> bool {
        self.live.signal(libc::SIGKILL).is_ok() || !self.alive()
    }

    pub(crate) fn terminate(&self) -> std::io::Result<bool> {
        self.live.signal(libc::SIGTERM)
    }

    /// Whether it is (still) running from `program`: its executable, or for Wine a mapped file
    /// that its command line names.
    pub(crate) fn runs(&self, program: &Path) -> bool {
        ProgramId::of(program).is_some_and(|id| id.run_by(&self.live) == Some(true))
    }

    /// Applies a live priority change through the same helpers used for startup.
    pub fn set_priority(&self, server: &str, level: u8) -> bool {
        match game_unit(&self.live) {
            Some((id, _)) => match crate::linux::weight::apply_weight(&id, level.into()) {
                Ok(()) => true,
                Err(error) => {
                    crate::engine::write_app_log(server, &format!("Couldn't set the game unit's CPU weight: {error}"));
                    false
                }
            },
            None if level == 0 || PRIORITY_NAMES.get(level as usize).is_none() => true,
            None => {
                crate::engine::write_app_log(server, "Couldn't set the CPU weight because the game is outside its own unit.");
                false
            }
        }
    }

    /// Limits every thread it has to the chosen CPUs, or lifts any limit if none or all of them are
    /// chosen. A thread started later inherits from the one that starts it. Says whether it worked,
    /// with the reason left in the app log under `server`, its name.
    pub fn set_cpus(&self, server: &str, mask: u64, extra: &[u32]) -> bool {
        let all: Vec<u32> = cpus().iter().map(|cpu| cpu.index()).collect();
        let mut chosen: Vec<u32> = all.iter().copied().filter(|index| cpu_chosen(mask, extra, *index)).collect();
        if chosen.is_empty() {
            // Settings from a bigger PC can name only CPUs missing here, which isn't a choice of none.
            if mask != 0 || !extra.is_empty() {
                return false;
            }
            chosen = all;
        }
        // SAFETY: cpu_set_t is a plain bit array, for which all zeroes is the empty set.
        let mut set: libc::cpu_set_t = unsafe { std::mem::zeroed() };
        for index in chosen {
            // SAFETY: CPU_SET checks the index against the set's size.
            unsafe { libc::CPU_SET(index as usize, &mut set) };
        }
        let result = if let Some((_, group)) = game_unit(&self.live) {
            set_cgroup_affinity(&group, &set, |pid| GameCgroup::of_process(pid).is_ok_and(|actual| actual == group))
        } else {
            set_process_affinity(&self.live, &set)
        };
        if let Err(error) = &result {
            crate::engine::write_app_log(server, &format!("Linux refused its CPU limit: {error}"));
        }
        result.is_ok() && self.alive()
    }

    /// How long it has been running, from its start after boot, so a server picked up after the
    /// app starts still counts from its real start.
    pub fn age(&self) -> Option<std::time::Duration> {
        let started = std::time::Duration::from_secs_f64(self.live.start_time() as f64 / proc_fs::ticks_per_second() as f64);
        proc_fs::since_boot().ok()?.checked_sub(started)
    }

    /// When it started, in clock ticks after boot. With the id it names one process in this boot,
    /// as an id can be given to a new process once the old one ends.
    pub fn created(&self) -> Option<u64> {
        Some(self.live.start_time())
    }

    /// CPU percent across all cores since the last call, and resident memory (`VmRSS`) in bytes,
    /// the closest match to the Windows working set.
    pub fn sample(&mut self) -> (f32, u64) {
        let cpu = self.live.stat().ok().flatten().map_or(self.last_cpu, |stat| stat.cpu_ticks);
        let memory = self
            .live
            .read("status")
            .ok()
            .flatten()
            .and_then(|status| status_kib(&String::from_utf8_lossy(&status), "VmRSS:"))
            .unwrap_or(0);
        let elapsed = self.last_sample.elapsed().as_secs_f32();
        let cores = cpus().len().max(1) as f32;
        let used = cpu.saturating_sub(self.last_cpu) as f32 / proc_fs::ticks_per_second() as f32;
        let first = self.last_cpu == 0;
        self.last_cpu = cpu;
        self.last_sample = std::time::Instant::now();
        let percent = if first || elapsed <= 0.0 {
            0.0
        } else {
            used / elapsed / cores * 100.0
        };
        (percent, memory)
    }

    pub(crate) fn same_handle(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.live, &other.live)
    }
}

/// A program file, by what names it for good while it exists.
struct ProgramId {
    device: u64,
    inode: u64,
    name: Vec<u8>,
}

impl ProgramId {
    fn of(program: &Path) -> Option<Self> {
        let meta = std::fs::metadata(std::path::absolute(program).ok()?).ok()?;
        Some(Self {
            device: meta.dev(),
            inode: meta.ino(),
            name: program.file_name()?.as_bytes().to_ascii_lowercase(),
        })
    }

    /// Whether the command line's first argument has this program's file name, in either spelling.
    /// AsaApiLoader loads the server into a process that keeps the loader's command line, so a
    /// process named for the loader runs the program it maps.
    fn named_by(&self, cmdline: &[u8]) -> bool {
        proc_fs::arguments(cmdline).first().is_some_and(|first| {
            let name = proc_fs::last_name(first).as_bytes();
            name.eq_ignore_ascii_case(&self.name) || name.eq_ignore_ascii_case(b"AsaApiLoader.exe")
        })
    }

    /// Whether `process` runs this program. None when it ended or couldn't be read.
    fn run_by(&self, process: &LiveProcess) -> Option<bool> {
        let exe = process.metadata("exe");
        let restricted = matches!(&exe, Err(e) if e.kind() == ErrorKind::PermissionDenied);
        if !restricted && exe.ok()?.is_some_and(|exe| (exe.dev(), exe.ino()) == (self.device, self.inode)) {
            return Some(true);
        }
        // Under Wine the executable is Wine's loader, so the program is a mapped file instead, and a
        // process that only maps it, as a backup or hash might, does not run it.
        if !self.named_by(&process.read("cmdline").ok()??) {
            return Some(false);
        }
        // Wine names each process for its image: the loader shows as AsaApiLoader.ex while it maps the
        // server for a moment, and the server it starts shows its own name, so only that one runs it.
        if self.name != b"asaapiloader.exe" {
            let comm = process.read("comm").ok()??;
            if comm.trim_ascii().eq_ignore_ascii_case(b"AsaApiLoader.ex") {
                return Some(false);
            }
        }
        match process.read("maps") {
            Ok(Some(maps)) => Some(proc_fs::maps_hold(&maps, self.device, self.inode)),
            Err(e) if restricted && e.kind() == ErrorKind::PermissionDenied => {
                let (id, group) = game_unit(process)?;
                let image = crate::linux::game::recorded_image(&id, &group, process.pid())?;
                Some(image == (self.device, self.inode) && process.alive())
            }
            _ => None,
        }
    }
}

/// The `<key>  1234 kB` line of a `/proc` status file, in bytes.
fn status_kib(status: &str, key: &str) -> Option<u64> {
    let line = status.lines().find_map(|line| line.strip_prefix(key))?;
    Some(line.trim().strip_suffix("kB")?.trim().parse::<u64>().ok()?.saturating_mul(1024))
}

/// Every process running `program`, as its id and its parent's, oldest id first.
fn running(program: &Path) -> Vec<(u32, u32)> {
    let Some(id) = ProgramId::of(program) else { return Vec::new() };
    let mut found: Vec<(u32, u32)> = proc_fs::all_pids()
        .unwrap_or_default()
        .into_iter()
        .filter_map(|pid| {
            let process = LiveProcess::open(pid).ok()??;
            if id.run_by(&process) != Some(true) {
                return None;
            }
            let parent = process.stat().ok()??.parent;
            Some((u32::try_from(pid).ok()?, u32::try_from(parent).ok()?))
        })
        .collect();
    found.sort_unstable();
    found
}

/// Lowers nothing yet on Linux; kept so long copies read the same on both systems.
// shortcut: no idle I/O priority on Linux, add ioprio_set with the PR 4 process adapter.
pub struct Background;

pub fn background() -> Background {
    Background
}

fn game_unit(process: &LiveProcess) -> Option<(String, GameCgroup)> {
    let group = GameCgroup::of_process(process.pid()).ok()?;
    let name = group.path().file_name()?.to_str()?;
    let id = name.strip_prefix("ark-hub-game@")?.strip_suffix(".service")?;
    if !process.alive() || GameCgroup::of_unit(id).ok()?? != group {
        return None;
    }
    Some((id.to_owned(), group))
}

fn set_cgroup_affinity(group: &GameCgroup, set: &libc::cpu_set_t, belongs: impl Fn(libc::pid_t) -> bool) -> io::Result<()> {
    let mut seen = HashSet::new();
    let mut result = Ok(());
    for _ in 0..5 {
        let members = group.members()?;
        if members.hidden != 0 && result.is_ok() {
            result = Err(io::Error::other("the game unit has a process outside this PID namespace"));
        }
        let previous = seen.len();
        for pid in members.pids.into_iter().filter(|&pid| seen.insert(pid)) {
            let applied = LiveProcess::open(pid).and_then(|process| match process {
                Some(process) if belongs(pid) => set_process_affinity(&process, set),
                _ => Ok(()),
            });
            result = result.and(applied);
        }
        if seen.len() == previous {
            break;
        }
    }
    result
}

fn set_process_affinity(process: &LiveProcess, set: &libc::cpu_set_t) -> io::Result<()> {
    let mut done = std::collections::HashSet::new();
    let mut result = Ok(());
    // A thread started from one not yet limited during a pass inherits the old mask: pass again
    // until a pass finds no new thread, and say so when they never stop coming.
    for pass in 0..6 {
        if pass == 5 {
            return result.and(Err(io::Error::other("its threads kept starting while the limit was set")));
        }
        let tasks = match std::fs::read_dir(format!("/proc/{}/task", process.pid())) {
            Err(error) if error.kind() == ErrorKind::NotFound && !process.alive() => return Ok(()),
            result => result?,
        };
        let mut found = false;
        for task in tasks {
            let Some(tid) = task?.file_name().to_str().and_then(|tid| tid.parse::<libc::pid_t>().ok()) else {
                continue;
            };
            if !process.alive() {
                return result;
            }
            if !done.insert(tid) {
                continue;
            }
            found = true;
            // SAFETY: the set is live for the duration of the syscall and its size matches the ABI.
            if unsafe { libc::sched_setaffinity(tid, std::mem::size_of_val(set), set) } != 0 {
                let error = io::Error::last_os_error();
                if error.raw_os_error() != Some(libc::ESRCH) {
                    result = result.and(Err(error));
                }
            }
        }
        if !found {
            break;
        }
    }
    result
}

fn online_cpu_ids(text: &str) -> Option<Vec<u32>> {
    let mut cpus = Vec::new();
    for entry in text.trim().split(',') {
        let (first, last) = entry.split_once('-').unwrap_or((entry, entry));
        let (first, last) = (first.parse::<u32>().ok()?, last.parse::<u32>().ok()?);
        if first > last {
            return None;
        }
        cpus.extend(first..=last.min(libc::CPU_SETSIZE as u32 - 1));
    }
    (!cpus.is_empty()).then_some(cpus)
}

/// Uses the kernel's online CPU numbers, including gaps and CPUs beyond the first saved mask.
pub fn cpus() -> &'static [Cpu] {
    static CPUS: std::sync::OnceLock<Vec<Cpu>> = std::sync::OnceLock::new();
    CPUS.get_or_init(|| {
        std::fs::read_to_string("/sys/devices/system/cpu/online")
            .ok()
            .and_then(|online| online_cpu_ids(&online))
            .unwrap_or_else(|| {
                let count = std::thread::available_parallelism()
                    .map_or(1, |n| n.get())
                    .min(libc::CPU_SETSIZE as usize);
                (0..count as u32).collect()
            })
            .into_iter()
            .map(|number| Cpu {
                id: 0,
                group: (number / 64) as u16,
                number: (number % 64) as u8,
            })
            .collect()
    })
}

/// Linux has no console windows to hide, so this is the plain command.
pub fn hidden(program: impl AsRef<std::ffi::OsStr>) -> Command {
    Command::new(program)
}

/// The desktop never runs elevated on Linux; the service account does the host's work.
pub fn is_elevated() -> bool {
    false
}

/// Refused: Linux has no elevation prompt (the capability document lists `elevation` as lacking).
pub fn run_elevated(_program: &str, _args: &str) -> bool {
    false
}

/// Windows named locks; none exist on Linux.
pub fn lock_held(_name: &str) -> bool {
    false
}

/// Whether any program with this file name is running, from any folder: a native program by its
/// executable, a Windows one under Wine by its command line.
pub fn name_running(file: &str) -> bool {
    let file = file.as_bytes();
    proc_fs::all_pids().unwrap_or_default().into_iter().any(|pid| {
        let named = |path: &OsStr| proc_fs::last_name(path).as_bytes().eq_ignore_ascii_case(file);
        std::fs::read_link(format!("/proc/{pid}/exe")).is_ok_and(|exe| named(exe.as_os_str()))
            || std::fs::read(format!("/proc/{pid}/cmdline"))
                .is_ok_and(|line| proc_fs::arguments(&line).first().is_some_and(|first| named(first)))
    })
}

/// Finds a process already running from `program`, so a restarted app picks its servers back up.
pub fn find_running(program: &Path) -> Option<u32> {
    running(program).first().map(|(pid, _)| *pid)
}

/// For work that must not touch an active install: also any process that maps the program, and
/// one named like it whose files this account can't read. This must never be used to adopt or
/// terminate such a process.
pub(crate) fn possibly_running(program: &Path) -> Option<u32> {
    if let Some(pid) = find_running(program) {
        return Some(pid);
    }
    let id = ProgramId::of(program)?;
    proc_fs::all_pids().ok()?.into_iter().find_map(|pid| {
        let maps = std::fs::read(format!("/proc/{pid}/maps"));
        let possibly = match maps {
            Ok(maps) => proc_fs::maps_hold(&maps, id.device, id.inode),
            Err(error) if matches!(error.raw_os_error(), Some(libc::ENOENT | libc::ESRCH)) => false,
            // The Hub's own games run with the game unit's group, not the Hub's, so their maps can't be read here.
            Err(_) => unreadable_may_run(program, crate::linux::game::unit_install_of(pid).as_deref(), || {
                std::fs::read(format!("/proc/{pid}/cmdline")).is_ok_and(|line| id.named_by(&line))
            }),
        };
        possibly.then(|| u32::try_from(pid).ok()).flatten()
    })
}

/// Whether a process whose maps can't be read may run `program`. One in a game unit of this Hub runs
/// that unit's install and nothing else; any other is judged by its name, as its files are unknown.
fn unreadable_may_run(program: &Path, unit_install: Option<&Path>, named: impl FnOnce() -> bool) -> bool {
    let Some(install) = unit_install else { return named() };
    let canonical = |path: &Path| std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    match program.parent() {
        Some(folder) => canonical(folder).starts_with(canonical(install)),
        None => named(),
    }
}

/// Every process running from `program`.
pub fn running_ids(program: &Path) -> Vec<u32> {
    running(program).into_iter().map(|(pid, _)| pid).collect()
}

/// A process running from `program` whose parent has gone, as one left behind by a crashed or closed
/// app is: Linux hands such a process to init (or the nearest subreaper, which is also not the app).
// SteamCMD leftovers are ended by session on Linux (`conpty::linux`); kept for the shared tests.
#[cfg_attr(not(test), allow(dead_code))]
pub fn find_orphaned(program: &Path) -> Option<u32> {
    running(program)
        .into_iter()
        .find(|(_, parent)| *parent <= 1 || !Path::new(&format!("/proc/{parent}")).exists())
        .map(|(pid, _)| pid)
}

/// The copy of `program` that `loader` handed over to, once it's running. `launched` says whether
/// a command line is this launch's, for a copy the loader didn't start itself.
pub fn find_started_by(program: &Path, loader: u32, taken: &[u32], launched: impl Fn(&str) -> bool) -> Option<u32> {
    let ours = |pid: u32| {
        Process::open(pid)
            .and_then(|p| p.command_line())
            .is_some_and(|line| launched(&line))
    };
    pick_started(&running(program), loader, taken, ours)
}

/// The processes that have `file` open, by device and inode, from a walk of `/proc`. Processes
/// whose descriptors this account can't read are not seen. None when the file can't be found.
// The supervisor asks the game unit's cgroup on Linux (`linux::cgroup::run_holders`); this whole-host
// answer is kept for the backup's open-journal check, which still waits on it.
#[cfg_attr(not(test), allow(dead_code))]
pub fn holders(file: &Path) -> Option<Vec<u32>> {
    let meta = std::fs::metadata(file).ok()?;
    let pids = proc_fs::all_pids().ok()?;
    Some(
        proc_fs::fd_holders(&pids, meta.dev(), meta.ino())
            .into_iter()
            .filter_map(|pid| u32::try_from(pid).ok())
            .collect(),
    )
}

/// Whether a connection to `addr` reaches the process `pid` itself, as the kernel lists what
/// listens there. A listener on that very address comes before one on every address. Under Wine a
/// TCP listener is held by Wine's server process, not the game, so when the game has a cgroup of
/// its own (its unit) a listener any of its processes holds counts as the game's. False when the
/// kernel can't tell.
pub fn listens_on(pid: u32, addr: std::net::SocketAddr) -> bool {
    let Ok(pid) = libc::pid_t::try_from(pid) else { return false };
    let own = proc_fs::cgroup_of(libc::pid_t::try_from(std::process::id()).unwrap_or(0)).ok();
    let theirs = proc_fs::cgroup_of(pid).ok();
    match theirs {
        Some(theirs) if Some(&theirs) != own.as_ref() => {
            let group = crate::linux::cgroup::GameCgroup::at(Path::new(crate::linux::cgroup::MOUNT).join(theirs));
            if crate::linux::game_probe::restricted(pid) {
                return crate::linux::game_probe::ask(&group, crate::linux::game_probe::Check::Listener(addr)) == Some(true)
                    && GameCgroup::of_process(pid).ok() == Some(group);
            }
            group_listens_on(&group, addr)
        }
        _ => pids_listen_on(&[pid], addr),
    }
}

pub(crate) fn group_listens_on(group: &crate::linux::cgroup::GameCgroup, addr: std::net::SocketAddr) -> bool {
    group
        .members()
        .is_ok_and(|members| members.hidden == 0 && pids_listen_on(&members.pids, addr))
}

fn reached_listeners<T: Copy>(there: &[(std::net::IpAddr, T)], target: std::net::IpAddr) -> Vec<T> {
    use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
    let pick =
        |matches: &dyn Fn(IpAddr) -> bool| -> Vec<T> { there.iter().filter(|(ip, _)| matches(*ip)).map(|(_, owner)| *owner).collect() };
    match target {
        IpAddr::V4(v4) => {
            let mapped = IpAddr::V6(v4.to_ipv6_mapped());
            let exact = pick(&|ip| ip == target || ip == mapped);
            if !exact.is_empty() {
                return exact;
            }
            // Prefer an IPv4 wildcard (0.0.0.0) over [::] so a coexisting IPV6_V6ONLY listener
            // does not interfere with an IPv4 game listener.
            let v4_wild = pick(&|ip| ip == IpAddr::V4(Ipv4Addr::UNSPECIFIED));
            if !v4_wild.is_empty() {
                return v4_wild;
            }
            // Fall back to [::] only when no IPv4 listener exists on this port (dual-stack socket).
            pick(&|ip| ip == IpAddr::V6(Ipv6Addr::UNSPECIFIED))
        }
        IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                return reached_listeners(there, IpAddr::V4(v4));
            }
            let exact = pick(&|ip| ip == target);
            if !exact.is_empty() {
                return exact;
            }
            // 0.0.0.0 never receives native IPv6 connections.
            pick(&|ip| ip == IpAddr::V6(Ipv6Addr::UNSPECIFIED))
        }
    }
}

fn pids_listen_on(pids: &[libc::pid_t], addr: std::net::SocketAddr) -> bool {
    let rows: Vec<(std::net::IpAddr, u64)> = ["/proc/net/tcp", "/proc/net/tcp6"]
        .iter()
        .filter_map(|table| std::fs::read_to_string(table).ok())
        .flat_map(|text| listening(&text))
        .filter(|(_, port, _)| *port == addr.port())
        .map(|(ip, _, inode)| (ip, inode))
        .collect();
    let reached = reached_listeners(&rows, addr.ip());
    if reached.is_empty() {
        return false;
    }
    let held = socket_inodes(pids);
    reached.iter().all(|inode| held.contains(inode))
}

/// The listening sockets of a `/proc/net/tcp` or `tcp6` table, as address, port and inode.
fn listening(text: &str) -> Vec<(std::net::IpAddr, u16, u64)> {
    const LISTEN: &str = "0A";
    text.lines()
        .skip(1)
        .filter_map(|line| {
            let fields: Vec<&str> = line.split_whitespace().collect();
            if fields.get(3) != Some(&LISTEN) {
                return None;
            }
            let (address, port) = fields.get(1)?.split_once(':')?;
            let words: Vec<u32> = (0..address.len() / 8)
                .map(|at| u32::from_str_radix(&address[at * 8..at * 8 + 8], 16))
                .collect::<Result<_, _>>()
                .ok()?;
            // Each 32-bit word is printed as the kernel holds it, in this machine's byte order.
            let bytes: Vec<u8> = words.iter().flat_map(|word| word.to_ne_bytes()).collect();
            let ip = match bytes.len() {
                4 => std::net::IpAddr::from(<[u8; 4]>::try_from(bytes).ok()?),
                16 => std::net::IpAddr::from(<[u8; 16]>::try_from(bytes).ok()?),
                _ => return None,
            };
            Some((ip, u16::from_str_radix(port, 16).ok()?, fields.get(9)?.parse().ok()?))
        })
        .collect()
}

/// The inodes of every socket these processes hold.
fn socket_inodes(pids: &[libc::pid_t]) -> std::collections::HashSet<u64> {
    pids.iter()
        .filter_map(|pid| std::fs::read_dir(format!("/proc/{pid}/fd")).ok())
        .flatten()
        .filter_map(|entry| {
            let link = std::fs::read_link(entry.ok()?.path()).ok()?;
            link.to_str()?.strip_prefix("socket:[")?.strip_suffix(']')?.parse().ok()
        })
        .collect()
}

/// Waits until `/proc` no longer lists `pid`, up to `limit`.
pub fn wait_for(pid: u32, limit: std::time::Duration) -> bool {
    let until = std::time::Instant::now() + limit;
    let entry = format!("/proc/{pid}");
    while Path::new(&entry).exists() && std::time::Instant::now() < until {
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    !Path::new(&entry).exists()
}

/// Space available to the service account, excluding reserved blocks. A new
/// installation may still be missing its last few path components.
pub fn disk_free(path: &Path) -> Option<u64> {
    use std::os::unix::ffi::OsStrExt;
    for parent in path.ancestors() {
        let dir = if parent.as_os_str().is_empty() { Path::new(".") } else { parent };
        let name = std::ffi::CString::new(dir.as_os_str().as_bytes()).ok()?;
        let mut stats = std::mem::MaybeUninit::<libc::statvfs>::uninit();
        // SAFETY: name is terminated and stats is writable for the entire call.
        if unsafe { libc::statvfs(name.as_ptr(), stats.as_mut_ptr()) } == 0 {
            // SAFETY: statvfs initialized the result on success.
            let stats = unsafe { stats.assume_init() };
            return stats.f_bavail.checked_mul(stats.f_frsize);
        }
        if std::io::Error::last_os_error().kind() != std::io::ErrorKind::NotFound {
            break;
        }
    }
    None
}

/// Drive letters mapped to shares exist only on Windows.
pub fn on_network_drive(_path: &str) -> bool {
    false
}

/// Windows Task Scheduler entries; none exist on Linux.
pub fn task_exists(_name: &str) -> bool {
    false
}

pub fn delete_task(_name: &str) -> bool {
    false
}

fn systemd_stopping(status: &[u8]) -> bool {
    std::str::from_utf8(status).is_ok_and(|status| status.trim() == "stopping")
}

/// systemctl is-system-running reports "stopping" during shutdown, with a nonzero exit status.
/// https://www.freedesktop.org/software/systemd/man/latest/systemctl.html#is-system-running
pub fn session_ending() -> bool {
    static LAST: std::sync::Mutex<Option<(Instant, bool)>> = std::sync::Mutex::new(None);
    let mut last = crate::engine::lock(&LAST);
    if let Some((at, stopping)) = *last {
        if at.elapsed() < Duration::from_secs(2) {
            return stopping;
        }
    }
    let stopping = crate::linux::weight::bounded_output(
        Command::new("/usr/bin/systemctl").args(["--no-ask-password", "is-system-running"]),
        Duration::from_millis(200),
    )
    .is_ok_and(|output| systemd_stopping(&output.stdout));
    *last = Some((Instant::now(), stopping));
    stopping
}

/// What a copy this one starts is told to go back to: nothing, as Linux sets no CPU limit on this app.
pub fn affinity_args() -> Vec<String> {
    Vec::new()
}

// The desktop's platform answers. The Linux desktop's own start (its single copy, the libraries it
// needs and the relaunch ladder) is in src/desktop/linux.rs; it never takes the service's hub.lock.

/// GNOME's "Animations" switch, as read once before the window opens (desktop/linux.rs).
static ANIMATIONS_OFF: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// True when the person has turned animations off in their desktop's settings.
pub fn animations_off() -> bool {
    ANIMATIONS_OFF.load(std::sync::atomic::Ordering::Relaxed)
}

pub fn set_animations_off(off: bool) {
    ANIMATIONS_OFF.store(off, std::sync::atomic::Ordering::Relaxed);
}

/// winit gives the real scale once the window exists; before that the place is given unscaled.
pub fn main_screen_scale() -> f32 {
    1.0
}

/// Not known before the window exists on Linux, so the first size is not fitted to a screen.
pub fn main_work_area() -> Option<[f32; 2]> {
    None
}

/// Screens can't be listed here (and Wayland never places a window), so a saved place is not reused
/// and the window opens centred.
pub fn visible_on_a_screen(_position: [f32; 2], _size: [f32; 2]) -> bool {
    false
}

pub fn thread_count() -> usize {
    std::thread::available_parallelism().map_or(1, |n| n.get())
}

/// Windows hands its heap back by request; glibc does that by itself as memory is freed.
pub fn give_back_memory(_trim: bool) {}

/// This app's highest memory use so far in bytes, in RAM and its own: both are the peak resident size
/// (VmHWM), as Linux keeps no separate private peak. Zero when /proc can't be read.
pub fn own_peak_memory() -> (u64, u64) {
    let peak = std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|status| vm_hwm(&status))
        .unwrap_or(0);
    (peak, peak)
}

/// The `VmHWM:  1234 kB` line of /proc/self/status, in bytes.
fn vm_hwm(status: &str) -> Option<u64> {
    status_kib(status, "VmHWM:")
}

/// Refused: Linux has no elevation prompt.
pub fn relaunch_elevated(_background: bool, _activate: bool) -> bool {
    false
}

/// Windows window handles; none exist on Linux.
pub fn window_visible(_window: isize) -> bool {
    false
}

/// A Windows named lock, which Linux doesn't have; none is ever held.
pub struct HeldLock;

pub fn hold_lock(_name: &str) -> Option<HeldLock> {
    None
}

/// Starting at sign-in is a Windows Run key or task. The Linux desktop has no background mode to
/// start in, and the Hub service starts with the system, so there is none.
pub fn runs_at_login() -> bool {
    false
}

/// Refused, so the switch stays off.
pub fn set_run_at_login(_on: bool, _as_admin: bool, _had_task: bool) -> bool {
    false
}

// A renamed multicall /bin/sleep rejects an unfamiliar executable name on Ubuntu.
// Use a real, distinct executable in each install, without relying on argv[0].
#[cfg(test)]
pub(crate) fn fixture_loader(exe: &Path) -> std::process::Child {
    Command::new("/bin/sh")
        .args(["-c", "\"$0\" -IS -c 'import time; time.sleep(30)' & wait"])
        .arg(exe)
        .spawn()
        .unwrap()
}

#[cfg(test)]
mod tests {
    #[test]
    fn disk_space_includes_planned_install_directories() {
        assert!(super::disk_free(&std::env::temp_dir().join("arkhub-planned/new")).is_some());
        assert!(super::disk_free(std::path::Path::new("/bad\0name")).is_none());
    }

    use super::*;

    #[test]
    fn linux_lists_every_cpu_as_a_plain_number() {
        let indexes: Vec<u32> = cpus().iter().map(|cpu| cpu.index()).collect();
        assert!(!indexes.is_empty());
        assert!(indexes.windows(2).all(|pair| pair[0] < pair[1]));
        assert_eq!(online_cpu_ids("0-1,5,64-65\n"), Some(vec![0, 1, 5, 64, 65]));
    }

    #[test]
    fn systemd_shutdown_requires_the_stopping_state() {
        assert!(systemd_stopping(b"stopping\n"));
        for state in [
            "initializing",
            "starting",
            "running",
            "degraded",
            "maintenance",
            "offline",
            "unknown",
            "",
        ] {
            assert!(!systemd_stopping(state.as_bytes()));
        }
    }

    #[test]
    fn affinity_reaches_every_thread_of_every_cgroup_process() {
        use std::io::{BufRead, BufReader};
        use std::process::Stdio;

        fn current_affinity(tid: libc::pid_t) -> libc::cpu_set_t {
            // SAFETY: cpu_set_t is initialized to zero and the kernel receives its full size.
            unsafe {
                let mut set = std::mem::zeroed();
                assert_eq!(libc::sched_getaffinity(tid, std::mem::size_of_val(&set), &mut set), 0);
                set
            }
        }

        let allowed = current_affinity(0);
        // SAFETY: the indexes and sizes match cpu_set_t.
        let cpu = (0..libc::CPU_SETSIZE as usize)
            .find(|&cpu| unsafe { libc::CPU_ISSET(cpu, &allowed) })
            .unwrap();
        // SAFETY: a zero-filled cpu_set_t is an empty CPU set.
        let mut set: libc::cpu_set_t = unsafe { std::mem::zeroed() };
        // SAFETY: cpu was selected from the valid range of set.
        unsafe { libc::CPU_SET(cpu, &mut set) };

        let mut children = Vec::new();
        for _ in 0..2 {
            let mut child = Command::new("/usr/bin/python3")
                .args(["-c", "import sys, threading; event = threading.Event(); [threading.Thread(target=event.wait, daemon=True).start() for _ in range(3)]; print('ready', flush=True); sys.stdin.read()"])
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn().unwrap();
            let mut line = String::new();
            BufReader::new(child.stdout.take().unwrap()).read_line(&mut line).unwrap();
            assert_eq!(line.trim(), "ready");
            children.push(child);
        }
        let root = crate::paths::TestDir::new("live-affinity");
        std::fs::create_dir_all(&*root).unwrap();
        let procs = root.join("cgroup.procs");
        std::fs::write(&procs, format!("{}\n", children[0].id())).unwrap();
        let seen_second = std::cell::Cell::new(false);
        set_cgroup_affinity(&GameCgroup::at(&*root), &set, |pid| {
            if pid as u32 == children[0].id() {
                std::fs::write(&procs, format!("{}\n{}\n", children[0].id(), children[1].id())).unwrap();
            } else if pid as u32 == children[1].id() {
                seen_second.set(true);
            }
            true
        })
        .unwrap();
        assert!(seen_second.get(), "a process created during the first pass was visited");
        for child in children {
            let tasks: Vec<_> = std::fs::read_dir(format!("/proc/{}/task", child.id())).unwrap().collect();
            assert_eq!(tasks.len(), 4);
            for task in tasks {
                let tid = task.unwrap().file_name().to_str().unwrap().parse().unwrap();
                let actual = current_affinity(tid);
                // SAFETY: actual was populated by sched_getaffinity, and CPU_COUNT reads that set.
                assert_eq!(unsafe { libc::CPU_COUNT(&actual) }, 1);
                // SAFETY: cpu fits in cpu_set_t and actual was initialized by sched_getaffinity.
                assert!(unsafe { libc::CPU_ISSET(cpu, &actual) });
            }
            ended(child);
        }
    }

    #[test]
    fn linux_reads_its_peak_memory_from_proc() {
        assert_eq!(vm_hwm("Name:\thub\nVmPeak:\t  9000 kB\nVmHWM:\t    1234 kB\n"), Some(1234 * 1024));
        assert_eq!(vm_hwm("VmHWM:\tlots\n"), None);
        assert!(own_peak_memory().0 > 0, "this test process has a peak");
    }

    /// A stand-in executable at the game's place in a fixture install.
    fn game_copy(tag: &str) -> (crate::paths::TestDir, std::path::PathBuf) {
        let root = crate::paths::TestDir::new(tag);
        let exe = copy_game_to(&root);
        (root, exe)
    }

    fn copy_game_to(root: &Path) -> std::path::PathBuf {
        let exe = root.join("ShooterGame/Binaries/Win64/ArkAscendedServer.exe");
        std::fs::create_dir_all(exe.parent().unwrap()).unwrap();
        std::fs::copy("/usr/bin/python3", &exe).unwrap();
        exe
    }

    /// Whether `done` holds within 5 seconds. glibc's posix_spawn, which `Command::spawn` uses, returns
    /// when exec releases the parent (exec_mmap), before the kernel closes close-on-exec descriptors
    /// and sets the new arguments (fs/exec.c, begin_new_exec and load_elf_binary).
    fn within(mut done: impl FnMut() -> bool) -> bool {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !done() {
            if std::time::Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        true
    }

    fn ended(mut child: std::process::Child) {
        let _ = child.kill();
        child.wait().unwrap();
    }

    #[test]
    fn linux_an_unreadable_game_of_another_profiles_unit_never_holds_this_install() {
        let (root, exe) = game_copy("hub-proc-unreadable-mine");
        let (other, _) = game_copy("hub-proc-unreadable-other");
        let named = || true;
        assert!(!unreadable_may_run(&exe, Some(&*other), named), "another unit runs another install");
        assert!(
            unreadable_may_run(&exe, Some(&*root), || false),
            "its own unit's install, whatever its name"
        );
        assert!(
            unreadable_may_run(&exe, None, named) && !unreadable_may_run(&exe, None, || false),
            "outside a unit, by name"
        );
    }

    #[test]
    fn linux_holds_a_live_process_and_reads_it_through_its_pidfd() {
        let mut own = Process::open(std::process::id()).expect("this test process is running");
        assert!(own.alive() && own.pid() == std::process::id());
        assert!(own.created().is_some() && own.age().is_some_and(|age| age < std::time::Duration::from_secs(24 * 3600)));
        assert!(own.command_line().is_some_and(|line| !line.is_empty()));
        assert!(own.sample().1 > 0, "this process has resident memory");
        assert!(own.same_handle(&own.clone()) && !own.same_handle(&Process::open(std::process::id()).unwrap()));
        assert!(Process::open(0).is_none() && Process::open(u32::MAX).is_none());
        assert!(!run_elevated("true", ""), "elevation is refused, not pretended");
    }

    #[test]
    fn linux_never_signals_a_process_that_ended_through_an_old_handle() {
        let child = Command::new("sleep").arg("30").spawn().unwrap();
        let process = Process::open(child.id()).unwrap();
        // The new program's arguments are set a moment after spawn returns (see `within`).
        assert!(within(|| process.command_line().is_some_and(|line| line.ends_with("sleep 30"))));
        ended(child);
        // Reaped, so its id is free for another process; the handle still names only the old one.
        assert!(!process.alive());
        assert!(process.kill(), "an ended process counts as gone");
        assert_eq!(process.command_line(), None, "never a replacement's command line");
        assert!(!process.runs(Path::new("/bin/sleep")));
    }

    #[test]
    fn linux_finds_a_native_program_by_its_executable_and_its_loaders_own_child() {
        let (root, exe) = game_copy("hub-proc-native");
        assert_eq!(find_running(&exe), None);
        // A loader that starts the game and waits for it, as AsaApiLoader hands over to the game.
        let loader = fixture_loader(&exe);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while find_running(&exe).is_none() && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        let game = find_running(&exe).expect("the game runs");
        assert_eq!(running_ids(&exe), [game]);
        assert_eq!(possibly_running(&exe), Some(game));
        assert!(name_running("arkascendedserver.EXE"));
        assert_eq!(find_orphaned(&exe), None, "its loader still runs");
        let opened = Process::open(game).unwrap();
        assert!(opened.runs(&exe) && !opened.runs(Path::new("/bin/sh")));
        let loader_process = Process::open(loader.id()).unwrap();
        assert!(opened.created() >= loader_process.created(), "the game started after its loader");
        assert_eq!(find_started_by(&exe, loader.id(), &[loader.id()], |_| false), Some(game));
        assert_eq!(
            find_started_by(&exe, loader.id(), &[loader.id(), game], |_| true),
            None,
            "another server already follows it"
        );
        assert!(opened.kill());
        ended(loader);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while opened.alive() && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        assert!(!opened.alive(), "SIGKILL takes effect a moment after it is sent");
        drop(root);
    }

    #[test]
    fn linux_finds_a_wine_program_by_its_command_line_and_mapping_but_never_a_mere_reader() {
        use std::io::BufRead;
        use std::os::unix::process::CommandExt;
        // Overlay's maps name the layer's file, so an install there is refused (`game_data_filesystem`)
        // and this runs on tmpfs when the temp folder is overlay: the matching itself is filesystem-agnostic.
        let temp = std::env::temp_dir();
        let base = match crate::linux::fs::game_data_filesystem(&temp) {
            Err(error) if error.to_string().contains("overlayfs") => std::path::PathBuf::from("/dev/shm"),
            _ => temp,
        };
        let root = crate::paths::OwnDir(base.join(format!("hub-proc-wine-{}", crate::config::new_id())));
        let exe = copy_game_to(&root);
        let windows = format!("Z:{}", exe.to_string_lossy().replace('/', "\\"));
        let script = "import mmap,sys,time\nf=open(sys.argv[1],'rb')\nm=mmap.mmap(f.fileno(),0,access=mmap.ACCESS_READ)\nprint('ready',flush=True)\ntime.sleep(30)";
        let mapper = |arg0: &str| {
            let mut child = Command::new("python3")
                .arg0(arg0)
                .args(["-c", script])
                .arg(&exe)
                .stdout(std::process::Stdio::piped())
                .spawn()
                .unwrap();
            let mut line = String::new();
            std::io::BufReader::new(child.stdout.take().unwrap()).read_line(&mut line).unwrap();
            assert_eq!(line.trim(), "ready");
            child
        };
        // Only maps the program, as a backup or hash might: never adopted, but the install is in use.
        let reader = mapper("python3");
        assert_eq!(find_running(&exe), None);
        assert_eq!(possibly_running(&exe), Some(reader.id()));
        ended(reader);
        // Wine's loader maps the game and shows the game's own Windows command line.
        let game = mapper(&windows);
        assert_eq!(find_running(&exe), Some(game.id()));
        assert!(Process::open(game.id()).unwrap().command_line().unwrap().starts_with(&windows));
        ended(game);
        // AsaApiLoader runs the server in a process that keeps the loader's command line (seen under GE-Proton11-5).
        let loader = r"S:\p5\asa\ShooterGame\Binaries\Win64\AsaApiLoader.exe";
        let loaded = mapper(loader);
        assert_eq!(find_running(&exe), Some(loaded.id()));
        ended(loaded);
        // The loader itself maps the server for a moment while Wine names it for its own image: never the game.
        let mut itself = Command::new("python3")
            .arg0(loader)
            .args([
                "-c",
                &format!("import ctypes\nctypes.CDLL(None).prctl(15, b'AsaApiLoader.ex', 0, 0, 0)\n{script}"),
            ])
            .arg(&exe)
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let mut line = String::new();
        std::io::BufReader::new(itself.stdout.take().unwrap()).read_line(&mut line).unwrap();
        assert_eq!(line.trim(), "ready");
        assert_eq!(find_running(&exe), None);
        ended(itself);
        drop(root);
    }

    #[test]
    fn linux_says_a_listener_is_the_processes_own_only_when_it_holds_it() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let me = std::process::id();
        assert!(listens_on(me, addr));
        let other = Command::new("sleep").arg("30").spawn().unwrap();
        assert!(!listens_on(other.id(), addr), "a process beside the listener is not its owner");
        ended(other);
        assert!(!listens_on(
            me,
            std::net::SocketAddr::new("127.0.0.2".parse().unwrap(), addr.port())
        ));
        drop(listener);
        assert!(!listens_on(me, addr), "nobody listens there any more");
    }

    #[test]
    fn linux_lists_the_holders_of_a_file() {
        let root = crate::paths::TestDir::new("hub-proc-holders");
        std::fs::create_dir_all(&*root).unwrap();
        let file = root.join("ShooterGame.log");
        std::fs::write(&file, "x").unwrap();
        let held = std::fs::File::open(&file).unwrap();
        assert!(holders(&file).unwrap().contains(&std::process::id()));
        drop(held);
        assert!(!holders(&file).unwrap().contains(&std::process::id()));
        assert_eq!(holders(&root.join("missing")), None);
    }

    #[test]
    fn linux_waits_for_an_ended_process_and_gives_up_at_the_limit() {
        let mut child = Command::new("sleep").arg("5").spawn().unwrap();
        let started = std::time::Instant::now();
        wait_for(child.id(), std::time::Duration::from_millis(200));
        assert!(started.elapsed() >= std::time::Duration::from_millis(200));
        child.kill().unwrap();
        child.wait().unwrap();
        let started = std::time::Instant::now();
        wait_for(child.id(), std::time::Duration::from_secs(5));
        assert!(
            started.elapsed() < std::time::Duration::from_secs(1),
            "a reaped process is gone at once"
        );
    }

    #[test]
    fn linux_wildcard_listeners_match_address_families_without_cross_family_interference() {
        use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
        let v4_any = IpAddr::V4(Ipv4Addr::UNSPECIFIED);
        let v6_any = IpAddr::V6(Ipv6Addr::UNSPECIFIED);
        let v4_lo = IpAddr::V4(Ipv4Addr::LOCALHOST);
        let v6_lo = IpAddr::V6(Ipv6Addr::LOCALHOST);

        let both = [(v4_any, 100u64), (v6_any, 200u64)];
        assert_eq!(reached_listeners(&both, v4_lo), [100]);
        assert_eq!(reached_listeners(&both, v6_lo), [200]);

        let dual = [(v6_any, 100u64)];
        assert_eq!(reached_listeners(&dual, v4_lo), [100]);
        assert_eq!(reached_listeners(&dual, v6_lo), [100]);

        let v4_only = [(v4_any, 100u64)];
        assert_eq!(reached_listeners(&v4_only, v4_lo), [100]);
        assert!(reached_listeners(&v4_only, v6_lo).is_empty());

        let exact = [(v4_lo, 100u64), (v4_any, 200u64), (v6_any, 300u64)];
        assert_eq!(reached_listeners(&exact, v4_lo), [100]);
    }
}
