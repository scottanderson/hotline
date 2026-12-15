use std::borrow::Cow;
use std::collections::HashMap;
use std::sync::RwLock;

use async_trait::async_trait;

use crate::account::{Account, AccountProvider};
use crate::sync::{read, write};

/// An [`AccountProvider`] that keeps accounts in memory only; nothing
/// created at runtime survives a restart. Seeded with `admin`/`admin`
/// (full access) and a passwordless `guest` (default access).
#[derive(Debug)]
pub struct InMemoryAccountProvider {
    accounts: RwLock<HashMap<Box<str>, Account>>,
}

impl<T: Into<HashMap<Box<str>, Account>>> From<T> for InMemoryAccountProvider {
    fn from(value: T) -> Self {
        Self {
            accounts: RwLock::new(value.into()),
        }
    }
}

impl Default for InMemoryAccountProvider {
    fn default() -> Self {
        Self::from([
            ("admin".into(), Account::admin("admin")),
            ("guest".into(), Account::guest()),
        ])
    }
}

#[async_trait]
impl AccountProvider for InMemoryAccountProvider {
    async fn get(&self, login: &str) -> Option<Account> {
        read(&self.accounts).get(login).cloned()
    }

    async fn put(&self, login: Box<str>, account: Account) -> Result<(), Cow<'static, str>> {
        write(&self.accounts).insert(login, account);
        Ok(())
    }

    async fn delete(&self, login: &str) -> Result<bool, Cow<'static, str>> {
        Ok(write(&self.accounts).remove(login).is_some())
    }

    async fn list(&self) -> Vec<(Box<str>, Account)> {
        read(&self.accounts)
            .iter()
            .map(|(login, account)| (login.clone(), account.clone()))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use anyhow::Context;
    use hotline_proto::consts::Access;

    use super::*;
    use crate::account::AccessExtra;

    const USER_ALICE: &str = "alice";
    const PASS_ALICE: &str = "";
    const NAME_ALICE: &str = "Alice";

    fn alice() -> Account {
        Account {
            password: PASS_ALICE.into(),
            name: NAME_ALICE.into(),
            access: Access::BROADCAST,
            access_extra: AccessExtra::default(),
        }
    }

    #[tokio::test]
    async fn put_then_get_round_trips() -> anyhow::Result<()> {
        let provider = InMemoryAccountProvider::default();
        provider
            .put(USER_ALICE.into(), alice())
            .await
            .map_err(anyhow::Error::msg)?;
        assert_eq!(provider.get(USER_ALICE).await, Some(alice()));
        Ok(())
    }

    #[tokio::test]
    async fn get_of_unknown_login_is_none() {
        let provider = InMemoryAccountProvider::default();
        assert_eq!(provider.get("nobody").await, None);
    }

    #[tokio::test]
    async fn remove_reports_whether_it_existed() -> anyhow::Result<()> {
        let provider = InMemoryAccountProvider::default();
        provider
            .put(USER_ALICE.into(), alice())
            .await
            .map_err(anyhow::Error::msg)?;

        assert_eq!(provider.delete(USER_ALICE).await, Ok(true));
        assert_eq!(provider.delete(USER_ALICE).await, Ok(false));
        assert_eq!(provider.get(USER_ALICE).await, None);
        Ok(())
    }

    #[tokio::test]
    async fn default_seeds_an_admin_account() -> anyhow::Result<()> {
        let provider = InMemoryAccountProvider::default();
        let admin = provider
            .get("admin")
            .await
            .context("admin account exists")?;
        assert_eq!(&*admin.password, "admin");
        assert_eq!(admin.access, Access::all());
        Ok(())
    }

    #[tokio::test]
    async fn default_seeds_a_guest_account() -> anyhow::Result<()> {
        let provider = InMemoryAccountProvider::default();
        let guest = provider
            .get("guest")
            .await
            .context("guest account exists")?;
        assert_eq!(&*guest.password, "");
        assert_eq!(guest.access, Access::default());
        Ok(())
    }
}
