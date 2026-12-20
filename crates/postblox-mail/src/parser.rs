//! Reads messages that other people sent.

use std::collections::HashSet;

use chrono::{DateTime, Utc};
use mail_parser::{AddressList, ContentType, MessageParser, MessagePart, PartKind, TextList};
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::html;
use crate::text::{clean, clean_line};

/// How a MIME part is meant to appear to the reader.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Disposition {
    /// A picture that the HTML of the message shows.
    Inline,
    /// Listed as a downloadable attachment.
    Attachment,
}

/// A single decoded attachment extracted from a parsed message.
#[derive(Debug, Clone)]
pub struct ParsedAttachment {
    /// Filename advertised by the part, or a generated `attachment_N.<ext>`.
    pub filename: String,
    /// MIME type as `type/subtype` (defaults to `application/octet-stream`).
    pub content_type: String,
    /// Raw decoded bytes of the part.
    pub data: Vec<u8>,
    /// Whether the message shows the file or only brings it.
    pub disposition: Disposition,
    /// `Content-ID` value with surrounding angle brackets stripped, if present.
    pub content_id: Option<String>,
}

/// Parsed representation of a single RFC 5322 / MIME message.
#[derive(Debug, Clone, Default)]
pub struct ParsedEmail {
    /// `Message-ID` header value with angle brackets stripped.
    pub message_id: Option<String>,
    /// First entry of the `In-Reply-To` header with angle brackets stripped.
    pub in_reply_to: Option<String>,
    /// `References` header values with angle brackets stripped, in order. Of
    /// a very long list, the first one and the newest ones.
    pub references: Vec<String>,
    /// Address that appears in the `From` header.
    pub from: String,
    /// Name of the sender, as the sender writes it.
    pub from_name: Option<String>,
    /// Addresses parsed out of the `To` header.
    pub to: Vec<String>,
    /// Addresses parsed out of the `Cc` header.
    pub cc: Vec<String>,
    /// Addresses parsed out of the `Bcc` header (present on sent copies).
    pub bcc: Vec<String>,
    /// First address of the `Reply-To` header.
    pub reply_to: Option<String>,
    /// `Date` header.
    pub date: Option<DateTime<Utc>>,
    /// Decoded `Subject` header.
    pub subject: Option<String>,
    /// All readable text: the plain text, and the visible text of HTML that
    /// has no plain version.
    pub text_body: Option<String>,
    /// The message as HTML, if the sender wrote HTML.
    pub html_body: Option<String>,
    /// Every other part of the message.
    pub attachments: Vec<ParsedAttachment>,
}

impl ParsedEmail {
    /// The `Message-ID` of this message and of every message that it
    /// answers. Messages with a common id are one conversation.
    pub fn related_ids(&self) -> Vec<&str> {
        let mut ids: Vec<&str> = Vec::new();
        let all = self
            .message_id
            .iter()
            .chain(&self.in_reply_to)
            .chain(&self.references);
        for id in all.map(String::as_str) {
            if !id.is_empty() && !ids.contains(&id) {
                ids.push(id);
            }
        }
        ids
    }
}

/// Why a message could not be read.
#[derive(Debug, Error)]
pub enum ParseError {
    /// There is no header and no text.
    #[error("the message is empty")]
    Empty,
    /// The parser has a defect.
    #[error("the parser failed")]
    Panic,
}

/// Parse an RFC 5322 message. Damaged parts are left out.
///
/// # Errors
///
/// Returns a [`ParseError`] when nothing can be read.
///
/// # Examples
///
/// ```
/// let parsed = postblox_mail::parser::parse(
///     b"From: alice@example.com\r\nTo: bob@example.com\r\nSubject: Hi\r\n\r\nHello",
/// )?;
///
/// assert_eq!(parsed.from, "alice@example.com");
/// assert_eq!(parsed.subject.as_deref(), Some("Hi"));
/// # Ok::<(), postblox_mail::parser::ParseError>(())
/// ```
pub fn parse(raw: &[u8]) -> Result<ParsedEmail, ParseError> {
    // Anybody can send bytes to this point, and other crates read them too. A
    // defect must cost one message, not the program.
    std::panic::catch_unwind(|| read(raw)).unwrap_or(Err(ParseError::Panic))
}

