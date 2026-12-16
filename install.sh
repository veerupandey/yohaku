#!/usr/bin/env sh
# Yohaku 1-line installer & guided setup for macOS and Linux
# Usage: curl -fsSL https://raw.githubusercontent.com/veerupandey/yohaku/main/install.sh | sh
# Re-run a single step: curl -fsSL ... | sh -s -- --only telegram
set -eu

REPO="${YOHAKU_REPO:-veerupandey/yohaku}"
INSTALL_DIR="${YOHAKU_INSTALL_DIR:-$HOME/.local/bin}"
CONFIG_DIR="${YOHAKU_CONFIG_DIR:-${XDG_CONFIG_HOME:-$HOME/.config}/yohaku}"
STATE_DIR="${YOHAKU_STATE_DIR:-${XDG_DATA_HOME:-$HOME/.local/share/yohaku}}"
CONFIG_FILE="${CONFIG_DIR}/config.env"
TG_API_BASE="${TELEGRAM_API_BASE:-https://api.telegram.org}"
TG_API_BASE="${TG_API_BASE%/}"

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
trap cleanup EXIT INT TERM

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

read_line_raw() {
  if [ -n "$TTY_IN" ]; then
    IFS= read -r REPLY <"$TTY_IN" || return 1
  else
    IFS= read -r REPLY || return 1
  fi
  REPLY=$(printf '%s' "$REPLY" | tr -d '\r')
}

prompt_line() {
  printf '%s' "$1"
  if ! read_line_raw; then
    REPLY=""
    return 1
  fi
  REPLY=$(printf '%s' "$REPLY" | sed 's/^[[:space:]]*//;s/[[:space:]]*$//')
}

prompt_required() {
  while :; do
    if ! prompt_line "$1"; then
      printf '\nInput cancelled.\n' >&2
      return 1
    fi
    if [ -n "$REPLY" ]; then
      return 0
    fi
  done
}

prompt_hidden() {
  printf '%s' "$1"
  if [ "$TTY_IS_TTY" = "1" ] && [ -n "$TTY_IN" ]; then
    stty -echo <"$TTY_IN" 2>/dev/null || true
    if ! read_line_raw; then
      stty echo <"$TTY_IN" 2>/dev/null || true
      printf '\n'
      REPLY=""
      return 1
    fi
    stty echo <"$TTY_IN" 2>/dev/null || true
    printf '\n'
  else
    if ! read_line_raw; then
      printf '\n'
      REPLY=""
      return 1
    fi
  fi
  REPLY=$(printf '%s' "$REPLY" | sed 's/^[[:space:]]*//;s/[[:space:]]*$//')
}

prompt_yes_default() {
  prompt_line "$1" || return 1
  case "$(printf '%s' "$REPLY" | tr '[:upper:]' '[:lower:]')" in
    n|no) return 1 ;;
    *) return 0 ;;
  esac
}

prompt_no_default() {
  prompt_line "$1" || return 1
  case "$(printf '%s' "$REPLY" | tr '[:upper:]' '[:lower:]')" in
    y|yes) return 0 ;;
    *) return 1 ;;
  esac
}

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
  _tmp_cfg="${TMP}/config.env.tmp"
  if [ -f "$CONFIG_FILE" ]; then
    Y_KEY="$1" Y_VAL="$2" awk '
      BEGIN { k = ENVIRON["Y_KEY"]; v = ENVIRON["Y_VAL"]; found = 0 }
      {
        line = $0
        pos = index(line, "=")
        if (pos > 0 && line !~ /^[[:space:]]*#/) {
          key = substr(line, 1, pos - 1)
          gsub(/^[[:space:]]+|[[:space:]]+$/, "", key)
          if (key == k) {
            if (!found) {
              print k "=" v
              found = 1
            }
            next
          }
        }
        print line
      }
      END {
        if (!found) print k "=" v
      }
    ' "$CONFIG_FILE" > "$_tmp_cfg"
  else
    printf '%s=%s\n' "$1" "$2" > "$_tmp_cfg"
  fi
  chmod 600 "$_tmp_cfg"
  mv -f "$_tmp_cfg" "$CONFIG_FILE"
  CONFIG_CHANGED=1
}

