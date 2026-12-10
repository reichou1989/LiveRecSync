#!/bin/bash
# Build the fnOS fpk package.
#   ./scripts/build-fpk.sh [x86|arm]
# Environment:
#   FNPACK=/path/to/fnpack   fnpack binary (default: fnpack from PATH)
#   NOSIGN=1                 build without signing (local debugging only)
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
ARCH="${1:-x86}"
case "$ARCH" in
  x86) GOARCH=amd64 ;;
  arm) GOARCH=arm64 ;;
  *) echo "usage: $0 [x86|arm]" >&2; exit 1 ;;
esac

FNPACK="${FNPACK:-fnpack}"
command -v "$FNPACK" >/dev/null 2>&1 || { echo "fnpack not found: $FNPACK" >&2; exit 1; }

mkdir -p "$ROOT/dist" "$ROOT/fpk/app/server"

echo "==> building frontend"
(cd "$ROOT/web" && npm run build)

echo "==> building server (linux/$GOARCH)"
CGO_ENABLED=0 GOOS=linux GOARCH="$GOARCH" go build -trimpath -ldflags "-s -w" \
  -o "$ROOT/fpk/app/server/liverecsync" "$ROOT/cmd/liverecsync"
chmod +x "$ROOT/fpk/app/server/liverecsync"

# yt-dlp is downloaded by the app at runtime (settings -> 依赖与更新), not bundled.
rm -f "$ROOT/fpk/app/server/yt-dlp" "$ROOT/fpk/app/server/yt-dlp.exe"

# keep the manifest platform in sync with the binary
sed -i "s/^platform=.*/platform=$ARCH/" "$ROOT/fpk/manifest"

echo "==> packaging"
cd "$ROOT/dist"
if [ "${NOSIGN:-0}" = "1" ]; then
  "$FNPACK" build -d "$ROOT/fpk" --nosign
else
  "$FNPACK" build -d "$ROOT/fpk"
fi

# Archive every build: 归档/<version>/liverecsync_<version>_<arch>.fpk + build info.
VERSION="$(grep -E '^version=' "$ROOT/fpk/manifest" | head -1 | cut -d= -f2 | tr -d '[:space:]')"
ARCHIVE="$ROOT/归档/$VERSION"
mkdir -p "$ARCHIVE"
OUT="$ARCHIVE/liverecsync_${VERSION}_${ARCH}.fpk"
cp "$ROOT/dist/liverecsync.fpk" "$OUT"
{
  echo "版本: $VERSION"
  echo "架构: $ARCH"
  echo "构建时间: $(date '+%Y-%m-%d %H:%M:%S')"
  echo "文件: liverecsync_${VERSION}_${ARCH}.fpk"
  echo "大小: $(stat -c%s "$OUT") 字节"
  echo "SHA256: $(sha256sum "$OUT" | cut -d' ' -f1)"
} > "$ARCHIVE/构建信息.txt"

ls -la "$ROOT/dist"
echo "archived: $OUT"
