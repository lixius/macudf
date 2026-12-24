use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use macudf_mmc::{OpticalDevice, SECTOR_SIZE};
use macudf_udf::ecma167::UdfTimestamp;
use macudf_udf::{
    TreeCommitOutcome, TreeCommitPlan, TreeDirChild, TreeDirWrite, TreeFileSource, TreeFileWrite,
    UdfError, UdfVolume, VolumeInfo, validate_udf_filename,
};

use crate::error::{Result, VfsError};
use crate::junk::is_macos_junk_name;

pub const ROOT_INO: u64 = 1;

const READ_CACHE_CHUNK_BYTES: usize = 64 * 1024;
const READ_CACHE_MAX_CHUNKS: usize = 512; // 32 MiB hard memory cap
const JOURNAL_FILENAME: &str = "pending_manifest.tsv";
const JOURNAL_DEBOUNCE: Duration = Duration::from_millis(250);

static STAGING_SEQ: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VFileType {
    Directory,
    RegularFile,
}

#[derive(Debug, Clone, Copy)]
pub struct VAttr {
    pub ino: u64,
    pub kind: VFileType,
    pub size: u64,
    pub mode: u32,
    pub nlink: u32,
    pub atime_sec: i64,
    pub mtime_sec: i64,
    pub ctime_sec: i64,
}

#[derive(Debug, Clone, Copy)]
pub struct VStatFs {
    pub block_size: u64,
    pub total_blocks: u64,
    pub free_blocks: u64,
    pub avail_blocks: u64,
    pub total_files: u64,
    pub free_files: u64,
}

#[derive(Debug, Clone)]
pub struct PendingSummary {
    pub created_dirs: Vec<String>,
    pub added_files: Vec<(String, u64)>,
    pub modified_files: Vec<(String, u64)>,
    pub renamed_paths: Vec<(String, String)>,
    pub deleted_paths: Vec<String>,
    pub total_staged_bytes: u64,
    pub last_write_age_secs: Option<u64>,
}

impl PendingSummary {
    pub fn is_dirty(&self) -> bool {
        !self.created_dirs.is_empty()
            || !self.added_files.is_empty()
            || !self.modified_files.is_empty()
            || !self.renamed_paths.is_empty()
            || !self.deleted_paths.is_empty()
    }

    pub fn change_count(&self) -> usize {
        self.created_dirs.len()
            + self.added_files.len()
            + self.modified_files.len()
            + self.renamed_paths.len()
            + self.deleted_paths.len()
    }
}

#[derive(Debug, Clone)]
pub struct SyncReport {
    pub ops_committed: usize,
    pub bytes_written: u64,
    pub new_vat_lba: Option<u32>,
    pub new_nwa: u32,
    pub free_blocks: u32,
}

/// Bounded 32 MiB in-memory LRU chunk cache for `OnDisc` range reads (64 KiB chunks).
/// Eliminates both whole-file reads into RAM and unbounded `$TMPDIR` read-cache growth.
struct ReadChunkCache {
    tick: u64,
    entries: HashMap<(u32, u64), (u64, Vec<u8>)>,
}

impl ReadChunkCache {
    fn new() -> Self {
        Self {
            tick: 0,
            entries: HashMap::new(),
        }
    }

    fn get(&mut self, v_lbn: u32, chunk_idx: u64) -> Option<&[u8]> {
        self.tick = self.tick.wrapping_add(1);
        let t = self.tick;
        self.entries.get_mut(&(v_lbn, chunk_idx)).map(|(last, buf)| {
            *last = t;
            buf.as_slice()
        })
    }

    fn insert(&mut self, v_lbn: u32, chunk_idx: u64, data: Vec<u8>) {
        if self.entries.len() >= READ_CACHE_MAX_CHUNKS && !self.entries.contains_key(&(v_lbn, chunk_idx)) {
            if let Some(evict_key) = self
                .entries
                .iter()
                .min_by_key(|(_, (t, _))| *t)
                .map(|(k, _)| *k)
            {
                self.entries.remove(&evict_key);
            }
        }
        self.tick = self.tick.wrapping_add(1);
        self.entries.insert((v_lbn, chunk_idx), (self.tick, data));
    }

    fn invalidate_v_lbn(&mut self, v_lbn: u32) {
        self.entries.retain(|&(v, _), _| v != v_lbn);
    }
}

#[derive(Debug, Clone)]
enum FileBacking {
    /// Stored only on the optical disc (range-read on demand through `ReadChunkCache`).
    OnDisc,
    /// Stored in a local temp file inside `staging_dir` (staged write / CoW modified file).
    StagedFile(PathBuf),
    /// Ephemeral RAM-only macOS junk file (`.DS_Store`, `._*`, etc.) — never committed to disc.
    EphemeralRam(Vec<u8>),
}

#[derive(Debug, Clone)]
struct VNode {
    ino: u64,
    parent: u64,
    name: String,
    kind: VFileType,
    size: u64,
    mtime_sec: i64,
    /// Virtual LBN on optical disc as of last commit (`None` if newly created since last commit).
    origin_v_lbn: Option<u32>,
    /// UDF UniqueID on optical disc as of last commit (`None` if newly created).
    origin_unique_id: Option<u64>,
    /// Path on optical disc as of last commit (`None` if newly created since last commit).
    origin_disc_path: Option<String>,
    /// True if THIS node itself is an ephemeral macOS junk root (e.g. `.DS_Store`, `.Trashes`, `._*`).
    /// Effective ephemeral status is computed dynamically by walking ancestors up to `ROOT_INO`.
    ephemeral_root: bool,
    /// True if file payload was created or modified locally and must be burned on sync.
    content_dirty: bool,
    /// Monotonic counter incremented on every content write/truncate so concurrent writes during
    /// a lock-free background burn are never marked clean when that burn finishes!
    content_version: u64,
    /// True while the current `StagedFile` is hard-linked to an in-flight burn snapshot; any
    /// concurrent mutation must CoW-fork to a new staging file before writing.
    frozen_for_sync: bool,
    /// Directory children: name -> child ino.
    children: BTreeMap<String, u64>,
    /// File payload backing (for RegularFile).
    backing: Option<FileBacking>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct CommittedDirState {
    parent_v_lbn: u32,
    children: BTreeMap<String, (u32, VFileType)>,
}

struct SyncSnapshot {
    live_inos: Vec<u64>,
    burned_paths: HashMap<u64, String>,
    burned_kinds: HashMap<u64, VFileType>,
    burned_versions: HashMap<u64, u64>,
    burned_dir_parents: HashMap<u64, u64>,
    burned_dir_children: HashMap<u64, Vec<(String, u64, VFileType)>>,
    overwritten_v_lbns: Vec<u32>,
    freed_v_lbns: Vec<u32>,
    logical_change_count: usize,
}

/// Self-contained burn job prepared under `OverlayFs` lock (Phase 1) and executed completely
/// WITHOUT holding `Mutex<OverlayFs>` (Phase 2), keeping Finder browsing/staging/status responsive!
pub struct PreparedSync<D: OpticalDevice> {
    volume: UdfVolume<D>,
    plan: TreeCommitPlan,
    snapshot: SyncSnapshot,
    inflight_files: Vec<PathBuf>,
}

impl<D: OpticalDevice> PreparedSync<D> {
    /// Execute the streaming optical burn with ZERO VFS locks held!
    /// Always returns `CompletedSync<D>` carrying the `UdfVolume<D>` back to `OverlayFs::finish_sync`,
    /// even if an unexpected panic occurs inside the burn path.
    pub fn execute(mut self) -> CompletedSync<D> {
        let mut panicked = false;
        let res = match catch_unwind(AssertUnwindSafe(|| {
            let outcome = self.volume.commit_tree(&self.plan)?;
            let vol_info = self.volume.info()?;
            Ok((outcome, vol_info))
        })) {
            Ok(r) => r,
            Err(_) => {
                panicked = true;
                Err(VfsError::InvalidInput(
                    "Internal burn panic recovered; volume switched to read-only and staged files preserved"
                        .into(),
                ))
            }
        };
        CompletedSync {
            volume: self.volume,
            result: res,
            panicked,
            snapshot: self.snapshot,
            inflight_files: self.inflight_files,
        }
    }
}

/// Result of Phase 2 (`PreparedSync::execute`), passed back to `OverlayFs::finish_sync` (Phase 3).
pub struct CompletedSync<D: OpticalDevice> {
    volume: UdfVolume<D>,
    result: Result<(TreeCommitOutcome, VolumeInfo)>,
    panicked: bool,
    snapshot: SyncSnapshot,
    inflight_files: Vec<PathBuf>,
}

fn now_unix_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

fn udf_ts_to_unix(ts: UdfTimestamp) -> i64 {
    let mut y = ts.year as i64;
    let m = ts.month as i64;
    let d = ts.day as i64;
    if y < 1970 || !(1..=12).contains(&m) || !(1..=31).contains(&d) {
        return 0;
    }
    if m <= 2 {
        y -= 1;
    }
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400);
    let mp = if m > 2 { m - 3 } else { m + 9 };
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    days * 86_400 + (ts.hour as i64) * 3600 + (ts.minute as i64) * 60 + (ts.second as i64)
}

fn validate_non_ephemeral_name(name: &str) -> Result<()> {
    match validate_udf_filename(name) {
        Ok(_) => Ok(()),
        Err(UdfError::NameTooLong(_)) => Err(VfsError::NameTooLong),
        Err(_) => Err(VfsError::InvalidInput(name.into())),
    }
}

fn file_burn_cost_bytes(file_size: u64) -> u64 {
    let bs = SECTOR_SIZE as u64;
    if file_size <= (SECTOR_SIZE - 216) as u64 {
        bs
    } else {
        file_size.div_ceil(bs).saturating_mul(bs).saturating_add(bs)
    }
}

fn escape_tsv(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '\t' => out.push_str("\\t"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            other => out.push(other),
        }
    }
    out
}

fn unescape_tsv(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        if c == '\\' {
            match chars.next() {
                Some('\\') => out.push('\\'),
                Some('t') => out.push('\t'),
                Some('n') => out.push('\n'),
                Some('r') => out.push('\r'),
                Some(other) => out.push(other),
                None => out.push('\\'),
            }
        } else {
            out.push(c);
        }
    }
    out
}

