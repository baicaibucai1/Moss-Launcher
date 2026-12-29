#!/bin/bash
# Only on a disposable Linux host. Never start the host's SSH service.
set -euo pipefail
if [[ $EUID != 0 || $# -lt 2 || $2 != /* || ! -x $2 ]] ||
   ! { [[ $# == 2 && $1 =~ ^--(loopback-ssh|pipes|cleanup-check)$ ]] ||
       [[ $# == 3 && $1 =~ ^--link-(ssh|native)$ && $3 == /* && -x $3 ]]; }; then
    echo '       sudo bash test-transport.sh --link-native /absolute/mossctl /absolute/native_fixture' >&2
    echo '       sudo bash test-transport.sh --link-ssh /absolute/mossctl /absolute/link_fixture' >&2
    echo 'usage: sudo bash test-transport.sh --loopback-ssh|--pipes|--cleanup-check /absolute/path/to/static/mossctl' >&2
    exit 2
fi
export PATH=/usr/sbin:/usr/bin:/sbin:/bin
here=$(dirname "$(realpath "$0")")
exec 4< "$2" 5< "$here/test-transport.pl" 6< "$here/read-device.pl" 7< "$here/device-sshd.conf.example"
if [[ $1 == --link-ssh || $1 == --link-native ]]; then
    exec 8< "$3" 9< "$here/test-link-core.pl"
fi
# Failure, timeout and normal exit all tear down the child PID and mount namespaces.
# The negative cleanup test must observe the specific failure *after* setup.
result=0
env -i PATH="$PATH" LC_ALL=C OPENSSL_CONF=/dev/null \
  unshare --mount --propagation private --net --pid --fork --kill-child --mount-proc -- \
  /bin/bash -euo pipefail -s -- "$1" "$(readlink /proc/self/ns/mnt)" "$(readlink /proc/self/ns/net)" <<'ISOLATED' || result=$?
set +x
umask 077
ulimit -c 0
trap 'echo "isolation or fixture failed at line $LINENO" >&2' ERR
[[ $$ == 1 ]]
if [[ $1 == --link-native ]]; then
    [[ $2 == mnt:* && $3 == net:* && $2 != "$(readlink /proc/self/ns/mnt)" && $3 != "$(readlink /proc/self/ns/net)" ]]
fi
for name in /run /etc /var/lib /var/log /tmp /home /root; do
    mount -t tmpfs -o mode=0755,size=64M tmpfs "$name"
done
mount --bind /usr/bin/false /usr/bin/logger
mount --bind /usr/bin/false /usr/bin/systemctl
cd /run
install -m 0755 /proc/self/fd/4 mossctl
install -m 0644 /proc/self/fd/5 test-transport.pl
install -m 0644 /proc/self/fd/6 read-device.pl
install -m 0644 /proc/self/fd/7 ssh.example
exec 4<&- 5<&- 6<&- 7<&-
mkdir -m 0700 qa
perl -c test-transport.pl
perl -c read-device.pl
mode=$1
if [[ $mode == --link-ssh || $mode == --link-native ]]; then
    install -m 0755 /proc/self/fd/8 link_fixture
    install -m 0600 /proc/self/fd/9 test-link-core.pl
    exec 8<&- 9<&-
    perl -c test-link-core.pl
    mode=--loopback-ssh
fi
if [[ $mode == --loopback-ssh ]]; then
    for tool in /usr/sbin/sshd /usr/bin/ssh /usr/bin/ssh-keygen; do
        [[ -x $tool ]] || { echo "unavailable: $tool (no fallback)" >&2; exit 3; }
    done
    ip link set dev lo up
    [[ $(ip -o link show | wc -l) == 1 ]]
    echo 'Real OpenSSH over isolated IPv4 loopback, ephemeral host and login keys'
else
    echo 'Simulated transport only, no SSH handshake or host authentication'
fi
# These accounts exist only in the private, empty /etc. No PAM, useradd or NSS network calls.
cat > /etc/passwd <<'PASSWD'
root:x:0:0:root:/root:/bin/sh
sshd:x:110:110:sshd:/run/sshd:/bin/false
nobody:x:65534:65534:nobody:/nonexistent:/bin/false
qa-device-1:x:51001:51001:client:/run/client-1:/bin/false
qa-device-2:x:51002:51002:client:/run/client-2:/bin/false
moss-read-1:x:52001:52000:transport:/run/login-1:/bin/sh
moss-read-2:x:52002:52000:transport:/run/login-2:/bin/sh
PASSWD
cat > /etc/group <<'GROUP'
root:x:0:
sshd:x:110:
nogroup:x:65534:
qa-device-1:x:51001:
qa-device-2:x:51002:
moss-ssh-device:x:52000:moss-read-1,moss-read-2
GROUP
# An unusable hash, without a platform account-lock prefix. Public keys only.
printf 'moss-read-%s:*:19000:0:99999:7:::\n' 1 2 > /etc/shadow
printf 'passwd: files\ngroup: files\nshadow: files\nhosts: files\n' > /etc/nsswitch.conf
printf '127.0.0.1 localhost\n' > /etc/hosts
chmod 0644 /etc/{passwd,group,nsswitch.conf,hosts}
mkdir -m 0755 /run/sshd /run/login-{1,2} /etc/moss-device-keys
install -d -o 0 -g 1 -m 2750 /etc/moss-control
for i in survival creative; do
    install -d -o 0 -g 1 -m 0750 "/var/lib/$i" "/var/lib/$i/logs"
    printf '[Server/INFO] private-canary joined the game\n[Server/WARN] Can\x27t keep up!\n' > "/var/lib/$i/logs/latest.log"
    chgrp 1 "/var/lib/$i/logs/latest.log"
    chmod 0640 "/var/lib/$i/logs/latest.log"
done
cat > qa/policy <<'POLICY'
{"schema":1,"instances":[
{"id":"survival","root":"/var/lib/survival","game_unit":"qa-a.service","game_port":25565,"update_unit":"qa-u.service","update_port":35384},
{"id":"creative","root":"/var/lib/creative","game_unit":"qa-b.service","game_port":25566,"update_unit":"qa-v.service","update_port":35385}],
"agents":[{"id":"qa-agent","uid":53004,"instances":["survival"],"expires_at":4102444800,"revision":123}]}
POLICY
install -o 0 -g 1 -m 0640 qa/policy /etc/moss-control/config.json
if [[ $mode == --loopback-ssh ]]; then
    ssh-keygen -q -t ed25519 -N '' -f qa/host
    ssh-keygen -q -t ed25519 -N '' -f qa/untrusted
    cut -d ' ' -f2 qa/host.pub | base64 -d > qa/blob
    printf 'moss-fixture %s\n' "$(cut -d ' ' -f1,2 qa/untrusted.pub)" > untrusted.known
    chmod 0644 untrusted.known
    cat > qa/config <<'CONFIG'
HostKey /run/qa/host
ListenAddress 127.0.0.1
AddressFamily inet
AllowUsers moss-read-1 moss-read-2
UsePAM no
UseDNS no
PermitRootLogin no
PermitUserEnvironment no
PrintMotd no
PrintLastLog no
LoginGraceTime 8
LogLevel QUIET
CONFIG
    sed 's|/usr/local/bin/mossctl|/run/mossctl|g' ssh.example >> qa/config
    /usr/sbin/sshd -t -f /run/qa/config
else
    # Simulate a pinned blob without requiring an OpenSSH installation.
    openssl genpkey -algorithm ED25519 -out qa/host
    printf '\000\000\000\013ssh-ed25519\000\000\000\040' > qa/blob
    openssl pkey -in qa/host -pubout -outform DER | tail -c 32 >> qa/blob
fi
[[ $(wc -c < qa/blob) == 51 ]]
printf 'moss-fixture ssh-ed25519 %s\n' "$(base64 -w0 qa/blob)" > host.known
chmod 0644 host.known
pin=$(sha256sum qa/blob | cut -d ' ' -f1)
auth(){ /run/mossctl auth "$@" --json; }
field(){ sed -nE "s/.*\"$1\":\"([a-z0-9-]+)\".*/\1/p" "$2"; }
client(){ setpriv --no-new-privs --clear-groups --reuid="$uid" --regid="$uid" "$@"; }
auth init > qa/init
service=$(field serviceId qa/init)
until_ts=$(($(date +%s)+1800))
reads=monitor.read,logs.read
auth principals create qa survival "$reads" "$until_ts" > qa/principal
for i in 1 2; do
    uid=$((51000+i))
    install -d -o "$uid" -g "$uid" -m 0700 "client-$i"
    if [[ $mode == --loopback-ssh ]]; then
        client ssh-keygen -q -t ed25519 -N '' -f "/run/client-$i/login"
        printf 'restrict,from="127.0.0.1" %s\n' "$(client cat "client-$i/login.pub")" > "/etc/moss-device-keys/moss-read-$i"
        chmod 0644 "/etc/moss-device-keys/moss-read-$i"
        /usr/sbin/sshd -T -f /run/qa/config -C "user=moss-read-$i,host=localhost,addr=127.0.0.1" > qa/effective
        for rule in 'disableforwarding yes' 'permittty no' 'permituserrc no' 'permittunnel no' \
            'forcecommand /run/mossctl device-ssh' 'authenticationmethods publickey' 'maxsessions 1' \
            'passwordauthentication no' 'permituserenvironment no' 'authorizedkeysfile /etc/moss-device-keys/%u'; do
            grep -Fxiq "$rule" qa/effective || { echo "unsafe effective SSH policy" >&2; exit 1; }
        done
    fi
    # The device generates its own keys. Only public material and the signed
    # P2A request return to the owner. No private-key file goes to a login UID.
    auth invite create qa 300 survival "$reads" "$until_ts" 3> >(cat > qa/envelope) > qa/invite
    wait
    invite=$(field inviteId qa/envelope)
    client perl /run/read-device.pl pair < qa/envelope > qa/request
    fp=$(client sha256sum "client-$i/public" | cut -d ' ' -f1)
    auth redeem < qa/request > qa/pending
    auth requests approve "$invite" "$fp" survival "$reads" "$until_ts" > qa/approved
    device=$(field deviceId qa/approved)
    [[ $device =~ ^dev-[a-f0-9]{32}$ && $service =~ ^svc-[a-f0-9]{32}$ ]]
    printf '%s\n%s\n%s\n%s\n' "$service" "$device" "$fp" "$pin" > "trust-$i"
    chmod 0644 "trust-$i"
    setpriv --no-new-privs --clear-groups --reuid=$((52000+i)) --regid=52000 /bin/bash -ec '
      [[ ! -r /var/lib/moss-control-auth/state.json && ! -r /etc/moss-control/config.json ]]
      [[ ! -r /var/lib/survival/logs/latest.log && ! -r /run/client-1/key && ! -r /run/client-2/key ]]'
done
setpriv --no-new-privs --clear-groups --reuid=53003 --regid=1 /bin/bash -ec '
    [[ ! -r /var/lib/moss-control-auth/state.json && ! -w /etc/moss-control/config.json ]]
    [[ -r /var/lib/survival/logs/latest.log && ! -w /var/lib/survival/logs/latest.log ]]'
echo 'PASS two P2A pairings, separate client, transport and worker UIDs, private fixture data'
if [[ $1 == --link-ssh || $1 == --link-native ]]; then
    uid=51001
    client openssl pkey -in client-1/key -outform DER -out client-1/device.der
    # Pin the exact game mapping independently of any server frame.
    instance='{"id":"survival","game_unit":"qa-a.service","update_unit":"qa-u.service","game_port":25565,"update_port":35384,"root":"/var/lib/survival"}'
    { cat trust-1; printf %s "$instance" | sha256sum | cut -d ' ' -f1; } > target
    install -m 0644 qa/blob transport-host.blob
    chmod 0644 target
    if [[ $1 == --link-native ]]; then
        # Independent account authorization and a single exact host key. In
        # the negative test the server alone presents a different host key.
        install -d -o 0 -g 0 -m 0755 /run/moss-link
        install -o 51001 -g 51001 -m 0400 client-1/login moss-link/login
        # The private /etc intentionally hides Debian's alternatives symlinks.
        while IFS=: read -r login _ login_uid _; do
            if [[ $login == moss-read-1 ]]; then printf '%s %s\n' "$login" "$login_uid"; fi
        done < /etc/passwd > moss-link/account
        grep -Fxq 'moss-read-1 52001' moss-link/account
        printf 'moss-servicelink ssh-ed25519 %s\n' "$(base64 -w0 qa/blob)" > moss-link/known_hosts
        { printf '%s\n' "$uid"; readlink /proc/self/ns/{mnt,pid,net}; } > moss-link/isolation
        chmod 0644 moss-link/account moss-link/known_hosts moss-link/isolation
        sed 's|^HostKey /run/qa/host$|HostKey /run/qa/untrusted|' qa/config > qa/other-host
        grep -Fxq 'HostKey /run/qa/untrusted' qa/other-host
        /usr/sbin/sshd -t -f /run/qa/other-host
        exec timeout 120 perl /run/test-link-core.pl --native
    fi
    exec timeout 120 perl /run/test-link-core.pl --loopback-ssh
fi
exec timeout 150 perl /run/test-transport.pl "$mode"
ISOLATED
if [[ $1 == --cleanup-check && $result == 73 ]]; then
    echo 'PASS injected failure with open IPC and live children, PID and mount namespaces exited'
    exit 0
fi
if [[ $result != 0 ]]; then echo "isolated transport test unavailable or failed ($result)" >&2; exit "$result"; fi
[[ $1 != --cleanup-check ]]
if [[ $1 == --link-native ]]; then
    echo 'PASS native client namespace exit, ephemeral profile confined to tmpfs'
fi
