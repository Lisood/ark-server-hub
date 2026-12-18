. /w/base.sh
pgrep Xvfb >/dev/null || { rm -f /tmp/.X99-lock; Xvfb :99 -screen 0 1024x768x16 -nolisten tcp >/dev/null 2>&1 & sleep 1; }
export DISPLAY=:99
cp /w/out/probe.exe /tmp/probe3.exe
c() { rm -f /tmp/out/c.txt; STEAM_COMPAT_DATA_PATH=/tmp/pc4 PROBE_OUT='Z:\tmp\out\c.txt' timeout 60 gosu steam /home/steam/proton/proton run /tmp/probe3.exe "$@" </dev/null >/dev/null 2>&1; grep 'CERTS\|ADDED' /tmp/out/c.txt; killwine 2>/dev/null; }
rm -rf /tmp/pc4; mkdir /tmp/pc4; chown steam /tmp/pc4
python3 - <<'E'
import ssl
for n in ("Amazon_Root_CA_1",):
    open("/tmp/a.der","wb").write(ssl.PEM_cert_to_DER_cert(open(f"/etc/ssl/certs/{n}.pem").read()))
E
mv /etc/ssl/certs /etc/ssl/certs.off; c certs; c certadd ROOT 'Z:\tmp\a.der'; c certadd CA 'Z:\tmp\a.der'; c certs; sleep 4; c certs; grep -c 'SystemCertificates.*Root.*Certificates' /tmp/pc4/pfx/system.reg; mv /etc/ssl/certs.off /etc/ssl/certs; echo "bundle back"; c certs
echo "same, wineserver left to flush (no kill -9)"; mv /etc/ssl/certs /etc/ssl/certs.off
rm -rf /tmp/pc4; mkdir /tmp/pc4; chown steam /tmp/pc4; killwine() { sleep 5; }; c certs; c certadd ROOT 'Z:\tmp\a.der'; c certadd CA 'Z:\tmp\a.der'; c certs; c certs; mv /etc/ssl/certs.off /etc/ssl/certs
echo "kill -9 of wineserver loses registry writes?  (first block used kill -9 one second after each run)"
