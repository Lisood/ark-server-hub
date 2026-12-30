#!/usr/bin/env bash
# Builds the headless and desktop archives of two revisions with this checkout's tools/package.py, for the install
# group's release-* cases: "base" (the preceding build) and "new" (the candidate), each in its own clone under WORK.
# Fixture-only steps, both commits made in the clones and never pushed: the base clone gets the docs, test public key
# and licence copies the new packager needs (no code), and the new clone is renumbered one patch above the base, so
# the upgrade goes to a newer number.
#
#   build.sh REPO NEW_COMMIT BASE_COMMIT OUT [WORK]
#
# ROLES=headless in the environment builds that archive alone. NEW_COMMIT and BASE_COMMIT may be the same commit.
# Run it on the architecture to package (it builds natively), with cargo, git and python3. OUT gets base/ and new/,
# each with the tar.gz files, the lane's SHA256SUMS-linux-<arch>.txt and REVISION. Then sign them with
# make_artifacts.py.
set -euo pipefail
REPO=$1 NEW=$2 BASE=$3 OUT=$4 WORK=${5:-/var/tmp/ark-server-hub-qualify}
ARCH=$(uname -m)
ROLE_ARGS=()
for role in ${ROLES:-headless desktop}; do
    ROLE_ARGS+=(--role "linux-$ARCH-$role")
done
export GIT_AUTHOR_NAME=qualify GIT_AUTHOR_EMAIL=qualify@localhost GIT_COMMITTER_NAME=qualify GIT_COMMITTER_EMAIL=qualify@localhost
rm -rf "$WORK"
mkdir -p "$WORK" "$OUT"
# package.py --build makes its uniquely named build folder in TMPDIR: keep it on disk, not in a RAM-backed /tmp.
export TMPDIR=$WORK/tmp
mkdir -m 0700 "$TMPDIR"

git clone -q --no-checkout "$REPO" "$WORK/new"
git -C "$WORK/new" checkout -q "$NEW"
git clone -q --no-checkout "$REPO" "$WORK/base"
git -C "$WORK/base" checkout -q "$BASE"
python3 - "$WORK/base/Cargo.toml" "$WORK/new/Cargo.toml" "$WORK/new/Cargo.lock" "$WORK/new/CHANGELOG.md" <<'EOF'
import re, sys
base_toml, new_toml, new_lock, changelog = sys.argv[1:]
base = re.search(r'^version = "(\d+)\.(\d+)\.(\d+)(?:[-+][^"]+)?"$', open(base_toml).read(), re.M)
old = re.search(r'^version = "([^"]+)"$', open(new_toml).read(), re.M)[1]
bumped = f"{base[1]}.{base[2]}.{int(base[3]) + 1}"
for path, before, after in ((new_toml, f'version = "{old}"', f'version = "{bumped}"'),
                            (new_lock, f'name = "ark-server-hub"\nversion = "{old}"', f'name = "ark-server-hub"\nversion = "{bumped}"')):
    text = open(path).read()
    assert before in text, (path, before)
    open(path, "w").write(text.replace(before, after, 1))
# The packager refuses a version that has no release notes of its own.
notes = open(changelog).read()
assert "\n## v" in notes, changelog
open(changelog, "w").write(notes.replace("\n## v", f"\n## v{bumped}\n\nQualification only.\n\n## v", 1))
EOF
python3 -I "$WORK/new/tools/release_docs.py" --write
# Only these disposable clones should trust the qualification signer used by make_artifacts.py.
cp "$WORK/new/packaging/release-keys/ark-server-hub-TEST-ONLY.pub" "$WORK/new/packaging/release-keys/ark-server-hub-release.pub"
git -C "$WORK/new" commit -qam "Qualification only: use the fixture key and number this build one patch above the base"
for path in packaging/linux/INSTALL.md packaging/release-keys tools/licences; do
    rm -rf "${WORK:?}/base/$path"
    mkdir -p "$(dirname "$WORK/base/$path")"
    cp -r "$WORK/new/$path" "$WORK/base/$path"
done
git -C "$WORK/base" add -A packaging tools/licences
git -C "$WORK/base" commit -qm "Qualification only: the base with the new packager's docs, test key and licence copies"

for which in base new; do
    (
        cd "$WORK/$which"
        # The base packages with the new packager, an untracked change git status doesn't see.
        if [ "$which" = base ]; then cp "$WORK/new/tools/package.py" tools/package.py; fi
        git update-index --assume-unchanged tools/package.py
        echo "=== $which: $(git log --oneline -1)"
        time python3 tools/package.py --build --skip-tests "${ROLE_ARGS[@]}"
    )
    mkdir -p "$OUT/$which"
    cp "$WORK/$which"/dist/*.tar.gz "$WORK/$which"/dist/SHA256SUMS-linux-*.txt "$OUT/$which/"
    git -C "$WORK/$which" rev-parse HEAD >"$OUT/$which/REVISION"
done
ls -l "$OUT"/*
