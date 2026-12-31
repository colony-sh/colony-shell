//! What keeps the factory's work on a copy of Colony inside the parts a copy may change.
//!
//! A repository is a copy when its base branch has a `GRAFT.lock`. There, every change is
//! compared with what the copy's maker shipped, by the list this daemon carries and never the
//! copy's own: before it is committed, and again before it lands. A software change is saved
//! with its reason, its checks and what it copied, in `changes/<name>/`.

use std::path::Path;

use colony_graft::{Checked, Source};
use serde::Serialize;

use super::git::{index_diff, staged_file, staged_tree, Tree};
use super::{Item, Plan};

/// The folder of a copy its changes are written down in.
const CHANGES: &str = "changes/";
/// Longest part of a change's name that comes from its title, in characters.
const NAME_MAX: usize = 40;
/// Most changes to protected parts a refusal lists.
const LISTED_MAX: usize = 20;

/// The judge of the changes to one copy.
#[derive(Debug, Clone)]
pub(super) struct Guard {
    source: Source,
    /// The version the copy is of.
    version: String,
    base: String,
    /// `None`: what it makes is text, which has nothing to write down.
    record: Option<Record>,
}

/// What is saved with a change.
#[derive(Debug, Clone)]
struct Record {
    /// `changes/<name>/`.
    folder: String,
    title: String,
    work: String,
    plan: Option<Plan>,
}

/// `changes/<name>/change.toml`.
#[derive(Serialize)]
struct Written<'a> {
    title: &'a str,
    work: &'a str,
    /// The version of the maker's source it was made on.
    based_on: &'a str,
    checks: &'a [String],
    files: Vec<String>,
}

impl Guard {
    /// The guard for work on the repository `repo`, or `None` when that is not a copy.
    ///
    /// # Errors
    /// When it is a copy this daemon cannot judge, or one that no longer is as its maker
    /// shipped it: no change to it could pass.
    pub(super) fn of(item: &Item, repo: &Path) -> Result<Option<Self>, String> {
        let source = colony_graft::carried();
        Self::with(source.map_err(|e| e.to_string()), item, repo)
    }

    pub(super) fn with(
        source: Result<Source, String>,
        item: &Item,
        repo: &Path,
    ) -> Result<Option<Self>, String> {
        let base = format!("refs/heads/{}", item.filing.base);
        if !colony_graft::is_copy(repo, &base) {
            return Ok(None);
        }
        let on = |why: String| {
            format!(
                "{} is a copy, and its {} cannot be judged: {why}",
                item.filing.repo.display(),
                item.filing.base
            )
        };
        let source = source.map_err(on)?;
        let checked = source
            .check_tree(repo, &base)
            .map_err(|e| on(e.to_string()))?;
        if !checked.core.is_empty() {
            return Err(on(format!(
                "protected parts of it were changed. Put them back, or remove GRAFT.lock to give \
                 up the maker's fixes and this check:\n\n{}",
                listed(&checked)
            )));
        }
        let record = Record {
            folder: format!("{CHANGES}{}/", name(&item.filing.title, item.id)),
            title: item.filing.title.clone(),
            work: item.address().to_string(),
            plan: item.plan.clone(),
        };
        Ok(Some(Self {
            version: checked.version,
            base,
            record: (!item.filing.factory.writes()).then_some(record),
            source,
        }))
    }

    /// Why `tree`, a commit or a tree of `repo`, may not be in the copy.
    pub(super) fn refuses(&self, repo: &Path, tree: &str) -> Option<String> {
        match self.source.check_tree(repo, tree) {
            Ok(checked) if checked.core.is_empty() => None,
            Ok(checked) => Some(format!(
                "it changes protected parts of this copy:\n\n{}\n\nPut them back as they were. {}",
                listed(&checked),
                self.open()
            )),
            Err(e) => Some(e.to_string()),
        }
    }

    /// Judge the change in `tree`'s index, and add what is saved with it.
    pub(super) fn admit(&self, tree: &Tree) -> Result<(), String> {
        // First, as it also refuses links: what is saved could be written through one.
        if let Some(why) = self.refuses(&tree.dir, &staged_tree(&tree.dir)?) {
            return Err(why);
        }
        self.record.as_ref().map_or(Ok(()), |r| self.save(r, tree))
    }

    fn save(&self, record: &Record, tree: &Tree) -> Result<(), String> {
        let plan = record.plan.as_ref().ok_or("it has no plan")?;
        let folder = &record.folder;
        let others = index_diff(&tree.dir, "HEAD", "AMT")?;
        if let Some(other) = others
            .iter()
            .find(|n| n.starts_with(CHANGES) && !n.starts_with(folder.as_str()))
        {
            return Err(format!(
                "it changes {other}, which belongs to another change. Yours are written down in {folder}"
            ));
        }
        let copied = format!("{folder}copied");
        let said = staged_file(&tree.dir, &copied).ok_or_else(|| {
            format!(
                "{copied} is missing. {}",
                "Write in it which files of the project you copied code from, or `none`"
            )
        })?;
        sources(&said, |path| {
            staged_file(&tree.dir, path).is_some() || super::git::has(&tree.dir, &self.base, path)
        })
        .map_err(|why| format!("{copied}: {why}"))?;

        let from = super::git::fork(&tree.dir, &self.base)?;
        let written = Written {
            title: &record.title,
            work: &record.work,
            based_on: &self.version,
            checks: &plan.checks,
            files: index_diff(&tree.dir, &from, "ACDMRT")?
                .into_iter()
                .filter(|n| !n.starts_with(CHANGES))
                .collect(),
        };
        let written = toml::to_string_pretty(&written).map_err(|e| e.to_string())?;
        tree.add_file(
            &format!("{folder}change.toml"),
            &format!("# Written by Colony's factory with the change. Do not edit.\n\n{written}"),
        )?;
        tree.add_file(
            &format!("{folder}reason.md"),
            &format!("# {}\n\n{}\n", record.title, plan.spec.trim()),
        )
    }

