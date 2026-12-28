#!/usr/bin/env bash

set -eo pipefail

BASE_DIR=$(pwd)
WORK_DIR=$BASE_DIR/temp
source "$BASE_DIR/src/hub-bin.sh"
HUB_BIN="$(resolve_xiaoai_hub_bin)"

FIRMWARE=$(basename "$(ls "$BASE_DIR"/assets/*.bin 2>/dev/null | head -n 1)" .bin)

if [ -z "$FIRMWARE" ] || [ ! -f "$BASE_DIR/assets/$FIRMWARE.bin" ]; then
    echo "❌ 固件文件不存在，请先下载固件到：$BASE_DIR/assets/"
    exit 1
fi

rm -rf "$WORK_DIR" && mkdir -pv "$WORK_DIR" && cd "$WORK_DIR"

"$HUB_BIN" fw extract "$BASE_DIR/assets/$FIRMWARE.bin" -d "$WORK_DIR/$FIRMWARE"

ln -sf "$WORK_DIR/$FIRMWARE/root.squashfs" "$WORK_DIR/root.squashfs"

# 非 root 运行时 unsquashfs 无法创建 dev/console 字符设备会返回 2；
# squashfs.sh 会通过 -p 参数重新补回 dev/console，因此这里放行该情况。
set +e
unsquashfs "$WORK_DIR/root.squashfs"
UNSQUASH_RC=$?
set -e
if [ "$UNSQUASH_RC" -ne 0 ] && [ ! -f "$WORK_DIR/squashfs-root/etc/shadow" ]; then
    echo "❌ unsquashfs 解包失败 (exit $UNSQUASH_RC)"
    exit "$UNSQUASH_RC"
fi
