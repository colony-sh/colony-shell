//! Turning what you wrote into a message, and handing it to the SMTP server.

use std::path::Path;
use std::time::Duration;

use lettre::message::header::ContentType;
use lettre::message::{Attachment, Mailbox, Mailboxes, MultiPart, SinglePart};
use lettre::transport::smtp::authentication::Credentials;
use lettre::{AsyncSmtpTransport, AsyncTransport, Message, Tokio1Executor};

use crate::account::{Account, Security};
use crate::store::Letter;
use crate::{invalid, message, MailError, Result};

/// The most the files of one message may weigh. Most servers refuse 25 MB once encoded.
const FILES_MAX: u64 = 18 * 1024 * 1024;

/// A message ready to go. `outgoing` is the only folder files are taken from.
pub fn compose(account: &Account, letter: &Letter, outgoing: &Path) -> Result<Message> {
    let from = Mailbox::new(
        Some(account.name.clone()).filter(|name| !name.is_empty()),
        account
            .email
            .parse()
            .map_err(|_| MailError::Invalid(format!("'{}' is not an address", account.email)))?,
    );
    let domain = from.email.domain().to_string();
    // Its own name for the message: a mail library's would hold this machine's name.
    let mut builder = Message::builder()
        .from(from)
        .date_now()
        .message_id(Some(format!("<{}@{domain}>", uuid::Uuid::new_v4())))
        .subject(one_line(&letter.subject));
    let (to, cc, bcc) = (
        people(&letter.to)?,
        people(&letter.cc)?,
        people(&letter.bcc)?,
    );
    if to.is_empty() && cc.is_empty() && bcc.is_empty() {
        return invalid("say who it is to");
    }
    for one in to {
        builder = builder.to(one);
    }
    for one in cc {
        builder = builder.cc(one);
    }
    for one in bcc {
        builder = builder.bcc(one);
    }
    if let Some(id) = letter.in_reply_to.as_deref().and_then(id) {
        builder = builder.in_reply_to(id);
    }
    let references: Vec<_> = letter.references.iter().filter_map(|one| id(one)).collect();
    if !references.is_empty() {
        // The first says which conversation it is and the last what it answers.
        let skip = references.len().saturating_sub(20);
        let kept: Vec<_> = references
            .iter()
            .take(1)
            .chain(references.iter().skip(1.max(skip)))
            .cloned()
            .collect();
        builder = builder.references(kept.join(" "));
    }
    let text = SinglePart::plain(letter.body.clone());
    let built = if letter.files.is_empty() {
        builder.singlepart(text)
    } else {
        let mut parts = MultiPart::mixed().singlepart(text);
        for (name, bytes) in read_files(letter, outgoing)? {
            let kind =
                ContentType::parse("application/octet-stream").map_err(std::io::Error::other)?;
            parts = parts.singlepart(Attachment::new(name).body(bytes, kind));
        }
        builder.multipart(parts)
    };
    built.map_err(|e| MailError::Invalid(e.to_string()))
}

fn read_files(letter: &Letter, outgoing: &Path) -> Result<Vec<(String, Vec<u8>)>> {
    let mut left = FILES_MAX;
    let mut files = Vec::with_capacity(letter.files.len());
    for path in &letter.files {
        let real = path
            .canonicalize()
            .map_err(|_| MailError::Invalid(format!("{} is gone", path.display())))?;
        if !real.starts_with(outgoing) || !real.is_file() {
            return invalid("only files given to this message can be sent with it");
        }
        let size = real.metadata()?.len();
        let Some(rest) = left.checked_sub(size) else {
            return invalid("the files are over 18 MB together, more than most servers take");
        };
        left = rest;
        let name = real.file_name().unwrap_or_default().to_string_lossy();
        files.push((message::file_name(&name), std::fs::read(&real)?));
    }
    Ok(files)
}

/// The people in a line such as `Ann <ann@example.com>, bob@example.com`.
fn people(line: &str) -> Result<Vec<Mailbox>> {
    let line = one_line(line);
    let line = line.trim_matches([',', ' ']);
    if line.is_empty() {
        return Ok(Vec::new());
    }
    line.parse::<Mailboxes>()
        .map(|people| people.into_iter().collect())
        .map_err(|_| MailError::Invalid(format!("cannot read the addresses in '{line}'")))
}

/// A Message-ID as a header takes it, or nothing if it is not one.
fn id(text: &str) -> Option<String> {
    let bare = text.trim().trim_start_matches('<').trim_end_matches('>');
    let ok = !bare.is_empty()
        && bare.len() < 500
        && bare
            .chars()
            .all(|c| c.is_ascii_graphic() && !matches!(c, '<' | '>'));
    ok.then(|| format!("<{bare}>"))
}

