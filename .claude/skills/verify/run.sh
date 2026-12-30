#!/usr/bin/env bash
# Drives one real first-run session of the colony binary inside tmux and
# reports each step. Exit 0 = PASS, 1 = FAIL. See SKILL.md.
set -uo pipefail

REPO="$(git -C "$(dirname "$0")" rev-parse --show-toplevel)"
BIN="$REPO/target/debug/colony"
START=$SECONDS
WORK="$(mktemp -d "${TMPDIR:-/tmp}/colony-verify.XXXXXX")"
HOME_DIR="$WORK/home"
PROJ="$WORK/proj"
SOCK="colony-verify-$$"
mkdir -p "$HOME_DIR" "$PROJ"
printf 'set -g remain-on-exit on\nset -g history-limit 5000\n' > "$WORK/tmux.conf"

T() { tmux -L "$SOCK" "$@"; }
cleanup() { T kill-server 2>/dev/null; rm -rf "$WORK"; }
trap cleanup EXIT

STEP=0
CURRENT=""
step() { STEP=$((STEP + 1)); CURRENT="$1"; printf 'STEP %d: %s\n' "$STEP" "$1"; }
saw()  { printf '   observed: %s\n' "$1"; }
fail() {
  printf '   FAILED: %s\n' "$1"
  printf -- '--- screen at failure ---\n'; screen | grep -v '^[[:space:]]*$' | sed 's/^/   | /'
  printf -- '-------------------------\n'
  printf 'RESULT: FAIL at step %d (%s) after %ds\n' "$STEP" "$CURRENT" $((SECONDS - START))
  exit 1
}
screen() { T capture-pane -p -t v 2>/dev/null; }
# wait_for TEXT [SECONDS]: poll the rendered screen until TEXT appears.
wait_for() {
  local deadline=$((SECONDS + ${2:-15}))
  while (( SECONDS < deadline )); do
    screen | grep -qF -- "$1" && return 0
    sleep 0.2
  done
  return 1
}
keys() { T send-keys -t v "$@"; }
type_line() { T send-keys -t v -l -- "$1"; T send-keys -t v Enter; }
launch() {
  T -f "$WORK/tmux.conf" new-session -d -s v -x 160 -y 45 -c "$PROJ" \
    env -i HOME="$HOME_DIR" USER="${USER:-verify}" PATH=/usr/bin:/bin:/usr/sbin:/sbin \
    TERM=xterm-256color LANG=en_US.UTF-8 "$BIN"
  T pipe-pane -t v "cat >> '$WORK/raw'"
}
# Like wait_for, but over everything printed since launch: for a line the TUI wipes at once.
wait_for_printed() {
  local deadline=$((SECONDS + ${2:-15}))
  while (( SECONDS < deadline )); do
    grep -qF -- "$1" "$WORK/raw" 2>/dev/null && return 0
    sleep 0.2
  done
  return 1
}
pane() { T display-message -p -t v "#{$1}"; }

step "build the colony binary (cargo build -p colony-shell --bin colony)"
B0=$SECONDS
if ! out="$(cd "$REPO" && cargo build -q -p colony-shell --bin colony 2>&1)"; then
  printf '%s\n' "$out" | tail -20; fail "cargo build failed"
fi
saw "built $BIN in $((SECONDS - B0))s"

step "first launch with an empty HOME shows the onboarding wizard"
launch
wait_for "Welcome to Colony Shell v" 20 || fail "wizard banner never appeared"
saw "$(screen | grep -F 'Welcome to Colony Shell v' | head -1)"
wait_for "Choose your keybinding style" || fail "keybinding question never appeared"

step "answer the wizard: default keys, skip LLM, skip plugin, no tour"
keys Enter;    wait_for "Keybindings: vim"          || fail "keybinding answer not echoed"
wait_for "Skip (configure later)"                   || fail "LLM provider question never appeared"
keys 4 Enter;  wait_for "Claude Code Integration"   || fail "plugin question never appeared"
keys 2 Enter;  wait_for "Quick Tour?"               || fail "tour question never appeared"
keys Enter;    wait_for_printed "Colony Shell is ready." || fail "wizard did not finish"
saw "Colony Shell is ready."
[[ -f "$HOME_DIR/.colony/config.toml" ]] || fail "wizard did not write ~/.colony/config.toml"
saw "~/.colony/config.toml written: $(grep -m1 keybindings "$HOME_DIR/.colony/config.toml")"

step "the interactive prompt appears in the project directory"
wait_for "$(basename "$PROJ")" 20 || fail "prompt with the working directory never appeared"
saw "$(screen | grep -F "$(basename "$PROJ")" | head -1 | sed 's/  */ /g')"

step "redirect to a file, then a three-stage pipeline"
type_line "printf 'zebra\\napple\\nmango\\n' > fruits.txt; sort fruits.txt | head -n 1 | tr a-z A-Z"
wait_for "APPLE" || fail "pipeline output APPLE not shown"
saw "screen shows: APPLE"
[[ "$(cat "$PROJ/fruits.txt" 2>/dev/null)" == $'zebra\napple\nmango' ]] \
  || fail "fruits.txt on disk is wrong: $(od -c "$PROJ/fruits.txt" 2>&1 | head -3)"
saw "fruits.txt on disk holds zebra/apple/mango"

step "exported variable reaches a child process"
type_line "export COLONY_VERIFY=ok; sh -c 'echo child-sees-\$COLONY_VERIFY'"
wait_for "child-sees-ok" || fail "child process did not see the exported variable"
saw "screen shows: child-sees-ok"

step "exit status of a failed command"
type_line 'false; echo "status=$?"'
wait_for "status=1" || fail "expected status=1 after false"
saw "screen shows: $(screen | grep -o 'status=[0-9]*' | tail -1)"

step "define and call a function using arithmetic expansion"
type_line 'greet() { echo "hi $1, $(( 6 * 7 ))"; }'
type_line 'greet colony'
wait_for "hi colony, 42" || fail "function output 'hi colony, 42' not shown"
saw "screen shows: hi colony, 42"

step "exit leaves the shell with status 0"
type_line exit
for _ in $(seq 1 50); do [[ "$(pane pane_dead)" == 1 ]] && break; sleep 0.2; done
[[ "$(pane pane_dead)" == 1 ]] || fail "shell still running after exit"
status="$(pane pane_dead_status)"
[[ "$status" == 0 ]] || fail "shell exited with status $status"
saw "process exited, status $status"
T kill-server 2>/dev/null

step "second launch skips the wizard and kept the command history"
launch
wait_for "$(basename "$PROJ")" 20 || fail "prompt never appeared on second launch"
screen | grep -qF "[1/5]" && fail "wizard ran again on second launch"
saw "prompt shown directly, no wizard"
grep -qF "greet colony" "$HOME_DIR/.colony_history" 2>/dev/null \
  || fail "~/.colony_history lacks 'greet colony'"
saw "~/.colony_history holds $(wc -l < "$HOME_DIR/.colony_history" | tr -d ' ') commands"
type_line exit

ELAPSED=$((SECONDS - START))
(( ELAPSED <= 120 )) || { CURRENT="runtime budget"; fail "took ${ELAPSED}s, budget is 120s"; }
printf 'RESULT: PASS (%d steps, %ds)\n' "$STEP" "$ELAPSED"
