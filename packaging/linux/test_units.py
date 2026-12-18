"""Check that the shipped Linux units, rule and drop-in match the release plan."""

from pathlib import Path
import json
import re
import shutil
import subprocess
import sys
import unittest

HERE = Path(__file__).resolve().parent
APP = HERE.parents[1]
sys.dont_write_bytecode = True
sys.path.insert(0, str(APP / "tools"))
sys.path.insert(0, str(HERE))

from test_linux_platform import plan_files
from test_install import Installer  # noqa: F401  (run with these cases)

SERVICE_USER = "arkhub"
SOCKET_GROUP = "ark-server-hub"
# Keep the runner's mounts, device access, AppArmor transition, user namespaces and CPU slice intact.
GAME_NEVER = {
    "RuntimeDirectory", "ReadWritePaths", "ReadOnlyPaths", "InaccessiblePaths", "ExecPaths", "NoExecPaths",
    "PrivateDevices", "PrivateNetwork", "PrivateIPC", "PrivatePIDs", "PrivateUsers", "ProtectHostname",
    "ProtectClock", "ProtectKernelTunables", "ProtectKernelModules", "ProtectKernelLogs", "RestrictAddressFamilies",
    "RestrictFileSystems", "RestrictNamespaces", "LockPersonality", "MemoryDenyWriteExecute", "RestrictRealtime", "RestrictSUIDSGID", "RemoveIPC",
    "PrivateMounts", "MountFlags", "ProtectProc", "ProcSubset", "BindReadOnlyPaths", "NetworkNamespacePath", "IPCNamespacePath",
    "CapabilityBoundingSet", "AmbientCapabilities", "NoNewPrivileges", "SecureBits", "SystemCallFilter", "SystemCallErrorNumber",
    "SystemCallArchitectures", "SystemCallLog", "DynamicUser", "Slice", "Delegate",
}
# Dependencies that would take a game down with the Hub or start one with it: a game unit has only After=.
DEPENDENCIES = {"Requires", "Requisite", "BindsTo", "PartOf", "Upholds", "Wants", "PropagatesStopTo", "StopPropagatedFrom", "Conflicts"}


def ini(text):
    """[(section, key, value)] in file order; a key may repeat."""
    found, section = [], None
    for line in text.splitlines():
        if not line.strip() or line.lstrip().startswith(("#", ";")):
            continue
        if line.startswith("["):
            section = line.strip("[]")
            continue
        key, _, value = line.partition("=")
        found.append((section, key.strip(), value.strip()))
    return found


def seconds(text):
    units = {"min": 60, "s": 1, "": 1, "h": 3600}
    return sum(float(n) * units[u] for n, u in re.findall(r"([\d.]+)(min|h|s|)", text))


