//! The Linux desktop's own start. It is only a client of the local Hub service, so it never takes the
//! service's `hub.lock`: it keeps one window per user and data folder with a lock of its own, checks
//! for the libraries and the display it draws with before opening, starts again on X11 or with
//! software drawing when OpenGL can't be had, writes its log when the session ends, and knows what
//! the window system lets a window do (LINUX_RELEASE_PLAN.md "Desktop behavior").
use crate::engine::{self, LogLevel};
use std::ffi::OsString;
use std::io::{Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::time::Duration;

/// What `ark-server-hub` returns when the display it was drawing on went away after the window
/// was made, as when a Wayland compositor ends: the window is gone and nothing is started again,
/// since there is nothing left to draw on. 69 is sysexits' EX_UNAVAILABLE. On X11 Xlib ends the
/// process itself with 1 before any of this runs.
pub(crate) const LOST_DISPLAY_EXIT: i32 = 69;

/// What it returns when no way of drawing the window worked, after the relaunches below.
pub(crate) const NO_WINDOW_EXIT: i32 = 1;

/// What it returns for `--background`, which the Linux desktop doesn't have.
pub(crate) const REFUSED_EXIT: i32 = 2;

/// The command line that does the window's job without one, named in every start-up failure.
const HUBCTL: &str = "The servers don't need this window: the Hub service looks after them, `ark-server-hubctl status` shows them from a terminal and `ark-server-hubctl --help` lists the rest.";

/// Set once the window and its OpenGL context exist and the app is being made.
static WINDOW_MADE: AtomicBool = AtomicBool::new(false);

/// The display system the window is drawn on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Display {
    X11,
    Wayland,
}

impl Display {
    fn name(self) -> &'static str {
        match self {
            Display::X11 => "X11",
            Display::Wayland => "Wayland",
        }
    }
}

/// The one winit 0.30 picks from WAYLAND_DISPLAY, WAYLAND_SOCKET and DISPLAY: Wayland when either of
/// the first two is set and not empty, then X11 when DISPLAY is. It never falls back from one to the
/// other by itself.
pub(crate) fn display_from(
    wayland_display: Option<OsString>,
    wayland_socket: Option<OsString>,
    x_display: Option<OsString>,
) -> Option<Display> {
    let set = |value: Option<OsString>| value.is_some_and(|value| !value.is_empty());
    if set(wayland_display) || set(wayland_socket) {
        Some(Display::Wayland)
    } else if set(x_display) {
        Some(Display::X11)
    } else {
        None
    }
}

pub(crate) fn display() -> Option<Display> {
    display_from(
        std::env::var_os("WAYLAND_DISPLAY"),
        std::env::var_os("WAYLAND_SOCKET"),
        std::env::var_os("DISPLAY"),
    )
}

/// A shared library the window needs and the Debian and Ubuntu package that has it.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Library {
    pub name: &'static str,
    pub package: &'static str,
}

const fn library(name: &'static str, package: &'static str) -> Library {
    Library { name, package }
}

const EGL: Library = library("libEGL.so.1", "libegl1");
const GLX: Library = library("libGL.so.1", "libgl1");
const XKBCOMMON: Library = library("libxkbcommon.so.0", "libxkbcommon0");

/// What winit and glutin load at run time for each display system, as groups of which one must
/// load. X11 draws through EGL or GLX, Wayland through EGL only.
fn needed(display: Display) -> Vec<Vec<Library>> {
    match display {
        Display::X11 => vec![
            vec![library("libX11.so.6", "libx11-6")],
            vec![library("libX11-xcb.so.1", "libx11-xcb1")],
            vec![library("libxcb.so.1", "libxcb1")],
            vec![library("libXcursor.so.1", "libxcursor1")],
            vec![library("libXi.so.6", "libxi6")],
            vec![XKBCOMMON],
            vec![library("libxkbcommon-x11.so.0", "libxkbcommon-x11-0")],
            vec![EGL, GLX],
        ],
        Display::Wayland => vec![
            vec![library("libwayland-client.so.0", "libwayland-client0")],
            vec![library("libwayland-egl.so.1", "libwayland-egl1")],
            vec![library("libwayland-cursor.so.0", "libwayland-cursor0")],
            vec![XKBCOMMON],
            vec![EGL],
        ],
    }
}

/// The first library of each group that has none that loads.
pub(crate) fn missing(display: Display, loads: impl Fn(&str) -> bool) -> Vec<Library> {
    needed(display)
        .into_iter()
        .filter(|group| !group.iter().any(|library| loads(library.name)))
        .filter_map(|group| group.into_iter().next())
        .collect()
}

