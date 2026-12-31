use std::borrow::Cow;

use hotline_proto::consts::Access;

use super::{MenuItem, Tab, TextBox};

/// One entry in the command palette.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Command {
    /// Open this tab.
    OpenTab(Tab),
    Broadcast,
    Options,
    /// Go to the Tasks tab, or from it back to the tab before it.
    Tasks,
    /// Invite a user to the room `chat_id`.
    Invite(u32),
    /// Set the subject of the room `chat_id`.
    Subject(u32),
    /// Leave the room `chat_id`.
    Leave(u32),
    /// Log in again to the server of the last connection.
    Reconnect,
    /// End the connection, and stay open.
    Disconnect,
    /// Ask for a server, then connect to it.
    ConnectTo,
    /// Open the bookmarks.
    Bookmarks,
    /// Open the trackers.
    Trackers,
    Quit,
    /// Run `item` of the user menu on the user `user_id`.
    User(u16, MenuItem),
}

impl Command {
    /// The text the palette shows and matches.
    pub(crate) fn label(self, tabs: &[(Tab, String)]) -> String {
        match self {
            Self::OpenTab(tab) => {
                let label = tabs.iter().find(|&&(t, _)| t == tab).map(|(_, l)| l);
                format!("Go to {}", label.map_or("", String::as_str))
            }
            Self::Broadcast => "Broadcast".into(),
            Self::Options => "Options".into(),
            Self::Tasks => "Show or hide the tasks".into(),
            Self::Invite(_) => "Invite to this room".into(),
            Self::Subject(_) => "Set the room subject".into(),
            Self::Leave(_) => "Leave this room".into(),
            Self::Reconnect => "Reconnect".into(),
            Self::Disconnect => "Disconnect".into(),
            Self::ConnectTo => "Connect to".into(),
            Self::Bookmarks => "Bookmarks".into(),
            Self::Trackers => "Trackers".into(),
            Self::Quit => "Quit".into(),
            Self::User(_, item) => item.label().into(),
        }
    }

    /// The privileges that turn the command on. Any one of them is enough.
    pub(crate) const fn enabled_by(self) -> Access {
        match self {
            Self::Broadcast => Access::BROADCAST,
            Self::User(_, item) => item.enabled_by(),
            _ => Access::empty(),
        }
    }
}

/// One row of the palette.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Entry {
    pub command: Command,
    /// The text the palette shows and matches.
    pub label: String,
    /// The key that runs the command, or `""`.
    pub key: Cow<'static, str>,
}

/// The command palette, or the action menu: the commands that match `input`.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Palette {
    /// The title shown while `input` is empty.
    pub title: &'static str,
    pub input: TextBox,
    /// The rows, in palette order.
    entries: Vec<Entry>,
    pub selected: usize,
}

impl Palette {
    /// A palette of `commands`, each with the key that runs it. `tabs`
    /// names each tab.
    pub(crate) fn new(
        title: &'static str,
        commands: impl IntoIterator<Item = (Command, Cow<'static, str>)>,
        tabs: &[(Tab, String)],
    ) -> Self {
        Self {
            title,
            input: TextBox::new(),
            entries: commands
                .into_iter()
                .map(|(command, key)| Entry {
                    command,
                    label: command.label(tabs),
                    key,
                })
                .collect(),
            selected: 0,
        }
    }

    /// The rows whose label holds `input`, ignoring case.
    pub(crate) fn matches(&self) -> impl Iterator<Item = &Entry> {
        let input = self.input.as_str().to_lowercase();
        self.entries
            .iter()
            .filter(move |entry| entry.label.to_lowercase().contains(&input))
    }

    /// The selected command, if any matches.
    pub(crate) fn chosen(&self) -> Option<Command> {
        self.matches().nth(self.selected).map(|entry| entry.command)
    }

    pub(crate) const fn select_previous(&mut self) {
        self.selected = self.selected.saturating_sub(1);
    }

    pub(crate) fn select_next(&mut self) {
        let last = self.matches().count().saturating_sub(1);
        self.selected = self.selected.saturating_add(1).min(last);
    }

    /// Change the filter text with `edit`. When `edit` returns `true`,
    /// select the first match.
    pub(crate) fn edit(&mut self, edit: impl FnOnce(&mut TextBox) -> bool) {
        if edit(&mut self.input) {
            self.selected = 0;
        }
    }
}
