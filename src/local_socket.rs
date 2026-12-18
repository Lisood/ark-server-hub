//! The client side of the Hub's private Unix socket, shared by `ark-server-hubctl` and the Linux desktop.
//! One JSON line goes out, one comes back. Who may do what is decided by the Hub from the peer's uid and
//! groups, so this side only proves it reached the Hub's own socket: the file is a socket, every folder down
//! to it is one that only root, the Hub's account or this user can change, and the process answering is the
//! socket's owner.

use std::ffi::CStr;
use std::fs;
use std::io::{self, Read, Write};
use std::mem::{offset_of, size_of};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::os::unix::net::UnixStream;
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, Instant};

use serde_json::Value;

pub use crate::state_dirs::socket_path;

pub const REQUEST_LIMIT: usize = 64 * 1024;
pub const REPLY_LIMIT: usize = 1024 * 1024;

/// Why a socket request didn't get an answer. Each caller turns it into its own words and exit codes.
#[derive(Debug)]
pub enum SocketError {
    /// No socket, or nothing listening on it: the Hub isn't running.
    NotRunning,
    /// The account may not connect. The text names the socket and its group.
    Denied(String),
    /// The listener's queue is full.
    Busy,
    Timeout,
    Invalid(String),
    /// What answered isn't provably the Hub's own socket: nothing was sent.
    Unsafe(String),
    Internal(String),
}

/// One answer from the socket.
#[derive(Debug)]
pub struct SocketReply {
    pub v: u8,
    pub status: u16,
    pub body: Value,
}

fn group_name(gid: libc::gid_t) -> String {
    let mut buffer = [0; 4096];
    let mut group = std::mem::MaybeUninit::<libc::group>::uninit();
    let mut result = std::ptr::null_mut();
    // SAFETY: getgrgid_r initializes group and writes group strings into the live buffer on success.
    let status = unsafe { libc::getgrgid_r(gid, group.as_mut_ptr(), buffer.as_mut_ptr(), buffer.len(), &mut result) };
    if status == 0 && !result.is_null() {
        // SAFETY: result points to the initialized group whose name is NUL-terminated in buffer.
        let name = unsafe { CStr::from_ptr((*result).gr_name) };
        format!("{} (GID {gid})", name.to_string_lossy())
    } else {
        format!("GID {gid}")
    }
}

/// The group that may use the socket, for messages that tell a person which group to join.
pub fn socket_group() -> String {
    let path = socket_path();
    fs::symlink_metadata(&path)
        .ok()
        .filter(|metadata| metadata.file_type().is_socket())
        .or_else(|| path.parent().and_then(|parent| fs::symlink_metadata(parent).ok()))
        .map_or_else(|| "unavailable".into(), |metadata| group_name(metadata.gid()))
}

fn error_at(path: &Path, error: io::Error, gid: Option<libc::gid_t>) -> SocketError {
    match error.kind() {
        io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused => SocketError::NotRunning,
        io::ErrorKind::PermissionDenied => {
            let group = gid.map_or_else(|| "unavailable".into(), group_name);
            SocketError::Denied(format!(
                "No permission to connect to {} (socket group {group}). Check that your account is in the socket group and has write access.",
                path.display()
            ))
        }
        io::ErrorKind::WouldBlock => SocketError::Busy,
        _ => SocketError::Internal(format!("Ark Server Hub socket {}: {error}", path.display())),
    }
}

fn connect(path: &Path) -> io::Result<UnixStream> {
    // SAFETY: zero is valid for each field of sockaddr_un, including its padding and path.
    let mut address = unsafe { std::mem::zeroed::<libc::sockaddr_un>() };
    let bytes = path.as_os_str().as_bytes();
    if bytes.len() >= address.sun_path.len() || bytes.contains(&0) {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "Invalid Unix socket path"));
    }
    address.sun_family = libc::AF_UNIX as libc::sa_family_t;
    for (slot, byte) in address.sun_path.iter_mut().zip(bytes) {
        *slot = *byte as libc::c_char;
    }
    let len = (offset_of!(libc::sockaddr_un, sun_path) + bytes.len() + 1) as libc::socklen_t;
    // SAFETY: socket takes no pointers. Nonblocking connect reports a full listener queue as EAGAIN.
    let fd = unsafe { libc::socket(libc::AF_UNIX, libc::SOCK_STREAM | libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK, 0) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the new descriptor is valid and has no other owner.
    let stream = UnixStream::from(unsafe { OwnedFd::from_raw_fd(fd) });
    loop {
        // SAFETY: address is a live AF_UNIX sockaddr of at least len initialized bytes.
        if unsafe { libc::connect(stream.as_raw_fd(), std::ptr::from_ref(&address).cast(), len) } < 0 {
            let error = io::Error::last_os_error();
            if error.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(error);
        }
        break;
    }
    stream.set_nonblocking(false)?;
    Ok(stream)
}

