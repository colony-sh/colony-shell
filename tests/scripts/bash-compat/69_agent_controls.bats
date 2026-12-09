#!/usr/bin/env bats
# Controls over the ADE socket: pause, resume, retire, a beat now, and messages for the next run.

COLONY="${COLONY_BIN}"

setup() {
    command -v python3 >/dev/null || skip "python3 not installed"
    command -v sqlite3 >/dev/null || skip "sqlite3 not installed"
    command -v jq >/dev/null || skip "jq not installed"
    [ -x "$(dirname "$COLONY")/colony-events" ] || skip "colony-events not built next to colony"
    # A short path: a Unix socket's path is at most 104 bytes on macOS.
    work="$(mktemp -d)"
    mkdir -p "$work/home" "$work/project" "$work/ollama"
    python3 -I "$BATS_TEST_DIRNAME/fake_ollama.py" "$work/ollama" &
    ollama_pid=$!
    for _ in $(seq 50); do [ -f "$work/ollama/port" ] && break; sleep 0.1; done
    export HOME="$work/home"
    export OLLAMA_HOST="127.0.0.1:$(cat "$work/ollama/port")"
    export COLONY_MODEL_PROVIDER=ollama
    export COLONY_MODEL_NAME=fake
    export COLONY_VIEW_ADDR=127.0.0.1:0
    unset ANTHROPIC_API_KEY OPENAI_API_KEY COLONY_API_KEY
    SOCK="$HOME/.colony/events/ade.sock"
    cd "$work/project"
}

teardown() {
    local pid
    pid="$(cat "$HOME/.colony/events/router.pid" 2>/dev/null)" && kill "$pid" 2>/dev/null
    for _ in $(seq 50); do [ -n "$pid" ] && kill -0 "$pid" 2>/dev/null || break; sleep 0.1; done
    kill "$ollama_pid" 2>/dev/null || true
    rm -rf "$work"
}

q() { sqlite3 "$HOME/.config/colony/tuple-space.db" "$1"; }

ade() { python3 -I "$BATS_TEST_DIRNAME/ade_client.py" "$SOCK" "$@"; }

start() {
    "$COLONY" -c 'on --daemon start' 2>/dev/null
    for _ in $(seq 50); do [ -S "$SOCK" ] && return 0; sleep 0.1; done
    return 1
}


state() { "$COLONY" -c 'agent list' | awk '$1 == "lead-miner" { print $2 }'; }

@test "a beat asked for over the socket fires now, and its prompt ends with the messages left for it" {
    start
    "$COLONY" -c "agent new lead-miner --every 1h --charter 'Look.'" >/dev/null
    run ade '{"id": 1, "method": "message", "params": {"agent": "lead-miner", "message": "check GitHub first"}}' \
        '{"id": 2, "method": "agents"}' \
        '{"id": 3, "method": "run", "params": {"agent": "lead-miner"}}'
    [ "$(jq -r '.result.seq' <<<"${lines[0]}")" -gt 0 ]
    [ "$(jq -r '.result[0].messages[0]' <<<"${lines[1]}")" = "check GitHub first" ]
    [ "$(jq -r '.result.seq' <<<"${lines[2]}")" -gt 0 ]
    for _ in $(seq 100); do [ "$(q "SELECT COUNT(*) FROM events WHERE kind = 'HeartbeatAnswered'")" -ge 1 ] && break; sleep 0.1; done
    [ "$(q "SELECT COUNT(*) FROM events WHERE kind = 'HeartbeatFired'")" -eq 1 ]
    grep -q 'Messages from your human' "$work/ollama/requests.jsonl"
    grep -q 'check GitHub first' "$work/ollama/requests.jsonl"
    # The beat took the message, and the next one is an interval away again.
    run ade '{"id": 4, "method": "agents"}'
    [ "$(jq -r '.result[0].messages | length' <<<"$output")" = "0" ]
    [ "$(jq -r '(.result[0].next_beat / 1000 | floor) - (now | floor) > 3000' <<<"$output")" = "true" ]
}

@test "pause, resume and retire over the socket follow the lifecycle, and the log names the ADE" {
    start
    "$COLONY" -c "agent new lead-miner --every 1h --charter 'Look.'" >/dev/null
    run ade '{"id": 1, "method": "pause", "params": {"agent": "lead-miner"}}' \
        '{"id": 2, "method": "run", "params": {"agent": "lead-miner"}}' \
        '{"id": 3, "method": "resume", "params": {"agent": "lead-miner"}}' \
        '{"id": 4, "method": "retire", "params": {"agent": "lead-miner"}}' \
        '{"id": 5, "method": "message", "params": {"agent": "lead-miner", "message": "hi"}}'
    seq="$(jq -r '.result.seq' <<<"${lines[0]}")"
    [ "$(q "SELECT actor || '|' || json_extract(data, '$.to') FROM events WHERE seq = $seq")" = "ade|paused" ]
    [ "$(jq -r '.error' <<<"${lines[1]}")" = "lead-miner is paused" ]
    [ "$(jq -r '.result.seq' <<<"${lines[2]}")" -gt "$seq" ]
    [ "$(jq -r '.result.seq' <<<"${lines[3]}")" -gt "$seq" ]
    [ "$(jq -r '.error' <<<"${lines[4]}")" = "lead-miner is retired" ]
    [ "$(state)" = "retired" ]
}

@test "agent tell and agent run do the same from the shell" {
    start
    "$COLONY" -c "agent new lead-miner --every 1h --charter 'Look.'" >/dev/null
    run "$COLONY" -c 'agent tell lead-miner skip Brave this time'
    [ "$status" -eq 0 ]
    run "$COLONY" -c 'agent run lead-miner'
    [ "$status" -eq 0 ]
    for _ in $(seq 100); do [ "$(q "SELECT COUNT(*) FROM events WHERE kind = 'HeartbeatAnswered'")" -ge 1 ] && break; sleep 0.1; done
    grep -q 'skip Brave this time' "$work/ollama/requests.jsonl"
    run "$COLONY" -c 'agent run nobody'
    [ "$status" -ne 0 ]
}
