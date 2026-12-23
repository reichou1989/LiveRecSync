#!/bin/bash
# Fetch pinned self-contained remote assets into assets/remote when absent.
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
DEST="$ROOT/assets/remote"
HYSTERIA_VERSION="${HYSTERIA_VERSION:-v2.14.1}"
FFMPEG_URL="${FFMPEG_STATIC_URL:-https://github.com/FFmpeg-Builds/FFmpeg-Builds/releases/download/latest/ffmpeg-n8.1-latest-linux64-gpl-8.1.tar.xz}"
HYSTERIA_URL="${HYSTERIA_URL:-https://github.com/HyNetworks/hysteria/releases/download/app/${HYSTERIA_VERSION}/hysteria-linux-amd64}"
GITHUB_PROXY="${GITHUB_PROXY:-}"

[ -d "$DEST" ] || mkdir -p "$DEST"
if [ ! -x "$DEST/hysteria" ]; then
  echo "==> downloading Hysteria 2 ${HYSTERIA_VERSION}"
  TMP="$(mktemp)"
  if ! curl -fL --retry 3 --connect-timeout 15 -o "$TMP" "${GITHUB_PROXY}${HYSTERIA_URL}"; then
    rm -f "$TMP"
    echo "ERROR: 下载 Hysteria 2 失败。可手动下载 hysteria-linux-amd64 到 $DEST/hysteria 并 chmod +x。" >&2
    exit 1
  fi
  install -m 0755 "$TMP" "$DEST/hysteria"
  rm -f "$TMP"
fi

if [ ! -x "$DEST/ffmpeg" ] || [ ! -x "$DEST/ffprobe" ]; then
  echo "==> downloading static FFmpeg (BtbN n8.1 linux64 gpl)"
  TMPDIR="$(mktemp -d)"
  if ! curl -fL --retry 3 --connect-timeout 15 -o "$TMPDIR/ffmpeg.tar.xz" "$FFMPEG_URL"; then
    rm -rf "$TMPDIR"
    echo "ERROR: 下载静态 FFmpeg 失败。可手动解压 ffmpeg/ffprobe 到 $DEST/。" >&2
    exit 1
  fi
  tar -xJf "$TMPDIR/ffmpeg.tar.xz" -C "$TMPDIR" --wildcards '*/bin/ffmpeg' '*/bin/ffprobe'
  D="$(find "$TMPDIR" -maxdepth 3 -type f -name ffmpeg | head -n 1 | xargs dirname)"
  install -m 0755 "$D/ffmpeg" "$DEST/ffmpeg"
  install -m 0755 "$D/ffprobe" "$DEST/ffprobe"
  rm -rf "$TMPDIR"
fi

echo "==> remote components ready in $DEST"
"$DEST/hysteria" version 2>/dev/null | tail -n 6 || true
"$DEST/ffmpeg" -version | head -n 1
