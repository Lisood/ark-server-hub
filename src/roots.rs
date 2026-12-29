//! Resolve the settings and data folders before the Hub starts writing to them.
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::Duration;

pub(crate) const DATA_ROOT_ARG: &str = "--data-root";
const DATA_ROOT_ENV: &str = "ARK_HUB_DATA_ROOT";

struct Roots {
    explicit: Option<PathBuf>,
    settings: PathBuf,
    data: PathBuf,
    test_run: bool,
}

static ROOTS: OnceLock<Roots> = OnceLock::new();

pub(crate) fn desktop_option_takes_value(arg: &str) -> bool {
    matches!(arg, "--screenshot" | "--page" | "--after" | "--affinity" | "--size" | "--host")
}

fn root_options(args: &[OsString]) -> impl DoubleEndedIterator<Item = usize> {
    let mut options = Vec::new();
    let mut args = args.iter().enumerate();
    while let Some((index, arg)) = args.next() {
        match arg.to_str() {
            Some(DATA_ROOT_ARG) => {
                options.push(index);
                args.next();
            }
            // Like start::read_arguments, consume the values of other options.
            Some(arg) if desktop_option_takes_value(arg) => {
                args.next();
            }
            _ => {}
        }
    }
    options.into_iter()
}

#[cfg(test)]
pub(crate) fn has_root_option(args: &[OsString]) -> bool {
    root_options(args).next().is_some()
}

fn resolve(
    args: &[OsString],
    env_root: Option<OsString>,
    test_marker: bool,
    is_test_build: bool,
    defaults: impl FnOnce() -> Result<[PathBuf; 2], String>,
    absolute: impl FnOnce(&Path) -> std::io::Result<PathBuf>,
) -> Result<Roots, String> {
    let mut flag = None;
    for index in root_options(args) {
        let value = args
            .get(index + 1)
            .filter(|value| !value.is_empty())
            .ok_or("--data-root requires a directory")?;
        flag = Some(value.clone());
    }
    if let Some(root) = flag.or_else(|| env_root.filter(|value| !value.is_empty())) {
        let mut root = PathBuf::from(root);
        if !root.is_absolute() {
            root = absolute(&root).map_err(|error| format!("Couldn't resolve the data root: {error}"))?;
        }
        return Ok(Roots {
            settings: root.clone(),
            data: root.clone(),
            explicit: Some(root),
            test_run: is_test_build || test_marker,
        });
    }
    if test_marker {
        return Err("ARK_HUB_TEST_RUN requires --data-root or ARK_HUB_DATA_ROOT".into());
    }
    let [settings, data] = defaults()?;
    Ok(Roots {
        explicit: None,
        settings,
        data,
        test_run: is_test_build,
    })
}

#[cfg(any(feature = "desktop", windows, test))]
fn default_folders(is_test_build: bool) -> [PathBuf; 2] {
    if is_test_build {
        let folder = std::env::temp_dir().join("ArkServerHubTests");
        return [folder.clone(), folder];
    }
    ["APPDATA", "LOCALAPPDATA"].map(|variable| {
        std::env::var_os(variable)
            .map_or_else(|| PathBuf::from("."), PathBuf::from)
            .join("ArkServerHub")
    })
}

#[cfg(feature = "desktop")]
pub(crate) fn init(args: &mut Vec<OsString>) -> Result<(), String> {
    init_with_defaults(args, desktop_folders)
}

/// %APPDATA% and %LOCALAPPDATA% on Windows.
#[cfg(all(feature = "desktop", windows))]
fn desktop_folders() -> Result<[PathBuf; 2], String> {
    Ok(default_folders(cfg!(test)))
}

