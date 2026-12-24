use std::collections::HashSet;
use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::device::{BurnProgress, OpticalDevice};
use crate::error::{MmcError, Result};
use crate::types::{
    CDR_700M_SECTORS, CDR_PACKET_LINKING_SECTORS, CloseFunction, DVD_ECC_BLOCK_SECTORS,
    DVDR_4G7_SECTORS, DiscInfo, DiscStatus, DriveConfiguration, InquiryData, LastSessionStatus,
    MediaProfile, SECTOR_SIZE, TrackInfo, WriteParameters,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MockMediaKind {
    /// CD-R sequential WORM. `linking_gap`: true simulates the real 7-sector CD-R linking gap
    /// inserted after each `synchronize_cache()`.
    CdR { linking_gap: bool },
    /// DVD-R sequential WORM. `ecc_pad`: true rounds NWA up to 16-sector (32 KiB) ECC boundary
    /// on `synchronize_cache()` just like real DVD-R drives.
    DvdR { ecc_pad: bool },
}

impl MockMediaKind {
    pub fn profile(self) -> MediaProfile {
        match self {
            Self::CdR { .. } => MediaProfile::CdR,
            Self::DvdR { .. } => MediaProfile::DvdRSequential,
        }
    }

    pub fn default_capacity(self) -> u32 {
        match self {
            Self::CdR { .. } => CDR_700M_SECTORS,
            Self::DvdR { .. } => DVDR_4G7_SECTORS,
        }
    }
}

/// File- or memory-backed simulated CD-R / DVD-R optical drive enforcing real WORM physics:
/// - Writes MUST start strictly at `next_writable_address` (NWA)
/// - Previously written sectors cannot be overwritten
/// - Optional CD-R 7-sector linking gap or DVD-R 16-sector ECC alignment on `synchronize_cache()`
/// - Optional persistence to a raw `.img` file (directly mountable by macOS `mount_udf` when no unreadable CD-R linking gaps are present!)
pub struct MockOpticalDevice {
    kind: MockMediaKind,
    total_sectors: u32,
    nwa: u32,
    last_recorded: Option<u32>,
    dirty_since_sync: bool,
    closed: bool,
    linking_sectors: HashSet<u32>,
    backing_file: Option<(PathBuf, File)>,
    mem_storage: Vec<u8>,
    progress: Option<Arc<BurnProgress>>,
}

impl MockOpticalDevice {
    /// Create a brand-new blank in-memory CD-R or DVD-R disc.
    pub fn new_memory(kind: MockMediaKind, total_sectors: u32) -> Self {
        Self {
            kind,
            total_sectors,
            nwa: 0,
            last_recorded: None,
            dirty_since_sync: false,
            closed: false,
            linking_sectors: HashSet::new(),
            backing_file: None,
            mem_storage: Vec::new(),
            progress: None,
        }
    }

    /// Create a new blank disc backed by a raw `.img` file on disk.
    pub fn create_file(path: impl AsRef<Path>, kind: MockMediaKind, total_sectors: u32) -> Result<Self> {
        let path = path.as_ref().to_path_buf();
        let file = OpenOptions::new()
            .create(true)
            .truncate(true)
            .read(true)
            .write(true)
            .open(&path)?;
        Ok(Self {
            kind,
            total_sectors,
            nwa: 0,
            last_recorded: None,
            dirty_since_sync: false,
            closed: false,
            linking_sectors: HashSet::new(),
            backing_file: Some((path, file)),
            mem_storage: Vec::new(),
            progress: None,
        })
    }

    /// Open an existing `.img` file as a previously recorded (appendable) CD-R or DVD-R disc.
    /// `total_sectors` is the simulated disc capacity (>= current file sectors).
    pub fn open_file(path: impl AsRef<Path>, kind: MockMediaKind, total_sectors: u32) -> Result<Self> {
        let path = path.as_ref().to_path_buf();
        let file = OpenOptions::new().read(true).write(true).open(&path)?;
        let len = file.metadata()?.len();
        if len % SECTOR_SIZE as u64 != 0 {
            return Err(MmcError::InvalidArgument(format!(
                "image file length {len} is not a multiple of {SECTOR_SIZE}"
            )));
        }
        let recorded_sectors = (len / SECTOR_SIZE as u64) as u32;
        let capacity = total_sectors.max(recorded_sectors);
        let last_recorded = if recorded_sectors > 0 {
            Some(recorded_sectors - 1)
        } else {
            None
        };
        Ok(Self {
            kind,
            total_sectors: capacity,
            nwa: recorded_sectors,
            last_recorded,
            dirty_since_sync: false,
            closed: false,
            linking_sectors: HashSet::new(),
            backing_file: Some((path, file)),
            mem_storage: Vec::new(),
            progress: None,
        })
    }

    pub fn nwa(&self) -> u32 {
        self.nwa
    }

    pub fn last_recorded_lba(&self) -> Option<u32> {
        self.last_recorded
    }

    pub fn total_sectors(&self) -> u32 {
        self.total_sectors
    }

    pub fn linking_sectors(&self) -> &HashSet<u32> {
        &self.linking_sectors
    }

    /// Export current written bytes (for in-memory testing / writing out `.img`).
    pub fn read_all_written_bytes(&mut self) -> Result<Vec<u8>> {
        let len = (self.nwa as usize) * SECTOR_SIZE;
        if let Some((_, ref mut file)) = self.backing_file {
            file.seek(SeekFrom::Start(0))?;
            let mut out = vec![0u8; len];
            file.read_exact(&mut out)?;
            Ok(out)
        } else {
            let mut out = self.mem_storage.clone();
            out.resize(len, 0);
            Ok(out)
        }
    }

    fn write_raw_at(&mut self, lba: u32, data: &[u8]) -> Result<()> {
        let byte_off = (lba as u64) * (SECTOR_SIZE as u64);
        if let Some((_, ref mut file)) = self.backing_file {
            file.seek(SeekFrom::Start(byte_off))?;
            file.write_all(data)?;
        } else {
            let end = (byte_off as usize) + data.len();
            if self.mem_storage.len() < end {
                self.mem_storage.resize(end, 0);
            }
            self.mem_storage[byte_off as usize..end].copy_from_slice(data);
        }
        Ok(())
    }

    fn read_raw_at(&mut self, lba: u32, buf: &mut [u8]) -> Result<()> {
        let byte_off = (lba as u64) * (SECTOR_SIZE as u64);
        if let Some((_, ref mut file)) = self.backing_file {
            file.seek(SeekFrom::Start(byte_off))?;
            file.read_exact(buf)?;
        } else {
            let end = (byte_off as usize) + buf.len();
            if end > self.mem_storage.len() {
                return Err(MmcError::UnwrittenSector { lba });
            }
            buf.copy_from_slice(&self.mem_storage[byte_off as usize..end]);
        }
        Ok(())
    }
}

impl OpticalDevice for MockOpticalDevice {
    fn inquiry(&mut self) -> Result<InquiryData> {
        Ok(InquiryData {
            peripheral_device_type: 0x05,
            removable: true,
            vendor: "MACUDF".into(),
            product: match self.kind {
                MockMediaKind::CdR { .. } => "MOCK CD-R DRIVE".into(),
                MockMediaKind::DvdR { .. } => "MOCK DVD-R DRIVE".into(),
            },
            revision: "1.00".into(),
        })
    }

    fn test_unit_ready(&mut self) -> Result<()> {
        Ok(())
    }

    fn get_configuration(&mut self) -> Result<DriveConfiguration> {
        Ok(DriveConfiguration {
            current_profile: self.kind.profile(),
            supported_profiles: vec![
                MediaProfile::CdRom,
                MediaProfile::CdR,
                MediaProfile::DvdRom,
                MediaProfile::DvdRSequential,
            ],
            supports_incremental_streaming: true,
        })
    }

    fn read_disc_info(&mut self) -> Result<DiscInfo> {
        let (disc_status, last_session_status) = if self.last_recorded.is_none() {
            (DiscStatus::Empty, LastSessionStatus::Empty)
        } else if self.closed {
            (DiscStatus::Complete, LastSessionStatus::Complete)
        } else {
            (DiscStatus::Incomplete, LastSessionStatus::Incomplete)
        };
        Ok(DiscInfo {
            erasable: false,
            disc_status,
            last_session_status,
            first_track_number: 1,
            num_sessions: 1,
            first_track_in_last_session: 1,
            last_track_in_last_session: 1,
            disc_type: 0x00,
        })
    }

    fn read_track_info(&mut self, track_number: u32) -> Result<TrackInfo> {
        if track_number != 1 {
            return Err(MmcError::InvalidArgument(format!(
                "mock drive only has track 1 (requested {track_number})"
            )));
        }
        let free_blocks = self.total_sectors.saturating_sub(self.nwa);
        let (lra_valid, last_recorded_address) = match self.last_recorded {
            Some(lra) => (true, lra),
            None => (false, 0),
        };
        Ok(TrackInfo {
            track_number: 1,
            session_number: 1,
            damage: false,
            track_mode: if self.kind.profile().is_cd() { 0x05 } else { 0x04 },
            rt: false,
            blank: self.last_recorded.is_none(),
            packet: true,
            fixed_packet: false,
            data_mode: 0x01,
            nwa_valid: !self.closed && free_blocks > 0,
            lra_valid,
            track_start_address: 0,
            next_writable_address: self.nwa,
            free_blocks,
            fixed_packet_size: if self.kind.profile().is_dvd() {
                DVD_ECC_BLOCK_SECTORS
            } else {
                0
            },
            track_size: self.total_sectors,
            last_recorded_address,
        })
    }

    fn read_capacity(&mut self) -> Result<(u32, u32)> {
        Ok((self.last_recorded.unwrap_or(0), SECTOR_SIZE as u32))
    }

    fn read_write_params(&mut self) -> Result<WriteParameters> {
        Ok(WriteParameters {
            test_write: false,
            write_type: 0x00,
            multi_session: 0x03,
            fixed_packet: false,
            track_mode: if self.kind.profile().is_cd() { 0x05 } else { 0x04 },
            data_block_type: 0x08,
            link_size: if self.kind.profile().is_dvd() { 16 } else { 0 },
            session_format: 0x00,
            packet_size: if self.kind.profile().is_dvd() { 16 } else { 0 },
            raw_page: vec![0x05, 50],
        })
    }

    fn set_write_params_incremental(&mut self, _media: MediaProfile) -> Result<()> {
        Ok(())
    }

    fn read_sectors(&mut self, lba: u32, count: u16, buf: &mut [u8]) -> Result<()> {
        let needed = (count as usize) * SECTOR_SIZE;
        if buf.len() < needed {
            return Err(MmcError::InvalidArgument("read buffer too small".into()));
        }
        let max_valid = match self.last_recorded {
            Some(lra) => lra,
            None => return Err(MmcError::UnwrittenSector { lba }),
        };
        for i in 0..(count as u32) {
            let s = lba + i;
            if s > max_valid {
                return Err(MmcError::UnwrittenSector { lba: s });
            }
            if self.linking_sectors.contains(&s) {
                return Err(MmcError::LinkingSector { lba: s });
            }
        }
        self.read_raw_at(lba, &mut buf[..needed])
    }

    fn write_sectors(&mut self, lba: u32, data: &[u8]) -> Result<()> {
        if self.closed {
            return Err(MmcError::DiscClosed);
        }
        if data.is_empty() {
            return Ok(());
        }
        if data.len() % SECTOR_SIZE != 0 {
            return Err(MmcError::InvalidArgument(
                "write length must be a multiple of 2048".into(),
            ));
        }
        if lba != self.nwa {
            return Err(MmcError::WriteOnceViolation {
                lba,
                expected_nwa: self.nwa,
            });
        }
        let sectors = (data.len() / SECTOR_SIZE) as u32;
        let available = self.total_sectors.saturating_sub(self.nwa);
        if sectors > available {
            return Err(MmcError::OutOfSpace {
                requested: sectors,
                available,
            });
        }
        self.write_raw_at(lba, data)?;
        if let Some(ref p) = self.progress {
            p.add_done(data.len() as u64);
        }
        self.nwa += sectors;
        self.last_recorded = Some(self.nwa - 1);
        self.dirty_since_sync = true;
        Ok(())
    }

    fn synchronize_cache(&mut self) -> Result<()> {
        if !self.dirty_since_sync {
            return Ok(());
        }
        match self.kind {
            MockMediaKind::CdR { linking_gap: true } => {
                // Real CD-R closes the variable packet with 7 linking/run-in/run-out blocks.
                // Note: last_recorded stays at the last USER data sector (where VAT ICB lives!),
                // while NWA jumps ahead by 7 unreadable linking sectors!
                let gap = CDR_PACKET_LINKING_SECTORS.min(self.total_sectors.saturating_sub(self.nwa));
                let zeros = vec![0u8; (gap as usize) * SECTOR_SIZE];
                self.write_raw_at(self.nwa, &zeros)?;
                for i in 0..gap {
                    self.linking_sectors.insert(self.nwa + i);
                }
                self.nwa += gap;
            }
            MockMediaKind::CdR { linking_gap: false } => {}
            MockMediaKind::DvdR { ecc_pad: true } => {
                // DVD-R incremental pads the final 16-sector (32 KiB) ECC block with zeros.
                // Note: last_recorded remains the last user sector (or padded end — real DVD-R
                // drives report LRA as the last user-written sector, and NWA at next 16-sector boundary).
                let rem = self.nwa % DVD_ECC_BLOCK_SECTORS;
                if rem != 0 {
                    let pad = (DVD_ECC_BLOCK_SECTORS - rem)
                        .min(self.total_sectors.saturating_sub(self.nwa));
                    let zeros = vec![0u8; (pad as usize) * SECTOR_SIZE];
                    self.write_raw_at(self.nwa, &zeros)?;
                    self.nwa += pad;
                }
            }
            MockMediaKind::DvdR { ecc_pad: false } => {}
        }
        if let Some((_, ref mut file)) = self.backing_file {
            file.flush()?;
        }
        self.dirty_since_sync = false;
        Ok(())
    }

    fn close_track_or_session(&mut self, func: CloseFunction, _track_num: u16) -> Result<()> {
        self.synchronize_cache()?;
        if matches!(func, CloseFunction::CloseSession | CloseFunction::FinalizeDisc) {
            self.closed = true;
        }
        Ok(())
    }

    fn prevent_medium_removal(&mut self, _prevent: bool) -> Result<()> {
        Ok(())
    }

    fn eject(&mut self) -> Result<()> {
        self.synchronize_cache()?;
        Ok(())
    }

    fn set_progress(&mut self, progress: Option<Arc<BurnProgress>>) {
        self.progress = progress;
    }

    fn progress(&self) -> Option<Arc<BurnProgress>> {
        self.progress.clone()
    }
}
