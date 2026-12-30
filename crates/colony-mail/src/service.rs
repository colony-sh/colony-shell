//! The running mail engine, and the requests it answers.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use serde::Deserialize;
use serde_json::{json, Value};
use tokio::sync::{mpsc, oneshot, watch, Notify};
use tokio::task::JoinHandle;

use crate::account::{Account, NewAccount, PROVIDERS};
use crate::imap::{Connection, Woken};
use crate::store::{Action, Draft, Letter, Role, Stage, Store};
use crate::{invalid, message, now_ms, send, MailError, Result};

/// Where passwords are kept.
pub trait Vault: Send + Sync {
    /// The password under `name`.
    fn get(&self, name: &str) -> Result<Option<String>>;
    /// Keeps `value` under `name`.
    fn set(&self, name: &str, value: &str) -> Result<()>;
    /// Forgets what is under `name`.
    fn delete(&self, name: &str) -> Result<()>;
}

/// The OS keychain. An environment variable of the same name wins, as for Colony's other keys.
#[derive(Debug, Clone, Copy)]
pub struct Keychain;

impl Vault for Keychain {
    fn get(&self, name: &str) -> Result<Option<String>> {
        Ok(colony_secure::secrets::lookup(name))
    }

    fn set(&self, name: &str, value: &str) -> Result<()> {
        if colony_secure::secrets::lookup(name).as_deref() == Some(value) {
            return Ok(());
        }
        Ok(colony_secure::secrets::set(name, value)?)
    }

    fn delete(&self, name: &str) -> Result<()> {
        if colony_secure::secrets::AVAILABLE {
            colony_secure::secrets::delete(name)?;
        }
        Ok(())
    }
}

/// How long a letter can be taken back after you send it.
const UNDO: Duration = Duration::from_secs(10);
/// The longest a sync is put off when the server says nothing.
const LOOK_EVERY: Duration = Duration::from_secs(5 * 60);
/// How long a request for news is held before it is answered with none.
const HOLD: Duration = Duration::from_secs(25);

/// What an account's task is asked for.
enum Ask {
    /// There is something to tell the server, or you want to see what is new.
    Look,
    /// Fetch what was left out of a message.
    Complete(Role, u32),
    /// Fetch a whole message.
    Raw(Role, u32, oneshot::Sender<Result<Vec<u8>>>),
    /// Keep a copy of what you sent.
    KeepSent(Vec<u8>),
}

struct Running {
    asks: mpsc::UnboundedSender<Ask>,
    task: JoinHandle<()>,
}

struct Shared {
    store: Store,
    vault: Box<dyn Vault>,
    running: Mutex<HashMap<i64, Running>>,
    news: watch::Sender<u64>,
    outbox: Notify,
    undo: Duration,
}

/// The mail engine. Clones are the same engine.
#[derive(Clone)]
pub struct Mail(Arc<Shared>);

impl Mail {
    /// Starts syncing every account there is. Must be called inside a tokio runtime.
    pub fn start(store: Store, vault: impl Vault + 'static) -> Result<Self> {
        Self::start_with(store, vault, UNDO)
    }

    /// As [`Mail::start`], with another time in which a letter can be taken back.
    pub fn start_with(store: Store, vault: impl Vault + 'static, undo: Duration) -> Result<Self> {
        let accounts = store.accounts()?;
        // It starts anew with every daemon. The time makes sure that is news to the application.
        let version = u64::try_from(now_ms()).unwrap_or(0);
        let mail = Self(Arc::new(Shared {
            store,
            vault: Box::new(vault),
            running: Mutex::default(),
            news: watch::Sender::new(version),
            outbox: Notify::new(),
            undo,
        }));
        for account in accounts {
            mail.run(account);
        }
        tokio::spawn(mail.clone().send_letters());
        Ok(mail)
    }

    fn changed(&self) {
        self.0.news.send_modify(|version| *version += 1);
    }

    fn run(&self, account: Account) {
        let (asks, inbox) = mpsc::unbounded_channel();
        let id = account.id;
        let task = tokio::spawn(self.clone().keep_in_sync(account, inbox));
        self.running().insert(id, Running { asks, task });
    }

