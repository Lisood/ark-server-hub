. /w/lib.sh
export LANG=C.UTF-8; unset LC_ALL; export DISPLAY=:99 WINEDEBUG=-all
killwine 2>/dev/null
pgrep Xvfb >/dev/null || (Xvfb :99 -screen 0 1024x768x16 -nolisten tcp >/dev/null 2>&1 &)
command -v ss ip strace >/dev/null || (apt-get update -qq && apt-get install -y -qq iproute2 strace >/dev/null 2>&1)
command -v ss ip strace
for i in 1 2 3; do [ -d /tmp/p$i ] || { cp -a /tmp/pfx /tmp/p$i; rm -f /tmp/p$i/pfx.lock; }; done
ip link add dum0 type dummy 2>/dev/null; ip addr add 10.77.0.1/24 dev dum0 2>/dev/null; ip addr add 10.77.0.2/24 dev dum0 2>/dev/null; ip link set dum0 up
ip -4 -br addr
rm -f /tmp/out/s*.txt
bg() { pfx=$1; o=$2; shift 2; (STEAM_COMPAT_DATA_PATH=$pfx PROBE_OUT="Z:\\tmp\\out\\$o.txt" exec gosu steam /home/steam/proton/proton run /tmp/probe.exe "$@" </dev/null >/dev/null 2>&1) & }
wt() { for k in $(seq 40); do grep -q "BOUND\|BINDERR" /tmp/out/$1.txt 2>/dev/null && break; sleep .5; done; echo "$1: $(tr '\n' '|' </tmp/out/$1.txt)"; }
cp /w/out/probe.exe /tmp/probe.exe
echo "=== TCP 0.0.0.0:27020 + UDP 0.0.0.0:7777"
bg /tmp/p1 s1 tcp 0.0.0.0:27020; wt s1
bg /tmp/p1 s2 udp 0.0.0.0:7777 A; wt s2
python3 - <<'E'
import socket
c=socket.create_connection(("127.0.0.1",27020)); c.sendall(b"hello"); print("echo", c.recv(9)); globals()['c']=c
import subprocess,time; time.sleep(.5); print(subprocess.run("ss -tnpe state established '( sport = :27020 )'; ss -tlnpe; ss -ulnpe",shell=True,capture_output=True,text=True).stdout)
E
procs
echo "cgroup:"; for p in $(pgrep -f 'probe.exe|wineserver'); do echo "$p comm=$(cat /proc/$p/comm) exe=$(readlink /proc/$p/exe) cmd=$(tr '\0' ' ' </proc/$p/cmdline) sock=$(ls -l /proc/$p/fd | grep -c socket:)"; done
echo "=== tcp: second bind same port"
bg /tmp/p2 s3 tcp 0.0.0.0:27020; wt s3
bg /tmp/p2 s4 tcp 127.0.0.1:27020; wt s4
bg /tmp/p1 s5 tcp 127.0.0.1:27020; wt s5
echo "linux-side bind:"; python3 - <<'E'
import socket
for fam,t,n in ((2,1,"tcp"),(2,2,"udp")):
  for addr,port in (("0.0.0.0",27020 if t==1 else 7777),("127.0.0.1",27020 if t==1 else 7777)):
    for re in (0,1):
      s=socket.socket(fam,t)
      if re: s.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR,1)
      try: s.bind((addr,port)); print(n,addr,"reuse",re,"BOUND")
      except OSError as e: print(n,addr,"reuse",re,e)
      s.close()
E
echo "=== udp second bind same wildcard port, other prefix / same prefix"
bg /tmp/p2 s6 udp 0.0.0.0:7777 B; wt s6
bg /tmp/p1 s7 udp 0.0.0.0:7777 C; wt s7
ss -ulnpe; ss -tlnpe
killwine 2>/dev/null
