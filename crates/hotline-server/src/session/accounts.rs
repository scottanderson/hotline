//! Account CRUD and the bulk user-list admin opcodes.

use hotline_proto::FieldId;
use hotline_proto::consts::Access;
use hotline_proto::{
    Field, Fields, IncomingRequest, Opcode, Outgoing, Received, Transaction, TryEncode,
};

use super::connection::{Reply, Session};
use crate::account::{AccessExtra, Account};
use crate::activity::{AccountAction, Activity};
use crate::policy::TakenLogin;
use crate::state::{AccessUpdate, NotReplaced, ReplacedAccount, SharedState};

impl Session {
    /// [`myTran_NewUser`] (350)
    ///
    /// [`myTran_NewUser`]: hotline_proto::Opcode::NewUser
    pub(super) async fn on_new_user(
        &self,
        tx: &Transaction<IncomingRequest>,
        state: &SharedState,
    ) -> Reply {
        if !self.access.contains(Access::CREATE_USER) {
            let reason = "You are not allowed to create new accounts.";
            Err(reason)?;
        }
        let limits = state.policy().text_limits();
        let login = tx.login().unwrap_or_default();
        let login: Box<str> = self.cut_text(limits.login, &login).to_lowercase().into();
        let password = tx.password().unwrap_or_default();
        let password = self.cut_string(limits.password, password).into_boxed_str();
        let name = tx.name().unwrap_or_default();
        let name = self.cut_string(limits.account_name, name).into_boxed_str();
        let access = tx.access().unwrap_or_else(Access::empty);
        if !self
            .access
            .contains(access.difference(Access::NO_AGREEMENT))
        {
            Err("Cannot create account with more access than yourself.")?;
        }
        let account = Account {
            password,
            name,
            access,
            access_extra: AccessExtra::default(),
        };
        state.create_account(login.clone(), account).await?;
        self.record_account_change(AccountAction::Create, login, state)
            .await;
        Ok(vec![Outgoing::from(tx.reply(vec![]))])
    }

    /// [`myTran_DeleteUser`] (351)
    ///
    /// [`myTran_DeleteUser`]: hotline_proto::Opcode::DeleteUser
    pub(super) async fn on_delete_user(
        &self,
        tx: &Transaction<IncomingRequest>,
        state: &SharedState,
    ) -> Reply {
        if !self.access.contains(Access::DELETE_USER) {
            let reason = "You are not allowed to delete accounts.";
            Err(reason)?;
        }
        let login = tx.login().unwrap_or_default();
        let login: Box<str> = login.to_lowercase().into();
        state.delete_account(&login).await?;
        Self::disconnect_account_sessions(&login, state).await;
        self.record_account_change(AccountAction::Delete, login, state)
            .await;
        Ok(vec![Outgoing::from(tx.reply(vec![]))])
    }

    /// Report an account change to the activity log.
    async fn record_account_change(
        &self,
        action: AccountAction,
        account: Box<str>,
        state: &SharedState,
    ) {
        self.record_activity(Activity::AccountChange { action, account }, state)
            .await;
    }

    /// Disconnect every session currently logged in under `login`, with
    /// the message text for a deleted account.
    pub(super) async fn disconnect_account_sessions(login: &str, state: &SharedState) {
        for target in state.user_ids_for_login(login).await {
            state
                .kick(
                    target,
                    "You are logged in with an account which was deleted.",
                )
                .await;
        }
    }

    /// [`myTran_GetUser`] (352)
    ///
    /// [`myTran_GetUser`]: hotline_proto::Opcode::GetUser
    pub(super) async fn on_get_user(
        &self,
        tx: &Transaction<IncomingRequest>,
        state: &SharedState,
    ) -> Reply {
        if !self.access.contains(Access::OPEN_USER) {
            let reason = "You are not allowed to get account information.";
            Err(reason)?;
        }
        let sent = tx.string(FieldId::UserLogin).unwrap_or_default();
        let login = sent.to_lowercase();
        let account = state
            .account(&login)
            .await
            .ok_or_else(|| format!("No account with login “{sent}”."))?;
        Ok(vec![Outgoing::from(tx.reply(vec![
            Field::string(FieldId::UserName, account.name.into_string()),
            Field::obfuscated_string(FieldId::UserLogin, login),
            Self::redacted_password_field(&account.password),
            Field::u64(FieldId::UserAccess, account.access.bits()),
        ]))])
    }

    /// [`myTran_SetUser`] (353)
    ///
    /// [`myTran_SetUser`]: hotline_proto::Opcode::SetUser
    pub(super) async fn on_set_user(
        &self,
        tx: &Transaction<IncomingRequest>,
        state: &SharedState,
    ) -> Reply {
        if !self.access.contains(Access::MODIFY_USER) {
            let reason = "You are not allowed to modify account information.";
            Err(reason)?;
        }
        let policy = state.policy();
        let limits = policy.text_limits();
        let login = tx.login().unwrap_or_default();
        let login: Box<str> = self.cut_text(limits.login, &login).to_lowercase().into();
        let password = Self::new_password(tx.field(FieldId::UserPassword))
            .map(|password| self.cut_string(limits.password, password).into_boxed_str());
        let name = tx
            .name()
            .map(|name| self.cut_string(limits.account_name, name));
        let edit = |mut existing: Account| {
            if password.is_none() {
                existing.password = self
                    .cut_text(limits.kept_password, &existing.password)
                    .into();
            }
            policy.edit_account(existing, password, name, tx.access())
        };
        let account = match state.replace_account(&login, login.clone(), edit).await {
            Ok(ReplacedAccount { account, .. }) => account,
            Err(NotReplaced { reason, .. }) => Err(reason)?,
        };
        state
            .send_access_update(AccessUpdate {
                login: login.clone(),
                renamed_to: None,
                access: account.access,
                name: (!account.name.is_empty()).then_some(account.name),
            })
            .await;
        self.record_account_change(AccountAction::Modify, login, state)
            .await;
        Ok(vec![Outgoing::from(tx.reply(vec![]))])
    }

    /// The new password in a [`myField_UserPassword`] (106) field, or `None`
    /// for the single byte 0, which keeps the old one. No field clears it.
    ///
    /// [`myField_UserPassword`]: hotline_proto::FieldId::UserPassword
    fn new_password(field: Option<&Field<Received>>) -> Option<String> {
        match field {
            Some(f) if f.as_bytes() == [0u8] => None,
            Some(f) => Some(f.as_deobfuscated_string()),
            None => Some(String::new()),
        }
    }

    /// The password field as sent back for [`myTran_GetUser`] (352)
    /// and each record of [`myTran_GetUserList`] (348): empty if unset,
    /// a single `x` otherwise, so the real password is never echoed.
    ///
    /// [`myTran_GetUser`]: hotline_proto::Opcode::GetUser
    /// [`myTran_GetUserList`]: hotline_proto::Opcode::GetUserList
    pub(super) fn redacted_password_field(password: &str) -> Field {
        Field::string(
            FieldId::UserPassword,
            if password.is_empty() { "" } else { "x" },
        )
    }

    /// [`myTran_GetUserList`] (348): every account at once, for the
    /// bulk account editor. Each account is one [`myField_Data`] (101) field
    /// wrapping its own nested field list of [`myField_UserName`] (102),
    /// [`myField_UserLogin`] (105), [`myField_UserPassword`] (106), and
    /// [`myField_UserAccess`] (110), the same `count`-prefixed shape a
    /// transaction body uses.
    ///
    /// [`myTran_GetUserList`]: hotline_proto::Opcode::GetUserList
    /// [`myField_Data`]: hotline_proto::FieldId::Data
    /// [`myField_UserName`]: hotline_proto::FieldId::UserName
    /// [`myField_UserLogin`]: hotline_proto::FieldId::UserLogin
    /// [`myField_UserPassword`]: hotline_proto::FieldId::UserPassword
    /// [`myField_UserAccess`]: hotline_proto::FieldId::UserAccess
    pub(super) async fn on_get_user_list(
        &self,
        tx: &Transaction<IncomingRequest>,
        state: &SharedState,
    ) -> Reply {
        if !self.access.contains(Access::OPEN_USER) {
            let reason = "You are not allowed to administer accounts.";
            Err(reason)?;
        }
        let encoding = self.encoding();
        let fields = state
            .list_accounts()
            .await
            .into_iter()
            .filter_map(|(login, account)| {
                Fields(&[
                    Field::string(FieldId::UserName, account.name.into_string()),
                    Field::obfuscated_string(FieldId::UserLogin, login.into_string()),
                    Self::redacted_password_field(&account.password),
                    Field::u64(FieldId::UserAccess, account.access.bits()),
                ])
                .try_encode(encoding)
                .ok()
            })
            .map(|record| Field::bytes(FieldId::Data, record))
            .collect();
        Ok(vec![Outgoing::from(tx.reply(fields))])
    }

    /// [`myTran_SetUserList`] (349): save a bulk-edited account list.
    /// Each [`myField_Data`] (101) field is one nested account record in the same
    /// shape [`myTran_GetUserList`] (348) sent; see
    /// [`Session::apply_user_list_record`] for the per-record rules.
    ///
    /// [`myTran_SetUserList`]: hotline_proto::Opcode::SetUserList
    /// [`myField_Data`]: hotline_proto::FieldId::Data
    /// [`myTran_GetUserList`]: hotline_proto::Opcode::GetUserList
    pub(super) async fn on_set_user_list(
        &self,
        tx: &Transaction<IncomingRequest>,
        state: &SharedState,
    ) -> Reply {
        self.save_user_list(tx, state).await?;
        Ok(vec![Outgoing::from(tx.reply(vec![]))])
    }

