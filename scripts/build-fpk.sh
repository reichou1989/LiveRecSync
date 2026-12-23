#!/bin/bash
# Build the Rust release binary and package a developer-signed FPK.
# Run on the fnOS VM from the repository root: bash scripts/build-fpk.sh
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"
TARGET_DIR="${CARGO_TARGET_DIR:-$ROOT/target}"
export PATH="${HOME}/.cargo/bin:${PATH}"
VERSION="$(awk -F'=' '/^version[[:space:]]*=/{gsub(/[[:space:]]/,"",$2); print $2; exit}' fpk/manifest)"
APPNAME="$(awk -F'=' '/^appname[[:space:]]*=/{gsub(/[[:space:]]/,"",$2); print $2; exit}' fpk/manifest)"
OS_MIN_VERSION="$(awk -F'=' '/^os_min_version[[:space:]]*=/{gsub(/[[:space:]]/,"",$2); print $2; exit}' fpk/manifest)"
# The app uses the unified gateway (>= 1.1.3100) and fnOS Open API file
# interfaces trim.file.userAccess / trim.file.userAcl / trim.file.path (>= 1.2.0401).
REQUIRED_OS_MIN_VERSION="1.2.0401"
SIGN_CERT="${SIGN_CERT:-$ROOT/signing/developer.crt}"
SIGN_KEY="${SIGN_KEY:-$ROOT/signing/developer.key}"

if [ -z "$OS_MIN_VERSION" ]; then
    echo "ERROR: fpk/manifest must declare os_min_version (>= ${REQUIRED_OS_MIN_VERSION})" >&2
    exit 1
fi
if [ "$(printf '%s\n%s\n' "$REQUIRED_OS_MIN_VERSION" "$OS_MIN_VERSION" | sort -V | head -n 1)" != "$REQUIRED_OS_MIN_VERSION" ]; then
    echo "ERROR: os_min_version=${OS_MIN_VERSION} is lower than required ${REQUIRED_OS_MIN_VERSION}" >&2
    exit 1
fi

if [ ! -f "$SIGN_CERT" ]; then
    echo "ERROR: Developer certificate is missing: $SIGN_CERT" >&2
    exit 1
fi
if [ ! -f "$SIGN_KEY" ]; then
    echo "ERROR: Developer private key is missing: $SIGN_KEY" >&2
    echo "       Place the signing key at signing/developer.key or set SIGN_KEY=/path/to/developer.key" >&2
    exit 1
fi

echo "==> cargo build --release (${APPNAME} ${VERSION})"
cargo build --release --bin liverecsync --bin liverecsync-agent

echo "==> stage binary and permissions"
mkdir -p fpk/app/bin dist
cp -f "$TARGET_DIR/release/liverecsync" fpk/app/bin/liverecsync
chmod 0755 fpk/app/bin/liverecsync
mkdir -p fpk/app/remote-assets
rm -f fpk/app/remote-assets/hysteria fpk/app/remote-assets/ffmpeg fpk/app/remote-assets/ffprobe
rm -f fpk/app/remote-assets/liverecsync-agent
cat > fpk/app/remote-assets/components.json <<'JSON'
{
  "schema": 1,
  "hysteria": {"source": "https://github.com/HyNetworks/hysteria/releases/latest", "asset": "hysteria-linux-amd64"},
  "ffmpeg": {"source": "https://github.com/FFmpeg-Builds/FFmpeg-Builds/releases/latest", "asset": "linux64-gpl static"}
}
JSON
chmod 0755 fpk/cmd/* scripts/*.sh
mkdir -p fpk/wizard
# Keep the staged package clean.
rm -f fpk/liverecsync.fpk liverecsync.fpk

echo "==> fnpack build --cert ($SIGN_CERT) --key (private key supplied separately)"
fnpack build --cert "$SIGN_CERT" --key "$SIGN_KEY" --directory "$ROOT/fpk"
if [ -f "${ROOT}/${APPNAME}.fpk" ]; then
    mv -f "${ROOT}/${APPNAME}.fpk" dist/
elif [ -f "${ROOT}/fpk/${APPNAME}.fpk" ]; then
    mv -f "${ROOT}/fpk/${APPNAME}.fpk" dist/
else
    echo "ERROR: fnpack finished but no ${APPNAME}.fpk was found" >&2
    exit 1
fi
cp -f "dist/${APPNAME}.fpk" "dist/${APPNAME}_${VERSION}_x86.fpk"
echo "==> stage public GitHub Release artifacts"
cp -f "$ROOT/scripts/install-agent.sh" dist/install-agent.sh
cp -f "$TARGET_DIR/release/liverecsync-agent" dist/liverecsync-agent-linux-amd64
chmod 0755 dist/install-agent.sh dist/liverecsync-agent-linux-amd64
(cd dist && sha256sum liverecsync-agent-linux-amd64 install-agent.sh > SHA256SUMS)
ls -lh dist/*.fpk
sha256sum dist/*.fpk
