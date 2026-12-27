#!/usr/bin/env bash
# Cross-compile lightweight ARMv7 (glibc 2.25, Cortex-A7) shairport-sync (AirPlay 1)
# compatible with BOTH Xiaomi LX06 and OH2P speakers.
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "$0")" && pwd)"
REPO_ROOT="$(cd "$ROOT_DIR/../.." && pwd)"
SRC_DIR="$ROOT_DIR/src"
BUILD_DIR="$ROOT_DIR/build"
SYSROOT="$ROOT_DIR/sysroot"
OUT_BIN="$ROOT_DIR/shairport-sync"
ZIG="${ZIG_BIN:-$REPO_ROOT/.toolchain/zig-macos-x86_64-0.14.0/zig}"
if [ ! -x "$ZIG" ]; then
  ZIG="$(command -v zig || true)"
fi
[ -x "$ZIG" ] || { echo "zig not found; set ZIG_BIN or install zig 0.14+" >&2; exit 1; }

# Locate optional target shared libraries (libasound.so.2.0.0 + libdns_sd.so) from an unpacked LX06/OH2P rootfs.
# If absent (e.g. GitHub Actions CI or fresh clone), we generate a clean link-time libdns_sd.so stub and
# compile an unversioned link-time libasound.so.2 directly from upstream alsa-lib (never shipped; speaker uses its own).
LX06_LIB="${SPEAKER_LIB_DIR:-}"
if [ -z "$LX06_LIB" ]; then
  for cand in \
    "$REPO_ROOT/lx06/squashfs-root/usr/lib" \
    "$REPO_ROOT/firmware/patcher/temp/squashfs-root/usr/lib"; do
    if [ -f "$cand/libasound.so.2.0.0" ] && [ -f "$cand/libdns_sd.so" ]; then
      LX06_LIB="$cand"
      break
    fi
  done
fi
NCPU="$(sysctl -n hw.ncpu 2>/dev/null || nproc 2>/dev/null || echo 4)"

# Fetch pinned upstream sources if missing (gitignored in monorepo).
mkdir -p "$SRC_DIR"
fetch_repo() {
  local dir="$1" url="$2" tag="$3"
  if [ ! -d "$SRC_DIR/$dir/.git" ] && [ ! -f "$SRC_DIR/$dir/README.md" ] && [ ! -f "$SRC_DIR/$dir/configure.ac" ]; then
    echo "=== Fetching upstream $dir ($tag) ==="
    git clone --depth 1 --branch "$tag" "$url" "$SRC_DIR/$dir"
  fi
}
fetch_repo shairport-sync https://github.com/mikebrady/shairport-sync.git 4.3.7
fetch_repo popt https://github.com/rpm-software-management/popt.git popt-1.19-release
fetch_repo libconfig https://github.com/hyperrealm/libconfig.git v1.7.3
fetch_repo mbedtls https://github.com/Mbed-TLS/mbedtls.git v2.28.10
fetch_repo alsa-lib https://github.com/alsa-project/alsa-lib.git v1.2.12

if [ "${1:-}" = "--clean" ]; then
  rm -rf "$BUILD_DIR" "$SYSROOT" "$OUT_BIN"
elif [ -f "$BUILD_DIR/.root_dir" ] && [ "$(cat "$BUILD_DIR/.root_dir" 2>/dev/null || true)" != "$ROOT_DIR" ]; then
  echo "=== Detected directory move; cleaning stale autotools/cmake cache ==="
  rm -rf "$BUILD_DIR" "$SYSROOT"
elif [ -d "$BUILD_DIR/shairport-sync/.deps" ] && [ ! -f "$BUILD_DIR/.root_dir" ]; then
  rm -rf "$BUILD_DIR" "$SYSROOT"
fi

mkdir -p "$BUILD_DIR/bin" "$SYSROOT/include" "$SYSROOT/lib"
printf '%s\n' "$ROOT_DIR" > "$BUILD_DIR/.root_dir"