    /// Save each record of `tx`. A record that does not save does not stop
    /// the next records. A missing privilege stops the request.
    async fn save_user_list(
        &self,
        tx: &Transaction<IncomingRequest>,
        state: &SharedState,
    ) -> Result<(), &'static str> {
        let account_access = Access::CREATE_USER | Access::MODIFY_USER | Access::DELETE_USER;
        if !self.access.intersects(account_access) {
            Err("You are not allowed to modify account information.")?;
        }
        let mut fields = tx.fields(FieldId::Data).peekable();
        // A list with no records does not save.
        let mut saved = fields.peek().is_some();
        for field in fields {
            saved &= self.save_user_list_field(field, state).await?;
        }
        saved.then_some(()).ok_or("Error saving list of accounts.")
    }

    /// Save the record in `field`. `Ok(false)` is a record that does not
    /// save, and `Err` is a missing privilege.
    async fn save_user_list_field(
        &self,
        field: &Field<Received>,
        state: &SharedState,
    ) -> Result<bool, &'static str> {
        match field.as_field_list() {
            Ok(record) => self.apply_user_list_record(&record, state).await,
            Err(_) => Ok(false),
        }
    }

    /// Apply one [`myTran_SetUserList`] (349) record: [`myField_Data`] (101), if
    /// present, is the account's login before this edit (deobfuscated,
    /// scrambled the same way as [`myField_UserLogin`] (105)), absent for a
    /// brand new record.
    /// An empty name and login means delete; otherwise this is a rename
    /// (login changed), a plain modify, or a create, depending on whether
    /// the old login was given and whether the new login already exists.
    ///
    /// `Ok(true)` if applied, `Ok(false)` for a soft failure, such as a
    /// storage error or a rename onto a taken login, that shouldn't stop the
    /// rest of the list from applying, `Err` for a hard (permission) failure
    /// that aborts the whole request.
    ///
    /// [`myTran_SetUserList`]: hotline_proto::Opcode::SetUserList
    /// [`myField_Data`]: hotline_proto::FieldId::Data
    /// [`myField_UserLogin`]: hotline_proto::FieldId::UserLogin
    pub(super) async fn apply_user_list_record(
        &self,
        record: &[Field<Received>],
        state: &SharedState,
    ) -> Result<bool, &'static str> {
        let record = Fields(record);
        let limits = state.policy().text_limits();
        let old_login = record
            .field(FieldId::Data)
            .map(Field::as_deobfuscated_string)
            .filter(|s| !s.is_empty())
            .map(|s| self.cut_text(limits.old_login, &s).to_lowercase())
            .map(String::into_boxed_str);
        let name = record.string(FieldId::UserName).unwrap_or_default();
        let name = self.cut_string(limits.account_name, name).into_boxed_str();
        let login = record
            .field(FieldId::UserLogin)
            .map(Field::as_deobfuscated_string)
            .unwrap_or_default();
        let login: Box<str> = self.cut_text(limits.login, &login).to_lowercase().into();

        if name.is_empty() && login.is_empty() {
            let Some(old_login) = old_login else {
                return Ok(false);
            };
            if !self.access.contains(Access::DELETE_USER) {
                Err("You are not allowed to delete accounts.")?;
            }
            return match state.delete_account(&old_login).await {
                Ok(()) => {
                    Self::disconnect_account_sessions(&old_login, state).await;
                    self.record_account_change(AccountAction::Delete, old_login, state)
                        .await;
                    Ok(true)
                }
                Err(_) => Ok(false),
            };
        }

        let password = Self::new_password(record.field(FieldId::UserPassword))
            .map(|password| self.cut_string(limits.password, password).into_boxed_str());
        let access = record
            .field(FieldId::UserAccess)
            .and_then(Field::as_u64)
            .map(Access::from_bits_retain)
            .unwrap_or_else(Access::empty);

        if let Some(old_login) = old_login {
            // Modify (and rename, if the login changed).
            if !self.access.contains(Access::MODIFY_USER) {
                Err("You are not allowed to modify account information.")?;
            }
            let renamed = old_login != login;
            if renamed
                && state.policy().taken_login() == TakenLogin::Refuse
                && state.account(&login).await.is_some()
            {
                self.notify_login_taken(
                    format!(
                        "Cannot rename account “{old_login}” to “{login}” because there is already an account with that login."
                    ),
                    state,
                )
                .await;
                return Ok(false);
            }
            let edit = |existing: Account| Account {
                password: password.unwrap_or_else(|| {
                    self.cut_text(limits.kept_password, &existing.password)
                        .into()
                }),
                name: name.clone(),
                access,
                access_extra: existing.access_extra,
            };
            return match state.replace_account(&old_login, login.clone(), edit).await {
                Ok(ReplacedAccount {
                    over_taken_login, ..
                }) => {
                    state
                        .send_access_update(AccessUpdate {
                            login: old_login.clone(),
                            renamed_to: renamed.then(|| login.clone()),
                            access,
                            name: (!name.is_empty()).then_some(name),
                        })
                        .await;
                    if renamed && !over_taken_login {
                        let action = AccountAction::Rename { from: old_login };
                        self.record_account_change(action, login.clone(), state)
                            .await;
                    }
                    self.record_account_change(AccountAction::Modify, login, state)
                        .await;
                    Ok(!over_taken_login)
                }
                Err(NotReplaced { moved, .. }) => {
                    if moved {
                        let action = AccountAction::Rename { from: old_login };
                        self.record_account_change(action, login, state).await;
                    }
                    Ok(false)
                }
            };
        }

        // A new record whose login is empty or taken gets a notice and is skipped.
        if login.is_empty() || state.account(&login).await.is_some() {
            self.notify_login_taken(
                format!(
                    "Cannot create account “{login}” because there is already an account with that login."
                ),
                state,
            )
            .await;
            return Ok(true);
        }

        if !self.access.contains(Access::CREATE_USER) {
            Err("You are not allowed to create new accounts.")?;
        }
        if !self
            .access
            .contains(access.difference(Access::NO_AGREEMENT))
        {
            Err("Cannot create account with more access than yourself.")?;
        }
        let Some(password) = password else {
            return Ok(false);
        };
        let account = Account {
            password,
            name,
            access,
            access_extra: AccessExtra::default(),
        };
        match state.create_account(login.clone(), account).await {
            Ok(()) => {
                self.record_account_change(AccountAction::Create, login, state)
                    .await;
                Ok(true)
            }
            Err(_) => Ok(false),
        }
    }

    /// Send `text`, which names a taken login, to this session as a
    /// [`myTran_ServerMsg`] (104) notice.
    ///
    /// [`myTran_ServerMsg`]: hotline_proto::Opcode::ServerMsg
    async fn notify_login_taken(&self, text: String, state: &SharedState) {
        let fields = vec![
            Field::string(FieldId::Data, text),
            Field::u16(FieldId::ChatOptions, 1),
        ];
        state
            .send_to(
                self.user_id,
                Transaction::request(Opcode::ServerMsg, fields),
            )
            .await;
    }
}

#[cfg(test)]
mod tests {
    use std::borrow::Cow;
    use std::net::SocketAddr;
    use std::sync::Arc;
    use std::time::Instant;

    use anyhow::Context;
    use hotline_proto::text_encoding;

    use super::*;
    use crate::account::AccountProvider;
    use crate::policy::{OpenlinePolicy, ServerPolicy, TextLimits};
    use crate::session::test_support::*;
    use crate::state::{Inbox, RecipientMessage, UserEntry};

    #[tokio::test]
    async fn new_user_then_get_user_round_trips() -> anyhow::Result<()> {
        let encoding = text_encoding::DEFAULT;
        let session = test_session("Admin", Access::all());
        let state = Arc::<SharedState>::default();

        let create = request(
            Opcode::NewUser,
            1,
            vec![
                Field::obfuscated_string(FieldId::UserLogin, "bob"),
                Field::obfuscated_string(FieldId::UserPassword, "secret"),
                Field::string(FieldId::UserName, "Bob"),
                Field::u64(FieldId::UserAccess, Access::SEND_CHAT.bits()),
            ],
        );
        let replies = session.on_new_user(&create, &state).await;
        let replies = replies.map_err(anyhow::Error::msg)?;
        assert!(!replies[0].is_error());

        let read = request(
            Opcode::GetUser,
            2,
            vec![Field::string(FieldId::UserLogin, "bob")],
        );
        let replies = session.on_get_user(&read, &state).await;
        let replies = replies.map_err(anyhow::Error::msg)?;
        assert!(!replies[0].is_error());
        assert_eq!(
            replies[0]
                .received(encoding)
                .string(FieldId::UserName)
                .context("no UserName field")?,
            "Bob"
        );
        assert_eq!(
            replies[0]
                .received(encoding)
                .field(FieldId::UserAccess)
                .and_then(Field::as_u64),
            Some(Access::SEND_CHAT.bits())
        );
        Ok(())
    }

    #[tokio::test]
    async fn new_user_cuts_each_field_to_fit() -> anyhow::Result<()> {
        let session = test_session("Admin", Access::all());
        let state = Arc::<SharedState>::default();

        let create = request(
            Opcode::NewUser,
            1,
            vec![
                Field::obfuscated_string(FieldId::UserLogin, "l".repeat(40)),
                Field::obfuscated_string(FieldId::UserPassword, "p".repeat(40)),
                Field::string(FieldId::UserName, "n".repeat(70)),
            ],
        );
        assert!(
            !session
                .on_new_user(&create, &state)
                .await
                .map_err(anyhow::Error::msg)?[0]
                .is_error()
        );

        let account = state
            .account(&"l".repeat(32))
            .await
            .context("the account does not exist")?;
        assert_eq!(*account.password, "p".repeat(32));
        assert_eq!(*account.name, "n".repeat(64));
        Ok(())
    }

