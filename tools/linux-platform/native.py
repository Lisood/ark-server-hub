"""packaging/linux/install.sh on a real Ubuntu machine, with Ubuntu's own kernel and AppArmor. Runs as root on a
machine that is thrown away afterwards (.github/workflows/linux-install.yml), never on one that is in use.

    sudo python3 -B tools/linux-platform/native.py ARTIFACTS CASE...

ARTIFACTS is the folder tools/linux-evidence/package/make_artifacts.py writes. The release-* cases are installer.py's
own. The cases build on each other in the workflow's order. The first that doesn't pass, skipped ones included, ends
the run with status 1. Needs an account named `other`, which becomes the Hub's administrator.
"""
import glob
import grp
import hashlib
import json
import os
import pathlib
import pwd
import re
import shutil
import sys

import installer
import probe
from installer import GAMES, HUB, OPT, STATE, WORK, facts, release, run, systemctl, unpack, until_active, user_data, version_of
from probe import expect

HUBCTL = "/usr/local/bin/ark-server-hubctl"
SYSCTL = "kernel.apparmor_restrict_unprivileged_userns"
PROFILE = "/etc/apparmor.d/bwrap-userns-restrict"
BEFORE = WORK / "before.json"
CHECK = pathlib.Path("/opt/ark-hub-sandbox-check")
UNIT = "ark-hub-game@sandbox-check.service"
HERE = pathlib.Path(__file__).resolve().parent
NOBODY = "no-such-account"
# The identity and the sealing key: the Hub writes each once. It writes config.json again whenever it stops.
FIXED = STATE / "host.json", STATE / "sealing.key"
CASES = {}


def case(function):
    CASES[function.__name__.replace("_", "-")] = function
    return function


def listing():
    """Every file and link where the installer or the Hub could leave one. Empty folders in /etc, /opt, /srv and /usr/local don't count."""
    found = {path for name in ("run", "tmp", "var/tmp", "var/lib", "var/log", "var/cache") for path in glob.glob(f"/{name}/*ark*")}
    for root in ("/etc", "/opt", "/srv", "/usr/local"):
        for folder, folders, files in os.walk(root):
            found |= {os.path.join(folder, name) for name in files + [name for name in folders if os.path.islink(os.path.join(folder, name))]}
    return found


@case
def native_packages():
    """The installer names what is missing and changes nothing. Its own apt line must then work on this Ubuntu."""
    WORK.mkdir(parents=True, exist_ok=True)
    before, script = listing(), unpack(release("base")) / "install.sh"
    # The installer looks for this account after the packages and before it changes anything, so it can't install yet.
    done = run("bash", script, "--admin", NOBODY, ok=False)
    line = re.search(r"^  sudo apt install (.+)$", done.stderr, re.M)
    assert done.returncode == 1 and (line or f"no account named {NOBODY}" in done.stderr), (done.returncode, done.stderr.strip())
    assert listing() == before, f"changed {sorted(listing() ^ before)}"
    if line:
        run("env", "DEBIAN_FRONTEND=noninteractive", "apt-get", "install", "--yes", *line[1].split(), timeout=600)
        before = listing()
    BEFORE.write_text(json.dumps(sorted(before)))
    return dict(installed=line and line[1])


@case
def native_doctor():
    """INSTALL.md's last step, as the administrator, and doctor as root. Only root can read the kernel's list of
    profiles. For anyone else doctor runs bwrap and looks at the profile it got."""
    found = {}
    for user in ("root", "other"):
        done = run("sudo", "-u", user, HUBCTL, "doctor", "--json", ok=False)
        checks = {check["name"]: check for check in json.loads(done.stdout)["checks"]}
        failed = [check for check in checks.values() if check["status"] == "fail"]
        assert done.returncode == 0 and not failed, (user, done.returncode, failed)
        if user == "root":  # doctor also passes a machine without the restriction, which would prove nothing here
            expect(checks["bwrap profile"], detail="bwrap-userns-restrict is loaded")
        found[user] = {name: f"{check['status']}: {check['detail']}" for name, check in checks.items()}
    version = run("sudo", "-u", "other", HUBCTL, "version", "--json").stdout
    assert installer.link("current") in version, version
    run("sudo", "-u", "other", HUBCTL, "status", "--json")
    return found


