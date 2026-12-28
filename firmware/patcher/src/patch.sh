#!/usr/bin/env bash

set -eo pipefail

BASE_DIR=$(pwd)
WORK_DIR=$BASE_DIR/temp
source "$BASE_DIR/src/hub-bin.sh"
HUB_BIN="$(resolve_xiaoai_hub_bin)"

# 应用指定目录下的补丁文件
apply_patches() {
    local patch_dir="$1"
    local message="$2"

    echo "🔥 $message"

    if [ -d "$patch_dir" ]; then
        for file in "$patch_dir"/*; do
            if [ -f "$file" ]; then
                if [[ "$file" == *.patch ]]; then
                    "$HUB_BIN" fw ssh-password render "$file" --env-file "$BASE_DIR/.env" | patch -p1
                elif [[ "$file" == *.sh ]]; then
                    bash "$file"
                fi
            fi
        done
    fi
}

if [ ! -f "$BASE_DIR/assets/.model" ]; then
    echo "❌ 固件信息不存在，请先下载固件到：$BASE_DIR/assets/"
    exit 1
fi

PATCH_DIR=$BASE_DIR/patches
MODEL=$(cat "$BASE_DIR/assets/.model")

cd "$WORK_DIR/squashfs-root"

# 应用通用补丁
apply_patches "$PATCH_DIR" "正在应用通用补丁..."

# 应用特定型号补丁
apply_patches "$PATCH_DIR/$MODEL" "正在应用 $MODEL 补丁..."

"$HUB_BIN" fw ssh-password verify --env-file "$BASE_DIR/.env" < etc/shadow
echo "✅ 补丁应用完成"
