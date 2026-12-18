"""Disposable ASA dedicated-server/Proton probe. All output stays in this directory."""
import hashlib
import argparse
import os
from pathlib import Path
import secrets
import shutil
import sys
import tempfile
import time
import zipfile

OUT = Path(__file__).resolve().parent
APP = OUT.parents[2]
sys.path.insert(0, str(APP / "tools"))
from test_linux_server import RUNNER, RUST, SERVER, WIN64, docker, mount, stage_binaries

INSTALL = OUT.parent / "validated-server"
ZIP = OUT / "AsaApi_2.11.zip"
DIGEST = "64f5f1165ef73f3439bba3794e77e379489167cc385c0ac5c4717ca60ad3e88a"


def run(battleye):
    assert (INSTALL / "steamapps/appmanifest_2430930.acf").is_file()
    if hashlib.sha256(ZIP.read_bytes()).hexdigest() != DIGEST:
        raise RuntimeError("release hash mismatch")
    env = dict(os.environ, ASA_ADMIN_PASSWORD=secrets.token_hex(16), ASA_SERVER_PASSWORD=secrets.token_hex(16))
    result_dir = OUT / "battleye" if battleye else OUT
    result_dir.mkdir(exist_ok=True)
    ready = result_dir / "start-authorized"
    if battleye and ready.exists():
        raise RuntimeError("A fresh game-lane signal is required")
    with tempfile.TemporaryDirectory(dir=OUT) as tmp:
        tmp = Path(tmp)
        stage = tmp / "stage"
        stage_binaries(INSTALL, stage, "proton")
        if battleye:
            shutil.copytree(INSTALL / WIN64 / "BattlEye", stage / WIN64 / "BattlEye")
        for dll in ("steamclient.dll", "steamclient64.dll", "steamwebrtc.dll", "steamwebrtc64.dll",
                    "tier0_s.dll", "tier0_s64.dll", "vstdlib_s.dll", "vstdlib_s64.dll"):
            if (INSTALL / dll).is_file():
                shutil.copyfile(INSTALL / dll, stage / dll)
        with zipfile.ZipFile(ZIP) as release:
            for entry in release.infolist():
                if entry.is_dir() or entry.filename.lower().endswith((".pdb", ".lib")):
                    continue
                release.extract(entry, stage / WIN64)
        ini = stage / "ShooterGame/Saved/Config/WindowsServer/GameUserSettings.ini"
        ini.parent.mkdir(parents=True)
        ini.write_text("[ServerSettings]\nRCONEnabled=True\nRCONPort=27020\nServerAdminPassword="
                       + env["ASA_ADMIN_PASSWORD"] + "\n")
        # Keep the pinned image's display, prefix, Proton setup and launch processing.
        # Select the official loader for this one disposable container.
        runner = docker("run", "--rm", "--network", "none", "--entrypoint", "cat", RUNNER,
                        "/home/steam/start_server.sh")
        launch = 'run ArkAscendedServer.exe ${ASA_START_PARAMS}'
        if runner.count(launch) != 1:
            raise RuntimeError("fixture runner changed")
        (tmp / "runner.sh").write_text(runner.replace(launch, 'run AsaApiLoader.exe ${ASA_START_PARAMS}')+"\n",
                                       encoding="utf-8", newline="\n")
        paks = SERVER + "/ShooterGame/Content/Paks"
        container = docker("create", "--network", "bridge", "--volume", paks, "--entrypoint", "/bin/bash",
                           "-e", "UPDATE_ON_START=false", "-e", "NoBattlEye=" + ("False" if battleye else "True"), "-e", "TURKEY_TRIAL=False",
                           "-e", "GAME_PORT=7777", "-e", "RCONPort=27020",
                           "-e", "MAX_PLAYERS=2", "-e", "SessionName=HubPluginProbe", "-e", "map=TheIsland_WP",
                           "-e", "EXTRA_PARAMS=-unattended -stdout -FullStdOutLogOutput",
                           "-e", "ASA_ADMIN_PASSWORD", "-e", "ASA_SERVER_PASSWORD", RUNNER, "/tmp/runner.sh", env=env)
        try:
            docker("cp", str(tmp / "runner.sh"), container + ":/tmp/runner.sh")
            docker("cp", str(OUT / "plugin_probe.py"), container + ":/tmp/plugin_probe.py")
            if battleye:
                docker("cp", str(OUT / "be_observe.py"), container + ":/tmp/be_observe.py")
            docker("cp", str(stage) + "/.", container + ":" + SERVER, timeout=300)
            print("Staging validated game-server PAKs on native Linux volume", flush=True)
            docker("run", "--rm", "--network", "none", "--volumes-from", container,
                   *mount(INSTALL / "ShooterGame/Content/Paks", "/source"), "--entrypoint", "cp",
                   RUST, "-R", "/source/.", paks, timeout=900)
            if battleye:
                (result_dir / "staged.txt").write_text(container, encoding="ascii")
                print("Full server, API, plugin, BE payload staged. Holding unstarted fixture for game lane.", flush=True)
                deadline = time.monotonic()+1800
                while not ready.exists() and time.monotonic() < deadline:
                    time.sleep(4)
                if not ready.is_file():
                    raise RuntimeError("Timed out waiting for test lane")
            docker("start", container)
            print("Started owned plugin fixture " + container[:12], flush=True)
            transcript = docker("exec", container, "python3", "/tmp/plugin_probe.py", timeout=300)
            (result_dir / "rcon-transcript.jsonl").write_text(transcript+"\n", encoding="utf-8")
            print(transcript)
            if battleye:
                proof = docker("exec", container, "python3", "/tmp/be_observe.py", timeout=60)
                (result_dir / "be-process.json").write_text(proof+"\n", encoding="utf-8")
                print(proof)
        finally:
            for name in ("logs","ArkApi/Logs", "ArkApi/Plugins/Permissions/PluginInfo.json"):
                try:
                    docker("cp", container + ":" + SERVER + "/" + WIN64.as_posix() + "/" + name,
                           str(result_dir / (name.replace("/","-"))))
                except RuntimeError:
                    pass
            try:
                log = docker("logs", "--tail", "100", container)
                for key in ("ASA_ADMIN_PASSWORD", "ASA_SERVER_PASSWORD"):
                    log = log.replace(env[key], "[redacted]")
                (result_dir / "container.log").write_text(log, encoding="utf-8")
            finally:
                docker("rm", "-f", "-v", container)


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    parser.add_argument("--battleye", action="store_true")
    run(parser.parse_args().battleye)