# Create Zig cross-compiler wrappers for autotools & cmake
cat > "$BUILD_DIR/bin/arm-cc" <<EOF
#!/usr/bin/env bash
exec "$ZIG" cc -target arm-linux-gnueabihf.2.25 -mcpu=cortex_a7 "\$@"
EOF
cat > "$BUILD_DIR/bin/arm-cxx" <<EOF
#!/usr/bin/env bash
exec "$ZIG" c++ -target arm-linux-gnueabihf.2.25 -mcpu=cortex_a7 "\$@"
EOF
cat > "$BUILD_DIR/bin/arm-ar" <<EOF
#!/usr/bin/env bash
exec "$ZIG" ar "\$@"
EOF
cat > "$BUILD_DIR/bin/arm-ranlib" <<EOF
#!/usr/bin/env bash
exec "$ZIG" ranlib "\$@"
EOF
chmod +x "$BUILD_DIR/bin/arm-cc" "$BUILD_DIR/bin/arm-cxx" "$BUILD_DIR/bin/arm-ar" "$BUILD_DIR/bin/arm-ranlib"

export CC="$BUILD_DIR/bin/arm-cc"
export CXX="$BUILD_DIR/bin/arm-cxx"
export AR="$BUILD_DIR/bin/arm-ar"
export RANLIB="$BUILD_DIR/bin/arm-ranlib"
if command -v glibtoolize >/dev/null 2>&1; then
  export LIBTOOLIZE=glibtoolize
elif command -v libtoolize >/dev/null 2>&1; then
  export LIBTOOLIZE=libtoolize
fi

find_tool() {
  for cand in "$@"; do
    if command -v "$cand" >/dev/null 2>&1; then
      command -v "$cand"
      return 0
    fi
    if [ -x "$cand" ]; then
      echo "$cand"
      return 0
    fi
  done
  return 1
}

NM_TOOL="$(find_tool llvm-nm /opt/homebrew/opt/llvm/bin/llvm-nm /usr/local/opt/llvm/bin/llvm-nm nm)"
STRIP_TOOL="$(find_tool llvm-strip /opt/homebrew/opt/llvm/bin/llvm-strip /usr/local/opt/llvm/bin/llvm-strip || true)"
READELF_TOOL="$(find_tool llvm-readelf /opt/homebrew/opt/llvm/bin/llvm-readelf /usr/local/opt/llvm/bin/llvm-readelf readelf || true)"

# 1. Stage target dynamic libs shared identically by LX06 & OH2P + dns_sd.h
echo "=== [1/6] Staging ALSA + dns_sd libs ==="
if command -v xcrun >/dev/null 2>&1 && [ -f "$(xcrun --show-sdk-path 2>/dev/null)/usr/include/dns_sd.h" ]; then
  cp "$(xcrun --show-sdk-path)/usr/include/dns_sd.h" "$SYSROOT/include/dns_sd.h"
elif [ -f /usr/include/dns_sd.h ]; then
  cp /usr/include/dns_sd.h "$SYSROOT/include/dns_sd.h"
else
  cat > "$SYSROOT/include/dns_sd.h" <<'EOF'
#ifndef _DNS_SD_H
#define _DNS_SD_H
#include <stdint.h>
#ifdef __cplusplus
extern "C" {
#endif
typedef struct _DNSServiceRef_t *DNSServiceRef;
typedef uint32_t DNSServiceFlags;
typedef int32_t DNSServiceErrorType;
#define kDNSServiceErr_NoError 0
#define kDNSServiceInterfaceIndexAny 0
typedef void (*DNSServiceRegisterReply)(
    DNSServiceRef sdRef, DNSServiceFlags flags, DNSServiceErrorType errorCode,
    const char *name, const char *regtype, const char *domain, void *context);
DNSServiceErrorType DNSServiceRegister(
    DNSServiceRef *sdRef, DNSServiceFlags flags, uint32_t interfaceIndex,
    const char *name, const char *regtype, const char *domain, const char *host,
    uint16_t port, uint16_t txtLen, const void *txtRecord,
    DNSServiceRegisterReply callBack, void *context);
void DNSServiceRefDeallocate(DNSServiceRef sdRef);
#ifdef __cplusplus
}
#endif
#endif
EOF
fi
# LX06/OH2P's /usr/lib/libdns_sd.so lacks DT_SONAME, which would leak host paths into DT_NEEDED.
# Build a link-time stub exporting dns_sd symbols with DT_SONAME=libdns_sd.so.
if [ -n "$LX06_LIB" ] && [ -f "$LX06_LIB/libdns_sd.so" ]; then
  {
    "$NM_TOOL" -D --defined-only "$LX06_LIB/libdns_sd.so" \
      | awk '$2 == "T" { printf "void %s(void) {}\n", $3 }'
  } > "$BUILD_DIR/dns_sd_stub.c"
