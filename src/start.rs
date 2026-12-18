//! Startup decisions and command-line options for the Hub.
use crate::process;
use std::path::PathBuf;

/// Whether the zip's Mesa draws the window: only where DirectX was about to and has no graphics
/// card to use. The card is looked for only then, so the OpenGL path never asks.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn mesa_replaces_directx(directx: bool, force_warp: bool, force_mesa: bool, graphics_card: impl FnOnce() -> bool) -> bool {
    force_mesa || (directx && !force_warp && !graphics_card())
}

/// Whether Mesa is fetched before the window opens: only where it isn't here yet and would then
/// replace DirectX on its own. `allowed` is false for a screenshot run, an opengl32.dll beside the
/// exe and `--no-mesa`. `graphics_card` is asked only when DirectX is about to be used.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn fetches_mesa_first(
    allowed: bool,
    mesa_found: bool,
    directx: bool,
    force_warp: bool,
    graphics_card: impl FnOnce() -> bool,
) -> bool {
    allowed && !mesa_found && mesa_replaces_directx(directx, force_warp, false, graphics_card)
}

/// How this copy was started, as far as it decides whether it runs.
#[derive(Clone, Copy, Default)]
pub(crate) struct Start {
    pub(crate) screenshot: bool,
    /// Started by another copy that is making way for it.
    pub(crate) after: bool,
    pub(crate) activate: bool,
    pub(crate) background: bool,
}

/// What deciding that asks of Windows and the person.
pub(crate) struct Asks<'a> {
    pub(crate) first_instance: &'a dyn Fn() -> bool,
    pub(crate) show_open: &'a dyn Fn() -> bool,
    pub(crate) reopening: &'a dyn Fn() -> bool,
    pub(crate) elevated: &'a dyn Fn() -> bool,
    pub(crate) wants_admin: &'a dyn Fn() -> bool,
    pub(crate) elevate: &'a dyn Fn(bool, bool) -> bool,
    pub(crate) log: &'a dyn Fn(&str),
    pub(crate) tell: &'a dyn Fn(&str),
}

/// Whether this copy goes on to open its window. Two copies would both supervise the same servers and overwrite
/// each other's settings. Asked once, and before elevating, so a copy that is already open is shown without a UAC
/// prompt. The lock is held until this process ends, which the elevated copy waits for.
pub(crate) fn goes_on(start: Start, asks: &Asks<'_>) -> bool {
    if start.screenshot {
        // Leaves the log and other copies alone.
        return true;
    }
    if !(asks.first_instance)() {
        // On restart, the copy this one was waiting for
        // hasn't closed, so this one closes quietly rather than saying the app is already open.
        if start.after && !start.activate {
            (asks.log)("The copy this one replaces didn't close within 15 seconds, so this one closes.");
            return false;
        }
        // A start at login leaves an open copy as it is, hidden or not.
        if start.background || (asks.show_open)() {
            return false;
        }
        if (asks.reopening)() {
            (asks.tell)("Ark Server Hub's window stopped working, so it is closing to open again by itself. It first finishes what is under way, which takes 10 minutes at most, or up to 4 hours more for a restart or an update part way. Servers are looked after meanwhile.");
            return false;
        }
        // Windows keeps a program without administrator rights from showing a window of one that has them (User
        // Interface Privilege Isolation), so a copy that has them does it.
        if !(asks.elevated)() && (asks.wants_admin)() && (asks.elevate)(false, true) {
            return false;
        }
        (asks.tell)("Ark Server Hub is already open.");
        return false;
    }
    if !(asks.elevated)() && (asks.wants_admin)() && (asks.elevate)(start.background, true) {
        return false;
    }
    // Each start names the version so the log shows which build ran.
    // Only here, as a copy that stopped above never ran.
    (asks.log)(&format!(
        "Ark Server Hub {} ({}) is starting.",
        env!("CARGO_PKG_VERSION"),
        env!("HUB_GIT_HASH")
    ));
    true
}

/// What this copy was started with.
#[derive(Clone)]
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) struct Given {
    pub(crate) screenshot: Option<PathBuf>,
    pub(crate) page: Option<String>,
    pub(crate) directx: bool,
    pub(crate) opengl: bool,
    pub(crate) no_mesa: bool,
    pub(crate) preview_size: [f32; 2],
    pub(crate) after: Option<u32>,
    pub(crate) affinity: Option<usize>,
    pub(crate) background: bool,
    pub(crate) activate: bool,
    pub(crate) crashed: bool,
    pub(crate) host: Option<String>,
    /// Started again on X11 after Wayland couldn't draw the window (Linux).
    #[cfg(target_os = "linux")]
    pub(crate) x11: bool,
    /// Started again with LIBGL_ALWAYS_SOFTWARE=1 after OpenGL couldn't draw it (Linux).
    #[cfg(target_os = "linux")]
    pub(crate) software_gl: bool,
}

