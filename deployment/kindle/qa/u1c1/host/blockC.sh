#!/bin/bash
P=${IGNITE_QA_EVIDENCE:?set IGNITE_QA_EVIDENCE to the evidence directory}
echo "BLOCK C start $(date -u +%FT%TZ)"
for n in 1 2 3; do for pr in baseline candidate; do
  tag=C-${pr:0:1}-$n
  CYCLE_EXTRA="eval KR_TIMEOUT=720 $(dirname "$0")/kr s1_cpu 600 $tag | grep '^CPU' | sed 's/^/CPUW /'" $(dirname "$0")/cycle.sh $pr size $tag 60 || exit 1
  sleep 30
done; done
echo "BLOCK C done $(date -u +%FT%TZ)"
