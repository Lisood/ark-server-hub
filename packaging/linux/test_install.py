"""Run packaging/linux/install.sh against a temporary root, with stand-ins for every system command.

No systemd, root or real account is needed: python -I packaging/linux/test_install.py (Linux only, as the
installer uses GNU coreutils). packaging/linux/test_units.py runs these cases too.
"""

from pathlib import Path
import hashlib
import os
import shlex
import shutil
import stat
import subprocess
import sys
import tempfile
import unittest

HERE = Path(__file__).resolve().parent
OPT = "opt/ark-server-hub"
LAUNCHER = "share/applications/ark-server-hub.desktop"
UNIT_DIR = "usr/local/lib/systemd/system"
PACKAGES = ["polkitd", "tzdata", "ca-certificates", "lib32gcc-s1", "xvfb", "bubblewrap", "tar", "gzip", "xz-utils",
            "python3", "util-linux", "apparmor-profiles"]
SYSTEM_FILES = {
    "ark-server-hub.service": f"{UNIT_DIR}/ark-server-hub.service",
    "ark-hub-game@.service": f"{UNIT_DIR}/ark-hub-game@.service",
    "ark-hub-weight-low@.service": f"{UNIT_DIR}/ark-hub-weight-low@.service",
    "ark-hub-weight-normal@.service": f"{UNIT_DIR}/ark-hub-weight-normal@.service",
    "ark-hub-weight-high@.service": f"{UNIT_DIR}/ark-hub-weight-high@.service",
    "50-ark-server-hub.rules": "etc/polkit-1/rules.d/50-ark-server-hub.rules",
    "ark-server-hub.conf": "etc/needrestart/conf.d/ark-server-hub.conf",
    "ark-server-hub.sysusers": "usr/local/lib/sysusers.d/ark-server-hub.conf",
    "ark-server-hub.tmpfiles": "usr/local/lib/tmpfiles.d/ark-server-hub.conf",
}

# Each stand-in logs its arguments and keeps what it changes in $STUB.
STUBS = {
    "getent": 'if [ "$1" = initgroups ]; then echo "$2 991 $(cat "$STUB/extra-gids" 2>/dev/null)"; exit 0; fi\n'
              'grep "^$2:" "$STUB/$1" || exit 2',
    "groupadd": 'gid=990; if [ "${@: -1}" = arkhub ]; then gid=991; fi; echo "${@: -1}:x:$gid:" >>"$STUB/group"',
    "useradd": 'echo "${@: -1}:x:991:991:Ark Server Hub:/var/lib/ark-server-hub:/usr/sbin/nologin" >>"$STUB/passwd"',
    "usermod": "",
    "chown": "",
    # Keep the real tmpfiles behavior in a non-root fixture; use the fixture's UID and GID there.
    "systemd-tmpfiles": 'if [ "$(id -u)" = 0 ]; then exec /usr/bin/systemd-tmpfiles "$@"; fi\n'
                        'sed "s/1777 root root/1777 - -/" | /usr/bin/systemd-tmpfiles "$@"',
    "apparmor_parser": '[ ! -e "$STUB/parser-fails" ]',
    "dpkg": 'cat "$STUB/arch"',
    "dpkg-query": 'grep -qx "${@: -1}" "$STUB/installed" || exit 1; printf installed',
    # A start fails while `current` names the version in $STUB/fail-start, as a Hub that refuses its settings would.
    "systemctl": 'case "$1" in show) cat "$STUB/mainpid" ;; list-units) cat "$STUB/games" ;;\n'
                 '  start) [ "$(readlink "$STUB_ROOT/opt/ark-server-hub/current")" != "$(cat "$STUB/fail-start" 2>/dev/null)" ] ;; esac',
}
# The stand-in CLI's `verify` passes only an archive whose SHA-256 is listed in $STUB/signed.
CLI = """#!/bin/sh
if [ "$1" = verify ]; then
    echo "ark-server-hubctl verify $2" >>"$STUB/log"
    dir=$(dirname "$2")
    [ "$(stat -c '%a:%u' "$dir")" = "700:$(id -u)" ] || exit 1
    [ "$(cat "$dir/SHA256SUMS.txt")" = checksums ] && [ "$(cat "$dir/SHA256SUMS.txt.minisig")" = signature ] || exit 1
    grep -qx "$(sha256sum "$2" | cut -d' ' -f1)" "$STUB/signed" || {{ echo "$2: the signature does not match" >&2; exit 1; }}
    if [ -n "$REPLACE_AFTER_VERIFY" ]; then printf changed >"$REPLACE_AFTER_VERIFY"; fi
    echo "Verified $2"
    exit 0
fi
echo '{name} {version} ({build} x86_64-unknown-linux-gnu)'
"""


def payload_names():
    """Every shipped packaging file: the folder less its tests."""
    return sorted(p.name for p in HERE.iterdir() if p.is_file() and not p.name.startswith("test_"))


