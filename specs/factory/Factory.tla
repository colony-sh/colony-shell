------------------------------ MODULE Factory ------------------------------
(* The factory line: crates/colony-exec/src/factory. Change them together. *)
(* One action per step the daemon can be stopped between.                  *)
EXTENDS Naturals, FiniteSets

CONSTANTS Items, FailsMax, MaxPlan, MaxBase, MaxCrash,
          Break     \* "none", or the name of a rule: then the line is wrong in a way
                    \* that must break it. A rule that still holds says nothing.

Gates    == {"staged", "plan_gate", "merge_gate", "stuck"}
Works    == {"plan", "build", "verify", "merge"}
Ends     == {"merged", "dropped"}
States   == Gates \cup Works \cup Ends

VARIABLES
  st, then, fails, active,  \* what the log says
  pc,                       \* how far the running step is; lost in a crash
  plan, ok,                 \* the plan's version, and the one you approved
  has, for, at, marks,      \* the branch: any commit, plan it was built for, base in it, conflict markers
  known,                    \* the log knows the branch's last commit
  chk, scn,                 \* checks, scenarios passed on exactly that commit
  again,                    \* you said merge, and the scenarios are being repeated
  yes, landed,              \* you said merge; it is in base
  runs,                     \* agent runs since you last answered
  base, crashes
log  == <<st, then, fails, active>>
tree == <<has, for, at, marks, known, chk, scn>>
vars == <<log, pc, plan, ok, tree, again, yes, landed, runs, base, crashes>>

All(v) == [i \in Items |-> v]
Init ==
  /\ st \in [Items -> {"staged", "plan"}]
  /\ then = All("plan") /\ fails = All(0) /\ active = All(FALSE) /\ pc = All("idle")
  /\ plan = All(0) /\ ok = All(0)
  /\ has = All(FALSE) /\ for = All(0) /\ at = All(0) /\ marks = All(FALSE)
  /\ known = All(FALSE) /\ chk = All(FALSE) /\ scn = All(FALSE) /\ again = All(FALSE)
  /\ yes = All(FALSE) /\ landed = All(FALSE) /\ runs = All(0)
  /\ base = 0 /\ crashes = 0

Set(f, i, v) == f' = [f EXCEPT ![i] = v]

(* ---- moves: the one event that changes the state ---- *)
Move(i, to) ==
  /\ Set(st, i, to) /\ Set(then, i, to) /\ Set(active, i, FALSE) /\ Set(pc, i, "idle")
  /\ UNCHANGED fails
  /\ Set(again, i, IF to \in {"plan", "build", "merge_gate"} THEN FALSE
                   ELSE again[i] \/ (st[i] = "merge" /\ to = "verify"))
