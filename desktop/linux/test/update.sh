#!/bin/bash
# The app updating itself from a feed of our own, signed with a key of our own.
#   desktop/linux/test/run.sh desktop/linux/test/update.sh [good bad hang forged old off]
# KVM_UPDATES: a folder for the builds, to make them once (`build`) and run the cases apart.
set -u
builds=${KVM_UPDATES:-/tmp/updates}
cases=("$@")
[ $# -gt 0 ] || cases=(build good bad hang forged old off)
failed=0
check() { if eval "$2"; then echo "ok    $1"; else echo "FAIL  $1"; failed=1; fi; }

if [ "${cases[0]}" = build ]; then
    cases=("${cases[@]:1}")
    mkdir -p "$builds"
    openssl genpkey -algorithm ed25519 -out "$builds/key.pem"
    export KVM_UPDATE_FEED=http://127.0.0.1:8099/feed.xml
    KVM_UPDATE_KEY=$(openssl pkey -in "$builds/key.pem" -pubout -outform DER | tail -c 32 | base64)
    export KVM_UPDATE_KEY
    for v in 9.0.0 9.1.0; do
        (cd /src && KVM_VERSION=$v cargo build -q -p kvm-core -p kvm-desktop --bins) || exit 1
        strip -o "$builds/kvm-$v" /target/debug/kvm
    done
    strip -o "$builds/kvm-cli" /target/debug/kvm-cli
fi

# Offers <file> as version $2 (signed, unless $3 says otherwise).
offer() {
    mkdir -p www/kvm && cp "$1" www/kvm/kvm && chmod +x www/kvm/kvm
    tar -czf www/kvm.tar.gz -C www kvm
    signature=$(openssl pkeyutl -sign -rawin -inkey "$builds/key.pem" -in www/kvm.tar.gz | base64 -w0)
    [ -z "${3:-}" ] || printf x >> www/kvm.tar.gz
    echo "<item><sparkle:version>$2</sparkle:version><enclosure url=\"http://127.0.0.1:8099/kvm.tar.gz\" sparkle:edSignature=\"$signature\"/></item>" > www/feed.xml
}
# A program for this computer that claims to be version $2.
pretend() { cp "$1" fake; printf 'KVM-APP-VERSION=%s;' "$2" >> fake; }
log() { grep -v swarm config/kvm/kvm.log; }
soon() { for _ in $(seq "$1"); do eval "$2" && return; sleep 1; done; false; }
is() { cmp -s bin/kvm "$builds/kvm-$1"; }
running() { [ "$(pgrep -xc kvm)" = 1 ] && [ "$(readlink "/proc/$(pgrep -x kvm)/exe")" = "$PWD/bin/kvm" ]; }
clean() { [ "$(ls -A bin)" = "${1:-kvm}" ]; }

for case in "${cases[@]}"; do
    dir=$(mktemp -d) && cd "$dir" || exit 1
    mkdir -p bin www config/kvm
    export XDG_CONFIG_HOME=$dir/config
    cp "$builds/kvm-9.0.0" bin/kvm
    python3 -m http.server 8099 --bind 127.0.0.1 -d www >requests 2>&1 & server=$!
    # Listening before the app looks for updates: it looks once, then an hour later.
    soon 20 "(: </dev/tcp/127.0.0.1/8099) 2>/dev/null" || { echo "FAIL  the feed's server doesn't start"; exit 1; }
    case $case in
    good)
        offer "$builds/kvm-9.1.0" 9.1.0
        "$builds/kvm-cli" --state viewer --name Viewer id > ids; viewer=$(tail -1 ids)
        "$builds/kvm-cli" --state config/kvm id > ids; host=$(tail -1 ids)
        echo "{\"peer_id\": \"$viewer\", \"peer_name\": \"Viewer\", \"lock_together\": false}" > config/kvm/config.json
        bin/kvm & pid=$!
        timeout -s INT 50 "$builds/kvm-cli" --state viewer --name Viewer run --peer "$host" --do "enter; wait 48000" >/dev/null 2>&1
        check "waits while someone controls this computer" 'is 9.0.0 && log | grep -q "9.1.0 is ready"'
        check "then installs the new version" 'soon 45 "is 9.1.0"'
        check "which runs in its place" 'soon 20 "log | grep -q \"KVM 9.1.0 started\"" && running && [ "$(pgrep -x kvm)" = $pid ]'
        check "and stays" 'soon 25 "log | grep -q \"updated to 9.1.0\"" && sleep 1 && is 9.1.0 && running && clean'
        ;;
    bad)
        pretend /bin/true 9.2.0; offer fake 9.2.0
        bin/kvm &
        check "a version that ends at once is undone" 'soon 60 "log | grep -q \"putting the previous one back\"" && sleep 3 && is 9.0.0 && running'
        check "and not tried again" 'soon 10 "log | grep -q \"not trying it again\"" && clean ".kvm.failed-update
kvm"'
        ;;
    hang)
        pretend /usr/bin/yes 9.2.0; offer fake 9.2.0
        bin/kvm &
        check "a version that hangs is undone" 'soon 160 "log | grep -q \"putting the previous one back\"" && sleep 3 && is 9.0.0 && running'
        ;;
    forged)
        offer "$builds/kvm-9.1.0" 9.1.0 changed
        bin/kvm &
        check "a changed archive is refused" 'soon 20 "log | grep -q \"signed by\"" && sleep 35 && is 9.0.0 && running && clean'
        ;;
    old)
        offer "$builds/kvm-9.0.0" 9.3.0
        bin/kvm &
        check "an old version passed off as new is refused" 'soon 20 "log | grep -q \"version 9.3.0\$\"" && sleep 35 && is 9.0.0 && running && clean'
        ;;
    off)
        echo '{"auto_update": false}' > config/kvm/config.json
        offer "$builds/kvm-9.1.0" 9.1.0
        mkdir answers; printf '#!/bin/sh\necho "$@" >> %s/asked\nexit 1\n' "$dir" > answers/zenity; chmod +x answers/zenity
        PATH=$dir/answers:$PATH bin/kvm &
        check "asks when it isn't automatic, and takes no for an answer" 'soon 20 "grep -q \"9.1.0 is available\" asked" && sleep 35 && is 9.0.0 && running && clean'
        ;;
    esac
    [ $failed = 0 ] || { log | tail -20; ls -la bin; }
    pkill -x kvm; kill $server; sleep 1
done
exit $failed
