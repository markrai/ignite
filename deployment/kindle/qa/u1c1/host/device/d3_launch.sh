# D3 PROFILE VERIFY : select profile by rewriting QA-MANIFEST, then launch through appmgrd.
[ -z "$(ignite_pids)" ] || die "Ignite already running"
P=$1; V=$2; A=$QA/app-$P
{ echo "profile=$P"; echo "verify=$V"
  echo "lifecycle_sha256=$(cat $A/EXPECTED.lifecycle_sha256)"; echo "lifecycle_size=$(stat -c %s $A/bin/scribe-lifecycle)"
  echo "app_sha256=$(cat $A/EXPECTED.app_sha256)"; echo "app_size=$(stat -c %s $A/bin/scribe-app)"; } > $QA/bin/QA-MANIFEST
t0=$(up); lipc-set-prop com.lab126.appmgrd start app://$QA_SVC || die "appmgrd start failed"
echo "d3 t_request=$t0"
i=0; while [ $i -lt 90 ]; do
  grep -q 'qa_ns status=refused' $QLOG 2>/dev/null && { tail -3 $QLOG; die "launcher refused"; }
  [ -n "$(qa_ns_pids)" ] && grep -qE "child_started|launch_health .*state=ready" /dev/shm/ignite-qa-logs/lifecycle-host.log $A/logs/lifecycle-host.log 2>/dev/null && break
  sleep 1; i=$((i + 1)); done
echo "d3 profile=$P verify=$V t_request=$t0 t_seen=$(up)"; tail -2 $QLOG
