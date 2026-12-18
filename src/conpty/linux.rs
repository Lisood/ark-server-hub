//! SteamCMD's Linux pseudo terminal. Games start through the Proton runner.
#[cfg(not(target_os = "linux"))]
use std::io;
#[cfg(not(target_os = "linux"))]
use std::path::Path;

#[cfg(not(target_os = "linux"))]
fn not_yet(what: &str) -> io::Error {
    io::Error::new(io::ErrorKind::Unsupported, format!("{what} isn't available on Linux yet"))
}

#[cfg(not(target_os = "linux"))]
pub(crate) fn spawn(_command: &str, _folder: &Path, _show: u16) -> io::Result<crate::process::Process> {
    Err(not_yet("Starting a server"))
}

#[cfg(not(target_os = "linux"))]
pub fn run(
    _program: &Path,
    _args: &[String],
    _folder: &Path,
    _cancel: &std::sync::atomic::AtomicBool,
    _stuck: impl FnMut(u64, bool) -> bool,
    _output: impl FnMut(&[u8]),
) -> io::Result<u32> {
    Err(not_yet("Running SteamCMD"))
}

#[cfg(target_os = "linux")]
pub use steam_pty::run;
#[cfg(target_os = "linux")]
pub(crate) use steam_pty::{steamcmd_lock, SteamcmdLock};

#[cfg(target_os = "linux")]
mod steam_pty {
    use crate::linux::process::{all_pids, LiveProcess};
    use std::collections::HashMap;
    use std::fs::{self, File, OpenOptions};
    use std::io::{self, Read, Write};
    use std::os::fd::{AsRawFd, FromRawFd};
    use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
    use std::os::unix::process::CommandExt;
    use std::path::{Path, PathBuf};
    use std::process::{Child, Command, Stdio};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::{Duration, Instant};

    const POLL: Duration = Duration::from_millis(200);
    const END_WAIT: Duration = Duration::from_secs(30);
    const LOCK: &str = ".arkhub-steamcmd.lock";
    const RECEIPT: &str = ".arkhub-steamcmd.session";