fn peer_uid(stream: &UnixStream) -> io::Result<libc::uid_t> {
    let mut credentials = std::mem::MaybeUninit::<libc::ucred>::uninit();
    let expected = size_of::<libc::ucred>() as libc::socklen_t;
    let mut len = expected;
    // SAFETY: the connected stream and both output pointers are valid for their reported sizes.
    let status = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            credentials.as_mut_ptr().cast(),
            &mut len,
        )
    };
    if status < 0 {
        return Err(io::Error::last_os_error());
    }
    if len != expected {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "Invalid Unix socket peer credentials"));
    }
    // SAFETY: SO_PEERCRED succeeded and reported a complete ucred.
    Ok(unsafe { credentials.assume_init() }.uid)
}

fn validate_socket_owner(
    path: &Path,
    parent: &Path,
    socket_uid: libc::uid_t,
    dir_uid: libc::uid_t,
    me: libc::uid_t,
    service: Option<libc::uid_t>,
) -> Result<(), SocketError> {
    if socket_uid != 0 && socket_uid != me && service != Some(socket_uid) {
        return Err(SocketError::Unsafe(format!(
            "Unsafe socket {}: socket file belongs to untrusted UID {socket_uid}.",
            path.display()
        )));
    }
    if dir_uid != socket_uid && dir_uid != 0 {
        return Err(SocketError::Unsafe(format!(
            "Unsafe socket directory {}: belongs to UID {dir_uid}, not socket owner UID {socket_uid}.",
            parent.display()
        )));
    }
    Ok(())
}

fn symlink_error_in(dir: &Path) -> SocketError {
    let mut folder = PathBuf::new();
    for component in dir.components() {
        match component {
            Component::RootDir => folder.push("/"),
            Component::Normal(name) => folder.push(name),
            Component::CurDir => continue,
            Component::ParentDir | Component::Prefix(_) => {
                return SocketError::Unsafe(format!(
                    "Unsafe socket directory {}: {} is not a plain absolute path.",
                    dir.display(),
                    dir.display()
                ));
            }
        }
        if fs::symlink_metadata(&folder).is_ok_and(|meta| meta.file_type().is_symlink()) {
            return SocketError::Unsafe(format!(
                "Unsafe socket directory {}: {} is a symbolic link.",
                dir.display(),
                folder.display()
            ));
        }
    }
    SocketError::Unsafe(format!("Unsafe socket directory {}: is a symbolic link.", dir.display()))
}

