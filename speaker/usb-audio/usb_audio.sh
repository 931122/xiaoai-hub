#!/bin/sh
# Standalone USB Audio Class 2.0 (UAC2) manager for Xiaomi LX06 (kernel 4.9.61).
# Keeps LX06 native 6-mic voice stack (mipns-xiaomi + libxaudio_engine + libmdspeech)
# and redirects VOIP FIFO -> /tmp/dsp_to_usb.fifo via libusbvoip.so while bridging
# UAC2 playback & capture through the OH2P-compatible `usb` daemon.
#
# Usage: usb_audio.sh {boot|prepare|start|stop|restart|status}

set -eu

SELF_DIR=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
USB_DIR="${XIAOAI_USB_DIR:-$SELF_DIR}"
G=/sys/kernel/config/usb_gadget/amlogic
UDC_NAME=ff400000.dwc2_a
ASOUND=/etc/asound.conf
PNS_INIT=/etc/init.d/pns
RUNTIME_DIR=/tmp/xiaoai-bridge
DISABLED_FLAG=/data/xiaoai/usb_audio.disabled

is_lx06() {
    [ "$(micocfg_model 2>/dev/null || true)" = "LX06" ]
}

is_mounted() {
    awk -v t="$1" '$2 == t { f=1 } END { exit !f }' /proc/mounts
}

usb_daemon_pid() {
    ps | grep -E "(^| )$USB_DIR/usb( |$)" | grep -v grep | awk '{print $1}' | head -n 1 || true
}

is_running() {
    [ -n "$(usb_daemon_pid)" ]
}

mipns_has_voip_so() {
    for p in $(pidof mipns-xiaomi 2>/dev/null); do
        if grep -q 'libusbvoip.so' "/proc/$p/maps" 2>/dev/null; then
            return 0
        fi
    done
    return 1
}

prepare() {
    is_lx06 || return 0
    [ -f "$USB_DIR/libusbvoip.so" ] || return 0
    [ -f "$PNS_INIT" ] || return 0

    # If firmware rootfs already patched /etc/init.d/pns with libusbvoip.so, no bind-mount needed.
    if grep -q 'libusbvoip.so' "$PNS_INIT" 2>/dev/null; then
        return 0
    fi
    if is_mounted "$PNS_INIT"; then
        return 0
    fi

    mkdir -p "$RUNTIME_DIR"
    patched="$RUNTIME_DIR/pns.init"
    awk -v so="$USB_DIR/libusbvoip.so" '
        index($0, "procd_set_param command /usr/bin/mipns-xiaomi") > 0 {
            print
            print "    [ -f " so " ] && procd_set_param env LD_PRELOAD=" so
            next
        }
        { print }
    ' "$PNS_INIT" > "$patched"
    chmod +x "$patched"
    mount -o bind "$patched" "$PNS_INIT"
}

unprepare() {
    if is_mounted "$PNS_INIT"; then
        umount "$PNS_INIT" 2>/dev/null || true
    fi
}

