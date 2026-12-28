#!/usr/bin/env bash
# Cross-compile libusbvoip.so (ARMv7 Cortex-A7 / glibc 2.25) for LX06 USB Audio Class 2.0
# and verify bundled f_uac2.ko (AArch64 kernel 4.9.61) & OH2P usb daemon binary.
set -euo pipefail

USB_DIR="$(cd "$(dirname "$0")" && pwd)"
REPO_ROOT="$(cd "$USB_DIR/../.." && pwd)"
cd "$USB_DIR"

ZIG="${ZIG_BIN:-$REPO_ROOT/.toolchain/zig-macos-x86_64-0.14.0/zig}"
if [ ! -x "$ZIG" ]; then
    ZIG="$(command -v zig || true)"
fi
[ -x "$ZIG" ] || { echo "zig not found; set ZIG_BIN or install zig 0.14+" >&2; exit 1; }

"$ZIG" cc \
    -target arm-linux-gnueabihf.2.25 \
    -mcpu=cortex_a7 \
    -shared -fPIC -Os -s \
    -ffunction-sections -fdata-sections \
    -Wl,--gc-sections \
    -Wl,-z,max-page-size=4096 \
    -Wl,--version-script=libusbvoip.map \
    -Wall -Wextra \
    -o libusbvoip.so \
    libusbvoip.c \
    -ldl 2>&1 | grep -v "unused during compilation" || true

for req in f_uac2.ko usb asound.conf setusbconfig usb_audio.sh libusbvoip.so; do
    [ -f "$USB_DIR/$req" ] || { echo "missing required USB audio asset: $req" >&2; exit 1; }
done
chmod 755 "$USB_DIR/usb" "$USB_DIR/setusbconfig" "$USB_DIR/usb_audio.sh" "$USB_DIR/libusbvoip.so"

ls -lh f_uac2.ko usb libusbvoip.so asound.conf setusbconfig usb_audio.sh
