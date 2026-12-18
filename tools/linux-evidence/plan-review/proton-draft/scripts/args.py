import os, subprocess, shutil, pathlib, sys
env = dict(os.environ, DISPLAY=":99", HOME="/home/steam", PROTON_USE_XALIA="0", PROTONFIXES_DISABLE="1", SteamAppId="2430930", SteamGameId="2430930",
           STEAM_COMPAT_CLIENT_INSTALL_PATH="/tmp/steam", STEAM_COMPAT_DATA_PATH="/tmp/pfx", LC_ALL="C.UTF-8", WINEDEBUG="-all")
d = pathlib.Path("/tmp/My Srv"); d.mkdir(exist_ok=True); shutil.copy("/w/out/probe.exe", d / "probe.exe"); os.system("chown -R steam '/tmp/My Srv'")
exe = str(d / "probe.exe")
out = pathlib.Path("/tmp/out"); out.mkdir(exist_ok=True); shutil.chown(out, "steam")
n = 0
def go(route, elems, rawprog=None):
    global n
    n += 1
    f = out / f"o{n}.txt"
    e = dict(env, PROBE_OUT=f"Z:\\tmp\\out\\o{n}.txt")
    verb = "run"
    if route == "umu": e["UMU_ID"] = "umu-2430930"
    if route == "prefix": verb = "runinprefix"
    cmd = ["gosu", "steam", "/home/steam/proton/proton", verb, exe, *elems]
    try:
        r = subprocess.run(cmd, env=e, stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, timeout=60)
        rc, so = r.returncode, r.stdout
    except subprocess.TimeoutExpired as x:
        rc, so = "TIMEOUT", x.stdout or b""
    txt = f.read_text("utf-8") if f.exists() else "(no file)"
    line = [l for l in txt.splitlines() if l.startswith(("CMDLINE", "ARG", "RELAY"))]
    print(f"[{route}] rc={rc} stdout={len(so)}B\n   in  {elems}")
    for l in line: print("   out", l)
    sys.stdout.flush()

cases = [
  ["args", "TheIsland_WP?listen?Port=7777", "-ClusterDirOverride=Z:\\My Cluster"],
  ["args", '-ClusterDirOverride="Z:\\My Cluster"'],
  ["args", '-X="Z:\\My', 'Cluster"', "-Y"],
  ["args", "-X=C:\\trail\\", "-Z=C:\\tr ail\\", 'a"b', "100%", "%PATH%", "$HOME", "`x`", "*", "/w/*", "/tmp/x", "", "back\\\\slash"],
  ["args", "-Name=Größe 日本 😀", "Ünï"],
  ["args", 'TheIsland_WP?SessionName="My Server"?listen'],
]
route = sys.argv[1:] or ["steam", "umu", "prefix"]
for r in route:
    for c in cases: go(r, c)
# relay: raw line from a file
raw = 'args TheIsland_WP?listen?SessionName="My Server" -ClusterDirOverride="Z:\\My Cluster" -P=100%PATH% -n="Größe 日本" -t="C:\\x"'
pathlib.Path("/tmp/out/line.txt").write_text("Z:\\tmp\\My Srv\\probe.exe\n" + raw, "utf-8")
go("steam", ["relay", "Z:\\tmp\\out\\line.txt"])
print("   raw", raw)
