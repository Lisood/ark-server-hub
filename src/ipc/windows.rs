use super::{answer, Peer, MAX_REQUEST};
use crate::engine::{lock, Engine, ToolsState};
use crate::notices::Tone;
use crate::paths::wide;
use crate::pipe_name::{owned, pipe_name, user_sid, LocalMemory};
use crate::web::Slots;
use std::collections::VecDeque;
use std::ffi::c_void;
use std::fs::{File, OpenOptions};
use std::io;
use std::net::{IpAddr, Ipv4Addr};
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::{AsRawHandle, OwnedHandle, RawHandle};
use std::path::Path;
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, PoisonError, Weak};
use std::thread;
use std::time::{Duration, Instant};

const WATCH: Duration = Duration::from_secs(1);
const IO_LIMIT: Duration = Duration::from_secs(5);
const CONNECTIONS: usize = 8;
const ERROR_IO_PENDING: i32 = 997;
const ERROR_PIPE_CONNECTED: i32 = 535;
const ERROR_NO_DATA: i32 = 232;
const WAIT_TIMEOUT: i32 = 258;
const SECURITY_MANDATORY_HIGH_RID: u32 = 0x3000;
const SECURITY_MANDATORY_SYSTEM_RID: u32 = 0x4000;
const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;
const TOKEN_QUERY: u32 = 0x0008;
const TOKEN_INTEGRITY_LEVEL: i32 = 25;
const WRITE_DAC: u32 = 0x0004_0000;
const CLIENT_PIPE_ACCESS: u32 = 0x0012_019b;
const SE_KERNEL_OBJECT: u32 = 6;
const DACL_SECURITY_INFORMATION: u32 = 0x0000_0004;
const PROTECTED_DACL_SECURITY_INFORMATION: u32 = 0x8000_0000;

#[repr(C)]
struct SecurityAttributes {
    length: u32,
    descriptor: *mut c_void,
    inherit: i32,
}

#[repr(C)]
struct Overlapped {
    internal: usize,
    internal_high: usize,
    offset: u32,
    offset_high: u32,
    event: RawHandle,
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn CreateNamedPipeW(
        name: *const u16,
        open_mode: u32,
        pipe_mode: u32,
        max_instances: u32,
        out_buf: u32,
        in_buf: u32,
        timeout: u32,
        security: *const SecurityAttributes,
    ) -> RawHandle;
    fn ConnectNamedPipe(pipe: RawHandle, overlap: *mut Overlapped) -> i32;
    fn DisconnectNamedPipe(pipe: RawHandle) -> i32;
    fn GetNamedPipeClientProcessId(pipe: RawHandle, pid: *mut u32) -> i32;
    fn CreateEventW(security: *const SecurityAttributes, manual_reset: i32, initial: i32, name: *const u16) -> RawHandle;
    fn ReadFile(file: RawHandle, buffer: *mut u8, bytes: u32, read: *mut u32, overlap: *mut c_void) -> i32;
    fn WriteFile(file: RawHandle, buffer: *const u8, bytes: u32, written: *mut u32, overlap: *mut Overlapped) -> i32;
    fn GetOverlappedResultEx(file: RawHandle, overlap: *mut Overlapped, transferred: *mut u32, millis: u32, alertable: i32) -> i32;
    fn CancelIoEx(file: RawHandle, overlap: *mut Overlapped) -> i32;
    fn GetCurrentProcess() -> RawHandle;
    fn OpenProcess(access: u32, inherit: i32, pid: u32) -> RawHandle;
    fn DuplicateHandle(
        source_process: RawHandle,
        source: RawHandle,
        target_process: RawHandle,
        target: *mut RawHandle,
        access: u32,
        inherit: i32,
        options: u32,
    ) -> i32;
}

