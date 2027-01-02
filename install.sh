#!/usr/bin/env sh
# Yohaku 1-line installer & guided setup for macOS and Linux
# Usage: curl -fsSL https://raw.githubusercontent.com/veerupandey/yohaku/main/install.sh | sh
# Re-run a single step: curl -fsSL ... | sh -s -- --only telegram
set -eu

REPO="${YOHAKU_REPO:-veerupandey/yohaku}"
INSTALL_DIR="${YOHAKU_INSTALL_DIR:-$HOME/.local/bin}"
CONFIG_DIR="${YOHAKU_CONFIG_DIR:-${XDG_CONFIG_HOME:-$HOME/.config}/yohaku}"
STATE_DIR="${YOHAKU_STATE_DIR:-${XDG_DATA_HOME:-$HOME/.local/share}/yohaku}"
CONFIG_FILE="${CONFIG_DIR}/config.env"

ONLY_SECTIONS=""
NO_DOWNLOAD=0
FORCE_DOWNLOAD=0
NO_SETUP="${YOHAKU_NO_SETUP:-0}"
CONFIG_CHANGED=0
TTY_IN=""
TTY_IS_TTY=0

usage() {
  cat <<'EOF'
Yohaku installer & guided setup

Usage:
  install.sh [options]

Options:
  --only <section>   Run only selected setup section(s):
                     model, telegram, browser, handoff, service
                     (repeatable or comma-separated)
  --no-download      Skip binary download and reuse installed yohaku
  --force            Re-download binary even if already up to date
  --no-setup         Install binary and PATH only (same as YOHAKU_NO_SETUP=1)
  -h, --help         Show this help message

Environment:
  YOHAKU_INSTALL_DIR     Binary install directory (default: ~/.local/bin)
  YOHAKU_CONFIG_DIR      Config directory (default: ~/.config/yohaku)
  YOHAKU_STATE_DIR       State directory (default: ~/.local/share/yohaku)
  YOHAKU_NO_MODIFY_PATH  Set to 1 to skip shell profile PATH edits
  YOHAKU_NO_SETUP        Set to 1 to skip interactive setup
EOF
}

while [ $# -gt 0 ]; do
  case "$1" in
    --only)
      [ $# -ge 2 ] || { printf 'Error: --only requires a value\n' >&2; exit 1; }
      ONLY_SECTIONS="${ONLY_SECTIONS:+${ONLY_SECTIONS},}$2"
      shift 2
      ;;
    --only=*)
      ONLY_SECTIONS="${ONLY_SECTIONS:+${ONLY_SECTIONS},}${1#--only=}"
      shift
      ;;
    --no-download) NO_DOWNLOAD=1; shift ;;
    --force) FORCE_DOWNLOAD=1; shift ;;
    --no-setup) NO_SETUP=1; shift ;;
    -h|--help) usage; exit 0 ;;
    *) printf 'Unknown option: %s (use --help)\n' "$1" >&2; exit 1 ;;
  esac
done

# Validate --only sections early
if [ -n "$ONLY_SECTIONS" ]; then
  OLD_IFS="$IFS"
  IFS=','
  for sec in $ONLY_SECTIONS; do
    case "$sec" in
      model|telegram|browser|handoff|service) ;;
      *) IFS="$OLD_IFS"; printf 'Unknown section for --only: %s (expected: model, telegram, browser, handoff, service)\n' "$sec" >&2; exit 1 ;;
    esac
  done
  IFS="$OLD_IFS"
fi

want_section() {
  if [ -z "$ONLY_SECTIONS" ]; then
    return 0
  fi
  case ",${ONLY_SECTIONS}," in
    *",$1,"*) return 0 ;;
    *) return 1 ;;
  esac
}

# Detect OS & architecture
OS=$(uname -s | tr '[:upper:]' '[:lower:]')
ARCH=$(uname -m)
case "$OS" in
  darwin) OS="macos" ;;
  linux)  OS="linux" ;;
  *) printf 'Unsupported OS: %s\n' "$OS" >&2; exit 1 ;;
esac
case "$ARCH" in
  x86_64|amd64)  ARCH="x86_64"; CF_ARCH="amd64" ;;
  arm64|aarch64) ARCH="arm64";  CF_ARCH="arm64" ;;
  *) printf 'Unsupported architecture: %s\n' "$ARCH" >&2; exit 1 ;;
esac

