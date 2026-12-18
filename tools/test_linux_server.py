"""Exercise a disposable Windows ASA dedicated server from a Linux Hub RCON client.

Usage: python tools/test_linux_server.py <dedicated-server-install>
Requires Python 3.11+ and a Linux Docker engine. The source install stays read-only. The default
Proton fixture has no external network. --allow-outbound enables its Steam/EOS
connection without publishing host ports. On Windows, --runtime windows starts a
native password-protected copy bound to loopback for the Docker Desktop client.
"""
import argparse
import os
from pathlib import Path
import re
import secrets
import shutil
import socket
import subprocess
import tempfile
import time
from measure_asa_linux import summarize


APP = Path(__file__).resolve().parents[1]
RUNNER = "ludix0/asa@sha256:bae5366da3b00b1db1cda1e7206a4fee64f2cae340fe924cafc6976bf1f6aff1"
RUST = "rust@sha256:31ee7fc65186be7e0e0ccb3f2ca305f14e4739e7642a1ae65753aa5d7b874523"
SERVER = "/home/steam/asa_server"
WIN64 = Path("ShooterGame/Binaries/Win64")
RUNTIME_DIRS = ("Engine/Binaries", "Engine/Config", "Engine/Content", "Engine/Plugins", "Engine/Programs",
                "ShooterGame/Content/Splash", "ShooterGame/Plugins/AWSSDK",
                "ShooterGame/Plugins/DiscordPartnerSDK", "ShooterGame/Plugins/sentry")


def docker(*args, env=None, timeout=120):
    # Stopping the CLI at its deadline leaves the container running, so a one-shot run gets a name to remove.
    name = "hub-check-" + secrets.token_hex(6) if args[0] == "run" else None
    if name:
        args = ("run", "--name", name, *args[1:])
    try:
        result = subprocess.run(["docker", *args], capture_output=True, text=True,
                                errors="replace", env=env, timeout=timeout)
    except BaseException:
        if name:
            subprocess.run(["docker", "rm", "-f", "-v", name], capture_output=True, timeout=60)
        raise
    if result.returncode:
        raise RuntimeError((result.stdout + "\n" + result.stderr).strip())
    return result.stdout.strip()


def mount(source, dest):
    return ["--mount", f"type=bind,src={source},dst={dest},readonly"]


def cargo_checks(network, exe, env, args, *, image=RUST, platform=None):
    mounts = []
    for directory in ("assets", "src", "tools"):
        mounts.extend(mount(APP / directory, f"/work/{directory}"))
    if env.get("HUB_DISPOSABLE_CLUSTER") == "1":
        mounts.extend(["-e", "HUB_DISPOSABLE_CLUSTER=1"])
    architecture = ["--platform", platform] if platform else []
    output = docker("run", "--rm", *architecture, "--network", network, *mounts,
                 *mount(exe, "/fixture/ArkAscendedServer.exe"),
                 "-e", "HUB_SERVER_EXE=/fixture/ArkAscendedServer.exe",
                 "-e", "HUB_TEST_RCON_PASSWORD", "-e", "HUB_TEST_RCON_ADDR",
                 image, "cargo", "test", "--offline", "--locked", "--manifest-path",
                 "/work/tools/asa-compat/Cargo.toml", "--target-dir", "/tmp/target",
                 "--quiet", "--", *args, env=env, timeout=420)  # the live test's own 180s wait, its two commands and a build
    print(output, flush=True)
    if not re.search(rf"test result: ok\. {'1' if '--exact' in args else '[1-9][0-9]*'} passed;", output):
        raise RuntimeError("Cargo did not run the requested tests")


def stage_binaries(install, stage, runtime):
    # Copy only the dedicated-server runtime. Production saves, INIs, API plugins
    # and machine credentials never enter the container.
    destination = stage / WIN64
    destination.mkdir(parents=True)
    for name in ("ArkAscendedServer.exe", "steam_appid.txt"):
        shutil.copyfile(install / WIN64 / name, destination / name)
    manifest = install / "Manifest_NonUFSFiles_Win64.txt"
    for line in manifest.read_text(encoding="utf-8-sig").splitlines():
        relative = Path(line.split("\t", 1)[0])
        if WIN64 not in relative.parents or ".." in relative.parts or relative.suffix.lower() != ".dll":
            continue
        inside_win64 = relative.relative_to(WIN64)
        if len(inside_win64.parts) > 1 and inside_win64.parts[0] not in ("D3D12", "DML", "Lib", "RedpointEOS"):
            continue
        # The runner removes this local Steamworks DLL after a fresh install.
        if runtime == "proton" and relative == WIN64 / "steamclient64.dll":
            continue
        if (install / relative).is_file():
            (stage / relative).parent.mkdir(parents=True, exist_ok=True)
            shutil.copyfile(install / relative, stage / relative)
    for relative in RUNTIME_DIRS:
        if (install / relative).is_dir():
            shutil.copytree(install / relative, stage / relative)


