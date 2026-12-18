"""systemd, polkit and cgroup facts the Linux port depends on. Runs as root inside a disposable container
whose first process is systemd, started by tools/test_linux_platform.py."""
import contextlib
import grp
import json
import os
import pathlib
import pwd
import re
import shutil
import signal
import socket
import subprocess
import sys
import time

import probe
from probe import expect

HERE = pathlib.Path(__file__).resolve().parent
STATE = pathlib.Path("/var/lib/ark-server-hub/games")
HUB_STATE = STATE.parent / "test-hub"
SYSTEM = pathlib.Path("/etc/systemd/system")
RULES = pathlib.Path("/etc/polkit-1/rules.d")
CASES = {}

PLAN = pathlib.Path("/plan")  # what the driver took from the plan
GAME, HUB, RULE = ((PLAN / name).read_text() for name in ("ark-hub-game@.service", "ark-server-hub.service", "50-ark-server-hub.rules"))
if "ExecStart=" not in HUB:
    HUB += "ExecStart=/opt/ark-server-hub/current/ark-server-hubd\n"
# Only times are shortened, in drop-ins, so every other line is the plan's.
SHORT = {"ark-hub-game@.service": "[Service]\nTimeoutStopSec=20s\n", "plain-game@.service": "[Service]\nTimeoutStopSec=20s\n",
         "ark-server-hub.service": "[Service]\nRestartSec=100ms\nWatchdogSec=3s\nTimeoutStopSec=20s\nFileDescriptorStoreMax=8\n"}
OPT = pathlib.Path("/opt/ark-server-hub")

SOCKET = """[Socket]
ListenStream=127.0.0.1:8447

[Install]
WantedBy=sockets.target
"""

LOG_RULE = """polkit.addRule(function(action, subject) {
    if (subject.user === "arkhub") polkit.log("ASKED " + action.id + " unit=" + action.lookup("unit") + " verb=" + action.lookup("verb"));
});
"""

WEIGHT = """[Service]
Type=oneshot
ExecStart=/usr/bin/systemctl set-property --runtime ark-hub-game@%i.service CPUWeight={weight}
"""


def case(function):
    CASES[function.__name__.replace("_", "-")] = function
    return function


def systemctl(*args, ok=True):
    done = subprocess.run(["systemctl", *args], capture_output=True, text=True, timeout=120)
    if ok and done.returncode:
        raise RuntimeError(f"systemctl {' '.join(args)}: {done.stderr.strip()}")
    return done


def show(unit, *names):
    out = systemctl("show", unit, *(f"-p{name}" for name in names)).stdout
    values = dict(line.split("=", 1) for line in out.splitlines())
    return values if len(names) > 1 else values[names[0]]


def until(check, seconds=15):
    end = time.monotonic() + seconds
    while time.monotonic() < end:
        if value := check():
            return value
        time.sleep(0.05)
    raise AssertionError(f"not within {seconds}s")


def install():
    shutil.rmtree(STATE, ignore_errors=True)
    for version in ("1", "2"):
        for name in ("ark-server-hubctl", "ark-server-hubd"):
            stub = OPT / version / name
            stub.parent.mkdir(parents=True, exist_ok=True)
            stub.write_text("#!/usr/bin/python3 -B\n" + (HERE / "stub.py").read_text())
            stub.chmod(0o755)
    STATE.mkdir(mode=0o700, parents=True)
    shutil.chown(STATE, "arkhub", "arkhub")
    files = {"ark-hub-game@.service": GAME, "ark-server-hub.service": HUB, "ark-server-hub.socket": SOCKET,
             "plain-game@.service": re.sub(r"ExecStop=.*\n", "", GAME)}
    files |= {f"ark-hub-weight-{level}@.service": WEIGHT.format(weight=weight) for level, weight in (("low", 25), ("normal", 100), ("high", 400))}
    for name, text in files.items():
        (SYSTEM / name).write_text(text)
    RULES.mkdir(parents=True, exist_ok=True)
    (RULES / "00-log.rules").write_text(LOG_RULE)
    (RULES / "50-ark-server-hub.rules").write_text(RULE)
    until(lambda: systemctl("is-system-running", ok=False).stdout.strip() in ("running", "degraded"), 60)
    folder = SYSTEM / "polkit.service.d"  # --no-debug hides polkit.log
    folder.mkdir(exist_ok=True)
    (folder / "test.conf").write_text("[Service]\nExecStart=\nExecStart=/usr/lib/polkit-1/polkitd\n")
    systemctl("daemon-reload")
    systemctl("restart", "polkit.service")
    systemctl("start", "ark-server-hub.socket")


def clean():
    pathlib.Path("/run/ark-test-request").unlink(missing_ok=True)
    for pattern in ("ark-hub-game@*", "plain-game@*", "ark-server-hub.service"):
        systemctl("kill", "--signal=KILL", pattern, ok=False)
        systemctl("stop", pattern, ok=False)
    systemctl("start", "ark-server-hub.socket")
    for unit, text in SHORT.items():
        shutil.rmtree(SYSTEM / f"{unit}.d", ignore_errors=True)
        (SYSTEM / f"{unit}.d").mkdir()
        (SYSTEM / f"{unit}.d/00-short.conf").write_text(text)
    current("1")
    if HUB_STATE.exists():
        shutil.rmtree(HUB_STATE)
    for path in STATE.iterdir():
        shutil.rmtree(path) if path.is_dir() else path.unlink()
    systemctl("daemon-reload")
    systemctl("reset-failed", ok=False)


def current(version):
    (OPT / "current").unlink(missing_ok=True)
    if version:
        (OPT / "current").symlink_to(version)


def hub_option(name, value):
    HUB_STATE.mkdir(exist_ok=True, mode=0o700)
    shutil.chown(HUB_STATE, "arkhub", "ark-server-hub")
    (HUB_STATE / name).write_text(str(value))


def drop_in(unit, text):
    folder = SYSTEM / f"{unit}.d"
    folder.mkdir(exist_ok=True)
    (folder / "test.conf").write_text(text)
    systemctl("daemon-reload")


def game(name="a", template="ark-hub-game", wait=True, **launch):
    folder = STATE / name
    folder.mkdir()
    (folder / "launch.json").write_text(json.dumps(dict(port=27020 + len(list(STATE.iterdir())), password="pw", **launch)))
    (folder / "launch.json").chmod(0o600)
    for path in (folder, folder / "launch.json"):
        shutil.chown(path, "arkhub", "arkhub")
    unit = f"{template}@{name}.service"
    systemctl("start", unit)
    if wait:
        until(lambda: number(name, "live") > 3)
    return unit


