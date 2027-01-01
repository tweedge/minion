#!/usr/bin/env sh
# Install a minion release binary for this machine.
#
#   MINION_VERSION=v0.1.0 sh scripts/install.sh
#
# The archive and the release's SHA256SUMS are both downloaded, and the archive
# is verified before it is unpacked. Nothing is piped into a shell.
#
# Linux only: the helper is a Linux service. The agent it runs can live in any
# container image or VM wrapper you configure under [sandbox].
set -eu

VERSION="${MINION_VERSION:-v0.1.0}"
BIN_DIR="${MINION_BIN_DIR:-$HOME/.local/bin}"
REPO="${MINION_REPO:-tweedge/minion}"

case "$(uname -s)-$(uname -m)" in
  Linux-x86_64) TARGET=x86_64-unknown-linux-musl ;;
  Linux-aarch64 | Linux-arm64) TARGET=aarch64-unknown-linux-musl ;;
  *)
    echo "unsupported platform: $(uname -s)-$(uname -m) (minion runs on Linux)" >&2
    exit 1
    ;;
esac

base="https://github.com/${REPO}/releases/download/${VERSION}"
tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT

curl -fsSL -o "$tmp/minion.tar.gz" "${base}/minion-${TARGET}.tar.gz"
curl -fsSL -o "$tmp/SHA256SUMS" "${base}/SHA256SUMS"

# A missing checksum must fail the install, not pass it silently.
line="$(grep "minion-${TARGET}.tar.gz\$" "$tmp/SHA256SUMS")" || {
  echo "no checksum for minion-${TARGET}.tar.gz in ${VERSION}" >&2
  exit 1
}
if command -v sha256sum >/dev/null 2>&1; then
  printf '%s\n' "$line" | (cd "$tmp" && sha256sum -c -)
else
  printf '%s\n' "$line" | (cd "$tmp" && shasum -a 256 -c -)
fi

tar -xzf "$tmp/minion.tar.gz" -C "$tmp" minion-maintainer
mkdir -p "$BIN_DIR"
install -m 0755 "$tmp/minion-maintainer" "$BIN_DIR/minion-maintainer"
echo "installed ${BIN_DIR}/minion-maintainer (${VERSION})"
