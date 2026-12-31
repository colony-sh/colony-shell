#!/usr/bin/env bats
# A builtin whose redirect fails leaves no copy of the shell's output open.

COLONY="${COLONY_BIN}"

@test "a failed redirect does not keep the output open in a background command" {
    run python3 -I -c 'import subprocess, sys, time
start = time.time()
out = subprocess.run([sys.argv[1], "-c", "echo x > /no/such/file; echo after; sleep 8 > /dev/null 2>&1 &"], stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True).stdout
print("quick" if time.time() - start < 5 else "waited")
print("said" if "after" in out else out)' "$COLONY"
    [ "${lines[0]}" = quick ]
    [ "${lines[1]}" = said ]
}
