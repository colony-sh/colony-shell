#!/usr/bin/env bash
# Check a TLA+ model, then check that each of its rules can fail.
#
# Usage: check-model.sh <Model.tla> [Config.cfg]
#
# TLA_JAR is tla2tools.jar. TLA_SECS is the most one run may take (300).
#
# The config names one rule a line, as `INVARIANT Rule` or `PROPERTY Rule`, and has the
# constant `Break = "none"`. With `Break = "<Rule>"` the model must do something that breaks
# that rule: a rule nothing can break says nothing.
#
# Exits 0: every rule holds and can fail. 1: the model is wrong, and the output says how.
# 3: it took too long, which is not a pass. 2: the checker did not run.
set -uo pipefail

tla="$1"
cfg="${2:-${tla%.tla}.cfg}"
secs="${TLA_SECS:-300}"
[ -f "${TLA_JAR:-}" ] || { echo "no TLC: TLA_JAR names no file"; exit 2; }
command -v java >/dev/null || { echo "no TLC: java is not installed"; exit 2; }
[ -f "$tla" ] && [ -f "$cfg" ] || { echo "$tla and $cfg must both be there"; exit 1; }

rules="$(sed -nE 's/^(INVARIANT|PROPERTY)[[:space:]]+([A-Za-z0-9_]+)[[:space:]]*$/\2/p' "$cfg")"
[ -n "$rules" ] || { echo "$cfg names no rules, one a line: INVARIANT Rule"; exit 1; }
if grep -qE '^[[:space:]]*(INVARIANTS|PROPERTIES)|^(INVARIANT|PROPERTY)[[:space:]]+[A-Za-z0-9_]+[[:space:]]+[^[:space:]]' "$cfg"; then
    echo "$cfg must name one rule a line: INVARIANT Rule"
    exit 1
fi
grep -qE '^[[:space:]]*Break[[:space:]]*=[[:space:]]*"none"[[:space:]]*$' "$cfg" \
    || { echo "$cfg must have a line: Break = \"none\""; exit 1; }

tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT
cp "$(dirname "$tla")"/*.tla "$tmp/"

# tlc <config> <output>
tlc() {
    (cd "$tmp" && timeout -k 5 "$secs" java -XX:+UseParallelGC "-Xmx${TLA_HEAP:-700m}" -cp "$TLA_JAR" \
        tlc2.TLC -workers auto -metadir "$tmp/states" -config "$1" "$(basename "$tla")") \
        >"$2" 2>&1
}

cp "$cfg" "$tmp/check.cfg"
tlc check.cfg "$tmp/out"
code=$?
case $code in
    0) ;;
    124 | 137)
        echo "the model was not checked in $secs seconds; make it smaller"
        exit 3
        ;;
    *)
        grep -vE '^(TLC2|Running|Parsing|Semantic|Starting|Computing|Finished|Progress|Implied|Picked|Warning: Please)' "$tmp/out" | tail -n 150
        # 10 to 13: what TLC says of a model. 150 and up: it could not be read.
        [ $code -ge 10 ] && exit 1
        echo "TLC ended with $code"
        exit 2
        ;;
esac
grep -E 'distinct states found, 0 states left' "$tmp/out" | tail -n 1

for rule in $rules; do
    sed -E "/^(INVARIANT|PROPERTY)[[:space:]]+$rule[[:space:]]*\$/!{/^(INVARIANT|PROPERTY)/d;};s/^([[:space:]]*Break[[:space:]]*=[[:space:]]*)\"none\"/\1\"$rule\"/" \
        "$cfg" >"$tmp/broken.cfg"
    tlc broken.cfg "$tmp/out"
    case $? in
        12 | 13) echo "holds, and can fail: $rule" ;;
        124 | 137)
            echo "$rule was not broken in $secs seconds with Break = \"$rule\"; make the model smaller"
            exit 3
            ;;
        0)
            echo "$rule still holds with Break = \"$rule\", so it says nothing"
            exit 1
            ;;
        *)
            echo "with Break = \"$rule\" the model does not run:"
            tail -n 40 "$tmp/out"
            exit 1
            ;;
    esac
done
