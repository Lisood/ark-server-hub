use super::{answer, Peer, MAX_REQUEST};
use crate::{engine::Engine, state_dirs, web::Slots};
use std::collections::HashSet;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::net::{IpAddr, Ipv4Addr};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};
use std::os::unix::net::{SocketAddr, UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

const CONNECTIONS: usize = 8;
const IO_LIMIT: Duration = Duration::from_secs(5);
/// The longest shutdown waits for requests already being answered before the final save.
const DRAIN_LIMIT: Duration = Duration::from_secs(30);

/// Requests being answered now. Once closed, a request is refused before it is answered, and
/// shutdown waits for those already under way, so none completes after the final save.
#[derive(Default)]
struct InFlight {
    /// Whether new requests are refused, and how many are being answered.
    state: Mutex<(bool, usize)>,
    idle: Condvar,
}

impl InFlight {
    fn enter(self: &Arc<Self>) -> Option<Answering> {
        let mut state = crate::engine::lock(&self.state);
        if state.0 {
            return None;
        }
        state.1 += 1;
        Some(Answering(self.clone()))
    }

    fn close(&self) {
        crate::engine::lock(&self.state).0 = true;
    }

    /// Waits up to `limit` for requests under way and returns how many are left.
    fn wait(&self, limit: Duration) -> usize {
        let state = crate::engine::lock(&self.state);
        let (state, _) = self
            .idle
            .wait_timeout_while(state, limit, |state| state.1 > 0)
            .unwrap_or_else(PoisonError::into_inner);
        state.1
    }
}

/// One request being answered; dropping it, even in a panic, lets shutdown go on.
struct Answering(Arc<InFlight>);

impl Drop for Answering {
    fn drop(&mut self) {
        let mut state = crate::engine::lock(&self.0.state);
        state.1 -= 1;
        if state.1 == 0 {
            self.0.idle.notify_all();
        }
    }
}

/// Preserve repeated top-level fields until the host API validates the body.
pub(super) fn host_body(line: &[u8]) -> serde_json::Result<String> {
    use serde::de::{MapAccess, Visitor};
    use serde::{Deserialize, Deserializer};
    use serde_json::Value;
    use std::fmt::{self, Write as _};

    struct HostBody(String);

    impl<'de> Deserialize<'de> for HostBody {
        fn deserialize<D: Deserializer<'de>>(decoder: D) -> Result<Self, D::Error> {
            struct Object;

            impl<'de> Visitor<'de> for Object {
                type Value = HostBody;

                fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                    formatter.write_str("a host request body object")
                }

                fn visit_map<M: MapAccess<'de>>(self, mut entries: M) -> Result<HostBody, M::Error> {
                    let mut json = String::from("{");
                    while let Some((key, value)) = entries.next_entry::<String, Value>()? {
                        if json.len() > 1 {
                            json.push(',');
                        }
                        write!(json, "{}:{value}", Value::String(key)).map_err(serde::de::Error::custom)?;
                    }
                    json.push('}');
                    Ok(HostBody(json))
                }
            }

            decoder.deserialize_map(Object)
        }
    }

    #[derive(Deserialize)]
    struct Envelope {
        body: Option<HostBody>,
    }

    let envelope: Envelope = serde_json::from_slice(line)?;
    Ok(envelope.body.map_or_else(|| "null".into(), |body| body.0))
}

#[derive(Clone)]
pub(super) struct Credentials {
    pub uid: libc::uid_t,
    pub gid: libc::gid_t,
    pub groups: Vec<libc::gid_t>,
    pub administrator: bool,
}

impl Credentials {
    fn new(cred: libc::ucred, groups: Vec<libc::gid_t>, owner: libc::uid_t, group: libc::gid_t) -> io::Result<Self> {
        let administrator = cred.uid == 0 || cred.gid == group || groups.contains(&group);
        // Reject service-account peers that are not in the Hub's socket group (e.g., ark-hub-game@
        // units running as uid=arkhub, gid=arkhub) rather than granting admin or tool access.
        if !administrator && cred.uid == owner {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "service account peers without socket group membership are not permitted",
            ));
        }
        Ok(Self {
            uid: cred.uid,
            gid: cred.gid,
            groups,
            administrator,
        })
    }
}

