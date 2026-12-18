"""Performance harness for the budgets in budgets.toml. Python standard library only.

Every command prints one JSON object and, with --out, also writes it there. See tools/perf/README.md.

  idle      CPU (cores) and resident memory of one process, sampled every --every seconds
  latency   p50/p95/p99 of GET <path>, --runs runs of --requests requests each, a new connection per request
  detect    supervisor gap (player join written to a stand-in's log -> seen in the API) and crash
            detection (stand-in aborts -> API no longer says Running), --samples each
  clients   --clients clients, each polling the host event stream once a second and making two requests a
            second, for --minutes; counts server errors, samples the host's memory, checks the web page
  relay     TCP relay that counts what an idle remote desktop sends to its host, per 20 seconds
  selftest  checks this file's own statistics and RCON framing
"""

import argparse
import http.client
import json
import os
import random
import socket
import ssl
import statistics
import struct
import sys
import threading
import time
from urllib.parse import urlsplit


def out(result, path):
    text = json.dumps(result, indent=2, sort_keys=True)
    print(text)
    if path:
        with open(path, "w", encoding="utf-8") as file:
            file.write(text + "\n")


def percentile(values, p):
    """Nearest-rank percentile of a non-empty list."""
    ordered = sorted(values)
    rank = max(1, -(-len(ordered) * p // 100))
    return ordered[int(rank) - 1]


# ---------------------------------------------------------------- process sampling


class Sampler:
    """CPU seconds, resident bytes, threads and handles of one process."""

    def __init__(self, pid):
        self.pid = pid
        if os.name == "nt":
            import ctypes
            from ctypes import wintypes

            self.k32 = ctypes.WinDLL("kernel32", use_last_error=True)
            self.k32.OpenProcess.restype = wintypes.HANDLE
            self.handle = self.k32.OpenProcess(0x1000 | 0x0010, False, pid)  # QUERY_LIMITED_INFORMATION | VM_READ
            if not self.handle:
                raise OSError(f"cannot open process {pid}")
            self.ctypes, self.wintypes = ctypes, wintypes
        else:
            self.tick = os.sysconf("SC_CLK_TCK")

    def sample(self):
        if os.name == "nt":
            return self._windows()
        with open(f"/proc/{self.pid}/stat", encoding="ascii") as file:
            fields = file.read().rsplit(")", 1)[1].split()
        cpu = (int(fields[11]) + int(fields[12])) / self.tick
        status = {}
        with open(f"/proc/{self.pid}/status", encoding="ascii") as file:
            for line in file:
                key, _, value = line.partition(":")
                status[key] = value.split()
        return {
            "cpu_s": cpu,
            "rss": int(status["VmRSS"][0]) * 1024,
            "threads": int(status["Threads"][0]),
            "handles": len(os.listdir(f"/proc/{self.pid}/fd")),
        }

    def _windows(self):
        ctypes, wintypes = self.ctypes, self.wintypes
        times = [wintypes.FILETIME() for _ in range(4)]
        if not self.k32.GetProcessTimes(self.handle, *[ctypes.byref(t) for t in times]):
            raise OSError(f"process {self.pid} cannot be read")

        def seconds(ft):
            return ((ft.dwHighDateTime << 32) | ft.dwLowDateTime) / 1e7

        class Counters(ctypes.Structure):
            _fields_ = [("cb", wintypes.DWORD), ("PageFaultCount", wintypes.DWORD)] + [
                (name, ctypes.c_size_t)
                for name in ("Peak", "WorkingSetSize", "QPP", "QP", "QNPP", "QNP", "PagefileUsage", "PeakPagefile")
            ]

        counters = Counters()
        counters.cb = ctypes.sizeof(Counters)
        self.k32.K32GetProcessMemoryInfo(self.handle, ctypes.byref(counters), counters.cb)
        handles = wintypes.DWORD()
        self.k32.GetProcessHandleCount(self.handle, ctypes.byref(handles))
        exit_code = wintypes.DWORD()
        self.k32.GetExitCodeProcess(self.handle, ctypes.byref(exit_code))
        if exit_code.value != 259:  # STILL_ACTIVE
            raise OSError(f"process {self.pid} ended")
        return {
            "cpu_s": seconds(times[2]) + seconds(times[3]),
            "rss": counters.WorkingSetSize,
            "private": counters.PagefileUsage,  # commit charge: grows with a heap leak, not with mapped files
            "threads": None,
            "handles": handles.value,
        }


def watch(pid, seconds, every, stop=None):
    sampler = Sampler(pid)
    start, first = time.monotonic(), sampler.sample()
    samples = [dict(first, t=0.0)]
    while time.monotonic() - start < seconds and not (stop and stop.is_set()):
        time.sleep(min(every, max(0.0, seconds - (time.monotonic() - start))))
        samples.append(dict(sampler.sample(), t=round(time.monotonic() - start, 2)))
    return samples


def summarise(samples):
    span = samples[-1]["t"] - samples[0]["t"]
    rss = [s["rss"] for s in samples]
    # Mean CPU per 5-minute window, to show run-to-run noise inside one run.
    windows, begin = [], samples[0]
    for sample in samples[1:]:
        if sample["t"] - begin["t"] >= 300:
            windows.append((sample["cpu_s"] - begin["cpu_s"]) / (sample["t"] - begin["t"]))
            begin = sample
    return {
        "seconds": span,
        "mean_cores": (samples[-1]["cpu_s"] - samples[0]["cpu_s"]) / span if span else None,
        "window_cores": [round(w, 5) for w in windows],
        "rss_mib": {"first": rss[0] / 2**20, "max": max(rss) / 2**20, "last": rss[-1] / 2**20},
        "threads": {"first": samples[0]["threads"], "last": samples[-1]["threads"]},
        "handles": {"first": samples[0]["handles"], "max": max(s["handles"] for s in samples), "last": samples[-1]["handles"]},
        # About one point a minute, to tell steady growth from a settled level.
        "rss_mib_by_time": [[s["t"], round(s["rss"] / 2**20, 1)] for s in samples[:: max(1, len(samples) // 30)]],
        "private_mib_by_time": [[s["t"], round(s["private"] / 2**20, 1)] for s in samples[:: max(1, len(samples) // 30)]
                                if s.get("private") is not None],
    }


# ---------------------------------------------------------------- HTTP


class Api:
    def __init__(self, url, token, source=None):
        parts = urlsplit(url)
        self.tls = parts.scheme == "https"
        self.host, self.port = parts.hostname, parts.port or (443 if self.tls else 80)
        # The plain listener answers host routes only to Host: localhost, and Windows tries ::1 first (slow refusals).
        self.header = {"Host": parts.netloc} if self.host == "localhost" else {}
        if self.host == "localhost":
            self.host = "127.0.0.1"
        self.token, self.source = token, source
        self.context = ssl._create_unverified_context() if self.tls else None  # self-signed host; not a pin check
        self.kept = None

    def connect(self):
        address = (self.source, 0) if self.source else None
        if self.tls:
            return http.client.HTTPSConnection(self.host, self.port, timeout=30, context=self.context, source_address=address)
        return http.client.HTTPConnection(self.host, self.port, timeout=30, source_address=address)

    def request(self, method, path, body=None, keep=False, auth=True):
        """(status, parsed body or text). keep reuses one connection, as the host's newer routes allow."""
        headers = dict(self.header)
        if auth and self.token:
            headers["Authorization"] = f"Bearer {self.token}"
        data = None
        if body is not None:
            data = json.dumps(body).encode()
            headers["Content-Type"] = "application/json"
        if not keep:
            headers["Connection"] = "close"
        connection = self.kept if keep and self.kept else self.connect()
        try:
            connection.request(method, path, body=data, headers=headers)
            reply = connection.getresponse()
            raw = reply.read()
        except Exception:
            connection.close()
            self.kept = None
            raise
        if keep and not reply.will_close:
            self.kept = connection
        else:
            connection.close()
            self.kept = None
        try:
            return reply.status, json.loads(raw)
        except ValueError:
            return reply.status, raw.decode("utf-8", "replace")


def latency(args):
    api = Api(args.url, args.token)
    runs = []
    for _ in range(args.runs):
        times, errors = [], 0
        for _ in range(args.requests):
            begin = time.perf_counter()
            try:
                status, _ = api.request("GET", args.path)
                errors += status != 200
            except OSError:
                errors += 1
            times.append((time.perf_counter() - begin) * 1000)
        runs.append({
            "p50_ms": round(percentile(times, 50), 2),
            "p95_ms": round(percentile(times, 95), 2),
            "p99_ms": round(percentile(times, 99), 2),
            "max_ms": round(max(times), 2),
            "errors": errors,
        })
    p95 = [run["p95_ms"] for run in runs]
    return {"path": args.path, "requests_per_run": args.requests, "runs": runs,
            "p95_ms_worst": max(p95), "p95_noise_ms": round(max(p95) - min(p95), 2)}


# ---------------------------------------------------------------- RCON (to a stand-in)


def rcon_packet(rid, kind, body):
    payload = struct.pack("<ii", rid, kind) + body.encode() + b"\0\0"
    return struct.pack("<i", len(payload)) + payload


def rcon(address, command, timeout=5):
    host, port = address.rsplit(":", 1)
    with socket.create_connection((host, int(port)), timeout=timeout) as sock:
        sock.sendall(rcon_packet(1, 3, "perf"))
        sock.recv(4096)
        sock.sendall(rcon_packet(2, 2, command))
        try:
            return sock.recv(4096)
        except OSError:
            return b""  # perfcrash ends the stand-in mid-reply


def server(api, sid):
    status, body = api.request("GET", f"/api/v1/servers/{sid}")
    if status != 200:
        raise RuntimeError(f"GET server {sid}: {status} {body}")
    return body.get("server", body)


def wait_for(check, limit, every=0.05):
    begin = time.monotonic()
    while time.monotonic() - begin < limit:
        if check():
            return time.monotonic() - begin
        time.sleep(every)
    return None


def detect(args):
    api = Api(args.url, args.token)
    pairs = [pair.split("=", 1) for pair in args.server]  # id=host:port
    gaps, crashes = [], []
    for i in range(args.samples):
        sid, address = pairs[i % len(pairs)]
        before = server(api, sid)["playerCount"]
        time.sleep(random.uniform(0.2, 2.5))  # random phase against the supervisor's pass
        # One stand-in player per server, numbered by the server: it joins, and on the next visit leaves.
        command = f"perfjoin {i % len(pairs)}" if before == 0 else f"perfleave {i % len(pairs)}"
        begin = time.monotonic()
        rcon(address, command)
        seen = wait_for(lambda: server(api, sid)["playerCount"] != before, 30)
        gaps.append(None if seen is None else round(time.monotonic() - begin, 3))
    for i in range(args.crash_samples):
        sid, address = pairs[i % len(pairs)]
        if wait_for(lambda: server(api, sid)["state"] == "Running", 120, 0.5) is None:
            crashes.append({"error": f"{sid} not Running"})
            continue
        time.sleep(random.uniform(0.2, 2.5))
        begin = time.monotonic()
        rcon(address, "perfcrash")
        seen = wait_for(lambda: server(api, sid)["state"] != "Running", 30)
        state = server(api, sid)["state"]
        crashes.append({"seconds": None if seen is None else round(time.monotonic() - begin, 3), "state": state})
        wait_for(lambda: server(api, sid)["state"] in ("Stopped", "Crashed"), 60, 0.25)
        status, body = api.request("POST", f"/api/v1/servers/{sid}/start", {})
        if status >= 300:
            crashes[-1]["start"] = f"{status} {body}"
    found = [g for g in gaps if g is not None]
    detected = [c["seconds"] for c in crashes if c.get("seconds") is not None]
    return {
        "supervisor_gap_s": {"samples": gaps, "missed": len(gaps) - len(found),
                             "p50": statistics.median(found) if found else None, "max": max(found, default=None)},
        "crash_detection_s": {"samples": crashes, "missed": len(crashes) - len(detected),
                              "p50": statistics.median(detected) if detected else None, "max": max(detected, default=None)},
    }


# ---------------------------------------------------------------- 20 clients


def clients(args):
    stop = threading.Event()
    totals = {"requests": 0, "server_errors": 0, "other_errors": {}, "transport_errors": 0, "stream_polls": 0}
    lock = threading.Lock()

    def count(key, status=None):
        with lock:
            if key == "status":
                totals["requests"] += 1
                if status >= 500:
                    totals["server_errors"] += 1
                elif status >= 300:
                    totals["other_errors"][str(status)] = totals["other_errors"].get(str(status), 0) + 1
            else:
                totals[key] += 1

    def client(index):
        source = f"{args.sources}{index + 2}" if args.sources else None
        stream, api = Api(args.url, args.token, source), Api(args.url, args.token, source)
        cursor, next_poll, next_request, turn = None, 0.0, 0.0, 0
        while not stop.is_set():
            now = time.monotonic()
            try:
                if now >= next_poll:
                    query = f"?epoch={cursor[0]}&sequence={cursor[1]}" if cursor else ""
                    status, body = stream.request("GET", "/api/host/1/events" + query, keep=True)
                    count("status", status)
                    count("stream_polls")
                    found = body.get("cursor") if status == 200 and isinstance(body, dict) else None
                    if isinstance(found, dict) and isinstance(found.get("sequence"), int):
                        cursor = (found["epoch"], found["sequence"])
                    next_poll = now + 1.0
                if now >= next_request:
                    path = ("/api/v1/servers", "/api/host/1/profiles")[turn % 2]
                    status, _ = api.request("GET", path, keep=path.startswith("/api/host/"))
                    count("status", status)
                    turn += 1
                    next_request = now + 0.5
            except OSError:
                count("transport_errors")
                time.sleep(0.5)
            time.sleep(0.02)

    def page():
        api, answers = Api(args.url, None), []
        while not stop.is_set():
            begin = time.perf_counter()
            try:
                status, _ = api.request("GET", "/", auth=False)
            except OSError as error:
                status = str(error)
            answers.append((status, round((time.perf_counter() - begin) * 1000, 1)))
            stop.wait(10)
        return answers

    threads = [threading.Thread(target=client, args=(i,), daemon=True) for i in range(args.clients)]
    page_answers = []
    pager = threading.Thread(target=lambda: page_answers.extend(page()), daemon=True)
    for thread in threads + [pager]:
        thread.start()
    samples = watch(args.pid, args.minutes * 60, 10) if args.pid else (time.sleep(args.minutes * 60) or None)
    stop.set()
    for thread in threads + [pager]:
        thread.join(timeout=40)
    good = [ms for status, ms in page_answers if status == 200]
    return {
        "clients": args.clients,
        "minutes": args.minutes,
        **totals,
        "web_page": {"checks": len(page_answers), "ok": len(good), "max_ms": max(good, default=None),
                     "failures": [a for a in page_answers if a[0] != 200][:10]},
        "host": summarise(samples) if samples else None,
    }


# ---------------------------------------------------------------- idle remote desktop relay


def relay(args):
    """Relays --listen to --to and counts TLS application-data records the client sends (TLS 1.3 sends its
    Finished as one too, so requests ~ records - handshakes) per 20-second slot."""
    listener = socket.create_server(("127.0.0.1", args.listen))
    listener.settimeout(1)
    to_host, to_port = args.to.rsplit(":", 1)
    begin, end = time.monotonic(), time.monotonic() + args.seconds
    slots, connections, lock = {}, [0], threading.Lock()

    def pipe(src, dst, count):
        buffer = b""
        try:
            while True:
                data = src.recv(65536)
                if not data:
                    break
                dst.sendall(data)
                if count:
                    buffer += data
                    while len(buffer) >= 5:
                        kind, length = buffer[0], struct.unpack(">H", buffer[3:5])[0]
                        if len(buffer) < 5 + length:
                            break
                        if kind == 23:
                            slot = int((time.monotonic() - begin) // 20)
                            with lock:
                                slots[slot] = slots.get(slot, 0) + 1
                        buffer = buffer[5 + length:]
        except OSError:
            pass
        finally:
            for s in (src, dst):
                try:
                    s.shutdown(socket.SHUT_RDWR)
                except OSError:
                    pass

    while time.monotonic() < end:
        try:
            client, _ = listener.accept()
        except socket.timeout:
            continue
        upstream = socket.create_connection((to_host, int(to_port)))
        with lock:
            connections[0] += 1
        threading.Thread(target=pipe, args=(client, upstream, True), daemon=True).start()
        threading.Thread(target=pipe, args=(upstream, client, False), daemon=True).start()
    listener.close()
    whole = int(args.seconds // 20)
    counts = [slots.get(i, 0) for i in range(whole)]
    skip = min(args.settle // 20, whole)  # the first slots include connecting and the first full read
    idle = counts[skip:]
    return {"seconds": args.seconds, "connections": connections[0], "records_per_20s": counts,
            "idle_slots": len(idle), "idle_records_per_20s_max": max(idle, default=None),
            "idle_records_per_20s_mean": round(sum(idle) / len(idle), 3) if idle else None}


def installs(args):
    """Stand-in installs <root>/perf01.. : the stand-in as the game program, a Steam manifest and the
    settings an import reads (console port 27101.., a throwaway admin password)."""
    import shutil

    made = []
    for n in range(1, args.count + 1):
        folder = os.path.join(args.root, f"perf{n:02d}")
        win64 = os.path.join(folder, "ShooterGame", "Binaries", "Win64")
        settings = os.path.join(folder, "ShooterGame", "Saved", "Config", "WindowsServer")
        os.makedirs(win64, exist_ok=True)
        os.makedirs(settings, exist_ok=True)
        os.makedirs(os.path.join(folder, "steamapps"), exist_ok=True)
        shutil.copy2(args.exe, os.path.join(win64, "ArkAscendedServer.exe"))
        with open(os.path.join(folder, "steamapps", "appmanifest_2430930.acf"), "w", encoding="utf-8") as file:
            file.write('"AppState"\n{\n\t"appid"\t\t"2430930"\n\t"buildid"\t\t"1"\n}\n')
        with open(os.path.join(settings, "GameUserSettings.ini"), "w", encoding="utf-8") as file:
            file.write(f"[ServerSettings]\nServerAdminPassword={args.password}\nRCONEnabled=True\nRCONPort={27100 + n}\n"
                       f"[SessionSettings]\nSessionName=Perf {n:02d}\n")
        made.append({"folder": folder, "rcon_port": 27100 + n})
    return {"installs": made}


def selftest(_args):
    assert percentile([1, 2, 3, 4], 50) == 2 and percentile(list(range(1, 101)), 95) == 95
    assert percentile([7], 99) == 7
    packet = rcon_packet(2, 2, "ListPlayers")
    assert struct.unpack("<i", packet[:4])[0] == len(packet) - 4 and packet.endswith(b"ListPlayers\0\0")
    samples = [{"t": 0.0, "cpu_s": 1.0, "rss": 2**20, "threads": 3, "handles": 5},
               {"t": 300.0, "cpu_s": 4.0, "rss": 2**21, "threads": 3, "handles": 6}]
    summary = summarise(samples)
    assert summary["mean_cores"] == 0.01 and summary["window_cores"] == [0.01] and summary["rss_mib"]["max"] == 2.0
    own = summarise(watch(os.getpid(), 0.3, 0.1))
    assert own["rss_mib"]["max"] > 0
    return {"selftest": "ok"}


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    sub = parser.add_subparsers(dest="command", required=True)

    def command(name, func):
        p = sub.add_parser(name)
        p.set_defaults(func=func)
        p.add_argument("--out")
        return p

    def host(p):
        p.add_argument("--url", required=True, help="https://host:port of the host's listener")
        p.add_argument("--token", default=os.environ.get("ARK_HUB_TOKEN"), help="operator key or API key (or ARK_HUB_TOKEN)")

    p = command("idle", lambda a: summarise(watch(a.pid, a.minutes * 60, a.every)))
    p.add_argument("--pid", type=int, required=True)
    p.add_argument("--minutes", type=float, default=30)
    p.add_argument("--every", type=float, default=10)
    p = command("latency", latency)
    host(p)
    p.add_argument("--path", default="/api/v1/servers")
    p.add_argument("--requests", type=int, default=1000)
    p.add_argument("--runs", type=int, default=3)
    p = command("detect", detect)
    host(p)
    p.add_argument("--server", action="append", required=True, help="api id=stand-in RCON host:port, repeatable")
    p.add_argument("--samples", type=int, default=20)
    p.add_argument("--crash-samples", type=int, default=20)
    p = command("clients", clients)
    host(p)
    p.add_argument("--clients", type=int, default=20)
    p.add_argument("--minutes", type=float, default=10)
    p.add_argument("--pid", type=int, help="the host process, to sample its memory")
    # The host counts every loopback address as one client, so 20 clients need addresses outside 127/8.
    p.add_argument("--sources", help="each client from its own address: this prefix + 2.. (e.g. 10.99.0.)")
    p = command("relay", relay)
    p.add_argument("--listen", type=int, required=True)
    p.add_argument("--to", required=True, help="host:port of the real listener")
    p.add_argument("--seconds", type=int, default=300)
    p.add_argument("--settle", type=int, default=40)
    p = command("installs", installs)
    p.add_argument("--root", required=True)
    p.add_argument("--exe", required=True, help="the built stand-in (tools/perf/standin.rs)")
    p.add_argument("--count", type=int, default=11)
    p.add_argument("--password", default="perf-standin-admin")
    command("selftest", selftest)
    args = parser.parse_args()
    out(args.func(args), args.out)


if __name__ == "__main__":
    sys.exit(main())
