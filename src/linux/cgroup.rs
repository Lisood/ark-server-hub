//! The cgroup v2 view of a game (LINUX_RELEASE_PLAN.md "Ownership and shutdown" and "Game units").
//! Each game runs in its own system unit, `ark-hub-game@<instance>.service`. The Proton wrapper,
//! loader, server and Wine's own server process have different PIDs, so "is it empty", "end it"
//! and "who holds this log" ask the unit's cgroup, never one PID, and read `cgroup.procs` rather
//! than walking all of `/proc`.
use super::process::{cgroup_of, fd_holders, read_cgroup_procs, CgroupMembers, LiveProcess};
use std::fs;
use std::io::{self, ErrorKind};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

/// Where systemd mounts the unified hierarchy.
pub const MOUNT: &str = "/sys/fs/cgroup";
const TEMPLATE: &str = "ark-hub-game";

/// The unit name for a game instance, or None for an instance the polkit rule would never let the
/// Hub start (`[A-Za-z0-9_-]{1,64}`, packaging/linux/50-ark-server-hub.rules).
pub fn unit_name(instance: &str) -> Option<String> {
    let allowed = |c: char| c.is_ascii_alphanumeric() || c == '_' || c == '-';
    (!instance.is_empty() && instance.len() <= 64 && instance.chars().all(allowed)).then(|| format!("{TEMPLATE}@{instance}.service"))
}

/// One cgroup, by its directory in the cgroup mount.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct GameCgroup {
    path: PathBuf,
}

impl GameCgroup {
    /// The cgroup at this directory, as for a fixture tree.
    pub fn at(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }

    /// The game unit's cgroup, or None while systemd has none for it: the unit is not active, the
    /// instance could never be started, or this host has no cgroup v2 hierarchy, so no game unit
    /// can run here at all.
    pub fn of_unit(instance: &str) -> io::Result<Option<Self>> {
        Self::of_unit_in(Path::new(MOUNT), instance)
    }

    /// As `of_unit`, under another cgroup mount, such as a fixture tree.
    pub fn of_unit_in(mount: &Path, instance: &str) -> io::Result<Option<Self>> {
        let Some(unit) = unit_name(instance) else { return Ok(None) };
        match fs::symlink_metadata(mount.join("cgroup.controllers")) {
            Ok(_) => {}
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error),
        }
        // Template instances live in the template's own slice; a unit started with Slice= set
        // directly in system.slice is accepted too.
        let slice = format!("system-{}.slice", TEMPLATE.replace('-', "\\x2d"));
        for path in [
            mount.join("system.slice").join(slice).join(&unit),
            mount.join("system.slice").join(&unit),
        ] {
            match fs::symlink_metadata(&path) {
                Ok(meta) if meta.is_dir() => return Ok(Some(Self { path })),
                Ok(_) => {
                    return Err(io::Error::new(
                        ErrorKind::InvalidData,
                        format!("{} is not a cgroup directory", path.display()),
                    ))
                }
                Err(error) if error.kind() == ErrorKind::NotFound => {}
                Err(error) => return Err(error),
            }
        }
        Ok(None)
    }

    /// The cgroup a running process is in.
    pub fn of_process(pid: libc::pid_t) -> io::Result<Self> {
        Ok(Self::at(Path::new(MOUNT).join(cgroup_of(pid)?)))
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The processes directly in it. `hidden` counts members from another PID namespace.
    pub fn members(&self) -> io::Result<CgroupMembers> {
        read_cgroup_procs(&self.path)
    }

    /// Whether it or a cgroup below it holds any process (`cgroup.events`).
    pub fn populated(&self) -> io::Result<bool> {
        let events = fs::read_to_string(self.path.join("cgroup.events"))?;
        events
            .lines()
            .find_map(|line| line.strip_prefix("populated "))
            .map(|value| value.trim() != "0")
            .ok_or_else(|| io::Error::new(ErrorKind::InvalidData, "cgroup.events has no populated line"))
    }

    /// Ok only when it provably holds nobody: no PID, none hidden, and nothing below it. A cgroup
    /// systemd already removed holds nobody either. Anything unreadable refuses.
    pub fn prove_empty(&self) -> Result<(), String> {
        let gone = |error: &io::Error| error.kind() == ErrorKind::NotFound && !self.path.exists();
        let members = match self.members() {
            Ok(members) => members,
            Err(error) if gone(&error) => return Ok(()),
            Err(error) => return Err(format!("its processes couldn't be read: {error}")),
        };
        if let Some(pid) = members.pids.first() {
            return Err(format!("process {pid} still runs in it"));
        }
        if members.hidden > 0 {
            return Err("a process this Hub can't see still runs in it".into());
        }
        match self.populated() {
            Ok(false) => Ok(()),
            Ok(true) => Err("a process still runs below it".into()),
            Err(error) if gone(&error) => Ok(()),
            Err(error) => Err(format!("whether it is empty couldn't be read: {error}")),
        }
    }

    /// Ends every process in it at once through the kernel's own switch (`cgroup.kill`, Linux 5.14),
    /// which also reaches cgroups below it and processes forked meanwhile. The game unit's files
    /// belong to root, as the unit delegates nothing to the Hub, and an older kernel has no switch:
    /// then each listed process is sent SIGKILL through a pidfd instead, which the Hub may do to
    /// the games of its own account. Says how many were sent it then; with `cgroup.kill` the kernel
    /// does not say, and 0 is returned.
    pub fn kill(&self) -> io::Result<usize> {
        // Never created: a cgroup directory without the file is an older kernel's.
        let switch = fs::OpenOptions::new().write(true).open(self.path.join("cgroup.kill"));
        match switch.and_then(|mut switch| std::io::Write::write_all(&mut switch, b"1")) {
            Ok(()) => return Ok(0),
            Err(error) if matches!(error.kind(), ErrorKind::NotFound | ErrorKind::PermissionDenied) && self.path.is_dir() => {}
            Err(error) => return Err(error),
        }
        let check_membership = self.path.starts_with(MOUNT);
        let mut sent = 0;
        for pid in self.members()?.pids {
            if let Some(process) = LiveProcess::open(pid)? {
                if check_membership
                    && process
                        .cgroup()
                        .ok()
                        .flatten()
                        .is_none_or(|cgroup| Path::new(MOUNT).join(cgroup) != self.path)
                {
                    continue;
                }
                sent += usize::from(process.signal(libc::SIGKILL)?);
            }
        }
        Ok(sent)
    }

    /// Its processes that hold `file` open.
    pub fn holders_of(&self, file: &Path) -> io::Result<Vec<libc::pid_t>> {
        let meta = fs::metadata(file)?;
        Ok(fd_holders(&self.members()?.pids, meta.dev(), meta.ino()))
    }
}