/// Overlay POSIX virtual filesystem over `UdfVolume<D>`:
/// - Range reads through a bounded 32 MiB LRU chunk cache (no whole-file RAM / `$TMPDIR` spikes)
/// - Instant local writes / renames / deletes staged in local files with persistent journal recovery
/// - Ephemeral RAM isolation for macOS junk files (`.DS_Store`, `._*`, `.Spotlight-V100`, `.Trashes`, etc.)
/// - 3-phase lock-free streaming VAT commit (`prepare_sync` -> `execute` -> `finish_sync`)
pub struct OverlayFs<D: OpticalDevice> {
    volume: Option<UdfVolume<D>>,
    vol_info: VolumeInfo,
    volume_fingerprint: String,
    read_only: bool,
    draining: bool,
    drain_write_rejected: bool,
    open_write_handles: u32,
    sync_in_flight: bool,
    sync_gen: u64,
    staging_dir: PathBuf,
    persistent_staging: bool,
    journal_dirty: bool,
    journal_mismatch: bool,
    last_journal_flush: Option<Instant>,
    recovered_pending_count: usize,
    next_ino: u64,
    next_stage_file_seq: u64,
    root_v_lbn: u32,
    root_unique_id: u64,
    nodes: HashMap<u64, VNode>,
    committed_dirs: HashMap<u32, CommittedDirState>,
    committed_nodes: HashMap<u32, (String, VFileType)>,
    read_cache: ReadChunkCache,
    last_write_at: Option<Instant>,
}

impl<D: OpticalDevice> Drop for OverlayFs<D> {
    fn drop(&mut self) {
        if self.pending_summary().is_dirty() {
            let _ = self.persist_journal();
            eprintln!(
                "[macudf-vfs] WARNING: preserving uncommitted staging directory at {}",
                self.staging_dir.display()
            );
        } else if !self.journal_mismatch {
            let _ = fs::remove_dir_all(&self.staging_dir);
        } else {
            eprintln!(
                "[macudf-vfs] WARNING: preserving mismatched staging directory at {}",
                self.staging_dir.display()
            );
        }
    }
}

impl<D: OpticalDevice> OverlayFs<D> {
    /// Open an existing UDF volume using an isolated temporary staging directory.
    pub fn open(volume: UdfVolume<D>) -> Result<Self> {
        let seq = STAGING_SEQ.fetch_add(1, Ordering::Relaxed);
        let staging_dir = std::env::temp_dir().join(format!(
            "macudf-stage-{}-{}",
            std::process::id(),
            seq
        ));
        Self::open_internal(volume, staging_dir, false)
    }

    /// Open an existing UDF volume using a persistent per-disc staging directory under `staging_root`.
    /// If uncommitted staged changes remain from a previous crash/kill for the same disc, they are
    /// automatically recovered into the overlay tree!
    pub fn open_persistent(volume: UdfVolume<D>, staging_root: &Path) -> Result<Self> {
        let fp = volume.volume_fingerprint();
        let staging_dir = staging_root.join(format!("disc-{fp}"));
        Self::open_internal(volume, staging_dir, true)
    }

    fn open_internal(
        mut volume: UdfVolume<D>,
        staging_dir: PathBuf,
        persistent_staging: bool,
    ) -> Result<Self> {
        let vol_info = volume.info()?;
        let volume_fingerprint = volume.volume_fingerprint();
        let read_only = vol_info.closed
            || !vol_info.is_vat
            || vol_info.udf_revision < 0x0200
            || vol_info.recovered_from_interrupted_burn;

        let root_v_lbn = volume.root_virtual_lbn();
        let root_unique_id = volume.root_unique_id().unwrap_or(0);
        volume.observe_unique_id(root_unique_id);

        fs::create_dir_all(&staging_dir)?;

        let mut fs_obj = Self {
            volume: Some(volume),
            vol_info,
            volume_fingerprint,
            read_only,
            draining: false,
            drain_write_rejected: false,
            open_write_handles: 0,
            sync_in_flight: false,
            sync_gen: 0,
            staging_dir,
            persistent_staging,
            journal_dirty: false,
            journal_mismatch: false,
            last_journal_flush: None,
            recovered_pending_count: 0,
            next_ino: ROOT_INO + 1,
            next_stage_file_seq: 1,
            root_v_lbn,
            root_unique_id,
            nodes: HashMap::new(),
            committed_dirs: HashMap::new(),
            committed_nodes: HashMap::new(),
            read_cache: ReadChunkCache::new(),
            last_write_at: None,
        };

        fs_obj.nodes.insert(
            ROOT_INO,
            VNode {
                ino: ROOT_INO,
                parent: ROOT_INO,
                name: String::new(),
                kind: VFileType::Directory,
                size: 0,
                mtime_sec: now_unix_secs(),
                origin_v_lbn: Some(root_v_lbn),
                origin_unique_id: Some(root_unique_id),
                origin_disc_path: Some("/".into()),
                ephemeral_root: false,
                content_dirty: false,
                content_version: 0,
                frozen_for_sync: false,
                children: BTreeMap::new(),
                backing: None,
            },
        );

        fs_obj.load_disc_tree(ROOT_INO, root_v_lbn, root_v_lbn, "/")?;
        fs_obj.inject_ephemeral_file(ROOT_INO, ".metadata_never_index", Vec::new());

        if persistent_staging && !read_only {
            fs_obj.recover_from_journal();
        }

        Ok(fs_obj)
    }

    fn vol_mut(&mut self) -> Result<&mut UdfVolume<D>> {
        self.volume.as_mut().ok_or(VfsError::Busy)
    }

    pub fn volume_info(&self) -> &VolumeInfo {
        &self.vol_info
    }

    pub fn staging_dir(&self) -> &Path {
        &self.staging_dir
    }

    pub fn recovered_pending_count(&self) -> usize {
        self.recovered_pending_count
    }

    pub fn journal_mismatch(&self) -> bool {
        self.journal_mismatch
    }

    pub fn is_read_only(&self) -> bool {
        self.read_only
    }

    pub fn set_draining(&mut self, draining: bool) {
        self.draining = draining;
        if draining {
            self.drain_write_rejected = false;
            if self.persistent_staging && self.journal_dirty {
                let _ = self.persist_journal();
            }
        }
    }

    pub fn is_draining(&self) -> bool {
        self.draining
    }

    pub fn take_drain_write_rejected(&mut self) -> bool {
        std::mem::replace(&mut self.drain_write_rejected, false)
    }

    pub fn inc_open_write_handles(&mut self) {
        self.open_write_handles = self.open_write_handles.saturating_add(1);
    }

    pub fn dec_open_write_handles(&mut self) {
        self.open_write_handles = self.open_write_handles.saturating_sub(1);
    }

    pub fn open_write_handles(&self) -> u32 {
        self.open_write_handles
    }

    /// True if a client currently holds an open writable handle (FUSE3) or wrote non-ephemeral
    /// data within `quiet_window` (covers stateless NFSv3 as well as FUSE3).
    pub fn is_actively_writing(&self, quiet_window: Duration) -> bool {
        self.open_write_handles > 0
            || self
                .last_write_at
                .is_some_and(|t| t.elapsed() < quiet_window)
    }

    /// Flush debounced persistent staging journal if any metadata changes are pending.
    pub fn flush_journal_if_dirty(&mut self) {
        if self.persistent_staging && self.journal_dirty {
            let _ = self.persist_journal();
        }
    }

    pub fn is_sync_in_flight(&self) -> bool {
        self.sync_in_flight
    }

    /// Lock/unlock physical tray eject button on the underlying drive (no-op if drive is busy burning).
    pub fn set_prevent_medium_removal(&mut self, prevent: bool) {
        if let Some(vol) = self.volume.as_mut() {
            let _ = vol.device().prevent_medium_removal(prevent);
        }
    }

    fn mutations_disallowed(&self) -> bool {
        self.read_only || self.draining
    }

    fn check_writable(&mut self) -> Result<()> {
        if self.draining {
            self.drain_write_rejected = true;
            return Err(VfsError::ReadOnly);
        }
        if self.read_only {
            return Err(VfsError::ReadOnly);
        }
        Ok(())
    }

    fn is_effectively_ephemeral(&self, ino: u64) -> bool {
        let mut cur = ino;
        for _ in 0..512 {
            let Some(n) = self.nodes.get(&cur) else {
                return false;
            };
            if n.ephemeral_root {
                return true;
            }
            if cur == ROOT_INO {
                return false;
            }
            cur = n.parent;
        }
        false
    }

    /// Total payload bytes of currently visible (non-deleted, non-ephemeral) files already recorded on disc.
    pub fn live_on_disc_bytes(&self) -> u64 {
        let mut total = 0u64;
        self.visit_live_nodes(ROOT_INO, &mut |n| {
            if n.kind == VFileType::RegularFile && matches!(n.backing, Some(FileBacking::OnDisc)) {
                total = total.saturating_add(n.size);
            }
        });
        total
    }

    pub fn last_write_instant(&self) -> Option<Instant> {
        self.last_write_at
    }

    pub fn into_volume(mut self) -> UdfVolume<D> {
        self.volume.take().expect("UdfVolume already extracted")
    }

    fn alloc_ino(&mut self) -> u64 {
        let ino = self.next_ino;
        self.next_ino += 1;
        ino
    }

    fn alloc_stage_path(&mut self, ino: u64, prefix: &str) -> PathBuf {
        let seq = self.next_stage_file_seq;
        self.next_stage_file_seq += 1;
        self.staging_dir.join(format!("{prefix}_{ino}_{seq}.bin"))
    }