/// Whether the dynamic loader finds and can load `name`, as winit and glutin will ask it to.
pub(crate) fn loads(name: &str) -> bool {
    let Ok(name) = std::ffi::CString::new(name) else { return false };
    // SAFETY: `name` is a NUL-terminated string that outlives the call. The handle is closed at once
    // and nothing in the library is used.
    unsafe {
        let handle = libc::dlopen(name.as_ptr(), libc::RTLD_LAZY | libc::RTLD_LOCAL);
        if handle.is_null() {
            return false;
        }
        libc::dlclose(handle);
    }
    true
}

/// Why the window can't be drawn.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Failure {
    /// Neither WAYLAND_DISPLAY nor DISPLAY is set.
    NoDisplay,
    /// These libraries for the display system are not there.
    Missing(Display, Vec<Library>),
    /// eframe couldn't make the window or its OpenGL context.
    Window(Option<Display>, String),
}

/// Checked before the window is made, as a missing library otherwise ends in a panic deep in winit.
pub(crate) fn preflight() -> Result<Display, Failure> {
    let display = display().ok_or(Failure::NoDisplay)?;
    let lacking = missing(display, loads);
    if lacking.is_empty() {
        Ok(display)
    } else {
        Err(Failure::Missing(display, lacking))
    }
}

/// Another way to try drawing the window, each marked by an argument so a copy never tries it twice.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Rung {
    /// Without WAYLAND_DISPLAY and WAYLAND_SOCKET, so winit takes X11 (XWayland).
    X11,
    /// With LIBGL_ALWAYS_SOFTWARE=1, so Mesa draws on the CPU.
    Software,
}

impl Rung {
    pub(crate) fn marker(self) -> &'static str {
        match self {
            Rung::X11 => "--x11",
            Rung::Software => "--software-gl",
        }
    }
}

/// The next way to try after `failure`: X11 once where Wayland failed and DISPLAY is set, then
/// software drawing once. A missing library is not something software drawing brings, so only the
/// move to X11 is tried for that.
pub(crate) fn next_rung(failure: &Failure, x11_set: bool, tried_x11: bool, tried_software: bool) -> Option<Rung> {
    let display = match failure {
        Failure::NoDisplay => return None,
        Failure::Missing(display, _) => Some(*display),
        Failure::Window(display, _) => *display,
    };
    if display == Some(Display::Wayland) && x11_set && !tried_x11 {
        return Some(Rung::X11);
    }
    let software = matches!(failure, Failure::Window(Some(_), _)) && !tried_software;
    software.then_some(Rung::Software)
}

/// Starts a copy that draws the window the next way. It waits for this one to end, which holds the
/// window lock until then. True when it started.
fn relaunch(given: &[String], rung: Rung) -> bool {
    let Ok(exe) = std::env::current_exe() else { return false };
    let mut command = std::process::Command::new(exe);
    command
        .args(crate::start::renderer_retry_args(given, false))
        .args(["--after", &std::process::id().to_string()])
        .arg(rung.marker());
    match rung {
        Rung::X11 => command.env_remove("WAYLAND_DISPLAY").env_remove("WAYLAND_SOCKET"),
        Rung::Software => command.env("LIBGL_ALWAYS_SOFTWARE", "1"),
    };
    command.spawn().is_ok()
}

/// What went wrong, what is missing and the package that has it.
fn what_failed(failure: &Failure) -> String {
    match failure {
        Failure::NoDisplay => "Ark Server Hub couldn't open its window: neither WAYLAND_DISPLAY nor DISPLAY is set, so there is no desktop to draw on. Start it from a desktop session".to_string(),
        Failure::Missing(display, lacking) => {
            let names: Vec<String> = lacking.iter().map(|l| format!("{} (package {})", l.name, l.package)).collect();
            let packages: Vec<&str> = lacking.iter().map(|l| l.package).collect();
            format!(
                "Ark Server Hub couldn't open its window on {}: {} {} missing. On Debian or Ubuntu, install {} with: sudo apt install {}",
                display.name(),
                names.join(", "),
                if lacking.len() == 1 { "is" } else { "are" },
                if lacking.len() == 1 { "it" } else { "them" },
                packages.join(" ")
            )
        }
        Failure::Window(display, error) => format!(
            "Ark Server Hub couldn't open its window with OpenGL{}: {error}. The OpenGL drivers, software drawing included, are in libgl1-mesa-dri: on Debian or Ubuntu, sudo apt install libgl1-mesa-dri libegl1",
            display.map_or_else(String::new, |display| format!(" on {}", display.name()))
        ),
    }
}

