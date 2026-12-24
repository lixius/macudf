use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use macudf_mmc::{OpticalDevice, SECTOR_SIZE};
use macudf_udf::ecma167::UdfTimestamp;
use macudf_udf::{StagedOp, UdfVolume, VolumeInfo};

use crate::error::{Result, VfsError};
use crate::junk::is_macos_junk_name;

pub const ROOT_INO: u64 = 1;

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

#[derive(Debug, Clone)]
enum FileBacking {
    /// Stored only on the optical disc (read via `origin_disc_path` and lazily cached).
    OnDisc { cached_file: Option<PathBuf> },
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
    /// Path on optical disc as of last commit (None if newly created since last commit).
    origin_disc_path: Option<String>,
    /// True for macOS junk files & subtrees (never burned to disc!).
    ephemeral: bool,
    /// True if file payload was created or modified locally and must be burned on sync.
    content_dirty: bool,
    /// Directory children: name -> child ino.
    children: BTreeMap<String, u64>,
    /// File payload backing (for RegularFile).
    backing: Option<FileBacking>,
}

fn now_unix_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

fn udf_ts_to_unix(ts: UdfTimestamp) -> i64 {
    // Civil date to days since 1970-01-01 (Howard Hinnant inverse)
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

/// Overlay POSIX virtual filesystem over `UdfVolume<D>`:
/// - Instant reads (with local read cache so Finder thumbnails don't hammer the laser)
/// - Instant local writes / renames / deletes staged in temp files
/// - Ephemeral RAM isolation for macOS junk files (`.DS_Store`, `._*`, `.Spotlight-V100`, etc.)
/// - Atomic batch commit (`sync_to_disc`) coalescing all dirty changes into ONE sequential burn + ONE VAT!
pub struct OverlayFs<D: OpticalDevice> {
    volume: UdfVolume<D>,
    vol_info: VolumeInfo,
    read_only: bool,
    staging_dir: PathBuf,
    next_ino: u64,
    nodes: HashMap<u64, VNode>,
    /// Snapshot of all paths currently committed on disc (`path -> is_dir`).
    committed_disc_paths: BTreeMap<String, bool>,
    last_write_at: Option<Instant>,
}

impl<D: OpticalDevice> Drop for OverlayFs<D> {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.staging_dir);
    }
}

impl<D: OpticalDevice> OverlayFs<D> {
    /// Open an existing UDF volume into an overlay filesystem ready for mounting.
    pub fn open(mut volume: UdfVolume<D>) -> Result<Self> {
        let vol_info = volume.info()?;
        let read_only = vol_info.closed || !vol_info.is_vat;

        let seq = STAGING_SEQ.fetch_add(1, Ordering::Relaxed);
        let staging_dir = std::env::temp_dir().join(format!(
            "macudf-stage-{}-{}",
            std::process::id(),
            seq
        ));
        fs::create_dir_all(&staging_dir)?;

        let mut fs_obj = Self {
            volume,
            vol_info,
            read_only,
            staging_dir,
            next_ino: ROOT_INO + 1,
            nodes: HashMap::new(),
            committed_disc_paths: BTreeMap::new(),
            last_write_at: None,
        };

        // Insert root node
        fs_obj.nodes.insert(
            ROOT_INO,
            VNode {
                ino: ROOT_INO,
                parent: ROOT_INO,
                name: String::new(),
                kind: VFileType::Directory,
                size: 0,
                mtime_sec: now_unix_secs(),
                origin_disc_path: Some("/".into()),
                ephemeral: false,
                content_dirty: false,
                children: BTreeMap::new(),
                backing: None,
            },
        );

        // Recursively index existing disc directory tree (fast metadata-only walk)
        fs_obj.load_disc_tree(ROOT_INO, "/")?;

        // Inject ephemeral `.metadata_never_index` at root so Spotlight leaves the disc alone!
        fs_obj.inject_ephemeral_file(ROOT_INO, ".metadata_never_index", Vec::new());

        Ok(fs_obj)
    }

    pub fn volume_info(&self) -> &VolumeInfo {
        &self.vol_info
    }

    pub fn is_read_only(&self) -> bool {
        self.read_only
    }

    /// Total payload bytes of currently visible (non-deleted, non-ephemeral) files already recorded on disc.
    pub fn live_on_disc_bytes(&self) -> u64 {
        self.nodes
            .values()
            .filter(|n| {
                !n.ephemeral
                    && n.kind == VFileType::RegularFile
                    && matches!(n.backing, Some(FileBacking::OnDisc { .. }))
            })
            .map(|n| n.size)
            .sum()
    }

