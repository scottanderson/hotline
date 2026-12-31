//! Handlers that act on another connected user: listing, info,
//! kick, private messages, and broadcast.

use std::borrow::Cow;

use hotline_proto::FieldId;
use hotline_proto::consts::Access;
use hotline_proto::types::{MsgOption, UserNameWithInfo};
use hotline_proto::{Encode, Field, IncomingRequest, Opcode, Outgoing, Transaction};

use super::connection::{KickBan, Reply, Session};
use crate::account::AccessExtra;
use crate::ban::BanRecord;
use crate::flood::FloodEvent;
use crate::policy::Silent;
use crate::state::{SharedState, UserEntry};

impl Session {
    /// [`myTran_GetUserNameList`] (300): every user with a name.
    ///
    /// [`myTran_GetUserNameList`]: hotline_proto::Opcode::GetUserNameList
    pub(super) async fn on_get_user_name_list(
        &self,
        tx: &Transaction<IncomingRequest>,
        state: &SharedState,
    ) -> Reply {
        if !self.access_extra.contains(AccessExtra::USER_GETLIST) {
            let reason = "You are not allowed to view the user list.";
            Err(reason)?;
        }
        let encoding = self.encoding();
        let fields = state
            .users()
            .await
            .into_iter()
            .filter(|u| !u.name.is_empty())
            .map(|u| UserNameWithInfo {
                user_id: u.user_id,
                icon: u.icon,
                flags: u.flags(),
                name: u.name,
            })
            .map(|entry| Field::bytes(FieldId::UserNameWithInfo, entry.encode(encoding)))
            .collect();
        Ok(vec![Outgoing::from(tx.reply(fields))])
    }

    /// [`myTran_GetClientInfoText`] (303): one text block, which the client
    /// shows in its "Get Info" window.
    ///
    /// [`myTran_GetClientInfoText`]: hotline_proto::Opcode::GetClientInfoText
    pub(super) async fn on_get_client_info_text(
        &self,
        tx: &Transaction<IncomingRequest>,
        state: &SharedState,
    ) -> Reply {
        if !self.access.contains(Access::GET_CLIENT_INFO) {
            let reason = "You are not allowed to get client information.";
            Err(reason)?;
        }
        let target_id = tx.field(FieldId::UserID).map(Field::as_u16).unwrap_or(0);
        let target = state
            .user(target_id)
            .await
            .ok_or("Cannot get info for the specified client because it does not exist.")?;

        let transfers = state.transfer_report(target_id).await;
        let text = state.policy().client_info_text(&target, &transfers);

        Ok(vec![Outgoing::from(tx.reply(vec![
            Field::string(FieldId::Data, text),
            Field::string(FieldId::UserName, target.name.into_string()),
        ]))])
    }

    /// [`myTran_DisconnectUser`] (110): disconnect another user, and if the
    /// [`myField_Options`] (113) kick-to-ban bit is set, ban their address and
    /// notify them why before disconnecting them. A permanent ban keeps
    /// [`myField_Data`] (101), cut to [`TextLimits::ban_note`], as its
    /// note. A missing target id defaults to 0, which no session holds, so
    /// the kick is just a no-op.
    ///
    /// [`myTran_DisconnectUser`]: hotline_proto::Opcode::DisconnectUser
    /// [`myField_Options`]: hotline_proto::FieldId::Options
    /// [`myField_Data`]: hotline_proto::FieldId::Data
    /// [`TextLimits::ban_note`]: crate::TextLimits::ban_note
    pub(super) async fn on_disconnect_user(
        &self,
        tx: &Transaction<IncomingRequest>,
        state: &SharedState,
    ) -> Reply {
        if !self.access.contains(Access::DISCON_USER) {
            let reason = "You are not allowed to disconnect users.";
            Err(reason)?;
        }
        let target_id = tx.field(FieldId::UserID).map(Field::as_u16).unwrap_or(0);
        state.authorize_kick(target_id).await?;
        let ban = KickBan::from(tx.field(FieldId::Options).map(Field::as_u16).unwrap_or(0));
        let target_ip = state.user(target_id).await.map(|u| u.remote_addr.ip());

        let notice = match (ban, target_ip) {
            (KickBan::Temporary, Some(ip)) => {
                state.temp_ban(ip).await;
                Some("You are temporarily banned on this server.")
            }
            (KickBan::Permanent, Some(ip)) => {
                let note = tx.string(FieldId::Data).unwrap_or_default();
                let record = BanRecord {
                    note: self.cut_string(state.policy().text_limits().ban_note, note),
                    ..BanRecord::new(ip, None)
                };
                if let Err(error) = state.ban(record).await {
                    tracing::warn!(%ip, %error, "failed to persist ban");
                }
                Some("You are permanently banned on this server.")
            }
            (KickBan::None, _) | (_, None) => None,
        };

        match notice {
            Some(reason) => state.kick(target_id, reason).await,
            None => state.disconnect(target_id).await,
        }

        Ok(vec![Outgoing::from(tx.reply(vec![]))])
    }

