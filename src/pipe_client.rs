#[cfg(windows)]
use std::path::PathBuf;

use crate::mcp::{ClientError, PipeReply, PipeRequest};

#[cfg(windows)]
pub fn sibling() -> std::io::Result<PathBuf> {
    Ok(std::env::current_exe()?.with_file_name("ark-server-hub.exe"))
}

#[cfg(not(any(windows, target_os = "linux")))]
pub fn exchange(_: PipeRequest) -> Result<PipeReply, ClientError> {
    Err(ClientError::NotRunning)
}

#[cfg(target_os = "linux")]
pub use linux::{exchange, socket_group};

#[cfg(all(test, target_os = "linux"))]
pub(crate) use linux::tests::Fixture;

#[cfg(any(windows, all(test, target_os = "linux")))]
const REQUEST_LIMIT: usize = 64 * 1024;
#[cfg(any(windows, all(test, target_os = "linux")))]
const REPLY_LIMIT: usize = 1024 * 1024;

#[cfg(target_os = "linux")]
mod linux {
    //! hubctl's side of the shared socket client in `ark_server_hub::local_socket`.
    use super::*;
    use ark_server_hub::local_socket::{self, SocketError};
    use ark_server_hub::state_dirs::socket_path;
    #[cfg(test)]
    use std::os::unix::net::UnixStream;
    use std::path::Path;

    pub use local_socket::socket_group;

    fn client_error(error: SocketError) -> ClientError {
        match error {
            SocketError::NotRunning => ClientError::NotRunning,
            SocketError::Denied(text) => ClientError::SocketDenied(text),
            SocketError::Busy => ClientError::Busy,
            SocketError::Timeout => ClientError::Timeout,
            SocketError::Invalid(text) => ClientError::Invalid(text),
            SocketError::Unsafe(text) | SocketError::Internal(text) => ClientError::Internal(text),
        }
    }

    #[cfg(test)]
    fn open(path: &Path) -> Result<UnixStream, ClientError> {
        local_socket::open(path).map_err(client_error)
    }

    pub fn exchange(request: PipeRequest) -> Result<PipeReply, ClientError> {
        exchange_at(request, &socket_path())
    }

    fn exchange_at(request: PipeRequest, path: &Path) -> Result<PipeReply, ClientError> {
        let line = serde_json::to_vec(&request).map_err(|error| ClientError::Internal(error.to_string()))?;
        let reply = local_socket::exchange_at(&line, request.timeout, path).map_err(client_error)?;
        Ok(PipeReply {
            v: reply.v,
            status: reply.status,
            body: reply.body,
        })
    }

    #[cfg(test)]
    pub(crate) mod tests {
        use super::*;
        use crate::mcp;
        use serde_json::{json, Value};
        use std::fs;
        use std::io::{BufRead, BufReader, Write};
        use std::os::fd::AsRawFd;
        use std::os::unix::fs::{chown, symlink, DirBuilderExt, MetadataExt, PermissionsExt};
        use std::os::unix::net::UnixListener;
        use std::path::PathBuf;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::thread::{self, JoinHandle};
        use std::time::Duration;

        pub(crate) struct Fixture {
            dir: PathBuf,
            pub(crate) path: PathBuf,
        }

