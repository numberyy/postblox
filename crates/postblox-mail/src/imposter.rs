//! Finds senders that look like somebody else: the name of a known person
//! with another address, or an address such as `service@paypa1.com`.
//!
//! The answers are hints. A known person can have a second address, and the
//! best imposter sends from an account of the real person.

use std::collections::{HashMap, HashSet};

use unicode_security::skeleton;

/// Anybody can have an address here, so two people at one of these sites do
/// not belong together.
const PROVIDERS: &[&str] = &[
    "163.com",
    "aol.com",
    "fastmail.com",
    "gmail.com",
    "gmx.com",
    "gmx.de",
    "gmx.net",
    "googlemail.com",
    "hey.com",
    "hotmail.com",
    "icloud.com",
    "live.com",
    "mac.com",
    "mail.com",
    "mail.ru",
    "me.com",
    "msn.com",
    "outlook.com",
    "pm.me",
    "proton.me",
    "protonmail.com",
    "qq.com",
    "web.de",
    "yahoo.com",
    "yandex.ru",
    "ymail.com",
    "zoho.com",
];

/// Words that say what an address is for, and not whose it is.
const GENERIC: &[&str] = &[
    "account",
    "accounts",
    "admin",
    "alert",
    "alerts",
    "billing",
    "care",
    "center",
    "contact",
    "customer",
    "delivery",
    "desk",
    "do",
    "email",
    "hello",
    "help",
    "helpdesk",
    "info",
    "mail",
    "mailer",
    "marketing",
    "news",
    "newsletter",
    "no",
    "noreply",
    "not",
    "notification",
    "notifications",
    "office",
    "online",
    "order",
    "orders",
    "postmaster",
    "reply",
    "sales",
    "security",
    "service",
    "services",
    "store",
    "subsystem",
    "support",
    "system",
    "team",
    "the",
    "update",
    "updates",
    "via",
];

/// An address with more names than this sends for other people, as the mail
/// of a forum does.
const MAX_NAMES: usize = 3;

/// Short labels are often similar by chance, as `paypal` and `paypay`.
const MIN_SIMILAR_CHARS: usize = 7;

/// Shortest label that is worth a search inside another host.
const MIN_LABEL_CHARS: usize = 4;

/// Longest part of a name that is read.
const MAX_NAME_CHARS: usize = 200;

/// The people and sites that the person knows.
#[derive(Debug, Default)]
pub struct Known {
    addresses: HashMap<String, HashSet<String>>,
    sites: HashMap<String, Site>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Site {
    /// The part of a host that its owner registered, such as `example.com`.
    name: String,
    /// The first part of the name: `example`.
    label: String,
    /// The label as a person sees it.
    shape: String,
    /// The parts of the host before the name.
    below: Vec<String>,
}

impl Known {
    /// Remember addresses with each name that they used.
    pub fn new<'a>(people: impl IntoIterator<Item = (&'a str, Option<&'a str>)>) -> Self {
        let mut names: HashMap<String, HashSet<String>> = HashMap::new();
        for (address, name) in people {
            let names = names.entry(address.to_lowercase()).or_default();
            names.extend(name.map(|name| words(name).join(" ")));
        }
        let mut known = Self::default();
        for (address, names) in names {
            if let Some(site) = Site::of(&address) {
                known.sites.entry(site.name.clone()).or_insert(site);
            }
            if names.len() > MAX_NAMES {
                continue;
            }
            for name in names.into_iter().filter(|name| name.contains(' ')) {
                known
                    .addresses
                    .entry(name)
                    .or_default()
                    .insert(address.clone());
            }
        }
        known
    }

    /// Say why a new sender can be somebody else than it seems.
    pub fn doubt(&self, name: Option<&str>, address: &str) -> Option<String> {
        let site = Site::of(address)?;
        let name: String = name
            .unwrap_or_default()
            .chars()
            .take(MAX_NAME_CHARS)
            .collect();
        other_address(&name, address, &site)
            .map(|other| format!("the name shows another address: {other}"))
            .or_else(|| self.similar_site(&site))
            .or_else(|| self.same_name(&name, &site))
    }

    fn similar_site(&self, site: &Site) -> Option<String> {
        if self.sites.contains_key(&site.name) || site.is_provider() {
            return None;
        }
        let find = |is_like: &dyn Fn(&Site) -> bool| {
            let found = self.sites.values().filter(|known| is_like(known));
            found.map(|known| known.name.as_str()).min()
        };
        if let Some(known) = find(&|known| site.looks_like(known)) {
            return Some(format!("{} looks like {known}, which you know", site.name));
        }
        let known = find(&|known| site.borrows(known))?;
        Some(format!(
            "{} uses the name of {known}, which you know",
            site.name
        ))
    }

