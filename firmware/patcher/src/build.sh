#!/usr/bin/env bash
# 一键免账号下载官方最新固件并打补丁重打包。
# 用法: MODEL=LX06 bash src/build.sh  (支持 LX06 / OH2P)
set -eo pipefail

BASE_DIR=$(pwd)
source "$BASE_DIR/src/hub-bin.sh"
HUB_BIN="$(resolve_xiaoai_hub_bin)"
export XIAOAI_HUB_BIN="$HUB_BIN"

MODEL="${MODEL:-LX06}"
BIN_PATH=$("$HUB_BIN" fw download --model "$MODEL" --out-dir "$BASE_DIR/assets")
bash "$BASE_DIR/src/repack-ota.sh" "$BIN_PATH"
