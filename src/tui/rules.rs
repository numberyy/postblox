//! Rules for agents as one line of text.

use super::app::email;
use crate::db::rules::NewRule;
use crate::models::{Account, Action, Rule};

/// How to write a rule.
pub(super) const SYNTAX: &str =
    "allow|ask|deny  read|draft|change|delete|send  [to ADDRESS] [by AGENT] [in ACCOUNT]\n\
     deny read  [with ADDRESS] [subject \"TEXT\"]  hides only this mail";

/// Take the next word, or the text between two quotation marks.
fn next_word<'a>(text: &mut &'a str) -> Result<Option<&'a str>, String> {
    let rest = text.trim_start();
    let (word, rest) = match rest.strip_prefix('"') {
        Some(quoted) => quoted
            .split_once('"')
            .ok_or("the second quotation mark is missing")?,
        None => rest.split_at(rest.find(char::is_whitespace).unwrap_or(rest.len())),
    };
    let is_end = text.trim_start().is_empty();
    *text = rest;
    Ok((!is_end).then_some(word))
}

/// Read a rule.
pub(super) fn parse(mut text: &str, accounts: &[Account]) -> Result<NewRule, String> {
    let effect = next_word(&mut text)?.unwrap_or_default();
    let effect = effect
        .parse()
        .map_err(|_| format!("'{effect}' is not allow, ask or deny"))?;
    let action = next_word(&mut text)?.unwrap_or_default();
    let action = action
        .parse()
        .map_err(|_| format!("'{action}' is not read, draft, change, delete or send"))?;
    let mut rule = NewRule {
        agent: None,
        account_id: None,
        action,
        effect,
        addresses: None,
        subject: None,
    };
    while let Some(word) = next_word(&mut text)? {
        let value = next_word(&mut text)?;
        let value = value.ok_or_else(|| format!("a value after '{word}' is missing"))?;
        match word {
            "to" if action != Action::Send => return Err("'to' is only for 'send'".into()),
            "with" if action != Action::Read => return Err("'with' is only for 'read'".into()),
            "to" | "with" => rule.addresses = Some(value.into()),
            "subject" => rule.subject = Some(value.into()),
            "by" => rule.agent = Some(value.into()),
            "in" => {
                let account = accounts
                    .iter()
                    .find(|account| account.email.eq_ignore_ascii_case(value));
                let account = account.ok_or_else(|| format!("there is no account '{value}'"))?;
                rule.account_id = Some(account.id);
            }
            _ => return Err(format!("'{word}' is not to, with, subject, by or in")),
        }
    }
    rule.check()?;
    Ok(rule)
}

/// Write a rule so that [`parse`] reads it.
pub(super) fn describe(rule: &Rule, accounts: &[Account]) -> String {
    let mut text = format!("{} {}", rule.effect, rule.action);
    let people = match rule.action {
        Action::Read => "with",
        _ => "to",
    };
    let subject = rule.subject.as_ref().map(|text| format!("\"{text}\""));
    for (word, value) in [
        (people, rule.addresses.as_deref()),
        ("subject", subject.as_deref()),
        ("by", rule.agent.as_deref()),
        ("in", rule.account_id.map(|id| email(accounts, id))),
    ] {
        if let Some(value) = value {
            text.push_str(&format!(" {word} {value}"));
        }
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::tests::account;

    #[test]
    fn test_parse_and_describe_are_the_same_language() {
        let accounts = [account("me@example.com")];
        for text in [
            "allow send to *@example.com,ann@example.org by claude-code in me@example.com",
            "deny read",
            "ask delete by codex",
            "deny read with *@bank.example subject \"salary review\" by codex",
        ] {
            let new = parse(text, &accounts).unwrap();
            let rule = Rule {
                id: uuid::Uuid::new_v4(),
                agent: new.agent,
                account_id: new.account_id,
                action: new.action,
                effect: new.effect,
                addresses: new.addresses,
                subject: new.subject,
                created_at: chrono::Utc::now(),
            };
            assert_eq!(describe(&rule, &accounts), text);
        }
    }

    #[test]
    fn test_parse_explains_what_is_wrong() {
        for (text, part) in [
            ("", "allow, ask or deny"),
            ("permit send", "'permit'"),
            ("allow", "read, draft"),
            ("allow send to", "after 'to'"),
            ("allow send for x", "'for'"),
            ("allow send in other@example.com", "no account"),
            ("allow change to ann@example.com", "only for 'send'"),
            ("deny read to ann@example.com", "only for 'send'"),
            ("deny send with ann@example.com", "only for 'read'"),
            ("allow read with ann@example.com", "'deny read'"),
            ("ask delete subject x", "'deny read'"),
            ("deny read subject \"x", "second quotation mark"),
            ("deny read subject \"\"", "a part of the subject"),
        ] {
            let error = parse(text, &[]).unwrap_err();
            assert!(error.contains(part), "{text}: {error}");
        }
    }
}