def number(name, file):
    try:
        folder = HUB_STATE if name == "hub" else STATE / name
        return int((folder / file).read_text() or 0)
    except OSError:
        return 0


def events(name):
    with contextlib.suppress(FileNotFoundError):
        folder = HUB_STATE if name == "hub" else STATE / name
        return [(float(at), what) for at, _, what in (line.partition(" ") for line in (folder / "events").read_text().splitlines())]
    return []


def said(name):
    return [re.sub(r"(started|saved|main=)\s?\w+", r"\1", what) for _, what in events(name)]


def saved(name="a", at_least=1):
    return number(name, "world") >= at_least


def invocation(unit):
    return show(unit, "InvocationID")


def timed(*args):
    began = time.monotonic()
    systemctl(*args)
    return round(time.monotonic() - began, 1)


def hub():
    systemctl("start", "ark-server-hub.service")
    return int(show("ark-server-hub.service", "MainPID"))


@case
def default_stop_loses_the_world():
    """RUN-3: without ExecStop a stop is SIGTERM at once."""
    unit = game(template="plain-game")
    seconds = timed("stop", unit)
    return expect(dict(saved=saved(), seconds=seconds, result=show(unit, "Result")), saved=False)


def stop_with_hub(state):
    unit = game()
    if state != "absent":
        pid = hub()
        if state == "hung":
            os.kill(pid, signal.SIGSTOP)
    marker = number("a", "live")
    seconds = timed("stop", unit)
    seen = dict(saved=saved(at_least=marker), seconds=seconds, **show(unit, "ActiveState", "Result"), events=said("a"))
    return expect(seen, saved=True, ActiveState="inactive", Result="success")


for hub_state in ("up", "hung", "absent"):
    CASES[f"execstop-saves-hub-{hub_state}"] = lambda state=hub_state: stop_with_hub(state)


@case
def stop_after_the_game_left():
    """RUN-3: ExecStop also runs when the game ended by itself or was told to by the Hub, with no main process."""
    unit = game()
    subprocess.run([sys.executable, "-c", "import socket,sys; s=socket.create_connection(('127.0.0.1', int(sys.argv[1]))); s.sendall(b'pw DoExit\\n'); s.recv(9)",
                    str(json.loads((STATE / "a/launch.json").read_text())["port"])], check=True, timeout=10)
    until(lambda: show(unit, "ActiveState") == "inactive")
    return expect(dict(**show(unit, "Result"
                             , "ActiveState"), events=said("a")[1:]), Result="success", events=["exited", "stop main=- result=success others=0 populated=1 helper=1", "already gone"])


@case
def stop_while_loading():
    """A stop while the game loads: the helper returns 0, SIGTERM follows and counts as a clean end."""
    unit = game(wait=False, loads=10)
    time.sleep(0.5)
    seconds = timed("stop", unit)
    return expect(dict(seconds=seconds, **show(unit, "Result", "ActiveState")), Result="success", ActiveState="inactive")


def dependency(setting, action):
    text = f"[Unit]\n{setting}=ark-server-hub.service\n" if setting != "After" else "[Unit]\n"
    hub()
    drop_in("ark-hub-game@.service", text)
    unit = game()
    before = invocation(unit)
    if action == "crash":
        systemctl("kill", "--signal=KILL", "ark-server-hub.service")
        time.sleep(1.5)
    else:
        systemctl(action, "ark-server-hub.service")
    time.sleep(0.3)
    state = show(unit, "ActiveState")
    return "untouched" if state == "active" and invocation(unit) == before else "restarted" if state == "active" else "stopped"


@case
def hub_dependencies():
    """RUN-3: which unit settings take the games down with the Hub."""
    seen = {}
    for setting in ("After", "Wants", "Requires", "PartOf", "BindsTo"):
        for action in ("restart", "stop", "crash"):
            seen[f"{setting}-{action}"] = dependency(setting, action)
            clean()
    for setting in ("After", "Wants"):
        expect(seen, **{f"{setting}-{action}": "untouched" for action in ("restart", "stop", "crash")})
    for setting in ("Requires", "PartOf", "BindsTo"):
        assert seen[f"{setting}-restart"] != "untouched" and seen[f"{setting}-stop"] == "stopped", seen
    return seen


@case
def parallel_stop():
    for name in "abc":
        game(name, save_seconds=2)
    seconds = timed("stop", *(f"ark-hub-game@{name}.service" for name in "abc"))
    assert seconds < 4, seconds
    return dict(seconds=seconds, saved=[saved(name) for name in "abc"])


@case
def stop_timeouts_add_up():
    """RUN-3: TimeoutStopSec is spent once for ExecStop and again for SIGTERM, so 15 min can become 30."""
    drop_in("ark-hub-game@.service", "[Service]\nTimeoutStopSec=2s\nTimeoutStopFailureMode=terminate\n")
    unit = game(stop_hangs=True, ignore_term=True)
    both = timed("stop", unit)
    result = show(unit, "Result")
    clean()
    drop_in("ark-hub-game@.service", "[Service]\nTimeoutStopSec=2s\nTimeoutStopFailureMode=terminate\n")
    quick = timed("stop", game(stop_hangs=True))
    clean()
    drop_in("ark-hub-game@.service", "[Service]\nTimeoutStopSec=2s\n")
    kill = timed("stop", game(stop_hangs=True, ignore_term=True))
    seen = dict(execstop_and_term_hang=both, only_execstop_hangs=quick, failure_mode_kill=kill, result=result, saved=saved())
    assert 3.8 <= both <= 5.5 and quick < 3.5 and kill < 3.5 and result == "timeout" and not seen["saved"], seen
    return seen


@case
def failed_execstop():
    """RUN-3: an ExecStop that fails is followed by SIGTERM at once: the world is lost."""
    unit = game(stop_fails=True)
    seconds = timed("stop", unit)
    return expect(dict(seconds=seconds, saved=saved(), **show(unit, "Result", "ActiveState")), saved=False, ActiveState="failed")