TMP=$(mktemp -d)
cleanup() {
  if [ "$TTY_IS_TTY" = "1" ] && [ -n "$TTY_IN" ]; then
    stty echo <"$TTY_IN" 2>/dev/null || true
  fi
  rm -rf "$TMP"
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

# --- Interactive TTY helpers ---

init_tty() {
  if [ "${YOHAKU_TEST_STDIN:-0}" = "1" ]; then
    TTY_IN=""
    TTY_IS_TTY=0
    return 0
  fi
  if [ -t 0 ]; then
    TTY_IN="/dev/stdin"
    TTY_IS_TTY=1
    return 0
  fi
  if [ -t 1 ] && [ -r /dev/tty ]; then
    TTY_IN="/dev/tty"
    TTY_IS_TTY=1
    return 0
  fi
  return 1
}

prompt_line() {
  printf '%s' "$1"
  if [ -n "$TTY_IN" ]; then
    IFS= read -r REPLY <"$TTY_IN" || { REPLY=""; return 1; }
  else
    IFS= read -r REPLY || { REPLY=""; return 1; }
  fi
  REPLY=$(printf '%s' "$REPLY" | tr -d '\r' | sed 's/^[[:space:]]*//;s/[[:space:]]*$//')
}

prompt_confirm() {
  prompt_line "$1" || return 1
  case "$(printf '%s' "$REPLY" | tr '[:upper:]' '[:lower:]')" in
    y|yes) return 0 ;;
    n|no)  return 1 ;;
    *)     [ "$2" = "y" ] ;;
  esac
}
prompt_yes_default() { prompt_confirm "$1" y; }
prompt_no_default() { prompt_confirm "$1" n; }

# --- Non-destructive config.env helpers (chmod 600, atomic) ---

cfg_get() {
  [ -f "$CONFIG_FILE" ] || return 0
  Y_KEY="$1" awk '
    BEGIN { k = ENVIRON["Y_KEY"] }
    /^[[:space:]]*#/ || /^[[:space:]]*$/ { next }
    {
      pos = index($0, "=")
      if (pos == 0) next
      key = substr($0, 1, pos - 1)
      gsub(/^[[:space:]]+|[[:space:]]+$/, "", key)
      if (key == k) {
        val = substr($0, pos + 1)
        gsub(/^[[:space:]]+|[[:space:]]+$/, "", val)
        if ((substr(val, 1, 1) == "\"" && substr(val, length(val), 1) == "\"") ||
            (substr(val, 1, 1) == "'"'"'" && substr(val, length(val), 1) == "'"'"'")) {
          val = substr(val, 2, length(val) - 2)
        }
        out = val
      }
    }
    END { if (out != "") printf "%s", out }
  ' "$CONFIG_FILE"
}

cfg_set() {
  mkdir -p "$CONFIG_DIR"
  chmod 700 "$CONFIG_DIR" 2>/dev/null || true
  _tmp_cfg="${CONFIG_DIR}/.config.env.tmp.$$"
  if [ -f "$CONFIG_FILE" ]; then
    Y_KEY="$1" Y_VAL="$2" awk '
      BEGIN { k = ENVIRON["Y_KEY"]; v = ENVIRON["Y_VAL"]; found = 0 }
      {
        pos = index($0, "=")
        if (pos > 0 && $0 !~ /^[[:space:]]*#/) {
          key = substr($0, 1, pos - 1); gsub(/^[[:space:]]+|[[:space:]]+$/, "", key)
          if (key == k) { if (!found) { print k "=" v; found = 1 }; next }
        }
        print $0
      }
      END { if (!found) print k "=" v }
    ' "$CONFIG_FILE" > "$_tmp_cfg"
  else
    printf '%s=%s\n' "$1" "$2" > "$_tmp_cfg"
  fi
  chmod 600 "$_tmp_cfg"
  mv -f "$_tmp_cfg" "$CONFIG_FILE"
  CONFIG_CHANGED=1
}

# --- Step 0: Binary detection, latest release download, and PATH ---

find_existing_bin() {
  if [ -x "$YOHAKU_BIN" ]; then return 0; fi
  if command -v yohaku >/dev/null 2>&1; then YOHAKU_BIN=$(command -v yohaku); return 0; fi
  return 1
}