    /// The [`myField_Data`] (101) text of a private message or broadcast.
    /// A missing field is empty text, unless the policy sends an error.
    ///
    /// [`myField_Data`]: hotline_proto::FieldId::Data
    fn message_data(
        tx: &Transaction<IncomingRequest>,
        state: &SharedState,
    ) -> Result<String, Cow<'static, str>> {
        match tx.string(FieldId::Data) {
            Some(data) => Ok(data),
            None => state
                .policy()
                .error(Silent::MessageWithoutData)
                .map_or(Ok(String::new()), Err),
        }
    }

    /// The repeat and message count checks for a private message or broadcast.
    async fn message_flood_banned(
        &self,
        tx: &Transaction<IncomingRequest>,
        state: &SharedState,
    ) -> bool {
        self.flood_banned(FloodEvent::Text(tx.data_bytes()), state)
            .await
            || self.flood_banned(FloodEvent::Message, state).await
    }

    /// [`myTran_SendInstantMsg`] (108): a private instant message to one other
    /// user. Options 2 and 3 send the sender's refusal text in place of the
    /// message. The policy cuts the message and its quote to
    /// [`TextLimits::message`], and an empty message is not sent.
    ///
    /// [`myTran_SendInstantMsg`]: hotline_proto::Opcode::SendInstantMsg
    /// [`TextLimits::message`]: crate::TextLimits::message
    pub(super) async fn on_send_instant_msg(
        &self,
        tx: &Transaction<IncomingRequest>,
        state: &SharedState,
    ) -> Reply {
        if self.message_flood_banned(tx, state).await {
            return Ok(vec![]);
        }
        if !self.access.contains(Access::SEND_MESSAGE)
            && !self.access_extra.contains(AccessExtra::MSG_OVERRIDE)
        {
            let reason = "You are not allowed to send private messages.";
            Err(reason)?;
        }
        let target_id = tx.field(FieldId::UserID).map(Field::as_u16).unwrap_or(0);
        let message = Self::message_data(tx, state)?;
        let options = tx.field(FieldId::Options).map(Field::as_u16).unwrap_or(0);
        let option = MsgOption::from(options);
        let is_user_message = option == MsgOption::UserMessage;
        let message = match option {
            MsgOption::RefuseMessage => format!("{} does not accept private messages.", self.name),
            MsgOption::RefuseChat => format!("{} does not accept private chats.", self.name),
            _ => message,
        };
        let limits = state.policy().text_limits();
        let message = self.cut_string(limits.message, message);

        let target = state.require_connected_user(target_id).await?;
        let refuses_pm = target.refuses_pm;
        let mut replies = Vec::new();
        if is_user_message {
            replies.extend(self.refusal_bounce(target_id, target, false));
        }
        if !refuses_pm && !message.is_empty() {
            let mut fields = vec![
                Field::u16(FieldId::UserID, self.user_id),
                Field::string(FieldId::UserName, self.name.to_string()),
                Field::u16(FieldId::Options, options),
                Field::string(FieldId::Data, message),
            ];
            if let Some(quote) = tx
                .string(FieldId::QuotingMsg)
                .filter(|quote| !quote.is_empty())
            {
                let quote = self.cut_string(limits.message, quote);
                fields.push(Field::string(FieldId::QuotingMsg, quote));
            }
            state
                .send_to(target_id, Transaction::request(Opcode::ServerMsg, fields))
                .await;
        }
        replies.push(Outgoing::from(tx.reply(vec![])));
        Ok(replies)
    }

    /// Builds the bounce sent back to this session when `target` refuses
    /// private messages/chat invites or has an automatic response
    /// configured, or `None` when delivery should proceed normally. Gated
    /// on this session's own PM-refusal setting for both message and
    /// chat-invite bounces.
    pub(super) fn refusal_bounce(
        &self,
        target_id: u16,
        target: UserEntry,
        is_chat: bool,
    ) -> Option<Outgoing> {
        let refuses = if is_chat {
            target.refuses_chat
        } else {
            target.refuses_pm
        };
        if self.refuses_pm || !(target.automatic_response.is_some() || refuses) {
            return None;
        }
        let (option, text) = match target.automatic_response {
            Some(response) => (MsgOption::AutomaticResponse, response.into_string()),
            None if is_chat => (
                MsgOption::RefuseChat,
                format!("{} does not accept private chats.", target.name),
            ),
            None => (
                MsgOption::RefuseMessage,
                format!("{} does not accept private messages.", target.name),
            ),
        };
        Some(Outgoing::from(Transaction::request(
            Opcode::ServerMsg,
            vec![
                Field::u16(FieldId::UserID, target_id),
                Field::string(FieldId::UserName, target.name.into_string()),
                Field::u16(FieldId::Options, option.into()),
                Field::string(FieldId::Data, text),
            ],
        )))
    }

    /// [`myTran_UserBroadcast`] (355): a message broadcast to every connected
    /// user, cut to [`TextLimits::message`]. An empty message is not sent.
    ///
    /// [`myTran_UserBroadcast`]: hotline_proto::Opcode::UserBroadcast
    /// [`TextLimits::message`]: crate::TextLimits::message
    pub(super) async fn on_user_broadcast(
        &self,
        tx: &Transaction<IncomingRequest>,
        state: &SharedState,
    ) -> Reply {
        if !self.access.contains(Access::BROADCAST) {
            let reason = "You are not allowed to broadcast.";
            Err(reason)?;
        }
        if self.message_flood_banned(tx, state).await {
            return Ok(vec![Outgoing::from(tx.reply(vec![]))]);
        }
        let message = Self::message_data(tx, state)?;
        let message = self.cut_string(state.policy().text_limits().message, message);
        if message.is_empty() {
            return Ok(vec![Outgoing::from(tx.reply(vec![]))]);
        }

        state
            .announce(
                self.user_id,
                Transaction::request(
                    Opcode::UserBroadcast,
                    vec![
                        Field::u16(FieldId::UserID, self.user_id),
                        Field::string(FieldId::Data, message),
                        Field::string(FieldId::UserName, self.name.to_string()),
                    ],
                ),
            )
            .await;
        Ok(vec![Outgoing::from(tx.reply(vec![]))])
    }
}

#[cfg(test)]
mod tests {
    use std::net::{IpAddr, SocketAddr};
    use std::sync::Arc;
    use std::time::Instant;

    use anyhow::Context;
    use hotline_proto::text_encoding;

    use super::*;
    use crate::server::ServerConfig;
    use crate::session::test_support::*;
    use crate::state::RecipientMessage;

    #[tokio::test]
    async fn get_user_name_list_denied_without_user_getlist() -> anyhow::Result<()> {
        let mut session = test_session("Alice", Access::all());
        session.access_extra.remove(AccessExtra::USER_GETLIST);
        let state = Arc::<SharedState>::default();
        let request = request(Opcode::GetUserNameList, 1, vec![])?;

        let replies = session.on_get_user_name_list(&request, &state).await;
        assert!(replies.is_err());
        Ok(())
    }

