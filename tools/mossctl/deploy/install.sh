#!/bin/sh
# First install only. Arguments: static Linux binary and reviewed local JSON.
set -eu
cd "$(dirname "$0")"
test "$(id -u)" = 0 || { echo "requires root" >&2; exit 1; }
test "$#" = 2 || { echo "usage: install.sh /absolute/mossctl /absolute/config.json" >&2; exit 1; }
for f in "$@"; do
    case "$f" in /*) test -f "$f";; *) echo "use absolute paths" >&2; exit 1;; esac
done
bin=/usr/local/bin/mossctl
units=/etc/systemd/system
for f in "$bin" /etc/moss-control /run/moss-control.sock "$units/moss-control.socket" "$units/moss-control@.service"; do
    if [ -e "$f" ] || [ -L "$f" ]; then
        echo "refusing to replace $f" >&2
        exit 1
    fi
done
if getent passwd moss-svc >/dev/null || getent group moss-svc >/dev/null || getent group moss-control >/dev/null; then
    echo "service identity exists, refusing to take it over" >&2
    exit 1
fi
"$1" check < "$2"
groupadd --system moss-control
useradd --system --user-group --no-create-home --home-dir /nonexistent --shell /usr/sbin/nologin moss-svc
install -d -m 2750 -o root -g moss-svc /etc/moss-control
install -m 0755 -o root -g root "$1" "$bin"
"$bin" init < "$2"
runuser -u moss-svc -- test -r /etc/moss-control/config.json
install -m 0644 -o root -g root moss-control.socket moss-control@.service "$units/"
systemd-analyze verify "$units/moss-control.socket" "$units/moss-control@.service"
systemctl daemon-reload
systemctl start moss-control.socket
if ! "$bin" instance list --json; then
    systemctl stop moss-control.socket
    exit 1
fi
systemctl enable moss-control.socket
