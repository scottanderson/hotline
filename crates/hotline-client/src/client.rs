use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use futures::{SinkExt, StreamExt};
use hotline_codec::{Client, RequestSink, TransactionCodec};
use hotline_proto::htxf::HtxfHeader;
use hotline_proto::text_encoding::EncodingHandle;
use hotline_proto::types::{self, FileNameWithInfo, HlPath, MsgOption, UserNameWithInfo};
use hotline_proto::{
    Built, ClientHandshake, Field, FieldId, Incoming, IncomingReply, Opcode, OutgoingRequest,
    ServerHandshake, Transaction,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};
use tokio::net::{TcpStream, ToSocketAddrs};
use tokio::sync::{Mutex, mpsc, oneshot};
use tokio_util::codec::{FramedRead, FramedWrite};

use crate::ban::Ban;
use crate::client_event::ClientEvent;
use crate::client_info_text::ClientInfoText;
use crate::client_user_info::ClientUserInfo;
use crate::error::{ClientError, Result};
use crate::fields::fields;
use crate::file_download::FileDownload;
use crate::file_upload::FileUpload;
use crate::folder_download::FolderDownload;
use crate::folder_upload::FolderUpload;
use crate::joined_chat::JoinedChat;
use crate::login_result::LoginResult;

/// How long [`HotlineClient::request`] waits for a reply.
pub const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

/// [`myField_FileXferOptions`] (204) on an upload that resumes a partial one.
///
/// [`myField_FileXferOptions`]: hotline_proto::FieldId::FileXferOptions
const RESUME: u16 = 1;

/// A pending-request table: still accepting new requests, or
/// permanently closed because the connection ended. See [`read_loop`]'s
/// shutdown handling.
enum PendingState {
    Open(HashMap<u32, oneshot::Sender<Transaction<IncomingReply>>>),
    Closed,
}

/// The state that [`HotlineClient`] and its [`read_loop`] share.
struct Shared {
    pending: Mutex<PendingState>,
    /// When the handshake ended.
    connected: Instant,
    /// When a transaction last went either way, in nanoseconds after `connected`.
    last_traffic: AtomicU64,
    /// The event stream. The stream ends when [`read_loop`] ends.
    events: mpsc::WeakUnboundedSender<ClientEvent>,
}

/// The write half of the connection, used only by the clones of
/// [`HotlineClient`]. Its codec gives each request its ID.
struct Writer {
    sink: Mutex<FramedWrite<OwnedWriteHalf, TransactionCodec<Client>>>,
}

/// A connected, logged-in-or-not Hotline client session. Cloning is
/// cheap: it shares the same connection and pending-request table. The
/// read half runs on its own spawned task (`read_loop`); this struct
/// only touches the write half.
#[derive(Clone)]
pub struct HotlineClient {
    writer: Arc<Writer>,
    shared: Arc<Shared>,
    encoding: EncodingHandle,
    /// The server's transaction address.
    peer: SocketAddr,
}

impl HotlineClient {
    /// Connect to `addr`, perform the `TRTP` handshake, and start the
    /// background read loop. Returns the client plus a channel that
    /// receives every server-initiated transaction (chat messages, user
    /// list changes, news posts, disconnect notices, etc).
    pub async fn connect(
        addr: impl ToSocketAddrs,
    ) -> Result<(Self, mpsc::UnboundedReceiver<ClientEvent>)> {
        let mut stream = TcpStream::connect(addr).await?;
        let peer = stream.peer_addr()?;

        // The TRTP handshake isn't shaped like a Transaction, so it's
        // done on the raw stream before handing it to the codec.
        stream
            .write_all(&ClientHandshake::default().encode())
            .await?;

        let mut handshake_buf = [0u8; ServerHandshake::LEN];
        stream.read_exact(&mut handshake_buf).await?;
        ServerHandshake::decode(&handshake_buf)?;

        let encoding = EncodingHandle::default();
        let (read_half, write_half) = stream.into_split();
        let reader = FramedRead::new(read_half, TransactionCodec::for_client(encoding.clone()));
        let writer = FramedWrite::new(write_half, TransactionCodec::for_client(encoding.clone()));
        let (event_tx, event_rx) = mpsc::unbounded_channel();
        let shared = Arc::new(Shared {
            pending: Mutex::new(PendingState::Open(HashMap::new())),
            connected: Instant::now(),
            last_traffic: AtomicU64::new(0),
            events: event_tx.downgrade(),
        });
        tokio::spawn(read_loop(reader, shared.clone(), event_tx));

        Ok((
            Self {
                writer: Arc::new(Writer {
                    sink: Mutex::new(writer),
                }),
                shared,
                encoding,
                peer,
            },
            event_rx,
        ))
    }