/// Connects to the socket at `path` once it has checked that it is the Hub's own.
pub fn open(path: &Path) -> Result<UnixStream, SocketError> {
    if !path.is_absolute() {
        return Err(SocketError::Unsafe(format!(
            "Unsafe socket path {}: it must be an absolute path.",
            path.display()
        )));
    }
    let parent = path
        .parent()
        .ok_or_else(|| SocketError::Unsafe(format!("Unsafe socket path {}: it has no parent directory.", path.display())))?;
    let leaf = path
        .file_name()
        .ok_or_else(|| SocketError::Unsafe(format!("Unsafe socket path {}: it has no file name.", path.display())))?;
    if parent
        .components()
        .any(|component| matches!(component, Component::ParentDir | Component::Prefix(_)))
    {
        return Err(SocketError::Unsafe(format!(
            "Unsafe socket directory {}: {} is not a plain absolute path.",
            parent.display(),
            parent.display()
        )));
    }
    // Pin the parent directory with openat2(O_DIRECTORY | O_CLOEXEC, RESOLVE_NO_SYMLINKS) so
    // an ancestor cannot be swapped between validation and connect().
    let dir = crate::state_dirs::open_dir_no_symlinks(parent).map_err(|error| match error.raw_os_error() {
        Some(libc::ELOOP) => symlink_error_in(parent),
        Some(libc::ENOTDIR) => SocketError::Unsafe(format!("Unsafe socket directory {}: is not a directory.", parent.display())),
        _ => {
            let gid = (error.kind() == io::ErrorKind::PermissionDenied)
                .then(|| fs::symlink_metadata(parent).ok().map(|meta| meta.gid()))
                .flatten();
            error_at(path, error, gid)
        }
    })?;
    let directory = dir.metadata().map_err(|error| error_at(path, error, None))?;
    let pinned = PathBuf::from(format!("/proc/self/fd/{}", dir.as_raw_fd())).join(leaf);
    let metadata = fs::symlink_metadata(&pinned).map_err(|error| {
        let gid = (error.kind() == io::ErrorKind::PermissionDenied).then_some(directory.gid());
        error_at(path, error, gid)
    })?;
    if !metadata.file_type().is_socket() {
        return Err(SocketError::Unsafe(format!("{} is not a Unix socket", path.display())));
    }
    if !directory.is_dir() || directory.mode() & 0o022 != 0 {
        return Err(SocketError::Unsafe(format!(
            "Unsafe socket directory {}. It must be a directory writable only by its owner.",
            parent.display()
        )));
    }
    // SAFETY: geteuid has no preconditions.
    let me = unsafe { libc::geteuid() };
    validate_socket_owner(path, parent, metadata.uid(), directory.uid(), me, crate::state_dirs::service_uid())?;
    trusted_folders(parent, metadata.uid())?;
    let parent_now = fs::symlink_metadata(parent).map_err(|error| error_at(path, error, Some(metadata.gid())))?;
    if (parent_now.dev(), parent_now.ino()) != (directory.dev(), directory.ino()) {
        return Err(SocketError::Unsafe(format!(
            "Unsafe socket directory {}: changed while being checked.",
            parent.display()
        )));
    }
    let stream = connect(&pinned).map_err(|error| error_at(path, error, Some(metadata.gid())))?;
    drop(dir);
    let uid = peer_uid(&stream).map_err(|error| error_at(path, error, Some(metadata.gid())))?;
    if uid != metadata.uid() {
        return Err(SocketError::Unsafe(format!(
            "The server for {} has UID {uid}, but the socket file belongs to UID {}",
            path.display(),
            metadata.uid()
        )));
    }
    Ok(stream)
}

/// Every folder from `/` down to the socket's own must be one that only root, the Hub's account or this
/// user can change: owned by one of them, not a link, and writable by no one else unless sticky like
/// `/tmp`. Otherwise someone else could swap a folder above a `$RUNTIME_DIRECTORY` override and put
/// their own socket where this client looks.
fn trusted_folders(dir: &Path, hub: libc::uid_t) -> Result<(), SocketError> {
    // SAFETY: geteuid has no preconditions.
    let me = unsafe { libc::geteuid() };
    let unsafe_folder =
        |folder: &Path, why: &str| SocketError::Unsafe(format!("Unsafe socket directory {}: {} {why}.", dir.display(), folder.display()));
    let mut folder = PathBuf::new();
    for component in dir.components() {
        match component {
            Component::RootDir => folder.push("/"),
            Component::Normal(name) => folder.push(name),
            Component::CurDir => continue,
            Component::ParentDir | Component::Prefix(_) => return Err(unsafe_folder(dir, "is not a plain absolute path")),
        }
        let metadata = fs::symlink_metadata(&folder).map_err(|error| error_at(&folder, error, None))?;
        let why = if metadata.file_type().is_symlink() {
            Some("is a symbolic link")
        } else if !metadata.is_dir() {
            Some("is not a directory")
        } else if ![0, hub, me].contains(&metadata.uid()) {
            Some("belongs to another account")
        } else if metadata.mode() & 0o022 != 0 && metadata.mode() & 0o1000 == 0 {
            Some("can be changed by other accounts")
        } else {
            None
        };
        if let Some(why) = why {
            return Err(unsafe_folder(&folder, why));
        }
    }
    Ok(())
}

fn time_left(deadline: Instant) -> Result<Duration, SocketError> {
    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        Err(SocketError::Timeout)
    } else {
        Ok(remaining)
    }
}

