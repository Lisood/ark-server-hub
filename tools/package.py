"""Builds dist/ark-server-hub-<version>.zip (the program, README, licence and third-party notices),
dist/ark-server-hub-<version>-source.zip and dist/SHA256SUMS.txt from a release build. Those three are what a
release holds. dist/private/ holds the release's PDB, for reading crashes: it names the build PC's folders, so NEVER UPLOAD
anything from dist/private/ (and package() refuses to publish any of the three if it names those folders). Run:

    python tools/package.py --build [--rev REVISION]

`--build` first runs `cargo build --release --locked` with the build machine's own folders (home, cargo
home, rustup home and this checkout) mapped to short names in the program, so the file doesn't carry the
builder's Windows account name. Without it the program must come from such a build already: the package
is refused if the program names any of those folders. The tests (`python -I tools/test_package.py`,
`node --test tools/test_web.mjs` and `python -I tools/test_mcp.py --release`) must pass before packaging
unless `--skip-tests` is set. Run `cargo test` separately with isolated settings folders.

The source is the tracked regular files at the revision (HEAD unless told otherwise), apart from the
excluded paths below. The program's file must be built from that revision: it carries its own build id, which has to
match. Both archives are built and checked in a staging folder, and only then replace the old ones.
Nothing is uploaded or signed.

Each public file is atomically replaced without removing its old name first. A lock serializes publishers,
but readers can see different revisions in the archives between replacements or after a crash; each
MANIFEST.json names its revision. The previous files are copied to staging before any replacement, so
they can also be recovered from there after a crash or failed rollback.

Leave dist/.package.lock in place. Only its OS lock indicates a running packager; do not run an older
packager that uses PID files against the same dist folder.

Linux. Each role in ROLES below names its target, features, programs and archive type. On a Linux builder:

    python3 tools/package.py --role linux-x86_64-headless --role linux-x86_64-desktop --build [--rev REVISION]

writes dist/ark-server-hub-<version>-linux-<arch>-headless.tar.gz, -desktop.tar.gz and that lane's own
dist/SHA256SUMS-linux-<arch>.txt. `--build` builds the daemon and CLI with the headless features and the
desktop with the default ones, in a new uniquely named folder, with the same folder mapping. Without it the
programs come from --bin-dir (target/current/release by default). The desktop archive holds the very daemon
and CLI bytes of the headless one, so it is only made together with it.

Release. Once every lane has packaged the same revision, with each lane's dist folder copied here:

    python3 tools/package.py --release OUT --lane WINDOWS_DIST --lane LINUX_X86_64_DIST [--lane ...]

re-hashes each lane's archives against its checksum file, writes OUT/release-manifest.json and the single
OUT/SHA256SUMS.txt beside copies of the archives, and prints the offline minisign command that signs it.
`python3 tools/package.py --check-assets OUT [--tag vVERSION] [--draft] [--key PUBLIC_KEY]` checks a
release's assets against the rules in check_release_assets before they are uploaded.
"""
import argparse
import dataclasses
import errno
import fnmatch
import gzip
import hashlib
import io
import json
import os
import pathlib
import re
import shutil
import subprocess
import sys
import tarfile
import tempfile
import tomllib
import zipfile

APP = pathlib.Path(__file__).resolve().parent.parent
EXE = APP / "target" / "current" / "release" / "ark-server-hub.exe"
CLI_EXE = "ark-server-hubctl.exe"
CLI_NAME = "arkhub.exe"
PDB_NAME = "ark_server_hub.pdb"
# Holds what is kept for the maintainers and never published: the PDB, which names the build PC's folders.
PRIVATE = "private"
# Old packages, screenshots and research notes stay out even when git tracks them.
SKIP = {"target", "dist", "shots", "reference", ".hallmark", ".git"}
# Private notes may still be tracked in older revisions.
SKIP_PATTERNS = ("CODE_REVIEW*", "FINDINGS.MD", "MECHANICS.MD", "MECHANICS.JSON", "LINUX_RELEASE_PLAN.MD", "BETA_[0-9]*_PLAN.MD")
SUMS = "SHA256SUMS.txt"
NOTICES = "THIRD-PARTY-NOTICES.txt"
# The program is built for this target, so only what is linked for it is listed.
TARGET = "x86_64-pc-windows-msvc"
# src/desktop.rs holds this text in the program, ending in a semicolon, as BUILD_ID.
BUILD_ID = re.compile(rb"ark-server-hub-build-id=([0-9a-z]+(?:-dirty)?);")
VERSION = re.compile(r"([0-9]+\.[0-9]+\.[0-9]+)(?:-([0-9A-Za-z-]+(?:\.[0-9A-Za-z-]+)*))?(?:\+[0-9A-Za-z-]+(?:\.[0-9A-Za-z-]+)*)?")


def valid_release_version(version):
    """The release tag must fit discovery's v-prefixed tag and src/appupdate.rs's SemVer parser."""
    if not isinstance(version, str) or len(version) > 254:
        return False
    match = VERSION.fullmatch(version)
    if not match:
        return False
    core, pre = match.groups()
    if any((len(n) > 1 and n.startswith("0")) or int(n) >= 2**64 for n in core.split(".")):
        return False
    return not pre or not any(n.isdigit() and len(n) > 1 and n.startswith("0") for n in pre.split("."))


@dataclasses.dataclass(frozen=True)
class Role:
    """One kind of archive a release holds: what it is built for and with, and what goes in it."""
    name: str
    target: str
    # Cargo's feature arguments for the programs this role builds itself.
    features: tuple
    # (file name as built, name in the archive) for every program the archive holds.
    binaries: tuple
    # "zip" or "tar.gz".
    archive: str
    # Only the Windows resource compiler writes a ProductVersion into the program.
    product_version: bool
    # "headless" or "desktop" for a Linux archive, which its ROLE file and name carry.
    kind: str = ""
    arch: str = ""
    # The programs `--build` makes with this role's own features.
    builds: tuple = ()
    # The feature sets whose dependency trees the notices list: every program in the archive, as it was built.
    notice_features: tuple = ((),)


HEADLESS = ("--no-default-features", "--features", "headless")
DAEMON = (("ark-server-hubd", "ark-server-hubd"), ("ark-server-hubctl", "ark-server-hubctl"))
# e_machine in an ELF header, so a program built for another architecture can't go in the wrong archive.
ELF_MACHINE = {"x86_64": 62, "aarch64": 183}


def linux_roles(arch):
    target = f"{arch}-unknown-linux-gnu"
    headless = Role(f"linux-{arch}-headless", target, HEADLESS, DAEMON, "tar.gz", False, "headless", arch,
                    ("ark-server-hubd", "ark-server-hubctl"), (HEADLESS,))
    # The desktop archive ships the headless daemon and CLI too, so its notices cover both trees.
    desktop = Role(f"linux-{arch}-desktop", target, (), (("ark-server-hub", "ark-server-hub"), *DAEMON), "tar.gz", False, "desktop", arch,
                   ("ark-server-hub",), ((), HEADLESS))
    return {headless.name: headless, desktop.name: desktop}


ROLES = {
    "windows": Role("windows", TARGET, (), (("ark-server-hub.exe", "ark-server-hub.exe"), (CLI_EXE, CLI_NAME)), "zip", True),
    **linux_roles("x86_64"),
    **linux_roles("aarch64"),
}
# What every Linux archive carries from the revision besides the programs.
LINUX_PACKAGING = "packaging/linux/"
INSTALL_GUIDE = LINUX_PACKAGING + "INSTALL.md"
# The public key `ark-server-hubctl verify` trusts, shipped as release-key.pub.
RELEASE_KEY = "packaging/release-keys/ark-server-hub-release.pub"
FILE_SUMS = "FILES.sha256"
# The desktop archive's launcher and icons: SOURCE, DESTINATION under the install prefix, MODE per row.
DESKTOP_FILES = "assets/linux/package-files.tsv"
RELEASE_MANIFEST = "release-manifest.json"
SIGNATURE = SUMS + ".minisig"
TRUSTED_COMMENT = "ark-server-hub-release version:{version} revision:{revision}"

# Keep the publisher aligned with the three downloads and ZIP bounds in src/selfupdate.rs.
MAX_ARCHIVE = 512 * 1024 * 1024
MAX_SUMS = 1024 * 1024
MAX_SIGNATURE = 64 * 1024
MAX_MANIFEST = 64 * 1024
MAX_UNPACKED = 1024 * 1024 * 1024
WINDOWS_FILES = {"ark-server-hub.exe", CLI_NAME, "MANIFEST.json", "README.md", "LICENSE", NOTICES}


def git(app, *args):
    done = subprocess.run(["git", "-C", str(app), *args], capture_output=True)
    if done.returncode:
        raise SystemExit(f"git {' '.join(args)} failed: {done.stderr.decode(errors='replace').strip()}")
    return done.stdout


def excluded(parts):
    top = parts[0]
    return top in SKIP or b"__pycache__" in [p.encode() for p in parts] or any(fnmatch.fnmatch(top.upper(), pattern) for pattern in SKIP_PATTERNS)


