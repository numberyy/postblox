//! Reads how to leave a mailing list, from the headers of a message.

use mail_parser::{Message, MessageParser};
use percent_encoding::percent_decode_str;
use serde::{Deserialize, Serialize};
use url::{Host, Url};

use crate::text::{clean, clean_line};

const LIST: &str = "List-Unsubscribe";
const LIST_POST: &str = "List-Unsubscribe-Post";

/// Longest message to a list. A stranger writes it and the person sends it, so
/// all of it must fit into a question.
const MAX_MAIL_CHARS: usize = 400;

/// How to leave a mailing list.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Unsubscribe {
    /// One request to this web address is enough (RFC 8058).
    Request {
        /// Address that starts with `https://`.
        url: String,
    },
    /// A message to this address.
    Mail {
        /// The address.
        to: String,
        /// Subject line.
        subject: String,
        /// Text of the message.
        text: String,
    },
    /// A web page with more questions, for a person.
    Page {
        /// Address of the page.
        url: String,
    },
}

/// Find the way out of the list that sent a message. The one with the least
/// work for the person comes first.
pub fn find(raw: &[u8]) -> Option<Unsubscribe> {
    // As in `parser::parse`, a defect must not end the program.
    std::panic::catch_unwind(|| read(raw)).ok().flatten()
}

fn read(raw: &[u8]) -> Option<Unsubscribe> {
    let message = MessageParser::default().parse(raw)?;
    let lists = values(&message, LIST);
    let urls: Vec<Url> = lists.iter().flat_map(|list| addresses(list)).collect();
    let is_one_click = lists.len() == 1 && has_one_click(&message);
    let request = urls
        .iter()
        .filter(|_| is_one_click)
        .find(|url| url.scheme() == "https" && matches!(url.host(), Some(Host::Domain(_))));
    if let Some(url) = request {
        return Some(Unsubscribe::Request {
            url: url.to_string(),
        });
    }
    let page = urls
        .iter()
        .find(|url| matches!(url.scheme(), "https" | "http"));
    urls.iter().find_map(mail).or_else(|| {
        page.map(|url| Unsubscribe::Page {
            url: url.to_string(),
        })
    })
}

/// The values of a header, each on one line.
fn values(message: &Message<'_>, name: &str) -> Vec<String> {
    message
        .headers()
        .into_iter()
        .filter(|header| header.raw_name().eq_ignore_ascii_case(name))
        .map(|header| String::from_utf8_lossy(header.raw_value()).replace(['\r', '\n'], ""))
        .collect()
}

/// Whether the sender promises that one request is enough. The signature of
/// the message must cover that promise. Without it, anybody on the way could
/// make this program call an address.
fn has_one_click(message: &Message<'_>) -> bool {
    let posts = values(message, LIST_POST);
    let is_promised = matches!(posts.as_slice(), [post] if post.trim().eq_ignore_ascii_case("List-Unsubscribe=One-Click"));
    let covers_both = |signature: &String| {
        let mut tags = signature.split(';').filter_map(|tag| tag.split_once('='));
        let signed = tags.find(|(name, _)| name.trim() == "h");
        let signed = signed.map(|(_, names)| names).unwrap_or_default();
        let covers = |name| {
            signed
                .split(':')
                .any(|one| one.trim().eq_ignore_ascii_case(name))
        };
        covers(LIST) && covers(LIST_POST)
    };
    is_promised && values(message, "DKIM-Signature").iter().any(covers_both)
}

/// The addresses between angle brackets. A long address can continue on the
/// next line, so spaces in it have no meaning.
fn addresses(list: &str) -> impl Iterator<Item = Url> + '_ {
    list.split('<').skip(1).filter_map(|part| {
        let (address, _) = part.split_once('>')?;
        let address: String = address.split_whitespace().collect();
        Url::parse(&address).ok()
    })
}

/// A message from a `mailto:` address. Other recipients than the first field
/// are ignored, so that a list can not send mail to others in my name.
fn mail(url: &Url) -> Option<Unsubscribe> {
    if url.scheme() != "mailto" {
        return None;
    }
    let decode = |text: &str| percent_decode_str(text).decode_utf8_lossy().into_owned();
    let to = clean_line(&decode(url.path())).trim().to_string();
    if to.contains([',', ' ', '<']) || !to.contains('@') {
        return None;
    }
    let fields: Vec<(String, String)> = url
        .query()
        .unwrap_or_default()
        .split('&')
        .filter_map(|field| field.split_once('='))
        .map(|(name, value)| (name.to_ascii_lowercase(), decode(value)))
        .collect();
    let field = |wanted: &str| {
        let found = fields.iter().find(|(name, _)| name == wanted);
        found.map(|(_, value)| value.as_str())
    };
    let subject = clean_line(field("subject").unwrap_or("unsubscribe"));
    let text = clean(field("body").unwrap_or_default());
    let size: usize = [&to, &subject, &text]
        .map(|part| part.chars().count())
        .iter()
        .sum();
    (size <= MAX_MAIL_CHARS).then_some(Unsubscribe::Mail { to, subject, text })
}

