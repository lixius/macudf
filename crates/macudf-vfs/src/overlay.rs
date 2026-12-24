use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use macudf_mmc::{OpticalDevice, SECTOR_SIZE};
use macudf_udf::ecma167::UdfTimestamp;
use macudf_udf::{
    TreeCommitPlan, TreeDirChild, TreeDirWrite, TreeFileWrite, UdfError, UdfVolume, VolumeInfo,
    validate_udf_filename,
};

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
    /// Stored only on the optical disc (read via `origin_v_lbn` / `origin_disc_path` and lazily cached).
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
        bs // inline EFE = 1 sector
    } else {
        file_size.div_ceil(bs).saturating_mul(bs).saturating_add(bs) // data sectors + EFE sector
    }
}

/// Overlay POSIX virtual filesystem over `UdfVolume<D>`:
/// - Instant reads (with local read cache so Finder thumbnails don't hammer the laser)
/// - Instant local writes / renames / deletes staged in temp files
/// - Ephemeral RAM isolation for macOS junk files (`.DS_Store`, `._*`, `.Spotlight-V100`, `.Trashes`, etc.)
/// - Atomic declarative VAT batch commit (`sync_to_disc`) rebuilding only dirty directories by `virtual_lbn`
pub struct OverlayFs<D: OpticalDevice> {
    volume: Option<UdfVolume<D>>,
    vol_info: VolumeInfo,
    read_only: bool,
    draining: bool,
    staging_dir: PathBuf,
    next_ino: u64,
    root_v_lbn: u32,
    root_unique_id: u64,
    nodes: HashMap<u64, VNode>,
    /// Committed directory snapshots keyed by `dir_v_lbn` (used to detect minimal dirty dir set).
    committed_dirs: HashMap<u32, CommittedDirState>,
    /// Committed non-root disc entries keyed by `v_lbn`: `(last_committed_path, kind)`.
    committed_nodes: HashMap<u32, (String, VFileType)>,
    last_write_at: Option<Instant>,
}

impl<D: OpticalDevice> Drop for OverlayFs<D> {
    fn drop(&mut self) {
        // NEVER silently destroy uncommitted user staged data!
        if !self.pending_summary().is_dirty() {
            let _ = fs::remove_dir_all(&self.staging_dir);
        } else {
            eprintln!(
                "[macudf-vfs] WARNING: preserving uncommitted staging directory at {}",
                self.staging_dir.display()
            );
        }
    }
}

impl<D: OpticalDevice> OverlayFs<D> {
    /// Open an existing UDF volume into an overlay filesystem ready for mounting.
    pub fn open(mut volume: UdfVolume<D>) -> Result<Self> {
        let vol_info = volume.info()?;
        // Mount finalized, non-VAT, or legacy UDF 1.50 VAT volumes read-only.
        let read_only = vol_info.closed || !vol_info.is_vat || vol_info.udf_revision < 0x0200;

        let root_v_lbn = volume.root_virtual_lbn();
        let root_unique_id = volume.root_unique_id().unwrap_or(0);
        volume.observe_unique_id(root_unique_id);

        let seq = STAGING_SEQ.fetch_add(1, Ordering::Relaxed);
        let staging_dir = std::env::temp_dir().join(format!(
            "macudf-stage-{}-{}",
            std::process::id(),
            seq
        ));
        fs::create_dir_all(&staging_dir)?;

        let mut fs_obj = Self {
            volume: Some(volume),
            vol_info,
            read_only,
            draining: false,
            staging_dir,
            next_ino: ROOT_INO + 1,
            root_v_lbn,
            root_unique_id,
            nodes: HashMap::new(),
            committed_dirs: HashMap::new(),
            committed_nodes: HashMap::new(),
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
                children: BTreeMap::new(),
                backing: None,
            },
        );

        // Recursively index existing disc directory tree (metadata-only walk)
        fs_obj.load_disc_tree(ROOT_INO, root_v_lbn, root_v_lbn, "/")?;

