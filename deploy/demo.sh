#!/usr/bin/env bash
set -euo pipefail

root=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd -P)
if [[ ${1:-} == --help && $# == 1 ]]; then
    printf '%s\n' 'Usage: yohaku-demo' \
        'Run a verified job through the configured live provider, with up to four model calls.'
    exit 0
fi
if (( $# )) && [[ $# != 1 || $1 != --hosted ]]; then
    printf '%s\n' 'Usage: yohaku-demo' >&2
    exit 2
fi
arch=$(uname -m)
case "$(uname -s)/$arch" in
    Linux/aarch64|Linux/x86_64) ;;
    *) printf '%s\n' 'Use this demo on Linux ARM64 or x86-64.' >&2; exit 1 ;;
esac
if [[ -f $root/SHA256SUMS ]]; then
    binary="$root/yohaku-linux-$arch"
else
    binary="$HOME/.local/bin/yohaku"
fi
if [[ ! -x $binary ]]; then
    printf '%s\n' 'Install Yohaku for this Linux architecture first.' >&2
    exit 1
fi
expected=$(printf 'ready\n' | sha256sum)
admitted=$("$binary" start --task 'Write ready followed by exactly one newline to the file result.' \
    --duration-s 90 --max-model-calls 4 --artifact-sha256 "${expected%% *}")
run_id=$(python3 -c 'import json, sys; print(json.load(sys.stdin)["id"])' <<< "$admitted")
printf 'Run ID %s\n' "$run_id"
"$binary" --human wait --timeout-s 95 "$run_id"
"$binary" artifact "$run_id"
