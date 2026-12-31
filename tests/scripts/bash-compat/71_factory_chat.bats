#!/usr/bin/env bats
# The factory's coordinator, over the ADE socket: it answers from the factory's state, stages
# work on its own, and does the rest only on a yes.

COLONY="${COLONY_BIN}"
IMAGE=localhost/colony-run:latest

setup() {
    command -v python3 >/dev/null || skip "python3 not installed"
    command -v sqlite3 >/dev/null || skip "sqlite3 not installed"
    command -v podman >/dev/null || skip "podman not installed"
    podman image exists "$IMAGE" 2>/dev/null || skip "$IMAGE not built (scripts/build-run-image.sh)"
    [ -x "$(dirname "$COLONY")/colony-events" ] || skip "colony-events not built next to colony"
    # A short path: a Unix socket's path is at most 104 bytes on macOS.
    work="$(mktemp -d /tmp/colony-XXXXXX)"
    work="$(cd "$work" && pwd -P)"
    mkdir -p "$work/h" "$work/project" "$work/ollama"
    printf '#!/bin/sh\nHOME=%q exec %q "$@"\n' "$HOME" "$(command -v podman)" > "$work/podman"
    chmod +x "$work/podman"
    export COLONY_PODMAN="$work/podman"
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
    cd "$work/project"
    git init -q -b main
    git config user.name t
    git config user.email t@example.com
    echo one > a.txt
    git add -A
    git commit -qm one
}

teardown() {
    local pid
    pid="$(cat "$HOME/.colony/events/router.pid" 2>/dev/null)" && kill -KILL "$pid" 2>/dev/null
    kill "$ollama_pid" 2>/dev/null || true
    q "SELECT json_extract(data, '$.container') FROM events WHERE kind = 'ContainerStarted'" | while read -r c; do
        "$COLONY_PODMAN" rm -f -t 0 "$c" "$c-proxy" >/dev/null 2>&1 || true
        "$COLONY_PODMAN" network rm -f "$c-net" >/dev/null 2>&1 || true
    done
    rm -rf "$work"
}

q() { sqlite3 "$HOME/.config/colony/tuple-space.db" "$1"; }

ade() { python3 -I "$BATS_TEST_DIRNAME/ade_client.py" "$SOCK" "$@"; }

# Say $1, wait for the answer, and leave the chat in $work/chat.json.
ask() {
    ade "$(python3 -I -c 'import json, sys; print(json.dumps({"id": 1, "method": "say", "params": {"text": sys.argv[1]}}))' "$1")" > /dev/null
    for _ in $(seq 300); do
        ade '{"id": 1, "method": "chat"}' > "$work/chat.json"
        grep -q '"thinking":false' "$work/chat.json" && return 0
        sleep 0.1
    done
    cat "$work/chat.json" >&2
    return 1
}

# Print a Python expression over the chat, `c`, and its last message, `m`.
chat() { python3 -I -c 'import json, sys; c = json.load(open(sys.argv[1]))["result"]; m = c["messages"][-1]; print(eval(sys.argv[2]))' "$work/chat.json" "$1"; }

