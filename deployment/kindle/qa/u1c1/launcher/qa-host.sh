#!/bin/sh
# U1C.1a QA host entry: appmgrd command for handler com.markrai.ignite.qa ONLY.
# Shape mirrors the production host script: appmgrd runs it as framework, it re-execs itself
# as root through the Kindle su, then (as root) replaces itself with a private mount namespace
# running qa-ns.sh. Every step is an exec, never a fork, so the process appmgrd started stays
# the process that later becomes scribe-lifecycle (same PID).
QA_BIN=/mnt/us/scribe-qa/bin
SU=/var/local/kmc/bin/su
BB=/bin/busybox
LOG=/dev/shm/ignite-qa-launcher.log

note() {
  [ -L "$LOG" ] && return 0
  echo "ts=$(date +%s) up=$(cut -d' ' -f1 /proc/uptime) pid=$$ qa_host $*" >>"$LOG" 2>/dev/null || true
}

note "phase=entry uid=$(id -u)"
if [ "$(id -u)" -ne 0 ]; then
  if [ ! -x "$SU" ]; then
    note "status=refused check=su_missing action=exit_before_lipc"
    exit 1
  fi
  exec "$SU" -c "$QA_BIN/qa-host.sh"
  note "status=refused check=su_exec_returned action=exit_before_lipc"
  exit 1
fi

# Root. A new mount namespace with private propagation; no fork (-f is NOT used).
exec "$BB" unshare -m --propagation private "$BB" sh "$QA_BIN/qa-ns.sh"
note "status=refused check=unshare_exec_returned action=exit_before_lipc"
exit 1
