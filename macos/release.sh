#!/bin/bash
# Publishes a KVM release that installed copies update to (Sparkle): builds with build.sh,
# signs the zip with the update key (see below), writes appcast.xml and creates
# the GitHub release v<VERSION> with both. Bump VERSION in build.sh and commit first.
#   macos/release.sh ["notes, one item per line"]    (default: commit subjects since the last release)
# Normally run by .github/workflows/release.yml, with the key from the SPARKLE_PRIVATE_KEY
# secret; run here, it uses the key in the login keychain. PUBLISH=0: build and sign only.
# With dist/KVM-windows-setup.exe or dist/KVM-linux-x86_64.tar.gz present, they are signed
# and released too, each with its own feed. ADD_ONLY=1: no Mac build; sign those and add
# them to the existing release v<VERSION>, with its notes (the workflow publishes the Mac
# app as soon as it is built, and the Windows and Linux apps once they are).
# LINUX_ONLY=1: a new release with just dist/KVM-linux-x86_64.tar.gz (desktop/linux/package.sh);
# the other apps stay at the version they have.
set -euo pipefail
trap 'echo "error: $(basename "$0") line $LINENO: $BASH_COMMAND" >&2' ERR
[ "${TRACE:-0}" = 1 ] && set -x # TRACE=1: print each command

cd "$(dirname "$0")"
ROOT="$(cd .. && pwd)"
DIST="$ROOT/dist"
REPO="marcotrumpet/kvm"
VERSION="$(sed -n 's/^VERSION="\${VERSION:-\(.*\)}"$/\1/p' build.sh)"
TAG="v$VERSION"
SPARKLE_VERSION="2.10.1" # as in Package.swift
SPARKLE_SHA256="1a856d2a9edb8e628de88121d7be04cf0e2167f8641650b78fca00b14244cf27"
SPARKLE_DIR="$ROOT/target/sparkle"

[ -n "$VERSION" ] || { echo "error: no VERSION in build.sh"; exit 1; }
ADD_ONLY="${ADD_ONLY:-0}"
LINUX_ONLY="${LINUX_ONLY:-0}"
if [ "$LINUX_ONLY" = 1 ]; then
    [ "$ADD_ONLY" != 1 ] || { echo "error: LINUX_ONLY makes a release, ADD_ONLY adds to one"; exit 1; }
    # (grep reads it all: with -q, strings would end with an error.)
    tar -xzOf "$DIST/KVM-linux-x86_64.tar.gz" kvm/kvm | strings | grep -F "KVM-APP-VERSION=$VERSION;" >/dev/null \
        || { echo "error: dist/KVM-linux-x86_64.tar.gz isn't $VERSION: run desktop/linux/package.sh"; exit 1; }
fi
git -C "$ROOT" diff --quiet HEAD || { echo "error: commit your changes first (the release is built from HEAD)"; exit 1; }
if [ "$ADD_ONLY" = 1 ]; then
    if [ "${PUBLISH:-1}" = 1 ] && ! gh release view "$TAG" --repo "$REPO" >/dev/null 2>&1; then
        echo "error: $TAG isn't released yet, so there's nothing to add to"
        exit 1
    fi
elif [ "${PUBLISH:-1}" = 1 ] && gh release view "$TAG" --repo "$REPO" >/dev/null 2>&1; then
    echo "error: $TAG is already released; bump VERSION in build.sh"
    exit 1
fi

if [ ! -x "$SPARKLE_DIR/bin/sign_update" ]; then
    echo "==> Sparkle tools"
    mkdir -p "$SPARKLE_DIR"
    curl -sL -o "$SPARKLE_DIR/Sparkle.tar.xz" \
        "https://github.com/sparkle-project/Sparkle/releases/download/$SPARKLE_VERSION/Sparkle-$SPARKLE_VERSION.tar.xz"
    echo "$SPARKLE_SHA256  $SPARKLE_DIR/Sparkle.tar.xz" | shasum -a 256 -c -
    tar -xJf "$SPARKLE_DIR/Sparkle.tar.xz" -C "$SPARKLE_DIR"
fi

NOTES="${1:-}"
if [ "$ADD_ONLY" = 1 ] && [ "${PUBLISH:-1}" = 1 ]; then
    NOTES="$(gh release view "$TAG" --repo "$REPO" --json body -q .body)" # the same in every feed
elif [ -z "$NOTES" ]; then
    PREVIOUS="$(gh release view --repo "$REPO" --json tagName -q .tagName 2>/dev/null || true)"
    if [ -n "$PREVIOUS" ] && git -C "$ROOT" rev-parse -q --verify "refs/tags/$PREVIOUS" >/dev/null; then
        NOTES="$(git -C "$ROOT" log --format='%s' "$PREVIOUS..HEAD")"
    else
        NOTES="$(git -C "$ROOT" log -1 --format='%s')"
    fi
fi

[ "$ADD_ONLY" = 1 ] || [ "$LINUX_ONLY" = 1 ] || VERSION="$VERSION" ALLOW_UNNOTARIZED=1 ./build.sh

