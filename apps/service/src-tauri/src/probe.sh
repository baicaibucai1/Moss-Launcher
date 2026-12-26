# Executed through stdin. Only two validated systemd service names are positional arguments.
export LC_ALL=C
set -eu
printf 'moss=1\n'
printf 'kernel=%s\n' "$(uname -sr)"
awk '{print "uptime=" int($1)}' /proc/uptime
awk '/^MemTotal:/{print "memory=" $2} /^MemAvailable:/{print "available=" $2}' /proc/meminfo
df -Pk / | awk 'END{print "disk=" $2; print "used=" $3; print "free=" $4}'
cpu() {
  awk '/^cpu /{printf "%.0f %.0f\n",$2+$3+$4+$5+$6+$7+$8+$9,$5+$6;exit}' /proc/stat
}
before=$(cpu)
unit() {
  if data=$(systemctl --no-pager show -p LoadState -p ActiveState -p SubState -p MainPID -p MemoryCurrent -p Requires -p BindsTo -p PartOf "$2" 2>/dev/null); then
    printf '%s\n' "$data" | awk -v prefix="$1" '{print prefix "_" $0}'
  fi
}
unit game "$1"
unit update "$2"
sleep 1
printf 'start=%s\nend=%s\n' "$before" "$(cpu)"
printf 'complete=1\n'
