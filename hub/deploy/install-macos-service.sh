#!/usr/bin/env bash
# Install or uninstall xiaoai-hub as a persistent macOS LaunchAgent (auto-starts at login, restarts on crash).
set -euo pipefail

ACTION="${1:-install}"
HUB_DIR="$(cd "$(dirname "$0")/.." && pwd)"
PLIST_DST="$HOME/Library/LaunchAgents/com.xiaoai.hub.plist"
UID_NUM="$(id -u)"

case "$ACTION" in
  install)
    mkdir -p "$HOME/Library/LaunchAgents"
    sed "s|/Users/yxl/tools/xiaoaisound/hub|$HUB_DIR|g" \
      "$HUB_DIR/deploy/com.xiaoai.hub.plist" > "$PLIST_DST"
    launchctl bootout "gui/$UID_NUM/com.xiaoai.hub" >/dev/null 2>&1 || true
    launchctl bootstrap "gui/$UID_NUM" "$PLIST_DST"
    launchctl kickstart -k "gui/$UID_NUM/com.xiaoai.hub"
    echo "Installed and started com.xiaoai.hub -> http://127.0.0.1:8080 (log: /tmp/xiaoai-hub.log)"
    ;;
  uninstall)
    launchctl bootout "gui/$UID_NUM/com.xiaoai.hub" >/dev/null 2>&1 || true
    rm -f "$PLIST_DST"
    echo "Uninstalled com.xiaoai.hub"
    ;;
  status)
    launchctl print "gui/$UID_NUM/com.xiaoai.hub" 2>/dev/null | head -n 30 || echo "com.xiaoai.hub is not loaded"
    ;;
  *)
    echo "Usage: $0 {install|uninstall|status}" >&2
    exit 2
    ;;
esac