/// Sends one request line (JSON, without its newline) to the socket at `path` and reads one reply line, all
/// within `timeout`.
pub fn exchange_at(request: &[u8], timeout: Duration, path: &Path) -> Result<SocketReply, SocketError> {
    let mut line = request.to_vec();
    line.push(b'\n');
    if line.len() > REQUEST_LIMIT {
        return Err(SocketError::Invalid("The request exceeds 64 KiB".into()));
    }
    let deadline = Instant::now() + timeout;
    let mut stream = open(path)?;
    let transfer_error = |error: io::Error| match error.kind() {
        io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock => SocketError::Timeout,
        _ => error_at(path, error, None),
    };
    let mut outgoing = line.as_slice();
    while !outgoing.is_empty() {
        stream.set_write_timeout(Some(time_left(deadline)?)).map_err(transfer_error)?;
        match stream.write(outgoing) {
            Ok(0) => return Err(SocketError::Internal("The socket accepted no request bytes".into())),
            Ok(written) => outgoing = &outgoing[written..],
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(transfer_error(error)),
        }
    }
    let mut reply = Vec::new();
    let mut chunk = [0; 8192];
    loop {
        let size = chunk.len().min(REPLY_LIMIT - reply.len());
        if size == 0 {
            return Err(SocketError::Internal("The socket reply exceeds 1 MiB or lacks a newline".into()));
        }
        stream.set_read_timeout(Some(time_left(deadline)?)).map_err(transfer_error)?;
        let read = match stream.read(&mut chunk[..size]) {
            Ok(0) => return Err(SocketError::Internal("The socket closed before sending a complete reply".into())),
            Ok(read) => read,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(transfer_error(error)),
        };
        if let Some(end) = chunk[..read].iter().position(|byte| *byte == b'\n') {
            reply.extend_from_slice(&chunk[..end]);
            break;
        }
        reply.extend_from_slice(&chunk[..read]);
    }
    #[derive(serde::Deserialize)]
    struct Line {
        v: u8,
        status: u16,
        body: Value,
    }
    let reply: Line = serde_json::from_slice(&reply).map_err(|error| SocketError::Internal(format!("Invalid socket reply: {error}")))?;
    if reply.v != 1 || !(100..600).contains(&reply.status) {
        return Err(SocketError::Internal(
            "The socket reply has an unsupported version or status".into(),
        ));
    }
    Ok(SocketReply {
        v: reply.v,
        status: reply.status,
        body: reply.body,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{symlink, DirBuilderExt};
    use std::os::unix::net::UnixListener;

    #[test]
    fn socket_owner_must_be_explicitly_trusted_and_match_directory_owner() {
        let path = Path::new("/tmp/hub/control.sock");
        let parent = Path::new("/tmp/hub");
        let me = 1000;
        let arkhub = Some(991);

        // Root, current user, and arkhub are trusted when directory owner matches (or is root).
        assert!(validate_socket_owner(path, parent, 0, 0, me, arkhub).is_ok());
        assert!(validate_socket_owner(path, parent, me, me, me, arkhub).is_ok());
        assert!(validate_socket_owner(path, parent, me, 0, me, arkhub).is_ok());
        assert!(validate_socket_owner(path, parent, 991, 991, me, arkhub).is_ok());
        assert!(validate_socket_owner(path, parent, 991, 0, me, arkhub).is_ok());

        // An arbitrary local user (e.g., pre-creating /tmp/hub/control.sock) is rejected.
        let untrusted = validate_socket_owner(path, parent, 2000, 2000, me, arkhub).unwrap_err();
        assert!(matches!(untrusted, SocketError::Unsafe(ref msg) if msg.contains("untrusted UID 2000")));

        // Without an arkhub account on the host, UID 991 is also untrusted.
        assert!(matches!(
            validate_socket_owner(path, parent, 991, 991, me, None),
            Err(SocketError::Unsafe(_))
        ));

        // Directory owned by a different non-root UID than the socket is rejected.
        let mismatch = validate_socket_owner(path, parent, 991, me, me, arkhub).unwrap_err();
        assert!(matches!(mismatch, SocketError::Unsafe(ref msg) if msg.contains("not socket owner UID 991")));
    }

    #[test]
    fn open_pins_parent_without_symlinks_and_connects_to_live_socket() {
        let dir = Path::new("/tmp").join(format!("ash-lsock-{}", crate::config::new_id()));
        let real = dir.join("real");
        let link = dir.join("link");
        fs::DirBuilder::new().mode(0o700).create(&dir).unwrap();
        fs::DirBuilder::new().mode(0o700).create(&real).unwrap();
        symlink(&real, &link).unwrap();

        let sock = real.join("control.sock");
        let _listener = UnixListener::bind(&sock).unwrap();
        assert!(open(&sock).is_ok());
        let err = open(&link.join("control.sock")).unwrap_err();
        assert!(
            matches!(err, SocketError::Unsafe(ref msg) if msg.contains("is a symbolic link")),
            "{err:?}"
        );
        let err = open(&real.join("../real/control.sock")).unwrap_err();
        assert!(
            matches!(err, SocketError::Unsafe(ref msg) if msg.contains("not a plain absolute path")),
            "{err:?}"
        );

        fs::remove_dir_all(&dir).unwrap();
    }
}
