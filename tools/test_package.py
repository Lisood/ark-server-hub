"""Checks for tools/package.py, on a throwaway git repository: python -I tools/test_package.py"""
import base64
import gzip
import hashlib
import io
import json
import os
import pathlib
import shutil
import subprocess
import sys
import random
import re
import tarfile
import tempfile
import threading
import tomllib
import unittest
import warnings
import zipfile
from unittest import mock

sys.path.insert(0, str(pathlib.Path(__file__).resolve().parent))
import minisign_lite  # noqa: E402
import package  # noqa: E402
import release_docs

VERSION = "9.9.9"
NOTICES = b"Third-party notices\nfor the test\n"
# What std_licences() reads from a toolchain, for tests that aren't about it.
STD = [("COPYRIGHT-library.html", "std notice\n")]


def run_git(folder, *args):
    subprocess.run(["git", "-c", "user.name=tester", "-c", "user.email=tester@example.invalid", "-c", "core.autocrlf=false", "-C", str(folder), *args], check=True, capture_output=True)


class ImportReferences(unittest.TestCase):
    def test_import_scope(self):
        manager = b"Ark" + b"ASM"
        package.check_import_references([("README.md", b"Import settings from " + manager)])
        for path, data in [("src/launch.rs", b"// " + manager.lower()),
                           ("README.md", b"Overview\n" + manager),
                           ("assets/" + manager.decode() + ".dll", b"\0")]:
            with self.subTest(path=path), self.assertRaises(SystemExit):
                package.check_import_references([(path, data)])


class DocumentationTests(unittest.TestCase):
    def test_refresh_only_replaces_the_marked_section(self):
        original = "intro\n<!-- release -->old<!-- /release -->\nend"
        changes = "# Releases\n\n## v2.0.0\n\nNew settings.\n\n## v1.0.0\n\nOld notes."
        updated, notes = release_docs.render(original, changes, "2.0.0")
        self.assertEqual(notes, "New settings.")
        self.assertEqual(updated, original.replace("old", "\n## Changes in v2.0.0\n\nNew settings.\n"))
        self.assertEqual(release_docs.render(updated, changes, "2.0.0"), (updated, notes))
        for page, log in [(original, changes.replace("2.0.0", "3.0.0")), (original, changes + "\n## v2.0.0"),
                          (original, changes.replace(notes, "")), (original * 2, changes), ("no markers", changes)]:
            with self.subTest(page=page, log=log), self.assertRaises(SystemExit):
                release_docs.render(page, log, "2.0.0")

    def test_stale_notes_block_release(self):
        read = lambda name: (package.APP / name).read_bytes()
        release_docs.check(read)
        with self.assertRaisesRegex(SystemExit, "Stale README"):
            release_docs.check(lambda name: read(name).replace(b"## Changes in v", b"## Old v"))
        with self.assertRaisesRegex(SystemExit, "manifest"):
            release_docs.check(read, "wrong")

    def test_notes_keep_the_layout_and_plain_words(self):
        good = "Windows x64\n\nWorlds are safer.\n\n### New\n\n- A switch.\n\n### Fixed\n\n- A crash.\n\n[Guide](https://a.example/" + "x" * 400 + ")"
        release_docs.check_style(good)
        for bad in (good.replace("### New", "### Highlights"), good.replace("### New", "### Known limits"),
                    good.replace("A switch.", "A switch. " * 31), good.replace("A switch.", "A switch \u2014 at last."),
                    good.replace("A switch.", "A seamless switch.")):
            with self.subTest(bad=bad[:80]), self.assertRaises(SystemExit):
                release_docs.check_style(bad)

    def test_notes_validate_the_candidate_revision(self):
        repo = "https://github.com/Lisood/ark-server-hub/"
        guide = repo + "blob/v2.0.0/GUIDE.md"
        compare = repo + "compare/v1.0.0...v2.0.0"

        def check(link):
            changes = f"## v2.0.0\n\n[Details]({link})\n\n## v1.0.0\n\nEarlier."
            page, _ = release_docs.render("<!-- release --><!-- /release -->", changes, "2.0.0")
            files = {"Cargo.toml": '[package]\nversion = "2.0.0"', "README.md": page,
                     "GUIDE.md": "## What's new?\n## What's new?", "CHANGELOG.md": changes}
            return release_docs.check(lambda name: files[name].encode())

        check(guide + "#whats-new-1")
        check(compare)
        self.assertEqual(release_docs.heading_ids("~~~text\n# Hidden\n~~~\n## Visible"), {"visible"})
        for notes in ("[Guide][g]\n\n[g]: GUIDE.md", "<http://example.org>", "[Guide](https://[broken)"):
            with self.subTest(notes=notes), self.assertRaises(SystemExit):
                release_docs.check_links(notes, lambda name: "", "v2.0.0", "v1.0.0")
        for link in ("GUIDE.md", guide + "#whats-new-2", guide.replace("v2.0.0", "main"),
                     guide.replace("GUIDE", "MISSING"), guide.replace("GUIDE", "../outside"),
                     compare.replace("v1.", "v0."), compare.replace("v2.", "v3.")):
            with self.subTest(link=link), self.assertRaises(SystemExit):
                check(link)
        with self.assertRaisesRegex(SystemExit, "subheadings"):
            release_docs.render("<!-- release --><!-- /release -->", "## v2.0.0\nA\n## More\nB", "2.0.0")

    def test_documentation_links(self):
        docs = ("README.md", "GUIDE.md", "SECURITY.md", "CONTRIBUTING.md", "packaging/RELEASING.md",
                "CHANGELOG.md", "DISASTER_RECOVERY.md", "REMOTE_BACKUP_UX.md")
        # What packaging reads, so a line it refuses fails here and not after a release build.
        tracked = package.git(package.APP, "ls-files", "-z").decode().split("\0")[:-1]
        package.check_import_references([(name, (package.APP / name).read_bytes()) for name in tracked
                                         if not package.excluded(name.split("/"))])
        for name in docs:
            path = package.APP / name
            text = path.read_text("utf-8")
            for link in re.findall(r"\]\((?!https?://)([^)]+)\)", text):
                relative, _, anchor = link.partition("#")
                target = path.parent / relative if relative else path
                with self.subTest(name=name, link=link):
                    self.assertTrue(target.is_file(), link)
                    if anchor:
                        self.assertIn(anchor, release_docs.heading_ids(target.read_text("utf-8")))
        readme = (package.APP / "README.md").read_text("utf-8")
        self.assertTrue((package.APP / "assets/icon.png").is_file())
        for image in ("stats-running", "restore", "game-settings", "mod-updates"):
            self.assertRegex(readme, rf"!\[[^\]]+\]\(assets/screenshots/{image}\.png\)")
        self.assertIn("## Explore the desktop\n", readme)
        self.assertIn("[Full feature list](#full-feature-list)", readme)

    def test_program_readme_links_to_gallery_and_preserves_instructions(self):
        source = (package.APP / "README.md").read_bytes()
        guide = (package.APP / "GUIDE.md").read_bytes()
        output = package.program_readme(source, "a" * 40, guide)
        self.assertIn(b"#explore-the-desktop", output)
        self.assertNotIn(b"assets/screenshots/", output)
        self.assertNotIn(b"assets/icon.png", output)
        self.assertTrue(output.startswith(b"# Ark Server Hub\n"))
        features = output.split(b"## Full feature list\n", 1)[1].split(b"\n## ", 1)[0]
        for label in (b"Dedicated server setup", b"CurseForge mods", b"Selective restore", b"Player history"):
            self.assertIn(b"| **" + label + b"** |", features)
        base = b"https://github.com/Lisood/ark-server-hub/blob/" + b"a" * 40 + b"/"
        for path in (b"packaging/release-keys/ark-server-hub-release.pub", b"packaging/release-keys/ark-server-hub-backup.pub",
                     b"packaging/RELEASING.md", b"SECURITY.md#report-a-vulnerability-privately"):
            self.assertIn(base + path, output)
        self.assertIn(base + b"src/engine/startup.rs", output)
        self.assertIn(base + b"CONTRIBUTING.md#building", output)
        self.assertIn(b"](#choosing-an-import-source)", output)
        self.assertNotIn(b"](GUIDE.md", output)
        self.assertIn(b"### Choosing an import source", output)
        self.assertIn(b"## Privacy and network connections", output)
        start = b"<!-- release -->"
        expected = source[source.index(start):].rstrip() + b"\n\n---\n\n" + guide
        expected = expected.replace(b"](GUIDE.md#", b"](#").replace(b"](README.md#", b"](#")
        self.assertEqual(output[output.index(start):].replace(base, b""), expected)


