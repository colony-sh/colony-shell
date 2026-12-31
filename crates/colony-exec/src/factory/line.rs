//! The daemon's side of the line: what each state does, and the one place that moves work.

use std::collections::HashMap;
use std::path::PathBuf;
use std::thread::JoinHandle;

use colony_tuple::{Address, EventLog, Scope};
use serde_json::json;

use super::{
    chat, scout, tree_of, Export, Factory, Filing, Item, Move, Plan, State, Work, APPROVE, DROP,
    FAILS_MAX, MERGE, PLAN_RECORDED, RETRY, REVISE, START, WORK_MOVED, WORK_RELEASED, WORK_STARTED,
};
use crate::agents::{
    AgentSpec, AgentState, Agents, Ask, Report, ReportStatus, AGENT_CREATED, DIFF_RECORDED,
    REPORTS_VIEW, REPORT_POSTED,
};
use crate::heartbeat::{run_job, Job, JobResult, SecurityMode};
use crate::sandbox::{Sandbox, DEFAULT_IMAGE};

/// Who the log says moved it.
const ACTOR: &str = "daemon";
/// Who works on it when no station does.
const DAEMON: &str = "colonyd";
/// What the containers the daemon runs checks in are named after.
const CHECKS: &str = "factory-checks";
/// Most checks a plan has, and fewest and most scenarios.
const CHECKS_MAX: usize = 20;
const SCENARIOS_MIN: usize = 3;
const SCENARIOS_MAX: usize = 20;
/// Longest feedback a builder gets, and longest diff kept in the log, in characters.
const FEEDBACK_MAX: usize = 12_000;
const DIFF_MAX: usize = 1_000_000;

/// A named agent that does one state's work.
pub(super) struct Station {
    pub(super) agent: &'static str,
    does: &'static str,
    system: &'static str,
    timeout_secs: u64,
    max_tool_calls: u32,
    token_budget: u32,
}

// ponytail: limits are fixed; make them settable once real work shows what they should be.
const PLANNER: Station = Station {
    agent: "factory-planner",
    does: "Turns filed work into a spec, checks and scenarios.",
    system: include_str!("planner.md"),
    timeout_secs: 20 * 60,
    max_tool_calls: 80,
    token_budget: 1_000_000,
};
const BUILDER: Station = Station {
    agent: "factory-builder",
    does: "Changes a copy of the project to meet the spec.",
    system: include_str!("builder.md"),
    timeout_secs: 60 * 60,
    max_tool_calls: 200,
    token_budget: 2_000_000,
};
const VERIFIER: Station = Station {
    agent: "factory-verifier",
    does: "Uses the built project and says what it saw.",
    system: include_str!("verifier.md"),
    timeout_secs: 30 * 60,
    max_tool_calls: 100,
    token_budget: 1_000_000,
};
const CONTENT_PLANNER: Station = Station {
    agent: "factory-content-planner",
    does: "Turns a request into a plan for one piece of writing.",
    system: include_str!("content_planner.md"),
    ..PLANNER
};
const CONTENT_WRITER: Station = Station {
    agent: "factory-content-writer",
    does: "Writes the piece the plan asks for.",
    system: include_str!("writer.md"),
    ..BUILDER
};
const CONTENT_REVIEWER: Station = Station {
    agent: "factory-content-reviewer",
    does: "Reads the piece as its readers would, and looks up its claims.",
    system: include_str!("reviewer.md"),
    ..VERIFIER
};
const MARKETING_PLANNER: Station = Station {
    agent: "factory-marketing-planner",
    does: "Turns a request into a campaign: its audience, message, pieces and calendar.",
    system: include_str!("marketing_planner.md"),
    ..PLANNER
};
const MARKETING_WRITER: Station = Station {
    agent: "factory-marketing-writer",
    does: "Writes every piece of the campaign.",
    system: include_str!("writer.md"),
    ..BUILDER
};
const MARKETING_REVIEWER: Station = Station {
    agent: "factory-marketing-reviewer",
    does: "Reads the campaign as its audience would, and looks up its claims.",
    system: include_str!("reviewer.md"),
    ..VERIFIER
};
pub(super) const SCOUT: Station = Station {
    agent: "factory-scout",
    does: "Finds work in issues, failing CI and TODOs, and stages it.",
    system: include_str!("scout.md"),
    timeout_secs: 20 * 60,
    max_tool_calls: 80,
    token_budget: 1_000_000,
};
pub(super) const COORDINATOR: Station = Station {
    agent: "factory-coordinator",
    does: "Answers you about the factory, stages what you ask for and proposes the rest.",
    system: include_str!("coordinator.md"),
    timeout_secs: 10 * 60,
    max_tool_calls: 40,
    token_budget: 300_000,
};
/// Most tokens one station uses in a day.
const DAILY_TOKENS: u64 = 10_000_000;

