use num_enum::{FromPrimitive, IntoPrimitive};

/// [`myField_Options`] (113) values on
/// [`myTran_SendInstantMsg`] (108)/[`myTran_ServerMsg`] (104): which kind of
/// instant message this is, or which kind of bounce a
/// refusal/automatic-response reply carries.
///
/// [`myField_Options`]: crate::FieldId::Options
/// [`myTran_SendInstantMsg`]: crate::Opcode::SendInstantMsg
/// [`myTran_ServerMsg`]: crate::Opcode::ServerMsg
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq, FromPrimitive, IntoPrimitive)]
#[repr(u16)]
pub enum MsgOption {
    /// A message that a user typed.
    UserMessage = 1,
    /// The bounce of a message to a user who refuses messages.
    RefuseMessage = 2,
    /// The bounce of a chat invite to a user who refuses chats.
    RefuseChat = 3,
    /// The automatic response of the receiver.
    AutomaticResponse = 4,

    /// Not recognized by this build.
    #[num_enum(catch_all)]
    Unknown(u16),
}
