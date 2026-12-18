"""Run a project lane and save its evidence.

Run with python -I tools/lanes.py <lane> [--evidence DIR]. Set
ARKHUB_LANES_HEAVY_LOCK to share a lock across checkouts in different folders.
"""

import argparse
import codecs
from contextlib import contextmanager, nullcontext
from dataclasses import dataclass
from datetime import datetime
import hashlib
import itertools
import json
import locale
import os
from pathlib import Path
import platform
import shutil
import signal
import subprocess
import sys
import tempfile
import threading
import time


@dataclass(frozen=True)
class Lane:
    steps: tuple
    heavy: bool = False
    timeout: float | None = None
    isolated: bool = False


PYTHON = (sys.executable, "-I")
HEADLESS = ("--no-default-features", "--features", "headless")
LINUX_CHECK_STEPS = (
    ("cargo", "check", "--locked", "--lib", *HEADLESS),
    ("cargo", "check", "--locked", "--lib"),
    ("cargo", "clippy", "--locked", "--all-targets", "--", "-D", "warnings"),
    ("cargo", "clippy", "--locked", "--all-targets", *HEADLESS, "--", "-D", "warnings"),
    ("cargo", "test", "--locked", *HEADLESS),
    ("cargo", "test", "--locked", *HEADLESS, "--", "--list"),
    ("cargo", "test", "--locked", "--lib"),
)
LANES = {
    "win-suite": Lane((("cargo", "test", "--locked", "--no-fail-fast"),),
                      heavy=True, timeout=1800, isolated=True),
    "list": Lane((("cargo", "test", "--locked", "--", "--list"),)),
    "clippy": Lane((("cargo", "clippy", "--locked", "--all-targets", "--", "-D", "warnings"),)),
    "fmt": Lane((("cargo", "fmt", "--check"),)),
    "web": Lane((("node", "--test", "tools/test_web.mjs"),)),
    "package": Lane(((*PYTHON, "tools/test_package.py"),)),
    "linux-check": Lane((), heavy=True),
    "linux-tools": Lane((
        (*PYTHON, "tools/test_linux_tools.py"),
        (*PYTHON, "tools/check_linux_plan.py"),
        (*PYTHON, "tools/check_ledger.py"),
        (*PYTHON, "tools/check_ledger.py", "--self-test"),
        (*PYTHON, "tools/check_test_gates.py"),
        (*PYTHON, "tools/check_test_gates.py", "--self-test"),
        (*PYTHON, "tools/test_linux_contract.py", "--self-check"),
        (*PYTHON, "tools/test_linux_platform.py", "--self-check"),
        (*PYTHON, "packaging/linux/test_units.py"),
    )),
    "crates": Lane(((*PYTHON, "tools/crate_guard.py"),)),
    "asa-compat": Lane((("cargo", "test", "--locked", "--manifest-path", "tools/asa-compat/Cargo.toml"),)),
    "docker-contract": Lane(((*PYTHON, "tools/test_linux_contract.py"),), heavy=True),
    "docker-platform": Lane(((*PYTHON, "tools/test_linux_platform.py"),), heavy=True),
    "light": Lane(("fmt", "clippy", "web", "package", "linux-tools", "crates")),
}


def now():
    return datetime.now().astimezone()


def evidence_folder(parent, name):
    parent.mkdir(parents=True, exist_ok=True)
    for index in itertools.count(1):
        folder = parent / (name if index == 1 else f"{name}-{index}")
        try:
            folder.mkdir()
        except FileExistsError:
            continue
        return folder


@contextmanager
def heavy_lock(path, lane, started_at):
    owner = path / "owner.txt"
    try:
        os.mkdir(path)
    except FileNotFoundError:
        # One lock per machine: a checkout outside wt/ must point at the shared one, not make its own.
        raise OSError(f"No shared lock folder at {path.parent}. Set ARKHUB_LANES_HEAVY_LOCK "
                      "to the machine's heavy.lock path.") from None
    except FileExistsError:
        try:
            holder = owner.read_text(encoding="utf-8").strip()
        except OSError as error:
            holder = f"owner.txt unavailable ({error})"
        raise OSError(f"Heavy lock is held at {path}\n{holder}") from None
    try:
        owner.write_text(f"lane={lane}\npid={os.getpid()}\nstarted_at={started_at}\n", encoding="utf-8")
        yield
    finally:
        owner.unlink(missing_ok=True)
        path.rmdir()


