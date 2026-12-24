use std::fmt;

pub type Result<T> = std::result::Result<T, MountError>;

#[derive(Debug)]
pub enum MountError {
    Io(std::io::Error),
    FuseUnavailable(String),
    MountFailed(String),
    UnmountFailed(String),
}

impl fmt::Display for MountError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(e) => write!(f, "I/O error: {e}"),
            Self::FuseUnavailable(msg) => write!(f, "macFUSE 5 unavailable: {msg}"),
            Self::MountFailed(msg) => write!(f, "Mount failed: {msg}"),
            Self::UnmountFailed(msg) => write!(f, "Unmount failed: {msg}"),
        }
    }
}

impl std::error::Error for MountError {}

impl From<std::io::Error> for MountError {
    fn from(e: std::io::Error) -> Self {
        Self::Io(e)
    }
}
