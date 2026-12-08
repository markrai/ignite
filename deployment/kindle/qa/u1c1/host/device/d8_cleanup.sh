# D8 RESTORE (always): stop QA, unregister the QA handler, remove every QA artifact, restore the
# captured preventScreenSaver value ($ORIG_PSS from D0). Production is never touched.
sh $QA/bin/qa-kill.sh 2>/dev/null
lipc-get-prop com.lab126.appmgrd activeApp | grep -q "$QA_SVC" && lipc-set-prop com.lab126.appmgrd start app://com.lab126.KPPMainApp
before=$(prod_appreg)
. $QA/tools/register-helpers.sh
HANDLER=$QA_SVC; BACKUP_DIR=/dev/shm/ignite-qa-appreg-backups; IGNITE_SKIP_APPREG_BACKUP=1
ignite_unregister_handler || die "QA unregister failed (production untouched)"
after=$(prod_appreg)
[ "$before" = "$after" ] || die "PRODUCTION APPREG ROWS CHANGED during unregister"
[ "$(sqlite3 -readonly /var/local/appreg.db "SELECT COUNT(*) FROM handlerIds WHERE handlerId='$QA_SVC';")" = 0 ] || die "QA handler row remains"
rm -rf /mnt/us/scribe-qa /dev/shm/ignite-qa-runtime /dev/shm/ignite-qa-logs /dev/shm/ignite-qa-appreg-backups
rm -f "$QLOG"
lipc-set-prop com.lab126.powerd preventScreenSaver "$ORIG_PSS"
echo "d8 qa_root=$([ -e /mnt/us/scribe-qa ] && echo present || echo absent) shm=\"$(ls -d /dev/shm/ignite-qa* 2>/dev/null)\" ignite_pids=\"$(ignite_pids)\" global_qa_mounts=$(global_qa_mounts)"
settings; echo "d8 result=PASS"
