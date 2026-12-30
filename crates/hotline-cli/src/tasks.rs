//! The requests that run off the event loop, and the rows of the task list.

use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use futures::future::BoxFuture;
use futures::{FutureExt, Stream};

use crate::session::{ClientSession, Next, Pending};
use crate::view::View;

/// How long the finished tasks stay in the task list after the last one
/// ends.
const KEEP_FINISHED: Duration = Duration::from_millis(500);

/// What a reply does to the session and the view.
pub(crate) type Step = Box<dyn FnOnce(&mut ClientSession, &mut View, &mut Tasks) + Send>;

/// What Enter does on a task.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Stop {
    /// Cancel the task.
    Cancel,
    /// Cancel the task and end the connection.
    Disconnect,
}

/// The kind of a request, which sets what the task list lets the user do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    /// A request that only reads. The user can cancel it.
    Read,
    /// A request that changes the server. The user cannot cancel it.
    Change,
    /// A step of the login. A stop ends the connection.
    Login,
    /// The start of a transfer, whose own row follows it.
    Transfer,
    /// A request to a tracker, which goes on when the connection ends. The
    /// user can cancel it.
    Tracker,
}

impl Kind {
    /// What Enter does on the request.
    const fn stop(self) -> Option<Stop> {
        match self {
            Self::Read | Self::Tracker => Some(Stop::Cancel),
            Self::Login => Some(Stop::Disconnect),
            Self::Change | Self::Transfer => None,
        }
    }

    /// `true` if the row stays for a moment after the request ends.
    const fn keeps_row(self) -> bool {
        !matches!(self, Self::Transfer)
    }
}

/// A request as the task list shows it.
#[derive(Debug, Clone)]
pub(crate) struct Task {
    /// The text of the row, `None` for a request with no row.
    label: Option<Box<str>>,
    kind: Kind,
}

impl Task {
    /// A request that only reads.
    pub(crate) fn read(label: impl Into<Box<str>>) -> Self {
        Self::new(Kind::Read, label)
    }

    /// A request that changes the server.
    pub(crate) fn change(label: impl Into<Box<str>>) -> Self {
        Self::new(Kind::Change, label)
    }

    /// A step of the login.
    pub(crate) fn login(label: impl Into<Box<str>>) -> Self {
        Self::new(Kind::Login, label)
    }

    /// The start of a transfer.
    pub(crate) fn transfer(label: impl Into<Box<str>>) -> Self {
        Self::new(Kind::Transfer, label)
    }

    /// A request to a tracker.
    pub(crate) fn tracker(label: impl Into<Box<str>>) -> Self {
        Self::new(Kind::Tracker, label)
    }

    /// A request with no row, such as a keep-alive.
    pub(crate) const fn unlisted() -> Self {
        Self {
            label: None,
            kind: Kind::Change,
        }
    }

    fn new(kind: Kind, label: impl Into<Box<str>>) -> Self {
        Self {
            label: Some(label.into()),
            kind,
        }
    }
}

/// A task in the task list.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TaskId {
    Request(u64),
    Transfer(u64),
}

/// One row of the task list.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct TaskRow {
    pub id: TaskId,
    pub label: String,
    /// What Enter does, `None` if the task cannot stop.
    pub stop: Option<Stop>,
    /// `true` while a transfer waits for its turn in `hlc`'s queue.
    pub queued: bool,
    /// The part that is done, from 0 to 1, when the size is known.
    pub ratio: Option<f64>,
}

impl TaskRow {
    /// The lines of the row: the label, and a gauge when the ratio is known.
    pub(crate) fn height(&self) -> u16 {
        u16::from(self.ratio.is_some()).saturating_add(1)
    }

    /// The row of this task after it ends well, with a full gauge.
    fn finished(self) -> Self {
        Self {
            stop: None,
            queued: false,
            ratio: Some(1.0),
            ..self
        }
    }
}

