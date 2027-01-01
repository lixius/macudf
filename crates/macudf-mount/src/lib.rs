pub mod error;
pub mod fuse3;
pub mod nfs3;

use std::ffi::OsStr;
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use macudf_mmc::OpticalDevice;
use macudf_vfs::OverlayFs;

pub use error::{MountError, Result};
pub use fuse3::{
    MacFuse5State, invalidate_state_cache as invalidate_macfuse5_cache, macfuse5_state,
    register_fskit_extension,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CmdOutcome {
    Success,
    Failed,
    TimedOut,
}

/// Run a short external command with a strict wall-clock timeout so a stalled `diskarbitrationd`
/// or busy Finder vnode can NEVER hang MacUDF's unmount/eject pipeline indefinitely.
pub(crate) fn run_cmd_with_timeout<S: AsRef<OsStr>>(
    program: &str,
    args: &[S],
    timeout: Duration,
) -> CmdOutcome {
    let mut child = match Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    {
        Ok(c) => c,
        Err(_) => return CmdOutcome::Failed,
    };

    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                return if status.success() {
                    CmdOutcome::Success
                } else {
                    CmdOutcome::Failed
                };
            }
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.try_wait();
                    return CmdOutcome::TimedOut;
                }
                thread::sleep(Duration::from_millis(30));
            }
            Err(_) => return CmdOutcome::Failed,
        }
    }
}

fn normalize_mount_path(path: &Path) -> String {
    let raw = path.to_string_lossy();
    let trimmed = raw.trim_end_matches('/');
    if trimmed.is_empty() && raw.starts_with('/') {
        "/".to_string()
    } else {
        trimmed.to_string()
    }
}

/// Pure helper that checks whether `mountpoint` appears in `/sbin/mount` output regardless of
/// filesystem type string (NFSv3, macFUSE, FSKit, lifs, userfs, etc.). Any mount entry at this
/// exact dedicated mountpoint means the mount is still active and must NOT be skipped!
pub(crate) fn mount_table_contains_mountpoint(mount_output: &str, mountpoint: &Path) -> bool {
    let mp_norm = normalize_mount_path(mountpoint);
    let needle = format!(" on {mp_norm} (");
    let canonical_needle = mountpoint
        .parent()
        .and_then(|p| fs::canonicalize(p).ok())
        .and_then(|cp| mountpoint.file_name().map(|f| cp.join(f)))
        .map(|p| format!(" on {} (", normalize_mount_path(&p)));
    for line in mount_output.lines() {
        let matched = line.contains(&needle)
            || canonical_needle
                .as_ref()
                .is_some_and(|cn| line.contains(cn.as_str()));
        if matched {
            return true;
        }
    }
    false
}

/// Inspect the kernel mount table via `/sbin/mount` (non-blocking; does not touch vnodes)
/// to verify whether `mountpoint` is still mounted before escalating to force unmount.
pub fn is_mountpoint_present(mountpoint: &Path) -> bool {
    let Ok(out) = Command::new("/sbin/mount").output() else {
        return true; // fail-open to existing unmount path if /sbin/mount cannot run
    };
    let text = String::from_utf8_lossy(&out.stdout);
    mount_table_contains_mountpoint(&text, mountpoint)
}

/// Bounded-time unmount helper that NEVER touches a timed-out vnode with `stat()`/`rmdir()`,
/// preventing daemon threads from entering uninterruptible kernel sleep (`U` state).
/// Returns `true` when the mount detached cleanly and the empty mountpoint directory was removed.
pub(crate) fn bounded_unmount(mountpoint: &Path) -> bool {
    let mp = mountpoint.as_os_str();
    match run_cmd_with_timeout("/sbin/umount", &[mp], Duration::from_secs(2)) {
        CmdOutcome::Success => {
            let _ = fs::remove_dir(mountpoint);
            return true;
        }
        CmdOutcome::TimedOut => return false,
        CmdOutcome::Failed => {}
    }

    // Verify the path is still mounted before escalating to force unmount!
    if !is_mountpoint_present(mountpoint) {
        let _ = fs::remove_dir(mountpoint);
        return true;
    }

    match run_cmd_with_timeout(
        "/sbin/umount",
        &[OsStr::new("-f"), mp],
        Duration::from_secs(3),
    ) {
        CmdOutcome::Success => {
            let _ = fs::remove_dir(mountpoint);
            return true;
        }
        CmdOutcome::TimedOut => return false,
        CmdOutcome::Failed => {}
    }

    match run_cmd_with_timeout(
        "/usr/sbin/diskutil",
        &[OsStr::new("unmount"), OsStr::new("force"), mp],
        Duration::from_secs(3),
    ) {
        CmdOutcome::Success => {
            let _ = fs::remove_dir(mountpoint);
            true
        }
        _ => false,
    }
}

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
    MacFuse5Fskit { local: bool },
    BuiltinNfs3 { port: u16 },
}

impl fmt::Display for ActiveBackend {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MacFuse5Fskit { local: true } => write!(f, "macFUSE 5 (FSKit 本地卷)"),
            Self::MacFuse5Fskit { local: false } => write!(f, "macFUSE 5 (FSKit)"),
            Self::BuiltinNfs3 { port } => write!(f, "Built-in NFSv3 (127.0.0.1:{port})"),
        }
    }
}

