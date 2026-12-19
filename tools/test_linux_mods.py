"""Qualify real CurseForge WindowsServer mods under Proton without a game client.

Run from app: python tools/test_linux_mods.py target/linux-compat/validated-server
Requires Python 3.11+, a buildable Hub checkout (currently Windows), Linux Docker,
outbound access and dedicated-server Steam depot 2430930.
"""
import argparse
from contextlib import ExitStack
from datetime import datetime, timezone
import hashlib
import json
import os
from pathlib import Path
import re
import secrets
import shutil
import subprocess
import tempfile
import time

from test_linux_cluster import BIN, LOG, ready
from test_linux_server import APP, RUNNER, RUST, SERVER, WIN64, cargo_checks, docker, mount, stage_battleye, stage_binaries


WAK, SPYGLASS = 1799095, 929420
LIBRARY = f"{BIN}/ShooterGame/ModsUserData/83374/library.json"
PAKS = "ShooterGame/Content/Paks"


def hub_mod_flags():
    test = "launch::tests::emit_live_mod_fixture_flags"
    output = subprocess.check_output(["cargo", "test", "--locked", "--config", ".github/ci.toml", "--lib",
                                      test, "--", "--ignored", "--exact", "--nocapture"],
                                     cwd=APP, text=True, timeout=1800)
    flags = [json.loads(s.removeprefix("HUB_MOD_FLAGS ")) for s in output.splitlines() if s.startswith("HUB_MOD_FLAGS ")]
    if len(flags) != 2:
        raise RuntimeError("Hub launch helper did not emit both profiles")
    return flags


def check_hub_inventory(container, scratch):
    game = scratch / "inventory" / WIN64 / "ShooterGame"
    game.mkdir(parents=True, exist_ok=True)
    # Read real packages and the original library through the same Hub code used to check updates.
    for name in ("Mods", "ModsUserData"):
        docker("cp", f"{container}:{BIN}/ShooterGame/{name}", str(game))
    test = "mods::tests::read_live_mod_library_with_the_hub"
    output = subprocess.check_output(["cargo", "test", "--locked", "--config", ".github/ci.toml", "--lib",
                                      test, "--", "--ignored", "--exact", "--nocapture"],
                                     cwd=APP, env=dict(os.environ, HUB_TEST_MOD_INSTALL=str(scratch / "inventory")), text=True, timeout=1800)
    return json.loads(next(s.removeprefix("HUB_INSTALLED_MODS ") for s in output.splitlines()
                           if s.startswith("HUB_INSTALLED_MODS ")))