class PackageTests(unittest.TestCase):

    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        root = pathlib.Path(self.temp.name)
        self.app = root / "app"
        (self.app / "src").mkdir(parents=True)
        for name, text in [("README.md", "read me\n"), ("LICENSE", "licence\n"), ("src/a.rs", "fn a() {}\n"),
                           ("Cargo.toml", f'[package]\nname = "x"\nversion = "{VERSION}"\n'), ("CODE_REVIEW.md", "weaknesses\n")]:
            (self.app / name).write_bytes(text.encode())
        run_git(self.app, "init", "-q")
        run_git(self.app, "add", ".")
        run_git(self.app, "commit", "-q", "-m", "first")
        self.revision = package.git(self.app, "rev-parse", "HEAD").decode().strip()
        # What a working folder collects that no release should hold.
        (self.app / "CODE_REVIEW_LIVE.md").write_text("private notes\n")
        (self.app / "src" / "scratch.rs").write_text("fn scratch() {}\n")
        self.exe = root / "ark-server-hub.exe"
        self.cli = root / "ark-server-hubctl.exe"
        self.write_exes(self.revision)
        self.exe.with_name(package.PDB_NAME).write_bytes(b"symbols")
        self.dist = self.app / "dist"
        self.dist.mkdir()
        self.program, self.source = package.archive_names(VERSION)
        self.symbols = f"{package.PRIVATE}/ark-server-hub-{VERSION}.pdb"
        self.old = {name: f"previous {name}".encode() for name in (self.program, self.source, package.SUMS, self.symbols)}
        (self.dist / package.PRIVATE).mkdir()
        for name, data in self.old.items():
            (self.dist / name).write_bytes(data)

    @staticmethod
    def exe_with(build, version=VERSION):
        # The resource compiler's "ProductVersion", aligned to four bytes, then its value, all UTF-16.
        details = "ProductVersion\0".encode("utf-16-le") + b"\0\0" + version.encode("utf-16-le") + b"\0\0"
        return b"MZ\0\0 program bytes ark-server-hub-build-id=" + build.encode() + b"; " + details + b" more bytes"

    def write_exes(self, revision):
        self.exe.write_bytes(self.exe_with(revision))
        self.cli.write_bytes(b"MZ\0\0 console ark-server-hub-build-id=" + revision.encode() + b";")

    def package(self, **more):
        return package.package(app=self.app, exe=self.exe, dist=self.dist, notices=NOTICES, **more)

    def assert_old_files_kept(self):
        for name, data in self.old.items():
            self.assertEqual((self.dist / name).read_bytes(), data, f"{name} was replaced")
        leftovers = sorted(p.relative_to(self.dist).as_posix() for p in self.dist.rglob("*") if p.is_file() and p.name != ".package.lock")
        self.assertEqual(leftovers, sorted(self.old), "something was left beside the files")

    def test_untracked_files_stay_out_of_both_archives(self):
        self.package()
        for name, prefix in ((self.program, "ark-server-hub/"), (self.source, "ark-server-hub-source/")):
            with zipfile.ZipFile(self.dist / name) as z:
                names = z.namelist()
            self.assertIn(prefix + ("README.md"), names)
            self.assertFalse([n for n in names if "CODE_REVIEW_LIVE" in n or "scratch" in n], names)
        with zipfile.ZipFile(self.dist / self.source) as z:
            self.assertIn("ark-server-hub-source/src/a.rs", z.namelist())

    def test_tracked_review_notes_are_not_published_either(self):
        private_paths = (
            "BETA_3_PLAN.md",
            "BETA_4_PLAN.md",
            "BETA_10_PLAN.md",
            "FINDINGS.md",
            "MECHANICS.md",
            "mechanics.json",
            "reference/original-ui.json",
            "reference/original-main-window.svg",
            ".hallmark/salt",
        )
        for path in private_paths:
            private_file = self.app / path
            private_file.parent.mkdir(exist_ok=True)
            private_file.write_text("private notes\n")
        run_git(self.app, "add", "--", *private_paths)
        run_git(self.app, "commit", "-q", "-m", "add private notes")
        self.write_exes(package.git(self.app, "rev-parse", "HEAD").decode().strip())

        self.package()
        for name in (self.program, self.source):
            with zipfile.ZipFile(self.dist / name) as z:
                names = z.namelist()
                self.assertFalse([n for n in names if "CODE_REVIEW" in n], names)
                self.assertFalse({n.split("/", 1)[1] for n in names}.intersection(private_paths), names)

    def test_tracked_linux_release_plan_stays_out_of_the_source_archive(self):
        name = "LINUX_RELEASE_PLAN.md"
        (self.app / name).write_text("internal Linux release plan\n")
        run_git(self.app, "add", "--", name)
        run_git(self.app, "commit", "-q", "-m", "add Linux release plan")
        self.write_exes(package.git(self.app, "rev-parse", "HEAD").decode().strip())

        self.package()
        with zipfile.ZipFile(self.dist / self.source) as z:
            self.assertNotIn(f"ark-server-hub-source/{name}", z.namelist())

    def test_archives_are_named_for_the_version_and_the_source_is_only_in_the_source_zip(self):
        self.assertEqual((self.program, self.source), (f"ark-server-hub-{VERSION}.zip", f"ark-server-hub-{VERSION}-source.zip"))
        self.package()
        with zipfile.ZipFile(self.dist / self.program) as z:
            self.assertEqual(z.namelist(), [
                "ark-server-hub/ark-server-hub.exe",
                "ark-server-hub/arkhub.exe",
                "ark-server-hub/MANIFEST.json",
                "ark-server-hub/README.md",
                "ark-server-hub/LICENSE",
                "ark-server-hub/THIRD-PARTY-NOTICES.txt",
            ])
            self.assertEqual(z.read("ark-server-hub/arkhub.exe"), self.cli.read_bytes())
        with zipfile.ZipFile(self.dist / self.source) as z:
            self.assertIn("ark-server-hub-source/src/a.rs", z.namelist())
            self.assertNotIn("ark-server-hub-source/arkhub.exe", z.namelist())

    def test_a_version_that_isnt_plain_is_refused(self):
        (self.app / "Cargo.toml").write_text('[package]\nname = "x"\nversion = "1.0/../../x"\n')
        run_git(self.app, "commit", "-q", "-am", "odd")
        self.exe.write_bytes(self.exe_with(package.git(self.app, "rev-parse", "HEAD").decode().strip()))
        with self.assertRaisesRegex(SystemExit, "semantic version"):
            self.package()
        self.assert_old_files_kept()

    def test_notices_are_made_from_the_revision_not_the_working_folder(self):
        seen = {}

        def fake(folder, linked=None, **more):
            seen["cargo"] = (pathlib.Path(folder) / "Cargo.toml").read_text()
            seen["linked"] = linked
            return NOTICES

        # The working folder moves on without a commit, as notices come from what is packaged.
        (self.app / "Cargo.toml").write_text('[package]\nname = "x"\nversion = "0.0.0"\n[dependencies]\nnewcrate = "1"\n')
        with mock.patch.object(package, "third_party_notices", fake), mock.patch.object(package, "cargo_linked", return_value={("a", "1")}):
            package.package(app=self.app, exe=self.exe, dist=self.dist, allow_dirty=True)
        self.assertIn(f'version = "{VERSION}"', seen["cargo"])
        self.assertNotIn("newcrate", seen["cargo"])
        self.assertEqual(seen["linked"], {("a", "1")})

    def test_checksums_are_published_beside_the_archives(self):
        self.package()
        lines = (self.dist / package.SUMS).read_text(encoding="utf-8").splitlines()
        self.assertEqual(lines, [f"{hashlib.sha256((self.dist / name).read_bytes()).hexdigest()}  {name}" for name in (self.program, self.source)])
        self.assertEqual((self.dist / self.symbols).read_bytes(), b"symbols")

    def test_a_program_without_its_symbols_is_refused(self):
        self.exe.with_name(package.PDB_NAME).unlink()
        with self.assertRaisesRegex(SystemExit, "pdb"):
            self.package()
        self.assert_old_files_kept()

    def test_manifest_records_the_revision_and_program_hash(self):
        self.package()
        digest = hashlib.sha256(self.exe.read_bytes()).hexdigest()
        cli_digest = hashlib.sha256(self.cli.read_bytes()).hexdigest()
        for name, prefix in ((self.program, "ark-server-hub"), (self.source, "ark-server-hub-source")):
            with zipfile.ZipFile(self.dist / name) as z:
                found = json.loads(z.read(prefix + "/MANIFEST.json"))
            self.assertEqual(found, {"package": name, "revision": self.revision,
                                     "program_sha256": digest, "cli_sha256": cli_digest, "source_files": 4})
        with zipfile.ZipFile(self.dist / self.program) as z:
            self.assertEqual(hashlib.sha256(z.read("ark-server-hub/ark-server-hub.exe")).hexdigest(), digest)

    def test_a_modified_tracked_file_is_refused_or_packaged_as_committed(self):
        (self.app / "src" / "a.rs").write_bytes(b"fn changed() {}\n")
        with self.assertRaises(SystemExit):
            self.package()
        self.assert_old_files_kept()
        self.package(allow_dirty=True)
        with zipfile.ZipFile(self.dist / self.source) as z:
            self.assertEqual(z.read("ark-server-hub-source/src/a.rs"), b"fn a() {}\n")

    def test_archive_attributes_cannot_omit_or_rewrite_committed_source(self):
        (self.app / ".gitattributes").write_bytes(b"src/a.rs export-ignore\nsrc/version export-subst\n")
        (self.app / "src" / "version").write_bytes(b"$Format:%H$\n")
        (self.app / "src" / "caf\u00e9").write_bytes(b"with CRLF\r\n\x00")
        run_git(self.app, "add", ".gitattributes", "src/version", "src/caf\u00e9")
        run_git(self.app, "commit", "-q", "-m", "attributes")
        revision = package.git(self.app, "rev-parse", "HEAD").decode().strip()
        self.write_exes(revision)
        (self.app / ".git" / "info" / "attributes").write_bytes(b"src/caf* export-ignore\n")
        self.package()
        with zipfile.ZipFile(self.dist / self.source) as z:
            prefix = "ark-server-hub-source/"
            self.assertEqual(z.read(prefix + "src/version"), b"$Format:%H$\n")
            self.assertEqual(z.read(prefix + "src/a.rs"), b"fn a() {}\n")
            self.assertEqual(z.read(prefix + "src/caf\u00e9"), b"with CRLF\r\n\x00")

    def test_a_program_from_another_revision_is_refused(self):
        self.exe.write_bytes(self.exe_with("abcdef0"))
        with self.assertRaisesRegex(SystemExit, "built from revision abcdef0"):
            self.package()
        # Built from modified files, even with --allow-dirty and a stash afterwards.
        self.exe.write_bytes(self.exe_with(self.revision + "-dirty"))
        with self.assertRaisesRegex(SystemExit, "modified files"):
            self.package(allow_dirty=True)
        self.exe.write_bytes(b"MZ no build id at all")
        with self.assertRaises(SystemExit):
            self.package()
        self.assert_old_files_kept()

    def test_missing_or_outdated_cli_is_refused(self):
        self.cli.unlink()
        with self.assertRaisesRegex(SystemExit, "ark-server-hubctl.exe is missing"):
            self.package()
        self.cli.write_bytes(self.exe_with("abcdef0"))
        with self.assertRaisesRegex(SystemExit, "ark-server-hubctl.exe: .*built from revision abcdef0"):
            self.package()
        # Each program carries exactly one build id, even when a second copy names the same revision.
        self.cli.write_bytes(b"MZ\0\0" + 2 * (b" ark-server-hub-build-id=" + self.revision.encode() + b";"))
        with self.assertRaisesRegex(SystemExit, "ark-server-hubctl.exe: .*names 2 build ids"):
            self.package()
        self.assert_old_files_kept()

    def test_windows_programs_must_run_without_a_visual_cpp_installation(self):
        for exe, dll in [(self.exe, b"VCRUNTIME140.dll"), (self.cli, b"vcruntime140_1.DLL"), (self.cli, b"msvcp140.dll")]:
            with self.subTest(dll=dll):
                original = exe.read_bytes()
                exe.write_bytes(original + dll + b"\0")
                with self.assertRaisesRegex(SystemExit, "Visual C\\+\\+ runtime"):
                    self.package()
                self.assert_old_files_kept()
                exe.write_bytes(original)

    def test_a_program_naming_the_build_pcs_folders_is_refused(self):
        home = r"C:\Users\someone"
        for text in (home + r"\.cargo\registry\src\index.crates.io-1\x-1.0\src\lib.rs", r"D:\Users\other" r" person\.rustup\toolchains\x",
                     home + "/Documents/app/src/main.rs", home.lower() + r"\Documents\app"):
            with self.subTest(text=text):
                self.exe.write_bytes(self.exe_with(self.revision) + text.encode())
                with self.assertRaisesRegex(SystemExit, "build PC's folders"):
                    self.package(folders=[pathlib.Path(home)])
                self.assert_old_files_kept()
        # The generic registry path is caught for an account nobody told it about.
        self.exe.write_bytes(self.exe_with(self.revision) + rb"C:\Users\any" rb"one\.cargo\registry")
        with self.assertRaisesRegex(SystemExit, "build PC's folders"):
            self.package(folders=[])
        # A program built with the remapped names carries none of them.
        self.exe.write_bytes(self.exe_with(self.revision) + rb"cargo\registry\src\index.crates.io-1\x-1.0\src\lib.rs")
        self.package(folders=[pathlib.Path(home), self.app])

    def test_the_build_maps_each_folder_to_a_short_name_without_naming_a_person(self):
        with mock.patch.dict(os.environ, {"USERPROFILE": r"C:\Users\a b", "CARGO_HOME": r"C:\cargo home", "RUSTUP_HOME": r"C:\rustup"}):
            flags = package.remap_flags(pathlib.Path(r"C:\work\ark app"))
        self.assertEqual(flags, [r"--remap-path-prefix=C:\Users\a b=home", r"--remap-path-prefix=C:\rustup=rustup",
                                 r"--remap-path-prefix=C:\cargo home=cargo", r"--remap-path-prefix=C:\work\ark app=ark-server-hub"])
        with mock.patch.dict(os.environ, {"USERPROFILE": r"C:\Users\a=b"}):
            with self.assertRaisesRegex(SystemExit, "'='"):
                package.remap_flags(pathlib.Path(r"C:\work"))

    @unittest.skipUnless(shutil.which("cargo"), "cargo isn't installed here")
    def test_cargo_and_rustc_really_take_the_flags_even_from_a_folder_with_a_space(self):
        # A real crate whose folder has a space, built by cargo with the packager's own environment: the flags reach
        # rustc whole, and what rustc writes into the program no longer holds the folder.
        # A dependency outside the project, as a registry crate is, is given to rustc by its absolute path, and a panic
        # inside it carries that path into the program.
        root = pathlib.Path(self.temp.name)
        cargo_home = root / "a cargo home"
        project, dep = root / "a project", cargo_home / "registry" / "inner"
        for folder, name in ((project, "probe"), (dep, "inner")):
            (folder / "src").mkdir(parents=True)
            (folder / "Cargo.toml").write_text(f'[package]\nname = "{name}"\nversion = "0.0.1"\nedition = "2021"\n\n[workspace]\n'
                                               + (f'\n[dependencies]\ninner = {{ path = "{dep.as_posix()}" }}\n' if name == "probe" else ""))
        (dep / "src" / "lib.rs").write_text("pub fn at(v: &[u32], i: usize) -> u32 { v[i] }\n")
        (project / "src" / "main.rs").write_text("fn main() { let v: Vec<u32> = std::env::args().map(|_| 1).collect(); println!(\"{}\", inner::at(&v, 9)); }\n")

        def build(env, target):
            built = subprocess.run(["cargo", "build", "--release", "-v", "--offline"], cwd=project, capture_output=True, text=True,
                                   env={**env, "CARGO_TARGET_DIR": str(root / target)})
            self.assertEqual(built.returncode, 0, built.stderr)
            return built.stderr.replace('"', ""), (root / target / "release" / ("probe.exe" if os.name == "nt" else "probe")).read_bytes()

        # Without the flags the program does carry the dependency's folder, so the check below proves something.
        _, plain = build({k: v for k, v in os.environ.items() if k not in ("RUSTFLAGS", "CARGO_ENCODED_RUSTFLAGS")}, "plain")
        self.assertEqual(package.private_paths(plain, [dep]), [str(dep)], "the control build should hold the dependency's folder")
        # The packager's own environment, with cargo's home where the dependency sits as a registry crate does.
        with mock.patch.dict(os.environ, {"RUSTFLAGS": "-Cdebuginfo=0", "CARGO_HOME": str(cargo_home)}):
            env = package.release_env(project)
            flags = package.remap_flags(project)
        self.assertNotIn("RUSTFLAGS", env)
        shown, remapped = build(env, "remapped")
        for flag in flags:
            self.assertIn(flag, shown, "rustc was not given the flag whole")
        self.assertEqual(package.private_paths(remapped, [project, dep]), [])
        self.assertTrue(b"cargo\\registry\\inner" in remapped or b"cargo/registry/inner" in remapped, "the dependency's path is there under its short name")

    def test_a_remapped_path_is_gone_and_an_unmapped_one_is_found_in_every_encoding(self):
        folder = "C:\\Users\u00c9mile\\work"
        for label, data in (("utf-8", folder.encode("utf-8")), ("utf-8 upper case", folder.upper().encode("utf-8")),
                            ("utf-16", folder.encode("utf-16-le")), ("utf-16 at an odd offset", b"x" + folder.encode("utf-16-le")),
                            ("forward slashes", folder.replace("\\", "/").encode("utf-8")), ("doubled backslashes", folder.replace("\\", "\\\\").encode("utf-8")),
                            ("a code page", folder.encode("cp1252")), ("lower case accent", folder.replace("\u00c9", "\u00e9").encode("utf-16-le"))):
            with self.subTest(label=label):
                self.assertEqual(package.private_paths(b"before " + data + b" after", [pathlib.Path(folder)]), [folder])
        self.assertEqual(package.private_paths("home\\work".encode("utf-16-le"), [pathlib.Path(folder)]), [])
        # Written in two pieces so that this file doesn't itself look like a registry path to the check it tests.
        registry = "C:\\\\Users\\\\\u00c9" "mile\\\\.cargo\\\\registry"
        self.assertEqual(package.private_paths(registry.encode("utf-16-le"), []), [r"a Users\<account>\.cargo path"])

    def test_a_zip_or_the_checksums_that_name_the_build_pc_are_not_published(self):
        home = pathlib.Path("C:\\Users\\someone")
        for member, data in (("ark-server-hub/README.md", b"see C:\\Users\\someone\\notes"), ("ark-server-hub/THIRD-PARTY-NOTICES.txt", "C:\\\\Users\\\\someone".encode("utf-16-le"))):
            with self.subTest(member=member):
                archive = pathlib.Path(self.temp.name) / "x.zip"
                with zipfile.ZipFile(archive, "w") as z:
                    z.writestr(member, data)
                with self.assertRaisesRegex(SystemExit, "isn't published"):
                    package.check_published([archive], b"program", [home])
        sums = pathlib.Path(self.temp.name) / package.SUMS
        sums.write_text("abc  C:\\Users\\someone\\x.zip\n")
        with self.assertRaisesRegex(SystemExit, "isn't published"):
            package.check_published([sums], b"program", [home])
        # The release path runs the same check, so a zip that names the folder is never moved into dist.
        with self.assertRaisesRegex(SystemExit, "isn't published"):
            package.package(app=self.app, exe=self.exe, dist=self.dist, notices=b"leak C:\\Users\\someone\\x", folders=[home])
        self.assert_old_files_kept()

    def test_a_folder_matches_as_a_folder_not_as_the_start_of_another_name(self):
        ark = pathlib.Path("C:\\Ark")
        for text, expected in ((b"C:\\ArkServerHub\\x", []), (b"c:\\arkserverhub", []), (b"C:\\Ark-two\\x", []), (b"C:\\Ark.old", []),
                               (b"C:\\Ark\\x", ["C:\\Ark"]), (b"C:\\Ark", ["C:\\Ark"]), (b"(C:\\Ark)", ["C:\\Ark"]), (b"C:/ark/x", ["C:\\Ark"]),
                               ("C:\\ArkServerHub".encode("utf-16-le"), []), ("C:\\Ark\\x".encode("utf-16-le"), ["C:\\Ark"])):
            with self.subTest(text=text):
                self.assertEqual(package.private_paths(text, [ark]), expected)

    def test_a_pdb_left_beside_the_zips_by_the_earlier_layout_is_refused(self):
        (self.dist / "ark-server-hub-0.0.9.pdb").write_bytes(b"old symbols")
        with self.assertRaisesRegex(SystemExit, "earlier layout"):
            self.package()
        (self.dist / "ark-server-hub-0.0.9.pdb").unlink()
        self.package()

    def test_the_pdb_goes_to_the_private_folder_and_is_not_in_the_published_set(self):
        self.package()
        self.assertEqual((self.dist / self.symbols).read_bytes(), b"symbols")
        sums = (self.dist / package.SUMS).read_text()
        self.assertNotIn("pdb", sums)
        for name in (self.program, self.source):
            with zipfile.ZipFile(self.dist / name) as z:
                self.assertFalse([n for n in z.namelist() if n.endswith(".pdb")])
        self.assertIn("NEVER UPLOAD", package.__doc__)

    def test_a_program_without_version_details_is_refused(self):
        self.exe.write_bytes(b"MZ\0\0 program ark-server-hub-build-id=" + self.revision.encode() + b"; no resources")
        with self.assertRaisesRegex(SystemExit, "version details"):
            self.package()
        self.exe.write_bytes(self.exe_with(self.revision, version="0.0.1"))
        with self.assertRaisesRegex(SystemExit, "version details"):
            self.package()
        self.assert_old_files_kept()

    def test_the_release_gates_run_and_a_failure_stops_the_packager(self):
        calls = []

        def fake(command, **kwargs):
            calls.append(command)
            return mock.Mock(returncode=0 if len(calls) < 3 else 1)

        with mock.patch.object(package.shutil, "which", return_value="node"), mock.patch.object(package.subprocess, "run", fake):
            with self.assertRaisesRegex(SystemExit, "test_mcp.py --release failed"):
                package.run_tests(self.app)
        self.assertEqual([c[2] for c in calls], ["tools/test_package.py", "tools/test_web.mjs", "tools/test_mcp.py"])
        self.assertEqual(calls[-1][1::2], ["-I", "--release"])
        with mock.patch.object(package.shutil, "which", return_value=None):
            with self.assertRaisesRegex(SystemExit, "node isn't installed"):
                package.run_tests(self.app)

    def test_full_revision_is_independent_of_core_abbrev(self):
        run_git(self.app, "config", "core.abbrev", "5")
        short = package.git(self.app, "rev-parse", "--short", "HEAD").decode().strip()
        self.assertEqual(len(short), 5)
        for prefix in (short, self.revision[:12]):
            self.exe.write_bytes(self.exe_with(prefix))
            with self.assertRaisesRegex(SystemExit, "run cargo build --release first"):
                self.package()
            self.assert_old_files_kept()
        self.exe.write_bytes(self.exe_with(self.revision))
        self.package(revision=short)

    def test_rejects_duplicate_members_wrong_bytes_and_wrong_manifest_fields(self):
        self.package()
        files = package.tracked_sources(self.app, self.revision)
        for archive, prefix, with_exe in ((self.program, "ark-server-hub", True),
                                          (self.source, "ark-server-hub-source", False)):
            def member(name):
                return f"{prefix}/{name}"

            with zipfile.ZipFile(self.dist / archive) as z:
                original = [(name, z.read(name)) for name in z.namelist()]
            source = member(package.NOTICES if with_exe else "src/a.rs")
            manifest_name = member("MANIFEST.json")
            variants = [("duplicate", original + [(source, dict(original)[source])]),
                        ("extra member", original + [(member("empty/"), b"")]),
                        ("missing member", [(n, b) for n, b in original if n != source])]
            names = [source]
            if with_exe:
                names += [member("README.md"), member("LICENSE"), member("ark-server-hub.exe"), member("arkhub.exe")]
            for name in names:
                variants.append((name, [(n, b"incorrect bytes" if n == name else b) for n, b in original]))
            manifest = json.loads(dict(original)[manifest_name])
            for key, value in (("package", "different.zip"), ("revision", "wrong"), ("program_sha256", "wrong"), ("cli_sha256", "wrong"),
                               ("source_files", 99), ("extra", None)):
                changed = json.dumps({**manifest, key: value}).encode()
                variants.append((key, [(n, changed if n == manifest_name else b) for n, b in original]))
            for reason, contents in variants:
                with self.subTest(archive=archive, reason=reason):
                    bad = pathlib.Path(self.temp.name) / "bad.zip"
                    with warnings.catch_warnings():
                        warnings.filterwarnings("ignore", message="Duplicate name:", category=UserWarning)
                        with zipfile.ZipFile(bad, "w") as z:
                            for name, data in contents:
                                z.writestr(name, data)
                    with zipfile.ZipFile(bad) as z:
                        self.assertIsNone(z.testzip(), "bad fixture should still have valid CRCs")
                    with self.assertRaises(SystemExit):
                        package.verify(bad, self.revision, self.exe.read_bytes(), files, prefix, with_exe, archive, NOTICES,
                                       cli_bytes=self.cli.read_bytes())

    def test_a_failure_while_writing_leaves_the_previous_files(self):
        with mock.patch.object(package, "write_source_zip", side_effect=OSError("disk full")):
            with self.assertRaises(OSError):
                self.package()
        self.assert_old_files_kept()

    def test_a_failed_check_leaves_the_previous_files(self):
        with mock.patch.object(package, "verify", side_effect=SystemExit("damaged")):
            with self.assertRaises(SystemExit):
                self.package()
        self.assert_old_files_kept()

    def test_a_failure_while_publishing_puts_the_previous_files_back(self):
        real = os.replace

        def fail_on_source_zip(src, dst):
            # Only the new source archive's move in fails; putting the old one back must work.
            if pathlib.Path(src).name == self.source and ".staging-" in str(src):
                raise OSError("locked")
            return real(src, dst)

        with mock.patch.object(package.os, "replace", side_effect=fail_on_source_zip):
            with self.assertRaises(OSError):
                self.package()
        self.assert_old_files_kept()

    def test_public_paths_stay_present_and_every_rollback_exists_before_replacement(self):
        real = os.replace
        replaced = []

        def observe(src, dst):
            staging = next(p for p in pathlib.Path(src).parents if p.name.startswith(".staging-"))
            for name, data in self.old.items():
                self.assertTrue((self.dist / name).is_file(), name)
                self.assertEqual((staging / (name + ".previous")).read_bytes(), data)
            real(src, dst)
            replaced.append(pathlib.Path(dst).relative_to(self.dist).as_posix())
            for name in self.old:
                self.assertTrue((self.dist / name).is_file(), name)

        with mock.patch.object(package.os, "replace", side_effect=observe):
            self.package()
        self.assertEqual(replaced, [self.program, self.source, package.SUMS, self.symbols])

    def test_failed_rollback_copy_does_not_change_either_public_path(self):
        with mock.patch.object(package.shutil, "copyfileobj", side_effect=OSError("disk full")):
            with self.assertRaisesRegex(OSError, "disk full"):
                self.package()
        self.assert_old_files_kept()

    def test_first_publish_rollback_restores_initial_absence(self):
        for name in self.old:
            (self.dist / name).unlink()
        self.old.clear()
        real = os.replace

        def fail_on_source_zip(src, dst):
            if pathlib.Path(dst).name == self.source:
                raise OSError("locked")
            return real(src, dst)

        with mock.patch.object(package.os, "replace", side_effect=fail_on_source_zip):
            with self.assertRaisesRegex(OSError, "locked"):
                self.package()
        self.assert_old_files_kept()

    def test_a_second_packager_is_refused_while_one_runs(self):
        with package.lock(self.dist):
            with self.assertRaisesRegex(SystemExit, "another packaging run"):
                self.package()
        self.assert_old_files_kept()
        # A failed run lets go of it too.
        with mock.patch.object(package, "write_source_zip", side_effect=OSError("disk full")):
            with self.assertRaises(OSError):
                self.package()
        self.package()
        self.assertTrue((self.dist / ".package.lock").is_file(), "the stable lock pathname remains")

    def test_abandoned_os_lock_is_released_without_replacing_its_path(self):
        lock_path = self.dist / ".package.lock"
        lock_path.touch()
        original = lock_path.stat()
        script = ("import pathlib, sys; sys.path.insert(0, sys.argv[1]); import package; "
                  "held = package.lock(pathlib.Path(sys.argv[2])); print('held', flush=True); sys.stdin.read()")
        command = [sys.executable, "-I", "-B", "-c", script, str(package.APP / "tools"), str(self.dist)]
        with subprocess.Popen(command, stdout=subprocess.PIPE, stdin=subprocess.PIPE) as child:
            try:
                self.assertEqual(child.stdout.readline().strip(), b"held")
                with self.assertRaisesRegex(SystemExit, "another packaging run"):
                    self.package()
                self.assert_old_files_kept()
            finally:
                child.kill()
                child.wait(timeout=10)
        self.package()
        self.assertTrue(os.path.samestat(original, lock_path.stat()))

    def test_legacy_contents_are_not_ownership(self):
        lock_path = self.dist / ".package.lock"
        for contents in (b"", b"\xc3\xff\x00", b"not a pid", f"{os.getpid()} 1\n".encode(), b"9" * 5000):
            with self.subTest(length=len(contents)):
                lock_path.write_bytes(contents)
                self.package()
                self.assertEqual(lock_path.read_bytes(), contents)

    def test_git_output_on_stderr_cannot_stall_the_read(self):
        # A stderr pipe nobody drains while reading blobs blocks Git once it holds a few dozen KB.
        script = pathlib.Path(self.temp.name) / "loud_git.py"
        script.write_text("import subprocess, sys\nsys.stderr.write('x' * 2000000)\nsys.stderr.flush()\n"
                          "raise SystemExit(subprocess.call(sys.argv[1:]))\n")
        real = subprocess.Popen
        result = {}

        def loud_batch(command, **kwargs):
            if command[-2:] == ["cat-file", "--batch"]:
                command = [sys.executable, "-I", str(script), *command]
            return real(command, **kwargs)

        def run():
            with mock.patch.object(package.subprocess, "Popen", loud_batch):
                result["files"] = package.tracked_sources(self.app, "HEAD")

        worker = threading.Thread(target=run, daemon=True)
        worker.start()
        worker.join(60)
        self.assertFalse(worker.is_alive(), "reading blobs stalled behind Git's messages")
        self.assertEqual([name for name, _ in result["files"]], ["Cargo.toml", "LICENSE", "README.md", "src/a.rs"])

    def test_previous_archives_are_kept_when_putting_them_back_fails(self):
        real = os.replace

        def fail_new_source_and_the_restore(src, dst):
            src, dst = pathlib.Path(src), pathlib.Path(dst)
            moves_new_in = src.name == self.source and src.parent.name.startswith(".staging-")
            puts_old_back = src.name == self.program + ".previous" and dst.parent == self.dist
            if moves_new_in or puts_old_back:
                raise OSError("locked")
            return real(src, dst)

        with mock.patch.object(package.os, "replace", side_effect=fail_new_source_and_the_restore):
            with self.assertRaises(SystemExit) as caught:
                self.package()
        message = str(caught.exception)
        self.assertIn("kept in", message)
        kept = [p for p in self.dist.iterdir() if p.name.startswith(".staging-")]
        self.assertEqual(len(kept), 1, "the staging folder holding the old copy must stay")
        self.assertIn(str(kept[0]), message)
        for name, data in self.old.items():
            self.assertEqual((kept[0] / (name + ".previous")).read_bytes(), data)
            self.assertTrue((self.dist / name).is_file())
        self.assertEqual((self.dist / self.source).read_bytes(), self.old[self.source])
        with package.lock(self.dist):
            pass