        impl Fixture {
            pub(crate) fn new() -> Self {
                static NEXT: AtomicUsize = AtomicUsize::new(0);
                let dir = std::env::temp_dir().join(format!("kh-{}-{}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed)));
                fs::DirBuilder::new().mode(0o700).create(&dir).unwrap();
                let path = dir.join("control.sock");
                Self { dir, path }
            }

            pub(crate) fn reply(&self, replies: Vec<(u16, Value)>) -> JoinHandle<Vec<Value>> {
                let listener = UnixListener::bind(&self.path).unwrap();
                thread::spawn(move || {
                    replies
                        .into_iter()
                        .map(|(status, body)| {
                            let (mut stream, _) = listener.accept().unwrap();
                            stream.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
                            let mut line = String::new();
                            BufReader::new(&stream).read_line(&mut line).unwrap();
                            assert!(line.ends_with('\n'), "{line:?}");
                            let request = serde_json::from_str(&line).unwrap();
                            writeln!(stream, "{}", json!({"v": 1, "status": status, "body": body})).unwrap();
                            request
                        })
                        .collect()
                })
            }

            pub(crate) fn exchange(&self, request: PipeRequest) -> Result<PipeReply, ClientError> {
                exchange_at(request, &self.path)
            }
        }

        impl Drop for Fixture {
            fn drop(&mut self) {
                fs::remove_dir_all(&self.dir).unwrap();
            }
        }

        fn request() -> PipeRequest {
            mcp::get("/api/v1/servers", "cli", "fixture")
        }

        #[test]
        fn socket_round_trip_and_framing() {
            let fixture = Fixture::new();
            let server = fixture.reply(vec![(200, json!([{"id": "one"}]))]);
            let reply = fixture.exchange(request()).unwrap();
            assert_eq!((reply.v, reply.status, reply.body), (1, 200, json!([{"id": "one"}])));
            assert_eq!(
                server.join().unwrap(),
                [json!({
                    "v":1, "method":"GET", "path":"/api/v1/servers", "body":null, "source":"cli", "client":"fixture"
                })]
            );
        }

        #[test]
        fn socket_missing_is_not_running() {
            let fixture = Fixture::new();
            assert!(matches!(fixture.exchange(request()), Err(ClientError::NotRunning)));
        }

        #[test]
        fn socket_refused_is_not_running() {
            let fixture = Fixture::new();
            drop(UnixListener::bind(&fixture.path).unwrap());
            assert!(matches!(fixture.exchange(request()), Err(ClientError::NotRunning)));
        }

        #[test]
        fn socket_permission_denied_names_path_and_group() {
            let fixture = Fixture::new();
            let _listener = UnixListener::bind(&fixture.path).unwrap();
            fs::set_permissions(&fixture.path, fs::Permissions::from_mode(0o000)).unwrap();
            // SAFETY: these calls read the process UID and do not use pointers.
            if unsafe { libc::geteuid() } == 0 {
                return;
            }
            let gid = fs::symlink_metadata(&fixture.path).unwrap().gid();
            let error = fixture.exchange(request()).unwrap_err();
            assert!(matches!(error, ClientError::SocketDenied(_)), "{error:?}");
            assert!(error.message().contains(fixture.path.to_str().unwrap()));
            assert!(error.message().contains(&format!("GID {gid}")));
            assert!(error.message().contains("your account is in the socket group"));
        }

        #[test]
        fn socket_symlink_is_rejected() {
            let fixture = Fixture::new();
            let target = fixture.dir.join("actual.sock");
            let _listener = UnixListener::bind(&target).unwrap();
            symlink(target, &fixture.path).unwrap();
            let error = fixture.exchange(request()).unwrap_err();
            assert!(error.message().contains("is not a Unix socket"), "{error:?}");
        }

        #[test]
        fn socket_group_writable_directory_is_rejected() {
            let fixture = Fixture::new();
            let _listener = UnixListener::bind(&fixture.path).unwrap();
            fs::set_permissions(&fixture.dir, fs::Permissions::from_mode(0o770)).unwrap();
            let error = fixture.exchange(request()).unwrap_err();
            assert!(error.message().contains("writable only by its owner"), "{error:?}");
        }

        #[test]
        fn socket_folders_above_a_runtime_directory_override_must_be_trusted() {
            let fixture = Fixture::new();
            let open_folder = fixture.dir.join("open");
            let run = open_folder.join("run");
            fs::DirBuilder::new().mode(0o700).create(&open_folder).unwrap();
            fs::DirBuilder::new().mode(0o700).create(&run).unwrap();
            let path = run.join("control.sock");
            let _listener = UnixListener::bind(&path).unwrap();
            assert!(open(&path).is_ok());

            // Anyone could rename run away and put another folder with their own socket in its place.
            fs::set_permissions(&open_folder, fs::Permissions::from_mode(0o777)).unwrap();
            let error = open(&path).unwrap_err();
            let text = error.message();
            assert!(
                text.contains("can be changed by other accounts") && text.contains(open_folder.to_str().unwrap()),
                "{text}"
            );
            fs::set_permissions(&open_folder, fs::Permissions::from_mode(0o770)).unwrap();
            assert!(open(&path).is_err());
            // The sticky bit, as on /tmp, keeps others from renaming what they don't own.
            fs::set_permissions(&open_folder, fs::Permissions::from_mode(0o1777)).unwrap();
            assert!(open(&path).is_ok());

            let link = fixture.dir.join("link");
            symlink(&open_folder, &link).unwrap();
            let text = open(&link.join("run/control.sock")).unwrap_err().message().to_owned();
            assert!(text.contains("is a symbolic link"), "{text}");
            assert!(open(&run.join("../run/control.sock"))
                .unwrap_err()
                .message()
                .contains("not a plain absolute path"));

            // SAFETY: geteuid reads the process UID and does not use pointers.
            if unsafe { libc::geteuid() } == 0 {
                fs::set_permissions(&open_folder, fs::Permissions::from_mode(0o755)).unwrap();
                chown(&open_folder, Some(65534), None).unwrap();
                let text = open(&path).unwrap_err().message().to_owned();
                assert!(text.contains("belongs to another account"), "{text}");
                chown(&open_folder, Some(0), None).unwrap();
            }
        }

        #[test]
        fn untrusted_socket_owner_is_rejected_before_connecting() {
            // SAFETY: geteuid reads the process UID and does not use pointers.
            if unsafe { libc::geteuid() } != 0 {
                return;
            }
            let fixture = Fixture::new();
            let listener = UnixListener::bind(&fixture.path).unwrap();
            let uid = 65534;
            chown(&fixture.path, Some(uid), None).unwrap();
            let error = fixture.exchange(request()).unwrap_err();
            assert!(
                error.message().contains(&format!("socket file belongs to untrusted UID {uid}")),
                "{error:?}"
            );
            listener.set_nonblocking(true).unwrap();
            assert_eq!(listener.accept().unwrap_err().kind(), std::io::ErrorKind::WouldBlock);
        }

        #[test]
        fn socket_client_descriptor_has_close_on_exec() {
            let fixture = Fixture::new();
            let _listener = UnixListener::bind(&fixture.path).unwrap();
            let stream = open(&fixture.path).unwrap();
            // SAFETY: stream holds a live file descriptor and F_GETFD has no third argument.
            let flags = unsafe { libc::fcntl(stream.as_raw_fd(), libc::F_GETFD) };
            assert!(flags >= 0 && flags & libc::FD_CLOEXEC != 0);
        }

        #[test]
        fn socket_oversized_request_is_rejected_before_connect() {
            let fixture = Fixture::new();
            let mut request = request();
            request.body = json!("x".repeat(REQUEST_LIMIT));
            assert!(matches!(fixture.exchange(request), Err(ClientError::Invalid(_))));
        }

        #[test]
        fn socket_oversized_reply_is_rejected() {
            let fixture = Fixture::new();
            let listener = UnixListener::bind(&fixture.path).unwrap();
            let server = thread::spawn(move || {
                let (mut stream, _) = listener.accept().unwrap();
                stream.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
                stream.set_write_timeout(Some(Duration::from_secs(2))).unwrap();
                let mut line = String::new();
                BufReader::new(&stream).read_line(&mut line).unwrap();
                let _ = stream.write_all(&vec![b'x'; REPLY_LIMIT + 1]);
            });
            let error = fixture.exchange(request()).unwrap_err();
            assert!(error.message().contains("reply exceeds 1 MiB"), "{error:?}");
            server.join().unwrap();
        }

        #[test]
        fn socket_silent_peer_hits_request_deadline() {
            let fixture = Fixture::new();
            let _listener = UnixListener::bind(&fixture.path).unwrap();
            let mut request = request();
            request.timeout = Duration::from_millis(40);
            assert!(matches!(fixture.exchange(request), Err(ClientError::Timeout)));
        }
    }
}

#[cfg(windows)]
pub use windows::exchange;

#[cfg(windows)]
mod windows {
    use super::*;
    use crate::pipe_name::{owned as handle, pipe_name};
    use std::ffi::{c_void, OsStr};
    use std::io;
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::io::{AsRawHandle, OwnedHandle, RawHandle};
    use std::path::Path;
    use std::ptr::{null, null_mut};
    use std::sync::OnceLock;
    use std::time::Instant;

