//! Foreground host. The platform handlers request a stop and the main thread closes the host.
use super::Host;
use std::ffi::OsString;
use std::sync::atomic::{AtomicBool, Ordering};
#[cfg(target_os = "linux")]
use std::sync::Arc;
use std::time::Duration;

/// What the host loop tells a service manager: nothing, except on Linux under systemd.
#[derive(Default)]
struct Lifecycle {
    #[cfg(target_os = "linux")]
    systemd: Option<Arc<super::systemd::Systemd>>,
}

impl Lifecycle {
    fn turn(&self) {
        #[cfg(target_os = "linux")]
        if let Some(systemd) = &self.systemd {
            systemd.host_beat();
        }
    }

    fn stopping(&self) {
        #[cfg(target_os = "linux")]
        if let Some(systemd) = &self.systemd {
            systemd.stopping();
        }
    }

    fn done(&self) {
        #[cfg(target_os = "linux")]
        if let Some(systemd) = &self.systemd {
            systemd.done();
        }
    }
}

/// How long readiness waits for the web listener's first attempt to open, which may make a certificate.
#[cfg(target_os = "linux")]
const LISTENER_WAIT: Duration = Duration::from_secs(60);

/// Tells systemd the Hub is ready once adoption is done (the caller's `build_with` returned) and the
/// socket (served by the caller) and the TLS listener have made their first attempt.
#[cfg(all(target_os = "linux", feature = "headless"))]
fn announce_ready(
    systemd: &super::systemd::Systemd,
    engine: &Arc<crate::engine::Engine>,
    listeners: Option<std::sync::mpsc::Receiver<()>>,
) {
    announce_ready_with(systemd, engine, listeners, &stop::REQUESTED, LISTENER_WAIT);
}

#[cfg(target_os = "linux")]
fn announce_ready_with(
    systemd: &super::systemd::Systemd,
    engine: &Arc<crate::engine::Engine>,
    listeners: Option<std::sync::mpsc::Receiver<()>>,
    stop: &AtomicBool,
    wait: Duration,
) {
    if let Some(listeners) = listeners {
        let deadline = std::time::Instant::now() + wait;
        loop {
            if stop.load(Ordering::Relaxed) {
                return;
            }
            let remaining = deadline.saturating_duration_since(std::time::Instant::now());
            if remaining.is_zero() {
                crate::engine::write_app_log(
                    "app",
                    "The web listener was still opening after a minute; reporting ready without it.",
                );
                break;
            }
            match listeners.recv_timeout(remaining.min(Duration::from_millis(100))) {
                Ok(()) | Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
            }
        }
    }
    if !stop.load(Ordering::Relaxed) {
        systemd.ready(engine);
    }
}

fn check_arguments(args: &[OsString]) -> Result<(), String> {
    match args {
        [] => Ok(()),
        [flag, dir] if flag == "--data-root" && !dir.is_empty() && !dir.to_string_lossy().starts_with("--") => Ok(()),
        [flag, ..] if flag == "--data-root" => Err("Expected --data-root followed by one directory.".into()),
        [flag, ..] => Err(format!("Unknown argument {flag:?}. Use --data-root DIR or --version.")),
    }
}