install_binary() {
  YOHAKU_BIN="${INSTALL_DIR}/yohaku"
  if [ -n "$ONLY_SECTIONS" ] && [ "$FORCE_DOWNLOAD" != "1" ] && find_existing_bin && bin_supports_delegated_setup; then
    NO_DOWNLOAD=1
  fi

  if [ "$NO_DOWNLOAD" = "1" ]; then
    find_existing_bin || { printf 'Error: --no-download set, but yohaku binary was not found at %s or in PATH.\n' "$YOHAKU_BIN" >&2; exit 1; }
    printf 'Using installed Yohaku: %s\n' "$YOHAKU_BIN"
  else
    INSTALLED_VER=""
    if [ -x "$YOHAKU_BIN" ]; then
      INSTALLED_VER=$("$YOHAKU_BIN" --version 2>/dev/null | awk '{print $2}' || true)
    fi

    LATEST_VER=""
    if [ "$FORCE_DOWNLOAD" != "1" ] && [ -n "$INSTALLED_VER" ]; then
      LATEST_URL=$(curl -fsSLI -o /dev/null -w '%{url_effective}' "https://github.com/${REPO}/releases/latest" 2>/dev/null || true)
      LATEST_VER=$(printf '%s' "$LATEST_URL" | sed -n 's|.*/tag/v*||p')
    fi

    if [ "$FORCE_DOWNLOAD" != "1" ] && [ -n "$INSTALLED_VER" ] && [ -n "$LATEST_VER" ] && [ "$INSTALLED_VER" = "$LATEST_VER" ]; then
      printf 'Yohaku v%s is already up to date (%s)\n' "$INSTALLED_VER" "$YOHAKU_BIN"
    else
      ASSET="yohaku-${OS}-${ARCH}.tar.gz"
      URL="https://github.com/${REPO}/releases/latest/download/${ASSET}"
      SHA_URL="${URL}.sha256"

      printf 'Downloading %s...\n' "$ASSET"
      curl -fsSL "$URL" -o "${TMP}/${ASSET}"
      curl -fsSL "$SHA_URL" -o "${TMP}/${ASSET}.sha256" || { printf 'Error: failed to download SHA-256 checksum (%s)\n' "$SHA_URL" >&2; exit 1; }
      EXPECTED=$(awk '{print $1}' "${TMP}/${ASSET}.sha256")
      [ -n "$EXPECTED" ] || { printf 'Error: empty SHA-256 checksum\n' >&2; exit 1; }
      if command -v sha256sum >/dev/null 2>&1; then
        ACTUAL=$(sha256sum "${TMP}/${ASSET}" | awk '{print $1}')
      else
        ACTUAL=$(shasum -a 256 "${TMP}/${ASSET}" | awk '{print $1}')
      fi
      [ "$EXPECTED" = "$ACTUAL" ] || { printf 'Checksum mismatch!\n' >&2; exit 1; }

      mkdir -p "$INSTALL_DIR"
      tar -xzf "${TMP}/${ASSET}" -C "$TMP"
      install -m 755 "${TMP}/yohaku" "${INSTALL_DIR}/yohaku.new"
      mv -f "${INSTALL_DIR}/yohaku.new" "$YOHAKU_BIN"
      printf 'Installed Yohaku to %s\n' "$YOHAKU_BIN"
    fi
  fi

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
          printf 'Added %s to %s (run: source "%s" or open a new terminal)\n' "$INSTALL_DIR" "$RC_FILE" "$RC_FILE"
        fi
      else
        printf 'Add to your PATH:  %s\n' "$PATH_LINE"
      fi
      export PATH="${INSTALL_DIR}:${PATH}"
      ;;
  esac
}

# --- Steps 1 & 2: Model Provider + Telegram Bot (delegated to Rust binary when supported) ---

LEGACY_SETUP_DONE=0

bin_supports_delegated_setup() {
  "$YOHAKU_BIN" telegram --help >/dev/null 2>&1 && "$YOHAKU_BIN" setup --help 2>&1 | grep -q -- '--only'
}

run_yohaku_tty() {
  _rc=0; _before=""
  [ -f "$CONFIG_FILE" ] && _before=$(cksum "$CONFIG_FILE" 2>/dev/null || true)
  if [ -n "$TTY_IN" ]; then
    "$YOHAKU_BIN" "$@" < "$TTY_IN" || _rc=$?
  else
    "$YOHAKU_BIN" "$@" || _rc=$?
  fi
  _after=""
  [ -f "$CONFIG_FILE" ] && _after=$(cksum "$CONFIG_FILE" 2>/dev/null || true)
  [ "$_before" != "$_after" ] && CONFIG_CHANGED=1
  return "$_rc"
}