    /// This connection's active text encoding, shared with the codec
    /// that reads/writes it and any caller (e.g. the event stream
    /// consumer) that needs to interpret a [`Transaction`] from the server itself.
    pub fn encoding(&self) -> EncodingHandle {
        self.encoding.clone()
    }

    /// Send a request transaction and wait up to [`REQUEST_TIMEOUT`] for its
    /// matching reply. Returns [`ClientError::Server`] if the server replied
    /// with a nonzero error code. The [`myField_ErrorText`] (100) of a reply
    /// with error code 0 goes on the event stream as
    /// [`ClientEvent::ErrorText`].
    ///
    /// [`myField_ErrorText`]: hotline_proto::FieldId::ErrorText
    pub async fn request(
        &self,
        opcode: Opcode,
        fields: Vec<Field<Built<'_>>>,
    ) -> Result<Transaction<IncomingReply>> {
        let reply = self.request_unchecked(opcode, fields).await?;
        let text = reply.string(FieldId::ErrorText);
        if reply.is_error() {
            return Err(ClientError::Server(text));
        }
        if let Some(text) = text {
            self.shared.send_event(ClientEvent::ErrorText(text));
        }
        Ok(reply)
    }

    /// Send a request transaction and wait up to [`REQUEST_TIMEOUT`] for its
    /// matching reply, with any error code.
    async fn request_unchecked(
        &self,
        opcode: Opcode,
        fields: Vec<Field<Built<'_>>>,
    ) -> Result<Transaction<IncomingReply>> {
        let tx = Transaction::request(opcode, fields);

        let (reply_tx, reply_rx) = oneshot::channel();
        let mut sink = self.writer.sink.lock().await;
        // `feed_request` only buffers the request, so it leaves at `flush`, after its reply is pending.
        let id = sink.feed_request(tx).await?;

        {
            let mut pending = self.shared.pending.lock().await;
            match &mut *pending {
                PendingState::Open(map) => {
                    map.insert(id, reply_tx);
                }
                PendingState::Closed => return Err(ClientError::ConnectionClosed),
            }
        }

        let flushed = sink.flush().await;
        drop(sink);
        if let Err(e) = flushed {
            if let PendingState::Open(map) = &mut *self.shared.pending.lock().await {
                map.remove(&id);
            }
            Err(e)?;
        }
        self.shared.touch();

        match tokio::time::timeout(REQUEST_TIMEOUT, reply_rx).await {
            Ok(reply) => reply.map_err(|_| ClientError::ConnectionClosed),
            Err(_) => {
                if let PendingState::Open(map) = &mut *self.shared.pending.lock().await {
                    map.remove(&id);
                }
                Err(ClientError::Timeout)
            }
        }
    }

    /// Log in with the given credentials, [`myTran_Login`] (107). `login`
    /// and `password` are obfuscated with Hotline's XOR-0xFF transform
    /// before going on the wire.
    ///
    /// The server follows the reply with a [`myTran_ShowAgreement`] (109)
    /// request on the event stream returned by [`Self::connect`], carrying
    /// either agreement text or a no-agreement marker. Call [`Self::agree`]
    /// with the caller's name/icon after handling it to complete login.
    ///
    /// [`myTran_Login`]: hotline_proto::Opcode::Login
    /// [`myTran_ShowAgreement`]: hotline_proto::Opcode::ShowAgreement
    pub async fn login(&self, login: &str, password: &str) -> Result<LoginResult> {
        let reply = self
            .request(
                Opcode::Login,
                vec![
                    Field::obfuscated_string(FieldId::UserLogin, login),
                    Field::obfuscated_string(FieldId::UserPassword, password),
                    Field::u16(FieldId::Vers, 190),
                ],
            )
            .await?;

        Ok(LoginResult {
            version: reply.field(FieldId::Vers).map(Field::as_u16),
            banner_id: reply.field(FieldId::CommunityBannerID).map(Field::as_u16),
            server_name: reply.string(FieldId::ServerName).map(Into::into),
        })
    }

