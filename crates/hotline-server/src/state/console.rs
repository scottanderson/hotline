/// A console command's live change to one connected session. The account
/// is not changed.
#[derive(Debug, Clone, Default)]
pub(crate) struct ConsoleUpdate {
    /// The valid fields of an `/access` command.
    pub access_fields: Option<Box<str>>,
    pub icon: Option<u16>,
    pub name: Option<Box<str>>,
}
