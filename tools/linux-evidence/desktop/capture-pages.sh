#!/usr/bin/env bash
# Screenshots of the Linux desktop's pages as a client of ark-server-hubd, both started in the same container
# (fixture evidence for PR 6c: the pages that work against a host).
#
#   SHOTS="name x y [x y ...];name x y;..." bash tools/linux-evidence/desktop/capture-pages.sh OUT_DIR [--no-build]
#
# Each SHOTS entry clicks its points in order (screen pixels at 1366x768, read off an earlier shot) and then
# saves OUT_DIR/name.png. Only X11 (Xvfb) is used. The fixture profiles get an install folder with INI files,
# so the host has something to serve.
#
# Run as root in the Linux dev image: it installs Xvfb and the capture tools, builds the desktop, the daemon
# and the CLI (or takes them built with --no-build), seeds the daemon with two fixture profiles (no game is
# installed) and runs everything else as the image's `dev` account, as hubd refuses root. The desktop is
# shown on X11 (Xvfb, Mesa llvmpipe) and captured from outside the app. OUT_DIR gets the PNGs and every log.
set -euo pipefail
cd "$(dirname "${BASH_SOURCE[0]}")/../../.."
out=${1:?usage: $0 OUT_DIR [--no-build]}
mkdir -p "$out"
user=dev

export DEBIAN_FRONTEND=noninteractive
apt-get update -qq >/dev/null
apt-get install -y -qq --no-install-recommends xvfb weston x11-apps imagemagick xdotool libgl1-mesa-dri libegl1 libegl-mesa0 \
    libwayland-egl1 libxkbcommon-x11-0 libxcursor1 libxi6 libxrandr2 dbus-x11 procps >/dev/null

# The public address lookups are cut off, so no real address of the machine running this shows in the pictures.
for name in api.ipify.org checkip.amazonaws.com ipv4.icanhazip.com wtfismyip.com; do
    echo "127.0.0.1 $name" >>/etc/hosts
done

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
# An install folder for each with the INI files the Game settings page reads, owned by the service account.
for folder in /srv/ark/island /srv/ark/ragnarok; do
    mkdir -p "$folder/ShooterGame/Saved/Config/WindowsServer"
    printf '[ServerSettings]\nDifficultyOffset=1.0\nXPMultiplier=2.0\nHarvestAmountMultiplier=3.0\n[SessionSettings]\nSessionName=Fixture\n' \
        >"$folder/ShooterGame/Saved/Config/WindowsServer/GameUserSettings.ini"
    printf '[/script/shootergame.shootergamemode]\nbUseSingleplayerSettings=False\nMatingIntervalMultiplier=0.5\n' \
        >"$folder/ShooterGame/Saved/Config/WindowsServer/Game.ini"
    # A player profile backup, for the Backups page's Player profiles tab.
    mkdir -p "$folder/ShooterGame/Saved/SavedArks/TheIsland_WP/PlayerProfile"
    printf 'fixture' >"$folder/ShooterGame/Saved/SavedArks/TheIsland_WP/PlayerProfile/left-20261130120000-Alice-0002abcdef.zip"
    chown -R "$user:$user" "$folder"
done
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

Xvfb :99 -screen 0 1366x768x24 -nolisten tcp >"$out/xvfb.log" 2>&1 &
pids+=($!)
sleep 2
"${as[@]}" DISPLAY=:99 "$work/ark-server-hub" --data-root "$work/desk" >"$out/desktop-x11.stderr.log" 2>&1 &
desk=$!
pids+=("$desk")
sleep 25
shoot_x11 dashboard
IFS=';' read -r -a shots <<<"${SHOTS:-}"
for shot in "${shots[@]}"; do
    read -r -a words <<<"$shot"
    [ ${#words[@]} -ge 3 ] || continue
    name=${words[0]}
    for ((i = 1; i + 1 < ${#words[@]}; i += 2)); do
        DISPLAY=:99 xdotool mousemove "${words[$i]}" "${words[$((i + 1))]}" click 1
        sleep 3
    done
    sleep 3
    shoot_x11 "$name"
done
kill "$desk" 2>/dev/null || true
wait "$desk" 2>/dev/null || true
cp "$work/desk/hub.log" "$out/desktop-x11-hub.log" 2>/dev/null || true
ls -l "$out"
