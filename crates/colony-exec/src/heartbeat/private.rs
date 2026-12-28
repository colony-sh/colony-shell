//! Private runs: what the run read and wrote stays out of the event log.
//!
//! The log is append-only, so nothing in it can be deleted again. An agent made with
//! `agent new --private` reads things you may want to delete. Its answer goes to a file only
//! you can read, `~/.colony/agents/<name>/private/run-<n>.txt`, and the log gets the
//! answer's SHA-256 and size. The hash proves later what the answer was when it was logged.
//! What its tools were asked and returned is kept nowhere.

use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

use super::{HeartbeatError, HeartbeatRun};

/// Where an agent's private answers are kept.
pub(super) fn dir(name: &str) -> PathBuf {
    crate::agents::checklist_path(name).with_file_name("private")
}

/// Keep `outcome`'s text in `dir` and return the outcome with none of it. A failed run's
/// message is kept the same way, because it may quote what the run was doing. If the text
/// cannot be kept, the run fails without it.
pub(super) fn seal(
    dir: &Path,
    run: u64,
    outcome: Result<HeartbeatRun, HeartbeatError>,
) -> Result<HeartbeatRun, HeartbeatError> {
    let text = match &outcome {
        Ok(r) => r.raw_output.clone(),
        Err(e) => e.to_string(),
    };
    let note = keep(dir, run, &text)
        .map_err(|e| HeartbeatError::Agent(format!("a private run's answer was lost: {e}")))?;
    match outcome {
        Ok(mut r) => {
            r.raw_output = format!("HEADLINE: Private run: the answer is kept on this Mac\n{note}");
            r.findings.clear();
            for call in &mut r.tool_calls {
                call.input = serde_json::Value::Null;
                call.output = "(private)".to_string();
            }
            Ok(r)
        }
        Err(_) => Err(HeartbeatError::Agent(format!(
            "a private run failed; why is kept on this Mac\n{note}"
        ))),
    }
}

/// Write `text` to the run's file. Returns the lines the log gets for it. A resumed part
/// would replace its run's file, but a private run asks nothing, so it never resumes.
fn keep(dir: &Path, run: u64, text: &str) -> std::io::Result<String> {
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)?;
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(dir.join(format!("run-{run}.txt")))?;
    file.write_all(text.as_bytes())?;
    file.sync_all()?;
    Ok(format!(
        "SHA256: {:x}\nBYTES: {}",
        Sha256::digest(text.as_bytes()),
        text.len()
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::heartbeat::{Finding, HeartbeatStatus, Severity, ToolCall};
    use std::os::unix::fs::PermissionsExt;

    const SECRET: &str = "canary-7f3a";

    fn run() -> HeartbeatRun {
        HeartbeatRun {
            id: "r".into(),
            timestamp: 0,
            duration_ms: 1,
            status: HeartbeatStatus::Warn,
            findings: vec![Finding {
                severity: Severity::Warn,
                message: SECRET.into(),
            }],
            raw_output: format!("WARN: {SECRET}\nASK: {SECRET}?"),
            checklist_path: String::new(),
            interval_secs: 0,
            tokens_used: 9,
            tool_calls: vec![ToolCall {
                tool: "shell".into(),
                input: serde_json::json!({ "command": format!("grep {SECRET} x") }),
                output: SECRET.into(),
            }],
        }
    }

    #[test]
    fn a_sealed_run_holds_none_of_its_text_and_the_hash_of_its_file() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("private");
        let sealed = seal(&dir, 3, Ok(run())).unwrap();
        assert!(!serde_json::to_string(&sealed).unwrap().contains(SECRET));
        assert_eq!((sealed.tokens_used, sealed.tool_calls.len()), (9, 1));

        let file = dir.join("run-3.txt");
        let kept = std::fs::read_to_string(&file).unwrap();
        assert_eq!(kept, run().raw_output);
        let hash = format!("SHA256: {:x}\n", Sha256::digest(kept.as_bytes()));
        assert!(sealed.raw_output.contains(&hash));
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!((mode(&dir), mode(&file)), (0o700, 0o600));
    }

    #[test]
    fn a_failed_private_run_keeps_its_reason_out_of_the_error() {
        let tmp = tempfile::tempdir().unwrap();
        let err = seal(tmp.path(), 1, Err(HeartbeatError::Agent(SECRET.into()))).unwrap_err();
        assert!(!err.to_string().contains(SECRET));
        let kept = std::fs::read_to_string(tmp.path().join("run-1.txt")).unwrap();
        assert!(kept.contains(SECRET));
    }

    #[test]
    fn an_answer_that_cannot_be_kept_fails_the_run_without_its_text() {
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("not-a-dir");
        std::fs::write(&file, "").unwrap();
        let err = seal(&file, 1, Ok(run())).unwrap_err().to_string();
        assert!(err.contains("was lost") && !err.contains(SECRET));
    }
}