/// Try macFUSE 5 FSKit with `-o local` first on macFUSE 5.5+ so mounted discs appear natively in
/// Finder's "Locations" sidebar; automatically fall back to standard FSKit if `macFUSE (local)`
/// is disabled or unavailable.
fn mount_fskit_prefer_local<D: OpticalDevice + Send + 'static>(
    fs: Arc<Mutex<OverlayFs<D>>>,
    mountpoint: &Path,
    volname: &str,
) -> Result<(fuse3::Fuse3MountHandle<D>, bool)> {
    if fuse3::supports_local_fskit() {
        match fuse3::Fuse3MountHandle::mount(Arc::clone(&fs), mountpoint, volname, true, true) {
            Ok(h) => return Ok((h, true)),
            Err(local_err) => {
                eprintln!(
                    "[macudf-mount] FSKit local mount unavailable ({local_err}), retrying standard FSKit"
                );
                // Failed mount cleans up the empty mountpoint dir; recreate before retrying.
                fs::create_dir_all(mountpoint)?;
            }
        }
    }
    let h = fuse3::Fuse3MountHandle::mount(fs, mountpoint, volname, true, false)?;
    Ok((h, false))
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
                let (handle, local) = mount_fskit_prefer_local(Arc::clone(&fs), mountpoint, volname)?;
                Ok(Self {
                    fs,
                    mountpoint: mountpoint.to_path_buf(),
                    backend: ActiveBackend::MacFuse5Fskit { local },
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
                    Some("未安装 macFUSE 5".into())
                } else if !fuse3::is_fskit_registered() {
                    Some("macFUSE 5 的 FSKit 扩展尚未注册（在设置中注册并重启 Mac 后生效）".into())
                } else {
                    match mount_fskit_prefer_local(Arc::clone(&fs), mountpoint, volname) {
                        Ok((handle, local)) => {
                            return Ok(Self {
                                fs,
                                mountpoint: mountpoint.to_path_buf(),
                                backend: ActiveBackend::MacFuse5Fskit { local },
                                fallback_reason: None,
                                inner: InnerMount::Fuse3(handle),
                            });
                        }
                        Err(e) => Some(format!("{e}")),
                    }
                };

                // A failed/timed-out macFUSE attempt cleans up via `bounded_unmount`, which removes
                // the (empty) mountpoint directory. Recreate it, otherwise `mount_nfs` fails with
                // "realpath ...: No such file or directory".
                fs::create_dir_all(mountpoint)?;
                let handle = nfs3::Nfs3MountHandle::mount(Arc::clone(&fs), mountpoint).map_err(
                    |e| match &reason {
                        Some(r) => MountError::MountFailed(format!(
                            "{e}（此前 macFUSE 5 挂载也失败：{r}）"
                        )),
                        None => e,
                    },
                )?;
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

    /// True when the mount detached externally (e.g. user clicked ⏏ in Finder's sidebar).
    pub fn is_externally_unmounted(&self) -> bool {
        match &self.inner {
            InnerMount::Fuse3(h) => h.is_externally_unmounted(),
            InnerMount::Nfs3(_) => false,
        }
    }

    pub fn unmount(&mut self) -> Result<()> {
        match &mut self.inner {
            InnerMount::Fuse3(h) => h.unmount(),
            InnerMount::Nfs3(h) => h.unmount(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::mount_table_contains_mountpoint;
    use std::path::Path;

    #[test]
    fn mount_table_matches_any_fstype_and_rejects_prefix_collision() {
        let sample = "\
/dev/disk3s1s1 on / (apfs, sealed, local, read-only, journaled)\n\
127.0.0.1:/ on /Users/test/MacUDF/Discs/MY_DISC (nfs, nodev, nosuid)\n\
macfuse://uuid on /Users/test/MacUDF/Discs/FSKIT_DISC (lifs, local, synchronous)\n\
macudf://1 on /Users/test/MacUDF/Discs/CUSTOM_TYPE (userfs, nodev)\n\
127.0.0.1:/ on /Users/test/MacUDF/Discs/MY_DISC_2 (nfs, nodev)\n";

        assert!(mount_table_contains_mountpoint(
            sample,
            Path::new("/Users/test/MacUDF/Discs/MY_DISC")
        ));
        assert!(mount_table_contains_mountpoint(
            sample,
            Path::new("/Users/test/MacUDF/Discs/MY_DISC/")
        ));
        // Must still return true for unknown FSKit / lifs / userfs fstype names!
        assert!(mount_table_contains_mountpoint(
            sample,
            Path::new("/Users/test/MacUDF/Discs/FSKIT_DISC")
        ));
        assert!(mount_table_contains_mountpoint(
            sample,
            Path::new("/Users/test/MacUDF/Discs/CUSTOM_TYPE")
        ));
        // Must NOT false-match a prefix of another mountpoint
        assert!(!mount_table_contains_mountpoint(
            sample,
            Path::new("/Users/test/MacUDF/Discs/MY")
        ));
        assert!(!mount_table_contains_mountpoint(
            sample,
            Path::new("/Users/test/MacUDF/Discs/UNMOUNTED")
        ));
    }

    #[test]
    fn plist_version_parsing_for_local_fskit() {
        let xml = r#"<plist><dict><key>CFBundleShortVersionString</key><string>5.5.0</string></dict></plist>"#;
        assert_eq!(
            crate::fuse3::parse_plist_short_version(xml).as_deref(),
            Some("5.5.0")
        );
        assert!(crate::fuse3::version_at_least("5.5.0", 5, 5, 0));
        assert!(crate::fuse3::version_at_least("5.6.1", 5, 5, 0));
        assert!(crate::fuse3::version_at_least("6.0.0", 5, 5, 0));
        assert!(!crate::fuse3::version_at_least("5.4.9", 5, 5, 0));
        assert!(!crate::fuse3::version_at_least("5.2.0", 5, 5, 0));
    }
}
