//! A mail server for tests: enough IMAP and SMTP for one account, in memory, on this machine.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::broadcast;

pub const USER: &str = "ann@example.com";
pub const PASSWORD: &str = "right horse";

#[derive(Clone)]
struct Message {
    uid: u32,
    flags: Vec<String>,
    raw: Vec<u8>,
}

#[derive(Default)]
struct Folder {
    next: u32,
    messages: Vec<Message>,
}

pub struct Server {
    folders: Mutex<BTreeMap<String, Folder>>,
    news: broadcast::Sender<()>,
    /// What SMTP was handed.
    pub handed: Mutex<Vec<String>>,
}

const FOLDERS: [(&str, &str); 4] = [
    ("INBOX", ""),
    ("Archive", "\\Archive"),
    ("Sent", "\\Sent"),
    ("Trash", "\\Trash"),
];

impl Server {
    /// Starts it. Returns its IMAP and SMTP ports.
    pub async fn start() -> (Arc<Self>, u16, u16) {
        let folders = FOLDERS
            .iter()
            .map(|(name, _)| (name.to_string(), Folder::default()))
            .collect();
        let server = Arc::new(Self {
            folders: Mutex::new(folders),
            news: broadcast::channel(64).0,
            handed: Mutex::default(),
        });
        let imap = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let smtp = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let ports = (
            imap.local_addr().unwrap().port(),
            smtp.local_addr().unwrap().port(),
        );
        let (one, two) = (server.clone(), server.clone());
        tokio::spawn(async move {
            while let Ok((stream, _)) = imap.accept().await {
                let server = one.clone();
                tokio::spawn(async move { server.imap(stream).await });
            }
        });
        tokio::spawn(async move {
            while let Ok((stream, _)) = smtp.accept().await {
                let server = two.clone();
                tokio::spawn(async move { server.smtp(stream).await });
            }
        });
        (server, ports.0, ports.1)
    }

    fn add(&self, folder: &str, flags: Vec<String>, raw: Vec<u8>) {
        let mut folders = self.folders.lock().unwrap();
        let folder = folders.get_mut(folder).unwrap();
        folder.next += 1;
        let uid = folder.next;
        folder.messages.push(Message { uid, flags, raw });
        drop(folders);
        let _ = self.news.send(());
    }