pub(crate) fn read_arguments(given: &[String]) -> Given {
    let mut args = given.iter().cloned();
    let mut screenshot = None;
    let mut directx = false;
    let mut opengl = false;
    let mut no_mesa = false;
    let mut page = None;
    let mut preview_size = [1280.0, 800.0];
    let mut after = None;
    let mut affinity = None;
    let mut background = false;
    let mut activate = false;
    let mut crashed = false;
    let mut host = None;
    #[cfg(target_os = "linux")]
    let (mut x11, mut software_gl) = (false, false);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            // Read by roots::init, which also strips it; its value is no flag.
            "--data-root" => {
                args.next();
            }
            "--screenshot" => screenshot = args.next().map(PathBuf::from),
            "--page" => page = args.next(),
            // A saved remote host to show, by name or address, or this-pc. Without it the last one shown.
            "--host" => host = args.next(),
            // Set by the copy that found no usable OpenGL.
            "--directx" => directx = true,
            // Set by the copy that DirectX failed in, after it was picked without trying OpenGL.
            "--opengl" => opengl = true,
            // Set by the copy that the zip's Mesa failed in, so this one leaves it alone.
            "--no-mesa" => no_mesa = true,
            // Starts with the window hidden, for running at startup; opening the app again shows it.
            "--background" => background = true,
            // Set by a copy that only elevated this one, so an open copy is shown rather than left alone.
            "--activate" => activate = true,
            // Set by the copy whose window broke.
            "--crashed" => crashed = true,
            // Set by the Linux copy that Wayland couldn't draw in, so this one is on X11 and doesn't go there again.
            #[cfg(target_os = "linux")]
            "--x11" => x11 = true,
            // Set by the Linux copy that OpenGL couldn't draw in, so this one draws in software and stops there.
            #[cfg(target_os = "linux")]
            "--software-gl" => software_gl = true,
            // The copy that is closing to make way for this one.
            "--after" => after = args.next().and_then(|pid| pid.parse().ok()),
            // The CPUs the copy that started this one had before it kept to a few.
            "--affinity" => affinity = args.next().as_deref().and_then(process::parse_affinity),
            // Checks how a page fits a given window, as in `--size 1000x640`.
            "--size" => {
                let size = args
                    .next()
                    .and_then(|text| text.split_once('x').and_then(|(w, h)| Some([w.parse().ok()?, h.parse().ok()?])));
                preview_size = size.unwrap_or(preview_size);
            }
            _ => {}
        }
    }
    Given {
        screenshot,
        page,
        directx,
        opengl,
        no_mesa,
        preview_size,
        after,
        affinity,
        background,
        activate,
        crashed,
        host,
        #[cfg(target_os = "linux")]
        x11,
        #[cfg(target_os = "linux")]
        software_gl,
    }
}

#[cfg(any(all(feature = "desktop", any(windows, target_os = "linux")), test))]
pub(crate) fn renderer_retry_args(given: &[String], replace_renderer: bool) -> Vec<&str> {
    let mut kept = Vec::new();
    let mut args = given.iter().map(String::as_str);
    while let Some(arg) = args.next() {
        if crate::roots::desktop_option_takes_value(arg) || arg == crate::roots::DATA_ROOT_ARG {
            // Moving or dropping a value can turn a token such as --data-root into a flag.
            // Omit missing pairs too, so the new --after or renderer flag cannot become a value.
            if let Some(value) = args.next() {
                kept.extend([arg, value]);
            }
        } else if !replace_renderer || !matches!(arg, "--opengl" | "--directx") {
            kept.push(arg);
        }
    }
    kept
}

