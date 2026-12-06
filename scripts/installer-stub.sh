#!/usr/bin/env bash
set -euo pipefail

if [[ ${1:-} == --help || ${1:-} == -h ]]; then
    printf '%s\n' 'Usage: bash yohaku-linux.run [--openai]' \
        'Install Yohaku on Ubuntu 24.04, selecting ARM64 or x86-64 automatically.' \
        'Launch yohaku to choose Codex, OpenAI, Anthropic, or a compatible endpoint.' \
        'Export provider settings to configure automatically. Host prerequisites may require sudo.'
    exit 0
fi
if (( $# )) && [[ $# != 1 || $1 != --openai ]]; then
    printf '%s\n' 'Usage: bash yohaku-linux.run [--openai]' >&2
    exit 2
fi

case "$(uname -s)/$(uname -m)" in
    Linux/aarch64)
        package='@ARM_NAME@'
        offset=0
        bytes=@ARM_BYTES@
        digest=@ARM_SHA@
        ;;
    Linux/x86_64)
        package='@X86_NAME@'
        offset=@ARM_BYTES@
        bytes=@X86_BYTES@
        digest=@X86_SHA@
        ;;
    *)
        printf '%s\n' 'Use this installer on Ubuntu 24.04 for ARM64 or x86-64.' >&2
        exit 1
        ;;
esac
installer=${BASH_SOURCE[0]}
line=$(grep -an -m1 '^__YOHAKU_PAYLOAD__$' -- "$installer")
header_size=$(head -n "${line%%:*}" -- "$installer" | wc -c)
work=$(mktemp -d)
trap 'rm -rf -- "$work"' EXIT

dd if="$installer" of="$work/$package.tar.gz" iflag=skip_bytes,count_bytes \
    skip="$((header_size + offset))" count="$bytes" bs=1M status=none
if ! (cd "$work" && printf '%s  %s.tar.gz\n' "$digest" "$package" | sha256sum --check --quiet); then
    printf '%s\n' 'The embedded Yohaku archive failed verification. Download the installer again.' >&2
    exit 1
fi
tar -xzf "$work/$package.tar.gz" -C "$work"
bash "$work/$package/install.sh" --setup-host "$@"
exit 0
__YOHAKU_PAYLOAD__
