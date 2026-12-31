//! The factory line: work filed against a repository goes through named agents and two
//! questions to you, and ends merged.
//!
//! ```text
//! [staged] → plan → [plan gate] → build ⇄ verify → [merge gate] → merge → merged
//! ```
//!
//! Every piece of work is `colony://local/data/work/<n>`, and its state is the fold of the
//! log's events about it ([`Work`]). Only the daemon moves it ([`Line`]). A gate is a report
//! with an ask about the work, so the viewport, the ADE and the shell can all answer it.
//!
//! Work is filed by you, or found and staged by the scout ([`scout`]), which waits for you.
//!
//! You can also tell the coordinator what you want, in words ([`chat`]), and group repositories
//! and agents into projects with goals of their own ([`projects`]).
//!
//! There are three factories on the one line ([`Factory`]): software, marketing and content.
//! They differ in the agents at the stations. The last two write text, which ends merged like
//! any other change: nothing here publishes or sends it.
//!
//! What the line does not take an agent's word for:
//!
//! - A station works on a copy in its container. What it changed comes back as a patch, which
//!   the daemon applies in a worktree on branch `factory/<n>`.
//! - The daemon runs the plan's checks itself, in a fresh container, on the commit.
//! - The builder is never told the scenarios, only what the verifier saw when one failed.
//! - Your branch moves only when you answer `merge`, and only by fast-forward to a commit
//!   whose checks passed with your branch already merged in.

pub mod chat;
mod cli;
mod facts;
mod git;
mod line;
pub mod projects;
pub mod scout;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use colony_tuple::{Address, Event, EventLog, Scope};
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::agents::{
    check_answer, Ask, Report, ANSWER_MAX, ASK_ANSWERED, ASK_DISMISSED, REPORT_POSTED,
};

use crate::heartbeat::{HEARTBEAT_ANSWERED, HEARTBEAT_FIRED};

pub use cli::builtin_factory;
pub use line::{recover, Line};

/// Event: work was filed. Subject: the work. Data: its [`Filing`].
pub const WORK_FILED: &str = "WorkFiled";
/// Event: a station or the daemon took it up. Subject: the work. Data: `{state, agent}`.
pub const WORK_STARTED: &str = "WorkStarted";
/// Event: it moved, or a step failed and it stayed. Subject: the work. Data: a `Move`.
pub const WORK_MOVED: &str = "WorkMoved";
/// Event: the daemon stopped while it was being worked on. The step does not count.
/// Subject: the work. Data: `{why}`.
pub const WORK_RELEASED: &str = "WorkReleased";
/// Event: it has a plan. Subject: the work's plan. Data: a [`Plan`] and its `content`.
pub const PLAN_RECORDED: &str = "PlanRecorded";

/// Failed steps in a row, across stations, before it is stuck. Your answer starts it over.
pub const FAILS_MAX: u32 = 4;
/// Longest title and brief, in characters.
const TITLE_MAX: usize = 120;
const BRIEF_MAX: usize = 20_000;

/// The answers the gates take.
const START: &str = "start";
const APPROVE: &str = "approve";
const MERGE: &str = "merge";
const RETRY: &str = "retry";
const REVISE: &str = "revise";
const DROP: &str = "drop";

/// Where a piece of work is on the line.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum State {
    /// Found by the scout. Waiting for you to start it.
    Staged,
    Plan,
    /// Waiting for you to approve the plan.
    PlanGate,
    Build,
    Verify,
    /// Waiting for you to approve the merge.
    MergeGate,
    Merge,
    Merged,
    /// Out of attempts. Waiting for you to say what to do.
    Stuck,
    Dropped,
}

impl std::fmt::Display for State {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Staged => "staged",
            Self::Plan => "plan",
            Self::PlanGate => "plan gate",
            Self::Build => "build",
            Self::Verify => "verify",
            Self::MergeGate => "merge gate",
            Self::Merge => "merge",
            Self::Merged => "merged",
            Self::Stuck => "stuck",
            Self::Dropped => "dropped",
        })
    }
}

/// What kind of work it is, which decides who works on it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Factory {
    /// A change to a project's code.
    #[default]
    Software,
    /// A campaign: its plan, and every piece of writing it needs.
    Marketing,
    /// One finished piece of writing.
    Content,
}

impl Factory {
    pub const ALL: [Self; 3] = [Self::Software, Self::Marketing, Self::Content];

