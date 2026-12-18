. /w/ul.sh
kw
E=(UMU_RUNTIME_UPDATE=0)
f=0; for i in $(seq 60); do rm -f /vol/out/chk.txt; (umu chk 40 /vol/probe.exe cat 'Z:\data\x\f.txt' >/tmp/l2) & for k in $(seq 100); do sleep .25; grep -q END /vol/out/chk.txt 2>/dev/null && break; done
 if ! grep -q END /vol/out/chk.txt 2>/dev/null; then f=$((f+1)); echo "HANG at $i"; ps -eo pid,ppid,etimes,stat,args --no-headers | grep -i 'umu-run\|exe\|wine\|proton/proton' | grep -v 'grep\|timeout -k' | cut -c1-130; for p in $(pgrep -u ubuntu .); do echo "$p $(cat /proc/$p/comm) $(cat /proc/$p/wchan 2>/dev/null)"; done; tail -4 /run/xd/chk.log; wait; kw; else wait; fi; done; echo "hangs $f of 60"
