use std::collections::{HashMap, VecDeque};
use std::env;
use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::os::unix::io::AsRawFd;
use std::os::unix::net::{UnixListener, UnixStream};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant};

use macudf_mmc::{
    BurnProgress, CDR_700M_SECTORS, DVDR_4G7_SECTORS, MockMediaKind, MockOpticalDevice,
    OpticalDevice, SECTOR_SIZE,
};
use macudf_mount::{
    MountBackendChoice, MountedVolume, invalidate_macfuse5_cache, macfuse5_state,
    register_fskit_extension,
};
use macudf_udf::UdfVolume;
use macudf_vfs::{OverlayFs, SyncReport, execute_staging_export};

#[cfg(target_os = "macos")]
use macudf_mmc::{MacOpticalTransport, MmcDrive, OpticalMountBlocker, list_drives};

const MAX_IPC_LINE_BYTES: usize = 64 * 1024;
const MAX_CONCURRENT_CLIENTS: usize = 32;

static DAEMON_SIGNAL_STOP: AtomicBool = AtomicBool::new(false);

extern "C" fn handle_daemon_signal(_sig: i32) {
    DAEMON_SIGNAL_STOP.store(true, Ordering::SeqCst);
}

fn install_daemon_signal_handlers() {
    unsafe extern "C" {
        fn signal(sig: i32, handler: extern "C" fn(i32)) -> usize;
    }
    DAEMON_SIGNAL_STOP.store(false, Ordering::SeqCst);
    unsafe {
        signal(1, handle_daemon_signal);  // SIGHUP
        signal(2, handle_daemon_signal);  // SIGINT
        signal(15, handle_daemon_signal); // SIGTERM
    }
}

#[cfg(unix)]
fn peer_matches_current_uid(stream: &UnixStream) -> bool {
    unsafe extern "C" {
        fn getpeereid(fd: i32, euid: *mut u32, egid: *mut u32) -> i32;
        fn getuid() -> u32;
    }
    let mut euid: u32 = u32::MAX;
    let mut egid: u32 = u32::MAX;
    let rc = unsafe { getpeereid(stream.as_raw_fd(), &mut euid, &mut egid) };
    if rc != 0 {
        return false;
    }
    euid == unsafe { getuid() }
}

#[cfg(not(unix))]
fn peer_matches_current_uid(_stream: &UnixStream) -> bool {
    true
}

/// Acquire an exclusive non-blocking POSIX `flock` so a second daemon instance can never
/// unlink a live daemon's socket or steal optical drive ownership.
fn acquire_daemon_lock(socket_path: &Path) -> Result<File, Box<dyn std::error::Error>> {
    unsafe extern "C" {
        fn flock(fd: i32, operation: i32) -> i32;
    }
    const LOCK_EX: i32 = 2;
    const LOCK_NB: i32 = 4;
    #[cfg(target_os = "macos")]
    const O_NOFOLLOW: i32 = 0x0100;

    let lock_path = socket_path.with_extension("lock");
    let mut opts = OpenOptions::new();
    opts.create(true).read(true).write(true).truncate(false);
    #[cfg(target_os = "macos")]
    opts.custom_flags(O_NOFOLLOW);
    let file = opts.open(&lock_path)?;
    let _ = fs::set_permissions(&lock_path, fs::Permissions::from_mode(0o600));
    let rc = unsafe { flock(file.as_raw_fd(), LOCK_EX | LOCK_NB) };
    if rc != 0 {
        return Err(format!(
            "Another macudf daemon is already running (lock held on {})",
            lock_path.display()
        )
        .into());
    }
    Ok(file)
}

fn default_staging_root() -> PathBuf {
    if let Ok(home) = env::var("HOME") {
        let dir = PathBuf::from(home)
            .join("Library")
            .join("Application Support")
            .join("MacUDF")
            .join("staging");
        if fs::create_dir_all(&dir).is_ok() {
            let _ = fs::set_permissions(&dir, fs::Permissions::from_mode(0o700));
            return dir;
        }
    }
    let fallback = env::temp_dir().join("macudf-staging");
    let _ = fs::create_dir_all(&fallback);
    fallback
}

/// Type-erased wrapper so the daemon can hold either a physical macOS optical drive or a mock image.
pub enum AnyDevice {
    #[cfg(target_os = "macos")]
    Physical(MmcDrive<MacOpticalTransport>),
    Mock(MockOpticalDevice),
}

impl OpticalDevice for AnyDevice {
    fn inquiry(&mut self) -> macudf_mmc::Result<macudf_mmc::InquiryData> {
        match self {
            #[cfg(target_os = "macos")]
            Self::Physical(d) => d.inquiry(),
            Self::Mock(d) => d.inquiry(),
        }
    }
    fn test_unit_ready(&mut self) -> macudf_mmc::Result<()> {
        match self {
            #[cfg(target_os = "macos")]
            Self::Physical(d) => d.test_unit_ready(),
            Self::Mock(d) => d.test_unit_ready(),
        }
    }
    fn get_configuration(&mut self) -> macudf_mmc::Result<macudf_mmc::DriveConfiguration> {
        match self {
            #[cfg(target_os = "macos")]
            Self::Physical(d) => d.get_configuration(),
            Self::Mock(d) => d.get_configuration(),
        }
    }
    fn read_disc_info(&mut self) -> macudf_mmc::Result<macudf_mmc::DiscInfo> {
        match self {
            #[cfg(target_os = "macos")]
            Self::Physical(d) => d.read_disc_info(),
            Self::Mock(d) => d.read_disc_info(),
        }
    }
    fn read_track_info(&mut self, track_number: u32) -> macudf_mmc::Result<macudf_mmc::TrackInfo> {
        match self {
            #[cfg(target_os = "macos")]
            Self::Physical(d) => d.read_track_info(track_number),
            Self::Mock(d) => d.read_track_info(track_number),
        }
    }
    fn read_capacity(&mut self) -> macudf_mmc::Result<(u32, u32)> {
        match self {
            #[cfg(target_os = "macos")]
            Self::Physical(d) => d.read_capacity(),
            Self::Mock(d) => d.read_capacity(),
        }
    }
    fn read_write_params(&mut self) -> macudf_mmc::Result<macudf_mmc::WriteParameters> {
        match self {
            #[cfg(target_os = "macos")]
            Self::Physical(d) => d.read_write_params(),
            Self::Mock(d) => d.read_write_params(),
        }
    }
    fn set_write_params_incremental(
        &mut self,
        media: macudf_mmc::MediaProfile,
    ) -> macudf_mmc::Result<()> {
        match self {
            #[cfg(target_os = "macos")]
            Self::Physical(d) => d.set_write_params_incremental(media),
            Self::Mock(d) => d.set_write_params_incremental(media),
        }
    }
    fn read_sectors(&mut self, lba: u32, count: u16, buf: &mut [u8]) -> macudf_mmc::Result<()> {
        if mount_cancelled() {
            return Err(macudf_mmc::MmcError::Unsupported("disc read cancelled by user".into()));
        }
        match self {
            #[cfg(target_os = "macos")]
            Self::Physical(d) => d.read_sectors(lba, count, buf),
            Self::Mock(d) => d.read_sectors(lba, count, buf),
        }
    }
    fn write_sectors(&mut self, lba: u32, data: &[u8]) -> macudf_mmc::Result<()> {
        match self {
            #[cfg(target_os = "macos")]
            Self::Physical(d) => d.write_sectors(lba, data),
            Self::Mock(d) => d.write_sectors(lba, data),
        }
    }
    fn synchronize_cache(&mut self) -> macudf_mmc::Result<()> {
        match self {
            #[cfg(target_os = "macos")]
            Self::Physical(d) => d.synchronize_cache(),
            Self::Mock(d) => d.synchronize_cache(),
        }
    }
    fn close_track_or_session(
        &mut self,
        func: macudf_mmc::CloseFunction,
        track_num: u16,
    ) -> macudf_mmc::Result<()> {
        match self {
            #[cfg(target_os = "macos")]
            Self::Physical(d) => d.close_track_or_session(func, track_num),
            Self::Mock(d) => d.close_track_or_session(func, track_num),
        }
    }
    fn prevent_medium_removal(&mut self, prevent: bool) -> macudf_mmc::Result<()> {
        match self {
            #[cfg(target_os = "macos")]
            Self::Physical(d) => d.prevent_medium_removal(prevent),
            Self::Mock(d) => d.prevent_medium_removal(prevent),
        }
    }
    fn eject(&mut self) -> macudf_mmc::Result<()> {
        match self {
            #[cfg(target_os = "macos")]
            Self::Physical(d) => d.eject(),
            Self::Mock(d) => d.eject(),
        }
    }
    fn set_progress(&mut self, progress: Option<Arc<BurnProgress>>) {
        match self {
            #[cfg(target_os = "macos")]
            Self::Physical(d) => d.set_progress(progress),
            Self::Mock(d) => d.set_progress(progress),
        }
    }
    fn progress(&self) -> Option<Arc<BurnProgress>> {
        match self {
            #[cfg(target_os = "macos")]
            Self::Physical(d) => d.progress(),
            Self::Mock(d) => d.progress(),
        }
    }
}

#[derive(Clone)]
struct CachedMountSnapshot {
    label: String,
    read_only: bool,
    is_vat: bool,
    num_sessions: u16,
    active_track: u16,
    session_state: &'static str,
    total_bytes: u64,
    used_bytes: u64,
    live_data_bytes: u64,
    overhead_bytes: u64,
    free_bytes: u64,
    staged_bytes: u64,
    dirty_count: usize,
    recovered_pending_count: usize,
    preserved_staging_count: usize,
    awaiting_recovery_confirm: bool,
    journal_mismatch: bool,
    can_repair_vat: bool,
    staging_dir: String,
    vat_lba: Option<u32>,
    nwa: u32,
    changes_json: String,
}

impl CachedMountSnapshot {
    fn from_overlay(fs_guard: &OverlayFs<AnyDevice>) -> Self {
        let vi = fs_guard.volume_info();
        let pending = fs_guard.pending_summary();
        let disc_sectors = (vi.partition_start as u64 + vi.partition_length as u64)
            .max(vi.next_writable_address as u64 + vi.free_blocks as u64);
        let total_bytes = disc_sectors * SECTOR_SIZE as u64;
        let raw_free_bytes = vi.free_blocks as u64 * SECTOR_SIZE as u64;
        let physical_used_bytes = total_bytes.saturating_sub(raw_free_bytes);
        let live_data_bytes = fs_guard.live_on_disc_bytes().min(physical_used_bytes);
        let overhead_bytes = physical_used_bytes.saturating_sub(live_data_bytes);
        let free_bytes = fs_guard.estimated_free_bytes();
        let used_bytes = total_bytes.saturating_sub(free_bytes);
        let session_state = if vi.closed {
            "finalized"
        } else if vi.session_open {
            "open"
        } else {
            "closed_appendable"
        };

        let mut changes_arr = String::from("[");
        let mut first = true;
        let mut push_change = |kind: &str, path: &str, size: u64| {
            if !first {
                changes_arr.push(',');
            }
            first = false;
            changes_arr.push_str(&format!(
                "{{\"kind\":{},\"path\":{},\"size\":{size}}}",
                json_escape(kind),
                json_escape(path)
            ));
        };
        for d in &pending.created_dirs {
            push_change("mkdir", d, 0);
        }
        for (p, sz) in &pending.added_files {
            push_change("add", p, *sz);
        }
        for (p, sz) in &pending.modified_files {
            push_change("modify", p, *sz);
        }
        for (from, to) in &pending.renamed_paths {
            push_change("rename", &format!("{from} -> {to}"), 0);
        }
        for p in &pending.deleted_paths {
            push_change("delete", p, 0);
        }
        changes_arr.push(']');

        Self {
            label: vi.label.clone(),
            read_only: fs_guard.is_read_only(),
            is_vat: vi.is_vat,
            num_sessions: vi.num_sessions,
            active_track: vi.active_track,
            session_state,
            total_bytes,
            used_bytes,
            live_data_bytes,
            overhead_bytes,
            free_bytes,
            staged_bytes: pending.total_staged_bytes,
            dirty_count: pending.change_count(),
            recovered_pending_count: fs_guard.recovered_pending_count(),
            preserved_staging_count: fs_guard.preserved_staging_count(),
            awaiting_recovery_confirm: fs_guard.is_awaiting_recovery_confirm(),
            journal_mismatch: fs_guard.journal_mismatch(),
            can_repair_vat: fs_guard.can_repair_interrupted_burn(),
            staging_dir: fs_guard.staging_dir().to_string_lossy().into_owned(),
            vat_lba: vi.vat_icb_lba,
            nwa: vi.next_writable_address,
            changes_json: changes_arr,
        }
    }
}

struct ActiveMountState {
    mounted: MountedVolume<AnyDevice>,
    drive_name: String,
    media_profile: String,
    physical_entry_id: Option<u64>,
    disconnect_warned: bool,
    auto_sync_secs: u64,
    auto_sync_failures: u32,
    auto_sync_next_retry: Option<Instant>,
    auto_sync_paused: bool,
    is_syncing: bool,
    is_unmounting: bool,
    cached_snapshot: CachedMountSnapshot,
}

struct DetectedBlankInfo {
    profile: String,
    free_bytes: u64,
}

/// Set by `cancel_mount` / `eject_drive` to abort an in-flight disc read (`UdfVolume::open` can take
/// minutes on discs with unreadable sectors). Checked before every sector read of the mount attempt
/// and cleared when the attempt ends (`MountInProgressGuard`). Only ever set while no disc is mounted.
static MOUNT_CANCEL: AtomicBool = AtomicBool::new(false);

fn mount_cancelled() -> bool {
    MOUNT_CANCEL.load(Ordering::SeqCst)
}

/// User-facing conclusion about the inserted (but not mounted) disc, shown on the drive card.
#[derive(Clone)]
struct MediaNote {
    /// `foreign` | `read_error` | `mount_error` | `cancelled`
    kind: &'static str,
    message: String,
}

struct DaemonState {
    mount_root: PathBuf,
    staging_root: PathBuf,
    active: Option<ActiveMountState>,
    mount_in_progress: bool,
    shutting_down: bool,
    shutdown_pending: u32,
    hardware_ops: usize,
    auto_mount: bool,
    last_media_sig: Option<String>,
    detected_blank: Option<DetectedBlankInfo>,
    progress: Arc<BurnProgress>,
    #[cfg(target_os = "macos")]
    mount_blocker: Option<Arc<OpticalMountBlocker>>,
    logs: VecDeque<String>,
    last_error: Option<String>,
    /// Current step of an in-flight mount attempt (`checking` / `reading` / `mounting` / `cancelling`).
    mount_phase: Option<&'static str>,
    mount_phase_since: Option<Instant>,
    /// macOS DiskArbitration still holds the media (its own `udf.util` probe): we cannot open it yet.
    system_busy_since: Option<Instant>,
    media_note: Option<MediaNote>,
    /// Experimental fast takeover of newly inserted discs (see `macos_scsi.c` preclaim).
    fast_takeover: bool,
    /// After a *preclaimed* attempt did not end in a mount, the media is re-published by macOS
    /// under a new signature; adopt it once instead of probing the same disc again.
    preclaim_handback: Option<(u64, Instant, &'static str)>,
}

/// Records `preclaim_handback` when a preclaim-based auto-mount attempt ends without mounting.
struct PreclaimHandback {
    state: Arc<Mutex<DaemonState>>,
    drive: u64,
    active: bool,
    kind: &'static str,
}

impl Drop for PreclaimHandback {
    fn drop(&mut self) {
        if self.active {
            lock_state(&self.state).preclaim_handback = Some((self.drive, Instant::now(), self.kind));
        }
    }
}

struct MountInProgressGuard {
    state: Arc<Mutex<DaemonState>>,
    cv: Arc<Condvar>,
}

impl Drop for MountInProgressGuard {
    fn drop(&mut self) {
        let mut g = lock_state(&self.state);
        g.mount_in_progress = false;
        g.mount_phase = None;
        g.mount_phase_since = None;
        MOUNT_CANCEL.store(false, Ordering::SeqCst);
        self.cv.notify_all();
    }
}

/// RAII guard tracking interactive or signal shutdown requests that are currently waiting
/// for an in-flight sync/unmount to finish before committing `shutting_down = true`.
struct ShutdownPendingGuard {
    state: Arc<Mutex<DaemonState>>,
}

impl Drop for ShutdownPendingGuard {
    fn drop(&mut self) {
        let mut g = lock_state(&self.state);
        g.shutdown_pending = g.shutdown_pending.saturating_sub(1);
    }
}

/// RAII guard ensuring `is_syncing` / `is_unmounting` / `hardware_ops` are ALWAYS reset and
/// `sync_cv` is ALWAYS notified — even if a burn or eject path returns early or unwinds!
struct ActiveOpGuard {
    state: Arc<Mutex<DaemonState>>,
    cv: Arc<Condvar>,
    clear_syncing: bool,
    clear_unmounting: bool,
    dec_hardware_op: bool,
}

impl ActiveOpGuard {
    fn new(
        state: Arc<Mutex<DaemonState>>,
        cv: Arc<Condvar>,
        clear_syncing: bool,
        clear_unmounting: bool,
        dec_hardware_op: bool,
    ) -> Self {
        Self {
            state,
            cv,
            clear_syncing,
            clear_unmounting,
            dec_hardware_op,
        }
    }
}

impl Drop for ActiveOpGuard {
    fn drop(&mut self) {
        let mut g = lock_state(&self.state);
        if self.dec_hardware_op {
            g.hardware_ops = g.hardware_ops.saturating_sub(1);
        }
        if let Some(ref mut act) = g.active {
            if self.clear_syncing {
                act.is_syncing = false;
            }
            if self.clear_unmounting {
                act.is_unmounting = false;
            }
        }
        self.cv.notify_all();
    }
}

impl DaemonState {
    fn log(&mut self, msg: impl Into<String>) {
        let m = msg.into();
        let (date, time) = local_timestamp();
        eprintln!("[macudf-daemon] {m}");
        append_log_file(&format!("{date} {time} {m}"));
        if self.logs.len() >= 50 {
            self.logs.pop_front();
        }
        self.logs.push_back(format!("{time} {m}"));
    }

