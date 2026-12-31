//! The settings file of `hlc`, `$XDG_CONFIG_HOME/hlc/config.toml`.

use std::borrow::Cow;
use std::ffi::OsString;
use std::path::{Path, PathBuf};

use anyhow::Context;
use hotline_proto::text_encoding::Encoding;
use hotline_proto::types::UserChangeOptions;
use serde::{Deserialize, Serialize};

use crate::bell::Bell;
use crate::connect::{Target, parse_address};

mod edit;

/// The settings that `hlc` keeps from one run to the next. A command-line
/// flag overrides a setting.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct Config {
    /// The name in the user list. `None` until the user gives one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<Box<str>>,
    pub icon: u16,
    /// `true` if each transfer waits until each older one ends.
    pub queue_transfers: bool,
    /// `true` to answer a private message with `automatic_response_text`.
    pub automatic_response: bool,
    /// The reply to a private message while `automatic_response` is on.
    #[serde(skip_serializing_if = "str::is_empty")]
    pub automatic_response_text: Box<str>,
    /// `true` to refuse private messages.
    pub refuse_pm: bool,
    /// `true` to refuse private chat invitations.
    pub refuse_chat: bool,
    /// The events that ring the bell.
    pub bell: Bell,
    /// The name of the bookmark that `hlc` connects to when it starts.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub auto_connect: Option<Box<str>>,
    /// The saved servers, in the order of the server list.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub bookmarks: Vec<Bookmark>,
    /// The trackers of the tracker list, in its order.
    #[serde(skip_serializing_if = "Tracker::are_default")]
    pub trackers: Vec<Tracker>,
}

/// A saved server, and the login on it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Bookmark {
    /// The name, or `None` for [`Bookmark::default_name`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<Box<str>>,
    /// `host` or `host:port`.
    pub address: Box<str>,
    #[serde(default, skip_serializing_if = "str::is_empty")]
    pub login: Box<str>,
    /// The password as the user typed it.
    #[serde(default, skip_serializing_if = "str::is_empty")]
    pub password: Box<str>,
}

impl Bookmark {
    /// The name of a bookmark that has no name of its own: `login@address`,
    /// or `address` for an empty login.
    pub(crate) fn default_name<'a>(login: &'_ str, address: &'a str) -> Cow<'a, str> {
        match login {
            "" => address.into(),
            login => format!("{login}@{address}").into(),
        }
    }

    /// The name of the bookmark. An empty name gives
    /// [`Bookmark::default_name`].
    pub(crate) fn name(&self) -> Cow<'_, str> {
        match self.name.as_deref() {
            None | Some("") => Self::default_name(&self.login, &self.address),
            Some(name) => name.into(),
        }
    }

    /// The server and the login of the bookmark, with `encoding`. `None`
    /// when [`parse_address`] refuses the address.
    pub(crate) fn target(&self, encoding: Encoding) -> Option<Target> {
        let (host, port) = parse_address(&self.address)?;
        Some(Target {
            name: Some(self.name().into()),
            host,
            port,
            login: self.login.to_string(),
            password: self.password.to_string(),
            encoding,
        })
    }
}

/// A tracker, which lists the servers that it knows.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Tracker {
    pub name: Box<str>,
    /// `host` or `host:port`.
    pub address: Box<str>,
}

impl Tracker {
    /// The trackers of a new settings file, as `(name, address)`.
    const DEFAULT: [(&str, &str); 6] = [
        ("Featured Servers", "hltracker.com"),
        ("Higher Intellect", "tracker.preterhuman.net"),
        ("VesperNet", "tracker.vespernet.net"),
        ("Nailbat", "tracked.nailbat.com"),
        ("Test Pattern", "hotline.duckdns.org"),
        ("UberSoft", "hotline.ubersoft.org"),
    ];

    /// The trackers of a new settings file.
    pub(crate) fn defaults() -> Vec<Self> {
        Self::DEFAULT
            .into_iter()
            .map(|(name, address)| Self {
                name: name.into(),
                address: address.into(),
            })
            .collect()
    }

    /// `true` if `trackers` are the trackers of a new settings file.
    fn are_default(trackers: &[Self]) -> bool {
        trackers.len() == Self::DEFAULT.len()
            && trackers
                .iter()
                .zip(Self::DEFAULT)
                .all(|(tracker, (name, address))| {
                    *tracker.name == *name && *tracker.address == *address
                })
    }
}

