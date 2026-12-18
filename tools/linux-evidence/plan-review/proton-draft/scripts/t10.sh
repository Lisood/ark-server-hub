. /w/base.sh
echo "=== case-insensitive lookup"
mkdir -p /vol/c; cd /vol/c; rm -rf *
printf LOWER > foo.ini; printf UPPER > FOO.ini; printf MIXED > Foo.ini; mkdir Saved saved; printf a > Saved/x; printf b > saved/y; chown -R steam .
ls -U -1
for f in foo.ini FOO.ini Foo.ini fOO.INI FOO.INI; do fg /tmp/p1 c cat "Z:\\vol\\c\\$f" | sed 's/START[^|]*|//'; rm -f /tmp/out/c.txt; done
fg /tmp/p1 c ls 'Z:\vol\c'; rm -f /tmp/out/c.txt
fg /tmp/p1 c ls 'Z:\vol\c\SAVED'; rm -f /tmp/out/c.txt
echo "reverse creation"; mkdir -p /vol/c2; cd /vol/c2; rm -f *; printf MIXED > Foo.ini; printf UPPER > FOO.ini; printf LOWER > foo.ini; chown -R steam .; ls -U -1
fg /tmp/p1 c cat 'Z:\vol\c2\fOO.INI'; rm -f /tmp/out/c.txt
echo "only one spelling, write other spelling"; mkdir -p /vol/c3; cd /vol/c3; rm -f *; printf A > GameUserSettings.ini; chown -R steam .; fg /tmp/p1 c put 'Z:\vol\c3\gameusersettings.INI' B; ls -1; cat *; echo; rm -f /tmp/out/c.txt
echo "rename by PE to different case"; fg /tmp/p1 c mv 'Z:\vol\c3\GAMEUSERSETTINGS.INI' 'Z:\vol\c3\gus.ini'; ls -1; rm -f /tmp/out/c.txt
echo "case fold non-ASCII"; printf E > Ärger.txt; chown steam *; fg /tmp/p1 c cat 'Z:\vol\c3\äRGER.TXT'; rm -f /tmp/out/c.txt
echo "deny names: aux, trailing dot/space, colon"; printf z > 'a:b.txt'; printf z > 'dot.'; printf z > 'x '; printf z > aux.txt; fg /tmp/p1 c ls 'Z:\vol\c3'; rm -f /tmp/out/c.txt
ln -s /vol/c3 /vol/link 2>/dev/null; fg /tmp/p1 c ls 'Z:\vol\link'; rm -f /tmp/out/c.txt
echo "=== time zone"
ls -l /etc/localtime; cat /etc/timezone 2>/dev/null; ls /usr/share/zoneinfo 2>/dev/null | wc -l; date
i() { rm -f /tmp/out/i.txt; fg /tmp/p1 i info | sed 's/START[^|]*|//'; killwine 2>/dev/null; }
echo "unset"; i
echo "TZ=Australia/Sydney"; TZ=Australia/Sydney i
echo "TZ=:Australia/Sydney"; TZ=:Australia/Sydney i
echo "TZ=AEST-10"; TZ=AEST-10 i
echo "TZ=Bad/Zone"; TZ=Bad/Zone i
rm -f /etc/localtime; echo "no localtime"; i
if [ -e /usr/share/zoneinfo/America/New_York ]; then ln -s /usr/share/zoneinfo/America/New_York /etc/localtime; echo "localtime=New_York"; i; echo "localtime=NY TZ=Europe/Berlin"; TZ=Europe/Berlin i; fi
echo "second PE with other TZ in a live prefix"; unset TZ; bg /tmp/p1 z sleep 20; wt z START; rm -f /tmp/out/i.txt; TZ=Asia/Tokyo fg /tmp/p1 i info; killwine 2>/dev/null
rm -f /etc/localtime; ln -s /usr/share/zoneinfo/Etc/UTC /etc/localtime
echo "=== cpus"; nproc; grep -c processor /proc/cpuinfo
echo "taskset 2 cpus"; TS="taskset -c 1,3" i
echo "taskset 1"; TS="taskset -c 2" i
TS=
echo "affinity changed after start"; bg /tmp/p1 z sleep 30; wt z START; taskset -acp 0 $(pe sleep) >/dev/null; rm -f /tmp/out/i.txt;  fg /tmp/p1 i info; killwine 2>/dev/null
echo "=== env"; rm -f /tmp/out/i.txt; http_proxy=http://127.0.0.1:9 HTTPS_PROXY=http://127.0.0.1:9 no_proxy=localhost SECRET_X=abc fg /tmp/p1 i env proxy; rm -f /tmp/out/i.txt; SECRET_X=abc fg /tmp/p1 i env secret
rm -f /tmp/out/i.txt; fg /tmp/p1 i env steam; rm -f /tmp/out/i.txt; fg /tmp/p1 i env path | tr '|' '\n' | cut -c1-120
echo "=== crash"; cat /proc/sys/kernel/core_pattern; ulimit -c; ulimit -c unlimited; cd /vol/c; rm -f /tmp/out/i.txt; T=$(ms); fg /tmp/p1 i crash; echo "$(( $(ms)-T ))ms"; short; find /vol /tmp /home/steam/*.dmp /tmp/p1/pfx/drive_c/users -xdev -newer /tmp/out/i.txt \( -name 'core*' -o -name '*.dmp' -o -name '*.mdmp' -o -name '*crash*' \) 2>/dev/null | head; find / -maxdepth 1 -name 'core*'