def sandboxed(said):
    """What in_unit.py printed from inside bwrap, when it shows Ubuntu's profile, new process ids and a read-only disk."""
    inside = json.loads(said.splitlines()[-1])
    assert {"bwrap", "unpriv_bwrap"} <= set(inside["label"].split(" (")[0].split("//&")), inside
    assert inside["pid"] < 10 and inside["write"] == "EROFS", inside
    return inside


@case
def native_sandbox():
    """bwrap as the service account while AppArmor restricts user namespaces: on its own, then inside the shipped game
    unit. A copy of bwrap that no profile names is refused, so it is the profile that lets the real one work."""
    restricted = run("sysctl", "--values", SYSCTL).stdout.strip()
    assert restricted == "1", f"{SYSCTL} is {restricted}, so this would prove nothing"
    drop_in = pathlib.Path(f"/run/systemd/system/{UNIT}.d")
    CHECK.mkdir()
    records = STATE / "games"
    made = not records.exists()
    try:
        copy = CHECK / "other-bwrap"
        shutil.copy("/usr/bin/bwrap", copy)
        sandbox = ["--unshare-user", "--unshare-pid", "--ro-bind", "/", "/", "--proc", "/proc", "--dev", "/dev", "--"]

        def works(program):
            return run("sudo", "-u", "arkhub", program, *sandbox, "/usr/bin/true", ok=False)
        run("sysctl", "--write", f"{SYSCTL}=0")
        free = works(copy)
        run("sysctl", "--write", f"{SYSCTL}=1")
        refused = works(copy)
        alone = works("/usr/bin/bwrap")
        seen = dict(copy_unrestricted=free.returncode == 0, copy_restricted=refused.returncode == 0, bwrap=alone.returncode == 0,
                    said=[done.stderr.strip() for done in (free, refused, alone)])
        expect(seen, copy_unrestricted=True, copy_restricted=False, bwrap=True)

        # The unit's own user, mounts and limits, with in_unit.py in the place of the game. What it must not see is there.
        secret, record = STATE / "marker.json", records / "sandbox-check"
        for path in (secret, pathlib.Path("/run/ark-server-hub/control.sock"), pathlib.Path("/run/dbus/system_bus_socket")):
            assert path.exists(), f"{path} is missing, so hiding it would prove nothing"
        if made:  # the Hub makes it at the first launch
            run("sudo", "-u", "arkhub", "mkdir", "--mode", "0700", records)
        run("sudo", "-u", "arkhub", "touch", record)
        for name in ("in_unit.py", "stub.py"):
            shutil.copy(HERE / name, CHECK)
        command = ["/usr/bin/python3", "-B", CHECK / "in_unit.py", systemctl("show", "--property", "MainPID", "--value", HUB), secret, record, *sandbox]
        drop_in.mkdir(parents=True)
        (drop_in / "50-check.conf").write_text("[Service]\nType=oneshot\nExecStart=\nExecStop=\n"
                                               f"ExecStart={' '.join(map(str, command))}\nStandardOutput=file:{CHECK}/said\nStandardError=inherit\n")
        run("systemctl", "daemon-reload")
        done = run("systemctl", "start", UNIT, ok=False)
        said = (CHECK / "said").read_text().strip() if (CHECK / "said").exists() else ""
        assert done.returncode == 0 and said, (done.stderr.strip(), said)
        return seen | dict(unit=sandboxed(said))
    finally:
        run("sysctl", "--write", f"{SYSCTL}=1")
        shutil.rmtree(drop_in, ignore_errors=True)
        run("systemctl", "daemon-reload")
        run("systemctl", "reset-failed", UNIT, ok=False)
        shutil.rmtree(CHECK)
        (records / "sandbox-check").unlink(missing_ok=True)
        if made and records.exists():
            records.rmdir()


