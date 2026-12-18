"""Runner checks using only fake lane commands: python -I tools/test_lanes.py."""

from contextlib import redirect_stdout
import io
import json
import os
from pathlib import Path
import shutil
import sys
import tempfile
import time
import unittest
from unittest import mock

sys.dont_write_bytecode = True
sys.path.insert(0, str(Path(__file__).resolve().parent))
import crate_guard
import lanes


def fake(code):
    return (sys.executable, "-I", "-c", code)


class LaneTests(unittest.TestCase):
    def setUp(self):
        self.root = Path(self.enterContext(tempfile.TemporaryDirectory())).resolve()
        self.evidence = self.root / "evidence"
        self.lock = self.root / "heavy.lock"
        self.console = self.enterContext(redirect_stdout(io.StringIO()))
        versions = {
            ("rustc", "-V"): "rustc fake",
            ("cargo", "-V"): None,
            ("git", "rev-parse", "HEAD"): "abcdef",
            ("git", "status", "--porcelain"): " M tracked",
        }
        self.enterContext(mock.patch.object(lanes, "probe", side_effect=lambda cmd, *_: versions.get(cmd)))
        self.table = {}

    def invoke(self, name):
        folders = set(self.evidence.iterdir()) if self.evidence.exists() else set()
        code = lanes.run(name, self.root, self.evidence, self.lock, self.table)
        folder, = set(self.evidence.iterdir()) - folders
        return code, json.loads((folder / "run.json").read_text(encoding="utf-8")), folder

    def test_pass_and_evidence_are_preserved_on_repeat(self):
        command = fake(
            "import os, sys; "
            "print(os.getcwd(), os.environ['CARGO_BUILD_JOBS'], flush=True); "
            "print('stderr', file=sys.stderr)"
        )
        self.table["list"] = lanes.Lane((command,))
        stamp = lanes.now().replace(second=0, microsecond=0)
        with mock.patch.object(lanes, "now", return_value=stamp):
            code, report, first = self.invoke("list")
            _, _, second = self.invoke("list")
        self.assertEqual(code, 0)
        self.assertEqual(first.name, stamp.strftime("%Y%m%d-%H%M-list"))
        self.assertEqual(second.name, first.name + "-2")
        self.assertEqual(report["exit_code"], 0)
        self.assertEqual(report["git_sha"], "abcdef")
        self.assertTrue(report["dirty"])
        self.assertTrue(report["platform"])
        self.assertEqual(report["toolchain"], {"rustc": "rustc fake", "cargo": None})
        step, = report["steps"]
        self.assertEqual(step["command"], list(command))
        self.assertEqual(step["exit_code"], 0)
        for entry in (report, step):
            self.assertLessEqual(entry["started_at"], entry["ended_at"])
        for log in ((first / step["log"]).read_text(), self.console.getvalue()):
            self.assertIn(f"{self.root} 4", log)
            self.assertIn("stderr", log)

    def test_missing_executable_fails(self):
        self.table["web"] = lanes.Lane(((str(self.root / "missing-node"),),))
        code, report, folder = self.invoke("web")
        self.assertEqual(code, 127)
        step, = report["steps"]
        self.assertEqual(step["exit_code"], 127)
        self.assertIn("missing-node", (folder / step["log"]).read_text())

    def test_streams_output_before_the_command_exits(self):
        ready = self.root / "ready"
        command = fake(
            "import time; from pathlib import Path\n"
            "print('hello from child', flush=True)\n"
            f"ready = Path({str(ready)!r})\n"
            "deadline = time.monotonic() + 3\n"
            "while not ready.exists() and time.monotonic() < deadline:\n"
            "    time.sleep(0.02)\n"
            "assert ready.exists()\n"
        )

        def console(*args, **kwargs):
            print(*args, **kwargs)
            if args and args[0].strip() == "hello from child":
                ready.touch()

        self.table["list"] = lanes.Lane((command,))
        with mock.patch.object(lanes, "print", console, create=True):
            code, _, _ = self.invoke("list")
        self.assertEqual(code, 0)

    def test_heavy_lock_refusal_preserves_holder(self):
        self.lock.mkdir()
        owner = self.lock / "owner.txt"
        owner.write_text("holder is another run", encoding="utf-8")
        self.table["win-suite"] = lanes.Lane((fake("raise AssertionError"),), heavy=True)
        code, report, _ = self.invoke("win-suite")
        self.assertNotEqual(code, 0)
        self.assertEqual(report["steps"], [])
        self.assertIn("holder is another run", self.console.getvalue())
        self.assertEqual(owner.read_text(encoding="utf-8"), "holder is another run")

    def test_linux_check_invokes_wsl_under_the_shared_lock(self):
        self.table = lanes.LANES
        common = self.root / "main checkout" / ".git"

        def run_wsl(*_):
            self.assertIn("lane=linux-check", (self.lock / "owner.txt").read_text(encoding="utf-8"))
            return 0

        with mock.patch.object(lanes, "git_common_dir", return_value=common), \
                mock.patch.object(lanes, "stream", side_effect=run_wsl) as stream:
            code, report, folder = self.invoke("linux-check")
        self.assertEqual(code, 0)
        self.assertTrue(lanes.LANES["linux-check"].heavy)
        self.assertFalse(report["uncommitted_changes_included"])
        self.assertEqual(stream.call_args.args[0], (
            "wsl", "-d", "Ubuntu", "--exec", "python3", "-I", "tools/lanes.py",
            "--wsl-linux-check", common.as_posix(), "abcdef", folder.as_posix(),
        ))
        self.assertFalse(self.lock.exists())

    def test_linux_check_runs_both_roles_and_lists_headless_tests(self):
        headless = ("--no-default-features", "--features", "headless")
        self.assertEqual(lanes.LINUX_CHECK_STEPS, (
            ("cargo", "check", "--locked", "--lib", *headless),
            ("cargo", "check", "--locked", "--lib"),
            ("cargo", "clippy", "--locked", "--all-targets", "--", "-D", "warnings"),
            ("cargo", "clippy", "--locked", "--all-targets", *headless, "--", "-D", "warnings"),
            ("cargo", "test", "--locked", *headless),
            ("cargo", "test", "--locked", *headless, "--", "--list"),
            ("cargo", "test", "--locked", "--lib"),
        ))

    def test_heavy_lane_refuses_a_lock_outside_the_shared_folder(self):
        # A clone outside wt/ must not invent its own lock folder and run beside another heavy lane.
        self.lock = self.root / "no-shared-folder" / "heavy.lock"
        self.table["win-suite"] = lanes.Lane((fake("raise AssertionError"),), heavy=True)
        code, report, _ = self.invoke("win-suite")
        self.assertNotEqual(code, 0)
        self.assertEqual(report["steps"], [])
        self.assertIn("ARKHUB_LANES_HEAVY_LOCK", report["error"])
        self.assertFalse(self.lock.parent.exists())

    def test_heavy_lock_owner_and_release_after_success_or_failure(self):
        for status in (0, 23):
            with self.subTest(status=status):
                command = fake(
                    "from pathlib import Path; "
                    f"print(Path({str(self.lock / 'owner.txt')!r}).read_text()); "
                    f"raise SystemExit({status})"
                )
                self.table["docker-contract"] = lanes.Lane((command,), heavy=True)
                code, report, folder = self.invoke("docker-contract")
                self.assertEqual(code, status)
                step, = report["steps"]
                self.assertEqual(step["exit_code"], status)
                log = (folder / step["log"]).read_text()
                for value in ("docker-contract", str(os.getpid()), report["started_at"]):
                    self.assertIn(value, log)
                self.assertFalse(self.lock.exists())

    def test_timeout_kills_child_tree_and_releases_lock(self):
        marker = self.root / "grandchild-survived"
        child = f"import time; from pathlib import Path; time.sleep(2); Path({str(marker)!r}).touch()"
        command = fake(
            "import subprocess, sys, time; "
            f"subprocess.Popen([sys.executable, '-I', '-c', {child!r}]); "
            "print('spawned', flush=True); time.sleep(4)"
        )
        self.table["win-suite"] = lanes.Lane((command,), heavy=True, timeout=1)

        def slow_console(*args, **kwargs):
            if args and args[0].strip() == "spawned":
                time.sleep(2.5)
            print(*args, **kwargs)

        with mock.patch.object(lanes, "print", slow_console, create=True):
            code, report, folder = self.invoke("win-suite")
        self.assertEqual(code, 124)
        step, = report["steps"]
        self.assertEqual(step["exit_code"], 124)
        self.assertTrue(step["timed_out"])
        self.assertIn("spawned", (folder / step["log"]).read_text())
        self.assertFalse(self.lock.exists())
        time.sleep(1)  # past the grandchild's own timer, so a survivor would have written the marker
        self.assertFalse(marker.exists())

    def test_light_continues_after_failure(self):
        self.table["light"] = lanes.LANES["light"]
        names = ("fmt", "clippy", "web", "package", "linux-tools", "crates")
        for name in names:
            self.table[name] = lanes.Lane((fake(f"raise SystemExit({17 if name == 'clippy' else 0})"),))
        code, report, _ = self.invoke("light")
        self.assertEqual(code, 17)
        self.assertEqual([step["lane"] for step in report["steps"]], list(names))
        self.assertEqual([step["exit_code"] for step in report["steps"]], [0, 17, 0, 0, 0, 0])

    def test_suite_isolates_and_removes_scratch_on_failure(self):
        if " " in str(self.root):
            self.skipTest("This machine's temporary directory contains a space")
        command = fake(
            "import json, os; from pathlib import Path; "
            "paths = {name: os.environ[name] for name in ('APPDATA', 'LOCALAPPDATA', 'TEMP', 'TMP')}; "
            "assert all(Path(path).is_dir() and ' ' not in path for path in paths.values()); "
            "Path(paths['APPDATA'], 'scratch-file').touch(); "
            "print(json.dumps(paths)); raise SystemExit(19)"
        )
        suite = lanes.LANES["win-suite"]
        self.table["win-suite"] = lanes.Lane((command,), heavy=suite.heavy,
                                            timeout=suite.timeout, isolated=suite.isolated)
        code, report, folder = self.invoke("win-suite")
        self.assertEqual(code, 19)
        step, = report["steps"]
        paths = json.loads((folder / step["log"]).read_text())
        scratch, = {Path(path).parent for path in paths.values()}
        self.assertEqual(paths["TMP"], paths["TEMP"])
        self.assertEqual(paths, {key: report["environment"][key] for key in paths})
        self.assertFalse(scratch.exists())
        self.assertFalse(self.lock.exists())

    def test_suite_scratch_cleanup_retries_transient_errors(self):
        self.table["win-suite"] = lanes.Lane((fake("pass"),), isolated=True)
        with mock.patch.object(tempfile, "gettempdir", return_value=str(self.root)), mock.patch(
            "shutil.rmtree", wraps=shutil.rmtree,
            side_effect=[PermissionError("locked"), PermissionError("locked"), mock.DEFAULT],
        ) as remove:
            code, report, _ = self.invoke("win-suite")
        scratch = Path(report["environment"]["TEMP"]).parent
        self.assertEqual(code, 0)
        self.assertEqual(remove.call_args_list, [mock.call(scratch)] * 3)
        self.assertFalse(scratch.exists())
        self.assertNotIn("Could not remove scratch folder", self.console.getvalue())

    def test_suite_scratch_left_behind_does_not_fail_a_passing_run(self):
        self.table["win-suite"] = lanes.Lane((fake("pass"),), isolated=True)
        with mock.patch("shutil.rmtree", side_effect=PermissionError("locked")):
            code, report, _ = self.invoke("win-suite")
        self.assertEqual(code, 0)
        scratch = Path(report["environment"]["TEMP"]).parent
        self.assertIn(str(scratch), self.console.getvalue())
        shutil.rmtree(scratch)

    def test_suite_fails_when_a_step_touches_the_canary_folders(self):
        touch = fake(
            "import os; from pathlib import Path; "
            "assert os.environ['ARK_HUB_TEST_RUN'] == '1' and 'ARK_HUB_DATA_ROOT' not in os.environ; "
            "Path(os.environ['APPDATA'], 'ArkServerHub', 'config.json').write_text('{}'); "
            "Path(os.environ['LOCALAPPDATA'], 'new.txt').touch()"
        )
        self.table["win-suite"] = lanes.Lane((touch,), isolated=True)
        with mock.patch.dict(os.environ, {"ARK_HUB_DATA_ROOT": "C:/elsewhere"}):
            code, report, _ = self.invoke("win-suite")
        self.assertEqual(code, 1)
        for changed in ("APPDATA/ArkServerHub/config.json", "LOCALAPPDATA/new.txt"):
            self.assertIn(changed, report["canary_changes"])

    def test_suite_fails_on_a_file_made_and_deleted_or_a_canary_made_read_only(self):
        for code in (
            "p = Path(os.environ['APPDATA'], 'ArkServerHub', 'gone.txt'); p.touch(); p.unlink()",
            "os.chmod(Path(os.environ['APPDATA'], 'canary.txt'), 0o444)",
        ):
            step = fake("import os, time; from pathlib import Path; time.sleep(0.05); " + code)
            self.table["win-suite"] = lanes.Lane((step,), isolated=True)
            result, report, _ = self.invoke("win-suite")
            self.assertEqual(result, 1, code)
            self.assertTrue(report["canary_changes"], code)

    def test_suite_passes_when_the_canary_folders_are_only_read(self):
        read = fake(
            "import os; from pathlib import Path; "
            "assert Path(os.environ['LOCALAPPDATA'], 'ArkServerHub', 'Logs', 'hub.log').read_text().startswith('canary')"
        )
        self.table["win-suite"] = lanes.Lane((read,), isolated=True)
        code, report, _ = self.invoke("win-suite")
        self.assertEqual(code, 0)
        self.assertEqual(report["canary_changes"], [])

    def test_suite_opts_out_of_build_tool_telemetry(self):
        step = fake(
            "import os; from pathlib import Path; "
            "assert os.environ['DOTNET_CLI_TELEMETRY_OPTOUT'] == '1'; "
            "os.environ.get('VSCMD_SKIP_SENDTELEMETRY') == '1' or "
            "Path(os.environ['LOCALAPPDATA'], 'VSApplicationInsights').mkdir()"
        )
        self.table["win-suite"] = lanes.Lane((step,), isolated=True)
        code, report, _ = self.invoke("win-suite")
        self.assertEqual(code, 0)
        self.assertEqual(report["canary_changes"], [])

    def test_suite_tolerates_only_the_visual_studio_telemetry_store(self):
        step = (
            "import os; from pathlib import Path; "
            "local = Path(os.environ['LOCALAPPDATA']); "
            "store = local / 'Microsoft/VSApplicationInsights/vstel123'; "
            "store.mkdir(parents=True, exist_ok=True); (store / 'events.trn').touch(); "
        )
        self.table["win-suite"] = lanes.Lane((fake(step),), isolated=True)
        code, report, _ = self.invoke("win-suite")
        self.assertEqual(code, 0)
        self.assertEqual(report["canary_changes"], [])

        step += "(local / 'Microsoft/unexpected').touch()"
        self.table["win-suite"] = lanes.Lane((fake(step),), isolated=True)
        code, report, _ = self.invoke("win-suite")
        self.assertEqual(code, 1)
        self.assertIn("LOCALAPPDATA/Microsoft/unexpected", report["canary_changes"])

    def test_suite_refuses_temp_path_with_a_space(self):
        spaced = self.root / "with space"
        spaced.mkdir()
        self.table["win-suite"] = lanes.Lane((fake("raise AssertionError"),), heavy=True, isolated=True)
        with mock.patch.object(lanes.tempfile, "gettempdir", return_value=str(spaced)):
            code, report, _ = self.invoke("win-suite")
        self.assertNotEqual(code, 0)
        self.assertEqual(report["steps"], [])
        self.assertIn("space", report["error"])
        self.assertEqual(list(spaced.iterdir()), [])
        self.assertFalse(self.lock.exists())


