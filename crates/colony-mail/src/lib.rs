//! Colony's mail engine: it keeps a private copy of your mail on this machine, does to the
//! server what you do to that copy, and sends what you write.
//!
//! # Where mail is kept, and who sees it
//!
//! - Mail lives in `~/.colony/mail`, which only you can open. It never enters Colony's event
//!   log, which is permanent and which agents and the viewport read. This crate does not
//!   depend on the log, so it has no way to write there.
//! - Passwords live in the OS keychain.
//! - No agent and no model is given mail. Nothing here calls one.
//! - A message's HTML is cleaned as it arrives: no scripts, no forms and nothing that loads
//!   from the network, so opening a message tells its sender nothing.
//!
//! # Shape
//!
//! [`Mail`] answers the application's requests from the local copy, so none of them waits
//! for a server. One task per account syncs over IMAP, and one task sends over SMTP.

mod account;
mod imap;
mod message;
mod send;
mod service;
mod store;

pub use account::{Account, NewAccount, Provider, Security, Server, PROVIDERS};
pub use service::{Keychain, Mail, Vault};
pub use store::Store;

/// Why something about mail failed, in words for the person.
#[derive(Debug, thiserror::Error)]
pub enum MailError {
    /// The server refused the name or password.
    #[error("{0} did not accept this address and password")]
    Login(String),
    /// The server could not be reached, or stopped answering.
    #[error("cannot reach {host}: {why}")]
    Unreachable {
        /// The server's name.
        host: String,
        /// What went wrong.
        why: String,
    },
    /// The IMAP server refused a command, or the connection broke.
    #[error("mail server: {0}")]
    Imap(#[from] async_imap::error::Error),
    /// The SMTP server refused a message, or the connection broke.
    #[error("sending: {0}")]
    Smtp(#[from] lettre::transport::smtp::Error),
    /// The local copy could not be read or written.
    #[error("mail database: {0}")]
    Db(#[from] rusqlite::Error),
    /// A file could not be read or written.
    #[error("{0}")]
    Io(#[from] std::io::Error),
    /// The keychain refused.
    #[error("{0}")]
    Secret(#[from] colony_secure::SecureError),
    /// The request makes no sense as given.
    #[error("{0}")]
    Invalid(String),
}

/// The result of anything about mail.
pub type Result<T> = std::result::Result<T, MailError>;

pub(crate) fn invalid<T>(why: impl Into<String>) -> Result<T> {
    Err(MailError::Invalid(why.into()))
}

/// Milliseconds since 1970.
pub(crate) fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}
