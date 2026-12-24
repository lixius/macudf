use std::collections::{HashMap, VecDeque};
use std::env;
use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::io::AsRawFd;
use std::os::unix::net::{UnixListener, UnixStream};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread;
use std::time::Duration;

use macudf_mmc::{
    BurnProgress, CDR_700M_SECTORS, DVDR_4G7_SECTORS, MockMediaKind, MockOpticalDevice,
    OpticalDevice, SECTOR_SIZE,
};
use macudf_mount::{
    MountBackendChoice, MountedVolume, invalidate_macfuse5_cache, macfuse5_state,
    register_fskit_extension,
};
use macudf_udf::UdfVolume;
use macudf_vfs::{OverlayFs, SyncReport};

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
        signal(2, handle_daemon_signal);  // SIGINT
        signal(15, handle_daemon_signal); // SIGTERM
    }
}

/// Acquire an exclusive non-blocking POSIX `flock` so a second daemon instance can never
/// unlink a live daemon's socket or steal optical drive ownership.
fn acquire_daemon_lock(socket_path: &Path) -> Result<File, Box<dyn std::error::Error>> {
    unsafe extern "C" {
        fn flock(fd: i32, operation: i32) -> i32;
    }
    const LOCK_EX: i32 = 2;
    const LOCK_NB: i32 = 4;

    let lock_path = socket_path.with_extension("lock");
    let file = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(&lock_path)?;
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
    is_syncing: bool,
    is_unmounting: bool,
    cached_snapshot: CachedMountSnapshot,
}

struct DetectedBlankInfo {
    profile: String,
    free_bytes: u64,
}

struct DaemonState {
    mount_root: PathBuf,
    staging_root: PathBuf,
    active: Option<ActiveMountState>,
    mount_in_progress: bool,
    auto_mount: bool,
    last_media_sig: Option<String>,
    detected_blank: Option<DetectedBlankInfo>,
    progress: Arc<BurnProgress>,
    #[cfg(target_os = "macos")]
    mount_blocker: Option<Arc<OpticalMountBlocker>>,
    logs: VecDeque<String>,
    last_error: Option<String>,
}

impl DaemonState {
    fn log(&mut self, msg: impl Into<String>) {
        let m = msg.into();
        eprintln!("[macudf-daemon] {m}");
        if self.logs.len() >= 50 {
            self.logs.pop_front();
        }
        self.logs.push_back(m);
    }
}

