use std::collections::VecDeque;
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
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
use macudf_vfs::OverlayFs;

#[cfg(target_os = "macos")]
use macudf_mmc::{MacOpticalTransport, MmcDrive, OpticalMountBlocker, list_drives};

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
    fn set_write_params_incremental(&mut self, media: macudf_mmc::MediaProfile) -> macudf_mmc::Result<()> {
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
    active: Option<ActiveMountState>,
    mount_in_progress: bool,
    auto_mount: bool,
    last_media_sig: Option<String>,
    detected_blank: Option<DetectedBlankInfo>,
    progress: Arc<BurnProgress>,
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

/// Minimal zero-dependency JSON escaping & field extraction helpers for the control socket.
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

fn json_get_str(line: &str, key: &str) -> Option<String> {
    let needle = format!("\"{key}\"");
    let pos = line.find(&needle)?;
    let rest = &line[pos + needle.len()..];
    let colon = rest.find(':')?;
    let after = rest[colon + 1..].trim_start();
    if !after.starts_with('"') {
        return None;
    }
    let mut chars = after[1..].chars();
    let mut out = String::new();
    while let Some(c) = chars.next() {
        match c {
            '"' => return Some(out),
            '\\' => {
                if let Some(esc) = chars.next() {
                    match esc {
                        'n' => out.push('\n'),
                        'r' => out.push('\r'),
                        't' => out.push('\t'),
                        '"' => out.push('"'),
                        '\\' => out.push('\\'),
                        other => out.push(other),
                    }
                }
            }
            other => out.push(other),
        }
    }
    None
}

fn json_get_u64(line: &str, key: &str) -> Option<u64> {
    let needle = format!("\"{key}\"");
    let pos = line.find(&needle)?;
    let rest = &line[pos + needle.len()..];
    let colon = rest.find(':')?;
    let after = rest[colon + 1..].trim_start();
    let num_str: String = after.chars().take_while(|c| c.is_ascii_digit()).collect();
    num_str.parse().ok()
}

fn json_get_bool(line: &str, key: &str) -> Option<bool> {
    let needle = format!("\"{key}\"");
    let pos = line.find(&needle)?;
    let rest = &line[pos + needle.len()..];
    let colon = rest.find(':')?;
    let after = rest[colon + 1..].trim_start();
    if after.starts_with("true") {
        Some(true)
    } else if after.starts_with("false") {
        Some(false)
    } else {
        None
    }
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

/// Pick a fresh, non-existent mountpoint directory inside `mount_root` by inspecting only
/// `read_dir` entry names (NEVER calling `stat()`/`mkdir()` on an existing directory that may be
/// wedged by a stale macOS kernel/FSKit vnode lock).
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
        // Use non-blocking `try_lock()` so status polling NEVER stalls behind an active burn!
        // During long syncs, live BurnProgress still updates every poll while volume stats use
        // the latest cached snapshot.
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

fn handle_command(
    line: &str,
    state_arc: &Arc<Mutex<DaemonState>>,
    shutdown_flag: &Arc<AtomicBool>,
) -> String {
    let cmd = json_get_str(line, "cmd").unwrap_or_default();
    match cmd.as_str() {
        "status" => {
            let mut guard = state_arc.lock().unwrap();
            build_status_json(&mut guard)
        }
        "refresh_macfuse" => {
            invalidate_macfuse5_cache();
            let mut guard = state_arc.lock().unwrap();
            build_status_json(&mut guard)
        }
        "register_macfuse" => {
            match register_fskit_extension() {
                Ok(output) => {
                    let mut guard = state_arc.lock().unwrap();
                    guard.last_error = None;
                    if output.is_empty() {
                        guard.log("macFUSE 5 FSKit 扩展注册命令执行成功");
                    } else {
                        guard.log(format!("macFUSE 5 注册输出: {output}"));
                    }
                    build_status_json(&mut guard)
                }
                Err(e) => {
                    let mut guard = state_arc.lock().unwrap();
                    guard.last_error = Some(e.to_string());
                    guard.log(format!("macFUSE 5 注册失败: {e}"));
                    format!("{{\"ok\":false,\"error\":{}}}", json_escape(&e.to_string()))
                }
            }
        }
        "probe_drive" => {
            let idx = json_get_u64(line, "drive_index").unwrap_or(0) as usize;
            #[cfg(target_os = "macos")]
            {
                let guard = state_arc.lock().unwrap();
                if guard.active.is_some() {
                    return "{\"ok\":false,\"error\":\"Drive is currently mounted; inspect active status instead\"}".into();
                }
                drop(guard);

                let drives = match list_drives() {
                    Ok(d) => d,
                    Err(e) => return format!("{{\"ok\":false,\"error\":{}}}", json_escape(&e.to_string())),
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
            let enabled = json_get_bool(line, "enabled").unwrap_or(true);
            let mut guard = state_arc.lock().unwrap();
            guard.auto_mount = enabled;
            guard.log(if enabled {
                "已开启插盘自动挂载"
            } else {
                "已关闭插盘自动挂载"
            });
            build_status_json(&mut guard)
        }
        "format" => {
            let idx = json_get_u64(line, "drive_index").unwrap_or(0) as usize;
            let label = json_get_str(line, "label").unwrap_or_else(|| "MACUDF_DISC".into());
            #[cfg(target_os = "macos")]
            {
                let progress = {
                    let guard = state_arc.lock().unwrap();
                    if guard.active.is_some() {
                        return "{\"ok\":false,\"error\":\"Unmount active disc before formatting\"}".into();
                    }
                    Arc::clone(&guard.progress)
                };
                let drives = match list_drives() {
                    Ok(d) => d,
                    Err(e) => return format!("{{\"ok\":false,\"error\":{}}}", json_escape(&e.to_string())),
                };
                let Some(d) = drives.get(idx) else {
                    return "{\"ok\":false,\"error\":\"Drive index not found\"}".into();
                };
                let mut drv = match MacOpticalTransport::open_drive(d.registry_entry_id, true) {
                    Ok(drv) => drv,
                    Err(e) => return format!("{{\"ok\":false,\"error\":{}}}", json_escape(&e.to_string())),
                };
                drv.set_progress(Some(Arc::clone(&progress)));
                let fmt_res = UdfVolume::format_blank(drv, &label);
                progress.clear();
                match fmt_res {
                    Ok(_) => {
                        let mut guard = state_arc.lock().unwrap();
                        guard.last_error = None;
                        guard.detected_blank = None;
                        guard.last_media_sig = None;
                        guard.log(format!("Formatted blank disc as UDF 2.01 '{label}'"));
                        "{\"ok\":true}".into()
                    }
                    Err(e) => {
                        let mut guard = state_arc.lock().unwrap();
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
            let backend_str = json_get_str(line, "backend");
            let choice = parse_backend_choice(backend_str.as_deref());
            let auto_sync_secs = json_get_u64(line, "auto_sync_secs").unwrap_or(8);

            let (mount_root, progress) = {
                let mut guard = state_arc.lock().unwrap();
                if guard.active.is_some() || guard.mount_in_progress {
                    return "{\"ok\":false,\"error\":\"A disc is already mounted or mounting\"}".into();
                }
                guard.mount_in_progress = true;
                (guard.mount_root.clone(), Arc::clone(&guard.progress))
            };

            struct MountInProgressReset<'a>(&'a Arc<Mutex<DaemonState>>);
            impl Drop for MountInProgressReset<'_> {
                fn drop(&mut self) {
                    if let Ok(mut g) = self.0.lock() {
                        g.mount_in_progress = false;
                    }
                }
            }
            let _mount_guard = MountInProgressReset(state_arc);

            let open_res: Result<(AnyDevice, String, String), String> = if cmd == "mount_image" {
                let path = match json_get_str(line, "image_path") {
                    Some(p) => PathBuf::from(p),
                    None => return "{\"ok\":false,\"error\":\"missing image_path\"}".into(),
                };
                let media = json_get_str(line, "media").unwrap_or_else(|| "dvdr".into());
                let (kind, cap) = if media == "cdr" {
                    (MockMediaKind::CdR { linking_gap: false }, CDR_700M_SECTORS)
                } else {
                    (MockMediaKind::DvdR { ecc_pad: true }, DVDR_4G7_SECTORS)
                };
                MockOpticalDevice::open_file(&path, kind, cap)
                    .map(|m| {
                        let prof = kind.profile().to_string();
                        (AnyDevice::Mock(m), format!("Mock Image ({})", path.display()), prof)
                    })
                    .map_err(|e| e.to_string())
            } else {
                #[cfg(target_os = "macos")]
                {
                    let idx = json_get_u64(line, "drive_index").unwrap_or(0) as usize;
                    let drives = match list_drives() {
                        Ok(d) => d,
                        Err(e) => return format!("{{\"ok\":false,\"error\":{}}}", json_escape(&e.to_string())),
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
                                if name.is_empty() { "Optical Drive".into() } else { name },
                                prof,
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

            let (mut dev, drive_name, media_profile) = match open_res {
                Ok(v) => v,
                Err(e) => {
                    let mut guard = state_arc.lock().unwrap();
                    guard.last_error = Some(e.clone());
                    guard.log(format!("Open failed: {e}"));
                    return format!("{{\"ok\":false,\"error\":{}}}", json_escape(&e));
                }
            };
            dev.set_progress(Some(progress));

            let vol = match UdfVolume::open(dev) {
                Ok(v) => v,
                Err(e) => {
                    let mut guard = state_arc.lock().unwrap();
                    guard.last_error = Some(e.to_string());
                    guard.log(format!("UDF open failed: {e}"));
                    return format!("{{\"ok\":false,\"error\":{}}}", json_escape(&e.to_string()));
                }
            };

            let overlay = match OverlayFs::open(vol) {
                Ok(o) => o,
                Err(e) => {
                    let mut guard = state_arc.lock().unwrap();
                    guard.last_error = Some(e.to_string());
                    return format!("{{\"ok\":false,\"error\":{}}}", json_escape(&e.to_string()));
                }
            };
            let label = overlay.volume_info().label.clone();
            let initial_snapshot = CachedMountSnapshot::from_overlay(&overlay);
            let mp = pick_fresh_mountpoint(&mount_root, &label);
            let fs_arc = Arc::new(Mutex::new(overlay));

            match MountedVolume::mount(fs_arc, &mp, &label, choice) {
                Ok(mounted) => {
                    let backend_desc = mounted.backend().to_string();
                    let fb = mounted.fallback_reason().map(|s| s.to_string());
                    let mut guard = state_arc.lock().unwrap();
                    if guard.active.is_some() {
                        // Defensive re-check: never silently drop an existing active mount!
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
                    guard.active = Some(ActiveMountState {
                        mounted,
                        drive_name,
                        media_profile,
                        auto_sync_secs,
                        is_syncing: false,
                        is_unmounting: false,
                        cached_snapshot: initial_snapshot,
                    });
                    build_status_json(&mut guard)
                }
                Err(e) => {
                    let mut guard = state_arc.lock().unwrap();
                    guard.last_error = Some(e.to_string());
                    guard.log(format!("Mount failed: {e}"));
                    format!("{{\"ok\":false,\"error\":{}}}", json_escape(&e.to_string()))
                }
            }
        }
        "sync" => {
            let fs_arc = {
                let mut guard = state_arc.lock().unwrap();
                let Some(ref mut act) = guard.active else {
                    return "{\"ok\":false,\"error\":\"No mounted disc\"}".into();
                };
                if act.is_syncing || act.is_unmounting {
                    return "{\"ok\":false,\"error\":\"同步或卸载正在进行中，请稍候\"}".into();
                }
                act.is_syncing = true;
                Arc::clone(act.mounted.fs())
            };
            let sync_res = fs_arc.lock().unwrap().sync_to_disc();
            let mut guard = state_arc.lock().unwrap();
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
                    guard.last_error = Some(e.to_string());
                    guard.log(format!("Sync failed: {e}"));
                    format!("{{\"ok\":false,\"error\":{}}}", json_escape(&e.to_string()))
                }
            }
        }
        "set_auto_sync" => {
            let secs = json_get_u64(line, "secs").unwrap_or(0);
            let mut guard = state_arc.lock().unwrap();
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
            let sync_first = json_get_bool(line, "sync_first").unwrap_or(true);
            let close_session = json_get_bool(line, "close_session").unwrap_or(false);
            let finalize = json_get_bool(line, "finalize").unwrap_or(false);
            let eject = json_get_bool(line, "eject").unwrap_or(false);

            // Step 1: Reserve unmount WITHOUT taking `active` yet, so a failed sync keeps the disc
            // mounted and user staged files 100% intact!
            let (fs_arc, progress) = {
                let mut guard = state_arc.lock().unwrap();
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

            // Step 2: Freeze new mutations while keeping the mountpoint live, then sync FIRST.
            fs_arc.lock().unwrap().set_draining(true);
            if sync_first {
                progress.set_phase("正在同步缓存到光盘...");
                let sync_res = fs_arc.lock().unwrap().sync_to_disc();
                if let Err(e) = sync_res {
                    // Sync failed! Unfreeze so user can still read/copy staged files out of Finder!
                    fs_arc.lock().unwrap().set_draining(false);
                    progress.clear();
                    let err_msg = format!("同步到光盘失败，已中止卸载以保护未刻录数据：{e}");
                    let mut guard = state_arc.lock().unwrap();
                    if let Some(ref mut act) = guard.active {
                        act.is_unmounting = false;
                        act.is_syncing = false;
                    }
                    guard.last_error = Some(err_msg.clone());
                    guard.log(err_msg.clone());
                    return format!("{{\"ok\":false,\"error\":{}}}", json_escape(&err_msg));
                }
            }

            // Step 3: All staged data is now safely committed on disc (or sync_first=false).
            // Take `active`, unmount VFS cleanly, then close session / eject tray.
            let active = {
                let mut guard = state_arc.lock().unwrap();
                guard.active.take()
            };
            let Some(mut act) = active else {
                progress.clear();
                return "{\"ok\":true}".into();
            };

            progress.set_phase("正在卸载挂载点...");
            let _ = act.mounted.unmount();

            let mut err_out = None;
            if close_session || finalize || eject {
                progress.set_phase(if close_session {
                    "正在关闭会话并弹出光盘..."
                } else {
                    "正在弹出光盘..."
                });
                let mut fsg = fs_arc.lock().unwrap();
                if let Err(e) = fsg.finish_eject(close_session, finalize, eject) {
                    err_out = Some(e.to_string());
                }
            }
            drop(act);
            progress.clear();

            let mut guard = state_arc.lock().unwrap();
            if eject {
                guard.last_media_sig = None;
                guard.detected_blank = None;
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
            let active = {
                let mut guard = state_arc.lock().unwrap();
                guard.active.take()
            };
            if let Some(mut act) = active {
                let fs_arc = Arc::clone(act.mounted.fs());
                fs_arc.lock().unwrap().set_draining(true);
                let sync_res = fs_arc.lock().unwrap().sync_to_disc();
                if let Err(ref e) = sync_res {
                    let staging = fs_arc.lock().unwrap().staging_dir().display().to_string();
                    eprintln!(
                        "[macudf-daemon] WARNING: sync failed on shutdown ({e}); uncommitted staging files preserved at {staging}"
                    );
                }
                let _ = act.mounted.unmount();
                // If sync failed, OverlayFs::drop detects dirty state and preserves `staging_dir` on disk!
                drop(act);
            }
            shutdown_flag.store(true, Ordering::SeqCst);
            "{\"ok\":true}".into()
        }
        _ => format!(
            "{{\"ok\":false,\"error\":{}}}",
            json_escape(&format!("Unknown command: {cmd}"))
        ),
    }
}

fn handle_client(
    stream: UnixStream,
    state_arc: Arc<Mutex<DaemonState>>,
    shutdown_flag: Arc<AtomicBool>,
) {
    let mut writer = match stream.try_clone() {
        Ok(s) => s,
        Err(_) => return,
    };
    let reader = BufReader::new(stream);
    for line_res in reader.lines() {
        let Ok(line) = line_res else { break };
        if line.trim().is_empty() {
            continue;
        }
        let resp = handle_command(&line, &state_arc, &shutdown_flag);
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
    let _ = fs::remove_file(socket_path);
    fs::create_dir_all(mount_root)?;
    if let Some(parent) = socket_path.parent() {
        fs::create_dir_all(parent)?;
        // Restrict per-user socket directory when it is not a shared temp directory like /tmp
        if parent != Path::new("/tmp") && parent != Path::new("/private/tmp") {
            let _ = fs::set_permissions(parent, fs::Permissions::from_mode(0o700));
        }
    }

    let listener = UnixListener::bind(socket_path)?;
    let _ = fs::set_permissions(socket_path, fs::Permissions::from_mode(0o600));
    listener.set_nonblocking(true)?;

    #[cfg(target_os = "macos")]
    let _mount_blocker = OpticalMountBlocker::start();

    let shutdown = Arc::new(AtomicBool::new(false));
    let mut init_state = DaemonState {
        mount_root: mount_root.to_path_buf(),
        active: None,
        mount_in_progress: false,
        auto_mount: true,
        last_media_sig: None,
        detected_blank: None,
        progress: BurnProgress::new(),
        logs: VecDeque::new(),
        last_error: None,
    };
    init_state.log(format!(
        "Daemon listening on {} (macFUSE 5 available: {})",
        socket_path.display(),
        MountedVolume::<AnyDevice>::is_macfuse5_installed()
    ));
    let state_arc = Arc::new(Mutex::new(init_state));

    // Background idle auto-sync + disc-insertion auto-mount watcher thread
    let state_sync = Arc::clone(&state_arc);
    let shutdown_sync = Arc::clone(&shutdown);
    let sync_thread = thread::Builder::new()
        .name("macudf-autosync".into())
        .spawn(move || {
            let mut tick: u64 = 0;
            while !shutdown_sync.load(Ordering::Relaxed) {
                thread::sleep(Duration::from_secs(1));
                tick += 1;

                // 1. Idle auto-sync for currently mounted disc (non-blocking `try_lock` on fs)
                let should_sync = {
                    let mut guard = state_sync.lock().unwrap();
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
                    let res = fs_arc.lock().unwrap().sync_to_disc();
                    let mut guard = state_sync.lock().unwrap();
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
                            guard.last_error = Some(e.to_string());
                            guard.log(format!("Auto-sync error: {e}"));
                        }
                        _ => {}
                    }
                }

                // 2. Auto-detect / auto-mount newly inserted optical disc every 3 seconds
                //    (probes via SCSI TEST UNIT READY even if macOS has not created a BSD IOMedia node yet,
                //     which is common for brand-new blank CD-R/DVD-R or freshly formatted discs!)
                #[cfg(target_os = "macos")]
                if tick % 3 == 0 {
                    let (check_auto, prev_sig, mount_root, progress) = {
                        let g = state_sync.lock().unwrap();
                        if g.active.is_some() || g.mount_in_progress {
                            (false, None, g.mount_root.clone(), Arc::clone(&g.progress))
                        } else {
                            (
                                g.auto_mount,
                                g.last_media_sig.clone(),
                                g.mount_root.clone(),
                                Arc::clone(&g.progress),
                            )
                        }
                    };
                    if let Ok(drives) = list_drives() {
                        if let Some(d) = drives.first() {
                            if check_auto {
                                // Only re-probe when drive has not been handled yet or its BSD node changed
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
                                            state_sync.lock().unwrap().last_media_sig = Some(sig);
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
                                                let mut g = state_sync.lock().unwrap();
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
                                                if let Ok(vol) = UdfVolume::open(AnyDevice::Physical(drv)) {
                                                    if let Ok(overlay) = OverlayFs::open(vol) {
                                                        let label = overlay.volume_info().label.clone();
                                                        let init_snap = CachedMountSnapshot::from_overlay(&overlay);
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
                                                                let mut g = state_sync.lock().unwrap();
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
                                                                    g.active = Some(ActiveMountState {
                                                                        mounted,
                                                                        drive_name: if name.is_empty() {
                                                                            "Optical Drive".into()
                                                                        } else {
                                                                            name
                                                                        },
                                                                        media_profile: prof,
                                                                        auto_sync_secs: 15,
                                                                        is_syncing: false,
                                                                        is_unmounting: false,
                                                                        cached_snapshot: init_snap,
                                                                    });
                                                                }
                                                            }
                                                            Err(e) => {
                                                                let mut g = state_sync.lock().unwrap();
                                                                g.last_error = Some(e.to_string());
                                                                g.log(format!("自动挂载失败: {e}"));
                                                            }
                                                        }
                                                    }
                                                }
                                            }
                                        } else {
                                            // No disc in tray -> reset signature so next inserted disc triggers auto-mount!
                                            let mut g = state_sync.lock().unwrap();
                                            g.last_media_sig = None;
                                            g.detected_blank = None;
                                        }
                                    }
                                } else if !d.has_media && d.bsd_name.is_none() {
                                    // Periodically verify if disc was removed when no BSD node exists
                                    if tick % 9 == 0 {
                                        if let Ok(mut drv) =
                                            MacOpticalTransport::open_drive(d.registry_entry_id, false)
                                        {
                                            if drv.test_unit_ready().is_err() {
                                                let mut g = state_sync.lock().unwrap();
                                                g.last_media_sig = None;
                                                g.detected_blank = None;
                                            }
                                        }
                                    }
                                }
                            }
                        } else {
                            let mut g = state_sync.lock().unwrap();
                            g.last_media_sig = None;
                            g.detected_blank = None;
                        }
                    }
                }
            }
        })?;

    while !shutdown.load(Ordering::Relaxed) {
        match listener.accept() {
            Ok((stream, _)) => {
                let st = Arc::clone(&state_arc);
                let sh = Arc::clone(&shutdown);
                let _ = thread::spawn(move || handle_client(stream, st, sh));
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(40));
            }
            Err(_) => break,
        }
    }

    let _ = sync_thread.join();
    let _ = fs::remove_file(socket_path);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::sanitize_mount_dir_name;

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
}
