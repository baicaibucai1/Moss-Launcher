#!/bin/bash
# Run as root only on a disposable Linux development host. No network or SSH.
# All test state and one-time test keys die with the private mount namespace.
set -euo pipefail
[[ $EUID == 0 && $# == 1 && $1 == /* && -x $1 ]] || {
    echo 'usage: sudo bash test-auth.sh /absolute/path/to/static/mossctl' >&2
    exit 1
}
example=$(dirname "$(realpath "$0")")/example.json
exec unshare --mount --propagation private -- /bin/bash -euo pipefail -s -- "$1" "$example" <<'ISOLATED'
set +x
umask 077
ulimit -c 0
ctl=$1
# Do not run the binary unless every mount succeeded. No host config or journal writes.
mount -t tmpfs -o mode=0755,size=32M tmpfs /var/lib
mount -t tmpfs -o mode=0755,size=2M tmpfs /etc
mount --bind /usr/bin/false /usr/bin/logger
export OPENSSL_CONF=/dev/null
work=/var/lib/qa
mkdir -m 0700 "$work"
install -d -o 0 -g 1 -m 2750 /etc/moss-control
install -o 0 -g 1 -m 0640 "$2" /etc/moss-control/config.json
state=/var/lib/moss-control-auth
auth() { "$ctl" auth "$@" --json; }
reject() {
    local code=$1
    shift
    if "$@" > "$work/error"; then echo 'unexpected success' >&2; exit 1; fi
    grep -qF "\"code\":\"$code\"" "$work/error"
}
field() {
    # Only extract fixed lower-case hex/ID fields from our bounded test fixture.
    sed -nE "s/.*\"$1\":\"([a-z0-9-]+)\".*/\1/p" "$2"
}
hex() { od -An -v -tx1 | tr -d ' \n'; }
reject access_denied setpriv --reuid=65534 --regid=65534 --clear-groups "$ctl" auth init --json
reject invalid_arguments auth $'invalid-input-canary\xff' 2> "$work/stderr"
[[ ! -s $work/stderr && $(<"$work/error") != *invalid-input-canary* ]]
[[ ! -e $state ]]
auth init > "$work/init"
grep -qF '"journalWarning":"audit_delivery_failed"' "$work/init"
reject already_initialized auth init
auth status > "$work/status"
[[ $(field serviceId "$work/status") == "$(field serviceId "$work/init")" ]]
[[ $(stat -c '%u:%a' "$state") == 0:700 ]]
[[ $(stat -c '%u:%a:%h' "$state/state.json") == 0:600:1 ]]
[[ $(stat -c '%u:%a:%h' "$state/lock") == 0:600:1 ]]
echo 'PASS local UID, explicit init, restart, mode and journal fallback'
until_ts=$(($(date +%s)+1800))
auth principals create tester survival monitor.read "$until_ts" > "$work/principal"
create=(invite create tester 300 survival monitor.read "$until_ts")
reject private_pipe_required auth "${create[@]}" 3>/dev/null
reject private_input_required auth redeem < /dev/null
# The pipe reader stands in for a trusted recipient and stores only temporary QA data.
auth "${create[@]}" 3> >(cat > "$work/envelope") > "$work/created"
wait
invite=$(field inviteId "$work/envelope")
service=$(field serviceId "$work/envelope")
secret=$(field secret "$work/envelope")
[[ -n $invite && -n $service && $secret =~ ^[0-9a-f]{64}$ ]]
[[ $invite == "$(field inviteId "$work/created")" ]]
[[ $service == "$(field serviceId "$work/init")" ]]
# Bash builtins keep the invitation out of process arguments.
if [[ $(<"$work/created") == *"$secret"* || $(<"$state/state.json") == *"$secret"* ]]; then exit 1; fi
openssl genpkey -algorithm ED25519 -out "$work/key"
openssl pkey -in "$work/key" -pubout -outform DER | tail -c 32 > "$work/pub"
pub=$(hex < "$work/pub")
fp=$(sha256sum "$work/pub" | cut -d ' ' -f1)
printf 'moss-pair-v1\n%s\n%s\n%s\n%s' "$service" "$invite" "$secret" "$pub" > "$work/message"
sig=$(openssl pkeyutl -sign -rawin -inkey "$work/key" -in "$work/message" | hex)
printf '{"serviceId":"%s","inviteId":"%s","secret":"%s","publicKey":"%s","signature":"%s"}\n' \
    "$service" "$invite" "$secret" "$pub" "$sig" > "$work/request"
# Two separate processes must observe exactly one committed redemption.
auth redeem < "$work/request" > "$work/first" & first=$!
auth redeem < "$work/request" > "$work/second" & second=$!
successes=0
if wait "$first"; then successes=$((successes + 1)); fi
if wait "$second"; then successes=$((successes + 1)); fi
[[ $successes -eq 1 ]]
grep -qF '"code":"invalid_stage"' "$work/first" "$work/second"
grep -qF '"stage":"pending"' "$work/first" "$work/second"
reject invalid_stage auth redeem < "$work/request"
auth requests show "$invite" > "$work/show"
[[ $fp == "$(field fingerprint "$work/show")" ]]
grep -qF '"stage":"pending"' "$work/show"
reject scope_exceeded auth requests approve "$invite" "$fp" @service monitor.read "$until_ts"
auth requests approve "$invite" "$fp" survival monitor.read "$until_ts" > "$work/approved"
device=$(field deviceId "$work/approved")
[[ -n $device ]]
auth devices revoke "$device" > "$work/revoked"
auth devices show "$device" > "$work/device"
grep -qF '"effectiveGrant":null' "$work/device"
[[ $(<"$state/state.json") != *"$secret"* && $(<"$state/state.json") != *"$sig"* ]]
echo 'PASS anonymous pipe, OpenSSL proof, concurrent redemption, replay denial, approval ceiling and revocation'
before=$(sha256sum "$state/state.json")
mount -o remount,ro /var/lib
if reply=$(auth principals disable tester); then exit 1; fi
[[ $reply == *'"code":"commit_failed"'* ]]
mount -o remount,rw /var/lib
[[ $(sha256sum "$state/state.json") == "$before" ]]
auth principals list > "$work/members"
grep -qF '"disabledAt":null' "$work/members"
echo 'PASS failed write preserves previous snapshot'
chmod 0644 "$state/state.json"
reject unsafe_state auth status
chmod 0600 "$state/state.json"
ln "$state/state.json" "$work/alias"
reject unsafe_state auth status
mv "$state/lock" "$work/lock"
ln -s "$work/lock" "$state/lock"
reject state_unavailable auth status
echo 'PASS unsafe permissions, hard link and symlink refusal'
ISOLATED
