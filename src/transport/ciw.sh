set -eu
wid=$1
pid=$2
# Linux uptime is monotonic and avoids spawning a process for each check.
# Use the system monotonic clock on hosts without procfs (e.g. macOS).
clock_ms() {
    if [ -r /proc/uptime ]; then
        read -r uptime idle < /proc/uptime || exit 16
        seconds=${uptime%.*}
        fraction=${uptime#*.}
        # procfs prints centiseconds. Prefix 1 to avoid octal parsing.
        now=$((seconds * 1000 + (1${fraction} - 100) * 10))
    else
        now=$(perl -MTime::HiRes=clock_gettime,CLOCK_MONOTONIC \
            -e 'print int(clock_gettime(CLOCK_MONOTONIC) * 1000)') || exit 16
    fi
}
budget() {
    clock_ms
    [ "$((deadline - now))" -gt "$1" ] || exit 16
}
clock_ms
deadline=$((now + $4 * 1000))
# Reserve 10 ms per printable ASCII byte, plus 100 ms for the final checks.
typing_ms=$((10 * ${#3} + 100))
budget "$((typing_ms + 600))"
identity() {
    owner=$(xdotool getwindowpid "$wid") || exit 10
    [ "$owner" = "$pid" ] || exit 11
}
active() {
    identity
    current=$(xdotool getactivewindow) || exit 12
    [ "$current" = "$wid" ] || exit 13
    budget "$1"
}
identity
budget "$((typing_ms + 600))"
xdotool windowactivate "$wid"
tries=0
while :; do
    current=$(xdotool getactivewindow)
    [ "$current" != "$wid" ] || break
    tries=$((tries + 1))
    [ "$tries" -lt 20 ] || exit 14
    budget "$((typing_ms + 650))"
    sleep 0.05
done
geometry=$(xdotool getwindowgeometry --shell "$wid")
width=$(printf '%s\n' "$geometry" | sed -n 's/^WIDTH=//p')
height=$(printf '%s\n' "$geometry" | sed -n 's/^HEIGHT=//p')
case "$width" in ''|*[!0-9]*) exit 15;; esac
case "$height" in ''|*[!0-9]*) exit 15;; esac
[ "$width" -gt 1 ] && [ "$height" -gt 20 ] || exit 15
active "$((typing_ms + 600))"
xdotool mousemove --window "$wid" "$((width / 2))" "$((height - 20))"
active "$((typing_ms + 600))"
xdotool click --window "$wid" 1
sleep 0.3
active "$((typing_ms + 300))"
xdotool key --window "$wid" Escape
sleep 0.3
active "$typing_ms"
xdotool type --window "$wid" --delay 10 -- "$3"
active 0
xdotool key --window "$wid" Return
printf '%s\n' vcli-ciw-submitted
