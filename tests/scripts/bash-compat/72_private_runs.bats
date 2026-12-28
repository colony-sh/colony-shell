#!/usr/bin/env bats
# Private runs: what a run reads and answers reaches the model and one file, and nothing else.

COLONY="${COLONY_BIN}"
IMAGE=localhost/colony-run:latest

setup() {
    command -v python3 >/dev/null || skip "python3 not installed"
    command -v sqlite3 >/dev/null || skip "sqlite3 not installed"
    [ -x "$(dirname "$COLONY")/colony-events" ] || skip "colony-events not built next to colony"
    # In target/, which podman's VM can see.
    work="$(mktemp -d "$BATS_TEST_DIRNAME/../../../target/bats-XXXXXX")"
    work="$(cd "$work" && pwd -P)"
    mkdir -p "$work/home" "$work/project" "$work/ollama"
    printf '#!/bin/sh\nHOME=%q exec %q "$@"\n' "$HOME" "$(command -v podman)" > "$work/podman"
    chmod +x "$work/podman"
    export COLONY_PODMAN="$work/podman"
    echo 'read-canary' > "$work/project/reading.md"
    chmod 600 "$work/project/reading.md"
    python3 -I "$BATS_TEST_DIRNAME/fake_ollama.py" "$work/ollama" &
    ollama_pid=$!
    for _ in $(seq 50); do [ -f "$work/ollama/port" ] && break; sleep 0.1; done
    export HOME="$work/home"
    export OLLAMA_HOST="127.0.0.1:$(cat "$work/ollama/port")"
    export COLONY_MODEL_PROVIDER=ollama COLONY_MODEL_NAME=fake COLONY_VIEW_ADDR=127.0.0.1:0
    unset ANTHROPIC_API_KEY OPENAI_API_KEY COLONY_API_KEY
    cd "$work/project"
}

teardown() {
    local pid
    pid="$(cat "$HOME/.colony/events/router.pid" 2>/dev/null)" && kill "$pid" 2>/dev/null
    for _ in $(seq 50); do [ -n "$pid" ] && kill -0 "$pid" 2>/dev/null || break; sleep 0.1; done
    kill "$ollama_pid" 2>/dev/null || true
    command -v podman >/dev/null && podman rm -f -t 0 colony-private-test-1 colony-private-test-1-proxy >/dev/null 2>&1
    rm -rf "$work"
}

q() { sqlite3 "$HOME/.config/colony/tuple-space.db" "$1"; }

# One beat that reads reading.md with tool $1 (arguments $2) and answers with a canary.
one_beat() {
    python3 -I -c 'import json, sys; print(json.dumps([{"tool_calls": [{"name": sys.argv[1], "arguments": json.loads(sys.argv[2])}]}, "WARN: answer-canary\nASK: answer-canary?"]))' "$1" "$2" > "$work/ollama/script"
    shift 2
    "$COLONY" -c "agent new private-test --every 2s --charter 'Guess.' $*" >/dev/null
    for _ in $(seq 300); do [ "$(q "SELECT COUNT(*) FROM events WHERE kind = 'HeartbeatAnswered'")" -ge 1 ] && break; sleep 0.1; done
    "$COLONY" -c 'agent pause private-test' >/dev/null
}

# Every file under HOME that holds $1.
holders() { grep -rlaF -- "$1" "$HOME" | sort; }

@test "a private run's reading and answer are in no file but its own" {
    one_beat file_read '{"path": "reading.md"}' --private
    grep -q read-canary "$work/ollama/requests.jsonl"
    [ -z "$(holders read-canary)" ]
    file="$HOME/.colony/agents/private-test/private/run-1.txt"
    [ "$(holders answer-canary)" = "$file" ]
    hash="$(shasum -a 256 "$file" | cut -d' ' -f1)"
    [[ "$(q "SELECT data FROM events WHERE subject LIKE '%/run/1/output/1'")" == *"$hash"* ]]
    # It cannot park on a question the log does not show.
    [ "$(q "SELECT json_extract(data, '$.to') FROM events WHERE kind = 'AgentStateChanged' AND json_extract(data, '$.from') = 'running' LIMIT 1")" = sleeping ]
}

@test "without --private the same run is in the log" {
    one_beat file_read '{"path": "reading.md"}'
    [ "$(q "SELECT COUNT(*) FROM events WHERE data LIKE '%read-canary%'")" -ge 1 ]
}

@test "a private run in a container leaves no diff and names no host it tried" {
    command -v podman >/dev/null || skip "podman not installed"
    "$COLONY_PODMAN" image exists "$IMAGE" 2>/dev/null || skip "$IMAGE not built (scripts/build-run-image.sh)"
    one_beat shell '{"command": "cat reading.md | tee copy.md; curl -sm 5 http://host-canary.test"}' --private --image run
    grep -q read-canary "$work/ollama/requests.jsonl"
    [ -z "$(holders read-canary)" ]
    [ "$(q "SELECT COUNT(*) FROM events WHERE kind = 'DiffRecorded'")" -eq 0 ]
    [ "$(q "SELECT json_extract(data, '$.host') FROM events WHERE kind = 'NetworkBlocked'")" = "(private)" ]
    [ -z "$(holders host-canary)" ]
}
