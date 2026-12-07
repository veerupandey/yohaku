#!/usr/bin/env sh
# Yohaku 1-line installer for macOS and Linux
# Usage: curl -fsSL https://raw.githubusercontent.com/veerupandey/yohaku/main/install.sh | sh
set -eu

REPO="${YOHAKU_REPO:-veerupandey/yohaku}"
INSTALL_DIR="${YOHAKU_INSTALL_DIR:-$HOME/.local/bin}"

OS=$(uname -s | tr '[:upper:]' '[:lower:]')
ARCH=$(uname -m)
case "$OS" in
  darwin) OS="macos" ;;
  linux)  OS="linux" ;;
  *) echo "Unsupported OS: $OS" >&2; exit 1 ;;
esac
case "$ARCH" in
  x86_64|amd64)  ARCH="x86_64" ;;
  arm64|aarch64) ARCH="arm64" ;;
  *) echo "Unsupported architecture: $ARCH" >&2; exit 1 ;;
esac

ASSET="yohaku-${OS}-${ARCH}.tar.gz"
URL="https://github.com/${REPO}/releases/latest/download/${ASSET}"
SHA_URL="${URL}.sha256"

TMP=$(mktemp -d)
trap 'rm -rf "$TMP"' EXIT

echo "Downloading ${ASSET}..."
curl -fsSL "$URL" -o "${TMP}/${ASSET}"
if curl -fsSL "$SHA_URL" -o "${TMP}/${ASSET}.sha256" 2>/dev/null; then
  EXPECTED=$(awk '{print $1}' "${TMP}/${ASSET}.sha256")
  if command -v sha256sum >/dev/null 2>&1; then
    ACTUAL=$(sha256sum "${TMP}/${ASSET}" | awk '{print $1}')
  else
    ACTUAL=$(shasum -a 256 "${TMP}/${ASSET}" | awk '{print $1}')
  fi
  [ "$EXPECTED" = "$ACTUAL" ] || { echo "Checksum mismatch!" >&2; exit 1; }
fi

mkdir -p "$INSTALL_DIR"
tar -xzf "${TMP}/${ASSET}" -C "$TMP"
install -m 755 "${TMP}/yohaku" "${INSTALL_DIR}/yohaku.new"
mv -f "${INSTALL_DIR}/yohaku.new" "${INSTALL_DIR}/yohaku"

echo "Installed Yohaku to ${INSTALL_DIR}/yohaku"
case ":${PATH}:" in
  *":${INSTALL_DIR}:"*) ;;
  *)
    PATH_LINE="export PATH=\"${INSTALL_DIR}:\$PATH\""
    if [ "${YOHAKU_NO_MODIFY_PATH:-0}" != "1" ]; then
      SHELL_NAME=$(basename "${SHELL:-}")
      case "$SHELL_NAME" in
        zsh)  RC_FILE="${HOME}/.zshrc" ;;
        bash) RC_FILE="${HOME}/.bashrc" ;;
        *)    RC_FILE="${HOME}/.profile" ;;
      esac
      if [ ! -f "$RC_FILE" ] || ! grep -Fq "$INSTALL_DIR" "$RC_FILE" 2>/dev/null; then
        printf '\n# Yohaku\n%s\n' "$PATH_LINE" >> "$RC_FILE"
        echo "Added ${INSTALL_DIR} to ${RC_FILE} (run: source \"${RC_FILE}\" or open a new terminal)"
      fi
    else
      echo "Add to your PATH:  ${PATH_LINE}"
    fi
    export PATH="${INSTALL_DIR}:${PATH}"
    ;;
esac

if [ "${YOHAKU_NO_SETUP:-0}" != "1" ]; then
  if [ -t 0 ]; then
    "${INSTALL_DIR}/yohaku" setup
  elif [ -t 1 ] && [ -r /dev/tty ]; then
    "${INSTALL_DIR}/yohaku" setup </dev/tty
  else
    echo "Run: ${INSTALL_DIR}/yohaku setup"
  fi
fi
