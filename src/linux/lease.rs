//! Fail-closed checks for open files immediately before destructive changes.

use std::ffi::{CStr, OsStr};
use std::fs::{File, Metadata};
use std::io;
use std::mem::MaybeUninit;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd};
use std::os::unix::fs::MetadataExt;
use std::ptr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Once;

use super::fs::{check, identity, leaf_name};

// Linux UAPI asm-generic/fcntl.h for x86-64. libc 0.2.191 omits this fcntl command.
const F_SETSIG: libc::c_int = 10;
static SIGNAL_SETUP: Once = Once::new();
static SIGNAL_READY: AtomicBool = AtomicBool::new(false);
#[cfg(test)]
static BREAKS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

extern "C" fn lease_break(_signal: libc::c_int) {
    // The synchronous guard releases the lease. The handler must remain async-signal-safe.
    #[cfg(test)]
    if _signal != libc::SIGIO {
        BREAKS.fetch_add(1, Ordering::Relaxed);
    }
}

fn install_signal(signal: libc::c_int, allow_existing: bool) -> bool {
    // SAFETY: on Linux an all-zero sigaction is a valid initial action to populate.
    let mut action: libc::sigaction = unsafe { std::mem::zeroed() };
    // SAFETY: sigaction writes the current disposition to action for this valid signal number.
    if unsafe { libc::sigaction(signal, ptr::null(), &mut action) } != 0 {
        return false;
    }
    if action.sa_sigaction != libc::SIG_DFL {
        return allow_existing;
    }
    // SAFETY: the initialized action has a valid mask and points at a C ABI signal handler.
    unsafe {
        libc::sigemptyset(&mut action.sa_mask);
        action.sa_sigaction = lease_break as *const () as libc::sighandler_t;
        action.sa_flags = libc::SA_RESTART;
        libc::sigaction(signal, &action, ptr::null_mut()) == 0
    }
}

fn break_signal() -> io::Result<libc::c_int> {
    let signal = libc::SIGRTMIN() + 1;
    SIGNAL_SETUP.call_once(|| {
        // Linux falls back to SIGIO if its realtime signal queue is full.
        let ready = install_signal(signal, false) && install_signal(libc::SIGIO, true);
        SIGNAL_READY.store(ready, Ordering::Relaxed);
    });
    if SIGNAL_READY.load(Ordering::Relaxed) {
        return Ok(signal);
    }
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "file lease check unavailable: could not install lease-break signal handlers",
    ))
}

#[derive(Clone, Copy, Debug)]
pub enum LeaseKind {
    /// Proves there are no writers. Use an independently opened read-only descriptor.
    Read,
    /// Proves there are no other open file descriptions for the inode.
    Write,
}

/// Extra tries, 10 ms apart, for a lease refused while a starting child still holds inherited descriptors.
const LEASE_TRIES: u32 = 10;

pub(super) fn in_use() -> io::Error {
    io::Error::new(io::ErrorKind::WouldBlock, "file in use")
}

fn lease_unavailable(error: io::Error) -> io::Error {
    io::Error::new(io::ErrorKind::Unsupported, format!("file lease check unavailable: {error}"))
}

pub(super) fn current_lease(file: &File) -> io::Result<libc::c_int> {
    // SAFETY: the file owns the live fd, and F_GETLEASE takes no optional argument.
    let result = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_GETLEASE) };
    if result == -1 {
        return Err(lease_unavailable(io::Error::last_os_error()));
    }
    Ok(result)
}

struct HeldLease(File);

impl Drop for HeldLease {
    fn drop(&mut self) {
        // SAFETY: the guard owns the live fd. Closing it also drops the lease.
        unsafe { libc::fcntl(self.0.as_raw_fd(), libc::F_SETLEASE, libc::F_UNLCK) };
    }
}

