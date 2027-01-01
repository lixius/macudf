use std::ffi::{CStr, CString};
use std::os::raw::{c_char, c_int, c_void};
use std::os::unix::fs::MetadataExt;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use macudf_mmc::OpticalDevice;
use macudf_vfs::{OverlayFs, VAttr, VStatFs};

use crate::error::{MountError, Result};

#[repr(C)]
struct MacUdfStat {
    ino: u64,
    size: u64,
    mode: u32,
    nlink: u32,
    atime_sec: i64,
    mtime_sec: i64,
    ctime_sec: i64,
}

#[repr(C)]
struct MacUdfStatFs {
    block_size: u64,
    total_blocks: u64,
    free_blocks: u64,
    avail_blocks: u64,
    total_files: u64,
    free_files: u64,
}

type MacUdfDirEmitFn =
    unsafe extern "C" fn(emit_ctx: *mut c_void, name: *const c_char, st: *const MacUdfStat) -> c_int;

#[repr(C)]
struct MacUdfFuseCallbacks {
    ctx: *mut c_void,
    getattr: unsafe extern "C" fn(*mut c_void, *const c_char, *mut MacUdfStat) -> c_int,
    readdir: unsafe extern "C" fn(*mut c_void, *const c_char, MacUdfDirEmitFn, *mut c_void) -> c_int,
    read: unsafe extern "C" fn(*mut c_void, *const c_char, *mut u8, usize, i64) -> c_int,
    write: unsafe extern "C" fn(*mut c_void, *const c_char, *const u8, usize, i64) -> c_int,
    create: unsafe extern "C" fn(*mut c_void, *const c_char, u32) -> c_int,
    mkdir: unsafe extern "C" fn(*mut c_void, *const c_char, u32) -> c_int,
    unlink: unsafe extern "C" fn(*mut c_void, *const c_char) -> c_int,
    rmdir: unsafe extern "C" fn(*mut c_void, *const c_char) -> c_int,
    rename: unsafe extern "C" fn(*mut c_void, *const c_char, *const c_char) -> c_int,
    truncate: unsafe extern "C" fn(*mut c_void, *const c_char, i64) -> c_int,
    utimens: unsafe extern "C" fn(*mut c_void, *const c_char, i64) -> c_int,
    statfs: unsafe extern "C" fn(*mut c_void, *mut MacUdfStatFs) -> c_int,
    open_write: unsafe extern "C" fn(*mut c_void, *const c_char) -> c_int,
    release_write: unsafe extern "C" fn(*mut c_void),
}

#[repr(C)]
struct MacFuse3Session {
    _private: [u8; 0],
}

unsafe extern "C" {
    fn macudf_fuse3_is_available() -> i32;
    fn macudf_fuse3_mount(
        mountpoint: *const c_char,
        volname: *const c_char,
        use_fskit_backend: i32,
        use_local_mode: i32,
        callbacks: *const MacUdfFuseCallbacks,
        err_msg: *mut c_char,
        err_msg_len: usize,
    ) -> *mut MacFuse3Session;
    fn macudf_fuse3_run_loop(session: *mut MacFuse3Session) -> i32;
    fn macudf_fuse3_stop(session: *mut MacFuse3Session);
    fn macudf_fuse3_destroy(session: *mut MacFuse3Session);
}

const MACFUSE_CLI_PATH: &str =
    "/Library/Filesystems/macfuse.fs/Contents/Resources/macfuse.app/Contents/MacOS/macfuse";
const MACFUSE_INFO_PLIST: &str = "/Library/Filesystems/macfuse.fs/Contents/Info.plist";
const MACFUSE_LOCAL_APPEX: &str = "/Library/Filesystems/macfuse.fs/Contents/Resources/macfuse.app/Contents/Extensions/io.macfuse.app.fsmodule.macfuse-local.appex";

/// Extract `CFBundleShortVersionString` from a standard XML `Info.plist`.
pub(crate) fn parse_plist_short_version(plist_xml: &str) -> Option<String> {
    let key_idx = plist_xml.find("<key>CFBundleShortVersionString</key>")?;
    let after_key = &plist_xml[key_idx + "<key>CFBundleShortVersionString</key>".len()..];
    let open = after_key.find("<string>")?;
    let after_open = &after_key[open + "<string>".len()..];
    let close = after_open.find("</string>")?;
    let ver = after_open[..close].trim();
    if ver.is_empty() {
        None
    } else {
        Some(ver.to_string())
    }
}

