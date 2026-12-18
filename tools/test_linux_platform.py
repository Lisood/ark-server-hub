"""Prove the Linux platform facts LINUX_RELEASE_PLAN.md relies on, in disposable containers.

Usage: python tools/test_linux_platform.py [case ...] [--group NAME] [--list] [--self-check]
Requires Python 3.11+ and a Linux Docker engine. Case names may end in *.
  kernel   files, leases, renames, mounts, locks, sockets, Xvfb
  units    the plan's own units and polkit rule, systemd and cgroups, with a stand-in game and Hub
  install  packaging/linux/install.sh under systemd: install, reboot, upgrade, bad download, failed start,
           rollback, uninstall. The release-* cases install real signed archives from --artifacts DIR.
  shutdown a real systemd shutdown of the container with the Hub up, hung and absent
  std      the Rust standard library on Linux
  clock    the Hub's local time without a zone or tzdata (downloads sad-chrono)
  hub      the Hub's own path helpers, compiled from --source. Runs only when it is named.
--local runs only the hub group, with this Linux machine's rustc in a private temporary folder.
Containers cannot prove a real reboot, AppArmor's user-namespace limit, a desktop session, exFAT or
case folding on a kernel without them. The first run builds a small Ubuntu image and downloads packages.
"""
import argparse
import fnmatch
import json
import os
from pathlib import Path
import re
import secrets
import subprocess
import sys
import tempfile
import time
import unittest

sys.dont_write_bytecode = True
APP = Path(__file__).resolve().parents[1]
HERE = APP / "tools" / "linux-platform"
IMAGE = "ark-hub-platform-check"
RUST = "rust@sha256:1f0dbad1df66647807e6952d1db85d0b2bda7606cb2139d82517e4f009967376"
CHRONO = "0.5.2"
GROUPS = ("kernel", "units", "shutdown", "std", "clock", "hub", "install")
LIMITS = ["--memory", "2g", "--cpus", "4"]
PORTS = ["--sysctl", "net.ipv4.ip_unprivileged_port_start=1024"]
HELPERS = {"paths/host.rs": ("validate", "absolute", "missing", "resolve", "reachable", "key", "key_within", "within", "ensure_inside",
                             "same_folder", "contains_folder", "moved_path", "same_written")}
CLOCKS = {  # name: container options, wanted offset
    "clock-nothing-set": (["--tmpfs", "/usr/share/zoneinfo"], "+00:00"),
    "clock-tz-with-tzdata": (["-e", "TZ=Australia/Brisbane"], "+10:00"),
    "clock-tz-without-tzdata": (["-e", "TZ=Australia/Brisbane", "--tmpfs", "/usr/share/zoneinfo"], "+00:00"),
    "clock-misspelt-tz": (["-e", "TZ=Australia/Brisbame"], "+00:00"),
}


def name():
    return f"{IMAGE}-{secrets.token_hex(4)}"


def docker(*args, timeout=120, stdin=None, ok=True):
    container = None
    if args[0] == "run":
        if "--name" not in args:
            args = ("run", "--name", name(), *args[1:])
        container = args[args.index("--name") + 1]
    try:
        done = subprocess.run(["docker", *args], capture_output=True, text=True, encoding="utf-8", errors="replace", input=stdin, timeout=timeout)
    except BaseException:
        if container:
            remove(container)
        raise
    if ok and done.returncode:
        raise RuntimeError(f"docker {args[0]}: {(done.stderr or done.stdout).strip()[-800:]}")
    return done.stdout


def remove(container):
    subprocess.run(["docker", "rm", "-f", "-v", container], capture_output=True, timeout=60)


def mount(source, target):
    return ["--mount", f"type=bind,src={source},dst={target},readonly"]


def build():
    print("Building the Ubuntu image", flush=True)
    docker("build", "-q", "-t", IMAGE, "-", stdin=(HERE / "Dockerfile").read_text(encoding="utf-8"), timeout=900)


def helper(text, function):
    """The function's source, or nothing: the compiler then names what a case still uses."""
    pattern = rf"^((?:#\[[^\n]*\]\n)*)((?:pub(?:\(crate\))? )?fn {function}\(.*?^}}$)"
    for found in re.finditer(pattern, text, re.M | re.S):
        if "#[cfg(windows)]" not in found[1]:
            return found[2]
    return ""