class NoticeTests(unittest.TestCase):
    """THIRD-PARTY-NOTICES.txt from Cargo's metadata, on crates laid out in a throwaway registry."""

    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.root = pathlib.Path(self.temp.name)
        self.crates = {}
        self.edges = {}
        self.fonts = self.root / "assets" / "fonts"
        self.fonts.mkdir(parents=True)
        for name in ("LICENSE-Bootstrap-Icons.txt", "LICENSE-Inter.txt"):
            shutil.copyfile(package.APP / "assets" / "fonts" / name, self.fonts / name)

    def test_embedded_font_notices_follow_the_desktop_target(self):
        self.crate("app", files={})
        icons = self.fonts / "LICENSE-Bootstrap-Icons.txt"
        for role in ("windows", "linux-x86_64-desktop", "linux-x86_64-headless"):
            text = package.third_party_notices(self.root, self.metadata(), std=STD, role=package.ROLES[role]).decode()
            self.assertEqual(icons.read_text(encoding="utf-8").strip() in text, not role.endswith("headless"))
            self.assertEqual("Inter font" in text, role.endswith("desktop"))
        icons.unlink()
        with self.assertRaisesRegex(SystemExit, "embedded font"):
            package.third_party_notices(self.root, self.metadata(), std=STD)

    def crate(self, name, version="1.0.0", files=None, proc_macro=False, **more):
        folder = self.root / f"{name}-{version}"
        folder.mkdir()
        for file, text in (files if files is not None else {"LICENSE": f"licence of {name}\n"}).items():
            (folder / file).parent.mkdir(parents=True, exist_ok=True)
            (folder / file).write_bytes(text.encode() if isinstance(text, str) else text)
        self.crates[name] = {"id": name, "name": name, "version": version, "manifest_path": str(folder / "Cargo.toml"),
                             "license": "MIT", "repository": f"https://example.invalid/{name}",
                             "targets": [{"kind": ["proc-macro" if proc_macro else "lib"]}], **more}
        return name

    def depend(self, parent, child, kind=None):
        self.edges.setdefault(parent, []).append({"pkg": child, "dep_kinds": [{"kind": kind, "target": None}]})

    def metadata(self):
        return {"packages": list(self.crates.values()),
                "resolve": {"root": "app", "nodes": [{"id": name, "deps": self.edges.get(name, [])} for name in self.crates]}}

    def test_only_what_the_program_links_is_listed(self):
        self.crate("linked")
        self.crate("deep")
        self.crate("buildtool")
        self.crate("devonly")
        self.crate("macro", proc_macro=True)
        self.crate("macrodep")
        self.crate("app", files={})
        for child, kind in (("linked", None), ("buildtool", "build"), ("devonly", "dev"), ("macro", None)):
            self.depend("app", child, kind)
        self.depend("linked", "deep")
        self.depend("macro", "macrodep")
        text = package.third_party_notices(self.root, self.metadata(), std=STD).decode("utf-8")
        listed = text.split("Crates\n" + "=" * 78 + "\n")[1].split("\n\n")[0].splitlines()
        self.assertEqual([line.split(" - ")[0] for line in listed], ["deep 1.0.0", "linked 1.0.0"])
        self.assertIn("licence of linked", text)
        self.assertNotIn("licence of macro", text)

    def test_a_shipped_crate_without_licence_text_fails_the_package(self):
        self.crate("bare", files={"README.md": "no licence here\n", "src/lib.rs": "// licence\n"})
        self.crate("fine")
        self.crate("app", files={})
        self.depend("app", "bare")
        self.depend("app", "fine")
        with self.assertRaisesRegex(SystemExit, "bare 1.0.0"):
            package.third_party_notices(self.root, self.metadata(), std=STD)

    def test_a_named_licence_file_that_is_missing_fails_the_package(self):
        self.crate("odd", license_file="COPYING.odd")
        self.crate("app", files={})
        self.depend("app", "odd")
        with self.assertRaisesRegex(SystemExit, "COPYING.odd"):
            package.third_party_notices(self.root, self.metadata(), std=STD)

    def test_the_same_text_is_given_once_with_every_crate_that_holds_it(self):
        self.crate("one", files={"LICENSE-MIT": "same text\n", "LICENSE-APACHE": "other text\n"})
        self.crate("two", files={"license-mit": "same text\r\n"}, version="2.0.0")
        self.crate("app", files={})
        self.depend("app", "one")
        self.depend("app", "two")
        text = package.third_party_notices(self.root, self.metadata(), std=STD).decode("utf-8")
        self.assertEqual(text.count("same text"), 1)
        self.assertEqual(text.count("other text"), 1)
        self.assertIn("Used by: one 1.0.0 (LICENSE-MIT), two 2.0.0 (license-mit)", text)

    def test_notices_found_in_a_licences_folder_and_a_listed_extra_are_included(self):
        self.crate("folder", files={"LICENSES/MIT.txt": "in a folder\n", "src/license.rs": "// not a licence\n"})
        self.crate("epaint_default_fonts", files={"fonts/OFL.txt": "ofl\n", "fonts/UFL.txt": "ufl\n", "fonts/Hack-Regular.txt": "hack\n",
                                                  "fonts/emoji-icon-font-mit-license.txt": "emoji\n"})
        self.crate("app", files={})
        self.depend("app", "folder")
        self.depend("app", "epaint_default_fonts")
        text = package.third_party_notices(self.root, self.metadata(), std=STD).decode("utf-8")
        for expected in ("in a folder", "ofl", "ufl", "hack", "emoji"):
            self.assertIn(expected, text)
        self.assertNotIn("not a licence", text)
        # A font file that went missing is a failure, not a smaller notice.
        (self.root / "epaint_default_fonts-1.0.0" / "fonts" / "UFL.txt").unlink()
        with self.assertRaisesRegex(SystemExit, "UFL.txt"):
            package.third_party_notices(self.root, self.metadata(), std=STD)

    def test_bundled_sqlite_is_covered_by_its_own_statement(self):
        source = ("/*\n** 2001 September 15\n**\n** The author disclaims copyright to this source code.  In place of\n"
                  "** a legal notice, here is a blessing:\n**\n**    May you do good and not evil.\n**    May you find forgiveness for yourself and forgive others.\n"
                  "**    May you share freely, never taking more than you give.\n**\n*****/\n")
        self.crate("libsqlite3-sys", files={"LICENSE": "binding licence\n", "sqlite3/sqlite3.c": source})
        self.crate("app", files={})
        self.depend("app", "libsqlite3-sys")
        text = package.third_party_notices(self.root, self.metadata(), std=STD).decode("utf-8")
        self.assertIn("The author disclaims copyright to this source code.  In place of\na legal notice, here is a blessing:\nMay you do good and not evil.", text)
        self.assertIn("May you share freely, never taking more than you give.", text)

    def test_the_text_says_what_it_does_not_contain_and_names_no_person(self):
        self.crate("app", files={})
        text = package.third_party_notices(self.root, self.metadata(), std=STD).decode("utf-8")
        self.assertIn("Mesa", text)
        self.assertIn("SteamCMD", text)
        self.assertNotIn(str(self.root), text)

    def test_a_crate_the_metadata_lists_but_cargo_does_not_link_is_left_out(self):
        self.crate("linked")
        self.crate("devfeature")
        self.crate("app", files={})
        self.depend("app", "linked")
        self.depend("app", "devfeature")
        text = package.third_party_notices(self.root, self.metadata(), linked={("linked", "1.0.0")}, std=STD).decode("utf-8")
        self.assertIn("licence of linked", text)
        self.assertNotIn("devfeature", text)

    def test_cargo_tree_names_what_is_linked(self):
        shown = "app v0.1.0 (C:\\x)\nlinked v1.0.0\nmacro v2.0.0 (proc-macro)\nlinked v1.0.0 (*)\n"
        with mock.patch.object(package.subprocess, "run", return_value=mock.Mock(returncode=0, stdout=shown.encode())) as run:
            self.assertEqual(package.cargo_linked(self.root), {("app", "0.1.0"), ("linked", "1.0.0"), ("macro", "2.0.0")})
        self.assertIn("normal", run.call_args.args[0])
        with mock.patch.object(package.subprocess, "run", return_value=mock.Mock(returncode=1, stdout=b"", stderr=b"no")):
            with self.assertRaisesRegex(SystemExit, "cargo tree failed"):
                package.cargo_linked(self.root)

    def test_the_standard_librarys_notice_and_the_licences_it_names_are_included(self):
        sysroot = self.root / "toolchain"
        (sysroot / "share" / "doc" / "rust" / "licenses").mkdir(parents=True)
        doc = sysroot / "share" / "doc" / "rust"
        (doc / "COPYRIGHT-library.html").write_text("<p>Dual licensed MIT and Apache-2.0, some files BSD-2-Clause.</p>\n")
        for name in ("MIT", "Apache-2.0", "BSD-2-Clause", "ISC"):
            (doc / "licenses" / f"{name}.txt").write_text(f"text of {name}\n")
        with mock.patch.object(package.subprocess, "run", return_value=mock.Mock(returncode=0, stdout=str(sysroot).encode())):
            found = dict(package.std_licences())
        self.assertEqual(sorted(found), ["COPYRIGHT-library.html", "licenses/Apache-2.0.txt", "licenses/BSD-2-Clause.txt", "licenses/MIT.txt"])
        self.crate("app", files={})
        text = package.third_party_notices(self.root, self.metadata(), std=list(found.items())).decode("utf-8")
        self.assertIn("the Rust standard library (COPYRIGHT-library.html)", text)
        self.assertIn("text of MIT", text)
        self.assertNotIn("text of ISC", text)
        (doc / "COPYRIGHT-library.html").unlink()
        with mock.patch.object(package.subprocess, "run", return_value=mock.Mock(returncode=0, stdout=str(sysroot).encode())):
            with self.assertRaisesRegex(SystemExit, "COPYRIGHT-library.html"):
                package.std_licences()

    def test_a_licence_a_crate_keeps_for_what_it_bundles_is_included(self):
        self.crate("ring", files={"LICENSE": "ring licence\n", "LICENSE-other-bits": "other bits\n", "third_party/fiat/LICENSE": "fiat licence\n",
                                  "third_party/fiat/curve25519_32.h": "// not a licence\n"})
        self.crate("app", files={})
        self.depend("app", "ring")
        text = package.third_party_notices(self.root, self.metadata(), std=STD).decode("utf-8")
        for expected in ("ring licence", "other bits", "fiat licence", "ring 1.0.0 (third_party/fiat/LICENSE)"):
            self.assertIn(expected, text)
        self.assertNotIn("not a licence", text)

    def accesskit_licences(self, name, version=None):
        if version is None:
            with (package.APP / "Cargo.lock").open("rb") as lock:
                version, = (crate["version"] for crate in tomllib.load(lock)["package"] if crate["name"] == name)
        crate = {"name": name, "version": version, "manifest_path": str(self.root / name / "Cargo.toml")}
        return dict(package.supplied_texts(crate, package.APP))

    def test_accesskits_chromium_licence_goes_with_the_crates_that_cite_it(self):
        for name in ("accesskit", "accesskit_consumer", "accesskit_windows"):
            (self.root / name).mkdir()
            self.assertIn("LICENSE.chromium", self.accesskit_licences(name), name)
        (self.root / "accesskit_winit").mkdir()
        self.assertEqual(list(self.accesskit_licences("accesskit_winit")), ["LICENSE-APACHE"])
        chromium = self.accesskit_licences("accesskit")["LICENSE.chromium"]
        self.assertIn("The Chromium Authors", chromium)
        with self.assertRaisesRegex(SystemExit, "another version"):
            self.accesskit_licences("accesskit", "0.0.0")

    def test_the_windows_notice_header_is_unchanged_and_a_linux_one_names_linux_and_its_target(self):
        self.crate("app", files={})
        windows = package.third_party_notices(self.root, self.metadata(), std=STD).decode("utf-8")
        self.assertIn("This program contains the Rust crates below and the Rust standard library, built for Windows (x86_64-pc-windows-msvc). Each is used under the\n"
                      "licence it names. Their licence texts follow, each once, with what it came with. The program's own licence is in LICENSE.\n\n"
                      "Not in this download: Mesa (a software graphics driver) and SteamCMD are fetched by the app onto your PC\n"
                      "from their publishers (Mesa from the mesa-dist-win project, SteamCMD from Valve), under the terms those publishers give.\n\n", windows)
        for name in ("linux-x86_64-headless", "linux-aarch64-desktop"):
            with self.subTest(role=name):
                role = package.ROLES[name]
                text = package.third_party_notices(self.root, self.metadata(), std=STD, role=role).decode("utf-8")
                self.assertIn(f"built for Linux ({role.target})", text)
                self.assertNotIn("Windows", text)
                self.assertNotIn("Mesa", text)
                self.assertIn("SteamCMD", text)
                self.assertIn("No graphics driver is downloaded", text)

    def test_the_desktop_notices_cover_the_desktop_and_the_headless_trees(self):
        self.crate("shared")
        self.crate("gui")
        self.crate("daemononly")
        self.crate("app", files={})
        self.depend("app", "shared")
        self.depend("app", "gui")
        desktop = self.metadata()
        self.edges = {}
        self.depend("app", "shared")
        self.depend("app", "daemononly")
        headless = self.metadata()
        role = package.ROLES["linux-x86_64-desktop"]
        text = package.third_party_notices(self.root, [desktop, headless], std=STD, role=role).decode("utf-8")
        listed = text.split("Crates\n" + "=" * 78 + "\n")[1].split("\n\n")[0].splitlines()
        self.assertEqual([line.split(" - ")[0] for line in listed], ["daemononly 1.0.0", "gui 1.0.0", "shared 1.0.0"])
        self.assertEqual(text.count("licence of shared"), 1)

    def test_each_role_asks_cargo_for_its_own_target_and_feature_sets(self):
        asked = {"metadata": [], "tree": []}

        self.crate("app", files={})

        def metadata(app, target=package.TARGET, features=()):
            asked["metadata"].append((target, tuple(features)))
            return self.metadata()

        def tree(app, target=package.TARGET, features=()):
            asked["tree"].append((target, tuple(features)))
            return {("app", "1.0.0")}

        files = [("Cargo.toml", b'[package]\nname = "x"\nversion = "1.0.0"\n')]
        files.extend((f"assets/fonts/{file.name}", file.read_bytes()) for file in self.fonts.iterdir())
        with mock.patch.object(package, "cargo_metadata", metadata), mock.patch.object(package, "cargo_linked", tree), \
                mock.patch.object(package, "std_licences", return_value=STD):
            for name, expected in (("windows", [("x86_64-pc-windows-msvc", ())]),
                                   ("linux-x86_64-headless", [("x86_64-unknown-linux-gnu", package.HEADLESS)]),
                                   ("linux-aarch64-desktop", [("aarch64-unknown-linux-gnu", ()), ("aarch64-unknown-linux-gnu", package.HEADLESS)])):
                with self.subTest(role=name):
                    asked["metadata"].clear()
                    asked["tree"].clear()
                    package.revision_notices(files, package.ROLES[name])
                    self.assertEqual(asked["metadata"], expected)
                    self.assertEqual(asked["tree"], expected)
        self.assertEqual(package.HEADLESS, ("--no-default-features", "--features", "headless"))
        with mock.patch.object(package.subprocess, "run", return_value=mock.Mock(returncode=0, stdout=b"")) as run:
            package.cargo_linked(self.root)
            self.assertEqual(run.call_args.args[0], ["cargo", "tree", "--locked", "--offline", "--target", "x86_64-pc-windows-msvc", "-e", "normal", "--prefix", "none", "--format", "{p}"])
            package.cargo_linked(self.root, "aarch64-unknown-linux-gnu", package.HEADLESS)
            self.assertEqual(run.call_args.args[0][-3:], list(package.HEADLESS))
            self.assertIn("aarch64-unknown-linux-gnu", run.call_args.args[0])
        with mock.patch.object(package.subprocess, "run", return_value=mock.Mock(returncode=0, stdout=b"{}")) as run:
            package.cargo_metadata(self.root)
            self.assertEqual(run.call_args.args[0], ["cargo", "metadata", "--locked", "--offline", "--format-version", "1", "--filter-platform", "x86_64-pc-windows-msvc"])

    def test_the_linux_accesskit_crates_get_the_licences_their_sources_cite(self):
        self.assertEqual(list(self.accesskit_licences("accesskit_atspi_common")),
                         ["LICENSE-APACHE", "LICENSE-MIT", "LICENSE.chromium"])
        self.assertEqual(list(self.accesskit_licences("accesskit_unix")), ["LICENSE-APACHE", "LICENSE-MIT"])
        with self.assertRaisesRegex(SystemExit, "another version"):
            self.accesskit_licences("accesskit_unix", "0.0.0")


