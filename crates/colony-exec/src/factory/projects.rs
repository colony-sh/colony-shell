//! Projects: repositories and agents you group, with goals in your words and standing
//! directions of their own.
//!
//! A repository or an agent is in one project at most, and work follows its repository, so
//! nothing about work or an agent says which project it is in. Only you make or change one:
//! no agent's reply is read for it. With no project, whoever is told about one is told
//! nothing.

use std::path::{Path, PathBuf};

use colony_tuple::{Event, EventLog};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use super::chat::Chat;
use super::{git, Work};
use crate::agents::Agents;

/// Event: you made or changed a project. Data: a [`Draft`], the whole project. Its repositories
/// and agents leave any other.
pub const PROJECT_SAVED: &str = "ProjectSaved";
/// Event: you deleted one. Its directions end; its repositories, agents and work stay.
/// Data: `{id}`.
pub const PROJECT_REMOVED: &str = "ProjectRemoved";

/// In place of a project's id: whatever is in no project.
pub const NO_PROJECT: i64 = 0;

const NAME_MAX: usize = 60;
const GOALS_MAX: usize = 2000;

/// A project, as you left it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Project {
    /// The event that made it.
    pub id: i64,
    pub name: String,
    pub goals: String,
    pub repos: Vec<PathBuf>,
    pub agents: Vec<String>,
}

/// What you save. Without `id` it is a new project.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Draft {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<i64>,
    pub name: String,
    #[serde(default)]
    pub goals: String,
    #[serde(default)]
    pub repos: Vec<PathBuf>,
    #[serde(default)]
    pub agents: Vec<String>,
}

/// Fold one event in. `false`: it is not about a project.
pub(super) fn apply(projects: &mut Vec<Project>, chat: &mut Chat, ev: &Event) -> bool {
    match ev.kind.as_str() {
        PROJECT_SAVED => {
            let Ok(draft) = serde_json::from_value::<Draft>(ev.data.clone()) else {
                return true;
            };
            let id = draft.id.unwrap_or(ev.seq);
            // One deleted meanwhile stays deleted.
            if draft.id.is_some() && !projects.iter().any(|p| p.id == id) {
                return true;
            }
            for other in projects.iter_mut().filter(|p| p.id != id) {
                other.repos.retain(|r| !draft.repos.contains(r));
                other.agents.retain(|a| !draft.agents.contains(a));
            }
            let saved = Project {
                id,
                name: draft.name,
                goals: draft.goals,
                repos: draft.repos,
                agents: draft.agents,
            };
            match projects.iter_mut().find(|p| p.id == id) {
                Some(old) => *old = saved,
                None => projects.push(saved),
            }
        }
        PROJECT_REMOVED => {
            if let Some(id) = ev.data["id"].as_i64() {
                projects.retain(|p| p.id != id);
                chat.project_removed(id);
            }
        }
        _ => return false,
    }
    true
}

impl Work {
    /// The project a repository is in.
    pub fn project_of(&self, repo: &Path) -> Option<&Project> {
        let has = |p: &&Project| p.repos.iter().any(|r| r == repo);
        self.projects.iter().find(has)
    }

    /// The project an agent is in.
    pub fn project_of_agent(&self, name: &str) -> Option<&Project> {
        let has = |p: &&Project| p.agents.iter().any(|a| a == name);
        self.projects.iter().find(has)
    }

    pub(super) fn project(&self, id: i64) -> Result<&Project, String> {
        let found = self.projects.iter().find(|p| p.id == id);
        found.ok_or_else(|| format!("no project {id}"))
    }

    /// What you said that holds for work in a repository, as a part of a station's brief: the
    /// goals of its project, then the standing directions.
    pub(super) fn standing(&self, repo: &Path) -> String {
        let project = self.project_of(repo);
        let mut out = match project {
            Some(p) if !p.goals.is_empty() => format!(
                "\n# The project's goals, from the person\n\nThis repository is part of {}.\n\n{}\n",
                p.name, p.goals
            ),
            _ => String::new(),
        };
        out.push_str(&self.chat.directions(repo, project.map(|p| p.id)));
        out
    }
}