cfg_del() {
  [ -f "$CONFIG_FILE" ] || return 0
  _tmp_cfg="${TMP}/config.env.tmp"
  Y_KEY="$1" awk '
    BEGIN { k = ENVIRON["Y_KEY"] }
    {
      line = $0
      pos = index(line, "=")
      if (pos > 0 && line !~ /^[[:space:]]*#/) {
        key = substr(line, 1, pos - 1)
        gsub(/^[[:space:]]+|[[:space:]]+$/, "", key)
        if (key == k) next
      }
      print line
    }
  ' "$CONFIG_FILE" > "$_tmp_cfg"
  chmod 600 "$_tmp_cfg"
  mv -f "$_tmp_cfg" "$CONFIG_FILE"
  CONFIG_CHANGED=1
}

clear_model_keys() {
  for _k in \
    YOHAKU_MODEL_PROTOCOL YOHAKU_MODEL_URL YOHAKU_MODEL_KEY YOHAKU_MODEL_NAME \
    OPENAI_API_KEY OPENAI_BASE_URL OPENAI_MODEL \
    ANTHROPIC_API_KEY ANTHROPIC_BASE_URL ANTHROPIC_MODEL \
    GEMINI_API_KEY GOOGLE_API_KEY GEMINI_MODEL \
    YOHAKU_REASONING_EFFORT
  do
    cfg_del "$_k"
  done
}

# --- Step 0: Binary detection, latest release download, and PATH ---