    const SECURITY_SQOS_PRESENT: u32 = 0x0010_0000;
    const SECURITY_IDENTIFICATION: u32 = 0x0001_0000;
    const FILE_FLAG_OVERLAPPED: u32 = 0x4000_0000;
    const GENERIC_READ_WRITE: u32 = 0xC000_0000;
    const OPEN_EXISTING: u32 = 3;
    const SYNCHRONIZE: u32 = 0x0010_0000;
    const QUERY_LIMITED_INFORMATION: u32 = 0x1000;
    const ACCESS_DENIED: i32 = 5;
    const PIPE_BUSY: i32 = 231;
    const IO_PENDING: i32 = 997;
    const WAIT_TIMEOUT: u32 = 258;
    const WAIT_OBJECT: u32 = 0;
    const EQUAL: i32 = 2;

    #[repr(C)]
    struct Overlapped {
        internal: usize,
        high: usize,
        offset: [u32; 2],
        event: RawHandle,
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn OpenProcess(access: u32, inherit: i32, pid: u32) -> RawHandle;
        fn OpenMutexW(access: u32, inherit: i32, name: *const u16) -> RawHandle;
        fn CreateFileW(
            name: *const u16,
            access: u32,
            share: u32,
            security: *const c_void,
            mode: u32,
            flags: u32,
            template: RawHandle,
        ) -> RawHandle;
        fn WaitNamedPipeW(name: *const u16, milliseconds: u32) -> i32;
        fn GetNamedPipeServerProcessId(pipe: RawHandle, pid: *mut u32) -> i32;
        fn QueryFullProcessImageNameW(process: RawHandle, flags: u32, image: *mut u16, length: *mut u32) -> i32;
        fn CompareStringOrdinal(left: *const u16, left_len: i32, right: *const u16, right_len: i32, ignore_case: i32) -> i32;
        fn CreateEventW(security: *const c_void, manual_reset: i32, initial_state: i32, name: *const u16) -> RawHandle;
        fn WaitForSingleObject(handle: RawHandle, milliseconds: u32) -> u32;
        fn ReadFile(file: RawHandle, data: *mut u8, len: u32, done: *mut u32, overlapped: *mut Overlapped) -> i32;
        fn WriteFile(file: RawHandle, data: *const u8, len: u32, done: *mut u32, overlapped: *mut Overlapped) -> i32;
        fn GetOverlappedResult(file: RawHandle, overlapped: *mut Overlapped, done: *mut u32, wait: i32) -> i32;
        fn CancelIoEx(file: RawHandle, overlapped: *mut Overlapped) -> i32;
    }