    fn load_disc_tree(
        &mut self,
        dir_ino: u64,
        dir_v_lbn: u32,
        parent_v_lbn: u32,
        disc_dir_path: &str,
    ) -> Result<()> {
        let entries = self.vol_mut()?.list_dir(disc_dir_path, false)?;
        let mut dir_children_state: BTreeMap<String, (u32, VFileType)> = BTreeMap::new();

        for entry in entries {
            self.vol_mut()?.observe_unique_id(entry.unique_id);
            let child_path = if disc_dir_path == "/" {
                format!("/{}", entry.name)
            } else {
                format!("{}/{}", disc_dir_path, entry.name)
            };
            let ino = self.alloc_ino();
            let mtime_sec = udf_ts_to_unix(entry.modify_time);
            let kind = if entry.is_dir {
                VFileType::Directory
            } else {
                VFileType::RegularFile
            };
            let node = VNode {
                ino,
                parent: dir_ino,
                name: entry.name.clone(),
                kind,
                size: entry.size,
                mtime_sec,
                origin_v_lbn: Some(entry.virtual_lbn),
                origin_unique_id: Some(entry.unique_id),
                origin_disc_path: Some(child_path.clone()),
                ephemeral_root: false,
                content_dirty: false,
                content_version: 0,
                frozen_for_sync: false,
                children: BTreeMap::new(),
                backing: if entry.is_dir {
                    None
                } else {
                    Some(FileBacking::OnDisc)
                },
            };
            dir_children_state.insert(entry.name.clone(), (entry.virtual_lbn, kind));
            self.committed_nodes
                .insert(entry.virtual_lbn, (child_path.clone(), kind));
            self.nodes.insert(ino, node);
            if let Some(parent_node) = self.nodes.get_mut(&dir_ino) {
                parent_node.children.insert(entry.name, ino);
            }

            if entry.is_dir {
                self.load_disc_tree(ino, entry.virtual_lbn, dir_v_lbn, &child_path)?;
            }
        }

        self.committed_dirs.insert(
            dir_v_lbn,
            CommittedDirState {
                parent_v_lbn,
                children: dir_children_state,
            },
        );
        Ok(())
    }

    fn collect_snapshot_nodes(&self, dir_ino: u64, out: &mut Vec<u64>) {
        let Some(node) = self.nodes.get(&dir_ino) else {
            return;
        };
        if node.ephemeral_root {
            return;
        }
        if dir_ino != ROOT_INO {
            out.push(dir_ino);
        }
        if node.kind == VFileType::Directory {
            for &child_ino in node.children.values() {
                self.collect_snapshot_nodes(child_ino, out);
            }
        }
    }

    /// Persist an atomic live-tree snapshot (`v2`) keyed by `origin_v_lbn` and bound to the
    /// current disc fingerprint + VAT ICB LBA so recovery is exact across delete-recreate,
    /// swap renames, and directory replacements without ever replaying stale operations onto
    /// a disc whose VAT advanced externally.
    fn persist_journal(&mut self) -> Result<()> {
        let journal_path = self.staging_dir.join(JOURNAL_FILENAME);
        if !self.pending_summary().is_dirty() {
            let _ = fs::remove_file(&journal_path);
            self.journal_dirty = false;
            self.last_journal_flush = Some(Instant::now());
            return Ok(());
        }

        let vat_str = self
            .vol_info
            .vat_icb_lba
            .map(|v| v.to_string())
            .unwrap_or_else(|| "-".into());
        let mut lines = String::new();
        lines.push_str(&format!(
            "H\tv2\t{}\t{}\t{}\n",
            escape_tsv(&self.volume_fingerprint),
            vat_str,
            self.vol_info.next_writable_address
        ));

        let mut live_inos = Vec::new();
        self.collect_snapshot_nodes(ROOT_INO, &mut live_inos);
        for ino in live_inos {
            let Some(n) = self.nodes.get(&ino) else {
                continue;
            };
            let kind_ch = match n.kind {
                VFileType::Directory => "D",
                VFileType::RegularFile => "F",
            };
            let origin_str = n
                .origin_v_lbn
                .map(|v| v.to_string())
                .unwrap_or_else(|| "-".into());
            let staged_str = match (n.kind, n.backing.as_ref()) {
                (VFileType::RegularFile, Some(FileBacking::StagedFile(sp)))
                    if n.origin_v_lbn.is_none() || n.content_dirty =>
                {
                    sp.file_name()
                        .and_then(|f| f.to_str())
                        .map(escape_tsv)
                        .unwrap_or_else(|| "-".into())
                }
                _ => "-".into(),
            };
            lines.push_str(&format!(
                "N\t{}\t{}\t{}\t{}\t{}\t{}\t{}\n",
                n.ino,
                n.parent,
                kind_ch,
                origin_str,
                n.mtime_sec,
                escape_tsv(&n.name),
                staged_str
            ));
        }

        let tmp_path = self.staging_dir.join("pending_manifest.tmp");
        fs::write(&tmp_path, lines.as_bytes())?;
        fs::rename(&tmp_path, &journal_path)?;
        self.journal_dirty = false;
        self.last_journal_flush = Some(Instant::now());
        Ok(())
    }

    fn mark_journal_dirty(&mut self) {
        if !self.persistent_staging {
            return;
        }
        self.journal_dirty = true;
        let should_flush = self
            .last_journal_flush
            .map_or(true, |t| t.elapsed() >= JOURNAL_DEBOUNCE);
        if should_flush {
            let _ = self.persist_journal();
        }
    }

    fn archive_mismatched_journal(&mut self, reason: &str) {
        let journal_path = self.staging_dir.join(JOURNAL_FILENAME);
        let backup = self
            .staging_dir
            .join(format!("pending_manifest.mismatch.{}.tsv", now_unix_secs()));
        let _ = fs::rename(&journal_path, &backup);
        self.journal_mismatch = true;
        eprintln!(
            "[macudf-vfs] WARNING: staging journal skipped ({reason}); original preserved at {}",
            backup.display()
        );
    }

    fn recover_from_journal(&mut self) {
        let journal_path = self.staging_dir.join(JOURNAL_FILENAME);
        let Ok(content) = fs::read_to_string(&journal_path) else {
            return;
        };

        let mut lines_iter = content.lines().filter(|l| !l.trim().is_empty());
        let Some(header_line) = lines_iter.next() else {
            return;
        };
        let hdr: Vec<&str> = header_line.split('\t').collect();
        if hdr.len() < 5 || hdr[0] != "H" || hdr[1] != "v2" {
            self.archive_mismatched_journal("unsupported or legacy journal header");
            return;
        }

        let hdr_fp = unescape_tsv(hdr[2]);
        let hdr_vat: Option<u32> = if hdr[3] == "-" {
            None
        } else {
            match hdr[3].parse::<u32>() {
                Ok(v) => Some(v),
                Err(_) => {
                    self.archive_mismatched_journal("invalid VAT LBA in journal header");
                    return;
                }
            }
        };
        let hdr_nwa: u32 = match hdr[4].parse::<u32>() {
            Ok(v) => v,
            Err(_) => {
                self.archive_mismatched_journal("invalid NWA in journal header");
                return;
            }
        };

        if hdr_fp != self.volume_fingerprint {
            self.archive_mismatched_journal("volume fingerprint mismatch");
            return;
        }
        let vat_matches = match self.vol_info.vat_icb_lba {
            Some(cur_vat) => hdr_vat == Some(cur_vat),
            None => hdr_vat.is_none() && hdr_nwa == self.vol_info.next_writable_address,
        };
        if !vat_matches {
            self.archive_mismatched_journal("disc VAT advanced since journal was written");
            return;
        }

        // Index freshly loaded on-disc committed nodes by origin_v_lbn before replacing live tree.
        let mut disc_by_v_lbn: HashMap<u32, (VFileType, u64, u64, String)> = HashMap::new();
        for n in self.nodes.values() {
            if n.ino == ROOT_INO || n.ephemeral_root {
                continue;
            }
            if let (Some(v), Some(path)) = (n.origin_v_lbn, n.origin_disc_path.as_ref()) {
                disc_by_v_lbn.insert(
                    v,
                    (n.kind, n.origin_unique_id.unwrap_or(0), n.size, path.clone()),
                );
            }
        }

        struct SnapNode {
            snap_ino: u64,
            snap_parent: u64,
            kind: VFileType,
            origin_v_lbn: Option<u32>,
            mtime_sec: i64,
            name: String,
            staged_fname: Option<String>,
        }

        let mut snap_nodes: Vec<SnapNode> = Vec::new();
        for line in lines_iter {
            let parts: Vec<&str> = line.split('\t').collect();
            if parts.len() < 8 || parts[0] != "N" {
                continue;
            }
            let Ok(snap_ino) = parts[1].parse::<u64>() else {
                continue;
            };
            let Ok(snap_parent) = parts[2].parse::<u64>() else {
                continue;
            };
            let kind = match parts[3] {
                "D" => VFileType::Directory,
                "F" => VFileType::RegularFile,
                _ => continue,
            };
            let origin_v_lbn = if parts[4] == "-" {
                None
            } else {
                match parts[4].parse::<u32>() {
                    Ok(v) => Some(v),
                    Err(_) => {
                        self.archive_mismatched_journal("invalid origin_v_lbn in journal");
                        return;
                    }
                }
            };
            let mtime_sec = parts[5].parse::<i64>().unwrap_or_else(|_| now_unix_secs());
            let name = unescape_tsv(parts[6]);
            if validate_non_ephemeral_name(&name).is_err() {
                continue;
            }
            let staged_fname = if parts[7] == "-" {
                None
            } else {
                let f = unescape_tsv(parts[7]);
                if f.is_empty() || f.contains('/') || f.contains('\\') || f == "." || f == ".." {
                    continue;
                }
                Some(f)
            };

            if let Some(v) = origin_v_lbn {
                match disc_by_v_lbn.get(&v) {
                    Some((disc_kind, _, _, _)) if *disc_kind == kind => {}
                    _ => {
                        self.archive_mismatched_journal("journal references unknown on-disc vLBN");
                        return;
                    }
                }
            }

            snap_nodes.push(SnapNode {
                snap_ino,
                snap_parent,
                kind,
                origin_v_lbn,
                mtime_sec,
                name,
                staged_fname,
            });
        }

        // Rebuild live tree cleanly from snapshot while preserving self.committed_nodes/committed_dirs!
        self.nodes.retain(|&k, _| k == ROOT_INO);
        if let Some(root) = self.nodes.get_mut(&ROOT_INO) {
            root.children.clear();
        }
        self.inject_ephemeral_file(ROOT_INO, ".metadata_never_index", Vec::new());

        let mut ino_map: HashMap<u64, u64> = HashMap::new();
        ino_map.insert(ROOT_INO, ROOT_INO);
        let mut used_v_lbns: HashSet<u32> = HashSet::new();

        for sn in snap_nodes {
            let Some(&parent_ino) = ino_map.get(&sn.snap_parent) else {
                continue;
            };
            let parent_ok = self.nodes.get(&parent_ino).is_some_and(|p| {
                p.kind == VFileType::Directory && !p.children.contains_key(&sn.name)
            });
            if !parent_ok {
                continue;
            }

            let disc_info = sn.origin_v_lbn.and_then(|v| {
                if used_v_lbns.insert(v) {
                    disc_by_v_lbn.get(&v).map(|d| (v, d.1, d.2, d.3.clone()))
                } else {
                    None
                }
            });

            let (origin_v_lbn, origin_unique_id, origin_disc_path, size, content_dirty, content_version, backing) =
                match sn.kind {
                    VFileType::Directory => match disc_info {
                        Some((v, uid, _, disc_path)) => (
                            Some(v),
                            Some(uid),
                            Some(disc_path),
                            0,
                            false,
                            0,
                            None,
                        ),
                        None => (None, None, None, 0, false, 0, None),
                    },
                    VFileType::RegularFile => {
                        let staged_meta = sn.staged_fname.as_ref().and_then(|fname| {
                            let sp = self.staging_dir.join(fname);
                            fs::metadata(&sp).ok().map(|m| (sp, m.len()))
                        });
                        match (staged_meta, disc_info) {
                            (Some((sp, len)), Some((v, uid, _, disc_path))) => (
                                Some(v),
                                Some(uid),
                                Some(disc_path),
                                len,
                                true,
                                1,
                                Some(FileBacking::StagedFile(sp)),
                            ),
                            (Some((sp, len)), None) => (
                                None,
                                None,
                                None,
                                len,
                                true,
                                1,
                                Some(FileBacking::StagedFile(sp)),
                            ),
                            (None, Some((v, uid, disc_size, disc_path))) => (
                                Some(v),
                                Some(uid),
                                Some(disc_path),
                                disc_size,
                                false,
                                0,
                                Some(FileBacking::OnDisc),
                            ),
                            (None, None) => continue,
                        }
                    }
                };

            let ino = self.alloc_ino();
            let node = VNode {
                ino,
                parent: parent_ino,
                name: sn.name.clone(),
                kind: sn.kind,
                size,
                mtime_sec: sn.mtime_sec,
                origin_v_lbn,
                origin_unique_id,
                origin_disc_path,
                ephemeral_root: false,
                content_dirty,
                content_version,
                frozen_for_sync: false,
                children: BTreeMap::new(),
                backing,
            };
            self.nodes.insert(ino, node);
            if let Some(p) = self.nodes.get_mut(&parent_ino) {
                p.children.insert(sn.name, ino);
            }
            ino_map.insert(sn.snap_ino, ino);
        }

        // Advance stage file sequence beyond all existing stage files to prevent filename collisions
        if let Ok(rd) = fs::read_dir(&self.staging_dir) {
            let mut max_seq: u64 = 0;
            let mut count: u64 = 0;
            for entry in rd.flatten() {
                count += 1;
                if let Some(fname) = entry.file_name().to_str() {
                    if let Some(stem) = fname.strip_suffix(".bin") {
                        if let Some((_, tail)) = stem.rsplit_once('_') {
                            if let Ok(seq) = tail.parse::<u64>() {
                                max_seq = max_seq.max(seq);
                            }
                        }
                    }
                }
            }
            self.next_stage_file_seq = self
                .next_stage_file_seq
                .max(max_seq.saturating_add(100))
                .max(count.saturating_add(100));
        }

        let pending_count = self.pending_summary().change_count();
        self.recovered_pending_count = pending_count;
        // Leave last_write_at = None so auto-sync will NOT silently burn recovered changes
        // before the user reviews/confirms or makes a new write / explicitly ejects!
        self.last_write_at = None;
        self.journal_dirty = false;
        self.last_journal_flush = Some(Instant::now());
    }

