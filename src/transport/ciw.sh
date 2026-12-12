set -eu
wid=$1
pid=$2
start=$(date +%s)
deadline=$((start + $4))
identity() {
    owner=$(xdotool getwindowpid "$wid") || exit 10
    [ "$owner" = "$pid" ] || exit 11
}
active() {
    identity
    current=$(xdotool getactivewindow) || exit 12
    [ "$current" = "$wid" ] || exit 13
    now=$(date +%s)
    [ "$now" -ge "$start" ] && [ "$now" -lt "$deadline" ] || exit 16
}
identity
xdotool windowactivate "$wid"
tries=0
while :; do
    current=$(xdotool getactivewindow)
    [ "$current" != "$wid" ] || break
    tries=$((tries + 1))
    [ "$tries" -lt 20 ] || exit 14
    sleep 0.05
done
geometry=$(xdotool getwindowgeometry --shell "$wid")
width=$(printf '%s\n' "$geometry" | sed -n 's/^WIDTH=//p')
height=$(printf '%s\n' "$geometry" | sed -n 's/^HEIGHT=//p')
case "$width" in ''|*[!0-9]*) exit 15;; esac
case "$height" in ''|*[!0-9]*) exit 15;; esac
[ "$width" -gt 1 ] && [ "$height" -gt 20 ] || exit 15
active
xdotool mousemove --window "$wid" "$((width / 2))" "$((height - 20))"
active
xdotool click --window "$wid" 1
sleep 0.3
active
xdotool key --window "$wid" Escape
sleep 0.3
active
xdotool type --window "$wid" --delay 10 -- "$3"
active
xdotool key --window "$wid" Return
printf '%s\n' vcli-ciw-submitted
