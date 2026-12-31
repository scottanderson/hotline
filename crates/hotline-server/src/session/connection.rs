//! The per-connection `Session`: handshake, run loop, and dispatch.

use std::borrow::Cow;
use std::net::SocketAddr;
use std::ops::ControlFlow;
use std::pin::Pin;
use std::sync::Arc;
use std::time::{Duration, Instant};

use futures::stream::{SplitSink, SplitStream};
use futures::{SinkExt, Stream, StreamExt};
use hotline_codec::{CodecError, Server, TransactionCodec};
use hotline_proto::FieldId;
use hotline_proto::consts::Access;
use hotline_proto::text_encoding::{Encoding, EncodingHandle};
use hotline_proto::types::{UserChangeOptions, UserFlags, UserNameWithInfo};
use hotline_proto::{
    ClientHandshake, Encode, Field, Incoming, IncomingRequest, Opcode, Outgoing, OutgoingRequest,
    ServerHandshake, Transaction,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::time::Sleep;
use tokio_util::codec::Framed;
use unicode_general_category::{GeneralCategory, get_general_category};

use super::accounts::ACCOUNT_DELETED;
use crate::account::AccessExtra;
use crate::activity::{Activity, ActivityEntry};
use crate::banner::BannerKind;
use crate::console::fields::parse_access_fields;
use crate::error::{Result, ServerError};
use crate::flood::{FloodDecision, FloodEvent};
use crate::server::ServerConfig;
use crate::state::{
    AccessUpdate, Connection, ConsoleUpdate, IDLE_THRESHOLD, Inbox, QUEUE_LEN, RecipientMessage,
    SharedState, UserEntry,
};
use crate::time::deadline;

/// [`myField_Options`] (113) values on [`myTran_DisconnectUser`] (110): whether the
/// kick also imposes an address ban, and for how long.
///
/// [`myField_Options`]: hotline_proto::FieldId::Options
/// [`myTran_DisconnectUser`]: hotline_proto::Opcode::DisconnectUser
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum KickBan {
    None,
    Temporary,
    Permanent,
}

impl From<u16> for KickBan {
    fn from(value: u16) -> Self {
        match value {
            1 => Self::Temporary,
            2 => Self::Permanent,
            _ => Self::None,
        }
    }
}

/// Cap on the classic news text in one [`myTran_GetMsgs`] (101) reply,
/// the most a `u16` field length allows.
///
/// [`myTran_GetMsgs`]: hotline_proto::Opcode::GetMsgs
pub(super) const MAX_FLAT_NEWS_LEN: usize = u16::MAX as usize;

/// The longest time a kicked session spends to write its queued messages
/// and the notice, and to close its side of the connection.
const KICK_WRITE_TIMEOUT: Duration = Duration::from_secs(3);

/// How long a kicked session reads and discards after its notice.
const KICK_DRAIN_TIMEOUT: Duration = Duration::from_secs(3);

/// The error reply to a request that the session does not take.
const UNKNOWN_TRANSACTION: &str = "Unknown transaction type!";

/// The replies to a request, or the text of its error reply.
pub(super) type Reply = std::result::Result<Vec<Outgoing>, Cow<'static, str>>;

/// How long a session waits for the client to close after a failed login.
const LOGIN_FAILED_WAIT: Duration = Duration::from_secs(30);

/// Reads and discards `stream` until it ends or `timeout` elapses.
async fn drain_with_timeout(mut stream: impl Stream + Unpin, timeout: Duration) {
    let _ = tokio::time::timeout(timeout, async { while stream.next().await.is_some() {} }).await;
}

/// Writes `tx` to the client. Drops it when the server ends the session
/// while the write waits.
async fn send_unless_ended(
    writer: &mut SessionWriter,
    tx: impl Into<Outgoing>,
    rx: &Inbox,
) -> Result<()> {
    tokio::select! {
        biased;
        sent = writer.send(tx.into()) => sent?,
        () = rx.ended() => {}
    }
    Ok(())
}

/// Writes `queued` and closes the write side. `false` when the client does
/// not read it in [`KICK_WRITE_TIMEOUT`].
async fn write_kick(
    writer: &mut SessionWriter,
    queued: Vec<Outgoing>,
    user_id: u16,
) -> Result<bool> {
    let write = async {
        for tx in queued {
            writer.feed(tx).await?;
        }
        writer.close().await?;
        Ok(true)
    };
    tokio::time::timeout(KICK_WRITE_TIMEOUT, write)
        .await
        .unwrap_or_else(|_| {
            tracing::debug!(user_id, "kick notice timed out");
            Ok(false)
        })
}

/// Which opcodes a session may currently send.
pub(super) enum SessionState {
    /// Before [`myTran_Login`] (107) or [`myTran_Agreed`] (121) complete login.
    ///
    /// [`myTran_Login`]: hotline_proto::Opcode::Login
    /// [`myTran_Agreed`]: hotline_proto::Opcode::Agreed
    Agreement,
    /// Login has completed.
    Joined,
    /// Login failed. The session reads no request until it closes.
    LoginFailed,
}

/// The write half of a session's framed connection.
type SessionWriter = SplitSink<Framed<TcpStream, TransactionCodec<Server>>, Outgoing>;

/// The read half of a session's framed connection.
type SessionReader = SplitStream<Framed<TcpStream, TransactionCodec<Server>>>;

/// How a session's dispatch loop ended.
enum SessionEnd {
    /// Close the connection at once.
    Closed,
    /// Write these messages, the last of them the kick notice, then drain
    /// the reader for [`KICK_DRAIN_TIMEOUT`] before closing.
    Kicked(Vec<Outgoing>),
}

/// A single client connection: handshake state plus the transaction
/// dispatch loop. Not `Clone`, one per socket.
pub struct Session {
    pub(super) user_id: u16,
    pub(super) name: Box<str>,
    /// The cleaned name the client last sent. The user name while the
    /// user holds `ANY_NAME`.
    pub(super) real_name: Box<str>,
    /// Account login this session authenticated as, empty until login.
    pub(super) login: Box<str>,
    /// The account's own registered display name, empty until login. See
    /// [`crate::state::UserEntry::account_name`].
    pub(super) account_name: Box<str>,
    /// Privileges granted at login.
    pub(super) access: Access,
    /// Server-side-only account settings; no client opcode reads or sets them.
    pub(super) access_extra: AccessExtra,
    /// Client-reported protocol version, [`myField_Vers`] (160), from
    /// login. `None` if it never sent one.
    ///
    /// [`myField_Vers`]: hotline_proto::FieldId::Vers
    pub(super) client_version: Option<u16>,
    pub(super) state: SessionState,
    /// Whether the last broadcast `UserChange` marked this session away.
    pub(super) is_away: bool,
    /// Refuses incoming private messages, set via [`myTran_SetClientUserInfo`] (304).
    ///
    /// [`myTran_SetClientUserInfo`]: hotline_proto::Opcode::SetClientUserInfo
    pub(super) refuses_pm: bool,
    /// Refuses incoming private chat invites, set via [`myTran_SetClientUserInfo`] (304).
    ///
    /// [`myTran_SetClientUserInfo`]: hotline_proto::Opcode::SetClientUserInfo
    pub(super) refuses_chat: bool,
    /// Custom automatic-response text sent to private-message senders, `None` when off.
    pub(super) automatic_response: Option<Box<str>>,
    /// Remote socket address this connection was accepted from.
    pub(super) remote_addr: SocketAddr,
    /// When this connection was accepted.
    pub(super) connected_at: Instant,
    /// This connection's active text encoding, shared with the write half's `TransactionCodec`.
    pub(super) encoding: EncodingHandle,
}

impl Session {
    /// Run the full lifecycle of one connection: handshake, then dispatch
    /// loop until the client disconnects.
    pub async fn run(
        mut stream: TcpStream,
        state: Arc<SharedState>,
        config: ServerConfig,
    ) -> Result<()> {
        let remote_addr = stream.peer_addr()?;
        let login_deadline = deadline(tokio::time::Instant::now(), config.login_timeout);
        let Ok(handshake) =
            tokio::time::timeout_at(login_deadline, Self::handshake(&mut stream)).await
        else {
            tracing::debug!(%remote_addr, "handshake timed out");
            return Ok(());
        };
        handshake?;

        let encoding = EncodingHandle::from(config.encoding);
        let codec = TransactionCodec::for_server(encoding.clone());

        let Some(Connection { user_id, mut inbox }) = state.connect().await else {
            tracing::debug!(%remote_addr, "no user ID is free");
            return Ok(());
        };
        let mut session = Session {
            user_id,
            name: format!("guest{user_id}").into(),
            real_name: Box::default(),
            // Empty until on_login succeeds.
            login: Box::default(),
            account_name: Box::default(),
            access: Access::empty(),
            access_extra: AccessExtra::default(),
            client_version: None,
            state: SessionState::Agreement,
            is_away: false,
            refuses_pm: false,
            refuses_chat: false,
            automatic_response: None,
            remote_addr,
            connected_at: Instant::now(),
            encoding,
        };

        let (mut writer, mut reader) = Framed::new(stream, codec).split();

        let outcome = Self::dispatch(
            &mut session,
            &state,
            &config,
            &mut writer,
            &mut reader,
            &mut inbox,
            login_deadline,
        )
        .await;
        // Runs on every exit from `dispatch`, including an early `?`.
        Self::leave_server(&session, &state).await;
        if let SessionEnd::Kicked(queued) = outcome? {
            let written = write_kick(&mut writer, queued, user_id).await?;
            if written {
                // Read the client's unsent requests so the close does not reset the connection.
                drain_with_timeout(&mut reader, KICK_DRAIN_TIMEOUT).await;
            }
        }
        Ok(())
    }

    /// Dispatches this connection's traffic until it ends. The caller owns
    /// the cleanup.
    async fn dispatch(
        session: &mut Session,
        state: &Arc<SharedState>,
        config: &ServerConfig,
        writer: &mut SessionWriter,
        reader: &mut SessionReader,
        rx: &mut Inbox,
        login_deadline: tokio::time::Instant,
    ) -> Result<SessionEnd> {
        let idle_sleep = tokio::time::sleep(IDLE_THRESHOLD);
        tokio::pin!(idle_sleep);
        let login_sleep = tokio::time::sleep_until(login_deadline);
        tokio::pin!(login_sleep);
        let ended = rx.ended();
        tokio::pin!(ended);

        loop {
            let flow = tokio::select! {
                frame = reader.next(), if !rx.is_ended() => {
                    session
                        .handle_frame(
                            frame,
                            idle_sleep.as_mut(),
                            login_sleep.as_mut(),
                            writer,
                            rx,
                            state,
                            config,
                        )
                        .await?
                }
                () = &mut idle_sleep, if !rx.is_ended() && session.may_go_away() => {
                    session.handle_idle(state).await
                }
                () = &mut login_sleep, if !rx.is_ended() && session.may_time_out() => {
                    session.handle_login_timeout()
                }
                () = &mut ended => ControlFlow::Break(session.take_until_kick(rx, None)),
                msg = rx.recv(), if !rx.is_ended() => {
                    session.handle_message(msg, writer, rx, state).await?
                }
            };
            match flow {
                ControlFlow::Continue(()) => {}
                ControlFlow::Break(end) => break Ok(end),
            }
        }
    }

    /// Handles a frame from the client. The end of the stream closes the
    /// session. A reply from the client answers nothing, and a session
    /// after a failed login reads no request.
    #[allow(clippy::too_many_arguments)]
    async fn handle_frame(
        &mut self,
        frame: Option<std::result::Result<Incoming, CodecError>>,
        mut idle_sleep: Pin<&mut Sleep>,
        mut login_sleep: Pin<&mut Sleep>,
        writer: &mut SessionWriter,
        rx: &mut Inbox,
        state: &Arc<SharedState>,
        config: &ServerConfig,
    ) -> Result<ControlFlow<SessionEnd>> {
        let Some(tx) = frame.transpose()? else {
            return Ok(ControlFlow::Break(SessionEnd::Closed));
        };
        let Incoming::Request(tx) = tx else {
            return Ok(ControlFlow::Continue(()));
        };
        if matches!(self.state, SessionState::LoginFailed) {
            return Ok(ControlFlow::Continue(()));
        }
        let now = tokio::time::Instant::now();
        idle_sleep.as_mut().reset(deadline(now, IDLE_THRESHOLD));
        login_sleep
            .as_mut()
            .reset(deadline(now, config.login_timeout));
        // The request gets the access that the server has now.
        while let Some(update) = rx.try_recv_update() {
            let flow = self.handle_message(Some(update), writer, rx, state).await?;
            if flow.is_break() {
                return Ok(flow);
            }
        }
        for reply in self.handle(&tx, state, config).await {
            send_unless_ended(writer, reply, rx).await?;
        }
        if matches!(self.state, SessionState::LoginFailed) {
            let now = tokio::time::Instant::now();
            login_sleep.as_mut().reset(deadline(now, LOGIN_FAILED_WAIT));
        }
        Ok(ControlFlow::Continue(()))
    }

    /// `true` when [`IDLE_THRESHOLD`] with no request marks this session away.
    const fn may_go_away(&self) -> bool {
        !self.is_away && matches!(self.state, SessionState::Joined)
    }

    /// Marks this session away after [`IDLE_THRESHOLD`] with no request.
    async fn handle_idle(&mut self, state: &SharedState) -> ControlFlow<SessionEnd> {
        self.set_away(true, state).await;
        ControlFlow::Continue(())
    }

    /// `true` when the login timer closes this session: before it joins, or
    /// after a failed login.
    const fn may_time_out(&self) -> bool {
        matches!(
            self.state,
            SessionState::Agreement | SessionState::LoginFailed
        )
    }

    /// Closes this session after `login_timeout` with no request before it
    /// joins, or after [`LOGIN_FAILED_WAIT`] after a failed login.
    fn handle_login_timeout(&self) -> ControlFlow<SessionEnd> {
        let event = match self.state {
            SessionState::LoginFailed => "closed after a failed login",
            _ => "login timed out",
        };
        tracing::debug!(user_id = self.user_id, "{event}");
        ControlFlow::Break(SessionEnd::Closed)
    }

    /// Handles a message from the server. The end of the inbox closes the
    /// session.
    async fn handle_message(
        &mut self,
        msg: Option<RecipientMessage>,
        writer: &mut SessionWriter,
        rx: &mut Inbox,
        state: &SharedState,
    ) -> Result<ControlFlow<SessionEnd>> {
        match msg {
            Some(RecipientMessage::Request(tx)) => {
                if self.may_receive(tx.opcode()) {
                    send_unless_ended(writer, tx, rx).await?;
                }
            }
            Some(RecipientMessage::Broadcast(tx)) => {
                if self.may_receive_broadcast(tx.opcode()) {
                    send_unless_ended(writer, tx, rx).await?;
                }
            }
            Some(RecipientMessage::AccessUpdate(update)) => {
                if let Some(tx) = self.apply_access_update(update, state).await {
                    send_unless_ended(writer, tx, rx).await?;
                }
            }
            Some(RecipientMessage::Console(update)) => {
                self.apply_console_update(update, state).await;
            }
            Some(RecipientMessage::AccountDeleted(login)) => {
                if !self.login.is_empty() && login == self.login {
                    let end = self.take_until_kick(rx, Some(ACCOUNT_DELETED.into()));
                    return Ok(ControlFlow::Break(end));
                }
            }
            Some(RecipientMessage::Kick(reason)) => {
                return Ok(ControlFlow::Break(self.take_until_kick(rx, Some(reason))));
            }
            None => return Ok(ControlFlow::Break(SessionEnd::Closed)),
        }
        Ok(ControlFlow::Continue(()))
    }

    /// The queued messages before a kick notice, then the notice. `kick` is
    /// a notice that the caller already took from the queue. With no notice
    /// in the next [`QUEUE_LEN`] messages, the session closes at once.
    fn take_until_kick(&self, rx: &mut Inbox, mut kick: Option<Box<str>>) -> SessionEnd {
        let mut queued = Vec::new();
        let mut messages = std::iter::from_fn(|| rx.try_recv().ok())
            .filter(|message| {
                !matches!(
                    message,
                    RecipientMessage::AccessUpdate(_)
                        | RecipientMessage::Console(_)
                        | RecipientMessage::AccountDeleted(_)
                )
            })
            .take(QUEUE_LEN);
        while kick.is_none() {
            match messages.next() {
                Some(RecipientMessage::Request(tx)) if self.may_receive(tx.opcode()) => {
                    queued.push(tx.into())
                }
                Some(RecipientMessage::Broadcast(tx))
                    if self.may_receive_broadcast(tx.opcode()) =>
                {
                    queued.push(tx.into());
                }
                Some(RecipientMessage::Kick(reason)) => kick = Some(reason),
                Some(_) => {}
                None => break,
            }
        }
        let Some(reason) = kick else {
            return SessionEnd::Closed;
        };
        let data = vec![Field::string(FieldId::Data, reason.into_string())];
        queued.push(Transaction::request(Opcode::ServerMsg, data).into());
        SessionEnd::Kicked(queued)
    }

    /// Removes a session from cross-session state and notifies other users.
    async fn leave_server(session: &Session, state: &Arc<SharedState>) {
        state.remove_recipient(session.user_id).await;
        state.remove_user(session.user_id).await;
        state.reset_flood(session.user_id).await;
        for (chat_id, remaining) in state.leave_all_chat_rooms(session.user_id).await {
            let notify = Transaction::request(
                Opcode::NotifyChatDeleteUser,
                vec![
                    Field::u32(FieldId::ChatID, chat_id),
                    Field::u16(FieldId::UserID, session.user_id),
                ],
            );
            for member in remaining {
                state.send_to(member, notify.clone()).await;
            }
        }
        let leave = Transaction::request(
            Opcode::NotifyDeleteUser,
            vec![Field::u16(FieldId::UserID, session.user_id)],
        );
        state.publish(leave).await;
    }

    /// Checks the client's opening 12 bytes as one fixed byte string;
    /// closes the connection without a reply on any mismatch.
    async fn handshake(stream: &mut TcpStream) -> Result<()> {
        let mut buf = [0u8; ClientHandshake::LEN];
        stream.read_exact(&mut buf).await?;
        if buf != ClientHandshake::default().encode() {
            return Err(ServerError::HandshakeRejected(
                "unrecognized client handshake",
            ));
        }
        stream.write_all(&ServerHandshake::OK.encode()).await?;
        Ok(())
    }

    /// Whether this session should receive a broadcast/announce request, based
    /// on its own privileges. Requests not listed here are unfiltered.
    const fn may_receive(&self, opcode: Opcode) -> bool {
        match opcode {
            Opcode::NotifyChangeUser | Opcode::NotifyDeleteUser => {
                self.access_extra.contains(AccessExtra::USER_GETLIST)
            }
            Opcode::ChatMsg => self.access.contains(Access::READ_CHAT),
            Opcode::NewMsg => self.access.contains(Access::NEWS_READ_ART),
            _ => true,
        }
    }

    /// Whether this session should receive a request sent to every session:
    /// only after login, and then as [`Self::may_receive`] says.
    const fn may_receive_broadcast(&self, opcode: Opcode) -> bool {
        matches!(self.state, SessionState::Joined) && self.may_receive(opcode)
    }

    /// Handle one request, returning zero or more transactions in reply.
    /// A request that the flood policy allows marks the user active.
    pub(super) async fn handle(
        &mut self,
        tx: &Transaction<IncomingRequest>,
        state: &Arc<SharedState>,
        config: &ServerConfig,
    ) -> Vec<Outgoing> {
        if self.flood_banned(FloodEvent::Transaction, state).await {
            return vec![];
        }
        state.touch_user(self.user_id).await;
        if self.is_away {
            self.set_away(false, state).await;
        }
        match self.state {
            SessionState::Agreement => self.handle_agreement(tx, state, config).await,
            SessionState::Joined => self.handle_joined(tx, state, config).await,
            SessionState::LoginFailed => Ok(vec![]),
        }
        .unwrap_or_else(|reason| vec![Outgoing::from(tx.reply_error(reason))])
    }

    /// `true` if `event` makes the flood policy ban and disconnect the session.
    pub(super) async fn flood_banned(&self, event: FloodEvent<'_>, state: &SharedState) -> bool {
        if self.access_extra.contains(AccessExtra::CAN_SPAM)
            || state.check_flood(self.user_id, event).await == FloodDecision::Allow
        {
            return false;
        }
        let ip = self.remote_addr.ip();
        if state.is_banned(ip).await.is_none() {
            tracing::warn!(user_id = self.user_id, %ip, "banned for flooding");
        }
        state.temp_ban(ip).await;
        state.disconnect(self.user_id).await;
        true
    }

    /// Opcodes valid before login completes. Any other opcode disconnects
    /// the client.
    async fn handle_agreement(
        &mut self,
        tx: &Transaction<IncomingRequest>,
        state: &SharedState,
        config: &ServerConfig,
    ) -> Reply {
        match tx.opcode() {
            /* 107 */ Opcode::Login => self.on_login(tx, state, config).await,
            /* 121 */ Opcode::Agreed => self.on_agreed(tx, state).await,
            other => {
                tracing::debug!(?other, "opcode before login completes; disconnecting");
                state.disconnect(self.user_id).await;
                Ok(vec![])
            }
        }
    }

    /// Opcodes valid once a session has joined.
    async fn handle_joined(
        &mut self,
        tx: &Transaction<IncomingRequest>,
        state: &Arc<SharedState>,
        config: &ServerConfig,
    ) -> Reply {
        match tx.opcode() {
            /* 101 */ Opcode::GetMsgs => self.on_get_msgs(tx, state).await,
            /* 103 */ Opcode::OldPostNews => self.on_old_post_news(tx, state).await,
            /* 105 */ Opcode::ChatSend => self.on_chat_send(tx, state, config).await,
            /* 107 */ Opcode::Login => Err(UNKNOWN_TRANSACTION)?,
            /* 108 */ Opcode::SendInstantMsg => self.on_send_instant_msg(tx, state).await,
            /* 110 */ Opcode::DisconnectUser => self.on_disconnect_user(tx, state).await,
            /* 112 */ Opcode::InviteNewChat => self.on_invite_new_chat(tx, state).await,
            /* 113 */ Opcode::InviteToChat => self.on_invite_to_chat(tx, state).await,
            /* 114 */ Opcode::RejectChatInvite => self.on_reject_chat_invite(tx, state).await,
            /* 115 */ Opcode::JoinChat => self.on_join_chat(tx, state).await,
            /* 116 */ Opcode::LeaveChat => self.on_leave_chat(tx, state).await,
            /* 120 */ Opcode::SetChatSubject => self.on_set_chat_subject(tx, state).await,
            /* 121 */ Opcode::Agreed => Err(UNKNOWN_TRANSACTION)?,
            /* 200 */ Opcode::GetFileNameList => self.on_get_file_name_list(tx, state).await,
            /* 202 */ Opcode::DownloadFile => self.on_download_file(tx, state).await,
            /* 203 */ Opcode::UploadFile => self.on_upload_file(tx, state).await,
            /* 204 */ Opcode::DeleteFile => self.on_delete_file(tx, state).await,
            /* 205 */ Opcode::NewFolder => self.on_new_folder(tx, state).await,
            /* 206 */ Opcode::GetFileInfo => self.on_get_file_info(tx, state).await,
            /* 207 */ Opcode::SetFileInfo => self.on_set_file_info(tx, state).await,
            /* 208 */ Opcode::MoveFile => self.on_move_file(tx, state).await,
            /* 209 */ Opcode::MakeFileAlias => self.on_make_file_alias(tx, state).await,
            /* 210 */ Opcode::DownloadFldr => self.on_download_fldr(tx, state).await,
            /* 212 */ Opcode::DownloadBanner => self.on_download_banner(tx, state).await,
            /* 213 */ Opcode::UploadFldr => self.on_upload_fldr(tx, state).await,
            /* 214 */ Opcode::KillDownload => self.on_kill_download(tx, state).await,
            /* 300 */ Opcode::GetUserNameList => self.on_get_user_name_list(tx, state).await,
            /* 370 */
            Opcode::GetNewsCatNameList => self.on_get_news_cat_name_list(tx, state).await,
            /* 371 */
            Opcode::GetNewsArtNameList => self.on_get_news_art_name_list(tx, state).await,
            /* 380 */ Opcode::DelNewsItem => self.on_del_news_item(tx, state).await,
            /* 381 */ Opcode::NewNewsFldr => self.on_new_news_fldr(tx, state).await,
            /* 382 */
            Opcode::NewNewsCat => self.on_new_news_cat(tx, state).await,
            /* 400 */ Opcode::GetNewsArtData => self.on_get_news_art_data(tx, state).await,
            /* 410 */
            Opcode::PostNewsArt => self.on_post_news_art(tx, state).await,
            /* 411 */
            Opcode::DelNewsArt => self.on_del_news_art(tx, state).await,
            /* 303 */
            Opcode::GetClientInfoText => self.on_get_client_info_text(tx, state).await,
            /* 304 */
            Opcode::SetClientUserInfo => self.on_set_client_user_info(tx, state).await,
            /* 348 */ Opcode::GetUserList => self.on_get_user_list(tx, state).await,
            /* 349 */ Opcode::SetUserList => self.on_set_user_list(tx, state).await,
            /* 350 */ Opcode::NewUser => self.on_new_user(tx, state).await,
            /* 351 */ Opcode::DeleteUser => self.on_delete_user(tx, state).await,
            /* 352 */ Opcode::GetUser => self.on_get_user(tx, state).await,
            /* 353 */ Opcode::SetUser => self.on_set_user(tx, state).await,
            /* 355 */ Opcode::UserBroadcast => self.on_user_broadcast(tx, state).await,
            /* 500 */ Opcode::KeepConnectionAlive => Ok(vec![tx.reply(vec![]).into()]),
            other => {
                tracing::debug!(?other, "unhandled opcode");
                Err(UNKNOWN_TRANSACTION)?
            }
        }
    }

    async fn on_login(
        &mut self,
        tx: &Transaction<IncomingRequest>,
        state: &SharedState,
        config: &ServerConfig,
    ) -> Reply {
        if let Err(reason) = state.require_not_banned(self.remote_addr.ip()).await {
            return self.reject_login(reason);
        }
        let login = tx.login();
        let password = tx.password();

        let limits = state.policy().text_limits();
        // An empty login field means "guest", same as the client omitting it.
        let login = login
            .as_deref()
            .map(|login| self.cut_text(limits.login, login))
            .filter(|s| !s.is_empty())
            .unwrap_or("guest");
        let password = password
            .as_deref()
            .map_or("", |password| self.cut_text(limits.password, password));

        // A `\r` becomes `-`, so a store does not read it as a path.
        let login = login.to_lowercase().replace('\r', "-");
        let account = state.account(&login).await;
        self.client_version = tx.client_version();
        self.access = match account {
            Some(account) if &*account.password == password => {
                self.login = login.into();
                self.account_name = account.name.clone();
                if !account.name.is_empty() {
                    self.name = account.name;
                }
                self.access_extra = account.access_extra;
                account.access
            }
            _ => return self.reject_login("Incorrect login."),
        };

        let fields = vec![
            Field::u16(FieldId::Vers, 190),
            Field::u16(FieldId::CommunityBannerID, 0),
            Field::string(FieldId::ServerName, config.server_name.to_string()),
        ];
        let mut replies = vec![Outgoing::from(tx.reply(fields))];

        // No myField_Vers (160) counts as pre-150.
        let modern = self.client_version.unwrap_or(0) >= 150;

        // A named login with an icon, or a pre-150 client, joins right away.
        let icon = tx.icon().unwrap_or(0);
        let name = tx.name();
        let named = name.as_deref().is_some_and(|name| !name.is_empty()) && icon != 0;
        let joined = named || !modern;
        if joined {
            if named {
                self.take_user_name(name.as_deref(), true, state);
            }
            let selfinfo = self.complete_join(icon, state).await;
            if named {
                self.record_activity(Activity::Connect, state).await;
            }
            replies.push(selfinfo);
        }

        let fields = if self.access.contains(Access::NO_AGREEMENT) {
            vec![Field::u16(FieldId::NoServerAgreement, 1)]
        } else if config.agreement.is_empty() {
            Vec::new()
        } else {
            vec![Field::string(FieldId::Data, config.agreement.to_string())]
        };
        replies.push(Transaction::request(Opcode::ShowAgreement, fields).into());

        Ok(replies)
    }

    /// Reply with `reason`. The login then fails.
    fn reject_login(&mut self, reason: &'static str) -> Reply {
        self.state = SessionState::LoginFailed;
        Err(reason)?
    }

    /// Complete login after the client accepts the agreement,
    /// [`myTran_Agreed`] (121), with the account read again. A missing
    /// account gets an error reply, and the login then fails.
    ///
    /// [`myTran_Agreed`]: hotline_proto::Opcode::Agreed
    async fn on_agreed(&mut self, tx: &Transaction<IncomingRequest>, state: &SharedState) -> Reply {
        let account = match state.require_account(&self.login).await {
            Ok(account) => account,
            Err(reason) => {
                self.state = SessionState::LoginFailed;
                Err(reason)?
            }
        };
        self.account_name = account.name;
        self.access = account.access;
        self.access_extra = account.access_extra;
        let icon = tx.icon().unwrap_or(0);
        self.take_user_name(tx.name().as_deref(), true, state);
        self.take_options(tx, state);
        let selfinfo = self.complete_join(icon, state).await;
        self.record_activity(Activity::Connect, state).await;
        let mut replies = vec![Outgoing::from(tx.reply(vec![])), selfinfo];
        if let Some(banner) = self.banner_request(state).await {
            replies.push(banner);
        }
        Ok(replies)
    }

    /// If a banner is configured and this client's reported version can display
    /// one ([`myField_Vers`] (160) >= 151), build the [`myTran_ServerBanner`] (122)
    /// request: [`myField_ServerBannerType`] (152), plus [`myField_ServerBannerUrl`]
    /// (153) for a URL banner. An image banner sends no URL; the client is
    /// expected to follow up with [`myTran_DownloadBanner`] (212).
    ///
    /// [`myField_Vers`]: hotline_proto::FieldId::Vers
    /// [`myField_ServerBannerType`]: hotline_proto::FieldId::ServerBannerType
    /// [`myField_ServerBannerUrl`]: hotline_proto::FieldId::ServerBannerUrl
    /// [`myTran_ServerBanner`]: hotline_proto::Opcode::ServerBanner
    /// [`myTran_DownloadBanner`]: hotline_proto::Opcode::DownloadBanner
    async fn banner_request(&self, state: &SharedState) -> Option<Outgoing> {
        if self.client_version.unwrap_or(0) < 151 {
            return None;
        }
        let kind = state.banner_kind().await?;
        let mut fields = vec![Field::bytes(
            FieldId::ServerBannerType,
            kind.type_tag().to_vec(),
        )];
        if let BannerKind::Url(url) = kind {
            fields.push(Field::string(FieldId::ServerBannerUrl, url));
        }
        Some(Transaction::request(Opcode::ServerBanner, fields).into())
    }

    /// Register name/icon, broadcast the join excluding self, mark this
    /// session `Joined`, and build its own [`myTran_UserAccess`] (354) request.
    ///
    /// [`myTran_UserAccess`]: hotline_proto::Opcode::UserAccess
    async fn complete_join(&mut self, icon: u16, state: &SharedState) -> Outgoing {
        self.state = SessionState::Joined;
        // Not echoed back to the joiner.
        self.announce_user_change(icon, state, true).await;

        let self_entry = UserNameWithInfo {
            user_id: self.user_id,
            icon,
            flags: self.user_flags(),
            name: self.name.clone(),
        };

        Outgoing::from(Transaction::request(
            Opcode::UserAccess,
            vec![
                Field::u64(FieldId::UserAccess, self.access.bits()),
                Field::bytes(
                    FieldId::UserNameWithInfo,
                    self_entry.encode(self.encoding()),
                ),
            ],
        ))
    }

    /// Report `activity` by this session to the activity log.
    pub(super) async fn record_activity(&self, activity: Activity, state: &SharedState) {
        state
            .record_activity(ActivityEntry {
                address: self.remote_addr.ip(),
                login: self.login.clone(),
                name: self.name.clone(),
                activity,
            })
            .await;
    }

    async fn on_set_client_user_info(
        &mut self,
        tx: &Transaction<IncomingRequest>,
        state: &SharedState,
    ) -> Reply {
        if self.flood_banned(FloodEvent::NameChange, state).await {
            return Ok(vec![]);
        }
        self.take_user_name(tx.name().as_deref(), false, state);
        let icon = tx.icon().unwrap_or(0);
        self.take_options(tx, state);
        // Later changes are self-inclusive, unlike the join announcement.
        self.announce_user_change(icon, state, false).await;
        Ok(Vec::new())
    }

    /// `name` cut as a user name, or `***` if it is empty.
    fn user_name(&self, name: &str, state: &SharedState) -> Box<str> {
        let name = self.cut_text(state.policy().text_limits().user_name, name);
        Box::from(if name.is_empty() { "***" } else { name })
    }

    /// Sets the user name from the name the client `sent`, with `*` for
    /// each code point that does not print. With `ANY_NAME` the user gets
    /// the sent name. Without it, the user gets the account's name
    /// `at_login`, and keeps the name after login.
    fn take_user_name(&mut self, sent: Option<&str>, at_login: bool, state: &SharedState) {
        let sent: String = sent
            .unwrap_or_default()
            .chars()
            .map(|c| if prints(c) { c } else { '*' })
            .collect();
        self.real_name = self.user_name(&sent, state);
        if self.access.contains(Access::ANY_NAME) {
            self.name = self.real_name.clone();
        } else if at_login {
            self.name = self.user_name(&self.account_name, state);
        }
    }

    /// Sets the refusal options and the automatic response from
    /// [`myField_Options`] (113) and [`myField_AutomaticResponse`] (215),
    /// cut to [`TextLimits::automatic_response`].
    ///
    /// [`myField_Options`]: hotline_proto::FieldId::Options
    /// [`myField_AutomaticResponse`]: hotline_proto::FieldId::AutomaticResponse
    /// [`TextLimits::automatic_response`]: crate::TextLimits::automatic_response
    fn take_options(&mut self, tx: &Transaction<IncomingRequest>, state: &SharedState) {
        let options = UserChangeOptions::from_bits_truncate(
            tx.field(FieldId::Options).map(Field::as_u16).unwrap_or(0),
        );
        self.refuses_pm = options.contains(UserChangeOptions::REFUSE_PM);
        self.refuses_chat = options.contains(UserChangeOptions::REFUSE_CHAT);
        self.automatic_response = options
            .contains(UserChangeOptions::AUTOMATIC_RESPONSE)
            .then(|| {
                tx.string(FieldId::AutomaticResponse)
                    .filter(|text| !text.is_empty())
                    .map_or_else(
                        || "I'm not able to respond right now. Please try later!".into(),
                        |text| {
                            self.cut_string(state.policy().text_limits().automatic_response, text)
                                .into_boxed_str()
                        },
                    )
            });
    }

    /// Register this session's current name/icon, if it has joined, and
    /// broadcast a `UserChange` request. `exclude_self` skips echoing it to
    /// the sender.
    async fn announce_user_change(&self, icon: u16, state: &SharedState, exclude_self: bool) {
        if matches!(self.state, SessionState::Joined) {
            state
                .insert_user(UserEntry {
                    user_id: self.user_id,
                    login: self.login.clone(),
                    account_name: self.account_name.clone(),
                    name: self.name.clone(),
                    icon,
                    client_version: self.client_version,
                    access: self.access,
                    access_extra: self.access_extra,
                    remote_addr: self.remote_addr,
                    connected_at: self.connected_at,
                    last_active: Instant::now(),
                    refuses_pm: self.refuses_pm,
                    refuses_chat: self.refuses_chat,
                    automatic_response: self.automatic_response.clone(),
                })
                .await;
        }

        let notify = Transaction::request(
            Opcode::NotifyChangeUser,
            vec![
                Field::u16(FieldId::UserID, self.user_id),
                Field::u16(FieldId::UserIconID, icon),
                Field::string(FieldId::UserName, self.name.to_string()),
                Field::u16(FieldId::UserFlags, self.user_flags().bits()),
            ],
        );
        if exclude_self {
            state.announce(self.user_id, notify).await;
        } else {
            state.publish(notify).await;
        }
    }

    /// Applies a live account-modify change for this session's login. Gives
    /// the [`myTran_UserAccess`] (354) request for a new access. The name becomes
    /// the client's own with `ANY_NAME`, or the account's cut to
    /// [`TextLimits::user_name`] without it. Either one can be empty.
    ///
    /// [`myTran_UserAccess`]: hotline_proto::Opcode::UserAccess
    /// [`TextLimits::user_name`]: crate::TextLimits::user_name
    pub(super) async fn apply_access_update(
        &mut self,
        update: AccessUpdate,
        state: &SharedState,
    ) -> Option<Transaction<OutgoingRequest<'static>>> {
        if self.login.is_empty() || update.login != self.login {
            return None;
        }
        let access_changed = self.access != update.access;
        if access_changed {
            self.access = update.access;
        }
        self.account_name = update.name.unwrap_or_default();
        if let Some(login) = update.renamed_to {
            self.login = login;
        }
        let name = if self.access.contains(Access::ANY_NAME) {
            self.real_name.clone()
        } else {
            self.cut_text(state.policy().text_limits().user_name, &self.account_name)
                .into()
        };
        let name_changed = name != self.name;
        self.name = name;
        if access_changed || name_changed {
            let icon = self.current_icon(state).await;
            self.announce_user_change(icon, state, false).await;
        }
        access_changed.then(|| {
            Transaction::request(
                Opcode::UserAccess,
                vec![Field::u64(FieldId::UserAccess, self.access.bits())],
            )
        })
    }

    /// Applies a console-command-driven live update (see
    /// [`crate::ChatCommandDispatcher`]) to this exact session.
    pub(super) async fn apply_console_update(
        &mut self,
        update: ConsoleUpdate,
        state: &SharedState,
    ) {
        if let Some(fields) = update.access_fields {
            // The command already refused an unknown field.
            let _ = parse_access_fields(&fields, &mut self.access, &mut self.access_extra);
        }
        if let Some(name) = update.name {
            self.name = name;
        }
        let icon = match update.icon {
            Some(icon) => icon,
            None => self.current_icon(state).await,
        };
        self.announce_user_change(icon, state, false).await;
    }

    /// This session's icon from `SharedState`, `0` if it has no entry.
    async fn current_icon(&self, state: &SharedState) -> u16 {
        state.user(self.user_id).await.map_or(0, |e| e.icon)
    }

    /// Broadcast this session's away status changing. Reads name/icon back
    /// from `SharedState`.
    async fn set_away(&mut self, away: bool, state: &SharedState) {
        self.is_away = away;
        let Some(entry) = state.user(self.user_id).await else {
            return;
        };
        state
            .publish(Transaction::request(
                Opcode::NotifyChangeUser,
                vec![
                    Field::u16(FieldId::UserID, self.user_id),
                    Field::u16(FieldId::UserIconID, entry.icon),
                    Field::string(FieldId::UserName, entry.name.into_string()),
                    Field::u16(FieldId::UserFlags, self.user_flags().bits()),
                ],
            ))
            .await;
    }

    /// This connection's active text encoding.
    pub(super) fn encoding(&self) -> Encoding {
        self.encoding.get()
    }

    /// `text` cut to `max_len` bytes at a whole character, or whole for `None`.
    pub(super) fn cut_text<'a>(&self, max_len: Option<impl Into<usize>>, text: &'a str) -> &'a str {
        max_len.map_or(text, |len| self.encoding().cut(text, len.into()))
    }

    /// `text` cut in place, as [`Self::cut_text`] cuts it.
    pub(super) fn cut_string(&self, max_len: Option<impl Into<usize>>, mut text: String) -> String {
        let len = self.cut_text(max_len, &text).len();
        text.truncate(len);
        text
    }

    /// This session's own admin and away flags, for [`myTran_NotifyChangeUser`]
    /// (301) and [`myTran_UserAccess`] (354).
    ///
    /// [`myTran_NotifyChangeUser`]: hotline_proto::Opcode::NotifyChangeUser
    /// [`myTran_UserAccess`]: hotline_proto::Opcode::UserAccess
    pub(super) fn user_flags(&self) -> UserFlags {
        let is_admin = self.access.contains(Access::DISCON_USER);
        let mut flags = UserFlags::empty();
        flags.set(UserFlags::ADMIN, is_admin);
        flags.set(UserFlags::AWAY, self.is_away);
        flags.set(
            UserFlags::ALL_PRIVS,
            self.access
                .contains(Access::all().difference(Access::NO_AGREEMENT)),
        );
        flags.set(UserFlags::NO_PRIVS, self.access.is_empty());
        flags.set(UserFlags::REFUSES_PM, self.refuses_pm);
        flags.set(UserFlags::REFUSES_CHAT, self.refuses_chat);
        flags
    }
}

