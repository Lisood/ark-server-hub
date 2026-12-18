"""Inspect the dedicated-server receipt and PE after native Linux SteamCMD exits."""
import hashlib
import json
import re
import struct
import sys
from pathlib import Path

root = Path("/home/steam/hub-server")
manifest = (root / "steamapps/appmanifest_2430930.acf").read_text()
def field(name):
    return re.search(r'^\s*"' + name + r'"\s+"([^"]+)"', manifest, re.M).group(1)

exe = root / "ShooterGame/Binaries/Win64/ArkAscendedServer.exe"
with exe.open("rb") as stream:
    assert stream.read(2) == b"MZ"
    stream.seek(0x3c)
    pe_offset, = struct.unpack("<I", stream.read(4))
    stream.seek(pe_offset)
    assert stream.read(4) == b"PE\0\0"
    machine, = struct.unpack("<H", stream.read(2))
    assert machine == 0x8664
    stream.seek(0)
    digest = hashlib.file_digest(stream, "sha256").hexdigest()

assert field("appid") == "2430930"
assert field("StateFlags") == "4" and field("UpdateResult") == "0"
assert field("buildid") != "0" and field("buildid") == field("TargetBuildID")
depot = re.search(r'"2430931"\s*\{\s*"manifest"\s*"(\d+)"', manifest)
assert depot and any((root / "ShooterGame/Content/Paks").glob("*.pak"))
print(json.dumps({"stage": sys.argv[1], "app": field("appid"), "build": field("buildid"),
    "server_depot": "2430931", "server_manifest": depot.group(1), "install_bytes": int(field("SizeOnDisk")),
    "download_bytes_manifest": int(field("BytesDownloaded")), "state": int(field("StateFlags")),
    "exe": str(exe.relative_to(root)), "pe_machine": hex(machine), "exe_bytes": exe.stat().st_size,
    "exe_sha256": digest}, indent=2))