    fn visit_live_nodes(&self, dir_ino: u64, f: &mut impl FnMut(&VNode)) {
        let Some(node) = self.nodes.get(&dir_ino) else {
            return;
        };
        if node.ephemeral_root {
            return;
        }
        f(node);
        if node.kind == VFileType::Directory {
            for &child_ino in node.children.values() {
                self.visit_live_nodes(child_ino, f);
            }
        }
    }

    fn inject_ephemeral_file(&mut self, parent_ino: u64, name: &str, data: Vec<u8>) {
        if self
            .nodes
            .get(&parent_ino)
            .is_some_and(|p| p.children.contains_key(name))
        {
            return;
        }
        let ino = self.alloc_ino();
        let node = VNode {
            ino,
            parent: parent_ino,
            name: name.to_string(),
            kind: VFileType::RegularFile,
            size: data.len() as u64,
            mtime_sec: now_unix_secs(),
            origin_v_lbn: None,
            origin_unique_id: None,
            origin_disc_path: None,
            ephemeral_root: true,
            content_dirty: false,
            content_version: 0,
            frozen_for_sync: false,
            children: BTreeMap::new(),
            backing: Some(FileBacking::EphemeralRam(data)),
        };
        self.nodes.insert(ino, node);
        if let Some(p) = self.nodes.get_mut(&parent_ino) {
            p.children.insert(name.to_string(), ino);
        }
    }

    fn node_attr(&self, node: &VNode) -> VAttr {
        let ro = self.mutations_disallowed();
        let mode = match node.kind {
            VFileType::Directory => {
                if ro {
                    0o040555
                } else {
                    0o040755
                }
            }
            VFileType::RegularFile => {
                if ro {
                    0o100444
                } else {
                    0o100644
                }
            }
        };
        let nlink = match node.kind {
            VFileType::Directory => {
                let subdirs = node
                    .children
                    .values()
                    .filter(|&&c| {
                        self.nodes
                            .get(&c)
                            .is_some_and(|n| n.kind == VFileType::Directory)
                    })
                    .count();
                (2 + subdirs) as u32
            }
            VFileType::RegularFile => 1,
        };
        VAttr {
            ino: node.ino,
            kind: node.kind,
            size: node.size,
            mode,
            nlink,
            atime_sec: node.mtime_sec,
            mtime_sec: node.mtime_sec,
            ctime_sec: node.mtime_sec,
        }
    }

    pub fn full_path(&self, ino: u64) -> Option<String> {
        if ino == ROOT_INO {
            return Some("/".into());
        }
        let mut parts = Vec::new();
        let mut cur = ino;
        for _ in 0..512 {
            let n = self.nodes.get(&cur)?;
            if cur == ROOT_INO {
                break;
            }
            parts.push(n.name.as_str());
            cur = n.parent;
        }
        parts.reverse();
        Some(format!("/{}", parts.join("/")))
    }

    pub fn lookup_path(&self, path: &str) -> Result<VAttr> {
        let ino = self.resolve_path_ino(path)?;
        self.getattr(ino)
    }

    pub fn resolve_path_ino(&self, path: &str) -> Result<u64> {
        let mut cur = ROOT_INO;
        for seg in path.split('/') {
            if seg.is_empty() || seg == "." {
                continue;
            }
            let node = self.nodes.get(&cur).ok_or(VfsError::NotFound)?;
            if node.kind != VFileType::Directory {
                return Err(VfsError::NotADirectory);
            }
            cur = *node.children.get(seg).ok_or(VfsError::NotFound)?;
        }
        Ok(cur)
    }

    pub fn resolve_parent_and_name(&self, path: &str) -> Result<(u64, String)> {
        let parts: Vec<&str> = path
            .split('/')
            .filter(|s| !s.is_empty() && *s != ".")
            .collect();
        let (&name, parent_parts) = parts
            .split_last()
            .ok_or_else(|| VfsError::InvalidInput("root path has no parent".into()))?;
        let mut cur = ROOT_INO;
        for seg in parent_parts {
            let node = self.nodes.get(&cur).ok_or(VfsError::NotFound)?;
            if node.kind != VFileType::Directory {
                return Err(VfsError::NotADirectory);
            }
            cur = *node.children.get(*seg).ok_or(VfsError::NotFound)?;
        }
        let parent_node = self.nodes.get(&cur).ok_or(VfsError::NotFound)?;
        if parent_node.kind != VFileType::Directory {
            return Err(VfsError::NotADirectory);
        }
        Ok((cur, name.to_string()))
    }

    pub fn getattr(&self, ino: u64) -> Result<VAttr> {
        let node = self.nodes.get(&ino).ok_or(VfsError::NotFound)?;
        Ok(self.node_attr(node))
    }

    pub fn lookup(&self, parent_ino: u64, name: &str) -> Result<VAttr> {
        if name == "." {
            return self.getattr(parent_ino);
        }
        if name == ".." {
            let parent = self.nodes.get(&parent_ino).ok_or(VfsError::NotFound)?;
            return self.getattr(parent.parent);
        }
        let parent = self.nodes.get(&parent_ino).ok_or(VfsError::NotFound)?;
        if parent.kind != VFileType::Directory {
            return Err(VfsError::NotADirectory);
        }
        let &child_ino = parent.children.get(name).ok_or(VfsError::NotFound)?;
        self.getattr(child_ino)
    }

    pub fn readdir(&self, dir_ino: u64) -> Result<Vec<(u64, String, VAttr)>> {
        let dir = self.nodes.get(&dir_ino).ok_or(VfsError::NotFound)?;
        if dir.kind != VFileType::Directory {
            return Err(VfsError::NotADirectory);
        }
        let mut out = Vec::with_capacity(dir.children.len());
        for (name, &cino) in &dir.children {
            if let Some(child) = self.nodes.get(&cino) {
                out.push((cino, name.clone(), self.node_attr(child)));
            }
        }
        Ok(out)
    }

    /// Range-read from an `OnDisc` file through the bounded 32 MiB LRU 64 KiB chunk cache.
    fn read_on_disc_range(&mut self, v_lbn: u32, file_size: u64, offset: u64, size: usize) -> Result<Vec<u8>> {
        if size == 0 || offset >= file_size {
            return Ok(Vec::new());
        }
        let want = (size as u64).min(file_size - offset) as usize;
        let mut out = Vec::with_capacity(want);
        let mut cur_off = offset;
        let mut remaining = want;

        while remaining > 0 {
            let chunk_idx = cur_off / READ_CACHE_CHUNK_BYTES as u64;
            let in_chunk = (cur_off % READ_CACHE_CHUNK_BYTES as u64) as usize;
            if let Some(cached) = self.read_cache.get(v_lbn, chunk_idx) {
                if in_chunk >= cached.len() {
                    break;
                }
                let take = remaining.min(cached.len() - in_chunk);
                out.extend_from_slice(&cached[in_chunk..in_chunk + take]);
                cur_off += take as u64;
                remaining -= take;
                continue;
            }

            let chunk_start = chunk_idx * READ_CACHE_CHUNK_BYTES as u64;
            let data = self
                .vol_mut()?
                .read_file_range_by_v_lbn(v_lbn, chunk_start, READ_CACHE_CHUNK_BYTES)?;
            if data.is_empty() || in_chunk >= data.len() {
                break;
            }
            let take = remaining.min(data.len() - in_chunk);
            out.extend_from_slice(&data[in_chunk..in_chunk + take]);
            self.read_cache.insert(v_lbn, chunk_idx, data);
            cur_off += take as u64;
            remaining -= take;
        }

        Ok(out)
    }

