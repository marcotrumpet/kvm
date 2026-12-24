#!/bin/bash
# The app controlling two computers (kvm-cli stands in for them, writing down what arrives).
#   desktop/linux/test/run.sh desktop/linux/test/control.sh
set -u
cd /tmp
[ -n "${KVM_BIN:-}" ] || (cd /src && cargo build -q -p kvm-core -p kvm-desktop --bins) || exit 1
kvm=${KVM_BIN:-/target/debug}/kvm cli=${KVM_BIN:-/target/debug}/kvm-cli
failed=0
check() { if eval "$2"; then echo "ok    $1"; else echo "FAIL  $1"; failed=1; fi; }
soon() { for _ in $(seq 24); do eval "$1" 2>/dev/null && return; sleep 0.25; done; false; }
export XDG_CONFIG_HOME=/tmp/config
config=$XDG_CONFIG_HOME/kvm/config.json log=$XDG_CONFIG_HOME/kvm/kvm.log
mkdir -p $XDG_CONFIG_HOME/kvm
id() { "$cli" --state "$1" --name "${2:-x}" id 2>/dev/null | tail -1; }
one=$(id one) two=$(id two) host=$(id $XDG_CONFIG_HOME/kvm)
# As an older version left it, with one computer; the second one is added.
echo "{\"peer_id\": \"$one\", \"peer_name\": \"One\", \"lock_together\": false}" > $config
"$kvm" & app=$!
soon 'grep -q "linking with $one" $log'
kill $app; wait $app
check "the computer paired before is still there" 'grep -q "linking with $one" $log'
python3 - $config $one $two <<'P'
import json, sys
path, one, two = sys.argv[1:]
c = json.load(open(path))
key = lambda k: dict(ctrl=True, alt=True, shift=False, meta=False, key=k)
c["peers"] = [dict(id=one, name="One", hotkey=key(0x0E), edge="right"), dict(id=two, name="Two", hotkey=key(0x0D))]
json.dump(c, open(path, "w"))
P
"$kvm" & app=$!
for n in one two; do
    "$cli" --state $n --name $n run --peer "$host" --exit-after 700 5 --wake-address 020000000009 \
        --displays '[{"id":5,"name":"A","width":1440,"height":900,"main":true,"frame":[0,0,1440,900]}]' > $n.out 2>&1 &
done
soon 'grep -q "connected to one" $log && grep -q "connected to two" $log'
check "both connect" 'grep -q "connected to one" $log && grep -q "connected to two" $log'
sleep 0.5
check "how to wake them is kept" '[ "$(tr -d " \n" < $config | grep -o "\"wake_address\":\[2,0,0,0,0,9\]" | wc -l)" = 2 ]'

got() { grep -c "$2" $1.out; }
xdotool key ctrl+alt+k
check "the first one's shortcut takes control of it" 'soon "grep -q Entered one.out"'
sleep 0.3; xdotool mousemove_relative 30 12; xdotool key a; xdotool click 3; xdotool click 4
check "motion" 'soon "grep -q \"motion updates/s (dx=[1-9]\" one.out"'
check "keys" 'soon "grep -q \"key 0x04 up\" one.out"'
check "buttons" 'soon "grep -q \"Button { button: 1, down: false\" one.out"'
check "wheel" 'soon "grep -q \"Wheel { dx: 0, dy: 1\" one.out"'
check "and only there" '[ "$(got two "^Entered\|motion\|^key")" = 0 ]'
xdotool key ctrl+alt+j
check "the other one's shortcut switches straight to it" 'soon "grep -q Entered two.out && grep -q ^left: one.out"'
xdotool key b
check "keys go there now" 'soon "grep -q \"key 0x05 up\" two.out" && ! grep -q "key 0x05" one.out'
xdotool key ctrl+alt+j
check "the same shortcut comes back" 'soon "grep -q ^left: two.out"'
before=$(got two ^key); xdotool key c; sleep 0.5
check "keys stay here" '[ "$(got two ^key)" = "$before" ]'

# Past the right side, where the first one is: in at its left side, and back.
at() { xdotool getmouselocation | cut -d' ' -f1,2; }
entered=$(got one ^Entered)
xdotool mousemove 1000 440; xdotool mousemove_relative 1 0; sleep 0.2; xdotool mousemove 3199 440
xdotool mousemove_relative 30 0; sleep 0.3
check "reaching the side isn't leaving" '[ "$(got one ^Entered)" = "$entered" ]'
xdotool mousemove_relative 30 0
check "pushed past it, the first one is controlled" 'soon "[ \$(got one ^Entered) -gt $entered ]"'
check "from there, coming back at its left side" 'soon "grep -q \"PointerAbs { x: [0-9]\\{1,2\\}, y: 25[0-9]*, display: 5\" one.out && grep -q \"Confine { display: 4294967295, edges: 1 }\" one.out"'
check "back where that side is" 'soon "[ \"\$(at)\" = \"x:3196 y:540\" ]"'
xdotool mousemove_relative 60 0; sleep 0.3
check "and staying here" '! xdotool mousemove_relative 60 0 || [ "$(got one ^Entered)" = $((entered + 1)) ]'
xdotool keydown shift mousemove 1000 440 mousemove_relative 1 0 sleep 0.2 mousemove 3199 440 mousemove_relative 90 0 sleep 0.2 keyup shift; sleep 0.3
check "nor with a key held" '[ "$(got one ^Entered)" = $((entered + 1)) ]'

printf 'per tutti' | xclip -selection clipboard >/dev/null 2>&1
check "what is copied here goes to both" 'soon "grep -q \"per tutti\" one.out && grep -q \"per tutti\" two.out"'
kill $app; wait $app 2>/dev/null; pkill -INT -x kvm-cli
[ $failed = 0 ] || { grep -v swarm $log; for n in one two; do echo "== $n"; tail -n 20 $n.out; done; }
exit $failed
