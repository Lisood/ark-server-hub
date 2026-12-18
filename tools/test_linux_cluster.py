"""Client-free ASA cluster and BattlEye server probe using the dedicated-server depot.

Run with Python 3.11+ and a validated Steam app 2430930 installation. Uses disposable containers,
an outbound bridge, no published ports, independent saves and shared Linux storage.
Successful storage checks do not represent an in-game survivor transfer.
"""
import argparse
import json
import os
from pathlib import Path
import re
import secrets
import shutil
import tempfile
import time
from contextlib import ExitStack

from test_linux_server import RUNNER, RUST, SERVER, WIN64, cargo_checks, docker, mount, stage_battleye, stage_binaries


MAPS = ("TheIsland_WP", "ScorchedEarth_WP")
BIN = f"{SERVER}/{WIN64.as_posix()}"
CLUSTER = f"{BIN}/cluster-shared"
LOG = f"{SERVER}/ShooterGame/Saved/Logs/ShooterGame.log"
RUST_ARM64 = "rust@sha256:e18a79fc84dfcfc3ab5ba72290398a644c135c97eaa881447fddc354ee4701a3"


def probe(container, code, *args, user=None):
    options = ["--user", user] if user else []
    return docker("exec", *options, container, "python3", "-c", code, *args)


def inspect_server(container, map_name, cluster_id):
    # Inspect the real mapped DLL and process arguments without disclosing passwords.
    result = json.loads(probe(container, """
import json, sys
from pathlib import Path
logfile, level, cluster = sys.argv[1:]
lines = Path(logfile).read_text(encoding='utf-8-sig', errors='replace').splitlines() if Path(logfile).exists() else []
evidence = [s[:350] for s in lines if 'battleye' in s.lower() and 'command' not in s.lower() and 'password' not in s.lower()]
mutex = any(('asaclustermutex_'+cluster.lower()) in s.lower() and 'succeeded' in s.lower() for s in lines)
for proc in Path('/proc').glob('[0-9]*'):
    try:
        args = (proc/'cmdline').read_bytes().lower()
        comm = (proc/'comm').read_text().lower()
    except (OSError, PermissionError):
        continue
    argv=args.split(bytes([0]))
    if not (comm.startswith('arkascendedserv') or (argv and argv[0].endswith(b'arkascendedserver.exe'))) or level.lower().encode() not in args:
        continue
    try:
        mapped = (proc/'maps').read_text(errors='replace').lower()
    except OSError:
        mapped = ''
    print(json.dumps(dict(process=True, cluster_id=('-clusterid='+cluster).lower().encode() in args,
        cluster_dir=b'-clusterdirOverride=cluster-shared'.lower() in args,
        be_disabled=b'-nobattleye' in args, be_dll='beserver_x64.dll' in mapped, be_log=evidence, cluster_mutex=mutex)))
    break
else:
    print(json.dumps(dict(process=False, be_dll=False, be_log=evidence, cluster_mutex=mutex)))
""", LOG, map_name, cluster_id, user="steam"))
    if not result["process"]:
        # Wine can replace the original Linux argv. Cross-check the runner's exact
        # launch record with the mutex named by the game itself and live RCON.
        stdout = docker("logs", container)
        launch = next((s.lower() for s in stdout.splitlines() if "lancement : arkascendedserver.exe " in s.lower()), "")
        result.update(cluster_id=f"-clusterid={cluster_id}" in launch, cluster_dir="-clusterdirOverride=cluster-shared".lower() in launch,
                      be_disabled="-nobattleye" in launch)
    return result


def ready(container, seconds):
    deadline = time.monotonic() + seconds
    while time.monotonic() < deadline:
        if docker("inspect", "-f", "{{.State.Running}}", container) != "true":
            raise RuntimeError("dedicated server exited before RCON readiness")
        value = probe(container, """
import socket
from pathlib import Path
if Path('""" + SERVER + """/ShooterGame/Saved/Logs/crashcallstack.txt').is_file():
    print('crash')
else:
    with socket.socket() as s:
        s.settimeout(1)
        print('ready' if s.connect_ex(('127.0.0.1',27020)) == 0 else 'waiting')
""")
        if value == "crash":
            raise RuntimeError("dedicated server wrote a crash stack during startup")
        if value == "ready":
            return
        time.sleep(4)
    raise TimeoutError("timed out waiting for the fixture RCON port")


def check_storage(servers, cluster_id):
    # Only create synthetic files under our own disposable cluster volume. Use the
    # same unprivileged Unix account as the game, in each server's mount namespace.
    for sender, receiver in (servers, servers[::-1]):
        token = secrets.token_hex(32)
        name = f"{CLUSTER}/clusters/{cluster_id}/hub-probe-{token[:8]}"
        probe(sender, "import sys; from pathlib import Path; p=Path(sys.argv[1]); "
              "p.parent.mkdir(parents=True, exist_ok=True); p.write_text(sys.argv[2])", name, token, user="steam")
        received = probe(receiver, "import sys; from pathlib import Path; p=Path(sys.argv[1]); "
                         "print(p.read_text()); p.unlink()", name, user="steam")
        if received != token:
            raise RuntimeError("cluster storage content differed between servers")


