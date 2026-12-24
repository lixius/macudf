use std::fmt;

pub type Result<T> = std::result::Result<T, MmcError>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SenseData {
    pub response_code: u8,
    pub sense_key: u8,
    pub asc: u8,
    pub ascq: u8,
    pub raw: Vec<u8>,
}

impl SenseData {
    pub fn parse(raw: &[u8]) -> Option<Self> {
        if raw.len() < 14 {
            return None;
        }
        let response_code = raw[0] & 0x7F;
        if response_code == 0x70 || response_code == 0x71 {
            Some(Self {
                response_code,
                sense_key: raw[2] & 0x0F,
                asc: raw[12],
                ascq: raw[13],
                raw: raw.to_vec(),
            })
        } else if (response_code == 0x72 || response_code == 0x73) && raw.len() >= 4 {
            Some(Self {
                response_code,
                sense_key: raw[1] & 0x0F,
                asc: raw[2],
                ascq: raw[3],
                raw: raw.to_vec(),
            })
        } else if raw.iter().any(|&b| b != 0) {
            Some(Self {
                response_code,
                sense_key: raw[2] & 0x0F,
                asc: raw[12],
                ascq: raw[13],
                raw: raw.to_vec(),
            })
        } else {
            None
        }
    }

    pub fn sense_key_name(&self) -> &'static str {
        match self.sense_key {
            0x0 => "NO SENSE",
            0x1 => "RECOVERED ERROR",
            0x2 => "NOT READY",
            0x3 => "MEDIUM ERROR",
            0x4 => "HARDWARE ERROR",
            0x5 => "ILLEGAL REQUEST",
            0x6 => "UNIT ATTENTION",
            0x7 => "DATA PROTECT",
            0x8 => "BLANK CHECK",
            0xB => "ABORTED COMMAND",
            _ => "UNKNOWN",
        }
    }

    pub fn description(&self) -> &'static str {
        match (self.sense_key, self.asc, self.ascq) {
            (0x2, 0x04, 0x01) => "Logical unit is in process of becoming ready",
            (0x2, 0x04, 0x07) => "Logical unit not ready, operation in progress",
            (0x2, 0x04, 0x08) => "Logical unit not ready, long write in progress",
            (0x2, 0x3A, 0x00) => "Medium not present",
            (0x2, 0x3A, 0x01) => "Medium not present - tray closed",
            (0x2, 0x3A, 0x02) => "Medium not present - tray open",
            (0x3, 0x0C, _) => "Write error",
            (0x3, 0x11, _) => "Unrecovered read error",
            (0x3, 0x73, 0x03) => "Power calibration area error",
            (0x3, 0x73, 0x04) => "Program memory area update failure",
            (0x5, 0x20, 0x00) => "Invalid command operation code",
            (0x5, 0x21, 0x00) => "Logical block address out of range",
            (0x5, 0x21, 0x02) => "Invalid address for write",
            (0x5, 0x24, 0x00) => "Invalid field in CDB",
            (0x5, 0x26, 0x00) => "Invalid field in parameter list",
            (0x5, 0x30, 0x05) => "Cannot write medium - incompatible format",
            (0x5, 0x64, 0x00) => "Illegal mode for this track",
            (0x5, 0x72, 0x00) => "Session fixation error",
            (0x5, 0x72, 0x01) => "Session fixation error writing lead-in",
            (0x5, 0x72, 0x02) => "Session fixation error writing lead-out",
            (0x5, 0x72, 0x03) => "Session fixation error - incomplete track in session",
            (0x5, 0x72, 0x04) => "Empty or partially written reserved track",
            (0x6, 0x28, 0x00) => "Not ready to ready change, medium may have changed",
            (0x6, 0x29, _) => "Power on, reset, or bus device reset occurred",
            (0x7, 0x27, _) => "Write protected",
            _ => "See SCSI MMC sense table",
        }
    }

    pub fn is_unit_attention(&self) -> bool {
        self.sense_key == 0x6
    }

    pub fn is_becoming_ready(&self) -> bool {
        self.sense_key == 0x2 && self.asc == 0x04 && matches!(self.ascq, 0x00 | 0x01 | 0x04 | 0x07 | 0x08)
    }

    pub fn is_invalid_cdb_field(&self) -> bool {
        self.sense_key == 0x5 && self.asc == 0x24 && self.ascq == 0x00
    }

    pub fn is_invalid_param_list(&self) -> bool {
        self.sense_key == 0x5 && self.asc == 0x26 && self.ascq == 0x00
    }

    pub fn is_incomplete_track(&self) -> bool {
        self.sense_key == 0x5 && self.asc == 0x72 && self.ascq == 0x03
    }

    pub fn is_no_medium(&self) -> bool {
        self.sense_key == 0x2 && self.asc == 0x3A
    }
}

impl fmt::Display for SenseData {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "SK=0x{:02X} ({}) ASC=0x{:02X} ASCQ=0x{:02X}: {}",
            self.sense_key,
            self.sense_key_name(),
            self.asc,
            self.ascq,
            self.description()
        )
    }
}

#[derive(Debug)]
pub enum MmcError {
    Io(std::io::Error),
    Transport { code: i32, message: String },
    ScsiCheckCondition { op: &'static str, status: u8, sense: Option<SenseData> },
    InvalidResponse(&'static str),
    InvalidArgument(String),
    WriteOnceViolation { lba: u32, expected_nwa: u32 },
    OutOfSpace { requested: u32, available: u32 },
    UnwrittenSector { lba: u32 },
    LinkingSector { lba: u32 },
    DiscClosed,
    Unsupported(String),
}

impl fmt::Display for MmcError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(e) => write!(f, "I/O error: {e}"),
            Self::Transport { code, message } => {
                write!(f, "SCSI transport error (0x{code:08x}): {message}")
            }
            Self::ScsiCheckCondition { op, status, sense } => match sense {
                Some(s) => write!(f, "SCSI {op} failed (status=0x{status:02X}): {s}"),
                None => write!(f, "SCSI {op} failed (status=0x{status:02X}, no sense data)"),
            },
            Self::InvalidResponse(msg) => write!(f, "Invalid MMC response: {msg}"),
            Self::InvalidArgument(msg) => write!(f, "Invalid argument: {msg}"),
            Self::WriteOnceViolation { lba, expected_nwa } => write!(
                f,
                "WORM write-once violation: attempted write at LBA {lba}, expected NWA {expected_nwa}"
            ),
            Self::OutOfSpace { requested, available } => write!(
                f,
                "Optical disc out of space: requested {requested} sectors, only {available} free"
            ),
            Self::UnwrittenSector { lba } => write!(f, "Read from unwritten sector LBA {lba}"),
            Self::LinkingSector { lba } => {
                write!(f, "Read from CD-R linking/run-in/run-out sector LBA {lba}")
            }
            Self::DiscClosed => write!(f, "Disc or track is finalized/closed and cannot be written"),
            Self::Unsupported(msg) => write!(f, "Unsupported: {msg}"),
        }
    }
}

impl std::error::Error for MmcError {}

impl From<std::io::Error> for MmcError {
    fn from(e: std::io::Error) -> Self {
        Self::Io(e)
    }
}
