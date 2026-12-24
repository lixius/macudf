use std::fmt;

pub const SECTOR_SIZE: usize = 2048;

/// Standard CD-R 700MB capacity in 2048-byte sectors (79:57:74).
pub const CDR_700M_SECTORS: u32 = 359_844;
/// Standard DVD-R 4.7GB capacity in 2048-byte sectors.
pub const DVDR_4G7_SECTORS: u32 = 2_298_496;
/// DVD ECC block size in 2048-byte sectors (32 KiB).
pub const DVD_ECC_BLOCK_SECTORS: u32 = 16;
/// CD-R variable packet linking overhead (2 run-out + 1 link + 4 run-in).
pub const CDR_PACKET_LINKING_SECTORS: u32 = 7;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MediaProfile {
    None,
    CdRom,
    CdR,
    CdRw,
    DvdRom,
    DvdRSequential,
    DvdRam,
    DvdRwRestrictedOverwrite,
    DvdRwSequential,
    DvdRdlSequential,
    DvdRdlJump,
    DvdPlusRw,
    DvdPlusR,
    DvdPlusRdl,
    BdRom,
    BdRSrm,
    BdRRrm,
    BdRe,
    Unknown(u16),
}

impl MediaProfile {
    pub fn from_u16(code: u16) -> Self {
        match code {
            0x0000 => Self::None,
            0x0008 => Self::CdRom,
            0x0009 => Self::CdR,
            0x000A => Self::CdRw,
            0x0010 => Self::DvdRom,
            0x0011 => Self::DvdRSequential,
            0x0012 => Self::DvdRam,
            0x0013 => Self::DvdRwRestrictedOverwrite,
            0x0014 => Self::DvdRwSequential,
            0x0015 => Self::DvdRdlSequential,
            0x0016 => Self::DvdRdlJump,
            0x001A => Self::DvdPlusRw,
            0x001B => Self::DvdPlusR,
            0x002B => Self::DvdPlusRdl,
            0x0040 => Self::BdRom,
            0x0041 => Self::BdRSrm,
            0x0042 => Self::BdRRrm,
            0x0043 => Self::BdRe,
            other => Self::Unknown(other),
        }
    }

    pub fn to_u16(self) -> u16 {
        match self {
            Self::None => 0x0000,
            Self::CdRom => 0x0008,
            Self::CdR => 0x0009,
            Self::CdRw => 0x000A,
            Self::DvdRom => 0x0010,
            Self::DvdRSequential => 0x0011,
            Self::DvdRam => 0x0012,
            Self::DvdRwRestrictedOverwrite => 0x0013,
            Self::DvdRwSequential => 0x0014,
            Self::DvdRdlSequential => 0x0015,
            Self::DvdRdlJump => 0x0016,
            Self::DvdPlusRw => 0x001A,
            Self::DvdPlusR => 0x001B,
            Self::DvdPlusRdl => 0x002B,
            Self::BdRom => 0x0040,
            Self::BdRSrm => 0x0041,
            Self::BdRRrm => 0x0042,
            Self::BdRe => 0x0043,
            Self::Unknown(v) => v,
        }
    }

    /// True if this profile is sequential write-once (VAT-based UDF 2.01).
    pub fn is_sequential_write_once(self) -> bool {
        matches!(
            self,
            Self::CdR
                | Self::DvdRSequential
                | Self::DvdRdlSequential
                | Self::DvdPlusR
                | Self::DvdPlusRdl
                | Self::BdRSrm
        )
    }

    pub fn is_cd(self) -> bool {
        matches!(self, Self::CdRom | Self::CdR | Self::CdRw)
    }

    pub fn is_dvd(self) -> bool {
        matches!(
            self,
            Self::DvdRom
                | Self::DvdRSequential
                | Self::DvdRam
                | Self::DvdRwRestrictedOverwrite
                | Self::DvdRwSequential
                | Self::DvdRdlSequential
                | Self::DvdRdlJump
                | Self::DvdPlusRw
                | Self::DvdPlusR
                | Self::DvdPlusRdl
        )
    }

    /// ECC / blocking alignment granularity in 2048-byte sectors.
    pub fn ecc_alignment_sectors(self) -> u32 {
        if self.is_dvd() {
            DVD_ECC_BLOCK_SECTORS
        } else if matches!(self, Self::BdRSrm | Self::BdRRrm | Self::BdRe | Self::BdRom) {
            32
        } else {
            1
        }
    }
}