def check_import_references(files):
    """Review any new manager references outside the migration surface before shipping."""
    migration = {
        "README.md", "GUIDE.md", "CONTRIBUTING.md", "release-ledger.tsv", "tools/test-gates.tsv", "tools/inventory.py",
        "src/arkasm_db.rs", "src/import.rs", "src/import/source.rs", "src/asadm.rs",
        "src/engine/imports.rs", "src/host/api/imports.rs", "src/engine/tests.rs",
        "src/lib.rs", "src/config.rs", "src/bin/hubctl.rs", "src/checks.rs",
        "src/ui/app_settings.rs", "src/ui/client/host_admin.rs", "src/ui/help.rs", "src/ui/wizard.rs",
    }
    adapters = {"src/arkasm_db.rs", "src/import.rs", "src/import/source.rs", "src/engine/imports.rs",
                "src/host/api/imports.rs", "tools/package.py"}
    manager = re.compile(rb"ark[ ._-]?asm", re.I)
    context = re.compile(rb"import|migrat|[.]db|settings|backup|windows|server|folder|close |is open|picker|"
                         rb"arkasm_db|manager|from_arkasm|moving |wizard|testdir|if arkasm|restore_arkasm|"
                         rb'find arkasm|choose arkasm|arkasm-db|"arkasm"|--kind|asadm', re.I)
    for name, data in files:
        if manager.search(name.encode()) and name not in migration:
            raise SystemExit(f"Unexpected manager filename: {name}")
        if name in adapters or b"\0" in data or not manager.search(data):
            continue
        for number, line in enumerate(data.splitlines(), 1):
            if not manager.search(line):
                continue
            if name not in migration or not context.search(line):
                raise SystemExit(f"Check manager reference outside import at {name}:{number}")


def tracked_sources(app, revision):
    """(archive name, committed bytes) for each included regular file, in path order."""
    # git archive can omit files or rewrite blob bytes via export-ignore/export-subst, even from
    # local .git/info/attributes. Use the tree and raw blobs instead.
    entries = []
    tree = git(app, "--no-replace-objects", "ls-tree", "-rz", "--full-tree", revision)
    for entry in tree.split(b"\0"):
        if not entry:
            continue
        metadata, raw_name = entry.split(b"\t", 1)
        mode, _, oid = metadata.split()
        name = raw_name.decode("utf-8")
        if mode in (b"100644", b"100755") and not excluded(name.split("/")):
            entries.append((name, oid))

    command = ["git", "-C", str(app), "--no-replace-objects", "cat-file", "--batch"]
    files = []
    # Only stdout uses a pipe: neither a large request list nor chatty stderr can block Git
    # while the other stream goes unread. Read each blob without buffering the whole stream.
    with tempfile.TemporaryFile() as requests, tempfile.TemporaryFile() as messages:
        requests.writelines(oid + b"\n" for _, oid in entries)
        requests.seek(0)
        with subprocess.Popen(command, stdin=requests, stdout=subprocess.PIPE, stderr=messages) as blobs:
            for name, oid in entries:
                header = blobs.stdout.readline().split()
                if len(header) != 3 or header[:2] != [oid, b"blob"] or not header[2].isdigit():
                    break
                size = int(header[2])
                data = blobs.stdout.read(size)
                if len(data) != size or blobs.stdout.read(1) != b"\n":
                    break
                files.append((name, data))
        if blobs.returncode or len(files) != len(entries):
            messages.seek(0)
            detail = messages.read().decode(errors="replace").strip() or "incomplete blob stream"
            raise SystemExit(f"git cat-file failed: {detail}")
    check_import_references(files)
    return sorted(files)


def package_version(files):
    """The version Cargo.toml names, which the archives are named after."""
    try:
        version = tomllib.loads(dict(files)["Cargo.toml"].decode("utf-8"))["package"]["version"]
    except (KeyError, ValueError, UnicodeDecodeError) as error:
        raise SystemExit(f"Cargo.toml must be tracked and name a package version: {error!r}") from error
    if not valid_release_version(version):
        raise SystemExit(f"the package version {version!r} isn't a plain semantic version")
    return version


def archive_names(version):
    """The program archive and the source archive, each named with the version."""
    return f"ark-server-hub-{version}.zip", f"ark-server-hub-{version}-source.zip"


def build_id(exe_bytes):
    """The revision the program was built from, as it carries it."""
    ids = BUILD_ID.findall(exe_bytes)
    if len(ids) != 1:
        raise SystemExit(f"the program file names {len(ids)} build ids, so it can't be matched to a revision")
    return ids[0].decode()


def home_folders(app):
    """The builder's own folders that a release must not name, longest first. Each is also tried with
    forward slashes, as some paths are written that way."""
    home = pathlib.Path(os.environ.get("USERPROFILE") or os.path.expanduser("~"))
    cargo = pathlib.Path(os.environ.get("CARGO_HOME") or home / ".cargo")
    rustup = pathlib.Path(os.environ.get("RUSTUP_HOME") or home / ".rustup")
    return [home, cargo, rustup, pathlib.Path(app)]


REGISTRY_PATH = re.compile(r"[a-z]:[\\/]+users[\\/]+[^\\/\x00\"<>|*?\r\n]{1,64}[\\/]+\.(?:cargo|rustup)")
# The same on Linux: an account's own cargo or rustup folder, which only an unmapped build names.
POSIX_REGISTRY_PATH = re.compile(r"(?<![a-z0-9_.\-/])(?:/home/[^/\x00\"<>\s]{1,64}|/root)/\.(?:cargo|rustup)(?![a-z0-9_.\-])")


def haystacks(data):
    """`data` read as UTF-8, as UTF-16-LE at each alignment and as a single-byte code page, with case folded
    (accents too), so a path written any of those ways is found whatever its case."""
    return [data.decode("utf-8", "ignore").casefold(), data.decode("utf-16-le", "ignore").casefold(),
            data[1:].decode("utf-16-le", "ignore").casefold(), data.decode("latin-1").casefold()]


def private_paths(data, folders):
    """What in `data` would tell a reader whose PC built it: each folder with either slash or doubled backslashes,
    in any of the encodings above and any case, and any account's registry or toolchain path."""
    texts = haystacks(data)
    found = []
    for folder in folders:
        text = str(folder)
        spellings = {text, text.replace("\\", "/"), text.replace("\\", "\\\\")}
        # The folder, not another whose name only starts the same (C:\Ark is not C:\ArkServerHub). A Linux folder
        # starts at "/", so it must also start a path: /src is not the end of crates/foo/src.
        start = r"(?<![a-z0-9_.\-/~])" if text.startswith("/") else ""
        patterns = [re.compile(start + re.escape(spelling.casefold()) + r"(?![a-z0-9_.\-])") for spelling in spellings if len(spelling) > 3]
        if any(pattern.search(seen) for pattern in patterns for seen in texts):
            found.append(text)
    if any(REGISTRY_PATH.search(seen) for seen in texts):
        found.append(r"a Users\<account>\.cargo path")
    if any(POSIX_REGISTRY_PATH.search(seen) for seen in texts):
        found.append("a /home/<account>/.cargo path")
    return found


def refuse_private(name, data, folders):
    named = private_paths(data, folders)
    if named:
        raise SystemExit(f"{name} names the build PC's folders ({', '.join(named)}), so it isn't published")


def check_published(staged, exe_bytes, folders, programs=()):
    """Nothing to publish may carry the builder's folders: not the program, a document or source file in a zip or
    tar.gz, or the checksums. The one file that does, the PDB, goes to the private folder. The programs themselves
    (`exe_bytes` and `programs`) were checked by check_build already."""
    checked = {exe_bytes, *programs}
    for path in staged:
        if path.suffix == ".zip":
            with zipfile.ZipFile(path) as z:
                for member in z.infolist():
                    data = z.read(member)
                    if data != exe_bytes:
                        refuse_private(f"{path.name}/{member.filename}", data, folders)
        elif path.name.endswith(".tar.gz"):
            with tarfile.open(path, "r:gz") as tar:
                for member in tar.getmembers():
                    data = tar.extractfile(member).read()
                    if data not in checked:
                        refuse_private(f"{path.name}/{member.name}", data, folders)
        else:
            refuse_private(path.name, path.read_bytes(), folders)


def check_build(exe_bytes, revision, version=None, folders=()):
    found = build_id(exe_bytes)
    # build.rs adds -dirty when tracked files differed from the commit, which no revision can reproduce.
    if found.endswith("-dirty"):
        raise SystemExit(f"the program was built from modified files ({found}): commit them and run cargo build --release again")
    if found != revision:
        raise SystemExit(f"the program was built from revision {found}, not {revision}: run cargo build --release first")
    named = private_paths(exe_bytes, folders)
    if named:
        raise SystemExit(f"the program names the build PC's folders ({', '.join(named)}): build it with python tools/package.py --build")
    if version is not None:
        # The resource compiler writes "ProductVersion" and its value as UTF-16, aligned to four bytes. A build
        # without the Windows SDK's rc.exe leaves them, the manifest and the icon out.
        key, value = ("ProductVersion\0".encode("utf-16-le"), version.encode("utf-16-le"))
        if not re.search(re.escape(key) + rb"\0{0,3}" + re.escape(value) + rb"\0\0", exe_bytes):
            raise SystemExit(f"the program has no version details for {version}: build it where the Windows SDK's rc.exe is found")


def check_elf(name, data, arch):
    """A Linux program for `arch`: a 64-bit little-endian ELF file whose machine is that architecture's."""
    if data[:6] != b"\x7fELF\x02\x01" or len(data) < 20:
        raise SystemExit(f"{name} isn't a 64-bit little-endian Linux program")
    machine = int.from_bytes(data[18:20], "little")
    if machine != ELF_MACHINE[arch]:
        raise SystemExit(f"{name} is built for another machine (ELF machine {machine}), not {arch}")


def mapped_folders(app, build_folder=None):
    """(folder, short name) for each of the builder's folders, the widest first, as the last matching one wins.
    A Linux `--build` also maps its own build folder, which build scripts' output paths are in."""
    home, cargo, rustup, checkout = home_folders(app)
    pairs = [(home, "home"), (rustup, "rustup"), (cargo, "cargo"), (checkout, "ark-server-hub")]
    if build_folder is not None:
        pairs.append((build_folder, "target"))
    for folder, _ in pairs:
        if "=" in str(folder):
            raise SystemExit(f"{folder} holds an '=', which --remap-path-prefix can't take in a FROM=TO pair")
    return pairs


