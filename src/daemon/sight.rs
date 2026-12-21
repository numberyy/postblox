//! The mail that a caller can see. What a rule hides from an agent does not
//! exist for it.

use super::policy::{self, Hiding};
use super::{actor, Daemon};
use crate::db::{self, search::Outline};
use crate::ipc::{Caller, RpcError};
use crate::models::{Account, AccountId, AddressList, Draft, MessageSummary};

pub(super) struct Sight {
    /// Accounts that the caller can see.
    pub(super) accounts: Vec<Account>,
    /// What hides mail from the caller. Empty for the person.
    rules: Vec<Hiding>,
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
        let lists = [&message.to_addrs, &message.cc_addrs, &message.bcc_addrs];
        let (from, reply_to) = (&message.from_addr, message.reply_to.as_ref());
        self.sees_mail(
            message.account_id,
            lists,
            from,
            reply_to,
            message.subject.as_deref(),
        )
    }

    pub(super) fn sees_outline(&self, outline: &Outline) -> bool {
        let lists = [&outline.to_addrs, &outline.cc_addrs, &outline.bcc_addrs];
        let (from, reply_to) = (&outline.from_addr, outline.reply_to.as_ref());
        self.sees_mail(
            outline.account_id,
            lists,
            from,
            reply_to,
            outline.subject.as_deref(),
        )
    }

    fn sees_mail(
        &self,
        account: AccountId,
        lists: [&AddressList; 3],
        from: &String,
        reply_to: Option<&String>,
        subject: Option<&str>,
    ) -> bool {
        let people: Vec<&str> = lists
            .into_iter()
            .flat_map(|list| list.as_slice())
            .chain(reply_to)
            .chain([from])
            .map(String::as_str)
            .collect();
        let subject = subject.unwrap_or_default();
        !policy::is_hidden(&self.rules, account, &people, Some(subject))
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
        let is_for_a_part = |rule: &Hiding| rule.addresses.is_some() || rule.subject.is_some();
        self.rules.iter().any(is_for_a_part)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::messages::NewMessage;
    use crate::db::{test_account, test_pool};
    use crate::ipc::ErrorCode;
    use crate::models::Rule;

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

    fn hiding(
        account: Option<AccountId>,
        addresses: Option<&str>,
        subject: Option<&str>,
    ) -> Hiding {
        let rule = Rule {
            id: uuid::Uuid::new_v4(),
            agent: None,
            account_id: account,
            action: crate::models::Action::Read,
            effect: crate::models::Effect::Deny,
            addresses: addresses.map(Into::into),
            subject: subject.map(Into::into),
            created_at: chrono::Utc::now(),
        };
        policy::hiding(vec![rule], "agent").remove(0)
    }

    #[tokio::test]
    async fn test_sees_outline_agrees_with_sees() {
        use crate::db::folders::test_folder;
        use crate::db::messages::{self, test_message};
        use crate::db::search::{outlines, Query};
        use crate::models::FolderRole;

        let pool = test_pool().await;
        let (mine, theirs) = (test_account(&pool).await, test_account(&pool).await);
        let inbox = test_folder(&pool, mine, "INBOX", FolderRole::Inbox).await;
        let other = test_folder(&pool, theirs, "INBOX", FolderRole::Inbox).await;
        let changes: [fn(&mut NewMessage); 7] = [
            |_| {},
            |m| m.from_addr = "Boss@Example.com".into(),
            |m| m.to_addrs = AddressList::from(["x@example.com", "boss@example.com"]),
            |m| m.cc_addrs = AddressList::from(["boss@example.com"]),
            |m| m.bcc_addrs = AddressList::from(["boss@example.com"]),
            |m| m.reply_to = Some("boss@example.com".into()),
            |m| m.subject = Some("Die GEHÄLTER".into()),
        ];
        for (uid, change) in (1..).zip(changes) {
            let mut message = test_message(mine, inbox, uid);
            change(&mut message);
            messages::create(&pool, &message).await.unwrap();
        }
        let mut message = test_message(theirs, other, 1);
        message.subject = None;
        messages::create(&pool, &message).await.unwrap();
        let outlines = outlines(&pool, &Query::default(), 100).await.unwrap();
        let ids: Vec<_> = outlines.iter().map(|outline| outline.id).collect();
        let summaries = messages::summaries(&pool, &ids).await.unwrap();
        assert_eq!(outlines.len(), 8);

        let rules = [
            vec![],
            vec![hiding(None, Some("boss@example.com"), None)],
            vec![hiding(None, Some(" nobody@x.org , *@EXAMPLE.com"), None)],
            vec![hiding(None, None, Some(" gehälter "))],
            vec![hiding(None, Some("boss@*"), Some("gehälter"))],
            vec![hiding(Some(theirs), None, None)],
            vec![hiding(Some(mine), Some("boss@example.com"), None)],
        ];
        let mut hidden_counts = Vec::new();
        for rules in rules {
            let sight = Sight {
                accounts: Vec::new(),
                rules,
                actor: "agent".into(),
            };
            let mut hidden = 0;
            for outline in &outlines {
                let summary = summaries.iter().find(|one| one.id == outline.id).unwrap();
                assert_eq!(sight.sees_outline(outline), sight.sees(summary));
                hidden += usize::from(!sight.sees(summary));
            }
            hidden_counts.push(hidden);
        }
        assert_eq!(hidden_counts, [0, 5, 8, 1, 0, 1, 5]);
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
