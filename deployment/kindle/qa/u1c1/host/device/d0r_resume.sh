# D0r read-only resume pre-check (QA tree and QA handler may exist). Writes nothing.
echo "d0r up=$(up) battery=$(battery) usb_online=\"$(usb_online)\" memavail=$(awk '/MemAvailable/{print $2}' /proc/meminfo)"
settings; echo "d0r ignite_pids=\"$(ignite_pids | tr '\n' ' ')\" global_qa_mounts=$(global_qa_mounts) drive=$(lipc-get-prop com.lab126.volumd driveModeState)"
prod_state | sed 's/^/d0r prod /'
[ "$(battery)" -ge 40 ] || die "battery below 40%"
[ -z "$(ignite_pids)" ] || die "an Ignite process is running"
[ "$(global_qa_mounts)" = 0 ] || die "QA mounts visible globally"
[ "$(lipc-get-prop com.lab126.volumd driveModeState)" = 0 ] || die "USB drive mode active"
sha256sum -c $QA/tools/PUSHED.sha256 >/dev/null 2>&1 || (cd $QA && sha256sum -c tools/PUSHED.sha256 >/dev/null) || die "QA tree changed"
echo "d0r result=PASS (host must also diff the prod lines against D0)"
