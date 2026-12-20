//! RFC 5322 / MIME parsing: raw bytes in, [`ParsedEmail`] out.
//!
//! [`parse`] runs on every inbound IMAP message, so it is the hot path
//! (target: at least 5,000 messages per second). It wraps `mail-parser`
//! so the rest of the crate does not import it directly.
//!
//! Failures land in [`crate::error::MailError::Parse`].

use chrono::{DateTime, Utc};
use mail_parser::{AddressList, ContentType, MessageParser, PartKind, TextList};
use serde::{Deserialize, Serialize};

use crate::error::MailError;
use crate::html;

/// How a MIME part is meant to appear to the reader.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Disposition {
    /// Rendered inside the message body (e.g. an embedded image).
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
    /// Whether the part is inline or a true attachment.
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
    /// `References` header values with angle brackets stripped, in order.
    pub references: Vec<String>,
    /// Address that appears in the `From` header.
    pub from: String,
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
    /// Readable text: the first `text/plain` body part, or the visible text
    /// of the first HTML part when the message has no plain part.
    pub text_body: Option<String>,
    /// First non-empty `text/html` body part, if any.
    pub html_body: Option<String>,
    /// Decoded attachments, both inline and traditional.
    pub attachments: Vec<ParsedAttachment>,
}

/// Parse an RFC 5322 message.
///
/// # Errors
///
/// Returns [`MailError::Parse`] when the message is completely
/// unparseable.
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
/// # Ok::<(), postblox_mail::error::MailError>(())
/// ```
pub fn parse(raw: &[u8]) -> Result<ParsedEmail, MailError> {
    let message = MessageParser::default()
        .parse(raw)
        .ok_or_else(|| MailError::Parse("completely unparseable message".into()))?;

    let non_empty = |text: &String| !text.is_empty();
    let text_body = message
        .text_body()
        .next()
        .and_then(|part| {
            let text = part.text()?;
            Some(match part.kind() {
                PartKind::Html => html::to_text(&text),
                _ => text.into_owned(),
            })
        })
        .filter(non_empty);
    let html_body = message
        .html_body()
        .find(|part| matches!(part.kind(), PartKind::Html))
        .and_then(|part| part.text())
        .map(|text| text.into_owned())
        .filter(non_empty);

    let mut attachments = Vec::new();
    for (i, part) in message.parts().enumerate().skip(1) {
        let disposition = part.content_disposition();
        let is_attachment = disposition.is_some_and(|d| d.is_attachment());
        let is_inline = disposition.is_some_and(|d| d.is_inline());
        let name = part.attachment_name();
        if !is_attachment && !is_inline && name.is_none() {
            continue;
        }
        let data = match part.kind() {
            PartKind::Multipart | PartKind::Message(_) => continue,
            PartKind::Text | PartKind::Html => {
                if !is_attachment && name.is_none() {
                    continue;
                }
                match part.text() {
                    Some(text) => text.into_owned().into_bytes(),
                    None => part.decoded().into_owned(),
                }
            }
            PartKind::Binary | PartKind::InlineBinary => part.decoded().into_owned(),
        };
        let content_type = part
            .content_type()
            .map_or_else(|| "application/octet-stream".into(), mime_type);
        attachments.push(ParsedAttachment {
            filename: name.map_or_else(
                || format!("attachment_{i}.{}", mime_to_ext(&content_type)),
                str::to_string,
            ),
            content_type,
            data,
            disposition: if is_inline {
                Disposition::Inline
            } else {
                Disposition::Attachment
            },
            content_id: part.content_id().map(strip_angles),
        });
    }

    Ok(ParsedEmail {
        message_id: message.message_id().map(strip_angles),
        in_reply_to: message
            .in_reply_to()
            .and_then(|ids| ids.first())
            .map(strip_angles),
        references: message.references().map(message_ids).unwrap_or_default(),
        from: message
            .from()
            .and_then(|list| addresses(list).into_iter().next())
            .unwrap_or_default(),
        to: message.to().map(addresses).unwrap_or_default(),
        cc: message.cc().map(addresses).unwrap_or_default(),
        bcc: message.bcc().map(addresses).unwrap_or_default(),
        reply_to: message
            .reply_to()
            .and_then(|list| addresses(list).into_iter().next()),
        date: message
            .date()
            .and_then(|date| DateTime::from_timestamp(date.to_timestamp(), 0)),
        subject: message.subject().map(str::to_string),
        text_body,
        html_body,
        attachments,
    })
}

fn mime_type(content_type: ContentType<'_>) -> String {
    match content_type.subtype() {
        Some(subtype) => format!("{}/{subtype}", content_type.ctype()),
        None => content_type.ctype().to_string(),
    }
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

fn message_ids(ids: TextList<'_>) -> Vec<String> {
    ids.iter().map(strip_angles).collect()
}

fn addresses(list: AddressList<'_>) -> Vec<String> {
    list.mailboxes()
        .filter_map(|mailbox| mailbox.address().map(str::to_string))
        .collect()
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
        assert!(matches!(result.unwrap_err(), MailError::Parse(_)));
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
    fn test_parse_from_with_display_name() {
        let raw = b"From: \"John Doe\" <john@example.com>\r\nTo: x@y.com\r\n\r\nBody\r\n";
        let email = parse(raw).unwrap();
        assert_eq!(email.from, "john@example.com");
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
        assert_eq!(email.attachments[0].disposition, Disposition::Inline);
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
