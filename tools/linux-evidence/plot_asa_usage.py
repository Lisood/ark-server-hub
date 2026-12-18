import csv
from pathlib import Path

import matplotlib
matplotlib.use("Agg")
import matplotlib.pyplot as plt

base = Path(__file__).parent
csv_path = base / "asa-98.9-proton-island.csv"
with csv_path.open(newline="") as source:
    samples = list(csv.DictReader(source))
t = [float(row["elapsed_seconds"]) for row in samples]
ready = next(x for x, row in zip(t, samples) if row["phase"] == "idle")
seconds = [int(row["cpu_usec"])/1e6 for row in samples]
cores = [(b-a)/(end-start) for a, b, start, end in zip(seconds, seconds[1:], t, t[1:])]
ram = [int(row["working_set_bytes"])/2**30 for row in samples]
fig, (mem_ax, cpu_ax) = plt.subplots(2, 1, figsize=(9.2, 5.8), sharex=True)
for ax in (mem_ax, cpu_ax):
    ax.axvspan(0, ready, color="#dceaf0", alpha=.7)
    ax.axvline(ready, color="#57788a", lw=1, ls="--")
    ax.spines[["top", "right"]].set_visible(False)
    ax.grid(axis="y", color="#d5dce0", lw=.7)
    ax.set_axisbelow(True)
    ax.set_xlim(0, t[-1])
mem_ax.plot(t, ram, color="#006e69", lw=2)
mem_ax.set_ylim(0, max(ram)*1.17)
mem_ax.set_ylabel("Working set (GiB)")
mem_ax.text(ready+4, max(ram)*1.05, "RCON ready · zero players", color="#334c59", fontsize=9)
cpu_ax.plot(t[1:], cores, color="#b4501d", lw=1.5)
cpu_ax.set_ylim(bottom=0)
cpu_ax.set_ylabel("Logical cores used")
cpu_ax.set_xlabel("Seconds since sampling began")
fig.suptitle("ARK Survival Ascended 98.9 under GE-Proton", x=.105, ha="left", weight="bold", fontsize=15)
fig.text(.105, .91, "Fresh Island · 2-second samples · dedicated server and Proton container", fontsize=10)
fig.subplots_adjust(left=.105, right=.97, top=.86, bottom=.11, hspace=.2)
fig.savefig(csv_path.with_suffix(".png"), dpi=160)
last_minute = next(i for i, x in enumerate(t) if x >= t[-1]-60)
print(f"RCON-ready sample at {ready:.1f}s; working-set peak at {t[ram.index(max(ram))]:.1f}s; "
      f"last minute {(seconds[-1]-seconds[last_minute])/(t[-1]-t[last_minute]):.2f} cores, "
      f"{min(ram[last_minute:]):.2f}–{max(ram[last_minute:]):.2f} GiB")
