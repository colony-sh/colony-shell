//! Checking a copy against what its maker shipped.

use std::collections::BTreeMap;
use std::io::{Seek, Write};
use std::path::Path;

use crate::manifest::{plain, print_of, Lock, LOCK, SIGNATURE};
use crate::pack::{git, git_fed, read, Source};
use crate::sign::is_signed;
use crate::{At, Error, Result};

/// What a copy changed.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Checked {
    /// The version the copy is based on.
    pub version: String,
    /// Changes in the open parts, one line each.
    pub open: Vec<String>,
    /// Changes outside them, one line each. Any at all, and the copy is refused.
    pub core: Vec<String>,
}

/// Left behind by a build or a file manager, and never read by a build.
fn passed_over(name: &str) -> bool {
    matches!(name, ".git" | "target") || name.rsplit('/').next() == Some(".DS_Store")
}

/// Every file under `dir`, whether git knows it or not: an ignored file can change a build as
/// well as any. `None` for what is neither a file nor a folder.
fn walk(dir: &Path, under: &str, found: &mut BTreeMap<String, Option<String>>) -> Result<()> {
    for entry in dir.read_dir().at(dir)? {
        let entry = entry.at(dir)?;
        let path = entry.path();
        let name = entry.file_name();
        let name = name
            .to_str()
            .ok_or_else(|| Error::Refused(format!("{}: its name is not UTF-8", path.display())))?;
        let name = format!("{under}{name}");
        if passed_over(&name) {
            continue;
        }
        let kind = entry.file_type().at(&path)?;
        if kind.is_dir() {
            walk(&path, &format!("{name}/"), found)?;
        } else if kind.is_file() {
            let file = read(&path)?;
            found.insert(name, Some(print_of(&file.content, file.exec)));
        } else {
            found.insert(name, None);
        }
    }
    Ok(())
}

impl Source {
    /// The copy's lock, if this source can vouch for it: it is the very one carried here, or
    /// the maker this source names signed it.
    fn trusted_lock(&self, lock: &[u8], signature: Option<&[u8]>) -> Result<Lock> {
        let ours = self.files.get(LOCK).is_some_and(|f| f.content == lock);
        let signed =
            || signature.map_or(Ok(false), |s| is_signed(&self.manifest.maker.key, lock, s));
        if !ours && !signed()? {
            return Err(Error::Refused(format!(
                "{LOCK} is neither the one this {} carries nor signed by its maker",
                self.lock.app
            )));
        }
        let lock = std::str::from_utf8(lock)
            .map_err(|_| Error::Malformed(format!("{LOCK} is not text")))?;
        let lock = Lock::parse(lock)?;
        if lock.app != self.lock.app {
            return Err(Error::Refused(format!("it is a copy of {}", lock.app)));
        }
        Ok(lock)
    }

    /// Compare the copy in `dir` with what its maker shipped.
    ///
    /// # Errors
    /// [`Error::Refused`] when the copy's lock is not one to trust.
    pub fn check(&self, dir: &Path) -> Result<Checked> {
        let path = dir.join(LOCK);
        let lock = std::fs::read(&path).at(&path)?;
        let signature = std::fs::read(dir.join(SIGNATURE)).ok();
        let lock = self.trusted_lock(&lock, signature.as_deref())?;
        let mut found = BTreeMap::new();
        walk(dir, "", &mut found)?;
        Ok(compare(&lock, found))
    }

    /// Compare what git holds as `tree`, a commit or a tree in the repository `repo`, with
    /// what its maker shipped. Files that are not in it do not count, and nothing in it is
    /// passed over.
    ///
    /// # Errors
    /// [`Error::Refused`] when its lock is missing or not one to trust.
    pub fn check_tree(&self, repo: &Path, tree: &str) -> Result<Checked> {
        let lock =
            blob(repo, tree, LOCK).ok_or_else(|| Error::Refused(format!("{LOCK} is not there")))?;
        let signature = blob(repo, tree, SIGNATURE);
        let lock = self.trusted_lock(&lock, signature.as_deref())?;
        Ok(compare(&lock, listed(repo, tree)?))
    }
}

