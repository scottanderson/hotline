//! File listing, transfer setup, and file/folder maintenance.

use std::sync::Arc;
use std::time::SystemTime;

use hotline_proto::FieldId;
use hotline_proto::consts::Access;
use hotline_proto::htxf::{self, ForkHeader, ResumedFork};
use hotline_proto::types::{self, HlPath};
use hotline_proto::{Encode, Field, IncomingRequest, Outgoing, Transaction};

use super::connection::{Reply, Session};
use crate::account::AccessExtra;
use crate::activity::Activity;
use crate::file::{FileRequester, creator_name, type_name};
use crate::state::{
    FileTransfer, FolderTransfer, PendingTransfer, SharedState, TransferDirection, TransferKind,
    TransferRef, TransferTarget,
};

impl Session {
    /// [`myTran_GetFileNameList`] (200)
    ///
    /// [`myTran_GetFileNameList`]: hotline_proto::Opcode::GetFileNameList
    pub(super) async fn on_get_file_name_list(
        &self,
        tx: &Transaction<IncomingRequest>,
        state: &SharedState,
    ) -> Reply {
        if !self.access_extra.contains(AccessExtra::FILE_LIST) {
            let reason = "You are not allowed to list files.";
            Err(reason)?;
        }

        // `myField_FilePath` (202) is optional in the request; root is assumed
        // when absent.
        let encoding = self.encoding();
        let dir = match tx.file_path(FieldId::FilePath) {
            Some(Ok(dir)) => dir,
            Some(Err(_)) => {
                Err("Cannot get file list because the specified folder could not be found.")?
            }
            None => HlPath::default(),
        };

        let requester = FileRequester { login: &self.login };
        let entries = state.list_files(requester, &dir, self.access).await?;
        let fields = entries
            .into_iter()
            .map(|entry| Field::bytes(FieldId::FileNameWithInfo, entry.encode(encoding)))
            .collect();
        Ok(vec![Outgoing::from(tx.reply(fields))])
    }

    /// Decode a path field, [`myField_FilePath`] (202) or [`myField_FileNewPath`]
    /// (212).
    /// An absent field is the root directory.
    ///
    /// [`myField_FilePath`]: hotline_proto::FieldId::FilePath
    /// [`myField_FileNewPath`]: hotline_proto::FieldId::FileNewPath
    pub(super) fn path_field(
        &self,
        tx: &Transaction<IncomingRequest>,
        id: FieldId,
    ) -> std::result::Result<HlPath, &'static str> {
        let encoding = self.encoding();
        match tx
            .field(id)
            .map(|field| HlPath::decode(field.as_bytes(), encoding))
        {
            Some(Ok(path)) => Ok(path),
            Some(Err(_)) => Err("malformed file path"),
            None => Ok(HlPath::default()),
        }
    }

    /// A request's target: [`myField_FileName`] (201) in the folder
    /// [`myField_FilePath`] (202). With no name, the target is the last name
    /// of the path.
    ///
    /// [`myField_FileName`]: hotline_proto::FieldId::FileName
    /// [`myField_FilePath`]: hotline_proto::FieldId::FilePath
    pub(super) fn file_name_and_dir(
        &self,
        tx: &Transaction<IncomingRequest>,
    ) -> std::result::Result<(String, HlPath), &'static str> {
        let path = self.path_field(tx, FieldId::FilePath)?;
        if let Some(name) = tx.string(FieldId::FileName).filter(|name| !name.is_empty()) {
            return Ok((name, path));
        }
        let (dir, name) = path.split_last();
        Ok((name, dir))
    }

    /// An upload's [`myField_FileName`] (201) and its folder,
    /// [`myField_FilePath`] (202).
    ///
    /// [`myField_FileName`]: hotline_proto::FieldId::FileName
    /// [`myField_FilePath`]: hotline_proto::FieldId::FilePath
    fn upload_name_and_dir(
        &self,
        tx: &Transaction<IncomingRequest>,
    ) -> std::result::Result<(String, HlPath), &'static str> {
        let name = tx.string(FieldId::FileName).unwrap_or_default();
        let path = self.path_field(tx, FieldId::FilePath)?;
        Ok((name, path))
    }

    /// [`myTran_DownloadFile`] (202): start a download. Allocates a transfer
    /// reference and tells the client the total byte count (flattened-object
    /// overhead plus the data and resource forks) to expect on the data
    /// connection. A client resuming an interrupted download sends
    /// [`myField_FileResumeData`] (203) with the byte count of each fork it
    /// already has; those bytes are skipped, though the flattened-object header
    /// is always resent. A raw request for an empty file gets only a zero
    /// [`myField_TransferSize`] (108).
    ///
    /// [`myTran_DownloadFile`]: hotline_proto::Opcode::DownloadFile
    /// [`myField_TransferSize`]: hotline_proto::FieldId::TransferSize
    /// [`myField_FileResumeData`]: hotline_proto::FieldId::FileResumeData
    pub(super) async fn on_download_file(
        &self,
        tx: &Transaction<IncomingRequest>,
        state: &Arc<SharedState>,
    ) -> Reply {
        if !self.access.contains(Access::DOWNLOAD_FILE) {
            let reason = "You are not allowed to download files.";
            Err(reason)?;
        }

        let (name, dir) = self.file_name_and_dir(tx)?;
        let requester = FileRequester { login: &self.login };
        let store = state.files_for(&self.login).await?;
        let data_size = state
            .file_size(&*store, requester, &dir, &name, self.access)
            .await?;

        // `myField_FileXferOptions` (204) == 2 requests the raw file bytes with
        // no resume support.
        let raw = tx.field(FieldId::FileXferOptions).map(Field::as_u32) == Some(2);
        let details = store.details(requester, &dir, &name).await;
        let resource_fork_size = details.resource_fork_size;
        // The size of both forks, in the low 32 bits of the sum.
        let file_size = data_size.wrapping_add(resource_fork_size) as u32;
        if raw && file_size == 0 {
            return Ok(vec![Outgoing::from(
                tx.reply(vec![Field::u32(FieldId::TransferSize, 0)]),
            )]);
        }
        let info = if raw {
            Vec::new()
        } else {
            state.info_fork(details, &name, self.encoding())
        };
        let resource_size = if raw { 0 } else { resource_fork_size };
        let (data, resource) = match tx.field(FieldId::FileResumeData) {
            Some(field) if !raw => match types::ResumeData::decode(field.as_bytes()) {
                Ok(resume) => (
                    ResumedFork::new(data_size, resume.data.into()),
                    ResumedFork::new(resource_size, resume.resource.into()),
                ),
                Err(_) => Err("Resume data is invalid.")?,
            },
            _ => (
                ResumedFork::whole(data_size),
                ResumedFork::whole(resource_size),
            ),
        };
        let total_size = if raw {
            data_size
        } else {
            let header_len = htxf::flat_file_header_len(info.len()).saturating_add(ForkHeader::LEN);
            (header_len as u64)
                .saturating_add(data.len())
                .saturating_add(resource.len())
        };
        let too_large = |_| format!("Cannot download “{name}” because it is larger than 4 GiB.");
        u32::try_from(data_size).map_err(too_large)?;
        let transfer_size = u32::try_from(total_size).map_err(too_large)?;
        let kind = TransferKind::File(FileTransfer {
            target: TransferTarget {
                login: self.login.clone(),
                store,
                dir,
                name: name.as_str().into(),
            },
            raw,
            encoding: self.encoding(),
            info,
            resource_size,
            resource_offset: resource.offset(),
        });
        let mut fields = vec![
            Field::u32(FieldId::TransferSize, transfer_size),
            Field::u32(FieldId::FileSize, file_size),
        ];
        fields.extend(
            self.register_download(kind, data_size, data.offset(), state)
                .await,
        );
        self.record_activity(Activity::Download { name: name.into() }, state)
            .await;
        Ok(vec![Outgoing::from(tx.reply(fields))])
    }

    /// Register and admit a download. Returns its [`myField_RefNum`] (107)
    /// field, then [`myField_WaitingCount`] (116) if it is queued.
    ///
    /// [`myField_RefNum`]: hotline_proto::FieldId::RefNum
    /// [`myField_WaitingCount`]: hotline_proto::FieldId::WaitingCount
    async fn register_download(
        &self,
        kind: TransferKind,
        size: u64,
        resume_offset: u64,
        state: &Arc<SharedState>,
    ) -> Vec<Field> {
        let reference = state
            .register_transfer(PendingTransfer {
                kind,
                direction: TransferDirection::Get,
                size,
                resume_offset,
                client_ip: self.remote_addr.ip(),
                user_id: self.user_id,
            })
            .await;
        let waiting_count = state.admit_download(reference, self.user_id);
        let mut fields = vec![Field::u32(FieldId::RefNum, reference.0)];
        if waiting_count > 0 {
            fields.push(Field::u32(FieldId::WaitingCount, waiting_count));
        }
        fields
    }

    /// [`myTran_DownloadBanner`] (212): request the server banner image over
    /// `HTXF`, the same download-reference-and-second-connection dance as
    /// [`myTran_DownloadFile`] (202). The size is 0 when no image banner is
    /// configured.
    ///
    /// [`myTran_DownloadBanner`]: hotline_proto::Opcode::DownloadBanner
    /// [`myTran_DownloadFile`]: hotline_proto::Opcode::DownloadFile
    pub(super) async fn on_download_banner(
        &self,
        tx: &Transaction<IncomingRequest>,
        state: &Arc<SharedState>,
    ) -> Reply {
        if !self.access_extra.contains(AccessExtra::BANNER_GET) {
            let reason = "You are not allowed to download the server banner.";
            Err(reason)?;
        }
        let (size, reference) = state
            .start_banner_transfer(self.remote_addr.ip(), self.user_id)
            .await;
        Ok(vec![Outgoing::from(tx.reply(vec![
            Field::u32(FieldId::RefNum, reference.0),
            Field::u32(FieldId::TransferSize, size as u32),
        ]))])
    }

    /// [`myTran_UploadFile`] (203): start an upload. The destination must be
    /// under a folder named "Upload" or "Drop Box" unless the account can
    /// upload anywhere. [`myField_FileXferOptions`] (204) == 1 resumes an
    /// interrupted upload instead of rejecting an existing file at the
    /// destination; the reply then also carries [`myField_FileResumeData`] (203)
    /// telling the client how many bytes of each fork to skip.
    ///
    /// [`myTran_UploadFile`]: hotline_proto::Opcode::UploadFile
    /// [`myField_FileXferOptions`]: hotline_proto::FieldId::FileXferOptions
    /// [`myField_FileResumeData`]: hotline_proto::FieldId::FileResumeData
    pub(super) async fn on_upload_file(
        &self,
        tx: &Transaction<IncomingRequest>,
        state: &Arc<SharedState>,
    ) -> Reply {
        if !self.access.contains(Access::UPLOAD_FILE) {
            let reason = "You are not allowed to upload files.";
            Err(reason)?;
        }

        let (name, dir) = self.upload_name_and_dir(tx)?;
        let requester = FileRequester { login: &self.login };
        let store = state.files_for(&self.login).await?;
        let name = store.stored_name(&name)?;
        let resume = tx.field(FieldId::FileXferOptions).map(Field::as_u32) == Some(1);
        let size = tx
            .field(FieldId::TransferSize)
            .map(Field::as_u32)
            .unwrap_or(0);
        let resume_offset = state
            .authorize_upload(
                &*store,
                requester,
                &dir,
                &name,
                self.access,
                resume,
                size.into(),
            )
            .await?;
        let resource_offset = if resume {
            state
                .partial_resource_fork_size(&*store, requester, &dir, &name)
                .await
        } else {
            0
        };
        let too_large = |_| format!("Cannot resume “{name}” because it is larger than 4 GiB.");
        let data = u32::try_from(resume_offset).map_err(too_large)?;
        let resource = u32::try_from(resource_offset).map_err(too_large)?;

        let reference = state
            .register_transfer(PendingTransfer {
                kind: TransferKind::File(FileTransfer {
                    target: TransferTarget {
                        login: self.login.clone(),
                        store,
                        dir,
                        name: name.as_str().into(),
                    },
                    raw: false,
                    encoding: self.encoding(),
                    info: Vec::new(),
                    resource_size: 0,
                    resource_offset,
                }),
                direction: TransferDirection::Put,
                size: size as u64,
                resume_offset,
                client_ip: self.remote_addr.ip(),
                user_id: self.user_id,
            })
            .await;

        let mut fields = vec![Field::u32(FieldId::RefNum, reference.0)];
        if resume {
            fields.push(Field::bytes(
                FieldId::FileResumeData,
                types::ResumeData { data, resource }.encode().to_vec(),
            ));
        }
        self.record_activity(Activity::Upload { name: name.into() }, state)
            .await;
        Ok(vec![Outgoing::from(tx.reply(fields))])
    }

    /// [`myTran_DownloadFldr`] (210): start a folder download. Replies with the
    /// total byte count of the folder's files and its item count. An empty
    /// folder gets no transfer reference.
    ///
    /// [`myTran_DownloadFldr`]: hotline_proto::Opcode::DownloadFldr
    pub(super) async fn on_download_fldr(
        &self,
        tx: &Transaction<IncomingRequest>,
        state: &Arc<SharedState>,
    ) -> Reply {
        if !self.access.contains(Access::DOWNLOAD_FOLDER) {
            let reason = "You are not allowed to download folders.";
            Err(reason)?;
        }

        let (name, dir) = self.file_name_and_dir(tx)?;
        let requester = FileRequester { login: &self.login };
        let store = state.files_for(&self.login).await?;
        let items = state
            .walk_folder(&*store, requester, &dir, &name, self.access)
            .await?;
        let total_size: u64 = items.iter().map(|item| item.size).sum();
        let item_count = items.len() as u32;
        let mut fields = vec![
            Field::u32(FieldId::TransferSize, total_size as u32),
            Field::u32(FieldId::FldrItemCount, item_count),
        ];
        if items.is_empty() {
            return Ok(vec![Outgoing::from(tx.reply(fields))]);
        }

        let kind = TransferKind::Folder(FolderTransfer {
            target: TransferTarget {
                login: self.login.clone(),
                store,
                dir,
                name: name.as_str().into(),
            },
            items,
            item_count,
            encoding: self.encoding(),
        });
        fields.extend(self.register_download(kind, total_size, 0, state).await);
        self.record_activity(Activity::Download { name: name.into() }, state)
            .await;
        Ok(vec![Outgoing::from(tx.reply(fields))])
    }

    /// [`myTran_UploadFldr`] (213): start a folder upload, creating the folder
    /// right away. The destination rule matches [`myTran_UploadFile`] (203).
    /// [`myField_FileXferOptions`] (204) == 1 resumes into an existing folder
    /// instead. A zero [`myField_FldrItemCount`] (220) gets no transfer
    /// reference.
    ///
    /// [`myTran_UploadFldr`]: hotline_proto::Opcode::UploadFldr
    /// [`myTran_UploadFile`]: hotline_proto::Opcode::UploadFile
    /// [`myField_FileXferOptions`]: hotline_proto::FieldId::FileXferOptions
    /// [`myField_FldrItemCount`]: hotline_proto::FieldId::FldrItemCount
    pub(super) async fn on_upload_fldr(
        &self,
        tx: &Transaction<IncomingRequest>,
        state: &Arc<SharedState>,
    ) -> Reply {
        if !self.access.contains(Access::UPLOAD_FOLDER) {
            let reason = "You are not allowed to upload folders.";
            Err(reason)?;
        }

        let (name, dir) = self.upload_name_and_dir(tx)?;
        let requester = FileRequester { login: &self.login };
        let store = state.files_for(&self.login).await?;
        let name = store.stored_name(&name)?;
        let resume = tx.field(FieldId::FileXferOptions).map(Field::as_u32) == Some(1);
        let size = tx
            .field(FieldId::TransferSize)
            .map(Field::as_u32)
            .unwrap_or(0);
        state
            .start_folder_upload(
                &*store,
                requester,
                &dir,
                &name,
                self.access,
                resume,
                size.into(),
            )
            .await?;

        let item_count = tx
            .field(FieldId::FldrItemCount)
            .map(Field::as_u32)
            .unwrap_or(0);
        if item_count == 0 {
            self.record_activity(Activity::Upload { name: name.into() }, state)
                .await;
            return Ok(vec![Outgoing::from(tx.reply(vec![]))]);
        }
        let reference = state
            .register_transfer(PendingTransfer {
                kind: TransferKind::Folder(FolderTransfer {
                    target: TransferTarget {
                        login: self.login.clone(),
                        store,
                        dir,
                        name: name.as_str().into(),
                    },
                    items: Vec::new(),
                    item_count,
                    encoding: self.encoding(),
                }),
                direction: TransferDirection::Put,
                size: size as u64,
                resume_offset: 0,
                client_ip: self.remote_addr.ip(),
                user_id: self.user_id,
            })
            .await;
        self.record_activity(Activity::Upload { name: name.into() }, state)
            .await;
        Ok(vec![Outgoing::from(
            tx.reply(vec![Field::u32(FieldId::RefNum, reference.0)]),
        )])
    }

    /// [`myTran_KillDownload`] (214): cancel one of this session's downloads,
    /// queued or running.
    ///
    /// [`myTran_KillDownload`]: hotline_proto::Opcode::KillDownload
    pub(super) async fn on_kill_download(
        &self,
        tx: &Transaction<IncomingRequest>,
        state: &Arc<SharedState>,
    ) -> Reply {
        if let Some(reference) = tx
            .field(FieldId::RefNum)
            .map(Field::as_u32)
            .map(TransferRef)
        {
            state.kill_download(reference, self.user_id).await;
        }
        Ok(vec![Outgoing::from(tx.reply(vec![]))])
    }

    /// [`myTran_DeleteFile`] (204): delete a file, or a folder and everything
    /// under it.
    ///
    /// [`myTran_DeleteFile`]: hotline_proto::Opcode::DeleteFile
    pub(super) async fn on_delete_file(
        &self,
        tx: &Transaction<IncomingRequest>,
        state: &SharedState,
    ) -> Reply {
        let (name, dir) = self.file_name_and_dir(tx)?;
        let requester = FileRequester { login: &self.login };
        state
            .delete_file(requester, &dir, &name, self.access)
            .await?;
        Ok(vec![Outgoing::from(tx.reply(vec![]))])
    }

    /// [`myTran_NewFolder`] (205): create a folder.
    ///
    /// [`myTran_NewFolder`]: hotline_proto::Opcode::NewFolder
    pub(super) async fn on_new_folder(
        &self,
        tx: &Transaction<IncomingRequest>,
        state: &SharedState,
    ) -> Reply {
        if !self.access.contains(Access::CREATE_FOLDER) {
            let reason = "You are not allowed to create folders.";
            Err(reason)?;
        }
        let (name, dir) = self.file_name_and_dir(tx)?;
        let requester = FileRequester { login: &self.login };
        let store = state.files_for(&self.login).await?;
        let name = store.stored_name(&name)?;
        state
            .mkdir(&*store, requester, &dir, &name, self.access)
            .await?;
        Ok(vec![Outgoing::from(tx.reply(vec![]))])
    }

    /// [`myTran_GetFileInfo`] (206): fetch a file or folder's metadata. A
    /// type or creator code with a display name sends the name, and any
    /// other sends the code. Only a file sends its size. Comment is sent
    /// when one is stored, cut to [`TextLimits::file_comment`].
    ///
    /// [`myTran_GetFileInfo`]: hotline_proto::Opcode::GetFileInfo
    /// [`TextLimits::file_comment`]: crate::TextLimits::file_comment
    pub(super) async fn on_get_file_info(
        &self,
        tx: &Transaction<IncomingRequest>,
        state: &SharedState,
    ) -> Reply {
        if !self.access_extra.contains(AccessExtra::FILE_GETINFO) {
            let reason = "You are not allowed to view a file's information.";
            Err(reason)?;
        }
        let (name, dir) = self.file_name_and_dir(tx)?;
        let requester = FileRequester { login: &self.login };
        let store = state.files_for(&self.login).await?;
        let info = state
            .file_info(&*store, requester, &dir, &name, self.access)
            .await?;
        let comment = state
            .file_comment(&*store, requester, &dir, &name, self.access)
            .await?;
        let times = store.times(requester, &dir, &name).await;
        let date = |time: Option<SystemTime>| state.file_date(time).encode().to_vec();
        let mut fields = if info.is_folder() {
            vec![
                Field::string(FieldId::FileTypeString, "Folder"),
                Field::string(FieldId::FileCreatorString, "n/a"),
                Field::bytes(FieldId::FileType, info.file_type),
            ]
        } else {
            vec![
                Field::bytes(FieldId::FileType, info.file_type),
                code_field(FieldId::FileTypeString, info.file_type, type_name),
                code_field(FieldId::FileCreatorString, info.creator, creator_name),
                Field::u32(FieldId::FileSize, info.size),
            ]
        };
        fields.push(Field::string(FieldId::FileName, info.name.into_string()));
        if times.created.is_some() {
            fields.push(Field::bytes(FieldId::FileCreateDate, date(times.created)));
        }
        fields.push(Field::bytes(FieldId::FileModifyDate, date(times.modified)));
        if let Some(comment) = comment {
            let comment = self.cut_string(state.policy().text_limits().file_comment, comment);
            fields.push(Field::string(FieldId::FileComment, comment));
        }
        Ok(vec![Outgoing::from(tx.reply(fields))])
    }

    /// [`myTran_SetFileInfo`] (207): set a file or folder's
    /// [`myField_FileComment`] (210), then rename it. A comment sent with a
    /// refused rename is still set. A comment is cut to
    /// [`TextLimits::file_comment`].
    ///
    /// [`myTran_SetFileInfo`]: hotline_proto::Opcode::SetFileInfo
    /// [`myField_FileComment`]: hotline_proto::FieldId::FileComment
    /// [`TextLimits::file_comment`]: crate::TextLimits::file_comment
    pub(super) async fn on_set_file_info(
        &self,
        tx: &Transaction<IncomingRequest>,
        state: &SharedState,
    ) -> Reply {
        let (name, dir) = self.file_name_and_dir(tx)?;
        let requester = FileRequester { login: &self.login };
        let store = state.files_for(&self.login).await?;
        let new_name = tx
            .string(FieldId::FileNewName)
            .filter(|new_name| !new_name.is_empty() && *new_name != name)
            .map(|new_name| store.stored_name(&new_name))
            .transpose()?;
        // A comment of one zero byte clears the comment.
        let comment = tx.string(FieldId::FileComment).map(|comment| {
            let comment = self.cut_string(state.policy().text_limits().file_comment, comment);
            if comment == "\0" {
                String::new()
            } else {
                comment
            }
        });
        if new_name.is_none() && comment.is_none() {
            return Ok(vec![Outgoing::from(tx.reply(vec![]))]);
        }
        if let Some(comment) = &comment
            && let Err(reason) = state
                .set_file_comment(&*store, requester, &dir, &name, comment, self.access)
                .await
        {
            Err(reason)?;
        }
        if let Some(new_name) = &new_name
            && let Err(reason) = state
                .rename_file(&*store, requester, &dir, &name, new_name, self.access)
                .await
        {
            Err(reason)?;
        }
        Ok(vec![Outgoing::from(tx.reply(vec![]))])
    }

    /// [`myTran_MoveFile`] (208): move a file or folder into another folder.
    ///
    /// [`myTran_MoveFile`]: hotline_proto::Opcode::MoveFile
    pub(super) async fn on_move_file(
        &self,
        tx: &Transaction<IncomingRequest>,
        state: &SharedState,
    ) -> Reply {
        let (name, dir) = self.file_name_and_dir(tx)?;
        let to_dir = self.path_field(tx, FieldId::FileNewPath)?;
        let requester = FileRequester { login: &self.login };
        state
            .move_file(requester, &dir, &name, &to_dir, self.access)
            .await?;
        Ok(vec![Outgoing::from(tx.reply(vec![]))])
    }

    /// [`myTran_MakeFileAlias`] (209): create an alias pointing at another file.
    ///
    /// [`myTran_MakeFileAlias`]: hotline_proto::Opcode::MakeFileAlias
    pub(super) async fn on_make_file_alias(
        &self,
        tx: &Transaction<IncomingRequest>,
        state: &SharedState,
    ) -> Reply {
        if !self.access.contains(Access::MAKE_ALIAS) {
            let reason = "You are not allowed to make aliases.";
            Err(reason)?;
        }
        let (name, dir) = self.file_name_and_dir(tx)?;
        let link_dir = self.path_field(tx, FieldId::FileNewPath)?;
        let link_name = tx
            .string(FieldId::FileNewName)
            .unwrap_or_else(|| name.clone());
        let requester = FileRequester { login: &self.login };
        let store = state.files_for(&self.login).await?;
        let link_name = store.stored_name(&link_name)?;
        state
            .symlink_file(
                &*store,
                requester,
                &dir,
                &name,
                &link_dir,
                &link_name,
                self.access,
            )
            .await?;
        Ok(vec![Outgoing::from(tx.reply(vec![]))])
    }
}