TEST_KEY = "untrusted comment: test key\nRWQAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA\n"


def elf(revision, arch="x86_64", text=b"program"):
    """Enough of an ELF header for the packager's checks, then the build id as the programs carry it."""
    return (b"\x7fELF\x02\x01\x01" + bytes(9) + (2).to_bytes(2, "little") + package.ELF_MACHINE[arch].to_bytes(2, "little")
            + b"\0" * 12 + b" " + text + b" ark-server-hub-build-id=" + revision.encode() + b"; more bytes")


class LinuxPackageTests(unittest.TestCase):
    """The Linux roles: tar.gz archives laid out for install.sh, from the revision, with the lane's own checksums."""

    ROLES = ("linux-x86_64-headless", "linux-x86_64-desktop")

    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        root = pathlib.Path(self.temp.name)
        self.app = root / "app"
        self.files = {
            "README.md": b"read me\n", "LICENSE": b"licence\n", "src/a.rs": b"fn a() {}\n",
            "Cargo.toml": f'[package]\nname = "x"\nversion = "{VERSION}"\n'.encode(),
            "packaging/linux/install.sh": b"#!/bin/sh\necho install\n", "packaging/linux/INSTALL.md": b"# Install\n",
            "packaging/linux/ark-server-hub.service": b"[Unit]\n", "packaging/linux/test_units.py": b"# tests stay out\n",
            package.RELEASE_KEY: TEST_KEY.encode(),
            package.DESKTOP_FILES: b"# SOURCE\tDESTINATION\tMODE\nassets/linux/ark-server-hub.desktop\tshare/applications/ark-server-hub.desktop\t0644\n",
            "assets/linux/ark-server-hub.desktop": b"[Desktop Entry]\n",
        }
        for name, data in self.files.items():
            (self.app / name).parent.mkdir(parents=True, exist_ok=True)
            (self.app / name).write_bytes(data)
        (self.app / "packaging/linux/install.sh").chmod(0o755)
        run_git(self.app, "init", "-q")
        run_git(self.app, "add", ".")
        run_git(self.app, "commit", "-q", "-m", "first")
        self.revision = package.git(self.app, "rev-parse", "HEAD").decode().strip()
        self.bin = root / "bin"
        self.bin.mkdir()
        self.write_programs(self.revision)
        self.dist = self.app / "dist"
        self.headless = f"ark-server-hub-{VERSION}-linux-x86_64-headless.tar.gz"
        self.desktop = f"ark-server-hub-{VERSION}-linux-x86_64-desktop.tar.gz"
        self.sums = "SHA256SUMS-linux-x86_64.txt"

    def write_programs(self, revision, arch="x86_64"):
        for name in ("ark-server-hubd", "ark-server-hubctl", "ark-server-hub"):
            (self.bin / name).write_bytes(elf(revision, arch, name.encode()))

    def package(self, **more):
        return package.package(app=self.app, exe=pathlib.Path(self.temp.name) / "absent.exe", dist=self.dist, notices=NOTICES,
                               folders=[], roles=self.ROLES, bin_dir=self.bin, **more)

    def members(self, name, dist=None):
        with tarfile.open((dist or self.dist) / name, "r:gz") as tar:
            return {m.name: (m, tar.extractfile(m).read()) for m in tar.getmembers()}

    def commit(self, message, **changes):
        for name, data in changes.items():
            (self.app / name).write_bytes(data)
        run_git(self.app, "add", ".")
        run_git(self.app, "commit", "-q", "-m", message)
        self.revision = package.git(self.app, "rev-parse", "HEAD").decode().strip()
        self.write_programs(self.revision)

    def test_the_role_table_names_each_lanes_target_features_programs_and_archive(self):
        roles = package.ROLES
        self.assertEqual(list(roles), ["windows", "linux-x86_64-headless", "linux-x86_64-desktop", "linux-aarch64-headless", "linux-aarch64-desktop"])
        windows = roles["windows"]
        self.assertEqual((windows.target, windows.features, windows.archive, windows.product_version), ("x86_64-pc-windows-msvc", (), "zip", True))
        self.assertEqual(windows.binaries, (("ark-server-hub.exe", "ark-server-hub.exe"), ("ark-server-hubctl.exe", "arkhub.exe")))
        for arch in ("x86_64", "aarch64"):
            headless, desktop = roles[f"linux-{arch}-headless"], roles[f"linux-{arch}-desktop"]
            for role in (headless, desktop):
                self.assertEqual((role.target, role.archive, role.product_version, role.arch), (f"{arch}-unknown-linux-gnu", "tar.gz", False, arch))
            self.assertEqual(headless.features, ("--no-default-features", "--features", "headless"))
            self.assertEqual(desktop.features, ())
            self.assertEqual([shipped for _, shipped in headless.binaries], ["ark-server-hubd", "ark-server-hubctl"])
            self.assertEqual([shipped for _, shipped in desktop.binaries], ["ark-server-hub", "ark-server-hubd", "ark-server-hubctl"])
        self.assertEqual(package.build_commands([roles["linux-x86_64-desktop"], roles["linux-x86_64-headless"]]), [
            ["cargo", "build", "--release", "--locked", "--no-default-features", "--features", "headless", "--bin", "ark-server-hubd", "--bin", "ark-server-hubctl"],
            ["cargo", "build", "--release", "--locked", "--bin", "ark-server-hub"],
        ])
        # The packager still makes only the Windows archives unless told otherwise.
        self.assertEqual(package.package.__defaults__[-2], ("windows",))

    def test_linux_archives_hold_the_layout_install_sh_expects(self):
        self.package()
        mtime = int(package.git(self.app, "show", "-s", "--format=%ct", "HEAD").decode())
        common = {"ark-server-hubd": 0o755, "ark-server-hubctl": 0o755, "install.sh": 0o755, "INSTALL.md": 0o644, "ark-server-hub.service": 0o644,
                  "README.md": 0o644, "LICENSE": 0o644, "THIRD-PARTY-NOTICES.txt": 0o644, "release-key.pub": 0o644, "VERSION": 0o644,
                  "ROLE": 0o644, "MANIFEST.json": 0o644, "FILES.sha256": 0o644}
        for name, kind, extra in ((self.headless, "headless", {}),
                                  (self.desktop, "desktop", {"ark-server-hub": 0o755, "share/applications/ark-server-hub.desktop": 0o644})):
            with self.subTest(archive=name):
                top = name[:-len(".tar.gz")]
                members = self.members(name)
                expected = {**common, **extra}
                self.assertEqual(list(members), sorted(f"{top}/{n}" for n in expected), "sorted, regular files only, nothing else")
                for member_name, (info, _) in members.items():
                    self.assertTrue(info.isreg(), member_name)
                    self.assertEqual((info.mode, info.uid, info.gid, info.uname, info.gname, info.mtime),
                                     (expected[member_name.split("/", 1)[1]], 0, 0, "root", "root", mtime), member_name)
                data = {n.split("/", 1)[1]: d for n, (_, d) in members.items()}
                self.assertEqual(data["VERSION"], f"{VERSION}\n".encode())
                self.assertEqual(data["ROLE"], f"{kind}\n".encode())
                self.assertEqual(data["release-key.pub"], TEST_KEY.encode())
                self.assertEqual(data["install.sh"], self.files["packaging/linux/install.sh"])
                self.assertEqual(data["README.md"], b"read me\n")
                self.assertEqual(data["THIRD-PARTY-NOTICES.txt"], NOTICES)
                programs = {n: (self.bin / n).read_bytes() for n in expected if n.startswith("ark-server-hub") and "." not in n}
                for program, content in programs.items():
                    self.assertEqual(data[program], content)
                self.assertEqual(data["MANIFEST.json"].decode(), json.dumps({
                    "package": name, "version": VERSION, "revision": self.revision, "role": kind, "target": "x86_64-unknown-linux-gnu",
                    "binaries": {n: hashlib.sha256(c).hexdigest() for n, c in sorted(programs.items())}}, indent=2) + "\n")
                self.assertEqual(data["FILES.sha256"].decode(), "".join(f"{hashlib.sha256(d).hexdigest()}  {n}\n" for n, d in sorted(data.items()) if n != "FILES.sha256"))
                raw = (self.dist / name).read_bytes()
                self.assertEqual(raw[:10], b"\x1f\x8b\x08\x00\x00\x00\x00\x00\x02\xff", "no name and no time in the gzip header")
        self.assertEqual((self.dist / self.sums).read_text(), "".join(f"{hashlib.sha256((self.dist / n).read_bytes()).hexdigest()}  {n}\n" for n in (self.headless, self.desktop)))
        self.assertFalse((self.dist / package.SUMS).exists(), "the Linux lane leaves SHA256SUMS.txt to the Windows lane")

    def test_the_same_revision_makes_the_same_bytes_whatever_the_working_folder_holds(self):
        self.package()
        first = {name: (self.dist / name).read_bytes() for name in (self.headless, self.desktop, self.sums)}
        # Later, with a changed working copy and time moved on, the same revision makes the same archives.
        (self.app / "packaging/linux/INSTALL.md").write_bytes(b"# not committed\n")
        (self.app / "packaging/linux/extra.conf").write_bytes(b"untracked\n")
        os.utime(self.bin / "ark-server-hubd", (1, 1))
        with mock.patch("time.time", return_value=4_000_000_000):
            self.package(allow_dirty=True)
        for name, data in first.items():
            self.assertEqual((self.dist / name).read_bytes(), data, name)
        self.assertNotIn(f"{self.headless[:-7]}/extra.conf", self.members(self.headless))

    def test_the_desktop_archive_holds_the_headless_daemon_and_cli_bytes(self):
        self.package()
        headless, desktop = self.members(self.headless), self.members(self.desktop)
        for program in ("ark-server-hubd", "ark-server-hubctl"):
            self.assertEqual(desktop[f"{self.desktop[:-7]}/{program}"][1], headless[f"{self.headless[:-7]}/{program}"][1])
        with self.assertRaisesRegex(SystemExit, "package it with linux-x86_64-headless"):
            package.package(app=self.app, dist=self.dist, notices=NOTICES, folders=[], roles=["linux-x86_64-desktop"], bin_dir=self.bin)
        with self.assertRaisesRegex(SystemExit, "one Linux architecture per run"):
            package.package(app=self.app, dist=self.dist, notices=NOTICES, folders=[], roles=["linux-x86_64-headless", "linux-aarch64-headless"], bin_dir=self.bin)
        with self.assertRaisesRegex(SystemExit, "unknown role"):
            package.package(app=self.app, dist=self.dist, notices=NOTICES, folders=[], roles=["linux-riscv64-headless"], bin_dir=self.bin)

    def test_the_desktop_archive_carries_the_listed_launcher_files_and_refuses_a_bad_row(self):
        self.package()
        launcher = self.members(self.desktop)[f"{self.desktop[:-7]}/share/applications/ark-server-hub.desktop"]
        self.assertEqual((launcher[0].mode, launcher[1]), (0o644, b"[Desktop Entry]\n"))
        self.assertFalse(any("/share/" in n for n in self.members(self.headless)), "the headless archive has no launcher")
        files = package.tracked_sources(self.app, self.revision)
        role = package.ROLES["linux-x86_64-desktop"]
        programs = {shipped: (self.bin / shipped).read_bytes() for _, shipped in role.binaries}
        for row, refusal in (("assets/linux/missing.png\tshare/icons/x.png\t0644", "isn't tracked"),
                             ("assets/linux/ark-server-hub.desktop\tshare/../etc/x\t0644", "plain path under share/"),
                             ("assets/linux/ark-server-hub.desktop\tbin/x\t0644", "plain path under share/"),
                             ("assets/linux/ark-server-hub.desktop\tshare/x\t644", "SOURCE, DESTINATION and MODE")):
            with self.subTest(row=row):
                bad = [(n, row.encode() + b"\n" if n == package.DESKTOP_FILES else d) for n, d in files]
                with self.assertRaisesRegex(SystemExit, refusal):
                    package.linux_members(self.desktop, VERSION, self.revision, role, bad, programs, NOTICES)
        with self.assertRaisesRegex(SystemExit, "package-files.tsv isn't tracked"):
            package.linux_members(self.desktop, VERSION, self.revision, role, [f for f in files if f[0] != package.DESKTOP_FILES], programs, NOTICES)

    def assert_nothing_published(self):
        published = sorted(p.name for p in self.dist.iterdir() if p.name != ".package.lock") if self.dist.exists() else []
        self.assertEqual(published, [])

    def test_a_program_from_another_revision_a_dirty_or_unknown_build_or_another_machine_is_refused(self):
        good = {name: (self.bin / name).read_bytes() for name in ("ark-server-hubd", "ark-server-hubctl", "ark-server-hub")}
        cases = [
            ("ark-server-hubd", elf("abcdef0"), "ark-server-hubd: .*built from revision abcdef0"),
            ("ark-server-hubctl", elf(self.revision + "-dirty"), "ark-server-hubctl: .*modified files"),
            ("ark-server-hub", elf("unknown"), "ark-server-hub: .*built from revision unknown"),
            ("ark-server-hubd", elf(self.revision) + b" ark-server-hub-build-id=" + self.revision.encode() + b";", "names 2 build ids"),
            ("ark-server-hubctl", b"MZ" + elf(self.revision)[2:], "isn't a 64-bit little-endian Linux program"),
            ("ark-server-hub", elf(self.revision, "aarch64"), "another machine .*not x86_64"),
        ]
        for name, data, message in cases:
            with self.subTest(message=message):
                (self.bin / name).write_bytes(data)
                with self.assertRaisesRegex(SystemExit, message):
                    self.package()
                (self.bin / name).write_bytes(good[name])
                self.assert_nothing_published()
        (self.bin / "ark-server-hubd").unlink()
        with self.assertRaisesRegex(SystemExit, "ark-server-hubd is missing"):
            self.package()
        self.assert_nothing_published()

    def test_a_revision_without_the_install_guide_or_the_release_key_is_refused(self):
        for path, message in (("packaging/linux/INSTALL.md", "INSTALL.md isn't tracked at this revision"),
                                   (package.RELEASE_KEY, "ark-server-hub-release.pub isn't tracked at this revision")):
            with self.subTest(path=path):
                run_git(self.app, "rm", "-q", "--", path)
                run_git(self.app, "commit", "-q", "-m", f"drop {path}")
                self.write_programs(package.git(self.app, "rev-parse", "HEAD").decode().strip())
                with self.assertRaisesRegex(SystemExit, message):
                    self.package()
                self.assert_nothing_published()
                run_git(self.app, "revert", "--no-edit", "HEAD")
                self.write_programs(package.git(self.app, "rev-parse", "HEAD").decode().strip())
        self.package()

    def test_a_packaging_file_with_the_name_of_a_generated_one_is_refused(self):
        self.commit("clash", **{"packaging/linux/VERSION": b"9\n"})
        with self.assertRaisesRegex(SystemExit, "two files called VERSION"):
            self.package()
        self.assert_nothing_published()

    def test_a_linux_program_naming_the_builders_folders_is_refused_and_a_short_folder_is_not_mistaken(self):
        home = pathlib.PurePosixPath("/home/someone")
        src = pathlib.PurePosixPath("/src")
        # An account's cargo or rustup folder is found without being told of it; another folder of the builder's when named.
        # Written in two pieces so that this file doesn't itself look like a registry path to the check it tests.
        for text, folders in ((b"/home/someone" b"/.cargo/registry/src/x/lib.rs", []), (b"/root" b"/.cargo/registry/x", []), (b"/home/other" b"/.rustup/toolchains/x", []),
                              (b"(/home/someone/work/app/src/main.rs)", [home]), (b"/home/someone", [home])):
            with self.subTest(text=text):
                (self.bin / "ark-server-hubd").write_bytes(elf(self.revision) + b"\0" + text)
                with self.assertRaisesRegex(SystemExit, "ark-server-hubd: .*build PC's folders"):
                    package.package(app=self.app, dist=self.dist, notices=NOTICES, folders=folders, roles=self.ROLES, bin_dir=self.bin)
                self.assert_nothing_published()
        # A checkout at /src is not found inside a remapped path that ends in /src.
        (self.bin / "ark-server-hubd").write_bytes(elf(self.revision) + b"\0ark-server-hub/src/main.rs cargo/registry/src/x/src/lib.rs")
        self.assertEqual(package.private_paths((self.bin / "ark-server-hubd").read_bytes(), [src, pathlib.PurePosixPath("/root")]), [])
        self.assertEqual(package.private_paths(b"x /src/main.rs", [src]), ["/src"])
        package.package(app=self.app, dist=self.dist, notices=NOTICES, folders=[src, home], roles=self.ROLES, bin_dir=self.bin)
        # The notices in the archive are checked too.
        with self.assertRaisesRegex(SystemExit, "isn't published"):
            package.package(app=self.app, dist=self.dist, notices=b"see /home/someone/x\n", folders=[home], roles=self.ROLES, bin_dir=self.bin)

    def test_failed_linux_build_removes_its_own_folder(self):
        for failure in ("env", "cargo"):
            folder = pathlib.Path(self.temp.name) / f"build {failure}"
            folder.mkdir()
            with mock.patch.object(package, "host_target", return_value="x86_64-unknown-linux-gnu"), \
                    mock.patch.object(package.tempfile, "mkdtemp", return_value=str(folder)), \
                    mock.patch.object(package, "linux_build_env", side_effect=SystemExit("bad path") if failure == "env" else None, return_value={}), \
                    mock.patch.object(package.subprocess, "run", return_value=mock.Mock(returncode=1)):
                with self.assertRaises(SystemExit):
                    package.build_linux(self.app, [package.ROLES[name] for name in self.ROLES])
            self.assertFalse(folder.exists())

    def test_the_linux_build_runs_each_roles_cargo_command_in_a_new_folder_with_the_folders_mapped(self):
        runs = []

        def fake(command, **kwargs):
            if command[:2] == ["rustc", "-vV"]:
                return mock.Mock(returncode=0, stdout="rustc 1.96.0\nhost: x86_64-unknown-linux-gnu\n")
            runs.append((command, kwargs))
            return mock.Mock(returncode=0)

        roles = [package.ROLES[name] for name in self.ROLES]
        # Cargo is mocked, but Python still resolves paths and the home directory on its own host.
        root = pathlib.Path(pathlib.Path(self.temp.name).anchor)
        home, app = root / "home" / "builder", root / "work" / "ark"
        cargo, rustup = home / ".cargo", home / ".rustup"
        with mock.patch.dict(os.environ, {"HOME": str(home), "USERPROFILE": str(home), "CARGO_HOME": str(cargo), "RUSTUP_HOME": str(rustup),
                                          "RUSTFLAGS": "-Cdebuginfo=0", "CARGO_BUILD_TARGET": "x"}), \
                mock.patch.object(package.tempfile, "mkdtemp", side_effect=[str(root / f"ark-server-hub-build-{i}") for i in range(2)]), \
                mock.patch.object(package.shutil, "rmtree"), \
                mock.patch.object(package.subprocess, "run", fake):
            folders = [package.build_linux(app, roles) for _ in range(2)]
        self.assertNotEqual(folders[0], folders[1], "each build has a folder of its own")
        self.assertTrue(folders[0].name.startswith("ark-server-hub-build-"))
        self.assertFalse(str(folders[0]).startswith("/root"))
        self.assertEqual([command for command, _ in runs[:2]], package.build_commands(roles))
        env = runs[0][1]["env"]
        self.assertEqual(runs[0][1]["cwd"], app)
        self.assertEqual(env["CARGO_TARGET_DIR"], str(folders[0]))
        self.assertNotIn("RUSTFLAGS", env)
        self.assertNotIn("CARGO_BUILD_TARGET", env)
        self.assertEqual(env["CARGO_ENCODED_RUSTFLAGS"].split("\x1f"), [
            f"--remap-path-prefix={home}=home", f"--remap-path-prefix={rustup}=rustup", f"--remap-path-prefix={cargo}=cargo",
            f"--remap-path-prefix={app}=ark-server-hub", f"--remap-path-prefix={folders[0]}=target"])
        # An ELF would carry its debug info and with it the C sources' folders, which rustc's remapping doesn't reach.
        self.assertEqual(env["CARGO_PROFILE_RELEASE_STRIP"], "debuginfo")
        self.assertEqual(env["CFLAGS"].split(), [
            f"-ffile-prefix-map={home}=home", f"-ffile-prefix-map={rustup}=rustup", f"-ffile-prefix-map={cargo}=cargo",
            f"-ffile-prefix-map={app}=ark-server-hub", f"-ffile-prefix-map={folders[0]}=target"])
        self.assertNotIn("CFLAGS", package.release_env(app).keys() - os.environ.keys())
        # Another architecture's role is built on its own machine, not cross-compiled here.
        with mock.patch.object(package.subprocess, "run", fake):
            with self.assertRaisesRegex(SystemExit, "on its own architecture"):
                package.build_linux(app, [package.ROLES["linux-aarch64-headless"]])
        # The Windows build is the same single command as before.
        with mock.patch.object(package.subprocess, "run", return_value=mock.Mock(returncode=0)) as run:
            package.build_release(app)
        self.assertEqual(run.call_args.args[0], ["cargo", "build", "--release", "--locked"])
        self.assertIn("-Ctarget-feature=+crt-static", run.call_args.kwargs["env"]["CARGO_ENCODED_RUSTFLAGS"].split("\x1f"))
        self.assertEqual(run.call_args.kwargs["env"].get("CARGO_TARGET_DIR"), os.environ.get("CARGO_TARGET_DIR"))

    def test_the_release_gates_run_the_mcp_smoke_test_on_the_packaged_linux_cli(self):
        calls = []

        def fake(command, **kwargs):
            calls.append(command)
            return mock.Mock(returncode=0)

        with mock.patch.object(package.shutil, "which", return_value="node"), mock.patch.object(package.subprocess, "run", fake):
            package.run_tests(self.app, clis=[self.bin / "ark-server-hubctl"])
        self.assertEqual([c[2] for c in calls], ["tools/test_package.py", "tools/test_web.mjs", "tools/test_mcp.py"])
        self.assertEqual(calls[-1][3:], ["--release", "--exe", str(self.bin / "ark-server-hubctl")])

    def test_a_tar_that_differs_in_members_modes_owner_time_or_bytes_is_refused(self):
        files = package.tracked_sources(self.app, self.revision)
        role = package.ROLES["linux-x86_64-headless"]
        programs = {shipped: (self.bin / shipped).read_bytes() for _, shipped in role.binaries}
        members = package.linux_members(self.headless, VERSION, self.revision, role, files, programs, NOTICES)
        mtime = 1_700_000_000
        good = pathlib.Path(self.temp.name) / self.headless
        package.write_linux_archive(good, members, mtime)
        package.verify_linux_archive(good, members, mtime)
        top = self.headless[:-7]

        def tweak(change):
            bad = pathlib.Path(self.temp.name) / "bad" / self.headless
            bad.parent.mkdir(exist_ok=True)
            bad.unlink(missing_ok=True)
            with bad.open("wb") as raw, gzip.GzipFile(filename="", mode="wb", fileobj=raw, mtime=0) as packed, tarfile.open(fileobj=packed, mode="w", format=tarfile.USTAR_FORMAT) as tar:
                for name, data, mode in members:
                    info = tarfile.TarInfo(f"{top}/{name}")
                    info.size, info.mode, info.mtime, info.uname, info.gname = len(data), mode, mtime, "root", "root"
                    data = change(info, data)
                    if data is not None:
                        info.size = len(data)
                        tar.addfile(info, io.BytesIO(data))
            return bad

        variants = {
            "mode": lambda info, data: (setattr(info, "mode", 0o644) if info.name.endswith("install.sh") else None) or data,
            "owner": lambda info, data: (setattr(info, "uid", 1000) if info.name.endswith("VERSION") else None) or data,
            "time": lambda info, data: (setattr(info, "mtime", mtime + 1) if info.name.endswith("ROLE") else None) or data,
            "bytes": lambda info, data: b"changed\n" if info.name.endswith("README.md") else data,
            "missing": lambda info, data: None if info.name.endswith("LICENSE") else data,
            "renamed": lambda info, data: (setattr(info, "name", info.name + ".x") if info.name.endswith("ROLE") else None) or data,
            "link": lambda info, data: (setattr(info, "type", tarfile.SYMTYPE) if info.name.endswith("ROLE") else None) or data,
        }
        for reason, change in variants.items():
            with self.subTest(reason=reason):
                with self.assertRaises(SystemExit):
                    package.verify_linux_archive(tweak(change), members, mtime)
        named = pathlib.Path(self.temp.name) / "named" / self.headless
        named.parent.mkdir()
        with named.open("wb") as raw, gzip.GzipFile(filename="x.tar", mode="wb", fileobj=raw, mtime=0) as packed:
            packed.write(gzip.decompress(good.read_bytes()))
        with self.assertRaisesRegex(SystemExit, "gzip header"):
            package.verify_linux_archive(named, members, mtime)

    def test_windows_and_linux_archives_can_be_made_in_one_run_with_each_lanes_checksums(self):
        exe = pathlib.Path(self.temp.name) / "win" / "ark-server-hub.exe"
        exe.parent.mkdir()
        exe.write_bytes(PackageTests.exe_with(self.revision))
        exe.with_name("ark-server-hubctl.exe").write_bytes(b"MZ console ark-server-hub-build-id=" + self.revision.encode() + b";")
        exe.with_name(package.PDB_NAME).write_bytes(b"symbols")
        paths = package.package(app=self.app, exe=exe, dist=self.dist, notices={"windows": b"win notices\n", "linux-x86_64-headless": b"h\n",
                                                                               "linux-x86_64-desktop": b"d\n"},
                                folders=[], roles=["linux-x86_64-desktop", "windows", "linux-x86_64-headless"], bin_dir=self.bin)
        self.assertEqual([p.relative_to(self.dist).as_posix() for p in paths],
                         [f"ark-server-hub-{VERSION}.zip", f"ark-server-hub-{VERSION}-source.zip", package.SUMS, f"private/ark-server-hub-{VERSION}.pdb",
                          self.headless, self.desktop, self.sums])
        self.assertEqual(self.members(self.desktop)[f"{self.desktop[:-7]}/THIRD-PARTY-NOTICES.txt"][1], b"d\n")
        self.assertEqual(len((self.dist / package.SUMS).read_text().splitlines()), 2)


