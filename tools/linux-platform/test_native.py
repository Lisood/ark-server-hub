"""Checks that native.py's cases fail on what they are there to catch, without installing anything or being root:
python3 -B tools/linux-platform/test_native.py (Linux only)."""
import contextlib
import json
import os
import pathlib
import subprocess
import tempfile
import types
import unittest
from unittest import mock

import in_unit
import installer
import native
import stub


def done(code=0, out="", err=""):
    return subprocess.CompletedProcess([], code, out, err)


class NativeCases(unittest.TestCase):
    def setUp(self):
        folder = tempfile.TemporaryDirectory()
        self.addCleanup(folder.cleanup)
        self.tmp = pathlib.Path(folder.name)

    def fails(self, function, *args):
        with self.assertRaises(AssertionError):
            function(*args)

    def answers(self, *replies):
        """Every command native.py runs is answered from here in turn. run() itself is the real one."""
        return mock.patch.object(installer.subprocess, "run", side_effect=replies)

    def test_the_sandbox_needs_the_profile_new_process_ids_and_a_read_only_disk(self):
        good = dict(label="bwrap//&unpriv_bwrap (enforce)", pid=2, write="EROFS")
        self.assertEqual(native.sandboxed(json.dumps(good)), good)
        for wrong in (dict(label="unconfined"), dict(label="bwrap (unconfined)"), dict(pid=4000), dict(write=None), dict(write="EACCES")):
            self.fails(native.sandboxed, json.dumps(good | wrong))

    @unittest.skipIf(os.geteuid() == 0, "root may read every process's files")
    def test_the_game_unit_must_hide_the_hub_and_show_the_games_records(self):
        state, runtime, bus, games = (self.tmp / name for name in ("state", "runtime", "bus", "srv"))
        for path in (state / "games", runtime, bus, games):
            path.mkdir(parents=True)
        secret, record = state / "marker.json", state / "games/sandbox-check"
        record.touch()
        with contextlib.ExitStack() as stack:
            stack.enter_context(mock.patch.multiple(stub, STATE=state / "games", HIDDEN=(runtime, bus)))
            stack.enter_context(mock.patch.object(stub.grp, "getgrnam", return_value=types.SimpleNamespace(gr_gid=-1)))
            grant = stack.enter_context(mock.patch.object(stub.subprocess, "run", return_value=done(1)))
            stack.enter_context(mock.patch.object(in_unit, "GAMES", games))
            in_unit.in_unit(1, secret, record)
            for leak in (secret, runtime / "control.sock", bus / "system_bus_socket"):
                leak.touch()
                self.fails(in_unit.in_unit, 1, secret, record)
                leak.unlink()
            self.fails(in_unit.in_unit, 1, secret, state / "games/gone")
            grant.return_value = done(0)
            self.fails(in_unit.in_unit, 1, secret, record)
            grant.return_value = done(1)
            in_unit.in_unit(1, secret, record)

    def test_a_failed_query_is_not_a_clean_machine(self):
        with self.answers(done(0, "ssh.service loaded\n"), done(0, "ssh.service enabled\n")):
            self.assertEqual(native.leftover_units(), [])
        with self.answers(done(0, "ssh.service loaded\n"), done(0, "ark-hub-game@.service static\n")):
            self.assertEqual(native.leftover_units(), ["ark-hub-game@.service static"])
        for bad in (done(1, "", "Failed to connect to bus"), done(0, "")):
            with self.answers(bad):
                self.fails(native.leftover_units)
            with self.answers(done(0, "ssh.service loaded\n"), bad):
                self.fails(native.leftover_units)

    def test_the_account_and_group_must_be_kept_and_pgrep_must_work(self):
        with mock.patch.object(native.pwd, "getpwnam") as account, mock.patch.object(native.grp, "getgrnam") as group:
            with self.answers(done(1)):
                self.assertEqual(native.leftover_processes(), [])
            with self.answers(done(0, "77 ark-server-hubd\n")):
                self.assertEqual(native.leftover_processes(), ["77 ark-server-hubd"])
            with self.answers(done(2, "", "invalid user name")):
                self.fails(native.leftover_processes)
            for gone in (account, group):
                gone.side_effect = KeyError("gone")
                with self.answers(done(1)), self.assertRaises(KeyError):
                    native.leftover_processes()
                gone.side_effect = None

    def test_doctor_must_pass_for_both_and_name_the_loaded_profile_to_root(self):
        def doctor(detail, status="ok", code=0):
            return done(code, json.dumps(dict(checks=[dict(name="bwrap profile", status=status, detail=detail)])))
        loaded, rest = doctor("bwrap-userns-restrict is loaded"), (done(0, "0.1.0"), done(0, "{}"))
        with mock.patch.object(installer, "link", return_value="0.1.0"):
            for other in (loaded, doctor("another wording")):
                with self.answers(loaded, other, *rest):
                    native.native_doctor()
            for replies in ([doctor("AppArmor is disabled")], [loaded, doctor("missing", "fail", 9)], [loaded, doctor("missing", "fail")], [loaded, doctor("x", code=9)]):
                with self.answers(*replies):
                    self.fails(native.native_doctor)

    def test_the_package_case_never_installs_the_hub(self):
        nobody = done(1, "", f"install.sh: no account named {native.NOBODY}\n")
        missing = done(1, "", "Nothing was changed. Install the missing packages, then run this again:\n  sudo apt install polkitd xvfb\n")
        with mock.patch.multiple(native, WORK=self.tmp, BEFORE=self.tmp / "before.json", listing=lambda: {"/etc/a"}, release=mock.Mock(),
                                 unpack=lambda _: self.tmp):
            with self.answers(nobody) as commands:
                self.assertEqual(native.native_packages(), dict(installed=None))
            self.assertEqual(commands.call_args.args[0], ["bash", str(self.tmp / "install.sh"), "--admin", native.NOBODY])
            with self.answers(missing, done()) as commands:
                self.assertEqual(native.native_packages(), dict(installed="polkitd xvfb"))
            self.assertEqual(commands.call_args.args[0][-2:], ["polkitd", "xvfb"])
            for wrong in (done(0, "Ark Server Hub 0.1.0 is installed."), done(1, "", "damaged")):
                with self.answers(wrong):
                    self.fails(native.native_packages)

    def test_a_cut_short_key_or_identity_counts_as_lost(self):
        fixed = self.tmp / "host.json", self.tmp / "sealing.key"
        with mock.patch.multiple(native, STATE=self.tmp, GAMES=self.tmp / "none", FIXED=fixed):
            (self.tmp / "none").mkdir()
            for path in (*fixed, self.tmp / "hub.log"):
                path.write_text("whole")
            before = native.kept()
            (self.tmp / "hub.log").write_text("the Hub writes this one all the time")
            self.assertEqual(native.kept(), before)
            for path in fixed:
                path.write_text("")
                self.assertNotEqual(native.kept()[str(path)], before[str(path)])


if __name__ == "__main__":
    unittest.main()