/// The scenario every plan for writing has, whatever its planner thought of.
const CLAIMS: &str = "## Every claim holds\nList each fact, figure, name, quote and promise in \
    the new text. Look up each one in the request or in the project. All of them are there, and \
    none says more than its source does.";

/// The station a factory's state needs. `None`: the daemon does it.
pub(super) fn station(factory: Factory, state: State) -> Option<&'static Station> {
    let (planner, builder, verifier) = match factory {
        Factory::Software => (&PLANNER, &BUILDER, &VERIFIER),
        Factory::Marketing => (&MARKETING_PLANNER, &MARKETING_WRITER, &MARKETING_REVIEWER),
        Factory::Content => (&CONTENT_PLANNER, &CONTENT_WRITER, &CONTENT_REVIEWER),
    };
    match state {
        State::Plan => Some(planner),
        State::Build => Some(builder),
        State::Verify => Some(verifier),
        _ => None,
    }
}

/// The station an item is at.
fn station_of(item: &Item) -> Result<&'static Station, String> {
    station(item.filing.factory, item.state).ok_or_else(|| format!("no station at {}", item.state))
}

/// Runs the line inside the daemon: every state's work, one piece at a time per station.
#[derive(Default)]
pub struct Line {
    /// The last event read.
    seq: i64,
    work: Work,
    agents: Agents,
    /// What each station is on, by the station's name.
    running: Running,
    /// The last of your messages the coordinator was given.
    heard: i64,
}

type Running = HashMap<&'static str, (Task, JoinHandle<()>)>;

/// What a thread of the line is doing.
enum Task {
    Step(Box<Item>),
    /// Looking through a repository.
    Scout(PathBuf),
    /// Answering your messages up to this one.
    Chat(i64),
}

impl Line {
    /// Read the events appended since the last call and start whatever can go on. The first
    /// call replays the whole log. Returns at once: the work is done on other threads.
    pub fn catch_up(&mut self, log: &EventLog) -> Result<(), String> {
        let mut changed = false;
        loop {
            let page = log.after(self.seq, 1000).map_err(|e| e.to_string())?;
            let Some(tail) = page.last() else { break };
            self.seq = tail.seq;
            for ev in &page {
                self.work.apply(ev);
                self.agents.apply(ev);
            }
            changed = true;
        }
        let finished: Vec<_> = self
            .running
            .iter()
            .filter(|(_, (_, thread))| thread.is_finished())
            .map(|(name, _)| *name)
            .collect();
        for (task, thread) in finished.iter().filter_map(|n| self.running.remove(n)) {
            changed = true;
            if thread.join().is_err() {
                let why = "it panicked; see the daemon's log";
                match task {
                    Task::Step(item) => step_failed(log, &item, why)?,
                    Task::Scout(repo) => scout::ended(log, &repo, why, false)?,
                    Task::Chat(upto) => chat::failed(log, upto, why)?,
                }
            }
        }
        self.start_scout(log)?;
        self.start_chat(log)?;
        if !changed {
            return Ok(());
        }
        let work = &self.work;
        for item in work.queue().into_iter().filter(|i| i.active.is_none()) {
            match item.state {
                State::Staged | State::PlanGate | State::MergeGate | State::Stuck => {
                    gate(log, item)?;
                }
                State::Merged | State::Dropped => {}
                State::Plan | State::Build | State::Verify | State::Merge => {
                    start(log, &self.agents, &mut self.running, item)?;
                }
            }
        }
        Ok(())
    }
}

impl Line {
    /// Send the scout to a repository it is due at, unless enough already waits there.
    fn start_scout(&mut self, log: &EventLog) -> Result<(), String> {
        let now = chrono::Utc::now().timestamp_millis();
        let Some(watch) = self
            .work
            .watches
            .values()
            .find(|w| w.due(now) && self.work.staged(&w.filing.repo) < scout::STAGED_MAX)
        else {
            return Ok(());
        };
        if !ready(log, &self.agents, &self.running, &SCOUT)? {
            return Ok(());
        }
        let repo = watch.filing.repo.clone();
        log.append(
            ACTOR,
            scout::SCOUT_STARTED,
            None,
            None,
            json!({ "repo": repo }),
        )
        .map_err(|e| e.to_string())?;
        let watch = watch.clone();
        let thread = std::thread::spawn(move || {
            let log = EventLog::open_default().expect("the event log opens");
            let said = scout::look(&log, &watch).unwrap_or_else(|why| why);
            scout::ended(&log, &watch.filing.repo, &said, false).expect("the log takes the end");
        });
        self.running
            .insert(SCOUT.agent, (Task::Scout(repo), thread));
        Ok(())
    }
}

