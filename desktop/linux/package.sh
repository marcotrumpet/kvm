#!/bin/sh
# Makes dist/KVM-linux-x86_64.tar.gz for trying on a PC, without a release.
# KVM_VERSION: another version than macos/build.sh's (a lower one updates itself to the release).
set -eu
cd "$(dirname "$0")/../.."
version=${KVM_VERSION:-$(sed -n 's/^VERSION="${VERSION:-\(.*\)}"$/\1/p' macos/build.sh)}
docker build -q -t kvm-linux-package -f desktop/linux/package.Dockerfile desktop/linux >/dev/null
mkdir -p dist
docker run --rm --init -v "$PWD:/src:ro" -v "$PWD/dist:/dist" -v kvm-package-target:/target -v kvm-cargo:/root/.cargo/registry \
    -e KVM_VERSION="$version" kvm-linux-package sh -euc '
        cargo build --release --target x86_64-unknown-linux-gnu -p kvm-desktop -p kvm-core --bins
        built=/target/x86_64-unknown-linux-gnu/release
        rm -rf /tmp/kvm && mkdir -p /tmp/kvm /dist/x86_64
        cp $built/kvm desktop/linux/kvm.desktop desktop/linux/install.sh /tmp/kvm/
        tar -czf /dist/KVM-linux-x86_64.tar.gz -C /tmp kvm
        cp $built/kvm $built/kvm-cli /dist/x86_64/' # for test/e2e.sh
echo "dist/KVM-linux-x86_64.tar.gz ($version)"
