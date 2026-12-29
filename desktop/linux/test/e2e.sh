#!/bin/bash
# The app itself, driven over the network by kvm-cli as the Mac (or an iPhone) would.
#   desktop/linux/test/run.sh desktop/linux/test/e2e.sh
set -u
cd /tmp
# KVM_BIN: a folder with binaries to test instead of building them.
[ -n "${KVM_BIN:-}" ] || (cd /src && cargo build -q -p kvm-core -p kvm-desktop --bins) || exit 1
kvm=${KVM_BIN:-/target/debug}/kvm cli=${KVM_BIN:-/target/debug}/kvm-cli
failed=0
check() { if eval "$2"; then echo "ok    $1"; else echo "FAIL  $1"; failed=1; fi; }
layout() { xrandr | grep ' connected\|\*' | tr -s ' '; }

export XDG_CONFIG_HOME=/tmp/config
mkdir -p $XDG_CONFIG_HOME/kvm
"$cli" --state /tmp/viewer --name Viewer id > ids
viewer=$(tail -1 ids)
"$cli" --state $XDG_CONFIG_HOME/kvm id > ids
host=$(tail -1 ids)
"$cli" --state /tmp/pad --name iPad id > ids
pad=$(tail -1 ids)
echo "{\"peer_id\": \"$viewer\", \"peer_name\": \"Viewer\", \"lock_together\": false, \"remotes\": {\"$pad\": \"iPad\"}}" > $XDG_CONFIG_HOME/kvm/config.json
start() { "$kvm" & app=$!; sleep 2; }
run() { timeout -s INT "$1" "$cli" --state /tmp/viewer --name Viewer run --peer "$host" "${@:2}" > out 2>&1; }

before=$(layout)
start
LC_ALL=C.UTF-8 xterm -u8 -e 'stty -echo -icanon min 1; exec cat > /tmp/typed' & term=$!
sleep 1
rm -f pasted panels; touch pasted
# As soon as there is something, whenever the connection is made.
(for _ in $(seq 40); do
    [ -s panels ] || xdotool search --name 'KVM indicator' > panels
    [ -s pasted ] || xclip -o -selection clipboard 2>/dev/null | grep "dal Mac" > pasted
    sleep 0.25
done) &
ffmpeg -v error -re -f lavfi -i sine=frequency=440:duration=60 -ac 2 -f pulse kvm-test & tone=$!
(sleep 6; printf 'dal pc' | xclip -selection clipboard >/dev/null 2>&1) &
run 12 --view 9 --clip "dal Mac €" --audio --cursor --save /tmp/shown.h264 \
    --do "enter; abs 0.02 0.02 0; wait 300; text perché 😀 ciao; wait 700; abs 0.5 0.5 0; confine 4294967295 15; wait 1500; move -3000 0; move -100 0; wait 300; leave"
kill $tone $term
check "what the peer copied, not sent back" '! grep -q "Clipboard.*dal Mac" out'
check "what was copied here" 'grep -q "Clipboard: .*dal pc" out'
check "typed text" '[ "$(cat typed)" = "perché 😀 ciao" ]'
check "pasted" '[ "$(cat pasted)" = "dal Mac €" ]'
check "says who is in control" '[ -s panels ]'
check "display list with frames" 'grep -q "DisplayList.*frame" out'
check "left past the edge" 'grep -q EdgeExit out'
check "pointer's look" 'grep -q "CursorImage: shape" out'
check "pointer's place" 'grep -q "pointer: .*positions/s" out'
check "sound" 'grep -q "sound: \(9\|1[01]\)[0-9]* packets/s" out'
ffmpeg -v error -y -i shown.h264 -update 1 shown.png
check "picture" '[ "$(identify -format %wx%h shown.png)" = 1920x1080 ]'
[ $failed = 0 ] || cat out

# An iPad hears whether its clicks went into text: a terminal, then the bare desktop.
xterm -geometry 80x24+0+0 & term=$!
sleep 1
timeout -k 1 -s INT 8 "$cli" --state /tmp/pad --name iPad run --peer "$host" --remote --view 5 \
    --do "enter; abs 0.1 0.1 0; button 0; wait 600; abs 0.9 0.9 0; button 0; wait 600; leave" > out 2>&1
