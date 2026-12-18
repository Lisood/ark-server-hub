. /w/ul.sh
kw
echo "=== CPU topology + real affinity"; (E=(WINE_CPU_TOPOLOGY=2:1,3 UMU_RUNTIME_UPDATE=0); umu cpu2 40 /vol/probe.exe sleep 6) & sleep 7; G=$(for p in $(pgrep -u ubuntu .); do case "$(tr '\0' ' ' </proc/$p/cmdline)" in Z:*) echo $p;; esac; done); grep Cpus_allowed_list /proc/$G/status; wait
echo "taskset 1,3 umu"; sed 's/timeout -k 5 $t umu-run/timeout -k 5 $t taskset -c 1,3 umu-run/' /w/ul.sh >/tmp/ult.sh; ( . /tmp/ult.sh; E=(UMU_RUNTIME_UPDATE=0); umu cpu3 40 /vol/probe.exe info; E=(UMU_RUNTIME_UPDATE=0 WINE_CPU_TOPOLOGY=2:1,3); umu cpu4 40 /vol/probe.exe info )
. /w/ul.sh
echo "=== directories visible"
for d in /var/lib/hub /srv/hub /games/x /data/x /mnt/x /opt/x /media/x /home/other /run/media/x /etc/x /usr/local/x /root/x "/data/sp äce" /tmp/x /var/tmp/x /run/x; do mkdir -p "$d"; echo hi >"$d/f.txt"; chmod -R a+rX "$d"; done; chmod 755 /root
chk() { for d in /var/lib/hub /srv/hub /games/x /data/x /mnt/x /opt/x /media/x /home/other /run/media/x /etc/x /usr/local/x "/data/sp äce" /tmp/x /var/tmp/x /run/x; do umu chk 30 /vol/probe.exe cat "Z:$(echo "$d/f.txt" | tr / '\\')" | sed 's/.*CAT//' | tr '\n' ' ' | sed "s|^|$d: |"; rm -f /vol/out/chk.txt; echo; done; }
E=(UMU_RUNTIME_UPDATE=0); echo "-- default"; chk
E=(UMU_RUNTIME_UPDATE=0 'PRESSURE_VESSEL_FILESYSTEMS_RW=/var/lib/hub:/games/x:/data/x:/data/sp äce:/usr/local/x:/etc/x:/run/x:/var/tmp/x'); echo "-- FILESYSTEMS_RW"; chk; grep -i 'W:\|reserved' /run/xd/chk.log | head
E=(UMU_RUNTIME_UPDATE=0 STEAM_COMPAT_MOUNTS=/var/lib/hub:/games/x); echo "-- STEAM_COMPAT_MOUNTS"; umu chk 30 /vol/probe.exe cat 'Z:\games\x\f.txt'; grep 'STEAM_COMPAT_MOUNTS' /run/xd/chk.log
E=(UMU_RUNTIME_UPDATE=0 STEAM_COMPAT_INSTALL_PATH=/games/x); umu ci 30 /vol/probe.exe cat 'Z:\games\x\f.txt'; grep 'STEAM_COMPAT_INSTALL_PATH' /run/xd/ci.log
mkdir -p /games/real; echo s >/games/real/f.txt; ln -sfn /games/real /srv/hub/link; E=(UMU_RUNTIME_UPDATE=0); umu sl 30 /vol/probe.exe cat 'Z:\srv\hub\link\f.txt'
E=(UMU_RUNTIME_UPDATE=0 PRESSURE_VESSEL_FILESYSTEMS_RW=/srv/hub/link); umu sl2 30 /vol/probe.exe cat 'Z:\srv\hub\link\f.txt'
E=(UMU_RUNTIME_UPDATE=0 PRESSURE_VESSEL_FILESYSTEMS_RW=/does/not/exist); umu ne 30 /vol/probe.exe args x; grep -i does/not /run/xd/ne.log | head -2
chown ubuntu /games/x; E=(UMU_RUNTIME_UPDATE=0); umu wr 30 /vol/probe.exe put 'Z:\games\x\new.txt' data; ls /games/x; umu wr2 30 /vol/probe.exe put 'Z:\var\tmp\x\new.txt' data
E=()
