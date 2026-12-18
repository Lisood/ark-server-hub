. /w/lib.sh
export LANG=C.UTF-8; unset LC_ALL; export DISPLAY=:99 WINEDEBUG=-all
(apt-get update -qq && apt-get install -y -qq iproute2 strace) >/dev/null 2>&1
python3 -c 'import uuid;print(uuid.uuid4().hex)' > /etc/machine-id
Xvfb :99 -screen 0 1024x768x16 -nolisten tcp >/dev/null 2>&1 &
sleep 1
cp /w/out/probe.exe /tmp/probe.exe; mkdir -p /tmp/out; chown steam /tmp/out
s=$(date +%s%N); PROBE_OUT='Z:\tmp\out\first.txt' P /tmp/probe.exe args hi </dev/null >/dev/null; echo "first start rc=$? ms=$((($(date +%s%N)-s)/1000000))"; cat /tmp/out/first.txt; cat /tmp/err.txt
s=$(date +%s%N); /home/steam/proton/files/bin/wineserver --version; WINEPREFIX=$PFX/pfx timeout 60 gosu steam /home/steam/proton/files/bin/wineserver -w; echo "wineserver -w rc=$? ms=$((($(date +%s%N)-s)/1000000))"
WINEPREFIX=$PFX/pfx gosu steam /home/steam/proton/files/bin/wineserver -k; echo "wineserver -k rc=$?"; sleep 1; procs
du -sh $PFX | cat; du -sh --apparent-size $PFX; cat $PFX/version
for i in 1 2 3; do cp -a $PFX /tmp/p$i; rm -f /tmp/p$i/pfx.lock; done
