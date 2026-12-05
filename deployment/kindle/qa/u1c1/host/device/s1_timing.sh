# Per-launch timing extraction (read-only). Arg1: t_request (uptime s). Run while the session is up.
A=$QA/app-$(sed -n 's/^profile=//p' $QA/bin/QA-MANIFEST); P=$(sed -n 's/^profile=//p' $QA/bin/QA-MANIFEST)
H=$(awk '/qa_ns status=ready/{p=$3} END{sub("pid=","",p); print p}' $QLOG)
C=$(for q in $(qa_ns_pids); do [ "$(awk '/^PPid/{print $2}' /proc/$q/status)" = "$H" ] && echo $q; done | head -1)
st() { awk '{print $22}' /proc/$1/stat; }
CL=$A/logs/scribe-app.child.log; [ $P = candidate ] && CL=/dev/shm/ignite-qa-logs/scribe-app.child.log
HL=$A/logs/lifecycle-host.log; [ $P = candidate ] && HL=/dev/shm/ignite-qa-logs/lifecycle-host.log
UI=$(awk '/launch_ms phase=process_entry/{u=""} /launch_ms phase=ui_ready/{u=$3} END{sub("ms=","",u); print u}' $CL)
GC=$(awk '/launch_ms phase=process_entry/{u=""} /launch_ms phase=home_gc16_done/{u=$3} END{sub("ms=","",u); print u}' $CL)
NS=$(grep 'qa_ns status=ready' $QLOG | tail -1 | sed 's/.*precheck_ms=\([0-9]*\) mount_ms=\([0-9]*\) verify=\([a-z]*\) verify_ms=\([0-9]*\) total_ms=\([0-9]*\).*/precheck_ms=\1 mount_ms=\2 verify=\3 verify_ms=\4 ns_total_ms=\5/')
ENTRY=$(grep 'qa_host phase=entry uid=0' $QLOG | tail -1 | sed 's/.* up=\([0-9.]*\) .*/\1/')
SL=$(grep 'runtime_staging status=' $A/logs/lifecycle-host.log | tail -1)
STG="$(echo "$SL" | grep -o 'status=[a-z]*') $(echo "$SL" | grep -o 'outcome=[a-z]*') $(echo "$SL" | grep -o 'removed_generations=[0-9]*') $(echo "$SL" | grep -o 'elapsed_ms=[0-9]*')"
echo "TIMING profile=$P t_req=$1 host=$H host_start=$(awk -v t=$(st $H) 'BEGIN{printf "%.2f", t/100}') root_entry=$ENTRY child=$C child_start=$(awk -v t=$(st $C) 'BEGIN{printf "%.2f", t/100}') ui_ready_ms=$UI home_gc16_done_ms=$GC $NS staging=\"$STG\""