def remap_flags(app, build_folder=None):
    """rustc's --remap-path-prefix for each of the builder's folders. https://doc.rust-lang.org/rustc/remap-source-paths.html"""
    return [f"--remap-path-prefix={folder}={name}" for folder, name in mapped_folders(app, build_folder)]


def linux_build_env(app, build_folder):
    """The Linux builds' environment. On Windows the line tables go to the PDB, which stays private; an ELF would
    carry them, and with them the paths the C parts (ring, SQLite) were compiled from, which rustc's remapping
    doesn't reach. So the shipped programs keep their symbols but no debug info, and the C compiler maps the same
    folders in what it writes (__FILE__ included)."""
    pairs = mapped_folders(app, build_folder)
    for folder, _ in pairs:
        if any(c.isspace() for c in str(folder)):
            raise SystemExit(f"{folder} holds a space, which CFLAGS can't carry in -ffile-prefix-map")
    env = {**release_env(app, build_folder), "CARGO_TARGET_DIR": str(build_folder), "CARGO_PROFILE_RELEASE_STRIP": "debuginfo",
           "CFLAGS": " ".join(f"-ffile-prefix-map={folder}={name}" for folder, name in pairs)}
    env.pop("CARGO_BUILD_TARGET", None)
    return env


def release_env(app, build_folder=None):
    # CARGO_ENCODED_RUSTFLAGS splits on a control character, not on spaces, so a folder with a space in it stays whole.
    env = {**os.environ, "CARGO_ENCODED_RUSTFLAGS": "\x1f".join(remap_flags(app, build_folder))}
    env.pop("RUSTFLAGS", None)
    return env


def build_release(app):
    # The six-file Windows update has no installer to supply the Visual C++ runtime.
    env = release_env(app)
    env["CARGO_ENCODED_RUSTFLAGS"] += "\x1f-Ctarget-feature=+crt-static"
    if subprocess.run(["cargo", "build", "--release", "--locked"], cwd=app, env=env).returncode:
        raise SystemExit("cargo build --release failed")


def check_windows_runtime(name, data):
    # The linker records DLL import names as NUL-terminated ASCII in the executable.
    if re.search(rb"(?:vcruntime|msvcp|concrt)14\d(?:_[a-z0-9_]+)?\.dll\0", data.lower()):
        raise SystemExit(f"{name} references the Visual C++ runtime DLL: rebuild with python tools/package.py --build")


def build_commands(roles):
    """The cargo builds the Linux roles need: the daemon and CLI with the headless features first, then the desktop."""
    commands = []
    for kind in ("headless", "desktop"):
        role = next((role for role in roles if role.kind == kind), None)
        if role:
            commands.append(["cargo", "build", "--release", "--locked", *role.features, *(arg for name in role.builds for arg in ("--bin", name))])
    return commands


def host_target():
    done = subprocess.run(["rustc", "-vV"], capture_output=True, text=True)
    found = re.search(r"^host: (\S+)$", done.stdout, re.M)
    if done.returncode or not found:
        raise SystemExit("rustc -vV didn't name this machine's target")
    return found.group(1)


def build_linux(app, roles):
    """Builds the Linux roles' programs natively in a new, uniquely named folder (never one a person's account owns,
    and never one left over from another build) and returns that folder. Its release subfolder holds the programs."""
    host = host_target()
    for role in roles:
        if role.target != host:
            raise SystemExit(f"{role.name} is built for {role.target}, but this machine builds {host}: build it on its own architecture")
    folder = pathlib.Path(tempfile.mkdtemp(prefix="ark-server-hub-build-"))
    try:
        env = linux_build_env(app, folder)
        for command in build_commands(roles):
            if subprocess.run(command, cwd=app, env=env).returncode:
                raise SystemExit(f"{' '.join(command)} failed")
        return folder
    except BaseException:
        shutil.rmtree(folder, ignore_errors=True)
        raise


def sums_text(archives):
    """sha256sum's format, so `sha256sum -c` or `certutil` reads it."""
    return "".join(f"{hashlib.sha256(data).hexdigest()}  {name}\n" for name, data in archives)


def manifest(revision, exe_bytes, files, which, cli_bytes):
    return json.dumps(
        {
            "package": which,
            "revision": revision,
            "program_sha256": hashlib.sha256(exe_bytes).hexdigest(),
            "cli_sha256": hashlib.sha256(cli_bytes).hexdigest(),
            "source_files": len(files),
        },
        indent=2,
    ) + "\n"


# Notice files a crate keeps in its own folder, or in a folder of that name.
LICENCE_NAME = re.compile(r"^(?:licen[cs]es?|copying|unlicen[cs]e|notice|copyright|patents)(?:[-_. ].*)?$", re.I)
NOT_LICENCE = (".rs", ".toml", ".json", ".py", ".c", ".h", ".lock", ".yml", ".yaml", ".sh")
# Where a crate keeps licence text outside such a name: the fonts egui embeds, each with its own terms.
EXTRA_LICENCES = {
    "epaint_default_fonts": ("fonts/OFL.txt", "fonts/UFL.txt", "fonts/Hack-Regular.txt", "fonts/emoji-icon-font-mit-license.txt"),
}


# Crates published without any licence file, whose authors' licence files are kept in tools/licences/<folder>
# (see the SOURCE.txt there, which also names the exact versions they were copied for).
SUPPLIED = {
    **{name: ("egui", None) for name in ("ecolor", "eframe", "egui", "egui-wgpu", "egui-winit", "egui_glow", "emath", "epaint")},
    **{name: ("accesskit", None) for name in ("accesskit", "accesskit_atspi_common", "accesskit_consumer", "accesskit_windows")},
    "accesskit_unix": ("accesskit", ("LICENSE-APACHE", "LICENSE-MIT")),
    "accesskit_winit": ("accesskit", ("LICENSE-APACHE",)),
    "clipboard-win": ("clipboard-win", None),
    "profiling": ("profiling", None),
}


def read_licence(path):
    try:
        text = path.read_bytes().decode("utf-8-sig")
    except UnicodeDecodeError as error:
        raise SystemExit(f"{path} isn't UTF-8 text: {error}") from error
    return text.replace("\r\n", "\n").strip("\n")


def supplied_texts(crate, root):
    """The licence files kept in `root`/tools/licences for a crate published without any, for the version they were copied for."""
    folder, wanted = SUPPLIED[crate["name"]]
    folder = pathlib.Path(root) / "tools" / "licences" / folder
    try:
        source = (folder / "SOURCE.txt").read_text(encoding="utf-8").splitlines()
    except OSError as error:
        raise SystemExit(f"{crate['name']} {crate['version']} has no licence file and {folder} can't be read: {error}") from error
    if f"crate {crate['name']} {crate['version']}" not in source:
        raise SystemExit(f"{crate['name']} {crate['version']} has no licence file, and the copy in {folder} is for another version: "
                         "take the licence file from the crate's repository at this version and update SOURCE.txt")
    names = wanted or sorted(path.name for path in folder.iterdir() if path.name != "SOURCE.txt")
    for name in names:
        if not (folder / name).is_file():
            raise SystemExit(f"{folder / name} is missing")
    return [(name, read_licence(folder / name)) for name in names]


def cargo_metadata(app, target=TARGET, features=()):
    done = subprocess.run(["cargo", "metadata", "--locked", "--offline", "--format-version", "1", "--filter-platform", target, *features],
                          cwd=app, capture_output=True)
    if done.returncode:
        raise SystemExit(f"cargo metadata failed: {done.stderr.decode(errors='replace').strip()[-400:]}")
    return json.loads(done.stdout)


def shipped_crates(metadata):
    """The crates linked into the program for its target: the ones its normal dependencies reach. Build-time only
    crates and proc macros run on the builder's PC and aren't in the program. A list of metadata (one per feature
    set an archive's programs were built with) gives every crate any of them reaches, once."""
    found = {}
    for one in metadata if isinstance(metadata, list) else [metadata]:
        nodes = {node["id"]: node for node in one["resolve"]["nodes"]}
        crates = {crate["id"]: crate for crate in one["packages"]}
        root = one["resolve"]["root"]
        seen, todo = set(), [root]
        while todo:
            current = todo.pop()
            if current in seen:
                continue
            seen.add(current)
            for dep in nodes[current]["deps"]:
                if any(kind["kind"] is None for kind in dep["dep_kinds"]) and not any("proc-macro" in t["kind"] for t in crates[dep["pkg"]]["targets"]):
                    todo.append(dep["pkg"])
        found.update((i, crates[i]) for i in seen if i != root)
    return sorted(found.values(), key=lambda crate: (crate["name"], crate["version"]))


def sqlite_dedication(folder):
    """What the bundled SQLite says of its own rights: its source has no licence file, only this text at the top."""
    head = (folder / "sqlite3" / "sqlite3.c").read_text(encoding="utf-8", errors="replace").splitlines()[:400]
    start = next((i for i, line in enumerate(head) if "disclaims copyright" in line), None)
    end = next((i for i, line in enumerate(head) if "May you share freely" in line), None)
    if start is None or end is None or end < start:
        return None
    return "\n".join(line.lstrip("*").strip() for line in head[start - 1:end + 1] if line.strip("* "))