echo "==> Appcast"
# Prints: sparkle:edSignature="..." length="..."
sign() {
    { set +x; } 2>/dev/null # never trace the key
    if [ -n "${SPARKLE_PRIVATE_KEY:-}" ]; then
        printf '%s' "$SPARKLE_PRIVATE_KEY" | "$SPARKLE_DIR/bin/sign_update" --ed-key-file - "$1"
    else
        "$SPARKLE_DIR/bin/sign_update" "$1"
    fi
    [ "${TRACE:-0}" = 1 ] && set -x
    return 0
}
# feed <file> <title> <archive> [enclosure attributes] [item elements]: a one-item appcast
# for <archive>, published next to it.
feed() {
    TITLE="$2" VERSION="$VERSION" NOTES="$NOTES" SIGNATURE="$(sign "$DIST/$3")" ATTRS="${4:-}" EXTRA="${5:-}" \
    URL="https://github.com/$REPO/releases/download/$TAG/$3" python3 - > "$DIST/$1" <<'FEED'
import email.utils, html, os
items = "".join(f"<li>{html.escape(l.lstrip('- '))}</li>" for l in os.environ["NOTES"].splitlines() if l.strip())
v = os.environ["VERSION"]
print(f"""<?xml version="1.0" encoding="utf-8"?>
<rss version="2.0" xmlns:sparkle="http://www.andymatuschak.org/xml-namespaces/sparkle">
  <channel>
    <title>{os.environ['TITLE']}</title>
    <item>
      <title>KVM {v}</title>
      <pubDate>{email.utils.formatdate()}</pubDate>
      <sparkle:version>{v}</sparkle:version>
      <sparkle:shortVersionString>{v}</sparkle:shortVersionString>{os.environ['EXTRA']}
      <description><![CDATA[<ul>{items}</ul>]]></description>
      <enclosure url="{os.environ['URL']}" {os.environ['ATTRS']} type="application/octet-stream" {os.environ['SIGNATURE']}/>
    </item>
  </channel>
</rss>""")
FEED
    ASSETS+=("$DIST/$3" "$DIST/$1")
}

ASSETS=()
if [ "$ADD_ONLY" != 1 ] && [ "$LINUX_ONLY" != 1 ]; then
    feed appcast.xml "KVM" KVM-macos.zip "" $'\n      <sparkle:minimumSystemVersion>13.0</sparkle:minimumSystemVersion>'
fi
if [ -f "$DIST/KVM-windows-setup.exe" ] && [ "$LINUX_ONLY" != 1 ]; then
    feed appcast-windows.xml "KVM for Windows" KVM-windows-setup.exe \
        'sparkle:os="windows" sparkle:installerArguments="/SILENT /SP- /NOCANCEL"'
fi
if [ -f "$DIST/KVM-linux-x86_64.tar.gz" ]; then
    feed appcast-linux.xml "KVM for Linux" KVM-linux-x86_64.tar.gz 'sparkle:os="linux"'
fi

if [ "$ADD_ONLY" = 1 ] && [ ! -f "$DIST/KVM-windows-setup.exe" ] && [ ! -f "$DIST/KVM-linux-x86_64.tar.gz" ]; then
    echo "error: ADD_ONLY=1 but no Windows or Linux build in dist/"
    exit 1
fi

if [ "${PUBLISH:-1}" != 1 ]; then
    echo "==> Not publishing (PUBLISH=0): ${ASSETS[*]}"
    exit 0
fi

# Windows and Linux copies look for their feed in the latest release: until this one has their
# build (or if it never does), it carries the feed of the release before, which points there.
if [ "$ADD_ONLY" != 1 ]; then
    BEFORE="$(gh release view --repo "$REPO" --json tagName -q .tagName 2>/dev/null || true)"
    CARRIED="$(mktemp -d)"
    for f in appcast-windows.xml:KVM-windows-setup.exe appcast-linux.xml:KVM-linux-x86_64.tar.gz; do
        if [ -n "$BEFORE" ] && [ ! -f "$DIST/${f#*:}" ] \
            && gh release download "$BEFORE" --repo "$REPO" --pattern "${f%%:*}" --dir "$CARRIED" 2>/dev/null; then
            ASSETS+=("$CARRIED/${f%%:*}")
        fi
    done
    if [ "$LINUX_ONLY" = 1 ]; then # and so do Macs (without it, stop)
        gh release download "$BEFORE" --repo "$REPO" --pattern appcast.xml --dir "$CARRIED"
        ASSETS+=("$CARRIED/appcast.xml")
    fi
fi

if [ "$ADD_ONLY" = 1 ]; then
    echo "==> Adding to GitHub release $TAG"
    gh release upload "$TAG" "${ASSETS[@]}" --repo "$REPO" --clobber # over the feeds carried along
    echo "==> Added to $TAG: ${ASSETS[*]##*/}"
    exit 0
fi

echo "==> GitHub release $TAG"
gh release create "$TAG" "${ASSETS[@]}" --repo "$REPO" \
    --target "$(git -C "$ROOT" rev-parse HEAD)" --title "KVM $VERSION" --notes "$NOTES"
echo "==> Released $TAG; installed copies find it within a day, or with Check for Updates…"
