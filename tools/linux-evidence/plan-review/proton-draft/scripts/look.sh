head -2 /etc/os-release; printenv | sort; ls / /opt; echo "$PROTON_DIR"; ls "$PROTON_DIR"; cat "$PROTON_DIR/version"; id steam
for i in python3 gcc strace bwrap Xvfb ss lsof umu-run gosu perl; do command -v $i || echo "no $i"; done
uname -r; ls -la /dev/ntsync; ldd --version | head -1
cat /start_server.sh /usr/local/bin/start_server.sh 2>/dev/null | head -170
