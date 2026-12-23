#!/bin/bash
# Idempotent installer / upgrader for the liverecsync remote Agent.
# First install initializes stable config/certs/data/logs; upgrades only add a versioned release
# and atomically switch the current symlink, preserving all host identity and recordings.
set -euo pipefail

if [ "${EUID}" -ne 0 ]; then
  echo "请使用 root 执行：sudo bash install.sh" >&2
  exit 1
fi
ARCH="$(uname -m)"
if [ "${ARCH}" != "x86_64" ]; then
  echo "当前部署包仅支持 Linux x86_64，检测到：${ARCH}" >&2
  exit 1
fi
if ! command -v systemctl >/dev/null 2>&1; then
  echo "未检测到 systemd，无法安装 Agent 服务" >&2
  exit 1
fi

SRC_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
ROOT="/opt/liverecsync"
VERSION="$(cat "${SRC_DIR}/VERSION" 2>/dev/null | tr -d '[:space:]')"
[ -n "${VERSION}" ] || VERSION="unknown"
RELEASE="${ROOT}/releases/${VERSION}"
UPGRADE=0
if [ -e "${ROOT}/current" ]; then UPGRADE=1; fi

echo "==> liverecsync remote ${UPGRADE:+upgrade }version ${VERSION}"
if [ -f "${SRC_DIR}/MANIFEST.sha256" ]; then
  (cd "${SRC_DIR}" && sha256sum -c MANIFEST.sha256 >/dev/null) || {
    echo "部署包校验失败：MANIFEST.sha256 不匹配" >&2
    exit 1
  }
fi

install -d -m 755 "${ROOT}" "${ROOT}/bin" "${ROOT}/config" "${ROOT}/certs" "${ROOT}/data" "${ROOT}/recordings" "${ROOT}/logs" "${ROOT}/run" "${ROOT}/releases" "${ROOT}/updates"
install -d -m 755 "${RELEASE}/bin"
for name in liverecsync-agent hysteria ffmpeg ffprobe; do
  if [ -f "${SRC_DIR}/bin/${name}" ]; then
    install -m 0755 "${SRC_DIR}/bin/${name}" "${RELEASE}/bin/${name}"
  fi
done

# Stable identity: never overwrite existing config/certs on re-install/upgrade.
if [ ! -f "${ROOT}/config/agent.json" ]; then
  install -m 0644 "${SRC_DIR}/config/agent.json" "${ROOT}/config/agent.json"
fi
if [ ! -f "${ROOT}/config/hysteria.yaml" ]; then
  install -m 0644 "${SRC_DIR}/config/hysteria.yaml" "${ROOT}/config/hysteria.yaml"
fi
if [ ! -f "${ROOT}/certs/ca.crt" ]; then
  install -m 0644 "${SRC_DIR}/certs/ca.crt" "${ROOT}/certs/ca.crt"
fi
if [ ! -f "${ROOT}/certs/server.crt" ]; then
  install -m 0644 "${SRC_DIR}/certs/server.crt" "${ROOT}/certs/server.crt"
fi
if [ ! -f "${ROOT}/certs/server.key" ]; then
  install -m 0600 "${SRC_DIR}/certs/server.key" "${ROOT}/certs/server.key"
fi
chmod 0600 "${ROOT}/config/agent.json" "${ROOT}/config/hysteria.yaml" "${ROOT}/certs/server.key" 2>/dev/null || true

OLD_TARGET=""
if [ -L "${ROOT}/current" ]; then OLD_TARGET="$(readlink "${ROOT}/current")"; fi
OLD_HY=""
if [ -n "${OLD_TARGET}" ] && [ -x "${ROOT}/${OLD_TARGET}/bin/hysteria" ]; then OLD_HY="$(sha256sum "${ROOT}/${OLD_TARGET}/bin/hysteria" | awk '{print $1}')"; fi
NEW_HY=""
if [ -f "${RELEASE}/bin/hysteria" ]; then NEW_HY="$(sha256sum "${RELEASE}/bin/hysteria" | awk '{print $1}')"; fi

install -m 0644 "${SRC_DIR}/systemd/liverecsync-net.service" /etc/systemd/system/liverecsync-net.service
install -m 0644 "${SRC_DIR}/systemd/liverecsync-hysteria.service" /etc/systemd/system/liverecsync-hysteria.service
install -m 0644 "${SRC_DIR}/systemd/liverecsync-agent.service" /etc/systemd/system/liverecsync-agent.service

ln -sfn "releases/${VERSION}" "${ROOT}/current.next"
mv -Tf "${ROOT}/current.next" "${ROOT}/current"
if [ -n "${OLD_TARGET}" ] && [ "${OLD_TARGET}" != "releases/${VERSION}" ]; then
  ln -sfn "${OLD_TARGET}" "${ROOT}/previous"
fi
for name in liverecsync-agent hysteria ffmpeg ffprobe; do
  if [ -f "${RELEASE}/bin/${name}" ]; then
    ln -sfn "../current/bin/${name}" "${ROOT}/bin/${name}"
  else
    rm -f "${ROOT}/bin/${name}"
  fi
done
touch "${ROOT}/logs/agent.log" "${ROOT}/logs/hysteria.log" "${ROOT}/logs/net.log" "${ROOT}/logs/audit.log"

systemctl daemon-reload
systemctl enable liverecsync-net.service liverecsync-hysteria.service liverecsync-agent.service >/dev/null 2>&1 || true
systemctl restart liverecsync-net.service
if [ ! -x "${ROOT}/bin/hysteria" ] || [ ! -x "${ROOT}/bin/ffmpeg" ] || [ ! -x "${ROOT}/bin/ffprobe" ]; then
  echo "==> downloading runtime components (Hysteria 2 / FFmpeg) on the remote host"
  "${ROOT}/bin/liverecsync-agent" ensure-components || echo "WARN: runtime component download failed; Agent will retry in background" >&2
fi
if [ "${UPGRADE}" = "0" ] || [ -z "${OLD_HY}" ] || [ "${OLD_HY}" != "${NEW_HY}" ]; then
  systemctl restart liverecsync-hysteria.service
fi
systemctl restart liverecsync-agent.service

# Health check: old Agent binary is still kept in previous release and can be rolled back by
# switching current back and restarting services if the new release fails to become active.
sleep 1
if ! systemctl is-active --quiet liverecsync-agent.service; then
  echo "新版本 Agent 未能启动，尝试回滚" >&2
  if [ -n "${OLD_TARGET}" ] && [ -x "${ROOT}/${OLD_TARGET}/bin/liverecsync-agent" ]; then
    ln -sfn "${OLD_TARGET}" "${ROOT}/current.rollback"
    mv -Tf "${ROOT}/current.rollback" "${ROOT}/current"
    for name in liverecsync-agent hysteria ffmpeg ffprobe; do ln -sfn "../current/bin/${name}" "${ROOT}/bin/${name}"; done
    systemctl restart liverecsync-hysteria.service || true
    systemctl restart liverecsync-agent.service || true
  fi
  exit 1
fi

echo "liverecsync remote Agent 已安装到 ${ROOT}（版本 ${VERSION}）"
echo "当前版本：${ROOT}/current；上一版本：${ROOT}/previous"
echo "配置、证书、数据、录像和日志均保留在 ${ROOT} 的稳定目录中"