/// What a named agent's prompt says about its project: the goals, then the directions for the
/// project and those for everything. Empty when it is in none.
pub(crate) fn for_agent(log: &EventLog, name: &str) -> Result<String, String> {
    let work = Work::from_log(log)?;
    let Some(project) = work.project_of_agent(name) else {
        return Ok(String::new());
    };
    let mut out = String::new();
    if !project.goals.is_empty() {
        out = format!(
            "\n\n## Your project's goals\n\nYou work on {}. Your human says what it is for:\n\n{}\n",
            project.name, project.goals
        );
    }
    let directions = work.chat.directions_for_agents(project.id);
    if !directions.is_empty() {
        out.push_str(&format!(
            "\n\n## Standing directions from your human\n\nThey hold for every run until your \
             human ends them. Follow them within your charter and limits.\n\n{directions}"
        ));
    }
    Ok(out)
}

/// Make a project, or change the one `draft.id` names. Returns its id.
pub fn save(log: &EventLog, actor: &str, mut draft: Draft) -> Result<i64, String> {
    let work = Work::from_log(log)?;
    let old = draft.id.map(|id| work.project(id)).transpose()?;
    draft.name = draft.name.split_whitespace().collect::<Vec<_>>().join(" ");
    draft.goals = draft.goals.trim().to_string();
    if draft.name.is_empty() {
        return Err("the project has no name".to_string());
    }
    if draft.name.chars().count() > NAME_MAX {
        return Err(format!("the name is longer than {NAME_MAX} characters"));
    }
    if draft.goals.chars().count() > GOALS_MAX {
        return Err(format!("the goals are longer than {GOALS_MAX} characters"));
    }
    let name = draft.name.to_lowercase();
    let others = work.projects.iter().filter(|p| Some(p.id) != draft.id);
    if let Some(other) = others.into_iter().find(|p| p.name.to_lowercase() == name) {
        return Err(format!("there is already a project named {}", other.name));
    }

    let mut repos: Vec<PathBuf> = Vec::new();
    for repo in draft.repos {
        // One it already has may be gone from the disk, and the rest must still save.
        let known = old.is_some_and(|p| p.repos.contains(&repo));
        let repo = if known { repo } else { git::top(&repo)? };
        if !repos.contains(&repo) {
            repos.push(repo);
        }
    }
    draft.repos = repos;

    let all = Agents::from_log(log)?;
    let mut agents: Vec<String> = Vec::new();
    for name in draft.agents {
        let agent = all.get(&name);
        let agent = agent.ok_or_else(|| format!("no agent named {name}"))?;
        if agent.spec.on_work {
            return Err(format!("{name} works for every project"));
        }
        if !agents.contains(&name) {
            agents.push(name);
        }
    }
    draft.agents = agents;

    let id = draft.id;
    let data = serde_json::to_value(&draft).map_err(|e| e.to_string())?;
    let seq = log
        .append(actor, PROJECT_SAVED, None, None, data)
        .map_err(|e| e.to_string())?;
    Ok(id.unwrap_or(seq))
}

/// Delete a project.
pub fn remove(log: &EventLog, actor: &str, id: i64) -> Result<i64, String> {
    Work::from_log(log)?.project(id)?;
    log.append(actor, PROJECT_REMOVED, None, None, json!({ "id": id }))
        .map_err(|e| e.to_string())
}

/// Every project, and every repository Colony knows with whether the scout looks through it,
/// as the ADE socket sends them.
pub fn json(log: &EventLog) -> Result<Value, String> {
    let work = Work::from_log(log)?;
    let repos: Vec<Value> = super::chat::repos(&work)
        .into_iter()
        .map(|repo| json!({ "watched": work.watches.contains_key(&repo), "repo": repo }))
        .collect();
    Ok(json!({ "projects": work.projects, "repos": repos }))
}

#[cfg(test)]
mod tests;