setup_model() {
  printf '\n[1/5] Model Provider\n'
  if bin_supports_delegated_setup; then
    run_yohaku_tty setup --only model
  else
    printf '  Installed yohaku predates sectioned setup; running `yohaku setup`...\n'
    run_yohaku_tty setup
    LEGACY_SETUP_DONE=1
  fi
}

setup_telegram() {
  printf '\n[2/5] Telegram Bot (optional)\n'
  if bin_supports_delegated_setup; then
    run_yohaku_tty telegram || printf '  Note: Telegram setup did not complete (retry anytime with `yohaku telegram`).\n' >&2
  elif [ "$LEGACY_SETUP_DONE" = "1" ]; then
    printf '  Telegram configuration already offered during `yohaku setup`.\n'
  else
    printf '  Installed yohaku predates `yohaku telegram`; upgrade or run `yohaku setup` to configure Telegram.\n' >&2
  fi
}

# --- Step 3: Signed-In Browser (Chrome / Chromium CDP) ---

find_chrome_bin() {
  CHROME_NEEDS_SAVE=0
  _cand=$(cfg_get YOHAKU_CHROME_BIN)
  [ -n "$_cand" ] || _cand="${YOHAKU_CHROME_BIN:-}"
  if [ -n "$_cand" ] && [ -x "$_cand" ]; then
    printf '%s' "$_cand"; return 0
  fi
  if [ "$OS" = "macos" ]; then
    for _p in "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome" \
      "/Applications/Chromium.app/Contents/MacOS/Chromium" \
      "/Applications/Brave Browser.app/Contents/MacOS/Brave Browser" \
      "/Applications/Comet.app/Contents/MacOS/Comet" \
      "/Applications/Microsoft Edge.app/Contents/MacOS/Microsoft Edge"; do
      [ -x "$_p" ] && { printf '%s' "$_p"; return 0; }
    done
    for _p in "$HOME"/Library/Caches/ms-playwright/chromium-*/chrome-mac*/Chromium.app/Contents/MacOS/Chromium; do
      [ -x "$_p" ] && { CHROME_NEEDS_SAVE=1; printf '%s' "$_p"; return 0; }
    done
  else
    for _p in /usr/bin/google-chrome /usr/bin/google-chrome-stable /usr/bin/chromium /usr/bin/chromium-browser /snap/bin/chromium /usr/bin/brave-browser; do
      [ -x "$_p" ] && { printf '%s' "$_p"; return 0; }
    done
    for _p in "$HOME"/.cache/ms-playwright/chromium-*/chrome-linux/chrome; do
      [ -x "$_p" ] && { CHROME_NEEDS_SAVE=1; printf '%s' "$_p"; return 0; }
    done
    for _b in google-chrome google-chrome-stable chromium chromium-browser brave-browser; do
      command -v "$_b" >/dev/null 2>&1 && { CHROME_NEEDS_SAVE=1; command -v "$_b"; return 0; }
    done
  fi
  return 1
}

offer_install_chrome() {
  _sudo=""
  [ "$(id -u)" != "0" ] && command -v sudo >/dev/null 2>&1 && _sudo="sudo"
  _mgr=""
  if [ "$OS" = "macos" ] && command -v brew >/dev/null 2>&1; then _mgr="Homebrew"
  elif [ "$OS" = "linux" ]; then
    if command -v apt-get >/dev/null 2>&1; then _mgr="apt-get"
    elif command -v dnf >/dev/null 2>&1; then _mgr="dnf"
    elif command -v pacman >/dev/null 2>&1; then _mgr="pacman"
    elif command -v python3 >/dev/null 2>&1 && python3 -c 'import playwright' >/dev/null 2>&1; then _mgr="Playwright"
    fi
  fi
  if [ -n "$_mgr" ] && prompt_yes_default "  Chrome/Chromium not found. Install via ${_mgr}? [Y/n]: "; then
    case "$_mgr" in
      Homebrew)   brew install --cask google-chrome && return 0 ;;
      apt-get)    $_sudo apt-get update && ($_sudo apt-get install -y chromium || $_sudo apt-get install -y chromium-browser) && return 0 ;;
      dnf)        $_sudo dnf install -y chromium && return 0 ;;
      pacman)     $_sudo pacman -S --noconfirm chromium && return 0 ;;
      Playwright) python3 -m playwright install chromium && return 0 ;;
    esac
  fi

  prompt_line '  Custom Chrome/Chromium binary path (Enter to skip): ' || return 1
  if [ -n "$REPLY" ] && [ -x "$REPLY" ]; then
    cfg_set YOHAKU_CHROME_BIN "$REPLY"
    return 0
  fi
  return 1
}

