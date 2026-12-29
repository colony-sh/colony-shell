//! Finding work: the scout looks through a watched repository's GitHub issues, failing CI
//! and TODO comments, and stages what is worth doing.
//!
//! The daemon reads GitHub itself, with your `gh`, and hands the scout the text: no login
//! ever enters a container. A finding counts only if its source is real (an issue or CI run
//! the daemon handed over, or a comment that is in the file) and was never staged before.
//! Staged work waits for you: nothing is planned until you say `start`.

use std::collections::BTreeMap;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use colony_tuple::EventLog;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use super::line::{cut, hosts, job, SCOUT};
use super::{file, git, work_dir, Export, Filing, State, Work, TITLE_MAX};

/// Event: a repository was given a scout. Data: a [`Filing`] with no title, and `every_secs`.
pub const REPO_WATCHED: &str = "RepoWatched";
/// Event: a repository's scout was stopped. Data: `{repo}`.
pub const REPO_UNWATCHED: &str = "RepoUnwatched";
/// Event: someone asked the scout to look now. Data: `{repo}`.
pub const SCOUT_REQUESTED: &str = "ScoutRequested";
/// Event: the scout started on a repository. Data: `{repo}`.
pub const SCOUT_STARTED: &str = "ScoutStarted";
/// Event: it ended. Data: `{repo, said}`, and `again` when it must start over.
pub const SCOUT_ENDED: &str = "ScoutEnded";

/// Most work waiting staged in one repository. The scout rests until some is answered.
pub(super) const STAGED_MAX: usize = 10;
/// Most a scout stages in one look.
const FOUND_MAX: usize = 5;
/// Most issues and failing workflows it is shown, and how much of each, in characters.
const ISSUES_MAX: usize = 30;
const ISSUE_TEXT_MAX: usize = 1500;
const FAILURES_MAX: usize = 5;
const LOG_TAIL: usize = 4000;
/// Longest one `gh` command may take.
const GH_TIMEOUT: Duration = Duration::from_secs(60);

/// A repository the scout looks through.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Watch {
    /// What each finding is filed with: the repository, its base branch, image and hosts.
    #[serde(flatten)]
    pub filing: Filing,
    pub every_secs: u64,
    /// When it last looked, Unix ms.
    #[serde(skip)]
    pub last_ms: Option<i64>,
    /// Someone asked it to look now.
    #[serde(skip)]
    pub asked: bool,
    #[serde(skip)]
    pub active: bool,
    /// What came of the last look.
    #[serde(skip)]
    pub said: String,
}

impl Watch {
    pub(super) fn due(&self, now_ms: i64) -> bool {
        let every = i64::try_from(self.every_secs.saturating_mul(1000)).unwrap_or(i64::MAX);
        !self.active
            && (self.asked
                || !self
                    .last_ms
                    .is_some_and(|last| last.saturating_add(every) > now_ms))
    }
}

/// Fold one event about a watched repository in. `false`: it is not one.
pub(super) fn apply(watches: &mut BTreeMap<PathBuf, Watch>, ev: &colony_tuple::Event) -> bool {
    let repo = || PathBuf::from(ev.data["repo"].as_str().unwrap_or_default());
    match ev.kind.as_str() {
        REPO_WATCHED => {
            if let Ok(mut watch) = serde_json::from_value::<Watch>(ev.data.clone()) {
                // Watching again changes how, not when it last looked.
                let old = watches.get(&watch.filing.repo);
                watch.last_ms = old.and_then(|o| o.last_ms);
                watch.active = old.is_some_and(|o| o.active);
                watches.insert(watch.filing.repo.clone(), watch);
            }
        }
        REPO_UNWATCHED => {
            watches.remove(&repo());
        }
        SCOUT_REQUESTED | SCOUT_STARTED | SCOUT_ENDED => {
            let Some(watch) = watches.get_mut(&repo()) else {
                return true;
            };
            match ev.kind.as_str() {
                SCOUT_REQUESTED => watch.asked = true,
                SCOUT_STARTED => {
                    watch.asked = false;
                    watch.active = true;
                    watch.last_ms = Some(ev.at_ms);
                }
                _ => {
                    watch.active = false;
                    watch.asked |= ev.data["again"].as_bool().unwrap_or(false);
                    watch.said = ev.data["said"].as_str().unwrap_or_default().to_string();
                }
            }
        }
        _ => return false,
    }
    true
}

