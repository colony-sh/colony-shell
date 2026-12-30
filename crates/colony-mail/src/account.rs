//! Accounts, and the mail services whose servers are known.

use std::net::IpAddr;

use serde::{Deserialize, Serialize};

use crate::{invalid, Result};

/// How a connection is protected.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Security {
    /// TLS from the first byte.
    Tls,
    /// Plain at first, then TLS before anything private is sent. Refused if the server has none.
    Starttls,
    /// None. Only to this machine.
    None,
}

/// One server of an account.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Server {
    /// Its name.
    pub host: String,
    /// Its port.
    pub port: u16,
    /// How the connection is protected.
    pub security: Security,
}

impl Server {
    /// Refuses a server that would be sent a password in the clear.
    pub fn check(&self) -> Result<()> {
        let named = !self.host.is_empty()
            && self
                .host
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | ':'));
        if !named || self.port == 0 {
            return invalid(format!("'{}' is not a mail server's name", self.host));
        }
        let here = self.host.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback());
        if self.security == Security::None && !here {
            return invalid("a server on another machine needs TLS");
        }
        Ok(())
    }
}

/// An account to add, as the application sends it.
#[derive(Debug, Clone, Deserialize)]
pub struct NewAccount {
    /// The address.
    pub email: String,
    /// The name others see beside it.
    #[serde(default)]
    pub name: String,
    /// What the servers know you by, when it is not the address.
    #[serde(default)]
    pub username: Option<String>,
    /// An app password, for the services that have them.
    pub password: String,
    /// Where mail is read.
    pub imap: Server,
    /// Where mail is sent.
    pub smtp: Server,
}

/// An account that is set up. Its password is in the keychain.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Account {
    /// Its number here.
    pub id: i64,
    /// The address.
    pub email: String,
    /// The name others see beside it.
    pub name: String,
    /// What the servers know you by.
    pub username: String,
    /// Where mail is read.
    pub imap: Server,
    /// Where mail is sent.
    pub smtp: Server,
    /// Why the last sync failed, until one succeeds.
    pub error: Option<String>,
    /// When the last sync ended, in milliseconds since 1970.
    pub synced_at: Option<i64>,
}

impl Account {
    /// The keychain item its password is under.
    pub(crate) fn secret(&self) -> String {
        format!("MAIL_PASSWORD_{}", self.id)
    }

    /// Gmail keeps what you send by itself, so a second copy must not be put there.
    pub(crate) fn keeps_sent_mail(&self) -> bool {
        self.smtp.host.ends_with(".gmail.com")
    }
}

/// A mail service whose servers are known.
#[derive(Debug, Serialize)]
pub struct Provider {
    /// Its name.
    pub name: &'static str,
    /// Addresses that are surely its own.
    pub domains: &'static [&'static str],
    /// Its IMAP server, on port 993.
    pub imap: &'static str,
    /// Its SMTP server.
    pub smtp: &'static str,
    /// 465 for TLS, 587 for STARTTLS.
    pub smtp_port: u16,
    /// Where you make an app password.
    pub password_page: &'static str,
}

/// The services the application offers by name. Microsoft's are missing: they take no
/// passwords from mail programs, only OAuth.
pub const PROVIDERS: &[Provider] = &[
    Provider {
        name: "Gmail or Google Workspace",
        domains: &["gmail.com", "googlemail.com"],
        imap: "imap.gmail.com",
        smtp: "smtp.gmail.com",
        smtp_port: 465,
        password_page: "https://myaccount.google.com/apppasswords",
    },
    Provider {
        name: "iCloud",
        domains: &["icloud.com", "me.com", "mac.com"],
        imap: "imap.mail.me.com",
        smtp: "smtp.mail.me.com",
        smtp_port: 587,
        password_page: "https://account.apple.com",
    },
    Provider {
        name: "Fastmail",
        domains: &["fastmail.com", "fastmail.fm"],
        imap: "imap.fastmail.com",
        smtp: "smtp.fastmail.com",
        smtp_port: 465,
        password_page: "https://app.fastmail.com/settings/security/integrations",
    },
    Provider {
        name: "Yahoo",
        domains: &["yahoo.com", "ymail.com"],
        imap: "imap.mail.yahoo.com",
        smtp: "smtp.mail.yahoo.com",
        smtp_port: 465,
        password_page: "https://login.yahoo.com/account/security",
    },
];

#[cfg(test)]
mod tests {
    use super::*;

    fn server(host: &str, security: Security) -> Server {
        Server {
            host: host.into(),
            port: 993,
            security,
        }
    }

    #[test]
    fn a_password_goes_in_the_clear_only_to_this_machine() {
        assert!(server("imap.example.com", Security::Tls).check().is_ok());
        assert!(server("127.0.0.1", Security::None).check().is_ok());
        assert!(server("imap.example.com", Security::None).check().is_err());
        assert!(server("localhost.example.com", Security::None)
            .check()
            .is_err());
        assert!(server("", Security::Tls).check().is_err());
        assert!(server("a b", Security::Tls).check().is_err());
    }
}
