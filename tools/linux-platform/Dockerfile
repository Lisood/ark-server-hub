FROM ubuntu:24.04@sha256:562111b88caa79c71391c0c4d3c2114a7d5c35915c20561fd893cb1e07929e6b
ENV container=docker DEBIAN_FRONTEND=noninteractive
RUN apt-get update && apt-get install -y --no-install-recommends \
    python3 systemd systemd-sysv systemd-oomd dbus polkitd libpam-systemd \
    e2fsprogs xfsprogs btrfs-progs dosfstools exfatprogs xvfb xauth x11-utils \
    tzdata ca-certificates bubblewrap apparmor-profiles xz-utils \
    $(if [ "$(dpkg --print-architecture)" = amd64 ]; then echo lib32gcc-s1; fi) \
    && rm -rf /var/lib/apt/lists/* \
    && useradd --system --create-home arkhub && useradd --create-home other && groupadd --system ark-server-hub
CMD ["/lib/systemd/systemd"]