install_binary() {
  YOHAKU_BIN="${INSTALL_DIR}/yohaku"

  # For targeted --only runs, reuse installed binary unless --force is set
  if [ -n "$ONLY_SECTIONS" ] && [ "$FORCE_DOWNLOAD" != "1" ]; then
    if [ -x "$YOHAKU_BIN" ]; then
      NO_DOWNLOAD=1
    elif command -v yohaku >/dev/null 2>&1; then
      YOHAKU_BIN=$(command -v yohaku)
      NO_DOWNLOAD=1
    fi
  fi

  if [ "$NO_DOWNLOAD" = "1" ]; then
    if [ ! -x "$YOHAKU_BIN" ]; then
      if command -v yohaku >/dev/null 2>&1; then
        YOHAKU_BIN=$(command -v yohaku)
      else
        printf 'Error: --no-download set, but yohaku binary was not found at %s or in PATH.\n' "$YOHAKU_BIN" >&2
        exit 1
      fi
    fi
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
      if curl -fsSL "$SHA_URL" -o "${TMP}/${ASSET}.sha256" 2>/dev/null; then
        EXPECTED=$(awk '{print $1}' "${TMP}/${ASSET}.sha256")
        if command -v sha256sum >/dev/null 2>&1; then
          ACTUAL=$(sha256sum "${TMP}/${ASSET}" | awk '{print $1}')
        else
          ACTUAL=$(shasum -a 256 "${TMP}/${ASSET}" | awk '{print $1}')
        fi
        [ "$EXPECTED" = "$ACTUAL" ] || { printf 'Checksum mismatch!\n' >&2; exit 1; }
      fi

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

# --- Step 1: Model Provider ---

setup_model() {
  printf '\n[1/5] Model Provider\n'
  _cur_proto=$(cfg_get YOHAKU_MODEL_PROTOCOL)
  _cur_model=$(cfg_get OPENAI_MODEL)
  [ -n "$_cur_model" ] || _cur_model=$(cfg_get ANTHROPIC_MODEL)
  [ -n "$_cur_model" ] || _cur_model=$(cfg_get GEMINI_MODEL)
  [ -n "$_cur_model" ] || _cur_model=$(cfg_get YOHAKU_MODEL_NAME)
  _has_key=$(cfg_get OPENAI_API_KEY)$(cfg_get ANTHROPIC_API_KEY)$(cfg_get GEMINI_API_KEY)$(cfg_get GOOGLE_API_KEY)$(cfg_get OPENAI_BASE_URL)

  if [ -n "$_cur_proto" ] || [ -n "$_has_key" ]; then
    printf '  Current: %s (%s)\n' "${_cur_proto:-auto}" "${_cur_model:-unset}"
    if prompt_yes_default '  Keep existing model configuration? [Y/n]: '; then
      return 0
    fi
  fi

  printf '  1) OpenAI (Responses API)\n'
  printf '  2) Anthropic (Claude)\n'
  printf '  3) Google Gemini\n'
  printf '  4) OpenAI-compatible (vLLM, Ollama, OpenRouter, etc.)\n'
  printf '  5) OpenAI Codex (uses `codex login`)\n'
  prompt_line '  Provider [1/2/3/4/5] (default 1): ' || return 1
  _choice="$REPLY"

  clear_model_keys
  case "$_choice" in
    2)
      cfg_set YOHAKU_MODEL_PROTOCOL "anthropic_compat"
      prompt_hidden '  Anthropic API key: ' || return 1
      [ -n "$REPLY" ] && cfg_set ANTHROPIC_API_KEY "$REPLY"
      prompt_required '  Model name: ' || return 1
      cfg_set ANTHROPIC_MODEL "$REPLY"
      ;;
    3)
      cfg_set YOHAKU_MODEL_PROTOCOL "gemini"
      prompt_hidden '  Gemini API key: ' || return 1
      [ -n "$REPLY" ] && cfg_set GEMINI_API_KEY "$REPLY"
      prompt_required '  Model name: ' || return 1
      cfg_set GEMINI_MODEL "$REPLY"
      ;;
    4)
      cfg_set YOHAKU_MODEL_PROTOCOL "openai_compat"
      prompt_required '  Base URL: ' || return 1
      cfg_set OPENAI_BASE_URL "$REPLY"
      prompt_required '  Model name: ' || return 1
      cfg_set OPENAI_MODEL "$REPLY"
      prompt_hidden '  API key (Enter to skip): ' || true
      [ -n "$REPLY" ] && cfg_set OPENAI_API_KEY "$REPLY"
      ;;
    5)
      cfg_set YOHAKU_MODEL_PROTOCOL "codex"
      prompt_required '  Model name: ' || return 1
      cfg_set OPENAI_MODEL "$REPLY"
      _codex_auth="${CODEX_HOME:-$HOME/.codex}/auth.json"
      if [ ! -f "$_codex_auth" ]; then
        printf '  Note: %s not found — run `codex login` before chatting.\n' "$_codex_auth"
      fi
      ;;
    *)
      cfg_set YOHAKU_MODEL_PROTOCOL "openai_responses"
      prompt_hidden '  OpenAI API key: ' || return 1
      [ -n "$REPLY" ] && cfg_set OPENAI_API_KEY "$REPLY"
      prompt_required '  Model name: ' || return 1
      cfg_set OPENAI_MODEL "$REPLY"
      ;;
  esac

  prompt_line '  Reasoning effort [low/medium/high/max] (Enter for default): ' || true
  if [ -n "$REPLY" ]; then
    case "$(printf '%s' "$REPLY" | tr '[:upper:]' '[:lower:]')" in
      default) ;;
      *) cfg_set YOHAKU_REASONING_EFFORT "$REPLY" ;;
    esac
  fi
  printf '  Saved model config to %s\n' "$CONFIG_FILE"
}

# --- Step 2: Telegram Bot + Live Owner Pairing ---

tg_parse_username() {
  if command -v python3 >/dev/null 2>&1; then
    python3 -c 'import json,sys; d=json.load(sys.stdin); print(d["result"].get("username","") if d.get("ok") else "")' 2>/dev/null || true
  elif command -v node >/dev/null 2>&1; then
    node -e 'const fs=require("fs");const d=JSON.parse(fs.readFileSync(0,"utf8"));if(d.ok&&d.result&&d.result.username)process.stdout.write(d.result.username);' 2>/dev/null || true
  else
    _raw=$(cat)
    case "$_raw" in
      *'"ok":true'*|*'"ok": true'*)
        printf '%s' "$_raw" | sed -n 's/.*"username"[[:space:]]*:[[:space:]]*"\([^"]*\)".*/\1/p'
        ;;
    esac
  fi
}

