# Builds the Linux app for x86_64 PCs, from any machine with Docker (see package.sh). An old
# Ubuntu, so it runs on any system since 2022 (glibc 2.35).
FROM ubuntu:22.04
ENV DEBIAN_FRONTEND=noninteractive
RUN apt-get update && apt-get install -y --no-install-recommends \
    build-essential g++-x86-64-linux-gnu cmake nasm pkg-config curl ca-certificates git
RUN curl -fsSL https://sh.rustup.rs | sh -s -- -y --profile minimal --target x86_64-unknown-linux-gnu
ENV PATH=/root/.cargo/bin:$PATH CARGO_TARGET_DIR=/target \
    CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_LINKER=x86_64-linux-gnu-gcc \
    CC_x86_64_unknown_linux_gnu=x86_64-linux-gnu-gcc CXX_x86_64_unknown_linux_gnu=x86_64-linux-gnu-g++ \
    AR_x86_64_unknown_linux_gnu=x86_64-linux-gnu-ar
WORKDIR /src