    /// A policy that keeps each account field whole.
    struct WholeAccountFields;

    impl ServerPolicy for WholeAccountFields {
        fn text_limits(&self) -> TextLimits {
            TextLimits {
                account_name: None,
                login: None,
                password: None,
                ..OpenlinePolicy.text_limits()
            }
        }
    }

    #[tokio::test]
    async fn new_user_keeps_each_field_whole_when_the_policy_says_so() -> anyhow::Result<()> {
        let session = test_session("Admin", Access::all());
        let state = state_with_policy(WholeAccountFields);

        let create = request(
            Opcode::NewUser,
            1,
            vec![
                Field::obfuscated_string(FieldId::UserLogin, "l".repeat(40)),
                Field::obfuscated_string(FieldId::UserPassword, "p".repeat(40)),
                Field::string(FieldId::UserName, "n".repeat(70)),
            ],
        );
        assert!(
            !session
                .on_new_user(&create, &state)
                .await
                .map_err(anyhow::Error::msg)?[0]
                .is_error()
        );

        let account = state
            .account(&"l".repeat(40))
            .await
            .context("the account does not exist")?;
        assert_eq!(*account.password, "p".repeat(40));
        assert_eq!(*account.name, "n".repeat(70));
        Ok(())
    }

    #[tokio::test]
    async fn new_user_folds_the_login_to_lowercase() -> anyhow::Result<()> {
        let session = test_session("Admin", Access::all());
        let state = Arc::<SharedState>::default();

        let create = request(
            Opcode::NewUser,
            1,
            vec![
                Field::obfuscated_string(FieldId::UserLogin, "Bob"),
                Field::obfuscated_string(FieldId::UserPassword, "secret"),
                Field::string(FieldId::UserName, "Bob"),
                Field::u64(FieldId::UserAccess, Access::SEND_CHAT.bits()),
            ],
        );
        assert!(
            !session
                .on_new_user(&create, &state)
                .await
                .map_err(anyhow::Error::msg)?[0]
                .is_error()
        );

        assert!(state.account("bob").await.is_some());
        assert!(state.account("Bob").await.is_none());
        Ok(())
    }

    #[tokio::test]
    async fn new_user_refuses_a_taken_login() -> anyhow::Result<()> {
        let session = test_session("Admin", Access::all());
        let state = Arc::<SharedState>::default();
        state
            .put_account("bob", Account::guest())
            .await
            .map_err(anyhow::Error::msg)?;

        let create = request(
            Opcode::NewUser,
            1,
            vec![
                Field::obfuscated_string(FieldId::UserLogin, "bob"),
                Field::u64(FieldId::UserAccess, Access::all().bits()),
            ],
        );
        let replies = session.on_new_user(&create, &state).await;
        assert_eq!(
            replies.err().context("the call succeeded")?,
            "Cannot create account “bob” because there is already an account with that login."
        );
        assert_eq!(
            state
                .account("bob")
                .await
                .context("no account has this login")?,
            Account::guest()
        );
        Ok(())
    }

    #[tokio::test]
    async fn new_user_keeps_a_bit_that_no_flag_defines() -> anyhow::Result<()> {
        let close_chat = Access::from_bits_retain(1 << 51);
        let session = test_session("Admin", Access::all() | close_chat);
        let state = Arc::<SharedState>::default();
        let access = Access::SEND_CHAT | close_chat;

        let create = request(
            Opcode::NewUser,
            1,
            vec![
                Field::obfuscated_string(FieldId::UserLogin, "bob"),
                Field::u64(FieldId::UserAccess, access.bits()),
            ],
        );
        assert!(
            !session
                .on_new_user(&create, &state)
                .await
                .map_err(anyhow::Error::msg)?[0]
                .is_error()
        );

        assert_eq!(
            state
                .account("bob")
                .await
                .context("the account does not exist")?
                .access,
            access
        );
        Ok(())
    }

    #[tokio::test]
    async fn new_user_cannot_grant_a_bit_that_no_flag_defines_without_it() {
        let session = test_session("Admin", Access::all());
        let state = Arc::<SharedState>::default();

        let create = request(
            Opcode::NewUser,
            1,
            vec![
                Field::obfuscated_string(FieldId::UserLogin, "bob"),
                Field::u64(FieldId::UserAccess, 1 << 51),
            ],
        );
        assert!(session.on_new_user(&create, &state).await.is_err());
        assert!(state.account("bob").await.is_none());
    }

    #[tokio::test]
    async fn new_user_cannot_create_with_more_access_than_self() {
        let session = test_session("Admin", Access::CREATE_USER);
        let state = Arc::<SharedState>::default();

        let create = request(
            Opcode::NewUser,
            1,
            vec![
                Field::obfuscated_string(FieldId::UserLogin, "bob"),
                Field::u64(FieldId::UserAccess, Access::all().bits()),
            ],
        );
        assert!(session.on_new_user(&create, &state).await.is_err());
        assert!(state.account("bob").await.is_none());
    }

    #[tokio::test]
    async fn set_user_refuses_a_missing_login() {
        let session = test_session("Admin", Access::all());
        let state = Arc::<SharedState>::default();

        let modify = request(
            Opcode::SetUser,
            1,
            vec![
                Field::obfuscated_string(FieldId::UserLogin, "bob"),
                Field::string(FieldId::UserName, "Bob"),
            ],
        );
        let replies = session.on_set_user(&modify, &state).await;
        assert_eq!(replies, Err("No account with login “bob”.".into()));
        assert!(state.account("bob").await.is_none());
    }

    #[tokio::test]
    async fn delete_user_matches_the_login_regardless_of_case() -> anyhow::Result<()> {
        let session = test_session("Admin", Access::all());
        let state = Arc::<SharedState>::default();
        state
            .put_account(
                "bob",
                Account {
                    access_extra: AccessExtra::default(),
                    password: "secret".into(),
                    name: "Bob".into(),
                    access: Access::SEND_CHAT,
                },
            )
            .await
            .map_err(anyhow::Error::msg)?;

        let delete = request(
            Opcode::DeleteUser,
            1,
            vec![Field::obfuscated_string(FieldId::UserLogin, "BOB")],
        );
        assert!(
            !session
                .on_delete_user(&delete, &state)
                .await
                .map_err(anyhow::Error::msg)?[0]
                .is_error()
        );
        assert!(state.account("bob").await.is_none());
        Ok(())
    }

    #[tokio::test]
    async fn set_user_with_an_empty_login_finds_no_account() {
        let session = test_session("Admin", Access::all());
        let state = Arc::<SharedState>::default();
        let set = request(
            Opcode::SetUser,
            1,
            vec![
                Field::obfuscated_string(FieldId::UserLogin, ""),
                Field::string(FieldId::UserName, "Nobody"),
            ],
        );

        let replies = session.on_set_user(&set, &state).await;

        assert_eq!(replies, Err("No account with login “”.".into()));
        assert!(state.account("").await.is_none());
    }

    /// A policy where a missing field of an account edit keeps its value.
    struct MergeAccountEdit;

    impl crate::ServerPolicy for MergeAccountEdit {
        fn edit_account(
            &self,
            existing: Account,
            password: Option<Box<str>>,
            name: Option<String>,
            access: Option<Access>,
        ) -> Account {
            Account {
                password: password.unwrap_or(existing.password),
                name: name.map_or(existing.name, Into::into),
                access: access.unwrap_or(existing.access),
                access_extra: existing.access_extra,
            }
        }
    }

    #[tokio::test]
    async fn set_user_clears_the_name_and_the_access_that_the_request_leaves_out()
    -> anyhow::Result<()> {
        let session = test_session("Admin", Access::all());
        let state = Arc::<SharedState>::default();
        let bob = Account {
            access_extra: AccessExtra::default(),
            password: "secret".into(),
            name: "Bob".into(),
            access: Access::SEND_CHAT,
        };
        state
            .put_account("bob", bob)
            .await
            .map_err(anyhow::Error::msg)?;

        let modify = request(
            Opcode::SetUser,
            1,
            vec![
                Field::obfuscated_string(FieldId::UserLogin, "bob"),
                Field::bytes(FieldId::UserPassword, vec![0]),
            ],
        );
        session
            .on_set_user(&modify, &state)
            .await
            .map_err(anyhow::Error::msg)?;

        let account = state
            .account("bob")
            .await
            .context("the account does not exist")?;
        assert_eq!(&*account.name, "");
        assert_eq!(&*account.password, "secret");
        assert_eq!(account.access, Access::empty());
        Ok(())
    }

    #[tokio::test]
    async fn set_user_cuts_a_kept_password_at_31_bytes() -> anyhow::Result<()> {
        let session = test_session("Admin", Access::all());
        let state = Arc::<SharedState>::default();
        let bob = Account {
            access_extra: AccessExtra::default(),
            password: "p".repeat(32).into(),
            name: "Bob".into(),
            access: Access::SEND_CHAT,
        };
        state
            .put_account("bob", bob)
            .await
            .map_err(anyhow::Error::msg)?;

        let modify = request(
            Opcode::SetUser,
            1,
            vec![
                Field::obfuscated_string(FieldId::UserLogin, "bob"),
                Field::bytes(FieldId::UserPassword, vec![0]),
            ],
        );
        session
            .on_set_user(&modify, &state)
            .await
            .map_err(anyhow::Error::msg)?;

        assert_eq!(
            *state
                .account("bob")
                .await
                .context("the account does not exist")?
                .password,
            "p".repeat(31)
        );
        Ok(())
    }