def write_checksums(folder):
    """FILES.sha256 as tools/package.py writes it: every other file, sorted, in sha256sum's format."""
    names = sorted(p.relative_to(folder).as_posix() for p in folder.rglob("*") if p.is_file() and p.name != "FILES.sha256")
    lines = [f"{hashlib.sha256((folder / n).read_bytes()).hexdigest()}  {n}\n" for n in names]
    (folder / "FILES.sha256").write_text("".join(lines))


@unittest.skipUnless(sys.platform == "linux", "the installer needs Linux and GNU coreutils")
class Installer(unittest.TestCase):
    def setUp(self):
        folder = tempfile.TemporaryDirectory()
        self.addCleanup(folder.cleanup)
        self.tmp = Path(folder.name)
        self.root, self.stub, bin_dir = self.tmp / "root", self.tmp / "stub", self.tmp / "bin"
        for path in (self.root / "proc", self.stub, bin_dir):
            path.mkdir(parents=True)
        for name, body in STUBS.items():
            script = bin_dir / name
            script.write_text(f'#!/bin/bash\necho "{name} $*" >>"$STUB/log"\n{body}\n')
            script.chmod(0o755)
        self.state(passwd="root:x:0:0::/root:/bin/bash\nalice:x:1000:1000::/home/alice:/bin/bash\n",
                   group="root:x:0:\nalice:x:1000:\n", installed="\n".join(PACKAGES) + "\n", arch="amd64\n", mainpid="0\n", games="", log="", signed="")
        self.write(self.root / "etc/os-release", 'NAME="Ubuntu"\nID=ubuntu\nVERSION_ID="24.04"\n')
        self.write(self.root / "usr/share/apparmor/extra-profiles/bwrap-userns-restrict", "profile bwrap\n")
        self.write(self.root / "sys/module/apparmor/parameters/enabled", "Y\n")
        self.write(self.root / "sys/kernel/security/apparmor/.replace", "")
        self.env = {"PATH": f"{bin_dir}:/usr/bin:/bin", "STUB": str(self.stub), "STUB_ROOT": str(self.root), "LC_ALL": "C"}

    @staticmethod
    def write(path, text):
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(text)

    def state(self, **files):
        for name, text in files.items():
            (self.stub / name).write_text(text)

    def package(self, version, build="1", with_version_file=True, role="headless", checksums=True):
        """An unpacked archive: the packaging files, the stand-in programs, VERSION, ROLE and FILES.sha256."""
        folder = self.tmp / f"build-{build}" / f"ark-server-hub-{version}-linux-x86_64-{role}"
        folder.mkdir(parents=True)
        for name in payload_names():
            shutil.copy2(HERE / name, folder / name)
        # Only the disposable copy may run our stand-ins, even when tests run as root.
        script = folder / "install.sh"
        fixed = "export PATH=/usr/sbin:/usr/bin:/sbin:/bin"
        contents = script.read_text()
        self.assertEqual(contents.count(fixed), 1)
        script.write_text(contents.replace(fixed, "export PATH=" + shlex.quote(self.env["PATH"])))
        programs = ["ark-server-hubd", "ark-server-hubctl"] + ["ark-server-hub"] * (role == "desktop")
        for name in programs:
            text = CLI.format(name=name, version=version, build=build) if name == "ark-server-hubctl" else \
                f"#!/bin/sh\necho '{name} {version} ({build} x86_64-unknown-linux-gnu)'\n"
            (folder / name).write_text(text)
            (folder / name).chmod(0o755)
        if with_version_file:
            (folder / "VERSION").write_text(version + "\n")
        (folder / "ROLE").write_text(role + "\n")
        (folder / "INSTALL.md").write_text("How to install\n")
        if role == "desktop":
            self.write(folder / LAUNCHER, f"[Desktop Entry]\nName={version}\n")
        if checksums:
            write_checksums(folder)
        return folder

    @staticmethod
    def sidecars(path):
        (path.parent / "SHA256SUMS.txt").write_text("checksums\n")
        (path.parent / "SHA256SUMS.txt.minisig").write_text("signature\n")

    def archive(self, folder, signed=True):
        """FOLDER packed as its release archive, listed as signed for the stand-in verify."""
        path = folder.parent / f"{folder.name}.tar.gz"
        subprocess.run(["tar", "--create", "--gzip", "--file", str(path), "--directory", str(folder.parent), folder.name], check=True)
        self.sidecars(path)
        if signed:
            with (self.stub / "signed").open("a") as file:
                file.write(hashlib.sha256(path.read_bytes()).hexdigest() + "\n")
        return path

    def install(self, folder, *args, ok=True):
        self.state(log="")
        done = subprocess.run(["/bin/bash", "-p", str(folder / "install.sh"), "--root", str(self.root), *args],
                              capture_output=True, text=True, env=self.env, timeout=60)
        if ok:
            self.assertEqual(done.returncode, 0, done.stdout + done.stderr)
        return done

    def calls(self, name=None):
        lines = (self.stub / "log").read_text().splitlines()
        return [line for line in lines if name is None or line.split()[0] == name]

    def running(self, pid, exe):
        (self.root / f"proc/{pid}").mkdir()
        (self.root / f"proc/{pid}/exe").symlink_to(exe)

    def snapshot(self):
        def one(path):
            if path.is_symlink():
                return os.readlink(path)
            return stat.S_IMODE(path.stat().st_mode), path.is_file() and path.read_bytes()
        return {str(p.relative_to(self.root)): one(p) for p in sorted(self.root.rglob("*")) if not str(p.relative_to(self.root)).startswith(("proc", "sys"))}

    def test_a_missing_package_changes_nothing_and_names_the_apt_line(self):
        self.state(installed="tzdata\nca-certificates\nlib32gcc-s1\nbubblewrap\ntar\ngzip\nxz-utils\npython3\nutil-linux\n")
        before = self.snapshot()
        done = self.install(self.package("0.2.0"), ok=False)
        self.assertEqual(done.returncode, 1)
        self.assertIn("  sudo apt install polkitd xvfb apparmor-profiles\n", done.stderr)
        self.assertEqual(self.snapshot(), before)
        self.assertEqual(self.calls("useradd") + self.calls("systemctl"), [])

    def test_the_package_list_follows_release_and_architecture(self):
        self.state(installed="", arch="arm64\n")
        self.write(self.root / "etc/os-release", "ID=ubuntu\nVERSION_ID=26.04\n")
        done = self.install(self.package("0.2.0"), ok=False)
        self.assertIn("sudo apt install polkitd tzdata ca-certificates xvfb bubblewrap tar gzip xz-utils python3 util-linux\n", done.stderr)

    def test_a_fresh_install(self):
        self.install(self.package("0.2.0"), "--admin", "alice")
        opt = self.root / OPT
        self.assertEqual(sorted(p.name for p in (opt / "0.2.0").iterdir()),
                         sorted(set(payload_names()) | {"VERSION", "ROLE", "INSTALL.md", "FILES.sha256", "ark-server-hubd", "ark-server-hubctl"}))
        self.assertEqual(os.readlink(opt / "current"), "0.2.0")
        self.assertFalse((opt / "previous").exists())
        self.assertEqual(os.readlink(self.root / "usr/local/bin/ark-server-hubctl"), "/opt/ark-server-hub/current/ark-server-hubctl")
        for name in ("ark-server-hubd", "ark-server-hubctl", "install.sh"):
            self.assertEqual(stat.S_IMODE((opt / "0.2.0" / name).stat().st_mode), 0o755, name)
        self.assertEqual(stat.S_IMODE((opt / "0.2.0/ark-server-hub.service").stat().st_mode), 0o644)
        for name, dest in SYSTEM_FILES.items():
            self.assertEqual((self.root / dest).read_bytes(), (HERE / name).read_bytes(), dest)
            self.assertEqual(stat.S_IMODE((self.root / dest).stat().st_mode), 0o644, dest)
        for folder in ("var/lib/ark-server-hub", "srv/ark-server-hub"):
            self.assertEqual(stat.S_IMODE((self.root / folder).stat().st_mode), 0o700, folder)
        display = self.root / "tmp/.X11-unix"
        self.assertEqual(stat.S_IMODE(display.stat().st_mode), 0o1777)
        if os.geteuid() == 0:
            self.assertEqual((display.stat().st_uid, display.stat().st_gid), (0, 0))
        self.assertEqual((self.root / "etc/apparmor.d/bwrap-userns-restrict").read_text(), "profile bwrap\n")
        self.assertEqual(self.calls("groupadd"), ["groupadd --system ark-server-hub", "groupadd --system arkhub"])
        self.assertEqual(self.calls("useradd"), ["useradd --system --gid arkhub --home-dir /var/lib/ark-server-hub --no-create-home "
                                                 "--shell /usr/sbin/nologin --comment Ark Server Hub arkhub"])
        self.assertEqual(self.calls("usermod"), ["usermod --append --groups ark-server-hub alice"])
        self.assertIn(f"chown arkhub:arkhub {self.root}/srv/ark-server-hub", self.calls("chown"))
        self.assertEqual(self.calls("systemctl"), ["systemctl show --property MainPID --value ark-server-hub.service", "systemctl daemon-reload",
                                                   "systemctl enable ark-server-hub.service", "systemctl start ark-server-hub.service"])
        self.assertEqual(len(self.calls("apparmor_parser")), 1)
        self.assertEqual(list((self.root / OPT).glob(".*")), [])

    def test_a_reinstall_changes_nothing_and_never_touches_user_data(self):
        archive = self.package("0.2.0")
        self.install(archive)
        saved = self.root / "var/lib/ark-server-hub/config.json"
        saved.write_text("{\"operator\": true}")
        saved.chmod(0o640)
        (self.root / "srv/ark-server-hub").chmod(0o750)
        before = self.snapshot()
        self.install(archive, "--no-start")
        self.assertEqual(self.snapshot(), before)
        self.assertEqual(stat.S_IMODE(saved.stat().st_mode), 0o640)
        self.assertEqual(stat.S_IMODE((self.root / "srv/ark-server-hub").stat().st_mode), 0o750)
        self.assertEqual(self.calls("useradd") + self.calls("groupadd") + self.calls("apparmor_parser"), [])
        self.assertNotIn("systemctl start ark-server-hub.service", self.calls("systemctl"))
        # The kept copy reinstalls itself, which is also how a rollback runs.
        self.install(self.root / OPT / "0.2.0", "--no-start")
        self.assertEqual(self.snapshot(), before)

    def test_an_upgrade_keeps_the_previous_version_and_a_rollback_switches_back(self):
        self.install(self.package("0.2.0"))
        self.install(self.package("0.3.0"))
        opt = self.root / OPT
        self.assertEqual((os.readlink(opt / "current"), os.readlink(opt / "previous")), ("0.3.0", "0.2.0"))
        self.assertTrue((opt / "0.2.0/ark-server-hubd").is_file())
        self.install(opt / "0.2.0")
        self.assertEqual((os.readlink(opt / "current"), os.readlink(opt / "previous")), ("0.2.0", "0.3.0"))

    def test_the_version_comes_from_the_cli_without_a_version_file(self):
        for version in ("0.4.1", "0.5.0-rc.1"):
            self.install(self.package(version, with_version_file=False))
            self.assertEqual(os.readlink(self.root / OPT / "current"), version)

    def test_prereleases_survive_upgrade_and_rollback(self):
        first, second = "9.1.0-beta.1", "9.1.0-rc.1+build.007"
        self.install(self.package(first))
        opt = self.root / OPT
        self.running(4242, f"/opt/ark-server-hub/{first}/ark-server-hubd")
        self.state(mainpid="4242\n", **{"fail-start": second})
        new = self.archive(self.package(second))
        done = self.install(opt / "current", "--upgrade", str(new), "--restart", ok=False)
        self.assertIn(f"Going back to {first}", done.stderr)
        self.assertEqual((os.readlink(opt / "current"), os.readlink(opt / "previous")), (first, second))
        self.state(**{"fail-start": ""})
        self.install(opt / "current", "--upgrade", str(new), "--restart")
        self.assertEqual((os.readlink(opt / "current"), os.readlink(opt / "previous")), (second, first))
        self.install(opt / "previous")
        self.assertEqual(os.readlink(opt / "current"), first)

    def test_invalid_release_names_are_refused_before_install(self):
        package = self.package("9.1.0-beta.1")
        before = self.snapshot()
        for bad in ("../0.1.0", "0.1.0-beta/../other", "0.1.0-01", "0.1.0-beta..5", "0.1.0-", "0.1.0+",
                    "0.1.0+build+2", "0.01.0", "0.1.0-be ta", "0.1.0-\nbeta", "0.1.0\0-beta", "0.1.0-" + "a" * 256):
            with self.subTest(version=bad):
                (package / "VERSION").write_text(bad + "\n")
                write_checksums(package)
                done = self.install(package, ok=False)
                self.assertIn("Invalid release VERSION", done.stderr)
                self.assertEqual(self.snapshot(), before)

    def test_upgrade_refuses_a_version_different_from_the_archive_name(self):
        self.install(self.package("9.1.0-beta.1"))
        new = self.package("9.1.0-rc.1")
        (new / "VERSION").write_text("0.1.0\n")
        write_checksums(new)
        before = self.snapshot()
        done = self.install(self.root / OPT / "current", "--upgrade", str(self.archive(new)), ok=False)
        self.assertIn("VERSION does not match", done.stderr)
        self.assertEqual(self.snapshot(), before)

    def test_upgrade_does_not_follow_a_redirected_release_folder(self):
        self.install(self.package("9.1.0-beta.1"))
        opt = self.root / OPT
        new = self.package("9.1.0-rc.1")
        (opt / "current").unlink()
        (opt / "current").symlink_to("../elsewhere")
        before = self.snapshot()
        self.assertIn("current link", self.install(new, ok=False).stderr)
        self.assertEqual(self.snapshot(), before)
        (opt / "current").unlink()
        (opt / "current").symlink_to("9.1.0-beta.1")
        (opt / "9.1.0-rc.1").symlink_to(new)
        before = self.snapshot()
        self.assertIn("must not be a symlink", self.install(new, ok=False).stderr)
        self.assertEqual(self.snapshot(), before)

    def test_a_different_build_of_an_installed_version_is_refused(self):
        self.install(self.package("0.2.0"))
        before = self.snapshot()
        done = self.install(self.package("0.2.0", build="2"), ok=False)
        self.assertIn("already holds a different build of 0.2.0", done.stderr)
        self.assertEqual(self.snapshot(), before)

    def test_a_running_daemon_of_another_version_is_refused(self):
        self.install(self.package("0.2.0"))
        self.running(4242, "/opt/ark-server-hub/0.2.0/ark-server-hubd")
        self.state(mainpid="4242\n")
        before = self.snapshot()
        done = self.install(self.package("0.3.0"), ok=False)
        self.assertIn("Ark Server Hub 0.2.0 is running as ark-server-hub.service (pid 4242). Run this again with --restart", done.stderr)
        self.assertEqual(self.snapshot(), before)
        # The same version may be reinstalled under it.
        self.install(self.root / OPT / "0.2.0")

    def test_restart_stops_the_hub_unit_switches_and_starts_it(self):
        self.install(self.package("0.2.0"))
        self.running(4242, "/opt/ark-server-hub/0.2.0/ark-server-hubd (deleted)")
        self.state(mainpid="4242\n")
        self.install(self.package("0.3.0"), "--restart")
        systemctl = self.calls("systemctl")
        self.assertLess(systemctl.index("systemctl stop ark-server-hub.service"), systemctl.index("systemctl daemon-reload"))
        self.assertEqual(systemctl[-1], "systemctl start ark-server-hub.service")
        self.assertEqual(os.readlink(self.root / OPT / "current"), "0.3.0")

    def test_a_daemon_outside_the_unit_is_refused_even_with_restart(self):
        self.running(77, "/home/alice/build/ark-server-hubd")
        done = self.install(self.package("0.2.0"), "--restart", ok=False)
        self.assertIn("another Ark Server Hub daemon (from another folder, pid 77) is running outside ark-server-hub.service", done.stderr)
        self.assertFalse((self.root / OPT).exists())

    def test_an_unknown_administrator_is_refused_before_any_change(self):
        done = self.install(self.package("0.2.0"), "--admin", "mallory", ok=False)
        self.assertIn("no account named mallory", done.stderr)
        self.assertFalse((self.root / OPT).exists())

    def test_service_user_cannot_be_an_administrator(self):
        package = self.package("0.2.0")
        done = self.install(package, "--admin", "arkhub", ok=False)
        self.assertIn("human administrator", done.stderr)
        for gid, members in [(991, "alice,arkhub"), (990, "")]:
            self.state(group=f"ark-server-hub:x:990:{members}\n", passwd=f"arkhub:x:991:{gid}:Hub:/home/arkhub:/usr/sbin/nologin\n")
            done = self.install(package, ok=False)
            self.assertIn("ark-server-hub", done.stderr)
        self.assertFalse((self.root / OPT).exists())
        self.assertFalse(self.calls("usermod"))

    def test_game_and_control_group_ids_cannot_overlap(self):
        package = self.package("0.2.0")
        service = "arkhub:x:991:991:Hub:/home/arkhub:/usr/sbin/nologin\n"
        self.state(group="ark-server-hub:x:990:\narkhub:x:990:\n", passwd=service)
        self.assertIn("distinct", self.install(package, ok=False).stderr)
        self.state(group="ark-server-hub:x:990:\narkhub:x:991:\n",
                   passwd=service + "alias:x:991:1000:Alias:/home/alias:/bin/sh\n")
        self.assertIn("UID", self.install(package, "--admin", "alias", ok=False).stderr)
        self.state(**{"extra-gids": "1990 990 9910"})
        self.assertIn("Remove arkhub", self.install(package, ok=False).stderr)
        self.assertFalse((self.root / OPT).exists())
        self.assertFalse(self.calls("usermod"))

    def test_a_dangling_bwrap_profile_link_is_replaced(self):
        (self.root / "etc/apparmor.d").mkdir(parents=True)
        (self.root / "etc/apparmor.d/bwrap-userns-restrict").symlink_to("/usr/share/apparmor/extra-profiles/gone")
        self.install(self.package("0.2.0"))
        profile = self.root / "etc/apparmor.d/bwrap-userns-restrict"
        self.assertFalse(profile.is_symlink())
        self.assertEqual(profile.read_text(), "profile bwrap\n")

    def test_without_apparmor_in_the_kernel_the_profile_is_installed_but_not_loaded(self):
        profile = self.root / "etc/apparmor.d/bwrap-userns-restrict"
        for disabled in ("N\n", None):
            with self.subTest(enabled=disabled):
                shutil.rmtree(self.root / "etc/apparmor.d", ignore_errors=True)
                shutil.rmtree(self.root / OPT, ignore_errors=True)
                enabled = self.root / "sys/module/apparmor/parameters/enabled"
                if disabled:
                    enabled.write_text(disabled)
                else:
                    enabled.unlink(missing_ok=True)
                done = self.install(self.package("0.2.0", build=f"no-apparmor-{disabled!r}"))
                self.assertIn("AppArmor isn't enabled in this kernel, so bwrap-userns-restrict was installed but not loaded", done.stdout)
                self.assertEqual(profile.read_text(), "profile bwrap\n")
                self.assertEqual(self.calls("apparmor_parser"), [])
        # Enabled, but its policy interface can't be written (a read-only /sys in a container).
        enabled.write_text("Y\n")
        (self.root / "sys/kernel/security/apparmor/.replace").chmod(0o444)
        profile.unlink()
        if os.geteuid() != 0:
            done = self.install(self.root / OPT / "0.2.0")
            self.assertIn("installed but not loaded", done.stdout)
            self.assertEqual(self.calls("apparmor_parser"), [])

    def test_on_24_04_with_apparmor_enabled_a_failed_profile_load_fails(self):
        self.state(**{"parser-fails": ""})
        package = self.package("0.2.0")
        done = self.install(package, ok=False)
        self.assertNotEqual(done.returncode, 0)
        self.assertEqual(len(self.calls("apparmor_parser")), 1)
        self.assertNotIn("Ark Server Hub 0.2.0 is installed", done.stdout)
        self.assertNotIn("systemctl start ark-server-hub.service", self.calls("systemctl"))
        self.assertFalse((self.root / OPT).exists())
        # A second try loads the profile. One left in place would look enabled while the kernel doesn't have it.
        (self.stub / "parser-fails").unlink()
        self.install(package)
        self.assertEqual(len(self.calls("apparmor_parser")), 1)

    def test_a_failed_profile_load_during_an_upgrade_leaves_the_running_hub_alone(self):
        self.install(self.package("0.2.0"))
        self.running(4242, "/opt/ark-server-hub/0.2.0/ark-server-hubd")
        self.state(mainpid="4242\n", **{"parser-fails": ""})
        (self.root / "etc/apparmor.d/bwrap-userns-restrict").unlink()
        before = self.snapshot()
        done = self.install(self.package("0.3.0"), "--restart", ok=False)
        self.assertEqual(done.returncode, 1)
        self.assertEqual(len(self.calls("apparmor_parser")), 1)
        self.assertEqual(self.calls("systemctl"), ["systemctl show --property MainPID --value ark-server-hub.service"])
        self.assertEqual(self.snapshot(), before)

    def test_uninstall_keeps_user_data_and_refuses_while_a_game_runs(self):
        self.install(self.package("0.2.0"))
        self.write(self.root / "var/lib/ark-server-hub/host.json", "{}")
        self.write(self.root / "srv/ark-server-hub/island/world.ark", "world")
        self.write(self.root / "run/ark-server-hub/control.sock", "")
        self.state(games="ark-hub-game@island.service loaded active running ARK game island\n")
        before = self.snapshot()
        done = self.install(self.root / OPT / "0.2.0", "--uninstall", ok=False)
        self.assertIn("stop these games first, so none loses its world: ark-hub-game@island.service", done.stderr)
        self.assertEqual(self.snapshot(), before)
        self.state(games="")
        self.install(self.root / OPT / "0.2.0", "--uninstall")
        self.assertFalse((self.root / OPT).exists())
        self.assertFalse((self.root / "usr/local/bin/ark-server-hubctl").is_symlink())
        for dest in SYSTEM_FILES.values():
            self.assertFalse((self.root / dest).exists(), dest)
        self.assertFalse((self.root / "run/ark-server-hub").exists(), "the unit keeps its runtime folder when it stops")
        self.assertEqual((self.root / "var/lib/ark-server-hub/host.json").read_text(), "{}")
        self.assertEqual((self.root / "srv/ark-server-hub/island/world.ark").read_text(), "world")
        self.assertEqual(self.calls("systemctl")[1:], ["systemctl stop ark-server-hub.service", "systemctl disable ark-server-hub.service", "systemctl daemon-reload"])
        self.assertEqual(self.calls("userdel") + self.calls("groupdel"), [])

    def test_uninstall_refuses_while_a_daemon_still_runs(self):
        self.install(self.package("0.2.0"))
        self.running(9, "/opt/ark-server-hub/0.2.0/ark-server-hubd")
        done = self.install(self.root / OPT / "0.2.0", "--uninstall", ok=False)
        self.assertIn("(0.2.0, pid 9) is still running", done.stderr)
        self.assertTrue((self.root / OPT / "current").is_symlink())

    def test_a_damaged_or_unlisted_folder_changes_nothing(self):
        before = self.snapshot()
        damaged = self.package("0.2.0", build="damaged")
        with (damaged / "ark-server-hubd").open("r+b") as file:
            file.truncate(4)
        done = self.install(damaged, ok=False)
        self.assertIn("doesn't match its FILES.sha256", done.stderr)
        self.assertIn("ark-server-hubd: FAILED", done.stderr)
        unlisted = self.package("0.2.0", build="unlisted", checksums=False)
        done = self.install(unlisted, ok=False)
        self.assertIn("has no FILES.sha256", done.stderr)
        (unlisted / "FILES.sha256").write_text("0" * 64 + "  ../../etc/passwd\n")
        self.assertIn("FILES.sha256 is damaged", self.install(unlisted, ok=False).stderr)
        write_checksums(unlisted)
        lines = [line for line in (unlisted / "FILES.sha256").read_text().splitlines(True) if not line.endswith("  ark-server-hub.service\n")]
        (unlisted / "FILES.sha256").write_text("".join(lines))
        self.assertIn("ark-server-hub.service is missing from this folder's FILES.sha256", self.install(unlisted, ok=False).stderr)
        self.assertEqual(self.snapshot(), before)
        self.assertEqual(self.calls("systemctl") + self.calls("useradd"), [])

    def test_upgrade_checks_the_archive_with_the_installed_cli_first(self):
        self.install(self.package("0.2.0"))
        opt = self.root / OPT
        new = self.archive(self.package("0.3.0"))
        self.env["REPLACE_AFTER_VERIFY"] = str(new)
        self.env["TAR_OPTIONS"] = "--version"
        done = self.install(opt / "current", "--upgrade", str(new), "--restart")
        self.assertEqual(new.read_bytes(), b"changed")
        checked = Path(self.calls()[0].split(" ", 2)[2])
        self.assertEqual(self.calls()[0], f"ark-server-hubctl verify {checked}")
        self.assertEqual(checked.name, new.name)
        self.assertEqual(checked.parent.parent, opt)
        self.assertIn(f"Verified {checked}", done.stdout)
        self.assertEqual((os.readlink(opt / "current"), os.readlink(opt / "previous")), ("0.3.0", "0.2.0"))
        self.assertEqual((opt / "0.3.0/ark-server-hubd").read_bytes(), (new.parent / new.name[:-7] / "ark-server-hubd").read_bytes())
        self.assertEqual(stat.S_IMODE((opt / "0.3.0/ark-server-hubd").stat().st_mode), 0o755)
        self.assertEqual(list(opt.glob(".*")), [])

    def test_upgrade_requires_regular_downloads_and_cleans_up_staging_on_error(self):
        self.install(self.package("0.2.0"))
        opt = self.root / OPT
        new = self.archive(self.package("0.3.0"))
        before = self.snapshot()
        for path in (new, new.parent / "SHA256SUMS.txt", new.parent / "SHA256SUMS.txt.minisig"):
            original = path.rename(path.with_suffix(".saved"))
            path.symlink_to(original)
            done = self.install(opt / "current", "--upgrade", str(new), ok=False)
            self.assertNotEqual(done.returncode, 0)
            self.assertIn("regular files", done.stderr)
            self.assertEqual(self.calls(), [])
            self.assertEqual(self.snapshot(), before)
            path.unlink()
            limit = {new.name: 512 << 20, "SHA256SUMS.txt": 1 << 20, "SHA256SUMS.txt.minisig": 64 << 10}[path.name]
            with path.open("wb") as oversized:
                oversized.truncate(limit + 1)
            done = self.install(opt / "current", "--upgrade", str(new), ok=False)
            self.assertIn("download limit", done.stderr)
            self.assertEqual(self.calls(), [])
            self.assertEqual(self.snapshot(), before)
            original.replace(path)

    def test_a_bad_download_changes_nothing(self):
        self.install(self.package("0.2.0"))
        opt = self.root / OPT
        good = self.archive(self.package("0.3.0"))
        data = good.read_bytes()
        truncated = self.tmp / "truncated" / good.name
        corrupt = self.tmp / "corrupt" / good.name
        unsigned = self.archive(self.package("0.3.0", build="unsigned"), signed=False)
        for path, body in ((truncated, data[: len(data) // 2]), (corrupt, data[:100] + bytes([data[100] ^ 1]) + data[101:])):
            path.parent.mkdir()
            path.write_bytes(body)
            self.sidecars(path)
        before = self.snapshot()
        for bad in (truncated, corrupt, unsigned):
            done = self.install(opt / "current", "--upgrade", str(bad), ok=False)
            self.assertIn("the signature does not match", done.stderr, bad)
            self.assertIn("Nothing was changed", done.stderr)
            self.assertEqual(self.snapshot(), before, bad)
            self.assertEqual(len(self.calls()), 1)
            checked = Path(self.calls()[0].split(" ", 2)[2])
            self.assertEqual(self.calls(), [f"ark-server-hubctl verify {checked}"])
            self.assertEqual(checked.name, bad.name)
            self.assertEqual(checked.parent.parent, opt)
        self.assertIn("not an Ark Server Hub Linux archive", self.install(opt / "current", "--upgrade", str(self.stub / "log"), ok=False).stderr)

    def test_an_archive_holding_paths_outside_its_folder_is_refused(self):
        self.install(self.package("0.2.0"))
        folder = self.package("0.3.0")
        (folder.parent / "stray").write_text("x")
        path = folder.parent / f"{folder.name}.tar.gz"
        subprocess.run(["tar", "--create", "--gzip", "--file", str(path), "--directory", str(folder.parent), folder.name, "stray"], check=True)
        self.sidecars(path)
        (self.stub / "signed").write_text(hashlib.sha256(path.read_bytes()).hexdigest() + "\n")
        before = self.snapshot()
        done = self.install(self.root / OPT / "current", "--upgrade", str(path), ok=False)
        self.assertIn(f"holds stray outside {folder.name}/", done.stderr)
        self.assertEqual(self.snapshot(), before)

    def test_a_version_that_fails_to_start_is_rolled_back(self):
        self.install(self.package("0.2.0"))
        opt = self.root / OPT
        saved = self.root / "var/lib/ark-server-hub/config.json"
        saved.write_text("{}")
        self.running(4242, "/opt/ark-server-hub/0.2.0/ark-server-hubd")
        self.state(mainpid="4242\n", **{"fail-start": "0.3.0"})
        changed = self.package("0.3.0")
        (changed / "ark-server-hub.service").write_text((changed / "ark-server-hub.service").read_text() + "# 0.3.0\n")
        write_checksums(changed)
        done = self.install(changed, "--restart", ok=False)
        self.assertIn("Ark Server Hub 0.3.0 did not start. Going back to 0.2.0.", done.stderr)
        self.assertIn("points at 0.2.0 again and 0.2.0 is running", done.stderr)
        self.assertEqual((os.readlink(opt / "current"), os.readlink(opt / "previous")), ("0.2.0", "0.3.0"))
        self.assertTrue((opt / "0.3.0/ark-server-hubd").is_file())
        self.assertEqual((self.root / SYSTEM_FILES["ark-server-hub.service"]).read_bytes(), (HERE / "ark-server-hub.service").read_bytes())
        self.assertEqual(saved.read_text(), "{}")
        systemctl = self.calls("systemctl")
        self.assertEqual(systemctl.count("systemctl start ark-server-hub.service"), 2)
        self.assertEqual(systemctl[-1], "systemctl start ark-server-hub.service")
        # With nothing to go back to, the failure is reported and the install stays for another try.
        (self.root / "proc/4242/exe").unlink()
        self.state(mainpid="0\n", **{"fail-start": "0.9.0"})
        self.install(opt / "0.2.0", "--uninstall")
        done = self.install(self.package("0.9.0"), ok=False)
        self.assertIn("0.9.0 did not start, and there is no earlier version to go back to", done.stderr)
        self.assertEqual(os.readlink(opt / "current"), "0.9.0")

    def test_the_desktop_archive_installs_its_program_and_uninstall_removes_the_link(self):
        self.install(self.package("0.2.0", role="desktop"))
        opt = self.root / OPT
        link = self.root / "usr/local/bin/ark-server-hub"
        self.assertEqual(os.readlink(link), "/opt/ark-server-hub/current/ark-server-hub")
        self.assertEqual(stat.S_IMODE((opt / "0.2.0/ark-server-hub").stat().st_mode), 0o755)
        launcher = self.root / "usr/local" / LAUNCHER
        self.assertEqual(os.readlink(launcher), f"/opt/ark-server-hub/current/{LAUNCHER}")
        self.assertEqual((opt / "0.2.0" / LAUNCHER).read_text(), "[Desktop Entry]\nName=0.2.0\n")
        self.install(self.package("0.3.0"))
        self.assertFalse((opt / "0.3.0/ark-server-hub").exists())
        self.install(opt / "0.2.0")
        self.install(opt / "0.2.0", "--uninstall")
        self.assertFalse(link.is_symlink())
        self.assertFalse(launcher.is_symlink(), "uninstall removes the launcher link too")
        # Someone else's launcher by that name stays through install and uninstall.
        self.write(launcher, "mine\n")
        done = self.install(self.package("0.6.0", role="desktop", build="theirs"))
        self.assertIn("isn't Ark Server Hub's", done.stdout)
        self.install(opt / "0.6.0", "--uninstall")
        self.assertEqual((launcher.is_symlink(), launcher.read_text()), (False, "mine\n"))
        dotted = self.package("0.5.0", role="desktop", build="dot")
        self.write(dotted / "share/.hidden", "x")
        write_checksums(dotted)
        self.assertIn("FILES.sha256 is damaged", self.install(dotted, ok=False).stderr)
        odd = self.package("0.4.0", role="server")
        self.assertIn("ROLE says 'server'", self.install(odd, ok=False).stderr)

    def test_usage(self):
        done = self.install(self.package("0.2.0"), "--bogus", ok=False)
        self.assertEqual(done.returncode, 2)
        self.assertIn("install.sh --uninstall", done.stderr)
        done = subprocess.run(["bash", str(HERE / "install.sh"), "--root", "relative"], capture_output=True, text=True, env=self.env)
        self.assertEqual((done.returncode, done.stderr.strip()), (1, "install.sh: --root needs an absolute path"))


if __name__ == "__main__":
    unittest.main(verbosity=2)
