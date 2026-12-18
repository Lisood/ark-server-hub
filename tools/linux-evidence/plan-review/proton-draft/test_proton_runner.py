"""What Proton really does with arguments, sockets, files and processes, measured in the pinned test runner.
Needs Docker and a Windows rustc, never a game server or network: python tools/test_proton_runner.py
Run it again for every new runner build. A failure means a fact the Linux plan depends on has changed."""
import os
from pathlib import Path
import secrets
import socket
import struct
import subprocess
import sys
import tempfile
import time

# Inside the container this file runs from standard input as the steam user.
PROTON, PROBE, OUT, EXE = "/home/steam/proton/proton", "/probe/probe.exe", "/home/steam/out", b"wine64-preloader"


def start(name, *args, prefix="a", **extra):
    env = {"PATH": os.environ["PATH"], "HOME": "/home/steam", "LANG": "C.UTF-8", "DISPLAY": ":99", "PROTON_USE_XALIA": "0",
           "PROTONFIXES_DISABLE": "1", "WINEDEBUG": "-all", "SteamAppId": "2430930", "PROBE_OUT": f"Z:{OUT}/{name}".replace("/", "\\"),
           "STEAM_COMPAT_CLIENT_INSTALL_PATH": "/home/steam", "STEAM_COMPAT_DATA_PATH": f"/home/steam/pfx-{prefix}", **extra}
    os.makedirs(env["STEAM_COMPAT_DATA_PATH"], exist_ok=True)
    return subprocess.Popen([PROTON, "run", PROBE, *args], env=env, stdin=subprocess.DEVNULL,
                            stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)


def told(name, *words, seconds=60):
    """The line the probe wrote that starts with one of `words`, or None."""
    end = time.monotonic() + seconds
    while time.monotonic() < end:
        if os.path.exists(f"{OUT}/{name}"):
            for line in Path(f"{OUT}/{name}").read_text("utf-8", "replace").splitlines():
                if line.startswith(words):
                    return line
        time.sleep(.1)


def stop():
    subprocess.run(["pkill", "-9", "-u", "steam", "-f", r"proton|\.exe|wineserver"])
    time.sleep(1)


def games():
    """Linux pids of running probes, by the Windows command line Wine shows."""
    found = []
    for folder in Path("/proc").glob("[0-9]*"):
        try:
            if (folder / "cmdline").read_bytes().startswith(b"Z:\\probe\\probe.exe"):
                found.append(int(folder.name))
        except OSError:
            pass
    return found


def line(name, *args, **extra):
    process = start(name, "args", *args, **extra)
    text = told(name, "LINE ")
    process.wait(60)
    return text and text.partition(" args ")[2]


def owners(inode):
    names = set()
    for fd in Path("/proc").glob("[0-9]*/fd/*"):
        try:
            if os.readlink(fd) == f"socket:[{inode}]":
                names.add((fd.parents[1] / "comm").read_text().strip())
        except OSError:
            pass
    return names


def bound(table, port):
    rows = [row.split() for row in Path(f"/proc/net/{table}").read_text().splitlines()[1:]]
    return [(row[1].split(":")[0], row[9]) for row in rows if row[1].endswith(f":{port:04X}") and row[3] in ("0A", "07")]


def lease(path, kind):
    import fcntl
    fd = os.open(path, os.O_RDONLY)
    try:
        fcntl.fcntl(fd, fcntl.F_SETLEASE, kind)
        return True
    except BlockingIOError:
        return False
    finally:
        os.close(fd)


def add_address(address):
    """`ip addr add <address>/24 dev lo`, which the image lacks."""
    raw = socket.inet_aton(address)
    body = struct.pack("BBBBi", socket.AF_INET, 24, 0, 0, 1) + b"".join(struct.pack("HH", 8, kind) + raw for kind in (1, 2))
    with socket.socket(socket.AF_NETLINK, socket.SOCK_RAW, 0) as link:
        link.send(struct.pack("IHHII", 16 + len(body), 20, 0x605, 1, 0) + body)  # RTM_NEWADDR, request+ack+create+excl
        assert struct.unpack_from("i", link.recv(4096), 16)[0] == 0, address


