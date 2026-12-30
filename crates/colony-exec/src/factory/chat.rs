//! The coordinator: you say what you want or ask how things stand, and an agent that can see
//! the whole factory answers.
//!
//! Each of its turns is a job in a container that holds a copy of the factory's state. It
//! hands back one JSON file, and the daemon checks every part of it. On its own it only
//! answers, stages work (which waits for you anyway) and draws dashboards, whose figures the
//! daemon counts (`facts`). Anything else is a list of actions that happen when you say
//! yes. Plans and merges are not among them: those questions are only ever yours.

use std::path::{Path, PathBuf};
use std::sync::Mutex;

use colony_tuple::{Address, Event, EventLog, Scope};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use super::line::{cut, hosts, job, COORDINATOR};
use super::{
    facts, file, work_dir, Export, Filing, Item, State, Work, DROP, RETRY, REVISE, START, TITLE_MAX,
};

/// Event: you or the coordinator said something. Data: a [`Said`].
pub const CHAT_POSTED: &str = "ChatPosted";
/// Event: you answered a list of actions. Data: `{message, yes, results}`.
pub const PROPOSAL_ANSWERED: &str = "ProposalAnswered";
/// Event: a standing direction holds from now on. Data: `{text, repo, project?}`.
pub const DIRECTION_KEPT: &str = "DirectionKept";
/// Event: it no longer does. Data: `{id}`, the event that kept it.
pub const DIRECTION_ENDED: &str = "DirectionEnded";
/// Event: you said what the line does first. Data: `{work: [..]}`.
pub const WORK_RANKED: &str = "WorkRanked";
/// Event: you kept a dashboard, in place of one with its name. Data: a [`Dashboard`].
pub const DASHBOARD_KEPT: &str = "DashboardKept";
/// Event: you removed it. Data: `{name}`.
pub const DASHBOARD_REMOVED: &str = "DashboardRemoved";

/// Longest message, and how many the coordinator is given.
const SAY_MAX: usize = 4000;
const REPLY_MAX: usize = 8000;
const RECALL: usize = 30;
/// Most messages the ADE is sent.
const SHOWN: usize = 200;
/// Most of each thing one reply holds.
const STAGE_MAX: usize = 5;
const ACTIONS_MAX: usize = 12;
const BLOCKS_MAX: usize = 12;
const DIRECTION_MAX: usize = 500;
/// Most of a brief shown with the action that starts it.
const DETAIL_MAX: usize = 1000;

/// What one message holds.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Said {
    /// You said it, and not the coordinator.
    pub you: bool,
    pub text: String,
    /// The project you were in when you said it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    project: Option<i64>,
    /// The last of your messages it answers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    answers: Option<i64>,
    /// The work it staged.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    staged: Vec<u64>,
    /// What happens if you say yes.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    actions: Vec<Proposed>,
    /// Work whose question it puts in front of you.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    show: Vec<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    dashboard: Option<Dashboard>,
    /// What the daemon left out of the reply, and why.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    notes: Vec<String>,
}

/// One action and the daemon's own words for it, so what you say yes to is what is done.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct Proposed {
    text: String,
    /// What starting work hands to the planner. The coordinator or the scout wrote it, from
    /// text others may have written, so you see it before you say yes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    detail: Option<String>,
    action: Action,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "do", rename_all = "snake_case")]
enum Action {
    Start {
        work: u64,
    },
    Retry {
        work: u64,
    },
    Drop {
        work: u64,
    },
    Revise {
        work: u64,
        what: String,
    },
    Scout {
        repo: PathBuf,
    },
    Order {
        work: Vec<u64>,
    },
    Direct {
        text: String,
        #[serde(default)]
        repo: Option<PathBuf>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        project: Option<i64>,
    },
    EndDirection {
        id: i64,
    },
}