fn socket_option<T>(fd: RawFd, option: libc::c_int, output: &mut [T], len: &mut libc::socklen_t) -> io::Result<()> {
    // SAFETY: The caller sets len to the byte size of output. Both output buffers live through the syscall.
    if unsafe { libc::getsockopt(fd, libc::SOL_SOCKET, option, output.as_mut_ptr().cast(), len) } == -1 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn peer(stream: &UnixStream, owner: libc::uid_t, group: libc::gid_t) -> io::Result<Peer> {
    let mut cred = libc::ucred { pid: 0, uid: 0, gid: 0 };
    let mut len = size_of::<libc::ucred>() as libc::socklen_t;
    socket_option(stream.as_raw_fd(), libc::SO_PEERCRED, std::slice::from_mut(&mut cred), &mut len)?;
    if len as usize != size_of::<libc::ucred>() {
        return Err(io::Error::other("incomplete Unix peer credentials"));
    }
    let mut groups = vec![0; 16];
    let group_size = size_of::<libc::gid_t>();
    len = (groups.len() * group_size) as libc::socklen_t;
    // The Linux kernel returns ERANGE and supplies the required byte count in optlen.
    if let Err(error) = socket_option(stream.as_raw_fd(), libc::SO_PEERGROUPS, &mut groups, &mut len) {
        if error.raw_os_error() != Some(libc::ERANGE) || len as usize > 65_536 * group_size || !(len as usize).is_multiple_of(group_size) {
            return Err(error);
        }
        groups.resize(len as usize / group_size, 0);
        socket_option(stream.as_raw_fd(), libc::SO_PEERGROUPS, &mut groups, &mut len)?;
    }
    groups.truncate(len as usize / group_size);
    Ok(Peer {
        pid: cred.pid.max(0) as u32,
        unix: Some(Credentials::new(cred, groups, owner, group)?),
        ..Peer::default()
    })
}

fn probe(path: &Path) -> io::Result<()> {
    // SAFETY: sockaddr_un contains only integers and bytes, and zero terminates the pathname.
    let mut address: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    address.sun_family = libc::AF_UNIX as libc::sa_family_t;
    let bytes = path.as_os_str().as_bytes();
    if bytes.len() >= address.sun_path.len() {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "socket path is too long"));
    }
    for (out, &byte) in address.sun_path.iter_mut().zip(bytes) {
        *out = byte as libc::c_char;
    }
    // A full live listener queue must not block a second daemon's startup.
    // SAFETY: socket has no pointer arguments.
    let fd = unsafe { libc::socket(libc::AF_UNIX, libc::SOCK_STREAM | libc::SOCK_NONBLOCK | libc::SOCK_CLOEXEC, 0) };
    if fd == -1 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the socket syscall returned a new, owned descriptor.
    let fd = unsafe { OwnedFd::from_raw_fd(fd) };
    let len = std::mem::offset_of!(libc::sockaddr_un, sun_path) + bytes.len() + 1;
    loop {
        // SAFETY: the address is initialized and len includes its trailing NUL.
        if unsafe { libc::connect(fd.as_raw_fd(), (&raw const address).cast(), len as libc::socklen_t) } == -1 {
            let error = io::Error::last_os_error();
            if error.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(error);
        }
        return Ok(());
    }
}

pub(crate) struct Socket {
    listener: UnixListener,
    // AF_UNIX has no bindat or connectat. Use the held directory via procfs for every path operation.
    path: PathBuf,
    _dir: File,
    inode: (u64, u64),
    owner: libc::uid_t,
    group: libc::gid_t,
    /// Runs as each request is about to be answered, so tests can hold one in flight.
    #[cfg(test)]
    before_answer: Option<Arc<dyn Fn() + Send + Sync>>,
}

