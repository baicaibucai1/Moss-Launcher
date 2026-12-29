#!/bin/bash
# Explicit, one-shot P2T fixture. No host fallback, SSH process or network listener.
set -euo pipefail
if [[ $EUID != 0 || $# != 3 || ! $1 =~ ^--(pipes|cleanup-check|driver-pipes|driver-cleanup)$ || $2 != /* || $3 != /* || ! -x $2 || ! -x $3 ]]; then
    echo '       sudo bash test-link-core.sh --driver-pipes|--driver-cleanup /absolute/mossctl /absolute/servicelink_transport-<hash>' >&2
    echo 'usage: sudo bash test-link-core.sh --pipes|--cleanup-check /absolute/mossctl /absolute/link_fixture' >&2
    exit 2
fi
export PATH=/usr/sbin:/usr/bin:/sbin:/bin
here=$(dirname "$(realpath "$0")")
exec 4< "$2" 5< "$3" 6< "$here/read-device.pl" 7< "$here/test-link-core.pl"
result=0
env -i PATH="$PATH" LC_ALL=C OPENSSL_CONF=/dev/null \
  unshare --mount --propagation private --net --pid --fork --kill-child --mount-proc -- \
  /bin/bash -euo pipefail -s -- "$1" "$(readlink /proc/self/ns/mnt)" "$(readlink /proc/self/ns/net)" <<'ISOLATED' || result=$?
set +x
umask 077
ulimit -c 0
trap 'echo "isolated setup failure at line $LINENO" >&2' ERR
[[ $$ == 1 && $2 == mnt:* && $3 == net:* && $2 != "$(readlink /proc/self/ns/mnt)" && $3 != "$(readlink /proc/self/ns/net)" ]]
for dir in /run /etc /var/lib /var/log /tmp /home /root; do
    mount -t tmpfs -o mode=0755,size=64M tmpfs "$dir"
done
mount --bind /usr/bin/false /usr/bin/logger
mount --bind /usr/bin/false /usr/bin/systemctl
cd /run
install -m 0755 /proc/self/fd/4 mossctl
install -m 0755 /proc/self/fd/5 link_fixture
install -m 0644 /proc/self/fd/6 read-device.pl
install -m 0600 /proc/self/fd/7 test-link-core.pl
exec 4<&- 5<&- 6<&- 7<&-
perl -c test-link-core.pl
perl -c read-device.pl
mkdir -m 0700 qa
install -d -o 51001 -g 51001 -m 0700 client-1
install -d -o 0 -g 1 -m 2750 /etc/moss-control
install -d -o 0 -g 1 -m 0750 /var/lib/survival /var/lib/survival/logs
printf '[Server/INFO] private-canary joined the game\n[Server/WARN] Can\x27t keep up!\n' > qa/log
install -o 0 -g 1 -m 0640 qa/log /var/lib/survival/logs/latest.log
# Same field order as policy::Instance serialization. Pin it independently of the challenge.
instance='{"id":"survival","game_unit":"qa-a.service","update_unit":"qa-u.service","game_port":25565,"update_port":35384,"root":"/var/lib/survival"}'
printf '{"schema":1,"instances":[%s],"agents":[]}\n' "$instance" > qa/policy
install -o 0 -g 1 -m 0640 qa/policy /etc/moss-control/config.json
mapping=$(printf %s "$instance" | sha256sum | cut -d ' ' -f1)
# Synthetic public blob only. No SSH authentication is claimed by this test.
printf '\000\000\000\013ssh-ed25519\000\000\000\040' > transport-host.blob
openssl rand 32 >> transport-host.blob
pin=$(sha256sum transport-host.blob | cut -d ' ' -f1)
auth(){ /run/mossctl auth "$@" --json; }
field(){ sed -nE "s/.*\"$1\":\"([a-z0-9-]+)\".*/\1/p" "$2"; }
client(){ setpriv --no-new-privs --clear-groups --reuid=51001 --regid=51001 "$@"; }
auth init > qa/init
service=$(field serviceId qa/init)
expires=$(($(date +%s)+1800))
reads=monitor.read,logs.read
auth principals create qa survival "$reads" "$expires" > qa/principal
auth invite create qa 300 survival "$reads" "$expires" 3> >(cat > qa/envelope) > qa/invite
wait
invite=$(field inviteId qa/envelope)
client perl /run/read-device.pl pair < qa/envelope > qa/request
client openssl pkey -in client-1/key -outform DER -out client-1/device.der
fp=$(client sha256sum client-1/public | cut -d ' ' -f1)
auth redeem < qa/request > qa/pending
auth requests approve "$invite" "$fp" survival "$reads" "$expires" > qa/approved
device=$(field deviceId qa/approved)
[[ $device =~ ^dev-[a-f0-9]{32}$ && $service =~ ^svc-[a-f0-9]{32}$ ]]
printf '%s\n' "$service" "$device" "$fp" "$pin" "$mapping" > target
chmod 0644 transport-host.blob target
if [[ $1 == --driver-* ]]; then
    # Exercise the native profile checks. No login key, ssh or TCP in this mode.
    install -d -o 0 -g 0 -m 0755 /run/moss-link
    { printf '51001\n'; readlink /proc/self/ns/{mnt,pid,net}; } > moss-link/isolation
    printf 'moss-read-1 52001\n' > moss-link/account
    printf 'moss-servicelink ssh-ed25519 %s\n' "$(base64 -w0 transport-host.blob)" > moss-link/known_hosts
    chmod 0644 moss-link/{account,known_hosts,isolation}
fi
setpriv --no-new-privs --clear-groups --reuid=52001 --regid=52000 /bin/bash -ec '
    [[ ! -r /run/client-1/key && ! -r /run/client-1/device.der && ! -r /var/lib/survival/logs/latest.log ]]
    [[ ! -r /var/lib/moss-control-auth/state.json && ! -r /etc/moss-control/config.json ]]'
echo 'PASS isolated synthetic pairing and separate UIDs, simulated SSH transport only'
exec timeout 75 perl /run/test-link-core.pl "$1"
ISOLATED
if [[ ( $1 == --cleanup-check || $1 == --driver-cleanup ) && $result == 73 ]]; then
    echo 'PASS injected failure during approval, private PID, mount and network namespaces exited'
    exit 0
fi
if (( result != 0 )); then echo "isolated link test unavailable or failed ($result)" >&2; exit "$result"; fi
[[ $1 == --pipes || $1 == --driver-pipes ]]
echo 'PASS namespace exit, temporary keys and policy confined to tmpfs'