def sign(secret, sums, version, revision, comment=None):
    return minisign_lite.signature_text(secret, sums, comment or package.TRUSTED_COMMENT.format(version=version, revision=revision)).encode()


def windows_zip(version, revision, change=None):
    program, _ = package.archive_names(version)
    entries = {"ark-server-hub.exe": b"desktop", package.CLI_NAME: b"cli", "README.md": b"readme",
               "LICENSE": b"license", package.NOTICES: NOTICES}
    entries["MANIFEST.json"] = package.manifest(revision, b"desktop", [], program, b"cli").encode()
    if change:
        change(entries)
    data = io.BytesIO()
    with zipfile.ZipFile(data, "w", zipfile.ZIP_DEFLATED) as z:
        for name, member in entries.items():
            z.writestr(f"ark-server-hub/{name}", member)
    return data.getvalue()


def release_assets(version, names, secret, revision="a" * 40, windows=None):
    """A complete set of release assets for `names` (archives), with a manifest, checksums and a signature."""
    assets = {name: f"archive {name}".encode() for name in names}
    program, _ = package.archive_names(version)
    if program in assets:
        assets[program] = windows_zip(version, revision) if windows is None else windows
    assets[package.RELEASE_MANIFEST] = package.release_manifest(version, revision, {name: (data, {}) for name, data in assets.items()})
    assets[package.SUMS] = package.sums_text(sorted(assets.items())).encode()
    assets[package.SIGNATURE] = sign(secret, assets[package.SUMS], version, revision)
    return assets