    fn running(&self) -> std::sync::MutexGuard<'_, HashMap<i64, Running>> {
        self.0
            .running
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    fn ask(&self, account: i64, ask: Ask) {
        if let Some(running) = self.running().get(&account) {
            let _ = running.asks.send(ask);
        }
    }

    // Requests

    /// Answers one request. The methods:
    ///
    /// | Method | Params | Result |
    /// |---|---|---|
    /// | `mail_wait` | `{version?}` | `{version}`, once it is another one or after 25 s. Ask again for everything else when it changed |
    /// | `mail_accounts` | | `{accounts, providers}` |
    /// | `mail_add_account` | `{email, name?, username?, password, imap, smtp}`, a server being `{host, port, security}` | `{id}`, after signing in to both |
    /// | `mail_remove_account` | `{id}` | `{}`; forgets it here and changes nothing on the server |
    /// | `mail_threads` | `{account?, mailbox, find?}`; a mailbox is `inbox`, `starred`, `sent` or `archive` | `{threads, unread}`, newest first |
    /// | `mail_thread` | `{account, thread}` | `{messages}`, oldest first |
    /// | `mail_act` | `{account, thread, action}`: `read`, `unread`, `star`, `unstar`, `archive` or `trash` | `{}` |
    /// | `mail_attachment` | `{message, index}` | `{path}` of a private copy |
    /// | `mail_drafts` | | `{drafts}`, with those on their way out |
    /// | `mail_save_draft` | `{id?, account, letter}` | `{id}` |
    /// | `mail_delete_draft` | `{id}` | `{}` |
    /// | `mail_send` | `{id}` | `{send_at}`; it can be taken back until then |
    /// | `mail_unsend` | `{id}` | `{}`; it is a draft again |
    /// | `mail_look` | | `{}`; syncs now |
    pub async fn handle(&self, method: &str, params: &Value) -> std::result::Result<Value, String> {
        self.answer(method, params).await.map_err(|e| e.to_string())
    }

    async fn answer(&self, method: &str, params: &Value) -> Result<Value> {
        let store = &self.0.store;
        let number = |key: &str| {
            params[key]
                .as_i64()
                .map_or_else(|| invalid(format!("{method} needs a number '{key}'")), Ok)
        };
        let text = |key: &str| {
            params[key]
                .as_str()
                .map_or_else(|| invalid(format!("{method} needs a string '{key}'")), Ok)
        };
        match method {
            "mail_wait" => {
                let mut news = self.0.news.subscribe();
                let known = params["version"].as_u64();
                let _ = tokio::time::timeout(HOLD, news.wait_for(|now| Some(*now) != known)).await;
                let version = *self.0.news.borrow();
                Ok(json!({ "version": version }))
            }
            "mail_accounts" => Ok(json!({ "accounts": store.accounts()?, "providers": PROVIDERS })),
            "mail_add_account" => {
                let new = read(params)?;
                Ok(json!({ "id": self.add_account(new).await? }))
            }
            "mail_remove_account" => {
                self.remove_account(number("id")?)?;
                Ok(json!({}))
            }
            "mail_threads" => store.threads(
                params["account"].as_i64(),
                text("mailbox")?,
                params["find"].as_str().unwrap_or_default(),
            ),
            "mail_thread" => {
                let (account, thread) = (number("account")?, text("thread")?);
                for (role, uid) in store.partial(account, thread)? {
                    self.ask(account, Ask::Complete(role, uid));
                }
                Ok(json!({ "messages": store.thread(account, thread)? }))
            }
            "mail_act" => {
                let account = number("account")?;
                let action: Action = read(&params["action"])?;
                store.act(account, text("thread")?, action)?;
                self.changed();
                self.ask(account, Ask::Look);
                Ok(json!({}))
            }
            "mail_attachment" => {
                let index =
                    usize::try_from(number("index")?).or_else(|_| invalid("no such attachment"))?;
                let path = self.attachment(number("message")?, index).await?;
                Ok(json!({ "path": path }))
            }
            "mail_drafts" => Ok(json!({ "drafts": store.drafts()? })),
            "mail_save_draft" => {
                let letter: Letter = read(&params["letter"])?;
                let account = store.account(number("account")?)?;
                let id = store.save_draft(params["id"].as_i64(), account.id, &letter)?;
                self.changed();
                Ok(json!({ "id": id }))
            }
            "mail_delete_draft" => {
                let id = number("id")?;
                let draft = store.draft(id)?;
                if !store.delete_draft(id)? {
                    return invalid("it is being sent right now");
                }
                self.drop_files(&draft.letter);
                self.changed();
                Ok(json!({}))
            }
            "mail_send" => {
                let id = number("id")?;
                let draft = store.draft(id)?;
                // Whatever is wrong with it is said now, while you can still mend it.
                send::compose(
                    &store.account(draft.account)?,
                    &draft.letter,
                    &self.outgoing(),
                )?;
                let at = now_ms() + i64::try_from(self.0.undo.as_millis()).unwrap_or(0);
                if !store.move_draft(id, Stage::Draft, Stage::Queued, Some(at), None)? {
                    return invalid("it is already being sent");
                }
                self.changed();
                self.0.outbox.notify_one();
                Ok(json!({ "send_at": at }))
            }
            "mail_unsend" => {
                if !store.move_draft(number("id")?, Stage::Queued, Stage::Draft, None, None)? {
                    return invalid("too late, it was sent");
                }
                self.changed();
                Ok(json!({}))
            }
            "mail_look" => {
                for running in self.running().values() {
                    let _ = running.asks.send(Ask::Look);
                }
                Ok(json!({}))
            }
            other => invalid(format!("unknown method '{other}'")),
        }
    }

