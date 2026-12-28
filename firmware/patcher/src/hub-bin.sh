#!/usr/bin/env bash
# Resolve the `xiaoai-hub` executable for built-in firmware commands (`fw extract`,
# `fw ssh-password`, `fw download`) without requiring Node.js or Python 3.

resolve_xiaoai_hub_bin() {
    if [ -n "${XIAOAI_HUB_BIN:-}" ] && [ -x "${XIAOAI_HUB_BIN}" ]; then
        printf '%s' "$XIAOAI_HUB_BIN"
        return 0
    fi
    local script_dir repo_root cand
    script_dir="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
    repo_root="$(cd "$script_dir/../../.." && pwd)"
    for cand in \
        "$repo_root/hub/target/release/xiaoai-hub" \
        "$repo_root/hub/target/debug/xiaoai-hub" \
        "/usr/local/bin/xiaoai-hub"; do
        if [ -x "$cand" ]; then
            printf '%s' "$cand"
            return 0
        fi
    done
    if command -v xiaoai-hub >/dev/null 2>&1; then
        command -v xiaoai-hub
        return 0
    fi
    echo "❌ 未找到 xiaoai-hub 可执行文件，请先编译 (cd hub && cargo build --release) 或设置 XIAOAI_HUB_BIN" >&2
    return 1
}
