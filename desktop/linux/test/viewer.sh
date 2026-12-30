#!/bin/bash
# Two real apps, each with a desktop of its own: one views and controls the other.
#   desktop/linux/test/run.sh desktop/linux/test/viewer.sh
set -u
cd /tmp
[ -n "${KVM_BIN:-}" ] || (cd /src && cargo build -q -p kvm-core -p kvm-desktop --bins) || exit 1
kvm=${KVM_BIN:-/target/debug}/kvm cli=${KVM_BIN:-/target/debug}/kvm-cli
failed=0
check() { if eval "$2"; then echo "ok    $1"; else echo "FAIL  $1"; failed=1; fi; }
soon() { for _ in $(seq 32); do eval "$1" 2>/dev/null && return; sleep 0.25; done; false; }
here() { DISPLAY=:7 "$@"; }
there() { DISPLAY=:8 "$@"; }
tree=/tmp/settings.txt
. /src/desktop/linux/test/ui.sh
screen() { here "$@"; }
# Chooses these on a page of the Settings window, and closes it.
in_settings() {
    rm -f "$tree"; choose "Settings…"
    soon '[ -s "$tree" ] && [ -n "$(settings_window)" ]'; sleep 0.3
    for label in "$@"; do press "$label"; done
    here xdotool windowfocus --sync "$(settings_window)" key ctrl+w
    soon '! pgrep kvm-settings'
}

Xorg :8 -config /opt/xorg.conf -noreset -logfile /tmp/xorg8.log vt8 -sharevts > /dev/null 2>&1 &
soon 'there xset q > /dev/null'
there openbox > /dev/null 2>&1 &
there xsetroot -solid '#2060a0'
id() { "$cli" --state "$1/kvm" --name x id 2>/dev/null | tail -1; }
mkdir -p a/kvm b/kvm
a=$(id a) b=$(id b)
key='{"ctrl": true, "alt": true, "shift": false, "meta": false, "key": 14}'
echo "{\"peers\": [{\"id\": \"$b\", \"name\": \"There\", \"hotkey\": $key,
    \"wake_address\": [2, 0, 0, 0, 0, 9]}], \"lock_together\": false,
    \"viewer\": {\"hover\": false, \"sound\": true, \"hevc\": true}}" > a/kvm/config.json
echo "{\"peers\": [{\"id\": \"$a\", \"name\": \"Here\"}], \"lock_together\": false, \"show_indicator\": false,
    \"download_dir\": \"/tmp/b/received\"}" > b/kvm/config.json
XDG_CONFIG_HOME=/tmp/b XDG_DOWNLOAD_DIR=/tmp/b HOME=/tmp/b DISPLAY=:8 "$kvm" & apps=$!
XDG_CONFIG_HOME=/tmp/a KVM_SETTINGS_TREE=$tree "$kvm" & apps="$apps $!"
soon 'grep -q "connected to" a/kvm/kvm.log'
sleep 0.5

