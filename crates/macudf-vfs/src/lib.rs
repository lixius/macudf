pub mod error;
pub mod junk;
pub mod overlay;

pub use error::{Result, VfsError};
pub use junk::is_macos_junk_name;
pub use overlay::{
    CompletedSync, CompletedVatRepair, OverlayFs, PendingSummary, PreparedSync, PreparedVatRepair,
    ROOT_INO, StagingExportReport, SyncReport, VAttr, VFileType, VStatFs, execute_staging_export,
};