impl Default for Config {
    fn default() -> Self {
        Self {
            name: None,
            icon: 414,
            queue_transfers: true,
            automatic_response: false,
            automatic_response_text: Box::default(),
            refuse_pm: false,
            refuse_chat: false,
            bell: Bell::DEFAULT,
            auto_connect: None,
            bookmarks: Vec::new(),
            trackers: Tracker::defaults(),
        }
    }
}

impl Config {
    /// Save `bookmark` in place of the bookmark named `old_name`, else of
    /// the bookmark of its own name, else at the end. Remove each other
    /// bookmark of its name. `auto_connect` follows a new name.
    pub(crate) fn save_bookmark(&mut self, old_name: Option<&str>, bookmark: Bookmark) {
        let name = bookmark.name().into_owned();
        let position = |name: &str| self.bookmarks.iter().position(|b| *b.name() == *name);
        let slot = old_name.and_then(position).or_else(|| position(&name));
        if old_name.is_some() && self.auto_connect.as_deref() == old_name {
            self.auto_connect = Some(name.as_str().into());
        }
        let mut new = Some(bookmark);
        self.bookmarks = std::mem::take(&mut self.bookmarks)
            .into_iter()
            .enumerate()
            .filter_map(|(i, b)| match Some(i) == slot {
                true => new.take(),
                false => (b.name() != name).then_some(b),
            })
            .collect();
        self.bookmarks.extend(new);
    }

    /// Whether [`Config::save_bookmark`] with `old_name` and a bookmark
    /// named `name` removes another bookmark.
    pub(crate) fn replaces_bookmark(&self, old_name: Option<&str>, name: &str) -> bool {
        old_name != Some(name) && self.bookmarks.iter().any(|b| *b.name() == *name)
    }

    /// Name the bookmark at `index` in `auto_connect`, or clear
    /// `auto_connect` if it names that bookmark. `None` when there is no
    /// such bookmark, else `true` if `auto_connect` names it.
    pub(crate) fn toggle_auto_connect(&mut self, index: usize) -> Option<bool> {
        let name = self.bookmarks.get(index)?.name();
        let on = self.auto_connect.as_deref() != Some(&*name);
        self.auto_connect = on.then(|| name.into());
        Some(on)
    }

    /// Remove the bookmark at `index`, and clear `auto_connect` if it names
    /// no bookmark that is left. `None` when there is no such bookmark.
    pub(crate) fn delete_bookmark(&mut self, index: usize) -> Option<Bookmark> {
        let bookmark = (index < self.bookmarks.len()).then(|| self.bookmarks.remove(index))?;
        let name = bookmark.name();
        if !self.bookmarks.iter().any(|b| b.name() == name) {
            self.auto_connect.take_if(|auto| **auto == *name);
        }
        Some(bookmark)
    }

    /// The server of the first bookmark with the name in `auto_connect`.
    pub(crate) fn auto_connect(&self, encoding: Encoding) -> Option<Target> {
        let name = self.auto_connect.as_deref()?;
        self.bookmarks
            .iter()
            .find(|bookmark| *bookmark.name() == *name)?
            .target(encoding)
    }
}

impl Config {
    /// The options of the options form (Alt-O).
    pub(crate) fn user_options(&self) -> UserChangeOptions {
        [
            (UserChangeOptions::REFUSE_PM, self.refuse_pm),
            (UserChangeOptions::REFUSE_CHAT, self.refuse_chat),
            (
                UserChangeOptions::AUTOMATIC_RESPONSE,
                self.automatic_response,
            ),
        ]
        .into_iter()
        .filter_map(|(flag, on)| on.then_some(flag))
        .collect()
    }

    /// Set the options of the options form (Alt-O).
    pub(crate) const fn set_user_options(&mut self, options: UserChangeOptions) {
        self.refuse_pm = options.contains(UserChangeOptions::REFUSE_PM);
        self.refuse_chat = options.contains(UserChangeOptions::REFUSE_CHAT);
        self.automatic_response = options.contains(UserChangeOptions::AUTOMATIC_RESPONSE);
    }
}

/// A [`Config`] and the file that it comes from.
#[derive(Debug)]
pub(crate) struct ConfigFile {
    pub config: Config,
    /// `None` when there is no `XDG_CONFIG_HOME` and no home folder.
    path: Option<PathBuf>,
}

impl ConfigFile {
    /// Read the settings file. A file that does not exist gives the defaults.
    pub(crate) fn load() -> anyhow::Result<Self> {
        let path = path(std::env::var_os("XDG_CONFIG_HOME"), std::env::home_dir());
        Ok(Self {
            config: match &path {
                Some(path) => read(path)?,
                None => Config::default(),
            },
            path,
        })
    }

