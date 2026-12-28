#!/bin/sh
# Single unified boot & control script on Xiaomi LX06 / OH2P (/data/init.sh).
# All runtime binaries and config live in /data/xiaoai/:
#   libxiaoai_bridge.so, libir_fix.so, shairport-sync, shairport-sync.conf,
#   usb-audio/{f_uac2.ko,usb,libusbvoip.so,asound.conf,setusbconfig,usb_audio.sh} (LX06 only)
#
# Firmware /etc/rc.local calls: sh /data/init.sh >/dev/null 2>&1 &
# Manual usage:
#   /data/init.sh {start|stop|restart|status}
#   /data/init.sh hook {start|stop|restart}
#   /data/init.sh ir-fix {enable|disable|status}
#   /data/init.sh airplay {start|stop|restart|rename <name>}
#   /data/init.sh usb-audio {enable|disable|start|stop|restart|status}
#   /data/init.sh hub {enable|disable|start|stop|restart|status}
#   /data/init.sh ota-hook {enable <hub_base_url> [admin_token]|disable|status}
#   /data/init.sh mode {native|llm|llm_audio}
#   /data/init.sh nas <ip:port>

set -eu

DATA_DIR=${XIAOAI_DIR:-/data/xiaoai}
HOOK_SO="$DATA_DIR/libxiaoai_bridge.so"
IR_FIX_SO="$DATA_DIR/libir_fix.so"
IR_FIX_DISABLED="$DATA_DIR/ir_fix.disabled"
AIRPLAY_BIN="$DATA_DIR/shairport-sync"
AIRPLAY_CONF="$DATA_DIR/shairport-sync.conf"
USB_AUDIO_DISABLED="$DATA_DIR/usb_audio.disabled"
HUB_BIN="$DATA_DIR/xiaoai-hub"
HUB_CONF="$DATA_DIR/hub-config.yaml"
HUB_DISABLED="$DATA_DIR/hub.disabled"

RUNTIME_DIR=/tmp/xiaoai-bridge
AIRPLAY_PID=/tmp/shairport-sync.pid
HUB_PID=/tmp/xiaoai-hub.pid
HUB_LOG=/tmp/xiaoai-hub.log

AIVS_INIT=/etc/init.d/mico_aivs_lab
MIIO_INIT=/etc/init.d/miio
IR_INIT=/etc/init.d/mico_ir_agent
PNS_INIT=/etc/init.d/pns

MODE_FILE=/tmp/xiaoai_bridge_mode
NAS_FILE=/tmp/xiaoai_bridge_nas

is_mounted() {
    awk -v t="$1" '$2 == t { f=1 } END { exit !f }' /proc/mounts
}

overlay_init() {
    init_path="$1"
    cmd_bin="$2"
    so_path="$3"
    name=$(basename "$init_path")
    patched="$RUNTIME_DIR/$name.init"

    [ -f "$init_path" ] || return 0
    [ -f "$so_path" ] || return 0
    if is_mounted "$init_path"; then
        return 0
    fi

    awk -v bin="$cmd_bin" -v so="$so_path" '
        index($0, "procd_set_param command " bin) > 0 {
            print
            print "    procd_set_param env LD_PRELOAD=" so
            next
        }
        { print }
    ' "$init_path" > "$patched"
    chmod +x "$patched"
    mount -o bind "$patched" "$init_path"
}

unmount_init() {
    init_path="$1"
    if is_mounted "$init_path"; then
        umount "$init_path"
    fi
}

restart_procd() {
    init_path="$1"
    proc_name="$2"
    [ -x "$init_path" ] || return 0
    "$init_path" stop >/dev/null 2>&1 || true
    j=0
    while [ "$j" -lt 8 ]; do
        pidof "$proc_name" >/dev/null 2>&1 || break
        sleep 1
        j=$((j + 1))
    done
    if pidof "$proc_name" >/dev/null 2>&1; then
        killall "$proc_name" >/dev/null 2>&1 || true
        sleep 1
    fi
    "$init_path" start >/dev/null 2>&1 || true
    j=0
    while [ "$j" -lt 6 ]; do
        pidof "$proc_name" >/dev/null 2>&1 && break
        sleep 1
        j=$((j + 1))
    done
}