tg_parse_pair() {
  if command -v python3 >/dev/null 2>&1; then
    python3 -c '
import json, sys
d = json.load(sys.stdin)
if not d.get("ok"):
    sys.exit(0)
for u in d.get("result", []):
    m = u.get("message") or {}
    chat = m.get("chat") or {}
    frm = m.get("from") or {}
    if chat.get("type") == "private" and not frm.get("is_bot") and frm.get("id") and chat.get("id"):
        print(u.get("update_id", 0), frm["id"], chat["id"])
        sys.exit(0)
' 2>/dev/null || true
  elif command -v node >/dev/null 2>&1; then
    node -e '
const fs = require("fs");
const d = JSON.parse(fs.readFileSync(0, "utf8"));
if (!d.ok || !Array.isArray(d.result)) process.exit(0);
for (const u of d.result) {
  const m = u.message || {};
  const chat = m.chat || {};
  const frm = m.from || {};
  if (chat.type === "private" && !frm.is_bot && frm.id && chat.id) {
    console.log(`${u.update_id || 0} ${frm.id} ${chat.id}`);
    process.exit(0);
  }
}
' 2>/dev/null || true
  else
    # Minimal POSIX fallback for single private message update
    _raw=$(cat)
    case "$_raw" in
      *'"type":"private"'*|*'"type": "private"'*)
        _uid=$(printf '%s' "$_raw" | sed -n 's/.*"update_id"[[:space:]]*:[[:space:]]*\([0-9]*\).*/\1/p')
        _fid=$(printf '%s' "$_raw" | sed -n 's/.*"from"[[:space:]]*:[[:space:]]*{[^}]*"id"[[:space:]]*:[[:space:]]*\([0-9-]*\).*/\1/p')
        _cid=$(printf '%s' "$_raw" | sed -n 's/.*"chat"[[:space:]]*:[[:space:]]*{[^}]*"id"[[:space:]]*:[[:space:]]*\([0-9-]*\).*/\1/p')
        if [ -n "$_uid" ] && [ -n "$_fid" ] && [ -n "$_cid" ]; then
          printf '%s %s %s\n' "$_uid" "$_fid" "$_cid"
        fi
        ;;
    esac
  fi
}

tg_verify_token() {
  _resp_file="${TMP}/tg-me.json"
  _code=$(curl -sS --max-time 8 -o "$_resp_file" -w '%{http_code}' "${TG_API_BASE}/bot${1}/getMe" 2>/dev/null || printf '000')
  case "$_code" in
    200)
      TG_BOT_USER=$(tg_parse_username < "$_resp_file")
      [ -n "$TG_BOT_USER" ] && return 0
      return 2
      ;;
    400|401|403|404) return 2 ;;
    *) return 1 ;;
  esac
}