/// As `what_failed`, with the ways already tried and the command line for the same job.
pub(crate) fn failure_text(failure: &Failure, tried: &[Rung]) -> String {
    let tried = match tried {
        [] => String::new(),
        [Rung::X11] => " It was also tried on X11.".to_string(),
        [Rung::Software] => " It was also tried with software drawing (LIBGL_ALWAYS_SOFTWARE=1).".to_string(),
        _ => " It was also tried on X11 and with software drawing (LIBGL_ALWAYS_SOFTWARE=1).".to_string(),
    };
    format!("{}.{tried} {HUBCTL}", what_failed(failure))
}

/// The ways this copy has already been through, from its markers.
fn tried(given: &crate::start::Given) -> Vec<Rung> {
    [(given.x11, Rung::X11), (given.software_gl, Rung::Software)]
        .into_iter()
        .filter_map(|(tried, rung)| tried.then_some(rung))
        .collect()
}

/// Starts a copy that tries the next way, or says what failed: to stderr and hub.log, never a
/// message box, which would need the display that just failed. True when a copy was started.
pub(crate) fn cannot_draw(failure: Failure, given: &[String], started: &crate::start::Given) -> bool {
    let x11_set = std::env::var_os("DISPLAY").is_some_and(|value| !value.is_empty());
    let screenshot = started.screenshot.is_some();
    if let Some(rung) = next_rung(&failure, x11_set, started.x11, started.software_gl).filter(|_| !screenshot) {
        let how = match rung {
            Rung::X11 => "on X11",
            Rung::Software => "with software drawing (LIBGL_ALWAYS_SOFTWARE=1)",
        };
        engine::write_app_log("app", &format!("{}. So it opens again {how}.", what_failed(&failure)));
        if relaunch(given, rung) {
            return true;
        }
    }
    let text = failure_text(&failure, &tried(started));
    eprintln!("{text}");
    engine::write_app_log_as(LogLevel::Error, "app", &text);
    false
}

/// Notes that the window and its OpenGL context exist, so a later error is a lost display.
pub(crate) fn window_made() {
    WINDOW_MADE.store(true, Ordering::SeqCst);
}

/// An error from `run_native` once the window was made means the display went away (a Wayland
/// compositor that ended, say), so it is logged and the copy ends with LOST_DISPLAY_EXIT. Nothing
/// is started again. False when the window was never made.
pub(crate) fn lost_display(error: &eframe::Error) -> bool {
    if !WINDOW_MADE.load(Ordering::SeqCst) {
        return false;
    }
    let text = format!("The display went away, so Ark Server Hub's window closed: {error}. {HUBCTL}");
    eprintln!("{text}");
    engine::write_app_log_as(LogLevel::Error, "app", &text);
    true
}

/// `--background` starts a hidden window on Windows. The Linux desktop has none: the Hub service
/// runs the servers without a window.
pub(crate) fn refuse_background() -> String {
    format!("Ark Server Hub on Linux has no background mode, so --background is refused. {HUBCTL}")
}

/// Settings read once before the window opens.
pub(crate) fn before_window(started: &crate::start::Given) {
    // llvmpipe otherwise starts a drawing thread per CPU. GALLIUM_DRIVER is left to Mesa.
    if std::env::var_os("LP_NUM_THREADS").is_none() {
        std::env::set_var("LP_NUM_THREADS", super::llvmpipe_threads().to_string());
    }
    if started.software_gl && std::env::var_os("LIBGL_ALWAYS_SOFTWARE").is_none() {
        std::env::set_var("LIBGL_ALWAYS_SOFTWARE", "1");
    }
    crate::process::set_animations_off(read_animations_off());
    if let Err(error) = on_end_signals(|signal| {
        // SAFETY: plain calls with no pointers; the default action then ends the process as the signal meant.
        unsafe {
            libc::signal(signal, libc::SIG_DFL);
            libc::kill(libc::getpid(), signal);
        }
    }) {
        engine::write_app_log(
            "app",
            &format!("The end of the session can't be heard, so the log may lose its last lines: {error}"),
        );
    }
}

// ---------------------------------------------------------------- a program's answer, briefly

