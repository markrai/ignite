# Idle CPU window: Arg1 seconds, Arg2 tag. Two /proc snapshots only (no sampling in between).
H=$(awk '/qa_ns status=ready/{p=$3} END{sub("pid=","",p); print p}' $QLOG)
C=$(for q in $(qa_ns_pids); do [ "$(awk '/^PPid/{print $2}' /proc/$q/status)" = "$H" ] && echo $q; done | head -1)
tk() { awk '{print $14+$15}' /proc/$1/stat; }
sys() { head -1 /proc/stat | awk '{t=0; for(i=2;i<=NF;i++) t+=$i; print t, $5+$6}'; }
u0=$(up); h0=$(tk $H); c0=$(tk $C); s0=$(sys)
sleep $1
u1=$(up); h1=$(tk $H); c1=$(tk $C); s1=$(sys)
awk -v tag=$2 -v u0=$u0 -v u1=$u1 -v h0=$h0 -v h1=$h1 -v c0=$c0 -v c1=$c1 -v s0="$s0" -v s1="$s1" 'BEGIN{
 split(s0,a," "); split(s1,b," "); dt=u1-u0; tot=b[1]-a[1]; idle=b[2]-a[2];
 printf "CPU tag=%s window_s=%.2f host_pct=%.3f child_pct=%.3f ignite_pct=%.3f system_busy_pct=%.2f host_ticks=%d child_ticks=%d\n",
  tag, dt, (h1-h0)/dt, (c1-c0)/dt, (h1-h0+c1-c0)/dt, 100*(tot-idle)/tot, h1-h0, c1-c0 }'
echo "CPU pids host=$H child=$C"
