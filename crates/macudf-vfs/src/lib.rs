pub mod error;
pub mod junk;
pub mod overlay;

pub use error::{Result, VfsError};
pub use junk::is_macos_junk_name;
pub use overlay::{
    CompletedSync, OverlayFs, PendingSummary, PreparedSync, ROOT_INO, SyncReport, VAttr,
    VFileType, VStatFs,
};