impl Socket {
    pub(crate) fn bind(path: &Path) -> io::Result<Self> {
        // Validate the pathname clients will use as well as the descriptor-relative pathname below.
        SocketAddr::from_pathname(path)?;
        let dir = state_dirs::open_runtime_dir(path.parent().ok_or_else(|| io::Error::other("socket has no runtime directory"))?)?;
        // Serialize liveness check, bind and cleanup even when daemons have different state roots.
        loop {
            // SAFETY: dir is held for the lifetime of the listener and is a valid open directory descriptor.
            if unsafe { libc::flock(dir.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == -1 {
                let error = io::Error::last_os_error();
                if error.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(io::Error::other(format!("couldn't lock the socket runtime directory: {error}")));
            }
            break;
        }
        let leaf = path.file_name().ok_or_else(|| io::Error::other("socket has no file name"))?;
        let path = PathBuf::from(format!("/proc/self/fd/{}", dir.as_raw_fd())).join(leaf);
        match fs::symlink_metadata(&path) {
            Ok(meta) if meta.file_type().is_socket() => match probe(&path) {
                Err(error) if error.raw_os_error() == Some(libc::ECONNREFUSED) => fs::remove_file(&path)?,
                Ok(()) => return Err(io::Error::new(io::ErrorKind::AddrInUse, "a live Unix socket already listens here")),
                Err(error) => {
                    return Err(io::Error::other(format!(
                        "couldn't verify that the existing Unix socket is stale: {error}"
                    )))
                }
            },
            Ok(_) => {
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    "the existing endpoint is not a Unix socket",
                ))
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }

        let meta = dir.metadata()?;
        // std uses SOCK_CLOEXEC for bind and accept on Linux. hubd sets umask 0177 here.
        let listener = UnixListener::bind(&path)?;
        let bound = fs::symlink_metadata(&path)?;
        let socket = Self {
            listener,
            path,
            _dir: dir,
            inode: (bound.dev(), bound.ino()),
            owner: meta.uid(),
            group: meta.gid(),
            #[cfg(test)]
            before_answer: None,
        };
        std::os::unix::fs::lchown(&socket.path, None, Some(socket.group))?;
        fs::set_permissions(&socket.path, fs::Permissions::from_mode(0o660))?;
        socket.listener.set_nonblocking(true)?;
        Ok(socket)
    }

    pub(crate) fn serve(self, engine: Arc<Engine>) -> io::Result<Server> {
        let stop = Arc::new(AtomicBool::new(false));
        let requested = stop.clone();
        let in_flight = Arc::new(InFlight::default());
        let answering = in_flight.clone();
        let thread = thread::Builder::new().name("cli-socket-accept".into()).spawn(move || {
            let slots = Slots::new(CONNECTIONS, CONNECTIONS);
            let mut reported = HashSet::new();
            while !requested.load(Ordering::Acquire) {
                let stream = match self.listener.accept() {
                    Ok((stream, _)) => stream,
                    Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                        thread::park_timeout(Duration::from_millis(50));
                        super::forget_idle_clients(&engine, Instant::now());
                        continue;
                    }
                    Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                    Err(error) => {
                        if reported.insert(error.kind()) {
                            crate::engine::write_app_log("app", &format!("Couldn't accept a Unix socket request: {error}"));
                        }
                        thread::park_timeout(Duration::from_secs(1));
                        continue;
                    }
                };
                let Some(slot) = slots.take(IpAddr::V4(Ipv4Addr::LOCALHOST)) else {
                    continue;
                };
                let (engine, answering, owner, group) = (engine.clone(), answering.clone(), self.owner, self.group);
                #[cfg(test)]
                let before = self.before_answer.clone();
                let _ = thread::Builder::new().name("cli-socket-client".into()).spawn(move || {
                    let _slot = slot;
                    let enter = || {
                        let entered = answering.enter();
                        #[cfg(test)]
                        if let Some(before) = before.as_ref().filter(|_| entered.is_some()) {
                            before();
                        }
                        entered
                    };
                    if let Err(error) = serve_one(&engine, stream, owner, group, enter) {
                        if matches!(error.kind(), io::ErrorKind::Unsupported | io::ErrorKind::PermissionDenied) {
                            crate::engine::write_app_log("app", &format!("Couldn't authenticate a Unix socket caller: {error}"));
                        }
                    }
                });
            }
            drop(self);
        })?;
        Ok(Server {
            stop,
            in_flight,
            thread: Some(thread),
        })
    }
}

impl Drop for Socket {
    fn drop(&mut self) {
        if fs::symlink_metadata(&self.path).is_ok_and(|meta| (meta.dev(), meta.ino()) == self.inode) {
            let _ = fs::remove_file(&self.path);
        }
    }
}

pub(crate) struct Server {
    stop: Arc<AtomicBool>,
    in_flight: Arc<InFlight>,
    thread: Option<thread::JoinHandle<()>>,
}

