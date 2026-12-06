#!/usr/bin/env bash
set -euo pipefail

binary=$1
cgroup_root=$2
fixture_dir=$(mktemp -d)
state_dir=$fixture_dir/state
socket=$state_dir/worker.sock
worker_pid=
control_pid=
verifier=$fixture_dir/verifier.sh
cat >"$verifier" <<'VERIFY'
#!/bin/bash
set -e
test -r "$2"
cmp -s "$1" <(printf 'yohaku fixture\n')
VERIFY
chmod 700 "$verifier"

cleanup() {
    local status=$?
    if [[ -n $worker_pid ]]; then
        kill "$worker_pid" 2>/dev/null || true
        wait "$worker_pid" 2>/dev/null || true
    fi
    if [[ -n $control_pid ]]; then
        kill "$control_pid" 2>/dev/null || true
        wait "$control_pid" 2>/dev/null || true
    fi
    if (( status != 0 )) && [[ -f $fixture_dir/worker.log ]]; then
        cat "$fixture_dir/worker.log"
    fi
    rm -rf -- "$fixture_dir"
}
trap cleanup EXIT

start_worker() {
    local reply
    local browser_args=()
    if [[ -n ${YOHAKU_TEST_BROWSER_TOOLCHAIN:-} ]]; then
        browser_args=(--browser-toolchain "$YOHAKU_TEST_BROWSER_TOOLCHAIN")
    fi
    if [[ ${YOHAKU_TEST_WEB:-0} == 1 ]]; then
        browser_args+=(--run-network)
    fi
    "$binary" serve --fixture --state-dir "$state_dir" --cgroup-root "$cgroup_root" \
        --artifact-verifier "$verifier" "${browser_args[@]}" >>"$fixture_dir/worker.log" 2>&1 &
    worker_pid=$!
    for ((i=0; i<100; i++)); do
        reply=$("$binary" status --socket "$socket" unavailable 2>&1 || true)
        if [[ $reply == *'Query returned no rows'* ]]; then
            return
        fi
        kill -0 "$worker_pid"
        sleep .05
    done
    return 1
}

json_field() {
    python3 -c 'import json, sys; print(json.load(sys.stdin)[sys.argv[1]])' "$1"
}

wait_for_phase() {
    local id=$1 phase=$2 status
    for ((i=0; i<150; i++)); do
        status=$("$binary" status --socket "$socket" "$id" | json_field phase)
        if [[ $status == "$phase" ]]; then
            return
        fi
        if [[ $status == failed || $status == needs_review ]]; then
            python3 - "$state_dir/runs.sqlite" "$id" <<'PY'
import sqlite3
import sys

with sqlite3.connect(sys.argv[1]) as connection:
    for receipt, in connection.execute("SELECT receipt FROM effects WHERE run_id=?", (sys.argv[2],)):
        print(receipt)
PY
            break
        fi
        sleep .05
    done
    "$binary" events --socket "$socket" "$id"
    return 1
}

sha=$(printf 'yohaku fixture\n' | sha256sum | cut -d' ' -f1)
deadline=$(($(date +%s%3N) + 120000))
admit() {
    local key=$1 task=$2
    shift 2
    "$binary" start --socket "$socket" --request-key "$key" --task "$task" \
        --deadline-unix-ms "$deadline" --artifact-sha256 "$sha" --max-model-calls 8 "$@"
}

start_worker
normal=$(admit basic fixture-complete | json_field id)
test "$(admit basic fixture-complete | json_field id)" = "$normal"
wait_for_phase "$normal" succeeded
"$binary" artifact --socket "$socket" "$normal" | cmp - <(printf 'yohaku fixture\n')
printf 'PASS  A new client retrieved the verified artifact from the same run.\n'
if [[ -n ${YOHAKU_TEST_RUST_CLIENT:-} ]]; then
    rust_run=$("$YOHAKU_TEST_RUST_CLIENT" "$socket" --start rust-client "$deadline" fixture-complete "$sha")
    test "$("$YOHAKU_TEST_RUST_CLIENT" "$socket" --start rust-client "$deadline" fixture-complete "$sha")" = "$rust_run"
    wait_for_phase "$rust_run" succeeded
    rust_result=$("$YOHAKU_TEST_RUST_CLIENT" "$socket" "$rust_run")
    grep -q '^Verified artifact size: 15 bytes$' <<<"$rust_result"
    printf 'The Rust preview client started, detached, and retrieved a verified result.\n'