pub(crate) fn version_at_least(ver: &str, min_major: u32, min_minor: u32, min_patch: u32) -> bool {
    let mut parts = ver.split('.').map(|p| {
        p.chars()
            .take_while(|c| c.is_ascii_digit())
            .collect::<String>()
            .parse::<u32>()
            .unwrap_or(0)
    });
    let maj = parts.next().unwrap_or(0);
    let min = parts.next().unwrap_or(0);
    let pat = parts.next().unwrap_or(0);
    (maj, min, pat) >= (min_major, min_minor, min_patch)
}

/// Returns `true` when macFUSE 5.5.0+ and its `macfuse-local` FSKit module are installed.
/// macFUSE 5.5.0 fixed Disk Arbitration integration for `-o backend=fskit,local`, making mounted
/// volumes appear natively in Finder's "Locations" sidebar with a working eject button.
pub fn supports_local_fskit() -> bool {
    if !Path::new(MACFUSE_LOCAL_APPEX).exists() {
        return false;
    }
    let Ok(xml) = std::fs::read_to_string(MACFUSE_INFO_PLIST) else {
        return false;
    };
    parse_plist_short_version(&xml).is_some_and(|v| version_at_least(&v, 5, 5, 0))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MacFuse5State {
    /// macFUSE 5 (libfuse3) is not installed on this Mac.
    NotInstalled,
    /// macFUSE 5 is installed, but its FSKit extension has not been registered yet.
    NeedsRegistration,
    /// macFUSE 5 FSKit extension is registered, but currently disabled in System Settings.
    Disabled,
    /// macFUSE 5 FSKit extension is registered and ready to mount.
    Ready,
}

impl MacFuse5State {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::NotInstalled => "not_installed",
            Self::NeedsRegistration => "needs_registration",
            Self::Disabled => "disabled",
            Self::Ready => "ready",
        }
    }
}

pub fn is_available() -> bool {
    unsafe { macudf_fuse3_is_available() != 0 }
}

static MF_STATE_CACHE: OnceLock<Mutex<Option<(Instant, MacFuse5State)>>> = OnceLock::new();

pub fn invalidate_state_cache() {
    if let Some(m) = MF_STATE_CACHE.get() {
        if let Ok(mut g) = m.lock() {
            *g = None;
        }
    }
}

/// Inspect macFUSE 5 installation and FSKit extension registration state via `pluginkit -m`
/// (cached for 10s so frequent UI status polling does not spawn subprocesses).
pub fn macfuse5_state() -> MacFuse5State {
    let cache = MF_STATE_CACHE.get_or_init(|| Mutex::new(None));
    if let Ok(g) = cache.lock() {
        if let Some((ts, st)) = *g {
            if ts.elapsed() < Duration::from_secs(10) {
                return st;
            }
        }
    }
    let computed = probe_macfuse5_state_uncached();
    if let Ok(mut g) = cache.lock() {
        *g = Some((Instant::now(), computed));
    }
    computed
}

fn probe_macfuse5_state_uncached() -> MacFuse5State {
    if !is_available() {
        return MacFuse5State::NotInstalled;
    }
    let Ok(out) = Command::new("/usr/bin/pluginkit").args(["-m"]).output() else {
        return MacFuse5State::NeedsRegistration;
    };
    let text = String::from_utf8_lossy(&out.stdout);
    let mut found_any = false;
    let mut any_enabled = false;
    for line in text.lines() {
        let lower = line.to_lowercase();
        if lower.contains("io.macfuse") || lower.contains("macfuse") || lower.contains("osxfuse") {
            found_any = true;
            if !line.trim_start().starts_with('-') {
                any_enabled = true;
            }
        }
    }
    if !found_any {
        MacFuse5State::NeedsRegistration
    } else if any_enabled {
        MacFuse5State::Ready
    } else {
        MacFuse5State::Disabled
    }
}

/// Checks via `pluginkit -m` whether the macFUSE 5 FSKit File System Extension is registered.
/// Prevents `Auto` mode from hanging on macFUSE's modal "Register File System Extension" popup.
pub fn is_fskit_registered() -> bool {
    macfuse5_state() == MacFuse5State::Ready
}