    fn set_phase(&mut self, phase: &'static str) {
        if self.mount_phase != Some(phase) {
            self.mount_phase = Some(phase);
            self.mount_phase_since = Some(Instant::now());
        }
    }
}

#[repr(C)]
struct LibcTm {
    tm_sec: i32,
    tm_min: i32,
    tm_hour: i32,
    tm_mday: i32,
    tm_mon: i32,
    tm_year: i32,
    tm_wday: i32,
    tm_yday: i32,
    tm_isdst: i32,
    tm_gmtoff: i64,
    tm_zone: *const std::ffi::c_char,
}

unsafe extern "C" {
    fn localtime_r(t: *const i64, out: *mut LibcTm) -> *mut LibcTm;
}

/// Local `(YYYY-MM-DD, HH:MM:SS)` without pulling in chrono/libc crates.
fn local_timestamp() -> (String, String) {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let mut tm = LibcTm {
        tm_sec: 0,
        tm_min: 0,
        tm_hour: 0,
        tm_mday: 0,
        tm_mon: 0,
        tm_year: 0,
        tm_wday: 0,
        tm_yday: 0,
        tm_isdst: 0,
        tm_gmtoff: 0,
        tm_zone: std::ptr::null(),
    };
    let ok = unsafe { !localtime_r(&secs, &mut tm).is_null() };
    if !ok {
        return ("1970-01-01".into(), "00:00:00".into());
    }
    (
        format!("{:04}-{:02}-{:02}", tm.tm_year + 1900, tm.tm_mon + 1, tm.tm_mday),
        format!("{:02}:{:02}:{:02}", tm.tm_hour, tm.tm_min, tm.tm_sec),
    )
}

/// `~/Library/Logs/MacUDF/daemon.log` (full history; the status JSON only carries the last 50 lines).
fn daemon_log_path() -> Option<PathBuf> {
    env::var("HOME")
        .ok()
        .map(|h| PathBuf::from(h).join("Library/Logs/MacUDF/daemon.log"))
}

fn append_log_file(line: &str) {
    let Some(path) = daemon_log_path() else {
        return;
    };
    if let Some(dir) = path.parent() {
        let _ = fs::create_dir_all(dir);
    }
    // Simple size-based rotation: keep one previous 5 MB generation.
    if fs::metadata(&path).map(|m| m.len() > 5 * 1024 * 1024).unwrap_or(false) {
        let _ = fs::rename(&path, path.with_extension("log.1"));
    }
    if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(&path) {
        let _ = writeln!(f, "{line}");
    }
}

/// Lock `DaemonState` safely (logs/status metadata recovers cleanly if ever poisoned).
fn lock_state(m: &Mutex<DaemonState>) -> MutexGuard<'_, DaemonState> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn canonicalize_loose(path: &Path) -> PathBuf {
    if let Ok(c) = fs::canonicalize(path) {
        return c;
    }
    let mut missing_tail: Vec<std::ffi::OsString> = Vec::new();
    let mut cur = path;
    while let Some(parent) = cur.parent() {
        if let Some(name) = cur.file_name() {
            missing_tail.push(name.to_os_string());
        }
        if let Ok(base) = fs::canonicalize(parent) {
            let mut out = base;
            for seg in missing_tail.into_iter().rev() {
                out.push(seg);
            }
            return out;
        }
        cur = parent;
    }
    path.to_path_buf()
}

fn is_path_inside_or_equal(candidate: &Path, forbidden: &Path) -> bool {
    let cand = canonicalize_loose(candidate);
    let forb = canonicalize_loose(forbidden);
    cand == forb || cand.starts_with(&forb)
}

/// Execute 3-phase lock-free streaming sync against `fs_arc`:
/// Phase 1 (brief lock): freeze snapshot & take `UdfVolume`
/// Phase 2 (NO lock!):   stream 64 KiB chunks to optical laser
/// Phase 3 (brief lock): restore `UdfVolume` & promote only unmodified nodes
///
/// Fails closed if `Mutex<OverlayFs>` is poisoned (never burns potentially corrupted state).
fn run_lock_free_sync(
    fs_arc: &Arc<Mutex<OverlayFs<AnyDevice>>>,
    confirm_recovery: bool,
) -> Result<SyncReport, String> {
    let prepared = {
        let mut guard = fs_arc.lock().map_err(|_| {
            "文件系统锁异常中毒，已中止刻录以保护一次写入光盘（暂存文件仍保留在磁盘）".to_string()
        })?;
        if confirm_recovery {
            guard.confirm_recovered_pending();
        }
        match guard.prepare_sync() {
            Ok(Some(p)) => p,
            Ok(None) => {
                let vi = guard.volume_info();
                return Ok(SyncReport {
                    ops_committed: 0,
                    bytes_written: 0,
                    new_vat_lba: vi.vat_icb_lba,
                    new_nwa: vi.next_writable_address,
                    free_blocks: vi.free_blocks,
                });
            }
            Err(e) => return Err(e.to_string()),
        }
    };

    // Phase 2 runs completely WITHOUT holding `fs_arc` mutex!
    let completed = prepared.execute();

    // Phase 3: re-acquire `fs_arc` and commit / restore
    let mut guard = fs_arc.lock().map_err(|_| {
        "文件系统锁在刻录返回后异常中毒，暂存目录已保留".to_string()
    })?;
    guard.finish_sync(completed).map_err(|e| e.to_string())
}

fn run_lock_free_repair_vat(
    fs_arc: &Arc<Mutex<OverlayFs<AnyDevice>>>,
) -> Result<macudf_udf::VolumeInfo, String> {
    let prepared = {
        let mut guard = fs_arc
            .lock()
            .map_err(|_| "文件系统锁异常，无法修复 VAT".to_string())?;
        guard.prepare_repair_vat().map_err(|e| e.to_string())?
    };
    let completed = prepared.execute();
    let mut guard = fs_arc
        .lock()
        .map_err(|_| "文件系统锁在修复 VAT 后异常".to_string())?;
    guard.finish_repair_vat(completed).map_err(|e| e.to_string())
}

// --- Zero-dependency RFC 8259 recursive-descent JSON object parser ---

#[derive(Debug, Clone, PartialEq)]
enum JsonVal {
    Null,
    Bool(bool),
    Num(i64),
    Str(String),
    Array,
    Object(HashMap<String, JsonVal>),
}

struct JsonParser<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> JsonParser<'a> {
    fn new(s: &'a str) -> Self {
        Self {
            bytes: s.as_bytes(),
            pos: 0,
        }
    }

    fn skip_ws(&mut self) {
        while self.pos < self.bytes.len() {
            match self.bytes[self.pos] {
                b' ' | b'\t' | b'\r' | b'\n' => self.pos += 1,
                _ => break,
            }
        }
    }

    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    fn parse_value(&mut self, depth: usize) -> Option<JsonVal> {
        if depth > 32 {
            return None;
        }
        self.skip_ws();
        match self.peek()? {
            b'{' => self.parse_object(depth + 1).map(JsonVal::Object),
            b'[' => {
                self.skip_array(depth + 1)?;
                Some(JsonVal::Array)
            }
            b'"' => self.parse_string().map(JsonVal::Str),
            b't' => {
                if self.bytes[self.pos..].starts_with(b"true") {
                    self.pos += 4;
                    Some(JsonVal::Bool(true))
                } else {
                    None
                }
            }
            b'f' => {
                if self.bytes[self.pos..].starts_with(b"false") {
                    self.pos += 5;
                    Some(JsonVal::Bool(false))
                } else {
                    None
                }
            }
            b'n' => {
                if self.bytes[self.pos..].starts_with(b"null") {
                    self.pos += 4;
                    Some(JsonVal::Null)
                } else {
                    None
                }
            }
            b'-' | b'0'..=b'9' => self.parse_number().map(JsonVal::Num),
            _ => None,
        }
    }

    fn parse_object(&mut self, depth: usize) -> Option<HashMap<String, JsonVal>> {
        self.skip_ws();
        if self.peek()? != b'{' {
            return None;
        }
        self.pos += 1;
        let mut map = HashMap::new();
        self.skip_ws();
        if self.peek() == Some(b'}') {
            self.pos += 1;
            return Some(map);
        }
        loop {
            self.skip_ws();
            let key = self.parse_string()?;
            self.skip_ws();
            if self.peek()? != b':' {
                return None;
            }
            self.pos += 1;
            let val = self.parse_value(depth)?;
            map.insert(key, val);
            self.skip_ws();
            match self.peek()? {
                b',' => self.pos += 1,
                b'}' => {
                    self.pos += 1;
                    return Some(map);
                }
                _ => return None,
            }
        }
    }

    fn skip_array(&mut self, depth: usize) -> Option<()> {
        self.pos += 1; // '['
        self.skip_ws();
        if self.peek() == Some(b']') {
            self.pos += 1;
            return Some(());
        }
        loop {
            let _ = self.parse_value(depth)?;
            self.skip_ws();
            match self.peek()? {
                b',' => self.pos += 1,
                b']' => {
                    self.pos += 1;
                    return Some(());
                }
                _ => return None,
            }
        }
    }

    fn parse_string(&mut self) -> Option<String> {
        if self.peek()? != b'"' {
            return None;
        }
        self.pos += 1;
        let mut out = String::new();
        while self.pos < self.bytes.len() {
            let b = self.bytes[self.pos];
            if b == b'"' {
                self.pos += 1;
                return Some(out);
            }
            if b == b'\\' {
                self.pos += 1;
                let esc = *self.bytes.get(self.pos)?;
                self.pos += 1;
                match esc {
                    b'"' => out.push('"'),
                    b'\\' => out.push('\\'),
                    b'/' => out.push('/'),
                    b'b' => out.push('\u{0008}'),
                    b'f' => out.push('\u{000C}'),
                    b'n' => out.push('\n'),
                    b'r' => out.push('\r'),
                    b't' => out.push('\t'),
                    b'u' => {
                        let hex = std::str::from_utf8(self.bytes.get(self.pos..self.pos + 4)?).ok()?;
                        let code = u16::from_str_radix(hex, 16).ok()?;
                        self.pos += 4;
                        if (0xD800..=0xDBFF).contains(&code)
                            && self.bytes.get(self.pos..self.pos + 2) == Some(b"\\u")
                        {
                            let hex2 =
                                std::str::from_utf8(self.bytes.get(self.pos + 2..self.pos + 6)?)
                                    .ok()?;
                            let low = u16::from_str_radix(hex2, 16).ok()?;
                            if (0xDC00..=0xDFFF).contains(&low) {
                                self.pos += 6;
                                let cp = 0x10000
                                    + (((code as u32 - 0xD800) << 10) | (low as u32 - 0xDC00));
                                out.push(char::from_u32(cp).unwrap_or('\u{FFFD}'));
                                continue;
                            }
                        }
                        out.push(char::from_u32(code as u32).unwrap_or('\u{FFFD}'));
                    }
                    _ => return None,
                }
            } else if b < 0x20 {
                return None;
            } else {
                // Consume valid UTF-8 sequence
                let rest = std::str::from_utf8(&self.bytes[self.pos..]).ok()?;
                let ch = rest.chars().next()?;
                out.push(ch);
                self.pos += ch.len_utf8();
            }
        }
        None
    }

    fn parse_number(&mut self) -> Option<i64> {
        let start = self.pos;
        if self.peek() == Some(b'-') {
            self.pos += 1;
        }
        while let Some(b) = self.peek() {
            if b.is_ascii_digit() || matches!(b, b'.' | b'e' | b'E' | b'+' | b'-') {
                self.pos += 1;
            } else {
                break;
            }
        }
        let s = std::str::from_utf8(&self.bytes[start..self.pos]).ok()?;
        if let Ok(i) = s.parse::<i64>() {
            Some(i)
        } else {
            s.parse::<f64>().ok().map(|f| f as i64)
        }
    }
}

struct JsonRequest(HashMap<String, JsonVal>);

impl JsonRequest {
    fn parse(line: &str) -> Option<Self> {
        let mut p = JsonParser::new(line);
        let obj = p.parse_object(0)?;
        p.skip_ws();
        if p.pos != p.bytes.len() {
            return None;
        }
        Some(Self(obj))
    }

    fn get_str(&self, key: &str) -> Option<String> {
        match self.0.get(key) {
            Some(JsonVal::Str(s)) => Some(s.clone()),
            _ => None,
        }
    }

    fn get_u64(&self, key: &str) -> Option<u64> {
        match self.0.get(key) {
            Some(JsonVal::Num(n)) if *n >= 0 => Some(*n as u64),
            _ => None,
        }
    }

    fn get_bool(&self, key: &str) -> Option<bool> {
        match self.0.get(key) {
            Some(JsonVal::Bool(b)) => Some(*b),
            _ => None,
        }
    }
}

/// `kIOReturnBusy` on an unmounted disc almost always means macOS DiskArbitration is still running
/// its own filesystem probe (`udf.util -p`), which can take minutes on discs with hard-to-read
/// sectors. The auto-mount watcher retries by itself once the probe ends, so say that instead of
/// suggesting `diskutil unmountDisk`.
fn friendly_open_error(e: String) -> String {
    if e.contains("kIOReturnBusy") {
        "macOS 正在检查这张光盘（系统 UDF 探测遇到难读扇区时可能需要 1–3 分钟），检查结束后会自动挂载，请稍候…".into()
    } else {
        e
    }
}

/// Eject through DiskArbitration (`diskutil eject`) with a bounded wait, for when we cannot get
/// exclusive SCSI access ourselves.
#[cfg(target_os = "macos")]
fn diskutil_eject(bsd: &str) -> Result<(), String> {
    let mut child = std::process::Command::new("/usr/sbin/diskutil")
        .args(["eject", bsd])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .map_err(|e| format!("无法运行 diskutil: {e}"))?;
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        match child.try_wait() {
            Ok(Some(status)) if status.success() => return Ok(()),
            Ok(Some(_)) => {
                let mut err = String::new();
                if let Some(mut s) = child.stderr.take() {
                    let _ = s.read_to_string(&mut err);
                }
                let err = err.trim();
                return Err(if err.is_empty() {
                    "系统拒绝弹出".into()
                } else {
                    err.to_string()
                });
            }
            Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(200)),
            Ok(None) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err("系统弹出超时（光驱可能仍在读取难读扇区）".into());
            }
            Err(e) => return Err(e.to_string()),
        }
    }
}

/// `1.5 MiB`-style size for user-facing log lines.
fn human_bytes(b: u64) -> String {
    let f = b as f64;
    if b >= 1 << 30 {
        format!("{:.2} GiB", f / (1u64 << 30) as f64)
    } else if b >= 1 << 20 {
        format!("{:.1} MiB", f / (1u64 << 20) as f64)
    } else if b >= 1 << 10 {
        format!("{:.1} KiB", f / 1024.0)
    } else {
        format!("{b} B")
    }
}

/// Short Chinese backend name for logs (`Built-in NFSv3 (127.0.0.1:port)` -> `内置 NFSv3`).
fn backend_label_zh(desc: &str) -> String {
    if desc.contains("NFS") {
        "内置 NFSv3".into()
    } else {
        desc.to_string()
    }
}

fn json_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

fn parse_backend_choice(s: Option<&str>) -> MountBackendChoice {
    match s.unwrap_or("auto") {
        "macfuse" | "fuse" | "fskit" => MountBackendChoice::MacFuse5Fskit,
        "nfs" | "nfs3" => MountBackendChoice::BuiltinNfs3,
        _ => MountBackendChoice::Auto,
    }
}

