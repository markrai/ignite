# D5 TAG : read-only measurement snapshot (system + QA host + child).
echo "SNAP $1 uptime=$(up) date=$(date -u +%FT%TZ) battery=$(battery) temp=$(cat /sys/class/thermal/thermal_zone0/temp)"
grep -E '^(MemTotal|MemFree|MemAvailable|Cached|Shmem|AnonPages|Mapped|Slab):' /proc/meminfo
head -1 /proc/stat; df -k /var /dev/shm | awk 'NR>1{print "df",$6,$4}'
du -sk /dev/shm/ignite-qa-runtime /dev/shm/ignite-qa-logs 2>/dev/null
H=$(awk '/qa_ns status=ready/{p=$3} END{sub("pid=","",p); print p}' $QLOG)
for p in $H $(for q in $(qa_ns_pids); do [ "$(awk '/^PPid/{print $2}' /proc/$q/status)" = "$H" ] && echo $q; done); do
  echo "PROC pid=$p comm=$(cat /proc/$p/comm) exe=$("$BB" readlink /proc/$p/exe) stat=$(cut -d' ' -f14-17 /proc/$p/stat)"
  grep -E '^(VmRSS|VmHWM|RssAnon|RssFile|RssShmem|Threads):' /proc/$p/status | tr '\n' ' '; echo
  awk '/^(Rss|Pss|Shared_Clean|Shared_Dirty|Private_Clean|Private_Dirty|Anonymous):/{v[$1]+=$2} END{printf "SMAPS"; for (k in v) printf " %s %d kB", k, v[k]; print ""}' /proc/$p/smaps 2>/dev/null
done
