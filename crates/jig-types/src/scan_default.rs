//! The default of `[scan]` of a project (jig 309).

/// What applies to a project that writes no `[scan]` rules.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScanDefault {
    /// `.env` and key files are stopped by name, as before `[scan]`.
    Today,
    /// Nothing is stopped: how new projects are born.
    None,
}

impl ScanDefault {
    /// The word written in the file and said by the server.
    pub fn as_str(self) -> &'static str {
        match self {
            ScanDefault::Today => "today",
            ScanDefault::None => "none",
        }
    }
}
