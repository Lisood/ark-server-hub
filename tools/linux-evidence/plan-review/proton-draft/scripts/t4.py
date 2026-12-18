import os, subprocess, pathlib
base = dict(os.environ, DISPLAY=":99", HOME="/home/steam", PROTON_USE_XALIA="0", PROTONFIXES_DISABLE="1", SteamAppId="2430930", SteamGameId="2430930",
           STEAM_COMPAT_CLIENT_INSTALL_PATH="/tmp/steam", STEAM_COMPAT_DATA_PATH="/tmp/pfx", WINEDEBUG="-all")
for k in list(base):
    if k.startswith(("LC_", "LANG", "HOST_LC")): del base[k]
d = pathlib.Path("/tmp/uni"); d.mkdir(exist_ok=True); (d / "Größe.txt").write_text("x"); os.system("chown -R steam /tmp/uni")
for i, add in enumerate([{}, {"LC_ALL": "C.UTF-8"}, {"LANG": "C.UTF-8"}, {"HOST_LC_ALL": "C.UTF-8"}, {"LC_ALL": "C.UTF-8", "HOST_LC_ALL": "C.UTF-8"}, {"HOST_LC_ALL": "en_US.UTF-8"}]):
    for verb, args in (("args", ["-Name=Größe 日本 😀"]), ("ls", ["Z:\\tmp\\uni"]), ("put", [f"Z:\\tmp\\uni\\neü{i}.txt", "Größe"])):
        f = pathlib.Path(f"/tmp/out/u{i}{verb}.txt")
        subprocess.run(["pkill", "-9", "wineserver"])
        subprocess.run(["gosu", "steam", "/home/steam/proton/proton", "run", "/tmp/My Srv/probe.exe", verb, *args],
                       env={**base, **add, "PROBE_OUT": f"Z:\\tmp\\out\\u{i}{verb}.txt"}, stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, timeout=60)
        print(add, verb, [l for l in f.read_text("utf-8", "replace").splitlines() if l[:3] in ("ARG", "ENT", "PUT")])
print(os.listdir("/tmp/uni"))
for g in d.glob("ne*"): print(g, g.read_bytes())
os.system("locale -a")