    /// Accept the server's agreement, completing login, [`myTran_Agreed`] (121).
    ///
    /// [`myTran_Agreed`]: hotline_proto::Opcode::Agreed
    pub async fn agree(&self, info: &ClientUserInfo) -> Result<()> {
        self.request(Opcode::Agreed, info.fields()).await?;
        Ok(())
    }

    /// Send a public chat message, [`myTran_ChatSend`] (105).
    /// The server sends no reply.
    ///
    /// [`myTran_ChatSend`]: hotline_proto::Opcode::ChatSend
    pub async fn send_chat(&self, message: &str) -> Result<()> {
        self.send_without_reply(
            Opcode::ChatSend,
            vec![Field::string(FieldId::Data, message)],
        )
        .await
    }

    /// Send a message to the private chat room `chat_id`,
    /// [`myTran_ChatSend`] (105). The server sends no reply.
    ///
    /// [`myTran_ChatSend`]: hotline_proto::Opcode::ChatSend
    pub async fn send_room_chat(&self, chat_id: u32, message: &str) -> Result<()> {
        self.send_without_reply(
            Opcode::ChatSend,
            vec![
                Field::string(FieldId::Data, message),
                Field::u32(FieldId::ChatID, chat_id),
            ],
        )
        .await
    }

    /// Create a private chat room and invite `user_id` to it,
    /// [`myTran_InviteNewChat`] (112).
    ///
    /// [`myTran_InviteNewChat`]: hotline_proto::Opcode::InviteNewChat
    pub async fn invite_new_chat(&self, user_id: u16) -> Result<JoinedChat> {
        let reply = self
            .request(
                Opcode::InviteNewChat,
                vec![Field::u16(FieldId::UserID, user_id)],
            )
            .await?;
        Ok(JoinedChat {
            id: chat_id(&reply)?,
            subject: Box::default(),
            users: reply.user_entry().into_iter().collect(),
        })
    }

    /// Invite `user_id` to the private chat room `chat_id`,
    /// [`myTran_InviteToChat`] (113). The server sends no reply.
    ///
    /// [`myTran_InviteToChat`]: hotline_proto::Opcode::InviteToChat
    pub async fn invite_to_chat(&self, chat_id: u32, user_id: u16) -> Result<()> {
        self.send_without_reply(
            Opcode::InviteToChat,
            vec![
                Field::u32(FieldId::ChatID, chat_id),
                Field::u16(FieldId::UserID, user_id),
            ],
        )
        .await
    }

    /// Decline an invitation to the private chat room `chat_id`,
    /// [`myTran_RejectChatInvite`] (114). The server sends no reply.
    ///
    /// [`myTran_RejectChatInvite`]: hotline_proto::Opcode::RejectChatInvite
    pub async fn reject_chat_invite(&self, chat_id: u32) -> Result<()> {
        self.send_without_reply(
            Opcode::RejectChatInvite,
            vec![Field::u32(FieldId::ChatID, chat_id)],
        )
        .await
    }

    /// Join the private chat room `chat_id`, [`myTran_JoinChat`] (115).
    ///
    /// [`myTran_JoinChat`]: hotline_proto::Opcode::JoinChat
    pub async fn join_chat(&self, chat_id: u32) -> Result<JoinedChat> {
        let reply = self
            .request(Opcode::JoinChat, vec![Field::u32(FieldId::ChatID, chat_id)])
            .await?;
        Ok(JoinedChat {
            id: chat_id,
            subject: reply
                .string(FieldId::ChatSubject)
                .unwrap_or_default()
                .into(),
            users: reply.user_list_entries()?,
        })
    }

    /// Leave the private chat room `chat_id`, [`myTran_LeaveChat`] (116).
    /// The server sends no reply.
    ///
    /// [`myTran_LeaveChat`]: hotline_proto::Opcode::LeaveChat
    pub async fn leave_chat(&self, chat_id: u32) -> Result<()> {
        self.send_without_reply(
            Opcode::LeaveChat,
            vec![Field::u32(FieldId::ChatID, chat_id)],
        )
        .await
    }

    /// Set the subject of the private chat room `chat_id`,
    /// [`myTran_SetChatSubject`] (120). The server sends no reply.
    ///
    /// [`myTran_SetChatSubject`]: hotline_proto::Opcode::SetChatSubject
    pub async fn set_chat_subject(&self, chat_id: u32, subject: &str) -> Result<()> {
        self.send_without_reply(
            Opcode::SetChatSubject,
            vec![
                Field::u32(FieldId::ChatID, chat_id),
                Field::string(FieldId::ChatSubject, subject),
            ],
        )
        .await
    }

