//! The server list of a tracker.

use hotline_proto::text_encoding::Encoding;
use hotline_tracker::ServerList;

use super::{ClientSession, Pending};
use crate::tasks::Task;
use crate::tracker;

impl ClientSession {
    /// Ask the tracker `name` at `address` for its servers. A failure shows
    /// its text as an error line, and the error is that text.
    pub(crate) fn list_tracker(
        address: Box<str>,
        name: &str,
        encoding: Encoding,
    ) -> Pending<Result<ServerList, Box<str>>> {
        let task = Task::tracker(format!("Listing tracker “{name}”"));
        Pending::new(task, async move {
            let list = tracker::query(&address, encoding).await;
            move |session: &mut Self| {
                list.map_err(|e| {
                    let text = format!("{e:#}").into_boxed_str();
                    session.show_error(text.clone());
                    text
                })
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use anyhow::Context;
    use hotline_proto::text_encoding::{self, EncodingHandle};

    use super::*;

    #[tokio::test]
    async fn list_tracker_shows_a_failure_as_an_error_line() -> anyhow::Result<()> {
        let listener = std::net::TcpListener::bind("127.0.0.1:0")?;
        let address = listener.local_addr()?.to_string();
        drop(listener);
        let mut session = ClientSession::new("me", 0, EncodingHandle::default());
        let request =
            ClientSession::list_tracker(address.into_boxed_str(), "a", text_encoding::DEFAULT);
        let error = request
            .finish(&mut session)
            .await
            .err()
            .context("the call succeeded")?;
        assert_eq!(session.error_count(), 1);
        assert_eq!(session.lines.last().context("missing")?.text, error);
        Ok(())
    }
}
