"""Checks for the Linux qualification tools. Needs no Docker, server or network: python -I tools/test_linux_tools.py"""
import contextlib
import io
import json
import os
import pathlib
import struct
import subprocess
import sys
import tempfile
import unittest
from unittest import mock
import zlib

sys.dont_write_bytecode = True
sys.path.insert(0, str(pathlib.Path(__file__).resolve().parent))
import measure_asa_linux as measure  # noqa: E402
import test_battleye_rcon as battleye  # noqa: E402
import test_linux_cluster as cluster  # noqa: E402
import test_linux_mods as mods  # noqa: E402
import test_linux_server as server  # noqa: E402

HEADER = "elapsed_seconds,phase,cpu_usec,working_set_bytes,anonymous_bytes,memory_current_bytes\r\n"
GIB = 2**30


class Case(unittest.TestCase):
    def setUp(self):
        folder = tempfile.TemporaryDirectory()
        self.addCleanup(folder.cleanup)
        self.root = pathlib.Path(folder.name)
        self.enterContext(contextlib.redirect_stdout(io.StringIO()))
        self.sleep = self.enterContext(mock.patch("time.sleep"))

    def install(self):
        """The smallest install the staging code accepts, with an operator's private files beside it."""
        root = self.root / "install"
        win64 = server.WIN64.as_posix()
        for name, text in {
            f"{win64}/ArkAscendedServer.exe": "MZ", f"{win64}/steam_appid.txt": "2399830",
            f"{win64}/steamclient64.dll": "dll", f"{win64}/tbb.dll": "dll", f"{win64}/ArkApi/Plugins/Shop/Shop.dll": "dll",
            f"{win64}/BattlEye/BEServer_x64.dll": "dll", f"{win64}/BattlEye/bans.txt": "EOS-of-a-player",
            f"{win64}/BattlEye/BEServer_x64.cfg": "GameID asa\nRConPassword operators-own\n  rconport 1\n",
            f"{win64}/BattlEye/BEServer_x64_active_1.cfg": "RConPassword operators-own\n",
            "ShooterGame/Saved/Config/WindowsServer/GameUserSettings.ini": "ServerAdminPassword=operators-own\n",
            "Engine/Config/Base.ini": "x", "ShooterGame/Content/Paks/a.pak": "x",
            "steamapps/appmanifest_2430930.acf": '"buildid" "123"\n',
            "Manifest_NonUFSFiles_Win64.txt": "\n".join((
                f"{win64}/tbb.dll\t2026", f"{win64}/steamclient64.dll\t2026", f"{win64}/ArkApi/Plugins/Shop/Shop.dll\t2026",
                f"{win64}/../outside.dll\t2026", f"{win64}/missing.dll\t2026", "")),
            **{stem + ".dll": "dll" for stem in ("steamclient", "steamclient64", "steamwebrtc", "steamwebrtc64",
                                                 "tier0_s", "tier0_s64", "vstdlib_s", "vstdlib_s64")},
        }.items():
            (root / name).parent.mkdir(parents=True, exist_ok=True)
            (root / name).write_text(text)
        return root


class Measure(Case):
    def summary(self, text):
        path = self.root / "samples.csv"
        path.write_bytes(text.encode())
        with contextlib.redirect_stdout(io.StringIO()) as out:
            measure.summarize(path)
        return out.getvalue()

    @staticmethod
    def rows(*rows):
        return HEADER + "".join(f"{t},{phase},{cpu},{int(gib * GIB)},0,0\r\n" for t, phase, cpu, gib in rows)

    GOOD = ((0, "startup", 0, 1), (2, "startup", 4_000_000, 3), (4, "idle", 5_000_000, 4), (6, "idle", 6_000_000, 2), (8, "idle", 6_000_000, 3))

    def test_peak_and_averages(self):
        startup, idle = self.summary(self.rows(*self.GOOD)).splitlines()
        self.assertIn("2 samples in 2.0s; CPU mean 2.00", startup)
        self.assertIn("3 samples in 4.0s; CPU mean 0.25, p95 0.50, peak 0.50", idle)
        self.assertIn("working set mean 3.00, peak 4.00, last 3.00 GiB", idle)

    def test_a_row_cut_short_is_refused(self):
        whole = self.rows(*self.GOOD)
        with self.assertRaisesRegex(ValueError, "Incomplete CSV"):
            self.summary(whole + "10,idle,7000000,32212254,0,1073")

    def test_two_runs_joined_are_refused_without_a_division_by_zero(self):
        with self.assertRaisesRegex(ValueError, "go backwards"):
            self.summary(self.rows(*self.GOOD, *self.GOOD[2:]))
        with self.assertRaisesRegex(ValueError, "go backwards"):
            self.summary(self.rows((0, "startup", 0, 1), (0, "startup", 1, 1)))

    def test_too_few_samples_are_refused(self):
        for text in ("", HEADER, self.rows(*self.GOOD[:3])):
            with self.assertRaises(ValueError):
                self.summary(text)