    /// Send a request that gets no reply.
    async fn send_without_reply(
        &self,
        opcode: Opcode,
        fields: Vec<Field<Built<'_>>>,
    ) -> Result<()> {
        let tx = Transaction::request(opcode, fields);
        self.send(tx).await
    }

    /// Write `tx` and note the traffic.
    async fn send(&self, tx: Transaction<OutgoingRequest<'_>>) -> Result<()> {
        self.writer.sink.lock().await.send_request(tx).await?;
        self.shared.touch();
        Ok(())
    }

    /// Close the connection. The server then ends it, and each later
    /// request fails.
    pub async fn close(&self) -> Result<()> {
        self.writer.sink.lock().await.close().await?;
        Ok(())
    }

    /// When a transaction last went either way on the connection.
    pub fn last_traffic(&self) -> Instant {
        let nanos = self.shared.last_traffic.load(Ordering::Relaxed);
        let connected = self.shared.connected;
        connected
            .checked_add(Duration::from_nanos(nanos))
            .unwrap_or(connected)
    }

    /// Tell the server that the connection is in use,
    /// [`myTran_KeepConnectionAlive`] (500). The reply is not checked.
    ///
    /// [`myTran_KeepConnectionAlive`]: hotline_proto::Opcode::KeepConnectionAlive
    pub async fn keep_connection_alive(&self) -> Result<()> {
        self.request_unchecked(Opcode::KeepConnectionAlive, Vec::new())
            .await?;
        Ok(())
    }

    /// Send a private message to `user_id`, [`myTran_SendInstantMsg`] (108).
    /// A reply sends the message it answers in `quote`, as
    /// [`myField_QuotingMsg`] (214), when `quote` is not empty.
    ///
    /// [`myTran_SendInstantMsg`]: hotline_proto::Opcode::SendInstantMsg
    /// [`myField_QuotingMsg`]: hotline_proto::FieldId::QuotingMsg
    pub async fn send_instant_msg(
        &self,
        user_id: u16,
        message: &str,
        quote: Option<&str>,
    ) -> Result<()> {
        let quote = quote
            .filter(|quote| !quote.is_empty())
            .map(|quote| Field::string(FieldId::QuotingMsg, quote));
        self.request(
            Opcode::SendInstantMsg,
            [
                Field::u16(FieldId::UserID, user_id),
                Field::u16(FieldId::Options, MsgOption::UserMessage.into()),
                Field::string(FieldId::Data, message),
            ]
            .into_iter()
            .chain(quote)
            .collect(),
        )
        .await?;
        Ok(())
    }

    /// Disconnect `user_id`, with `ban` on the user's address,
    /// [`myTran_DisconnectUser`] (110). A permanent ban also sends `name`
    /// in [`myField_Data`] (101).
    ///
    /// [`myTran_DisconnectUser`]: hotline_proto::Opcode::DisconnectUser
    /// [`myField_Data`]: hotline_proto::FieldId::Data
    pub async fn disconnect_user(&self, user_id: u16, name: &str, ban: Ban) -> Result<()> {
        let mut fields = vec![Field::u16(FieldId::UserID, user_id)];
        if let Some(options) = ban.options() {
            fields.push(Field::u16(FieldId::Options, options));
        }
        if ban == Ban::Permanent && !name.is_empty() {
            fields.push(Field::string(FieldId::Data, name));
        }
        self.request(Opcode::DisconnectUser, fields).await?;
        Ok(())
    }

    /// Send `message` to every connected user, [`myTran_UserBroadcast`] (355).
    ///
    /// [`myTran_UserBroadcast`]: hotline_proto::Opcode::UserBroadcast
    pub async fn user_broadcast(&self, message: &str) -> Result<()> {
        self.request(
            Opcode::UserBroadcast,
            vec![Field::string(FieldId::Data, message)],
        )
        .await?;
        Ok(())
    }

    /// Fetch the connected-user list, [`myTran_GetUserNameList`] (300).
    ///
    /// [`myTran_GetUserNameList`]: hotline_proto::Opcode::GetUserNameList
    pub async fn get_user_name_list(&self) -> Result<Vec<UserNameWithInfo>> {
        let reply = self.request(Opcode::GetUserNameList, vec![]).await?;
        let users = reply.user_list_entries()?;
        Ok(users)
    }

