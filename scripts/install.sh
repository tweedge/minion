#!/usr/bin/env sh
# Install a minion release binary for this machine.
#
#   MINION_VERSION=v0.1.0 sh scripts/install.sh
#
# The archive and the release's SHA256SUMS are both downloaded, and the archive
# is verified before it is unpacked. Nothing is piped into a shell.
#
# Linux only: the helper is a Linux service and runs the agent in microsandbox
# microVMs (KVM and the microsandbox runtime are required at run time).
set -eu

VERSION="${MINION_VERSION:-v0.1.0}"
BIN_DIR="${MINION_BIN_DIR:-$HOME/.local/bin}"
REPO="${MINION_REPO:-tweedge/minion}"
# Override only for local testing (for example a file:// directory holding a
# built release: the archive named below, SHA256SUMS, and the binary archive).
BASE_URL="${MINION_BASE_URL:-https://github.com/${REPO}/releases/download/${VERSION}}"

case "$(uname -s)-$(uname -m)" in
  Linux-x86_64) TARGET=x86_64-unknown-linux-gnu ;;
  Linux-aarch64 | Linux-arm64) TARGET=aarch64-unknown-linux-gnu ;;
  *)
    echo "unsupported platform: $(uname -s)-$(uname -m) (minion runs on Linux)" >&2
    exit 1
    ;;
esac

# Release archives are named minion-<target>.tar.gz and SHA256SUMS lists them
# with a leading ./ (the release workflow runs sha256sum ./*). The archive is
# saved under exactly that name so `sha256sum -c` from the same directory finds
# it.
archive="minion-${TARGET}.tar.gz"
tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT

curl -fsSL -o "$tmp/${archive}" "${BASE_URL}/${archive}"
curl -fsSL -o "$tmp/SHA256SUMS" "${BASE_URL}/SHA256SUMS"

# A missing checksum must fail the install, not pass it silently.
line="$(grep "minion-${TARGET}.tar.gz\$" "$tmp/SHA256SUMS")" || {
  echo "no checksum for ${archive} in ${VERSION}" >&2
  exit 1
}
if command -v sha256sum >/dev/null 2>&1; then
  printf '%s\n' "$line" | (cd "$tmp" && sha256sum -c -)
else
  printf '%s\n' "$line" | (cd "$tmp" && shasum -a 256 -c -)
fi

tar -xzf "$tmp/${archive}" -C "$tmp" minion-maintainer
mkdir -p "$BIN_DIR"
install -m 0755 "$tmp/minion-maintainer" "$BIN_DIR/minion-maintainer"
echo "installed ${BIN_DIR}/minion-maintainer (${VERSION})"
