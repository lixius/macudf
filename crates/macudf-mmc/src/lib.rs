pub mod cdb;
pub mod device;
pub mod error;
pub mod macos;
pub mod mock;
pub mod power;
pub mod types;

pub use device::{
    BurnProgress, MAX_TRANSFER_SECTORS, MmcDrive, OpticalDevice, ScsiResponse, ScsiTransport,
};
pub use error::{MmcError, Result, SenseData};
pub use mock::{MockMediaKind, MockOpticalDevice};
pub use types::*;

#[cfg(target_os = "macos")]
pub use macos::{
    MacOpticalTransport, OpticalMountBlocker, list_drives, list_drives_detailed, preclaim_arm,
    preclaim_pending, preclaim_set_enabled,
};