/// A message in the log.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Message {
    /// Its event.
    pub id: i64,
    /// Unix ms.
    pub at: i64,
    #[serde(flatten)]
    pub said: Said,
    /// Your answer to its actions, and what came of each.
    yes: Option<bool>,
    results: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Direction {
    pub id: i64,
    pub text: String,
    /// `None`: every repository.
    pub repo: Option<PathBuf>,
    /// The project it is for. `None`: every one.
    pub project: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Dashboard {
    pub name: String,
    /// What it covers, in words.
    #[serde(default)]
    pub span: String,
    pub blocks: Vec<Block>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Block {
    pub title: String,
    pub kind: Kind,
    /// What its figures are, when they are not counts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unit: Option<Unit>,
    /// One SELECT over the tables in `facts`.
    pub sql: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    Number,
    Bars,
    Table,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Unit {
    Seconds,
    Percent,
}

/// The conversation and what came of it, folded from the log.
#[derive(Debug, Default)]
pub struct Chat {
    messages: Vec<Message>,
    directions: Vec<Direction>,
    dashboards: Vec<Dashboard>,
    /// What the line does first.
    pub(super) order: Vec<u64>,
}

impl Chat {
    /// Fold one event in. `false`: it is not one of the chat's.
    pub(super) fn apply(&mut self, ev: &Event) -> bool {
        match ev.kind.as_str() {
            CHAT_POSTED => {
                if let Ok(said) = serde_json::from_value(ev.data.clone()) {
                    self.messages.push(Message {
                        id: ev.seq,
                        at: ev.at_ms,
                        said,
                        yes: None,
                        results: Vec::new(),
                    });
                }
            }
            PROPOSAL_ANSWERED => {
                let id = ev.data["message"].as_i64();
                let message = self.messages.iter_mut().find(|m| Some(m.id) == id);
                if let Some(message) = message.filter(|m| m.yes.is_none()) {
                    message.yes = ev.data["yes"].as_bool();
                    message.results =
                        serde_json::from_value(ev.data["results"].clone()).unwrap_or_default();
                }
            }
            DIRECTION_KEPT => self.directions.push(Direction {
                id: ev.seq,
                text: ev.data["text"].as_str().unwrap_or_default().to_string(),
                repo: ev.data["repo"].as_str().map(PathBuf::from),
                project: ev.data["project"].as_i64(),
            }),
            DIRECTION_ENDED => {
                let id = ev.data["id"].as_i64();
                self.directions.retain(|d| Some(d.id) != id);
            }
            WORK_RANKED => {
                self.order = serde_json::from_value(ev.data["work"].clone()).unwrap_or_default();
            }
            DASHBOARD_KEPT => {
                if let Ok(kept) = serde_json::from_value::<Dashboard>(ev.data.clone()) {
                    match self.dashboards.iter_mut().find(|d| d.name == kept.name) {
                        Some(old) => *old = kept,
                        None => self.dashboards.push(kept),
                    }
                }
            }
            DASHBOARD_REMOVED => {
                let name = ev.data["name"].as_str();
                self.dashboards.retain(|d| Some(d.name.as_str()) != name);
            }
            _ => return false,
        }
        true
    }

    /// The project your message `id` was said in.
    fn project_at(&self, id: i64) -> Option<i64> {
        self.messages.iter().find(|m| m.id == id)?.said.project
    }

    /// The last of your messages, if the coordinator has not answered it.
    pub(super) fn waiting(&self) -> Option<i64> {
        let last = self.messages.iter().rfind(|m| m.said.you)?.id;
        let answered = self.messages.iter().filter_map(|m| m.said.answers).max();
        (Some(last) > answered).then_some(last)
    }

    /// A project was deleted, and its directions end with it.
    pub(super) fn project_removed(&mut self, id: i64) {
        self.directions.retain(|d| d.project != Some(id));
    }

    /// The standing directions for a project's own agents: its own, and those for everything.
    pub(super) fn directions_for_agents(&self, project: i64) -> String {
        self.directions
            .iter()
            .filter(|d| d.repo.is_none() && d.project.map_or(true, |p| p == project))
            .map(|d| format!("- {}\n", d.text))
            .collect()
    }

    /// The standing directions for a repository in `project`, as a part of a station's brief.
    pub(super) fn directions(&self, repo: &Path, project: Option<i64>) -> String {
        let lines: String = self
            .directions
            .iter()
            .filter(|d| d.repo.as_deref().map_or(true, |r| r == repo))
            .filter(|d| d.project.is_none() || d.project == project)
            .map(|d| format!("- {}\n", d.text))
            .collect();
        if lines.is_empty() {
            return lines;
        }
        format!("\n# Standing directions from the person\n\n{lines}")
    }
}

// ---------------------------------------------------------------------------
// What you do
// ---------------------------------------------------------------------------

/// Say something to the coordinator, from within a project if you are in one. Returns the
/// message's id.
pub fn say(log: &EventLog, actor: &str, text: &str, project: Option<i64>) -> Result<i64, String> {
    let text = text.trim();
    if text.is_empty() {
        return Err("the message is empty".to_string());
    }
    if text.chars().count() > SAY_MAX {
        return Err(format!("the message is longer than {SAY_MAX} characters"));
    }
    if let Some(id) = project {
        Work::from_log(log)?.project(id)?;
    }
    let said = Said {
        you: true,
        text: text.to_string(),
        project,
        ..Said::default()
    };
    append(log, actor, CHAT_POSTED, &said)
}

/// Answer the actions a message proposes. On yes, each is done now, as you. Returns what
/// came of each.
pub fn decide(log: &EventLog, actor: &str, id: i64, yes: bool) -> Result<Vec<String>, String> {
    // Two yeses at once would do everything twice. Only the daemon calls this.
    static ONE_AT_A_TIME: Mutex<()> = Mutex::new(());
    let _held = ONE_AT_A_TIME
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let work = Work::from_log(log)?;
    let message = work
        .chat
        .messages
        .iter()
        .find(|m| m.id == id && !m.said.actions.is_empty())
        .ok_or_else(|| format!("message {id} proposes nothing"))?;
    if message.yes.is_some() {
        return Err("that is already answered".to_string());
    }
    let mut results = Vec::new();
    if yes {
        for Proposed { text, action, .. } in &message.said.actions {
            // Each sees what the one before it did.
            let done = Work::from_log(log).and_then(|work| action.run(log, actor, &work));
            results.push(match done {
                Ok(_) => format!("Done: {text}"),
                Err(why) => format!("Not done: {text}. {why}"),
            });
        }
    }
    let data = json!({ "message": id, "yes": yes, "results": results });
    append(log, actor, PROPOSAL_ANSWERED, &data)?;
    Ok(results)
}

/// Keep a standing direction you wrote yourself: for a repository, for a project, or for
/// everything.
pub fn direct(
    log: &EventLog,
    actor: &str,
    text: &str,
    repo: Option<PathBuf>,
    project: Option<i64>,
) -> Result<i64, String> {
    let work = Work::from_log(log)?;
    let text = text.to_string();
    let direction = Action::Direct {
        text,
        repo,
        project,
    };
    direction.propose(&work)?.action.run(log, actor, &work)
}

/// End a standing direction.
pub fn end_direction(log: &EventLog, actor: &str, id: i64) -> Result<i64, String> {
    let work = Work::from_log(log)?;
    if !work.chat.directions.iter().any(|d| d.id == id) {
        return Err(format!("no standing direction {id}"));
    }
    append(log, actor, DIRECTION_ENDED, &json!({ "id": id }))
}

/// Keep the dashboard a message holds.
pub fn keep_dashboard(log: &EventLog, actor: &str, message: i64) -> Result<i64, String> {
    let work = Work::from_log(log)?;
    let dashboard = work
        .chat
        .messages
        .iter()
        .find(|m| m.id == message)
        .and_then(|m| m.said.dashboard.as_ref())
        .ok_or_else(|| format!("message {message} holds no dashboard"))?;
    append(log, actor, DASHBOARD_KEPT, dashboard)
}

/// Remove a kept dashboard.
pub fn remove_dashboard(log: &EventLog, actor: &str, name: &str) -> Result<i64, String> {
    let work = Work::from_log(log)?;
    if !work.chat.dashboards.iter().any(|d| d.name == name) {
        return Err(format!("no dashboard named {name}"));
    }
    append(log, actor, DASHBOARD_REMOVED, &json!({ "name": name }))
}

/// The conversation as the ADE socket sends it.
pub fn json(log: &EventLog) -> Result<Value, String> {
    let chat = Work::from_log(log)?.chat;
    let from = chat.messages.len().saturating_sub(SHOWN);
    Ok(json!({
        "messages": &chat.messages[from..],
        "directions": chat.directions,
        "dashboards": chat.dashboards,
        "thinking": chat.waiting().is_some(),
    }))
}

/// Run a dashboard's queries, over one repository (by its short name) or all, of one project
/// ([`super::projects::NO_PROJECT`]: of none) or all.
pub fn query(
    log: &EventLog,
    repo: Option<&str>,
    project: Option<i64>,
    queries: &[String],
) -> Result<Value, String> {
    if queries.len() > BLOCKS_MAX {
        return Err(format!("more than {BLOCKS_MAX} queries"));
    }
    let work = Work::from_log(log)?;
    let only = facts::Only { repo, project };
    let mut repos = repos(&work);
    repos.retain(|r| only.in_project(work.project_of(r)));
    let repos: Vec<String> = repos.iter().map(|r| facts::short(r)).collect();
    let results = facts::query(log, &work, only, queries)?;
    Ok(json!({ "repos": repos, "results": results }))
}

fn append(log: &EventLog, actor: &str, kind: &str, data: &impl Serialize) -> Result<i64, String> {
    let data = serde_json::to_value(data).map_err(|e| e.to_string())?;
    log.append(actor, kind, None, None, data)
        .map_err(|e| e.to_string())
}

/// Every repository the factory knows: it worked there, looks for work there, or you put it in
/// a project.
pub(super) fn repos(work: &Work) -> Vec<PathBuf> {
    let mut all: Vec<PathBuf> = work.iter().map(|i| i.filing.repo.clone()).collect();
    all.extend(work.watches.keys().cloned());
    all.extend(work.projects.iter().flat_map(|p| p.repos.iter().cloned()));
    all.sort();
    all.dedup();
    all
}

/// The known repository a path or a short name means.
fn known(work: &Work, named: &Path) -> Result<PathBuf, String> {
    let all = repos(work);
    if let Some(repo) = all.iter().find(|r| *r == named) {
        return Ok(repo.clone());
    }
    let mut like = all
        .iter()
        .filter(|r| r.file_name() == Some(named.as_os_str()));
    match (like.next(), like.next()) {
        (Some(repo), None) => Ok(repo.clone()),
        _ => Err(format!(
            "the factory has not worked in {} before",
            named.display()
        )),
    }
}

// ---------------------------------------------------------------------------
// Actions
// ---------------------------------------------------------------------------

impl Action {
    /// Check it against the line as it is, and put it into words.
    fn propose(mut self, work: &Work) -> Result<Proposed, String> {
        let waiting = |id: u64, stuck_only: Option<State>| {
            let item = work
                .get(id)
                .ok_or_else(|| format!("there is no work {id}"))?;
            let fits = match stuck_only {
                Some(state) => item.state == state,
                None => matches!(item.state, State::Staged | State::Stuck),
            };
            // Also keeps it from the two questions that are only yours.
            fits.then_some(item)
                .ok_or_else(|| format!("#{id} is at {}", item.state))
        };
        let name = |item: &Item| format!("#{} {}", item.id, item.filing.title);
        let text = match &mut self {
            Self::Start { work: id } => {
                format!("Start {}", name(waiting(*id, Some(State::Staged))?))
            }
            Self::Retry { work: id } => {
                format!("Try {} again", name(waiting(*id, Some(State::Stuck))?))
            }
            Self::Drop { work: id } => format!("Drop {}", name(waiting(*id, None)?)),
            Self::Revise { work: id, what } => {
                let item = waiting(*id, None)?;
                *what = what.trim().to_string();
                if what.is_empty() || what.chars().count() > crate::agents::ANSWER_MAX {
                    return Err("the change is empty or too long".to_string());
                }
                format!("Send {} to the planner with: {what}", name(item))
            }
            Self::Scout { repo } => {
                *repo = known(work, repo)?;
                if !work.watches.contains_key(repo) {
                    return Err(format!("{} has no scout", facts::short(repo)));
                }
                format!("Look for work in {} now", facts::short(repo))
            }
            Self::Order { work: ids } => {
                let open = |id: &u64| {
                    work.get(*id)
                        .is_some_and(|i| !matches!(i.state, State::Merged | State::Dropped))
                };
                if ids.is_empty() || !ids.iter().all(open) {
                    return Err("the order names no work, or work that is not open".to_string());
                }
                let names: Vec<String> =
                    ids.iter().filter_map(|i| work.get(*i)).map(name).collect();
                format!("Do first: {}", names.join(", then "))
            }
            Self::Direct {
                text,
                repo,
                project,
            } => {
                *text = text.split_whitespace().collect::<Vec<_>>().join(" ");
                if text.is_empty() || text.chars().count() > DIRECTION_MAX {
                    return Err("the direction is empty or too long".to_string());
                }
                let place = match (repo, *project) {
                    // A repository is the narrower of the two.
                    (Some(named), _) => {
                        *named = known(work, named)?;
                        *project = None;
                        format!(" in {}", facts::short(named))
                    }
                    (None, Some(id)) => format!(" for the project {}", work.project(id)?.name),
                    (None, None) => String::new(),
                };
                format!("Standing direction{place}: {text}")
            }
            Self::EndDirection { id } => {
                let direction = work.chat.directions.iter().find(|d| d.id == *id);
                let direction = direction.ok_or_else(|| format!("no standing direction {id}"))?;
                format!("End the direction: {}", direction.text)
            }
        };
        let detail = match &self {
            Self::Start { work: id } => work.get(*id).map(|item| {
                let Filing {
                    repo,
                    brief,
                    factory,
                    ..
                } = &item.filing;
                let left = brief.chars().count().saturating_sub(DETAIL_MAX);
                let mut shown: String = brief.chars().take(DETAIL_MAX).collect();
                if left > 0 {
                    shown.push_str(&format!("… and {left} more characters, in its details"));
                }
                let place = facts::short(repo);
                let writing = if factory.writes() {
                    format!("For the {} factory. ", factory.name())
                } else {
                    String::new()
                };
                format!(
                    "{writing}In {place}. {} Brief: {shown}",
                    hosts(&item.filing)
                )
            }),
            _ => None,
        };
        Ok(Proposed {
            text,
            detail,
            action: self,
        })
    }

    /// Do it, as whoever said yes.
    fn run(&self, log: &EventLog, actor: &str, work: &Work) -> Result<i64, String> {
        // The line may have moved on since it was proposed.
        self.clone().propose(work)?;
        let answer = |id: u64, answer: &str| {
            let ask = work.get(id).and_then(Item::open_ask);
            let ask = ask.ok_or_else(|| format!("#{id} is not waiting on you"))?;
            // A question that takes words would read "drop" as what to change, and start the work.
            let word = answer.split(':').next().unwrap_or_default();
            if !ask.options.iter().any(|o| o == word) {
                return Err(format!("#{id} is asking for your words"));
            }
            let address: Address = ask.address.parse().map_err(|_| "bad address".to_string())?;
            super::answer(log, actor, id, &address, answer)
        };
        match self {
            Self::Start { work } => answer(*work, START),
            Self::Retry { work } => answer(*work, RETRY),
            Self::Drop { work } => answer(*work, DROP),
            Self::Revise { work, what } => answer(*work, &format!("{REVISE}: {what}")),
            Self::Scout { repo } => append(
                log,
                actor,
                super::scout::SCOUT_REQUESTED,
                &json!({ "repo": repo }),
            ),
            Self::Order { work } => append(log, actor, WORK_RANKED, &json!({ "work": work })),
            Self::Direct {
                text,
                repo,
                project,
            } => {
                let mut data = json!({ "text": text, "repo": repo });
                if let Some(id) = project {
                    data["project"] = json!(id);
                }
                append(log, actor, DIRECTION_KEPT, &data)
            }
            Self::EndDirection { id } => append(log, actor, DIRECTION_ENDED, &json!({ "id": id })),
        }
    }
}

// ---------------------------------------------------------------------------
// The coordinator's turn
// ---------------------------------------------------------------------------

/// `.factory/reply.json`.
#[derive(Debug, Deserialize)]
struct Reply {
    say: String,
    #[serde(default)]
    stage: Vec<Stage>,
    /// Each is read on its own, so one that makes no sense does not lose the rest.
    #[serde(default, rename = "do")]
    actions: Vec<Value>,
    #[serde(default)]
    show: Vec<u64>,
    #[serde(default)]
    dashboard: Option<Value>,
}

#[derive(Debug, Deserialize)]
struct Stage {
    title: String,
    #[serde(default)]
    brief: String,
    #[serde(default)]
    repo: PathBuf,
    /// A name, not a [`Factory`], so that a wrong one costs only this entry.
    #[serde(default)]
    factory: Option<String>,
    #[serde(default)]
    start: bool,
}

/// Answer your messages up to `upto`. Whatever goes wrong is said in the chat.
pub(super) fn respond(log: &EventLog, upto: i64) -> Result<(), String> {
    match turn(log, upto) {
        Ok(said) => post(log, upto, said),
        Err(why) => failed(log, upto, &why),
    }
}

pub(super) fn failed(log: &EventLog, upto: i64, why: &str) -> Result<(), String> {
    let said = Said {
        text: format!("I could not answer: {}", cut(why, 600)),
        ..Said::default()
    };
    post(log, upto, said)
}

fn post(log: &EventLog, upto: i64, said: Said) -> Result<(), String> {
    let said = Said {
        answers: Some(upto),
        ..said
    };
    append(log, COORDINATOR.agent, CHAT_POSTED, &said).map(|_| ())
}

fn turn(log: &EventLog, upto: i64) -> Result<Said, String> {
    let work = Work::from_log(log)?;
    let dir = Export(work_dir().join("chat-export"));
    snapshot(log, &work, &dir.0)?;
    let filing = Filing {
        image: crate::sandbox::DEFAULT_IMAGE.to_string(),
        ..Filing::new("", "")
    };
    let brief = brief(&work, upto);
    let read = [".factory/reply.json"];
    let done = job(log, &filing, &COORDINATOR, &dir, brief, &read, false)?;
    let Some(reply) = done.files.first().and_then(Option::as_deref) else {
        // It answered in words and wrote no file: the words are still an answer.
        let text = done.text.trim();
        return if text.is_empty() {
            Err("the coordinator said nothing".to_string())
        } else {
            Ok(Said {
                text: cut(text, REPLY_MAX),
                ..Said::default()
            })
        };
    };
    let reply = serde_json::from_str(reply)
        .map_err(|e| format!("the coordinator's reply is not usable: {e}"))?;
    accept(log, reply, upto)
}

/// Stage what the reply stages, and keep of the rest what stands.
fn accept(log: &EventLog, reply: Reply, upto: i64) -> Result<Said, String> {
    let mut said = Said {
        text: cut(reply.say.trim(), REPLY_MAX),
        ..Said::default()
    };
    let mut work = Work::from_log(log)?;
    let mut starts = Vec::new();
    for stage in reply.stage.into_iter().take(STAGE_MAX) {
        let title: String = stage.title.chars().take(TITLE_MAX).collect();
        let filed = known(&work, &stage.repo).and_then(|repo| {
            let factory = stage.factory.as_deref().map(str::parse).transpose()?;
            let filing = Filing {
                factory: factory.unwrap_or_default(),
                brief: stage.brief,
                source: Some(format!("chat@{upto}")),
                ..Filing::new(repo, title.as_str())
            };
            file(log, COORDINATOR.agent, filing)
        });
        match filed {
            Ok(id) => {
                said.staged.push(id);
                if stage.start {
                    starts.push(Ok(Action::Start { work: id }));
                }
            }
            Err(why) => said.notes.push(format!("Not staged: {title}. {why}")),
        }
    }
    work = Work::from_log(log)?;
    // The project you were in when you said what this answers.
    let project = work.chat.project_at(upto);
    let asked = reply.actions.into_iter().map(|mut value| {
        // Said in a project, a direction is for that project unless the reply says otherwise.
        if value["do"] == "direct" && value.get("repo").is_none() && value.get("project").is_none()
        {
            if let Some(id) = project {
                value["project"] = json!(id);
            }
        }
        serde_json::from_value::<Action>(value.clone())
            .map_err(|_| format!("no such action: {}", cut(&value.to_string(), 200)))
    });
    for action in starts.into_iter().chain(asked).take(ACTIONS_MAX) {
        match action.and_then(|a| a.propose(&work)) {
            Ok(proposed) if said.actions.contains(&proposed) => {}
            Ok(proposed) => said.actions.push(proposed),
            Err(why) => said.notes.push(format!("Left out an action: {why}")),
        }
    }
    said.show = reply.show;
    said.show.retain(|id| {
        work.get(*id).is_some_and(|i| {
            matches!(
                i.state,
                State::Staged | State::PlanGate | State::MergeGate | State::Stuck
            )
        })
    });
    if let Some(value) = reply.dashboard {
        match serde_json::from_value::<Dashboard>(value) {
            Ok(d) if (1..=BLOCKS_MAX).contains(&d.blocks.len()) && !d.name.trim().is_empty() => {
                said.dashboard = Some(Dashboard {
                    name: d.name.trim().chars().take(60).collect(),
                    ..d
                });
            }
            Ok(_) => said.notes.push(format!(
                "The dashboard needs a name and 1 to {BLOCKS_MAX} blocks"
            )),
            Err(e) => said
                .notes
                .push(format!("The dashboard was not usable: {e}")),
        }
    }
    Ok(said)
}

/// Write the factory's state out for the coordinator to look through.
fn snapshot(log: &EventLog, work: &Work, dir: &Path) -> Result<(), String> {
    let io = |e: std::io::Error| format!("{}: {e}", dir.display());
    let _ = std::fs::remove_dir_all(dir);
    std::fs::create_dir_all(dir.join("diffs")).map_err(io)?;
    let mut items = Vec::new();
    for item in work.iter() {
        let mut data = item.json();
        data["evidence"] = json!(item.note);
        data["feedback"] = json!(item.feedback);
        items.push(data);
        if item.commit.is_none() || matches!(item.state, State::Merged | State::Dropped) {
            continue;
        }
        let diff = log
            .latest(&Address::local(Scope::WorkDiff(item.id)))
            .map_err(|e| e.to_string())?;
        if let Some(text) = diff.as_ref().and_then(|d| d.data["content"].as_str()) {
            std::fs::write(dir.join(format!("diffs/{}.patch", item.id)), text).map_err(io)?;
        }
    }
    let agents = crate::agents::Agents::from_log(log)?;
    let agents: Vec<Value> = agents
        .iter()
        .map(
            |a| json!({ "name": a.name, "state": a.state, "does": a.spec.charter, "runs": a.runs }),
        )
        .collect();
    let mut state = json!({
        "work": items,
        "repositories": repos(work),
        "scouts": work.watches.values().map(|w| json!({
            "repo": w.filing.repo, "every_secs": w.every_secs, "last_ms": w.last_ms, "said": w.said,
        })).collect::<Vec<_>>(),
        "directions": work.chat.directions,
        "first": work.chat.order,
        "dashboards": work.chat.dashboards,
        "agents": agents,
    });
    if !work.projects.is_empty() {
        state["projects"] = json!(work.projects);
    }
    let state = serde_json::to_string_pretty(&state).map_err(|e| e.to_string())?;
    std::fs::write(dir.join("state.json"), state).map_err(io)?;
    let mut db = rusqlite::Connection::open(dir.join("facts.db")).map_err(|e| e.to_string())?;
    facts::fill(&mut db, log, work, facts::Only::default())
}

/// The projects, and what they change about answering. Empty when there are none.
fn projects_part(work: &Work) -> String {
    if work.projects.is_empty() {
        return String::new();
    }
    let mut out = String::from(
        "\n# Projects\n\nThe person groups repositories and agents into projects. Work belongs to \
         its repository's project. When a message says which project it was written in, answer \
         about that project, unless the person asks for more. `state.json` has them under \
         `projects`, and each table in `facts.db` has a last column `project`: the project's \
         name, or null. The person can narrow a dashboard to one project too. \
         `{\"do\": \"direct\", \"text\": \"...\", \"project\": <id>}` is a direction for one project. \
         Without `project` or `repo` it is for the project the person is in; give \
         `\"project\": null` for one that holds everywhere. You cannot make or change a \
         project: the person does that in the app.\n\n",
    );
    for p in &work.projects {
        let repos: Vec<String> = p.repos.iter().map(|r| facts::short(r)).collect();
        out.push_str(&format!(
            "- id {}, {}: repositories {}; agents {}; goals {}\n",
            p.id,
            p.name,
            listed(&repos),
            listed(&p.agents),
            Value::from(p.goals.as_str())
        ));
    }
    out
}

fn listed(names: &[String]) -> String {
    if names.is_empty() {
        "none".to_string()
    } else {
        names.join(", ")
    }
}

/// What most questions need, so that it can often answer without looking further. Titles are
/// quoted, so they cannot pass for the brief's own text.
fn brief(work: &Work, upto: i64) -> String {
    let mut out = format!(
        "It is {}.\n\n# Repositories\n\n",
        chrono::Local::now().format("%A %Y-%m-%d %H:%M %Z")
    );
    for repo in repos(work) {
        let scout = match work.watches.get(&repo) {
            Some(w) => format!(
                "has a scout; its last look: {}",
                Value::from(w.said.as_str())
            ),
            None => "no scout".to_string(),
        };
        out.push_str(&format!("- {} ({scout})\n", repo.display()));
    }
    out.push_str(&projects_part(work));
    out.push_str("\n# Standing directions\n\n");
    for d in &work.chat.directions {
        let project = d.project.and_then(|id| work.project(id).ok());
        let place = match (d.repo.as_deref(), project) {
            (Some(repo), _) => facts::short(repo),
            (None, Some(p)) => format!("the project {}", p.name),
            (None, None) => "everywhere".to_string(),
        };
        out.push_str(&format!("- id {}, {place}: {}\n", d.id, d.text));
    }
    out.push_str("\n# Open work\n\n");
    let over = |i: &&Item| matches!(i.state, State::Merged | State::Dropped);
    let line = |i: &Item| {
        let now = i
            .active
            .as_deref()
            .map_or_else(String::new, |a| format!(", {a} is on it"));
        let title = Value::from(i.filing.title.as_str());
        let why = Value::from(i.history.last().map_or("", |s| s.why.as_str()));
        let repo = facts::short(&i.filing.repo);
        let factory = match i.filing.factory {
            f if f.writes() => format!(" ({})", f.name()),
            _ => String::new(),
        };
        format!(
            "- #{} {title} in {repo}{factory}: {}{now}; {why}\n",
            i.id, i.state
        )
    };
    out.extend(work.iter().filter(|i| !over(i)).map(line));
    out.push_str("\n# Last finished\n\n");
    out.extend(work.iter().rev().filter(over).take(10).map(line));

    let (before, new): (Vec<_>, Vec<_>) = {
        let answered = work
            .chat
            .messages
            .iter()
            .filter_map(|m| m.said.answers)
            .max();
        let until = work
            .chat
            .messages
            .iter()
            .filter(|m| m.id <= upto || !m.said.you);
        until.partition(|m| !m.said.you || Some(m.id) <= answered)
    };
    out.push_str("\n# The conversation so far\n\nOne JSON object a line.\n\n");
    for m in &before[before.len().saturating_sub(RECALL)..] {
        let mut data =
            json!({ "from": if m.said.you { "person" } else { "you" }, "text": m.said.text });
        if let Some(p) = m.said.project.and_then(|id| work.project(id).ok()) {
            data["in_project"] = json!(p.name);
        }
        if !m.said.actions.is_empty() {
            let texts: Vec<&str> = m.said.actions.iter().map(|a| a.text.as_str()).collect();
            data["proposed"] = json!(texts);
            data["they_said_yes"] = json!(m.yes);
            data["results"] = json!(m.results);
        }
        if let Some(dashboard) = &m.said.dashboard {
            data["dashboard"] = json!(dashboard);
        }
        out.push_str(&format!("{data}\n"));
    }
    out.push_str("\n# What the person says now\n\n");
    for m in new {
        if let Some(p) = m.said.project.and_then(|id| work.project(id).ok()) {
            out.push_str(&format!("(In the project {}.) ", p.name));
        }
        out.push_str(&format!("{}\n\n", m.said.text));
    }
    out
}

#[cfg(test)]
mod tests;
