#!/bin/bash
# LiveRecSync public Agent installer (Linux x86_64 + systemd).
# Usage: curl -fsSL https://github.com/reichou1989/LiveRecSync/releases/latest/download/install-agent.sh | sudo bash
set -euo pipefail
if [ "${EUID}" -ne 0 ]; then echo "请使用 root 执行：sudo bash install-agent.sh" >&2; exit 1; fi
ARCH="$(uname -m)"
if [ "${ARCH}" != "x86_64" ]; then echo "当前安装脚本仅支持 Linux x86_64，检测到 ${ARCH}" >&2; exit 1; fi
command -v systemctl >/dev/null 2>&1 || { echo "未检测到 systemd" >&2; exit 1; }
REPO="${LIVERECSYNC_REPO:-https://github.com/reichou1989/LiveRecSync}"
VERSION="${LIVERECSYNC_AGENT_VERSION:-latest}"
ROOT="/opt/liverecsync"
TMP="$(mktemp -d)"
trap 'rm -rf "$TMP"' EXIT

# FFmpeg is distributed as .tar.xz; GNU/busybox tar need an external xz binary to unpack it.
# Install it automatically when the host is missing it; the Agent also has a Python lzma fallback.
ensure_xz() {
  if command -v xz >/dev/null 2>&1; then
    return 0
  fi
  echo "==> 未检测到 xz，尝试自动安装 FFmpeg 解压依赖"
  if command -v apt-get >/dev/null 2>&1; then
    DEBIAN_FRONTEND=noninteractive apt-get update -qq >/dev/null 2>&1 || true
    DEBIAN_FRONTEND=noninteractive apt-get install -y -qq xz-utils >/dev/null 2>&1 || true
  elif command -v dnf >/dev/null 2>&1; then
    dnf install -y xz >/dev/null 2>&1 || true
  elif command -v yum >/dev/null 2>&1; then
    yum install -y xz >/dev/null 2>&1 || true
  elif command -v apk >/dev/null 2>&1; then
    apk add --no-cache xz >/dev/null 2>&1 || true
  elif command -v zypper >/dev/null 2>&1; then
    zypper --non-interactive install xz >/dev/null 2>&1 || true
  elif command -v pacman >/dev/null 2>&1; then
    pacman -Sy --noconfirm xz >/dev/null 2>&1 || true
  fi
  if command -v xz >/dev/null 2>&1; then
    echo "==> xz 解压依赖已就绪"
  else
    echo "==> 警告：xz 仍不可用，将尝试 Agent 内置 Python lzma 回退解压；若失败请手动安装 xz-utils（Debian/Ubuntu）或 xz（RHEL/Fedora/Alpine）后重新运行本脚本"
  fi
}

if [ "${VERSION}" = "latest" ]; then
  BASE="${REPO}/releases/latest/download"
else
  BASE="${REPO}/releases/download/${VERSION}"
fi
echo "==> 下载 LiveRecSync Agent (${VERSION})"
curl -fL --retry 3 --connect-timeout 15 -o "$TMP/liverecsync-agent-linux-amd64" "${BASE}/liverecsync-agent-linux-amd64"
curl -fL --retry 3 --connect-timeout 15 -o "$TMP/SHA256SUMS" "${BASE}/SHA256SUMS"
(cd "$TMP" && grep ' liverecsync-agent-linux-amd64$' SHA256SUMS | sha256sum -c -)
install -d -m 755 "$ROOT" "$ROOT/bin" "$ROOT/config" "$ROOT/certs" "$ROOT/data" "$ROOT/recordings" "$ROOT/logs" "$ROOT/run" "$ROOT/releases" "$ROOT/updates"
install -m 0755 "$TMP/liverecsync-agent-linux-amd64" "$ROOT/bin/liverecsync-agent"
echo "==> 下载并校验运行时组件 Hysteria 2 / FFmpeg"
ensure_xz
"$ROOT/bin/liverecsync-agent" ensure-components
cat > /etc/systemd/system/liverecsync-agent.service <<'EOF'
[Unit]
Description=LiveRecSync Remote Agent
After=network-online.target liverecsync-hysteria.service
Wants=network-online.target

[Service]
Type=simple
ExecStart=/opt/liverecsync/bin/liverecsync-agent serve
StandardOutput=append:/opt/liverecsync/logs/agent.log
StandardError=append:/opt/liverecsync/logs/agent.log
KillMode=process
Restart=always
RestartSec=3

[Install]
WantedBy=multi-user.target
EOF
cat > /etc/systemd/system/liverecsync-hysteria.service <<'EOF'
[Unit]
Description=LiveRecSync Hysteria 2 Server
After=network-online.target
Wants=network-online.target

[Service]
Type=simple
ExecStart=/opt/liverecsync/bin/hysteria server -c /opt/liverecsync/config/hysteria.yaml
StandardOutput=append:/opt/liverecsync/logs/hysteria.log
StandardError=append:/opt/liverecsync/logs/hysteria.log
Restart=always
RestartSec=3

[Install]
WantedBy=multi-user.target
EOF
systemctl daemon-reload
systemctl enable liverecsync-agent.service liverecsync-hysteria.service >/dev/null 2>&1 || true
systemctl restart liverecsync-hysteria.service
systemctl restart liverecsync-agent.service
echo "LiveRecSync Agent 已安装到 ${ROOT}"
echo "下一步：在远程主机执行 sudo ${ROOT}/bin/liverecsync-agent enroll"
echo "然后在 App 远程主机页点击“现场配对”，粘贴 enroll_port、pairing_code 与 enroll_fingerprint（证书指纹）完成每台主机独立凭据下发。"