def helpers(source):
    parts = []
    for file, functions in HELPERS.items():
        text = (source / file).read_text(encoding="utf-8").replace("\r\n", "\n")
        parts += [helper(text, function) for function in functions]
    return "\n".join(parts) + "\n"


def declared(text):
    """The case names a probe script defines, read without running it, as it imports Linux-only modules."""
    filesystems = re.findall(r'"(\w+)": \["mkfs', text) + ["tmpfs", "overlay"]
    names = re.findall(r'^@case\("([\w-]+)"\)', text, re.M)
    names += [f"{stem}-{fs}" for stem in re.findall(r'^@per_fs\("([\w-]+)"\)', text, re.M) for fs in filesystems]
    names += [found.replace("_", "-") for found in re.findall(r"^@case\ndef (\w+)\(", text, re.M)]
    if found := re.search(r"^for hub_state in \((.*)\):", text, re.M):
        names += [f"execstop-saves-hub-{state}" for state in re.findall(r'"(\w+)"', found[1])]
    return names


def catalogue():
    read = lambda file: (HERE / file).read_text(encoding="utf-8")
    rust = re.findall(r'case\("((?:std|hub)-[\w-]+)"', read("semantics.rs"))
    return {"kernel": declared(read("probe.py")), "units": declared(read("units.py")), "install": declared(read("installer.py")),
            "shutdown": [f"shutdown-hub-{state}" for state in ("up", "hung", "absent")],
            "std": [case for case in rust if case.startswith("std-")], "clock": list(CLOCKS), "hub": [case for case in rust if case.startswith("hub-")]}


PLAN_FILES = ("ark-hub-game@.service", "ark-server-hub.service", "50-ark-server-hub.rules")


def plan_files(text):
    """The units and the polkit rule as the plan writes them, so that its text is what the cases run."""
    found = {}
    for kind, block in re.findall(r"^```(ini|js)\n(.*?)^```$", text.replace("\r\n", "\n"), re.M | re.S):
        if kind == "js" and "polkit.addRule" in block:
            found[PLAN_FILES[2]] = block
        parts = re.split(r"^# (\S+\.service)\b.*\n", block, flags=re.M) if kind == "ini" else []
        found.update((name, body) for name, body in zip(parts[1::2], parts[2::2]) if name in PLAN_FILES)
    if missing := [name for name in PLAN_FILES if name not in found]:
        raise RuntimeError(f"The plan has no text for {', '.join(missing)}")
    return found


def lines(text):
    return [json.loads(line) for line in text.splitlines() if line.startswith('{"case"')]


def kernel(cases, _):
    return lines(docker("run", "--rm", "--privileged", *LIMITS, *PORTS, *mount(HERE, "/probe"), IMAGE, "python3", "-B", "/probe/probe.py", *cases, timeout=400))


def booted(container):
    end = time.monotonic() + 60
    while time.monotonic() < end:
        if docker("exec", container, "systemctl", "is-system-running", ok=False).strip() in ("running", "degraded"):
            return
        time.sleep(0.5)
    raise RuntimeError("systemd did not finish starting")


def with_systemd(action, plan, mounts=()):
    container = name()
    stage = tempfile.TemporaryDirectory()
    try:
        for file, text in plan_files(plan.read_text(encoding="utf-8")).items():
            (Path(stage.name) / file).write_text(text, encoding="utf-8", newline="\n")
        docker("run", "-d", "--name", container, "--privileged", "--cgroupns", "private", *LIMITS, "--tmpfs", "/run", "--tmpfs", "/tmp", *mount(HERE, "/probe"), *mount(stage.name, "/plan"),
               *mounts, IMAGE)
        booted(container)
        return action(container)
    finally:
        remove(container)
        stage.cleanup()


def units(cases, options):
    return with_systemd(lambda container: lines(docker("exec", container, "python3", "-B", "/probe/units.py", *cases, timeout=600)), options.plan)


