//! Service configuration and kernel checks shared by startup and doctor.
use std::fs;
use std::io::{self, ErrorKind};
use std::path::Path;
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

fn weight_command(id: &str, priority: i32) -> io::Result<Command> {
    super::cgroup::unit_name(id).ok_or_else(|| io::Error::new(ErrorKind::InvalidInput, "invalid game instance id"))?;
    // Saved Windows priority indices are stable (process/common.rs). Imported Realtime
    // is capped at High, the highest level available on Linux.
    let weight = match priority {
        1..=3 => "high",
        4 | 5 => "low",
        _ => "normal",
    };
    let mut command = Command::new("/usr/bin/systemctl");
    command.args(["--no-ask-password", "start", &format!("ark-hub-weight-{weight}@{id}.service")]);
    Ok(command)
}

pub(crate) fn apply_weight(id: &str, priority: i32) -> io::Result<()> {
    let mut command = weight_command(id, priority)?;
    let output = bounded_output(&mut command, Duration::from_secs(5))?;
    if output.status.success() {
        Ok(())
    } else {
        Err(io::Error::other(format!(
            "CPU weight helper failed ({}): {}",
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        )))
    }
}

/// For commands with bounded output such as systemctl and the AppArmor label probe.
pub(crate) fn bounded_output(command: &mut Command, timeout: Duration) -> io::Result<Output> {
    let mut child = command
        .env("LC_ALL", "C")
        .env("SYSTEMD_COLORS", "0")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let until = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(_)) => return child.wait_with_output(),
            Ok(None) if Instant::now() < until => std::thread::sleep(Duration::from_millis(10)),
            result => {
                let _ = child.kill();
                let _ = child.wait();
                return result.and(Err(io::Error::new(ErrorKind::TimedOut, "host command did not reply")));
            }
        }
    }
}

const PROFILE: &str = "bwrap-userns-restrict";

fn apparmor(root: &Path) -> Result<String, String> {
    if fs::read_to_string(root.join("sys/module/apparmor/parameters/enabled")).is_ok_and(|value| value.trim() == "N") {
        return Ok("AppArmor is disabled".into());
    }
    match fs::read_to_string(root.join("proc/sys/kernel/apparmor_restrict_unprivileged_userns")) {
        Ok(value) if value.trim() == "0" => return Ok("AppArmor does not restrict unprivileged user namespaces".into()),
        Ok(value) if value.trim() == "1" => {}
        Ok(_) => return Err("unexpected value for kernel.apparmor_restrict_unprivileged_userns".into()),
        Err(error) if error.kind() == ErrorKind::NotFound => {
            return Ok("AppArmor's unprivileged user namespace restriction is unavailable on this kernel".into());
        }
        Err(error) => return Err(format!("couldn't read kernel.apparmor_restrict_unprivileged_userns: {error}")),
    }
    let active = match fs::read_to_string(root.join("sys/kernel/security/apparmor/profiles")) {
        Ok(profiles) => ["bwrap", "unpriv_bwrap"].iter().all(|name| {
            profiles
                .lines()
                .any(|line| line.split_once(" (").is_some_and(|(label, _)| label == *name))
        }),
        // securityfs may be hidden or root-only. The deployed profile attaches to bwrap
        // and stacks unpriv_bwrap inside its namespace, so the runner can check its own label.
        Err(error) if root == Path::new("/") && matches!(error.kind(), ErrorKind::PermissionDenied | ErrorKind::NotFound) => {
            let mut probe = Command::new("/usr/bin/bwrap");
            probe.args([
                "--unshare-user",
                "--ro-bind",
                "/",
                "/",
                "--",
                "/usr/bin/cat",
                "/proc/self/attr/current",
            ]);
            bounded_output(&mut probe, Duration::from_secs(2))
                .is_ok_and(|output| output.status.success() && profile_label(&String::from_utf8_lossy(&output.stdout)))
        }
        Err(_) => false,
    };
    if active {
        Ok(format!("{PROFILE} is loaded"))
    } else {
        Err(format!(
            "AppArmor restricts unprivileged user namespaces and {PROFILE} is missing or could not be verified"
        ))
    }
}

fn profile_label(label: &str) -> bool {
    let (label, _) = label.trim().split_once(" (").unwrap_or((label.trim(), ""));
    let mut profiles = label.split("//&");
    profiles.clone().any(|name| name == "bwrap") && profiles.any(|name| name == "unpriv_bwrap")
}

