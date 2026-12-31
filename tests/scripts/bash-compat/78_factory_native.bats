#!/usr/bin/env bats
# The factory line on this Mac instead of in containers. macOS only: its sandbox is.

COLONY="${COLONY_BIN}"

setup() {
    [ "$(uname)" = Darwin ] || skip "runs without a container need macOS"
    command -v python3 >/dev/null || skip "python3 not installed"
    [ -x "$(dirname "$COLONY")/colony-events" ] || skip "colony-events not built next to colony"
    work="$(mktemp -d "$BATS_TEST_DIRNAME/../../../target/bats-XXXXXX")"
    work="$(cd "$work" && pwd -P)"
    mkdir -p "$work/home/.newtool/bin" "$work/project" "$work/ollama"
    python3 -I "$BATS_TEST_DIRNAME/fake_ollama.py" "$work/ollama" &
    ollama_pid=$!
    for _ in $(seq 50); do [ -f "$work/ollama/port" ] && break; sleep 0.1; done
    export HOME="$work/home"
    export OLLAMA_HOST="127.0.0.1:$(cat "$work/ollama/port")"
    export COLONY_MODEL_PROVIDER=ollama
    export COLONY_MODEL_NAME=fake
    export COLONY_VIEW_ADDR=127.0.0.1:0
    # No container can start.
    export COLONY_PODMAN=/usr/bin/false
    export MY_API_KEY=daemon-secret
    unset ANTHROPIC_API_KEY OPENAI_API_KEY COLONY_API_KEY
    # A tool only the login shell knows of, as one installed after the daemon was.
    printf '#!/bin/sh\necho "newtool says $1"\n' > "$HOME/.newtool/bin/newtool"
    chmod +x "$HOME/.newtool/bin/newtool"
    echo 'echo a banner; export PATH="$HOME/.newtool/bin:$PATH"' > "$HOME/.bash_profile"
    cp "$HOME/.bash_profile" "$HOME/.zshrc"
    echo private > "$HOME/diary"
    cd "$work/project"
    git init -q -b main
    git config user.name t
    git config user.email t@example.com
    echo 'echo hello' > greet.sh
    git add -A
    git commit -qm one
}

teardown() {
    [ -n "$work" ] || return 0
    local pid
    pid="$(cat "$HOME/.colony/events/router.pid" 2>/dev/null)" && kill -KILL "$pid" 2>/dev/null
    kill "$ollama_pid" 2>/dev/null || true
    cd /
    rm -rf "$work"
}

q() { sqlite3 "$HOME/.config/colony/tuple-space.db" "$1"; }

at() {
    for _ in $(seq 600); do
        if [ "$(q "SELECT json_extract(data, '$.to') FROM events WHERE kind = 'WorkMoved' ORDER BY seq DESC LIMIT 1")" = "$1" ]; then
            case "$1" in
                *gate | stuck) "$COLONY" -c "factory show 1" | grep "^  factory " >/dev/null && return 0 ;;
                *) return 0 ;;
            esac
        fi
        sleep 0.1
    done
    q "SELECT seq, kind, subject, substr(data, 1, 400) FROM events ORDER BY seq DESC LIMIT 12" >&2
    return 1
}

script() {
    python3 -I -c 'import json, sys
a = sys.argv[1:]
out = []
for cmd, said in zip(a[::2], a[1::2]):
    out += [{"tool_calls": [{"name": "shell", "arguments": {"command": cmd}}]}, said]
print(json.dumps(out))' "$@" > "$work/ollama/script"
}

@test "work reaches main without a container, with a tool installed after the daemon" {
    script 'mkdir -p .factory
printf "Greet with newtool.\n" > .factory/spec.md
printf "sh greet.sh Ann | grep \"newtool says Ann\"\ntest -d \$COLONY_WORK\n" > .factory/checks
printf "## One\na\n## Two\nb\n## Three\nc\n" > .factory/scenarios.md
newtool planned' 'HEADLINE: p' \
        'echo "newtool \$1" > greet.sh
cat '"$HOME"'/diary; echo x > '"$work"'/project/leak; echo x > '"$HOME"'/leak
echo "key=[$MY_API_KEY]"; curl -sS -m 5 https://example.com
nohup sleep 301 > /dev/null 2>&1 &' 'HEADLINE: b' \
        'sh greet.sh Bob' $'SCENARIO 1: PASS - x\nSCENARIO 2: PASS - x\nSCENARIO 3: PASS - x'
    run "$COLONY" -c 'factory native'
    [ "$output" = "The factory runs in containers." ]
    run "$COLONY" -c 'factory native on'
    [ "$status" -eq 0 ]
    "$COLONY" -c 'factory new Greet with newtool'
    at plan_gate
    "$COLONY" -c 'factory approve 1'
    at merge_gate
    "$COLONY" -c 'factory merge 1'
    at merged
    [ "$(cat greet.sh)" = 'newtool $1' ]

    # What the model was told and saw.
    grep -q 'newtool says planned' "$work/ollama/requests.jsonl"
    grep -q 'There is no container' "$work/ollama/requests.jsonl"
    grep -q 'newtool says Bob' "$work/ollama/requests.jsonl"
    grep -q 'key=\[\]' "$work/ollama/requests.jsonl"
    ! grep -q 'private' <(python3 -I -c 'import json,sys
for l in open(sys.argv[1]):
    for m in json.loads(l)["messages"]:
        if m["role"] == "tool": print(m["content"])' "$work/ollama/requests.jsonl")
    [ ! -e leak ] && [ ! -e "$HOME/leak" ]
    # The host it was not granted is in the log, as with a container.
    [ "$(q "SELECT json_extract(data, '$.host') FROM events WHERE kind = 'NetworkBlocked'")" = example.com ]
    [ "$(q "SELECT DISTINCT json_extract(data, '$.image') FROM events WHERE kind = 'ContainerStarted'")" = native ]
    # Nothing is left.
    ! pgrep -f 'sleep 301'
    [ -z "$(find "$HOME/.colony/t" "$HOME/.colony/runs" "$HOME/.colony/factory" -mindepth 1)" ]
}

@test "a run the daemon left behind is cleared up by the next one" {
    script 'mkdir -p .factory; sleep 302' 'HEADLINE: p'
    "$COLONY" -c 'factory native on'
    "$COLONY" -c 'factory new Wait'
    for _ in $(seq 300); do pgrep -f 'sleep 302' >/dev/null && break; sleep 0.1; done
    pgrep -f 'sleep 302'
    rm "$work/ollama/script"
    kill -KILL "$(cat "$HOME/.colony/events/router.pid")"
    sleep 1
    "$COLONY" -c 'factory native off'
    "$COLONY" -c 'factory new Another'
    # The proxy goes last.
    for _ in $(seq 200); do pgrep -f "$(dirname "$COLONY")/colony-events proxy" >/dev/null || break; sleep 0.1; done
    ! pgrep -f "$(dirname "$COLONY")/colony-events proxy"
    ! pgrep -f 'sleep 302'
}
