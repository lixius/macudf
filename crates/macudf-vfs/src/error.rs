use std::fmt;

use macudf_udf::UdfError;

pub type Result<T> = std::result::Result<T, VfsError>;

#[derive(Debug)]
pub enum VfsError {
    NotFound,
    AlreadyExists,
    NotADirectory,
    IsADirectory,
    DirectoryNotEmpty,
    InvalidInput(String),
    NameTooLong,
    PermissionDenied,
    ReadOnly,
    NoSpace,
    Busy,
    Io(std::io::Error),
    Udf(UdfError),
}

impl VfsError {
    /// Convert to standard POSIX errno value (positive integer).
    pub fn to_errno(&self) -> i32 {
        match self {
            Self::NotFound => 2,            // ENOENT
            Self::Io(_) => 5,               // EIO
            Self::PermissionDenied => 13,   // EACCES
            Self::Busy => 16,               // EBUSY
            Self::AlreadyExists => 17,      // EEXIST
            Self::NotADirectory => 20,      // ENOTDIR
            Self::IsADirectory => 21,       // EISDIR
            Self::InvalidInput(_) => 22,    // EINVAL
            Self::NoSpace => 28,            // ENOSPC
            Self::ReadOnly => 30,           // EROFS
            Self::NameTooLong => 63,        // ENAMETOOLONG (macOS)
            Self::DirectoryNotEmpty => 66,  // ENOTEMPTY (macOS)
            Self::Udf(e) => match e {
                UdfError::NotFound(_) => 2,
                UdfError::AlreadyExists(_) => 17,
                UdfError::NotADirectory(_) => 20,
                UdfError::IsADirectory(_) => 21,
                UdfError::NoSpace { .. } => 28,
                UdfError::NameTooLong(_) => 63,
                UdfError::DirectoryNotEmpty(_) => 66,
                UdfError::ReadOnly(_) => 30,
                UdfError::InvalidPath(_) => 22,
                _ => 5,
            },
        }
    }
}

impl fmt::Display for VfsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotFound => write!(f, "No such file or directory"),
            Self::AlreadyExists => write!(f, "File exists"),
            Self::NotADirectory => write!(f, "Not a directory"),
            Self::IsADirectory => write!(f, "Is a directory"),
            Self::DirectoryNotEmpty => write!(f, "Directory not empty"),
            Self::InvalidInput(m) => write!(f, "Invalid input: {m}"),
            Self::NameTooLong => write!(f, "File name too long for UDF 2.01 (max 255 CS0 bytes)"),
            Self::PermissionDenied => write!(f, "Permission denied"),
            Self::ReadOnly => write!(f, "Read-only file system"),
            Self::NoSpace => write!(f, "No space left on device"),
            Self::Busy => write!(f, "Optical drive is busy burning; retry shortly"),
            Self::Io(e) => write!(f, "I/O error: {e}"),
            Self::Udf(e) => write!(f, "UDF error: {e}"),
        }
    }
}

impl std::error::Error for VfsError {}

impl From<std::io::Error> for VfsError {
    fn from(e: std::io::Error) -> Self {
        Self::Io(e)
    }
}

impl From<UdfError> for VfsError {
    fn from(e: UdfError) -> Self {
        Self::Udf(e)
    }
}
