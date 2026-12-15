# D0 /dev/shm execution test: QA-named temporary copy, executed, mapping checked, removed.
D=/dev/shm/ignite-qa-execprobe
[ -e "$D" ] && { echo "refuse: $D exists"; exit 3; }
mkdir -m 700 $D && cp /bin/busybox $D/busybox && chmod 500 $D/busybox
$D/busybox true && echo "shm_exec=ok"
$D/busybox cat /proc/self/maps | grep "$D/busybox" | head -2 | sed 's/^/shm_map /'
rm -rf $D; [ -e $D ] && echo "cleanup=FAILED" || echo "cleanup=ok"
