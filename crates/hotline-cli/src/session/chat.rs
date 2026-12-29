//! Private chat rooms.

use hotline_client::JoinedChat;
use hotline_proto::text_encoding;
use hotline_proto::{FieldId, IncomingRequest, Transaction};

use super::{ChatInvite, ChatRoom, ClientSession, Pending, display_text};
use crate::line::LineKind;
use crate::tasks::Task;

/// The most invitations that wait for an answer.
const MAX_INVITES: usize = 16;

impl ClientSession {
    /// The room `chat_id`, if this client is in it.
    pub(crate) fn room(&self, chat_id: u32) -> Option<&ChatRoom> {
        self.rooms.iter().find(|room| room.id == chat_id)
    }

    fn room_mut(&mut self, chat_id: u32) -> Option<&mut ChatRoom> {
        self.rooms.iter_mut().find(|room| room.id == chat_id)
    }

    /// A request's [`myField_ChatID`] (114), if it names a room this client is in.
    ///
    /// [`myField_ChatID`]: hotline_proto::FieldId::ChatID
    fn request_room(&mut self, tx: &Transaction<IncomingRequest>) -> Option<&mut ChatRoom> {
        let chat_id = tx.u32(FieldId::ChatID)?;
        self.room_mut(chat_id)
    }

    /// [`myTran_ChatMsg`] (106) with a [`myField_ChatID`] (114): one room's chat.
    /// Ignores a room this client is not in.
    ///
    /// [`myTran_ChatMsg`]: hotline_proto::Opcode::ChatMsg
    /// [`myField_ChatID`]: hotline_proto::FieldId::ChatID
    pub(super) fn room_chat_msg(&mut self, tx: &Transaction<IncomingRequest>) {
        let text = tx.string(FieldId::Data).unwrap_or_default();
        let Some(room) = self.request_room(tx) else {
            return;
        };
        for line in display_text(&text).split('\r') {
            room.push(line, LineKind::Chat);
        }
    }

    /// [`myTran_InviteToChat`] (113): an invitation to a room. Ignores a
    /// second invitation to a waiting room, and any past [`MAX_INVITES`].
    ///
    /// [`myTran_InviteToChat`]: hotline_proto::Opcode::InviteToChat
    pub(super) fn apply_invite_to_chat(&mut self, tx: &Transaction<IncomingRequest>) {
        let Some(chat_id) = tx.u32(FieldId::ChatID) else {
            return;
        };
        if self.invites.len() >= MAX_INVITES
            || self.invites.iter().any(|invite| invite.chat_id == chat_id)
        {
            return;
        }
        let from = tx
            .string(FieldId::UserName)
            .unwrap_or_else(|| "someone".to_string());
        self.push(
            format!("{from} invited you to a private chat"),
            LineKind::System,
        );
        self.invites.push_back(ChatInvite {
            chat_id,
            from: from.into(),
        });
    }

    /// [`myTran_NotifyChatChangeUser`] (117): a user joined a room or changed.
    ///
    /// [`myTran_NotifyChatChangeUser`]: hotline_proto::Opcode::NotifyChatChangeUser
    pub(super) fn apply_notify_chat_change_user(&mut self, tx: &Transaction<IncomingRequest>) {
        let Some(user) = tx.user_entry() else {
            return;
        };
        let Some(room) = self.request_room(tx) else {
            return;
        };
        match room.users.iter_mut().find(|u| u.user_id == user.user_id) {
            Some(known) => *known = user,
            None => {
                room.push(format!("{} joined", user.name), LineKind::System);
                room.users.push(user);
            }
        }
    }

    /// [`myTran_NotifyChatDeleteUser`] (118): a user left a room.
    ///
    /// [`myTran_NotifyChatDeleteUser`]: hotline_proto::Opcode::NotifyChatDeleteUser
    pub(super) fn apply_notify_chat_delete_user(&mut self, tx: &Transaction<IncomingRequest>) {
        let Some(user_id) = tx.u16(FieldId::UserID) else {
            return;
        };
        let Some(room) = self.request_room(tx) else {
            return;
        };
        if let Some(pos) = room.users.iter().position(|u| u.user_id == user_id) {
            let user = room.users.remove(pos);
            room.push(format!("{} left", user.name), LineKind::System);
        }
    }

