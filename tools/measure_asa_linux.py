"""Sample the dedicated server container's cgroup v2 counters, or summarize its CSV."""
import argparse
import csv
import math
from pathlib import Path
import sys
import time


def sample(idle_seconds):
    group = Path("/sys/fs/cgroup")
    ready = Path("/tmp/hub-rcon-ready")
    writer = csv.writer(sys.stdout)
    writer.writerow(("elapsed_seconds", "phase", "cpu_usec", "working_set_bytes",
                     "anonymous_bytes", "memory_current_bytes"))
    start = time.monotonic()
    idle_start = None
    while True:
        now = time.monotonic()
        if idle_start is None and ready.exists():
            idle_start = now
        cpu = dict(line.split() for line in (group / "cpu.stat").read_text().splitlines())
        memory = dict(line.split() for line in (group / "memory.stat").read_text().splitlines())
        current = int((group / "memory.current").read_text())
        writer.writerow((f"{now - start:.3f}", "idle" if idle_start is not None else "startup",
                         cpu["usage_usec"], max(0, current - int(memory["inactive_file"])),
                         memory["anon"], current))
        sys.stdout.flush()
        if idle_start is not None and now - idle_start >= idle_seconds:
            return
        time.sleep(2)


def summarize(path):
    with path.open(newline="") as source:
        text = source.read()
    # A sampler killed mid-write leaves a shortened number that would still parse.
    if not text.endswith("\n"):
        raise ValueError("Incomplete CSV: the last row is cut short")
    rows = list(csv.DictReader(text.splitlines()))
    for phase in ("startup", "idle"):
        samples = [row for row in rows if row["phase"] == phase]
        if len(samples) < 2:
            raise ValueError(f"Too few samples for {phase}")
        times = [float(row["elapsed_seconds"]) for row in samples]
        cpu = [int(row["cpu_usec"]) / 1_000_000 for row in samples]
        if any(b <= a for a, b in zip(times, times[1:])) or any(b < a for a, b in zip(cpu, cpu[1:])):
            raise ValueError(f"{phase} samples go backwards: expected one uninterrupted run")
        rates = sorted((cpu[i] - cpu[i-1]) / (times[i] - times[i-1]) for i in range(1, len(cpu)))
        working = [int(row["working_set_bytes"]) / 2**30 for row in samples]
        anon = [int(row["anonymous_bytes"]) / 2**30 for row in samples]
        seconds = times[-1] - times[0]
        print(f"{phase}: {len(samples)} samples in {seconds:.1f}s; "
              f"CPU mean {(cpu[-1]-cpu[0])/seconds:.2f}, p95 {rates[math.ceil(.95*len(rates))-1]:.2f}, "
              f"peak {rates[-1]:.2f} logical cores; working set mean {sum(working)/len(working):.2f}, "
              f"peak {max(working):.2f}, last {working[-1]:.2f} GiB; anonymous peak {max(anon):.2f} GiB")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    group = parser.add_mutually_exclusive_group(required=True)
    group.add_argument("--idle-seconds", type=int)
    group.add_argument("--summarize", type=Path)
    args = parser.parse_args()
    if args.summarize:
        summarize(args.summarize)
    else:
        sample(args.idle_seconds)
