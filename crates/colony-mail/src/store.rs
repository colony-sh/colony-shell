//! The private copy of your mail: one SQLite file only you can open.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, PoisonError};

use rusqlite::{params, Connection, OptionalExtension, Row};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::account::{Account, NewAccount, Security, Server};
use crate::message::{Attachment, Parsed, Person};
use crate::{invalid, now_ms, Result};

/// The folders that are kept, each by what it is for rather than its name on the server.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    Inbox,
    Sent,
    Archive,
}

impl Role {
    pub const ALL: [Self; 3] = [Self::Inbox, Self::Sent, Self::Archive];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Inbox => "inbox",
            Self::Sent => "sent",
            Self::Archive => "archive",
        }
    }

    fn parse(text: &str) -> Self {
        Self::ALL
            .into_iter()
            .find(|role| role.as_str() == text)
            .unwrap_or(Self::Archive)
    }
}

/// What you can do to a conversation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Action {
    Read,
    Unread,
    Star,
    Unstar,
    Archive,
    Trash,
}

/// Something you did that the server has not been told yet.
#[derive(Debug, Clone)]
pub struct Op {
    pub id: i64,
    pub role: Role,
    pub uid: u32,
    pub action: Action,
}

/// A message's marks on the server.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Marks {
    pub seen: bool,
    pub starred: bool,
}

/// A message to keep.
#[derive(Debug)]
pub struct Arrived {
    pub uid: u32,
    pub marks: Marks,
    /// Milliseconds since 1970.
    pub date: i64,
    /// Only its headers were fetched.
    pub partial: bool,
    pub parsed: Parsed,
}

/// Where a message is on the server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Place {
    pub account: i64,
    pub role: Role,
    pub uid: u32,
}

/// What you are writing.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Letter {
    pub to: String,
    pub cc: String,
    pub bcc: String,
    pub subject: String,
    pub body: String,
    /// The Message-ID it answers.
    pub in_reply_to: Option<String>,
    /// The Message-IDs before it, oldest first.
    pub references: Vec<String>,
    /// Files to send, each a path inside `~/.colony/mail/outgoing`.
    pub files: Vec<PathBuf>,
}

/// Where a letter is on its way out.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Stage {
    /// You are writing it.
    Draft,
    /// It goes at its time, and can be taken back until then.
    Queued,
    /// The server is being handed it.
    Sending,
}

/// A letter that has not been sent.
#[derive(Debug, Clone, Serialize)]
pub struct Draft {
    pub id: i64,
    pub account: i64,
    pub stage: Stage,
    pub send_at: Option<i64>,
    pub error: Option<String>,
    pub updated: i64,
    #[serde(flatten)]
    pub letter: Letter,
}

/// The local copy.
pub struct Store {
    db: Mutex<Connection>,
    root: PathBuf,
}

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS accounts (
    id INTEGER PRIMARY KEY AUTOINCREMENT, email TEXT NOT NULL UNIQUE COLLATE NOCASE, name TEXT NOT NULL,
    username TEXT NOT NULL, imap TEXT NOT NULL, smtp TEXT NOT NULL, error TEXT, synced_at INTEGER);
CREATE TABLE IF NOT EXISTS folders (
    account INTEGER NOT NULL, role TEXT NOT NULL, name TEXT NOT NULL, validity INTEGER NOT NULL,
    PRIMARY KEY (account, role));
CREATE TABLE IF NOT EXISTS messages (
    id INTEGER PRIMARY KEY AUTOINCREMENT, account INTEGER NOT NULL, role TEXT NOT NULL, uid INTEGER NOT NULL,
    seen INTEGER NOT NULL, starred INTEGER NOT NULL, date INTEGER NOT NULL, partial INTEGER NOT NULL,
    message_id TEXT NOT NULL, thread TEXT NOT NULL, refs TEXT NOT NULL,
    from_name TEXT NOT NULL, from_email TEXT NOT NULL, to_ TEXT NOT NULL, cc TEXT NOT NULL, reply_to TEXT NOT NULL,
    subject TEXT NOT NULL, snippet TEXT NOT NULL, text TEXT NOT NULL, html TEXT, attachments TEXT NOT NULL,
    UNIQUE (account, role, uid));
