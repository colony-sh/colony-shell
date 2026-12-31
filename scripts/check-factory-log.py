#!/usr/bin/env python3
"""Check that the factory did only what its TLA+ model allows, from an event log.

Usage: TLA_JAR=tla2tools.jar scripts/check-factory-log.py [tuple-space.db]

Reads the log and changes nothing. Exits 1 and names the event when one does not fit.
"""

import json
import os
import re
import shutil
import sqlite3
import subprocess
import sys
import tempfile
from pathlib import Path

SPECS = Path(__file__).resolve().parent.parent / "specs/factory"
WORK = re.compile(r"^colony://[^/]+/data/work/(\d+)(/ask/\d+)?$")


def histories(db):
    """For each piece of work: where it started, and what the log says happened to it."""
    log = sqlite3.connect(f"{Path(db).resolve().as_uri()}?mode=ro", uri=True)
    works = {}
    rows = log.execute("SELECT seq, kind, subject, data FROM events ORDER BY seq")
    for seq, kind, subject, data in rows:
        about = WORK.match(subject or "")
        if not about:
            continue
        data = json.loads(data)
        if kind == "WorkFiled":
            first = "staged" if data.get("source") else "plan"
            works.setdefault(about[1], {"first": first, "said": None, "events": []})
        work = works.get(about[1])
        if work is None:
            continue
        # The first answer to a question wins. "revise" asks what, and the words that
        # answer it are still a revision.
        if kind == "AskAnswered":
            asked = work.setdefault("asks", {})
            asked.setdefault(subject, data["answer"].split(":")[0].strip().lower())
            work["said"] = "revise" if "revise" in asked.values() else asked[subject]
        event = {"seq": seq, "from": "", "to": "", "then": "", "said": "", "failed": False}
        if kind == "WorkStarted":
            work["events"].append({**event, "kind": "started", "from": data["state"]})
        elif kind == "WorkReleased":
            work["events"].append({**event, "kind": "released"})
        elif kind == "WorkMoved":
            work["events"].append(
                {
                    **event,
                    "kind": "moved",
                    "from": data["from"],
                    "to": data["to"],
                    "then": data.get("then") or "",
                    "failed": data.get("failed", False),
                    "said": work["said"] or "",
                }
            )
            work["said"] = None
            work["asks"] = {}
    return works


def tla(value):
    if isinstance(value, bool):
        return str(value).upper()
    return json.dumps(value)


def check(work, jar):
    """The number of events that fit."""
    events = work["events"]
    records = ",\n  ".join(
        "[" + ", ".join(f"{k} |-> {tla(v)}" for k, v in e.items()) + "]" for e in events
    )
    started = [e["from"] for e in events if e["kind"] == "started"]
    with tempfile.TemporaryDirectory() as tmp:
        for name in ("Factory.tla", "Trace.tla"):
            shutil.copy(SPECS / name, tmp)
        Path(tmp, "Log.tla").write_text(
            f"---- MODULE Log ----\nFirst == {tla(work['first'])}\nLog == <<\n  {records}\n>>\n====\n"
        )
        Path(tmp, "Trace.cfg").write_text(
            "SPECIFICATION TraceSpec\nINVARIANT NotAllOfIt\nCHECK_DEADLOCK FALSE\n"
            'CONSTANTS Items = {w1} FailsMax = 4 Break = "none"\n'
            f"MaxPlan = {len(events) + 1} MaxCrash = {len(events) + 1}\n"
            f"MaxBase = {2 * started.count('merge') + 1}\n"
        )
        run = subprocess.run(
            ["java", "-XX:+UseParallelGC", "-cp", jar, "tlc2.TLC", "-workers", "auto",
             "-metadir", f"{tmp}/states", "Trace.tla"],
            cwd=tmp, capture_output=True, text=True,
        )  # fmt: skip
    if run.returncode == 12:
        return len(events)
    if run.returncode != 0:
        sys.exit(f"TLC ended with {run.returncode}:\n{run.stdout[-3000:]}{run.stderr[-1000:]}")
    return max(map(int, re.findall(r'<<"fits", (\d+)>>', run.stdout)), default=0)


def main():
    jar = os.environ.get("TLA_JAR", "")
    if not Path(jar).is_file():
        sys.exit("TLA_JAR names no file; get tla2tools.jar from github.com/tlaplus/tlaplus")
    db = sys.argv[1] if len(sys.argv) > 1 else Path.home() / ".config/colony/tuple-space.db"
    wrong = 0
    for number, work in histories(db).items():
        events = work["events"]
        fits = check(work, str(Path(jar).resolve())) if events else 0
        if fits == len(events):
            print(f"work {number}: all {fits} events fit the model")
            continue
        wrong += 1
        bad = {k: v for k, v in events[fits].items() if v not in ("", False)}
        print(f"work {number}: event {bad.pop('seq')} does not fit the model: {json.dumps(bad)}")
    sys.exit(1 if wrong else 0)


if __name__ == "__main__":
    main()
