# S1a probe (read-only; QA session running). Arg1: global mountinfo sha before launch.
A=$QA/app-$(sed -n 's/^profile=//p' $QA/bin/QA-MANIFEST)
H=$(awk '/qa_ns status=ready/{p=$3} END{sub("pid=","",p); print p}' $QLOG)
C=$(for q in $(qa_ns_pids); do [ "$(awk '/^PPid/{print $2}' /proc/$q/status)" = "$H" ] && echo $q; done | head -1)
NSX="$BB nsenter -t $H -m"
echo "s1a host=$H child=$C"
# 1 global mount state
echo "s1a.1 global_qa_mounts=$(global_qa_mounts) global_mountinfo_sha=$(sha256sum </proc/1/mountinfo | cut -c1-16) before=$1"
# 2 mapped paths resolve to QA
for pair in "/mnt/us/scribe-app:$A" "/mnt/us/scribe-data:$QA/data" "/mnt/us/scribe-app/state/update:$A/state/update" "/mnt/us/scribe-app/state/sync:$A/state/sync"; do
  in=$($NSX "$BB" stat -c %d:%i "${pair%%:*}"); out=$("$BB" stat -c %d:%i "${pair#*:}")
  echo "s1a.2 ${pair%%:*} ns_ident=$in qa_ident=$out $([ "$in" = "$out" ] && echo MATCH || echo MISMATCH)"
done
for f in /mnt/us/scribe-app/QA_SENTINEL /mnt/us/scribe-app/state/update/pending-health.v1 /mnt/us/scribe-app/state/sync/sync-state.json \
  /mnt/us/scribe-app/state/device/server-profile.json /mnt/us/scribe-data/notebooks/notebook-1 /var/local/ignite-recovery/trust /mnt/base-us/scribe-app \
  /var/base-local/appreg.db /var/tmp/chroot/mnt/us/scribe-app; do
  echo "s1a.2 in_ns $f $($NSX "$BB" sh -c "[ -e '$f' ] && echo visible || echo absent")"; done
$NSX "$BB" awk '$5 ~ /^\/(mnt\/us|var\/local|pdata|mnt\/base-us|var\/base-local|var\/tmp\/chroot)/ {print "s1a.2 ns_mount", $5, $6}' /proc/self/mountinfo | "$BB" awk '{k=$3; t[k]=$0} END{for (k in t) print t[k]}' | sort
# 9 appmgrd identity, acks, display/input ownership
echo "s1a.9 activeApp=$(lipc-get-prop com.lab126.appmgrd activeApp) host_ppid_comm=$(cat /proc/$(awk '/^PPid/{print $2}' /proc/$H/status)/comm)"
grep -hE 'lifecycle_ack prop=(load|go)|subscribed source|runresult_set|lifecycle_start' /dev/shm/ignite-qa-logs/lifecycle-host.log $A/logs/lifecycle-host.log 2>/dev/null | tail -6 | cut -c1-170 | sed 's/^/s1a.9 /'
for p in /proc/[0-9]*; do l=$(ls -l $p/fd 2>/dev/null | grep -E '/dev/(fb0|input/event)' | awk '{print $NF}' | sort -u | tr '\n' ' '); [ -n "$l" ] && echo "s1a.9 holder pid=${p#/proc/} comm=$(cat $p/comm) $l"; done
# 10 sync / network
echo "s1a.10 child_fd_paths=$(ls -l /proc/$C/fd 2>/dev/null | awk '{print $NF}' | grep -E '^/' | grep -vE '^/dev/' | sort -u | tr '\n' ' ')"
S=$(ls -l /proc/$C/fd /proc/$H/fd 2>/dev/null | sed -n 's/.*socket:\[\([0-9]*\)\]/\1/p' | sort -u | tr '\n' ' ')
echo "s1a.10 sockets=[$S]"; for i in $S; do grep -h " $i " /proc/net/tcp /proc/net/tcp6 /proc/net/udp /proc/net/udp6 2>/dev/null | awk '{print "s1a.10 inet", $2, $3, $4}'; done
echo "s1a.10 iptables=$(/usr/sbin/iptables -S 2>&1 | sha256sum | cut -c1-16)"
# 3 production quick
sha256sum $PROD_APP/bin/scribe-app $PROD_APP/bin/scribe-lifecycle $PROD_APP/state/update/*.v1 | cut -c1-16 | tr '\n' ' ' | sed 's/^/s1a.3 /'; echo
