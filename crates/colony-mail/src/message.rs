//! Reading a message as it came from the server.

use std::borrow::Cow;
use std::collections::HashSet;

use mail_parser::{Address, HeaderValue, MessageParser, MimeHeaders, PartType};
use serde::{Deserialize, Serialize};

/// The most text kept of one message, in bytes.
const TEXT_MAX: usize = 512 * 1024;
/// How much of the text a list shows, in characters.
const SNIPPET: usize = 160;
/// Beyond this depth of open tags, HTML is not turned into text or shown.
const DEPTH_MAX: usize = 400;

/// Someone a message is from or to.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Person {
    /// The name beside the address, or nothing.
    pub name: String,
    /// The address.
    pub email: String,
}

/// A file a message carries.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Attachment {
    /// Its name, safe to use as a file name.
    pub name: String,
    /// Its type, as the sender gave it.
    pub mime: String,
    /// Its size in bytes.
    pub size: usize,
}

/// What is kept of a message.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Parsed {
    pub message_id: String,
    /// The messages it follows, oldest first.
    pub references: Vec<String>,
    pub from: Person,
    pub to: Vec<Person>,
    pub cc: Vec<Person>,
    pub reply_to: Vec<Person>,
    pub subject: String,
    pub snippet: String,
    pub text: String,
    /// Cleaned: see [`clean`]. Nothing when the message has only text.
    pub html: Option<String>,
    pub attachments: Vec<Attachment>,
}

