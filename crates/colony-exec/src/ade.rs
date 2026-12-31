//! The ADE socket: the channel the Colony ADE application uses to talk to this machine's
//! Colony, served by the `colony-events` daemon.
//!
//! It is a Unix socket at `~/.colony/events/ade.sock`, mode 0600 in a 0700 directory, and
//! it refuses any peer whose uid is not the daemon's. Requests and replies are one JSON
//! object per line:
//!
//! ```text
//! → {"id": 1, "method": "feed"}
//! ← {"id": 1, "result": {"needs_you": [...], "feed": [...]}}
//! ← {"id": 2, "error": "no agent named x"}
//! ```
//!
//! | Method | Params | Result |
//! |---|---|---|
//! | `hello` | | `{protocol, pid, viewport, factories}`; `factories` are the kinds of work `file` takes |
//! | `agents` | | every agent: `{name, state, every_secs, on_work, next_beat, runs, image, grants, open_asks, notes, proposed_notes, messages}` |
//! | `feed` | | what the viewport shows: `{needs_you, feed}` |
//! | `open` | `{address}` | `{text}` for an output or diff, else `{json}` |
//! | `session` | `{address, after?}` | a run's session, live or ended: `{entries, next, more, live, private, from_log}`; the next read's `after` is `next`. See [`crate::heartbeat::session`] |
//! | `answer` | `{ask, answer}` | `{seq}`; the log names the answer's actor `ade`. A proposed note's address takes `keep` or `drop` |
//! | `dismiss` | `{address}` | `{seq}`; puts an ask or a proposed note aside unanswered, or the reports about a run or a piece of work |
//! | `pause`, `resume`, `retire` | `{agent}` | `{seq}`, as the shell's `agent pause`, `agent resume` and `agent retire` |
//! | `run` | `{agent}` | `{seq}`; a sleeping agent's next beat fires now |
//! | `message` | `{agent, message}` | `{seq}`; its next run's prompt ends with the message |
//! | `work` | | every piece of work on the factory line, newest first, with its history and the runs of agents on it |
//! | `file` | `{repo, title, brief?, factory?}` | `{id, address}`; files a piece of work, on the branch checked out in `repo`. `factory` is `software` unless it says `marketing` or `content` |
//! | `chat` | | the coordinator: `{messages, directions, dashboards, thinking}` |
//! | `say` | `{text, project?}` | `{id}`; the coordinator answers in `chat` |
//! | `decide` | `{message, yes}` | `{results}`; does what a message proposes, or not |
//! | `direct` | `{text, repo?, project?}` | `{seq}`; keeps a standing direction |
//! | `end_direction` | `{id}` | `{seq}` |
//! | `keep_dashboard`, `remove_dashboard` | `{message}`, `{name}` | `{seq}` |
//! | `query` | `{queries, repo?, project?}` | `{repos, results}`; each result is `{columns, rows}` or `{error}`. Project 0 is whatever is in none |
//! | `projects` | | `{projects, repos}`: each project is `{id, name, goals, repos, agents}`, and `repos` is every repository known, as `{repo, watched}` |
//! | `save_project` | `{id?, name, goals, repos, agents}` | `{id}`; the whole project. What it takes in leaves any other project |
//! | `remove_project` | `{id}` | `{seq}`; its directions end, and all else stays |
//! | `watch`, `unwatch` | `{repo}` | `{}`; the scout looks through it every day, or no longer |
//! | `mail_...` | | mail, when the daemon was given an [`Extension`] for it: see the `colony-mail` crate. Nothing of it is in the log, so no event tells of it |
//! | `subscribe` | `{after?}` | `{subscribed: true}`, then `{"id", "event": {...}}` for every event after `after` (default: the newest), as it is appended, until the connection closes |
//!
//! A connection that subscribes sends nothing more; open another for requests.

use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use colony_tuple::{Address, EventLog};
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};

use crate::agents::{
    answer_ask, dismiss, leave_message, request_beat, set_state, AgentState, Agents,
};
use crate::viewport::{event_json, read_feed, resolve, Resolved};

/// The version of the protocol above.
pub const PROTOCOL: u32 = 1;

/// Longest request line read. A long letter with what it quotes must fit.
const LINE_MAX: usize = 1024 * 1024;