def inside():
    import fcntl
    checks = []

    def check(what, ok, seen=""):
        checks.append(ok)
        print("ok  " if ok else "FAIL", what, "" if ok else repr(seen), flush=True)

    # Arguments. No list element gives -X="a b": Wine quotes the whole element and escapes a quote inside it.
    seen = line("a1", "-X=Z:\\My Dir", '-Y="Z:\\My Dir"', "-Z=C:\\tr ail\\", "%PATH%", "Größe")
    check("Wine quotes whole list elements", seen == r'"-X=Z:\My Dir" "-Y=\"Z:\My Dir\"" "-Z=C:\tr ail\\" %PATH% Größe', seen)
    raw = 'args Map?SessionName="My Server"?listen -X="Z:\\My Dir" -P=100% -N="Größe"'
    Path(f"{OUT}/relay").write_text(f"Z:\\probe\\probe.exe\n{raw}", "utf-8")
    process = start("a2", "relay", f"Z:{OUT}/relay".replace("/", "\\"))
    seen = told("a2", "LINE ")
    process.wait(60)
    check("a Windows helper passes the raw line unchanged", seen == f"LINE Z:\\probe\\probe.exe {raw}" or
          seen == f'LINE "Z:\\probe\\probe.exe" {raw}', seen)
    stop()
    seen = line("a3", "Größe", LC_ALL="C.UTF-8")
    check("LC_ALL without HOST_LC_ALL damages non-ASCII text", seen != "Größe", seen)
    stop()
    seen = line("a4", "Größe", LC_ALL="C.UTF-8", HOST_LC_ALL="C.UTF-8")
    check("HOST_LC_ALL keeps non-ASCII text", seen == "Größe", seen)
    stop()

    start("d1", "args", "x", DISPLAY="")
    check("a console program never starts without a display", told("d1", "START", seconds=20) is None)
    stop()

    # Time zone and processors.
    start("i1", "info", TZ="Australia/Brisbane", WINE_CPU_TOPOLOGY="2:0,1")
    seen = told("i1", "INFO")
    check("TZ and WINE_CPU_TOPOLOGY reach the game", seen == "INFO bias=-600 cpus=2", seen)
    stop()

    # Sockets.
    start("t1", "tcp", "0.0.0.0:27020")
    told("t1", "BOUND", "REFUSED")
    rows = bound("tcp", 27020)
    check("a TCP listener belongs to wineserver only", [owners(inode) for _, inode in rows] == [{"wineserver"}], rows)
    start("t2", "tcp", "127.0.0.1:27020", prefix="b")
    seen = told("t2", "BOUND", "REFUSED")
    check("a second TCP bind is refused across prefixes", seen == "REFUSED Some(10048)", seen)
    stop()
    start("u1", "udp", "10.88.0.1:7777")
    told("u1", "BOUND", "REFUSED")
    rows = bound("udp", 7777)
    check("UDP on one address is really bound to every address", [row[0] for row in rows] == ["00000000"], rows)
    start("u2", "udp", "10.88.0.2:7777", prefix="b")
    seen = told("u2", "BOUND", "REFUSED")
    check("a second address on that interface cannot share the UDP port", seen == "REFUSED Some(10048)", seen)
    stop()

    # Files. A lease is the Linux answer to a share-mode refusal.
    world = f"{OUT}/world.ark"
    for mode, share, read_lease in (("r", "7", True), ("rw", "0", False)):
        Path(world).write_text("x" * 100)
        check("free file takes a write lease", lease(world, fcntl.F_WRLCK))
        start(f"f{mode}", "hold", world.replace("/", "\\").join(("Z:", "")), mode, share)
        told(f"f{mode}", "OPEN")
        check(f"open for {mode}: no write lease", not lease(world, fcntl.F_WRLCK))
        check(f"open for {mode}: read lease {read_lease}", lease(world, fcntl.F_RDLCK) is read_lease)
        stop()
    fd = os.open(world, os.O_RDWR)
    import signal
    signal.signal(signal.SIGIO, signal.SIG_IGN)
    fcntl.fcntl(fd, fcntl.F_SETLEASE, fcntl.F_WRLCK)
    start("f3", "hold", "Z:" + world.replace("/", "\\"), "rw", "7")
    seen = told("f3", "OPEN")
    check("a held lease gives the game a sharing violation at once", seen == "OPEN 32", seen)
    os.close(fd)
    stop()
    start("f4", "lock", "Z:" + world.replace("/", "\\"))
    told("f4", "LOCK")
    fd = os.open(world, os.O_RDWR)
    kind, _, at, length, _ = struct.unpack("hhqqi4x", fcntl.fcntl(fd, fcntl.F_GETLK, struct.pack("hhqqi4x", fcntl.F_WRLCK, 0, 0, 0, 0)))
    check("SQLite's lock range is a Linux record lock", (kind, at, length) == (fcntl.F_RDLCK, 0x40000002, 510), (kind, at, length))
    os.close(fd)
    stop()

    # Processes.
    process = start("p1", "sleep", "40")
    told("p1", "START")
    pid, = games()
    exe = os.readlink(f"/proc/{pid}/exe")
    check("the game's image is Wine's loader", exe.endswith("wine64-preloader"), exe)
    check("the game is in its own session", os.getsid(pid) not in (os.getsid(process.pid), os.getsid(0)))
    process.kill()
    process.wait()
    time.sleep(2)
    check("killing the runner leaves the game running", games() == [pid], games())
    second = start("p2", "args", "x")
    ran = told("p2", "END")
    time.sleep(3)
    check("a second run in the prefix ends but its runner waits for the first", ran and second.poll() is None)
    stop()
    if not all(checks):
        sys.exit(1)