/// Whether what git holds as `tree` in `repo` is a copy: it has the lock of the version it
/// was made from.
pub fn is_copy(repo: &Path, tree: &str) -> bool {
    blob(repo, tree, LOCK).is_some()
}

fn blob(repo: &Path, tree: &str, name: &str) -> Option<Vec<u8>> {
    git(repo, &["cat-file", "blob", &format!("{tree}:{name}")]).ok()
}

/// Every file of a git tree, as [`walk`] gives those of a folder.
fn listed(repo: &Path, tree: &str) -> Result<BTreeMap<String, Option<String>>> {
    let odd = |what: &str| Error::Malformed(format!("git: {what}"));
    let listing = git(repo, &["ls-tree", "-r", "-z", "--full-tree", tree])?;
    let mut entries = Vec::new();
    for entry in listing.split(|b| *b == 0).filter(|e| !e.is_empty()) {
        let entry = std::str::from_utf8(entry)
            .map_err(|_| Error::Refused("a file's name is not UTF-8".to_string()))?;
        let (about, name) = entry.split_once('\t').ok_or_else(|| odd(entry))?;
        let mut about = about.split(' ');
        let (mode, _, id) = (about.next(), about.next(), about.next());
        entries.push((name, mode.unwrap_or_default(), id.unwrap_or_default()));
    }
    let regular = |mode: &str| matches!(mode, "100644" | "100755");
    let mut wanted = tempfile::tempfile().at(std::env::temp_dir())?;
    for (_, _, id) in entries.iter().filter(|(_, mode, _)| regular(mode)) {
        writeln!(wanted, "{id}").at(std::env::temp_dir())?;
    }
    wanted.rewind().at(std::env::temp_dir())?;
    let blobs = git_fed(repo, &["cat-file", "--batch"], wanted.into())?;

    let mut rest = blobs.as_slice();
    let mut found = BTreeMap::new();
    for (name, mode, _) in entries {
        if !regular(mode) {
            found.insert(name.to_string(), None);
            continue;
        }
        // `<id> blob <size>`, a line end, the content, a line end.
        let end = rest.iter().position(|b| *b == b'\n');
        let (head, after) = rest.split_at(end.ok_or_else(|| odd("a file is missing"))?);
        let size = std::str::from_utf8(head)
            .ok()
            .and_then(|h| h.rsplit(' ').next()?.parse::<usize>().ok())
            .filter(|size| after.len() >= size + 2)
            .ok_or_else(|| odd(&String::from_utf8_lossy(head)))?;
        let print = print_of(&after[1..=size], mode == "100755");
        found.insert(name.to_string(), Some(print));
        rest = &after[size + 2..];
    }
    Ok(found)
}

/// Sort what differs from `lock` into the open parts and the rest.
fn compare(lock: &Lock, mut found: BTreeMap<String, Option<String>>) -> Checked {
    found.remove(LOCK);
    found.remove(SIGNATURE);

    let mut checked = Checked {
        version: lock.version.clone(),
        ..Checked::default()
    };
    let mut note = |name: &str, what: &str, fits: bool| {
        let line = format!("{name} {what}");
        if fits && lock.is_open(name) {
            checked.open.push(line);
        } else {
            checked.core.push(line);
        }
    };
    for (name, print) in &found {
        let shipped = lock.files.get(name);
        match print {
            None => note(name, "is a link or a special file", false),
            Some(_) if plain(name).is_err() => note(name, "has a name that is not plain", false),
            Some(print) if shipped == Some(print) => {}
            Some(_) if shipped.is_some() => note(name, "was changed", true),
            Some(_) if lock.is_open(name) => note(name, "is new", true),
            Some(_) => note(name, "is new and outside the open parts", false),
        }
    }
    for name in lock.files.keys().filter(|n| !found.contains_key(*n)) {
        note(name, "was removed", true);
    }
    checked
}
