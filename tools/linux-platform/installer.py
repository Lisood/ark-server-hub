"""packaging/linux/install.sh under a real systemd: install, reboot, upgrade, a bad download, a failed start,
rollback and uninstall. Runs as root inside a disposable container started by tools/test_linux_platform.py,
with packaging/linux at /packaging and, for the release-* cases, signed release archives at /artifacts.

The install-* cases build their archives here from /packaging with the stand-in Hub: a copy of python3 named
ark-server-hubd, so /proc/<pid>/exe names its version folder as install.sh expects, which a test-only drop-in
feeds stub.py's Hub on standard input. Its CLI's `verify` passes only archives listed in VERIFIED. The release-* cases install real archives built by tools/package.py:
/artifacts/base (the preceding build), /artifacts/new (this build) and /artifacts/bad (a build whose daemon
refuses to start, as one refusing its settings would), each with SHA256SUMS.txt and SHA256SUMS.txt.minisig.
The cases run in the order given and build on each other; the driver reboots the container between
*-prepare-reboot and *-after-reboot.
"""
import hashlib
import io
import json
import os
import pathlib
import shutil
import subprocess
import sys
import tarfile
import time

import probe
from probe import Skip, expect

HERE = pathlib.Path(__file__).resolve().parent
PACKAGING = pathlib.Path("/packaging")
ARTIFACTS = pathlib.Path("/artifacts")
MINISIGN = pathlib.Path("/tools/minisign_lite.py")
NATIVE = False  # native.py sets it: a real machine keeps its own apparmor_parser
OPT = pathlib.Path("/opt/ark-server-hub")
STATE = pathlib.Path("/var/lib/ark-server-hub")
GAMES = pathlib.Path("/srv/ark-server-hub")
WORK = pathlib.Path("/var/tmp/installer-cases")
VERIFIED = WORK / "verified"
HUB = "ark-server-hub.service"
CASES = {}
ARCH = os.uname().machine

VERIFY = """#!/bin/sh
if [ "$1" = verify ]; then
    grep -qx "$(sha256sum "$2" | cut -d' ' -f1)" {verified} || {{ echo "$2: the signature does not match" >&2; exit 1; }}
    echo "Verified $2"
    exit 0
fi
echo "ark-server-hubctl {version}"
"""


def case(function):
    CASES[function.__name__.replace("_", "-")] = function
    return function


def run(*args, ok=True, timeout=180):
    done = subprocess.run([str(a) for a in args], capture_output=True, text=True, timeout=timeout)
    if ok and done.returncode:
        raise AssertionError(f"{' '.join(map(str, args))} exited {done.returncode}: {(done.stderr or done.stdout).strip()[-600:]}")
    return done


def systemctl(*args):
    return run("systemctl", *args, ok=False).stdout.strip()


def link(name):
    path = OPT / name
    return os.readlink(path) if path.is_symlink() else None


def hub_version():
    """The version folder of the running daemon's program, from /proc."""
    pid = systemctl("show", "--property", "MainPID", "--value", HUB)
    if pid in ("", "0"):
        return None
    target = os.readlink(f"/proc/{pid}/exe")
    if "python" in target:  # the stand-in runs under the interpreter, with its own path as the script
        script = [arg for arg in pathlib.Path(f"/proc/{pid}/cmdline").read_bytes().decode().split("\0") if arg.endswith("/ark-server-hubd")]
        target = os.path.realpath(script[-1])
    return target.removeprefix(str(OPT) + "/").split("/")[0]


def facts():
    return dict(current=link("current"), previous=link("previous"), active=systemctl("is-active", HUB), enabled=systemctl("is-enabled", HUB),
                running=hub_version(), versions=sorted(p.name for p in OPT.iterdir() if not p.is_symlink()) if OPT.is_dir() else [])


def until_active(seconds=30):
    end = time.monotonic() + seconds
    while time.monotonic() < end and systemctl("is-active", HUB) != "active":
        time.sleep(0.2)
    return systemctl("is-active", HUB)


