# KVM

Share one mouse and keyboard between computers, peer to peer, on the same network or
over the internet. A menu bar app on macOS, a tray app on Windows and Linux (hardly
tested on real machines so far, see below), plus an iPhone and iPad app that controls a computer.

- **Switching**: a global shortcut, pushing the pointer past the side of the screen the other
  computer is on (from a Mac or Linux, any number of displays), or hovering over its screen in the viewer.
- **Several computers**: a Mac or a Linux or Windows computer can be paired with more than one. Each gets its own shortcut
  (or none) and its own side, so one can be switched to with a shortcut and another from
  its screen viewer. The others need nothing new: each just has this one as its other computer.
- **Direct connections** via [iroh](https://github.com/n0-computer/iroh) (QUIC, hole punching,
  relay fallback). No account or server of its own; local discovery by mDNS.
- **Input**: relative mouse, keys as USB HID usages, media and Mac system keys, mouse wheel
  notches; nothing stays stuck if the connection drops (heartbeat failsafe).
- **Clipboard**: text, rich text, images, and files copied in Finder (pasted on demand).
- **File sharing**: drop on the menu bar icon or the viewer; permissions, links and app bundles survive.
- **Screen viewer**: hardware HEVC or H.264, adaptive bitrate and quality, the host's sound,
  multiple displays, full screen, view only (just watch). The host can re-lay out its desktop to the viewer's
  size or shape, or add the viewer as an extra screen (iPad, like Sidecar), and draw
  everything bigger or smaller while viewed (easier to tap from an iPad). A Mac whose
  graphics can't keep up can draw at standard resolution while viewed (Settings > This Mac's
  Screen): a quarter of the pixels, same layout.
- **Microphone**: the controlling computer's, iPhone's or iPad's microphone becomes "KVM
  Microphone" on the controlled Mac, for calls there (a small Core Audio driver).
- **Lock and wake**: locking either Mac locks both; switching to a sleeping computer wakes it
  (Wake-on-LAN, same network).
- **After a restart**: with "Control this Mac at the login window" on (Settings, needs the admin
  password once), a paired computer can see a Mac's login window and type the password, before
  KVM itself opens there. With FileVault on, the disk is unlocked first: turn on Remote Login on
  that Mac, then use "Unlock … After Restart" in the other Mac's KVM menu (SSH, macOS 26 or
  later, same network or a VPN).
- **In use from elsewhere**: a panel on the Mac while it is controlled or viewed, with a
  Take Back button.
