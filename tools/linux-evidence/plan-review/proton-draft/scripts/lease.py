import os, subprocess, time, fcntl, struct, pathlib, sys, errno, signal, threading
signal.signal(signal.SIGIO, lambda *a: print("   SIGIO lease break"))
D = sys.argv[1]
env = dict(os.environ, STEAM_COMPAT_DATA_PATH="/tmp/p1", LANG="C.UTF-8")
def win(p): return "Z:" + p.replace("/", "\\")
def start(name, *args):
    o = f"/tmp/out/{name}.txt"
    if os.path.exists(o): os.unlink(o)
    return subprocess.Popen(["/home/steam/proton/proton", "run", "/tmp/probe.exe", *args], env=dict(env, PROBE_OUT=win(o)), stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL), o
def wait(o, *keys, t=30):
    end = time.time() + t
    while time.time() < end:
        try: s = open(o).read()
        except OSError: s = ""
        if any(k in s for k in keys): break
        time.sleep(.05)
    return s.replace("\n", "|") if os.path.exists(o) else "(none)"
def killpe():
    subprocess.run(["pkill", "-9", "-f", "probe.exe"]); time.sleep(.7)
def lease(path, flags, kind):
    fd = os.open(path, flags)
    try:
        fcntl.fcntl(fd, fcntl.F_SETLEASE, kind); r = "GRANTED"; fcntl.fcntl(fd, fcntl.F_SETLEASE, fcntl.F_UNLCK)
    except OSError as e: r = errno.errorcode[e.errno]
    os.close(fd); return r
def getlk(path, start, n, kind=fcntl.F_WRLCK):
    fd = os.open(path, os.O_RDWR)
    r = fcntl.fcntl(fd, fcntl.F_GETLK, struct.pack("hhqqi4x", kind, 0, start, n, 0))
    os.close(fd)
    t, _, s, l, pid = struct.unpack("hhqqi4x", r)
    if t == fcntl.F_UNLCK: return "free"
    return f"{'W' if t == fcntl.F_WRLCK else 'R'} {s:#x}+{l} by {open(f'/proc/{pid}/comm').read().strip()}"
def probe(path):
    fd = os.open(path, os.O_RDWR)
    print("   read lease on RO fd:", lease(path, os.O_RDONLY, fcntl.F_RDLCK), "| while own RW fd open:", "(next)")
    os.close(fd)
    print("   RDLCK lease:", lease(path, os.O_RDONLY, fcntl.F_RDLCK), " WRLCK lease (ro fd):", lease(path, os.O_RDONLY, fcntl.F_WRLCK), " WRLCK lease (rw fd):", lease(path, os.O_RDWR, fcntl.F_WRLCK))
    print("   F_GETLK whole:", getlk(path, 0, 0), "| pending", getlk(path, 0x40000000, 1), "| reserved", getlk(path, 0x40000001, 1), "| shared", getlk(path, 0x40000002, 510))
    ino = os.stat(path).st_ino
    print("   /proc/locks:", [l.strip() for l in open("/proc/locks") if f":{ino} " in l])
    print("   holders:", [(p, open(f"/proc/{p}/comm").read().strip()) for p in os.listdir("/proc") if p.isdigit() and any(os.path.realpath(f"/proc/{p}/fd/{f}") == path for f in (os.listdir(f"/proc/{p}/fd") if os.access(f"/proc/{p}/fd", os.R_OK) else []))])
p = f"{D}/world.ark"
pathlib.Path(p).write_text("x" * 4096)
print("not held:"); probe(p)
for mode, share in (("r", 7), ("r", 0), ("rw", 7), ("rw", 0), ("w", 1)):
    pathlib.Path(p).write_text("x" * 4096)
    pr, o = start("h", "hold", win(p), mode, str(share), "60")
    print(f"hold {mode} share={share}:", wait(o, "OPEN")); probe(p); killpe()
pathlib.Path(p).write_text("x" * 4096)
for kind in "sx":
    pr, o = start("l", "lock", win(p), kind, str(0x40000002), "510", "60")
    print(f"LockFileEx {kind} shared range:", wait(o, "LOCK")); probe(p)
    pr2, o2 = start("l2", "lock", win(p), "x", str(0x40000001), "1", "60"); print(" second PE reserved:", wait(o2, "LOCK")); print("   reserved", getlk(p, 0x40000001, 1))
    killpe()
print("mapped exe:");
pr, o = start("s", "sleep", "60"); wait(o, "START")
print("   exe WRLCK lease:", lease("/tmp/probe.exe", os.O_RDONLY, fcntl.F_WRLCK), "RDLCK:", lease("/tmp/probe.exe", os.O_RDONLY, fcntl.F_RDLCK))
try: os.close(os.open("/tmp/probe.exe", os.O_RDWR)); print("   open exe for write: allowed")
except OSError as e: print("   open exe for write:", e)
killpe()
print("unlink + rename over a held rw share=0 file:")
pathlib.Path(p).write_text("x" * 4096)
pr, o = start("h", "hold", win(p), "rw", "0", "4"); print("  ", wait(o, "OPEN"))
os.unlink(p); print("   unlink ok; exists", os.path.exists(p)); pathlib.Path(p).write_text("NEW"); print("  ", wait(o, "END", t=10), "new content:", pathlib.Path(p).read_text())
killpe()
print("WRLCK lease held by Linux, PE opens:")
for flags, kind, n in ((os.O_RDWR, fcntl.F_WRLCK, "write lease"), (os.O_RDONLY, fcntl.F_RDLCK, "read lease")):
    for mode in ("r", "rw"):
        pathlib.Path(p).write_text("x" * 4096)
        pw, ow = start("w", "sleep", "30"); wait(ow, "START")
        fd = os.open(p, flags)
        try: fcntl.fcntl(fd, fcntl.F_SETLEASE, kind)
        except OSError as e: print("  ", n, e); os.close(fd); continue
        t = time.time(); pr, o = start("h", "hold", win(p), mode, "7", "1"); s = wait(o, "OPEN", t=12)
        print(f"   {n}, PE opens {mode}: {s} after {time.time()-t:.1f}s (includes start time)")
        fcntl.fcntl(fd, fcntl.F_SETLEASE, fcntl.F_UNLCK); os.close(fd)
        s = wait(o, "OPEN", t=10); print("     after release:", s)
        killpe()
print("lease-break-time", open("/proc/sys/fs/lease-break-time").read().strip(), "fs", subprocess.run(["stat", "-f", "-c", "%T", D], capture_output=True, text=True).stdout.strip())