/// Invoke macFUSE 5.2's official `macfuse install --force` helper to register its FSKit modules.
pub fn register_fskit_extension() -> Result<String> {
    if !Path::new(MACFUSE_CLI_PATH).exists() {
        return Err(MountError::FuseUnavailable(
            "未找到 macFUSE 5.2 注册工具（/Library/Filesystems/macfuse.fs）".into(),
        ));
    }
    let out = Command::new(MACFUSE_CLI_PATH)
        .args(["install", "--force"])
        .output()?;
    let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
    let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
    let combined = match (stdout.is_empty(), stderr.is_empty()) {
        (true, true) => String::new(),
        (false, true) => stdout,
        (true, false) => stderr,
        (false, false) => format!("{stdout}\n{stderr}"),
    };
    if !out.status.success() {
        invalidate_state_cache();
        return Err(MountError::MountFailed(if combined.is_empty() {
            format!("macfuse install exited with {}", out.status)
        } else {
            combined
        }));
    }
    invalidate_state_cache();
    Ok(combined)
}

/// FUSE callback context. The overlay lives in a detachable slot so that, when a wedged FUSE loop
/// forces us to leak this (tiny) context to avoid a UAF, we can still drop our reference to the
/// `OverlayFs` — which owns the exclusive SCSI handle and the tray lock. Leaking the whole overlay
/// would keep the drive exclusively held and the tray locked until the daemon exits.
struct FuseContext<D: OpticalDevice + Send + 'static> {
    slot: Mutex<Option<Arc<Mutex<OverlayFs<D>>>>>,
}

impl<D: OpticalDevice + Send + 'static> FuseContext<D> {
    fn new(fs: Arc<Mutex<OverlayFs<D>>>) -> Self {
        Self {
            slot: Mutex::new(Some(fs)),
        }
    }

    /// Clone the overlay handle for one callback; `None` once detached (callbacks then return EIO).
    fn fs(&self) -> Option<Arc<Mutex<OverlayFs<D>>>> {
        match self.slot.lock() {
            Ok(g) => g.clone(),
            Err(p) => p.into_inner().clone(),
        }
    }

    /// Drop our reference to the overlay so the device (exclusive access + tray lock) can be released
    /// even if this context itself must stay alive for a stuck FUSE loop thread.
    fn detach(&self) {
        let taken = match self.slot.lock() {
            Ok(mut g) => g.take(),
            Err(p) => p.into_inner().take(),
        };
        drop(taken);
    }
}

fn fill_stat(a: &VAttr, out: &mut MacUdfStat) {
    out.ino = a.ino;
    out.size = a.size;
    out.mode = a.mode;
    out.nlink = a.nlink;
    out.atime_sec = a.atime_sec;
    out.mtime_sec = a.mtime_sec;
    out.ctime_sec = a.ctime_sec;
}

fn fill_statfs(s: &VStatFs, out: &mut MacUdfStatFs) {
    out.block_size = s.block_size;
    out.total_blocks = s.total_blocks;
    out.free_blocks = s.free_blocks;
    out.avail_blocks = s.avail_blocks;
    out.total_files = s.total_files;
    out.free_files = s.free_files;
}

unsafe fn path_str<'a>(p: *const c_char) -> Option<&'a str> {
    if p.is_null() {
        return None;
    }
    unsafe { CStr::from_ptr(p) }.to_str().ok()
}

unsafe extern "C" fn cb_getattr<D: OpticalDevice + Send + 'static>(
    ctx: *mut c_void,
    path: *const c_char,
    out_st: *mut MacUdfStat,
) -> c_int {
    catch_unwind(AssertUnwindSafe(|| {
        let Some(p) = (unsafe { path_str(path) }) else {
            return -22;
        };
        let c = unsafe { &*(ctx as *const FuseContext<D>) };
        let Some(fs_arc) = c.fs() else {
            return -5;
        };
        let Ok(guard) = fs_arc.lock() else {
            return -5;
        };
        match guard.lookup_path(p) {
            Ok(attr) => {
                fill_stat(&attr, unsafe { &mut *out_st });
                0
            }
            Err(e) => -e.to_errno(),
        }
    }))
    .unwrap_or(-5)
}

