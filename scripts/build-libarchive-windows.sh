#!/bin/sh
# Build a static libarchive.a for x86_64-pc-windows-gnu from the official
# libarchive v3.8.11 release source, using zig cc as the cross compiler.
# Output: third_party/libarchive/x86_64-pc-windows-gnu/libarchive.a
#
# Requires: zig (on PATH or $ZIG_BIN), cmake, curl or wget, python3, make.
# Optional compression libs are disabled: the embedded copy is only used as
# a RAR/7z fallback when no system bsdtar exists (ZIP has its own engine,
# tar.gz keeps using the system tar/bsdtar), so zlib/bzip2/lzma/zstd off
# keeps the artifact small and dependency-free beyond bcrypt/xmllite.
set -eu
cd "$(dirname "$0")/.."
ROOT=$(pwd)

ZIG_BIN=${ZIG_BIN:-zig}
ZIG_HOME=$(dirname "$(readlink -f "$(command -v "$ZIG_BIN")")")
VER=3.8.11
SHA256=900fe9fc7237c2b04f090f3c3648de8fe597525771f5035016537ce2d667d12b
WORK=${TMPDIR:-/tmp}/streamextract-libarchive-build
SRC=$WORK/libarchive-$VER.tar.gz
mkdir -p "$WORK"

if [ ! -f "$SRC" ]; then
  echo "downloading libarchive $VER source..."
  curl -fsSL -o "$SRC" "https://github.com/libarchive/libarchive/releases/download/v$VER/libarchive-$VER.tar.gz"
fi
echo "$SHA256  $SRC" | sha256sum -c -
rm -rf "$WORK/libarchive-$VER" "$WORK/build-win"
tar -xzf "$SRC" -C "$WORK"

# zig-cc wrapper: always windows-gnu, strips rust/cmake --target= args.
cat > "$WORK/cc-mingw" <<PYEOF
#!/usr/bin/env python3
import subprocess, sys
out = []
for a in sys.argv[1:]:
    if a.startswith("--target="):
        continue
    if a.startswith("-l:"):
        name = a[3:]
        if name.startswith("lib"): name = name[3:]
        if name.endswith(".a"): name = name[:-2]
        a = "-l" + name
    out.append(a)
sys.exit(subprocess.run(["$ZIG_BIN", "cc", "-target", "x86_64-windows-gnu"] + out).returncode)
PYEOF
chmod +x "$WORK/cc-mingw"

cat > "$WORK/toolchain.cmake" <<EOF
set(CMAKE_SYSTEM_NAME Windows)
set(CMAKE_C_COMPILER $WORK/cc-mingw)
set(CMAKE_CXX_COMPILER $WORK/cc-mingw)
set(CMAKE_FIND_ROOT_PATH_MODE_PROGRAM NEVER)
set(CMAKE_C_IMPLICIT_INCLUDE_DIRECTORIES "$ZIG_HOME/lib/libc/mingw/include;$ZIG_HOME/lib/include")
set(CMAKE_CXX_IMPLICIT_INCLUDE_DIRECTORIES "$ZIG_HOME/lib/libc/mingw/include;$ZIG_HOME/lib/include")
EOF

cmake -S "$WORK/libarchive-$VER" -B "$WORK/build-win" \
  -DCMAKE_TOOLCHAIN_FILE="$WORK/toolchain.cmake" \
  -DCMAKE_BUILD_TYPE=Release \
  -DBUILD_SHARED_LIBS=OFF \
  -DENABLE_ACL=OFF -DENABLE_XATTR=OFF -DENABLE_TEST=OFF -DENABLE_CPIO=OFF \
  -DENABLE_OPENSSL=OFF -DENABLE_NETTLE=OFF -DENABLE_LZMA=OFF -DENABLE_LZ4=OFF \
  -DENABLE_ZSTD=OFF -DENABLE_BZIP2=OFF -DENABLE_ZLIB=OFF -DENABLE_LZO=OFF \
  -DENABLE_LIBXML2=OFF -DENABLE_ICONV=OFF \
  -DENABLE_PCREPOSIX=OFF -DENABLE_PCRE2POSIX=OFF

# Workaround: CMake's compiler detection picks up the host's /usr/include
# from zig cc's verbose search list; remove it from generated responses.
find "$WORK/build-win" -name 'includes_*.rsp' -exec sed -i 's| -I/usr/include||g; s|-I/usr/include ||g' {} +

cmake --build "$WORK/build-win" --target archive_static -j"${JOBS:-8}"

OUT=third_party/libarchive/x86_64-pc-windows-gnu
mkdir -p "$OUT"
cp "$WORK/build-win/libarchive/libarchive.a" "$OUT/libarchive.a"
"$ZIG_BIN" objcopy --strip-all "$OUT/libarchive.a" 2>/dev/null || true
echo "built $OUT/libarchive.a"
ls -lh "$OUT/libarchive.a"
echo "source: libarchive $VER (sha256 $SHA256), see scripts/build-libarchive-windows.sh"
