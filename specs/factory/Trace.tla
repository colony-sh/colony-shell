------------------------------- MODULE Trace -------------------------------
(* Whether the line could have done what an event log says about one piece  *)
(* of work. scripts/check-factory-log.py writes Log.tla and runs this.      *)
EXTENDS Factory, Sequences, TLC, Log

VARIABLE n                  \* the next event of Log

w == CHOOSE i \in Items : TRUE

(* Only your answer moves work that waits for you, and only where it says. *)
Answered(e) == CASE e.said = "start"   -> Start(w)
                 [] e.said = "approve" -> Approve(w)
                 [] e.said = "merge"   -> SayMerge(w)
                 [] e.said = "retry"   -> Retry(w)
                 [] e.said = "revise"  -> Revise(w)
                 [] e.said = "drop"    -> Drop(w)
                 [] OTHER              -> FALSE

Fits(e) ==
  CASE e.kind = "started"  -> st[w] = e.from /\ Take(w)
    [] e.kind = "released" -> Crash /\ st' = st
    [] e.kind = "moved"    ->
         /\ st[w] = e.from
         /\ IF st[w] \in Gates THEN Answered(e) ELSE Daemon(w) \/ Crash
         /\ st'[w] = e.to /\ ~active'[w]
         /\ e.failed <=> fails'[w] > fails[w]
         /\ e.to = "stuck" => then'[w] = e.then

TraceInit == Init /\ st[w] = First /\ n = 1
TraceNext ==
  \/ n <= Len(Log) /\ Fits(Log[n]) /\ n' = n + 1 /\ PrintT(<<"fits", n>>)
  \/ (Commit \/ Daemon(w)) /\ UNCHANGED <<log, n>>     \* what the log does not say
TraceSpec == TraceInit /\ [][TraceNext]_<<vars, n>>

NotAllOfIt == n <= Len(Log)       \* broken when the whole log fits
=============================================================================
