. /w/ul.sh
T=$(ms); umu first 400 /vol/probe.exe args hello 'a b' '-X="q q"'; echo "$(( $(ms)-T ))ms"
tail -c 5000 /run/xd/first.log
du -sh /vol/st/data /vol/st/pfx /vol/st/cache; find /vol/st/data -maxdepth 3 | head -20
ps -eo pid,ppid,sid,args | grep -i 'exe\|wine\|bwrap\|pressure' | grep -v grep | cut -c1-150
