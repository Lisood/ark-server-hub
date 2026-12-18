"""Builds tools/linux-contract, the proposed Linux manifest on stub programs, and checks what the plan says of it.

    python -I tools/test_linux_contract.py --self-check   the driver and manifest only; no Docker, no network
    python -I tools/test_linux_contract.py                everything; needs Docker and the internet, about 8 minutes

Every container is limited, named <prefix>-<id>-*, and removed with its volumes however the run ends. Images are
pinned by digest. A fact about a library that changes with an update fails here, so the plan is corrected with it.
"""
import argparse
import pathlib
import re
import subprocess
import sys
import tomllib
import unittest
import uuid

APP = pathlib.Path(__file__).resolve().parents[1]
CRATE = APP / "tools/linux-contract"
UBUNTU = "ubuntu:24.04@sha256:562111b88caa79c71391c0c4d3c2114a7d5c35915c20561fd893cb1e07929e6b"
RUST = "rust:1.96@sha256:1f0dbad1df66647807e6952d1db85d0b2bda7606cb2139d82517e4f009967376"
LIMITS = ("--memory", "3g", "--cpus", "5", "--pids-limit", "2048")
PATH = "/usr/local/cargo/bin:/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin"
HEADLESS = "--no-default-features --features headless"
PROGRAMS = ("ark-server-hub", "ark-server-hubd", "ark-server-hubctl")
MOST_GLIBC = (2, 39)
GUI = {"eframe", "egui", "egui-winit", "egui_glow", "winit", "glutin", "rfd", "arboard", "wgpu", "egui-wgpu"}
TLS = {"openssl-sys", "openssl", "native-tls", "aws-lc-rs", "aws-lc-sys"}
NEEDED = {"libc.so.6", "libm.so.6", "libgcc_s.so.1", "ld-linux-x86-64.so.2"}

BUILD = rf"""set -e
export DEBIAN_FRONTEND=noninteractive
apt-get update -qq
apt-get install -y -qq --no-install-recommends gcc libc6-dev ca-certificates >/dev/null 2>&1
cd /w/tools/linux-contract
export CARGO_ENCODED_RUSTFLAGS=$(printf -- '--remap-path-prefix=/usr/local/cargo=/cargo\037--remap-path-prefix=/w=/src\037--remap-path-prefix=/t=/target')  # generated code names the target folder
cargo build -q --release --locked {HEADLESS} --bin ark-server-hubd --bin ark-server-hubctl
cargo build -q --release --locked --bin ark-server-hub
cargo test -q --locked --lib -- --nocapture
for a in x86_64 aarch64; do
  cargo tree --locked --target $a-unknown-linux-gnu -e normal,build --prefix none | sed "s/^/TREE desktop /"
  cargo tree --locked --target $a-unknown-linux-gnu {HEADLESS} -e normal,build --prefix none | sed "s/^/TREE headless /"
done
mkdir -p /t/ship; cd /t/release
for p in {' '.join(PROGRAMS)}; do
  objcopy --only-keep-debug $p /t/ship/$p.debug; objcopy --strip-all $p /t/ship/$p
  readelf -d /t/ship/$p | grep NEEDED | sed "s/^/NEEDED $p /"
  objdump -T /t/ship/$p | grep -oE 'GLIBC_[0-9.]+' | sort -u | sed "s/^/GLIBC $p /"
  echo "DEBUG $p $(readelf -SW /t/ship/$p | grep -cE '\.(debug_(info|line|str)|symtab)' || true)"
  echo "LEAK $p $(strings -n 5 /t/ship/$p | grep -cE '/usr/local/cargo|/usr/local/rustup|/w/tools|/t/release' || true)"
done
/t/ship/ark-server-hubd --panic >/tmp/p 2>&1 || true
main=$(grep '^main 0x' /tmp/p | cut -d' ' -f2)
at=0x$(nm -C /t/ship/ark-server-hubd.debug | grep 'ark_server_hubd::main$' | cut -d' ' -f1)
for a in $(grep -oE '^ *[0-9]+: +0x[0-9a-f]+' /tmp/p | grep -oE '0x.*'); do
  addr2line -Cfipe /t/ship/ark-server-hubd.debug $(printf '0x%x' $((a-main+at-1))) | sed 's/^/FRAME /'
done
"""

