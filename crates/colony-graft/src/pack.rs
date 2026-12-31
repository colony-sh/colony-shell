//! Packing the source into a build, and writing it out again.

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use flate2::{read::GzDecoder, write::GzEncoder, Compression};

use crate::manifest::{plain, print_of, within, Lock, Manifest, LOCK, MANIFEST, SIGNATURE};
use crate::sign::is_signed;
use crate::{At, Error, Result};

/// What [`pack`] made.
#[derive(Debug)]
pub struct Packed {
    /// The archive for [`crate::carry`].
    pub archive: Vec<u8>,
    /// The files in it that came from the repository.
    pub files: Vec<PathBuf>,
}

/// A file of the source.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct File {
    pub content: Vec<u8>,
    pub exec: bool,
}

/// An app's source, as a build carries it.
#[derive(Debug, Clone)]
pub struct Source {
    pub manifest: Manifest,
    pub lock: Lock,
    /// Every file by path, the lock and its signature included.
    pub(crate) files: BTreeMap<String, File>,
}

/// Run git in `dir`, with none of the caller's git environment and no hooks or helpers.
pub(crate) fn git(dir: &Path, args: &[&str]) -> Result<Vec<u8>> {
    git_fed(dir, args, Stdio::null())
}

/// [`git`], reading `input`.
pub(crate) fn git_fed(dir: &Path, args: &[&str], input: Stdio) -> Result<Vec<u8>> {
    let failed = |said: String| Error::Command {
        command: format!("git {}", args.first().unwrap_or(&"")),
        said,
    };
    let mut cmd = Command::new("git");
    for var in ["GIT_DIR", "GIT_WORK_TREE", "GIT_INDEX_FILE", "GIT_PREFIX"] {
        cmd.env_remove(var);
    }
    let out = cmd
        .arg("-C")
        .arg(dir)
        // A container builds from a checkout that belongs to another user.
        .args(["-c", "safe.directory=*"])
        .args(["-c", "core.hooksPath=/dev/null"])
        .args(["-c", "core.fsmonitor=false"])
        .args(["-c", "core.autocrlf=false"])
        .args(["-c", "commit.gpgsign=false"])
        .args(args)
        .stdin(input)
        .output()
        .map_err(|e| failed(e.to_string()))?;
    if out.status.success() {
        Ok(out.stdout)
    } else {
        Err(failed(
            String::from_utf8_lossy(&out.stderr).trim().to_string(),
        ))
    }
}

pub(crate) fn read(path: &Path) -> Result<File> {
    let exec = path.metadata().at(path)?.permissions().mode() & 0o100 != 0;
    let content = std::fs::read(path).at(path)?;
    Ok(File { content, exec })
}

/// The files git tracks in `root` that the source is made of: never one git does not know,
/// which could be anything you keep there.
fn tracked(root: &Path, manifest: &Manifest) -> Result<BTreeMap<String, File>> {
    let mut files = BTreeMap::new();
    for name in git(root, &["ls-files", "-z"])?.split(|b| *b == 0) {
        let name = std::str::from_utf8(name)
            .map_err(|_| Error::Malformed("a tracked file's name is not UTF-8".to_string()))?;
        if name.is_empty()
            || name == LOCK
            || name == SIGNATURE
            || within(&manifest.source.leave_out, name)
        {
            continue;
        }
        plain(name)?;
        let path = root.join(name);
        if path.symlink_metadata().at(&path)?.is_symlink() {
            return Err(Error::Malformed(format!(
                "{name} is a symbolic link, which the source cannot hold"
            )));
        }
        files.insert(name.to_string(), read(&path)?);
    }
    Ok(files)
}

fn commit(root: &Path) -> Result<String> {
    let head = git(root, &["rev-parse", "HEAD"])?;
    let mut commit = String::from_utf8_lossy(&head).trim().to_string();
    if !git(root, &["status", "--porcelain", "--untracked-files=no"])?.is_empty() {
        commit.push_str("+changes");
    }
    Ok(commit)
}

/// A lock for the files of `root` as they are now.
pub(crate) fn lock_now(root: &Path, version: &str) -> Result<Lock> {
    let manifest = manifest_in(root)?;
    let files = tracked(root, &manifest)?;
    new_lock(root, version, &manifest, &files)
}

fn new_lock(
    root: &Path,
    version: &str,
    manifest: &Manifest,
    files: &BTreeMap<String, File>,
) -> Result<Lock> {
    Ok(Lock {
        app: manifest.app.name.clone(),
        version: version.to_string(),
        commit: commit(root)?,
        open: manifest.open.paths.clone(),
        files: files
            .iter()
            .map(|(name, f)| (name.clone(), print_of(&f.content, f.exec)))
            .collect(),
    })
}

fn manifest_in(root: &Path) -> Result<Manifest> {
    let path = root.join(MANIFEST);
    Manifest::parse(&std::fs::read_to_string(&path).at(&path)?)
}

/// The lock in `root`, with its signature, if it still describes everything that is protected
/// there. In a copy it does, and goes on into what the copy builds. In the maker's repository
/// it is out of date between releases.
fn standing_lock(root: &Path, files: &BTreeMap<String, File>) -> Option<Vec<(String, File)>> {
    let file = read(&root.join(LOCK)).ok()?;
    let lock = Lock::parse(std::str::from_utf8(&file.content).ok()?).ok()?;
    let core = |name: &&String| !lock.is_open(name);
    let same = files.keys().filter(core).eq(lock.files.keys().filter(core))
        && files.iter().all(|(name, f)| {
            lock.is_open(name) || lock.files.get(name) == Some(&print_of(&f.content, f.exec))
        });
    same.then(|| {
        let signature = read(&root.join(SIGNATURE)).ok();
        [(LOCK, Some(file)), (SIGNATURE, signature)]
            .into_iter()
            .filter_map(|(name, f)| Some((name.to_string(), f?)))
            .collect()
    })
}

