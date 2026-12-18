//! Opens the desktop window: one copy at a time, the renderer it draws with, and recovery when drawing fails.

#[cfg(windows)]
use crate::mesa;
#[cfg(windows)]
use crate::start::{fetches_mesa_first, mesa_replaces_directx, renderer_retry_args};
use crate::start::{goes_on, read_arguments, unicode_arguments, Asks, Given, Start};
use crate::{config, crash, engine, host_runtime, process, roots, ui};
use eframe::egui;

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
pub(crate) use linux::chooser_missing;
#[cfg(windows)]
mod tray;

/// Linux's file choosers (the desktop portal, or zenity) may be missing, and failing looks like being
/// cancelled; they match filters letter case and all, and add no extension to a name typed in a save
/// box. So there every picker first asks for a typed path, lists both cases and "All files", and an
/// export gets its extension added. Windows' own dialogs do all of that themselves.
pub(crate) const PORTAL_PICKERS: bool = cfg!(target_os = "linux");

/// Windows always has its own file dialog.
#[cfg(windows)]
pub(crate) fn chooser_missing() -> Option<String> {
    None
}

/// Nothing to do on Windows, which knows the screen before the window opens.
#[cfg(windows)]
pub(crate) fn each_frame(_ctx: &egui::Context) {}

/// The window's last size, whether it was maximized and where, from the Hub's settings.
#[cfg(windows)]
fn last_window() -> Option<([f32; 2], bool, Option<[f32; 2]>)> {
    config::Config::last_window()
}

/// The Linux desktop reads none of the Hub's settings, which are the Hub service's: the window
/// opens at its usual size and is fitted to the screen once that is known.
#[cfg(target_os = "linux")]
fn last_window() -> Option<([f32; 2], bool, Option<[f32; 2]>)> {
    None
}

#[cfg(windows)]
fn wants_admin() -> bool {
    config::Config::wants_admin()
}

/// Linux has no elevation, and the setting is the Hub service's.
#[cfg(target_os = "linux")]
fn wants_admin() -> bool {
    false
}
#[cfg(target_os = "linux")]
use linux::{first_instance, show_open_window};
#[cfg(windows)]
use process::{first_instance, show_open_window};

/// The window's application id on Linux: the Wayland app id and the X11 WM_CLASS, which the
/// desktop file's StartupWMClass and Icon match so the dock shows the app's own icon
/// (assets/linux/ark-server-hub.desktop).
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) const APP_ID: &str = "ark-server-hub";

/// What the window system lets the window do (LINUX_RELEASE_PLAN.md "Window system differences").
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
// Each system builds only the variants it can be on; the tests use all three.
#[allow(dead_code)]
pub(crate) enum WindowSystem {
    Windows,
    X11,
    Wayland,
}

impl WindowSystem {
    /// Keep the window above others. Wayland leaves that to the compositor, so the pin and its
    /// setting are hidden there and the stored setting is left as it is.
    pub(crate) fn keeps_on_top(self) -> bool {
        self != WindowSystem::Wayland
    }

    /// Know where the window is, to put it back there. Wayland never tells a window its place, so the
    /// stored one is left alone.
    pub(crate) fn places(self) -> bool {
        self != WindowSystem::Wayland
    }

    /// Unminimise and focus itself. Wayland refuses both, so the window asks for attention instead.
    pub(crate) fn raises(self) -> bool {
        self != WindowSystem::Wayland
    }
}

#[cfg(test)]
thread_local! {
    static PRETEND: std::cell::Cell<Option<WindowSystem>> = const { std::cell::Cell::new(None) };
}

/// For a test on this thread: the window system it acts as if it were on, or None for the real one.
#[cfg(test)]
pub(crate) fn pretend_window_system(system: Option<WindowSystem>) {
    PRETEND.with(|pretend| pretend.set(system));
}