/// Sanitize an untrusted disc volume label into a safe single directory component inside `mount_root`.
/// Uses an explicit character whitelist (excluding `.`, `/`, `:`, control chars) so a malicious
/// disc label can NEVER traverse paths (`..`) or impersonate a macOS bundle (`.app`, `.pkg`, etc.).
///
/// Only ASCII `[A-Za-z0-9_-]` is kept: macFUSE 5's FSKit backend fails to mount
/// ("Unexpected Error" / `MFDaemon.MountError Code=1`) when the mountpoint path contains spaces
/// or non-ASCII characters, e.g. a disc labelled `12 24 2026`. The real label is still passed as
/// the volume name, so Finder keeps showing it unchanged.
fn sanitize_mount_dir_name(label: &str) -> String {
    let mut clean = String::new();
    for c in label.trim().chars().take(64) {
        let mapped = if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
            c
        } else {
            '_'
        };
        // Collapse runs of replacement underscores ("12 24 2026" -> "12_24_2026").
        if mapped == '_' && clean.ends_with('_') {
            continue;
        }
        clean.push(mapped);
    }
    clean = clean.trim().trim_matches('_').trim().to_string();
    if clean.is_empty() {
        "MacUDF_Disc".into()
    } else {
        clean
    }
}

fn pick_fresh_mountpoint(mount_root: &Path, label: &str) -> PathBuf {
    let base = sanitize_mount_dir_name(label);
    let mut existing = std::collections::HashSet::new();
    if let Ok(rd) = fs::read_dir(mount_root) {
        for entry in rd.flatten() {
            existing.insert(entry.file_name());
        }
    }
    if !existing.contains(std::ffi::OsStr::new(&base)) {
        return mount_root.join(base);
    }
    for n in 2..=999 {
        let cand = format!("{base}_{n}");
        if !existing.contains(std::ffi::OsStr::new(&cand)) {
            return mount_root.join(cand);
        }
    }
    mount_root.join(format!("{base}_{}", std::process::id()))
}

fn snapshot_drives_json() -> String {
    let mut drives_json = String::from("[");
    #[cfg(target_os = "macos")]
    {
        if let Ok(drives) = list_drives() {
            for (idx, d) in drives.iter().enumerate() {
                if idx > 0 {
                    drives_json.push(',');
                }
                let display = format!("{} {}", d.vendor, d.product).trim().to_string();
                drives_json.push_str(&format!(
                    "{{\"index\":{idx},\"name\":{},\"revision\":{},\"bsd_name\":{},\"has_media\":{},\"is_mounted\":{},\"exclusive_available\":{}}}",
                    json_escape(if display.is_empty() { "Optical Drive" } else { &display }),
                    json_escape(&d.revision),
                    match &d.bsd_name {
                        Some(b) => json_escape(b),
                        None => "null".into(),
                    },
                    d.has_media,
                    d.is_mounted,
                    d.exclusive_available
                ));
            }
        }
    }
    drives_json.push(']');
    drives_json
}

fn build_status_json(state: &mut DaemonState, drives_json: &str) -> String {
    let mf_state = macfuse5_state();
    let macfuse_available = mf_state == macudf_mount::MacFuse5State::Ready;

    let active_json = if let Some(ref mut act) = state.active {
        if let Ok(fs_guard) = act.mounted.fs().try_lock() {
            act.cached_snapshot = CachedMountSnapshot::from_overlay(&fs_guard);
        }
        let snap = &act.cached_snapshot;

        format!(
            "{{\"drive_name\":{},\"media_profile\":{},\"label\":{},\"mountpoint\":{},\"backend\":{},\"fallback_reason\":{},\"read_only\":{},\"is_vat\":{},\"num_sessions\":{},\"active_track\":{},\"session_state\":{},\"total_bytes\":{},\"used_bytes\":{},\"live_data_bytes\":{},\"overhead_bytes\":{},\"free_bytes\":{},\"staged_bytes\":{},\"dirty_count\":{},\"recovered_pending_count\":{},\"preserved_staging_count\":{},\"awaiting_recovery_confirm\":{},\"journal_mismatch\":{},\"can_repair_vat\":{},\"staging_dir\":{},\"is_syncing\":{},\"auto_sync_paused\":{},\"drive_disconnected\":{},\"auto_sync_secs\":{},\"vat_lba\":{},\"nwa\":{},\"changes\":{}}}",
            json_escape(&act.drive_name),
            json_escape(&act.media_profile),
            json_escape(&snap.label),
            json_escape(&act.mounted.mountpoint().to_string_lossy()),
            json_escape(&act.mounted.backend().to_string()),
            match act.mounted.fallback_reason() {
                Some(r) => json_escape(r),
                None => "null".into(),
            },
            snap.read_only,
            snap.is_vat,
            snap.num_sessions,
            snap.active_track,
            json_escape(snap.session_state),
            snap.total_bytes,
            snap.used_bytes,
            snap.live_data_bytes,
            snap.overhead_bytes,
            snap.free_bytes,
            snap.staged_bytes,
            snap.dirty_count,
            snap.recovered_pending_count,
            snap.preserved_staging_count,
            snap.awaiting_recovery_confirm,
            snap.journal_mismatch,
            snap.can_repair_vat,
            json_escape(&snap.staging_dir),
            act.is_syncing,
            act.auto_sync_paused,
            act.disconnect_warned,
            act.auto_sync_secs,
            match snap.vat_lba {
                Some(v) => v.to_string(),
                None => "null".into(),
            },
            snap.nwa,
            snap.changes_json,
        )
    } else {
        "null".into()
    };

    let mut logs_json = String::from("[");
    for (i, l) in state.logs.iter().enumerate() {
        if i > 0 {
            logs_json.push(',');
        }
        logs_json.push_str(&json_escape(l));
    }
    logs_json.push(']');

    let (prog_phase, prog_done, prog_total) = state.progress.snapshot();
    let blank_json = match &state.detected_blank {
        Some(b) => format!(
            "{{\"profile\":{},\"free_bytes\":{}}}",
            json_escape(&b.profile),
            b.free_bytes
        ),
        None => "null".into(),
    };

    let (mount_phase, mount_phase_secs) = match (state.mount_phase, state.mount_phase_since) {
        (Some(p), since) => (
            Some(p),
            since.map(|t| t.elapsed().as_secs()).unwrap_or(0),
        ),
        (None, _) => match state.system_busy_since {
            Some(t) if state.active.is_none() => (Some("waiting_system"), t.elapsed().as_secs()),
            _ => (None, 0),
        },
    };
    let media_note_json = match &state.media_note {
        Some(n) if state.active.is_none() => format!(
            "{{\"kind\":{},\"message\":{}}}",
            json_escape(n.kind),
            json_escape(&n.message)
        ),
        _ => "null".into(),
    };
    let log_path_json = match daemon_log_path() {
        Some(p) => json_escape(&p.to_string_lossy()),
        None => "null".into(),
    };

    format!(
        "{{\"ok\":true,\"shutting_down\":{},\"shutdown_pending\":{},\"macfuse5_available\":{macfuse_available},\"macfuse5_state\":{},\"auto_mount\":{},\"detected_blank\":{blank_json},\"progress_phase\":{},\"progress_done\":{prog_done},\"progress_total\":{prog_total},\"drives\":{drives_json},\"active\":{active_json},\"last_error\":{},\"mount_phase\":{},\"mount_phase_secs\":{mount_phase_secs},\"mount_in_progress\":{},\"media_note\":{media_note_json},\"log_path\":{log_path_json},\"preventing_sleep\":{},\"fast_takeover\":{},\"logs\":{logs_json}}}",
        state.shutting_down,
        state.shutdown_pending > 0,
        json_escape(mf_state.as_str()),
        state.auto_mount,
        json_escape(&prog_phase),
        match &state.last_error {
            Some(e) => json_escape(e),
            None => "null".into(),
        },
        match mount_phase {
            Some(p) => json_escape(p),
            None => "null".into(),
        },
        state.mount_in_progress,
        macudf_mmc::power::is_preventing_sleep(),
        state.fast_takeover,
    )
}

/// Enumerate drives OUTSIDE `state_arc` lock, then assemble full status JSON.
fn build_status_for_state(state_arc: &Arc<Mutex<DaemonState>>) -> String {
    let drives_json = snapshot_drives_json();
    let mut guard = lock_state(state_arc);
    build_status_json(&mut guard, &drives_json)
}

/// Decide whether shutdown must skip burning staged writes (preserving `staging_dir` on disk)
/// so half-copied files, unconfirmed recovered edits, or poisoned states are NEVER burned.
fn should_skip_shutdown_burn(
    poisoned: bool,
    is_signal: bool,
    force: bool,
    actively_writing: bool,
    awaiting_confirm: bool,
) -> bool {
    poisoned || ((is_signal || force) && actively_writing) || awaiting_confirm
}

/// Lock `OverlayFs`, recovering from a poisoned mutex and immediately marking the overlay
/// poisoned (`mark_poisoned()`) so neither `set_draining(true)` nor `Drop` can ever overwrite
/// `pending_manifest.tsv` with potentially half-mutated post-panic memory state.
fn lock_fs_recover_poisoned<D: macudf_mmc::OpticalDevice>(
    fs_arc: &Arc<Mutex<OverlayFs<D>>>,
) -> (std::sync::MutexGuard<'_, OverlayFs<D>>, bool) {
    match fs_arc.lock() {
        Ok(g) => (g, false),
        Err(e) => {
            let mut g = e.into_inner();
            g.mark_poisoned();
            (g, true)
        }
    }
}

/// Step 1 of `unmount`: atomically validate recovery-confirm barrier + active writes and enter
/// draining state under ONE `OverlayFs` lock. When `sync_first == false` (forced unmount escape
/// hatch), recovers from a poisoned mutex via `lock_fs_recover_poisoned` so forced unmount is
/// never blocked AND the last known-good journal is never overwritten on `Drop`!
fn prepare_unmount_drain<D: macudf_mmc::OpticalDevice>(
    fs_arc: &Arc<Mutex<OverlayFs<D>>>,
    sync_first: bool,
) -> Result<(), &'static str> {
    let mut fsg = if sync_first {
        match fs_arc.lock() {
            Ok(g) => g,
            Err(_) => {
                return Err("文件系统锁异常，请使用强制卸载");
            }
        }
    } else {
        lock_fs_recover_poisoned(fs_arc).0
    };
    if sync_first && fsg.is_awaiting_recovery_confirm() {
        return Err(
            "存在尚未确认的恢复变更，已中止刻录弹出。请先在上方确认刻录、导出备份或放弃恢复；如需直接退出光盘，请点击「跳过同步强制卸载」（暂存文件将保留）。",
        );
    }
    if sync_first && fsg.is_actively_writing(Duration::from_secs(2)) {
        return Err("检测到访达或应用正在写入文件，请等待拷贝完成后再弹出");
    }
    fsg.set_draining(true);
    Ok(())
}

fn graceful_shutdown_active(
    state_arc: &Arc<Mutex<DaemonState>>,
    sync_cv: &Arc<Condvar>,
    listener_stop: &Arc<AtomicBool>,
    is_signal: bool,
    force: bool,
) -> Result<(), String> {
    let _pending_guard = {
        let mut guard = lock_state(state_arc);
        guard.shutdown_pending = guard.shutdown_pending.saturating_add(1);
        ShutdownPendingGuard {
            state: Arc::clone(state_arc),
        }
    };
    let (active, progress) = {
        let mut guard = lock_state(state_arc);
        // If this is an OS signal or forced shutdown, mark `shutting_down` immediately so
        // nothing new starts while waiting, WITHOUT stopping the IPC listener yet (so `status`
        // queries continue succeeding throughout a long shutdown burn!).
        if is_signal || force {
            guard.shutting_down = true;
        }
        loop {
            while guard.hardware_ops > 0
                || guard.mount_in_progress
                || guard
                    .active
                    .as_ref()
                    .is_some_and(|a| a.is_syncing || a.is_unmounting)
            {
                guard = sync_cv.wait(guard).unwrap_or_else(|e| e.into_inner());
            }

            // For interactive Quit (not signal, not force), re-check active writes AFTER waiting,
            // using non-blocking `try_lock` so we NEVER block while holding `DaemonState` lock
            // (which would freeze `status` queries during a slow disc read!).
            if !is_signal && !force && !guard.shutting_down {
                if let Some(fs_arc) = guard.active.as_ref().map(|a| Arc::clone(a.mounted.fs())) {
                    let check = match fs_arc.try_lock() {
                        Ok(mut fsg) => {
                            if fsg.is_actively_writing(Duration::from_secs(2)) {
                                Err("busy")
                            } else {
                                fsg.set_draining(true);
                                Ok(())
                            }
                        }
                        Err(std::sync::TryLockError::WouldBlock) => Err("would_block"),
                        Err(std::sync::TryLockError::Poisoned(e)) => {
                            e.into_inner().mark_poisoned();
                            Ok(())
                        }
                    };
                    match check {
                        Ok(()) => {}
                        Err("busy") => {
                            let msg = "检测到访达或应用正在写入文件，请等待拷贝完成后再退出";
                            guard.last_error = Some(msg.into());
                            guard.log(msg);
                            return Err(msg.into());
                        }
                        Err(_) => {
                            drop(guard);
                            let busy = fs_arc
                                .lock()
                                .map(|g| g.is_actively_writing(Duration::from_secs(2)))
                                .unwrap_or(false);
                            guard = lock_state(state_arc);
                            if busy {
                                let msg = "检测到访达或应用正在写入文件，请等待拷贝完成后再退出";
                                guard.last_error = Some(msg.into());
                                guard.log(msg);
                                return Err(msg.into());
                            }
                            continue;
                        }
                    }
                }
            }
            break;
        }

        // Atomically commit to shutting down, take `active`, and increment `hardware_ops`
        // under the SAME lock so a concurrent SIGTERM/SIGHUP waits for THIS shutdown burn!
        // Note: `listener_stop` is intentionally NOT set until the burn + unmount complete
        // so clients can still query `status` while a long DVD burn is finishing.
        guard.shutting_down = true;
        let taken = guard.active.take();
        if taken.is_some() {
            guard.hardware_ops += 1;
        }
        (taken, Arc::clone(&guard.progress))
    };

    if let Some(mut act) = active {
        let _hw_guard = ActiveOpGuard::new(
            Arc::clone(state_arc),
            Arc::clone(sync_cv),
            false,
            false,
            true,
        );
        let fs_arc = Arc::clone(act.mounted.fs());
        let (actively_writing, awaiting_confirm, poisoned) = {
            let (mut fsg, poisoned) = lock_fs_recover_poisoned(&fs_arc);
            if poisoned {
                if !fsg.is_draining() {
                    fsg.set_draining(true);
                }
                (true, false, true)
            } else {
                let writing = fsg.is_actively_writing(Duration::from_secs(2));
                let awaiting = fsg.is_awaiting_recovery_confirm();
                if !fsg.is_draining() {
                    fsg.set_draining(true);
                }
                (writing, awaiting, false)
            }
        };

        // Never burn half-copied files on an OS signal OR forced shutdown (`force: true`),
        // never burn after a poisoned lock, and never silently burn unconfirmed recovered changes
        // on exit — preserve staging_dir cleanly for next mount/export!
        if should_skip_shutdown_burn(
            poisoned,
            is_signal,
            force,
            actively_writing,
            awaiting_confirm,
        ) {
            let staging = lock_fs_recover_poisoned(&fs_arc)
                .0
                .staging_dir()
                .display()
                .to_string();
            eprintln!(
                "[macudf-daemon] WARNING: skipping burn on shutdown (poisoned={poisoned}, forced_writing={}, awaiting_confirm={awaiting_confirm}); staged files preserved at {staging}",
                (is_signal || force) && actively_writing
            );
        } else {
            progress.set_phase("正在同步缓存到光盘并安全退出...");
            let sync_res = run_lock_free_sync(&fs_arc, false);
            if let Err(ref e) = sync_res {
                let staging = fs_arc
                    .lock()
                    .map(|g| g.staging_dir().display().to_string())
                    .unwrap_or_else(|_| "(unknown)".into());
                eprintln!(
                    "[macudf-daemon] WARNING: sync failed on shutdown ({e}); uncommitted staging files preserved at {staging}"
                );
            } else if fs_arc
                .lock()
                .map(|mut g| g.take_drain_write_rejected())
                .unwrap_or(false)
            {
                eprintln!(
                    "[macudf-daemon] WARNING: external write rejected during shutdown burn; verify last copied file integrity"
                );
            }
        }
        progress.set_phase("正在卸载挂载点并安全退出...");
        {
            let (mut fsg, _) = lock_fs_recover_poisoned(&fs_arc);
            fsg.set_prevent_medium_removal(false);
        }
        if let Err(e) = act.mounted.unmount() {
            eprintln!("[macudf-daemon] WARNING: unmount on shutdown reported: {e}");
        }
        drop(act);
        progress.clear();
    }

    // Only stop the IPC accept loop once ALL shutdown burns & hardware ops have finished,
    // even when a signal and an interactive shutdown race concurrently!
    {
        let mut guard = lock_state(state_arc);
        while guard.hardware_ops > 0 || guard.mount_in_progress || guard.active.is_some() {
            guard = sync_cv.wait(guard).unwrap_or_else(|e| e.into_inner());
        }
        listener_stop.store(true, Ordering::SeqCst);
    }
    Ok(())
}