class SharedFolderTests(unittest.TestCase):
    def test_a_worktree_outside_wt_finds_the_main_checkouts_shared_folder(self):
        import subprocess
        with tempfile.TemporaryDirectory() as tmp:
            main, elsewhere = Path(tmp, "proj", "app"), Path(tmp, "t3", "x", "app")
            main.mkdir(parents=True)
            git = ["git", "-c", "user.name=t", "-c", "user.email=t@t"]
            subprocess.run(git + ["init", "-q", str(main)], check=True)
            subprocess.run(git + ["-C", str(main), "commit", "-q", "--allow-empty", "-m", "x"], check=True)
            subprocess.run(git + ["-C", str(main), "worktree", "add", "-q", str(elsewhere)], check=True)
            want = Path(tmp, "proj", "wt", "linux").resolve()
            self.assertEqual(lanes.shared_folder(elsewhere).resolve(), want)
            self.assertEqual(lanes.shared_folder(main).resolve(), want)


class CrateGuardTests(unittest.TestCase):
    NEEDED = "rustls v0.23.0\nring v0.17.0\ntungstenite v0.28.0\n"

    def test_reads_names_from_the_tree(self):
        self.assertEqual(crate_guard.crates("rustls v0.23.0\nsyn v2.0.0 (proc-macro)\nring v0.17.0 (*)\n\n"),
                         {"rustls", "syn", "ring"})

    def test_an_empty_list_fails(self):
        for role in crate_guard.ROLES:
            self.assertEqual(crate_guard.problems(role, crate_guard.crates("")),
                             [f"{role}: missing ring, rustls, tungstenite"])

    def test_banned_crates_fail_per_role(self):
        gui = crate_guard.crates(self.NEEDED + "eframe v0.37.0\nwinit v0.30.0\n")
        self.assertEqual(crate_guard.problems("desktop", gui), [])
        self.assertEqual(crate_guard.problems("headless", gui), ["headless: links eframe, winit"])
        tls = crate_guard.crates(self.NEEDED + "native-tls v0.2.0\nopenssl-sys v0.9.0\n")
        for role in crate_guard.ROLES:
            self.assertEqual(crate_guard.problems(role, tls), [f"{role}: links native-tls, openssl-sys"])


if __name__ == "__main__":
    unittest.main()