    fn wide(text: impl AsRef<OsStr>) -> Vec<u16> {
        text.as_ref().encode_wide().chain([0]).collect()
    }

    fn ready(ok: i32) -> io::Result<()> {
        if ok == 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(())
        }
    }

    fn name() -> io::Result<&'static [u16]> {
        static NAME: OnceLock<Vec<u16>> = OnceLock::new();
        if let Some(name) = NAME.get() {
            return Ok(name);
        }
        let name = wide(pipe_name()?);
        Ok(NAME.get_or_init(|| name))
    }

    /// The hub's instance locks, as process::INSTANCE_LOCKS: the second also covers a hub in another session.
    const INSTANCE_LOCKS: [&str; 2] = [r"Local\ArkServerHub", r"Global\ArkServerHubOnAnySession"];

    fn missing_pipe() -> ClientError {
        missing_pipe_for(INSTANCE_LOCKS)
    }

    fn missing_pipe_for(locks: [&str; 2]) -> ClientError {
        for lock in locks {
            let name = wide(lock);
            // SAFETY: name is a live, null-terminated wide string.
            match handle(unsafe { OpenMutexW(SYNCHRONIZE, 0, name.as_ptr()) }) {
                Ok(_) => return ClientError::AccessOff,
                Err(error) if error.raw_os_error() == Some(ACCESS_DENIED) => return ClientError::Denied,
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return internal(error),
            }
        }
        ClientError::NotRunning
    }

    fn internal(error: io::Error) -> ClientError {
        ClientError::Internal(format!("Ark Server Hub pipe: {error}"))
    }

