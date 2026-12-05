#!/bin/bash
P=${IGNITE_QA_EVIDENCE:?set IGNITE_QA_EVIDENCE to the evidence directory}
reboot_and_wait() {
  $(dirname "$0")/kx '[ -z "$(pidof scribe-lifecycle scribe-app)" ] && echo "rebooting up=$(cut -d" " -f1 /proc/uptime)" && setsid sh -c "sleep 3; /sbin/reboot" </dev/null >/dev/null 2>&1 &' 
  t0=$(date +%s); sleep 90
  for i in $(seq 1 60); do timeout 15 ssh -o BatchMode=yes -o ConnectTimeout=10 root@kindle true 2>/dev/null && break; sleep 10; done
  echo "R ssh_back_after_s=$(( $(date +%s) - t0 ))"
  sleep 20
  pb=$(KR_TIMEOUT=60 $(dirname "$0")/kr s1_postboot | grep '^pb'); echo "$pb"
  upt=$(echo "$pb" | sed -n 's/^pb uptime=\([0-9]*\).*/\1/p')
  [ -n "$upt" ] && [ "$upt" -lt 900 ] || { echo "R_FAIL no_reboot uptime=$upt"; exit 1; }
}
echo "BLOCK R start $(date -u +%FT%TZ)"
reboot_and_wait || exit 1
$(dirname "$0")/cycle.sh candidate size R-C-colddevice 60 || exit 1
reboot_and_wait || exit 1
$(dirname "$0")/cycle.sh baseline size R-B-colddevice 60 || exit 1
echo "BLOCK R done $(date -u +%FT%TZ)"
