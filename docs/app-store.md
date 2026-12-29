# KVM for iPhone and iPad on the App Store

What to enter in App Store Connect, and what only the account's owner can do.

## Listing (draft)

- **Name** (30 characters, must be free on the store; "KVM" alone is probably taken): KVM Remote Control
- **Subtitle** (30): Your computer, from your iPad
- **Category**: Utilities (or Productivity)
- **Keywords** (100): remote desktop,screen,mac,linux,keyboard,mouse,trackpad,pencil,tablet,control,share
- **Privacy policy**: https://github.com/marcotrumpet/kvm/blob/main/docs/privacy.md
- **Support**: https://github.com/marcotrumpet/kvm/issues
- **App privacy**: Data Not Collected
- **Description**:

  See and control your own computer from your iPhone or iPad.

  Your screen becomes a trackpad and keyboard, or shows the computer's screen with its sound.
  On an iPad, Apple Pencil works on a Mac as a drawing tablet's pen, with pressure and tilt.

  Send photos, videos and files to the computer, and get files from it in the Files app.

  Pair by scanning a code on the computer. No account. Everything is encrypted between your
  devices, directly on your network when possible.

  You need the free KVM app on the computer: a Mac with macOS 13 or later, or a Linux PC with X11.
  Get it at https://github.com/marcotrumpet/kvm/releases/latest

## Notes for App Review (draft)

> KVM shows and controls the user's own computer: a generic mirror of its whole screen, paired in
> person. It doesn't offer, sell or list software. There is no account to sign in to.
>
> To test, you need a Mac with macOS 13 or later:
> 1. Download KVM-macos.zip from https://github.com/marcotrumpet/kvm/releases/latest, move KVM to
>    Applications and open it. Allow Accessibility, Input Monitoring and Screen Recording when asked.
> 2. In the menu bar, open KVM Settings and find the code under "iPhone and iPad".
> 3. On the iPhone or iPad, open KVM, tap +, Scan Pairing Code, and scan it.
> 4. Click Allow on the Mac, after checking that both show the same six digits.
> 5. Tap the Mac's name to control it.
>
> The attached video shows these steps on real devices.
> The microphone, camera (pairing code only), local network and Face ID (saved password) are used
> only for the features named in their prompts.

## Before sending it

- [ ] The Mac app is notarized. Without that, macOS warns the reviewer about it.
- [ ] A video of pairing and controlling, on real devices.
- [ ] Screenshots: iPhone 6.9" and iPad 13", showing a computer being controlled, with nothing private in them.
- [ ] Export compliance: KVM encrypts with standard algorithms (TLS 1.3, QUIC) of its own library, not iOS's. The owner answers this in App Store Connect; selling in France may need a declaration.
- [ ] TestFlight first, on both devices.