/// Decide whether an unanswered probe (`None`) on a restricted game unit should fail closed.
/// Fails closed for the target unit itself or any sibling that may share its install or log.
fn probed_unit_outcome(is_target: bool, answer: Option<bool>, may_hold_log: impl FnOnce() -> Option<bool>) -> Option<bool> {
    match answer {
        Some(found) => Some(found),
        None if is_target => None,
        None => match may_hold_log() {
            Some(false) => Some(false),
            _ => None,
        },
    }
}

/// Who holds `file` open, as the run whose game is `pid` sees it, for telling apart the logs of
/// games that share an install. When that game has a cgroup of its own (its game unit), any of the
/// unit's processes holding the file (Wine's server holds a game's files) counts as `pid`, and
/// processes of sibling cgroups (the other game units) count as themselves; nothing else is read.
/// When the game shares the Hub's own cgroup (a foreground Hub, or a test), each process counts as
/// itself, from a walk of `/proc`. None when nothing can say.
pub fn run_holders(file: &Path, pid: u32) -> Option<Vec<u32>> {
    let meta = fs::metadata(file).ok()?;
    let (device, inode) = (meta.dev(), meta.ino());
    let pid_t = libc::pid_t::try_from(pid).ok()?;
    let own = cgroup_of(libc::pid_t::try_from(std::process::id()).ok()?).ok();
    let theirs = cgroup_of(pid_t).ok();
    let shared = |pids: Vec<libc::pid_t>| Some(pids.into_iter().filter_map(|pid| u32::try_from(pid).ok()).collect());
    let Some(theirs) = theirs.filter(|theirs| Some(theirs) != own.as_ref() && theirs.parent().is_some()) else {
        return shared(fd_holders(&super::process::all_pids().ok()?, device, inode));
    };
    let game = Path::new(MOUNT).join(&theirs);
    let target_install = super::game::unit_instance(&game).and_then(|id| super::game::unit_install_canonical(&id));
    let canonical_file = fs::canonicalize(file).ok();
    let siblings = fs::read_dir(game.parent()?).ok()?;
    let mut found = Vec::new();
    for sibling in siblings
        .filter_map(Result::ok)
        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
    {
        let path = sibling.path();
        let Ok(members) = read_cgroup_procs(&path) else { continue };
        if let Some(sibling_id) =
            super::game::unit_instance(&path).filter(|_| members.pids.iter().copied().any(super::game_probe::restricted))
        {
            let group = GameCgroup::at(path.clone());
            let answer = super::game_probe::ask(&group, super::game_probe::Check::Log(device, inode));
            let holds = probed_unit_outcome(path == game, answer, || {
                super::game::unit_may_hold_log(&sibling_id, target_install.as_deref(), canonical_file.as_deref(), device, inode)
            })?;
            if holds {
                found.push(if path == game {
                    pid
                } else {
                    u32::try_from(*members.pids.first()?).ok()?
                });
            }
            continue;
        }
        let holding = fd_holders(&members.pids, device, inode);
        if path == game {
            if !holding.is_empty() {
                found.push(pid);
            }
        } else {
            found.extend(holding.into_iter().filter_map(|pid| u32::try_from(pid).ok()));
        }
    }
    Some(found)
}