def main():
    from test_linux_server import RUNNER, docker, mount
    here = Path(__file__).resolve()
    name = "hub-proton-" + secrets.token_hex(6)
    with tempfile.TemporaryDirectory() as folder:
        # shortcut: needs the MSVC target, add windows-gnu when a Linux runner must build the probe.
        subprocess.run(["rustc", "-O", "--target", "x86_64-pc-windows-msvc", "-C", "target-feature=+crt-static",
                        str(here.parent / "proton-probe/probe.rs"), "-o", str(Path(folder) / "probe.exe")], check=True, timeout=300)
        try:
            docker("run", "-d", "--init", "--network", "none", "--cap-add", "NET_ADMIN", "--memory", "2g", "--cpus", "4",
                   *mount(folder, "/probe"), "--entrypoint", "sleep", RUNNER, "infinity", run_name=name, timeout=900)
            for argv in (["python3", "-c", "import uuid; open('/etc/machine-id', 'w').write(uuid.uuid4().hex)"],
                         ["install", "-d", "-o", "steam", OUT], ["install", "-d", "-m", "1777", "/tmp/.X11-unix"]):
                docker("exec", name, *argv)
            docker("exec", "-d", name, "gosu", "steam", "Xvfb", ":99", "-screen", "0", "640x480x8", "-nolisten", "tcp")
            for user in (["--addresses"], ["--inside"]):
                run = ["docker", "exec", "-i", name, *(["gosu", "steam"] if user == ["--inside"] else []), "python3", "-X", "utf8", "-", *user]
                subprocess.run(run, input=here.read_bytes(), check=True, timeout=540)
        finally:
            subprocess.run(["docker", "rm", "-f", "-v", name], capture_output=True, timeout=60)


if __name__ == "__main__":
    if sys.argv[1:] == ["--inside"]:
        inside()
    elif sys.argv[1:] == ["--addresses"]:
        add_address("10.88.0.1")
        add_address("10.88.0.2")
    else:
        main()
