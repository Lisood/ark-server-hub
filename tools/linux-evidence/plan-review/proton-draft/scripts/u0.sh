export DEBIAN_FRONTEND=noninteractive
apt-get update -qq
echo "--- without i386:"; apt-get install -y --no-install-recommends /w/dl/python3-umu-launcher_1.4.4-1_amd64_ubuntu-noble.deb 2>&1 | tail -8
dpkg --add-architecture i386; apt-get update -qq
s=$(du -sm /usr | cut -f1)
apt-get install -y --no-install-recommends /w/dl/python3-umu-launcher_1.4.4-1_amd64_ubuntu-noble.deb /w/dl/umu-launcher_1.4.4-1_all_ubuntu-noble.deb 2>&1 | tail -5
echo "grew $(( $(du -sm /usr | cut -f1) - s )) MB"
ls -la /etc/apparmor.d/bwrap* /usr/share/apparmor/extra-profiles/bwrap*; cat /usr/share/apparmor/extra-profiles/bwrap-userns-restrict 2>/dev/null | grep -v '^#' | head -40
command -v bwrap || echo "no system bwrap installed"
apt-get install -y -qq --no-install-recommends xvfb strace iproute2 ca-certificates >/dev/null 2>&1
useradd -m -u 1000 asa; id asa
python3 -c 'import uuid;print(uuid.uuid4().hex)' >/etc/machine-id
du -sh /vol/proton; cat /vol/proton/version; sysctl kernel.unprivileged_userns_clone kernel.apparmor_restrict_unprivileged_userns user.max_user_namespaces 2>&1