def user_data():
    """Marker files standing for settings, a world and a backup, which no step may change."""
    return {str(p): p.read_text() for p in (STATE / "marker.json", GAMES / "island/world.ark", GAMES / "backups/island-1.zip") if p.exists()}


def plant_user_data():
    for path, text in ((STATE / "marker.json", '{"operator": true}'), (GAMES / "island/world.ark", "world"), (GAMES / "backups/island-1.zip", "backup")):
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(text)


# ---------------------------------------------------------------- stand-in archives

def stand_in(version, hubd=None):
    """An archive as tools/package.py lays it out, with the stand-in Hub and a CLI that trusts VERIFIED."""
    name = f"ark-server-hub-{version}-linux-{ARCH}-headless"
    files = {path.name: path.read_bytes() for path in PACKAGING.iterdir() if path.is_file() and not path.name.startswith("test_")}
    files["ark-server-hubd"] = hubd or pathlib.Path("/usr/bin/python3").resolve().read_bytes()
    files["ark-server-hubctl"] = VERIFY.format(verified=VERIFIED, version=version).encode()
    files["VERSION"], files["ROLE"] = f"{version}\n".encode(), b"headless\n"
    files["FILES.sha256"] = "".join(f"{hashlib.sha256(data).hexdigest()}  {n}\n" for n, data in sorted(files.items())).encode()
    folder = WORK / version
    folder.mkdir(parents=True, exist_ok=True)
    archive = folder / f"{name}.tar.gz"
    with tarfile.open(archive, "w:gz") as tar:
        for member, data in sorted(files.items()):
            info = tarfile.TarInfo(f"{name}/{member}")
            info.size, info.mode = len(data), 0o755 if member in ("ark-server-hubd", "ark-server-hubctl", "install.sh") else 0o644
            tar.addfile(info, io.BytesIO(data))
    digest = hashlib.sha256(archive.read_bytes()).hexdigest()
    # Exercise the same three-file staging path as a release. The fixture CLI
    # checks the archive against VERIFIED independently of the downloaded files.
    (folder / "SHA256SUMS.txt").write_text(f"{digest}  {archive.name}\n")
    (folder / "SHA256SUMS.txt.minisig").write_text("fixture signature\n")
    with VERIFIED.open("a") as file:
        file.write(digest + "\n")
    return archive


def unpack(archive):
    """ARCHIVE unpacked into a folder of its own under WORK (the artifacts are mounted read-only)."""
    target = WORK / "unpacked" / archive.name
    shutil.rmtree(target, ignore_errors=True)
    target.mkdir(parents=True)
    run("tar", "--extract", "--gzip", "--file", archive, "--directory", target)
    return target / archive.name.removesuffix(".tar.gz")


def ready_for_packages():
    """The container has no kernel AppArmor to load profiles into: the parser is a stand-in that records its call."""
    if NATIVE:
        return
    stand_in_parser = pathlib.Path("/usr/local/sbin/apparmor_parser")
    if not stand_in_parser.exists():
        stand_in_parser.write_text("#!/bin/sh\necho \"$@\" >>/var/tmp/apparmor_parser.log\n")
        stand_in_parser.chmod(0o755)


def stand_in_hub():
    """stub.py's Hub on the unit's standard input, for the python3 copy installed as the daemon."""
    script = WORK / "stand-in-hub.py"
    script.write_text((HERE / "stub.py").read_text().replace('if __name__ == "__main__":', "if False:") + "\nhub()\n")
    script.chmod(0o644)
    folder = pathlib.Path(f"/etc/systemd/system/{HUB}.d")
    folder.mkdir(parents=True, exist_ok=True)
    (folder / "50-stand-in.conf").write_text(f"[Service]\nStandardInput=file:{script}\n")


