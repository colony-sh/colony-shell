#!/usr/bin/env bats
# The factory changes a copy of Colony: a change to an open part lands with its reason, and
# the daemon refuses one to a protected part. Needs a colony and a colony-events that carry
# their source: release builds, or COLONY_CARRY_SOURCE=1.

COLONY="${COLONY_BIN}"
IMAGE=localhost/colony-graft-test:latest

setup() {
    command -v python3 >/dev/null || skip "python3 not installed"
    command -v sqlite3 >/dev/null || skip "sqlite3 not installed"
    command -v podman >/dev/null || skip "podman not installed"
    podman image exists localhost/colony-run:latest 2>/dev/null || skip "localhost/colony-run not built (scripts/build-run-image.sh)"
    [ -x "$(dirname "$COLONY")/colony-events" ] || skip "colony-events not built next to colony"
    work="$(mktemp -d "$BATS_TEST_DIRNAME/../../../target/bats-XXXXXX")"
    work="$(cd "$work" && pwd -P)"
    mkdir -p "$work/home" "$work/ollama"
    # The maker's check is a cargo test. What cargo makes of the copy is not tested here.
    podman build -q --network none -t "$IMAGE" - >/dev/null <<'IMAGE'
FROM localhost/colony-run:latest
RUN printf '#!/bin/sh\necho "cargo $*"\n' > /usr/local/bin/cargo && chmod +x /usr/local/bin/cargo
IMAGE
    # What each container is limited to, as podman has it.
    printf '#!/bin/sh\nHOME=%q; export HOME\ncase "$1 $*" in "exec "*" cp -R "*) %q inspect -f "{{.HostConfig.Memory}}" "$2" >> %q ;; esac\nexec %q "$@"\n' \
        "$HOME" "$(command -v podman)" "$work/memory" "$(command -v podman)" > "$work/podman"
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
    cd "$work"
    run "$COLONY" -c 'graft eject copy'
    [[ "$output" != *"carries no source"* ]] || skip "this colony was built without its source"
    [ "$status" -eq 0 ]
    cd copy
    git config user.name t
    git config user.email t@example.com
}

teardown() {
    local pid fits=0
    [ -n "$work" ] || return 0
    pid="$(cat "$HOME/.colony/events/router.pid" 2>/dev/null)" && kill -KILL "$pid" 2>/dev/null
    kill "$ollama_pid" 2>/dev/null || true
    if [ -n "$TLA_JAR" ]; then
        python3 -I "$BATS_TEST_DIRNAME/../../../scripts/check-factory-log.py" "$HOME/.config/colony/tuple-space.db" || fits=1
    fi
    q "SELECT json_extract(data, '$.container') FROM events WHERE kind = 'ContainerStarted'" | while read -r c; do
        "$COLONY_PODMAN" rm -f -t 0 "$c" "$c-proxy" >/dev/null 2>&1 || true
        "$COLONY_PODMAN" network rm -f "$c-net" >/dev/null 2>&1 || true
    done
    cd /
    rm -rf "$work"
    return "$fits"
}

q() { sqlite3 "$HOME/.config/colony/tuple-space.db" "$1"; }

state() { q "SELECT json_extract(data, '$.to') FROM events WHERE kind = 'WorkMoved' ORDER BY seq DESC LIMIT 1"; }

# Wait until the work is at $1 and, for a gate, has asked.
at() {
    for _ in $(seq 600); do
        if [ "$(state)" = "$1" ]; then
            case "$1" in
                *gate | stuck) "$COLONY" -c 'factory show 1' | grep "^  factory " >/dev/null && return 0 ;;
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

moves() { q "SELECT json_extract(data, '$.to') || ': ' || json_extract(data, '$.why') || ' ' || coalesce(json_extract(data, '$.feedback'), '') FROM events WHERE kind = 'WorkMoved' ORDER BY seq"; }

PIECES=crates/colony-ui-core/src/builtins
OURS=changes/show-a-star-1
PLAN='mkdir -p .factory
printf "Show a star.\n" > .factory/spec.md
printf "grep -q star '$PIECES'/star.rs\n" > .factory/checks
printf "## One\na\n## Two\nb\n## Three\nc\n" > .factory/scenarios.md
printf "A test.\n" > .factory/no-model'
GOOD="echo '// a star' > $PIECES/star.rs; mkdir -p $OURS; echo $PIECES/duration.rs > $OURS/copied"
PASSED=$'SCENARIO 1: PASS - a\nSCENARIO 2: PASS - b\nSCENARIO 3: PASS - c'