@case
def stop_timeout_extended_by_job():
    """A second stop of the same unit waits for the first; a cancelled caller does not cancel the save."""
    unit = game(save_seconds=2)
    first = subprocess.Popen(["systemctl", "stop", unit])
    time.sleep(0.5)
    first.kill()
    first.wait()
    marker = timed("stop", unit)
    return expect(dict(waited=marker, saved=saved(), runs=sum("stop main" in what for what in said("a"))), saved=True, runs=1)


@case
def crash():
    """RUN-3: a game that dies stays down and takes its leftovers with it. ExecStop does not run."""
    unit = game(child=True)
    child = until(lambda: number("a", "child"))
    parent = int(pathlib.Path(f"/proc/{child}/stat").read_text().rsplit(")", 1)[1].split()[1])
    os.kill(int(show(unit, "MainPID")), signal.SIGKILL)
    until(lambda: show(unit, "ActiveState") == "failed")
    time.sleep(0.5)
    seen = dict(reparented_to=parent, child_gone=not os.path.exists(f"/proc/{child}"), **show(unit, "ActiveState", "Result", "NRestarts"), events=said("a")[1:])
    return expect(seen, reparented_to=1, child_gone=True, ActiveState="failed", Result="signal", NRestarts="0", events=[])


@case
def stubborn_leftover():
    """RUN-3: after a good save a leftover that ignores SIGTERM holds the stop for all of TimeoutStopSec, unless the
    helper ends leftovers itself."""
    seen = {}
    for keep in (True, False):
        clean()
        drop_in("ark-hub-game@.service", "[Service]\nTimeoutStopSec=3s\n")
        unit = game(child=True, ignore_term=True, keep_leftovers=keep)
        seconds = timed("stop", unit)
        seen["kept" if keep else "ended"] = dict(seconds=seconds, saved=saved(), Result=show(unit, "Result"))
    expect(seen["kept"], saved=True, Result="timeout")
    expect(seen["ended"], saved=True, Result="success")
    assert seen["kept"]["seconds"] > 2.8 > seen["ended"]["seconds"], seen
    return seen


@case
def core_dumps():
    """DAT-9: LimitCORE=0 does not stop a piped core_pattern (apport, systemd-coredump, WSL), 1 does. The 0 half would
    leave a dump on the machine under test, so only the working setting is run."""
    unit = game()
    os.kill(int(show(unit, "MainPID")), signal.SIGABRT)
    until(lambda: show(unit, "ActiveState") == "failed")
    return expect(dict(show(unit, "Result", "ExecMainStatus"), core_pattern=pathlib.Path("/proc/sys/kernel/core_pattern").read_text().strip()), Result="signal")


@case
def stop_takes_a_reparented_child():
    unit = game(child=True)
    child = until(lambda: number("a", "child"))
    systemctl("stop", unit)
    return expect(dict(saved=saved(), child_gone=not os.path.exists(f"/proc/{child}")), saved=True, child_gone=True)


def oom(policy):
    drop_in("ark-hub-game@.service", f"[Service]\nOOMPolicy={policy}\nMemoryMax=120M\nMemorySwapMax=0\n")
    unit = game(eat=True, wait=False)
    until(lambda: "oom_kill 1" in pathlib.Path(f"/sys/fs/cgroup{show(unit, 'ControlGroup') or '/none'}/memory.events").read_text()
          if show(unit, "ControlGroup") and os.path.exists(f"/sys/fs/cgroup{show(unit, 'ControlGroup')}/memory.events") else show(unit, "Result") == "oom-kill", 30)
    time.sleep(1)
    return dict(**show(unit, "ActiveState", "Result"), saved=saved(), events=said("a")[1:])


@case
def oom_of_a_helper():
    """RUN-4: with OOMPolicy=stop a helper killed for memory stops the game through ExecStop, so it saves. kill does not."""
    seen = {}
    for policy in ("stop", "continue", "kill"):
        seen[policy] = oom(policy)
        clean()
    assert seen["stop"]["ActiveState"] == "failed" and seen["stop"]["saved"] and not seen["kill"]["saved"] and seen["continue"]["ActiveState"] == "active", seen
    return seen


@case
def unit_properties():
    """RUN-4, DAT-8, DAT-9: what a system unit accepts and applies."""
    unit = game()
    pid = show(unit, "MainPID")
    group = pathlib.Path("/sys/fs/cgroup" + show(unit, "ControlGroup"))
    limits = pathlib.Path(f"/proc/{pid}/limits").read_text()
    seen = dict(show(unit, "UMask", "LimitCORE", "OOMPolicy", "ManagedOOMPreference", "Restart", "KillMode", "StartLimitIntervalUSec"),
                core=re.search(r"core file size\s+(\S+)", limits)[1], new_file_mode=oct((STATE / "a/live").stat().st_mode & 0o777),
                cgroup_owner=group.stat().st_uid, oomd_avoid=os.getxattr(group, "user.oomd_avoid").decode(),
                default_umask=show("plain-game@x.service", "UMask"), core_pattern=pathlib.Path("/proc/sys/kernel/core_pattern").read_text().split()[0])
    return expect(seen, UMask="0077", LimitCORE="1", core="1", new_file_mode="0o600", cgroup_owner=0, oomd_avoid="1", ManagedOOMPreference="avoid", OOMPolicy="stop")


@case
def default_umask():
    """DAT-8: what a system unit without UMask= creates."""
    out = subprocess.run(["systemd-run", "--wait", "--pipe", "--quiet", "sh", "-c", "umask; touch /var/tmp/u; stat -c %a /var/tmp/u"], capture_output=True, text=True, timeout=30).stdout.split()
    return expect(dict(umask=out[0], mode=out[1]), umask="0022", mode="644")


@case
def unit_secrets_are_public():
    """DAT-9: any user reads a unit's environment and command line over D-Bus."""
    subprocess.run(["systemd-run", "--quiet", "--unit=canary", "-p", "Environment=TOKEN=canary-env", "sleep", "20"], check=True, timeout=30)
    seen = subprocess.run(["runuser", "-u", "other", "--", "systemctl", "show", "canary", "-pEnvironment", "-pExecStart"], capture_output=True, text=True, timeout=30).stdout
    systemctl("stop", "canary.service")
    return expect(dict(environment="canary-env" in seen, command="argv[]=/usr/bin/sleep 20" in seen), environment=True, command=True)