impl Drop for Server {
    /// Stops accepting, refuses requests not yet answered, and waits for those being answered.
    fn drop(&mut self) {
        self.in_flight.close();
        self.stop.store(true, Ordering::Release);
        if let Some(thread) = self.thread.take() {
            thread.thread().unpark();
            let _ = thread.join();
        }
        let left = self.in_flight.wait(DRAIN_LIMIT);
        if left > 0 {
            crate::engine::write_app_log(
                "app",
                &format!("{left} socket request(s) were still being answered when the daemon stopped waiting for them."),
            );
        }
    }
}

fn remaining(until: Instant) -> io::Result<Duration> {
    until
        .checked_duration_since(Instant::now())
        .filter(|left| !left.is_zero())
        .ok_or(io::ErrorKind::TimedOut.into())
}

fn serve_one(
    engine: &Arc<Engine>,
    mut stream: UnixStream,
    owner: libc::uid_t,
    group: libc::gid_t,
    enter: impl FnOnce() -> Option<Answering>,
) -> io::Result<()> {
    let peer = peer(&stream, owner, group)?;
    let mut line = Vec::new();
    let mut chunk = [0; 4096];
    let until = Instant::now() + IO_LIMIT;
    while line.len() < MAX_REQUEST {
        stream.set_read_timeout(Some(remaining(until)?))?;
        let capacity = chunk.len().min(MAX_REQUEST - line.len());
        let read = match stream.read(&mut chunk[..capacity]) {
            Ok(0) => return Err(io::ErrorKind::UnexpectedEof.into()),
            Ok(read) => read,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        };
        if let Some(end) = chunk[..read].iter().position(|&byte| byte == b'\n') {
            line.extend_from_slice(&chunk[..=end]);
            break;
        }
        line.extend_from_slice(&chunk[..read]);
    }
    let reply = match enter() {
        Some(_answering) => answer(engine, &line, &peer),
        None => {
            serde_json::json!({"v": 1, "status": 503, "body": {"error": "hub_stopping", "message": "Ark Server Hub is shutting down."}})
                .to_string()
                + "\n"
        }
    };
    let mut bytes = reply.as_bytes();
    let until = Instant::now() + IO_LIMIT;
    while !bytes.is_empty() {
        stream.set_write_timeout(Some(remaining(until)?))?;
        let written = match stream.write(bytes) {
            Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
            Ok(written) => written,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        };
        bytes = &bytes[written..];
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{Config, Server};
    use serde_json::{json, Value};
    use std::os::unix::fs::symlink;

    struct Runtime(PathBuf);

    impl Runtime {
        fn new() -> Self {
            // Keep the real path short enough for sockaddr_un even in the isolated gate.
            let path = Path::new("/tmp").join(format!("ash-sock-{}", crate::config::new_id()));
            fs::create_dir(&path).unwrap();
            Self(path)
        }

        fn socket(&self) -> PathBuf {
            self.0.join("control.sock")
        }
    }

    impl Drop for Runtime {
        fn drop(&mut self) {
            fs::remove_dir_all(&self.0).unwrap();
        }
    }

    #[test]
    fn socket_rebinds_stale_and_sets_mode_group_cloexec_and_cleanup() {
        let runtime = Runtime::new();
        let path = runtime.socket();
        drop(UnixListener::bind(&path).unwrap());
        let socket = Socket::bind(&path).unwrap();
        let meta = fs::symlink_metadata(&path).unwrap();
        assert_eq!(meta.mode() & 0o777, 0o660);
        let folder = fs::metadata(&runtime.0).unwrap();
        assert_eq!((meta.uid(), meta.gid()), (folder.uid(), folder.gid()));
        let _client = UnixStream::connect(&path).unwrap();
        let (stream, _) = socket.listener.accept().unwrap();
        for fd in [socket.listener.as_raw_fd(), stream.as_raw_fd()] {
            // SAFETY: Both descriptors are held for the call.
            assert_eq!(unsafe { libc::fcntl(fd, libc::F_GETFD) }, libc::FD_CLOEXEC);
        }
        let credentials = peer(&stream, socket.owner, socket.group).unwrap();
        assert_eq!(credentials.pid, std::process::id());
        let credentials = credentials.unix.unwrap();
        assert_eq!(credentials.uid, folder.uid());
        assert!(credentials.administrator);
        // SAFETY: A zero size and null buffer request the current supplementary group count.
        let count = unsafe { libc::getgroups(0, std::ptr::null_mut()) };
        assert_eq!(credentials.groups.len(), count as usize);
        drop(socket);
        assert!(fs::symlink_metadata(&path).is_err());
    }

    #[test]
    fn socket_refuses_live_regular_and_symlink_endpoints_and_unsafe_directories() {
        let runtime = Runtime::new();
        let path = runtime.socket();
        let live = UnixListener::bind(&path).unwrap();
        assert_eq!(Socket::bind(&path).err().unwrap().kind(), io::ErrorKind::AddrInUse);
        drop(live);
        fs::remove_file(&path).unwrap();
        let target = runtime.0.join("target");
        fs::write(&target, b"keep").unwrap();
        symlink(&target, &path).unwrap();
        assert_eq!(Socket::bind(&path).err().unwrap().kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(fs::read_link(&path).unwrap(), target);
        assert_eq!(fs::read(&target).unwrap(), b"keep");
        fs::remove_file(&path).unwrap();
        fs::write(&path, b"keep also").unwrap();
        assert_eq!(Socket::bind(&path).err().unwrap().kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(fs::read(&path).unwrap(), b"keep also");
        let real = runtime.0.join("real");
        fs::create_dir(&real).unwrap();
        let link = runtime.0.join("link");
        symlink(real, &link).unwrap();
        assert!(Socket::bind(&link.join("control.sock")).is_err());
        fs::set_permissions(&runtime.0, fs::Permissions::from_mode(0o770)).unwrap();
        assert_eq!(Socket::bind(&path).err().unwrap().kind(), io::ErrorKind::PermissionDenied);
    }

    #[test]
    fn shutdown_refuses_unanswered_requests_and_waits_for_one_being_answered() {
        use std::io::{BufRead, BufReader};
        use std::sync::mpsc;

        let runtime = Runtime::new();
        let path = runtime.socket();
        let mut socket = Socket::bind(&path).unwrap();
        let (entered, held) = mpsc::channel();
        let (release, released) = mpsc::channel::<()>();
        let released = Mutex::new(released);
        let first = AtomicBool::new(true);
        // Only the first request is held in flight; any later one passes straight on.
        socket.before_answer = Some(Arc::new(move || {
            if first.swap(false, Ordering::SeqCst) {
                entered.send(()).unwrap();
                let _ = crate::engine::lock(&released).recv_timeout(Duration::from_secs(10));
            }
        }));
        let engine = Engine::new(
            Config {
                cli_enabled: true,
                ..Default::default()
            },
            false,
        );
        let server = socket.serve(engine).unwrap();
        let in_flight = server.in_flight.clone();
        let request = json!({"v":1, "method":"GET", "path":"/api/v1/servers", "source":"cli", "client":"drain"}).to_string() + "\n";
        let ask = |stream: &mut UnixStream| -> Value {
            stream.write_all(request.as_bytes()).unwrap();
            let mut line = String::new();
            BufReader::new(&*stream).read_line(&mut line).unwrap();
            serde_json::from_str(&line).unwrap()
        };

        let mut answered = UnixStream::connect(&path).unwrap();
        let mut waiting = UnixStream::connect(&path).unwrap();
        for stream in [&answered, &waiting] {
            stream.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        }
        let request_a = request.clone();
        let held_reply = thread::spawn(move || {
            answered.write_all(request_a.as_bytes()).unwrap();
            let mut line = String::new();
            BufReader::new(&answered).read_line(&mut line).unwrap();
            serde_json::from_str::<Value>(&line).unwrap()
        });
        held.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(*crate::engine::lock(&in_flight.state), (false, 1));
        // The second connection is accepted before the stop (the loop polls every 50 ms) but has sent nothing yet.
        thread::sleep(Duration::from_millis(300));

        let stopping = thread::spawn(move || drop(server));
        while !crate::engine::lock(&in_flight.state).0 {
            thread::sleep(Duration::from_millis(5));
        }
        let refused = ask(&mut waiting);
        assert_eq!(
            (refused["status"].as_u64(), refused["body"]["error"].as_str()),
            (Some(503), Some("hub_stopping"))
        );
        thread::sleep(Duration::from_millis(200));
        assert!(!stopping.is_finished(), "shutdown must wait for the request being answered");
        release.send(()).unwrap();
        let reply = held_reply.join().unwrap();
        assert_eq!(reply["status"], 200, "{reply}");
        stopping.join().unwrap();
        assert_eq!(*crate::engine::lock(&in_flight.state), (true, 0));
        assert!(fs::symlink_metadata(&path).is_err());
    }

    #[test]
    fn socket_rights_come_from_peer_uid_and_groups_even_for_the_same_request() {
        let engine = Engine::new(
            Config {
                cli_enabled: false,
                servers: vec![Server {
                    name: "hidden test profile".into(),
                    endpoint: "socket-fixture".into(),
                    ..Default::default()
                }],
                ..Default::default()
            },
            false,
        );
        let request =
            json!({"v":1, "method":"GET", "path":"/api/v1/servers", "source":"mcp", "client":"socket fixture"}).to_string() + "\n";
        for (uid, gid, groups, admin) in [
            (100, 201, vec![], true),
            (100, 200, vec![201], true),
            (0, 200, vec![], true),
            (101, 201, vec![], true),
            (101, 200, vec![205, 201], true),
            (101, 200, vec![205], false),
        ] {
            let cred = Credentials::new(libc::ucred { pid: 1, uid, gid }, groups, 100, 201).unwrap();
            let peer = Peer {
                unix: Some(cred),
                ..Peer::default()
            };
            let reply: Value = serde_json::from_str(&answer(&engine, request.as_bytes(), &peer)).unwrap();
            if admin {
                assert_eq!(reply["status"], 200);
                assert_eq!(reply["body"].as_array().unwrap().len(), 1);
            } else {
                assert_eq!(reply["body"]["error"], "tools_disabled");
                engine.config().cli_enabled = true;
                let reply: Value = serde_json::from_str(&answer(&engine, request.as_bytes(), &peer)).unwrap();
                assert!(reply["body"].as_array().unwrap().is_empty());
                let route = json!({"v":1, "method":"POST", "path":"/api/host/1/operator-keys", "source":"cli", "client":"socket fixture"})
                    .to_string()
                    + "\n";
                let reply: Value = serde_json::from_str(&answer(&engine, route.as_bytes(), &peer)).unwrap();
                assert_eq!(reply["status"], 403);
                assert_eq!(reply["body"]["error"], "socket_administrator_required");
            }
        }
    }

    #[test]
    fn a_socket_peer_outside_the_group_keeps_every_tool_control_whatever_source_it_claims() {
        let servers = [0, 1, 2].map(|tool_access| Server {
            name: format!("socket server {tool_access}"),
            endpoint: format!("socket-{tool_access}"),
            tool_access,
            ..Default::default()
        });
        let engine = Engine::new(
            Config {
                cli_enabled: true,
                servers: servers.into(),
                ..Default::default()
            },
            false,
        );
        let peer = |pid, groups| Peer {
            pid: pid as u32,
            unix: Some(Credentials::new(libc::ucred { pid, uid: 101, gid: 200 }, groups, 100, 201).unwrap()),
            ..Peer::default()
        };
        let (outsider, member) = (peer(7, vec![205]), peer(8, vec![205, 201]));
        let ask = |peer: &Peer, source: &str, method: &str, path: &str, body: Value| -> Value {
            *crate::engine::lock(&engine.tool_limits) = Default::default();
            let line =
                json!({"v":1, "method":method, "path":path, "body":body, "source":source, "client":"socket fixture"}).to_string() + "\n";
            serde_json::from_str(&answer(&engine, line.as_bytes(), peer)).unwrap()
        };
        let refused = |reply: Value| {
            (
                reply["status"].as_u64().unwrap(),
                reply["body"]["error"].as_str().unwrap_or_default().to_owned(),
            )
        };
        for source in ["cli", "mcp"] {
            for (path, body, status, error) in [
                ("/api/v1/servers/socket-0/start", Value::Null, 404, "server_not_found"),
                ("/api/v1/servers/socket-1/start", Value::Null, 403, "watch_only"),
                (
                    "/api/v1/servers/socket-2/kill",
                    json!({"confirm": "socket-2"}),
                    403,
                    "risky_disabled",
                ),
                (
                    "/api/v1/servers/socket-2/stop",
                    json!({"minutes": 0, "confirm": "socket-2"}),
                    403,
                    "risky_disabled",
                ),
                (
                    "/api/host/1/profiles/socket-2/start",
                    json!({"hostId": "h", "requestId": "r"}),
                    403,
                    "socket_administrator_required",
                ),
                ("/api/host/1/operator-keys", json!({}), 403, "socket_administrator_required"),
            ] {
                let reply = ask(&outsider, source, "POST", path, body);
                assert_eq!(refused(reply), (status, error.to_owned()), "{source} {path}");
            }
            engine.config().cli_allow_risky = true;
            let reply = ask(
                &outsider,
                source,
                "POST",
                "/api/v1/servers/socket-2/kill",
                json!({"confirm": "socket-1"}),
            );
            assert_eq!(refused(reply), (428, "confirmation_required".to_owned()));
            engine.config().cli_allow_risky = false;
            engine.config().cli_enabled = false;
            let reply = ask(&outsider, source, "GET", "/api/v1/servers", Value::Null);
            assert_eq!(refused(reply), (403, "tools_disabled".to_owned()));
            engine.config().cli_enabled = true;
            let listed = ask(&outsider, source, "GET", "/api/v1/servers", Value::Null);
            assert_eq!(listed["body"].as_array().unwrap().len(), 2, "{listed}");
        }

        // A member of the socket group sees every server and isn't held to tool access or the risky switch.
        let listed = ask(&member, "mcp", "GET", "/api/v1/servers", Value::Null);
        assert_eq!(listed["body"].as_array().unwrap().len(), 3, "{listed}");
        let reply = ask(&member, "mcp", "POST", "/api/v1/servers/socket-1/cancel", Value::Null);
        assert_ne!(reply["body"]["error"], "watch_only", "{reply}");
        let reply = ask(
            &member,
            "cli",
            "POST",
            "/api/v1/servers/socket-0/kill",
            json!({"confirm": "socket-0"}),
        );
        assert!(
            !matches!(reply["body"]["error"].as_str(), Some("risky_disabled" | "server_not_found")),
            "{reply}"
        );

        // Both peers are recorded by uid, gid and groups, never by the source they claimed.
        let recent = &crate::engine::lock(&engine.tools).recent;
        for credentials in [
            "(pid 7, uid 101, gid 200, groups [205])",
            "(pid 8, uid 101, gid 200, groups [205, 201])",
        ] {
            let line = format!("through Unix socket {credentials}");
            assert!(recent.iter().any(|event| event.text.contains(&line)), "{line}");
        }
        assert!(recent
            .iter()
            .all(|event| !event.text.contains("through CLI") && !event.text.contains("through MCP")));
    }

    #[test]
    fn service_owner_without_socket_group_is_rejected_outright() {
        for groups in [vec![], vec![205]] {
            let err = Credentials::new(
                libc::ucred {
                    pid: 9,
                    uid: 100,
                    gid: 200,
                },
                groups,
                100,
                201,
            )
            .err()
            .unwrap();
            assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);
        }
        // SAFETY: geteuid and getegid have no preconditions.
        let (uid, gid) = unsafe { (libc::geteuid(), libc::getegid()) };
        if uid == 0 {
            return;
        }
        // Pick a group ID this process is not a member of.
        let mut current = vec![0 as libc::gid_t; 64];
        // SAFETY: current has capacity matching its passed length.
        let count = unsafe { libc::getgroups(current.len() as libc::c_int, current.as_mut_ptr()) };
        if count < 0 {
            return;
        }
        current.truncate(count as usize);
        let other_group = (1 as libc::gid_t..libc::gid_t::MAX)
            .find(|&candidate| candidate != gid && !current.contains(&candidate))
            .unwrap();
        let engine = Engine::new(
            Config {
                cli_enabled: true,
                ..Default::default()
            },
            false,
        );
        let in_flight = Arc::new(InFlight::default());
        let (mut client, server) = UnixStream::pair().unwrap();
        let result = serve_one(&engine, server, uid, other_group, || in_flight.enter());
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::PermissionDenied);
        let mut buf = [0u8; 16];
        assert_eq!(client.read(&mut buf).unwrap(), 0);
    }
}