def check_boot(container, phase, scratch, exe, env):
    ready(container, 600)
    # The log marker can precede actual command handling. The Rust probe below
    # requires two complete, consecutive rosters on a single connection.
    log = scratch / "server.log"
    deadline = time.monotonic() + 240
    while True:
        docker("cp", f"{container}:{LOG}", str(log))
        lines = log.read_text(encoding="utf-8-sig", errors="replace").splitlines()
        phase["startup"] = [s for s in lines if "Full Startup:" in s or "Server has completed startup" in s]
        if phase["startup"]:
            break
        if time.monotonic() >= deadline:
            raise TimeoutError("dedicated server did not log completion of map startup")
        time.sleep(4)
    cargo_checks("container:" + container, exe, env, ["--ignored", "--exact", "reads_empty_roster_from_live_asa"])
    phase["rcon"] = True
    docker("cp", f"{container}:{LIBRARY}", str(scratch / "library.json"))
    library = json.loads((scratch / "library.json").read_bytes())
    phase["installed"] = [{"project": entry["details"]["iD"], "file": entry["installedFile"]["iD"],
                           "filename": entry["installedFile"]["filename"], "path": entry["pathOnDisk"]}
                          for entry in library["installedMods"]]
    selected = phase["selected"]
    installed = {m["project"] for m in phase["installed"] if "windowsserver" in m["filename"].lower()}
    if not set(selected) <= installed:
        raise RuntimeError("selected WindowsServer packages absent from game library")
    docker("cp", f"{container}:{LOG}", str(scratch / "server.log"))
    lines = (scratch / "server.log").read_text(encoding="utf-8-sig", errors="replace").splitlines()
    phase["evidence"] = [s for s in lines if re.search(r"Successfully installed mod|LoadGameMods |\[WAK_LEVELS\]|BattlEye successfully started", s)
                         and not re.search(r"password|commandline|https?://|token|apikey", s, re.I)]
    phase["load_order"] = [int(m[1]) for s in lines if (m := re.search(r"UShooterEngine::LoadGameMods Loading Mod .*\.uasset : (\d+)\s*$", s))]
    phase["applied_packages"] = [m[1] for s in lines if (m := re.search(
        r"UShooterEngine::LoadGameMods (?:Using|Merging) mod asset Package /([^/]+)/\S+ (?:as|with) PrimalGameDataOverride\.", s))]
    expected_packages = {WAK: "WAK_LEVELS", SPYGLASS: "SuperSpyglassPlus"}
    if phase["load_order"] != selected or phase["applied_packages"] != [expected_packages[p] for p in selected]:
        raise RuntimeError("game mod load order or applied PrimalGameData differs from the Hub selection")
    markers = ("[WAK_LEVELS] Ignored DinoLevels:", "[WAK_LEVELS] Wild dino levels: mode High,",
               "[WAK_LEVELS] Wild dino levels: listening to new spawns", "[WAK_LEVELS] Auto engrams ready:")
    observed = [any(marker in line for line in phase["evidence"]) for marker in markers]
    if observed != [WAK in selected] * len(markers):
        raise RuntimeError("WAK's config parsing and gameplay initialization differ from the Hub selection")
    if not any("BattlEye successfully started." in line for line in phase["evidence"]):
        raise RuntimeError("modded server did not confirm BattlEye startup")
    freshly_installed = {int(m[1]) for s in lines if (m := re.search(r"Successfully installed mod .* \(modId=(\d+),", s))}
    phase["fresh_installs"] = sorted(freshly_installed)
    if WAK in selected and freshly_installed != set(selected):
        raise RuntimeError("fresh boot did not install both selected mods")
    if WAK not in selected and (freshly_installed or not {WAK, SPYGLASS} <= installed):
        raise RuntimeError("second boot did not retain both cached packages without a fresh install")
    if WAK not in selected:
        phase["hub_inventory"] = check_hub_inventory(container, scratch)
        if phase["hub_inventory"] != {str(m["project"]): m["file"] for m in phase["installed"]}:
            raise RuntimeError("Hub inventory differs from the game's project and file IDs")
    phase["passed"] = True


