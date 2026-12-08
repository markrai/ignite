# D2 register com.markrai.ignite.qa ONLY (Kindle state change; separately approved).
# Uses the release helpers with the handler variables pointed at the QA handler; production rows
# are fingerprinted before and after and must be byte-identical.
. $QA/tools/register-helpers.sh
HANDLER=$QA_SVC
EXPECTED_COMMAND=$QA/bin/qa-host.sh
BACKUP_DIR=$QA/appreg-backups
before=$(prod_appreg)
[ -f $QA/bin/qa-ignite.json ] || die "missing QA registration json"
grep -q "\"handlerId\": \"$QA_SVC\"" $QA/bin/qa-ignite.json || die "json handler"
grep -q "\"command\": \"$QA/bin/qa-host.sh\"" $QA/bin/qa-ignite.json || die "json command"
ignite_register_handler $QA/bin/qa-ignite.json || die "register failed (snapshot restore attempted by helper)"
[ "$(ignite_handler_command)" = "$QA/bin/qa-host.sh" ] || die "QA command mismatch after register"
after=$(prod_appreg)
echo "$before" | sed 's/^/d2 before /'; echo "$after" | sed 's/^/d2 after  /'
[ "$before" = "$after" ] || die "PRODUCTION APPREG ROWS CHANGED - stop and restore from $BACKUP_DIR"
echo "d2 result=PASS"
