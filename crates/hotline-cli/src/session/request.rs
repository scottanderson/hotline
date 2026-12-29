//! A request to the server that runs off the event loop.

use std::fmt::Display;
use std::future::Future;
use std::io::{self, ErrorKind};

use futures::future::BoxFuture;
use hotline_client::ClientError;

use super::{ClientSession, display_text};
use crate::line::{Line, LineKind};
use crate::tasks::Task;

/// The error line of a request that fails with `e`. A server error shows
/// only its text, or `failed` with "unknown error" when it has no text.
pub(crate) fn failure(failed: impl Display, e: &ClientError) -> String {
    match e {
        ClientError::Server(Some(text)) => display_text(text),
        ClientError::Io(e) if e.kind() == ErrorKind::NotConnected => "not connected".into(),
        ClientError::Server(None) => format!("{failed}: unknown error"),
        e => format!("{failed}: {e}"),
    }
}

/// A request that has no connection.
pub(super) struct NotConnected;

impl From<NotConnected> for ClientError {
    fn from(_: NotConnected) -> Self {
        io::Error::from(ErrorKind::NotConnected).into()
    }
}

impl From<NotConnected> for Line {
    fn from(_: NotConnected) -> Self {
        Self::error("not connected")
    }
}

/// What a reply does to the session.
type Apply<T> = Box<dyn FnOnce(&mut ClientSession) -> Next<T> + Send>;

/// The result of a reply: a value, or the next request of a chain.
pub(crate) enum Next<T> {
    Done(T),
    Then(Pending<T>),
}

/// A request whose future needs no session. Its reply then changes the
/// session and gives a `T`.
#[must_use]
pub(crate) struct Pending<T> {
    /// The row of the request in the task list. `None` shows no row.
    pub(crate) task: Option<Task>,
    reply: BoxFuture<'static, Apply<T>>,
}

impl<T: 'static> Pending<T> {
    /// Wait for `future`, then apply its output to the session.
    pub(super) fn new<F, A>(task: impl Into<Option<Task>>, future: F) -> Self
    where
        F: Future<Output = A> + Send + 'static,
        A: FnOnce(&mut ClientSession) -> T + Send + 'static,
    {
        let reply = Box::pin(async move {
            let apply = future.await;
            Box::new(move |session: &mut ClientSession| Next::Done(apply(session))) as Apply<T>
        });
        let task = task.into();
        Self { task, reply }
    }

    /// Wait for `future`, then give its value to `ok`. A failure shows its
    /// [`failure`] as an error line, and gives `T::default()`.
    pub(super) fn report<V>(
        task: impl Into<Option<Task>>,
        failed: impl Display + Send + 'static,
        future: impl Future<Output = Result<V, ClientError>> + Send + 'static,
        ok: impl FnOnce(&mut ClientSession, V) -> T + Send + 'static,
    ) -> Self
    where
        T: Default,
        V: Send + 'static,
    {
        Self::new(task, async move {
            let result = future.await;
            move |session: &mut ClientSession| match result {
                Ok(value) => ok(session, value),
                Err(e) => {
                    session.push(failure(&failed, &e), LineKind::Error);
                    T::default()
                }
            }
        })
    }

    /// Wait for `future`, and give its output.
    pub(super) fn wait<F>(task: impl Into<Option<Task>>, future: F) -> Self
    where
        F: Future<Output = T> + Send + 'static,
        T: Send,
    {
        Self::new(task, async move {
            let value = future.await;
            move |_: &mut ClientSession| value
        })
    }

    /// A request that sends nothing and gives `value`.
    pub(super) fn ready(value: T) -> Self
    where
        T: Send,
    {
        Self::wait(None, async move { value })
    }

    /// After this reply, run the request that `next` makes from its value.
    pub(crate) fn and_then<U: 'static>(
        self,
        next: impl FnOnce(&mut ClientSession, T) -> Pending<U> + Send + 'static,
    ) -> Pending<U> {
        let reply = Box::pin(async move {
            let apply = self.reply.await;
            Box::new(move |session: &mut ClientSession| match apply(session) {
                Next::Done(value) => Next::Then(next(session, value)),
                Next::Then(request) => Next::Then(request.and_then(next)),
            }) as Apply<U>
        });
        let task = self.task;
        Pending { task, reply }
    }

    /// After this reply, change its value with `f`.
    pub(crate) fn map<U: 'static>(
        self,
        f: impl FnOnce(&mut ClientSession, T) -> U + Send + 'static,
    ) -> Pending<U> {
        let reply = Box::pin(async move {
            let apply = self.reply.await;
            Box::new(move |session: &mut ClientSession| match apply(session) {
                Next::Done(value) => Next::Done(f(session, value)),
                Next::Then(request) => Next::Then(request.map(f)),
            }) as Apply<U>
        });
        let task = self.task;
        Pending { task, reply }
    }

    /// Wait for the reply. The caller applies it to the session.
    pub(crate) async fn reply(self) -> impl FnOnce(&mut ClientSession) -> Next<T> + Send {
        self.reply.await
    }

    /// Run the request and each request after it on `session`.
    #[cfg(test)]
    pub(crate) async fn finish(mut self, session: &mut ClientSession) -> T {
        loop {
            match (self.reply.await)(session) {
                Next::Done(value) => return value,
                Next::Then(request) => self = request,
            }
        }
    }
}

impl<T: 'static> Pending<Result<T, Line>> {
    /// After this reply, run the request that `next` makes with its value. A
    /// failure shows its line, and ends the chain.
    pub(super) fn report_then(
        self,
        next: impl FnOnce(&mut ClientSession, T) -> Pending<()> + Send + 'static,
    ) -> Pending<()> {
        self.and_then(move |session, result| match result {
            Ok(value) => next(session, value),
            Err(line) => {
                session.push(line.text, line.kind);
                Pending::ready(())
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn failure_shows_only_the_text_of_a_server_error() {
        let error = ClientError::Server(Some(String::from("\rno")));
        assert_eq!(failure("failed to post", &error), "no");
    }

    #[test]
    fn failure_shows_unknown_error_for_a_server_error_with_no_text() {
        let error = ClientError::Server(None);
        assert_eq!(
            failure("failed to post", &error),
            "failed to post: unknown error"
        );
    }

    #[test]
    fn failure_shows_what_failed_with_another_error() {
        let error = ClientError::Timeout;
        assert_eq!(
            failure("failed to post", &error),
            "failed to post: the server did not reply in time"
        );
    }
}
