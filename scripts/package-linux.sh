#!/usr/bin/env bash
set -euo pipefail

# Package the compiled Linux release binary into:
#   1. <out>/xiaobaiyun-linux-<arch>              (standalone binary, used by auto-updater)
#   2. <out>/xiaobaiyun-linux-<arch>.tar.gz       (portable archive with desktop entry & icons)
#   3. <out>/xiaobaiyun_<version>_<deb_arch>.deb  (Debian/Ubuntu/Pop!_OS package, if dpkg-deb exists)

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
RAW_VERSION="${1:-}"
OUT_DIR="${2:-$ROOT/dist}"
BIN="${3:-$ROOT/target/release/xiaobaiyun}"

if [ ! -f "$BIN" ]; then
    echo "error: release binary not found at $BIN (run cargo build --release first)" >&2
    exit 1
fi

if [ -z "$RAW_VERSION" ]; then
    VERSION="$(sed -n 's/^version = "\(.*\)"/\1/p' "$ROOT/Cargo.toml" | head -n 1)"
else
    VERSION="${RAW_VERSION#v}"
fi

if [ -z "$VERSION" ]; then
    echo "error: could not determine package version" >&2
    exit 1
fi

ARCH="$(uname -m)"
case "$ARCH" in
    x86_64)  DEB_ARCH="amd64" ;;
    aarch64) DEB_ARCH="arm64" ;;
    *)       DEB_ARCH="$ARCH" ;;
esac

mkdir -p "$OUT_DIR"
WORK="$(mktemp -d)"
trap 'rm -rf "$WORK"' EXIT

# 1. Standalone executable (matches ASSET in src/update.rs).
STANDALONE="$OUT_DIR/xiaobaiyun-linux-${ARCH}"
cp "$BIN" "$STANDALONE"
chmod 0755 "$STANDALONE"

# 2. Portable tarball.
STAGE="$WORK/xiaobaiyun-${VERSION}-linux-${ARCH}"
mkdir -p "$STAGE"
cp "$BIN" "$STAGE/xiaobaiyun"
chmod 0755 "$STAGE/xiaobaiyun"
cp "$ROOT/assets/xiaobaiyun.desktop" "$STAGE/xiaobaiyun.desktop"
cp "$ROOT/assets/logo-128.png" "$STAGE/xiaobaiyun.png"
cp "$ROOT/assets/logo.svg" "$STAGE/xiaobaiyun.svg"
cp "$ROOT/README.md" "$ROOT/LICENSE" "$STAGE/"
TARBALL="$OUT_DIR/xiaobaiyun-linux-${ARCH}.tar.gz"
tar -C "$WORK" -czf "$TARBALL" "$(basename "$STAGE")"

# 3. Debian package.
if command -v dpkg-deb >/dev/null 2>&1; then
    DEB_ROOT="$WORK/deb"
    mkdir -p \
        "$DEB_ROOT/DEBIAN" \
        "$DEB_ROOT/usr/bin" \
        "$DEB_ROOT/usr/share/applications" \
        "$DEB_ROOT/usr/share/icons/hicolor/128x128/apps" \
        "$DEB_ROOT/usr/share/icons/hicolor/scalable/apps" \
        "$DEB_ROOT/usr/share/doc/xiaobaiyun"

    install -m 0755 "$BIN" "$DEB_ROOT/usr/bin/xiaobaiyun"
    install -m 0644 "$ROOT/assets/xiaobaiyun.desktop" "$DEB_ROOT/usr/share/applications/xiaobaiyun.desktop"
    install -m 0644 "$ROOT/assets/logo-128.png" "$DEB_ROOT/usr/share/icons/hicolor/128x128/apps/xiaobaiyun.png"
    install -m 0644 "$ROOT/assets/logo.svg" "$DEB_ROOT/usr/share/icons/hicolor/scalable/apps/xiaobaiyun.svg"
    install -m 0644 "$ROOT/LICENSE" "$DEB_ROOT/usr/share/doc/xiaobaiyun/copyright"
    install -m 0644 "$ROOT/README.md" "$DEB_ROOT/usr/share/doc/xiaobaiyun/README.md"

    INSTALLED_KB="$(du -sk "$DEB_ROOT/usr" | awk '{print $1}')"
    cat > "$DEB_ROOT/DEBIAN/control" <<EOF
Package: xiaobaiyun
Version: ${VERSION}
Section: utils
Priority: optional
Architecture: ${DEB_ARCH}
Installed-Size: ${INSTALLED_KB}
Depends: libc6, libfontconfig1
Recommends: tesseract-ocr, tesseract-ocr-chi-sim
Maintainer: XiaoBaiYun Contributors <https://github.com/noeigenstate/clouds>
Homepage: https://github.com/noeigenstate/clouds
Description: Floating cloud screen translator (Chinese <-> English)
 XiaoBaiYun is a little white cloud that floats on your screen and translates
 whatever text you select between Chinese and English.
EOF

    DEB_PATH="$OUT_DIR/xiaobaiyun_${VERSION}_${DEB_ARCH}.deb"
    dpkg-deb --root-owner-group --build "$DEB_ROOT" "$DEB_PATH" >/dev/null
fi

ls -lh "$OUT_DIR"
