#!/usr/bin/env bash
# Cross-compile and deploy `xiaoai-hub` directly onto a Xiaomi OH2P / LX06 speaker
# (64-bit aarch64 Linux 4.9.61) for standalone self-hosted operation without a NAS/PC.
#
# Usage:
#   ./speaker/deploy-hub.sh <SPEAKER_IP> [--skip-build] [--config /path/to/config.yaml]
#
# Recommended target: OH2P (117+ MB free on /data); LX06 also fits via UBIFS compression (~2.5-3 MB).
set -euo pipefail

SPEAKER_IP="${1:-}"
if [ -z "$SPEAKER_IP" ] || [[ "$SPEAKER_IP" == -* ]]; then
    echo "Usage: $0 <SPEAKER_IP> [--skip-build] [--bin /path/to/xiaoai-hub] [--config /path/to/config.yaml]" >&2
    exit 2
fi
shift
SKIP_BUILD=0
CUSTOM_CONFIG=""
CUSTOM_BIN=""

while [ $# -gt 0 ]; do
    case "$1" in
        --skip-build) SKIP_BUILD=1 ;;
        --bin) CUSTOM_BIN="${2:-}"; shift ;;
        --config) CUSTOM_CONFIG="${2:-}"; shift ;;
        *) echo "Unknown arg: $1" >&2; exit 2 ;;
    esac
    shift || true
done

SPEAKER_DIR="$(cd "$(dirname "$0")" && pwd)"
REPO_ROOT="$(cd "$SPEAKER_DIR/.." && pwd)"
if [ -n "$CUSTOM_BIN" ]; then
    HUB_BIN="$CUSTOM_BIN"
    SKIP_BUILD=1
elif [ -x "$SPEAKER_DIR/xiaoai-hub" ] && [ ! -f "$REPO_ROOT/hub/Cargo.toml" ]; then
    HUB_BIN="$SPEAKER_DIR/xiaoai-hub"
    SKIP_BUILD=1
else
    HUB_BIN="$REPO_ROOT/hub/target/aarch64-unknown-linux-musl/release/xiaoai-hub"
fi
ENV_FILE="$REPO_ROOT/firmware/patcher/.env"

