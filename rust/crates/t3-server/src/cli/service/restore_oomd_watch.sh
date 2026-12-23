unit=$(systemctl --user show --property=ControlGroup --value -- -.slice) || exit 0
unit=${unit##*/}
case $unit in user@*.service) ;; *) exit 0 ;; esac
show() { systemctl show --property="$1" --value "$unit"; }
[ "$(show ManagedOOMMemoryPressure)" = kill ] || exit 0
limit=$(show ManagedOOMMemoryPressureLimit)
case $limit in '' | *[!0-9]*) exit 0 ;; esac
p=$(( (limit * 10000 + 2147483648) / 4294967296 ))
set -- ManagedOOMMemoryPressure=kill "ManagedOOMMemoryPressureLimit=$((p / 100)).$(printf %02d $((p % 100)))%"
duration=$(show ManagedOOMMemoryPressureDurationUSec)
case $duration in "" | infinity | "[not set]") ;; *) set -- "$@" "ManagedOOMMemoryPressureDurationSec=$duration" ;; esac
exec systemctl --user set-property --runtime -- -.slice "$@"