/// Give a repository a scout, or change how its scout looks.
pub fn watch(
    log: &EventLog,
    actor: &str,
    mut filing: Filing,
    every_secs: u64,
) -> Result<Watch, String> {
    super::settle(&Work::from_log(log)?, &mut filing)?;
    let watch = Watch {
        filing,
        every_secs,
        last_ms: None,
        asked: false,
        active: false,
        said: String::new(),
    };
    let data = serde_json::to_value(&watch).map_err(|e| e.to_string())?;
    log.append(actor, REPO_WATCHED, None, None, data)
        .map_err(|e| e.to_string())?;
    Ok(watch)
}

/// Stop a repository's scout. One that is gone from the disk can still be named by the path
/// it had.
pub fn unwatch(log: &EventLog, actor: &str, dir: &Path) -> Result<(), String> {
    let repo = git::top(dir).unwrap_or_else(|_| dir.to_path_buf());
    if !Work::from_log(log)?.watches.contains_key(&repo) {
        return Err(format!("{} is not watched", repo.display()));
    }
    log.append(actor, REPO_UNWATCHED, None, None, json!({ "repo": repo }))
        .map(|_| ())
        .map_err(|e| e.to_string())
}

/// Something the daemon found on GitHub for the scout to judge.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct Lead {
    /// `issue#<n>` or `ci:<workflow>@<commit>`.
    pub key: String,
    pub url: String,
    pub text: String,
}

/// One entry of `.factory/found.json`.
#[derive(Debug, Deserialize)]
struct Finding {
    source: String,
    #[serde(default)]
    line: String,
    title: String,
    brief: String,
}

/// Look through one repository and stage what is worth doing. Returns what came of it.
pub(super) fn look(log: &EventLog, watch: &Watch) -> Result<String, String> {
    let filing = &watch.filing;
    let work = Work::from_log(log)?;
    let mut notes = Vec::new();
    let mut take = |what: &str, found: Result<Vec<Lead>, String>| match found {
        Ok(leads) => leads
            .into_iter()
            .filter(|l| !known(&work, &filing.repo, &l.key))
            .collect(),
        Err(why) => {
            notes.push(format!("{what} could not be read: {why}"));
            Vec::new()
        }
    };
    let issues = take("issues", issues(&filing.repo));
    let failures = take("CI runs", failures(&filing.repo, &filing.base));

    let commit = git::branch_head(&filing.repo, &filing.base)?;
    let dir = Export::at(work_dir().join("scout-export"), &filing.repo, &commit)?;
    let brief = brief(filing, &work, &issues, &failures, &notes);
    let done = job(
        log,
        filing,
        &SCOUT,
        &dir,
        brief,
        &[".factory/found.json"],
        false,
    )?;
    let found = done
        .files
        .first()
        .and_then(Option::as_deref)
        .ok_or("the scout wrote no .factory/found.json")?;

    let leads: Vec<Lead> = issues.into_iter().chain(failures).collect();
    let (staged, refused) = accept(found, &leads, &dir.0, &work, filing)?;
    let count = staged.len();
    for filing in staged {
        file(log, SCOUT.agent, filing)?;
    }
    let mut said = format!("staged {count}");
    for note in refused.iter().chain(&notes) {
        said.push_str(&format!("; {note}"));
    }
    Ok(said)
}

/// Whether work with this source was filed before, or work on the same failing workflow is
/// still open.
fn known(work: &Work, repo: &Path, key: &str) -> bool {
    let workflow = key
        .starts_with("ci:")
        .then(|| key.rsplit_once('@'))
        .flatten();
    work.iter().filter(|i| i.filing.repo == repo).any(|i| {
        let Some(source) = i.filing.source.as_deref() else {
            return false;
        };
        let open = !matches!(i.state, State::Merged | State::Dropped);
        let same_workflow = workflow.is_some()
            && source.rsplit_once('@').map(|(name, _)| name) == workflow.map(|(name, _)| name);
        source == key || (open && same_workflow)
    })
}