@case
def native_upgrade():
    """INSTALL.md's upgrade: the installed copy checks the signed download and installs it."""
    base, new, data = release("base"), release("new"), user_data()
    done = run("bash", OPT / "current/install.sh", "--upgrade", new, "--restart")
    assert "Verified " in done.stdout, done.stdout
    return expect(facts() | dict(active=until_active(), data=len(data) == 3 and user_data() == data, leftovers=[p.name for p in OPT.glob(".*")]),
                  current=version_of(new), previous=version_of(base), active="active", running=version_of(new), data=True, leftovers=[])


def kept():
    """Every path in the two folders that uninstall keeps, with its owner and mode, and the digest of a FIXED one."""
    found = {}
    for path in (p for root in (STATE, GAMES) for p in (root, *root.rglob("*"))):
        info = path.lstat()
        digest = hashlib.sha256(path.read_bytes()).hexdigest() if path in FIXED else None
        found[str(path)] = (info.st_uid, info.st_gid, info.st_mode, digest)
    return found


def leftover_units():
    found = []
    for kind in ("list-units", "list-unit-files"):
        # Asked for every unit, so that an empty answer is a failed query and not a clean machine.
        lines = run("systemctl", kind, "--all", "--plain", "--no-legend", "--no-pager").stdout.splitlines()
        assert lines, f"systemctl {kind} named no unit at all"
        found += [line for line in lines if re.search(r"(^|\s)ark-", line)]
    return found


def leftover_processes():
    pwd.getpwnam("arkhub")  # both are kept, and pgrep finds nothing for an account that is gone
    grp.getgrnam("ark-server-hub")
    done = run("pgrep", "-a", "-u", "arkhub", ok=False)
    assert done.returncode in (0, 1), f"pgrep exited {done.returncode}: {done.stderr.strip()}"
    return done.stdout.splitlines()


@case
def native_uninstall():
    """Nothing the installer or the Hub made is left but what INSTALL.md says is kept, and no user data is gone."""
    # The daemon removes some files as it stops, so the list to keep is taken after a stop.
    run("systemctl", "stop", HUB)
    if not (STATE / "sealing.key").exists():  # the Hub makes it with the first password it saves
        run("sudo", "-u", "arkhub", HUBCTL, "secrets", "new-key", "--discard-unreadable")
    data = kept()
    assert {str(path) for path in FIXED} <= set(data), sorted(data)
    run("systemctl", "start", HUB)
    until_active()
    seen = installer.release_uninstall_keeps_user_data()
    after = kept()
    lost = sorted(path for path in data if after.get(path) != data[path])
    before = set(json.loads(BEFORE.read_text()))
    # Ubuntu 24.04 needs its own bwrap profile enabled. Other programs may use it by now, so it stays.
    allowed = {PROFILE, str(STATE)}
    left = sorted(path for path in listing() - before - allowed if not path.startswith(f"{GAMES}/"))
    if (settings := STATE / "config.json").exists():
        json.loads(settings.read_text())  # the Hub writes it again as it stops, so it need only be whole
    return expect(seen | dict(lost=lost, left=left, gone=sorted(before - listing()), units=leftover_units(), kept=len(data),
                              processes=leftover_processes()),
                  lost=[], left=[], gone=[], units=[], processes=[])


def main():
    if os.geteuid() != 0 or len(sys.argv) < 3:
        sys.exit(__doc__)
    installer.NATIVE = True
    installer.ARTIFACTS = pathlib.Path(sys.argv[1]).resolve()
    installer.MINISIGN = HERE.parent / "minisign_lite.py"
    os.chdir("/")  # the service account can't enter the checkout
    cases = installer.CASES | CASES
    for name in sys.argv[2:]:
        if probe.report(name, cases[name]) != "PASS":
            sys.exit(1)


if __name__ == "__main__":
    main()
