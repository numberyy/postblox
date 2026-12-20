//! Decides what an agent may do without a person.

use crate::models::{AccountId, Action, Effect, Rule};

fn is_for(rule: &Rule, agent: &str) -> bool {
    let name = rule.agent.as_ref();
    name.is_none_or(|name| name.eq_ignore_ascii_case(agent))
}

/// The effect of an action on one account. For a send, every recipient is
/// checked on its own and the strictest result counts. `deny` beats `ask`,
/// and `ask` beats `allow`. Without a rule, reading and drafting are
/// allowed, and everything else needs a person. What hides only a part of the
/// mail is left to [`is_hidden`].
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
                && rule.subject.is_none()
                && is_for(rule, agent)
        })
        .collect();
    let default = match action {
        Action::Read | Action::Draft => Effect::Allow,
        Action::Change | Action::Delete | Action::Send => Effect::Ask,
    };
    let effect = |address: Option<&str>| {
        relevant
            .iter()
            .filter(|rule| match (&rule.addresses, address) {
                (None, _) => true,
                (Some(patterns), Some(address)) => matches_one(patterns, address),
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

/// The rules that hide mail from an agent.
pub(super) fn hiding(mut rules: Vec<Rule>, agent: &str) -> Vec<Rule> {
    rules.retain(|rule| {
        (rule.action, rule.effect) == (Action::Read, Effect::Deny) && is_for(rule, agent)
    });
    rules
}

/// Whether one of these rules hides mail with these people and this subject.
/// Without both, it is about the account as a whole.
pub(super) fn is_hidden(
    rules: &[Rule],
    account: AccountId,
    people: &[&str],
    subject: Option<&str>,
) -> bool {
    let has_people = |patterns: &String| people.iter().any(|one| matches_one(patterns, one));
    let has_subject = |part: &String| {
        let subject = subject.map(str::to_lowercase);
        subject.is_some_and(|subject| subject.contains(&part.trim().to_lowercase()))
    };
    rules.iter().any(|rule| {
        rule.account_id.is_none_or(|id| id == account)
            && rule.addresses.as_ref().is_none_or(has_people)
            && rule.subject.as_ref().is_none_or(has_subject)
    })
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

fn matches_one(patterns: &str, address: &str) -> bool {
    patterns.split(',').any(|pattern| matches(pattern, address))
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
            addresses: None,
            subject: None,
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
            addresses: Some(pattern.into()),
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
    fn test_is_hidden_needs_every_part_of_one_rule() {
        let (mine, other) = (AccountId::new(), AccountId::new());
        let hide = |agent: Option<&str>, with: Option<&str>, subject: Option<&str>| Rule {
            agent: agent.map(str::to_string),
            addresses: with.map(str::to_string),
            subject: subject.map(str::to_string),
            ..rule(Action::Read, Effect::Deny)
        };
        let check = |rule: &Rule, account, people: &[&str], subject: &str| {
            let rules = hiding(vec![rule.clone()], "codex");
            is_hidden(&rules, account, people, Some(subject))
        };
        let bank = hide(None, Some("*@bank.example,x@y.example"), None);
        assert!(check(&bank, mine, &["me@a.example", "IT@BANK.example"], ""));
        assert!(check(&bank, mine, &["x@y.example"], ""));
        assert!(!check(&bank, mine, &["me@a.example"], "bank.example"));
        assert!(!check(&bank, mine, &[], ""));

        let subject = hide(None, None, Some("GEHÄLTER 2026"));
        assert!(check(&subject, mine, &[], "Re: Gehälter 2026, final"));
        assert!(!check(&subject, mine, &[], "Gehälter"));

        let both = hide(Some("Codex"), Some("*@bank.example"), Some("card"));
        assert!(check(&both, mine, &["a@bank.example"], "Your card"));
        assert!(!check(&both, mine, &["a@bank.example"], "News"));
        assert!(!check(&both, mine, &["a@shop.example"], "Your card"));
        assert!(hiding(vec![both], "claude-code").is_empty());

        let account = Rule {
            account_id: Some(mine),
            ..hide(None, None, None)
        };
        assert!(is_hidden(std::slice::from_ref(&account), mine, &[], None));
        assert!(!is_hidden(&[account], other, &[], None));
        for part in [bank, subject] {
            assert!(!is_hidden(std::slice::from_ref(&part), mine, &[], None));
            let effect = decide(&[part], "codex", Action::Read, mine, &[]);
            assert_eq!(effect, Effect::Allow);
        }
        let allowed = rule(Action::Read, Effect::Allow);
        assert!(hiding(vec![allowed], "codex").is_empty());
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