def licence_texts(crate, root):
    """[(file name, text)] a crate carries: its licence files, the one its manifest names, and the extras listed above."""
    folder = pathlib.Path(crate["manifest_path"]).parent
    paths = []
    for path in sorted(folder.iterdir()):
        if path.is_file() and LICENCE_NAME.match(path.name) and not path.name.lower().endswith(NOT_LICENCE):
            paths.append(path)
        elif path.is_dir() and LICENCE_NAME.match(path.name):
            paths.extend(p for p in sorted(path.iterdir()) if p.is_file() and not p.name.lower().endswith(NOT_LICENCE))
    # What a crate bundles from others (ring's fiat-crypto, for one) keeps its own notice in these folders.
    for bundled in ("third_party", "third-party", "vendor"):
        if (folder / bundled).is_dir():
            paths.extend(p for p in sorted((folder / bundled).rglob("*")) if p.is_file() and LICENCE_NAME.match(p.name) and not p.name.lower().endswith(NOT_LICENCE))
    declared = crate.get("license_file")
    extras = [declared] if declared else []
    extras += EXTRA_LICENCES.get(crate["name"], ())
    for extra in extras:
        path = folder / extra
        if not path.is_file():
            raise SystemExit(f"{crate['name']} {crate['version']} names the licence file {extra}, which is missing from {folder}")
        paths.append(path)
    texts = [(path.relative_to(folder).as_posix(), text) for path, text in ((path, read_licence(path)) for path in dict.fromkeys(paths)) if text.strip()]
    if not texts and crate["name"] in SUPPLIED:
        texts = supplied_texts(crate, root)
    if crate["name"] == "libsqlite3-sys":
        dedication = sqlite_dedication(folder)
        if dedication:
            texts.append(("sqlite3/sqlite3.c (SQLite's own statement)", dedication))
    return texts


def cargo_linked(app, target=TARGET, features=()):
    """{(name, version)} of the crates Cargo links for `target` with `features`: its normal dependency tree. The metadata's
    own graph also holds crates that only a dev-dependency's features switch on, which the program doesn't contain."""
    done = subprocess.run(["cargo", "tree", "--locked", "--offline", "--target", target, "-e", "normal", "--prefix", "none", "--format", "{p}", *features],
                          cwd=app, capture_output=True)
    if done.returncode:
        raise SystemExit(f"cargo tree failed: {done.stderr.decode(errors='replace').strip()[-400:]}")
    linked = set()
    for line in done.stdout.decode("utf-8", "replace").splitlines():
        found = re.match(r"(\S+) v(\S+)", line)
        if found:
            linked.add(found.groups())
    return linked


def std_licences():
    """[(file, text)] the Rust toolchain ships for the standard library the program links: its copyright notice for
    the library and the licence texts that notice names. Fails when the toolchain has none, rather than going without."""
    done = subprocess.run(["rustc", "--print", "sysroot"], capture_output=True)
    doc = pathlib.Path(done.stdout.decode().strip()) / "share" / "doc" / "rust"
    notice = doc / "COPYRIGHT-library.html"
    if done.returncode or not notice.is_file():
        raise SystemExit(f"the Rust toolchain's COPYRIGHT-library.html isn't in {doc}, so the standard library's notice can't be written")
    text = read_licence(notice)
    texts = [(notice.name, text)]
    for path in sorted((doc / "licenses").glob("*.txt")):
        if path.stem.casefold() in text.casefold():
            texts.append((f"licenses/{path.name}", read_licence(path)))
    if len(texts) < 2:
        raise SystemExit(f"{doc / 'licenses'} holds none of the licences COPYRIGHT-library.html names")
    return texts


def third_party_notices(app, metadata=None, linked=None, std=None, role=None):
    """THIRD-PARTY-NOTICES.txt for the crates in the program, each licence text once with the crates that hold it.
    `linked` (from `cargo_linked`) drops the crates the metadata lists that the program doesn't link; `std` is the
    standard library's notice. Fails when a crate has no licence text: nothing is written for it that its authors didn't.
    `role` (Windows when None) names the target and the feature sets the archive's programs were built with."""
    role = role or ROLES["windows"]
    metadata = metadata or [cargo_metadata(app, role.target, features) for features in role.notice_features]
    if isinstance(metadata, list) and len(metadata) == 1:
        metadata = metadata[0]
    crates = [crate for crate in shipped_crates(metadata) if linked is None or (crate["name"], crate["version"]) in linked]
    missing = []
    groups = {}
    for name, text in (std_licences() if std is None else std):
        groups.setdefault(text, []).append(f"the Rust standard library ({name})")
    fonts = pathlib.Path(app) / "assets" / "fonts"
    embedded = ["Bootstrap-Icons"] if role.name == "windows" else []
    if role.kind == "desktop":
        embedded = ["Bootstrap-Icons", "Inter"]
    for font in embedded:
        notice = fonts / f"LICENSE-{font}.txt"
        if not notice.is_file() or not (text := notice.read_text(encoding="utf-8").strip()):
            raise SystemExit(f"missing embedded font licence: {notice.name}")
        groups.setdefault(text, []).append(f"{font} font")
    for crate in crates:
        texts = licence_texts(crate, app)
        if not texts:
            missing.append(f"{crate['name']} {crate['version']}")
        for name, text in texts:
            groups.setdefault(text, []).append(f"{crate['name']} {crate['version']} ({name})")
    if missing:
        raise SystemExit(f"no licence text in {len(missing)} crates the program contains, so no notice can be written for them: {', '.join(missing)}")
    first = metadata[0] if isinstance(metadata, list) else metadata
    root = next(crate for crate in first["packages"] if crate["id"] == first["resolve"]["root"])
    lines = [f"Third-party notices for {root['name']} {root['version']}", ""]
    if role.name == "windows":
        lines += [
            "This program contains the Rust crates below and the Rust standard library, built for Windows (" + TARGET + "). Each is used under the",
            "licence it names. Their licence texts follow, each once, with what it came with. The program's own licence is in LICENSE.",
            "",
            "Not in this download: Mesa (a software graphics driver) and SteamCMD are fetched by the app onto your PC",
            "from their publishers (Mesa from the mesa-dist-win project, SteamCMD from Valve), under the terms those publishers give.",
        ]
    else:
        lines += [
            "These programs contain the Rust crates below and the Rust standard library, built for Linux (" + role.target + "). Each is used under",
            "the licence it names. Their licence texts follow, each once, with what it came with. The programs' own licence is in LICENSE.",
            "",
            "Not in this download: SteamCMD and the game's server files. They are obtained on the operator's host, the game's files",
            "through SteamCMD, from Valve, under the terms Valve gives. No graphics driver is downloaded: the desktop draws with the",
            "host's own OpenGL libraries.",
        ]
    lines += [
        "",
        "=" * 78,
        "Crates",
        "=" * 78,
    ]
    for crate in crates:
        lines.append(f"{crate['name']} {crate['version']} - {crate.get('license') or 'licence file only'}" + (f" - {crate['repository']}" if crate.get("repository") else ""))
    for text, owners in sorted(groups.items(), key=lambda item: item[1][0]):
        lines += ["", "=" * 78, "Used by: " + ", ".join(owners), "=" * 78, text]
    return ("\n".join(lines) + "\n").encode("utf-8")


def revision_notices(files, role=None):
    """The notices for the revision being packaged, not for whatever the working folder holds: its tracked files are
    laid out in a scratch folder and Cargo is asked there, for the role's target and each of its feature sets."""
    with tempfile.TemporaryDirectory(prefix="notices-") as folder:
        for name, data in files:
            path = pathlib.Path(folder) / name
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_bytes(data)
        if role is None or role.name == "windows":
            return third_party_notices(folder, linked=cargo_linked(folder))
        linked = set()
        for features in role.notice_features:
            linked |= cargo_linked(folder, role.target, features)
        return third_party_notices(folder, linked=linked, role=role)


def program_readme(data, revision, guide=b""):
    """Link to the same source revision for files omitted from the binary archive."""
    repo = b"https://github.com/Lisood/ark-server-hub"
    rev = revision.encode("ascii")
    data = re.sub(rb'<img src="assets/icon.png" [^>]+> ', b"", data)
    data = re.sub(rb"(?s)<!-- desktop-hero -->.*?<!-- /desktop-hero -->\s*", b"", data)
    data = re.sub(rb"(?s)<!-- desktop-gallery -->.*?<!-- /desktop-gallery -->",
                  b"[Explore the desktop on GitHub](" + repo + b"/tree/" + rev + b"#explore-the-desktop)", data)
    if guide:
        data = data.rstrip() + b"\n\n---\n\n" + guide
        data = data.replace(b"](GUIDE.md)", b"](#ark-server-hub-operator-guide)")
        data = data.replace(b"](GUIDE.md#", b"](#").replace(b"](README.md#", b"](#")
    return re.sub(rb"\]\((?!https?://|#|LICENSE\))([^)]+)\)",
                  lambda m: b"](" + repo + b"/blob/" + rev + b"/" + m[1] + b")", data)


def write_program_zip(path, revision, exe_bytes, files, notices, cli_bytes):
    with zipfile.ZipFile(path, "w", zipfile.ZIP_DEFLATED, compresslevel=9) as z:
        z.writestr("ark-server-hub/ark-server-hub.exe", exe_bytes)
        z.writestr(f"ark-server-hub/{CLI_NAME}", cli_bytes)
        z.writestr("ark-server-hub/MANIFEST.json", manifest(revision, exe_bytes, files, path.name, cli_bytes))
        by_name = dict(files)
        z.writestr("ark-server-hub/README.md", program_readme(by_name["README.md"], revision, by_name.get("GUIDE.md", b"")))
        z.writestr("ark-server-hub/LICENSE", by_name["LICENSE"])
        z.writestr(f"ark-server-hub/{NOTICES}", notices)


def write_source_zip(path, revision, exe_bytes, files, cli_bytes):
    with zipfile.ZipFile(path, "w", zipfile.ZIP_DEFLATED, compresslevel=9) as z:
        z.writestr("ark-server-hub-source/MANIFEST.json", manifest(revision, exe_bytes, files, path.name, cli_bytes))
        for name, data in files:
            z.writestr(f"ark-server-hub-source/{name}", data)


def check_download_size(name, size):
    """The Windows updater downloads only the program ZIP, checksum list and signature."""
    if name == SUMS:
        limit = MAX_SUMS
    elif name == SIGNATURE:
        limit = MAX_SIGNATURE
    elif name.endswith(".zip") and not name.endswith("-source.zip"):
        limit = MAX_ARCHIVE
    else:
        return
    if not 0 < size <= limit:
        raise SystemExit(f"{name} is {size} bytes. The Windows updater requires 1 to {limit} bytes")


