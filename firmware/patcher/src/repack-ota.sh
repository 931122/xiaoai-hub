#!/usr/bin/env bash

set -eo pipefail

BASE_DIR=$(pwd)
INPUT_BIN="${1:-}"
OUTPUT_DIR="${2:-}"

if [ -z "$INPUT_BIN" ] || [ ! -f "$INPUT_BIN" ]; then
    echo "用法: bash src/repack-ota.sh <firmware.bin> [output_dir]"
    echo "说明: 解包指定小米 OTA .bin 固件，应用补丁并重新打包为 root-patched.squashfs（同时输出配套 boot.img(.encrypt)）"
    exit 1
fi

source "$BASE_DIR/src/hub-bin.sh"
HUB_BIN="$(resolve_xiaoai_hub_bin)"
export XIAOAI_HUB_BIN="$HUB_BIN"

INPUT_BIN="$(cd "$(dirname "$INPUT_BIN")" && pwd)/$(basename "$INPUT_BIN")"
FIRMWARE="$(basename "$INPUT_BIN" .bin)"
CUSTOM_OUTPUT=0

if [ -z "$OUTPUT_DIR" ]; then
    OUTPUT_DIR="$BASE_DIR/assets/$FIRMWARE"
else
    CUSTOM_OUTPUT=1
    mkdir -p "$OUTPUT_DIR"
    OUTPUT_DIR="$(cd "$OUTPUT_DIR" && pwd)"
fi

mkdir -p "$BASE_DIR/assets"
DEST_BIN="$BASE_DIR/assets/$FIRMWARE.bin"
COPIED_BIN=0
if [ "$INPUT_BIN" != "$DEST_BIN" ]; then
    cp -f "$INPUT_BIN" "$DEST_BIN"
    COPIED_BIN=1
fi

cleanup() {
    if [ "$CUSTOM_OUTPUT" = "1" ]; then
        rm -rf "$BASE_DIR/temp" "$BASE_DIR/assets/$FIRMWARE"
        if [ "$COPIED_BIN" = "1" ]; then
            rm -f "$DEST_BIN"
        fi
    fi
}
trap cleanup EXIT

# 从 firmware.bin 中提取 mico_version 判断机型与版本
# 使用 -i 跳过文件名 MD5 后缀比对（仍完整校验魔数、签名长度与整包 CRC32），兼容音箱上传的 mico_ota.bin
WORK_DIR="$BASE_DIR/temp"
rm -rf "$WORK_DIR" && mkdir -pv "$WORK_DIR"
"$HUB_BIN" fw extract -i "$DEST_BIN" -d "$WORK_DIR/$FIRMWARE"

MODEL=$(grep -E "option HARDWARE" "$WORK_DIR/$FIRMWARE/mico_version" | awk -F"'" '{print $2}' | tr '[:lower:]' '[:upper:]')
VERSION=$(grep -E "option ROM" "$WORK_DIR/$FIRMWARE/mico_version" | awk -F"'" '{print $2}')

if [ -z "$MODEL" ]; then
    echo "无法从 mico_version 读取机型" >&2
    exit 1
fi

printf "%s" "$MODEL" > "$BASE_DIR/assets/.model"
printf "%s" "$VERSION" > "$BASE_DIR/assets/.version"
echo "识别到固件: 机型=$MODEL 版本=$VERSION"

# 解包 root.squashfs（放行非 root 跳过 dev/console 返回 2）
cd "$WORK_DIR"
ln -sf "$WORK_DIR/$FIRMWARE/root.squashfs" "$WORK_DIR/root.squashfs"
set +e
unsquashfs "$WORK_DIR/root.squashfs"
UNSQUASH_RC=$?
set -e
if [ "$UNSQUASH_RC" -ne 0 ] && [ ! -f "$WORK_DIR/squashfs-root/etc/shadow" ]; then
    echo "unsquashfs 解包失败 (exit $UNSQUASH_RC)" >&2
    exit "$UNSQUASH_RC"
fi

# 应用补丁并重新打包
cd "$BASE_DIR"
bash "$BASE_DIR/src/patch.sh"
FIRMWARE="$FIRMWARE" bash "$BASE_DIR/src/squashfs.sh"

# 如果指定了自定义输出目录，把关键产物和元信息复制过去
if [ "$CUSTOM_OUTPUT" = "1" ]; then
    mkdir -p "$OUTPUT_DIR"
    cp -f "$BASE_DIR/assets/$FIRMWARE/root-patched.squashfs" "$OUTPUT_DIR/root-patched.squashfs"
    if [ -f "$BASE_DIR/assets/$FIRMWARE/boot.img.encrypt" ]; then
        cp -f "$BASE_DIR/assets/$FIRMWARE/boot.img.encrypt" "$OUTPUT_DIR/boot.img.encrypt"
    elif [ -f "$BASE_DIR/assets/$FIRMWARE/boot.img" ]; then
        cp -f "$BASE_DIR/assets/$FIRMWARE/boot.img" "$OUTPUT_DIR/boot.img"
    fi
    if [ -f "$BASE_DIR/assets/$FIRMWARE/mico_version" ]; then
        cp -f "$BASE_DIR/assets/$FIRMWARE/mico_version" "$OUTPUT_DIR/mico_version"
    fi
fi

cat > "$OUTPUT_DIR/build.env" <<EOF
MODEL=$MODEL
VERSION=$VERSION
FIRMWARE=$FIRMWARE
EOF

echo "OTA 固件重打包完成:"
echo "  model:   $MODEL"
echo "  version: $VERSION"
echo "  rootfs:  $OUTPUT_DIR/root-patched.squashfs"
if [ -f "$OUTPUT_DIR/boot.img.encrypt" ]; then
    echo "  kernel:  $OUTPUT_DIR/boot.img.encrypt"
elif [ -f "$OUTPUT_DIR/boot.img" ]; then
    echo "  kernel:  $OUTPUT_DIR/boot.img"
fi