/// A request that waits for its reply.
struct Running {
    id: u64,
    /// When the user started the first request of the chain.
    started: Instant,
    task: Task,
    step: BoxFuture<'static, Step>,
}

impl Pending<()> {
    /// Run the request with no row in the task list.
    pub(crate) fn run(self, tasks: &mut Tasks) {
        tasks.run(Task::unlisted(), self);
    }
}

/// The requests that run off the event loop.
pub(crate) struct Tasks {
    running: Vec<Running>,
    last_id: u64,
    /// The rows of the running tasks at the last `update`, with their start.
    shown: Vec<(Instant, TaskRow)>,
    /// The rows of the tasks that ended well, with their start.
    finished: Vec<(Instant, TaskRow)>,
    /// When the last task ended well.
    finished_at: Instant,
}

impl Default for Tasks {
    fn default() -> Self {
        Self {
            running: Vec::new(),
            last_id: 0,
            shown: Vec::new(),
            finished: Vec::new(),
            finished_at: Instant::now(),
        }
    }
}

impl Tasks {
    /// Run `request` as `task`, then give its value to `then`. Each request
    /// after it in a chain runs as the same task, in the same row.
    pub(crate) fn start<T: Send + 'static>(
        &mut self,
        task: Task,
        request: Pending<T>,
        then: impl FnOnce(T, &mut ClientSession, &mut View, &mut Self) + Send + 'static,
    ) {
        self.last_id = self.last_id.wrapping_add(1);
        self.spawn(self.last_id, Instant::now(), task, request, then, false);
    }

    /// Run `request` as the request `id`, whose chain started at `started`.
    /// `failed` is `true` if an earlier reply of its chain showed an error.
    fn spawn<T: Send + 'static>(
        &mut self,
        id: u64,
        started: Instant,
        task: Task,
        request: Pending<T>,
        then: impl FnOnce(T, &mut ClientSession, &mut View, &mut Self) + Send + 'static,
        failed: bool,
    ) {
        let next_task = task.clone();
        let keeps_row = task.kind.keeps_row();
        let step = async move {
            let apply = request.reply().await;
            let step: Step = Box::new(move |session, view, tasks| {
                let errors = session.error_count();
                let next = apply(session);
                // A chain that shows an error failed, and its row goes at once.
                let failed = failed || session.error_count() != errors;
                match next {
                    Next::Done(value) => {
                        then(value, session, view, tasks);
                        // A `then` that shows an error fails the chain too.
                        if !keeps_row || failed || session.error_count() != errors {
                            tasks.forget(TaskId::Request(id));
                        }
                    }
                    Next::Then(request) => {
                        tasks.spawn(id, started, next_task, request, then, failed);
                    }
                }
            });
            step
        };
        self.running.push(Running {
            id,
            started,
            task,
            step: step.boxed(),
        });
    }

    /// Run `request` as `task`.
    pub(crate) fn run(&mut self, task: Task, request: Pending<()>) {
        self.start(task, request, |(), _, _, _| {});
    }

    /// Stop the request `id`. Its reply does nothing.
    pub(crate) fn cancel(&mut self, id: u64) {
        self.running.retain(|r| r.id != id);
        self.forget(TaskId::Request(id));
    }

    /// Stop each request of the connection, and drop the rows of the
    /// connection. A request to a tracker goes on.
    pub(crate) fn end_connection(&mut self) {
        self.running.retain(|r| r.task.kind == Kind::Tracker);
        let running = &self.running;
        self.shown
            .retain(|(_, row)| running.iter().any(|r| TaskId::Request(r.id) == row.id));
        self.finished.clear();
    }

    /// Remove task `id` from the list when it ends, with no finished row.
    pub(crate) fn forget(&mut self, id: TaskId) {
        self.shown.retain(|(_, row)| row.id != id);
    }

    /// `true` while a request waits for its reply.
    pub(crate) const fn is_busy(&self) -> bool {
        !self.running.is_empty()
    }

    /// End each transfer of `session` that stopped, and start the next
    /// queued one. A task that ended well gets a finished row. The finished
    /// rows go [`KEEP_FINISHED`] after the last task ends. A transfer that
    /// failed goes at once.
    pub(crate) fn update(&mut self, session: &mut ClientSession) {
        for id in session.end_transfers() {
            self.forget(id);
        }
        let running = self.running_rows(session);
        let now = Instant::now();
        let count = self.finished.len();
        let ended = self
            .shown
            .drain(..)
            .filter(|(_, row)| running.iter().all(|(_, r)| r.id != row.id));
        self.finished
            .extend(ended.map(|(started, row)| (started, row.finished())));
        if self.finished.len() > count {
            self.finished_at = now;
        } else if now.saturating_duration_since(self.finished_at) >= KEEP_FINISHED {
            self.finished.clear();
        }
        self.shown = running;
    }

    /// The rows of the task list: each transfer of `session`, each request,
    /// and each task that ended well, in the order the user started them.
    pub(crate) fn rows(&self, session: &ClientSession) -> Vec<TaskRow> {
        let mut rows = self.running_rows(session);
        rows.extend(self.finished.iter().cloned());
        rows.sort_by_key(|&(started, _)| started);
        rows.into_iter().map(|(_, row)| row).collect()
    }

    /// The rows of the transfers of `session` and of the requests, with
    /// their start.
    fn running_rows(&self, session: &ClientSession) -> Vec<(Instant, TaskRow)> {
        let requests = self.running.iter().filter_map(|r| {
            let row = TaskRow {
                id: TaskId::Request(r.id),
                label: r.task.label.as_deref()?.to_string(),
                stop: r.task.kind.stop(),
                queued: false,
                ratio: None,
            };
            Some((r.started, row))
        });
        session.transfer_rows().chain(requests).collect()
    }
}