    /// Change this user's name, icon, and options after login,
    /// [`myTran_SetClientUserInfo`] (304). The server sends no reply.
    ///
    /// [`myTran_SetClientUserInfo`]: hotline_proto::Opcode::SetClientUserInfo
    pub async fn set_client_user_info(&self, info: &ClientUserInfo) -> Result<()> {
        self.send_without_reply(Opcode::SetClientUserInfo, info.fields())
            .await
    }

    /// Fetch `user_id`'s info text, [`myTran_GetClientInfoText`] (303).
    ///
    /// [`myTran_GetClientInfoText`]: hotline_proto::Opcode::GetClientInfoText
    pub async fn get_client_info_text(&self, user_id: u16) -> Result<ClientInfoText> {
        let reply = self
            .request(
                Opcode::GetClientInfoText,
                vec![Field::u16(FieldId::UserID, user_id)],
            )
            .await?;
        Ok(ClientInfoText {
            name: reply.string(FieldId::UserName).unwrap_or_default().into(),
            text: reply.string(FieldId::Data).unwrap_or_default().into(),
        })
    }

    /// Fetch the classic news text, [`myTran_GetMsgs`] (101).
    ///
    /// [`myTran_GetMsgs`]: hotline_proto::Opcode::GetMsgs
    pub async fn get_msgs(&self) -> Result<String> {
        let reply = self.request(Opcode::GetMsgs, vec![]).await?;
        Ok(reply.string(FieldId::Data).unwrap_or_default())
    }

    /// Post to the classic news, [`myTran_OldPostNews`] (103).
    ///
    /// [`myTran_OldPostNews`]: hotline_proto::Opcode::OldPostNews
    pub async fn old_post_news(&self, text: &str) -> Result<()> {
        self.request(
            Opcode::OldPostNews,
            vec![Field::string(FieldId::Data, text)],
        )
        .await?;
        Ok(())
    }

    /// Fetch the listing of the folder at `path`, [`myTran_GetFileNameList`] (200).
    ///
    /// [`myTran_GetFileNameList`]: hotline_proto::Opcode::GetFileNameList
    pub async fn get_file_name_list(&self, path: &HlPath) -> Result<Vec<FileNameWithInfo>> {
        let fields = fields![Field::path(FieldId::FilePath, path)];
        let reply = self.request(Opcode::GetFileNameList, fields).await?;
        let files = reply.file_list_entries()?;
        Ok(files)
    }

    /// Ask to download the file `name` in the folder at `path`,
    /// [`myTran_DownloadFile`] (202). An `offset` above 0 sends
    /// [`myField_FileResumeData`] (203), so the server sends only the data
    /// from `offset` on. [`FileDownload::receive`] then reads it.
    ///
    /// [`myTran_DownloadFile`]: hotline_proto::Opcode::DownloadFile
    /// [`myField_FileResumeData`]: hotline_proto::FieldId::FileResumeData
    pub async fn download_file(
        &self,
        path: &HlPath,
        name: &str,
        offset: u32,
    ) -> Result<FileDownload> {
        let fields = fields![
            Field::string(FieldId::FileName, name),
            Field::path(FieldId::FilePath, path),
            (offset > 0).then(|| Field::bytes(
                FieldId::FileResumeData,
                types::ResumeData {
                    data: offset,
                    resource: 0,
                }
                .encode(),
            )),
        ];
        let reply = self.request(Opcode::DownloadFile, fields).await?;
        let u32_field = |id| reply.field(id).map(Field::as_u32);
        Ok(FileDownload {
            file_size: u32_field(FieldId::FileSize).unwrap_or_default(),
            waiting_count: u32_field(FieldId::WaitingCount).unwrap_or_default(),
            reference: reference(&reply)?,
            transfer_addr: self.transfer_addr()?,
            encoding: self.encoding.get(),
        })
    }

    /// Cancel the download `reference` while it waits in the server's queue,
    /// [`myTran_KillDownload`] (214).
    ///
    /// [`myTran_KillDownload`]: hotline_proto::Opcode::KillDownload
    pub async fn kill_download(&self, reference: u32) -> Result<()> {
        self.request(
            Opcode::KillDownload,
            vec![Field::u32(FieldId::RefNum, reference)],
        )
        .await?;
        Ok(())
    }