def read_asset(path):
    check_download_size(path.name, path.stat().st_size)
    return path.read_bytes()


def check_windows_zip(name, z):
    """Check the complete member list and sizes before decompressing any member."""
    members = z.infolist()
    if len(members) != len(WINDOWS_FILES) or {m.orig_filename for m in members} != {f"ark-server-hub/{n}" for n in WINDOWS_FILES}:
        raise SystemExit(f"{name} must hold exactly the six Windows updater files")
    for member in members:
        mode = (member.external_attr >> 16) & 0o170000
        if member.create_system == 3 and mode not in (0, 0o100000):
            raise SystemExit(f"{name} holds a non-regular file: {member.filename}")
        if member.flag_bits & 1 or member.compress_type not in (zipfile.ZIP_STORED, zipfile.ZIP_DEFLATED):
            raise SystemExit(f"{name} holds an unsupported ZIP entry: {member.filename}")
    if z.getinfo("ark-server-hub/MANIFEST.json").file_size > MAX_MANIFEST:
        raise SystemExit(f"{name}'s MANIFEST.json exceeds {MAX_MANIFEST} bytes")
    if sum(member.file_size for member in members) > MAX_UNPACKED:
        raise SystemExit(f"{name} unpacks to more than {MAX_UNPACKED} bytes")


def verify(path, revision, exe_bytes, files, prefix, with_exe, which=None, notices=b"", *, cli_bytes):
    """What is in the archive is what was meant to go in, not just a readable file."""
    which = which or path.name
    if with_exe:
        check_download_size(which, path.stat().st_size)
        by_name = dict(files)
        expected = [("ark-server-hub.exe", exe_bytes), (CLI_NAME, cli_bytes), ("README.md", program_readme(by_name["README.md"], revision, by_name.get("GUIDE.md", b""))), ("LICENSE", by_name["LICENSE"]),
                    (NOTICES, notices)]
    else:
        expected = list(files)
    expected.append(("MANIFEST.json", manifest(revision, exe_bytes, files, which, cli_bytes).encode("utf-8")))
    expected_names = {f"{prefix}/{name}" for name, _ in expected}
    if len(expected_names) != len(expected):
        raise SystemExit(f"{path.name} has conflicting input names")
    try:
        with zipfile.ZipFile(path) as z:
            # ZipInfo.filename can hide raw suffixes (e.g. after a NUL) or normalize separators.
            names = [member.orig_filename for member in z.infolist()]
            stored = set(names)
            if len(stored) != len(names):
                raise SystemExit(f"{path.name} has duplicate member names")
            if stored != expected_names:
                raise SystemExit(f"{path.name} doesn't hold exactly the files meant for it: {sorted(stored ^ expected_names)[:5]}")
            if with_exe:
                check_windows_zip(which, z)
            # Each read also checks the member's CRC. Comparing the generated manifest bytes checks all
            # fields, including unexpected or duplicated JSON keys.
            for name, data in expected:
                if z.read(f"{prefix}/{name}") != data:
                    raise SystemExit(f"{path.name} holds {name} differently from what was packaged")
    except zipfile.BadZipFile as error:
        raise SystemExit(f"{path.name} is damaged: {error}") from error


def linux_archive_name(version, role):
    return f"ark-server-hub-{version}-linux-{role.arch}-{role.kind}.tar.gz"


def linux_sums_name(arch):
    """Each Linux lane's own checksum file. The Windows lane keeps SHA256SUMS.txt."""
    return f"SHA256SUMS-linux-{arch}.txt"


def linux_manifest(name, version, revision, role, programs):
    return json.dumps(
        {
            "package": name,
            "version": version,
            "revision": revision,
            "role": role.kind,
            "target": role.target,
            "binaries": {shipped: hashlib.sha256(data).hexdigest() for shipped, data in sorted(programs.items())},
        },
        indent=2,
    ) + "\n"


def desktop_files(by_name):
    """[(DESTINATION, bytes, mode)] for each row of DESKTOP_FILES. install.sh links each into the prefix, so every
    destination stays under share/ with plain path parts, and each source is a file tracked at the revision."""
    if DESKTOP_FILES not in by_name:
        raise SystemExit(f"{DESKTOP_FILES} isn't tracked at this revision, and the desktop archive carries the files it lists: commit it first")
    rows = []
    for line in by_name[DESKTOP_FILES].decode("utf-8").splitlines():
        if not line.strip() or line.startswith("#"):
            continue
        fields = line.split("\t")
        if len(fields) != 3 or not re.fullmatch(r"0[0-7]{3}", fields[2]):
            raise SystemExit(f"{DESKTOP_FILES} has a row that isn't SOURCE, DESTINATION and MODE: {line!r}")
        source, dest, mode = fields
        if not re.fullmatch(r"share(/[A-Za-z0-9@_-][A-Za-z0-9@._-]*)+", dest):
            raise SystemExit(f"{DESKTOP_FILES} would install {dest!r}, which isn't a plain path under share/")
        if source not in by_name:
            raise SystemExit(f"{DESKTOP_FILES} names {source}, which isn't tracked at this revision")
        rows.append((dest, by_name[source], int(mode, 8)))
    return rows


def linux_members(name, version, revision, role, files, programs, notices):
    """[(path in the archive's folder, bytes, mode)] in name order: the programs, the revision's packaging/linux files
    (but its tests), README.md, LICENSE, the notices, the release key and the files that say what this is, then
    FILES.sha256 over all of them, which install.sh checks first."""
    by_name = dict(files)
    if INSTALL_GUIDE not in by_name:
        raise SystemExit(f"{INSTALL_GUIDE} isn't tracked at this revision, and every Linux archive carries the install, "
                         "upgrade, rollback and recovery instructions: commit it first")
    if RELEASE_KEY not in by_name:
        raise SystemExit(f"{RELEASE_KEY} isn't tracked at this revision, so the archive can't carry the key that checks an upgrade: commit it first")
    members = [(shipped, data, 0o755) for shipped, data in programs.items()]
    for path, data in files:
        if path.startswith(LINUX_PACKAGING):
            inside = path[len(LINUX_PACKAGING):]
            if not fnmatch.fnmatchcase(inside.rsplit("/", 1)[-1], "test_*.py"):
                members.append((inside, data, 0o755 if inside == "install.sh" else 0o644))
    if role.kind == "desktop":
        members += desktop_files(by_name)
    members += [
        ("README.md", program_readme(by_name["README.md"], revision, by_name.get("GUIDE.md", b"")), 0o644),
        ("LICENSE", by_name["LICENSE"], 0o644),
        (NOTICES, notices, 0o644),
        ("release-key.pub", by_name[RELEASE_KEY], 0o644),
        ("VERSION", f"{version}\n".encode(), 0o644),
        ("ROLE", f"{role.kind}\n".encode(), 0o644),
        ("MANIFEST.json", linux_manifest(name, version, revision, role, programs).encode(), 0o644),
    ]
    names = [member[0] for member in members]
    if len(set(names)) != len(names) or FILE_SUMS in names:
        clashing = sorted({n for n in names if names.count(n) > 1} | ({FILE_SUMS} & set(names)))
        raise SystemExit(f"{name} would hold two files called {', '.join(clashing)}: rename the one in {LINUX_PACKAGING}")
    members.sort()
    members.append((FILE_SUMS, sums_text([(member, data) for member, data, _ in members]).encode(), 0o644))
    return sorted(members)


def commit_time(app, revision):
    """The revision's commit time, which every member of a Linux archive carries, so the same revision makes the same bytes."""
    return int(git(app, "show", "-s", "--format=%ct", revision).decode().strip())


def write_linux_archive(path, members, mtime):
    """A tar.gz that depends on nothing but its members: sorted names, root's ids, the commit's time, and a gzip
    header with neither a time nor a file name."""
    top = path.name[:-len(".tar.gz")]
    with path.open("xb") as raw:
        with gzip.GzipFile(filename="", mode="wb", compresslevel=9, fileobj=raw, mtime=0) as packed:
            with tarfile.open(fileobj=packed, mode="w", format=tarfile.USTAR_FORMAT) as tar:
                for name, data, mode in sorted(members):
                    info = tarfile.TarInfo(f"{top}/{name}")
                    info.size, info.mode, info.mtime = len(data), mode, mtime
                    info.uid = info.gid = 0
                    info.uname = info.gname = "root"
                    tar.addfile(info, io.BytesIO(data))


def verify_linux_archive(path, members, mtime):
    """What is in the tar.gz is exactly what was meant to go in, with the modes, owner and time meant for it."""
    top = path.name[:-len(".tar.gz")]
    data = path.read_bytes()
    # Magic, deflate, no flags (so no file name) and a zero time.
    if data[:4] != b"\x1f\x8b\x08\x00" or data[4:8] != bytes(4):
        raise SystemExit(f"{path.name} doesn't have the plain gzip header meant for it")
    expected = {f"{top}/{name}": (content, mode) for name, content, mode in members}
    try:
        with tarfile.open(fileobj=io.BytesIO(data), mode="r:gz") as tar:
            stored = tar.getmembers()
            names = [member.name for member in stored]
            if len(set(names)) != len(names):
                raise SystemExit(f"{path.name} has duplicate member names")
            if set(names) != set(expected) or names != sorted(names):
                raise SystemExit(f"{path.name} doesn't hold exactly the files meant for it, in order: {sorted(set(names) ^ set(expected))[:5]}")
            for member in stored:
                content, mode = expected[member.name]
                if not member.isreg() or member.mode != mode or (member.uid, member.gid, member.uname, member.gname) != (0, 0, "root", "root") or member.mtime != mtime:
                    raise SystemExit(f"{path.name} holds {member.name} with another type, mode, owner or time than meant")
                if tar.extractfile(member).read() != content:
                    raise SystemExit(f"{path.name} holds {member.name} differently from what was packaged")
    except (tarfile.TarError, OSError, EOFError) as error:
        raise SystemExit(f"{path.name} is damaged: {error}") from error


