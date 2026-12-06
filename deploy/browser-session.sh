#!/usr/bin/env bash
set -euo pipefail

usage() {
    local name=${0##*/}
    printf '%s\n' \
        "Usage: $name start TAB_URL [options]" \
        "       $name run SESSION COMMAND [arguments]" \
        "       $name stop SESSION" \
        'Run commands: start, status, wait, meter, events, artifact, continue, stop.' \
        'Options:' \
        '  --chrome-data-dir PATH    Use this existing Chrome profile directory.' \
        '  --worker-env PATH         Use this provider configuration.' \
        '  --artifact-verifier PATH  Use this local artifact verifier.' \
        '  --allow-input             Let the run send clicks and fills to the approved tab.'
}

stop_unit() {
    local load_state
    load_state=$(systemctl --user show --property=LoadState --value "$1") || return
    if [[ $load_state != not-found ]]; then
        systemctl --user stop "$1"
    fi
}

action=${1:-}
case $action in
    --help|-h) usage; exit 0 ;;
    start|run|stop) shift ;;
    *) usage >&2; exit 2 ;;
esac

if ! systemctl --user show-environment >/dev/null 2>&1; then
    printf '%s\n' 'Run this command from a Linux session with a systemd user manager.' >&2
    exit 1
fi
sessions="$(systemd-path user-state-private)/yohaku-tabs"

if [[ $action != start ]]; then
    if [[ $# == 0 || ! $1 =~ ^tab\.[A-Za-z0-9]{8}$ || ! -d $sessions/$1 ]]; then
        printf '%s\n' 'Pass the session ID printed when you started the browser session.' >&2
        exit 2
    fi
    session=$1
    shift
    state=$sessions/$session
fi

if [[ $action == stop ]]; then
    if (( $# )); then usage >&2; exit 2; fi
    stop_unit "yohaku-$session-worker.service"
    stop_unit "yohaku-$session-chrome.service"
    printf 'Stopped %s. Session files are in %s.\n' "$session" "$state"
    exit 0
fi

release=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd -P)
arch=$(uname -m)
if [[ -f $release/SHA256SUMS ]]; then
    worker="$release/yohaku-linux-$arch"
    browser="$release/kageha-browser-linux-$arch"
    template="$release/deploy/worker.env.example"
else
    share="$HOME/.local/share/yohaku"
    worker="$HOME/.local/bin/yohaku"
    browser="$share/kageha-browser"
    template="$share/worker.env.example"
fi
if [[ $(uname -s) != Linux || ! -x $worker || ! -x $browser ]]; then
    printf '%s\n' 'Install Yohaku or run this helper from the Linux archive that matches this host.' >&2
    exit 1
fi

if [[ $action == run ]]; then
    command=${1:-}
    run_args=()
    case $command in
        start)
            grant=$(sha256sum <"$state/grant.json")
            run_args=(--browser-grant "${grant%% *}")
            ;;
        status|wait|meter|events|artifact|continue|stop) ;;
        *) usage >&2; exit 2 ;;
    esac
    shift
    exec "$worker" "$command" --socket "$state/worker/worker.sock" "${run_args[@]}" "$@"
fi

if [[ $# == 0 || $1 == -* ]]; then
    usage >&2
    exit 2
fi
tab_url=$1
shift
chrome_data="${XDG_CONFIG_HOME:-$HOME/.config}/google-chrome"
worker_env="$HOME/.config/yohaku/worker.env"
verifier=
read_only=(--read-only)
while (( $# )); do
    case $1 in
        --allow-input) read_only=(); shift ;;
        --chrome-data-dir|--worker-env|--artifact-verifier)
            if [[ $# -lt 2 || $2 == -* ]]; then
                printf 'Pass a path after %s.\n' "$1" >&2
                exit 2
            fi
            case $1 in
                --chrome-data-dir) chrome_data=$2 ;;
                --worker-env) worker_env=$2 ;;
                --artifact-verifier) verifier=$2 ;;
            esac
            shift 2
            ;;
        *) usage >&2; exit 2 ;;
    esac
done

if [[ ! -f $worker_env ]] || cmp -s -- "$worker_env" "$template"; then
    printf 'Configure a provider in %s before starting a browser session.\n' "$worker_env" >&2
    exit 1
fi
worker_env=$(realpath -e -- "$worker_env")
worker_args=()
if [[ -n $verifier ]]; then
    verifier=$(realpath -e -- "$verifier")
    if [[ ! -f $verifier || ! -x $verifier ]]; then
        printf 'The artifact verifier must be an executable file: %s\n' "$verifier" >&2
        exit 1
    fi
    worker_args=(--artifact-verifier "$verifier")
fi

umask 077
mkdir -p -- "$sessions"
state=$(mktemp -d -- "$sessions/tab.XXXXXXXX")
session=${state##*/}
socket="$state/worker/worker.sock"
browser_unit="yohaku-$session-chrome.service"
worker_unit="yohaku-$session-worker.service"
cleanup_failed_setup() {
    if (( $1 == 0 )); then return; fi
    if stop_unit "$worker_unit" && stop_unit "$browser_unit"; then
        rm -rf -- "$state"
    fi
}
trap 'cleanup_failed_setup $?' EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

if (( $(printf '%s' "$socket" | wc -c) >= 108 )); then
    printf '%s\n' 'The worker socket path is too long. Run again with XDG_STATE_HOME set to a shorter private directory.' >&2
    exit 1
fi

mkdir -m 700 -- "$state/browser"
"$worker" prepare-chrome --chrome-data-dir "$chrome_data" --tab-url "$tab_url" \
    --workspace "$session" --adapter "$state/adapter.json"
systemd-run --user --quiet --unit="$browser_unit" --collect --property=Type=exec \
    --property=UMask=0077 "$browser" --state-dir "$state/browser" \
    --instance-id "$session" --application-id "$session" \
    --adapter-config "$state/adapter.json" --standalone on
for attempt in {1..100}; do
    [[ ! -s $state/browser/daemon.json ]] || break
    sleep .1
done
if [[ ! -s $state/browser/daemon.json ]]; then
    printf 'The browser service did not start. Inspect journalctl --user -u %s.\n' "$browser_unit" >&2
    exit 1
fi
grant=$("$worker" attach-chrome --daemon-state "$state/browser" --tab-url "$tab_url" \
    --workspace "$session" --grant "$state/grant.json" "${read_only[@]}")
systemd-run --user --quiet --unit="$worker_unit" --collect \
    --property=Type=notify --property=Delegate=yes --property=UMask=0077 \
    --property=Restart=on-failure --property=RestartSec=2s --property=KillMode=mixed \
    --property=TimeoutStopSec=10s --property="EnvironmentFile=$worker_env" \
    "$worker" serve --state-dir "$state/worker" --signed-in-browser "$state/grant.json" \
    "${worker_args[@]}"
printf 'Session %s\nSocket %s\nGrant %s\n' "$session" "$socket" "$grant"