class ShippedUnits(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.plan = (APP / "LINUX_RELEASE_PLAN.md").read_text(encoding="utf-8")
        cls.files = plan_files(cls.plan)

    def assert_shipped(self, name, text):
        self.assertEqual((HERE / name).read_bytes(), text.encode("utf-8"))

    def test_game_unit(self):
        name = "ark-hub-game@.service"
        expected = self.files[name]
        if "ProtectHome=yes\n" not in expected:
            expected = expected.replace(
                "ProtectSystem=full\n",
                "ProtectSystem=full\nProtectHome=yes\nPrivateTmp=yes\n",
                1,
            )
        self.assert_shipped(name, expected)

    def test_hub_unit(self):
        name = "ark-server-hub.service"
        install = re.search(r"installed Hub unit also has `(\[Install\])` with `(WantedBy=[^`]+)`", self.plan)
        self.assertIsNotNone(install)
        self.assert_shipped(name, self.files[name] + f"\n{install[1]}\n{install[2]}\n")

    def test_polkit_rule(self):
        name = "50-ark-server-hub.rules"
        self.assert_shipped(name, self.files[name])

    def test_needrestart_drop_in(self):
        name = "ark-server-hub.conf"
        policy = re.search(r"/etc/needrestart/conf\.d/ark-server-hub\.conf`[^\n]*?`(\$nrconf[^`]+)`", self.plan)
        self.assertIsNotNone(policy)
        self.assert_shipped(name, policy[1] + "\n")


class UnitRules(unittest.TestCase):
    """The rules LINUX_RELEASE_PLAN.md sets for the shipped files, checked on their own text."""

    def read(self, name):
        return ini((HERE / name).read_text(encoding="utf-8"))

    def values(self, name, key):
        return [value for _, found, value in self.read(name) if found == key]

    def one(self, name, key):
        values = self.values(name, key)
        self.assertEqual(len(values), 1, f"{name} {key}: {values}")
        return values[0]

    def test_files_are_lf_only(self):
        for path in HERE.iterdir():
            if path.is_file():
                self.assertNotIn(b"\r", path.read_bytes(), path.name)

    def test_hub_unit_notifies_and_has_a_watchdog(self):
        name = "ark-server-hub.service"
        self.assertEqual(self.one(name, "Type"), "notify")
        self.assertEqual(self.one(name, "NotifyAccess"), "main")
        self.assertGreater(seconds(self.one(name, "WatchdogSec")), 0)
        self.assertEqual(self.one(name, "WatchdogSignal"), "SIGKILL")
        self.assertEqual(self.one(name, "RestartPreventExitStatus").split(), ["64", "65", "66", "67"])
        self.assertEqual(self.one(name, "ExecStart"), "/opt/ark-server-hub/current/ark-server-hubd")
        self.assertIn(("Install", "WantedBy", "multi-user.target"), self.read(name))

    def test_hub_unit_runs_as_the_account_in_the_plan_locations(self):
        name = "ark-server-hub.service"
        # systemd gives RuntimeDirectory= the unit's user and group before every command, so the administrator group
        # must be the Hub's own group for the 0750 folder and the daemon's 0660 socket to carry it.
        self.assertEqual((self.one(name, "User"), self.one(name, "Group")), (SERVICE_USER, SOCKET_GROUP))
        # Older buses can report only supplementary groups to polkit.
        self.assertEqual(self.one(name, "SupplementaryGroups"), SOCKET_GROUP)
        self.assertEqual((self.one(name, "StateDirectory"), self.one(name, "StateDirectoryMode")), ("ark-server-hub", "0700"))
        runtime = self.one(name, "RuntimeDirectory")
        self.assertEqual((runtime, self.one(name, "RuntimeDirectoryMode")), ("ark-server-hub", "0750"))
        self.assertEqual(self.one(name, "RuntimeDirectoryPreserve"), "yes")

    def test_hub_unit_hardening_needs_no_path_list(self):
        name = "ark-server-hub.service"
        keys = {key for _, key, _ in self.read(name)}
        self.assertEqual(self.one(name, "ProtectSystem"), "full")
        for key in ("NoNewPrivileges", "PrivateTmp", "RestrictRealtime", "ProtectKernelTunables", "ProtectKernelLogs", "ProtectControlGroups"):
            self.assertEqual(self.one(name, key), "yes", key)
        self.assertEqual(self.one(name, "RestrictSUIDSGID"), "no", "systemd otherwise filters openat2")
        self.assertEqual(self.one(name, "ProtectHome"), "read-only")
        # A path list needs a unit change for each new root and a missing disk stops the Hub; SteamCMD is 32-bit;
        # ProtectClock's filter refuses the adjtimex read; ProtectHostname hides a renamed host; the ntsync check reads the module folder.
        for key in ("ReadWritePaths", "ReadOnlyPaths", "InaccessiblePaths", "SystemCallArchitectures", "SystemCallFilter", "ProtectClock",
                    "ProtectHostname", "ProtectKernelModules", "Delegate"):
            self.assertNotIn(key, keys)

    def test_game_unit_hides_hub_state_but_keeps_launch_records_and_independent_stop(self):
        name = "ark-hub-game@.service"
        rows = self.read(name)
        keys = {key for _, key, _ in rows}
        self.assertIn("ark-server-hub.service", " ".join(self.values(name, "After")).split())
        self.assertEqual(keys & DEPENDENCIES, set())
        self.assertEqual(keys & GAME_NEVER, set())
        self.assertEqual(self.one(name, "TemporaryFileSystem").split(), ["/var/lib/ark-server-hub:ro", "/run/ark-server-hub:ro", "/run/dbus:ro"])
        self.assertEqual(self.one(name, "BindPaths"), "/var/lib/ark-server-hub/games")
        self.assertEqual(self.one(name, "ProtectSystem"), "full")
        self.assertEqual(self.one(name, "ProtectHome"), "yes")
        self.assertEqual(self.one(name, "PrivateTmp"), "yes")
        self.assertEqual(self.one(name, "ProtectControlGroups"), "yes")

    def test_game_unit_stop_and_ownership(self):
        name = "ark-hub-game@.service"
        expected = {"Type": "exec", "User": SERVICE_USER, "Group": SERVICE_USER, "KillMode": "control-group", "TimeoutStopFailureMode": "kill",
                    "LimitCORE": "1", "CPUWeight": "100", "Restart": "no", "StandardOutput": "null", "UMask": "0077",
                    "ExecStart": "/opt/ark-server-hub/current/ark-server-hubctl game-run %i", "ExecStop": "/opt/ark-server-hub/current/ark-server-hubctl game-stop %i"}
        self.assertEqual({key: self.one(name, key) for key in expected}, expected)
        hub_stop = seconds(self.one("ark-server-hub.service", "TimeoutStopSec"))
        game_stop = seconds(self.one(name, "TimeoutStopSec"))
        self.assertLess(hub_stop + game_stop, 30 * 60, "the two stop limits must stay under systemd's 30 minute forced reboot")

    def test_weight_helpers_match_the_rule_and_set_the_plan_weights(self):
        rule = (HERE / "50-ark-server-hub.rules").read_text(encoding="utf-8")
        pattern = re.search(r"/(\^ark-hub-.*?\$)/", rule)[1].replace("(?:", "(")
        for level, weight in (("low", 25), ("normal", 100), ("high", 400)):
            name = f"ark-hub-weight-{level}@.service"
            self.assertRegex(name.replace("@.", "@a."), pattern)
            self.assertEqual(self.one(name, "Type"), "oneshot")
            self.assertEqual(self.one(name, "ExecStart"), f"/usr/bin/systemctl set-property --runtime ark-hub-game@%i.service CPUWeight={weight}")

    def test_accounts_and_folders(self):
        sysusers = [line.split(None, 2) for line in (HERE / "ark-server-hub.sysusers").read_text().splitlines() if line and not line.startswith("#")]
        self.assertEqual([(kind, name) for kind, name, _ in sysusers], [("u", SERVICE_USER), ("g", SOCKET_GROUP)])
        self.assertIn('"Ark Server Hub" /var/lib/ark-server-hub /usr/sbin/nologin', sysusers[0][2])
        tmpfiles = [line.split() for line in (HERE / "ark-server-hub.tmpfiles").read_text().splitlines() if line and not line.startswith("#")]
        self.assertEqual(tmpfiles, [["d", "/srv/ark-server-hub", "0700", SERVICE_USER, SERVICE_USER, "-"],
                                   ["D!", "/tmp/.X11-unix", "1777", "root", "root", "10d"]])

    def test_installer_names_the_same_account_group_units_and_packages_as_doctor(self):
        script = (HERE / "install.sh").read_text(encoding="utf-8")
        self.assertTrue(script.startswith("#!/bin/bash -p\n"))
        self.assertIn("\nexport PATH=/usr/sbin:/usr/bin:/sbin:/bin\n", script)
        self.assertIn("\nset -euo pipefail\n", script)
        self.assertIn(f"\nSERVICE_USER={SERVICE_USER}\n", script)
        self.assertIn(f"\nSOCKET_GROUP={SOCKET_GROUP}\n", script)
        units = re.search(r"^UNITS=\((.*)\)$", script, re.M)[1].split()
        self.assertEqual(sorted(units), sorted(p.name for p in HERE.glob("*.service")))
        body = re.search(r"^required_packages\(\) \{\n(.*?)^\}", script, re.M | re.S)[1]
        installer = [word for line in re.findall(r"(?:printf '%s\\n'|echo)\s+([^\n]+)", body) for word in line.split()]
        hubctl = (APP / "src/bin/hubctl.rs").read_text(encoding="utf-8")
        doctor = re.findall(r'^\s*\("([a-z0-9.+-]+)", (?:None|Some\("[\w.]+"\)), (?:None|Some\("[\w.]+"\))\),$', hubctl, re.M)
        self.assertEqual(installer, doctor)
        self.assertEqual(installer[:3], ["polkitd", "tzdata", "ca-certificates"])
        self.assertTrue({"tar", "gzip", "xz-utils", "python3", "lib32gcc-s1", "util-linux"} <= set(installer))
        for name in (f'const SERVICE_USER: &str = "{SERVICE_USER}";', f'const SOCKET_GROUP: &str = "{SOCKET_GROUP}";'):
            self.assertIn(name, hubctl)

    @unittest.skipUnless(shutil.which("node"), "needs Node to run the polkit rule")
    def test_polkit_rule_decisions(self):
        """Only the hardened Hub service can manage its game and weight units."""
        manage = "org.freedesktop.systemd1.manage-units"
        game = "ark-hub-game@a.service"
        cases = {
            (SERVICE_USER, manage, game, "start"): "yes", (SERVICE_USER, manage, game, "stop"): "yes", (SERVICE_USER, manage, game, "kill"): "yes",
            (SERVICE_USER, manage, game, "reset-failed"): "yes", (SERVICE_USER, manage, "ark-hub-weight-high@a.service", "start"): "yes",
            (SERVICE_USER, manage, "ark-hub-game@" + "a" * 64 + ".service", "start"): "yes",
            (SERVICE_USER, manage, game, "restart"): "no", (SERVICE_USER, manage, game, "reload"): "no", (SERVICE_USER, manage, game, "freeze"): "no",
            (SERVICE_USER, manage, "ark-hub-game@" + "a" * 65 + ".service", "start"): "no", (SERVICE_USER, manage, "ark-hub-game@../x.service", "start"): "no",
            (SERVICE_USER, manage, "ark-hub-game@a.socket", "start"): "no", (SERVICE_USER, manage, "ark-hub-weight-max@a.service", "start"): "no",
            (SERVICE_USER, manage, "ark-server-hub.service", "stop"): "no", (SERVICE_USER, manage, "bystander.service", "start"): "no",
            (SERVICE_USER, manage, "x-ark-hub-game@a.service", "start"): "no", (SERVICE_USER, manage, game + "\n", "start"): "no",
            (SERVICE_USER, "org.freedesktop.systemd1.manage-unit-files", game, ""): "no", (SERVICE_USER, "org.freedesktop.systemd1.reload-daemon", "", ""): "no",
            (SERVICE_USER, "org.freedesktop.systemd1.set-environment", "", ""): "no", (SERVICE_USER, "org.freedesktop.login1.power-off", "", ""): "none",
            ("alice", manage, game, "start"): "none", ("root", manage, game, "stop"): "none",
            (SERVICE_USER, manage, game, "start", game, True): "no",
            (SERVICE_USER, manage, game, "kill", "ark-hub-game@b.service", False): "no",
            (SERVICE_USER, manage, "ark-hub-weight-low@b.service", "start", game, True): "no",
            (SERVICE_USER, manage, game, "start", "ark-server-hub.service", False): "no",
            (SERVICE_USER, manage, game, "start", None, None): "no",
            (SERVICE_USER, manage, game, "start", None, None, SOCKET_GROUP): "yes",
            (SERVICE_USER, manage, game, "start", game, True, SOCKET_GROUP): "no",
            (SERVICE_USER, manage, game, "start", "ark-server-hub.service", False, SOCKET_GROUP): "no",
            ("alice", manage, game, "start", None, None, SOCKET_GROUP): "none",
        }
        program = """
            const [text, cases] = [require("fs").readFileSync(process.argv[1], "utf8"), JSON.parse(process.argv[2])];
            let rule;
            new Function("polkit", text)({Result: {YES: "yes", NO: "no"}, addRule(f) { rule = f; }});
            console.log(JSON.stringify(cases.map(([user, id, unit, verb, service = "ark-server-hub.service", nnp = true, group]) => {
                const subject = {user, system_unit: service, no_new_privileges: nnp, isInGroup: name => name === group};
                const answer = rule({id, lookup: key => ({unit, verb})[key]}, subject);
                return answer === undefined ? "none" : answer;
            })));
        """
        keys = list(cases)
        done = subprocess.run(["node", "-e", program, str(HERE / "50-ark-server-hub.rules"), json.dumps(keys)], capture_output=True, text=True, check=True, timeout=60)
        self.assertEqual(dict(zip(keys, json.loads(done.stdout))), cases)


if __name__ == "__main__":
    unittest.main(verbosity=2)