#[cfg(feature = "headless")]
pub fn run(mut args: Vec<OsString>) -> u8 {
    use crate::{config, roots};

    if let Err(error) = check_arguments(&args) {
        eprintln!("Ark Server Hub daemon: {error}");
        return 2;
    }
    #[cfg(target_os = "linux")]
    let systemd = {
        crate::linux::sealer::set_private_umask();
        if let Err(error) = crate::linux::sealer::refuse_root("hubd") {
            eprintln!("Ark Server Hub daemon: {error}");
            return 67;
        }
        if let Err(error) = crate::linux::sealer::protect_daemon_memory() {
            eprintln!("Ark Server Hub daemon couldn't disable core dumps and tracing: {error}");
            return 67;
        }
        // Before any thread starts, as this clears the notify variables from the environment.
        match super::systemd::Systemd::from_env() {
            Ok(systemd) => systemd,
            Err(error) => {
                eprintln!("Ark Server Hub daemon couldn't use systemd's notify socket: {error}");
                return 1;
            }
        }
    };
    if let Err(error) = stop::install() {
        eprintln!("Ark Server Hub daemon couldn't listen for shutdown: {error}");
        return 1;
    }
    if let Err(error) = roots::init_daemon(&mut args) {
        eprintln!("Ark Server Hub daemon: {error}");
        return 67;
    }
    #[cfg(windows)]
    {
        if let Err(error) = roots::check_daemon_dirs() {
            eprintln!("Ark Server Hub daemon: {error}");
            return 67;
        }
        if let Err((code, error)) = hold_host_lock() {
            eprintln!("Ark Server Hub daemon: {error}");
            return code;
        }
    }
    #[cfg(target_os = "linux")]
    let _lock = match prepare_state() {
        Ok(lock) => lock,
        Err((code, error)) => {
            eprintln!("Ark Server Hub daemon: {error}");
            return code;
        }
    };
    #[cfg(target_os = "linux")]
    let (socket_path, socket) = {
        let path = crate::state_dirs::socket_path();
        // Linux creates pathname sockets with mode 0777 minus umask. Do this before
        // starting threads so the socket starts at 0600 and only then becomes 0660.
        // SAFETY: umask has no pointer arguments.
        unsafe { libc::umask(0o177) };
        let bound = crate::ipc::Socket::bind(&path);
        crate::linux::sealer::set_private_umask();
        match bound {
            Ok(socket) => (path, socket),
            Err(error) => {
                eprintln!("Ark Server Hub daemon couldn't bind {}: {error}", path.display());
                return 67;
            }
        }
    };
    let previous = std::panic::take_hook();
    std::panic::set_hook(super::panic_hook(
        std::thread::current().id(),
        ("daemon::run", run as *const () as usize),
        |_, _| {},
        previous,
        crate::notices::BACKGROUND_FAILURES.clone(),
    ));
    crate::engine::echo_app_log();
    // SIGTERM during adoption stops it between servers, rather than after the last one.
    #[cfg(target_os = "linux")]
    let adoption = Arc::new(crate::supervise::Adoption::until(&stop::REQUESTED));
    #[cfg(target_os = "linux")]
    systemd.start(adoption.clone());
    #[cfg(not(target_os = "linux"))]
    let adoption = crate::supervise::Adoption::default();
    let (host, _listeners) = super::build_with(config::Config::load(), super::Mode::Foreground, &adoption);
    if adoption.cancelled() {
        crate::engine::write_app_log(
            "app",
            "Ark Server Hub daemon was told to stop while reconnecting to running servers. Servers not yet reached keep running, and the settings were left as they were.",
        );
        #[cfg(target_os = "linux")]
        {
            systemd.stopping();
            systemd.done();
        }
        super::flush_log_within(super::LOG_FLUSH);
        return 0;
    }
    #[cfg(target_os = "linux")]
    let server = match socket.serve(host.engine.clone()) {
        Ok(server) => server,
        Err(error) => {
            eprintln!("Ark Server Hub daemon couldn't serve {}: {error}", socket_path.display());
            return 67;
        }
    };
    #[cfg(target_os = "linux")]
    announce_ready(&systemd, &host.engine, _listeners);
    // First run and every start after say whether the sealing key has a verified recovery copy.
    #[cfg(target_os = "linux")]
    if let Some(advice) = crate::state_dirs::recovery_advice(&config::data_dir()) {
        crate::engine::write_app_log_as(crate::engine::LogLevel::Warning, "app", &advice);
        host.engine.notify(None, crate::notices::Tone::Info, &advice);
    }
    let stop_accepting = || {
        #[cfg(target_os = "linux")]
        drop(server);
    };
    let lifecycle = Lifecycle {
        #[cfg(target_os = "linux")]
        systemd: Some(systemd),
    };
    // Ctrl-C and SIGTERM get the desktop's full wait. A console close that Windows ends after five
    // seconds cuts the wait short, and the settings file is replaced atomically, so it is never torn.
    run_until_stopped(host, &stop::REQUESTED, super::CLOSE_WRITE, stop_accepting, &lifecycle);
    0
}

/// The desktop's own single-instance lock, so the daemon never runs beside an open desktop.
#[cfg(all(feature = "headless", windows))]
fn hold_host_lock() -> Result<(), (u8, String)> {
    if crate::process::first_instance() {
        Ok(())
    } else {
        Err((64, "Ark Server Hub is already running on this PC.".into()))
    }
}

/// `<state>/hub.lock`, held for the daemon's life (LINUX_RELEASE_PLAN.md "Ownership and shutdown").
#[cfg(all(feature = "headless", target_os = "linux"))]
fn prepare_state() -> Result<std::fs::File, (u8, String)> {
    use std::fs;
    use std::io::ErrorKind;
    use std::os::unix::fs::MetadataExt;

    // Strip trailing slashes and dots so symlink_metadata examines the directory entry itself.
    let dir: std::path::PathBuf = crate::config::data_dir().components().collect();
    let metadata = fs::symlink_metadata(&dir)
        .or_else(|error| {
            if error.kind() != ErrorKind::NotFound {
                return Err(error);
            }
            fs::create_dir_all(&dir)?;
            fs::symlink_metadata(&dir)
        })
        .map_err(|error| (67, format!("Couldn't use data folder {}: {error}", dir.display())))?;
    // SAFETY: geteuid has no pointer arguments.
    if !metadata.is_dir() || metadata.uid() != unsafe { libc::geteuid() } || metadata.mode() & 0o022 != 0 {
        return Err((
            67,
            format!(
                "The data folder {} must be a directory owned by the daemon and writable only by its owner.",
                dir.display()
            ),
        ));
    }
    let path = dir.join("hub.lock");
    let existing = lock_file(&path, false)?;
    crate::host::api::preflight(&dir)?;
    let mut lock = match existing {
        Some(file) => file,
        None => {
            // A first start must validate existing data before creating the lock file.
            let file = lock_file(&path, true)?.expect("create or open host lock");
            crate::host::api::preflight(&dir)?;
            file
        }
    };
    crate::roots::check_daemon_dirs().map_err(|error| (67, error))?;
    record_holder(&mut lock);
    // The lock proves no other daemon is staging here, so whatever a crash left goes now.
    crate::config::sweep_stage_leftovers(std::time::Duration::ZERO);
    Ok(lock)
}

