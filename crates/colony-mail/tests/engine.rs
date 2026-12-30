//! The engine against a mail server, through the requests the application makes.
//!
//! The server is `fake`. To run the same against a real IMAP server on this machine, with an
//! empty account for ann@example.com whose password is `right horse`, set
//! `COLONY_MAIL_TEST_IMAP` to its port.

mod fake;

use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use colony_mail::{Mail, Result, Store, Vault};
use serde_json::{json, Value};

use fake::{Server, PASSWORD, USER};

#[derive(Clone, Default)]
struct Memory(Arc<Mutex<HashMap<String, String>>>);

impl Vault for Memory {
    fn get(&self, name: &str) -> Result<Option<String>> {
        Ok(self.0.lock().unwrap().get(name).cloned())
    }
    fn set(&self, name: &str, value: &str) -> Result<()> {
        self.0.lock().unwrap().insert(name.into(), value.into());
        Ok(())
    }
    fn delete(&self, name: &str) -> Result<()> {
        self.0.lock().unwrap().remove(name);
        Ok(())
    }
}

struct World {
    server: Arc<Server>,
    imap: u16,
    smtp: u16,
    mail: Mail,
    vault: Memory,
    dir: tempfile::TempDir,
}

const UNDO: Duration = Duration::from_millis(400);

async fn world() -> World {
    let (server, mut imap, smtp) = Server::start().await;
    if let Ok(port) = std::env::var("COLONY_MAIL_TEST_IMAP") {
        imap = port.parse().unwrap();
    }
    let dir = tempfile::tempdir().unwrap();
    let vault = Memory::default();
    let mail = Mail::start_with(
        Store::open(&dir.path().join("mail")).unwrap(),
        vault.clone(),
        UNDO,
    )
    .unwrap();
    World {
        server,
        imap,
        smtp,
        mail,
        vault,
        dir,
    }
}

impl World {
    async fn call(&self, method: &str, params: Value) -> Value {
        self.mail
            .handle(method, &params)
            .await
            .unwrap_or_else(|e| panic!("{method}: {e}"))
    }

    async fn sign_in(&self, password: &str) -> std::result::Result<i64, String> {
        let server = |port| json!({ "host": "127.0.0.1", "port": port, "security": "none" });
        let account = json!({
            "email": USER, "name": "Ann", "password": password,
            "imap": server(self.imap), "smtp": server(self.smtp),
        });
        let added = self.mail.handle("mail_add_account", &account).await?;
        Ok(added["id"].as_i64().unwrap())
    }

    /// Puts mail in a folder on the server, as another program would.
    async fn arrive(&self, folder: &str, raw: &str) {
        let tcp = tokio::net::TcpStream::connect(("127.0.0.1", self.imap))
            .await
            .unwrap();
        let mut client = async_imap::Client::new(tcp);
        client.read_response().await.unwrap();
        let mut session = client.login(USER, PASSWORD).await.map_err(|e| e.0).unwrap();
        session.append(folder, None, None, raw).await.unwrap();
        session.logout().await.ok();
    }

    async fn threads(&self, mailbox: &str) -> Vec<Value> {
        self.call("mail_threads", json!({ "mailbox": mailbox }))
            .await["threads"]
            .as_array()
            .unwrap()
            .clone()
    }

