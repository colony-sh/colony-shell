//! The manifest and the lock.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::{Error, Result};

/// The manifest's file name.
pub const MANIFEST: &str = "GRAFT.toml";
/// The lock's file name.
pub const LOCK: &str = "GRAFT.lock";
/// The file name of the lock's signature.
pub const SIGNATURE: &str = "GRAFT.lock.sig";

/// `GRAFT.toml`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Manifest {
    pub app: App,
    #[serde(default)]
    pub maker: Maker,
    pub build: Build,
    pub open: Open,
    pub core: Core,
    pub permissions: Permissions,
    #[serde(default)]
    pub source: SourceRules,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct App {
    pub name: String,
    pub purpose: String,
    /// The licence a copy is under.
    pub licence: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Maker {
    /// The SSH public key that signs releases, or nothing before the first one.
    #[serde(default)]
    pub key: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Build {
    pub toolchain: String,
    pub command: String,
    #[serde(default)]
    pub checks: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Open {
    pub paths: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Core {
    /// Why the rest is protected.
    pub why: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Permissions {
    pub note: String,
}

/// What is tracked in the maker's repository and is no part of the carried source.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SourceRules {
    #[serde(default)]
    pub leave_out: Vec<String>,
}

impl Manifest {
    /// Read a manifest.
    ///
    /// # Errors
    /// When it is not one, or a path in it could mean something outside the source.
    pub fn parse(text: &str) -> Result<Self> {
        let manifest: Self =
            toml::from_str(text).map_err(|e| Error::Malformed(format!("{MANIFEST}: {e}")))?;
        let paths = manifest.open.paths.iter();
        for path in paths.chain(&manifest.source.leave_out) {
            plain(path.strip_suffix('/').unwrap_or(path))?;
        }
        Ok(manifest)
    }
}

/// Refuse a path that is not a plain relative one with `/` between its parts.
pub(crate) fn plain(path: &str) -> Result<()> {
    let ok = !path.contains(['\\', '\0'])
        && path
            .split('/')
            .all(|part| !matches!(part, "" | "." | "..") && !part.eq_ignore_ascii_case(".git"));
    ok.then_some(())
        .ok_or_else(|| Error::Malformed(format!("{path:?} is not a path inside the source")))
}

/// Whether `path` is one of `list`, or in a folder of it. A folder ends in `/`.
pub(crate) fn within(list: &[String], path: &str) -> bool {
    list.iter().any(|entry| {
        if entry.ends_with('/') {
            path.starts_with(entry.as_str())
        } else {
            path == entry
        }
    })
}

/// `GRAFT.lock`: the source as its maker shipped it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Lock {
    pub app: String,
    pub version: String,
    /// The maker's commit, with `+changes` when it had uncommitted ones.
    pub commit: String,
    pub open: Vec<String>,
    /// Path to the SHA-256 of its content, then ` exec` when the file can be run.
    pub files: BTreeMap<String, String>,
}

impl Lock {
    /// Read a lock.
    ///
    /// # Errors
    /// When it is not one.
    pub fn parse(text: &str) -> Result<Self> {
        toml::from_str(text).map_err(|e| Error::Malformed(format!("{LOCK}: {e}")))
    }

    /// The lock as its file holds it.
    ///
    /// # Errors
    /// When it cannot be written as TOML.
    pub fn render(&self) -> Result<String> {
        let body = toml::to_string(self).map_err(|e| Error::Malformed(format!("{LOCK}: {e}")))?;
        Ok(format!(
            "# Every file as its maker shipped it. Written by graft; do not edit.\n\n{body}"
        ))
    }

    /// Whether a copy may change `path`.
    pub fn is_open(&self, path: &str) -> bool {
        within(&self.open, path)
    }
}

/// What a lock says of a file: its SHA-256, and whether it can be run.
pub(crate) fn print_of(content: &[u8], exec: bool) -> String {
    let hash = hex::encode(Sha256::digest(content));
    if exec {
        format!("{hash} exec")
    } else {
        hash
    }
}