setup_browser() {
  printf '\n[3/5] Signed-In Browser (Chrome CDP)\n'
  _chrome=$(find_chrome_bin || true)
  if [ -z "$_chrome" ]; then
    if offer_install_chrome; then
      _chrome=$(find_chrome_bin || true)
    fi
  fi

  if [ -z "$_chrome" ]; then
    printf '  Skipped browser setup (install Chrome/Chromium later, then run: yohaku browser)\n'
    return 0
  fi

  printf '  Found browser: %s\n' "$_chrome"
  case "$_chrome" in
    *"ms-playwright"*|*"/Applications/"*|/usr/bin/*|/snap/bin/*)
      case "$_chrome" in *"ms-playwright"*) cfg_set YOHAKU_CHROME_BIN "$_chrome" ;; esac ;;
    *) cfg_set YOHAKU_CHROME_BIN "$_chrome" ;;
  esac

  if YOHAKU_CONFIG_DIR="$CONFIG_DIR" YOHAKU_STATE_DIR="$STATE_DIR" "$YOHAKU_BIN" cdp 2>/dev/null | grep -q 'ws:'; then
    printf '  Chrome CDP is already active.\n'
    return 0
  fi

  if prompt_yes_default "  Launch Yohaku's persistent Chrome browser now? [Y/n]: "; then
    if YOHAKU_CONFIG_DIR="$CONFIG_DIR" YOHAKU_STATE_DIR="$STATE_DIR" YOHAKU_CHROME_BIN="$_chrome" "$YOHAKU_BIN" browser; then
      if [ "$OS" = "linux" ] && [ -z "${DISPLAY:-}" ] && [ -z "${WAYLAND_DISPLAY:-}" ]; then
        printf '  Headless Chrome CDP active — sign into sites anytime from mobile via /handoff browser.\n'
      fi
    else
      printf '  Warning: browser launch failed; you can retry later with `yohaku browser`.\n' >&2
    fi
  fi
}

# --- Step 4: Remote Handoff (cloudflared / tailscale) ---

setup_handoff() {
  printf '\n[4/5] Remote Handoff (1-time mobile links)\n'
  _has_ts=0; _has_cf=0
  command -v tailscale >/dev/null 2>&1 && _has_ts=1
  (command -v cloudflared >/dev/null 2>&1 || [ -x "${INSTALL_DIR}/cloudflared" ]) && _has_cf=1
  case "${_has_ts}${_has_cf}" in
    11) printf '  Remote handoff ready (tailscale + cloudflared).\n'; return 0 ;;
    10) printf '  Remote handoff ready (tailscale).\n'; return 0 ;;
    01) printf '  Remote handoff ready (cloudflared).\n'; return 0 ;;
  esac
  printf '  Neither tailscale nor cloudflared found (needed for 1-time mobile /handoff links).\n'
  prompt_yes_default "  Install cloudflared into ${INSTALL_DIR}? [Y/n]: " || { printf '  Skipped remote handoff (localhost-only until cloudflared/tailscale is installed).\n'; return 0; }

  mkdir -p "$INSTALL_DIR"
  if [ "$OS" = "linux" ]; then
    _cf_url="https://github.com/cloudflare/cloudflared/releases/latest/download/cloudflared-linux-${CF_ARCH}"
    printf '  Downloading cloudflared-linux-%s...\n' "$CF_ARCH"
    curl -fsSL "$_cf_url" -o "${TMP}/cloudflared" || { printf '  Warning: failed to download cloudflared.\n' >&2; return 0; }
  else
    _cf_url="https://github.com/cloudflare/cloudflared/releases/latest/download/cloudflared-darwin-${CF_ARCH}.tgz"
    printf '  Downloading cloudflared-darwin-%s.tgz...\n' "$CF_ARCH"
    (curl -fsSL "$_cf_url" -o "${TMP}/cloudflared.tgz" && tar -xzf "${TMP}/cloudflared.tgz" -C "$TMP" && [ -f "${TMP}/cloudflared" ]) \
      || { printf '  Warning: failed to download cloudflared (install via `brew install cloudflared`).\n' >&2; return 0; }
  fi
  install -m 755 "${TMP}/cloudflared" "${INSTALL_DIR}/cloudflared.new"
  mv -f "${INSTALL_DIR}/cloudflared.new" "${INSTALL_DIR}/cloudflared"
  printf '  Installed cloudflared to %s/cloudflared\n' "$INSTALL_DIR"
}

# --- Step 5: Background Service + Non-Systemd Fallback ---

daemon_running() {
  "$YOHAKU_BIN" service ping >/dev/null 2>&1
}

wait_daemon_ready() {
  _lim="$1"; _i=0
  while [ "$_i" -lt "$_lim" ]; do
    daemon_running && return 0
    sleep 1
    _i=$((_i + 1))
  done
  return 1
}

stop_detached_daemon() {
  _djson="${STATE_DIR}/daemon.json"
  [ -f "$_djson" ] || return 0
  _pid=$(sed -n 's/.*"pid"[[:space:]]*:[[:space:]]*\([0-9]*\).*/\1/p' "$_djson" | head -n 1)
  if [ -n "$_pid" ] && daemon_running && ps -p "$_pid" -o comm= 2>/dev/null | grep -qi yohaku; then
    kill "$_pid" 2>/dev/null || true
    _w=0
    while [ "$_w" -lt 5 ] && kill -0 "$_pid" 2>/dev/null; do
      sleep 1
      _w=$((_w + 1))
    done
  fi
  daemon_running || rm -f "$_djson"
}