    /// Stream an `OnDisc` file in 64 KiB chunks into a local `StagedFile` without loading the
    /// whole file into RAM!
    fn stream_on_disc_to_staged(&mut self, v_lbn: u32, file_size: u64, dst_path: &Path) -> Result<()> {
        let mut out_file = File::create(dst_path)?;
        let mut off = 0u64;
        while off < file_size {
            let chunk_len = ((file_size - off) as usize).min(READ_CACHE_CHUNK_BYTES);
            let bytes = self.read_on_disc_range(v_lbn, file_size, off, chunk_len)?;
            if bytes.is_empty() {
                break;
            }
            out_file.write_all(&bytes)?;
            off += bytes.len() as u64;
        }
        Ok(())
    }

    /// Copy-on-Write: ensure a non-ephemeral regular file has a private writable `StagedFile`.
    /// - Checks WORM disc space BEFORE copying an `OnDisc` file to staging.
    /// - If the current `StagedFile` is hard-linked to an active background burn (`frozen_for_sync`),
    ///   forks a fresh staging file first so the in-flight laser stream is NEVER mutated!
    fn ensure_writable_staged(&mut self, ino: u64, projected_size: Option<u64>) -> Result<Option<PathBuf>> {
        let ephemeral = self.is_effectively_ephemeral(ino);
        let (origin_v, cur_size, frozen, backing) = {
            let node = self.nodes.get(&ino).ok_or(VfsError::NotFound)?;
            if node.kind != VFileType::RegularFile {
                return Err(VfsError::IsADirectory);
            }
            (node.origin_v_lbn, node.size, node.frozen_for_sync, node.backing.clone())
        };
        if ephemeral {
            match backing {
                Some(FileBacking::StagedFile(p)) => {
                    if frozen {
                        let new_path = self.alloc_stage_path(ino, "stage");
                        fs::copy(&p, &new_path)?;
                        if let Some(n) = self.nodes.get_mut(&ino) {
                            n.backing = Some(FileBacking::StagedFile(new_path.clone()));
                            n.frozen_for_sync = false;
                        }
                        return Ok(Some(new_path));
                    }
                    return Ok(Some(p));
                }
                _ => return Ok(None),
            }
        }
        self.check_writable()?;
        match backing {
            Some(FileBacking::StagedFile(p)) => {
                if frozen {
                    // Break hardlink with active burn snapshot by forking a new staging file!
                    let new_path = self.alloc_stage_path(ino, "stage");
                    fs::copy(&p, &new_path)?;
                    if let Some(n) = self.nodes.get_mut(&ino) {
                        n.backing = Some(FileBacking::StagedFile(new_path.clone()));
                        n.frozen_for_sync = false;
                    }
                    self.mark_journal_dirty();
                    Ok(Some(new_path))
                } else {
                    Ok(Some(p))
                }
            }
            Some(FileBacking::OnDisc) => {
                let target_size = projected_size.unwrap_or(cur_size);
                let needed = file_burn_cost_bytes(target_size);
                if needed > self.estimated_free_bytes() {
                    return Err(VfsError::NoSpace);
                }

                let stage_path = self.alloc_stage_path(ino, "stage");
                if let Some(v_lbn) = origin_v {
                    if target_size == 0 {
                        File::create(&stage_path)?;
                    } else {
                        self.stream_on_disc_to_staged(v_lbn, cur_size, &stage_path)?;
                    }
                } else {
                    File::create(&stage_path)?;
                }
                if let Some(node) = self.nodes.get_mut(&ino) {
                    node.backing = Some(FileBacking::StagedFile(stage_path.clone()));
                    node.content_dirty = true;
                    node.frozen_for_sync = false;
                }
                self.mark_journal_dirty();
                Ok(Some(stage_path))
            }
            Some(FileBacking::EphemeralRam(_)) => Ok(None),
            None => Err(VfsError::IsADirectory),
        }
    }

    pub fn read(&mut self, ino: u64, offset: u64, size: usize) -> Result<Vec<u8>> {
        if size == 0 {
            return Ok(Vec::new());
        }
        let (kind, file_size, origin_v, backing) = {
            let node = self.nodes.get(&ino).ok_or(VfsError::NotFound)?;
            (node.kind, node.size, node.origin_v_lbn, node.backing.clone())
        };
        if kind != VFileType::RegularFile {
            return Err(VfsError::IsADirectory);
        }
        match backing {
            Some(FileBacking::StagedFile(path)) => {
                let mut file = File::open(&path)?;
                let file_len = file.metadata()?.len();
                if offset >= file_len {
                    return Ok(Vec::new());
                }
                let to_read = (size as u64).min(file_len - offset) as usize;
                file.seek(SeekFrom::Start(offset))?;
                let mut buf = vec![0u8; to_read];
                file.read_exact(&mut buf)?;
                Ok(buf)
            }
            Some(FileBacking::OnDisc) => {
                let v_lbn = origin_v.ok_or(VfsError::NotFound)?;
                self.read_on_disc_range(v_lbn, file_size, offset, size)
            }
            Some(FileBacking::EphemeralRam(data)) => {
                let off = offset as usize;
                if off >= data.len() {
                    return Ok(Vec::new());
                }
                let end = (off + size).min(data.len());
                Ok(data[off..end].to_vec())
            }
            None => Err(VfsError::IsADirectory),
        }
    }

    pub fn write(&mut self, ino: u64, offset: u64, data: &[u8]) -> Result<usize> {
        let ephemeral = self.is_effectively_ephemeral(ino);
        let cur_size = self.nodes.get(&ino).ok_or(VfsError::NotFound)?.size;
        let new_end = offset.saturating_add(data.len() as u64);
        let projected_size = cur_size.max(new_end);

        if let Some(stage_path) = self.ensure_writable_staged(ino, Some(projected_size))? {
            if !ephemeral && new_end > cur_size {
                let old_cost = file_burn_cost_bytes(cur_size);
                let new_cost = file_burn_cost_bytes(new_end);
                let delta_cost = new_cost.saturating_sub(old_cost);
                if delta_cost > self.estimated_free_bytes() {
                    return Err(VfsError::NoSpace);
                }
            }

            let mut file = OpenOptions::new().read(true).write(true).open(&stage_path)?;
            file.seek(SeekFrom::Start(offset))?;
            file.write_all(data)?;
            let new_len = file.metadata()?.len();
            if let Some(node) = self.nodes.get_mut(&ino) {
                node.size = new_len;
                node.mtime_sec = now_unix_secs();
                if !ephemeral {
                    node.content_dirty = true;
                    node.content_version = node.content_version.saturating_add(1);
                }
            }
            if !ephemeral {
                self.last_write_at = Some(Instant::now());
            }
            Ok(data.len())
        } else {
            let node = self.nodes.get_mut(&ino).ok_or(VfsError::NotFound)?;
            if let Some(FileBacking::EphemeralRam(ref mut buf)) = node.backing {
                let off = offset as usize;
                let end = off.saturating_add(data.len());
                if end > 4 * 1024 * 1024 {
                    return Err(VfsError::NoSpace);
                }
                if buf.len() < end {
                    buf.resize(end, 0);
                }
                buf[off..end].copy_from_slice(data);
                node.size = buf.len() as u64;
                node.mtime_sec = now_unix_secs();
                Ok(data.len())
            } else {
                Err(VfsError::IsADirectory)
            }
        }
    }

    pub fn truncate(&mut self, ino: u64, new_size: u64) -> Result<VAttr> {
        let ephemeral = self.is_effectively_ephemeral(ino);
        let cur_size = self.nodes.get(&ino).ok_or(VfsError::NotFound)?.size;
        if let Some(stage_path) = self.ensure_writable_staged(ino, Some(new_size))? {
            if !ephemeral && new_size > cur_size {
                let old_cost = file_burn_cost_bytes(cur_size);
                let new_cost = file_burn_cost_bytes(new_size);
                let delta_cost = new_cost.saturating_sub(old_cost);
                if delta_cost > self.estimated_free_bytes() {
                    return Err(VfsError::NoSpace);
                }
            }
            let file = OpenOptions::new().read(true).write(true).open(&stage_path)?;
            file.set_len(new_size)?;
            if let Some(node) = self.nodes.get_mut(&ino) {
                node.size = new_size;
                node.mtime_sec = now_unix_secs();
                if !ephemeral {
                    node.content_dirty = true;
                    node.content_version = node.content_version.saturating_add(1);
                }
            }
            if !ephemeral {
                self.last_write_at = Some(Instant::now());
                self.mark_journal_dirty();
            }
            self.getattr(ino)
        } else {
            let node = self.nodes.get_mut(&ino).ok_or(VfsError::NotFound)?;
            if let Some(FileBacking::EphemeralRam(ref mut buf)) = node.backing {
                buf.resize((new_size as usize).min(4 * 1024 * 1024), 0);
                node.size = buf.len() as u64;
                node.mtime_sec = now_unix_secs();
            }
            self.getattr(ino)
        }
    }

    pub fn setattr(&mut self, ino: u64, size: Option<u64>, mtime_sec: Option<i64>) -> Result<VAttr> {
        if let Some(sz) = size {
            self.truncate(ino, sz)?;
        }
        if let Some(mt) = mtime_sec {
            if let Some(node) = self.nodes.get_mut(&ino) {
                node.mtime_sec = mt;
            }
        }
        self.getattr(ino)
    }