@case
def watchdog():
    """RUN-14: a hung Hub is restarted and the game never notices."""
    hub()
    unit = game()
    before, hub_before = invocation(unit), invocation("ark-server-hub.service")
    (HUB_STATE / "wedge").write_text("now")
    began, since = time.monotonic(), time.time()
    until(lambda: show("ark-server-hub.service", "NRestarts") == "1" or None, 20)
    seconds = round(time.monotonic() - began, 1)
    (HUB_STATE / "wedge").unlink()
    result = show("ark-server-hub.service", "NRestarts", "ActiveState")
    journal = subprocess.run(["journalctl", "-u", "ark-server-hub", f"--since=@{since:.3f}", "-o", "cat"], capture_output=True, text=True).stdout
    return expect(dict(seconds=seconds, game_same=invocation(unit) == before and show(unit, "ActiveState") == "active", hub_changed=invocation("ark-server-hub.service") != hub_before,
                       signal=next((line for line in journal.splitlines() if "Watchdog" in line), ""), killed=next((line for line in journal.splitlines() if "code=" in line), ""), **result), game_same=True, hub_changed=True, killed="ark-server-hub.service: Main process exited, code=killed, status=9/KILL")


@case
def hub_stop_waits_for_its_work():
    """HST-13: a restart is held until the Hub has finished, within TimeoutStopSec; after it SIGKILL."""
    hub()
    (HUB_STATE / "slow").write_text("2")
    held = timed("restart", "ark-server-hub.service")
    order = [what.split()[0] for _, what in events("hub")][-4:]
    drop_in("ark-server-hub.service", "[Service]\nTimeoutStopSec=1s\n")
    (HUB_STATE / "slow").write_text("30")
    cut = timed("restart", "ark-server-hub.service")
    last = [what.split()[0] for _, what in events("hub")][-2:]
    (HUB_STATE / "slow").unlink()
    assert held >= 2 and order == ["started", "term", "gone", "started"] and cut < 5 and last == ["term", "started"], (held, order, cut, last)
    return dict(held=held, order=order, cut_short=cut, last=last)


@case
def descriptors_survive_a_hub_restart():
    """Port ownership: socket activation holds a port through a stop, the descriptor store only through a restart."""
    hub()
    web = lambda: socket.create_connection(("127.0.0.1", 8447), timeout=10)
    with web() as peer:
        first = peer.recv(99)
    (HUB_STATE / "slow").write_text("1.5")
    restart = subprocess.Popen(["systemctl", "restart", "ark-server-hub.service"])
    time.sleep(0.5)
    queued = web()  # while the old Hub is on its way out
    restart.wait(30)
    second = queued.recv(99)
    queued.close()
    (HUB_STATE / "slow").unlink()
    until(lambda: events("hub")[-1][1].startswith("started"))
    after_restart = events("hub")[-1][1]
    systemctl("stop", "ark-server-hub.service")
    stored = show("ark-server-hub.service", "NFileDescriptorStore")
    free = probe.outcome(lambda: socket.create_server(("127.0.0.1", 8448)).close())
    hub()
    return expect(dict(client_held_through_restart=bool(first and second and first != second), after_restart=after_restart, stored_after_stop=stored, feed_port_after_stop=free,
                       after_stop_start=events("hub")[-1][1], preserve=show("ark-server-hub.service", "FileDescriptorStorePreserve")),
                  client_held_through_restart=True, stored_after_stop="0", feed_port_after_stop="ok",
                  after_restart="started fds=ark-server-hub.socket,feed", after_stop_start="started fds=ark-server-hub.socket")


def as_hub(*args):
    # Only processes of the actual Hub service can exercise the installed rule.
    request = pathlib.Path("/run/ark-test-request")
    answer = HUB_STATE / "result"
    answer.unlink(missing_ok=True)
    request.with_suffix(".tmp").write_text(json.dumps(args))
    request.with_suffix(".tmp").replace(request)
    until(answer.exists, 65)
    return answer.read_text()


def start_authorized_hub():
    hub_option("polkit", 1)
    hub()


@case
def polkit_rule():
    """RUN-11: the service alone starts, stops, kills and resets its own template."""
    start_authorized_hub()
    unit = game(check_isolation=True, hub_pid=int(show("ark-server-hub.service", "MainPID")))
    assert (STATE / "a/isolation").read_text() == "ok"
    systemctl("stop", unit)
    (SYSTEM / "bystander.service").write_text("[Service]\nExecStart=/usr/bin/sleep 600\n")
    systemctl("daemon-reload")
    systemctl("start", "bystander.service")
    ctl = lambda *args: as_hub("systemctl", "--no-ask-password", *args)
    call = lambda *args: as_hub("busctl", "call", "org.freedesktop.systemd1", "/org/freedesktop/systemd1", "org.freedesktop.systemd1.Manager", *args)
    allowed = {"start": ctl("start", unit)}
    until(lambda: show(unit, "ActiveState") == "active")
    time.sleep(0.5)
    allowed["kill"] = ctl("kill", "--signal=KILL", unit)
    until(lambda: show(unit, "ActiveState") == "failed")
    allowed["reset_failed"] = ctl("reset-failed", unit)
    allowed["start_again"] = ctl("start", unit)
    time.sleep(0.5)
    allowed["stop"] = ctl("stop", unit)
    allowed["weight"] = ctl("start", "ark-hub-weight-high@a.service")
    refused = {"restart": ctl("restart", unit), "reload": ctl("reload", unit), "set_property": ctl("set-property", "--runtime", unit, "MemoryMax=1G"), "clean": ctl("clean", unit), "freeze": ctl("freeze", unit),
               "reset_all": ctl("reset-failed"), "other_start": ctl("start", "bystander.service"), "other_stop": ctl("stop", "bystander.service"), "other_kill": ctl("kill", "bystander.service"),
               "hub_stop": ctl("stop", "ark-server-hub.service"), "glob": ctl("stop", "bystander*"), "slice": ctl("stop", "system.slice"), "poweroff": ctl("start", "poweroff.target"),
               "odd_instance": ctl("start", r"ark-hub-game@..\x2fx.service"), "template_lookalike": ctl("start", "ark-hub-game@a.socket"),
               "transient": as_hub("systemd-run", "--no-ask-password", "--quiet", "--system", "id"), "transient_lookalike": as_hub("systemd-run", "--no-ask-password", "--quiet", "--system", "--unit=ark-hub-game@evil.service", "id"),
               "daemon_reload": ctl("daemon-reload"), "enable": ctl("enable", unit), "mask": ctl("mask", unit), "set_environment": ctl("set-environment", "A=b"),
               "drop_in": as_hub("mkdir", "/etc/systemd/system/ark-hub-game@.service.d"), "run_drop_in": as_hub("mkdir", "-p", "/run/systemd/system/ark-hub-game@.service.d")}
    outside = subprocess.run(["runuser", "-u", "arkhub", "--", "systemctl", "--no-ask-password", "start", unit],
                             capture_output=True, text=True, timeout=30)
    assert outside.returncode, "a process outside ark-server-hub.service inherited its grant"
    # A job mode is not part of what polkit is asked: flush cancels every queued job on the host.
    (SYSTEM / "queued.service").write_text("[Unit]\nAfter=slow.service\n[Service]\nType=oneshot\nExecStart=/usr/bin/true\n")
    (SYSTEM / "slow.service").write_text("[Service]\nType=oneshot\nExecStart=/usr/bin/sleep 30\n")
    systemctl("daemon-reload")
    systemctl("start", "--no-block", "slow.service", "queued.service")
    time.sleep(0.3)
    jobs = lambda: len(systemctl("list-jobs", "--no-legend").stdout.splitlines())
    flush = dict(before=jobs(), call=call("StartUnit", "ss", unit, "flush"), after=jobs())
    systemctl("kill", "--signal=KILL", "slow.service", ok=False)
    systemctl("stop", unit, ok=False)
    modes = {mode: call("StartUnit", "ss", unit, mode) for mode in ("fail", "replace-irreversibly", "isolate")}
    systemctl("stop", unit, ok=False)
    stranger = subprocess.run(["runuser", "-u", "other", "--", "systemctl", "--no-ask-password", "start", unit], capture_output=True, text=True).returncode
    journal = subprocess.run(["journalctl", "-b", "-o", "cat", "-n", "400"], capture_output=True, text=True).stdout
    asked = sorted(set(re.findall(r"ASKED org\.freedesktop\.systemd1\.(.*)", journal)))
    seen = dict(allowed=allowed, refused=refused, job_modes=modes, flush=flush, stranger=stranger, bystander=show("bystander.service", "ActiveState"), asked=asked,
                no_pkla=not os.path.exists("/etc/polkit-1/localauthority"))
    systemctl("stop", "bystander.service")
    assert all(value == "ok" for value in allowed.values()) and not any(value == "ok" for value in refused.values()) and stranger and seen["bystander"] == "active", seen
    return seen