def read_linux_programs(roles, bin_dir):
    """{name as shipped: bytes} for every program the Linux roles ship, read once, so the desktop archive's daemon and
    CLI are the headless archive's very bytes."""
    programs = {}
    for role in roles:
        for built, shipped in role.binaries:
            if shipped not in programs:
                path = pathlib.Path(bin_dir) / built
                if not path.is_file():
                    raise SystemExit(f"{path} is missing: build it with python3 tools/package.py --build, or name its folder with --bin-dir")
                programs[shipped] = path.read_bytes()
    return programs


def chosen_roles(names):
    """The roles to package, in table order. The desktop archive carries the headless daemon and CLI, so it is only
    packaged with the headless one of its architecture, and one run packages one Linux architecture."""
    unknown = sorted(set(names) - set(ROLES))
    if unknown:
        raise SystemExit(f"unknown role {', '.join(unknown)}: choose from {', '.join(ROLES)}")
    roles = [role for name, role in ROLES.items() if name in names]
    linux = [role for role in roles if role.archive == "tar.gz"]
    if len({role.arch for role in linux}) > 1:
        raise SystemExit("package one Linux architecture per run: each lane builds its own on its own machine")
    for role in linux:
        if role.kind == "desktop" and f"linux-{role.arch}-headless" not in names:
            raise SystemExit(f"{role.name} ships the headless daemon and CLI, so package it with linux-{role.arch}-headless")
    if not roles:
        raise SystemExit("no role to package")
    return roles


class RollbackFailed(SystemExit):
    """Putting the previous files back failed too, so its copies are kept where the message says."""


def publish(staging, dist, names):
    """Moves the checked files over the old ones. If one can't go in, the ones already moved are put back, so a
    failure leaves the previous files rather than some of the new. If even that fails, the previous files stay in
    `staging`, which the caller then leaves alone."""
    kept = {}
    # Finish every rollback copy before changing any public path.
    for name in names:
        if (dist / name).exists():
            previous = staging / (name + ".previous")
            with (dist / name).open("rb") as old, previous.open("xb") as copy:
                shutil.copyfileobj(old, copy)
                copy.flush()
                os.fsync(copy.fileno())
            kept[name] = previous
    try:
        for name in names:
            os.replace(staging / name, dist / name)
    except BaseException:
        stuck = []
        for name in reversed(names):
            # A still-staged file means its public path hasn't been changed by this run.
            if (staging / name).exists():
                continue
            try:
                if name in kept:
                    os.replace(kept[name], dist / name)
                else:
                    (dist / name).unlink(missing_ok=True)
            except OSError as error:
                stuck.append(f"{name}: {error}")
        if stuck:
            raise RollbackFailed(f"the previous release state could not be restored ({'; '.join(stuck)}); remaining rollback files are kept in {staging}")
        raise


def lock(dist):
    """Return the owned OS-lock handle. Keep the pathname stable: never unlink or replace it."""
    path = dist / ".package.lock"
    handle = path.open("a+b")
    try:
        if os.name == "nt":
            import msvcrt

            # Windows permits locking a byte beyond EOF. No PID text or timestamp is needed.
            handle.seek(0)
            msvcrt.locking(handle.fileno(), msvcrt.LK_NBLCK, 1)
        else:
            import fcntl

            fcntl.flock(handle.fileno(), fcntl.LOCK_EX | fcntl.LOCK_NB)
    except BaseException as error:
        handle.close()
        if isinstance(error, OSError) and error.errno in (errno.EACCES, errno.EAGAIN):
            raise SystemExit(f"another packaging run holds {path}") from error
        raise
    return handle


def package(app=APP, exe=EXE, dist=None, revision="HEAD", allow_dirty=False, notices=None, folders=None, roles=("windows",), bin_dir=None):
    """`notices` is THIRD-PARTY-NOTICES.txt as bytes (made from Cargo's metadata when None; a dict gives each role's
    own) and `folders` the builder's folders the program mustn't name (this PC's, when None). `roles` names the
    archives to make (see ROLES) and `bin_dir` the folder the Linux programs are read from."""
    app = pathlib.Path(app)
    dist = pathlib.Path(dist) if dist else app / "dist"
    roles = chosen_roles(roles)
    windows = any(role.name == "windows" for role in roles)
    linux = [role for role in roles if role.archive == "tar.gz"]
    dist.mkdir(parents=True, exist_ok=True)
    staging = None
    keep_staging = False
    published = []
    lock_handle = lock(dist)
    try:
        if windows:
            if not exe.is_file():
                raise SystemExit(f"{exe} is missing: run python tools/package.py --build first")
            cli = exe.with_name(CLI_EXE)
            if not cli.is_file():
                raise SystemExit(f"{cli} is missing: run python tools/package.py --build first")
            # The layout before dist/private put the PDB beside the zips, where it could be attached to a release by mistake.
            old = sorted(path.name for path in dist.glob("*.pdb"))
            if old:
                raise SystemExit(f"{', '.join(old)} in {dist} is from the earlier layout and names the build PC's folders: move it into {dist / PRIVATE} or delete it")
            pdb = exe.with_name(PDB_NAME)
            if not pdb.is_file():
                raise SystemExit(f"{pdb} is missing, so this release's crashes couldn't be read later: build it with python tools/package.py --build")
        if linux:
            programs = read_linux_programs(linux, bin_dir or app / "target" / "current" / "release")
        revision = git(app, "rev-parse", "--verify", revision + "^{commit}").decode().strip()
        if not allow_dirty and git(app, "status", "--porcelain", "--untracked-files=no").strip():
            raise SystemExit("tracked files have uncommitted changes, so the program may not match the revision: commit them first")
        if windows:
            exe_bytes = exe.read_bytes()
            cli_bytes = cli.read_bytes()
        files = tracked_sources(app, revision)
        names = {name for name, _ in files}
        if not {"README.md", "LICENSE", "Cargo.toml"} <= names:
            raise SystemExit("README.md, LICENSE and Cargo.toml must be tracked at this revision")
        version = package_version(files)
        folders = home_folders(app) if folders is None else folders
        if windows:
            check_windows_runtime("ark-server-hub.exe", exe_bytes)
            check_windows_runtime(CLI_EXE, cli_bytes)
            check_build(exe_bytes, revision, version, folders)
            try:
                check_build(cli_bytes, revision, folders=folders)
            except SystemExit as error:
                raise SystemExit(f"{CLI_EXE}: {error}") from error
        for shipped, data in programs.items() if linux else ():
            try:
                check_elf(shipped, data, linux[0].arch)
                # Every program carries exactly the revision's build id, so all of them in one archive, and the daemon and
                # CLI in both archives of an architecture, carry the same one.
                check_build(data, revision, folders=folders)
            except SystemExit as error:
                raise SystemExit(f"{shipped}: {error}") from error
        role_notices = {}
        for role in roles:
            if isinstance(notices, dict):
                role_notices[role.name] = notices[role.name]
            elif notices is not None:
                role_notices[role.name] = notices
            else:
                role_notices[role.name] = revision_notices(files, role)
        if windows:
            program_zip, source_zip = archive_names(version)
            notices_text = role_notices["windows"]
        staging = pathlib.Path(tempfile.mkdtemp(prefix=".staging-", dir=dist))
        if windows:
            write_program_zip(staging / program_zip, revision, exe_bytes, files, notices_text, cli_bytes)
            write_source_zip(staging / source_zip, revision, exe_bytes, files, cli_bytes)
            verify(staging / program_zip, revision, exe_bytes, files, "ark-server-hub", True, program_zip, notices_text, cli_bytes=cli_bytes)
            verify(staging / source_zip, revision, exe_bytes, files, "ark-server-hub-source", False, source_zip, cli_bytes=cli_bytes)
            (staging / SUMS).write_text(sums_text([(name, (staging / name).read_bytes()) for name in (program_zip, source_zip)]), encoding="utf-8", newline="\n")
            # The PDB names the build PC's folders. It is kept for reading crashes and goes where nothing is attached to a release.
            check_published([staging / program_zip, staging / source_zip, staging / SUMS], exe_bytes, folders)
            symbols = f"{PRIVATE}/ark-server-hub-{version}.pdb"
            (staging / PRIVATE).mkdir()
            (dist / PRIVATE).mkdir(exist_ok=True)
            shutil.copyfile(pdb, staging / symbols)
            published += [program_zip, source_zip, SUMS, symbols]
        if linux:
            mtime = commit_time(app, revision)
            archives = []
            for role in linux:
                name = linux_archive_name(version, role)
                own = {shipped: programs[shipped] for _, shipped in role.binaries}
                members = linux_members(name, version, revision, role, files, own, role_notices[role.name])
                write_linux_archive(staging / name, members, mtime)
                verify_linux_archive(staging / name, members, mtime)
                archives.append(name)
            lane_sums = linux_sums_name(linux[0].arch)
            (staging / lane_sums).write_text(sums_text([(name, (staging / name).read_bytes()) for name in archives]), encoding="utf-8", newline="\n")
            check_published([staging / name for name in (*archives, lane_sums)], b"", folders, programs.values())
            published += [*archives, lane_sums]
        publish(staging, dist, tuple(published))
    except RollbackFailed:
        keep_staging = True
        raise
    finally:
        try:
            if staging and not keep_staging:
                shutil.rmtree(staging, ignore_errors=True)
        finally:
            lock_handle.close()
    if windows and not linux:
        return [dist / program_zip, dist / source_zip, dist / symbols, dist / SUMS]
    return [dist / name for name in published]


