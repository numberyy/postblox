//! First content of a reply or a forward.

use chrono::{DateTime, FixedOffset};

const MAX_REFERENCES: usize = 100;

/// The message that is answered or forwarded.
#[derive(Debug, Clone, Copy)]
pub struct Original<'a> {
    /// Address of the sender.
    pub from: &'a str,
    /// Name of the sender.
    pub from_name: Option<&'a str>,
    /// `Reply-To` address.
    pub reply_to: Option<&'a str>,
    /// `To` addresses.
    pub to: &'a [String],
    /// `Cc` addresses.
    pub cc: &'a [String],
    /// Subject line.
    pub subject: Option<&'a str>,
    /// Text of the message.
    pub text: Option<&'a str>,
    /// `Message-ID`.
    pub message_id: Option<&'a str>,
    /// `References`, with spaces between the ids.
    pub references: Option<&'a str>,
    /// Time of the message, in the time zone to show.
    pub date: DateTime<FixedOffset>,
}

/// How a draft uses the original message.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReplyKind {
    /// Answer the sender.
    Reply,
    /// Answer the sender and the other recipients.
    ReplyAll,
    /// Pass the message on to somebody else.
    Forward,
}

/// First content of a draft.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Prefill {
    /// `To` addresses.
    pub to: Vec<String>,
    /// `Cc` addresses.
    pub cc: Vec<String>,
    /// Subject line.
    pub subject: String,
    /// The original message, as text to put below the new text.
    pub quote: String,
    /// `In-Reply-To`; empty for a forward.
    pub in_reply_to: Option<String>,
    /// `References`; empty for a forward.
    pub references: Option<String>,
}

/// Prepare a draft that answers or forwards `original`. `own` is the address
/// of the account, which does not get a copy.
pub fn prefill(original: &Original<'_>, kind: ReplyKind, own: &str) -> Prefill {
    let subject = original.subject.unwrap_or_default().trim();
    if kind == ReplyKind::Forward {
        return Prefill {
            subject: with_prefix("Fwd:", &["fwd:", "fw:"], subject),
            quote: forwarded(original),
            ..Prefill::default()
        };
    }

    let sent_by_me = original.from.eq_ignore_ascii_case(own);
    let mut to = Vec::new();
    if sent_by_me {
        add(&mut to, original.to.iter().map(String::as_str), &[]);
    } else {
        let target = original.reply_to.unwrap_or(original.from);
        add(&mut to, [target], &[]);
    }
    let mut cc = Vec::new();
    if kind == ReplyKind::ReplyAll {
        let others = original.to.iter().chain(original.cc).map(String::as_str);
        let mut known = to.clone();
        known.push(own.to_string());
        add(&mut cc, others, &known);
        if to.is_empty() && !cc.is_empty() {
            to.push(cc.remove(0));
        }
    }
    Prefill {
        to,
        cc,
        subject: with_prefix("Re:", &["re:"], subject),
        quote: quoted(original),
        in_reply_to: original.message_id.map(str::to_string),
        references: references(original),
    }
}

fn add<'a>(list: &mut Vec<String>, addresses: impl IntoIterator<Item = &'a str>, skip: &[String]) {
    for address in addresses {
        let address = address.trim();
        let known = |a: &String| a.eq_ignore_ascii_case(address);
        if !address.is_empty() && !list.iter().any(known) && !skip.iter().any(known) {
            list.push(address.to_string());
        }
    }
}

fn with_prefix(prefix: &str, known: &[&str], subject: &str) -> String {
    let lower = subject.to_lowercase();
    if known.iter().any(|known| lower.starts_with(known)) {
        subject.to_string()
    } else {
        format!("{prefix} {subject}").trim_end().to_string()
    }
}

/// The ids of the conversation. A very long list keeps the first id and the
/// newest ones.
fn references(original: &Original<'_>) -> Option<String> {
    let mut ids: Vec<&str> = original
        .references
        .unwrap_or_default()
        .split_whitespace()
        .chain(original.message_id)
        .collect();
    if ids.len() > MAX_REFERENCES {
        ids.drain(1..=ids.len() - MAX_REFERENCES);
    }
    (!ids.is_empty()).then(|| ids.join(" "))
}

fn sender(original: &Original<'_>) -> String {
    match original.from_name {
        Some(name) => format!("{name} <{}>", original.from),
        None => original.from.to_string(),
    }
}

fn date(original: &Original<'_>) -> String {
    original
        .date
        .format("%a, %-d %b %Y at %H:%M %:z")
        .to_string()
}

fn quoted(original: &Original<'_>) -> String {
    let mut out = format!("On {}, {} wrote:\n", date(original), sender(original));
    for line in original.text.unwrap_or_default().trim_end().lines() {
        out.push_str(match line {
            "" => ">",
            line if line.starts_with('>') => ">",
            _ => "> ",
        });
        out.push_str(line);
        out.push('\n');
    }
    out
}

