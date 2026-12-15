# S2 post-wake evidence. Args: TAG PRE_LOCAL(yymmdd:HHMMSS) PRE_HOST PRE_CHILD
TAG=$1; T0=$2
PR=$(sed -n 's/^profile=//p' $QA/bin/QA-MANIFEST); A=$QA/app-$PR
CL=$A/logs/scribe-app.child.log; HL=$A/logs/lifecycle-host.log
[ $PR = candidate ] && { CL=/dev/shm/ignite-qa-logs/scribe-app.child.log; HL=/dev/shm/ignite-qa-logs/lifecycle-host.log; }
echo "S2POST tag=$TAG profile=$PR epoch=$(date +%s) pre_host=$3 pre_child=$4 host_alive=$([ -d /proc/$3 ] && echo yes || echo NO) child_alive=$([ -d /proc/$4 ] && echo yes || echo NO)"
for f in $(ls /var/local/log/messages_0*.gz); do zcat $f; done | cat - /var/log/messages | awk -v t0="$T0" '$1 >= t0' > /dev/shm/ignite-qa-s2-syslog.txt
echo "S2POST syslog_window_lines=$(wc -l </dev/shm/ignite-qa-s2-syslog.txt) from=$T0"
grep -E 'statech|Power button pressed|About to Hibernate|Memory Info|drop_caches|qb_suspend|snapshot image info|snapshot load info|Quickboot successful|qb_resume|qb_late_resume|time_in_hibernate_ms|wakeup:from|out of hibernate|real_hibernate|exitingScreenSaver|goingToScreenSaver|Deferral|CHARGER|signal|markrai|abnormal|alert' /dev/shm/ignite-qa-s2-syslog.txt | grep -vE 'cvm\[|fastmetrics.*Fields|LipcImpl' | cut -c1-220
echo "S2POST host_log_bytes=$(wc -c <$HL) host_log_head=$(head -c 2048 $HL | sha256sum | cut -c1-16) child_log_bytes=$(wc -c <$CL) child_log_head=$(head -c 4096 $CL | sha256sum | cut -c1-16)"
grep -E 'display_relay|powerd_event|lifecycle_|child_exit|degraded|log_persist|log_budget' $HL | tail -8 | sed 's/^/S2HOST /'
grep -E 'display|fb_flush|budget|panic|error' $CL | tail -6 | cut -c1-200 | sed 's/^/S2CHILD /'
rm -f /dev/shm/ignite-qa-s2-syslog.txt
