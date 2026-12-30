//! What a dashboard counts: the factory's history as three small tables, made from the log.
//!
//! The coordinator writes the queries and the daemon runs them, so a figure on a dashboard
//! comes from the log and never from a model. A query can only read these tables.

use std::collections::HashMap;
use std::path::Path;
use std::time::{Duration, Instant};

use colony_tuple::{EventLog, Scope};
use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
use rusqlite::limits::Limit;
use rusqlite::types::ValueRef;
use rusqlite::{params, Connection};
use serde_json::{json, Value};

use super::projects::{Project, NO_PROJECT};
use super::{State, Work, WORK_MOVED, WORK_RELEASED, WORK_STARTED};
use crate::heartbeat::{HEARTBEAT_ANSWERED, HEARTBEAT_FIRED};

/// Longest query, most rows one returns, and longest it may take.
pub(super) const SQL_MAX: usize = 4000;
const ROWS_MAX: usize = 100;
const TIME_MAX: Duration = Duration::from_secs(1);
/// Longest value a query may make, and most text it returns, in bytes.
const VALUE_MAX: i32 = 64 * 1024;
const RESULT_MAX: usize = 256 * 1024;

const TABLES: &str = "
CREATE TABLE work(id INTEGER, title TEXT, repo TEXT, factory TEXT, source TEXT, state TEXT,
    filed_at INTEGER, ended_at INTEGER, fails INTEGER, project TEXT);
CREATE TABLE steps(work INTEGER, repo TEXT, state TEXT, started_at INTEGER, seconds INTEGER, failed INTEGER,
    project TEXT);
CREATE TABLE runs(agent TEXT, work INTEGER, repo TEXT, started_at INTEGER, seconds INTEGER,
    tokens INTEGER, outcome TEXT, project TEXT);
";

/// A repository's short name.
// ponytail: two repositories with one name count as one; add the parent directory if that happens.
pub(super) fn short(repo: &Path) -> String {
    repo.file_name()
        .map_or_else(String::new, |n| n.to_string_lossy().into_owned())
}

/// A state's name as the tables and `state.json` have it: `plan_gate`.
fn state_name(state: State) -> String {
    state.to_string().replace(' ', "_")
}

/// What a dashboard is narrowed to.
#[derive(Debug, Clone, Copy, Default)]
pub(super) struct Only<'a> {
    /// A repository, by its short name.
    pub repo: Option<&'a str>,
    /// A project, or [`NO_PROJECT`].
    pub project: Option<i64>,
}

impl Only<'_> {
    /// Whether what is in `project` is counted.
    pub fn in_project(self, project: Option<&Project>) -> bool {
        self.project
            .map_or(true, |id| project.map_or(NO_PROJECT, |p| p.id) == id)
    }
}

