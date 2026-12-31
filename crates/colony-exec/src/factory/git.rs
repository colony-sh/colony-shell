//! The git the factory line runs on this machine. Hooks and signing are off for every
//! command: nothing a station wrote is ever executed here.

use std::ffi::OsStr;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use super::guard::Guard;

fn git(dir: &Path) -> Command {
    let mut cmd = Command::new("git");
    for var in ["GIT_DIR", "GIT_WORK_TREE", "GIT_INDEX_FILE", "GIT_PREFIX"] {
        cmd.env_remove(var);
    }
    cmd.env("GIT_TERMINAL_PROMPT", "0")
        .env("LC_ALL", "C")
        .arg("-C")
        .arg(dir)
        .args(["-c", "core.hooksPath=/dev/null"])
        .args(["-c", "commit.gpgsign=false"])
        .args(["-c", "core.fsmonitor=false"])
        .args(["-c", "core.quotePath=false"])
        .args(["-c", "user.name=Colony factory"])
        .args(["-c", "user.email=factory@colony.invalid"])
        .stdin(Stdio::null());
    cmd
}

fn done(out: std::io::Result<Output>) -> Result<Vec<u8>, String> {
    let out = out.map_err(|e| format!("git: {e}"))?;
    if out.status.success() {
        return Ok(out.stdout);
    }
    let said = [&out.stderr, &out.stdout]
        .map(|b| String::from_utf8_lossy(b).trim().to_string())
        .join("\n");
    Err(format!("git: {}", said.trim()))
}

fn text(dir: &Path, args: &[&str]) -> Result<String, String> {
    done(git(dir).args(args).output()).map(|b| String::from_utf8_lossy(&b).trim_end().to_string())
}

/// The top directory of the repository `dir` is in.
pub fn top(dir: &Path) -> Result<PathBuf, String> {
    text(dir, &["rev-parse", "--show-toplevel"]).map(PathBuf::from)
}

/// The branch checked out in `repo`.
pub fn current_branch(repo: &Path) -> Result<String, String> {
    text(repo, &["symbolic-ref", "--short", "HEAD"])
        .map_err(|_| "no branch is checked out; name one with --base".to_string())
}

/// The commit a local branch is at.
pub fn branch_head(repo: &Path, branch: &str) -> Result<String, String> {
    let spec = format!("refs/heads/{branch}^{{commit}}");
    text(repo, &["rev-parse", "--verify", "--quiet", &spec])
        .map_err(|_| format!("no branch {branch} with a commit in {}", repo.display()))
}

/// Write the files of `commit` to a fresh `to`: no git directory, and no `.factory`, which
/// another factory may keep its scenarios in.
pub fn export(repo: &Path, commit: &str, to: &Path) -> Result<(), String> {
    let _ = std::fs::remove_dir_all(to);
    std::fs::create_dir_all(to).map_err(|e| format!("{}: {e}", to.display()))?;
    let index = to.with_extension("index");
    let mut prefix = to.as_os_str().to_os_string();
    prefix.push("/");
    let written = done(
        git(repo)
            .env("GIT_INDEX_FILE", &index)
            .args(["read-tree", commit])
            .output(),
    )
    .and_then(|_| {
        let mut arg = OsStr::new("--prefix=").to_os_string();
        arg.push(&prefix);
        done(
            git(repo)
                .env("GIT_INDEX_FILE", &index)
                .args(["checkout-index", "-a", "-f", "-q"])
                .arg(arg)
                .output(),
        )
    });
    let _ = std::fs::remove_file(&index);
    let _ = std::fs::remove_dir_all(to.join(".factory"));
    written.map(|_| ())
}

fn names(listing: &str) -> Vec<String> {
    let names = listing.split('\0').filter(|n| !n.is_empty());
    names.map(String::from).collect()
}

/// What is in `dir`'s index, as a tree.
pub(super) fn staged_tree(dir: &Path) -> Result<String, String> {
    text(dir, &["write-tree"])
}

/// The files in which `dir`'s index differs from `from` in one of the ways `kinds` has the
/// letters of (git's `--diff-filter`).
pub(super) fn index_diff(dir: &Path, from: &str, kinds: &str) -> Result<Vec<String>, String> {
    let filter = format!("--diff-filter={kinds}");
    let args = ["diff", "--cached", "--name-only", "-z", "--no-renames"];
    text(dir, &[&args[..], &[&filter, from]].concat()).map(|n| names(&n))
}