#[link(name = "advapi32")]
unsafe extern "system" {
    fn ConvertStringSecurityDescriptorToSecurityDescriptorW(sddl: *const u16, revision: u32, out: *mut *mut c_void, bytes: *mut u32)
        -> i32;
    fn GetSecurityDescriptorDacl(descriptor: *mut c_void, present: *mut i32, dacl: *mut *mut c_void, defaulted: *mut i32) -> i32;
    fn SetSecurityInfo(
        handle: RawHandle,
        kind: u32,
        info: u32,
        owner: *mut c_void,
        group: *mut c_void,
        dacl: *mut c_void,
        sacl: *mut c_void,
    ) -> u32;
    fn OpenProcessToken(process: RawHandle, access: u32, token: *mut RawHandle) -> i32;
    fn GetTokenInformation(token: RawHandle, class: i32, info: *mut c_void, bytes: u32, needed: *mut u32) -> i32;
    fn GetSidSubAuthorityCount(sid: *mut c_void) -> *mut u8;
    fn GetSidSubAuthority(sid: *mut c_void, index: u32) -> *mut u32;
}

pub(super) fn integrity_label(level: u32) -> &'static str {
    if level >= SECURITY_MANDATORY_SYSTEM_RID {
        "SI"
    } else if level >= SECURITY_MANDATORY_HIGH_RID {
        "HI"
    } else {
        "ME"
    }
}

pub(super) fn setup_sddl(sid: &str, level: u32) -> String {
    let label = integrity_label(level);
    format!("D:P(A;;0x0016019f;;;{sid})S:(ML;;NW;;;{label})")
}

pub(super) fn locked_sddl(sid: &str, level: u32) -> String {
    let label = integrity_label(level);
    // Least-privilege client RW: FILE_READ_DATA | FILE_WRITE_DATA | FILE_READ_EA | FILE_WRITE_EA |
    // FILE_READ_ATTRIBUTES | FILE_WRITE_ATTRIBUTES | READ_CONTROL | SYNCHRONIZE (0x0012019b).
    // Excludes WRITE_DAC, WRITE_OWNER, DELETE, and FILE_CREATE_PIPE_INSTANCE; OWNER RIGHTS (OW)
    // is restricted to READ_CONTROL so even the owner SID cannot alter the pipe DACL.
    format!("D:P(A;;0x0012019b;;;{sid})(A;;RC;;;OW)S:(ML;;NW;;;{label})")
}

pub(super) fn integrity_allowed(server_level: u32, client_level: Option<u32>) -> bool {
    client_level.is_some_and(|client| client >= server_level)
}

fn parse_sddl(sddl: &str) -> io::Result<LocalMemory> {
    let sddl = wide(sddl);
    let mut descriptor = null_mut();
    // SAFETY: The SDDL is NUL-terminated, and the output is freed by LocalMemory.
    if unsafe { ConvertStringSecurityDescriptorToSecurityDescriptorW(sddl.as_ptr(), 1, &mut descriptor, null_mut()) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(LocalMemory(descriptor))
}

fn integrity_level(process: RawHandle) -> io::Result<u32> {
    let mut token = null_mut();
    // SAFETY: process is a live process handle and token is writable.
    if unsafe { OpenProcessToken(process, TOKEN_QUERY, &mut token) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let token = owned(token)?;
    let mut bytes = 0u32;
    // SAFETY: Zero-length query asks for the required buffer size.
    unsafe { GetTokenInformation(token.as_raw_handle(), TOKEN_INTEGRITY_LEVEL, null_mut(), 0, &mut bytes) };
    if bytes == 0 {
        return Err(io::Error::last_os_error());
    }
    let mut info = vec![0usize; (bytes as usize).div_ceil(size_of::<usize>())];
    // SAFETY: Buffer is pointer-aligned and at least `bytes` long. TOKEN_MANDATORY_LABEL starts with a SID pointer.
    unsafe {
        if GetTokenInformation(
            token.as_raw_handle(),
            TOKEN_INTEGRITY_LEVEL,
            info.as_mut_ptr().cast(),
            bytes,
            &mut bytes,
        ) == 0
        {
            return Err(io::Error::last_os_error());
        }
        let sid = info[0] as *mut c_void;
        if sid.is_null() {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "missing integrity SID"));
        }
        let count_ptr = GetSidSubAuthorityCount(sid);
        if count_ptr.is_null() || *count_ptr == 0 {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "invalid integrity SID"));
        }
        let rid_ptr = GetSidSubAuthority(sid, u32::from(*count_ptr - 1));
        if rid_ptr.is_null() {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "missing integrity RID"));
        }
        Ok(*rid_ptr)
    }
}