/// Fill the tables, for one repository or for all, and for one project or for all.
pub(super) fn fill(
    db: &mut Connection,
    log: &EventLog,
    work: &Work,
    only: Only<'_>,
) -> Result<(), String> {
    let tx = db.transaction().map_err(|e| e.to_string())?;
    tx.execute_batch(TABLES).map_err(|e| e.to_string())?;
    let wanted = |repo: Option<&str>| only.repo.is_none() || only.repo == repo;
    let now = chrono::Utc::now().timestamp_millis();
    for item in work.iter() {
        let repo = short(&item.filing.repo);
        let project = work.project_of(&item.filing.repo);
        if !wanted(Some(&repo)) || !only.in_project(project) {
            continue;
        }
        let project = project.map(|p| p.name.as_str());
        let over = |s: State| matches!(s, State::Merged | State::Dropped);
        let first = item.history.first().map_or(0, |s| s.at);
        let end = item
            .history
            .last()
            .filter(|s| over(s.state))
            .map(|s| s.at / 1000);
        let fails = item.history.iter().filter(|s| s.failed).count();
        tx.execute(
            "INSERT INTO work VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
            params![
                item.id,
                item.filing.title,
                repo,
                item.filing.factory.name(),
                item.filing.source,
                state_name(item.state),
                first / 1000,
                end,
                fails,
                project
            ],
        )
        .map_err(|e| e.to_string())?;
        for (n, step) in item.history.iter().enumerate() {
            if over(step.state) {
                continue;
            }
            let next = item.history.get(n + 1);
            tx.execute(
                "INSERT INTO steps VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                params![
                    item.id,
                    repo,
                    state_name(step.state),
                    step.at / 1000,
                    (next.map_or(now, |s| s.at) - step.at) / 1000,
                    next.is_some_and(|s| s.failed),
                    project
                ],
            )
            .map_err(|e| e.to_string())?;
        }
    }

    // A station does one piece of work at a time, so a run is for what its station last took up.
    let mut on: HashMap<String, u64> = HashMap::new();
    let mut fired: HashMap<String, i64> = HashMap::new();
    let mut last = 0;
    loop {
        let page = log.after(last, 1000).map_err(|e| e.to_string())?;
        let Some(tail) = page.last() else { break };
        last = tail.seq;
        for ev in &page {
            if !matches!(
                ev.kind.as_str(),
                WORK_STARTED | WORK_MOVED | WORK_RELEASED | HEARTBEAT_FIRED | HEARTBEAT_ANSWERED
            ) {
                continue;
            }
            let scope = ev
                .subject
                .as_deref()
                .and_then(|s| s.parse::<colony_tuple::Address>().ok())
                .map(|a| a.scope);
            match (ev.kind.as_str(), scope) {
                (WORK_STARTED, Some(Scope::Work(id))) => {
                    let agent = ev.data["agent"].as_str().unwrap_or_default();
                    on.insert(agent.to_string(), id);
                }
                (WORK_MOVED | WORK_RELEASED, Some(Scope::Work(id))) => on.retain(|_, w| *w != id),
                (HEARTBEAT_FIRED, Some(Scope::Run { agent, .. })) => {
                    fired.insert(agent, ev.at_ms);
                }
                (HEARTBEAT_ANSWERED, Some(Scope::Run { agent, .. })) => {
                    let Some(start) = fired.remove(&agent) else {
                        continue;
                    };
                    let item = on.get(&agent).and_then(|id| work.get(*id));
                    let repo = item.map(|i| short(&i.filing.repo));
                    // A station's run is its work's; any other is its agent's own.
                    let project = match item {
                        Some(i) => work.project_of(&i.filing.repo),
                        None => work.project_of_agent(&agent),
                    };
                    if !wanted(repo.as_deref()) || !only.in_project(project) {
                        continue;
                    }
                    tx.execute(
                        "INSERT INTO runs VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                        params![
                            agent,
                            item.map(|i| i.id),
                            repo,
                            start / 1000,
                            (ev.at_ms - start) / 1000,
                            ev.data["tokens"].as_u64().unwrap_or(0),
                            ev.data["outcome"].as_str(),
                            project.map(|p| p.name.as_str())
                        ],
                    )
                    .map_err(|e| e.to_string())?;
                }
                _ => {}
            }
        }
    }
    tx.commit().map_err(|e| e.to_string())
}

/// Run each query over the tables. One that fails says why and leaves the others.
pub(super) fn query(
    log: &EventLog,
    work: &Work,
    only: Only<'_>,
    queries: &[String],
) -> Result<Vec<Value>, String> {
    let mut db = Connection::open_in_memory().map_err(|e| e.to_string())?;
    fill(&mut db, log, work, only)?;
    db.set_limit(Limit::SQLITE_LIMIT_LENGTH, VALUE_MAX);
    db.set_limit(Limit::SQLITE_LIMIT_COLUMN, 32);
    // The queries are a model's: reading these tables is all they may do.
    db.authorizer(Some(|ctx: AuthContext<'_>| match ctx.action {
        AuthAction::Select
        | AuthAction::Read { .. }
        | AuthAction::Function { .. }
        | AuthAction::Recursive => Authorization::Allow,
        _ => Authorization::Deny,
    }));
    Ok(queries
        .iter()
        .map(|sql| rows(&db, sql).unwrap_or_else(|why| json!({ "error": why })))
        .collect())
}

fn rows(db: &Connection, sql: &str) -> Result<Value, String> {
    if sql.chars().count() > SQL_MAX {
        return Err(format!("the query is longer than {SQL_MAX} characters"));
    }
    let until = Instant::now() + TIME_MAX;
    db.progress_handler(1000, Some(move || Instant::now() > until));
    let mut query = db.prepare(sql).map_err(|e| e.to_string())?;
    let columns: Vec<String> = query
        .column_names()
        .iter()
        .map(ToString::to_string)
        .collect();
    let mut found = query.query([]).map_err(|e| e.to_string())?;
    let mut rows = Vec::new();
    let mut size = 0;
    while let Some(row) = found.next().map_err(|e| e.to_string())? {
        if rows.len() == ROWS_MAX {
            break;
        }
        let cells = (0..columns.len()).map(|n| match row.get_ref(n) {
            Ok(ValueRef::Integer(i)) => json!(i),
            Ok(ValueRef::Real(f)) => json!(f),
            Ok(ValueRef::Text(t)) => {
                size += t.len();
                json!(String::from_utf8_lossy(t))
            }
            _ => Value::Null,
        });
        rows.push(Value::Array(cells.collect()));
        if size > RESULT_MAX {
            return Err(format!("the result is larger than {RESULT_MAX} bytes"));
        }
        if Instant::now() > until {
            return Err("the query took too long".to_string());
        }
    }
    Ok(json!({ "columns": columns, "rows": rows }))
}
