. /w/lib.sh
export LANG=C.UTF-8; unset LC_ALL; export DISPLAY=:99 WINEDEBUG=-all
rm -f /tmp/out/*.txt
bg() { pfx=$1; o=$2; shift 2; (STEAM_COMPAT_DATA_PATH=$pfx PROBE_OUT="Z:\\tmp\\out\\$o.txt" exec gosu steam /home/steam/proton/proton run /tmp/probe.exe "$@" </dev/null >/dev/null 2>&1) & }
wt() { for k in $(seq 40); do grep -q "BOUND\|BINDERR" /tmp/out/$1.txt 2>/dev/null && break; sleep .5; done; echo "$1: $(tr '\n' '|' </tmp/out/$1.txt)"; }
killwine 2>/dev/null
# a peer in its own namespace on a veth so replies really cross an interface
ip link del v0 2>/dev/null; ip netns del peer 2>/dev/null
ip link add v0 type veth peer name v1; ip addr add 10.88.0.1/24 dev v0; ip addr add 10.88.0.2/24 dev v0; ip link set v0 up
unshare -n sleep 900 & sleep .5; N=$!; ip link set v1 netns $N
nsenter -t $N -n ip addr add 10.88.0.9/24 dev v1; nsenter -t $N -n ip link set v1 up; nsenter -t $N -n ip route add default via 10.88.0.1
ask() { $1 python3 - "$2" "$3" <<'E'
import socket,sys
s=socket.socket(2,2); s.settimeout(2); s.sendto(b"q",(sys.argv[1],int(sys.argv[2])))
try: print("ask",sys.argv[1], "->", s.recvfrom(99))
except OSError as e: print("ask",sys.argv[1],"->",e)
E
}
PEER="nsenter -t $N -n"
echo "=== same port, two addresses on one interface, separate prefixes"
bg /tmp/p1 m1 udp 10.88.0.1:7777 A; wt m1
bg /tmp/p2 m2 udp 10.88.0.2:7777 B; wt m2
ss -ulnpe | grep -v State
ask "$PEER" 10.88.0.1 7777; ask "$PEER" 10.88.0.2 7777
echo "=== only B on .2 (secondary)"
killwine 2>/dev/null; rm -f /tmp/out/*
bg /tmp/p2 m3 udp 10.88.0.2:7777 B; wt m3
ss -ulnpe | grep -v State
ask "$PEER" 10.88.0.2 7777; ask "$PEER" 10.88.0.1 7777; ask "" 127.0.0.1 7777; ask "" 10.88.0.2 7777; ask "" 10.77.0.2 7777
echo "=== different interface, same port"
bg /tmp/p1 m4 udp 10.77.0.1:7777 A; wt m4
ss -ulnpe | grep -v State
ask "$PEER" 10.88.0.2 7777; ask "$PEER" 10.77.0.1 7777
echo "=== wildcard C after specific B"
bg /tmp/p3 m5 udp 0.0.0.0:7777 C; wt m5
ss -ulnpe | grep -v State
ask "$PEER" 10.88.0.2 7777;ask "$PEER" 10.77.0.1 7777; ask "$PEER" 172.17.0.3 7777
for f in /tmp/out/*; do echo $f; cat $f; done
echo "=== linux python udp probe vs these"; python3 - <<'E'
import socket
for a in ("0.0.0.0","127.0.0.1","10.88.0.1","10.88.0.2","10.77.0.1","172.17.0.3"):
    s=socket.socket(2,2)
    try: s.bind((a,7777)); print(a,"BOUND free")
    except OSError as e: print(a,e)
    s.close()
E
killwine 2>/dev/null
echo "=== TCP per address"; rm -f /tmp/out/*
bg /tmp/p1 t1 tcp 10.88.0.1:27020; wt t1
bg /tmp/p2 t2 tcp 10.88.0.2:27020; wt t2
bg /tmp/p3 t3 tcp 10.88.0.1:27020; wt t3
ss -tlnp | grep -v State
echo "=== kill -9 the PE and wineserver after accept, rebind"
$PEER python3 - <<'E' &
import socket,time
c=socket.create_connection(("10.88.0.1",27020)); c.sendall(b"x"); print("e",c.recv(5)); time.sleep(12)
E
sleep 1
G=$(pgrep -f 'probe.exe tcp 10.88.0.1' | tail -1); echo "PE $G $(tr '\0' ' ' </proc/$G/cmdline | cut -c1-50)"; kill -9 $G; sleep 1
echo "after PE kill:"; ss -tanp | grep 27020
S=$(pgrep -f 'probe.exe tcp 10.88.0.1'); echo "left: $S"
bg /tmp/p1 t4 tcp 10.88.0.1:27020; wt t4
ss -tanp | grep 27020
kill $N; killwine 2>/dev/null
