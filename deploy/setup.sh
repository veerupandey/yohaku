#!/usr/bin/env bash
set -euo pipefail
set +x
umask 077

share="$HOME/.local/share/yohaku"
worker="$HOME/.local/bin/yohaku"
config="$HOME/.config/yohaku"
credentials="$config/worker.env"
template="$share/worker.env.example"
mode=${1:-guided}
export PATH="$HOME/.local/bin:$PATH"

unconfigured() {
    [[ ! -L $credentials ]] &&
        { [[ ! -e $credentials ]] || cmp -s -- "$template" "$credentials"; }
}

save_provider() (
    flock --exclusive 9
    if ! unconfigured; then
        return 0
    fi
    staging=$(mktemp -- "$config/.worker.env.XXXXXX")
    trap 'rm -f -- "$staging"' EXIT
    python3 - "$staging" "$1" <<'PY'
import json
import os
from pathlib import Path
import shutil
import sys

path, protocol = sys.argv[1:]
names = ["YOHAKU_MODEL_URL", "YOHAKU_MODEL_NAME", "YOHAKU_MODEL_KEY"]
if protocol.startswith("openai_"):
    names += ["OPENAI_API_KEY", "OPENAI_BASE_URL", "OPENAI_MODEL"]
elif protocol == "anthropic_compat":
    names += ["ANTHROPIC_API_KEY", "ANTHROPIC_BASE_URL", "ANTHROPIC_MODEL"]
else:
    names = ["YOHAKU_MODEL_NAME", "CODEX_HOME", "CODEX_MODEL", "PATH"]
values = {name: os.environ[name] for name in names if os.environ.get(name, "").strip()}
values["YOHAKU_MODEL_PROTOCOL"] = protocol
if protocol == "codex_app_server":
    executable = shutil.which(os.environ.get("KAGEHA_CODEX_BIN", "codex"))
    if not executable:
        raise SystemExit("Codex executable unavailable for the worker service")
    values["KAGEHA_CODEX_BIN"] = str(Path(executable).absolute())
for name, value in values.items():
    if any(ord(character) < 32 or ord(character) == 127 for character in value):
        raise SystemExit(f"Invalid control character in {name}")
Path(path).write_text("".join(f"{name}={json.dumps(value, ensure_ascii=False)}\n"
                              for name, value in values.items()), encoding="utf-8")
PY
    mv -fT -- "$staging" "$credentials"
) 9< "$config"

guide() (
    if ! (true < /dev/tty) 2>/dev/null; then
        printf '%s\n' 'Run yohaku setup in a terminal or export your provider settings.' >&2
        return 1
    fi
    exec 3<>/dev/tty
    local choice=2 protocol
    if [[ $mode == guided ]]; then
        printf '%s\n' 'Connect Yohaku to a provider' \
            '  1. Sign in with ChatGPT through Codex' \
            '  2. OpenAI API' \
            '  3. Anthropic API' \
            '  4. OpenAI-compatible endpoint' >&3
        printf 'Provider [1–4]: ' >&3
        read -r choice <&3
    fi
    unset YOHAKU_MODEL_URL YOHAKU_MODEL_NAME YOHAKU_MODEL_KEY
    unset OPENAI_BASE_URL OPENAI_API_KEY OPENAI_MODEL ANTHROPIC_BASE_URL ANTHROPIC_API_KEY ANTHROPIC_MODEL
    case "$choice" in
        1)
            export YOHAKU_MODEL_PROTOCOL=codex_app_server
            local codex=${KAGEHA_CODEX_BIN:-codex}
            if ! command -v "$codex" >/dev/null; then
                printf '%s\n' 'Install Codex on this worker, then run yohaku setup again.' \
                    'https://learn.chatgpt.com/docs/cli' >&3
                return 1
            fi
            if ! "$codex" login status >/dev/null 2>&1; then
                "$codex" login --device-auth <&3 >&3 2>&3
            fi
            ;;
        2|3|4)
            local key model
            case "$choice" in
                2) export YOHAKU_MODEL_PROTOCOL=openai_responses ;;
                3) export YOHAKU_MODEL_PROTOCOL=anthropic_compat ;;
                4)
                    export YOHAKU_MODEL_PROTOCOL=openai_compat
                    printf 'Base URL: ' >&3
                    read -r OPENAI_BASE_URL <&3
                    [[ -n $OPENAI_BASE_URL ]] || { printf 'Enter the endpoint base URL.\n' >&3; return 1; }
                    export OPENAI_BASE_URL
                    ;;
            esac
            if [[ $choice == 4 ]]; then
                printf 'Model ID: ' >&3
            else
                printf 'Model ID [provider default]: ' >&3
            fi
            read -r model <&3
            if [[ $choice == 4 ]]; then
                printf 'API key [Enter if the endpoint has no authentication]: ' >&3
            else
                printf 'API key: ' >&3
            fi
            read -rs key <&3
            printf '\n' >&3
            export YOHAKU_MODEL_NAME="$model" YOHAKU_MODEL_KEY="$key"
            ;;
        *) printf 'Choose a provider from 1 to 4.\n' >&3; return 1 ;;
    esac
    protocol=$("$worker" provider-check)
    save_provider "$protocol"
)

if unconfigured; then
    install -d -m 700 -- "$config"
    if [[ $mode == openai && -z ${OPENAI_API_KEY:-} ]]; then
        guide
    elif protocol=$("$worker" provider-check 2>/dev/null); then
        save_provider "$protocol"
    elif [[ $mode == auto ]]; then
        printf '%s\n' 'Run ~/.local/bin/yohaku to choose a provider and start chatting.'
        exit 0
    else
        guide
    fi
fi
[[ -f $credentials && -r $credentials ]] || {
    printf 'Provider configuration is unreadable at %s\n' "$credentials" >&2
    exit 1
}
systemctl --user enable --now yohaku.service
