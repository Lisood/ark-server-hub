"""run.py <script.sh> [docker args...]: run a script from this folder in the fixture image; script only mounted read-only."""
import subprocess, sys
from pathlib import Path
IMAGE = "ludix0/asa@sha256:bae5366da3b00b1db1cda1e7206a4fee64f2cae340fe924cafc6976bf1f6aff1"
here = Path(__file__).parent.resolve()
script, extra = sys.argv[1], sys.argv[2:]
image = IMAGE
if extra and extra[0].startswith("image="):
    image = extra.pop(0)[6:]
name = "asalx-c-" + Path(script).stem
try:
    r = subprocess.run(["docker", "run", "--rm", "--name", name, "--memory", "2g", "--cpus", "4", *extra,
                        "-v", f"{here.as_posix()}:/w:ro", "--entrypoint", "bash", image, f"/w/{script}"],
                       capture_output=True, text=True, encoding="utf-8", errors="replace", timeout=560)
    print(r.stdout[-24000:])
    print("STDERR:", r.stderr[-6000:])
    print("exit", r.returncode)
except subprocess.TimeoutExpired as e:
    print((e.stdout or b"").decode("utf-8", "replace")[-12000:], "\nSTDERR", (e.stderr or b"").decode("utf-8", "replace")[-4000:], "\nTIMEOUT")
finally:
    subprocess.run(["docker", "rm", "-f", "-v", name], capture_output=True)
