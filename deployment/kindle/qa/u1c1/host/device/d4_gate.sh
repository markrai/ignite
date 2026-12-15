# D4 isolation + residency gate (read-only). Must PASS before any measurement of a session.
A=$QA/app-$(sed -n 's/^profile=//p' $QA/bin/QA-MANIFEST); P=$(sed -n 's/^profile=//p' $QA/bin/QA-MANIFEST)
H=$(awk '/qa_ns status=ready/{p=$3} END{sub("pid=","",p); print p}' $QLOG)
[ -n "$H" ] && [ -d /proc/$H ] || die "no ready QA host"
NS=$("$BB" readlink /proc/$H/ns/mnt); [ "$NS" != "$(init_ns)" ] || die "host in global namespace"
echo "d4 host=$H ppid=$(awk '/^PPid/{print $2}' /proc/$H/status) ppid_comm=$(cat /proc/$(awk '/^PPid/{print $2}' /proc/$H/status)/comm) ns=$NS"
PP=$(awk '/^PPid/{print $2}' /proc/$H/status); [ "$(cat /proc/$PP/comm)" = appmgrd ] || die "QA host parent is not appmgrd (ppid=$PP)"
grep -q "lifecycle_start .*pid=$H" /dev/shm/ignite-qa-logs/lifecycle-host.log $A/logs/lifecycle-host.log 2>/dev/null || die "lifecycle_start pid != appmgrd child pid"
echo "d4 global_qa_mounts=$(global_qa_mounts)"
[ "$(global_qa_mounts)" = 0 ] || die "QA mounts visible globally"
C=$(for p in $(qa_ns_pids); do [ "$(awk '/^PPid/{print $2}' /proc/$p/status)" = "$H" ] && echo $p; done | head -1)
for p in $H $C; do
  e=$("$BB" readlink /proc/$p/exe); m=$(grep -c ' /mnt/us' /proc/$p/maps)
  echo "d4 pid=$p exe=$e mnt_us_maps=$m cwd=$("$BB" readlink /proc/$p/cwd) ns=$("$BB" readlink /proc/$p/ns/mnt)"
  [ "$("$BB" readlink /proc/$p/ns/mnt)" = "$NS" ] || die "process $p not in QA namespace"
  if [ "$P" = candidate ]; then
    case "$e" in /dev/shm/ignite-qa-runtime/gen-*) ;; *) die "candidate pid $p not staged: $e" ;; esac
    [ "$m" = 0 ] || die "candidate pid $p has /mnt/us mappings"
  fi
done
L=/dev/shm/ignite-qa-logs/lifecycle-host.log
if [ "$P" = candidate ]; then
  grep "lifecycle_start .*pid=$H " $L | tail -1 | grep -q 'runtime=staged' || die "lifecycle_start not runtime=staged"
  grep -q 'log_sink route=ram' $L || die "logging not RAM-routed"
  grep -qE 'runtime=degraded|status=declined|route=storage' $L && die "degraded/declined/storage log route present"
fi
grep -q "lifecycle_ack prop=go" $L $A/logs/lifecycle-host.log 2>/dev/null || die "no go acknowledgement"
echo "d4 result=PASS profile=$P"
