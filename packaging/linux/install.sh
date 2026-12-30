#!/bin/bash -p
# Preview installer for Ark Server Hub on Ubuntu 24.04 and 26.04. INSTALL.md beside it says how to use it.
#
#   sudo ./install.sh [--restart] [--no-start] [--admin USER]...   install or upgrade from this folder
#   sudo ./install.sh --upgrade ARCHIVE [--restart] [--no-start]   check a downloaded archive, then install it
#   sudo ./install.sh --uninstall                                  remove the programs, units and rule
#
# This folder is an unpacked release archive: ark-server-hubd, ark-server-hubctl (and ark-server-hub in the
# desktop archive), this script, the units and rule, VERSION, ROLE and FILES.sha256, which lists every other
# file with its SHA-256. Nothing is changed unless every file matches it. The programs go to
# /opt/ark-server-hub/<version>/ behind a `current` symlink that is switched with one rename, and every
# earlier version stays: to roll back, run that version's own /opt/ark-server-hub/<version>/install.sh
# (`previous` points at the one before). Nothing changes until every required package is installed.
# A running daemon of another version is refused; with --restart the installer stops the Hub's own unit,
# switches and starts it again. If the new version then fails to start (a settings migration it refuses,
# for one), `current` goes back to the version that ran before and that one is started again.
# /var/lib/ark-server-hub and /srv/ark-server-hub are created when missing and never changed. Uninstall
# keeps both, the service account and the socket group.
#
# --upgrade runs `ark-server-hubctl verify` from this script's own folder on ARCHIVE (signature, digest,
# version and architecture), so run it from the installed copy: /opt/ark-server-hub/current/install.sh.
# Only an archive that passes is unpacked, and its own install.sh then installs it.
#
# --root DIR works under DIR instead of /, for tests. The test package supplies its own command path.
set -euo pipefail
export PATH=/usr/sbin:/usr/bin:/sbin:/bin
unset CDPATH BASH_ENV ENV TAR_OPTIONS GZIP
umask 022

ROLE=headless # ROLE in the folder says which archive this is: headless or desktop.
SERVICE_USER=arkhub
SOCKET_GROUP=ark-server-hub
HUB_UNIT=ark-server-hub.service
# The web and feed socket units join this list once the daemon takes its listeners from them.
SOCKETS=()
UNITS=(ark-server-hub.service ark-hub-game@.service ark-hub-weight-low@.service ark-hub-weight-normal@.service ark-hub-weight-high@.service)
PROGRAMS=(ark-server-hubd ark-server-hubctl)
OPT_REAL=/opt/ark-server-hub
CHECKSUMS=FILES.sha256

die() {
    printf 'install.sh: %s\n' "$*" >&2
    exit 1
}

usage() {
    sed -n '4,6p' "${BASH_SOURCE[0]}" | sed 's/^# *//' >&2
    exit 2
}