    fn same_name(&self, name: &str, site: &Site) -> Option<String> {
        let words = words(name);
        if let Some(addresses) = self.addresses.get(&words.join(" ")) {
            let is_here =
                |address: &String| Site::of(address).is_some_and(|known| known.is_same(site));
            return match addresses.iter().any(is_here) {
                true => None,
                false => addresses
                    .iter()
                    .min()
                    .map(|known| format!("you know this name with another address: {known}")),
            };
        }
        let brand = shape(&unsorted_words(name).concat());
        let is_brand = |known: &&Site| {
            known.shape == brand && brand.chars().count() >= MIN_LABEL_CHARS && !known.is_provider()
        };
        let known = self
            .sites
            .values()
            .filter(is_brand)
            .map(|known| &known.name);
        let known = known.min().filter(|_| site.shape != brand)?;
        Some(format!(
            "the name is that of {known}, which you know, but the address is not"
        ))
    }
}

impl Site {
    /// The site of a mail address. An address without a dot in its host has
    /// none.
    fn of(address: &str) -> Option<Self> {
        let (_, host) = address.rsplit_once('@')?;
        let (host, _) = idna::domain_to_unicode(host.trim_matches('.'));
        let mut labels: Vec<String> = host.to_lowercase().split('.').map(String::from).collect();
        let is_country = |label: &String| label.chars().count() == 2;
        let is_kind = |label: &String| {
            [
                "ac", "co", "com", "edu", "gob", "gov", "ne", "net", "or", "org",
            ]
            .contains(&label.as_str())
        };
        let parts = match labels.as_slice() {
            [.., _, kind, country] if is_country(country) && is_kind(kind) => 3,
            [_, _, ..] => 2,
            _ => return None,
        };
        let own = labels.split_off(labels.len() - parts);
        Some(Self {
            name: own.join("."),
            shape: shape(&own[0]),
            label: own.into_iter().next()?,
            below: labels,
        })
    }

    fn is_provider(&self) -> bool {
        PROVIDERS.contains(&self.name.as_str())
    }

    /// Whether the same people are behind both.
    fn is_same(&self, other: &Self) -> bool {
        self.name == other.name && !self.is_provider()
    }

    /// Whether a person can take this site for another one. Companies have
    /// the same label in many countries, so that alone says nothing.
    fn looks_like(&self, known: &Self) -> bool {
        if self.label == known.label {
            let ending = self.name.rsplit('.').next().unwrap_or_default();
            return ending.chars().count() != 2;
        }
        let chars = self.label.chars().count().max(known.label.chars().count());
        self.shape == known.shape
            || (chars >= MIN_SIMILAR_CHARS && strsim::osa_distance(&self.label, &known.label) == 1)
    }

    /// Whether the host has the label of another site in it, as
    /// `paypal.com.evil.example` and `paypal-support.example`.
    fn borrows(&self, known: &Self) -> bool {
        let mut parts = self.below.iter().flat_map(|label| label.split('-'));
        let mut own = self.label.split('-');
        self.label != known.label
            && known.label.chars().count() >= MIN_LABEL_CHARS
            && !GENERIC.contains(&known.label.as_str())
            && (parts.any(|part| part == known.label) || own.any(|part| part == known.label))
    }
}

/// The address in a name that is not the address of the sender.
fn other_address(name: &str, address: &str, site: &Site) -> Option<String> {
    name.split(|c: char| c.is_whitespace() || "\"'()[]<>,;:".contains(c))
        .filter(|word| !word.eq_ignore_ascii_case(address) && !word.starts_with('@'))
        .find(|word| Site::of(word).is_some_and(|other| !other.is_same(site)))
        .map(str::to_lowercase)
}

/// The words of a name that say whose it is, in a fixed order: "Lee, Ann" is
/// "Ann Lee".
fn words(name: &str) -> Vec<String> {
    let words = unsorted_words(name);
    let mut words: Vec<String> = words.iter().map(|word| shape(word)).collect();
    words.sort_unstable();
    words
}

fn unsorted_words(name: &str) -> Vec<String> {
    name.to_lowercase()
        .split(|c: char| !c.is_alphanumeric())
        .filter(|word| !word.is_empty() && !GENERIC.contains(word))
        .map(String::from)
        .collect()
}

