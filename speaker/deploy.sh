#!/usr/bin/env bash
# Deploy unified /data/init.sh + /data/xiaoai/{libxiaoai_bridge.so,libir_fix.so,shairport-sync,shairport-sync.conf}
# plus LX06 USB Audio Class 2.0 extension (/data/xiaoai/usb-audio/*, auto-detected by micocfg_model)
# to any patched Xiaomi LX06 or OH2P speaker.
# Usage: ./speaker/deploy.sh [SPEAKER_IP] [AIRPLAY_DISPLAY_NAME]
set -euo pipefail

SPEAKER_IP="${1:-10.0.0.54}"
AIRPLAY_NAME="${2:-}"
SPEAKER_DIR="$(cd "$(dirname "$0")" && pwd)"
REPO_ROOT="$(cd "$SPEAKER_DIR/.." && pwd)"
ENV_FILE="$REPO_ROOT/firmware/patcher/.env"

SSH_PASS="${SSH_PASSWORD:-}"
if [ -z "$SSH_PASS" ] && [ -f "$ENV_FILE" ]; then
    if [ -f "$REPO_ROOT/firmware/patcher/src/hub-bin.sh" ]; then
        # shellcheck source=../firmware/patcher/src/hub-bin.sh
        source "$REPO_ROOT/firmware/patcher/src/hub-bin.sh"
        if HUB_BIN=$(resolve_xiaoai_hub_bin 2>/dev/null); then
            SSH_PASS=$("$HUB_BIN" fw ssh-password get --env-file "$ENV_FILE")
        fi
    fi
    if [ -z "$SSH_PASS" ]; then
        SSH_PASS=$(awk -F= '/^[[:space:]]*(export[[:space:]]+)?SSH_PASSWORD[[:space:]]*=/{sub(/^[^=]*=/,""); gsub(/^[[:space:]]+|[[:space:]]+$|\r$/,""); gsub(/^["'\'']|["'\'']$/,""); print; exit}' "$ENV_FILE")
    fi
fi
export SSH_PASS="${SSH_PASS:-open-xiaoai}"
export SPEAKER_IP
export AIRPLAY_NAME
export SPEAKER_DIR
export HOOK_DIR="$SPEAKER_DIR/hook"
export AIRPLAY_DIR="$SPEAKER_DIR/airplay"
export USB_AUDIO_DIR="$SPEAKER_DIR/usb-audio"

has_zig() {
    if [ -n "${ZIG_BIN:-}" ] && [ -x "${ZIG_BIN}" ]; then
        return 0
    fi
    if [ -x "$REPO_ROOT/.toolchain/zig-macos-x86_64-0.14.0/zig" ]; then
        return 0
    fi
    command -v zig >/dev/null 2>&1
}

if [ -x "$HOOK_DIR/build.sh" ] && { has_zig || [ ! -f "$HOOK_DIR/libxiaoai_bridge.so" ] || [ ! -f "$HOOK_DIR/libir_fix.so" ]; }; then
    "$HOOK_DIR/build.sh"
elif [ ! -f "$HOOK_DIR/libxiaoai_bridge.so" ] || [ ! -f "$HOOK_DIR/libir_fix.so" ]; then
    echo "Missing prebuilt $HOOK_DIR/libxiaoai_bridge.so or libir_fix.so (and Zig/build.sh unavailable)" >&2
    exit 1
fi
if [ ! -x "$AIRPLAY_DIR/shairport-sync" ]; then
    "$AIRPLAY_DIR/build.sh"
fi
if [ -x "$USB_AUDIO_DIR/build.sh" ] && { has_zig || [ ! -f "$USB_AUDIO_DIR/libusbvoip.so" ]; }; then
    "$USB_AUDIO_DIR/build.sh"
fi

USB_CORE_FILES="f_uac2.ko usb libusbvoip.so setusbconfig"
LOCAL_USB_HASH=""
if [ -f "$USB_AUDIO_DIR/f_uac2.ko" ] && [ -f "$USB_AUDIO_DIR/usb" ] && [ -f "$USB_AUDIO_DIR/libusbvoip.so" ]; then
    LOCAL_USB_HASH=$(
        for f in $USB_CORE_FILES; do
            if command -v md5sum >/dev/null 2>&1; then
                md5sum "$USB_AUDIO_DIR/$f" | awk '{print $1}'
            else
                md5 -q "$USB_AUDIO_DIR/$f"
            fi
        done | paste -sd ':' -
    )
fi
export LOCAL_USB_HASH

PROBE_OUT=$(/usr/bin/expect <<'EXPECT_EOF' | tr -d '\r'
set timeout 25
log_user 0
set pass $env(SSH_PASS)
set ip $env(SPEAKER_IP)
spawn ssh -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null -o HostKeyAlgorithms=+ssh-rsa -o PubkeyAcceptedAlgorithms=+ssh-rsa root@$ip {
mkdir -p /data/xiaoai
killall shairport-sync 2>/dev/null || true
echo "MODEL=$(micocfg_model 2>/dev/null || echo UNKNOWN)"
kver=$(uname -r 2>/dev/null || echo 4.9.61)
if [ -x /usr/bin/usb ] && [ -x /etc/init.d/usb ] && [ -x /bin/setusbconfig ] && [ -f "/lib/modules/$kver/f_uac2.ko" ] && grep -q 'pcm.usb_up' /etc/asound.conf 2>/dev/null; then
  h1=$(md5sum "/lib/modules/$kver/f_uac2.ko" 2>/dev/null | awk '{print $1}')
  h2=$(md5sum /usr/bin/usb 2>/dev/null | awk '{print $1}')
  h3=$(md5sum /usr/lib/libusbvoip.so 2>/dev/null | awk '{print $1}')
  h4=$(md5sum /bin/setusbconfig 2>/dev/null | awk '{print $1}')
  echo "ROOTFS_USB_HASH=${h1:-missing}:${h2:-missing}:${h3:-missing}:${h4:-missing}"
else
  echo "ROOTFS_USB_HASH="
fi
}
log_user 1
expect {
  "password:" { log_user 0; send "$pass\r"; log_user 1; exp_continue }
  eof
}
EXPECT_EOF
)
TARGET_MODEL=$(printf '%s\n' "$PROBE_OUT" | awk '/^MODEL=/{sub(/^MODEL=/,""); print; exit}')
ROOTFS_USB_HASH=$(printf '%s\n' "$PROBE_OUT" | awk '/^ROOTFS_USB_HASH=/{sub(/^ROOTFS_USB_HASH=/,""); print; exit}')
export TARGET_MODEL="${TARGET_MODEL:-UNKNOWN}"
USB_SYNC_MODE="skip"
if [ "$TARGET_MODEL" = "LX06" ] && [ -n "$LOCAL_USB_HASH" ]; then
    if [ "${FORCE_DATA_USB:-0}" != "1" ] && [ -n "$ROOTFS_USB_HASH" ] && [ "$ROOTFS_USB_HASH" = "$LOCAL_USB_HASH" ]; then
        USB_SYNC_MODE="rootfs"
    else
        USB_SYNC_MODE="data"
    fi
fi
export USB_SYNC_MODE
echo "=== Detected target model: $TARGET_MODEL ($SPEAKER_IP, usb-audio=$USB_SYNC_MODE) ==="

/usr/bin/expect <<'EXPECT_EOF'
set timeout 45
log_user 1
set pass $env(SSH_PASS)
set ip $env(SPEAKER_IP)
set spdir $env(SPEAKER_DIR)
set hdir $env(HOOK_DIR)
set apdir $env(AIRPLAY_DIR)
set udir $env(USB_AUDIO_DIR)
set model $env(TARGET_MODEL)
set usbmode $env(USB_SYNC_MODE)

spawn scp -O -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null -o HostKeyAlgorithms=+ssh-rsa -o PubkeyAcceptedAlgorithms=+ssh-rsa $spdir/init.sh root@$ip:/data/init.sh.new
expect {
  "password:" { send "$pass\r"; exp_continue }
  eof
}
spawn scp -O -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null -o HostKeyAlgorithms=+ssh-rsa -o PubkeyAcceptedAlgorithms=+ssh-rsa $hdir/libxiaoai_bridge.so root@$ip:/data/xiaoai/libxiaoai_bridge.so.new
expect {
  "password:" { send "$pass\r"; exp_continue }
  eof
}
spawn scp -O -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null -o HostKeyAlgorithms=+ssh-rsa -o PubkeyAcceptedAlgorithms=+ssh-rsa $hdir/libir_fix.so root@$ip:/data/xiaoai/libir_fix.so.new
expect {
  "password:" { send "$pass\r"; exp_continue }
  eof
}
spawn scp -O -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null -o HostKeyAlgorithms=+ssh-rsa -o PubkeyAcceptedAlgorithms=+ssh-rsa $apdir/shairport-sync root@$ip:/data/xiaoai/shairport-sync.new
expect {
  "password:" { send "$pass\r"; exp_continue }
  eof
}
spawn scp -O -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null -o HostKeyAlgorithms=+ssh-rsa -o PubkeyAcceptedAlgorithms=+ssh-rsa $apdir/shairport-sync.conf root@$ip:/tmp/shairport-sync.conf.new
expect {
  "password:" { send "$pass\r"; exp_continue }
  eof
}

if {$usbmode eq "data" && [file exists "$udir/f_uac2.ko"] && [file exists "$udir/usb"]} {
  spawn ssh -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null -o HostKeyAlgorithms=+ssh-rsa -o PubkeyAcceptedAlgorithms=+ssh-rsa root@$ip "mkdir -p /data/xiaoai/usb-audio"
  expect {
    "password:" { send "$pass\r"; exp_continue }
    eof
  }
  foreach fname {f_uac2.ko usb libusbvoip.so asound.conf setusbconfig usb_audio.sh} {
    spawn scp -O -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null -o HostKeyAlgorithms=+ssh-rsa -o PubkeyAcceptedAlgorithms=+ssh-rsa $udir/$fname root@$ip:/data/xiaoai/usb-audio/$fname.new
    expect {
      "password:" { send "$pass\r"; exp_continue }
      eof
    }
  }
}
EXPECT_EOF

/usr/bin/expect <<'EXPECT_EOF'
set timeout 60
log_user 1
set pass $env(SSH_PASS)
set ip $env(SPEAKER_IP)
set apname $env(AIRPLAY_NAME)
set model $env(TARGET_MODEL)
set usbmode $env(USB_SYNC_MODE)
regsub -all {'} $apname {'\''} safe_apname
set script "APNAME='$safe_apname'\nTARGET_MODEL='$model'\nUSB_SYNC_MODE='$usbmode'\n"
append script {
# Release any legacy /data/xiaoai_usb mounts/processes before migrating to /data/xiaoai/usb-audio.
if [ -d /data/xiaoai_usb ]; then
  [ -x /data/xiaoai_usb/usb_audio.sh ] && /data/xiaoai_usb/usb_audio.sh stop >/dev/null 2>&1 || true
  umount /etc/init.d/pns 2>/dev/null || true
  umount /etc/asound.conf 2>/dev/null || true
fi

# Atomic same-FS rename so live mmap'd .so inodes are never overwritten in place.
chmod +x /data/init.sh.new /data/xiaoai/libxiaoai_bridge.so.new /data/xiaoai/libir_fix.so.new /data/xiaoai/shairport-sync.new
mv -f /data/init.sh.new /data/init.sh
mv -f /data/xiaoai/libxiaoai_bridge.so.new /data/xiaoai/libxiaoai_bridge.so
mv -f /data/xiaoai/libir_fix.so.new /data/xiaoai/libir_fix.so
mv -f /data/xiaoai/shairport-sync.new /data/xiaoai/shairport-sync
if [ ! -f /data/xiaoai/shairport-sync.conf ]; then
  mv /tmp/shairport-sync.conf.new /data/xiaoai/shairport-sync.conf
else
  rm -f /tmp/shairport-sync.conf.new
fi

if [ "$USB_SYNC_MODE" = "data" ] && [ -f /data/xiaoai/usb-audio/usb.new ]; then
  chmod 755 /data/xiaoai/usb-audio/usb.new /data/xiaoai/usb-audio/libusbvoip.so.new /data/xiaoai/usb-audio/setusbconfig.new /data/xiaoai/usb-audio/usb_audio.sh.new
  chmod 644 /data/xiaoai/usb-audio/f_uac2.ko.new /data/xiaoai/usb-audio/asound.conf.new
  for f in f_uac2.ko usb libusbvoip.so asound.conf setusbconfig usb_audio.sh; do
    mv -f "/data/xiaoai/usb-audio/$f.new" "/data/xiaoai/usb-audio/$f"
  done
elif [ "$USB_SYNC_MODE" = "rootfs" ] && [ -d /data/xiaoai/usb-audio ]; then
  /data/init.sh usb-audio stop >/dev/null 2>&1 || true
  rm -rf /data/xiaoai/usb-audio
fi

if [ -n "$APNAME" ]; then
  /data/init.sh airplay rename "$APNAME"
fi
/data/init.sh restart
rm -rf /data/xiaoai-hook /data/xiaoai-airplay /data/xiaoai_usb /data/init.sh.bak_usb
sleep 2
/data/init.sh status
ls -la /data/init.sh /data/xiaoai/
[ -d /data/xiaoai/usb-audio ] && ls -la /data/xiaoai/usb-audio/
df -h /data
}
spawn ssh -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null -o HostKeyAlgorithms=+ssh-rsa -o PubkeyAcceptedAlgorithms=+ssh-rsa root@$ip $script
expect {
  "password:" { send "$pass\r"; exp_continue }
  eof
}
EXPECT_EOF
