"""Read only the fixture's server logs and mapped module filenames."""
from pathlib import Path
import hashlib
import json
import os
import subprocess
import sys


server = Path("/home/steam/asa_server/ShooterGame")
win64 = server / "Binaries/Win64"
if os.geteuid() == 0:
    import pwd
    owner = pwd.getpwnam("steam")
    os.setgroups([])
    os.setgid(owner.pw_gid)
    os.setuid(owner.pw_uid)
target = win64 / "BattlEye/BEServer_x64.dll"
game_log = server / "Saved/Logs/ShooterGame.log"
text = game_log.read_text(encoding="utf-8-sig", errors="replace")
module_names = ("arkascendedserver.exe", "beserver_x64.dll", "permissions.dll", "asaapi.dll")
proof = {"payload_sha256": hashlib.sha256(target.read_bytes()).hexdigest(), "game_processes": [],
         "positive_be_log_lines": [], "be_log_present": False, "launch_disabled_be": False}
for line in text.splitlines():
    if "Commandline:" in line:
        proof["launch_disabled_be"] = "-nobattleye" in line.lower()
    elif "battleye" in line.lower():
        proof["be_log_present"] = True
        if any(term in line.lower() for term in ("enabled", "initialized", "started")):
            proof["positive_be_log_lines"].append(line)
for where in Path("/proc").glob("[0-9]*/maps"):
    try:
        lines = where.read_text(errors="replace").splitlines()
    except OSError:
        continue
    modules = sorted({m for m in module_names if any(m in line.lower() for line in lines)})
    try:
        comm = (where.parent / "comm").read_text().lower()
    except OSError:
        continue
    if "arkascendedserver.exe" in modules or comm.startswith("arkascendedserv"):
        proof["game_processes"].append({"pid": int(where.parent.name), "mapped_modules": modules})
admin = subprocess.run([sys.executable, "/tmp/test_battleye_rcon.py", "--port", "27991", "--config",
                        str(win64 / "BattlEye/BEServer_x64.cfg")], capture_output=True, text=True)
proof["be_admin"] = {"exit": admin.returncode, "result": (admin.stdout+admin.stderr).strip()}
print(json.dumps(proof, indent=2))
if proof["launch_disabled_be"]:
    raise RuntimeError("effective game command disabled BattlEye")