    pub fn name(self) -> &'static str {
        match self {
            Self::Software => "software",
            Self::Marketing => "marketing",
            Self::Content => "content",
        }
    }

    /// Whether what it makes is text for people to read.
    fn writes(self) -> bool {
        self != Self::Software
    }

    // By reference, as serde calls it.
    #[allow(clippy::trivially_copy_pass_by_ref)]
    fn is_software(&self) -> bool {
        *self == Self::Software
    }
}

impl std::str::FromStr for Factory {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, String> {
        let known = Self::ALL.into_iter().find(|f| f.name() == s);
        known.ok_or_else(|| format!("no factory '{s}' (use software, marketing or content)"))
    }
}

/// What you filed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Filing {
    pub title: String,
    #[serde(default)]
    pub brief: String,
    /// The repository's top directory.
    pub repo: PathBuf,
    /// The branch it starts from and merges into. Empty when filing: the one checked out.
    pub base: String,
    /// The podman image its stations and checks run in. Empty when filing: that of the last
    /// work filed in the same repository, with its hosts, else the default image.
    pub image: String,
    /// The hosts they may reach.
    #[serde(default)]
    pub grants: Vec<String>,
    /// Where the scout found it: `issue#12`, `ci:Test@1a2b3c4d5e` or `todo:src/a.rs@<line>`.
    /// `chat@<message>`: you asked the coordinator for it.
    /// `None`: you filed it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    /// Which factory makes it. Software is left out of the log, as it was before the others.
    #[serde(default, skip_serializing_if = "Factory::is_software")]
    pub factory: Factory,
}

impl Filing {
    pub fn new(repo: impl Into<PathBuf>, title: impl Into<String>) -> Self {
        Self {
            title: title.into(),
            brief: String::new(),
            repo: repo.into(),
            base: String::new(),
            image: String::new(),
            grants: Vec::new(),
            source: None,
            factory: Factory::default(),
        }
    }
}

/// What the planner wrote. Fixed once you approve it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Plan {
    pub spec: String,
    /// Commands that must exit 0.
    pub checks: Vec<String>,
    /// What the verifier acts out. The builder never sees them.
    pub scenarios: Vec<String>,
}

impl Plan {
    /// The plan as you read it.
    pub fn render(&self) -> String {
        format!(
            "{}\n\n# Checks\n\n{}\n\n# Scenarios (the builder does not see these)\n\n{}\n",
            self.spec.trim(),
            self.checks
                .iter()
                .map(|c| format!("    {c}"))
                .collect::<Vec<_>>()
                .join("\n"),
            self.scenarios.join("\n\n"),
        )
    }
}

/// One move, as the log has it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Move {
    from: State,
    to: State,
    why: String,
    /// It moved because something failed.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    failed: bool,
    /// What the next station is told about it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    feedback: Option<String>,
    /// The branch's commit after it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    commit: Option<String>,
    /// What the next gate shows you.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    note: Option<String>,
    /// Where `retry` goes from stuck.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    then: Option<State>,
}

/// One line of a piece of work's history.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Step {
    /// Unix ms.
    pub at: i64,
    pub state: State,
    pub why: String,
    /// It came here because something failed.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub failed: bool,
}

/// One run of an agent on a piece of work. Its session is at its address.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Run {
    pub address: String,
    pub agent: String,
    /// What the work was at.
    pub state: State,
    /// Unix ms.
    pub at: i64,
    /// Unix ms. `None`: it is going on.
    pub ended: Option<i64>,
    /// `acted`, `idle` or `missed`: it did not finish.
    pub outcome: Option<String>,
    pub tokens: u64,
}

/// One piece of work, as the log says it is.
#[derive(Debug, Clone, PartialEq)]
pub struct Item {
    pub id: u64,
    pub filing: Filing,
    pub state: State,
    /// Who is on it now: a station's name, or `colonyd`.
    pub active: Option<String>,
    pub plan: Option<Plan>,
    /// What the last failure or your last `revise` said.
    pub feedback: String,
    /// Every change you asked for, oldest first. What you say there is yours to claim.
    pub(crate) revisions: Vec<String>,
    /// The branch's last commit the line knows of.
    pub commit: Option<String>,
    /// What the gate shows you.
    pub note: String,
    /// Failed steps since you last answered.
    pub fails: u32,
    /// Where `retry` goes from stuck.
    then: State,
    /// The question it waits on, and your answer until the line has acted on it.
    pub ask: Option<Ask>,
    pub answer: Option<String>,
    /// When you put the question aside, Unix ms. It still takes an answer, and the work stays
    /// where it is.
    pub dismissed: Option<i64>,
    /// Questions asked so far.
    asks: u64,
    pub history: Vec<Step>,
    /// Oldest first.
    pub runs: Vec<Run>,
    /// The event that filed it.
    filed: i64,
}