    #[tokio::test]
    async fn get_user_name_list_skips_a_user_with_an_empty_name() -> anyhow::Result<()> {
        let session = test_session("Alice", Access::all());
        let state = Arc::<SharedState>::default();
        for (user_id, name) in [(2, ""), (3, "Carol")] {
            state
                .insert_user(UserEntry {
                    user_id,
                    login: "guest".into(),
                    account_name: Box::default(),
                    name: name.into(),
                    icon: 0,
                    client_version: None,
                    access: Access::empty(),
                    access_extra: AccessExtra::default(),
                    remote_addr: SocketAddr::from(([192, 0, 2, 1], 5500)),
                    connected_at: Instant::now(),
                    last_active: Instant::now(),
                    refuses_pm: false,
                    refuses_chat: false,
                    automatic_response: None,
                })
                .await;
        }
        let request = request(Opcode::GetUserNameList, 1, vec![])?;

        let reply = session.on_get_user_name_list(&request, &state).await;
        let reply = &reply.map_err(anyhow::Error::msg)?[0];
        let encoding = text_encoding::DEFAULT;
        let ids: Vec<u16> = reply
            .received(encoding)?
            .fields(FieldId::UserNameWithInfo)
            .map(|f| UserNameWithInfo::decode(f.as_bytes(), encoding).map(|entry| entry.user_id))
            .collect::<Result<_, _>>()?;
        assert_eq!(ids, [3]);
        Ok(())
    }

    #[tokio::test]
    async fn get_user_name_list_encodes_entries_using_the_sessions_active_encoding()
    -> anyhow::Result<()> {
        let session = test_session("Alice", Access::all());
        let sjis = hotline_proto::text_encoding::Encoding::from_label("shift-jis")
            .map_err(anyhow::Error::msg)?;
        session.encoding.set(sjis);
        let state = Arc::<SharedState>::default();
        let konnichiwa = "\u{3053}\u{3093}\u{306b}\u{3061}\u{306f}"; // "こんにちは"
        state
            .insert_user(UserEntry {
                user_id: 2,
                login: "bob".into(),
                account_name: konnichiwa.into(),
                name: konnichiwa.into(),
                icon: 0,
                client_version: None,
                access: Access::all(),
                access_extra: AccessExtra::default(),
                remote_addr: SocketAddr::from(([192, 0, 2, 1], 5500)),
                connected_at: Instant::now(),
                last_active: Instant::now(),
                refuses_pm: false,
                refuses_chat: false,
                automatic_response: None,
            })
            .await;
        let request = request(Opcode::GetUserNameList, 1, vec![])?;

        let reply = session.on_get_user_name_list(&request, &state).await;
        let reply = &reply.map_err(anyhow::Error::msg)?[0];
        let entry = reply
            .received(sjis)?
            .field(FieldId::UserNameWithInfo)
            .map(|f| UserNameWithInfo::decode(f.as_bytes(), sjis))
            .context("expected bob's user list entry")??;
        assert_eq!(&*entry.name, konnichiwa);
        Ok(())
    }

    #[tokio::test]
    async fn get_client_info_text_without_a_user_id_finds_no_client() -> anyhow::Result<()> {
        let session = test_session("Alice", Access::all());
        let state = Arc::<SharedState>::default();

        let request = request(Opcode::GetClientInfoText, 1, vec![])?;
        let replies = session.on_get_client_info_text(&request, &state).await;

        assert_eq!(
            replies,
            Err("Cannot get info for the specified client because it does not exist.".into())
        );
        Ok(())
    }

    #[tokio::test]
    async fn get_client_info_text_sends_the_basic_lines_by_default() -> anyhow::Result<()> {
        let encoding = text_encoding::DEFAULT;
        let session = test_session("Alice", Access::all());
        let state = Arc::<SharedState>::default();
        state
            .insert_user(UserEntry {
                user_id: 2,
                login: Box::default(),
                account_name: Box::default(),
                name: "Bob".into(),
                icon: 42,
                client_version: Some(185),
                access: Access::empty(),
                access_extra: AccessExtra::default(),
                remote_addr: SocketAddr::from(([192, 0, 2, 1], 5500)),
                connected_at: Instant::now(),
                last_active: Instant::now(),
                refuses_pm: false,
                refuses_chat: false,
                automatic_response: None,
            })
            .await;
        let request = request(
            Opcode::GetClientInfoText,
            1,
            vec![Field::u16(FieldId::UserID, 2)],
        )?;

        let reply = session.on_get_client_info_text(&request, &state).await;
        let reply = &reply.map_err(anyhow::Error::msg)?[0];
        let text = reply
            .received(encoding)?
            .string(FieldId::Data)
            .context("no Data field")?;
        assert!(text.starts_with(
            "Nickname:   Bob\r\
             Name:       \r\
             Account:    \r\
             Address:    192.0.2.1\r\r\
             -------- File Downloads ---------\r"
        ));
        Ok(())
    }

    #[tokio::test]
    async fn get_client_info_text_names_the_user_and_lists_no_transfers() -> anyhow::Result<()> {
        let encoding = text_encoding::DEFAULT;
        let session = test_session("Alice", Access::all());
        let state = Arc::<SharedState>::default();
        state
            .insert_user(UserEntry {
                user_id: 2,
                login: "bob".into(),
                account_name: "Bobby".into(),
                name: "Bob".into(),
                icon: 42,
                client_version: Some(185),
                access: Access::all(),
                access_extra: AccessExtra::default(),
                remote_addr: SocketAddr::from(([192, 0, 2, 1], 5500)),
                connected_at: Instant::now(),
                last_active: Instant::now(),
                refuses_pm: false,
                refuses_chat: false,
                automatic_response: None,
            })
            .await;
        let request = request(
            Opcode::GetClientInfoText,
            1,
            vec![Field::u16(FieldId::UserID, 2)],
        )?;

        let reply = session.on_get_client_info_text(&request, &state).await;
        let reply = &reply.map_err(anyhow::Error::msg)?[0];
        assert_eq!(
            reply
                .received(encoding)?
                .string(FieldId::UserName)
                .context("no UserName field")?,
            "Bob"
        );
        assert!(reply.field(FieldId::UserID).is_none());
        let text = reply
            .received(encoding)?
            .string(FieldId::Data)
            .context("no Data field")?;
        assert!(text.contains(
            "-------- File Downloads ---------\r\rNone.\r\r\
             ------- Folder Downloads --------\r\rNone.\r\r\
             --------- File Uploads ----------\r\rNone.\r\r\
             -------- Folder Uploads ---------\r\rNone.\r\r\
             ------- Waiting Downloads -------\r\rNone.\r"
        ));
        Ok(())
    }