    fn open_once(name: &[u16]) -> io::Result<OwnedHandle> {
        // SAFETY: name is a null-terminated UTF-16 pipe name. No security or template pointer is used.
        handle(unsafe {
            CreateFileW(
                name.as_ptr(),
                GENERIC_READ_WRITE,
                0,
                null(),
                OPEN_EXISTING,
                FILE_FLAG_OVERLAPPED | SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION,
                null_mut(),
            )
        })
    }

    fn open(name: &[u16], deadline: Instant) -> Result<OwnedHandle, ClientError> {
        let pipe = open_once(name).or_else(|error| {
            if error.raw_os_error() != Some(PIPE_BUSY) {
                return Err(error);
            }
            let milliseconds = wait_ms(deadline).clamp(1, 250);
            // SAFETY: name is a null-terminated Win32 pipe name, and the wait is bounded.
            if unsafe { WaitNamedPipeW(name.as_ptr(), milliseconds) } == 0 {
                return Err(error);
            }
            open_once(name)
        });
        pipe.map_err(|error| match error.raw_os_error() {
            Some(ACCESS_DENIED) => ClientError::Denied,
            Some(PIPE_BUSY) => ClientError::Busy,
            _ if error.kind() == io::ErrorKind::NotFound => missing_pipe(),
            _ => internal(error),
        })
    }

    fn server_image(pipe: RawHandle) -> io::Result<Vec<u16>> {
        let mut pid = 0;
        let mut image = vec![0; 32_768];
        let mut length = image.len() as u32;
        // SAFETY: the open pipe supplies the server PID and the image buffer is sized for length.
        unsafe {
            ready(GetNamedPipeServerProcessId(pipe, &mut pid))?;
            let process = handle(OpenProcess(QUERY_LIMITED_INFORMATION, 0, pid))?;
            ready(QueryFullProcessImageNameW(
                process.as_raw_handle(),
                0,
                image.as_mut_ptr(),
                &mut length,
            ))?;
        }
        image.truncate(length as usize);
        Ok(image)
    }

    fn dos_path(path: &[u16]) -> Vec<u16> {
        let unc: Vec<_> = r"\\?\UNC\".encode_utf16().collect();
        let extended: Vec<_> = r"\\?\".encode_utf16().collect();
        if let Some(rest) = path.strip_prefix(unc.as_slice()) {
            return [u16::from(b'\\'), u16::from(b'\\')]
                .into_iter()
                .chain(rest.iter().copied())
                .collect();
        }
        path.strip_prefix(extended.as_slice()).unwrap_or(path).to_vec()
    }

    fn verify_image(pipe: RawHandle, expected: &Path) -> Result<(), ClientError> {
        let image = server_image(pipe).map_err(|error| match error.raw_os_error() {
            Some(ACCESS_DENIED) => ClientError::Denied,
            _ => internal(error),
        })?;
        let found = dos_path(&image);
        let expected = dos_path(&expected.as_os_str().encode_wide().collect::<Vec<_>>());
        // SAFETY: both buffers remain live for the comparison, and their lengths exclude the NUL.
        let equal = unsafe { CompareStringOrdinal(found.as_ptr(), found.len() as i32, expected.as_ptr(), expected.len() as i32, 1) };
        if equal != EQUAL {
            return Err(ClientError::Internal(
                "The pipe belongs to a different program. Put arkhub.exe beside ark-server-hub.exe.".into(),
            ));
        }
        Ok(())
    }