    /// `config` with no file.
    #[cfg(test)]
    pub(crate) const fn unsaved(config: Config) -> Self {
        Self { config, path: None }
    }

    /// Write the settings file, and make its folder if it does not exist.
    pub(crate) fn save(&self) -> anyhow::Result<()> {
        match &self.path {
            Some(path) => write(path, &self.config),
            None => Ok(()),
        }
    }
}

/// The path of the settings file: `$XDG_CONFIG_HOME/hlc/config.toml`, or
/// `<home>/.config/hlc/config.toml` when `XDG_CONFIG_HOME` is not an absolute
/// path.
fn path(xdg_config_home: Option<OsString>, home: Option<PathBuf>) -> Option<PathBuf> {
    let xdg = xdg_config_home.map(PathBuf::from);
    let base = if xdg.as_deref().is_some_and(Path::is_absolute) {
        xdg
    } else {
        home.map(|home| home.join(".config"))
    }?;
    Some(base.join("hlc").join("config.toml"))
}

/// Read the settings at `path`, or the defaults if `path` does not exist.
fn read(path: &Path) -> anyhow::Result<Config> {
    match std::fs::read_to_string(path) {
        Ok(text) => toml_edit::de::from_str(&text).with_context(|| path.display().to_string()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Config::default()),
        Err(e) => Err(e).with_context(|| path.display().to_string()),
    }
}

/// Write `config` to `path`. Each setting that stays the same keeps its
/// text and its comments. On Unix, only the owner can read the file.
fn write(path: &Path, config: &Config) -> anyhow::Result<()> {
    let new = toml_edit::ser::to_string_pretty(config)?;
    let text = match std::fs::read_to_string(path) {
        Ok(old) => edit::update(&old, &new).unwrap_or(new),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => new,
        Err(e) => return Err(e).with_context(|| path.display().to_string()),
    };
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).with_context(|| dir.display().to_string())?;
    }
    write_private(path, text.as_bytes()).with_context(|| path.display().to_string())
}

/// Write `bytes` to `path` with mode 0600.
#[cfg(unix)]
fn write_private(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};

    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(path)?;
    file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
    file.write_all(bytes)
}