kill $term
check "clicks into text" '[ "$(grep -o "editing: [a-z]*" out | tr "\n" " ")" = "editing: true editing: false " ]'

# A file it sends lands in the Downloads folder.
mkdir -p pad-files; echo "dall'iPad" > pad-files/from-pad.txt
timeout -k 1 -s INT 3 "$cli" --state /tmp/pad --name iPad run --peer "$host" --remote --send pad-files/from-pad.txt > out 2>&1
check "a file from an iPad" '[ "$(cat "$(find "$HOME" -name from-pad.txt | head -1)")" = "dall'"'"'iPad" ]'
pkill -f "sent a file" # the question whether to show it

# The tray menu, there from the start.
item=$(dbus-send --session --print-reply --dest=org.freedesktop.DBus / org.freedesktop.DBus.ListNames |
    grep -o 'org.kde.StatusNotifierItem[^"]*')
check "tray menu" 'dbus-send --session --print-reply --dest=$item /MenuBar com.canonical.dbusmenu.GetLayout \
    int32:0 int32:-1 array:string: | grep -q "Allow Pairing"'

# The code to scan, read off the screen: the link the iPhone app opens.
item_id=$(dbus-send --session --print-reply --dest=$item /MenuBar com.canonical.dbusmenu.GetLayout \
    int32:0 int32:-1 array:string: | grep -B40 "Code to Scan" | grep '^ *int32' | tail -1 | grep -o '[0-9]*$')
dbus-send --session --print-reply --dest=$item /MenuBar com.canonical.dbusmenu.Event \
    int32:$item_id string:clicked variant:int32:0 uint32:0 >/dev/null
sleep 2; import -window root code.png
check "code to scan" 'zbarimg -q --raw code.png | grep -q "^kvm://pair?id=$host&name=$(cat /etc/hostname)$"'
xdotool search --name "KVM pairing code" windowactivate --sync key Escape; sleep 1
check "closed with Escape" '! xdotool search --name "KVM pairing code" >/dev/null'

# Until the viewer is connected and the desktop is as it asked.
fitted() { for _ in $(seq 60); do [ "$(layout)" = "$before" ] || break; sleep 0.25; done; sleep 0.5; }
# Fitted while viewed, and as before afterwards, also after a crash.
run 20 --view 6 --fit 2 --size 1194x834 & viewing=$!
fitted
check "desktop fitted" '[ "$(layout)" != "$before" ]'
wait $viewing; sleep 1
check "desktop put back" '[ "$(layout)" = "$before" ]'
run 20 --view 6 --fit 2 --size 1194x834 & viewing=$!
fitted
kill -9 $app; wait $viewing
check "still fitted after a crash" '[ "$(layout)" != "$before" ]'
start
check "put back at the next start" '[ "$(layout)" = "$before" ]'
run 20 --view 6 --fit 2 --size 1194x834 & viewing=$!
fitted
check "fitted again" '[ "$(layout)" != "$before" ]'
kill $app; wait $app
check "put back when told to quit" '[ "$(layout)" = "$before" ]'
wait $viewing

# The screen's size changed after the app started (a script at sign-in, say), then again
# while controlled: the pointer still gets everywhere.
at_corner() { [ "$(xdotool getmouselocation | cut -d' ' -f1,2)" = "x:1919 y:1079" ]; }
soon() { for _ in $(seq 60); do "$@" && return; sleep 0.25; done; xdotool getmouselocation; false; }
xrandr --output DUMMY1 --off --output DUMMY0 --mode 1280x1024
start
xrandr --output DUMMY0 --mode 1920x1080; sleep 1
# Pushed to the corner again and again, so it doesn't matter when the connection is made.
run 40 --do "enter$(printf '; move 5000 5000; wait 500%.0s' $(seq 70))" & controlling=$!
check "pointer follows a new screen size" 'soon at_corner'
xrandr --output DUMMY0 --mode 1280x1024; sleep 1
check "a smaller one while controlled" '! at_corner'
xrandr --output DUMMY0 --mode 1920x1080
check "and a bigger one" 'soon at_corner'
kill -INT $controlling 2>/dev/null; pkill -INT -x kvm-cli; wait $controlling
kill $app
[ $failed = 0 ] || cat $XDG_CONFIG_HOME/kvm/kvm.log
exit $failed
