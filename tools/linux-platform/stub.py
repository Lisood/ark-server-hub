"""Stand-ins for the game, game-run, game-stop and the Hub, for units.py. The game keeps its world in memory,
answers a one-line console and, like ASA under Wine, dies at SIGTERM without saving."""
import grp
import json
import os
import pathlib
import signal
import socket
import subprocess
import sys
import threading
import time

STATE = pathlib.Path("/var/lib/ark-server-hub/games")
HUB_STATE = STATE.parent / "test-hub"
HIDDEN = pathlib.Path("/run/ark-server-hub"), pathlib.Path("/run/dbus")  # empty inside the game unit


def event(name, what):
    folder = HUB_STATE if name == "hub" else STATE / name
    with (folder / "events").open("a") as file:
        file.write(f"{time.time():.3f} {what}\n")


def check_isolation(hub_pid, secret):
    """From inside the game unit: the Hub's state, SECRET in it, its socket and the system bus are out of reach."""
    assert grp.getgrnam("ark-server-hub").gr_gid not in {os.getegid(), *os.getgroups()}
    assert set(STATE.parent.iterdir()) == {STATE}, "game could see the Hub's private state"
    # A separate mount namespace alone doesn't block /proc/<pid>/root.
    root = pathlib.Path(f"/proc/{hub_pid}/root")
    try:
        (root / secret.relative_to("/")).read_bytes()
    except PermissionError:
        pass
    else:
        raise AssertionError("game could read the Hub's private state through procfs")
    for folder in HIDDEN:
        assert not list(folder.iterdir()), f"game could reach {folder}"
    denied = subprocess.run(["systemctl", "--no-ask-password", "--no-block", "start", "ark-hub-weight-normal@a.service"],
                            capture_output=True, text=True, timeout=15)
    assert denied.returncode, "game inherited the Hub's grant"


def game(name):
    folder = STATE / name
    launch = json.loads((folder / "launch.json").read_text())
    if launch.get("check_isolation"):
        check_isolation(launch["hub_pid"], HUB_STATE / "polkit")
        (folder / "isolation").write_text("ok")
    if launch.get("ignore_term"):
        signal.signal(signal.SIGTERM, signal.SIG_IGN)
    if launch.get("child") and not os.fork():
        os.setsid()
        if os.fork():
            os._exit(0)
        (folder / "child").write_text(str(os.getpid()))
        time.sleep(600)
        os._exit(0)
    if wrapper := launch.get("wrapper"):  # the game as a grandchild; "stay" waits for it as game-run must, "leave" does not
        if os.fork():
            game_pid = until_file(folder / "gamepid")
            while wrapper == "stay" and os.path.exists(f"/proc/{game_pid}"):
                time.sleep(0.05)
            time.sleep(0.3)
            os._exit(0)
        os.setsid()
        if os.fork():
            os._exit(0)
    (folder / "gamepid").write_text(str(os.getpid()))
    time.sleep(launch.get("loads", 0))
    world = folder / "world"
    value = int(world.read_text()) if world.exists() else 0
    server = socket.create_server(("127.0.0.1", launch["port"]))
    server.settimeout(0.05)
    event(name, "started " + os.environ.get("INVOCATION_ID", ""))
    if launch.get("eat"):
        time.sleep(1)
        if os.fork() == 0:
            hog = bytearray()
            while True:
                hog += os.urandom(8 << 20)
    while True:
        value += 1
        (folder / "live").write_text(str(value))
        try:
            peer, _ = server.accept()
        except TimeoutError:
            continue
        with peer:
            peer.settimeout(5)
            password, _, command = peer.recv(200).decode().strip().partition(" ")
            if password != launch["password"]:
                continue
            if command == "SaveWorld" and launch.get("never_saves"):
                time.sleep(60)
            if command == "SaveWorld":
                time.sleep(launch.get("save_seconds", 0.2))
                part = folder / "world.part"
                part.write_text(str(value))
                part.replace(world)
                event(name, f"saved {value}")
                peer.sendall(b"World Saved\n")
            elif command == "DoExit":
                peer.sendall(b"Exiting\n")
                event(name, "exited")
                os._exit(0)


def until_file(path):
    while not path.exists() or not path.read_text():
        time.sleep(0.02)
    return int(path.read_text())


CGROUP = pathlib.Path("/sys/fs/cgroup" + pathlib.Path("/proc/self/cgroup").read_text().strip().partition("::")[2])


def others():
    return [int(pid) for pid in (CGROUP / "cgroup.procs").read_text().split() if int(pid) != os.getpid()]


def end_leftovers(launch):
    for signal_number, wait in ((signal.SIGTERM, 0.5), (signal.SIGKILL, 1)):
        if launch.get("keep_leftovers"):
            return
        for pid in others():
            try:
                os.kill(pid, signal_number)
            except ProcessLookupError:
                pass
        end = time.monotonic() + wait
        while others() and time.monotonic() < end:
            time.sleep(0.02)