impl Line {
    /// Give the coordinator what you said since it last looked. An answer the last daemon did
    /// not finish starts over, as nothing says it was given.
    fn start_chat(&mut self, log: &EventLog) -> Result<(), String> {
        let Some(upto) = self.work.chat.waiting().filter(|m| *m > self.heard) else {
            return Ok(());
        };
        if !ready(log, &self.agents, &self.running, &COORDINATOR)? {
            return Ok(());
        }
        self.heard = upto;
        let thread = std::thread::spawn(move || {
            let log = EventLog::open_default().expect("the event log opens");
            chat::respond(&log, upto).expect("the log takes the answer");
        });
        self.running
            .insert(COORDINATOR.agent, (Task::Chat(upto), thread));
        Ok(())
    }
}

/// Whether a station can take something on: it is not busy or paused. Creates its agent the
/// first time.
fn ready(
    log: &EventLog,
    agents: &Agents,
    running: &Running,
    station: &Station,
) -> Result<bool, String> {
    if running.contains_key(station.agent) {
        return Ok(false);
    }
    match agents.get(station.agent) {
        None => create(log, station).map(|()| true),
        Some(agent) => Ok(agent.state == AgentState::Sleeping),
    }
}

/// Start the item's step, unless its station is busy or paused.
fn start(
    log: &EventLog,
    agents: &Agents,
    running: &mut Running,
    item: &Item,
) -> Result<(), String> {
    let station = station(item.filing.factory, item.state);
    let who = station.map_or(DAEMON, |s| s.agent);
    let free = match station {
        Some(station) => ready(log, agents, running, station)?,
        None => !running.contains_key(who),
    };
    if !free {
        return Ok(());
    }
    append(
        log,
        WORK_STARTED,
        &item.address(),
        json!({ "state": item.state, "agent": who }),
    )?;
    let on = item.clone();
    let thread = std::thread::spawn(move || {
        let log = EventLog::open_default().expect("the event log opens");
        let next = match on.state {
            State::Plan => plan(&log, &on),
            State::Build => build(&log, &on),
            State::Verify => verify(&log, &on),
            _ => merge(&on),
        };
        let moved = match next {
            Ok(next) if next.to == Some(State::Merged) => merged(&log, &on, next),
            Ok(next) => move_to(&log, &on, next),
            Err(why) => step_failed(&log, &on, &why),
        };
        moved.expect("the log takes the move");
    });
    running.insert(who, (Task::Step(Box::new(item.clone())), thread));
    Ok(())
}

/// Create a station's agent, the first time there is work for it.
fn create(log: &EventLog, station: &Station) -> Result<(), String> {
    let spec = AgentSpec {
        charter: station.does.to_string(),
        every_secs: 0,
        mode: SecurityMode::Full,
        workdir: PathBuf::from("/work"),
        timeout_secs: station.timeout_secs,
        max_tool_calls: station.max_tool_calls,
        token_budget: station.token_budget,
        daily_tokens: DAILY_TOKENS,
        // Each job names its own.
        image: Some(DEFAULT_IMAGE.to_string()),
        grants: Vec::new(),
        private: false,
        on_work: true,
    };
    append(
        log,
        AGENT_CREATED,
        &crate::agents::agent_address(station.agent),
        serde_json::to_value(spec).map_err(|e| e.to_string())?,
    )
}

/// Release all work that was being done when the last daemon stopped. Call it when the
/// daemon starts, after [`crate::heartbeat::recover`]. A merge that had already moved the
/// branch is recorded as merged, not done again.
pub fn recover(log: &EventLog) -> Result<(), String> {
    let work = Work::from_log(log)?;
    scout::recover(log, &work)?;
    for item in work.iter().filter(|i| i.active.is_some()) {
        Sandbox::named(CHECKS, item.id).remove();
        if let Some(next) = already_merged(item) {
            merged(log, item, next)?;
            continue;
        }
        append(
            log,
            WORK_RELEASED,
            &item.address(),
            json!({ "why": "the daemon stopped while it was being worked on" }),
        )?;
    }
    Ok(())
}

fn append(
    log: &EventLog,
    kind: &str,
    about: &Address,
    data: serde_json::Value,
) -> Result<(), String> {
    log.append(ACTOR, kind, Some(about), None, data)
        .map(|_| ())
        .map_err(|e| e.to_string())
}