unsafe extern "C" fn cb_readdir<D: OpticalDevice + Send + 'static>(
    ctx: *mut c_void,
    path: *const c_char,
    emit: MacUdfDirEmitFn,
    emit_ctx: *mut c_void,
) -> c_int {
    catch_unwind(AssertUnwindSafe(|| {
        let Some(p) = (unsafe { path_str(path) }) else {
            return -22;
        };
        let c = unsafe { &*(ctx as *const FuseContext<D>) };
        let entries = {
            let Some(fs_arc) = c.fs() else {
                return -5;
            };
            let Ok(guard) = fs_arc.lock() else {
                return -5;
            };
            let ino = match guard.resolve_path_ino(p) {
                Ok(i) => i,
                Err(e) => return -e.to_errno(),
            };
            match guard.readdir(ino) {
                Ok(list) => list,
                Err(e) => return -e.to_errno(),
            }
        };
        for (_ino, name, attr) in entries {
            let Ok(cname) = CString::new(name) else {
                continue;
            };
            let mut st = MacUdfStat {
                ino: 0,
                size: 0,
                mode: 0,
                nlink: 0,
                atime_sec: 0,
                mtime_sec: 0,
                ctime_sec: 0,
            };
            fill_stat(&attr, &mut st);
            let rc = unsafe { emit(emit_ctx, cname.as_ptr(), &st) };
            if rc != 0 {
                break;
            }
        }
        0
    }))
    .unwrap_or(-5)
}

unsafe extern "C" fn cb_read<D: OpticalDevice + Send + 'static>(
    ctx: *mut c_void,
    path: *const c_char,
    buf: *mut u8,
    size: usize,
    offset: i64,
) -> c_int {
    catch_unwind(AssertUnwindSafe(|| {
        let Some(p) = (unsafe { path_str(path) }) else {
            return -22;
        };
        if offset < 0 {
            return -22;
        }
        let c = unsafe { &*(ctx as *const FuseContext<D>) };
        let Some(fs_arc) = c.fs() else {
            return -5;
        };
        let Ok(mut guard) = fs_arc.lock() else {
            return -5;
        };
        let ino = match guard.resolve_path_ino(p) {
            Ok(i) => i,
            Err(e) => return -e.to_errno(),
        };
        match guard.read(ino, offset as u64, size) {
            Ok(bytes) => {
                let n = bytes.len().min(size);
                if n > 0 {
                    unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), buf, n) };
                }
                n as c_int
            }
            Err(e) => -e.to_errno(),
        }
    }))
    .unwrap_or(-5)
}

unsafe extern "C" fn cb_write<D: OpticalDevice + Send + 'static>(
    ctx: *mut c_void,
    path: *const c_char,
    buf: *const u8,
    size: usize,
    offset: i64,
) -> c_int {
    catch_unwind(AssertUnwindSafe(|| {
        let Some(p) = (unsafe { path_str(path) }) else {
            return -22;
        };
        if offset < 0 {
            return -22;
        }
        let data = if size == 0 {
            &[]
        } else {
            unsafe { std::slice::from_raw_parts(buf, size) }
        };
        let c = unsafe { &*(ctx as *const FuseContext<D>) };
        let Some(fs_arc) = c.fs() else {
            return -5;
        };
        let Ok(mut guard) = fs_arc.lock() else {
            return -5;
        };
        let ino = match guard.resolve_path_ino(p) {
            Ok(i) => i,
            Err(e) => return -e.to_errno(),
        };
        match guard.write(ino, offset as u64, data) {
            Ok(n) => n as c_int,
            Err(e) => -e.to_errno(),
        }
    }))
    .unwrap_or(-5)
}

unsafe extern "C" fn cb_create<D: OpticalDevice + Send + 'static>(
    ctx: *mut c_void,
    path: *const c_char,
    _mode: u32,
) -> c_int {
    catch_unwind(AssertUnwindSafe(|| {
        let Some(p) = (unsafe { path_str(path) }) else {
            return -22;
        };
        let c = unsafe { &*(ctx as *const FuseContext<D>) };
        let Some(fs_arc) = c.fs() else {
            return -5;
        };
        let Ok(mut guard) = fs_arc.lock() else {
            return -5;
        };
        let (parent, name) = match guard.resolve_parent_and_name(p) {
            Ok(v) => v,
            Err(e) => return -e.to_errno(),
        };
        match guard.create(parent, &name) {
            Ok(_) => 0,
            Err(e) => -e.to_errno(),
        }
    }))
    .unwrap_or(-5)
}

unsafe extern "C" fn cb_mkdir<D: OpticalDevice + Send + 'static>(
    ctx: *mut c_void,
    path: *const c_char,
    _mode: u32,
) -> c_int {
    catch_unwind(AssertUnwindSafe(|| {
        let Some(p) = (unsafe { path_str(path) }) else {
            return -22;
        };
        let c = unsafe { &*(ctx as *const FuseContext<D>) };
        let Some(fs_arc) = c.fs() else {
            return -5;
        };
        let Ok(mut guard) = fs_arc.lock() else {
            return -5;
        };
        let (parent, name) = match guard.resolve_parent_and_name(p) {
            Ok(v) => v,
            Err(e) => return -e.to_errno(),
        };
        match guard.mkdir(parent, &name) {
            Ok(_) => 0,
            Err(e) => -e.to_errno(),
        }
    }))
    .unwrap_or(-5)
}

