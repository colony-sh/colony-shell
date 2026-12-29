#!/usr/bin/env bats
# Projects over the ADE socket: they are kept in the log, and an agent is told the goals and
# directions of its own project from its next run on, and of no other.

COLONY="${COLONY_BIN}"

setup() {
    command -v python3 >/dev/null || skip "python3 not installed"
    command -v sqlite3 >/dev/null || skip "sqlite3 not installed"
    [ -x "$(dirname "$COLONY")/colony-events" ] || skip "colony-events not built next to colony"
    # A short path: a Unix socket's path is at most 104 bytes on macOS.
    work="$(mktemp -d /tmp/colony-XXXXXX)"
    work="$(cd "$work" && pwd -P)"
    mkdir -p "$work/h" "$work/repo" "$work/ollama"
    python3 -I "$BATS_TEST_DIRNAME/fake_ollama.py" "$work/ollama" &
    ollama_pid=$!
    for _ in $(seq 50); do [ -f "$work/ollama/port" ] && break; sleep 0.1; done
    export HOME="$work/h"
    export OLLAMA_HOST="127.0.0.1:$(cat "$work/ollama/port")"
    export COLONY_MODEL_PROVIDER=ollama
    export COLONY_MODEL_NAME=fake
    export COLONY_VIEW_ADDR=127.0.0.1:0
    unset ANTHROPIC_API_KEY OPENAI_API_KEY COLONY_API_KEY
    SOCK="$HOME/.colony/events/ade.sock"
    cd "$work/repo"
    git init -q -b main
    git -c user.name=t -c user.email=t@example.com commit -q --allow-empty -m one
}

teardown() {
    stop
    kill "$ollama_pid" 2>/dev/null || true
    rm -rf "$work"
}

stop() {
    local pid
    pid="$(cat "$HOME/.colony/events/router.pid" 2>/dev/null)" || return 0
    kill "$pid" 2>/dev/null || return 0
    for _ in $(seq 50); do kill -0 "$pid" 2>/dev/null || return 0; sleep 0.1; done
}

start() {
    "$COLONY" -c 'on --daemon start' 2>/dev/null
    for _ in $(seq 50); do ade projects > /dev/null 2>&1 && return 0; sleep 0.1; done
    return 1
}

# Call method $1 with the params $2.
ade() { python3 -I "$BATS_TEST_DIRNAME/ade_client.py" "$SOCK" "{\"id\": 1, \"method\": \"$1\", \"params\": ${2:-null}}"; }

# Run agent $1 now and wait until its prompt was sent. Leaves that request in $work/last.
beat() {
    local before
    before="$(cat "$work/ollama/requests.jsonl" 2>/dev/null | wc -l)"
    for _ in $(seq 50); do ade run "{\"agent\": \"$1\"}" | grep -q result && break; sleep 0.1; done
    for _ in $(seq 100); do
        [ "$(cat "$work/ollama/requests.jsonl" 2>/dev/null | wc -l)" -gt "$before" ] && break
        sleep 0.1
    done
    tail -1 "$work/ollama/requests.jsonl" > "$work/last"
}

# Fail if the last prompt says $1. A plain "! grep" fails no test.
not_told() { if grep -i "$1" "$work/last"; then return 1; fi; }

@test "a project is kept, and its agents are told its goals and directions" {
    "$COLONY" -c 'agent new digger --every 1d --charter "Dig."'
    "$COLONY" -c 'agent new other --every 1d --charter "Rest."'
    start
    beat digger
    grep -q 'Dig\.' "$work/last"
    not_told "project's goals\|Standing directions"

    run ade save_project "{\"name\": \"Site\", \"goals\": \"Three clients\", \"repos\": [\"$work/repo\"], \"agents\": [\"digger\"]}"
    id="$(python3 -I -c 'import json, sys; print(json.loads(sys.argv[1])["result"]["id"])' "$output")"
    ade direct "{\"text\": \"Only warm leads\", \"project\": $id}" | grep -q seq
    run ade save_project '{"name": "site"}'
    [[ "$output" == *"already a project named Site"* ]]
    run ade direct '{"text": "x", "project": 9999}'
    [[ "$output" == *"no project 9999"* ]]

    beat digger
    grep -q 'You work on Site.*Three clients.*Only warm leads' "$work/last"
    beat other
    grep -q 'Rest\.' "$work/last"
    not_told 'Three clients\|Only warm leads'

    # It outlives the daemon.
    stop
    start
    run ade projects
    [[ "$output" == *"\"agents\":[\"digger\"]"*"\"name\":\"Site\""*"\"repo\":\"$work/repo\",\"watched\":false"* ]]

    ade remove_project "{\"id\": $id}" | grep -q seq
    run ade chat
    [[ "$output" == *'"directions":[]'* ]]
    beat digger
    not_told 'Three clients\|Only warm leads'
}