/// A field with the display name of `code`, or with `code` itself when it
/// has none.
fn code_field(id: FieldId, code: [u8; 4], name: fn([u8; 4]) -> Option<&'static str>) -> Field {
    name(code).map_or_else(|| Field::bytes(id, code), |name| Field::string(id, name))
}

#[cfg(test)]
mod tests {
    use anyhow::Context;
    use hotline_proto::text_encoding;
    use hotline_proto::{Opcode, TryEncode};

    use super::*;
    use crate::providers::Providers;
    use crate::session::test_support::*;

    #[tokio::test]
    async fn download_banner_denied_without_access_extra_banner_get() -> anyhow::Result<()> {
        let state = state_with_banner(std::sync::Arc::new(TestImageBanner {
            format: *b"JPEG",
            bytes: b"hi".to_vec(),
        }));
        let mut session = test_session("Alice", Access::all());
        session.access_extra.remove(AccessExtra::BANNER_GET);

        let get = request(Opcode::DownloadBanner, 1, vec![])?;
        assert!(session.on_download_banner(&get, &state).await.is_err());
        Ok(())
    }

    #[tokio::test]
    async fn download_banner_replies_with_ref_and_size_and_registers_a_banner_transfer()
    -> anyhow::Result<()> {
        let state = state_with_banner(std::sync::Arc::new(TestImageBanner {
            format: *b"JPEG",
            bytes: b"hello".to_vec(),
        }));
        let mut session = test_session("Alice", Access::all());
        session.access_extra.insert(AccessExtra::BANNER_GET);

        let get = request(Opcode::DownloadBanner, 1, vec![])?;
        let [reply] = session
            .on_download_banner(&get, &state)
            .await
            .map_err(anyhow::Error::msg)?
            .try_into()
            .map_err(|_| anyhow::anyhow!("not one reply"))?;
        assert!(!reply.is_error());

        let reference = reply
            .received(text_encoding::DEFAULT)?
            .field(FieldId::RefNum)
            .map(Field::as_u32)
            .context("no RefNum field")?;
        let size = reply
            .received(text_encoding::DEFAULT)?
            .field(FieldId::TransferSize)
            .map(Field::as_u32)
            .context("no TransferSize field")?;
        assert_eq!(size, 5);

        let transfer = state
            .take_transfer(TransferRef(reference))
            .await
            .context("no transfer has this reference")?;
        assert!(matches!(transfer.kind, TransferKind::Banner));
        assert_eq!(transfer.direction, TransferDirection::Get);
        assert_eq!(transfer.size, 5);
        Ok(())
    }

    #[tokio::test]
    async fn download_banner_sends_size_0_when_only_a_url_banner_is_configured()
    -> anyhow::Result<()> {
        let state = state_with_banner(std::sync::Arc::new(crate::banner::UrlBannerProvider::new(
            "https://example.com/banner.jpg",
        )));
        let mut session = test_session("Alice", Access::all());
        session.access_extra.insert(AccessExtra::BANNER_GET);

        let get = request(Opcode::DownloadBanner, 1, vec![])?;
        let [reply] = session
            .on_download_banner(&get, &state)
            .await
            .map_err(anyhow::Error::msg)?
            .try_into()
            .map_err(|_| anyhow::anyhow!("not one reply"))?;
        assert!(!reply.is_error());
        let received = reply.received(text_encoding::DEFAULT)?;
        assert_eq!(
            received.field(FieldId::TransferSize).map(Field::as_u32),
            Some(0)
        );
        let reference = received
            .field(FieldId::RefNum)
            .map(Field::as_u32)
            .context("no RefNum field")?;
        let transfer = state
            .take_transfer(TransferRef(reference))
            .await
            .context("no transfer has this reference")?;
        assert!(matches!(transfer.kind, TransferKind::Banner));
        assert_eq!(transfer.size, 0);
        Ok(())
    }

    fn state_with_files(files: crate::file::InMemoryFileProvider) -> Arc<SharedState> {
        SharedState::new(Providers {
            files: std::sync::Arc::new(files),
            ..Providers::default()
        })
    }

    /// The bytes of a download of `a.txt` with no comment, other than its forks.
    const A_TXT_HEADER_LEN: u32 =
        (htxf::FLAT_FILE_HEADER_LEN + "a.txt".len() + ForkHeader::LEN) as u32;

    fn state_with_files_and_policy(
        files: crate::file::InMemoryFileProvider,
        policy: impl crate::ServerPolicy + 'static,
    ) -> Arc<SharedState> {
        SharedState::new(Providers {
            files: std::sync::Arc::new(files),
            policy: std::sync::Arc::new(policy),
            ..Providers::default()
        })
    }

    #[tokio::test]
    async fn download_file_denied_without_download_files() -> anyhow::Result<()> {
        let state = state_with_files(crate::file::InMemoryFileProvider::default());
        let session = test_session("Alice", Access::empty());

        let get = request(
            Opcode::DownloadFile,
            1,
            vec![Field::string(FieldId::FileName, "a.txt")],
        )?;
        assert!(session.on_download_file(&get, &state).await.is_err());
        Ok(())
    }

    #[tokio::test]
    async fn download_file_replies_with_ref_and_total_size() -> anyhow::Result<()> {
        let files = crate::file::InMemoryFileProvider::default();
        files.seed(&HlPath::default(), "a.txt", *b"hello")?;
        let state = state_with_files(files);
        let session = test_session("Alice", Access::all());

        let get = request(
            Opcode::DownloadFile,
            1,
            vec![Field::string(FieldId::FileName, "a.txt")],
        )?;
        let [reply] = session
            .on_download_file(&get, &state)
            .await
            .map_err(anyhow::Error::msg)?
            .try_into()
            .map_err(|_| anyhow::anyhow!("not one reply"))?;

        assert!(!reply.is_error());
        let reference = reply
            .received(text_encoding::DEFAULT)?
            .field(FieldId::RefNum)
            .map(Field::as_u32)
            .context("no RefNum field")?;
        let total_size = reply
            .received(text_encoding::DEFAULT)?
            .field(FieldId::TransferSize)
            .map(Field::as_u32)
            .context("no TransferSize field")?;
        assert_eq!(total_size, 5 + A_TXT_HEADER_LEN);
        let file_size = reply
            .received(text_encoding::DEFAULT)?
            .field(FieldId::FileSize)
            .map(Field::as_u32)
            .context("no FileSize field")?;
        assert_eq!(file_size, 5);
        assert_ne!(file_size, total_size);

        let transfer = state
            .take_transfer(TransferRef(reference))
            .await
            .context("no transfer has this reference")?;
        assert_eq!(transfer.direction, TransferDirection::Get);
        assert_eq!(transfer.size, 5);
        assert_eq!(transfer.resume_offset, 0);
        Ok(())
    }

