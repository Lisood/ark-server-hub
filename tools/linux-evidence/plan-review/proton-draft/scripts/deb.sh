cd /w/dl
for f in python3-umu-launcher_1.4.4-1_amd64_ubuntu-noble.deb umu-launcher_1.4.4-1_all_ubuntu-noble.deb; do echo "##### $f"; dpkg-deb -f $f; dpkg-deb -c $f | awk '{print $1,$3,$6,$7,$8}' | grep -v '/$' | head -60; mkdir -p /tmp/x; dpkg-deb -x $f /tmp/x; dpkg-deb -e $f /tmp/c; cat /tmp/c/postinst /tmp/c/prerm 2>/dev/null | head -60; done
find /tmp/x -path '*apparmor*' ; find /tmp/x -path '*apparmor*' -type f -exec cat {} \; | head -60
cat /etc/os-release | head -1