fn read(raw: &[u8]) -> Result<ParsedEmail, ParseError> {
    let message = MessageParser::default()
        .parse(raw)
        .ok_or(ParseError::Empty)?;

    // A message can have several texts, for example with a picture between
    // them, or with the footer of a mailing list.
    let texts: Vec<String> = message
        .text_body()
        .filter_map(|part| {
            let text = part.text()?;
            Some(match part.kind() {
                PartKind::Html => clean(&html::to_text(&text)),
                _ => clean(&text),
            })
        })
        .filter(|text| !text.trim().is_empty())
        .collect();
    let is_html = |part: MessagePart<'_>| matches!(part.kind(), PartKind::Html);
    let html = match message.html_body().any(is_html) {
        true => message.html_bodies().collect::<Vec<_>>().join("\n"),
        false => String::new(),
    };

    let shown: HashSet<&str> = html
        .match_indices("cid:")
        .filter_map(|(at, scheme)| {
            html[at + scheme.len()..]
                .split(['"', '\'', ')', '>', ' '])
                .next()
        })
        .collect();
    let mut attachments = Vec::new();
    for (i, part) in message.parts().enumerate() {
        let is_body = part.is_text() && (part.in_text_body() || part.in_html_body());
        if is_body || matches!(part.kind(), PartKind::Multipart) {
            continue;
        }
        let content_type = part
            .content_type()
            .map_or_else(|| "application/octet-stream".into(), mime_type);
        let content_id = part.content_id().map(strip_angles);
        let is_shown = content_id.as_deref().is_some_and(|id| shown.contains(id));
        attachments.push(ParsedAttachment {
            filename: part
                .attachment_name()
                .and_then(file_name)
                .unwrap_or_else(|| format!("attachment_{i}.{}", mime_to_ext(&content_type))),
            content_type,
            data: match part.text() {
                Some(text) => text.into_owned().into_bytes(),
                None => part.decoded().into_owned(),
            },
            disposition: match is_shown {
                true => Disposition::Inline,
                false => Disposition::Attachment,
            },
            content_id,
        });
    }

    Ok(ParsedEmail {
        message_id: message.message_id().map(strip_angles),
        in_reply_to: message
            .in_reply_to()
            .and_then(|ids| ids.first())
            .map(strip_angles),
        references: message.references().map(references).unwrap_or_default(),
        from: message
            .from()
            .and_then(|list| addresses(list).into_iter().next())
            .unwrap_or_default(),
        from_name: message
            .from()
            .and_then(|list| list.mailboxes().next()?.name())
            .map(clean_line)
            .filter(|name| !name.is_empty()),
        to: message.to().map(addresses).unwrap_or_default(),
        cc: message.cc().map(addresses).unwrap_or_default(),
        bcc: message.bcc().map(addresses).unwrap_or_default(),
        reply_to: message
            .reply_to()
            .and_then(|list| addresses(list).into_iter().next()),
        date: message
            .date()
            .and_then(|date| DateTime::from_timestamp(date.to_timestamp(), 0)),
        subject: message.subject().map(clean_line),
        text_body: (!texts.is_empty()).then(|| texts.join("\n\n")),
        html_body: (!html.is_empty()).then_some(html),
        attachments,
    })
}

fn mime_type(content_type: ContentType<'_>) -> String {
    clean_line(&match content_type.subtype() {
        Some(subtype) => format!("{}/{subtype}", content_type.ctype()),
        None => content_type.ctype().to_string(),
    })
}

fn mime_to_ext(content_type: &str) -> &'static str {
    match content_type {
        "image/png" => "png",
        "image/jpeg" => "jpg",
        "image/gif" => "gif",
        "image/webp" => "webp",
        "image/svg+xml" => "svg",
        "application/pdf" => "pdf",
        "text/plain" => "txt",
        "text/html" => "html",
        "text/csv" => "csv",
        "application/json" => "json",
        "application/zip" => "zip",
        "application/gzip" => "gz",
        "text/calendar" => "ics",
        "message/rfc822" | "message/global" => "eml",
        _ if content_type.starts_with("text/") || content_type.starts_with("message/") => "txt",
        _ => "bin",
    }
}

fn strip_angles(id: &str) -> String {
    id.trim()
        .trim_start_matches('<')
        .trim_end_matches('>')
        .trim()
        .to_string()
}