/// Reads a message. One that makes no sense gives what could be read of it.
pub fn parse(raw: &[u8]) -> Parsed {
    let Some(message) = MessageParser::default().parse(raw) else {
        return Parsed::default();
    };
    let html = message
        .html_bodies()
        .find_map(|part| match &part.body {
            PartType::Html(html) => Some(html.as_ref()),
            _ => None,
        })
        .map(|html| cut(html, TEXT_MAX))
        .filter(|html| depth(html) <= DEPTH_MAX);
    let written = message
        .text_bodies()
        .filter_map(|part| match &part.body {
            PartType::Text(text) => Some(text.as_ref()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n\n");
    let text = match html {
        Some(html) if written.trim().is_empty() => html_to_text(html),
        _ => cut(&written, TEXT_MAX).to_string(),
    };
    let mut references = ids(message.references());
    references.extend(ids(message.in_reply_to()));
    let mut seen = HashSet::new();
    references.retain(|id| seen.insert(id.clone()));
    Parsed {
        message_id: message.message_id().unwrap_or_default().to_string(),
        references,
        from: people(message.from())
            .into_iter()
            .next()
            .unwrap_or_default(),
        to: people(message.to()),
        cc: people(message.cc()),
        reply_to: people(message.reply_to()),
        subject: plain(message.subject().unwrap_or_default()),
        snippet: snippet(&text),
        text,
        html: html.map(clean),
        attachments: message
            .attachments()
            .map(|part| Attachment {
                name: file_name(part.attachment_name().unwrap_or("attachment")),
                mime: part.content_type().map_or_else(
                    || "application/octet-stream".to_string(),
                    |t| format!("{}/{}", t.ctype(), t.subtype().unwrap_or("octet-stream")),
                ),
                size: part.contents().len(),
            })
            .collect(),
    }
}

/// The contents of the attachment at `index`, counted as in [`Parsed::attachments`].
pub fn attachment(raw: &[u8], index: usize) -> Option<Vec<u8>> {
    let message = MessageParser::default().parse(raw)?;
    let part = message.attachment(u32::try_from(index).ok()?)?;
    Some(part.contents().to_vec())
}

/// Removes everything from HTML that could run, ask for something or load from the network.
/// Links stay, and pictures only when they are in the HTML itself.
fn clean(html: &str) -> String {
    ammonia::Builder::default()
        .add_generic_attributes(["style", "align", "valign", "bgcolor", "width", "height"])
        .url_schemes(HashSet::from(["http", "https", "mailto", "data"]))
        .attribute_filter(|element, attribute, value| {
            let kept = match (element, attribute) {
                (_, "style") => !loads(value),
                ("img", "src") => value.starts_with("data:image/"),
                (_, "href") => !value.trim_start().to_ascii_lowercase().starts_with("data:"),
                (_, "src" | "background" | "poster" | "srcset") => false,
                _ => true,
            };
            kept.then_some(Cow::Borrowed(value))
        })
        .clean(html)
        .to_string()
}

/// Whether a style could fetch something. A backslash can spell any of the others.
fn loads(style: &str) -> bool {
    let style = style.to_ascii_lowercase();
    ["url", "image", "import", "expression", "\\", "/*"]
        .iter()
        .any(|word| style.contains(word))
}

/// The most tags open at once, roughly: void elements are not counted, and tags nobody
/// closes are. The libraries that read HTML can run out of stack on very deep input.
fn depth(html: &str) -> usize {
    const VOID: [&str; 14] = [
        "area", "base", "br", "col", "embed", "hr", "img", "input", "link", "meta", "source",
        "track", "wbr", "p",
    ];
    let (mut open, mut most) = (0usize, 0usize);
    for tag in html.split('<').skip(1) {
        if tag.starts_with('/') {
            open = open.saturating_sub(1);
            continue;
        }
        let name: String = tag
            .chars()
            .take_while(char::is_ascii_alphanumeric)
            .collect::<String>()
            .to_ascii_lowercase();
        if !name.is_empty() && !VOID.contains(&name.as_str()) {
            open += 1;
            most = most.max(open);
        }
    }
    most
}

fn html_to_text(html: &str) -> String {
    html2text::config::plain_no_decorate()
        .no_table_borders()
        .allow_width_overflow()
        .string_from_read(html.as_bytes(), 100)
        .unwrap_or_default()
        .lines()
        .map(str::trim_end)
        .collect::<Vec<_>>()
        .join("\n")
}

fn people(address: Option<&Address<'_>>) -> Vec<Person> {
    address
        .into_iter()
        .flat_map(Address::iter)
        .map(|one| Person {
            name: plain(one.name().unwrap_or_default()),
            email: plain(one.address().unwrap_or_default()),
        })
        .filter(|person| !person.email.is_empty() || !person.name.is_empty())
        .collect()
}

fn ids(value: &HeaderValue<'_>) -> Vec<String> {
    match value {
        HeaderValue::Text(id) => vec![id.to_string()],
        HeaderValue::TextList(ids) => ids.iter().map(ToString::to_string).collect(),
        _ => Vec::new(),
    }
}

/// One line with nothing hidden in it: no control characters, and none that reorder text,
/// which can make an address or a file name read as another.
fn plain(text: &str) -> String {
    text.chars()
        .map(|c| if c.is_whitespace() { ' ' } else { c })
        .filter(|c| !c.is_control() && !hidden(*c))
        .collect::<String>()
        .trim()
        .to_string()
}

fn hidden(c: char) -> bool {
    matches!(c, '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2060}'..='\u{2069}' | '\u{feff}' | '\u{ad}' | '\u{34f}')
}

/// A name that stays inside the folder it is put in, and is not a hidden file.
pub fn file_name(name: &str) -> String {
    let name: String = plain(name)
        .chars()
        .map(|c| {
            if matches!(c, '/' | '\\' | ':') {
                '-'
            } else {
                c
            }
        })
        .take(120)
        .collect();
    let name = name.trim_start_matches(['.', ' ']);
    if name.is_empty() {
        "attachment".to_string()
    } else {
        name.to_string()
    }
}

fn snippet(text: &str) -> String {
    let words = text
        .lines()
        .filter(|line| !line.starts_with('>'))
        .flat_map(str::split_whitespace);
    let mut out = String::new();
    for word in words {
        if out.chars().count() >= SNIPPET {
            break;
        }
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(word);
    }
    plain(&out).chars().take(SNIPPET).collect()
}

/// At most `max` bytes, ending between characters.
fn cut(text: &str, max: usize) -> &str {
    if text.len() <= max {
        return text;
    }
    let end = (0..=max)
        .rev()
        .find(|at| text.is_char_boundary(*at))
        .unwrap_or(0);
    &text[..end]
}

#[cfg(test)]
mod tests {
    use super::*;

    const REPLY: &str = "From: =?utf-8?q?Zo=C3=AB?= <zoe@example.com>\r\nTo: Ann <ann@example.com>, bob@example.com\r\n\
        Subject: Re: Lunch\r\nMessage-ID: <2@x>\r\nIn-Reply-To: <1@x>\r\nReferences: <0@x> <1@x>\r\n\
        Content-Type: multipart/mixed; boundary=b\r\n\r\n--b\r\nContent-Type: text/plain\r\n\r\nYes, at noon.\r\n> Lunch?\r\n\
        --b\r\nContent-Type: application/pdf\r\nContent-Disposition: attachment; filename=\"../../menu.pdf\"\r\n\r\nPDF!\r\n--b--\r\n";

    #[test]
    fn a_reply_keeps_who_what_and_what_it_answers() {
        let m = parse(REPLY.as_bytes());
        assert_eq!(m.from.name, "Zoë");
        assert_eq!(m.to.len(), 2);
        assert_eq!(m.message_id, "2@x");
        assert_eq!(m.references, ["0@x", "1@x"]);
        assert_eq!(m.snippet, "Yes, at noon.");
        assert_eq!(m.html, None);
        assert_eq!(m.attachments[0].name, "-..-menu.pdf");
        assert_eq!(attachment(REPLY.as_bytes(), 0).unwrap(), b"PDF!");
        assert_eq!(attachment(REPLY.as_bytes(), 1), None);
    }

    #[test]
    fn html_can_neither_run_nor_load() {
        let html = clean(
            "<style>@import 'http://t/a'</style><script>x()</script><p style=\"color:red\" onclick=\"x()\">Hi</p>\
             <img src=\"https://t/pixel.gif\"><img src=\"cid:a\"><img src=\"data:image/png;base64,AA\">\
             <div style=\"background:url(https://t/b)\">b</div><div style=\"background:u\\72l(https://t/b)\">c</div>\
             <table background=\"https://t/c\"><tr><td>d</td></tr></table><link rel=\"dns-prefetch\" href=\"//t\">\
             <a href=\"https://ok/\">go</a><a href=\"javascript:x()\">no</a><a href=\"data:text/html,x\">no</a>\
             <form action=\"https://t\"><input></form><iframe src=\"https://t\"></iframe>",
        );
        for bad in [
            "//t",
            "script",
            "onclick",
            "cid:",
            "url(",
            "\\72",
            "<form",
            "<input",
            "data:text",
        ] {
            assert!(!html.contains(bad), "{bad} is still in {html}");
        }
        for good in ["color:red", "data:image/png", "https://ok/"] {
            assert!(html.contains(good), "{good} is missing from {html}");
        }
    }

    #[test]
    fn html_only_mail_is_readable_as_text() {
        let m = parse(
            b"Subject: x\r\nContent-Type: text/html\r\n\r\n<h1>Sale</h1><p>Now &amp; here</p>",
        );
        assert!(
            m.text.contains("Sale") && m.text.contains("Now & here"),
            "{}",
            m.text
        );
        assert!(m.html.unwrap().contains("<p>"));
    }

    #[test]
    fn very_deep_html_is_left_out() {
        let deep = format!(
            "Subject: x\r\nContent-Type: text/html\r\n\r\n{}hi",
            "<div>".repeat(100_000)
        );
        let m = parse(deep.as_bytes());
        assert_eq!(m.subject, "x");
        assert_eq!(m.html, None);
    }

    #[test]
    fn text_that_hides_or_reorders_is_made_plain() {
        assert_eq!(plain("a\u{202e}b\r\nc\u{200b}"), "ab  c");
        assert_eq!(file_name(".bash/rc"), "bash-rc");
        assert_eq!(file_name("\u{202e}"), "attachment");
    }

    #[test]
    fn anything_at_all_can_be_read() {
        assert_eq!(parse(b""), Parsed::default());
        parse(&[0xff; 300]);
        assert_eq!(cut("aé", 2), "a");
    }
}
