U=ubuntu
mkdir -p /run/xd /vol/out /vol/st; chmod 777 /run/xd; chown $U /vol/out /vol/st; rm -f /vol/out/*
pgrep Xvfb >/dev/null || { Xvfb :99 -screen 0 1024x768x16 -nolisten tcp >/dev/null 2>&1 & sleep 1; }
umu() { # umu <outname> <seconds> args...  (env assignments taken from E array)
  o=$1; t=$2; shift 2
  runuser -u $U -- env -i PATH=/usr/bin:/bin:/usr/sbin:/sbin HOME=/home/$U LANG=C.UTF-8 DISPLAY=${DISP-:99} XDG_DATA_HOME=/vol/st/data XDG_CACHE_HOME=/vol/st/cache \
   WINEPREFIX=/vol/st/${PX:-pfx} GAMEID=umu-2430930 PROTONPATH=/vol/proton PROTONFIXES_DISABLE=1 PROTON_USE_XALIA=0 UMU_LOG=${LOG:-1} PROBE_OUT="Z:\\vol\\out\\$o.txt" "${E[@]}" \
   timeout -k 5 $t umu-run "$@" </dev/null >/run/xd/$o.log 2>&1; R=$?; echo "[$o] rc=$R $(tr '\n' '|' </vol/out/$o.txt 2>/dev/null)"; }
E=()
kw() { pkill -9 -f 'wineserver|\.exe|pressure-vessel|srt-bwrap|pv-adverb|umu-run'; sleep 1; } 2>/dev/null
ms() { echo $(( $(date +%s%N)/1000000 )); }