    /// Ask to download the folder `name` in the folder at `path`, with
    /// everything inside it, [`myTran_DownloadFldr`] (210).
    /// [`FolderDownload::open`] then starts it.
    ///
    /// [`myTran_DownloadFldr`]: hotline_proto::Opcode::DownloadFldr
    pub async fn download_folder(&self, path: &HlPath, name: &str) -> Result<FolderDownload> {
        let fields = fields![
            Field::string(FieldId::FileName, name),
            Field::path(FieldId::FilePath, path),
        ];
        let reply = self.request(Opcode::DownloadFldr, fields).await?;
        let u32_field = |id| reply.field(id).map(Field::as_u32);
        let item_count = u32_field(FieldId::FldrItemCount).unwrap_or_default();
        Ok(FolderDownload {
            item_count,
            transfer_size: u32_field(FieldId::TransferSize).unwrap_or_default(),
            waiting_count: u32_field(FieldId::WaitingCount).unwrap_or_default(),
            reference: (item_count > 0).then(|| reference(&reply)).transpose()?,
            transfer_addr: self.transfer_addr()?,
            encoding: self.encoding.get(),
        })
    }

    /// Ask to upload `file_size` bytes as the file `name` in the folder at
    /// `path`, [`myTran_UploadFile`] (203). With `resume`, the upload continues
    /// the server's partial upload, and [`FileUpload::offset`] tells where.
    /// [`FileUpload::send`] then sends it.
    ///
    /// [`myTran_UploadFile`]: hotline_proto::Opcode::UploadFile
    pub async fn upload_file(
        &self,
        path: &HlPath,
        name: &str,
        file_size: u64,
        resume: bool,
    ) -> Result<FileUpload> {
        let (file_size, transfer_size) = u32::try_from(file_size)
            .ok()
            .and_then(|size| {
                let transfer_size = FileUpload::transfer_size(size)?;
                Some((size, transfer_size))
            })
            .ok_or_else(|| {
                std::io::Error::new(std::io::ErrorKind::InvalidInput, "the file is too large")
            })?;
        let fields = fields![
            Field::string(FieldId::FileName, name),
            Field::path(FieldId::FilePath, path),
            if resume {
                Field::u16(FieldId::FileXferOptions, RESUME)
            } else {
                Field::u32(FieldId::TransferSize, transfer_size)
            },
        ];
        let reply = self.request(Opcode::UploadFile, fields).await?;
        let offset = if resume {
            let field = reply
                .field(FieldId::FileResumeData)
                .ok_or(ClientError::MissingField(FieldId::FileResumeData))?;
            types::ResumeData::decode(field.as_bytes())?
                .data
                .min(file_size)
        } else {
            0
        };
        Ok(FileUpload {
            reference: reference(&reply)?,
            file_size,
            offset,
            transfer_addr: self.transfer_addr()?,
        })
    }

    /// Ask to upload a folder of `item_count` files and folders, with
    /// `total_size` bytes of file data, as the folder `name` in the folder at
    /// `path`, [`myTran_UploadFldr`] (213). With `resume`, the upload goes
    /// into the server's existing folder. [`FolderUpload::open`] then starts
    /// it. It sends the low 32 bits of `total_size`.
    ///
    /// [`myTran_UploadFldr`]: hotline_proto::Opcode::UploadFldr
    pub async fn upload_folder(
        &self,
        path: &HlPath,
        name: &str,
        item_count: u32,
        total_size: u64,
        resume: bool,
    ) -> Result<FolderUpload> {
        let total_size = total_size as u32;
        let fields = fields![
            Field::string(FieldId::FileName, name),
            Field::path(FieldId::FilePath, path),
            Field::u32(FieldId::TransferSize, total_size),
            Field::u32(FieldId::FldrItemCount, item_count),
            resume.then_some(Field::u16(FieldId::FileXferOptions, RESUME)),
        ];
        let reply = self.request(Opcode::UploadFldr, fields).await?;
        Ok(FolderUpload {
            reference: (item_count > 0).then(|| reference(&reply)).transpose()?,
            item_count,
            transfer_addr: self.transfer_addr()?,
            encoding: self.encoding.get(),
        })
    }

    /// The server's `HTXF` address, one port above the transaction port.
    fn transfer_addr(&self) -> Result<SocketAddr> {
        let port = self.peer.port().checked_add(1).ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::AddrNotAvailable,
                "no transfer port above 65535",
            )
        })?;
        Ok(SocketAddr::new(self.peer.ip(), port))
    }
}

