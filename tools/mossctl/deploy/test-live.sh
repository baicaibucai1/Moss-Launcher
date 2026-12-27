#!/bin/bash
# Only on a disposable Linux development host. No users, service installation or host listeners.
set -euo pipefail
[[ $EUID == 0 && $# == 1 && $1 == /* && -x $1 ]] || {
    echo 'usage: sudo bash test-live.sh /absolute/path/to/static/mossctl' >&2
    exit 1
}
helper=$(dirname "$(realpath "$0")")/test-live.pl
[[ -f $helper ]]
# Open the two inputs before masking /tmp and /run. Both are copied into
# private tmpfs, and neither descriptor survives into a device or worker.
exec 4< "$1" 5< "$helper"
# The child PID namespace reaps only this test's processes on exit. A new network
# namespace with loopback down prevents even a status query reaching a host service.
exec unshare --mount --propagation private --net --pid --fork --mount-proc -- \
    /bin/bash -euo pipefail -s <<'ISOLATED'
set +x
umask 077
ulimit -c 0
export PATH=/usr/sbin:/usr/bin:/sbin:/bin OPENSSL_CONF=/dev/null
unset PERL5OPT PERL5LIB
[[ $$ == 1 ]]
for name in /run /etc /var/lib /tmp; do
    mount -t tmpfs -o mode=0755,size=64M tmpfs "$name"
done
mount --bind /usr/bin/false /usr/bin/logger
mount --bind /usr/bin/false /usr/bin/systemctl
# Nothing below this line runs unless every isolation step succeeded.
install -m 0755 /proc/self/fd/4 /run/mossctl
install -m 0644 /proc/self/fd/5 /run/test-live.pl
exec 4<&- 5<&-
cd /run
perl -c /run/test-live.pl
mkdir -m 0700 /run/qa
install -d -o 0 -g 1 -m 2750 /etc/moss-control
for i in survival creative; do
    install -d -o 0 -g 1 -m 0750 "/var/lib/$i" "/var/lib/$i/logs"
    printf '[Server/INFO] private-%s-canary joined the game\n[Server/WARN] Can\x27t keep up!\n' "$i" > "/var/lib/$i/logs/latest.log"
    chgrp 1 "/var/lib/$i/logs/latest.log"
    chmod 0640 "/var/lib/$i/logs/latest.log"
done
cat > /run/qa/policy <<'CFG'
{"schema":1,"instances":[
{"id":"survival","root":"/var/lib/survival","game_unit":"qa-a.service","game_port":25565,"update_unit":"qa-u.service","update_port":35384},
{"id":"creative","root":"/var/lib/creative","game_unit":"qa-b.service","game_port":25566,"update_unit":"qa-v.service","update_port":35385}],
"agents":[{"id":"qa-agent","uid":65004,"instances":["survival"],"expires_at":4102444800,"revision":123}]}
CFG
install -o 0 -g 1 -m 0640 /run/qa/policy /etc/moss-control/config.json
auth(){ /run/mossctl auth "$@" --json; }
field(){ sed -nE "s/.*\"$1\":\"([a-z0-9-]+)\".*/\1/p" "$2"; }
hex(){ od -An -v -tx1 | tr -d ' \n'; }
auth init > qa/init
service=$(field serviceId qa/init)
[[ -n $service ]]
until_ts=$(($(date +%s)+1800))
reads=monitor.read,logs.read
auth principals create qa survival "$reads" "$until_ts" > qa/principal
for uid in 65001 65002; do
    mkdir -m 0700 "$uid"
    auth invite create qa 300 survival "$reads" "$until_ts" 3> >(cat > qa/envelope) > qa/invite
    wait
    invite=$(field inviteId qa/envelope)
    secret=$(field secret qa/envelope)
    [[ -n $invite && $secret =~ ^[0-9a-f]{64}$ ]]
    openssl genpkey -algorithm ED25519 -out "$uid/key"
    openssl pkey -in "$uid/key" -pubout -outform DER | tail -c 32 > qa/pub
    pub=$(hex < qa/pub)
    fp=$(sha256sum qa/pub | cut -d ' ' -f1)
    printf 'moss-pair-v1\n%s\n%s\n%s\n%s' "$service" "$invite" "$secret" "$pub" > qa/message
    sig=$(openssl pkeyutl -sign -rawin -inkey "$uid/key" -in qa/message | hex)
    printf '{"serviceId":"%s","inviteId":"%s","secret":"%s","publicKey":"%s","signature":"%s"}\n' \
      "$service" "$invite" "$secret" "$pub" "$sig" > qa/request
    auth redeem < qa/request > qa/pending
    auth requests approve "$invite" "$fp" survival "$reads" "$until_ts" > qa/approved
    device=$(field deviceId qa/approved)
    [[ -n $device ]]
    printf '%s\n%s\n%s\n' "$service" "$device" "$fp" > "$uid/meta"
    cp "$uid/meta" "qa/$uid"
    chown "$uid" "$uid/key" "$uid/meta" "$uid"
    unset secret sig
done
echo 'PASS isolated P2A pairing of two temporary Ed25519 devices'
setpriv --no-new-privs --reuid=65003 --regid=1 --clear-groups /bin/bash -ec '
    [[ ! -r /var/lib/moss-control-auth/state.json && ! -w /etc/moss-control/config.json ]]
    [[ -r /var/lib/survival/logs/latest.log && ! -w /var/lib/survival/logs/latest.log ]]
'
echo 'PASS worker uid can read fixture logs but cannot read identity state or write policy'
timeout 75 perl /run/test-live.pl
ISOLATED
