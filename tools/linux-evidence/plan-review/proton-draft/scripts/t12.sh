. /w/base.sh
unset DISPLAY
cp /w/out/probe-gui.exe /tmp/probe-gui.exe
echo "--- GUI subsystem PE, no DISPLAY"; T=$(ms); STEAM_COMPAT_DATA_PATH=/tmp/p1 PROBE_OUT='Z:\tmp\out\gui.txt' timeout -k 2 25 gosu steam /home/steam/proton/proton run /tmp/probe-gui.exe args x </dev/null >/dev/null 2>&1; echo "rc=$? $(( $(ms)-T ))ms"; cat /tmp/out/gui.txt; killwine 2>/dev/null
pkill Xvfb; sleep .5; rm -f /tmp/.X*-lock /tmp/.X11-unix/*; D=/run/xd; mkdir -p $D; chmod 777 $D; rm -f $D/*
echo "=== steam user, parallel 4 x 5, stale lock :0 present"; echo "      9999" >/tmp/.X0-lock
for r in 1 2 3 4 5; do for i in 1 2 3 4; do ( exec gosu steam Xvfb -displayfd 5 -screen 0 640x480x8 -nolisten tcp 5>$D/q$i >/dev/null 2>$D/qe$i ) & done; sleep 1.5; echo "round $r: $(cat $D/q? | tr '\n' ' ') $(cat $D/qe? | head -1)"; pkill -f 'Xvfb -displayfd'; sleep .5; done
echo "after SIGTERM: $(ls /tmp/.X11-unix /tmp/.X*-lock | tr '\n' ' ')"
echo "=== 4 games each own Xvfb"
G() { i=$1; gosu steam Xvfb -displayfd 5 -screen 0 640x480x8 -nolisten tcp 5>$D/g$i >/dev/null 2>&1 & for k in $(seq 60); do [ -s $D/g$i ] && break; sleep .05; done; DISPLAY=:$(cat $D/g$i); export DISPLAY; bg $2 par$i sleep 90; }
G 1 /tmp/p1; G 2 /tmp/p2; G 3 /tmp/p3; G 4 /tmp/pn
for i in 1 2 3 4; do wt par$i START; done; ps -eo pid,rss,args | grep '[X]vfb -displayfd'
for p in $(pe sleep); do echo "PE $p $(tr '\0' '\n' </proc/$p/environ | grep ^DISPLAY)"; done
V=$(pgrep -f 'Xvfb -displayfd' | head -1); echo "kill -9 Xvfb $V"; kill -9 $V; sleep 4; echo "PEs left: $(pe sleep | tr '\n' ' ')"; short | awk '{print $6}' | sort | uniq -c | tr '\n' ' '; echo
echo "in the prefix that lost its display: second run on a prefix"; rm -f /tmp/out/par1b.txt; export DISPLAY=:$(cat $D/g1); TMO=15 fg /tmp/p1 par1b args x
echo "SIGTERM Xvfb 2"; V=$(pgrep -f 'Xvfb -displayfd' | head -1); kill $V; sleep 3; echo "PEs left: $(pe sleep | tr '\n' ' ')"
killwine 2>/dev/null; pkill Xvfb; sleep 1; ls /tmp/.X11-unix /tmp/.X*-lock
echo "=== no X socket dir writable: fresh /tmp/.X11-unix absent, as steam"; rm -rf /tmp/.X11-unix /tmp/.X*-lock; gosu steam Xvfb -displayfd 5 -screen 0 640x480x8 -nolisten tcp 5>$D/z 2>$D/ze >/dev/null & sleep 1; cat $D/z $D/ze; ls -ld /tmp/.X11-unix; pkill Xvfb