/// The user's own XDG folders on Linux: never the current folder, and never the Hub service's
/// state folder, which the desktop only reaches through the service.
#[cfg(all(feature = "desktop", not(windows)))]
fn desktop_folders() -> Result<[PathBuf; 2], String> {
    if cfg!(test) {
        return Ok(default_folders(true));
    }
    xdg_folders(
        std::env::var_os("XDG_CONFIG_HOME"),
        std::env::var_os("XDG_STATE_HOME"),
        std::env::var_os("HOME"),
    )
}

/// `$XDG_CONFIG_HOME/ark-server-hub` for settings (the saved remote hosts, their drafts and pins
/// among them) and `$XDG_STATE_HOME/ark-server-hub` for the log and the rest, with `~/.config` and
/// `~/.local/state` where those are unset or not absolute, as the XDG Base Directory spec says.
#[cfg(not(windows))]
fn xdg_folders(config: Option<OsString>, state: Option<OsString>, home: Option<OsString>) -> Result<[PathBuf; 2], String> {
    let absolute = |value: Option<OsString>| value.map(PathBuf::from).filter(|path| path.is_absolute());
    let home = absolute(home);
    let pick = |value: Option<OsString>, under_home: &str, name: &str| {
        absolute(value)
            .or_else(|| home.as_ref().map(|home| home.join(under_home)))
            .map(|base| base.join("ark-server-hub"))
            .ok_or_else(|| {
                format!("Neither {name} nor HOME is an absolute folder, so there is nowhere to keep the settings. Set HOME, or start with --data-root.")
            })
    };
    Ok([
        pick(config, ".config", "XDG_CONFIG_HOME")?,
        pick(state, ".local/state", "XDG_STATE_HOME")?,
    ])
}

#[cfg(feature = "headless")]
pub(crate) fn init_daemon(args: &mut Vec<OsString>) -> Result<(), String> {
    #[cfg(windows)]
    let defaults = || Ok(default_folders(cfg!(test)));
    #[cfg(not(windows))]
    let defaults = || {
        let dir = crate::state_dirs::state_dir()?;
        Ok([dir.clone(), dir])
    };

    init_with_defaults(args, defaults)
}

#[cfg(feature = "headless")]
pub(crate) fn check_daemon_dirs() -> Result<(), String> {
    use std::fs::{self, OpenOptions};
    let [settings, data] = ["APPDATA", "LOCALAPPDATA"].map(folder);
    for folder in [Some(&settings), (data != settings).then_some(&data)].into_iter().flatten() {
        let probe = folder.join(format!(".hub-write-{}", crate::config::new_id()));
        fs::create_dir_all(folder)
            .and_then(|()| OpenOptions::new().write(true).create_new(true).open(&probe))
            .and_then(|file| {
                drop(file);
                fs::remove_file(&probe)
            })
            .map_err(|error| format!("Couldn't use data folder {}: {error}", folder.display()))?;
    }
    Ok(())
}

fn init_with_defaults(args: &mut Vec<OsString>, defaults: impl FnOnce() -> Result<[PathBuf; 2], String>) -> Result<(), String> {
    let roots = resolve(
        args,
        std::env::var_os(DATA_ROOT_ENV),
        std::env::var_os("ARK_HUB_TEST_RUN").is_some_and(|value| !value.is_empty()),
        cfg!(test),
        defaults,
        |path| std::path::absolute(path),
    )?;
    if let Some(root) = &roots.explicit {
        // Main initializes this before spawning threads or child processes.
        std::env::set_var(DATA_ROOT_ENV, root);
        let options: Vec<_> = root_options(args).rev().collect();
        for index in options {
            // Relaunches inherit the absolute root even if the original argument was relative.
            args.drain(index..=index + 1);
        }
    }
    ROOTS.set(roots).unwrap_or_else(|_| unreachable!("roots initialized twice"));
    Ok(())
}

#[cfg(not(test))]
fn current() -> &'static Roots {
    ROOTS.get().expect("roots must be initialized at startup")
}

