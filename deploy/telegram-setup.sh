#!/usr/bin/env bash
set -euo pipefail
set +x
umask 077

usage() {
    printf '%s\n' 'Usage: yohaku-telegram [--web]' \
        'Connect your private Telegram bot to the Yohaku worker.' \
        'Use --web to enable isolated networking and install image and PDF tools.'
}
web=false
case "$#:${1:-}" in
    0:) ;;
    1:--web) web=true ;;
    1:--help|1:-h) usage; exit 0 ;;
    *) usage >&2; exit 2 ;;
esac
if ! systemctl --user is-active --quiet yohaku.service; then
    "$HOME/.local/bin/yohaku" setup
fi

share="$HOME/.local/share/yohaku"
config="$HOME/.config/yohaku/away.json"
state=$(systemd-path user-state-private)
node="$share/node/bin/node"
relay="$share/integrations/away.mjs"
install -d -m 700 -- "$(dirname -- "$config")" "$state/yohaku-away" "$(dirname -- "$node")"

if [[ ! -x $node ]]; then
    installed=$(type -P node || true)
    if [[ -n $installed ]] && "$installed" -e 'process.exit(Number(process.versions.node.split(".")[0]) >= 24 ? 0 : 1)' 2>/dev/null; then
        ln -sfnT -- "$installed" "$node"
    else
        printf '%s\n' 'Installing the Telegram relay runtime for this user.'
        python3 - "$node" <<'PY'
from hashlib import file_digest
from pathlib import Path
import platform
import shutil
import sys
import tarfile
import tempfile
import urllib.request

version = "24.23.0"
arch, expected = {
    "aarch64": ("arm64", "2887a787e600588c0bac69748f8544b5627aff1e6957634225e6f59940297d7b"),
    "x86_64": ("x64", "2fc22187ff0f84142061112bb34fa8e1f5161172f0735b8aa98ba45917fa2369"),
}[platform.machine()]
package = f"node-v{version}-linux-{arch}"
destination = Path(sys.argv[1])
with tempfile.TemporaryDirectory(dir=destination.parent) as scratch:
    with tempfile.TemporaryFile() as download:
        with urllib.request.urlopen(f"https://nodejs.org/dist/v{version}/{package}.tar.xz", timeout=30) as response:
            shutil.copyfileobj(response, download)
        download.seek(0)
        if file_digest(download, "sha256").hexdigest() != expected:
            raise SystemExit("Node.js download failed checksum verification")
        download.seek(0)
        binary = Path(scratch) / "node"
        with tarfile.open(fileobj=download, mode="r:xz") as archive, binary.open("wb") as output:
            shutil.copyfileobj(archive.extractfile(f"{package}/bin/node"), output)
        binary.chmod(0o755)
        binary.replace(destination)
PY
    fi
fi

if [[ ! -e $config && ! -L $config ]]; then
    read -rs -p 'Paste your BotFather token: ' token </dev/tty
    printf '\n' >&2
    printf '%s\n' "$token" | "$node" "$relay" --pair "$config" "$state/yohaku/worker.sock" "$state/yohaku-away/away.sqlite"
    unset token
fi
"$node" "$relay" --check-config "$config"
if "$web"; then
    missing=()
    [[ -x /usr/bin/rootlesskit ]] || missing+=(rootlesskit)
    [[ -x /usr/bin/slirp4netns ]] || missing+=(slirp4netns)
    [[ -x /usr/bin/curl ]] || missing+=(curl)
    [[ -x /usr/bin/ffmpeg && -x /usr/bin/ffprobe ]] || missing+=(ffmpeg)
    [[ -x /usr/bin/pdfinfo && -x /usr/bin/pdftoppm ]] || missing+=(poppler-utils)
    /usr/bin/python3 -c 'import PIL' 2>/dev/null || missing+=(python3-pil)
    if (( ${#missing[@]} )); then
        printf 'Installing web and media tools for Yohaku.\n'
        sudo apt-get update
        sudo apt-get install --yes "${missing[@]}"
    fi
    web_env="$(dirname -- "$config")/web.env"
    if [[ ! -e $web_env && ! -L $web_env ]]; then
        staging=$(mktemp -- "${web_env}.XXXXXX")
        trap 'rm -f -- "$staging"' EXIT
        printf 'YOHAKU_RUN_NETWORK=true\n' > "$staging"
        mv -fT -- "$staging" "$web_env"
        if ! systemctl --user restart yohaku.service; then
            rm -f -- "$web_env"
            systemctl --user restart yohaku.service
            printf '%s\n' 'Isolated networking could not start. Check journalctl --user -u yohaku.service.' >&2
            exit 1
        fi
    else
        systemctl --user restart yohaku.service
    fi
    systemctl --user try-restart yohaku-away.service
fi
systemctl --user enable --now yohaku-away.service
printf '%s\n' 'Telegram is ready. Send a message to your bot.'