    async fn file_transfer(
        state: &SharedState,
        name: &str,
        direction: crate::state::TransferDirection,
        size: u64,
    ) -> anyhow::Result<crate::state::PendingTransfer> {
        let store = state.files_for("bob").await.map_err(anyhow::Error::msg)?;
        Ok(crate::state::PendingTransfer {
            kind: crate::state::TransferKind::File(crate::state::FileTransfer {
                target: crate::state::TransferTarget {
                    login: "bob".into(),
                    store,
                    dir: Default::default(),
                    name: name.into(),
                },
                raw: false,
                encoding: hotline_proto::text_encoding::DEFAULT,
                info: Vec::new(),
                resource_size: 0,
                resource_offset: 0,
            }),
            direction,
            size,
            resume_offset: 0,
            client_ip: IpAddr::from([192, 0, 2, 1]),
            user_id: 2,
        })
    }

    #[tokio::test]
    async fn get_client_info_text_lists_uploads_and_waiting_downloads() -> anyhow::Result<()> {
        use crate::state::TransferDirection::{Get, Put};
        let encoding = text_encoding::DEFAULT;
        let session = test_session("Alice", Access::all());
        let state = Arc::<SharedState>::default();
        state
            .insert_user(UserEntry {
                user_id: 2,
                login: "bob".into(),
                account_name: "Bobby".into(),
                name: "Bob".into(),
                icon: 42,
                client_version: None,
                access: Access::all(),
                access_extra: AccessExtra::default(),
                remote_addr: SocketAddr::from(([192, 0, 2, 1], 5500)),
                connected_at: Instant::now(),
                last_active: Instant::now(),
                refuses_pm: false,
                refuses_chat: false,
                automatic_response: None,
            })
            .await;
        state.set_download_limits(1, 1);
        state
            .register_transfer(file_transfer(&state, "up.txt", Put, 2048).await?)
            .await;
        for name in ["first.txt", "second.txt"] {
            let transfer = file_transfer(&state, name, Get, 10).await?;
            let reference = state.register_transfer(transfer).await;
            state.admit_download(reference, 2);
        }
        let request = request(
            Opcode::GetClientInfoText,
            1,
            vec![Field::u16(FieldId::UserID, 2)],
        )?;

        let reply = session.on_get_client_info_text(&request, &state).await;
        let reply = &reply.map_err(anyhow::Error::msg)?[0];
        let text = reply
            .received(encoding)?
            .string(FieldId::Data)
            .context("no Data field")?;
        assert!(text.contains(
            "-------- File Downloads ---------\r\rfirst.txt             0%   <1K\r\r\
             ------- Folder Downloads --------\r\rNone.\r\r\
             --------- File Uploads ----------\r\rup.txt                0%   2K\r\r\
             -------- Folder Uploads ---------\r\rNone.\r\r\
             ------- Waiting Downloads -------\r\rsecond.txt            (File)\r"
        ));
        Ok(())
    }

    #[tokio::test]
    async fn kick_denied_without_privilege() -> anyhow::Result<()> {
        let session = test_session("Alice", Access::empty());
        let state = Arc::<SharedState>::default();
        let request = request(
            Opcode::DisconnectUser,
            1,
            vec![Field::u16(FieldId::UserID, 2)],
        )?;
        let replies = session.on_disconnect_user(&request, &state).await;
        assert!(replies.is_err());
        Ok(())
    }

    #[tokio::test]
    async fn kick_disconnects_target_with_no_wire_notice() -> anyhow::Result<()> {
        let session = test_session("Alice", Access::all());
        let state = Arc::<SharedState>::default();
        let mut target_rx = state.register_recipient(2).await;
        let request = request(
            Opcode::DisconnectUser,
            1,
            vec![Field::u16(FieldId::UserID, 2)],
        )?;
        let replies = session.on_disconnect_user(&request, &state).await;
        let replies = replies.map_err(anyhow::Error::msg)?;
        assert_eq!(replies.len(), 1);
        assert!(!replies[0].is_error());

        assert!(target_rx.is_ended());
        assert!(
            target_rx.try_recv().is_err(),
            "plain kick must send no wire notice"
        );
        Ok(())
    }

    #[tokio::test]
    async fn disconnect_user_names_a_protected_user() -> anyhow::Result<()> {
        let session = test_session("Alice", Access::all());
        let state = Arc::<SharedState>::default();
        state.insert_user(test_user(2, "Bob")).await;

        let request = request(
            Opcode::DisconnectUser,
            1,
            vec![Field::u16(FieldId::UserID, 2)],
        )?;
        let replies = session.on_disconnect_user(&request, &state).await;

        assert_eq!(
            replies,
            Err("You are not allowed to disconnect user “Bob” (user is protected).".into())
        );
        Ok(())
    }

    #[tokio::test]
    async fn kick_with_permanent_ban_option_bans_the_target_address() -> anyhow::Result<()> {
        let session = test_session("Alice", Access::all());
        let state = Arc::<SharedState>::default();
        let mut target = test_user(2, "Bob");
        target.access.remove(Access::CANNOT_BE_DISCON);
        target.remote_addr = SocketAddr::from(([192, 0, 2, 9], 5500));
        state.insert_user(target).await;
        let mut target_rx = state.register_recipient(2).await;

        let request = request(
            Opcode::DisconnectUser,
            1,
            vec![
                Field::u16(FieldId::UserID, 2),
                Field::u16(FieldId::Options, 2),
                Field::string(FieldId::Data, "x".repeat(70)),
            ],
        )?;
        let replies = session.on_disconnect_user(&request, &state).await;
        let replies = replies.map_err(anyhow::Error::msg)?;
        assert!(!replies[0].is_error());

        let ban = state
            .is_banned(IpAddr::from([192, 0, 2, 9]))
            .await
            .context("expected a permanent ban")?;
        assert_eq!(
            ban.note,
            "x".repeat(
                state
                    .policy()
                    .text_limits()
                    .ban_note
                    .context("no ban note")?
            )
        );

        let kick = target_rx
            .try_recv()
            .ok()
            .and_then(RecipientMessage::into_kick);
        assert_eq!(
            kick.as_deref(),
            Some("You are permanently banned on this server.")
        );
        Ok(())
    }

