import sys; src = open("/w/lease.py").read().split('p = f"{D}')[0]; sys.argv = ["x", "/vol/d"]; exec(src)
import shutil, sqlite3
print("== mapped exe owned by the same user")
shutil.copy("/tmp/probe.exe", "/vol/d/own.exe"); e = "/vol/d/own.exe"
def st(name, exe, *args):
    o = f"/tmp/out/{name}.txt"
    if os.path.exists(o): os.unlink(o)
    return subprocess.Popen(["/home/steam/proton/proton", "run", exe, *args], env=dict(env, PROBE_OUT=win(o)), stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL), o
print("  not running: WR", lease(e, os.O_RDONLY, fcntl.F_WRLCK)); pr, o = st("x", e, "sleep", "30"); wait(o, "START")
print("  running: WR", lease(e, os.O_RDONLY, fcntl.F_WRLCK), "RD", lease(e, os.O_RDONLY, fcntl.F_RDLCK))
try: os.close(os.open(e, os.O_RDWR)); print("  open running exe for write: allowed (no ETXTBSY)")
except OSError as x: print("  open running exe for write:", x)
g = [p for p in os.listdir("/proc") if p.isdigit() and b"own.exe" in open(f"/proc/{p}/cmdline","rb").read() and os.readlink(f"/proc/{p}/exe").endswith("wine64-preloader")]
print("  by maps:", [l.split()[4:] for l in open(f"/proc/{g[0]}/maps") if "own.exe" in l][:1], "stat", os.stat(e).st_ino, "pid", g, "environ readable", os.access(f"/proc/{g[0]}/environ", os.R_OK))
os.rename("/tmp/out/../../vol/d/own.exe", "/vol/d/own2.exe"); shutil.copy("/tmp/probe.exe", e); print("  rename running exe + new copy ok; maps now:", [l.split()[5:] for l in open(f"/proc/{g[0]}/maps") if "own" in l][:1])
subprocess.run(["pkill", "-9", "-f", "own.exe"]); time.sleep(1)
print("== Linux holds a POSIX lock, PE LockFileEx")
p = "/vol/d/w.ark"; pathlib.Path(p).write_text("x" * 100)
fd = os.open(p, os.O_RDWR); fcntl.lockf(fd, fcntl.LOCK_EX, 1, 0x40000001)
pr, o = start("l", "lock", win(p), "x", str(0x40000001), "1", "1"); print("  ", wait(o, "LOCK")); killpe(); os.close(fd)
print("== PE holds SHARED range, Linux sqlite3 writes")
db = "/vol/d/t.db"
if os.path.exists(db): os.unlink(db)
c = sqlite3.connect(db); c.execute("create table t(a)"); c.commit()
pr, o = start("l", "lock", win(db), "s", str(0x40000002), "510", "30"); wait(o, "LOCK")
c.execute("pragma busy_timeout=300")
try: c.execute("insert into t values(1)"); c.commit(); print("   commit allowed")
except Exception as x: print("   commit:", x)
c.close()
c = sqlite3.connect(db); print("   read while SHARED:", c.execute("select count(*) from t").fetchall()); c.close(); killpe()
pr, o = start("l", "lock", win(db), "x", str(0x40000002), "510", "30"); wait(o, "LOCK"); c = sqlite3.connect(db, timeout=.3)
try: print("   read while EXCLUSIVE:", c.execute("select count(*) from t").fetchall())
except Exception as x: print("   read while EXCLUSIVE:", x)
c.close(); killpe()
for D2 in ("/tmp/lz", "/dev/shm/lz"):
    os.makedirs(D2, exist_ok=True); q = f"{D2}/world.ark"; pathlib.Path(q).write_text("x" * 4096)
    print("==", D2, "free: WR", lease(q, os.O_RDONLY, fcntl.F_WRLCK), "RD", lease(q, os.O_RDONLY, fcntl.F_RDLCK))
    for m in ("r", "rw"):
        pr, o = start("h", "hold", win(q), m, "7", "30"); wait(o, "OPEN"); print("   PE", m, ": WR", lease(q, os.O_RDONLY, fcntl.F_WRLCK), "RD", lease(q, os.O_RDONLY, fcntl.F_RDLCK)); killpe()