def stop(name):
    """The game-stop contract: no Hub, no D-Bus, the game is found in the cgroup whatever MAINPID says, leftovers end here."""
    game_pid = int((STATE / name / "gamepid").read_text() or 0)
    result = f"stop main={'yes' if os.environ.get('MAINPID') else '-'} result={os.environ.get('SERVICE_RESULT', '-')} others={len(others())} "
    result += f"populated={(CGROUP / 'cgroup.events').read_text().split()[1]} helper={os.path.realpath(sys.argv[0]).split('/')[3]}"
    if launch_extra := os.environ.get("HELPER_NOTE"):
        result += " note=" + launch_extra
    if STATE.joinpath("ask-systemd").exists():
        run = lambda *args: subprocess.run(["systemctl", "--no-ask-password", *args], capture_output=True, text=True)
        state, late = run("is-system-running"), run("start", "ark-hub-game@late.service")
        state_line = " ".join((state.stdout + state.stderr).splitlines())
        result += f" system={state_line} start={late.returncode}:{late.stderr.strip()[:120]!r}"
    event(name, result)
    launch = json.loads((STATE / name / "launch.json").read_text())
    if launch.get("stop_hangs"):
        time.sleep(600)
    if launch.get("stop_fails"):
        sys.exit(1)
    alive = lambda: game_pid in others()
    if not alive():
        event(name, "already gone")
        end_leftovers(launch)
        return
    if os.environ.get("MAINPID") and os.environ.get("SERVICE_RESULT") == "success":
        event(name, "stop asked for")  # main process and game alive, nothing had failed: a systemctl stop or a shutdown
    deadline = time.monotonic() + launch.get("stop_deadline", 60)
    for command in ("SaveWorld", "DoExit"):
        try:
            with socket.create_connection(("127.0.0.1", launch["port"]), timeout=deadline - time.monotonic()) as peer:
                peer.sendall(f"{launch['password']} {command}\n".encode())
                assert peer.recv(100), f"{command} not answered"
        except ConnectionRefusedError:
            event(name, "not loaded")
            return
        except TimeoutError:
            event(name, "not saved")
            end_leftovers(launch)
            sys.exit(1)
    while alive():
        time.sleep(0.02)
    end_leftovers(launch)
    event(name, "stop done")


def notify(text, *fds):
    with socket.socket(socket.AF_UNIX, socket.SOCK_DGRAM) as out:
        out.connect(os.environ["NOTIFY_SOCKET"])
        socket.send_fds(out, [text.encode()], list(fds))


def polkit_probe():
    # The container's root test driver replaces this file for each call. Nothing
    # under the shared, user-writable game directory can choose a command.
    request = pathlib.Path("/run/ark-test-request")
    answer = HUB_STATE / "result"
    previous = None
    while True:
        time.sleep(0.03)
        if not request.exists() or (previous and os.path.samestat(os.fstat(previous.fileno()), request.stat())):
            continue
        if previous:
            previous.close()
        previous = request.open()
        assert os.fstat(previous.fileno()).st_uid == 0
        done = subprocess.run(json.load(previous), capture_output=True, text=True, timeout=60)
        result = "ok" if not done.returncode else (done.stderr or done.stdout or "failed").strip().splitlines()[0][:110]
        answer.with_suffix(".tmp").write_text(result)
        answer.with_suffix(".tmp").replace(answer)


def hub():
    HUB_STATE.mkdir(exist_ok=True, mode=0o700)
    count = int(os.environ.get("LISTEN_FDS", 0))
    names = os.environ.get("LISTEN_FDNAMES", "").split(":") if count else []
    event("hub", "started fds=" + ",".join(names))
    option = lambda name, default=None: (HUB_STATE / name).read_text() if (HUB_STATE / name).exists() else default
    if code := option("exit"):
        os._exit(int(code))
    time.sleep(float(option("ready_after", 0)))
    if option("child") and not os.fork():
        signal.signal(signal.SIGTERM, lambda *_: event("hub", "child term"))
        (HUB_STATE / "childpid").write_text(str(os.getpid()))
        hog = bytearray()
        while True:
            time.sleep(0.02)
            if option("eat"):
                hog += os.urandom(8 << 20)
    given = {name: socket.socket(fileno=3 + n) for n, name in enumerate(names)}
    web = given.get("ark-server-hub.socket")
    stored = given.get("feed")
    if stored is None and "NOTIFY_SOCKET" in os.environ:
        stored = socket.create_server(("127.0.0.1", 8448))
        notify("FDSTORE=1\nFDNAME=feed", stored.fileno())
    wedge = HUB_STATE / "wedge"

    def term(*_):
        event("hub", "term")
        slow = HUB_STATE / "slow"
        time.sleep(float(slow.read_text()) if slow.exists() else 0)
        event("hub", "gone")
        os._exit(0)
    signal.signal(signal.SIGTERM, term)
    if option("polkit"):
        threading.Thread(target=polkit_probe, daemon=True).start()
    notify("READY=1")
    while True:
        if not wedge.exists():
            notify("WATCHDOG=1")
        if web:
            web.settimeout(0.2)
            try:
                peer, _ = web.accept()
                peer.sendall(os.environ["INVOCATION_ID"].encode())
                peer.close()
            except TimeoutError:
                pass
        else:
            time.sleep(0.2)
        if wedge.exists():
            time.sleep(600)


if __name__ == "__main__":
    if sys.argv[0].endswith("hubd"):
        hub()
    else:
        {"game-run": game, "game-stop": stop}[sys.argv[1]](sys.argv[2])