    #[tokio::test]
    async fn kick_with_temporary_ban_option_sends_the_temporary_ban_notice() -> anyhow::Result<()> {
        let session = test_session("Alice", Access::all());
        let state = Arc::<SharedState>::default();
        let mut target = test_user(2, "Bob");
        target.access.remove(Access::CANNOT_BE_DISCON);
        target.remote_addr = SocketAddr::from(([192, 0, 2, 9], 5500));
        state.insert_user(target).await;
        let mut target_rx = state.register_recipient(2).await;

        let request = request(
            Opcode::DisconnectUser,
            1,
            vec![
                Field::u16(FieldId::UserID, 2),
                Field::u16(FieldId::Options, 1),
            ],
        )?;
        let replies = session.on_disconnect_user(&request, &state).await;
        let replies = replies.map_err(anyhow::Error::msg)?;
        assert!(!replies[0].is_error());

        let ban = state
            .is_banned(IpAddr::from([192, 0, 2, 9]))
            .await
            .context("expected a temporary ban")?;
        assert!(ban.until.is_some());

        let kick = target_rx
            .try_recv()
            .ok()
            .and_then(RecipientMessage::into_kick);
        assert_eq!(
            kick.as_deref(),
            Some("You are temporarily banned on this server.")
        );
        Ok(())
    }

    #[tokio::test]
    async fn kick_with_missing_uid_replies_success() -> anyhow::Result<()> {
        let session = test_session("Alice", Access::all());
        let state = Arc::<SharedState>::default();
        let request = request(Opcode::DisconnectUser, 1, vec![])?;
        let replies = session.on_disconnect_user(&request, &state).await;
        let replies = replies.map_err(anyhow::Error::msg)?;
        assert_eq!(replies.len(), 1);
        assert!(!replies[0].is_error());
        Ok(())
    }

    #[tokio::test]
    async fn the_122nd_transaction_in_a_minute_bans_and_disconnects() -> anyhow::Result<()> {
        let state = state_with_flood();
        let mut session = test_session("Alice", Access::all());
        let mut rx = state.register_recipient(session.user_id).await;
        let ping = request(Opcode::KeepConnectionAlive, 1, vec![])?;
        let config = ServerConfig::default();

        for _ in 0..121 {
            assert_eq!(session.handle(&ping, &state, &config).await.len(), 1);
        }
        let replies = session.handle(&ping, &state, &config).await;

        assert!(replies.is_empty());
        assert!(rx.is_ended());
        assert!(rx.try_recv().is_err(), "a flood ban sends no wire notice");
        assert!(state.is_banned(session.remote_addr.ip()).await.is_some());
        Ok(())
    }

    #[tokio::test]
    async fn the_122nd_transaction_in_a_minute_leaves_the_user_away() -> anyhow::Result<()> {
        let state = state_with_flood();
        let mut session = test_session("Alice", Access::all());
        let _rx = state.register_recipient(session.user_id).await;
        let ping = request(Opcode::KeepConnectionAlive, 1, vec![])?;
        let config = ServerConfig::default();

        session.is_away = true;
        session.handle(&ping, &state, &config).await;
        assert!(!session.is_away);
        for _ in 1..121 {
            session.handle(&ping, &state, &config).await;
        }
        session.is_away = true;
        session.handle(&ping, &state, &config).await;

        assert!(session.is_away);
        Ok(())
    }

    #[tokio::test]
    async fn can_spam_exempts_a_session_from_the_flood_policy() -> anyhow::Result<()> {
        let state = state_with_flood();
        let mut session = test_session("Alice", Access::all());
        session.access_extra.insert(AccessExtra::CAN_SPAM);
        let mut rx = state.register_recipient(session.user_id).await;
        let config = ServerConfig::default();

        for _ in 0..200 {
            let ping = request(Opcode::KeepConnectionAlive, 1, vec![])?;
            let replies = session.handle(&ping, &state, &config).await;
            assert_eq!(replies.len(), 1);
        }
        assert!(
            rx.try_recv().is_err(),
            "exempt session was never disconnected"
        );
        Ok(())
    }

    #[tokio::test]
    async fn the_sixth_identical_private_message_bans() -> anyhow::Result<()> {
        let state = state_with_flood();
        let session = test_session("Alice", Access::all());
        let rx = state.register_recipient(session.user_id).await;
        let message = request(
            Opcode::SendInstantMsg,
            1,
            vec![
                Field::u16(FieldId::UserID, 2),
                Field::string(FieldId::Data, "buy now"),
            ],
        )?;

        for _ in 0..5 {
            assert!(session.on_send_instant_msg(&message, &state).await.is_err());
        }

        assert_eq!(
            session.on_send_instant_msg(&message, &state).await,
            Ok(vec![])
        );
        assert!(rx.is_ended());
        Ok(())
    }

    #[tokio::test]
    async fn user_broadcast_still_replies_to_the_broadcast_that_bans() -> anyhow::Result<()> {
        let state = state_with_flood();
        let session = test_session("Alice", Access::all());
        let broadcast = request(
            Opcode::UserBroadcast,
            1,
            vec![Field::string(FieldId::Data, "buy now")],
        )?;
        for _ in 0..5 {
            session
                .on_user_broadcast(&broadcast, &state)
                .await
                .map_err(anyhow::Error::msg)?;
        }
        let rx = state.register_recipient(session.user_id).await;

        let replies = session.on_user_broadcast(&broadcast, &state).await;
        let replies = replies.map_err(anyhow::Error::msg)?;

        assert_eq!(replies.len(), 1);
        assert!(!replies[0].is_error());
        assert!(rx.is_ended());
        Ok(())
    }

    #[tokio::test]
    async fn private_message_delivered_only_to_target() -> anyhow::Result<()> {
        let encoding = text_encoding::DEFAULT;
        let session = test_session("Alice", Access::all());
        let state = Arc::<SharedState>::default();
        let mut target_rx = state.register_recipient(42).await;
        state.insert_user(test_user(42, "Bob")).await;
        let mut sender_rx = state.register_recipient(session.user_id).await;

        let request = request(
            Opcode::SendInstantMsg,
            1,
            vec![
                Field::u16(FieldId::UserID, 42),
                Field::string(FieldId::Data, "hi there"),
            ],
        )?;
        let replies = session.on_send_instant_msg(&request, &state).await;
        let replies = replies.map_err(anyhow::Error::msg)?;
        assert!(!replies[0].is_error());

        let delivered = target_rx
            .try_recv()
            .ok()
            .and_then(RecipientMessage::into_request)
            .context("expected a Msg request")?;
        assert_eq!(
            delivered
                .received(encoding)?
                .string(FieldId::Data)
                .context("no Data field")?,
            "hi there"
        );
        assert!(
            sender_rx.try_recv().is_err(),
            "must not also deliver to the sender"
        );
        Ok(())
    }

