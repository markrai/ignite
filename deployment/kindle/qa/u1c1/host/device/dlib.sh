# U1C.1a device step library (prepended to every step). Not executed in U1C.1a.
set -u
BB=/bin/busybox
QA=/mnt/us/scribe-qa
PROD_APP=/mnt/us/scribe-app
QA_SVC=com.markrai.ignite.qa
QLOG=/dev/shm/ignite-qa-launcher.log
EV=$QA/evidence            # QA-tree evidence spool (pulled to the host, removed in cleanup)
up() { cut -d' ' -f1 /proc/uptime; }
die() { echo "STEP_REFUSED: $*"; exit 3; }
battery() { cat /sys/class/power_supply/bd71827_bat/capacity; }
usb_online() { cat /sys/class/power_supply/*/online 2>/dev/null | tr '\n' ' '; }
init_ns() { "$BB" readlink /proc/1/ns/mnt; }
# Ignite processes by executable, any namespace: installed production, QA trees, staged QA.
ignite_pids() { for p in /proc/[0-9]*; do e=$("$BB" readlink $p/exe 2>/dev/null) || continue
  case "$e" in $PROD_APP/bin/scribe-*|$QA/*|/dev/shm/ignite-runtime/*|/dev/shm/ignite-qa-runtime/*) echo "${p#/proc/}";; esac; done; }
qa_ns_pids() { i=$(init_ns); for p in /proc/[0-9]*; do n=$("$BB" readlink $p/ns/mnt 2>/dev/null) || continue
  [ "$n" != "$i" ] && grep -qF "ns=$n" "$QLOG" 2>/dev/null && echo "${p#/proc/}"; done; }
treehash() { find "$@" -type f | sort | while IFS= read -r f; do sha256sum "$f"; done | sha256sum | cut -c1-64; }
prod_state() {   # production fingerprint; must be identical before and after (space-safe)
  sha256sum $PROD_APP/bin/scribe-app $PROD_APP/bin/scribe-lifecycle $PROD_APP/bin/scribe-lifecycle-host.sh \
    $PROD_APP/state/update/*.v1 /mnt/us/documents/Scribe.sh
  echo "data_tree=$(treehash /mnt/us/scribe-data) data_files=$(find /mnt/us/scribe-data -type f | wc -l)"
  echo "app_tree=$(treehash $PROD_APP) app_files=$(find $PROD_APP -type f | wc -l)"
  echo "recovery_tree=$(treehash /var/local/ignite-recovery)"
  echo "appreg_prod_rows=$(sqlite3 -readonly /var/local/appreg.db "SELECT handlerId,name,value FROM properties WHERE handlerId IN ('com.markrai.ignite','com.markrai.scribe','com.markrai.scribe.lifecycleprobe','com.markrai.scribe.devtest') ORDER BY 1,2;" | sha256sum | cut -c1-64)"
  echo "appreg_prod_handlers=$(sqlite3 -readonly /var/local/appreg.db "SELECT handlerId FROM handlerIds WHERE handlerId LIKE 'com.markrai.%' AND handlerId != '$QA_SVC' ORDER BY 1;" | tr '\n' ' ')"
}
prod_appreg() {  # fast: production appreg rows + handler list only
  echo "appreg_prod_rows=$(sqlite3 -readonly /var/local/appreg.db "SELECT handlerId,name,value FROM properties WHERE handlerId IN ('com.markrai.ignite','com.markrai.scribe','com.markrai.scribe.lifecycleprobe','com.markrai.scribe.devtest') ORDER BY 1,2;" | sha256sum | cut -c1-64)"
  echo "appreg_prod_handlers=$(sqlite3 -readonly /var/local/appreg.db "SELECT handlerId FROM handlerIds WHERE handlerId LIKE 'com.markrai.%' AND handlerId != '$QA_SVC' ORDER BY 1;" | tr '\n' ' ')"
}
settings() { echo "preventScreenSaver=$(lipc-get-prop com.lab126.powerd preventScreenSaver)"; }
global_qa_mounts() { grep -cE 'scribe-qa|qa-mask' /proc/1/mountinfo; }