/// Where a step leaves its work.
#[derive(Debug, Default)]
struct Next {
    to: Option<State>,
    why: String,
    failed: bool,
    feedback: Option<String>,
    commit: Option<String>,
    note: Option<String>,
}

impl Next {
    fn on(to: State, why: impl Into<String>) -> Self {
        Self {
            to: Some(to),
            why: why.into(),
            ..Self::default()
        }
    }

    /// Back to the builder, with what it should know.
    fn rebuild(why: impl Into<String>, feedback: String, commit: Option<String>) -> Self {
        Self {
            failed: true,
            feedback: Some(cut(&feedback, FEEDBACK_MAX)),
            commit,
            ..Self::on(State::Build, why)
        }
    }
}

/// The first `max` characters of `s`, saying so when there were more.
pub(super) fn cut(s: &str, max: usize) -> String {
    s.char_indices().nth(max).map_or_else(
        || s.to_string(),
        |(i, _)| format!("{}\n[cut here: it is longer]\n", &s[..i]),
    )
}

/// Write the one event that moves it. A failure past the limit goes to stuck instead.
fn move_to(log: &EventLog, item: &Item, next: Next) -> Result<(), String> {
    let to = next.to.unwrap_or(item.state);
    let stuck = next.failed && item.fails + 1 >= FAILS_MAX;
    let moved = Move {
        from: item.state,
        to: if stuck { State::Stuck } else { to },
        why: next.why,
        failed: next.failed,
        feedback: next.feedback,
        commit: next.commit,
        note: next.note,
        then: stuck.then_some(to),
    };
    append(
        log,
        WORK_MOVED,
        &item.address(),
        serde_json::to_value(moved).map_err(|e| e.to_string())?,
    )
}

/// The step itself broke, rather than the work: try it again where it is.
fn step_failed(log: &EventLog, item: &Item, why: &str) -> Result<(), String> {
    let next = Next {
        why: why.to_string(),
        failed: true,
        ..Next::default()
    };
    move_to(log, item, next)
}

// ---------------------------------------------------------------------------
// Gates
// ---------------------------------------------------------------------------

/// Ask what a gate asks, or act on your answer to it.
fn gate(log: &EventLog, item: &Item) -> Result<(), String> {
    let Some(answer) = &item.answer else {
        if item.ask.is_none() {
            ask(log, item)?;
        }
        return Ok(());
    };
    let free_text = item.ask.as_ref().is_some_and(|a| a.options.is_empty());
    let change = if free_text {
        Some(answer.as_str())
    } else {
        super::revision(answer)
    };
    if let Some(what) = change {
        let next = Next {
            feedback: Some(what.to_string()),
            ..Next::on(State::Plan, "you asked for a change")
        };
        return move_to(log, item, next);
    }
    match answer.as_str() {
        START => move_to(log, item, Next::on(State::Plan, "you started it")),
        // A commit an earlier plan's builder left is where this plan's builder starts from,
        // not its work.
        APPROVE => move_to(
            log,
            item,
            Next {
                commit: tree_of(item).leftover(&item.filing.base),
                ..Next::on(State::Build, "you approved the plan")
            },
        ),
        MERGE => move_to(log, item, Next::on(State::Merge, "you approved the merge")),
        RETRY => move_to(log, item, Next::on(item.then, "you asked for another try")),
        DROP => {
            tree_of(item).remove(false);
            move_to(log, item, Next::on(State::Dropped, "you dropped it"))
        }
        _ => post(
            log,
            item,
            "What should change",
            item.feedback.clone(),
            "What should change? The planner gets your words and the plan so far.",
            &[],
        ),
    }
}

fn ask(log: &EventLog, item: &Item) -> Result<(), String> {
    let Item { filing, plan, .. } = item;
    match item.state {
        State::Staged => post(
            log,
            item,
            "Found",
            filing.brief.clone(),
            "Start this?",
            &[START, REVISE, DROP],
        ),
        State::PlanGate => post(
            log,
            item,
            "Plan ready",
            plan.as_ref().map(Plan::render).unwrap_or_default(),
            if filing.factory.writes() {
                "Write this plan?"
            } else {
                "Build this plan?"
            },
            &[APPROVE, REVISE, DROP],
        ),
        State::MergeGate => post(
            log,
            item,
            "Ready to merge",
            item.note.clone(),
            &format!(
                "Merge it into {}?{}",
                filing.base,
                if filing.factory.writes() {
                    " Nothing is published or sent."
                } else {
                    ""
                }
            ),
            &[MERGE, REVISE, DROP],
        ),
        _ => {
            let why = item.history.last().map_or("", |s| s.why.as_str());
            post(
                log,
                item,
                "Stuck",
                format!("{why}\n\n{}", item.feedback),
                &format!(
                    "It failed at {} and is out of attempts. What now?",
                    item.then
                ),
                &[RETRY, REVISE, DROP],
            )
        }
    }
}