/// `false` for a control or format character, a line or paragraph
/// separator, and an unassigned code point.
fn prints(c: char) -> bool {
    !matches!(
        get_general_category(c),
        GeneralCategory::Control
            | GeneralCategory::Format
            | GeneralCategory::LineSeparator
            | GeneralCategory::ParagraphSeparator
            | GeneralCategory::Unassigned
    )
}

#[cfg(test)]
mod tests {
    use anyhow::Context;
    use hotline_codec::{Client, RequestSink};
    use hotline_proto::OutgoingRequest;
    use hotline_proto::TryEncode;
    use hotline_proto::text_encoding;

    use super::*;
    use crate::account::{Account, AccountProvider, InMemoryAccountProvider};
    use crate::session::test_support::*;

    #[test]
    fn may_receive_gates_presence_pushes_on_user_getlist_not_other_traffic() {
        let mut session = test_session("Alice", Access::all());
        session.access_extra.remove(AccessExtra::USER_GETLIST);

        assert!(!session.may_receive(Opcode::NotifyChangeUser));
        assert!(!session.may_receive(Opcode::NotifyDeleteUser));
        assert!(session.may_receive(Opcode::ChatMsg));

        session.access_extra.insert(AccessExtra::USER_GETLIST);
        assert!(session.may_receive(Opcode::NotifyChangeUser));
        assert!(session.may_receive(Opcode::NotifyDeleteUser));
    }