@case
def install_fresh():
    WORK.mkdir(parents=True, exist_ok=True)
    VERIFIED.write_text("")
    ready_for_packages()
    stand_in_hub()
    folder = unpack(stand_in("0.0.1"))
    done = run("bash", folder / "install.sh", "--admin", "other")
    until_active()
    plant_user_data()
    seen = facts() | dict(said=done.stdout.strip().splitlines()[-1], units=sorted(p.name for p in pathlib.Path("/usr/local/lib/systemd/system").glob("ark-*")),
                          cli=os.readlink("/usr/local/bin/ark-server-hubctl"), group="ark-server-hub" in run("id", "-nG", "other").stdout.split())
    return expect(seen, current="0.0.1", previous=None, active="active", enabled="enabled", running="0.0.1", group=True,
                  cli="/opt/ark-server-hub/current/ark-server-hubctl")


@case
def install_prepare_reboot():
    """Nobody logs in after the reboot: the enabled unit alone must bring the Hub back."""
    return expect(facts(), active="active", enabled="enabled")


@case
def install_after_reboot():
    until_active(60)
    sessions = run("loginctl", "list-sessions", "--no-legend", ok=False).stdout.strip()
    return expect(facts() | dict(sessions=sessions, data=user_data()), current="0.0.1", active="active", running="0.0.1", sessions="")


@case
def install_upgrade_with_restart():
    data = user_data()
    archive = stand_in("0.0.2")
    done = run("bash", OPT / "current/install.sh", "--upgrade", archive, "--restart")
    until_active()
    return expect(facts() | dict(data=user_data() == data, said=done.stdout.strip().splitlines()[0], leftovers=sorted(p.name for p in OPT.glob(".*"))),
                  current="0.0.2", previous="0.0.1", active="active", running="0.0.2", data=True, leftovers=[])


