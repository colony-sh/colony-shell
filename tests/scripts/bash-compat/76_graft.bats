#!/usr/bin/env bats
# Colony carries its own source, hands out a copy, and refuses a copy whose protected parts
# were changed. Needs a build with its source in it: a release build, or COLONY_CARRY_SOURCE=1.

COLONY="${COLONY_BIN}"

setup() {
    work="$(mktemp -d)"
    work="$(cd "$work" && pwd -P)"
    export HOME="$work/home"
    mkdir -p "$HOME"
    cd "$work"
    run "$COLONY" -c 'graft about'
    [[ "$output" != *"carries no source"* ]] || skip "this colony was built without its source"
    [ "$status" -eq 0 ]
}

teardown() {
    cd /
    rm -rf "$work"
}

@test "about says what is carried and what is open" {
    run "$COLONY" -c 'graft about'
    [ "$status" -eq 0 ]
    [[ "$output" == *"carries its own source"* ]]
    [[ "$output" == *"licence: MIT OR Apache-2.0"* ]]
    [[ "$output" == *"crates/colony-ui-core/src/builtins/"* ]]
}

@test "a copy is a git repository with the licences and without what is left out" {
    run "$COLONY" -c 'graft eject copy'
    [ "$status" -eq 0 ]
    [ "$(git -C copy rev-list --count HEAD)" = 1 ]
    [ -z "$(git -C copy status --porcelain)" ]
    [ -f copy/LICENSE-MIT ] && [ -f copy/LICENSE-APACHE ] && [ -f copy/GRAFT.lock ]
    [ -x copy/scripts/build-run-image.sh ]
    [ ! -e copy/.desloppify ]
    [ ! -e copy/crates/colony-memory/.fastembed_cache ]
    run "$COLONY" -c 'graft check copy'
    [ "$status" -eq 0 ]
    [[ "$output" == *"the same as colony"* ]]
}

@test "eject does not write into a folder in use" {
    mkdir copy
    echo mine > copy/notes
    run "$COLONY" -c 'graft eject copy'
    [ "$status" -eq 1 ]
    [ "$(ls copy)" = notes ]
}

@test "a change to an open part passes" {
    "$COLONY" -c 'graft eject copy'
    echo '// mine' >> copy/crates/colony-ui-core/src/builtins/pwd.rs
    echo '// new' > copy/crates/colony-ui-core/src/builtins/mine.rs
    run "$COLONY" -c 'graft check copy'
    [ "$status" -eq 0 ]
    [[ "$output" == *"builtins/pwd.rs was changed"* ]]
    [[ "$output" == *"builtins/mine.rs is new"* ]]
}

@test "changes to the factory, the manifest, the list and the build are each refused" {
    "$COLONY" -c 'graft eject copy'
    echo '// looser' >> copy/crates/colony-exec/src/factory/line.rs
    run "$COLONY" -c 'graft check copy'
    [ "$status" -eq 1 ]
    [[ "$output" == *"factory/line.rs was changed"* ]]
    git -C copy checkout -q .

    sed -i.bak 's#"changes/",#"changes/", "crates/",#' copy/GRAFT.toml && rm copy/GRAFT.toml.bak
    run "$COLONY" -c 'graft check copy'
    [ "$status" -eq 1 ]
    [[ "$output" == *"GRAFT.toml was changed"* ]]
    git -C copy checkout -q .

    sed -i.bak 's#"changes/",#"changes/", "crates/",#' copy/GRAFT.lock && rm copy/GRAFT.lock.bak
    run "$COLONY" -c 'graft check copy'
    [ "$status" -eq 1 ]
    [[ "$output" == *"GRAFT.lock is neither"* ]]
    git -C copy checkout -q .

    # One that git does not even show.
    echo .cargo >> copy/.git/info/exclude
    mkdir copy/.cargo && echo '[build]' > copy/.cargo/config.toml
    run "$COLONY" -c 'graft check copy'
    [ "$status" -eq 1 ]
    [[ "$output" == *".cargo/config.toml is new and outside the open parts"* ]]
}