    #[tokio::test]
    async fn set_user_only_overwrites_fields_present() -> anyhow::Result<()> {
        let session = test_session("Admin", Access::all());
        let state = state_with_policy(MergeAccountEdit);
        state
            .put_account(
                "bob",
                Account {
                    access_extra: AccessExtra::default(),
                    password: "secret".into(),
                    name: "Bob".into(),
                    access: Access::SEND_CHAT,
                },
            )
            .await
            .map_err(anyhow::Error::msg)?;

        // Password unchanged via the sentinel, not by omitting the field.
        let modify = request(
            Opcode::SetUser,
            1,
            vec![
                Field::obfuscated_string(FieldId::UserLogin, "bob"),
                Field::string(FieldId::UserName, "Bobby"),
                Field::bytes(FieldId::UserPassword, vec![0]),
            ],
        );
        session
            .on_set_user(&modify, &state)
            .await
            .map_err(anyhow::Error::msg)?;

        let account = state
            .account("bob")
            .await
            .context("the account does not exist")?;
        assert_eq!(&*account.name, "Bobby");
        assert_eq!(&*account.password, "secret");
        assert_eq!(account.access, Access::SEND_CHAT);
        Ok(())
    }

    #[tokio::test]
    async fn set_user_without_a_password_field_at_all_clears_it() -> anyhow::Result<()> {
        let session = test_session("Admin", Access::all());
        let state = Arc::<SharedState>::default();
        state
            .put_account(
                "bob",
                Account {
                    access_extra: AccessExtra::default(),
                    password: "secret".into(),
                    name: "Bob".into(),
                    access: Access::SEND_CHAT,
                },
            )
            .await
            .map_err(anyhow::Error::msg)?;

        // A request with no PASSWORD field at all clears the password.
        let modify = request(
            Opcode::SetUser,
            1,
            vec![
                Field::obfuscated_string(FieldId::UserLogin, "bob"),
                Field::string(FieldId::UserName, "Bobby"),
            ],
        );
        session
            .on_set_user(&modify, &state)
            .await
            .map_err(anyhow::Error::msg)?;

        let account = state
            .account("bob")
            .await
            .context("the account does not exist")?;
        assert_eq!(&*account.password, "");
        Ok(())
    }

    #[tokio::test]
    async fn get_user_of_a_missing_account_quotes_the_login_as_sent() {
        let session = test_session("Admin", Access::all());
        let state = Arc::<SharedState>::default();

        let read = request(
            Opcode::GetUser,
            1,
            vec![Field::string(FieldId::UserLogin, "Bob")],
        );
        let replies = session.on_get_user(&read, &state).await;

        assert_eq!(replies, Err("No account with login “Bob”.".into()));
    }

    #[tokio::test]
    async fn get_user_never_echoes_the_real_password() -> anyhow::Result<()> {
        let encoding = text_encoding::DEFAULT;
        let session = test_session("Admin", Access::all());
        let state = Arc::<SharedState>::default();
        state
            .put_account(
                "bob",
                Account {
                    access_extra: AccessExtra::default(),
                    password: "secret".into(),
                    name: "Bob".into(),
                    access: Access::SEND_CHAT,
                },
            )
            .await
            .map_err(anyhow::Error::msg)?;
        state
            .put_account(
                "carol",
                Account {
                    access_extra: AccessExtra::default(),
                    password: Box::default(),
                    name: "Carol".into(),
                    access: Access::SEND_CHAT,
                },
            )
            .await
            .map_err(anyhow::Error::msg)?;

        let read = |login: &str| {
            request(
                Opcode::GetUser,
                1,
                vec![Field::string(FieldId::UserLogin, login.to_owned())],
            )
        };

        let [with_password] = session
            .on_get_user(&read("bob"), &state)
            .await
            .map_err(anyhow::Error::msg)?
            .try_into()
            .map_err(|_| anyhow::anyhow!("not one reply"))?;
        assert_eq!(
            with_password
                .received(encoding)
                .field(FieldId::UserPassword)
                .context("no UserPassword field")?
                .as_bytes(),
            b"x"
        );

        let [without_password] = session
            .on_get_user(&read("carol"), &state)
            .await
            .map_err(anyhow::Error::msg)?
            .try_into()
            .map_err(|_| anyhow::anyhow!("not one reply"))?;
        assert_eq!(
            without_password
                .received(encoding)
                .field(FieldId::UserPassword)
                .context("no UserPassword field")?
                .as_bytes(),
            b""
        );
        Ok(())
    }

    #[tokio::test]
    async fn set_user_propagates_to_a_live_session_without_reconnect() -> anyhow::Result<()> {
        let admin = test_session("Admin", Access::all());
        let state = Arc::<SharedState>::default();
        state
            .put_account(
                "bob",
                Account {
                    access_extra: AccessExtra::default(),
                    password: Box::default(),
                    name: "Bob".into(),
                    access: Access::empty(),
                },
            )
            .await
            .map_err(anyhow::Error::msg)?;

        // Bob is already connected, logged in under the "bob" account.
        let mut bob = test_session("Bob", Access::empty());
        bob.login = "bob".into();
        state
            .insert_user(UserEntry {
                user_id: bob.user_id,
                login: bob.login.clone(),
                name: bob.name.clone(),
                icon: 0,
                client_version: None,
                access: bob.access,
                access_extra: bob.access_extra,
                account_name: Box::default(),
                remote_addr: SocketAddr::from(([127, 0, 0, 1], 0)),
                connected_at: Instant::now(),
                last_active: Instant::now(),
                refuses_pm: false,
                refuses_chat: false,
                automatic_response: None,
            })
            .await;
        let mut bob_rx = state.register_recipient(bob.user_id).await;

        let modify = request(
            Opcode::SetUser,
            1,
            vec![
                Field::obfuscated_string(FieldId::UserLogin, "bob"),
                Field::u64(FieldId::UserAccess, Access::BROADCAST.bits()),
            ],
        );
        admin
            .on_set_user(&modify, &state)
            .await
            .map_err(anyhow::Error::msg)?;

        // Simulate bob's session loop applying the access update.
        let received = bob_rx
            .try_recv()
            .ok()
            .and_then(RecipientMessage::into_access_update)
            .context("expected an access update")?;
        bob.apply_access_update(received, &state).await;

        assert_eq!(bob.access, Access::BROADCAST);
        let access = bob_rx
            .try_recv()
            .ok()
            .and_then(RecipientMessage::into_request)
            .context("the live update should send the new access")?;
        assert_eq!(access.opcode(), Opcode::UserAccess);
        assert_eq!(
            access
                .received(text_encoding::DEFAULT)
                .field(FieldId::UserAccess)
                .and_then(Field::as_u64),
            Some(Access::BROADCAST.bits())
        );
        let notify = bob_rx
            .try_recv()
            .ok()
            .and_then(RecipientMessage::into_request)
            .context("the live update should also send a UserChange")?;
        assert_eq!(
            notify
                .received(text_encoding::DEFAULT)
                .field(FieldId::UserID)
                .map(Field::as_u16),
            Some(bob.user_id)
        );
        Ok(())
    }

    #[tokio::test]
    async fn set_user_gives_the_account_name_then_restores_the_chosen_name() -> anyhow::Result<()> {
        let admin = test_session("Admin", Access::all());
        let state = Arc::<SharedState>::default();
        state
            .put_account(
                "bob",
                Account {
                    access_extra: AccessExtra::default(),
                    password: Box::default(),
                    name: "Bob".into(),
                    access: Access::ANY_NAME,
                },
            )
            .await
            .map_err(anyhow::Error::msg)?;

        // Bob is connected with USE_ANY_NAME and has picked a custom name.
        let mut bob = test_session("Bobby the Great", Access::ANY_NAME);
        bob.login = "bob".into();
        state
            .insert_user(UserEntry {
                user_id: bob.user_id,
                login: bob.login.clone(),
                name: bob.name.clone(),
                icon: 0,
                client_version: None,
                access: bob.access,
                access_extra: bob.access_extra,
                account_name: Box::default(),
                remote_addr: SocketAddr::from(([127, 0, 0, 1], 0)),
                connected_at: Instant::now(),
                last_active: Instant::now(),
                refuses_pm: false,
                refuses_chat: false,
                automatic_response: None,
            })
            .await;
        let mut bob_rx = state.register_recipient(bob.user_id).await;

        let revoke = request(
            Opcode::SetUser,
            1,
            vec![
                Field::obfuscated_string(FieldId::UserLogin, "bob"),
                Field::string(FieldId::UserName, "Bob"),
                Field::u64(FieldId::UserAccess, Access::empty().bits()),
            ],
        );
        admin
            .on_set_user(&revoke, &state)
            .await
            .map_err(anyhow::Error::msg)?;
        let update = next_access_update(&mut bob_rx)?;
        bob.apply_access_update(update, &state).await;
        assert_eq!(&*bob.name, "Bob");

        let regrant = request(
            Opcode::SetUser,
            1,
            vec![
                Field::obfuscated_string(FieldId::UserLogin, "bob"),
                Field::string(FieldId::UserName, "Bob"),
                Field::u64(
                    FieldId::UserAccess,
                    (Access::ANY_NAME | Access::SEND_CHAT).bits(),
                ),
            ],
        );
        admin
            .on_set_user(&regrant, &state)
            .await
            .map_err(anyhow::Error::msg)?;
        let update = next_access_update(&mut bob_rx)?;
        bob.apply_access_update(update, &state).await;
        assert_eq!(&*bob.name, "Bobby the Great");
        Ok(())
    }