/// Run a short operation with the requested lease. Transfer a private descriptor and close any
/// other Hub descriptors to the file first. The operation must neither copy data nor keep the fd.
pub fn with_lease<T>(file: File, kind: LeaseKind, operation: impl FnOnce(&File) -> io::Result<T>) -> io::Result<T> {
    let signal = break_signal()?;
    if current_lease(&file)? != libc::F_UNLCK {
        return Err(in_use());
    }
    let fd = file.as_raw_fd();
    // SAFETY: getpid has no arguments.
    let pid = unsafe { libc::getpid() };
    // SAFETY: fd belongs to file and F_SETOWN takes a process ID.
    let result = unsafe { libc::fcntl(fd, libc::F_SETOWN, pid) };
    check(result, "set lease signal owner").map_err(lease_unavailable)?;
    // SAFETY: fd belongs to file and F_SETSIG takes an integer signal number.
    check(unsafe { libc::fcntl(fd, F_SETSIG, signal) }, "route lease-break signal").map_err(lease_unavailable)?;
    let lock = match kind {
        LeaseKind::Read => libc::F_RDLCK,
        LeaseKind::Write => libc::F_WRLCK,
    };
    // A child another thread is starting holds copies of this process's descriptors from its fork until its exec
    // closes them, so a refusal is tried again for a moment before the file counts as in use.
    let mut tries = 0;
    // SAFETY: fd belongs to file and F_SETLEASE takes an integer lock type.
    while unsafe { libc::fcntl(fd, libc::F_SETLEASE, lock) } == -1 {
        let error = io::Error::last_os_error();
        if error.kind() == io::ErrorKind::Interrupted {
            continue;
        }
        if error.raw_os_error() != Some(libc::EAGAIN) {
            return Err(lease_unavailable(error));
        }
        tries += 1;
        if tries > LEASE_TRIES {
            return Err(in_use());
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    let guard = HeldLease(file);
    operation(&guard.0)
}

pub(super) fn with_write_lease_at<T>(
    dir: BorrowedFd<'_>,
    name: &CStr,
    file: File,
    before: &Metadata,
    operation: impl FnOnce(&Metadata) -> io::Result<T>,
) -> io::Result<T> {
    if !identity(dir)?.same_mount(identity(file.as_fd())?) {
        return Err(io::Error::new(
            io::ErrorKind::CrossesDevices,
            "leased file crosses a mount boundary",
        ));
    }
    with_lease(file, LeaseKind::Write, |file| {
        let current = file.metadata()?;
        if current_lease(file)? != libc::F_WRLCK {
            return Err(in_use());
        }
        if (current.dev(), current.ino(), current.size()) != (before.dev(), before.ino(), before.size())
            || (current.mtime(), current.mtime_nsec()) != (before.mtime(), before.mtime_nsec())
            || (current.ctime(), current.ctime_nsec()) != (before.ctime(), before.ctime_nsec())
        {
            return Err(io::Error::other("leased file changed since verification"));
        }
        let mut named = MaybeUninit::<libc::stat>::zeroed();
        // SAFETY: dir and name are live and named points at space for fstatat's result.
        let result = unsafe { libc::fstatat(dir.as_raw_fd(), name.as_ptr(), named.as_mut_ptr(), libc::AT_SYMLINK_NOFOLLOW) };
        check(result, "recheck leased filename")?;
        // SAFETY: fstatat initialized named on success.
        let named = unsafe { named.assume_init() };
        #[allow(clippy::unnecessary_cast)]
        let named_nlink = named.st_nlink as u64;
        if named.st_mode & libc::S_IFMT != libc::S_IFREG
            || (named.st_dev, named.st_ino, named.st_size as u64) != (current.dev(), current.ino(), current.size())
            || named_nlink != current.nlink()
        {
            return Err(io::Error::other("leased filename or file changed"));
        }
        operation(&current)
    })
}

/// Unlink a verified regular file. Keep this directory writable only by trusted writers.
/// Pass the same descriptor used to verify the file, and finish any hashing before calling.
/// Capture `verified_before` from that descriptor before hashing it.
/// A same-size rewrite within one filesystem timestamp tick escapes the snapshot check, so first prove the game cgroup is empty.
pub fn unlink_file(dir: BorrowedFd<'_>, name: &OsStr, verified: File, verified_before: &Metadata) -> io::Result<()> {
    let name = leaf_name(name)?;
    with_write_lease_at(dir, &name, verified, verified_before, |metadata| {
        if metadata.nlink() != 1 {
            return Err(io::Error::other("refusing to unlink a hard-linked file"));
        }
        // SAFETY: the borrowed dir and C string name remain live.
        check(unsafe { libc::unlinkat(dir.as_raw_fd(), name.as_ptr(), 0) }, "unlink leased file")
    })
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::linux::fs::{open_regular, replace_file, tests::TempDir};
    use std::fs;
    use std::io::{BufRead, BufReader};
    use std::path::{Path, PathBuf};
    use std::process::{Child, Command, Stdio};
    use std::time::{Duration, Instant};

    pub(in crate::linux) fn retry_lease<T>(mut acquire: impl FnMut() -> io::Result<T>) -> io::Result<T> {
        // A concurrent fork may briefly inherit the fd before close-on-exec takes effect.
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            match acquire() {
                Err(error) if error.kind() == io::ErrorKind::WouldBlock && Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(10));
                }
                result => return result,
            }
        }
    }

    struct OpenChild(Child);

    impl OpenChild {
        fn start(path: &Path, writer: bool) -> Self {
            let script = if writer {
                r#"exec 3>>"$1"; printf 'ready\n'; read -r _"#
            } else {
                r#"exec 3<"$1"; printf 'ready\n'; read -r _"#
            };
            let mut child = Self(
                Command::new("sh")
                    .args(["-ec", script, "sh"])
                    .arg(path)
                    .stdin(Stdio::piped())
                    .stdout(Stdio::piped())
                    .spawn()
                    .unwrap(),
            );
            let mut line = String::new();
            BufReader::new(child.0.stdout.take().unwrap()).read_line(&mut line).unwrap();
            assert_eq!(line.trim_end(), "ready");
            child
        }
    }

    impl Drop for OpenChild {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    #[test]
    fn a_descriptor_let_go_a_moment_later_does_not_make_the_file_in_use() {
        // As a child mid-start holds an inherited copy until its exec closes it.
        let temp = TempDir::in_dir(&std::env::temp_dir());
        let dir = temp.open();
        fs::write(temp.0.join("save"), "old").unwrap();
        let brief = fs::File::open(temp.0.join("save")).unwrap();
        let holder = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(30));
            drop(brief);
        });
        let file = open_regular(dir.as_fd(), Path::new("save")).unwrap();
        with_lease(file, LeaseKind::Write, |_| Ok(())).unwrap();
        holder.join().unwrap();
    }

    #[test]
    fn child_reader_blocks_write_lease_and_child_writer_blocks_read_lease() {
        for parent in [std::env::temp_dir(), PathBuf::from("/dev/shm")] {
            let temp = TempDir::in_dir(&parent);
            let dir = temp.open();
            let path = temp.0.join("save");
            fs::write(&path, "old").unwrap();
            let open = || open_regular(dir.as_fd(), Path::new("save")).unwrap();
            let read = OpenChild::start(&path, false);
            let error = with_lease::<()>(open(), LeaseKind::Write, |_| panic!("lease granted")).unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::WouldBlock);
            assert_eq!(error.to_string(), "file in use");
            retry_lease(|| with_lease(open(), LeaseKind::Read, |_| Ok(()))).unwrap();
            let error = replace_file(dir.as_fd(), OsStr::new("save"), b"new", 0o600, &[]).unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::WouldBlock);
            assert_eq!(fs::read(&path).unwrap(), b"old");
            assert_eq!(fs::read_dir(&temp.0).unwrap().count(), 1);
            drop(read);
            retry_lease(|| with_lease(open(), LeaseKind::Write, |_| Ok(()))).unwrap();

            let write = OpenChild::start(&path, true);
            let error = with_lease::<()>(open(), LeaseKind::Read, |_| panic!("lease granted")).unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::WouldBlock);
            drop(write);
            retry_lease(|| with_lease(open(), LeaseKind::Read, |_| Ok(()))).unwrap();
        }
    }

    #[test]
    fn unavailable_lease_is_distinct_from_busy() {
        let temp = TempDir::in_dir(&std::env::temp_dir());
        let error = with_lease::<()>(temp.open(), LeaseKind::Read, |_| panic!("lease granted")).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::Unsupported);
        assert!(error.to_string().contains("lease check unavailable"));
    }

    #[test]
    fn child_lease_break_is_handled_and_guard_releases() {
        let temp = TempDir::in_dir(&std::env::temp_dir());
        let dir = temp.open();
        let path = temp.0.join("save");
        fs::write(&path, b"old").unwrap();
        let open = || open_regular(dir.as_fd(), Path::new("save")).unwrap();
        let signals = BREAKS.load(Ordering::Relaxed);
        retry_lease(|| {
            with_lease(open(), LeaseKind::Write, |file| {
                let status = Command::new("dd")
                    .arg(format!("if={}", path.display()))
                    .args(["iflag=nonblock", "count=0", "status=none"])
                    .stderr(Stdio::null())
                    .status()
                    .unwrap();
                assert_eq!(status.code(), Some(1));
                assert_ne!(current_lease(file).unwrap(), libc::F_WRLCK);
                Ok(())
            })
        })
        .unwrap();
        let limit = Instant::now() + Duration::from_secs(2);
        while BREAKS.load(Ordering::Relaxed) == signals {
            assert!(Instant::now() < limit, "lease break signal not delivered");
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(fs::read(&path).unwrap(), b"old");
        retry_lease(|| with_lease(open(), LeaseKind::Write, |_| Ok(()))).unwrap();
    }

    #[test]
    fn unlink_rechecks_name_and_refuses_hard_links() {
        let temp = TempDir::in_dir(&std::env::temp_dir());
        let dir = temp.open();
        let path = temp.0.join("save");
        let original = temp.0.join("orig");
        fs::write(&path, b"old").unwrap();
        let open = || open_regular(dir.as_fd(), Path::new("save")).unwrap();
        let verified = open();
        fs::rename(&path, &original).unwrap();
        fs::write(&path, b"new").unwrap();
        let before = verified.metadata().unwrap();
        assert!(unlink_file(dir.as_fd(), OsStr::new("save"), verified, &before).is_err());
        assert_eq!(fs::read(&path).unwrap(), b"new");
        assert_eq!(fs::read(&original).unwrap(), b"old");

        let link = temp.0.join("link");
        fs::hard_link(&path, &link).unwrap();
        let unlink = || {
            let verified = open();
            let before = verified.metadata().unwrap();
            unlink_file(dir.as_fd(), OsStr::new("save"), verified, &before)
        };
        assert!(unlink().is_err());
        fs::remove_file(&link).unwrap();
        retry_lease(unlink).unwrap();
        assert!(!path.exists());
    }

    #[test]
    fn unlink_refuses_same_inode_rewritten_after_verification() {
        let temp = TempDir::in_dir(&std::env::temp_dir());
        let dir = temp.open();
        let path = temp.0.join("save");
        fs::write(&path, b"old").unwrap();
        let mut verified = open_regular(dir.as_fd(), Path::new("save")).unwrap();
        verified.set_modified(std::time::SystemTime::UNIX_EPOCH).unwrap();
        let before = verified.metadata().unwrap();
        let mut bytes = Vec::new();
        std::io::Read::read_to_end(&mut verified, &mut bytes).unwrap();
        assert_eq!(bytes, b"old");
        let status = Command::new("sh")
            .args(["-ec", "printf new > \"$1\"", "sh"])
            .arg(&path)
            .status()
            .unwrap();
        assert!(status.success());
        let current = verified.metadata().unwrap();
        assert_eq!(
            (current.dev(), current.ino(), current.size()),
            (before.dev(), before.ino(), before.size())
        );
        let error = unlink_file(dir.as_fd(), OsStr::new("save"), verified, &before).unwrap_err();
        assert_eq!(error.to_string(), "leased file changed since verification");
        assert_eq!(fs::read(path).unwrap(), b"new");
    }
}
