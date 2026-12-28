#!/usr/bin/env bash

set -eo pipefail

BASE_DIR=$(pwd)
WORK_DIR=$BASE_DIR/temp
source "$BASE_DIR/src/hub-bin.sh"
HUB_BIN="$(resolve_xiaoai_hub_bin)"

FIRMWARE="${FIRMWARE:-$(basename "$(ls "$BASE_DIR"/assets/*.bin 2>/dev/null | head -n 1)" .bin)}"

cd "$WORK_DIR"

if [ -z "$FIRMWARE" ] || [ ! -f "$BASE_DIR/assets/$FIRMWARE.bin" ]; then
    echo "❌ 固件文件不存在，请先下载固件到：$BASE_DIR/assets/"
    exit 1
fi

if [ ! -d "$FIRMWARE" ]; then
    echo "❌ 解压后的固件文件夹不存在，请先提取固件"
    exit 1
fi

SQUASHFS_HDR=$(unsquashfs -s "$FIRMWARE/root.squashfs" 2>/dev/null || true)
COMPRESSION=$(printf '%s\n' "$SQUASHFS_HDR" | awk '/^Compression[[:space:]]+/ {print $2; exit}')
BLOCKSIZE=$(printf '%s\n' "$SQUASHFS_HDR" | awk '/^Block size[[:space:]]+/ {print $3; exit}')

if [ -z "$COMPRESSION" ] || [ -z "$BLOCKSIZE" ]; then
    SQUASHFS_INFO=$(file "$FIRMWARE/root.squashfs")
    echo "原始固件信息: $SQUASHFS_INFO"
    COMPRESSION=${COMPRESSION:-$(echo "$SQUASHFS_INFO" | grep -o "xz\|gzip\|lzo\|lz4\|zstd compressed" | cut -d' ' -f1)}
    BLOCKSIZE=${BLOCKSIZE:-$(echo "$SQUASHFS_INFO" | grep -o "blocksize: [0-9]* bytes" | cut -d' ' -f2)}
else
    echo "原始固件信息: compression=$COMPRESSION blocksize=$BLOCKSIZE"
fi

if [ -z "$COMPRESSION" ] || [ -z "$BLOCKSIZE" ]; then
    echo "无法解析 root.squashfs 压缩参数 (compression=$COMPRESSION, blocksize=$BLOCKSIZE)" >&2
    exit 1
fi

echo "🔥 使用原始参数重新打包固件..."
find squashfs-root -name '*.orig' -type f -delete
mksquashfs squashfs-root "$FIRMWARE/root-patched.squashfs" \
    -comp "$COMPRESSION" -b "$BLOCKSIZE" \
    -noappend -all-root -always-use-fragments -no-xattrs -no-exports \
    -p "dev/console c 600 0 0 5 1"

# 从待发布的镜像读取，防止打包错误的 rootfs 或沿用旧密码。
unsquashfs -cat "$FIRMWARE/root-patched.squashfs" etc/shadow | "$HUB_BIN" fw ssh-password verify --env-file "$BASE_DIR/.env"

# 校验固件大小上限
MODEL=$(cat "$BASE_DIR/assets/.model")
IMAGE_MAX_SIZE=0
if [ "$MODEL" = "OH2P" ] || [ "$MODEL" = "LX06" ]; then
    IMAGE_MAX_SIZE=$((0x02800000))
else
    echo "❌ 暂不支持当前设备型号: $MODEL。目前支持 OH2P / LX06。"
    exit 1
fi

SIZE=$(wc -c < "$FIRMWARE/root-patched.squashfs")
SIZE_MB=$((SIZE / 1024 / 1024))
IMAGE_MAX_SIZE_MB=$((IMAGE_MAX_SIZE / 1024 / 1024))

echo "📊 当前固件大小: $SIZE 字节 ($SIZE_MB MB)"

if [ "$SIZE" -ge "$IMAGE_MAX_SIZE" ]; then
    echo "❌ 固件大小超过允许的最大值：$IMAGE_MAX_SIZE 字节 ($IMAGE_MAX_SIZE_MB MB)"
    exit 1
fi

REMAINING_BYTES=$((IMAGE_MAX_SIZE - SIZE))
REMAINING_MB=$((REMAINING_BYTES / 1024 / 1024))
echo "✅ 固件大小检查通过，剩余可用空间: $REMAINING_BYTES 字节 ($REMAINING_MB MB)"

rm -rf "$BASE_DIR/assets/$FIRMWARE"
cp -rf "$FIRMWARE" "$BASE_DIR/assets/$FIRMWARE"

echo "✅ 打包完成，固件文件已复制到 assets 目录..."
echo "$BASE_DIR/assets/$FIRMWARE/root-patched.squashfs"
if [ -f "$BASE_DIR/assets/$FIRMWARE/boot.img.encrypt" ]; then
    echo "ℹ️ 配套内核文件（刷机时建议与 root-patched.squashfs 成对更新）:"
    echo "$BASE_DIR/assets/$FIRMWARE/boot.img.encrypt"
elif [ -f "$BASE_DIR/assets/$FIRMWARE/boot.img" ]; then
    echo "ℹ️ 配套内核文件（刷机时建议与 root-patched.squashfs 成对更新）:"
    echo "$BASE_DIR/assets/$FIRMWARE/boot.img"
fi