    #[tokio::test]
    async fn private_message_echoes_options_onto_the_delivered_push() -> anyhow::Result<()> {
        let session = test_session("Alice", Access::all());
        let state = Arc::<SharedState>::default();
        let mut target_rx = state.register_recipient(42).await;
        state.insert_user(test_user(42, "Bob")).await;

        let request = request(
            Opcode::SendInstantMsg,
            1,
            vec![
                Field::u16(FieldId::UserID, 42),
                Field::u16(FieldId::Options, MsgOption::UserMessage.into()),
                Field::string(FieldId::Data, "hi there"),
            ],
        )?;
        let replies = session.on_send_instant_msg(&request, &state).await;
        let replies = replies.map_err(anyhow::Error::msg)?;
        assert!(!replies[0].is_error());

        let delivered = target_rx
            .try_recv()
            .ok()
            .and_then(RecipientMessage::into_request)
            .context("expected a Msg request")?;
        assert_eq!(
            delivered
                .received(text_encoding::DEFAULT)?
                .field(FieldId::Options)
                .context("no Options field")?
                .as_u16(),
            u16::from(MsgOption::UserMessage)
        );
        Ok(())
    }

    #[tokio::test]
    async fn private_message_bounces_and_is_not_delivered_when_target_refuses() -> anyhow::Result<()>
    {
        let encoding = text_encoding::DEFAULT;
        let session = test_session("Alice", Access::all());
        let state = Arc::<SharedState>::default();
        state
            .insert_user(UserEntry {
                refuses_pm: true,
                ..test_user(42, "Bob")
            })
            .await;
        let mut target_rx = state.register_recipient(42).await;

        let request = request(
            Opcode::SendInstantMsg,
            1,
            vec![
                Field::u16(FieldId::UserID, 42),
                Field::u16(FieldId::Options, MsgOption::UserMessage.into()),
                Field::string(FieldId::Data, "hi there"),
            ],
        )?;
        let replies = session.on_send_instant_msg(&request, &state).await;
        let replies = replies.map_err(anyhow::Error::msg)?;

        assert_eq!(replies.len(), 2);
        assert_eq!(
            replies[0]
                .received(encoding)?
                .string(FieldId::Data)
                .context("no Data field")?,
            "Bob does not accept private messages."
        );
        assert_eq!(
            replies[0]
                .received(encoding)?
                .field(FieldId::Options)
                .context("no Options field")?
                .as_u16(),
            u16::from(MsgOption::RefuseMessage)
        );
        assert!(!replies[1].is_error());
        assert!(
            target_rx.try_recv().is_err(),
            "a refusing target must not receive the message"
        );
        Ok(())
    }

    #[tokio::test]
    async fn private_message_delivers_and_bounces_an_automatic_response() -> anyhow::Result<()> {
        let encoding = text_encoding::DEFAULT;
        let session = test_session("Alice", Access::all());
        let state = Arc::<SharedState>::default();
        state
            .insert_user(UserEntry {
                automatic_response: Some("At lunch, back soon.".into()),
                ..test_user(42, "Bob")
            })
            .await;
        let mut target_rx = state.register_recipient(42).await;

        let request = request(
            Opcode::SendInstantMsg,
            1,
            vec![
                Field::u16(FieldId::UserID, 42),
                Field::u16(FieldId::Options, MsgOption::UserMessage.into()),
                Field::string(FieldId::Data, "hi there"),
            ],
        )?;
        let replies = session.on_send_instant_msg(&request, &state).await;
        let replies = replies.map_err(anyhow::Error::msg)?;

        assert_eq!(replies.len(), 2);
        assert_eq!(
            replies[0]
                .received(encoding)?
                .string(FieldId::Data)
                .context("no Data field")?,
            "At lunch, back soon."
        );
        assert_eq!(
            replies[0]
                .received(encoding)?
                .field(FieldId::Options)
                .context("no Options field")?
                .as_u16(),
            u16::from(MsgOption::AutomaticResponse)
        );
        let delivered = target_rx
            .try_recv()
            .ok()
            .and_then(RecipientMessage::into_request)
            .context("automatic response still lets the message through")?;
        assert_eq!(
            delivered
                .received(encoding)?
                .string(FieldId::Data)
                .context("no Data field")?,
            "hi there"
        );
        Ok(())
    }

    #[tokio::test]
    async fn private_message_no_bounce_when_sender_also_refuses() -> anyhow::Result<()> {
        let mut session = test_session("Alice", Access::all());
        session.refuses_pm = true;
        let state = Arc::<SharedState>::default();
        state
            .insert_user(UserEntry {
                refuses_pm: true,
                ..test_user(42, "Bob")
            })
            .await;

        let request = request(
            Opcode::SendInstantMsg,
            1,
            vec![
                Field::u16(FieldId::UserID, 42),
                Field::u16(FieldId::Options, MsgOption::UserMessage.into()),
                Field::string(FieldId::Data, "hi there"),
            ],
        )?;
        let replies = session.on_send_instant_msg(&request, &state).await;
        let replies = replies.map_err(anyhow::Error::msg)?;

        assert_eq!(replies.len(), 1);
        assert!(!replies[0].is_error());
        Ok(())
    }

    #[tokio::test]
    async fn send_instant_msg_relays_the_quote_in_the_recipients_encoding() -> anyhow::Result<()> {
        let sjis = hotline_proto::text_encoding::Encoding::from_label("shift-jis")
            .map_err(anyhow::Error::msg)?;
        let utf8 = hotline_proto::text_encoding::Encoding::from_label("utf-8")
            .map_err(anyhow::Error::msg)?;
        let konnichiwa = "\u{3053}\u{3093}\u{306b}\u{3061}\u{306f}";
        let session = test_session("Alice", Access::all());
        session.encoding.set(sjis);
        let state = Arc::<SharedState>::default();
        let mut target_rx = state.register_recipient(42).await;
        state.insert_user(test_user(42, "Bob")).await;

        let request = Transaction::request(
            Opcode::SendInstantMsg,
            vec![
                Field::u16(FieldId::UserID, 42),
                Field::string(FieldId::Data, "hi"),
                Field::string(FieldId::QuotingMsg, konnichiwa),
            ],
        )
        .received(sjis)?;
        session
            .on_send_instant_msg(&request, &state)
            .await
            .map_err(anyhow::Error::msg)?;

        let delivered = target_rx
            .try_recv()
            .ok()
            .and_then(RecipientMessage::into_request)
            .context("expected a ServerMsg request")?;
        assert_eq!(
            delivered
                .received(utf8)?
                .string(FieldId::QuotingMsg)
                .as_deref(),
            Some(konnichiwa)
        );
        Ok(())
    }

