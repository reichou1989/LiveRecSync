#!/bin/bash
# 直播录传 LiveRecSync —— VPS 端一键安装
set -euo pipefail

TOKEN=""; HOSTS=""; PORT=50506; OBFS=""; PIN=""
while [ $# -gt 0 ]; do
  case "$1" in
    --token) TOKEN="${2:-}"; shift 2 ;;
    --hosts) HOSTS="${2:-}"; shift 2 ;;
    --port) PORT="${2:-}"; shift 2 ;;
    --obfs) OBFS="${2:-}"; shift 2 ;;
    --pin) PIN="${2:-}"; shift 2 ;;
    *) echo "未知参数：$1"; exit 1 ;;
  esac
done

[ "$(id -u)" -eq 0 ] || { echo "请用 root 执行"; exit 1; }
[ -n "$TOKEN" ] && [ -n "$HOSTS" ] && [ -n "$OBFS" ] && [ -n "$PIN" ] || { echo "参数不完整"; exit 1; }
command -v systemctl >/dev/null 2>&1 || { echo "需要 systemd"; exit 1; }
command -v curl >/dev/null 2>&1 || { echo "需要 curl"; exit 1; }

ARCH="$(uname -m)"
case "$ARCH" in
  x86_64) GOARCH=amd64 ;;
  aarch64|arm64) GOARCH=arm64 ;;
  *) echo "不支持的架构：$ARCH"; exit 1 ;;
esac

if ! command -v ffmpeg >/dev/null 2>&1; then
  echo "==> 安装 ffmpeg"
  if command -v apt-get >/dev/null 2>&1; then
    DEBIAN_FRONTEND=noninteractive apt-get update -y >/dev/null 2>&1 || true
    DEBIAN_FRONTEND=noninteractive apt-get install -y ffmpeg >/dev/null 2>&1 || echo "ffmpeg 安装失败，请手动安装后执行 systemctl restart liverecsync-vps"
  else
    echo "未找到 apt-get，请手动安装 ffmpeg 后执行 systemctl restart liverecsync-vps"
  fi
fi

BASE="https://github.com/reichou1989/LiveRecSync/releases/latest/download"
TARBALL="liverecsync-vps_linux_${GOARCH}.tar.gz"
TMP="$(mktemp -d)"
trap 'rm -rf "$TMP"' EXIT

echo "==> 下载程序（linux/${GOARCH}）"
curl -fsSL "$BASE/$TARBALL" -o "$TMP/$TARBALL"
curl -fsSL "$BASE/$TARBALL.sha256" -o "$TMP/$TARBALL.sha256"
( cd "$TMP" && sha256sum -c "$TARBALL.sha256" ) || { echo "程序校验失败，已停止"; exit 1; }

mkdir -p /opt/liverecsync
tar -xzf "$TMP/$TARBALL" -C /opt/liverecsync
chmod 0755 /opt/liverecsync/liverecsync-vps
rm -f /opt/liverecsync/registered

HOSTS_JSON="$(printf '%s' "$HOSTS" | awk -F, '{n=0; for(i=1;i<=NF;i++){gsub(/^[ \t]+|[ \t]+$/,"",$i); if($i!=""){printf "%s\"%s\"", (n++?",":""), $i}}}')"
[ -n "$HOSTS_JSON" ] || { echo "线路地址为空"; exit 1; }

cat > /opt/liverecsync/config.json <<CONF
{
  "token": "$TOKEN",
  "hosts": [$HOSTS_JSON],
  "port": $PORT,
  "obfs": "$OBFS",
  "pin": "$PIN",
  "control": "127.0.0.1:38471"
}
CONF
chmod 600 /opt/liverecsync/config.json

cat > /etc/systemd/system/liverecsync-vps.service <<'UNIT'
[Unit]
Description=LiveRecSync VPS Agent
After=network-online.target
Wants=network-online.target

[Service]
Type=simple
ExecStart=/opt/liverecsync/liverecsync-vps -config /opt/liverecsync/config.json
Restart=always
RestartSec=5

[Install]
WantedBy=multi-user.target
UNIT

systemctl daemon-reload
systemctl enable liverecsync-vps >/dev/null 2>&1 || true
systemctl restart liverecsync-vps

echo "==> 等待 NAS 确认接入"
for _ in $(seq 1 30); do
  if [ -f /opt/liverecsync/registered ]; then
    echo "接入成功。程序目录：/opt/liverecsync/"
    exit 0
  fi
  sleep 2
done

echo "接入超时，最近日志："
journalctl -u liverecsync-vps -n 20 --no-pager || true
echo "请确认 NAS 已开启回传，并在路由器/防火墙同时放行 TCP 与 UDP 的同一端口（默认 50506）。"
exit 1