impl Item {
    pub fn address(&self) -> Address {
        work_address(self.id)
    }

    pub fn branch(&self) -> String {
        format!("factory/{}", self.id)
    }

    /// The question waiting for you, if there is one.
    pub fn open_ask(&self) -> Option<&Ask> {
        self.ask.as_ref().filter(|_| self.answer.is_none())
    }
}

/// `colony://local/data/work/<id>`.
pub fn work_address(id: u64) -> Address {
    Address::local(Scope::Work(id))
}

/// Everything on the line, folded from the log.
#[derive(Debug, Default)]
pub struct Work {
    by_id: BTreeMap<u64, Item>,
    /// The repositories the scout looks through.
    pub watches: BTreeMap<PathBuf, scout::Watch>,
    pub projects: Vec<projects::Project>,
    pub chat: chat::Chat,
}

impl Work {
    /// Replay the whole log.
    pub fn from_log(log: &EventLog) -> Result<Self, String> {
        let mut work = Self::default();
        let mut last = 0;
        loop {
            let page = log.after(last, 1000).map_err(|e| e.to_string())?;
            let Some(tail) = page.last() else {
                return Ok(work);
            };
            last = tail.seq;
            page.iter().for_each(|ev| work.apply(ev));
        }
    }

    /// Fold one event in. A move applies only from the state it names.
    pub fn apply(&mut self, ev: &Event) {
        self.ran(ev);
        if scout::apply(&mut self.watches, ev)
            || projects::apply(&mut self.projects, &mut self.chat, ev)
            || self.chat.apply(ev)
        {
            return;
        }
        let Some(scope) = ev
            .subject
            .as_deref()
            .filter(|s| s.contains("/data/work/"))
            .and_then(|s| s.parse::<Address>().ok())
            .map(|a| a.scope)
        else {
            return;
        };
        let id = match scope {
            Scope::Work(id) | Scope::WorkPlan(id) | Scope::WorkAsk { work: id, .. } => id,
            _ => return,
        };
        if ev.kind == WORK_FILED {
            let Ok(filing) = serde_json::from_value::<Filing>(ev.data.clone()) else {
                return;
            };
            let state = if filing.source.is_some() {
                State::Staged
            } else {
                State::Plan
            };
            self.by_id.entry(id).or_insert_with(|| Item {
                id,
                filing,
                state,
                active: None,
                plan: None,
                feedback: String::new(),
                revisions: Vec::new(),
                commit: None,
                note: String::new(),
                fails: 0,
                then: State::Plan,
                ask: None,
                answer: None,
                dismissed: None,
                asks: 0,
                history: vec![Step {
                    at: ev.at_ms,
                    state,
                    why: format!("filed by {}", ev.actor),
                    failed: false,
                }],
                runs: Vec::new(),
                filed: ev.seq,
            });
            return;
        }
        let Some(item) = self.by_id.get_mut(&id) else {
            return;
        };
        match ev.kind.as_str() {
            WORK_STARTED => item.active = ev.data["agent"].as_str().map(String::from),
            WORK_RELEASED => item.active = None,
            PLAN_RECORDED => item.plan = serde_json::from_value(ev.data.clone()).ok(),
            WORK_MOVED => {
                if let Ok(moved) = serde_json::from_value(ev.data.clone()) {
                    item.moved(moved, ev.at_ms);
                }
            }
            REPORT_POSTED => {
                let asked = serde_json::from_value::<Report>(ev.data.clone())
                    .ok()
                    .and_then(|r| r.asks.into_iter().next());
                if asked.is_some() {
                    item.ask = asked;
                    item.answer = None;
                    item.dismissed = None;
                    item.asks += 1;
                }
            }
            // The first answer wins, and an answer to an older question is not one to this.
            ASK_ANSWERED => {
                let asked = item.ask.as_ref().map(|a| a.address.as_str());
                if asked == ev.subject.as_deref() && item.answer.is_none() {
                    item.answer = ev.data["answer"].as_str().map(String::from);
                }
            }
            ASK_DISMISSED => {
                let asked = item.ask.as_ref().map(|a| a.address.as_str());
                if asked == ev.subject.as_deref() {
                    item.dismissed = Some(ev.at_ms);
                }
            }
            _ => {}
        }
    }

