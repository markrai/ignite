#!/bin/bash
# cycle.sh PROFILE VERIFY TAG [SETTLE_S] : launch via appmgrd, settle, timing + snapshot, exit. Host-side.
P=${IGNITE_QA_EVIDENCE:?set IGNITE_QA_EVIDENCE to the evidence directory}
pr=$1; v=$2; tag=$3; settle=${4:-60}
out=$(KR_TIMEOUT=200 $(dirname "$0")/kr d3_launch $pr $v); echo "$out" | grep -E 'refused|STEP_REFUSED' && { echo "CYCLE_FAIL $tag launch"; exit 1; }
treq=$(echo "$out" | sed -n 's/^d3 t_request=//p' | head -1)
sleep $settle
g=$(KR_TIMEOUT=200 $(dirname "$0")/kr d4_gate); echo "$g" | grep -q 'd4 result=PASS' || { echo "$g"; echo "CYCLE_FAIL $tag gate"; KR_TIMEOUT=150 $(dirname "$0")/kr d6_exit >/dev/null; exit 1; }
echo "$g" | grep -E 'exe=' | sed "s/^/GATE $tag /"
KR_TIMEOUT=60 $(dirname "$0")/kr s1_timing $treq | grep TIMING | sed "s/^TIMING/TIMING tag=$tag/"
KR_TIMEOUT=60 $(dirname "$0")/kr d5_snap $tag | grep -E '^(SNAP|MemFree|MemAvailable|Cached|Shmem|PROC|VmHWM|SMAPS)|ignite-qa' | sed "s/^/SNAP5 $tag /"
${CYCLE_EXTRA:+$CYCLE_EXTRA}
KR_TIMEOUT=150 $(dirname "$0")/kr d6_exit | grep -E 'drained|d6 result|STEP' | sed "s/^/EXIT $tag /"