/// Takes an exclusive flock without writing the contents.
#[cfg(all(target_os = "linux", any(feature = "headless", test)))]
fn lock_file(path: &std::path::Path, create: bool) -> Result<Option<std::fs::File>, (u8, String)> {
    use std::io::Read;
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::OpenOptionsExt;
    // std opens with O_CLOEXEC, so SteamCMD, the runner and helpers never inherit the lock.
    let file = match std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(create)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
    {
        Ok(file) => file,
        Err(error) if !create && error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err((67, format!("Couldn't open {}: {error}", path.display()))),
    };
    if !file.metadata().is_ok_and(|meta| meta.is_file()) {
        return Err((67, format!("{} is not a regular lock file.", path.display())));
    }
    // SAFETY: the descriptor belongs to `file`, which outlives this call.
    if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        let error = std::io::Error::last_os_error();
        if error.raw_os_error() == Some(libc::EWOULDBLOCK) {
            let mut holder = String::new();
            let _ = file.take(64).read_to_string(&mut holder);
            return Err((64, format!("Another daemon (pid {}) holds {}.", holder.trim(), path.display())));
        }
        return Err((
            67,
            format!(
                "{} can't be locked, and a folder without working locks is refused: {error}",
                path.display()
            ),
        ));
    }
    Ok(Some(file))
}

#[cfg(all(target_os = "linux", any(feature = "headless", test)))]
fn record_holder(file: &mut std::fs::File) {
    use std::io::{Seek, Write};
    let _ = file
        .set_len(0)
        .and_then(|()| file.rewind())
        .and_then(|()| writeln!(file, "{}", std::process::id()));
}

fn run_until_stopped(host: Host, stop: &AtomicBool, write_time: Duration, stop_accepting: impl FnOnce(), lifecycle: &Lifecycle) {
    run_until_stopped_with(
        host,
        stop,
        super::ShutdownBounds::with_limit(write_time),
        Duration::from_millis(50),
        stop_accepting,
        lifecycle,
    );
}

/// Serves until a stop, then stops accepting socket requests, waits for those being answered, and
/// only then saves for the last time, so no request completes after the final save.
fn run_until_stopped_with(
    host: Host,
    stop: &AtomicBool,
    bounds: super::ShutdownBounds,
    poll_interval: Duration,
    stop_accepting: impl FnOnce(),
    lifecycle: &Lifecycle,
) {
    use crate::engine::write_app_log;
    let Host {
        engine,
        report,
        notices_ready,
        exit,
    } = host;
    if let Some(problem) = report.recovery.as_deref().or(report.load_problem.as_deref()) {
        // Config::load already logs ordinary load problems. A notice restored from disk can
        // suppress a repeat, so keep the startup log independent of the notice.
        if report.recovery.is_some() || report.lost_secrets {
            crate::engine::write_app_log_as(crate::engine::LogLevel::Error, "app", problem);
        }
        engine.notify_unlogged(None, crate::notices::Tone::Bad, problem);
    }
    write_app_log(
        "app",
        &format!(
            "Ark Server Hub daemon {} ({}) is ready.",
            env!("CARGO_PKG_VERSION"),
            env!("HUB_GIT_HASH")
        ),
    );
    while !stop.load(Ordering::Relaxed) {
        if exit.poll_now(false) == super::ExitPoll::ReadyToExit {
            write_app_log("app", "All servers and file tasks have finished; Ark Server Hub daemon is exiting.");
            break;
        }
        lifecycle.turn();
        std::thread::sleep(poll_interval);
    }
    lifecycle.stopping();
    write_app_log("app", "Ark Server Hub daemon is stopping.");
    stop_accepting();
    let _ = super::shutdown_with_bounds(&engine, notices_ready, bounds);
    lifecycle.done();
}

#[cfg(feature = "headless")]
mod stop {
    use super::{AtomicBool, Ordering};
    use std::io;

    pub(super) static REQUESTED: AtomicBool = AtomicBool::new(false);