/// What the scout is told. Text from GitHub is quoted, so it cannot pass for the brief's own.
fn brief(
    filing: &Filing,
    work: &Work,
    issues: &[Lead],
    failures: &[Lead],
    notes: &[String],
) -> String {
    let list = |leads: &[Lead]| {
        if leads.is_empty() {
            return "None that are new.\n".to_string();
        }
        leads
            .iter()
            .map(|l| format!("- {}\n  {}\n", l.key, Value::from(l.text.as_str())))
            .collect()
    };
    let on_the_line: String = work
        .iter()
        .filter(|i| i.filing.repo == filing.repo)
        .map(|i| format!("- {} ({})\n", i.filing.title, i.state))
        .collect();
    let mut out = format!(
        "Find work in this project.\n\nEach issue and log below is one JSON string.\n\n\
         # Failing CI on {}\n\n{}\n# Open issues\n\n{}\n# TODO comments\n\n\
         Look for them in /work.\n\n# Already on the line, or dropped\n\n{}\n{}\n",
        filing.base,
        list(failures),
        list(issues),
        if on_the_line.is_empty() {
            "Nothing.\n"
        } else {
            &on_the_line
        },
        hosts(filing)
    );
    out.push_str(&work.standing(&filing.repo));
    for note in notes {
        out.push_str(&format!("\n{note}\n"));
    }
    out
}

/// The findings that stand, as work to file, and why the others do not.
fn accept(
    found: &str,
    leads: &[Lead],
    dir: &Path,
    work: &Work,
    base: &Filing,
) -> Result<(Vec<Filing>, Vec<String>), String> {
    let found: Vec<Finding> = serde_json::from_str(found)
        .map_err(|e| format!("the scout's .factory/found.json is not usable: {e}"))?;
    let mut staged: Vec<Filing> = Vec::new();
    let mut refused = Vec::new();
    for finding in found {
        let source = finding.source.trim();
        let from = if let Some(path) = source.strip_prefix("todo:") {
            todo_key(dir, path.trim(), finding.line.trim()).map(|key| (key.clone(), key))
        } else {
            leads
                .iter()
                .find(|l| l.key == source)
                .map(|l| (l.key.clone(), l.url.clone()))
        };
        let Some((key, link)) = from else {
            refused.push(format!("left out {}: no such source", cut(source, 80)));
            continue;
        };
        let twice = staged.iter().any(|f| f.source.as_ref() == Some(&key));
        if twice || known(work, &base.repo, &key) || staged.len() >= FOUND_MAX {
            continue;
        }
        staged.push(Filing {
            title: finding.title.chars().take(TITLE_MAX).collect(),
            brief: format!("{}\n\nFound in: {link}", finding.brief.trim()),
            source: Some(key),
            ..base.clone()
        });
    }
    Ok((staged, refused))
}

/// The key of a comment that really is in the file: its text, since its line number moves.
fn todo_key(dir: &Path, path: &str, line: &str) -> Option<String> {
    let dir = dir.canonicalize().ok()?;
    let file = dir.join(path).canonicalize().ok()?;
    let text = file
        .starts_with(&dir)
        .then(|| std::fs::read(&file).ok())
        .flatten()?;
    let there = !line.is_empty()
        && String::from_utf8_lossy(&text)
            .lines()
            .any(|l| l.trim() == line);
    let short: String = line.chars().take(200).collect();
    there.then(|| format!("todo:{path}@{short}"))
}

// ---------------------------------------------------------------------------
// GitHub
// ---------------------------------------------------------------------------

fn issues(repo: &Path) -> Result<Vec<Lead>, String> {
    let limit = ISSUES_MAX.to_string();
    let args = [
        "issue",
        "list",
        "--state",
        "open",
        "--limit",
        &limit,
        "--json",
        "number,title,body,labels,url",
    ];
    read_issues(&gh_json(repo, &args)?)
}

pub(super) fn read_issues(issues: &Value) -> Result<Vec<Lead>, String> {
    let issues = issues.as_array().ok_or("gh did not send a list")?;
    Ok(issues
        .iter()
        .filter_map(|i| {
            let labels: Vec<_> = i["labels"]
                .as_array()?
                .iter()
                .filter_map(|l| l["name"].as_str())
                .collect();
            Some(Lead {
                key: format!("issue#{}", i["number"].as_u64()?),
                url: i["url"].as_str()?.to_string(),
                text: format!(
                    "{}\nlabels: {}\n\n{}",
                    i["title"].as_str()?,
                    labels.join(", "),
                    cut(i["body"].as_str().unwrap_or_default(), ISSUE_TEXT_MAX)
                ),
            })
        })
        .collect())
}