def shutdown(cases, options):
    def one(container, state):
        docker("exec", container, "python3", "-B", "/probe/units.py", "shutdown-prepare", state)
        docker("exec", container, "systemctl", "poweroff", "--no-block", ok=False)
        docker("wait", container, timeout=90)
        docker("start", container)
        booted(container)
        return lines(docker("exec", container, "python3", "-B", "/probe/units.py", "shutdown-verify", state))
    return [result for case in cases for result in with_systemd(lambda container: one(container, case.rsplit("-", 1)[1]), options.plan)]


def reboot(container):
    """A real systemd shutdown and a fresh boot of the same container, with nobody logging in."""
    docker("exec", container, "systemctl", "poweroff", "--no-block", ok=False)
    docker("wait", container, timeout=90)
    docker("start", container)
    booted(container)


def install(cases, options):
    """Each story (install-* with stand-in archives, release-* with --artifacts) in a container of its own, in
    catalogue order, rebooting after its prepare-reboot case."""
    mounts = [*mount(APP / "packaging" / "linux", "/packaging"), *mount(APP / "tools" / "minisign_lite.py", "/tools/minisign_lite.py")]
    if options.artifacts:
        mounts += mount(options.artifacts.resolve(), "/artifacts")
    results = []
    for story in ("install-", "release-"):
        picked = [case for case in catalogue()["install"] if case in cases and case.startswith(story)]
        if not picked:
            continue
        if story == "release-" and not options.artifacts:
            results += [dict(case=case, status="SKIP", seconds=0, observed="needs --artifacts DIR") for case in picked]
            continue

        def run(container):
            found = []
            for part in split_at_reboot(picked):
                if found:
                    reboot(container)
                env = ["-e", "UNTIL_N0=1"] if options.until_n0 else []
                found += lines(docker("exec", *env, container, "python3", "-B", "/probe/installer.py", *part, timeout=900))
            return found
        results += with_systemd(run, options.plan, mounts)
    return results


def split_at_reboot(cases):
    """The cases up to each *-prepare-reboot, then the rest: the driver reboots between the parts."""
    parts, part = [], []
    for case in cases:
        part.append(case)
        if case.endswith("-prepare-reboot"):
            parts.append(part)
            part = []
    return parts + [part] * bool(part)


def semantics(group, source, local=False):
    with tempfile.TemporaryDirectory() as folder:
        work = Path(folder)
        if group == "hub":
            (work / "hub.rs").write_text(helpers(source), encoding="utf-8", newline="\n")
        (work / "semantics.rs").write_text((HERE / "semantics.rs").read_text(encoding="utf-8"), encoding="utf-8", newline="\n")
        if local:
            program = work / "semantics"
            subprocess.run(["rustc", "--edition", "2021", "--cap-lints", "allow", "--cfg", group, "-o", program, work / "semantics.rs"], check=True, timeout=200)
            env = dict(os.environ, HUB_PROBE_DIR=str(work / "hub"))
            return lines(subprocess.run([program, group], capture_output=True, text=True, check=True, timeout=60, env=env).stdout)
        (work / "run.sh").write_text(f"set -e\nrustc --edition 2021 --cap-lints allow {'--cfg hub ' if group == 'hub' else ''}-o /tmp/semantics /work/semantics.rs\n/tmp/semantics {group}\n", newline="\n")
        return lines(docker("run", "--rm", "--network", "none", "--user", "65534:65534", "--cap-drop", "ALL", "-e", "HOME=/tmp", *LIMITS, *PORTS, *mount(work, "/work"), RUST, "sh", "/work/run.sh", timeout=200))


def std(cases, options):
    return [result for result in semantics("std", options.source) if result["case"] in cases]


def hub(cases, options):
    return [result for result in semantics("hub", options.source, options.local) if result["case"] in cases]


