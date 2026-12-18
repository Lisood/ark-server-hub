#!/bin/sh
set -eu
id
uname -smr
cat /etc/os-release
test "$(id -u)" != 0
test ! -t 0
test ! -t 1
for key in DISPLAY WAYLAND_DISPLAY DBUS_SESSION_BUS_ADDRESS XDG_RUNTIME_DIR; do
    if printenv "$key"; then exit 1; fi
done
test ! -e /dev/dri
test ! -e /tmp/.X11-unix
echo 'PASS: non-root, noninteractive, no GUI session variables, no X11 socket or GPU device'
cargo test --offline --locked --manifest-path tools/asa-compat/Cargo.toml -- --ignored --exact arkversion::tests::reads_a_real_server_program --nocapture