@case
def cpu_weight():
    """RUN-13: CPUWeight ranks maps, nice does so only while no unit has a weight, and a static root unit changes it live for the account."""
    def share(one, two, *, live=False):
        for name, options in (("busy1", one), ("busy2", two)):
            # BindsTo nothing, one CPU, so that the two compete
            subprocess.run(["systemd-run", "--quiet", f"--unit={name}", "-p", "AllowedCPUs=0", *options, "sh", "-c", "taskset -c 0 sh -c 'while :; do :; done'"], check=True, timeout=30)
        time.sleep(0.5)
        usage = lambda name: int(re.search(r"usage_usec (\d+)", pathlib.Path("/sys/fs/cgroup" + show(f"{name}.service", "ControlGroup"), "cpu.stat").read_text())[1])
        before = usage("busy1"), usage("busy2")
        time.sleep(4)
        used = usage("busy1") - before[0], usage("busy2") - before[1]
        systemctl("stop", "busy1.service", "busy2.service")
        return round(used[0] / max(used[1], 1), 1)
    seen = dict(equal=share([], []), weight=share(["-p", "CPUWeight=400"], ["-p", "CPUWeight=100"]), nice_no_weight=share(["-p", "Nice=0"], ["-p", "Nice=10"]),
                nice_with_weight=share(["-p", "Nice=0", "-p", "CPUWeight=100"], ["-p", "Nice=10", "-p", "CPUWeight=100"]))
    start_authorized_hub()
    unit = game()
    group = pathlib.Path("/sys/fs/cgroup" + show(unit, "ControlGroup"), "cpu.weight")
    seen["asked"] = as_hub("systemctl", "--no-ask-password", "start", "ark-hub-weight-high@a.service")
    seen["live_weight"] = group.read_text().strip() if group.exists() else None
    seen["invocation_same"] = show(unit, "ActiveState") == "active"
    systemctl("stop", unit)
    systemctl("start", unit)
    time.sleep(0.3)
    group = pathlib.Path("/sys/fs/cgroup" + show(unit, "ControlGroup"), "cpu.weight")
    seen["after_restart"] = group.read_text().strip() if group.exists() else "controller off"
    seen["reset"] = as_hub("systemctl", "--no-ask-password", "start", "ark-hub-weight-normal@a.service")
    seen["dropped_after"] = group.read_text().strip()
    assert 0.7 < seen["equal"] < 1.4 and 2.5 < seen["weight"] < 6 and 0.7 < seen["nice_with_weight"] < 1.4 and seen["nice_no_weight"] > 3 and seen["live_weight"] == seen["after_restart"] == "400", seen
    assert seen["dropped_after"] == "100", seen
    return seen


@case
def page_cache():
    """RUN-13, NET-13: page cache counts in memory.current, not in the process's resident memory."""
    big = pathlib.Path("/var/tmp/big")
    with big.open("wb") as file:
        file.truncate(300 << 20)
    subprocess.run(["systemd-run", "--quiet", "--unit=reader", "-p", "MemoryAccounting=yes", "python3", "-c",
                    "import time\nfor turn in range(3):\n with open('/var/tmp/big','rb',0) as f:\n  while f.read(1<<20): pass\nopen('/var/tmp/read','w').close()\ntime.sleep(60)"], check=True, timeout=30)
    until(lambda: os.path.exists("/var/tmp/read"), 30)
    group = pathlib.Path("/sys/fs/cgroup" + show("reader.service", "ControlGroup"))
    memory = dict(line.split() for line in (group / "memory.stat").read_text().splitlines())
    status = pathlib.Path(f"/proc/{show('reader.service', 'MainPID')}/status").read_text()
    mib = lambda value: int(value) >> 20
    seen = dict(current=mib((group / "memory.current").read_text()), anon=mib(memory["anon"]), inactive_file=mib(memory["inactive_file"]), active_file=mib(memory["active_file"]),
                minus_inactive=mib((group / "memory.current").read_text()) - mib(memory["inactive_file"]), rss=int(re.search(r"VmRSS:\s+(\d+)", status)[1]) >> 10,
                rss_parts_kib={key: int(re.search(rf"Rss{key}:\s+(\d+)", status)[1]) for key in ("Anon", "File", "Shmem")})
    systemctl("stop", "reader.service")
    for path in (big, pathlib.Path("/var/tmp/read")):
        path.unlink()
    assert seen["current"] > 250 and seen["rss"] < 60, seen
    return seen


