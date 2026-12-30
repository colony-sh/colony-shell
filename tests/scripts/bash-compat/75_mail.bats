#!/usr/bin/env bats
# Mail over the ADE socket: it is read from a server into a private copy, and nothing of it
# is ever in Colony's log.

COLONY="${COLONY_BIN}"

setup() {
    command -v python3 >/dev/null || skip "python3 not installed"
    [ -x "$(dirname "$COLONY")/colony-events" ] || skip "colony-events not built next to colony"
    # A short path: a Unix socket's path is at most 104 bytes on macOS.
    work="$(mktemp -d /tmp/colony-XXXXXX)"
    work="$(cd "$work" && pwd -P)"
    mkdir -p "$work/h"
    python3 -I "$BATS_TEST_DIRNAME/fake_mail.py" "$work/ports" 3>&- &
    mail_pid=$!
    for _ in $(seq 50); do [ -s "$work/ports" ] && break; sleep 0.1; done
    read -r IMAP SMTP < "$work/ports"
    export HOME="$work/h"
    export COLONY_VIEW_ADDR=127.0.0.1:0
    # Found here first, so the test never touches the keychain.
    export MAIL_PASSWORD_1=plugh
    unset ANTHROPIC_API_KEY OPENAI_API_KEY COLONY_API_KEY
    SOCK="$HOME/.colony/events/ade.sock"
    "$COLONY" -c 'on --daemon start' 2>/dev/null
    for _ in $(seq 50); do ade mail_accounts > /dev/null 2>&1 && break; sleep 0.1; done
}

teardown() {
    kill "$(cat "$HOME/.colony/events/router.pid" 2>/dev/null)" 2>/dev/null || true
    kill "$mail_pid" 2>/dev/null || true
    sleep 0.3
    rm -rf "$work"
}

# Call method $1 with the params $2.
ade() { python3 -I "$BATS_TEST_DIRNAME/ade_client.py" "$SOCK" "{\"id\": 1, \"method\": \"$1\", \"params\": ${2:-null}}"; }

@test "mail: a letter is read into a private copy, and never into the log" {
    local server='"host": "127.0.0.1", "security": "none", "port"'
    run ade mail_add_account "{\"email\": \"ann@example.com\", \"password\": \"plugh\", \"imap\": {$server: $IMAP}, \"smtp\": {$server: $SMTP}}"
    [[ "$output" == *'"id"'*1* ]]
    for _ in $(seq 50); do ade mail_threads '{"mailbox": "inbox"}' | grep -q Lunch && break; sleep 0.1; done
    run ade mail_threads '{"mailbox": "inbox"}'
    [[ "$output" == *Lunch* ]]
    ade mail_act '{"account": 1, "thread": "1@bob", "action": "read"}'
    run ade mail_thread '{"account": 1, "thread": "1@bob"}'
    [[ "$output" == *"xyzzy at noon"* ]]
    # The copy has it. Nothing else under ~/.colony does, whoever wrote it.
    grep -rq xyzzy "$HOME/.colony/mail"
    run grep -rslE 'xyzzy|plugh|ann@example.com|Lunch' "$HOME/.colony" --exclude-dir=mail
    [ -z "$output" ]
    run grep -rsl plugh "$HOME/.colony"
    [ -z "$output" ]
    run ls -ld "$HOME/.colony/mail"
    [[ "$output" == drwx------* ]]
}

@test "mail: the daemon says what is wrong with a request" {
    run ade mail_send '{"id": 7}'
    [[ "$output" == *"no longer here"* ]]
    run ade mail_burn
    [[ "$output" == *"unknown method"* ]]
}