pub(super) fn current_integrity_level() -> io::Result<u32> {
    // SAFETY: GetCurrentProcess returns a valid pseudo-handle.
    integrity_level(unsafe { GetCurrentProcess() })
}

fn process_integrity_level(pid: u32) -> io::Result<u32> {
    if pid == 0 {
        return Err(io::Error::from(io::ErrorKind::PermissionDenied));
    }
    // SAFETY: OpenProcess returns a new owned handle or null.
    let process = owned(unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) })?;
    integrity_level(process.as_raw_handle())
}

fn instance(name: &[u16], descriptor: &LocalMemory, first: bool) -> io::Result<OwnedHandle> {
    const PIPE_ACCESS_DUPLEX: u32 = 3;
    const FILE_FLAG_FIRST_PIPE_INSTANCE: u32 = 0x0008_0000;
    const FILE_FLAG_OVERLAPPED: u32 = 0x4000_0000;
    const PIPE_REJECT_REMOTE_CLIENTS: u32 = 8;
    let open = PIPE_ACCESS_DUPLEX | FILE_FLAG_OVERLAPPED | if first { FILE_FLAG_FIRST_PIPE_INSTANCE | WRITE_DAC } else { 0 };
    let security = SecurityAttributes {
        length: size_of::<SecurityAttributes>() as u32,
        descriptor: descriptor.0,
        inherit: 0,
    };
    // SAFETY: Name and security descriptor live through the call. Type, read and wait mode are byte/blocking (zero).
    owned(unsafe {
        CreateNamedPipeW(
            name.as_ptr(),
            open,
            PIPE_REJECT_REMOTE_CLIENTS,
            CONNECTIONS as u32,
            8192,
            8192,
            1000,
            &security,
        )
    })
}

