"""Interrupt only the test-owned SteamCMD process group during real depot transfer."""
from pathlib import Path
import hashlib
import json
import os
import re
import signal
import subprocess
import sys

root = Path("/home/steam/hub-server")
manifest = root / "steamapps/appmanifest_2430930.acf"
terminal = Path("/tmp/hub-interrupted-steamcmd.log")
markers = {
    "ShooterGame/Saved/SavedArks/hub-probe.ark": b"Synthetic save fixture; not a playable world.\n",
    "ShooterGame/Saved/Config/WindowsServer/GameUserSettings.ini": b"[ServerSettings]\r\nSessionName=Hub retry test\r\n",
}
def marker_hashes():
    return {name: hashlib.sha256((root / name).read_bytes()).hexdigest() for name in markers}

def state():
    return dict(re.findall(r'^\s*"(StateFlags|buildid|TargetBuildID|BytesDownloaded|BytesToDownload|UpdateResult)"\s*"(\d+)"', manifest.read_text(), re.M))

mode = sys.argv[1]
if mode == "interrupt":
    for name, contents in markers.items():
        dest = root / name
        dest.parent.mkdir(parents=True, exist_ok=True)
        with dest.open("xb") as out:
            out.write(contents)
    begin = state()
    before = marker_hashes()
    assert begin["StateFlags"] == "4"
    command = ["/home/steam/steamcmd/steamcmd.sh", "+@sSteamCmdForcePlatformType", "windows",
               "+force_install_dir", str(root), "+login", "anonymous", "+app_update", "2430930", "-beta", "public", "+quit"]
    receipt = None
    with terminal.open("w") as log, subprocess.Popen(command, stdout=subprocess.PIPE, stderr=subprocess.STDOUT,
            text=True, errors="replace", start_new_session=True) as child:
        for line in child.stdout:
            log.write(line)
            hit = re.search(r"downloading, progress:\s*([\d.]+)\s*\((\d+) / (\d+)\)", line)
            if hit and 15 <= float(hit[1]) < 90:
                os.killpg(child.pid, signal.SIGKILL)
                rc = child.wait(timeout=10)
                assert rc != 0
                receipt = dict(progress=line.strip(), returncode=rc, before=begin, after=state(), markers=before)
                break
    assert receipt is not None, "SteamCMD did not reach the interruption point"
    assert marker_hashes() == before
    Path("/tmp/hub-interruption.json").write_text(json.dumps(receipt, indent=2))
    print(json.dumps(receipt, indent=2))
elif mode == "inspect":
    receipt = json.loads(Path("/tmp/hub-interruption.json").read_text())
    final = state()
    assert marker_hashes() == receipt["markers"]
    assert final["StateFlags"] == "4" and final["UpdateResult"] == "0"
    assert final["buildid"] == final["TargetBuildID"] != receipt["before"]["buildid"]
    print(json.dumps({"original_build": receipt["before"]["buildid"], "recovered": final, "marker_hashes": marker_hashes()}, indent=2))