/// Runs `program` and gives its output when it ends successfully within `limit`; otherwise it is
/// stopped and nothing is given.
pub(crate) fn answer(program: &str, args: &[&str], limit: Duration) -> Option<String> {
    let mut child = std::process::Command::new(program)
        .args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .ok()?;
    let mut out = child.stdout.take()?;
    // Read on its own thread, so a full pipe can't hold the child while this waits. A helper the
    // program left running (a session bus it started, say) may keep the pipe open, so the reading
    // is waited for only a moment past the program's end.
    let (sent, read) = std::sync::mpsc::channel();
    std::thread::Builder::new()
        .name("program output".into())
        .spawn(move || {
            let mut text = String::new();
            let _ = out.read_to_string(&mut text);
            let _ = sent.send(text);
        })
        .ok()?;
    let until = std::time::Instant::now() + limit;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if std::time::Instant::now() < until => std::thread::sleep(Duration::from_millis(10)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    };
    let text = read.recv_timeout(Duration::from_millis(500)).ok()?;
    status.success().then_some(text)
}

/// Whether `program` is a file on PATH that can be run.
pub(crate) fn on_path(program: &str) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::env::var_os("PATH").is_some_and(|path| {
        std::env::split_paths(&path)
            .any(|dir| std::fs::metadata(dir.join(program)).is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0))
    })
}

/// GNOME's "Animations" switch, which other desktops leave unset. gsettings answers from dconf's
/// file in a few milliseconds; where it is missing or slow, animations stay on.
fn read_animations_off() -> bool {
    answer(
        "gsettings",
        &["get", "org.gnome.desktop.interface", "enable-animations"],
        Duration::from_secs(1),
    )
    .is_some_and(|said| animations_switched_off(&said))
}

pub(crate) fn animations_switched_off(said: &str) -> bool {
    said.trim() == "false"
}

// ---------------------------------------------------------------- the end of the session

/// Where the signal handler writes, read by the thread that writes the log.
static SIGNAL_PIPE: AtomicI32 = AtomicI32::new(-1);

extern "C" fn on_signal(signal: libc::c_int) {
    let fd = SIGNAL_PIPE.load(Ordering::Relaxed);
    if fd >= 0 {
        let byte = signal as u8;
        // SAFETY: write is async-signal-safe and `byte` lives on this frame for the call.
        unsafe { libc::write(fd, (&raw const byte).cast(), 1) };
    }
}

/// On SIGTERM or SIGHUP, as at logout, a thread writes a line and flushes the log, then hands the
/// signal to `end`. Once per process; a second call changes nothing.
pub(crate) fn on_end_signals(end: impl Fn(libc::c_int) + Send + 'static) -> std::io::Result<()> {
    static ONCE: std::sync::Once = std::sync::Once::new();
    let mut result = Ok(());
    ONCE.call_once(|| result = listen_for_end(end));
    result
}

fn listen_for_end(end: impl Fn(libc::c_int) + Send + 'static) -> std::io::Result<()> {
    let mut fds = [0; 2];
    // SAFETY: `fds` has room for the two descriptors pipe2 writes.
    if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: pipe2 just made this descriptor, and only this File owns it.
    let mut reading = unsafe { <std::fs::File as std::os::fd::FromRawFd>::from_raw_fd(fds[0]) };
    SIGNAL_PIPE.store(fds[1], Ordering::SeqCst);
    std::thread::Builder::new().name("end signals".into()).spawn(move || {
        let mut byte = [0u8];
        while reading.read_exact(&mut byte).is_ok() {
            let signal = libc::c_int::from(byte[0]);
            let name = if signal == libc::SIGHUP { "SIGHUP" } else { "SIGTERM" };
            engine::write_app_log(
                "app",
                &format!("Ark Server Hub was asked to end ({name}), as at the end of a session, so it writes its log and closes."),
            );
            crate::host_runtime::flush_log();
            end(signal);
        }
    })?;
    for signal in [libc::SIGTERM, libc::SIGHUP] {
        // SAFETY: a zeroed sigaction is a valid empty one, filled in before use; the handler only
        // makes the async-signal-safe write above.
        unsafe {
            let mut action: libc::sigaction = std::mem::zeroed();
            action.sa_sigaction = on_signal as extern "C" fn(libc::c_int) as libc::sighandler_t;
            action.sa_flags = libc::SA_RESTART;
            libc::sigemptyset(&raw mut action.sa_mask);
            if libc::sigaction(signal, &raw const action, std::ptr::null_mut()) != 0 {
                return Err(std::io::Error::last_os_error());
            }
        }
    }
    Ok(())
}

