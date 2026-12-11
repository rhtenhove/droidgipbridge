#!/system/bin/sh
# droidgipbridge on the Android device: keeps the helper running and the app
# paired with it. Runs as the shell user, so through adb: by scripts/deploy,
# by hand, or by anything that can run adb shell commands (a home automation
# system, for example) after a reboot or on a timer.
#
# Usage: sh droidgipbridge.sh ensure|restart|stop|status [port]
#   ensure   start the helper if it is not running (idempotent); default
#   restart  start it afresh with a new token
#   stop     stop the helper
# restart and stop remove the virtual pad. If the pad has rumbled since it was
# created, that can lock up the kernel (it did on a Shield TV, Linux 4.9):
# reboot the device instead.
#   status   only report
#
# Prints one line: "droidgipbridge: <state> helper=<pid or -> pad=<0|1>"
# with state running, started, stopped or failed; pad=1 while a controller is
# connected and bridged.

umask 077 # Android's shell runs with umask 0: keep the token and log private
dir=${0%/*}
cmd=${1:-ensure}
port=${2:-27183}
pkg=nl.rhtenhove.droidgipbridge
helper=droidgipbridge-helper

helper_pid() { pidof $helper; }

stop_helper() {
    for i in 1 2 3 4 5 6 7 8 9 10; do
        p=$(helper_pid) || return 0
        kill $p
        sleep 0.3
    done
    return 1
}

# A fresh token for every helper start: the helper accepts only connections
# that present it, and the app learns it through its shell-only service.
start_helper() {
    token=$(od -An -N24 -tx1 /dev/urandom | tr -d ' \n')
    echo "$token" > "$dir/token" || return 1
    (cd "$dir" && setsid nohup ./$helper --token-file token --port "$port" \
        > helper.log 2>&1 < /dev/null &)
    sleep 1
    helper_pid > /dev/null && grep -q listening "$dir/helper.log" || return 1
    grant_usb
    am start-foreground-service -n $pkg/.BridgeService \
        --es token "$token" --ei port "$port" > /dev/null
}

# Grant the app access to a connected receiver (the shell user holds
# MANAGE_USB). Android only applies the user's "always open with" choice when
# a device is plugged in, not to one already there at boot.
grant_usb() {
    apk=$(pm path $pkg | sed -n 's/^package://p')
    [ -n "$apk" ] && CLASSPATH=$apk app_process / $pkg.UsbGrant > /dev/null
}

# Without a token the service keeps the one it has; this only revives an app
# that was stopped (force stop, update).
nudge_app() {
    am start-foreground-service -n $pkg/.BridgeService > /dev/null
}

# The helper keeps its virtual pad for its whole life and logs whether a
# controller is driving it; the last such line tells.
has_pad() {
    dumpsys input | grep -q 'Location: droidgipbridge$' || return 1
    grep -E 'virtual pad (created|in use again|at rest)' "$dir/helper.log" 2>/dev/null |
        tail -n 1 | grep -qv 'at rest'
}

# After a fresh start the app needs a moment to connect and create the pad.
wait_pad() {
    for i in 1 2 3 4 5 6; do
        has_pad && return 0
        sleep 0.5
    done
    return 1
}

report() {
    p=$(helper_pid) || p=-
    if has_pad; then pad=1; else pad=0; fi
    echo "droidgipbridge: $1 helper=$p pad=$pad"
}

case $cmd in
ensure)
    if helper_pid > /dev/null; then
        has_pad || grant_usb
        nudge_app
        report running
    elif start_helper; then
        wait_pad
        report started
    else
        report failed
        exit 1
    fi
    ;;
restart)
    if stop_helper && start_helper; then
        wait_pad
        report started
    else
        report failed
        exit 1
    fi
    ;;
stop)
    stop_helper && report stopped || { report failed; exit 1; }
    ;;
status)
    if helper_pid > /dev/null; then report running; else report stopped; fi
    ;;
*)
    echo "usage: sh $0 ensure|restart|stop|status [port]" >&2
    exit 2
    ;;
esac