fn one_line(text: &str) -> String {
    text.split(['\r', '\n']).collect::<Vec<_>>().join(" ")
}

fn transport(account: &Account, password: &str) -> Result<AsyncSmtpTransport<Tokio1Executor>> {
    account.smtp.check()?;
    type Smtp = AsyncSmtpTransport<Tokio1Executor>;
    let host = &account.smtp.host;
    let builder = match account.smtp.security {
        Security::Tls => Smtp::relay(host)?,
        Security::Starttls => Smtp::starttls_relay(host)?,
        Security::None => Smtp::builder_dangerous(host),
    };
    Ok(builder
        .port(account.smtp.port)
        .credentials(Credentials::new(
            account.username.clone(),
            password.to_string(),
        ))
        .timeout(Some(Duration::from_secs(60)))
        .build())
}

/// Signs in and out again.
pub async fn check(account: &Account, password: &str) -> Result<()> {
    let host = &account.smtp.host;
    match transport(account, password)?.test_connection().await {
        Ok(true) => Ok(()),
        Err(e) if e.is_permanent() => Err(MailError::Login(host.clone())),
        Err(e) => Err(MailError::Unreachable {
            host: host.clone(),
            why: e.to_string(),
        }),
        Ok(false) => Err(MailError::Unreachable {
            host: host.clone(),
            why: "it hung up".to_string(),
        }),
    }
}

/// Hands a message over. An error that [`surely_not_sent`] does not cover may mean it went.
pub async fn send(account: &Account, password: &str, message: Message) -> Result<()> {
    transport(account, password)?.send(message).await?;
    Ok(())
}

/// Whether an error means that nothing was sent.
pub fn surely_not_sent(error: &MailError) -> bool {
    match error {
        // The server said no.
        MailError::Smtp(e) => e.is_permanent() || e.is_transient() || e.is_client(),
        _ => true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::account::Server;

    fn account() -> Account {
        let server = |port| Server {
            host: "mail.example.com".into(),
            port,
            security: Security::Tls,
        };
        Account {
            id: 1,
            email: "ann@example.com".into(),
            name: "Ann".into(),
            username: "ann@example.com".into(),
            imap: server(993),
            smtp: server(465),
            error: None,
            synced_at: None,
        }
    }

    fn sent(letter: &Letter, outgoing: &Path) -> String {
        String::from_utf8(compose(&account(), letter, outgoing).unwrap().formatted()).unwrap()
    }

    #[test]
    fn a_reply_says_what_it_answers_and_hides_bcc() {
        let letter = Letter {
            to: "Bob <bob@example.com>, cy@example.com,".into(),
            bcc: "dee@example.com".into(),
            subject: "Re: Lunch\r\nX-Evil: 1".into(),
            body: "Yes".into(),
            in_reply_to: Some("1@x".into()),
            references: vec!["0@x".into(), "<1@x>".into(), "bad\r\nX-Evil: 1".into()],
            ..Letter::default()
        };
        let message = compose(&account(), &letter, Path::new("/none")).unwrap();
        assert_eq!(message.envelope().to().len(), 3);
        let text = String::from_utf8(message.formatted()).unwrap();
        assert!(text.contains("In-Reply-To: <1@x>\r\n"), "{text}");
        assert!(text.contains("References: <0@x> <1@x>\r\n"), "{text}");
        assert!(text.contains("@example.com>\r\n"), "{text}");
        assert!(!text.contains("dee@"), "{text}");
        assert!(!text.contains("\nX-Evil"), "{text}");
    }

    #[test]
    fn a_letter_to_nobody_or_to_nonsense_is_refused() {
        for to in ["", " , ", "bob", "bob@", "a@b.c; d@e.f"] {
            let letter = Letter {
                to: to.into(),
                ..Letter::default()
            };
            assert!(
                compose(&account(), &letter, Path::new("/none")).is_err(),
                "{to:?}"
            );
        }
    }

    #[test]
    fn only_files_given_to_a_message_go_with_it() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let outgoing = root.join("outgoing");
        std::fs::create_dir(&outgoing).unwrap();
        std::fs::write(outgoing.join("ok.txt"), "fine").unwrap();
        std::fs::write(root.join("secret"), "no").unwrap();
        std::os::unix::fs::symlink(root.join("secret"), outgoing.join("link")).unwrap();
        let with = |file: std::path::PathBuf| Letter {
            to: "bob@example.com".into(),
            files: vec![file],
            ..Letter::default()
        };
        assert!(sent(&with(outgoing.join("ok.txt")), &outgoing).contains("ok.txt"));
        for bad in [
            root.join("secret"),
            outgoing.join("../secret"),
            outgoing.join("link"),
            outgoing.join("none"),
        ] {
            assert!(compose(&account(), &with(bad), &outgoing).is_err());
        }
    }
}
