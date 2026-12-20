//! Decides what an agent may do without a person.

use crate::models::{AccountId, Action, Effect, Rule};

/// The effect of an action on one account. For a send, every recipient is
/// checked on its own and the strictest result counts. `deny` beats `ask`,
/// and `ask` beats `allow`. Without a rule, reading and drafting are
/// allowed, and everything else needs a person.
pub(super) fn decide(
    rules: &[Rule],
    agent: &str,
    action: Action,
    account: AccountId,
    recipients: &[String],
) -> Effect {
    let relevant: Vec<&Rule> = rules
        .iter()
        .filter(|rule| {
            rule.action == action
                && rule.account_id.is_none_or(|id| id == account)
                && rule
                    .agent
                    .as_ref()
                    .is_none_or(|name| name.eq_ignore_ascii_case(agent))
        })
        .collect();
    let default = match action {
        Action::Read | Action::Draft => Effect::Allow,
        Action::Change | Action::Delete | Action::Send => Effect::Ask,
    };
    let effect = |address: Option<&str>| {
        relevant
            .iter()
            .filter(|rule| match (&rule.recipients, address) {
                (None, _) => true,
                (Some(patterns), Some(address)) => {
                    patterns.split(',').any(|pattern| matches(pattern, address))
                }
                (Some(_), None) => false,
            })
            .map(|rule| rule.effect)
            .max_by_key(strictness)
            .unwrap_or(default)
    };
    recipients
        .iter()
        .map(|address| effect(Some(address)))
        .max_by_key(strictness)
        .unwrap_or_else(|| effect(None))
}

fn strictness(effect: &Effect) -> u8 {
    match effect {
        Effect::Allow => 0,
        Effect::Ask => 1,
        Effect::Deny => 2,
    }
}

/// The strictest of several effects.
pub(super) fn strictest(effects: impl IntoIterator<Item = Effect>) -> Effect {
    effects
        .into_iter()
        .max_by_key(strictness)
        .unwrap_or(Effect::Deny)
}

/// Compare an address with a pattern. `*` stands for any text.
fn matches(pattern: &str, address: &str) -> bool {
    let pattern = pattern.trim().to_lowercase();
    let address = address.to_lowercase();
    let mut parts = pattern.split('*');
    let first = parts.next().unwrap_or_default();
    let Some(mut rest) = address.strip_prefix(first) else {
        return false;
    };
    let mut parts = parts.peekable();
    if parts.peek().is_none() {
        return rest.is_empty();
    }
    while let Some(part) = parts.next() {
        if parts.peek().is_none() {
            return rest.ends_with(part);
        }
        match rest.find(part) {
            Some(at) => rest = &rest[at + part.len()..],
            None => return false,
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rule(action: Action, effect: Effect) -> Rule {
        Rule {
            id: uuid::Uuid::new_v4(),
            agent: None,
            account_id: None,
            action,
            effect,
            recipients: None,
            created_at: chrono::Utc::now(),
        }
    }

    fn strings(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn test_decide_without_rules_asks_for_every_change() {
        let account = AccountId::new();
        for (action, effect) in [
            (Action::Read, Effect::Allow),
            (Action::Draft, Effect::Allow),
            (Action::Change, Effect::Ask),
            (Action::Delete, Effect::Ask),
            (Action::Send, Effect::Ask),
        ] {
            assert_eq!(decide(&[], "a", action, account, &[]), effect);
        }
    }

    #[test]
    fn test_decide_uses_rules_of_the_agent_and_the_account() {
        let (mine, other) = (AccountId::new(), AccountId::new());
        let rules = [Rule {
            agent: Some("Codex".into()),
            account_id: Some(mine),
            ..rule(Action::Change, Effect::Allow)
        }];
        let change = |agent, account| decide(&rules, agent, Action::Change, account, &[]);
        assert_eq!(change("codex", mine), Effect::Allow);
        assert_eq!(change("codex", other), Effect::Ask);
        assert_eq!(change("claude-code", mine), Effect::Ask);
    }

    #[test]
    fn test_decide_strictest_rule_wins() {
        let account = AccountId::new();
        let mut rules = vec![rule(Action::Delete, Effect::Allow)];
        for effect in [Effect::Ask, Effect::Deny] {
            rules.insert(0, rule(Action::Delete, effect));
            assert_eq!(decide(&rules, "a", Action::Delete, account, &[]), effect);
        }
    }

    #[test]
    fn test_decide_send_checks_every_recipient() {
        let account = AccountId::new();
        let with = |effect, pattern: &str| Rule {
            recipients: Some(pattern.into()),
            ..rule(Action::Send, effect)
        };
        let rules = [
            with(Effect::Allow, "*@example.com"),
            with(Effect::Deny, "boss@example.com"),
        ];
        let send = |to: &[&str]| decide(&rules, "a", Action::Send, account, &strings(to));
        assert_eq!(send(&["bob@example.com"]), Effect::Allow);
        assert_eq!(send(&["bob@example.com", "x@other.com"]), Effect::Ask);
        assert_eq!(send(&["bob@example.com", "BOSS@example.com"]), Effect::Deny);
        assert_eq!(send(&[]), Effect::Ask);

        let rules = [with(Effect::Allow, "ann@example.com, *@example.org")];
        let send = |to: &[&str]| decide(&rules, "a", Action::Send, account, &strings(to));
        assert_eq!(send(&["ann@example.com", "x@example.org"]), Effect::Allow);
        assert_eq!(send(&["ann@example.com", "bob@example.com"]), Effect::Ask);
    }

    #[test]
    fn test_matches_treats_only_the_star_as_special() {
        for (pattern, address, expected) in [
            ("*@example.com", "a@example.com", true),
            ("*@Example.com", "A@EXAMPLE.COM", true),
            ("*@example.com", "a@example.com.evil.org", false),
            ("*@example.com", "a@notexample.com", false),
            ("a@example.com", "a@example.com", true),
            ("a@example.com", "ba@example.com", false),
            ("*", "anything", true),
            ("a*b*c", "a-b-b-c", true),
            ("a*b*c", "a-c", false),
            ("ab*ba", "aba", false),
            (".@example.com", "a@example.com", false),
        ] {
            assert_eq!(matches(pattern, address), expected, "{pattern} {address}");
        }
    }
}