MODE=install_hub
ROOT=
START=1
RESTART=0
ADMINS=()
ARCHIVE=
FORWARD=() # what --upgrade passes on to the new version's install.sh
while [ $# -gt 0 ]; do
    case "$1" in
        --uninstall) MODE=uninstall_hub ;;
        --upgrade)
            [ $# -ge 2 ] || usage
            MODE=upgrade_from_archive
            ARCHIVE=$2
            shift
            ;;
        --restart)
            RESTART=1
            FORWARD+=("$1")
            ;;
        --no-start)
            START=0
            FORWARD+=("$1")
            ;;
        --admin)
            [ $# -ge 2 ] || usage
            ADMINS+=("$2")
            FORWARD+=("$1" "$2")
            shift
            ;;
        --root)
            [ $# -ge 2 ] || usage
            case "$2" in /*) ;; *) die "--root needs an absolute path" ;; esac
            ROOT=${2%/}
            FORWARD+=("$1" "$ROOT")
            shift
            ;;
        *) usage ;;
    esac
    shift
done
if [ -z "$ROOT" ] && [ "$(id -u)" != 0 ]; then
    die "run this as root, for example: sudo $0"
fi

SRC=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd -P)
OPT=$ROOT$OPT_REAL
UNIT_DIR=$ROOT/usr/local/lib/systemd/system
STATE=$ROOT/var/lib/ark-server-hub
GAMES=$ROOT/srv/ark-server-hub
CLI_LINK=$ROOT/usr/local/bin/ark-server-hubctl
DESKTOP_LINK=$ROOT/usr/local/bin/ark-server-hub
if [ -f "$SRC/ROLE" ]; then
    ROLE=$(tr -d '[:space:]' <"$SRC/ROLE")
fi
case "$ROLE" in
    headless) ;;
    desktop) PROGRAMS+=(ark-server-hub) ;;
    *) die "this folder's ROLE says '$ROLE', which this installer doesn't know" ;;
esac

# Each file installed outside the version folder: its name here, then where it goes.
system_files() {
    local unit
    for unit in "${UNITS[@]}"; do
        printf '%s\t%s\n' "$unit" "$UNIT_DIR/$unit"
    done
    printf '%s\t%s\n' \
        50-ark-server-hub.rules "$ROOT/etc/polkit-1/rules.d/50-ark-server-hub.rules" \
        ark-server-hub.conf "$ROOT/etc/needrestart/conf.d/ark-server-hub.conf" \
        ark-server-hub.sysusers "$ROOT/usr/local/lib/sysusers.d/ark-server-hub.conf" \
        ark-server-hub.tmpfiles "$ROOT/usr/local/lib/tmpfiles.d/ark-server-hub.conf"
}

# The files the version folder must hold, so its install.sh can reinstall that version later.
required_files() {
    printf '%s\n' "${PROGRAMS[@]}" install.sh "$CHECKSUMS"
    system_files | cut -f1
}

# Every file the version folder keeps: the checksum list and each file it names.
payload() {
    echo "$CHECKSUMS"
    sed -n 's/^[0-9a-f]\{64\}  //p' "$SRC/$CHECKSUMS"
}

# Refuse a folder whose files differ from its checksum list, before anything else is read from it.
check_files() {
    local file failed
    [ -f "$SRC/$CHECKSUMS" ] || die "$SRC has no $CHECKSUMS, so its files can't be checked. Unpack the release archive again."
    # Plain names, and the desktop's launcher and icons under share/ (no part starts with a dot).
    if grep -qvE '^[0-9a-f]{64}  (share(/[A-Za-z0-9@_-][A-Za-z0-9@._-]*)+|[A-Za-z0-9@._-]+)$' "$SRC/$CHECKSUMS" || grep -qE '  \.\.?$' "$SRC/$CHECKSUMS"; then
        die "$SRC/$CHECKSUMS is damaged. Download the archive again."
    fi
    if ! failed=$(cd "$SRC" && LC_ALL=C sha256sum --check --strict --quiet -- "$CHECKSUMS" 2>&1); then
        die "Nothing was changed: this folder doesn't match its $CHECKSUMS, so the download or the unpacking is damaged. Download the archive again and check it with ark-server-hubctl verify (see INSTALL.md).
$failed"
    fi
    for file in $(required_files); do
        [ "$file" = "$CHECKSUMS" ] || awk -v name="$file" '$2 == name { found = 1 } END { exit !found }' "$SRC/$CHECKSUMS" ||
            die "$SRC/$file is missing from this folder's $CHECKSUMS"
    done
}

os_field() {
    sed -n "s/^$1=//p" "$ROOT/etc/os-release" 2>/dev/null | tr -d '"' | head -n 1
}

# The packages a role needs, in the order hubctl doctor lists them.
required_packages() {
    case "$ROLE" in
        headless | desktop)
            printf '%s\n' polkitd tzdata ca-certificates
            if [ "$ARCH" = amd64 ]; then
                echo lib32gcc-s1
            fi
            printf '%s\n' xvfb bubblewrap tar gzip xz-utils python3 util-linux
            if [ "$RELEASE" = 24.04 ]; then
                echo apparmor-profiles
            fi
            ;;
        *) die "unknown role $ROLE" ;;
    esac
}

missing_packages() {
    local package
    for package in $(required_packages); do
        if [ "$(dpkg-query -W -f='${db:Status-Status}' "$package" 2>/dev/null || true)" != installed ]; then
            printf '%s ' "$package"
        fi
    done
}

# Release versions are single directory names. Keep the prerelease and build
# identifiers verbatim so rollback resolves the same build that was installed.
valid_version() {
    local LC_ALL=C number='(0|[1-9][0-9]*)' word='[0-9A-Za-z-]+' pre pattern
    pre="($number|[0-9]*[A-Za-z-][0-9A-Za-z-]*)"
    pattern="^$number\.$number\.$number(-$pre(\.$pre)*)?(\+$word(\.$word)*)?$"
    [[ ${#1} -le 230 && $1 =~ $pattern ]]
}

read_version() {
    local value
    # A single line, optionally newline-terminated. Reject embedded NULs and
    # oversized files instead of collapsing malformed input into a valid name.
    if IFS= read -r -d '' -n 233 value <"$1"; then
        die "Invalid release VERSION file."
    fi
    value=${value%$'\n'}
    value=${value%$'\r'}
    valid_version "$value" || die "Invalid release VERSION file."
    printf '%s' "$value"
}

# "pid version" for each running ark-server-hubd; the version is empty for one outside /opt/ark-server-hub.
running_hubs() {
    local exe target pid version
    for exe in "$ROOT"/proc/[0-9]*/exe; do
        target=$(readlink -- "$exe" 2>/dev/null) || continue
        target=${target% (deleted)}
        [ "${target##*/}" = ark-server-hubd ] || continue
        pid=${exe%/exe}
        pid=${pid##*/}
        version=
        case "$target" in
            "$OPT_REAL"/*/ark-server-hubd)
                version=${target#"$OPT_REAL"/}
                version=${version%/ark-server-hubd}
                valid_version "$version" || version=
                ;;
        esac
        printf '%s %s\n' "$pid" "$version"
    done
}

# Replace DEST with a root-owned copy of SOURCE in one rename, leaving an identical file alone.
put() {
    local source=$1 dest=$2 mode=$3 tmp
    if cmp -s -- "$source" "$dest"; then
        return 0
    fi
    mkdir -p -- "$(dirname -- "$dest")"
    tmp=$(dirname -- "$dest")/.$(basename -- "$dest").new.$$
    cp -- "$source" "$tmp"
    chmod "$mode" "$tmp"
    chown root:root "$tmp"
    mv -f -- "$tmp" "$dest"
}

# Point OPT/NAME at TARGET with one rename.
switch_link() {
    local tmp=$OPT/.$1.new.$$
    rm -f -- "$tmp"
    ln -s -- "$2" "$tmp"
    mv -T -f -- "$tmp" "$OPT/$1"
}

# Create a folder owned by the service account when it is missing. One that exists is never changed.
make_private_dir() {
    if [ -e "$1" ] || [ -L "$1" ]; then
        return 0
    fi
    mkdir -p -- "$(dirname -- "$1")"
    mkdir -m 0700 -- "$1"
    chown "$SERVICE_USER:$SERVICE_USER" "$1"
    echo "Created $1"
}

ensure_accounts() {
    if ! getent group "$SOCKET_GROUP" >/dev/null; then
        groupadd --system "$SOCKET_GROUP"
        echo "Created the socket group $SOCKET_GROUP"
    fi
    if ! getent group "$SERVICE_USER" >/dev/null; then
        groupadd --system "$SERVICE_USER"
    fi
    if getent passwd "$SERVICE_USER" >/dev/null; then
        return 0
    fi
    useradd --system --gid "$SERVICE_USER" --home-dir /var/lib/ark-server-hub --no-create-home \
        --shell /usr/sbin/nologin --comment "Ark Server Hub" "$SERVICE_USER"
    echo "Created the service account $SERVICE_USER"
}

# Ubuntu 24.04 ships the bwrap user-namespace profile among the extra profiles; 26.04 enables it itself.
enable_bwrap_profile() {
    local profile=$ROOT/etc/apparmor.d/bwrap-userns-restrict
    local extra=$ROOT/usr/share/apparmor/extra-profiles/bwrap-userns-restrict
    [ "$RELEASE" = 24.04 ] || return 0
    if [ -L "$profile" ] && [ ! -e "$profile" ]; then
        rm -f -- "$profile" # left dangling by an upgrade (Launchpad bug 2169135)
    fi
    [ ! -e "$profile" ] || return 0
    [ -f "$extra" ] || die "$extra is missing: reinstall apparmor-profiles"
    put "$extra" "$profile" 0644
    # The package can be installed while the kernel runs without AppArmor (WSL2's kernel, a container): there is
    # nothing to load into then, and the profile in /etc/apparmor.d is loaded at the next boot that has it.
    if [ "$(cat "$ROOT/sys/module/apparmor/parameters/enabled" 2>/dev/null || true)" != Y ] ||
        [ ! -w "$ROOT/sys/kernel/security/apparmor/.replace" ]; then
        echo "AppArmor isn't enabled in this kernel, so bwrap-userns-restrict was installed but not loaded. It loads at the next boot with AppArmor."
        return 0
    fi
    if ! apparmor_parser --replace -- "$profile"; then
        rm -f -- "$profile" # or the next try finds it here and takes it as loaded
        die "AppArmor didn't load bwrap-userns-restrict, so no game could start. Fix what apparmor_parser says above, then run this again."
    fi
    echo "Enabled the AppArmor profile bwrap-userns-restrict"
}

stage=
cleanup() {
    if [ -n "$stage" ]; then
        rm -rf -- "$stage"
    fi
}
trap cleanup EXIT

install_hub() {
    local version missing name dest file pid running_version unit_pid stop_unit=0 old here admin account group
    local service_uid= service_gid= game_gid= socket_gid members admin_uid membership gid
    local -a gids
    check_files
    if [ -L "$SRC/VERSION" ]; then
        die "Expected a regular VERSION file."
    elif [ -f "$SRC/VERSION" ]; then
        version=$(read_version "$SRC/VERSION")
    else
        version=$("$SRC/ark-server-hubctl" --version | cut -d' ' -f2)
    fi
    valid_version "$version" || die "cannot tell this folder's version"

    OS_ID=$(os_field ID)
    RELEASE=$(os_field VERSION_ID)
    ARCH=$(dpkg --print-architecture)
    case "$OS_ID $RELEASE" in
        "ubuntu 24.04" | "ubuntu 26.04") ;;
        *) echo "Warning: this preview is qualified on Ubuntu 24.04 and 26.04 only, not ${OS_ID:-unknown} ${RELEASE:-unknown}." >&2 ;;
    esac
    missing=$(missing_packages)
    if [ -n "$missing" ]; then
        printf 'Nothing was changed. Install the missing packages, then run this again:\n  sudo apt install %s\n' "${missing% }" >&2
        exit 1
    fi

    local target=$OPT/$version
    [[ ! -L $target ]] || die "The release folder $target must not be a symlink."
    old=
    if [[ -L $OPT/current ]]; then
        IFS= read -r -d '' old < <(readlink -z -- "$OPT/current") || die "Cannot read the current release link."
        valid_version "$old" && [[ ! -L $OPT/$old ]] || die "The current link must point directly to an installed release version."
    elif [[ -e $OPT/current ]]; then
        die "Expected $OPT/current to be a release link."
    fi
    if [ "$SRC" = "$(cd "$target" 2>/dev/null && pwd -P)" ]; then
        here=1 # reinstalling, or rolling back to, the kept copy itself
    else
        here=0
        if [ -e "$target" ]; then
            for file in $(payload); do
                cmp -s -- "$SRC/$file" "$target/$file" ||
                    die "$OPT_REAL/$version already holds a different build of $version ($file differs). A version number is never reused."
            done
        fi
    fi

    unit_pid=$(systemctl show --property MainPID --value "$HUB_UNIT" 2>/dev/null || echo 0)
    while read -r pid running_version; do
        [ "$running_version" != "$version" ] || continue
        if [ "$pid" = "$unit_pid" ] && [ "$RESTART" = 1 ]; then
            stop_unit=1
        elif [ "$pid" = "$unit_pid" ]; then
            die "Ark Server Hub ${running_version:-from another folder} is running as $HUB_UNIT (pid $pid). Run this again with --restart to stop it, switch to $version and start it again."
        else
            die "another Ark Server Hub daemon (${running_version:-from another folder}, pid $pid) is running outside $HUB_UNIT. Stop it, then run this again."
        fi
    done < <(running_hubs)
    if account=$(getent passwd "$SERVICE_USER"); then
        IFS=: read -r _ _ service_uid service_gid _ <<<"$account"
        [[ $service_uid != 0 ]] || die "the account $SERVICE_USER has UID 0; the Hub never runs as root"
    fi
    if group=$(getent group "$SERVICE_USER"); then
        IFS=: read -r _ _ game_gid _ <<<"$group"
        [[ $game_gid != 0 ]] || die "The game group $SERVICE_USER must not have GID 0."
    fi
    for admin in ${ADMINS[@]+"${ADMINS[@]}"}; do
        [[ $admin != -* && $admin != "$SERVICE_USER" ]] || die "Choose a human administrator instead of $admin."
        account=$(getent passwd "$admin") || die "no account named $admin"
        [[ ${account%%:*} == "$admin" ]] || die "Use the exact administrator account name."
        IFS=: read -r _ _ admin_uid _ <<<"$account"
        [[ $admin_uid != "$service_uid" ]] || die "Choose a human administrator who does not share the $SERVICE_USER account's UID."
    done
    # The Hub receives the control group only inside its unit. Never let the
    # game process inherit it via the service account on a previous installation.
    if group=$(getent group "$SOCKET_GROUP"); then
        IFS=: read -r _ _ socket_gid members <<<"$group"
        [[ $socket_gid != 0 && $socket_gid != "$game_gid" ]] || die "Give $SOCKET_GROUP its own non-root GID, distinct from $SERVICE_USER."
        if [[ ,$members, == *,"$SERVICE_USER",* ]]; then
            die "Remove $SERVICE_USER from $SOCKET_GROUP before installing. The Hub service assigns this group itself."
        fi
        if [[ -n $service_uid ]]; then
            [[ $service_gid != "$socket_gid" ]] || die "Change the primary group of $SERVICE_USER before installing. It must not be $SOCKET_GROUP."
            # NSS can supply additional groups that aren't listed on a group entry.
            membership=$(getent initgroups "$SERVICE_USER") || die "Cannot check group membership for $SERVICE_USER."
            read -r -a gids <<<"$membership"
            for gid in "${gids[@]:1}"; do
                [[ $gid != "$socket_gid" ]] || die "Remove $SERVICE_USER from $SOCKET_GROUP before installing."
            done
        fi
    fi

    # Checks are done: from here on the installer changes the system. The profile goes first, as loading it can
    # fail: the Hub that runs now is then left alone.
    enable_bwrap_profile
    if [ "$stop_unit" = 1 ]; then
        systemctl stop ${SOCKETS[@]+"${SOCKETS[@]}"} "$HUB_UNIT"
        echo "Stopped $HUB_UNIT"
    fi
    ensure_accounts
    for admin in ${ADMINS[@]+"${ADMINS[@]}"}; do
        usermod --append --groups "$SOCKET_GROUP" "$admin"
        echo "Added $admin to $SOCKET_GROUP; it takes effect at their next login"
    done

    if [ ! -d "$OPT" ]; then
        mkdir -p -- "$(dirname -- "$OPT")"
        mkdir -m 0755 -- "$OPT"
    fi
    if [ "$here" = 0 ] && [ ! -e "$target" ]; then
        stage=$OPT/.$version.new.$$
        mkdir -m 0755 -- "$stage"
        for file in $(payload); do
            mkdir -p -- "$(dirname -- "$stage/$file")"
            cp -- "$SRC/$file" "$stage/$file"
            chmod 0644 -- "$stage/$file"
        done
        chmod 0755 -- "$stage/install.sh" "${PROGRAMS[@]/#/$stage/}"
        chown -R root:root "$stage"
        mv -T -- "$stage" "$target"
        stage=
        echo "Installed $version in $OPT_REAL/$version"
    fi
    if [ "$old" != "$version" ]; then
        switch_link current "$version"
        if [ -n "$old" ] && [ -d "$OPT/$old" ]; then
            switch_link previous "$old"
        fi
        echo "Switched $OPT_REAL/current to $version${old:+ (previous: $old)}"
    fi
    mkdir -p -- "$(dirname -- "$CLI_LINK")"
    if [ "$(readlink -- "$CLI_LINK" 2>/dev/null || true)" != "$OPT_REAL/current/ark-server-hubctl" ]; then
        ln -sfn -- "$OPT_REAL/current/ark-server-hubctl" "$CLI_LINK"
    fi
    # The desktop program follows `current` too; a headless install leaves an existing link alone, and it
    # then names a file that isn't there until a desktop archive is installed again.
    if [ "$ROLE" = desktop ] && [ "$(readlink -- "$DESKTOP_LINK" 2>/dev/null || true)" != "$OPT_REAL/current/ark-server-hub" ]; then
        ln -sfn -- "$OPT_REAL/current/ark-server-hub" "$DESKTOP_LINK"
    fi
    # Its launcher and icons follow `current` the same way, from /usr/local/share.
    if [ "$ROLE" = desktop ]; then
        for file in $(payload | grep '^share/'); do
            # A file or link of someone else's by that name is left as it is.
            if [ -e "$ROOT/usr/local/$file" ] || [ -L "$ROOT/usr/local/$file" ]; then
                if [ "$(readlink -- "$ROOT/usr/local/$file" 2>/dev/null || true)" != "$OPT_REAL/current/$file" ]; then
                    echo "Left /usr/local/$file as it is: it isn't Ark Server Hub's"
                fi
                continue
            fi
            mkdir -p -- "$(dirname -- "$ROOT/usr/local/$file")"
            ln -sn -- "$OPT_REAL/current/$file" "$ROOT/usr/local/$file"
        done
    fi

    while IFS=$'\t' read -r name dest; do
        put "$SRC/$name" "$dest" 0644
    done < <(system_files)
    make_private_dir "$STATE"
    make_private_dir "$GAMES"
    local tmpfiles_root=()
    if [ -n "$ROOT" ]; then
        tmpfiles_root=(--root="$ROOT")
    fi
    systemd-tmpfiles --create --boot --prefix=/tmp/.X11-unix "${tmpfiles_root[@]}" - < "$SRC/ark-server-hub.tmpfiles"

    systemctl daemon-reload
    systemctl enable "$HUB_UNIT"
    if [ "$START" = 1 ]; then
        if [ ${#SOCKETS[@]} -gt 0 ]; then
            systemctl start "${SOCKETS[@]}"
        fi
        if ! systemctl start "$HUB_UNIT"; then
            roll_back "$version" "$old"
        fi
        echo "Started $HUB_UNIT"
    fi
    echo "Ark Server Hub $version is installed. Check the host with: ark-server-hubctl doctor"
}

# VERSION was switched to and didn't start: point `current` back at OLD, put OLD's units back and start it.
# VERSION's folder stays, so it can be tried again once the cause is fixed.
roll_back() {
    local version=$1 old=$2 name dest
    local log="journalctl --unit $HUB_UNIT --boot"
    if ! valid_version "$old" || [[ $old == "$version" || -L $OPT/$old || ! -d $OPT/$old ]]; then
        die "Ark Server Hub $version did not start, and there is no earlier version to go back to. See: $log"
    fi
    echo "Ark Server Hub $version did not start. Going back to $old." >&2
    systemctl stop ${SOCKETS[@]+"${SOCKETS[@]}"} "$HUB_UNIT" || true
    switch_link current "$old"
    switch_link previous "$version"
    while IFS=$'\t' read -r name dest; do
        if [ -f "$OPT/$old/$name" ]; then
            put "$OPT/$old/$name" "$dest" 0644
        fi
    done < <(system_files)
    systemctl daemon-reload
    systemctl reset-failed "$HUB_UNIT" || true
    if ! systemctl start "$HUB_UNIT"; then
        die "Ark Server Hub $version did not start, and neither did $old after switching back. Nothing else was changed. See: $log"
    fi
    die "Ark Server Hub $version did not start, so $OPT_REAL/current points at $old again and $old is running. $version stays in $OPT_REAL/$version. See why with: $log"
}

# Pin the download directory and copy regular files only. Even a concurrent change to the
# download must leave verification and extraction reading the same private copy.
stage_download() {
    python3 -I -S - "$ARCHIVE" "$stage" <<'PY'
import os
import stat
import sys

archive, stage = sys.argv[1:]
directory, name = os.path.split(archive)
os.umask(0o077)
try:
    parent = os.open(directory or ".", os.O_DIRECTORY | os.O_PATH)
    for filename, limit in ((name, 512 << 20), ("SHA256SUMS.txt", 1 << 20), ("SHA256SUMS.txt.minisig", 64 << 10)):
        fd = os.open(filename, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK, dir_fd=parent)
        info = os.fstat(fd)
        if not stat.S_ISREG(info.st_mode):
            sys.exit(f"{filename} must be a regular file")
        if info.st_size > limit:
            sys.exit(f"{filename} exceeds the {limit} byte download limit")
        with os.fdopen(fd, "rb") as source, open(os.path.join(stage, filename), "xb") as target:
            remaining = info.st_size
            while remaining:
                data = source.read(min(remaining, 1024 * 1024))
                if not data:
                    sys.exit(f"{filename} changed while copying")
                target.write(data)
                remaining -= len(data)
            if source.read(1):
                sys.exit(f"{filename} changed while copying")
except OSError as error:
    sys.exit(f"Cannot stage download: {error}")
PY
}

# Check ARCHIVE with this folder's own ark-server-hubctl, unpack it and run its install.sh.
upgrade_from_archive() {
    local name folder unpack status=0 member listing staged version
    [ -f "$ARCHIVE" ] || die "$ARCHIVE is not a file"
    name=${ARCHIVE##*/}
    case "$name" in
        ark-server-hub-*-linux-*.tar.gz) folder=${name%.tar.gz} ;;
        *) die "$name is not an Ark Server Hub Linux archive (ark-server-hub-<version>-linux-<arch>-<role>.tar.gz)" ;;
    esac
    version=${folder#ark-server-hub-}
    version=${version%-linux-*-*}
    valid_version "$version" || die "Invalid release version in archive name."
    [ -x "$SRC/ark-server-hubctl" ] || die "$SRC has no ark-server-hubctl to check the archive with"
    mkdir -p -- "$OPT"
    stage=$(mktemp -d "$OPT/.upgrade.XXXXXX")
    stage_download || die "Nothing was changed: copy $name, SHA256SUMS.txt and SHA256SUMS.txt.minisig into one folder as regular files."
    staged=$stage/$name
    if ! "$SRC/ark-server-hubctl" verify "$staged"; then
        die "Nothing was changed: $name failed its check. Download it, SHA256SUMS.txt and SHA256SUMS.txt.minisig again."
    fi
    listing=$(tar --list --gzip --force-local --file "$staged") || die "Nothing was changed: $name can't be read"
    while IFS= read -r member; do
        case "$member" in
            "$folder/" | "$folder"/[!/]*) ;;
            *) die "Nothing was changed: $name holds $member outside $folder/" ;;
        esac
        case "/$member/" in */../* | */./*) die "Nothing was changed: $name holds the path $member" ;; esac
    done <<<"$listing"
    unpack=$stage/unpacked
    mkdir -m 0700 -- "$unpack"
    tar --extract --gzip --force-local --no-same-owner --no-same-permissions --keep-old-files --file "$staged" --directory "$unpack" ||
        die "Nothing was changed: $name can't be unpacked"
    if [ -L "$unpack/$folder" ] || [ -L "$unpack/$folder/install.sh" ] || [ ! -f "$unpack/$folder/install.sh" ]; then
        die "Nothing was changed: $name has no regular $folder/install.sh"
    fi
    if [[ -e $unpack/$folder/VERSION || -L $unpack/$folder/VERSION ]]; then
        [[ -f $unpack/$folder/VERSION && ! -L $unpack/$folder/VERSION ]] || die "Expected a regular VERSION file."
        [[ $(read_version "$unpack/$folder/VERSION") == "$version" ]] || die "VERSION does not match the verified archive name."
    fi
    /bin/bash -p "$unpack/$folder/install.sh" ${FORWARD[@]+"${FORWARD[@]}"} || status=$?
    exit "$status"
}

uninstall_hub() {
    local active name dest pid running_version
    active=$(systemctl list-units --plain --no-legend --state=active,activating,deactivating,reloading 'ark-hub-game@*' 2>/dev/null | cut -d' ' -f1 | tr '\n' ' ')
    [ -z "${active// /}" ] || die "stop these games first, so none loses its world: ${active% }"
    if [ -e "$UNIT_DIR/$HUB_UNIT" ]; then
        systemctl stop ${SOCKETS[@]+"${SOCKETS[@]}"} "$HUB_UNIT"
        systemctl disable "$HUB_UNIT"
    fi
    while read -r pid running_version; do
        die "an Ark Server Hub daemon (${running_version:-from another folder}, pid $pid) is still running. Stop it, then run this again."
    done < <(running_hubs)
    while IFS=$'\t' read -r name dest; do
        rm -f -- "$dest"
    done < <(system_files)
    if [ "$(readlink -- "$CLI_LINK" 2>/dev/null || true)" = "$OPT_REAL/current/ark-server-hubctl" ]; then
        rm -f -- "$CLI_LINK"
    fi
    if [ "$(readlink -- "$DESKTOP_LINK" 2>/dev/null || true)" = "$OPT_REAL/current/ark-server-hub" ]; then
        rm -f -- "$DESKTOP_LINK"
    fi
    if [ -d "$ROOT/usr/local/share" ]; then
        find "$ROOT/usr/local/share" -type l -lname "$OPT_REAL/current/share/*" -delete
    fi
    systemctl daemon-reload
    rm -rf -- "$OPT" "$ROOT/run/ark-server-hub" # the unit keeps its runtime folder when it stops
    echo "Removed Ark Server Hub. Kept $STATE, $GAMES, the account $SERVICE_USER and the group $SOCKET_GROUP."
}

"$MODE"