BARE = r"""cd /t/ship
for p in ark-server-hub ark-server-hubd ark-server-hubctl; do ./$p --version >/tmp/o 2>&1; echo "RUN $p rc $?"; done
./ark-server-hubd --self-test >/tmp/o 2>&1; echo "RUN tls rc $?"; cat /tmp/o
for m in --seconds --box --pick; do timeout 20 ./ark-server-hub $m 2 >/tmp/o 2>&1; echo "RUN $m rc $? $(tr '\n' ' ' </tmp/o)"; done
"""

# Wayland inside X11, so it has a keyboard. A library is hidden by moving it away while the stub starts.
DESKTOP = r"""export DEBIAN_FRONTEND=noninteractive XDG_RUNTIME_DIR=/tmp/xr
apt-get update -qq
apt-get install -y -qq --no-install-recommends xvfb weston libegl1 libxkbcommon-x11-0 libxcursor1 libxi6 libxrandr2 zenity >/dev/null 2>&1
mkdir -m 700 -p $XDG_RUNTIME_DIR; cd /t/ship; L=/usr/lib/$(uname -m)-linux-gnu
Xvfb :7 -screen 0 1280x800x24 >/dev/null 2>&1 & sleep 3
DISPLAY=:7 weston --backend=x11 --renderer=pixman --socket=wl-7 --idle-time=0 >/dev/null 2>&1 & sleep 4
on() { case $1 in x11) export DISPLAY=:7; unset WAYLAND_DISPLAY;; wayland) export WAYLAND_DISPLAY=wl-7; unset DISPLAY;; esac; }
start() { timeout 20 ./ark-server-hub "$@" >/tmp/o 2>&1; rc=$?; }
for d in x11 wayland; do on $d; start --shot /tmp/$d.png; echo "SHOT $d rc $rc $(grep -aE '^saved' /tmp/o)"; done
on wayland; WAYLAND_DEBUG=1 timeout 20 ./ark-server-hub --seconds 2 2>&1 | grep -aoE 'set_app_id\(.*\)' | sed 's/^/APPID /'
hide() { on $1; mkdir -p /tmp/hid; mv $L/$2* /tmp/hid/; start --seconds 1; mv /tmp/hid/* $L/; echo "HIDE $1 $2 rc $rc"; }
for l in libX11.so.6 libX11-xcb.so.1 libXcursor.so.1 libXi.so.6 libXrender.so.1 libXext.so.6 libXrandr.so.2 libxkbcommon.so.0 libxkbcommon-x11.so.0 libGL.so.1 libEGL.so.1; do hide x11 $l; done
for l in libwayland-client.so.0 libwayland-egl.so.1 libwayland-cursor.so.0 libxkbcommon.so.0 libEGL.so.1 libGL.so.1; do hide wayland $l; done
export DISPLAY=:7 WAYLAND_DISPLAY=wl-none; start --seconds 1; echo "HIDE dead-wayland live-x11 rc $rc"
lose() { sleep 3; kill -9 $1; wait $2; echo "LOSE $3 rc $? on_exit $(grep -c '^on_exit' /tmp/o) guard $(grep -c 'guard dropped' /tmp/o)"; }
on x11; Xvfb :9 -screen 0 800x600x24 >/dev/null 2>&1 & s=$!; sleep 2; DISPLAY=:9 timeout 20 ./ark-server-hub >/tmp/o 2>&1 & lose $s $! x11
on x11; weston --backend=x11 --renderer=pixman --socket=wl-9 --idle-time=0 >/dev/null 2>&1 & s=$!; sleep 4; WAYLAND_DISPLAY=wl-9 timeout 20 ./ark-server-hub >/tmp/o 2>&1 & lose $s $! wayland
on x11; timeout 4 zenity --no-markup --file-selection >/dev/null 2>&1; echo "ZENITY no-markup rc $?"
"""