#[cfg(test)]
thread_local! {
    static PRETEND_HIDDEN: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// For a test on this thread: whether the window acts as if it were hidden.
#[cfg(test)]
pub(crate) fn pretend_hidden(hidden: bool) {
    PRETEND_HIDDEN.with(|pretend| pretend.set(hidden));
}

pub(crate) fn window_hidden() -> bool {
    #[cfg(test)]
    if PRETEND_HIDDEN.with(std::cell::Cell::get) {
        return true;
    }
    crash::window_hidden()
}

/// The one this window is drawn on. On Linux it is read from the environment as winit reads it,
/// which a relaunch on X11 changes before this copy starts.
pub(crate) fn window_system() -> WindowSystem {
    #[cfg(test)]
    if let Some(system) = PRETEND.with(std::cell::Cell::get) {
        return system;
    }
    real_window_system()
}

#[cfg(windows)]
fn real_window_system() -> WindowSystem {
    WindowSystem::Windows
}

#[cfg(target_os = "linux")]
fn real_window_system() -> WindowSystem {
    static SYSTEM: std::sync::OnceLock<WindowSystem> = std::sync::OnceLock::new();
    *SYSTEM.get_or_init(|| match linux::display() {
        Some(linux::Display::Wayland) => WindowSystem::Wayland,
        _ => WindowSystem::X11,
    })
}

/// Brings the window up so a question can be seen: unminimised and focused where the window system
/// allows it. Wayland allows neither, so there the window asks for attention instead.
pub(crate) fn bring_forward(ctx: &egui::Context) {
    if window_system().raises() {
        // Hidden by Run in the background or a --background start, as when the notification-area icon's Quit asks.
        if window_hidden() {
            ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
        }
        ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
        ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
    } else {
        ctx.send_viewport_cmd(egui::ViewportCommand::RequestUserAttention(egui::UserAttentionType::Critical));
    }
}

/// Room a top bar or a dock takes from the screen, in logical pixels.
#[cfg_attr(windows, allow(dead_code))]
const PANELS: f32 = 48.0;

/// The window's smallest size where the screen has room for it, in logical pixels.
#[cfg_attr(windows, allow(dead_code))]
const SMALLEST: egui::Vec2 = egui::vec2(1000.0, 640.0);

/// The smallest size, and the size to change to when the window is bigger than the room the screen
/// leaves, from the monitor's size. All in logical pixels, which are points at zoom 1. A small
/// screen at a high scaling (1366x768 at 125% has 614 of height) keeps the whole window on it.
#[cfg_attr(windows, allow(dead_code))]
pub(crate) fn fitted(monitor: egui::Vec2, inner: egui::Vec2) -> (egui::Vec2, Option<egui::Vec2>) {
    let room = egui::vec2(monitor.x, (monitor.y - PANELS).max(monitor.y / 2.0));
    let smallest = SMALLEST.min(room);
    let size = inner.min(room);
    (smallest, (size != inner).then_some(size))
}

/// Linux knows the screen only once the window is on it, so the first and smallest sizes are fitted
/// to the monitor then, once.
#[cfg(target_os = "linux")]
fn fit_to_monitor(ctx: &egui::Context) {
    let id = egui::Id::unique("window-fitted-to-monitor");
    if ctx.data(|d| d.get_temp::<bool>(id)).is_some() {
        return;
    }
    let (monitor, inner, maximized) = ctx.input(|i| {
        let viewport = i.viewport();
        (viewport.monitor_size, viewport.inner_rect, viewport.maximized == Some(true))
    });
    let (Some(monitor), Some(inner)) = (monitor, inner) else { return };
    let zoom = ctx.zoom_factor();
    let (smallest, size) = fitted(monitor * zoom, inner.size() * zoom);
    ctx.send_viewport_cmd(egui::ViewportCommand::MinInnerSize(smallest / zoom));
    if let Some(size) = size.filter(|_| !maximized) {
        ctx.send_viewport_cmd(egui::ViewportCommand::InnerSize(size / zoom));
    }
    ctx.data_mut(|d| d.insert_temp(id, true));
}

/// The Linux window's own work on each frame: a second start's request to come forward, and fitting
/// the window to its screen once that is known.
#[cfg(target_os = "linux")]
pub(crate) fn each_frame(ctx: &egui::Context) {
    if linux::take_show_request() {
        bring_forward(ctx);
    }
    fit_to_monitor(ctx);
}

/// The same picture as the program's file icon, for the window and taskbar.
fn app_icon() -> eframe::egui::IconData {
    let decoder = png::Decoder::new(std::io::Cursor::new(include_bytes!("../assets/icon.png").as_slice()));
    let read = decoder.read_info().ok().and_then(|mut reader| {
        let mut rgba = vec![0; reader.output_buffer_size()?];
        let info = reader.next_frame(&mut rgba).ok()?;
        (info.color_type == png::ColorType::Rgba).then_some(eframe::egui::IconData {
            rgba,
            width: info.width,
            height: info.height,
        })
    });
    read.unwrap_or_default()
}

/// Debug lines worth keeping with ARK_HUB_FRAME_LOG=1: egui's, eframe's and wgpu's own, not
/// wgpu_hal's or naga's, which dump whole shaders (about 600 lines at a start).
fn debug_wanted(target: &str) -> bool {
    target
        .split("::")
        .next()
        .is_some_and(|root| ["egui", "eframe", "wgpu"].contains(&root))
}

/// Sends warnings from egui and wgpu (and with ARK_HUB_FRAME_LOG=1, their debug lines) to hub.log.
struct HubLog;

impl log::Log for HubLog {
    fn enabled(&self, meta: &log::Metadata) -> bool {
        meta.level() <= log::Level::Warn || ui::frame_log() && debug_wanted(meta.target())
    }

    fn log(&self, record: &log::Record) {
        if !self.enabled(record.metadata()) {
            return;
        }
        use std::collections::HashMap;
        use std::time::{Duration, Instant};
        // A warning repeated every frame would otherwise fill the log, so each is written once a minute.
        static SEEN: std::sync::Mutex<Option<HashMap<String, Instant>>> = std::sync::Mutex::new(None);
        let text = format!("{} {}: {}", record.level(), record.target(), record.args());
        let mut seen = engine::lock(&SEEN);
        let seen = seen.get_or_insert_with(HashMap::new);
        if seen.get(&text).is_some_and(|at| at.elapsed() < Duration::from_secs(60)) {
            return;
        }
        if seen.len() > 500 {
            seen.retain(|_, at| at.elapsed() < Duration::from_secs(60));
        }
        seen.insert(text.clone(), Instant::now());
        let level = match record.level() {
            log::Level::Error => engine::LogLevel::Error,
            log::Level::Warn => engine::LogLevel::Warning,
            log::Level::Info => engine::LogLevel::Info,
            log::Level::Debug | log::Level::Trace => engine::LogLevel::Debug,
        };
        engine::write_app_log_as(level, "render", &text);
    }

    fn flush(&self) {}
}

/// How many llvmpipe rasterizer threads to use by default for `logical_cpus`.
/// Capped at 4 (empirically optimal: cuts median frame time ~24% over 2 threads without the
/// barrier/wakeup jitter of 6-8 threads) and stays well within one NUMA socket/processor group.
pub(crate) fn llvmpipe_threads_for(logical_cpus: usize) -> usize {
    (logical_cpus / 2).clamp(2, 4)
}

pub(crate) fn llvmpipe_threads() -> usize {
    let cpus = std::thread::available_parallelism().map_or(2, std::num::NonZeroUsize::get);
    llvmpipe_threads_for(cpus)
}

/// Mesa left to itself picks its Direct3D driver, which is WARP again, and a thread per CPU.
#[cfg(windows)]
fn mesa_settings() {
    let threads = llvmpipe_threads().to_string();
    for (key, value) in [
        ("GALLIUM_DRIVER", "llvmpipe"),
        ("LP_NUM_THREADS", threads.as_str()),
        ("MESA_NO_ERROR", "1"),
    ] {
        if std::env::var_os(key).is_none() {
            std::env::set_var(key, value);
        }
    }
}

/// Longest the app waits for Mesa before its first window: longer than that with nothing on
/// screen looks like the app didn't start.
#[cfg(windows)]
const MESA_WAIT: std::time::Duration = std::time::Duration::from_secs(30);

/// Tells the person something there is no window to show in: a message box on Windows. Linux never
/// shows one, as it would need the display that may be what failed: there it goes to stderr and
/// hub.log, and the window shows its own banners.
pub(crate) fn tell(text: &str) {
    #[cfg(windows)]
    drop(rfd::MessageDialog::new().set_title("Ark Server Hub").set_description(text).show());
    #[cfg(not(windows))]
    {
        eprintln!("{text}");
        engine::write_app_log("app", text);
    }
}

/// The revision this build was made from, in a form tools/package.py finds in the program file.
/// Kept by `black_box` in `main` (not `#[used]`), so `ark-server-hubctl` doesn't link a second copy.
const BUILD_ID: &str = concat!("ark-server-hub-build-id=", env!("HUB_GIT_HASH"), ";");

fn panic_hook(
    window_thread: std::thread::ThreadId,
    previous: host_runtime::PanicHook,
    background: std::sync::Arc<crate::notices::BackgroundFailures>,
) -> host_runtime::PanicHook {
    host_runtime::panic_hook(
        window_thread,
        ("desktop::main", main as *const () as usize),
        crash::noted,
        previous,
        background,
    )
}

/// What draws the window.
#[cfg_attr(not(windows), allow(dead_code))]
struct Drawing {
    directx: bool,
    /// Before Mesa took its place.
    wanted_directx: bool,
    /// Mesa from the zip or the download.
    bundled: bool,
    /// Software drawing is expected before the window opens (Mesa or DX12 WARP).
    software_expected: bool,
    /// An earlier start, or this PC, already said OpenGL doesn't work.
    remembered: bool,
    force_warp: bool,
}

/// Picks it, loading Mesa where that is the one. `beside` is an opengl32.dll beside the exe.
#[cfg(windows)]
fn choose_renderer(started: &Given, beside: bool) -> Drawing {
    let Given {
        screenshot,
        directx,
        opengl,
        no_mesa,
        ..
    } = started;
    let (directx, opengl, no_mesa) = (*directx, *opengl, *no_mesa);
    // Saves failing with OpenGL and starting again at every launch once a server is known to lack it,
    // or when Remote Desktop or a missing graphics card already says OpenGL is only 1.1.
    let choosing = !directx && !opengl && !beside && screenshot.is_none();
    let remembered = choosing && config::Config::wants_directx();
    let detected = if choosing && !remembered {
        process::no_graphics_card()
    } else {
        None
    };
    let remembered = remembered || detected.is_some();
    let force_warp = std::env::var_os("ARK_HUB_FORCE_WARP").is_some();
    let directx = directx || remembered || force_warp;
    let wanted_directx = directx;
    // Where DirectX has no graphics card to use, Windows would draw the window on the CPU (WARP).
    // Mesa does that about ten times faster, so once the app has downloaded it (see mesa.rs), or
    // someone has put it in a `mesa` folder beside the exe, it is loaded then, and only then: a PC
    // with a graphics card never gets it. ARK_HUB_FORCE_MESA is for measuring it on such a PC.
    let force_mesa = std::env::var_os("ARK_HUB_FORCE_MESA").is_some();
    // Cached so DXGI + D3D12CreateDevice is probed at most once across fetch, replace and option checks.
    let mut card: Option<Option<String>> = None;
    let mut has_directx_card = || card.get_or_insert_with(process::directx_graphics_card).is_some();
    // The first start without a graphics card fetches Mesa before the window, so it draws this
    // start rather than the next. Past the wait the window opens without it, as before.
    let first = fetches_mesa_first(
        screenshot.is_none() && !beside && !no_mesa,
        mesa::found().is_some(),
        directx,
        force_warp,
        &mut has_directx_card,
    );
    if first {
        if let mesa::Fetch::Downloading(_) | mesa::Fetch::Unpacking = mesa::fetch_and_wait(ui::redraw::wake, Some(MESA_WAIT)) {
            engine::write_app_log(
                "app",
                &format!(
                    "Mesa isn't downloaded after {} seconds, so the window opens without it for now and the download carries on.",
                    MESA_WAIT.as_secs()
                ),
            );
        }
    }
    let found = mesa::found()
        .filter(|_| !beside && !no_mesa)
        .filter(|_| mesa_replaces_directx(directx, force_warp, force_mesa, &mut has_directx_card));
    let bundled = found.is_some_and(|found| {
        // Set before Mesa is loaded, as it reads them once.
        mesa_settings();
        let loaded = mesa::load(&found);
        if screenshot.is_none() {
            let why = if force_mesa {
                "ARK_HUB_FORCE_MESA is set"
            } else {
                "DirectX has no graphics card to use here"
            };
            engine::write_app_log(
                "app",
                &match &loaded {
                    Ok(()) => format!("The window is drawn by Mesa from {}, because {why}.", found.dll.display()),
                    Err(error) => format!(
                        "Mesa couldn't be loaded from {}, so the window is drawn without it: {error}",
                        found.dll.display()
                    ),
                },
            );
        }
        loaded.is_ok()
    });
    let directx = directx && !bundled;
    let software_expected = beside || bundled || force_warp || (directx && !has_directx_card());
    if let Some(reason) = detected.as_ref().filter(|_| !bundled) {
        let drawn = card
            .as_ref()
            .and_then(|c| c.as_deref())
            .map_or_else(|| "which Windows draws itself".to_string(), |card| format!("on {card}"));
        engine::write_app_log("app", &format!("The window opens with DirectX, {drawn}, because {reason}."));
    }
    Drawing {
        directx,
        wanted_directx,
        bundled,
        software_expected,
        remembered,
        force_warp,
    }
}

/// Linux draws with OpenGL (glow) only; a Vulkan path would be a renderer test of its own.
#[cfg(not(windows))]
fn choose_renderer(started: &Given, _beside: bool) -> Drawing {
    #[cfg(target_os = "linux")]
    let software_expected = started.software_gl;
    #[cfg(not(target_os = "linux"))]
    let software_expected = {
        let _ = started;
        false
    };
    Drawing {
        directx: false,
        wanted_directx: false,
        bundled: false,
        software_expected,
        remembered: false,
        force_warp: false,
    }
}

/// Says so, and starts a copy that draws it another way. True when there is one.
#[cfg(windows)]
fn window_failed(error: &eframe::Error, given: &[String], started: &Given, drawing: &Drawing, beside: bool) -> bool {
    let Given {
        opengl,
        no_mesa,
        background,
        ..
    } = *started;
    let Drawing {
        directx,
        bundled,
        remembered,
        ..
    } = *drawing;
    let screenshot_mode = started.screenshot.is_some();
    if (bundled || remembered || (!directx && !opengl)) && !screenshot_mode {
        let next: &[&str] = if bundled {
            engine::write_app_log(
                "app",
                &format!("Mesa couldn't draw the window ({error}), so it opens with DirectX."),
            );
            &["--directx", "--no-mesa"]
        } else if remembered {
            engine::write_app_log(
                "app",
                &format!("DirectX couldn't draw the window ({error}), so it tries OpenGL again."),
            );
            config::Config::forget_directx();
            &["--opengl"]
        } else {
            engine::write_app_log(
                "app",
                &format!("OpenGL couldn't draw the window ({error}), so it opens with DirectX."),
            );
            &["--directx"]
        };
        if process::reopen_with(renderer_retry_args(given, false), next) {
            return true;
        }
    }
    engine::write_app_log_as(engine::LogLevel::Error, "app", &format!("The window couldn't open: {error}"));
    // Nothing on this PC can draw the window, as on Windows Server 2016, which has no WARP for
    // DirectX 12. With no window there is no page to show a download on, so Mesa is fetched
    // here, and a new copy opens with it.
    let mut fetch_error = None;
    if !screenshot_mode && !beside && !no_mesa && mesa::found().is_none() {
        if !background {
            rfd::MessageDialog::new()
                .set_title("Ark Server Hub")
                .set_description(format!("Ark Server Hub couldn't open its window, because this PC has no graphics card that DirectX or OpenGL can use.\n\nIt can draw the window itself with Mesa, which it downloads now ({}). The window opens when that is done, which can take a few minutes.", process::format_bytes(mesa::DOWNLOAD_SIZE)))
                .show();
        }
        // The fetch started before the window may still be writing Mesa's folder, so it is
        // waited for rather than a second one started there.
        let fetched = match mesa::state() {
            mesa::Fetch::Downloading(_) | mesa::Fetch::Unpacking => match mesa::fetch_and_wait(ui::redraw::wake, None) {
                mesa::Fetch::Ready => Ok(()),
                mesa::Fetch::Failed(why) => Err(why),
                other => Err(format!("it stopped at {other:?}")),
            },
            _ => mesa::fetch_now(),
        };
        match fetched {
            Ok(()) => {
                // `--directx` is where Mesa takes over; the flags that got this copy here are dropped.
                if process::reopen_with(renderer_retry_args(given, true), &["--directx"]) {
                    return true;
                }
            }
            Err(error) => fetch_error = Some(error),
        }
    }
    // Otherwise the app would just not appear. A message box needs no graphics card.
    if !screenshot_mode && !background {
        rfd::MessageDialog::new()
            .set_title("Ark Server Hub")
            .set_level(rfd::MessageLevel::Error)
            .set_description(if beside {
                format!("Ark Server Hub couldn't open its window, with DirectX or OpenGL.\n\n{error}\n\nThe opengl32.dll beside ark-server-hub.exe didn't work. Use opengl32.dll and libgallium_wgl.dll from the x64 folder of Mesa's mingw package, as the README says.")
            } else {
                let fetched = fetch_error.map_or_else(|| "Mesa is on this PC but couldn't draw the window either.".to_string(), |why| format!("Mesa, which can draw the window on a PC with no graphics card, couldn't be downloaded: {why}.\n\nTo add it by hand, make a folder named mesa beside ark-server-hub.exe and put opengl32.dll and libgallium_wgl.dll in it, from the x64 folder of mesa-dist-win's release-mingw package. The README says more."));
                format!("Ark Server Hub couldn't open its window, with DirectX or OpenGL.\n\n{error}\n\n{fetched}")
            })
            .show();
    }
    false
}

/// Starts a copy on X11, then one with software drawing, each once, and otherwise says what failed on
/// stderr and in hub.log: never a message box, which would need the display that just failed.
#[cfg(target_os = "linux")]
fn window_failed(error: &eframe::Error, given: &[String], started: &Given, _drawing: &Drawing, _beside: bool) -> bool {
    linux::cannot_draw(linux::Failure::Window(linux::display(), error.to_string()), given, started)
}

pub fn main() -> eframe::Result {
    #[cfg(target_os = "linux")]
    crate::linux::sealer::set_private_umask();
    let mut given: Vec<_> = std::env::args_os().skip(1).collect();
    if let Err(error) = roots::init(&mut given) {
        eprintln!("Ark Server Hub: {error}");
        std::process::exit(1);
    }
    let given = unicode_arguments(given).unwrap_or_else(|error| {
        eprintln!("Ark Server Hub: {error}");
        std::process::exit(2);
    });
    // Lines still waiting for the log thread are written however main returns.
    let _flush = host_runtime::FlushLogOnExit;
    if log::set_logger(&HubLog).is_ok() {
        log::set_max_level(if ui::frame_log() {
            log::LevelFilter::Debug
        } else {
            log::LevelFilter::Warn
        });
    }
    // Mesa's software OpenGL, dropped beside the exe (see the README), draws the window whatever
    // the PC has, for a small part of what DirectX's WARP costs.
    #[cfg(windows)]
    let beside = mesa::mesa_beside_exe();
    #[cfg(windows)]
    if beside {
        mesa_settings();
    }
    #[cfg(not(windows))]
    let beside = false;
    // An automated screenshot run has nobody to close a message box, and opens nothing again.
    let tell = !given.iter().any(|arg| arg == "--screenshot");
    std::panic::set_hook(panic_hook(
        std::thread::current().id(),
        std::panic::take_hook(),
        crate::notices::BACKGROUND_FAILURES.clone(),
    ));
    let started = read_arguments(&given);
    let Given {
        screenshot,
        page,
        preview_size,
        after,
        affinity,
        background,
        activate,
        crashed,
        host,
        ..
    } = started.clone();
    // tools/package.py reads this from the program file to be sure the build matches the revision it packages.
    // black_box keeps the linker from dropping a string nothing else uses.
    std::hint::black_box(BUILD_ID);
    if let Some(pid) = after {
        process::wait_for(pid, std::time::Duration::from_secs(15));
        #[cfg(windows)]
        process::use_all_cpus(affinity);
    }
    // Linux sets no CPU limit on this app, so an earlier copy hands none on.
    #[cfg(not(windows))]
    let _ = affinity;
    let tell_person = |text: &str| self::tell(text);
    #[cfg(target_os = "linux")]
    if background {
        tell_person(&linux::refuse_background());
        host_runtime::flush_log();
        std::process::exit(linux::REFUSED_EXIT);
    }
    let asks = Asks {
        first_instance: &first_instance,
        show_open: &show_open_window,
        reopening: &|| process::lock_held(crash::REOPENING),
        elevated: &process::is_elevated,
        wants_admin: &wants_admin,
        elevate: &process::relaunch_elevated,
        log: &|line| engine::write_app_log("app", line),
        tell: &tell_person,
    };
    if !goes_on(
        Start {
            screenshot: screenshot.is_some(),
            after: after.is_some(),
            activate,
            background,
        },
        &asks,
    ) {
        return Ok(());
    }
    #[cfg(target_os = "linux")]
    {
        linux::before_window(&started);
        if let Err(failure) = linux::preflight() {
            if linux::cannot_draw(failure, &given, &started) {
                return Ok(());
            }
            host_runtime::flush_log();
            std::process::exit(linux::NO_WINDOW_EXIT);
        }
    }
    // A screenshot always comes out the same size.
    let (size, maximized, place) =
        Some(())
            .filter(|()| screenshot.is_none())
            .and_then(|()| last_window())
            .unwrap_or((preview_size, false, None));
    // Put the window back where it was left if that is still on a screen. The
    // place is kept in screen pixels and given in the main screen's units, where a new window starts.
    let scale = process::main_screen_scale();
    // At high DPI the
    // window's first and smallest sizes are kept within the main screen, so a small screen at a
    // high scaling (1366x768 at 125% has 582 points of height) still fits the whole window.
    let room = if screenshot.is_none() { process::main_work_area() } else { None };
    let fit = |[w, h]: [f32; 2]| room.map_or([w, h], |[rw, rh]| [w.min(rw), h.min(rh)]);
    let size = fit(size);
    let place = place
        .filter(|at| process::visible_on_a_screen(*at, [size[0] * scale, size[1] * scale]))
        .map(|[x, y]| [x / scale, y / scale]);
    let mut viewport = eframe::egui::ViewportBuilder::default();
    if let Some(at) = place {
        viewport = viewport.with_position(at);
    }
    #[cfg(target_os = "linux")]
    {
        viewport = viewport.with_app_id(APP_ID);
    }
    let drawing = choose_renderer(&started, beside);
    #[cfg(windows)]
    let Drawing {
        directx,
        bundled,
        force_warp,
        ..
    } = drawing;
    let software_expected = drawing.software_expected;
    // On a server without a graphics card every pixel is drawn by the CPU, so it doesn't open full screen.
    let maximized = maximized && !drawing.wanted_directx;
    // Only Windows changes the wgpu/glow options below.
    #[cfg_attr(not(windows), allow(unused_mut))]
    let mut options = eframe::NativeOptions {
        viewport: viewport
            .with_title("Ark Server Hub")
            // The app draws its own title bar, which also holds the notification bell.
            .with_decorations(false)
            .with_inner_size(size)
            .with_maximized(maximized)
            .with_visible(!background)
            .with_min_inner_size(fit([1000.0, 640.0]))
            // Without it the taskbar and Alt+Tab show the toolkit's own logo.
            .with_icon(app_icon()),
        // Otherwise it opens in the middle of the screen, not wherever Windows puts it.
        centered: place.is_none(),
        #[cfg(windows)]
        renderer: if directx { eframe::Renderer::Wgpu } else { eframe::Renderer::Glow },
        #[cfg(not(windows))]
        renderer: eframe::Renderer::Glow,
        // Both are already off by default; drawing on the CPU makes them costly, so they stay off.
        multisampling: 0,
        depth_buffer: 0,
        // Per-pixel dither noise runs on the CPU for every shaded pixel and hurts RDP compression;
        // kept enabled on real GPUs.
        dithering: !software_expected,
        ..Default::default()
    };
    // Mesa's WGL vsync quantizes slow software frames to DWM's 30 Hz RDP vblank (34 ms -> 67 ms);
    // Windows DWM still composites windowed surfaces tear-free without it. Hardware OpenGL keeps vsync.
    #[cfg(windows)]
    if bundled || beside {
        options.glow_options.vsync = false;
    }
    // wgpu's default hint sets aside big memory blocks up front, which software drawing keeps in RAM.
    #[cfg(windows)]
    if let eframe::egui_wgpu::WgpuSetup::CreateNew(setup) = &mut options.wgpu_options.wgpu_setup {
        // DirectX 12 is the only kind built in, so wgpu looks for nothing else at start.
        setup.instance_descriptor.backends = eframe::wgpu::Backends::DX12;
        // For measuring software drawing on a PC that has a graphics card.
        if force_warp {
            setup.native_adapter_selector = Some(std::sync::Arc::new(|adapters, _| {
                adapters
                    .iter()
                    .find(|a| a.get_info().device_type == eframe::wgpu::DeviceType::Cpu)
                    .cloned()
                    .ok_or_else(|| "no software adapter".to_string())
            }));
        }
        let base = setup.device_descriptor.clone();
        setup.device_descriptor = std::sync::Arc::new(move |adapter| {
            // Before the device is made, so WARP's first workers start on few CPUs. Its pool keeps
            // growing afterwards, so the limit has to stay.
            let base = base(adapter);
            if adapter.get_info().device_type != eframe::wgpu::DeviceType::Cpu {
                return base;
            }
            process::keep_to_few_cpus();
            eframe::wgpu::DeviceDescriptor {
                memory_hints: eframe::wgpu::MemoryHints::MemoryUsage,
                ..base
            }
        });
    }
    // A window surface that keeps going out of date redraws on its own, so each such status is logged.
    #[cfg(windows)]
    let handle = options.wgpu_options.on_surface_status.clone();
    #[cfg(windows)]
    {
        options.wgpu_options.on_surface_status = std::sync::Arc::new(move |status| {
            log::warn!("The window surface reported {status:?}.");
            handle(status)
        });
    }
    let screenshot_mode = screenshot.is_some();
    // winit hands a panic in the window on from `run_native` once its own state is let go of, so by the time it
    // is caught here every lock is free.
    let open = || {
        eframe::run_native(
            "Ark Server Hub",
            options,
            Box::new(move |cc| {
                #[cfg(target_os = "linux")]
                {
                    linux::window_made();
                    linux::look_for_chooser();
                }
                let app = ui::App::new(cc, screenshot, page, crashed, host);
                if background {
                    // eframe shows the window after its first frame whatever it was made with
                    // (epi_integration.rs, post_rendering), and takes this command right after that.
                    cc.egui_ctx.send_viewport_cmd(app.background_command());
                }
                Ok(Box::new(app))
            }),
        )
    };
    let window = crash::Window::new(
        crashed,
        background,
        config::data_dir().join("reopened.txt"),
        &process::reopen_after_crash,
        &tell_person,
    );
    // The Linux desktop only shows what the Hub service does, so a broken window has nothing to wait for.
    #[cfg(target_os = "linux")]
    let window = window.client();
    let Some(result) = (if tell { window.run(open) } else { Some(open()) }) else {
        return Ok(());
    };
    // A start with no such line before it in hub.log ended some other way than the window closing.
    if result.is_ok() && !screenshot_mode {
        engine::write_app_log("app", "Ark Server Hub closed normally.");
    }
    // A server with no graphics card (or Remote Desktop) offers only OpenGL 1.1, which the window
    // can't use. A window can't be made twice in one run, so a new copy draws it with DirectX.
    if let Err(error) = &result {
        #[cfg(target_os = "linux")]
        if linux::lost_display(error) {
            host_runtime::flush_log();
            std::process::exit(linux::LOST_DISPLAY_EXIT);
        }
        if window_failed(error, &given, &started, &drawing, beside) {
            return Ok(());
        }
    }
    result
}

/// How the window is drawn, as the shared screens are told it once the window exists.
pub(crate) struct Drawn {
    /// Every pixel is drawn by the CPU, so the screens animate nothing and redraw only on change.
    pub software: bool,
    /// For the log: what draws it and with how many threads, when that is the CPU.
    pub setup: Option<String>,
    /// DirectX's adapter, when wgpu drew the window (Windows only).
    pub adapter: Option<String>,
    /// That adapter is the CPU (WARP), which Mesa does about ten times faster.
    pub cpu_adapter: bool,
    /// Mesa drew it where DirectX would have, so the next start goes straight there too.
    pub mesa_for_directx: bool,
}

/// Whether an OpenGL renderer string names a CPU/software rasterizer.
fn gl_renderer_is_software(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    ["llvmpipe", "softpipe", "basic render", "swiftshader", "gdi generic"]
        .iter()
        .any(|needle| lower.contains(needle))
        || lower.split(|c: char| !c.is_ascii_alphanumeric()).any(|word| word == "swr")
}

/// OpenGL's renderer draws on the CPU (Mesa llvmpipe/softpipe, WARP via D3D12, SwiftShader, etc.).
fn gl_software(cc: &eframe::CreationContext<'_>) -> bool {
    cc.gl.as_ref().is_some_and(|gl| {
        use eframe::glow::HasContext;
        // SAFETY: the context is current while the app is being made.
        let name = unsafe { gl.get_parameter_string(eframe::glow::RENDERER) };
        gl_renderer_is_software(&name)
    })
}

fn mesa_setup() -> String {
    format!(
        "Mesa llvmpipe with {} drawing threads",
        std::env::var("LP_NUM_THREADS").unwrap_or_default()
    )
}

#[cfg(windows)]
pub(crate) fn drawn(cc: &eframe::CreationContext<'_>) -> Drawn {
    // Only used once OpenGL has failed; on a server with no graphics card Windows then draws in software.
    let adapter = cc.wgpu_render_state.as_ref().map(|state| state.adapter.get_info());
    // Mesa's OpenGL beside the exe draws on the CPU too.
    let mesa = gl_software(cc);
    let cpu_adapter = adapter
        .as_ref()
        .is_some_and(|info| info.device_type == eframe::wgpu::DeviceType::Cpu);
    let software = mesa || cpu_adapter || adapter.as_ref().is_some_and(|info| info.name.contains("Basic Render"));
    let setup = software.then(|| {
        process::device_made();
        if mesa {
            mesa_setup()
        } else {
            format!("WARP, {}", process::WarpCpus::chosen().name())
        }
    });
    Drawn {
        software,
        setup,
        adapter: adapter.map(|info| info.name),
        cpu_adapter,
        mesa_for_directx: mesa && !process::mesa_beside_exe() && std::env::var_os("ARK_HUB_FORCE_MESA").is_none(),
    }
}

/// OpenGL only; the distribution's Mesa may draw it on the CPU (llvmpipe), as in a VM without a GPU.
#[cfg(not(windows))]
pub(crate) fn drawn(cc: &eframe::CreationContext<'_>) -> Drawn {
    let software = gl_software(cc);
    Drawn {
        software,
        setup: software.then(mesa_setup),
        adapter: None,
        cpu_adapter: false,
        mesa_for_directx: false,
    }
}

/// Mesa is here already, beside the exe or fetched, so the screens needn't offer it.
#[cfg(windows)]
pub(crate) fn mesa_present() -> bool {
    process::mesa_beside_exe() || mesa::found().is_some()
}

#[cfg(not(windows))]
pub(crate) fn mesa_present() -> bool {
    false
}

/// The window's handle, for watching whether it is on the desktop after a break (Windows only).
#[cfg(windows)]
fn window_handle(cc: &eframe::CreationContext<'_>) -> Option<isize> {
    use eframe::wgpu::rwh::{HasWindowHandle, RawWindowHandle};
    cc.window_handle().ok().and_then(|handle| {
        if let RawWindowHandle::Win32(window) = handle.as_raw() {
            Some(window.hwnd.get())
        } else {
            None
        }
    })
}

#[cfg(not(windows))]
fn window_handle(_cc: &eframe::CreationContext<'_>) -> Option<isize> {
    None
}

/// The notification-area icon for the window. None in a test run, whose copies are never to be seen.
#[cfg(windows)]
pub(crate) fn tray(cc: &eframe::CreationContext<'_>) -> Option<Tray> {
    if roots::test_run() {
        return None;
    }
    Tray::start(cc.egui_ctx.clone(), window_handle(cc)?)
}

#[cfg(windows)]
pub(crate) use tray::Tray;

/// A minimized window remains reachable from the taskbar if Explorer cannot show a tray icon.
pub(crate) fn background_command(can_hide: bool) -> eframe::egui::ViewportCommand {
    use eframe::egui::ViewportCommand;
    if can_hide {
        ViewportCommand::Visible(false)
    } else {
        ViewportCommand::Minimized(true)
    }
}

/// Linux's window is never hidden, as it refuses --background, so it has no icon.
#[cfg(not(windows))]
pub(crate) enum Tray {}

#[cfg(not(windows))]
impl Tray {
    pub(crate) fn can_hide(&self) -> bool {
        match *self {}
    }

    pub(crate) fn running(&mut self, _count: usize) {
        match *self {}
    }
}

#[cfg(not(windows))]
pub(crate) fn tray(_cc: &eframe::CreationContext<'_>) -> Option<Tray> {
    None
}

/// Gives the crash watch the engine to wait for and the window, so the screens never hold its handle.
pub(crate) fn watch_breaks(engine: &std::sync::Arc<engine::Engine>, cc: &eframe::CreationContext<'_>) {
    crash::watch(engine, window_handle(cc));
}

pub(crate) fn show_in_folder(path: &std::path::Path) {
    #[cfg(windows)]
    let _ = crate::process::explorer().and_then(|mut command| command.arg("/select,").arg(path).spawn());
    #[cfg(not(windows))]
    if let Some(folder) = path.parent() {
        open_path(folder);
    }
}

/// Opens a local file or folder in the platform's file manager.
pub(crate) fn open_path(path: &std::path::Path) {
    let _ = try_open_path(path);
}

pub(crate) fn try_open_path(path: &std::path::Path) -> std::io::Result<std::process::Child> {
    #[cfg(windows)]
    let mut opener = crate::process::explorer()?;
    #[cfg(not(windows))]
    let mut opener = std::process::Command::new("xdg-open");
    opener
        .arg(path)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
}

#[cfg(test)]
mod tests {

    #[test]
    fn background_without_a_tray_keeps_a_taskbar_button() {
        use eframe::egui::ViewportCommand;
        assert_eq!(super::background_command(false), ViewportCommand::Minimized(true));
        assert_eq!(super::background_command(true), ViewportCommand::Visible(false));
    }

    #[test]
    fn llvmpipe_thread_count_scales_within_one_socket() {
        for cpus in [0, 1, 2, 4, 5] {
            assert_eq!(super::llvmpipe_threads_for(cpus), 2, "cpus={cpus}");
        }
        for cpus in [6, 7] {
            assert_eq!(super::llvmpipe_threads_for(cpus), 3, "cpus={cpus}");
        }
        for cpus in [8, 12, 16, 24, 36, 72, 128] {
            assert_eq!(super::llvmpipe_threads_for(cpus), 4, "cpus={cpus}");
        }
    }

    #[test]
    fn gl_software_detects_cpu_renderers_without_flagging_gpus() {
        for software in [
            "llvmpipe (LLVM 19.1.7, 256 bits)",
            "softpipe",
            "D3D12 (Microsoft Basic Render Driver)",
            "Google SwiftShader",
            "SWR (LLVM 15.0.0, 256 bits)",
            "GDI Generic",
        ] {
            assert!(super::gl_renderer_is_software(software), "{software}");
        }
        for hardware in [
            "NVIDIA GeForce RTX 4080/PCIe/SSE2",
            "AMD Radeon RX 7900 XTX",
            "Intel(R) UHD Graphics 770",
            "Mesa Intel(R) Arc(tm) Graphics",
            "SomeGPU-SWRX9000",
        ] {
            assert!(!super::gl_renderer_is_software(hardware), "{hardware}");
        }
    }

    #[test]
    fn the_desktop_file_names_the_window_and_every_icon_size_is_there() {
        let entry = include_str!("../assets/linux/ark-server-hub.desktop");
        let value = |key: &str| {
            entry
                .lines()
                .find_map(|line| line.strip_prefix(key)?.strip_prefix('='))
                .unwrap_or_else(|| panic!("no {key} in the desktop file"))
        };
        assert_eq!(value("StartupWMClass"), super::APP_ID);
        assert_eq!(value("Icon"), super::APP_ID);
        assert_eq!(value("Exec"), "ark-server-hub", "no %U: the app takes no files or links");
        assert_eq!(value("Terminal"), "false");
        assert!(entry.starts_with("[Desktop Entry]\n") && !entry.contains('\r'));
        let icons = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("assets/linux/icons/hicolor");
        for size in [16, 32, 48, 64, 128, 256] {
            let file = icons.join(format!("{size}x{size}/apps/{}.png", super::APP_ID));
            let bytes = std::fs::read(&file).unwrap_or_else(|error| panic!("{}: {error}", file.display()));
            let info = png::Decoder::new(std::io::Cursor::new(bytes)).read_info().unwrap();
            assert_eq!((info.info().width, info.info().height), (size, size), "{}", file.display());
        }
    }

    #[test]
    fn the_package_list_installs_every_desktop_file_and_nothing_else() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        let list = std::fs::read_to_string(root.join("assets/linux/package-files.tsv")).expect("the package list");
        assert!(!list.contains('\r'));
        let mut listed = std::collections::BTreeSet::new();
        for line in list.lines().filter(|line| !line.starts_with('#') && !line.is_empty()) {
            let [source, destination, mode] = line.split('\t').collect::<Vec<_>>()[..] else {
                panic!("not three columns: {line}")
            };
            assert!(root.join(source).is_file(), "{source} is listed but missing");
            assert!(destination.starts_with("share/") && !destination.contains(".."), "{destination}");
            assert_eq!(mode, "0644", "{line}");
            listed.insert(source.to_owned());
        }
        let mut present = std::collections::BTreeSet::new();
        let mut folders = vec![root.join("assets/linux")];
        while let Some(folder) = folders.pop() {
            for entry in std::fs::read_dir(&folder).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    folders.push(path);
                } else if !matches!(path.file_name().and_then(|n| n.to_str()), Some("README.md" | "package-files.tsv")) {
                    present.insert(path.strip_prefix(root).unwrap().to_string_lossy().replace('\\', "/"));
                }
            }
        }
        assert_eq!(listed, present);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn the_linux_desktop_reads_no_hub_settings_at_start() {
        // Neither asks for the settings file, which is the Hub service's on Linux.
        assert_eq!(super::last_window(), None);
        assert!(!super::wants_admin());
    }

    #[test]
    fn the_first_and_smallest_sizes_fit_small_screens_at_high_scaling() {
        use eframe::egui::vec2;
        // 1366x768 at 125% and 1280x800 at 150%, in logical pixels.
        for monitor in [vec2(1366.0, 768.0) / 1.25, vec2(1280.0, 800.0) / 1.5] {
            let (smallest, size) = super::fitted(monitor, vec2(1280.0, 800.0));
            let size = size.expect("the usual first size is too big for it");
            assert!(
                size.x <= monitor.x && size.y <= monitor.y - super::PANELS,
                "{size:?} on {monitor:?}"
            );
            assert!(smallest.x <= size.x && smallest.y <= size.y, "{smallest:?} {size:?}");
        }
        let (smallest, size) = super::fitted(vec2(1920.0, 1080.0), vec2(1280.0, 800.0));
        assert_eq!((smallest, size), (super::SMALLEST, None), "a big screen changes nothing");
    }

    #[test]
    fn a_wayland_window_asks_for_attention_rather_than_raising_itself() {
        use super::WindowSystem;
        use eframe::egui::{UserAttentionType, ViewportCommand, ViewportId};
        let commands = |system| {
            super::pretend_window_system(Some(system));
            let ctx = eframe::egui::Context::default();
            let mut output = ctx.run_ui(Default::default(), |ui| super::bring_forward(ui.ctx()));
            output.textures_delta.clear();
            super::pretend_window_system(None);
            // A new context also sets its theme, which is none of this.
            let commands = &output.viewport_output[&ViewportId::ROOT].commands;
            commands
                .iter()
                .filter(|command| !matches!(command, ViewportCommand::SetTheme(_)))
                .cloned()
                .collect::<Vec<_>>()
        };
        for system in [WindowSystem::Windows, WindowSystem::X11] {
            assert_eq!(commands(system), [ViewportCommand::Minimized(false), ViewportCommand::Focus]);
            assert!(system.keeps_on_top() && system.places());
        }
        assert_eq!(
            commands(WindowSystem::Wayland),
            [ViewportCommand::RequestUserAttention(UserAttentionType::Critical)]
        );
        let wayland = WindowSystem::Wayland;
        assert!(!wayland.keeps_on_top() && !wayland.places() && !wayland.raises());
    }
    #[test]
    fn the_real_hook_waits_for_nobody_while_the_window_holds_every_lock() {
        use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
        use std::sync::Arc;
        use std::time::{Duration, Instant};
        let engine = crate::engine::Engine::new(
            crate::config::Config {
                no_save: true,
                ..Default::default()
            },
            false,
        );
        let (reopened, after_hook) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
        let (held, counted, seen) = (engine.clone(), reopened.clone(), after_hook.clone());
        // The harness's own hook goes on being used, and is put back.
        let before: Arc<crate::host_runtime::PanicHook> = Arc::new(std::panic::take_hook());
        let chained = before.clone();
        let (ready, go) = std::sync::mpsc::channel();
        let window = std::thread::spawn(move || {
            let _ = ready.send(std::thread::current().id());
            std::thread::sleep(Duration::from_millis(200));
            let record = std::env::temp_dir()
                .join(format!("hub-crash-hook-{}", std::process::id()))
                .join("reopened.txt");
            let reopen = |_: bool| counted.fetch_add(1, SeqCst) == 0;
            crate::crash::Window::new(false, false, record, &reopen, &|_| {}).run(|| {
                let _settings = held.config();
                let _live = held.live();
                panic!("a page broke")
            })
        });
        let me = go.recv().unwrap();
        let failures = Arc::new(crate::notices::BackgroundFailures::default());
        let reporter = failures.start(&engine).unwrap();
        let workers_chained = Arc::new(AtomicUsize::new(0));
        let worker_seen = workers_chained.clone();
        let real = super::panic_hook(
            me,
            Box::new(move |info| {
                if std::thread::current().id() == me {
                    seen.fetch_add(1, SeqCst);
                } else {
                    worker_seen.fetch_add(1, SeqCst);
                }
                chained(info);
            }),
            failures.clone(),
        );
        // Only this test's threads reach the real hook.
        let harness = before.clone();
        std::panic::set_hook(Box::new(move |info| {
            let thread = std::thread::current();
            if thread.id() == me || thread.name() == Some("u1 hook test") {
                real(info);
            } else {
                harness(info);
            }
        }));
        // Other threads report their failures while the window is unwinding too.
        let others: Vec<_> = (0..4)
            .map(|_| {
                std::thread::Builder::new()
                    .name("u1 hook test".into())
                    .spawn(|| {
                        std::thread::sleep(Duration::from_millis(200));
                        panic!("another thread broke")
                    })
                    .unwrap()
            })
            .collect();
        let began = Instant::now();
        while !window.is_finished() && began.elapsed() < Duration::from_secs(30) {
            std::thread::sleep(Duration::from_millis(20));
        }
        let finished = window.is_finished();
        others.into_iter().for_each(|other| drop(other.join()));
        drop(std::panic::take_hook());
        std::panic::set_hook(Box::new(move |info| before(info)));
        drop(failures);
        reporter.join().unwrap();
        assert!(finished, "the hook waits for something the window holds");
        assert!(matches!(window.join(), Ok(None::<()>)));
        assert_eq!(
            (after_hook.load(SeqCst), reopened.load(SeqCst)),
            (1, 1),
            "the hook ran to its end, once, and the window was opened again"
        );
        assert_eq!(
            workers_chained.load(SeqCst),
            4,
            "a broken worker's panic still reaches the previous hook"
        );
        assert_eq!(engine.config().servers.len(), engine.live().len(), "with both locks free");
        crate::engine::flush_app_log();
        let log = std::fs::read_to_string(crate::engine::app_log_path()).unwrap_or_default();
        assert!(
            log.contains("Something went wrong on the u1 hook test thread") && log.contains("Stack of that panic, with desktop::main at"),
            "both lines are in hub.log"
        );
    }
}