/// Connect to the `HTXF` address `addr` and send `header`.
pub(crate) async fn open_transfer(addr: SocketAddr, header: HtxfHeader) -> Result<TcpStream> {
    let mut stream = TcpStream::connect(addr).await?;
    // Avoids Nagle delaying small writes behind the server's ACKs.
    let _ = stream.set_nodelay(true);
    stream.write_all(&header.encode()).await?;
    Ok(stream)
}

/// A chat reply's [`myField_ChatID`] (114).
///
/// [`myField_ChatID`]: hotline_proto::FieldId::ChatID
fn chat_id(reply: &Transaction<IncomingReply>) -> Result<u32> {
    reply
        .field(FieldId::ChatID)
        .map(Field::as_u32)
        .ok_or(ClientError::MissingField(FieldId::ChatID))
}

/// A transfer reply's [`myField_RefNum`] (107).
///
/// [`myField_RefNum`]: hotline_proto::FieldId::RefNum
fn reference(reply: &Transaction<IncomingReply>) -> Result<u32> {
    reply
        .field(FieldId::RefNum)
        .map(Field::as_u32)
        .ok_or(ClientError::MissingField(FieldId::RefNum))
}

impl Shared {
    /// Move `last_traffic` forward to now.
    fn touch(&self) {
        let nanos = u64::try_from(self.connected.elapsed().as_nanos()).unwrap_or(u64::MAX);
        self.last_traffic.fetch_max(nanos, Ordering::Relaxed);
    }

    /// Put `event` on the event stream, if the stream is open.
    fn send_event(&self, event: ClientEvent) {
        if let Some(events) = self.events.upgrade() {
            let _ = events.send(event);
        }
    }
}

/// Forwards each request the server sends until the connection ends.
async fn read_loop(
    mut reader: FramedRead<OwnedReadHalf, TransactionCodec<Client>>,
    shared: Arc<Shared>,
    events: mpsc::UnboundedSender<ClientEvent>,
) {
    while let Some(Ok(tx)) = reader.next().await {
        shared.touch();
        match tx {
            Incoming::Request(request) => {
                let _ = events.send(ClientEvent::Request(request));
            }
            Incoming::Reply(reply) => {
                let sender = match &mut *shared.pending.lock().await {
                    PendingState::Open(map) => map.remove(&reply.id()),
                    PendingState::Closed => None,
                };
                if let Some(sender) = sender {
                    let _ = sender.send(reply);
                }
            }
        }
    }

    // Swapping in Closed under the same lock request() checks is what
    // makes this race-free.
    let old = std::mem::replace(&mut *shared.pending.lock().await, PendingState::Closed);
    drop(old); // dropping each sender fails its matching reply_rx.await
}

#[cfg(test)]
mod tests {
    use anyhow::Context;
    use hotline_proto::{IncomingRequest, OutgoingReply};

    use super::*;

    #[tokio::test]
    async fn read_loop_drops_a_reply_that_no_request_waits_for() -> anyhow::Result<()> {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let stream = TcpStream::connect(listener.local_addr()?).await?;
        let (server, _) = listener.accept().await?;
        let (read_half, _write_half) = stream.into_split();
        let reader = FramedRead::new(
            read_half,
            TransactionCodec::for_client(EncodingHandle::default()),
        );
        let (events_tx, mut events) = mpsc::unbounded_channel();
        let shared = Arc::new(Shared {
            pending: Mutex::new(PendingState::Open(HashMap::new())),
            connected: Instant::now(),
            last_traffic: AtomicU64::new(0),
            events: events_tx.downgrade(),
        });
        tokio::spawn(read_loop(reader, shared, events_tx));

        let mut server = FramedWrite::new(
            server,
            TransactionCodec::for_server(EncodingHandle::default()),
        );
        let request = Transaction::request(Opcode::Login, vec![]).with_id(9);
        let request = request.received(hotline_proto::text_encoding::DEFAULT)?;
        server.send(request.reply(vec![])).await?;
        server
            .send(Transaction::request(Opcode::ServerMsg, vec![]))
            .await?;

        let event = events.recv().await.context("the channel closed")?;
        let ClientEvent::Request(server_msg) = event else {
            anyhow::bail!("{event:?} is not a request");
        };
        assert_eq!(server_msg.opcode(), Opcode::ServerMsg);
        Ok(())
    }

    /// A server on a free port that does the handshake and answers one
    /// request with `reply`.
    async fn answer_once(
        reply: impl FnOnce(&Transaction<IncomingRequest>) -> Transaction<OutgoingReply> + Send + 'static,
    ) -> anyhow::Result<SocketAddr> {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        tokio::spawn(serve_once(listener, reply));
        Ok(addr)
    }

