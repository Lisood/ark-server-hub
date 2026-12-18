from pathlib import Path
import secrets
import subprocess
import tempfile

root = Path(__file__).resolve().parent
cid = (root / "battleye/staged.txt").read_text().strip()
if len(cid) != 64 or not all(c in "0123456789abcdef" for c in cid):
    raise ValueError("Invalid fixture container id")
state = subprocess.check_output(["docker", "inspect", "--format", "{{.State.Status}}", cid], text=True).strip()
if state != "created":
    raise RuntimeError("Expected stopped owned fixture before staging")
remote = cid + ":/home/steam/asa_server/ShooterGame/Binaries/Win64/BattlEye/BEServer_x64.cfg"
with tempfile.TemporaryDirectory(dir=root) as tmp:
    config = Path(tmp) / "BEServer_x64.cfg"
    subprocess.run(["docker", "cp", remote, str(config)], check=True)
    with config.open("a", encoding="ascii") as f:
        f.write("\nRConIP 127.0.0.1\nRConPort 27991\nRConPassword "+secrets.token_hex(12)+"\n")
    subprocess.run(["docker", "cp", str(config), remote], check=True)
for source in (root / "be_observe.py", root.parents[2] / "tools/test_battleye_rcon.py"):
    subprocess.run(["docker", "cp", str(source), cid+":/tmp/"+source.name], check=True)
print("Staged disposable loopback BattlEye admin check")
