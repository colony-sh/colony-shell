# TLA+ models

`specs/<name>/<Name>.tla` says how something may behave and what must always hold. `<Name>.cfg` beside it says how much of it to check.

| Model | Of |
| --- | --- |
| `factory/Factory.tla` | The factory line: `crates/colony-exec/src/factory`. Change them together |
| `factory/Trace.tla` | Whether an event log is something that line could have done |

```bash
scripts/get-tlc.sh /tmp/tla2tools.jar        # needs Java
export TLA_JAR=/tmp/tla2tools.jar
crates/colony-exec/src/factory/check-model.sh specs/factory/Factory.tla
scripts/check-factory-log.py                 # your own log: ~/.config/colony/tuple-space.db, only read
```

## Rules must be able to fail

A config names one rule a line (`INVARIANT Rule` or `PROPERTY Rule`) and sets `Break = "none"`. With `Break = "Rule"` the model does something wrong that breaks that rule. `check-model.sh` runs both, and a rule that holds anyway fails the check: it says nothing.