ARCHIVE_NAME = re.compile(r"^ark-server-hub-(?P<version>.+?)(?:(?P<source>-source\.zip)|-linux-(?P<arch>x86_64|aarch64)-(?P<kind>headless|desktop)\.tar\.gz|\.zip)$")
SUMS_LINE = re.compile(r"([0-9a-f]{64})  ([^/\\\s.][^/\\\r\n]*)")
REVISION = re.compile(r"[0-9a-f]{40}")


def read_sums(name, data):
    """[(digest, file name)] from a file in sha256sum's format, refusing any other line or a name with a folder in it."""
    try:
        lines = data.decode("utf-8").split("\n")
    except UnicodeDecodeError as error:
        raise SystemExit(f"{name} isn't UTF-8 text: {error}") from error
    if lines[-1] != "":
        raise SystemExit(f"{name} doesn't end with a newline")
    entries = []
    for line in lines[:-1]:
        found = SUMS_LINE.fullmatch(line)
        if not found:
            raise SystemExit(f"{name} holds a line that isn't \"<sha256>  <file name>\": {line[:80]!r}")
        entries.append(found.groups())
    listed = [entry[1] for entry in entries]
    if len(set(listed)) != len(listed):
        raise SystemExit(f"{name} lists a file twice")
    return entries


def sha256(data):
    return hashlib.sha256(data).hexdigest()


def archive_record(name, data):
    """(version, revision, {program: sha256}) for a release archive, from its own MANIFEST.json, after checking
    that the manifest names this archive and that the programs in it have the digests it gives."""
    found = ARCHIVE_NAME.match(name)
    if not found or not valid_release_version(found["version"]):
        raise SystemExit(f"{name} isn't named as a release archive")
    version = found["version"]
    check_download_size(name, len(data))
    try:
        if name.endswith(".zip"):
            top = "ark-server-hub-source" if found["source"] else "ark-server-hub"
            with zipfile.ZipFile(io.BytesIO(data)) as z:
                if not found["source"]:
                    check_windows_zip(name, z)
                manifest_data = json.loads(z.read(f"{top}/MANIFEST.json"))
                if not isinstance(manifest_data, dict):
                    raise SystemExit(f"{name} holds an invalid MANIFEST.json")
                binaries = {}
                if not found["source"]:
                    # Read each member to EOF to check its CRC without allocating the full uncompressed ZIP.
                    for member in WINDOWS_FILES - {"MANIFEST.json"}:
                        with z.open(f"{top}/{member}") as stream:
                            digest = hashlib.file_digest(stream, "sha256").hexdigest()
                        if member in ("ark-server-hub.exe", CLI_NAME):
                            binaries[member] = digest
            if not found["source"] and (manifest_data.get("program_sha256"), manifest_data.get("cli_sha256")) != (binaries["ark-server-hub.exe"], binaries[CLI_NAME]):
                raise SystemExit(f"{name}'s programs don't have the digests its MANIFEST.json gives")
        else:
            top = name[:-len(".tar.gz")]
            role = ROLES[f"linux-{found['arch']}-{found['kind']}"]
            with tarfile.open(fileobj=io.BytesIO(data), mode="r:gz") as tar:
                def member(inside):
                    try:
                        return tar.extractfile(f"{top}/{inside}").read()
                    except (KeyError, AttributeError) as error:
                        raise SystemExit(f"{name} has no {inside}") from error
                manifest_data = json.loads(member("MANIFEST.json"))
                binaries = {shipped: sha256(member(shipped)) for _, shipped in role.binaries}
            if (manifest_data.get("version"), manifest_data.get("role"), manifest_data.get("target"), manifest_data.get("binaries")) != (version, role.kind, role.target, binaries):
                raise SystemExit(f"{name}'s MANIFEST.json doesn't match its name or its programs")
    except (zipfile.BadZipFile, tarfile.TarError, OSError, EOFError, KeyError, ValueError) as error:
        raise SystemExit(f"{name} is damaged or isn't a release archive: {error!r}") from error
    if manifest_data.get("package") != name:
        raise SystemExit(f"{name}'s MANIFEST.json names {manifest_data.get('package')!r}, not itself")
    revision = manifest_data.get("revision")
    if not isinstance(revision, str) or not REVISION.fullmatch(revision):
        raise SystemExit(f"{name}'s MANIFEST.json names no full revision")
    return version, revision, binaries


def release_manifest(version, revision, archives):
    """release-manifest.json: every archive, its digest and its programs' digests, and the one revision they share."""
    return (json.dumps({
        "package": "ark-server-hub",
        "version": version,
        "revision": revision,
        "archives": {name: {"sha256": sha256(data), "binaries": binaries} for name, (data, binaries) in sorted(archives.items())},
    }, indent=2) + "\n").encode()


def signing_command(version, revision):
    """The offline command that signs SHA256SUMS.txt in the legacy format `ark-server-hubctl verify` reads."""
    return f'minisign -S -l -s <secret key> -m {SUMS} -t "{TRUSTED_COMMENT.format(version=version, revision=revision)}"'


def release(out, lanes):
    """Checks every lane's archives against its own checksum file and their manifests against each other, then writes
    copies of those very bytes, release-manifest.json and the single SHA256SUMS.txt into `out`. Returns the signing command."""
    out = pathlib.Path(out)
    lanes = [pathlib.Path(lane) for lane in lanes]
    if not lanes:
        raise SystemExit("name at least one lane folder with --lane")
    if any(out.resolve() == lane.resolve() for lane in lanes):
        raise SystemExit(f"{out} is a lane folder: the release goes in a folder of its own, as the Windows lane's {SUMS} is not the release's")
    archives = {}
    for lane in lanes:
        sums_files = sorted(path for path in lane.glob("SHA256SUMS*.txt") if path.name == SUMS or re.fullmatch(r"SHA256SUMS-linux-(?:x86_64|aarch64)\.txt", path.name))
        if not sums_files:
            raise SystemExit(f"{lane} holds no lane checksum file ({SUMS} or {linux_sums_name('<arch>')})")
        for sums_file in sums_files:
            for digest, name in read_sums(f"{lane.name}/{sums_file.name}", read_asset(sums_file)):
                path = lane / name
                if not path.is_file():
                    raise SystemExit(f"{sums_file} lists {name}, which isn't in {lane}")
                data = read_asset(path)
                if sha256(data) != digest:
                    raise SystemExit(f"{path} doesn't match the digest {sums_file.name} gives: it changed or was cut short")
                if name in archives:
                    raise SystemExit(f"{name} is listed by two lanes")
                archives[name] = data
    records = {name: archive_record(name, data) for name, data in archives.items()}
    versions = sorted({record[0] for record in records.values()})
    revisions = sorted({record[1] for record in records.values()})
    if len(versions) != 1 or len(revisions) != 1:
        raise SystemExit(f"the lanes packaged different versions or revisions ({', '.join(versions)}; {', '.join(revisions)}): package one revision everywhere")
    version, revision = versions[0], revisions[0]
    for arch in ELF_MACHINE:
        headless, desktop = (records.get(f"ark-server-hub-{version}-linux-{arch}-{kind}.tar.gz") for kind in ("headless", "desktop"))
        if desktop and (not headless or any(desktop[2][name] != headless[2][name] for _, name in DAEMON)):
            raise SystemExit(f"the {arch} desktop archive's daemon and CLI aren't the headless archive's: package both together")
    manifest_bytes = release_manifest(version, revision, {name: (data, records[name][2]) for name, data in archives.items()})
    sums = sums_text(sorted([*archives.items(), (RELEASE_MANIFEST, manifest_bytes)])).encode()
    check_download_size(SUMS, len(sums))
    names = (*sorted(archives), RELEASE_MANIFEST, SUMS)
    staging = None
    keep_staging = False
    out.mkdir(parents=True, exist_ok=True)
    lock_handle = lock(out)
    try:
        stray = sorted(path.name for path in out.iterdir() if path.name not in names and path.name != ".package.lock" and not path.name.startswith(".staging-"))
        if stray:
            raise SystemExit(f"{out} already holds {', '.join(stray)}: use an empty folder, so nothing else is uploaded or signed with the release")
        staging = pathlib.Path(tempfile.mkdtemp(prefix=".staging-", dir=out))
        for name, data in archives.items():
            (staging / name).write_bytes(data)
        (staging / RELEASE_MANIFEST).write_bytes(manifest_bytes)
        (staging / SUMS).write_bytes(sums)
        publish(staging, out, names)
    except RollbackFailed:
        keep_staging = True
        raise
    finally:
        try:
            if staging and not keep_staging:
                shutil.rmtree(staging, ignore_errors=True)
        finally:
            lock_handle.close()
    return signing_command(version, revision)