start() {
    if ! is_lx06; then
        echo "usb-audio: skipped (model=$(micocfg_model 2>/dev/null || echo unknown), only needed on LX06)"
        return 0
    fi
    [ -f "$USB_DIR/f_uac2.ko" ] || { echo "usb-audio: missing $USB_DIR/f_uac2.ko" >&2; return 1; }
    [ -x "$USB_DIR/usb" ] || { echo "usb-audio: missing $USB_DIR/usb" >&2; return 1; }

    prepare

    if ! grep -q '^f_uac2 ' /proc/modules 2>/dev/null; then
        insmod "$USB_DIR/f_uac2.ko" || { echo "usb-audio: insmod f_uac2.ko failed" >&2; return 1; }
    fi
    if ! grep -q ' /sys/kernel/config ' /proc/mounts 2>/dev/null; then
        mount -t configfs none /sys/kernel/config 2>/dev/null || true
    fi

    if [ ! -d "$G" ]; then
        sh "$USB_DIR/setusbconfig" start >/dev/null 2>&1 || true
    else
        if [ ! -d "$G/configs/amlogic.1" ]; then
            mkdir -p "$G/configs/amlogic.1/strings/0x409" 2>/dev/null || true
            echo uac2 > "$G/configs/amlogic.1/strings/0x409/configuration" 2>/dev/null || true
        fi
        if [ ! -d "$G/functions/uac2.uac" ]; then
            mkdir -p "$G/functions/uac2.uac" 2>/dev/null || true
        fi
        if [ ! -L "$G/configs/amlogic.1/uac2.uac" ]; then
            (cd "$G" && ln -s functions/uac2.uac configs/amlogic.1) 2>/dev/null || true
        fi
        if [ "$(cat "$G/UDC" 2>/dev/null || true)" != "$UDC_NAME" ]; then
            echo "$UDC_NAME" > "$G/UDC"
        fi
    fi

    if [ -f "$USB_DIR/asound.conf" ] && ! grep -q 'pcm.usb_up' "$ASOUND" 2>/dev/null; then
        mount -o bind "$USB_DIR/asound.conf" "$ASOUND"
    fi

    if ! is_running; then
        "$USB_DIR/usb" >/dev/null 2>&1 &
        sleep 1
    fi

    if [ -f "$USB_DIR/libusbvoip.so" ] && ! mipns_has_voip_so; then
        "$PNS_INIT" restart >/dev/null 2>&1 || true
    fi

    echo "usb-audio started (dir=$USB_DIR, pid=$(usb_daemon_pid || echo unknown))"
}

stop() {
    for p in $(ps | grep -E "(^| )(/data/xiaoai/usb-audio|/data/xiaoai_usb|/usr/bin)/usb( |$)" | grep -v grep | awk '{print $1}'); do
        kill "$p" 2>/dev/null || true
    done
    sleep 1
    for p in $(ps | grep -E "(^| )(/data/xiaoai/usb-audio|/data/xiaoai_usb|/usr/bin)/usb( |$)" | grep -v grep | awk '{print $1}'); do
        kill -9 "$p" 2>/dev/null || true
    done
    if is_mounted "$ASOUND"; then
        umount "$ASOUND" 2>/dev/null || true
    fi
    if [ -d "$G" ]; then
        echo "none" > "$G/UDC" 2>/dev/null || true
        rm -f "$G/configs/amlogic.1/uac2.uac" 2>/dev/null || true
        rmdir "$G/functions/uac2.uac" 2>/dev/null || true
    fi
    echo "usb-audio stopped"
}

status() {
    model=$(micocfg_model 2>/dev/null || echo unknown)
    if [ "$model" != "LX06" ]; then
        echo "usb-audio: native ($model built-in)"
        return 0
    fi
    if [ -f "$DISABLED_FLAG" ]; then
        echo "usb-audio: disabled (flag=$DISABLED_FLAG)"
    else
        echo "usb-audio: enabled (dir=$USB_DIR)"
    fi
    echo "  module: $(grep '^f_uac2 ' /proc/modules 2>/dev/null || echo not_loaded)"
    echo "  gadget: $(cat "$G/UDC" 2>/dev/null || echo none)"
    pid=$(usb_daemon_pid)
    echo "  daemon: $([ -n "$pid" ] && echo "running pid=$pid" || echo stopped)"
    echo "  asound: $(grep -q 'pcm.usb_up' "$ASOUND" 2>/dev/null && echo usb || echo native)"
    echo "  card: $(grep -E 'UAC2Gadget' /proc/asound/cards 2>/dev/null | head -n 1 || echo absent)"
    echo "  ubus: $(ubus list 2>/dev/null | grep -q '^usb_audio$' && echo usb_audio || echo absent)"
    echo "  mic preload: $(mipns_has_voip_so && echo 'active (LX06 6-mic -> usb)' || echo inactive)"
}

case "${1:-status}" in
    boot)
        [ -f "$DISABLED_FLAG" ] && exit 0
        sleep 8
        start
        ;;
    prepare) prepare ;;
    unprepare) unprepare ;;
    start) start ;;
    stop) stop ;;
    restart) stop; start ;;
    status) status ;;
    *) echo "usage: $0 {boot|prepare|unprepare|start|stop|restart|status}" >&2; exit 2 ;;
esac
