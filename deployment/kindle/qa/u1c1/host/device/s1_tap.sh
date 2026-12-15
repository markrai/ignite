# Inject one protocol-B finger tap at UI (X,Y) on /dev/input/touch (identity mapping, rotate=3),
# then report the child's touch_frame lines. Args: X Y CHILD_LOG
TDEV=/dev/input/touch
oct() { printf '\\%03o' $(( $1 & 255 )); }
le16() { printf '%s%s' "$(oct $1)" "$(oct $(($1 >> 8)))"; }
le32() { if [ "$1" -lt 0 ]; then printf '\\377\\377\\377\\377'; else printf '%s%s%s%s' "$(oct $1)" "$(oct $(($1 >> 8)))" "$(oct $(($1 >> 16)))" "$(oct $(($1 >> 24)))"; fi; }
ev() { printf '\\000\\000\\000\\000\\000\\000\\000\\000%s%s%s' "$(le16 $1)" "$(le16 $2)" "$(le32 $3)"; }
SYN=$(ev 0 0 0)
tid=$(awk '{split($1,a,"."); print a[2] % 900 + 100}' /proc/uptime)
DOWN="$(ev 3 47 0)$(ev 3 57 $tid)$(ev 3 53 $1)$(ev 3 54 $2)$(ev 3 58 61)$(ev 3 48 9)$SYN"
UP="$(ev 3 47 0)$(ev 3 57 -1)$SYN"
n0=$(grep -c touch_frame $3)
printf "$DOWN" > $TDEV; usleep 80000; printf "$UP" > $TDEV
sleep 2
echo "s1tap device=$(readlink -f $TDEV) touch_frames_before=$n0 after=$(grep -c touch_frame $3)"
grep touch_frame $3 | tail -2 | cut -c1-220