def run(install, report):
    manifest = (install / "steamapps/appmanifest_2430930.acf").read_text()
    build = re.search(r'"buildid"\s+"(\d+)"', manifest)[1]
    exe = install / WIN64 / "ArkAscendedServer.exe"
    password = secrets.token_hex(16)
    env = dict(os.environ, ASA_ADMIN_PASSWORD=password, ASA_SERVER_PASSWORD=secrets.token_hex(16),
               HUB_TEST_RCON_PASSWORD=password, HUB_TEST_RCON_ADDR="127.0.0.1:27020")
    prefix = "hub-mods-" + secrets.token_hex(6)
    flags = hub_mod_flags()
    with exe.open("rb") as binary:
        digest = hashlib.file_digest(binary, "sha256").hexdigest()
    result = dict(build=build, exe_sha256=digest, started=datetime.now(timezone.utc).isoformat(),
                  runner=RUNNER, map="TheIsland_WP", storage="Docker Linux volumes", runs=[], passed=False)
    report.parent.mkdir(parents=True, exist_ok=True)
    with report.open("x", encoding="utf-8") as new:  # an earlier run's evidence is never replaced
        new.write(json.dumps(result, indent=2))
    with ExitStack() as cleanup:
        scratch = Path(cleanup.enter_context(tempfile.TemporaryDirectory(prefix="hub-asa-mods-")))
        stage = scratch / "server"
        print(f"Staging dedicated-server build {build}", flush=True)
        stage_binaries(install, stage, "proton")
        stage_battleye(install, stage)
        for stem in ("steamclient", "steamclient64", "steamwebrtc", "steamwebrtc64",
                     "tier0_s", "tier0_s64", "vstdlib_s", "vstdlib_s64"):
            shutil.copyfile(install / (stem + ".dll"), stage / (stem + ".dll"))
        config = stage / "ShooterGame/Saved/Config/WindowsServer"
        config.mkdir(parents=True, exist_ok=True)
        (config / "GameUserSettings.ini").write_text(
            f"[ServerSettings]\nRCONEnabled=True\nRCONPort=27020\nServerAdminPassword={password}\n")
        (config / "Game.ini").write_text("[WAK_LEVELS]\nDinoLevelMode=High\nDinoLevels=HubInvalidProbe\n")
        volumes = []
        for name, target in (("paks", f"{SERVER}/{PAKS}:ro"), ("mods", f"{BIN}/ShooterGame/Mods"),
                             ("userdata", f"{BIN}/ShooterGame/ModsUserData")):
            volume = docker("volume", "create", prefix + "-" + name)
            cleanup.callback(docker, "volume", "rm", volume)
            volumes.extend(["-v", f"{volume}:{target}"])
        docker("run", "--rm", "--network", "none", *mount(install / PAKS, "/source"), "-v",
               prefix + "-paks:/paks", "--entrypoint", "cp", RUST, "-R", "/source/.", "/paks", timeout=1200)
        for selection, mod_flags in zip(([WAK, SPYGLASS], [SPYGLASS]), flags, strict=True):
            print(f"Booting with mods {selection}", flush=True)
            phase = dict(selected=selection, hub_flags=mod_flags, rcon=False, passed=False)
            result["runs"].append(phase)
            with ExitStack() as server:
                container = docker("create", "--network", "bridge", *volumes, "-e", "UPDATE_ON_START=false",
                                   "-e", "map=TheIsland_WP", "-e", "RCONPort=27020", "-e", "GAME_PORT=7777",
                                   "-e", "MAX_PLAYERS=2", "-e", f"SessionName={prefix}", "-e", "TURKEY_TRIAL=False",
                                   "-e", "NoBattlEye=False", "-e", "ASA_ADMIN_PASSWORD", "-e", "ASA_SERVER_PASSWORD",
                                   "-e", f"EXTRA_PARAMS={' '.join(mod_flags)} -servergamelog -unattended -stdout -FullStdOutLogOutput",
                                   RUNNER, env=env)
                server.callback(docker, "rm", "-f", "-v", container)
                docker("cp", str(stage) + "/.", f"{container}:{SERVER}", timeout=500)
                docker("start", container)
                try:
                    check_boot(container, phase, scratch, exe, env)
                except Exception as error:
                    phase["error"] = str(error).replace(password, "[redacted]").replace(env["ASA_SERVER_PASSWORD"], "[redacted]")
                    raise
                finally:
                    report.write_text(json.dumps(result, indent=2), encoding="utf-8")
                    print(f"Recorded server evidence in {report}", flush=True)
    result["passed"] = True
    report.write_text(json.dumps(result, indent=2), encoding="utf-8")
    print("PASS: fresh multi-mod boot and cached single-mod boot", flush=True)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("install", type=Path)
    parser.add_argument("--report", type=Path, help="new JSON file for the result",
                        default=APP / f"target/linux-compat/mod-qualification-{datetime.now(timezone.utc):%Y%m%dT%H%M%S}.json")
    args = parser.parse_args()
    run(args.install.resolve(), args.report.resolve())