ir_fix_enabled() {
    [ -f "$IR_FIX_SO" ] && [ ! -f "$IR_FIX_DISABLED" ]
}

ir_fix_apply() {
    if ir_fix_enabled; then
        mkdir -p "$RUNTIME_DIR"
        overlay_init "$MIIO_INIT" "/usr/bin/miio_helper" "$IR_FIX_SO"
        overlay_init "$IR_INIT" "/usr/bin/mico_ir_agent" "$IR_FIX_SO"
        restart_procd "$IR_INIT" "mico_ir_agent"
        restart_procd "$MIIO_INIT" "miio_helper"
    else
        unmount_init "$MIIO_INIT"
        unmount_init "$IR_INIT"
    fi
}

ir_fix_enable() {
    [ -f "$IR_FIX_SO" ] || { echo "missing $IR_FIX_SO" >&2; return 1; }
    rm -f "$IR_FIX_DISABLED"
    unmount_init "$MIIO_INIT"
    unmount_init "$IR_INIT"
    ir_fix_apply
    echo "ir-fix enabled"
}

ir_fix_disable() {
    mkdir -p "$DATA_DIR"
    : > "$IR_FIX_DISABLED"
    unmount_init "$MIIO_INIT"
    unmount_init "$IR_INIT"
    restart_procd "$IR_INIT" "mico_ir_agent"
    restart_procd "$MIIO_INIT" "miio_helper"
    echo "ir-fix disabled (native miio_helper / mico_ir_agent restored)"
}

hook_start() {
    [ -f "$HOOK_SO" ] || { echo "missing $HOOK_SO" >&2; return 1; }
    mkdir -p "$RUNTIME_DIR"

    overlay_init "$AIVS_INIT" "/usr/bin/mico_aivs_lab" "$HOOK_SO"
    ir_fix_apply

    "$PNS_INIT" stop >/dev/null 2>&1 || true
    "$AIVS_INIT" restart
    i=0
    while [ "$i" -lt 15 ]; do
        [ -S /tmp/mico_aivs_lab/usock/speech.usock ] && break
        sleep 1
        i=$((i + 1))
    done
    "$PNS_INIT" start
    echo "hook started (mode=$(cat "$MODE_FILE" 2>/dev/null || echo native))"
}

hook_stop() {
    "$PNS_INIT" stop >/dev/null 2>&1 || true
    unmount_init "$AIVS_INIT"
    unmount_init "$MIIO_INIT"
    unmount_init "$IR_INIT"

    restart_procd "$IR_INIT" "mico_ir_agent"
    restart_procd "$MIIO_INIT" "miio_helper"
    "$AIVS_INIT" restart
    i=0
    while [ "$i" -lt 15 ]; do
        [ -S /tmp/mico_aivs_lab/usock/speech.usock ] && break
        sleep 1
        i=$((i + 1))
    done
    "$PNS_INIT" start
    echo "hook stopped; native services restored"
}

hook_restart() {
    unmount_init "$AIVS_INIT"
    unmount_init "$MIIO_INIT"
    unmount_init "$IR_INIT"
    hook_start
}

airplay_pid() {
    if [ -f "$AIRPLAY_PID" ]; then
        pid=$(cat "$AIRPLAY_PID" 2>/dev/null || true)
        if [ -n "$pid" ] && kill -0 "$pid" 2>/dev/null; then
            echo "$pid"
            return 0
        fi
    fi
    pid=$(pidof shairport-sync 2>/dev/null | awk '{print $1}' || true)
    if [ -n "$pid" ]; then
        echo "$pid"
        return 0
    fi
    return 1
}

airplay_name() {
    awk -F'"' '/^[[:space:]]*name[[:space:]]*=/{print $2; exit}' "$AIRPLAY_CONF" 2>/dev/null || echo unknown
}