    #[tokio::test]
    async fn download_file_sends_the_finder_info_and_the_comment() -> anyhow::Result<()> {
        use crate::file::FileProvider;

        let files = crate::file::InMemoryFileProvider::default();
        files.seed(&HlPath::default(), "a.txt", *b"hello")?;
        let requester = FileRequester { login: "Alice" };
        let finder_info = crate::file::FinderInfo {
            file_type: *b"ttro",
            creator: *b"ttxt",
            flags: 0x0400,
        };
        files
            .set_finder_info(requester, &HlPath::default(), "a.txt", finder_info)
            .await?;
        files
            .set_comment(requester, &HlPath::default(), "a.txt", "a note")
            .await?;
        let state = state_with_files(files);
        let session = test_session("Alice", Access::all());

        let get = request(
            Opcode::DownloadFile,
            1,
            vec![Field::string(FieldId::FileName, "a.txt")],
        )?;
        let [reply] = session
            .on_download_file(&get, &state)
            .await
            .map_err(anyhow::Error::msg)?
            .try_into()
            .map_err(|_| anyhow::anyhow!("not one reply"))?;

        let reply = reply.received(text_encoding::DEFAULT)?;
        let total_size = reply.field(FieldId::TransferSize).map(Field::as_u32);
        assert_eq!(total_size, Some(5 + A_TXT_HEADER_LEN + 6));
        let reference = reply.field(FieldId::RefNum).map(Field::as_u32);
        let transfer = state
            .take_transfer(TransferRef(reference.context("no reference number")?))
            .await
            .context("no transfer has this reference")?;
        let TransferKind::File(file) = transfer.kind else {
            panic!("expected a file transfer");
        };
        let info = htxf::FlatFileInfo::decode(&file.info, text_encoding::DEFAULT);
        assert_eq!(&info.file_type, b"ttro");
        assert_eq!(&info.creator, b"ttxt");
        assert_eq!(info.platform_flags, 0x0400);
        assert_eq!(info.name, "a.txt");
        assert_eq!(info.comment, "a note");
        Ok(())
    }

    #[tokio::test]
    async fn download_file_reply_carries_no_waiting_count_under_the_download_cap()
    -> anyhow::Result<()> {
        let files = crate::file::InMemoryFileProvider::default();
        files.seed(&HlPath::default(), "a.txt", *b"hello")?;
        let state = state_with_files(files);
        let session = test_session("Alice", Access::all());

        let get = request(
            Opcode::DownloadFile,
            1,
            vec![Field::string(FieldId::FileName, "a.txt")],
        )?;
        let [reply] = session
            .on_download_file(&get, &state)
            .await
            .map_err(anyhow::Error::msg)?
            .try_into()
            .map_err(|_| anyhow::anyhow!("not one reply"))?;
        assert!(reply.field(FieldId::WaitingCount).is_none());
        Ok(())
    }

    /// A kill always replies with no error.
    #[tokio::test]
    async fn kill_download_cancels_this_sessions_download() -> anyhow::Result<()> {
        let files = crate::file::InMemoryFileProvider::default();
        files.seed(&HlPath::default(), "a.txt", *b"hello")?;
        let state = state_with_files(files);
        let session = test_session("Alice", Access::all());
        let get = request(
            Opcode::DownloadFile,
            1,
            vec![Field::string(FieldId::FileName, "a.txt")],
        )?;
        let [reply] = session
            .on_download_file(&get, &state)
            .await
            .map_err(anyhow::Error::msg)?
            .try_into()
            .map_err(|_| anyhow::anyhow!("not one reply"))?;
        let reference = reply
            .received(text_encoding::DEFAULT)?
            .field(FieldId::RefNum)
            .map(Field::as_u32)
            .context("no RefNum field")?;

        let kill = request(
            Opcode::KillDownload,
            2,
            vec![Field::u32(FieldId::RefNum, reference)],
        )?;
        let [reply] = session
            .on_kill_download(&kill, &state)
            .await
            .map_err(anyhow::Error::msg)?
            .try_into()
            .map_err(|_| anyhow::anyhow!("not one reply"))?;

        assert!(!reply.is_error());
        assert!(state.take_transfer(TransferRef(reference)).await.is_none());
        Ok(())
    }

    #[tokio::test]
    async fn download_file_past_the_download_cap_queues_and_reports_waiting_count()
    -> anyhow::Result<()> {
        let files = crate::file::InMemoryFileProvider::default();
        files.seed(&HlPath::default(), "a.txt", *b"hello")?;
        files.seed(&HlPath::default(), "b.txt", *b"world")?;
        let state = state_with_files(files);
        state.set_download_limits(1, 10);
        let mut first_session = test_session("Alice", Access::all());
        first_session.user_id = 1;
        let mut second_session = test_session("Bob", Access::all());
        second_session.user_id = 2;

        let first_get = request(
            Opcode::DownloadFile,
            1,
            vec![Field::string(FieldId::FileName, "a.txt")],
        )?;
        let [first_reply] = first_session
            .on_download_file(&first_get, &state)
            .await
            .map_err(anyhow::Error::msg)?
            .try_into()
            .map_err(|_| anyhow::anyhow!("not one reply"))?;
        assert!(first_reply.field(FieldId::WaitingCount).is_none());

        let second_get = request(
            Opcode::DownloadFile,
            2,
            vec![Field::string(FieldId::FileName, "b.txt")],
        )?;
        let [second_reply] = second_session
            .on_download_file(&second_get, &state)
            .await
            .map_err(anyhow::Error::msg)?
            .try_into()
            .map_err(|_| anyhow::anyhow!("not one reply"))?;
        let waiting_count = second_reply
            .received(text_encoding::DEFAULT)?
            .field(FieldId::WaitingCount)
            .map(Field::as_u32)
            .context("no WaitingCount field")?;
        assert_eq!(waiting_count, 1);

        let mut second_recipient = state.register_recipient(2).await;

        let first_reference = first_reply
            .received(text_encoding::DEFAULT)?
            .field(FieldId::RefNum)
            .map(Field::as_u32)
            .context("no RefNum field")?;
        state
            .release_download_slot(TransferRef(first_reference))
            .await;

        let second_reference = second_reply
            .received(text_encoding::DEFAULT)?
            .field(FieldId::RefNum)
            .map(Field::as_u32)
            .context("no RefNum field")?;

        let info = match second_recipient
            .recv()
            .await
            .context("the channel closed")?
        {
            crate::state::RecipientMessage::Request(tx) => tx,
            other => panic!("expected a DownloadInfo request, got {other:?}"),
        };
        assert_eq!(info.opcode(), Opcode::DownloadInfo);
        assert_eq!(
            info.received(text_encoding::DEFAULT)?
                .field(FieldId::RefNum)
                .map(Field::as_u32),
            Some(second_reference)
        );
        assert_eq!(
            info.received(text_encoding::DEFAULT)?
                .field(FieldId::WaitingCount)
                .map(Field::as_u32),
            Some(0)
        );

        let promoted = tokio::time::timeout(
            std::time::Duration::from_secs(1),
            state.wait_for_download_slot(TransferRef(second_reference)),
        )
        .await
        .context("second download should have been promoted once the first slot freed")?;
        assert!(promoted);
        Ok(())
    }

    #[tokio::test]
    async fn download_file_with_resume_data_shrinks_the_transfer_and_records_the_offset()
    -> anyhow::Result<()> {
        let files = crate::file::InMemoryFileProvider::default();
        files.seed(&HlPath::default(), "a.txt", *b"hello world")?;
        let state = state_with_files(files);
        let session = test_session("Alice", Access::all());

        let get = request(
            Opcode::DownloadFile,
            1,
            vec![
                Field::string(FieldId::FileName, "a.txt"),
                Field::bytes(
                    FieldId::FileResumeData,
                    types::ResumeData {
                        data: 6,
                        resource: 0,
                    }
                    .encode()
                    .to_vec(),
                ),
            ],
        )?;
        let [reply] = session
            .on_download_file(&get, &state)
            .await
            .map_err(anyhow::Error::msg)?
            .try_into()
            .map_err(|_| anyhow::anyhow!("not one reply"))?;

        assert!(!reply.is_error());
        let total_size = reply
            .received(text_encoding::DEFAULT)?
            .field(FieldId::TransferSize)
            .map(Field::as_u32)
            .context("no TransferSize field")?;
        assert_eq!(total_size, 5 + A_TXT_HEADER_LEN);
        let file_size = reply
            .received(text_encoding::DEFAULT)?
            .field(FieldId::FileSize)
            .map(Field::as_u32)
            .context("no FileSize field")?;
        assert_eq!(file_size, 11);

        let reference = reply
            .received(text_encoding::DEFAULT)?
            .field(FieldId::RefNum)
            .map(Field::as_u32)
            .context("no RefNum field")?;
        let transfer = state
            .take_transfer(TransferRef(reference))
            .await
            .context("no transfer has this reference")?;
        assert_eq!(transfer.size, 11);
        assert_eq!(transfer.resume_offset, 6);
        Ok(())
    }

    #[tokio::test]
    async fn download_file_counts_and_resumes_the_resource_fork() -> anyhow::Result<()> {
        let files = crate::file::InMemoryFileProvider::default();
        files.seed(&HlPath::default(), "a.txt", *b"hello world")?;
        files.seed_resource_fork(&HlPath::default(), "a.txt", *b"rsrc");
        let state = state_with_files(files);
        let session = test_session("Alice", Access::all());

        let resume = types::ResumeData {
            data: 6,
            resource: 1,
        };
        let get = request(
            Opcode::DownloadFile,
            1,
            vec![
                Field::string(FieldId::FileName, "a.txt"),
                Field::bytes(FieldId::FileResumeData, resume.encode().to_vec()),
            ],
        )?;
        let [reply] = session
            .on_download_file(&get, &state)
            .await
            .map_err(anyhow::Error::msg)?
            .try_into()
            .map_err(|_| anyhow::anyhow!("not one reply"))?;

        let reply = reply.received(text_encoding::DEFAULT)?;
        let total_size = reply.field(FieldId::TransferSize).map(Field::as_u32);
        assert_eq!(total_size, Some(5 + A_TXT_HEADER_LEN + 3));
        let file_size = reply.field(FieldId::FileSize).map(Field::as_u32);
        assert_eq!(file_size, Some(15));
        let reference = reply.field(FieldId::RefNum).map(Field::as_u32);
        let transfer = state
            .take_transfer(TransferRef(reference.context("no reference number")?))
            .await
            .context("no transfer has this reference")?;
        let TransferKind::File(file) = transfer.kind else {
            panic!("not a file transfer");
        };
        assert_eq!((file.resource_size, file.resource_offset), (4, 1));
        Ok(())
    }

    #[tokio::test]
    async fn download_file_with_resume_data_past_eof_clamps_to_zero_remaining() -> anyhow::Result<()>
    {
        let files = crate::file::InMemoryFileProvider::default();
        files.seed(&HlPath::default(), "a.txt", *b"hello")?;
        let state = state_with_files(files);
        let session = test_session("Alice", Access::all());

        let get = request(
            Opcode::DownloadFile,
            1,
            vec![
                Field::string(FieldId::FileName, "a.txt"),
                Field::bytes(
                    FieldId::FileResumeData,
                    types::ResumeData {
                        data: 999,
                        resource: 0,
                    }
                    .encode()
                    .to_vec(),
                ),
            ],
        )?;
        let [reply] = session
            .on_download_file(&get, &state)
            .await
            .map_err(anyhow::Error::msg)?
            .try_into()
            .map_err(|_| anyhow::anyhow!("not one reply"))?;

        assert!(!reply.is_error());
        let total_size = reply
            .received(text_encoding::DEFAULT)?
            .field(FieldId::TransferSize)
            .map(Field::as_u32)
            .context("no TransferSize field")?;
        assert_eq!(total_size, A_TXT_HEADER_LEN);
        Ok(())
    }

    #[tokio::test]
    async fn download_file_with_malformed_resume_data_is_an_error() -> anyhow::Result<()> {
        let files = crate::file::InMemoryFileProvider::default();
        files.seed(&HlPath::default(), "a.txt", *b"hello")?;
        let state = state_with_files(files);
        let session = test_session("Alice", Access::all());

        let get = request(
            Opcode::DownloadFile,
            1,
            vec![
                Field::string(FieldId::FileName, "a.txt"),
                Field::bytes(FieldId::FileResumeData, vec![1, 2, 3]),
            ],
        )?;
        assert!(session.on_download_file(&get, &state).await.is_err());
        Ok(())
    }

    #[tokio::test]
    async fn download_file_missing_file_is_an_error() -> anyhow::Result<()> {
        let state = state_with_files(crate::file::InMemoryFileProvider::default());
        let session = test_session("Alice", Access::all());

        let get = request(
            Opcode::DownloadFile,
            1,
            vec![Field::string(FieldId::FileName, "missing.txt")],
        )?;
        assert!(session.on_download_file(&get, &state).await.is_err());
        Ok(())
    }

    #[tokio::test]
    async fn get_file_name_list_of_a_dropbox_shows_only_partial_uploads_without_view_drop_boxes()
    -> anyhow::Result<()> {
        let encoding = text_encoding::DEFAULT;
        let files = crate::file::InMemoryFileProvider::default();
        files.seed(&HlPath::new(["Drop Box"]), "secret.txt", *b"hi")?;
        files.seed(&HlPath::new(["Drop Box"]), "mine.txt.hpf", *b"h")?;
        let state = state_with_files(files);
        let mut access = Access::all();
        access.remove(Access::VIEW_DROP_BOXES);
        let session = test_session("Alice", access);

        let list = request(
            Opcode::GetFileNameList,
            1,
            vec![Field::bytes(
                FieldId::FilePath,
                HlPath::new(["Drop Box"]).try_encode(encoding)?,
            )],
        )?;
        let [reply] = session
            .on_get_file_name_list(&list, &state)
            .await
            .map_err(anyhow::Error::msg)?
            .try_into()
            .map_err(|_| anyhow::anyhow!("not one reply"))?;
        assert!(!reply.is_error());
        let reply = reply.into_reply().context("not a reply")?;
        let names: Vec<_> = reply
            .received(encoding)?
            .field_list()
            .iter()
            .map(|f| hotline_proto::types::FileNameWithInfo::decode(f.as_bytes(), encoding))
            .map(|entry| entry.map(|entry| entry.name))
            .collect::<Result<_, _>>()?;
        assert_eq!(names, [Box::from("mine.txt.hpf")]);
        Ok(())
    }

