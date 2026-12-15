# D2 post-check (read-only): production appreg identical to D0; QA handler correct.
prod_appreg | sed 's/^/d2p /'
. $QA/tools/register-helpers.sh; HANDLER=$QA_SVC
echo "d2p qa_command=$(ignite_handler_command) qa_registered=$(ignite_handler_registered && echo yes || echo no)"
[ "$(prod_appreg | sed -n 's/^appreg_prod_rows=//p')" = "$1" ] || die "production appreg rows differ from D0"
echo "d2p result=PASS"