airplay_start() {
    [ -x "$AIRPLAY_BIN" ] || return 0
    [ -f "$AIRPLAY_CONF" ] || { echo "missing $AIRPLAY_CONF" >&2; return 1; }

    if pid=$(airplay_pid); then
        echo "airplay already running (pid=$pid)"
        return 0
    fi

    attempt=0
    while [ "$attempt" -lt 2 ]; do
        attempt=$((attempt + 1))
        if command -v start-stop-daemon >/dev/null 2>&1; then
            start-stop-daemon -S -b -m -p "$AIRPLAY_PID" -x "$AIRPLAY_BIN" -- -c "$AIRPLAY_CONF"
        else
            (
                trap '' HUP
                exec "$AIRPLAY_BIN" -c "$AIRPLAY_CONF" </dev/null >/dev/null 2>&1
            ) &
            echo "$!" > "$AIRPLAY_PID"
        fi
        sleep 1
        if pid=$(airplay_pid); then
            mdns=$(awk -F'"' '/^[[:space:]]*mdns_backend[[:space:]]*=/{print $2; exit}' "$AIRPLAY_CONF" 2>/dev/null || echo tinysvcmdns)
            echo "airplay started (pid=$pid, name=$(airplay_name), mdns=$mdns)"
            return 0
        fi
        rm -f "$AIRPLAY_PID"
        sleep 1
    done
    echo "airplay failed to start" >&2
    return 1
}

airplay_stop() {
    if pid=$(airplay_pid); then
        kill "$pid" 2>/dev/null || true
    fi
    killall shairport-sync 2>/dev/null || true
    i=0
    while [ "$i" -lt 6 ]; do
        pidof shairport-sync >/dev/null 2>&1 || break
        sleep 1
        i=$((i + 1))
    done
    if pidof shairport-sync >/dev/null 2>&1; then
        killall -9 shairport-sync 2>/dev/null || true
        sleep 1
    fi
    rm -f "$AIRPLAY_PID"
    echo "airplay stopped"
}

airplay_rename() {
    new_name="${1:-}"
    [ -n "$new_name" ] || { echo "usage: $0 airplay rename <name>" >&2; exit 1; }
    [ -f "$AIRPLAY_CONF" ] || { echo "missing $AIRPLAY_CONF" >&2; exit 1; }
    safe_name=$(printf '%s' "$new_name" | sed 's/["\\]/ /g')
    awk -v n="$safe_name" '
        !done && /^[[:space:]]*name[[:space:]]*=/ {
            print "    name = \"" n "\";"
            done = 1
            next
        }
        { print }
    ' "$AIRPLAY_CONF" > "$AIRPLAY_CONF.tmp"
    mv "$AIRPLAY_CONF.tmp" "$AIRPLAY_CONF"
    echo "airplay name updated to: $safe_name"
    if airplay_pid >/dev/null 2>&1; then
        airplay_stop
        airplay_start
    fi
}

check_loaded() {
    proc="$1"
    so_name="$2"
    pid=$(pidof "$proc" 2>/dev/null | awk '{print $1}' || true)
    if [ -n "$pid" ] && grep -q "$so_name" "/proc/$pid/maps" 2>/dev/null; then
        echo "$proc pid=$pid loaded=yes ($so_name)"
    else
        echo "$proc pid=${pid:-none} loaded=no ($so_name)"
    fi
}