def be_admin_probe(container, password):
    path = "/tmp/hub-be-rcon.py"
    docker("cp", str(Path(__file__).with_name("test_battleye_rcon.py")), container + ":" + path)
    try:
        reply = docker("exec", "-e", "HUB_BE_RCON_PASSWORD", container, "python3", path, "--port", "27991",
                       env=dict(os.environ, HUB_BE_RCON_PASSWORD=password), timeout=25)
    except RuntimeError as error:
        return {"authenticated": False, "detail": str(error)}
    return {"authenticated": True, "detail": reply}


def verify_world_save(container, map_name, exe, env):
    read_save = """
from pathlib import Path
import json,sys
root,level=sys.argv[1:]
files = list(Path(root).rglob(level+'.ark'))
print(json.dumps([(p.name,p.stat().st_size,p.stat().st_mtime_ns) for p in files]))
"""
    root = SERVER + "/ShooterGame/Saved/SavedArks"
    before = json.loads(probe(container, read_save, root, map_name))
    cargo_checks("container:" + container, exe, dict(env, HUB_DISPOSABLE_CLUSTER="1"),
                 ["--ignored", "--exact", "saves_disposable_cluster_world"])
    deadline = time.monotonic() + 60
    previous = before
    while time.monotonic() < deadline:
        after = json.loads(probe(container, read_save, root, map_name))
        # Two equal looks in a row: the first changed one can catch the file half written.
        if after != before and after == previous and len(after) == 1 and after[0][1] > 0:
            print(f"SaveWorld verified: {map_name} wrote {after[0][1]} bytes", flush=True)
            return
        previous = after
        time.sleep(2)
    raise RuntimeError(f"SaveWorld produced no changed, nonempty {map_name} world")


