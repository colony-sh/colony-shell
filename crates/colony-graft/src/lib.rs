//! Graft: Colony carries its own source, hands out a copy, and checks what a copy changed.
//!
//! | File | Says |
//! | --- | --- |
//! | `GRAFT.toml` | the manifest: what is open, how it builds, who made it |
//! | `GRAFT.lock` | the hash of every shipped file and the open paths, as the maker shipped them |
//! | `GRAFT.lock.sig` | the maker's SSH signature of the lock, once there is a signed release |
//!
//! A build packs the source with [`pack`]; the program hands it over with [`carry`]. What
//! judges a copy is always the source carried by the running program, never the copy's own
//! word: see [`Source::check`].

mod check;
mod cli;
mod embed;
mod manifest;
mod pack;
mod sign;

use std::path::PathBuf;
use std::sync::OnceLock;

pub use check::{is_copy, Checked};
pub use cli::run;
pub use embed::{embed, Embed};
pub use manifest::{Lock, Manifest, LOCK, MANIFEST, SIGNATURE};
pub use pack::{pack, pack_list, Packed, Source};
pub use sign::sign;

/// What can go wrong.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// The running program was built without its source.
    #[error(
        "this Colony carries no source. A release build does, and so does one made with COLONY_CARRY_SOURCE=1"
    )]
    NoSource,
    /// A file could not be read or written.
    #[error("{}: {source}", path.display())]
    Io {
        path: PathBuf,
        source: std::io::Error,
    },
    /// A command such as git could not be run, or failed.
    #[error("{command}: {said}")]
    Command { command: String, said: String },
    /// A manifest, lock or archive does not say what it should.
    #[error("{0}")]
    Malformed(String),
    /// The copy is not one this Colony can vouch for.
    #[error("REFUSED: {0}")]
    Refused(String),
}

/// A result whose error is [`enum@Error`].
pub type Result<T> = std::result::Result<T, Error>;

pub(crate) trait At<T> {
    /// Name the path an I/O error is about.
    fn at(self, path: impl Into<PathBuf>) -> Result<T>;
}

impl<T> At<T> for std::io::Result<T> {
    fn at(self, path: impl Into<PathBuf>) -> Result<T> {
        self.map_err(|source| Error::Io {
            path: path.into(),
            source,
        })
    }
}

static CARRIED: OnceLock<&'static [u8]> = OnceLock::new();

/// Hand over the source this program was built with, as [`pack`] wrote it. Empty for none.
pub fn carry(archive: &'static [u8]) {
    let _ = CARRIED.set(archive);
}

/// The source this program carries.
///
/// # Errors
/// [`Error::NoSource`] when it was built without any.
pub fn carried() -> Result<Source> {
    let archive = CARRIED.get().filter(|a| !a.is_empty());
    Source::read(archive.ok_or(Error::NoSource)?)
}

#[cfg(test)]
mod tests;