unsafe extern "C" fn cb_unlink<D: OpticalDevice + Send + 'static>(
    ctx: *mut c_void,
    path: *const c_char,
) -> c_int {
    catch_unwind(AssertUnwindSafe(|| {
        let Some(p) = (unsafe { path_str(path) }) else {
            return -22;
        };
        let c = unsafe { &*(ctx as *const FuseContext<D>) };
        let Some(fs_arc) = c.fs() else {
            return -5;
        };
        let Ok(mut guard) = fs_arc.lock() else {
            return -5;
        };
        let (parent, name) = match guard.resolve_parent_and_name(p) {
            Ok(v) => v,
            Err(e) => return -e.to_errno(),
        };
        match guard.unlink(parent, &name) {
            Ok(()) => 0,
            Err(e) => -e.to_errno(),
        }
    }))
    .unwrap_or(-5)
}

unsafe extern "C" fn cb_rmdir<D: OpticalDevice + Send + 'static>(
    ctx: *mut c_void,
    path: *const c_char,
) -> c_int {
    catch_unwind(AssertUnwindSafe(|| {
        let Some(p) = (unsafe { path_str(path) }) else {
            return -22;
        };
        let c = unsafe { &*(ctx as *const FuseContext<D>) };
        let Some(fs_arc) = c.fs() else {
            return -5;
        };
        let Ok(mut guard) = fs_arc.lock() else {
            return -5;
        };
        let (parent, name) = match guard.resolve_parent_and_name(p) {
            Ok(v) => v,
            Err(e) => return -e.to_errno(),
        };
        match guard.rmdir(parent, &name) {
            Ok(()) => 0,
            Err(e) => -e.to_errno(),
        }
    }))
    .unwrap_or(-5)
}

unsafe extern "C" fn cb_rename<D: OpticalDevice + Send + 'static>(
    ctx: *mut c_void,
    from: *const c_char,
    to: *const c_char,
) -> c_int {
    catch_unwind(AssertUnwindSafe(|| {
        let (Some(src), Some(dst)) = (unsafe { path_str(from) }, unsafe { path_str(to) }) else {
            return -22;
        };
        let c = unsafe { &*(ctx as *const FuseContext<D>) };
        let Some(fs_arc) = c.fs() else {
            return -5;
        };
        let Ok(mut guard) = fs_arc.lock() else {
            return -5;
        };
        let (sp, sn) = match guard.resolve_parent_and_name(src) {
            Ok(v) => v,
            Err(e) => return -e.to_errno(),
        };
        let (dp, dn) = match guard.resolve_parent_and_name(dst) {
            Ok(v) => v,
            Err(e) => return -e.to_errno(),
        };
        match guard.rename(sp, &sn, dp, &dn) {
            Ok(()) => 0,
            Err(e) => -e.to_errno(),
        }
    }))
    .unwrap_or(-5)
}

unsafe extern "C" fn cb_truncate<D: OpticalDevice + Send + 'static>(
    ctx: *mut c_void,
    path: *const c_char,
    new_size: i64,
) -> c_int {
    catch_unwind(AssertUnwindSafe(|| {
        let Some(p) = (unsafe { path_str(path) }) else {
            return -22;
        };
        if new_size < 0 {
            return -22;
        }
        let c = unsafe { &*(ctx as *const FuseContext<D>) };
        let Some(fs_arc) = c.fs() else {
            return -5;
        };
        let Ok(mut guard) = fs_arc.lock() else {
            return -5;
        };
        let ino = match guard.resolve_path_ino(p) {
            Ok(i) => i,
            Err(e) => return -e.to_errno(),
        };
        match guard.truncate(ino, new_size as u64) {
            Ok(_) => 0,
            Err(e) => -e.to_errno(),
        }
    }))
    .unwrap_or(-5)
}