cmd_status() {
    check_loaded "mico_aivs_lab" "libxiaoai_bridge.so"
    if ir_fix_enabled; then
        check_loaded "miio_helper" "libir_fix.so"
        check_loaded "mico_ir_agent" "libir_fix.so"
        echo "ir-fix: enabled (optional legacy firmware hotfix)"
    else
        echo "ir-fix: disabled (native miio_helper / mico_ir_agent)"
    fi
    echo "init overlaid: aivs=$(is_mounted "$AIVS_INIT" && echo yes || echo no) miio=$(is_mounted "$MIIO_INIT" && echo yes || echo no) ir=$(is_mounted "$IR_INIT" && echo yes || echo no)"
    echo "current mode: $(cat "$MODE_FILE" 2>/dev/null || echo native)"
    echo "nas target: $(cat "$NAS_FILE" 2>/dev/null || echo unset)"
    if pid=$(airplay_pid); then
        rss=$(awk '/VmRSS:/{print $2 " " $3}' "/proc/$pid/status" 2>/dev/null || echo unknown)
        echo "shairport-sync running pid=$pid rss=\"$rss\" name=\"$(airplay_name)\" mdnsd=$(pidof mdnsd >/dev/null 2>&1 && echo running || echo stopped)"
    else
        echo "shairport-sync stopped name=\"$(airplay_name)\" mdnsd=$(pidof mdnsd >/dev/null 2>&1 && echo running || echo stopped)"
    fi
    echo "ota-hook: $([ -x /data/ota-hook.sh ] && echo enabled || echo disabled)"
    usb_audio_status
    hub_status
}

hub_pid() {
    if [ -f "$HUB_PID" ]; then
        pid=$(cat "$HUB_PID" 2>/dev/null || true)
        if [ -n "$pid" ] && kill -0 "$pid" 2>/dev/null; then
            echo "$pid"
            return 0
        fi
    fi
    pid=$(pidof xiaoai-hub 2>/dev/null | awk '{print $1}' || true)
    if [ -n "$pid" ]; then
        echo "$pid"
        return 0
    fi
    return 1
}

hub_enabled() {
    [ -x "$HUB_BIN" ] && [ ! -f "$HUB_DISABLED" ]
}

hub_start() {
    hub_enabled || return 0
    [ -f "$HUB_CONF" ] || { echo "xiaoai-hub: missing $HUB_CONF" >&2; return 1; }
    if pid=$(hub_pid); then
        echo "xiaoai-hub already running (pid=$pid)"
        return 0
    fi
    if command -v start-stop-daemon >/dev/null 2>&1; then
        start-stop-daemon -S -b -m -p "$HUB_PID" -x "$HUB_BIN" -- --config "$HUB_CONF"
    else
        (
            trap '' HUP
            exec "$HUB_BIN" --config "$HUB_CONF" </dev/null >>"$HUB_LOG" 2>&1
        ) &
        echo "$!" > "$HUB_PID"
    fi
    sleep 1
    if pid=$(hub_pid); then
        echo "xiaoai-hub started (pid=$pid, config=$HUB_CONF)"
        return 0
    fi
    rm -f "$HUB_PID"
    echo "xiaoai-hub failed to start (see $HUB_LOG)" >&2
    return 1
}

hub_stop() {
    if pid=$(hub_pid); then
        kill "$pid" 2>/dev/null || true
    fi
    killall xiaoai-hub 2>/dev/null || true
    i=0
    while [ "$i" -lt 6 ]; do
        pidof xiaoai-hub >/dev/null 2>&1 || break
        sleep 1
        i=$((i + 1))
    done
    if pidof xiaoai-hub >/dev/null 2>&1; then
        killall -9 xiaoai-hub 2>/dev/null || true
        sleep 1
    fi
    rm -f "$HUB_PID"
    echo "xiaoai-hub stopped"
}

hub_enable() {
    [ -x "$HUB_BIN" ] || { echo "missing $HUB_BIN" >&2; return 1; }
    rm -f "$HUB_DISABLED"
    hub_start
}

hub_disable() {
    mkdir -p "$DATA_DIR"
    : > "$HUB_DISABLED"
    hub_stop
    echo "xiaoai-hub disabled"
}

hub_status() {
    if [ ! -x "$HUB_BIN" ]; then
        return 0
    fi
    if [ -f "$HUB_DISABLED" ]; then
        echo "xiaoai-hub: disabled (flag=$HUB_DISABLED)"
        return 0
    fi
    if pid=$(hub_pid); then
        rss=$(awk '/VmRSS:/{print $2 " " $3}' "/proc/$pid/status" 2>/dev/null || echo unknown)
        echo "xiaoai-hub running pid=$pid rss=\"$rss\" config=$HUB_CONF"
    else
        echo "xiaoai-hub stopped config=$HUB_CONF"
    fi
}