def run(install, timeout, battleye, arm_roster, require_be_admin):
    exe = install / WIN64 / "ArkAscendedServer.exe"
    manifest = install / "steamapps/appmanifest_2430930.acf"
    be = install / WIN64 / "BattlEye"
    if not (manifest.is_file() and exe.is_file() and (be / "BEServer_x64.dll").is_file()):
        raise ValueError("expected Steam 2430930 dedicated-server files with BattlEye")
    build = re.search(r'"buildid"\s+"(\d+)"', manifest.read_text())
    cluster_id = "hubtest" + secrets.token_hex(6)
    env = dict(os.environ, ASA_ADMIN_PASSWORD=secrets.token_hex(20), ASA_SERVER_PASSWORD=secrets.token_hex(20))
    env.update(HUB_TEST_RCON_PASSWORD=env["ASA_ADMIN_PASSWORD"], HUB_TEST_RCON_ADDR="127.0.0.1:27020")
    be_password = secrets.token_hex(12)
    print(f"Testing server build {build[1] if build else 'unknown'} with {RUNNER}", flush=True)
    with ExitStack() as cleanup:
        stage = Path(cleanup.enter_context(tempfile.TemporaryDirectory(prefix="hub-asa-cluster-")))
        stage_binaries(install, stage, "proton")
        stage_battleye(install, stage)
        with (stage / WIN64 / "BattlEye/BEServer_x64.cfg").open("a", encoding="ascii") as config:
            config.write(f"\nRConPort 27991\nRConIP 127.0.0.1\nRConPassword {be_password}\n")
        ini = stage / "ShooterGame/Saved/Config/WindowsServer/GameUserSettings.ini"
        ini.parent.mkdir(parents=True, exist_ok=True)
        ini.write_text("[ServerSettings]\nRCONEnabled=True\nRCONPort=27020\n"
                       + "ServerAdminPassword=" + env["ASA_ADMIN_PASSWORD"] + "\n")
        for filename in ("steamclient.dll", "steamclient64.dll", "steamwebrtc.dll", "steamwebrtc64.dll",
                         "tier0_s.dll", "tier0_s64.dll", "vstdlib_s.dll", "vstdlib_s64.dll"):
            if (install / filename).is_file():
                shutil.copyfile(install / filename, stage / filename)
        for suffix in ("paks", "cluster"):
            volume = cluster_id + "-" + suffix
            docker("volume", "create", volume)
            cleanup.callback(docker, "volume", "rm", volume)
        paks = "ShooterGame/Content/Paks"
        docker("run", "--rm", "--network", "none", *mount(install / paks, "/source"),
               "-v", cluster_id + "-paks:/paks", "--entrypoint", "cp", RUST,
               "-R", "/source/.", "/paks", timeout=1200)
        servers = []
        results = []
        for map_name in MAPS:
            container = docker("create", "--network", "bridge", "-v", f"{cluster_id}-paks:{SERVER}/{paks}:ro",
                               "-v", f"{cluster_id}-cluster:{CLUSTER}", "-e", "UPDATE_ON_START=false",
                               "-e", f"map={map_name}", "-e", "MAX_PLAYERS=2", "-e", f"SessionName={cluster_id}-{map_name}",
                               "-e", "RCONPort=27020", "-e", "GAME_PORT=7777", "-e", f"NoBattlEye={not battleye}",
                               "-e", f"CLUSTER_ID={cluster_id}", "-e",
                               f"EXTRA_PARAMS=-clusterid={cluster_id} -unattended -stdout -FullStdOutLogOutput",
                               "-e", "ASA_ADMIN_PASSWORD", "-e", "ASA_SERVER_PASSWORD", RUNNER, env=env)
            cleanup.callback(docker, "rm", "-f", "-v", container)
            docker("cp", str(stage) + "/.", f"{container}:{SERVER}", timeout=500)
            print(f"Starting {map_name} ({container[:12]})", flush=True)
            docker("start", container)
            evidence = {}  # never the previous map's
            try:
                ready(container, timeout)
                cargo_checks("container:" + container, exe, env, ["--ignored", "--exact", "reads_empty_roster_from_live_asa"])
            except Exception:
                log = docker("logs", "--tail", "60", container)
                for value in (env["ASA_ADMIN_PASSWORD"], env["ASA_SERVER_PASSWORD"], be_password):
                    log = log.replace(value, "[redacted]")
                print(log, flush=True)
                crash = SERVER + "/ShooterGame/Saved/Logs/crashcallstack.txt"
                if docker("inspect", "-f", "{{.State.Running}}", container) == "true":
                    print(probe(container, "from pathlib import Path; import sys; p=Path(sys.argv[1]); "
                                "print(p.read_text(errors='replace')[:1600] if p.exists() else '')", crash), flush=True)
                    diag = probe(container, "from pathlib import Path; import sys; p=Path(sys.argv[1]); "
                                 "print(Path('/sys/fs/cgroup/memory.events').read_text()); "
                                 "print('\\n'.join(p.read_text(encoding='utf-8-sig',errors='replace').splitlines()[-20:]) "
                                 "if p.exists() else '')", LOG)
                    for value in (env["ASA_ADMIN_PASSWORD"], env["ASA_SERVER_PASSWORD"], be_password):
                        diag = diag.replace(value, "[redacted]")
                    print(diag, flush=True)
                raise
            finally:
                if docker("inspect", "-f", "{{.State.Running}}", container) == "true":
                    evidence = inspect_server(container, map_name, cluster_id)
                    print(f"{map_name}: {json.dumps(evidence)}", flush=True)
            if not all(evidence.get(key) for key in ("cluster_mutex", "cluster_id", "cluster_dir")) or evidence["be_disabled"] == battleye:
                raise RuntimeError("active server launch arguments did not match the cluster and BattlEye test")
            if battleye:
                evidence["be_admin"] = be_admin_probe(container, be_password)
                print(f"{map_name} BattlEye administration: {json.dumps(evidence['be_admin'])}", flush=True)
            servers.append(container)
            results.append(evidence)
        check_storage(servers, cluster_id)
        if arm_roster:
            cargo_checks("container:" + servers[0], exe, env, ["--ignored", "--exact", "reads_empty_roster_from_live_asa"],
                         image=RUST_ARM64, platform="linux/arm64")
            print("PASS: the Linux ARM64 Hub RCON code authenticated and read the live roster twice.", flush=True)
        for container, map_name in zip(servers, MAPS):
            cargo_checks("container:" + container, exe, env, ["--ignored", "--exact", "reads_empty_roster_from_live_asa"])
            verify_world_save(container, map_name, exe, env)
        print("PASS: two live maps, matching cluster flags, and bidirectional shared storage as the server user.", flush=True)
        if not battleye:
            return
        if not all(any("battleye successfully started" in s.lower() for s in item["be_log"])
                   for item in results):
            raise RuntimeError("BattlEye server initialization was not confirmed on both maps; see per-map evidence")
        print("PASS: ASA reported successful BattlEye server initialization on both maps.", flush=True)
        if require_be_admin and not all(item["be_admin"]["authenticated"] for item in results):
            raise RuntimeError("BattlEye administration on both maps was required and did not pass")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("install", type=Path)
    parser.add_argument("--timeout", type=int, default=300)
    parser.add_argument("--cluster-only", action="store_true", help="qualify storage with BattlEye disabled")
    parser.add_argument("--arm-roster", action="store_true", help="add a live roster check using a Linux ARM64 client")
    parser.add_argument("--require-be-admin", action="store_true", help="fail if either BattlEye UDP roster query fails")
    args = parser.parse_args()
    if args.require_be_admin and args.cluster_only:
        parser.error("--require-be-admin needs BattlEye enabled")
    run(args.install.resolve(), args.timeout, not args.cluster_only, args.arm_roster, args.require_be_admin)