#[cfg(any(feature = "desktop", test))]
pub(crate) fn unicode_arguments(given: Vec<std::ffi::OsString>) -> Result<Vec<String>, &'static str> {
    given
        .into_iter()
        .map(|arg| arg.into_string().map_err(|_| "A command-line argument is not valid Unicode."))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::{fetches_mesa_first, goes_on, mesa_replaces_directx, Asks, Start};
    use std::cell::RefCell;

    #[test]
    fn renderer_retry_keeps_a_data_root_token_inside_its_option() {
        let given = ["--size", "--data-root", "X"].map(str::to_owned);
        for replace in [false, true] {
            let retry: Vec<_> = super::renderer_retry_args(&given, replace)
                .into_iter()
                .map(std::ffi::OsString::from)
                .collect();
            assert!(!crate::roots::has_root_option(&retry));
        }
        let given = [
            "--page",
            "--directx",
            "--size",
            "--data-root",
            "X",
            "--opengl",
            "--background",
            "--after",
        ]
        .map(str::to_owned);
        let retry: Vec<_> = super::renderer_retry_args(&given, true)
            .into_iter()
            .map(std::ffi::OsString::from)
            .collect();
        assert!(!crate::roots::has_root_option(&retry));
        assert!(!retry.contains(&"--after".into()), "the relaunch appends its own --after");
        let retry: Vec<_> = retry.into_iter().map(|arg| arg.into_string().unwrap()).collect();
        let parsed = super::read_arguments(&retry);
        assert_eq!(parsed.page.as_deref(), Some("--directx"));
        assert_eq!(parsed.preview_size, [1280.0, 800.0]);
        assert!(parsed.background && !parsed.opengl && !parsed.directx);
    }

    #[test]
    fn a_non_unicode_argument_gets_a_clear_error() {
        #[cfg(windows)]
        let invalid = {
            use std::os::windows::ffi::OsStringExt;
            std::ffi::OsString::from_wide(&[0xd800])
        };
        #[cfg(unix)]
        let invalid = {
            use std::os::unix::ffi::OsStringExt;
            std::ffi::OsString::from_vec(vec![0xff])
        };
        assert_eq!(
            super::unicode_arguments(vec![invalid]),
            Err("A command-line argument is not valid Unicode.")
        );
    }

    /// What the start of a copy does, in order: (whether it goes on, what it asked for and said).
    fn started(
        start: Start,
        first: bool,
        shown: bool,
        reopening: bool,
        (elevated, wants_admin, agreed): (bool, bool, bool),
    ) -> (bool, Vec<String>) {
        let done = RefCell::new(Vec::new());
        let did = |what: String| done.borrow_mut().push(what);
        let asks = Asks {
            first_instance: &|| first,
            show_open: &|| {
                did("show".into());
                shown
            },
            reopening: &|| reopening,
            elevated: &|| elevated,
            wants_admin: &|| wants_admin,
            elevate: &|background, activate| {
                did(format!("elevate {background} {activate}"));
                agreed
            },
            log: &|line| {
                did(if line.contains("is starting") {
                    "starting".into()
                } else {
                    "log".into()
                })
            },
            tell: &|text| {
                did(if text.contains("open again by itself") {
                    "reopening".into()
                } else {
                    "already open".into()
                })
            },
        };
        let on = goes_on(start, &asks);
        (on, done.into_inner())
    }

    const PLAIN: (bool, bool, bool) = (false, false, false);
    const ADMIN: (bool, bool, bool) = (false, true, true);

    #[test]
    fn a_hidden_window_of_an_administrator_copy_is_shown_by_one() {
        let click = Start::default();
        assert_eq!(
            started(click, false, false, false, ADMIN),
            (false, vec!["show".to_string(), "elevate false true".into()]),
            "a double click on the normal shortcut"
        );
        assert_eq!(
            started(click, false, true, false, ADMIN),
            (false, vec!["show".to_string()]),
            "it was shown without asking"
        );
        assert_eq!(
            started(click, false, false, false, (false, true, false)),
            (false, vec!["show".to_string(), "elevate false true".into(), "already open".into()]),
            "they said no"
        );
        assert_eq!(
            started(click, false, false, false, (true, true, true)),
            (false, vec!["show".to_string(), "already open".into()]),
            "the copy with the rights asks no more"
        );
        assert_eq!(
            started(click, false, false, false, PLAIN),
            (false, vec!["show".to_string(), "already open".into()]),
            "administrator mode is off"
        );
        assert_eq!(
            started(Start { background: true, ..click }, false, false, false, ADMIN),
            (false, Vec::new()),
            "a start at login reveals nothing"
        );
        // The elevated copy waited for the one that only started it, and shows the open one all the same.
        assert_eq!(
            started(
                Start {
                    after: true,
                    activate: true,
                    ..click
                },
                false,
                true,
                false,
                (true, true, true)
            ),
            (false, vec!["show".to_string()])
        );
        assert_eq!(
            started(Start { after: true, ..click }, false, true, false, PLAIN),
            (false, vec!["log".to_string()]),
            "and a replaced copy that stays open is left alone"
        );
    }

    #[test]
    fn a_second_copy_says_that_the_first_is_reopening() {
        assert_eq!(
            started(Start::default(), false, false, true, ADMIN),
            (false, vec!["show".to_string(), "reopening".into()]),
            "no UAC prompt for a window that is gone"
        );
    }

    #[test]
    fn only_a_copy_that_runs_says_it_is_starting() {
        let click = Start::default();
        assert_eq!(started(click, true, false, false, PLAIN), (true, vec!["starting".to_string()]));
        assert_eq!(
            started(click, true, false, false, ADMIN),
            (false, vec!["elevate false true".to_string()]),
            "the elevated copy says it"
        );
        assert_eq!(
            started(Start { background: true, ..click }, true, false, false, ADMIN),
            (false, vec!["elevate true true".to_string()])
        );
        assert_eq!(
            started(click, true, false, false, (false, true, false)),
            (true, vec!["elevate false true".to_string(), "starting".into()]),
            "they said no, so this one runs"
        );
        for shown in [false, true] {
            let (on, done) = started(click, false, shown, false, PLAIN);
            assert!(!on && !done.contains(&"starting".to_string()));
        }
        assert_eq!(
            started(Start { screenshot: true, ..click }, false, false, false, ADMIN),
            (true, Vec::new()),
            "a picture run says and asks nothing"
        );
    }

    #[test]
    fn ui135_the_command_line_is_read_as_before() {
        let read = |line: &str| super::read_arguments(&line.split_whitespace().map(str::to_string).collect::<Vec<_>>());
        let plain = read("--unknown");
        assert_eq!(
            (plain.screenshot, plain.page, plain.preview_size, plain.after, plain.affinity),
            (None, None, [1280.0, 800.0], None, None)
        );
        assert!(![
            plain.directx,
            plain.opengl,
            plain.no_mesa,
            plain.background,
            plain.activate,
            plain.crashed
        ]
        .contains(&true));
        let all = read("--screenshot a.png --page home --directx --opengl --no-mesa --background --activate --crashed --after 12 --affinity f0 --size 1000x640");
        assert_eq!(
            (all.screenshot, all.page.as_deref(), all.preview_size, all.after, all.affinity),
            (Some("a.png".into()), Some("home"), [1000.0, 640.0], Some(12), Some(0xf0))
        );
        assert!(![all.directx, all.opengl, all.no_mesa, all.background, all.activate, all.crashed].contains(&false));
        // Each on its own sets no other.
        for (at, flag) in ["--directx", "--opengl", "--no-mesa", "--background", "--activate", "--crashed"]
            .into_iter()
            .enumerate()
        {
            let one = read(flag);
            let on = [one.directx, one.opengl, one.no_mesa, one.background, one.activate, one.crashed];
            assert_eq!(on.iter().position(|on| *on), Some(at), "{flag}");
            assert_eq!(on.iter().filter(|on| **on).count(), 1, "{flag}");
        }
        assert_eq!(read("--size wide").preview_size, [1280.0, 800.0]);
        assert_eq!(read("--after soon").after, None);
        assert_eq!(read("--screenshot").screenshot, None);
    }

    #[test]
    fn mesa_only_draws_where_directx_would_use_the_cpu() {
        // OpenGL on a graphics card: Mesa stays out, and nothing even looks for the card.
        assert!(!mesa_replaces_directx(false, false, false, || unreachable!()));
        // DirectX with a graphics card, as over Remote Desktop to a gaming PC.
        assert!(!mesa_replaces_directx(true, false, false, || true));
        // DirectX with none, as on a server.
        assert!(mesa_replaces_directx(true, false, false, || false));
        // WARP asked for by name, to measure it.
        assert!(!mesa_replaces_directx(true, true, false, || unreachable!()));
        assert!(mesa_replaces_directx(false, false, true, || unreachable!()));
    }

    #[test]
    fn mesa_is_fetched_first_only_where_directx_would_use_the_cpu() {
        // DirectX with no graphics card and no Mesa yet, as on a server's first start.
        assert!(fetches_mesa_first(true, false, true, false, || false));
        // DirectX with a graphics card.
        assert!(!fetches_mesa_first(true, false, true, false, || true));
        // None of these even look for the card: a screenshot run, an opengl32.dll beside the exe or
        // --no-mesa; Mesa already here; OpenGL; WARP asked for by name.
        assert!(!fetches_mesa_first(false, false, true, false, || unreachable!()));
        assert!(!fetches_mesa_first(true, true, true, false, || unreachable!()));
        assert!(!fetches_mesa_first(true, false, false, false, || unreachable!()));
        assert!(!fetches_mesa_first(true, false, true, true, || unreachable!()));
    }

    #[test]
    fn read_arguments_skips_data_root_and_its_value() {
        let args = ["--data-root", "--background", "--directx"].map(str::to_string);
        let given = super::read_arguments(&args);
        assert!(!given.background);
        assert!(given.directx);
    }

    #[test]
    fn the_host_to_show_is_read_with_its_value() {
        let read = |line: &str| super::read_arguments(&line.split_whitespace().map(str::to_string).collect::<Vec<_>>());
        assert_eq!(read("--host box --background").host.as_deref(), Some("box"));
        assert!(read("--host box --background").background);
        // The name is a value, never a flag: a host called --directx changes no renderer.
        assert!(!read("--host --directx").directx);
        assert_eq!(read("--directx").host, None);
        assert!(crate::roots::desktop_option_takes_value("--host"));
    }
}