@case
def install_bad_download_changes_nothing():
    good = stand_in("0.0.3")
    data = good.read_bytes()
    before = facts()
    seen = {}
    for kind, body in (("truncated", data[: len(data) // 2]), ("corrupt", data[:200] + bytes([data[200] ^ 1]) + data[201:])):
        bad = WORK / kind / good.name
        bad.parent.mkdir(parents=True, exist_ok=True)
        bad.write_bytes(body)
        for name in ("SHA256SUMS.txt", "SHA256SUMS.txt.minisig"):
            shutil.copyfile(good.parent / name, bad.parent / name)
        done = run("bash", OPT / "current/install.sh", "--upgrade", bad, "--restart", ok=False)
        seen[kind] = dict(code=done.returncode, refused="the signature does not match" in done.stderr, unchanged=facts() == before)
    return expect(seen, **{kind: dict(code=1, refused=True, unchanged=True) for kind in ("truncated", "corrupt")})


@case
def install_failed_start_rolls_back():
    data = user_data()
    archive = stand_in("0.0.4", hubd=b"#!/bin/sh\necho 'Ark Server Hub daemon: the settings need a migration this build refuses' >&2\nexit 67\n")
    done = run("bash", OPT / "current/install.sh", "--upgrade", archive, "--restart", ok=False)
    until_active()
    return expect(facts() | dict(code=done.returncode, said=(done.stdout + done.stderr).strip().splitlines()[-2:], data=user_data() == data),
                  code=1, current="0.0.2", previous="0.0.4", active="active", running="0.0.2", data=True)


@case
def install_rollback_to_a_kept_version():
    data = user_data()
    run("bash", OPT / "0.0.1/install.sh", "--restart")
    until_active()
    return expect(facts() | dict(data=user_data() == data), current="0.0.1", previous="0.0.2", active="active", running="0.0.1", data=True)


@case
def install_uninstall_keeps_user_data():
    data = user_data()
    run("bash", OPT / "current/install.sh", "--uninstall")
    seen = dict(opt=OPT.exists(), units=sorted(p.name for p in pathlib.Path("/usr/local/lib/systemd/system").glob("ark-*")), active=systemctl("is-active", HUB),
                cli=os.path.lexists("/usr/local/bin/ark-server-hubctl"), data=user_data() == data and len(data) == 3,
                account=run("getent", "passwd", "arkhub", ok=False).returncode == 0)
    return expect(seen, opt=False, units=[], cli=False, data=True, account=True)


# ---------------------------------------------------------------- release archives (fixture-only on this host)

def release(which, role="headless"):
    found = sorted((ARTIFACTS / which).glob(f"ark-server-hub-*-linux-*-{role}.tar.gz"))
    if not ARTIFACTS.is_dir():
        raise Skip("no release archives: run with --artifacts DIR")
    assert len(found) == 1, f"{ARTIFACTS / which}: {found}"
    return found[0]


def minisign_check(archive):
    """The first-install check INSTALL.md gives, with tools/minisign_lite.py standing in for minisign."""
    folder = archive.parent
    key = unpack_key(archive)
    said = run("python3", "-I", MINISIGN, "verify", key, folder / "SHA256SUMS.txt").stdout.strip()
    done = subprocess.run(["sha256sum", "--check", "--ignore-missing", "SHA256SUMS.txt"], cwd=folder, capture_output=True, text=True)
    assert done.returncode == 0, done.stdout + done.stderr
    return said, done.stdout.strip()


def unpack_key(archive):
    with tarfile.open(archive) as tar:
        name = archive.name.removesuffix(".tar.gz") + "/release-key.pub"
        try:
            data = tar.extractfile(name).read()
        except KeyError:  # the preceding build's archive predates the key file
            data = (ARTIFACTS / "release-key.pub").read_bytes()
    path = WORK / "release-key.pub"
    path.write_bytes(data)
    return path


def journal(lines=6):
    return run("journalctl", "--unit", HUB, "--no-pager", "--output", "cat", "--lines", lines, ok=False).stdout.strip().splitlines()


def until_n0_lands():
    """The units in these archives still set RestrictSUIDSGID=yes, whose seccomp filter refuses the daemon's openat2;
    linux/n0-native sets it to no. Until that merges, a drop-in here (never in an archive) does the same."""
    folder = pathlib.Path(f"/etc/systemd/system/{HUB}.d")
    folder.mkdir(parents=True, exist_ok=True)
    (folder / "50-until-n0.conf").write_text("[Service]\nRestrictSUIDSGID=no\n")


def version_of(archive):
    return archive.name.removeprefix("ark-server-hub-").split("-linux-")[0]


def cli_version():
    return run("/usr/local/bin/ark-server-hubctl", "--version", ok=False).stdout.strip()


@case
def release_first_install_of_the_preceding_build():
    WORK.mkdir(parents=True, exist_ok=True)
    ready_for_packages()
    archive = release("base")
    if os.environ.get("UNTIL_N0") == "1":
        until_n0_lands()
    checked = minisign_check(archive)
    done = run("bash", unpack(archive) / "install.sh", "--admin", "other", ok=False)
    assert done.returncode == 0, (done.stdout + done.stderr).strip().splitlines()[-3:] + journal()
    plant_user_data()
    return expect(facts() | dict(active=until_active(), check=checked, cli=cli_version(), said=done.stdout.strip().splitlines()[-1]),
                  current=version_of(archive), active="active", enabled="enabled", running=version_of(archive))


@case
def release_prepare_reboot():
    release("base")
    return expect(facts(), active="active", enabled="enabled")


@case
def release_after_reboot():
    release("base")
    until_active(60)
    sessions = run("loginctl", "list-sessions", "--no-legend", ok=False).stdout.strip()
    return expect(facts() | dict(sessions=sessions, data=len(user_data())), active="active", sessions="", data=3)


@case
def release_upgrade_to_this_build():
    """The preceding build has no `install.sh --upgrade`: INSTALL.md's first-install check, then the new install.sh."""
    base, new = release("base"), release("new")
    data = user_data()
    checked = minisign_check(new)
    done = run("bash", unpack(new) / "install.sh", "--restart")
    verify = run("/usr/local/bin/ark-server-hubctl", "verify", new, ok=False)
    return expect(facts() | dict(active=until_active(), check=checked, cli=cli_version(), verify=(verify.returncode, verify.stdout.strip() or verify.stderr.strip()),
                                 data=user_data() == data, said=done.stdout.strip().splitlines()[-1]),
                  current=version_of(new), previous=version_of(base), active="active", running=version_of(new), data=True)


@case
def release_bad_downloads_are_refused():
    """Each bad file sits in a folder of its own with SHA256SUMS.txt and its signature, as a download would."""
    seen = {}
    before = facts()
    for folder in sorted(p for p in (ARTIFACTS / "refused").iterdir() if p.is_dir()) if (ARTIFACTS / "refused").is_dir() else []:
        archive = next(folder.glob("*.tar.gz"))
        alone = run("/usr/local/bin/ark-server-hubctl", "verify", archive, ok=False)
        done = run("bash", OPT / "current/install.sh", "--upgrade", archive, "--restart", ok=False)
        seen[folder.name] = dict(verify=alone.returncode, said=alone.stderr.strip(), install=done.returncode, unchanged=facts() == before)
    assert seen, "no refused/ cases among the artifacts"
    for kind, result in seen.items():
        assert result["verify"] == 1 and result["install"] == 1 and result["unchanged"], (kind, result)
    return seen


@case
def release_failed_migration_rolls_back():
    new, bad = release("new"), release("bad")
    data = user_data()
    done = run("bash", OPT / "current/install.sh", "--upgrade", bad, "--restart", ok=False)
    return expect(facts() | dict(active=until_active(), code=done.returncode, said=done.stderr.strip().splitlines()[-3:], data=user_data() == data),
                  code=1, current=version_of(new), previous=version_of(bad), active="active", running=version_of(new), data=True)


@case
def release_rollback_to_the_preceding_build():
    base = release("base")
    data = user_data()
    run("bash", OPT / version_of(base) / "install.sh", "--restart")
    return expect(facts() | dict(active=until_active(), cli=cli_version(), data=user_data() == data),
                  current=version_of(base), active="active", running=version_of(base), data=True)


@case
def release_uninstall_keeps_user_data():
    release("base")
    data = user_data()
    run("bash", OPT / "current/install.sh", "--uninstall")
    seen = dict(opt=OPT.exists(), active=systemctl("is-active", HUB), data=user_data() == data and len(data) == 3,
                units=sorted(p.name for p in pathlib.Path("/usr/local/lib/systemd/system").glob("ark-*")))
    return expect(seen, opt=False, data=True, units=[])


@case
def release_desktop_archive_installs_and_uninstalls():
    desktop = release("new", "desktop")
    headless = release("new")
    data = user_data()
    minisign_check(desktop)
    folder = unpack(desktop)
    same = {name: (folder / name).read_bytes() == (unpack(headless) / name).read_bytes() for name in ("ark-server-hubd", "ark-server-hubctl")}
    folder = unpack(desktop)
    run("bash", folder / "install.sh")
    installed = dict(link=os.readlink("/usr/local/bin/ark-server-hub"), program=(OPT / "current/ark-server-hub").is_file(), active=until_active())
    run("bash", OPT / "current/install.sh", "--uninstall")
    seen = dict(same=same, installed=installed, link_after=os.path.lexists("/usr/local/bin/ark-server-hub"), data=user_data() == data)
    return expect(seen, same=dict.fromkeys(same, True), link_after=False, data=True,
                  installed=dict(link="/opt/ark-server-hub/current/ark-server-hub", program=True, active="active"))


if __name__ == "__main__":
    if sys.argv[1:2] == ["--list"]:
        print(json.dumps(list(CASES)))
    else:
        for name in sys.argv[1:] or CASES:
            probe.report(name, CASES[name])
