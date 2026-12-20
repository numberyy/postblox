//! The `rules` table: what agents may do without a person.

use sqlx::SqlitePool;
use uuid::Uuid;

use crate::db::DbError;
use crate::models::{AccountId, Action, Effect, Rule};

/// A rule to add.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NewRule {
    /// Agent name, or `None` for every agent.
    #[serde(default)]
    pub agent: Option<String>,
    /// Account, or `None` for every account.
    #[serde(default)]
    pub account_id: Option<AccountId>,
    /// What the agent asks for.
    pub action: Action,
    /// What happens then.
    pub effect: Effect,
    /// Address patterns with commas between them, for [`Action::Send`].
    #[serde(default)]
    pub recipients: Option<String>,
}

impl NewRule {
    /// Refuse a rule that can never do what it says.
    ///
    /// # Errors
    ///
    /// Returns a message for the person.
    pub fn check(&self) -> Result<(), &'static str> {
        if matches!(self.action, Action::Read | Action::Draft) && self.effect == Effect::Ask {
            return Err("reading and drafting can be allowed or denied, not asked for");
        }
        let is_pattern = |text: &str| text.contains(['@', '*']);
        match &self.recipients {
            Some(_) if self.action != Action::Send => {
                Err("only a rule for 'send' can have recipients")
            }
            Some(patterns) if !patterns.split(',').all(is_pattern) => {
                Err("write an address, or a pattern such as *@example.com")
            }
            _ => Ok(()),
        }
    }
}

macro_rules! cols {
    () => {
        "id, agent, account_id, action, effect, recipients, created_at"
    };
}

/// Add a rule.
///
/// # Errors
///
/// Returns [`DbError::Sqlx`] if the insert fails.
pub async fn create(pool: &SqlitePool, new: &NewRule) -> Result<Rule, DbError> {
    let q = concat!(
        "INSERT INTO rules (id, agent, account_id, action, effect, recipients) \
         VALUES (?,?,?,?,?,?) RETURNING ",
        cols!()
    );
    Ok(sqlx::query_as(q)
        .bind(Uuid::new_v4())
        .bind(&new.agent)
        .bind(new.account_id)
        .bind(new.action)
        .bind(new.effect)
        .bind(&new.recipients)
        .fetch_one(pool)
        .await?)
}

/// List all rules, oldest first.
///
/// # Errors
///
/// Returns [`DbError::Sqlx`] if the query or row decode fails.
pub async fn list(pool: &SqlitePool) -> Result<Vec<Rule>, DbError> {
    let q = concat!("SELECT ", cols!(), " FROM rules ORDER BY rowid");
    Ok(sqlx::query_as(q).fetch_all(pool).await?)
}

/// Delete a rule. Returns whether it existed.
///
/// # Errors
///
/// Returns [`DbError::Sqlx`] if the delete fails.
pub async fn delete(pool: &SqlitePool, id: Uuid) -> Result<bool, DbError> {
    let result = sqlx::query("DELETE FROM rules WHERE id = ?")
        .bind(id)
        .execute(pool)
        .await?;
    Ok(result.rows_affected() > 0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::{accounts, test_account, test_pool};

    #[test]
    fn test_check_refuses_rules_without_a_meaning() {
        let check = |action, effect, recipients: Option<&str>| {
            let recipients = recipients.map(str::to_string);
            let rule = NewRule {
                agent: None,
                account_id: None,
                action,
                effect,
                recipients,
            };
            rule.check().is_ok()
        };
        assert!(check(
            Action::Send,
            Effect::Allow,
            Some("*@x,ann@example.com")
        ));
        assert!(check(Action::Read, Effect::Deny, None));
        assert!(!check(Action::Read, Effect::Ask, None));
        assert!(!check(Action::Delete, Effect::Allow, Some("*")));
        assert!(!check(Action::Send, Effect::Allow, Some(" ")));
        assert!(!check(
            Action::Send,
            Effect::Allow,
            Some("ann@example.com,")
        ));
    }

    #[tokio::test]
    async fn test_rule_is_listed_until_it_or_its_account_is_deleted() {
        let pool = test_pool().await;
        let account = test_account(&pool).await;
        let mut new = NewRule {
            agent: None,
            account_id: None,
            action: Action::Send,
            effect: Effect::Allow,
            recipients: Some("*@example.com".into()),
        };
        let general = create(&pool, &new).await.unwrap();
        new.account_id = Some(account);
        create(&pool, &new).await.unwrap();
        assert_eq!(list(&pool).await.unwrap().len(), 2);

        accounts::delete(&pool, account).await.unwrap();
        assert_eq!(list(&pool).await.unwrap(), std::slice::from_ref(&general));
        assert!(delete(&pool, general.id).await.unwrap());
        assert!(!delete(&pool, general.id).await.unwrap());
    }
}