    /// Waits until a mailbox is as it should be.
    async fn until(&self, mailbox: &str, right: impl Fn(&[Value]) -> bool) -> Vec<Value> {
        for _ in 0..200 {
            let threads = self.threads(mailbox).await;
            if right(&threads) {
                return threads;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("{mailbox} stayed {:#?}", self.threads(mailbox).await);
    }

    async fn draft(&self, account: i64, letter: Value) -> i64 {
        self.call(
            "mail_save_draft",
            json!({ "account": account, "letter": letter }),
        )
        .await["id"]
            .as_i64()
            .unwrap()
    }
}

fn letter(id: &str, subject: &str, more: &str, body: &str) -> String {
    format!(
        "From: Bob <bob@example.com>\r\nTo: {USER}\r\nSubject: {subject}\r\nMessage-ID: <{id}@bob>\r\n{more}\r\n{body}\r\n"
    )
}

#[tokio::test(flavor = "multi_thread")]
async fn mail_comes_in_is_read_moved_answered_and_kept_private() {
    let w = world().await;
    assert!(w
        .sign_in("wrong")
        .await
        .unwrap_err()
        .contains("did not accept"));
    assert_eq!(
        w.call("mail_accounts", json!({})).await["accounts"],
        json!([])
    );

    w.arrive("INBOX", &letter("1", "Lunch", "", "Noon?")).await;
    w.arrive(
        "INBOX",
        &letter(
            "2",
            "Sale",
            "Content-Type: text/html\r\n",
            "<p>Buy</p><img src=\"https://t/x.gif\">",
        ),
    )
    .await;
    let account = w.sign_in(PASSWORD).await.unwrap();
    assert!(w
        .sign_in(PASSWORD)
        .await
        .unwrap_err()
        .contains("already here"));
    let threads = w.until("inbox", |all| all.len() == 2).await;
    let lunch = threads.iter().find(|t| t["subject"] == "Lunch").unwrap();
    assert_eq!(
        (&lunch["people"], &lunch["unread"]),
        (&json!(["Bob"]), &json!(true))
    );
    let key = lunch["thread"].clone();

    // New mail is there without asking, and joins its conversation.
    let before = w.call("mail_wait", json!({})).await["version"].clone();
    tokio::time::sleep(Duration::from_millis(300)).await;
    w.arrive(
        "INBOX",
        &letter("3", "Re: Lunch", "In-Reply-To: <1@bob>\r\n", "Or one?"),
    )
    .await;
    w.until("inbox", |all| {
        all.len() == 2 && all.iter().any(|t| t["count"] == 2)
    })
    .await;
    assert_ne!(
        w.call("mail_wait", json!({ "version": before })).await["version"],
        before
    );

    let open = |thread: Value| {
        w.call(
            "mail_thread",
            json!({ "account": account, "thread": thread }),
        )
    };
    let messages = open(key.clone()).await["messages"]
        .as_array()
        .unwrap()
        .clone();
    assert_eq!(messages.len(), 2);
    assert_eq!(messages[1]["text"].as_str().unwrap().trim(), "Or one?");
    let sale = threads.iter().find(|t| t["subject"] == "Sale").unwrap()["thread"].clone();
    let html = open(sale.clone()).await["messages"][0]["html"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(
        html.contains("Buy") && !html.contains("https://t"),
        "{html}"
    );

    // What you do here is done there: a second copy of the account sees it.
    let act = |thread: Value, action: &'static str| {
        w.call(
            "mail_act",
            json!({ "account": account, "thread": thread, "action": action }),
        )
    };
    act(key.clone(), "read").await;
    act(key.clone(), "star").await;
    act(sale.clone(), "archive").await;
    assert_eq!(w.threads("inbox").await.len(), 1);
    w.until("archive", |all| all.len() == 1).await;
    let other = {
        let dir = tempfile::tempdir().unwrap();
        let mail = Mail::start(Store::open(dir.path()).unwrap(), Memory::default()).unwrap();
        World {
            server: w.server.clone(),
            imap: w.imap,
            smtp: w.smtp,
            mail,
            vault: Memory::default(),
            dir,
        }
    };
    other.sign_in(PASSWORD).await.unwrap();
    let seen = other
        .until("inbox", |all| all.len() == 1 && all[0]["count"] == 2)
        .await;
    assert_eq!(
        (&seen[0]["unread"], &seen[0]["starred"]),
        (&json!(false), &json!(true))
    );
    other
        .until("archive", |all| {
            all.len() == 1 && all[0]["subject"] == "Sale"
        })
        .await;
    act(sale, "trash").await;
    other.call("mail_look", json!({})).await;
    w.until("archive", <[Value]>::is_empty).await;

    // An answer goes out, with a file, and is in Sent and in its conversation.
    let folder = w.dir.path().join("mail/outgoing/one");
    std::fs::create_dir_all(&folder).unwrap();
    std::fs::write(folder.join("menu.txt"), "soup").unwrap();
    let draft = w
        .draft(account, json!({
            "to": "Bob <bob@example.com>", "subject": "Re: Lunch", "body": "One is fine.",
            "in_reply_to": "3@bob", "references": ["1@bob", "3@bob"], "files": [folder.join("menu.txt")],
        }))
        .await;
    w.call("mail_send", json!({ "id": draft })).await;
    w.until("sent", |all| all.len() == 1 && all[0]["count"] == 3)
        .await;
    let handed = w.server.handed.lock().unwrap().clone();
    assert_eq!(handed.len(), 1);
    assert!(handed[0].contains("One is fine.") && handed[0].contains("menu.txt"));
    assert_eq!(w.call("mail_drafts", json!({})).await["drafts"], json!([]));
    assert!(!folder.exists());

    // The file is there for the reader too.
    let messages = open(key).await["messages"].as_array().unwrap().clone();
    let mine = messages.iter().find(|m| m["role"] == "sent").unwrap();
    assert_eq!(mine["attachments"][0]["name"], "menu.txt");
    let got = w
        .call(
            "mail_attachment",
            json!({ "message": mine["id"], "index": 0 }),
        )
        .await;
    assert_eq!(
        std::fs::read_to_string(got["path"].as_str().unwrap()).unwrap(),
        "soup"
    );

    // Nothing of it is left once the account is gone.
    w.call("mail_remove_account", json!({ "id": account }))
        .await;
    assert!(w.threads("sent").await.is_empty());
    assert!(w.vault.0.lock().unwrap().is_empty());
    assert!(!holds(&w.dir.path().join("mail"), "Noon?"));
}

/// Whether any file in a folder holds these words.
fn holds(folder: &Path, words: &str) -> bool {
    std::fs::read_dir(folder).unwrap().flatten().any(|entry| {
        let path = entry.path();
        if path.is_dir() {
            holds(&path, words)
        } else {
            std::fs::read(&path)
                .unwrap()
                .windows(words.len())
                .any(|part| part == words.as_bytes())
        }
    })
}

#[tokio::test(flavor = "multi_thread")]
async fn a_letter_can_be_taken_back_and_a_refused_one_comes_back() {
    if std::env::var("COLONY_MAIL_TEST_IMAP").is_ok() {
        return;
    }
    let w = world().await;
    let account = w.sign_in(PASSWORD).await.unwrap();
    let first = |w: Value| w["drafts"][0].clone();

    let draft = w
        .draft(account, json!({ "to": "bob@example.com", "body": "Wait" }))
        .await;
    w.call("mail_send", json!({ "id": draft })).await;
    assert_eq!(
        first(w.call("mail_drafts", json!({})).await)["stage"],
        "queued"
    );
    w.call("mail_unsend", json!({ "id": draft })).await;
    tokio::time::sleep(UNDO * 2).await;
    assert!(w.server.handed.lock().unwrap().is_empty());
    assert_eq!(
        first(w.call("mail_drafts", json!({})).await)["stage"],
        "draft"
    );
    assert!(w
        .mail
        .handle("mail_unsend", &json!({ "id": draft }))
        .await
        .is_err());

    let to_nobody =
        json!({ "id": draft, "account": account, "letter": { "to": "nobody@example.com" } });
    w.call("mail_save_draft", to_nobody).await;
    w.call("mail_send", json!({ "id": draft })).await;
    for _ in 0..100 {
        tokio::time::sleep(Duration::from_millis(50)).await;
        let now = first(w.call("mail_drafts", json!({})).await);
        if now["stage"] == "draft" {
            assert!(
                now["error"].as_str().unwrap().starts_with("Not sent"),
                "{now}"
            );
            return;
        }
    }
    panic!("the refused letter did not come back");
}

#[tokio::test]
async fn bad_requests_are_refused() {
    let w = world().await;
    for (method, params) in [
        ("mail_nope", json!({})),
        ("mail_threads", json!({})),
        (
            "mail_act",
            json!({ "account": 1, "thread": "x", "action": "burn" }),
        ),
        (
            "mail_act",
            json!({ "account": 1, "thread": "x", "action": "read" }),
        ),
        ("mail_send", json!({ "id": 5 })),
        ("mail_save_draft", json!({ "account": 9, "letter": {} })),
        ("mail_attachment", json!({ "message": 1, "index": -1 })),
        ("mail_add_account", json!({ "email": "x" })),
    ] {
        assert!(
            w.mail.handle(method, &params).await.is_err(),
            "{method} {params}"
        );
    }
}
