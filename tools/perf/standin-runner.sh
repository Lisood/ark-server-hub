#!/usr/bin/env bash
# Stand-in game runner generation for performance runs on a TEST host only (never on a real one).
# hubd starts a game through the pinned runner generation's umu-run inside the game unit. This puts a
# generation at that path whose umu-run starts a sleeping "wineserver" (a copy of sleep, which the
# game unit's helper looks for) and then runs the game program natively, so a stand-in game
# (tools/perf/standin.rs) runs under the real unit, helper, cgroup and supervisor without Proton.
# Usage: standin-runner.sh <game root, e.g. /srv/ark-server-hub> <owner user>
set -euo pipefail
root=$1 owner=$2
generation=$(sed -n 's/^pub const GENERATION: &str = "\(.*\)";$/\1/p' "$(dirname "$0")/../../src/linux/runner.rs")
[ -n "$generation" ] || { echo "cannot read GENERATION from src/linux/runner.rs" >&2; exit 1; }
dir=$root/runners/$generation
[ ! -e "$dir" ] || { echo "$dir already exists; refusing to replace a runner" >&2; exit 1; }
mkdir -p "$dir/proton" "$dir/tools/umu" "$dir/xdg/umu/steamrt4" "$dir/bin"
echo '{"standin": "tools/perf/standin-runner.sh"}' >"$dir/generation.json"
printf '#!/bin/sh\nexit 0\n' >"$dir/proton/proton"
cp "$(command -v sleep)" "$dir/bin/wineserver"
# The runtime probe: the real one checks paths inside the container runtime; there is none here.
printf '#!/bin/sh\necho "arkhub game paths verified"\n' >"$dir/xdg/umu/steamrt4/umu"
cat >"$dir/tools/umu/umu-run" <<'EOF'
#!/bin/sh
here=$(dirname "$0")
"$here/../../bin/wineserver" infinity &
exec "$@"
EOF
chmod 0755 "$dir/proton/proton" "$dir/bin/wineserver" "$dir/xdg/umu/steamrt4/umu" "$dir/tools/umu/umu-run"
chown -R "$owner:" "$root/runners"
echo "stand-in runner at $dir"