/// Write `bytes` to `path`.
#[cfg(not(unix))]
fn write_private(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    std::fs::write(path, bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn path_takes_an_absolute_xdg_config_home() {
        assert_eq!(
            path(Some("/x".into()), Some("/home/a".into())),
            Some(PathBuf::from("/x/hlc/config.toml"))
        );
    }

    #[test]
    fn path_falls_back_to_home_for_a_relative_or_missing_xdg_config_home() {
        let expected = Some(PathBuf::from("/home/a/.config/hlc/config.toml"));
        assert_eq!(path(Some("x".into()), Some("/home/a".into())), expected);
        assert_eq!(path(None, Some("/home/a".into())), expected);
        assert_eq!(path(None, None), None);
    }

    #[test]
    fn read_gives_the_defaults_for_a_missing_file() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let config = read(&dir.path().join("config.toml"))?;
        assert_eq!(config, Config::default());
        Ok(())
    }

    #[test]
    fn read_fills_each_missing_setting_with_its_default() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let file = dir.path().join("config.toml");
        std::fs::write(
            &file,
            "name = \"Alice\"\n\n[bell]\nchat = true\nroom = false\n",
        )?;
        let config = read(&file)?;
        assert_eq!(config.name.as_deref(), Some("Alice"));
        assert_eq!(config.bell, (Bell::DEFAULT - Bell::ROOM) | Bell::CHAT);
        assert!(config.queue_transfers);
        Ok(())
    }

    #[test]
    fn write_makes_the_folder_and_read_gives_the_same_settings() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let file = dir.path().join("hlc").join("config.toml");
        let config = Config {
            name: Some("Alice".into()),
            icon: 128,
            queue_transfers: false,
            automatic_response: true,
            automatic_response_text: "away".into(),
            refuse_pm: true,
            refuse_chat: false,
            bell: Bell::empty(),
            ..Config::default()
        };
        write(&file, &config)?;
        let text = std::fs::read_to_string(&file)?;
        assert!(
            text.contains(
                "automatic_response = true\nautomatic_response_text = \"away\"\nrefuse_pm = true\n"
            ),
            "{text}"
        );
        assert_eq!(read(&file)?, config);
        Ok(())
    }

    #[test]
    fn write_leaves_out_a_blank_automatic_response_text() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let file = dir.path().join("config.toml");
        write(&file, &Config::default())?;
        let text = std::fs::read_to_string(&file)?;
        assert!(text.contains("automatic_response = false\n"), "{text}");
        assert!(!text.contains("automatic_response_text"), "{text}");
        Ok(())
    }

    #[test]
    fn user_options_gives_back_the_options_that_set_user_options_takes() {
        let mut config = Config::default();
        let options = UserChangeOptions::REFUSE_CHAT | UserChangeOptions::AUTOMATIC_RESPONSE;
        config.set_user_options(options);
        assert_eq!(config.user_options(), options);
        config.set_user_options(UserChangeOptions::all());
        assert_eq!(config.user_options(), UserChangeOptions::all());
    }

    #[test]
    fn write_keeps_the_comments_of_the_user() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let file = dir.path().join("config.toml");
        std::fs::write(&file, "# my name\nname = \"Alice\"\nicon = 0\n")?;
        let mut config = read(&file)?;
        config.icon = 128;
        write(&file, &config)?;

        let text = std::fs::read_to_string(&file)?;
        assert!(
            text.starts_with("# my name\nname = \"Alice\"\nicon = 128\n"),
            "{text}"
        );
        assert_eq!(read(&file)?, config);
        Ok(())
    }

    #[test]
    fn write_and_read_keep_each_bookmark() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let file = dir.path().join("config.toml");
        let config = Config {
            bookmarks: vec![
                Bookmark {
                    name: Some("Home".into()),
                    address: "example.com:5600".into(),
                    login: "alice".into(),
                    password: "secret".into(),
                },
                Bookmark {
                    name: Some("Guest".into()),
                    address: "example.org".into(),
                    login: "".into(),
                    password: "".into(),
                },
            ],
            auto_connect: Some("Home".into()),
            ..Config::default()
        };
        write(&file, &config)?;
        let text = std::fs::read_to_string(&file)?;
        assert!(
            text.contains("[[bookmarks]]\nname = \"Guest\"\naddress = \"example.org\"\n"),
            "{text}"
        );
        assert_eq!(read(&file)?, config);
        Ok(())
    }

    #[test]
    fn write_leaves_out_the_default_name_of_a_bookmark() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let file = dir.path().join("config.toml");
        let bookmark = Bookmark {
            name: None,
            address: "example.com".into(),
            login: "alice".into(),
            password: "".into(),
        };
        let config = Config {
            bookmarks: vec![bookmark.clone()],
            ..Config::default()
        };
        write(&file, &config)?;
        let text = std::fs::read_to_string(&file)?;
        assert!(!text.contains("name ="), "{text}");
        assert_eq!(read(&file)?, config);
        assert_eq!(&*bookmark.name(), "alice@example.com");
        Ok(())
    }

    #[test]
    fn write_leaves_out_only_the_default_trackers() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let file = dir.path().join("config.toml");
        write(&file, &Config::default())?;
        let text = std::fs::read_to_string(&file)?;
        assert!(!text.contains("trackers"), "{text}");
        assert_eq!(read(&file)?.trackers, Tracker::defaults());

        for trackers in [
            Vec::new(),
            vec![Tracker {
                name: "Home".into(),
                address: "tracker.example.com:5498".into(),
            }],
        ] {
            let config = Config {
                trackers,
                ..Config::default()
            };
            write(&file, &config)?;
            assert_eq!(read(&file)?, config);
        }
        Ok(())
    }

    #[test]
    fn read_gives_the_default_name_to_a_bookmark_with_an_empty_name() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let file = dir.path().join("config.toml");
        std::fs::write(
            &file,
            "[[bookmarks]]\nname = \"\"\naddress = \"example.com\"\nlogin = \"bob\"\n",
        )?;
        assert_eq!(&*read(&file)?.bookmarks[0].name(), "bob@example.com");
        Ok(())
    }

    #[test]
    fn read_refuses_an_unknown_bookmark_field() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let file = dir.path().join("config.toml");
        std::fs::write(
            &file,
            "[[bookmarks]]\nname = \"a\"\naddress = \"b\"\nport = 1\n",
        )?;
        assert!(read(&file).is_err());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn write_lets_only_the_owner_read_the_file() -> anyhow::Result<()> {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir()?;
        let file = dir.path().join("config.toml");
        std::fs::write(&file, "")?;
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o644))?;
        write(&file, &Config::default())?;
        let mode = std::fs::metadata(&file)?.permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        Ok(())
    }

    #[test]
    fn save_bookmark_replaces_the_bookmark_of_the_same_name() {
        let mut config = Config::default();
        config.save_bookmark(None, bookmark("a", "one"));
        config.save_bookmark(None, bookmark("b", "two"));
        config.save_bookmark(None, bookmark("a", "three"));
        assert_eq!(
            config.bookmarks,
            [bookmark("a", "three"), bookmark("b", "two")]
        );
    }

    #[test]
    fn save_bookmark_renames_the_old_bookmark_and_auto_connect() {
        let mut config = Config {
            bookmarks: vec![
                bookmark("a", "one"),
                bookmark("b", "two"),
                bookmark("c", "three"),
            ],
            auto_connect: Some("a".into()),
            ..Config::default()
        };
        config.save_bookmark(Some("a"), bookmark("c", "four"));
        assert_eq!(
            config.bookmarks,
            [bookmark("c", "four"), bookmark("b", "two")]
        );
        assert_eq!(config.auto_connect.as_deref(), Some("c"));
        config.save_bookmark(Some("x"), bookmark("d", "five"));
        assert_eq!(config.bookmarks.len(), 3);
        assert_eq!(config.auto_connect.as_deref(), Some("c"));
    }

    #[test]
    fn replaces_bookmark_only_when_another_bookmark_has_the_name() {
        let mut config = Config::default();
        config.save_bookmark(None, bookmark("a", "one"));
        config.save_bookmark(None, bookmark("b", "two"));
        assert!(config.replaces_bookmark(None, "a"));
        assert!(config.replaces_bookmark(Some("b"), "a"));
        assert!(!config.replaces_bookmark(Some("a"), "a"));
        assert!(!config.replaces_bookmark(None, "c"));
        assert!(!config.replaces_bookmark(Some("a"), "c"));
    }

    fn bookmark(name: &str, address: &str) -> Bookmark {
        Bookmark {
            name: Some(name.into()),
            address: address.into(),
            login: "alice".into(),
            password: "secret".into(),
        }
    }

    #[test]
    fn toggle_auto_connect_names_one_bookmark_only() {
        let mut config = Config {
            bookmarks: vec![bookmark("a", "one"), bookmark("b", "two")],
            auto_connect: Some("a".into()),
            ..Config::default()
        };
        assert_eq!(config.toggle_auto_connect(1), Some(true));
        assert_eq!(config.auto_connect.as_deref(), Some("b"));
        assert_eq!(config.toggle_auto_connect(1), Some(false));
        assert_eq!(config.auto_connect, None);
        assert_eq!(config.toggle_auto_connect(2), None);
    }

    #[test]
    fn delete_bookmark_removes_only_a_bookmark_that_is_there() -> anyhow::Result<()> {
        let mut config = Config {
            bookmarks: vec![bookmark("a", "one"), bookmark("b", "two")],
            auto_connect: Some("b".into()),
            ..Config::default()
        };
        assert_eq!(config.delete_bookmark(2), None);
        assert_eq!(
            &*config
                .delete_bookmark(0)
                .context("no bookmark at this index")?
                .name(),
            "a"
        );
        assert_eq!(config.bookmarks, [bookmark("b", "two")]);
        assert_eq!(config.auto_connect.as_deref(), Some("b"));
        config.delete_bookmark(0);
        assert_eq!(config.auto_connect, None);
        Ok(())
    }

    #[test]
    fn auto_connect_takes_the_bookmark_that_it_names() -> anyhow::Result<()> {
        let encoding = hotline_proto::text_encoding::DEFAULT;
        let mut config = Config {
            bookmarks: vec![
                bookmark("a", "one"),
                bookmark("b", "two:6000"),
                bookmark("b", "three"),
            ],
            ..Config::default()
        };
        assert!(config.auto_connect(encoding).is_none());
        config.auto_connect = Some("c".into());
        assert!(config.auto_connect(encoding).is_none());
        config.auto_connect = Some("b".into());
        let target = config
            .auto_connect(encoding)
            .context("no bookmark connects at start")?;
        assert_eq!(
            (target.address(), target.login, target.password),
            ("two:6000".into(), "alice".into(), "secret".into())
        );
        Ok(())
    }

    #[test]
    fn auto_connect_gives_nothing_for_a_bad_address() {
        let config = Config {
            bookmarks: vec![bookmark("a", "one:x"), bookmark("b", "two")],
            auto_connect: Some("a".into()),
            ..Config::default()
        };
        assert!(
            config
                .auto_connect(hotline_proto::text_encoding::DEFAULT)
                .is_none()
        );
    }
}