/// Methods served by something that keeps its own state and stays out of the log.
pub trait Extension: Send + Sync {
    /// What its methods' names start with.
    fn prefix(&self) -> &'static str;
    /// Answers one request.
    fn handle<'a>(
        &'a self,
        method: &'a str,
        params: &'a Value,
    ) -> Pin<Box<dyn Future<Output = Result<Value, String>> + Send + 'a>>;
}

/// How often the scout looks through a repository watched from here.
const DAY_SECS: u64 = 24 * 3600;

/// How often a subscription looks for new events.
const SUBSCRIBE_EVERY: Duration = Duration::from_millis(200);

/// The socket's path.
pub fn socket_path() -> PathBuf {
    crate::events::daemon_pid_path().with_file_name("ade.sock")
}

/// Serve the socket at `path` until the task is dropped. `log_path` is the machine's log.
/// The caller holds the daemon lock, so a socket file already there is stale.
pub async fn serve(
    path: PathBuf,
    log_path: PathBuf,
    extension: Option<Arc<dyn Extension>>,
) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let dir = path.parent().unwrap_or(Path::new("."));
    std::fs::create_dir_all(dir)?;
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
    let _ = std::fs::remove_file(&path);
    let listener = UnixListener::bind(&path)?;
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
    tracing::info!("ADE socket at {}", path.display());
    // SAFETY: geteuid has no preconditions and cannot fail.
    let uid = unsafe { libc::geteuid() };
    loop {
        let (stream, _) = listener.accept().await?;
        if stream.peer_cred().map(|c| c.uid()).ok() != Some(uid) {
            tracing::warn!("ADE socket: refused a peer that is not uid {uid}");
            continue;
        }
        let (log_path, extension) = (log_path.clone(), extension.clone());
        tokio::spawn(async move {
            if let Err(e) = connection(stream, &log_path, extension.as_deref()).await {
                tracing::debug!("ADE socket: connection ended: {e}");
            }
        });
    }
}

async fn connection(
    stream: UnixStream,
    log_path: &Path,
    extension: Option<&dyn Extension>,
) -> std::io::Result<()> {
    let (read, mut write) = stream.into_split();
    let mut lines = BufReader::new(read);
    let mut line = String::new();
    loop {
        line.clear();
        let n = tokio::io::AsyncReadExt::take(&mut lines, LINE_MAX as u64 + 1)
            .read_line(&mut line)
            .await?;
        if n == 0 {
            return Ok(());
        }
        if line.len() > LINE_MAX {
            send(
                &mut write,
                &json!({ "id": null, "error": "request line too long" }),
            )
            .await?;
            return Ok(());
        }
        let request: Value = match serde_json::from_str(line.trim()) {
            Ok(v) => v,
            Err(e) => {
                send(
                    &mut write,
                    &json!({ "id": null, "error": format!("not JSON: {e}") }),
                )
                .await?;
                continue;
            }
        };
        let id = request["id"].clone();
        let method = request["method"].as_str().unwrap_or_default();
        if method == "subscribe" {
            return subscribe(
                &mut write,
                log_path,
                id,
                request["params"]["after"].as_i64(),
            )
            .await;
        }
        if let Some(extension) = extension.filter(|e| method.starts_with(e.prefix())) {
            let reply = match extension.handle(method, &request["params"]).await {
                Ok(result) => json!({ "id": id, "result": result }),
                Err(e) => json!({ "id": id, "error": e }),
            };
            send(&mut write, &reply).await?;
            continue;
        }
        // SQLite calls block: off the async workers.
        let (path, method, params) = (
            log_path.to_path_buf(),
            method.to_string(),
            request["params"].clone(),
        );
        let outcome = tokio::task::spawn_blocking(move || {
            EventLog::open(&path)
                .map_err(|e| e.to_string())
                .and_then(|log| handle(&log, &method, &params))
        })
        .await
        .unwrap_or_else(|e| Err(e.to_string()));
        let reply = match outcome {
            Ok(result) => json!({ "id": id, "result": result }),
            Err(e) => json!({ "id": id, "error": e }),
        };
        send(&mut write, &reply).await?;
    }
}

async fn send(write: &mut (impl AsyncWriteExt + Unpin), value: &Value) -> std::io::Result<()> {
    let mut line = value.to_string();
    line.push('\n');
    write.write_all(line.as_bytes()).await
}

