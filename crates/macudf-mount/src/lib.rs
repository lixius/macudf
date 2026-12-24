pub mod error;
pub mod fuse3;
pub mod nfs3;

use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use macudf_mmc::OpticalDevice;
use macudf_vfs::OverlayFs;

pub use error::{MountError, Result};
pub use fuse3::{
    MacFuse5State, invalidate_state_cache as invalidate_macfuse5_cache, macfuse5_state,
    register_fskit_extension,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MountBackendChoice {
    /// Prefer macFUSE 5 (`backend=fskit`), automatically fall back to built-in zero-dependency NFSv3.
    Auto,
    /// Force macFUSE 5 (`backend=fskit`).
    MacFuse5Fskit,
    /// Force built-in zero-dependency NFSv3 loopback server.
    BuiltinNfs3,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActiveBackend {
    MacFuse5Fskit,
    BuiltinNfs3 { port: u16 },
}

impl fmt::Display for ActiveBackend {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MacFuse5Fskit => write!(f, "macFUSE 5 (FSKit)"),
            Self::BuiltinNfs3 { port } => write!(f, "Built-in NFSv3 (127.0.0.1:{port})"),
        }
    }
}

enum InnerMount<D: OpticalDevice + Send + 'static> {
    Fuse3(fuse3::Fuse3MountHandle<D>),
    Nfs3(nfs3::Nfs3MountHandle),
}

/// Active mounted optical volume handle. Automatically unmounts cleanly on drop.
pub struct MountedVolume<D: OpticalDevice + Send + 'static> {
    fs: Arc<Mutex<OverlayFs<D>>>,
    mountpoint: PathBuf,
    backend: ActiveBackend,
    fallback_reason: Option<String>,
    inner: InnerMount<D>,
}

impl<D: OpticalDevice + Send + 'static> MountedVolume<D> {
    pub fn mount(
        fs: Arc<Mutex<OverlayFs<D>>>,
        mountpoint: &Path,
        volname: &str,
        choice: MountBackendChoice,
    ) -> Result<Self> {
        fs::create_dir_all(mountpoint)?;

        match choice {
            MountBackendChoice::MacFuse5Fskit => {
                let handle = fuse3::Fuse3MountHandle::mount(
                    Arc::clone(&fs),
                    mountpoint,
                    volname,
                    true,
                )?;
                Ok(Self {
                    fs,
                    mountpoint: mountpoint.to_path_buf(),
                    backend: ActiveBackend::MacFuse5Fskit,
                    fallback_reason: None,
                    inner: InnerMount::Fuse3(handle),
                })
            }
            MountBackendChoice::BuiltinNfs3 => {
                let handle = nfs3::Nfs3MountHandle::mount(Arc::clone(&fs), mountpoint)?;
                let port = handle.port();
                Ok(Self {
                    fs,
                    mountpoint: mountpoint.to_path_buf(),
                    backend: ActiveBackend::BuiltinNfs3 { port },
                    fallback_reason: None,
                    inner: InnerMount::Nfs3(handle),
                })
            }
            MountBackendChoice::Auto => {
                let reason = if !fuse3::is_available() {
                    Some("macFUSE 5 (libfuse3) is not installed".into())
                } else if !fuse3::is_fskit_registered() {
                    Some(
                        "macFUSE 5 FSKit extension is not registered yet (register & restart Mac, or keep using Built-in NFSv3)"
                            .into(),
                    )
                } else {
                    match fuse3::Fuse3MountHandle::mount(
                        Arc::clone(&fs),
                        mountpoint,
                        volname,
                        true,
                    ) {
                        Ok(handle) => {
                            return Ok(Self {
                                fs,
                                mountpoint: mountpoint.to_path_buf(),
                                backend: ActiveBackend::MacFuse5Fskit,
                                fallback_reason: None,
                                inner: InnerMount::Fuse3(handle),
                            });
                        }
                        Err(e) => Some(format!("{e}")),
                    }
                };

                let handle = nfs3::Nfs3MountHandle::mount(Arc::clone(&fs), mountpoint)?;
                let port = handle.port();
                Ok(Self {
                    fs,
                    mountpoint: mountpoint.to_path_buf(),
                    backend: ActiveBackend::BuiltinNfs3 { port },
                    fallback_reason: reason,
                    inner: InnerMount::Nfs3(handle),
                })
            }
        }
    }

    pub fn fs(&self) -> &Arc<Mutex<OverlayFs<D>>> {
        &self.fs
    }

    pub fn mountpoint(&self) -> &Path {
        &self.mountpoint
    }

    pub fn backend(&self) -> ActiveBackend {
        self.backend
    }

    pub fn fallback_reason(&self) -> Option<&str> {
        self.fallback_reason.as_deref()
    }

    pub fn is_macfuse5_installed() -> bool {
        fuse3::is_fskit_registered()
    }

    pub fn unmount(&mut self) -> Result<()> {
        match &mut self.inner {
            InnerMount::Fuse3(h) => h.unmount(),
            InnerMount::Nfs3(h) => h.unmount(),
        }
    }
}
