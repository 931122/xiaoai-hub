#!/usr/bin/env bash
set -euo pipefail

HOOK_DIR="$(cd "$(dirname "$0")" && pwd)"
REPO_ROOT="$(cd "$HOOK_DIR/../.." && pwd)"
cd "$HOOK_DIR"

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
    -Wl,--version-script=exports.map \
    -Wall -Wextra \
    -o libxiaoai_bridge.so \
    xiaoai_bridge.c \
    -ldl -lpthread 2>&1 | grep -v "unused during compilation" || true

"$ZIG" cc \
    -target arm-linux-gnueabihf.2.25 \
    -mcpu=cortex_a7 \
    -shared -fPIC -Os -s \
    -ffunction-sections -fdata-sections \
    -Wl,--gc-sections \
    -Wl,-z,max-page-size=4096 \
    -Wl,--version-script=ir_fix.map \
    -Wall -Wextra \
    -o libir_fix.so \
    ir_fix.c \
    -ldl 2>&1 | grep -v "unused during compilation" || true

ls -lh libxiaoai_bridge.so libir_fix.so
if command -v llvm-nm >/dev/null 2>&1; then
    NM_BIN="llvm-nm"
elif [ -x /usr/local/opt/llvm/bin/llvm-nm ]; then
    NM_BIN="/usr/local/opt/llvm/bin/llvm-nm"
else
    NM_BIN=""
fi
if [ -n "$NM_BIN" ]; then
    echo "=== libxiaoai_bridge.so exports ==="
    "$NM_BIN" -D --defined-only libxiaoai_bridge.so
    echo "=== libir_fix.so exports ==="
    "$NM_BIN" -D --defined-only libir_fix.so
fi
