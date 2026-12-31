#!/usr/bin/env bats
# Sessions: what an agent was told, said, did and got back can be read while it runs and after.

COLONY="${COLONY_BIN}"

setup() {
    command -v python3 >/dev/null || skip "python3 not installed"
    command -v sqlite3 >/dev/null || skip "sqlite3 not installed"
    [ -x "$(dirname "$COLONY")/colony-events" ] || skip "colony-events not built next to colony"
    # A short path: a socket's is limited to about 100 characters.
    work="$(cd "$(mktemp -d /tmp/ses-XXXXXX)" && pwd -P)"
    mkdir -p "$work/home" "$work/project" "$work/ollama"
    echo 'read-canary' > "$work/project/reading.md"
    python3 -I "$BATS_TEST_DIRNAME/fake_ollama.py" "$work/ollama" &
    ollama_pid=$!
    for _ in $(seq 50); do [ -f "$work/ollama/port" ] && break; sleep 0.1; done
    export HOME="$work/home"
    export OLLAMA_HOST="127.0.0.1:$(cat "$work/ollama/port")"
    export COLONY_MODEL_PROVIDER=ollama COLONY_MODEL_NAME=fake COLONY_VIEW_ADDR=127.0.0.1:0
    unset ANTHROPIC_API_KEY OPENAI_API_KEY COLONY_API_KEY
    cd "$work/project"
    echo '[{"tool_calls": [{"name": "file_read", "arguments": {"path": "reading.md"}}]}, "WARN: answer-canary"]' > "$work/ollama/script"
    kept="$HOME/.colony/agents/reader/sessions/run-1.jsonl"
}

teardown() {
    local pid
    pid="$(cat "$HOME/.colony/events/router.pid" 2>/dev/null)" && kill "$pid" 2>/dev/null
    for _ in $(seq 50); do [ -n "$pid" ] && kill -0 "$pid" 2>/dev/null || break; sleep 0.1; done
    kill "$ollama_pid" 2>/dev/null || true
    cd /
    rm -rf "$work"
}

q() { sqlite3 "$HOME/.config/colony/tuple-space.db" "$1"; }

answered() {
    for _ in $(seq 300); do [ "$(q "SELECT COUNT(*) FROM events WHERE kind = 'HeartbeatAnswered'")" -ge 1 ] && return 0; sleep 0.1; done
    return 1
}

# The kinds of run 1's entries after byte $1, whether it is live, and the rest of the reply.
session() {
    python3 -I "$BATS_TEST_DIRNAME/ade_client.py" "$HOME/.colony/events/ade.sock" \
        "{\"id\": 1, \"method\": \"session\", \"params\": {\"address\": \"colony://local/agent/reader/run/1\", \"after\": ${1:-0}}}" |
        python3 -I -c 'import json, sys
r = json.load(sys.stdin)["result"]
print(" ".join(e["kind"] for e in r["entries"]), "live" if r["live"] else "ended", "private" if r["private"] else "", "log" if r["from_log"] else "")
print(r["next"])
print(json.dumps(r["entries"]))'
}

@test "a session is there while its run goes on, and whole once it ended" {
    echo 3 > "$work/ollama/delay"
    "$COLONY" -c "agent new reader --every 2s --charter 'Read.'" >/dev/null
    for _ in $(seq 100); do [ "$(grep -c '"call"' "$kept" 2>/dev/null)" = 1 ] && break; sleep 0.1; done
    run session
    [ "$(echo ${lines[0]})" = "system user call result live" ]
    [[ "${lines[2]}" == *read-canary* ]]
    next="${lines[1]}"
    answered
    "$COLONY" -c 'agent pause reader' >/dev/null
    run session "$next"
    [ "$(echo ${lines[0]})" = "text end ended" ]
    [[ "${lines[2]}" == *answer-canary* ]]
}

@test "a run from before sessions were kept is read from the log" {
    "$COLONY" -c "agent new reader --every 2s --charter 'Read.'" >/dev/null
    answered
    "$COLONY" -c 'agent pause reader' >/dev/null
    rm "$kept"
    run session
    [ "$(echo ${lines[0]})" = "call result text ended log" ]
}

@test "a private run has no session" {
    "$COLONY" -c "agent new reader --every 2s --charter 'Read.' --private" >/dev/null
    answered
    "$COLONY" -c 'agent pause reader' >/dev/null
    run session
    [ "$(echo ${lines[0]})" = "ended private" ]
    [ ! -e "$(dirname "$kept")" ]
    [ -z "$(grep -rlasF read-canary "$HOME")" ]
}
