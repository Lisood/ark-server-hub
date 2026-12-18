. /w/base.sh
pgrep Xvfb >/dev/null || { rm -f /tmp/.X99-lock; Xvfb :99 -screen 0 1024x768x16 -nolisten tcp >/dev/null 2>&1 & sleep 1; }
export DISPLAY=:99
cp /w/out/probe.exe /tmp/probe2.exe; sed -i 's#/tmp/probe.exe#/tmp/probe2.exe#' /dev/null
bg2() { :; }
c() { rm -f /tmp/out/c.txt; STEAM_COMPAT_DATA_PATH=$1 PROBE_OUT='Z:\tmp\out\c.txt' timeout 60 gosu steam /home/steam/proton/proton run /tmp/probe2.exe certs </dev/null >/dev/null 2>&1; grep CERTS /tmp/out/c.txt; killwine 2>/dev/null; }
n() { rm -rf /tmp/$1; mkdir /tmp/$1; chown steam /tmp/$1; }
echo "with host CA"; n pc1; c /tmp/pc1
mv /etc/ssl/certs /etc/ssl/certs.off; echo "no /etc/ssl/certs, new prefix"; n pc2; c /tmp/pc2; echo "no CA, prefix that had it"; c /tmp/pc1; mv /etc/ssl/certs.off /etc/ssl/certs
mkdir -p /tmp/one; cp /etc/ssl/certs/*ISRG_Root_X1* /tmp/one/ 2>/dev/null; mv /etc/ssl/certs /etc/ssl/certs.off; mkdir /etc/ssl/certs; cp -L /etc/ssl/certs.off/ISRG_Root_X1.pem /etc/ssl/certs/ca-certificates.crt; echo "host bundle holds only one root"; n pc3; c /tmp/pc3; rm -rf /etc/ssl/certs; mv /etc/ssl/certs.off /etc/ssl/certs; echo "bundle back"; c /tmp/pc3
echo "=== live affinity"; bg /tmp/p1 cb sleep 40; wt cb START; G=$(pe sleep); gosu steam taskset -acp 0,2 $G | tail -1; grep Cpus_allowed_list /proc/$G/status; killwine 2>/dev/null
echo "=== 2 different-user access, port reuse in TIME_WAIT"; bg /tmp/p1 tw tcp 127.0.0.1:27021; wt tw; python3 -c "
import socket,time
c=socket.create_connection(('127.0.0.1',27021)); c.sendall(b'x'); c.recv(1); time.sleep(.3)"; G=$(pe tcp); kill -9 $G; sleep 2; ss -tan | grep 27021; rm -f /tmp/out/tw.txt; bg /tmp/p1 tw2 tcp 127.0.0.1:27021; wt tw2; killwine 2>/dev/null
echo "UDP on two interfaces"; ip link add dum0 type dummy; ip addr add 10.77.0.1/24 dev dum0; ip link add dum1 type dummy; ip addr add 10.78.0.1/24 dev dum1; ip link set dum0 up; ip link set dum1 up
bg /tmp/p1 i1 udp 10.77.0.1:7777 A; wt i1; bg /tmp/p2 i2 udp 10.78.0.1:7777 B; wt i2; ss -ulnp | grep 7777; python3 -c "
import socket
for a in ('10.77.0.1','10.78.0.1','127.0.0.1'):
    s=socket.socket(2,2); s.settimeout(2); s.sendto(b'q',(a,7777))
    try: print(a, s.recvfrom(99))
    except OSError as e: print(a,e)"
bg /tmp/p3 i3 udp 127.0.0.1:7777 C; wt i3; ss -ulnp | grep 7777
killwine 2>/dev/null; bg /tmp/p1 i4 udp 10.77.0.1:7777 A; wt i4; bg /tmp/p2 i5 udp 0.0.0.0:7777 B; wt i5