    async fn add_account(&self, mut new: NewAccount) -> Result<i64> {
        new.email = new.email.trim().to_string();
        new.username = new.username.filter(|name| !name.trim().is_empty());
        new.imap.check()?;
        new.smtp.check()?;
        let store = &self.0.store;
        if store
            .accounts()?
            .iter()
            .any(|known| known.email.eq_ignore_ascii_case(&new.email))
        {
            return invalid(format!("{} is already here", new.email));
        }
        // Google shows app passwords in groups of four, and takes them only without the spaces.
        if new.imap.host == "imap.gmail.com" {
            new.password.retain(|c| !c.is_whitespace());
        }
        let trial = Account {
            id: 0,
            email: new.email.clone(),
            name: new.name.clone(),
            username: new.username.clone().unwrap_or_else(|| new.email.clone()),
            imap: new.imap.clone(),
            smtp: new.smtp.clone(),
            error: None,
            synced_at: None,
        };
        if trial.email.parse::<lettre::Address>().is_err() {
            return invalid(format!("'{}' is not an address", trial.email));
        }
        Connection::sign_in(&trial, &new.password).await?;
        send::check(&trial, &new.password).await?;
        let account = store.add_account(&new)?;
        if let Err(e) = self.0.vault.set(&account.secret(), &new.password) {
            store.remove_account(account.id)?;
            return Err(e);
        }
        let id = account.id;
        self.run(account);
        self.changed();
        Ok(id)
    }

    fn remove_account(&self, id: i64) -> Result<()> {
        let account = self.0.store.account(id)?;
        if self
            .0
            .store
            .drafts()?
            .iter()
            .any(|d| d.account == id && d.stage == Stage::Sending)
        {
            return invalid("a message from it is being sent right now");
        }
        if let Some(running) = self.running().remove(&id) {
            running.task.abort();
        }
        self.0.store.remove_account(id)?;
        self.changed();
        self.0.vault.delete(&account.secret())
    }

    fn outgoing(&self) -> PathBuf {
        self.0.store.root().join("outgoing")
    }