    pub fn last_write_instant(&self) -> Option<Instant> {
        self.last_write_at
    }

    pub fn into_volume(self) -> UdfVolume<D> {
        // Note: Drop won't run if we manually destructure; clean up staging_dir first.
        let _ = fs::remove_dir_all(&self.staging_dir);
        // Safe transfer by reading field via ManuallyDrop
        let me = std::mem::ManuallyDrop::new(self);
        unsafe { std::ptr::read(&me.volume) }
    }

    fn alloc_ino(&mut self) -> u64 {
        let ino = self.next_ino;
        self.next_ino += 1;
        ino
    }

    fn staging_path_for(&self, ino: u64, prefix: &str) -> PathBuf {
        self.staging_dir.join(format!("{prefix}_{ino}.bin"))
    }

    fn load_disc_tree(&mut self, parent_ino: u64, disc_dir_path: &str) -> Result<()> {
        let entries = self.volume.list_dir(disc_dir_path, false)?;
        for entry in entries {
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
                parent: parent_ino,
                name: entry.name.clone(),
                kind,
                size: entry.size,
                mtime_sec,
                origin_disc_path: Some(child_path.clone()),
                ephemeral: false,
                content_dirty: false,
                children: BTreeMap::new(),
                backing: if entry.is_dir {
                    None
                } else {
                    Some(FileBacking::OnDisc { cached_file: None })
                },
            };
            self.committed_disc_paths
                .insert(child_path.clone(), entry.is_dir);
            self.nodes.insert(ino, node);
            self.nodes
                .get_mut(&parent_ino)
                .unwrap()
                .children
                .insert(entry.name, ino);

            if entry.is_dir {
                self.load_disc_tree(ino, &child_path)?;
            }
        }
        Ok(())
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
            origin_disc_path: None,
            ephemeral: true,
            content_dirty: false,
            children: BTreeMap::new(),
            backing: Some(FileBacking::EphemeralRam(data)),
        };
        self.nodes.insert(ino, node);
        self.nodes
            .get_mut(&parent_ino)
            .unwrap()
            .children
            .insert(name.to_string(), ino);
    }

    fn node_attr(&self, node: &VNode) -> VAttr {
        let mode = match node.kind {
            VFileType::Directory => {
                if self.read_only {
                    0o040555
                } else {
                    0o040755
                }
            }
            VFileType::RegularFile => {
                if self.read_only {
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

    /// Reconstruct current full POSIX path for `ino`.
    pub fn full_path(&self, ino: u64) -> Option<String> {
        if ino == ROOT_INO {
            return Some("/".into());
        }
        let mut parts = Vec::new();
        let mut cur = ino;
        for _ in 0..256 {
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

    /// Split a path like `/a/b/c.txt` into `(parent_ino, "c.txt")`.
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

    /// Ensure an `OnDisc` file is materialized in local read cache or staging file.
    fn ensure_readable_path(&mut self, ino: u64) -> Result<Option<PathBuf>> {
        let (origin, backing) = {
            let node = self.nodes.get(&ino).ok_or(VfsError::NotFound)?;
            if node.kind != VFileType::RegularFile {
                return Err(VfsError::IsADirectory);
            }
            (node.origin_disc_path.clone(), node.backing.clone())
        };
        match backing {
            Some(FileBacking::EphemeralRam(_)) => Ok(None),
            Some(FileBacking::StagedFile(p)) => Ok(Some(p)),
            Some(FileBacking::OnDisc {
                cached_file: Some(p),
            }) => Ok(Some(p)),
            Some(FileBacking::OnDisc { cached_file: None }) => {
                let disc_path = origin.ok_or(VfsError::NotFound)?;
                let data = self.volume.read_file(&disc_path)?;
                let cache_path = self.staging_path_for(ino, "cache");
                fs::write(&cache_path, &data)?;
                if let Some(node) = self.nodes.get_mut(&ino) {
                    node.backing = Some(FileBacking::OnDisc {
                        cached_file: Some(cache_path.clone()),
                    });
                }
                Ok(Some(cache_path))
            }
            None => Err(VfsError::IsADirectory),
        }
    }

    /// Copy-on-Write: ensure a non-ephemeral regular file has a writable `StagedFile`.
    fn ensure_writable_staged(&mut self, ino: u64) -> Result<Option<PathBuf>> {
        let (ephemeral, origin, backing) = {
            let node = self.nodes.get(&ino).ok_or(VfsError::NotFound)?;
            if node.kind != VFileType::RegularFile {
                return Err(VfsError::IsADirectory);
            }
            (
                node.ephemeral,
                node.origin_disc_path.clone(),
                node.backing.clone(),
            )
        };
        if ephemeral {
            return Ok(None);
        }
        if self.read_only {
            return Err(VfsError::ReadOnly);
        }
        match backing {
            Some(FileBacking::StagedFile(p)) => Ok(Some(p)),
            Some(FileBacking::OnDisc { cached_file }) => {
                let stage_path = self.staging_path_for(ino, "stage");
                if let Some(cp) = cached_file {
                    fs::copy(&cp, &stage_path)?;
                } else if let Some(disc_path) = origin {
                    let data = self.volume.read_file(&disc_path)?;
                    fs::write(&stage_path, &data)?;
                } else {
                    File::create(&stage_path)?;
                }
                if let Some(node) = self.nodes.get_mut(&ino) {
                    node.backing = Some(FileBacking::StagedFile(stage_path.clone()));
                    node.content_dirty = true;
                }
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
        if let Some(path) = self.ensure_readable_path(ino)? {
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
        } else {
            let node = self.nodes.get(&ino).ok_or(VfsError::NotFound)?;
            if let Some(FileBacking::EphemeralRam(ref data)) = node.backing {
                let off = offset as usize;
                if off >= data.len() {
                    return Ok(Vec::new());
                }
                let end = (off + size).min(data.len());
                Ok(data[off..end].to_vec())
            } else {
                Err(VfsError::IsADirectory)
            }
        }
    }

    pub fn write(&mut self, ino: u64, offset: u64, data: &[u8]) -> Result<usize> {
        if let Some(stage_path) = self.ensure_writable_staged(ino)? {
            // Check remaining disc free space roughly before accepting huge writes
            let cur_size = self.nodes.get(&ino).map(|n| n.size).unwrap_or(0);
            let new_end = offset.saturating_add(data.len() as u64);
            if new_end > cur_size {
                let growth = new_end - cur_size;
                let avail_bytes = self.estimated_free_bytes();
                if growth > avail_bytes {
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
                node.content_dirty = true;
            }
            self.last_write_at = Some(Instant::now());
            Ok(data.len())
        } else {
            // Ephemeral RAM junk file (never hits disc or sets last_write_at)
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
        if let Some(stage_path) = self.ensure_writable_staged(ino)? {
            let file = OpenOptions::new().read(true).write(true).open(&stage_path)?;
            file.set_len(new_size)?;
            if let Some(node) = self.nodes.get_mut(&ino) {
                node.size = new_size;
                node.mtime_sec = now_unix_secs();
                node.content_dirty = true;
            }
            self.last_write_at = Some(Instant::now());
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
        let parent_ephemeral = {
            let parent = self.nodes.get(&parent_ino).ok_or(VfsError::NotFound)?;
            if parent.kind != VFileType::Directory {
                return Err(VfsError::NotADirectory);
            }
            if parent.children.contains_key(name) {
                return Err(VfsError::AlreadyExists);
            }
            parent.ephemeral
        };

        let ephemeral = parent_ephemeral || is_macos_junk_name(name);
        if !ephemeral && self.read_only {
            return Err(VfsError::ReadOnly);
        }

        let ino = self.alloc_ino();
        let backing = if ephemeral {
            FileBacking::EphemeralRam(Vec::new())
        } else {
            let stage_path = self.staging_path_for(ino, "stage");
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
            origin_disc_path: None,
            ephemeral,
            content_dirty: !ephemeral,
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
        }
        Ok(attr)
    }

    pub fn mkdir(&mut self, parent_ino: u64, name: &str) -> Result<VAttr> {
        if name.is_empty() || name.contains('/') || name == "." || name == ".." {
            return Err(VfsError::InvalidInput(name.into()));
        }
        let parent_ephemeral = {
            let parent = self.nodes.get(&parent_ino).ok_or(VfsError::NotFound)?;
            if parent.kind != VFileType::Directory {
                return Err(VfsError::NotADirectory);
            }
            if parent.children.contains_key(name) {
                return Err(VfsError::AlreadyExists);
            }
            parent.ephemeral
        };

        let ephemeral = parent_ephemeral || is_macos_junk_name(name);
        if !ephemeral && self.read_only {
            return Err(VfsError::ReadOnly);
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
            origin_disc_path: None,
            ephemeral,
            content_dirty: false,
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
        let ephemeral = {
            let child = self.nodes.get(&child_ino).ok_or(VfsError::NotFound)?;
            if child.kind == VFileType::Directory {
                return Err(VfsError::IsADirectory);
            }
            child.ephemeral
        };
        if !ephemeral && self.read_only {
            return Err(VfsError::ReadOnly);
        }

        self.nodes
            .get_mut(&parent_ino)
            .unwrap()
            .children
            .remove(name);
        if let Some(removed) = self.nodes.remove(&child_ino) {
            self.cleanup_node_files(&removed);
        }
        if !ephemeral {
            self.last_write_at = Some(Instant::now());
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
        let (ephemeral, ephem_children) = {
            let child = self.nodes.get(&child_ino).ok_or(VfsError::NotFound)?;
            if child.kind != VFileType::Directory {
                return Err(VfsError::NotADirectory);
            }
            // Ignore ephemeral junk children (e.g. `.DS_Store`) when checking if a dir is empty!
            let has_real_child = child
                .children
                .values()
                .any(|&c| self.nodes.get(&c).is_some_and(|n| !n.ephemeral));
            if has_real_child {
                return Err(VfsError::DirectoryNotEmpty);
            }
            let eph: Vec<u64> = child.children.values().copied().collect();
            (child.ephemeral, eph)
        };
        if !ephemeral && self.read_only {
            return Err(VfsError::ReadOnly);
        }

        self.nodes
            .get_mut(&parent_ino)
            .unwrap()
            .children
            .remove(name);
        for c in ephem_children {
            self.nodes.remove(&c);
        }
        self.nodes.remove(&child_ino);
        if !ephemeral {
            self.last_write_at = Some(Instant::now());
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
        if src_parent == dst_parent && src_name == dst_name {
            return Ok(());
        }
        let src_ino = {
            let p = self.nodes.get(&src_parent).ok_or(VfsError::NotFound)?;
            *p.children.get(src_name).ok_or(VfsError::NotFound)?
        };
        let (src_kind, src_ephem) = {
            let n = self.nodes.get(&src_ino).ok_or(VfsError::NotFound)?;
            (n.kind, n.ephemeral)
        };
        let dst_parent_ephem = {
            let dp = self.nodes.get(&dst_parent).ok_or(VfsError::NotFound)?;
            if dp.kind != VFileType::Directory {
                return Err(VfsError::NotADirectory);
            }
            dp.ephemeral
        };

        let dst_ephem = dst_parent_ephem || is_macos_junk_name(dst_name);
        if (!src_ephem || !dst_ephem) && self.read_only {
            return Err(VfsError::ReadOnly);
        }

        // Prevent moving a directory inside itself
        if src_kind == VFileType::Directory {
            let mut cur = dst_parent;
            while cur != ROOT_INO {
                if cur == src_ino {
                    return Err(VfsError::InvalidInput("Cannot move directory into itself".into()));
                }
                cur = self.nodes.get(&cur).map(|n| n.parent).unwrap_or(ROOT_INO);
            }
        }

        // Handle existing destination (POSIX overwrite)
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

        // Detach from source parent, attach to destination parent
        self.nodes
            .get_mut(&src_parent)
            .unwrap()
            .children
            .remove(src_name);

        // If a junk file gets renamed to a real file (rare atomic-save pattern), promote RAM buffer to staged file!
        if src_ephem && !dst_ephem {
            if let Some(FileBacking::EphemeralRam(bytes)) =
                self.nodes.get(&src_ino).and_then(|n| n.backing.clone())
            {
                let sp = self.staging_path_for(src_ino, "stage");
                fs::write(&sp, &bytes)?;
                if let Some(n) = self.nodes.get_mut(&src_ino) {
                    n.backing = Some(FileBacking::StagedFile(sp));
                    n.ephemeral = false;
                    n.content_dirty = true;
                }
            }
        }

        if let Some(n) = self.nodes.get_mut(&src_ino) {
            n.parent = dst_parent;
            n.name = dst_name.to_string();
            if dst_ephem {
                n.ephemeral = true;
            }
        }
        self.nodes
            .get_mut(&dst_parent)
            .unwrap()
            .children
            .insert(dst_name.to_string(), src_ino);

        if !src_ephem || !dst_ephem {
            self.last_write_at = Some(Instant::now());
        }
        Ok(())
    }

    fn cleanup_node_files(&self, node: &VNode) {
        match &node.backing {
            Some(FileBacking::StagedFile(p)) => {
                let _ = fs::remove_file(p);
            }
            Some(FileBacking::OnDisc {
                cached_file: Some(p),
            }) => {
                let _ = fs::remove_file(p);
            }
            _ => {}
        }
    }

    /// Estimate remaining free bytes on the optical disc minus currently staged dirty file bytes.
    pub fn estimated_free_bytes(&self) -> u64 {
        let raw_free = (self.vol_info.free_blocks as u64) * (SECTOR_SIZE as u64);
        let staged: u64 = self
            .nodes
            .values()
            .filter(|n| !n.ephemeral && n.kind == VFileType::RegularFile && n.content_dirty)
            .map(|n| n.size.div_ceil(SECTOR_SIZE as u64) * (SECTOR_SIZE as u64) + SECTOR_SIZE as u64)
            .sum();
        // Reserve 64 KiB for metadata/VAT/linking overhead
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

    /// Summarize all pending staged changes not yet burned to the optical disc.
    pub fn pending_summary(&self) -> PendingSummary {
        let mut created_dirs = Vec::new();
        let mut added_files = Vec::new();
        let mut modified_files = Vec::new();
        let mut renamed_paths = Vec::new();
        let mut total_staged_bytes = 0u64;

        let mut surviving_origins: HashSet<String> = HashSet::new();

        for node in self.nodes.values() {
            if node.ino == ROOT_INO || node.ephemeral {
                continue;
            }
            let Some(cur_path) = self.full_path(node.ino) else {
                continue;
            };
            match &node.origin_disc_path {
                None => match node.kind {
                    VFileType::Directory => created_dirs.push(cur_path),
                    VFileType::RegularFile => {
                        total_staged_bytes += node.size;
                        added_files.push((cur_path, node.size));
                    }
                },
                Some(orig) => {
                    surviving_origins.insert(orig.clone());
                    if *orig != cur_path {
                        renamed_paths.push((orig.clone(), cur_path.clone()));
                    }
                    if node.kind == VFileType::RegularFile && node.content_dirty {
                        total_staged_bytes += node.size;
                        modified_files.push((cur_path, node.size));
                    }
                }
            }
        }

        let mut deleted_paths: Vec<String> = self
            .committed_disc_paths
            .keys()
            .filter(|p| !surviving_origins.contains(*p))
            .cloned()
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

    /// Commit all pending overlay mutations to the optical disc as ONE sequential write + ONE VAT ICB!
    pub fn sync_to_disc(&mut self) -> Result<SyncReport> {
        let summary = self.pending_summary();
        if !summary.is_dirty() {
            return Ok(SyncReport {
                ops_committed: 0,
                bytes_written: 0,
                new_vat_lba: self.vol_info.vat_icb_lba,
                new_nwa: self.vol_info.next_writable_address,
                free_blocks: self.vol_info.free_blocks,
            });
        }
        if self.read_only {
            return Err(VfsError::ReadOnly);
        }

        // Build minimal ordered StagedOp list:
        // 1. Delete files whose origin no longer exists (and won't be overwritten in place)
        // 2. Delete removed directories (deepest-first) — wait: what if a file was moved out of a
        //    directory that was then deleted? Move/Rename MUST happen BEFORE deleting removed dirs!
        //
        // Exact conflict-free ordering:
        //   Phase A: Create new directories (shallowest-first) whose path does NOT conflict with
        //            a still-present old disc entry (if it does, delete old disc entry first).
        //   Phase B: Delete removed files first (frees names for renames / new dirs!).
        //   Phase C: Execute pure renames (handling any name-swap cycle via temporary name).
        //   Phase D: Create remaining new directories (shallowest-first).
        //   Phase E: Write new / content-modified files.
        //   Phase F: Delete removed directories (deepest-first, now empty after Phase B & C!).

        let mut ops: Vec<StagedOp> = Vec::new();
        let mut bytes_written: u64 = 0;

        let mut surviving_origins: HashSet<String> = HashSet::new();
        let mut current_nodes_snapshot: Vec<(u64, String, Option<String>, VFileType, bool)> =
            Vec::new();
        for node in self.nodes.values() {
            if node.ino == ROOT_INO || node.ephemeral {
                continue;
            }
            if let Some(cur_path) = self.full_path(node.ino) {
                if let Some(ref orig) = node.origin_disc_path {
                    surviving_origins.insert(orig.clone());
                }
                current_nodes_snapshot.push((
                    node.ino,
                    cur_path,
                    node.origin_disc_path.clone(),
                    node.kind,
                    node.content_dirty,
                ));
            }
        }

        // Track what paths currently live on the simulated target disc as we emit ops
        let mut disc_live: HashSet<String> = self.committed_disc_paths.keys().cloned().collect();

        // Phase B: Delete removed regular files first
        let mut removed_files: Vec<String> = self
            .committed_disc_paths
            .iter()
            .filter(|(p, is_dir)| !**is_dir && !surviving_origins.contains(*p))
            .map(|(p, _)| p.clone())
            .collect();
        removed_files.sort();
        for p in removed_files {
            ops.push(StagedOp::Delete { path: p.clone() });
            disc_live.remove(&p);
        }

        // Phase A1: Create new directories whose target path is already free on disc
        let mut new_dirs: Vec<String> = current_nodes_snapshot
            .iter()
            .filter(|(_, _, orig, kind, _)| orig.is_none() && *kind == VFileType::Directory)
            .map(|(_, cur, _, _, _)| cur.clone())
            .collect();
        new_dirs.sort_by_key(|p| (p.matches('/').count(), p.clone()));
        let mut deferred_new_dirs = Vec::new();
        for d in new_dirs {
            if disc_live.contains(&d) {
                deferred_new_dirs.push(d);
            } else {
                ops.push(StagedOp::Mkdir { path: d.clone() });
                disc_live.insert(d);
            }
        }

        // Phase C: Pure renames of surviving disc directories first (shallowest target first),
        // then surviving disc files!
        // Note: if a directory moved, its children's disc paths move WITH it!
        // To keep path tracking 100% deterministic even for nested renames, track live disc
        // path per inode (`ino_disc_path`).
        let mut ino_disc_path: HashMap<u64, String> = HashMap::new();
        for (ino, _, orig, _, _) in &current_nodes_snapshot {
            if let Some(p) = orig {
                ino_disc_path.insert(*ino, p.clone());
            }
        }

        // Sort surviving nodes by target depth (directories before files at same depth)
        let mut surviving: Vec<(u64, String, VFileType)> = current_nodes_snapshot
            .iter()
            .filter(|(_, _, orig, _, _)| orig.is_some())
            .map(|(ino, cur, _, kind, _)| (*ino, cur.clone(), *kind))
            .collect();
        surviving.sort_by_key(|(_, cur, kind)| {
            (
                cur.matches('/').count(),
                if *kind == VFileType::Directory { 0 } else { 1 },
                cur.clone(),
            )
        });

        let mut temp_counter = 0u32;
        for (ino, target_path, kind) in surviving {
            let cur_disc = match ino_disc_path.get(&ino) {
                Some(p) => p.clone(),
                None => continue,
            };
            if cur_disc == target_path {
                continue;
            }
            // If another live entry currently occupies `target_path`, park it at a temp name first
            if disc_live.contains(&target_path) {
                temp_counter += 1;
                let tmp = format!("/.__macudf_tmp_{temp_counter}");
                ops.push(StagedOp::Rename {
                    from: target_path.clone(),
                    to: tmp.clone(),
                });
                Self::rewrite_disc_prefix(&mut ino_disc_path, &mut disc_live, &target_path, &tmp);
            }
            ops.push(StagedOp::Rename {
                from: cur_disc.clone(),
                to: target_path.clone(),
            });
            if kind == VFileType::Directory {
                Self::rewrite_disc_prefix(&mut ino_disc_path, &mut disc_live, &cur_disc, &target_path);
            } else {
                disc_live.remove(&cur_disc);
                disc_live.insert(target_path.clone());
                ino_disc_path.insert(ino, target_path);
            }
        }

        // Phase D: Create any deferred new directories
        for d in deferred_new_dirs {
            if !disc_live.contains(&d) {
                ops.push(StagedOp::Mkdir { path: d.clone() });
                disc_live.insert(d);
            }
        }

        // Phase E: Write all newly created or content-dirty regular files
        let mut dirty_files: Vec<(u64, String)> = current_nodes_snapshot
            .iter()
            .filter(|(_, _, orig, kind, dirty)| {
                *kind == VFileType::RegularFile && (orig.is_none() || *dirty)
            })
            .map(|(ino, cur, _, _, _)| (*ino, cur.clone()))
            .collect();
        dirty_files.sort_by(|a, b| a.1.cmp(&b.1));
        for (ino, path) in dirty_files {
            let stage_path = match self.nodes.get(&ino).and_then(|n| n.backing.as_ref()) {
                Some(FileBacking::StagedFile(p)) => p.clone(),
                _ => continue,
            };
            let data = fs::read(&stage_path)?;
            bytes_written += data.len() as u64;
            ops.push(StagedOp::WriteFile {
                path: path.clone(),
                data,
            });
            disc_live.insert(path);
        }

        // Phase F: Delete removed directories (deepest-first)
        let mut removed_dirs: Vec<String> = self
            .committed_disc_paths
            .iter()
            .filter(|(p, is_dir)| **is_dir && !surviving_origins.contains(*p))
            .map(|(p, _)| p.clone())
            .collect();
        removed_dirs.sort_by(|a, b| {
            b.matches('/')
                .count()
                .cmp(&a.matches('/').count())
                .then_with(|| b.cmp(a))
        });
        for d in removed_dirs {
            if disc_live.contains(&d) {
                ops.push(StagedOp::Delete { path: d.clone() });
                disc_live.remove(&d);
            }
        }

        // Execute the single atomic VAT commit on the optical disc!
        let op_count = ops.len();
        self.volume.commit_batch(&ops)?;
        self.vol_info = self.volume.info()?;

        // Commit succeeded: promote all staged nodes to clean OnDisc state!
        let mut new_committed = BTreeMap::new();
        let all_inos: Vec<u64> = self.nodes.keys().copied().collect();
        for ino in all_inos {
            if ino == ROOT_INO {
                continue;
            }
            let (ephem, kind) = match self.nodes.get(&ino) {
                Some(n) => (n.ephemeral, n.kind),
                None => continue,
            };
            if ephem {
                continue;
            }
            let Some(cur_path) = self.full_path(ino) else {
                continue;
            };
            new_committed.insert(cur_path.clone(), kind == VFileType::Directory);

            if let Some(node) = self.nodes.get_mut(&ino) {
                node.origin_disc_path = Some(cur_path);
                node.content_dirty = false;
                if kind == VFileType::RegularFile {
                    if let Some(FileBacking::StagedFile(sp)) = node.backing.take() {
                        // Reuse the staged temp file as read cache!
                        node.backing = Some(FileBacking::OnDisc {
                            cached_file: Some(sp),
                        });
                    }
                }
            }
        }
        self.committed_disc_paths = new_committed;
        self.last_write_at = None;

        Ok(SyncReport {
            ops_committed: op_count,
            bytes_written,
            new_vat_lba: self.vol_info.vat_icb_lba,
            new_nwa: self.vol_info.next_writable_address,
            free_blocks: self.vol_info.free_blocks,
        })
    }

    fn rewrite_disc_prefix(
        ino_disc_path: &mut HashMap<u64, String>,
        disc_live: &mut HashSet<String>,
        old_prefix: &str,
        new_prefix: &str,
    ) {
        let old_slash = format!("{old_prefix}/");
        for p in ino_disc_path.values_mut() {
            if *p == old_prefix {
                *p = new_prefix.to_string();
            } else if let Some(rest) = p.strip_prefix(&old_slash) {
                *p = format!("{new_prefix}/{rest}");
            }
        }
        let updated: HashSet<String> = disc_live
            .drain()
            .map(|p| {
                if p == old_prefix {
                    new_prefix.to_string()
                } else if let Some(rest) = p.strip_prefix(&old_slash) {
                    format!("{new_prefix}/{rest}")
                } else {
                    p
                }
            })
            .collect();
        *disc_live = updated;
    }

    /// Flush all pending writes, optionally close session / finalize disc, and optionally eject tray.
    pub fn safe_eject(&mut self, close_session: bool, finalize: bool, eject_tray: bool) -> Result<SyncReport> {
        let report = self.sync_to_disc()?;
        if close_session || finalize {
            self.volume.close_session(finalize)?;
            self.vol_info = self.volume.info()?;
        }
        if eject_tray {
            self.volume.device().eject().map_err(macudf_udf::UdfError::Mmc)?;
        }
        Ok(report)
    }
}