    #[test]
    fn may_receive_gates_chat_on_read_chat() {
        let mut session = test_session("Alice", Access::all());
        session.access.remove(Access::READ_CHAT);
        assert!(!session.may_receive(Opcode::ChatMsg));

        session.access.insert(Access::READ_CHAT);
        assert!(session.may_receive(Opcode::ChatMsg));
    }

    #[test]
    fn may_receive_gates_newsfile_post_on_read_news() {
        let mut session = test_session("Alice", Access::all());
        session.access.remove(Access::NEWS_READ_ART);
        assert!(!session.may_receive(Opcode::NewMsg));

        session.access.insert(Access::NEWS_READ_ART);
        assert!(session.may_receive(Opcode::NewMsg));
    }

    #[test]
    fn may_receive_broadcast_waits_for_login() {
        let mut session = test_session("Alice", Access::all());
        session.state = SessionState::Agreement;
        assert!(!session.may_receive_broadcast(Opcode::ChatMsg));

        session.state = SessionState::Joined;
        assert!(session.may_receive_broadcast(Opcode::ChatMsg));
        session.access.remove(Access::READ_CHAT);
        assert!(!session.may_receive_broadcast(Opcode::ChatMsg));
    }

    #[tokio::test]
    async fn login_from_a_banned_address_says_why() -> anyhow::Result<()> {
        let mut session = test_session("guest1", Access::default());
        let state = Arc::<SharedState>::default();
        let ip = session.remote_addr.ip();
        let login = request(Opcode::Login, 1, vec![])?;

        state
            .ban(crate::BanRecord::new(ip, None))
            .await
            .map_err(anyhow::Error::msg)?;
        let replies = session
            .on_login(&login, &state, &ServerConfig::default())
            .await;
        assert_eq!(
            replies,
            Err("You are permanently banned on this server.".into())
        );

        let later = std::time::SystemTime::now() + Duration::from_secs(60);
        state
            .ban(crate::BanRecord::new(ip, Some(later)))
            .await
            .map_err(anyhow::Error::msg)?;
        let replies = session
            .on_login(&login, &state, &ServerConfig::default())
            .await;
        assert_eq!(
            replies,
            Err("You are temporarily banned on this server.".into())
        );
        Ok(())
    }