    /// Removes the copies of a letter's files.
    fn drop_files(&self, letter: &Letter) {
        let outgoing = self.outgoing();
        for file in letter
            .files
            .iter()
            .filter_map(|file| file.canonicalize().ok())
        {
            if file.starts_with(&outgoing) {
                let _ = std::fs::remove_file(&file);
                // Each file has a folder of its own, so that two may have one name.
                if let Some(folder) = file.parent().filter(|folder| *folder != outgoing) {
                    let _ = std::fs::remove_dir(folder);
                }
            }
        }
    }

    async fn attachment(&self, message: i64, index: usize) -> Result<PathBuf> {
        let (place, attachments) = self.0.store.place(message)?;
        let Some(known) = attachments.get(index) else {
            return invalid("no such attachment");
        };
        let (reply, answer) = oneshot::channel();
        self.ask(place.account, Ask::Raw(place.role, place.uid, reply));
        let Ok(Ok(raw)) = tokio::time::timeout(Duration::from_secs(120), answer).await else {
            return invalid("the mail server cannot be reached now");
        };
        let raw = raw?;
        let Some(bytes) = message::attachment(&raw, index) else {
            return invalid("no such attachment");
        };
        let folder = self.0.store.files().join(format!("{message}-{index}"));
        std::fs::create_dir_all(&folder)?;
        let path = folder.join(&known.name);
        std::fs::write(&path, bytes)?;
        Ok(path)
    }

    // Syncing

    /// Keeps one account in step with its server for as long as it is here.
    async fn keep_in_sync(self, account: Account, mut asks: mpsc::UnboundedReceiver<Ask>) {
        let mut pause = Duration::from_secs(5);
        let mut kept = Vec::new();
        loop {
            let started = tokio::time::Instant::now();
            let Err(why) = self.connected(&account, &mut asks, &mut kept).await else {
                return;
            };
            tracing::info!("mail: account {}: {why}", account.id);
            if let Err(e) = self.0.store.synced(account.id, Some(&why.to_string())) {
                tracing::warn!("mail: {e}");
            }
            self.changed();
            // One that was fine for a while is likely fine again soon. A refused password
            // stays refused, and trying it often gets accounts locked.
            pause = match why {
                MailError::Login(_) | MailError::Secret(_) => Duration::from_secs(15 * 60),
                _ if started.elapsed() > Duration::from_secs(60) => Duration::from_secs(5),
                _ => (pause * 2).min(Duration::from_secs(5 * 60)),
            };
            // What you ask for is worth another try now, except of a refused password.
            let early = !matches!(why, MailError::Login(_));
            let wake = tokio::time::sleep(pause);
            tokio::pin!(wake);
            loop {
                tokio::select! {
                    () = &mut wake => break,
                    ask = asks.recv() => match ask {
                        None => return,
                        Some(Ask::KeepSent(raw)) => kept.push(raw),
                        // Dropping it tells whoever waits that it cannot be had.
                        Some(Ask::Raw(..) | Ask::Complete(..)) => {}
                        Some(Ask::Look) => if early && started.elapsed() > Duration::from_secs(5) { break },
                    }
                }
            }
        }
    }

