#!/usr/bin/env bash
# The headless product contract (LINUX_RELEASE_PLAN.md, PR 4 and "Cargo and package contracts").
#
#   bash tools/linux-evidence/headless/contract.sh [--release] [--no-build]
#
# Builds ark-server-hubd and ark-server-hubctl with the headless command, checks that their ELF NEEDED
# entries are libc, libm and libgcc_s only, then runs both with an empty environment (no DISPLAY,
# WAYLAND_DISPLAY, DBUS_SESSION_BUS_ADDRESS, XDG_* or HOME): --version, then a throwaway daemon that the
# CLI reads over its Unix socket. Run as root, both run as nobody, because hubd refuses root.
# Set ARK_HUB_GLIBC_MAX=2.39 to also hold the glibc floor (true only for a build on Ubuntu 24.04).
set -euo pipefail
cd "$(dirname "${BASH_SOURCE[0]}")/../../.."

profile=debug
build=(--locked --no-default-features --features headless --bin ark-server-hubd --bin ark-server-hubctl)
skip_build=0
for arg in "$@"; do
    case "$arg" in
        --release)
            profile=release
            build+=(--release)
            ;;
        --no-build) skip_build=1 ;;
        *) echo "usage: $0 [--release] [--no-build]" >&2; exit 2 ;;
    esac
done
if [ "$skip_build" = 0 ]; then
    cargo build "${build[@]}"
fi
target=${CARGO_TARGET_DIR:-target}/$profile

glibc=()
if [ -n "${ARK_HUB_GLIBC_MAX:-}" ]; then
    glibc=(--glibc-max "$ARK_HUB_GLIBC_MAX")
fi
python3 -I tools/linux-evidence/headless/elf_needed.py ${glibc[@]+"${glibc[@]}"} "$target/ark-server-hubd" "$target/ark-server-hubctl"
if command -v ldd >/dev/null; then
    for program in ark-server-hubd ark-server-hubctl; do
        if ldd "$target/$program" | grep 'not found'; then
            echo "FAIL $program: a library is missing" >&2
            exit 1
        fi
    done
fi

work=$(mktemp -d /tmp/arkhub-headless.XXXXXX)
pid=
cleanup() {
    if [ -n "$pid" ]; then
        kill -KILL "$pid" 2>/dev/null || true
    fi
    rm -rf -- "$work"
}
trap cleanup EXIT
chmod 0755 "$work"
cp -- "$target/ark-server-hubd" "$target/ark-server-hubctl" "$work/"
mkdir -m 0700 "$work/state"
mkdir -m 0750 "$work/run"
as=()
if [ "$(id -u)" = 0 ]; then
    chown 65534:65534 "$work/state" "$work/run"
    as=(setpriv --reuid=65534 --regid=65534 --clear-groups)
fi
# env -i passes nothing from the caller; only the socket folder is named, as systemd's RuntimeDirectory= does.
clean=(${as[@]+"${as[@]}"} env -i)

for program in ark-server-hubd ark-server-hubctl; do
    "${clean[@]}" "$work/$program" --version
done

"${clean[@]}" RUNTIME_DIRECTORY="$work/run" "$work/ark-server-hubd" --data-root "$work/state" 2>"$work/hubd.log" &
pid=$!
for _ in $(seq 1 300); do
    [ -S "$work/run/control.sock" ] && break
    if ! kill -0 "$pid" 2>/dev/null; then
        cat "$work/hubd.log" >&2
        echo "FAIL ark-server-hubd exited before opening its socket" >&2
        exit 1
    fi
    sleep 0.1
done
[ -S "$work/run/control.sock" ] || { echo "FAIL ark-server-hubd opened no socket in 30 seconds" >&2; exit 1; }
for name in DISPLAY WAYLAND_DISPLAY DBUS_SESSION_BUS_ADDRESS XDG_RUNTIME_DIR XDG_SESSION_TYPE HOME; do
    if tr '\0' '\n' <"/proc/$pid/environ" | grep -q "^$name="; then
        echo "FAIL ark-server-hubd has $name in its environment" >&2
        exit 1
    fi
done
for command in version capabilities status identity; do
    if ! "${clean[@]}" RUNTIME_DIRECTORY="$work/run" "$work/ark-server-hubctl" "$command" --json >"$work/$command.json"; then
        cat "$work/hubd.log" >&2
        echo "FAIL ark-server-hubctl $command --json over the socket" >&2
        exit 1
    fi
    python3 -I -c 'import json, sys; json.load(open(sys.argv[1]))' "$work/$command.json"
done
kill -TERM "$pid"
status=0
wait "$pid" || status=$?
pid=
if [ "$status" != 0 ] || grep -q panicked "$work/hubd.log"; then
    cat "$work/hubd.log" >&2
    echo "FAIL ark-server-hubd ended with status $status after SIGTERM" >&2
    exit 1
fi
echo "PASS headless contract: NEEDED libc/libm/libgcc_s only; --version, bootstrap, version, capabilities, status and identity with an empty environment; clean SIGTERM exit"