    #[tokio::test]
    async fn login_reply_advertises_server_version_190() -> anyhow::Result<()> {
        let mut session = test_session("guest1", Access::default());
        let state = Arc::<SharedState>::default();
        let config = ServerConfig::default();

        let login = request(Opcode::Login, 1, vec![])?;
        let replies = session.on_login(&login, &state, &config).await;
        let replies = replies.map_err(anyhow::Error::msg)?;

        assert_eq!(
            replies[0]
                .received(text_encoding::DEFAULT)?
                .field(FieldId::Vers)
                .map(Field::as_u16),
            Some(190)
        );
        Ok(())
    }

    #[tokio::test]
    async fn login_reply_sends_community_banner_id_zero() -> anyhow::Result<()> {
        let mut session = test_session("guest1", Access::default());
        let state = Arc::<SharedState>::default();
        let config = ServerConfig::default();

        let login = request(Opcode::Login, 1, vec![])?;
        let replies = session.on_login(&login, &state, &config).await;
        let replies = replies.map_err(anyhow::Error::msg)?;

        assert_eq!(
            replies[0]
                .received(text_encoding::DEFAULT)?
                .field(FieldId::CommunityBannerID)
                .map(Field::as_u16),
            Some(0)
        );
        Ok(())
    }

    #[tokio::test]
    async fn login_reply_sends_empty_server_name_when_unconfigured() -> anyhow::Result<()> {
        let encoding = text_encoding::DEFAULT;
        let mut session = test_session("guest1", Access::default());
        let state = Arc::<SharedState>::default();
        let config = ServerConfig {
            server_name: Box::default(),
            ..ServerConfig::default()
        };

        let login = request(Opcode::Login, 1, vec![])?;
        let replies = session.on_login(&login, &state, &config).await;
        let replies = replies.map_err(anyhow::Error::msg)?;

        assert_eq!(
            replies[0].received(encoding)?.string(FieldId::ServerName),
            Some(String::new())
        );
        Ok(())
    }

    #[tokio::test]
    async fn login_with_name_registers_and_broadcasts_join_immediately() -> anyhow::Result<()> {
        let encoding = text_encoding::DEFAULT;
        let mut session = test_session("guest1", Access::default());
        let state = Arc::<SharedState>::default();
        let config = ServerConfig::default();
        let mut observer = state.register_recipient(2).await;
        let mut joiner_rx = state.register_recipient(1).await;

        // `myTran_Login` (107) can carry the name and icon too.
        let login = request(
            Opcode::Login,
            1,
            vec![
                Field::string(FieldId::UserName, "Alice"),
                Field::u16(FieldId::UserIconID, 42),
            ],
        )?;
        session
            .on_login(&login, &state, &config)
            .await
            .map_err(anyhow::Error::msg)?;

        let notify = observer
            .try_recv()
            .ok()
            .and_then(RecipientMessage::into_request)
            .context("login should announce a join")?;
        assert_eq!(
            notify
                .received(encoding)?
                .string(FieldId::UserName)
                .context("no UserName field")?,
            "Alice"
        );
        assert_eq!(
            notify
                .received(encoding)?
                .field(FieldId::UserIconID)
                .map(Field::as_u16),
            Some(42)
        );
        assert!(
            joiner_rx.try_recv().is_err(),
            "the joiner itself must not receive its own join announcement"
        );

        let joiner = state.user(1).await.context("joiner should be registered")?;
        assert_eq!(&*joiner.name, "Alice");
        assert_eq!(joiner.icon, 42);
        assert!(matches!(session.state, SessionState::Joined));
        Ok(())
    }

    #[tokio::test]
    async fn login_records_the_connect() -> anyhow::Result<()> {
        let mut session = test_session("guest1", Access::default());
        let (state, log) = state_recording_activity(Default::default());
        let login = request(
            Opcode::Login,
            1,
            vec![
                Field::string(FieldId::UserName, "Alice"),
                Field::u16(FieldId::UserIconID, 42),
            ],
        )?;
        session
            .on_login(&login, &state, &ServerConfig::default())
            .await
            .map_err(anyhow::Error::msg)?;
        assert_eq!(log.activities(), [Activity::Connect]);
        Ok(())
    }

    #[tokio::test]
    async fn login_without_a_name_and_icon_records_no_connect() -> anyhow::Result<()> {
        let mut session = test_session("guest1", Access::default());
        let (state, log) = state_recording_activity(Default::default());
        let login = request(
            Opcode::Login,
            1,
            vec![Field::string(FieldId::UserName, "Alice")],
        )?;
        session
            .on_login(&login, &state, &ServerConfig::default())
            .await
            .map_err(anyhow::Error::msg)?;
        assert_eq!(log.activities(), []);
        Ok(())
    }

    #[tokio::test]
    async fn login_with_an_empty_name_defers_join_and_records_no_connect() -> anyhow::Result<()> {
        let mut session = test_session("guest1", Access::default());
        let (state, log) = state_recording_activity(Default::default());
        session.state = SessionState::Agreement;
        let login = request(
            Opcode::Login,
            1,
            vec![
                Field::u16(FieldId::Vers, 151),
                Field::string(FieldId::UserName, ""),
                Field::u16(FieldId::UserIconID, 42),
            ],
        )?;
        session
            .on_login(&login, &state, &ServerConfig::default())
            .await
            .map_err(anyhow::Error::msg)?;
        assert!(matches!(session.state, SessionState::Agreement));
        assert_eq!(log.activities(), []);
        Ok(())
    }

    #[tokio::test]
    async fn agreed_records_the_connect() -> anyhow::Result<()> {
        let mut session = test_session("guest1", Access::default());
        session.login = "guest".into();
        let (state, log) = state_recording_activity(Default::default());
        let agreed = request(Opcode::Agreed, 1, vec![])?;
        session
            .on_agreed(&agreed, &state)
            .await
            .map_err(anyhow::Error::msg)?;
        assert_eq!(log.activities(), [Activity::Connect]);
        Ok(())
    }

    #[tokio::test]
    async fn login_grants_the_matching_account_privileges() -> anyhow::Result<()> {
        let mut session = test_session("guest1", Access::empty());
        let state = Arc::<SharedState>::default();
        let config = ServerConfig::default();
        state
            .put_account(
                "alice",
                Account {
                    access_extra: AccessExtra::default(),
                    password: "hunter2".into(),
                    name: "Alice".into(),
                    access: Access::BROADCAST,
                },
            )
            .await
            .map_err(anyhow::Error::msg)?;

        let login = request(
            Opcode::Login,
            1,
            vec![
                Field::obfuscated_string(FieldId::UserLogin, "alice"),
                Field::obfuscated_string(FieldId::UserPassword, "hunter2"),
            ],
        )?;
        session
            .on_login(&login, &state, &config)
            .await
            .map_err(anyhow::Error::msg)?;

        assert_eq!(session.access, Access::BROADCAST);
        assert_eq!(&*session.name, "Alice");
        Ok(())
    }

    #[tokio::test]
    async fn login_changes_each_cr_to_a_dash() -> anyhow::Result<()> {
        let mut session = test_session("guest1", Access::empty());
        let state = Arc::<SharedState>::default();
        let config = ServerConfig::default();
        state
            .put_account(
                "a-b",
                Account {
                    access_extra: AccessExtra::default(),
                    password: "hunter2".into(),
                    name: "AB".into(),
                    access: Access::BROADCAST,
                },
            )
            .await
            .map_err(anyhow::Error::msg)?;

        let login = request(
            Opcode::Login,
            1,
            vec![
                Field::obfuscated_string(FieldId::UserLogin, "A\rB"),
                Field::obfuscated_string(FieldId::UserPassword, "hunter2"),
            ],
        )?;
        session
            .on_login(&login, &state, &config)
            .await
            .map_err(anyhow::Error::msg)?;

        assert_eq!(session.access, Access::BROADCAST);
        assert_eq!(&*session.login, "a-b");
        Ok(())
    }