        // Inject ephemeral `.metadata_never_index` at root so Spotlight leaves the disc alone!
        fs_obj.inject_ephemeral_file(ROOT_INO, ".metadata_never_index", Vec::new());

        Ok(fs_obj)
    }

    fn vol_mut(&mut self) -> &mut UdfVolume<D> {
        self.volume.as_mut().expect("UdfVolume already extracted")
    }

    pub fn volume_info(&self) -> &VolumeInfo {
        &self.vol_info
    }

    pub fn staging_dir(&self) -> &Path {
        &self.staging_dir
    }

    pub fn is_read_only(&self) -> bool {
        self.read_only
    }

    /// Freeze or unfreeze new non-ephemeral mutations (used before unmount-sync so Finder cannot
    /// race new writes while keeping the mount alive if sync fails).
    pub fn set_draining(&mut self, draining: bool) {
        self.draining = draining;
    }

    pub fn is_draining(&self) -> bool {
        self.draining
    }

    fn mutations_disallowed(&self) -> bool {
        self.read_only || self.draining
    }

    /// Returns true if `ino` or ANY ancestor of `ino` is marked as an ephemeral macOS junk root.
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
            if n.kind == VFileType::RegularFile
                && matches!(n.backing, Some(FileBacking::OnDisc { .. }))
            {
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

    fn staging_path_for(&self, ino: u64, prefix: &str) -> PathBuf {
        self.staging_dir.join(format!("{prefix}_{ino}.bin"))
    }

    fn load_disc_tree(
        &mut self,
        dir_ino: u64,
        dir_v_lbn: u32,
        parent_v_lbn: u32,
        disc_dir_path: &str,
    ) -> Result<()> {
        let entries = self.vol_mut().list_dir(disc_dir_path, false)?;
        let mut dir_children_state: BTreeMap<String, (u32, VFileType)> = BTreeMap::new();

        for entry in entries {
            self.vol_mut().observe_unique_id(entry.unique_id);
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
                children: BTreeMap::new(),
                backing: if entry.is_dir {
                    None
                } else {
                    Some(FileBacking::OnDisc { cached_file: None })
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

    /// Reconstruct current full POSIX path for `ino`.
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

    fn read_disc_payload(&mut self, origin_v_lbn: Option<u32>, origin_path: Option<String>) -> Result<Vec<u8>> {
        if let Some(v_lbn) = origin_v_lbn {
            return Ok(self.vol_mut().read_file_by_v_lbn(v_lbn)?);
        }
        if let Some(disc_path) = origin_path {
            return Ok(self.vol_mut().read_file(&disc_path)?);
        }
        Err(VfsError::NotFound)
    }

    /// Ensure an `OnDisc` file is materialized in local read cache or staging file.
    fn ensure_readable_path(&mut self, ino: u64) -> Result<Option<PathBuf>> {
        let (origin_v, origin_path, backing) = {
            let node = self.nodes.get(&ino).ok_or(VfsError::NotFound)?;
            if node.kind != VFileType::RegularFile {
                return Err(VfsError::IsADirectory);
            }
            (
                node.origin_v_lbn,
                node.origin_disc_path.clone(),
                node.backing.clone(),
            )
        };
        match backing {
            Some(FileBacking::EphemeralRam(_)) => Ok(None),
            Some(FileBacking::StagedFile(p)) => Ok(Some(p)),
            Some(FileBacking::OnDisc {
                cached_file: Some(p),
            }) => Ok(Some(p)),
            Some(FileBacking::OnDisc { cached_file: None }) => {
                let data = self.read_disc_payload(origin_v, origin_path)?;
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
    /// Checks WORM disc space BEFORE copying an existing `OnDisc` file to staging!
    fn ensure_writable_staged(&mut self, ino: u64, projected_size: Option<u64>) -> Result<Option<PathBuf>> {
        let ephemeral = self.is_effectively_ephemeral(ino);
        let (origin_v, origin_path, cur_size, backing) = {
            let node = self.nodes.get(&ino).ok_or(VfsError::NotFound)?;
            if node.kind != VFileType::RegularFile {
                return Err(VfsError::IsADirectory);
            }
            (
                node.origin_v_lbn,
                node.origin_disc_path.clone(),
                node.size,
                node.backing.clone(),
            )
        };
        if ephemeral {
            // If a previously staged/on-disc file was moved into `.Trashes`, allow local RAM/file ops
            // without touching disc state.
            match backing {
                Some(FileBacking::StagedFile(p)) => return Ok(Some(p)),
                _ => return Ok(None),
            }
        }
        if self.mutations_disallowed() {
            return Err(VfsError::ReadOnly);
        }
        match backing {
            Some(FileBacking::StagedFile(p)) => Ok(Some(p)),
            Some(FileBacking::OnDisc { cached_file }) => {
                // On WORM media, modifying even 1 byte of an existing OnDisc file requires burning a
                // full new copy of the file! Verify space BEFORE mutating state.
                let target_size = projected_size.unwrap_or(cur_size);
                let needed = file_burn_cost_bytes(target_size);
                if needed > self.estimated_free_bytes() {
                    return Err(VfsError::NoSpace);
                }

                let stage_path = self.staging_path_for(ino, "stage");
                if let Some(cp) = cached_file {
                    fs::copy(&cp, &stage_path)?;
                } else if origin_v.is_some() || origin_path.is_some() {
                    let data = self.read_disc_payload(origin_v, origin_path)?;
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
                }
            }
            if !ephemeral {
                self.last_write_at = Some(Instant::now());
            }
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
                }
            }
            if !ephemeral {
                self.last_write_at = Some(Instant::now());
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
            if self.mutations_disallowed() {
                return Err(VfsError::ReadOnly);
            }
            validate_non_ephemeral_name(name)?;
            if (SECTOR_SIZE as u64) > self.estimated_free_bytes() {
                return Err(VfsError::NoSpace);
            }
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
            origin_v_lbn: None,
            origin_unique_id: None,
            origin_disc_path: None,
            ephemeral_root: own_junk,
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
            if self.mutations_disallowed() {
                return Err(VfsError::ReadOnly);
            }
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
        let ephemeral = self.is_effectively_ephemeral(child_ino);
        {
            let child = self.nodes.get(&child_ino).ok_or(VfsError::NotFound)?;
            if child.kind == VFileType::Directory {
                return Err(VfsError::IsADirectory);
            }
        }
        if !ephemeral && self.mutations_disallowed() {
            return Err(VfsError::ReadOnly);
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
            // Ignore ephemeral junk children (e.g. `.DS_Store`) when checking if a non-ephemeral dir is empty!
            let has_real_child = child
                .children
                .values()
                .any(|&c| {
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
        if !ephemeral && self.mutations_disallowed() {
            return Err(VfsError::ReadOnly);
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

    /// Pre-check every non-junk node inside a subtree that is being promoted from ephemeral -> real,
    /// ensuring all filenames fit UDF CS0 limits and total bytes fit remaining disc space.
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

    /// Recursively promote `EphemeralRam` files inside a subtree moved out of `.TemporaryItems`/`.Trashes`
    /// into real `StagedFile`s so they will be burned on next sync.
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
                let sp = self.staging_path_for(ino, "stage");
                fs::write(&sp, &bytes)?;
                if let Some(n) = self.nodes.get_mut(&ino) {
                    n.backing = Some(FileBacking::StagedFile(sp));
                    n.content_dirty = true;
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
        if (!src_ephem || !dst_ephem) && self.mutations_disallowed() {
            return Err(VfsError::ReadOnly);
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

        // Prevent moving a directory inside itself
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

        // Detach from source parent, update node, attach to destination parent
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

        // If moved from ephemeral (e.g. `.TemporaryItems` / `.Trashes`) into real tree, promote RAM files!
        if src_ephem && !dst_ephem {
            self.promote_ephemeral_subtree(src_ino)?;
        }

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

    /// Estimate remaining free bytes on the optical disc minus currently staged dirty file/dir bytes.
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
        // Reserve 64 KiB for dirty directory rewrites / VAT / DVD ECC padding / CD linking overhead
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

    /// Commit all pending overlay mutations to the optical disc as ONE sequential write + ONE VAT ICB!
    ///
    /// Uses declarative node-identity (`virtual_lbn`) tree diffing:
    /// - Writes only newly created or content-modified files
    /// - Rebuilds only newly created or structurally-changed directories (compacting obsolete FIDs)
    /// - Frees unreachable previously-committed VAT entries
    /// Immune to path-collision, delete-recreate, rename-cycle, and `.Trashes` ordering bugs.
    pub fn sync_to_disc(&mut self) -> Result<SyncReport> {
        if self.read_only {
            return Err(VfsError::ReadOnly);
        }

        // 1. Collect all reachable non-ephemeral nodes in deterministic tree order
        let mut live_inos: Vec<u64> = Vec::new();
        self.visit_live_nodes(ROOT_INO, &mut |n| {
            live_inos.push(n.ino);
        });

        let mut existing_identities: HashMap<u64, (u32, u64)> = HashMap::new();
        let mut live_v_lbns: HashSet<u32> = HashSet::new();
        let mut total_live_files: u32 = 0;
        let mut total_live_dirs: u32 = 0;

        for &ino in &live_inos {
            let n = &self.nodes[&ino];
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

        // 2. Collect dirty file writes
        let mut file_writes: Vec<TreeFileWrite> = Vec::new();
        for &ino in &live_inos {
            let n = &self.nodes[&ino];
            if n.kind != VFileType::RegularFile {
                continue;
            }
            if n.origin_v_lbn.is_none() || n.content_dirty {
                let data = match n.backing.as_ref() {
                    Some(FileBacking::StagedFile(p)) => fs::read(p)?,
                    Some(FileBacking::OnDisc {
                        cached_file: Some(p),
                    }) => fs::read(p)?,
                    Some(FileBacking::OnDisc { cached_file: None }) => {
                        let ov = n.origin_v_lbn;
                        let op = n.origin_disc_path.clone();
                        self.read_disc_payload(ov, op)?
                    }
                    Some(FileBacking::EphemeralRam(b)) => b.clone(),
                    None => Vec::new(),
                };
                let n = &self.nodes[&ino];
                file_writes.push(TreeFileWrite {
                    node_id: ino,
                    v_lbn: n.origin_v_lbn,
                    unique_id: n.origin_unique_id,
                    mtime_sec: n.mtime_sec,
                    data,
                });
            }
        }

        // 3. Collect dirty directories (new dirs, moved dirs whose parent v_lbn changed,
        //    or dirs whose live child map `(name -> (v_lbn, kind))` changed)
        let mut dir_writes: Vec<TreeDirWrite> = Vec::new();
        for &ino in &live_inos {
            let n = &self.nodes[&ino];
            if n.kind != VFileType::Directory {
                continue;
            }

            let mut live_children: Vec<TreeDirChild> = Vec::new();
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
                match child.origin_v_lbn {
                    Some(cv) => {
                        cur_child_map.insert(cname.clone(), (cv, child.kind));
                    }
                    None => {
                        has_new_child = true;
                    }
                }
            }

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

        // 4. Collect freed virtual LBNs (previously committed nodes no longer in live tree)
        let mut freed_v_lbns: Vec<u32> = self
            .committed_nodes
            .keys()
            .copied()
            .filter(|v| !live_v_lbns.contains(v))
            .collect();
        freed_v_lbns.sort_unstable();

        if file_writes.is_empty() && dir_writes.is_empty() && freed_v_lbns.is_empty() {
            return Ok(SyncReport {
                ops_committed: 0,
                bytes_written: 0,
                new_vat_lba: self.vol_info.vat_icb_lba,
                new_nwa: self.vol_info.next_writable_address,
                free_blocks: self.vol_info.free_blocks,
            });
        }

        let plan = TreeCommitPlan {
            root_node_id: ROOT_INO,
            existing_identities,
            file_writes,
            dir_writes,
            freed_v_lbns,
            total_live_files,
            total_live_dirs,
        };

        // 5. Execute the single atomic VAT commit on the optical disc!
        let logical_change_count = self.pending_summary().change_count();
        let outcome = self.vol_mut().commit_tree(&plan)?;
        self.vol_info = self.vol_mut().info()?;

        // 6. Commit succeeded: promote live nodes to clean OnDisc state and rebuild committed snapshots!
        let live_set: HashSet<u64> = live_inos.iter().copied().collect();
        let mut new_committed_nodes: HashMap<u32, (String, VFileType)> = HashMap::new();

        for &ino in &live_inos {
            let (v_lbn, uid) = outcome.identities[&ino];
            let cur_path = self.full_path(ino).unwrap_or_else(|| "/".into());
            let kind = self.nodes[&ino].kind;
            if ino != ROOT_INO {
                new_committed_nodes.insert(v_lbn, (cur_path.clone(), kind));
            }
            if let Some(node) = self.nodes.get_mut(&ino) {
                node.origin_v_lbn = Some(v_lbn);
                node.origin_unique_id = Some(uid);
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

        let mut new_committed_dirs: HashMap<u32, CommittedDirState> = HashMap::new();
        for &ino in &live_inos {
            let n = &self.nodes[&ino];
            if n.kind != VFileType::Directory {
                continue;
            }
            let dir_v = n.origin_v_lbn.unwrap();
            let parent_v = self.nodes[&n.parent].origin_v_lbn.unwrap_or(self.root_v_lbn);
            let mut child_map = BTreeMap::new();
            for (cname, &cino) in &n.children {
                if !live_set.contains(&cino) {
                    continue;
                }
                let child = &self.nodes[&cino];
                if let Some(cv) = child.origin_v_lbn {
                    child_map.insert(cname.clone(), (cv, child.kind));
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

        // 7. Scrub stale disc identities from any nodes remaining inside ephemeral subtrees (e.g. `.Trashes`)
        //    so dragging an item back out of Trash after sync never references a freed VAT slot!
        let ephemeral_inos: Vec<u64> = self
            .nodes
            .keys()
            .copied()
            .filter(|ino| !live_set.contains(ino))
            .collect();
        for ino in ephemeral_inos {
            if let Some(node) = self.nodes.get_mut(&ino) {
                if node.origin_v_lbn.is_some() {
                    node.origin_v_lbn = None;
                    node.origin_unique_id = None;
                    node.origin_disc_path = None;
                    if node.kind == VFileType::RegularFile {
                        match node.backing.take() {
                            Some(FileBacking::OnDisc {
                                cached_file: Some(cp),
                            }) => {
                                node.backing = Some(FileBacking::StagedFile(cp));
                                node.content_dirty = true;
                            }
                            Some(FileBacking::OnDisc { cached_file: None }) => {
                                node.backing = Some(FileBacking::EphemeralRam(Vec::new()));
                                node.size = 0;
                            }
                            other => {
                                node.backing = other;
                            }
                        }
                    }
                }
            }
        }

        self.committed_nodes = new_committed_nodes;
        self.committed_dirs = new_committed_dirs;
        self.last_write_at = None;

        Ok(SyncReport {
            ops_committed: if logical_change_count > 0 {
                logical_change_count
            } else {
                outcome.ops_committed
            },
            bytes_written: outcome.bytes_written,
            new_vat_lba: self.vol_info.vat_icb_lba,
            new_nwa: self.vol_info.next_writable_address,
            free_blocks: self.vol_info.free_blocks,
        })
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

    /// Run only the post-sync hardware steps (close session / finalize / eject tray), used when
    /// the caller already synced and unmounted the VFS mountpoint cleanly.
    pub fn finish_eject(&mut self, close_session: bool, finalize: bool, eject_tray: bool) -> Result<()> {
        if close_session || finalize {
            self.vol_mut().close_session(finalize)?;
            self.vol_info = self.vol_mut().info()?;
        }
        if eject_tray {
            self.vol_mut()
                .device()
                .eject()
                .map_err(macudf_udf::UdfError::Mmc)?;
        }
        Ok(())
    }
}
