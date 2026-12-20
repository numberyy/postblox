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