    #[tokio::test]
    async fn send_instant_msg_with_an_empty_quote_sends_no_quote() -> anyhow::Result<()> {
        let session = test_session("Alice", Access::all());
        let state = Arc::<SharedState>::default();
        let mut target_rx = state.register_recipient(42).await;
        state.insert_user(test_user(42, "Bob")).await;

        let request = request(
            Opcode::SendInstantMsg,
            1,
            vec![
                Field::u16(FieldId::UserID, 42),
                Field::string(FieldId::Data, "hi"),
                Field::string(FieldId::QuotingMsg, ""),
            ],
        )?;
        session
            .on_send_instant_msg(&request, &state)
            .await
            .map_err(anyhow::Error::msg)?;

        let delivered = target_rx
            .try_recv()
            .ok()
            .and_then(RecipientMessage::into_request)
            .context("expected a ServerMsg request")?;
        assert!(delivered.field(FieldId::QuotingMsg).is_none());
        Ok(())
    }

    #[tokio::test]
    async fn send_instant_msg_with_a_refusal_option_sends_the_refusal_text() -> anyhow::Result<()> {
        let encoding = text_encoding::DEFAULT;
        let session = test_session("Alice", Access::all());
        let state = Arc::<SharedState>::default();
        let mut target_rx = state.register_recipient(42).await;
        state.insert_user(test_user(42, "Bob")).await;
        let send = |option| {
            request(
                Opcode::SendInstantMsg,
                1,
                vec![
                    Field::u16(FieldId::UserID, 42),
                    Field::u16(FieldId::Options, option),
                    Field::string(FieldId::Data, "ignored"),
                ],
            )
        };

        for (option, text) in [
            (2, "Alice does not accept private messages."),
            (3, "Alice does not accept private chats."),
        ] {
            let message = send(option)?;
            session
                .on_send_instant_msg(&message, &state)
                .await
                .map_err(anyhow::Error::msg)?;
            let delivered = target_rx
                .try_recv()
                .ok()
                .and_then(RecipientMessage::into_request)
                .context("expected a ServerMsg request")?;
            assert_eq!(
                delivered
                    .received(encoding)?
                    .string(FieldId::Data)
                    .as_deref(),
                Some(text)
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn send_instant_msg_cuts_the_message_and_quote_and_skips_an_empty_one()
    -> anyhow::Result<()> {
        let encoding = text_encoding::DEFAULT;
        let session = test_session("Alice", Access::all());
        let state = Arc::<SharedState>::default();
        let mut target_rx = state.register_recipient(42).await;
        state.insert_user(test_user(42, "Bob")).await;
        let send = |data: String| {
            request(
                Opcode::SendInstantMsg,
                1,
                vec![
                    Field::u16(FieldId::UserID, 42),
                    Field::string(FieldId::Data, data),
                    Field::string(FieldId::QuotingMsg, "q".repeat(5000)),
                ],
            )
        };

        let message = send("m".repeat(5000))?;
        session
            .on_send_instant_msg(&message, &state)
            .await
            .map_err(anyhow::Error::msg)?;
        let delivered = target_rx
            .try_recv()
            .ok()
            .and_then(RecipientMessage::into_request)
            .context("expected a ServerMsg request")?
            .received(encoding)?;
        let limits = state.policy().text_limits();
        assert_eq!(
            delivered
                .string(FieldId::Data)
                .context("no Data field")?
                .len(),
            limits.message.context("no limit is set")?
        );
        assert_eq!(
            delivered
                .string(FieldId::QuotingMsg)
                .context("no QuotingMsg field")?
                .len(),
            limits.message.context("no limit is set")?
        );

        let empty = send(String::new())?;
        let replies = session.on_send_instant_msg(&empty, &state).await;
        let replies = replies.map_err(anyhow::Error::msg)?;
        assert!(!replies.last().context("no reply")?.is_error());
        assert!(target_rx.try_recv().is_err());
        Ok(())
    }

    #[tokio::test]
    async fn send_instant_msg_and_user_broadcast_without_data_follow_the_policy()
    -> anyhow::Result<()> {
        struct Refuse;
        impl crate::ServerPolicy for Refuse {
            fn error(&self, _case: crate::Silent) -> Option<std::borrow::Cow<'static, str>> {
                Some("refused".into())
            }
        }
        let session = test_session("Alice", Access::all());
        let pm = request(
            Opcode::SendInstantMsg,
            1,
            vec![Field::u16(FieldId::UserID, 42)],
        )?;
        let broadcast = request(Opcode::UserBroadcast, 2, vec![])?;

        let state = Arc::<SharedState>::default();
        let mut target_rx = state.register_recipient(42).await;
        state.insert_user(test_user(42, "Bob")).await;
        let replies = session.on_send_instant_msg(&pm, &state).await;
        let replies = replies.map_err(anyhow::Error::msg)?;
        assert!(!replies.last().context("no reply")?.is_error());
        assert!(
            !session
                .on_user_broadcast(&broadcast, &state)
                .await
                .map_err(anyhow::Error::msg)?[0]
                .is_error()
        );
        assert!(target_rx.try_recv().is_err());

        let state = state_with_policy(Refuse);
        state.insert_user(test_user(42, "Bob")).await;
        assert!(session.on_send_instant_msg(&pm, &state).await.is_err());
        assert!(session.on_user_broadcast(&broadcast, &state).await.is_err());
        Ok(())
    }

    #[tokio::test]
    async fn send_instant_msg_to_a_user_who_is_gone_is_an_error() -> anyhow::Result<()> {
        let session = test_session("Alice", Access::all());
        let state = Arc::<SharedState>::default();

        let request = request(
            Opcode::SendInstantMsg,
            1,
            vec![
                Field::u16(FieldId::UserID, 42),
                Field::string(FieldId::Data, "hi"),
            ],
        )?;
        let replies = session.on_send_instant_msg(&request, &state).await;

        assert_eq!(
            replies.err().context("the call succeeded")?,
            "Couldn't send your message because the client is not connected to this server."
        );
        Ok(())
    }

    #[tokio::test]
    async fn msg_allowed_via_access_extra_msg_without_send_message() -> anyhow::Result<()> {
        let mut session = test_session("Alice", Access::empty());
        session.access_extra.insert(AccessExtra::MSG_OVERRIDE);
        let state = Arc::<SharedState>::default();
        let mut target_rx = state.register_recipient(42).await;
        state.insert_user(test_user(42, "Bob")).await;

        let request = request(
            Opcode::SendInstantMsg,
            1,
            vec![
                Field::u16(FieldId::UserID, 42),
                Field::string(FieldId::Data, "hi there"),
            ],
        )?;
        let replies = session.on_send_instant_msg(&request, &state).await;
        let replies = replies.map_err(anyhow::Error::msg)?;
        assert!(!replies[0].is_error());
        assert!(target_rx.try_recv().is_ok());
        Ok(())
    }

    #[tokio::test]
    async fn msg_denied_without_send_message_or_access_extra_msg() -> anyhow::Result<()> {
        let mut session = test_session("Alice", Access::empty());
        session.access_extra.remove(AccessExtra::MSG_OVERRIDE);
        let state = Arc::<SharedState>::default();

        let request = request(
            Opcode::SendInstantMsg,
            1,
            vec![
                Field::u16(FieldId::UserID, 42),
                Field::string(FieldId::Data, "hi there"),
            ],
        )?;
        let replies = session.on_send_instant_msg(&request, &state).await;
        assert!(replies.is_err());
        Ok(())
    }

    #[tokio::test]
    async fn user_broadcast_is_cut_and_an_empty_one_is_not_sent() -> anyhow::Result<()> {
        let encoding = text_encoding::DEFAULT;
        let session = test_session("Alice", Access::all());
        let state = Arc::<SharedState>::default();
        let mut rx = state.register_recipient(2).await;
        let broadcast = |data: String| {
            request(
                Opcode::UserBroadcast,
                1,
                vec![Field::string(FieldId::Data, data)],
            )
        };

        let message = broadcast("b".repeat(5000))?;
        session
            .on_user_broadcast(&message, &state)
            .await
            .map_err(anyhow::Error::msg)?;
        let sent = rx
            .try_recv()
            .ok()
            .and_then(RecipientMessage::into_request)
            .context("expected a UserBroadcast request")?;
        assert_eq!(
            sent.received(encoding)?
                .string(FieldId::Data)
                .context("no Data field")?
                .len(),
            state
                .policy()
                .text_limits()
                .message
                .context("no limit is set")?
        );

        let empty = broadcast(String::new())?;
        let replies = session.on_user_broadcast(&empty, &state).await;
        let replies = replies.map_err(anyhow::Error::msg)?;
        assert!(!replies[0].is_error());
        assert!(rx.try_recv().is_err());
        Ok(())
    }

    #[tokio::test]
    async fn user_broadcast_reaches_recipients_with_different_encodings() -> anyhow::Result<()> {
        let sjis = hotline_proto::text_encoding::Encoding::from_label("shift-jis")
            .map_err(anyhow::Error::msg)?;
        let utf8 = hotline_proto::text_encoding::Encoding::from_label("utf-8")
            .map_err(anyhow::Error::msg)?;
        let konnichiwa = "\u{3053}\u{3093}\u{306b}\u{3061}\u{306f}";
        let session = test_session("Alice", Access::all());
        session.encoding.set(utf8);
        let state = Arc::<SharedState>::default();
        let mut sjis_rx = state.register_recipient(2).await;
        let mut utf8_rx = state.register_recipient(3).await;

        let request = Transaction::request(
            Opcode::UserBroadcast,
            vec![Field::string(FieldId::Data, konnichiwa)],
        )
        .received(utf8)?;
        session
            .on_user_broadcast(&request, &state)
            .await
            .map_err(anyhow::Error::msg)?;

        let next = |rx: &mut crate::state::Inbox| {
            rx.try_recv()
                .ok()
                .and_then(RecipientMessage::into_request)
                .context("expected a UserBroadcast request")
        };
        let to_sjis = next(&mut sjis_rx)?;
        let to_utf8 = next(&mut utf8_rx)?;
        assert_eq!(to_sjis, to_utf8);

        let sjis_data = to_sjis.received(sjis)?;
        let utf8_data = to_utf8.received(utf8)?;
        let bytes = |tx: &Transaction<IncomingRequest>| -> anyhow::Result<Vec<u8>> {
            Ok(tx
                .field(FieldId::Data)
                .context("no Data field")?
                .as_bytes()
                .to_vec())
        };
        assert_ne!(bytes(&sjis_data)?, bytes(&utf8_data)?);
        assert_eq!(sjis_data.string(FieldId::Data).as_deref(), Some(konnichiwa));
        assert_eq!(utf8_data.string(FieldId::Data).as_deref(), Some(konnichiwa));
        Ok(())
    }

    #[tokio::test]
    async fn message_broadcast_reaches_everyone_except_sender() -> anyhow::Result<()> {
        let encoding = text_encoding::DEFAULT;
        let session = test_session("Alice", Access::all());
        let state = Arc::<SharedState>::default();
        let mut sender_rx = state.register_recipient(session.user_id).await;
        let mut rx = state.register_recipient(2).await;

        let request = request(
            Opcode::UserBroadcast,
            1,
            vec![Field::string(FieldId::Data, "server going down")],
        )?;
        let replies = session.on_user_broadcast(&request, &state).await;
        let replies = replies.map_err(anyhow::Error::msg)?;
        assert!(!replies[0].is_error());

        let sent = rx
            .try_recv()
            .ok()
            .and_then(RecipientMessage::into_request)
            .context("expected a UserBroadcast request")?;
        assert_eq!(sent.opcode(), Opcode::UserBroadcast);
        assert_eq!(
            sent.received(encoding)?
                .field(FieldId::Data)
                .context("no Data field")?
                .as_string(),
            "server going down"
        );

        assert!(sender_rx.try_recv().is_err());
        Ok(())
    }

    #[tokio::test]
    async fn message_broadcast_denied_without_privilege() -> anyhow::Result<()> {
        let session = test_session("Alice", Access::default());
        let state = Arc::<SharedState>::default();

        let request = request(
            Opcode::UserBroadcast,
            1,
            vec![Field::string(FieldId::Data, "hi")],
        )?;
        let replies = session.on_user_broadcast(&request, &state).await;
        assert!(replies.is_err());
        Ok(())
    }
}