    pub fn create(&mut self, parent_ino: u64, name: &str) -> Result<VAttr> {
        if name.is_empty() || name.contains('/') || name == "." || name == ".." {
            return Err(VfsError::InvalidInput(name.into()));
        }
        let parent_ephemeral = self.is_effectively_ephemeral(parent_ino);
        {
            let parent = self.nodes.get(&parent_ino).ok_or(VfsError::NotFound)?;
            if parent.kind != VFileType::Directory {
                return Err(VfsError::NotADirectory);
            }
            if parent.children.contains_key(name) {
                return Err(VfsError::AlreadyExists);
            }
        }

        let own_junk = is_macos_junk_name(name);
        let ephemeral = parent_ephemeral || own_junk;
        if !ephemeral {
            self.check_writable()?;
            validate_non_ephemeral_name(name)?;
            if (SECTOR_SIZE as u64) > self.estimated_free_bytes() {
                return Err(VfsError::NoSpace);
            }
        }

        let ino = self.alloc_ino();
        let backing = if ephemeral {
            FileBacking::EphemeralRam(Vec::new())
        } else {
            let stage_path = self.alloc_stage_path(ino, "stage");
            File::create(&stage_path)?;
            FileBacking::StagedFile(stage_path)
        };

        let now = now_unix_secs();
        let node = VNode {
            ino,
            parent: parent_ino,
            name: name.to_string(),
            kind: VFileType::RegularFile,
            size: 0,
            mtime_sec: now,
            origin_v_lbn: None,
            origin_unique_id: None,
            origin_disc_path: None,
            ephemeral_root: own_junk,
            content_dirty: !ephemeral,
            content_version: if ephemeral { 0 } else { 1 },
            frozen_for_sync: false,
            children: BTreeMap::new(),
            backing: Some(backing),
        };
        let attr = self.node_attr(&node);
        self.nodes.insert(ino, node);
        if let Some(p) = self.nodes.get_mut(&parent_ino) {
            p.children.insert(name.to_string(), ino);
            p.mtime_sec = now;
        }
        if !ephemeral {
            self.last_write_at = Some(Instant::now());
            self.mark_journal_dirty();
        }
        Ok(attr)
    }

    pub fn mkdir(&mut self, parent_ino: u64, name: &str) -> Result<VAttr> {
        if name.is_empty() || name.contains('/') || name == "." || name == ".." {
            return Err(VfsError::InvalidInput(name.into()));
        }
        let parent_ephemeral = self.is_effectively_ephemeral(parent_ino);
        {
            let parent = self.nodes.get(&parent_ino).ok_or(VfsError::NotFound)?;
            if parent.kind != VFileType::Directory {
                return Err(VfsError::NotADirectory);
            }
            if parent.children.contains_key(name) {
                return Err(VfsError::AlreadyExists);
            }
        }

        let own_junk = is_macos_junk_name(name);
        let ephemeral = parent_ephemeral || own_junk;
        if !ephemeral {
            self.check_writable()?;
            validate_non_ephemeral_name(name)?;
            if (SECTOR_SIZE as u64) > self.estimated_free_bytes() {
                return Err(VfsError::NoSpace);
            }
        }

        let ino = self.alloc_ino();
        let now = now_unix_secs();
        let node = VNode {
            ino,
            parent: parent_ino,
            name: name.to_string(),
            kind: VFileType::Directory,
            size: 0,
            mtime_sec: now,
            origin_v_lbn: None,
            origin_unique_id: None,
            origin_disc_path: None,
            ephemeral_root: own_junk,
            content_dirty: false,
            content_version: 0,
            frozen_for_sync: false,
            children: BTreeMap::new(),
            backing: None,
        };
        let attr = self.node_attr(&node);
        self.nodes.insert(ino, node);
        if let Some(p) = self.nodes.get_mut(&parent_ino) {
            p.children.insert(name.to_string(), ino);
            p.mtime_sec = now;
        }
        if !ephemeral {
            self.last_write_at = Some(Instant::now());
            self.mark_journal_dirty();
        }
        Ok(attr)
    }

    pub fn unlink(&mut self, parent_ino: u64, name: &str) -> Result<()> {
        let child_ino = {
            let parent = self.nodes.get(&parent_ino).ok_or(VfsError::NotFound)?;
            if parent.kind != VFileType::Directory {
                return Err(VfsError::NotADirectory);
            }
            *parent.children.get(name).ok_or(VfsError::NotFound)?
        };
        let ephemeral = self.is_effectively_ephemeral(child_ino);
        {
            let child = self.nodes.get(&child_ino).ok_or(VfsError::NotFound)?;
            if child.kind == VFileType::Directory {
                return Err(VfsError::IsADirectory);
            }
        }
        if !ephemeral {
            self.check_writable()?;
        }

        if let Some(p) = self.nodes.get_mut(&parent_ino) {
            p.children.remove(name);
            p.mtime_sec = now_unix_secs();
        }
        if let Some(removed) = self.nodes.remove(&child_ino) {
            self.cleanup_node_files(&removed);
        }
        if !ephemeral {
            self.last_write_at = Some(Instant::now());
            self.mark_journal_dirty();
        }
        Ok(())
    }

    pub fn rmdir(&mut self, parent_ino: u64, name: &str) -> Result<()> {
        let child_ino = {
            let parent = self.nodes.get(&parent_ino).ok_or(VfsError::NotFound)?;
            if parent.kind != VFileType::Directory {
                return Err(VfsError::NotADirectory);
            }
            *parent.children.get(name).ok_or(VfsError::NotFound)?
        };
        let ephemeral = self.is_effectively_ephemeral(child_ino);
        let child_inos: Vec<u64> = {
            let child = self.nodes.get(&child_ino).ok_or(VfsError::NotFound)?;
            if child.kind != VFileType::Directory {
                return Err(VfsError::NotADirectory);
            }
            let has_real_child = child.children.values().any(|&c| {
                if ephemeral {
                    true
                } else {
                    !self.is_effectively_ephemeral(c)
                }
            });
            if has_real_child {
                return Err(VfsError::DirectoryNotEmpty);
            }
            child.children.values().copied().collect()
        };
        if !ephemeral {
            self.check_writable()?;
        }

        if let Some(p) = self.nodes.get_mut(&parent_ino) {
            p.children.remove(name);
            p.mtime_sec = now_unix_secs();
        }
        for c in child_inos {
            self.remove_subtree(c);
        }
        if let Some(removed) = self.nodes.remove(&child_ino) {
            self.cleanup_node_files(&removed);
        }
        if !ephemeral {
            self.last_write_at = Some(Instant::now());
            self.mark_journal_dirty();
        }
        Ok(())
    }

    fn remove_subtree(&mut self, ino: u64) {
        let children: Vec<u64> = self
            .nodes
            .get(&ino)
            .map(|n| n.children.values().copied().collect())
            .unwrap_or_default();
        for c in children {
            self.remove_subtree(c);
        }
        if let Some(removed) = self.nodes.remove(&ino) {
            self.cleanup_node_files(&removed);
        }
    }

    fn precheck_promote_subtree(&self, ino: u64, override_name: Option<&str>) -> Result<u64> {
        let Some(node) = self.nodes.get(&ino) else {
            return Ok(0);
        };
        let eff_name = override_name.unwrap_or(&node.name);
        if is_macos_junk_name(eff_name) {
            return Ok(0);
        }
        validate_non_ephemeral_name(eff_name)?;
        let mut cost = 0u64;
        match node.kind {
            VFileType::RegularFile => {
                if let Some(FileBacking::EphemeralRam(ref bytes)) = node.backing {
                    cost = cost.saturating_add(file_burn_cost_bytes(bytes.len() as u64));
                }
            }
            VFileType::Directory => {
                if node.origin_v_lbn.is_none() {
                    cost = cost.saturating_add(SECTOR_SIZE as u64);
                }
                for &c in node.children.values() {
                    cost = cost.saturating_add(self.precheck_promote_subtree(c, None)?);
                }
            }
        }
        Ok(cost)
    }

    fn promote_ephemeral_subtree(&mut self, ino: u64) -> Result<()> {
        let (kind, children, ram_bytes, is_junk) = {
            let Some(n) = self.nodes.get(&ino) else {
                return Ok(());
            };
            let junk = n.ephemeral_root;
            let ram = match &n.backing {
                Some(FileBacking::EphemeralRam(b)) => Some(b.clone()),
                _ => None,
            };
            (n.kind, n.children.values().copied().collect::<Vec<_>>(), ram, junk)
        };
        if is_junk {
            return Ok(());
        }
        if kind == VFileType::RegularFile {
            if let Some(bytes) = ram_bytes {
                let sp = self.alloc_stage_path(ino, "stage");
                fs::write(&sp, &bytes)?;
                if let Some(n) = self.nodes.get_mut(&ino) {
                    n.backing = Some(FileBacking::StagedFile(sp));
                    n.content_dirty = true;
                    n.content_version = n.content_version.saturating_add(1);
                }
            } else if let Some(n) = self.nodes.get_mut(&ino) {
                if matches!(n.backing, Some(FileBacking::StagedFile(_))) {
                    n.content_dirty = true;
                    n.content_version = n.content_version.saturating_add(1);
                }
            }
        } else {
            for c in children {
                self.promote_ephemeral_subtree(c)?;
            }
        }
        Ok(())
    }

