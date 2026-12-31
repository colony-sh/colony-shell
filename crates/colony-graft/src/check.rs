//! Checking a copy against what its maker shipped.

use std::collections::BTreeMap;
use std::path::Path;

use crate::manifest::{plain, print_of, Lock, LOCK, SIGNATURE};
use crate::pack::{read, Source};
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
    fn trusted_lock(&self, dir: &Path) -> Result<Lock> {
        let path = dir.join(LOCK);
        let lock = std::fs::read(&path).at(&path)?;
        let ours = self.files.get(LOCK).is_some_and(|f| f.content == lock);
        let signed = || {
            std::fs::read(dir.join(SIGNATURE)).map_or(Ok(false), |s| {
                is_signed(&self.manifest.maker.key, &lock, &s)
            })
        };
        if !ours && !signed()? {
            return Err(Error::Refused(format!(
                "{LOCK} is neither the one this {} carries nor signed by its maker",
                self.lock.app
            )));
        }
        let lock = std::str::from_utf8(&lock)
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
        let lock = self.trusted_lock(dir)?;
        let mut found = BTreeMap::new();
        walk(dir, "", &mut found)?;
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
                Some(_) if plain(name).is_err() => {
                    note(name, "has a name that is not plain", false)
                }
                Some(print) if shipped == Some(print) => {}
                Some(_) if shipped.is_some() => note(name, "was changed", true),
                Some(_) if lock.is_open(name) => note(name, "is new", true),
                Some(_) => note(name, "is new and outside the open parts", false),
            }
        }
        for name in lock.files.keys().filter(|n| !found.contains_key(*n)) {
            note(name, "was removed", true);
        }
        Ok(checked)
    }
}
