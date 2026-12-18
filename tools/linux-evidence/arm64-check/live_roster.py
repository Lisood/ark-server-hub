"""Read the empty fixture's roster using the genuine Linux ARM64 Hub client."""
import json
import os
from pathlib import Path
import sys
import time

app = Path(__file__).resolve().parents[3]
sys.path.insert(0, str(app / "tools"))
from test_linux_server import RUNNER, WIN64, docker, mount

container = sys.argv[1]
info = json.loads(docker("inspect", container))[0]
env = dict(v.split("=", 1) for v in info["Config"]["Env"] if "=" in v)
assert info["Config"]["Image"] == RUNNER and env["SessionName"].startswith("hubtest")
image = "rust@sha256:e18a79fc84dfcfc3ab5ba72290398a644c135c97eaa881447fddc354ee4701a3"
for attempt in range(45):
    state = docker("exec", container, "cat", "/proc/net/tcp")
    if any(":698C " in line and line.split()[3] == "0A" for line in state.splitlines()):
        break
    time.sleep(2)
fixture = app / "target/linux-compat/validated-server" / WIN64 / "ArkAscendedServer.exe"
mounts = [arg for folder in ("src", "tools", "assets") for arg in mount(app / folder, "/work/" + folder)]
print(docker("run", "--rm", "--platform", "linux/arm64", "--network", "container:" + container, *mounts,
             *mount(fixture, "/fixture/server.exe"), "-e", "HUB_SERVER_EXE=/fixture/server.exe",
             "-e", "HUB_TEST_RCON_ADDR=127.0.0.1:27020", "-e", "HUB_TEST_RCON_PASSWORD",
             image, "cargo", "test", "--offline", "--locked", "--manifest-path",
             "/work/tools/asa-compat/Cargo.toml", "--target-dir", "/tmp/hub-arm", "--quiet", "--",
             "--ignored", "--exact", "reads_empty_roster_from_live_asa",
             env=dict(os.environ, HUB_TEST_RCON_PASSWORD=env["ASA_ADMIN_PASSWORD"]), timeout=250))
