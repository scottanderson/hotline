//! Account administration. The admin opcodes changed over time: a server
//! at version 184 or more lists and saves accounts in bulk with
//! [`myTran_GetUserList`] (348) and [`myTran_SetUserList`] (349). An older
//! server has only [`myTran_NewUser`] (350), [`myTran_DeleteUser`] (351),
//! [`myTran_GetUser`] (352), and [`myTran_SetUser`] (353).
//!
//! [`myTran_GetUserList`]: hotline_proto::Opcode::GetUserList
//! [`myTran_SetUserList`]: hotline_proto::Opcode::SetUserList
//! [`myTran_NewUser`]: hotline_proto::Opcode::NewUser
//! [`myTran_DeleteUser`]: hotline_proto::Opcode::DeleteUser
//! [`myTran_GetUser`]: hotline_proto::Opcode::GetUser
//! [`myTran_SetUser`]: hotline_proto::Opcode::SetUser

use hotline_client::{AccountChange, UserAccount};
use hotline_proto::consts::Access;

use super::{ClientSession, Pending, failure};
use crate::line::{Line, LineKind};
use crate::tasks::Task;

/// The lowest server version that lists and saves accounts in bulk.
const BULK_ACCOUNTS_VERSION: u16 = 184;

impl ClientSession {
    /// `true` if the server lists and saves accounts in bulk.
    fn bulk_accounts(&self) -> bool {
        self.server_at_least(BULK_ACCOUNTS_VERSION)
    }

    /// List every account, or keep the accounts opened so far on an older
    /// server. Without the open user privilege, it lists none.
    pub(crate) fn list_accounts(&mut self) -> Pending<()> {
        if !self.granted().contains(Access::OPEN_USER) {
            self.accounts.get_or_insert_default();
            return Pending::ready(());
        }
        if !self.bulk_accounts() {
            if self.accounts.is_none() {
                self.accounts = Some(Vec::new());
                self.push(
                    "this server cannot list accounts, press o to open one",
                    LineKind::System,
                );
            }
            return Pending::ready(());
        }
        let client = self.client();
        let reply = async move { client?.get_user_list().await };
        let task = Task::read("Transferring list of accounts...");
        Pending::wait(task, reply).map(|session, accounts| match accounts {
            Ok(mut accounts) => {
                accounts.sort_by(|a, b| a.login.cmp(&b.login));
                session.accounts = Some(accounts);
            }
            Err(e) => {
                session.accounts = Some(Vec::new());
                session.push(failure("failed to list accounts", &e), LineKind::Error);
            }
        })
    }

    /// Read the account `login` and add it to the list.
    pub(crate) fn open_account(&self, login: &str) -> Pending<Option<UserAccount>> {
        let client = self.client();
        let login = login.to_string();
        let failed = format!("failed to open {login}");
        Pending::report(
            Task::read(format!("Opening account “{login}”")),
            failed,
            async move { client?.get_user(&login).await },
            |session: &mut Self, account| {
                session.keep_account(account.clone());
                Some(account)
            },
        )
    }

    /// Create `account`, or replace the account `old_login`.
    pub(crate) fn save_account(
        &mut self,
        old_login: Option<Box<str>>,
        account: UserAccount,
    ) -> Pending<()> {
        let bulk = self.bulk_accounts();
        if !bulk && old_login.as_ref().is_some_and(|old| *old != account.login) {
            self.push("this server cannot rename an account", LineKind::Error);
            return Pending::ready(());
        }
        let client = self.client();
        let login = account.login.clone();
        let task = Task::change(match &old_login {
            None => format!("Creating account “{login}”"),
            Some(old) => format!("Modifying account “{old}”"),
        });
        Pending::wait(task, async move {
            let client = client?;
            if bulk {
                let change = AccountChange::Save { old_login, account };
                client.set_user_list(&[change]).await
            } else if old_login.is_none() {
                client.new_user(&account).await
            } else {
                client.set_user(&account).await
            }
            .map_err(|e| Line::error(failure(format_args!("failed to save {login}"), &e)))?;
            Ok(login)
        })
        .report_then(move |session, login| {
            if bulk {
                session.list_accounts()
            } else {
                session.open_account(&login).map(|_, _| ())
            }
        })
    }