/// The first id names the conversation, and the last ones are the messages
/// that the reader most likely has. A hostile header can have 100,000 ids.
fn references(ids: TextList<'_>) -> Vec<String> {
    const NEWEST: usize = 100;
    let ids: Vec<&str> = ids.iter().collect();
    let newest = ids.len().saturating_sub(NEWEST).max(1);
    let first = ids.iter().take(1);
    first
        .chain(ids.iter().skip(newest))
        .map(|id| strip_angles(id))
        .collect()
}

fn addresses(list: AddressList<'_>) -> Vec<String> {
    list.mailboxes()
        .filter_map(|mailbox| mailbox.address().map(clean_line))
        .collect()
}

/// The addresses in a text that a person typed, such as
/// `Bob <bob@example.com>, "Smith, Al" <al@example.com>`. Returns `None`
/// when a part of the text has no address.
pub fn parse_addresses(text: &str) -> Option<Vec<String>> {
    let text = clean_line(text);
    if text.is_empty() {
        return Some(Vec::new());
    }
    let header = format!("To: {text}\r\n\r\n");
    let message = MessageParser::default().parse(header.as_bytes())?;
    let list = message.to()?;
    list.mailboxes()
        .map(|mailbox| mailbox.address().map(clean_line))
        .collect()
}

