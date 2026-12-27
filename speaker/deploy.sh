#!/usr/bin/env bash
# Deploy unified /data/init.sh + /data/xiaoai/{libxiaoai_bridge.so,libir_fix.so,shairport-sync,shairport-sync.conf}
# to any patched Xiaomi LX06 or OH2P speaker.
# Usage: ./speaker/deploy.sh [SPEAKER_IP] [AIRPLAY_DISPLAY_NAME]
set -euo pipefail

SPEAKER_IP="${1:-10.0.0.54}"
AIRPLAY_NAME="${2:-}"
SPEAKER_DIR="$(cd "$(dirname "$0")" && pwd)"
REPO_ROOT="$(cd "$SPEAKER_DIR/.." && pwd)"
ENV_FILE="$REPO_ROOT/firmware/patcher/.env"

SSH_PASS="${SSH_PASSWORD:-}"
if [ -z "$SSH_PASS" ] && [ -f "$ENV_FILE" ]; then
    SSH_PASS=$(node --env-file="$ENV_FILE" -e 'process.stdout.write(process.env.SSH_PASSWORD || "open-xiaoai")')
fi
export SSH_PASS="${SSH_PASS:-open-xiaoai}"
export SPEAKER_IP
export AIRPLAY_NAME
export SPEAKER_DIR
export HOOK_DIR="$SPEAKER_DIR/hook"
export AIRPLAY_DIR="$SPEAKER_DIR/airplay"

"$HOOK_DIR/build.sh"
if [ ! -x "$AIRPLAY_DIR/shairport-sync" ]; then
    "$AIRPLAY_DIR/build.sh"
fi

/usr/bin/expect <<'EXPECT_EOF'
set timeout 25
log_user 1
set pass $env(SSH_PASS)
set ip $env(SPEAKER_IP)
spawn ssh -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null -o HostKeyAlgorithms=+ssh-rsa -o PubkeyAcceptedAlgorithms=+ssh-rsa root@$ip {
mkdir -p /data/xiaoai
killall shairport-sync 2>/dev/null || true
}
expect {
  "password:" { send "$pass\r"; exp_continue }
  eof
}
EXPECT_EOF

/usr/bin/expect <<'EXPECT_EOF'
set timeout 35
log_user 1
set pass $env(SSH_PASS)
set ip $env(SPEAKER_IP)
set spdir $env(SPEAKER_DIR)
set hdir $env(HOOK_DIR)
set apdir $env(AIRPLAY_DIR)
spawn scp -O -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null -o HostKeyAlgorithms=+ssh-rsa -o PubkeyAcceptedAlgorithms=+ssh-rsa $spdir/init.sh root@$ip:/data/init.sh.new
expect {
  "password:" { send "$pass\r"; exp_continue }
  eof
}
spawn scp -O -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null -o HostKeyAlgorithms=+ssh-rsa -o PubkeyAcceptedAlgorithms=+ssh-rsa $hdir/libxiaoai_bridge.so root@$ip:/data/xiaoai/libxiaoai_bridge.so.new
expect {
  "password:" { send "$pass\r"; exp_continue }
  eof
}
spawn scp -O -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null -o HostKeyAlgorithms=+ssh-rsa -o PubkeyAcceptedAlgorithms=+ssh-rsa $hdir/libir_fix.so root@$ip:/data/xiaoai/libir_fix.so.new
expect {
  "password:" { send "$pass\r"; exp_continue }
  eof
}
spawn scp -O -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null -o HostKeyAlgorithms=+ssh-rsa -o PubkeyAcceptedAlgorithms=+ssh-rsa $apdir/shairport-sync root@$ip:/data/xiaoai/shairport-sync.new
expect {
  "password:" { send "$pass\r"; exp_continue }
  eof
}
spawn scp -O -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null -o HostKeyAlgorithms=+ssh-rsa -o PubkeyAcceptedAlgorithms=+ssh-rsa $apdir/shairport-sync.conf root@$ip:/tmp/shairport-sync.conf.new
expect {
  "password:" { send "$pass\r"; exp_continue }
  eof
}
EXPECT_EOF

/usr/bin/expect <<'EXPECT_EOF'
set timeout 45
log_user 1
set pass $env(SSH_PASS)
set ip $env(SPEAKER_IP)
set apname $env(AIRPLAY_NAME)
regsub -all {'} $apname {'\''} safe_apname
set script "APNAME='$safe_apname'\n"
append script {
# Atomic same-FS rename so live mmap'd .so inodes are never overwritten in place.
chmod +x /data/init.sh.new /data/xiaoai/libxiaoai_bridge.so.new /data/xiaoai/libir_fix.so.new /data/xiaoai/shairport-sync.new
mv -f /data/init.sh.new /data/init.sh
mv -f /data/xiaoai/libxiaoai_bridge.so.new /data/xiaoai/libxiaoai_bridge.so
mv -f /data/xiaoai/libir_fix.so.new /data/xiaoai/libir_fix.so
mv -f /data/xiaoai/shairport-sync.new /data/xiaoai/shairport-sync
if [ ! -f /data/xiaoai/shairport-sync.conf ]; then
  mv /tmp/shairport-sync.conf.new /data/xiaoai/shairport-sync.conf
else
  rm -f /tmp/shairport-sync.conf.new
fi
if [ -n "$APNAME" ]; then
  /data/init.sh airplay rename "$APNAME"
fi
/data/init.sh restart
rm -rf /data/xiaoai-hook /data/xiaoai-airplay
sleep 2
/data/init.sh status
ls -la /data/init.sh /data/xiaoai/
df -h /data
}
spawn ssh -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null -o HostKeyAlgorithms=+ssh-rsa -o PubkeyAcceptedAlgorithms=+ssh-rsa root@$ip $script
expect {
  "password:" { send "$pass\r"; exp_continue }
  eof
}
EXPECT_EOF