/// Answer one request.
fn handle(log: &EventLog, method: &str, params: &Value) -> Result<Value, String> {
    let text = |key: &str| {
        params[key]
            .as_str()
            .ok_or_else(|| format!("{method} needs a string '{key}'"))
    };
    let number = |key: &str| {
        params[key]
            .as_i64()
            .ok_or_else(|| format!("{method} needs a number '{key}'"))
    };
    // Absent: none was named.
    let project = || match &params["project"] {
        Value::Null => Ok(None),
        id => id
            .as_i64()
            .map(Some)
            .ok_or_else(|| format!("{method} needs a number 'project'")),
    };
    match method {
        "hello" => Ok(json!({
            "protocol": PROTOCOL,
            "factories": crate::factory::Factory::ALL,
            "pid": std::process::id(),
            "viewport": std::fs::read_to_string(crate::viewport::url_file()).ok().map(|u| u.trim().to_string()),
        })),
        "agents" => {
            let agents = Agents::from_log(log)?;
            Ok(Value::Array(
                agents
                    .iter()
                    .map(|a| {
                        json!({
                            "name": a.name,
                            "address": a.address().to_string(),
                            "state": a.state,
                            "every_secs": a.spec.every_secs,
                            "on_work": a.spec.on_work,
                            "next_beat": a.next_beat_ms(),
                            "runs": a.runs,
                            "image": a.spec.image,
                            "grants": a.spec.grants,
                            "open_asks": a.open_asks().map(|q| q.address.clone()).collect::<Vec<_>>(),
                            "notes": a.notes,
                            "proposed_notes": a.proposed.iter().map(|p| json!({"address": p.address, "note": p.question})).collect::<Vec<_>>(),
                            "messages": a.messages,
                        })
                    })
                    .collect(),
            ))
        }
        "feed" => serde_json::to_value(read_feed(log)?).map_err(|e| e.to_string()),
        "open" => {
            let addr: Address = text("address")?
                .parse()
                .map_err(|e: colony_tuple::AddressError| e.to_string())?;
            if !addr.is_local() {
                return Err("only local addresses resolve".to_string());
            }
            match resolve(log, &addr).map_err(|e| e.to_string())? {
                Some(Resolved::Text(t)) => Ok(json!({ "text": t })),
                Some(Resolved::Json(v)) => Ok(json!({ "json": v })),
                None => Err(format!("nothing at {addr}")),
            }
        }
        "session" => {
            let run = text("address")?
                .parse()
                .map_err(|e: colony_tuple::AddressError| e.to_string())?;
            crate::heartbeat::session::read(log, &run, params["after"].as_u64().unwrap_or(0))
        }
        "answer" => {
            let seq = answer_ask(log, "ade", text("ask")?, text("answer")?)?;
            Ok(json!({ "seq": seq }))
        }
        "dismiss" => Ok(json!({ "seq": dismiss(log, "ade", text("address")?)? })),
        "pause" | "resume" | "retire" => {
            let to = match method {
                "pause" => AgentState::Paused,
                "resume" => AgentState::Sleeping,
                _ => AgentState::Retired,
            };
            Ok(json!({ "seq": set_state(log, "ade", text("agent")?, to)? }))
        }
        "run" => Ok(json!({ "seq": request_beat(log, "ade", text("agent")?)? })),
        "message" => Ok(json!({
            "seq": leave_message(log, "ade", text("agent")?, text("message")?)?
        })),
        "work" => crate::factory::list_json(log),
        "file" => {
            let mut filing = crate::factory::Filing::new(text("repo")?, text("title")?);
            filing.brief = params["brief"].as_str().unwrap_or_default().to_string();
            if let Some(factory) = params["factory"].as_str() {
                filing.factory = factory.parse()?;
            }
            let id = crate::factory::file(log, "ade", filing)?;
            Ok(json!({ "id": id, "address": crate::factory::work_address(id).to_string() }))
        }
        "chat" => crate::factory::chat::json(log),
        "say" => {
            Ok(json!({ "id": crate::factory::chat::say(log, "ade", text("text")?, project()?)? }))
        }
        "decide" => {
            let yes = params["yes"]
                .as_bool()
                .ok_or("decide needs a boolean 'yes'")?;
            let results = crate::factory::chat::decide(log, "ade", number("message")?, yes)?;
            Ok(json!({ "results": results }))
        }
        "direct" => Ok(json!({ "seq": crate::factory::chat::direct(
            log, "ade", text("text")?, params["repo"].as_str().map(PathBuf::from), project()?,
        )? })),
        "end_direction" => {
            Ok(json!({ "seq": crate::factory::chat::end_direction(log, "ade", number("id")?)? }))
        }
        "keep_dashboard" => Ok(json!({
            "seq": crate::factory::chat::keep_dashboard(log, "ade", number("message")?)?
        })),
        "remove_dashboard" => Ok(json!({
            "seq": crate::factory::chat::remove_dashboard(log, "ade", text("name")?)?
        })),
        "query" => {
            let queries: Vec<String> = serde_json::from_value(params["queries"].clone())
                .map_err(|_| "query needs a list of strings 'queries'".to_string())?;
            crate::factory::chat::query(log, params["repo"].as_str(), project()?, &queries)
        }
        "projects" => crate::factory::projects::json(log),
        "save_project" => {
            let draft =
                serde_json::from_value(params.clone()).map_err(|e| format!("save_project: {e}"))?;
            Ok(json!({ "id": crate::factory::projects::save(log, "ade", draft)? }))
        }
        "remove_project" => {
            Ok(json!({ "seq": crate::factory::projects::remove(log, "ade", number("id")?)? }))
        }
        "watch" => {
            let filing = crate::factory::Filing::new(text("repo")?, "");
            crate::factory::scout::watch(log, "ade", filing, DAY_SECS)?;
            Ok(json!({}))
        }
        "unwatch" => {
            crate::factory::scout::unwatch(log, "ade", Path::new(text("repo")?))?;
            Ok(json!({}))
        }
        "" => Err("missing method".to_string()),
        other => Err(format!("unknown method '{other}'")),
    }
}