// ---------------------------------------------------------------- one window per user and data folder

/// A second copy asked this one to come forward, and the window hasn't yet.
static SHOW_ASKED: AtomicBool = AtomicBool::new(false);

/// FNV-1a, a stable short name for a data folder's path.
fn path_key(path: &Path) -> u64 {
    path.as_os_str().as_bytes().iter().fold(0xcbf2_9ce4_8422_2325, |hash, byte| {
        (hash ^ u64::from(*byte)).wrapping_mul(0x0100_0000_01b3)
    })
}

/// The lock and the socket a second copy knocks on: in the user's runtime folder, which is theirs
/// alone and emptied at logout, named after the data folder; in the data folder without one.
pub(crate) fn instance_paths(runtime: Option<PathBuf>, data: &Path) -> (PathBuf, PathBuf) {
    let data = std::fs::canonicalize(data).unwrap_or_else(|_| data.to_path_buf());
    match runtime.filter(|dir| dir.is_absolute()) {
        Some(dir) => {
            let dir = dir.join("ark-server-hub");
            let name = format!("desktop-{:016x}", path_key(&data));
            (dir.join(format!("{name}.lock")), dir.join(format!("{name}.sock")))
        }
        None => (data.join("desktop.lock"), data.join("desktop.sock")),
    }
}

/// Takes the exclusive flock on `path`, None while another process holds it. Opened close-on-exec,
/// so nothing this copy starts keeps the lock after it ends. The service's hub.lock is never touched.
pub(crate) fn take_lock(path: &Path) -> std::io::Result<Option<std::fs::File>> {
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
    if let Some(dir) = path.parent() {
        std::fs::DirBuilder::new().recursive(true).mode(0o700).create(dir)?;
    }
    // std opens with O_CLOEXEC.
    let mut file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    if !file.metadata()?.is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "the window lock is not a regular file",
        ));
    }
    // SAFETY: the descriptor belongs to `file`, which outlives this call.
    if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        let error = std::io::Error::last_os_error();
        return if error.raw_os_error() == Some(libc::EWOULDBLOCK) {
            Ok(None)
        } else {
            Err(error)
        };
    }
    // Only for a person looking: which process has the window.
    let _ = file.set_len(0).and_then(|()| writeln!(file, "{}", std::process::id()));
    Ok(Some(file))
}

/// Listens on `socket` for a second copy, which writes "show". `show` then asks the window to come
/// forward and the copy is told "ok". The socket is only this process's while it holds the lock,
/// so one left by an ended copy is replaced.
pub(crate) fn open_door(socket: &Path, show: impl Fn() + Send + 'static) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let _ = std::fs::remove_file(socket);
    let listener = std::os::unix::net::UnixListener::bind(socket)?;
    std::fs::set_permissions(socket, std::fs::Permissions::from_mode(0o600))?;
    std::thread::Builder::new().name("window door".into()).spawn(move || {
        for knock in listener.incoming() {
            let Ok(mut knock) = knock else { continue };
            let _ = knock.set_read_timeout(Some(Duration::from_secs(2)));
            let mut said = [0u8; 8];
            let read = knock.read(&mut said).unwrap_or(0);
            if said[..read].starts_with(b"show") {
                show();
                let _ = knock.write_all(b"ok\n");
            }
        }
    })?;
    Ok(())
}

/// Asks the copy listening on `socket` to bring its window forward. True when it said it would.
pub(crate) fn knock(socket: &Path) -> bool {
    let Ok(mut door) = std::os::unix::net::UnixStream::connect(socket) else {
        return false;
    };
    let _ = door.set_read_timeout(Some(Duration::from_secs(2)));
    let _ = door.set_write_timeout(Some(Duration::from_secs(2)));
    let mut answer = [0u8; 4];
    door.write_all(b"show\n").is_ok() && door.read(&mut answer).is_ok_and(|read| answer[..read].starts_with(b"ok"))
}

fn paths_here() -> (PathBuf, PathBuf) {
    instance_paths(std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from), &crate::config::data_dir())
}