    /// Runs one connection until it fails. Ends well only when the account is gone. `kept`
    /// holds sent letters that still have to be put in Sent, across connections.
    async fn connected(
        &self,
        account: &Account,
        asks: &mut mpsc::UnboundedReceiver<Ask>,
        kept: &mut Vec<Vec<u8>>,
    ) -> Result<()> {
        let store = &self.0.store;
        let Some(password) = self.0.vault.get(&account.secret())? else {
            return invalid(
                "its password is not in the keychain. Remove the account and add it again.",
            );
        };
        let mut connection = Connection::sign_in(account, &password).await?;
        loop {
            while let Some(raw) = kept.first() {
                connection.keep_sent(account, raw).await?;
                kept.remove(0);
            }
            connection.tell(account, store).await?;
            connection.sync(account, store, || self.changed()).await?;
            let first = store.account(account.id)?;
            store.synced(account.id, None)?;
            if first.error.is_some() || first.synced_at.is_none() {
                self.changed();
            }
            // Requests that need no sync are answered on the same connection.
            loop {
                let mut next = None;
                let woken;
                (connection, woken) = connection
                    .wait(account, store, LOOK_EVERY, async {
                        next = asks.recv().await
                    })
                    .await?;
                if matches!(woken, Woken::Look) {
                    break;
                }
                match next {
                    None => return Ok(()),
                    Some(Ask::Look) => break,
                    Some(Ask::KeepSent(raw)) => {
                        kept.push(raw);
                        break;
                    }
                    Some(Ask::Complete(role, uid)) => {
                        if connection.complete(account, role, uid, store).await? {
                            self.changed();
                        }
                    }
                    Some(Ask::Raw(role, uid, reply)) => {
                        let raw = connection.raw(account, role, uid, store).await;
                        let _ = reply.send(raw);
                    }
                }
            }
            while let Ok(ask) = asks.try_recv() {
                match ask {
                    Ask::KeepSent(raw) => kept.push(raw),
                    Ask::Look => {}
                    Ask::Complete(role, uid) => {
                        if connection.complete(account, role, uid, store).await? {
                            self.changed();
                        }
                    }
                    Ask::Raw(role, uid, reply) => {
                        let _ = reply.send(connection.raw(account, role, uid, store).await);
                    }
                }
            }
        }
    }

    // Sending

    /// Sends each letter at its time.
    async fn send_letters(self) {
        loop {
            let queued: Vec<Draft> = match self.0.store.drafts() {
                Ok(drafts) => drafts
                    .into_iter()
                    .filter(|d| d.stage == Stage::Queued)
                    .collect(),
                Err(e) => {
                    tracing::warn!("mail: {e}");
                    Vec::new()
                }
            };
            for draft in queued.iter().filter(|d| d.send_at.unwrap_or(0) <= now_ms()) {
                if let Err(e) = self.send_letter(draft).await {
                    tracing::warn!("mail: {e}");
                }
            }
            let next = queued
                .iter()
                .filter_map(|d| d.send_at)
                .filter(|at| *at > now_ms())
                .min();
            let wait = next.map_or(Duration::from_secs(60), |at| {
                Duration::from_millis(u64::try_from(at - now_ms()).unwrap_or(0))
            });
            tokio::select! {
                () = tokio::time::sleep(wait) => {}
                () = self.0.outbox.notified() => {}
            }
        }
    }

    async fn send_letter(&self, draft: &Draft) -> Result<()> {
        let store = &self.0.store;
        // From here it cannot be taken back. If you just did, there is nothing to send.
        if !store.move_draft(draft.id, Stage::Queued, Stage::Sending, None, None)? {
            return Ok(());
        }
        self.changed();
        let done = self.hand_over(draft).await;
        match &done {
            Ok(()) => {
                store.sent(draft.id)?;
                self.drop_files(&draft.letter);
            }
            Err(why) => {
                let why = if send::surely_not_sent(why) {
                    format!("Not sent: {why}")
                } else {
                    format!(
                        "It may not have been sent ({why}). Look in Sent before you send it again."
                    )
                };
                store.move_draft(draft.id, Stage::Sending, Stage::Draft, None, Some(&why))?;
            }
        }
        self.changed();
        done
    }

    async fn hand_over(&self, draft: &Draft) -> Result<()> {
        let account = self.0.store.account(draft.account)?;
        let Some(password) = self.0.vault.get(&account.secret())? else {
            return invalid("the account's password is not in the keychain");
        };
        let message = send::compose(&account, &draft.letter, &self.outgoing())?;
        let raw = message.formatted();
        send::send(&account, &password, message).await?;
        // Gmail does it itself. Its copy shows at the next look.
        self.ask(
            account.id,
            if account.keeps_sent_mail() {
                Ask::Look
            } else {
                Ask::KeepSent(raw)
            },
        );
        Ok(())
    }
}

/// Reads what a request gives.
fn read<T: for<'a> Deserialize<'a>>(value: &Value) -> Result<T> {
    T::deserialize(value).map_err(|e| MailError::Invalid(format!("cannot read that request: {e}")))
}