    fn private_file() -> OpenOptions {
        let mut options = OpenOptions::new();
        options
            .write(true)
            .create(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
        options
    }

    /// A manual SteamCMD run can take this same lock with flock(1).
    pub(crate) fn steamcmd_lock(folder: &Path) -> io::Result<File> {
        let lock = private_file().open(folder.join(LOCK))?;
        if !lock.metadata()?.is_file() {
            return Err(io::Error::other("The SteamCMD lock must be a regular file."));
        }
        // A process another thread spawns holds a copy of a lock just let go until its exec closes it,
        // which takes milliseconds; a real holder keeps it for a whole SteamCMD job.
        let until = Instant::now() + Duration::from_millis(500);
        // SAFETY: the descriptor is open and Rust opens files close-on-exec.
        while unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == -1 {
            let error = io::Error::last_os_error();
            if error.kind() == io::ErrorKind::WouldBlock && Instant::now() < until {
                std::thread::sleep(Duration::from_millis(10));
                continue;
            }
            return Err(io::Error::new(
                error.kind(),
                format!(
                    "Could not lock SteamCMD at {}: {error}. Close the other SteamCMD job and try again.",
                    folder.display()
                ),
            ));
        }
        Ok(lock)
    }

    fn session_id(pid: libc::pid_t) -> libc::pid_t {
        // SAFETY: getsid only looks up the numeric PID.
        unsafe { libc::getsid(pid) }
    }

    fn members(sid: libc::pid_t) -> io::Result<Vec<LiveProcess>> {
        let mut members = Vec::new();
        for pid in all_pids()?.into_iter().filter(|&pid| session_id(pid) == sid) {
            if let Some(process) = LiveProcess::open(pid)? {
                if session_id(pid) == sid && process.alive() {
                    members.push(process);
                }
            }
        }
        Ok(members)
    }

    fn boot_id() -> io::Result<String> {
        fs::read_to_string("/proc/sys/kernel/random/boot_id")
    }

    fn clear_leftovers(folder: &Path, boot: &str) -> io::Result<()> {
        let path = folder.join(RECEIPT);
        let mut record = Vec::new();
        match crate::ini::open_regular(&path) {
            Ok(file) => {
                file.take(128).read_to_end(&mut record)?;
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(error),
        }
        let sid = record
            .strip_prefix(boot.as_bytes())
            .and_then(|bytes| bytes.try_into().ok())
            .map(i32::from_ne_bytes);
        if let Some(sid) = sid.filter(|&sid| sid > 0 && sid != session_id(0)) {
            let deadline = Instant::now() + END_WAIT;
            loop {
                let mut pending = false;
                for process in members(sid)? {
                    match process.link("exe") {
                        Ok(Some(exe)) if exe.starts_with(folder) => {
                            pending |= process.signal(libc::SIGKILL)?;
                        }
                        Ok(_) => {}
                        Err(error) if matches!(error.kind(), io::ErrorKind::PermissionDenied | io::ErrorKind::NotFound) => {}
                        Err(error) => return Err(error),
                    }
                }
                if !pending {
                    break;
                }
                if Instant::now() >= deadline {
                    return Err(io::Error::new(io::ErrorKind::TimedOut, "SteamCMD's previous session did not stop"));
                }
                std::thread::sleep(POLL);
            }
        }
        fs::remove_file(path)
    }

    fn pty() -> io::Result<(File, File)> {
        let (mut master, mut slave) = (-1, -1);
        let size = libc::winsize {
            ws_row: 50,
            ws_col: 240,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        // SAFETY: openpty writes two descriptors and reads the window size. Null requests defaults.
        unsafe {
            if libc::openpty(&mut master, &mut slave, std::ptr::null_mut(), std::ptr::null(), &size) == -1 {
                return Err(io::Error::last_os_error());
            }
            let files = (File::from_raw_fd(master), File::from_raw_fd(slave));
            if libc::fcntl(master, libc::F_SETFD, libc::FD_CLOEXEC) == -1
                || libc::fcntl(slave, libc::F_SETFD, libc::FD_CLOEXEC) == -1
                || libc::fcntl(master, libc::F_SETFL, libc::O_NONBLOCK) == -1
            {
                return Err(io::Error::last_os_error());
            }
            Ok(files)
        }
    }

    /// A SteamCMD turn that can include work on the depot before and after the child runs.
    pub(crate) struct SteamcmdLock {
        folder: PathBuf,
        boot: String,
        _lock: File,
    }

    impl SteamcmdLock {
        pub(crate) fn acquire(folder: &Path) -> io::Result<Self> {
            let folder = folder.canonicalize()?;
            let lock = steamcmd_lock(&folder)?;
            let boot = boot_id()?;
            clear_leftovers(&folder, &boot)?;
            Ok(Self { folder, boot, _lock: lock })
        }

        pub(crate) fn run(
            &self,
            program: &Path,
            args: &[String],
            cancel: &AtomicBool,
            stuck: impl FnMut(u64, bool) -> bool,
            output: impl FnMut(&[u8]),
        ) -> io::Result<u32> {
            run_locked(program, args, self, cancel, stuck, output)
        }
    }

    /// Runs SteamCMD and any processes left in its session, with the same callback contract as Windows.
    pub fn run(
        program: &Path,
        args: &[String],
        folder: &Path,
        cancel: &AtomicBool,
        stuck: impl FnMut(u64, bool) -> bool,
        output: impl FnMut(&[u8]),
    ) -> io::Result<u32> {
        if cancel.load(Ordering::Relaxed) {
            return Err(io::Error::new(io::ErrorKind::Interrupted, "cancelled"));
        }
        SteamcmdLock::acquire(folder)?.run(program, args, cancel, stuck, output)
    }

    fn run_locked(
        program: &Path,
        args: &[String],
        locked: &SteamcmdLock,
        cancel: &AtomicBool,
        mut stuck: impl FnMut(u64, bool) -> bool,
        mut output: impl FnMut(&[u8]),
    ) -> io::Result<u32> {
        if cancel.load(Ordering::Relaxed) {
            return Err(io::Error::new(io::ErrorKind::Interrupted, "cancelled"));
        }
        let program = std::path::absolute(program)?;
        let folder = &locked.folder;
        let boot = &locked.boot;
        let home = folder.join("home");
        match fs::DirBuilder::new().mode(0o700).create(&home) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error),
        }
        let directory = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
            .open(&home)?;
        directory.set_permissions(fs::Permissions::from_mode(0o700))?;
        let (mut master, slave) = pty()?;
        let record_path = folder.join(RECEIPT);
        // The previous session was cleared under the lock. Never truncate a replacement.
        let mut record = private_file().create_new(true).open(&record_path)?;
        struct ReceiptGuard<'a> {
            path: &'a Path,
            armed: bool,
        }
        impl Drop for ReceiptGuard<'_> {
            fn drop(&mut self) {
                if self.armed {
                    let _ = fs::remove_file(self.path);
                }
            }
        }
        let mut receipt = ReceiptGuard {
            path: &record_path,
            armed: true,
        };
        record.write_all(boot.as_bytes())?;
        let mut command = Command::new(program);
        command
            .args(args)
            .current_dir(folder)
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("HOME", home)
            .env("LANG", "C.UTF-8")
            .env("TZ", std::env::var_os("TZ").unwrap_or_else(|| "UTC".into()))
            .stdin(Stdio::from(slave.try_clone()?))
            .stdout(Stdio::from(slave.try_clone()?))
            .stderr(Stdio::from(slave));
        // SAFETY: the child uses only async-signal-safe syscalls before exec. The receipt is written
        // before SteamCMD can fork, including if the Hub dies just as spawn returns.
        unsafe {
            command.pre_exec(move || {
                let sid = libc::setsid();
                if sid == -1 || libc::ioctl(libc::STDIN_FILENO, libc::TIOCSCTTY, 0) == -1 {
                    return Err(io::Error::last_os_error());
                }
                let bytes = sid.to_ne_bytes();
                let written = libc::write(record.as_raw_fd(), bytes.as_ptr().cast(), bytes.len());
                if written != bytes.len() as isize {
                    return Err(if written < 0 {
                        io::Error::last_os_error()
                    } else {
                        io::ErrorKind::WriteZero.into()
                    });
                }
                Ok(())
            });
        }
        let child = command.spawn()?;
        receipt.armed = false;
        drop(receipt);
        drop(command);
        let mut session = Session {
            sid: child.id() as libc::pid_t,
            child,
            record_path,
            finished: false,
        };
        let code = session.watch(&mut master, cancel, &mut stuck, &mut output)?;
        session.finished = true;
        fs::remove_file(&session.record_path)?;
        Ok(code)
    }

    struct Session {
        sid: libc::pid_t,
        child: Child,
        record_path: PathBuf,
        finished: bool,
    }

    impl Session {
        fn watch(
            &mut self,
            master: &mut File,
            cancel: &AtomicBool,
            stuck: &mut impl FnMut(u64, bool) -> bool,
            output: &mut impl FnMut(&[u8]),
        ) -> io::Result<u32> {
            let mut io_by_process = HashMap::new();
            let mut moved = 0_u64;
            let mut stopping = None;
            loop {
                read_output(master, output)?;
                let status = self.child.try_wait()?;
                let processes = members(self.sid)?;
                if let Some(status) = status.filter(|_| processes.is_empty()) {
                    while read_output(master, output)? {}
                    return Ok(status.code().unwrap_or(1) as u32);
                }
                if stopping.is_none() {
                    for process in &processes {
                        if let Ok(Some(bytes)) = process.read("io") {
                            let bytes = transferred(&bytes);
                            let previous = io_by_process.entry((process.pid(), process.start_time())).or_insert(0);
                            moved = moved.saturating_add(bytes.saturating_sub(*previous));
                            *previous = bytes.max(*previous);
                        }
                    }
                    if cancel.load(Ordering::Relaxed) || stuck(moved, status.is_some()) {
                        stopping = Some(Instant::now());
                    }
                }
                if let Some(at) = stopping {
                    for process in processes {
                        process.signal(libc::SIGKILL)?;
                    }
                    if at.elapsed() >= END_WAIT {
                        return Err(io::Error::new(io::ErrorKind::TimedOut, "SteamCMD's session did not stop"));
                    }
                }
                std::thread::sleep(POLL);
            }
        }
    }

    impl Drop for Session {
        fn drop(&mut self) {
            if !self.finished {
                for process in members(self.sid).unwrap_or_default() {
                    let _ = process.signal(libc::SIGKILL);
                }
                let deadline = Instant::now() + Duration::from_millis(200);
                let mut reaped = false;
                loop {
                    match self.child.try_wait() {
                        Ok(Some(_)) | Err(_) => {
                            reaped = true;
                            break;
                        }
                        Ok(None) if Instant::now() >= deadline => break,
                        Ok(None) => std::thread::sleep(Duration::from_millis(10)),
                    }
                }
                if reaped && members(self.sid).is_ok_and(|list| list.is_empty()) {
                    let _ = fs::remove_file(&self.record_path);
                }
            }
        }
    }

    fn transferred(bytes: &[u8]) -> u64 {
        // Include cached reads and writes as the Windows job object's transfer counters do.
        bytes
            .split(|&byte| byte == b'\n')
            .filter_map(|line| line.strip_prefix(b"rchar: ").or_else(|| line.strip_prefix(b"wchar: ")))
            .filter_map(|value| std::str::from_utf8(value).ok()?.parse::<u64>().ok())
            .fold(0, u64::saturating_add)
    }

    fn read_output(master: &mut File, output: &mut impl FnMut(&[u8])) -> io::Result<bool> {
        let mut bytes = [0; 8192];
        // Bound each batch so a chatty child can't starve the cancellation check.
        for _ in 0..32 {
            match master.read(&mut bytes) {
                Ok(0) => return Ok(false),
                Ok(read) => output(&bytes[..read]),
                Err(error) if error.raw_os_error() == Some(libc::EIO) => return Ok(false),
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => return Ok(false),
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) => return Err(error),
            }
        }
        Ok(true)
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn steamcmd_rejects_special_files_and_preserves_replaced_receipts() {
            let root = crate::paths::TestDir::new("steamcmd-special-files");
            fs::create_dir_all(&*root).unwrap();
            for file in [LOCK, RECEIPT] {
                let path = root.join(file);
                assert!(Command::new("mkfifo").arg(&path).status().unwrap().success());
                assert!(SteamcmdLock::acquire(&root).is_err());
                fs::remove_file(path).unwrap();
            }
            let locked = SteamcmdLock::acquire(&root).unwrap();
            let receipt = root.join(RECEIPT);
            fs::write(&receipt, b"replacement").unwrap();
            assert!(locked
                .run(Path::new("/bin/true"), &[], &AtomicBool::new(false), |_, _| false, |_| {})
                .is_err());
            assert_eq!(fs::read(&receipt).unwrap(), b"replacement");
        }

        #[test]
        fn p5_pty_only_ends_leftovers_from_the_recorded_steamcmd_folder() {
            let root = crate::paths::TestDir::new("p5-leftovers");
            fs::create_dir_all(&*root).unwrap();
            let exe = root.join("steamcmd");
            fs::copy("/usr/bin/python3", &exe).unwrap();
            let wait = ["-IS", "-c", "import time; time.sleep(60)"];
            let mut command = Command::new(&exe);
            command.args(wait);
            // SAFETY: setsid has no arguments, allocations or shared state in the child.
            unsafe {
                command.pre_exec(|| {
                    if libc::setsid() == -1 {
                        Err(io::Error::last_os_error())
                    } else {
                        Ok(())
                    }
                });
            }
            // A test forking meanwhile can hold the fresh copy open for writing until it execs.
            let spawn = |command: &mut Command| loop {
                match command.spawn() {
                    Err(error) if error.kind() == io::ErrorKind::ExecutableFileBusy => std::thread::sleep(POLL / 20),
                    result => break result.unwrap(),
                }
            };
            let mut previous = spawn(&mut command);
            let mut unrelated = spawn(Command::new(&exe).args(wait));
            let mut receipt = boot_id().unwrap().into_bytes();
            receipt.extend_from_slice(&(previous.id() as libc::pid_t).to_ne_bytes());
            fs::write(root.join(RECEIPT), receipt).unwrap();
            let result = run(Path::new("/bin/true"), &[], &root, &AtomicBool::new(false), |_, _| false, |_| {});
            let stopped = previous.try_wait().unwrap().is_some();
            let untouched = unrelated.try_wait().unwrap().is_none();
            let _ = previous.kill();
            let _ = unrelated.kill();
            previous.wait().unwrap();
            unrelated.wait().unwrap();
            assert_eq!(result.unwrap(), 0);
            assert!(stopped && untouched);
            assert!(!root.join(RECEIPT).exists());
        }

        #[test]
        fn p5_pty_fails_clearly_if_the_manual_lock_is_held() {
            let root = crate::paths::TestDir::new("p5-locked");
            fs::create_dir_all(&*root).unwrap();
            let lock = steamcmd_lock(&root).unwrap();
            let error = run(Path::new("/bin/true"), &[], &root, &AtomicBool::new(false), |_, _| false, |_| {}).unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::WouldBlock);
            assert!(error.to_string().contains("Could not lock SteamCMD"));
            drop(lock);
            assert!(steamcmd_lock(&root).is_ok());

            // A failed spawn on a held SteamcmdLock must remove the receipt so a retry on the same lock succeeds.
            let locked = SteamcmdLock::acquire(&root).unwrap();
            let err = locked
                .run(
                    Path::new("/nonexistent-steamcmd-binary"),
                    &[],
                    &AtomicBool::new(false),
                    |_, _| false,
                    |_| {},
                )
                .unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::NotFound);
            assert!(!root.join(RECEIPT).exists());
            let code = locked
                .run(Path::new("/bin/true"), &[], &AtomicBool::new(false), |_, _| false, |_| {})
                .unwrap();
            assert_eq!(code, 0);
            assert!(!root.join(RECEIPT).exists());
        }

        /// A child forked while the lock was held keeps a copy until its exec closes it. The next job
        /// must wait out that moment instead of failing.
        #[test]
        fn p5_a_lock_held_only_by_a_starting_child_is_waited_for() {
            let root = crate::paths::TestDir::new("p5-lock-copy");
            fs::create_dir_all(&*root).unwrap();
            let lock = steamcmd_lock(&root).unwrap();
            // The copy stands in for the descriptor a forking thread's child holds until its exec.
            let mut child = Command::new("sleep")
                .arg("0.2")
                .stdin(Stdio::from(lock.try_clone().unwrap()))
                .spawn()
                .unwrap();
            drop(lock);
            assert!(steamcmd_lock(&root).is_ok(), "taken once the child let its copy go");
            child.wait().unwrap();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(target_os = "linux")]
    use std::sync::atomic::{AtomicBool, Ordering};

    #[cfg(target_os = "linux")]
    #[test]
    fn p5_pty_reports_io_and_cancels_the_session() {
        let root = crate::paths::TestDir::new("p5-pty");
        std::fs::create_dir_all(&*root).unwrap();
        let cancel = AtomicBool::new(false);
        let mut bytes = Vec::new();
        let mut most = 0;
        let mut exited_with_child = false;
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let code = run(
            std::path::Path::new("/bin/sh"),
            &["-c".into(), "test -t 0 && test -t 1 && test -t 2 && echo tty; (trap '' HUP; touch ready; sleep 1; dd if=/dev/zero of=written bs=1M count=2 2>/dev/null; exec sleep 60) & echo $! > child; while test ! -f ready; do sleep 0.01; done; exit 7".into()],
            &root,
            &cancel,
            |moved, exited| {
                most = most.max(moved);
                exited_with_child |= exited;
                if (exited && moved >= 2 * 1024 * 1024) || std::time::Instant::now() >= deadline {
                    cancel.store(true, Ordering::Relaxed);
                }
                false
            },
            |chunk| bytes.extend_from_slice(chunk),
        ).unwrap();
        assert_eq!(code, 7);
        assert!(String::from_utf8_lossy(&bytes).contains("tty"));
        assert!(exited_with_child && most >= 2 * 1024 * 1024, "moved {most}");
        let pid = std::fs::read_to_string(root.join("child")).unwrap().trim().parse().unwrap();
        assert!(crate::linux::process::LiveProcess::open(pid).unwrap().is_none());
    }
}