/// Post a report about the work, with one question.
fn post(
    log: &EventLog,
    item: &Item,
    headline: &str,
    body: String,
    question: &str,
    options: &[&str],
) -> Result<(), String> {
    let asks = vec![Ask {
        address: format!("{}/ask/{}", item.address(), item.asks + 1),
        question: question.to_string(),
        options: options.iter().map(ToString::to_string).collect(),
    }];
    report(log, item, headline, body, ReportStatus::NeedsYou, asks)
}

fn report(
    log: &EventLog,
    item: &Item,
    headline: &str,
    body: String,
    status: ReportStatus,
    asks: Vec<Ask>,
) -> Result<(), String> {
    let mut evidence = Vec::new();
    if item.commit.is_some() {
        evidence.push(Address::local(Scope::WorkDiff(item.id)).to_string());
    }
    if item.plan.is_some() {
        evidence.push(Address::local(Scope::WorkPlan(item.id)).to_string());
    }
    let report = Report {
        headline: format!("{headline}: {}", item.filing.title),
        status,
        body: body.trim().to_string(),
        evidence,
        asks,
        notes: Vec::new(),
        view: REPORTS_VIEW.to_string(),
    };
    append(
        log,
        REPORT_POSTED,
        &item.address(),
        serde_json::to_value(report).map_err(|e| e.to_string())?,
    )
}

// ---------------------------------------------------------------------------
// Steps
// ---------------------------------------------------------------------------

/// Run a station on `dir`.
pub(super) fn job(
    log: &EventLog,
    filing: &Filing,
    station: &Station,
    dir: &Export,
    brief: String,
    read: &[&str],
    patch: bool,
) -> Result<JobResult, String> {
    let job = Job {
        dir: dir.0.clone(),
        image: filing.image.clone(),
        grants: filing.grants.clone(),
        system: station.system.to_string(),
        brief,
        read: read.iter().map(ToString::to_string).collect(),
        patch,
    };
    run_job(log, ACTOR, station.agent, &job).map_err(|e| format!("{}: {e}", station.agent))
}

pub(super) fn hosts(filing: &Filing) -> String {
    if filing.grants.is_empty() {
        "The container reaches no hosts.".to_string()
    } else {
        format!("The container reaches only: {}.", filing.grants.join(", "))
    }
}

fn plan(log: &EventLog, item: &Item) -> Result<Next, String> {
    let repo = &item.filing.repo;
    // Once there is a build, a new plan starts from it.
    let from = match &item.commit {
        Some(commit) => commit.clone(),
        None => super::git::branch_head(repo, &item.filing.base)?,
    };
    let dir = Export::of(item, repo, &from)?;
    let mut brief = format!(
        "# {}\n\n{}\n\n{}\n",
        item.filing.title,
        item.filing.brief,
        hosts(&item.filing)
    );
    brief.push_str(&Work::from_log(log)?.standing(repo));
    if let Some(plan) = &item.plan {
        brief.push_str(&format!(
            "\n# The plan so far\n\n/work holds what was built from it, if anything. Write all three files again, \
             keeping what still stands.\n\n{}",
            plan.render()
        ));
    }
    if !item.feedback.is_empty() {
        brief.push_str(&format!("\n# What to change\n\n{}\n", item.feedback));
    }
    let files = [
        ".factory/spec.md",
        ".factory/checks",
        ".factory/scenarios.md",
    ];
    let done = job(
        log,
        &item.filing,
        station_of(item)?,
        &dir,
        brief,
        &files,
        false,
    )?;
    let plan = match read_plan(&done.files) {
        Ok(plan) => with_claims(item.filing.factory, plan),
        // The planner made a mistake it can mend, so it is told.
        Err(why) => {
            let told = format!("{}\n\nYour last plan was not usable: {why}.", item.feedback);
            return Ok(Next {
                failed: true,
                feedback: Some(told.trim().to_string()),
                ..Next::on(State::Plan, format!("the plan was not usable: {why}"))
            });
        }
    };
    let mut data = serde_json::to_value(&plan).map_err(|e| e.to_string())?;
    data["content"] = json!(plan.render());
    append(
        log,
        PLAN_RECORDED,
        &Address::local(Scope::WorkPlan(item.id)),
        data,
    )?;
    Ok(Next::on(
        State::PlanGate,
        format!(
            "planned: {} checks, {} scenarios",
            plan.checks.len(),
            plan.scenarios.len()
        ),
    ))
}

