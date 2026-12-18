. /w/ul.sh
kw
snap() { ps -eo pid,ppid,etimes,stat,args --no-headers | grep -i 'umu-run\|exe\|wine\|proton/proton' | grep -v 'grep\|timeout -k' | cut -c1-130; for p in $(pgrep -u ubuntu .); do echo "$p $(cat /proc/$p/comm) $(cat /proc/$p/wchan 2>/dev/null)"; done | grep -v ' 0$' | head -20; }
loop() { f=0; for i in $(seq $1); do umu lp 25 /vol/probe.exe args x >/tmp/l; if ! grep -q 'rc=0' /tmp/l; then f=$((f+1)); echo "fail $i: $(cat /tmp/l)"; tail -2 /run/xd/lp.log; kw; fi; rm -f /vol/out/lp.txt; done; echo "fails $f of $1"; }
hang() { # run in background and snapshot if no START in 18 s
  for i in $(seq $1); do rm -f /vol/out/hg.txt; (umu hg 25 /vol/probe.exe args x >/dev/null) & for k in $(seq 72); do grep -q END /vol/out/hg.txt 2>/dev/null && break; sleep .25; done; if ! grep -q END /vol/out/hg.txt 2>/dev/null; then echo "HANG at $i"; snap; tail -3 /run/xd/hg.log; wait; kw; h=$((h+1)); else wait; fi; done; echo "hangs ${h:-0} of $1"; }
h=0; E=(UMU_RUNTIME_UPDATE=0); echo "default verb"; hang 25
h=0; E=(UMU_RUNTIME_UPDATE=0 PROTON_VERB=run); echo "verb run"; hang 15