tg_live_pair() {
  _tok="$1"
  _bot_user="$2"
  printf '  Open @%s in Telegram and send "Hi" (waiting up to 60s; Ctrl-C to pair later)...\n' "$_bot_user"

  _offset=0
  if [ -f "${STATE_DIR}/telegram-offset.txt" ]; then
    _offset=$(tr -dc '0-9' < "${STATE_DIR}/telegram-offset.txt" 2>/dev/null || printf '0')
    [ -n "$_offset" ] || _offset=0
  fi

  _attempt=0
  while [ "$_attempt" -lt 12 ]; do
    _upd_file="${TMP}/tg-upd.json"
    if curl -fsS --max-time 10 "${TG_API_BASE}/bot${_tok}/getUpdates?offset=${_offset}&timeout=5&allowed_updates=%5B%22message%22%5D" -o "$_upd_file" 2>/dev/null; then
      _pair=$(tg_parse_pair < "$_upd_file")
      if [ -n "$_pair" ]; then
        _uid=$(printf '%s' "$_pair" | awk '{print $1}')
        _owner=$(printf '%s' "$_pair" | awk '{print $2}')
        _chat=$(printf '%s' "$_pair" | awk '{print $3}')
        cfg_set TELEGRAM_OWNER_ID "$_owner"
        mkdir -p "$STATE_DIR"
        printf '%s\n' "$_chat" > "${STATE_DIR}/telegram-chat.txt"
        printf '%s\n' "$((_uid + 1))" > "${STATE_DIR}/telegram-offset.txt"
        curl -fsS --max-time 8 -X POST \
          -H 'Content-Type: application/json' \
          -d "{\"chat_id\":${_chat},\"text\":\"Paired with Yohaku! You are locked in as the sole owner.\"}" \
          "${TG_API_BASE}/bot${_tok}/sendMessage" >/dev/null 2>&1 || true
        printf '  Paired with Telegram owner ID %s (confirmation sent).\n' "$_owner"
        return 0
      fi
    fi
    _attempt=$((_attempt + 1))
  done

  printf '  Timed out waiting for message — send "Hi" to @%s anytime after setup to pair.\n' "$_bot_user"
  return 0
}

setup_telegram() {
  printf '\n[2/5] Telegram Bot (optional)\n'
  _cur_tok=$(cfg_get TELEGRAM_BOT_TOKEN)
  _need_token=1
  TG_BOT_USER=""
  _verified=0

  if [ -n "$_cur_tok" ]; then
    if tg_verify_token "$_cur_tok"; then
      printf '  Current bot: @%s\n' "$TG_BOT_USER"
      _verified=1
    else
      printf '  Current bot token: saved (offline or unverified)\n'
    fi
    if prompt_yes_default '  Keep existing Telegram bot? [Y/n]: '; then
      _need_token=0
    fi
  fi

  if [ "$_need_token" = "1" ]; then
    printf '  To create a private bot: open @BotFather in Telegram -> send /newbot -> paste token below.\n'
    while :; do
      prompt_hidden '  Telegram BotFather token (Enter to skip): ' || return 0
      if [ -z "$REPLY" ]; then
        printf '  Skipped Telegram (you can add it anytime with: install.sh --only telegram)\n'
        return 0
      fi
      _cand="$REPLY"
      _rc=0
      tg_verify_token "$_cand" || _rc=$?
      if [ "$_rc" = "0" ]; then
        if [ -n "$_cur_tok" ] && [ "$_cur_tok" != "$_cand" ]; then
          cfg_del TELEGRAM_OWNER_ID
          rm -f "${STATE_DIR}/telegram-offset.txt"
        fi
        cfg_set TELEGRAM_BOT_TOKEN "$_cand"
        _cur_tok="$_cand"
        _verified=1
        printf '  Verified Telegram bot: @%s\n' "$TG_BOT_USER"
        break
      elif [ "$_rc" = "2" ]; then
        printf '  Token was rejected by Telegram. Please check and try again (or press Enter to skip).\n'
      else
        if prompt_no_default '  Could not reach Telegram API (offline). Save token anyway? [y/N]: '; then
          if [ -n "$_cur_tok" ] && [ "$_cur_tok" != "$_cand" ]; then
            cfg_del TELEGRAM_OWNER_ID
            rm -f "${STATE_DIR}/telegram-offset.txt"
          fi
          cfg_set TELEGRAM_BOT_TOKEN "$_cand"
          _cur_tok="$_cand"
          printf '  Saved Telegram token (offline).\n'
          break
        fi
      fi
    done
  fi

  _cur_owner=$(cfg_get TELEGRAM_OWNER_ID)
  if [ -n "$_cur_owner" ]; then
    printf '  Telegram owner already paired (ID: %s).\n' "$_cur_owner"
  elif [ "$_verified" = "1" ] && [ -n "$_cur_tok" ] && [ -n "$TG_BOT_USER" ]; then
    if prompt_yes_default '  Pair your Telegram account now? [Y/n]: '; then
      tg_live_pair "$_cur_tok" "$TG_BOT_USER"
    else
      printf '  Tip: open @%s in Telegram and send "Hi" after setup to pair.\n' "$TG_BOT_USER"
    fi
  fi
}