def stage_battleye(install, stage):
    # The operator's own BattlEye RCON password, ban list and logs stay out of the fixture.
    destination = stage / WIN64 / "BattlEye"
    shutil.copytree(install / WIN64 / "BattlEye", destination, ignore=shutil.ignore_patterns("*_active_*", "*.txt", "*.log"))
    for config in destination.glob("*.cfg"):
        lines = config.read_text(encoding="utf-8-sig", errors="replace").splitlines()
        config.write_text("".join(s + "\n" for s in lines if not s.strip().lower().startswith("rcon")), encoding="utf-8")


def windows_test(install, stage, env, timeout):
    if os.name != "nt":
        raise RuntimeError("--runtime windows requires a Windows host with Docker Desktop")
    paks = Path("ShooterGame/Content/Paks")
    shutil.copytree(install / paks, stage / paks)
    # Docker Desktop forwards host.docker.internal to the Windows loopback listener.
    with socket.socket() as tcp, socket.socket(type=socket.SOCK_DGRAM) as udp:
        tcp.bind(("127.0.0.1", 0))
        udp.bind(("127.0.0.1", 0))
        port = tcp.getsockname()[1]
        game_port = udp.getsockname()[1]
    env["HUB_TEST_RCON_ADDR"] = f"host.docker.internal:{port}"
    ini = stage / "ShooterGame/Saved/Config/WindowsServer/GameUserSettings.ini"
    ini.write_text(ini.read_text().replace("RCONPort=27020", f"RCONPort={port}"))
    exe = stage / WIN64 / "ArkAscendedServer.exe"
    map_args = (f"TheIsland_WP?listen?SessionName=HubCompatibilityTest?Port={game_port}"
                f"?RCONEnabled=True?RCONPort={port}")
    # Both passwords are in the INI, as the Hub writes them, so other local users can't read them in the process list.
    command = [str(exe), map_args, "-MultiHome=127.0.0.1", "-NoBattlEye", "-WinLiveMaxPlayers=2"]
    with subprocess.Popen(command, cwd=exe.parent, creationflags=subprocess.CREATE_NO_WINDOW,
                          stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL) as server:
        try:
            deadline = time.monotonic() + timeout
            while time.monotonic() < deadline:
                if server.poll() is not None:
                    raise RuntimeError(f"Windows dedicated server exited with status {server.returncode}")
                try:
                    with socket.create_connection(("127.0.0.1", port), timeout=1):
                        break
                except OSError:
                    time.sleep(3)
            else:
                raise RuntimeError("Windows dedicated server did not open RCON before the deadline")
            cargo_checks("bridge", exe, env, ["--ignored", "--exact", "reads_empty_roster_from_live_asa"])
        finally:
            server.terminate()