fn handle_command(
    line: &str,
    state_arc: &Arc<Mutex<DaemonState>>,
    sync_cv: &Arc<Condvar>,
    shutdown_flag: &Arc<AtomicBool>,
) -> String {
    let Some(req) = JsonRequest::parse(line) else {
        return "{\"ok\":false,\"error\":\"Invalid JSON request\"}".into();
    };
    let cmd = req.get_str("cmd").unwrap_or_default();
    match cmd.as_str() {
        "status" => build_status_for_state(state_arc),
        "refresh_macfuse" => {
            invalidate_macfuse5_cache();
            build_status_for_state(state_arc)
        }
        "register_macfuse" => match register_fskit_extension() {
            Ok(output) => {
                {
                    let mut guard = lock_state(state_arc);
                    guard.last_error = None;
                    if output.is_empty() {
                        guard.log("macFUSE 5 FSKit 扩展注册命令执行成功");
                    } else {
                        guard.log(format!("macFUSE 5 注册输出: {output}"));
                    }
                }
                build_status_for_state(state_arc)
            }
            Err(e) => {
                let mut guard = lock_state(state_arc);
                guard.last_error = Some(e.to_string());
                guard.log(format!("macFUSE 5 注册失败: {e}"));
                format!("{{\"ok\":false,\"error\":{}}}", json_escape(&e.to_string()))
            }
        },
        "probe_drive" => {
            let idx = req.get_u64("drive_index").unwrap_or(0) as usize;
            #[cfg(target_os = "macos")]
            {
                {
                    let mut guard = lock_state(state_arc);
                    if guard.shutting_down {
                        return "{\"ok\":false,\"error\":\"Daemon is shutting down\"}".into();
                    }
                    if guard.active.is_some()
                        || guard.mount_in_progress
                        || guard.hardware_ops > 0
                    {
                        return "{\"ok\":false,\"error\":\"Drive is currently mounted or busy; inspect active status instead\"}".into();
                    }
                    guard.hardware_ops += 1;
                }
                let _probe_guard = ActiveOpGuard::new(
                    Arc::clone(state_arc),
                    Arc::clone(sync_cv),
                    false,
                    false,
                    true,
                );

                let drives = match list_drives() {
                    Ok(d) => d,
                    Err(e) => {
                        return format!("{{\"ok\":false,\"error\":{}}}", json_escape(&e.to_string()));
                    }
                };
                let Some(d) = drives.get(idx) else {
                    return "{\"ok\":false,\"error\":\"No optical drive found\"}".into();
                };
                match MacOpticalTransport::open_drive(d.registry_entry_id, true) {
                    Ok(mut drv) => {
                        let profile = drv
                            .get_configuration()
                            .map(|c| c.current_profile.to_string())
                            .unwrap_or_else(|_| "Unknown".into());
                        let ready = drv.test_unit_ready().is_ok();
                        let (disc_status, free_bytes, blank) = if ready {
                            let ds = drv
                                .read_disc_info()
                                .map(|i| i.disc_status.to_string())
                                .unwrap_or_else(|_| "Unknown".into());
                            let is_blank = drv
                                .read_disc_info()
                                .map(|i| i.disc_status == macudf_mmc::DiscStatus::Empty)
                                .unwrap_or(false);
                            let free = drv
                                .active_track_info()
                                .map(|t| t.free_blocks as u64 * SECTOR_SIZE as u64)
                                .unwrap_or(0);
                            (ds, free, is_blank)
                        } else {
                            ("No Media".into(), 0, false)
                        };
                        format!(
                            "{{\"ok\":true,\"ready\":{ready},\"profile\":{},\"disc_status\":{},\"is_blank\":{blank},\"free_bytes\":{free_bytes}}}",
                            json_escape(&profile),
                            json_escape(&disc_status)
                        )
                    }
                    Err(e) => format!("{{\"ok\":false,\"error\":{}}}", json_escape(&friendly_open_error(e.to_string()))),
                }
            }
            #[cfg(not(target_os = "macos"))]
            {
                let _ = idx;
                "{\"ok\":false,\"error\":\"unsupported platform\"}".into()
            }
        }
        "eject_drive" => {
            // Eject (or open the tray) while NO disc is mounted by us: unreadable / foreign / blank
            // discs, failed mounts, or an empty drive. Mounted discs must go through `unmount`
            // so pending changes are synced first.
            let idx = req.get_u64("drive_index").unwrap_or(0) as usize;
            #[cfg(target_os = "macos")]
            {
                {
                    let mut guard = lock_state(state_arc);
                    if guard.shutting_down {
                        return "{\"ok\":false,\"error\":\"Daemon is shutting down\"}".into();
                    }
                    if guard.active.is_some() {
                        return "{\"ok\":false,\"error\":\"光盘已挂载，请使用「弹出」以先同步再弹出\"}".into();
                    }
                    if guard.mount_in_progress {
                        // Abort the in-flight read first; the current SCSI command (and the drive's own
                        // retries) cannot be interrupted, so wait for the attempt to wind down.
                        MOUNT_CANCEL.store(true, Ordering::SeqCst);
                        guard.set_phase("cancelling");
                        guard.log("正在取消读取以弹出光盘…");
                        let deadline = Instant::now() + Duration::from_secs(120);
                        while guard.mount_in_progress && Instant::now() < deadline {
                            guard = sync_cv
                                .wait_timeout(guard, Duration::from_millis(500))
                                .map(|(g, _)| g)
                                .unwrap_or_else(|e| e.into_inner().0);
                        }
                        if guard.mount_in_progress {
                            return "{\"ok\":false,\"error\":\"光驱仍在重试读取当前扇区，暂时无法弹出，请稍后再试\"}".into();
                        }
                        if guard.active.is_some() {
                            return "{\"ok\":false,\"error\":\"光盘刚刚完成挂载，请使用「弹出」以先同步再弹出\"}".into();
                        }
                    }
                    if guard.hardware_ops > 0 {
                        return "{\"ok\":false,\"error\":\"光驱正忙，请稍后再弹出\"}".into();
                    }
                    guard.hardware_ops += 1;
                }
                let _eject_guard = ActiveOpGuard::new(
                    Arc::clone(state_arc),
                    Arc::clone(sync_cv),
                    false,
                    false,
                    true,
                );
                let drives = match list_drives() {
                    Ok(d) => d,
                    Err(e) => {
                        return format!("{{\"ok\":false,\"error\":{}}}", json_escape(&e.to_string()));
                    }
                };
                let Some(d) = drives.get(idx) else {
                    return "{\"ok\":false,\"error\":\"No optical drive found\"}".into();
                };
                let result: Result<(), String> =
                    match MacOpticalTransport::open_drive(d.registry_entry_id, true) {
                        // Direct MMC eject: also unlocks a tray left locked by an earlier failed mount.
                        Ok(mut drv) => drv.eject().map_err(|e| e.to_string()),
                        // macOS still holds the media (its own `udf.util` probe): ask DiskArbitration
                        // to eject; if DA cannot either (it often refuses mid-probe), keep retrying
                        // exclusive access until the probe lets go, then eject directly. We hold
                        // `hardware_ops`, so the auto-mount watcher will not grab the disc meanwhile.
                        Err(open_err) => {
                            let da = match d.bsd_name.as_deref() {
                                Some(bsd) => diskutil_eject(bsd),
                                None => Err("no BSD node".into()),
                            };
                            match da {
                                Ok(()) => Ok(()),
                                Err(da_err) => {
                                    lock_state(state_arc)
                                        .log("macOS 仍在检查光盘，等待检查结束后立即弹出…");
                                    let deadline = Instant::now() + Duration::from_secs(170);
                                    let mut last = friendly_open_error(open_err.to_string());
                                    loop {
                                        if Instant::now() >= deadline {
                                            break Err(format!("{last}（系统弹出: {da_err}）"));
                                        }
                                        thread::sleep(Duration::from_secs(1));
                                        match MacOpticalTransport::open_drive(d.registry_entry_id, true) {
                                            Ok(mut drv) => break drv.eject().map_err(|e| e.to_string()),
                                            Err(e) => last = friendly_open_error(e.to_string()),
                                        }
                                    }
                                }
                            }
                        }
                    };
                let mut guard = lock_state(state_arc);
                match result {
                    Ok(()) => {
                        guard.last_media_sig = None;
                        guard.detected_blank = None;
                        guard.last_error = None;
                        guard.media_note = None;
                        guard.system_busy_since = None;
                        if guard.fast_takeover {
                            macudf_mmc::preclaim_arm(d.registry_entry_id);
                        }
                        if let Some(ref b) = guard.mount_blocker {
                            b.clear_allowlist();
                        }
                        guard.log("已弹出光盘");
                        drop(guard);
                        build_status_for_state(state_arc)
                    }
                    Err(e) => {
                        let msg = format!("弹出失败: {e}");
                        guard.last_error = Some(msg.clone());
                        guard.log(msg.clone());
                        format!("{{\"ok\":false,\"error\":{}}}", json_escape(&msg))
                    }
                }
            }
            #[cfg(not(target_os = "macos"))]
            {
                let _ = idx;
                "{\"ok\":false,\"error\":\"unsupported platform\"}".into()
            }
        }
        "set_fast_takeover" => {
            let enabled = req.get_bool("enabled").unwrap_or(false);
            {
                let mut guard = lock_state(state_arc);
                guard.fast_takeover = enabled;
                guard.log(if enabled {
                    "已开启快速接管新插入的光盘（实验性）"
                } else {
                    "已关闭快速接管新插入的光盘"
                });
            }
            #[cfg(target_os = "macos")]
            {
                macudf_mmc::preclaim_set_enabled(enabled);
                if enabled {
                    if let Ok(drives) = list_drives() {
                        for d in drives.iter().filter(|d| !d.has_media) {
                            macudf_mmc::preclaim_arm(d.registry_entry_id);
                        }
                    }
                }
            }
            build_status_for_state(state_arc)
        }
        "cancel_mount" => {
            let mut guard = lock_state(state_arc);
            if !guard.mount_in_progress || guard.active.is_some() {
                return "{\"ok\":false,\"error\":\"当前没有正在进行的光盘读取\"}".into();
            }
            MOUNT_CANCEL.store(true, Ordering::SeqCst);
            guard.set_phase("cancelling");
            guard.log("用户请求取消读取光盘（光驱完成当前扇区后停止）");
            drop(guard);
            build_status_for_state(state_arc)
        }
        "set_auto_mount" => {
            let enabled = req.get_bool("enabled").unwrap_or(true);
            {
                let mut guard = lock_state(state_arc);
                guard.auto_mount = enabled;
                #[cfg(target_os = "macos")]
                if let Some(ref blocker) = guard.mount_blocker {
                    blocker.set_enabled(enabled);
                    if enabled {
                        blocker.clear_allowlist();
                    }
                }
                guard.log(if enabled {
                    "已开启插盘自动挂载"
                } else {
                    "已关闭插盘自动挂载（系统光盘挂载拦截已暂停）"
                });
            }
            build_status_for_state(state_arc)
        }
        "format" => {
            let idx = req.get_u64("drive_index").unwrap_or(0) as usize;
            let label = req.get_str("label").unwrap_or_else(|| "MACUDF_DISC".into());
            #[cfg(target_os = "macos")]
            {
                let progress = {
                    let mut guard = lock_state(state_arc);
                    if guard.shutting_down {
                        return "{\"ok\":false,\"error\":\"Daemon is shutting down\"}".into();
                    }
                    if guard.active.is_some() || guard.mount_in_progress || guard.hardware_ops > 0 {
                        return "{\"ok\":false,\"error\":\"Unmount active disc before formatting\"}".into();
                    }
                    guard.hardware_ops += 1;
                    Arc::clone(&guard.progress)
                };
                let _hw_guard = ActiveOpGuard::new(
                    Arc::clone(state_arc),
                    Arc::clone(sync_cv),
                    false,
                    false,
                    true,
                );
                let drives = match list_drives() {
                    Ok(d) => d,
                    Err(e) => {
                        return format!("{{\"ok\":false,\"error\":{}}}", json_escape(&e.to_string()));
                    }
                };
                let Some(d) = drives.get(idx) else {
                    return "{\"ok\":false,\"error\":\"Drive index not found\"}".into();
                };
                let mut drv = match MacOpticalTransport::open_drive(d.registry_entry_id, true) {
                    Ok(drv) => drv,
                    Err(e) => {
                        return format!("{{\"ok\":false,\"error\":{}}}", json_escape(&e.to_string()));
                    }
                };
                drv.set_progress(Some(Arc::clone(&progress)));
                let fmt_res = UdfVolume::format_blank(drv, &label);
                progress.clear();
                match fmt_res {
                    Ok(_) => {
                        let mut guard = lock_state(state_arc);
                        guard.last_error = None;
                        guard.detected_blank = None;
                        guard.last_media_sig = None;
                        guard.log(format!("已将空白盘初始化为 UDF 2.01（卷标「{label}」）"));
                        "{\"ok\":true}".into()
                    }
                    Err(e) => {
                        let mut guard = lock_state(state_arc);
                        guard.last_error = Some(e.to_string());
                        guard.log(format!("初始化空白盘失败: {e}"));
                        format!("{{\"ok\":false,\"error\":{}}}", json_escape(&e.to_string()))
                    }
                }
            }
            #[cfg(not(target_os = "macos"))]
            {
                let _ = (idx, label);
                "{\"ok\":false,\"error\":\"unsupported platform\"}".into()
            }
        }
        "mount" | "mount_image" => {
            let backend_str = req.get_str("backend");
            let choice = parse_backend_choice(backend_str.as_deref());
            let auto_sync_secs = req.get_u64("auto_sync_secs").unwrap_or(8);

            let (mount_root, staging_root, progress) = {
                let mut guard = lock_state(state_arc);
                if guard.shutting_down {
                    return "{\"ok\":false,\"error\":\"Daemon is shutting down\"}".into();
                }
                if guard.active.is_some() || guard.mount_in_progress || guard.hardware_ops > 0 {
                    return "{\"ok\":false,\"error\":\"A disc is already mounted or busy\"}".into();
                }
                guard.mount_in_progress = true;
                guard.media_note = None;
                guard.set_phase("checking");
                (
                    guard.mount_root.clone(),
                    guard.staging_root.clone(),
                    Arc::clone(&guard.progress),
                )
            };

            let _mount_guard = MountInProgressGuard {
                state: Arc::clone(state_arc),
                cv: Arc::clone(sync_cv),
            };

            let open_res: Result<(AnyDevice, String, String, Option<u64>), String> =
                if cmd == "mount_image" {
                    let path = match req.get_str("image_path") {
                        Some(p) => PathBuf::from(p),
                        None => return "{\"ok\":false,\"error\":\"missing image_path\"}".into(),
                    };
                    let media = req.get_str("media").unwrap_or_else(|| "dvdr".into());
                    let (kind, cap) = if media == "cdr" {
                        (MockMediaKind::CdR { linking_gap: false }, CDR_700M_SECTORS)
                    } else {
                        (MockMediaKind::DvdR { ecc_pad: true }, DVDR_4G7_SECTORS)
                    };
                    MockOpticalDevice::open_file(&path, kind, cap)
                        .map(|m| {
                            let prof = kind.profile().to_string();
                            (
                                AnyDevice::Mock(m),
                                format!("Mock Image ({})", path.display()),
                                prof,
                                None,
                            )
                        })
                        .map_err(|e| e.to_string())
                } else {
                    #[cfg(target_os = "macos")]
                    {
                        let idx = req.get_u64("drive_index").unwrap_or(0) as usize;
                        let drives = match list_drives() {
                            Ok(d) => d,
                            Err(e) => {
                                return format!(
                                    "{{\"ok\":false,\"error\":{}}}",
                                    json_escape(&e.to_string())
                                );
                            }
                        };
                        let Some(d) = drives.get(idx) else {
                            return "{\"ok\":false,\"error\":\"Optical drive not found\"}".into();
                        };
                        let name = format!("{} {}", d.vendor, d.product).trim().to_string();
                        match MacOpticalTransport::open_drive(d.registry_entry_id, true) {
                            Ok(mut drv) => {
                                let prof = drv
                                    .get_configuration()
                                    .map(|c| c.current_profile.to_string())
                                    .unwrap_or_else(|_| "Optical".into());
                                Ok((
                                    AnyDevice::Physical(drv),
                                    if name.is_empty() {
                                        "Optical Drive".into()
                                    } else {
                                        name
                                    },
                                    prof,
                                    Some(d.registry_entry_id),
                                ))
                            }
                            Err(e) => Err(e.to_string()),
                        }
                    }
                    #[cfg(not(target_os = "macos"))]
                    {
                        Err("Physical drive mount only supported on macOS".into())
                    }
                };

            let (mut dev, drive_name, media_profile, physical_entry_id) = match open_res {
                Ok(v) => v,
                Err(e) => {
                    let e = friendly_open_error(e);
                    let mut guard = lock_state(state_arc);
                    guard.last_error = Some(e.clone());
                    guard.log(format!("打开光驱失败: {e}"));
                    return format!("{{\"ok\":false,\"error\":{}}}", json_escape(&e));
                }
            };
            dev.set_progress(Some(progress));

            lock_state(state_arc).set_phase("reading");
            let vol = match UdfVolume::open(dev) {
                Ok(v) if !mount_cancelled() => v,
                Ok(_) => {
                    let mut guard = lock_state(state_arc);
                    let msg = "已取消读取光盘。可点击「挂载」重试，或直接弹出。";
                    guard.media_note = Some(MediaNote { kind: "cancelled", message: msg.into() });
                    guard.log("已取消读取光盘");
                    return format!("{{\"ok\":false,\"error\":{}}}", json_escape(msg));
                }
                Err(e) => {
                    let mut guard = lock_state(state_arc);
                    if mount_cancelled() {
                        let msg = "已取消读取光盘。可点击「挂载」重试，或直接弹出。";
                        guard.media_note =
                            Some(MediaNote { kind: "cancelled", message: msg.into() });
                        guard.log("已取消读取光盘");
                        return format!("{{\"ok\":false,\"error\":{}}}", json_escape(msg));
                    }
                    let msg = if matches!(e, macudf_udf::UdfError::Mmc(_)) {
                        format!("光盘读取失败，可能存在无法读取的扇区或光驱异常（{e}）")
                    } else {
                        format!("这不是 MacUDF 可写入的 UDF 光盘（{e}）")
                    };
                    guard.media_note = Some(MediaNote {
                        kind: if matches!(e, macudf_udf::UdfError::Mmc(_)) {
                            "read_error"
                        } else {
                            "foreign"
                        },
                        message: msg.clone(),
                    });
                    guard.last_error = Some(msg.clone());
                    guard.log(format!("读取光盘卷结构失败: {e}"));
                    return format!("{{\"ok\":false,\"error\":{}}}", json_escape(&msg));
                }
            };

            let mut overlay = match OverlayFs::open_persistent(vol, &staging_root) {
                Ok(o) => o,
                Err(e) => {
                    let mut guard = lock_state(state_arc);
                    guard.last_error = Some(e.to_string());
                    return format!("{{\"ok\":false,\"error\":{}}}", json_escape(&e.to_string()));
                }
            };
            if physical_entry_id.is_some() {
                overlay.set_prevent_medium_removal(true);
            }
            let recovered_vat = overlay.volume_info().recovered_from_interrupted_burn;
            let recovered_pending = overlay.recovered_pending_count();
            let journal_mismatch = overlay.journal_mismatch();
            let label = overlay.volume_info().label.clone();
            let initial_snapshot = CachedMountSnapshot::from_overlay(&overlay);
            let mp = pick_fresh_mountpoint(&mount_root, &label);
            let fs_arc = Arc::new(Mutex::new(overlay));

            lock_state(state_arc).set_phase("mounting");
            match MountedVolume::mount(Arc::clone(&fs_arc), &mp, &label, choice) {
                Ok(mounted) => {
                    let backend_desc = mounted.backend().to_string();
                    let fb = mounted.fallback_reason().map(|s| s.to_string());
                    {
                        let mut guard = lock_state(state_arc);
                        if guard.active.is_some() || guard.shutting_down {
                            let mut m = mounted;
                            let _ = m.unmount();
                            return "{\"ok\":false,\"error\":\"Another disc became mounted concurrently or daemon is shutting down\"}".into();
                        }
                        guard.last_error = None;
                        guard.detected_blank = None;
                        guard.media_note = None;
                        guard.log(format!(
                            "已挂载「{}」（{}）-> {}{}",
                            label,
                            backend_label_zh(&backend_desc),
                            mp.display(),
                            fb.as_deref()
                                .map(|r| format!("（macFUSE 未能挂载，已改用内置 NFSv3：{r}）"))
                                .unwrap_or_default()
                        ));
                        if recovered_vat {
                            guard.log("警告：检测到上次刻录中断，已回滚到上一个完整 VAT 快照并以只读模式挂载以保护数据");
                        }
                        if journal_mismatch {
                            guard.log("警告：检测到残留暂存清单与光盘 VAT 状态不一致（可能已在其他设备修改），已保留原暂存文件且未自动恢复");
                        }
                        if recovered_pending > 0 {
                            guard.log(format!(
                                "已从上次未完成会话恢复 {recovered_pending} 项待刻录变更（已暂停自动同步，请确认后点击立即同步）"
                            ));
                        }
                        guard.active = Some(ActiveMountState {
                            mounted,
                            drive_name,
                            media_profile,
                            physical_entry_id,
                            disconnect_warned: false,
                            auto_sync_secs,
                            auto_sync_failures: 0,
                            auto_sync_next_retry: None,
                            auto_sync_paused: false,
                            is_syncing: false,
                            is_unmounting: false,
                            cached_snapshot: initial_snapshot,
                        });
                    }
                    build_status_for_state(state_arc)
                }
                Err(e) => {
                    // Unlock the tray and release exclusive SCSI access before reporting failure.
                    if let Ok(mut fsg) = fs_arc.lock() {
                        fsg.set_prevent_medium_removal(false);
                    }
                    drop(fs_arc);
                    let mut guard = lock_state(state_arc);
                    guard.media_note = Some(MediaNote {
                        kind: "mount_error",
                        message: format!("光盘已读取，但挂载失败：{e}"),
                    });
                    guard.last_error = Some(e.to_string());
                    guard.log(format!("挂载失败: {e}"));
                    format!("{{\"ok\":false,\"error\":{}}}", json_escape(&e.to_string()))
                }
            }
        }
        "sync" => {
            let confirm_recovery = req.get_bool("confirm_recovery").unwrap_or(false);
            let fs_arc = {
                let mut guard = lock_state(state_arc);
                if guard.shutting_down {
                    return "{\"ok\":false,\"error\":\"Daemon is shutting down\"}".into();
                }
                let Some(ref mut act) = guard.active else {
                    return "{\"ok\":false,\"error\":\"No mounted disc\"}".into();
                };
                if act.is_syncing || act.is_unmounting {
                    return "{\"ok\":false,\"error\":\"同步或卸载正在进行中，请稍候\"}".into();
                }
                act.is_syncing = true;
                act.auto_sync_failures = 0;
                act.auto_sync_next_retry = None;
                act.auto_sync_paused = false;
                let fs_arc = Arc::clone(act.mounted.fs());
                guard.hardware_ops += 1;
                fs_arc
            };
            let op_guard = ActiveOpGuard::new(
                Arc::clone(state_arc),
                Arc::clone(sync_cv),
                true,
                false,
                true,
            );
            let sync_res = run_lock_free_sync(&fs_arc, confirm_recovery);
            drop(op_guard);

            match sync_res {
                Ok(rep) => {
                    {
                        let mut guard = lock_state(state_arc);
                        guard.last_error = None;
                        if rep.ops_committed > 0 {
                            guard.log(format!(
                                "已刻录 {} 项变更（{}），VAT 位于扇区 {:?}，下一可写扇区 {}",
                                rep.ops_committed,
                                human_bytes(rep.bytes_written as u64),
                                rep.new_vat_lba,
                                rep.new_nwa
                            ));
                        } else {
                            guard.log("光盘已是最新，无需刻录");
                        }
                    }
                    build_status_for_state(state_arc)
                }
                Err(e) => {
                    let mut guard = lock_state(state_arc);
                    guard.last_error = Some(e.clone());
                    guard.log(format!("刻录同步失败: {e}"));
                    format!("{{\"ok\":false,\"error\":{}}}", json_escape(&e))
                }
            }
        }
        "set_auto_sync" => {
            let secs = req.get_u64("secs").unwrap_or(0);
            {
                let mut guard = lock_state(state_arc);
                if let Some(ref mut act) = guard.active {
                    act.auto_sync_secs = secs;
                    act.auto_sync_failures = 0;
                    act.auto_sync_next_retry = None;
                    act.auto_sync_paused = false;
                    guard.log(if secs == 0 {
                        "自动刻录已设为仅手动".into()
                    } else {
                        format!("自动刻录间隔已设为停止写入 {secs} 秒后")
                    });
                }
            }
            build_status_for_state(state_arc)
        }
        "export_staging" => {
            let Some(dest_dir) = req.get_str("dest_dir") else {
                return "{\"ok\":false,\"error\":\"missing dest_dir\"}".into();
            };
            let dest_path = PathBuf::from(&dest_dir);
            let (fs_arc, mountpoint) = {
                let guard = lock_state(state_arc);
                if guard.shutting_down {
                    return "{\"ok\":false,\"error\":\"Daemon is shutting down\"}".into();
                }
                let Some(ref act) = guard.active else {
                    return "{\"ok\":false,\"error\":\"No mounted disc\"}".into();
                };
                (
                    Arc::clone(act.mounted.fs()),
                    act.mounted.mountpoint().to_path_buf(),
                )
            };
            // Snapshot export file plan under brief lock, then copy COMPLETELY LOCK-FREE
            // (prevents self-deadlock if user picked a path inside the mountpoint, and keeps
            // Finder responsive while copying multi-GB staged files!).
            let (plan, staging_dir) = match fs_arc.lock() {
                Ok(g) => (g.plan_staging_export(), g.staging_dir().to_path_buf()),
                Err(_) => return "{\"ok\":false,\"error\":\"文件系统锁异常\"}".into(),
            };
            if is_path_inside_or_equal(&dest_path, &mountpoint) {
                return "{\"ok\":false,\"error\":\"不能将暂存文件导出到当前光盘挂载点内，请选择 Mac 本地文件夹\"}".into();
            }
            if is_path_inside_or_equal(&dest_path, &staging_dir) {
                return "{\"ok\":false,\"error\":\"不能导出到暂存目录自身，请选择其他本地文件夹\"}".into();
            }
            match execute_staging_export(&plan, &dest_path) {
                Ok(report) => {
                    let mut guard = lock_state(state_arc);
                    if report.exported == 0 && report.failed > 0 {
                        let detail = report.errors.join("; ");
                        let msg = format!(
                            "导出暂存文件失败（{} 项失败）：{detail}",
                            report.failed
                        );
                        guard.last_error = Some(msg.clone());
                        guard.log(msg.clone());
                        format!(
                            "{{\"ok\":false,\"exported_count\":0,\"skipped_count\":{},\"failed_count\":{},\"error\":{}}}",
                            report.skipped,
                            report.failed,
                            json_escape(&msg)
                        )
                    } else if report.failed > 0 {
                        let detail = report.errors.join("; ");
                        let warn = format!(
                            "已导出 {} 个未刻录文件，但有 {} 个文件导出失败（{detail}）",
                            report.exported, report.failed
                        );
                        guard.last_error = Some(warn.clone());
                        guard.log(warn.clone());
                        format!(
                            "{{\"ok\":true,\"exported_count\":{},\"skipped_count\":{},\"failed_count\":{},\"warning\":{}}}",
                            report.exported,
                            report.skipped,
                            report.failed,
                            json_escape(&warn)
                        )
                    } else {
                        guard.last_error = None;
                        if report.skipped > 0 {
                            guard.log(format!(
                                "已导出 {} 个未刻录暂存文件至 {dest_dir}（另有 {} 个文件已随同步刻录并跳过）",
                                report.exported, report.skipped
                            ));
                        } else {
                            guard.log(format!(
                                "已导出 {} 个未刻录暂存文件至 {dest_dir}",
                                report.exported
                            ));
                        }
                        format!(
                            "{{\"ok\":true,\"exported_count\":{},\"skipped_count\":{},\"failed_count\":0}}",
                            report.exported, report.skipped
                        )
                    }
                }
                Err(e) => {
                    let mut guard = lock_state(state_arc);
                    guard.last_error = Some(e.to_string());
                    guard.log(format!("导出暂存文件失败: {e}"));
                    format!("{{\"ok\":false,\"error\":{}}}", json_escape(&e.to_string()))
                }
            }
        }
        "discard_staging" => {
            let scope = req.get_str("scope").unwrap_or_else(|| "recovered".into());
            let fs_arc = {
                let guard = lock_state(state_arc);
                if guard.shutting_down {
                    return "{\"ok\":false,\"error\":\"Daemon is shutting down\"}".into();
                }
                let Some(ref act) = guard.active else {
                    return "{\"ok\":false,\"error\":\"No mounted disc\"}".into();
                };
                if act.is_syncing || act.is_unmounting {
                    return "{\"ok\":false,\"error\":\"同步或卸载正在进行中，请稍候\"}".into();
                }
                Arc::clone(act.mounted.fs())
            };
            let res = fs_arc
                .lock()
                .map_err(|_| "文件系统锁异常".to_string())
                .and_then(|mut g| {
                    if scope == "preserved" {
                        g.discard_preserved_archives()
                            .map(|_| ())
                            .map_err(|e| e.to_string())
                    } else {
                        g.discard_pending_and_preserved().map_err(|e| e.to_string())
                    }
                });
            match res {
                Ok(()) => {
                    {
                        let mut guard = lock_state(state_arc);
                        guard.last_error = None;
                        guard.log(if scope == "preserved" {
                            "已清理保留的历史未刻录暂存归档"
                        } else {
                            "已放弃上次中断会话恢复的待刻录变更"
                        });
                    }
                    build_status_for_state(state_arc)
                }
                Err(e) => {
                    let mut guard = lock_state(state_arc);
                    guard.last_error = Some(e.clone());
                    format!("{{\"ok\":false,\"error\":{}}}", json_escape(&e))
                }
            }
        }
        "repair_vat" => {
            let fs_arc = {
                let mut guard = lock_state(state_arc);
                if guard.shutting_down {
                    return "{\"ok\":false,\"error\":\"Daemon is shutting down\"}".into();
                }
                let Some(ref mut act) = guard.active else {
                    return "{\"ok\":false,\"error\":\"No mounted disc\"}".into();
                };
                if act.is_syncing || act.is_unmounting {
                    return "{\"ok\":false,\"error\":\"同步或卸载正在进行中，请稍候\"}".into();
                }
                act.is_syncing = true;
                let fs_arc = Arc::clone(act.mounted.fs());
                guard.hardware_ops += 1;
                fs_arc
            };
            let op_guard = ActiveOpGuard::new(
                Arc::clone(state_arc),
                Arc::clone(sync_cv),
                true,
                false,
                true,
            );
            let res = run_lock_free_repair_vat(&fs_arc);
            drop(op_guard);
            match res {
                Ok(vi) => {
                    {
                        let mut guard = lock_state(state_arc);
                        guard.last_error = None;
                        guard.log(format!(
                            "已在 NWA 补写修复 VAT（新 VAT LBA {:?}），光盘已恢复读写",
                            vi.vat_icb_lba
                        ));
                    }
                    build_status_for_state(state_arc)
                }
                Err(e) => {
                    let mut guard = lock_state(state_arc);
                    guard.last_error = Some(e.clone());
                    guard.log(format!("修复 VAT 失败: {e}"));
                    format!("{{\"ok\":false,\"error\":{}}}", json_escape(&e))
                }
            }
        }
        "unmount" => {
            let sync_first = req.get_bool("sync_first").unwrap_or(true);
            let close_session = req.get_bool("close_session").unwrap_or(false);
            let finalize = req.get_bool("finalize").unwrap_or(false);
            let eject = req.get_bool("eject").unwrap_or(false);

            let (fs_arc, progress) = {
                let mut guard = lock_state(state_arc);
                if guard.shutting_down {
                    return "{\"ok\":false,\"error\":\"Daemon is shutting down\"}".into();
                }
                let Some(ref mut act) = guard.active else {
                    return "{\"ok\":true}".into();
                };
                if act.is_syncing || act.is_unmounting {
                    return "{\"ok\":false,\"error\":\"当前正在刻录同步或卸载中，请等待完成后再弹出\"}".into();
                }
                act.is_unmounting = true;
                if sync_first {
                    act.is_syncing = true;
                }
                let fs_arc = Arc::clone(act.mounted.fs());
                guard.hardware_ops += 1;
                (fs_arc, Arc::clone(&guard.progress))
            };
            let _op_guard = ActiveOpGuard::new(
                Arc::clone(state_arc),
                Arc::clone(sync_cv),
                sync_first,
                true,
                true,
            );

            // Step 1: Under ONE atomic OverlayFs lock, check recovery-confirm barrier + active
            // writes AND freeze draining (eliminates TOCTOU between check and set_draining).
            // When `sync_first == false` (forced unmount escape hatch), ALWAYS recover from a
            // poisoned mutex via `into_inner()` so forced unmount can never be blocked!
            if let Err(msg) = prepare_unmount_drain(&fs_arc, sync_first) {
                let mut guard = lock_state(state_arc);
                guard.last_error = Some(msg.into());
                guard.log(msg);
                return format!("{{\"ok\":false,\"error\":{}}}", json_escape(msg));
            }

            let mut late_write_warn: Option<&'static str> = None;
            if sync_first {
                // Brief settle window to catch any write that raced into the freeze boundary
                thread::sleep(Duration::from_millis(60));
                let raced = fs_arc
                    .lock()
                    .map(|mut g| g.take_drain_write_rejected())
                    .unwrap_or(false);
                if raced {
                    if let Ok(mut fsg) = fs_arc.lock() {
                        fsg.set_draining(false);
                    }
                    let msg = "检测到拷贝写入仍在进行，已暂停弹出以防写入不完整文件，请稍后重试";
                    let mut guard = lock_state(state_arc);
                    guard.last_error = Some(msg.into());
                    guard.log(msg);
                    return format!("{{\"ok\":false,\"error\":{}}}", json_escape(msg));
                }

                progress.set_phase("正在同步缓存到光盘...");
                let sync_res = run_lock_free_sync(&fs_arc, false);
                if let Err(e) = sync_res {
                    if let Ok(mut fsg) = fs_arc.lock() {
                        fsg.set_draining(false);
                    }
                    progress.clear();
                    let err_msg = format!("同步到光盘失败，已中止卸载以保护未刻录数据：{e}");
                    let mut guard = lock_state(state_arc);
                    guard.last_error = Some(err_msg.clone());
                    guard.log(err_msg.clone());
                    return format!("{{\"ok\":false,\"error\":{}}}", json_escape(&err_msg));
                }
                if fs_arc
                    .lock()
                    .map(|mut g| g.take_drain_write_rejected())
                    .unwrap_or(false)
                {
                    late_write_warn = Some(
                        "卸载刻录期间拦截到外部写入请求，请核对最后拷贝的文件是否完整",
                    );
                }
            }

            // Step 2: Data is committed cleanly (or user explicitly requested force-unmount).
            // Take `active`, unmount VFS, release tray lock, close/eject.
            let active = {
                let mut guard = lock_state(state_arc);
                guard.active.take()
            };
            let Some(mut act) = active else {
                progress.clear();
                return "{\"ok\":true}".into();
            };

            progress.set_phase("正在卸载挂载点...");
            let unmount_warn = act.mounted.unmount().err().map(|e| e.to_string());

            let mut err_out = None;
            {
                // Always recover via `lock_fs_recover_poisoned` (even when `sync_first == true`)
                // so a panic during sync never leaves the physical tray locked!
                let (mut fsg, poisoned) = lock_fs_recover_poisoned(&fs_arc);
                fsg.set_prevent_medium_removal(false);
                // Do NOT physically eject or close session if the VFS mountpoint failed to detach,
                // and NEVER issue close_session/finalize on a poisoned volume!
                let allow_close = !poisoned && close_session;
                let allow_finalize = !poisoned && finalize;
                if unmount_warn.is_none() && (allow_close || allow_finalize || eject) {
                    progress.set_phase(if allow_close {
                        "正在关闭会话并弹出光盘..."
                    } else {
                        "正在弹出光盘..."
                    });
                    if let Err(e) = fsg.finish_eject(allow_close, allow_finalize, eject) {
                        err_out = Some(e.to_string());
                    }
                }
            }
            drop(act);
            progress.clear();

            {
                let mut guard = lock_state(state_arc);
                if eject && unmount_warn.is_none() {
                    guard.last_media_sig = None;
                    guard.detected_blank = None;
                    #[cfg(target_os = "macos")]
                    if let Some(ref blocker) = guard.mount_blocker {
                        blocker.clear_allowlist();
                    }
                }
                if let Some(e) = err_out {
                    guard.last_error = Some(e.clone());
                    guard.log(format!(
                        "数据已安全写入，但弹出/关闭会话时出现警告: {e}"
                    ));
                    return format!("{{\"ok\":false,\"error\":{}}}", json_escape(&e));
                }
                if let Some(uw) = unmount_warn {
                    let msg = if sync_first {
                        format!("数据已同步至光盘，但卸载挂载点失败（已取消弹仓）：{uw}")
                    } else {
                        format!("已跳过同步，但卸载挂载点失败（本机暂存文件已保留）：{uw}")
                    };
                    guard.last_error = Some(msg.clone());
                    guard.log(msg);
                } else if let Some(lw) = late_write_warn {
                    guard.last_error = Some(lw.into());
                    guard.log(lw);
                } else {
                    guard.last_error = None;
                    guard.log(if sync_first {
                        format!(
                            "已安全{}{}",
                            if eject { "弹出光盘" } else { "卸载光盘" },
                            if close_session { "（已关闭会话）" } else { "" }
                        )
                    } else {
                        "已强制卸载（跳过同步，未刻录的暂存文件已保留在本机目录）".into()
                    });
                }
            }
            build_status_for_state(state_arc)
        }
        "shutdown" => {
            let force = req.get_bool("force").unwrap_or(false);
            match graceful_shutdown_active(state_arc, sync_cv, shutdown_flag, false, force) {
                Ok(()) => "{\"ok\":true}".into(),
                Err(msg) => format!("{{\"ok\":false,\"error\":{}}}", json_escape(&msg)),
            }
        }
        _ => format!(
            "{{\"ok\":false,\"error\":{}}}",
            json_escape(&format!("Unknown command: {cmd}"))
        ),
    }
}

