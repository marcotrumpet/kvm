# KVM privacy policy

Last updated: 29 December 2026. It covers the KVM apps for iPhone, iPad, Mac, Linux and Windows.

**KVM has no account, no ads, no analytics and no tracking. Its developer receives none of your data.**

## What passes between your devices

The screen, sound, keys, pointer, clipboard, files and, if you turn it on, the microphone go only
between the devices you paired, encrypted from one to the other. Nothing is recorded by KVM.

## Servers on the way

Devices find each other, and connect when they can't do so directly, through servers run by
number 0 (n0), who make [iroh](https://www.iroh.computer), the networking library KVM uses. These
servers see your devices' network addresses and KVM identifiers (random keys, not your name), and
how much data passes. They can't read it, as it is encrypted between your devices. n0 is
responsible for what its servers keep.

Mac, Linux and Windows copies look for updates on GitHub, which sees the request's network address.

## What stays on your device

- The list of paired computers, your settings, this device's identity key and a technical log.
- On iPhone and iPad, a computer's login password if you choose to save it: in the Keychain,
  behind Face ID or Touch ID. It is sent only to that computer, as typed keys, when you ask.

- Files received from a paired device, until you delete them.

On iPhone and iPad, KVM sees only the photos and files you pick to send, not your library.

## Permissions

- **Camera**: only to read the pairing code. No picture is kept or sent.
- **Microphone**: only while you control a computer with "Send my microphone" on.
- **Local network**: to connect directly to your computers.
- **Face ID**: checked by iOS; KVM never sees your face data.

You can withdraw any of these in the system's settings.

## Deleting your data

Remove a computer from the list to forget it. Deleting the app removes its settings and log.
Passwords saved in the Keychain may outlast the app: remove them in KVM before deleting it.

## Questions

Open an issue at <https://github.com/marcotrumpet/kvm/issues> (it is public: leave out personal
details).