@contextmanager
def scratch_environment():
    parent = Path(tempfile.gettempdir()).resolve()
    if " " in str(parent):
        raise OSError(f"win-suite requires a scratch path without spaces. Set TEMP or TMP. Found {parent}")
    scratch = Path(tempfile.mkdtemp(prefix="arkhub-suite-", dir=parent))
    try:
        folders = {"APPDATA": "appdata", "LOCALAPPDATA": "local", "TEMP": "tmp", "TMP": "tmp"}
        for name in set(folders.values()):
            (scratch / name).mkdir()
        yield {variable: str(scratch / name) for variable, name in folders.items()}
    finally:
        # Windows may briefly keep test files locked after a run.
        for retries_left in range(3, -1, -1):
            try:
                shutil.rmtree(scratch)
                break
            except OSError as error:
                if retries_left:
                    time.sleep(0.5)
                else:
                    print(f"Could not remove scratch folder {scratch}, remove it by hand: {error}", flush=True)


# Stand-ins for an operator's real settings. Changes outside the exact Visual Studio telemetry store fail the lane.
CANARIES = {
    "APPDATA": ("ArkServerHub/config.json", "canary.txt"),
    "LOCALAPPDATA": ("ArkServerHub/Logs/hub.log", "canary.txt"),
}
VS_TELEMETRY = Path("Microsoft/VSApplicationInsights")


def seed_canaries(env):
    for variable, names in CANARIES.items():
        for name in names:
            path = Path(env[variable], name)
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_text(f"canary {variable} {name}\n", encoding="utf-8")
    # MSVC can spool events here even with developer-shell telemetry disabled. Create the store
    # before hashing so changes elsewhere in Microsoft/ still show up in the digest.
    (Path(env["LOCALAPPDATA"]) / VS_TELEMETRY).mkdir(parents=True, exist_ok=True)


def canary_digest(env):
    digest = {}
    for variable in CANARIES:
        folder = Path(env[variable])
        for path in (folder, *folder.rglob("*")):
            relative = path.relative_to(folder)
            if variable == "LOCALAPPDATA" and relative.is_relative_to(VS_TELEMETRY):
                continue
            key = f"{variable}/{relative.as_posix()}"
            try:
                # A folder's write time catches a file made and deleted again; mode catches read-only.
                info = path.stat()
                content = hashlib.sha256(path.read_bytes()).hexdigest() if path.is_file() else "folder"
                digest[key] = f"{content} {info.st_mtime_ns} {info.st_mode}"
            except OSError as error:
                digest[key] = f"unreadable: {error}"
    return digest


def probe(command, root, env):
    try:
        output = subprocess.run(command, cwd=root, env=env, capture_output=True, check=True,
                                text=True, errors="replace", timeout=10)
    except (OSError, subprocess.SubprocessError):
        return None
    return output.stdout.strip()


def snapshot(root, env):
    status = probe(("git", "status", "--porcelain"), root, env)
    return {
        "toolchain": {tool: probe((tool, "-V"), root, env) for tool in ("rustc", "cargo")},
        "git_sha": probe(("git", "rev-parse", "HEAD"), root, env),
        "dirty": bool(status) if status is not None else None,
    }


def stop_tree(process):
    if os.name == "nt":
        # shortcut: taskkill tracks descendants of a live parent. Use a Windows Job Object
        # if lanes begin launching detached processes or children that outlive intermediates.
        if process.poll() is None:
            taskkill = Path(os.environ["SystemRoot"]) / "System32/taskkill.exe"
            try:
                subprocess.run([taskkill, "/PID", str(process.pid), "/T", "/F"], check=True,
                               stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, timeout=5)
            except (OSError, subprocess.SubprocessError):
                process.kill()
    else:
        try:
            os.killpg(process.pid, signal.SIGKILL)
        except ProcessLookupError:
            pass
    process.wait()


def follow_output(log, finished):
    decoder = codecs.getincrementaldecoder(locale.getpreferredencoding(False))(errors="replace")
    with log.open("rb", buffering=0) as tail:
        while not finished.is_set():
            chunk = tail.read(65536)
            if chunk:
                print(decoder.decode(chunk), end="", flush=True)
            else:
                finished.wait(0.05)
        for chunk in iter(lambda: tail.read(65536), b""):
            print(decoder.decode(chunk), end="", flush=True)
        print(decoder.decode(b"", final=True), end="", flush=True)


def stream(command, root, env, log, timeout):
    group = ({"creationflags": subprocess.CREATE_NEW_PROCESS_GROUP} if os.name == "nt"
             else {"start_new_session": True})
    # A file keeps inherited handles from blocking EOF. A reader thread keeps console
    # backpressure from delaying the process timeout.
    finished = threading.Event()
    reader = threading.Thread(target=follow_output, args=(log, finished), daemon=True)
    with log.open("wb") as output, subprocess.Popen(
        command, cwd=root, env=env, stdout=output, stderr=subprocess.STDOUT, **group
    ) as process:
        try:
            reader.start()
            return process.wait(timeout=timeout)
        except BaseException:
            stop_tree(process)
            raise
        finally:
            finished.set()
            if reader.ident is not None:
                # Bounded: a console that stopped reading must not hold the lock or run.json back.
                reader.join(timeout=30)


