export HOME=/home/steam PROTON_USE_XALIA=0 PROTONFIXES_DISABLE=1 STEAM_COMPAT_CLIENT_INSTALL_PATH=/tmp/steam SteamAppId=2430930 SteamGameId=2430930 LC_ALL=C.UTF-8
export PFX=${PFX:-/tmp/pfx}
mkdir -p /tmp/steam "$PFX"; chown steam:steam /tmp/steam "$PFX"
P() { STEAM_COMPAT_DATA_PATH=$PFX gosu steam /home/steam/proton/proton "${VERB:-run}" "$@" 2>/tmp/err.txt; }
clean() { tr -d '\r'; }
procs() { ps -eo pid,ppid,user,rss,nlwp,comm,args --no-headers | grep -v ' ps -eo\| grep \|sleep infinity\|bash /w' | cut -c1-170; }
killwine() { pkill -9 -f 'wineserver|\.exe|wine' ; sleep 1; }
