#!/bin/bash
P=${IGNITE_QA_EVIDENCE:?set IGNITE_QA_EVIDENCE to the evidence directory}
echo "BLOCK M start $(date -u +%FT%TZ)"
for n in 1 2; do
  $(dirname "$0")/kx '[ -z "$(pidof scribe-lifecycle scribe-app)" ] && rm -rf /dev/shm/ignite-qa-runtime && echo "M runtime_removed shmem=$(grep Shmem: /proc/meminfo)"'
  $(dirname "$0")/cycle.sh baseline size M-B-$n || exit 1; sleep 30
  $(dirname "$0")/cycle.sh candidate size M-C-$n || exit 1; sleep 30
done
echo "BLOCK M done $(date -u +%FT%TZ)"