def run(install, timeout, runtime, allow_outbound, metrics_csv, idle_seconds):
    exe = install / WIN64 / "ArkAscendedServer.exe"
    manifest = install / "steamapps/appmanifest_2430930.acf"
    paks = install / "ShooterGame/Content/Paks"
    if not (manifest.is_file() and exe.is_file() and paks.is_dir()):
        raise ValueError("Expected the installed Steam 2430930 dedicated server")
    env = dict(os.environ, ASA_ADMIN_PASSWORD=secrets.token_hex(16),
               ASA_SERVER_PASSWORD=secrets.token_hex(16))
    env["HUB_TEST_RCON_PASSWORD"] = env["ASA_ADMIN_PASSWORD"]
    env["HUB_TEST_RCON_ADDR"] = "127.0.0.1:27020"
    cargo_checks("none", exe, env, [])
    cargo_checks("none", exe, env, ["--ignored", "--exact",
                 "arkversion::tests::reads_a_real_server_program", "--nocapture"])
    with tempfile.TemporaryDirectory(prefix="hub-asa-runtime-") as folder:
        stage = Path(folder)
        stage_binaries(install, stage, runtime)
        ini = stage / "ShooterGame/Saved/Config/WindowsServer/GameUserSettings.ini"
        ini.parent.mkdir(parents=True)
        ini.write_text("[ServerSettings]\nRCONEnabled=True\nRCONPort=27020\n"
                       + "ServerAdminPassword=" + env["ASA_ADMIN_PASSWORD"] + "\n"
                       + "ServerPassword=" + env["ASA_SERVER_PASSWORD"] + "\n")
        if runtime == "windows":
            return windows_test(install, stage, env, timeout)
        # Unreal rejected the pak index when Wine read it through Docker Desktop's
        # NTFS bind mount. Run against a disposable native Linux volume.
        target_paks = SERVER + "/ShooterGame/Content/Paks"
        for name in ("steamclient.dll", "steamclient64.dll", "steamwebrtc.dll", "steamwebrtc64.dll",
                     "tier0_s.dll", "tier0_s64.dll", "vstdlib_s.dll", "vstdlib_s64.dll"):
            if (install / name).is_file():
                shutil.copyfile(install / name, stage / name)
        network = "bridge" if allow_outbound else "none"
        container = docker("create", "--network", network, "--volume", target_paks, "-e", "UPDATE_ON_START=false",
                           "-e", "map=TheIsland_WP", "-e", "GAME_PORT=7777", "-e", "RCONPort=27020",
                           "-e", "MAX_PLAYERS=2", "-e", "SessionName=HubCompatibilityTest",
                           "-e", "NoBattlEye=True", "-e", "EXTRA_PARAMS=-unattended -stdout -FullStdOutLogOutput",
                           "-e", "ASA_ADMIN_PASSWORD",
                           "-e", "ASA_SERVER_PASSWORD", RUNNER, env=env)
        sampler = None
        try:
            docker("cp", str(stage) + "/.", f"{container}:{SERVER}", timeout=500)
            if metrics_csv:
                docker("cp", str(APP / "tools/measure_asa_linux.py"), container + ":/tmp/measure_asa_linux.py")
            print("Staging dedicated-server paks on a Linux filesystem", flush=True)
            docker("run", "--rm", "--network", "none", "--volumes-from", container,
                   *mount(paks, "/source"), "--entrypoint", "cp", RUST, "-R", "/source/.",
                   target_paks, timeout=1200)
            docker("start", container)
            if metrics_csv:
                with metrics_csv.open("x", newline="") as output:
                    sampler = subprocess.Popen(["docker", "exec", container, "python3", "/tmp/measure_asa_linux.py",
                                                "--idle-seconds", str(idle_seconds)], stdout=output)
            print(f"Started ASA container {container[:12]} on {network} with no published ports", flush=True)
            deadline = time.monotonic() + timeout
            while time.monotonic() < deadline:
                if docker("inspect", "-f", "{{.State.Running}}", container) != "true":
                    raise RuntimeError("dedicated server container exited")
                crash = docker("exec", container, "python3", "-c",
                               "from pathlib import Path; p = Path('" + SERVER +
                               "/ShooterGame/Saved/Logs/crashcallstack.txt'); "
                               "print(p.read_text(encoding='utf-8-sig', errors='replace')[:600] if p.exists() else '')")
                if crash:
                    raise RuntimeError("ASA crashed during startup\n" + crash)
                try:
                    docker("exec", container, "python3", "-c", "import socket; "
                           "socket.create_connection(('127.0.0.1',27020),1).close()")
                    break
                except RuntimeError:
                    time.sleep(4)
            else:
                raise RuntimeError("timed out waiting for the dedicated server's RCON port")
            cargo_checks("container:" + container, exe, env,
                         ["--ignored", "--exact", "reads_empty_roster_from_live_asa"])
            if sampler is not None:
                docker("exec", container, "touch", "/tmp/hub-rcon-ready")
                print(f"Measuring the empty server for {idle_seconds}s", flush=True)
                if sampler.wait(timeout=idle_seconds + 30):
                    raise RuntimeError("Linux cgroup sampler failed")
                cargo_checks("container:" + container, exe, env,
                             ["--ignored", "--exact", "reads_empty_roster_from_live_asa"])
                summarize(metrics_csv)
        except Exception:
            log = subprocess.run(["docker", "logs", "--tail", "35", container],
                                 stdout=subprocess.PIPE, stderr=subprocess.STDOUT,
                                 text=True, errors="replace", timeout=20).stdout
            for key in ("ASA_ADMIN_PASSWORD", "ASA_SERVER_PASSWORD"):
                log = log.replace(env[key], "[redacted]")
            print(log, flush=True)
            raise
        finally:
            docker("rm", "-f", "-v", container)
            if sampler is not None:
                sampler.wait(timeout=15)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("install", type=Path)
    parser.add_argument("--timeout", type=int, default=300, help="server startup deadline in seconds")
    parser.add_argument("--runtime", choices=("proton", "windows"), default="proton")
    parser.add_argument("--allow-outbound", action="store_true", help="allow Steam/EOS access for Proton")
    parser.add_argument("--metrics-csv", type=Path, help="write new CSV of Proton CPU and memory samples")
    parser.add_argument("--idle-seconds", type=int, default=300, help="sampling time after successful RCON")
    arguments = parser.parse_args()
    if arguments.metrics_csv and (arguments.runtime != "proton" or arguments.idle_seconds < 4 or
                                  arguments.metrics_csv.exists() or not arguments.metrics_csv.parent.is_dir()):
        parser.error("--metrics-csv requires Proton, at least four idle seconds and a new file in an existing directory")
    run(arguments.install.resolve(), arguments.timeout, arguments.runtime, arguments.allow_outbound,
        arguments.metrics_csv, arguments.idle_seconds)
