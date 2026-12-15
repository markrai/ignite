# D1 (after the host pushed the QA tree with scp): verify every pushed byte, finish the layout.
cd $QA || die "no QA tree"
sha256sum -c tools/PUSHED.sha256 >/dev/null || die "pushed file hash mismatch"
for P in baseline candidate; do
  mkdir -p app-$P/logs app-$P/run app-$P/previous-release app-$P/state/update app-$P/state/sync app-$P/state/device
  chmod 755 app-$P/bin/scribe-lifecycle app-$P/bin/scribe-app
  echo qa >app-$P/QA_SENTINEL
done
mkdir -p data
chmod 755 bin/qa-host.sh bin/qa-ns.sh bin/qa-kill.sh
[ -z "$(find $QA -type l)" ] || die "symlink in QA tree"
[ ! -e app-candidate/state/update/install-intent.v1 ] && [ ! -e app-baseline/state/update/install-intent.v1 ] || die "intent"
echo "d1 tree:"; find $QA -type f | sort | xargs sha256sum | sed 's/^/d1 /'
echo "d1 result=PASS"