#[cfg(test)]
mod tests {
    use super::*;

    const SIGNED: &str =
        "DKIM-Signature: v=1; d=a.example;\r\n h=From:List-Unsubscribe\r\n :list-unsubscribe-post; b=x\r\n";
    const POST: &str = "List-Unsubscribe-Post: List-Unsubscribe=One-Click\r\n";

    fn read(headers: &str) -> Option<Unsubscribe> {
        find(
            format!("{headers}Subject: News\r\n\r\nList-Unsubscribe: <https://no.example>")
                .as_bytes(),
        )
    }

    fn page(url: &str) -> Option<Unsubscribe> {
        Some(Unsubscribe::Page { url: url.into() })
    }

    fn mail(to: &str, subject: &str, text: &str) -> Option<Unsubscribe> {
        let (to, subject, text) = (to.into(), subject.into(), text.into());
        Some(Unsubscribe::Mail { to, subject, text })
    }

    #[test]
    fn test_find_prefers_the_way_with_the_least_work() {
        let both = "List-Unsubscribe: <mailto:out@a.example>,\r\n <https://a.example/u?x=1>\r\n";
        let request = Unsubscribe::Request {
            url: "https://a.example/u?x=1".into(),
        };
        assert_eq!(read(&format!("{SIGNED}{both}{POST}")), Some(request));
        assert_eq!(read(both), mail("out@a.example", "unsubscribe", ""));
        let web = "List-Unsubscribe: (stop) <https://a.example/\r\n u>\r\n";
        assert_eq!(read(web), page("https://a.example/u"));
    }

    #[test]
    fn test_find_needs_a_signed_promise_for_one_request() {
        let list = "List-Unsubscribe: <https://a.example/u>\r\n";
        let partly = "DKIM-Signature: v=1; h=From:List-Unsubscribe; b=x\r\n";
        for headers in [
            format!("{list}{POST}"),
            format!("{partly}{list}{POST}"),
            format!("{SIGNED}{list}"),
            format!("{SIGNED}{list}List-Unsubscribe-Post: yes\r\n"),
            format!("{SIGNED}{list}{POST}{POST}"),
            format!("{SIGNED}{list}List-Unsubscribe: <mailto:x>\r\n{POST}"),
        ] {
            assert_eq!(read(&headers), page("https://a.example/u"), "{headers}");
        }
        for url in [
            "http://a.example/u",
            "https://192.168.0.1/u",
            "https://[::1]/u",
        ] {
            let headers = format!("{SIGNED}List-Unsubscribe: <{url}>\r\n{POST}");
            assert_eq!(read(&headers), page(url));
        }
    }

    #[test]
    fn test_find_reads_one_recipient_a_subject_and_a_text() {
        for (address, expected) in [
            (
                "mailto:u-me=b.example@a.example?SUBJECT=stop%20a+b&body=id%3D1%0D%0Anow",
                mail("u-me=b.example@a.example", "stop a+b", "id=1\nnow"),
            ),
            (
                "mailto:u%2B1@a.example?cc=x@b.example&bcc=y@b.example&to=z@b.example",
                mail("u+1@a.example", "unsubscribe", ""),
            ),
            (
                "mailto:u@a.example?subject=a%0D%0ABcc:%20x@b.example",
                mail("u@a.example", "a Bcc: x@b.example", ""),
            ),
            ("mailto:u@a.example,x@b.example", None),
            ("mailto:", None),
            ("ftp://a.example", None),
            ("javascript:alert(1)", None),
        ] {
            let headers = format!("List-Unsubscribe: <{address}>\r\n");
            assert_eq!(read(&headers), expected, "{address}");
        }
    }

    #[test]
    fn test_find_leaves_out_a_message_that_is_too_long_to_read() {
        let body = "x".repeat(MAX_MAIL_CHARS - "u@a.examples".len());
        let list = |body: &str| {
            let address = format!("<mailto:u@a.example?subject=s&body={body}>");
            read(&format!(
                "List-Unsubscribe: {address},\r\n <https://a.example/u>\r\n"
            ))
        };
        assert_eq!(list(&body), mail("u@a.example", "s", &body));
        assert_eq!(list(&format!("{body}x")), page("https://a.example/u"));
    }

    #[test]
    fn test_find_without_a_usable_header_is_none() {
        for headers in [
            "",
            "List-Unsubscribe:\r\n",
            "List-Unsubscribe: <\r\n",
            "List-Unsubscribe: https://a.example\r\n",
        ] {
            assert_eq!(read(headers), None, "{headers}");
        }
        assert_eq!(find(b""), None);
    }
}