/// Read one newline-delimited UTF-8 line capped at `max_bytes` so a misbehaving local client
/// cannot OOM the daemon with an unbounded line.
fn read_bounded_line<R: BufRead>(reader: &mut R, max_bytes: usize) -> std::io::Result<Option<String>> {
    let mut buf = Vec::new();
    let mut limited = reader.take((max_bytes + 1) as u64);
    let n = limited.read_until(b'\n', &mut buf)?;
    if n == 0 {
        return Ok(None);
    }
    if buf.len() > max_bytes {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "IPC request line exceeds maximum allowed length",
        ));
    }
    let s = String::from_utf8(buf)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    Ok(Some(s))
}

fn handle_client(
    stream: UnixStream,
    state_arc: Arc<Mutex<DaemonState>>,
    sync_cv: Arc<Condvar>,
    shutdown_flag: Arc<AtomicBool>,
    active_clients: Arc<AtomicUsize>,
) {
    struct ClientDrop(Arc<AtomicUsize>);
    impl Drop for ClientDrop {
        fn drop(&mut self) {
            self.0.fetch_sub(1, Ordering::SeqCst);
        }
    }
    let _guard = ClientDrop(active_clients);

    // On macOS/BSD, accept() inherits O_NONBLOCK from the non-blocking UnixListener.
    // Restore blocking mode so read/write timeouts take effect and the post-reply loop
    // does not immediately fail with EAGAIN (which would append a spurious error JSON line
    // right behind the real response on the same socket!).
    let _ = stream.set_nonblocking(false);
    let _ = stream.set_read_timeout(Some(Duration::from_secs(30)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(30)));
    let mut writer = match stream.try_clone() {
        Ok(s) => s,
        Err(_) => return,
    };
    let mut reader = BufReader::new(stream);
    loop {
        let line = match read_bounded_line(&mut reader, MAX_IPC_LINE_BYTES) {
            Ok(Some(l)) => l,
            Ok(None) => break,
            Err(e) if e.kind() == std::io::ErrorKind::InvalidData => {
                let _ = writeln!(writer, "{{\"ok\":false,\"error\":\"IPC request too large or invalid\"}}");
                break;
            }
            Err(_) => break,
        };
        if line.trim().is_empty() {
            continue;
        }
        let resp = match catch_unwind(AssertUnwindSafe(|| {
            handle_command(&line, &state_arc, &sync_cv, &shutdown_flag)
        })) {
            Ok(r) => r,
            Err(_) => {
                let mut g = lock_state(&state_arc);
                g.last_error = Some("后台引擎处理请求时发生内部异常，已拦截保护状态".into());
                g.log("严重：处理请求时发生内部异常，已自动恢复");
                "{\"ok\":false,\"error\":\"Internal daemon error (recovered safely)\"}".into()
            }
        };
        if writeln!(writer, "{resp}").is_err() {
            break;
        }
        let _ = writer.flush();
        if shutdown_flag.load(Ordering::Relaxed) {
            break;
        }
    }
}