    #[tokio::test]
    async fn login_matches_the_account_regardless_of_case() -> anyhow::Result<()> {
        let mut session = test_session("guest1", Access::empty());
        let state = Arc::<SharedState>::default();
        let config = ServerConfig::default();
        state
            .put_account(
                "alice",
                Account {
                    access_extra: AccessExtra::default(),
                    password: "hunter2".into(),
                    name: "Alice".into(),
                    access: Access::BROADCAST,
                },
            )
            .await
            .map_err(anyhow::Error::msg)?;

        let login = request(
            Opcode::Login,
            1,
            vec![
                Field::obfuscated_string(FieldId::UserLogin, "ALICE"),
                Field::obfuscated_string(FieldId::UserPassword, "hunter2"),
            ],
        )?;
        session
            .on_login(&login, &state, &config)
            .await
            .map_err(anyhow::Error::msg)?;

        assert_eq!(session.access, Access::BROADCAST);
        assert_eq!(&*session.login, "alice");
        Ok(())
    }

    #[tokio::test]
    async fn login_cuts_the_login_and_the_password_at_32_bytes() -> anyhow::Result<()> {
        let mut session = test_session("guest1", Access::empty());
        let state = Arc::<SharedState>::default();
        let config = ServerConfig::default();
        let account = Account {
            access_extra: AccessExtra::default(),
            password: "p".repeat(32).into(),
            name: "Alice".into(),
            access: Access::BROADCAST,
        };
        state
            .put_account("l".repeat(32), account)
            .await
            .map_err(anyhow::Error::msg)?;

        let login = request(
            Opcode::Login,
            1,
            vec![
                Field::obfuscated_string(FieldId::UserLogin, "l".repeat(40)),
                Field::obfuscated_string(FieldId::UserPassword, "p".repeat(40)),
            ],
        )?;
        session
            .on_login(&login, &state, &config)
            .await
            .map_err(anyhow::Error::msg)?;

        assert_eq!(session.access, Access::BROADCAST);
        Ok(())
    }

    #[tokio::test]
    async fn login_grants_the_account_user_getlist_setting() -> anyhow::Result<()> {
        let mut session = test_session("guest1", Access::empty());
        let state = Arc::<SharedState>::default();
        let config = ServerConfig::default();
        state
            .put_account(
                "alice",
                Account {
                    access_extra: AccessExtra::empty(),
                    password: Box::default(),
                    name: "Alice".into(),
                    access: Access::empty(),
                },
            )
            .await
            .map_err(anyhow::Error::msg)?;

        let login = request(
            Opcode::Login,
            1,
            vec![Field::obfuscated_string(FieldId::UserLogin, "alice")],
        )?;
        session
            .on_login(&login, &state, &config)
            .await
            .map_err(anyhow::Error::msg)?;

        assert!(!session.access_extra.contains(AccessExtra::USER_GETLIST));
        Ok(())
    }