finish() {
    kill $apps; wait $apps 2>/dev/null
    [ $failed = 0 ] || {
        echo "== here"; grep -v node a/kvm/kvm.log; echo "== there"; grep -v node b/kvm/kvm.log
    }
    [ ! -d /out ] || cp ./*.png /out
    exit $failed
}

item=org.kde.StatusNotifierItem-${apps##* }-1
choose "View Its Screen"
check "the viewer opens" 'soon "here xdotool search --name \".s Screen$\" > window"'
[ $failed = 0 ] || { menu | grep 'variant  *string'; finish; }
window=$(tail -1 window)
# (xdotool counts the title bar twice.)
where() { read -r X Y WIDTH HEIGHT < <(here xwininfo -id "$window" | awk '/Absolute|Width|Height/ {print $NF}' | xargs); }
# The color in the middle of the viewer, which is the other desktop's.
color() { where; here import -window root -crop 1x1+$((X + WIDTH / 2 + ${1:-0}))+$((Y + HEIGHT / 2 + ${2:-0})) -depth 8 txt:- | grep -o '#[0-9A-F]\{6\}' | head -1; }
near() { python3 -c "import sys; a, b = (bytes.fromhex(s[1:7]) for s in sys.argv[1:]); sys.exit(max(abs(x - y) for x, y in zip(a, b)) > 12)" "$1" "$2"; }
check "with the other desktop in it" 'soon "near \$(color 40 40) \"#2060A0\""'
sleep 1; where
check "in its shape, large" '[ $WIDTH -gt 1500 ] && [ $((WIDTH * 9 / 16 - HEIGHT)) -lt 3 ] && [ $((HEIGHT - WIDTH * 9 / 16)) -lt 3 ]'
check "its sound plays here" 'soon "pactl list sink-inputs | grep -q \"Sound of the other computer\""'

close_to() {
    local at
    at=$(there xdotool getmouselocation | sed 's/[xy]://g')
    python3 -c "import sys; a = [int(v) for v in sys.argv[1:]]; sys.exit(abs(a[0] - a[2]) > 3 or abs(a[1] - a[3]) > 3)" ${at% screen*} "$1" "$2"
}
here xdotool mousemove $((X + WIDTH / 4)) $((Y + HEIGHT / 2)) click 1
check "a click takes control where it was" 'soon "close_to 480 540"'
sleep 0.3; here xdotool mousemove_relative 100 50
check "and the mouse moves that pointer" 'soon "close_to 580 590"'
sleep 0.5; where
here import -window root -crop $((60 * WIDTH / 1920))x$((60 * WIDTH / 1920))+$((X + 570 * WIDTH / 1920))+$((Y + 580 * WIDTH / 1920)) pointer.png
check "which is drawn over the picture" '[ "$(identify -format %k pointer.png)" -gt 3 ]'
here import -window root screen.png; here xdotool mousemove_relative -- -3000 0; sleep 0.3
# (Once it is back, a push would move this desktop's own pointer.)
grep -q "back to this computer" a/kvm/kvm.log || here xdotool mousemove_relative -- -200 0
check "pushed out of the picture, control returns" 'soon "grep -q \"back to this computer\" a/kvm/kvm.log"'
where
beside() { local PX; PX=$(here xdotool getmouselocation | sed 's/x:\([0-9]*\).*/\1/'); [ "$PX" -lt $((X + 1)) ] && [ "$PX" -ge $((X - 14)) ]; }
check "beside the picture" 'soon beside'
[ $failed = 0 ] || echo "pointer $(here xdotool getmouselocation), picture at $X,$Y ${WIDTH}x$HEIGHT"

# A file dropped on it, as a file manager does.
echo "da qui" > "/tmp/a file.txt"
here python3 /src/desktop/linux/test/drop.py "$window" "file:///tmp/a%20file.txt"
check "a file dropped on it is sent" 'soon "grep -q \"da qui\" \"b/received/a file.txt\""'

in_settings "Screen Viewer" "Take control when the pointer comes in"; sleep 0.5
here xdotool mousemove $((X + WIDTH / 2)) 5; sleep 0.2
for f in 0.05 0.2 0.5; do here xdotool mousemove $((X + WIDTH / 2)) $((Y + $(python3 -c "print(int($HEIGHT * $f))"))); sleep 0.1; done
check "on hover too, when wanted" 'soon "[ \$(grep -c \"controlling \" a/kvm/kvm.log) = 2 ]"'
here xdotool key ctrl+alt+k
check "the shortcut returns" 'soon "[ \$(grep -c \"back to this computer\" a/kvm/kvm.log) = 2 ]"'
sleep 0.3; here xdotool mousemove_relative 5 5; sleep 0.3
check "not taken again before leaving it" '[ "$(grep -c "controlling " a/kvm/kvm.log)" = 2 ]'

here xdotool mousemove 5 5; here xdotool windowfocus --sync "$window" key F11
check "full screen" 'soon "here xprop -id $window _NET_WM_STATE | grep -q FULLSCREEN"'
here xdotool key Escape
check "and back" 'soon "! here xprop -id $window _NET_WM_STATE | grep -q FULLSCREEN"'
before=$(there xrandr | grep ' connected')
in_settings "Screen Viewer" "Resize it to fit"
check "the other desktop takes the window's size" 'soon "[ \"\$(there xrandr | grep \" connected\")\" != \"\$before\" ]"'
choose "Close Its Screen"
copy() { echo "$1" > "$1"; echo "file:///tmp/$1" | here xclip -selection clipboard -t text/uri-list; }
copy one; check "copied files are sent" 'soon "grep -q \"sharing 1 copied\" a/kvm/kvm.log"'
in_settings "Sharing" "Up to 500 MB" "Off"; sleep 0.3; copy two; sleep 1.5
check "or not, when turned off" '[ "$(grep -c "sharing 1 copied" a/kvm/kvm.log)" = 1 ]'

check "closed" 'soon "! here xdotool search --name \".s Screen$\""'
check "and its own size back" 'soon "[ \"\$(there xrandr | grep \" connected\")\" = \"\$before\" ]"'

# The other computer goes away: switching to it sends what would wake it.
python3 - > woken <<'P' &
import socket
s = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
s.bind(("", 9)); s.settimeout(15)
print("listening", flush=True)
p = s.recv(200)
print(p == b"\xff" * 6 + p[6:12] * 16, p[6:12].hex(":"))
P
soon 'grep -q listening woken' # Python can take longer to start than the app to send
kill "${apps% *}"
soon 'grep -q "disconnected from" a/kvm/kvm.log'
here xdotool key ctrl+alt+k
check "a computer that is away is woken" 'soon "grep -q \"True 02:00:00:00:00:09\" woken"'
finish