    #[tokio::test]
    async fn delete_user_removes_it() -> anyhow::Result<()> {
        let session = test_session("Admin", Access::all());
        let state = Arc::<SharedState>::default();
        state
            .put_account(
                "bob",
                Account {
                    access_extra: AccessExtra::default(),
                    password: Box::default(),
                    name: "Bob".into(),
                    access: Access::empty(),
                },
            )
            .await
            .map_err(anyhow::Error::msg)?;

        let delete = request(
            Opcode::DeleteUser,
            1,
            vec![Field::obfuscated_string(FieldId::UserLogin, "bob")],
        );
        let replies = session.on_delete_user(&delete, &state).await;
        let replies = replies.map_err(anyhow::Error::msg)?;
        assert!(!replies[0].is_error());
        assert!(state.account("bob").await.is_none());
        Ok(())
    }

    #[tokio::test]
    async fn delete_user_of_a_missing_account_names_the_login() {
        let session = test_session("Admin", Access::all());
        let state = Arc::<SharedState>::default();

        let delete = request(
            Opcode::DeleteUser,
            1,
            vec![Field::obfuscated_string(FieldId::UserLogin, "bob")],
        );
        let replies = session.on_delete_user(&delete, &state).await;

        assert_eq!(replies, Err("No account with login “bob”.".into()));
    }

    #[tokio::test]
    async fn account_crud_denied_without_matching_privilege() {
        let session = test_session("Alice", Access::empty());
        let state = Arc::<SharedState>::default();
        let login_field = Field::obfuscated_string(FieldId::UserLogin, "bob");

        let create = request(Opcode::NewUser, 1, vec![login_field.clone()]);
        assert_eq!(
            session.on_new_user(&create, &state).await,
            Err("You are not allowed to create new accounts.".into())
        );

        let read = request(Opcode::GetUser, 2, vec![login_field.clone()]);
        assert_eq!(
            session.on_get_user(&read, &state).await,
            Err("You are not allowed to get account information.".into())
        );

        let modify = request(Opcode::SetUser, 3, vec![login_field.clone()]);
        assert_eq!(
            session.on_set_user(&modify, &state).await,
            Err("You are not allowed to modify account information.".into())
        );

        let delete = request(Opcode::DeleteUser, 4, vec![login_field]);
        assert_eq!(
            session.on_delete_user(&delete, &state).await,
            Err("You are not allowed to delete accounts.".into())
        );
    }

    /// One [`myTran_SetUserList`] (349) record: `old_login` is the account's
    /// login before this edit, `None` for a brand new record.
    ///
    /// [`myTran_SetUserList`]: hotline_proto::Opcode::SetUserList
    fn user_list_record(
        old_login: Option<&str>,
        name: &str,
        login: &str,
        password: Field,
        access: Access,
    ) -> anyhow::Result<Field> {
        let encoding = text_encoding::DEFAULT;
        let mut fields = Vec::new();
        if let Some(old_login) = old_login {
            fields.push(Field::obfuscated_string(FieldId::Data, old_login));
        }
        if !name.is_empty() {
            fields.push(Field::string(FieldId::UserName, name));
        }
        if !login.is_empty() {
            fields.push(Field::obfuscated_string(FieldId::UserLogin, login));
        }
        fields.push(password);
        fields.push(Field::u64(FieldId::UserAccess, access.bits()));
        let data = Fields(&fields).try_encode(encoding)?;
        Ok(Field::bytes(FieldId::Data, data))
    }

    #[tokio::test]
    async fn get_user_list_denied_without_open_user() {
        let session = test_session("Alice", Access::empty());
        let state = Arc::<SharedState>::default();
        let request = request(Opcode::GetUserList, 1, vec![]);
        assert_eq!(
            session.on_get_user_list(&request, &state).await,
            Err("You are not allowed to administer accounts.".into())
        );
    }

    #[tokio::test]
    async fn get_user_list_returns_every_account_with_a_redacted_password() -> anyhow::Result<()> {
        let encoding = text_encoding::DEFAULT;
        let session = test_session("Admin", Access::all());
        let state = Arc::<SharedState>::default();
        state
            .put_account(
                "bob",
                Account {
                    access_extra: AccessExtra::default(),
                    password: "secret".into(),
                    name: "Bob".into(),
                    access: Access::SEND_CHAT,
                },
            )
            .await
            .map_err(anyhow::Error::msg)?;

        let request = request(Opcode::GetUserList, 1, vec![]);
        let [reply] = session
            .on_get_user_list(&request, &state)
            .await
            .map_err(anyhow::Error::msg)?
            .try_into()
            .map_err(|_| anyhow::anyhow!("not one reply"))?;

        // The seeded admin/guest accounts plus the one just added.
        let reply = reply.received(encoding);
        let records: Vec<_> = reply.fields(FieldId::Data).collect();
        assert_eq!(records.len(), 3);

        let bob = records
            .iter()
            .map(|f| f.as_field_list())
            .collect::<Result<Vec<_>, _>>()?
            .into_iter()
            .find(|fields| Fields(fields).string(FieldId::UserName).as_deref() == Some("Bob"))
            .context("bob's record")?;
        let bob = Fields(&bob);
        let login = bob
            .field(FieldId::UserLogin)
            .context("no UserLogin field")?
            .as_deobfuscated_string();
        assert_eq!(login, "bob");
        let password = bob
            .field(FieldId::UserPassword)
            .context("no UserPassword field")?;
        assert_eq!(password.as_bytes(), b"x");
        Ok(())
    }

    #[tokio::test]
    async fn set_user_list_denied_without_an_account_privilege() -> anyhow::Result<()> {
        let session = test_session("Alice", Access::SEND_CHAT);
        let state = Arc::<SharedState>::default();

        let record = user_list_record(
            None,
            "Guest",
            "guest",
            Field::obfuscated_string(FieldId::UserPassword, "secret"),
            Access::empty(),
        )?;
        let request = request(Opcode::SetUserList, 1, vec![record]);
        assert_eq!(
            session.on_set_user_list(&request, &state).await,
            Err("You are not allowed to modify account information.".into())
        );
        Ok(())
    }

    /// Sends one [`myTran_SetUserList`] (349) `record` as a user with only
    /// `access`, and returns the error text.
    ///
    /// [`myTran_SetUserList`]: hotline_proto::Opcode::SetUserList
    async fn set_user_list_error(access: Access, record: Field) -> anyhow::Result<String> {
        let session = test_session("Alice", access);
        let state = Arc::<SharedState>::default();
        let request = request(Opcode::SetUserList, 1, vec![record]);
        let error = session
            .on_set_user_list(&request, &state)
            .await
            .err()
            .context("the call succeeded")?;
        Ok(error.into_owned())
    }

    #[tokio::test]
    async fn set_user_list_denies_a_delete_without_delete_user() -> anyhow::Result<()> {
        let password = Field::obfuscated_string(FieldId::UserPassword, "secret");
        let record = user_list_record(Some("guest"), "", "", password, Access::empty())?;
        assert_eq!(
            set_user_list_error(Access::CREATE_USER, record).await?,
            "You are not allowed to delete accounts."
        );
        Ok(())
    }

    #[tokio::test]
    async fn set_user_list_denies_a_modify_without_modify_user() -> anyhow::Result<()> {
        let password = Field::obfuscated_string(FieldId::UserPassword, "secret");
        let record = user_list_record(Some("guest"), "Guest", "guest", password, Access::empty())?;
        assert_eq!(
            set_user_list_error(Access::CREATE_USER, record).await?,
            "You are not allowed to modify account information."
        );
        Ok(())
    }

    #[tokio::test]
    async fn set_user_list_denies_a_create_without_create_user() -> anyhow::Result<()> {
        let password = Field::obfuscated_string(FieldId::UserPassword, "secret");
        let record = user_list_record(None, "Bob", "bob", password, Access::empty())?;
        assert_eq!(
            set_user_list_error(Access::DELETE_USER, record).await?,
            "You are not allowed to create new accounts."
        );
        Ok(())
    }

    #[tokio::test]
    async fn set_user_list_with_no_records_is_an_error() {
        let session = test_session("Admin", Access::all());
        let state = Arc::<SharedState>::default();

        let request = request(Opcode::SetUserList, 1, vec![]);
        assert!(session.on_set_user_list(&request, &state).await.is_err());
    }

    #[tokio::test]
    async fn set_user_list_creates_a_new_account() -> anyhow::Result<()> {
        let session = test_session("Admin", Access::all());
        let state = Arc::<SharedState>::default();

        let record = user_list_record(
            None,
            "Bob",
            "bob",
            Field::obfuscated_string(FieldId::UserPassword, "secret"),
            Access::SEND_CHAT,
        )?;
        let request = request(Opcode::SetUserList, 1, vec![record]);
        let replies = session.on_set_user_list(&request, &state).await;
        let replies = replies.map_err(anyhow::Error::msg)?;
        assert!(!replies[0].is_error());

        let account = state
            .account("bob")
            .await
            .context("the account does not exist")?;
        assert_eq!(&*account.name, "Bob");
        assert_eq!(&*account.password, "secret");
        assert_eq!(account.access, Access::SEND_CHAT);
        Ok(())
    }

    #[tokio::test]
    async fn set_user_list_cuts_the_old_login_at_31_bytes() -> anyhow::Result<()> {
        let session = test_session("Admin", Access::all());
        let state = Arc::<SharedState>::default();
        let old = Account {
            access_extra: AccessExtra::default(),
            password: "secret".into(),
            name: "Old".into(),
            access: Access::SEND_CHAT,
        };
        state
            .put_account("a".repeat(31), old)
            .await
            .map_err(anyhow::Error::msg)?;

        let record = user_list_record(
            Some("a".repeat(40).as_str()),
            "Bob",
            "bob",
            Field::bytes(FieldId::UserPassword, vec![0]),
            Access::SEND_CHAT,
        )?;
        let request = request(Opcode::SetUserList, 1, vec![record]);
        assert!(
            !session
                .on_set_user_list(&request, &state)
                .await
                .map_err(anyhow::Error::msg)?[0]
                .is_error()
        );

        assert!(state.account(&"a".repeat(31)).await.is_none());
        assert_eq!(
            &*state
                .account("bob")
                .await
                .context("the account does not exist")?
                .password,
            "secret"
        );
        Ok(())
    }

