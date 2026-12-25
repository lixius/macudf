use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

static VOL_SET_RAND_SEQ: AtomicU64 = AtomicU64::new(1);

fn random_u64() -> u64 {
    let mut buf = [0u8; 8];
    if let Ok(mut f) = File::open("/dev/urandom") {
        if f.read_exact(&mut buf).is_ok() {
            return u64::from_le_bytes(buf);
        }
    }
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    let seq = VOL_SET_RAND_SEQ.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id() as u64;
    nanos
        .wrapping_mul(0x9E37_79B9_7F4A_7C15)
        ^ pid.rotate_left(17)
        ^ seq.wrapping_mul(0xBF58_476D_1CE4_E5B9)
}

use macudf_mmc::{CloseFunction, DiscStatus, MAX_TRANSFER_SECTORS, OpticalDevice, SECTOR_SIZE};

use crate::descriptors::{
    NO_PREV_VAT, ParsedFid, ParsedIcb, ParsedVat, VolumeDescriptors, build_avdp_sector,
    build_efe_sector, build_fsd_sector, build_iuvd_sector, build_lvd_sector, build_lvid_sector,
    build_pd_sector, build_pvd_sector, build_td_sector, build_usd_sector, build_vat_sectors,
    build_vrs_sector, encode_fid_stream, make_virtual_icb_ad, parse_fsd_root_icb,
    parse_vds_sectors, vat_sector_count,
};
use crate::ecma167::{
    DescriptorTag, ExtentAd, LbAddr, LongAd, ShortAd, UDF_REV_201, UdfTimestamp, alloc_type,
    fid_char, file_type, tag_id,
};
use crate::error::{Result, UdfError};

/// Standard sequential layout constants (16-sector = 32 KiB aligned for DVD-R & CD-R).
const MVDS_START: u32 = 32;
const VDS_SECTORS: u32 = 16;
const RVDS_START: u32 = 48;
const LVIS_START: u32 = 64;
const LVIS_SECTORS: u32 = 16;
const AVDP_LBA: u32 = 256;
const PARTITION_START: u32 = 272;

/// Max payload bytes that can be stored inline inside an EFE (2048 - 216 = 1832).
const MAX_INLINE_EFE_BYTES: usize = SECTOR_SIZE - 216;
/// Max bytes in a single ECMA-167 allocation descriptor (aligned to 2048 bytes, < 1 GiB).
const MAX_SINGLE_EXTENT_BYTES: usize = 0x3FFF_F800;

/// Standard POSIX-like UDF permissions (5 bits per class: Exec=1, Write=2, Read=4, ChAttr=8, Del=16):
/// - Directories: rwxrwxrwx + ChAttr + Del = 0x1F | (0x1F << 5) | (0x1F << 10) = 0x7FFF
/// - Files:       rw-rw-rw- + ChAttr + Del = 0x1E | (0x1E << 5) | (0x1E << 10) = 0x7BDE
const DIR_PERMISSIONS: u32 = 0x0000_7FFF;
const FILE_PERMISSIONS: u32 = 0x0000_7BDE;

/// Maximum number of Allocation Extent Descriptor (Tag 258) continuation hops per file.
const MAX_AED_DEPTH: usize = 64;

#[derive(Debug, Clone)]
pub struct DirEntry {
    pub name: String,
    pub is_dir: bool,
    pub size: u64,
    pub virtual_lbn: u32,
    pub unique_id: u64,
    pub modify_time: UdfTimestamp,
    pub deleted: bool,
}

#[derive(Debug, Clone)]
pub struct VolumeInfo {
    pub label: String,
    pub is_vat: bool,
    pub udf_revision: u16,
    pub partition_start: u32,
    pub partition_length: u32,
    pub vat_icb_lba: Option<u32>,
    pub vat_entries: usize,
    pub num_files: u32,
    pub num_dirs: u32,
    pub next_writable_address: u32,
    pub free_blocks: u32,
    pub closed: bool,
    pub num_sessions: u16,
    pub active_track: u16,
    pub session_open: bool,
    pub recovered_from_interrupted_burn: bool,
}

/// A batch of mutations staged in memory and committed as ONE sequential write + ONE VAT update!
#[derive(Debug, Clone)]
pub enum StagedOp {
    Mkdir { path: String },
    WriteFile { path: String, data: Vec<u8> },
    Delete { path: String },
    Rename { from: String, to: String },
}

/// Payload source for streaming burn in `UdfVolume::commit_tree`.
#[derive(Debug, Clone)]
pub enum TreeFileSource {
    Memory(Vec<u8>),
    FilePath { path: PathBuf, len: u64 },
}