/// A plan for writing, with [`CLAIMS`] last, once.
pub(super) fn with_claims(factory: Factory, mut plan: Plan) -> Plan {
    if factory.writes() {
        let title = |s: &str| s.lines().next().map(str::to_lowercase);
        plan.scenarios.retain(|s| title(s) != title(CLAIMS));
        plan.scenarios.push(CLAIMS.to_string());
    }
    plan
}

/// The plan in the planner's three files.
pub(super) fn read_plan(files: &[Option<String>]) -> Result<Plan, String> {
    let file = |n: usize, name: &str| {
        files
            .get(n)
            .and_then(Option::as_deref)
            .map(str::trim)
            .filter(|t| !t.is_empty())
            .ok_or_else(|| format!(".factory/{name} is missing or empty"))
    };
    let spec = file(0, "spec.md")?.to_string();
    let checks: Vec<String> = file(1, "checks")?
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .map(String::from)
        .collect();
    if checks.is_empty() || checks.len() > CHECKS_MAX {
        return Err(format!(
            ".factory/checks needs 1 to {CHECKS_MAX} commands and has {}",
            checks.len()
        ));
    }
    let mut scenarios: Vec<String> = Vec::new();
    for line in file(2, "scenarios.md")?.lines() {
        if line.starts_with("## ") {
            scenarios.push(line.to_string());
        } else if let Some(last) = scenarios.last_mut() {
            last.push('\n');
            last.push_str(line);
        }
    }
    let scenarios: Vec<String> = scenarios.iter().map(|s| s.trim().to_string()).collect();
    if !(SCENARIOS_MIN..=SCENARIOS_MAX).contains(&scenarios.len()) {
        return Err(format!(
            ".factory/scenarios.md needs {SCENARIOS_MIN} to {SCENARIOS_MAX} '## ' headings and has {}",
            scenarios.len()
        ));
    }
    Ok(Plan {
        spec,
        checks,
        scenarios,
    })
}

fn build(log: &EventLog, item: &Item) -> Result<Next, String> {
    let plan = item.plan.as_ref().ok_or("it has no plan")?;
    let base = &item.filing.base;
    let tree = tree_of(item);
    tree.open(base, item.commit.is_some())?;
    let head = tree.head()?;
    // A commit the log does not know of: the daemon stopped after the builder was done.
    let unchecked = match &item.commit {
        Some(commit) => *commit != head,
        None => tree.ahead_of(base)?,
    };
    if !unchecked {
        let dir = Export::of(item, &tree.dir, &head)?;
        let done = job(
            log,
            &item.filing,
            station_of(item)?,
            &dir,
            builder_brief(item, plan),
            &[],
            true,
        )?;
        if !done.patch.is_empty() {
            let message = format!("{}\n\n{}", item.filing.title, done.address);
            if let Err(why) = tree.commit_patch(&done.patch, &message) {
                let feedback = format!("Your change could not be used: {why}");
                return Ok(Next::rebuild(
                    "the change could not be used",
                    feedback,
                    None,
                ));
            }
        } else if item.commit.is_none() || !item.feedback.is_empty() {
            let mut next = Next::rebuild("the build changed nothing", String::new(), None);
            next.feedback = None;
            return Ok(next);
        }
    }
    let head = tree.head()?;
    append(
        log,
        DIFF_RECORDED,
        &Address::local(Scope::WorkDiff(item.id)),
        json!({ "content": cut(&tree.diff(base, false)?, DIFF_MAX) }),
    )?;
    Ok(match failed_checks(item, plan, &tree, &head)? {
        None => Next {
            commit: Some(head),
            ..Next::on(
                State::Verify,
                if item.filing.factory.writes() {
                    "written, and every check passed"
                } else {
                    "built, and every check passed"
                },
            )
        },
        Some((why, feedback)) => Next::rebuild(why, feedback, Some(head)),
    })
}

/// What the builder is told. Never a scenario, nor that there are any.
pub(super) fn builder_brief(item: &Item, plan: &Plan) -> String {
    let mut brief = format!(
        "# {}\n\n{}\n\n# Checks\n\n{}\n\n{}\n",
        item.filing.title,
        plan.spec,
        plan.checks.join("\n"),
        hosts(&item.filing)
    );
    if !item.feedback.is_empty() {
        brief.push_str(&format!(
            "\n# Feedback on the last attempt\n\n/work holds that attempt.\n\n{}\n",
            item.feedback
        ));
    }
    brief
}