- **Wi-Fi**: optionally pauses AWDL (AirDrop's radio hopping) while connected, which removes
  80–100 ms lag spikes. The menu can allow AirDrop for 10 minutes.

## Layout

| Path | What |
|---|---|
| `core/` | Rust: protocol, sessions, discovery and pairing, video transport and rate control, files. `kvm-cli` test tool. |
| `ffi/` | C ABI over the core (`ffi/include/kvm.h`) for the platform apps. |
| `awdl-helper/` | Small root daemon that keeps `awdl0` down while the app asks. |
| `macos/` | Swift menu bar app: capture, injection, UI, screen capture and display. |
| `macos/Microphone/` | "KVM Microphone" Core Audio driver (C): a hidden output device looped into an input for call apps. |
| `ios/` | iPhone/iPad remote control (Xcode project); shares `Core.swift` and `VideoFrames.swift` with `macos/`. |
| `desktop/app/` | Windows and Linux tray app in Rust, straight on the core: pairing, control, clipboard. |
| `desktop/platform/` | Its OS layer (Windows: hooks, SendInput, WinSparkle; Linux: X11 grabs, XTest, StatusNotifierItem tray), kept free of the core so `cargo check -p kvm-platform --no-default-features --target x86_64-pc-windows-msvc` (or `x86_64-unknown-linux-gnu`) works anywhere (the default features build C libraries: OpenH264, libopus). |
| `desktop/windows/`, `desktop/linux/` | Inno Setup installer script; Linux install script and desktop entry. |
| `vendor/` | `netdev` and `netwatch` patched to build for iOS (see the root `Cargo.toml`). |
| `docs/protocol.md` | Wire protocol. |

## Networks and firewalls

Connections are direct whenever possible: on the same network (found by mDNS), or across the
internet by UDP hole punching. Where UDP is blocked or hole punching fails, traffic goes
through iroh's relays over HTTPS on port 443, like web browsing, so it gets through most
office, hotel and public Wi-Fi networks (slower; the menu shows when it's relayed).

- **Web proxy**: used automatically when the system has one (System Settings > Network >
  Details > Proxies on the Mac, the Wi-Fi settings on iPhone and iPad), or `HTTPS_PROXY`.
- **mDNS blocked** (guest and office networks): machines don't show up automatically, but
  pairing by ID ("Pair over the internet" in KVM Settings) works, and once paired the
  computers find each other by ID wherever they are.
- **macOS firewall**: allow KVM if asked (System Settings > Network > Firewall).
- Networks that only allow approved services block it by design: ask whoever runs them.

## Build (macOS)

Needs Rust (`rustup`) and Xcode.

```sh
macos/build.sh        # universal KVM.app and zip in dist/
cargo test            # core tests
```

`build.sh` signs with a local self-signed certificate named "KVM Local Signing" if one is in
your keychain (so macOS keeps the Accessibility / Input Monitoring grants across builds), and
ad-hoc otherwise.

The app needs Accessibility and Input Monitoring, plus Screen Recording to share its screen.

## iPhone and iPad

A remote control for a Mac: its screen, the touch screen as a trackpad (or direct touch on the
picture), the on-screen keyboard (typed text arrives right whatever the Mac's layout, plus a
bar with esc, tab, arrows and sticky ⌃⌥⌘⇧, and common shortcuts while ⌘ is on; on an iPhone
the controls make way while typing and the picture zooms in on the pointer; it comes up by
itself when a text field on the Mac is clicked, and goes away when the focus leaves it; on
Linux it goes by the pointer over what was clicked, so text that can only be selected opens it
too), and on iPad a hardware keyboard and a mouse or
trackpad (pointer locked). The eye button (or Settings > View only) just watches: the Mac
isn't controlled until it's turned off. It is paired next to the Mac's other computer, not
instead of it.

Files go both ways while connected. The folder button sends photos, videos (the originals) and
files, which arrive where the computer keeps received files. From the computer: Send Files in
the menu bar or tray menu, or, on a Mac with no other computer connected, drop them on the menu
bar icon. They land in the Files app, in KVM's folder, and in the folder button's list, to open
or share. Leaving the app gives a transfer about half a minute more, as long as iOS allows.
Both sides need a version after 0.28.

```sh
rustup target add aarch64-apple-ios aarch64-apple-ios-sim   # once
open ios/KVM.xcodeproj                                      # then Run; a build phase builds the Rust core
```

Pair: on the Mac open KVM Settings and scan the code under "iPhone and iPad" with the Camera
or the app's + button, then allow it on the Mac.

Gestures (trackpad mode): drag moves the pointer, tap clicks, two-finger tap right-clicks,
two-finger drag scrolls, touch and hold then drag drags. Touch mode: tap clicks where you
tap, drag drags from there, touch and hold right-clicks. Both: pinch zooms and two fingers
turning rotate (real trackpad gestures on the Mac, also from an iPad trackpad); three fingers
swiping up show Mission Control, down App Exposé, left and right switch Spaces. With several
displays, pushing the pointer past the left or right edge of the one shown switches to the
next. An iPad trackpad or mouse moves the Mac's pointer directly (raw deltas when iPadOS
locks the pointer to the app, otherwise the iPad pointer points at the picture).

Apple Pencil on the Mac's screen is a drawing tablet's pen: apps get its pressure and tilt (and
its rotation, from an Apple Pencil Pro), all the points it reads between two frames, and the
pointer before it touches on iPads that sense that. It draws right where it touches, in
trackpad mode too, and the palm can rest on the screen. The newest bit of the stroke shows in
grey at once, until the Mac's own comes with the picture (Settings > Show the stroke right
away). While it draws, and for ten seconds after, Auto quality gives up sharpness before frames.
Double-tapping it switches between pen
and eraser (unless double taps are off in the iPad's Settings); how hard to press for a full
stroke is in the app's Settings; ⇧ on the key bar holds for the next line. On Windows and Linux,
and on Macs with an older KVM, it clicks and drags.

## Windows and Linux

> **Little tested on real machines.** The Windows app has never been run by a person: it
> builds, and its tests pass, on GitHub's machines (CI). The Linux app runs on one PC
> (Ubuntu 26.04, Xfce on Xorg, Intel graphics, no monitor): pairing and control from a
> Mac, the shared screen, fitting it, text size and an extra screen, and the tray icon
> work there. The rest is only tested in a test desktop (`desktop/linux/test/run.sh`: Xorg
> on a dummy graphics card, in Docker), where typing, clicking, edges, the clipboard,
> sound, updates and the screen are read back, and with the iPhone app in the simulator.
> Not tried yet: encoding on a graphics card, sound on a real PC, desktops' own locking
> and shortcuts, turning the display on, Wake-on-LAN. Reports and logs (Show Log, in the tray
> menu on Windows and in Settings > General on Linux) are welcome.

On Linux the tray menu holds what is used every day (control and view a computer, send files,
stop sharing) and **Settings…** opens a window with the rest: pairing, shortcuts, where the
screens are, sharing, the screen viewer. On Windows everything is in the tray menu.

A tray app that pairs with a Mac as its other computer: share mouse and keyboard both ways
(Ctrl+Alt+K switches, like the Mac's shortcut), and the clipboard: text, and files copied in
Finder or Explorer (sent ahead up to 500 MB, or the limit set under Send Copied Files,
then pasted like local ones). The Mac's Command
keys act as Ctrl on Windows (and Ctrl as Command the other way), so shortcuts stay under
the same fingers, unless that is turned off. The iPhone and iPad app can control it too
(mouse, keyboard, typed text). On Linux: turn on pairing in
Settings > iPhone and iPad and scan the code with the Camera. On Windows: Allow Pairing in the
tray menu, then in the app tap + > Enter Computer ID with the ID from Pair Over the Internet >
Copy This Computer's ID. Paired ones are listed (and removed) under iPhone and iPad. Files: Send Files in the tray
menu (or from the Mac's menu bar icon to this computer); they arrive in Downloads, or on
Linux in the folder chosen in Settings > Sharing. Locking
either computer locks both, unless that is turned off. The Mac's screen viewer and
the iPhone/iPad app can show the Windows screen (DXGI capture, Media Foundation H.264 on the
GPU's encoder when there is one, else in software; `KVM_SOFTWARE_ENCODER=1` forces software; every
display; Stop Sharing This Screen in the tray), and Windows can show the Mac's screen (View
… Screen in the tray; click the picture to control the Mac there, unless View Only is on). The
Linux screen can be shared too (see below), and Linux can show the
Mac's screen the same way when FFmpeg is installed (see below). Send Microphone While
Controlling makes this computer's microphone the Mac's "KVM Microphone" while
you control the Mac (Opus; needs the Mac app's microphone driver, Settings > Microphone,
and a Mac app from this version on; on Linux, PulseAudio or PipeWire). The other way, on
Linux, the controlling Mac's or iPhone's microphone becomes "KVM Microphone" here, a source
call apps can choose (made with `pactl` at startup, decoded with FFmpeg; not on Windows,
which would need an audio driver).

To pair: open KVM Settings on the Mac, then choose the Mac under Pair With in the tray menu
(Windows) or in Settings > Computers (Linux), or allow pairing here and pair from the Mac, and
check the code.
On a Mac that already has another computer paired, the new one is added next to it (or,
if you choose, instead of it).

Where mDNS is blocked (guest and office networks), pair by ID instead: Pair Over the
Internet > Copy This Computer's ID, or copy the Mac's ID (KVM Settings > Pair over the
internet) and choose Pair With the ID on the Clipboard (on Linux, both are in Settings >
Computers). Behind a web proxy, the system's
proxy setting is used (Windows' Internet Settings; GNOME's on Linux, or `HTTPS_PROXY`). If
Windows Firewall asks, allow KVM on private networks.

Windows: the installer (per user, no admin) and updates (WinSparkle, from the same GitHub
releases and key as the Mac app) come from the release workflow.

Linux: X11 sessions only for now (Wayland has no global input capture or injection without
libei and portals). Unpack `KVM-linux-x86_64.tar.gz` and run `./install.sh` (installs to
`~/.local/bin`, adds a menu entry and starts it at sign-in). The tray needs a
StatusNotifierItem host (KDE, Xfce, GNOME with the AppIndicator extension); dialogs use
zenity or kdialog.

It updates itself, from the same releases and signing key as the Mac app: once a day it looks
for a new version, checks its signature, and restarts as that when nobody has been using the
computer for half a minute. A version that doesn't start is undone and the one before put
back. Install updates automatically (Settings > General) turns this into a question; Check for
Updates… installs right away. Versions up to 0.24.5 can't: install the next one by hand. It
needs `curl` and `tar`; only the program is replaced, not the menu entry.

Controlled from a Mac, iPhone or iPad, Linux does what a Mac does:

- **Input**: text typed as-is whatever the keyboard layout (accents, emoji), clicks on any
  monitor, moving across the side of the screen, pinch to zoom (as Ctrl+wheel; rotating has
  no equivalent), Ctrl+←/→ and three-finger swipes switch workspaces, Mission Control,
  Launchpad and Spotlight open the desktop's own overview, apps or search.
- **Screen**: with sound, the pointer drawn by the Mac's viewer, and "Fit" and text size
  settings, which change the monitor's layout while viewed and put it back afterwards (also
  after a crash, at the next start). An extra screen needs a spare video output that the
  graphics driver lets be switched on; many don't, and the main monitor is fitted instead.
- **Clipboard**: text, formatted text, pictures and files (copied files only between computers).
  Passwords copied from KeePassXC and others that mark them stay on the computer.
- **In use**: a panel at the top right says who is controlling or viewing, with Take Back.
- **Waking**: the display turns on when controlled or viewed. For waking the whole computer,
  turn on Wake-on-LAN in its BIOS and on its network card (`sudo ethtool -s <card> wol g`);
  it needs a cable, as a rule.

Controlling other computers, Linux does what a Mac does too (tested between two test desktops;
on the real PC the viewer and the shortcut, not yet a real mouse or touchpad):

- **Several computers**: in Settings > Computers each has its shortcut (any with Ctrl, Alt or
  Super, or a function key: press it there), and the pointer moves across to the ones dragged to
  a side of this desktop.
- **Mouse**: raw motion and smooth scrolling, through XInput2.
- **Viewer**: View Its Screen shows it with its sound, and its pointer drawn here, without
  waiting for the network. Click the picture to control it there (or just move into it, if
  Settings > Screen Viewer says so), and push the pointer out of the picture, or
  use the shortcut, to come back. F11 is full screen; files dropped on the window are sent.
  Quality, that desktop resized to the window, its text size, HEVC (decoded on the processor,
  so off at first) and sound are in Settings > Screen Viewer too; which of its displays is
  under its name in the tray menu.
- **Waking**: switching to a computer that is asleep wakes it, on the same network, once it has
  been connected.

The Settings window is a process of its own, so nothing that goes wrong in it touches the
connection. It is made with [egui](https://github.com/emilk/egui) and drawn in software: it needs
no graphics driver, and nothing installed. Screen readers can't read it yet.

The picture is encoded on the graphics card through the system's FFmpeg (NVENC on NVIDIA,
VA-API on Intel and AMD), else on the processor with FFmpeg's x264, else with Cisco's
OpenH264, several times slower. The log says which; `KVM_ENCODER=nvenc`, `vaapi`, `x264` or
`openh264` picks one. So install FFmpeg (`sudo apt install ffmpeg`), and for VA-API your
card's driver.

OpenH264 is compiled from source into the app (the `h264` feature). H.264 is covered by patents, and Cisco pays the
royalties only for its own prebuilt OpenH264 binaries, not for builds from source: keep that
in mind before distributing it. Loading Cisco's binary at runtime instead is a possible
change.

Viewing the Mac's screen on Linux decodes with the system's FFmpeg (libavcodec 58 to 62,
loaded at runtime; e.g. `sudo apt install libavcodec60` or your distro's ffmpeg package);
without it the View item isn't in the tray menu. Not OpenH264: its decoder silently shows
wrong pictures for the Mac's stream, whose low-latency mode uses long-term reference frames.

Locally: `cargo run -p kvm-desktop`. `desktop/linux/package.sh` builds the x86_64 Linux package
into `dist/` from any machine with Docker, and `desktop/linux/test/run.sh` runs the tests that
need a desktop (`desktop/linux/test/run.sh desktop/linux/test/e2e.sh`: the app itself, driven
by `kvm-cli`; `control.sh`: the app controlling two of them; `viewer.sh`: two apps, one viewing
the other; `settings.sh`: the Settings window, with the mouse and keyboard).

## Testing without the app

```sh
cargo build --release
target/release/kvm-cli id
target/release/kvm-cli run --peer <other id> --synthetic 5 --bench 10
target/release/kvm-cli host            # stand-in computer for the iOS app: accepts pairing, prints input
cargo test -p kvm-core --test remote -- --ignored   # remote-control link (needs the network)
```
