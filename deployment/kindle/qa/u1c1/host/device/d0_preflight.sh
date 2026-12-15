# D0 read-only preflight + gates. Writes nothing.
echo "d0 up=$(up) fw=\"$(cat /etc/prettyversion.txt)\" battery=$(battery) usb_online=\"$(usb_online)\" memavail=$(awk '/MemAvailable/{print $2}' /proc/meminfo)"
echo "d0 df_var=$(df -k /var | awk 'NR==2{print $4}') df_shm=$(df -k /dev/shm | awk 'NR==2{print $4}') df_us=$(df -k /mnt/us | awk 'NR==2{print $4}')"
settings; echo "d0 activeApp=$(lipc-get-prop com.lab126.appmgrd activeApp) drive=$(lipc-get-prop com.lab126.volumd driveModeState)"
echo "d0 ignite_pids=\"$(ignite_pids | tr '\n' ' ')\" global_qa_mounts=$(global_qa_mounts) qa_root=$([ -e $QA ] && echo present || echo absent)"
echo "d0 iptables=$(/usr/sbin/iptables -S 2>&1 | sha256sum | cut -c1-16)"
prod_state | sed 's/^/d0 prod /'
grep -q '^Kindle 5\.18\.6' /etc/prettyversion.txt || die firmware
[ "$(battery)" -ge 40 ] || die "battery below 40%"
[ "$(awk '/MemAvailable/{print $2}' /proc/meminfo)" -ge 250000 ] || die "MemAvailable below 250000 kB"
[ -z "$(ignite_pids)" ] || die "an Ignite process is running"
[ "$(global_qa_mounts)" = 0 ] || die "QA mounts visible globally"
[ "$(lipc-get-prop com.lab126.volumd driveModeState)" = 0 ] || die "USB drive mode active"
echo "d0 result=PASS"
