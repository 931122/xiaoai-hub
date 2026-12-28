#!/usr/bin/env bash
# Quick AirPlay-only update or rename on any speaker already using /data/init.sh + /data/xiaoai/.
# Usage: ./deploy-airplay.sh [SPEAKER_IP] [AIRPLAY_DISPLAY_NAME]
set -euo pipefail

SPEAKER_IP="${1:-10.0.0.54}"
AIRPLAY_NAME="${2:-}"
AIRPLAY_DIR="$(cd "$(dirname "$0")" && pwd)"
REPO_ROOT="$(cd "$AIRPLAY_DIR/../.." && pwd)"
ENV_FILE="$REPO_ROOT/firmware/patcher/.env"
SSH_PASS="${SSH_PASSWORD:-}"
if [ -z "$SSH_PASS" ] && [ -f "$ENV_FILE" ]; then
    if [ -f "$REPO_ROOT/firmware/patcher/src/hub-bin.sh" ]; then
        # shellcheck source=../../firmware/patcher/src/hub-bin.sh
        source "$REPO_ROOT/firmware/patcher/src/hub-bin.sh"
        if HUB_BIN=$(resolve_xiaoai_hub_bin 2>/dev/null); then
            SSH_PASS=$("$HUB_BIN" fw ssh-password get --env-file "$ENV_FILE")
        fi
    fi
    if [ -z "$SSH_PASS" ]; then
        SSH_PASS=$(awk -F= '/^[[:space:]]*(export[[:space:]]+)?SSH_PASSWORD[[:space:]]*=/{sub(/^[^=]*=/,""); gsub(/^[[:space:]]+|[[:space:]]+$|\r$/,""); gsub(/^["'\'']|["'\'']$/,""); print; exit}' "$ENV_FILE")
    fi
fi
export SSH_PASS="${SSH_PASS:-open-xiaoai}"
export SPEAKER_IP
export AIRPLAY_NAME
export AIRPLAY_DIR

if [ ! -x "$AIRPLAY_DIR/shairport-sync" ]; then
    "$AIRPLAY_DIR/build.sh"
fi

/usr/bin/expect <<'EXPECT_EOF'
set timeout 25
log_user 1
set pass $env(SSH_PASS)
set ip $env(SPEAKER_IP)
spawn ssh -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null -o HostKeyAlgorithms=+ssh-rsa -o PubkeyAcceptedAlgorithms=+ssh-rsa root@$ip "mkdir -p /data/xiaoai; /data/init.sh airplay stop 2>/dev/null || killall shairport-sync 2>/dev/null || true"
expect {
  "password:" { send "$pass\r"; exp_continue }
  eof
}
EXPECT_EOF

/usr/bin/expect <<'EXPECT_EOF'
set timeout 30
log_user 1
set pass $env(SSH_PASS)
set ip $env(SPEAKER_IP)
set dir $env(AIRPLAY_DIR)
spawn scp -O -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null -o HostKeyAlgorithms=+ssh-rsa -o PubkeyAcceptedAlgorithms=+ssh-rsa $dir/shairport-sync root@$ip:/data/xiaoai/shairport-sync.new
expect {
  "password:" { send "$pass\r"; exp_continue }
  eof
}
spawn scp -O -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null -o HostKeyAlgorithms=+ssh-rsa -o PubkeyAcceptedAlgorithms=+ssh-rsa $dir/shairport-sync.conf root@$ip:/tmp/shairport-sync.conf.new
expect {
  "password:" { send "$pass\r"; exp_continue }
  eof
}
EXPECT_EOF

/usr/bin/expect <<'EXPECT_EOF'
set timeout 30
log_user 1
set pass $env(SSH_PASS)
set ip $env(SPEAKER_IP)
set apname $env(AIRPLAY_NAME)
regsub -all {'} $apname {'\''} safe_apname
set script "APNAME='$safe_apname'\n"
append script {
chmod +x /data/xiaoai/shairport-sync.new
mv -f /data/xiaoai/shairport-sync.new /data/xiaoai/shairport-sync
if [ ! -f /data/xiaoai/shairport-sync.conf ]; then
  mv /tmp/shairport-sync.conf.new /data/xiaoai/shairport-sync.conf
else
  rm -f /tmp/shairport-sync.conf.new
fi
if [ -n "$APNAME" ]; then
  /data/init.sh airplay rename "$APNAME"
fi
/data/init.sh airplay restart
/data/init.sh status
}
spawn ssh -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null -o HostKeyAlgorithms=+ssh-rsa -o PubkeyAcceptedAlgorithms=+ssh-rsa root@$ip $script
expect {
  "password:" { send "$pass\r"; exp_continue }
  eof
}
EXPECT_EOF