resolve_usb_audio_dir() {
    if [ -x "$DATA_DIR/usb-audio/usb_audio.sh" ]; then
        echo "$DATA_DIR/usb-audio"
        return 0
    fi
    return 1
}

has_native_usb_audio() {
    [ "$(micocfg_model 2>/dev/null || true)" = "LX06" ] || return 1
    [ -x /usr/bin/usb ] && [ -x /etc/init.d/usb ] && [ -x /bin/setusbconfig ]
}

usb_audio_mipns_has_so() {
    for p in $(pidof mipns-xiaomi 2>/dev/null); do
        if grep -q 'libusbvoip.so' "/proc/$p/maps" 2>/dev/null; then
            return 0
        fi
    done
    return 1
}

usb_audio_native_pid() {
    ps | grep -E '(^| )/usr/bin/usb( |$)' | grep -v grep | awk '{print $1}' | head -n 1 || true
}

usb_audio_enabled() {
    [ "$(micocfg_model 2>/dev/null || true)" = "LX06" ] || return 1
    [ ! -f "$USB_AUDIO_DISABLED" ] || return 1
    resolve_usb_audio_dir >/dev/null 2>&1 || has_native_usb_audio
}

usb_audio_prepare() {
    usb_audio_enabled || return 0
    if u_dir=$(resolve_usb_audio_dir); then
        XIAOAI_USB_DIR="$u_dir" sh "$u_dir/usb_audio.sh" prepare
    fi
}

usb_audio_start() {
    usb_audio_enabled || return 0
    if u_dir=$(resolve_usb_audio_dir); then
        XIAOAI_USB_DIR="$u_dir" sh "$u_dir/usb_audio.sh" start
        return $?
    fi
    if has_native_usb_audio; then
        if ! grep -q '^f_uac2 ' /proc/modules 2>/dev/null; then
            modprobe f_uac2 >/dev/null 2>&1 || insmod /lib/modules/"$(uname -r)"/f_uac2.ko >/dev/null 2>&1 || true
        fi
        if [ "$(cat /sys/kernel/config/usb_gadget/amlogic/UDC 2>/dev/null || true)" != "ff400000.dwc2_a" ]; then
            /bin/setusbconfig start >/dev/null 2>&1 || true
        fi
        /etc/init.d/usb start >/dev/null 2>&1 || true
        if [ -f /usr/lib/libusbvoip.so ] && ! usb_audio_mipns_has_so; then
            "$PNS_INIT" restart >/dev/null 2>&1 || true
        fi
        echo "usb-audio started (native rootfs: /usr/bin/usb, pid=$(usb_audio_native_pid || echo starting))"
    fi
}

usb_audio_stop() {
    if u_dir=$(resolve_usb_audio_dir 2>/dev/null); then
        XIAOAI_USB_DIR="$u_dir" sh "$u_dir/usb_audio.sh" stop
        XIAOAI_USB_DIR="$u_dir" sh "$u_dir/usb_audio.sh" unprepare
        return 0
    fi
    if has_native_usb_audio; then
        /etc/init.d/usb stop >/dev/null 2>&1 || true
        /bin/setusbconfig stop >/dev/null 2>&1 || true
        echo "usb-audio stopped"
    fi
}

usb_audio_enable() {
    [ "$(micocfg_model 2>/dev/null || true)" = "LX06" ] || { echo "usb-audio: only needed on LX06 (OH2P has built-in UAC2)" >&2; return 1; }
    if ! resolve_usb_audio_dir >/dev/null 2>&1 && ! has_native_usb_audio; then
        echo "usb-audio: not installed in rootfs (/usr/bin/usb) or $DATA_DIR/usb-audio" >&2
        return 1
    fi
    rm -f "$USB_AUDIO_DISABLED"
    usb_audio_start
}