/// Run the plan's checks on `commit` in a fresh container. `None`: all passed. Otherwise
/// why not, in short and in full.
fn failed_checks(
    item: &Item,
    plan: &Plan,
    tree: &super::git::Tree,
    commit: &str,
) -> Result<Option<(String, String)>, String> {
    let markers = tree.conflict_markers(&item.filing.base);
    if !markers.is_empty() {
        let feedback = format!("Conflict markers are left:\n\n{}", markers.join("\n"));
        return Ok(Some(("conflict markers are left".to_string(), feedback)));
    }
    let dir = Export::of(item, &tree.dir, commit)?;
    let Filing { image, grants, .. } = &item.filing;
    let sandbox = Sandbox::start(CHECKS, item.id, image, &dir.0, grants)?;
    let results: Result<Vec<_>, String> = plan
        .checks
        .iter()
        .map(|check| sandbox.check(check).map(|(code, said)| (check, code, said)))
        .collect();
    sandbox.remove();
    let failed: Vec<_> = results?
        .into_iter()
        .filter(|(_, code, _)| *code != 0)
        .collect();
    let Some((first, ..)) = failed.first() else {
        return Ok(None);
    };
    let why = match failed.len() {
        1 => format!("a check failed: {first}"),
        n => format!("{n} checks failed, first: {first}"),
    };
    let feedback = failed
        .iter()
        .map(|(check, code, said)| format!("`{check}` exited {code}:\n\n{}\n", said.trim_end()))
        .collect::<Vec<_>>()
        .join("\n");
    Ok(Some((why, feedback)))
}

fn verify(log: &EventLog, item: &Item) -> Result<Next, String> {
    let plan = item.plan.as_ref().ok_or("it has no plan")?;
    let commit = item.commit.as_ref().ok_or("it has no build")?;
    let tree = tree_of(item);
    tree.open(&item.filing.base, true)?;
    let dir = Export::of(item, &tree.dir, commit)?;
    let mut brief = format!(
        "# {}\n\n{}\n\n{}\n",
        item.filing.title,
        plan.spec,
        hosts(&item.filing)
    );
    // The spec's facts are the planner's word. The request is yours.
    if item.filing.factory.writes() {
        brief.push_str(&format!("\n# The request\n\n{}\n", request(item)));
    }
    brief.push_str("\n# Scenarios\n");
    for (n, scenario) in (1..).zip(&plan.scenarios) {
        brief.push_str(&format!("\nSCENARIO {n}\n\n{scenario}\n"));
    }
    let done = job(
        log,
        &item.filing,
        station_of(item)?,
        &dir,
        brief,
        &[],
        false,
    )?;
    let verdicts = read_verdicts(&done.text, plan.scenarios.len())?;
    let failed: Vec<_> = verdicts.iter().filter(|(pass, _)| !pass).collect();
    let total = verdicts.len();
    if !failed.is_empty() {
        let mut feedback = format!(
            "Someone {} and this went wrong:\n",
            if item.filing.factory.writes() {
                "read it"
            } else {
                "used the build"
            }
        );
        for (_, saw) in &failed {
            feedback.push_str(&format!("\n- {saw}"));
        }
        let why = format!("{} of {total} scenarios failed", failed.len());
        return Ok(Next::rebuild(why, feedback, None));
    }
    let mut note = format!(
        "{} on {}, into {}\n\n# Checks that passed\n\n    {}\n\n# Scenarios that passed\n",
        item.branch(),
        item.filing.repo.display(),
        item.filing.base,
        plan.checks.join("\n    ")
    );
    for (scenario, (_, saw)) in plan.scenarios.iter().zip(&verdicts) {
        let title = scenario.lines().next().unwrap_or_default();
        note.push_str(&format!("\n- {}: {saw}", title.trim_start_matches("## ")));
    }
    note.push_str(&format!(
        "\n\n# Change\n\n{}",
        tree.diff(&item.filing.base, true)?
    ));
    if item.again {
        let why = format!("all {total} scenarios passed again");
        return Ok(Next::on(State::Merge, why));
    }
    Ok(Next {
        note: Some(note),
        ..Next::on(State::MergeGate, format!("all {total} scenarios passed"))
    })
}

/// All you said about the work: what you filed, then each change you asked for.
pub(super) fn request(item: &Item) -> String {
    let mut out = format!("{}\n{}", item.filing.title, item.filing.brief);
    for change in &item.revisions {
        out.push_str(&format!(
            "\n\nLater, they asked for this change:\n\n{change}"
        ));
    }
    out.trim().to_string()
}

