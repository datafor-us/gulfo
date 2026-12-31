use std::fmt::Display;

/// Errors from reading or writing Gulfo files.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// The file breaks the format (SPEC §6): bad magic, CRC mismatch, a reference out of range...
    #[error("{0}")]
    Format(String),
    /// No grid source holds the grid a file references by fingerprint (SPEC §1.5).
    #[error("{0}")]
    GridNotFound(String),
    /// A collection member disagrees with the collection or its index (SPEC §8).
    #[error("{0}")]
    Collection(String),
    /// An invalid argument: a level, entry or position out of range, a wrong dtype...
    #[error("{0}")]
    Value(String),
    #[error("{0}")]
    Analysis(String),
    /// Work stopped at the deadline set with `pool::with_deadline` (a server's time limit).
    #[error("{0}")]
    Timeout(String),
    /// An error from a caller's function, such as a grid lookup, passed through unchanged.
    #[error(transparent)]
    External(Box<dyn std::error::Error + Send + Sync>),
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error(transparent)]
    Json(#[from] serde_json::Error),
}

impl Error {
    /// Whether a transport has yet to get what was asked of it (`remote::Transport`).
    pub(crate) fn pending(&self) -> bool {
        matches!(self, Error::Io(e) if e.kind() == std::io::ErrorKind::WouldBlock)
    }
}

pub type Result<T, E = Error> = std::result::Result<T, E>;

pub(crate) fn format_err(msg: impl Display) -> Error {
    Error::Format(msg.to_string())
}

pub(crate) fn value_err(msg: impl Display) -> Error {
    Error::Value(msg.to_string())
}

macro_rules! bail {
    ($($t:tt)*) => { return Err($crate::error::format_err(format!($($t)*))) };
}
pub(crate) use bail;