fn failures(repo: &Path, base: &str) -> Result<Vec<Lead>, String> {
    let args = [
        "run",
        "list",
        "--branch",
        base,
        "--limit",
        "50",
        "--json",
        "databaseId,workflowName,conclusion,headSha,url",
    ];
    let failing = read_failures(&gh_json(repo, &args)?)?;
    Ok(failing
        .into_iter()
        .map(|(id, lead)| {
            let log = gh(repo, &["run", "view", &id.to_string(), "--log-failed"])
                .unwrap_or_else(|e| format!("(its log could not be read: {e})"));
            let skip = log.chars().count().saturating_sub(LOG_TAIL);
            Lead {
                text: log.chars().skip(skip).collect(),
                ..lead
            }
        })
        .collect())
}

/// The workflows whose newest finished run failed. `runs` is newest first.
pub(super) fn read_failures(runs: &Value) -> Result<Vec<(u64, Lead)>, String> {
    let runs = runs.as_array().ok_or("gh did not send a list")?;
    let mut newest: BTreeMap<&str, Option<(u64, Lead)>> = BTreeMap::new();
    for run in runs {
        let (Some(name), Some(id), Some(sha), Some(url)) = (
            run["workflowName"].as_str(),
            run["databaseId"].as_u64(),
            run["headSha"].as_str(),
            run["url"].as_str(),
        ) else {
            continue;
        };
        let failed = match run["conclusion"].as_str() {
            Some("success") => false,
            Some("failure" | "timed_out" | "startup_failure") => true,
            // Cancelled, skipped or still going: it says nothing.
            _ => continue,
        };
        newest.entry(name).or_insert_with(|| {
            let sha: String = sha.chars().take(10).collect();
            failed.then(|| {
                (
                    id,
                    Lead {
                        key: format!("ci:{name}@{sha}"),
                        url: url.to_string(),
                        text: String::new(),
                    },
                )
            })
        });
    }
    Ok(newest.into_values().flatten().take(FAILURES_MAX).collect())
}

fn gh_json(repo: &Path, args: &[&str]) -> Result<Value, String> {
    serde_json::from_str(&gh(repo, args)?).map_err(|e| format!("gh: {e}"))
}

/// Run a `gh` command that only reads, as you, in `repo`.
fn gh(repo: &Path, args: &[&str]) -> Result<String, String> {
    // A daemon started at login has a short PATH.
    for program in ["gh", "/opt/homebrew/bin/gh", "/usr/local/bin/gh"] {
        let spawned = Command::new(program)
            .args(args)
            .current_dir(repo)
            .env("GH_PROMPT_DISABLED", "1")
            .env("NO_COLOR", "1")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn();
        match spawned {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(format!("gh: {e}")),
            Ok(child) => return finish(child),
        }
    }
    Err("the GitHub command line tool, gh, is not installed".to_string())
}

/// Wait for a command, at most [`GH_TIMEOUT`].
fn finish(mut child: std::process::Child) -> Result<String, String> {
    let read = |pipe: Option<Box<dyn Read + Send>>| {
        std::thread::spawn(move || {
            let mut out = Vec::new();
            let _ = pipe.map(|mut p| p.read_to_end(&mut out));
            String::from_utf8_lossy(&out).to_string()
        })
    };
    let out = read(child.stdout.take().map(|p| Box::new(p) as _));
    let err = read(child.stderr.take().map(|p| Box::new(p) as _));
    let deadline = Instant::now() + GH_TIMEOUT;
    let status = loop {
        match child.try_wait().map_err(|e| format!("gh: {e}"))? {
            Some(status) => break status,
            None if Instant::now() > deadline => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("gh: no answer within {}s", GH_TIMEOUT.as_secs()));
            }
            None => std::thread::sleep(Duration::from_millis(50)),
        }
    };
    let (out, err) = (
        out.join().unwrap_or_default(),
        err.join().unwrap_or_default(),
    );
    if status.success() {
        Ok(out)
    } else {
        let first = err.lines().next().unwrap_or("it failed");
        Err(format!("gh: {}", cut(first, 200)))
    }
}

/// Close what a stopped daemon left open. The scout looks again at once.
pub(super) fn recover(log: &EventLog, work: &Work) -> Result<(), String> {
    for watch in work.watches.values().filter(|w| w.active) {
        ended(
            log,
            &watch.filing.repo,
            "the daemon stopped while it was looking",
            true,
        )?;
    }
    Ok(())
}

pub(super) fn ended(log: &EventLog, repo: &Path, said: &str, again: bool) -> Result<(), String> {
    let data = json!({ "repo": repo, "said": said, "again": again });
    log.append("daemon", SCOUT_ENDED, None, None, data)
        .map(|_| ())
        .map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests;
