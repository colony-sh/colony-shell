//! A run's session: everything the model was told, said, asked its tools and got back, in
//! order and written as it happens, so that you can follow a run and read it afterwards.
//!
//! It is a file only you can read, `~/.colony/agents/<name>/sessions/run-<n>.jsonl`, one
//! entry a line, and not in the event log: the log is permanent, and holds a run's outputs
//! once it has ended. A private run has no session: what its tools return is kept nowhere.
//!
//! | `kind` | Other fields |
//! |---|---|
//! | `system` | `text`, `model` |
//! | `user`, `text`, `thinking` | `text` |
//! | `call` | `id`, `tool`, `input` |
//! | `result` | `id`, `output`: as the model got it |
//! | `end` | `status`, `tokens`, and `text`, why, if it did not finish |
//!
//! Every entry also has `at`, Unix ms.

use std::collections::BTreeSet;
use std::fs::File;
use std::io::{BufRead, BufReader, Seek, SeekFrom, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

use colony_tuple::{Address, EventLog, Scope};
use parking_lot::Mutex;
use serde_json::{json, Value};

use super::{HeartbeatError, HeartbeatRun, HeartbeatStatus};
use crate::agents::{AgentState, Agents, OUTPUT_RECORDED};

/// Most bytes of a session one read returns, give or take its last entry.
const READ_MAX: u64 = 1024 * 1024;

/// Where a run's session is kept.
fn path(name: &str, run: u64) -> PathBuf {
    crate::agents::checklist_path(name)
        .with_file_name("sessions")
        .join(format!("run-{run}.jsonl"))
}

/// The runs this process has a session open for, so that a reader who asks every second does
/// not replay the log to learn whether to ask again. The daemon both runs agents and is asked.
static LIVE: Mutex<BTreeSet<PathBuf>> = Mutex::new(BTreeSet::new());

/// The session of a run in progress. A write that fails is a warning, never the run's end.
#[derive(Debug)]
pub struct Session {
    file: Mutex<File>,
    path: PathBuf,
}

impl Drop for Session {
    fn drop(&mut self) {
        LIVE.lock().remove(&self.path);
    }
}

impl Session {
    /// A run's session, which a resumed part adds to. `None`: it cannot be kept.
    pub(super) fn open(name: &str, run: u64) -> Option<Self> {
        Self::at(&path(name, run))
            .map_err(|e| tracing::warn!("{name}: no session for run {run}: {e}"))
            .ok()
    }

    /// Keep a session in the file at `path`.
    pub fn at(path: &Path) -> std::io::Result<Self> {
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(path.parent().unwrap_or(path))?;
        let file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .mode(0o600)
            .open(path)?;
        LIVE.lock().insert(path.to_path_buf());
        Ok(Self {
            file: Mutex::new(file),
            path: path.to_path_buf(),
        })
    }

    /// Add an entry: an object with its `kind`.
    pub fn add(&self, mut entry: Value) {
        entry["at"] = json!(chrono::Utc::now().timestamp_millis());
        let line = format!("{entry}\n");
        if let Err(e) = self.file.lock().write_all(line.as_bytes()) {
            tracing::warn!("a session entry was lost: {e}");
        }
    }

    pub(super) fn end(&self, outcome: &Result<HeartbeatRun, HeartbeatError>) {
        let mut entry = json!({ "kind": "end", "status": "error" });
        match outcome {
            Ok(run) => {
                entry["status"] = json!(run.status.to_string());
                entry["tokens"] = json!(run.tokens_used);
                if matches!(
                    run.status,
                    HeartbeatStatus::Timeout | HeartbeatStatus::Error
                ) {
                    // Above it is what the model wrote, which has entries of its own.
                    entry["text"] = json!(run.raw_output.lines().next_back());
                }
            }
            Err(e) => entry["text"] = json!(e.to_string()),
        }
        self.add(entry);
    }
}

/// What the ADE socket sends for a run: `{entries, next, more, live, private, from_log}`.
/// `after` is the last read's `next`, or 0. A run from before sessions were kept has what
/// the log holds of it: its tool calls, then all it said.
pub fn read(log: &EventLog, run: &Address, after: u64) -> Result<Value, String> {
    let Scope::Run {
        agent: name,
        run: n,
    } = &run.scope
    else {
        return Err(format!("{run} is not a run"));
    };
    if !run.is_local() {
        return Err("only local addresses resolve".to_string());
    }
    let path = path(name, *n);
    // Before the file is read, so that nothing is left in it once this is false.
    let live = LIVE.lock().contains(&path);
    match entries(&path, after) {
        Ok((entries, next, more)) => {
            return Ok(json!({
                "entries": entries, "next": next, "more": more, "live": live,
                "private": false, "from_log": false,
            }));
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(format!("the session of {run}: {e}")),
    }
    let agents = Agents::from_log(log)?;
    let agent = agents
        .get(name)
        .filter(|a| (1..=a.runs).contains(n))
        .ok_or_else(|| format!("nothing at {run}"))?;
    let live = agent.state == AgentState::Running && agent.runs == *n;
    let from_log = !agent.spec.private && !live;
    Ok(json!({
        "entries": if from_log { logged(log, run)? } else { Vec::new() },
        "next": 0, "more": false, "live": live,
        "private": agent.spec.private, "from_log": from_log,
    }))
}

/// The whole entries after byte `after`, where the next one starts, and whether there are more.
fn entries(path: &Path, after: u64) -> std::io::Result<(Vec<Value>, u64, bool)> {
    let mut file = BufReader::new(File::open(path)?);
    file.seek(SeekFrom::Start(after))?;
    let (mut entries, mut next) = (Vec::new(), after);
    let mut line = Vec::new();
    while next - after < READ_MAX {
        line.clear();
        file.read_until(b'\n', &mut line)?;
        // The end, or an entry still being written.
        if line.last() != Some(&b'\n') {
            return Ok((entries, next, false));
        }
        next += line.len() as u64;
        // A line cut short by a full disk is no entry.
        entries.extend(serde_json::from_slice::<Value>(&line).ok());
    }
    Ok((entries, next, true))
}

/// What the log holds of a run that ended.
fn logged(log: &EventLog, run: &Address) -> Result<Vec<Value>, String> {
    let events = log.about(run).map_err(|e| e.to_string())?;
    let (mut calls, mut said) = (Vec::new(), Vec::new());
    for ev in events.iter().filter(|e| e.kind == OUTPUT_RECORDED) {
        let (at, content) = (ev.at_ms, &ev.data["content"]);
        if let Some(tool) = ev.data["tool"].as_str() {
            let (id, input) = (ev.seq.to_string(), &ev.data["input"]);
            calls.push(json!({ "at": at, "kind": "call", "id": id, "tool": tool, "input": input }));
            calls.push(json!({ "at": at, "kind": "result", "id": id, "output": content }));
        } else {
            said.push(json!({ "at": at, "kind": "text", "text": content }));
        }
    }
    calls.append(&mut said);
    Ok(calls)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn a_session_is_read_as_it_grows_and_only_you_can_read_it() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("sessions/run-1.jsonl");
        let session = Session::at(&path).unwrap();
        session.add(json!({ "kind": "user", "text": "one\ntwo" }));
        let (first, next, more) = entries(&path, 0).unwrap();
        assert_eq!((first.len(), more), (1, false));
        assert_eq!(first[0]["text"], "one\ntwo");
        assert!(first[0]["at"].as_i64().unwrap() > 0);

        // An entry being written waits for its end.
        session.file.lock().write_all(b"{\"kind\":").unwrap();
        assert_eq!(entries(&path, next).unwrap(), (vec![], next, false));
        session.file.lock().write_all(b"\"text\"}\n").unwrap();
        let (second, end, _) = entries(&path, next).unwrap();
        assert_eq!(second, [json!({ "kind": "text" })]);

        // A resumed part goes on in the same file.
        Session::at(&path)
            .unwrap()
            .add(json!({ "kind": "user", "text": "x".repeat(READ_MAX as usize) }));
        session.add(json!({ "kind": "end" }));
        let (third, next, more) = entries(&path, end).unwrap();
        assert_eq!((third.len(), more), (1, true));
        assert_eq!(entries(&path, next).unwrap().0[0]["kind"], "end");

        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!((mode(path.parent().unwrap()), mode(&path)), (0o700, 0o600));
    }

    #[test]
    fn a_run_from_before_sessions_has_what_the_log_holds() {
        let tmp = tempfile::tempdir().unwrap();
        let log = EventLog::open(&tmp.path().join("m.db")).unwrap();
        let run = crate::agents::run_address("a", 1);
        for (n, data) in [
            (1, json!({ "content": "done" })),
            (
                2,
                json!({ "content": "{}", "tool": "shell", "input": { "command": "ls" } }),
            ),
        ] {
            let about = format!("{run}/output/{n}").parse().unwrap();
            log.append("daemon", OUTPUT_RECORDED, Some(&about), None, data)
                .unwrap();
        }
        let kinds: Vec<_> = logged(&log, &run)
            .unwrap()
            .iter()
            .map(|e| e["kind"].as_str().unwrap().to_string())
            .collect();
        assert_eq!(kinds, ["call", "result", "text"]);
        assert!(read(&log, &run, 0).unwrap_err().contains("nothing at"));
    }
}