    fn open(&self) -> String {
        format!(
            "Only these may change:\n\n{}",
            self.source
                .lock
                .open
                .iter()
                .map(|p| format!("- {p}\n"))
                .collect::<String>()
        )
    }

    /// What the planner and the builder are told about the copy.
    fn about(&self) -> String {
        format!(
            "\n# This is a copy of {}\n\nThe project is someone's own copy of {} {}. GRAFT.md in it \
             says how to change it. {}\nA path that ends in / is a folder. A change to anything else \
             is refused.",
            self.source.lock.app,
            self.source.lock.app,
            self.version,
            self.open()
        )
    }

    pub(super) fn planner_brief(&self) -> String {
        let checks = &self.source.manifest.build.checks;
        let mut brief = format!(
            "{} If the request needs more than that, plan the nearest thing the open parts allow, \
             and begin the spec with what is left out and why.",
            self.about()
        );
        if !checks.is_empty() {
            brief.push_str(&format!(
                " The maker's own checks are added to yours, so leave them out:\n\n{}",
                checks.join("\n")
            ));
        }
        brief.push('\n');
        brief
    }

    pub(super) fn builder_brief(&self) -> String {
        let copied = self.record.as_ref().map_or_else(String::new, |r| {
            format!(
                " Write {}copied as well: one line for each file of the project that you copied \
                 code from, with its path, or the one word `none`. A later fix to that code has to \
                 find your copy of it, so leave none out. The other files in that folder are \
                 written for you.",
                r.folder
            )
        });
        format!("{}{copied}\n", self.about())
    }

    /// The plan with the maker's checks before its own.
    pub(super) fn with_checks(&self, mut plan: Plan) -> Plan {
        let makers = &self.source.manifest.build.checks;
        plan.checks.retain(|c| !makers.contains(c));
        plan.checks.splice(0..0, makers.iter().cloned());
        plan
    }

    /// What you are told of the copy before you merge.
    pub(super) fn note(&self, tree: &Tree) -> String {
        let copied = self.record.as_ref().and_then(|r| {
            let said = staged_file(&tree.dir, &format!("{}copied", r.folder))?;
            let from = sources(&said, |_| true).ok()?;
            Some(if from.is_empty() {
                " The builder says it copied no code from the rest of the project.".to_string()
            } else {
                format!(" The builder says it copied code from {}.", from.join(", "))
            })
        });
        format!(
            "\n\n# Your copy\n\nOnly open parts of {} {} change.{}",
            self.source.lock.app,
            self.version,
            copied.unwrap_or_default()
        )
    }
}

fn listed(checked: &Checked) -> String {
    let mut lines: Vec<String> = checked.core.iter().map(|l| format!("- {l}")).collect();
    let more = lines.len().saturating_sub(LISTED_MAX);
    lines.truncate(LISTED_MAX);
    if more > 0 {
        lines.push(format!("- and {more} more"));
    }
    lines.join("\n")
}

/// The name of a change: its title in lower case with dashes, and its number, which no other
/// change of this Colony has.
fn name(title: &str, id: u64) -> String {
    let mut words = String::new();
    for c in title.chars() {
        if c.is_ascii_alphanumeric() {
            words.push(c.to_ascii_lowercase());
        } else if !words.is_empty() && !words.ends_with('-') {
            words.push('-');
        }
        if words.len() >= NAME_MAX {
            break;
        }
    }
    let words = words.trim_end_matches('-');
    if words.is_empty() {
        format!("change-{id}")
    } else {
        format!("{words}-{id}")
    }
}

/// The paths a builder says it copied from. Each must be one the project `has`.
fn sources(said: &str, has: impl Fn(&str) -> bool) -> Result<Vec<String>, String> {
    let lines: Vec<&str> = said
        .lines()
        .map(|l| l.trim().trim_start_matches("./"))
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .collect();
    match lines.as_slice() {
        [] => Err("it says nothing; write `none` if you copied no code".to_string()),
        [one] if one.eq_ignore_ascii_case("none") => Ok(Vec::new()),
        lines => lines
            .iter()
            .map(|l| {
                if has(l) {
                    Ok((*l).to_string())
                } else {
                    Err(format!(
                        "there is no file {l}. Name one path a line, or only `none`"
                    ))
                }
            })
            .collect(),
    }
}

#[cfg(test)]
mod tests;