fn downgrade_handle(handle: OwnedHandle) -> io::Result<OwnedHandle> {
    let mut dup = null_mut();
    // SAFETY: GetCurrentProcess returns a valid pseudo-handle; `handle` stays alive through the call and `dup` is writable.
    let ok = unsafe {
        let me = GetCurrentProcess();
        DuplicateHandle(me, handle.as_raw_handle(), me, &mut dup, CLIENT_PIPE_ACCESS, 0, 0)
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    owned(dup)
}

fn lock_pipe_dacl(pipe: &OwnedHandle, locked: &LocalMemory) -> io::Result<()> {
    let mut present = 0i32;
    let mut defaulted = 0i32;
    let mut dacl = null_mut();
    // SAFETY: `locked` is a valid security descriptor owned for the duration of this call.
    if unsafe { GetSecurityDescriptorDacl(locked.0, &mut present, &mut dacl, &mut defaulted) } == 0 || present == 0 || dacl.is_null() {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `pipe` was opened with WRITE_DAC and `dacl` points inside `locked`.
    let status = unsafe {
        SetSecurityInfo(
            pipe.as_raw_handle(),
            SE_KERNEL_OBJECT,
            DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
            null_mut(),
            null_mut(),
            dacl,
            null_mut(),
        )
    };
    if status != 0 {
        return Err(io::Error::from_raw_os_error(status as i32));
    }
    Ok(())
}

struct PoolQueues {
    /// Newly created instances in FIFO creation order (still in LISTENING state until first accepted).
    fresh: VecDeque<OwnedHandle>,
    /// Disconnected instances returned by finished workers, ready for reuse.
    reused: Vec<OwnedHandle>,
}

struct PipePool {
    queues: Mutex<PoolQueues>,
    ready: Condvar,
}

impl PipePool {
    fn create(name: &[u16], sid: &str, server_il: u32) -> io::Result<Arc<Self>> {
        let initial = parse_sddl(&setup_sddl(sid, server_il))?;
        let locked = parse_sddl(&locked_sddl(sid, server_il))?;
        // Pre-allocate all CONNECTIONS instances, lock the pipe's DACL so no other process can
        // tamper with it or create additional instances, then strip WRITE_DAC from the first
        // handle without closing the instance so any client that connected during startup is still
        // served cleanly instead of receiving EOF.
        let first = instance(name, &initial, true)?;
        let mut fresh = VecDeque::with_capacity(CONNECTIONS);
        for _ in 1..CONNECTIONS {
            fresh.push_back(instance(name, &initial, false)?);
        }
        lock_pipe_dacl(&first, &locked)?;
        fresh.push_front(downgrade_handle(first)?);
        Ok(Arc::new(Self {
            queues: Mutex::new(PoolQueues {
                fresh,
                reused: Vec::with_capacity(CONNECTIONS),
            }),
            ready: Condvar::new(),
        }))
    }

    fn take(&self, stop: &AtomicBool) -> Option<OwnedHandle> {
        let mut queues = lock(&self.queues);
        loop {
            if stop.load(Ordering::Acquire) {
                return None;
            }
            if let Some(handle) = queues.fresh.pop_front().or_else(|| queues.reused.pop()) {
                return Some(handle);
            }
            let (next, _) = self
                .ready
                .wait_timeout(queues, Duration::from_millis(50))
                .unwrap_or_else(PoisonError::into_inner);
            queues = next;
        }
    }

    fn put(&self, handle: OwnedHandle) {
        lock(&self.queues).reused.push(handle);
        self.ready.notify_one();
    }
}

struct PipeReturn {
    connection: Arc<Connection>,
    pool: Arc<PipePool>,
    cycle: Arc<Cycle>,
}

impl Drop for PipeReturn {
    fn drop(&mut self) {
        if let Some(pipe) = lock(&self.connection).take() {
            // SAFETY: The worker finished with this handle and owns it exclusively.
            let disconnected = unsafe { DisconnectNamedPipe(pipe.as_raw_handle()) } != 0;
            if disconnected && !self.cycle.stop.load(Ordering::Acquire) {
                self.pool.put(pipe);
            }
        }
    }
}

struct Transfer {
    event: OwnedHandle,
}

impl Transfer {
    fn new() -> io::Result<Self> {
        // SAFETY: No session-global name or shared security descriptor is needed for a private event.
        let event = owned(unsafe { CreateEventW(null(), 1, 0, null()) })?;
        Ok(Self { event })
    }

    fn run(
        &mut self,
        pipe: &OwnedHandle,
        stop: &AtomicBool,
        until: Option<Instant>,
        start: impl FnOnce(RawHandle, *mut Overlapped) -> i32,
    ) -> io::Result<usize> {
        if stop.load(Ordering::Acquire) {
            return Err(io::ErrorKind::Interrupted.into());
        }
        let raw = pipe.as_raw_handle();
        let mut overlap = Overlapped {
            internal: 0,
            internal_high: 0,
            offset: 0,
            offset_high: 0,
            event: self.event.as_raw_handle(),
        };
        if start(raw, &mut overlap) == 0 {
            let error = io::Error::last_os_error();
            if error.raw_os_error() != Some(ERROR_IO_PENDING) {
                return Err(error);
            }
        }
        let mut transferred = 0;
        loop {
            let now = Instant::now();
            let wait = until.map_or(WATCH, |at| at.saturating_duration_since(now).min(WATCH));
            let stopped = stop.load(Ordering::Acquire);
            let expired = until.is_some_and(|at| now >= at);
            if stopped || expired {
                // SAFETY: The request has its original OVERLAPPED and live buffer. Drain it even if cancellation
                // races with completion, so Windows has stopped using that stack storage before returning.
                unsafe {
                    CancelIoEx(raw, &mut overlap);
                    GetOverlappedResultEx(raw, &mut overlap, &mut transferred, u32::MAX, 0);
                }
                return Err(if stopped {
                    io::ErrorKind::Interrupted
                } else {
                    io::ErrorKind::TimedOut
                }
                .into());
            }
            let wait_ms = wait.as_millis().clamp(1, u32::MAX as u128 - 1) as u32;
            // SAFETY: Pipe, buffer and OVERLAPPED are held until completion, with no concurrent transfer here.
            if unsafe { GetOverlappedResultEx(raw, &mut overlap, &mut transferred, wait_ms, 0) } != 0 {
                return Ok(transferred as usize);
            }
            let error = io::Error::last_os_error();
            if error.raw_os_error() != Some(WAIT_TIMEOUT) {
                return Err(error);
            }
        }
    }
}

type Connection = Mutex<Option<OwnedHandle>>;

#[derive(Default)]
struct Cycle {
    stop: AtomicBool,
    connections: Mutex<Vec<Weak<Connection>>>,
}

impl Cycle {
    fn attach(&self, handle: OwnedHandle) -> Arc<Connection> {
        let connection = Arc::new(Mutex::new(Some(handle)));
        let mut active = lock(&self.connections);
        active.retain(|connection| connection.strong_count() != 0);
        active.push(Arc::downgrade(&connection));
        connection
    }

    fn close(&self) {
        self.stop.store(true, Ordering::Release);
        for connection in lock(&self.connections).drain(..).filter_map(|connection| connection.upgrade()) {
            lock(&connection).take();
        }
    }
}

fn peer(pipe: &OwnedHandle) -> Peer {
    let mut pid = 0;
    // SAFETY: The connected pipe stays open and pid is writable.
    if unsafe { GetNamedPipeClientProcessId(pipe.as_raw_handle(), &mut pid) } == 0 {
        return Peer::default();
    }
    let exe = crate::process::image_path(pid)
        .and_then(|path| Path::new(&path).file_name().map(|name| name.to_string_lossy().into_owned()))
        .unwrap_or_default();
    Peer { pid, exe, cycle: 0 }
}

fn read_line(pipe: &OwnedHandle, transfer: &mut Transfer, stop: &AtomicBool) -> io::Result<Vec<u8>> {
    let mut line = Vec::new();
    let mut chunk = [0; 4096];
    let until = Some(Instant::now() + IO_LIMIT);
    while line.len() < MAX_REQUEST {
        let bytes = chunk.len().min(MAX_REQUEST - line.len()) as u32;
        let read = transfer.run(pipe, stop, until, |raw, overlap| {
            // SAFETY: The buffer is large enough for bytes and stays valid through completion.
            unsafe { ReadFile(raw, chunk.as_mut_ptr(), bytes, null_mut(), overlap.cast()) }
        })?;
        if read == 0 {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        if let Some(newline) = chunk[..read].iter().position(|byte| *byte == b'\n') {
            line.extend_from_slice(&chunk[..=newline]);
            break;
        }
        line.extend_from_slice(&chunk[..read]);
    }
    Ok(line)
}

fn serve_one(engine: &Arc<Engine>, connection: &Connection, stop: &AtomicBool, cycle: u64, server_il: u32) -> io::Result<()> {
    let closed = || io::Error::from(io::ErrorKind::Interrupted);
    let mut transfer = Transfer::new()?;
    let (peer, line) = {
        let handle = lock(connection);
        let pipe = handle.as_ref().ok_or_else(closed)?;
        let peer = Peer { cycle, ..peer(pipe) };
        if !integrity_allowed(server_il, process_integrity_level(peer.pid).ok()) {
            return Err(io::Error::from(io::ErrorKind::PermissionDenied));
        }
        (peer, read_line(pipe, &mut transfer, stop)?)
    };
    if stop.load(Ordering::Acquire) {
        return Err(closed());
    }
    // No handle is borrowed while the engine works. Turning access off can disconnect a slow request.
    let reply = answer(engine, &line, &peer);
    let handle = lock(connection);
    let pipe = handle.as_ref().ok_or_else(closed)?;
    let until = Some(Instant::now() + IO_LIMIT);
    let mut rest = reply.as_bytes();
    while !rest.is_empty() {
        let written = transfer.run(pipe, stop, until, |raw, overlap| {
            // SAFETY: The reply bytes stay valid through completion.
            unsafe { WriteFile(raw, rest.as_ptr(), rest.len() as u32, null_mut(), overlap) }
        })?;
        if written == 0 {
            return Err(io::ErrorKind::WriteZero.into());
        }
        rest = &rest[written..];
    }
    // The client closes after receiving its newline. This bounds our wait even if it stops reading.
    let mut end = 0;
    let _ = transfer.run(pipe, stop, until, |raw, overlap| {
        // SAFETY: The buffer is one byte, held through completion.
        unsafe { ReadFile(raw, &mut end, 1, null_mut(), overlap.cast()) }
    });
    Ok(())
}

pub(super) fn set_state(engine: &Engine, state: ToolsState) {
    let mut tools = lock(&engine.tools);
    if tools.state != state {
        if !matches!(state, ToolsState::Listening) {
            tools.clients.clear();
            tools.seen.clear();
            tools.cycle += 1;
        }
        tools.state = state;
        engine.tools_seen.fetch_add(1, Ordering::Relaxed);
    }
}

fn accept(engine: &Arc<Engine>, name: &str, cycle: &Arc<Cycle>, slots: &Arc<Slots>) -> io::Result<()> {
    let name = wide(name);
    let sid = user_sid()?;
    let server_il = current_integrity_level()?;
    let pool = PipePool::create(&name, &sid, server_il)?;
    let mut transfer = Transfer::new()?;
    set_state(engine, ToolsState::Listening);
    // Only this listener's own end moves it on, as the watcher sets Off or Failed once it has stopped.
    let listening_cycle = lock(&engine.tools).cycle;
    while let Some(listening) = pool.take(&cycle.stop) {
        let ready = transfer.run(&listening, &cycle.stop, None, |raw, overlap| {
            // SAFETY: The listening instance and event live through completion.
            unsafe { ConnectNamedPipe(raw, overlap) }
        });
        if cycle.stop.load(Ordering::Acquire) {
            break;
        }
        if let Err(error) = ready {
            match error.raw_os_error() {
                Some(ERROR_PIPE_CONNECTED) => {}
                Some(ERROR_NO_DATA) => {
                    // SAFETY: The connection is complete and this instance has no worker.
                    unsafe { DisconnectNamedPipe(listening.as_raw_handle()) };
                    pool.put(listening);
                    continue;
                }
                _ => return Err(error),
            }
        }
        let Some(slot) = slots.take(IpAddr::V4(Ipv4Addr::LOCALHOST)) else {
            // SAFETY: This connection has no worker. Return the instance to the pool.
            unsafe { DisconnectNamedPipe(listening.as_raw_handle()) };
            pool.put(listening);
            continue;
        };
        let connection = cycle.attach(listening);
        let (engine, cycle, pool) = (engine.clone(), cycle.clone(), pool.clone());
        let _ = thread::Builder::new().name("cli-pipe-client".into()).spawn(move || {
            let _slot = slot;
            // Keep `guard` declared after `_slot` so the pipe disconnects and returns to the pool
            // before releasing the slot, even on unwind.
            let guard = PipeReturn { connection, pool, cycle };
            let _ = serve_one(&engine, &guard.connection, &guard.cycle.stop, listening_cycle, server_il);
        });
    }
    Ok(())
}

fn open_client(name: &str) -> io::Result<File> {
    const SECURITY_IDENTIFICATION: u32 = 0x0001_0000;
    OpenOptions::new()
        .read(true)
        .write(true)
        .security_qos_flags(SECURITY_IDENTIFICATION)
        .open(name)
}

fn say_failure(engine: &Engine, error: &io::Error) {
    let first = !matches!(lock(&engine.tools).state, ToolsState::Failed(_));
    let message = format!("Couldn't open the CLI and MCP pipe. Another program may already have it open. {error}");
    set_state(engine, ToolsState::Failed(message.clone()));
    if first {
        engine.notify(None, Tone::Bad, &message);
    }
}

pub(crate) fn serve(engine: Arc<Engine>) {
    thread::Builder::new()
        .name("cli-pipe-watch".into())
        .spawn(move || {
            let slots = Slots::new(CONNECTIONS, CONNECTIONS);
            loop {
                if !engine.config().cli_enabled {
                    set_state(&engine, ToolsState::Off);
                    thread::sleep(WATCH);
                    continue;
                }
                let name = match pipe_name() {
                    Ok(name) => name,
                    Err(error) => {
                        say_failure(&engine, &error);
                        thread::sleep(WATCH);
                        continue;
                    }
                };
                let cycle = Arc::new(Cycle::default());
                let listener = {
                    let (engine, name, cycle, slots) = (engine.clone(), name.clone(), cycle.clone(), slots.clone());
                    thread::Builder::new()
                        .name("cli-pipe-accept".into())
                        .spawn(move || accept(&engine, &name, &cycle, &slots))
                };
                let result = listener.and_then(|listener| {
                    while !listener.is_finished() && engine.config().cli_enabled {
                        thread::sleep(WATCH);
                        super::forget_idle_clients(&engine, Instant::now());
                    }
                    if !listener.is_finished() {
                        cycle.stop.store(true, Ordering::Release);
                        let _ = open_client(&name);
                    }
                    listener
                        .join()
                        .map_err(|_| io::Error::other("the listening thread stopped unexpectedly"))?
                });
                cycle.close();
                if let Err(error) = result {
                    say_failure(&engine, &error);
                    thread::sleep(WATCH);
                }
            }
        })
        .expect("start the CLI and MCP watcher");
}

#[cfg(test)]
pub(super) fn try_create_extra_instance(name: &str) -> io::Result<OwnedHandle> {
    let name = wide(name);
    let sid = user_sid()?;
    let level = current_integrity_level()?;
    let descriptor = parse_sddl(&locked_sddl(&sid, level))?;
    instance(&name, &descriptor, false)
}

#[cfg(test)]
pub(super) fn test_pipe_round_trip_and_dacl_hardening() {
    use std::io::{BufRead, BufReader, Write};
    const ERROR_ACCESS_DENIED: i32 = 5;
    const WRITE_OWNER: u32 = 0x0008_0000;

    let name = format!("{}-sec08-{}-{}", pipe_name().unwrap(), std::process::id(), crate::config::new_id());
    let engine = Engine::new(
        crate::config::Config {
            cli_enabled: true,
            ..Default::default()
        },
        false,
    );
    let cycle = Arc::new(Cycle::default());
    let listener = {
        let (engine, cycle, name) = (engine.clone(), cycle.clone(), name.clone());
        thread::spawn(move || accept(&engine, &name, &cycle, &Slots::new(CONNECTIONS, CONNECTIONS)))
    };

    // Wait until the pipe accepts and serves the first round-trip (which also proves PipePool::create
    // has finished locking the DACL even if the client connected during startup).
    let until = Instant::now() + IO_LIMIT;
    let mut first_client = loop {
        match open_client(&name) {
            Ok(file) => break file,
            Err(error) if Instant::now() >= until => panic!("pipe did not start: {error}"),
            Err(_) => thread::sleep(Duration::from_millis(10)),
        }
    };
    first_client
        .write_all(b"{\"v\":1,\"method\":\"GET\",\"path\":\"/ipc/hello\",\"source\":\"cli\",\"client\":\"sec08-1\"}\n")
        .unwrap();
    let mut reply = String::new();
    BufReader::new(first_client).read_line(&mut reply).unwrap();
    let parsed: serde_json::Value = serde_json::from_str(&reply).unwrap();
    assert_eq!(parsed["status"], 200);

    // Same-user process cannot create extra pipe instances (no FILE_CREATE_PIPE_INSTANCE).
    let extra = try_create_extra_instance(&name).unwrap_err();
    assert_eq!(extra.raw_os_error(), Some(ERROR_ACCESS_DENIED), "{extra}");

    // Same-user process cannot open the pipe for WRITE_DAC or WRITE_OWNER.
    for access in [WRITE_DAC, WRITE_OWNER] {
        let err = OpenOptions::new().access_mode(access).open(&name).unwrap_err();
        assert_eq!(err.raw_os_error(), Some(ERROR_ACCESS_DENIED), "access {access:#x}: {err}");
    }

    // Complete CONNECTIONS + 1 more round-trips (draining all fresh handles and reusing returned ones).
    for step in 2..=(CONNECTIONS + 2) {
        let until = Instant::now() + IO_LIMIT;
        let mut client = loop {
            match open_client(&name) {
                Ok(file) => break file,
                Err(error) if Instant::now() >= until => panic!("client {step} could not connect: {error}"),
                Err(_) => thread::sleep(Duration::from_millis(10)),
            }
        };
        let request = format!("{{\"v\":1,\"method\":\"GET\",\"path\":\"/ipc/hello\",\"source\":\"cli\",\"client\":\"sec08-{step}\"}}\n");
        client.write_all(request.as_bytes()).unwrap();
        reply.clear();
        BufReader::new(client).read_line(&mut reply).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&reply).unwrap();
        assert_eq!(parsed["status"], 200);
    }

    cycle.stop.store(true, Ordering::Release);
    let _ = open_client(&name);
    let waited = listener.join().unwrap();
    cycle.close();
    waited.unwrap();
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pipe_name::PIPE_PREFIX;
    use std::io::{BufRead, BufReader, Write};

    #[test]
    fn real_pipe_round_trip() {
        let production = pipe_name().unwrap();
        assert!(production.starts_with(&format!("{PIPE_PREFIX}S-1-")));
        let name = format!("{production}-test-{}-{}", std::process::id(), crate::config::new_id());
        let engine = Engine::new(
            crate::config::Config {
                cli_enabled: true,
                ..Default::default()
            },
            false,
        );
        let cycle = Arc::new(Cycle::default());
        let listener = {
            let (engine, cycle, name) = (engine.clone(), cycle.clone(), name.clone());
            thread::spawn(move || accept(&engine, &name, &cycle, &Slots::new(CONNECTIONS, CONNECTIONS)))
        };
        let client = thread::spawn({
            let name = name.clone();
            move || -> io::Result<String> {
                let until = Instant::now() + IO_LIMIT;
                let mut file = loop {
                    match open_client(&name) {
                        Ok(file) => break file,
                        Err(error) if Instant::now() >= until => return Err(error),
                        Err(_) => thread::sleep(Duration::from_millis(10)),
                    }
                };
                file.write_all(b"{\"v\":1,\"method\":\"GET\",\"path\":\"/ipc/hello\",\"source\":\"cli\",\"client\":\"pipe test\"}\n")?;
                let mut reply = String::new();
                BufReader::new(file).read_line(&mut reply)?;
                Ok(reply)
            }
        });
        let until = Instant::now() + IO_LIMIT;
        while !client.is_finished() && Instant::now() < until {
            thread::sleep(Duration::from_millis(10));
        }
        cycle.stop.store(true, Ordering::Release);
        let _ = open_client(&name);
        let waited = listener.join().unwrap();
        cycle.close();
        waited.unwrap();
        let reply = client.join().unwrap().unwrap();
        assert!(reply.ends_with('\n'));
        let reply: serde_json::Value = serde_json::from_str(&reply).unwrap();
        assert_eq!(reply["status"], 200);
        assert_eq!(reply["body"]["appVersion"], env!("CARGO_PKG_VERSION"));
        assert_eq!(reply["body"]["servers"], 0);
    }
}