fn cleanup_empty_stale_mountpoints(mount_root: &Path) {
    let Ok(rd) = fs::read_dir(mount_root) else {
        return;
    };
    for entry in rd.flatten() {
        let name = entry.file_name();
        let name_s = name.to_string_lossy();
        if name_s.starts_with('.') || name_s.starts_with("Icon") {
            continue;
        }
        let path = entry.path();
        if !macudf_mount::is_mountpoint_present(&path) {
            // `remove_dir` only removes completely empty directories; files or non-empty dirs are untouched.
            let _ = fs::remove_dir(&path);
        }
    }
}

pub fn run_daemon(socket_path: &Path, mount_root: &Path) -> Result<(), Box<dyn std::error::Error>> {
    fs::create_dir_all(mount_root)?;
    if let Some(parent) = socket_path.parent() {
        fs::create_dir_all(parent)?;
        if parent != Path::new("/tmp") && parent != Path::new("/private/tmp") {
            let _ = fs::set_permissions(parent, fs::Permissions::from_mode(0o700));
        }
    }

    // Single-instance flock MUST succeed BEFORE removing any existing socket file!
    let _instance_lock = acquire_daemon_lock(socket_path)?;
    install_daemon_signal_handlers();
    cleanup_empty_stale_mountpoints(mount_root);

    let _ = fs::remove_file(socket_path);
    let listener = UnixListener::bind(socket_path)?;
    let _ = fs::set_permissions(socket_path, fs::Permissions::from_mode(0o600));
    listener.set_nonblocking(true)?;

    #[cfg(target_os = "macos")]
    let mount_blocker = OpticalMountBlocker::start().map(Arc::new);

    let staging_root = default_staging_root();
    let shutdown = Arc::new(AtomicBool::new(false));
    let sync_cv = Arc::new(Condvar::new());
    let mut init_state = DaemonState {
        mount_root: mount_root.to_path_buf(),
        staging_root,
        active: None,
        mount_in_progress: false,
        shutting_down: false,
        shutdown_pending: 0,
        hardware_ops: 0,
        auto_mount: true,
        last_media_sig: None,
        detected_blank: None,
        progress: BurnProgress::new(),
        #[cfg(target_os = "macos")]
        mount_blocker,
        logs: VecDeque::new(),
        last_error: None,
        mount_phase: None,
        mount_phase_since: None,
        system_busy_since: None,
        media_note: None,
        fast_takeover: false,
        preclaim_handback: None,
    };
    init_state.log(format!(
        "后台引擎已启动（{}；macFUSE 5 {}）",
        socket_path.display(),
        if MountedVolume::<AnyDevice>::is_macfuse5_installed() { "可用" } else { "不可用" }
    ));
    let state_arc = Arc::new(Mutex::new(init_state));

    let state_sync = Arc::clone(&state_arc);
    let sync_cv_bg = Arc::clone(&sync_cv);
    let shutdown_sync = Arc::clone(&shutdown);
    let sync_thread = thread::Builder::new()
        .name("macudf-autosync".into())
        .spawn(move || {
            let mut tick: u64 = 0;
            while !shutdown_sync.load(Ordering::Relaxed) && !DAEMON_SIGNAL_STOP.load(Ordering::Relaxed) {
                thread::sleep(Duration::from_secs(1));
                tick += 1;

                let tick_res = catch_unwind(AssertUnwindSafe(|| {
                    // 0. Detect external unmount (e.g. user clicked ⏏ in Finder's sidebar on a
                    //    macFUSE local FSKit volume): flush pending staged writes safely, clean up
                    //    the FUSE session, unlock the tray, and physically eject the disc.
                    let ext_unmount = {
                        let mut guard = lock_state(&state_sync);
                        if !guard.shutting_down {
                            if let Some(ref mut act) = guard.active {
                                if !act.is_syncing
                                    && !act.is_unmounting
                                    && act.mounted.is_externally_unmounted()
                                {
                                    act.is_unmounting = true;
                                    act.is_syncing = true;
                                    let fs_arc = Arc::clone(act.mounted.fs());
                                    let physical_id = act.physical_entry_id;
                                    let progress = Arc::clone(&guard.progress);
                                    guard.hardware_ops += 1;
                                    Some((fs_arc, physical_id, progress))
                                } else {
                                    None
                                }
                            } else {
                                None
                            }
                        } else {
                            None
                        }
                    };
                    if let Some((fs_arc, physical_id, progress)) = ext_unmount {
                        let _op_guard = ActiveOpGuard::new(
                            Arc::clone(&state_sync),
                            Arc::clone(&sync_cv_bg),
                            true,
                            true,
                            true,
                        );
                        lock_state(&state_sync)
                            .log("检测到访达推出光盘，正在检查待刻录变更并安全弹出…");

                        let mut sync_warn: Option<String> = None;
                        let mut skip_eject = false;
                        let (poisoned, awaiting_confirm, has_dirty) = {
                            let (mut fsg, poisoned) = lock_fs_recover_poisoned(&fs_arc);
                            if poisoned {
                                fsg.set_draining(true);
                                (true, false, false)
                            } else {
                                let awaiting = fsg.is_awaiting_recovery_confirm();
                                let dirty = fsg.pending_summary().is_dirty();
                                fsg.set_draining(true);
                                (false, awaiting, dirty)
                            }
                        };

                        if poisoned {
                            skip_eject = true;
                            sync_warn = Some(
                                "访达已卸载光盘，但文件系统状态异常，未刻录的暂存文件已保留在本机目录。"
                                    .into(),
                            );
                        } else if awaiting_confirm {
                            skip_eject = true;
                            sync_warn = Some(
                                "访达已卸载光盘，但存在尚未确认的恢复变更（未自动刻录，已保留在本机暂存区）；重新挂载后可确认刻录或导出。"
                                    .into(),
                            );
                        } else if has_dirty {
                            progress.set_phase("访达已推出光盘，正在同步待刻录变更到光盘...");
                            match run_lock_free_sync(&fs_arc, false) {
                                Ok(rep) => {
                                    if rep.ops_committed > 0 {
                                        lock_state(&state_sync).log(format!(
                                            "访达推出前已自动刻录 {} 项变更（{}），VAT 位于扇区 {:?}",
                                            rep.ops_committed,
                                            human_bytes(rep.bytes_written as u64),
                                            rep.new_vat_lba
                                        ));
                                    }
                                }
                                Err(e) => {
                                    skip_eject = true;
                                    sync_warn = Some(format!(
                                        "访达推出时同步刻录失败，未刻录的暂存文件已安全保留在本机目录：{e}"
                                    ));
                                }
                            }
                        }

                        let active = {
                            let mut guard = lock_state(&state_sync);
                            guard.active.take()
                        };
                        if let Some(mut act) = active {
                            let _ = act.mounted.unmount();
                            let mut eject_err: Option<String> = None;
                            {
                                let (mut fsg, poisoned_now) = lock_fs_recover_poisoned(&fs_arc);
                                fsg.set_prevent_medium_removal(false);
                                if !skip_eject && !poisoned_now {
                                    progress.set_phase("正在弹出光盘...");
                                    if let Err(e) = fsg.finish_eject(false, false, true) {
                                        eject_err = Some(e.to_string());
                                    }
                                }
                            }
                            drop(act);
                            progress.clear();

                            let mut guard = lock_state(&state_sync);
                            if let Some(msg) = sync_warn {
                                guard.last_error = Some(msg.clone());
                                guard.log(msg);
                            } else if let Some(e) = eject_err {
                                let msg = format!("数据已安全写入，但弹出光盘时出现警告: {e}");
                                guard.last_error = Some(msg.clone());
                                guard.log(msg);
                            } else {
                                guard.last_media_sig = None;
                                guard.detected_blank = None;
                                guard.media_note = None;
                                guard.system_busy_since = None;
                                guard.last_error = None;
                                #[cfg(target_os = "macos")]
                                {
                                    if guard.fast_takeover {
                                        if let Some(drive_id) = physical_id {
                                            macudf_mmc::preclaim_arm(drive_id);
                                        }
                                    }
                                    if let Some(ref blocker) = guard.mount_blocker {
                                        blocker.clear_allowlist();
                                    }
                                }
                                guard.log("已通过访达安全弹出光盘");
                            }
                        } else {
                            progress.clear();
                        }
                        return;
                    }

                    // 1. Flush debounced persistent journal & run idle auto-sync with exponential backoff
                    let should_sync = {
                        let mut guard = lock_state(&state_sync);
                        let candidate = if guard.shutting_down {
                            None
                        } else if let Some(ref mut act) = guard.active {
                            if !act.is_syncing && !act.is_unmounting {
                                if let Ok(mut fs_g) = act.mounted.fs().try_lock() {
                                    fs_g.flush_journal_if_dirty();
                                    let backoff_ok = !act.disconnect_warned
                                        && !act.auto_sync_paused
                                        && act
                                            .auto_sync_next_retry
                                            .is_none_or(|t| Instant::now() >= t);
                                    let ready = act.auto_sync_secs > 0
                                        && backoff_ok
                                        && !fs_g.is_awaiting_recovery_confirm()
                                        && {
                                            let pending = fs_g.pending_summary();
                                            pending.is_dirty()
                                                && pending
                                                    .last_write_age_secs
                                                    .is_some_and(|age| age >= act.auto_sync_secs)
                                        };
                                    if ready {
                                        act.is_syncing = true;
                                        Some(Arc::clone(act.mounted.fs()))
                                    } else {
                                        None
                                    }
                                } else {
                                    None
                                }
                            } else {
                                None
                            }
                        } else {
                            None
                        };
                        if candidate.is_some() {
                            guard.hardware_ops += 1;
                        }
                        candidate
                    };
                    if let Some(fs_arc) = should_sync {
                        let op_guard = ActiveOpGuard::new(
                            Arc::clone(&state_sync),
                            Arc::clone(&sync_cv_bg),
                            true,
                            false,
                            true,
                        );
                        let res = run_lock_free_sync(&fs_arc, false);
                        drop(op_guard);

                        let mut guard = lock_state(&state_sync);
                        match res {
                            Ok(rep) => {
                                if let Some(ref mut act) = guard.active {
                                    act.auto_sync_failures = 0;
                                    act.auto_sync_next_retry = None;
                                    act.auto_sync_paused = false;
                                }
                                if rep.ops_committed > 0 {
                                    guard.last_error = None;
                                    guard.log(format!(
                                        "自动刻录 {} 项变更（{}），VAT 位于扇区 {:?}",
                                        rep.ops_committed,
                                        human_bytes(rep.bytes_written as u64),
                                        rep.new_vat_lba
                                    ));
                                }
                            }
                            Err(e) => {
                                let (failures, paused) = if let Some(ref mut act) = guard.active {
                                    act.auto_sync_failures = act.auto_sync_failures.saturating_add(1);
                                    let f = act.auto_sync_failures;
                                    if f >= 3 || act.disconnect_warned {
                                        act.auto_sync_paused = true;
                                        act.auto_sync_next_retry = None;
                                        (f, true)
                                    } else {
                                        let delay = if f == 1 { 30 } else { 60 };
                                        act.auto_sync_next_retry =
                                            Some(Instant::now() + Duration::from_secs(delay));
                                        (f, false)
                                    }
                                } else {
                                    (1, false)
                                };
                                guard.last_error = Some(e.clone());
                                if paused {
                                    guard.log(format!(
                                        "自动刻录连续失败 {failures} 次（{e}），已暂停自动同步以保护光盘，请检查后手动同步或强制卸载"
                                    ));
                                } else {
                                    let next_s = if failures == 1 { 30 } else { 60 };
                                    guard.log(format!(
                                        "自动刻录失败（第 {failures} 次）: {e}（{next_s} 秒后重试）"
                                    ));
                                }
                            }
                        }
                    }

                    // 2. USB optical drive hot-unplug monitor while mounted (IOKit registry check only)
                    #[cfg(target_os = "macos")]
                    if tick % 3 == 0 {
                        let mounted_entry_id = {
                            let g = lock_state(&state_sync);
                            g.active
                                .as_ref()
                                .filter(|a| !a.disconnect_warned)
                                .and_then(|a| a.physical_entry_id)
                        };
                        if let Some(eid) = mounted_entry_id {
                            if let Ok(drives) = list_drives() {
                                if !drives.iter().any(|d| d.registry_entry_id == eid) {
                                    let mut g = lock_state(&state_sync);
                                    if let Some(ref mut act) = g.active {
                                        act.disconnect_warned = true;
                                    }
                                    let msg = "检测到外置光驱已断开连接！请重新插回光驱或强制卸载（未刻录暂存文件已受保护）";
                                    g.last_error = Some(msg.into());
                                    g.log(msg);
                                }
                            }
                        }
                    }

                    // 3. Auto-detect / auto-mount newly inserted optical disc every 3 seconds
                    #[cfg(target_os = "macos")]
                    if tick % 3 == 0 {
                        let (
                            should_poll,
                            auto_mount,
                            prev_sig,
                            has_blank,
                            mount_root,
                            staging_root,
                            progress,
                            blocker,
                        ) = {
                            let g = lock_state(&state_sync);
                            if g.shutting_down
                                || g.active.is_some()
                                || g.mount_in_progress
                                || g.hardware_ops > 0
                            {
                                (
                                    false,
                                    false,
                                    None,
                                    false,
                                    g.mount_root.clone(),
                                    g.staging_root.clone(),
                                    Arc::clone(&g.progress),
                                    g.mount_blocker.clone(),
                                )
                            } else {
                                (
                                    true,
                                    g.auto_mount,
                                    g.last_media_sig.clone(),
                                    g.detected_blank.is_some(),
                                    g.mount_root.clone(),
                                    g.staging_root.clone(),
                                    Arc::clone(&g.progress),
                                    g.mount_blocker.clone(),
                                )
                            }
                        };
                        if !should_poll {
                            return;
                        }
                        // Pure read-only IOKit enumeration BEFORE claiming `mount_in_progress`,
                        // so idle 3s polls never cause spurious "busy" errors for manual mount/
                        // format/probe! Also resets stale disc state when media is removed even
                        // while `auto_mount` is turned off.
                        let Ok(drives) = list_drives() else {
                            return;
                        };
                        let Some(d) = drives.first() else {
                            if prev_sig.is_some() || has_blank {
                                let mut g = lock_state(&state_sync);
                                if g.active.is_none() && !g.mount_in_progress {
                                    g.last_media_sig = None;
                                    g.detected_blank = None;
                                    g.media_note = None;
                                    g.system_busy_since = None;
                                    if let Some(ref b) = blocker {
                                        b.clear_allowlist();
                                    }
                                }
                            }
                            return;
                        };

                        // Fast takeover parked an exclusive handle for a just-inserted disc: treat
                        // it as a brand-new medium (its IOMedia/BSD node is gone while we hold it).
                        let pre_gen = macudf_mmc::preclaim_pending(d.registry_entry_id);
                        let sig = match pre_gen {
                            Some(g) => format!("{:x}:preclaim:{g}", d.registry_entry_id),
                            None => format!(
                                "{:x}:{}",
                                d.registry_entry_id,
                                d.bsd_name.as_deref().unwrap_or("raw")
                            ),
                        };
                        if pre_gen.is_some() && !auto_mount {
                            // Auto-mount was switched off meanwhile: give the disc back to macOS.
                            drop(MacOpticalTransport::open_drive(d.registry_entry_id, false));
                            return;
                        }
                        // A preclaimed attempt already handled this disc; macOS re-published it under
                        // a new BSD signature once we released it. Adopt it instead of re-reading.
                        if pre_gen.is_none() && d.bsd_name.is_some() {
                            let handback = {
                                let mut g = lock_state(&state_sync);
                                match g.preclaim_handback {
                                    Some((drive, at, kind))
                                        if drive == d.registry_entry_id
                                            && at.elapsed() < Duration::from_secs(180)
                                            && prev_sig.as_deref() != Some(sig.as_str()) =>
                                    {
                                        g.preclaim_handback = None;
                                        g.last_media_sig = Some(sig.clone());
                                        Some(kind)
                                    }
                                    _ => None,
                                }
                            };
                            if let Some(kind) = handback {
                                if kind == "foreign" {
                                    if let (Some(b), Some(bsd)) = (&blocker, &d.bsd_name) {
                                        b.allow_and_mount_bsd(bsd);
                                    }
                                }
                                return;
                            }
                        }
                        if !auto_mount {
                            if !d.has_media
                                && d.bsd_name.is_none()
                                && (prev_sig.is_some() || has_blank)
                            {
                                let mut g = lock_state(&state_sync);
                                if g.active.is_none() && !g.mount_in_progress {
                                    g.last_media_sig = None;
                                    g.detected_blank = None;
                                    g.media_note = None;
                                    g.system_busy_since = None;
                                    if let Some(ref b) = blocker {
                                        b.clear_allowlist();
                                    }
                                }
                            }
                            return;
                        }

                        let need_probe = prev_sig.as_deref() != Some(sig.as_str());
                        let need_eject_recheck =
                            !need_probe && !d.has_media && d.bsd_name.is_none() && tick % 9 == 0;
                        if !need_probe && !need_eject_recheck {
                            return;
                        }

                        // Never kick already-mounted non-UDF discs (Audio CD / ISO-9660 / HFS / FAT)
                        // that our selective DiskArbitration blocker allowed straight through to macOS!
                        if need_probe
                            && d.is_mounted
                            && d.volume_kind
                                .as_deref()
                                .is_some_and(|k| !k.eq_ignore_ascii_case("udf"))
                        {
                            let mut g = lock_state(&state_sync);
                            g.last_media_sig = Some(sig);
                            g.detected_blank = None;
                            g.system_busy_since = None;
                            g.media_note = Some(MediaNote {
                                kind: "foreign",
                                message: format!(
                                    "这是 {} 格式的光盘，已由 macOS 直接打开（可在访达中查看）。",
                                    d.volume_kind.as_deref().unwrap_or("其他")
                                ),
                            });
                            return;
                        }

                        // Claim `mount_in_progress` ONLY when actually opening SCSI to probe/mount!
                        {
                            let mut g = lock_state(&state_sync);
                            if g.shutting_down
                                || g.active.is_some()
                                || g.mount_in_progress
                                || g.hardware_ops > 0
                                || !g.auto_mount
                            {
                                return;
                            }
                            g.mount_in_progress = true;
                        }
                        let _auto_mount_guard = MountInProgressGuard {
                            state: Arc::clone(&state_sync),
                            cv: Arc::clone(&sync_cv_bg),
                        };

                        if need_probe {
                            let via_preclaim = pre_gen.is_some();
                            let mut handback = PreclaimHandback {
                                state: Arc::clone(&state_sync),
                                drive: d.registry_entry_id,
                                active: via_preclaim,
                                kind: "other",
                            };
                            let open_res =
                                MacOpticalTransport::open_drive(d.registry_entry_id, true);
                            let mut drv = match open_res {
                                Ok(drv) => {
                                    let mut g = lock_state(&state_sync);
                                    g.system_busy_since = None;
                                    g.media_note = None;
                                    g.set_phase("checking");
                                    drv
                                }
                                Err(e) => {
                                    // macOS DiskArbitration (its own `udf.util` probe) still holds the
                                    // media: surface "waiting for macOS" and retry on the next tick.
                                    if d.has_media && e.to_string().contains("kIOReturnBusy") {
                                        let mut g = lock_state(&state_sync);
                                        if g.system_busy_since.is_none() {
                                            g.system_busy_since = Some(Instant::now());
                                            g.log("macOS 正在检查光盘，等待检查结束后自动挂载…");
                                        }
                                    }
                                    return;
                                }
                            };
                            if drv.test_unit_ready().is_ok() {
                                lock_state(&state_sync).last_media_sig = Some(sig);
                                let prof = drv
                                    .get_configuration()
                                    .map(|c| c.current_profile.to_string())
                                    .unwrap_or_else(|_| "Optical".into());
                                let is_blank = drv
                                    .read_disc_info()
                                    .map(|i| i.disc_status == macudf_mmc::DiscStatus::Empty)
                                    .unwrap_or(false);
                                if is_blank {
                                    let free = drv
                                        .active_track_info()
                                        .map(|t| t.free_blocks as u64 * SECTOR_SIZE as u64)
                                        .unwrap_or(0);
                                    let mut g = lock_state(&state_sync);
                                    g.detected_blank = Some(DetectedBlankInfo {
                                        profile: prof.clone(),
                                        free_bytes: free,
                                    });
                                    g.log(format!("检测到空白盘 ({prof})，等待确认初始化"));
                                    handback.kind = "blank";
                                    return;
                                }
                                drv.set_progress(Some(progress));
                                let name =
                                    format!("{} {}", d.vendor, d.product).trim().to_string();
                                lock_state(&state_sync).set_phase("reading");
                                let vol = match UdfVolume::open(AnyDevice::Physical(drv)) {
                                    Ok(vol) => vol,
                                    Err(e) => {
                                        // `drv` was dropped inside `open`, releasing exclusive access.
                                        let mut g = lock_state(&state_sync);
                                        if mount_cancelled() {
                                            g.media_note = Some(MediaNote {
                                                kind: "cancelled",
                                                message: "已取消读取光盘。可点击「挂载」重试，或直接弹出。"
                                                    .into(),
                                            });
                                            g.log("已取消读取光盘");
                                            return;
                                        }
                                        let read_failure = matches!(e, macudf_udf::UdfError::Mmc(_));
                                        handback.kind = if read_failure { "read_error" } else { "foreign" };
                                        g.media_note = Some(if read_failure {
                                            MediaNote {
                                                kind: "read_error",
                                                message: format!(
                                                    "光盘读取失败，可能存在无法读取的扇区或光驱异常。可重试或弹出后清洁光盘。（{e}）"
                                                ),
                                            }
                                        } else {
                                            MediaNote {
                                                kind: "foreign",
                                                message: "这不是 MacUDF 可写入的 UDF 光盘，已交给 macOS 以只读方式打开（若能识别会出现在访达中）。"
                                                    .into(),
                                            }
                                        });
                                        g.log(format!(
                                            "光盘非可管理的 UDF 卷 ({e})，交还 macOS 系统挂载"
                                        ));
                                        drop(g);
                                        // Hand back to macOS DA so ISO-9660 / audio / foreign discs still open.
                                        if let (Some(b), Some(bsd)) = (&blocker, &d.bsd_name) {
                                            b.allow_and_mount_bsd(bsd);
                                        }
                                        return;
                                    }
                                };
                                if mount_cancelled() {
                                    let mut g = lock_state(&state_sync);
                                    g.media_note = Some(MediaNote {
                                        kind: "cancelled",
                                        message: "已取消读取光盘。可点击「挂载」重试，或直接弹出。".into(),
                                    });
                                    g.log("已取消读取光盘");
                                    return;
                                }
                                let mut overlay =
                                    match OverlayFs::open_persistent(vol, &staging_root) {
                                        Ok(o) => o,
                                        Err(e) => {
                                            let mut g = lock_state(&state_sync);
                                            let msg = format!("打开本机暂存区失败: {e}");
                                            g.media_note = Some(MediaNote {
                                                kind: "mount_error",
                                                message: msg.clone(),
                                            });
                                            g.last_error = Some(msg.clone());
                                            g.log(format!("自动挂载失败: {msg}"));
                                            return;
                                        }
                                    };
                                overlay.set_prevent_medium_removal(true);
                                let recovered_vat =
                                    overlay.volume_info().recovered_from_interrupted_burn;
                                let recovered_pending = overlay.recovered_pending_count();
                                let journal_mismatch = overlay.journal_mismatch();
                                let label = overlay.volume_info().label.clone();
                                let init_snap = CachedMountSnapshot::from_overlay(&overlay);
                                let mp = pick_fresh_mountpoint(&mount_root, &label);
                                let fs_arc = Arc::new(Mutex::new(overlay));
                                lock_state(&state_sync).set_phase("mounting");
                                match MountedVolume::mount(
                                    Arc::clone(&fs_arc),
                                    &mp,
                                    &label,
                                    MountBackendChoice::Auto,
                                ) {
                                    Ok(mounted) => {
                                        let bdesc = mounted.backend().to_string();
                                        let mut g = lock_state(&state_sync);
                                        if g.active.is_some() || g.shutting_down {
                                            let mut m = mounted;
                                            let _ = m.unmount();
                                        } else {
                                            handback.active = false;
                                            g.detected_blank = None;
                                            g.last_error = None;
                                            g.media_note = None;
                                            g.log(format!(
                                                "插盘自动挂载「{}」（{}）{} -> {}",
                                                label,
                                                backend_label_zh(&bdesc),
                                                if via_preclaim { "（快速接管）" } else { "" },
                                                mp.display()
                                            ));
                                            if recovered_vat {
                                                g.log("警告：检测到上次刻录中断，已回滚到上一个完整 VAT 快照并以只读模式挂载以保护数据");
                                            }
                                            if journal_mismatch {
                                                g.log("警告：检测到残留暂存清单与光盘 VAT 状态不一致（可能已在其他设备修改），已保留原暂存文件且未自动恢复");
                                            }
                                            if recovered_pending > 0 {
                                                g.log(format!(
                                                    "已从上次未完成会话恢复 {recovered_pending} 项待刻录变更（已暂停自动同步，请确认后点击立即同步）"
                                                ));
                                            }
                                            g.active = Some(ActiveMountState {
                                                mounted,
                                                drive_name: if name.is_empty() {
                                                    "Optical Drive".into()
                                                } else {
                                                    name
                                                },
                                                media_profile: prof,
                                                physical_entry_id: Some(d.registry_entry_id),
                                                disconnect_warned: false,
                                                auto_sync_secs: 15,
                                                auto_sync_failures: 0,
                                                auto_sync_next_retry: None,
                                                auto_sync_paused: false,
                                                is_syncing: false,
                                                is_unmounting: false,
                                                cached_snapshot: init_snap,
                                            });
                                        }
                                    }
                                    Err(e) => {
                                        // Unlock the tray we locked above, then drop our
                                        // overlay so exclusive SCSI access is released.
                                        if let Ok(mut fsg) = fs_arc.lock() {
                                            fsg.set_prevent_medium_removal(false);
                                        }
                                        drop(fs_arc);
                                        let mut g = lock_state(&state_sync);
                                        g.media_note = Some(MediaNote {
                                            kind: "mount_error",
                                            message: format!("光盘已读取，但挂载失败：{e}"),
                                        });
                                        g.last_error = Some(e.to_string());
                                        g.log(format!("自动挂载失败: {e}"));
                                    }
                                }
                            } else {
                                handback.active = false;
                                let mut g = lock_state(&state_sync);
                                // Empty drive: remember the signature so we do not re-open the drive
                                // every 3 s; a newly inserted disc changes it (new BSD / preclaim).
                                g.last_media_sig = if d.has_media { None } else { Some(sig) };
                                g.detected_blank = None;
                                g.media_note = None;
                                if g.fast_takeover && !d.has_media {
                                    macudf_mmc::preclaim_arm(d.registry_entry_id);
                                }
                                if let Some(ref b) = blocker {
                                    b.clear_allowlist();
                                }
                            }
                        } else if need_eject_recheck {
                            if let Ok(mut drv) =
                                MacOpticalTransport::open_drive(d.registry_entry_id, false)
                            {
                                if drv.test_unit_ready().is_err() {
                                    let mut g = lock_state(&state_sync);
                                    g.last_media_sig = None;
                                    g.detected_blank = None;
                                    g.media_note = None;
                                    g.system_busy_since = None;
                                    if g.fast_takeover {
                                        macudf_mmc::preclaim_arm(d.registry_entry_id);
                                    }
                                    if let Some(ref b) = blocker {
                                        b.clear_allowlist();
                                    }
                                }
                            }
                        }
                    }
                }));
                if tick_res.is_err() {
                    let mut g = lock_state(&state_sync);
                    g.last_error = Some("后台监视线程捕获到内部异常，已自动恢复运行".into());
                    g.log("严重：后台监视线程发生内部异常，已自动恢复");
                }
            }
        })?;

    // Keep accepting IPC connections (especially `status` probes!) throughout a long shutdown
    // burn; only exit the accept loop once `graceful_shutdown_active` finishes and flips `shutdown`.
    let active_clients = Arc::new(AtomicUsize::new(0));
    let mut last_accept_err_log: Option<Instant> = None;
    let mut signal_shutdown_handle: Option<thread::JoinHandle<()>> = None;
    while !shutdown.load(Ordering::Relaxed) {
        if DAEMON_SIGNAL_STOP.load(Ordering::Relaxed) && signal_shutdown_handle.is_none() {
            let st = Arc::clone(&state_arc);
            let cv = Arc::clone(&sync_cv);
            let sh = Arc::clone(&shutdown);
            signal_shutdown_handle = thread::Builder::new()
                .name("macudf-signal-shutdown".into())
                .spawn(move || {
                    let _ = graceful_shutdown_active(&st, &cv, &sh, true, true);
                })
                .ok();
            if signal_shutdown_handle.is_none() {
                break;
            }
        }
        match listener.accept() {
            Ok((mut stream, _)) => {
                let _ = stream.set_nonblocking(false);
                if !peer_matches_current_uid(&stream) {
                    let _ = writeln!(
                        stream,
                        "{{\"ok\":false,\"error\":\"Unauthorized peer UID\"}}"
                    );
                    continue;
                }
                if active_clients.load(Ordering::SeqCst) >= MAX_CONCURRENT_CLIENTS {
                    let _ = writeln!(
                        stream,
                        "{{\"ok\":false,\"error\":\"Too many concurrent IPC clients\"}}"
                    );
                    continue;
                }
                active_clients.fetch_add(1, Ordering::SeqCst);
                let st = Arc::clone(&state_arc);
                let cv = Arc::clone(&sync_cv);
                let sh = Arc::clone(&shutdown);
                let ac = Arc::clone(&active_clients);
                if thread::Builder::new()
                    .name("macudf-ipc-client".into())
                    .spawn(move || handle_client(stream, st, cv, sh, ac))
                    .is_err()
                {
                    active_clients.fetch_sub(1, Ordering::SeqCst);
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(40));
            }
            Err(e) => {
                if last_accept_err_log.is_none_or(|t| t.elapsed() >= Duration::from_secs(5)) {
                    eprintln!("[macudf-daemon] WARNING: accept() transient error: {e}");
                    last_accept_err_log = Some(Instant::now());
                }
                thread::sleep(Duration::from_millis(50));
            }
        }
    }

    if let Some(h) = signal_shutdown_handle {
        let _ = h.join();
    }

    // Stop background watcher thread FIRST (preventing any new auto-mount/auto-sync),
    // then ensure any remaining active mount is flushed and unmounted cleanly!
    shutdown.store(true, Ordering::SeqCst);
    {
        let mut g = lock_state(&state_arc);
        g.shutting_down = true;
    }
    let _ = sync_thread.join();
    let _ = graceful_shutdown_active(&state_arc, &sync_cv, &shutdown, true, true);

    // Give active IPC client threads (such as the one flushing `{"ok":true}` for `shutdown`)
    // a brief window to finish writing before removing the socket and exiting.
    let drain_deadline = Instant::now() + Duration::from_millis(300);
    while active_clients.load(Ordering::SeqCst) > 0 && Instant::now() < drain_deadline {
        thread::sleep(Duration::from_millis(10));
    }

    let _ = fs::remove_file(socket_path);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{
        JsonRequest, prepare_unmount_drain, read_bounded_line, sanitize_mount_dir_name,
        should_skip_shutdown_burn,
    };
    use macudf_mmc::{MockMediaKind, MockOpticalDevice};
    use macudf_udf::UdfVolume;
    use macudf_vfs::{OverlayFs, ROOT_INO};
    use std::io::Cursor;
    use std::sync::{Arc, Mutex};

    fn test_state() -> super::DaemonState {
        super::DaemonState {
            mount_root: std::env::temp_dir(),
            staging_root: std::env::temp_dir(),
            active: None,
            mount_in_progress: false,
            shutting_down: false,
            shutdown_pending: 0,
            hardware_ops: 0,
            auto_mount: true,
            last_media_sig: None,
            detected_blank: None,
            progress: macudf_mmc::BurnProgress::new(),
            #[cfg(target_os = "macos")]
            mount_blocker: None,
            logs: std::collections::VecDeque::new(),
            last_error: None,
            mount_phase: None,
            mount_phase_since: None,
            system_busy_since: None,
            media_note: None,
            fast_takeover: false,
            preclaim_handback: None,
        }
    }

    #[test]
    fn status_json_reports_mount_phase_and_media_note() {
        let mut st = test_state();
        let json = super::build_status_json(&mut st, "[]");
        assert!(json.contains("\"mount_phase\":null"));
        assert!(json.contains("\"media_note\":null"));
        assert!(json.contains("\"mount_in_progress\":false"));

        st.mount_in_progress = true;
        st.set_phase("reading");
        st.media_note = Some(super::MediaNote {
            kind: "read_error",
            message: "bad \"sector\"".into(),
        });
        let json = super::build_status_json(&mut st, "[]");
        assert!(json.contains("\"mount_phase\":\"reading\""));
        assert!(json.contains("\"mount_in_progress\":true"));
        assert!(json.contains(r#""media_note":{"kind":"read_error","message":"bad \"sector\""}"#));

        // macOS still probing the disc -> synthetic `waiting_system` phase when nothing else runs.
        st.mount_in_progress = false;
        st.mount_phase = None;
        st.system_busy_since = Some(std::time::Instant::now());
        let json = super::build_status_json(&mut st, "[]");
        assert!(json.contains("\"mount_phase\":\"waiting_system\""));
    }

    #[test]
    fn local_timestamp_is_well_formed() {
        let (date, time) = super::local_timestamp();
        assert_eq!(date.len(), 10);
        assert_eq!(&date[4..5], "-");
        assert_eq!(time.len(), 8);
        assert_eq!(&time[2..3], ":");
    }

    #[test]
    fn cancel_flag_aborts_disc_reads_and_resets_with_mount_guard() {
        use macudf_mmc::OpticalDevice;
        let mock = MockOpticalDevice::new_memory(MockMediaKind::DvdR { ecc_pad: true }, 4096);
        let mut dev = super::AnyDevice::Mock(mock);
        let mut buf = vec![0u8; 2048];
        let _ = dev.read_sectors(0, 1, &mut buf); // unwritten mock sector: result irrelevant

        let state = Arc::new(Mutex::new(test_state()));
        let cv = Arc::new(std::sync::Condvar::new());
        {
            let mut g = state.lock().unwrap();
            g.mount_in_progress = true;
            g.set_phase("reading");
        }
        let guard = super::MountInProgressGuard {
            state: Arc::clone(&state),
            cv: Arc::clone(&cv),
        };
        super::MOUNT_CANCEL.store(true, std::sync::atomic::Ordering::SeqCst);
        let err = dev.read_sectors(0, 1, &mut buf).unwrap_err();
        assert!(err.to_string().contains("cancelled"));

        drop(guard);
        assert!(!super::mount_cancelled(), "guard must clear the cancel flag");
        let g = state.lock().unwrap();
        assert!(!g.mount_in_progress);
        assert!(g.mount_phase.is_none());
    }

    #[test]
    fn user_facing_helpers() {
        assert_eq!(super::human_bytes(512), "512 B");
        assert_eq!(super::human_bytes(1536), "1.5 KiB");
        assert_eq!(super::human_bytes(3 * 1024 * 1024), "3.0 MiB");
        assert_eq!(super::backend_label_zh("Built-in NFSv3 (127.0.0.1:1234)"), "内置 NFSv3");
        assert_eq!(super::backend_label_zh("macFUSE 5 (FSKit)"), "macFUSE 5 (FSKit)");
        assert!(super::friendly_open_error("ObtainExclusiveAccess returned kIOReturnBusy".into())
            .contains("macOS 正在检查"));
        assert_eq!(super::friendly_open_error("other".into()), "other");
    }

    #[test]
    fn write_activity_takes_sleep_assertion() {
        macudf_mmc::power::note_write_activity();
        #[cfg(target_os = "macos")]
        assert!(macudf_mmc::power::is_preventing_sleep());
    }

    #[test]
    fn sanitize_mount_dir_name_blocks_traversal_and_bundles() {
        assert_eq!(sanitize_mount_dir_name(".."), "MacUDF_Disc");
        assert_eq!(sanitize_mount_dir_name("."), "MacUDF_Disc");
        assert_eq!(sanitize_mount_dir_name("   "), "MacUDF_Disc");
        assert_eq!(sanitize_mount_dir_name("Evil.app"), "Evil_app");
        assert_eq!(sanitize_mount_dir_name("Installer.pkg"), "Installer_pkg");
        assert_eq!(sanitize_mount_dir_name("../foo/bar:baz"), "foo_bar_baz");
        // macFUSE FSKit cannot mount on paths with spaces / non-ASCII characters.
        assert_eq!(sanitize_mount_dir_name("2026年备份-01"), "2026_-01");
        assert_eq!(sanitize_mount_dir_name("12 24 2026"), "12_24_2026");
        assert_eq!(sanitize_mount_dir_name("光盘"), "MacUDF_Disc");
    }

    #[test]
    fn json_parser_ignores_embedded_keys_inside_string_values() {
        // Previously substring `json_get_str(line, "cmd")` would wrongly see `"cmd":"shutdown"`
        // embedded inside `"label"`!
        let line = r#"{"label":"fake \"cmd\":\"shutdown\" disc","cmd":"format","drive_index":0,"enabled":true}"#;
        let req = JsonRequest::parse(line).expect("valid JSON");
        assert_eq!(req.get_str("cmd").as_deref(), Some("format"));
        assert_eq!(
            req.get_str("label").as_deref(),
            Some("fake \"cmd\":\"shutdown\" disc")
        );
        assert_eq!(req.get_u64("drive_index"), Some(0));
        assert_eq!(req.get_bool("enabled"), Some(true));
    }

    #[test]
    fn bounded_line_reader_rejects_oversized_requests() {
        let mut cur = Cursor::new(b"{\"cmd\":\"status\"}\n".to_vec());
        assert_eq!(
            read_bounded_line(&mut cur, 1024).unwrap().as_deref(),
            Some("{\"cmd\":\"status\"}\n")
        );

        let huge = format!("{}\n", "a".repeat(200));
        let mut cur2 = Cursor::new(huge.into_bytes());
        assert!(read_bounded_line(&mut cur2, 64).is_err());
    }

    #[test]
    fn force_unmount_recovers_from_poisoned_overlay_lock_and_respects_recovery_barrier() {
        let root = std::env::temp_dir().join(format!(
            "macudf-daemon-unmount-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let dev = MockOpticalDevice::new_memory(MockMediaKind::CdR { linking_gap: false }, 16_384);
        let vol = UdfVolume::format_blank(dev, "UNMOUNT_TEST").unwrap();

        // Create an unconfirmed recovered state first
        let dev = {
            let mut ov = OverlayFs::open_persistent(vol, &root).unwrap();
            let f = ov.create(ROOT_INO, "pending.txt").unwrap();
            ov.write(f.ino, 0, b"staged").unwrap();
            ov.into_volume().into_device()
        };
        let ov = OverlayFs::open_persistent(UdfVolume::open(dev).unwrap(), &root).unwrap();
        let fs_arc = Arc::new(Mutex::new(ov));

        // 1. Sync-unmount is blocked with clear recovery message while awaiting confirmation
        let err = prepare_unmount_drain(&fs_arc, true).unwrap_err();
        assert!(
            err.contains("恢复变更") && err.contains("跳过同步强制卸载"),
            "unexpected message: {err}"
        );

        // 2. Poison the OverlayFs mutex on purpose
        let fs_clone = Arc::clone(&fs_arc);
        let _ = std::thread::spawn(move || {
            let _guard = fs_clone.lock().unwrap();
            panic!("simulated panic while holding OverlayFs lock");
        })
        .join();
        assert!(fs_arc.is_poisoned());

        // 3. Normal sync_first=true rejects poisoned lock and tells user to force-unmount
        let err = prepare_unmount_drain(&fs_arc, true).unwrap_err();
        assert!(err.contains("强制卸载"), "unexpected message: {err}");

        // 4. Forced unmount (sync_first=false) MUST succeed even when poisoned, AND mark
        //    the overlay poisoned so `Drop` will never overwrite `pending_manifest.tsv`!
        prepare_unmount_drain(&fs_arc, false).expect("force unmount must bypass poisoned lock");
        let recovered = fs_arc.lock().unwrap_or_else(|e| e.into_inner());
        assert!(recovered.is_draining());
        assert!(recovered.is_poisoned());
        drop(recovered);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn shutdown_burn_policy_skips_active_writes_on_force_and_signal() {
        // Both OS signal and RPC force=true MUST skip burning half-written files!
        assert!(should_skip_shutdown_burn(false, true, false, true, false));
        assert!(should_skip_shutdown_burn(false, false, true, true, false));
        assert!(should_skip_shutdown_burn(false, true, true, true, false));
        // Poisoned lock or unconfirmed recovered edits ALWAYS skip burning
        assert!(should_skip_shutdown_burn(true, false, false, false, false));
        assert!(should_skip_shutdown_burn(false, false, false, false, true));
        // Clean idle shutdown (interactive or forced when idle) burns normally
        assert!(!should_skip_shutdown_burn(false, false, false, false, false));
        assert!(!should_skip_shutdown_burn(false, false, true, false, false));
        assert!(!should_skip_shutdown_burn(false, true, true, false, false));
    }

    #[test]
    fn nonblocking_listener_handle_client_emits_single_json_line() {
        use std::io::{Read, Write};
        use std::os::unix::net::{UnixListener, UnixStream};
        use std::sync::atomic::{AtomicBool, AtomicUsize};
        use std::time::Duration;

        let sock = std::env::temp_dir().join(format!(
            "macudf-ipc-nonblock-test-{}.sock",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&sock);
        let listener = UnixListener::bind(&sock).expect("bind test socket");
        listener.set_nonblocking(true).expect("set nonblocking");

        let state = Arc::new(Mutex::new(test_state()));
        let cv = Arc::new(std::sync::Condvar::new());
        let shutdown = Arc::new(AtomicBool::new(false));
        let active = Arc::new(AtomicUsize::new(1));

        let mut client = UnixStream::connect(&sock).expect("connect");
        let (server_stream, _) = listener.accept().expect("accept");

        let st = Arc::clone(&state);
        let c = Arc::clone(&cv);
        let sh = Arc::clone(&shutdown);
        let ac = Arc::clone(&active);
        let server_handle = std::thread::spawn(move || {
            super::handle_client(server_stream, st, c, sh, ac);
        });

        // Deliberately delay client write to ensure server doesn't fail with EAGAIN on first read.
        std::thread::sleep(Duration::from_millis(30));
        client.write_all(b"{\"cmd\":\"status\"}\n").expect("write");
        // Deliberately delay client read so server loops back to next read before client drains buffer.
        std::thread::sleep(Duration::from_millis(80));
        client.shutdown(std::net::Shutdown::Write).expect("shutdown write");

        let mut buf = Vec::new();
        client.read_to_end(&mut buf).expect("read reply");
        let text = String::from_utf8(buf).expect("valid utf8");
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 1, "expected exactly 1 JSON line, got: {text:?}");
        assert!(lines[0].starts_with("{\"ok\":true,"));
        assert!(lines[0].ends_with('}'));

        let _ = server_handle.join();
        let _ = std::fs::remove_file(&sock);
    }
}
