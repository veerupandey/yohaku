#!/usr/bin/env bash
set -euo pipefail
umask 077

bin=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd -P)
worker="$bin/yohaku"
share="$HOME/.local/share/yohaku"
root="${XDG_STATE_HOME:-$HOME/.local/state}"
[[ $root == /* ]] || root="$HOME/.local/state"
credentials="$HOME/.config/yohaku/worker.env"
budget=8

usage() {
    printf '%s\n' \
        'Run a verified Markdown link audit against a pinned Git commit.' \
        '  yohaku-audit start [REPOSITORY]' \
        '  yohaku-audit status AUDIT_ID' \
        '  yohaku-audit wait AUDIT_ID' \
        '  yohaku-audit stop AUDIT_ID'
}

die() { printf '%s\n' "$*" >&2; exit 1; }

find_run() {
    if [[ -s $job/run-id ]]; then
        cat "$job/run-id"
    elif [[ -f $job/state/runs.sqlite ]]; then
        # Status and Stop can recover a lost reply without admitting new work.
        python3 - "$job/state/runs.sqlite" "$id" <<'PY'
from pathlib import Path
import sqlite3
import sys

with sqlite3.connect(Path(sys.argv[1]).as_uri() + "?mode=ro", uri=True) as db:
    row = db.execute("SELECT id FROM runs WHERE request_key=?", [sys.argv[2]]).fetchone()
    if row:
        print(row[0])
PY
    fi
}

admit() {
    local admission staged
    if [[ ! -s $job/run-id ]]; then
        admission=$("$worker" start --socket "$socket" --request-key "$id" \
            --deadline-unix-ms "$(cat "$job/deadline")" --revision "$(cat "$job/revision")" \
            --max-model-calls "$budget" --task "$(cat "$job/task")") || return
        staged=$(mktemp -- "$job/run-id.XXXXXXXX") || return
        if ! python3 -c 'import json, sys; print(json.load(sys.stdin)["id"])' \
            <<<"$admission" >"$staged" || ! mv -fT -- "$staged" "$job/run-id"; then
            rm -f -- "$staged"
            return 1
        fi
    fi
    cat "$job/run-id"
}

start() {
    local repository revision run_id
    [[ -x $worker && -r $share/repo-link-verifier.py && -r $share/repo-audit-task.txt ]] ||
        die 'Install Yohaku from its Linux archive first.'
    [[ -r $credentials ]] || die "Configure a model provider in $credentials first."
    command -v git >/dev/null || die 'Install Git to audit a repository.'
    repository=$(git -C "${1:-.}" rev-parse --show-toplevel)
    revision=$(git -C "$repository" rev-parse --verify 'HEAD^{commit}')

    mkdir -p -- "$root"
    job=$(mktemp -d -- "$root/yohaku-audit.XXXXXXXX")
    id=${job##*/}
    socket="$job/state/worker.sock"
    python3 "$share/repo-link-verifier.py" "$repository" "$revision" > "$job/verify"
    chmod 700 "$job/verify"
    printf '%s\n' "$revision" > "$job/revision"
    cp -- "$share/repo-audit-task.txt" "$job/task"
    # A stable deadline lets a reconnect replay admission after a lost response.
    printf '%s\n' "$(( $(date +%s%3N) + 180000 ))" > "$job/deadline"
    systemd-run --user --quiet --unit="$id" --collect --expand-environment=no \
        --property=Delegate=yes --property=Type=notify --property=Restart=on-failure \
        --property=TimeoutStartSec=20s --property="EnvironmentFile=$credentials" \
        "$worker" serve --state-dir "$job/state" \
        --repository "$repository" --artifact-verifier "$job/verify"
    printf 'Audit %s · commit %s\n' "$id" "$revision" >&2
    printf 'Reconnect with yohaku-audit wait %s\n' "$id" >&2
    run_id=$(admit)
    printf 'Run %s\n' "$run_id"
}

wait_for_result() {
    local run_id=$1 status=0 staged
    "$worker" --human wait --socket "$socket" --timeout-s 185 "$run_id" >&2 || status=$?
    if [[ -s $job/report.json ]]; then
        cat "$job/report.json"
        return
    fi
    case $status in
        0)
            staged=$(mktemp -- "$job/report.XXXXXXXX")
            if ! "$worker" artifact --socket "$socket" "$run_id" >"$staged" ||
                ! mv -fT -- "$staged" "$job/report.json"; then
                rm -f -- "$staged"
                if [[ -s $job/report.json ]]; then
                    cat "$job/report.json"
                    return
                fi
                return 1
            fi
            systemctl --user stop "$id" || printf 'Stop the idle worker with systemctl --user stop %s\n' "$id" >&2
            cat "$job/report.json"
            ;;
        1|130)
            printf '%s\n' "$status" > "$job/exit-status"
            systemctl --user stop "$id" || true
            return "$status"
            ;;
        *) return "$status" ;;
    esac
}

case ${1:---help} in
    --help|-h) usage ;;
    start)
        (( $# <= 2 )) || die 'Usage: yohaku-audit start [REPOSITORY]'
        start "${2:-.}"
        ;;
    status|wait|stop)
        (( $# == 2 )) || die "Usage: yohaku-audit $1 AUDIT_ID"
        id=$2
        [[ $id =~ ^yohaku-audit\.[[:alnum:]]{8}$ ]] || die 'Invalid audit ID.'
        job="$root/$id"
        socket="$job/state/worker.sock"
        [[ -d $job && -f $job/revision && -f $job/deadline ]] || die "Audit $id was not found."
        if [[ -s $job/report.json ]]; then
            case $1 in
                wait) cat "$job/report.json" ;;
                status) printf 'Audit %s · verified\n' "$id" ;;
                stop) printf 'Audit %s already finished.\n' "$id" ;;
            esac
            exit 0
        fi
        if [[ -s $job/exit-status ]]; then
            previous_status=$(cat "$job/exit-status")
            case $previous_status in
                1) printf 'Audit %s · failed\n' "$id" >&2 ;;
                130) printf 'Audit %s · stopped\n' "$id" >&2 ;;
                *) die "Audit $id has invalid saved status." ;;
            esac
            exit "$previous_status"
        fi
        case $1 in
            status)
                run_id=$(find_run)
                if [[ -n $run_id ]]; then
                    "$worker" --human status --socket "$socket" "$run_id"
                else
                    printf 'Audit %s · admission not yet confirmed\n' "$id"
                fi
                ;;
            wait)
                run_id=$(admit)
                wait_for_result "$run_id"
                ;;
            stop)
                run_id=$(find_run)
                if [[ -n $run_id ]]; then
                    "$worker" --human stop --socket "$socket" "$run_id"
                    wait_for_result "$run_id"
                else
                    systemctl --user stop "$id"
                    printf '%s\n' '130' > "$job/exit-status"
                fi
                ;;
        esac
        ;;
    *) usage >&2; exit 2 ;;
esac