else
  cat > "$BUILD_DIR/dns_sd_stub.c" <<'EOF'
void DNSServiceRegister(void) {}
void DNSServiceRefDeallocate(void) {}
void TXTRecordCreate(void) {}
void TXTRecordSetValue(void) {}
void TXTRecordGetLength(void) {}
void TXTRecordGetBytesPtr(void) {}
void TXTRecordDeallocate(void) {}
EOF
fi
"$CC" -shared -fPIC -Wl,-soname,libdns_sd.so "$BUILD_DIR/dns_sd_stub.c" -o "$SYSROOT/lib/libdns_sd.so"

if [ -n "$LX06_LIB" ] && [ -f "$LX06_LIB/libasound.so.2.0.0" ]; then
  cp "$LX06_LIB/libasound.so.2.0.0" "$SYSROOT/lib/libasound.so.2.0.0"
  ln -sf libasound.so.2.0.0 "$SYSROOT/lib/libasound.so.2"
  ln -sf libasound.so.2 "$SYSROOT/lib/libasound.so"
fi

# 2. Install ALSA headers (and build unversioned link-time libasound.so.2 stub when SPEAKER_LIB_DIR is absent)
if [ ! -f "$SYSROOT/include/alsa/asoundlib.h" ]; then
  echo "=== [2/6] Generating ALSA headers ==="
  cd "$SRC_DIR/alsa-lib"
  if [ ! -f configure ]; then
    autoreconf -fi
  fi
  mkdir -p "$BUILD_DIR/alsa-lib"
  cd "$BUILD_DIR/alsa-lib"
  "$SRC_DIR/alsa-lib/configure" \
    --host=arm-linux-gnueabihf \
    --prefix="$SYSROOT" \
    --without-versioned \
    --disable-python \
    --disable-old-symbols \
    --disable-ucm \
    --disable-topology \
    --disable-alisp \
    --disable-rawmidi \
    --disable-hwdep \
    --disable-seq
  # Clean any dangling symlinks left inside alsa-lib/include by a prior out-of-tree build.
  rm -f "$SRC_DIR/alsa-lib/include/asoundlib.h" "$SRC_DIR/alsa-lib/include/version.h"
  make -C include install
fi
if [ ! -e "$SYSROOT/lib/libasound.so" ]; then
  echo "=== [2b/6] Building link-time libasound.so.2 stub from ALSA headers ==="
  python3 - "$SYSROOT/include/alsa" "$BUILD_DIR/asound_stub.c" <<'PY'
import pathlib, re, sys
inc_dir = pathlib.Path(sys.argv[1])
out_file = pathlib.Path(sys.argv[2])
syms = set()
pat = re.compile(r'\b(snd_[a-zA-Z0-9_]+)\s*\(')
for h in sorted(inc_dir.rglob("*.h")):
    text = h.read_text(errors="ignore")
    for line in text.splitlines():
        s = line.strip()
        if s.startswith("#") or s.startswith("*") or s.startswith("//"):
            continue
        for m in pat.finditer(s):
            syms.add(m.group(1))
with out_file.open("w") as f:
    for sym in sorted(syms):
        f.write(f"void {sym}(void) {{}}\n")
print(f"Generated {len(syms)} ALSA link-time stub symbols")
PY
  "$CC" -shared -fPIC -Wl,-soname,libasound.so.2 "$BUILD_DIR/asound_stub.c" -o "$SYSROOT/lib/libasound.so.2.0.0"
  ln -sf libasound.so.2.0.0 "$SYSROOT/lib/libasound.so.2"
  ln -sf libasound.so.2 "$SYSROOT/lib/libasound.so"
