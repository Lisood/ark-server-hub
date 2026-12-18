. /w/ul.sh
echo "=== process tree under umu"
(umu tree 40 /vol/probe.exe sleep 8) & sleep 6
ps -eo pid,ppid,sid,user,rss,args --no-headers | grep -i 'umu\|exe\|wine\|bwrap\|pressure\|pv-\|proton' | grep -v 'grep\|timeout -k' | cut -c1-210
G=$(for p in $(pgrep -u ubuntu .); do case "$(tr '\0' ' ' </proc/$p/cmdline)" in Z:*) echo $p;; esac; done); echo "PE=$G exe=$(readlink /proc/$G/exe) comm=$(cat /proc/$G/comm) root=$(readlink /proc/$G/root) mntns=$(readlink /proc/$G/ns/mnt) self=$(readlink /proc/self/ns/mnt) pidns=$(readlink /proc/$G/ns/pid) netns same=$([ $(readlink /proc/$G/ns/net) = $(readlink /proc/self/ns/net) ] && echo y) user ns=$(readlink /proc/$G/ns/user) self=$(readlink /proc/self/ns/user)"
echo "as ubuntu read exe/environ/fd/cwd/maps: "; for x in exe cwd; do runuser -u ubuntu -- readlink /proc/$G/$x || echo "no $x"; done; runuser -u ubuntu -- sh -c "grep -c . /proc/$G/environ; ls /proc/$G/fd | wc -l; grep probe.exe /proc/$G/maps | head -1"
wait
for p in $(pgrep -f srt-bwrap); do readlink /proc/$p/exe; done
echo "=== no DISPLAY via umu"; DISP= ; T=$(ms); umu nodisp 30 /vol/probe.exe args x; echo "$(( $(ms)-T ))ms"; kw; unset DISP
E=(PROTON_VERB=runinprefix); DISP=; T=$(ms); umu nodisp2 30 /vol/probe.exe args x; echo "runinprefix: $(( $(ms)-T ))ms"; kw; unset DISP; E=()
echo "=== warm start"; for i in 1 2; do T=$(ms); umu warm$i 40 /vol/probe.exe args x; echo "$(( $(ms)-T ))ms"; done
E=(UMU_RUNTIME_UPDATE=0); T=$(ms); umu warm3 40 /vol/probe.exe args x; echo "UPDATE=0 $(( $(ms)-T ))ms"; grep -c 'Sending request' /run/xd/warm3.log
echo "=== repo black hole"; cp /etc/hosts /tmp/hosts; echo "10.255.255.1 repo.steampowered.com" >>/etc/hosts
T=$(ms); umu bh0 100 /vol/probe.exe args x; echo "UPDATE=0 default timeouts $(( $(ms)-T ))ms"; grep -i 'error\|timeout\|warn' /run/xd/bh0.log | head -3
E=(UMU_RUNTIME_UPDATE=0 UMU_HTTP_RETRIES=0 UMU_HTTP_TIMEOUT=2); T=$(ms); umu bh1 100 /vol/probe.exe args x; echo "UPDATE=0 retries0 to2 $(( $(ms)-T ))ms"; grep -i 'error\|timeout\|warn' /run/xd/bh1.log | head -3
E=(); T=$(ms); umu bh2 100 /vol/probe.exe args x; echo "no UPDATE var $(( $(ms)-T ))ms"; cp /tmp/hosts /etc/hosts
echo "=== proxy dead"; E=(UMU_RUNTIME_UPDATE=0 https_proxy=http://127.0.0.1:9); T=$(ms); umu px 60 /vol/probe.exe env proxy; echo "$(( $(ms)-T ))ms"; E=()
echo "=== locale/TZ via umu"; E=(LC_ALL=C.UTF-8); umu lc 40 /vol/probe.exe args 'Größe'; E=(LC_ALL=C.UTF-8 HOST_LC_ALL=C.UTF-8); umu lc2 40 /vol/probe.exe args 'Größe'; E=(LANG=); umu lc3 40 /vol/probe.exe args 'Größe'; E=(LANG=de_DE.UTF-8); umu lc4 40 /vol/probe.exe args 'Größe'
E=(TZ=Australia/Sydney); umu tz 40 /vol/probe.exe info; E=(); umu tz2 40 /vol/probe.exe info; ln -sf /usr/share/zoneinfo/America/New_York /etc/localtime; umu tz3 40 /vol/probe.exe info; ls -l /etc/localtime /usr/share/zoneinfo/America/New_York; rm -f /etc/localtime
E=(WINE_CPU_TOPOLOGY=2:1,3); umu cpu 40 /vol/probe.exe info; E=()
