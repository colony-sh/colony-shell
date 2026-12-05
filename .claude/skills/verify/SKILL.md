---
name: verify
description: End-to-end check of the colony shell as a user meets it. Builds the binary, starts it in a real terminal (tmux) with an empty HOME, goes through the first-run wizard, types commands at the interactive prompt, exits, relaunches, and reports each step with PASS or FAIL. Use after changing the shell, parser, executor, REPL/TUI or onboarding, before calling work done, or when asked to "verify", "smoke test" or "check it works for real".
---

# verify

Runs one real session of `target/debug/colony`. Nothing is mocked: the real binary
runs in a tmux pane, keystrokes go in through `tmux send-keys`, and the rendered
screen is read back with `tmux capture-pane`. Some checks also look at files the
shell wrote to disk. A full run takes under 2 minutes, usually about 10 seconds
plus the incremental build.

## Run it

```bash
bash .claude/skills/verify/run.sh
```

Needs `tmux` and `cargo` on PATH. The script uses its own tmux server
(`-L colony-verify-<pid>`), so the user's tmux sessions are not touched. It uses
a throwaway HOME and project directory under `$TMPDIR` and deletes them on exit,
so the real `~/.colony`, history and `.colonyrc` trust are never read or written.
The shell runs under `env -i`, with no API keys, so the agent stays off and
nothing leaves the machine.

## The flow

| Step | What a user does | What is checked |
|------|------------------|-----------------|
| 1 | build | `cargo build -p colony-shell --bin colony` succeeds |
| 2 | first launch, empty HOME | wizard banner `Welcome to Colony Shell v…` |
| 3 | answers the wizard (Enter, 4, 2, Enter) | `Colony Shell is ready.`, `~/.colony/config.toml` exists |
| 4 | waits for the prompt | prompt shows the project directory |
| 5 | `printf … > fruits.txt; sort fruits.txt \| head -n 1 \| tr a-z A-Z` | screen shows `APPLE`; the file on disk has the 3 lines |
| 6 | `export COLONY_VERIFY=ok; sh -c 'echo child-sees-$COLONY_VERIFY'` | `child-sees-ok` |
| 7 | `false; echo "status=$?"` | `status=1` |
| 8 | defines `greet()`, then runs `greet colony` | `hi colony, 42` |
| 9 | `exit` | the process ends with status 0 |
| 10 | launches again | no wizard; `~/.colony_history` holds `greet colony` |

Each expected string is chosen so it does not appear in the typed command. The
echoed command line alone cannot make a check pass.

## Report

Show the script's output to the user as it is: one `STEP n:` line per step with
its `observed:` lines. The last line is the verdict:

- `RESULT: PASS (10 steps, Ns)`: exit code 0.
- `RESULT: FAIL at step N (<step name>) after Ns`: exit code 1. Above it are the
  `FAILED:` reason and the screen at the moment of failure.

On FAIL, name the failing step and quote the `FAILED:` line and the relevant
screen lines. Do not re-run until it passes, and do not loosen a check to get a
pass. A failure is a finding. If you think the check itself is wrong, say so and
show why, for example by running the same command under `bash` to compare.

## Changing the flow

Edit `run.sh`. Keep it one user session plus the relaunch, and keep the total
under 120 seconds; the script fails itself if it runs longer. Helpers:
`type_line TEXT` (types a line, then Enter), `keys K…` (raw tmux keys),
`wait_for TEXT [SECS]` (polls the screen), `saw`, `fail`.

Known limitation, kept out of the flow on purpose: in the interactive TUI, a
function definition followed by a call on the same line
(`f() { echo one; }; f`) prints nothing. `colony -c` handles the same line
correctly. Step 8 therefore defines and calls on separate lines.