# --- Step 3: Signed-In Browser (Chrome / Chromium CDP) ---

find_chrome_bin() {
  _cand=$(cfg_get YOHAKU_CHROME_BIN)
  [ -n "$_cand" ] || _cand="${YOHAKU_CHROME_BIN:-}"
  if [ -n "$_cand" ] && [ -x "$_cand" ]; then
    printf '%s' "$_cand"
    return 0
  fi

  if [ "$OS" = "macos" ]; then
    for _p in \
      "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome" \
      "/Applications/Chromium.app/Contents/MacOS/Chromium" \
      "/Applications/Brave Browser.app/Contents/MacOS/Brave Browser"
    do
      [ -x "$_p" ] && { printf '%s' "$_p"; return 0; }
    done
    for _p in "$HOME"/Library/Caches/ms-playwright/chromium-*/chrome-mac*/Chromium.app/Contents/MacOS/Chromium; do
      [ -x "$_p" ] && { printf '%s' "$_p"; return 0; }
    done
  else
    for _p in \
      /usr/bin/google-chrome \
      /usr/bin/google-chrome-stable \
      /usr/bin/chromium \
      /usr/bin/chromium-browser \
      /snap/bin/chromium \
      /usr/bin/brave-browser
    do
      [ -x "$_p" ] && { printf '%s' "$_p"; return 0; }
    done
    for _b in google-chrome google-chrome-stable chromium chromium-browser brave-browser; do
      if command -v "$_b" >/dev/null 2>&1; then
        command -v "$_b"
        return 0
      fi
    done
    for _p in "$HOME"/.cache/ms-playwright/chromium-*/chrome-linux/chrome; do
      [ -x "$_p" ] && { printf '%s' "$_p"; return 0; }
    done
  fi
  return 1
}

is_default_chrome_path() {
  case "$1" in
    "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome"|\
    "/Applications/Chromium.app/Contents/MacOS/Chromium"|\
    "/Applications/Brave Browser.app/Contents/MacOS/Brave Browser"|\
    /usr/bin/google-chrome|/usr/bin/google-chrome-stable|/usr/bin/chromium|\
    /usr/bin/chromium-browser|/snap/bin/chromium|/usr/bin/brave-browser)
      return 0 ;;
    *) return 1 ;;
  esac
}