    #[tokio::test]
    async fn login_with_wrong_password_fails_the_login() -> anyhow::Result<()> {
        let mut session = test_session("guest1", Access::empty());
        let state = Arc::<SharedState>::default();
        let config = ServerConfig::default();
        state
            .put_account(
                "alice",
                Account {
                    access_extra: AccessExtra::default(),
                    password: "hunter2".into(),
                    name: "Alice".into(),
                    access: Access::BROADCAST,
                },
            )
            .await
            .map_err(anyhow::Error::msg)?;
        let mut rx = state.register_recipient(session.user_id).await;

        let login = request(
            Opcode::Login,
            1,
            vec![
                Field::obfuscated_string(FieldId::UserLogin, "alice"),
                Field::obfuscated_string(FieldId::UserPassword, "wrong"),
            ],
        )?;
        let replies = session.on_login(&login, &state, &config).await;

        assert_eq!(replies, Err("Incorrect login.".into()));
        assert!(matches!(session.state, SessionState::LoginFailed));
        assert!(rx.try_recv().is_err());
        assert!(session.login.is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn agreed_without_a_stored_account_fails_the_login() -> anyhow::Result<()> {
        for login in ["", "gone"] {
            let mut session = test_session("guest1", Access::all());
            session.state = SessionState::Agreement;
            session.login = login.into();
            let state = Arc::<SharedState>::default();
            let mut own = state.register_recipient(session.user_id).await;
            let mut bystander = state.register_recipient(2).await;

            let agreed = request(
                Opcode::Agreed,
                1,
                vec![
                    Field::string(FieldId::UserName, "Alice"),
                    Field::u16(FieldId::UserIconID, 42),
                ],
            )?;
            let replies = session.on_agreed(&agreed, &state).await;

            assert_eq!(
                replies,
                Err(format!("Cannot read account “{login}”.").into())
            );
            assert!(matches!(session.state, SessionState::LoginFailed));
            assert!(bystander.try_recv().is_err());
            assert!(own.try_recv().is_err());
        }
        Ok(())
    }

    #[tokio::test]
    async fn login_with_a_nonempty_password_against_a_blank_stored_one_is_rejected()
    -> anyhow::Result<()> {
        let mut session = test_session("guest1", Access::empty());
        let state = Arc::<SharedState>::default();
        let config = ServerConfig::default();
        state
            .put_account(
                "alice",
                Account {
                    access_extra: AccessExtra::default(),
                    password: Box::default(),
                    name: "Alice".into(),
                    access: Access::BROADCAST,
                },
            )
            .await
            .map_err(anyhow::Error::msg)?;

        let login = request(
            Opcode::Login,
            1,
            vec![
                Field::obfuscated_string(FieldId::UserLogin, "alice"),
                Field::obfuscated_string(FieldId::UserPassword, "anything"),
            ],
        )?;
        let replies = session.on_login(&login, &state, &config).await;

        assert!(replies.is_err());
        Ok(())
    }

    #[tokio::test]
    async fn login_with_unknown_account_fails_the_login() -> anyhow::Result<()> {
        let mut session = test_session("guest1", Access::empty());
        let state = Arc::<SharedState>::default();
        let config = ServerConfig::default();
        let mut rx = state.register_recipient(session.user_id).await;

        let login = request(
            Opcode::Login,
            1,
            vec![Field::obfuscated_string(FieldId::UserLogin, "nobody")],
        )?;
        let replies = session.on_login(&login, &state, &config).await;

        assert_eq!(replies, Err("Incorrect login.".into()));
        assert!(matches!(session.state, SessionState::LoginFailed));
        assert!(rx.try_recv().is_err());
        Ok(())
    }

    #[tokio::test]
    async fn login_without_a_guest_account_is_rejected() -> anyhow::Result<()> {
        let mut session = test_session("guest1", Access::empty());
        let state = Arc::<SharedState>::default();
        state
            .delete_account("guest")
            .await
            .map_err(anyhow::Error::msg)?;
        let config = ServerConfig::default();
        let mut rx = state.register_recipient(session.user_id).await;

        let login = request(Opcode::Login, 1, vec![])?;
        let replies = session.on_login(&login, &state, &config).await;

        assert!(replies.is_err());
        assert!(matches!(session.state, SessionState::LoginFailed));
        assert!(rx.try_recv().is_err());
        Ok(())
    }

    #[tokio::test]
    async fn apply_access_update_takes_an_empty_name_as_is() {
        let state = Arc::<SharedState>::default();
        for access in [Access::empty(), Access::ANY_NAME] {
            let mut session = test_session("Bob", access);
            session.login = "bob".into();
            session.real_name = Box::default();
            let update = AccessUpdate {
                login: "bob".into(),
                renamed_to: None,
                access,
                name: None,
            };
            session.apply_access_update(update, &state).await;
            assert_eq!(&*session.name, "");
        }
    }

    #[tokio::test]
    async fn apply_access_update_before_the_agreement_lists_no_user() {
        let state = Arc::<SharedState>::default();
        let mut session = test_session("Bob", Access::empty());
        session.login = "bob".into();
        session.state = SessionState::Agreement;
        let update = AccessUpdate {
            login: "bob".into(),
            renamed_to: None,
            access: Access::SEND_CHAT,
            name: Some("Bob".into()),
        };

        session.apply_access_update(update, &state).await;

        assert_eq!(session.access, Access::SEND_CHAT);
        assert!(!state.has_user(session.user_id).await);
    }

    #[tokio::test]
    async fn handle_agreement_disconnects_on_any_other_opcode() -> anyhow::Result<()> {
        for opcode in [Opcode::GetUserNameList, Opcode::KeepConnectionAlive] {
            let mut session = test_session("guest1", Access::default());
            session.state = SessionState::Agreement;
            let state = Arc::<SharedState>::default();
            let config = ServerConfig::default();
            let rx = state.register_recipient(session.user_id).await;

            let tx = request(opcode, 1, vec![])?;
            assert!(session.handle(&tx, &state, &config).await.is_empty());
            assert!(rx.is_ended());
        }
        Ok(())
    }

    #[tokio::test]
    async fn handle_joined_sends_chat_request_errors_only_by_policy() -> anyhow::Result<()> {
        struct Replies;
        impl crate::ServerPolicy for Replies {
            fn error(&self, _case: crate::Silent) -> Option<std::borrow::Cow<'static, str>> {
                Some("refused".into())
            }
        }
        let mut session = test_session("Alice", Access::default());
        let config = ServerConfig::default();
        let invite = request(Opcode::InviteToChat, 1, vec![])?;
        let subject = request(Opcode::SetChatSubject, 2, vec![])?;
        let requests = [invite, subject];

        let state = Arc::<SharedState>::default();
        for request in &requests {
            assert!(session.handle(request, &state, &config).await.is_empty());
        }
        let state = state_with_policy(Replies);
        for request in &requests {
            assert!(session.handle(request, &state, &config).await[0].is_error());
        }
        Ok(())
    }

    #[tokio::test]
    async fn handle_joined_replies_to_a_second_login_with_unknown_transaction() -> anyhow::Result<()>
    {
        let mut session = test_session("Alice", Access::default());
        let state = Arc::<SharedState>::default();
        let config = ServerConfig::default();

        let login = request(Opcode::Login, 1, vec![])?;
        let replies = session.handle(&login, &state, &config).await;

        assert_eq!(error_text(&replies[0])?, "Unknown transaction type!");
        Ok(())
    }

    #[tokio::test]
    async fn handle_replies_to_a_failed_request_with_its_trans() -> anyhow::Result<()> {
        let mut session = test_session("Alice", Access::OPEN_USER);
        let state = Arc::<SharedState>::default();
        let config = ServerConfig::default();

        let get = request(
            Opcode::GetUser,
            7,
            vec![Field::string(FieldId::UserLogin, "bob")],
        )?;
        let [reply] = session
            .handle(&get, &state, &config)
            .await
            .try_into()
            .map_err(|_| anyhow::anyhow!("not one reply"))?;

        assert!(reply.is_error());
        assert_eq!(reply.received(text_encoding::DEFAULT)?.id(), 7);
        assert_eq!(error_text(&reply)?, "No account with login “bob”.");
        Ok(())
    }

    #[tokio::test]
    async fn login_without_name_defers_join_until_agreed() -> anyhow::Result<()> {
        let encoding = text_encoding::DEFAULT;
        let mut session = test_session("guest1", Access::default());
        let state = Arc::<SharedState>::default();
        let config = ServerConfig::default();
        let mut bystander = state.register_recipient(2).await;

        session.state = SessionState::Agreement;
        let login = request(Opcode::Login, 1, vec![Field::u16(FieldId::Vers, 151)])?;
        session
            .on_login(&login, &state, &config)
            .await
            .map_err(anyhow::Error::msg)?;

        assert!(bystander.try_recv().is_err());
        assert!(matches!(session.state, SessionState::Agreement));

        let agreed = request(
            Opcode::Agreed,
            2,
            vec![
                Field::string(FieldId::UserName, "Alice"),
                Field::u16(FieldId::UserIconID, 42),
            ],
        )?;
        session
            .on_agreed(&agreed, &state)
            .await
            .map_err(anyhow::Error::msg)?;

        let notify = bystander
            .try_recv()
            .ok()
            .and_then(RecipientMessage::into_request)
            .context("agreed should announce a join")?;
        assert_eq!(
            notify
                .received(encoding)?
                .string(FieldId::UserName)
                .context("no UserName field")?,
            "Alice"
        );
        assert!(matches!(session.state, SessionState::Joined));
        Ok(())
    }

    #[tokio::test]
    async fn pre_150_client_joins_immediately_without_a_name() -> anyhow::Result<()> {
        let mut session = test_session("guest1", Access::default());
        let state = Arc::<SharedState>::default();
        let config = ServerConfig::default();
        let mut bystander = state.register_recipient(2).await;

        session.state = SessionState::Agreement;
        // No Version field: counts as pre-150.
        let login = request(Opcode::Login, 1, vec![])?;
        session
            .on_login(&login, &state, &config)
            .await
            .map_err(anyhow::Error::msg)?;

        assert!(
            bystander.try_recv().is_ok(),
            "pre-150 clients join immediately even without a name"
        );
        assert!(matches!(session.state, SessionState::Joined));
        Ok(())
    }

    #[tokio::test]
    async fn modern_client_with_a_name_but_no_icon_defers_join_until_agreed() -> anyhow::Result<()>
    {
        let mut session = test_session("guest1", Access::default());
        let state = Arc::<SharedState>::default();
        let config = ServerConfig::default();
        let mut bystander = state.register_recipient(2).await;

        session.state = SessionState::Agreement;
        let login = request(
            Opcode::Login,
            1,
            vec![
                Field::u16(FieldId::Vers, 151),
                Field::string(FieldId::UserName, "Alice"),
            ],
        )?;
        session
            .on_login(&login, &state, &config)
            .await
            .map_err(anyhow::Error::msg)?;

        assert!(
            bystander.try_recv().is_err(),
            "a modern client with no (or zero) icon must not join until Agreed"
        );
        assert!(matches!(session.state, SessionState::Agreement));
        Ok(())
    }

    #[tokio::test]
    async fn modern_client_with_a_name_and_icon_joins_immediately() -> anyhow::Result<()> {
        let mut session = test_session("guest1", Access::default());
        let state = Arc::<SharedState>::default();
        let config = ServerConfig::default();
        let mut bystander = state.register_recipient(2).await;

        session.state = SessionState::Agreement;
        let login = request(
            Opcode::Login,
            1,
            vec![
                Field::u16(FieldId::Vers, 151),
                Field::string(FieldId::UserName, "Alice"),
                Field::u16(FieldId::UserIconID, 42),
            ],
        )?;
        session
            .on_login(&login, &state, &config)
            .await
            .map_err(anyhow::Error::msg)?;

        assert!(
            bystander.try_recv().is_ok(),
            "a modern client with a name and a non-zero icon joins immediately"
        );
        assert!(matches!(session.state, SessionState::Joined));
        Ok(())
    }

    #[tokio::test]
    async fn login_with_name_sends_user_access_before_the_agreement() -> anyhow::Result<()> {
        let mut session = test_session("guest1", Access::default());
        let state = Arc::<SharedState>::default();
        let config = ServerConfig::default();

        let login = request(
            Opcode::Login,
            1,
            vec![
                Field::u16(FieldId::Vers, 151),
                Field::string(FieldId::UserName, "Alice"),
                Field::u16(FieldId::UserIconID, 42),
            ],
        )?;
        let replies = session.on_login(&login, &state, &config).await;
        let replies = replies.map_err(anyhow::Error::msg)?;

        let position = |opcode| {
            replies
                .iter()
                .position(|tx| tx.opcode() == Some(opcode))
                .context("no reply has this opcode")
        };
        assert!(position(Opcode::UserAccess)? < position(Opcode::ShowAgreement)?);
        Ok(())
    }

    #[tokio::test]
    async fn agreed_request_carries_image_banner_type_with_no_url() -> anyhow::Result<()> {
        let encoding = text_encoding::DEFAULT;
        let mut session = test_session("guest1", Access::default());
        let state = state_with_banner(std::sync::Arc::new(TestImageBanner {
            format: *b"JPEG",
            bytes: b"hi".to_vec(),
        }));
        let config = ServerConfig::default();

        let login = request(Opcode::Login, 1, vec![Field::u16(FieldId::Vers, 151)])?;
        session
            .on_login(&login, &state, &config)
            .await
            .map_err(anyhow::Error::msg)?;
        let agreed = request(
            Opcode::Agreed,
            2,
            vec![
                Field::string(FieldId::UserName, "Alice"),
                Field::u16(FieldId::UserIconID, 42),
            ],
        )?;
        let replies = session.on_agreed(&agreed, &state).await;
        let replies = replies.map_err(anyhow::Error::msg)?;

        let banner = replies
            .iter()
            .find(|tx| tx.opcode() == Some(Opcode::ServerBanner))
            .context("expected a myTran_ServerBanner request")?;
        assert_eq!(
            banner
                .received(encoding)?
                .field(FieldId::ServerBannerType)
                .context("no ServerBannerType field")?
                .as_bytes(),
            b"JPEG"
        );
        assert!(banner.field(FieldId::ServerBannerUrl).is_none());
        Ok(())
    }

    #[tokio::test]
    async fn agreed_request_carries_url_banner_type_and_url() -> anyhow::Result<()> {
        let encoding = text_encoding::DEFAULT;
        let mut session = test_session("guest1", Access::default());
        let state = state_with_banner(std::sync::Arc::new(crate::banner::UrlBannerProvider::new(
            "https://example.com/banner.jpg",
        )));
        let config = ServerConfig::default();

        let login = request(Opcode::Login, 1, vec![Field::u16(FieldId::Vers, 151)])?;
        session
            .on_login(&login, &state, &config)
            .await
            .map_err(anyhow::Error::msg)?;
        let agreed = request(
            Opcode::Agreed,
            2,
            vec![
                Field::string(FieldId::UserName, "Alice"),
                Field::u16(FieldId::UserIconID, 42),
            ],
        )?;
        let replies = session.on_agreed(&agreed, &state).await;
        let replies = replies.map_err(anyhow::Error::msg)?;

        let banner = replies
            .iter()
            .find(|tx| tx.opcode() == Some(Opcode::ServerBanner))
            .context("expected a myTran_ServerBanner request")?;
        assert_eq!(
            banner
                .received(encoding)?
                .field(FieldId::ServerBannerType)
                .context("no ServerBannerType field")?
                .as_bytes(),
            b"URL "
        );
        assert_eq!(
            banner.received(encoding)?.string(FieldId::ServerBannerUrl),
            Some("https://example.com/banner.jpg".to_string())
        );
        Ok(())
    }

    #[tokio::test]
    async fn agreed_request_omitted_below_client_version_151() -> anyhow::Result<()> {
        let mut session = test_session("guest1", Access::default());
        let state = state_with_banner(std::sync::Arc::new(TestImageBanner {
            format: *b"JPEG",
            bytes: b"hi".to_vec(),
        }));
        let config = ServerConfig::default();

        let login = request(Opcode::Login, 1, vec![Field::u16(FieldId::Vers, 150)])?;
        session
            .on_login(&login, &state, &config)
            .await
            .map_err(anyhow::Error::msg)?;
        let agreed = request(
            Opcode::Agreed,
            2,
            vec![
                Field::string(FieldId::UserName, "Alice"),
                Field::u16(FieldId::UserIconID, 42),
            ],
        )?;
        let replies = session.on_agreed(&agreed, &state).await;
        let replies = replies.map_err(anyhow::Error::msg)?;

        assert!(
            !replies
                .iter()
                .any(|tx| tx.opcode() == Some(Opcode::ServerBanner))
        );
        Ok(())
    }

    #[tokio::test]
    async fn agreed_request_omitted_when_no_banner_configured() -> anyhow::Result<()> {
        let mut session = test_session("guest1", Access::default());
        let state = Arc::<SharedState>::default();
        let config = ServerConfig::default();

        let login = request(Opcode::Login, 1, vec![Field::u16(FieldId::Vers, 151)])?;
        session
            .on_login(&login, &state, &config)
            .await
            .map_err(anyhow::Error::msg)?;
        let agreed = request(
            Opcode::Agreed,
            2,
            vec![
                Field::string(FieldId::UserName, "Alice"),
                Field::u16(FieldId::UserIconID, 42),
            ],
        )?;
        let replies = session.on_agreed(&agreed, &state).await;
        let replies = replies.map_err(anyhow::Error::msg)?;

        assert!(
            !replies
                .iter()
                .any(|tx| tx.opcode() == Some(Opcode::ServerBanner))
        );
        Ok(())
    }

    #[tokio::test]
    async fn login_with_a_name_and_icon_sends_no_banner() -> anyhow::Result<()> {
        let mut session = test_session("guest1", Access::default());
        let state = state_with_banner(std::sync::Arc::new(TestImageBanner {
            format: *b"JPEG",
            bytes: b"hi".to_vec(),
        }));
        let config = ServerConfig::default();

        let login = request(
            Opcode::Login,
            1,
            vec![
                Field::u16(FieldId::Vers, 151),
                Field::string(FieldId::UserName, "Alice"),
                Field::u16(FieldId::UserIconID, 42),
            ],
        )?;
        let replies = session.on_login(&login, &state, &config).await;
        let replies = replies.map_err(anyhow::Error::msg)?;

        assert!(matches!(session.state, SessionState::Joined));
        assert!(
            !replies
                .iter()
                .any(|tx| tx.opcode() == Some(Opcode::ServerBanner))
        );
        Ok(())
    }

    /// The [`myField_NoServerAgreement`] (154) and [`myField_Data`] (101)
    /// fields of the agreement request to a login with `vers` to an
    /// account with `access`, or `None` with no request.
    ///
    /// [`myField_NoServerAgreement`]: hotline_proto::FieldId::NoServerAgreement
    /// [`myField_Data`]: hotline_proto::FieldId::Data
    async fn login_agreement(
        state: &Arc<SharedState>,
        access: Access,
        vers: Option<u16>,
        agreement: &str,
    ) -> anyhow::Result<Option<(Option<Field>, Option<Field>)>> {
        let mut session = test_session("guest1", Access::empty());
        let account = Account {
            access_extra: AccessExtra::default(),
            password: Box::default(),
            name: "Skipper".into(),
            access,
        };
        state
            .put_account("skipper", account)
            .await
            .map_err(anyhow::Error::msg)?;
        let config = ServerConfig {
            agreement: agreement.into(),
            ..ServerConfig::default()
        };
        let login = request(
            Opcode::Login,
            1,
            std::iter::once(Field::obfuscated_string(FieldId::UserLogin, "skipper"))
                .chain(vers.map(|vers| Field::u16(FieldId::Vers, vers)))
                .collect(),
        )?;
        let replies = session.on_login(&login, state, &config).await;
        let replies = replies.map_err(anyhow::Error::msg)?;
        let agreement = replies
            .iter()
            .find(|tx| tx.opcode() == Some(Opcode::ShowAgreement))
            .map(|tx| {
                let no_agreement = tx.field(FieldId::NoServerAgreement).cloned();
                (no_agreement, tx.field(FieldId::Data).cloned())
            });
        Ok(agreement)
    }

    #[tokio::test]
    async fn login_always_sends_the_agreement_push() -> anyhow::Result<()> {
        let state = Arc::<SharedState>::default();
        let text = Some((None, Some(Field::string(FieldId::Data, "please behave"))));
        for vers in [None, Some(151)] {
            let skip = login_agreement(&state, Access::NO_AGREEMENT, vers, "please behave").await?;
            assert_eq!(
                skip,
                Some((Some(Field::u16(FieldId::NoServerAgreement, 1)), None))
            );
            let shown = login_agreement(&state, Access::empty(), vers, "please behave").await?;
            assert_eq!(shown, text);
            let empty = login_agreement(&state, Access::empty(), vers, "").await?;
            assert_eq!(empty, Some((None, None)));
        }
        Ok(())
    }

    #[tokio::test]
    async fn agreed_selfinfo_carries_the_joiners_own_user_list_entry() -> anyhow::Result<()> {
        let encoding = text_encoding::DEFAULT;
        let mut session = test_session("guest1", Access::default());
        session.login = "guest".into();
        let state = Arc::<SharedState>::default();

        let agreed = request(
            Opcode::Agreed,
            1,
            vec![
                Field::string(FieldId::UserName, "Alice"),
                Field::u16(FieldId::UserIconID, 42),
            ],
        )?;
        let replies = session.on_agreed(&agreed, &state).await;
        let replies = replies.map_err(anyhow::Error::msg)?;

        let selfinfo = replies
            .iter()
            .find(|tx| tx.opcode() == Some(Opcode::UserAccess))
            .context("on_agreed should send UserAccess")?;
        let entry = selfinfo
            .received(encoding)?
            .field(FieldId::UserNameWithInfo)
            .and_then(|f| UserNameWithInfo::decode(f.as_bytes(), encoding).ok())
            .context("UserAccess should carry the joiner's own UserList entry")?;
        assert_eq!(entry.user_id, 1); // test_session()'s fixed user_id
        assert_eq!(&*entry.name, "Alice");
        assert_eq!(entry.icon, 42);
        Ok(())
    }

    fn agreed_as(
        name: &str,
        options: UserChangeOptions,
    ) -> hotline_proto::Result<Transaction<IncomingRequest>> {
        request(
            Opcode::Agreed,
            1,
            vec![
                Field::string(FieldId::UserName, name.to_owned()),
                Field::u16(FieldId::UserIconID, 42),
                Field::u16(FieldId::Options, options.bits()),
            ],
        )
    }

    #[tokio::test]
    async fn agreed_without_any_name_takes_the_account_name() -> anyhow::Result<()> {
        let mut session = test_session("guest1", Access::ANY_NAME);
        session.login = "alice".into();
        session.account_name = "Stale".into();
        let state = Arc::<SharedState>::default();
        state
            .put_account(
                "alice",
                Account {
                    access_extra: AccessExtra::default(),
                    password: Box::default(),
                    name: "Guest".into(),
                    access: Access::default() - Access::ANY_NAME,
                },
            )
            .await
            .map_err(anyhow::Error::msg)?;

        let agreed = agreed_as("Mallory", UserChangeOptions::empty())?;
        session
            .on_agreed(&agreed, &state)
            .await
            .map_err(anyhow::Error::msg)?;

        assert_eq!(&*session.name, "Guest");
        Ok(())
    }

    #[tokio::test]
    async fn agreed_with_any_name_cleans_and_cuts_the_name() -> anyhow::Result<()> {
        let mut session = test_session("guest1", Access::ANY_NAME);
        session.login = "guest".into();
        let state = Arc::<SharedState>::default();

        let long = format!("a\rb{}", "c".repeat(40));
        let agreed = agreed_as(&long, UserChangeOptions::empty())?;
        session
            .on_agreed(&agreed, &state)
            .await
            .map_err(anyhow::Error::msg)?;
        assert_eq!(&*session.name, format!("a*b{}", "c".repeat(28)));

        let agreed = agreed_as("", UserChangeOptions::empty())?;
        session
            .on_agreed(&agreed, &state)
            .await
            .map_err(anyhow::Error::msg)?;
        assert_eq!(&*session.name, "***");
        Ok(())
    }

    #[tokio::test]
    async fn agreed_replaces_each_code_point_that_does_not_print() -> anyhow::Result<()> {
        let mut session = test_session("guest1", Access::ANY_NAME);
        session.login = "guest".into();
        let state = Arc::<SharedState>::default();

        let utf8 = Encoding::from_label("utf-8").map_err(anyhow::Error::msg)?;
        session.encoding.set(utf8);
        let sent = "a\u{202e}b\u{200b}c\u{2028}d\u{2029}e\u{378}f\u{f8ff}";
        let fields = vec![Field::string(FieldId::UserName, sent)];
        let agreed = Transaction::request(Opcode::Agreed, fields).received(utf8)?;
        session
            .on_agreed(&agreed, &state)
            .await
            .map_err(anyhow::Error::msg)?;

        assert_eq!(&*session.name, "a*b*c*d*e*f\u{f8ff}");
        Ok(())
    }

    #[tokio::test]
    async fn agreed_reads_the_refusal_options() -> anyhow::Result<()> {
        let mut session = test_session("guest1", Access::default());
        session.login = "guest".into();
        let state = Arc::<SharedState>::default();

        let agreed = agreed_as("Alice", UserChangeOptions::REFUSE_PM)?;
        session
            .on_agreed(&agreed, &state)
            .await
            .map_err(anyhow::Error::msg)?;

        assert!(session.refuses_pm);
        assert!(session.user_flags().contains(UserFlags::REFUSES_PM));
        Ok(())
    }

    #[tokio::test]
    async fn set_client_user_info_without_any_name_keeps_the_name() -> anyhow::Result<()> {
        let mut session = test_session("Guest", Access::default() - Access::ANY_NAME);
        let state = Arc::<SharedState>::default();

        let request = request(
            Opcode::SetClientUserInfo,
            1,
            vec![
                Field::string(FieldId::UserName, "Mallory"),
                Field::u16(FieldId::UserIconID, 0),
            ],
        )?;
        session
            .on_set_client_user_info(&request, &state)
            .await
            .map_err(anyhow::Error::msg)?;

        assert_eq!(&*session.name, "Guest");
        Ok(())
    }

    #[tokio::test]
    async fn agreed_selfinfo_sends_the_access_read_again() -> anyhow::Result<()> {
        let mut session = test_session("guest1", Access::all());
        session.login = "alice".into();
        let state = Arc::<SharedState>::default();
        state
            .put_account(
                "alice",
                Account {
                    access_extra: AccessExtra::default(),
                    password: Box::default(),
                    name: "Alice".into(),
                    access: Access::DOWNLOAD_FILE,
                },
            )
            .await
            .map_err(anyhow::Error::msg)?;

        let agreed = request(
            Opcode::Agreed,
            1,
            vec![
                Field::string(FieldId::UserName, "Alice"),
                Field::u16(FieldId::UserIconID, 42),
            ],
        )?;
        let replies = session.on_agreed(&agreed, &state).await;
        let replies = replies.map_err(anyhow::Error::msg)?;

        let selfinfo = replies
            .iter()
            .find(|tx| tx.opcode() == Some(Opcode::UserAccess))
            .context("on_agreed should send UserAccess")?;
        assert_eq!(
            selfinfo
                .received(text_encoding::DEFAULT)?
                .field(FieldId::UserAccess)
                .and_then(Field::as_u64),
            Some(Access::DOWNLOAD_FILE.bits())
        );
        Ok(())
    }

    #[tokio::test]
    async fn login_colors_by_privilege_not_by_admin_login_identity() -> anyhow::Result<()> {
        // Color derives from DISCONNECT_USERS alone, even for a non-admin
        // login, and must be correct in the join broadcast itself.
        let mut session = test_session("guest1", Access::empty());
        let state = Arc::<SharedState>::default();
        state
            .put_account(
                "guest",
                Account {
                    access_extra: AccessExtra::default(),
                    password: Box::default(),
                    name: Box::default(),
                    access: Access::DISCON_USER,
                },
            )
            .await
            .map_err(anyhow::Error::msg)?;
        let config = ServerConfig::default();
        let mut bystander = state.register_recipient(2).await;

        let login = request(
            Opcode::Login,
            1,
            vec![Field::string(FieldId::UserName, "Mod")],
        )?;
        session
            .on_login(&login, &state, &config)
            .await
            .map_err(anyhow::Error::msg)?;

        let notify = bystander
            .try_recv()
            .ok()
            .and_then(RecipientMessage::into_request)
            .context("login should announce a join")?;
        let color = notify
            .received(text_encoding::DEFAULT)?
            .field(FieldId::UserFlags)
            .map(Field::as_u16)
            .unwrap_or(0);
        assert!(
            UserFlags::from_bits_truncate(color).contains(UserFlags::ADMIN),
            "join broadcast should already carry the admin color for a privileged non-admin-login user"
        );
        Ok(())
    }

    #[tokio::test]
    async fn set_away_broadcasts_the_away_bit_and_clears_it() -> anyhow::Result<()> {
        let mut session = test_session("Alice", Access::empty());
        let state = Arc::<SharedState>::default();
        state
            .insert_user(UserEntry {
                user_id: session.user_id,
                login: Box::default(),
                name: session.name.clone(),
                icon: 0,
                client_version: None,
                access: session.access,
                access_extra: AccessExtra::USER_GETLIST,
                account_name: Box::default(),
                remote_addr: SocketAddr::from(([127, 0, 0, 1], 0)),
                connected_at: Instant::now(),
                last_active: Instant::now(),
                refuses_pm: false,
                refuses_chat: false,
                automatic_response: None,
            })
            .await;
        let mut rx = state.register_recipient(session.user_id).await;

        session.set_away(true, &state).await;
        let color = rx
            .try_recv()
            .ok()
            .and_then(RecipientMessage::into_request)
            .context("expected a UserChange request")?
            .received(text_encoding::DEFAULT)?
            .field(FieldId::UserFlags)
            .map(Field::as_u16)
            .map(UserFlags::from_bits_truncate)
            .unwrap_or_else(UserFlags::empty);
        assert!(color.contains(UserFlags::AWAY));

        session.set_away(false, &state).await;
        let color = rx
            .try_recv()
            .ok()
            .and_then(RecipientMessage::into_request)
            .context("expected a UserChange request")?
            .received(text_encoding::DEFAULT)?
            .field(FieldId::UserFlags)
            .map(Field::as_u16)
            .map(UserFlags::from_bits_truncate)
            .unwrap_or_else(UserFlags::empty);
        assert!(!color.contains(UserFlags::AWAY));
        Ok(())
    }

    #[test]
    fn user_flags_reports_all_privs_and_no_privs() {
        let all_privs = test_session("Alice", Access::all() - Access::NO_AGREEMENT);
        assert!(all_privs.user_flags().contains(UserFlags::ALL_PRIVS));
        assert!(!all_privs.user_flags().contains(UserFlags::NO_PRIVS));

        let no_agreement = test_session("Dave", Access::all());
        assert!(no_agreement.user_flags().contains(UserFlags::ALL_PRIVS));

        let no_privs = test_session("Bob", Access::empty());
        assert!(no_privs.user_flags().contains(UserFlags::NO_PRIVS));
        assert!(!no_privs.user_flags().contains(UserFlags::ALL_PRIVS));

        let partial = test_session("Carol", Access::READ_CHAT);
        assert!(!partial.user_flags().contains(UserFlags::ALL_PRIVS));
        assert!(!partial.user_flags().contains(UserFlags::NO_PRIVS));

        let undefined_only = test_session("Erin", Access::from_bits_retain(1 << 51));
        assert!(!undefined_only.user_flags().contains(UserFlags::NO_PRIVS));
    }

    #[tokio::test]
    async fn set_client_user_info_reads_the_refusal_bits_out_of_options() -> anyhow::Result<()> {
        let mut session = test_session("Alice", Access::all());
        let state = Arc::<SharedState>::default();

        let request = request(
            Opcode::SetClientUserInfo,
            1,
            vec![
                Field::string(FieldId::UserName, "Alice"),
                Field::u16(FieldId::UserIconID, 0),
                Field::u16(
                    FieldId::Options,
                    (UserChangeOptions::REFUSE_PM | UserChangeOptions::REFUSE_CHAT).bits(),
                ),
            ],
        )?;
        session
            .on_set_client_user_info(&request, &state)
            .await
            .map_err(anyhow::Error::msg)?;

        assert!(session.refuses_pm);
        assert!(session.refuses_chat);
        assert!(session.automatic_response.is_none());
        assert!(session.user_flags().contains(UserFlags::REFUSES_PM));
        assert!(session.user_flags().contains(UserFlags::REFUSES_CHAT));
        Ok(())
    }

    #[tokio::test]
    async fn set_client_user_info_reads_a_custom_automatic_response() -> anyhow::Result<()> {
        let mut session = test_session("Alice", Access::all());
        let state = Arc::<SharedState>::default();

        let request = request(
            Opcode::SetClientUserInfo,
            1,
            vec![
                Field::string(FieldId::UserName, "Alice"),
                Field::u16(FieldId::UserIconID, 0),
                Field::u16(
                    FieldId::Options,
                    UserChangeOptions::AUTOMATIC_RESPONSE.bits(),
                ),
                Field::string(FieldId::AutomaticResponse, "Back in five."),
            ],
        )?;
        session
            .on_set_client_user_info(&request, &state)
            .await
            .map_err(anyhow::Error::msg)?;

        assert_eq!(session.automatic_response.as_deref(), Some("Back in five."));
        Ok(())
    }

    #[tokio::test]
    async fn set_client_user_info_cuts_the_automatic_response_to_127_bytes() -> anyhow::Result<()> {
        let mut session = test_session("Alice", Access::all());
        let state = Arc::<SharedState>::default();

        let request = request(
            Opcode::SetClientUserInfo,
            1,
            vec![
                Field::string(FieldId::UserName, "Alice"),
                Field::u16(FieldId::UserIconID, 0),
                Field::u16(
                    FieldId::Options,
                    UserChangeOptions::AUTOMATIC_RESPONSE.bits(),
                ),
                Field::string(FieldId::AutomaticResponse, "a".repeat(200)),
            ],
        )?;
        session
            .on_set_client_user_info(&request, &state)
            .await
            .map_err(anyhow::Error::msg)?;

        assert_eq!(
            session.automatic_response.as_deref().map(str::len),
            state.policy().text_limits().automatic_response
        );
        Ok(())
    }

    #[tokio::test]
    async fn set_client_user_info_falls_back_to_a_default_automatic_response_text()
    -> anyhow::Result<()> {
        let mut session = test_session("Alice", Access::all());
        let state = Arc::<SharedState>::default();

        let request = request(
            Opcode::SetClientUserInfo,
            1,
            vec![
                Field::string(FieldId::UserName, "Alice"),
                Field::u16(FieldId::UserIconID, 0),
                Field::u16(
                    FieldId::Options,
                    UserChangeOptions::AUTOMATIC_RESPONSE.bits(),
                ),
            ],
        )?;
        session
            .on_set_client_user_info(&request, &state)
            .await
            .map_err(anyhow::Error::msg)?;

        assert_eq!(
            session.automatic_response.as_deref(),
            Some("I'm not able to respond right now. Please try later!")
        );
        Ok(())
    }

    #[tokio::test]
    async fn drain_with_timeout_returns_once_stream_ends() {
        let stream = futures::stream::iter([1, 2, 3]);
        drain_with_timeout(stream, Duration::from_secs(60)).await;
    }

    #[tokio::test(start_paused = true)]
    async fn drain_with_timeout_gives_up_on_a_stuck_stream() {
        // Stands in for a client that never closes after a kick.
        let stuck = futures::stream::pending::<()>();
        drain_with_timeout(stuck, KICK_DRAIN_TIMEOUT).await;
    }

    /// A malformed transaction leaves `run` through `?` and must still
    /// unregister the session.
    #[tokio::test]
    async fn a_malformed_transaction_still_unregisters_the_session() -> anyhow::Result<()> {
        use tokio::net::TcpListener;

        let state = Arc::<SharedState>::default();
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;

        let server_state = state.clone();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await?;
            Session::run(stream, server_state, ServerConfig::default()).await
        });

