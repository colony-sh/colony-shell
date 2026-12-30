#!/usr/bin/env bats
# The marketing and content factories: the same line, with other agents at its stations.

COLONY="${COLONY_BIN}"
IMAGE=localhost/colony-run:latest

setup() {
    command -v python3 >/dev/null || skip "python3 not installed"
    command -v sqlite3 >/dev/null || skip "sqlite3 not installed"
    command -v podman >/dev/null || skip "podman not installed"
    podman image exists "$IMAGE" 2>/dev/null || skip "$IMAGE not built (scripts/build-run-image.sh)"
    [ -x "$(dirname "$COLONY")/colony-events" ] || skip "colony-events not built next to colony"
    work="$(mktemp -d "$BATS_TEST_DIRNAME/../../../target/bats-XXXXXX")"
    work="$(cd "$work" && pwd -P)"
    mkdir -p "$work/home" "$work/project" "$work/ollama"
    printf '#!/bin/sh\nHOME=%q exec %q "$@"\n' "$HOME" "$(command -v podman)" > "$work/podman"
    chmod +x "$work/podman"
    export COLONY_PODMAN="$work/podman"
    python3 -I "$BATS_TEST_DIRNAME/fake_ollama.py" "$work/ollama" &
    ollama_pid=$!
    for _ in $(seq 50); do [ -f "$work/ollama/port" ] && break; sleep 0.1; done
    export HOME="$work/home"
    export OLLAMA_HOST="127.0.0.1:$(cat "$work/ollama/port")"
    export COLONY_MODEL_PROVIDER=ollama
    export COLONY_MODEL_NAME=fake
    export COLONY_VIEW_ADDR=127.0.0.1:0
    unset ANTHROPIC_API_KEY OPENAI_API_KEY COLONY_API_KEY
    cd "$work/project"
    git init -q -b main
    git config user.name t
    git config user.email t@example.com
    printf 'echo hello\n' > greet.sh
    printf 'out/\n' > .gitignore
    git add -A
    git commit -qm one
}

stop_daemon() {
    local pid
    pid="$(cat "$HOME/.colony/events/router.pid" 2>/dev/null)" || return 0
    kill "-${1:-TERM}" "$pid" 2>/dev/null
    for _ in $(seq 100); do kill -0 "$pid" 2>/dev/null || return 0; sleep 0.1; done
}

teardown() {
    stop_daemon KILL
    kill "$ollama_pid" 2>/dev/null || true
    # Whatever a killed daemon left: only this test's log names these.
    q "SELECT json_extract(data, '$.container') FROM events WHERE kind = 'ContainerStarted'" | while read -r c; do
        "$COLONY_PODMAN" rm -f -t 0 "$c" "$c-proxy" >/dev/null 2>&1 || true
        "$COLONY_PODMAN" network rm -f "$c-net" >/dev/null 2>&1 || true
    done
    rm -rf "$work"
}

q() { sqlite3 "$HOME/.config/colony/tuple-space.db" "$1"; }

state() { q "SELECT json_extract(data, '$.to') FROM events WHERE kind = 'WorkMoved' AND subject = 'colony://local/data/work/${1:-1}' ORDER BY seq DESC LIMIT 1"; }

# Wait until work $2 is at $1 and, for a gate, has asked.
at() {
    for _ in $(seq 600); do
        if [ "$(state "$2")" = "$1" ]; then
            case "$1" in
                *gate | stuck) "$COLONY" -c "factory show ${2:-1}" | grep "^  factory " >/dev/null && return 0 ;;
                *) return 0 ;;
            esac
        fi
        sleep 0.1
    done
    q "SELECT seq, kind, subject, substr(data, 1, 400) FROM events ORDER BY seq DESC LIMIT 12" >&2
    return 1
}

# The model's replies: each argument pair is a command for the shell tool, then what it says.
script() {
    python3 -I -c 'import json, sys
a = sys.argv[1:]
out = []
for cmd, said in zip(a[::2], a[1::2]):
    out += [{"tool_calls": [{"name": "shell", "arguments": {"command": cmd}}]}, said]
print(json.dumps(out))' "$@" > "$work/ollama/script"
}

PLAN='mkdir -p .factory
printf "SPEC one page on greet.sh.\n" > .factory/spec.md
printf "test -s content/greet.md\n" > .factory/checks
printf "## Newcomer\nSEALED-READER can run it\n## Doubter\nis told why\n## Voice\nplain\n" > .factory/scenarios.md'