/// Lock `DaemonState` safely (logs/status metadata recovers cleanly if ever poisoned).
fn lock_state(m: &Mutex<DaemonState>) -> MutexGuard<'_, DaemonState> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Execute 3-phase lock-free streaming sync against `fs_arc`:
/// Phase 1 (brief lock): freeze snapshot & take `UdfVolume`
/// Phase 2 (NO lock!):   stream 64 KiB chunks to optical laser
/// Phase 3 (brief lock): restore `UdfVolume` & promote only unmodified nodes
///
/// Fails closed if `Mutex<OverlayFs>` is poisoned (never burns potentially corrupted state).
fn run_lock_free_sync(fs_arc: &Arc<Mutex<OverlayFs<AnyDevice>>>) -> Result<SyncReport, String> {
    let prepared = {
        let mut guard = fs_arc.lock().map_err(|_| {
            "文件系统锁异常中毒，已中止刻录以保护一次写入光盘（暂存文件仍保留在磁盘）".to_string()
        })?;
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
fn sanitize_mount_dir_name(label: &str) -> String {
    let mut clean: String = label
        .trim()
        .chars()
        .map(|c| {
            if c.is_alphanumeric() || c == '-' || c == '_' || c == ' ' {
                c
            } else {
                '_'
            }
        })
        .take(64)
        .collect();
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

fn build_status_json(state: &mut DaemonState) -> String {
    let mf_state = macfuse5_state();
    let macfuse_available = mf_state == macudf_mount::MacFuse5State::Ready;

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

    let active_json = if let Some(ref mut act) = state.active {
        if let Ok(fs_guard) = act.mounted.fs().try_lock() {
            act.cached_snapshot = CachedMountSnapshot::from_overlay(&fs_guard);
        }
        let snap = &act.cached_snapshot;

        format!(
            "{{\"drive_name\":{},\"media_profile\":{},\"label\":{},\"mountpoint\":{},\"backend\":{},\"fallback_reason\":{},\"read_only\":{},\"is_vat\":{},\"num_sessions\":{},\"active_track\":{},\"session_state\":{},\"total_bytes\":{},\"used_bytes\":{},\"live_data_bytes\":{},\"overhead_bytes\":{},\"free_bytes\":{},\"staged_bytes\":{},\"dirty_count\":{},\"is_syncing\":{},\"auto_sync_secs\":{},\"vat_lba\":{},\"nwa\":{},\"changes\":{}}}",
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
            act.is_syncing,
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

    format!(
        "{{\"ok\":true,\"macfuse5_available\":{macfuse_available},\"macfuse5_state\":{},\"auto_mount\":{},\"detected_blank\":{blank_json},\"progress_phase\":{},\"progress_done\":{prog_done},\"progress_total\":{prog_total},\"drives\":{drives_json},\"active\":{active_json},\"last_error\":{},\"logs\":{logs_json}}}",
        json_escape(mf_state.as_str()),
        state.auto_mount,
        json_escape(&prog_phase),
        match &state.last_error {
            Some(e) => json_escape(e),
            None => "null".into(),
        }
    )
}

fn graceful_shutdown_active(state_arc: &Arc<Mutex<DaemonState>>) {
    let active = {
        let mut guard = lock_state(state_arc);
        guard.active.take()
    };
    if let Some(mut act) = active {
        let fs_arc = Arc::clone(act.mounted.fs());
        if let Ok(mut fsg) = fs_arc.lock() {
            fsg.set_draining(true);
        }
        let sync_res = run_lock_free_sync(&fs_arc);
        if let Err(ref e) = sync_res {
            let staging = fs_arc
                .lock()
                .map(|g| g.staging_dir().display().to_string())
                .unwrap_or_else(|_| "(unknown)".into());
            eprintln!(
                "[macudf-daemon] WARNING: sync failed on shutdown ({e}); uncommitted staging files preserved at {staging}"
            );
        }
        if let Ok(mut fsg) = fs_arc.lock() {
            fsg.set_prevent_medium_removal(false);
        }
        let _ = act.mounted.unmount();
        drop(act);
    }
}

fn handle_command(
    line: &str,
    state_arc: &Arc<Mutex<DaemonState>>,
    shutdown_flag: &Arc<AtomicBool>,
) -> String {
    let Some(req) = JsonRequest::parse(line) else {
        return "{\"ok\":false,\"error\":\"Invalid JSON request\"}".into();
    };
    let cmd = req.get_str("cmd").unwrap_or_default();
    match cmd.as_str() {
        "status" => {
            let mut guard = lock_state(state_arc);
            build_status_json(&mut guard)
        }
        "refresh_macfuse" => {
            invalidate_macfuse5_cache();
            let mut guard = lock_state(state_arc);
            build_status_json(&mut guard)
        }
        "register_macfuse" => match register_fskit_extension() {
            Ok(output) => {
                let mut guard = lock_state(state_arc);
                guard.last_error = None;
                if output.is_empty() {
                    guard.log("macFUSE 5 FSKit 扩展注册命令执行成功");
                } else {
                    guard.log(format!("macFUSE 5 注册输出: {output}"));
                }
                build_status_json(&mut guard)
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
                let guard = lock_state(state_arc);
                if guard.active.is_some() {
                    return "{\"ok\":false,\"error\":\"Drive is currently mounted; inspect active status instead\"}".into();
                }
                drop(guard);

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
                    Err(e) => format!("{{\"ok\":false,\"error\":{}}}", json_escape(&e.to_string())),
                }
            }
            #[cfg(not(target_os = "macos"))]
            {
                let _ = idx;
                "{\"ok\":false,\"error\":\"unsupported platform\"}".into()
            }
        }
        "set_auto_mount" => {
            let enabled = req.get_bool("enabled").unwrap_or(true);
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
            build_status_json(&mut guard)
        }
        "format" => {
            let idx = req.get_u64("drive_index").unwrap_or(0) as usize;
            let label = req.get_str("label").unwrap_or_else(|| "MACUDF_DISC".into());
            #[cfg(target_os = "macos")]
            {
                let progress = {
                    let guard = lock_state(state_arc);
                    if guard.active.is_some() || guard.mount_in_progress {
                        return "{\"ok\":false,\"error\":\"Unmount active disc before formatting\"}".into();
                    }
                    Arc::clone(&guard.progress)
                };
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
                        guard.log(format!("Formatted blank disc as UDF 2.01 '{label}'"));
                        "{\"ok\":true}".into()
                    }
                    Err(e) => {
                        let mut guard = lock_state(state_arc);
                        guard.last_error = Some(e.to_string());
                        guard.log(format!("Format failed: {e}"));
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
                if guard.active.is_some() || guard.mount_in_progress {
                    return "{\"ok\":false,\"error\":\"A disc is already mounted or mounting\"}".into();
                }
                guard.mount_in_progress = true;
                (
                    guard.mount_root.clone(),
                    guard.staging_root.clone(),
                    Arc::clone(&guard.progress),
                )
            };

            struct MountInProgressReset<'a>(&'a Arc<Mutex<DaemonState>>);
            impl Drop for MountInProgressReset<'_> {
                fn drop(&mut self) {
                    let mut g = lock_state(self.0);
                    g.mount_in_progress = false;
                }
            }
            let _mount_guard = MountInProgressReset(state_arc);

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
                    let mut guard = lock_state(state_arc);
                    guard.last_error = Some(e.clone());
                    guard.log(format!("Open failed: {e}"));
                    return format!("{{\"ok\":false,\"error\":{}}}", json_escape(&e));
                }
            };
            dev.set_progress(Some(progress));

            let vol = match UdfVolume::open(dev) {
                Ok(v) => v,
                Err(e) => {
                    let mut guard = lock_state(state_arc);
                    guard.last_error = Some(e.to_string());
                    guard.log(format!("UDF open failed: {e}"));
                    return format!("{{\"ok\":false,\"error\":{}}}", json_escape(&e.to_string()));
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
            let label = overlay.volume_info().label.clone();
            let initial_snapshot = CachedMountSnapshot::from_overlay(&overlay);
            let mp = pick_fresh_mountpoint(&mount_root, &label);
            let fs_arc = Arc::new(Mutex::new(overlay));

            match MountedVolume::mount(fs_arc, &mp, &label, choice) {
                Ok(mounted) => {
                    let backend_desc = mounted.backend().to_string();
                    let fb = mounted.fallback_reason().map(|s| s.to_string());
                    let mut guard = lock_state(state_arc);
                    if guard.active.is_some() {
                        let mut m = mounted;
                        let _ = m.unmount();
                        return "{\"ok\":false,\"error\":\"Another disc became mounted concurrently\"}".into();
                    }
                    guard.last_error = None;
                    guard.detected_blank = None;
                    guard.log(format!(
                        "Mounted '{}' at {} via {}{}",
                        label,
                        mp.display(),
                        backend_desc,
                        fb.as_deref()
                            .map(|r| format!(" (fallback: {r})"))
                            .unwrap_or_default()
                    ));
                    if recovered_vat {
                        guard.log("警告：检测到上次刻录中断，已自动回滚到上一个完整 VAT 快照");
                    }
                    if recovered_pending > 0 {
                        guard.log(format!(
                            "已从上次未完成会话自动恢复 {recovered_pending} 项待刻录变更"
                        ));
                    }
                    guard.active = Some(ActiveMountState {
                        mounted,
                        drive_name,
                        media_profile,
                        physical_entry_id,
                        disconnect_warned: false,
                        auto_sync_secs,
                        is_syncing: false,
                        is_unmounting: false,
                        cached_snapshot: initial_snapshot,
                    });
                    build_status_json(&mut guard)
                }
                Err(e) => {
                    let mut guard = lock_state(state_arc);
                    guard.last_error = Some(e.to_string());
                    guard.log(format!("Mount failed: {e}"));
                    format!("{{\"ok\":false,\"error\":{}}}", json_escape(&e.to_string()))
                }
            }
        }
        "sync" => {
            let fs_arc = {
                let mut guard = lock_state(state_arc);
                let Some(ref mut act) = guard.active else {
                    return "{\"ok\":false,\"error\":\"No mounted disc\"}".into();
                };
                if act.is_syncing || act.is_unmounting {
                    return "{\"ok\":false,\"error\":\"同步或卸载正在进行中，请稍候\"}".into();
                }
                act.is_syncing = true;
                Arc::clone(act.mounted.fs())
            };
            let sync_res = run_lock_free_sync(&fs_arc);
            let mut guard = lock_state(state_arc);
            if let Some(ref mut act) = guard.active {
                act.is_syncing = false;
            }
            match sync_res {
                Ok(rep) => {
                    guard.last_error = None;
                    if rep.ops_committed > 0 {
                        guard.log(format!(
                            "Synced {} op(s), {} bytes -> VAT LBA {:?}, NWA {}",
                            rep.ops_committed, rep.bytes_written, rep.new_vat_lba, rep.new_nwa
                        ));
                    } else {
                        guard.log("Already up to date (nothing to sync)");
                    }
                    build_status_json(&mut guard)
                }
                Err(e) => {
                    guard.last_error = Some(e.clone());
                    guard.log(format!("Sync failed: {e}"));
                    format!("{{\"ok\":false,\"error\":{}}}", json_escape(&e))
                }
            }
        }
        "set_auto_sync" => {
            let secs = req.get_u64("secs").unwrap_or(0);
            let mut guard = lock_state(state_arc);
            if let Some(ref mut act) = guard.active {
                act.auto_sync_secs = secs;
                guard.log(if secs == 0 {
                    "Auto-sync set to manual only".into()
                } else {
                    format!("Auto-sync idle delay set to {secs}s")
                });
            }
            build_status_json(&mut guard)
        }
        "unmount" => {
            let sync_first = req.get_bool("sync_first").unwrap_or(true);
            let close_session = req.get_bool("close_session").unwrap_or(false);
            let finalize = req.get_bool("finalize").unwrap_or(false);
            let eject = req.get_bool("eject").unwrap_or(false);

            let (fs_arc, progress) = {
                let mut guard = lock_state(state_arc);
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
                (Arc::clone(act.mounted.fs()), Arc::clone(&guard.progress))
            };

            // Step 1: Freeze new mutations while keeping mount live, then run lock-free sync!
            if let Ok(mut fsg) = fs_arc.lock() {
                fsg.set_draining(true);
            }
            if sync_first {
                progress.set_phase("正在同步缓存到光盘...");
                let sync_res = run_lock_free_sync(&fs_arc);
                if let Err(e) = sync_res {
                    if let Ok(mut fsg) = fs_arc.lock() {
                        fsg.set_draining(false);
                    }
                    progress.clear();
                    let err_msg = format!("同步到光盘失败，已中止卸载以保护未刻录数据：{e}");
                    let mut guard = lock_state(state_arc);
                    if let Some(ref mut act) = guard.active {
                        act.is_unmounting = false;
                        act.is_syncing = false;
                    }
                    guard.last_error = Some(err_msg.clone());
                    guard.log(err_msg.clone());
                    return format!("{{\"ok\":false,\"error\":{}}}", json_escape(&err_msg));
                }
            }

            // Step 2: Data is committed cleanly. Take `active`, unmount VFS, release tray lock, close/eject.
            let active = {
                let mut guard = lock_state(state_arc);
                guard.active.take()
            };
            let Some(mut act) = active else {
                progress.clear();
                return "{\"ok\":true}".into();
            };

            progress.set_phase("正在卸载挂载点...");
            let _ = act.mounted.unmount();

            let mut err_out = None;
            if let Ok(mut fsg) = fs_arc.lock() {
                fsg.set_prevent_medium_removal(false);
                if close_session || finalize || eject {
                    progress.set_phase(if close_session {
                        "正在关闭会话并弹出光盘..."
                    } else {
                        "正在弹出光盘..."
                    });
                    if let Err(e) = fsg.finish_eject(close_session, finalize, eject) {
                        err_out = Some(e.to_string());
                    }
                }
            }
            drop(act);
            progress.clear();

            let mut guard = lock_state(state_arc);
            if eject {
                guard.last_media_sig = None;
                guard.detected_blank = None;
                #[cfg(target_os = "macos")]
                if let Some(ref blocker) = guard.mount_blocker {
                    blocker.clear_allowlist();
                }
            }
            if let Some(e) = err_out {
                guard.last_error = Some(e.clone());
                guard.log(format!("Data synced cleanly, but eject/close reported warning: {e}"));
                return format!("{{\"ok\":false,\"error\":{}}}", json_escape(&e));
            }
            guard.last_error = None;
            guard.log(format!(
                "Unmounted cleanly (close_session={close_session}, eject={eject})"
            ));
            build_status_json(&mut guard)
        }
        "shutdown" => {
            graceful_shutdown_active(state_arc);
            shutdown_flag.store(true, Ordering::SeqCst);
            "{\"ok\":true}".into()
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

    let _ = stream.set_read_timeout(Some(Duration::from_secs(30)));
    let mut writer = match stream.try_clone() {
        Ok(s) => s,
        Err(_) => return,
    };
    let mut reader = BufReader::new(stream);
    loop {
        let line = match read_bounded_line(&mut reader, MAX_IPC_LINE_BYTES) {
            Ok(Some(l)) => l,
            Ok(None) => break,
            Err(_) => {
                let _ = writeln!(writer, "{{\"ok\":false,\"error\":\"IPC request too large or invalid\"}}");
                break;
            }
        };
        if line.trim().is_empty() {
            continue;
        }
        let resp = match catch_unwind(AssertUnwindSafe(|| {
            handle_command(&line, &state_arc, &shutdown_flag)
        })) {
            Ok(r) => r,
            Err(_) => {
                let mut g = lock_state(&state_arc);
                g.last_error = Some("后台引擎处理请求时发生内部异常，已拦截保护状态".into());
                g.log("CRITICAL: recovered panic in client command handler");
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

    let _ = fs::remove_file(socket_path);
    let listener = UnixListener::bind(socket_path)?;
    let _ = fs::set_permissions(socket_path, fs::Permissions::from_mode(0o600));
    listener.set_nonblocking(true)?;

    #[cfg(target_os = "macos")]
    let mount_blocker = OpticalMountBlocker::start().map(Arc::new);

    let staging_root = default_staging_root();
    let shutdown = Arc::new(AtomicBool::new(false));
    let mut init_state = DaemonState {
        mount_root: mount_root.to_path_buf(),
        staging_root,
        active: None,
        mount_in_progress: false,
        auto_mount: true,
        last_media_sig: None,
        detected_blank: None,
        progress: BurnProgress::new(),
        #[cfg(target_os = "macos")]
        mount_blocker,
        logs: VecDeque::new(),
        last_error: None,
    };
    init_state.log(format!(
        "Daemon listening on {} (macFUSE 5 available: {})",
        socket_path.display(),
        MountedVolume::<AnyDevice>::is_macfuse5_installed()
    ));
    let state_arc = Arc::new(Mutex::new(init_state));

    let state_sync = Arc::clone(&state_arc);
    let shutdown_sync = Arc::clone(&shutdown);
    let sync_thread = thread::Builder::new()
        .name("macudf-autosync".into())
        .spawn(move || {
            let mut tick: u64 = 0;
            while !shutdown_sync.load(Ordering::Relaxed) && !DAEMON_SIGNAL_STOP.load(Ordering::Relaxed) {
                thread::sleep(Duration::from_secs(1));
                tick += 1;

                // 1. Idle auto-sync for currently mounted disc (lock-free streaming burn!)
                let should_sync = {
                    let mut guard = lock_state(&state_sync);
                    if let Some(ref mut act) = guard.active {
                        if act.auto_sync_secs > 0 && !act.is_syncing && !act.is_unmounting {
                            if let Ok(fs_g) = act.mounted.fs().try_lock() {
                                let pending = fs_g.pending_summary();
                                let ready = pending.is_dirty()
                                    && pending
                                        .last_write_age_secs
                                        .is_some_and(|age| age >= act.auto_sync_secs);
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
                    }
                };
                if let Some(fs_arc) = should_sync {
                    let res = run_lock_free_sync(&fs_arc);
                    let mut guard = lock_state(&state_sync);
                    if let Some(ref mut act) = guard.active {
                        act.is_syncing = false;
                    }
                    match res {
                        Ok(rep) if rep.ops_committed > 0 => {
                            guard.last_error = None;
                            guard.log(format!(
                                "Auto-synced {} op(s), {} bytes -> VAT LBA {:?}",
                                rep.ops_committed, rep.bytes_written, rep.new_vat_lba
                            ));
                        }
                        Err(e) => {
                            guard.last_error = Some(e.clone());
                            guard.log(format!("Auto-sync error: {e}"));
                        }
                        _ => {}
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
                                let msg = "检测到外置光驱已断开连接！请重新插回光驱或安全卸载（未刻录暂存文件已受保护）";
                                g.last_error = Some(msg.into());
                                g.log(msg);
                            }
                        }
                    }
                }

                // 3. Auto-detect / auto-mount newly inserted optical disc every 3 seconds
                #[cfg(target_os = "macos")]
                if tick % 3 == 0 {
                    let (check_auto, prev_sig, mount_root, staging_root, progress, blocker) = {
                        let g = lock_state(&state_sync);
                        if g.active.is_some() || g.mount_in_progress {
                            (
                                false,
                                None,
                                g.mount_root.clone(),
                                g.staging_root.clone(),
                                Arc::clone(&g.progress),
                                g.mount_blocker.clone(),
                            )
                        } else {
                            (
                                g.auto_mount,
                                g.last_media_sig.clone(),
                                g.mount_root.clone(),
                                g.staging_root.clone(),
                                Arc::clone(&g.progress),
                                g.mount_blocker.clone(),
                            )
                        }
                    };
                    if let Ok(drives) = list_drives() {
                        if let Some(d) = drives.first() {
                            if check_auto {
                                let sig = format!(
                                    "{:x}:{}",
                                    d.registry_entry_id,
                                    d.bsd_name.as_deref().unwrap_or("raw")
                                );
                                let need_probe = prev_sig.as_deref() != Some(sig.as_str());
                                if need_probe {
                                    if let Ok(mut drv) =
                                        MacOpticalTransport::open_drive(d.registry_entry_id, true)
                                    {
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
                                            } else {
                                                drv.set_progress(Some(progress));
                                                let name = format!("{} {}", d.vendor, d.product)
                                                    .trim()
                                                    .to_string();
                                                match UdfVolume::open(AnyDevice::Physical(drv)) {
                                                    Ok(vol) => {
                                                        if let Ok(mut overlay) =
                                                            OverlayFs::open_persistent(vol, &staging_root)
                                                        {
                                                            overlay.set_prevent_medium_removal(true);
                                                            let recovered_vat = overlay
                                                                .volume_info()
                                                                .recovered_from_interrupted_burn;
                                                            let recovered_pending =
                                                                overlay.recovered_pending_count();
                                                            let label = overlay.volume_info().label.clone();
                                                            let init_snap =
                                                                CachedMountSnapshot::from_overlay(&overlay);
                                                            let mp = pick_fresh_mountpoint(&mount_root, &label);
                                                            let fs_arc = Arc::new(Mutex::new(overlay));
                                                            match MountedVolume::mount(
                                                                fs_arc,
                                                                &mp,
                                                                &label,
                                                                MountBackendChoice::Auto,
                                                            ) {
                                                                Ok(mounted) => {
                                                                    let bdesc = mounted.backend().to_string();
                                                                    let mut g = lock_state(&state_sync);
                                                                    if g.active.is_some() {
                                                                        let mut m = mounted;
                                                                        let _ = m.unmount();
                                                                    } else {
                                                                        g.detected_blank = None;
                                                                        g.last_error = None;
                                                                        g.log(format!(
                                                                            "插盘自动挂载 '{}' ({bdesc}) -> {}",
                                                                            label,
                                                                            mp.display()
                                                                        ));
                                                                        if recovered_vat {
                                                                            g.log("警告：检测到上次刻录中断，已自动回滚到上一个完整 VAT 快照");
                                                                        }
                                                                        if recovered_pending > 0 {
                                                                            g.log(format!(
                                                                                "已从上次未完成会话自动恢复 {recovered_pending} 项待刻录变更"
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
                                                                            physical_entry_id: Some(
                                                                                d.registry_entry_id,
                                                                            ),
                                                                            disconnect_warned: false,
                                                                            auto_sync_secs: 15,
                                                                            is_syncing: false,
                                                                            is_unmounting: false,
                                                                            cached_snapshot: init_snap,
                                                                        });
                                                                    }
                                                                }
                                                                Err(e) => {
                                                                    let mut g = lock_state(&state_sync);
                                                                    g.last_error = Some(e.to_string());
                                                                    g.log(format!("自动挂载失败: {e}"));
                                                                }
                                                            }
                                                        }
                                                    }
                                                    Err(e) => {
                                                        // Not a UDF volume we manage (e.g. Audio CD / ISO-9660 / non-UDF disc):
                                                        // `drv` was already dropped above, releasing exclusive SCSI access.
                                                        // Hand the BSD disk right back to macOS DiskArbitration!
                                                        let mut g = lock_state(&state_sync);
                                                        g.log(format!(
                                                            "光盘非可管理的 UDF 卷 ({e})，交还 macOS 系统挂载"
                                                        ));
                                                        if let (Some(b), Some(bsd)) =
                                                            (&blocker, &d.bsd_name)
                                                        {
                                                            b.allow_and_mount_bsd(bsd);
                                                        }
                                                    }
                                                }
                                            }
                                        } else {
                                            let mut g = lock_state(&state_sync);
                                            g.last_media_sig = None;
                                            g.detected_blank = None;
                                            if let Some(ref b) = blocker {
                                                b.clear_allowlist();
                                            }
                                        }
                                    }
                                } else if !d.has_media && d.bsd_name.is_none() && tick % 9 == 0 {
                                    if let Ok(mut drv) =
                                        MacOpticalTransport::open_drive(d.registry_entry_id, false)
                                    {
                                        if drv.test_unit_ready().is_err() {
                                            let mut g = lock_state(&state_sync);
                                            g.last_media_sig = None;
                                            g.detected_blank = None;
                                            if let Some(ref b) = blocker {
                                                b.clear_allowlist();
                                            }
                                        }
                                    }
                                }
                            }
                        } else {
                            let mut g = lock_state(&state_sync);
                            g.last_media_sig = None;
                            g.detected_blank = None;
                            if let Some(ref b) = blocker {
                                b.clear_allowlist();
                            }
                        }
                    }
                }
            }
        })?;

    let active_clients = Arc::new(AtomicUsize::new(0));
    while !shutdown.load(Ordering::Relaxed) && !DAEMON_SIGNAL_STOP.load(Ordering::Relaxed) {
        match listener.accept() {
            Ok((mut stream, _)) => {
                if active_clients.load(Ordering::SeqCst) >= MAX_CONCURRENT_CLIENTS {
                    let _ = writeln!(
                        stream,
                        "{{\"ok\":false,\"error\":\"Too many concurrent IPC clients\"}}"
                    );
                    continue;
                }
                active_clients.fetch_add(1, Ordering::SeqCst);
                let st = Arc::clone(&state_arc);
                let sh = Arc::clone(&shutdown);
                let ac = Arc::clone(&active_clients);
                let _ = thread::spawn(move || handle_client(stream, st, sh, ac));
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(40));
            }
            Err(_) => break,
        }
    }

    // Ensure SIGINT/SIGTERM also flushes staged data and unmounts cleanly!
    shutdown.store(true, Ordering::SeqCst);
    graceful_shutdown_active(&state_arc);

    let _ = sync_thread.join();
    let _ = fs::remove_file(socket_path);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{JsonRequest, read_bounded_line, sanitize_mount_dir_name};
    use std::io::Cursor;

    #[test]
    fn sanitize_mount_dir_name_blocks_traversal_and_bundles() {
        assert_eq!(sanitize_mount_dir_name(".."), "MacUDF_Disc");
        assert_eq!(sanitize_mount_dir_name("."), "MacUDF_Disc");
        assert_eq!(sanitize_mount_dir_name("   "), "MacUDF_Disc");
        assert_eq!(sanitize_mount_dir_name("Evil.app"), "Evil_app");
        assert_eq!(sanitize_mount_dir_name("Installer.pkg"), "Installer_pkg");
        assert_eq!(sanitize_mount_dir_name("../foo/bar:baz"), "foo_bar_baz");
        assert_eq!(sanitize_mount_dir_name("2026年备份-01"), "2026年备份-01");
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
}