/// The step of each reply, as soon as its request has the reply. The stream
/// gives `None` while no request runs, and goes on with the next request.
impl Stream for Tasks {
    type Item = Step;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        if self.running.is_empty() {
            return Poll::Ready(None);
        }
        for (index, request) in self.running.iter_mut().enumerate() {
            if let Poll::Ready(step) = request.step.poll_unpin(cx) {
                self.running.remove(index);
                return Poll::Ready(Some(step));
            }
        }
        Poll::Pending
    }
}

#[cfg(test)]
mod tests {
    use anyhow::Context;
    use futures::StreamExt;
    use hotline_proto::types::HlPath;
    use hotline_proto::{FieldId, Opcode, text_encoding};

    use super::*;
    use crate::session::test_support;

    async fn tasks() -> anyhow::Result<(Tasks, ClientSession)> {
        let addr = test_support::start_server(hotline_server::Providers::default()).await?;
        let (client, _events) = test_support::join_admin(addr, "me").await?;
        let mut session = ClientSession::new("me", 0, client.encoding());
        session.connected(client, None);
        Ok((Tasks::default(), session))
    }

    /// The rows after an `update`, as the event loop shows them.
    fn update(tasks: &mut Tasks, session: &mut ClientSession) -> Vec<TaskRow> {
        tasks.update(session);
        tasks.rows(session)
    }

    #[tokio::test]
    async fn a_reply_runs_its_then_step() -> anyhow::Result<()> {
        let (mut tasks, mut session) = tasks().await?;
        let request = session.get_file_name_list(HlPath::default());
        tasks.start(
            Task::read("Listing root folder..."),
            request,
            |listed, _, view, _| {
                view.news_count = usize::from(listed);
            },
        );
        assert!(tasks.is_busy());
        let step = tasks.next().await.context("no task gave a step")?;
        let mut view = View::default();
        step(&mut session, &mut view, &mut tasks);
        assert_eq!(view.news_count, 1);
        assert!(!tasks.is_busy());
        Ok(())
    }

