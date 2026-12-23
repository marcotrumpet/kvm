#!/bin/sh
# Runs a command in the test desktop (default: every Linux test). Cargo's caches are kept in
# Docker volumes.  desktop/linux/test/run.sh cargo test -p kvm-platform
set -eu
cd "$(dirname "$0")/../../.."
docker build -q -t kvm-linux-test desktop/linux/test >/dev/null
[ $# -gt 0 ] || set -- cargo test -p kvm-platform -p kvm-desktop
exec docker run --rm --init -v "$PWD:/src:ro" -v kvm-target:/target -v kvm-cargo:/root/.cargo/registry \
    -e KVM_X11_TESTS=1 -e KVM_REQUIRE_FFMPEG=1 ${KVM_DOCKER_ARGS:-} kvm-linux-test "$@"
