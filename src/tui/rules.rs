//! Rules for agents as one line of text.

use super::app::email;
use crate::db::rules::NewRule;
use crate::models::{Account, Rule};

/// How to write a rule.
pub(super) const SYNTAX: &str =
    "allow|ask|deny  read|draft|change|delete|send  [to ADDRESS] [by AGENT] [in ACCOUNT]";

/// Read a rule.
pub(super) fn parse(text: &str, accounts: &[Account]) -> Result<NewRule, String> {
    let mut words = text.split_whitespace();
    let effect = words.next().unwrap_or_default();
    let effect = effect
        .parse()
        .map_err(|_| format!("'{effect}' is not allow, ask or deny"))?;
    let action = words.next().unwrap_or_default();
    let action = action
        .parse()
        .map_err(|_| format!("'{action}' is not read, draft, change, delete or send"))?;
    let mut rule = NewRule {
        agent: None,
        account_id: None,
        action,
        effect,
        recipients: None,
    };
    while let Some(word) = words.next() {
        let value = words
            .next()
            .ok_or_else(|| format!("a value after '{word}' is missing"))?;
        match word {
            "to" => rule.recipients = Some(value.into()),
            "by" => rule.agent = Some(value.into()),
            "in" => {
                let account = accounts
                    .iter()
                    .find(|account| account.email.eq_ignore_ascii_case(value));
                let account = account.ok_or_else(|| format!("there is no account '{value}'"))?;
                rule.account_id = Some(account.id);
            }
            _ => return Err(format!("'{word}' is not to, by or in")),
        }
    }
    rule.check()?;
    Ok(rule)
}

/// Write a rule so that [`parse`] reads it.
pub(super) fn describe(rule: &Rule, accounts: &[Account]) -> String {
    let mut text = format!("{} {}", rule.effect, rule.action);
    for (word, value) in [
        ("to", rule.recipients.as_deref()),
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
        ] {
            let new = parse(text, &accounts).unwrap();
            let rule = Rule {
                id: uuid::Uuid::new_v4(),
                agent: new.agent,
                account_id: new.account_id,
                action: new.action,
                effect: new.effect,
                recipients: new.recipients,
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
            ("allow change to ann@example.com", "only a rule for 'send'"),
        ] {
            let error = parse(text, &[]).unwrap_err();
            assert!(error.contains(part), "{text}: {error}");
        }
    }
}