@case
def user_manager_facts():
    """RUN-4: what the package's own files say about per-user services, shutdown and memory pressure."""
    text = "".join(path.read_text() for path in (pathlib.Path("/usr/lib/systemd/system/user@.service"), *sorted(pathlib.Path("/usr/lib/systemd/system").glob("user@*.service.d/*.conf"))))
    seen = {key: re.findall(rf"^{key}=(.*)", text, re.M) for key in ("TimeoutStopSec", "Delegate", "OOMScoreAdjust", "KillMode")}
    seen["oomd"] = {str(path): re.findall(r"^ManagedOOM.*", path.read_text(), re.M) for path in pathlib.Path("/usr/lib/systemd/system").glob("*.d/*oomd*")}
    seen["reboot"] = re.findall(r"^JobTimeout.*", pathlib.Path("/usr/lib/systemd/system/reboot.target").read_text(), re.M)
    seen["poweroff"] = re.findall(r"^JobTimeout.*", pathlib.Path("/usr/lib/systemd/system/poweroff.target").read_text(), re.M)
    uid = pwd.getpwnam("other").pw_uid
    seen["linger_default"] = "lingering" if os.path.exists("/var/lib/systemd/linger/other") else "off"
    seen["polkit_linger"] = re.findall(r"<allow_any>(.*?)</allow_any>", pathlib.Path("/usr/share/polkit-1/actions/org.freedesktop.login1.policy").read_text().split("set-self-linger")[1])[:1]
    systemctl("start", f"user@{uid}.service")
    seen["running"] = show(f"user@{uid}.service", "TimeoutStopUSec", "OOMScoreAdjust", "Delegate", "DelegateControllers")
    # A user unit that asks for a minute to stop is cut with the manager that runs it.
    user = ("runuser", "-u", "other", "--", "env", f"XDG_RUNTIME_DIR=/run/user/{uid}")
    until(lambda: os.path.exists(f"/run/user/{uid}/systemd/private"))
    subprocess.run([*user, "systemd-run", "--user", "--quiet", "--unit=save", "-p", "TimeoutStopSec=60", "-p", "ExecStop=/usr/bin/sleep 20", "sleep", "100"], check=True, timeout=30)
    seen["user_unit_cut_after"] = timed("stop", f"user@{uid}.service")
    assert 4 < seen["user_unit_cut_after"] < 9, seen
    seen["systemd"] = subprocess.run(["systemctl", "--version"], capture_output=True, text=True).stdout.splitlines()[0]
    expect(seen["running"], TimeoutStopUSec="5s")
    return expect(seen, TimeoutStopSec=["120s", "5"])


def micros(text):
    units = {"us": 1, "ms": 1e3, "s": 1e6, "min": 6e7, "h": 3.6e9, "": 1e6}
    return sum(float(n) * units[u] for n, u in re.findall(r"([\d.]+)(us|ms|min|s|h|)", text))


@case
def plan_text():
    """The plan's units load with no warning and systemd holds exactly the values written there."""
    for unit in SHORT:
        shutil.rmtree(SYSTEM / f"{unit}.d")
    systemctl("daemon-reload")
    hub()  # systemd fills in some values only at a start
    warnings = subprocess.run(["systemd-analyze", "verify", "ark-hub-game@a.service", "ark-server-hub.service"], capture_output=True, text=True, timeout=60)
    seen, wrong = {}, {}
    for unit, text in (("ark-hub-game@a.service", GAME), ("ark-server-hub.service", HUB)):
        for key, value in re.findall(r"^(\w+)=(.*)$", text, re.M):
            # Check the effective mounts below. Their D-Bus properties are tuples.
            if key in ("ExecStart", "ExecStop", "Description", "TemporaryFileSystem", "BindPaths"):
                continue
            time_value = key.endswith("Sec")
            held = show(unit, key[:-3] + "USec" if time_value else {"Sockets": "TriggeredBy"}.get(key, key))
            held = signal.Signals(int(held)).name if key == "WatchdogSignal" else held
            same = micros(held) == micros(value) if time_value else set(value.split()) <= set(held.split())
            seen[f"{unit[:8]} {key}"] = held
            if not same:
                wrong[f"{unit} {key}"] = (held, value)
    unit = game()
    root = pathlib.Path(f"/proc/{show(unit, 'MainPID')}/root")
    for folder in (STATE.parent, pathlib.Path("/run/ark-server-hub"), pathlib.Path("/run/dbus")):
        assert not folder.samefile(root / folder.relative_to("/")), folder
    assert STATE.samefile(root / STATE.relative_to("/"))
    limits = pathlib.Path(f"/proc/{show(unit, 'MainPID')}/limits").read_text()
    seen["open files"] = re.search(r"Max open files\s+(\d+)\s+(\d+)", limits).groups()
    seen["verify"] = (warnings.returncode, (warnings.stdout + warnings.stderr).strip())
    folder = pathlib.Path("/run/ark-server-hub").stat()
    seen["socket folder"] = (pwd.getpwuid(folder.st_uid).pw_name, grp.getgrgid(folder.st_gid).gr_name, oct(folder.st_mode & 0o7777))
    assert not wrong and seen["verify"] == (0, "") and seen["open files"] == ("524288", "524288"), (wrong, seen)
    assert seen["socket folder"] == ("arkhub", "ark-server-hub", "0o750"), seen
    return dict(checked=len(seen) - 3, **{key: seen[key] for key in ("open files", "verify", "socket folder")})


@case
def hub_kill_mode():
    """KillMode=mixed: a child of the Hub gets no SIGTERM and lives until the Hub is gone, then SIGKILL."""
    hub_option("child", 1)
    hub_option("slow", 1.5)
    hub()
    child = until(lambda: number("hub", "childpid"))
    stopping = subprocess.Popen(["systemctl", "stop", "ark-server-hub.service"])
    time.sleep(1)
    during = os.path.exists(f"/proc/{child}")
    stopping.wait(20)
    return expect(dict(during=during, after=os.path.exists(f"/proc/{child}"), term="child term" in said("hub"), Result=show("ark-server-hub.service", "Result")), during=True, after=False, term=False, Result="success")