unsafe extern "C" fn cb_utimens<D: OpticalDevice + Send + 'static>(
    ctx: *mut c_void,
    path: *const c_char,
    mtime_sec: i64,
) -> c_int {
    catch_unwind(AssertUnwindSafe(|| {
        let Some(p) = (unsafe { path_str(path) }) else {
            return -22;
        };
        let c = unsafe { &*(ctx as *const FuseContext<D>) };
        let Some(fs_arc) = c.fs() else {
            return -5;
        };
        let Ok(mut guard) = fs_arc.lock() else {
            return -5;
        };
        let ino = match guard.resolve_path_ino(p) {
            Ok(i) => i,
            Err(e) => return -e.to_errno(),
        };
        match guard.setattr(ino, None, Some(mtime_sec)) {
            Ok(_) => 0,
            Err(e) => -e.to_errno(),
        }
    }))
    .unwrap_or(-5)
}

unsafe extern "C" fn cb_statfs<D: OpticalDevice + Send + 'static>(
    ctx: *mut c_void,
    out_sf: *mut MacUdfStatFs,
) -> c_int {
    catch_unwind(AssertUnwindSafe(|| {
        let c = unsafe { &*(ctx as *const FuseContext<D>) };
        let Some(fs_arc) = c.fs() else {
            return -5;
        };
        let Ok(guard) = fs_arc.lock() else {
            return -5;
        };
        let sf = guard.statfs();
        fill_statfs(&sf, unsafe { &mut *out_sf });
        0
    }))
    .unwrap_or(-5)
}

unsafe extern "C" fn cb_open_write<D: OpticalDevice + Send + 'static>(
    ctx: *mut c_void,
    path: *const c_char,
) -> c_int {
    catch_unwind(AssertUnwindSafe(|| {
        let Some(p) = (unsafe { path_str(path) }) else {
            return 0;
        };
        if p.split('/').any(macudf_vfs::is_macos_junk_name) {
            return 0;
        }
        let c = unsafe { &*(ctx as *const FuseContext<D>) };
        let Some(fs_arc) = c.fs() else {
            return 0;
        };
        let Ok(mut guard) = fs_arc.lock() else {
            return 0;
        };
        guard.inc_open_write_handles();
        1
    }))
    .unwrap_or(0)
}

unsafe extern "C" fn cb_release_write<D: OpticalDevice + Send + 'static>(ctx: *mut c_void) {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        let c = unsafe { &*(ctx as *const FuseContext<D>) };
        if let Some(fs_arc) = c.fs() && let Ok(mut guard) = fs_arc.lock() {
            guard.dec_open_write_handles();
        }
    }));
}

struct SendSession(*mut MacFuse3Session);
unsafe impl Send for SendSession {}

pub struct Fuse3MountHandle<D: OpticalDevice + Send + 'static> {
    mountpoint: PathBuf,
    session_ptr: usize,
    loop_exited: Arc<AtomicBool>,
    loop_thread: Option<JoinHandle<()>>,
    _ctx_box: Option<Box<FuseContext<D>>>,
    local_mode: bool,
    unmounted: bool,
}