def check_release_assets(tag, assets, draft, public_key=None):
    """Refuses a GitHub release whose assets ({file name: bytes}) break the rules below; returns its version.

    The legacy Windows updater only reads a release's tag, draft and prerelease flags, whether it has any assets and its page
    (src/appupdate.rs `find`), and offers the newest non-draft one with assets. So a non-draft release always
    carries the Windows program zip, and a Linux-only release stays a draft. Beyond that: exactly one program zip
    (with its source zip), Linux archives only as .tar.gz with distinct platform names, x86_64 whenever Linux is
    there, every name of the tag's version and nothing unknown; release-manifest.json naming every archive and
    SHA256SUMS.txt listing every archive and the manifest with their digests; and SHA256SUMS.txt.minisig in the
    legacy format with the trusted comment that names this version and revision (and, given `public_key`, made by that key)."""
    found = re.fullmatch(r"v(.+)", tag or "")
    if not found or not valid_release_version(found.group(1)):
        raise SystemExit(f"the tag {tag!r} isn't v<version>")
    version = found.group(1)
    program, source = archive_names(version)
    for name in (program, SUMS, SIGNATURE):
        if name in assets:
            check_download_size(name, len(assets[name]))
    linux = {f"ark-server-hub-{version}-linux-{arch}-{kind}.tar.gz" for arch in ELF_MACHINE for kind in ("headless", "desktop")}
    names = set(assets)
    problems = []
    for name in sorted(names - {program, source, RELEASE_MANIFEST, SUMS, SIGNATURE} - linux):
        if name.endswith(".zip"):
            problems.append(f"{name}: a release holds exactly one program zip, {program} (with {source}), and Linux archives are .tar.gz")
        else:
            problems.append(f"{name} isn't one of the assets a {version} release holds")
    archives = sorted(names & ({program, source} | linux))
    if not draft and program not in names:
        problems.append(f"a published release must carry {program}: The legacy Windows updater offers any non-draft release with assets, so a Linux-only release stays a draft")
    if (program in names) != (source in names):
        problems.append(f"{program} and {source} go together")
    x86_64 = {name for name in linux if "-linux-x86_64-" in name}
    if names & linux and not x86_64 <= names:
        problems.append(f"a Linux release carries both x86_64 archives ({', '.join(sorted(x86_64))}); aarch64 is optional")
    if not archives:
        problems.append("the release holds no archive")
    for required in (RELEASE_MANIFEST, SUMS, SIGNATURE):
        if required not in names:
            problems.append(f"{required} is missing")
    revision = None
    if RELEASE_MANIFEST in names:
        try:
            manifest_data = json.loads(assets[RELEASE_MANIFEST])
            listed = manifest_data["archives"]
            if manifest_data.get("package") != "ark-server-hub" or manifest_data.get("version") != version:
                problems.append(f"{RELEASE_MANIFEST} is for another package or version than {tag}")
            if sorted(listed) != archives:
                problems.append(f"{RELEASE_MANIFEST} doesn't name exactly the release's archives")
            for name in set(listed) & set(archives):
                if listed[name].get("sha256") != sha256(assets[name]):
                    problems.append(f"{name} doesn't match the digest {RELEASE_MANIFEST} gives")
            if isinstance(manifest_data.get("revision"), str) and REVISION.fullmatch(manifest_data["revision"]):
                revision = manifest_data["revision"]
            else:
                problems.append(f"{RELEASE_MANIFEST} names no full revision")
        except (ValueError, KeyError, TypeError, AttributeError) as error:
            problems.append(f"{RELEASE_MANIFEST} can't be read: {error!r}")
    if SUMS in names:
        try:
            entries = read_sums(SUMS, assets[SUMS])
        except SystemExit as error:
            problems.append(str(error))
            entries = []
        listed = [name for _, name in entries]
        expected = sorted(archives + [RELEASE_MANIFEST] * (RELEASE_MANIFEST in names))
        if entries and listed != sorted(listed):
            problems.append(f"{SUMS} isn't sorted by name")
        if sorted(listed) != expected:
            problems.append(f"{SUMS} doesn't list exactly every archive and {RELEASE_MANIFEST}: {sorted(set(listed) ^ set(expected))[:5]}")
        for digest, name in entries:
            if name in assets and sha256(assets[name]) != digest:
                problems.append(f"{name} doesn't match the digest {SUMS} gives")
    if SIGNATURE in names and revision:
        problems += signature_problems(assets[SIGNATURE], assets.get(SUMS, b""), version, revision, public_key)
    if not problems and program in assets:
        # Re-check a downloaded or previously signed folder before creating a GitHub draft.
        _, program_revision, _ = archive_record(program, assets[program])
        if program_revision != revision:
            problems.append(f"{program}'s MANIFEST.json differs from the signed revision")
    if problems:
        raise SystemExit("the release's assets are refused:\n  " + "\n  ".join(problems))
    return version


def signature_problems(signature, sums, version, revision, public_key=None):
    """What is wrong with SHA256SUMS.txt.minisig: its shape, its algorithm (legacy Ed25519, not prehashed), its trusted
    comment and, given the public key, the signature itself."""
    import base64
    import binascii

    lines = signature.decode("utf-8", "replace").split("\n")
    if len(lines) < 4 or not lines[0].startswith("untrusted comment: ") or not lines[2].startswith("trusted comment: "):
        return [f"{SIGNATURE} isn't a minisign signature"]
    try:
        blob = base64.b64decode(lines[1], validate=True)
    except (binascii.Error, ValueError):
        return [f"{SIGNATURE} isn't a minisign signature"]
    if blob[:2] == b"ED":
        return [f"{SIGNATURE} is prehashed (ED): sign with minisign -S -l, the legacy format ark-server-hubctl verify reads"]
    if len(blob) != 74 or blob[:2] != b"Ed":
        return [f"{SIGNATURE} isn't a legacy Ed25519 minisign signature"]
    expected = TRUSTED_COMMENT.format(version=version, revision=revision)
    if lines[2] != f"trusted comment: {expected}":
        return [f"{SIGNATURE}'s trusted comment isn't {expected!r}"]
    if public_key is not None:
        sys.path.insert(0, str(pathlib.Path(__file__).resolve().parent))
        import minisign_lite

        try:
            minisign_lite.verify_text(public_key, sums, signature.decode("utf-8"))
        except ValueError as error:
            return [f"{SIGNATURE} doesn't verify with the given key: {error}"]
    return []


def run_tests(app=APP, clis=(None,)):
    """Run the packaging, web and MCP release gates before publishing. Each of `clis` is a CLI the MCP smoke test
    runs instead of its default (None: the Windows build's own)."""
    node = shutil.which("node")
    if not node:
        raise SystemExit("node isn't installed, so the web page's tests can't run: install it, or pass --skip-tests")
    commands = [[sys.executable, "-I", "tools/test_package.py"], [node, "--test", "tools/test_web.mjs"]]
    commands += [[sys.executable, "-I", "tools/test_mcp.py", "--release", *(["--exe", str(cli)] if cli else [])] for cli in clis]
    for command in commands:
        if subprocess.run(command, cwd=app).returncode:
            raise SystemExit(f"{' '.join(pathlib.Path(c).name if i == 0 else c for i, c in enumerate(command))} failed, so nothing was packaged")


def check_assets_folder(folder, tag=None, draft=False, key=None):
    """check_release_assets on the files in `folder` (all of it is what would be uploaded, but the packager's lock)."""
    folder = pathlib.Path(folder)
    assets = {path.name: read_asset(path) for path in sorted(folder.iterdir()) if path.name != ".package.lock"}
    if tag is None:
        try:
            tag = "v" + json.loads(assets[RELEASE_MANIFEST])["version"]
        except (KeyError, ValueError, TypeError) as error:
            raise SystemExit(f"no --tag given and {folder / RELEASE_MANIFEST} names no version") from error
    public_key = pathlib.Path(key).read_text(encoding="utf-8") if key else None
    return check_release_assets(tag, assets, draft, public_key)


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--rev", default="HEAD", help="the revision to package (default HEAD)")
    parser.add_argument("--allow-dirty", action="store_true", help="package even with uncommitted changes to tracked files")
    parser.add_argument("--build", action="store_true", help="run cargo build --release first, with this PC's folders mapped out of the program")
    parser.add_argument("--skip-tests", action="store_true", help="don't run the packaging, web page and MCP tests first")
    parser.add_argument("--role", action="append", choices=list(ROLES), help="an archive to make, repeatable (default: windows)")
    parser.add_argument("--bin-dir", type=pathlib.Path, help="the folder holding the built Linux programs (default target/current/release)")
    parser.add_argument("--release", metavar="OUT", type=pathlib.Path, help="write the release's manifest and SHA256SUMS.txt from the --lane folders")
    parser.add_argument("--lane", metavar="DIR", type=pathlib.Path, action="append", default=[], help="a lane's dist folder, for --release")
    parser.add_argument("--check-assets", metavar="DIR", type=pathlib.Path, help="check a release folder's assets against the release rules")
    parser.add_argument("--tag", help="the release's tag, for --check-assets (default v<version> from release-manifest.json)")
    parser.add_argument("--draft", action="store_true", help="the release stays a draft, for --check-assets")
    parser.add_argument("--key", type=pathlib.Path, help="a minisign public key the signature must verify with, for --check-assets")
    args = parser.parse_args()
    if args.release:
        command = release(args.release, args.lane)
        print(f"Wrote {args.release / RELEASE_MANIFEST} and {args.release / SUMS}. Sign it offline, in {args.release}, with:")
        print(command)
        return
    if args.check_assets:
        version = check_assets_folder(args.check_assets, args.tag, args.draft, args.key)
        print(f"The assets in {args.check_assets} are a valid {version} release" + (" draft" if args.draft else ""))
        return
    sys.path.insert(0, str(APP / "tools"))
    import release_docs
    revision = git(APP, "rev-parse", "--verify", args.rev + "^{commit}").decode().strip()
    release_docs.check(lambda name: git(APP, "show", f"{revision}:{name}"))
    roles = chosen_roles(args.role or ["windows"])
    windows = any(role.name == "windows" for role in roles)
    linux = [role for role in roles if role.archive == "tar.gz"]
    if args.build and args.bin_dir:
        parser.error("--bin-dir names programs built already, so it doesn't go with --build")
    build_folder = None
    try:
        if args.build:
            if windows:
                build_release(APP)
            if linux:
                build_folder = build_linux(APP, linux)
        bin_dir = build_folder / "release" if build_folder else args.bin_dir
        if not args.skip_tests:
            clis = [None] * windows + [(bin_dir or APP / "target" / "current" / "release") / "ark-server-hubctl"] * bool(linux)
            run_tests(clis=clis)
        for path in package(revision=revision, allow_dirty=args.allow_dirty, roles=[role.name for role in roles], bin_dir=bin_dir):
            print(path, path.stat().st_size)
    finally:
        if build_folder:
            shutil.rmtree(build_folder, ignore_errors=True)


if __name__ == "__main__":
    main()
