D=/vol/st/data/umu/steamrt4
echo "== as ubuntu, default docker confinement"
runuser -u ubuntu -- env HOME=/home/ubuntu timeout 60 $D/_v2-entry-point --verb=run -- /bin/true; echo "entry rc=$?"
runuser -u ubuntu -- env HOME=/home/ubuntu $D/pressure-vessel/bin/pressure-vessel-wrap --test; echo "--test rc=$?"
runuser -u ubuntu -- $D/pressure-vessel/libexec/steam-runtime-tools-0/srt-bwrap --bind / / /bin/true; echo "srt-bwrap rc=$?"
runuser -u ubuntu -- env HOME=/home/ubuntu timeout 60 $D/pressure-vessel/bin/steam-runtime-check-requirements; echo "check-requirements rc=$?"