def windows_names(version):
    return list(package.archive_names(version))


def linux_names(version, arches=("x86_64",)):
    return [f"ark-server-hub-{version}-linux-{arch}-{kind}.tar.gz" for arch in arches for kind in ("headless", "desktop")]


class ReleaseTests(unittest.TestCase):
    """The release step over the lanes' folders, and the rules a release's assets follow."""

    @classmethod
    def setUpClass(cls):
        cls.secret, cls.public = minisign_lite.keygen()

    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.root = pathlib.Path(self.temp.name)

    def make_lanes(self):
        lanes = LinuxPackageTests("test_the_role_table_names_each_lanes_target_features_programs_and_archive")
        lanes.setUp()
        self.addCleanup(lanes.temp.cleanup)
        windows_dist, linux_dist = self.root / "windows-lane", self.root / "linux-lane"
        exe = self.root / "win" / "ark-server-hub.exe"
        exe.parent.mkdir()
        exe.write_bytes(PackageTests.exe_with(lanes.revision))
        exe.with_name("ark-server-hubctl.exe").write_bytes(b"MZ console ark-server-hub-build-id=" + lanes.revision.encode() + b";")
        exe.with_name(package.PDB_NAME).write_bytes(b"symbols")
        package.package(app=lanes.app, exe=exe, dist=windows_dist, notices=NOTICES, folders=[])
        package.package(app=lanes.app, dist=linux_dist, notices=NOTICES, folders=[], roles=LinuxPackageTests.ROLES, bin_dir=lanes.bin)
        return lanes, windows_dist, linux_dist

    def test_the_release_step_writes_one_manifest_and_one_checksum_file_and_the_signing_command(self):
        lanes, windows_dist, linux_dist = self.make_lanes()
        out = self.root / "release"
        command = package.release(out, [windows_dist, linux_dist])
        revision = lanes.revision
        self.assertEqual(command, f'minisign -S -l -s <secret key> -m SHA256SUMS.txt -t "ark-server-hub-release version:{VERSION} revision:{revision}"')
        archives = sorted([*windows_names(VERSION), *linux_names(VERSION)])
        self.assertEqual(sorted(p.name for p in out.iterdir() if p.name != ".package.lock"), sorted([*archives, "release-manifest.json", "SHA256SUMS.txt"]))
        for name in archives:
            source = windows_dist if name.endswith(".zip") else linux_dist
            self.assertEqual((out / name).read_bytes(), (source / name).read_bytes())
        manifest = json.loads((out / "release-manifest.json").read_text())
        self.assertEqual((manifest["package"], manifest["version"], manifest["revision"]), ("ark-server-hub", VERSION, revision))
        self.assertEqual(sorted(manifest["archives"]), archives)
        for name in archives:
            self.assertEqual(manifest["archives"][name]["sha256"], hashlib.sha256((out / name).read_bytes()).hexdigest())
        exe_digest = hashlib.sha256(PackageTests.exe_with(revision)).hexdigest()
        self.assertEqual(manifest["archives"][f"ark-server-hub-{VERSION}.zip"]["binaries"]["ark-server-hub.exe"], exe_digest)
        desktop, headless = (manifest["archives"][name]["binaries"] for name in linux_names(VERSION)[::-1])
        self.assertEqual(set(desktop), {"ark-server-hub", "ark-server-hubd", "ark-server-hubctl"})
        self.assertEqual({k: desktop[k] for k in headless}, headless)
        self.assertEqual(desktop["ark-server-hubd"], hashlib.sha256((lanes.bin / "ark-server-hubd").read_bytes()).hexdigest())
        sums = (out / "SHA256SUMS.txt").read_text()
        self.assertEqual(sums, "".join(f"{hashlib.sha256((out / n).read_bytes()).hexdigest()}  {n}\n" for n in sorted([*archives, "release-manifest.json"])))
        # Signed offline (here with a throwaway key), the folder is a valid release; a Linux-only folder only as a draft.
        (out / package.SIGNATURE).write_bytes(sign(self.secret, (out / "SHA256SUMS.txt").read_bytes(), VERSION, revision))
        key = self.root / "key.pub"
        key.write_text(self.public)
        self.assertEqual(package.check_assets_folder(out, key=key), VERSION)
        self.assertEqual(package.check_assets_folder(out, tag=f"v{VERSION}"), VERSION)
        with self.assertRaisesRegex(SystemExit, "isn't v<version>|isn't one of the assets"):
            package.check_assets_folder(out, tag="v9.9.8")
        # The same from the command line, for a Linux-only release.
        linux_only = self.root / "linux-release"
        script = str(package.APP / "tools" / "package.py")
        done = subprocess.run([sys.executable, "-I", script, "--release", str(linux_only), "--lane", str(linux_dist)], capture_output=True, text=True)
        self.assertEqual(done.returncode, 0, done.stderr)
        self.assertEqual(done.stdout.splitlines()[-1], command)
        (linux_only / package.SIGNATURE).write_bytes(sign(self.secret, (linux_only / "SHA256SUMS.txt").read_bytes(), VERSION, revision))
        with self.assertRaisesRegex(SystemExit, "must carry ark-server-hub-9.9.9.zip"):
            package.check_assets_folder(linux_only, key=key)
        self.assertEqual(package.check_assets_folder(linux_only, draft=True, key=key), VERSION)
        for draft, code in (([], 1), (["--draft"], 0)):
            done = subprocess.run([sys.executable, "-I", script, "--check-assets", str(linux_only), "--key", str(key), *draft], capture_output=True, text=True)
            self.assertEqual(done.returncode, code, done.stderr)

    def test_the_release_step_refuses_changed_mixed_or_misplaced_inputs(self):
        lanes, windows_dist, linux_dist = self.make_lanes()
        # Another revision in one lane.
        other = self.root / "other-lane"
        lanes.commit("next", **{"src/a.rs": b"fn b() {}\n"})
        package.package(app=lanes.app, dist=other, notices=NOTICES, folders=[], roles=LinuxPackageTests.ROLES, bin_dir=lanes.bin)
        with self.assertRaisesRegex(SystemExit, "different versions or revisions"):
            package.release(self.root / "out1", [windows_dist, other])
        # The same archive from two lanes.
        with self.assertRaisesRegex(SystemExit, "listed by two lanes"):
            package.release(self.root / "out2", [linux_dist, other])
        # An archive changed or cut short after its lane checked it.
        damaged = self.root / "damaged"
        shutil.copytree(linux_dist, damaged)
        name = linux_names(VERSION)[0]
        (damaged / name).write_bytes((damaged / name).read_bytes()[:-10])
        with self.assertRaisesRegex(SystemExit, "doesn't match the digest"):
            package.release(self.root / "out3", [windows_dist, damaged])
        # A desktop archive whose daemon isn't the headless one's, even when its own sums agree.
        swapped = self.root / "swapped"
        shutil.copytree(linux_dist, swapped)
        desktop = linux_names(VERSION)[1]
        shutil.copyfile(other / desktop, swapped / desktop)
        (swapped / "SHA256SUMS-linux-x86_64.txt").write_text(package.sums_text([(n, (swapped / n).read_bytes()) for n in linux_names(VERSION)]), encoding="utf-8", newline="\n")
        with self.assertRaisesRegex(SystemExit, "different versions or revisions"):
            package.release(self.root / "out4", [swapped])
        # The same revision, but a desktop archive made with another daemon than the headless one.
        rebuilt = self.root / "rebuilt"
        (lanes.bin / "ark-server-hubd").write_bytes(elf(lanes.revision, text=b"another build"))
        package.package(app=lanes.app, dist=rebuilt, notices=NOTICES, folders=[], roles=LinuxPackageTests.ROLES, bin_dir=lanes.bin)
        mixed = self.root / "mixed"
        shutil.copytree(other, mixed)
        shutil.copyfile(rebuilt / desktop, mixed / desktop)
        (mixed / "SHA256SUMS-linux-x86_64.txt").write_text(package.sums_text([(n, (mixed / n).read_bytes()) for n in linux_names(VERSION)]), encoding="utf-8", newline="\n")
        with self.assertRaisesRegex(SystemExit, "desktop archive's daemon and CLI aren't the headless archive's"):
            package.release(self.root / "out6", [mixed])
        # The output can't be a lane folder or hold anything else.
        with self.assertRaisesRegex(SystemExit, "is a lane folder"):
            package.release(windows_dist, [windows_dist, linux_dist])
        busy = self.root / "busy"
        busy.mkdir()
        (busy / "notes.txt").write_text("x")
        with self.assertRaisesRegex(SystemExit, "already holds notes.txt"):
            package.release(busy, [windows_dist, linux_dist])
        with self.assertRaisesRegex(SystemExit, "no lane checksum file"):
            package.release(self.root / "out5", [busy])
        self.assertFalse((self.root / "out1" / "SHA256SUMS.txt").exists())

    def test_publisher_requires_a_version_the_updater_can_parse(self):
        for version in ("0.1.0-beta.1", "1.0.0", "1.0.0-01a+build.002", "1.0.0-" + "a"*248):
            self.assertTrue(package.valid_release_version(version), version)
        for version in ("1.0", "v1.0.0", "01.0.0", "1.0.0-beta.01", "1.0.0-beta..1", "1.0.0+build+tag",
                        "1.0.0+.", "1.0.0\n", "18446744073709551616.0.0", "1.0.0-" + "a"*249):
            with self.subTest(version=version), self.assertRaisesRegex(SystemExit, "isn't v<version>"):
                package.check_release_assets("v" + version, {}, False)

    def test_windows_download_limits_match_the_updater(self):
        program, source = windows_names(VERSION)
        for name, limit in [(program, 512 * 1024**2), (package.SUMS, 1024**2), (package.SIGNATURE, 64 * 1024)]:
            with self.subTest(name=name):
                package.check_download_size(name, limit)
                for size in (0, limit + 1):
                    with self.assertRaisesRegex(SystemExit, "Windows updater"):
                        package.check_download_size(name, size)
        package.check_download_size(source, package.MAX_ARCHIVE + 1)
        self.assertEqual((package.MAX_UNPACKED, package.MAX_MANIFEST), (1024**3, 64 * 1024))

    def test_release_and_signed_review_apply_the_same_windows_limits(self):
        revision = "a" * 40
        program, _ = windows_names(VERSION)
        data = windows_zip(VERSION, revision)
        with zipfile.ZipFile(io.BytesIO(data)) as z:
            unpacked = sum(entry.file_size for entry in z.infolist())
            manifest = z.getinfo("ark-server-hub/MANIFEST.json").file_size
        lane = self.root / "windows"
        lane.mkdir()
        (lane / program).write_bytes(data)
        (lane / package.SUMS).write_bytes(package.sums_text([(program, data)]).encode())
        assets = release_assets(VERSION, windows_names(VERSION), self.secret, windows=data)
        for field, size, error in [("MAX_ARCHIVE", len(data), "Windows updater"),
                                   ("MAX_UNPACKED", unpacked, "unpacks to more"),
                                   ("MAX_MANIFEST", manifest, "MANIFEST.json exceeds")]:
            with self.subTest(field=field), mock.patch.object(package, field, size):
                self.assertEqual(package.archive_record(program, data)[1], revision)
            with self.subTest(field=field), mock.patch.object(package, field, size - 1):
                with self.assertRaisesRegex(SystemExit, error):
                    package.release(self.root / "out", [lane])
                with self.assertRaisesRegex(SystemExit, error):
                    package.check_release_assets(f"v{VERSION}", assets, False, self.public)

    def test_a_valid_signature_cannot_make_an_incompatible_windows_zip_installable(self):
        for data, reason in [
            (windows_zip(VERSION, "b" * 40), "signed revision"),
            (windows_zip(VERSION, "a" * 40, lambda files: files.pop("LICENSE")), "six Windows updater files"),
            (windows_zip(VERSION, "a" * 40, lambda files: files.update({"extra": b"x"})), "six Windows updater files"),
            (windows_zip(VERSION, "a" * 40, lambda files: files.update({package.CLI_NAME: b"changed"})), "digests"),
        ]:
            assets = release_assets(VERSION, windows_names(VERSION), self.secret, windows=data)
            with self.subTest(reason=reason), self.assertRaisesRegex(SystemExit, reason):
                package.check_release_assets(f"v{VERSION}", assets, False, self.public)

    def test_the_asset_rules(self):
        v = VERSION
        full = [*windows_names(v), *linux_names(v, ("x86_64", "aarch64"))]
        self.assertEqual(package.check_release_assets(f"v{v}", release_assets(v, full, self.secret), False, self.public), v)
        self.assertEqual(package.check_release_assets(f"v{v}", release_assets(v, windows_names(v), self.secret), False), v)
        self.assertEqual(package.check_release_assets(f"v{v}", release_assets(v, linux_names(v), self.secret), True), v)

        def refused(message, names=None, draft=False, tag=f"v{v}", change=None, key=None):
            assets = release_assets(v, names if names is not None else full, self.secret)
            if change:
                change(assets)
            with self.assertRaisesRegex(SystemExit, message):
                package.check_release_assets(tag, assets, draft, key)

        cases = {
            "linux only, published": dict(message="must carry ark-server-hub-9.9.9.zip", names=linux_names(v)),
            "aarch64 without x86_64": dict(message="both x86_64 archives", names=[*windows_names(v), *linux_names(v, ("aarch64",))]),
            "a second program zip": dict(message="exactly one program zip", names=[*full, f"ark-server-hub-{v}-linux-x86_64-headless.zip"]),
            "a Linux zip": dict(message="exactly one program zip", names=[*windows_names(v), f"ark-server-hub-{v}-linux-x86_64.zip"]),
            "another version's archive": dict(message="isn't one of the assets", names=[*full, "ark-server-hub-9.9.8-linux-x86_64-headless.tar.gz"]),
            "an unknown file": dict(message="isn't one of the assets", names=[*full, "notes.txt"]),
            "source without program": dict(message="go together", names=[windows_names(v)[1], *linux_names(v)], draft=True),
            "tag of another version": dict(message="isn't one of the assets|must carry", tag="v9.9.10"),
            "a tag that isn't v<version>": dict(message="isn't v<version>", tag="9.9.9"),
            "no signature": dict(message="SHA256SUMS.txt.minisig is missing", change=lambda a: a.pop(package.SIGNATURE)),
            "no manifest": dict(message="release-manifest.json is missing", change=lambda a: a.pop(package.RELEASE_MANIFEST)),
            "no checksums": dict(message="SHA256SUMS.txt is missing", change=lambda a: a.pop(package.SUMS)),
            "an archive changed": dict(message="doesn't match the digest SHA256SUMS.txt gives", change=lambda a: a.update({full[0]: b"other"})),
            "the manifest left out of the checksums": dict(message="doesn't list exactly", change=lambda a: a.update(
                {package.SUMS: package.sums_text(sorted((n, d) for n, d in a.items() if n in full)).encode()})),
            "unsorted checksums": dict(message="isn't sorted", change=lambda a: a.update(
                {package.SUMS: b"".join(sorted(a[package.SUMS].splitlines(keepends=True), reverse=True))})),
            "a prehashed signature": dict(message="prehashed", change=lambda a: a.update({package.SIGNATURE: prehashed(a[package.SIGNATURE])})),
            "an older version's signature": dict(message="trusted comment", change=lambda a: a.update(
                {package.SIGNATURE: sign(self.secret, a[package.SUMS], "9.9.8", "a" * 40)})),
            "another revision's signature": dict(message="trusted comment", change=lambda a: a.update(
                {package.SIGNATURE: sign(self.secret, a[package.SUMS], v, "b" * 40)})),
            "another key": dict(message="doesn't verify", key=minisign_lite.keygen()[1]),
            "a signature over other checksums": dict(message="doesn't verify", key="KEY", change=lambda a: a.update(
                {package.SIGNATURE: sign(self.secret, b"other\n", v, "a" * 40)})),
        }
        for reason, case in cases.items():
            with self.subTest(reason=reason):
                if case.get("key") == "KEY":
                    case["key"] = self.public
                refused(**case)

    def test_a_windows_legacy_client_only_ever_lands_on_a_release_with_the_windows_zip(self):
        rng = random.Random(7)
        versions = ["0.0.2", "0.2.0", "0.3.0-rc.1", "1.0.0", "1.0.1-beta.2"]
        layouts = {
            "windows": lambda v: windows_names(v),
            "windows and linux": lambda v: [*windows_names(v), *linux_names(v)],
            "windows and both linux": lambda v: [*windows_names(v), *linux_names(v, ("x86_64", "aarch64"))],
            "linux": lambda v: linux_names(v),
            "linux both": lambda v: linux_names(v, ("x86_64", "aarch64")),
            "aarch64 only": lambda v: linux_names(v, ("aarch64",)),
        }
        candidates, refused_published_linux = [], []
        for v in versions:
            for layout, names in layouts.items():
                assets = release_assets(v, names(v), self.secret)
                for draft in (False, True):
                    for prerelease in (False, True):
                        release = {"tag_name": f"v{v}", "draft": draft, "prerelease": prerelease, "html_url": f"https://github.com/o/r/releases/tag/v{v}",
                                   "assets": [{"name": name} for name in assets]}
                        try:
                            package.check_release_assets(f"v{v}", assets, draft)
                        except SystemExit:
                            if layout.startswith("linux") and not draft:
                                refused_published_linux.append(release)
                            continue
                        candidates.append(release)
        # A release with no assets is never offered by legacy clients, so it may be anything.
        candidates.append({"tag_name": "v9.0.0", "draft": False, "prerelease": False, "html_url": "https://github.com/o/r/releases/tag/v9.0.0", "assets": []})
        self.assertEqual(len(refused_published_linux), 2 * len(versions) * 2, "every published Linux-only release is refused")
        landed = 0
        for _ in range(400):
            offered = rng.sample(candidates, rng.randint(1, 6))
            for current in ("0.0.1", "0.2.0"):
                for test_releases in (False, True):
                    found = updater_find(offered, current, test_releases)
                    if found is not None:
                        landed += 1
                        version = found["tag_name"][1:]
                        self.assertIn(f"ark-server-hub-{version}.zip", [a["name"] for a in found["assets"]], found)
        self.assertGreater(landed, 100, "the emulation offered updates often enough to mean something")
        # Without the rule, a published Linux-only release newer than the Windows one is where a legacy client would land.
        newest_linux = {"tag_name": "v5.0.0", "draft": False, "prerelease": False, "html_url": "https://github.com/o/r/releases/tag/v5.0.0",
                        "assets": [{"name": name} for name in release_assets("5.0.0", linux_names("5.0.0"), self.secret)]}
        windows = next(r for r in candidates if not r["draft"] and not r["prerelease"] and r["tag_name"] == "v1.0.0")
        self.assertIs(updater_find([windows, newest_linux], "0.0.1", False), newest_linux)
        with self.assertRaisesRegex(SystemExit, "must carry"):
            package.check_release_assets("v5.0.0", release_assets("5.0.0", linux_names("5.0.0"), self.secret), False)