    #[tokio::test]
    async fn set_user_list_keeps_a_bit_that_no_flag_defines() -> anyhow::Result<()> {
        let close_chat = Access::from_bits_retain(1 << 51);
        let session = test_session("Admin", Access::all() | close_chat);
        let state = Arc::<SharedState>::default();
        let access = Access::SEND_CHAT | close_chat;

        let record = user_list_record(
            None,
            "Bob",
            "bob",
            Field::obfuscated_string(FieldId::UserPassword, "secret"),
            access,
        )?;
        let request = request(Opcode::SetUserList, 1, vec![record]);
        assert!(
            !session
                .on_set_user_list(&request, &state)
                .await
                .map_err(anyhow::Error::msg)?[0]
                .is_error()
        );

        assert_eq!(
            state
                .account("bob")
                .await
                .context("the account does not exist")?
                .access,
            access
        );
        Ok(())
    }

    #[tokio::test]
    async fn set_user_list_cannot_create_with_more_access_than_self() -> anyhow::Result<()> {
        let session = test_session("Admin", Access::SEND_CHAT);
        let state = Arc::<SharedState>::default();

        let record = user_list_record(
            None,
            "Bob",
            "bob",
            Field::obfuscated_string(FieldId::UserPassword, "secret"),
            Access::all(),
        )?;
        let request = request(Opcode::SetUserList, 1, vec![record]);
        let replies = session.on_set_user_list(&request, &state).await;
        assert!(replies.is_err());
        assert!(state.account("bob").await.is_none());
        Ok(())
    }

    #[tokio::test]
    async fn set_user_list_creating_over_an_existing_login_is_a_notice_not_an_error()
    -> anyhow::Result<()> {
        let session = test_session("Admin", Access::all());
        let state = Arc::<SharedState>::default();
        state
            .put_account(
                "bob",
                Account {
                    access_extra: AccessExtra::default(),
                    password: "original".into(),
                    name: "Bob".into(),
                    access: Access::SEND_CHAT,
                },
            )
            .await
            .map_err(anyhow::Error::msg)?;
        let mut rx = state.register_recipient(1).await;

        let record = user_list_record(
            None,
            "Bob Two",
            "bob",
            Field::obfuscated_string(FieldId::UserPassword, "new"),
            Access::SEND_CHAT,
        )?;
        let request = request(Opcode::SetUserList, 1, vec![record]);
        let replies = session.on_set_user_list(&request, &state).await;
        let replies = replies.map_err(anyhow::Error::msg)?;
        assert!(!replies[0].is_error());
        // Untouched: the collision is a notice, not an applied overwrite.
        assert_eq!(
            &*state
                .account("bob")
                .await
                .context("the account does not exist")?
                .password,
            "original"
        );
        assert!(rx.try_recv().is_ok());
        Ok(())
    }

    #[tokio::test]
    async fn set_user_list_renames_and_reuses_the_password_on_the_unchanged_sentinel()
    -> anyhow::Result<()> {
        let session = test_session("Admin", Access::all());
        let state = Arc::<SharedState>::default();
        state
            .put_account(
                "bob",
                Account {
                    access_extra: AccessExtra::default(),
                    password: "secret".into(),
                    name: "Bob".into(),
                    access: Access::SEND_CHAT,
                },
            )
            .await
            .map_err(anyhow::Error::msg)?;

        let record = user_list_record(
            Some("bob"),
            "Bobby",
            "bobby",
            Field::bytes(FieldId::UserPassword, vec![0u8]),
            Access::SEND_CHAT,
        )?;
        let request = request(Opcode::SetUserList, 1, vec![record]);
        let replies = session.on_set_user_list(&request, &state).await;
        let replies = replies.map_err(anyhow::Error::msg)?;
        assert!(!replies[0].is_error());

        assert!(state.account("bob").await.is_none());
        let renamed = state
            .account("bobby")
            .await
            .context("the account does not exist")?;
        assert_eq!(&*renamed.name, "Bobby");
        assert_eq!(&*renamed.password, "secret");
        Ok(())
    }

    #[tokio::test]
    async fn account_changes_are_recorded_after_they_succeed() -> anyhow::Result<()> {
        let session = test_session("Admin", Access::all());
        let (state, log) = state_recording_activity(Default::default());
        let login = |login: &'static str| vec![Field::obfuscated_string(FieldId::UserLogin, login)];

        let create = request(Opcode::NewUser, 1, login("bob"));
        session
            .on_new_user(&create, &state)
            .await
            .map_err(anyhow::Error::msg)?;
        let modify = request(Opcode::SetUser, 2, login("bob"));
        session
            .on_set_user(&modify, &state)
            .await
            .map_err(anyhow::Error::msg)?;
        let delete = request(Opcode::DeleteUser, 3, login("bob"));
        session
            .on_delete_user(&delete, &state)
            .await
            .map_err(anyhow::Error::msg)?;
        let missing = request(Opcode::DeleteUser, 4, login("bob"));
        assert!(session.on_delete_user(&missing, &state).await.is_err());

        let change = |action, account: &str| Activity::AccountChange {
            action,
            account: account.into(),
        };
        assert_eq!(
            log.activities(),
            [
                change(AccountAction::Create, "bob"),
                change(AccountAction::Modify, "bob"),
                change(AccountAction::Delete, "bob"),
            ]
        );
        Ok(())
    }

    #[tokio::test]
    async fn set_user_list_records_a_rename_then_a_modify() -> anyhow::Result<()> {
        let session = test_session("Admin", Access::all());
        let (state, log) = state_recording_activity(Default::default());
        state
            .put_account(
                "bob",
                Account {
                    access_extra: AccessExtra::default(),
                    password: "secret".into(),
                    name: "Bob".into(),
                    access: Access::SEND_CHAT,
                },
            )
            .await
            .map_err(anyhow::Error::msg)?;

        let record = user_list_record(
            Some("bob"),
            "Bobby",
            "bobby",
            Field::bytes(FieldId::UserPassword, vec![0u8]),
            Access::SEND_CHAT,
        )?;
        let request = request(Opcode::SetUserList, 1, vec![record]);
        session
            .on_set_user_list(&request, &state)
            .await
            .map_err(anyhow::Error::msg)?;

        let change = |action| Activity::AccountChange {
            action,
            account: "bobby".into(),
        };
        assert_eq!(
            log.activities(),
            [
                change(AccountAction::Rename { from: "bob".into() }),
                change(AccountAction::Modify),
            ]
        );
        Ok(())
    }

    /// Account storage whose `put` always fails.
    struct FailingPutAccounts(crate::account::InMemoryAccountProvider);

    #[async_trait::async_trait]
    impl AccountProvider for FailingPutAccounts {
        async fn get(&self, login: &str) -> Option<Account> {
            self.0.get(login).await
        }

        async fn put(&self, _login: Box<str>, _account: Account) -> Result<(), Cow<'static, str>> {
            Err("disk full")?
        }

