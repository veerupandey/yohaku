#!/usr/bin/env bash
set -euo pipefail
set +x

release=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd -P)

usage() {
    printf '%s\n' 'Usage: ./install.sh [--openai] [--setup-host]' \
        'Install Yohaku and start the worker when a live provider is configured.' \
        'Run yohaku after installation to choose your provider and start chatting.' \
        'Use --openai to enter an OpenAI API key interactively.' \
        'Use --setup-host to install missing Ubuntu prerequisites with sudo.'
}

die() { printf '%s\n' "$*" >&2; exit 1; }

mode=install
setup_host=false
for argument; do
    case "$argument" in
        --help|-h) usage; exit 0 ;;
        --setup-host) setup_host=true ;;
        --openai)
            [[ $mode == install ]] || { usage >&2; exit 2; }
            mode=${argument#--}
            ;;
        *) usage >&2; exit 2 ;;
    esac
done

(( EUID != 0 )) || die 'Run this as your Linux user. Host setup asks for sudo when needed.'
arch=$(uname -m)
case "$(uname -s)/$arch" in
    Linux/aarch64|Linux/x86_64) ;;
    *) printf '%s\n' 'Use this installer on Linux ARM64 or x86-64.' >&2; exit 1 ;;
esac
worker="$release/yohaku-linux-$arch"
if [[ ! -x $worker ]]; then
    printf 'This archive has no Linux worker for %s. Use the archive that matches this host.\n' "$arch" >&2
    exit 1
fi
for dependency in sha256sum systemctl systemd-path; do
    if ! command -v "$dependency" >/dev/null; then
        die "Missing $dependency. Use an Ubuntu 24.04 login with systemd."
    fi
done
if ! systemctl --user show-environment >/dev/null 2>&1; then
    die 'The systemd user manager is unavailable. Sign in as your Linux user and run the installer in that session.'
fi
(cd "$release" && sha256sum --check --quiet SHA256SUMS)

ubuntu_noble() {
    grep -qx 'ID=ubuntu' /etc/os-release &&
        grep -Eq '^VERSION_ID="?24\.04"?$' /etc/os-release
}

package_index_ready=false
install_packages() {
    ubuntu_noble && command -v sudo >/dev/null ||
        die "Ask your administrator to install: $*"
    printf 'Installing Ubuntu prerequisites: %s\n' "$*"
    if ! "$package_index_ready"; then
        sudo apt-get update || die 'Could not update Ubuntu’s package index. Check the host’s package sources and retry.'
        package_index_ready=true
    fi
    sudo DEBIAN_FRONTEND=noninteractive apt-get install --yes "$@" ||
        die "Could not install the Ubuntu prerequisites. Ask your administrator to install: $*"
}

