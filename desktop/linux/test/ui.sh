# For the tests (sourced): choosing in the tray menu and clicking in the Settings window, by
# label. $item is the app's name on the session bus, $tree where the window writes what is in
# it (KVM_SETTINGS_TREE); `screen` runs a command on its desktop.
screen() { "$@"; }
bus() { dbus-send --session --print-reply --reply-timeout=3000 --dest="$item" /MenuBar com.canonical.dbusmenu."$@"; }
menu() { bus GetLayout int32:0 int32:-1 array:string:; }
choose() {
    local n
    n=$(menu | grep -B60 "\"$1\"" | grep '^ *int32' | tail -1 | grep -o '[0-9]*$')
    bus Event int32:"$n" string:clicked variant:int32:0 uint32:0 > /dev/null
}
settings_window() { screen xdotool search --name '^KVM Settings$' 2>/dev/null | tail -1; }
# What is in the window: left top right bottom role label.
shown() { grep -F -- "$1" "$tree"; }
# The middle of the thing with this label (and, if there are several, the nth) in the window,
# scrolled to if need be.
find_in_settings() {
    local n=${2:-1} l t r b rest height
    [ -n "$(settings_window)" ] || { echo "the window is gone, for: $1"; return 1; }
    height=$(screen xdotool getwindowgeometry --shell "$(settings_window)" | sed -n 's/HEIGHT=//p')
    for _ in $(seq 30); do
        read -r l t r b rest < <(grep -v " TextRun " "$tree" | sort -n -k2 -k1 | LABEL=$1 python3 -c "import os, sys
for line in sys.stdin:
    if line.rstrip('\n').split(' ', 5)[5:] == [os.environ['LABEL']]: print(line, end='')" | sed -n "${n}p")
        [ -n "${b:-}" ] || { sleep 0.1; continue; }
        at="$(((l + r) / 2)) $(((t + b) / 2))"
        [ "$b" -gt "$height" ] || [ "$t" -lt 0 ] || return 0
        screen xdotool mousemove --window "$(settings_window)" 400 200 click "$([ "$t" -lt 0 ] && echo 4 || echo 5)"
        sleep 0.15
    done
    echo "not in the window: $1"; return 1
}
press() {
    find_in_settings "$@" || return
    # shellcheck disable=SC2086
    screen xdotool mousemove --window "$(settings_window)" $at sleep 0.05 click 1
    sleep 0.3
}