def prehashed(signature):
    lines = signature.decode().split("\n")
    blob = base64.b64decode(lines[1])
    lines[1] = base64.b64encode(b"ED" + blob[2:]).decode()
    return "\n".join(lines).encode()


def updater_version(tag):
    """src/appupdate.rs `version`: a strict semantic version after any v, or None."""
    text = tag.strip().lstrip("vV")
    text, _, build = text.partition("+") if "+" in text else (text, "", None)
    core, _, pre = text.partition("-") if "-" in text else (text, "", None)
    digits = lambda n: n != "" and all(c in "0123456789" for c in n)
    parts = core.split(".")
    if len(parts) != 3 or not all(digits(n) and (n == "0" or not n.startswith("0")) for n in parts):
        return None
    pre = pre.split(".") if pre is not None else []
    word = lambda i: i != "" and all(c.isascii() and (c.isalnum() or c == "-") for c in i)
    if any(not word(i) or (digits(i) and len(i) > 1 and i.startswith("0")) for i in pre) or (build is not None and not all(word(b) for b in build.split("."))):
        return None
    return [int(n) for n in parts], pre


def updater_compare(a, b):
    """src/appupdate.rs `Ord for Version`."""
    if a[0] != b[0]:
        return -1 if a[0] < b[0] else 1
    if not a[1] or not b[1]:
        return (not a[1]) - (not b[1])
    for x, y in zip(a[1], b[1]):
        nx, ny = x.isdigit(), y.isdigit()
        if nx and ny:
            order = (len(x) > len(y)) - (len(x) < len(y)) or (x > y) - (x < y)
        elif nx != ny:
            order = -1 if nx else 1
        else:
            order = (x > y) - (x < y)
        if order:
            return order
    return (len(a[1]) > len(b[1])) - (len(a[1]) < len(b[1]))


def updater_find(releases, current, test_releases):
    """src/appupdate.rs `find` for legacy clients: the newest non-draft release with any assets (and, unless test releases are
    wanted, no prerelease), if newer than `current`. Rust's max_by keeps the last of equal ones."""
    current = updater_version(current)
    best = None
    for release in releases:
        if not release.get("assets"):
            continue
        version = updater_version(release["tag_name"])
        if version is None or release.get("draft") or not (test_releases or (not version[1] and not release.get("prerelease"))):
            continue
        if best is None or updater_compare(version, best[0]) >= 0:
            best = (version, release)
    if best is None or updater_compare(best[0], current) <= 0:
        return None
    return best[1]


if __name__ == "__main__":
    unittest.main()
