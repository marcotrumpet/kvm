#!/bin/bash
# The Settings window, used with the mouse and keyboard. Pictures of it go to /out.
#   desktop/linux/test/run.sh desktop/linux/test/settings.sh
set -u
cd /tmp
[ -n "${KVM_BIN:-}" ] || (cd /src && cargo build -q -p kvm-core -p kvm-desktop --bins) || exit 1
kvm=${KVM_BIN:-/target/debug}/kvm cli=${KVM_BIN:-/target/debug}/kvm-cli
failed=0
check() { if eval "$2"; then echo "ok    $1"; else echo "FAIL  $1"; failed=1; fi; }
soon() { for _ in $(seq 24); do eval "$1" 2>/dev/null && return; sleep 0.25; done; false; }
. /src/desktop/linux/test/ui.sh
export XDG_CONFIG_HOME=/tmp/config KVM_SETTINGS_TREE=/tmp/settings.txt
tree=$KVM_SETTINGS_TREE config=$XDG_CONFIG_HOME/kvm/config.json log=$XDG_CONFIG_HOME/kvm/kvm.log
mkdir -p $XDG_CONFIG_HOME/kvm
id() { "$cli" --state "$1" --name x id 2>/dev/null | tail -1; }
one=$(id one) two=$(id two) three=$(id three) host=$(id $XDG_CONFIG_HOME/kvm)
key() { echo "{\"ctrl\": true, \"alt\": true, \"shift\": false, \"meta\": false, \"key\": $1}"; }
echo "{\"peers\": [{\"id\": \"$one\", \"name\": \"MacBook\", \"hotkey\": $(key 14), \"edge\": \"right\"},
    {\"id\": \"$two\", \"name\": \"Mac mini\", \"hotkey\": $(key 13)}], \"remotes\": {\"$three\": \"My iPad\"}}" > $config
is() { python3 -c "import json, sys; c = json.load(open('$config')); sys.exit(not ($1))"; }
picture() { [ ! -d /out ] || [ -z "$(settings_window)" ] || { sleep 0.3; import -window "$(settings_window)" "/out/$1.png"; }; }
mkdir -p bin; printf '#!/bin/sh\ncat /tmp/scheme 2>/dev/null\n' > bin/gsettings; chmod +x bin/gsettings
PATH=/tmp/bin:$PATH "$kvm" & app=$!
"$cli" --state one --name MacBook run --peer "$host" --exit-after 700 5 \
    --displays '[{"id":5,"name":"A","width":1440,"height":900,"main":true,"frame":[0,0,1440,900]}]' > one.out 2>&1 &
soon 'grep -q "connected to" $log'
soon 'dbus-send --session --print-reply --dest=org.freedesktop.DBus / org.freedesktop.DBus.ListNames | grep -q StatusNotifierItem'
item=$(dbus-send --session --print-reply --dest=org.freedesktop.DBus / org.freedesktop.DBus.ListNames |
    grep -o 'org.kde.StatusNotifierItem[^"]*')
menu > menu.txt
check "the tray keeps the everyday entries" 'grep -q "View Its Screen" menu.txt && grep -q "Send Files" menu.txt && ! grep -q "Share Clipboard\|Unpair\|Shortcut" menu.txt'

choose "Settings…"
check "the window opens" 'soon "[ -n \"\$(settings_window)\" ] && shown MacBook"'
[ $failed = 0 ] || { cat $log; exit 1; }
window=$(settings_window)
check "the connected computer says so" 'soon "shown \"Connected (\""'
picture computers
choose "Settings…"; sleep 0.5
check "it opens once" '[ "$(screen xdotool search --name "^KVM Settings$" | wc -l)" -le 2 ] && [ "$(pgrep -c kvm-settings)" = 1 ]'

press "Ctrl+Alt+J"
check "a shortcut is waited for" 'soon "shown \"Press a shortcut\""'
xdotool key a; sleep 0.2
check "not a plain letter" 'shown "Press a shortcut" > /dev/null'
xdotool key ctrl+alt+k; sleep 0.3
check "the app's own shortcut can be pressed" 'soon "is \"c[\\\"peers\\\"][1][\\\"hotkey\\\"][\\\"key\\\"] == 14 and c[\\\"peers\\\"][0][\\\"hotkey\\\"] is None\""'
check "without switching" '! grep -q "controlling " $log'
press "Set…"; xdotool key super+F5
check "any other too" 'soon "is \"c[\\\"peers\\\"][0][\\\"hotkey\\\"] == dict(ctrl=False, alt=False, shift=False, meta=True, key=0x3E)\""'
check "and shown" 'soon "shown Super+F5"'
xdotool mousemove 5 5 key super+F5
check "which then switches" 'soon "grep -q \"controlling \" $log"'
xdotool key super+F5; soon 'grep -q "back to this computer" $log'

press "Switch by moving the pointer to its screen" 2
check "the second computer gets a free side" 'soon "is \"c[\\\"peers\\\"][1][\\\"edge\\\"] == \\\"left\\\"\""'
sleep 0.3
drag() {
    find_in_settings "Screen of $1" || return
    # shellcheck disable=SC2086
    xdotool mousemove --window "$window" $at sleep 0.1 mousedown 1
    for _ in 1 2 3 4 5 6; do xdotool mousemove_relative -- "$2" "$3" sleep 0.04; done
}
drag "MacBook" -12 -28; picture dragging; xdotool mouseup 1
check "dragged above" 'soon "is \"c[\\\"peers\\\"][0][\\\"edge\\\"] == \\\"top\\\" and c[\\\"peers\\\"][0][\\\"edge_offset\\\"] is not None\""'
sleep 0.3; drag "MacBook" -55 14; xdotool mouseup 1
check "where another one is, they change places" 'soon "is \"[p[\\\"edge\\\"] for p in c[\\\"peers\\\"]] == [\\\"left\\\", \\\"top\\\"]\""'
picture arranged

press "Let others pair with this computer for 2 minutes"
check "others can pair" 'soon "shown \"Let others pair with this computer (\""'
press "Copy"
check "the ID is copied" 'soon "[ \"\$(xclip -o -selection clipboard)\" = $host ]"'
printf '%s' "$(id four)" | xclip -selection clipboard > /dev/null 2>&1
at="0 0"; find_in_settings "Pair"; read -r x y <<< "$at"
xdotool mousemove --window "$window" $((x - 200)) "$y" click 1 sleep 0.2 key ctrl+v sleep 0.3; picture internet; press "Pair"
check "a pasted ID is asked to pair" 'soon "shown \"Asked the other computer\""'

press "iPhone and iPad"; sleep 0.3
import -window root code.png; picture phones
check "the code to scan" 'zbarimg -q --raw code.png | grep -q "^kvm://pair?id=$host&name="'
press "Remove"
check "removing asks first" 'soon "shown \"Really Remove\"" && is "len(c[\"remotes\"]) == 1"'
press "Really Remove"
check "then does it" 'soon "is \"not c[\\\"remotes\\\"]\""'

press "Sharing"; picture sharing; press "Share clipboard"
check "a setting is changed" 'soon "is \"not c[\\\"share_clipboard\\\"]\""'
press "Up to 500 MB"; picture choices; press "Up to 1 GB"
check "and one with choices" 'soon "is \"c[\\\"copied_files_limit\\\"] == 1 << 30\""'
press "Screen Viewer"; picture viewer; press "General"; picture general
check "drawing it leaves the computer alone" '[ "$(ps -o cputimes= -p "$(pgrep kvm-settings)")" -lt 20 ]'

xdotool windowsize "$window" 640 420; sleep 0.5; picture small
xdotool windowfocus --sync "$window" key ctrl+w
check "it closes" 'soon "! pgrep kvm-settings"'
# On a dark desktop with everything twice as large (a gsettings and an Xft.dpi of its own).
echo "Xft.dpi: 192" | xrdb -merge; echo "prefer-dark" > scheme
choose "Settings…"
check "and opens again" 'soon "pgrep kvm-settings"'
soon '[ -n "$(settings_window)" ]'; sleep 0.5; picture dark
echo "Xft.dpi: 96" | xrdb -merge
sleep 0.5; pkill -9 kvm-settings; sleep 0.3
check "a crash of it leaves the connection" 'kill -0 $app && ! grep -q "disconnected\|lost" $log'
choose "Settings…"; soon "pgrep kvm-settings"; kill $app; wait $app 2>/dev/null
check "it closes with the app" 'soon "! pgrep kvm-settings"'
pkill -INT -x kvm-cli
[ $failed = 0 ] || { grep -v swarm $log; cat $tree; }
exit $failed
