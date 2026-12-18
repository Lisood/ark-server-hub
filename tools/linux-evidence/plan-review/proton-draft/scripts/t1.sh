. /w/lib.sh
unset DISPLAY
cp /w/out/probe.exe /tmp/probe.exe
echo "== first run no DISPLAY (prefix creation)"; date +%s
time timeout 300 bash -c '. /w/lib.sh; P /tmp/probe.exe args hello' | clean
echo "err:"; tail -15 /tmp/err.txt
echo "== second"; time (P /tmp/probe.exe info | clean)
echo "== leftovers right after"; procs
ls -la "$PFX" ; cat "$PFX/version"; du -sh "$PFX"