/// Stream every event after `after` (default: the newest now) until the peer goes.
async fn subscribe(
    write: &mut (impl AsyncWriteExt + Unpin),
    log_path: &Path,
    id: Value,
    after: Option<i64>,
) -> std::io::Result<()> {
    let mut log = EventLog::open(log_path).map_err(std::io::Error::other)?;
    let mut seq = match after {
        Some(seq) => seq,
        None => log
            .last(1)
            .map_err(std::io::Error::other)?
            .first()
            .map_or(0, |e| e.seq),
    };
    send(
        write,
        &json!({ "id": id, "result": { "subscribed": true, "after": seq } }),
    )
    .await?;
    loop {
        // SQLite calls block: the log goes to a blocking thread and back each poll.
        let (back, page) = tokio::task::spawn_blocking(move || {
            let page = log.after(seq, 500);
            (log, page)
        })
        .await
        .map_err(std::io::Error::other)?;
        log = back;
        let page = page.map_err(std::io::Error::other)?;
        for ev in &page {
            send(write, &json!({ "id": id, "event": event_json(ev) })).await?;
            seq = ev.seq;
        }
        if page.is_empty() {
            tokio::time::sleep(SUBSCRIBE_EVERY).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requests_name_a_known_method_and_their_params() {
        let dir = tempfile::tempdir().unwrap();
        let log = EventLog::open(&dir.path().join("m.db")).unwrap();
        assert_eq!(handle(&log, "agents", &Value::Null).unwrap(), json!([]));
        assert_eq!(
            handle(&log, "hello", &Value::Null).unwrap()["protocol"],
            PROTOCOL
        );
        assert!(handle(&log, "nope", &Value::Null)
            .unwrap_err()
            .contains("unknown method"));
        for method in ["pause", "resume", "retire", "run", "message"] {
            assert_eq!(
                handle(&log, method, &json!({"agent": "x", "message": "hi"})).unwrap_err(),
                "no agent named x"
            );
        }
        assert!(handle(&log, "run", &json!({}))
            .unwrap_err()
            .contains("needs a string 'agent'"));
        let not_a_run = json!({"address": "colony://local/agent/a"});
        assert!(handle(&log, "session", &not_a_run)
            .unwrap_err()
            .contains("is not a run"));
        assert!(handle(&log, "open", &json!({}))
            .unwrap_err()
            .contains("'address'"));
        assert!(
            handle(&log, "open", &json!({"address": "colony://box/event/1"}))
                .unwrap_err()
                .contains("only local")
        );
        assert!(handle(
            &log,
            "answer",
            &json!({"ask": "colony://local/agent/a/run/1/ask/1", "answer": "y"})
        )
        .unwrap_err()
        .contains("no agent named a"));
    }
}
