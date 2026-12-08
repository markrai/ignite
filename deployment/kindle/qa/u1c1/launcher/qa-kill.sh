#!/bin/sh
# U1C.1a emergency stop: terminate every process in a QA mount namespace recorded by the
# launcher (qa_ns ... ns=mnt:[N]) plus any process executing from the QA runtime directory.
# Never touches processes in the global namespace or in namespaces the launcher did not record.
BB=/bin/busybox
LOG=/dev/shm/ignite-qa-launcher.log
QA_RUNTIME_DIR=/dev/shm/ignite-qa-runtime
INIT_NS=$("$BB" readlink /proc/1/ns/mnt)
NS_LIST=$("$BB" sed -n 's/.* qa_ns phase=start .* ns=\(mnt:\[[0-9]*\]\) .*/\1/p' "$LOG" 2>/dev/null | "$BB" sort -u)
targets() {
  for p in /proc/[0-9]*; do
    pid=${p#/proc/}
    [ "$pid" = $$ ] && continue
    ns=$("$BB" readlink "$p/ns/mnt" 2>/dev/null) || continue
    exe=$("$BB" readlink "$p/exe" 2>/dev/null)
    hit=0
    for q in $NS_LIST; do [ "$ns" = "$q" ] && [ "$ns" != "$INIT_NS" ] && hit=1; done
    case "$exe" in "$QA_RUNTIME_DIR"/*) hit=1 ;; esac
    [ $hit = 1 ] && echo "$pid"
  done
}
echo "qa_kill recorded_ns=\"$(echo $NS_LIST)\" init_ns=$INIT_NS"
for sig in TERM KILL; do
  t=$(targets)
  [ -z "$t" ] && break
  echo "qa_kill signal=$sig pids=\"$(echo $t)\""
  kill -$sig $t 2>/dev/null
  i=0
  while [ $i -lt 10 ] && [ -n "$(targets)" ]; do sleep 1; i=$((i + 1)); done
done
left=$(targets)
echo "qa_kill remaining=\"$(echo $left)\""
[ -z "$left" ]