offer_install_chrome() {
  _sudo=""
  if [ "$(id -u)" != "0" ] && command -v sudo >/dev/null 2>&1; then
    _sudo="sudo"
  fi

  if [ "$OS" = "macos" ] && command -v brew >/dev/null 2>&1; then
    if prompt_yes_default '  Chrome/Chromium not found. Install Google Chrome via Homebrew? [Y/n]: '; then
      brew install --cask google-chrome && return 0
    fi
  elif [ "$OS" = "linux" ]; then
    if command -v apt-get >/dev/null 2>&1; then
      if prompt_yes_default '  Chrome/Chromium not found. Install Chromium via apt-get? [Y/n]: '; then
        $_sudo apt-get update && ($_sudo apt-get install -y chromium || $_sudo apt-get install -y chromium-browser) && return 0
      fi
    elif command -v dnf >/dev/null 2>&1; then
      if prompt_yes_default '  Chrome/Chromium not found. Install Chromium via dnf? [Y/n]: '; then
        $_sudo dnf install -y chromium && return 0
      fi
    elif command -v pacman >/dev/null 2>&1; then
      if prompt_yes_default '  Chrome/Chromium not found. Install Chromium via pacman? [Y/n]: '; then
        $_sudo pacman -S --noconfirm chromium && return 0
      fi
    elif command -v python3 >/dev/null 2>&1 && python3 -c 'import playwright' >/dev/null 2>&1; then
      if prompt_yes_default '  Chrome/Chromium not found. Install Chromium via Playwright? [Y/n]: '; then
        python3 -m playwright install chromium && return 0
      fi
    fi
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
  if ! is_default_chrome_path "$_chrome"; then
    cfg_set YOHAKU_CHROME_BIN "$_chrome"
  fi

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
  _has_ts=0
  _has_cf=0
  command -v tailscale >/dev/null 2>&1 && _has_ts=1
  if command -v cloudflared >/dev/null 2>&1 || [ -x "${INSTALL_DIR}/cloudflared" ]; then
    _has_cf=1
  fi

  if [ "$_has_ts" = "1" ] && [ "$_has_cf" = "1" ]; then
    printf '  Remote handoff ready (tailscale + cloudflared).\n'
    return 0
  elif [ "$_has_ts" = "1" ]; then
    printf '  Remote handoff ready (tailscale).\n'
    return 0
  elif [ "$_has_cf" = "1" ]; then
    printf '  Remote handoff ready (cloudflared).\n'
    return 0
  fi

  printf '  Neither tailscale nor cloudflared found (needed for 1-time mobile /handoff links).\n'
  if ! prompt_yes_default "  Install cloudflared into ${INSTALL_DIR}? [Y/n]: "; then
    printf '  Skipped remote handoff (handoff links will be localhost-only until cloudflared/tailscale is installed).\n'
    return 0
  fi

  mkdir -p "$INSTALL_DIR"
  if [ "$OS" = "linux" ]; then
    _cf_url="https://github.com/cloudflare/cloudflared/releases/latest/download/cloudflared-linux-${CF_ARCH}"
    printf '  Downloading cloudflared-linux-%s...\n' "$CF_ARCH"
    if curl -fsSL "$_cf_url" -o "${TMP}/cloudflared"; then
      install -m 755 "${TMP}/cloudflared" "${INSTALL_DIR}/cloudflared.new"
      mv -f "${INSTALL_DIR}/cloudflared.new" "${INSTALL_DIR}/cloudflared"
      printf '  Installed cloudflared to %s/cloudflared\n' "$INSTALL_DIR"
    else
      printf '  Warning: failed to download cloudflared (you can install it manually later).\n' >&2
    fi
  else
    _cf_url="https://github.com/cloudflare/cloudflared/releases/latest/download/cloudflared-darwin-${CF_ARCH}.tgz"
    printf '  Downloading cloudflared-darwin-%s.tgz...\n' "$CF_ARCH"
    if curl -fsSL "$_cf_url" -o "${TMP}/cloudflared.tgz" && tar -xzf "${TMP}/cloudflared.tgz" -C "$TMP" && [ -f "${TMP}/cloudflared" ]; then
      install -m 755 "${TMP}/cloudflared" "${INSTALL_DIR}/cloudflared.new"
      mv -f "${INSTALL_DIR}/cloudflared.new" "${INSTALL_DIR}/cloudflared"
      printf '  Installed cloudflared to %s/cloudflared\n' "$INSTALL_DIR"
    else
      printf '  Warning: failed to download cloudflared (you can install via `brew install cloudflared`).\n' >&2
    fi
  fi
}

# --- Step 5: Background Service + Non-Systemd Fallback ---

daemon_running() {
  YOHAKU_CONFIG_DIR="$CONFIG_DIR" YOHAKU_STATE_DIR="$STATE_DIR" "$YOHAKU_BIN" doctor 2>/dev/null | grep -q 'Background daemon[[:space:]]*running'
}

stop_detached_daemon() {
  _djson="${STATE_DIR}/daemon.json"
  [ -f "$_djson" ] || return 0
  _pid=$(sed -n 's/.*"pid"[[:space:]]*:[[:space:]]*\([0-9]*\).*/\1/p' "$_djson" | head -n 1)
  if [ -n "$_pid" ] && kill -0 "$_pid" 2>/dev/null; then
    kill "$_pid" 2>/dev/null || true
    _w=0
    while [ "$_w" -lt 5 ] && kill -0 "$_pid" 2>/dev/null; do
      sleep 1
      _w=$((_w + 1))
    done
  fi
  rm -f "$_djson"
}