usb_audio_disable() {
    mkdir -p "$DATA_DIR"
    : > "$USB_AUDIO_DISABLED"
    usb_audio_stop
    "$PNS_INIT" restart >/dev/null 2>&1 || true
    echo "usb-audio disabled"
}

usb_audio_status() {
    if u_dir=$(resolve_usb_audio_dir 2>/dev/null); then
        XIAOAI_USB_DIR="$u_dir" sh "$u_dir/usb_audio.sh" status
        return 0
    fi
    if has_native_usb_audio; then
        if [ -f "$USB_AUDIO_DISABLED" ]; then
            echo "usb-audio: disabled (flag=$USB_AUDIO_DISABLED)"
        else
            echo "usb-audio: enabled (native rootfs: /usr/bin/usb + /etc/init.d/usb)"
        fi
        echo "  module: $(grep '^f_uac2 ' /proc/modules 2>/dev/null || echo not_loaded)"
        echo "  gadget: $(cat /sys/kernel/config/usb_gadget/amlogic/UDC 2>/dev/null || echo none)"
        pid=$(usb_audio_native_pid)
        echo "  daemon: $([ -n "$pid" ] && echo "running pid=$pid" || echo stopped)"
        echo "  asound: $(grep -q 'pcm.usb_up' /etc/asound.conf 2>/dev/null && echo usb || echo native)"
        echo "  card: $(grep -E 'UAC2Gadget' /proc/asound/cards 2>/dev/null | head -n 1 || echo absent)"
        echo "  ubus: $(ubus list 2>/dev/null | grep -q '^usb_audio$' && echo usb_audio || echo absent)"
        echo "  mic preload: $(usb_audio_mipns_has_so && echo 'active (LX06 6-mic -> usb)' || echo inactive)"
        return 0
    fi
    if [ "$(micocfg_model 2>/dev/null || true)" = "OH2P" ]; then
        echo "usb-audio: native (OH2P built-in)"
    else
        echo "usb-audio: not installed"
    fi
}

ota_hook_enable() {
    hub_url="${1:-}"
    token="${2:-}"
    [ -n "$hub_url" ] || { echo "usage: $0 ota-hook enable <http://hub-ip:8080> [admin_token]" >&2; exit 1; }
    base=$(printf '%s' "$hub_url" | sed 's:/*$::')
    if [ -n "$token" ]; then
        /usr/bin/curl -fsS --connect-timeout 5 --max-time 8 -H "X-Admin-Token: $token" "$base/api/ota/hook-script" -o /data/ota-hook.sh.tmp
    else
        /usr/bin/curl -fsS --connect-timeout 5 --max-time 8 "$base/api/ota/hook-script" -o /data/ota-hook.sh.tmp
    fi
    chmod +x /data/ota-hook.sh.tmp
    mv -f /data/ota-hook.sh.tmp /data/ota-hook.sh
    echo "ota-hook enabled -> /data/ota-hook.sh (hub=$base)"
}

ota_hook_disable() {
    rm -f /data/ota-hook.sh
    echo "ota-hook disabled (native OTA safely blocked)"
}