class BattlEye(Case):
    class Socket:
        def __init__(self, *packets):
            self.packets, self.sent = list(packets), []

        def send(self, data):
            self.sent.append(data)

        def settimeout(self, _):
            pass

        def recv(self, _):
            if not self.packets:
                raise TimeoutError
            return self.packets.pop(0)

    @staticmethod
    def packet(payload):
        return b"BE" + struct.pack("<I", zlib.crc32(b"\xff" + payload)) + b"\xff" + payload

    def test_fragments_arrive_in_any_order_and_notices_are_acknowledged(self):
        sock = self.Socket(*map(self.packet, (b"\x02\x07hello", b"\x01\x00\x00\x02\x01world", b"\x01\x00\x00\x02\x00hello ")))
        self.assertEqual(battleye.query(sock, b"\x01\x00players"), b"hello world")
        self.assertEqual(sock.sent[1], self.packet(b"\x02\x07"))

    def test_bad_replies_are_refused(self):
        damaged = bytearray(self.packet(b"\x01\x00ok"))
        damaged[-1] ^= 1
        for sock, request in ((self.Socket(bytes(damaged)), b"\x01\x00players"), (self.Socket(b"BE"), b"\x01\x00players"),
                              (self.Socket(self.packet(b"\x00\x00")), b"\x00secret"),
                              (self.Socket(self.packet(b"\x01\x00\x00\x02\x02x")), b"\x01\x00players"),
                              (self.Socket(self.packet(b"\x01\x00\x00\x00\x00x")), b"\x01\x00players")):
            with self.assertRaises(ValueError):
                battleye.query(sock, request)

    def test_silence_ends_after_three_tries(self):
        sock = self.Socket()
        with self.assertRaises(TimeoutError):
            battleye.query(sock, b"\x00secret")
        self.assertEqual(len(sock.sent), 3)


class Server(Case):
    def test_a_one_shot_container_is_removed_when_its_command_times_out(self):
        calls = []

        def run(command, **_):
            calls.append(command)
            if command[1] != "rm":
                raise subprocess.TimeoutExpired(command, 1)

        with mock.patch.object(server.subprocess, "run", run), self.assertRaises(subprocess.TimeoutExpired):
            server.docker("run", "--rm", "image", "cargo", "test")
        name = calls[0][calls[0].index("--name") + 1]
        self.assertEqual(calls[1], ["docker", "rm", "-f", "-v", name])
        calls.clear()
        with mock.patch.object(server.subprocess, "run", run), self.assertRaises(subprocess.TimeoutExpired):
            server.docker("cp", "a", "b")
        self.assertEqual(calls, [["docker", "cp", "a", "b"]], "only a container this call made is removed")

    def test_a_check_that_ran_no_tests_fails(self):
        none = "test result: ok. 0 passed; 0 failed; 0 ignored; 0 measured; 32 filtered out; finished in 0.00s"
        for output, args, passes in ((none, [], False), (none, ["--exact", "x"], False), ("", [], False),
                                     (none.replace("0 passed", "29 passed"), [], True),
                                     (none.replace("0 passed", "1 passed"), ["--exact", "x"], True)):
            with mock.patch.object(server, "docker", return_value=output), self.subTest(output=output, args=args):
                with contextlib.nullcontext() if passes else self.assertRaises(RuntimeError):
                    server.cargo_checks("none", "exe", {}, args)

    def test_the_command_limit_outlasts_the_live_tests_own_deadline(self):
        with mock.patch.object(server, "docker", return_value="test result: ok. 1 passed;") as docker:
            server.cargo_checks("none", "exe", {}, ["--exact", "x"])
        self.assertGreaterEqual(docker.call_args.kwargs["timeout"], 180 + 5 + 2 * 20 + 120)

    def test_staging_takes_the_runtime_and_nothing_private(self):
        for runtime in ("proton", "windows"):
            stage = self.root / runtime
            server.stage_binaries(self.install() if runtime == "proton" else self.root / "install", stage, runtime)
            names = {p.relative_to(stage).as_posix() for p in stage.rglob("*") if p.is_file()}
            win64 = server.WIN64.as_posix()
            self.assertIn(f"{win64}/tbb.dll", names)
            self.assertEqual(f"{win64}/steamclient64.dll" in names, runtime == "windows")
            self.assertFalse([n for n in names if "ArkApi" in n or "Saved" in n or "outside" in n or "BattlEye" in n])

    @unittest.skipUnless(os.name == "nt", "the native fixture needs Windows")
    def test_the_native_fixture_keeps_passwords_off_the_command_line(self):
        env = dict(ASA_ADMIN_PASSWORD="admin-secret", ASA_SERVER_PASSWORD="join-secret")
        install, stage = self.install(), self.root / "stage"
        ini = stage / "ShooterGame/Saved/Config/WindowsServer/GameUserSettings.ini"
        ini.parent.mkdir(parents=True)
        ini.write_text("[ServerSettings]\nRCONPort=27020\n")
        with mock.patch.object(server.subprocess, "Popen", side_effect=InterruptedError) as popen, self.assertRaises(InterruptedError):
            server.windows_test(install, stage, env, 1)
        self.assertNotIn("secret", " ".join(popen.call_args.args[0]))