# What each library's absence does. 0 starts, 2 is the error text from run_native, 101 is a panic in a library.
HIDE = {
    "x11": {"libX11.so.6": 2, "libX11-xcb.so.1": 2, "libXcursor.so.1": 2, "libXi.so.6": 2, "libXrender.so.1": 2, "libXext.so.6": 2,
            "libXrandr.so.2": 0, "libxkbcommon.so.0": 101, "libxkbcommon-x11.so.0": 101, "libGL.so.1": 0, "libEGL.so.1": 0},
    "wayland": {"libwayland-client.so.0": 2, "libwayland-egl.so.1": 101, "libwayland-cursor.so.0": 0, "libxkbcommon.so.0": 101,
                "libEGL.so.1": 2, "libGL.so.1": 0},
    "dead-wayland": {"live-x11": 2},
}


def rows(text, word):
    return [line.split()[1:] for line in text.splitlines() if line.startswith(word + " ")]


def build_faults(text):
    """What the built programs got wrong, from BUILD's output."""
    faults = []
    for role, banned in (("desktop", TLS | {"wgpu", "egui-wgpu"}), ("headless", TLS | GUI)):
        crates = {row[1] for row in rows(text, "TREE") if row[0] == role and len(row) > 1}
        if not {"rustls", "ring", "tungstenite"} <= crates:
            faults.append(f"{role}: no crate list")
        faults += [f"{role}: {crate} is in the tree" for crate in sorted(banned & crates)]
    for program in PROGRAMS:
        needed = {re.search(r"\[(.+)\]", " ".join(row)).group(1) for row in rows(text, "NEEDED") if row[0] == program}
        glibc = [tuple(int(n) for n in row[1][6:].split(".")) for row in rows(text, "GLIBC") if row[0] == program]
        if "libc.so.6" not in needed or needed - NEEDED:
            faults.append(f"{program}: needs {sorted(needed)}")
        if not glibc or max(glibc) > MOST_GLIBC:
            faults.append(f"{program}: needs glibc {max(glibc, default=None)}")
        for what in ("DEBUG", "LEAK"):
            if [row[1:] for row in rows(text, what) if row[0] == program] != [["0"]]:
                faults.append(f"{program}: {what}")
    frames = [" ".join(row) for row in rows(text, "FRAME")]
    for function, file in (("linux_contract::deliberate_panic", "lib.rs:"), ("ark_server_hubd::main", "hubd.rs:")):
        if not any(function in frame and file in frame for frame in frames):
            faults.append(f"no frame resolves to {function}")
    if "icons 36" not in text:
        faults.append("the icon tests did not run, or the number of icons changed")
    return faults


def bare_faults(text):
    """What the programs did on Ubuntu with nothing installed, no display and no network."""
    got = {row[0]: " ".join(row[1:]) for row in rows(text, "RUN")}
    faults = [f"{name}: {got.get(name)}" for name in (*PROGRAMS, "tls") if got.get(name) != "rc 0"]
    for name, start, has in (("--seconds", "rc 2 ", "neither WAYLAND_DISPLAY nor WAYLAND_SOCKET nor DISPLAY is set"),
                             ("--box", "rc 0 ", "box Cancel"), ("--pick", "rc 0 ", "pick None")):
        if not got.get(name, "").startswith(start) or has not in got[name]:
            faults.append(f"{name}: {got.get(name)}")
    return faults


def desktop_faults(text):
    faults = [f"{d}: no picture" for d in ("x11", "wayland") if [d, "rc", "0", "saved", "640x400"] not in rows(text, "SHOT")]
    if ['set_app_id("ark-server-hub")'] not in rows(text, "APPID"):
        faults.append("the Wayland app id")
    hidden = {(row[0], row[1]): row[3] for row in rows(text, "HIDE")}
    faults += [f"{d} without {lib}: rc {hidden.get((d, lib))}, not {rc}" for d, libs in HIDE.items() for lib, rc in libs.items()
               if hidden.get((d, lib)) != str(rc)]
    # Xlib ends the process itself when the X server goes, so no code of ours runs.
    for display, expected in (("x11", "rc 1 on_exit 0 guard 0"), ("wayland", "rc 2 on_exit 1 guard 1")):
        got = [" ".join(row[1:]) for row in rows(text, "LOSE") if row[0] == display]
        if got != [expected]:
            faults.append(f"display lost, {display}: {got}")
    if ["no-markup", "rc", "124"] not in rows(text, "ZENITY"):
        faults.append("zenity refuses --no-markup with --file-selection")
    return faults