#[cfg(test)]
fn current() -> &'static Roots {
    ROOTS.get_or_init(|| {
        resolve(
            &[],
            std::env::var_os(DATA_ROOT_ENV),
            false,
            true,
            || Ok(default_folders(true)),
            |path| std::path::absolute(path),
        )
        .expect("resolve test folders")
    })
}

pub(crate) fn folder(variable: &str) -> PathBuf {
    let roots = current();
    match variable {
        "APPDATA" => roots.settings.clone(),
        "LOCALAPPDATA" => roots.data.clone(),
        _ => unreachable!("unknown folder variable"),
    }
}

#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn explicit_root() -> Option<&'static Path> {
    current().explicit.as_deref()
}

pub(crate) fn test_run() -> bool {
    current().test_run
}

pub(crate) struct Waits {
    /// The longest the queue or an update waits for a backup of the server itself.
    pub(crate) backup_wait: Duration,
    /// The longest wait for SaveWorld to finish, inside the graceful shutdown timeout.
    pub(crate) save_wait: Duration,
    /// How long a newly named world file gets to appear before a journal is seen.
    pub(crate) save_new_world_wait: Duration,
    /// The longest wait while the save's journal is still there.
    pub(crate) save_journal_wait: Duration,
    /// The longest an unresponsive console is retried before a save and exit.
    pub(crate) console_wait: Duration,
    /// How long between retries of an unresponsive console.
    pub(crate) console_retry: Duration,
    pub(crate) update_turn_poll: Duration,
    /// The least time the first installation of Update all gets to be ready for players.
    pub(crate) first_ready: Duration,
    /// How long a start waits for another task to let go of the server's folders.
    pub(crate) start_claim_wait: Duration,
    /// How long work after a stop waits for other tasks to let go of the server.
    pub(crate) hold_wait: Duration,
    /// How long work after a stop waits for the server to be marked stopped.
    pub(crate) stopped_wait: Duration,
    /// How long an update before a start waits for the server's own file work.
    pub(crate) busy_wait: Duration,
    pub(crate) start_retry_wait: Duration,
    pub(crate) world_retry_wait: Duration,
    /// How long players are counted down before a plugin change stops their servers.
    pub(crate) plugin_countdown: Duration,
    /// The test override for log polling, which usually depends on the renderer.
    pub(crate) log_follow: Option<Duration>,
}

const REAL: Waits = Waits {
    backup_wait: Duration::from_millis(30 * 60_000),
    save_wait: Duration::from_secs(120),
    save_new_world_wait: Duration::from_secs(30),
    save_journal_wait: Duration::from_secs(240),
    console_wait: Duration::from_secs(60),
    console_retry: Duration::from_millis(3000),
    update_turn_poll: Duration::from_millis(1000),
    first_ready: Duration::from_secs(30 * 60),
    start_claim_wait: Duration::from_secs(30),
    hold_wait: Duration::from_secs(120),
    stopped_wait: Duration::from_secs(120),
    busy_wait: Duration::from_millis(120_000),
    start_retry_wait: Duration::from_millis(20_000),
    world_retry_wait: Duration::from_millis(5000),
    plugin_countdown: Duration::from_secs(300),
    log_follow: None,
};

const TEST: Waits = Waits {
    backup_wait: Duration::from_millis(600),
    save_wait: Duration::from_secs(3),
    save_new_world_wait: Duration::from_secs(2),
    save_journal_wait: Duration::from_secs(4),
    console_wait: Duration::from_secs(2),
    console_retry: Duration::from_millis(100),
    update_turn_poll: Duration::from_millis(100),
    first_ready: Duration::from_secs(2),
    start_claim_wait: Duration::from_secs(3),
    hold_wait: Duration::from_secs(2),
    stopped_wait: Duration::from_secs(4),
    busy_wait: Duration::from_millis(400),
    start_retry_wait: Duration::from_millis(300),
    world_retry_wait: Duration::from_millis(10),
    plugin_countdown: Duration::from_secs(1),
    log_follow: Some(Duration::from_millis(30)),
};

