# Post-reboot check (read-only apart from re-applying the S1 preventScreenSaver=1).
lipc-set-prop com.lab126.powerd preventScreenSaver 1
echo "pb uptime=$(up) pss=$(lipc-get-prop com.lab126.powerd preventScreenSaver) activeApp=$(lipc-get-prop com.lab126.appmgrd activeApp)"
echo "pb shm_qa=\"$(ls -d /dev/shm/ignite-qa* /dev/shm/ignite-runtime /dev/shm/ignite-logs 2>/dev/null)\" launcher_log=$([ -e $QLOG ] && echo present || echo absent)"
echo "pb ignite_pids=\"$(ignite_pids)\" global_qa_mounts=$(global_qa_mounts)"
I=$(init_ns); for p in /proc/[0-9]*; do n=$("$BB" readlink $p/ns/mnt 2>/dev/null) || continue; [ "$n" != "$I" ] && echo "pb foreign_ns pid=${p#/proc/} comm=$(cat $p/comm) ns=$n"; done
echo "pb qa_registered=$(sqlite3 -readonly /var/local/appreg.db "SELECT COUNT(*) FROM handlerIds WHERE handlerId='$QA_SVC';") qa_tree=$([ -d $QA ] && echo present || echo absent)"
