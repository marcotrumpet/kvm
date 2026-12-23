# A Linux desktop to test the app in, from any machine with Docker: Xorg on a dummy card
# (two monitors, RandR), a window manager, PulseAudio, FFmpeg. See run.sh.
FROM ubuntu:24.04
ENV DEBIAN_FRONTEND=noninteractive
RUN apt-get update && apt-get install -y --no-install-recommends \
    build-essential cmake pkg-config curl ca-certificates git \
    xserver-xorg-core xserver-xorg-video-dummy x11-utils x11-xserver-utils xinput xterm xclip xdotool \
    openbox dbus dbus-x11 pulseaudio pulseaudio-utils ffmpeg imagemagick procps python3 \
    libx11-6 fonts-dejavu-core fontconfig xauth
RUN curl -fsSL https://sh.rustup.rs | sh -s -- -y --profile minimal
RUN apt-get install -y --no-install-recommends zbar-tools
ENV PATH=/root/.cargo/bin:$PATH CARGO_TARGET_DIR=/target DISPLAY=:7
COPY xorg.conf desktop.sh /opt/
WORKDIR /src
ENTRYPOINT ["/opt/desktop.sh"]
