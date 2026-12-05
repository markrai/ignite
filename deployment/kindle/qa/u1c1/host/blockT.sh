#!/bin/bash
P=${IGNITE_QA_EVIDENCE:?set IGNITE_QA_EVIDENCE to the evidence directory}
echo "BLOCK T start $(date -u +%FT%TZ)"
timeout 30 ssh -o BatchMode=yes root@kindle '[ -z "$(pidof scribe-lifecycle scribe-app)" ] && rm -rf /dev/shm/ignite-qa-runtime && echo T1_runtime_removed' 2>&1 | grep -v 'post-quantum\|store now\|openssh.com/pq'
$(dirname "$0")/cycle.sh candidate size T1-C-first || exit 1
sleep 30
for n in 1 2 3 4 5; do
  for pr in baseline candidate; do
    $(dirname "$0")/cycle.sh $pr size T2-${pr:0:1}-$n || exit 1
    sleep 30
  done
done
echo "BLOCK T done $(date -u +%FT%TZ)"
