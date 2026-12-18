. /w/base.sh
WS=/home/steam/proton/files/bin/wineserver
echo "=== A: SIGKILL only the PE"
bg /tmp/p1 a sleep 300; wt a START; G=$(pe sleep); short
echo "environ has prefix: $(tr '\0' '\n' </proc/$G/environ | grep -c '^WINEPREFIX=\|^STEAM_COMPAT_DATA_PATH=')  cwd=$(readlink /proc/$G/cwd)"
echo "maps: $(grep -c probe.exe /proc/$G/maps) $(grep probe.exe /proc/$G/maps | head -2 | tr '\n' ';')"
echo "fd to exe: $(ls -l /proc/$G/fd | grep -c probe.exe)"
T=$(ms); kill -9 $G; wait $BG; echo "proton returned rc=$? after $(( $(ms)-T ))ms"; short
sleep 8; echo "--- 8s later"; short
echo "=== B: SIGKILL the proton python + steam.exe, PE stays?"
bg /tmp/p1 b sleep 300; wt b START; G=$(pe sleep)
kill -9 $BG; sleep 1; echo "after kill of python: PE alive? $(pe sleep)"; pkill -9 -x steam.exe; sleep 1; echo "after kill of steam.exe: PE alive? $(pe sleep)"; short
echo "--- second 'run' on same prefix while PE lives"; T=$(ms); fg /tmp/p1 b2 args two; echo "$(( $(ms)-T ))ms"
echo "--- waitforexitandrun on same prefix while PE lives (15s limit)"; T=$(ms); TMO=15 VERB=waitforexitandrun fg /tmp/p1 b3 args three; echo "$(( $(ms)-T ))ms"; short | grep -c wineserver
echo "--- wineserver -k"; T=$(ms); WINEPREFIX=/tmp/p1/pfx gosu steam $WS -k; echo "rc=$? $(( $(ms)-T ))ms PE alive? $(pe sleep)"; short
killwine 2>/dev/null
echo "=== C: SIGTERM to proton python"
bg /tmp/p1 c sleep 300; wt c START; kill -TERM $BG; wait $BG; echo "rc=$?"; sleep 2; echo "PE alive? $(pe sleep)"; cat /tmp/out/c.txt; short | head -4
killwine 2>/dev/null
echo "=== D: SIGTERM to PE"
bg /tmp/p1 d sleep 300; wt d START; G=$(pe sleep); kill -TERM $G; sleep 2; echo "PE alive? $(pe sleep)"; cat /tmp/out/d.txt
echo "SIGINT"; G=$(pe sleep); [ -n "$G" ] && kill -INT $G; sleep 2; echo "PE alive? $(pe sleep)"; cat /tmp/out/d.txt; killwine 2>/dev/null
echo "=== E: SIGTERM to every process (as systemd control-group)"
bg /tmp/p1 e sleep 300; wt e START; T=$(ms); kill -TERM $(pgrep -u steam .); for i in $(seq 40); do [ -z "$(pgrep -u steam .)" ] && break; sleep .25; done; echo "$(( $(ms)-T ))ms"; cat /tmp/out/e.txt; short
killwine 2>/dev/null
echo "=== F: PE leaves a detached child, proton run return?"
printf 'Z:\\tmp\\probe.exe\nsleep 20' >/tmp/out/line.txt; chmod a+r /tmp/out/line.txt
bg /tmp/p1 f relay 'Z:\tmp\out\line.txt'; wt f START; sleep 2; G=$(pe relay); T=$(ms); kill -9 $G; wait $BG; echo "proton rc=$? $(( $(ms)-T ))ms; child alive: $(pe sleep)"
TMO=12 VERB=waitforexitandrun fg /tmp/p1 f2 args x
killwine 2>/dev/null
echo "=== G: kill -9 wineserver while PE runs"
bg /tmp/p1 g sleep 300; wt g START; pkill -9 wineserver; sleep 3; echo "PE alive? $(pe sleep)"; short; killwine 2>/dev/null
echo "=== H: wine services idle after normal exit"
fg /tmp/p1 h args x; for i in 0 1 2 3 4 6 8; do echo "t=${i}: $(short | wc -l)"; sleep 1; done