fn forwarded(original: &Original<'_>) -> String {
    let mut out = format!(
        "---------- Forwarded message ----------\nFrom: {}\nDate: {}\nSubject: {}\nTo: {}\n",
        sender(original),
        date(original),
        original.subject.unwrap_or_default(),
        original.to.join(", "),
    );
    if !original.cc.is_empty() {
        out.push_str(&format!("Cc: {}\n", original.cc.join(", ")));
    }
    out.push('\n');
    for line in original.text.unwrap_or_default().lines() {
        out.push_str(line);
        out.push('\n');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn strings(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    fn original<'a>(to: &'a [String], cc: &'a [String]) -> Original<'a> {
        Original {
            from: "alice@example.com",
            from_name: Some("Alice"),
            reply_to: None,
            to,
            cc,
            subject: Some("Report"),
            text: Some("Line 1\r\n\r\n> older\r\n"),
            message_id: Some("2@x"),
            references: Some("1@x"),
            date: "2026-12-19T14:05:00+01:00".parse().unwrap(),
        }
    }

    const ME: &str = "me@example.com";

    #[test]
    fn test_reply_answers_the_sender_and_quotes_the_text() {
        let to = strings(&[ME, "bob@example.com"]);
        let draft = prefill(&original(&to, &[]), ReplyKind::Reply, ME);
        assert_eq!(draft.to, ["alice@example.com"]);
        assert!(draft.cc.is_empty());
        assert_eq!(draft.subject, "Re: Report");
        assert_eq!(draft.in_reply_to.as_deref(), Some("2@x"));
        assert_eq!(draft.references.as_deref(), Some("1@x 2@x"));
        assert_eq!(
            draft.quote,
            "On Sat, 19 Dec 2026 at 14:05 +01:00, Alice <alice@example.com> wrote:\n\
             > Line 1\n>\n>> older\n"
        );
    }

    #[test]
    fn test_reply_uses_reply_to() {
        let mut message = original(&[], &[]);
        message.reply_to = Some("list@example.com");
        let draft = prefill(&message, ReplyKind::Reply, ME);
        assert_eq!(draft.to, ["list@example.com"]);
    }

    #[test]
    fn test_reply_all_copies_each_other_person_once() {
        let to = strings(&["Me@Example.com", "bob@example.com", " "]);
        let cc = strings(&["BOB@example.com", "carol@example.com", "Alice@example.com"]);
        let draft = prefill(&original(&to, &cc), ReplyKind::ReplyAll, ME);
        assert_eq!(draft.to, ["alice@example.com"]);
        assert_eq!(draft.cc, ["bob@example.com", "carol@example.com"]);
    }

    #[test]
    fn test_reply_to_my_own_message_goes_to_its_recipients() {
        let to = strings(&["bob@example.com"]);
        let cc = strings(&["carol@example.com"]);
        let mut message = original(&to, &cc);
        message.from = "ME@example.com";
        let draft = prefill(&message, ReplyKind::ReplyAll, ME);
        assert_eq!(draft.to, ["bob@example.com"]);
        assert_eq!(draft.cc, ["carol@example.com"]);
    }

    #[test]
    fn test_reply_all_without_a_sender_uses_the_first_recipient() {
        let to = strings(&["bob@example.com", "carol@example.com"]);
        let mut message = original(&to, &[]);
        message.from = "";
        let draft = prefill(&message, ReplyKind::ReplyAll, ME);
        assert_eq!(draft.to, ["bob@example.com"]);
        assert_eq!(draft.cc, ["carol@example.com"]);
    }

    #[test]
    fn test_forward_has_no_recipients_and_starts_a_new_conversation() {
        let to = strings(&[ME]);
        let cc = strings(&["carol@example.com"]);
        let draft = prefill(&original(&to, &cc), ReplyKind::Forward, ME);
        assert!(draft.to.is_empty() && draft.cc.is_empty());
        assert_eq!(draft.subject, "Fwd: Report");
        assert_eq!((draft.in_reply_to, draft.references), (None, None));
        for part in [
            "From: Alice <alice@example.com>\n",
            "Cc: carol@example.com\n",
            "\n\nLine 1\n\n> older\n",
        ] {
            assert!(draft.quote.contains(part), "{part:?} in {:?}", draft.quote);
        }
    }

    #[test]
    fn test_prefix_is_not_repeated() {
        for (kind, subject, expected) in [
            (ReplyKind::Reply, Some("RE: x"), "RE: x"),
            (ReplyKind::Reply, Some("Fwd: x"), "Re: Fwd: x"),
            (ReplyKind::Forward, Some("FW: x"), "FW: x"),
            (ReplyKind::Reply, Some("Überall"), "Re: Überall"),
            (ReplyKind::Reply, None, "Re:"),
        ] {
            let mut message = original(&[], &[]);
            message.subject = subject;
            assert_eq!(prefill(&message, kind, ME).subject, expected);
        }
    }

    #[test]
    fn test_references_keep_the_first_and_the_newest_ids() {
        let many: Vec<String> = (0..150).map(|n| format!("{n}@x")).collect();
        let many = many.join(" ");
        let mut message = original(&[], &[]);
        message.references = Some(&many);
        message.message_id = Some("last@x");
        let references = prefill(&message, ReplyKind::Reply, ME).references.unwrap();
        let ids: Vec<&str> = references.split(' ').collect();
        assert_eq!(ids.len(), MAX_REFERENCES);
        assert_eq!((ids[0], ids[1], ids[99]), ("0@x", "52@x", "last@x"));

        message.references = None;
        message.message_id = None;
        assert_eq!(prefill(&message, ReplyKind::Reply, ME).references, None);
    }

    #[test]
    fn test_message_without_text_is_quoted_as_its_header_line() {
        let mut message = original(&[], &[]);
        message.text = None;
        message.from_name = None;
        let quote = prefill(&message, ReplyKind::Reply, ME).quote;
        assert!(quote.ends_with(", alice@example.com wrote:\n"), "{quote}");
    }
}
