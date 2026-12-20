//! Outgoing messages as bytes.

use chrono::{DateTime, Utc};
use mail_builder::headers::address::Address;
use mail_builder::MessageBuilder;

/// A file to attach.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MimeAttachment {
    /// Name that the recipient sees.
    pub filename: String,
    /// MIME type.
    pub content_type: String,
    /// Content.
    pub data: Vec<u8>,
}

/// A plain-text message to send.
#[derive(Debug, Clone, Copy, Default)]
pub struct OutgoingMessage<'a> {
    /// Address of the sender.
    pub from: &'a str,
    /// Name of the sender.
    pub from_name: Option<&'a str>,
    /// `To` addresses.
    pub to: &'a [String],
    /// `Cc` addresses.
    pub cc: &'a [String],
    /// `Bcc` addresses. Only the sender's own copy may show them.
    pub bcc: &'a [String],
    /// Subject line.
    pub subject: &'a str,
    /// Text of the message.
    pub text: &'a str,
    /// `Message-ID`, without angle brackets.
    pub message_id: &'a str,
    /// Id of the answered message.
    pub in_reply_to: Option<&'a str>,
    /// Ids of the conversation, oldest first, with spaces between them.
    pub references: Option<&'a str>,
    /// Time of sending.
    pub date: DateTime<Utc>,
    /// Attached files.
    pub attachments: &'a [MimeAttachment],
}

/// Render a message. Header values can not start a new header.
pub fn build(message: &OutgoingMessage<'_>) -> Vec<u8> {
    let from = Address::new_address(message.from_name, message.from);
    // Ids of received mail can contain anything, and servers refuse a header
    // that is not ASCII.
    let ids = |text: &str| -> Vec<String> {
        text.split_whitespace()
            .map(|id| id.trim_matches(['<', '>']).to_string())
            .filter(|id| !id.is_empty() && id.bytes().all(|byte| byte.is_ascii_graphic()))
            .collect()
    };
    let mut builder = MessageBuilder::new()
        .from(from)
        .subject(one_line(message.subject))
        .message_id(ids(message.message_id))
        .date(message.date.timestamp())
        .text_body(message.text);
    for (name, addresses) in [("To", message.to), ("Cc", message.cc), ("Bcc", message.bcc)] {
        if !addresses.is_empty() {
            let list = addresses.iter().map(|address| address.as_str().into());
            builder = builder.header(name, Address::new_list(list.collect()));
        }
    }
    if let Some(id) = message.in_reply_to {
        builder = builder.in_reply_to(ids(id));
    }
    if let Some(references) = message.references {
        builder = builder.references(ids(references));
    }
    for file in message.attachments {
        builder = builder.attachment(
            one_line(&file.content_type),
            one_line(&file.filename),
            file.data.as_slice(),
        );
    }
    let mut raw = Vec::new();
    builder.serialize(&mut raw);
    raw
}

fn one_line(text: &str) -> String {
    text.split(['\r', '\n']).collect::<Vec<_>>().join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parser::parse;

    fn headers(raw: &[u8]) -> Vec<String> {
        let text = String::from_utf8(raw.to_vec()).unwrap();
        let (head, _) = text.split_once("\r\n\r\n").unwrap();
        head.lines()
            .filter(|line| !line.starts_with([' ', '\t']))
            .filter_map(|line| line.split_once(':'))
            .map(|(name, _)| name.to_string())
            .collect()
    }

    #[test]
    fn test_build_reply_round_trips_through_the_parser() {
        let to = ["bob@example.com".to_string()];
        let cc = ["carol@example.com".to_string()];
        let raw = build(&OutgoingMessage {
            from: "me@example.com",
            from_name: Some("Zoë, Ltd \"x\""),
            to: &to,
            cc: &cc,
            subject: "Grüße – ok",
            text: "Line one\r\nLíne two\r\n.\r\n",
            message_id: "new@example.com",
            in_reply_to: Some("<old@example.com>"),
            references: Some("root@example.com old@example.com"),
            date: DateTime::from_timestamp(1_700_000_000, 0).unwrap(),
            ..OutgoingMessage::default()
        });
        assert!(raw.is_ascii());
        let parsed = parse(&raw).unwrap();
        assert_eq!(parsed.from, "me@example.com");
        assert_eq!(parsed.from_name.as_deref(), Some("Zoë, Ltd \"x\""));
        assert_eq!((parsed.to, parsed.cc), (to.to_vec(), cc.to_vec()));
        assert_eq!(parsed.subject.as_deref(), Some("Grüße – ok"));
        assert_eq!(parsed.message_id.as_deref(), Some("new@example.com"));
        assert_eq!(parsed.in_reply_to.as_deref(), Some("old@example.com"));
        assert_eq!(parsed.references, ["root@example.com", "old@example.com"]);
        assert_eq!(parsed.date.unwrap().timestamp(), 1_700_000_000);
        assert_eq!(parsed.text_body.as_deref(), Some("Line one\nLíne two\n.\n"));
    }

    #[test]
    fn test_build_shows_bcc_and_reply_headers_only_when_given() {
        let names = headers(&build(&OutgoingMessage::default()));
        for name in ["To", "Cc", "Bcc", "In-Reply-To", "References"] {
            assert!(!names.iter().any(|n| n == name), "{name}");
        }
        let bcc = ["hidden@example.com".to_string()];
        let copy = OutgoingMessage {
            bcc: &bcc,
            ..OutgoingMessage::default()
        };
        assert_eq!(parse(&build(&copy)).unwrap().bcc, bcc);
    }

    #[test]
    fn test_build_line_breaks_in_values_do_not_add_headers() {
        let evil = "x\r\nX-Evil: 1\nX-Evil: 2\r\n\r\nbody".to_string();
        let to = [evil.clone()];
        let files = [MimeAttachment {
            filename: evil.clone(),
            content_type: evil.clone(),
            data: vec![0, 1, 2],
        }];
        let raw = build(&OutgoingMessage {
            from: &evil,
            from_name: Some(&evil),
            to: &to,
            cc: &to,
            bcc: &to,
            subject: &evil,
            text: "real body",
            message_id: &evil,
            in_reply_to: Some(&evil),
            references: Some(&evil),
            attachments: &files,
            ..OutgoingMessage::default()
        });
        let text = String::from_utf8(raw).unwrap();
        for line in text.lines() {
            assert!(!line.to_ascii_lowercase().starts_with("x-evil"), "{text}");
        }
    }

    #[test]
    fn test_build_non_ascii_filename_round_trips() {
        let files = [MimeAttachment {
            filename: "Überblick \"2026\".pdf".into(),
            content_type: "application/pdf".into(),
            data: (0..=255).collect(),
        }];
        let raw = build(&OutgoingMessage {
            text: "see file",
            attachments: &files,
            ..OutgoingMessage::default()
        });
        let parsed = parse(&raw).unwrap();
        assert_eq!(parsed.attachments.len(), 1);
        assert_eq!(parsed.attachments[0].filename, files[0].filename);
        assert_eq!(parsed.attachments[0].content_type, "application/pdf");
        assert_eq!(parsed.attachments[0].data, files[0].data);
        assert_eq!(parsed.text_body.unwrap().trim_end(), "see file");
    }
}