pub(crate) fn waits() -> &'static Waits {
    if test_run() {
        &TEST
    } else {
        &REAL
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn roots(args: &[&str], env_root: Option<&str>, test_marker: bool, is_test_build: bool) -> Result<Roots, String> {
        resolve(
            &args.iter().map(OsString::from).collect::<Vec<_>>(),
            env_root.map(OsString::from),
            test_marker,
            is_test_build,
            || Ok(["settings", "data"].map(PathBuf::from)),
            |path| Ok(Path::new(r"C:\working").join(path)),
        )
    }

    #[cfg(windows)]
    fn shared_root(roots: Roots, path: &str, test_run: bool) {
        let path = Path::new(path);
        assert_eq!(roots.explicit.as_deref(), Some(path));
        assert_eq!(roots.settings, path);
        assert_eq!(roots.data, path);
        assert_eq!(roots.test_run, test_run);
    }

    #[cfg(windows)]
    #[test]
    fn flag_beats_environment_which_beats_os_folders() {
        shared_root(
            roots(&["--data-root", r"C:\flag"], Some(r"C:\env"), false, false).unwrap(),
            r"C:\flag",
            false,
        );
        shared_root(roots(&[], Some(r"C:\env"), false, false).unwrap(), r"C:\env", false);
        let defaults = roots(&["--page", "--data-root"], Some(""), false, false).unwrap();
        assert!(defaults.explicit.is_none());
        assert_eq!(defaults.settings, Path::new("settings"));
        assert_eq!(defaults.data, Path::new("data"));
        assert!(!defaults.test_run);
    }

    #[test]
    fn data_root_flag_needs_a_value_even_with_environment_fallback() {
        for args in [&["--data-root"][..], &["--data-root", ""]] {
            assert_eq!(
                roots(args, Some(r"C:\env"), false, false).err().as_deref(),
                Some("--data-root requires a directory")
            );
        }
    }

    #[cfg(windows)]
    #[test]
    fn test_marker_requires_an_explicit_root() {
        assert_eq!(
            roots(&[], Some(""), true, false).err().as_deref(),
            Some("ARK_HUB_TEST_RUN requires --data-root or ARK_HUB_DATA_ROOT")
        );
        shared_root(roots(&[], Some(r"C:\env"), true, false).unwrap(), r"C:\env", true);
        assert!(roots(&[], None, false, true).unwrap().test_run);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn the_linux_desktop_keeps_its_folders_in_the_users_xdg_folders() {
        let set = |text: &str| Some(OsString::from(text));
        assert_eq!(
            xdg_folders(set("/cfg"), set("/state"), set("/home/ark")),
            Ok([PathBuf::from("/cfg/ark-server-hub"), PathBuf::from("/state/ark-server-hub")])
        );
        // Unset, empty or relative values fall back to the home folder.
        assert_eq!(
            xdg_folders(None, set("relative"), set("/home/ark")),
            Ok([
                PathBuf::from("/home/ark/.config/ark-server-hub"),
                PathBuf::from("/home/ark/.local/state/ark-server-hub")
            ])
        );
        assert_eq!(
            xdg_folders(set(""), set("/state"), set("/home/ark")).unwrap()[0],
            PathBuf::from("/home/ark/.config/ark-server-hub")
        );
        // Never the current folder.
        let none = xdg_folders(None, None, set("ark")).unwrap_err();
        assert!(none.contains("XDG_CONFIG_HOME") && none.contains("--data-root"), "{none}");
        assert!(xdg_folders(set("/cfg"), None, None).unwrap_err().contains("XDG_STATE_HOME"));
    }

    #[cfg(windows)]
    #[test]
    fn relative_root_is_made_absolute_at_startup() {
        shared_root(
            roots(&["--data-root", "--background"], None, true, false).unwrap(),
            r"C:\working\--background",
            true,
        );
    }
}
