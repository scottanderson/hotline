//! The servers of one tracker, with a filter.

use hotline_tracker::{ServerList, TrackedServer};

use super::TextBox;

/// The most words of the filter that count.
const MAX_WORDS: usize = 25;

/// The servers of the tracker at `tracker` in the settings, or the
/// failure of its list.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct ServersBox {
    /// The index of the tracker in the settings.
    pub tracker: usize,
    pub name: Box<str>,
    /// The words of the filter, split at spaces.
    pub filter: TextBox,
    pub list: Result<ServerList, Box<str>>,
    /// The index of the selected server among the matches.
    pub selected: usize,
}

impl ServersBox {
    pub(crate) const fn new(
        tracker: usize,
        name: Box<str>,
        list: Result<ServerList, Box<str>>,
    ) -> Self {
        Self {
            tracker,
            name,
            filter: TextBox::new(),
            list,
            selected: 0,
        }
    }

    /// The servers that match the filter, ignoring case. The name or the
    /// description of a match holds each of the first 25 words, and holds
    /// no word that starts with `-`.
    pub(crate) fn matches(&self) -> impl Iterator<Item = &TrackedServer> {
        let filter = self.filter.as_str().to_lowercase();
        let words: Vec<(bool, String)> = filter
            .split(' ')
            .filter(|word| !word.is_empty())
            .take(MAX_WORDS)
            .map(|word| match word.strip_prefix('-') {
                Some(word) => (true, word.to_owned()),
                None => (false, word.to_owned()),
            })
            .filter(|(_, word)| !word.is_empty())
            .collect();
        self.list
            .as_ref()
            .map_or(&[][..], |list| &list.servers)
            .iter()
            .filter(move |server| {
                if words.is_empty() {
                    return true;
                }
                let name = server.name.to_lowercase();
                let description = server.description.to_lowercase();
                words.iter().all(|(negative, word)| {
                    (name.contains(word) || description.contains(word)) != *negative
                })
            })
    }

    /// The selected server, if any matches.
    pub(crate) fn chosen(&self) -> Option<&TrackedServer> {
        self.matches().nth(self.selected)
    }

    pub(crate) const fn select_previous(&mut self) {
        self.selected = self.selected.saturating_sub(1);
    }

    pub(crate) fn select_next(&mut self) {
        let last = self.matches().count().saturating_sub(1);
        self.selected = self.selected.saturating_add(1).min(last);
    }

    /// Change the filter with `edit`. When `edit` returns `true`, select
    /// the first match.
    pub(crate) fn edit(&mut self, edit: impl FnOnce(&mut TextBox) -> bool) {
        if edit(&mut self.filter) {
            self.selected = 0;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn server(name: &str, description: &str) -> TrackedServer {
        TrackedServer {
            ip: [10, 0, 0, 1],
            port: 5500,
            user_count: 3,
            name: name.into(),
            description: description.into(),
        }
    }

    fn servers_box() -> ServersBox {
        let list = ServerList {
            total: 3,
            servers: vec![
                server("Alpha", "music"),
                server("Beta", "games"),
                server("Gamma", "MUSIC and art"),
            ],
        };
        ServersBox::new(0, "Featured".into(), Ok(list))
    }

    fn names(servers: &ServersBox) -> Vec<&str> {
        servers.matches().map(|server| &*server.name).collect()
    }

    #[test]
    fn matches_holds_the_filter_in_the_name_or_the_description() {
        let mut servers = servers_box();
        assert_eq!(names(&servers), ["Alpha", "Beta", "Gamma"]);
        servers.filter = "Music".into();
        assert_eq!(names(&servers), ["Alpha", "Gamma"]);
        servers.filter = "bet".into();
        assert_eq!(names(&servers), ["Beta"]);
    }

    #[test]
    fn matches_needs_each_word_and_no_word_after_a_dash() {
        let mut servers = servers_box();
        servers.filter = "music  art".into();
        assert_eq!(names(&servers), ["Gamma"]);
        servers.filter = "music -art".into();
        assert_eq!(names(&servers), ["Alpha"]);
        servers.filter = "- ".into();
        assert_eq!(names(&servers), ["Alpha", "Beta", "Gamma"]);
    }

    #[test]
    fn select_next_stops_at_the_last_match() {
        let mut servers = servers_box();
        servers.filter = "music".into();
        servers.select_next();
        servers.select_next();
        assert_eq!(servers.chosen().map(|server| &*server.name), Some("Gamma"));
        servers.select_previous();
        servers.select_previous();
        assert_eq!(servers.chosen().map(|server| &*server.name), Some("Alpha"));
    }

    #[test]
    fn a_failed_list_has_no_matches() {
        let servers = ServersBox::new(0, "Featured".into(), Err("refused".into()));
        assert_eq!(servers.chosen(), None);
    }
}