    #[tokio::test]
    async fn file_list_of_a_dropbox_is_visible_with_view_drop_boxes() -> anyhow::Result<()> {
        let encoding = text_encoding::DEFAULT;
        let files = crate::file::InMemoryFileProvider::default();
        files.seed(&HlPath::new(["Drop Box"]), "secret.txt", *b"hi")?;
        let state = state_with_files(files);
        let session = test_session("Alice", Access::all());

        let list = request(
            Opcode::GetFileNameList,
            1,
            vec![Field::bytes(
                FieldId::FilePath,
                HlPath::new(["Drop Box"]).try_encode(encoding)?,
            )],
        )?;
        let [reply] = session
            .on_get_file_name_list(&list, &state)
            .await
            .map_err(anyhow::Error::msg)?
            .try_into()
            .map_err(|_| anyhow::anyhow!("not one reply"))?;
        assert!(!reply.is_error());
        let reply = reply.into_reply().context("not a reply")?;
        assert_eq!(reply.field_list().len(), 1);
        Ok(())
    }

    #[tokio::test]
    async fn download_file_from_a_dropbox_is_denied_without_view_drop_boxes() -> anyhow::Result<()>
    {
        let encoding = text_encoding::DEFAULT;
        let files = crate::file::InMemoryFileProvider::default();
        files.seed(&HlPath::new(["Drop Box"]), "secret.txt", *b"hi")?;
        let state = state_with_files(files);
        let mut access = Access::all();
        access.remove(Access::VIEW_DROP_BOXES);
        let session = test_session("Alice", access);

        let get = request(
            Opcode::DownloadFile,
            1,
            vec![
                Field::string(FieldId::FileName, "secret.txt"),
                Field::bytes(
                    FieldId::FilePath,
                    HlPath::new(["Drop Box"]).try_encode(encoding)?,
                ),
            ],
        )?;
        assert!(session.on_download_file(&get, &state).await.is_err());
        Ok(())
    }

    #[tokio::test]
    async fn delete_file_in_a_dropbox_succeeds_without_view_drop_boxes() -> anyhow::Result<()> {
        let encoding = text_encoding::DEFAULT;
        let files = crate::file::InMemoryFileProvider::default();
        files.seed(&HlPath::new(["Drop Box"]), "secret.txt", *b"hi")?;
        let state = state_with_files(files);
        let mut access = Access::all();
        access.remove(Access::VIEW_DROP_BOXES);
        let session = test_session("Alice", access);

        let delete = request(
            Opcode::DeleteFile,
            1,
            vec![
                Field::string(FieldId::FileName, "secret.txt"),
                Field::bytes(
                    FieldId::FilePath,
                    HlPath::new(["Drop Box"]).try_encode(encoding)?,
                ),
            ],
        )?;
        let [reply] = session
            .on_delete_file(&delete, &state)
            .await
            .map_err(anyhow::Error::msg)?
            .try_into()
            .map_err(|_| anyhow::anyhow!("not one reply"))?;
        assert!(!reply.is_error());
        let requester = FileRequester { login: "" };
        assert!(
            !state
                .file_exists(requester, &HlPath::new(["Drop Box"]), "secret.txt")
                .await
        );
        Ok(())
    }