fi

# 3. Build static libpopt.a
if [ ! -f "$SYSROOT/lib/libpopt.a" ]; then
  echo "=== [3/6] Building static libpopt.a ==="
  mkdir -p "$BUILD_DIR/popt"
  cat > "$BUILD_DIR/popt/config.h" <<'EOF'
#define _GNU_SOURCE 1
#define PACKAGE "popt"
#define POPT_SYSCONFDIR "/etc"
#define HAVE_STDINT_H 1
#define HAVE_UNISTD_H 1
#define HAVE_ALLOCA_H 1
#define HAVE_FNMATCH_H 1
#define HAVE_GLOB_H 1
#define HAVE_GLOB_PATTERN_P 1
#define HAVE_STRERROR 1
#define HAVE_STPCPY 1
#define HAVE_SRANDOM 1
#define HAVE_GETUID 1
#define HAVE_GETEUID 1
#define HAVE_SECURE_GETENV 1
#define HAVE_VASPRINTF 1
#define HAVE_ASSERT_H 1
#define HAVE_LANGINFO_H 1
#define HAVE_FLOAT_H 1
#define HAVE_LIMITS_H 1
EOF
  POPT_OBJS=()
  for f in popt.c poptparse.c poptconfig.c popthelp.c poptint.c lookup3.c; do
    obj="$BUILD_DIR/popt/${f%.c}.o"
    "$CC" -Os -ffunction-sections -fdata-sections -DHAVE_CONFIG_H \
      -I"$BUILD_DIR/popt" -I"$SRC_DIR/popt/src" \
      -c "$SRC_DIR/popt/src/$f" -o "$obj"
    POPT_OBJS+=("$obj")
  done
  "$AR" rcs "$SYSROOT/lib/libpopt.a" "${POPT_OBJS[@]}"
  cp "$SRC_DIR/popt/src/popt.h" "$SYSROOT/include/popt.h"
fi

# 4. Build static libconfig.a
if [ ! -f "$SYSROOT/lib/libconfig.a" ]; then
  echo "=== [4/6] Building static libconfig.a ==="
  mkdir -p "$BUILD_DIR/libconfig"
  cmake -S "$SRC_DIR/libconfig" -B "$BUILD_DIR/libconfig" \
    -DCMAKE_POLICY_VERSION_MINIMUM=3.5 \
    -DCMAKE_SYSTEM_NAME=Linux \
    -DCMAKE_SYSTEM_PROCESSOR=arm \
    -DCMAKE_C_COMPILER="$CC" \
    -DCMAKE_CXX_COMPILER="$CXX" \
    -DCMAKE_AR="$AR" \
    -DCMAKE_RANLIB="$RANLIB" \
    -DCMAKE_BUILD_TYPE=MinSizeRel \
    -DCMAKE_C_FLAGS="-Os -ffunction-sections -fdata-sections" \
    -DCMAKE_INSTALL_PREFIX="$SYSROOT" \
    -DBUILD_SHARED_LIBS=OFF \
    -DBUILD_EXAMPLES=OFF \
    -DBUILD_TESTS=OFF
  cmake --build "$BUILD_DIR/libconfig" --target config -j"$NCPU"
  cp "$BUILD_DIR/libconfig/lib/libconfig.a" "$SYSROOT/lib/libconfig.a" 2>/dev/null || \
    find "$BUILD_DIR/libconfig" -name "libconfig.a" -exec cp {} "$SYSROOT/lib/libconfig.a" \;
  cp "$SRC_DIR/libconfig/lib/libconfig.h" "$SYSROOT/include/libconfig.h"
fi