    /// Accept one connection on `listener`, and answer its first request
    /// with `reply`.
    async fn serve_once(
        listener: tokio::net::TcpListener,
        reply: impl FnOnce(&Transaction<IncomingRequest>) -> Transaction<OutgoingReply>,
    ) -> anyhow::Result<()> {
        let (mut stream, _) = listener.accept().await?;
        let mut handshake = [0; ClientHandshake::LEN];
        stream.read_exact(&mut handshake).await?;
        stream.write_all(&ServerHandshake::OK.encode()).await?;
        let (read_half, write_half) = stream.into_split();
        let mut reader = FramedRead::new(
            read_half,
            TransactionCodec::for_server(EncodingHandle::default()),
        );
        let mut writer = FramedWrite::new(
            write_half,
            TransactionCodec::for_server(EncodingHandle::default()),
        );
        let Some(Incoming::Request(request)) = reader.next().await.transpose()? else {
            anyhow::bail!("no request");
        };
        writer.send(reply(&request)).await?;
        // Keep the connection open until the client closes it.
        while reader.next().await.is_some() {}
        Ok(())
    }

    #[tokio::test]
    async fn request_sends_the_error_text_of_a_reply_with_no_error_as_an_event()
    -> anyhow::Result<()> {
        let addr =
            answer_once(|request| request.reply(vec![Field::string(FieldId::ErrorText, "note")]))
                .await?;
        let (client, mut events) = HotlineClient::connect(addr).await?;
        client.request(Opcode::GetMsgs, vec![]).await?;
        let event = events.recv().await.context("the channel closed")?;
        let ClientEvent::ErrorText(text) = event else {
            anyhow::bail!("{event:?} is not an error text");
        };
        assert_eq!(text, "note");
        Ok(())
    }

    #[tokio::test]
    async fn request_gives_the_error_text_of_an_error_in_the_error() -> anyhow::Result<()> {
        let addr = answer_once(|request| request.reply_error("no")).await?;
        let (client, mut events) = HotlineClient::connect(addr).await?;
        let result = client.request(Opcode::GetMsgs, vec![]).await;
        assert!(
            matches!(&result, Err(ClientError::Server(Some(text))) if text == "no"),
            "{result:?}"
        );
        client.close().await?;
        assert!(events.recv().await.is_none());
        Ok(())
    }

    #[tokio::test]
    async fn move_file_sends_no_path_field_for_the_root() -> anyhow::Result<()> {
        let addr = answer_once(|request| {
            assert!(request.field(FieldId::FilePath).is_none());
            assert!(request.field(FieldId::FileNewPath).is_some());
            request.reply(vec![])
        })
        .await?;
        let (client, _events) = HotlineClient::connect(addr).await?;
        let (root, games) = (HlPath::default(), HlPath::new(["Games"]));
        client.move_file(&root, "a.txt", &games).await?;
        Ok(())
    }

    #[tokio::test]
    async fn keep_connection_alive_does_not_check_the_reply() -> anyhow::Result<()> {
        let addr = answer_once(|request| request.reply_error("no")).await?;
        let (client, mut events) = HotlineClient::connect(addr).await?;
        client.keep_connection_alive().await?;
        client.close().await?;
        assert!(events.recv().await.is_none());
        Ok(())
    }

    #[test]
    fn server_error_with_no_text_shows_unknown_error() {
        let error = ClientError::Server(None);
        assert_eq!(error.to_string(), "server error: unknown error");
    }

    #[tokio::test]
    async fn send_instant_msg_skips_an_empty_quote() -> anyhow::Result<()> {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await?;
            let mut handshake = [0; ClientHandshake::LEN];
            stream.read_exact(&mut handshake).await?;
            stream.write_all(&ServerHandshake::OK.encode()).await?;
            let mut requests = FramedRead::new(
                stream,
                TransactionCodec::for_server(EncodingHandle::default()),
            );
            let request = requests.next().await.context("no request")??;
            anyhow::Ok(request)
        });

        let (client, _events) = HotlineClient::connect(addr).await?;
        let send = tokio::spawn(async move { client.send_instant_msg(2, "hi", Some("")).await });

        let request = server.await??;
        assert!(request.field(FieldId::Data).is_some());
        assert!(request.field(FieldId::QuotingMsg).is_none());
        send.abort();
        Ok(())
    }
}
