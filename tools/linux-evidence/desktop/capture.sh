#!/usr/bin/env bash
# Screenshots of the Linux desktop as a client of ark-server-hubd, both started in the same container
# (fixture evidence for LINUX_RELEASE_PLAN.md row 6, "Connect both desktops").
#
#   bash tools/linux-evidence/desktop/capture.sh OUT_DIR [--no-build]
#
# Run as root in the Linux dev image: it installs Xvfb, weston and the capture tools, builds the desktop,
# the daemon and the CLI, seeds the daemon with two fixture profiles (no game is installed), and runs
# everything else as the image's `dev` account, as hubd refuses root. The desktop is then shown on X11
# (Xvfb) and on Wayland (weston's headless backend, software rendering) and captured from outside the app.
# OUT_DIR gets the PNGs and every log.
set -euo pipefail
cd "$(dirname "${BASH_SOURCE[0]}")/../../.."
out=${1:?usage: $0 OUT_DIR [--no-build]}
mkdir -p "$out"
user=dev

export DEBIAN_FRONTEND=noninteractive
apt-get update -qq >/dev/null
apt-get install -y -qq --no-install-recommends xvfb weston x11-apps imagemagick xdotool libgl1-mesa-dri libegl1 libegl-mesa0 \
    libwayland-egl1 libxkbcommon-x11-0 libxcursor1 libxi6 libxrandr2 dbus-x11 procps >/dev/null

target=${CARGO_TARGET_DIR:-target}/debug
if [ "${2:-}" != "--no-build" ]; then
    setpriv --reuid="$user" --regid="$user" --init-groups env HOME=/tmp PATH="$PATH" CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-target}" \
        cargo build --locked --bin ark-server-hub
    setpriv --reuid="$user" --regid="$user" --init-groups env HOME=/tmp PATH="$PATH" CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-target}" \
        cargo build --locked --no-default-features --features headless --bin ark-server-hubd --bin ark-server-hubctl
fi

work=$(mktemp -d /tmp/arkhub-desktop.XXXXXX)
chmod 0755 "$work"
pids=()
cleanup() {
    for pid in "${pids[@]}"; do kill "$pid" 2>/dev/null || true; done
    sleep 1
    for pid in "${pids[@]}"; do kill -KILL "$pid" 2>/dev/null || true; done
    rm -rf -- "$work"
}
trap cleanup EXIT
cp -- "$target/ark-server-hub" "$target/ark-server-hubd" "$target/ark-server-hubctl" "$work/"
mkdir -m 0700 "$work/state" "$work/desk" "$work/xdg" "$work/home"
mkdir -m 0750 "$work/run"
# Two fixture profiles. Nothing is installed in their folders, so the daemon only lists them.
cat >"$work/state/config.json" <<'JSON'
{"servers": [
  {"name": "The Island PvE", "folder": "/srv/ark/island", "map": "TheIsland_WP", "session_name": "Fixture Island", "port": 7777, "rcon_port": 27020, "max_players": 40},
  {"name": "Ragnarok Cluster", "folder": "/srv/ark/ragnarok", "map": "Ragnarok_WP", "session_name": "Fixture Ragnarok", "port": 7779, "rcon_port": 27021, "max_players": 70}
]}
JSON
chown -R "$user:$user" "$work/state" "$work/desk" "$work/xdg" "$work/home" "$work/run"
as=(setpriv --reuid="$user" --regid="$user" --init-groups env -i PATH=/usr/bin:/bin HOME="$work/home" XDG_RUNTIME_DIR="$work/xdg"
    RUNTIME_DIRECTORY="$work/run" ARK_HUB_TEST_RUN=1 LANG=C.UTF-8)

"${as[@]}" "$work/ark-server-hubd" --version | tee "$out/versions.txt"
"${as[@]}" "$work/ark-server-hubd" --data-root "$work/state" >"$out/hubd.log" 2>&1 &
pids+=($!)
for _ in $(seq 1 300); do
    [ -S "$work/run/control.sock" ] && break
    sleep 0.1
done
[ -S "$work/run/control.sock" ] || { cat "$out/hubd.log"; echo "FAIL hubd opened no socket" >&2; exit 1; }
"${as[@]}" "$work/ark-server-hubctl" status --json >"$out/hubctl-status.json" 2>&1 || true

shoot_x11() {
    local name=$1
    xwd -root -silent -display :99 | convert xwd:- "$out/$name.png"
}

# X11 on Xvfb, drawn by Mesa's llvmpipe.
Xvfb :99 -screen 0 1366x768x24 -nolisten tcp >"$out/xvfb.log" 2>&1 &
pids+=($!)
sleep 2
"${as[@]}" DISPLAY=:99 "$work/ark-server-hub" --data-root "$work/desk" >"$out/desktop-x11.stderr.log" 2>&1 &
desk=$!
pids+=("$desk")
sleep 25
shoot_x11 x11-dashboard
# A server's page: a click at OPEN_AT (x y in screen pixels, read off the dashboard shot) when given.
if [ -n "${OPEN_AT:-}" ]; then
    # shellcheck disable=SC2086
    DISPLAY=:99 xdotool mousemove $OPEN_AT click 1
    sleep 4
    shoot_x11 x11-server-page
fi
kill "$desk" 2>/dev/null || true
wait "$desk" 2>/dev/null || true
cp "$work/desk/hub.log" "$out/desktop-x11-hub.log" 2>/dev/null || true

# Wayland on weston's headless backend, with nothing of X11 in the environment.
"${as[@]}" weston --backend=headless-backend.so --use-pixman --width=1366 --height=768 --socket=wayland-1 --debug --idle-time=0 \
    >"$out/weston.log" 2>&1 &
pids+=($!)
for _ in $(seq 1 100); do
    [ -S "$work/xdg/wayland-1" ] && break
    sleep 0.1
done
"${as[@]}" WAYLAND_DISPLAY=wayland-1 "$work/ark-server-hub" --data-root "$work/desk" >"$out/desktop-wayland.stderr.log" 2>&1 &
desk=$!
pids+=("$desk")
sleep 25
( cd "$work/home" && timeout 30 "${as[@]}" WAYLAND_DISPLAY=wayland-1 weston-screenshooter >"$out/screenshooter.log" 2>&1 ) || true
shot=$(ls -t "$work/home"/wayland-screenshot-*.png 2>/dev/null | head -n 1 || true)
[ -n "$shot" ] && cp "$shot" "$out/wayland-dashboard.png"
kill "$desk" 2>/dev/null || true
wait "$desk" 2>/dev/null || true
cp "$work/desk/hub.log" "$out/desktop-hub.log" 2>/dev/null || true
ls -l "$out"