@test "a change to an open part lands with its reason; ones to protected parts come back first" {
    script "$PLAN" 'HEADLINE: p' \
        "$GOOD; echo '// mine' >> crates/colony-exec/src/factory/line.rs" 'HEADLINE: b1' \
        "$GOOD; sed -i 's|\"changes/\",|\"changes/\", \"crates/\",|' GRAFT.toml" 'HEADLINE: b2' \
        "$GOOD; sed -i 's|\"changes/\"|\"crates/\"|' GRAFT.lock" 'HEADLINE: b3' \
        "$GOOD" 'HEADLINE: b4' \
        'true' "$PASSED"
    "$COLONY" -c "factory new Show a star --image $IMAGE --memory 900m"
    at plan_gate
    # The maker's own check comes first, and the planner was told what is open.
    run "$COLONY" -c 'colony open colony://local/data/work/1/plan | cat'
    [[ "$output" == *"cargo test --locked -p colony-ui-core"*"grep -q star"* ]]
    grep -q 'This is a copy of colony' "$work/ollama/requests.jsonl"
    "$COLONY" -c 'factory approve 1'
    at merge_gate
    run moves
    [[ "$output" == *"line.rs was changed"*"GRAFT.toml was changed"*"GRAFT.lock is neither"*"verify: built, and every check passed"* ]]
    [ "$(q "SELECT COUNT(*) FROM events WHERE kind = 'WorkMoved' AND json_extract(data, '$.failed')")" = 3 ]
    # Every station and the checks had the memory that was asked for.
    [ "$(sort -u "$work/memory")" = "$((900 * 1024 * 1024))" ]
    # Nothing of what was refused is on the branch.
    [ "$(git diff --name-only main...factory/1)" = "$OURS/change.toml
$OURS/copied
$OURS/reason.md
$PIECES/star.rs" ]
    run q "SELECT data FROM events WHERE kind = 'ReportPosted' ORDER BY seq DESC LIMIT 1"
    [[ "$output" == *"Only open parts of colony"*"copied code from $PIECES/duration.rs"* ]]

    "$COLONY" -c 'factory merge 1'
    at merged
    grep -q 'Show a star.' "$OURS/reason.md"
    grep -q "$PIECES/star.rs" "$OURS/change.toml"
    run "$COLONY" -c 'graft check .'
    [ "$status" -eq 0 ]
    [[ "$output" == *"the protected parts are as shipped"* ]]
}

@test "a protected part changed on the branch after the builder does not land" {
    script "$PLAN" 'HEADLINE: p' "$GOOD" 'HEADLINE: b' 'sleep 2' "$PASSED"
    "$COLONY" -c "factory new Show a star --image $IMAGE"
    at plan_gate
    "$COLONY" -c 'factory approve 1'
    at merge_gate
    before="$(git rev-parse main)"
    tree="$HOME/.colony/factory/1"
    echo '// mine' >> "$tree/crates/colony-exec/src/factory/line.rs"
    git -C "$tree" commit -qam 'slipped in'
    script "$GOOD; echo '// two' >> $PIECES/star.rs" 'HEADLINE: b2' 'true' "$PASSED"
    rm "$work/ollama/served"
    "$COLONY" -c 'factory merge 1'
    for _ in $(seq 100); do moves | grep -q 'not one this copy may have' && break; sleep 0.1; done
    run moves
    [[ "$output" == *"build: the change is not one this copy may have"*"line.rs was changed"* ]]
    [ "$(git rev-parse main)" = "$before" ]
}

@test "a copy whose protected parts you changed yourself takes no work, and says why" {
    echo '# mine' >> Cargo.toml
    git commit -qam mine
    script "$PLAN" 'HEADLINE: p'
    "$COLONY" -c "factory new Show a star --image $IMAGE"
    at stuck
    run moves
    [[ "$output" == *"Cargo.toml was changed"* ]]
    # No model was asked for a plan that nothing could come of.
    [ ! -s "$work/ollama/requests.jsonl" ]
}
