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
            Self::Io(e) => write!(f, "读写错误: {e}"),
            Self::FuseUnavailable(msg) => write!(f, "macFUSE 5 不可用: {msg}"),
            Self::MountFailed(msg) => write!(f, "挂载失败: {msg}"),
            Self::UnmountFailed(msg) => write!(f, "卸载失败: {msg}"),
        }
    }
}

impl std::error::Error for MountError {}

impl From<std::io::Error> for MountError {
    fn from(e: std::io::Error) -> Self {
        Self::Io(e)
    }
}