@test "it reads the state, stages what you ask for, and acts only on a yes" {
    python3 -I - "$work/ollama/script" <<'PY'
import json, sys
# Work 1 is planned while the chat goes on: its planner writes nothing until it is stuck.
look = """python3 - <<'E'
import json, os, sqlite3
s = json.load(open("state.json"))
n = sqlite3.connect("facts.db").execute("SELECT COUNT(*) FROM work").fetchone()[0]
os.makedirs(".factory", exist_ok=True)
json.dump({"say": f"{n} piece: {s['work'][0]['title']} is {s['work'][0]['state']}",
  "stage": [{"title": "Add a flag", "brief": "--json", "repo": s["repositories"][0], "start": True}],
  "do": [{"do": "direct", "text": "Only bugs"}, {"do": "merge", "work": 1}],
  "show": [1],
  "dashboard": {"name": "Now", "span": "All time", "blocks": [
    {"title": "Work", "kind": "number", "sql": "SELECT COUNT(*) FROM work"}]}}, open(".factory/reply.json", "w"))
E"""
json.dump(["nothing"] * 4 + [{"tool_calls": [{"name": "shell", "arguments": {"command": look}}]}, "done"], open(sys.argv[1], "w"))
PY
    "$COLONY" -c 'factory new First'
    for _ in $(seq 600); do [ "$(q "SELECT COUNT(*) FROM events WHERE kind = 'ReportPosted' AND subject = 'colony://local/data/work/1'")" = 1 ] && break; sleep 0.1; done
    ask 'How is it going? Also add a flag.'
    [ "$(chat 'm["text"]')" = "1 piece: First is stuck" ]
    [ "$(chat 'm["staged"], m["show"], m["yes"]')" = "([2], [1], None)" ]
    [ "$(chat '[a["text"] for a in m["actions"]]')" = "['Start #2 Add a flag', 'Standing direction: Only bugs']" ]
    [[ "$(chat 'm["notes"]')" == *"no such action"*merge* ]]
    grep -q 'How is it going' "$work/ollama/requests.jsonl"
    # Nothing but the staging has happened.
    [ "$(q "SELECT COUNT(*) FROM events WHERE kind IN ('AskAnswered', 'DirectionKept')")" = 0 ]
    for _ in $(seq 100); do [ "$(q "SELECT COUNT(*) FROM events WHERE kind = 'ReportPosted' AND subject = 'colony://local/data/work/2'")" = 1 ] && break; sleep 0.1; done

    # The repository joins a project, whose goals the planner of work 2 is told.
    run ade "{\"id\": 1, \"method\": \"save_project\", \"params\": {\"name\": \"Tools\", \"goals\": \"Small and fast\", \"repos\": [\"$work/project\"]}}"
    [[ "$output" == *'"result":{"id":'* ]]
    id="$(chat 'm["id"]')"
    run ade "{\"id\": 1, \"method\": \"decide\", \"params\": {\"message\": $id, \"yes\": true}}"
    [[ "$output" == *"Done: Start #2 Add a flag"*"Done: Standing direction: Only bugs"* ]]
    [ "$(q "SELECT actor || ' ' || subject FROM events WHERE kind = 'AskAnswered'")" = "ade colony://local/data/work/2/ask/1" ]
    run ade "{\"id\": 1, \"method\": \"decide\", \"params\": {\"message\": $id, \"yes\": true}}"
    [[ "$output" == *"already answered"* ]]
    # The planner of the work it started is told the direction.
    for _ in $(seq 300); do grep -q 'Standing directions from the person.*Only bugs' "$work/ollama/requests.jsonl" && break; sleep 0.1; done
    grep -q 'Standing directions from the person.*Only bugs' "$work/ollama/requests.jsonl"
    grep -q 'part of Tools.*Small and fast.*Standing directions from the person.*Only bugs' "$work/ollama/requests.jsonl"

    ade "{\"id\": 1, \"method\": \"keep_dashboard\", \"params\": {\"message\": $id}}" > /dev/null
    ade '{"id": 1, "method": "chat"}' > "$work/chat.json"
    [ "$(chat '[d["name"] for d in c["dashboards"]], [d["text"] for d in c["directions"]]')" = "(['Now'], ['Only bugs'])" ]
    run ade '{"id": 1, "method": "query", "params": {"queries": ["SELECT COUNT(*) FROM work", "DROP TABLE work"], "repo": "project"}}'
    [[ "$output" == *'"rows":[[2]]'* && "$output" == *'"error"'* ]]
}

@test "a run that fails says so, and one the daemon died in is answered by the next" {
    "$COLONY" -c 'on --daemon start' 2>/dev/null
    for _ in $(seq 50); do [ -S "$SOCK" ] && break; sleep 0.1; done
    echo '["Plain words, no file"]' > "$work/ollama/script"
    ask 'hi'
    [ "$(chat 'm["text"], m["you"]')" = "('Plain words, no file', False)" ]

    echo '[{"tool_calls": [{"name": "shell", "arguments": {"command": "mkdir .factory; echo nope > .factory/reply.json"}}]}, "x"]' > "$work/ollama/script"
    rm "$work/ollama/served"
    ask 'again'
    [[ "$(chat 'm["text"]')" == "I could not answer: the coordinator's reply is not usable"* ]]

    echo 30 > "$work/ollama/delay"
    ade '{"id": 1, "method": "say", "params": {"text": "slow"}}' > /dev/null
    for _ in $(seq 100); do grep -q '"slow\|slow\\n' "$work/ollama/requests.jsonl" && break; sleep 0.1; done
    pid="$(cat "$HOME/.colony/events/router.pid")"
    kill -KILL "$pid"
    # A killed process can linger until init reaps it, and until then it counts as running.
    for _ in $(seq 100); do kill -0 "$pid" 2>/dev/null || break; sleep 0.1; done
    echo 0 > "$work/ollama/delay"
    echo '["Back again"]' > "$work/ollama/script"
    rm -f "$work/ollama/served"
    "$COLONY" -c 'on --daemon start' >/dev/null 2>&1
    for _ in $(seq 300); do
        ade '{"id": 1, "method": "chat"}' > "$work/chat.json" 2>/dev/null || true
        grep -q '"thinking":false' "$work/chat.json" && break
        sleep 0.1
    done
    [ "$(chat 'm["text"]')" = "Back again" ]
}