fn ntsync(root: &Path) -> String {
    let path = root.join("dev/ntsync");
    let device = path.try_exists().unwrap_or(false);
    let module = root.join("sys/module/ntsync").is_dir();
    let usable = device && fs::OpenOptions::new().read(true).write(true).open(path).is_ok();
    let present = |found| if found { "present" } else { "absent" };
    let access = if usable {
        "usable on the host"
    } else if device {
        "present but inaccessible"
    } else {
        "absent"
    };
    format!("/dev/ntsync {access}, ntsync module {}", present(module))
}

fn minimum(root: &Path, file: &str, parse: impl FnOnce(&str) -> Option<u64>, required: u64) -> Result<String, String> {
    let value = fs::read_to_string(root.join(file)).map_err(|error| format!("couldn't read /{file}: {error}"))?;
    match parse(&value) {
        Some(u64::MAX) => Ok("unlimited".into()),
        Some(value) if value >= required => Ok(value.to_string()),
        Some(value) => Err(format!("{value}, needs at least {required}")),
        None => Err(format!("couldn't read the value from /{file}")),
    }
}

fn hard_nofile(limits: &str) -> Option<u64> {
    let hard = limits
        .lines()
        .find_map(|line| line.strip_prefix("Max open files"))?
        .split_whitespace()
        .nth(1)?;
    if hard == "unlimited" {
        Some(u64::MAX)
    } else {
        hard.parse().ok()
    }
}

/// Diagnostics for the current kernel and process. The root argument supports doctor fixtures.
pub fn runner_checks(root: &Path) -> [(&'static str, Result<String, String>); 4] {
    [
        ("synchronization", Ok(ntsync(root))),
        ("bwrap profile", apparmor(root)),
        ("open-file hard limit", minimum(root, "proc/self/limits", hard_nofile, 524288)),
        (
            "vm.max_map_count",
            minimum(root, "proc/sys/vm/max_map_count", |value| value.trim().parse().ok(), 1048576),
        ),
    ]
}

pub(crate) fn runner_preflight() -> Result<Vec<String>, String> {
    runner_checks(Path::new("/"))
        .into_iter()
        .map(|(name, result)| result.map_err(|error| format!("{name}: {error}")))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn saved_priority_selects_only_a_static_helper_unit() {
        for (priority, weight) in [
            (-1, "normal"),
            (0, "normal"),
            (1, "high"),
            (2, "high"),
            (3, "high"),
            (4, "low"),
            (5, "low"),
            (6, "normal"),
        ] {
            let command = weight_command("test-1_A", priority).unwrap();
            assert_eq!(command.get_program(), "/usr/bin/systemctl");
            assert!(command
                .get_args()
                .eq(["--no-ask-password", "start", &format!("ark-hub-weight-{weight}@test-1_A.service")]));
        }
        for id in ["", "--all.service/name", "game@other", "game name"] {
            assert_eq!(weight_command(id, 0).unwrap_err().kind(), ErrorKind::InvalidInput);
        }
    }

    #[test]
    fn verifies_loaded_profiles_and_kernel_minima_from_fixtures() {
        let root = crate::paths::TestDir::new("runner-preflight");
        let write = |path: &str, body: &str| {
            let path = root.join(path);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, body).unwrap();
        };
        let restriction = "proc/sys/kernel/apparmor_restrict_unprivileged_userns";
        let profiles = "sys/kernel/security/apparmor/profiles";
        let limits = "proc/self/limits";
        let maps = "proc/sys/vm/max_map_count";
        assert!(apparmor(&root).is_ok());
        write(restriction, "1\n");
        write(profiles, "other-bwrap (enforce)\nunpriv_bwrap (enforce)\n");
        assert!(apparmor(&root).unwrap_err().contains(PROFILE));
        write(profiles, "bwrap (unconfined)\nunpriv_bwrap (enforce)\n");
        assert!(apparmor(&root).is_ok());
        assert!(profile_label("bwrap//&unpriv_bwrap (enforce)\n"));
        assert!(!profile_label("unconfined\n"));
        write(limits, "Max open files            1024                 524287               files");
        write(maps, "1048575\n");
        let [sync, _, open, map] = runner_checks(&root);
        assert!(sync.1.unwrap().contains("/dev/ntsync absent"));
        assert!(open.1.is_err() && map.1.is_err());
        write("dev/ntsync", "");
        fs::create_dir_all(root.join("sys/module/ntsync")).unwrap();
        write(limits, "Max open files            1024                 unlimited            files");
        write(maps, "1048576\n");
        let [sync, profile, open, map] = runner_checks(&root);
        assert!(sync.1.unwrap().contains("/dev/ntsync usable on the host"));
        assert!(profile.1.is_ok() && open.1.is_ok() && map.1.is_ok());
        write("sys/module/apparmor/parameters/enabled", "N\n");
        assert_eq!(apparmor(&root).unwrap(), "AppArmor is disabled");
    }
}
