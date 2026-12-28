#!/usr/bin/env bash
# Cross-compile static Linux binary (amd64, arm64 full, or speaker arm64 lite) on macOS using local Zig.
# Usage: ./deploy/build-linux.sh [amd64|arm64|speaker]
set -euo pipefail

ARCH="${1:-amd64}"
HUB_DIR="$(cd "$(dirname "$0")/.." && pwd)"
REPO_ROOT="$(cd "$HUB_DIR/.." && pwd)"
ZIG="${ZIG_BIN:-$REPO_ROOT/.toolchain/zig-macos-x86_64-0.14.0/zig}"
if [ ! -x "$ZIG" ]; then
  ZIG="$(command -v zig || true)"
fi
export PATH="$HOME/.cargo/bin:$PATH"

CARGO_EXTRA_ARGS=()
case "$ARCH" in
  amd64|x86_64)
    RUST_TARGET="x86_64-unknown-linux-musl"
    ZIG_TARGET="x86_64-linux-musl"
    ENV_TARGET="X86_64_UNKNOWN_LINUX_MUSL"
    CC_ENV="CC_x86_64_unknown_linux_musl"
    AR_ENV="AR_x86_64_unknown_linux_musl"
    ;;
  arm64|aarch64)
    RUST_TARGET="aarch64-unknown-linux-musl"
    ZIG_TARGET="aarch64-linux-musl"
    ENV_TARGET="AARCH64_UNKNOWN_LINUX_MUSL"
    CC_ENV="CC_aarch64_unknown_linux_musl"
    AR_ENV="AR_aarch64_unknown_linux_musl"
    ;;
  speaker|speaker-arm64)
    RUST_TARGET="aarch64-unknown-linux-musl"
    ZIG_TARGET="aarch64-linux-musl"
    ENV_TARGET="AARCH64_UNKNOWN_LINUX_MUSL"
    CC_ENV="CC_aarch64_unknown_linux_musl"
    AR_ENV="AR_aarch64_unknown_linux_musl"
    # Compile out OTA repack / fw CLI / clap / local-music / walkdir for speakers
    CARGO_EXTRA_ARGS=(--no-default-features)
    ;;
  *)
    echo "Usage: $0 [amd64|arm64|speaker]" >&2
    exit 2
    ;;
esac

if [ ! -x "$ZIG" ]; then
  echo "Zig not found at $ZIG (set ZIG_BIN=...)" >&2
  exit 1
fi

rustup target add "$RUST_TARGET"

WRAP_DIR="$(mktemp -d)"
trap 'rm -rf "$WRAP_DIR"' EXIT

cat > "$WRAP_DIR/zig-cc" <<EOF
#!/usr/bin/env bash
args=()
skip=0
for a in "\$@"; do
  if [ "\$skip" -eq 1 ]; then
    skip=0
    continue
  fi
  case "\$a" in
    --target=*|-mfix-cortex-a53-843419) continue ;;
    -target|--target) skip=1; continue ;;
    *) args+=("\$a") ;;
  esac
done
exec "$ZIG" cc -target $ZIG_TARGET "\${args[@]}"
EOF
cat > "$WRAP_DIR/zig-ar" <<EOF
#!/usr/bin/env bash
exec "$ZIG" ar "\$@"
EOF
chmod +x "$WRAP_DIR/zig-cc" "$WRAP_DIR/zig-ar"

export "CARGO_TARGET_${ENV_TARGET}_LINKER=$WRAP_DIR/zig-cc"
export "CARGO_TARGET_${ENV_TARGET}_RUSTFLAGS=-C link-self-contained=no -C target-feature=+crt-static"
export "${CC_ENV}=$WRAP_DIR/zig-cc"
export "${AR_ENV}=$WRAP_DIR/zig-ar"

cd "$HUB_DIR"
cargo build --release --locked --target "$RUST_TARGET" "${CARGO_EXTRA_ARGS[@]}"
OUT="$HUB_DIR/target/$RUST_TARGET/release/xiaoai-hub"
ls -lh "$OUT"
file "$OUT"