case "${1:-boot}" in
    boot)
        (
            sleep 8
            usb_audio_prepare
            hook_start
            airplay_start
            # Native rootfs starts UAC2 via kmodloader + S50adbd + S97usb (procd);
            # only invoke usb_audio_start here for legacy /data/xiaoai/usb-audio overlays.
            if resolve_usb_audio_dir >/dev/null 2>&1; then
                usb_audio_start
            fi
            hub_start
        ) >/tmp/xiaoai-boot.log 2>&1 &
        ;;
    start)
        usb_audio_prepare
        hook_start
        airplay_start
        usb_audio_start
        hub_start
        ;;
    stop)
        hub_stop
        usb_audio_stop
        airplay_stop
        hook_stop
        ;;
    restart)
        if hub_pid >/dev/null 2>&1 || hub_enabled; then
            hub_stop
        fi
        if resolve_usb_audio_dir >/dev/null 2>&1; then
            usb_audio_stop
            usb_audio_prepare
        fi
        hook_restart
        airplay_stop
        airplay_start
        if resolve_usb_audio_dir >/dev/null 2>&1; then
            usb_audio_start
        elif has_native_usb_audio && usb_audio_enabled && [ -z "$(usb_audio_native_pid)" ]; then
            usb_audio_start
        fi
        hub_start
        ;;
    status)
        cmd_status
        ;;
    hook)
        case "${2:-status}" in
            start) usb_audio_prepare; hook_start ;;
            stop) hook_stop ;;
            restart) usb_audio_prepare; hook_restart ;;
            status) cmd_status ;;
            *) echo "usage: $0 hook {start|stop|restart|status}" >&2; exit 2 ;;
        esac
        ;;
    usb-audio)
        case "${2:-status}" in
            enable) usb_audio_enable ;;
            disable) usb_audio_disable ;;
            start) usb_audio_start ;;
            stop) usb_audio_stop ;;
            restart) usb_audio_stop; usb_audio_start ;;
            status) usb_audio_status ;;
            *) echo "usage: $0 usb-audio {enable|disable|start|stop|restart|status}" >&2; exit 2 ;;
        esac
        ;;
    ir-fix)
        case "${2:-status}" in
            enable) ir_fix_enable ;;
            disable) ir_fix_disable ;;
            status)
                if ir_fix_enabled; then
                    echo "ir-fix: enabled"
                    check_loaded "miio_helper" "libir_fix.so"
                    check_loaded "mico_ir_agent" "libir_fix.so"
                else
                    echo "ir-fix: disabled"
                fi
                ;;
            *) echo "usage: $0 ir-fix {enable|disable|status}" >&2; exit 2 ;;
        esac
        ;;
    airplay)
        case "${2:-status}" in
            start) airplay_start ;;
            stop) airplay_stop ;;
            restart) airplay_stop; airplay_start ;;
            rename) airplay_rename "${3:-}" ;;
            status) cmd_status ;;
            *) echo "usage: $0 airplay {start|stop|restart|rename <name>|status}" >&2; exit 2 ;;
        esac
        ;;
    hub)
        case "${2:-status}" in
            enable) hub_enable ;;
            disable) hub_disable ;;
            start) hub_start ;;
            stop) hub_stop ;;
            restart) hub_stop; hub_start ;;
            status) hub_status ;;
            *) echo "usage: $0 hub {enable|disable|start|stop|restart|status}" >&2; exit 2 ;;
        esac
        ;;
    ota-hook)
        case "${2:-status}" in
            enable) ota_hook_enable "${3:-}" "${4:-}" ;;
            disable) ota_hook_disable ;;
            status) echo "ota-hook: $([ -x /data/ota-hook.sh ] && echo enabled || echo disabled)" ;;
            *) echo "usage: $0 ota-hook {enable <hub_url> [admin_token]|disable|status}" >&2; exit 2 ;;
        esac
        ;;
    mode)
        m="${2:-}"
        [ "$m" = "native" ] || [ "$m" = "llm" ] || [ "$m" = "llm_audio" ] || { echo "usage: $0 mode {native|llm|llm_audio}" >&2; exit 1; }
        printf '%s\n' "$m" > "$MODE_FILE"
        echo "mode set to $m"
        ;;
    nas)
        addr="${2:-}"
        [ -n "$addr" ] || { echo "usage: $0 nas <ip:port>" >&2; exit 1; }
        printf '%s\n' "$addr" > "$NAS_FILE"
        echo "nas target set to $addr"
        ;;
    *)
        echo "usage: $0 {start|stop|restart|status|hook ...|ir-fix ...|airplay ...|usb-audio ...|ota-hook ...|mode <native|llm|llm_audio>|nas <ip:port>}" >&2
        exit 2
        ;;
esac