def run_step(lane, command, root, env, log, timeout):
    started = now()
    print(f"[{lane}] {subprocess.list2cmdline(command)}", flush=True)
    error = None
    timed_out = False
    interrupted = False
    try:
        code = stream(command, root, env, log, timeout)
    except subprocess.TimeoutExpired:
        timed_out = True
        code, error = 124, f"Timed out after {timeout} seconds"
    except KeyboardInterrupt:
        interrupted = True
        code, error = 130, "Interrupted"
    except OSError as exc:
        code = 127 if isinstance(exc, FileNotFoundError) else 1
        error = f"Could not run {command[0]}: {exc}"
    if error:
        print(error, flush=True)
        with log.open("ab") as output:
            output.write(f"\n{error}\n".encode("utf-8"))
    return {
        "lane": lane, "command": command, "log": log.name, "exit_code": code,
        "timed_out": timed_out, "interrupted": interrupted,
        "started_at": started.isoformat(), "ended_at": now().isoformat(),
    }


def steps_for(name, table):
    for step in table[name].steps:
        if isinstance(step, str):
            yield from steps_for(step, table)
        else:
            yield name, step


def git_common_dir(root):
    return Path(subprocess.check_output(
        ["git", "-C", str(root), "rev-parse", "--path-format=absolute", "--git-common-dir"],
        text=True, encoding="utf-8", stderr=subprocess.PIPE,
    ).strip())


def linux_check_command(root, sha, folder):
    if not sha:
        raise OSError("Could not determine the checkout's HEAD")
    # A linked worktree's .git file contains a Windows path. Its shared Git directory
    # contains the same objects and can be opened with Linux Git after path translation.
    return ("wsl", "-d", "Ubuntu", "--exec", "python3", "-I", "tools/lanes.py",
            "--wsl-linux-check", git_common_dir(root).as_posix(), sha, folder.resolve().as_posix())


def wsl_linux_check(source, sha, folder):
    def wslpath(path):
        return Path(subprocess.check_output(("wslpath", "-u", path), text=True).strip())

    logs = wslpath(folder)
    home = Path.home()
    parent = home / "lx"
    report = {"platform": platform.platform(), "distro": platform.freedesktop_os_release(),
              "requested_sha": sha, "uncommitted_changes_included": False, "steps": []}
    code = 1
    try:
        parent.mkdir(exist_ok=True)
        if subprocess.check_output(("stat", "-f", "-c", "%T", parent), text=True).strip() != "ext2/ext3":
            raise OSError(f"WSL checkout directory must be on ext4: {parent}")
        with tempfile.TemporaryDirectory(prefix="arkhub-linux-check-", dir=parent) as fresh:
            work = Path(fresh)
            checkout = work / "checkout"
            setup = (("git", "init", "-q", str(checkout)),
                     ("git", "-C", str(checkout), "fetch", "--depth=1", str(wslpath(source)), sha),
                     ("git", "-C", str(checkout), "checkout", "--detach", "FETCH_HEAD"))
            env = dict(os.environ)
            for override in ("ARK_HUB_DATA_ROOT", "RUSTUP_TOOLCHAIN", "CARGO_BUILD_TARGET"):
                env.pop(override, None)
            for index, command in enumerate(setup, 1):
                step = run_step("setup", command, work, env, logs / f"setup-{index}.log", 300)
                report["steps"].append(step)
                if step["exit_code"]:
                    code = step["exit_code"]
                    return code
            environment = {"CARGO_BUILD_JOBS": "4", "ARK_HUB_TEST_RUN": "1",
                           "CARGO_HOME": env.get("CARGO_HOME", str(home / ".cargo")),
                           "RUSTUP_HOME": env.get("RUSTUP_HOME", str(home / ".rustup")),
                           "CARGO_TARGET_DIR": str(checkout / "target/current")}
            for variable in ("HOME", "XDG_CACHE_HOME", "XDG_CONFIG_HOME", "XDG_DATA_HOME",
                             "XDG_STATE_HOME", "XDG_RUNTIME_DIR", "TMPDIR"):
                directory = work / variable.lower()
                directory.mkdir(mode=0o700)
                environment[variable] = str(directory)
            env.update(environment)
            # WSL normally appends Windows folders to PATH. Keep cmd.exe and other Windows
            # helpers out of the test processes so they can't escape the Linux scratch folders.
            env["PATH"] = os.pathsep.join((str(Path(env["CARGO_HOME"]) / "bin"), "/usr/local/bin", os.defpath))
            report.update(snapshot(checkout, env), environment=environment,
                          gcc=probe(("gcc", "--version"), checkout, env))
            if report["git_sha"] != sha or report["dirty"]:
                raise OSError("WSL checkout does not match the requested clean commit")
            code = 0
            for index, command in enumerate(LINUX_CHECK_STEPS, 1):
                step = run_step("linux-check", command, checkout, env, logs / f"cargo-{index}.log", 1800)
                report["steps"].append(step)
                status = step["exit_code"]
                code = code or (128 - status if status < 0 else status)
                if step["interrupted"]:
                    code = 130
                    break
    except (OSError, subprocess.CalledProcessError, KeyboardInterrupt) as error:
        code = 130 if isinstance(error, KeyboardInterrupt) else 1
        report["error"] = str(error) or "Interrupted"
        print(report["error"], flush=True)
    finally:
        report["exit_code"] = code
        (logs / "linux.json").write_text(json.dumps(report, indent=2) + "\n", encoding="utf-8", newline="\n")
    return code