@case
def hub_restart_codes():
    """Codes 64 to 67 stay down, others come back after RestartSec. So does a 0 before READY=1, as that is a protocol failure."""
    drop_in("ark-server-hub.service", "[Service]\nRestartSec=" + re.search(r"^RestartSec=(.*)", HUB, re.M)[1] + "\n")
    systemctl("stop", "ark-server-hub.socket")
    seen = {}
    for code in (64, 65, 66, 67, 0, 1, 63):
        systemctl("reset-failed", "ark-server-hub.service", ok=False)
        hub_option("exit", code)
        systemctl("start", "--no-block", "ark-server-hub.service")
        time.sleep(1)
        seen[code] = show("ark-server-hub.service", "ActiveState", "SubState")["SubState"]
        systemctl("stop", "ark-server-hub.service")
    (HUB_STATE / "exit").unlink()
    systemctl("start", "ark-server-hub.service")
    since = time.monotonic()
    systemctl("kill", "--signal=KILL", "ark-server-hub.service")
    until(lambda: show("ark-server-hub.service", "ActiveState") == "active" and show("ark-server-hub.service", "NRestarts") == "1")
    seen["back_after"] = round(time.monotonic() - since, 1)
    assert all(seen[code] == "failed" for code in (64, 65, 66, 67)) and seen[0] == seen[1] == seen[63] == "auto-restart" and 4.9 < seen["back_after"] < 7, seen
    return seen


@case
def hub_child_oom():
    """OOMPolicy=continue: a child of the Hub killed for memory leaves the Hub up."""
    drop_in("ark-server-hub.service", "[Service]\nMemoryMax=120M\nMemorySwapMax=0\n")
    hub_option("child", 1)
    pid = hub()
    child = until(lambda: number("hub", "childpid"))
    hub_option("eat", 1)
    until(lambda: not os.path.exists(f"/proc/{child}") or pathlib.Path(f"/proc/{child}/stat").read_text().split()[2] == "Z", 20)
    time.sleep(0.5)
    kills = pathlib.Path("/sys/fs/cgroup" + show("ark-server-hub.service", "ControlGroup"), "memory.events").read_text()
    return expect(dict(oom_kill="oom_kill 1" in kills, same_hub=int(show("ark-server-hub.service", "MainPID")) == pid, ActiveState=show("ark-server-hub.service", "ActiveState")), oom_kill=True, same_hub=True, ActiveState="active")


@case
def game_start_before_ready():
    """After= makes a game start wait while the Hub's own start is under way, and only then."""
    hub_option("ready_after", 3)
    systemctl("start", "--no-block", "ark-server-hub.service")
    time.sleep(0.5)
    before = time.monotonic()
    first = game("a", wait=False)
    waited = round(time.monotonic() - before, 1)
    before = time.monotonic()
    game("b", wait=False)
    after = round(time.monotonic() - before, 1)
    assert 1.5 < waited < 4 and after < 1 and show(first, "ActiveState") == "active", (waited, after)
    return dict(before_ready=waited, after_ready=after)


@case
def stop_results():
    """How an end looks to the Hub. Result alone does not tell an asked-for stop from a game that left by itself."""
    def look(end, **launch):
        clean()
        unit = game(**launch)
        end(unit, number("a", "gamepid"))
        until(lambda: show(unit, "ActiveState") in ("inactive", "failed"))
        return f"{show(unit, 'Result')} note={'stop asked for' in said('a')} saved={saved()}"

    def leave(_, __):
        with socket.create_connection(("127.0.0.1", json.loads((STATE / "a/launch.json").read_text())["port"])) as peer:
            peer.sendall(b"pw DoExit\n")
            peer.recv(9)
    stop = lambda unit, _: systemctl("stop", unit, ok=False)
    seen = dict(admin_stop=look(stop), game_leaves=look(leave), game_leaves_wrapped=look(leave, wrapper="stay"), killed=look(lambda _, pid: os.kill(pid, signal.SIGKILL)),
                sigterm_by_hand=look(lambda _, pid: os.kill(pid, signal.SIGTERM)), killed_wrapped=look(lambda _, pid: os.kill(pid, signal.SIGKILL), wrapper="stay"),
                helper_gave_up=look(stop, never_saves=True, stop_deadline=1), helper_gave_up_and_killed=look(stop, never_saves=True, stop_deadline=1, ignore_term=True))
    drop = "[Service]\nMemoryMax=120M\nMemorySwapMax=0\n"
    clean()
    drop_in("ark-hub-game@.service", drop)
    unit = game(eat=True, wait=False)
    until(lambda: show(unit, "ActiveState") in ("inactive", "failed"), 30)
    seen["oom"] = f"{show(unit, 'Result')} note={'stop asked for' in said('a')} saved={saved()}"
    return expect(seen, admin_stop="success note=True saved=True", game_leaves="success note=False saved=False", killed="signal note=False saved=False",
                  sigterm_by_hand="success note=False saved=False", helper_gave_up="exit-code note=True saved=False", killed_wrapped="success note=False saved=False",
                  helper_gave_up_and_killed="signal note=True saved=False", oom="oom-kill note=False saved=True")


@case
def game_run_must_stay():
    """With the default ExitType the unit ends with its main process: the helper saves the game that is left and it ends."""
    seen = {}
    unit = game(wrapper="leave", wait=False)
    until(lambda: show(unit, "ActiveState") in ("inactive", "failed"))
    pid = number("a", "gamepid")
    seen["left"] = dict(show(unit, "ActiveState", "Result"), game_up=os.path.exists(f"/proc/{pid}"), saved=saved())
    clean()
    unit = game(wrapper="stay")
    time.sleep(1)
    seen["stayed"] = show(unit, "ActiveState")
    seen["main_is_game"] = int(show(unit, "MainPID")) == number("a", "gamepid")
    os.kill(int(show(unit, "MainPID")), signal.SIGKILL)
    until(lambda: show(unit, "ActiveState") == "failed")
    seen["wrapper_killed"] = dict(Result=show(unit, "Result"), game_up=os.path.exists(f"/proc/{number('a', 'gamepid')}"), saved=saved())
    clean()
    unit = game(wrapper="stay")
    systemctl("stop", unit)
    seen["stop"] = dict(Result=show(unit, "Result"), saved=saved())
    assert not seen["left"]["game_up"] and seen["stayed"] == "active" and not seen["main_is_game"] and not seen["wrapper_killed"]["saved"] and seen["stop"] == dict(Result="success", saved=True), seen
    return seen


