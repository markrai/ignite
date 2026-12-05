# D6 exit QA Ignite to Home the way the Home icon does; wait for the namespace to drain.
t0=$(up); lipc-set-prop com.lab126.appmgrd start app://com.lab126.KPPMainApp
i=0; while [ -n "$(qa_ns_pids)$(ignite_pids)" ] && [ $i -lt 90 ]; do sleep 1; i=$((i + 1)); done
echo "d6 drained_s=$(awk -v a=$t0 -v b=$(up) 'BEGIN{print b-a}') left=\"$(qa_ns_pids) $(ignite_pids)\""
[ -z "$(qa_ns_pids)$(ignite_pids)" ] || { sh $QA/bin/qa-kill.sh; die "did not drain; qa-kill run"; }
echo "d6 global_qa_mounts=$(global_qa_mounts)"; echo "d6 result=PASS"