    #[tokio::test]
    async fn a_cancelled_request_gives_no_step() -> anyhow::Result<()> {
        let (mut tasks, mut session) = tasks().await?;
        let request = session.get_file_name_list(HlPath::default());
        tasks.start(
            Task::read("Listing root folder..."),
            request,
            |_, _, _, _| {},
        );
        tasks.cancel(1);
        assert!(!tasks.is_busy());
        assert!(tasks.next().await.is_none());
        assert!(update(&mut tasks, &mut session).is_empty());
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn requests_leave_in_the_order_of_their_start() -> anyhow::Result<()> {
        let addr = test_support::start_server(hotline_server::Providers::default()).await?;
        let (client, mut events) = test_support::join_admin(addr, "me").await?;
        let (mut tasks, mut view) = (Tasks::default(), View::default());
        let mut session = ClientSession::new("me", 0, client.encoding());
        session.connected(client, None);
        for number in 0..20 {
            session.send_chat(&format!("line {number}")).run(&mut tasks);
        }
        while let Some(step) = tasks.next().await {
            step(&mut session, &mut view, &mut tasks);
        }
        for number in 0..20 {
            let chat = test_support::next_request(&mut events, Opcode::ChatMsg).await?;
            let text = chat.string(FieldId::Data).context("no text")?;
            assert!(text.ends_with(&format!("line {number}")), "{text}");
        }
        Ok(())
    }

    #[tokio::test]
    async fn rows_keep_a_finished_request_for_a_moment() -> anyhow::Result<()> {
        let (mut tasks, mut session) = tasks().await?;
        tasks.run(Task::read("Listing root folder..."), session.get_msgs());
        assert_eq!(update(&mut tasks, &mut session).len(), 1);
        let step = tasks.next().await.context("no task gave a step")?;
        step(&mut session, &mut View::default(), &mut tasks);

        let rows = update(&mut tasks, &mut session);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].label, "Listing root folder...");
        assert_eq!(rows[0].stop, None);
        assert_eq!(rows[0].ratio, Some(1.0));
        tasks.finished_at -= KEEP_FINISHED;
        assert!(update(&mut tasks, &mut session).is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn rows_keep_the_order_the_user_started_them() -> anyhow::Result<()> {
        let (mut tasks, mut session) = tasks().await?;
        tasks.run(Task::read("Listing root folder..."), session.get_msgs());
        update(&mut tasks, &mut session);
        let step = tasks.next().await.context("no task gave a step")?;
        step(&mut session, &mut View::default(), &mut tasks);
        tasks.run(Task::read("Transferring messages..."), session.get_msgs());
        let rows = update(&mut tasks, &mut session);
        let labels: Vec<_> = rows.iter().map(|row| row.label.as_str()).collect();
        assert_eq!(
            labels,
            ["Listing root folder...", "Transferring messages..."]
        );
        assert_eq!(rows[0].ratio, Some(1.0));
        Ok(())
    }

    #[tokio::test]
    async fn rows_leave_out_an_unlisted_request() -> anyhow::Result<()> {
        let (mut tasks, mut session) = tasks().await?;
        tasks.run(Task::unlisted(), session.get_msgs());
        assert!(tasks.is_busy());
        assert!(update(&mut tasks, &mut session).is_empty());
        let step = tasks.next().await.context("no task gave a step")?;
        step(&mut session, &mut View::default(), &mut tasks);
        assert!(update(&mut tasks, &mut session).is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn rows_drop_a_failed_request_at_once() -> anyhow::Result<()> {
        let (mut tasks, mut session) = tasks().await?;
        let missing = HlPath::new(["missing"]);
        tasks.start(
            Task::read("Listing folder “missing”"),
            session.get_file_name_list(missing),
            |_, _, _, _| {},
        );
        assert_eq!(update(&mut tasks, &mut session).len(), 1);
        let step = tasks.next().await.context("no task gave a step")?;
        step(&mut session, &mut View::default(), &mut tasks);
        assert!(update(&mut tasks, &mut session).is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn rows_drop_a_request_whose_then_shows_an_error() -> anyhow::Result<()> {
        let (mut tasks, mut session) = tasks().await?;
        tasks.start(
            Task::read("Listing root folder..."),
            session.get_msgs(),
            |(), session, _, _| session.show_error("not shown"),
        );
        assert_eq!(update(&mut tasks, &mut session).len(), 1);
        let step = tasks.next().await.context("missing")?;
        step(&mut session, &mut View::default(), &mut tasks);
        assert!(update(&mut tasks, &mut session).is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn rows_drop_a_chain_whose_first_request_failed() -> anyhow::Result<()> {
        let (mut tasks, mut session) = tasks().await?;
        let missing = HlPath::new(["missing"]);
        let request = session
            .get_file_name_list(missing)
            .and_then(|session, _| session.get_msgs());
        tasks.run(Task::read("Listing folder “missing”"), request);
        assert_eq!(update(&mut tasks, &mut session).len(), 1);
        let step = tasks.next().await.context("no task gave a step")?;
        step(&mut session, &mut View::default(), &mut tasks);
        assert_eq!(update(&mut tasks, &mut session).len(), 1);
        let step = tasks.next().await.context("no task gave a step")?;
        step(&mut session, &mut View::default(), &mut tasks);
        assert!(update(&mut tasks, &mut session).is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn rows_drop_the_start_of_a_transfer_at_once() -> anyhow::Result<()> {
        let (mut tasks, mut session) = tasks().await?;
        tasks.run(Task::transfer("Downloading “a”"), session.get_msgs());
        assert_eq!(update(&mut tasks, &mut session).len(), 1);
        let step = tasks.next().await.context("no task gave a step")?;
        step(&mut session, &mut View::default(), &mut tasks);
        assert!(update(&mut tasks, &mut session).is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn rows_drop_a_cancelled_request_at_once() -> anyhow::Result<()> {
        let (mut tasks, mut session) = tasks().await?;
        tasks.run(Task::read("Listing root folder..."), session.get_msgs());
        assert_eq!(update(&mut tasks, &mut session).len(), 1);
        tasks.cancel(1);
        assert!(update(&mut tasks, &mut session).is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn end_connection_keeps_a_tracker_request() -> anyhow::Result<()> {
        let (mut tasks, mut session) = tasks().await?;
        let listener = std::net::TcpListener::bind("127.0.0.1:0")?;
        let address = listener.local_addr()?.to_string();
        drop(listener);
        tasks.run(Task::read("Listing root folder..."), session.get_msgs());
        let request = ClientSession::list_tracker(address.into_boxed_str(), text_encoding::DEFAULT);
        tasks.start(
            Task::tracker("Listing tracker “a”"),
            request,
            |_, _, _, _| {},
        );
        assert_eq!(update(&mut tasks, &mut session).len(), 2);
        tasks.end_connection();
        let rows = update(&mut tasks, &mut session);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].label, "Listing tracker “a”");
        assert!(tasks.next().await.is_some());
        assert!(tasks.next().await.is_none());
        Ok(())
    }

    #[test]
    fn a_finished_row_cannot_stop_and_has_a_full_gauge() {
        let row = TaskRow {
            id: TaskId::Transfer(1),
            label: "Downloading".into(),
            stop: Some(Stop::Cancel),
            queued: false,
            ratio: None,
        };
        let finished = row.finished();
        assert_eq!(finished.stop, None);
        assert_eq!(finished.ratio, Some(1.0));
    }

    #[tokio::test]
    async fn rows_show_a_request_at_once() -> anyhow::Result<()> {
        let (mut tasks, mut session) = tasks().await?;
        tasks.run(Task::login("Logging in..."), session.get_msgs());
        assert_eq!(
            update(&mut tasks, &mut session),
            [TaskRow {
                id: TaskId::Request(1),
                label: "Logging in...".into(),
                stop: Some(Stop::Disconnect),
                queued: false,
                ratio: None,
            }]
        );
        Ok(())
    }
}
