#!/usr/bin/env bash
# LX06-only firmware patch: installs USB Audio Class 2.0 (UAC2) directly into
# the native OH2P/OpenWrt rootfs layout (no custom directory, no rc.local hack,
# no /etc/asound.conf bind-mount):
#   - /lib/modules/<kver>/f_uac2.ko + /etc/modules.d/35-f-uac2 (kmodloader autoload)
#   - /bin/setusbconfig + /etc/init.d/adbd (S50adbd -> /bin/setusbconfig boot &)
#   - /usr/bin/usb + /etc/init.d/usb + /etc/rc.d/S97usb (procd supervised daemon)
#   - /usr/lib/libusbvoip.so + /etc/init.d/pns (LD_PRELOAD for 6-mic denoised mic)
#   - /etc/asound.conf & /etc/asound.conf.dts (append pcm.usb_up / pcm.CaptureUsbDown)
# Applied automatically by firmware/patcher/src/patch.sh when MODEL == LX06.
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/../../../.." && pwd)"
USB_SRC="$REPO_ROOT/speaker/usb-audio"

if [ ! -f "$USB_SRC/f_uac2.ko" ] || [ ! -f "$USB_SRC/usb" ] || [ ! -f "$USB_SRC/libusbvoip.so" ]; then
    echo "⚠️ 未找到 speaker/usb-audio 资产，跳过 LX06 USB Audio 固件内置"
    exit 0
fi

# Note: patch.sh invokes us with PWD = $WORK_DIR/squashfs-root

# 1. Kernel module + OpenWrt kmodloader autoload (same standard path as stock modules)
MOD_DIR=""
if [ -d "./lib/modules" ]; then
    MOD_DIR=$(find "./lib/modules" -maxdepth 1 -mindepth 1 -type d | sort | head -n 1 || true)
fi
if [ -z "$MOD_DIR" ]; then
    MOD_DIR="./lib/modules/4.9.61"
fi
mkdir -p "$MOD_DIR" "./etc/modules.d"
cp -f "$USB_SRC/f_uac2.ko" "$MOD_DIR/f_uac2.ko"
chmod 644 "$MOD_DIR/f_uac2.ko"
printf 'f_uac2\n' > "./etc/modules.d/35-f-uac2"
chmod 644 "./etc/modules.d/35-f-uac2"

# 2. OH2P native /bin/setusbconfig + /etc/init.d/adbd (S50adbd)
mkdir -p "./bin" "./etc/init.d" "./etc/rc.d"
cp -f "$USB_SRC/setusbconfig" "./bin/setusbconfig"
chmod 755 "./bin/setusbconfig"

cat > "./etc/init.d/adbd" <<'EOF'
#!/bin/sh /etc/rc.common

START=50

start(){
	[ -f /data/xiaoai/usb_audio.disabled ] && return 0
	/bin/setusbconfig boot &
}
EOF
chmod 755 "./etc/init.d/adbd"
ln -sf "../init.d/adbd" "./etc/rc.d/S50adbd"

# 3. OH2P native /usr/bin/usb + procd /etc/init.d/usb (S97usb)
mkdir -p "./usr/bin"
cp -f "$USB_SRC/usb" "./usr/bin/usb"
chmod 755 "./usr/bin/usb"

cat > "./etc/init.d/usb" <<'EOF'
#!/bin/sh /etc/rc.common

START=97
USE_PROCD=1
DEBUG=0

start_service() {
    [ -f /data/xiaoai/usb_audio.disabled ] && return 0
    ubus -t 10 wait_for voip
    procd_open_instance
    procd_set_param command /usr/bin/usb
    procd_set_param stdout 0
    procd_set_param stderr 0
    procd_set_param respawn 3600 5 0
    procd_close_instance
}

stop_service() {
    procd_kill "usb"
    for p in $(ps | grep -E "(^| )/usr/bin/usb( |$)" | grep -v grep | awk '{print $1}'); do
        kill -9 "$p" 2>/dev/null || true
    done
}
EOF
chmod 755 "./etc/init.d/usb"
ln -sf "../init.d/usb" "./etc/rc.d/S97usb"

# 4. /usr/lib/libusbvoip.so + /etc/init.d/pns LD_PRELOAD (keeps LX06 native 6-mic stack)
mkdir -p "./usr/lib"
cp -f "$USB_SRC/libusbvoip.so" "./usr/lib/libusbvoip.so"
chmod 755 "./usr/lib/libusbvoip.so"

if [ -f "./etc/init.d/pns" ] && ! grep -q "libusbvoip.so" "./etc/init.d/pns"; then
    awk '
        index($0, "procd_set_param command /usr/bin/mipns-xiaomi") > 0 {
            print
            print "    if [ ! -f /data/xiaoai/usb_audio.disabled ]; then"
            print "        if [ -f /data/xiaoai/usb-audio/libusbvoip.so ]; then"
            print "            procd_set_param env LD_PRELOAD=/data/xiaoai/usb-audio/libusbvoip.so"
            print "        elif [ -f /usr/lib/libusbvoip.so ]; then"
            print "            procd_set_param env LD_PRELOAD=/usr/lib/libusbvoip.so"
            print "        fi"
            print "    fi"
            next
        }
        { print }
    ' "./etc/init.d/pns" > "./etc/init.d/pns.tmp"
    chmod 755 "./etc/init.d/pns.tmp"
    mv -f "./etc/init.d/pns.tmp" "./etc/init.d/pns"
fi

# 5. Append pcm.usb_up & pcm.CaptureUsbDown directly into /etc/asound.conf and /etc/asound.conf.dts
#    (preserves native dtsaudio routing in asound.conf.dts, zero bind-mount required)
append_asound_usb() {
    local cfg="$1"
    [ -f "$cfg" ] || return 0
    if grep -q "pcm.usb_up" "$cfg"; then
        return 0
    fi
    cat >> "$cfg" <<'EOF'

pcm.usb_up {
    type plug
    slave {
        pcm "hw:UAC2Gadget"
        rate 48000
        format S16_LE
        channels 2
    }
}

pcm.CaptureUsbDown {
    type plug
    slave.pcm {
        type dsnoop
        ipc_key 3333
        ipc_perm 0666
        slave {
            pcm "hw:UAC2Gadget"
            rate 48000
            format S16_LE
            channels 2
            period_size 480
            periods 8
        }
    }
}
EOF
}

append_asound_usb "./etc/asound.conf"
append_asound_usb "./etc/asound.conf.dts"

echo "✅ 已按 OH2P 原厂目录结构为 LX06 固件内置 USB Audio Class 2.0 (/usr/bin/usb, /bin/setusbconfig, /etc/init.d/usb, /lib/modules/*/f_uac2.ko, /usr/lib/libusbvoip.so)"