fi
printf 'yohaku fixture\n' >"$fixture_dir/input"
imported=$(admit input fixture-input --input "$fixture_dir/input" | json_field id)
printf 'changed outside the run\n' >"$fixture_dir/input"
wait_for_phase "$imported" succeeded
"$binary" artifact --socket "$socket" "$imported" | cmp - <(printf 'yohaku fixture\n')
follow_up=$(admit follow-up fixture-input --from-run "$normal" | json_field id)
test "$follow_up" != "$normal"
test "$(admit follow-up fixture-input --from-run "$normal" | json_field id)" = "$follow_up"
wait_for_phase "$follow_up" succeeded
"$binary" artifact --socket "$socket" "$follow_up" | cmp - <(printf 'yohaku fixture\n')
if admit conflicting-input fixture-input --from-run "$normal" --input "$fixture_dir/input" > /dev/null 2>&1; then
    exit 1
fi
independent=$("$binary" start --socket "$socket" --request-key verification --task fixture-complete \
    --deadline-unix-ms "$deadline" --max-model-calls 8 | json_field id)
wait_for_phase "$independent" succeeded
"$binary" artifact --socket "$socket" "$independent" | cmp - <(printf 'yohaku fixture\n')

if [[ -n ${YOHAKU_TEST_BROWSER_TOOLCHAIN:-} ]]; then
    browser=$(admit browser fixture-browser | json_field id)
    wait_for_phase "$browser" succeeded
    "$binary" artifact --socket "$socket" "$browser" | cmp - <(printf 'yohaku fixture\n')
    printf 'Run-owned Chromium fixture produced the verified artifact.\n'
fi

if [[ ${YOHAKU_TEST_WEB:-0} == 1 ]]; then
    network=$(admit network fixture-browser-web --network | json_field id)
    wait_for_phase "$network" succeeded
    "$binary" artifact --socket "$socket" "$network" | cmp - <(printf 'yohaku fixture\n')
    printf 'Run-owned Chromium reached a public page through its isolated network.\n'
fi

recover=$(admit crash fixture-restart | json_field id)
for ((i=0; i<100; i++)); do
    [[ ! -f $state_dir/fixture-checkpoint ]] || break
    sleep .05
done
test -f "$state_dir/fixture-checkpoint"
worker_exit=0
{
    kill -KILL "$worker_pid"
    wait "$worker_pid" || worker_exit=$?
} 2>>"$fixture_dir/worker.log"
test "$worker_exit" -eq 137
worker_pid=
start_worker
wait_for_phase "$recover" succeeded
test "$("$binary" status --socket "$socket" "$recover" | json_field attempt_id)" != "$recover"
"$binary" artifact --socket "$socket" "$recover" | cmp - <(printf 'yohaku fixture\n')
"$binary" events --socket "$socket" "$recover" | python3 -c \
    'import json, sys; events=json.load(sys.stdin); assert sum(e["kind"]=="effect_intent" for e in events)==1; assert sum(e["kind"]=="resumed" for e in events)==1'
printf 'PASS  Restart resumed the original run with one recorded effect.\n'

sleep 120 &
control_pid=$!
stopping=$(admit stop fixture-stop | json_field id)
scope=$cgroup_root/yohaku-$stopping
for ((i=0; i<100; i++)); do
    if [[ -f $scope/cgroup.events ]] && grep -qx 'populated 1' "$scope/cgroup.events"; then
        break
    fi
    sleep .05
done
grep -qx 'populated 1' "$scope/cgroup.events"
set +e
waited=$("$binary" wait --socket "$socket" --timeout-s 1 "$stopping")
exit_code=$?
set -e
test "$exit_code" = 124
test "$(json_field wait <<<"$waited")" = timed_out
grep -qx 'populated 1' "$scope/cgroup.events"
"$binary" continue --socket "$socket" --command-id fixture-continue "$stopping" >/dev/null
"$binary" continue --socket "$socket" --command-id fixture-continue "$stopping" >/dev/null
"$binary" events --socket "$socket" "$stopping" | python3 -c \
    'import json, sys; assert sum(e["kind"]=="continue_acknowledged" for e in json.load(sys.stdin))==1'
"$binary" stop --socket "$socket" "$stopping" >/dev/null
wait_for_phase "$stopping" stopped
set +e
stopped=$("$binary" --human wait --socket "$socket" --timeout-s 1 "$stopping")
exit_code=$?
set -e
test "$exit_code" = 130
test "$stopped" = "Run $stopping is stopped."
if unverified=$(admit stopped-source fixture-input --from-run "$stopping" 2>&1); then
    exit 1
fi
grep -q 'The run has no verified artifact' <<<"$unverified"
printf 'PASS  A follow-up imported only verified bytes and reused its run ID on retry.\n'
if "$binary" continue --socket "$socket" --command-id stale-continue "$stopping" >/dev/null 2>&1; then
    exit 1
fi
test ! -d "$scope"
kill -0 "$control_pid"
printf 'PASS  Stop removed the run scope and left the unrelated process running.\n'
