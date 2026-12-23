"""Windows publisher checks. All signing uses temporary keys unrelated to either release key."""
from pathlib import Path
import sys
import tempfile
import unittest
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parent))
import sign_release as signing
import package
import audit_release


def fixture(root, binaries=None):
    signing.PUBLIC = root / "public"
    signing.PRIVATE = root / "private"
    signing.PUBLIC.mkdir()
    signing.initialize()
    signing.check_keys()
    lane = root / "lane"
    lane.mkdir()
    # Exercise release links against the same documents the publisher will inspect inside the source ZIP.
    documents = ("README.md", "CHANGELOG.md", "GUIDE.md", "DISASTER_RECOVERY.md")
    files = [(name, (package.APP / name).read_bytes()) for name in (*documents, "LICENSE", "Cargo.toml", "Cargo.lock")]
    files += [("packaging/release-keys/" + p.name, p.read_bytes()) for p in signing.PUBLIC.iterdir()]
    version = package.package_version(files)
    revision = package.git(package.APP, "rev-parse", "HEAD").decode().strip()
    program, source = package.archive_names(version)
    desktop = (binaries / "ark-server-hub.exe").read_bytes() if binaries else b"test desktop"
    cli = (binaries / "ark-server-hubctl.exe").read_bytes() if binaries else b"test CLI"
    package.write_program_zip(lane / program, revision, desktop, files, b"test notices", cli)
    package.write_source_zip(lane / source, revision, desktop, files, cli)
    sums = package.sums_text([(name, (lane / name).read_bytes()) for name in (program, source)])
    (lane / package.SUMS).write_bytes(sums.encode())
    return lane, version, revision


class Publisher(unittest.TestCase):
    def test_audit_checks_tag_lock_and_signature(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            lane, version, revision = fixture(root)
            lock = (package.APP / "Cargo.lock").read_bytes()
            for role in signing.ROLES:
                folder = root / role
                signing.prepare(folder, [lane], role)
                with patch.object(audit_release, "KEYS", signing.PUBLIC), patch.object(package, "git") as git:
                    git.side_effect = [revision.encode(), lock]
                    self.assertEqual(audit_release.verify(folder, "v" + version), lock)
                    git.side_effect = [b"0" * 40]
                    with self.assertRaisesRegex(SystemExit, "release tag"):
                        audit_release.verify(folder, "v" + version)
                    git.side_effect = [revision.encode(), b"changed"]
                    with self.assertRaisesRegex(SystemExit, "Cargo.lock"):
                        audit_release.verify(folder, "v" + version)
                    (folder / package.SUMS).write_bytes(b"changed")
                    with self.assertRaises(SystemExit):
                        audit_release.verify(folder, "v" + version)

    def test_refuses_mismatched_keys_or_damaged_archives(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            lane, version, _ = fixture(root)
            folder = root / "refused"
            with patch.object(signing, "signature", side_effect=AssertionError):
                backup = signing.public_path("backup")
                backup.write_bytes(signing.public_path("release").read_bytes())
                with self.assertRaisesRegex(SystemExit, "correct backup public key"):
                    signing.prepare(folder, [lane], "release")
                (lane / package.archive_names(version)[0]).write_bytes(b"cut short")
                with self.assertRaisesRegex(SystemExit, "digest"):
                    signing.prepare(folder, [lane], "release")
            self.assertFalse((folder / package.SIGNATURE).exists())

    def test_prepare_and_draft(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            lane, version, revision = fixture(root)
            with self.assertRaisesRegex(SystemExit, "Refusing to replace"):
                signing.initialize()
            for role in signing.ROLES:
                folder = root / role
                signing.prepare(folder, [lane], role)
                # Even correctly signed files may no longer meet an updater limit.
                for field in ("MAX_ARCHIVE", "MAX_SUMS", "MAX_SIGNATURE", "MAX_MANIFEST", "MAX_UNPACKED"):
                    with self.subTest(field=field), patch.object(package, field, 1), patch("subprocess.check_output") as git, patch("subprocess.run") as gh:
                        with self.assertRaises(SystemExit):
                            signing.draft(folder, role)
                        git.assert_not_called()
                        gh.assert_not_called()
                with self.assertRaises(SystemExit):
                    signing.prepare(folder, [lane], role)
                for refs in ("", f"{'0' * 40}\trefs/tags/v{version}\n"):
                    with patch("subprocess.check_output", return_value=refs), patch("subprocess.run") as gh:
                        with self.assertRaisesRegex(SystemExit, "Push"):
                            signing.draft(folder, role)
                        gh.assert_not_called()
                with patch("subprocess.check_output", return_value=f"{revision}\trefs/tags/v{version}\n"), patch("subprocess.run") as gh:
                    signing.draft(folder, role)
                    command = gh.call_args.args[0]
                    self.assertIn("--draft", command)
                    self.assertIn("--notes-file", command)
                    self.assertNotIn("--generate-notes", command)
                    expected = signing.release_docs.check(lambda name: (package.APP / name).read_bytes())
                    self.assertTrue(gh.call_args.kwargs["input"].startswith(expected.encode("utf-8") + b"\n\n"))
                    self.assertIn(f"/blob/v{version}/README.md#install-or-upgrade-on-windows".encode(), gh.call_args.kwargs["input"])
                    self.assertEqual("--prerelease" in command, "-" in version.partition("+")[0])
                    self.assertEqual({Path(p).name for p in command[-5:]},
                                     {*package.archive_names(version), package.RELEASE_MANIFEST, package.SUMS, package.SIGNATURE})
                (folder / package.SUMS).write_bytes(b"changed")
                with self.assertRaises(SystemExit), patch("subprocess.run", side_effect=AssertionError):
                    signing.draft(folder, role)


if __name__ == "__main__":
    if len(sys.argv) == 4 and sys.argv[1] == "--smoke":
        directory = Path(sys.argv[2])
        lane, _, _ = fixture(directory, Path(sys.argv[3]))
        signing.prepare(directory / "prepared", [lane], "release")
    else:
        unittest.main()