missing=()
command -v bwrap >/dev/null || missing+=(bubblewrap)
command -v python3 >/dev/null || missing+=(python3)
command -v git >/dev/null || missing+=(git)
command -v flock >/dev/null || missing+=(util-linux)
if (( ${#missing[@]} )); then
    "$setup_host" || die "Install the missing packages with: sudo apt install ${missing[*]}"
    install_packages "${missing[@]}"
fi

preflight() {
    systemd-run --user --scope --quiet --collect --expand-environment=no --property=Delegate=yes \
        bash -euc '
            scope=$(cut -d: -f3 /proc/self/cgroup)
            exec "$1" preflight --cgroup-root "/sys/fs/cgroup$scope"
        ' yohaku-install "$worker"
}

if "$setup_host"; then
    printf '%s\n' 'Checking the Linux sandbox.'
    if ! problem=$(preflight 2>&1); then
        profile=/etc/apparmor.d/bwrap-userns-restrict
        packaged=/usr/share/apparmor/extra-profiles/bwrap-userns-restrict
        if ! ubuntu_noble || [[ $problem != *'bwrap: loopback: Failed RTM_NEWADDR: Operation not permitted'* ||
                -e $profile || -L $profile ]]; then
            printf '%s\n' "$problem" >&2
            die 'Sandbox setup failed. See the Ubuntu host setup in the quickstart.'
        fi
        [[ -r $packaged ]] || install_packages apparmor-profiles
        printf '%s\n' 'Loading Ubuntu’s Bubblewrap AppArmor profile.'
        sudo bash -c 'set -C; umask 022; cat "$1" > "$2"' yohaku "$packaged" "$profile" ||
            die 'The Bubblewrap profile could not be created. Check the existing AppArmor configuration.'
        if ! sudo apparmor_parser --add "$profile"; then
            sudo rm -f -- "$profile"
            die 'The Bubblewrap profile could not be loaded. Check the existing AppArmor configuration.'
        fi
        preflight
    fi
fi
install_local() {
    local mode=$1 source=$2 destination=$3 staging
    install -d -- "$(dirname -- "$destination")"
    staging=$(mktemp -- "${destination}.XXXXXX")
    if ! install -m "$mode" -- "$source" "$staging" || ! mv -fT -- "$staging" "$destination"; then
        rm -f -- "$staging"
        return 1
    fi
}

bin="$HOME/.local/bin"
share="$HOME/.local/share/yohaku"
template="$release/deploy/worker.env.example"
unit="$(systemd-path user-configuration)/systemd/user/yohaku.service"
state="$(systemd-path user-state-private)/yohaku"
if [[ -L $state ]]; then
    printf 'Yohaku requires a private state directory. Inspect the existing symlink at %s before reinstalling.\n' "$state" >&2
    exit 1
fi
restart_units=()
if systemctl --user is-active --quiet yohaku.service; then
    restart_units+=(yohaku.service)
fi
if systemctl --user is-active --quiet yohaku-away.service; then
    restart_units+=(yohaku-away.service)
fi
install -d -m 700 -- "$state"
install_local 755 "$worker" "$bin/yohaku"
install_local 755 "$release/setup.sh" "$share/setup.sh"
install_local 755 "$release/demo.sh" "$bin/yohaku-demo"
install_local 755 "$release/browser-session.sh" "$bin/yohaku-browser"
install_local 755 "$release/repo-audit.sh" "$bin/yohaku-audit"
install_local 755 "$release/telegram-setup.sh" "$bin/yohaku-telegram"
install_local 755 "$release/github-patch.sh" "$share/github-patch.sh"
install_local 755 "$release/media-verifier.sh" "$share/media-verifier.sh"
install_local 755 "$release/result-verifier.py" "$share/result-verifier.py"
for module in away telegram-chat github-fix; do
    install_local 644 "$release/integrations/$module.mjs" "$share/integrations/$module.mjs"
done
install_local 644 "$release/deploy/yohaku-away.service" "$(dirname -- "$unit")/yohaku-away.service"
install_local 644 "$release/examples/repo-link-verifier.py" "$share/repo-link-verifier.py"
install_local 644 "$release/examples/repo-audit-task.txt" "$share/repo-audit-task.txt"
install_local 755 "$release/kageha-browser-linux-$arch" "$share/kageha-browser"
install_local 644 "$release/KAGEHA-LICENSE" "$share/KAGEHA-LICENSE"
install_local 644 "$release/KAGEHA_BROWSER_SOURCE" "$share/KAGEHA_BROWSER_SOURCE"
install_local 644 "$template" "$share/worker.env.example"
install_local 644 "$release/deploy/yohaku.service" "$unit"
systemctl --user daemon-reload

printf 'Installed %s\n' "$("$bin/yohaku" --version)"
if [[ $mode == openai ]]; then
    "$share/setup.sh" openai
else
    "$share/setup.sh" auto
fi
if systemctl --user is-active --quiet yohaku.service; then
    printf '%s\n' 'Run ~/.local/bin/yohaku to chat, or ~/.local/bin/yohaku-telegram to pair your bot.'
fi
if [[ $(command -v yohaku || true) != "$bin/yohaku" ]]; then
    printf '%s\n' 'To use yohaku by name in this shell, run: export PATH="$HOME/.local/bin:$PATH"'
fi
if (( ${#restart_units[@]} )); then
    printf 'When your jobs finish, load the upgrade with: systemctl --user restart %s\n' "${restart_units[*]}"
fi
