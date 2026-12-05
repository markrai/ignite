#!/bin/bash
P=${IGNITE_QA_EVIDENCE:?set IGNITE_QA_EVIDENCE to the evidence directory}
Q=/mnt/us/scribe-qa; A=$Q/app-candidate
echo "BLOCK U start $(date -u +%FT%TZ)"
$(dirname "$0")/kx "mkdir -p $Q/hold && cp $A/bin/scribe-app $Q/hold/scribe-app.candidate && cp $A/EXPECTED.app_sha256 $Q/hold/ && cp $Q/app-baseline/bin/scribe-app $A/bin/scribe-app && sha256sum $A/bin/scribe-app | cut -d' ' -f1 > $A/EXPECTED.app_sha256 && echo U1_app=\$(cat $A/EXPECTED.app_sha256); ls /dev/shm/ignite-qa-runtime"
CYCLE_EXTRA="eval KR_TIMEOUT=60 $(dirname "$0")/kr s1_guard | grep '^G '" $(dirname "$0")/cycle.sh candidate hash U1-update 30 || exit 1
$(dirname "$0")/kx "grep -h runtime_staging $A/logs/lifecycle-host.log | tail -1 | cut -c1-200; ls /dev/shm/ignite-qa-runtime"
$(dirname "$0")/kx "cp $Q/hold/scribe-app.candidate $A/bin/scribe-app && cp $Q/hold/EXPECTED.app_sha256 $A/EXPECTED.app_sha256 && rm -rf $Q/hold && echo U2_app=\$(sha256sum $A/bin/scribe-app | cut -c1-16)"
$(dirname "$0")/cycle.sh candidate hash U2-rollback 30 || exit 1
$(dirname "$0")/kx "grep -h runtime_staging $A/logs/lifecycle-host.log | tail -1 | cut -c1-200; ls /dev/shm/ignite-qa-runtime; for g in /dev/shm/ignite-qa-runtime/gen-*; do cmp \$g/scribe-app $A/bin/scribe-app && cmp \$g/scribe-lifecycle $A/bin/scribe-lifecycle && echo U2_generation_bytes_identical_to_installed; done; cd $Q && sha256sum -c tools/PUSHED.sha256 >/dev/null && echo U2_qa_tree_back_to_pushed"
echo "BLOCK U done $(date -u +%FT%TZ)"