    #[cfg(target_os = "linux")]
    pub(super) fn install() -> io::Result<()> {
        const SIGINT: std::ffi::c_int = 2;
        const SIGTERM: std::ffi::c_int = 15;
        const SIG_ERR: usize = usize::MAX;

        extern "C" fn request(_signal: std::ffi::c_int) {
            REQUESTED.store(true, Ordering::Relaxed);
        }
        unsafe extern "C" {
            fn signal(number: std::ffi::c_int, handler: extern "C" fn(std::ffi::c_int)) -> usize;
        }
        for number in [SIGINT, SIGTERM] {
            // SAFETY: Both numbers are Linux signals and the handler only sets an atomic flag.
            if unsafe { signal(number, request) } == SIG_ERR {
                return Err(io::Error::last_os_error());
            }
        }
        Ok(())
    }

    #[cfg(windows)]
    pub(super) fn install() -> io::Result<()> {
        const CTRL_C_EVENT: u32 = 0;
        const CTRL_BREAK_EVENT: u32 = 1;
        const CTRL_CLOSE_EVENT: u32 = 2;
        const INFINITE: u32 = u32::MAX;

        extern "system" fn request(event: u32) -> i32 {
            match event {
                CTRL_C_EVENT | CTRL_BREAK_EVENT => REQUESTED.store(true, Ordering::Relaxed),
                CTRL_CLOSE_EVENT => {
                    REQUESTED.store(true, Ordering::Relaxed);
                    // Windows can terminate the process as soon as this callback returns.
                    // Leave it waiting until the main thread finishes cleanup and exits.
                    // SAFETY: Sleep accepts INFINITE and takes no pointers.
                    unsafe { Sleep(INFINITE) };
                }
                _ => return 0,
            }
            1
        }
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn SetConsoleCtrlHandler(handler: extern "system" fn(u32) -> i32, add: i32) -> i32;
            fn Sleep(milliseconds: u32);
        }
        // SAFETY: The callback has the Windows console handler ABI and remains valid for the process lifetime.
        if unsafe { SetConsoleCtrlHandler(request, 1) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{self, Config, Server};
    use crate::engine::{self, FileClaim};
    use crate::paths::TestDir;
    use std::fs;
    use std::sync::{mpsc, Arc};
    use std::time::Instant;

    #[test]
    fn daemon_accepts_only_a_foreground_run_with_an_optional_data_root() {
        let check = |args: &[&str]| check_arguments(&args.iter().map(OsString::from).collect::<Vec<_>>());
        assert!(check(&[]).is_ok());
        assert!(check(&["--data-root", "a root"]).is_ok());
        for malformed in [
            &["--data-root"][..],
            &["--data-root", ""],
            &["--data-root", "--surprise"],
            &["--data-root", "one", "two"],
        ] {
            assert!(check(malformed).unwrap_err().contains("one directory"));
        }
        assert!(check(&["--surprise"]).unwrap_err().contains("Unknown argument \"--surprise\""));
        assert!(check(&["unsolicited"]).is_err());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_second_daemon_on_one_root_is_refused_with_the_holders_pid() {
        let root = TestDir::new("hub-lock");
        fs::create_dir_all(root.as_path()).unwrap();
        let path = root.join("hub.lock");
        let mut held = lock_file(&path, true).unwrap().unwrap();
        record_holder(&mut held);
        // flock belongs to the open file, so a second open in this process conflicts like another daemon.
        let (code, message) = lock_file(&path, false).unwrap_err();
        assert_eq!(code, 64);
        assert!(message.contains(&format!("pid {}", std::process::id())), "{message}");
        drop(held);
        // A process another test spawns meanwhile shares this process's open files from its fork until it
        // execs, when close-on-exec lets them go. Until then it holds the lock it got a copy of, so the lock
        // is waited for, a bounded while, rather than taken once.
        let until = std::time::Instant::now() + std::time::Duration::from_secs(2);
        let retaken = loop {
            match lock_file(&path, false) {
                Ok(Some(file)) => break Some(file),
                Err((64, _)) if std::time::Instant::now() < until => std::thread::sleep(std::time::Duration::from_millis(10)),
                other => break other.unwrap(),
            }
        };
        assert!(retaken.is_some(), "the lock goes with the process, and the file stays");
    }

    #[test]
    fn a_stop_during_adoption_leaves_unreached_servers_alone_and_starts_nothing() {
        let stop: &'static AtomicBool = Box::leak(Box::new(AtomicBool::new(true)));
        let adoption = crate::supervise::Adoption::until(stop);
        let servers: Vec<_> = (0..3)
            .map(|index| Server {
                name: format!("Adopted {index}"),
                endpoint: format!("adopted-{index}"),
                lock_ini: true,
                ..Server::default()
            })
            .collect();
        let started = Instant::now();
        let engine = engine::Engine::new_with(
            Config {
                servers,
                ..Config::default()
            },
            true,
            &adoption,
        );
        assert!(adoption.cancelled());
        assert_eq!(adoption.progress(), (0, 6));
        assert!(started.elapsed() < Duration::from_secs(1));
        std::thread::sleep(Duration::from_millis(1500));
        assert_eq!(
            engine.scheduler_beats.load(Ordering::Relaxed),
            0,
            "no scheduler runs for a closing host"
        );
        assert!(engine
            .live()
            .iter()
            .all(|live| live.process.is_none() && live.state == engine::State::Stopped));
    }

    #[cfg(target_os = "linux")]
    const SYSTEMD_CASE: &str = "HUB_TEST_SYSTEMD_CASE";
    #[cfg(target_os = "linux")]
    const SYSTEMD_TEST: &str = "host_runtime::daemon::tests::systemd_hears_ready_then_a_watchdog_only_live_loops_feed_then_stopping";

    #[cfg(target_os = "linux")]
    #[test]
    fn systemd_hears_ready_then_a_watchdog_only_live_loops_feed_then_stopping() {
        use std::os::unix::net::UnixDatagram;
        if let Ok(notify) = std::env::var(SYSTEMD_CASE) {
            run_systemd_case(&notify);
            return;
        }
        let root = TestDir::new("hub-systemd");
        // A short folder, as sockaddr_un holds about a hundred bytes.
        let notify_dir = std::path::Path::new("/tmp").join(format!("ash-sd-{}", config::new_id()));
        fs::create_dir(&notify_dir).unwrap();
        let path = notify_dir.join("notify");
        let manager = UnixDatagram::bind(&path).unwrap();
        manager.set_read_timeout(Some(Duration::from_millis(100))).unwrap();
        let mut child = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", SYSTEMD_TEST, "--nocapture"])
            .env("ARK_HUB_DATA_ROOT", root.as_path())
            .env("ARK_HUB_TEST_RUN", "1")
            .env(SYSTEMD_CASE, &path)
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let mut messages = Vec::new();
        let mut buffer = [0; 512];
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            match manager.recv(&mut buffer) {
                Ok(read) => messages.push(String::from_utf8_lossy(&buffer[..read]).into_owned()),
                Err(_) if child.try_wait().unwrap().is_some() => break,
                Err(_) => assert!(Instant::now() < deadline, "the case never ended: {messages:?}"),
            }
        }
        let output = child.wait_with_output().unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success() && stdout.contains("1 passed"), "{stdout}\n{stderr}");
        fs::remove_dir_all(&notify_dir).unwrap();

        let at = |wanted: &str| messages.iter().position(|text| text.starts_with(wanted));
        let ready = at("READY=1").unwrap_or_else(|| panic!("{messages:?}"));
        let hold = at("TEST=hold").unwrap();
        let free = at("TEST=free").unwrap();
        let stall = at("TEST=stall").unwrap();
        let resume = at("TEST=resume").unwrap();
        let stopping = at("STOPPING=1").unwrap();
        let pings = |range: std::ops::Range<usize>| messages[range].iter().filter(|text| *text == "WATCHDOG=1").count();
        assert_eq!(pings(0..ready), 0, "{messages:?}");
        assert!(pings(ready..hold) >= 1, "live loops feed the watchdog: {messages:?}");
        // A blind timer would have pinged about five times while the settings lock was held.
        assert!(pings(hold..free) <= 1, "a stuck lock starves the watchdog: {messages:?}");
        assert!(pings(free..stall) >= 1, "pings resume: {messages:?}");
        // With every lock free, a stalled scheduler alone holds the pings back.
        assert!(pings(stall..resume) <= 1, "a stalled scheduler starves the watchdog: {messages:?}");
        assert!(pings(resume..stopping) >= 1, "pings resume: {messages:?}");
        assert!(ready < hold && free < stall && resume < stopping);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn announce_ready_skips_ready_when_stop_is_requested() {
        use crate::linux::notify::Notifier;
        use std::os::unix::net::UnixDatagram;

        let dir = crate::paths::own_dir("daemon-ready-stop");
        let sock_path = dir.join("notify.sock");
        let rx_sock = UnixDatagram::bind(&sock_path).unwrap();
        rx_sock.set_read_timeout(Some(Duration::from_millis(100))).unwrap();
        let systemd = super::super::systemd::Systemd::with(Some(Notifier::to(sock_path.as_os_str()).unwrap()), None);
        let engine = Arc::new(engine::Engine::new(Config::default(), false));
        let (_tx, rx) = mpsc::channel::<()>();
        let stop = AtomicBool::new(true);
        let start = std::time::Instant::now();
        announce_ready_with(&systemd, &engine, Some(rx), &stop, Duration::from_secs(30));
        assert!(start.elapsed() < Duration::from_secs(2), "should return immediately on stop");
        let mut buf = [0u8; 128];
        assert!(rx_sock.recv(&mut buf).is_err(), "READY=1 must not be sent after stop");
    }

    #[cfg(target_os = "linux")]
    fn run_systemd_case(notify: &str) {
        use crate::linux::notify::Notifier;
        let root = config::data_dir();
        fs::create_dir_all(&root).unwrap();
        let interval = Duration::from_secs(3);
        let systemd = super::super::systemd::Systemd::with(Some(Notifier::to(notify.as_ref()).unwrap()), Some(interval));
        let marker = Notifier::to(notify.as_ref()).unwrap();
        let adoption = Arc::new(crate::supervise::Adoption::default());
        systemd.start(adoption.clone());
        engine::echo_app_log();
        let config = Config {
            dynamic_port: 0,
            check_certificates: false,
            ..Config::default()
        };
        let (host, listeners) = super::super::build_with(config, super::super::Mode::Foreground, &adoption);
        // The socket server exists only in the headless build.
        let runtime = std::path::Path::new("/tmp").join(format!("ash-rt-{}", config::new_id()));
        fs::create_dir(&runtime).unwrap();
        #[cfg(feature = "headless")]
        let server = crate::ipc::Socket::bind(&runtime.join("control.sock"))
            .unwrap()
            .serve(host.engine.clone())
            .unwrap();
        #[cfg(feature = "headless")]
        let stop_accepting = move || drop(server);
        #[cfg(not(feature = "headless"))]
        let stop_accepting = || {};
        let engine = host.engine.clone();
        let stop = Arc::new(AtomicBool::new(false));
        announce_ready_with(&systemd, &engine, listeners, &stop, LISTENER_WAIT);
        let requested = stop.clone();
        let lifecycle = Lifecycle {
            systemd: Some(systemd.clone()),
        };
        let (finished, done) = mpsc::channel();
        std::thread::spawn(move || {
            let bounds = super::super::ShutdownBounds::with_limit(Duration::from_secs(2));
            run_until_stopped_with(host, &requested, bounds, Duration::from_millis(10), stop_accepting, &lifecycle);
            finished.send(()).unwrap();
        });
        std::thread::sleep(interval);
        {
            let _held = engine.config();
            marker.send("TEST=hold").unwrap();
            std::thread::sleep(interval + interval / 2);
            marker.send("TEST=free").unwrap();
        }
        std::thread::sleep(interval);
        let stalled = Arc::new(AtomicBool::new(true));
        let stalling = stalled.clone();
        *engine::lock(&engine.pretend_scheduler_stall) = Some(Arc::new(move || {
            while stalling.load(Ordering::Relaxed) {
                std::thread::sleep(Duration::from_millis(20));
            }
        }));
        marker.send("TEST=stall").unwrap();
        std::thread::sleep(interval + interval / 2);
        stalled.store(false, Ordering::Relaxed);
        marker.send("TEST=resume").unwrap();
        std::thread::sleep(interval);
        stop.store(true, Ordering::Relaxed);
        done.recv_timeout(Duration::from_secs(10)).unwrap();
        let log = fs::read_to_string(engine::app_log_path()).unwrap_or_default();
        assert!(
            log.contains("No systemd watchdog keep-alive") && log.contains("settings (config) held for"),
            "{log}"
        );
        assert!(log.contains("the scheduler has not moved"), "{log}");
        fs::remove_dir_all(runtime).unwrap();
    }

    const TEST_MODE: &str = "HUB_TEST_FOREGROUND_CASE";
    const TEST_NAME: &str = "host_runtime::daemon::tests::a_foreground_host_runs_scheduled_work_and_flushes_on_stop";
    const DAMAGED: &str = "{ deliberately damaged";
    const PROGRESS: &str = "Settings backup waits because another file task is using the folder";

    #[test]
    fn a_foreground_host_runs_scheduled_work_and_flushes_on_stop() {
        if let Ok(case) = std::env::var(TEST_MODE) {
            run_host_test(&case);
            return;
        }
        // The roots and log are process-wide. Each case gets its own roots and process lifetime.
        for (case, expected) in [("scheduled", PROGRESS), ("damaged", "Your settings file is damaged")] {
            let root = TestDir::new("hub-foreground");
            let child = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", TEST_NAME, "--nocapture"])
                .env("ARK_HUB_DATA_ROOT", root.as_path())
                .env("ARK_HUB_TEST_RUN", "1")
                .env(TEST_MODE, case)
                .output()
                .unwrap();
            let stdout = String::from_utf8_lossy(&child.stdout);
            let stderr = String::from_utf8_lossy(&child.stderr);
            assert!(child.status.success() && stdout.contains("1 passed"), "{case}: {stdout}\n{stderr}");
            assert!(stderr.contains(expected), "{case}: {stderr}");
            assert!(stderr.contains("daemon is stopping."), "{case}: {stderr}");
        }
    }

    fn wait_until(what: &str, ready: impl Fn() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(60);
        while !ready() {
            assert!(Instant::now() < deadline, "timed out waiting for {what}");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn run_host_test(case: &str) {
        let root = config::data_dir();
        fs::create_dir_all(&root).unwrap();
        let target = config::path();
        let server = Server {
            name: "Timed backup fixture".into(),
            folder: root.join("install").to_string_lossy().into_owned(),
            endpoint: config::new_id(),
            settings_backup: true,
            ..Server::default()
        };
        if case == "damaged" {
            fs::write(&target, DAMAGED).unwrap();
        } else {
            let config = Config {
                servers: vec![server.clone()],
                dynamic_port: 0,
                check_certificates: false,
                ..Config::default()
            };
            config.save().unwrap().require_persisted().unwrap();
        }

        engine::echo_app_log();
        let mut loaded = Config::load();
        loaded.dynamic_port = 0;
        let host = super::super::build(loaded, super::super::Mode::Foreground);
        if case == "scheduled" {
            let ini = server.ini_dir();
            let archives = server.backups_dir().join(crate::backup::SETTINGS_FOLDER);
            fs::create_dir_all(&ini).unwrap();
            fs::create_dir_all(&archives).unwrap();
            for name in ["GameUserSettings.ini", "Game.ini"] {
                fs::write(ini.join(name), "[Fixture]\n").unwrap();
            }
            let hold = FileClaim::take(&[&ini]).unwrap();
            host.engine.live()[0].next_settings_backup = Some(Instant::now());
            wait_until("timed job progress", || {
                let live = host.engine.live();
                !live[0].settings_zip && live[0].log.iter().any(|line| line.contains(PROGRESS))
            });
            drop(hold);
            host.engine.live()[0].next_settings_backup = Some(Instant::now());
            wait_until("settings archive", || {
                fs::read_dir(&archives)
                    .unwrap()
                    .any(|item| item.is_ok_and(|entry| entry.path().extension().is_some_and(|ext| ext == "zip")))
            });
        }
        host.engine.config().shutdown_reason = "test edit kept on shutdown".into();

        let stop = Arc::new(AtomicBool::new(false));
        let requested = stop.clone();
        let (finished, done) = mpsc::channel();
        std::thread::spawn(move || {
            run_until_stopped(host, &requested, Duration::from_secs(30), || {}, &Lifecycle::default());
            finished.send(()).unwrap();
        });
        let log = || fs::read_to_string(engine::app_log_path()).unwrap_or_default();
        wait_until("daemon readiness", || log().contains(" is ready."));
        stop.store(true, Ordering::Relaxed);
        done.recv_timeout(Duration::from_secs(60)).unwrap();

        let saved = fs::read_to_string(&target).unwrap();
        if case == "damaged" {
            assert_eq!(saved, DAMAGED);
            let problem = "Your settings file is damaged";
            assert!(log().contains(problem));
            assert!(fs::read_to_string(root.join("notices.json")).unwrap().contains(problem));
        } else {
            assert!(saved.contains("test edit kept on shutdown"));
            assert!(log().contains(PROGRESS));
        }
    }

    #[test]
    fn headless_stop_all_and_exit_survives_client_disconnect_and_matches_desktop_exit() {
        use crate::engine::State;
        use crate::settings_file::{read_files, write_files};

        let root = TestDir::new("hub-headless-stop-all-exit");
        let make_fixture = |subdir: &str| {
            let mut config: Config = serde_json::from_str(include_str!("../golden/config_legacy.json")).unwrap();
            config.no_save = false;
            config.servers[0].folder = root.join(subdir).join("server-0").to_string_lossy().into_owned();
            config.servers[0].skip_multi = true;
            config.servers[1].folder = root.join(subdir).join("server-1").to_string_lossy().into_owned();
            let server = config.servers[0].clone();
            fs::create_dir_all(server.ini_dir()).unwrap();
            let mut bytes = vec![0xff, 0xfe];
            bytes.extend("[Fixture]\r\nValue=old\r\n".encode_utf16().flat_map(u16::to_le_bytes));
            fs::write(server.ini_dir().join("Game.ini"), bytes).unwrap();
            fs::create_dir_all(config.servers[1].win64()).unwrap();
            fs::write(config.servers[1].server_exe(), b"").unwrap();
            (config, server)
        };

        // legacy desktop exit reference fixture: same edits, INI write, and notice.
        let (mut desktop_config, desktop_server) = make_fixture("desktop");
        let desktop_ini_base = read_files(&desktop_server).revisions;
        let written = write_files(
            &desktop_server,
            &[("Game.ini", "[Fixture]\r\nValue=exited\r\n".into())],
            Some(desktop_ini_base),
        );
        assert!(written.wrote[0], "{:?}", written.error);
        desktop_config.shutdown_reason = "headless stop-all-and-exit".into();
        let desktop_config_path = root.join("desktop-config.json");
        desktop_config
            .save_for_test(&desktop_config_path)
            .unwrap()
            .require_persisted()
            .unwrap();

        // Headless host fixture (no window).
        let (host_config, host_server) = make_fixture("host");
        let host_config_path = root.join("host-config.json");
        let host_notices_path = root.join("host-notices.json");
        let engine = engine::Engine::new(host_config, false);
        engine.use_test_settings_target(&host_config_path);
        let notices_ready = engine.keep_notices(host_notices_path.clone());
        let exit = super::super::ExitCoordinator::new(engine.clone());
        let host = Host {
            engine: engine.clone(),
            report: super::super::StartupReport {
                load_problem: None,
                recovery: None,
                lost_secrets: false,
            },
            notices_ready: Some(notices_ready),
            exit: exit.clone(),
        };

        // Arm queued starts, restarts, an active skip_multi server, in-flight backup, config edit, INI edit and notice.
        engine.config().shutdown_reason = "headless stop-all-and-exit".into();
        engine.stage_ini(
            Instant::now(),
            &host_server.endpoint,
            "Game.ini",
            "[Fixture]\r\nValue=exited\r\n".into(),
            read_files(&host_server).revisions,
            false,
        );
        engine.notify_unlogged(None, crate::notices::Tone::Info, "Headless stop-all exit notice");
        {
            let mut live = engine.live();
            live[0].state = State::Running;
            live[0].backing_up = true;
        }
        engine.start_all(None);
        assert!(engine.queued() > 0, "stopped server 1 is queued to start");
        // Arm this separately so the exit coordinator has both kinds of work to clear.
        engine.live()[1].bulk_restart = Some(crate::engine::BulkRestart::new(false));

        // Run the foreground host loop with no OS stop signal; exit must be driven solely by stop-all-and-exit.
        let stop = Arc::new(AtomicBool::new(false));
        let stop_flag = stop.clone();
        let accepted_stopped = Arc::new(AtomicBool::new(false));
        let accepted_flag = accepted_stopped.clone();
        let (finished, done) = mpsc::channel();
        let bounds = super::super::ShutdownBounds {
            limit: Duration::from_secs(30),
            folder_wait: Duration::from_millis(100),
            held_retry: Duration::from_millis(10),
            bot_close: Duration::from_millis(100),
            log_flush: Duration::from_millis(100),
        };
        std::thread::spawn(move || {
            run_until_stopped_with(
                host,
                &stop_flag,
                bounds,
                Duration::from_millis(10),
                move || {
                    accepted_flag.store(true, Ordering::SeqCst);
                },
                &Lifecycle::default(),
            );
            finished.send(()).unwrap();
        });

        // Client initiates stop-all-and-exit and disconnects immediately (drops its handle).
        let targets = {
            let client_handle = exit.clone();
            client_handle.start_stop_all_and_exit(super::super::StopAllOptions {
                countdown: Some(0),
                reason: Some("headless exit".into()),
            })
        };
        drop(exit);

        assert_eq!(targets, vec![(0, host_server.name.clone())]);
        assert_eq!(engine.queued(), 0, "queued starts were cleared");
        assert!(engine.live()[1].bulk_restart.is_none(), "pending bulk restart was cleared");
        assert_eq!(engine.state_of(0), Some(State::Stopping), "active stop began");
        assert!(done.try_recv().is_err(), "host waits while the server is stopping");

        // Complete the active stop; host must still wait for the in-flight backup before exiting.
        engine.live()[0].state = State::Stopped;
        std::thread::sleep(Duration::from_millis(40));
        assert!(done.try_recv().is_err(), "host must keep waiting while in-flight backup runs");
        engine.live()[0].backing_up = false;

        done.recv_timeout(Duration::from_secs(60))
            .expect("headless host exits cleanly after stops and backup complete");
        assert!(accepted_stopped.load(Ordering::SeqCst), "listener closed before shutdown");

        // Compare persisted INI bytes, config fields, and notices against the legacy desktop exit fixture.
        assert_eq!(
            fs::read(host_server.ini_dir().join("Game.ini")).unwrap(),
            fs::read(desktop_server.ini_dir().join("Game.ini")).unwrap(),
            "flushed INI matches legacy desktop exit byte-for-byte"
        );
        let host_saved: Config = serde_json::from_str(&fs::read_to_string(&host_config_path).unwrap()).unwrap();
        let desktop_saved: Config = serde_json::from_str(&fs::read_to_string(&desktop_config_path).unwrap()).unwrap();
        assert_eq!(host_saved.shutdown_reason, desktop_saved.shutdown_reason);
        assert_eq!(host_saved.servers[0].endpoint, desktop_saved.servers[0].endpoint);
        assert_eq!(host_saved.servers[0].skip_multi, desktop_saved.servers[0].skip_multi);
        assert!(
            fs::read_to_string(&host_notices_path)
                .unwrap()
                .contains("Headless stop-all exit notice"),
            "notices.json was persisted on exit"
        );
    }
}