        async fn delete(&self, login: &str) -> Result<bool, Cow<'static, str>> {
            self.0.delete(login).await
        }

        async fn list(&self) -> Vec<(Box<str>, Account)> {
            self.0.list().await
        }
    }

    #[tokio::test]
    async fn set_user_list_keeps_the_old_login_when_a_rename_fails_to_save() -> anyhow::Result<()> {
        let session = test_session("Admin", Access::all());
        let accounts = crate::account::InMemoryAccountProvider::default();
        let bob = Account {
            access_extra: AccessExtra::default(),
            password: "secret".into(),
            name: "Bob".into(),
            access: Access::SEND_CHAT,
        };
        accounts
            .put("bob".into(), bob)
            .await
            .map_err(anyhow::Error::msg)?;
        let state = state_with_accounts(std::sync::Arc::new(FailingPutAccounts(accounts)));

        let record = user_list_record(
            Some("bob"),
            "Bobby",
            "bobby",
            Field::bytes(FieldId::UserPassword, vec![0u8]),
            Access::SEND_CHAT,
        )?;
        let request = request(Opcode::SetUserList, 1, vec![record]);
        assert!(session.on_set_user_list(&request, &state).await.is_err());

        assert!(state.account("bob").await.is_some());
        assert!(state.account("bobby").await.is_none());
        Ok(())
    }

    /// Account storage whose `delete` always fails.
    struct FailingDeleteAccounts(crate::account::InMemoryAccountProvider);

    #[async_trait::async_trait]
    impl AccountProvider for FailingDeleteAccounts {
        async fn get(&self, login: &str) -> Option<Account> {
            self.0.get(login).await
        }

        async fn put(&self, login: Box<str>, account: Account) -> Result<(), Cow<'static, str>> {
            self.0.put(login, account).await
        }

        async fn delete(&self, _login: &str) -> Result<bool, Cow<'static, str>> {
            Err("disk full")?
        }

        async fn list(&self) -> Vec<(Box<str>, Account)> {
            self.0.list().await
        }
    }

    #[tokio::test]
    async fn set_user_list_keeps_both_logins_when_a_rename_fails_to_delete() -> anyhow::Result<()> {
        let admin = test_session("Admin", Access::all());
        let accounts = crate::account::InMemoryAccountProvider::default();
        let bob = Account {
            access_extra: AccessExtra::default(),
            password: "secret".into(),
            name: "Bob".into(),
            access: Access::SEND_CHAT,
        };
        accounts
            .put("bob".into(), bob)
            .await
            .map_err(anyhow::Error::msg)?;
        let state = state_with_accounts(std::sync::Arc::new(FailingDeleteAccounts(accounts)));
        let mut bob_rx = state.register_recipient(2).await;

        let record = user_list_record(
            Some("bob"),
            "Bobby",
            "bobby",
            Field::bytes(FieldId::UserPassword, vec![0u8]),
            Access::SEND_CHAT,
        )?;
        let request = request(Opcode::SetUserList, 1, vec![record]);
        let replies = admin.on_set_user_list(&request, &state).await;

        assert!(replies.is_err());
        assert!(state.account("bob").await.is_some());
        assert!(state.account("bobby").await.is_some());
        assert!(bob_rx.try_recv().is_err());
        Ok(())
    }

    #[tokio::test]
    async fn delete_user_that_fails_to_delete_names_the_login_and_the_error() {
        let session = test_session("Admin", Access::all());
        let accounts = crate::account::InMemoryAccountProvider::default();
        let state = state_with_accounts(std::sync::Arc::new(FailingDeleteAccounts(accounts)));

        let delete = request(
            Opcode::DeleteUser,
            1,
            vec![Field::obfuscated_string(FieldId::UserLogin, "bob")],
        );
        let replies = session.on_delete_user(&delete, &state).await;

        assert_eq!(
            replies,
            Err("Cannot delete account “bob”:\rdisk full".into())
        );
    }

    /// Account storage whose `rename` moves the account, then fails to
    /// write the edit.
    struct FailingWriteAccounts(crate::account::InMemoryAccountProvider);

    #[async_trait::async_trait]
    impl AccountProvider for FailingWriteAccounts {
        async fn get(&self, login: &str) -> Option<Account> {
            self.0.get(login).await
        }

        async fn put(&self, login: Box<str>, account: Account) -> Result<(), Cow<'static, str>> {
            self.0.put(login, account).await
        }

        async fn delete(&self, login: &str) -> Result<bool, Cow<'static, str>> {
            self.0.delete(login).await
        }

        async fn rename(
            &self,
            old_login: &str,
            login: Box<str>,
            _account: Account,
        ) -> Result<(), Cow<'static, str>> {
            let old = self.0.get(old_login).await.ok_or("no account")?;
            self.0.put(login, old).await?;
            self.0.delete(old_login).await?;
            Err("disk full")?
        }

        async fn list(&self) -> Vec<(Box<str>, Account)> {
            self.0.list().await
        }
    }

    #[tokio::test]
    async fn set_user_list_records_a_rename_whose_edit_fails_to_save() -> anyhow::Result<()> {
        let admin = test_session("Admin", Access::all());
        let accounts = crate::account::InMemoryAccountProvider::default();
        let bob = Account {
            access_extra: AccessExtra::default(),
            password: "secret".into(),
            name: "Bob".into(),
            access: Access::SEND_CHAT,
        };
        accounts
            .put("bob".into(), bob)
            .await
            .map_err(anyhow::Error::msg)?;
        let log = Arc::new(RecordingActivityLog::default());
        let state = SharedState::new(crate::Providers {
            accounts: Arc::new(FailingWriteAccounts(accounts)),
            activity: log.clone(),
            ..Default::default()
        });
        let mut bob_rx = state.register_recipient(2).await;

        let record = user_list_record(
            Some("bob"),
            "Bobby",
            "bobby",
            Field::bytes(FieldId::UserPassword, vec![0u8]),
            Access::SEND_CHAT,
        )?;
        let request = request(Opcode::SetUserList, 1, vec![record]);
        let replies = admin.on_set_user_list(&request, &state).await;

        assert!(replies.is_err());
        assert_eq!(
            state
                .account("bobby")
                .await
                .context("the account does not exist")?
                .name,
            "Bob".into()
        );
        assert_eq!(
            log.activities(),
            [Activity::AccountChange {
                action: AccountAction::Rename { from: "bob".into() },
                account: "bobby".into(),
            }]
        );
        assert!(bob_rx.try_recv().is_err());
        Ok(())
    }

    #[tokio::test]
    async fn set_user_list_logs_no_rename_of_a_login_that_is_gone() -> anyhow::Result<()> {
        let admin = test_session("Admin", Access::all());
        let accounts = crate::account::InMemoryAccountProvider::default();
        accounts
            .put("bobby".into(), Account::guest())
            .await
            .map_err(anyhow::Error::msg)?;
        let log = Arc::new(RecordingActivityLog::default());
        let state = SharedState::new(crate::Providers {
            accounts: Arc::new(accounts),
            activity: log.clone(),
            ..Default::default()
        });

        let record = user_list_record(
            Some("bob"),
            "Bobby",
            "bobby",
            Field::bytes(FieldId::UserPassword, vec![0u8]),
            Access::SEND_CHAT,
        )?;
        let request = request(Opcode::SetUserList, 1, vec![record]);
        let replies = admin.on_set_user_list(&request, &state).await;

        assert!(replies.is_err());
        assert_eq!(state.account("bobby").await, Some(Account::guest()));
        assert_eq!(log.activities(), []);
        Ok(())
    }

    #[tokio::test]
    async fn set_user_list_rename_updates_sessions_under_the_old_login() -> anyhow::Result<()> {
        let admin = test_session("Admin", Access::all());
        let state = Arc::<SharedState>::default();
        let account = Account {
            access_extra: AccessExtra::default(),
            password: "secret".into(),
            name: "Bob".into(),
            access: Access::empty(),
        };
        state
            .put_account("bob", account)
            .await
            .map_err(anyhow::Error::msg)?;
        let mut bob = test_session("Bob", Access::empty());
        bob.login = "bob".into();
        let mut bob_rx = state.register_recipient(bob.user_id).await;

        let record = user_list_record(
            Some("bob"),
            "Robert",
            "bobby",
            Field::bytes(FieldId::UserPassword, vec![0u8]),
            Access::BROADCAST,
        )?;
        let request = request(Opcode::SetUserList, 1, vec![record]);
        admin
            .on_set_user_list(&request, &state)
            .await
            .map_err(anyhow::Error::msg)?;
        let update = next_access_update(&mut bob_rx)?;
        bob.apply_access_update(update, &state).await;

        assert_eq!(bob.access, Access::BROADCAST);
        assert_eq!(&*bob.login, "bobby");
        assert_eq!(&*bob.account_name, "Robert");
        assert_eq!(state.user_ids_for_login("bobby").await, [bob.user_id]);
        Ok(())
    }

    /// `bob` and `alice` accounts, and a record that renames `bob` to `alice`.
    async fn rename_onto_alice(state: &SharedState) -> anyhow::Result<Field> {
        for (login, name, password, access_extra) in [
            ("bob", "Bob Smith", "bob's", AccessExtra::MSG_OVERRIDE),
            ("alice", "Alice Jones", "alice's", AccessExtra::CHAT_PRIVATE),
        ] {
            let account = Account {
                access_extra,
                password: password.into(),
                name: name.into(),
                access: Access::SEND_CHAT,
            };
            state
                .put_account(login, account)
                .await
                .map_err(anyhow::Error::msg)?;
        }
        user_list_record(
            Some("bob"),
            "Robert",
            "alice",
            Field::bytes(FieldId::UserPassword, vec![0u8]),
            Access::BROADCAST,
        )
    }

    /// An online session of `login` with `user_id`, and its inbox.
    async fn online(user_id: u16, login: &str, state: &SharedState) -> (Session, Inbox) {
        let mut session = test_session(login, Access::SEND_CHAT);
        session.user_id = user_id;
        session.login = login.into();
        let rx = state.register_recipient(session.user_id).await;
        (session, rx)
    }

    /// State with the [`crate::TakenLogin::Refuse`] policy, and its activity log.
    fn state_refusing_a_taken_login() -> (Arc<SharedState>, Arc<RecordingActivityLog>) {
        struct Refuse;
        impl crate::ServerPolicy for Refuse {
            fn taken_login(&self) -> crate::TakenLogin {
                crate::TakenLogin::Refuse
            }
        }
        let log = Arc::new(RecordingActivityLog::default());
        let state = SharedState::new(crate::Providers {
            policy: Arc::new(Refuse),
            activity: log.clone(),
            ..Default::default()
        });
        (state, log)
    }

    #[tokio::test]
    async fn set_user_list_rename_onto_a_taken_login_writes_over_it() -> anyhow::Result<()> {
        let admin = test_session("Admin", Access::all());
        let (state, log) = state_recording_activity(Default::default());
        let record = rename_onto_alice(&state).await?;
        let request = request(Opcode::SetUserList, 1, vec![record]);
        let (mut bob, mut bob_rx) = online(2, "bob", &state).await;

        let replies = admin.on_set_user_list(&request, &state).await;
        let update = next_access_update(&mut bob_rx)?;
        bob.apply_access_update(update, &state).await;

        assert_eq!(replies, Err("Error saving list of accounts.".into()));
        assert_eq!(
            &*state
                .account("bob")
                .await
                .context("the account does not exist")?
                .password,
            "bob's"
        );
        let alice = state
            .account("alice")
            .await
            .context("the account does not exist")?;
        assert_eq!(&*alice.password, "bob's");
        assert_eq!(&*alice.name, "Robert");
        assert_eq!(alice.access, Access::BROADCAST);
        assert_eq!(alice.access_extra, AccessExtra::MSG_OVERRIDE);
        assert_eq!(&*bob.login, "alice");
        assert_eq!(bob.access, Access::BROADCAST);
        assert_eq!(
            log.activities(),
            [Activity::AccountChange {
                action: AccountAction::Modify,
                account: "alice".into(),
            }]
        );
        Ok(())
    }

    #[tokio::test]
    async fn set_user_list_rename_onto_a_taken_login_leaves_its_sessions() -> anyhow::Result<()> {
        let admin = test_session("Admin", Access::all());
        let state = Arc::<SharedState>::default();
        let record = rename_onto_alice(&state).await?;
        let request = request(Opcode::SetUserList, 1, vec![record]);
        let (mut alice, mut alice_rx) = online(2, "alice", &state).await;

        assert!(admin.on_set_user_list(&request, &state).await.is_err());
        let update = next_access_update(&mut alice_rx)?;
        alice.apply_access_update(update, &state).await;

        assert_eq!(&*alice.login, "alice");
        assert_eq!(alice.access, Access::SEND_CHAT);
        Ok(())
    }

    #[tokio::test]
    async fn set_user_list_rename_onto_a_taken_login_applies_the_rest_of_the_list()
    -> anyhow::Result<()> {
        let admin = test_session("Admin", Access::all());
        let state = Arc::<SharedState>::default();
        let rename = rename_onto_alice(&state).await?;
        let create = user_list_record(
            None,
            "Carol",
            "carol",
            Field::obfuscated_string(FieldId::UserPassword, "carol's"),
            Access::SEND_CHAT,
        )?;
        let request = request(Opcode::SetUserList, 1, vec![rename, create]);

        let replies = admin.on_set_user_list(&request, &state).await;

        assert!(replies.is_err());
        assert_eq!(
            &*state
                .account("alice")
                .await
                .context("the account does not exist")?
                .name,
            "Robert"
        );
        assert_eq!(
            &*state
                .account("carol")
                .await
                .context("the account does not exist")?
                .password,
            "carol's"
        );
        Ok(())
    }

    #[tokio::test]
    async fn set_user_list_rename_onto_a_taken_login_changes_nothing_with_refuse()
    -> anyhow::Result<()> {
        let admin = test_session("Admin", Access::all());
        let (state, log) = state_refusing_a_taken_login();
        let record = rename_onto_alice(&state).await?;
        let request = request(Opcode::SetUserList, 1, vec![record]);
        let mut admin_rx = state.register_recipient(admin.user_id).await;
        let (_bob, mut bob_rx) = online(2, "bob", &state).await;

        let replies = admin.on_set_user_list(&request, &state).await;

        assert!(replies.is_err());
        let notice = admin_rx
            .try_recv()
            .ok()
            .and_then(RecipientMessage::into_request)
            .context("expected a ServerMsg request")?
            .received(text_encoding::DEFAULT);
        assert_eq!(notice.opcode(), Opcode::ServerMsg);
        assert_eq!(
            notice.string(FieldId::Data).context("no Data field")?,
            "Cannot rename account “bob” to “alice” because there is already an account with that login."
        );
        assert_eq!(
            &*state
                .account("bob")
                .await
                .context("the account does not exist")?
                .password,
            "bob's"
        );
        let alice = state
            .account("alice")
            .await
            .context("the account does not exist")?;
        assert_eq!(&*alice.password, "alice's");
        assert_eq!(&*alice.name, "Alice Jones");
        assert_eq!(alice.access, Access::SEND_CHAT);
        assert_eq!(alice.access_extra, AccessExtra::CHAT_PRIVATE);
        assert!(bob_rx.try_recv().is_err());
        assert!(log.activities().is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn new_user_with_an_empty_login_is_refused() -> anyhow::Result<()> {
        let session = test_session("Admin", Access::all());
        let state = Arc::<SharedState>::default();
        let create = request(
            Opcode::NewUser,
            1,
            vec![
                Field::obfuscated_string(FieldId::UserLogin, ""),
                Field::obfuscated_string(FieldId::UserPassword, "secret"),
                Field::string(FieldId::UserName, "Nobody"),
            ],
        );

        let replies = session.on_new_user(&create, &state).await;

        assert_eq!(
            replies.err().context("the call succeeded")?,
            "Cannot create account “” because there is already an account with that login."
        );
        assert!(state.account("").await.is_none());
        Ok(())
    }

    #[tokio::test]
    async fn set_user_list_rename_to_an_empty_login_changes_nothing() -> anyhow::Result<()> {
        let admin = test_session("Admin", Access::all());
        let (state, log) = state_recording_activity(Default::default());
        state
            .put_account("bob", Account::admin("bob's"))
            .await
            .map_err(anyhow::Error::msg)?;
        let record = user_list_record(
            Some("bob"),
            "Robert",
            "",
            Field::bytes(FieldId::UserPassword, vec![0u8]),
            Access::BROADCAST,
        )?;
        let request = request(Opcode::SetUserList, 1, vec![record]);

        let replies = admin.on_set_user_list(&request, &state).await;

        assert!(replies.is_err());
        assert_eq!(
            state
                .account("bob")
                .await
                .context("no account has this login")?,
            Account::admin("bob's")
        );
        assert!(state.account("").await.is_none());
        assert!(log.activities().is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn set_user_list_new_record_with_an_empty_login_sends_a_server_notice()
    -> anyhow::Result<()> {
        let admin = test_session("Admin", Access::all());
        let state = Arc::<SharedState>::default();
        let mut rx = state.register_recipient(admin.user_id).await;
        let record = user_list_record(
            None,
            "Nobody",
            "",
            Field::obfuscated_string(FieldId::UserPassword, "secret"),
            Access::SEND_CHAT,
        )?;
        let request = request(Opcode::SetUserList, 1, vec![record]);

        let replies = admin.on_set_user_list(&request, &state).await;
        let replies = replies.map_err(anyhow::Error::msg)?;

        assert!(!replies[0].is_error());
        let notice = rx
            .try_recv()
            .ok()
            .and_then(RecipientMessage::into_request)
            .context("expected a ServerMsg request")?
            .received(text_encoding::DEFAULT);
        assert_eq!(
            notice.string(FieldId::Data).context("no Data field")?,
            "Cannot create account “” because there is already an account with that login."
        );
        assert!(state.account("").await.is_none());
        Ok(())
    }

    #[tokio::test]
    async fn set_user_list_new_record_with_a_taken_login_sends_a_server_notice()
    -> anyhow::Result<()> {
        let session = test_session("Admin", Access::all());
        let state = Arc::<SharedState>::default();
        state
            .put_account("bob", Account::guest())
            .await
            .map_err(anyhow::Error::msg)?;
        let mut rx = state.register_recipient(session.user_id).await;

        let record = user_list_record(
            None,
            "Bob",
            "bob",
            Field::bytes(FieldId::UserPassword, vec![0u8]),
            Access::all(),
        )?;
        let request = request(Opcode::SetUserList, 1, vec![record]);
        session
            .on_set_user_list(&request, &state)
            .await
            .map_err(anyhow::Error::msg)?;

        let notice = rx
            .try_recv()
            .ok()
            .and_then(RecipientMessage::into_request)
            .context("expected a ServerMsg request")?
            .received(text_encoding::DEFAULT);
        assert_eq!(notice.opcode(), Opcode::ServerMsg);
        assert_eq!(
            notice.field(FieldId::ChatOptions).map(Field::as_u16),
            Some(1)
        );
        assert_eq!(
            state
                .account("bob")
                .await
                .context("no account has this login")?,
            Account::guest()
        );
        Ok(())
    }

    #[tokio::test]
    async fn set_user_list_delete_disconnects_the_online_session() -> anyhow::Result<()> {
        let session = test_session("Admin", Access::all());
        let state = Arc::<SharedState>::default();
        state
            .put_account(
                "bob",
                Account {
                    access_extra: AccessExtra::default(),
                    password: Box::default(),
                    name: "Bob".into(),
                    access: Access::empty(),
                },
            )
            .await
            .map_err(anyhow::Error::msg)?;
        state
            .insert_user(UserEntry {
                user_id: 1,
                login: "bob".into(),
                name: "Bob".into(),
                icon: 0,
                client_version: None,
                access: Access::empty(),
                access_extra: AccessExtra::default(),
                account_name: "Bob".into(),
                remote_addr: SocketAddr::from(([127, 0, 0, 1], 0)),
                connected_at: Instant::now(),
                last_active: Instant::now(),
                refuses_pm: false,
                refuses_chat: false,
                automatic_response: None,
            })
            .await;
        let mut rx = state.register_recipient(1).await;

        let record = user_list_record(
            Some("bob"),
            "",
            "",
            Field::bytes(FieldId::UserPassword, vec![]),
            Access::empty(),
        )?;
        let request = request(Opcode::SetUserList, 1, vec![record]);
        let replies = session.on_set_user_list(&request, &state).await;
        let replies = replies.map_err(anyhow::Error::msg)?;
        assert!(!replies[0].is_error());
        assert!(state.account("bob").await.is_none());

        let kick = rx.try_recv().ok().and_then(RecipientMessage::into_kick);
        assert_eq!(
            kick.as_deref(),
            Some("You are logged in with an account which was deleted.")
        );
        Ok(())
    }

    #[tokio::test]
    async fn set_user_list_denied_without_matching_privilege() -> anyhow::Result<()> {
        let session = test_session("Alice", Access::empty());
        let state = Arc::<SharedState>::default();

        let create = user_list_record(
            None,
            "Bob",
            "bob",
            Field::obfuscated_string(FieldId::UserPassword, "secret"),
            Access::empty(),
        )?;
        let request = request(Opcode::SetUserList, 1, vec![create]);
        assert!(session.on_set_user_list(&request, &state).await.is_err());
        Ok(())
    }
}