    fn wait_ms(deadline: Instant) -> u32 {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            0
        } else {
            // Stay strictly below u32::MAX (Win32 INFINITE).
            remaining.as_millis().clamp(1, u32::MAX as u128 - 1) as u32
        }
    }

    enum Buffer<'a> {
        Read(&'a mut [u8]),
        Write(&'a [u8]),
    }

    fn transfer(file: RawHandle, event: RawHandle, buffer: Buffer<'_>, deadline: Instant) -> Result<usize, ClientError> {
        if wait_ms(deadline) == 0 {
            return Err(ClientError::Timeout);
        }
        let mut operation = Overlapped {
            internal: 0,
            high: 0,
            offset: [0; 2],
            event,
        };
        let mut bytes = 0;
        // SAFETY: argument buffers and operation stay live until the I/O completes or cancellation is drained.
        unsafe {
            let started = match buffer {
                Buffer::Read(data) => ReadFile(file, data.as_mut_ptr(), data.len() as u32, null_mut(), &mut operation),
                Buffer::Write(data) => WriteFile(file, data.as_ptr(), data.len() as u32, null_mut(), &mut operation),
            };
            if started == 0 {
                let error = io::Error::last_os_error();
                if error.raw_os_error() != Some(IO_PENDING) {
                    return Err(internal(error));
                }
                let wait = WaitForSingleObject(event, wait_ms(deadline));
                if wait != WAIT_OBJECT {
                    let error = if wait == WAIT_TIMEOUT {
                        ClientError::Timeout
                    } else {
                        internal(io::Error::last_os_error())
                    };
                    CancelIoEx(file, &mut operation);
                    GetOverlappedResult(file, &mut operation, &mut bytes, 1);
                    return Err(error);
                }
            }
            ready(GetOverlappedResult(file, &mut operation, &mut bytes, 1)).map_err(internal)?;
        }
        Ok(bytes as usize)
    }

    pub fn exchange(request: PipeRequest) -> Result<PipeReply, ClientError> {
        exchange_at(request, name().map_err(internal)?, &sibling().map_err(internal)?)
    }

    fn exchange_at(request: PipeRequest, name: &[u16], expected_image: &Path) -> Result<PipeReply, ClientError> {
        let mut line = serde_json::to_vec(&request).map_err(|error| ClientError::Internal(error.to_string()))?;
        line.push(b'\n');
        if line.len() > REQUEST_LIMIT {
            return Err(ClientError::Invalid("The request exceeds 64 KiB".into()));
        }
        let deadline = Instant::now() + request.timeout;
        let pipe = open(name, deadline)?;
        let pipe_handle = pipe.as_raw_handle();
        verify_image(pipe_handle, expected_image)?;
        // SAFETY: no security attributes or name are supplied. The handle is closed on every exit.
        let event = handle(unsafe { CreateEventW(null(), 1, 0, null()) }).map_err(internal)?;
        let event = event.as_raw_handle();
        let mut outgoing = line.as_slice();
        while !outgoing.is_empty() {
            let written = transfer(pipe_handle, event, Buffer::Write(outgoing), deadline)?;
            if written == 0 {
                return Err(ClientError::Internal("The pipe accepted no request bytes".into()));
            }
            outgoing = &outgoing[written..];
        }
        let mut reply = Vec::new();
        let mut chunk = [0; 8192];
        loop {
            let size = chunk.len().min(REPLY_LIMIT - reply.len());
            if size == 0 {
                return Err(ClientError::Internal("The pipe reply exceeds 1 MiB or lacks a newline".into()));
            }
            let read = transfer(pipe_handle, event, Buffer::Read(&mut chunk[..size]), deadline)?;
            if read == 0 {
                return Err(ClientError::Internal("The pipe closed before sending a complete reply".into()));
            }
            if let Some(end) = chunk[..read].iter().position(|byte| *byte == b'\n') {
                reply.extend_from_slice(&chunk[..end]);
                break;
            }
            reply.extend_from_slice(&chunk[..read]);
        }
        let reply: PipeReply =
            serde_json::from_slice(&reply).map_err(|error| ClientError::Internal(format!("Invalid pipe reply: {error}")))?;
        if reply.v != 1 || !(100..600).contains(&reply.status) {
            return Err(ClientError::Internal("The pipe reply has an unsupported version or status".into()));
        }
        Ok(reply)
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use std::fs::File;
        use std::io::{BufRead, BufReader, Write};
        use std::thread;
        use std::time::Duration;

        #[link(name = "kernel32")]
        extern "system" {
            fn CreateNamedPipeW(
                name: *const u16,
                open_mode: u32,
                pipe_mode: u32,
                instances: u32,
                output_size: u32,
                input_size: u32,
                timeout: u32,
                security: *const c_void,
            ) -> RawHandle;
            fn ConnectNamedPipe(pipe: RawHandle, overlapped: *mut Overlapped) -> i32;
            fn CreateMutexW(security: *const c_void, owner: i32, name: *const u16) -> RawHandle;
        }

        #[test]
        fn missing_pipe_sees_a_hub_holding_only_its_any_session_lock() {
            let lock = |kind: &str| format!(r"Local\ArkServerHub-W2-test-{}-{kind}", std::process::id());
            let (session, any) = (lock("session"), lock("any"));
            assert!(matches!(
                missing_pipe_for([session.as_str(), any.as_str()]),
                ClientError::NotRunning
            ));
            let name = wide(&any);
            // SAFETY: name is NUL-terminated; the handle is owned and closed at the end of the test.
            let _held = handle(unsafe { CreateMutexW(null(), 0, name.as_ptr()) }).unwrap();
            assert!(matches!(missing_pipe_for([session.as_str(), any.as_str()]), ClientError::AccessOff));
            assert_eq!(INSTANCE_LOCKS[1], r"Global\ArkServerHubOnAnySession");
        }

        fn test_pipe(suffix: &str) -> (Vec<u16>, File) {
            let name = wide(format!(r"\\.\pipe\ArkServerHub-W2-test-{}-{suffix}", std::process::id()));
            // SAFETY: name is NUL-terminated; null requests the default security descriptor.
            let server = handle(unsafe { CreateNamedPipeW(name.as_ptr(), 0x0008_0003, 8, 1, 4096, 4096, 2000, null()) }).unwrap();
            (name, File::from(server))
        }

        #[test]
        fn pipe_name_uses_the_windows_user_sid() {
            let name = pipe_name().unwrap();
            let sid = name.strip_prefix(r"\\.\pipe\ArkServerHub-S-1-").unwrap();
            assert!(sid.split('-').all(|part| part.parse::<u64>().is_ok()));
        }

        #[test]
        fn pipe_round_trip_checks_image_and_framing() {
            let (name, server) = test_pipe("roundtrip");
            let expected = std::env::current_exe().unwrap();
            let parked_handle = server.try_clone().unwrap();
            thread::scope(|scope| {
                scope.spawn(move || {
                    // SAFETY: the server handle is synchronous, and this thread owns its I/O.
                    if unsafe { ConnectNamedPipe(server.as_raw_handle(), null_mut()) } == 0 {
                        assert_eq!(io::Error::last_os_error().raw_os_error(), Some(535));
                        // ERROR_PIPE_CONNECTED
                    }
                    let mut server = BufReader::new(server);
                    let mut line = String::new();
                    server.read_line(&mut line).unwrap();
                    assert!(line.ends_with('\n'));
                    let request: serde_json::Value = serde_json::from_str(&line).unwrap();
                    assert_eq!(
                        request,
                        serde_json::json!({
                            "v": 1, "method": "GET", "path": "/ipc/hello", "body": null,
                            "source": "cli", "client": "Pipe test",
                        })
                    );
                    server.get_mut().write_all(b"{\"v\":1,\"status\":200,\"body\":").unwrap();
                    server.get_mut().write_all(b"{\"controlServers\":1}}\n").unwrap();
                });
                let request = crate::mcp::get("/ipc/hello", "cli", "Pipe test");
                let reply = exchange_at(request, &name, &expected).unwrap();
                assert_eq!(reply.body["controlServers"], 1);
            });
            drop(parked_handle);
        }

        #[test]
        fn pipe_rejects_a_different_server_image() {
            let (name, _server) = test_pipe("image");
            let request = crate::mcp::get("/ipc/hello", "cli", "Pipe test");
            assert!(matches!(
                exchange_at(request, &name, &sibling().unwrap()),
                Err(ClientError::Internal(message)) if message.contains("different program")
            ));
        }

        #[test]
        fn wait_ms_never_returns_win32_infinite() {
            let far = Instant::now() + Duration::from_secs(u64::from(u32::MAX));
            assert_eq!(wait_ms(far), u32::MAX - 1);
            let past = Instant::now().checked_sub(Duration::from_secs(1)).unwrap_or_else(Instant::now);
            assert_eq!(wait_ms(past), 0);
        }

        #[test]
        fn pipe_read_timeout_cancels_pending_io() {
            let (name, _server) = test_pipe("timeout");
            let mut request = crate::mcp::get("/ipc/hello", "cli", "Pipe test");
            request.timeout = Duration::from_millis(30);
            assert!(matches!(
                exchange_at(request, &name, &std::env::current_exe().unwrap()),
                Err(ClientError::Timeout)
            ));
        }
    }
}