impl fmt::Display for MediaProfile {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::None => write!(f, "No Media (0x0000)"),
            Self::CdRom => write!(f, "CD-ROM (0x0008)"),
            Self::CdR => write!(f, "CD-R (0x0009)"),
            Self::CdRw => write!(f, "CD-RW (0x000A)"),
            Self::DvdRom => write!(f, "DVD-ROM (0x0010)"),
            Self::DvdRSequential => write!(f, "DVD-R Sequential (0x0011)"),
            Self::DvdRam => write!(f, "DVD-RAM (0x0012)"),
            Self::DvdRwRestrictedOverwrite => write!(f, "DVD-RW Restricted Overwrite (0x0013)"),
            Self::DvdRwSequential => write!(f, "DVD-RW Sequential (0x0014)"),
            Self::DvdRdlSequential => write!(f, "DVD-R DL Sequential (0x0015)"),
            Self::DvdRdlJump => write!(f, "DVD-R DL Layer Jump (0x0016)"),
            Self::DvdPlusRw => write!(f, "DVD+RW (0x001A)"),
            Self::DvdPlusR => write!(f, "DVD+R (0x001B)"),
            Self::DvdPlusRdl => write!(f, "DVD+R DL (0x002B)"),
            Self::BdRom => write!(f, "BD-ROM (0x0040)"),
            Self::BdRSrm => write!(f, "BD-R SRM (0x0041)"),
            Self::BdRRrm => write!(f, "BD-R RRM (0x0042)"),
            Self::BdRe => write!(f, "BD-RE (0x0043)"),
            Self::Unknown(v) => write!(f, "Unknown (0x{v:04X})"),
        }
    }
}

#[derive(Debug, Clone)]
pub struct InquiryData {
    pub peripheral_device_type: u8,
    pub removable: bool,
    pub vendor: String,
    pub product: String,
    pub revision: String,
}

#[derive(Debug, Clone)]
pub struct DriveConfiguration {
    pub current_profile: MediaProfile,
    pub supported_profiles: Vec<MediaProfile>,
    pub supports_incremental_streaming: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiscStatus {
    Empty,
    Incomplete,
    Complete,
    Other,
}

impl DiscStatus {
    pub fn from_bits(v: u8) -> Self {
        match v & 0x03 {
            0 => Self::Empty,
            1 => Self::Incomplete,
            2 => Self::Complete,
            _ => Self::Other,
        }
    }
}

impl fmt::Display for DiscStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Empty => write!(f, "Empty (Blank)"),
            Self::Incomplete => write!(f, "Incomplete (Appendable)"),
            Self::Complete => write!(f, "Complete (Finalized)"),
            Self::Other => write!(f, "Other (Random Writable)"),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LastSessionStatus {
    Empty,
    Incomplete,
    Damaged,
    Complete,
}

impl LastSessionStatus {
    pub fn from_bits(v: u8) -> Self {
        match v & 0x03 {
            0 => Self::Empty,
            1 => Self::Incomplete,
            2 => Self::Damaged,
            _ => Self::Complete,
        }
    }
}

impl fmt::Display for LastSessionStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Empty => write!(f, "Empty"),
            Self::Incomplete => write!(f, "Incomplete (Open)"),
            Self::Damaged => write!(f, "Damaged"),
            Self::Complete => write!(f, "Complete (Closed)"),
        }
    }
}

#[derive(Debug, Clone)]
pub struct DiscInfo {
    pub erasable: bool,
    pub disc_status: DiscStatus,
    pub last_session_status: LastSessionStatus,
    pub first_track_number: u16,
    pub num_sessions: u16,
    pub first_track_in_last_session: u16,
    pub last_track_in_last_session: u16,
    pub disc_type: u8,
}

#[derive(Debug, Clone)]
pub struct TrackInfo {
    pub track_number: u16,
    pub session_number: u16,
    pub damage: bool,
    pub track_mode: u8,
    pub rt: bool,
    pub blank: bool,
    pub packet: bool,
    pub fixed_packet: bool,
    pub data_mode: u8,
    pub nwa_valid: bool,
    pub lra_valid: bool,
    pub track_start_address: u32,
    pub next_writable_address: u32,
    pub free_blocks: u32,
    pub fixed_packet_size: u32,
    pub track_size: u32,
    pub last_recorded_address: u32,
}

#[derive(Debug, Clone)]
pub struct WriteParameters {
    pub test_write: bool,
    pub write_type: u8,
    pub multi_session: u8,
    pub fixed_packet: bool,
    pub track_mode: u8,
    pub data_block_type: u8,
    pub link_size: u8,
    pub session_format: u8,
    pub packet_size: u32,
    pub raw_page: Vec<u8>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CloseFunction {
    /// Close Track (0b001)
    CloseTrack,
    /// Close Session / Border (0b010)
    CloseSession,
    /// Finalize Disc (minimal/full depending on media)
    FinalizeDisc,
}

#[derive(Debug, Clone)]
pub struct SystemDriveInfo {
    pub registry_entry_id: u64,
    pub vendor: String,
    pub product: String,
    pub revision: String,
    pub bsd_name: Option<String>,
    pub volume_kind: Option<String>,
    pub has_media: bool,
    pub is_mounted: bool,
    pub exclusive_available: bool,
}