/// Pack the source in the git repository `root` for a build of `version`.
///
/// # Errors
/// When `root` is not a git repository with a manifest, or a file cannot be read.
pub fn pack(root: &Path, version: &str) -> Result<Packed> {
    packed(root, version, |_| true)
}

/// Pack what it takes to judge a copy and no more: the manifest, the lock and its signature.
///
/// # Errors
/// As [`pack`].
pub fn pack_list(root: &Path, version: &str) -> Result<Packed> {
    packed(root, version, |name| {
        matches!(name, MANIFEST | LOCK | SIGNATURE)
    })
}

fn packed(root: &Path, version: &str, keep: fn(&str) -> bool) -> Result<Packed> {
    let manifest = manifest_in(root)?;
    let mut files = tracked(root, &manifest)?;
    let from: Vec<PathBuf> = files.keys().map(|name| root.join(name)).collect();
    match standing_lock(root, &files) {
        Some(lock) => files.extend(lock),
        None => {
            let content = new_lock(root, version, &manifest, &files)?.render()?;
            let file = File {
                content: content.into_bytes(),
                exec: false,
            };
            files.insert(LOCK.to_string(), file);
        }
    }

    let write = |e: std::io::Error| Error::Malformed(format!("the archive: {e}"));
    let mut tar = tar::Builder::new(GzEncoder::new(Vec::new(), Compression::best()));
    for (name, file) in files.iter().filter(|(name, _)| keep(name)) {
        let mut header = tar::Header::new_gnu();
        header.set_size(file.content.len() as u64);
        header.set_mode(if file.exec { 0o755 } else { 0o644 });
        tar.append_data(&mut header, name, file.content.as_slice())
            .map_err(write)?;
    }
    let archive = tar
        .into_inner()
        .and_then(GzEncoder::finish)
        .map_err(write)?;
    Ok(Packed {
        archive,
        files: from,
    })
}

impl Source {
    /// Read an archive [`pack`] made.
    ///
    /// # Errors
    /// When it is not one.
    pub fn read(archive: &[u8]) -> Result<Self> {
        let bad = |e: std::io::Error| Error::Malformed(format!("the carried source: {e}"));
        let mut files = BTreeMap::new();
        for entry in tar::Archive::new(GzDecoder::new(archive))
            .entries()
            .map_err(bad)?
        {
            let mut entry = entry.map_err(bad)?;
            let name = entry.path().map_err(bad)?.to_string_lossy().into_owned();
            plain(&name)?;
            let exec = entry.header().mode().map_err(bad)? & 0o100 != 0;
            let mut content = Vec::new();
            entry.read_to_end(&mut content).map_err(bad)?;
            files.insert(name, File { content, exec });
        }
        let text = |name: &str| {
            files
                .get(name)
                .and_then(|f| std::str::from_utf8(&f.content).ok())
                .ok_or_else(|| Error::Malformed(format!("the carried source has no {name}")))
        };
        Ok(Self {
            manifest: Manifest::parse(text(MANIFEST)?)?,
            lock: Lock::parse(text(LOCK)?)?,
            files,
        })
    }

    /// How many files it has, and their size in bytes.
    pub fn size(&self) -> (usize, usize) {
        let bytes = self.files.values().map(|f| f.content.len()).sum();
        (self.files.len(), bytes)
    }

    /// Whether the maker named in its own manifest signed its lock.
    ///
    /// # Errors
    /// When `ssh-keygen` cannot be run.
    pub fn is_signed(&self) -> Result<bool> {
        let (Some(lock), Some(signature)) = (self.files.get(LOCK), self.files.get(SIGNATURE))
        else {
            return Ok(false);
        };
        is_signed(&self.manifest.maker.key, &lock.content, &signature.content)
    }

    /// Write the source to `dir` as a new git repository with one commit.
    ///
    /// # Errors
    /// When `dir` exists and is not an empty folder, or cannot be written.
    pub fn eject(&self, dir: &Path) -> Result<()> {
        let missing = |name: &String| !self.lock.is_open(name) && !self.files.contains_key(name);
        if self.lock.files.keys().any(missing) {
            return Err(Error::NoSource);
        }
        let taken = match dir.read_dir() {
            Ok(mut entries) => entries.next().is_some(),
            Err(e) => e.kind() != std::io::ErrorKind::NotFound,
        };
        if taken {
            return Err(Error::Refused(format!(
                "{} is already there; name a new folder",
                dir.display()
            )));
        }
        for (name, file) in &self.files {
            let path = dir.join(name);
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent).at(parent)?;
            }
            std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(if file.exec { 0o755 } else { 0o644 })
                .open(&path)
                .and_then(|mut f| f.write_all(&file.content))
                .at(&path)?;
        }
        let message = format!(
            "{} {}, as it carried itself\n\nFrom commit {}.",
            self.lock.app, self.lock.version, self.lock.commit
        );
        git(dir, &["init", "-q", "-b", "main"])?;
        // Forced: an ignored file that is part of the source has to stay part of it.
        git(dir, &["add", "-A", "-f"])?;
        let commit = ["commit", "-q", "-m", &message];
        // Someone with no name set in git still gets a first commit.
        git(dir, &commit).or_else(|_| {
            let mut named = vec![
                "-c",
                "user.name=Colony",
                "-c",
                "user.email=graft@colony.invalid",
            ];
            named.extend(commit);
            git(dir, &named)
        })?;
        Ok(())
    }
}
