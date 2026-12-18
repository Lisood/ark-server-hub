//! The Hub and game have separate primary groups. Keep /proc access inside
//! game-run, and answer only ownership questions about this unit. Neither side
//! accepts credentials, commands or files from its peer.
use super::{cgroup::GameCgroup, game, process};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::io::{self, Read, Write};
use std::net::SocketAddr;
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::linux::net::SocketAddrExt;
use std::os::unix::net::{SocketAddr as LocalAddr, UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;

const LIMIT: usize = 8192;
const TIMEOUT: Duration = Duration::from_secs(1);

#[derive(Serialize, Deserialize)]
pub(crate) enum Check {
    Listener(SocketAddr),
    Log(u64, u64),
    Install(PathBuf),
}

fn name(pid: libc::pid_t) -> String {
    format!("ark-hub.game-probe.v1.{pid}")
}

fn peer(stream: &UnixStream) -> io::Result<libc::pid_t> {
    let mut cred = libc::ucred { pid: 0, uid: 0, gid: 0 };
    let mut size = size_of::<libc::ucred>() as libc::socklen_t;
    // SAFETY: cred and size are writable for the full lengths supplied.
    let status = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&raw mut cred).cast(),
            &mut size,
        )
    };
    // SAFETY: geteuid has no preconditions.
    let uid = unsafe { libc::geteuid() };
    if status != 0 || size as usize != size_of::<libc::ucred>() || cred.uid != uid || cred.pid <= 0 {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    stream.set_read_timeout(Some(TIMEOUT))?;
    stream.set_write_timeout(Some(TIMEOUT))?;
    Ok(cred.pid)
}

