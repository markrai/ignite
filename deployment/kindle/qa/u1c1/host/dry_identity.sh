# U1C.1a read-only dry evaluation of the launcher's identity checks on the real device.
# No mount, unshare, write or launch: reads /proc and stats only.
BB=/bin/busybox
PROTECT="/mnt/us=fuse.fsp /var/local=ext3 /pdata=ext3"
MASK="/mnt/base-us /var/base-local /var/tmp/chroot /var/local/ignite-recovery"
top_line() { "$BB" awk -v mp="$1" '$5 == mp { l = $0 } END { print l }' /proc/self/mountinfo; }
field() { echo "$1" | "$BB" awk -v n="$2" '{ print $n }'; }
fstype_of() { echo "$1" | "$BB" awk '{ for (i = 7; i <= NF; i++) if ($i == "-") { print $(i + 1); exit } }'; }
for spec in $PROTECT; do
  mp=${spec%%=*}; want=${spec#*=}; line=$(top_line "$mp")
  sub=$("$BB" awk -v mp="$mp/" 'index($5, mp) == 1 { print $5 }' /proc/self/mountinfo | "$BB" head -n 1)
  echo "protect $mp type=$(fstype_of "$line") want=$want match=$([ "$(fstype_of "$line")" = "$want" ] && echo yes || echo NO) dev=$(field "$line" 3) opts=$(field "$line" 6) submount=${sub:-none}"
done
for m in $MASK; do
  line=$(top_line "$m")
  echo "mask $m exists=$([ -d "$m" ] && echo yes || echo no) mountpoint=$([ -n "$line" ] && echo "yes dev=$(field "$line" 3) type=$(fstype_of "$line")" || echo no)"
done
"$BB" awk '{ for (i = 7; i <= NF && $i != "-"; i++) if ($i ~ /^(shared|master):/) n++ } END { print "global_shared_or_slave_mounts=" n + 0 }' /proc/self/mountinfo
echo "stat_ident_mnt_us=$("$BB" stat -c '%d:%i' /mnt/us/scribe-app) sha256sum_applet=$("$BB" sha256sum </dev/null | cut -c1-8) readlink_ns=$("$BB" readlink /proc/self/ns/mnt)"
/bin/mount --help 2>&1 | grep -E 'make-rprivate|--no-mtab|-n,' | tr -s ' ' | head -3
echo "== foreign mount namespaces"
INIT=$("$BB" readlink /proc/1/ns/mnt)
for p in /proc/[0-9]*; do n=$("$BB" readlink $p/ns/mnt 2>/dev/null) || continue; [ "$n" != "$INIT" ] && echo "pid=${p#/proc/} ns=$n comm=$(cat $p/comm) exe=$("$BB" readlink $p/exe) cmd=$(tr '\0' ' ' < $p/cmdline | cut -c1-120)"; done
echo "== iptables (list only)"; /usr/sbin/iptables -S 2>&1 | sha256sum | cut -c1-16; /usr/sbin/iptables -S 2>&1 | grep -ci scribe
echo "== state"
date -u +%FT%TZ
sha256sum /mnt/us/scribe-app/bin/scribe-app /mnt/us/scribe-app/bin/scribe-lifecycle /mnt/us/scribe-app/bin/scribe-lifecycle-host.sh /mnt/us/scribe-app/state/update/*.v1
find /mnt/us/scribe-data -type f | sort | xargs sha256sum | sha256sum
sqlite3 -readonly /var/local/appreg.db "SELECT handlerId,name,value FROM properties WHERE handlerId LIKE '%markrai%' ORDER BY 1,2;" | sha256sum
echo "preventScreenSaver=$(lipc-get-prop com.lab126.powerd preventScreenSaver) activeApp=$(lipc-get-prop com.lab126.appmgrd activeApp) usb_online=$(cat /sys/class/power_supply/*/online 2>/dev/null | tr '\n' ' ')"
ls -d /mnt/us/scribe-qa /dev/shm/ignite* 2>&1; pidof scribe-lifecycle scribe-app || echo no_ignite_processes