impl<D: OpticalDevice + Send + 'static> Fuse3MountHandle<D> {
    pub fn mount(
        fs: Arc<Mutex<OverlayFs<D>>>,
        mountpoint: &Path,
        volname: &str,
        use_fskit_backend: bool,
        use_local: bool,
    ) -> Result<Self> {
        if !is_available() {
            return Err(MountError::FuseUnavailable(
                "libfuse3.dylib not installed".into(),
            ));
        }

        let mp_c = CString::new(mountpoint.to_string_lossy().as_bytes())
            .map_err(|_| MountError::MountFailed("invalid mountpoint path".into()))?;
        let vol_c = CString::new(volname.replace(',', "_"))
            .map_err(|_| MountError::MountFailed("invalid volume name".into()))?;

        let mut ctx_box = Box::new(FuseContext::new(fs));
        let ctx_ptr = (&mut *ctx_box) as *mut FuseContext<D> as *mut c_void;

        let callbacks = MacUdfFuseCallbacks {
            ctx: ctx_ptr,
            getattr: cb_getattr::<D>,
            readdir: cb_readdir::<D>,
            read: cb_read::<D>,
            write: cb_write::<D>,
            create: cb_create::<D>,
            mkdir: cb_mkdir::<D>,
            unlink: cb_unlink::<D>,
            rmdir: cb_rmdir::<D>,
            rename: cb_rename::<D>,
            truncate: cb_truncate::<D>,
            utimens: cb_utimens::<D>,
            statfs: cb_statfs::<D>,
            open_write: cb_open_write::<D>,
            release_write: cb_release_write::<D>,
        };

        let mut err_buf = [0 as c_char; 512];
        let sess = unsafe {
            macudf_fuse3_mount(
                mp_c.as_ptr(),
                vol_c.as_ptr(),
                if use_fskit_backend { 1 } else { 0 },
                if use_local { 1 } else { 0 },
                &callbacks,
                err_buf.as_mut_ptr(),
                err_buf.len(),
            )
        };
        if sess.is_null() {
            let msg = unsafe { CStr::from_ptr(err_buf.as_ptr()) }
                .to_string_lossy()
                .into_owned();
            return Err(MountError::MountFailed(msg));
        }

        let parent_dev = mountpoint
            .parent()
            .and_then(|p| std::fs::metadata(p).ok())
            .map(|m| m.dev());

        let send_sess = SendSession(sess);
        let sess_addr = sess as usize;
        let loop_exited = Arc::new(AtomicBool::new(false));
        let loop_exited_bg = Arc::clone(&loop_exited);
        let loop_thread = thread::Builder::new()
            .name("macudf-fuse3-loop".into())
            .spawn(move || {
                let s = send_sess;
                unsafe {
                    macudf_fuse3_run_loop(s.0);
                }
                loop_exited_bg.store(true, Ordering::SeqCst);
            })?;

        // Wait until the FSKit mount actually attaches onto `mountpoint` (its st_dev differs from
        // its parent directory) so callers/Finder never accidentally write to the unmounted folder!
        // FSKit can take well over 6s to attach (first mount after boot / extension cold start).
        let wait_secs = if use_local { 12 } else { 20 };
        let deadline = Instant::now() + Duration::from_secs(wait_secs);
        let mut attached = false;
        while Instant::now() < deadline {
            if loop_exited.load(Ordering::SeqCst) {
                break;
            }
            if let (Some(pdev), Ok(m)) = (parent_dev, std::fs::metadata(mountpoint)) {
                if m.dev() != pdev {
                    attached = true;
                    break;
                }
            }
            thread::sleep(Duration::from_millis(30));
        }

        if !attached {
            crate::bounded_unmount(mountpoint);
            if !loop_exited.load(Ordering::SeqCst) {
                unsafe {
                    macudf_fuse3_stop(sess_addr as *mut MacFuse3Session);
                }
            }
            // Wait briefly for loop exit, but NEVER deadlock daemon if FSKit socket is stalled!
            let wait_until = Instant::now() + Duration::from_secs(2);
            while !loop_exited.load(Ordering::SeqCst) && Instant::now() < wait_until {
                thread::sleep(Duration::from_millis(50));
            }
            if loop_exited.load(Ordering::SeqCst) {
                let _ = loop_thread.join();
                unsafe {
                    macudf_fuse3_destroy(sess_addr as *mut MacFuse3Session);
                }
            } else {
                // Keep ctx & session alive on rare stuck-mount fallback so background thread never UAFs,
                // but release the overlay (exclusive SCSI access + tray lock) so the caller can fall
                // back to NFS / the user can still eject the disc.
                ctx_box.detach();
                std::mem::forget(ctx_box);
            }
            return Err(MountError::MountFailed(format!(
                "macFUSE 5 (FSKit) 未能在 20 秒内挂载到 {}",
                mountpoint.display()
            )));
        }

        Ok(Self {
            mountpoint: mountpoint.to_path_buf(),
            session_ptr: sess_addr,
            loop_exited,
            loop_thread: Some(loop_thread),
            _ctx_box: Some(ctx_box),
            local_mode: use_local,
            unmounted: false,
        })
    }

    pub fn is_local(&self) -> bool {
        self.local_mode
    }

    /// True if the FUSE event loop exited without our own `unmount()` being called — e.g. the user
    /// clicked ⏏ next to the local volume in Finder's sidebar.
    pub fn is_externally_unmounted(&self) -> bool {
        !self.unmounted && self.loop_exited.load(Ordering::SeqCst)
    }

    pub fn unmount(&mut self) -> Result<()> {
        if self.unmounted {
            return Ok(());
        }
        self.unmounted = true;

        // 1. Try direct kernel `/sbin/umount` first (bounded 2s; never calls stat() if it times out).
        let mut timed_out = false;
        let mut clean_unmount = self.loop_exited.load(Ordering::SeqCst);
        if !clean_unmount {
            let mp = self.mountpoint.as_os_str();
            match crate::run_cmd_with_timeout("/sbin/umount", &[mp], Duration::from_secs(2)) {
                crate::CmdOutcome::Success => clean_unmount = true,
                crate::CmdOutcome::TimedOut => timed_out = true,
                crate::CmdOutcome::Failed => {}
            }
        }

        // 2. Give fuse_loop a brief moment to exit cleanly; if still running, signal fuse_exit
        //    and escalate to force unmount (unless kernel vnode already timed out).
        let brief_wait = Instant::now() + Duration::from_millis(400);
        while !self.loop_exited.load(Ordering::SeqCst) && Instant::now() < brief_wait {
            thread::sleep(Duration::from_millis(25));
        }
        if !self.loop_exited.load(Ordering::SeqCst) && self.session_ptr != 0 {
            unsafe {
                macudf_fuse3_stop(self.session_ptr as *mut MacFuse3Session);
            }
        }
        if !clean_unmount && !timed_out {
            let mp = self.mountpoint.as_os_str();
            match crate::run_cmd_with_timeout(
                "/sbin/umount",
                &[std::ffi::OsStr::new("-f"), mp],
                Duration::from_secs(3),
            ) {
                crate::CmdOutcome::Success => clean_unmount = true,
                crate::CmdOutcome::TimedOut => timed_out = true,
                crate::CmdOutcome::Failed => {
                    if crate::run_cmd_with_timeout(
                        "/usr/sbin/diskutil",
                        &[
                            std::ffi::OsStr::new("unmount"),
                            std::ffi::OsStr::new("force"),
                            mp,
                        ],
                        Duration::from_secs(3),
                    ) == crate::CmdOutcome::Success
                    {
                        clean_unmount = true;
                    }
                }
            }
        }

        // 3. Join the loop thread BEFORE destroying/freeing the session so no thread can UAF `session`.
        let wait_until = Instant::now() + Duration::from_secs(2);
        while !self.loop_exited.load(Ordering::SeqCst) && Instant::now() < wait_until {
            thread::sleep(Duration::from_millis(40));
        }
        if self.loop_exited.load(Ordering::SeqCst) {
            if let Some(t) = self.loop_thread.take() {
                let _ = t.join();
            }
            if self.session_ptr != 0 {
                let ptr = self.session_ptr as *mut MacFuse3Session;
                self.session_ptr = 0;
                unsafe {
                    macudf_fuse3_destroy(ptr);
                }
            }
        } else if let Some(ctx) = self._ctx_box.take() {
            // Keep FuseContext alive if the FUSE loop thread did not exit in time so
            // subsequent callbacks on a wedged mount can never UAF `cb.ctx`!
            // Still detach the overlay so the drive is not held exclusively forever.
            ctx.detach();
            std::mem::forget(ctx);
        }

        // If `/sbin/umount` timed out (for instance because macFUSE's FSKit module crashed mid-reclaim
        // and `fskitd` auto-ejected the dead mount), verify via non-blocking `/sbin/mount` whether
        // the mountpoint is already detached once our FUSE loop has exited. Never touch a timed-out
        // vnode with `remove_dir()`, but allow the caller to finish ejecting the optical disc cleanly
        // instead of dropping exclusive SCSI access back into macOS's slow probe.
        if !clean_unmount && self.loop_exited.load(Ordering::SeqCst) {
            for attempt in 0..4 {
                if !crate::is_mountpoint_present(&self.mountpoint) {
                    clean_unmount = true;
                    break;
                }
                if attempt < 3 {
                    thread::sleep(Duration::from_millis(150));
                }
            }
        }

        // Only remove the empty mountpoint dir when unmount cleanly detached without timing out
        // (never stat/rmdir a timed-out vnode, which can put the daemon thread into `U` state).
        if clean_unmount {
            if !timed_out {
                let _ = std::fs::remove_dir(&self.mountpoint);
            } else {
                eprintln!(
                    "[macudf-mount] FSKit mountpoint {} detached after umount timeout (left directory untouched to avoid wedged vnode)",
                    self.mountpoint.display()
                );
            }
            Ok(())
        } else {
            Err(MountError::UnmountFailed(format!(
                "挂载点 {} 未能正常卸载（timed_out={timed_out}；可能有程序仍在占用或 macFUSE 扩展无响应）",
                self.mountpoint.display()
            )))
        }
    }
}

impl<D: OpticalDevice + Send + 'static> Drop for Fuse3MountHandle<D> {
    fn drop(&mut self) {
        let _ = self.unmount();
    }
}
