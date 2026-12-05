#!/usr/bin/env bash
# Stop hook: clippy (type check + lint), then the workspace lib tests.
# Exit 2 with the failing output on stderr blocks the stop, so Claude sees
# the failure and keeps working.
#
# ponytail: when no Rust files are changed or untracked it skips (exit 0). A
# compile that runs past BUDGET (a cold build after a Cargo.lock change, say)
# skips with a notice instead of blocking; cargo keeps what it built, so the
# next stop is faster. A test run past the budget blocks, because that is a
# hanging test, not a cold build.
set -uo pipefail
set -m # each step runs in its own process group, so a timeout kills test binaries too
cd "${CLAUDE_PROJECT_DIR:-$(git rev-parse --show-toplevel)}" || exit 0
BUDGET=${COLONY_STOP_CHECK_BUDGET:-25}
MIN_TEST_SECS=8 # a warm lib-test run takes about 4s

[[ -n "$(git status --porcelain -- '*.rs' '*Cargo.toml' Cargo.lock)" ]] || exit 0

LOG="$(mktemp)"; trap 'rm -f "$LOG"' EXIT

# within SECS CMD...: run CMD, output to $LOG; exit 124 if it outlives SECS.
within() {
  local secs=$1; shift
  "$@" > "$LOG" 2>&1 &
  local pid=$! deadline=$((SECONDS + secs))
  while kill -0 "$pid" 2>/dev/null; do
    if (( SECONDS >= deadline )); then
      kill -TERM -- "-$pid" 2>/dev/null; sleep 1; kill -KILL -- "-$pid" 2>/dev/null
      wait "$pid" 2>/dev/null
      return 124
    fi
    sleep 0.2
  done
  wait "$pid"
}
skip() {
  printf '{"systemMessage":"Stop check skipped: %s (cold build?). Next stop retries."}\n' "$1"
  exit 0
}
block() { # block LABEL LINES CMD...
  local label=$1 lines=$2; shift 2
  { echo "Stop check FAILED: $label. Fix it before finishing."
    echo "\$ $*"
    grep -vE '^ *(Compiling|Checking|Blocking|Finished|Executable) |^running [0-9]+ tests$|^test result: ok\.|^\.+( [0-9]+/[0-9]+)?$|^$' "$LOG" | tail -n "$lines"; } >&2
  exit 2
}

CLIPPY=(cargo clippy --workspace --all-targets --message-format=short -- -D warnings)
BUILD=(cargo test --workspace --lib --no-run -q)
TEST=(cargo test --workspace --lib -q)

within $((BUDGET - SECONDS)) "${CLIPPY[@]}"; code=$?
(( code == 124 )) && skip "clippy did not finish within ${BUDGET}s"
(( code == 0 )) || block "cargo clippy (exit $code)" 60 "${CLIPPY[@]}"

within $((BUDGET - SECONDS)) "${BUILD[@]}"; code=$?
(( code == 124 )) && skip "building the lib tests did not finish within ${BUDGET}s"
(( code == 0 )) || block "building the lib tests (exit $code)" 60 "${BUILD[@]}"

left=$((BUDGET - SECONDS))
(( left >= MIN_TEST_SECS )) || skip "only ${left}s left to run the lib tests"
within "$left" "${TEST[@]}"; code=$?
(( code == 124 )) && block "lib tests still running after ${left}s, a test may hang" 40 "${TEST[@]}"
(( code == 0 )) || block "lib tests (exit $code)" 80 "${TEST[@]}"
exit 0
