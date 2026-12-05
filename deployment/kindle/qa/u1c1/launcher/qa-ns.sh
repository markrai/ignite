# U1C.1a QA namespace stage (run by qa-host.sh as: busybox unshare -m --propagation private
# busybox sh qa-ns.sh). Root, inside a fresh mount namespace, still appmgrd's child PID.
#
# Order: verify the namespace and private propagation -> verify the global view and sources ->
# self-bind protected mounts -> mask alternate views -> bind QA trees -> make protected mounts
# read-only -> verify everything -> exec scribe-lifecycle. Any failed check exits 1 BEFORE any
# Ignite binary runs, so LIPC is never opened and appmgrd sees a failed launch.
# Only per-mount (bind) flags are changed: no superblock remount, no mtab write (-n), no file is
# created anywhere except the launcher log in /dev/shm. Every mount here dies with the namespace.

umask 077
BB=/bin/busybox
MOUNT=/bin/mount
QA_BIN_DIR=${0%/*}
. "$QA_BIN_DIR/qa-ns.conf" || exit 1

up() { cut -d' ' -f1 /proc/uptime; }
log() {
  [ -L "$QA_LAUNCH_LOG" ] && return 0
  echo "ts=$(date +%s) up=$(up) pid=$$ qa_ns $*" >>"$QA_LAUNCH_LOG" 2>/dev/null || true
}
fail() {
  log "status=refused check=$1 detail=\"$2\" action=exit_before_lipc"
  exit 1
}
mnt() { "$MOUNT" -n "$@" 2>>"$QA_LAUNCH_LOG" || fail mount "mount $*"; }

# mountinfo helpers (fields: 1 id, 2 parent, 3 dev, 4 root, 5 mountpoint, 6 per-mount opts,
# optional fields..., "-", fstype, source, super opts). "top" = last entry for a mountpoint.
top_line() { "$BB" awk -v mp="$1" '$5 == mp { l = $0 } END { print l }' /proc/self/mountinfo; }
field() { echo "$1" | "$BB" awk -v n="$2" '{ print $n }'; }
fstype_of() { echo "$1" | "$BB" awk '{ for (i = 7; i <= NF; i++) if ($i == "-") { print $(i + 1); exit } }'; }
is_ro() { case ",$(field "$1" 6)," in *,ro,*) return 0 ;; esac; return 1; }
ident() { "$BB" stat -c '%d:%i' "$1" 2>/dev/null; }

T0=$(up)
SELF_NS=$("$BB" readlink /proc/self/ns/mnt)
INIT_NS=$("$BB" readlink /proc/1/ns/mnt)
log "phase=start profile_file=$QA_MANIFEST ns=$SELF_NS init_ns=$INIT_NS"

# ---- 1. namespace and propagation -------------------------------------------------------------
[ "$(id -u)" = 0 ] || fail uid "not root"
[ -n "$SELF_NS" ] && [ -n "$INIT_NS" ] && [ "$SELF_NS" != "$INIT_NS" ] ||
  fail private_ns "not in a private mount namespace ($SELF_NS)"
GLOBAL0=$("$BB" sha256sum </proc/1/mountinfo)
mnt --make-rprivate /
"$BB" awk '{ for (i = 7; i <= NF && $i != "-"; i++) if ($i ~ /^(shared|master):/) bad = bad " " $5 }
  END { if (bad != "") { print bad; exit 1 } }' /proc/self/mountinfo >/dev/null ||
  fail propagation "a mount is still shared or slave"

# ---- 2. preconditions: profile, binaries, sources, quiescence, descriptors ---------------------
[ -f "$QA_MANIFEST" ] && [ ! -L "$QA_MANIFEST" ] || fail manifest "missing $QA_MANIFEST"
PROFILE=$("$BB" sed -n 's/^profile=//p' "$QA_MANIFEST")
WANT_LIFE=$("$BB" sed -n 's/^lifecycle_sha256=//p' "$QA_MANIFEST")
WANT_APP=$("$BB" sed -n 's/^app_sha256=//p' "$QA_MANIFEST")
WANT_LIFE_SIZE=$("$BB" sed -n 's/^lifecycle_size=//p' "$QA_MANIFEST")
WANT_APP_SIZE=$("$BB" sed -n 's/^app_size=//p' "$QA_MANIFEST")
VERIFY=$("$BB" sed -n 's/^verify=//p' "$QA_MANIFEST")
case "$VERIFY" in hash | size) ;; *) fail manifest "verify=$VERIFY" ;; esac
case "$PROFILE" in candidate | baseline) ;; *) fail manifest "profile=$PROFILE" ;; esac
QA_APP=$QA_APP_PREFIX$PROFILE
echo "$WANT_LIFE$WANT_APP" | "$BB" grep -qE '^[0-9a-f]{128}$' || fail manifest "hashes"

for d in "$QA_ROOT" "$QA_APP" "$QA_DATA" "$QA_APP/bin" "$QA_APP/state/update" "$PROD_APP" "$PROD_DATA"; do
  [ -d "$d" ] && [ ! -L "$d" ] || fail source "not a real directory: $d"
done
[ -z "$("$BB" find "$QA_ROOT" -type l 2>/dev/null | "$BB" head -n 1)" ] || fail source "symlink inside $QA_ROOT"
# Install intents never run under QA. QA pending-health is allowed only when the manifest says
# update_state=allow (B-7 rehearsal); it then lives entirely inside the QA tree.
[ ! -e "$QA_APP/state/update/install-intent.v1" ] || fail qa_update_state "install-intent.v1 present"
UPDATE_STATE=$("$BB" sed -n 's/^update_state=//p' "$QA_MANIFEST")
if [ "$UPDATE_STATE" != allow ] && [ -e "$QA_APP/state/update/pending-health.v1" ]; then
  fail qa_update_state "pending-health.v1 present without update_state=allow"
fi
for p in /proc/[0-9]*; do
  exe=$("$BB" readlink "$p/exe" 2>/dev/null) || continue
  case "$exe" in
    "$PROD_APP"/bin/* | /dev/shm/ignite-runtime/* | "$QA_RUNTIME_DIR"/* | "$QA_ROOT"/*)
      fail quiescence "Ignite process ${p#/proc/} running: $exe" ;;
  esac
done
for fd in /proc/$$/fd/*; do
  n=${fd##*/}
  [ "$n" -le 2 ] 2>/dev/null && continue
  tgt=$("$BB" readlink "$fd" 2>/dev/null) || continue
  case "$tgt" in
    socket:* | pipe:* | anon_inode:* | /dev/* | "/proc/$$/fd" | "$QA_BIN_DIR"/*) continue ;;
  esac
  # A directory anywhere, or anything on a protected or masked filesystem, would bypass the
  # read-only view (openat/fchdir/write through the old file): refuse. Other files are logged.
  [ -d "$fd" ] && fail inherited_fd "fd $n -> directory $tgt"
  for spec in $PROTECT; do
    case "$tgt" in "${spec%%=*}" | "${spec%%=*}"/*) fail inherited_fd "fd $n -> protected $tgt" ;; esac
  done
  for m in $MASK; do
    case "$tgt" in "$m" | "$m"/*) fail inherited_fd "fd $n -> masked $tgt" ;; esac
  done
  log "inherited_fd_allowed fd=$n target=$tgt"
done

# Expected identities BEFORE any change.
PROT_DEVS=""
for spec in $PROTECT; do
  mp=${spec%%=*}
  want=${spec#*=}
  line=$(top_line "$mp")
  [ -n "$line" ] || fail identity "$mp is not a mount point"
  [ "$(fstype_of "$line")" = "$want" ] || fail identity "$mp type $(fstype_of "$line") != $want"
  sub=$("$BB" awk -v mp="$mp/" 'index($5, mp) == 1 { print $5 }' /proc/self/mountinfo | "$BB" head -n 1)
  [ -z "$sub" ] || fail identity "unexpected mount below $mp: $sub"
  PROT_DEVS="$PROT_DEVS $(field "$line" 3)"
done
# Devices behind masked mount points (e.g. the vfat store under /mnt/us) are protected too.
for m in $MASK; do
  line=$(top_line "$m")
  [ -n "$line" ] && PROT_DEVS="$PROT_DEVS $(field "$line" 3)"
done
APP_SRC_ID=$(ident "$QA_APP")
DATA_SRC_ID=$(ident "$QA_DATA")
PROD_APP_ID=$(ident "$PROD_APP")
[ -n "$APP_SRC_ID" ] && [ -n "$DATA_SRC_ID" ] && [ "$APP_SRC_ID" != "$PROD_APP_ID" ] ||
  fail identity "QA sources unresolved or equal to production"
T1=$(up)

# ---- 3. mounts (namespace-private) -------------------------------------------------------------
for spec in $PROTECT; do mnt --bind "${spec%%=*}" "${spec%%=*}"; done
for m in $MASK; do
  if [ -d "$m" ]; then
    mnt -t tmpfs -o ro,nosuid,nodev,noexec,size=4k,mode=000 qa-mask "$m"
  else
    log "mask_skipped path=$m reason=absent"
  fi
done
mnt --bind "$QA_APP" "$PROD_APP"
mnt --bind "$QA_DATA" "$PROD_DATA"
for spec in $PROTECT; do mnt -o remount,bind,ro "${spec%%=*}"; done
T2=$(up)

# ---- 4. verification (fail closed) -------------------------------------------------------------
[ "$("$BB" sha256sum </proc/1/mountinfo)" = "$GLOBAL0" ] || fail global_view "global mount table changed during setup"
[ "$("$BB" readlink /proc/self/ns/mnt)" = "$SELF_NS" ] || fail private_ns "namespace changed"
for spec in $PROTECT; do
  line=$(top_line "${spec%%=*}")
  is_ro "$line" || fail read_only "${spec%%=*} is not read-only: $line"
done
for pair in "$PROD_APP:$APP_SRC_ID" "$PROD_DATA:$DATA_SRC_ID"; do
  target=${pair%%:*}
  line=$(top_line "$target")
  is_ro "$line" && fail qa_bind "$target is read-only"
  [ "$(ident "$target")" = "${pair#*:}" ] || fail qa_bind "$target does not resolve to the QA source"
done
for m in $MASK; do
  [ -d "$m" ] || continue
  line=$(top_line "$m")
  [ "$(fstype_of "$line")" = tmpfs ] && is_ro "$line" || fail mask "$m not masked: $line"
  [ -z "$("$BB" ls -A "$m" 2>/dev/null)" ] || fail mask "$m not empty"
done
# Any writable mount of a protected filesystem must be a QA bind (root = the QA source).
LEAK=$("$BB" awk -v devs="$PROT_DEVS" -v app="$PROD_APP" -v data="$PROD_DATA" -v masks="$MASK" '
  BEGIN { n = split(devs, d, " "); for (i = 1; i <= n; i++) dev[d[i]] = 1; m = split(masks, mk, " ") }
  { top[$5] = NR; line[NR] = $0 }
  END {
    for (r = 1; r <= NR; r++) {
      split(line[r], f, " ")
      if (!(f[3] in dev)) continue
      if ((("," f[6] ",") ~ /,ro,/)) continue
      if (top[f[5]] != r) continue                      # covered by a later mount
      hidden = 0
      for (i = 1; i <= m; i++) if (f[5] == mk[i] || index(f[5], mk[i] "/") == 1) hidden = 1
      if (hidden) continue
      if (f[5] == app || f[5] == data) continue          # QA binds, identity-checked above
      print f[5]
    }
  }' /proc/self/mountinfo)
[ -z "$LEAK" ] || fail alternate_view "writable protected view: $LEAK"
[ "$(ident "$PROD_APP/state/update")" = "$(ident "$QA_APP/state/update")" ] || fail qa_bind "update state is not the QA directory"

cd / || fail cwd "cd /"
[ "$("$BB" readlink /proc/$$/cwd)" = / ] && [ "$("$BB" readlink /proc/$$/root)" = / ] || fail cwd "cwd/root"
[ "$("$BB" stat -c %s "$PROD_APP/bin/scribe-lifecycle")" = "$WANT_LIFE_SIZE" ] &&
  [ "$("$BB" stat -c %s "$PROD_APP/bin/scribe-app")" = "$WANT_APP_SIZE" ] || fail binary_size "size mismatch"
GOT_LIFE=unverified
GOT_APP=unverified
if [ "$VERIFY" = hash ]; then
  # Reads both binaries (page cache warm-up): gate launches only, never timing launches.
  GOT_LIFE=$("$BB" sha256sum "$PROD_APP/bin/scribe-lifecycle" | "$BB" cut -d' ' -f1)
  GOT_APP=$("$BB" sha256sum "$PROD_APP/bin/scribe-app" | "$BB" cut -d' ' -f1)
  [ "$GOT_LIFE" = "$WANT_LIFE" ] && [ "$GOT_APP" = "$WANT_APP" ] ||
    fail binary_hash "lifecycle=$GOT_LIFE app=$GOT_APP"
fi
T3=$(up)

ms() { "$BB" awk -v a="$1" -v b="$2" 'BEGIN { printf "%d", (b - a) * 1000 }'; }
log "status=ready profile=$PROFILE ns=$SELF_NS precheck_ms=$(ms "$T0" "$T1") mount_ms=$(ms "$T1" "$T2") verify=$VERIFY verify_ms=$(ms "$T2" "$T3") total_ms=$(ms "$T0" "$T3") lifecycle_sha256=$GOT_LIFE app_sha256=$GOT_APP"

# ---- 5. exec scribe-lifecycle (same PID; production argument set at the fixed paths) ----------
unset LD_PRELOAD LD_LIBRARY_PATH
if [ "$PROFILE" = candidate ]; then
  # shellcheck disable=SC2086
  exec "$PROD_APP/bin/scribe-lifecycle" --host --service "$QA_SERVICE" \
    --runtime-dir "$QA_RUNTIME_DIR" --ram-log-dir "$QA_RAM_LOG_DIR" \
    --child "$PROD_APP/bin/scribe-app" -- $QA_CHILD_ARGS
fi
# shellcheck disable=SC2086
exec "$PROD_APP/bin/scribe-lifecycle" --host --service "$QA_SERVICE" \
  --child "$PROD_APP/bin/scribe-app" -- $QA_CHILD_ARGS