def container(name, image, *rest, network="bridge"):
    return ["docker", "run", "--rm", "--init", "--name", name, *LIMITS, "--network", network, *rest[:-1], image, *rest[-1]]


def call(command, timeout):
    result = subprocess.run(command, capture_output=True, text=True, encoding="utf-8", errors="replace", timeout=timeout)
    if result.returncode:
        raise SystemExit(f"{' '.join(command[:6])} ... failed with {result.returncode}\n{(result.stdout + result.stderr)[-4000:]}")
    return result.stdout + result.stderr


def run(prefix):
    tag = f"{prefix}-{uuid.uuid4().hex[:8]}"
    volumes = {name: f"{tag}-{name}" for name in ("rustup", "cargo", "target")}
    names = [f"{tag}-{step}" for step in ("seed", "build", "bare", "desktop")]
    rust = ("-v", f"{volumes['rustup']}:/usr/local/rustup", "-v", f"{volumes['cargo']}:/usr/local/cargo")
    ship = ("-v", f"{volumes['target']}:/t:ro")
    env = [part for pair in ("CARGO_HOME=/usr/local/cargo", "RUSTUP_HOME=/usr/local/rustup", "CARGO_TARGET_DIR=/t",
                             "CARGO_BUILD_JOBS=4", f"PATH={PATH}") for part in ("-e", pair)]
    source = ("-v", f"{APP / 'src'}:/w/src:ro", "-v", f"{CRATE}:/w/tools/linux-contract:ro")
    faults = []
    try:
        # A new named volume is filled from the image's folder.
        call(container(names[0], RUST, *rust, ["rustc", "-V"], network="none"), 600)
        for step, image, mounts, script, network, limit, check in (
                (names[1], UBUNTU, (*rust, *env, "-v", f"{volumes['target']}:/t", *source), BUILD, "bridge", 1800, build_faults),
                (names[2], UBUNTU, ship, BARE, "none", 180, bare_faults),
                (names[3], UBUNTU, ship, DESKTOP, "bridge", 900, desktop_faults)):
            text = call(container(step, image, *mounts, ["bash", "-c", script], network=network), limit)
            found = check(text)
            print(f"{step.rsplit('-', 1)[1]}: {'ok' if not found else 'FAILED'}", flush=True)
            if found:
                print("\n".join(f"  {fault}" for fault in found))
                print("\n".join("  | " + line for line in text.splitlines() if not line.startswith("TREE"))[-6000:])
            faults += found
    finally:
        # The build client being stopped by a timeout doesn't stop its container.
        subprocess.run(["docker", "rm", "-f", *names], capture_output=True, timeout=120)
        subprocess.run(["docker", "volume", "rm", "-f", *volumes.values()], capture_output=True, timeout=120)
    return 1 if faults else 0


