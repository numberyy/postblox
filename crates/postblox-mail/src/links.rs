//! Finds the links of a message.

use std::collections::HashMap;

use serde::{Deserialize, Serialize};
use url::Url;

use crate::html;
use crate::text::clean_line;

/// Longest text of a link. A link that never ends has the rest of the
/// message as its text.
const MAX_TEXT_CHARS: usize = 200;

/// Endings of a host that a text can name without `https://`. Other words
/// with a dot, such as `main.rs`, are mostly the name of a file.
const USUAL_ENDINGS: &[&str] = &[
    "com", "org", "net", "gov", "edu", "io", "co", "eu", "uk", "de",
];

/// A link to a web page or to a mail address.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Link {
    /// Words of the link. Empty when the message shows only the address.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub text: String,
    /// Complete address, only with ASCII letters, as a browser opens it.
    pub url: String,
    /// The host that the words name, when the address goes to another one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub named_host: Option<String>,
}

impl Link {
    fn new(text: &str, url: &Url) -> Self {
        let text = clean_line(text);
        Self {
            named_host: url.host_str().and_then(|host| other_host(&text, host)),
            text: text.chars().take(MAX_TEXT_CHARS).collect(),
            url: url.to_string(),
        }
    }

    /// The host of a web page, or the mail address.
    pub fn target(&self) -> &str {
        let address = match self.url.split_once("://") {
            Some((_, rest)) => rest.split(['/', '?', '#']).next(),
            None => self.mail_address(),
        };
        address.unwrap_or(&self.url)
    }

    /// The address of a `mailto:` link.
    pub fn mail_address(&self) -> Option<&str> {
        self.url.strip_prefix("mailto:")?.split('?').next()
    }
}

/// The links of a message, each address once, in the order of the message.
/// Links that the sender hid are left out.
pub fn of_message(html: Option<&str>, text: &str) -> Vec<Link> {
    let mut links = Links::default();
    if let Some(html) = html {
        let (anchors, rest) = html::split_links(html);
        for anchor in anchors {
            links.add(&anchor.text, &anchor.address);
        }
        links.add_text(&rest);
    }
    links.add_text(text);
    links.found
}

/// The web addresses in a text, each once.
pub fn in_text(text: &str) -> Vec<Link> {
    of_message(None, text)
}

#[derive(Default)]
struct Links {
    found: Vec<Link>,
    places: HashMap<String, usize>,
}

impl Links {
    fn add(&mut self, text: &str, address: &str) {
        let Ok(url) = Url::parse(address) else { return };
        if !matches!(url.scheme(), "http" | "https" | "mailto") {
            return;
        }
        let link = Link::new(text, &url);
        match self.places.get(&link.url) {
            Some(&place) if self.found[place].text.is_empty() => self.found[place] = link,
            Some(_) => {}
            None => {
                self.places.insert(link.url.clone(), self.found.len());
                self.found.push(link);
            }
        }
    }

    fn add_text(&mut self, text: &str) {
        for word in text.split(|c: char| c.is_whitespace() || "<>\"`{}".contains(c)) {
            let lower = word.to_ascii_lowercase();
            let starts = ["https://", "http://", "www."].iter();
            let Some(start) = starts.filter_map(|start| lower.find(start)).min() else {
                continue;
            };
            let address = without_punctuation(&word[start..]);
            match lower[start..].starts_with("www.") {
                true => self.add("", &format!("https://{address}")),
                false => self.add("", address),
            }
        }
    }
}

/// Remove what belongs to the sentence around an address. A `)` can be the
/// end of the address when that also has the `(`.
fn without_punctuation(address: &str) -> &str {
    let count = |bracket: char| address.matches(bracket).count();
    let mut extra_brackets = count(')').saturating_sub(count('('));
    address.trim_end_matches(|c: char| match c {
        ')' if extra_brackets > 0 => {
            extra_brackets -= 1;
            true
        }
        c => ".,;:!?'*]".contains(c),
    })
}

/// The first host in the words of a link that is not `host`, and not a part
/// of the same site.
fn other_host(text: &str, host: &str) -> Option<String> {
    let is_inside = |a: &str, b: &str| {
        let rest = a.strip_suffix(b);
        rest.is_some_and(|rest| rest.is_empty() || rest.ends_with('.'))
    };
    text.split_whitespace()
        .filter_map(named_host)
        .find(|named| !is_inside(named, host) && !is_inside(host, named))
}