SSH_PASS="${SSH_PASSWORD:-}"
if [ -z "$SSH_PASS" ] && [ -f "$ENV_FILE" ]; then
    if [ -f "$REPO_ROOT/firmware/patcher/src/hub-bin.sh" ]; then
        # shellcheck source=../firmware/patcher/src/hub-bin.sh
        source "$REPO_ROOT/firmware/patcher/src/hub-bin.sh"
        if HOST_HUB=$(resolve_xiaoai_hub_bin 2>/dev/null); then
            SSH_PASS=$("$HOST_HUB" fw ssh-password get --env-file "$ENV_FILE")
        fi
    fi
    if [ -z "$SSH_PASS" ]; then
        SSH_PASS=$(awk -F= '/^[[:space:]]*(export[[:space:]]+)?SSH_PASSWORD[[:space:]]*=/{sub(/^[^=]*=/,""); gsub(/^[[:space:]]+|[[:space:]]+$|\r$/,""); gsub(/^["'\'']|["'\'']$/,""); print; exit}' "$ENV_FILE")
    fi
fi
export SSH_PASS="${SSH_PASS:-open-xiaoai}"

if [ "$SKIP_BUILD" != "1" ] || [ ! -x "$HUB_BIN" ]; then
    echo "=== Cross-compiling speaker-lite aarch64-unknown-linux-musl xiaoai-hub (--no-default-features) ==="
    bash "$REPO_ROOT/hub/deploy/build-linux.sh" speaker
fi

TMP_CFG="$(mktemp)"
trap 'rm -f "$TMP_CFG"' EXIT
if [ -n "$CUSTOM_CONFIG" ]; then
    cp "$CUSTOM_CONFIG" "$TMP_CFG"
else
    cat > "$TMP_CFG" <<'EOF'
# Standalone on-speaker xiaoai-hub configuration (/data/xiaoai/hub-config.yaml)
# Open http://<speaker-ip>:8080 in a browser to bind this speaker (127.0.0.1) or other LAN speakers,
# configure LLM API keys, Home Assistant, MCP, music, and hijack rules.
server:
  udp_bind: "0.0.0.0:19528"
  http_bind: "0.0.0.0:8080"
  public_base_url: ""
  admin_token: ""
  bridge_token: ""

logging:
  level: "info"
  path: "/tmp/xiaoai-hub.log"
  max_size_bytes: 524288

ota:
  enabled: false

speakers: []
EOF
fi

export SPEAKER_IP SPEAKER_DIR HUB_BIN TMP_CFG

echo "=== Checking speaker arch and /data free space ($SPEAKER_IP) ==="
/usr/bin/expect <<'EXPECT_EOF'
set timeout 25
log_user 0
set pass $env(SSH_PASS)
set ip $env(SPEAKER_IP)
set cmd {
set -e
arch=$(uname -m)
echo "ARCH=$arch MODEL=$(micocfg_model 2>/dev/null || echo UNKNOWN)"
if [ "$arch" != "aarch64" ]; then
  echo "ERROR: target speaker kernel is $arch (expected aarch64)" >&2
  exit 2
fi
mkdir -p /data/xiaoai
df -h /data
}
spawn ssh -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null -o HostKeyAlgorithms=+ssh-rsa -o PubkeyAcceptedAlgorithms=+ssh-rsa root@$ip $cmd
log_user 1
expect {
  "password:" { log_user 0; send "$pass\r"; log_user 1; exp_continue }
  eof
}
catch wait r
exit [lindex $r 3]
EXPECT_EOF

echo "=== Uploading xiaoai-hub + init.sh to $SPEAKER_IP ==="
/usr/bin/expect <<'EXPECT_EOF'
set timeout 120
log_user 1
set pass $env(SSH_PASS)
set ip $env(SPEAKER_IP)
set spdir $env(SPEAKER_DIR)
set hbin $env(HUB_BIN)
set cfg $env(TMP_CFG)

spawn scp -O -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null -o HostKeyAlgorithms=+ssh-rsa -o PubkeyAcceptedAlgorithms=+ssh-rsa $spdir/init.sh root@$ip:/data/init.sh.new
expect {
  "password:" { log_user 0; send "$pass\r"; log_user 1; exp_continue }
  eof
}
catch wait r1
if {[lindex $r1 3] != 0} { exit [lindex $r1 3] }

spawn scp -O -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null -o HostKeyAlgorithms=+ssh-rsa -o PubkeyAcceptedAlgorithms=+ssh-rsa $hbin root@$ip:/data/xiaoai/xiaoai-hub.new
expect {
  "password:" { log_user 0; send "$pass\r"; log_user 1; exp_continue }
  eof
}
catch wait r2
if {[lindex $r2 3] != 0} { exit [lindex $r2 3] }

spawn scp -O -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null -o HostKeyAlgorithms=+ssh-rsa -o PubkeyAcceptedAlgorithms=+ssh-rsa $cfg root@$ip:/tmp/hub-config.yaml.new
expect {
  "password:" { log_user 0; send "$pass\r"; log_user 1; exp_continue }
  eof
}
catch wait r3
if {[lindex $r3 3] != 0} { exit [lindex $r3 3] }
EXPECT_EOF

echo "=== Activating xiaoai-hub on $SPEAKER_IP ==="
/usr/bin/expect <<'EXPECT_EOF'
set timeout 30
log_user 0
set pass $env(SSH_PASS)
set ip $env(SPEAKER_IP)
set cmd {
set -e
chmod +x /data/init.sh.new /data/xiaoai/xiaoai-hub.new
mv -f /data/init.sh.new /data/init.sh
mv -f /data/xiaoai/xiaoai-hub.new /data/xiaoai/xiaoai-hub
if [ ! -f /data/xiaoai/hub-config.yaml ]; then
  mv -f /tmp/hub-config.yaml.new /data/xiaoai/hub-config.yaml
else
  rm -f /tmp/hub-config.yaml.new
fi
rm -f /data/xiaoai/hub.disabled
/data/init.sh hub restart
sleep 2
/data/init.sh status
df -h /data
}
spawn ssh -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null -o HostKeyAlgorithms=+ssh-rsa -o PubkeyAcceptedAlgorithms=+ssh-rsa root@$ip $cmd
log_user 1
expect {
  "password:" { log_user 0; send "$pass\r"; log_user 1; exp_continue }
  eof
}
catch wait r
exit [lindex $r 3]
EXPECT_EOF

echo "=== Done! Open Web UI at: http://${SPEAKER_IP}:8080 ==="