setup_service() {
  printf '\n[5/5] Background Service\n'
  _was_running=0
  if daemon_running; then
    _was_running=1
  fi

  if [ "$_was_running" = "1" ]; then
    if [ "$CONFIG_CHANGED" = "1" ]; then
      if ! prompt_yes_default '  Restart background service to apply updated config? [Y/n]: '; then
        return 0
      fi
    else
      if ! prompt_no_default '  Background service is already running. Restart? [y/N]: '; then
        return 0
      fi
    fi
  else
    if ! prompt_yes_default '  Install & start background service? [Y/n]: '; then
      return 0
    fi
  fi

  # If custom CONFIG_DIR/STATE_DIR or non-systemd Linux, ensure old daemon restarts cleanly
  _custom_cfg=0
  if [ "$CONFIG_DIR" != "${XDG_CONFIG_HOME:-$HOME/.config}/yohaku" ]; then
    _custom_cfg=1
  fi

  if [ "$_custom_cfg" = "0" ]; then
    if [ "$_was_running" = "1" ]; then
      YOHAKU_CONFIG_DIR="$CONFIG_DIR" YOHAKU_STATE_DIR="$STATE_DIR" "$YOHAKU_BIN" service stop >/dev/null 2>&1 || true
      stop_detached_daemon
    fi
    YOHAKU_CONFIG_DIR="$CONFIG_DIR" YOHAKU_STATE_DIR="$STATE_DIR" "$YOHAKU_BIN" service install || true

    # Wait briefly for launchd/systemd startup
    _i=0
    while [ "$_i" -lt 3 ]; do
      if daemon_running; then
        printf '  Background service is running.\n'
        return 0
      fi
      sleep 1
      _i=$((_i + 1))
    done
  else
    stop_detached_daemon
  fi

  # Non-systemd Linux fallback (containers, cloud sandboxes, WSL) or custom config dir
  mkdir -p "$STATE_DIR"
  stop_detached_daemon
  printf '  Starting detached background daemon (logs: %s/yohaku.log)...\n' "$STATE_DIR"
  YOHAKU_CONFIG_DIR="$CONFIG_DIR" YOHAKU_STATE_DIR="$STATE_DIR" \
    nohup "$YOHAKU_BIN" serve >> "${STATE_DIR}/yohaku.log" 2>&1 </dev/null &

  _i=0
  while [ "$_i" -lt 5 ]; do
    if daemon_running; then
      printf '  Background daemon started.\n'
      return 0
    fi
    sleep 1
    _i=$((_i + 1))
  done

  printf '  Warning: daemon did not report ready within 5s. Check %s/yohaku.log\n' "$STATE_DIR" >&2
}

# --- Main ---

install_binary

if [ "$NO_SETUP" = "1" ]; then
  exit 0
fi

if ! init_tty; then
  printf '\nNon-interactive shell detected. Run `%s setup` or re-run install.sh interactively.\n' "$YOHAKU_BIN"
  exit 0
fi

printf '\n=== Yohaku Setup ===\n'
mkdir -p "$CONFIG_DIR" "$STATE_DIR"

if want_section model;    then setup_model;    fi
if want_section telegram; then setup_telegram; fi
if want_section browser;  then setup_browser;  fi
if want_section handoff;  then setup_handoff;  fi
if want_section service; then
  setup_service
elif [ "$CONFIG_CHANGED" = "1" ] && daemon_running; then
  setup_service
fi

printf '\n=== Verification ===\n'
YOHAKU_CONFIG_DIR="$CONFIG_DIR" YOHAKU_STATE_DIR="$STATE_DIR" "$YOHAKU_BIN" doctor || true
printf '\nDone! Chat via Telegram or run `yohaku` in your terminal.\n'