// Abstract sockets leave nothing on disk. Connect nonblocking so a stale or
// impersonating listener with a full backlog cannot hang the supervisor.
fn connect(pid: libc::pid_t) -> io::Result<UnixStream> {
    let name = name(pid);
    // SAFETY: sockaddr_un consists of integer fields with a valid zero representation.
    let mut address: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    address.sun_family = libc::AF_UNIX as libc::sa_family_t;
    for (out, byte) in address.sun_path[1..].iter_mut().zip(name.bytes()) {
        *out = byte as libc::c_char;
    }
    let len = std::mem::offset_of!(libc::sockaddr_un, sun_path) + 1 + name.len();
    // SAFETY: socket has no pointer arguments.
    let fd = unsafe { libc::socket(libc::AF_UNIX, libc::SOCK_STREAM | libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK, 0) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: socket returned a new, owned AF_UNIX stream descriptor.
    let stream = unsafe { UnixStream::from_raw_fd(fd) };
    // SAFETY: the fixed prefix plus decimal pid fit sun_path, with a leading NUL.
    if unsafe { libc::connect(fd, (&raw const address).cast(), len as libc::socklen_t) } != 0 {
        return Err(io::Error::last_os_error());
    }
    stream.set_nonblocking(false)?;
    if peer(&stream)? != pid {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    Ok(stream)
}

pub(super) fn serve(group: GameCgroup) -> io::Result<()> {
    let address = LocalAddr::from_abstract_name(name(std::process::id() as i32))?;
    let listener = UnixListener::bind_addr(&address)?;
    std::thread::Builder::new().name("game-ownership".into()).spawn(move || loop {
        let mut stream = match listener.accept() {
            Ok((stream, _)) => stream,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        };
        let Ok(pid) = peer(&stream) else { continue };
        if process::cgroup_of(pid).is_ok_and(|path| path == Path::new("system.slice/ark-server-hub.service")) {
            let _ = answer(&mut stream, &group);
        }
    })?;
    Ok(())
}

fn answer(stream: &mut UnixStream, group: &GameCgroup) -> io::Result<()> {
    let mut bytes = Vec::new();
    stream.take((LIMIT + 1) as u64).read_to_end(&mut bytes)?;
    if bytes.len() > LIMIT {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let members = group.members()?;
    if members.hidden != 0 || members.pids.is_empty() {
        return Err(io::ErrorKind::NotFound.into());
    }
    let found = match serde_json::from_slice(&bytes)? {
        Check::Listener(addr) => crate::process::group_listens_on(group, addr),
        Check::Log(dev, ino) => !process::fd_holders(&members.pids, dev, ino).is_empty(),
        Check::Install(path) => {
            // Compare /proc observations only, never open a path sent by the daemon.
            if !path.is_absolute() {
                return Err(io::ErrorKind::InvalidInput.into());
            }
            // SAFETY: geteuid has no preconditions.
            let uid = unsafe { libc::geteuid() };
            let mut busy = false;
            for pid in members.pids {
                if process::uses_install(pid, &path, uid)?.is_some() {
                    busy = true;
                    break;
                }
            }
            busy
        }
    };
    stream.write_all(&[u8::from(found)])
}

fn exchange(mut stream: UnixStream, check: Check) -> Option<bool> {
    let bytes = serde_json::to_vec(&check).ok()?;
    if bytes.len() > LIMIT {
        return None;
    }
    stream.write_all(&bytes).ok()?;
    stream.shutdown(std::net::Shutdown::Write).ok()?;
    let mut result = [0];
    stream.read_exact(&mut result).ok()?;
    match result[0] {
        0 => Some(false),
        1 => Some(true),
        _ => None,
    }
}

pub(crate) fn restricted(pid: libc::pid_t) -> bool {
    // The descriptor directory may be enumerable even when its links are protected.
    let denied = |error: io::Error| error.kind() == io::ErrorKind::PermissionDenied;
    std::fs::read_link(format!("/proc/{pid}/root")).is_err_and(denied) || std::fs::read_dir(format!("/proc/{pid}/fd")).is_err_and(denied)
}

// Log sampling can ask several questions per tick. Remember only a verified
// main process, pinned by pidfd for the life of this service invocation.
fn main_process(group: &GameCgroup) -> Option<Arc<process::LiveProcess>> {
    static HELPERS: LazyLock<Mutex<HashMap<PathBuf, Arc<process::LiveProcess>>>> = LazyLock::new(Mutex::default);
    let cached = crate::engine::lock(&HELPERS).get(group.path()).cloned();
    if let Some(helper) = cached.filter(|p| p.alive()) {
        return Some(helper);
    }
    let id = game::unit_instance(group.path())?;
    if GameCgroup::of_unit(&id).ok()?? != *group {
        return None;
    }
    let unit = super::cgroup::unit_name(&id)?;
    let main_pid = || {
        let shown = game::systemctl(&["show", "--property=MainPID", "--value", &unit]).ok()?;
        shown.trim().parse::<libc::pid_t>().ok().filter(|pid| *pid > 0)
    };
    let pid = main_pid()?;
    let helper = Arc::new(process::LiveProcess::open(pid).ok()??);
    if main_pid()? != pid || !helper.alive() || GameCgroup::of_process(pid).ok()? != *group {
        return None;
    }
    let mut helpers = crate::engine::lock(&HELPERS);
    helpers.retain(|_, p| p.alive());
    helpers.insert(group.path().to_owned(), helper.clone());
    Some(helper)
}

pub(crate) fn ask(group: &GameCgroup, check: Check) -> Option<bool> {
    let helper = main_process(group)?;
    let pid = helper.pid();
    if GameCgroup::of_process(pid).ok()? != *group {
        return None;
    }
    let answer = exchange(connect(pid).ok()?, check)?;
    (helper.alive() && GameCgroup::of_process(pid).ok()? == *group).then_some(answer)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::MetadataExt;

    #[test]
    fn local_listener_and_install_checks_require_a_live_member_and_an_absolute_path() {
        let root = crate::paths::TestDir::new("probe-listener");
        std::fs::create_dir(&*root).unwrap();
        std::fs::write(root.join("cgroup.procs"), std::process::id().to_string()).unwrap();
        let group = GameCgroup::at(root.to_path_buf());
        let query = |check| {
            let (client, mut server) = UnixStream::pair().unwrap();
            std::thread::scope(|scope| {
                let reply = scope.spawn(move || exchange(client, check));
                let result = answer(&mut server, &group);
                drop(server);
                result.map(|()| reply.join().unwrap())
            })
        };
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let _file = std::fs::File::create(root.join("in-use")).unwrap();
        assert_eq!(query(Check::Listener(listener.local_addr().unwrap())).unwrap(), Some(true));
        assert_eq!(query(Check::Install(root.to_path_buf())).unwrap(), Some(true));
        assert_eq!(query(Check::Install(root.join("other"))).unwrap(), Some(false));
        assert_eq!(
            query(Check::Install("relative".into())).unwrap_err().kind(),
            io::ErrorKind::InvalidInput
        );
        assert_eq!(ask(&group, Check::Install(root.to_path_buf())), None);
    }

    #[test]
    fn checks_only_live_unit_files_over_a_peer_checked_socket() {
        let pid = std::process::id() as i32;
        let root = crate::paths::TestDir::new("probe-members");
        std::fs::create_dir(&*root).unwrap();
        std::fs::write(root.join("cgroup.procs"), pid.to_string()).unwrap();
        let group = GameCgroup::at(root.to_path_buf());
        let listener = UnixListener::bind_addr(&LocalAddr::from_abstract_name(name(pid)).unwrap()).unwrap();
        let file = std::fs::File::open("/proc/self/status").unwrap();
        let meta = file.metadata().unwrap();
        let thread = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            assert_eq!(peer(&stream).unwrap(), pid);
            answer(&mut stream, &group).unwrap();
        });
        let found = exchange(connect(pid).unwrap(), Check::Log(meta.dev(), meta.ino()));
        thread.join().unwrap();
        assert_eq!(found, Some(true));
    }
}