/// The last part of a file name that the sender chose, so that it can not
/// name another directory.
fn file_name(name: &str) -> Option<String> {
    let name = clean_line(name.rsplit(['/', '\\']).next()?);
    (!name.trim_matches('.').is_empty()).then_some(name)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture(name: &str) -> Vec<u8> {
        std::fs::read(format!(
            "{}/tests/fixtures/{name}",
            env!("CARGO_MANIFEST_DIR")
        ))
        .expect("fixture file missing")
    }

    #[test]
    fn test_parse_simple_text_all_fields() {
        let email = parse(&fixture("simple_text.eml")).unwrap();
        assert_eq!(email.message_id.as_deref(), Some("msg001@example.com"));
        assert_eq!(email.from, "sender@example.com");
        assert_eq!(email.to, vec!["recipient@example.com"]);
        assert_eq!(email.subject.as_deref(), Some("Hello World"));
        assert!(email
            .text_body
            .as_ref()
            .unwrap()
            .contains("simple test email"));
        assert!(email.in_reply_to.is_none());
        assert!(email.references.is_empty());
        assert!(email.cc.is_empty());
    }

    #[test]
    fn test_parse_multipart_both_bodies() {
        let email = parse(&fixture("multipart.eml")).unwrap();
        assert!(email.text_body.is_some());
        assert!(email.html_body.is_some());
        assert!(email
            .text_body
            .as_ref()
            .unwrap()
            .contains("plain text version"));
        assert!(email.html_body.as_ref().unwrap().contains("<b>HTML</b>"));
    }

    #[test]
    fn test_parse_non_ascii_decoded() {
        let email = parse(&fixture("non_ascii.eml")).unwrap();
        // RFC 2047 encoded subject should be decoded by mail-parser
        assert!(email.subject.is_some());
        let subj = email.subject.as_ref().unwrap();
        assert!(
            subj.contains("テスト") || subj.contains("メール"),
            "subject should contain decoded Japanese: got {subj}"
        );
        assert!(email.text_body.as_ref().unwrap().contains("こんにちは"));
    }

    #[test]
    fn test_parse_malformed_returns_ok_with_partial_data() {
        let email = parse(&fixture("malformed.eml")).unwrap();
        assert_eq!(email.from, "broken@example.com");
        assert_eq!(
            email.message_id.as_deref(),
            Some("malformed001@example.com")
        );
        assert!(email.text_body.is_some());
    }

    #[test]
    fn test_parse_no_message_id() {
        let email = parse(&fixture("no_message_id.eml")).unwrap();
        assert!(email.message_id.is_none());
        assert_eq!(email.from, "noid@example.com");
        assert!(email.text_body.is_some());
    }

    #[test]
    fn test_parse_thread_chain_references() {
        let email = parse(&fixture("thread_chain.eml")).unwrap();
        assert_eq!(email.in_reply_to.as_deref(), Some("chain002@example.com"));
        assert_eq!(
            email.references,
            vec!["chain001@example.com", "chain002@example.com"]
        );
    }

    #[test]
    fn test_parse_empty_bytes_returns_error() {
        let result = parse(b"");
        assert!(matches!(result.unwrap_err(), ParseError::Empty));
    }

    #[test]
    fn test_parse_angle_bracket_stripping() {
        let raw = b"From: a@b.com\r\nMessage-ID: <abc@example.com>\r\n\r\nBody\r\n";
        let email = parse(raw).unwrap();
        assert_eq!(email.message_id.as_deref(), Some("abc@example.com"));
    }

    #[test]
    fn test_parse_message_id_without_angles() {
        // mail-parser may or may not include angles — strip_angles is idempotent
        let id = strip_angles("abc@example.com");
        assert_eq!(id, "abc@example.com");
        let id2 = strip_angles("<abc@example.com>");
        assert_eq!(id2, "abc@example.com");
    }

    #[test]
    fn test_parse_multiple_to_addresses() {
        let raw = b"From: x@y.com\r\nTo: a@x.com, b@x.com\r\n\r\nBody\r\n";
        let email = parse(raw).unwrap();
        assert_eq!(email.to, vec!["a@x.com", "b@x.com"]);
    }

    #[test]
    fn test_parse_addresses_keeps_commas_inside_names() {
        let typed = "Bob <bob@example.com>, \"Smith, Al\" <al@example.com>,carol@example.com";
        assert_eq!(
            parse_addresses(typed).unwrap(),
            ["bob@example.com", "al@example.com", "carol@example.com"]
        );
        assert_eq!(parse_addresses(" "), Some(Vec::new()));
        for bad in ["bob", "ok@example.com, bob", ","] {
            assert_eq!(parse_addresses(bad), None, "{bad}");
        }
    }

    #[test]
    fn test_parse_message_that_is_only_a_file_keeps_the_file() {
        for (headers, name) in [
            ("Content-Type: application/pdf; name=scan.pdf", "scan.pdf"),
            ("Content-Type: application/pdf", "attachment_0.pdf"),
            (
                "Content-Type: text/plain\r\nContent-Disposition: attachment; filename=a.txt",
                "a.txt",
            ),
        ] {
            let raw = format!("From: a@b.com\r\n{headers}\r\n\r\ncontent");
            let email = parse(raw.as_bytes()).unwrap();
            assert_eq!(email.attachments.len(), 1, "{headers}");
            assert_eq!(email.attachments[0].filename, name);
            assert_eq!(email.attachments[0].data, b"content");
        }
    }

    #[test]
    fn test_file_name_can_not_name_a_directory() {
        assert_eq!(file_name("../../.ssh/id").as_deref(), Some("id"));
        assert_eq!(
            file_name("C:\\x\\Über \u{202E}a.pdf").as_deref(),
            Some("Über a.pdf")
        );
        for name in ["", "..", "a/", "./."] {
            assert_eq!(file_name(name), None, "{name:?}");
        }
    }

    #[test]
    fn test_parse_removes_escape_codes_from_everything_a_person_sees() {
        let raw = "From: \"A\x1b[2J\" <a@x.com>\r\nSubject: b\x1b]0;c\x07\r\n\r\nd\x1b[31m";
        let email = parse(raw.as_bytes()).unwrap();
        let seen = format!(
            "{:?}{:?}{:?}",
            email.from_name, email.subject, email.text_body
        );
        assert!(!seen.contains("u{1b}") && !seen.contains("u{7}"), "{seen}");
    }

    #[test]
    fn test_parse_from_with_display_name() {
        let raw = b"From: \"John Doe\" <john@example.com>\r\nTo: x@y.com\r\n\r\nBody\r\n";
        let email = parse(raw).unwrap();
        assert_eq!(email.from, "john@example.com");
        assert_eq!(email.from_name.as_deref(), Some("John Doe"));
        assert_eq!(
            parse(b"From: j@example.com\r\n\r\n").unwrap().from_name,
            None
        );
    }

    #[test]
    fn test_related_ids_lists_each_id_once_own_id_first() {
        let raw = b"Message-ID: <3@x>\r\nIn-Reply-To: <2@x>\r\nReferences: <1@x> <2@x>\r\n\r\nhi";
        assert_eq!(parse(raw).unwrap().related_ids(), ["3@x", "2@x", "1@x"]);
        assert!(ParsedEmail::default().related_ids().is_empty());
    }

    #[test]
    fn test_parse_references_multiple_ids() {
        let email = parse(&fixture("nested_quotes.eml")).unwrap();
        assert_eq!(
            email.references,
            vec!["nested001@example.com", "nested002@example.com"]
        );
    }

    #[test]
    fn test_parse_empty_body_is_none() {
        let raw = b"From: a@b.com\r\nSubject: Empty\r\n\r\n";
        let email = parse(raw).unwrap();
        assert!(email.text_body.is_none());
    }

    #[test]
    fn test_parse_attachment_multipart_has_text() {
        let email = parse(&fixture("attachment_multipart.eml")).unwrap();
        assert!(email.text_body.as_ref().unwrap().contains("attached file"));
    }

    #[test]
    fn test_parse_attachment_multipart_extracts_attachment() {
        let email = parse(&fixture("attachment_multipart.eml")).unwrap();
        assert_eq!(email.attachments.len(), 1);
        let att = &email.attachments[0];
        assert_eq!(att.filename, "data.bin");
        assert_eq!(att.content_type, "application/octet-stream");
        assert_eq!(att.disposition, Disposition::Attachment);
        assert_eq!(att.data, b"Hello World");
    }

    #[test]
    fn test_parse_simple_text_no_attachments() {
        let email = parse(&fixture("simple_text.eml")).unwrap();
        assert!(email.attachments.is_empty());
    }

    #[test]
    fn test_parse_multipart_no_spurious_attachments() {
        let email = parse(&fixture("multipart.eml")).unwrap();
        assert!(
            email.attachments.is_empty(),
            "text/plain + text/html bodies should not be treated as attachments"
        );
    }

    #[test]
    fn test_parse_inline_attachment() {
        let raw = b"From: a@b.com\r\nTo: x@y.com\r\nMIME-Version: 1.0\r\n\
Content-Type: multipart/mixed; boundary=\"bound\"\r\n\r\n\
--bound\r\nContent-Type: text/plain\r\n\r\nHello\r\n\
--bound\r\nContent-Type: image/png\r\nContent-Disposition: inline; filename=\"logo.png\"\r\n\
Content-Transfer-Encoding: base64\r\n\r\niVBORw0KGgo=\r\n\
--bound--\r\n";
        let email = parse(raw).unwrap();
        assert_eq!(email.attachments.len(), 1);
        assert_eq!(email.attachments[0].filename, "logo.png");
        assert_eq!(
            email.attachments[0].disposition,
            Disposition::Attachment,
            "no HTML shows it"
        );
    }

    /// A multipart body with the boundary `b`. Each part is headers and text.
    fn multipart(kind: &str, parts: &[&str]) -> String {
        let parts: String = parts
            .iter()
            .map(|part| format!("--b\r\n{part}\r\n"))
            .collect();
        format!("From: a@x\r\nContent-Type: multipart/{kind}; boundary=b\r\n\r\n{parts}--b--\r\n")
    }

    #[test]
    fn test_parse_keeps_every_text_of_a_message() {
        let picture = "Content-Type: image/png\r\n\r\nPNG";
        let html = "Content-Type: text/html\r\n\r\n<b>three</b>";
        let raw = multipart("mixed", &[picture, "\r\none", picture, "\r\ntwo", html]);
        let email = parse(raw.as_bytes()).unwrap();
        assert_eq!(email.text_body.as_deref(), Some("one\n\ntwo\n\nthree"));
        let html = email.html_body.unwrap();
        assert!(html.contains("one") && html.contains("two") && html.contains("<b>three</b>"));
        let names: Vec<_> = email
            .attachments
            .iter()
            .map(|file| &file.filename)
            .collect();
        assert_eq!(names, ["attachment_1.png", "attachment_3.png"]);
    }

    #[test]
    fn test_parse_keeps_parts_that_are_not_text_for_the_reader() {
        let inner = "Content-Type: message/rfc822\r\n\r\nFrom: c@x\r\nSubject: old\r\n\r\nplan";
        let raw = multipart(
            "mixed",
            &[
                "\r\nsee below",
                inner,
                "Content-Type: text/calendar\r\n\r\nBEGIN:VCALENDAR",
                "Content-Type: message/delivery-status\r\n\r\nAction: failed",
                "Content-Type: text/rfc822-headers\r\n\r\nSubject: lost",
            ],
        );
        let email = parse(raw.as_bytes()).unwrap();
        let file = |name: &str, content: &str| {
            let found = email.attachments.iter().find(|file| file.filename == name);
            let data = &found.unwrap_or_else(|| panic!("no {name}: {email:?}")).data;
            let text = String::from_utf8_lossy(data);
            assert!(text.contains(content), "{name}: {text}");
        };
        file("attachment_2.eml", "Subject: old\r\n\r\nplan");
        let text = email.text_body.clone().unwrap();
        assert!(text.contains("see below"));
        for content in ["BEGIN:VCALENDAR", "Action: failed", "Subject: lost"] {
            let is_file =
                |file: &ParsedAttachment| String::from_utf8_lossy(&file.data).contains(content);
            assert!(
                text.contains(content) || email.attachments.iter().any(is_file),
                "{content} is lost: {email:?}"
            );
        }
    }

    #[test]
    fn test_parse_very_long_references_keep_the_first_and_the_newest() {
        let ids: String = (0..5_000).map(|n| format!(" <{n}@x>\r\n")).collect();
        let raw = format!("From: a@x\r\nReferences:{ids}\r\nhi");
        let references = parse(raw.as_bytes()).unwrap().references;
        assert_eq!(references.len(), 101);
        assert_eq!(references[0], "0@x");
        assert_eq!(references[1], "4900@x");
        assert_eq!(references[100], "4999@x");
    }

    #[test]
    fn test_parse_attachment_missing_filename_generates_name() {
        let raw = b"From: a@b.com\r\nTo: x@y.com\r\nMIME-Version: 1.0\r\n\
Content-Type: multipart/mixed; boundary=\"bound\"\r\n\r\n\
--bound\r\nContent-Type: text/plain\r\n\r\nHello\r\n\
--bound\r\nContent-Type: application/pdf\r\nContent-Disposition: attachment\r\n\
Content-Transfer-Encoding: base64\r\n\r\nJVBERi0=\r\n\
--bound--\r\n";
        let email = parse(raw).unwrap();
        assert_eq!(email.attachments.len(), 1);
        assert!(
            email.attachments[0].filename.starts_with("attachment_"),
            "generated filename should start with attachment_"
        );
        assert!(
            email.attachments[0].filename.ends_with(".pdf"),
            "generated filename should end with .pdf for application/pdf"
        );
    }

    #[test]
    fn test_mime_to_ext_known_types() {
        assert_eq!(mime_to_ext("image/png"), "png");
        assert_eq!(mime_to_ext("image/jpeg"), "jpg");
        assert_eq!(mime_to_ext("application/pdf"), "pdf");
        assert_eq!(mime_to_ext("text/plain"), "txt");
        assert_eq!(mime_to_ext("application/json"), "json");
    }

    #[test]
    fn test_mime_to_ext_unknown_type() {
        assert_eq!(mime_to_ext("application/x-custom"), "bin");
    }

    #[test]
    fn test_parse_cid_attachment_extracts_content_id() {
        let raw = b"From: a@b.com\r\nTo: x@y.com\r\nMIME-Version: 1.0\r\n\
Content-Type: multipart/related; boundary=\"rel\"\r\n\r\n\
--rel\r\nContent-Type: text/html\r\n\r\n<html><img src=\"cid:logo123@example.com\"></html>\r\n\
--rel\r\nContent-Type: image/png\r\nContent-Disposition: inline; filename=\"logo.png\"\r\n\
Content-ID: <logo123@example.com>\r\n\
Content-Transfer-Encoding: base64\r\n\r\niVBORw0KGgo=\r\n\
--rel--\r\n";
        let email = parse(raw).unwrap();
        assert_eq!(email.attachments.len(), 1);
        assert_eq!(
            email.attachments[0].content_id.as_deref(),
            Some("logo123@example.com")
        );
        assert_eq!(email.attachments[0].disposition, Disposition::Inline);
    }

    #[test]
    fn test_parse_attachment_without_cid_has_none() {
        let email = parse(&fixture("attachment_multipart.eml")).unwrap();
        assert_eq!(email.attachments.len(), 1);
        assert!(email.attachments[0].content_id.is_none());
    }

    #[test]
    fn test_strip_angles_inner_whitespace() {
        assert_eq!(strip_angles("< abc@example.com >"), "abc@example.com");
        assert_eq!(strip_angles("<  spaced@ex.com  >"), "spaced@ex.com");
    }

    #[test]
    fn test_parse_reply_to_bcc_and_date_are_read() {
        let email = parse(
            b"From: list@example.com\r\nReply-To: Ann <ann@example.com>\r\n\
Bcc: hidden@example.com\r\nDate: Sat, 20 Nov 2021 14:22:01 -0800\r\n\r\nhi",
        )
        .unwrap();
        assert_eq!(email.reply_to.as_deref(), Some("ann@example.com"));
        assert_eq!(email.bcc, ["hidden@example.com"]);
        assert_eq!(
            email.date.unwrap().to_rfc3339(),
            "2021-11-20T22:22:01+00:00"
        );
    }

    #[test]
    fn test_parse_html_only_message_gives_visible_text() {
        let email = parse(
            b"From: a@example.com\r\nContent-Type: text/html\r\n\r\n\
<h1>Winter Sale</h1><p>Save</p><div style=\"display:none\">ignore me</div>",
        )
        .unwrap();
        let text = email.text_body.unwrap();
        assert_eq!(
            text.split_whitespace().collect::<Vec<_>>(),
            ["Winter", "Sale", "Save"]
        );
        assert!(email.html_body.unwrap().contains("ignore me"));
    }

    #[test]
    fn test_parse_plain_only_message_has_no_html_body() {
        let email = parse(b"From: a@example.com\r\n\r\nplain").unwrap();
        assert_eq!(email.text_body.as_deref(), Some("plain"));
        assert!(email.html_body.is_none());
    }

    #[test]
    fn test_parse_gb2312_body_is_decoded() {
        let email = parse(
            b"From: a@example.com\r\nContent-Type: text/plain; charset=gb2312\r\n\r\n\xc4\xe3\xba\xc3",
        )
        .unwrap();
        assert_eq!(email.text_body.as_deref(), Some("\u{4f60}\u{597d}"));
    }

    #[test]
    fn test_parse_deeply_nested_multipart_terminates_without_panic() {
        // Pathologically nested multipart/mixed: the parser must terminate
        // without panicking or unbounded recursion. Ok or Err both fine.
        let depth = 60;
        let mut raw = String::from("From: a@b.com\r\nSubject: nested\r\nMIME-Version: 1.0\r\n");
        for n in 0..depth {
            raw.push_str(&format!(
                "Content-Type: multipart/mixed; boundary=\"b{n}\"\r\n\r\n--b{n}\r\n"
            ));
        }
        raw.push_str("Content-Type: text/plain\r\n\r\nhi\r\n");
        for n in (0..depth).rev() {
            raw.push_str(&format!("\r\n--b{n}--\r\n"));
        }
        let _ = parse(raw.as_bytes());
    }

    #[test]
    fn test_parse_non_utf8_binary_part_does_not_choke() {
        let raw: &[u8] = b"From: a@b.com\r\nSubject: bin\r\nMIME-Version: 1.0\r\n\
Content-Type: multipart/mixed; boundary=\"x\"\r\n\r\n--x\r\n\
Content-Type: application/octet-stream\r\n\
Content-Disposition: attachment; filename=\"d.bin\"\r\n\r\n\xff\xfe\x00\x01\r\n--x--\r\n";
        let email = parse(raw).expect("non-utf8 attachment must not fail the parse");
        if let Some(att) = email.attachments.first() {
            assert!(att.data.contains(&0xff), "binary bytes should round-trip");
        }
    }

    #[test]
    fn test_parse_from_group_without_bare_address_is_empty() {
        let raw: &[u8] = b"From: undisclosed-recipients:;\r\nSubject: group\r\n\
MIME-Version: 1.0\r\nContent-Type: text/plain\r\n\r\nbody\r\n";
        let email = parse(raw).unwrap();
        assert!(
            !email.from.contains('@'),
            "a group From with no bare address yields no usable address, got {:?}",
            email.from
        );
    }
}