    /// Fold in a run's start or end. A station does one piece of work at a time, so its run is
    /// for the work it is on.
    fn ran(&mut self, ev: &Event) {
        if ev.kind != HEARTBEAT_FIRED && ev.kind != HEARTBEAT_ANSWERED {
            return;
        }
        let Some(address) = ev
            .subject
            .as_deref()
            .and_then(|s| s.parse::<Address>().ok())
        else {
            return;
        };
        let Scope::Run { agent, .. } = &address.scope else {
            return;
        };
        let on = |i: &&mut Item| i.active.as_ref() == Some(agent);
        let Some(item) = self.by_id.values_mut().find(on) else {
            return;
        };
        let address = address.to_string();
        if ev.kind == HEARTBEAT_FIRED {
            item.runs.push(Run {
                address,
                agent: agent.clone(),
                state: item.state,
                at: ev.at_ms,
                ended: None,
                outcome: None,
                tokens: 0,
            });
        } else if let Some(run) = item.runs.iter_mut().rfind(|r| r.address == address) {
            run.ended = Some(ev.at_ms);
            run.outcome = ev.data["outcome"].as_str().map(String::from);
            run.tokens = ev.data["tokens"].as_u64().unwrap_or(0);
        }
    }

    pub fn get(&self, id: u64) -> Option<&Item> {
        self.by_id.get(&id)
    }

    /// How much of a repository's work waits staged.
    fn staged(&self, repo: &Path) -> usize {
        self.iter()
            .filter(|i| i.state == State::Staged && i.filing.repo == repo)
            .count()
    }

    /// Oldest first.
    pub fn iter(&self) -> impl DoubleEndedIterator<Item = &Item> {
        self.by_id.values()
    }

    /// In the order the line takes it: what you put first, then oldest first.
    fn queue(&self) -> Vec<&Item> {
        let mut all: Vec<&Item> = self.iter().collect();
        all.sort_by_key(|i| self.rank(i.id));
        all
    }

    fn rank(&self, id: u64) -> usize {
        let order = &self.chat.order;
        order.iter().position(|w| *w == id).unwrap_or(order.len())
    }
}

impl Item {
    fn moved(&mut self, m: Move, at: i64) {
        if m.from != self.state {
            return;
        }
        let answered = matches!(
            m.from,
            State::Staged | State::PlanGate | State::MergeGate | State::Stuck
        );
        if answered {
            // Only your `revise` leaves a gate with words.
            self.revisions.extend(m.feedback.clone());
            self.fails = 0;
        } else if m.failed {
            self.fails += 1;
        }
        // Feedback stays through failures and a retry, and goes once something worked.
        match m.feedback {
            Some(feedback) => self.feedback = feedback,
            None if m.failed || m.from == State::Stuck => {}
            None => self.feedback.clear(),
        }
        if m.commit.is_some() {
            self.commit = m.commit;
        }
        self.note = m.note.unwrap_or_default();
        self.then = m.then.unwrap_or(m.to);
        self.state = m.to;
        self.active = None;
        self.ask = None;
        self.answer = None;
        self.dismissed = None;
        self.history.push(Step {
            at,
            state: m.to,
            why: m.why,
            failed: m.failed,
        });
    }
}

/// Check where a filing points, and fill in what it leaves out.
fn settle(work: &Work, filing: &mut Filing) -> Result<(), String> {
    filing.repo = git::top(&filing.repo)?;
    if filing.base.is_empty() {
        filing.base = git::current_branch(&filing.repo)?;
    }
    git::branch_head(&filing.repo, &filing.base)?;
    filing.grants = filing
        .grants
        .iter()
        .map(|g| crate::sandbox::check_grant(g))
        .collect::<Result<_, _>>()?;

    let last = work.iter().rev().find(|i| i.filing.repo == filing.repo);
    if let Some(last) = last {
        if filing.image.is_empty() && filing.grants.is_empty() {
            filing.grants.clone_from(&last.filing.grants);
        }
        if filing.image.is_empty() {
            filing.image.clone_from(&last.filing.image);
        }
    }
    if filing.image.is_empty() {
        filing.image = crate::sandbox::DEFAULT_IMAGE.to_string();
    }
    Ok(())
}

