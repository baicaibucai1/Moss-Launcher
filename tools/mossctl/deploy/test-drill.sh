#!/bin/bash
# Disposable Linux only. All mutable state is created after isolation succeeds.
set -euo pipefail
[[ $EUID == 0 && $# == 1 && $1 == /* && -x $1 ]] || {
    echo 'usage: sudo bash test-drill.sh /absolute/path/to/static/mossctl' >&2
    exit 2
}
export PATH=/usr/sbin:/usr/bin:/sbin:/bin
here=$(dirname "$(realpath "$0")")
exec 4< "$1" 5< "$here/test-drill.pl" 6< "$here/read-device.pl"
exec env -i PATH="$PATH" LC_ALL=C OPENSSL_CONF=/dev/null \
    unshare --mount --propagation private --net --pid --fork --kill-child --mount-proc -- \
    /bin/bash -euo pipefail -s <<'ISOLATED'
set +x
umask 077
ulimit -c 0
trap 'echo "isolation or fixture failed at line $LINENO" >&2' ERR
[[ $$ == 1 ]]
for name in /run /etc /var/lib /var/log /tmp /home /root; do
    mount -t tmpfs -o mode=0755,size=64M tmpfs "$name"
done
mount --bind /usr/bin/false /usr/bin/logger
mount --bind /usr/bin/false /usr/bin/systemctl
cd /run
install -m 0755 /proc/self/fd/4 mossctl
install -m 0644 /proc/self/fd/5 test-drill.pl
install -m 0644 /proc/self/fd/6 read-device.pl
exec 4<&- 5<&- 6<&-
perl -c test-drill.pl
perl -c read-device.pl
mkdir -m 0700 qa
install -d -o 0 -g 1 -m 2750 /etc/moss-control
for i in survival creative; do
    mkdir -m 0700 "/var/lib/$i"
    printf 'private-canary-%s\n' "$i" > "/var/lib/$i/world"
    mount --bind "/var/lib/$i" "/var/lib/$i"
    mount -o remount,bind,ro "/var/lib/$i"
done
sha256sum /var/lib/{survival,creative}/world > qa/worlds
cat > qa/policy <<'CFG'
{"schema":1,"instances":[
{"id":"survival","root":"/var/lib/survival","game_unit":"qa-a.service","game_port":25565,"update_unit":"qa-u.service","update_port":35384},
{"id":"creative","root":"/var/lib/creative","game_unit":"qa-b.service","game_port":25566,"update_unit":"qa-v.service","update_port":35385}],
"agents":[{"id":"qa-agent","uid":53004,"instances":["survival"],"expires_at":4102444800,"revision":123}]}
CFG
install -o 0 -g 1 -m 0640 qa/policy /etc/moss-control/config.json
auth(){ /run/mossctl auth "$@" --json; }
field(){ sed -nE "s/.*\"$1\":\"([a-z0-9-]+)\".*/\1/p" "$2"; }
client(){ setpriv --no-new-privs --clear-groups --reuid="$uid" --regid="$uid" "$@"; }
auth init > qa/init
service=$(field serviceId qa/init)
until_ts=$(($(date +%s)+1800))
auth principals create qa survival monitor.read,update.request "$until_ts" > qa/principal
for i in 1 2; do
    uid=$((51000+i))
    install -d -o "$uid" -g "$uid" -m 0700 "client-$i"
    grant=update.request
    if [[ $i == 2 ]]; then grant=monitor.read; fi
    auth invite create qa 300 survival "$grant" "$until_ts" 3> >(cat > qa/envelope) > qa/invite
    wait
    invite=$(field inviteId qa/envelope)
    client perl /run/read-device.pl pair < qa/envelope > qa/request
    fp=$(client sha256sum "client-$i/public" | cut -d ' ' -f1)
    auth redeem < qa/request > qa/pending
    auth requests approve "$invite" "$fp" survival "$grant" "$until_ts" > qa/approved
    device=$(field deviceId qa/approved)
    [[ $device =~ ^dev-[a-f0-9]{32}$ && $service =~ ^svc-[a-f0-9]{32}$ ]]
    printf '%s\n%s\n%s\n' "$service" "$device" "$fp" > "trust-$i"
    chmod 0644 "trust-$i"
done
echo 'PASS paired two isolated devices with different grants'
timeout 150 perl /run/test-drill.pl owner
sha256sum -c --status qa/worlds
cmp -s qa/policy /etc/moss-control/config.json
[[ ! -e /run/moss-drill-51001 && ! -e /run/moss-drill-51002 ]]
echo 'PASS read-only instance fixtures and policy unchanged, no leftover device sockets'
ISOLATED