    /// Delete the account `login`.
    pub(crate) fn delete_account(&self, login: &str) -> Pending<()> {
        let bulk = self.bulk_accounts();
        let client = self.client();
        let login = login.to_string();
        let failed = format!("failed to delete {login}");
        Pending::report(
            Task::change(format!("Deleting account “{login}”")),
            failed,
            async move {
                let client = client?;
                let deleted = if bulk {
                    let change = AccountChange::Delete(login.as_str().into());
                    client.set_user_list(&[change]).await
                } else {
                    client.delete_user(&login).await
                };
                deleted.map(|()| login)
            },
            |session: &mut Self, login| {
                if let Some(accounts) = &mut session.accounts {
                    accounts.retain(|a| *a.login != *login);
                }
            },
        )
    }

    /// Add `account` to the list, or replace the listed account with its login.
    fn keep_account(&mut self, account: UserAccount) {
        let accounts = self.accounts.get_or_insert_with(Vec::new);
        match accounts.iter_mut().find(|a| a.login == account.login) {
            Some(listed) => *listed = account,
            None => {
                accounts.push(account);
                accounts.sort_by(|a, b| a.login.cmp(&b.login));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use hotline_client::Password;

    use super::*;
    use crate::session::test_support;

    fn account(login: &str) -> UserAccount {
        UserAccount {
            name: login.to_uppercase().into(),
            login: login.into(),
            password: Password::Empty,
            access: Access::READ_CHAT,
        }
    }

    fn logins(session: &ClientSession) -> Vec<&str> {
        let accounts = session.accounts.as_deref().unwrap_or_default();
        accounts.iter().map(|a| &*a.login).collect()
    }

    async fn session(version: u16) -> anyhow::Result<ClientSession> {
        let addr = test_support::start_server(hotline_server::Providers::default()).await?;
        let (client, _events) = test_support::join_admin(addr, "me").await?;
        let mut session = ClientSession::new("me", 0, client.encoding());
        session.client = Some(client);
        session.server_version = Some(version);
        session.access = Access::all();
        Ok(session)
    }

    #[tokio::test]
    async fn list_accounts_lists_none_without_open_user() -> anyhow::Result<()> {
        let mut session = session(190).await?;
        session.access = Access::CREATE_USER;
        session.list_accounts().finish(&mut session).await;
        assert_eq!(session.accounts, Some(Vec::new()));
        Ok(())
    }

    #[tokio::test]
    async fn a_new_server_lists_saves_and_deletes_in_bulk() -> anyhow::Result<()> {
        let mut session = session(184).await?;
        session.list_accounts().finish(&mut session).await;
        assert_eq!(logins(&session), ["admin", "guest"]);

        session
            .save_account(None, account("bo"))
            .finish(&mut session)
            .await;
        assert_eq!(logins(&session), ["admin", "bo", "guest"]);
        session
            .save_account(Some("bo".into()), account("cy"))
            .finish(&mut session)
            .await;
        assert_eq!(logins(&session), ["admin", "cy", "guest"]);
        session.delete_account("cy").finish(&mut session).await;
        assert_eq!(logins(&session), ["admin", "guest"]);
        Ok(())
    }

    #[tokio::test]
    async fn an_old_server_opens_saves_and_deletes_one_account() -> anyhow::Result<()> {
        let mut session = session(151).await?;
        session.list_accounts().finish(&mut session).await;
        assert_eq!(logins(&session), Vec::<&str>::new());

        session
            .save_account(None, account("bo"))
            .finish(&mut session)
            .await;
        assert_eq!(logins(&session), ["bo"]);
        session
            .save_account(Some("bo".into()), account("cy"))
            .finish(&mut session)
            .await;
        assert_eq!(logins(&session), ["bo"]);
        assert!(
            session
                .open_account("admin")
                .finish(&mut session)
                .await
                .is_some()
        );
        assert_eq!(logins(&session), ["admin", "bo"]);
        session.delete_account("bo").finish(&mut session).await;
        assert_eq!(logins(&session), ["admin"]);
        Ok(())
    }
}