        let mut client = tokio::net::TcpStream::connect(addr).await?;
        client
            .write_all(&ClientHandshake::default().encode())
            .await?;
        let mut reply = [0u8; ServerHandshake::LEN];
        client.read_exact(&mut reply).await?;

        // A 20-byte header declaring total_size == data_size == 0.
        client.write_all(&[0u8; 20]).await?;

        assert!(server.await?.is_err());
        assert_eq!(state.connection_count().await, 0);
        assert!(state.users().await.is_empty());
        Ok(())
    }

    /// Runs one session with a short login timeout and an agreement.
    /// Returns its task, a client socket, and the state.
    async fn run_with_short_login_timeout() -> anyhow::Result<(
        tokio::task::JoinHandle<Result<()>>,
        tokio::net::TcpStream,
        Arc<SharedState>,
    )> {
        let state = Arc::<SharedState>::default();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let config = ServerConfig {
            login_timeout: Duration::from_millis(300),
            agreement: "Hotline".into(),
            ..ServerConfig::default()
        };
        let server_state = state.clone();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await?;
            Session::run(stream, server_state, config).await
        });
        let client = tokio::net::TcpStream::connect(addr).await?;
        Ok((server, client, state))
    }

    #[tokio::test]
    async fn login_restarts_the_login_timeout() -> anyhow::Result<()> {
        let (server, mut client, state) = run_with_short_login_timeout().await?;
        let guest = Account {
            access_extra: AccessExtra::default(),
            password: "".into(),
            name: "Guest".into(),
            access: Access::empty(),
        };
        state
            .put_account("guest", guest)
            .await
            .map_err(anyhow::Error::msg)?;
        client
            .write_all(&ClientHandshake::default().encode())
            .await?;
        let mut reply = [0u8; ServerHandshake::LEN];
        client.read_exact(&mut reply).await?;
        let fields = vec![Field::u16(FieldId::Vers, 190)];
        let login = Transaction::request(Opcode::Login, fields)
            .with_id(0)
            .try_encode(text_encoding::DEFAULT)?;
        for _ in 0..3 {
            tokio::time::sleep(Duration::from_millis(200)).await;
            client.write_all(&login).await?;
        }

        assert!(!server.is_finished());
        let finished = tokio::time::timeout(Duration::from_secs(5), server).await;
        assert!(finished??.is_ok());
        Ok(())
    }

    /// Runs one session on `state`, and does the handshake. Returns its
    /// task and a framed client.
    async fn run_session(
        state: Arc<SharedState>,
    ) -> anyhow::Result<(
        tokio::task::JoinHandle<Result<()>>,
        Framed<TcpStream, TransactionCodec<Client>>,
    )> {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await?;
            Session::run(stream, state, ServerConfig::default()).await
        });
        let mut client = TcpStream::connect(addr).await?;
        client
            .write_all(&ClientHandshake::default().encode())
            .await?;
        let mut reply = [0u8; ServerHandshake::LEN];
        client.read_exact(&mut reply).await?;
        let codec = TransactionCodec::for_client(EncodingHandle::default());
        Ok((server, Framed::new(client, codec)))
    }

    #[tokio::test]
    async fn handle_frame_applies_the_waiting_access_updates_first() -> anyhow::Result<()> {
        let state = Arc::<SharedState>::default();
        let mut session = test_session("Bob", Access::OPEN_USER);
        session.login = "bob".into();
        let mut rx = state.register_recipient(session.user_id).await;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let client = TcpStream::connect(listener.local_addr()?).await?;
        let (stream, _) = listener.accept().await?;
        let codec = TransactionCodec::for_server(EncodingHandle::default());
        let (mut writer, _reader) = Framed::new(stream, codec).split();
        let update = AccessUpdate {
            login: "bob".into(),
            renamed_to: None,
            access: Access::empty(),
            name: None,
        };
        state.send_access_update(update).await;

        let timer = tokio::time::sleep(Duration::ZERO);
        let login_timer = tokio::time::sleep(Duration::ZERO);
        tokio::pin!(timer, login_timer);
        let get_user = request(Opcode::GetUser, 1, vec![])?;
        let get_user = Incoming::Request(get_user);
        let flow = session
            .handle_frame(
                Some(Ok(get_user)),
                timer,
                login_timer,
                &mut writer,
                &mut rx,
                &state,
                &ServerConfig::default(),
            )
            .await?;

        assert!(flow.is_continue());
        let codec = TransactionCodec::for_client(EncodingHandle::default());
        let mut client = Framed::new(client, codec);
        let access = client.next().await.context("the connection closed")??;
        assert_eq!(access.opcode(), Some(Opcode::UserAccess));
        let reply = client.next().await.context("the connection closed")??;
        assert_eq!(
            reply.string(FieldId::ErrorText).as_deref(),
            Some("You are not allowed to get account information.")
        );
        Ok(())
    }

    /// Accounts where a `get` reads the account, and then waits for `go`.
    #[derive(Default)]
    struct SlowAccounts {
        accounts: InMemoryAccountProvider,
        read: tokio::sync::Notify,
        go: tokio::sync::Notify,
    }

    #[async_trait::async_trait]
    impl AccountProvider for SlowAccounts {
        async fn get(&self, login: &str) -> Option<Account> {
            let account = self.accounts.get(login).await;
            self.read.notify_one();
            self.go.notified().await;
            account
        }

        async fn put(
            &self,
            login: Box<str>,
            account: Account,
        ) -> std::result::Result<(), Cow<'static, str>> {
            self.accounts.put(login, account).await
        }

        async fn delete(&self, login: &str) -> std::result::Result<bool, Cow<'static, str>> {
            self.accounts.delete(login).await
        }

        async fn list(&self) -> Vec<(Box<str>, Account)> {
            self.accounts.list().await
        }
    }

    #[tokio::test]
    async fn login_ends_when_its_account_is_deleted_at_that_time() -> anyhow::Result<()> {
        let accounts = Arc::new(SlowAccounts::default());
        let state = state_with_accounts(accounts.clone());
        let (server, mut client) = run_session(state.clone()).await?;
        let login = vec![Field::obfuscated_string(FieldId::UserLogin, "guest")];
        client
            .send_request(Transaction::request(Opcode::Login, login))
            .await?;
        accounts.read.notified().await;

        state
            .delete_account("guest")
            .await
            .map_err(anyhow::Error::msg)?;
        accounts.go.notify_one();

        let read = async {
            let mut last = None;
            while let Some(tx) = client.next().await {
                last = tx?.string(FieldId::Data);
            }
            anyhow::Ok(last)
        };
        let last = tokio::time::timeout(Duration::from_secs(5), read).await;
        assert_eq!(last??.as_deref(), Some(ACCOUNT_DELETED));
        drop(client);
        assert!(server.await?.is_ok());
        Ok(())
    }

    /// Wait until `state` holds `count` connections.
    ///
    /// # Panics
    ///
    /// If the count stays different for 10,000 turns of the runtime.
    async fn wait_for_connections(state: &SharedState, count: usize) {
        for _ in 0..10_000 {
            if state.connection_count().await == count {
                return;
            }
            tokio::task::yield_now().await;
        }
        assert_eq!(state.connection_count().await, count);
    }

    /// A [`myTran_Login`] (107) with a login that has no account.
    ///
    /// [`myTran_Login`]: hotline_proto::Opcode::Login
    fn unknown_login() -> Transaction<OutgoingRequest<'static>> {
        let fields = vec![Field::obfuscated_string(FieldId::UserLogin, "nobody")];
        Transaction::request(Opcode::Login, fields)
    }

    #[tokio::test(start_paused = true)]
    async fn login_failed_reads_no_request_and_closes_after_the_wait() -> anyhow::Result<()> {
        let (server, mut client) = run_session(Arc::<SharedState>::default()).await?;

        client.send_request(unknown_login()).await?;
        assert!(
            client
                .next()
                .await
                .context("the connection closed")??
                .is_error()
        );
        client.send_request(unknown_login()).await?;

        let finished = tokio::time::timeout(2 * LOGIN_FAILED_WAIT, server).await;
        assert!(finished??.is_ok());
        assert!(client.next().await.is_none());
        Ok(())
    }

    #[tokio::test]
    async fn run_answers_no_reply_from_the_client() -> anyhow::Result<()> {
        let (_server, mut client) = run_session(Arc::<SharedState>::default()).await?;

        let reply = request(Opcode::Login, 9, vec![])?.reply(vec![]);
        let bytes = reply.try_encode(text_encoding::DEFAULT)?;
        client.get_mut().write_all(&bytes).await?;
        client.send_request(unknown_login()).await?;

        let reply = client.next().await.context("the connection closed")??;
        assert!(reply.is_error());
        assert_eq!(reply.id(), 1);
        Ok(())
    }

    #[tokio::test]
    async fn kick_sends_a_server_msg_and_closes() -> anyhow::Result<()> {
        let state = Arc::<SharedState>::default();
        let (server, mut client) = run_session(state.clone()).await?;
        wait_for_connections(&state, 1).await;

        state.kick(1, "Go away.").await;

        let notice = client.next().await.context("the connection closed")??;
        assert_eq!(notice.opcode(), Some(Opcode::ServerMsg));
        assert_eq!(notice.string(FieldId::Data).as_deref(), Some("Go away."));
        assert!(client.next().await.is_none());
        drop(client);
        let finished = tokio::time::timeout(KICK_DRAIN_TIMEOUT / 2, server).await;
        assert!(finished??.is_ok());
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn kick_writes_the_queued_pushes_before_the_notice() -> anyhow::Result<()> {
        let state = Arc::<SharedState>::default();
        let (server, mut client) = run_session(state.clone()).await?;
        wait_for_connections(&state, 1).await;
        let data = vec![Field::string(FieldId::Data, "first")];
        state
            .send_to(1, Transaction::request(Opcode::ServerMsg, data))
            .await;

        state.kick(1, "Go away.").await;

        let first = client.next().await.context("the connection closed")??;
        assert_eq!(first.string(FieldId::Data).as_deref(), Some("first"));
        let notice = client.next().await.context("the connection closed")??;
        assert_eq!(notice.string(FieldId::Data).as_deref(), Some("Go away."));
        assert!(client.next().await.is_none());
        drop(client);
        let finished = tokio::time::timeout(KICK_DRAIN_TIMEOUT / 2, server).await;
        assert!(finished??.is_ok());
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn kick_leaves_the_server_before_it_writes_the_notice() -> anyhow::Result<()> {
        let state = Arc::<SharedState>::default();
        let (server, mut client) = run_session(state.clone()).await?;
        wait_for_connections(&state, 1).await;
        let data = vec![Field::string(FieldId::Data, "a".repeat(60_000))];
        let msg = Transaction::request(Opcode::ServerMsg, data);
        // More than the socket buffers hold, and less than the queue, so the notice waits.
        for _ in 0..250 {
            state.send_to(1, msg.clone()).await;
            tokio::task::yield_now().await;
        }

        state.kick(1, "Go away.").await;

        wait_for_connections(&state, 0).await;
        assert!(!server.is_finished());
        let mut last = None;
        while let Some(Ok(tx)) = client.next().await {
            last = tx.string(FieldId::Data);
        }
        assert_eq!(last.as_deref(), Some("Go away."));
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn disconnect_closes_with_no_message_and_no_drain() -> anyhow::Result<()> {
        let state = Arc::<SharedState>::default();
        let (server, mut client) = run_session(state.clone()).await?;
        wait_for_connections(&state, 1).await;

        state.disconnect(1).await;

        let finished = tokio::time::timeout(KICK_DRAIN_TIMEOUT / 2, server).await;
        assert!(finished??.is_ok());
        assert!(client.next().await.is_none());
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn kick_closes_after_the_drain_when_the_client_stays_open() -> anyhow::Result<()> {
        let state = Arc::<SharedState>::default();
        let (server, mut client) = run_session(state.clone()).await?;
        wait_for_connections(&state, 1).await;
        let start = tokio::time::Instant::now();

        state.kick(1, "Go away.").await;

        assert!(
            client
                .next()
                .await
                .context("the connection closed")?
                .is_ok()
        );
        assert!(client.next().await.is_none());
        let finished = tokio::time::timeout(2 * KICK_DRAIN_TIMEOUT, server).await;
        assert!(finished??.is_ok());
        assert!(start.elapsed() >= KICK_DRAIN_TIMEOUT);
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn kick_ends_a_session_whose_client_does_not_read() -> anyhow::Result<()> {
        let state = Arc::<SharedState>::default();
        let (server, mut client) = run_session(state.clone()).await?;
        wait_for_connections(&state, 1).await;
        let data = vec![Field::string(FieldId::Data, "a".repeat(60_000))];
        let msg = Transaction::request(Opcode::ServerMsg, data);
        // Far more than the socket buffers and the queue hold, so a write blocks.
        for _ in 0..1_000 {
            state.send_to(1, msg.clone()).await;
            tokio::task::yield_now().await;
        }

        state.kick(1, "Go away.").await;

        let finished = tokio::time::timeout(2 * KICK_WRITE_TIMEOUT, server).await;
        assert!(finished??.is_ok());
        while let Some(Ok(tx)) = client.next().await {
            assert_ne!(tx.string(FieldId::Data).as_deref(), Some("Go away."));
        }
        Ok(())
    }

    #[tokio::test]
    async fn a_client_that_never_sends_a_handshake_is_closed() -> anyhow::Result<()> {
        let (server, mut client, _) = run_with_short_login_timeout().await?;

        let finished = tokio::time::timeout(Duration::from_secs(5), server).await;

        assert!(finished??.is_ok());
        let mut byte = [0u8; 1];
        assert_eq!(client.read(&mut byte).await?, 0);
        Ok(())
    }
}