@case
def socket_starts_a_stopped_hub():
    """A poll starts a stopped Hub again; stopping the socket first keeps it down."""
    hub()
    systemctl("stop", "ark-server-hub.service")
    with socket.create_connection(("127.0.0.1", 8447), timeout=10) as peer:
        answered = bool(peer.recv(99))
    active = show("ark-server-hub.service", "ActiveState")
    systemctl("stop", "ark-server-hub.socket", "ark-server-hub.service")
    refused = probe.outcome(lambda: socket.create_connection(("127.0.0.1", 8447), timeout=2).close())
    time.sleep(0.5)
    return expect(dict(answered=answered, active=active, refused=refused, stays=show("ark-server-hub.service", "ActiveState")), answered=True, active="active", refused="ECONNREFUSED", stays="inactive")


@case
def socket_and_a_hub_that_refuses():
    """A Hub that exits with a code that must not restart is started again by the socket as long as a client waits,
    until the socket fails for good. With Sockets= in the Hub unit the next start of the Hub brings the socket back."""
    drop_in("ark-server-hub.service", "[Service]\nSockets=ark-server-hub.socket\n")
    hub_option("exit", 64)
    with socket.create_connection(("127.0.0.1", 8447), timeout=5):
        time.sleep(6)
        starts = len(events("hub"))
        state = show("ark-server-hub.socket", "ActiveState", "Result", "TriggerLimitBurst", "TriggerLimitIntervalUSec", "PollLimitBurst", "PollLimitIntervalUSec")
    time.sleep(1.5)
    (HUB_STATE / "exit").unlink()
    seen = dict(starts=starts, after_fix=probe.outcome(lambda: socket.create_connection(("127.0.0.1", 8447), timeout=2).close()), **state)
    hub()
    with socket.create_connection(("127.0.0.1", 8447), timeout=10) as peer:
        seen["answered_after_hub_start"] = bool(peer.recv(99))
    assert starts > 3 and seen["Result"] == "trigger-limit-hit" and seen["after_fix"] == "ECONNREFUSED" and seen["answered_after_hub_start"], seen
    return seen


@case
def current_switched_under_a_game():
    """ExecStop follows `current` at the stop. With it gone the game gets SIGTERM and nothing is saved."""
    unit = game()
    current("2")
    systemctl("stop", unit)
    seen = dict(helper=[what.rsplit("helper=")[-1] for what in said("a") if "helper=" in what], saved=saved())
    clean()
    unit = game()
    current(None)
    systemctl("stop", unit, ok=False)
    seen["missing"] = dict(show(unit, "Result", "ActiveState"), saved=saved())
    assert seen == dict(helper=["2"], saved=True, missing=dict(Result="exit-code", ActiveState="failed", saved=False)), seen
    return seen


@case
def reload_under_a_game():
    """A changed unit file and daemon-reload leave the running game alone; a new ExecStop is used, a new limit is not."""
    unit = game()
    before = show(unit, "InvocationID", "MainPID")
    drop_in("ark-hub-game@.service", "[Service]\nLimitNOFILE=4096\nExecStop=\nExecStop=/usr/bin/env HELPER_NOTE=new /opt/ark-server-hub/current/ark-server-hubctl game-stop %i\n")
    same = show(unit, "InvocationID", "MainPID") == before and show(unit, "ActiveState") == "active"
    limit = re.search(r"Max open files\s+(\d+)", pathlib.Path(f"/proc/{before['MainPID']}/limits").read_text())[1]
    systemctl("stop", unit)
    return expect(dict(same=same, running_limit=limit, new_helper=any("note=new" in what for what in said("a")), saved=saved()), same=True, running_limit="524288", new_helper=True, saved=True)


@case
def helper_gives_up_before_the_limit():
    """A helper that stops trying inside TimeoutStopSec ends the game and leftovers itself: not saved, no second wait."""
    drop_in("ark-hub-game@.service", "[Service]\nTimeoutStopSec=4s\n")
    unit = game(never_saves=True, stop_deadline=2, child=True, ignore_term=True)
    child = until(lambda: number("a", "child"))
    done = time.monotonic()
    systemctl("stop", unit, ok=False)
    seconds = round(time.monotonic() - done, 1)
    seen = expect(dict(seconds=seconds, saved=saved(), leftover=os.path.exists(f"/proc/{child}"), **show(unit, "Result", "ActiveState")), saved=False, leftover=False, Result="signal", ActiveState="failed")
    assert 2 <= seconds < 3.8, seen
    return seen


def shutdown_prepare(state):
    install()
    clean()
    hub()
    for name in "abc":
        game(name, save_seconds=2)
    (STATE / "ask-systemd").touch()
    if state == "hung":
        systemctl("kill", "--signal=STOP", "ark-server-hub.service")
    if state == "absent":
        systemctl("stop", "ark-server-hub.service")
    (STATE / "markers").write_text(json.dumps({name: number(name, "live") for name in "abc"}))
    print("ready")


def shutdown_verify(state):
    def check():
        markers = json.loads((STATE / "markers").read_text())
        seen = dict(saved={name: saved(name, marker) for name, marker in markers.items()}, events={name: said(name)[1:] for name in "a"})
        spans = {name: [at for at, what in events(name) if what.startswith("stop ")] for name in "abc"}
        seen["seconds"] = round(max(max(span) for span in spans.values()) - min(min(span) for span in spans.values()), 1)
        hub_end = [at for at, what in events("hub") if what == "term"]
        seen["hub_after_games"] = state == "up" and bool(hub_end) and hub_end[-1] >= max(max(span) for span in spans.values())
        expect(seen, saved=dict.fromkeys("abc", True), hub_after_games=state == "up")
        assert seen["seconds"] < 5, seen
        return seen
    probe.report(f"shutdown-hub-{state}", check)


if __name__ == "__main__":
    if sys.argv[1:2] in (["shutdown-prepare"], ["shutdown-verify"]):
        globals()[sys.argv[1].replace("-", "_")](sys.argv[2])
    elif sys.argv[1:2] == ["--list"]:
        print(json.dumps(list(CASES)))
    else:
        install()
        for name in sys.argv[1:] or CASES:
            clean()
            probe.report(name, CASES[name])
        clean()