Fail(i, to) ==
  LET out == fails[i] + 1 >= FailsMax /\ Break # "BoundedRuns" IN
  /\ Set(st, i, IF out THEN "stuck" ELSE to) /\ Set(then, i, to)
  /\ Set(fails, i, fails[i] + 1) /\ Set(active, i, FALSE) /\ Set(pc, i, "idle")
  /\ Set(again, i, again[i] /\ (out \/ to # "build"))
Answer(i, to) ==
  /\ Set(st, i, to) /\ Set(then, i, to) /\ Set(fails, i, 0) /\ Set(runs, i, 0)
  /\ Set(again, i, again[i] /\ to \notin {"plan", "build"})
  /\ UNCHANGED <<active, pc, base, crashes, has, for, at, marks, chk, scn, landed, plan>>

(* ---- you ---- *)
Start(i)   == st[i] = "staged" /\ Answer(i, "plan") /\ UNCHANGED <<ok, yes, known>>
Approve(i) == /\ st[i] = "plan_gate" /\ Answer(i, "build") /\ Set(ok, i, plan[i])
              /\ Set(yes, i, FALSE)
              /\ Set(known, i, IF Break = "BuiltToApprovedPlan" THEN known[i] ELSE has[i])
SayMerge(i) == st[i] = "merge_gate" /\ Answer(i, "merge") /\ Set(yes, i, TRUE) /\ UNCHANGED <<ok, known>>
Retry(i)   == st[i] = "stuck" /\ Answer(i, then[i]) /\ UNCHANGED <<ok, yes, known>>
Revise(i)  == st[i] \in Gates /\ plan[i] < MaxPlan /\ Answer(i, "plan") /\ UNCHANGED <<ok, yes, known>>
Drop(i)    == st[i] \in Gates /\ Answer(i, "dropped") /\ UNCHANGED <<ok, yes, known>>
Commit     == /\ base < MaxBase /\ base' = base + 1     \* you, or anyone, commit to base
              /\ UNCHANGED <<log, pc, plan, ok, tree, again, yes, landed, runs, crashes>>

(* ---- the daemon ---- *)
Take(i) ==
  /\ st[i] \in Works /\ ~active[i]
  /\ ~(Break = "AlwaysComesBack" /\ st[i] = "verify")
  /\ \A j \in Items : ~(active[j] /\ st[j] = st[i])     \* one per station
  /\ Set(active, i, TRUE) /\ Set(pc, i, "run")
  /\ Set(runs, i, IF st[i] = "merge" THEN runs[i] ELSE runs[i] + 1)
  /\ UNCHANGED <<st, then, fails, plan, ok, tree, again, yes, landed, base, crashes>>
On(i, s, p) == st[i] = s /\ active[i] /\ pc[i] = p
Rest == UNCHANGED <<ok, yes, runs, crashes>>

StepBreaks(i) ==     \* podman, the model or git fails: the step, not the work
  /\ active[i] /\ pc[i] \in {"run", "built", "joined"} /\ Fail(i, st[i])
  /\ Rest /\ UNCHANGED <<plan, tree, landed, base>>

Plan(i) == /\ On(i, "plan", "run") /\ Rest /\ UNCHANGED <<tree, landed, base>>
           /\ \/ plan[i] < MaxPlan /\ Set(plan, i, plan[i] + 1) 
                 /\ Move(i, IF Break = "NothingBuiltUnapproved" THEN "build" ELSE "plan_gate")
              \/ Fail(i, "plan") /\ UNCHANGED plan

BuilderEnds(i) ==
  /\ On(i, "build", "run") /\ Rest /\ UNCHANGED <<plan, landed, base>>
  /\ IF has[i] /\ ~known[i]          \* "a commit the log does not know of"
     THEN Set(pc, i, "built") /\ UNCHANGED <<log, again, tree>>
     ELSE \/ /\ Set(pc, i, "built") /\ Set(has, i, TRUE) /\ Set(for, i, ok[i])
             /\ Set(at, i, IF has[i] THEN at[i] ELSE base)
             /\ \E m \in {FALSE, marks[i]} : Set(marks, i, m)
             /\ Set(known, i, FALSE) /\ Set(chk, i, FALSE) /\ Set(scn, i, FALSE)
             /\ UNCHANGED <<log, again>>
          \/ Fail(i, "build") /\ UNCHANGED tree
BuildChecked(i) ==
  /\ On(i, "build", "built") /\ Rest /\ Set(known, i, TRUE)
  /\ UNCHANGED <<plan, landed, base, has, for, at, marks, scn>>
  /\ \/ ~marks[i] /\ Set(chk, i, TRUE) /\ Move(i, "verify")
     \/ Fail(i, "build") /\ UNCHANGED chk

Verify(i) ==
  /\ On(i, "verify", "run") /\ Rest
  /\ UNCHANGED <<plan, landed, base, has, for, at, marks, known, chk>>
  /\ \/ Set(scn, i, TRUE)
        /\ Move(i, IF again[i] \/ Break = "NothingMergedUnasked" THEN "merge" ELSE "merge_gate")
     \/ Fail(i, "build") /\ UNCHANGED scn

Join(i) ==           \* bring base into the branch
  /\ On(i, "merge", "run") /\ Rest /\ UNCHANGED <<plan, landed, base, has, for>>
  /\ IF landed[i] /\ Break # "LandedMeansMerged"
     THEN Set(pc, i, "landed") /\ UNCHANGED <<log, again, at, marks, known, chk, scn>>
     ELSE IF at[i] = base
     THEN Set(pc, i, "joined") /\ UNCHANGED <<log, again, at, marks, known, chk, scn>>
     ELSE /\ Set(pc, i, "joined") /\ Set(at, i, base) /\ \E m \in BOOLEAN : Set(marks, i, m)
          /\ Set(known, i, Break = "OnlyCheckedLands")
          /\ Set(chk, i, FALSE) /\ Set(scn, i, FALSE)
          /\ UNCHANGED <<log, again>>
MergeChecked(i) ==
  /\ On(i, "merge", "joined") /\ Rest
  /\ UNCHANGED <<plan, landed, base, has, for, at, marks, scn>>
  /\ \/ known[i] /\ Set(pc, i, "checked") /\ UNCHANGED <<log, again, known, chk>>
     \/ ~known[i] /\ ~marks[i] /\ Set(chk, i, TRUE) /\ Set(pc, i, "checked") /\ UNCHANGED <<log, again, known>>
     \/ ~known[i] /\ Set(known, i, TRUE) /\ Fail(i, "build") /\ UNCHANGED chk
Repeat(i) ==         \* the scenarios, on what base's changes made of it: once for each yes
  /\ On(i, "merge", "checked") /\ ~scn[i] /\ Rest /\ Set(known, i, TRUE)
  /\ Move(i, IF again[i] THEN "merge_gate" ELSE "verify")
  /\ UNCHANGED <<plan, landed, base, has, for, at, marks, chk, scn>>
FastForward(i) ==
  /\ On(i, "merge", "checked") /\ Rest /\ (scn[i] \/ Break = "OnlyVerifiedLands")
  /\ UNCHANGED <<plan, has, for, marks, chk, scn>>
  /\ \/ /\ at[i] = base /\ Set(pc, i, "landed") /\ Set(landed, i, TRUE)
        /\ base' = base + 1 /\ Set(at, i, base + 1) /\ UNCHANGED <<log, again, known>>
     \/ /\ Set(known, i, TRUE) /\ Move(i, "merge_gate") /\ UNCHANGED <<landed, base, at>>
MergeLogged(i) ==
  /\ On(i, "merge", "landed") /\ Rest /\ Move(i, "merged") /\ Set(known, i, TRUE)
  /\ UNCHANGED <<plan, landed, base, has, for, at, marks, chk, scn>>

Crash ==             \* and start again: work being done is released, uncounted, unless it landed
  /\ crashes < MaxCrash /\ crashes' = crashes + 1
  /\ \E i \in Items : active[i]
  /\ active' = All(FALSE) /\ pc' = All("idle")
  /\ runs' = [i \in Items |-> IF active[i] /\ st[i] # "merge" THEN runs[i] - 1 ELSE runs[i]]
  /\ st' = [i \in Items |-> IF landed[i] /\ st[i] = "merge" /\ Break # "LandedMeansMerged"
                                THEN "merged" ELSE st[i]]
  /\ UNCHANGED <<then, fails, plan, ok, tree, again, yes, landed, base>>

Daemon(i) == \/ Take(i) \/ Plan(i) \/ BuilderEnds(i) \/ BuildChecked(i) \/ Verify(i)
             \/ Join(i) \/ MergeChecked(i) \/ Repeat(i) \/ FastForward(i) \/ MergeLogged(i) \/ StepBreaks(i)
You(i) == Start(i) \/ Approve(i) \/ SayMerge(i) \/ Retry(i) \/ Revise(i) \/ Drop(i)
Next == Commit \/ Crash \/ \E i \in Items : Daemon(i) \/ You(i)
Spec == Init /\ [][Next]_vars /\ \A i \in Items : WF_vars(Daemon(i))

(* ---- what must always hold ---- *)
Past == {"build", "verify", "merge_gate", "merge", "merged"}
NothingBuiltUnapproved == \A i \in Items : st[i] \in Past => ok[i] = plan[i] /\ ok[i] > 0
NothingMergedUnasked   == \A i \in Items : pc[i] = "landed" => yes[i]
OnlyCheckedLands       == \A i \in Items : landed[i] /\ pc[i] = "landed" => chk[i] /\ ~marks[i]
OnlyVerifiedLands      == \A i \in Items : pc[i] = "landed" => scn[i]
BoundedRuns            == \A i \in Items : runs[i] <= 2 * FailsMax
BuiltToApprovedPlan    == \A i \in Items : st[i] \in {"verify", "merge_gate", "merge"} => for[i] = ok[i]
LandedMeansMerged      == \A i \in Items : landed[i] => st[i] \in {"merge", "merged"}
(* Work never sits with nobody on it: it ends or comes to you. *)
AlwaysComesBack        == \A i \in Items : st[i] \in Works ~> st[i] \in Gates \cup Ends
=============================================================================