    async fn imap(&self, stream: TcpStream) -> Option<()> {
        let (read, mut write) = stream.into_split();
        let mut read = BufReader::new(read);
        write.write_all(b"* OK fake\r\n").await.ok()?;
        let mut open = String::new();
        loop {
            let mut line = String::new();
            if read.read_line(&mut line).await.ok()? == 0 {
                return None;
            }
            let line = line.trim_end();
            let (tag, rest) = line.split_once(' ')?;
            let (uid, rest) = rest
                .strip_prefix("UID ")
                .map_or((false, rest), |rest| (true, rest));
            let (command, args) = rest.split_once(' ').unwrap_or((rest, ""));
            let mut out = Vec::new();
            let mut end = "OK done";
            match command {
                "CAPABILITY" => out.extend(b"* CAPABILITY IMAP4rev1 IDLE MOVE UIDPLUS\r\n"),
                "LOGIN" if args != format!("\"{USER}\" \"{PASSWORD}\"") => end = "NO wrong",
                "LIST" => {
                    for (name, mark) in FOLDERS {
                        out.extend(format!("* LIST ({mark}) \"/\" \"{name}\"\r\n").bytes());
                    }
                }
                "SELECT" => {
                    open = args.trim_matches('"').to_string();
                    let folders = self.folders.lock().unwrap();
                    let count = folders[&open].messages.len();
                    out.extend(format!("* {count} EXISTS\r\n* OK [UIDVALIDITY 7] ok\r\n").bytes());
                }
                "FETCH" => {
                    let (set, what) = args.split_once(' ')?;
                    let folders = self.folders.lock().unwrap();
                    for (at, m) in folders[&open].messages.iter().enumerate() {
                        let number = if uid {
                            m.uid
                        } else {
                            u32::try_from(at + 1).unwrap()
                        };
                        if !within(set, number) {
                            continue;
                        }
                        out.extend(
                            format!(
                                "* {} FETCH (UID {} FLAGS ({}) RFC822.SIZE {} INTERNALDATE \"01-Jan-2026 10:{:02}:00 +0000\"",
                                at + 1, m.uid, m.flags.join(" "), m.raw.len(), m.uid % 60
                            )
                            .bytes(),
                        );
                        if what.contains("BODY.PEEK[]") {
                            out.extend(format!(" BODY[] {{{}}}\r\n", m.raw.len()).bytes());
                            out.extend(&m.raw);
                        }
                        out.extend(b")\r\n");
                    }
                }
                "STORE" => {
                    let mut parts = args.splitn(3, ' ');
                    let (set, how, flags) = (parts.next()?, parts.next()?, parts.next()?);
                    let flag = flags.trim_matches(['(', ')']).to_string();
                    let mut folders = self.folders.lock().unwrap();
                    for m in &mut folders.get_mut(&open)?.messages {
                        if within(set, m.uid) {
                            m.flags.retain(|f| *f != flag);
                            if how.starts_with('+') {
                                m.flags.push(flag.clone());
                            }
                        }
                    }
                }
                "MOVE" => {
                    let (set, to) = args.split_once(' ')?;
                    let moved: Vec<_> = {
                        let mut folders = self.folders.lock().unwrap();
                        let from = &mut folders.get_mut(&open)?.messages;
                        let moved = from
                            .iter()
                            .filter(|m| within(set, m.uid))
                            .cloned()
                            .collect();
                        from.retain(|m| !within(set, m.uid));
                        moved
                    };
                    for m in moved {
                        self.add(to.trim_matches('"'), m.flags, m.raw);
                    }
                }
                "APPEND" => {
                    let size: usize = args
                        .rsplit_once('{')?
                        .1
                        .trim_end_matches('}')
                        .parse()
                        .ok()?;
                    write.write_all(b"+ go\r\n").await.ok()?;
                    let mut raw = vec![0; size + 2];
                    read.read_exact(&mut raw).await.ok()?;
                    raw.truncate(size);
                    let flags = if args.contains("\\Seen") {
                        vec!["\\Seen".to_string()]
                    } else {
                        vec![]
                    };
                    self.add(args.split(' ').next()?.trim_matches('"'), flags, raw);
                }
                "IDLE" => {
                    let mut news = self.news.subscribe();
                    write.write_all(b"+ idling\r\n").await.ok()?;
                    let mut done = String::new();
                    loop {
                        tokio::select! {
                            read = read.read_line(&mut done) => { read.ok()?; break }
                            _ = news.recv() => {
                                let count = self.folders.lock().unwrap()[&open].messages.len();
                                write.write_all(format!("* {count} EXISTS\r\n").as_bytes()).await.ok()?;
                            }
                        }
                    }
                }
                _ => {}
            }
            out.extend(format!("{tag} {end}\r\n").bytes());
            write.write_all(&out).await.ok()?;
        }
    }

    async fn smtp(&self, stream: TcpStream) -> Option<()> {
        let (read, mut write) = stream.into_split();
        let mut lines = BufReader::new(read).lines();
        write.write_all(b"220 fake\r\n").await.ok()?;
        while let Some(line) = lines.next_line().await.ok()? {
            let reply = match line.split([' ', ':']).next()?.to_uppercase().as_str() {
                "EHLO" => "250-fake\r\n250 AUTH PLAIN\r\n",
                // What `\0ann@example.com\0right horse` is in base64.
                "AUTH" if !line.ends_with("AGFubkBleGFtcGxlLmNvbQByaWdodCBob3JzZQ==") => {
                    "535 wrong\r\n"
                }
                "RCPT" if line.contains("nobody@") => "550 no such person\r\n",
                "DATA" => {
                    write.write_all(b"354 go\r\n").await.ok()?;
                    let mut text = String::new();
                    while let Some(line) = lines.next_line().await.ok()?.filter(|line| line != ".")
                    {
                        text.push_str(&line);
                        text.push('\n');
                    }
                    self.handed.lock().unwrap().push(text);
                    "250 taken\r\n"
                }
                _ => "250 ok\r\n",
            };
            write.write_all(reply.as_bytes()).await.ok()?;
        }
        Some(())
    }
}

/// Whether a set such as `1,4,7:*` holds `number`.
fn within(set: &str, number: u32) -> bool {
    set.split(',').any(|part| {
        let (from, to) = part.split_once(':').unwrap_or((part, part));
        let to = if to == "*" {
            u32::MAX
        } else {
            to.parse().unwrap()
        };
        (from.parse().unwrap()..=to).contains(&number)
    })
}