    /// [`myTran_NotifyChatSubject`] (119): a room's new subject, or its new
    /// password. A request with neither of them clears the subject.
    ///
    /// [`myTran_NotifyChatSubject`]: hotline_proto::Opcode::NotifyChatSubject
    pub(super) fn apply_notify_chat_subject(&mut self, tx: &Transaction<IncomingRequest>) {
        let subject = tx.string(FieldId::ChatSubject);
        let password = tx.string(FieldId::UserPassword);
        let Some(room) = self.request_room(tx) else {
            return;
        };
        // A request with only a password keeps the subject.
        if password.is_none() || subject.as_ref().is_some_and(|s| **s != *room.subject) {
            let subject = subject.unwrap_or_default();
            room.push(format!("subject: {subject}"), LineKind::System);
            room.subject = subject.into();
        }
        if let Some(password) = password {
            room.push(format!("password: {password}"), LineKind::System);
        }
    }

    /// Open a new room with `user_id`, [`myTran_InviteNewChat`] (112).
    /// Returns the room's ID.
    ///
    /// [`myTran_InviteNewChat`]: hotline_proto::Opcode::InviteNewChat
    pub(crate) fn invite_new_chat(&self, user_id: u16) -> Pending<Option<u32>> {
        let client = self.client();
        Pending::report(
            Task::change("Opening private chat..."),
            "failed to open a chat",
            async move { client?.invite_new_chat(user_id).await },
            |session: &mut Self, joined| Some(session.add_room(joined)),
        )
    }

    /// Invite `user_id` to the room `chat_id`, [`myTran_InviteToChat`] (113).
    ///
    /// [`myTran_InviteToChat`]: hotline_proto::Opcode::InviteToChat
    pub(crate) fn invite_to_chat(&self, chat_id: u32, user_id: u16) -> Pending<()> {
        let client = self.client();
        let name = self.user_name(user_id);
        let reply = async move { client?.invite_to_chat(chat_id, user_id).await };
        Pending::wait(None, reply).map(move |session, sent| {
            let Some(room) = session.room_mut(chat_id) else {
                return;
            };
            match sent {
                Ok(()) => room.push(format!("invited {name}"), LineKind::System),
                Err(e) => room.push(format!("failed to invite {name}: {e}"), LineKind::Error),
            }
        })
    }

    /// Join the room `chat_id`, [`myTran_JoinChat`] (115). Returns the room's ID.
    ///
    /// [`myTran_JoinChat`]: hotline_proto::Opcode::JoinChat
    pub(crate) fn join_chat(&self, chat_id: u32) -> Pending<Option<u32>> {
        let client = self.client();
        Pending::report(
            Task::change("Joining private chat..."),
            "failed to join the chat",
            async move { client?.join_chat(chat_id).await },
            |session: &mut Self, joined| Some(session.add_room(joined)),
        )
    }

    fn add_room(&mut self, joined: JoinedChat) -> u32 {
        let id = joined.id;
        self.rooms.retain(|room| room.id != id);
        self.rooms.push(joined.into());
        id
    }

    /// Decline the invitation to the room `chat_id`,
    /// [`myTran_RejectChatInvite`] (114).
    ///
    /// [`myTran_RejectChatInvite`]: hotline_proto::Opcode::RejectChatInvite
    pub(crate) fn reject_chat_invite(&self, chat_id: u32) -> Pending<()> {
        let client = self.client();
        Pending::report(
            None,
            "failed to decline",
            async move { client?.reject_chat_invite(chat_id).await },
            |_, ()| {},
        )
    }

    /// Leave the room `chat_id`, [`myTran_LeaveChat`] (116).
    ///
    /// [`myTran_LeaveChat`]: hotline_proto::Opcode::LeaveChat
    pub(crate) fn leave_chat(&mut self, chat_id: u32) -> Pending<()> {
        self.rooms.retain(|room| room.id != chat_id);
        let client = self.client();
        Pending::report(
            None,
            "failed to leave the chat",
            async move { client?.leave_chat(chat_id).await },
            |_, ()| {},
        )
    }

    /// Set the subject of the room `chat_id`, [`myTran_SetChatSubject`] (120).
    ///
    /// [`myTran_SetChatSubject`]: hotline_proto::Opcode::SetChatSubject
    pub(crate) fn set_chat_subject(&self, chat_id: u32, subject: &str) -> Pending<()> {
        let client = self.client();
        let subject = subject.to_owned();
        let reply = async move { client?.set_chat_subject(chat_id, &subject).await };
        Pending::wait(None, reply).map(move |session, sent| {
            if let Err(e) = sent
                && let Some(room) = session.room_mut(chat_id)
            {
                room.push(format!("failed to set the subject: {e}"), LineKind::Error);
            }
        })
    }