/// False when this user already has the window open for this data folder. Asked once; the lock
/// lasts as long as this process. A lock that can't be taken at all lets the window open: it is a
/// client of the Hub service, so a second one costs only a second window.
pub(crate) fn first_instance() -> bool {
    static FIRST: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *FIRST.get_or_init(|| {
        let (lock, socket) = paths_here();
        match take_lock(&lock) {
            Ok(Some(held)) => {
                // Kept open for good: the flock goes with this open file, and so with this process.
                std::mem::forget(held);
                let show = || {
                    SHOW_ASKED.store(true, Ordering::SeqCst);
                    crate::ui::redraw::wake();
                };
                if let Err(error) = open_door(&socket, show) {
                    engine::write_app_log("app", &format!("A second start can't bring this window forward: {error}"));
                }
                true
            }
            Ok(None) => false,
            Err(error) => {
                engine::write_app_log(
                    "app",
                    &format!(
                        "The window lock {} can't be taken, so another window may open beside this one: {error}",
                        lock.display()
                    ),
                );
                true
            }
        }
    })
}

/// Asks the open window to come forward. True when it said it would.
pub(crate) fn show_open_window() -> bool {
    let shown = knock(&paths_here().1);
    if shown {
        let text = "Ark Server Hub is already open, so its window was asked to come forward.";
        eprintln!("{text}");
        engine::write_app_log("app", text);
    }
    shown
}

/// Whether a second copy asked for the window since the last frame, which then answers it.
pub(crate) fn take_show_request() -> bool {
    SHOW_ASKED.swap(false, Ordering::SeqCst)
}

// ---------------------------------------------------------------- the file chooser

/// Why there is no file chooser, or None when there is one. Asked once, off the window's thread.
static CHOOSER: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();

/// rfd asks the desktop portal over D-Bus through libdbus, and runs zenity when the portal fails.
/// Failure and cancel look the same afterwards, so which of them is here is found out first.
pub(crate) fn chooser_verdict(zenity: bool, libdbus: bool, portal: Option<bool>) -> Option<String> {
    if zenity || (libdbus && portal != Some(false)) {
        None
    } else if !libdbus {
        Some("Browse needs the desktop's file chooser portal, which needs libdbus-1.so.3 (package libdbus-1-3), or zenity, and neither is here. Type the path instead.".into())
    } else {
        Some("Browse needs the desktop's file chooser portal (xdg-desktop-portal with a backend for your desktop) or zenity, and neither answers here. Type the path instead.".into())
    }
}

/// Whether the portal on the session bus offers its file chooser; None when it can't be asked.
fn portal_file_chooser() -> Option<bool> {
    let runtime_bus = std::env::var_os("XDG_RUNTIME_DIR").is_some_and(|dir| Path::new(&dir).join("bus").exists());
    if std::env::var_os("DBUS_SESSION_BUS_ADDRESS").is_none() && !runtime_bus {
        return Some(false);
    }
    let limit = Duration::from_secs(5);
    if on_path("busctl") {
        let said = answer(
            "busctl",
            &[
                "--user",
                "introspect",
                "org.freedesktop.portal.Desktop",
                "/org/freedesktop/portal/desktop",
                "org.freedesktop.portal.FileChooser",
            ],
            limit,
        );
        return Some(said.is_some_and(|said| said.contains("OpenFile")));
    }
    if on_path("gdbus") {
        let said = answer(
            "gdbus",
            &[
                "introspect",
                "--session",
                "--dest",
                "org.freedesktop.portal.Desktop",
                "--object-path",
                "/org/freedesktop/portal/desktop",
            ],
            limit,
        );
        return Some(said.is_some_and(|said| said.contains("org.freedesktop.portal.FileChooser")));
    }
    None
}

/// Starts the one look for a file chooser.
pub(crate) fn look_for_chooser() {
    if CHOOSER.get().is_some() {
        return;
    }
    let _ = std::thread::Builder::new().name("file chooser probe".into()).spawn(|| {
        let zenity = on_path("zenity");
        let verdict = if zenity {
            None
        } else {
            chooser_verdict(false, loads("libdbus-1.so.3"), portal_file_chooser())
        };
        if let Some(why) = &verdict {
            engine::write_app_log("app", why);
        }
        let _ = CHOOSER.set(verdict);
        crate::ui::redraw::wake();
    });
}