    pub fn rename(
        &mut self,
        src_parent: u64,
        src_name: &str,
        dst_parent: u64,
        dst_name: &str,
    ) -> Result<()> {
        if dst_name.is_empty() || dst_name.contains('/') || dst_name == "." || dst_name == ".." {
            return Err(VfsError::InvalidInput(dst_name.into()));
        }
        if src_parent == dst_parent && src_name == dst_name {
            return Ok(());
        }
        let src_ino = {
            let p = self.nodes.get(&src_parent).ok_or(VfsError::NotFound)?;
            *p.children.get(src_name).ok_or(VfsError::NotFound)?
        };
        let src_ephem = self.is_effectively_ephemeral(src_ino);
        let src_kind = self.nodes.get(&src_ino).ok_or(VfsError::NotFound)?.kind;

        let dst_parent_ephem = self.is_effectively_ephemeral(dst_parent);
        {
            let dp = self.nodes.get(&dst_parent).ok_or(VfsError::NotFound)?;
            if dp.kind != VFileType::Directory {
                return Err(VfsError::NotADirectory);
            }
        }

        let dst_own_junk = is_macos_junk_name(dst_name);
        let dst_ephem = dst_parent_ephem || dst_own_junk;
        if !src_ephem || !dst_ephem {
            self.check_writable()?;
        }
        if !dst_ephem {
            validate_non_ephemeral_name(dst_name)?;
            if src_ephem {
                let extra_cost = self.precheck_promote_subtree(src_ino, Some(dst_name))?;
                if extra_cost > self.estimated_free_bytes() {
                    return Err(VfsError::NoSpace);
                }
            }
        }

        if src_kind == VFileType::Directory {
            let mut cur = dst_parent;
            while cur != ROOT_INO {
                if cur == src_ino {
                    return Err(VfsError::InvalidInput(
                        "Cannot move directory into itself".into(),
                    ));
                }
                cur = self.nodes.get(&cur).map(|n| n.parent).unwrap_or(ROOT_INO);
            }
        }

        if let Some(&dst_ino) = self.nodes.get(&dst_parent).unwrap().children.get(dst_name) {
            let dst_kind = self.nodes.get(&dst_ino).map(|n| n.kind);
            match (src_kind, dst_kind) {
                (VFileType::RegularFile, Some(VFileType::RegularFile)) => {
                    self.unlink(dst_parent, dst_name)?;
                }
                (VFileType::Directory, Some(VFileType::Directory)) => {
                    self.rmdir(dst_parent, dst_name)?;
                }
                (_, Some(VFileType::Directory)) => return Err(VfsError::IsADirectory),
                (_, Some(VFileType::RegularFile)) => return Err(VfsError::NotADirectory),
                _ => {}
            }
        }

        let now = now_unix_secs();
        if let Some(sp) = self.nodes.get_mut(&src_parent) {
            sp.children.remove(src_name);
            sp.mtime_sec = now;
        }
        if let Some(n) = self.nodes.get_mut(&src_ino) {
            n.parent = dst_parent;
            n.name = dst_name.to_string();
            n.ephemeral_root = dst_own_junk;
        }
        if let Some(dp) = self.nodes.get_mut(&dst_parent) {
            dp.children.insert(dst_name.to_string(), src_ino);
            dp.mtime_sec = now;
        }

        if src_ephem && !dst_ephem {
            self.promote_ephemeral_subtree(src_ino)?;
        }

        if !src_ephem || !dst_ephem {
            self.last_write_at = Some(Instant::now());
            self.mark_journal_dirty();
        }
        Ok(())
    }

    fn cleanup_node_files(&self, node: &VNode) {
        if let Some(FileBacking::StagedFile(p)) = &node.backing {
            let _ = fs::remove_file(p);
        }
    }

    pub fn estimated_free_bytes(&self) -> u64 {
        let raw_free = (self.vol_info.free_blocks as u64) * (SECTOR_SIZE as u64);
        let mut staged = 0u64;
        self.visit_live_nodes(ROOT_INO, &mut |n| {
            if n.ino == ROOT_INO {
                return;
            }
            match n.kind {
                VFileType::RegularFile if n.origin_v_lbn.is_none() || n.content_dirty => {
                    staged = staged.saturating_add(file_burn_cost_bytes(n.size));
                }
                VFileType::Directory if n.origin_v_lbn.is_none() => {
                    staged = staged.saturating_add(SECTOR_SIZE as u64);
                }
                _ => {}
            }
        });
        raw_free.saturating_sub(staged).saturating_sub(65_536)
    }

    pub fn statfs(&self) -> VStatFs {
        let bs = SECTOR_SIZE as u64;
        let total = (self.vol_info.partition_length as u64).max(self.vol_info.free_blocks as u64);
        let free = self.estimated_free_bytes() / bs;
        VStatFs {
            block_size: bs,
            total_blocks: total,
            free_blocks: free,
            avail_blocks: free,
            total_files: 1_000_000,
            free_files: 1_000_000u64.saturating_sub(self.nodes.len() as u64),
        }
    }

    pub fn pending_summary(&self) -> PendingSummary {
        let mut created_dirs = Vec::new();
        let mut added_files = Vec::new();
        let mut modified_files = Vec::new();
        let mut renamed_paths = Vec::new();
        let mut total_staged_bytes = 0u64;
        let mut surviving_v_lbns: HashSet<u32> = HashSet::new();

        self.visit_live_nodes(ROOT_INO, &mut |node| {
            if node.ino == ROOT_INO {
                return;
            }
            let Some(cur_path) = self.full_path(node.ino) else {
                return;
            };
            match node.origin_v_lbn {
                None => match node.kind {
                    VFileType::Directory => created_dirs.push(cur_path),
                    VFileType::RegularFile => {
                        total_staged_bytes = total_staged_bytes.saturating_add(node.size);
                        added_files.push((cur_path, node.size));
                    }
                },
                Some(v_lbn) => {
                    surviving_v_lbns.insert(v_lbn);
                    if let Some(ref orig_path) = node.origin_disc_path {
                        if *orig_path != cur_path {
                            renamed_paths.push((orig_path.clone(), cur_path.clone()));
                        }
                    }
                    if node.kind == VFileType::RegularFile && node.content_dirty {
                        total_staged_bytes = total_staged_bytes.saturating_add(node.size);
                        modified_files.push((cur_path, node.size));
                    }
                }
            }
        });

        let mut deleted_paths: Vec<String> = self
            .committed_nodes
            .iter()
            .filter(|(v_lbn, _)| !surviving_v_lbns.contains(v_lbn))
            .map(|(_, (p, _))| p.clone())
            .collect();

        created_dirs.sort();
        added_files.sort_by(|a, b| a.0.cmp(&b.0));
        modified_files.sort_by(|a, b| a.0.cmp(&b.0));
        renamed_paths.sort();
        deleted_paths.sort();

        PendingSummary {
            created_dirs,
            added_files,
            modified_files,
            renamed_paths,
            deleted_paths,
            total_staged_bytes,
            last_write_age_secs: self.last_write_at.map(|t| t.elapsed().as_secs()),
        }
    }

    /// Phase 1 of 3-phase lock-free sync: snapshot the dirty delta and freeze staged files into
    /// immutable hard-linked `inflight_*.bin` paths, then hand ownership of `UdfVolume<D>` to
    /// `PreparedSync<D>` so Phase 2 (`execute()`) burns WITHOUT holding `Mutex<OverlayFs>`!
    pub fn prepare_sync(&mut self) -> Result<Option<PreparedSync<D>>> {
        if self.read_only {
            return Err(VfsError::ReadOnly);
        }
        if self.sync_in_flight || self.volume.is_none() {
            return Err(VfsError::Busy);
        }

        let mut live_inos: Vec<u64> = Vec::new();
        self.visit_live_nodes(ROOT_INO, &mut |n| {
            live_inos.push(n.ino);
        });

        let mut existing_identities: HashMap<u64, (u32, u64)> = HashMap::new();
        let mut live_v_lbns: HashSet<u32> = HashSet::new();
        let mut total_live_files: u32 = 0;
        let mut total_live_dirs: u32 = 0;
        let mut burned_paths: HashMap<u64, String> = HashMap::new();
        let mut burned_kinds: HashMap<u64, VFileType> = HashMap::new();
        let mut burned_versions: HashMap<u64, u64> = HashMap::new();

        for &ino in &live_inos {
            let n = &self.nodes[&ino];
            burned_paths.insert(ino, self.full_path(ino).unwrap_or_else(|| "/".into()));
            burned_kinds.insert(ino, n.kind);
            burned_versions.insert(ino, n.content_version);
            match n.kind {
                VFileType::RegularFile => total_live_files = total_live_files.saturating_add(1),
                VFileType::Directory => total_live_dirs = total_live_dirs.saturating_add(1),
            }
            if let Some(v_lbn) = n.origin_v_lbn {
                let uid = n.origin_unique_id.unwrap_or(0);
                existing_identities.insert(ino, (v_lbn, uid));
                live_v_lbns.insert(v_lbn);
            }
        }
        existing_identities.insert(ROOT_INO, (self.root_v_lbn, self.root_unique_id));

        self.sync_gen = self.sync_gen.saturating_add(1);
        let sync_gen = self.sync_gen;
        let mut inflight_files: Vec<PathBuf> = Vec::new();
        let mut frozen_inos: Vec<u64> = Vec::new();
        let mut overwritten_v_lbns: Vec<u32> = Vec::new();
        let mut file_writes: Vec<TreeFileWrite> = Vec::new();

        for &ino in &live_inos {
            let (kind, origin_v, origin_uid, dirty, mtime_sec, size, backing) = {
                let n = &self.nodes[&ino];
                (
                    n.kind,
                    n.origin_v_lbn,
                    n.origin_unique_id,
                    n.content_dirty,
                    n.mtime_sec,
                    n.size,
                    n.backing.clone(),
                )
            };
            if kind != VFileType::RegularFile {
                continue;
            }
            if origin_v.is_none() || dirty {
                if let Some(v) = origin_v {
                    overwritten_v_lbns.push(v);
                }
                let source = match backing {
                    Some(FileBacking::StagedFile(p)) => {
                        let actual_len = fs::metadata(&p)?.len();
                        let frozen_path = self
                            .staging_dir
                            .join(format!("inflight_{sync_gen}_{ino}.bin"));
                        if fs::hard_link(&p, &frozen_path).is_err() {
                            fs::copy(&p, &frozen_path)?;
                        }
                        inflight_files.push(frozen_path.clone());
                        frozen_inos.push(ino);
                        TreeFileSource::FilePath {
                            path: frozen_path,
                            len: actual_len,
                        }
                    }
                    Some(FileBacking::OnDisc) => {
                        let v_lbn = origin_v.ok_or(VfsError::NotFound)?;
                        let frozen_path = self
                            .staging_dir
                            .join(format!("inflight_{sync_gen}_{ino}.bin"));
                        self.stream_on_disc_to_staged(v_lbn, size, &frozen_path)?;
                        inflight_files.push(frozen_path.clone());
                        TreeFileSource::FilePath {
                            path: frozen_path,
                            len: size,
                        }
                    }
                    Some(FileBacking::EphemeralRam(b)) => TreeFileSource::Memory(b),
                    None => TreeFileSource::Memory(Vec::new()),
                };
                file_writes.push(TreeFileWrite {
                    node_id: ino,
                    v_lbn: origin_v,
                    unique_id: origin_uid,
                    mtime_sec,
                    source,
                });
            }
        }

        let mut dir_writes: Vec<TreeDirWrite> = Vec::new();
        let mut burned_dir_parents: HashMap<u64, u64> = HashMap::new();
        let mut burned_dir_children: HashMap<u64, Vec<(String, u64, VFileType)>> = HashMap::new();

        for &ino in &live_inos {
            let n = &self.nodes[&ino];
            if n.kind != VFileType::Directory {
                continue;
            }
            burned_dir_parents.insert(ino, n.parent);

            let mut live_children: Vec<TreeDirChild> = Vec::new();
            let mut snap_children: Vec<(String, u64, VFileType)> = Vec::new();
            let mut cur_child_map: BTreeMap<String, (u32, VFileType)> = BTreeMap::new();
            let mut has_new_child = false;

            for (cname, &cino) in &n.children {
                let Some(child) = self.nodes.get(&cino) else {
                    continue;
                };
                if child.ephemeral_root {
                    continue;
                }
                live_children.push(TreeDirChild {
                    name: cname.clone(),
                    is_dir: child.kind == VFileType::Directory,
                    node_id: cino,
                });
                snap_children.push((cname.clone(), cino, child.kind));
                match child.origin_v_lbn {
                    Some(cv) => {
                        cur_child_map.insert(cname.clone(), (cv, child.kind));
                    }
                    None => {
                        has_new_child = true;
                    }
                }
            }
            burned_dir_children.insert(ino, snap_children);

            let is_dirty = match n.origin_v_lbn {
                None => true,
                Some(dir_v) => {
                    let parent_v_opt = self.nodes.get(&n.parent).and_then(|p| p.origin_v_lbn);
                    match (self.committed_dirs.get(&dir_v), parent_v_opt) {
                        (Some(prev), Some(cur_parent_v)) => {
                            has_new_child
                                || cur_parent_v != prev.parent_v_lbn
                                || cur_child_map != prev.children
                        }
                        _ => true,
                    }
                }
            };

            if is_dirty {
                dir_writes.push(TreeDirWrite {
                    node_id: ino,
                    v_lbn: n.origin_v_lbn,
                    unique_id: n.origin_unique_id,
                    parent_node_id: n.parent,
                    mtime_sec: n.mtime_sec,
                    children: live_children,
                });
            }
        }

        let mut freed_v_lbns: Vec<u32> = self
            .committed_nodes
            .keys()
            .copied()
            .filter(|v| !live_v_lbns.contains(v))
            .collect();
        freed_v_lbns.sort_unstable();

        if file_writes.is_empty() && dir_writes.is_empty() && freed_v_lbns.is_empty() {
            for p in inflight_files {
                let _ = fs::remove_file(p);
            }
            return Ok(None);
        }

        let logical_change_count = self.pending_summary().change_count();
        for ino in frozen_inos {
            if let Some(n) = self.nodes.get_mut(&ino) {
                n.frozen_for_sync = true;
            }
        }

        let plan = TreeCommitPlan {
            root_node_id: ROOT_INO,
            existing_identities,
            file_writes,
            dir_writes,
            freed_v_lbns: freed_v_lbns.clone(),
            total_live_files,
            total_live_dirs,
        };
        let snapshot = SyncSnapshot {
            live_inos,
            burned_paths,
            burned_kinds,
            burned_versions,
            burned_dir_parents,
            burned_dir_children,
            overwritten_v_lbns,
            freed_v_lbns,
            logical_change_count,
        };

        let volume = self.volume.take().expect("volume checked Some");
        self.sync_in_flight = true;

        Ok(Some(PreparedSync {
            volume,
            plan,
            snapshot,
            inflight_files,
        }))
    }

