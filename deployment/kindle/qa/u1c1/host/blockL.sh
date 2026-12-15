#!/bin/bash
P=${IGNITE_QA_EVIDENCE:?set IGNITE_QA_EVIDENCE to the evidence directory}
L=/mnt/us/scribe-qa/app-candidate/logs
echo "BLOCK L start $(date -u +%FT%TZ)"
echo "== L1 bounds: per-session child bytes and budget markers so far"
$(dirname "$0")/kx "grep -c log_budget_exhausted $L/scribe-app.child.log; grep -h 'log_persist' $L/lifecycle-host.log | grep 'phase=exit' | sed 's/^/L1 /'"
echo "== L2 rotation: pad persisted child log to 4 MiB + 1 B (QA tree only), then one session"
$(dirname "$0")/kx "s=\$(stat -c %s $L/scribe-app.child.log); need=\$((4194305 - s)); [ \$need -gt 0 ] && dd if=/dev/zero bs=1 count=0 seek=0 2>/dev/null; head -c \$need /dev/zero | tr '\\0' '#' >> $L/scribe-app.child.log; echo \"L2 padded_size=\$(stat -c %s $L/scribe-app.child.log)\"; ls -l $L"
$(dirname "$0")/cycle.sh candidate size L2 30 || exit 1
$(dirname "$0")/kx "ls -l $L; grep -h 'log_persist' $L/lifecycle-host.log | tail -2 | sed 's/^/L2 /'; head -c 40 $L/scribe-app.child.log; echo; tail -c 60 $L/scribe-app.child.log.1 | tr '#' '.'; echo"
echo "== L3 deferred persistence: kill the session (no unload), RAM logs must survive, next start must persist them"
out=$(KR_TIMEOUT=200 $(dirname "$0")/kr d3_launch candidate size); echo "$out" | grep t_request
sleep 30
$(dirname "$0")/kx "wc -c /dev/shm/ignite-qa-logs/*; sh /mnt/us/scribe-qa/bin/qa-kill.sh; sleep 3; echo after_kill:; ls -la /dev/shm/ignite-qa-logs; wc -c /dev/shm/ignite-qa-logs/*; echo activeApp=\$(lipc-get-prop com.lab126.appmgrd activeApp); grep -c . /proc/1/mountinfo; grep -cE 'scribe-qa|qa-mask' /proc/1/mountinfo"
timeout 60 ssh -o BatchMode=yes root@kindle 'dd if=/dev/fb0 bs=1872 count=2480 2>/dev/null | gzip -1' > $P/shots/L3-after-kill.gz 2>/dev/null
$(dirname "$0")/cycle.sh candidate size L3-relaunch 30 || exit 1
$(dirname "$0")/kx "grep -h 'log_persist' $L/lifecycle-host.log | tail -6 | sed 's/^/L3 /'; grep -c log_budget_exhausted $L/scribe-app.child.log $L/scribe-app.child.log.1"
echo "BLOCK L done $(date -u +%FT%TZ)"
