# D0 extra (read-only): launcher awk programs on the real global mountinfo, kernel caps, shm, USB.
BB=/bin/busybox
PROTECT="/mnt/us=fuse.fsp /var/local=ext3 /pdata=ext3"; MASK="/mnt/base-us /var/base-local /var/tmp/chroot /var/local/ignite-recovery"
top_line() { "$BB" awk -v mp="$1" '$5 == mp { l = $0 } END { print l }' /proc/self/mountinfo; }
field() { echo "$1" | "$BB" awk -v n="$2" '{ print $n }'; }
PROT_DEVS=""; for s in $PROTECT; do PROT_DEVS="$PROT_DEVS $(field "$(top_line ${s%%=*})" 3)"; done
for m in $MASK; do l=$(top_line "$m"); [ -n "$l" ] && PROT_DEVS="$PROT_DEVS $(field "$l" 3)"; done
echo "prot_devs=$PROT_DEVS"
echo "== leak-scan program on GLOBAL view (expect: protected mounts themselves + alternate views; proves busybox awk runs it)"
"$BB" awk -v devs="$PROT_DEVS" -v app=/mnt/us/scribe-app -v data=/mnt/us/scribe-data -v masks="" '
  BEGIN { n = split(devs, d, " "); for (i = 1; i <= n; i++) dev[d[i]] = 1; m = split(masks, mk, " ") }
  { top[$5] = NR; line[NR] = $0 }
  END { for (r = 1; r <= NR; r++) { split(line[r], f, " "); if (!(f[3] in dev)) continue
      if ((("," f[6] ",") ~ /,ro,/)) continue; if (top[f[5]] != r) continue; print "  writable_view " f[3] " " f[5] } }' /proc/self/mountinfo | sort -u | head -20
"$BB" awk '{ for (i = 7; i <= NF && $i != "-"; i++) if ($i ~ /^(shared|master):/) bad = bad " " $5 } END { print "propagation_program shared_or_slave=[" bad "]" }' /proc/self/mountinfo
echo "== kernel"; uname -r; zcat /proc/config.gz | grep -E 'CONFIG_(NAMESPACES|PID_NS|USER_NS)=' | tr '\n' ' '; echo; ls /proc/self/ns | tr '\n' ' '; echo
echo "== /dev/shm"; grep ' /dev/shm ' /proc/mounts; df -k /dev/shm | tail -1; ls -la /dev/shm | grep -i ignite || echo "no ignite entries in /dev/shm"
echo "== usb"; for f in /sys/class/udc/*/state /sys/class/power_supply/*/online /sys/class/power_supply/*/type; do echo "$f=$(cat $f 2>/dev/null)"; done
echo "volumd.driveModeState=$(lipc-get-prop com.lab126.volumd driveModeState) powerd=$(lipc-get-prop com.lab126.powerd status | tr '\n' ';' | grep -o 'drive_mode_state:[0-9]*;.*Charging: [A-Za-z]*')"
echo "usb_function=$(cat /sys/kernel/config/usb_gadget/*/UDC 2>/dev/null; ls /sys/kernel/config/usb_gadget/*/configs/*/ 2>/dev/null | tr '\n' ' ')"
echo "== net"; ip -4 route 2>/dev/null; echo "ssh_via=$SSH_CONNECTION"