    /// Phase 3 of 3-phase lock-free sync: restore `UdfVolume<D>`, clean up frozen snapshot files,
    /// and promote only nodes that were NOT concurrently modified during the background burn!
    pub fn finish_sync(&mut self, completed: CompletedSync<D>) -> Result<SyncReport> {
        self.volume = Some(completed.volume);
        self.sync_in_flight = false;

        for p in &completed.inflight_files {
            let _ = fs::remove_file(p);
        }
        for n in self.nodes.values_mut() {
            n.frozen_for_sync = false;
        }

        if completed.panicked {
            self.read_only = true;
            if self.persistent_staging {
                let _ = self.persist_journal();
            }
            return Err(completed.result.unwrap_err());
        }

        let (outcome, new_vol_info) = match completed.result {
            Ok(v) => v,
            Err(e) => {
                if self.persistent_staging {
                    let _ = self.persist_journal();
                }
                return Err(e);
            }
        };

        self.vol_info = new_vol_info;
        for &v in &completed.snapshot.overwritten_v_lbns {
            self.read_cache.invalidate_v_lbn(v);
        }
        for &v in &completed.snapshot.freed_v_lbns {
            self.read_cache.invalidate_v_lbn(v);
        }

        let snap = completed.snapshot;
        let burned_set: HashSet<u64> = snap.live_inos.iter().copied().collect();

        // Rebuild committed_nodes & committed_dirs strictly from what was ACTUALLY burned in this batch!
        // Any concurrent Finder mutations made while the burn ran stay dirty for the next batch.
        let mut new_committed_nodes: HashMap<u32, (String, VFileType)> = HashMap::new();
        for &ino in &snap.live_inos {
            let (v_lbn, uid) = outcome.identities[&ino];
            let burned_path = snap.burned_paths[&ino].clone();
            let kind = snap.burned_kinds[&ino];
            if ino != ROOT_INO {
                new_committed_nodes.insert(v_lbn, (burned_path.clone(), kind));
            }
            if let Some(node) = self.nodes.get_mut(&ino) {
                node.origin_v_lbn = Some(v_lbn);
                node.origin_unique_id = Some(uid);
                node.origin_disc_path = Some(burned_path);

                let burned_ver = snap.burned_versions[&ino];
                if kind == VFileType::RegularFile && node.content_version == burned_ver {
                    node.content_dirty = false;
                    if let Some(FileBacking::StagedFile(sp)) = &node.backing {
                        let _ = fs::remove_file(sp);
                        node.backing = Some(FileBacking::OnDisc);
                    }
                }
            }
        }

        let mut new_committed_dirs: HashMap<u32, CommittedDirState> = HashMap::new();
        for (&dir_ino, children) in &snap.burned_dir_children {
            let dir_v = outcome.identities[&dir_ino].0;
            let parent_ino = snap.burned_dir_parents[&dir_ino];
            let parent_v = outcome
                .identities
                .get(&parent_ino)
                .map(|&(v, _)| v)
                .unwrap_or(self.root_v_lbn);
            let mut child_map = BTreeMap::new();
            for (cname, cino, ckind) in children {
                if let Some(&(cv, _)) = outcome.identities.get(cino) {
                    child_map.insert(cname.clone(), (cv, *ckind));
                }
            }
            new_committed_dirs.insert(
                dir_v,
                CommittedDirState {
                    parent_v_lbn: parent_v,
                    children: child_map,
                },
            );
        }

        // Scrub freed VAT identities from nodes sitting inside ephemeral subtrees (e.g. `.Trashes`)
        let freed_set: HashSet<u32> = snap.freed_v_lbns.iter().copied().collect();
        let non_burned_inos: Vec<u64> = self
            .nodes
            .keys()
            .copied()
            .filter(|ino| !burned_set.contains(ino))
            .collect();
        for ino in non_burned_inos {
            if let Some(node) = self.nodes.get_mut(&ino) {
                if let Some(ov) = node.origin_v_lbn {
                    if freed_set.contains(&ov) {
                        node.origin_v_lbn = None;
                        node.origin_unique_id = None;
                        node.origin_disc_path = None;
                        if node.kind == VFileType::RegularFile
                            && matches!(node.backing, Some(FileBacking::OnDisc))
                        {
                            node.backing = Some(FileBacking::EphemeralRam(Vec::new()));
                            node.size = 0;
                        }
                    }
                }
            }
        }

        self.committed_nodes = new_committed_nodes;
        self.committed_dirs = new_committed_dirs;

        if self.pending_summary().is_dirty() {
            // Concurrent Finder mutations arrived during the burn -> schedule next auto-sync
            // and immediately persist journal bound to the new VAT LBA!
            self.last_write_at = Some(Instant::now());
            if self.persistent_staging {
                let _ = self.persist_journal();
            }
        } else {
            self.last_write_at = None;
            self.journal_dirty = false;
            self.last_journal_flush = Some(Instant::now());
            let _ = fs::remove_file(self.staging_dir.join(JOURNAL_FILENAME));
        }

        Ok(SyncReport {
            ops_committed: if snap.logical_change_count > 0 {
                snap.logical_change_count
            } else {
                outcome.ops_committed
            },
            bytes_written: outcome.bytes_written,
            new_vat_lba: self.vol_info.vat_icb_lba,
            new_nwa: self.vol_info.next_writable_address,
            free_blocks: self.vol_info.free_blocks,
        })
    }

    /// Synchronous convenience wrapper executing all 3 phases (`prepare_sync` -> `execute` -> `finish_sync`).
    pub fn sync_to_disc(&mut self) -> Result<SyncReport> {
        let Some(prepared) = self.prepare_sync()? else {
            return Ok(SyncReport {
                ops_committed: 0,
                bytes_written: 0,
                new_vat_lba: self.vol_info.vat_icb_lba,
                new_nwa: self.vol_info.next_writable_address,
                free_blocks: self.vol_info.free_blocks,
            });
        };
        let completed = prepared.execute();
        self.finish_sync(completed)
    }

    /// Flush all pending writes, optionally close session / finalize disc, and optionally eject tray.
    pub fn safe_eject(
        &mut self,
        close_session: bool,
        finalize: bool,
        eject_tray: bool,
    ) -> Result<SyncReport> {
        let report = self.sync_to_disc()?;
        self.finish_eject(close_session, finalize, eject_tray)?;
        Ok(report)
    }

    /// Run only the post-sync hardware steps (close session / finalize / eject tray).
    pub fn finish_eject(&mut self, close_session: bool, finalize: bool, eject_tray: bool) -> Result<()> {
        if close_session || finalize {
            self.vol_mut()?.close_session(finalize)?;
            self.vol_info = self.vol_mut()?.info()?;
        }
        if eject_tray {
            self.vol_mut()?
                .device()
                .eject()
                .map_err(macudf_udf::UdfError::Mmc)?;
        }
        Ok(())
    }
}
