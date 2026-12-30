# Wire protocol (v2)

One QUIC connection per peer pair (iroh, ALPN `kvm/1`). Both ends are authenticated by their
Ed25519 endpoint id; only the paired id is accepted. The side with the smaller id dials.

Remote controls (the iPhone/iPad app) are the exception: they always dial, and a computer
accepts them on a second link next to the one with its paired peer, from any id in its list
of paired remote controls, one session at a time. They control and view it and may share
their clipboard, and files go both ways when sent on purpose (computers up to 0.28 refuse
them, stopping the stream with code 1). The computer refuses files copied for pasting
(`clipboard = true`), `Lock` and `WakeAddress` from them.

## Channels

| Channel | Reliability | Carries |
|---|---|---|
| QUIC datagrams | unreliable | `Datagram::Motion`, `Datagram::Audio`, `Datagram::Microphone`, `Datagram::Cursor` |
| first bi-directional stream | reliable, ordered | `Control` frames: u32 LE length + postcard body, max 64 KiB |

## Motion

`Motion { seq, x, y, scroll_x, scroll_y }` holds *cumulative* totals since the connection
started. The receiver injects the difference from the last applied state and ignores
anything with an older `seq`. A lost datagram costs nothing: the next one catches up.
`Key`/`Button` frames carry the sender's current `Motion`, so the pointer is caught up
before a click lands even if the datagrams before it were lost. If the path can't carry
datagrams, motion falls back to `Control::Motion` on the stream.

## Control

`Hello{version,name}` (dialer first) · `Ping{nonce}`/`Pong{nonce}` · `Enter` · `Leave` ·
`Key{code: HID usage, down, motion}` · `Button{button, down, motion}` ·
`Consumer{usage: HID consumer-page usage, down}` (media and system keys) · `Motion` ·
`Text(String)` (typed as-is whatever the receiver's keyboard layout, max 16 KiB: a phone's
on-screen keyboard has no key positions to send; line breaks and tabs are typed as keys) ·
`Gesture{kind, phase, value}` (pinch: magnification change x 10000, or rotation: degrees
counterclockwise x 100; phases 1 began, 2 changed, 4 ended; replayed as real trackpad
gesture events).

