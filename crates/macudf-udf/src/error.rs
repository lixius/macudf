use std::fmt;

use macudf_mmc::MmcError;

pub type Result<T> = std::result::Result<T, UdfError>;

#[derive(Debug)]
pub enum UdfError {
    Mmc(MmcError),
    InvalidUdf(String),
    NotFound(String),
    AlreadyExists(String),
    NotADirectory(String),
    IsADirectory(String),
    DirectoryNotEmpty(String),
    InvalidPath(String),
    NameTooLong(String),
    NoSpace {
        needed_sectors: u32,
        free_sectors: u32,
    },
    ReadOnly(String),
    Unsupported(String),
}

impl fmt::Display for UdfError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Mmc(e) => write!(f, "MMC error: {e}"),
            Self::InvalidUdf(msg) => write!(f, "Invalid UDF structure: {msg}"),
            Self::NotFound(p) => write!(f, "Not found: {p}"),
            Self::AlreadyExists(p) => write!(f, "Already exists: {p}"),
            Self::NotADirectory(p) => write!(f, "Not a directory: {p}"),
            Self::IsADirectory(p) => write!(f, "Is a directory: {p}"),
            Self::DirectoryNotEmpty(p) => write!(f, "Directory not empty: {p}"),
            Self::InvalidPath(p) => write!(f, "Invalid path: {p}"),
            Self::NameTooLong(name) => write!(
                f,
                "File name exceeds UDF 255-byte CS0 limit: {name}"
            ),
            Self::NoSpace {
                needed_sectors,
                free_sectors,
            } => write!(
                f,
                "Insufficient optical disc space: commit requires {needed_sectors} sectors, only {free_sectors} free"
            ),
            Self::ReadOnly(msg) => write!(f, "Read-only volume: {msg}"),
            Self::Unsupported(msg) => write!(f, "Unsupported UDF feature: {msg}"),
        }
    }
}

impl std::error::Error for UdfError {}

impl From<MmcError> for UdfError {
    fn from(e: MmcError) -> Self {
        Self::Mmc(e)
    }
}