/// A file as `dir`'s index has it.
pub(super) fn staged_file(dir: &Path, path: &str) -> Option<String> {
    text(dir, &["cat-file", "blob", &format!(":{path}")]).ok()
}

/// Whether the commit `at` has the file `path`.
pub(super) fn has(dir: &Path, at: &str, path: &str) -> bool {
    text(dir, &["cat-file", "blob", &format!("{at}:{path}")]).is_ok()
}

/// Where `dir`'s branch left `base`.
pub(super) fn fork(dir: &Path, base: &str) -> Result<String, String> {
    text(dir, &["merge-base", base, "HEAD"])
}

/// The worktree a piece of work is built in, on its own branch.
pub struct Tree {
    pub dir: PathBuf,
    /// Judges every change before it is committed, when the repository is a copy.
    pub(super) guard: Option<Guard>,
    repo: PathBuf,
    branch: String,
}

impl Tree {
    /// Name a worktree without opening it.
    pub fn new(repo: &Path, dir: PathBuf, branch: String) -> Self {
        Self {
            dir,
            guard: None,
            repo: repo.to_path_buf(),
            branch,
        }
    }

    /// Open it, clean, creating it on a new branch from `base` the first time. `known`: this
    /// line has made commits on the branch, so it may exist without its worktree.
    pub fn open(&self, base: &str, known: bool) -> Result<(), String> {
        if self.dir.join(".git").exists() {
            // A step that died may have left a merge or files behind.
            let _ = text(&self.dir, &["merge", "--abort"]);
            text(&self.dir, &["reset", "-q", "--hard"])?;
            text(&self.dir, &["clean", "-fdxq"])?;
            return Ok(());
        }
        let dir = self.dir.display().to_string();
        text(&self.repo, &["worktree", "prune"])?;
        let exists = branch_head(&self.repo, &self.branch).is_ok();
        if exists && !known {
            return Err(format!(
                "branch {} already exists in {}; rename or delete it",
                self.branch,
                self.repo.display()
            ));
        }
        if exists {
            text(&self.repo, &["worktree", "add", "-q", &dir, &self.branch])?;
        } else {
            let from = branch_head(&self.repo, base)?;
            text(
                &self.repo,
                &[
                    "worktree",
                    "add",
                    "-q",
                    "--no-track",
                    "-b",
                    &self.branch,
                    &dir,
                    &from,
                ],
            )?;
        }
        Ok(())
    }

    pub fn head(&self) -> Result<String, String> {
        text(&self.dir, &["rev-parse", "HEAD"])
    }

    /// Whether the branch has commits `base` does not.
    pub fn ahead_of(&self, base: &str) -> Result<bool, String> {
        let range = format!("refs/heads/{base}..HEAD");
        text(&self.dir, &["rev-list", "--count", &range]).map(|n| n != "0")
    }

    /// Whether all of the branch is in `base` already.
    pub fn landed(&self, base: &str) -> bool {
        let branch = format!("refs/heads/{}", self.branch);
        let base = format!("refs/heads/{base}");
        text(&self.repo, &["merge-base", "--is-ancestor", &branch, &base]).is_ok()
    }

    /// The branch's last commit, when an earlier step left it a change.
    pub fn leftover(&self, base: &str) -> Option<String> {
        let made = self.dir.join(".git").exists() && self.ahead_of(base).ok()?;
        made.then(|| self.head().ok()).flatten()
    }

    /// Whether `base` has commits the branch does not.
    pub fn behind(&self, base: &str) -> Result<bool, String> {
        let range = format!("HEAD..refs/heads/{base}");
        text(&self.dir, &["rev-list", "--count", &range]).map(|n| n != "0")
    }

