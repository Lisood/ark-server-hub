. /w/lib.sh
killwine
python3 -c 'import uuid;print(uuid.uuid4().hex)' > /etc/machine-id
pgrep Xvfb >/dev/null || (Xvfb :99 -screen 0 1024x768x16 -nolisten tcp >/dev/null 2>&1 &)
sleep 1
timeout 400 python3 /w/args.py "$@"
ls /tmp/out; cat /tmp/out/o1.txt
