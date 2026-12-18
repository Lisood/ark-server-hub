. /w/base.sh
n() { echo "--- $1"; shift; rm -f /tmp/out/n.txt; T=$(ms); TMO=25 "$@"; echo "   $(( $(ms)-T ))ms leftover: $(short | awk '{print $6}' | sort | uniq -c | tr '\n' ' ')"; killwine 2>/dev/null; }
unset DISPLAY
n "no DISPLAY, steam.exe route" fg /tmp/p1 n args x
export UMU_ID=umu-2430930; n "no DISPLAY, umu.exe route" fg /tmp/p1 n args x; unset UMU_ID
VERB=runinprefix n "no DISPLAY, runinprefix" fg /tmp/p1 n args x
export DISPLAY=:77; n "dead DISPLAY" fg /tmp/p1 n args x
unset DISPLAY
export WINEDLLOVERRIDES="winex11.drv=d;winewayland.drv=d"; n "no DISPLAY, x11+wayland driver disabled" fg /tmp/p1 n args x; unset WINEDLLOVERRIDES
export PROTON_ENABLE_WAYLAND=1; n "no DISPLAY, PROTON_ENABLE_WAYLAND" fg /tmp/p1 n args x; unset PROTON_ENABLE_WAYLAND
echo "Graphics=null in registry"
cp -a /tmp/p1 /tmp/pn; rm -f /tmp/pn/pfx.lock
export DISPLAY=:99; TMO=30 VERB=runinprefix; STEAM_COMPAT_DATA_PATH=/tmp/pn gosu steam timeout 40 /home/steam/proton/proton runinprefix reg add 'HKCU\Software\Wine\Drivers' /v Graphics /d null /f 2>/dev/null </dev/null; unset VERB; sleep 2; killwine 2>/dev/null; unset DISPLAY
n "no DISPLAY, Graphics=null" fg /tmp/pn n args x
n "no DISPLAY, Graphics=null again" fg /tmp/pn n args x
echo "new prefix, no display"; mkdir -p /tmp/pz; chown steam /tmp/pz; n "fresh prefix no display" fg /tmp/pz n args x; ls /tmp/pz; cat /tmp/pz/version
echo "=== where it hangs (no DISPLAY, steam route)"
bg /tmp/p1 hang args x; sleep 12; cat /tmp/out/hang.txt 2>/dev/null; short; for p in $(pgrep -f 'probe.exe|explorer.exe|steam.exe'); do echo "$p $(cat /proc/$p/comm) $(cat /proc/$p/wchan)"; done
killwine 2>/dev/null
echo "=== -displayfd"
for i in 1 2; do T=$(ms); : >/tmp/dn$i; Xvfb -displayfd 5 -screen 0 640x480x8 -nolisten tcp 5>/tmp/dn$i >/dev/null 2>/tmp/xe$i & for k in $(seq 50); do [ -s /tmp/dn$i ] && break; sleep .05; done; echo "display $(cat /tmp/dn$i) in $(( $(ms)-T ))ms"; done; ls /tmp/.X11-unix /tmp/.X*-lock
echo "as steam user, parallel 4x3"
for r in 1 2 3; do for i in 1 2 3 4; do ( : >/tmp/q$i; chown steam /tmp/q$i; exec gosu steam Xvfb -displayfd 5 -screen 0 640x480x8 -nolisten tcp -nolisten unix 5>/tmp/q$i >/dev/null 2>/tmp/qe$i ) & done; sleep 2; echo "round $r: $(cat /tmp/q1 /tmp/q2 /tmp/q3 /tmp/q4 | tr '\n' ' ')  $(cat /tmp/qe? | head -2)"; pkill -u steam Xvfb; sleep .5; done
pkill -f 'Xvfb -displayfd'; sleep .5
echo "=== 4 games each own Xvfb in parallel"
for i in 0 1 2 3; do ( P=/tmp/p$i; [ $i = 0 ] && P=/tmp/pn; : >/tmp/g$i; chown steam /tmp/g$i; gosu steam Xvfb -displayfd 5 -screen 0 640x480x8 -nolisten tcp 5>/tmp/g$i >/dev/null 2>&1 & for k in $(seq 60); do [ -s /tmp/g$i ] && break; sleep .05; done; DISPLAY=:$(cat /tmp/g$i) ; export DISPLAY; bg $P par$i sleep 60; wait ) & done
for i in 0 1 2 3; do wt par$i START; done; ps -eo pid,rss,args | grep '[X]vfb -displayfd'
echo "=== kill -9 one Xvfb"; V=$(pgrep -u steam -f 'Xvfb -displayfd' | head -1); for p in $(pe sleep); do echo "PE $p DISPLAY=$(tr '\0' '\n' </proc/$p/environ | grep ^DISPLAY)"; done; kill -9 $V; sleep 4; echo "PEs left: $(pe sleep | tr '\n' ' ')"; short | awk '{print $6}' | sort | uniq -c | tr '\n' ' '
ls /tmp/.X11-unix/ /tmp/.X*-lock
killwine 2>/dev/null; pkill -u steam Xvfb