#[cfg(test)]
mod tests {
    //! Fixture only: this container has no systemd, so a fake cgroup tree stands in for the unit's
    //! cgroup. Real `/proc` and short-lived `sleep` children stand in for the game's processes.
    use super::*;
    use crate::paths::TestDir;
    use std::process::{Child, Command};

    fn sleeper() -> Child {
        Command::new("sleep").arg("30").spawn().unwrap()
    }

    fn fake_unit(mount: &Path, instance: &str, pids: &[u32], populated: bool) -> PathBuf {
        fs::create_dir_all(mount).unwrap();
        fs::write(mount.join("cgroup.controllers"), "cpu memory pids\n").unwrap();
        let unit = mount
            .join("system.slice")
            .join("system-ark\\x2dhub\\x2dgame.slice")
            .join(unit_name(instance).unwrap());
        fs::create_dir_all(&unit).unwrap();
        let procs: String = pids.iter().map(|pid| format!("{pid}\n")).collect();
        fs::write(unit.join("cgroup.procs"), procs).unwrap();
        fs::write(unit.join("cgroup.events"), format!("populated {}\nfrozen 0\n", u8::from(populated))).unwrap();
        unit
    }

    #[test]
    fn only_instances_the_polkit_rule_allows_name_a_unit() {
        assert_eq!(unit_name("a1-B_2").as_deref(), Some("ark-hub-game@a1-B_2.service"));
        for bad in ["", "a b", "../x", "a.service", "a/b", &"x".repeat(65)] {
            assert_eq!(unit_name(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn a_unit_is_found_in_its_template_slice_and_none_is_an_inactive_unit() {
        let root = TestDir::new("cgroup-find");
        let mount = root.join("cgroup");
        assert_eq!(
            GameCgroup::of_unit_in(&mount, "a").unwrap(),
            None,
            "no cgroup v2 hierarchy, so no unit"
        );
        let unit = fake_unit(&mount, "a", &[], false);
        assert_eq!(GameCgroup::of_unit_in(&mount, "a").unwrap(), Some(GameCgroup::at(&unit)));
        assert_eq!(
            GameCgroup::of_unit_in(&mount, "b").unwrap(),
            None,
            "systemd removes an inactive unit's cgroup"
        );
        assert_eq!(GameCgroup::of_unit_in(&mount, "../a").unwrap(), None);
        let direct = mount.join("system.slice").join("ark-hub-game@c.service");
        fs::create_dir_all(&direct).unwrap();
        assert_eq!(GameCgroup::of_unit_in(&mount, "c").unwrap(), Some(GameCgroup::at(direct)));
    }

    #[test]
    fn only_a_cgroup_with_no_process_in_or_below_it_proves_empty() {
        let root = TestDir::new("cgroup-empty");
        let mount = root.join("cgroup");
        let empty = GameCgroup::at(fake_unit(&mount, "idle", &[], false));
        assert_eq!(empty.prove_empty(), Ok(()));
        let busy = GameCgroup::at(fake_unit(&mount, "busy", &[42], true));
        assert!(busy.prove_empty().unwrap_err().contains("process 42"));
        let hidden = fake_unit(&mount, "hidden", &[], true);
        fs::write(hidden.join("cgroup.procs"), "0\n").unwrap();
        assert!(GameCgroup::at(&hidden).prove_empty().unwrap_err().contains("can't see"));
        let below = GameCgroup::at(fake_unit(&mount, "below", &[], true));
        assert!(below.prove_empty().unwrap_err().contains("below"));
        let unreadable = fake_unit(&mount, "torn", &[], false);
        fs::remove_file(unreadable.join("cgroup.events")).unwrap();
        assert!(
            GameCgroup::at(&unreadable).prove_empty().is_err(),
            "an unreadable cgroup is not empty"
        );
        assert_eq!(
            GameCgroup::at(mount.join("removed")).prove_empty(),
            Ok(()),
            "a removed cgroup holds nobody"
        );
    }

    #[test]
    fn a_kill_without_cgroup_kill_ends_every_listed_process_through_its_pidfd() {
        let root = TestDir::new("cgroup-kill");
        let mount = root.join("cgroup");
        let (mut a, mut b) = (sleeper(), sleeper());
        let unit = GameCgroup::at(fake_unit(&mount, "kill", &[a.id(), b.id()], true));
        assert_eq!(unit.kill().unwrap(), 2);
        assert!(
            a.wait().unwrap().code().is_none() && b.wait().unwrap().code().is_none(),
            "both were killed"
        );
        // Reaped now: the listed PIDs are stale, so nothing is signalled.
        assert_eq!(unit.kill().unwrap(), 0);
        fs::write(unit.path().join("cgroup.kill"), "").unwrap();
        assert_eq!(unit.kill().unwrap(), 0);
        assert_eq!(
            fs::read_to_string(unit.path().join("cgroup.kill")).unwrap(),
            "1",
            "the kernel's own switch is used"
        );
    }

    #[test]
    fn the_log_owner_is_whichever_member_of_the_unit_holds_it() {
        let root = TestDir::new("cgroup-log");
        fs::create_dir_all(&*root).unwrap();
        let mount = root.join("cgroup");
        let log = root.join("ShooterGame.log");
        fs::write(&log, "log").unwrap();
        // A stand-in for Wine's server process holding the game's log, beside an idle member.
        let mut holder = Command::new("sh")
            .args(["-c", "exec 3<\"$0\"; exec sleep 30"])
            .arg(&log)
            .spawn()
            .unwrap();
        let mut idle = sleeper();
        let unit = GameCgroup::at(fake_unit(&mount, "log", &[idle.id(), holder.id()], true));
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let want = libc::pid_t::try_from(holder.id()).unwrap();
        while unit.holders_of(&log).unwrap() != [want] && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        assert_eq!(unit.holders_of(&log).unwrap(), [want]);
        let other = root.join("other.log");
        fs::write(&other, "").unwrap();
        assert!(unit.holders_of(&other).unwrap().is_empty());
        for child in [&mut holder, &mut idle] {
            child.kill().unwrap();
            child.wait().unwrap();
        }
    }

    #[test]
    fn a_game_in_the_hubs_own_cgroup_is_judged_process_by_process() {
        let root = TestDir::new("cgroup-run-holders");
        fs::create_dir_all(&*root).unwrap();
        let log = root.join("ShooterGame.log");
        fs::write(&log, "log").unwrap();
        let me = std::process::id();
        let held = fs::File::open(&log).unwrap();
        assert!(run_holders(&log, me).unwrap().contains(&me));
        let mut other = sleeper();
        let found = run_holders(&log, other.id()).unwrap();
        assert!(found.contains(&me) && !found.contains(&other.id()), "{found:?}");
        drop(held);
        assert!(!run_holders(&log, me).unwrap().contains(&me));
        assert_eq!(run_holders(&root.join("missing.log"), me), None);
        other.kill().unwrap();
        other.wait().unwrap();
    }

    #[test]
    fn probe_miss_only_fails_closed_for_target_or_shared_install_sibling() {
        assert_eq!(probed_unit_outcome(true, Some(true), || unreachable!()), Some(true));
        assert_eq!(probed_unit_outcome(false, Some(false), || unreachable!()), Some(false));
        // Target unit missing probe always fails closed.
        assert_eq!(probed_unit_outcome(true, None, || Some(false)), None);
        // Sibling sharing the install or with unreadable launch record fails closed.
        assert_eq!(probed_unit_outcome(false, None, || Some(true)), None);
        assert_eq!(probed_unit_outcome(false, None, || None), None);
        // Unrelated starting/stopping sibling does not abort run_holders.
        assert_eq!(probed_unit_outcome(false, None, || Some(false)), Some(false));
    }
}
