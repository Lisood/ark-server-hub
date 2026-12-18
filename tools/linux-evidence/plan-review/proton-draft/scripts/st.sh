. /w/lib.sh; procs; cat /tmp/err.txt; ls -la /tmp/pfx; date +%s
for p in $(pgrep -f 'wine|\.exe'); do echo $p $(cat /proc/$p/comm) $(cat /proc/$p/wchan); done