def clock(cases, _):
    results, volume = [], name()
    with tempfile.TemporaryDirectory() as folder:
        work = Path(folder)
        (work / "src").mkdir()
        (work / "src/main.rs").write_text((HERE / "clock.rs").read_text(encoding="utf-8"), encoding="utf-8")
        (work / "Cargo.toml").write_text(f'[package]\nname = "clock"\nversion = "0.0.0"\nedition = "2021"\n[dependencies]\nchrono = {{ package = "sad-chrono", version = "={CHRONO}", default-features = false, features = ["clock"] }}\n')
        (work / "run.sh").write_text("set -e\ncp -r /work /tmp/work\ncargo build -q --manifest-path /tmp/work/Cargo.toml --target-dir /tmp/target\ncp /tmp/target/debug/clock /out/clock\n", newline="\n")
        try:
            docker("volume", "create", volume)
            docker("run", "--rm", *LIMITS, *mount(work, "/work"), "-v", f"{volume}:/out", RUST, "sh", "/work/run.sh", timeout=300)
            for case in cases:
                options, wanted = CLOCKS[case]
                seen = docker("run", "--rm", "--network", "none", *LIMITS, *options, "-v", f"{volume}:/out:ro", RUST, "/out/clock").strip()
                results.append(dict(case=case, status="PASS" if seen.endswith(wanted) else "FAIL", seconds=0, observed=seen))
        finally:
            subprocess.run(["docker", "volume", "rm", "-f", volume], capture_output=True, timeout=60)
    return results


def chosen(patterns, group, known):
    """The cases to run by group. Naming nothing runs every group but hub."""
    wanted = {}
    for key, cases in known.items():
        if group and key != group or not group and not patterns and key == "hub":
            continue
        picked = [case for case in cases if not patterns or any(fnmatch.fnmatchcase(case, pattern) for pattern in patterns)]
        if picked:
            wanted[key] = picked
    if not wanted:
        raise SystemExit("No case has that name")
    return wanted


def missing_results(cases, results):
    """A case that gave no result has failed, whatever ended the probe."""
    given = {result["case"] for result in results}
    return [dict(case=case, status="FAIL", seconds=0, observed="no result") for case in cases if case not in given]


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("cases", nargs="*")
    parser.add_argument("--group", choices=GROUPS)
    parser.add_argument("--source", type=Path, default=APP / "src", help="the Hub source the hub group takes its helpers from")
    parser.add_argument("--plan", type=Path, default=APP / "LINUX_RELEASE_PLAN.md", help="the plan the units and shutdown groups take the units and polkit rule from")
    parser.add_argument("--artifacts", type=Path, help="for the install group's release-* cases: a folder with base/, new/, bad/ and refused/ release archives")
    parser.add_argument("--until-n0", action="store_true", help="release-* cases: a container drop-in sets RestrictSUIDSGID=no, as linux/n0-native does")
    parser.add_argument("--list", action="store_true")
    parser.add_argument("--self-check", action="store_true", help="check this script alone, without Docker")
    parser.add_argument("--keep-image", action="store_true")
    parser.add_argument("--local", action="store_true", help="run the hub group with this Linux machine's rustc, without Docker")
    options = parser.parse_args()
    if options.self_check:
        sys.exit(not unittest.TextTestRunner().run(unittest.defaultTestLoader.loadTestsFromTestCase(SelfCheck)).wasSuccessful())
    known = catalogue()
    if options.list:
        for group, cases in known.items():
            print(*(f"{group:9} {case}" for case in cases), sep="\n")
        return
    wanted = chosen(options.cases, options.group or ("hub" if options.local else None), known)
    if options.local and set(wanted) != {"hub"}:
        raise SystemExit("--local runs only the hub group")
    needs_image = bool({"kernel", "units", "shutdown", "install"} & wanted.keys())
    tally = dict(PASS=0, FAIL=0, SKIP=0)
    try:
        if needs_image:
            build()
        for group, cases in wanted.items():
            print(f"== {group}", flush=True)
            try:
                results = globals()[group](cases, options)
            except (RuntimeError, OSError, subprocess.TimeoutExpired) as error:
                results = []
                print(error)
            for result in results + missing_results(cases, results):
                tally[result["status"]] += 1
                print(f"{result['status']} {result['case']} ({result['seconds']}s) {json.dumps(result['observed'])}", flush=True)
    finally:
        if needs_image and not options.keep_image:
            subprocess.run(["docker", "image", "rm", IMAGE], capture_output=True, timeout=60)
    print(", ".join(f"{count} {status}" for status, count in tally.items()))
    sys.exit(bool(tally["FAIL"]))


