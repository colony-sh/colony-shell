//! One connection to an IMAP server.

use std::collections::BTreeMap;
use std::fmt;
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use async_imap::extensions::idle::IdleResponse;
use async_imap::types::{Flag, NameAttribute};
use async_imap::{Client, Session};
use futures::TryStreamExt;
use rustls::pki_types::ServerName;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::TcpStream;

use crate::account::{Account, Security, Server};
use crate::store::{Action, Arrived, Marks, Op, Role, Store};
use crate::{message, MailError, Result};

/// The newest messages kept of each folder.
const KEPT: u32 = 500;
/// Beyond this, only a message's headers are fetched until you open it.
const WHOLE_MAX: u32 = 1024 * 1024;
/// Messages fetched at once.
const BATCH: usize = 20;
/// How long one exchange with a server may take.
const EXCHANGE: Duration = Duration::from_secs(120);

/// A stream IMAP can run over, protected or not.
pub trait Wire: AsyncRead + AsyncWrite + Unpin + Send + fmt::Debug {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send + fmt::Debug> Wire for T {}

/// A signed-in connection.
pub struct Connection {
    session: Session<Box<dyn Wire>>,
    folders: BTreeMap<Role, String>,
    trash: Option<String>,
    can_move: bool,
    can_idle: bool,
    can_expunge_one: bool,
}

/// Why a wait for news ended.
pub enum Woken {
    /// The server has news, or it is time to look.
    Look,
    /// The caller wanted the connection.
    Called,
}

async fn within<T>(
    host: &str,
    limit: Duration,
    work: impl Future<Output = Result<T>>,
) -> Result<T> {
    tokio::time::timeout(limit, work)
        .await
        .unwrap_or_else(|_| unreachable(host, "it did not answer in time"))
}

fn unreachable<T>(host: &str, why: impl ToString) -> Result<T> {
    Err(MailError::Unreachable {
        host: host.to_string(),
        why: why.to_string(),
    })
}

async fn encrypt(tcp: TcpStream, host: &str) -> Result<Box<dyn Wire>> {
    let roots = rustls::RootCertStore {
        roots: webpki_roots::TLS_SERVER_ROOTS.to_vec(),
    };
    let config = rustls::ClientConfig::builder_with_provider(Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .map_err(std::io::Error::other)?
    .with_root_certificates(roots)
    .with_no_client_auth();
    let name = ServerName::try_from(host.to_string()).map_err(std::io::Error::other)?;
    let stream = tokio_rustls::TlsConnector::from(Arc::new(config))
        .connect(name, tcp)
        .await?;
    Ok(Box::new(stream))
}

async fn open(server: &Server) -> Result<Client<Box<dyn Wire>>> {
    server.check()?;
    let tcp = TcpStream::connect((server.host.as_str(), server.port)).await?;
    tcp.set_nodelay(true)?;
    let greeted =
        |client: Option<_>| client.map_or_else(|| unreachable(&server.host, "it hung up"), Ok);
    match server.security {
        Security::Tls => {
            let mut client = Client::new(encrypt(tcp, &server.host).await?);
            greeted(client.read_response().await?)?;
            Ok(client)
        }
        Security::Starttls => {
            let mut client = Client::new(tcp);
            greeted(client.read_response().await?)?;
            client.run_command_and_check_ok("STARTTLS", None).await?;
            // The greeting of a protected connection was the plain one.
            Ok(Client::new(
                encrypt(client.into_inner(), &server.host).await?,
            ))
        }
        Security::None => {
            let mut client = Client::new(Box::new(tcp) as Box<dyn Wire>);
            greeted(client.read_response().await?)?;
            Ok(client)
        }
    }
}

impl Connection {
    /// Signs in and finds the folders.
    pub async fn sign_in(account: &Account, password: &str) -> Result<Self> {
        let host = &account.imap.host;
        within(host, Duration::from_secs(30), async {
            let client = match open(&account.imap).await {
                Err(MailError::Io(e)) => return unreachable(host, e),
                other => other?,
            };
            let mut session = match client.login(&account.username, password).await {
                Ok(session) => session,
                Err((async_imap::error::Error::No(_), _)) => {
                    return Err(MailError::Login(host.clone()))
                }
                Err((e, _)) => return Err(e.into()),
            };
            let can = session.capabilities().await?;
            let (can_move, can_idle, can_expunge_one) = (
                can.has_str("MOVE"),
                can.has_str("IDLE"),
                can.has_str("UIDPLUS"),
            );
            let mut connection = Self {
                session,
                folders: BTreeMap::new(),
                trash: None,
                can_move,
                can_idle,
                can_expunge_one,
            };
            connection.find_folders().await?;
            Ok(connection)
        })
        .await
    }

    /// Finds folders by the marks servers give them, and by their usual names where there are none.
    async fn find_folders(&mut self) -> Result<()> {
        let names: Vec<_> = self
            .session
            .list(Some(""), Some("*"))
            .await?
            .try_collect()
            .await?;
        let usable = || {
            names
                .iter()
                .filter(|name| !name.attributes().contains(&NameAttribute::NoSelect))
        };
        let marked = |mark: NameAttribute<'static>| {
            usable()
                .find(|name| name.attributes().contains(&mark))
                .map(|name| name.name().to_string())
        };
        let called = |words: &[&str]| {
            usable()
                .find(|name| {
                    let full = name.name();
                    let last = name
                        .delimiter()
                        .and_then(|mark| full.rsplit(mark).next())
                        .unwrap_or(full);
                    words.iter().any(|word| last.eq_ignore_ascii_case(word))
                })
                .map(|name| name.name().to_string())
        };
        self.folders.insert(Role::Inbox, "INBOX".to_string());
        if let Some(sent) = marked(NameAttribute::Sent)
            .or_else(|| called(&["Sent", "Sent Messages", "Sent Items", "Sent Mail"]))
        {
            self.folders.insert(Role::Sent, sent);
        }
        // Gmail has no archive folder: what is archived is in the folder of all mail.
        if let Some(archive) = marked(NameAttribute::Archive)
            .or_else(|| marked(NameAttribute::All))
            .or_else(|| called(&["Archive", "Archives"]))
        {
            self.folders.insert(Role::Archive, archive);
        }
        self.trash = marked(NameAttribute::Trash)
            .or_else(|| called(&["Trash", "Deleted Messages", "Deleted Items", "Bin"]));
        Ok(())
    }

    /// Tells the server what you did since the last time.
    pub async fn tell(&mut self, account: &Account, store: &Store) -> Result<()> {
        for op in store.ops(account.id)? {
            let done = within(
                &account.imap.host,
                EXCHANGE,
                self.tell_one(account.id, &op, store),
            )
            .await;
            match done {
                // It will not change its mind, so what the server has is shown again.
                Err(MailError::Imap(
                    async_imap::error::Error::No(why) | async_imap::error::Error::Bad(why),
                )) => tracing::warn!("mail: the server refused a change: {why}"),
                other => other?,
            }
            store.op_done(op.id)?;
        }
        Ok(())
    }

    async fn tell_one(&mut self, account: i64, op: &Op, store: &Store) -> Result<()> {
        if self.select(account, op.role, store).await?.is_none() {
            return Ok(());
        }
        // The folder was renumbered, so this is not that message any more.
        if !store.ops(account)?.iter().any(|now| now.id == op.id) {
            return Ok(());
        }
        let uid = op.uid.to_string();
        let marks = match op.action {
            Action::Read => "+FLAGS.SILENT (\\Seen)",
            Action::Unread => "-FLAGS.SILENT (\\Seen)",
            Action::Star => "+FLAGS.SILENT (\\Flagged)",
            Action::Unstar => "-FLAGS.SILENT (\\Flagged)",
            Action::Archive => {
                let to = self.folder(Role::Archive, "Archive").await?;
                return self.move_to(&uid, &to).await;
            }
            Action::Trash => {
                let to = match self.trash.clone() {
                    Some(trash) => trash,
                    None => {
                        self.session.create("Trash").await?;
                        self.trash.insert("Trash".to_string()).clone()
                    }
                };
                return self.move_to(&uid, &to).await;
            }
        };
        self.session
            .uid_store(&uid, marks)
            .await?
            .try_collect::<Vec<_>>()
            .await?;
        Ok(())
    }

    /// The folder for a role, made when the server has none.
    async fn folder(&mut self, role: Role, name: &str) -> Result<String> {
        if let Some(found) = self.folders.get(&role) {
            return Ok(found.clone());
        }
        self.session.create(name).await?;
        self.folders.insert(role, name.to_string());
        Ok(name.to_string())
    }

    async fn move_to(&mut self, uid: &str, folder: &str) -> Result<()> {
        if self.can_move {
            return Ok(self.session.uid_mv(uid, folder).await?);
        }
        self.session.uid_copy(uid, folder).await?;
        self.session
            .uid_store(uid, "+FLAGS.SILENT (\\Deleted)")
            .await?
            .try_collect::<Vec<_>>()
            .await?;
        // Without UIDPLUS, expunging would also remove what another program marked as
        // deleted. The mark is enough: messages with it are not shown.
        if self.can_expunge_one {
            self.session
                .uid_expunge(uid)
                .await?
                .try_collect::<Vec<_>>()
                .await?;
        }
        Ok(())
    }

    /// Opens a folder and returns how many messages it has. Nothing when there is no such folder.
    async fn select(&mut self, account: i64, role: Role, store: &Store) -> Result<Option<u32>> {
        let Some(name) = self.folders.get(&role) else {
            return Ok(None);
        };
        let folder = self.session.select(name).await?;
        store.use_folder(account, role, name, folder.uid_validity.unwrap_or(0))?;
        Ok(Some(folder.exists))
    }

    /// Makes the copy here what the server has. Calls `changed` each time there is more to show.
    pub async fn sync(
        &mut self,
        account: &Account,
        store: &Store,
        changed: impl Fn(),
    ) -> Result<()> {
        for role in Role::ALL {
            let work = self.sync_marks(account.id, role, store);
            let (new, any) = within(&account.imap.host, EXCHANGE, work).await?;
            if any {
                changed();
            }
            for batch in new.chunks(BATCH) {
                let arrived = within(&account.imap.host, EXCHANGE, self.fetch(batch)).await?;
                store.keep(account.id, role, &arrived)?;
                changed();
            }
        }
        Ok(())
    }

    async fn sync_marks(
        &mut self,
        account: i64,
        role: Role,
        store: &Store,
    ) -> Result<(Vec<u32>, bool)> {
        let Some(exists) = self.select(account, role, store).await? else {
            return Ok((Vec::new(), false));
        };
        let mut there = BTreeMap::new();
        if exists > 0 {
            let from = exists.saturating_sub(KEPT - 1).max(1);
            let mut marks = self
                .session
                .fetch(format!("{from}:*"), "(UID FLAGS)")
                .await?;
            while let Some(one) = marks.try_next().await? {
                let Some(uid) = one.uid else { continue };
                if !one.flags().any(|flag| flag == Flag::Deleted) {
                    there.insert(uid, marks_of(one.flags()));
                }
            }
        }
        store.reconcile(account, role, &there)
    }

    /// Fetches messages of the open folder: whole, or only the headers of very large ones.
    async fn fetch(&mut self, uids: &[u32]) -> Result<Vec<Arrived>> {
        let sizes: Vec<_> = self
            .session
            .uid_fetch(list(uids), "(UID RFC822.SIZE)")
            .await?
            .try_collect()
            .await?;
        let (large, small): (Vec<_>, Vec<_>) = sizes
            .iter()
            .filter_map(|one| Some((one.uid?, one.size.unwrap_or(0))))
            .partition(|(_, size)| *size > WHOLE_MAX);
        let mut arrived = Vec::with_capacity(sizes.len());
        for (group, what) in [(small, "BODY.PEEK[]"), (large, "BODY.PEEK[HEADER]")] {
            if group.is_empty() {
                continue;
            }
            let uids: Vec<_> = group.into_iter().map(|(uid, _)| uid).collect();
            arrived.extend(self.fetch_as(&uids, what).await?);
        }
        Ok(arrived)
    }

    async fn fetch_as(&mut self, uids: &[u32], what: &str) -> Result<Vec<Arrived>> {
        let query = format!("(UID FLAGS INTERNALDATE {what})");
        let mut found = self.session.uid_fetch(list(uids), query).await?;
        let mut arrived = Vec::with_capacity(uids.len());
        while let Some(one) = found.try_next().await? {
            let Some(uid) = one.uid else { continue };
            let partial = one.body().is_none();
            let Some(raw) = one.body().or_else(|| one.header()) else {
                continue;
            };
            arrived.push(Arrived {
                uid,
                marks: marks_of(one.flags()),
                date: one
                    .internal_date()
                    .map_or(0, |date| date.timestamp_millis()),
                partial,
                parsed: message::parse(raw),
            });
        }
        Ok(arrived)
    }

    /// Fetches the text of a message only the headers of which were kept. False when it is gone.
    pub async fn complete(
        &mut self,
        account: &Account,
        role: Role,
        uid: u32,
        store: &Store,
    ) -> Result<bool> {
        within(&account.imap.host, EXCHANGE, async {
            if self.select(account.id, role, store).await?.is_none() {
                return Ok(false);
            }
            let arrived = self.fetch_as(&[uid], "BODY.PEEK[]").await?;
            store.keep(account.id, role, &arrived)?;
            Ok(!arrived.is_empty())
        })
        .await
    }

    /// The whole of one message, as the server has it.
    pub async fn raw(
        &mut self,
        account: &Account,
        role: Role,
        uid: u32,
        store: &Store,
    ) -> Result<Vec<u8>> {
        within(&account.imap.host, EXCHANGE, async {
            self.select(account.id, role, store).await?;
            let found: Vec<_> = self
                .session
                .uid_fetch(uid.to_string(), "(UID BODY.PEEK[])")
                .await?
                .try_collect()
                .await?;
            found
                .iter()
                .find(|one| one.uid == Some(uid))
                .and_then(|one| one.body())
                .map_or_else(
                    || crate::invalid("this message is no longer on the server"),
                    |raw| Ok(raw.to_vec()),
                )
        })
        .await
    }

    /// Puts what you sent in the folder for it.
    pub async fn keep_sent(&mut self, account: &Account, raw: &[u8]) -> Result<()> {
        within(&account.imap.host, EXCHANGE, async {
            let folder = self.folder(Role::Sent, "Sent").await?;
            Ok(self
                .session
                .append(folder, Some("(\\Seen)"), None, raw)
                .await?)
        })
        .await
    }

    /// Waits for news in the inbox, for `limit` at most, or until `called` is done.
    pub async fn wait(
        mut self,
        account: &Account,
        store: &Store,
        limit: Duration,
        called: impl Future<Output = ()> + Send,
    ) -> Result<(Self, Woken)> {
        const SHORT: Duration = Duration::from_secs(20);
        let host = &account.imap.host;
        within(host, SHORT, self.select(account.id, Role::Inbox, store)).await?;
        if !self.can_idle {
            let woken = tokio::select! {
                () = called => Woken::Called,
                () = tokio::time::sleep(limit.min(Duration::from_secs(60))) => Woken::Look,
            };
            return Ok((self, woken));
        }
        let mut idle = self.session.idle();
        within(host, SHORT, async { Ok(idle.init().await?) }).await?;
        let woken = {
            let (news, stop) = idle.wait_with_timeout(limit);
            tokio::pin!(news, called);
            // The server may say it is still there forever, which must not put off a look.
            let late = tokio::time::sleep(limit);
            tokio::select! {
                news = &mut news => match news? {
                    // Nobody stopped it, so the connection ended.
                    IdleResponse::ManualInterrupt => return unreachable(host, "it hung up"),
                    IdleResponse::NewData(_) | IdleResponse::Timeout => Woken::Look,
                },
                () = &mut called => { drop(stop); Woken::Called }
                () = late => Woken::Look,
            }
        };
        self.session = within(host, SHORT, async { Ok(idle.done().await?) }).await?;
        Ok((self, woken))
    }
}

fn marks_of<'a>(flags: impl Iterator<Item = Flag<'a>>) -> Marks {
    flags.fold(Marks::default(), |marks, flag| match flag {
        Flag::Seen => Marks {
            seen: true,
            ..marks
        },
        Flag::Flagged => Marks {
            starred: true,
            ..marks
        },
        _ => marks,
    })
}

fn list(uids: &[u32]) -> String {
    uids.iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join(",")
}
