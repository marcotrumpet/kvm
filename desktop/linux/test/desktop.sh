#!/bin/bash
# Starts the desktop, then runs the arguments in it.
export XDG_RUNTIME_DIR=/tmp/runtime
mkdir -p -m 700 $XDG_RUNTIME_DIR
Xorg $DISPLAY -config /opt/xorg.conf -noreset >/tmp/xorg.out 2>&1 &
for _ in $(seq 50); do xdpyinfo >/dev/null 2>&1 && break; sleep 0.1; done
# Two monitors side by side, the second one smaller and lower.
xrandr --output DUMMY0 --mode 1920x1080 --pos 0x0 --primary 2>/dev/null
xrandr --addmode DUMMY1 1280x1024 && xrandr --output DUMMY1 --mode 1280x1024 --pos 1920x56
eval "$(dbus-launch --sh-syntax)"
pulseaudio --start --exit-idle-time=-1 >/dev/null 2>&1
pactl load-module module-null-sink sink_name=speakers >/dev/null 2>&1
pactl set-default-sink speakers >/dev/null 2>&1
openbox >/dev/null 2>&1 &
exec "$@"