/// The host that a word names.
fn named_host(word: &str) -> Option<String> {
    let word = word.trim_start_matches(['(', '[', '\'', '"']);
    let word = without_punctuation(word).to_lowercase();
    let is_web = ["https://", "http://", "www."]
        .iter()
        .any(|start| word.starts_with(start));
    let url = match word.contains("://") {
        true => Url::parse(&word),
        false => Url::parse(&format!("https://{word}")),
    };
    let url = url.ok()?;
    let host = url.domain()?;
    let (_, ending) = host.rsplit_once('.')?;
    let is_host = is_web || (url.username().is_empty() && USUAL_ENDINGS.contains(&ending));
    is_host.then(|| host.trim_start_matches("www.").into())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn urls(links: &[Link]) -> Vec<&str> {
        links.iter().map(|link| link.url.as_str()).collect()
    }

    fn in_html(html: &str) -> Vec<Link> {
        of_message(Some(html), "")
    }

    #[test]
    fn test_in_text_finds_each_web_address_once() {
        let text = "See https://a.example/x?y=1, (http://b.example) <HTTPS://c.example/>.\n\
                    https://a.example/x?y=1 and www.d.example! no.link\n\
                    [words](https://e.example/a_(b)) 'https://f.example/(c)' https://g.example/?a[]=1";
        assert_eq!(
            urls(&in_text(text)),
            [
                "https://a.example/x?y=1",
                "http://b.example/",
                "https://c.example/",
                "https://www.d.example/",
                "https://e.example/a_(b)",
                "https://f.example/(c)",
                "https://g.example/?a[]=1",
            ]
        );
        assert!(in_text("").is_empty());
    }

    #[test]
    fn test_of_message_html_link_keeps_its_words_and_its_address() {
        let html = "<p>Please <a class=x href=\"https://a.example/ok?t=1&amp;u=2\">confirm \
                    <b>your</b> address</a>.</p><a HREF='mailto:help@a.example?subject=x'>Help</a>";
        let links = in_html(html);
        assert_eq!(
            urls(&links),
            [
                "https://a.example/ok?t=1&u=2",
                "mailto:help@a.example?subject=x"
            ]
        );
        assert_eq!(links[0].text, "confirm your address");
        assert_eq!(links[0].target(), "a.example");
        assert_eq!(links[0].mail_address(), None);
        assert_eq!(links[1].target(), "help@a.example");
        assert_eq!(links[1].mail_address(), Some("help@a.example"));
    }

    #[test]
    fn test_of_message_picture_link_has_the_text_of_the_picture() {
        let picture = r#"<a href="https://a.example/"><img src="cid:1" alt="Buy &amp; save"></a>"#;
        assert_eq!(in_html(picture)[0].text, "Buy & save");
        let both = format!(r#"<a href="https://a.example/"><img src="x"></a>{picture}"#);
        let links = in_html(&both);
        assert_eq!((links.len(), links[0].text.as_str()), (1, "Buy & save"));
    }

    #[test]
    fn test_of_message_hidden_link_is_left_out() {
        for hidden in [
            r#"<div style="display:none"><a href="https://evil.example/">x</a></div>"#,
            r#"<a hidden href="https://evil.example/">x</a>"#,
            r#"<!-- <a href="https://evil.example/">x</a> -->"#,
            r#"<p style="font-size:0">https://evil.example/</p>"#,
        ] {
            let html = format!(r#"{hidden}<a href="https://good.example/">shown</a>"#);
            assert_eq!(urls(&in_html(&html)), ["https://good.example/"], "{hidden}");
        }
    }

    #[test]
    fn test_of_message_only_web_and_mail_addresses_count() {
        for address in [
            "javascript:alert(1)",
            "java\nscript:alert(1)",
            "file:///etc/passwd",
            "data:text/html,x",
            "/relative",
            "#part",
            "https://",
            "",
        ] {
            let html = format!("<a href=\"{address}\">x</a>");
            assert!(in_html(&html).is_empty(), "{address:?}");
        }
        assert_eq!(
            urls(&in_html("<a href=\" https://a.ex\n\tample/ \">x</a>")),
            ["https://a.example/"]
        );
    }

    #[test]
    fn test_of_message_address_has_no_characters_that_can_lie() {
        let html = "<a href=\"https://pаypal.com/\u{202e}\u{1b}[31m\">x\u{1b}[31m</a>";
        let links = in_html(html);
        assert!(links[0].url.is_ascii(), "{links:?}");
        assert_eq!(links[0].target(), "xn--pypal-4ve.com");
        assert_eq!(links[0].text, "x[31m");
    }

    #[test]
    fn test_of_message_words_that_name_another_host_are_reported() {
        for (text, url, expected) in [
            ("paypal.com", "https://evil.example/", Some("paypal.com")),
            (
                "Go to https://www.paypal.com/login now",
                "https://paypal.com.evil.example/",
                Some("paypal.com"),
            ),
            (
                "https://paypal.com",
                "https://paypal.com@evil.example/",
                Some("paypal.com"),
            ),
            ("www.a.example", "https://a.example/x", None),
            ("a.com", "https://click.a.com/x", None),
            ("click here", "https://evil.example/", None),
            ("invoice.pdf", "https://a.example/", None),
            ("ann@b.com", "https://a.example/", None),
            ("ann@b.com", "mailto:ann@b.com", None),
        ] {
            let links = in_html(&format!("<a href=\"{url}\">{text}</a>"));
            assert_eq!(links[0].named_host.as_deref(), expected, "{text}");
        }
    }

    #[test]
    fn test_of_message_text_beside_links_is_read_and_merged() {
        let html = "<a href=\"https://a.example/\">one</a>https://b.example/<a name=x>\
                    https://c.example/</a>";
        let links = of_message(Some(html), "https://c.example/ https://d.example/");
        assert_eq!(
            urls(&links),
            [
                "https://a.example/",
                "https://b.example/",
                "https://c.example/",
                "https://d.example/"
            ]
        );
        // The words of a link are not a second link.
        let html = "<a href=\"https://evil.example/\">https://good.example/</a>";
        assert_eq!(urls(&in_html(html)), ["https://evil.example/"]);
    }

    #[test]
    fn test_of_message_malformed_links_end() {
        for html in ["<a", "<a href=", "<a href=\"", "</a></a>"] {
            assert!(in_html(html).is_empty(), "{html}");
        }
        let open = format!("<a href=https://a.example/>{}", "word ".repeat(1_000));
        assert_eq!(in_html(&open)[0].text.chars().count(), MAX_TEXT_CHARS);
    }

    #[test]
    fn test_of_message_hostile_input_takes_linear_time() {
        for part in [
            "<a href=https://a.example/>",
            "<a href=https://a.example/><img alt=x>",
            "https://a.example/)",
            "www.",
            "<a>",
            ")",
        ] {
            let html = part.repeat(20_000);
            let start = std::time::Instant::now();
            of_message(Some(&html), &html);
            let time = start.elapsed();
            assert!(time.as_secs() < 5, "{part:?} took {time:?}");
        }
    }
}