class Cluster(Case):
    def test_the_operators_battleye_secrets_never_enter_the_fixture(self):
        seen = []

        def docker(*args, **_):
            for path in self.root.glob("hub-asa-cluster-*/**/BattlEye/*"):
                seen.append((path.name, path.read_text()))
            raise InterruptedError

        install = self.install()
        with mock.patch.object(tempfile, "tempdir", str(self.root)), mock.patch.object(cluster, "docker", docker), \
                self.assertRaises(InterruptedError):
            cluster.run(install, 1, True, False, False)
        files = dict(seen)
        self.assertEqual(set(files), {"BEServer_x64.dll", "BEServer_x64.cfg"})
        self.assertNotIn("operators-own", files["BEServer_x64.cfg"])
        self.assertIn("GameID asa", files["BEServer_x64.cfg"])
        self.assertEqual(files["BEServer_x64.cfg"].lower().count("rconport"), 1)

    def test_a_server_that_exits_is_not_judged_on_the_previous_maps_evidence(self):
        running = iter(("true", "false"))
        good = dict(cluster_mutex=True, cluster_id=True, cluster_dir=True, be_disabled=False, be_log=[])
        with mock.patch.object(cluster, "docker", lambda *a, **_: next(running) if a[0] == "inspect" else "id"), \
                mock.patch.multiple(cluster, ready=mock.DEFAULT, cargo_checks=mock.DEFAULT, check_storage=mock.DEFAULT), \
                mock.patch.object(cluster, "inspect_server", return_value=good), \
                mock.patch.object(cluster, "be_admin_probe", return_value={"authenticated": True}):
            with self.assertRaisesRegex(RuntimeError, "launch arguments did not match"):
                cluster.run(self.install(), 1, True, False, False)

    def save(self, *looks):
        looks = iter(looks)
        with mock.patch.object(cluster, "probe", lambda *a: json.dumps(next(looks))), mock.patch.object(cluster, "cargo_checks"), \
                mock.patch.object(cluster.time, "monotonic", mock.Mock(side_effect=range(0, 10_000, 10))), \
                contextlib.redirect_stdout(io.StringIO()) as out:
            cluster.verify_world_save("id", "TheIsland_WP", "exe", {})
        return out.getvalue()

    def test_a_save_counts_once_it_stops_growing(self):
        old, half, whole = ([["TheIsland_WP.ark", size, size]] for size in (10, 20, 30))
        self.assertIn("wrote 30 bytes", self.save(old, half, whole, whole))
        for looks in ([old] * 9, [old, []] + [[]] * 8, [old] + [[["TheIsland_WP.ark", 0, 5]]] * 8, [old, half] + [half * 2] * 8):
            with self.assertRaises(RuntimeError):
                self.save(*looks)

    def test_shared_storage_is_checked_both_ways(self):
        stored = {}

        def probe(container, code, name, token=None, user=None):
            self.assertEqual(user, "steam")
            if token is None:
                return stored.pop(name)[1]
            stored[name] = (container, token)

        with mock.patch.object(cluster, "probe", probe):
            cluster.check_storage(["a", "b"], "id")
        with mock.patch.object(cluster, "probe", lambda *a, **_: "other"), self.assertRaises(RuntimeError):
            cluster.check_storage(["a", "b"], "id")


