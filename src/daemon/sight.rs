//! The mail that a caller can see. What a rule hides from an agent does not
//! exist for it.

use super::{actor, policy, Daemon};
use crate::db;
use crate::ipc::{Caller, RpcError};
use crate::models::{Account, Draft, MessageSummary, Rule};

pub(super) struct Sight {
    /// Accounts that the caller can see.
    pub(super) accounts: Vec<Account>,
    /// What hides mail from the caller. Empty for the person.
    rules: Vec<Rule>,
    /// Name of the caller in the drafts that it wrote.
    actor: String,
}

impl Daemon {
    pub(super) async fn sight(&self, caller: &Caller) -> Result<Sight, RpcError> {
        let mut accounts = db::accounts::list(&self.pool).await?;
        let rules = match caller {
            Caller::Owner => Vec::new(),
            Caller::Agent(agent) => policy::hiding(db::rules::list(&self.pool).await?, agent),
        };
        accounts.retain(|account| !policy::is_hidden(&rules, account.id, &[], None));
        Ok(Sight {
            accounts,
            rules,
            actor: actor(caller),
        })
    }
}

impl Sight {
    /// The accounts that the caller sees, or the one that it names by id or
    /// address.
    pub(super) fn accounts_named(&self, name: Option<&str>) -> Result<Vec<Account>, RpcError> {
        let Some(name) = name else {
            return Ok(self.accounts.clone());
        };
        let is_named = |account: &&Account| {
            account.email.eq_ignore_ascii_case(name) || account.id.to_string() == name
        };
        let named: Vec<Account> = self.accounts.iter().filter(is_named).cloned().collect();
        if named.is_empty() {
            return Err(RpcError::not_found(format!("there is no account '{name}'")));
        }
        Ok(named)
    }

    pub(super) fn sees(&self, message: &MessageSummary) -> bool {
        let people: Vec<&str> = [&message.to_addrs, &message.cc_addrs, &message.bcc_addrs]
            .into_iter()
            .flat_map(|list| list.as_slice())
            .chain(&message.reply_to)
            .chain([&message.from_addr])
            .map(String::as_str)
            .collect();
        let subject = message.subject.as_deref().unwrap_or_default();
        !policy::is_hidden(&self.rules, message.account_id, &people, Some(subject))
    }

    /// An agent always sees what it wrote itself.
    pub(super) fn sees_draft(&self, draft: &Draft) -> bool {
        if draft.created_by == self.actor {
            return !policy::is_hidden(&self.rules, draft.account_id, &[], None);
        }
        let people: Vec<&str> = draft.recipients().map(String::as_str).collect();
        let subject = draft.subject.as_deref().unwrap_or_default();
        !policy::is_hidden(&self.rules, draft.account_id, &people, Some(subject))
    }

    /// Whether something is hidden from the caller.
    pub(super) fn is_limited(&self) -> bool {
        !self.rules.is_empty()
    }

    /// Whether mail is hidden inside the accounts that the caller sees.
    pub(super) fn has_gaps(&self) -> bool {
        let is_for_a_part = |rule: &Rule| rule.addresses.is_some() || rule.subject.is_some();
        self.rules.iter().any(is_for_a_part)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::{test_account, test_pool};
    use crate::ipc::ErrorCode;

    async fn sight(accounts: usize) -> Sight {
        let pool = test_pool().await;
        for _ in 0..accounts {
            test_account(&pool).await;
        }
        Sight {
            accounts: db::accounts::list(&pool).await.unwrap(),
            rules: Vec::new(),
            actor: "agent".into(),
        }
    }

    #[tokio::test]
    async fn test_accounts_named_without_a_name_gives_all() {
        for count in [0, 1, 3] {
            let sight = sight(count).await;
            assert_eq!(sight.accounts_named(None).unwrap(), sight.accounts);
        }
    }

    #[tokio::test]
    async fn test_accounts_named_by_address_or_id_gives_that_one() {
        let sight = sight(3).await;
        let wanted = &sight.accounts[1];
        let names = [
            wanted.email.clone(),
            wanted.email.to_uppercase(),
            wanted.id.to_string(),
        ];
        for name in names {
            assert_eq!(
                sight.accounts_named(Some(&name)).unwrap(),
                std::slice::from_ref(wanted)
            );
        }
    }

    #[tokio::test]
    async fn test_accounts_named_unknown_name_is_not_found() {
        for count in [0, 2] {
            let sight = sight(count).await;
            for name in ["", "nobody@example.com", "ünbekannt"] {
                let error = sight.accounts_named(Some(name)).unwrap_err();
                assert_eq!(error.code, ErrorCode::NotFound);
                assert_eq!(error.message, format!("there is no account '{name}'"));
            }
        }
    }
}