    #[tokio::test]
    async fn move_file_out_of_a_dropbox_is_denied_without_view_drop_boxes() -> anyhow::Result<()> {
        let encoding = text_encoding::DEFAULT;
        let files = crate::file::InMemoryFileProvider::default();
        files.seed(&HlPath::new(["Drop Box"]), "secret.txt", *b"hi")?;
        let state = state_with_files(files);
        let mut access = Access::all();
        access.remove(Access::VIEW_DROP_BOXES);
        let session = test_session("Alice", access);

        let r#move = request(
            Opcode::MoveFile,
            1,
            vec![
                Field::string(FieldId::FileName, "secret.txt"),
                Field::bytes(
                    FieldId::FilePath,
                    HlPath::new(["Drop Box"]).try_encode(encoding)?,
                ),
                Field::bytes(
                    FieldId::FileNewPath,
                    HlPath::default().try_encode(encoding)?,
                ),
            ],
        )?;
        assert!(session.on_move_file(&r#move, &state).await.is_err());
        let requester = FileRequester { login: "" };
        assert!(
            state
                .file_exists(requester, &HlPath::new(["Drop Box"]), "secret.txt")
                .await
        );
        Ok(())
    }

    #[tokio::test]
    async fn make_file_alias_of_a_dropbox_file_is_denied_without_view_drop_boxes()
    -> anyhow::Result<()> {
        let encoding = text_encoding::DEFAULT;
        let files = crate::file::InMemoryFileProvider::default();
        files.seed(&HlPath::new(["Drop Box"]), "secret.txt", *b"hi")?;
        let state = state_with_files(files);
        let mut access = Access::all();
        access.remove(Access::VIEW_DROP_BOXES);
        let session = test_session("Alice", access);

        let alias = request(
            Opcode::MakeFileAlias,
            1,
            vec![
                Field::string(FieldId::FileName, "secret.txt"),
                Field::bytes(
                    FieldId::FilePath,
                    HlPath::new(["Drop Box"]).try_encode(encoding)?,
                ),
                Field::bytes(
                    FieldId::FileNewPath,
                    HlPath::default().try_encode(encoding)?,
                ),
            ],
        )?;
        assert!(session.on_make_file_alias(&alias, &state).await.is_err());
        let requester = FileRequester { login: "" };
        assert!(
            !state
                .file_exists(requester, &HlPath::default(), "secret.txt")
                .await
        );
        Ok(())
    }

    #[tokio::test]
    async fn get_file_info_in_a_dropbox_is_denied_without_view_drop_boxes() -> anyhow::Result<()> {
        let encoding = text_encoding::DEFAULT;
        let files = crate::file::InMemoryFileProvider::default();
        files.seed(&HlPath::new(["Drop Box"]), "secret.txt", *b"hi")?;
        let state = state_with_files(files);
        let mut access = Access::all();
        access.remove(Access::VIEW_DROP_BOXES);
        let mut session = test_session("Alice", access);
        session.access_extra.insert(AccessExtra::FILE_GETINFO);

        let getinfo = request(
            Opcode::GetFileInfo,
            1,
            vec![
                Field::string(FieldId::FileName, "secret.txt"),
                Field::bytes(
                    FieldId::FilePath,
                    HlPath::new(["Drop Box"]).try_encode(encoding)?,
                ),
            ],
        )?;
        assert!(session.on_get_file_info(&getinfo, &state).await.is_err());
        Ok(())
    }

    #[tokio::test]
    async fn new_folder_in_a_dropbox_is_denied_without_view_drop_boxes() -> anyhow::Result<()> {
        let encoding = text_encoding::DEFAULT;
        let state = state_with_files(crate::file::InMemoryFileProvider::default());
        let mut access = Access::all();
        access.remove(Access::VIEW_DROP_BOXES);
        let session = test_session("Alice", access);

        let mkdir = request(
            Opcode::NewFolder,
            1,
            vec![
                Field::string(FieldId::FileName, "Drop Box"),
                Field::bytes(FieldId::FilePath, HlPath::default().try_encode(encoding)?),
            ],
        )?;
        assert!(session.on_new_folder(&mkdir, &state).await.is_err());
        Ok(())
    }

    #[tokio::test]
    async fn set_file_info_in_a_dropbox_is_denied_without_view_drop_boxes() -> anyhow::Result<()> {
        let encoding = text_encoding::DEFAULT;
        let files = crate::file::InMemoryFileProvider::default();
        files.seed(&HlPath::new(["Drop Box"]), "secret.txt", *b"hi")?;
        let state = state_with_files(files);
        let mut access = Access::all();
        access.remove(Access::VIEW_DROP_BOXES);
        let session = test_session("Alice", access);

        let setinfo = request(
            Opcode::SetFileInfo,
            1,
            vec![
                Field::string(FieldId::FileName, "secret.txt"),
                Field::string(FieldId::FileNewName, "renamed.txt"),
                Field::bytes(
                    FieldId::FilePath,
                    HlPath::new(["Drop Box"]).try_encode(encoding)?,
                ),
            ],
        )?;
        assert!(session.on_set_file_info(&setinfo, &state).await.is_err());
        Ok(())
    }

    #[tokio::test]
    async fn move_file_into_a_dropbox_succeeds_without_view_drop_boxes() -> anyhow::Result<()> {
        let encoding = text_encoding::DEFAULT;
        let files = crate::file::InMemoryFileProvider::default();
        files.seed(&HlPath::default(), "a.txt", *b"hi")?;
        files.seed(&HlPath::new(["Drop Box"]), "placeholder.txt", *b"hi")?;
        let state = state_with_files(files);
        let mut access = Access::all();
        access.remove(Access::VIEW_DROP_BOXES);
        let session = test_session("Alice", access);

        let move_tx = request(
            Opcode::MoveFile,
            1,
            vec![
                Field::string(FieldId::FileName, "a.txt"),
                Field::bytes(
                    FieldId::FileNewPath,
                    HlPath::new(["Drop Box"]).try_encode(encoding)?,
                ),
            ],
        )?;
        let [reply] = session
            .on_move_file(&move_tx, &state)
            .await
            .map_err(anyhow::Error::msg)?
            .try_into()
            .map_err(|_| anyhow::anyhow!("not one reply"))?;
        assert!(!reply.is_error());
        let requester = FileRequester { login: "" };
        assert!(
            state
                .file_exists(requester, &HlPath::new(["Drop Box"]), "a.txt")
                .await
        );
        Ok(())
    }

    fn folder_request(
        opcode: Opcode,
        dir: &[&str],
        name: &str,
        extra: Vec<Field>,
    ) -> anyhow::Result<Transaction<IncomingRequest>> {
        let encoding = text_encoding::DEFAULT;
        let mut fields = vec![
            Field::string(FieldId::FileName, name.to_owned()),
            Field::bytes(
                FieldId::FilePath,
                HlPath::new(dir.iter().copied()).try_encode(encoding)?,
            ),
        ];
        fields.extend(extra);
        let request = request(opcode, 1, fields)?;
        Ok(request)
    }

    #[tokio::test]
    async fn download_fldr_denied_without_download_folders() -> anyhow::Result<()> {
        let files = crate::file::InMemoryFileProvider::default();
        files.seed(&HlPath::new(["Top"]), "a.txt", *b"hello")?;
        let state = state_with_files(files);
        let mut access = Access::all();
        access.remove(Access::DOWNLOAD_FOLDER);
        let session = test_session("Alice", access);

        let get = folder_request(Opcode::DownloadFldr, &[], "Top", vec![])?;
        assert!(session.on_download_fldr(&get, &state).await.is_err());
        Ok(())
    }

    #[tokio::test]
    async fn download_fldr_replies_with_size_count_and_ref_and_registers_the_items()
    -> anyhow::Result<()> {
        let files = crate::file::InMemoryFileProvider::default();
        files.seed(&HlPath::new(["Top"]), "a.txt", *b"hello")?;
        files.seed(&HlPath::new(["Top", "Sub"]), "b.txt", *b"hi")?;
        let state = state_with_files(files);
        let session = test_session("Alice", Access::all());

        let get = folder_request(Opcode::DownloadFldr, &[], "Top", vec![])?;
        let [reply] = session
            .on_download_fldr(&get, &state)
            .await
            .map_err(anyhow::Error::msg)?
            .try_into()
            .map_err(|_| anyhow::anyhow!("not one reply"))?;
        assert!(!reply.is_error());
        let u32_field = |id| {
            reply
                .received(text_encoding::DEFAULT)?
                .field(id)
                .map(Field::as_u32)
                .context("no field with this ID")
        };
        assert_eq!(u32_field(FieldId::TransferSize)?, 7);
        assert_eq!(u32_field(FieldId::FldrItemCount)?, 3);
        assert!(reply.field(FieldId::WaitingCount).is_none());

        let transfer = state
            .take_transfer(TransferRef(u32_field(FieldId::RefNum)?))
            .await
            .context("no transfer has this reference")?;
        assert_eq!(transfer.direction, TransferDirection::Get);
        assert_eq!(transfer.size, 7);
        let TransferKind::Folder(folder) = transfer.kind else {
            panic!("expected a folder transfer");
        };
        assert_eq!(&*folder.target.name, "Top");
        assert_eq!(folder.item_count, 3);
        assert_eq!(folder.items.len(), 3);
        Ok(())
    }

    #[tokio::test]
    async fn download_fldr_of_an_empty_folder_replies_without_a_ref() -> anyhow::Result<()> {
        let state = state_with_files(crate::file::InMemoryFileProvider::default());
        let session = test_session("Alice", Access::all());
        let requester = FileRequester { login: "Alice" };
        state
            .files_for("Alice")
            .await
            .map_err(anyhow::Error::msg)?
            .mkdir(requester, &HlPath::default(), "Empty")
            .await?;

        let get = folder_request(Opcode::DownloadFldr, &[], "Empty", vec![])?;
        let [reply] = session
            .on_download_fldr(&get, &state)
            .await
            .map_err(anyhow::Error::msg)?
            .try_into()
            .map_err(|_| anyhow::anyhow!("not one reply"))?;
        assert!(!reply.is_error());
        assert_eq!(
            reply
                .received(text_encoding::DEFAULT)?
                .field(FieldId::FldrItemCount)
                .map(Field::as_u32),
            Some(0)
        );
        assert!(reply.field(FieldId::RefNum).is_none());
        Ok(())
    }

    #[tokio::test]
    async fn download_file_raw_of_an_empty_file_replies_without_a_ref() -> anyhow::Result<()> {
        let files = crate::file::InMemoryFileProvider::default();
        files.seed(&HlPath::default(), "empty.txt", *b"")?;
        let (state, log) = state_recording_activity(files);
        let session = test_session("Alice", Access::all());

        let get = request(
            Opcode::DownloadFile,
            1,
            vec![
                Field::string(FieldId::FileName, "empty.txt"),
                Field::u16(FieldId::FileXferOptions, 2),
            ],
        )?;
        let [reply] = session
            .on_download_file(&get, &state)
            .await
            .map_err(anyhow::Error::msg)?
            .try_into()
            .map_err(|_| anyhow::anyhow!("not one reply"))?;
        assert!(!reply.is_error());
        assert_eq!(
            reply
                .received(text_encoding::DEFAULT)?
                .field(FieldId::TransferSize)
                .map(Field::as_u32),
            Some(0)
        );
        assert!(reply.field(FieldId::RefNum).is_none());
        assert!(reply.field(FieldId::FileSize).is_none());
        assert_eq!(log.activities(), []);
        Ok(())
    }

    #[tokio::test]
    async fn download_file_reads_four_byte_transfer_options() -> anyhow::Result<()> {
        let files = crate::file::InMemoryFileProvider::default();
        files.seed(&HlPath::default(), "empty.txt", *b"")?;
        let state = state_with_files(files);
        let session = test_session("Alice", Access::all());

        let get = request(
            Opcode::DownloadFile,
            1,
            vec![
                Field::string(FieldId::FileName, "empty.txt"),
                Field::u32(FieldId::FileXferOptions, 2),
            ],
        )?;
        let [reply] = session
            .on_download_file(&get, &state)
            .await
            .map_err(anyhow::Error::msg)?
            .try_into()
            .map_err(|_| anyhow::anyhow!("not one reply"))?;
        assert!(reply.field(FieldId::RefNum).is_none());
        Ok(())
    }

    #[tokio::test]
    async fn download_file_records_the_download() -> anyhow::Result<()> {
        let files = crate::file::InMemoryFileProvider::default();
        files.seed(&HlPath::default(), "a.txt", *b"hello")?;
        let (state, log) = state_recording_activity(files);
        let session = test_session("Alice", Access::all());

        let get = request(
            Opcode::DownloadFile,
            1,
            vec![Field::string(FieldId::FileName, "a.txt")],
        )?;
        session
            .on_download_file(&get, &state)
            .await
            .map_err(anyhow::Error::msg)?;
        let missing = request(
            Opcode::DownloadFile,
            2,
            vec![Field::string(FieldId::FileName, "b.txt")],
        )?;
        assert!(session.on_download_file(&missing, &state).await.is_err());

        assert_eq!(
            log.activities(),
            [Activity::Download {
                name: "a.txt".into()
            }]
        );
        Ok(())
    }

    #[tokio::test]
    async fn download_fldr_of_an_empty_folder_records_nothing() -> anyhow::Result<()> {
        let (state, log) = state_recording_activity(Default::default());
        let session = test_session("Alice", Access::all());
        let requester = FileRequester { login: "Alice" };
        state
            .files_for("Alice")
            .await
            .map_err(anyhow::Error::msg)?
            .mkdir(requester, &HlPath::default(), "Empty")
            .await?;

        let get = folder_request(Opcode::DownloadFldr, &[], "Empty", vec![])?;
        session
            .on_download_fldr(&get, &state)
            .await
            .map_err(anyhow::Error::msg)?;
        assert_eq!(log.activities(), []);
        Ok(())
    }

    #[tokio::test]
    async fn download_fldr_records_the_download() -> anyhow::Result<()> {
        let files = crate::file::InMemoryFileProvider::default();
        files.seed(&HlPath::new(["Top"]), "a.txt", *b"hello")?;
        let (state, log) = state_recording_activity(files);
        let session = test_session("Alice", Access::all());

        let get = folder_request(Opcode::DownloadFldr, &[], "Top", vec![])?;
        session
            .on_download_fldr(&get, &state)
            .await
            .map_err(anyhow::Error::msg)?;
        assert_eq!(
            log.activities(),
            [Activity::Download { name: "Top".into() }]
        );
        Ok(())
    }

    #[tokio::test]
    async fn upload_file_records_the_upload() -> anyhow::Result<()> {
        let files = crate::file::InMemoryFileProvider::default();
        files.seed(&HlPath::default(), "taken.txt", *b"hello")?;
        let (state, log) = state_recording_activity(files);
        let session = test_session("Alice", Access::all());

        let put = |name| {
            request(
                Opcode::UploadFile,
                1,
                vec![Field::string(FieldId::FileName, name)],
            )
        };
        let new_file = put("new.txt")?;
        session
            .on_upload_file(&new_file, &state)
            .await
            .map_err(anyhow::Error::msg)?;
        let taken_file = put("taken.txt")?;
        let taken = session.on_upload_file(&taken_file, &state).await;
        assert!(taken.is_err());

        assert_eq!(
            log.activities(),
            [Activity::Upload {
                name: "new.txt".into()
            }]
        );
        Ok(())
    }

    #[tokio::test]
    async fn download_fldr_of_a_missing_folder_is_an_error() -> anyhow::Result<()> {
        let state = state_with_files(crate::file::InMemoryFileProvider::default());
        let session = test_session("Alice", Access::all());

        let get = folder_request(Opcode::DownloadFldr, &[], "Missing", vec![])?;
        assert!(session.on_download_fldr(&get, &state).await.is_err());
        Ok(())
    }

    #[tokio::test]
    async fn upload_fldr_denied_without_upload_folders() -> anyhow::Result<()> {
        let state = state_with_files(crate::file::InMemoryFileProvider::default());
        let mut access = Access::all();
        access.remove(Access::UPLOAD_FOLDER);
        let session = test_session("Alice", access);

        let put = folder_request(Opcode::UploadFldr, &[], "New", vec![])?;
        assert!(session.on_upload_fldr(&put, &state).await.is_err());
        Ok(())
    }

    #[tokio::test]
    async fn upload_fldr_outside_a_dropbox_is_denied_without_upload_anywhere() -> anyhow::Result<()>
    {
        let state = state_with_files(crate::file::InMemoryFileProvider::default());
        let mut access = Access::all();
        access.remove(Access::UPLOAD_ANYWHERE);
        let session = test_session("Alice", access);

        let put = folder_request(Opcode::UploadFldr, &[], "New", vec![])?;
        assert!(session.on_upload_fldr(&put, &state).await.is_err());
        Ok(())
    }

    #[tokio::test]
    async fn upload_fldr_creates_the_folder_and_replies_with_a_ref() -> anyhow::Result<()> {
        let files = crate::file::InMemoryFileProvider::default();
        files.seed(&HlPath::new(["Uploads"]), "other.txt", *b"x")?;
        let state = state_with_files(files);
        let mut access = Access::all();
        access.remove(Access::UPLOAD_ANYWHERE);
        let session = test_session("Alice", access);
        let requester = FileRequester { login: "Alice" };

        let put = folder_request(
            Opcode::UploadFldr,
            &["Uploads"],
            "New",
            vec![
                Field::u32(FieldId::FldrItemCount, 2),
                Field::u32(FieldId::TransferSize, 10),
            ],
        )?;
        let [reply] = session
            .on_upload_fldr(&put, &state)
            .await
            .map_err(anyhow::Error::msg)?
            .try_into()
            .map_err(|_| anyhow::anyhow!("not one reply"))?;
        assert!(!reply.is_error());
        let info = state
            .file_info(
                &*state.files_for("Alice").await.map_err(anyhow::Error::msg)?,
                requester,
                &HlPath::new(["Uploads"]),
                "New",
                Access::all(),
            )
            .await
            .map_err(anyhow::Error::msg)?;
        assert_eq!(info.file_type, *b"fldr");

        let reference = reply
            .received(text_encoding::DEFAULT)?
            .field(FieldId::RefNum)
            .map(Field::as_u32)
            .context("no RefNum field")?;
        let transfer = state
            .take_transfer(TransferRef(reference))
            .await
            .context("no transfer has this reference")?;
        assert_eq!(transfer.direction, TransferDirection::Put);
        assert_eq!(transfer.size, 10);
        let TransferKind::Folder(folder) = transfer.kind else {
            panic!("expected a folder transfer");
        };
        assert_eq!(folder.item_count, 2);
        Ok(())
    }

    #[tokio::test]
    async fn upload_fldr_with_no_items_creates_the_folder_without_a_ref() -> anyhow::Result<()> {
        let state = state_with_files(crate::file::InMemoryFileProvider::default());
        let session = test_session("Alice", Access::all());
        let requester = FileRequester { login: "Alice" };

        let put = folder_request(Opcode::UploadFldr, &[], "New", vec![])?;
        let [reply] = session
            .on_upload_fldr(&put, &state)
            .await
            .map_err(anyhow::Error::msg)?
            .try_into()
            .map_err(|_| anyhow::anyhow!("not one reply"))?;
        assert!(!reply.is_error());
        assert!(reply.field(FieldId::RefNum).is_none());
        assert!(
            state
                .file_exists(requester, &HlPath::default(), "New")
                .await
        );
        Ok(())
    }

    #[tokio::test]
    async fn upload_fldr_with_no_items_records_the_upload() -> anyhow::Result<()> {
        let (state, log) = state_recording_activity(Default::default());
        let session = test_session("Alice", Access::all());

        let put = folder_request(Opcode::UploadFldr, &[], "New", vec![])?;
        session
            .on_upload_fldr(&put, &state)
            .await
            .map_err(anyhow::Error::msg)?;
        assert_eq!(log.activities(), [Activity::Upload { name: "New".into() }]);
        Ok(())
    }

    #[tokio::test]
    async fn upload_fldr_rejects_an_existing_name_unless_resuming_into_a_folder()
    -> anyhow::Result<()> {
        let files = crate::file::InMemoryFileProvider::default();
        files.seed(&HlPath::new(["Top"]), "a.txt", *b"x")?;
        files.seed(&HlPath::default(), "file.txt", *b"x")?;
        let state = state_with_files(files);
        let session = test_session("Alice", Access::all());
        let resume = || vec![Field::u16(FieldId::FileXferOptions, 1)];
        let put = |name, extra| folder_request(Opcode::UploadFldr, &[], name, extra);
        let is_error = |tx: Transaction<IncomingRequest>| {
            let session = &session;
            let state = &state;
            async move { session.on_upload_fldr(&tx, state).await.is_err() }
        };

        assert!(is_error(put("Top", vec![])?).await);
        assert!(!is_error(put("Top", resume())?).await);
        assert!(is_error(put("file.txt", resume())?).await);
        assert!(is_error(put("Missing", resume())?).await);
        Ok(())
    }

    #[tokio::test]
    async fn upload_file_outside_a_dropbox_is_denied_without_upload_anywhere() -> anyhow::Result<()>
    {
        let state = state_with_files(crate::file::InMemoryFileProvider::default());
        let mut access = Access::all();
        access.remove(Access::UPLOAD_ANYWHERE);
        let session = test_session("Alice", access);

        let put = request(
            Opcode::UploadFile,
            1,
            vec![Field::string(FieldId::FileName, "a.txt")],
        )?;
        assert_eq!(session
            .on_upload_file(&put, &state)
            .await, Err("Cannot accept upload of the file “a.txt” because you are only allowed to upload to the “Uploads” folder.".into()));
        Ok(())
    }

    #[tokio::test]
    async fn upload_file_into_a_dropbox_is_allowed_without_upload_anywhere() -> anyhow::Result<()> {
        let encoding = text_encoding::DEFAULT;
        let files = crate::file::InMemoryFileProvider::default();
        files.seed(&HlPath::new(["Uploads"]), "b.txt", *b"")?;
        let state = state_with_files(files);
        let mut access = Access::all();
        access.remove(Access::UPLOAD_ANYWHERE);
        let session = test_session("Alice", access);

        let put = request(
            Opcode::UploadFile,
            1,
            vec![
                Field::string(FieldId::FileName, "a.txt"),
                Field::bytes(
                    FieldId::FilePath,
                    hotline_proto::types::HlPath::new(["Uploads"]).try_encode(encoding)?,
                ),
            ],
        )?;
        let [reply] = session
            .on_upload_file(&put, &state)
            .await
            .map_err(anyhow::Error::msg)?
            .try_into()
            .map_err(|_| anyhow::anyhow!("not one reply"))?;
        assert!(!reply.is_error());
        assert!(reply.field(FieldId::RefNum).is_some());
        Ok(())
    }

    #[tokio::test]
    async fn upload_file_needs_the_size_plus_a_margin_free() -> anyhow::Result<()> {
        let files = crate::file::InMemoryFileProvider::default();
        files.set_free_space(Some(512_100));
        let state = state_with_files(files);
        let session = test_session("Alice", Access::all());
        let put = |size| {
            request(
                Opcode::UploadFile,
                1,
                vec![
                    Field::string(FieldId::FileName, "a.txt"),
                    Field::u32(FieldId::TransferSize, size),
                ],
            )
        };

        let too_large = put(101)?;
        assert_eq!(session
            .on_upload_file(&too_large, &state)
            .await, Err("Cannot accept upload of the file “a.txt” because there is not enough free disk space.".into()));
        let fits = put(100)?;
        let [reply] = session
            .on_upload_file(&fits, &state)
            .await
            .map_err(anyhow::Error::msg)?
            .try_into()
            .map_err(|_| anyhow::anyhow!("not one reply"))?;
        assert!(!reply.is_error());
        Ok(())
    }

    #[tokio::test]
    async fn upload_fldr_needs_the_size_plus_a_margin_free_even_to_resume() -> anyhow::Result<()> {
        let files = crate::file::InMemoryFileProvider::default();
        files.set_free_space(Some(512_100));
        files.seed(&HlPath::new(["Top"]), "a.txt", *b"x")?;
        let state = state_with_files(files);
        let session = test_session("Alice", Access::all());
        let put = |name, size, resume| {
            let mut fields = vec![
                Field::u32(FieldId::FldrItemCount, 1),
                Field::u32(FieldId::TransferSize, size),
            ];
            if resume {
                fields.push(Field::u16(FieldId::FileXferOptions, 1));
            }
            folder_request(Opcode::UploadFldr, &[], name, fields)
        };
        let is_error = |tx: Transaction<IncomingRequest>| {
            let session = &session;
            let state = &state;
            async move { session.on_upload_fldr(&tx, state).await.is_err() }
        };

        assert!(is_error(put("New", 101, false)?).await);
        assert!(
            !state
                .file_exists(FileRequester { login: "Alice" }, &HlPath::default(), "New")
                .await
        );
        assert!(is_error(put("Top", 101, true)?).await);
        assert!(!is_error(put("Top", 100, true)?).await);
        Ok(())
    }

    #[tokio::test]
    async fn upload_file_rejects_an_existing_file() -> anyhow::Result<()> {
        let files = crate::file::InMemoryFileProvider::default();
        files.seed(&HlPath::default(), "a.txt", *b"existing")?;
        let state = state_with_files(files);
        let session = test_session("Alice", Access::all());

        let put = request(
            Opcode::UploadFile,
            1,
            vec![Field::string(FieldId::FileName, "a.txt")],
        )?;
        assert_eq!(session
            .on_upload_file(&put, &state)
            .await, Err("Cannot accept upload because there is already a file named “a.txt”. Try choosing a different name.".into()));
        Ok(())
    }

    #[tokio::test]
    async fn upload_file_rejects_a_new_upload_over_a_partial_upload() -> anyhow::Result<()> {
        let files = crate::file::InMemoryFileProvider::default();
        let partial = crate::file::partial_upload_name("a.txt");
        files.seed(&HlPath::default(), &partial, *b"hello")?;
        let state = state_with_files(files);
        let session = test_session("Alice", Access::all());

        let put = request(
            Opcode::UploadFile,
            1,
            vec![Field::string(FieldId::FileName, "a.txt")],
        )?;
        assert!(session.on_upload_file(&put, &state).await.is_err());
        assert!(
            state
                .file_exists(FileRequester { login: "" }, &HlPath::default(), &partial)
                .await
        );
        Ok(())
    }

    #[tokio::test]
    async fn upload_file_rejects_a_second_upload_before_the_first_connects() -> anyhow::Result<()> {
        let state = state_with_files(crate::file::InMemoryFileProvider::default());
        let session = test_session("Alice", Access::all());

        let put = request(
            Opcode::UploadFile,
            1,
            vec![Field::string(FieldId::FileName, "a.txt")],
        )?;
        assert!(session.on_upload_file(&put, &state).await.is_ok());
        assert_eq!(session
            .on_upload_file(&put, &state)
            .await, Err("Cannot accept upload because there is already a file named “a.txt”. Try choosing a different name.".into()));
        Ok(())
    }

    #[tokio::test]
    async fn upload_file_resumes_into_a_partial_upload() -> anyhow::Result<()> {
        let files = crate::file::InMemoryFileProvider::default();
        files.seed(
            &HlPath::default(),
            &crate::file::partial_upload_name("a.txt"),
            *b"hello",
        )?;
        let state = state_with_files(files);
        let session = test_session("Alice", Access::all());

        let put = request(
            Opcode::UploadFile,
            1,
            vec![
                Field::string(FieldId::FileName, "a.txt"),
                Field::u16(FieldId::FileXferOptions, 1),
            ],
        )?;
        let [reply] = session
            .on_upload_file(&put, &state)
            .await
            .map_err(anyhow::Error::msg)?
            .try_into()
            .map_err(|_| anyhow::anyhow!("not one reply"))?;
        assert!(!reply.is_error());
        let reply = reply.received(text_encoding::DEFAULT)?;
        let reference = reply
            .field(FieldId::RefNum)
            .map(Field::as_u32)
            .context("no RefNum field")?;

        let resume_field = reply
            .field(FieldId::FileResumeData)
            .context("no FileResumeData field")?;
        let already_have = types::ResumeData::decode(resume_field.as_bytes())?.data;
        assert_eq!(already_have, 5);

        let transfer = state
            .take_transfer(TransferRef(reference))
            .await
            .context("no transfer has this reference")?;
        assert_eq!(transfer.direction, TransferDirection::Put);
        assert_eq!(transfer.resume_offset, 5);
        Ok(())
    }

    #[tokio::test]
    async fn upload_file_resume_of_a_completed_upload_is_an_error() -> anyhow::Result<()> {
        let files = crate::file::InMemoryFileProvider::default();
        files.seed(&HlPath::default(), "a.txt", *b"hello")?;
        let state = state_with_files(files);
        let session = test_session("Alice", Access::all());

        let put = request(
            Opcode::UploadFile,
            1,
            vec![
                Field::string(FieldId::FileName, "a.txt"),
                Field::u16(FieldId::FileXferOptions, 1),
            ],
        )?;
        assert_eq!(
            session
                .on_upload_file(&put, &state)
                .await
                .err()
                .context("the call succeeded")?,
            "Cannot resume upload of the file “a.txt” because it is already fully transfered."
        );
        Ok(())
    }

    #[tokio::test]
    async fn upload_file_resume_reports_the_resource_fork_size() -> anyhow::Result<()> {
        let files = crate::file::InMemoryFileProvider::default();
        let partial = crate::file::partial_upload_name("a.txt");
        files.seed(&HlPath::default(), &partial, *b"hello")?;
        files.seed_resource_fork(&HlPath::default(), &partial, *b"rs");
        let state = state_with_files(files);
        let session = test_session("Alice", Access::all());

        let put = request(
            Opcode::UploadFile,
            1,
            vec![
                Field::string(FieldId::FileName, "a.txt"),
                Field::u16(FieldId::FileXferOptions, 1),
            ],
        )?;
        let [reply] = session
            .on_upload_file(&put, &state)
            .await
            .map_err(anyhow::Error::msg)?
            .try_into()
            .map_err(|_| anyhow::anyhow!("not one reply"))?;
        let reply = reply.received(text_encoding::DEFAULT)?;
        let resume_field = reply
            .field(FieldId::FileResumeData)
            .context("no FileResumeData field")?;
        assert_eq!(
            types::ResumeData::decode(resume_field.as_bytes())?,
            types::ResumeData {
                data: 5,
                resource: 2
            }
        );
        let reference = reply.field(FieldId::RefNum).map(Field::as_u32);
        let transfer = state
            .take_transfer(TransferRef(reference.context("no reference number")?))
            .await
            .context("no transfer has this reference")?;
        let TransferKind::File(file) = transfer.kind else {
            panic!("not a file transfer");
        };
        assert_eq!(file.resource_offset, 2);
        Ok(())
    }

    #[tokio::test]
    async fn upload_file_resume_of_an_empty_partial_upload_still_sends_resume_data()
    -> anyhow::Result<()> {
        let files = crate::file::InMemoryFileProvider::default();
        files.seed(
            &HlPath::default(),
            &crate::file::partial_upload_name("a.txt"),
            *b"",
        )?;
        let state = state_with_files(files);
        let session = test_session("Alice", Access::all());

        let put = request(
            Opcode::UploadFile,
            1,
            vec![
                Field::string(FieldId::FileName, "a.txt"),
                Field::u16(FieldId::FileXferOptions, 1),
            ],
        )?;
        let [reply] = session
            .on_upload_file(&put, &state)
            .await
            .map_err(anyhow::Error::msg)?
            .try_into()
            .map_err(|_| anyhow::anyhow!("not one reply"))?;
        assert!(!reply.is_error());
        assert!(reply.field(FieldId::FileResumeData).is_some());
        Ok(())
    }

    #[tokio::test]
    async fn upload_file_resumes_an_upload_left_partial_by_an_earlier_attempt() -> anyhow::Result<()>
    {
        let state = state_with_files(crate::file::InMemoryFileProvider::default());
        let session = test_session("Alice", Access::all());
        let requester = crate::file::FileRequester { login: "Alice" };
        let files = state.files_for("Alice").await.map_err(anyhow::Error::msg)?;

        // Simulate an interrupted first attempt: bytes were written but
        // the upload never finished, so it's still under its `.hpf`
        // working name.
        {
            let mut writer = files
                .create_write(requester, &HlPath::default(), "a.txt")
                .await?;
            tokio::io::AsyncWriteExt::write_all(&mut writer, b"hello").await?;
        }

        let info = state
            .file_info(
                &*files,
                requester,
                &HlPath::default(),
                "a.txt.hpf",
                Access::all(),
            )
            .await
            .map_err(anyhow::Error::msg)?;
        assert_eq!(info.file_type, crate::file::PARTIAL_TYPE);
        assert_eq!(info.creator, crate::file::PARTIAL_CREATOR);

        let put = request(
            Opcode::UploadFile,
            1,
            vec![
                Field::string(FieldId::FileName, "a.txt"),
                Field::u16(FieldId::FileXferOptions, 1),
            ],
        )?;
        let [reply] = session
            .on_upload_file(&put, &state)
            .await
            .map_err(anyhow::Error::msg)?
            .try_into()
            .map_err(|_| anyhow::anyhow!("not one reply"))?;
        assert!(!reply.is_error());
        let reply = reply.received(text_encoding::DEFAULT)?;
        let resume_field = reply
            .field(FieldId::FileResumeData)
            .context("no FileResumeData field")?;
        let already_have = types::ResumeData::decode(resume_field.as_bytes())?.data;
        assert_eq!(already_have, 5);

        files
            .finish_upload(requester, &HlPath::default(), "a.txt")
            .await?;
        let info = state
            .file_info(
                &*files,
                requester,
                &HlPath::default(),
                "a.txt",
                Access::all(),
            )
            .await
            .map_err(anyhow::Error::msg)?;
        assert_ne!(info.file_type, crate::file::PARTIAL_TYPE);
        Ok(())
    }

    #[tokio::test]
    async fn upload_file_resume_of_a_missing_file_is_an_error() -> anyhow::Result<()> {
        let state = state_with_files(crate::file::InMemoryFileProvider::default());
        let session = test_session("Alice", Access::all());

        let put = request(
            Opcode::UploadFile,
            1,
            vec![
                Field::string(FieldId::FileName, "a.txt"),
                Field::u16(FieldId::FileXferOptions, 1),
            ],
        )?;
        assert_eq!(
            session.on_upload_file(&put, &state).await,
            Err("Cannot resume upload of the file “a.txt” because it does not exist.".into())
        );
        Ok(())
    }

    #[tokio::test]
    async fn upload_file_to_a_missing_folder_is_an_error() -> anyhow::Result<()> {
        let encoding = text_encoding::DEFAULT;
        let files = crate::file::InMemoryFileProvider::default();
        let state = state_with_files(files);
        let session = test_session("Alice", Access::all());

        let put = request(
            Opcode::UploadFile,
            1,
            vec![
                Field::string(FieldId::FileName, "a.txt"),
                Field::bytes(
                    FieldId::FilePath,
                    HlPath::new(["Nope"]).try_encode(encoding)?,
                ),
            ],
        )?;
        assert_eq!(session
            .on_upload_file(&put, &state)
            .await, Err("Cannot accept upload of the file “a.txt” because the specified folder could not be found.".into()));
        Ok(())
    }

    #[tokio::test]
    async fn upload_file_into_a_file_is_an_error() -> anyhow::Result<()> {
        let encoding = text_encoding::DEFAULT;
        let files = crate::file::InMemoryFileProvider::default();
        files.seed(&HlPath::default(), "a.txt", *b"hello")?;
        let state = state_with_files(files);
        let session = test_session("Alice", Access::all());

        let put = request(
            Opcode::UploadFile,
            1,
            vec![
                Field::string(FieldId::FileName, "b.txt"),
                Field::bytes(
                    FieldId::FilePath,
                    HlPath::new(["a.txt"]).try_encode(encoding)?,
                ),
            ],
        )?;
        assert!(session.on_upload_file(&put, &state).await.is_err());
        Ok(())
    }

    #[tokio::test]
    async fn delete_file_removes_a_file() -> anyhow::Result<()> {
        let files = crate::file::InMemoryFileProvider::default();
        files.seed(&HlPath::default(), "a.txt", *b"bye")?;
        let state = state_with_files(files);
        let session = test_session("Alice", Access::all());

        let delete = request(
            Opcode::DeleteFile,
            1,
            vec![Field::string(FieldId::FileName, "a.txt")],
        )?;
        let [reply] = session
            .on_delete_file(&delete, &state)
            .await
            .map_err(anyhow::Error::msg)?
            .try_into()
            .map_err(|_| anyhow::anyhow!("not one reply"))?;
        assert!(!reply.is_error());
        assert!(
            !state
                .file_exists(FileRequester { login: "" }, &HlPath::default(), "a.txt")
                .await
        );
        Ok(())
    }

    #[tokio::test]
    async fn delete_file_denied_without_delete_files() -> anyhow::Result<()> {
        let files = crate::file::InMemoryFileProvider::default();
        files.seed(&HlPath::default(), "a.txt", *b"bye")?;
        let state = state_with_files(files);
        let mut access = Access::all();
        access.remove(Access::DELETE_FILE);
        let session = test_session("Alice", access);

        let delete = request(
            Opcode::DeleteFile,
            1,
            vec![Field::string(FieldId::FileName, "a.txt")],
        )?;
        assert!(session.on_delete_file(&delete, &state).await.is_err());
        Ok(())
    }

    #[tokio::test]
    async fn delete_file_missing_file_is_an_error() -> anyhow::Result<()> {
        let state = state_with_files(crate::file::InMemoryFileProvider::default());
        let session = test_session("Alice", Access::all());

        let delete = request(
            Opcode::DeleteFile,
            1,
            vec![Field::string(FieldId::FileName, "missing.txt")],
        )?;
        assert_eq!(
            session.on_delete_file(&delete, &state).await,
            Err("Cannot delete “missing.txt” because it does not exist or cannot be found.".into())
        );
        Ok(())
    }

    #[tokio::test]
    async fn delete_file_without_a_file_name_deletes_the_last_name_of_the_path()
    -> anyhow::Result<()> {
        let encoding = text_encoding::DEFAULT;
        let files = crate::file::InMemoryFileProvider::default();
        files.seed(&HlPath::new(["Sub"]), "a.txt", *b"bye")?;
        let state = state_with_files(files);
        let session = test_session("Alice", Access::all());

        let delete = request(
            Opcode::DeleteFile,
            1,
            vec![Field::bytes(
                FieldId::FilePath,
                HlPath::new(["Sub", "a.txt"]).try_encode(encoding)?,
            )],
        )?;
        let [reply] = session
            .on_delete_file(&delete, &state)
            .await
            .map_err(anyhow::Error::msg)?
            .try_into()
            .map_err(|_| anyhow::anyhow!("not one reply"))?;
        assert!(!reply.is_error());
        let requester = FileRequester { login: "" };
        assert!(
            !state
                .file_exists(requester, &HlPath::new(["Sub"]), "a.txt")
                .await
        );
        Ok(())
    }

    #[tokio::test]
    async fn new_folder_in_a_missing_folder_is_an_error() -> anyhow::Result<()> {
        let encoding = text_encoding::DEFAULT;
        let state = state_with_files(crate::file::InMemoryFileProvider::default());
        let session = test_session("Alice", Access::all());

        let mkdir = request(
            Opcode::NewFolder,
            1,
            vec![
                Field::string(FieldId::FileName, "New"),
                Field::bytes(
                    FieldId::FilePath,
                    HlPath::new(["Nope"]).try_encode(encoding)?,
                ),
            ],
        )?;
        assert_eq!(
            session
                .on_new_folder(&mkdir, &state)
                .await
                .err()
                .context("the call succeeded")?,
            "Cannot create folder “New” because the enclosing folder could not be found."
        );
        Ok(())
    }

    #[tokio::test]
    async fn new_folder_over_a_file_is_an_error() -> anyhow::Result<()> {
        let files = crate::file::InMemoryFileProvider::default();
        files.seed(&HlPath::default(), "a.txt", *b"hi")?;
        let state = state_with_files(files);
        let session = test_session("Alice", Access::all());

        let mkdir = request(
            Opcode::NewFolder,
            1,
            vec![Field::string(FieldId::FileName, "a.txt")],
        )?;
        assert_eq!(session
            .on_new_folder(&mkdir, &state)
            .await, Err("Cannot create folder “a.txt” because there is already a file or folder with that name.".into()));
        Ok(())
    }

    #[tokio::test]
    async fn move_file_to_a_missing_folder_is_an_error() -> anyhow::Result<()> {
        let encoding = text_encoding::DEFAULT;
        let files = crate::file::InMemoryFileProvider::default();
        files.seed(&HlPath::default(), "a.txt", *b"hi")?;
        let state = state_with_files(files);
        let session = test_session("Alice", Access::all());

        let move_tx = request(
            Opcode::MoveFile,
            1,
            vec![
                Field::string(FieldId::FileName, "a.txt"),
                Field::bytes(
                    FieldId::FileNewPath,
                    HlPath::new(["Nope"]).try_encode(encoding)?,
                ),
            ],
        )?;
        assert_eq!(
            session.on_move_file(&move_tx, &state).await,
            Err("Cannot move “a.txt” because the destination folder could not be found.".into())
        );
        Ok(())
    }

    #[tokio::test]
    async fn make_file_alias_of_a_missing_file_is_an_error() -> anyhow::Result<()> {
        let state = state_with_files(crate::file::InMemoryFileProvider::default());
        let session = test_session("Alice", Access::all());

        let alias = request(
            Opcode::MakeFileAlias,
            1,
            vec![Field::string(FieldId::FileName, "a.txt")],
        )?;
        assert_eq!(
            session.on_make_file_alias(&alias, &state).await,
            Err("Cannot make alias because there is no file/folder named “a.txt”.".into())
        );
        let requester = FileRequester { login: "" };
        assert!(
            !state
                .file_exists(requester, &HlPath::default(), "a.txt")
                .await
        );
        Ok(())
    }

    #[tokio::test]
    async fn delete_file_removes_a_partial_upload_by_its_listed_name() -> anyhow::Result<()> {
        let partial = crate::file::partial_upload_name("a.txt");
        let files = crate::file::InMemoryFileProvider::default();
        files.seed(&HlPath::default(), "a.txt", *b"done")?;
        files.seed(&HlPath::default(), &partial, *b"half")?;
        let state = state_with_files(files);
        let session = test_session("Alice", Access::all());

        let delete = request(
            Opcode::DeleteFile,
            1,
            vec![Field::string(FieldId::FileName, partial.clone())],
        )?;
        let [reply] = session
            .on_delete_file(&delete, &state)
            .await
            .map_err(anyhow::Error::msg)?
            .try_into()
            .map_err(|_| anyhow::anyhow!("not one reply"))?;
        assert!(!reply.is_error());
        let requester = FileRequester { login: "" };
        assert!(
            !state
                .file_exists(requester, &HlPath::default(), &partial)
                .await
        );
        assert!(
            state
                .file_exists(requester, &HlPath::default(), "a.txt")
                .await
        );
        Ok(())
    }

    #[tokio::test]
    async fn new_folder_creates_a_folder() -> anyhow::Result<()> {
        let state = state_with_files(crate::file::InMemoryFileProvider::default());
        let session = test_session("Alice", Access::all());

        let mkdir = request(
            Opcode::NewFolder,
            1,
            vec![Field::string(FieldId::FileName, "NewFolder")],
        )?;
        let [reply] = session
            .on_new_folder(&mkdir, &state)
            .await
            .map_err(anyhow::Error::msg)?
            .try_into()
            .map_err(|_| anyhow::anyhow!("not one reply"))?;
        assert!(!reply.is_error());
        assert!(
            state
                .file_exists(FileRequester { login: "" }, &HlPath::default(), "NewFolder")
                .await
        );
        Ok(())
    }

    #[tokio::test]
    async fn new_folder_stores_the_validated_name() -> anyhow::Result<()> {
        let state = state_with_files(crate::file::InMemoryFileProvider::default());
        let session = test_session("Alice", Access::all());

        let mkdir = request(
            Opcode::NewFolder,
            1,
            vec![Field::string(FieldId::FileName, "AC/DC")],
        )?;
        let [reply] = session
            .on_new_folder(&mkdir, &state)
            .await
            .map_err(anyhow::Error::msg)?
            .try_into()
            .map_err(|_| anyhow::anyhow!("not one reply"))?;
        assert!(!reply.is_error());
        assert!(
            state
                .file_exists(FileRequester { login: "" }, &HlPath::default(), "AC-DC")
                .await
        );
        Ok(())
    }

    #[tokio::test]
    async fn new_folder_denied_without_create_folders() -> anyhow::Result<()> {
        let state = state_with_files(crate::file::InMemoryFileProvider::default());
        let mut access = Access::all();
        access.remove(Access::CREATE_FOLDER);
        let session = test_session("Alice", access);

        let mkdir = request(
            Opcode::NewFolder,
            1,
            vec![Field::string(FieldId::FileName, "NewFolder")],
        )?;
        assert!(session.on_new_folder(&mkdir, &state).await.is_err());
        Ok(())
    }

    #[tokio::test]
    async fn file_list_denied_without_access_extra() -> anyhow::Result<()> {
        let files = crate::file::InMemoryFileProvider::default();
        files.seed(&HlPath::default(), "a.txt", *b"hi")?;
        let state = state_with_files(files);
        let mut session = test_session("Alice", Access::all());
        session.access_extra.remove(AccessExtra::FILE_LIST);

        let list = request(Opcode::GetFileNameList, 1, vec![])?;
        assert!(session.on_get_file_name_list(&list, &state).await.is_err());
        Ok(())
    }

    #[tokio::test]
    async fn get_file_info_denied_without_access_extra() -> anyhow::Result<()> {
        let files = crate::file::InMemoryFileProvider::default();
        files.seed(&HlPath::default(), "a.txt", *b"hi")?;
        let state = state_with_files(files);
        let mut session = test_session("Alice", Access::all());
        session.access_extra.remove(AccessExtra::FILE_GETINFO);

        let getinfo = request(
            Opcode::GetFileInfo,
            1,
            vec![Field::string(FieldId::FileName, "a.txt")],
        )?;
        assert!(session.on_get_file_info(&getinfo, &state).await.is_err());
        Ok(())
    }

    #[tokio::test]
    async fn get_file_info_returns_name_and_size() -> anyhow::Result<()> {
        let encoding = text_encoding::DEFAULT;
        let files = crate::file::InMemoryFileProvider::default();
        files.seed(&HlPath::default(), "a.txt", *b"hello")?;
        let state = state_with_files(files);
        let mut session = test_session("Alice", Access::all());
        session.access_extra.insert(AccessExtra::FILE_GETINFO);

        let getinfo = request(
            Opcode::GetFileInfo,
            1,
            vec![Field::string(FieldId::FileName, "a.txt")],
        )?;
        let [reply] = session
            .on_get_file_info(&getinfo, &state)
            .await
            .map_err(anyhow::Error::msg)?
            .try_into()
            .map_err(|_| anyhow::anyhow!("not one reply"))?;
        assert!(!reply.is_error());
        assert_eq!(
            reply
                .received(encoding)?
                .string(FieldId::FileName)
                .context("no FileName field")?,
            "a.txt"
        );
        assert_eq!(
            reply
                .received(encoding)?
                .field(FieldId::FileSize)
                .map(Field::as_u32),
            Some(5)
        );
        let reply = reply.received(encoding)?;
        assert_eq!(reply.string(FieldId::FileType).as_deref(), Some("TEXT"));
        assert_eq!(
            reply.string(FieldId::FileTypeString).as_deref(),
            Some("Text File")
        );
        assert_eq!(
            reply.string(FieldId::FileCreatorString).as_deref(),
            Some("SimpleText")
        );
        assert!(reply.field(FieldId::FileCreateDate).is_none());
        assert!(reply.field(FieldId::FileComment).is_none());
        Ok(())
    }

    #[tokio::test]
    async fn get_file_info_of_a_folder_sends_its_kind_and_no_size() -> anyhow::Result<()> {
        let encoding = text_encoding::DEFAULT;
        let files = crate::file::InMemoryFileProvider::default();
        files.seed(&HlPath::new(["Top"]), "a.txt", *b"hello")?;
        let state = state_with_files(files);
        let mut session = test_session("Alice", Access::all());
        session.access_extra.insert(AccessExtra::FILE_GETINFO);

        let getinfo = request(
            Opcode::GetFileInfo,
            1,
            vec![Field::string(FieldId::FileName, "Top")],
        )?;
        let [reply] = session
            .on_get_file_info(&getinfo, &state)
            .await
            .map_err(anyhow::Error::msg)?
            .try_into()
            .map_err(|_| anyhow::anyhow!("not one reply"))?;
        let reply = reply.received(encoding)?;
        assert_eq!(
            reply.string(FieldId::FileTypeString).as_deref(),
            Some("Folder")
        );
        assert_eq!(
            reply.string(FieldId::FileCreatorString).as_deref(),
            Some("n/a")
        );
        assert_eq!(reply.string(FieldId::FileType).as_deref(), Some("fldr"));
        assert!(reply.field(FieldId::FileSize).is_none());
        Ok(())
    }

    #[tokio::test]
    async fn get_file_info_sends_a_code_with_no_display_name_as_is() -> anyhow::Result<()> {
        let encoding = text_encoding::DEFAULT;
        let files = crate::file::InMemoryFileProvider::default();
        files.seed(&HlPath::default(), "a.gif", *b"GIF89a")?;
        let state = state_with_files(files);
        let mut session = test_session("Alice", Access::all());
        session.access_extra.insert(AccessExtra::FILE_GETINFO);

        let getinfo = request(
            Opcode::GetFileInfo,
            1,
            vec![Field::string(FieldId::FileName, "a.gif")],
        )?;
        let [reply] = session
            .on_get_file_info(&getinfo, &state)
            .await
            .map_err(anyhow::Error::msg)?
            .try_into()
            .map_err(|_| anyhow::anyhow!("not one reply"))?;
        let reply = reply.received(encoding)?;
        assert_eq!(
            reply.string(FieldId::FileTypeString).as_deref(),
            Some("GIFf")
        );
        assert_eq!(
            reply.string(FieldId::FileCreatorString).as_deref(),
            Some("GKON")
        );
        Ok(())
    }

    #[tokio::test]
    async fn get_file_info_derives_name_from_file_path_when_file_name_is_absent()
    -> anyhow::Result<()> {
        let encoding = text_encoding::DEFAULT;
        let files = crate::file::InMemoryFileProvider::default();
        files.seed(&HlPath::default(), "a.txt", *b"hello")?;
        let state = state_with_files(files);
        let mut session = test_session("Alice", Access::all());
        session.access_extra.insert(AccessExtra::FILE_GETINFO);

        let getinfo = request(
            Opcode::GetFileInfo,
            1,
            vec![Field::bytes(
                FieldId::FilePath,
                HlPath::new(["a.txt"]).try_encode(encoding)?,
            )],
        )?;
        let [reply] = session
            .on_get_file_info(&getinfo, &state)
            .await
            .map_err(anyhow::Error::msg)?
            .try_into()
            .map_err(|_| anyhow::anyhow!("not one reply"))?;
        assert!(!reply.is_error());
        assert_eq!(
            reply
                .received(encoding)?
                .string(FieldId::FileName)
                .context("no FileName field")?,
            "a.txt"
        );
        Ok(())
    }

    #[tokio::test]
    async fn set_file_info_renames_a_file() -> anyhow::Result<()> {
        let files = crate::file::InMemoryFileProvider::default();
        files.seed(&HlPath::default(), "a.txt", *b"hi")?;
        let state = state_with_files(files);
        let session = test_session("Alice", Access::all());

        let setinfo = request(
            Opcode::SetFileInfo,
            1,
            vec![
                Field::string(FieldId::FileName, "a.txt"),
                Field::string(FieldId::FileNewName, "b.txt"),
            ],
        )?;
        let [reply] = session
            .on_set_file_info(&setinfo, &state)
            .await
            .map_err(anyhow::Error::msg)?
            .try_into()
            .map_err(|_| anyhow::anyhow!("not one reply"))?;
        assert!(!reply.is_error());
        let requester = FileRequester { login: "" };
        assert!(
            !state
                .file_exists(requester, &HlPath::default(), "a.txt")
                .await
        );
        assert!(
            state
                .file_exists(requester, &HlPath::default(), "b.txt")
                .await
        );
        Ok(())
    }

    #[tokio::test]
    async fn set_file_info_renames_after_a_failed_comment_write_only_by_policy()
    -> anyhow::Result<()> {
        struct StopOnCommentError;
        impl crate::ServerPolicy for StopOnCommentError {
            fn error(&self, _case: crate::Silent) -> Option<std::borrow::Cow<'static, str>> {
                Some("refused".into())
            }
        }
        let session = test_session("Alice", Access::all());
        let setinfo = request(
            Opcode::SetFileInfo,
            1,
            vec![
                Field::string(FieldId::FileName, "a.txt"),
                Field::string(FieldId::FileNewName, "b.txt"),
                Field::string(FieldId::FileComment, "a note"),
            ],
        )?;
        let files = || -> std::io::Result<_> {
            let files = crate::file::InMemoryFileProvider::default();
            files.seed(&HlPath::default(), "a.txt", *b"hi")?;
            files.set_comment_writes_fail(true);
            Ok(files)
        };

        for (state, renamed) in [
            (state_with_files(files()?), true),
            (
                state_with_files_and_policy(files()?, StopOnCommentError),
                false,
            ),
        ] {
            assert_eq!(
                session.on_set_file_info(&setinfo, &state).await.is_err(),
                !renamed
            );
            let requester = FileRequester { login: "" };
            assert_eq!(
                state
                    .file_exists(requester, &HlPath::default(), "b.txt")
                    .await,
                renamed
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn set_file_info_renames_to_the_validated_name() -> anyhow::Result<()> {
        let files = crate::file::InMemoryFileProvider::default();
        files.seed(&HlPath::default(), "a.txt", *b"hi")?;
        let state = state_with_files(files);
        let session = test_session("Alice", Access::all());

        let setinfo = request(
            Opcode::SetFileInfo,
            1,
            vec![
                Field::string(FieldId::FileName, "a.txt"),
                Field::string(FieldId::FileNewName, "b/c.txt"),
            ],
        )?;
        let [reply] = session
            .on_set_file_info(&setinfo, &state)
            .await
            .map_err(anyhow::Error::msg)?
            .try_into()
            .map_err(|_| anyhow::anyhow!("not one reply"))?;
        assert!(!reply.is_error());
        assert!(
            state
                .file_exists(FileRequester { login: "" }, &HlPath::default(), "b-c.txt")
                .await
        );
        Ok(())
    }

    #[tokio::test]
    async fn set_file_info_renames_a_partial_upload_by_its_listed_name() -> anyhow::Result<()> {
        let partial = crate::file::partial_upload_name("a.txt");
        let files = crate::file::InMemoryFileProvider::default();
        files.seed(&HlPath::default(), "a.txt", *b"done")?;
        files.seed(&HlPath::default(), &partial, *b"half")?;
        let state = state_with_files(files);
        let session = test_session("Alice", Access::all());

        let setinfo = request(
            Opcode::SetFileInfo,
            1,
            vec![
                Field::string(FieldId::FileName, partial.clone()),
                Field::string(FieldId::FileNewName, "b.txt"),
            ],
        )?;
        let [reply] = session
            .on_set_file_info(&setinfo, &state)
            .await
            .map_err(anyhow::Error::msg)?
            .try_into()
            .map_err(|_| anyhow::anyhow!("not one reply"))?;
        assert!(!reply.is_error());
        let requester = FileRequester { login: "" };
        assert!(
            !state
                .file_exists(requester, &HlPath::default(), &partial)
                .await
        );
        assert!(
            state
                .file_exists(requester, &HlPath::default(), "a.txt")
                .await
        );
        assert!(
            state
                .file_exists(requester, &HlPath::default(), "b.txt")
                .await
        );
        Ok(())
    }

    #[tokio::test]
    async fn move_file_moves_a_partial_upload_by_its_listed_name() -> anyhow::Result<()> {
        let encoding = text_encoding::DEFAULT;
        let partial = crate::file::partial_upload_name("a.txt");
        let files = crate::file::InMemoryFileProvider::default();
        files.seed(&HlPath::default(), "a.txt", *b"done")?;
        files.seed(&HlPath::default(), &partial, *b"half")?;
        files.seed(&HlPath::new(["Sub"]), "placeholder.txt", *b"hi")?;
        let state = state_with_files(files);
        let session = test_session("Alice", Access::all());

        let move_tx = request(
            Opcode::MoveFile,
            1,
            vec![
                Field::string(FieldId::FileName, partial.clone()),
                Field::bytes(
                    FieldId::FileNewPath,
                    HlPath::new(["Sub"]).try_encode(encoding)?,
                ),
            ],
        )?;
        let [reply] = session
            .on_move_file(&move_tx, &state)
            .await
            .map_err(anyhow::Error::msg)?
            .try_into()
            .map_err(|_| anyhow::anyhow!("not one reply"))?;
        assert!(!reply.is_error());
        let requester = FileRequester { login: "" };
        assert!(
            state
                .file_exists(requester, &HlPath::new(["Sub"]), &partial)
                .await
        );
        assert!(
            state
                .file_exists(requester, &HlPath::default(), "a.txt")
                .await
        );
        Ok(())
    }

    #[tokio::test]
    async fn set_file_info_denied_without_rename_files() -> anyhow::Result<()> {
        let files = crate::file::InMemoryFileProvider::default();
        files.seed(&HlPath::default(), "a.txt", *b"hi")?;
        let state = state_with_files(files);
        let mut access = Access::all();
        access.remove(Access::RENAME_FILE);
        let session = test_session("Alice", access);

        let setinfo = request(
            Opcode::SetFileInfo,
            1,
            vec![
                Field::string(FieldId::FileName, "a.txt"),
                Field::string(FieldId::FileNewName, "b.txt"),
            ],
        )?;
        assert!(session.on_set_file_info(&setinfo, &state).await.is_err());
        Ok(())
    }

    #[tokio::test]
    async fn set_file_info_rename_of_a_drop_box_is_denied_without_view_drop_boxes()
    -> anyhow::Result<()> {
        let files = crate::file::InMemoryFileProvider::default();
        files.seed(&HlPath::new(["Drop Box"]), "a.txt", *b"hi")?;
        let state = state_with_files(files);
        let mut access = Access::all();
        access.remove(Access::VIEW_DROP_BOXES);
        let session = test_session("Alice", access);

        let setinfo = request(
            Opcode::SetFileInfo,
            1,
            vec![
                Field::string(FieldId::FileName, "Drop Box"),
                Field::string(FieldId::FileNewName, "Box"),
            ],
        )?;
        assert_eq!(
            session.on_set_file_info(&setinfo, &state).await,
            Err("You are not allowed to rename drop boxes.".into())
        );
        Ok(())
    }

    #[tokio::test]
    async fn set_file_info_rename_of_a_drop_box_checks_the_rename_privilege_first()
    -> anyhow::Result<()> {
        let files = crate::file::InMemoryFileProvider::default();
        files.seed(&HlPath::new(["Drop Box"]), "a.txt", *b"hi")?;
        let state = state_with_files(files);
        let mut access = Access::all();
        access.remove(Access::VIEW_DROP_BOXES | Access::RENAME_FOLDER);
        let session = test_session("Alice", access);

        let setinfo = request(
            Opcode::SetFileInfo,
            1,
            vec![
                Field::string(FieldId::FileName, "Drop Box"),
                Field::string(FieldId::FileNewName, "Box"),
            ],
        )?;
        let reply = session.on_set_file_info(&setinfo, &state).await;
        assert_eq!(reply, Err("You are not allowed to rename folders.".into()));
        Ok(())
    }

    #[tokio::test]
    async fn set_file_info_rename_to_a_lnk_name_is_denied_only_on_windows() -> anyhow::Result<()> {
        let files = crate::file::InMemoryFileProvider::default();
        files.seed(&HlPath::default(), "a.txt", *b"hi")?;
        let state = state_with_files(files);
        let session = test_session("Alice", Access::all());

        let setinfo = request(
            Opcode::SetFileInfo,
            1,
            vec![
                Field::string(FieldId::FileName, "a.txt"),
                Field::string(FieldId::FileNewName, "a.lnk"),
            ],
        )?;
        let [reply] = session
            .on_set_file_info(&setinfo, &state)
            .await
            .map_err(anyhow::Error::msg)?
            .try_into()
            .map_err(|_| anyhow::anyhow!("not one reply"))?;
        if cfg!(windows) {
            assert_eq!(error_text(&reply)?, "You are not allowed to hack servers.");
        } else {
            assert!(!reply.is_error());
        }
        Ok(())
    }

    #[tokio::test]
    async fn set_file_info_without_a_new_name_is_a_no_op() -> anyhow::Result<()> {
        let files = crate::file::InMemoryFileProvider::default();
        files.seed(&HlPath::default(), "a.txt", *b"hi")?;
        let state = state_with_files(files);
        let session = test_session("Alice", Access::all());

        let setinfo = request(
            Opcode::SetFileInfo,
            1,
            vec![Field::string(FieldId::FileName, "a.txt")],
        )?;
        let [reply] = session
            .on_set_file_info(&setinfo, &state)
            .await
            .map_err(anyhow::Error::msg)?
            .try_into()
            .map_err(|_| anyhow::anyhow!("not one reply"))?;
        assert!(!reply.is_error());
        let requester = FileRequester { login: "" };
        assert!(
            state
                .file_exists(requester, &HlPath::default(), "a.txt")
                .await
        );
        Ok(())
    }

    #[tokio::test]
    async fn set_file_info_sets_a_comment_returned_by_getinfo() -> anyhow::Result<()> {
        let encoding = text_encoding::DEFAULT;
        let files = crate::file::InMemoryFileProvider::default();
        files.seed(&HlPath::default(), "a.txt", *b"hi")?;
        let state = state_with_files(files);
        let mut session = test_session("Alice", Access::all());
        session.access_extra.insert(AccessExtra::FILE_GETINFO);

        let setinfo = request(
            Opcode::SetFileInfo,
            1,
            vec![
                Field::string(FieldId::FileName, "a.txt"),
                Field::string(FieldId::FileComment, "a note"),
            ],
        )?;
        let [reply] = session
            .on_set_file_info(&setinfo, &state)
            .await
            .map_err(anyhow::Error::msg)?
            .try_into()
            .map_err(|_| anyhow::anyhow!("not one reply"))?;
        assert!(!reply.is_error());

        let getinfo = request(
            Opcode::GetFileInfo,
            1,
            vec![Field::string(FieldId::FileName, "a.txt")],
        )?;
        let [reply] = session
            .on_get_file_info(&getinfo, &state)
            .await
            .map_err(anyhow::Error::msg)?
            .try_into()
            .map_err(|_| anyhow::anyhow!("not one reply"))?;
        assert_eq!(
            reply.received(encoding)?.string(FieldId::FileComment),
            Some("a note".to_string())
        );
        Ok(())
    }

    #[tokio::test]
    async fn get_file_info_cuts_a_comment_to_255_bytes() -> anyhow::Result<()> {
        use crate::file::FileProvider;

        let files = crate::file::InMemoryFileProvider::default();
        files.seed(&HlPath::default(), "a.txt", *b"hi")?;
        let requester = FileRequester { login: "Alice" };
        files
            .set_comment(requester, &HlPath::default(), "a.txt", &"x".repeat(300))
            .await?;
        let state = state_with_files(files);
        let mut session = test_session("Alice", Access::all());
        session.access_extra.insert(AccessExtra::FILE_GETINFO);
        let getinfo = request(
            Opcode::GetFileInfo,
            1,
            vec![Field::string(FieldId::FileName, "a.txt")],
        )?;
        let [reply] = session
            .on_get_file_info(&getinfo, &state)
            .await
            .map_err(anyhow::Error::msg)?
            .try_into()
            .map_err(|_| anyhow::anyhow!("not one reply"))?;
        let comment = reply
            .received(text_encoding::DEFAULT)?
            .string(FieldId::FileComment);
        assert_eq!(comment, Some("x".repeat(255)));
        Ok(())
    }

    #[tokio::test]
    async fn set_file_info_keeps_the_first_255_bytes_of_a_comment() -> anyhow::Result<()> {
        let files = crate::file::InMemoryFileProvider::default();
        files.seed(&HlPath::default(), "a.txt", *b"hi")?;
        let state = state_with_files(files);
        let session = test_session("Alice", Access::all());
        let requester = FileRequester { login: "Alice" };
        let setinfo = request(
            Opcode::SetFileInfo,
            1,
            vec![
                Field::string(FieldId::FileName, "a.txt"),
                Field::string(FieldId::FileComment, "x".repeat(300)),
            ],
        )?;
        let [reply] = session
            .on_set_file_info(&setinfo, &state)
            .await
            .map_err(anyhow::Error::msg)?
            .try_into()
            .map_err(|_| anyhow::anyhow!("not one reply"))?;
        assert!(!reply.is_error());
        assert_eq!(
            state
                .file_comment(
                    &*state.files_for("Alice").await.map_err(anyhow::Error::msg)?,
                    requester,
                    &HlPath::default(),
                    "a.txt",
                    Access::all()
                )
                .await
                .map_err(anyhow::Error::msg)?,
            Some("x".repeat(255))
        );
        Ok(())
    }

    #[tokio::test]
    async fn set_file_info_sets_the_comment_when_the_rename_is_denied() -> anyhow::Result<()> {
        let files = crate::file::InMemoryFileProvider::default();
        files.seed(&HlPath::default(), "a.txt", *b"x")?;
        let state = state_with_files(files);
        let mut access = Access::all();
        access.remove(Access::RENAME_FILE);
        let session = test_session("Alice", access);
        let requester = FileRequester { login: "Alice" };

        let set = request(
            Opcode::SetFileInfo,
            1,
            vec![
                Field::string(FieldId::FileName, "a.txt"),
                Field::string(FieldId::FileNewName, "b.txt"),
                Field::string(FieldId::FileComment, "kept"),
            ],
        )?;
        assert!(session.on_set_file_info(&set, &state).await.is_err());
        assert_eq!(
            state
                .file_comment(
                    &*state.files_for("Alice").await.map_err(anyhow::Error::msg)?,
                    requester,
                    &HlPath::default(),
                    "a.txt",
                    Access::all()
                )
                .await
                .map_err(anyhow::Error::msg)?
                .as_deref(),
            Some("kept")
        );
        Ok(())
    }

    #[tokio::test]
    async fn set_file_info_comment_denied_without_set_file_comment() -> anyhow::Result<()> {
        let files = crate::file::InMemoryFileProvider::default();
        files.seed(&HlPath::default(), "a.txt", *b"hi")?;
        let state = state_with_files(files);
        let mut access = Access::all();
        access.remove(Access::SET_FILE_COMMENT);
        let session = test_session("Alice", access);

        let setinfo = request(
            Opcode::SetFileInfo,
            1,
            vec![
                Field::string(FieldId::FileName, "a.txt"),
                Field::string(FieldId::FileComment, "a note"),
            ],
        )?;
        assert!(session.on_set_file_info(&setinfo, &state).await.is_err());
        Ok(())
    }

    #[tokio::test]
    async fn set_file_info_folder_comment_denied_without_set_folder_comment() -> anyhow::Result<()>
    {
        let files = crate::file::InMemoryFileProvider::default();
        files.seed(&HlPath::new(["Folder"]), "a.txt", *b"hi")?;
        let state = state_with_files(files);
        let mut access = Access::all();
        access.remove(Access::SET_FOLDER_COMMENT);
        let session = test_session("Alice", access);

        let setinfo = request(
            Opcode::SetFileInfo,
            1,
            vec![
                Field::string(FieldId::FileName, "Folder"),
                Field::string(FieldId::FileComment, "a note"),
            ],
        )?;
        assert!(session.on_set_file_info(&setinfo, &state).await.is_err());
        Ok(())
    }

    #[tokio::test]
    async fn new_folder_derives_name_from_file_path_when_file_name_is_absent() -> anyhow::Result<()>
    {
        let encoding = text_encoding::DEFAULT;
        let state = state_with_files(crate::file::InMemoryFileProvider::default());
        let session = test_session("Alice", Access::all());

        let mkdir = request(
            Opcode::NewFolder,
            1,
            vec![Field::bytes(
                FieldId::FilePath,
                HlPath::new(["NewFolder"]).try_encode(encoding)?,
            )],
        )?;
        let [reply] = session
            .on_new_folder(&mkdir, &state)
            .await
            .map_err(anyhow::Error::msg)?
            .try_into()
            .map_err(|_| anyhow::anyhow!("not one reply"))?;
        assert!(!reply.is_error());
        assert!(
            state
                .file_exists(FileRequester { login: "" }, &HlPath::default(), "NewFolder")
                .await
        );
        Ok(())
    }

    #[tokio::test]
    async fn move_file_relocates_a_file() -> anyhow::Result<()> {
        let encoding = text_encoding::DEFAULT;
        let files = crate::file::InMemoryFileProvider::default();
        files.seed(&HlPath::default(), "a.txt", *b"hi")?;
        files.seed(&HlPath::new(["Sub"]), ".keep", *b"")?;
        let state = state_with_files(files);
        let session = test_session("Alice", Access::all());

        let move_tx = request(
            Opcode::MoveFile,
            1,
            vec![
                Field::string(FieldId::FileName, "a.txt"),
                Field::bytes(
                    FieldId::FileNewPath,
                    HlPath::new(["Sub"]).try_encode(encoding)?,
                ),
            ],
        )?;
        let [reply] = session
            .on_move_file(&move_tx, &state)
            .await
            .map_err(anyhow::Error::msg)?
            .try_into()
            .map_err(|_| anyhow::anyhow!("not one reply"))?;
        assert!(!reply.is_error());
        let requester = FileRequester { login: "" };
        assert!(
            !state
                .file_exists(requester, &HlPath::default(), "a.txt")
                .await
        );
        assert!(
            state
                .file_exists(requester, &HlPath::new(["Sub"]), "a.txt")
                .await
        );
        Ok(())
    }

    #[tokio::test]
    async fn move_file_to_root_treats_an_absent_new_path_as_root() -> anyhow::Result<()> {
        let encoding = text_encoding::DEFAULT;
        let files = crate::file::InMemoryFileProvider::default();
        files.seed(&HlPath::new(["Sub"]), "a.txt", *b"hi")?;
        let state = state_with_files(files);
        let session = test_session("Alice", Access::all());

        let move_tx = request(
            Opcode::MoveFile,
            1,
            vec![
                Field::string(FieldId::FileName, "a.txt"),
                Field::bytes(
                    FieldId::FilePath,
                    HlPath::new(["Sub"]).try_encode(encoding)?,
                ),
                // No FileNewPath field: the destination is the root directory.
            ],
        )?;
        let [reply] = session
            .on_move_file(&move_tx, &state)
            .await
            .map_err(anyhow::Error::msg)?
            .try_into()
            .map_err(|_| anyhow::anyhow!("not one reply"))?;
        assert!(!reply.is_error());
        let requester = FileRequester { login: "" };
        assert!(
            !state
                .file_exists(requester, &HlPath::new(["Sub"]), "a.txt")
                .await
        );
        assert!(
            state
                .file_exists(requester, &HlPath::default(), "a.txt")
                .await
        );
        Ok(())
    }

    #[tokio::test]
    async fn move_file_denied_without_move_files() -> anyhow::Result<()> {
        let encoding = text_encoding::DEFAULT;
        let files = crate::file::InMemoryFileProvider::default();
        files.seed(&HlPath::default(), "a.txt", *b"hi")?;
        let state = state_with_files(files);
        let mut access = Access::all();
        access.remove(Access::MOVE_FILE);
        let session = test_session("Alice", access);

        let move_tx = request(
            Opcode::MoveFile,
            1,
            vec![
                Field::string(FieldId::FileName, "a.txt"),
                Field::bytes(
                    FieldId::FileNewPath,
                    HlPath::new(["Sub"]).try_encode(encoding)?,
                ),
            ],
        )?;
        assert!(session.on_move_file(&move_tx, &state).await.is_err());
        Ok(())
    }

    #[tokio::test]
    async fn make_file_alias_denied_without_make_aliases() -> anyhow::Result<()> {
        let encoding = text_encoding::DEFAULT;
        let files = crate::file::InMemoryFileProvider::default();
        files.seed(&HlPath::default(), "a.txt", *b"hi")?;
        let state = state_with_files(files);
        let mut access = Access::all();
        access.remove(Access::MAKE_ALIAS);
        let session = test_session("Alice", access);

        let symlink = request(
            Opcode::MakeFileAlias,
            1,
            vec![
                Field::string(FieldId::FileName, "a.txt"),
                Field::bytes(
                    FieldId::FileNewPath,
                    HlPath::new(["Sub"]).try_encode(encoding)?,
                ),
            ],
        )?;
        assert!(session.on_make_file_alias(&symlink, &state).await.is_err());
        Ok(())
    }

    #[tokio::test]
    async fn make_file_alias_creates_an_alias_reachable_at_the_new_location() -> anyhow::Result<()>
    {
        let encoding = text_encoding::DEFAULT;
        let files = crate::file::InMemoryFileProvider::default();
        files.seed(&HlPath::default(), "a.txt", *b"hi")?;
        files.seed(&HlPath::new(["Sub"]), "b.txt", *b"")?;
        let state = state_with_files(files);
        let session = test_session("Alice", Access::all());

        let symlink = request(
            Opcode::MakeFileAlias,
            1,
            vec![
                Field::string(FieldId::FileName, "a.txt"),
                Field::bytes(
                    FieldId::FileNewPath,
                    HlPath::new(["Sub"]).try_encode(encoding)?,
                ),
            ],
        )?;
        let [reply] = session
            .on_make_file_alias(&symlink, &state)
            .await
            .map_err(anyhow::Error::msg)?
            .try_into()
            .map_err(|_| anyhow::anyhow!("not one reply"))?;
        assert!(!reply.is_error());
        assert!(
            state
                .file_exists(FileRequester { login: "" }, &HlPath::new(["Sub"]), "a.txt")
                .await
        );
        Ok(())
    }
}