    /// Send `line` to the room `chat_id`.
    pub(crate) fn send_room_chat(&self, chat_id: u32, line: &str) -> Pending<()> {
        let client = self.client();
        let line = text_encoding::to_wire_lines(line);
        let reply = async move { client?.send_room_chat(chat_id, &line).await };
        Pending::wait(None, reply).map(move |session, sent| {
            if let Err(e) = sent
                && let Some(room) = session.room_mut(chat_id)
            {
                room.push(format!("failed to send: {e}"), LineKind::Error);
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use anyhow::Context;
    use hotline_proto::Field;
    use hotline_proto::Opcode;
    use hotline_proto::text_encoding::EncodingHandle;
    use hotline_proto::types::{UserFlags, UserNameWithInfo};

    use super::*;
    use crate::line::Scrollback;
    use crate::session::test_support;

    fn session_in_room(chat_id: u32) -> ClientSession {
        let mut session = ClientSession::new("me", 0, EncodingHandle::default());
        session.rooms.push(ChatRoom {
            id: chat_id,
            subject: "".into(),
            users: vec![UserNameWithInfo {
                user_id: 1,
                icon: 0,
                flags: UserFlags::empty(),
                name: "me".into(),
            }],
            lines: Scrollback::default(),
        });
        session
    }

    fn room_request(
        opcode: Opcode,
        chat_id: u32,
        mut fields: Vec<Field>,
    ) -> hotline_proto::Result<Transaction<IncomingRequest>> {
        fields.push(Field::u32(FieldId::ChatID, chat_id));
        test_support::request(opcode, fields)
    }

    #[test]
    fn invite_to_chat_queues_one_invitation_per_room() -> anyhow::Result<()> {
        let mut session = ClientSession::new("me", 0, EncodingHandle::default());
        let invite = |chat_id| {
            test_support::request(
                Opcode::InviteToChat,
                vec![
                    Field::u32(FieldId::ChatID, chat_id),
                    Field::string(FieldId::UserName, "Alice"),
                ],
            )
        };
        let event = invite(7)?;
        let _ = session.apply_server_event(&event);
        let _ = session.apply_server_event(&event);
        assert_eq!(session.invites.len(), 1);

        for chat_id in 0..100 {
            let event = invite(chat_id)?;
            let _ = session.apply_server_event(&event);
        }
        assert_eq!(session.invites.len(), MAX_INVITES);
        Ok(())
    }

    #[test]
    fn chat_msg_with_a_chat_id_goes_to_the_room() -> anyhow::Result<()> {
        let mut session = session_in_room(7);
        let before = session.lines.len();
        let msg = room_request(
            Opcode::ChatMsg,
            7,
            vec![Field::string(FieldId::Data, "\rAlice: hi")],
        )?;
        let _ = session.apply_server_event(&msg);
        assert_eq!(session.lines.len(), before);
        assert_eq!(&*session.rooms[0].lines[0].text, "Alice: hi");
        Ok(())
    }

    #[test]
    fn chat_msg_and_notify_chat_subject_ignore_an_unknown_room() -> anyhow::Result<()> {
        let mut session = session_in_room(7);
        let before = session.lines.len();
        let msg = vec![Field::string(FieldId::Data, "\rAlice: hi")];
        let event = room_request(Opcode::ChatMsg, 8, msg)?;
        let _ = session.apply_server_event(&event);
        let subject = vec![Field::string(FieldId::ChatSubject, "Plans")];
        let event = room_request(Opcode::NotifyChatSubject, 8, subject)?;
        let _ = session.apply_server_event(&event);
        assert_eq!(session.lines.len(), before);
        assert!(session.rooms[0].lines.is_empty());
        Ok(())
    }

    #[test]
    fn chat_msg_with_chat_id_0_goes_to_the_public_chat() -> anyhow::Result<()> {
        let mut session = session_in_room(7);
        let msg = vec![Field::string(FieldId::Data, "\rAlice: hi")];
        let event = room_request(Opcode::ChatMsg, 0, msg)?;
        let _ = session.apply_server_event(&event);
        assert_eq!(&*session.lines[0].text, "Alice: hi");
        Ok(())
    }

    /// A [`myTran_NotifyChatChangeUser`] (117) that adds Alice to room 7.
    ///
    /// [`myTran_NotifyChatChangeUser`]: hotline_proto::Opcode::NotifyChatChangeUser
    fn alice_joins() -> hotline_proto::Result<Transaction<IncomingRequest>> {
        room_request(
            Opcode::NotifyChatChangeUser,
            7,
            vec![
                Field::u16(FieldId::UserID, 2),
                Field::string(FieldId::UserName, "Alice"),
            ],
        )
    }

    #[test]
    fn notify_chat_change_user_adds_the_member() -> anyhow::Result<()> {
        let mut session = session_in_room(7);
        let event = alice_joins()?;
        let _ = session.apply_server_event(&event);
        assert_eq!(session.rooms[0].users.len(), 2);
        let texts: Vec<_> = session.rooms[0].lines.iter().map(|l| &*l.text).collect();
        assert_eq!(texts, ["Alice joined"]);
        Ok(())
    }

    #[test]
    fn notify_chat_delete_user_removes_the_member() -> anyhow::Result<()> {
        let mut session = session_in_room(7);
        let event = alice_joins()?;
        let _ = session.apply_server_event(&event);
        let leave = room_request(
            Opcode::NotifyChatDeleteUser,
            7,
            vec![Field::u16(FieldId::UserID, 2)],
        )?;
        let _ = session.apply_server_event(&leave);
        assert_eq!(session.rooms[0].users.len(), 1);
        let texts: Vec<_> = session.rooms[0].lines.iter().map(|l| &*l.text).collect();
        assert_eq!(texts, ["Alice joined", "Alice left"]);
        Ok(())
    }

    #[test]
    fn notify_chat_subject_renames_the_room() -> anyhow::Result<()> {
        let mut session = session_in_room(7);
        assert_eq!(session.rooms[0].label(), "Chat 7");
        let subject = room_request(
            Opcode::NotifyChatSubject,
            7,
            vec![Field::string(FieldId::ChatSubject, "plans")],
        )?;
        let _ = session.apply_server_event(&subject);
        assert_eq!(session.rooms[0].label(), "plans");
        Ok(())
    }

    #[test]
    fn notify_chat_subject_without_a_subject_clears_it() -> anyhow::Result<()> {
        let mut session = session_in_room(7);
        session.rooms[0].subject = "plans".into();
        let password = vec![Field::string(FieldId::UserPassword, "secret")];
        let event = room_request(Opcode::NotifyChatSubject, 7, password)?;
        let _ = session.apply_server_event(&event);
        assert_eq!(session.rooms[0].label(), "plans");
        let event = room_request(Opcode::NotifyChatSubject, 7, vec![])?;
        let _ = session.apply_server_event(&event);
        assert_eq!(session.rooms[0].label(), "Chat 7");
        Ok(())
    }

    #[test]
    fn notify_chat_subject_shows_the_password_and_only_a_new_subject() -> anyhow::Result<()> {
        let mut session = session_in_room(7);
        session.rooms[0].subject = "plans".into();
        for subject in ["plans", "maps"] {
            let fields = vec![
                Field::string(FieldId::ChatSubject, subject),
                Field::string(FieldId::UserPassword, "secret"),
            ];
            let event = room_request(Opcode::NotifyChatSubject, 7, fields)?;
            let _ = session.apply_server_event(&event);
        }
        let lines: Vec<_> = session.rooms[0].lines.iter().map(|l| &*l.text).collect();
        assert_eq!(
            lines,
            ["password: secret", "subject: maps", "password: secret"]
        );
        assert_eq!(session.rooms[0].label(), "maps");
        Ok(())
    }

    #[tokio::test]
    async fn join_chat_adds_the_room_and_leave_chat_removes_it() -> anyhow::Result<()> {
        let addr = test_support::start_server(hotline_server::Providers::default()).await?;
        let (alice, _alice_events) = test_support::join_admin(addr, "alice").await?;
        let (bob, mut bob_events) = test_support::join_admin(addr, "bob").await?;
        let users = alice.get_user_name_list().await?;
        let bob_id = users
            .iter()
            .find(|u| &*u.name == "bob")
            .context("nothing matches")?
            .user_id;

        let mut alice_session = ClientSession::new("alice", 0, alice.encoding());
        alice_session.client = Some(alice);
        let chat_id = alice_session
            .invite_new_chat(bob_id)
            .finish(&mut alice_session)
            .await
            .context("the request failed")?;

        let invite = test_support::next_request(&mut bob_events, Opcode::InviteToChat).await?;
        let mut bob_session = ClientSession::new("bob", 0, bob.encoding());
        bob_session.client = Some(bob);
        let _ = bob_session.apply_server_event(&invite);
        let invite = bob_session
            .invites
            .pop_front()
            .context("the queue is empty")?;
        assert_eq!(invite.chat_id, chat_id);

        bob_session
            .join_chat(chat_id)
            .finish(&mut bob_session)
            .await
            .context("the request failed")?;
        assert_eq!(
            bob_session
                .room(chat_id)
                .context("no room has this ID")?
                .users
                .len(),
            2
        );

        bob_session
            .leave_chat(chat_id)
            .finish(&mut bob_session)
            .await;
        assert!(bob_session.room(chat_id).is_none());
        Ok(())
    }
}