    /// Apply a station's patch and commit it. Refused, with nothing changed, if it does not
    /// apply, touches `.factory` or the guard refuses it; git itself refuses `.git` and anything outside the tree.
    pub fn commit_patch(&self, patch: &[u8], message: &str) -> Result<(), String> {
        let mut child = git(&self.dir)
            .args(["apply", "--index", "--binary", "--whitespace=nowarn", "-"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| format!("git: {e}"))?;
        let sent = child.stdin.take().map(|mut pipe| pipe.write_all(patch));
        done(child.wait_with_output())?;
        if let Some(Err(e)) = sent {
            return Err(format!("git apply: {e}"));
        }
        let names = text(
            &self.dir,
            &["diff", "--cached", "--name-only", "-z", "--no-renames"],
        )?;
        let sealed = names.split('\0').find(|n| {
            n.split('/')
                .next()
                .is_some_and(|d| d.eq_ignore_ascii_case(".factory"))
        });
        if let Some(name) = sealed {
            text(&self.dir, &["reset", "-q", "--hard"])?;
            return Err(format!(
                "the change touches {name}, which belongs to the factory"
            ));
        }
        if let Some(Err(why)) = self.guard.as_ref().map(|g| g.admit(self)) {
            text(&self.dir, &["reset", "-q", "--hard"])?;
            return Err(why);
        }
        text(&self.dir, &["commit", "-q", "-m", message]).map(|_| ())
    }

    /// Write a file and add it to the index.
    pub(super) fn add_file(&self, path: &str, content: &str) -> Result<(), String> {
        let to = self.dir.join(path);
        to.parent()
            .map_or(Ok(()), std::fs::create_dir_all)
            .and_then(|()| std::fs::write(&to, content))
            .map_err(|e| format!("{}: {e}", to.display()))?;
        text(&self.dir, &["add", "-f", "--", path]).map(|_| ())
    }

    /// Bring `base` into the branch. Returns the files that conflict, which are then committed
    /// with their markers for the builder to resolve: its container has no git repository.
    pub fn merge_base(&self, base: &str) -> Result<Vec<String>, String> {
        let base_ref = format!("refs/heads/{base}");
        let message = format!("Merge {base} into {}", self.branch);
        let Err(why) = text(
            &self.dir,
            &["merge", "-q", "--no-ff", "-m", &message, &base_ref],
        ) else {
            return Ok(Vec::new());
        };
        let conflicts: Vec<String> =
            text(&self.dir, &["diff", "--name-only", "--diff-filter=U", "-z"])?
                .split('\0')
                .filter(|n| !n.is_empty())
                .map(String::from)
                .collect();
        if conflicts.is_empty() {
            let _ = text(&self.dir, &["merge", "--abort"]);
            return Err(why);
        }
        text(&self.dir, &["add", "-A"])?;
        text(&self.dir, &["commit", "-q", "-m", &message])?;
        Ok(conflicts)
    }

    /// Files whose change against `base` still has conflict markers.
    pub fn conflict_markers(&self, base: &str) -> Vec<String> {
        let range = format!("refs/heads/{base}...HEAD");
        // Exits 2 when it finds something, so the status says nothing here.
        let Ok(out) = git(&self.dir).args(["diff", "--check", &range]).output() else {
            return Vec::new();
        };
        String::from_utf8_lossy(&out.stdout)
            .lines()
            .filter(|l| l.contains("leftover conflict marker"))
            .map(String::from)
            .collect()
    }

    /// The branch's change since it left `base`.
    pub fn diff(&self, base: &str, stat: bool) -> Result<String, String> {
        let range = format!("refs/heads/{base}...HEAD");
        let form = if stat { "--stat" } else { "--patch" };
        text(
            &self.dir,
            &["diff", "--no-ext-diff", "--no-textconv", form, &range],
        )
    }

    /// Move `base` forward to the branch. Git refuses if that is not a fast-forward, or if
    /// uncommitted changes in a checkout of `base` are in the way.
    pub fn fast_forward(&self, base: &str) -> Result<(), String> {
        if current_branch(&self.repo).is_ok_and(|b| b == base) {
            let branch = format!("refs/heads/{}", self.branch);
            text(&self.repo, &["merge", "-q", "--ff-only", &branch])
        } else {
            let refspec = format!("refs/heads/{}:refs/heads/{base}", self.branch);
            text(&self.repo, &["fetch", "-q", ".", &refspec])
        }
        .map(|_| ())
    }

    /// Remove the worktree, and the branch when it is `merged`. Best effort.
    pub fn remove(&self, merged: bool) {
        let dir = self.dir.display().to_string();
        if self.dir.exists() {
            let _ = text(&self.repo, &["worktree", "remove", "--force", &dir]);
        }
        if merged {
            let _ = text(&self.repo, &["branch", "-q", "-D", &self.branch]);
        }
    }
}
