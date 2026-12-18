. /w/lib.sh
export LANG=C.UTF-8; unset LC_ALL; export DISPLAY=:99 WINEDEBUG=-all
pgrep Xvfb >/dev/null || { rm -f /tmp/.X99-lock; Xvfb :99 -screen 0 1024x768x16 -nolisten tcp >/dev/null 2>&1 & sleep 1; }
rm -f /tmp/out/*
bg() { pfx=$1; o=$2; shift 2; (STEAM_COMPAT_DATA_PATH=$pfx PROBE_OUT="Z:\\tmp\\out\\$o.txt" exec gosu steam $TS /home/steam/proton/proton ${VERB:-run} /tmp/probe.exe "$@" </dev/null >/dev/null 2>&1) & BG=$!; }
fg() { pfx=$1; o=$2; shift 2; STEAM_COMPAT_DATA_PATH=$pfx PROBE_OUT="Z:\\tmp\\out\\$o.txt" timeout -k 3 ${TMO:-60} gosu steam $TS /home/steam/proton/proton ${VERB:-run} /tmp/probe.exe "$@" </dev/null >/dev/null 2>&1; echo "$o rc=$? $(tr '\n' '|' </tmp/out/$o.txt)"; }
wt() { for k in $(seq 60); do grep -q "${2:-BOUND\|BINDERR}" /tmp/out/$1.txt 2>/dev/null && break; sleep .25; done; echo "$1: $(tr '\n' '|' </tmp/out/$1.txt)"; }
pe() { for p in $(pgrep -u steam .); do case "$(tr '\0' ' ' </proc/$p/cmdline 2>/dev/null)" in Z:*probe.exe*$1*) echo $p;; esac; done; }
short() { ps -eo pid,ppid,pgid,sid,stat,comm,args --no-headers | grep -i 'wine\|\.exe\|proton' | grep -v grep | cut -c1-120; }
ms() { echo $(( $(date +%s%N)/1000000 )); }
killwine 2>/dev/null