def run(name, root, evidence, lock, table=LANES):
    started = now()
    folder = evidence_folder(evidence, f"{started:%Y%m%d-%H%M}-{name}")
    print(f"Evidence saved in {folder}", flush=True)
    lane = table[name]
    environment = {"CARGO_BUILD_JOBS": "4"}
    env = {**os.environ, **environment}
    report = {"lane": name, "started_at": started.isoformat(), "platform": platform.platform(),
              "environment": environment, "steps": []}
    guard = heavy_lock(lock, name, report["started_at"]) if lane.heavy else nullcontext()
    scratch = scratch_environment() if lane.isolated else nullcontext({})
    code = 1
    try:
        with guard:
            report.update(snapshot(root, env))
            with scratch as isolated:
                if lane.isolated:
                    # A helper a test starts without its own data root refuses to run.
                    # VsDevCmd.bat otherwise starts a telemetry process that writes into LOCALAPPDATA.
                    isolated = {**isolated, "ARK_HUB_TEST_RUN": "1",
                                "VSCMD_SKIP_SENDTELEMETRY": "1", "DOTNET_CLI_TELEMETRY_OPTOUT": "1"}
                    env.pop("ARK_HUB_DATA_ROOT", None)
                environment.update(isolated)
                env.update(isolated)
                if lane.isolated:
                    seed_canaries(env)
                    before = canary_digest(env)
                code = 0
                steps = steps_for(name, table)
                if name == "linux-check":
                    report["uncommitted_changes_included"] = False
                    steps = ((name, linux_check_command(root, report["git_sha"], folder)),)
                for index, (step_lane, command) in enumerate(steps, 1):
                    log = folder / f"{index:02d}-{step_lane}.log"
                    step = run_step(step_lane, command, root, env, log, table[step_lane].timeout)
                    report["steps"].append(step)
                    status = step["exit_code"]
                    code = code or (128 - status if status < 0 else status)
                    if step["interrupted"]:
                        code = 130
                        break
                if lane.isolated:
                    after = canary_digest(env)
                    changed = sorted(key for key in before.keys() | after.keys() if before.get(key) != after.get(key))
                    report["canary_changes"] = changed
                    if changed:
                        print("Changed in the stand-in APPDATA/LOCALAPPDATA:\n" + "\n".join(changed), flush=True)
                        code = code or 1
    except (OSError, subprocess.CalledProcessError, KeyboardInterrupt) as error:
        code = 130 if isinstance(error, KeyboardInterrupt) else 1
        report["error"] = str(error) or "Interrupted"
        print(report["error"], flush=True)
    finally:
        if "toolchain" not in report:
            report.update(snapshot(root, env))
        report.update(exit_code=code, ended_at=now().isoformat())
        (folder / "run.json").write_text(json.dumps(report, indent=2) + "\n", encoding="utf-8", newline="\n")
    return code


def shared_folder(root):
    # Worktrees can live anywhere (T3 puts them under ~/.t3), so find wt/linux beside the main checkout.
    try:
        return git_common_dir(root).parent.parent / "wt" / "linux"
    except (OSError, subprocess.CalledProcessError):
        return root.parent / "linux"


def main():
    if len(sys.argv) == 5 and sys.argv[1] == "--wsl-linux-check":
        return wsl_linux_check(*sys.argv[2:])
    root = Path(__file__).resolve().parents[1]
    shared = shared_folder(root)
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("lane", choices=LANES)
    parser.add_argument("--evidence", type=Path, default=shared / "evidence")
    args = parser.parse_args()
    lock = Path(os.environ.get("ARKHUB_LANES_HEAVY_LOCK", shared / "heavy.lock"))
    sys.stdout.reconfigure(errors="backslashreplace", newline="\n")
    try:
        return run(args.lane, root, args.evidence, lock)
    except OSError as error:
        print(error, file=sys.stderr)
        return 1


if __name__ == "__main__":
    sys.exit(main())