/// The verifier's verdict on each of `count` scenarios: whether it passed, and what it saw.
/// The last line about a scenario counts. One with no line makes the whole run void.
pub(super) fn read_verdicts(text: &str, count: usize) -> Result<Vec<(bool, String)>, String> {
    let mut verdicts: Vec<Option<(bool, String)>> = vec![None; count];
    for line in text.lines() {
        let line = line.trim_start_matches(|c: char| c.is_whitespace() || "*-`#>".contains(c));
        let Some((n, rest)) = line
            .get(..9)
            .filter(|w| w.eq_ignore_ascii_case("SCENARIO "))
            .and_then(|_| line[9..].split_once(':'))
        else {
            continue;
        };
        let slot = n
            .trim()
            .parse::<usize>()
            .ok()
            .and_then(|n| verdicts.get_mut(n.checked_sub(1)?));
        let rest = rest.trim_start_matches(|c: char| c.is_whitespace() || c == '*');
        let pass = match rest.get(..4) {
            Some(w) if w.eq_ignore_ascii_case("PASS") => true,
            Some(w) if w.eq_ignore_ascii_case("FAIL") => false,
            _ => continue,
        };
        let saw = rest[4..].trim_matches(|c: char| c.is_whitespace() || "*-:".contains(c));
        if let Some(slot) = slot {
            *slot = Some((pass, saw.to_string()));
        }
    }
    let missing: Vec<_> = (1..)
        .zip(&verdicts)
        .filter(|(_, v)| v.is_none())
        .map(|(n, _): (usize, _)| n.to_string())
        .collect();
    if missing.is_empty() {
        Ok(verdicts.into_iter().flatten().collect())
    } else {
        Err(format!(
            "the verifier gave no verdict on scenario {}",
            missing.join(", ")
        ))
    }
}

/// Record the merge, say so in the feed, and clear up after it.
fn merged(log: &EventLog, item: &Item, next: Next) -> Result<(), String> {
    let why = next.why.clone();
    move_to(log, item, next)?;
    tree_of(item).remove(true);
    report(log, item, "Merged", why, ReportStatus::Fine, Vec::new())
}

/// The end of a merge that moved the branch and stopped before it was recorded.
fn already_merged(item: &Item) -> Option<Next> {
    if item.state != State::Merge || !tree_of(item).landed(&item.filing.base) {
        return None;
    }
    let why = format!("{} already has it", item.filing.base);
    Some(Next::on(State::Merged, why))
}

fn merge(item: &Item) -> Result<Next, String> {
    if let Some(next) = already_merged(item) {
        return Ok(next);
    }
    let plan = item.plan.as_ref().ok_or("it has no plan")?;
    let commit = item.commit.as_ref().ok_or("it has no build")?;
    let base = &item.filing.base;
    let tree = tree_of(item);
    tree.open(base, true)?;
    if tree.behind(base)? {
        let conflicts = tree.merge_base(base)?;
        if !conflicts.is_empty() {
            let feedback = format!(
                "{base} has moved on and its changes conflict with yours. Both sides are in \
                 these files, between conflict markers:\n\n{}",
                conflicts.join("\n")
            );
            let why = format!("{base} has moved on and conflicts");
            return Ok(Next::rebuild(why, feedback, Some(tree.head()?)));
        }
    }
    let head = tree.head()?;
    // Not the commit you were shown: base came in, now or before the daemon last stopped.
    if head != *commit {
        if let Some((why, feedback)) = failed_checks(item, plan, &tree, &head)? {
            let feedback =
                format!("{base} has moved on. With its changes merged in:\n\n{feedback}");
            let why = format!("with {base} merged in, {why}");
            return Ok(Next::rebuild(why, feedback, Some(head)));
        }
    }
    if item.verified.as_ref() != Some(&head) {
        // Once for each yes, or a busy branch would keep the verifier on it for ever.
        if item.again {
            return Ok(Next {
                note: Some(format!(
                    "{base} moved while the scenarios were acted out again. The checks passed \
                     with its changes merged in. Answer merge to act them out once more and merge."
                )),
                commit: Some(head),
                ..Next::on(State::MergeGate, format!("{base} moved again"))
            });
        }
        return Ok(Next {
            commit: Some(head),
            ..Next::on(
                State::Verify,
                format!("{base} has moved on: the checks passed with its changes merged in"),
            )
        });
    }
    if let Err(why) = tree.fast_forward(base) {
        return Ok(Next {
            note: Some(format!(
                "The checks passed, but git would not move {base}. Nothing changed.\n\n{why}\n\n\
                 Clear the way, then answer again."
            )),
            commit: Some(head),
            ..Next::on(State::MergeGate, format!("git would not move {base}"))
        });
    }
    Ok(Next {
        commit: Some(head.clone()),
        ..Next::on(
            State::Merged,
            format!("{base} is now at {}", &head[..head.len().min(10)]),
        )
    })
}