class SelfCheck(unittest.TestCase):
    def test_catalogue(self):
        known = catalogue()
        self.assertEqual(set(known), set(GROUPS))
        names = [case for cases in known.values() for case in cases]
        self.assertEqual(len(names), len(set(names)))
        for case in ("lease-ext4", "rename-overlay", "errno", "polkit-rule", "execstop-saves-hub-hung", "std-mapped-loopback", "hub-contains-nested"):
            self.assertIn(case, names)

    def test_helpers_are_found_in_their_linux_form(self):
        for file, functions in HELPERS.items():
            text = (APP / "src" / file).read_text(encoding="utf-8").replace("\r\n", "\n")
            for function in functions:
                self.assertTrue(helper(text, function), function)
        self.assertEqual(helper("#[cfg(windows)]\nfn f() {\n}\n#[cfg(unix)]\nfn f() {\n    1\n}\n", "f"), "fn f() {\n    1\n}")

    def test_every_group_has_a_runner(self):
        for group in GROUPS:
            self.assertTrue(callable(globals()[group]), group)

    def test_choice(self):
        known = {"kernel": ["lease-ext4", "errno"], "hub": ["hub-x"]}
        self.assertEqual(chosen([], None, known), {"kernel": ["lease-ext4", "errno"]})
        self.assertEqual(chosen(["lease-*"], None, known), {"kernel": ["lease-ext4"]})
        self.assertEqual(chosen([], "hub", known), {"hub": ["hub-x"]})
        self.assertEqual(chosen(["hub-x"], None, known), {"hub": ["hub-x"]})
        with self.assertRaises(SystemExit):
            chosen(["nothing"], None, known)

    def test_the_install_group_reboots_after_each_prepare_case(self):
        self.assertEqual(split_at_reboot(["a-fresh", "a-prepare-reboot", "a-after-reboot", "a-more"]),
                         [["a-fresh", "a-prepare-reboot"], ["a-after-reboot", "a-more"]])
        self.assertEqual(split_at_reboot(["a"]), [["a"]])
        names = catalogue()["install"]
        for story in ("install-", "release-"):
            mine = [n for n in names if n.startswith(story)]
            self.assertLess(mine.index(f"{story}prepare-reboot"), mine.index(f"{story}after-reboot"))

    def test_a_silent_probe_fails(self):
        self.assertEqual([r["status"] for r in missing_results(["a", "b"], [dict(case="a")])], ["FAIL"])

    def test_only_result_lines_are_read(self):
        self.assertEqual(lines('noise\n{"case": "a", "status": "PASS"}\n{"other": 1}'), [dict(case="a", status="PASS")])

    def test_helpers_come_out_whole(self):
        text = "fn other() {}\npub(crate) fn key(path: &Path) -> String {\n    if x {\n    }\n    y\n}\n\nfn key_within() {\n}\n"
        self.assertEqual(helper(text, "key"), "pub(crate) fn key(path: &Path) -> String {\n    if x {\n    }\n    y\n}")
        self.assertEqual(helper(text, "gone"), "")

    def test_helpers_select_the_linux_definition(self):
        text = ("#[cfg(windows)]\nfn missing() -> bool {\n    false\n}\n\n"
                "#[cfg(not(windows))]\nfn missing() -> bool {\n    true\n}\n")
        self.assertIn("true", helper(text, "missing"))
        self.assertEqual(helper(text.split("\n\n")[0], "missing"), "")

    def test_plan_text(self):
        plan = "```ini\n# ark-hub-game@.service (x)\n[Unit]\nA=1\n\n# ark-server-hub.service, y\n[Unit]\n# kept\nB=2\n```\n```js\npolkit.addRule(1)\n```\n"
        found = plan_files(plan)
        self.assertEqual(found["ark-hub-game@.service"], "[Unit]\nA=1\n\n")
        self.assertEqual(found["ark-server-hub.service"], "[Unit]\n# kept\nB=2\n")
        with self.assertRaises(RuntimeError):
            plan_files(plan.replace("polkit", "x"))

    def test_images_are_pinned(self):
        for text in (RUST, (HERE / "Dockerfile").read_text(encoding="utf-8").splitlines()[0]):
            self.assertRegex(text, r"@sha256:[0-9a-f]{64}$")


if __name__ == "__main__":
    main()