/// File a piece of work. Returns its number. The daemon takes it from there.
pub fn file(log: &EventLog, actor: &str, mut filing: Filing) -> Result<u64, String> {
    filing.title = filing
        .title
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    filing.brief = filing.brief.trim().to_string();
    if filing.title.is_empty() {
        return Err("the title is empty".to_string());
    }
    if filing.title.chars().count() > TITLE_MAX {
        return Err(format!(
            "the title is longer than {TITLE_MAX} characters; put the rest in the brief"
        ));
    }
    if filing.brief.chars().count() > BRIEF_MAX {
        return Err(format!("the brief is longer than {BRIEF_MAX} characters"));
    }
    let mut work = Work::from_log(log)?;
    settle(&work, &mut filing)?;
    let data = serde_json::to_value(&filing).map_err(|e| e.to_string())?;
    loop {
        let id = work.iter().next_back().map_or(1, |i| i.id + 1);
        let seq = log
            .append(
                actor,
                WORK_FILED,
                Some(&work_address(id)),
                None,
                data.clone(),
            )
            .map_err(|e| e.to_string())?;
        // Two filed at once may take the same number: the fold keeps the first, and the
        // other takes the next.
        work = Work::from_log(log)?;
        if work.get(id).is_some_and(|i| i.filed == seq) {
            return Ok(id);
        }
    }
}

/// Answer the question about a piece of work. `revise: <what>` answers a gate and the
/// question it leads to in one go.
pub fn answer(
    log: &EventLog,
    actor: &str,
    id: u64,
    ask: &Address,
    answer: &str,
) -> Result<i64, String> {
    let work = Work::from_log(log)?;
    let item = work.get(id).ok_or_else(|| format!("no work {id}"))?;
    let asked = item
        .ask
        .as_ref()
        .filter(|a| a.address == ask.to_string())
        .ok_or_else(|| format!("{ask}: no open ask there"))?;
    if item.answer.is_some() {
        return Err(format!("{ask} is already answered"));
    }
    let answer = match revision(answer).filter(|_| asked.options.iter().any(|o| o == REVISE)) {
        Some(what) if what.chars().count() > ANSWER_MAX => {
            return Err(format!("the answer is longer than {ANSWER_MAX} characters"))
        }
        Some(what) => format!("{REVISE}: {what}"),
        None => check_answer(&asked.options, answer)?,
    };
    // ponytail: two answers racing both land; the fold keeps the first.
    log.append(
        actor,
        ASK_ANSWERED,
        Some(ask),
        None,
        json!({ "answer": answer }),
    )
    .map_err(|e| e.to_string())
}

/// The text of a `revise: <what>` answer.
fn revision(answer: &str) -> Option<&str> {
    let (word, what) = answer.split_once(':')?;
    let what = what.trim();
    (word.trim().eq_ignore_ascii_case(REVISE) && !what.is_empty()).then_some(what)
}

impl Item {
    fn json(&self) -> serde_json::Value {
        json!({
            "id": self.id,
            "address": self.address().to_string(),
            "title": self.filing.title,
            "brief": self.filing.brief,
            "repo": self.filing.repo,
            "base": self.filing.base,
            "source": self.filing.source,
            "factory": self.filing.factory,
            "branch": self.branch(),
            "state": self.state,
            "active": self.active,
            "fails": self.fails,
            "ask": self.open_ask(),
            "dismissed": self.dismissed,
            "has_plan": self.plan.is_some(),
            "plan": self.plan,
            "has_diff": self.commit.is_some(),
            "history": self.history,
            "runs": self.runs,
        })
    }
}

/// Every piece of work as the ADE socket sends it, newest first. `rank` is its place in what
/// you put first.
pub fn list_json(log: &EventLog) -> Result<serde_json::Value, String> {
    let work = Work::from_log(log)?;
    let ranked = |i: &Item| {
        let mut data = i.json();
        data["rank"] = json!(work.chat.order.iter().position(|w| *w == i.id));
        data
    };
    Ok(work.iter().rev().map(ranked).collect())
}

/// The directory a piece of work's worktree and exports are in.
fn work_dir() -> PathBuf {
    dirs::home_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join(".colony/factory")
}

fn tree_of(item: &Item) -> git::Tree {
    git::Tree::new(
        &item.filing.repo,
        work_dir().join(item.id.to_string()),
        item.branch(),
    )
}

/// A commit's files, copied out for a container. Removed when dropped.
struct Export(PathBuf);

impl Export {
    fn of(item: &Item, repo: &Path, commit: &str) -> Result<Self, String> {
        Self::at(work_dir().join(format!("{}-export", item.id)), repo, commit)
    }

    fn at(dir: PathBuf, repo: &Path, commit: &str) -> Result<Self, String> {
        let dir = Self(dir);
        git::export(repo, commit, &dir.0)?;
        Ok(dir)
    }
}

impl Drop for Export {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[cfg(test)]
mod tests;