class SelfCheck(unittest.TestCase):
    good_build = "\n".join(
        [f"TREE {role} {crate} v1" for role in ("desktop", "headless") for crate in ("rustls", "ring", "tungstenite")] + ["TREE desktop eframe v0.37.0", "TREE desktop "]
        + [line for p in PROGRAMS for line in (f"NEEDED {p} 0x1 (NEEDED) Shared library: [libc.so.6]", f"GLIBC {p} GLIBC_2.4", f"GLIBC {p} GLIBC_2.39", f"DEBUG {p} 0", f"LEAK {p} 0")]
        + ["FRAME linux_contract::deliberate_panic at /src/lib.rs:31", "FRAME ark_server_hubd::main at /src/bin/hubd.rs:9", "icons 36"])
    good_bare = "\n".join([f"RUN {p} rc 0" for p in PROGRAMS] + ["RUN tls rc 0", "RUN --seconds rc 2 window error: neither WAYLAND_DISPLAY nor WAYLAND_SOCKET nor DISPLAY is set.",
                                                                  "RUN --box rc 0 box Cancel", "RUN --pick rc 0 pick None"])
    good_desktop = "\n".join(
        [f"SHOT {d} rc 0 saved 640x400" for d in ("x11", "wayland")] + ['APPID set_app_id("ark-server-hub")'] + [f"HIDE {d} {lib} rc {rc}" for d, libs in HIDE.items() for lib, rc in libs.items()]
        + ["LOSE x11 rc 1 on_exit 0 guard 0", "LOSE wayland rc 2 on_exit 1 guard 1", "ZENITY no-markup rc 124"])

    def test_the_checks_pass_good_output_and_fail_every_line_taken_away(self):
        for check, good in ((build_faults, self.good_build), (bare_faults, self.good_bare), (desktop_faults, self.good_desktop)):
            self.assertEqual(check(good), [], check.__name__)
            for line in good.splitlines():
                if line not in ("TREE desktop eframe v0.37.0", "TREE desktop ") and not line.endswith(("GLIBC_2.4", "GLIBC_2.39")):
                    self.assertTrue(check(good.replace(line, "", 1)), line)

    def test_the_checks_fail_bad_output(self):
        for bad in ("TREE headless eframe v0.37.0", "TREE desktop wgpu v30.0.0", "TREE headless openssl-sys v0.9.118", "GLIBC ark-server-hubd GLIBC_2.40",
                    "NEEDED ark-server-hub 0x1 (NEEDED) Shared library: [libssl.so.3]"):
            self.assertEqual(len(build_faults(self.good_build + "\n" + bad)), 1, bad)
        self.assertTrue(build_faults(self.good_build.replace("LEAK ark-server-hub 0", "LEAK ark-server-hub 3")))
        self.assertTrue(desktop_faults(self.good_desktop.replace("libwayland-egl.so.1 rc 101", "libwayland-egl.so.1 rc 0")))

    def test_containers_are_limited_and_pinned(self):
        command = container("n", UBUNTU, "-v", "v:/t", ["true"], network="none")
        self.assertEqual(command, ["docker", "run", "--rm", "--init", "--name", "n", *LIMITS, "--network", "none", "-v", "v:/t", UBUNTU, "true"])
        for image in (UBUNTU, RUST):
            self.assertRegex(image, r"^[a-z]+:[0-9.]+@sha256:[0-9a-f]{64}$")

    def test_the_manifest_keeps_the_roles_apart(self):
        manifest = tomllib.loads((CRATE / "Cargo.toml").read_text(encoding="utf-8"))
        self.assertEqual(manifest["features"], {"default": ["desktop"], "desktop": ["dep:eframe", "dep:rfd", "dep:wgpu"], "headless": []})
        self.assertEqual({b["name"]: b["required-features"] for b in manifest["bin"]}, {"ark-server-hub": ["desktop"], "ark-server-hubd": ["headless"], "ark-server-hubctl": ["headless"]})
        tables = {"": manifest["dependencies"], **{name: table["dependencies"] for name, table in manifest["target"].items()}}
        for where, table in tables.items():
            for crate in {"eframe", "rfd", "wgpu"} & table.keys():
                self.assertTrue(table[crate].get("optional"), f"{crate} in [{where}] would join the headless build")
        # Resolver 1 would give every platform the other's features.
        self.assertEqual(manifest["package"]["edition"], "2021")
        self.assertNotIn("resolver", manifest["package"])
        self.assertIn('name = "wl-clipboard-rs"', (CRATE / "Cargo.lock").read_text(encoding="utf-8"))


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--self-check", action="store_true", help="check the driver and manifest only, without Docker")
    parser.add_argument("--prefix", default="linux-contract", help="what the container and volume names start with")
    options = parser.parse_args()
    sys.stdout.reconfigure(errors="backslashreplace")
    if options.self_check:
        sys.exit(not unittest.TextTestRunner().run(unittest.defaultTestLoader.loadTestsFromTestCase(SelfCheck)).wasSuccessful())
    sys.exit(run(options.prefix))
