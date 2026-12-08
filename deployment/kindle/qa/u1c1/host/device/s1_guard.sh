# Running-process guard (read-only): release helper's ignite_exe_is_ignite against the live QA candidate.
H=$(awk '/qa_ns status=ready/{p=$3} END{sub("pid=","",p); print p}' $QLOG)
C=$(for q in $(qa_ns_pids); do [ "$(awk '/^PPid/{print $2}' /proc/$q/status)" = "$H" ] && echo $q; done | head -1)
HE=$(readlink /proc/$H/exe); CE=$(readlink /proc/$C/exe); AE=$(readlink /proc/$(pidof appmgrd)/exe)
t() { (IGNITE_RUNTIME_DIR=$1; export IGNITE_RUNTIME_DIR; . $QA/tools/register-helpers.sh; ignite_exe_is_ignite "$2" && echo true || echo false); }
echo "G host_exe=$HE child_exe=$CE"
echo "G runtime_dir=QA host=$(t /dev/shm/ignite-qa-runtime "$HE") child=$(t /dev/shm/ignite-qa-runtime "$CE") appmgrd=$(t /dev/shm/ignite-qa-runtime "$AE")"
echo "G runtime_dir=default(production) host=$(t /dev/shm/ignite-runtime "$HE") child=$(t /dev/shm/ignite-runtime "$CE")"
echo "G strings installed=$(t /dev/shm/ignite-runtime /mnt/us/scribe-app/bin/scribe-app) staged_deleted=$(t /dev/shm/ignite-runtime '/dev/shm/ignite-runtime/gen-0123456789abcdef-fedcba9876543210/scribe-app (deleted)') partial=$(t /dev/shm/ignite-runtime /dev/shm/ignite-runtime/tmp.1.2/scribe-app)"