# 5. Build static mbedtls 2.28 (libmbedtls.a, libmbedx509.a, libmbedcrypto.a)
if [ ! -f "$SYSROOT/lib/libmbedtls.a" ]; then
  echo "=== [5/6] Building static mbedtls 2.28 ==="
  mkdir -p "$BUILD_DIR/mbedtls"
  cmake -S "$SRC_DIR/mbedtls" -B "$BUILD_DIR/mbedtls" \
    -DCMAKE_POLICY_VERSION_MINIMUM=3.5 \
    -DCMAKE_SYSTEM_NAME=Linux \
    -DCMAKE_SYSTEM_PROCESSOR=arm \
    -DCMAKE_C_COMPILER="$CC" \
    -DCMAKE_AR="$AR" \
    -DCMAKE_RANLIB="$RANLIB" \
    -DCMAKE_BUILD_TYPE=MinSizeRel \
    -DCMAKE_C_FLAGS="-Os -ffunction-sections -fdata-sections" \
    -DCMAKE_INSTALL_PREFIX="$SYSROOT" \
    -DENABLE_TESTING=OFF \
    -DENABLE_PROGRAMS=OFF \
    -DUSE_SHARED_MBEDTLS_LIBRARY=OFF \
    -DUSE_STATIC_MBEDTLS_LIBRARY=ON
  cmake --build "$BUILD_DIR/mbedtls" -j"$NCPU"
  cmake --install "$BUILD_DIR/mbedtls"
fi

# 6. Build shairport-sync (AirPlay 1, ALSA + mbedtls + dns_sd + tinysvcmdns)
echo "=== [6/6] Building shairport-sync (AirPlay 1) ==="
# Ensure two upstream 4.3.7 bugs are patched cleanly:
# (a) mdns_dns_sd.c: stpcpy() writes trailing NUL 1 byte past malloc(length), corrupting glibc heap
# (b) mdns.c: warn("%s mDNS backend not found") missing format argument
python3 - "$SRC_DIR/shairport-sync/mdns_dns_sd.c" "$SRC_DIR/shairport-sync/mdns.c" <<'PY'
import pathlib, sys
p1, p2 = pathlib.Path(sys.argv[1]), pathlib.Path(sys.argv[2])
t1 = p1.read_text()
if "malloc(length * sizeof(char))" in t1:
    p1.write_text(t1.replace("malloc(length * sizeof(char))", "malloc((length + 1) * sizeof(char))"))
t2 = p2.read_text()
if 'warn("%s mDNS backend not found");' in t2:
    p2.write_text(t2.replace('warn("%s mDNS backend not found");', 'warn("%s mDNS backend not found", config.mdns_name);'))
PY
cd "$SRC_DIR/shairport-sync"
if [ ! -f configure ]; then
  autoreconf -fi
fi
mkdir -p "$BUILD_DIR/shairport-sync"
cd "$BUILD_DIR/shairport-sync"
CFLAGS="-Os -ffunction-sections -fdata-sections -I$SYSROOT/include" \
CXXFLAGS="-Os -ffunction-sections -fdata-sections -I$SYSROOT/include" \
LDFLAGS="-L$SYSROOT/lib -Wl,--gc-sections -Wl,-z,max-page-size=4096" \
LIBS="-lmbedtls -lmbedx509 -lmbedcrypto -lpthread -lm -lrt -ldl" \
"$SRC_DIR/shairport-sync/configure" \
  --host=arm-linux-gnueabihf \
  --prefix=/usr \
  --sysconfdir=/data/xiaoai \
  --without-pkg-config \
  --with-alsa \
  --with-ssl=mbedtls \
  --with-dns_sd \
  --with-tinysvcmdns \
  --with-stdout \
  --with-pipe \
  --without-configfiles

make -j"$NCPU"
cp "$BUILD_DIR/shairport-sync/shairport-sync" "$OUT_BIN"
if [ -n "$STRIP_TOOL" ]; then
  "$STRIP_TOOL" --strip-all "$OUT_BIN"
else
  "$ZIG" objcopy --strip-all "$OUT_BIN" "$OUT_BIN.stripped" && mv "$OUT_BIN.stripped" "$OUT_BIN"
fi

echo "=== Build complete ==="
ls -lh "$OUT_BIN"
file "$OUT_BIN"
if [ -n "$READELF_TOOL" ]; then
  "$READELF_TOOL" -d "$OUT_BIN" | grep NEEDED || true
fi