CREATE INDEX IF NOT EXISTS messages_thread ON messages (account, thread);
CREATE INDEX IF NOT EXISTS messages_id ON messages (account, message_id);
CREATE TABLE IF NOT EXISTS ops (
    id INTEGER PRIMARY KEY AUTOINCREMENT, account INTEGER NOT NULL, role TEXT NOT NULL, uid INTEGER NOT NULL,
    action TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS drafts (
    id INTEGER PRIMARY KEY AUTOINCREMENT, account INTEGER NOT NULL, letter TEXT NOT NULL, stage TEXT NOT NULL,
    send_at INTEGER, error TEXT, updated INTEGER NOT NULL);
";

/// The most conversations one request lists.
const LIST_MAX: usize = 500;

impl Store {
    /// `~/.colony/mail`.
    pub fn default_root() -> PathBuf {
        dirs::home_dir()
            .unwrap_or_else(|| PathBuf::from("/tmp"))
            .join(".colony/mail")
    }

    /// Opens the copy kept in `root`, making it if there is none.
    pub fn open(root: &Path) -> Result<Self> {
        for dir in [
            root.to_path_buf(),
            root.join("outgoing"),
            root.join("files"),
        ] {
            std::fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(&dir)?;
            std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))?;
        }
        let path = root.join("mail.db");
        let db = Connection::open(&path)?;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
        // What you delete is overwritten, not just unlinked.
        for (setting, value) in [("journal_mode", "wal"), ("secure_delete", "on")] {
            db.pragma_update_and_check(None, setting, value, |_| Ok(()))?;
        }
        db.execute_batch(SCHEMA)?;
        // It may or may not have gone out when the daemon stopped. Never send it twice.
        db.execute(
            "UPDATE drafts SET stage = 'draft', send_at = NULL, error = ?1 WHERE stage = 'sending'",
            ["Colony stopped while this was being sent. Look in Sent before you send it again."],
        )?;
        let store = Self {
            db: Mutex::new(db),
            root: root.canonicalize()?,
        };
        store.clear_files()?;
        Ok(store)
    }

    /// The folder everything about mail is in.
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Where copies of attachments you opened are.
    pub fn files(&self) -> PathBuf {
        self.root.join("files")
    }

    fn clear_files(&self) -> Result<()> {
        for copy in std::fs::read_dir(self.files())?.flatten() {
            std::fs::remove_dir_all(copy.path())?;
        }
        Ok(())
    }

    fn db(&self) -> MutexGuard<'_, Connection> {
        self.db.lock().unwrap_or_else(PoisonError::into_inner)
    }

    // Accounts

    pub fn accounts(&self) -> Result<Vec<Account>> {
        let db = self.db();
        let mut query = db.prepare("SELECT * FROM accounts ORDER BY id")?;
        let rows = query.query_map([], account)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn account(&self, id: i64) -> Result<Account> {
        self.db()
            .query_row("SELECT * FROM accounts WHERE id = ?1", [id], account)
            .optional()?
            .map_or_else(|| invalid("no such mail account"), Ok)
    }

    pub fn add_account(&self, new: &NewAccount) -> Result<Account> {
        let id = {
            let db = self.db();
            db.execute(
                "INSERT INTO accounts (email, name, username, imap, smtp) VALUES (?1, ?2, ?3, ?4, ?5)",
                params![
                    new.email,
                    new.name,
                    new.username.as_ref().unwrap_or(&new.email),
                    json!(new.imap).to_string(),
                    json!(new.smtp).to_string()
                ],
            )?;
            db.last_insert_rowid()
        };
        self.account(id)
    }

    /// Forgets an account and all of its mail here. Nothing changes on the server.
    pub fn remove_account(&self, id: i64) -> Result<()> {
        let mut db = self.db();
        let change = db.transaction()?;
        for table in ["messages", "folders", "ops", "drafts"] {
            change.execute(&format!("DELETE FROM {table} WHERE account = ?1"), [id])?;
        }
        change.execute("DELETE FROM accounts WHERE id = ?1", [id])?;
        change.commit()?;
        // What was deleted is also in the write-ahead log until that is emptied.
        db.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()))?;
        drop(db);
        self.clear_files()
    }

    /// Notes how a sync ended.
    pub fn synced(&self, account: i64, error: Option<&str>) -> Result<()> {
        match error {
            None => self.db().execute(
                "UPDATE accounts SET error = NULL, synced_at = ?2 WHERE id = ?1",
                params![account, now_ms()],
            )?,
            Some(why) => self.db().execute(
                "UPDATE accounts SET error = ?2 WHERE id = ?1",
                params![account, why],
            )?,
        };
        Ok(())
    }

    // Syncing

    /// Says which folder on the server a role is. When the server renumbered it, or it is
    /// another folder now, what was kept of it is forgotten and fetched again.
    pub fn use_folder(&self, account: i64, role: Role, name: &str, validity: u32) -> Result<()> {
        let mut db = self.db();
        let change = db.transaction()?;
        let key = params![account, role.as_str()];
        let known: Option<(String, u32)> = change
            .query_row(
                "SELECT name, validity FROM folders WHERE account = ?1 AND role = ?2",
                key,
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        if known.as_ref() != Some(&(name.to_string(), validity)) {
            change.execute("DELETE FROM messages WHERE account = ?1 AND role = ?2", key)?;
            change.execute("DELETE FROM ops WHERE account = ?1 AND role = ?2", key)?;
            change.execute(
                "INSERT OR REPLACE INTO folders (account, role, name, validity) VALUES (?1, ?2, ?3, ?4)",
                params![account, role.as_str(), name, validity],
            )?;
        }
        Ok(change.commit()?)
    }

    /// Makes the marks here those of the server and forgets what is no longer there. Returns
    /// the messages there that are not here, newest first, and whether anything changed.
    /// What you did and the server does not know yet stands.
    pub fn reconcile(
        &self,
        account: i64,
        role: Role,
        there: &BTreeMap<u32, Marks>,
    ) -> Result<(Vec<u32>, bool)> {
        let mut db = self.db();
        let change = db.transaction()?;
        let waiting: HashSet<u32> = change
            .prepare("SELECT uid FROM ops WHERE account = ?1 AND role = ?2")?
            .query_map(params![account, role.as_str()], |row| row.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        let here: HashMap<u32, Marks> = change
            .prepare("SELECT uid, seen, starred FROM messages WHERE account = ?1 AND role = ?2")?
            .query_map(params![account, role.as_str()], |row| {
                Ok((
                    row.get(0)?,
                    Marks {
                        seen: row.get(1)?,
                        starred: row.get(2)?,
                    },
                ))
            })?
            .collect::<rusqlite::Result<_>>()?;
        let mut changed = false;
        for (uid, marks) in here.iter().filter(|(uid, _)| !waiting.contains(uid)) {
            let key = params![account, role.as_str(), uid];
            match there.get(uid) {
                None => {
                    change.execute(
                        "DELETE FROM messages WHERE account = ?1 AND role = ?2 AND uid = ?3",
                        key,
                    )?;
                    changed = true;
                }
                Some(now) if now != marks => {
                    change.execute(
                        "UPDATE messages SET seen = ?4, starred = ?5 WHERE account = ?1 AND role = ?2 AND uid = ?3",
                        params![account, role.as_str(), uid, now.seen, now.starred],
                    )?;
                    changed = true;
                }
                Some(_) => {}
            }
        }
        change.commit()?;
        let new = there
            .keys()
            .rev()
            .filter(|uid| !here.contains_key(uid) && !waiting.contains(uid))
            .copied()
            .collect();
        Ok((new, changed))
    }

    /// Keeps messages that arrived, each in the conversation it belongs to.
    pub fn keep(&self, account: i64, role: Role, arrived: &[Arrived]) -> Result<()> {
        let mut db = self.db();
        let change = db.transaction()?;
        for one in arrived {
            // You moved it while it was being fetched.
            let waiting: bool = change.query_row(
                "SELECT EXISTS (SELECT 1 FROM ops WHERE account = ?1 AND role = ?2 AND uid = ?3)",
                params![account, role.as_str(), one.uid],
                |row| row.get(0),
            )?;
            if waiting {
                continue;
            }
            let m = &one.parsed;
            let thread = join_thread(&change, account, m)?;
            change.execute(
                "INSERT OR REPLACE INTO messages (id, account, role, uid, seen, starred, date, partial, message_id, thread,
                    refs, from_name, from_email, to_, cc, reply_to, subject, snippet, text, html, attachments)
                 VALUES ((SELECT id FROM messages WHERE account = ?1 AND role = ?2 AND uid = ?3),
                    ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19, ?20)",
                params![
                    account, role.as_str(), one.uid, one.marks.seen, one.marks.starred, one.date, one.partial,
                    m.message_id, thread, json!(m.references).to_string(), m.from.name, m.from.email,
                    json!(m.to).to_string(), json!(m.cc).to_string(), json!(m.reply_to).to_string(),
                    m.subject, m.snippet, m.text, m.html, json!(m.attachments).to_string(),
                ],
            )?;
        }
        Ok(change.commit()?)
    }

    pub fn ops(&self, account: i64) -> Result<Vec<Op>> {
        let db = self.db();
        let mut query =
            db.prepare("SELECT id, role, uid, action FROM ops WHERE account = ?1 ORDER BY id")?;
        let rows = query.query_map([account], |row| {
            Ok(Op {
                id: row.get(0)?,
                role: Role::parse(&row.get::<_, String>(1)?),
                uid: row.get(2)?,
                action: from_json(row, 3)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn op_done(&self, id: i64) -> Result<()> {
        self.db().execute("DELETE FROM ops WHERE id = ?1", [id])?;
        Ok(())
    }

    // Reading

    /// The conversations of a mailbox, newest first. `find` looks through every mailbox.
    ///
    /// ponytail: groups every kept message in memory. At 500 a folder that is a few thousand
    /// small rows; keep a table of conversations if more is ever kept.
    pub fn threads(&self, account: Option<i64>, mailbox: &str, find: &str) -> Result<Value> {
        let find = find.trim();
        let found: Option<HashSet<(i64, String)>> = if find.is_empty() {
            None
        } else {
            let like = format!(
                "%{}%",
                find.replace('\\', "\\\\")
                    .replace('%', "\\%")
                    .replace('_', "\\_")
            );
            let db = self.db();
            let mut query = db.prepare(
                "SELECT DISTINCT account, thread FROM messages WHERE subject LIKE ?1 ESCAPE '\\' OR text LIKE ?1 ESCAPE '\\'
                    OR from_name LIKE ?1 ESCAPE '\\' OR from_email LIKE ?1 ESCAPE '\\' OR to_ LIKE ?1 ESCAPE '\\'",
            )?;
            let rows = query.query_map([like], |row| Ok((row.get(0)?, row.get(1)?)))?;
            Some(rows.collect::<rusqlite::Result<_>>()?)
        };
        let db = self.db();
        let mut query = db.prepare(
            "SELECT account, thread, role, seen, starred, date, message_id, from_name, from_email, to_, subject, snippet,
                attachments <> '[]' FROM messages WHERE ?1 IS NULL OR account = ?1 ORDER BY date, id",
        )?;
        let mut groups: HashMap<(i64, String), Group> = HashMap::new();
        let mut rows = query.query([account])?;
        while let Some(row) = rows.next()? {
            let key = (row.get(0)?, row.get(1)?);
            if found.as_ref().is_some_and(|found| !found.contains(&key)) {
                continue;
            }
            groups.entry(key).or_default().add(row)?;
        }
        let unread = groups.values().filter(|g| g.in_inbox() && g.unread).count();
        let mut shown: Vec<_> = groups
            .into_iter()
            .filter(|(_, group)| found.is_some() || group.is_in(mailbox))
            .collect();
        shown.sort_by(|a, b| (b.1.date, &b.0).cmp(&(a.1.date, &a.0)));
        shown.truncate(LIST_MAX);
        let threads: Vec<_> = shown
            .into_iter()
            .map(|((account, thread), group)| group.json(account, &thread))
            .collect();
        Ok(json!({ "threads": threads, "unread": unread }))
    }

    /// Everything in a conversation, oldest first, each message once.
    pub fn thread(&self, account: i64, thread: &str) -> Result<Vec<Value>> {
        let db = self.db();
        let mut query = db.prepare(
            "SELECT * FROM messages WHERE account = ?1 AND thread = ?2
             ORDER BY date, id, CASE role WHEN 'inbox' THEN 0 WHEN 'sent' THEN 1 ELSE 2 END",
        )?;
        let rows = query.query_map(params![account, thread], |row| {
            let message_id: String = row.get("message_id")?;
            let whole: Value = json!({
                "id": row.get::<_, i64>("id")?,
                "role": row.get::<_, String>("role")?,
                "seen": row.get::<_, bool>("seen")?,
                "starred": row.get::<_, bool>("starred")?,
                "date": row.get::<_, i64>("date")?,
                "partial": row.get::<_, bool>("partial")?,
                "message_id": message_id,
                "references": json_column(row, "refs")?,
                "from": Person { name: row.get("from_name")?, email: row.get("from_email")? },
                "to": json_column(row, "to_")?,
                "cc": json_column(row, "cc")?,
                "reply_to": json_column(row, "reply_to")?,
                "subject": row.get::<_, String>("subject")?,
                "text": row.get::<_, String>("text")?,
                "html": row.get::<_, Option<String>>("html")?,
                "attachments": json_column(row, "attachments")?,
            });
            Ok((message_id, whole))
        })?;
        let mut seen = HashSet::new();
        let mut messages = Vec::new();
        for row in rows {
            let (id, message) = row?;
            if id.is_empty() || seen.insert(id) {
                messages.push(message);
            }
        }
        Ok(messages)
    }

    /// Where a message is on the server, and what it carries.
    pub fn place(&self, message: i64) -> Result<(Place, Vec<Attachment>)> {
        self.db()
            .query_row(
                "SELECT account, role, uid, attachments FROM messages WHERE id = ?1",
                [message],
                |row| {
                    Ok((
                        Place {
                            account: row.get(0)?,
                            role: Role::parse(&row.get::<_, String>(1)?),
                            uid: row.get(2)?,
                        },
                        from_json(row, 3)?,
                    ))
                },
            )
            .optional()?
            .map_or_else(|| invalid("this message is no longer here"), Ok)
    }

    /// The messages of a conversation whose text was not fetched.
    pub fn partial(&self, account: i64, thread: &str) -> Result<Vec<(Role, u32)>> {
        let db = self.db();
        let mut query = db.prepare(
            "SELECT role, uid FROM messages WHERE account = ?1 AND thread = ?2 AND partial",
        )?;
        let rows = query.query_map(params![account, thread], |row| {
            Ok((Role::parse(&row.get::<_, String>(0)?), row.get(1)?))
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Does something to a conversation here, and notes it for the server.
    pub fn act(&self, account: i64, thread: &str, action: Action) -> Result<()> {
        let mut db = self.db();
        let change = db.transaction()?;
        let copies: Vec<(i64, String, u32, bool, bool)> = change
            .prepare(
                "SELECT id, role, uid, seen, starred FROM messages WHERE account = ?1 AND thread = ?2 ORDER BY id",
            )?
            .query_map(params![account, thread], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?))
            })?
            .collect::<rusqlite::Result<_>>()?;
        if copies.is_empty() {
            return invalid("this conversation is no longer here");
        }
        // A star is for the conversation, so it goes on its last message only.
        let last = copies.last().map(|copy| copy.0);
        for (id, role, uid, seen, starred) in copies {
            let sql = match action {
                Action::Read if !seen => "UPDATE messages SET seen = 1 WHERE id = ?1",
                Action::Unread if seen && role == "inbox" => {
                    "UPDATE messages SET seen = 0 WHERE id = ?1"
                }
                Action::Star if !starred && Some(id) == last => {
                    "UPDATE messages SET starred = 1 WHERE id = ?1"
                }
                Action::Unstar if starred => "UPDATE messages SET starred = 0 WHERE id = ?1",
                Action::Archive if role == "inbox" => "DELETE FROM messages WHERE id = ?1",
                Action::Trash if role != "sent" => "DELETE FROM messages WHERE id = ?1",
                _ => continue,
            };
            change.execute(sql, [id])?;
            change.execute(
                "INSERT INTO ops (account, role, uid, action) VALUES (?1, ?2, ?3, ?4)",
                params![account, role, uid, json!(action).to_string()],
            )?;
        }
        Ok(change.commit()?)
    }

    // Writing

    pub fn drafts(&self) -> Result<Vec<Draft>> {
        let db = self.db();
        let mut query = db.prepare("SELECT * FROM drafts ORDER BY updated DESC, id DESC")?;
        let rows = query.query_map([], draft)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn draft(&self, id: i64) -> Result<Draft> {
        self.db()
            .query_row("SELECT * FROM drafts WHERE id = ?1", [id], draft)
            .optional()?
            .map_or_else(|| invalid("this draft is no longer here"), Ok)
    }

    /// Saves what you wrote so far. Only a draft can be changed, not a letter on its way.
    pub fn save_draft(&self, id: Option<i64>, account: i64, letter: &Letter) -> Result<i64> {
        let text = json!(letter).to_string();
        let db = self.db();
        let Some(id) = id else {
            db.execute(
                "INSERT INTO drafts (account, letter, stage, updated) VALUES (?1, ?2, 'draft', ?3)",
                params![account, text, now_ms()],
            )?;
            return Ok(db.last_insert_rowid());
        };
        let changed = db.execute(
            "UPDATE drafts SET account = ?2, letter = ?3, updated = ?4 WHERE id = ?1 AND stage = 'draft'",
            params![id, account, text, now_ms()],
        )?;
        if changed == 0 {
            return invalid("this message is being sent or was deleted");
        }
        Ok(id)
    }

    /// Moves a letter from one stage to another. False when it was not at `from`.
    pub fn move_draft(
        &self,
        id: i64,
        from: Stage,
        to: Stage,
        send_at: Option<i64>,
        error: Option<&str>,
    ) -> Result<bool> {
        let changed = self.db().execute(
            "UPDATE drafts SET stage = ?3, send_at = ?4, error = ?5 WHERE id = ?1 AND stage = ?2",
            params![id, stage_name(from), stage_name(to), send_at, error],
        )?;
        Ok(changed == 1)
    }

    /// Forgets a letter, unless it is being handed over now.
    pub fn delete_draft(&self, id: i64) -> Result<bool> {
        let changed = self.db().execute(
            "DELETE FROM drafts WHERE id = ?1 AND stage <> 'sending'",
            [id],
        )?;
        Ok(changed == 1)
    }

    /// Forgets a letter that was sent.
    pub fn sent(&self, id: i64) -> Result<()> {
        self.db()
            .execute("DELETE FROM drafts WHERE id = ?1", [id])?;
        Ok(())
    }
}

/// A conversation as a list shows it.
#[derive(Default)]
struct Group {
    roles: BTreeSet<Role>,
    /// Something in it is archived and not also in Sent: Gmail's archive holds everything.
    archived: HashSet<String>,
    sent: HashSet<String>,
    messages: HashSet<String>,
    unnamed: usize,
    people: Vec<String>,
    to: Vec<Person>,
    subject: String,
    snippet: String,
    date: i64,
    unread: bool,
    starred: bool,
    files: bool,
}

impl Group {
    /// Takes a row of [`Store::threads`]'s query, which come oldest first.
    fn add(&mut self, row: &Row<'_>) -> rusqlite::Result<()> {
        let role = Role::parse(&row.get::<_, String>(2)?);
        let id: String = row.get(6)?;
        self.roles.insert(role);
        self.unread |= !row.get::<_, bool>(3)?;
        self.starred |= row.get::<_, bool>(4)?;
        self.files |= row.get::<_, bool>(12)?;
        self.date = row.get(5)?;
        self.snippet = row.get(11)?;
        if self.subject.is_empty() {
            self.subject = row.get(10)?;
        }
        match role {
            Role::Sent => {
                self.sent.insert(id.clone());
                self.to = from_json(row, 9)?;
            }
            Role::Archive => {
                self.archived.insert(id.clone());
            }
            Role::Inbox => {}
        }
        if id.is_empty() {
            self.unnamed += 1;
        } else if !self.messages.insert(id) {
            return Ok(());
        }
        let (name, email): (String, String) = (row.get(7)?, row.get(8)?);
        let who = if name.is_empty() { email } else { name };
        self.people.retain(|other| *other != who);
        self.people.push(who);
        Ok(())
    }

    fn in_inbox(&self) -> bool {
        self.roles.contains(&Role::Inbox)
    }

    fn is_in(&self, mailbox: &str) -> bool {
        match mailbox {
            "sent" => self.roles.contains(&Role::Sent),
            "starred" => self.starred,
            "archive" => !self.in_inbox() && self.archived.iter().any(|id| !self.sent.contains(id)),
            _ => self.in_inbox(),
        }
    }

    fn json(self, account: i64, thread: &str) -> Value {
        json!({
            "account": account, "thread": thread, "subject": self.subject, "snippet": self.snippet,
            "people": self.people, "to": self.to, "date": self.date, "unread": self.unread,
            "starred": self.starred, "files": self.files, "count": self.messages.len() + self.unnamed,
            "in_inbox": self.in_inbox(),
        })
    }
}

/// The conversation a message belongs to: the one its first ancestor is in. Messages come
/// newest first, so an answer may be here before what it answers. When this one ties
/// together what looked like several conversations, they become one.
fn join_thread(db: &Connection, account: i64, m: &Parsed) -> Result<String> {
    let ids: Vec<_> = m
        .references
        .iter()
        .chain([&m.message_id])
        .filter(|id| !id.is_empty())
        .collect();
    let Some(root) = ids.first() else {
        return Ok(uuid::Uuid::new_v4().to_string());
    };
    let thread: String = db
        .query_row(
            "SELECT thread FROM messages WHERE account = ?1 AND message_id = ?2 LIMIT 1",
            params![account, root],
            |row| row.get(0),
        )
        .optional()?
        .unwrap_or_else(|| (*root).clone());
    let mut join = db.prepare_cached(
        "UPDATE messages SET thread = ?3 WHERE account = ?1 AND thread <> ?3 AND (thread = ?2
            OR thread IN (SELECT thread FROM messages WHERE account = ?1 AND message_id = ?2))",
    )?;
    for id in ids {
        join.execute(params![account, id, thread])?;
    }
    Ok(thread)
}

fn account(row: &Row<'_>) -> rusqlite::Result<Account> {
    let unknown = || Server {
        host: String::new(),
        port: 0,
        security: Security::Tls,
    };
    let server = |column: &str| -> rusqlite::Result<Server> {
        Ok(serde_json::from_str(&row.get::<_, String>(column)?).unwrap_or_else(|_| unknown()))
    };
    Ok(Account {
        id: row.get("id")?,
        email: row.get("email")?,
        name: row.get("name")?,
        username: row.get("username")?,
        imap: server("imap")?,
        smtp: server("smtp")?,
        error: row.get("error")?,
        synced_at: row.get("synced_at")?,
    })
}

const fn stage_name(stage: Stage) -> &'static str {
    match stage {
        Stage::Draft => "draft",
        Stage::Queued => "queued",
        Stage::Sending => "sending",
    }
}

fn draft(row: &Row<'_>) -> rusqlite::Result<Draft> {
    Ok(Draft {
        id: row.get("id")?,
        account: row.get("account")?,
        stage: match row.get::<_, String>("stage")?.as_str() {
            "queued" => Stage::Queued,
            "sending" => Stage::Sending,
            _ => Stage::Draft,
        },
        send_at: row.get("send_at")?,
        error: row.get("error")?,
        updated: row.get("updated")?,
        letter: serde_json::from_str(&row.get::<_, String>("letter")?).unwrap_or_default(),
    })
}

fn json_column(row: &Row<'_>, column: &str) -> rusqlite::Result<Value> {
    Ok(serde_json::from_str(&row.get::<_, String>(column)?).unwrap_or(Value::Null))
}

fn from_json<T: serde::de::DeserializeOwned>(row: &Row<'_>, column: usize) -> rusqlite::Result<T> {
    serde_json::from_str(&row.get::<_, String>(column)?).map_err(|e| {
        rusqlite::Error::FromSqlConversionFailure(column, rusqlite::types::Type::Text, Box::new(e))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store() -> (tempfile::TempDir, Store) {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("mail")).unwrap();
        (dir, store)
    }

    fn arrived(uid: u32, id: &str, references: &[&str]) -> Arrived {
        Arrived {
            uid,
            marks: Marks::default(),
            date: i64::from(uid),
            partial: false,
            parsed: Parsed {
                message_id: id.into(),
                references: references.iter().map(ToString::to_string).collect(),
                subject: format!("about {id}"),
                text: format!("text of {id}"),
                ..Parsed::default()
            },
        }
    }

    fn list(store: &Store, mailbox: &str) -> Vec<Value> {
        store.threads(None, mailbox, "").unwrap()["threads"]
            .as_array()
            .unwrap()
            .clone()
    }

    #[test]
    fn only_you_can_open_it() {
        let (_dir, store) = store();
        let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(store.root()), 0o700);
        assert_eq!(mode(&store.root().join("mail.db")), 0o600);
    }

    #[test]
    fn a_conversation_is_one_whatever_order_it_arrives_in() {
        for order in [
            [0, 1, 2, 3],
            [3, 2, 1, 0],
            [2, 0, 3, 1],
            [2, 1, 0, 3],
            [1, 2, 3, 0],
        ] {
            let (_dir, store) = store();
            let all = [
                arrived(1, "a", &[]),
                arrived(2, "b", &["a"]),
                // Its References header was cut short, as some programs do.
                arrived(3, "c", &["b"]),
                arrived(4, "other", &[]),
            ];
            for at in order {
                store.keep(1, Role::Inbox, &all[at..=at]).unwrap();
            }
            let threads = list(&store, "inbox");
            assert_eq!(threads.len(), 2, "{order:?}");
            assert_eq!(threads[1]["count"], 3, "{order:?}");
        }
    }

    #[test]
    fn what_you_did_stands_until_the_server_knows() {
        let (_dir, store) = store();
        store
            .keep(
                1,
                Role::Inbox,
                &[arrived(1, "a", &[]), arrived(2, "b", &[])],
            )
            .unwrap();
        store.act(1, "a", Action::Archive).unwrap();
        store.act(1, "b", Action::Read).unwrap();
        let there = BTreeMap::from([(1, Marks::default()), (2, Marks::default())]);
        assert_eq!(
            store.reconcile(1, Role::Inbox, &there).unwrap(),
            (vec![], false)
        );
        // One that was on its way when you moved it does not come back either.
        store.keep(1, Role::Inbox, &[arrived(1, "a", &[])]).unwrap();
        let threads = list(&store, "inbox");
        assert_eq!(threads.len(), 1);
        assert_eq!(threads[0]["unread"], false);
        for op in store.ops(1).unwrap() {
            store.op_done(op.id).unwrap();
        }
        // The server did not do it after all: it shows what the server has.
        assert_eq!(
            store.reconcile(1, Role::Inbox, &there).unwrap(),
            (vec![1], true)
        );
    }

    #[test]
    fn mail_gone_from_the_server_goes_here_and_new_mail_is_asked_for_newest_first() {
        let (_dir, store) = store();
        store.keep(1, Role::Inbox, &[arrived(1, "a", &[])]).unwrap();
        let there = BTreeMap::from([(5, Marks::default()), (9, Marks::default())]);
        assert_eq!(
            store.reconcile(1, Role::Inbox, &there).unwrap(),
            (vec![9, 5], true)
        );
        assert!(list(&store, "inbox").is_empty());
    }

    #[test]
    fn a_renumbered_folder_is_fetched_again() {
        let (_dir, store) = store();
        store.use_folder(1, Role::Inbox, "INBOX", 7).unwrap();
        store.keep(1, Role::Inbox, &[arrived(1, "a", &[])]).unwrap();
        store.use_folder(1, Role::Inbox, "INBOX", 7).unwrap();
        assert_eq!(list(&store, "inbox").len(), 1);
        store.use_folder(1, Role::Inbox, "INBOX", 8).unwrap();
        assert!(list(&store, "inbox").is_empty());
    }

    #[test]
    fn a_message_in_two_folders_counts_once() {
        // Gmail's archive holds what is in the inbox and what you sent, too.
        let (_dir, store) = store();
        store.keep(1, Role::Inbox, &[arrived(1, "a", &[])]).unwrap();
        store
            .keep(
                1,
                Role::Archive,
                &[
                    arrived(1, "a", &[]),
                    arrived(2, "mine", &[]),
                    arrived(3, "old", &[]),
                ],
            )
            .unwrap();
        store
            .keep(1, Role::Sent, &[arrived(1, "mine", &[])])
            .unwrap();
        assert_eq!(list(&store, "inbox")[0]["count"], 1);
        assert_eq!(store.thread(1, "a").unwrap().len(), 1);
        let archive = list(&store, "archive");
        assert_eq!(archive.len(), 1);
        assert_eq!(archive[0]["thread"], "old");
    }

    #[test]
    fn finding_looks_everywhere_and_takes_words_as_they_are() {
        let (_dir, store) = store();
        store
            .keep(
                1,
                Role::Archive,
                &[arrived(1, "a", &[]), arrived(2, "50%", &[])],
            )
            .unwrap();
        let find = |words| {
            store.threads(None, "inbox", words).unwrap()["threads"]
                .as_array()
                .unwrap()
                .len()
        };
        assert_eq!(find("TEXT OF"), 2);
        assert_eq!(find("50%"), 1);
        assert_eq!(find("%"), 1);
        assert_eq!(find("' OR 1=1 --"), 0);
    }

    #[test]
    fn a_letter_is_never_sent_twice() {
        let (dir, store) = store();
        let id = store.save_draft(None, 1, &Letter::default()).unwrap();
        assert!(store
            .move_draft(id, Stage::Draft, Stage::Queued, Some(1), None)
            .unwrap());
        assert!(store.save_draft(Some(id), 1, &Letter::default()).is_err());
        assert!(store
            .move_draft(id, Stage::Queued, Stage::Sending, None, None)
            .unwrap());
        assert!(!store
            .move_draft(id, Stage::Queued, Stage::Draft, None, None)
            .unwrap());
        assert!(!store.delete_draft(id).unwrap());
        drop(store);
        let store = Store::open(&dir.path().join("mail")).unwrap();
        let draft = store.draft(id).unwrap();
        assert_eq!(draft.stage, Stage::Draft);
        assert!(draft.error.unwrap().contains("Look in Sent"));
    }

    #[test]
    fn removing_an_account_leaves_nothing_of_it() {
        let (_dir, store) = store();
        store.keep(1, Role::Inbox, &[arrived(1, "a", &[])]).unwrap();
        store.keep(2, Role::Inbox, &[arrived(1, "b", &[])]).unwrap();
        store.remove_account(1).unwrap();
        let left = list(&store, "inbox");
        assert_eq!(left.len(), 1);
        assert_eq!(left[0]["account"], 2);
    }
}