/// One spelling for all texts that look the same: `paypa1`, `PayPaI` and
/// `раураl` with Cyrillic letters.
fn shape(text: &str) -> String {
    let same: String = skeleton(&text.to_lowercase()).collect();
    same.to_lowercase()
        .replace('i', "l")
        .replace("vv", "w")
        .replace("cl", "d")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn known() -> Known {
        Known::new([
            ("ann@acme.com", Some("Ann Lee")),
            ("me@gmail.com", Some("Max Moe")),
            ("service@paypal.com", Some("PayPal")),
            ("news@microsoft.com", None),
            ("info@wellsfargo.com", None),
            ("orders@shop.co.uk", Some("Customer Service")),
            ("hello@bankofamerica.com", Some("Bank of America")),
            ("bot@forum.example", Some("Al Bo")),
            ("bot@forum.example", Some("Cy Do")),
            ("bot@forum.example", Some("Ed Fa")),
            ("BOT@forum.example", Some("Gil Ho")),
            ("root@localhost", Some("Root Root")),
        ])
    }

    #[test]
    fn test_doubt_names_the_known_person_or_site() {
        let known = known();
        for (name, address, part) in [
            ("Ann Lee", "ann.lee@evil.example", "ann@acme.com"),
            ("LEE, Ann", "ann@gmail.com", "ann@acme.com"),
            ("Аnn Lее (Support)", "x@evil.example", "ann@acme.com"),
            ("Max Moe", "max.moe@gmail.com", "me@gmail.com"),
            ("PayPal", "x@evil.example", "name is that of paypal.com"),
            (
                "PayPaI Security Team",
                "x@evil.example",
                "name is that of paypal.com",
            ),
            (
                "Bank of America",
                "x@evil.example",
                "hello@bankofamerica.com",
            ),
            ("Wells Fargo", "x@evil.example", "that of wellsfargo.com"),
            ("", "service@paypa1.com", "paypa1.com looks like paypal.com"),
            ("", "x@mail.paypai.com", "paypai.com looks like"),
            (
                "",
                "x@xn--pypal-4ve.com",
                "pаypal.com looks like paypal.com",
            ),
            ("", "x@paypal.support", "looks like paypal.com"),
            ("", "x@rnicrosoft.com", "looks like microsoft.com"),
            ("", "x@microsft.com", "looks like microsoft.com"),
            (
                "",
                "x@paypal.com.evil.example",
                "evil.example uses the name of paypal.com",
            ),
            ("", "x@paypal-support.com", "uses the name of paypal.com"),
            (
                "ann@acme.com",
                "x@evil.example",
                "another address: ann@acme.com",
            ),
            (
                "\"Boss\" <boss@gmail.com>",
                "x@gmail.com",
                "another address: boss@gmail.com",
            ),
        ] {
            let doubt = known.doubt(Some(name), address);
            let doubt = doubt.unwrap_or_else(|| panic!("{name} <{address}>"));
            assert!(doubt.contains(part), "{name} <{address}>: {doubt}");
        }
    }

    #[test]
    fn test_doubt_is_silent_for_usual_senders() {
        let known = known();
        for (name, address) in [
            ("Ann Lee", "ann.lee@mail.acme.com"),
            ("Ann Smith", "ann@evil.example"),
            ("Ann", "ann@evil.example"),
            ("Al Bo", "al@bo.example"),
            ("Customer Service", "service@other.example"),
            ("PayPal", "service@paypal.co.uk"),
            ("PayPal", "x@mail.paypal.com"),
            ("", "x@paypay.com"),
            ("", "x@hotmail.com"),
            ("", "x@boutique.co.uk"),
            ("x@gmail.com", "X@gmail.com"),
            ("ann@acme.com", "lists@acme.com"),
            ("a @ b", "x@other.example"),
            ("@ann", "x@other.example"),
            ("Root Root", "x@localhost"),
            ("", ""),
            ("...", "x@..."),
        ] {
            assert_eq!(known.doubt(Some(name), address), None, "{name} <{address}>");
        }
        assert_eq!(known.doubt(None, "x@other.example"), None);
        assert_eq!(Known::default().doubt(Some("Ann Lee"), "x@y.example"), None);
    }

    #[test]
    fn test_site_is_what_the_owner_registered() {
        for (address, name, label) in [
            ("a@example.com", "example.com", "example"),
            ("a@b@Mail.Example.COM.", "example.com", "example"),
            ("a@x.example.co.uk", "example.co.uk", "example"),
            ("a@co.uk", "co.uk", "co"),
            ("a@example.de", "example.de", "example"),
        ] {
            let site = Site::of(address).unwrap();
            assert_eq!((site.name.as_str(), site.label.as_str()), (name, label));
        }
        for address in ["", "a", "a@", "a@localhost"] {
            assert_eq!(Site::of(address), None, "{address}");
        }
    }
}
