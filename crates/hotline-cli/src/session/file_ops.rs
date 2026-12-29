//! File and folder operations in the current folder, other than transfers.

use hotline_client::FileInfo;
use hotline_proto::types::HlPath;

use super::{ClientSession, Pending, failure};
use crate::file_edit::FileEdit;
use crate::line::Line;
use crate::tasks::Task;

impl ClientSession {
    /// The current folder as `/`-separated text.
    pub(crate) fn folder_text(&self) -> String {
        format!("/{}", self.file_path.components.join("/"))
    }

    /// The file or folder `name` in the current folder, [`myTran_GetFileInfo`] (206).
    ///
    /// [`myTran_GetFileInfo`]: hotline_proto::Opcode::GetFileInfo
    pub(crate) fn get_file_info(&self, name: &str) -> Pending<Option<FileInfo>> {
        let client = self.client();
        let path = self.file_path.clone();
        let name = name.to_string();
        Pending::report(
            Task::read(format!("Get info for file/folder “{name}”")),
            "failed to get info",
            async move { client?.get_file_info(&path, &name).await },
            |_, info| Some(info),
        )
    }

    /// Delete the file or folder `name` in the current folder,
    /// [`myTran_DeleteFile`] (204).
    ///
    /// [`myTran_DeleteFile`]: hotline_proto::Opcode::DeleteFile
    pub(crate) fn delete_file(&self, name: &str) -> Pending<()> {
        let path = self.file_path.clone();
        let kind = if self.lists_folder(name) {
            "folder"
        } else {
            "file"
        };
        let task = Task::change(format!("Delete {kind} “{name}”"));
        let name = name.to_string();
        let client = self.client();
        Pending::wait(task, async move {
            client?
                .delete_file(&path, &name)
                .await
                .map_err(|e| Line::error(failure(format_args!("failed to delete {name}"), &e)))
        })
        .report_then(|session, ()| session.refresh_files())
    }

    /// Apply `edit` with `text` to the file or folder `name` in the current
    /// folder. A folder in `text` is `/`-separated from the root.
    pub(crate) fn edit_file(&self, edit: FileEdit, name: &str, text: &str) -> Pending<()> {
        let path = self.file_path.clone();
        let task = Task::change(match edit {
            FileEdit::NewFolder => format!("Create folder “{text}”"),
            FileEdit::Rename | FileEdit::Comment => format!("Set info for file/folder “{name}”"),
            FileEdit::Move => format!("Move file/folder “{name}”"),
            FileEdit::Alias => format!("Make alias of “{name}”"),
        });
        let label = if name.is_empty() { text } else { name }.to_string();
        let (name, text) = (name.to_string(), text.to_string());
        let client = self.client();
        Pending::wait(task, async move {
            let client = client?;
            match edit {
                FileEdit::NewFolder => client.new_folder(&path, &text).await,
                FileEdit::Rename => client.set_file_info(&path, &name, &text, None).await,
                FileEdit::Comment => client.set_file_info(&path, &name, "", Some(&text)).await,
                FileEdit::Move => client.move_file(&path, &name, &parse_folder(&text)).await,
                FileEdit::Alias => {
                    client
                        .make_file_alias(&path, &name, &parse_folder(&text))
                        .await
                }
            }
            .map_err(|e| {
                Line::error(failure(
                    format_args!("failed to {} {label}", edit.verb()),
                    &e,
                ))
            })
        })
        .report_then(|session, ()| session.refresh_files())
    }

    /// List the current folder again.
    fn refresh_files(&self) -> Pending<()> {
        self.get_file_name_list(self.file_path.clone())
            .map(|_, _| ())
    }
}

/// The folder at the `/`-separated `text`.
fn parse_folder(text: &str) -> HlPath {
    HlPath::new(
        text.split('/')
            .filter(|name| !name.is_empty())
            .map(str::to_string)
            .collect::<Vec<_>>(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::test_support;

    #[test]
    fn parse_folder_skips_empty_names() {
        assert_eq!(parse_folder("/"), HlPath::default());
        assert_eq!(
            parse_folder("/Games//Doom/"),
            HlPath::new(["Games", "Doom"])
        );
    }

    #[tokio::test]
    async fn edit_file_lists_the_folder_again() -> anyhow::Result<()> {
        let files = hotline_server::InMemoryFileProvider::default();
        files.seed(&HlPath::default(), "a.txt", *b"a")?;
        let providers = hotline_server::Providers {
            files: std::sync::Arc::new(files),
            ..hotline_server::Providers::default()
        };
        let addr = test_support::start_server(providers).await?;
        let (client, _events) = test_support::join_admin(addr, "me").await?;
        let mut session = ClientSession::new("me", 0, client.encoding());
        session.client = Some(client);
        let names = |session: &ClientSession| -> Vec<String> {
            let files = session.files.as_deref().unwrap_or_default();
            files.iter().map(|f| f.name.to_string()).collect()
        };

        session
            .edit_file(FileEdit::NewFolder, "", "Docs")
            .finish(&mut session)
            .await;
        assert!(names(&session).contains(&"Docs".to_string()));
        session
            .edit_file(FileEdit::Move, "a.txt", "/Docs")
            .finish(&mut session)
            .await;
        assert_eq!(names(&session), ["Docs"]);
        session.delete_file("Docs").finish(&mut session).await;
        assert_eq!(names(&session), Vec::<String>::new());
        assert_eq!(session.folder_text(), "/");
        Ok(())
    }
}