setup_service() {
  printf '\n[5/5] Background Service\n'
  _was_running=0
  daemon_running && _was_running=1

  if [ "$_was_running" = "1" ]; then
    if [ "$CONFIG_CHANGED" = "1" ]; then
      prompt_yes_default '  Restart background service to apply updated config? [Y/n]: ' || return 0
    else
      prompt_no_default '  Background service is already running. Restart? [y/N]: ' || return 0
    fi
  else
    prompt_yes_default '  Install & start background service? [Y/n]: ' || return 0
  fi

  _custom_cfg=0
  [ "$CONFIG_DIR" != "${XDG_CONFIG_HOME:-$HOME/.config}/yohaku" ] && _custom_cfg=1

  if [ "$_custom_cfg" = "0" ]; then
    if [ "$_was_running" = "1" ]; then
      "$YOHAKU_BIN" service stop >/dev/null 2>&1 || true
      stop_detached_daemon
    fi
    if "$YOHAKU_BIN" service install; then
      if wait_daemon_ready 6; then
        printf '  Background service is running.\n'
        return 0
      fi
      if [ "$OS" = "macos" ] || command -v systemctl >/dev/null 2>&1; then
        printf '  Warning: service installed but did not report ready within 6s. Check `yohaku service logs`.\n' >&2
        return 0
      fi
    fi
  fi

  mkdir -p "$STATE_DIR"
  stop_detached_daemon
  printf '  Starting detached background daemon (logs: %s/yohaku.log)...\n' "$STATE_DIR"
  nohup "$YOHAKU_BIN" serve >> "${STATE_DIR}/yohaku.log" 2>&1 </dev/null &
  if wait_daemon_ready 5; then
    printf '  Background daemon started.\n'
    return 0
  fi
  printf '  Warning: daemon did not report ready within 5s. Check %s/yohaku.log\n' "$STATE_DIR" >&2
}

# --- Main ---

install_binary

[ "$NO_SETUP" = "1" ] && exit 0

if ! init_tty; then
  printf '\nNon-interactive shell detected. Run `%s setup` or re-run install.sh interactively.\n' "$YOHAKU_BIN"
  exit 0
fi

export YOHAKU_CONFIG_DIR="$CONFIG_DIR" YOHAKU_STATE_DIR="$STATE_DIR"
printf '\n=== Yohaku Setup ===\n'
mkdir -p "$CONFIG_DIR" "$STATE_DIR"

if want_section model;    then setup_model;    fi
if want_section telegram; then setup_telegram; fi
if want_section browser;  then setup_browser;  fi
if want_section handoff;  then setup_handoff;  fi
if want_section service || { [ "$CONFIG_CHANGED" = "1" ] && daemon_running; }; then
  setup_service
fi

printf '\n=== Verification ===\n'
"$YOHAKU_BIN" doctor || true
printf '\nDone! Chat via Telegram or run `yohaku` in your terminal.\n'
