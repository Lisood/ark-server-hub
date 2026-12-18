. /w/lib.sh
killwine
unset DISPLAY
one() { echo "=== $1"; shift; s=$(date +%s%N); "$@" >/tmp/o.txt 2>/tmp/e2.txt; r=$?; echo "rc=$r ms=$(( ($(date +%s%N)-s)/1000000 ))"; head -c 600 /tmp/o.txt | clean; killwine 2>/dev/null; }
T() { timeout -k 3 40 "$@"; }
export STEAM_COMPAT_DATA_PATH=$PFX
PR="gosu steam /home/steam/proton/proton run /tmp/probe.exe args hi"
one "no display, no machine-id, file stdout" T $PR
python3 -c 'import uuid;print(uuid.uuid4().hex)' > /etc/machine-id
one "no display, machine-id" T $PR
Xvfb :99 -screen 0 1024x768x16 -nolisten tcp >/dev/null 2>&1 & X=$!
sleep 1
export DISPLAY=:99
one "display, machine-id" T $PR
rm /etc/machine-id
one "display, no machine-id" T $PR
unset DISPLAY
kill $X
W=/home/steam/proton/files/bin
export WINEPREFIX=$PFX/pfx
one "plain wine, no display" T gosu steam $W/wine /tmp/probe.exe args hi
WINEDEBUG=-all one "plain wine C:" T gosu steam $W/wine cmd /c echo hi
tail -5 /tmp/e2.txt