`Lock` (the sender's screen locked; the receiver locks too if its user wants that) ·
`WakeAddress(mac)` (6 bytes, for Wake-on-LAN) · `TakeBack` (from the controlled
side: its user took the machine back; the receiver stops controlling and viewing it, and
the sender has already released its input and stopped sharing) ·
`TextFocus{editing, secure}` (host to a viewer that set `VideoParams.codecs` bit 2 and
controls it: see Text focus below) ·
`Pen{phase, tool, display, samples}` (a stylus, to hosts that take one: see Pen below).

The receiver only injects input between `Enter` and `Leave`, tracks what it holds down, and
drops key-ups for keys it never pressed. `Leave` releases everything still held.

## Liveness

Each side pings every 250 ms, and liveness is measured on *pongs* to its own pings, so a
one-way loss stalls both sides.
- **1 s without a pong:** release everything held, drop control on both sides (`Stalled`).
- **Pongs resume:** `Recovered`, but control stays local.
- **5 s without a pong:** close the connection; the link reconnects.
- **Through a relay server** the limits are 3 s and 10 s: a second's delay there is no sign of a
  lost link. Video starts at 250 kbit/s (the public relays carry about 350), and starts over at
  the usual rate once the path is direct.

## Unidirectional streams

Each starts with a kind byte: `0` video frame, `1` clipboard, `2` file, `3` cursor image.
Receivers skip kinds they don't know. Priorities: control stream 10, cursor images 0,
clipboard -5, video -10, files -20, so input always goes first.

### Video

`seq: u64 LE | flags: u8 (1 = keyframe) | payload`. At most 3 frames in flight; beyond that
the host refuses frames and encodes the next as a keyframe. The viewer delivers frames in
order and, after a loss (a gap for 40 ms), waits for the next keyframe and requests one.

Payload (the apps' format): `codec << 7 | nalLengthSize: u8 | parameterSetCount: u8 |
(len: u16 BE, bytes)* | AVCC`. Codec 0 is H.264 (SPS, PPS), 1 HEVC (VPS, SPS, PPS); the
host uses HEVC only when `VideoParams.codecs` bit 0 says the viewer decodes it. Keyframes
carry the parameter sets.

The host adapts the bitrate every 500 ms, between 1 Mbit/s and the viewer's ceiling.
Congestion (3 or more frames refused in a tick, or mean frame delivery time 40 ms above the
best seen on two ticks in a row) cuts it to 75% and holds it for 2 s. Before that, delivery
creeping above the best seen (the smaller of the last two ticks' means) stops the climb at 15
ms over it and steps the rate back to 92% at 25 ms over it. The rate where either happened
is remembered: climbing (30% a tick until the first congestion, 6% after) goes only up to
90% of it, then 1% a tick up to it, and past it (8% higher) only after 10 s there without
creep. So the rate settles just below what the link carries instead of overshooting it
every few seconds.

A Mac host also keeps within what its video encoder can do (`EncoderLoad.swift`): at most two
frames inside it, skipping the rest, and if that keeps losing frames, a lower frame rate, then
a smaller picture. It tries more again after a while.

### Pointer (cursor)

A viewer that draws the host's pointer itself sets bit 1 of `VideoParams.codecs` (bit 0 is
HEVC). Hosts that predate it ignore the bit and keep the pointer in the picture; hosts that
know it, when the path carries datagrams, capture without the pointer and send it apart, so
it moves smoothly whatever the video does:

- `Datagram::Cursor { seq, x, y, visible, shape, applied }`, when it moves and every 250 ms:
  where it is on the display streamed (`x`, `y` as fractions scaled to 0..=65535), whether
  it is on that display, which image it shows, and the newest motion `seq` from the viewer
  the host had applied when it read the position. The viewer drops positions older than one
  it has, and while controlling adds the motion it sent after `applied`, so the pointer it
  shows is where the host's will be. In between, it moves its pointer with its own motion as
  it sends it.
- a `3` stream with `CursorImage { shape, hot_x, hot_y, width, height, display_width,
  display_height, png }` (postcard), when the pointer's look changes and when viewing
  starts: PNG, hotspot in its pixels, its size and the display's in the host's points (which
  scale it, and the viewer's own motion, onto the picture). `shape` is new for every image.

Both are sent only to viewers that set the bit, so older viewers never see them. At the
login window a macOS host keeps drawing the pointer into the picture.

### Text focus

A viewer with an on-screen keyboard sets bit 2 of `VideoParams.codecs` (`TEXT_FOCUS`). While
it views and controls the host, the host sends `Control::TextFocus { editing, secure }`
when its keyboard focus goes into a text field (`editing`; `secure` for a password field),
leaves text fields, or moves to another text field, and again on `VideoStart` and `Enter`
so a viewer joining late knows where it is. The viewer may bring up its keyboard while
`editing`, and put it away when it isn't. `TextFocus` is sent only to viewers that set the
bit: hosts and viewers that predate it never see one.

### Pen

A host that can replay a drawing tablet's pen says so with `"pen": true` on the displays of
its list (macOS only so far). Only such hosts may be sent `Control::Pen { phase, tool,
display, samples }`, the last `Control` variant: others can't decode it and would drop the
link. `phase`: 0 hover, 1 down, 2 move, 3 up, 4 away; `tool`: 0 tip, 1 eraser. `samples` (at
most 256, oldest first; may be empty for up and away) are where the pen was since the last
message, each `x, y: u16` (fractions of the display x 65535), `pressure: u16` (0 to 65535),
`tilt_x, tilt_y: i16` (hundredths of a degree from upright, positive with the pen's top to the
right and towards the bottom of the display) and `rotation: u16` (hundredths of a degree
clockwise around its own axis). It goes on the reliable stream: a line needs all its points.
Counts only while controlling; `Leave` or a stall lifts a pen still down. A macOS host posts
a tablet proximity event as the pen comes and goes, and mouse events with a tablet point's
fields for each sample.

### Clipboard

Opaque to the core (max 32 MiB). The apps use: `count: u16 BE`, then per entry
`type_len: u16 BE | type (UTF-8, MIME) | len: u32 BE | bytes`. Types: `text/plain`
(UTF-8), `text/html`, `text/rtf`, `image/png`.

### Files

`header_len: u32 LE | FileHeader (postcard) | bytes`. `FileHeader { transfer, index, count,
path, kind (file/dir/symlink), size, mode, mtime, target, offset, total, clipboard }`, one
stream per entry, folders before their contents; `path` is relative and '/'-separated, its first component the
item that was sent. Receivers keep permission bits (never setuid/setgid/sticky), modification times, empty
folders and symbolic links whose target stays inside the sent item (relative, any `..`
first, and only inside a sent folder); they never write through a link. A macOS receiver
quarantines what arrives, like AirDrop, so Gatekeeper checks apps before they first run. They keep only plain path components, write `.name.kvmpart` and
rename once the size matches, and give clashing top-level items Finder-style names.

Files copied in a file manager travel the same way with `clipboard = true`: the receiver
writes them to `<clipboard dir>/<transfer>/` and the app offers them for pasting. The
clipboard payload announces them with an `application/x-kvm-files` entry: JSON
`{"transfer": "<id>", "names": ["top-level item", ...]}`. Copies above the sender's limit
are announced as `application/x-kvm-files-too-large`: `{"names": [...], "bytes": n}`.

### Audio

With `VideoParams.audio`, the host also sends its sound (not the app's own), one AAC-ELD
packet (48 kHz stereo, 128 kbit/s, 512 frames) per `Datagram::Audio`: `kind: u8 | bytes`,
kind 0 the encoder's magic cookie (before the first packet and every 200 packets, so the
viewer can start or recover any time), kind 1 a packet. Lost packets are skipped, and the
viewer drops packets while more than 150 ms are queued, so delay can't build up. Without
datagrams there is no sound.

### Microphone

The other way, the controller may send its microphone while it controls the receiver
(after `Enter`, before `Leave`): `Datagram::Microphone`, same payloads as `Audio` (mono
input on both channels). Senders without an AAC-ELD encoder (the Windows and Linux apps)
use kind 2 instead: one Opus packet, 48 kHz stereo, 10 ms (480 frames), no cookie. The Linux
app sends its sound (`Audio`) the same way. Receivers
skip kinds they don't know. The core sends it only while controlling and passes it on only
while controlled. A macOS receiver plays it into the hidden output device of its "KVM
Microphone" driver, which loops it into the "KVM Microphone" input that call apps use.

### Displays

Each side sends `Control::DisplayList` on connecting, again when its displays change, and
when it starts being viewed: JSON `[{"id": u32, "name": str, "width": px, "height": px,
"main": bool, "frame": [x, y, width, height], "pen": bool}, ...]` ordered left to right. `frame` is where
the display is on the sender's desktop, in points with a top-left origin (macOS global
coordinates; X11 root window pixels on Linux). It also says that the sender follows `Confine`
and reports `EdgeExit`, so the pointer can move across to it; the Windows app doesn't and
leaves it out. `pen`: see Pen above. `VideoParams.display` and `PointerAbs.display` pick one by id; 0
means the main display.

With `VideoParams.fit_host` (main display only), the host re-lays out its desktop to the
viewer: a macOS host creates a virtual display and mirrors its main display onto it, so the
picture keeps the viewer's aspect ratio. 1 sizes it to `max_width` x
`max_height`; 2 keeps only that aspect ratio, at about the host's own pixel
count, so `max_*` stays a cap the viewer can raise when zooming in. The virtual display is
the main one while it exists; it goes away with `VideoStop`, a request with `fit_host` 0,
or the connection.

`fit_host` 3 instead adds the virtual display as an extra screen at `max_width` x
`max_height`, to the right of the host's own, like Sidecar. While it exists it is display 0
(and the `main` one in the display list) for the viewer; the host's real main display is
still there by its id.

`VideoParams.text_size` (main display only) makes a macOS host draw its desktop bigger or
smaller while viewed, so it is easier to tap or fits more: 0 default, 1 smaller (80%), 2
larger (125%), 3 largest (150%). The host keeps the display's pixel count but changes its
size in points, through the same virtual display; with `fit_host` 0 it is sized like the
host's main display.

Linux hosts (X11) do both through RandR, on the main monitor itself. Desktops there draw one
pixel per point, so `fit_host` 1 takes only the shape from `max_*`, with no more pixels than
the monitor's own. The monitor scales the result (a CRTC transform), or switches to a mode of
that size where the driver has no transforms. `fit_host` 3 needs a video output with nothing
plugged into it that the driver lets be switched on; without one it falls back to fitting the
main monitor. Everything is put back as before afterwards. Windows hosts ignore both.

### Viewer control and moving across

`Confine{display, edges}` keeps the controlled side's pointer on one display, or with
`display` 0xFFFFFFFF anywhere on its desktop, and asks it to report pushes of 40 points
past the edges in `edges` (bits: 1 left, 2 right, 4 top, 8 bottom). On the whole desktop
only outer edges count, where no other display is beyond. A push answers `EdgeExit{edge,
along, display}`: the edge (0 left, 1 right, 2 top, 3 bottom), the display's id, and the
spot along that edge as 0..=65535. Dragging never counts. 0xFFFFFFFF with no edges, or
`Leave`, lifts it.

Entering control from the screen viewer, the controller sends `Enter`, `PointerAbs` (where
the cursor entered the picture) and `Confine{display, all edges}`. On `EdgeExit` it returns
control and puts its own cursor just outside the viewer at the matching spot.

Moving across: the user drags the other computer's displays next to their Mac's in
Settings, which gives the side it is on and where along that side its desktop's bounding box
starts (in points, from the start of this Mac's), and the other computer's display list
gives its displays' frames. When the pointer is pushed past this
Mac's outer edge on that side, the controller sends `Enter`, `PointerAbs` (the matching
spot on the peer display facing it) and `Confine{0xFFFFFFFF, the facing edge}`. The
`EdgeExit` that comes back says which display it left from, so the controller puts its
cursor at the matching spot just inside its own edge. Points map one to one, so displays of
different sizes line up by how big things look; where nothing is opposite, the nearest
display along the edge is used.

## Pairing

ALPN `kvm-pair/2`, one bi-directional stream: `Pair::Request{name, remote}` (`remote` from a
remote control), answered at once by `Pair::Challenge{nonce}` (32 random bytes) and, once
the user decided, `Pair::Reply{accepted, name}`. Only machines in pairing mode (KVM
Settings in use, Allow Pairing on Windows and Linux) ask their user; others reply
`Reply{accepted: false}` straight away, without a challenge. Both show a six-digit code:
BLAKE3 (derive-key context `"kvm pairing code v2"`) over the two ids, smaller first, and the
nonce; the first 8 bytes as u64 LE, mod 1 000 000. The asker's id is fixed by the
connection before the nonce is known, so no other machine can pick an id that shows the
same code. Askers also offer `kvm-pair/1`, the earlier protocol (its code came from the ids
alone): a machine that picks it has an older KVM, and pairing stops there. Names from the
network are shown without control characters or text direction overrides, at most 64
characters. A remote control is added to the computer's list of remote
controls instead of replacing its paired peer. The Mac's Settings and the Linux tray menu show a QR code with
`kvm://pair?id=<id>&name=<name>`, which the iOS app (or the Camera) opens to request pairing.
iOS has no mDNS (it needs a multicast entitlement), so remote controls reach computers by id
through iroh's DNS address lookup and relays, then hole-punch to a direct path.