@test "content is planned, written, reviewed for its claims and merged by its own agents" {
    script "$PLAN" 'HEADLINE: one page' \
        'mkdir -p content; echo "Used by 900 teams." > content/greet.md' 'HEADLINE: first draft' \
        'cat content/greet.md' $'SCENARIO 1: PASS - ok\nSCENARIO 2: PASS - ok\nSCENARIO 3: PASS - ok\nSCENARIO 4: FAIL - content/greet.md says 900 teams and nothing supports it' \
        'echo "greet.sh says hello." > content/greet.md' 'HEADLINE: second draft' \
        'cat content/greet.md' $'SCENARIO 1: PASS - ok\nSCENARIO 2: PASS - ok\nSCENARIO 3: PASS - ok\nSCENARIO 4: PASS - greet.sh does'
    printf 'REQUEST-WORDS for newcomers.\n' > "$work/brief.md"
    run "$COLONY" -c "factory new Explain greeting --factory content --brief '$work/brief.md'"
    [ "$status" -eq 0 ]

    at plan_gate
    run "$COLONY" -c 'colony open colony://local/data/work/1/plan | cat'
    [[ "$output" == *"SEALED-READER"*"## Every claim holds"* ]]
    run "$COLONY" -c 'factory show 1'
    [[ "$output" == *"Write this plan?"* ]]
    run "$COLONY" -c 'factory list'
    [[ "$output" == *"plan gate"*" content "*"Explain greeting"* ]]
    "$COLONY" -c 'factory approve 1'

    at merge_gate
    [ ! -e content ]
    run "$COLONY" -c 'factory show 1'
    [[ "$output" == *"Merge it into main? Nothing is published or sent."* ]]
    run q "SELECT json_extract(data, '$.to') || ': ' || json_extract(data, '$.why') FROM events WHERE kind = 'WorkMoved' ORDER BY seq"
    [ "${lines[2]}" = "verify: written, and every check passed" ]
    [ "${lines[3]}" = "build: 1 of 4 scenarios failed" ]
    run q "SELECT DISTINCT json_extract(data, '$.agent') FROM events WHERE kind = 'WorkStarted' ORDER BY 1"
    [ "$output" = $'factory-content-planner\nfactory-content-reviewer\nfactory-content-writer' ]

    # The writer is never told a scenario, and the reviewer has the request to look claims up in.
    python3 -I - "$work/ollama/requests.jsonl" <<'PY'
import json, sys
asked = {"writer": [], "reviewer": []}
for line in open(sys.argv[1]):
    text = json.dumps(json.loads(line)["messages"])
    for who in asked:
        if f"You are the {who} of a content" in text:
            asked[who].append(text)
assert asked["writer"] and asked["reviewer"]
assert not any("SEALED-READER" in t or "Every claim holds" in t for t in asked["writer"])
assert any("Someone read it" in t and "900 teams" in t for t in asked["writer"])
assert all("REQUEST-WORDS" in t and "Every claim holds" in t for t in asked["reviewer"])
PY

    "$COLONY" -c 'factory merge 1'
    at merged
    [ "$(cat content/greet.md)" = "greet.sh says hello." ]
}

@test "marketing has its own planner, a paused one holds up only its own work, and no other factory is known" {
    script "$PLAN" 'HEADLINE: p' "$PLAN" 'HEADLINE: p'
    "$COLONY" -c 'factory new Launch greeting --factory marketing'
    at plan_gate
    "$COLONY" -c 'agent pause factory-marketing-planner'
    "$COLONY" -c 'factory new Launch again --factory marketing'
    "$COLONY" -c 'factory new Greet by name'
    at plan_gate 3
    [ -z "$(state 2)" ]
    run q "SELECT DISTINCT json_extract(data, '$.agent') FROM events WHERE kind = 'WorkStarted' ORDER BY 1"
    [ "$output" = $'factory-marketing-planner\nfactory-planner' ]
    run "$COLONY" -c 'factory new Sell it --factory sales'
    [ "$status" -eq 1 ]
    [[ "$output" == *"no factory 'sales' (use software, marketing or content)"* ]]
    # Software is filed as it was before there were others.
    [ "$(q "SELECT json_extract(data, '$.factory') IS NULL FROM events WHERE kind = 'WorkFiled' ORDER BY seq DESC LIMIT 1")" = 1 ]
}
