/// The login that a file operation runs for.
#[derive(Debug, Clone, Copy)]
pub struct FileRequester<'a> {
    /// The requesting session's account login.
    pub login: &'a str,
}
