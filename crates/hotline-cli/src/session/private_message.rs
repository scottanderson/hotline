//! The private messages that wait to show.

use hotline_proto::types::MsgOption;
use hotline_proto::{Field, FieldId, IncomingRequest, Transaction};

use super::ClientSession;

/// The most private messages that wait to show.
const MAX_MESSAGES: usize = 100;

/// A private message that waits to show.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrivateMessage {
    pub user_id: u16,
    /// The name of the user who sent it.
    pub from: Box<str>,
    /// The text, with `\r` between lines.
    pub text: Box<str>,
    /// The text of the message that this one answers, if any.
    pub quote: Option<Box<str>>,
    /// `false` for an automatic response or a refusal, which takes no
    /// reply.
    pub reply: bool,
}

impl ClientSession {
    /// Keep `text`, the [`myTran_ServerMsg`] (104) `tx` from the user
    /// `from`, to show it. Keep none with no user ID, and none past
    /// [`MAX_MESSAGES`].
    ///
    /// [`myTran_ServerMsg`]: hotline_proto::Opcode::ServerMsg
    pub(super) fn queue_message(
        &mut self,
        tx: &Transaction<IncomingRequest>,
        from: String,
        text: String,
    ) {
        let user_id = tx.field(FieldId::UserID).map_or(0, Field::as_u16);
        if user_id == 0 || self.messages.len() >= MAX_MESSAGES {
            return;
        }
        let options = tx.field(FieldId::Options).map(Field::as_u16);
        self.messages.push_back(PrivateMessage {
            user_id,
            from: from.into_boxed_str(),
            text: text.into_boxed_str(),
            quote: tx
                .string(FieldId::QuotingMsg)
                .filter(|quote| !quote.is_empty())
                .map(String::into_boxed_str),
            reply: !matches!(
                options.map(MsgOption::from),
                Some(
                    MsgOption::RefuseMessage | MsgOption::RefuseChat | MsgOption::AutomaticResponse
                )
            ),
        });
    }
}

#[cfg(test)]
mod tests {
    use anyhow::Context;
    use hotline_proto::Opcode;
    use hotline_proto::text_encoding::EncodingHandle;

    use super::*;
    use crate::session::test_support;

    fn server_msg(
        options: u16,
        quote: Option<&str>,
    ) -> hotline_proto::Result<Transaction<IncomingRequest>> {
        let mut fields = vec![
            Field::u16(FieldId::UserID, 3),
            Field::string(FieldId::UserName, "Alice"),
            Field::string(FieldId::Data, "hi\rthere"),
            Field::u16(FieldId::Options, options),
        ];
        fields.extend(quote.map(|quote| Field::string(FieldId::QuotingMsg, quote.to_owned())));
        test_support::request(Opcode::ServerMsg, fields)
    }

    #[test]
    fn server_msg_waits_to_show_and_writes_a_chat_line() -> anyhow::Result<()> {
        let mut session = ClientSession::new("me", 0, EncodingHandle::default());
        let event = server_msg(1, Some("lunch?"))?;
        let _ = session.apply_server_event(&event);
        assert_eq!(
            session.messages.pop_front(),
            Some(PrivateMessage {
                user_id: 3,
                from: "Alice".into(),
                text: "hi\rthere".into(),
                quote: Some("lunch?".into()),
                reply: true,
            })
        );
        assert!(
            session
                .lines
                .iter()
                .any(|line| line.text.starts_with("[PM] Alice: hi"))
        );
        Ok(())
    }

    #[test]
    fn server_msg_takes_no_reply_when_it_is_automatic_or_a_refusal() -> anyhow::Result<()> {
        let mut session = ClientSession::new("me", 0, EncodingHandle::default());
        for options in [2, 3, 4] {
            let event = server_msg(options, None)?;
            let _ = session.apply_server_event(&event);
        }
        assert!(session.messages.iter().all(|message| !message.reply));
        Ok(())
    }

    #[test]
    fn server_msg_takes_a_reply_for_an_unknown_option() -> anyhow::Result<()> {
        let mut session = ClientSession::new("me", 0, EncodingHandle::default());
        let event = server_msg(0, Some(""))?;
        let _ = session.apply_server_event(&event);
        let message = session.messages.pop_front().context("missing")?;
        assert_eq!((message.reply, message.quote), (true, None));
        Ok(())
    }

    #[test]
    fn server_msg_without_a_user_id_writes_only_the_chat_line() -> anyhow::Result<()> {
        let mut session = ClientSession::new("me", 0, EncodingHandle::default());
        let message = test_support::request(
            Opcode::ServerMsg,
            vec![
                Field::string(FieldId::UserName, "Alice"),
                Field::string(FieldId::Data, "hi"),
            ],
        )?;
        let _ = session.apply_server_event(&message);
        assert!(session.messages.is_empty());
        assert!(
            session
                .lines
                .iter()
                .any(|line| &*line.text == "[PM] Alice: hi")
        );
        Ok(())
    }

    #[test]
    fn server_msg_keeps_no_more_than_the_limit() -> anyhow::Result<()> {
        let mut session = ClientSession::new("me", 0, EncodingHandle::default());
        for _ in 0..=MAX_MESSAGES {
            let event = server_msg(1, None)?;
            let _ = session.apply_server_event(&event);
        }
        assert_eq!(session.messages.len(), MAX_MESSAGES);
        Ok(())
    }
}