class Mods(Case):
    def test_an_earlier_report_is_never_replaced(self):
        report = self.root / "report.json"
        report.write_text("earlier evidence")
        with mock.patch.object(mods, "hub_mod_flags", return_value=[[], []]), \
                mock.patch.object(mods, "docker", side_effect=InterruptedError), \
                self.assertRaises((FileExistsError, InterruptedError)):
            mods.run(self.install(), report)
        self.assertEqual(report.read_text(), "earlier evidence")

    def test_the_hub_helper_is_bounded_and_must_emit_both_profiles(self):
        line = 'HUB_MOD_FLAGS ["-mods=1"]\n'
        for text, passes in (("noise\n" + line * 2, True), (line, False), ("", False)):
            with mock.patch.object(mods.subprocess, "check_output", return_value=text) as run:
                with contextlib.nullcontext() if passes else self.assertRaises(RuntimeError):
                    self.assertEqual(mods.hub_mod_flags(), [["-mods=1"], ["-mods=1"]])
            self.assertIn("timeout", run.call_args.kwargs)

    def boot(self, *lines, selected=(mods.WAK, mods.SPYGLASS)):
        library = {"installedMods": [
            {"details": {"iD": project}, "installedFile": {"iD": 1, "filename": f"{project}-WindowsServer.zip"}, "pathOnDisk": f"83374/{project}_1"}
            for project in (mods.WAK, mods.SPYGLASS)]}

        def docker(command, source, target):
            text = json.dumps(library) if source.endswith("library.json") else "\n".join(lines)
            pathlib.Path(target).write_text(text, encoding="utf-8")

        phase = {"selected": list(selected)}
        with mock.patch.multiple(mods, ready=mock.DEFAULT, cargo_checks=mock.DEFAULT), mock.patch.object(mods, "docker", docker):
            mods.check_boot("id", phase, self.root, "exe", {})
        return phase

    LOG = ("[1]Full Startup: 25.67 seconds", "BattlEye successfully started.",
           *(f"Successfully installed mod 'n' (modId={i}, fileId=1)" for i in (mods.WAK, mods.SPYGLASS)),
           f"UShooterEngine::LoadGameMods Loading Mod A/B.uasset : {mods.WAK}",
           "UShooterEngine::LoadGameMods Using mod asset Package /WAK_LEVELS/P as PrimalGameDataOverride.",
           f"UShooterEngine::LoadGameMods Loading Mod A/C.uasset : {mods.SPYGLASS}",
           "UShooterEngine::LoadGameMods Merging mod asset Package /SuperSpyglassPlus/P with PrimalGameDataOverride.",
           *(f"[WAK_LEVELS] {s}" for s in ("Ignored DinoLevels: x", "Wild dino levels: mode High, x",
                                           "Wild dino levels: listening to new spawns", "Auto engrams ready: 813")))

    def test_a_boot_is_judged_on_order_install_config_and_protection(self):
        phase = self.boot(*self.LOG)
        self.assertTrue(phase["passed"])
        self.assertEqual(phase["load_order"], [mods.WAK, mods.SPYGLASS])
        swapped = list(self.LOG)
        swapped[4], swapped[6] = swapped[6], swapped[4]
        missing = [tuple(s for s in self.LOG if text not in s) for text in
                   ("BattlEye successfully", f"modId={mods.SPYGLASS}", "Ignored DinoLevels", "Merging mod asset")]
        for lines in (swapped, *missing):
            with self.subTest(lines=lines), self.assertRaises(RuntimeError):
                self.boot(*lines)

    def test_secrets_stay_out_of_the_report(self):
        phase = self.boot(*self.LOG, "LoadGameMods password=hunter2")
        self.assertNotIn("hunter2", json.dumps(phase))


if __name__ == "__main__":
    unittest.main()