impl TreeFileSource {
    pub fn len(&self) -> u64 {
        match self {
            Self::Memory(b) => b.len() as u64,
            Self::FilePath { len, .. } => *len,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// Declarative file write inside a `TreeCommitPlan`.
#[derive(Debug, Clone)]
pub struct TreeFileWrite {
    pub node_id: u64,
    pub v_lbn: Option<u32>,
    pub unique_id: Option<u64>,
    pub mtime_sec: i64,
    pub source: TreeFileSource,
}

/// Declarative child entry inside a `TreeDirWrite`.
#[derive(Debug, Clone)]
pub struct TreeDirChild {
    pub name: String,
    pub is_dir: bool,
    pub node_id: u64,
}

/// Declarative dirty-directory rebuild inside a `TreeCommitPlan`.
#[derive(Debug, Clone)]
pub struct TreeDirWrite {
    pub node_id: u64,
    pub v_lbn: Option<u32>,
    pub unique_id: Option<u64>,
    pub parent_node_id: u64,
    pub mtime_sec: i64,
    pub children: Vec<TreeDirChild>,
}

/// Full declarative snapshot delta committed as ONE sequential burn + ONE VAT update.
#[derive(Debug, Clone)]
pub struct TreeCommitPlan {
    pub root_node_id: u64,
    /// Existing `(v_lbn, unique_id)` for all surviving committed nodes referenced by dirty dirs (including root).
    pub existing_identities: HashMap<u64, (u32, u64)>,
    pub file_writes: Vec<TreeFileWrite>,
    pub dir_writes: Vec<TreeDirWrite>,
    pub freed_v_lbns: Vec<u32>,
    pub total_live_files: u32,
    pub total_live_dirs: u32,
}

#[derive(Debug, Clone)]
pub struct TreeCommitOutcome {
    pub identities: HashMap<u64, (u32, u64)>,
    pub ops_committed: usize,
    pub bytes_written: u64,
}

/// High-level UDF 2.01 Sequential + VAT filesystem handle operating over any `OpticalDevice`.
pub struct UdfVolume<D: OpticalDevice> {
    device: D,
    vds: VolumeDescriptors,
    root_icb: LongAd,
    vat: Option<ParsedVat>,
    vat_icb_phys_lbn: Option<u32>,
    next_unique_id: u64,
    recovered_from_interrupted_burn: bool,
}

impl<D: OpticalDevice> UdfVolume<D> {
    pub fn into_device(self) -> D {
        self.device
    }

    pub fn device(&mut self) -> &mut D {
        &mut self.device
    }

    pub fn root_virtual_lbn(&self) -> u32 {
        self.root_icb.location.lbn
    }

    pub fn root_unique_id(&mut self) -> Result<u64> {
        let icb = self.read_icb(self.root_icb.location)?;
        Ok(icb.unique_id)
    }

    /// Ensure future allocated UDF UniqueIDs stay strictly above all observed on-disc UniqueIDs.
    pub fn observe_unique_id(&mut self, uid: u64) {
        self.next_unique_id = self.next_unique_id.max(uid.saturating_add(1));
    }

    /// Read a regular file directly by its virtual LBN (O(1) VAT lookup, independent of path renames).
    pub fn read_file_by_v_lbn(&mut self, v_lbn: u32) -> Result<Vec<u8>> {
        let part_ref = self
            .vds
            .virtual_part_ref
            .unwrap_or(self.vds.physical_part_ref);
        let icb = self.read_icb(LbAddr {
            lbn: v_lbn,
            partition_ref: part_ref,
        })?;
        if icb.file_type == file_type::DIRECTORY {
            return Err(UdfError::IsADirectory(format!("vLBN {v_lbn}")));
        }
        self.read_icb_data(&icb)
    }

    /// Read a byte range `[offset, offset + len)` from a regular file by its virtual LBN,
    /// fetching ONLY the optical sectors overlapping the requested range!
    pub fn read_file_range_by_v_lbn(
        &mut self,
        v_lbn: u32,
        offset: u64,
        len: usize,
    ) -> Result<Vec<u8>> {
        if len == 0 {
            return Ok(Vec::new());
        }
        let part_ref = self
            .vds
            .virtual_part_ref
            .unwrap_or(self.vds.physical_part_ref);
        let icb = self.read_icb(LbAddr {
            lbn: v_lbn,
            partition_ref: part_ref,
        })?;
        if icb.file_type == file_type::DIRECTORY {
            return Err(UdfError::IsADirectory(format!("vLBN {v_lbn}")));
        }
        Self::read_icb_range_raw(
            &mut self.device,
            &self.vds,
            self.vat.as_ref(),
            &icb,
            offset,
            len,
        )
    }

    /// Compute a stable hex fingerprint for this volume (used to scope persistent staging directories).
    /// Incorporates PVD VolumeSetIdentifier and RecordingDateAndTime so two separately formatted
    /// discs with the same label and capacity never share a persistent staging directory.
    pub fn volume_fingerprint(&self) -> String {
        let mut h: u64 = 0xcbf2_9ce4_8422_2325;
        let mix = |h: &mut u64, bytes: &[u8]| {
            for &b in bytes {
                *h ^= b as u64;
                *h = h.wrapping_mul(0x0100_0000_01b3);
            }
        };
        mix(&mut h, self.vds.volume_label.as_bytes());
        mix(&mut h, &[0]);
        mix(&mut h, self.vds.volume_set_id.as_bytes());
        mix(&mut h, &[0]);
        mix(&mut h, &self.vds.pvd_recording_time);
        mix(&mut h, &self.vds.partition_start.to_le_bytes());
        mix(&mut h, &self.vds.partition_length.to_le_bytes());
        mix(&mut h, &self.vds.tag_serial.to_le_bytes());
        mix(&mut h, &self.root_icb.location.lbn.to_le_bytes());
        format!("{h:016x}")
    }

    /// Format a blank CD-R / DVD-R (or mock disc) with Windows Live File System–compatible
    /// UDF 2.01 Sequential + VAT layout.
    pub fn format_blank(mut device: D, volume_label: &str) -> Result<Self> {
        let cfg = device.get_configuration()?;
        let disc_info = device.read_disc_info()?;
        if disc_info.disc_status != DiscStatus::Empty {
            return Err(UdfError::InvalidUdf(format!(
                "Disc is not blank (status: {})",
                disc_info.disc_status
            )));
        }
        let track = device.active_track_info()?;
        if !track.nwa_valid || track.next_writable_address != 0 {
            return Err(UdfError::InvalidUdf(format!(
                "Blank disc track has unexpected NWA={} (valid={})",
                track.next_writable_address, track.nwa_valid
            )));
        }
        if track.free_blocks <= PARTITION_START + 16 {
            return Err(UdfError::InvalidUdf(format!(
                "Disc capacity too small ({} sectors)",
                track.free_blocks
            )));
        }

        // Configure incremental / variable-packet write parameters on the drive.
        device.set_write_params_incremental(cfg.current_profile)?;

        let total_sectors = track.free_blocks;
        let partition_length = total_sectors - PARTITION_START;
        let ts = UdfTimestamp::now_utc();
        let mut pvd_recording_time = [0u8; 12];
        ts.write(&mut pvd_recording_time);
        let tag_serial: u16 = 1;
        let rand_id = random_u64();
        let vol_set_id = format!(
            "{:04X}{:02X}{:02X}{:02X}{:02X}{:02X}_{:016X}_MACUDF",
            ts.year, ts.month, ts.day, ts.hour, ts.minute, ts.second, rand_id
        );

        // Allocate initial sectors 0..275 (275 sectors = 550 KiB written sequentially in one burst!)
        let mut sectors = vec![[0u8; SECTOR_SIZE]; (PARTITION_START + 3) as usize];

        // Volume Recognition Sequence at LBA 16..18
        sectors[16] = build_vrs_sector(b"BEA01");
        sectors[17] = build_vrs_sector(b"NSR03");
        sectors[18] = build_vrs_sector(b"TEA01");

        // MVDS at LBA 32..37
        sectors[MVDS_START as usize] =
            build_pvd_sector(MVDS_START, tag_serial, volume_label, &vol_set_id, ts);
        sectors[(MVDS_START + 1) as usize] =
            build_iuvd_sector(MVDS_START + 1, tag_serial, volume_label);
        sectors[(MVDS_START + 2) as usize] =
            build_pd_sector(MVDS_START + 2, tag_serial, PARTITION_START, partition_length);
        sectors[(MVDS_START + 3) as usize] = build_lvd_sector(
            MVDS_START + 3,
            tag_serial,
            volume_label,
            LVIS_START,
            LVIS_SECTORS * SECTOR_SIZE as u32,
        );
        sectors[(MVDS_START + 4) as usize] = build_usd_sector(MVDS_START + 4, tag_serial);
        sectors[(MVDS_START + 5) as usize] = build_td_sector(MVDS_START + 5, tag_serial);

        // RVDS mirror at LBA 48..53
        sectors[RVDS_START as usize] =
            build_pvd_sector(RVDS_START, tag_serial, volume_label, &vol_set_id, ts);
        sectors[(RVDS_START + 1) as usize] =
            build_iuvd_sector(RVDS_START + 1, tag_serial, volume_label);
        sectors[(RVDS_START + 2) as usize] =
            build_pd_sector(RVDS_START + 2, tag_serial, PARTITION_START, partition_length);
        sectors[(RVDS_START + 3) as usize] = build_lvd_sector(
            RVDS_START + 3,
            tag_serial,
            volume_label,
            LVIS_START,
            LVIS_SECTORS * SECTOR_SIZE as u32,
        );
        sectors[(RVDS_START + 4) as usize] = build_usd_sector(RVDS_START + 4, tag_serial);
        sectors[(RVDS_START + 5) as usize] = build_td_sector(RVDS_START + 5, tag_serial);

        // LVIS at LBA 64..65
        sectors[LVIS_START as usize] =
            build_lvid_sector(LVIS_START, tag_serial, partition_length, ts);
        sectors[(LVIS_START + 1) as usize] = build_td_sector(LVIS_START + 1, tag_serial);

        // AVDP at LBA 256
        sectors[AVDP_LBA as usize] = build_avdp_sector(
            AVDP_LBA,
            tag_serial,
            ExtentAd {
                length: VDS_SECTORS * SECTOR_SIZE as u32,
                location: MVDS_START,
            },
            ExtentAd {
                length: VDS_SECTORS * SECTOR_SIZE as u32,
                location: RVDS_START,
            },
        );

        // Partition starts at LBA 272 (P_rel = 0):
        // P_rel = 0: FSD (mapped by VAT[0] = 0), Root ICB = Virtual Partition 1, LBN 1
        let root_icb = LongAd::new_recorded(SECTOR_SIZE as u32, 1, 1);
        sectors[PARTITION_START as usize] =
            build_fsd_sector(0, tag_serial, volume_label, root_icb, ts);

        // P_rel = 1: Root Directory EFE (mapped by VAT[1] = 1) with inline parent FID
        let root_fids = vec![ParsedFid::new_parent(root_icb)];
        let root_fid_bytes = encode_fid_stream(&root_fids, tag_serial, Some(1), 0)?;
        sectors[(PARTITION_START + 1) as usize] = build_efe_sector(
            tag_serial,
            1, // Virtual LBN 1
            file_type::DIRECTORY,
            alloc_type::INLINE,
            DIR_PERMISSIONS,
            1, // self link
            root_fid_bytes.len() as u64,
            0,
            ts,
            0,
            &root_fid_bytes,
        );

        // Initial VAT ICB (maps V=0 -> P=0, V=1 -> P=1).
        // On DVD-R/DVD+R (16-sector ECC blocks), pad with zero sectors BEFORE the VAT ICB so the
        // entire burst is a multiple of 16 sectors (288 sectors = 18 ECC blocks) AND the VAT ICB
        // lands on the exact final sector (LBA 287) with zero trailing padding after it!
        let vat_rel_lbn: u32 = if cfg.current_profile.is_dvd() { 15 } else { 2 };
        let total_init_sectors = (PARTITION_START + vat_rel_lbn + 1) as usize;
        sectors.resize(total_init_sectors, [0u8; SECTOR_SIZE]);

        let vat = ParsedVat {
            is_udf201: true,
            volume_label: volume_label.to_string(),
            prev_vat_lbn: NO_PREV_VAT,
            num_files: 0,
            num_dirs: 1,
            min_read_rev: UDF_REV_201,
            min_write_rev: UDF_REV_201,
            max_write_rev: UDF_REV_201,
            entries: vec![0, 1],
        };
        let (vat_secs, vat_lbn) = build_vat_sectors(&vat, vat_rel_lbn, tag_serial, ts);
        assert_eq!(vat_secs.len(), 1);
        sectors[(PARTITION_START + vat_rel_lbn) as usize] = vat_secs[0];

        // Flatten and burn sequentially starting at LBA 0
        let mut flat = Vec::with_capacity(sectors.len() * SECTOR_SIZE);
        for s in &sectors {
            flat.extend_from_slice(s);
        }
        if let Some(p) = device.progress() {
            p.begin("正在写入 UDF 2.01 初始结构...", flat.len() as u64);
        }
        device.write_sectors(0, &flat)?;
        if let Some(p) = device.progress() {
            p.set_phase("正在刷新光驱缓存...");
        }
        device.synchronize_cache()?;
        if let Some(p) = device.progress() {
            p.clear();
        }

        let vds = VolumeDescriptors {
            volume_label: volume_label.to_string(),
            volume_set_id: vol_set_id,
            pvd_recording_time,
            logical_block_size: SECTOR_SIZE as u32,
            partition_start: PARTITION_START,
            partition_length,
            partition_access_type: 2,
            physical_part_ref: 0,
            virtual_part_ref: Some(1),
            fsd_location: LongAd::new_recorded(SECTOR_SIZE as u32, 0, 1),
            integrity_extent: ExtentAd {
                length: LVIS_SECTORS * SECTOR_SIZE as u32,
                location: LVIS_START,
            },
            mvds_extent: ExtentAd {
                length: VDS_SECTORS * SECTOR_SIZE as u32,
                location: MVDS_START,
            },
            rvds_extent: ExtentAd {
                length: VDS_SECTORS * SECTOR_SIZE as u32,
                location: RVDS_START,
            },
            tag_serial,
        };

        Ok(Self {
            device,
            vds,
            root_icb,
            vat: Some(vat),
            vat_icb_phys_lbn: Some(vat_lbn),
            next_unique_id: 16,
            recovered_from_interrupted_burn: false,
        })
    }

    /// Open an existing UDF volume (supports Windows Live File System / macOS / macudf UDF 1.50–2.01 VAT discs
    /// as well as read-only finalized UDF discs).
    pub fn open(mut device: D) -> Result<Self> {
        let track = device.active_track_info()?;
        let last_lba = if track.lra_valid && !track.blank {
            track.last_recorded_address
        } else if !track.blank && track.nwa_valid && track.next_writable_address > track.track_start_address {
            // Some USB optical drives report lra_valid=false on open incremental tracks;
            // the latest VAT ICB lies just before NWA (after any CD-R 7-sector linking gap or DVD-R ECC pad).
            track.next_writable_address - 1
        } else if track.blank && track.track_number > 1 {
            let prev = device.read_track_info((track.track_number - 1) as u32)?;
            if prev.lra_valid {
                prev.last_recorded_address
            } else {
                prev.track_start_address + prev.track_size.saturating_sub(1)
            }
        } else {
            let (cap_last, _) = device.read_capacity()?;
            cap_last
        };

        // 1. Read AVDP at LBA 256 (fallback to last_lba - 256 or last_lba)
        let avdp_sec = Self::find_avdp(&mut device, last_lba)?;
        let mvds_ext = ExtentAd::parse(&avdp_sec[16..24]);
        let rvds_ext = ExtentAd::parse(&avdp_sec[24..32]);

        // 2. Parse MVDS (fallback RVDS)
        let vds = Self::read_and_parse_vds(&mut device, mvds_ext, mvds_ext, rvds_ext)
            .or_else(|_| Self::read_and_parse_vds(&mut device, rvds_ext, mvds_ext, rvds_ext))?;

        if vds.logical_block_size != SECTOR_SIZE as u32 {
            return Err(UdfError::Unsupported(format!(
                "Only 2048-byte logical blocks are supported (got {})",
                vds.logical_block_size
            )));
        }

        // 3. If Virtual Partition exists, locate and load the latest VAT ICB by scanning backwards from last_lba
        //    (fast 128-sector tail scan with automatic chunked deep-scan recovery after interrupted burns).
        let (vat, vat_icb_phys_lbn, recovered_from_interrupted_burn) =
            if vds.virtual_part_ref.is_some() {
                let (parsed_vat, phys_lbn, deep_recovered) =
                    Self::find_and_load_vat(&mut device, &vds, last_lba)?;
                (Some(parsed_vat), Some(phys_lbn), deep_recovered)
            } else {
                (None, None, false)
            };

        // 4. Read File Set Descriptor -> Root Directory ICB
        let fsd_phys = Self::resolve_lba_raw(&vds, vat.as_ref(), vds.fsd_location.location)?;
        let fsd_sec = device.read_sector(fsd_phys)?;
        let root_icb = parse_fsd_root_icb(&fsd_sec)?;

        // 5. Determine next safe UniqueID (max of LVID UniqueID, root UniqueID + 1, and vat entries + 16)
        let mut next_uid = 16u64;
        if let Some(ref v) = vat {
            next_uid = next_uid.max(v.entries.len() as u64 + 16);
        }
        if vds.integrity_extent.length >= SECTOR_SIZE as u32 {
            if let Ok(lvid_sec) = device.read_sector(vds.integrity_extent.location) {
                if let Some(tag) = DescriptorTag::parse(&lvid_sec) {
                    if tag.tag_id == tag_id::LOGICAL_VOLUME_INTEGRITY_DESC {
                        let lvid_uid = u64::from_le_bytes(lvid_sec[40..48].try_into().unwrap());
                        next_uid = next_uid.max(lvid_uid);
                    }
                }
            }
        }

        Ok(Self {
            device,
            vds,
            root_icb,
            vat,
            vat_icb_phys_lbn,
            next_unique_id: next_uid,
            recovered_from_interrupted_burn,
        })
    }

    fn find_avdp(device: &mut D, last_lba: u32) -> Result<[u8; SECTOR_SIZE]> {
        let mut candidates = vec![AVDP_LBA];
        if last_lba >= 256 {
            candidates.push(last_lba - 256);
        }
        candidates.push(last_lba);
        for lba in candidates {
            if let Ok(sec) = device.read_sector(lba) {
                if let Some(tag) = DescriptorTag::parse(&sec) {
                    if tag.tag_id == tag_id::ANCHOR_VOLUME_DESC_PTR {
                        return Ok(sec);
                    }
                }
            }
        }
        Err(UdfError::InvalidUdf(
            "Could not locate a valid Anchor Volume Descriptor Pointer (AVDP)".into(),
        ))
    }

    fn read_and_parse_vds(
        device: &mut D,
        ext: ExtentAd,
        mvds_ext: ExtentAd,
        rvds_ext: ExtentAd,
    ) -> Result<VolumeDescriptors> {
        let count = (ext.length as usize).div_ceil(SECTOR_SIZE).min(64);
        if count == 0 {
            return Err(UdfError::InvalidUdf("Empty VDS extent".into()));
        }
        let mut sectors = Vec::with_capacity(count);
        for i in 0..count as u32 {
            sectors.push(device.read_sector(ext.location + i)?);
        }
        parse_vds_sectors(&sectors, mvds_ext, rvds_ext)
    }

    fn validate_candidate_vat(
        device: &mut D,
        vds: &VolumeDescriptors,
        vat: &ParsedVat,
    ) -> bool {
        let Ok(fsd_phys) = Self::resolve_lba_raw(vds, Some(vat), vds.fsd_location.location) else {
            return false;
        };
        let Ok(fsd_sec) = device.read_sector(fsd_phys) else {
            return false;
        };
        let Ok(root_icb) = parse_fsd_root_icb(&fsd_sec) else {
            return false;
        };
        let Ok(root_phys) = Self::resolve_lba_raw(vds, Some(vat), root_icb.location) else {
            return false;
        };
        let Ok(root_sec) = device.read_sector(root_phys) else {
            return false;
        };
        ParsedIcb::parse(&root_sec)
            .map(|icb| icb.file_type == file_type::DIRECTORY)
            .unwrap_or(false)
    }

    fn try_parse_vat_sector(
        device: &mut D,
        vds: &VolumeDescriptors,
        sec: &[u8],
        lba: u32,
    ) -> Option<(ParsedVat, u32)> {
        let rel_lbn = lba.checked_sub(vds.partition_start)?;
        let icb = ParsedIcb::parse(sec).ok()?;
        // Per ECMA-167 3/7.2.1, a genuine VAT ICB's DescriptorTag.TagLocation MUST equal its
        // physical-partition-relative LBN. This prevents backed-up .iso/.img file payloads
        // containing embedded VAT sectors from ever being misidentified as this disc's VAT.
        if icb.tag_location != rel_lbn {
            return None;
        }
        if icb.file_type == file_type::VAT {
            let data = Self::read_icb_data_raw(device, vds, None, &icb).ok()?;
            let vat = ParsedVat::parse_udf201(&data).ok()?;
            if Self::validate_candidate_vat(device, vds, &vat) {
                return Some((vat, rel_lbn));
            }
            return None;
        }
        if icb.file_type == file_type::UNSPECIFIED {
            if let Ok(data) = Self::read_icb_data_raw(device, vds, None, &icb) {
                if let Ok(vat) = ParsedVat::parse_udf150(&data) {
                    if Self::validate_candidate_vat(device, vds, &vat) {
                        return Some((vat, rel_lbn));
                    }
                }
            }
        }
        None
    }

    fn find_and_load_vat(
        device: &mut D,
        vds: &VolumeDescriptors,
        last_lba: u32,
    ) -> Result<(ParsedVat, u32, bool)> {
        if last_lba < vds.partition_start {
            return Err(UdfError::InvalidUdf(format!(
                "last_lba {last_lba} is before partition start {}",
                vds.partition_start
            )));
        }

        // Fast path: scan backwards up to 128 sectors (handles DVD-R 16-sector ECC padding & CD-R linking gaps)
        let fast_min = last_lba.saturating_sub(128).max(vds.partition_start);
        for lba in (fast_min..=last_lba).rev() {
            let Ok(sec) = device.read_sector(lba) else {
                continue;
            };
            if let Some((vat, rel)) = Self::try_parse_vat_sector(device, vds, &sec, lba) {
                return Ok((vat, rel, false));
            }
        }

        // Deep fallback recovery: if a burn was interrupted mid-file (power loss / cable pull),
        // the tail contains raw data sectors without a VAT. Scan backwards in 32-sector chunks
        // (with automatic single-sector fallback when a chunk straddles a CD-R linking gap) all the
        // way back to `partition_start` to recover the last complete VAT snapshot!
        let mut cursor = fast_min;
        let mut chunk_buf = vec![0u8; MAX_TRANSFER_SECTORS * SECTOR_SIZE];
        while cursor > vds.partition_start {
            let chunk_start = cursor
                .saturating_sub(MAX_TRANSFER_SECTORS as u32)
                .max(vds.partition_start);
            let chunk_len = (cursor - chunk_start) as usize;
            let byte_len = chunk_len * SECTOR_SIZE;
            if device
                .read_sectors(chunk_start, chunk_len as u16, &mut chunk_buf[..byte_len])
                .is_ok()
            {
                for i in (0..chunk_len).rev() {
                    let lba = chunk_start + i as u32;
                    let sec = &chunk_buf[i * SECTOR_SIZE..(i + 1) * SECTOR_SIZE];
                    if let Some((vat, rel)) = Self::try_parse_vat_sector(device, vds, sec, lba) {
                        return Ok((vat, rel, true));
                    }
                }
            } else {
                // Chunk straddled a linking gap or damaged sector: fall back to single-sector probes
                for lba in (chunk_start..cursor).rev() {
                    let Ok(sec) = device.read_sector(lba) else {
                        continue;
                    };
                    if let Some((vat, rel)) = Self::try_parse_vat_sector(device, vds, &sec, lba) {
                        return Ok((vat, rel, true));
                    }
                }
            }
            cursor = chunk_start;
        }

        Err(UdfError::InvalidUdf(format!(
            "Could not locate VAT ICB scanning backwards from LBA {last_lba} to {}",
            vds.partition_start
        )))
    }

    fn resolve_lba_raw(
        vds: &VolumeDescriptors,
        vat: Option<&ParsedVat>,
        addr: LbAddr,
    ) -> Result<u32> {
        if Some(addr.partition_ref) == vds.virtual_part_ref {
            let vat = vat.ok_or_else(|| {
                UdfError::InvalidUdf("Virtual partition reference without VAT".into())
            })?;
            let &phys_rel = vat.entries.get(addr.lbn as usize).ok_or_else(|| {
                UdfError::InvalidUdf(format!(
                    "Virtual LBN {} out of VAT bounds ({})",
                    addr.lbn,
                    vat.entries.len()
                ))
            })?;
            if phys_rel == 0xFFFF_FFFF {
                return Err(UdfError::InvalidUdf(format!(
                    "Virtual LBN {} is unmapped (0xFFFFFFFF)",
                    addr.lbn
                )));
            }
            Ok(vds.partition_start + phys_rel)
        } else if addr.partition_ref == vds.physical_part_ref {
            Ok(vds.partition_start + addr.lbn)
        } else {
            Err(UdfError::Unsupported(format!(
                "Unsupported partition reference {}",
                addr.partition_ref
            )))
        }
    }

    fn resolve_lba(&self, addr: LbAddr) -> Result<u32> {
        Self::resolve_lba_raw(&self.vds, self.vat.as_ref(), addr)
    }

    fn read_icb_data_raw(
        device: &mut D,
        vds: &VolumeDescriptors,
        vat: Option<&ParsedVat>,
        icb: &ParsedIcb,
    ) -> Result<Vec<u8>> {
        let total_len = icb.information_length as usize;
        match icb.alloc_strategy() {
            alloc_type::INLINE => {
                if icb.alloc_descriptors.len() < total_len {
                    return Err(UdfError::InvalidUdf(
                        "Inline allocation data shorter than information_length".into(),
                    ));
                }
                Ok(icb.alloc_descriptors[..total_len].to_vec())
            }
            alloc_type::SHORT_AD => {
                let mut out = Vec::with_capacity(total_len);
                let mut cur_ads = icb.alloc_descriptors.clone();
                let mut idx = 0usize;
                let mut visited_aeds: HashSet<u32> = HashSet::new();
                while idx + 8 <= cur_ads.len() && out.len() < total_len {
                    let ad = ShortAd::parse(&cur_ads[idx..idx + 8]);
                    idx += 8;
                    let len = ad.length() as usize;
                    if len == 0 {
                        break;
                    }
                    match ad.extent_type() {
                        0 => {
                            let lba = vds.partition_start + ad.position;
                            Self::append_sectors(device, lba, len, &mut out, total_len)?;
                        }
                        1 | 2 => {
                            let to_add = len.min(total_len - out.len());
                            out.resize(out.len() + to_add, 0);
                        }
                        3 => {
                            // Continuation Allocation Extent Descriptor (Tag 258) with cycle/depth guard
                            let aed_lba = vds.partition_start + ad.position;
                            if visited_aeds.len() >= MAX_AED_DEPTH || !visited_aeds.insert(aed_lba) {
                                return Err(UdfError::InvalidUdf(format!(
                                    "AED continuation loop or depth limit exceeded at LBA {aed_lba}"
                                )));
                            }
                            let aed_sec = device.read_sector(aed_lba)?;
                            let aed_len = u32::from_le_bytes(aed_sec[20..24].try_into().unwrap()) as usize;
                            cur_ads = aed_sec[24..(24 + aed_len).min(SECTOR_SIZE)].to_vec();
                            idx = 0;
                        }
                        _ => {}
                    }
                }
                out.resize(total_len, 0);
                Ok(out)
            }
            alloc_type::LONG_AD => {
                let mut out = Vec::with_capacity(total_len);
                let mut cur_ads = icb.alloc_descriptors.clone();
                let mut idx = 0usize;
                let mut visited_aeds: HashSet<u32> = HashSet::new();
                while idx + 16 <= cur_ads.len() && out.len() < total_len {
                    let ad = LongAd::parse(&cur_ads[idx..idx + 16]);
                    idx += 16;
                    let len = ad.length() as usize;
                    if len == 0 {
                        break;
                    }
                    match ad.extent_type() {
                        0 => {
                            let lba = Self::resolve_lba_raw(vds, vat, ad.location)?;
                            Self::append_sectors(device, lba, len, &mut out, total_len)?;
                        }
                        1 | 2 => {
                            let to_add = len.min(total_len - out.len());
                            out.resize(out.len() + to_add, 0);
                        }
                        3 => {
                            let lba = Self::resolve_lba_raw(vds, vat, ad.location)?;
                            if visited_aeds.len() >= MAX_AED_DEPTH || !visited_aeds.insert(lba) {
                                return Err(UdfError::InvalidUdf(format!(
                                    "AED continuation loop or depth limit exceeded at LBA {lba}"
                                )));
                            }
                            let aed_sec = device.read_sector(lba)?;
                            let aed_len = u32::from_le_bytes(aed_sec[20..24].try_into().unwrap()) as usize;
                            cur_ads = aed_sec[24..(24 + aed_len).min(SECTOR_SIZE)].to_vec();
                            idx = 0;
                        }
                        _ => {}
                    }
                }
                out.resize(total_len, 0);
                Ok(out)
            }
            other => Err(UdfError::Unsupported(format!(
                "Unsupported ICB allocation strategy {other}"
            ))),
        }
    }

    fn read_icb_range_raw(
        device: &mut D,
        vds: &VolumeDescriptors,
        vat: Option<&ParsedVat>,
        icb: &ParsedIcb,
        offset: u64,
        len: usize,
    ) -> Result<Vec<u8>> {
        let file_size = icb.information_length;
        if len == 0 || offset >= file_size {
            return Ok(Vec::new());
        }
        let want_len = (len as u64).min(file_size - offset) as usize;
        let want_end = offset.saturating_add(want_len as u64);

        match icb.alloc_strategy() {
            alloc_type::INLINE => {
                if (icb.alloc_descriptors.len() as u64) < want_end {
                    return Err(UdfError::InvalidUdf(
                        "Inline allocation data shorter than information_length".into(),
                    ));
                }
                Ok(icb.alloc_descriptors[offset as usize..want_end as usize].to_vec())
            }
            alloc_type::SHORT_AD => {
                let mut out = Vec::with_capacity(want_len);
                let mut cur_ads = icb.alloc_descriptors.clone();
                let mut idx = 0usize;
                let mut file_pos: u64 = 0;
                let mut visited_aeds: HashSet<u32> = HashSet::new();
                while idx + 8 <= cur_ads.len() && file_pos < want_end {
                    let ad = ShortAd::parse(&cur_ads[idx..idx + 8]);
                    idx += 8;
                    let ext_len = ad.length() as u64;
                    if ext_len == 0 {
                        break;
                    }
                    match ad.extent_type() {
                        0 => {
                            let ext_start = file_pos;
                            let ext_end = file_pos.saturating_add(ext_len);
                            file_pos = ext_end;
                            if ext_end <= offset {
                                continue;
                            }
                            let ov_start = offset.max(ext_start);
                            let ov_end = want_end.min(ext_end);
                            let ov_len = (ov_end - ov_start) as usize;
                            let rel_off = ov_start - ext_start;
                            let lba = vds.partition_start + ad.position;
                            Self::append_sector_slice(device, lba, rel_off, ov_len, &mut out)?;
                        }
                        1 | 2 => {
                            let ext_start = file_pos;
                            let ext_end = file_pos.saturating_add(ext_len);
                            file_pos = ext_end;
                            if ext_end <= offset {
                                continue;
                            }
                            let ov_start = offset.max(ext_start);
                            let ov_end = want_end.min(ext_end);
                            out.resize(out.len() + (ov_end - ov_start) as usize, 0);
                        }
                        3 => {
                            let aed_lba = vds.partition_start + ad.position;
                            if visited_aeds.len() >= MAX_AED_DEPTH || !visited_aeds.insert(aed_lba) {
                                return Err(UdfError::InvalidUdf(format!(
                                    "AED continuation loop or depth limit exceeded at LBA {aed_lba}"
                                )));
                            }
                            let aed_sec = device.read_sector(aed_lba)?;
                            let aed_len =
                                u32::from_le_bytes(aed_sec[20..24].try_into().unwrap()) as usize;
                            cur_ads = aed_sec[24..(24 + aed_len).min(SECTOR_SIZE)].to_vec();
                            idx = 0;
                        }
                        _ => {}
                    }
                }
                if out.len() < want_len {
                    out.resize(want_len, 0);
                }
                Ok(out)
            }
            alloc_type::LONG_AD => {
                let mut out = Vec::with_capacity(want_len);
                let mut cur_ads = icb.alloc_descriptors.clone();
                let mut idx = 0usize;
                let mut file_pos: u64 = 0;
                let mut visited_aeds: HashSet<u32> = HashSet::new();
                while idx + 16 <= cur_ads.len() && file_pos < want_end {
                    let ad = LongAd::parse(&cur_ads[idx..idx + 16]);
                    idx += 16;
                    let ext_len = ad.length() as u64;
                    if ext_len == 0 {
                        break;
                    }
                    match ad.extent_type() {
                        0 => {
                            let ext_start = file_pos;
                            let ext_end = file_pos.saturating_add(ext_len);
                            file_pos = ext_end;
                            if ext_end <= offset {
                                continue;
                            }
                            let ov_start = offset.max(ext_start);
                            let ov_end = want_end.min(ext_end);
                            let ov_len = (ov_end - ov_start) as usize;
                            let rel_off = ov_start - ext_start;
                            let lba = Self::resolve_lba_raw(vds, vat, ad.location)?;
                            Self::append_sector_slice(device, lba, rel_off, ov_len, &mut out)?;
                        }
                        1 | 2 => {
                            let ext_start = file_pos;
                            let ext_end = file_pos.saturating_add(ext_len);
                            file_pos = ext_end;
                            if ext_end <= offset {
                                continue;
                            }
                            let ov_start = offset.max(ext_start);
                            let ov_end = want_end.min(ext_end);
                            out.resize(out.len() + (ov_end - ov_start) as usize, 0);
                        }
                        3 => {
                            let lba = Self::resolve_lba_raw(vds, vat, ad.location)?;
                            if visited_aeds.len() >= MAX_AED_DEPTH || !visited_aeds.insert(lba) {
                                return Err(UdfError::InvalidUdf(format!(
                                    "AED continuation loop or depth limit exceeded at LBA {lba}"
                                )));
                            }
                            let aed_sec = device.read_sector(lba)?;
                            let aed_len =
                                u32::from_le_bytes(aed_sec[20..24].try_into().unwrap()) as usize;
                            cur_ads = aed_sec[24..(24 + aed_len).min(SECTOR_SIZE)].to_vec();
                            idx = 0;
                        }
                        _ => {}
                    }
                }
                if out.len() < want_len {
                    out.resize(want_len, 0);
                }
                Ok(out)
            }
            other => Err(UdfError::Unsupported(format!(
                "Unsupported ICB allocation strategy {other}"
            ))),
        }
    }

    fn append_sector_slice(
        device: &mut D,
        extent_base_lba: u32,
        rel_off: u64,
        want_bytes: usize,
        out: &mut Vec<u8>,
    ) -> Result<()> {
        if want_bytes == 0 {
            return Ok(());
        }
        let first_sec = (rel_off / SECTOR_SIZE as u64) as u32;
        let mut skip_in_chunk = (rel_off % SECTOR_SIZE as u64) as usize;
        let total_span = skip_in_chunk + want_bytes;
        let mut remaining_sectors = total_span.div_ceil(SECTOR_SIZE);
        let mut remaining_bytes = want_bytes;
        let mut cur_lba = extent_base_lba.saturating_add(first_sec);

        let mut buf = vec![0u8; MAX_TRANSFER_SECTORS * SECTOR_SIZE];
        while remaining_sectors > 0 && remaining_bytes > 0 {
            let chunk = remaining_sectors.min(MAX_TRANSFER_SECTORS);
            let byte_len = chunk * SECTOR_SIZE;
            device.read_sectors(cur_lba, chunk as u16, &mut buf[..byte_len])?;
            let avail = byte_len - skip_in_chunk;
            let take = remaining_bytes.min(avail);
            out.extend_from_slice(&buf[skip_in_chunk..skip_in_chunk + take]);
            skip_in_chunk = 0;
            cur_lba += chunk as u32;
            remaining_sectors -= chunk;
            remaining_bytes -= take;
        }
        Ok(())
    }

    fn append_sectors(
        device: &mut D,
        start_lba: u32,
        extent_bytes: usize,
        out: &mut Vec<u8>,
        total_len: usize,
    ) -> Result<()> {
        let want = extent_bytes.min(total_len - out.len());
        let num_sectors = want.div_ceil(SECTOR_SIZE);
        let mut cur_lba = start_lba;
        let mut remaining_sectors = num_sectors;
        let mut remaining_bytes = want;
        while remaining_sectors > 0 {
            let chunk = remaining_sectors.min(32);
            let mut buf = vec![0u8; chunk * SECTOR_SIZE];
            device.read_sectors(cur_lba, chunk as u16, &mut buf)?;
            let take = remaining_bytes.min(buf.len());
            out.extend_from_slice(&buf[..take]);
            cur_lba += chunk as u32;
            remaining_sectors -= chunk;
            remaining_bytes -= take;
        }
        Ok(())
    }

    fn read_icb(&mut self, addr: LbAddr) -> Result<ParsedIcb> {
        let lba = self.resolve_lba(addr)?;
        let sec = self.device.read_sector(lba)?;
        ParsedIcb::parse(&sec)
    }

    fn read_icb_data(&mut self, icb: &ParsedIcb) -> Result<Vec<u8>> {
        Self::read_icb_data_raw(&mut self.device, &self.vds, self.vat.as_ref(), icb)
    }

    fn read_dir_fids(&mut self, dir_addr: LbAddr) -> Result<(ParsedIcb, Vec<ParsedFid>)> {
        let icb = self.read_icb(dir_addr)?;
        if icb.file_type != file_type::DIRECTORY {
            return Err(UdfError::NotADirectory(format!(
                "ICB ({}:{}) is not a directory",
                dir_addr.partition_ref, dir_addr.lbn
            )));
        }
        let stream = self.read_icb_data(&icb)?;
        let fids = ParsedFid::parse_stream(&stream)?;
        Ok((icb, fids))
    }

    /// Normalize a POSIX path like `/foo/bar/` into `["foo", "bar"]`.
    fn split_path(path: &str) -> Result<Vec<String>> {
        let mut parts = Vec::new();
        for seg in path.split('/') {
            if seg.is_empty() || seg == "." {
                continue;
            }
            if seg == ".." {
                return Err(UdfError::InvalidPath(format!(
                    "'..' is not supported in path: {path}"
                )));
            }
            parts.push(seg.to_string());
        }
        Ok(parts)
    }

    /// Resolve a path to its `(LbAddr, ParsedIcb)`.
    fn resolve_path(&mut self, path: &str) -> Result<(LbAddr, ParsedIcb)> {
        let parts = Self::split_path(path)?;
        let mut cur_addr = self.root_icb.location;
        for part in parts {
            let (_, fids) = self.read_dir_fids(cur_addr)?;
            let found = fids
                .into_iter()
                .find(|f| !f.is_deleted() && !f.is_parent() && f.name == part)
                .ok_or_else(|| UdfError::NotFound(path.to_string()))?;
            cur_addr = found.icb.location;
        }
        let icb = self.read_icb(cur_addr)?;
        Ok((cur_addr, icb))
    }

    /// Return volume summary & disc space stats.
    pub fn info(&mut self) -> Result<VolumeInfo> {
        let disc = self.device.read_disc_info()?;
        let track = self.device.active_track_info()?;
        let (label, rev, vat_entries, num_files, num_dirs) = match &self.vat {
            Some(v) => (
                if v.volume_label.is_empty() {
                    self.vds.volume_label.clone()
                } else {
                    v.volume_label.clone()
                },
                v.max_write_rev,
                v.entries.len(),
                v.num_files,
                v.num_dirs,
            ),
            None => (self.vds.volume_label.clone(), UDF_REV_201, 0, 0, 1),
        };
        let closed = disc.disc_status == DiscStatus::Complete || !track.nwa_valid || track.damage;
        let session_open = !closed && !track.blank;
        Ok(VolumeInfo {
            label,
            is_vat: self.vat.is_some(),
            udf_revision: rev,
            partition_start: self.vds.partition_start,
            partition_length: self.vds.partition_length,
            vat_icb_lba: self.vat_icb_phys_lbn.map(|p| self.vds.partition_start + p),
            vat_entries,
            num_files,
            num_dirs,
            next_writable_address: track.next_writable_address,
            free_blocks: track.free_blocks,
            closed,
            num_sessions: disc.num_sessions.max(1),
            active_track: track.track_number.max(1),
            session_open,
            recovered_from_interrupted_burn: self.recovered_from_interrupted_burn,
        })
    }

    /// List entries inside a directory. Set `include_deleted = true` to inspect deleted markers!
    pub fn list_dir(&mut self, path: &str, include_deleted: bool) -> Result<Vec<DirEntry>> {
        let (addr, icb) = self.resolve_path(path)?;
        if icb.file_type != file_type::DIRECTORY {
            return Err(UdfError::NotADirectory(path.to_string()));
        }
        let (_, fids) = self.read_dir_fids(addr)?;
        let mut entries = Vec::new();
        for fid in fids {
            if fid.is_parent() {
                continue;
            }
            if fid.is_deleted() && !include_deleted {
                continue;
            }
            if fid.is_deleted() {
                let is_dir = fid.is_directory();
                entries.push(DirEntry {
                    name: fid.name,
                    is_dir,
                    size: 0,
                    virtual_lbn: fid.icb.location.lbn,
                    unique_id: 0,
                    modify_time: UdfTimestamp::from_unix_secs(0, 0),
                    deleted: true,
                });
            } else {
                let child_icb = self.read_icb(fid.icb.location)?;
                entries.push(DirEntry {
                    name: fid.name,
                    is_dir: child_icb.file_type == file_type::DIRECTORY,
                    size: child_icb.information_length,
                    virtual_lbn: fid.icb.location.lbn,
                    unique_id: child_icb.unique_id,
                    modify_time: child_icb.modify_time,
                    deleted: false,
                });
            }
        }
        Ok(entries)
    }

    /// Read the complete contents of a file.
    pub fn read_file(&mut self, path: &str) -> Result<Vec<u8>> {
        let (_, icb) = self.resolve_path(path)?;
        if icb.file_type == file_type::DIRECTORY {
            return Err(UdfError::IsADirectory(path.to_string()));
        }
        self.read_icb_data(&icb)
    }

    /// Convenience single-op helpers that commit immediately as one VAT transaction.
    pub fn mkdir(&mut self, path: &str) -> Result<()> {
        self.commit_batch(&[StagedOp::Mkdir {
            path: path.to_string(),
        }])
    }

    pub fn write_file(&mut self, path: &str, data: Vec<u8>) -> Result<()> {
        self.commit_batch(&[StagedOp::WriteFile {
            path: path.to_string(),
            data,
        }])
    }

    pub fn delete(&mut self, path: &str) -> Result<()> {
        self.commit_batch(&[StagedOp::Delete {
            path: path.to_string(),
        }])
    }

    pub fn rename(&mut self, from: &str, to: &str) -> Result<()> {
        self.commit_batch(&[StagedOp::Rename {
            from: from.to_string(),
            to: to.to_string(),
        }])
    }

    /// Commit a batch of filesystem mutations (mkdir / write_file / delete-mark) in ONE
    /// single contiguous sequential write + ONE new VAT ICB appended at NWA!
    pub fn commit_batch(&mut self, ops: &[StagedOp]) -> Result<()> {
        if ops.is_empty() {
            return Ok(());
        }
        let virt_part_ref = self.vds.virtual_part_ref.ok_or_else(|| {
            UdfError::ReadOnly("Volume has no Virtual Partition (VAT); cannot append".into())
        })?;
        let phys_part_ref = self.vds.physical_part_ref;
        let orig_vat = self
            .vat
            .as_ref()
            .ok_or_else(|| UdfError::ReadOnly("Volume has no loaded VAT".into()))?
            .clone();
        if !orig_vat.is_udf201 {
            return Err(UdfError::ReadOnly(
                "Legacy UDF 1.50 VAT volume is read-only to avoid incompatible revision upgrade"
                    .into(),
            ));
        }

        let cfg = self.device.get_configuration()?;
        let track = self.device.active_track_info()?;
        if !track.nwa_valid {
            return Err(UdfError::ReadOnly("Track NWA is not valid (disc finalized)".into()));
        }
        if track.next_writable_address < self.vds.partition_start {
            return Err(UdfError::InvalidUdf(format!(
                "NWA {} is before partition start {}",
                track.next_writable_address, self.vds.partition_start
            )));
        }

        let nwa_abs = track.next_writable_address;
        let mut cur_phys_lbn = nwa_abs - self.vds.partition_start;
        let mut out_sectors: Vec<[u8; SECTOR_SIZE]> = Vec::new();
        let ts = UdfTimestamp::now_utc();
        let tag_serial = self.vds.tag_serial;
        let mut next_uid = self.next_unique_id;

        let mut new_vat = orig_vat.clone();
        new_vat.is_udf201 = true;
        new_vat.min_read_rev = UDF_REV_201;
        new_vat.min_write_rev = UDF_REV_201;
        new_vat.max_write_rev = UDF_REV_201;
        new_vat.prev_vat_lbn = self.vat_icb_phys_lbn.unwrap_or(NO_PREV_VAT);

        // Mutable cache of directories modified during this batch: virtual_lbn -> (link_count, unique_id, fids)
        let mut dirty_dirs: BTreeMap<u32, (u16, u64, Vec<ParsedFid>)> = BTreeMap::new();

        // Helper closure-style loading of a directory into `dirty_dirs`.
        let load_dir = |vol: &mut Self,
                        dirty: &mut BTreeMap<u32, (u16, u64, Vec<ParsedFid>)>,
                        dir_v_lbn: u32|
         -> Result<()> {
            if !dirty.contains_key(&dir_v_lbn) {
                let addr = LbAddr {
                    lbn: dir_v_lbn,
                    partition_ref: virt_part_ref,
                };
                let (icb, fids) = vol.read_dir_fids(addr)?;
                dirty.insert(dir_v_lbn, (icb.file_link_count, icb.unique_id, fids));
            }
            Ok(())
        };

        // Helper to resolve parent directory virtual LBN (reading from `dirty_dirs` first, then disc).
        let resolve_dir_v_lbn = |vol: &mut Self,
                                 dirty: &mut BTreeMap<u32, (u16, u64, Vec<ParsedFid>)>,
                                 components: &[String]|
         -> Result<u32> {
            let mut cur_v = vol.root_icb.location.lbn;
            for comp in components {
                load_dir(vol, dirty, cur_v)?;
                let (_, _, fids) = dirty.get(&cur_v).unwrap();
                let child = fids
                    .iter()
                    .find(|f| !f.is_deleted() && !f.is_parent() && f.name == *comp)
                    .ok_or_else(|| UdfError::NotFound(comp.clone()))?;
                if !child.is_directory() {
                    return Err(UdfError::NotADirectory(comp.clone()));
                }
                cur_v = child.icb.location.lbn;
            }
            load_dir(vol, dirty, cur_v)?;
            Ok(cur_v)
        };

        for op in ops {
            match op {
                StagedOp::Mkdir { path } => {
                    let parts = Self::split_path(path)?;
                    let (name, parent_parts) = parts
                        .split_last()
                        .ok_or_else(|| UdfError::AlreadyExists("/".into()))?;
                    let parent_v = resolve_dir_v_lbn(self, &mut dirty_dirs, parent_parts)?;

                    {
                        let (_, _, pfids) = dirty_dirs.get(&parent_v).unwrap();
                        if pfids
                            .iter()
                            .any(|f| !f.is_deleted() && !f.is_parent() && f.name == *name)
                        {
                            return Err(UdfError::AlreadyExists(path.clone()));
                        }
                    }

                    // Allocate a new Virtual LBN for the new directory
                    let new_dir_v = new_vat.entries.len() as u32;
                    new_vat.entries.push(0xFFFF_FFFF); // filled when dirty_dirs are flushed
                    let uid = next_uid;
                    next_uid += 1;

                    let parent_uid = dirty_dirs.get(&parent_v).unwrap().1;
                    let parent_icb_ad = make_virtual_icb_ad(parent_v, virt_part_ref, parent_uid);
                    let child_icb_ad = make_virtual_icb_ad(new_dir_v, virt_part_ref, uid);
                    let child_fid = ParsedFid::try_new_entry(name, true, child_icb_ad)?;

                    // Create new directory in dirty_dirs with its parent FID
                    dirty_dirs.insert(new_dir_v, (1, uid, vec![ParsedFid::new_parent(parent_icb_ad)]));

                    // Add entry to parent directory & increment parent link count (subdirectory '..' link)
                    let (plink, _, pfids) = dirty_dirs.get_mut(&parent_v).unwrap();
                    *plink = plink.saturating_add(1);
                    pfids.push(child_fid);
                    new_vat.num_dirs = new_vat.num_dirs.saturating_add(1);
                }

                StagedOp::WriteFile { path, data } => {
                    let parts = Self::split_path(path)?;
                    let (name, parent_parts) = parts
                        .split_last()
                        .ok_or_else(|| UdfError::IsADirectory("/".into()))?;
                    let parent_v = resolve_dir_v_lbn(self, &mut dirty_dirs, parent_parts)?;

                    // Check if target already exists (overwrite vs create new)
                    let existing_v = {
                        let (_, _, pfids) = dirty_dirs.get(&parent_v).unwrap();
                        if let Some(f) = pfids
                            .iter()
                            .find(|f| !f.is_deleted() && !f.is_parent() && f.name == *name)
                        {
                            if f.is_directory() {
                                return Err(UdfError::IsADirectory(path.clone()));
                            }
                            Some(f.icb.location.lbn)
                        } else {
                            None
                        }
                    };

                    let (file_v, file_uid, is_new_file) = match existing_v {
                        Some(v) => {
                            let old_uid = self
                                .read_icb(LbAddr {
                                    lbn: v,
                                    partition_ref: virt_part_ref,
                                })
                                .map(|i| i.unique_id)
                                .unwrap_or_else(|_| {
                                    let u = next_uid;
                                    next_uid += 1;
                                    u
                                });
                            (v, old_uid, false)
                        }
                        None => {
                            let v = new_vat.entries.len() as u32;
                            new_vat.entries.push(0xFFFF_FFFF);
                            let u = next_uid;
                            next_uid += 1;
                            (v, u, true)
                        }
                    };
                    let new_file_fid = if is_new_file {
                        let icb_ad = make_virtual_icb_ad(file_v, virt_part_ref, file_uid);
                        Some(ParsedFid::try_new_entry(name, false, icb_ad)?)
                    } else {
                        None
                    };

                    // Emit file payload + EFE
                    let (efe_sec, efe_phys_lbn) = if data.len() <= MAX_INLINE_EFE_BYTES {
                        let phys = cur_phys_lbn;
                        cur_phys_lbn += 1;
                        let sec = build_efe_sector(
                            tag_serial,
                            file_v, // Virtual LBN as TagLocation!
                            file_type::REGULAR_FILE,
                            alloc_type::INLINE,
                            FILE_PERMISSIONS,
                            1,
                            data.len() as u64,
                            0,
                            ts,
                            file_uid,
                            data,
                        );
                        (sec, phys)
                    } else {
                        // Append data sectors in Physical Partition 0 and reference with Long ADs!
                        let data_start_lbn = cur_phys_lbn;
                        let data_sectors = data.len().div_ceil(SECTOR_SIZE);
                        for i in 0..data_sectors {
                            let mut sec = [0u8; SECTOR_SIZE];
                            let s = i * SECTOR_SIZE;
                            let e = (s + SECTOR_SIZE).min(data.len());
                            sec[..e - s].copy_from_slice(&data[s..e]);
                            out_sectors.push(sec);
                            cur_phys_lbn += 1;
                        }

                        // Build Long ADs (split into chunks <= MAX_SINGLE_EXTENT_BYTES if > ~1 GiB)
                        let mut ad_bytes = Vec::new();
                        let mut rem = data.len();
                        let mut ext_lbn = data_start_lbn;
                        while rem > 0 {
                            let chunk = rem.min(MAX_SINGLE_EXTENT_BYTES);
                            let ad = LongAd::new_recorded(chunk as u32, ext_lbn, phys_part_ref);
                            let mut raw = [0u8; 16];
                            ad.write(&mut raw);
                            ad_bytes.extend_from_slice(&raw);
                            ext_lbn += chunk.div_ceil(SECTOR_SIZE) as u32;
                            rem -= chunk;
                        }

                        let phys = cur_phys_lbn;
                        cur_phys_lbn += 1;
                        let sec = build_efe_sector(
                            tag_serial,
                            file_v,
                            file_type::REGULAR_FILE,
                            alloc_type::LONG_AD,
                            FILE_PERMISSIONS,
                            1,
                            data.len() as u64,
                            data_sectors as u64,
                            ts,
                            file_uid,
                            &ad_bytes,
                        );
                        (sec, phys)
                    };

                    out_sectors.push(efe_sec);
                    new_vat.entries[file_v as usize] = efe_phys_lbn;

                    if let Some(fid) = new_file_fid {
                        let (_, _, pfids) = dirty_dirs.get_mut(&parent_v).unwrap();
                        pfids.push(fid);
                        new_vat.num_files = new_vat.num_files.saturating_add(1);
                    }
                }

                StagedOp::Delete { path } => {
                    let parts = Self::split_path(path)?;
                    let (name, parent_parts) = parts
                        .split_last()
                        .ok_or_else(|| UdfError::InvalidPath("Cannot delete root directory".into()))?;
                    let parent_v = resolve_dir_v_lbn(self, &mut dirty_dirs, parent_parts)?;

                    let target_idx = {
                        let (_, _, pfids) = dirty_dirs.get(&parent_v).unwrap();
                        pfids
                            .iter()
                            .position(|f| !f.is_deleted() && !f.is_parent() && f.name == *name)
                            .ok_or_else(|| UdfError::NotFound(path.clone()))?
                    };

                    let (is_dir, child_v) = {
                        let (_, _, pfids) = dirty_dirs.get(&parent_v).unwrap();
                        let f = &pfids[target_idx];
                        (f.is_directory(), f.icb.location.lbn)
                    };

                    if is_dir {
                        // Ensure directory has no active (non-deleted, non-parent) children
                        load_dir(self, &mut dirty_dirs, child_v)?;
                        let has_children = dirty_dirs
                            .get(&child_v)
                            .unwrap()
                            .2
                            .iter()
                            .any(|f| !f.is_deleted() && !f.is_parent());
                        if has_children {
                            return Err(UdfError::DirectoryNotEmpty(path.clone()));
                        }
                    }

                    // Mark FID as DELETED (File Characteristics bit 2 = 0x04, per ECMA-167 4/14.4.3 & UDF 2.01)!
                    // On WORM media, old file sectors stay physically intact while the updated directory
                    // hides the entry with an explicit delete marker (and zeroed ICB per OSTA UDF 2.01 §2.3.4.3).
                    let (plink, _, pfids) = dirty_dirs.get_mut(&parent_v).unwrap();
                    pfids[target_idx].file_characteristics |= fid_char::DELETED;
                    pfids[target_idx].icb = LongAd::default();

                    if is_dir {
                        *plink = plink.saturating_sub(1);
                        new_vat.num_dirs = new_vat.num_dirs.saturating_sub(1);
                    } else {
                        new_vat.num_files = new_vat.num_files.saturating_sub(1);
                    }
                    // Optionally free VAT slot (mark unused 0xFFFFFFFF) — Windows & macOS accept keeping or marking unused;
                    // marking deleted child VAT entry 0xFFFFFFFF signals it is unreferenced.
                    if (child_v as usize) < new_vat.entries.len() {
                        new_vat.entries[child_v as usize] = 0xFFFF_FFFF;
                    }
                }

                StagedOp::Rename { from, to } => {
                    let src_parts = Self::split_path(from)?;
                    let dst_parts = Self::split_path(to)?;
                    let (src_name, src_parent_parts) = src_parts
                        .split_last()
                        .ok_or_else(|| UdfError::InvalidPath("Cannot rename root".into()))?;
                    let (dst_name, dst_parent_parts) = dst_parts
                        .split_last()
                        .ok_or_else(|| UdfError::InvalidPath("Cannot rename onto root".into()))?;

                    if src_parts == dst_parts {
                        continue;
                    }

                    let src_parent_v = resolve_dir_v_lbn(self, &mut dirty_dirs, src_parent_parts)?;
                    let dst_parent_v = resolve_dir_v_lbn(self, &mut dirty_dirs, dst_parent_parts)?;

                    let src_idx = {
                        let (_, _, pfids) = dirty_dirs.get(&src_parent_v).unwrap();
                        pfids
                            .iter()
                            .position(|f| !f.is_deleted() && !f.is_parent() && f.name == *src_name)
                            .ok_or_else(|| UdfError::NotFound(from.clone()))?
                    };
                    let (is_dir, child_icb) = {
                        let (_, _, pfids) = dirty_dirs.get(&src_parent_v).unwrap();
                        (pfids[src_idx].is_directory(), pfids[src_idx].icb)
                    };

                    // Validate destination name before mutating source/dest FIDs
                    let dst_fid = ParsedFid::try_new_entry(dst_name, is_dir, child_icb)?;

                    // Handle existing target at destination (POSIX overwrite-on-rename for files)
                    let existing_dst = {
                        let (_, _, dfids) = dirty_dirs.get(&dst_parent_v).unwrap();
                        dfids
                            .iter()
                            .position(|f| !f.is_deleted() && !f.is_parent() && f.name == *dst_name)
                    };
                    if let Some(didx) = existing_dst {
                        let (dst_is_dir, dst_v) = {
                            let (_, _, dfids) = dirty_dirs.get(&dst_parent_v).unwrap();
                            (dfids[didx].is_directory(), dfids[didx].icb.location.lbn)
                        };
                        if dst_is_dir {
                            return Err(UdfError::IsADirectory(to.clone()));
                        }
                        if is_dir {
                            return Err(UdfError::AlreadyExists(to.clone()));
                        }
                        let (_, _, dfids) = dirty_dirs.get_mut(&dst_parent_v).unwrap();
                        dfids[didx].file_characteristics |= fid_char::DELETED;
                        dfids[didx].icb = LongAd::default();
                        new_vat.num_files = new_vat.num_files.saturating_sub(1);
                        if (dst_v as usize) < new_vat.entries.len() {
                            new_vat.entries[dst_v as usize] = 0xFFFF_FFFF;
                        }
                    }

                    // Mark source FID deleted (zeroed ICB)
                    {
                        let (slink, _, sfids) = dirty_dirs.get_mut(&src_parent_v).unwrap();
                        sfids[src_idx].file_characteristics |= fid_char::DELETED;
                        sfids[src_idx].icb = LongAd::default();
                        if is_dir && src_parent_v != dst_parent_v {
                            *slink = slink.saturating_sub(1);
                        }
                    }

                    // Add new FID at destination parent
                    let dst_parent_uid = {
                        let (dlink, duid, dfids) = dirty_dirs.get_mut(&dst_parent_v).unwrap();
                        dfids.push(dst_fid);
                        if is_dir && src_parent_v != dst_parent_v {
                            *dlink = dlink.saturating_add(1);
                        }
                        *duid
                    };

                    // If moving a directory across parents, update its parent ('..') FID
                    if is_dir && src_parent_v != dst_parent_v {
                        let child_dir_v = child_icb.location.lbn;
                        load_dir(self, &mut dirty_dirs, child_dir_v)?;
                        let new_parent_ad =
                            make_virtual_icb_ad(dst_parent_v, virt_part_ref, dst_parent_uid);
                        let (_, _, cfids) = dirty_dirs.get_mut(&child_dir_v).unwrap();
                        if let Some(pf) = cfids.iter_mut().find(|f| f.is_parent()) {
                            pf.icb = new_parent_ad;
                        }
                    }
                }
            }
        }

        // Flush every dirty directory (write external FID sectors if > MAX_INLINE_EFE_BYTES, then write EFE)
        for (dir_v, (link_count, uid, fids)) in &dirty_dirs {
            let dir_v = *dir_v;
            // Skip writing deleted directories whose VAT entry was cleared
            if new_vat.entries[dir_v as usize] == 0xFFFF_FFFF
                && fids.iter().all(|f| f.is_parent() || f.is_deleted())
                && dir_v != self.root_icb.location.lbn
                && !dirty_dirs.values().any(|(_, _, pf)| {
                    pf.iter()
                        .any(|e| !e.is_deleted() && !e.is_parent() && e.icb.location.lbn == dir_v)
                })
            {
                continue;
            }

            let total_fid_bytes: usize = fids.iter().map(|f| f.encoded_len()).sum();
            let (efe_sec, efe_phys_lbn) = if total_fid_bytes <= MAX_INLINE_EFE_BYTES {
                let fid_stream = encode_fid_stream(fids, tag_serial, Some(dir_v), 0)?;
                let phys = cur_phys_lbn;
                cur_phys_lbn += 1;
                let sec = build_efe_sector(
                    tag_serial,
                    dir_v,
                    file_type::DIRECTORY,
                    alloc_type::INLINE,
                    DIR_PERMISSIONS,
                    *link_count,
                    fid_stream.len() as u64,
                    0,
                    ts,
                    *uid,
                    &fid_stream,
                );
                (sec, phys)
            } else {
                let fid_start_phys = cur_phys_lbn;
                let fid_stream = encode_fid_stream(fids, tag_serial, None, fid_start_phys)?;
                let fid_sectors = fid_stream.len().div_ceil(SECTOR_SIZE);
                for i in 0..fid_sectors {
                    let mut sec = [0u8; SECTOR_SIZE];
                    let s = i * SECTOR_SIZE;
                    let e = (s + SECTOR_SIZE).min(fid_stream.len());
                    sec[..e - s].copy_from_slice(&fid_stream[s..e]);
                    out_sectors.push(sec);
                    cur_phys_lbn += 1;
                }
                let ad = LongAd::new_recorded(fid_stream.len() as u32, fid_start_phys, phys_part_ref);
                let mut ad_bytes = [0u8; 16];
                ad.write(&mut ad_bytes);

                let phys = cur_phys_lbn;
                cur_phys_lbn += 1;
                let sec = build_efe_sector(
                    tag_serial,
                    dir_v,
                    file_type::DIRECTORY,
                    alloc_type::LONG_AD,
                    DIR_PERMISSIONS,
                    *link_count,
                    fid_stream.len() as u64,
                    fid_sectors as u64,
                    ts,
                    *uid,
                    &ad_bytes,
                );
                (sec, phys)
            };

            out_sectors.push(efe_sec);
            new_vat.entries[dir_v as usize] = efe_phys_lbn;
        }

        // On DVD media (16-sector ECC blocks), pad with zero sectors BEFORE the VAT so the
        // transaction ends on an exact 16-sector ECC block boundary AND the VAT ICB lands on the
        // very last recorded sector (ensuring instant recognition by Windows udfs.sys & macOS mount_udf).
        if cfg.current_profile.is_dvd() {
            let vat_sec_count = vat_sector_count(&new_vat);
            let end_lba = nwa_abs as usize + out_sectors.len() + vat_sec_count;
            let rem = end_lba % 16;
            if rem != 0 {
                let pad = 16 - rem;
                out_sectors.resize(out_sectors.len() + pad, [0u8; SECTOR_SIZE]);
                cur_phys_lbn += pad as u32;
            }
        }

        // Finally emit the new VAT (data sectors if multi-sector + final VAT ICB sector at the tail!)
        let (vat_secs, new_vat_icb_phys_lbn) =
            build_vat_sectors(&new_vat, cur_phys_lbn, tag_serial, ts);
        out_sectors.extend(vat_secs);

        // Pre-flight WORM space check BEFORE sending any mode-select or write command to the drive!
        if out_sectors.len() > track.free_blocks as usize {
            return Err(UdfError::NoSpace {
                needed_sectors: out_sectors.len() as u32,
                free_sectors: track.free_blocks,
            });
        }

        // Ensure drive is configured for Incremental / Variable Packet writing.
        self.device.set_write_params_incremental(cfg.current_profile)?;

        // Write the entire transaction sequentially at NWA and synchronize cache!
        let mut flat = Vec::with_capacity(out_sectors.len() * SECTOR_SIZE);
        for s in &out_sectors {
            flat.extend_from_slice(s);
        }
        if let Some(p) = self.device.progress() {
            p.begin("正在顺序刻录数据与 VAT...", flat.len() as u64);
        }
        self.device.write_sectors(nwa_abs, &flat)?;
        if let Some(p) = self.device.progress() {
            p.set_phase("正在刷新光驱缓存...");
        }
        self.device.synchronize_cache()?;
        if let Some(p) = self.device.progress() {
            p.clear();
        }

        self.vat = Some(new_vat);
        self.vat_icb_phys_lbn = Some(new_vat_icb_phys_lbn);
        self.next_unique_id = next_uid;
        Ok(())
    }

    /// Commit a declarative filesystem tree delta (dirty files + rebuilt dirty directory FID streams
    /// + freed virtual LBNs) in ONE sequential write + ONE VAT update!
    ///
    /// Unlike imperative path-diffing (`commit_batch`), this operates directly on node identities
    /// (`v_lbn`, `unique_id`), eliminating path-collision / rename-cycle / delete-recreate ordering bugs
    /// and compacting obsolete deleted FIDs out of rewritten directories.
    pub fn commit_tree(&mut self, plan: &TreeCommitPlan) -> Result<TreeCommitOutcome> {
        if plan.file_writes.is_empty()
            && plan.dir_writes.is_empty()
            && plan.freed_v_lbns.is_empty()
        {
            return Ok(TreeCommitOutcome {
                identities: plan.existing_identities.clone(),
                ops_committed: 0,
                bytes_written: 0,
            });
        }

        let virt_part_ref = self.vds.virtual_part_ref.ok_or_else(|| {
            UdfError::ReadOnly("Volume has no Virtual Partition (VAT); cannot append".into())
        })?;
        let phys_part_ref = self.vds.physical_part_ref;
        let orig_vat = self
            .vat
            .as_ref()
            .ok_or_else(|| UdfError::ReadOnly("Volume has no loaded VAT".into()))?
            .clone();
        if !orig_vat.is_udf201 {
            return Err(UdfError::ReadOnly(
                "Legacy UDF 1.50 VAT volume is read-only to avoid incompatible revision upgrade"
                    .into(),
            ));
        }

        let cfg = self.device.get_configuration()?;
        let track = self.device.active_track_info()?;
        if !track.nwa_valid {
            return Err(UdfError::ReadOnly(
                "Track NWA is not valid (disc finalized)".into(),
            ));
        }
        if track.next_writable_address < self.vds.partition_start {
            return Err(UdfError::InvalidUdf(format!(
                "NWA {} is before partition start {}",
                track.next_writable_address, self.vds.partition_start
            )));
        }

        let nwa_abs = track.next_writable_address;
        let mut cur_phys_lbn = nwa_abs - self.vds.partition_start;
        let mut planned_sectors: usize = 0;
        let now_ts = UdfTimestamp::now_utc();
        let tag_serial = self.vds.tag_serial;
        let mut next_uid = self.next_unique_id;

        enum BurnSegment {
            Sector([u8; SECTOR_SIZE]),
            Sectors(Vec<[u8; SECTOR_SIZE]>),
            MemoryData(Vec<u8>),
            FileData { path: PathBuf, len: u64 },
            ZeroSectors(usize),
        }
        let mut segments: Vec<BurnSegment> = Vec::new();

        let mut new_vat = orig_vat.clone();
        new_vat.is_udf201 = true;
        new_vat.min_read_rev = UDF_REV_201;
        new_vat.min_write_rev = UDF_REV_201;
        new_vat.max_write_rev = UDF_REV_201;
        new_vat.prev_vat_lbn = self.vat_icb_phys_lbn.unwrap_or(NO_PREV_VAT);

        let mut identities = plan.existing_identities.clone();

        // Pre-allocate (v_lbn, unique_id) for every new file and directory so all cross-references
        // in directory FIDs resolve cleanly in a single pass.
        for f in &plan.file_writes {
            let v_lbn = match f.v_lbn {
                Some(v) => v,
                None => {
                    let v = new_vat.entries.len() as u32;
                    new_vat.entries.push(0xFFFF_FFFF);
                    v
                }
            };
            let uid = match f.unique_id {
                Some(u) => {
                    next_uid = next_uid.max(u.saturating_add(1));
                    u
                }
                None => {
                    let u = next_uid;
                    next_uid += 1;
                    u
                }
            };
            identities.insert(f.node_id, (v_lbn, uid));
        }

        for d in &plan.dir_writes {
            let v_lbn = match d.v_lbn {
                Some(v) => v,
                None => {
                    let v = new_vat.entries.len() as u32;
                    new_vat.entries.push(0xFFFF_FFFF);
                    v
                }
            };
            let uid = match d.unique_id {
                Some(u) => {
                    next_uid = next_uid.max(u.saturating_add(1));
                    u
                }
                None => {
                    let u = next_uid;
                    next_uid += 1;
                    u
                }
            };
            identities.insert(d.node_id, (v_lbn, uid));
        }

        // Phase 1: Layout planning (zero large file payloads loaded into RAM!)
        let mut bytes_written: u64 = 0;
        for f in &plan.file_writes {
            let (file_v, file_uid) = identities[&f.node_id];
            let file_ts = if f.mtime_sec > 0 {
                UdfTimestamp::from_unix_secs(f.mtime_sec, 0)
            } else {
                now_ts
            };
            let file_len = f.source.len();
            bytes_written = bytes_written.saturating_add(file_len);

            let (efe_sec, efe_phys_lbn) = if file_len <= MAX_INLINE_EFE_BYTES as u64 {
                let inline_bytes: Vec<u8> = match &f.source {
                    TreeFileSource::Memory(b) => b.clone(),
                    TreeFileSource::FilePath { path, len } => {
                        let mut buf = vec![0u8; *len as usize];
                        if *len > 0 {
                            let mut fh = File::open(path).map_err(macudf_mmc::MmcError::Io)?;
                            fh.read_exact(&mut buf).map_err(macudf_mmc::MmcError::Io)?;
                        }
                        buf
                    }
                };
                let phys = cur_phys_lbn;
                cur_phys_lbn += 1;
                planned_sectors += 1;
                let sec = build_efe_sector(
                    tag_serial,
                    file_v,
                    file_type::REGULAR_FILE,
                    alloc_type::INLINE,
                    FILE_PERMISSIONS,
                    1,
                    file_len,
                    0,
                    file_ts,
                    file_uid,
                    &inline_bytes,
                );
                (sec, phys)
            } else {
                let data_start_lbn = cur_phys_lbn;
                let data_sectors = file_len.div_ceil(SECTOR_SIZE as u64) as usize;
                match &f.source {
                    TreeFileSource::Memory(b) => segments.push(BurnSegment::MemoryData(b.clone())),
                    TreeFileSource::FilePath { path, len } => segments.push(BurnSegment::FileData {
                        path: path.clone(),
                        len: *len,
                    }),
                }
                cur_phys_lbn += data_sectors as u32;
                planned_sectors += data_sectors;

                let mut ad_bytes = Vec::new();
                let mut rem = file_len;
                let mut ext_lbn = data_start_lbn;
                while rem > 0 {
                    let chunk = rem.min(MAX_SINGLE_EXTENT_BYTES as u64);
                    let ad = LongAd::new_recorded(chunk as u32, ext_lbn, phys_part_ref);
                    let mut raw = [0u8; 16];
                    ad.write(&mut raw);
                    ad_bytes.extend_from_slice(&raw);
                    ext_lbn += chunk.div_ceil(SECTOR_SIZE as u64) as u32;
                    rem -= chunk;
                }

                let phys = cur_phys_lbn;
                cur_phys_lbn += 1;
                planned_sectors += 1;
                let sec = build_efe_sector(
                    tag_serial,
                    file_v,
                    file_type::REGULAR_FILE,
                    alloc_type::LONG_AD,
                    FILE_PERMISSIONS,
                    1,
                    file_len,
                    data_sectors as u64,
                    file_ts,
                    file_uid,
                    &ad_bytes,
                );
                (sec, phys)
            };

            segments.push(BurnSegment::Sector(efe_sec));
            if (file_v as usize) >= new_vat.entries.len() {
                return Err(UdfError::InvalidUdf(format!(
                    "File virtual LBN {file_v} out of VAT bounds"
                )));
            }
            new_vat.entries[file_v as usize] = efe_phys_lbn;
        }

        // 2. Plan dirty directories directly from their final live child sets (compacting deleted FIDs)
        for d in &plan.dir_writes {
            let (dir_v, dir_uid) = identities[&d.node_id];
            let (parent_v, parent_uid) = *identities.get(&d.parent_node_id).ok_or_else(|| {
                UdfError::InvalidUdf(format!(
                    "Missing parent identity for dir node {}",
                    d.node_id
                ))
            })?;
            let dir_ts = if d.mtime_sec > 0 {
                UdfTimestamp::from_unix_secs(d.mtime_sec, 0)
            } else {
                now_ts
            };

            let parent_icb_ad = make_virtual_icb_ad(parent_v, virt_part_ref, parent_uid);
            let mut fids = Vec::with_capacity(1 + d.children.len());
            fids.push(ParsedFid::new_parent(parent_icb_ad));

            let mut subdir_count: u16 = 0;
            for child in &d.children {
                if child.is_dir {
                    subdir_count = subdir_count.saturating_add(1);
                }
                let &(child_v, child_uid) = identities.get(&child.node_id).ok_or_else(|| {
                    UdfError::InvalidUdf(format!(
                        "Missing child identity for '{}' (node {})",
                        child.name, child.node_id
                    ))
                })?;
                let child_icb_ad = make_virtual_icb_ad(child_v, virt_part_ref, child_uid);
                fids.push(ParsedFid::try_new_entry(
                    &child.name,
                    child.is_dir,
                    child_icb_ad,
                )?);
            }

            let link_count = 1u16.saturating_add(subdir_count);
            let total_fid_bytes: usize = fids.iter().map(|f| f.encoded_len()).sum();
            let (efe_sec, efe_phys_lbn) = if total_fid_bytes <= MAX_INLINE_EFE_BYTES {
                let fid_stream = encode_fid_stream(&fids, tag_serial, Some(dir_v), 0)?;
                let phys = cur_phys_lbn;
                cur_phys_lbn += 1;
                planned_sectors += 1;
                let sec = build_efe_sector(
                    tag_serial,
                    dir_v,
                    file_type::DIRECTORY,
                    alloc_type::INLINE,
                    DIR_PERMISSIONS,
                    link_count,
                    fid_stream.len() as u64,
                    0,
                    dir_ts,
                    dir_uid,
                    &fid_stream,
                );
                (sec, phys)
            } else {
                let fid_start_phys = cur_phys_lbn;
                let fid_stream = encode_fid_stream(&fids, tag_serial, None, fid_start_phys)?;
                let fid_sectors = fid_stream.len().div_ceil(SECTOR_SIZE);
                let mut dir_secs = Vec::with_capacity(fid_sectors);
                for i in 0..fid_sectors {
                    let mut sec = [0u8; SECTOR_SIZE];
                    let s = i * SECTOR_SIZE;
                    let e = (s + SECTOR_SIZE).min(fid_stream.len());
                    sec[..e - s].copy_from_slice(&fid_stream[s..e]);
                    dir_secs.push(sec);
                }
                segments.push(BurnSegment::Sectors(dir_secs));
                cur_phys_lbn += fid_sectors as u32;
                planned_sectors += fid_sectors;

                let ad = LongAd::new_recorded(
                    fid_stream.len() as u32,
                    fid_start_phys,
                    phys_part_ref,
                );
                let mut ad_bytes = [0u8; 16];
                ad.write(&mut ad_bytes);

                let phys = cur_phys_lbn;
                cur_phys_lbn += 1;
                planned_sectors += 1;
                let sec = build_efe_sector(
                    tag_serial,
                    dir_v,
                    file_type::DIRECTORY,
                    alloc_type::LONG_AD,
                    DIR_PERMISSIONS,
                    link_count,
                    fid_stream.len() as u64,
                    fid_sectors as u64,
                    dir_ts,
                    dir_uid,
                    &ad_bytes,
                );
                (sec, phys)
            };

            segments.push(BurnSegment::Sector(efe_sec));
            if (dir_v as usize) >= new_vat.entries.len() {
                return Err(UdfError::InvalidUdf(format!(
                    "Dir virtual LBN {dir_v} out of VAT bounds"
                )));
            }
            new_vat.entries[dir_v as usize] = efe_phys_lbn;
        }

        // 3. Free unreachable previously-committed VAT entries (never touching FSD, root, or live entries)
        let mut protected_v_lbns: HashSet<u32> = identities.values().map(|&(v, _)| v).collect();
        protected_v_lbns.insert(self.root_icb.location.lbn);
        if Some(self.vds.fsd_location.location.partition_ref) == self.vds.virtual_part_ref {
            protected_v_lbns.insert(self.vds.fsd_location.location.lbn);
        }
        let mut freed_count = 0usize;
        for &dead_v in &plan.freed_v_lbns {
            if !protected_v_lbns.contains(&dead_v) && (dead_v as usize) < new_vat.entries.len() {
                new_vat.entries[dead_v as usize] = 0xFFFF_FFFF;
                freed_count += 1;
            }
        }

        new_vat.num_files = plan.total_live_files;
        new_vat.num_dirs = plan.total_live_dirs.max(1);

        // 4. DVD 16-sector ECC pre-VAT alignment
        if cfg.current_profile.is_dvd() {
            let vat_sec_count = vat_sector_count(&new_vat);
            let end_lba = nwa_abs as usize + planned_sectors + vat_sec_count;
            let rem = end_lba % 16;
            if rem != 0 {
                let pad = 16 - rem;
                segments.push(BurnSegment::ZeroSectors(pad));
                cur_phys_lbn += pad as u32;
                planned_sectors += pad;
            }
        }

        // 5. Plan VAT at tail
        let (vat_secs, new_vat_icb_phys_lbn) =
            build_vat_sectors(&new_vat, cur_phys_lbn, tag_serial, now_ts);
        planned_sectors += vat_secs.len();
        segments.push(BurnSegment::Sectors(vat_secs));

        // 6. Hard pre-flight WORM space check BEFORE touching the drive!
        if planned_sectors > track.free_blocks as usize {
            return Err(UdfError::NoSpace {
                needed_sectors: planned_sectors as u32,
                free_sectors: track.free_blocks,
            });
        }

        // Phase 2: Streaming sequential burn in 64 KiB chunks (constant O(1) RAM regardless of DVD size!)
        self.device
            .set_write_params_incremental(cfg.current_profile)?;

        let total_burn_bytes = (planned_sectors as u64) * (SECTOR_SIZE as u64);
        if let Some(p) = self.device.progress() {
            p.begin("正在流式顺序刻录数据与 VAT...", total_burn_bytes);
        }

        struct StreamBurner {
            cur_lba: u32,
            buf: Vec<u8>,
        }
        impl StreamBurner {
            const CHUNK_BYTES: usize = MAX_TRANSFER_SECTORS * SECTOR_SIZE;
            fn new(start_lba: u32) -> Self {
                Self {
                    cur_lba: start_lba,
                    buf: Vec::with_capacity(Self::CHUNK_BYTES),
                }
            }
            fn push_bytes<Dev: OpticalDevice>(&mut self, dev: &mut Dev, mut data: &[u8]) -> Result<()> {
                while !data.is_empty() {
                    let space = Self::CHUNK_BYTES - self.buf.len();
                    let take = data.len().min(space);
                    self.buf.extend_from_slice(&data[..take]);
                    data = &data[take..];
                    if self.buf.len() == Self::CHUNK_BYTES {
                        dev.write_sectors(self.cur_lba, &self.buf)?;
                        self.cur_lba += MAX_TRANSFER_SECTORS as u32;
                        self.buf.clear();
                    }
                }
                Ok(())
            }
            fn push_zero_bytes<Dev: OpticalDevice>(&mut self, dev: &mut Dev, mut count: usize) -> Result<()> {
                const ZEROS: [u8; SECTOR_SIZE] = [0u8; SECTOR_SIZE];
                while count > 0 {
                    let take = count.min(SECTOR_SIZE);
                    self.push_bytes(dev, &ZEROS[..take])?;
                    count -= take;
                }
                Ok(())
            }
            fn push_file<Dev: OpticalDevice>(&mut self, dev: &mut Dev, path: &Path, expected_len: u64) -> Result<()> {
                let mut fh = File::open(path).map_err(macudf_mmc::MmcError::Io)?;
                let mut io_buf = vec![0u8; Self::CHUNK_BYTES];
                let mut remaining = expected_len;
                while remaining > 0 {
                    let want = (remaining as usize).min(io_buf.len());
                    let n = fh.read(&mut io_buf[..want]).map_err(macudf_mmc::MmcError::Io)?;
                    if n == 0 {
                        return Err(UdfError::InvalidUdf(format!(
                            "Staged file {} truncated mid-burn (expected {} bytes)",
                            path.display(),
                            expected_len
                        )));
                    }
                    self.push_bytes(dev, &io_buf[..n])?;
                    remaining -= n as u64;
                }
                let rem_in_sec = (expected_len as usize) % SECTOR_SIZE;
                if rem_in_sec != 0 {
                    self.push_zero_bytes(dev, SECTOR_SIZE - rem_in_sec)?;
                }
                Ok(())
            }
            fn flush<Dev: OpticalDevice>(&mut self, dev: &mut Dev) -> Result<()> {
                if !self.buf.is_empty() {
                    debug_assert_eq!(self.buf.len() % SECTOR_SIZE, 0);
                    let secs = (self.buf.len() / SECTOR_SIZE) as u32;
                    dev.write_sectors(self.cur_lba, &self.buf)?;
                    self.cur_lba += secs;
                    self.buf.clear();
                }
                Ok(())
            }
        }

        let mut burner = StreamBurner::new(nwa_abs);
        for seg in segments {
            match seg {
                BurnSegment::Sector(s) => burner.push_bytes(&mut self.device, &s)?,
                BurnSegment::Sectors(list) => {
                    for s in list {
                        burner.push_bytes(&mut self.device, &s)?;
                    }
                }
                BurnSegment::MemoryData(data) => {
                    let rem = data.len() % SECTOR_SIZE;
                    burner.push_bytes(&mut self.device, &data)?;
                    if rem != 0 {
                        burner.push_zero_bytes(&mut self.device, SECTOR_SIZE - rem)?;
                    }
                }
                BurnSegment::FileData { path, len } => {
                    burner.push_file(&mut self.device, &path, len)?;
                }
                BurnSegment::ZeroSectors(n) => {
                    burner.push_zero_bytes(&mut self.device, n * SECTOR_SIZE)?;
                }
            }
        }
        burner.flush(&mut self.device)?;
        debug_assert_eq!(burner.cur_lba, nwa_abs + planned_sectors as u32);

        if let Some(p) = self.device.progress() {
            p.set_phase("正在刷新光驱缓存...");
        }
        self.device.synchronize_cache()?;
        if let Some(p) = self.device.progress() {
            p.clear();
        }

        self.vat = Some(new_vat);
        self.vat_icb_phys_lbn = Some(new_vat_icb_phys_lbn);
        self.next_unique_id = next_uid;
        self.recovered_from_interrupted_burn = false;

        let ops_committed = plan.file_writes.len() + plan.dir_writes.len() + freed_count;
        Ok(TreeCommitOutcome {
            identities,
            ops_committed,
            bytes_written,
        })
    }

    /// Repair a deep-recovered disc (whose tail contained an interrupted burn without a VAT,
    /// but whose hardware track is still appendable and undamaged) by appending a fresh VAT
    /// snapshot at the current NWA, restoring fast-mount and appendability.
    pub fn repair_vat_at_nwa(&mut self) -> Result<VolumeInfo> {
        if !self.recovered_from_interrupted_burn {
            return self.info();
        }
        let orig_vat = self
            .vat
            .as_ref()
            .ok_or_else(|| UdfError::ReadOnly("Volume has no loaded VAT".into()))?
            .clone();
        if !orig_vat.is_udf201 {
            return Err(UdfError::ReadOnly(
                "Legacy UDF 1.50 VAT volume cannot be repaired in-place".into(),
            ));
        }

        let cfg = self.device.get_configuration()?;
        let disc = self.device.read_disc_info()?;
        let track = self.device.active_track_info()?;
        if disc.disc_status == DiscStatus::Complete || !track.nwa_valid || track.damage {
            return Err(UdfError::ReadOnly(
                "Track is finalized or hardware-damaged; cannot append repair VAT".into(),
            ));
        }
        if track.next_writable_address < self.vds.partition_start {
            return Err(UdfError::InvalidUdf(format!(
                "NWA {} is before partition start {}",
                track.next_writable_address, self.vds.partition_start
            )));
        }

        let nwa_abs = track.next_writable_address;
        let mut cur_phys_lbn = nwa_abs - self.vds.partition_start;
        let ts = UdfTimestamp::now_utc();
        let tag_serial = self.vds.tag_serial;

        let mut new_vat = orig_vat;
        new_vat.prev_vat_lbn = self.vat_icb_phys_lbn.unwrap_or(NO_PREV_VAT);

        let mut out_sectors: Vec<[u8; SECTOR_SIZE]> = Vec::new();
        if cfg.current_profile.is_dvd() {
            let vat_sec_count = vat_sector_count(&new_vat);
            let end_lba = nwa_abs as usize + vat_sec_count;
            let rem = end_lba % 16;
            if rem != 0 {
                let pad = 16 - rem;
                out_sectors.resize(pad, [0u8; SECTOR_SIZE]);
                cur_phys_lbn += pad as u32;
            }
        }

        let (vat_secs, new_vat_icb_phys_lbn) =
            build_vat_sectors(&new_vat, cur_phys_lbn, tag_serial, ts);
        out_sectors.extend(vat_secs);

        if out_sectors.len() > track.free_blocks as usize {
            return Err(UdfError::NoSpace {
                needed_sectors: out_sectors.len() as u32,
                free_sectors: track.free_blocks,
            });
        }

        self.device
            .set_write_params_incremental(cfg.current_profile)?;
        let mut flat = Vec::with_capacity(out_sectors.len() * SECTOR_SIZE);
        for s in &out_sectors {
            flat.extend_from_slice(s);
        }
        if let Some(p) = self.device.progress() {
            p.begin("正在 NWA 处补写修复 VAT...", flat.len() as u64);
        }
        self.device.write_sectors(nwa_abs, &flat)?;
        if let Some(p) = self.device.progress() {
            p.set_phase("正在刷新光驱缓存...");
        }
        self.device.synchronize_cache()?;
        if let Some(p) = self.device.progress() {
            p.clear();
        }

        self.vat = Some(new_vat);
        self.vat_icb_phys_lbn = Some(new_vat_icb_phys_lbn);
        self.recovered_from_interrupted_burn = false;
        self.info()
    }

    /// Close the current session (compat eject for legacy players/macOS Finder) or finalize the disc.
    ///
    /// For CD-R multi-session compatibility:
    /// - If the active track is still blank (no new writes since previous close), does nothing.
    /// - If the active CD-R track has fewer than 300 sectors, pads up to 300 sectors, stamps a
    ///   Session AVDP at `track_start + 256` (if reachable), and appends a trailing VAT ICB at
    ///   the very last sector so both macOS `mount_udf` and Windows `udfs.sys` find it instantly!
    pub fn close_session(&mut self, finalize_disc: bool) -> Result<()> {
        let cfg = self.device.get_configuration()?;
        let track = self.device.active_track_info()?;
        if track.blank && !finalize_disc {
            return Ok(());
        }

        if cfg.current_profile.is_cd() && track.nwa_valid && !track.blank {
            if let Some(mut vat) = self.vat.clone() {
                let nwa = track.next_writable_address;
                let min_end_lba = track.track_start_address + 300;
                if nwa < min_end_lba && nwa >= self.vds.partition_start {
                    let ts = UdfTimestamp::now_utc();
                    let tag_serial = self.vds.tag_serial;
                    let vat_sector_count = vat_sector_count(&vat) as u32;

                    let target_total = (min_end_lba - nwa).max(vat_sector_count);
                    if target_total > track.free_blocks {
                        return Err(UdfError::NoSpace {
                            needed_sectors: target_total,
                            free_sectors: track.free_blocks,
                        });
                    }
                    let pad_before_vat = target_total - vat_sector_count;
                    let mut sectors = vec![[0u8; SECTOR_SIZE]; pad_before_vat as usize];

                    // Stamp a Session AVDP at track_start + 256 if it lies in the padding range
                    let session_avdp_lba = track.track_start_address + 256;
                    if session_avdp_lba >= nwa && session_avdp_lba < nwa + pad_before_vat {
                        let idx = (session_avdp_lba - nwa) as usize;
                        sectors[idx] = build_avdp_sector(
                            session_avdp_lba,
                            tag_serial,
                            self.vds.mvds_extent,
                            self.vds.rvds_extent,
                        );
                    }

                    vat.prev_vat_lbn = self.vat_icb_phys_lbn.unwrap_or(NO_PREV_VAT);
                    let vat_start_phys = (nwa + pad_before_vat) - self.vds.partition_start;
                    let (vat_secs, new_vat_lbn) =
                        build_vat_sectors(&vat, vat_start_phys, tag_serial, ts);
                    sectors.extend(vat_secs);

                    let mut flat = Vec::with_capacity(sectors.len() * SECTOR_SIZE);
                    for s in &sectors {
                        flat.extend_from_slice(s);
                    }
                    self.device.set_write_params_incremental(cfg.current_profile)?;
                    if let Some(p) = self.device.progress() {
                        p.begin("正在补齐 CD-R 会话轨道与 AVDP...", flat.len() as u64);
                    }
                    self.device.write_sectors(nwa, &flat)?;
                    if let Some(p) = self.device.progress() {
                        p.set_phase("正在刷新光驱缓存...");
                    }
                    self.device.synchronize_cache()?;
                    self.vat = Some(vat);
                    self.vat_icb_phys_lbn = Some(new_vat_lbn);
                }
            }
        }

        // Always configure Write Parameters Mode Page 0x05 to Incremental Data Mode 1 before
        // CLOSE TRACK/SESSION. Drives such as TSSTcorp power on with Page 0x05 defaulted to
        // Audio/TAO (write_type=0x01, track_mode=0x00, data_blk_type=0x00) and reject
        // CLOSE TRACK/SESSION with SK=0x05 ASC=0x64 ASCQ=0x00 ("Illegal mode for this track")
        // unless Page 0x05 matches the open data packet track.
        self.device.set_write_params_incremental(cfg.current_profile)?;

        if let Some(p) = self.device.progress() {
            p.set_phase("正在关闭轨道与会话（约需 15–30 秒）...");
        }
        if cfg.current_profile.is_cd() {
            // Per MMC-3 for CD-R: an incomplete packet track must be closed BEFORE closing the session
            // (otherwise drives return SK=0x05 ASC=0x72 ASCQ=0x03 Incomplete track in session).
            if track.nwa_valid && !track.blank {
                self.device
                    .close_track_or_session(CloseFunction::CloseTrack, track.track_number)?;
            }
            let session_func = if finalize_disc {
                CloseFunction::FinalizeDisc
            } else {
                CloseFunction::CloseSession
            };
            self.device
                .close_track_or_session(session_func, track.track_number)?;
        } else {
            let func = if finalize_disc {
                CloseFunction::FinalizeDisc
            } else {
                CloseFunction::CloseSession
            };
            match self
                .device
                .close_track_or_session(func, track.track_number)
            {
                Ok(()) => {}
                Err(macudf_mmc::MmcError::ScsiCheckCondition {
                    sense: Some(ref s), ..
                }) if s.is_incomplete_track() && track.nwa_valid && !track.blank => {
                    // Some DVD-R / DVD+R drives require closing the open track before closing the session
                    self.device
                        .close_track_or_session(CloseFunction::CloseTrack, track.track_number)?;
                    self.device
                        .close_track_or_session(func, track.track_number)?;
                }
                Err(e) => return Err(e.into()),
            }
        }
        if let Some(p) = self.device.progress() {
            p.clear();
        }
        Ok(())
    }
}