/// Why Browse can't open a file chooser; None when it can, or before the look has finished.
pub(crate) fn chooser_missing() -> Option<String> {
    CHOOSER.get().cloned().flatten()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_display_system_is_the_one_winit_picks() {
        let set = |value: &str| Some(OsString::from(value));
        assert_eq!(display_from(set("wayland-0"), None, set(":0")), Some(Display::Wayland));
        assert_eq!(display_from(None, set("4"), None), Some(Display::Wayland));
        assert_eq!(display_from(set(""), None, set(":0")), Some(Display::X11), "empty counts as unset");
        assert_eq!(display_from(None, None, set("")), None);
        assert_eq!(display_from(None, None, None), None);
    }

    #[test]
    fn the_preflight_names_each_missing_library_and_its_package() {
        let all = |_: &str| true;
        assert!(missing(Display::X11, all).is_empty() && missing(Display::Wayland, all).is_empty());
        // X11 draws through either EGL or GLX.
        let without = |gone: &'static [&'static str]| move |name: &str| !gone.contains(&name);
        assert!(missing(Display::X11, without(&["libEGL.so.1"])).is_empty());
        assert_eq!(missing(Display::X11, without(&["libEGL.so.1", "libGL.so.1"])), [EGL]);
        assert_eq!(missing(Display::Wayland, without(&["libEGL.so.1"])), [EGL], "Wayland has no GLX");
        assert_eq!(
            missing(Display::Wayland, without(&["libwayland-egl.so.1", "libxkbcommon.so.0"])),
            [library("libwayland-egl.so.1", "libwayland-egl1"), XKBCOMMON]
        );
        assert_eq!(
            missing(Display::X11, without(&["libxkbcommon-x11.so.0"])),
            [library("libxkbcommon-x11.so.0", "libxkbcommon-x11-0")]
        );
        // The real loader finds the C library every program has, and not a made-up one.
        assert!(loads("libc.so.6") && !loads("libark-server-hub-nothing.so.9"));
        assert!(!loads("lib\0c.so.6"));
    }

    #[test]
    fn the_ladder_tries_x11_then_software_once_each_and_never_loops() {
        let window = |display| Failure::Window(display, "no context".into());
        let wayland = window(Some(Display::Wayland));
        assert_eq!(next_rung(&wayland, true, false, false), Some(Rung::X11));
        assert_eq!(
            next_rung(&wayland, false, false, false),
            Some(Rung::Software),
            "no X server to go to"
        );
        assert_eq!(next_rung(&window(Some(Display::X11)), true, true, false), Some(Rung::Software));
        assert_eq!(next_rung(&window(Some(Display::X11)), true, true, true), None, "both were tried");
        assert_eq!(next_rung(&wayland, true, true, true), None, "a copy marked with both stops");
        let lacking = Failure::Missing(Display::Wayland, vec![EGL]);
        assert_eq!(next_rung(&lacking, true, false, false), Some(Rung::X11));
        assert_eq!(next_rung(&lacking, false, false, false), None, "software drawing brings no library");
        assert_eq!(next_rung(&Failure::Missing(Display::X11, vec![EGL]), true, true, false), None);
        assert_eq!(next_rung(&Failure::NoDisplay, true, false, false), None);
        // Each relaunch is marked, and the marked copy reads it.
        for rung in [Rung::X11, Rung::Software] {
            let given = crate::start::read_arguments(&[rung.marker().to_string()]);
            assert_eq!(tried(&given), [rung]);
        }
    }

    #[test]
    fn a_failure_says_what_is_missing_the_package_and_the_command_line() {
        let text = failure_text(&Failure::Missing(Display::Wayland, vec![EGL, XKBCOMMON]), &[]);
        for part in [
            "Wayland",
            "libEGL.so.1 (package libegl1)",
            "sudo apt install libegl1 libxkbcommon0",
            "ark-server-hubctl status",
        ] {
            assert!(text.contains(part), "{part} in {text}");
        }
        let text = failure_text(&Failure::NoDisplay, &[]);
        assert!(text.contains("WAYLAND_DISPLAY") && text.contains("DISPLAY") && text.contains("ark-server-hubctl"));
        let text = failure_text(
            &Failure::Window(Some(Display::X11), "GLXBadContext".into()),
            &[Rung::X11, Rung::Software],
        );
        for part in [
            "on X11",
            "GLXBadContext",
            "libgl1-mesa-dri",
            "LIBGL_ALWAYS_SOFTWARE=1",
            "ark-server-hubctl",
        ] {
            assert!(text.contains(part), "{part} in {text}");
        }
        assert!(refuse_background().contains("--background") && refuse_background().contains("ark-server-hubctl"));
    }

    #[test]
    fn gnomes_animation_switch_is_read_from_gsettings() {
        assert!(animations_switched_off("false\n"));
        assert!(!animations_switched_off("true\n") && !animations_switched_off(""));
        assert_eq!(
            answer("sh", &["-c", "echo said"], Duration::from_secs(5)).as_deref(),
            Some("said\n")
        );
        assert_eq!(
            answer("sh", &["-c", "exit 3"], Duration::from_secs(5)),
            None,
            "a failure says nothing"
        );
        let began = std::time::Instant::now();
        assert_eq!(answer("sleep", &["30"], Duration::from_millis(200)), None);
        assert!(began.elapsed() < Duration::from_secs(5), "a slow program is stopped");
        assert_eq!(answer("ark-server-hub-no-such-program", &[], Duration::from_secs(1)), None);
        assert!(on_path("sh") && !on_path("ark-server-hub-no-such-program"));
    }

    #[test]
    fn the_desktop_keeps_its_own_lock_and_never_the_services() {
        let root = crate::paths::TestDir::new("hub-desktop-lock");
        let data = root.join("data");
        let runtime = root.join("run");
        let (lock, socket) = instance_paths(Some(runtime.clone()), &data);
        assert!(lock.starts_with(runtime.join("ark-server-hub")) && socket.parent() == lock.parent());
        assert_ne!(
            instance_paths(Some(runtime.clone()), &root.join("other")).0,
            lock,
            "one per data folder"
        );
        assert_eq!(instance_paths(None, &data).0, data.join("desktop.lock"), "without a runtime folder");
        assert_eq!(instance_paths(Some("relative".into()), &data).0, data.join("desktop.lock"));
        let held = take_lock(&lock).unwrap().expect("nobody holds it yet");
        assert!(take_lock(&lock).unwrap().is_none(), "a second copy finds it taken");
        // The service's own lock in the same data folder is untouched and free to take.
        std::fs::create_dir_all(&data).unwrap();
        assert!(!data.join("hub.lock").exists());
        let child = std::process::Command::new("sleep").arg("30").spawn().unwrap();
        drop(held);
        assert!(take_lock(&lock).unwrap().is_some(), "a child started meanwhile doesn't keep it");
        let mut child = child;
        let _ = child.kill();
        child.wait().unwrap();
    }

    #[test]
    fn a_second_copy_knocks_and_the_first_comes_forward() {
        let root = crate::paths::TestDir::new("hub-desktop-door");
        std::fs::create_dir_all(&*root).unwrap();
        let socket = root.join("desktop.sock");
        assert!(!knock(&socket), "nobody listens yet");
        // One left by a copy that ended is replaced.
        std::fs::write(&socket, "").unwrap();
        let (shown, seen) = std::sync::mpsc::channel();
        open_door(&socket, move || {
            let _ = shown.send(());
        })
        .unwrap();
        assert!(knock(&socket));
        assert_eq!(
            seen.recv_timeout(Duration::from_secs(5)),
            Ok(()),
            "the window was asked to come forward"
        );
        assert!(knock(&socket), "and again for the next start");
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(std::fs::metadata(&socket).unwrap().permissions().mode() & 0o777, 0o600);
    }

    #[test]
    fn a_missing_file_chooser_is_said_once_with_what_to_install() {
        assert_eq!(chooser_verdict(true, false, Some(false)), None, "zenity is enough");
        assert_eq!(chooser_verdict(false, true, Some(true)), None);
        assert_eq!(chooser_verdict(false, true, None), None, "a portal that can't be asked is tried");
        assert!(chooser_verdict(false, false, Some(true)).unwrap().contains("libdbus-1-3"));
        assert!(chooser_verdict(false, true, Some(false)).unwrap().contains("zenity"));
    }

    #[test]
    fn the_end_of_a_session_writes_the_log_before_the_copy_ends() {
        let (sent, got) = std::sync::mpsc::channel();
        on_end_signals(move |signal| {
            let _ = sent.send(signal);
        })
        .unwrap();
        // SAFETY: plain calls with no pointers; the handler installed above takes the signal.
        unsafe { libc::kill(libc::getpid(), libc::SIGHUP) };
        let got = got.recv_timeout(Duration::from_secs(10));
        // SAFETY: plain calls with no pointers; the test process gets its usual endings back.
        unsafe {
            libc::signal(libc::SIGHUP, libc::SIG_DFL);
            libc::signal(libc::SIGTERM, libc::SIG_DFL);
        }
        assert_eq!(got, Ok(libc::SIGHUP));
        let log = std::fs::read_to_string(engine::app_log_path()).unwrap_or_default();
        assert!(log.contains("was asked to end (SIGHUP)"), "the line reached hub.log before the end");
    }
}
