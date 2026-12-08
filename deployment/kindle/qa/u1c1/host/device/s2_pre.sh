# S2 pre-sleep capture (session already launched + gated). Arg1 TAG. Records anchors for post-wake comparison.
H=$(awk '/qa_ns status=ready/{p=$3} END{sub("pid=","",p); print p}' $QLOG)
C=$(for q in $(qa_ns_pids); do [ "$(awk '/^PPid/{print $2}' /proc/$q/status)" = "$H" ] && echo $q; done | head -1)
PR=$(sed -n 's/^profile=//p' $QA/bin/QA-MANIFEST); A=$QA/app-$PR
CL=$A/logs/scribe-app.child.log; HL=$A/logs/lifecycle-host.log
[ $PR = candidate ] && { CL=/dev/shm/ignite-qa-logs/scribe-app.child.log; HL=/dev/shm/ignite-qa-logs/lifecycle-host.log; }
echo "S2PRE tag=$1 profile=$PR host=$H child=$C host_starttime=$(awk '{print $22}' /proc/$H/stat) child_starttime=$(awk '{print $22}' /proc/$C/stat) epoch=$(date +%s) local=$(date +%y%m%d:%H%M%S)"
echo "S2PRE charger_online=\"$(cat /sys/class/power_supply/bd71827_ac/online /sys/class/power_supply/bq256xx-charger/online 2>/dev/null | tr '\n' ' ')\" udc=$(cat /sys/class/udc/*/state) pss=$(lipc-get-prop com.lab126.powerd preventScreenSaver) battery=$(battery) state=$(lipc-get-prop com.lab126.powerd state)"
echo "S2PRE host_log_bytes=$(wc -c <$HL) host_log_head=$(head -c 2048 $HL | sha256sum | cut -c1-16) child_log_bytes=$(wc -c <$CL) child_log_head=$(head -c 4096 $CL | sha256sum | cut -c1-16)"
echo "S2PRE syslog_lines=$(wc -l </var/log/messages) newest_archive=$(ls /var/local/log/messages_0* | tail -1)"
