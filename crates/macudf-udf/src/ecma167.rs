use std::time::{SystemTime, UNIX_EPOCH};

use crate::error::{Result, UdfError};

/// ECMA-167 Descriptor Tag Identifiers.
pub mod tag_id {
    pub const PRIMARY_VOLUME_DESC: u16 = 1;
    pub const ANCHOR_VOLUME_DESC_PTR: u16 = 2;
    pub const VOLUME_DESC_PTR: u16 = 3;
    pub const IMPL_USE_VOLUME_DESC: u16 = 4;
    pub const PARTITION_DESC: u16 = 5;
    pub const LOGICAL_VOLUME_DESC: u16 = 6;
    pub const UNALLOCATED_SPACE_DESC: u16 = 7;
    pub const TERMINATING_DESC: u16 = 8;
    pub const LOGICAL_VOLUME_INTEGRITY_DESC: u16 = 9;

    pub const FILE_SET_DESC: u16 = 256;
    pub const FILE_IDENT_DESC: u16 = 257;
    pub const ALLOC_EXTENT_DESC: u16 = 258;
    pub const FILE_ENTRY: u16 = 261;
    pub const EXTENDED_FILE_ENTRY: u16 = 266;
}

/// ICB Tag File Types (ECMA-167 4/14.6.6 & OSTA UDF 2.01 §2.3.5.2.1).
pub mod file_type {
    pub const UNSPECIFIED: u8 = 0;
    pub const DIRECTORY: u8 = 4;
    pub const REGULAR_FILE: u8 = 5;
    pub const SYMLINK: u8 = 12;
    pub const VAT: u8 = 248; // 0xF8 (UDF 2.00+)
}

/// FID File Characteristics bitflags (ECMA-167 4/14.4.3).
pub mod fid_char {
    pub const HIDDEN: u8 = 0x01;
    pub const DIRECTORY: u8 = 0x02;
    pub const DELETED: u8 = 0x04;
    pub const PARENT: u8 = 0x08;
    pub const METADATA: u8 = 0x10;
}

/// Allocation Descriptor strategy in ICB Tag Flags bits 0..2.
pub mod alloc_type {
    pub const SHORT_AD: u16 = 0;
    pub const LONG_AD: u16 = 1;
    pub const EXTENDED_AD: u16 = 2;
    pub const INLINE: u16 = 3;
}

pub const UDF_REV_201: u16 = 0x0201;
pub const UDF_DESC_VERSION_3: u16 = 3;

/// Compute ECMA-167 CRC-16-CCITT (polynomial 0x1021, initial value 0x0000).
pub fn crc16_itu(data: &[u8]) -> u16 {
    let mut crc: u16 = 0;
    for &byte in data {
        crc ^= (byte as u16) << 8;
        for _ in 0..8 {
            if (crc & 0x8000) != 0 {
                crc = (crc << 1) ^ 0x1021;
            } else {
                crc <<= 1;
            }
        }
    }
    crc
}

/// Compute 8-bit Descriptor Tag checksum (bytes 0..4 and 5..16).
pub fn tag_checksum(tag: &[u8]) -> u8 {
    let mut sum: u32 = 0;
    for i in 0..16 {
        if i != 4 {
            sum += tag[i] as u32;
        }
    }
    (sum & 0xFF) as u8
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DescriptorTag {
    pub tag_id: u16,
    pub desc_version: u16,
    pub tag_checksum: u8,
    pub tag_serial_number: u16,
    pub desc_crc: u16,
    pub desc_crc_length: u16,
    pub tag_location: u32,
}

impl DescriptorTag {
    pub fn parse(buf: &[u8]) -> Option<Self> {
        if buf.len() < 16 {
            return None;
        }
        let checksum = buf[4];
        if checksum != tag_checksum(&buf[..16]) {
            return None;
        }
        let tag = Self {
            tag_id: u16::from_le_bytes([buf[0], buf[1]]),
            desc_version: u16::from_le_bytes([buf[2], buf[3]]),
            tag_checksum: checksum,
            tag_serial_number: u16::from_le_bytes([buf[6], buf[7]]),
            desc_crc: u16::from_le_bytes([buf[8], buf[9]]),
            desc_crc_length: u16::from_le_bytes([buf[10], buf[11]]),
            tag_location: u32::from_le_bytes([buf[12], buf[13], buf[14], buf[15]]),
        };
        if tag.tag_id == 0 {
            return None;
        }
        let crc_len = tag.desc_crc_length as usize;
        if crc_len > 0 && buf.len() >= 16 + crc_len {
            let calc = crc16_itu(&buf[16..16 + crc_len]);
            if calc != tag.desc_crc {
                return None;
            }
        }
        Some(tag)
    }

    /// Stamp a complete ECMA-167 Descriptor Tag at `buf[0..16]`, computing CRC over `buf[16..16+crc_len]`.
    pub fn stamp(
        buf: &mut [u8],
        id: u16,
        desc_version: u16,
        serial: u16,
        crc_len: u16,
        tag_location: u32,
    ) {
        let crc = crc16_itu(&buf[16..16 + crc_len as usize]);
        buf[0..2].copy_from_slice(&id.to_le_bytes());
        buf[2..4].copy_from_slice(&desc_version.to_le_bytes());
        buf[4] = 0;
        buf[5] = 0;
        buf[6..8].copy_from_slice(&serial.to_le_bytes());
        buf[8..10].copy_from_slice(&crc.to_le_bytes());
        buf[10..12].copy_from_slice(&crc_len.to_le_bytes());
        buf[12..16].copy_from_slice(&tag_location.to_le_bytes());
        buf[4] = tag_checksum(&buf[..16]);
    }
}

/// ECMA-167 `extent_ad` (8 bytes).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ExtentAd {
    pub length: u32,
    pub location: u32,
}

impl ExtentAd {
    pub fn parse(buf: &[u8]) -> Self {
        Self {
            length: u32::from_le_bytes([buf[0], buf[1], buf[2], buf[3]]),
            location: u32::from_le_bytes([buf[4], buf[5], buf[6], buf[7]]),
        }
    }

    pub fn write(&self, dst: &mut [u8]) {
        dst[0..4].copy_from_slice(&self.length.to_le_bytes());
        dst[4..8].copy_from_slice(&self.location.to_le_bytes());
    }
}

/// ECMA-167 `short_ad` (8 bytes).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ShortAd {
    pub extent_length_raw: u32,
    pub position: u32,
}

impl ShortAd {
    pub fn new_recorded(length: u32, position: u32) -> Self {
        Self {
            extent_length_raw: length & 0x3FFF_FFFF,
            position,
        }
    }

    pub fn length(self) -> u32 {
        self.extent_length_raw & 0x3FFF_FFFF
    }

    /// Extent type: 0 = recorded & allocated, 1 = allocated not recorded, 2 = unallocated, 3 = continuation AED.
    pub fn extent_type(self) -> u8 {
        ((self.extent_length_raw >> 30) & 0x03) as u8
    }

    pub fn parse(buf: &[u8]) -> Self {
        Self {
            extent_length_raw: u32::from_le_bytes([buf[0], buf[1], buf[2], buf[3]]),
            position: u32::from_le_bytes([buf[4], buf[5], buf[6], buf[7]]),
        }
    }

    pub fn write(&self, dst: &mut [u8]) {
        dst[0..4].copy_from_slice(&self.extent_length_raw.to_le_bytes());
        dst[4..8].copy_from_slice(&self.position.to_le_bytes());
    }
}

/// ECMA-167 `lb_addr` (6 bytes).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct LbAddr {
    pub lbn: u32,
    pub partition_ref: u16,
}

impl LbAddr {
    pub fn parse(buf: &[u8]) -> Self {
        Self {
            lbn: u32::from_le_bytes([buf[0], buf[1], buf[2], buf[3]]),
            partition_ref: u16::from_le_bytes([buf[4], buf[5]]),
        }
    }

    pub fn write(&self, dst: &mut [u8]) {
        dst[0..4].copy_from_slice(&self.lbn.to_le_bytes());
        dst[4..6].copy_from_slice(&self.partition_ref.to_le_bytes());
    }
}

/// ECMA-167 `long_ad` (16 bytes).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct LongAd {
    pub extent_length_raw: u32,
    pub location: LbAddr,
    pub impl_use: [u8; 6],
}

impl LongAd {
    pub fn new_recorded(length: u32, lbn: u32, partition_ref: u16) -> Self {
        Self {
            extent_length_raw: length & 0x3FFF_FFFF,
            location: LbAddr { lbn, partition_ref },
            impl_use: [0; 6],
        }
    }

    pub fn new_with_unique_id(length: u32, lbn: u32, partition_ref: u16, unique_id_low: u32) -> Self {
        let mut impl_use = [0u8; 6];
        // OSTA UDF 2.01 §2.3.4.3: bytes 2..6 of ADImpUse carry the lower 32 bits of UniqueID.
        impl_use[2..6].copy_from_slice(&unique_id_low.to_le_bytes());
        Self {
            extent_length_raw: length & 0x3FFF_FFFF,
            location: LbAddr { lbn, partition_ref },
            impl_use,
        }
    }

    pub fn length(self) -> u32 {
        self.extent_length_raw & 0x3FFF_FFFF
    }

    pub fn extent_type(self) -> u8 {
        ((self.extent_length_raw >> 30) & 0x03) as u8
    }

    pub fn parse(buf: &[u8]) -> Self {
        let mut impl_use = [0u8; 6];
        impl_use.copy_from_slice(&buf[10..16]);
        Self {
            extent_length_raw: u32::from_le_bytes([buf[0], buf[1], buf[2], buf[3]]),
            location: LbAddr::parse(&buf[4..10]),
            impl_use,
        }
    }

    pub fn write(&self, dst: &mut [u8]) {
        dst[0..4].copy_from_slice(&self.extent_length_raw.to_le_bytes());
        self.location.write(&mut dst[4..10]);
        dst[10..16].copy_from_slice(&self.impl_use);
    }
}

/// ECMA-167 `charspec` (64 bytes) for OSTA Compressed Unicode.
pub fn write_osta_charspec(dst: &mut [u8]) {
    dst[0..64].fill(0);
    dst[0] = 0; // CS0
    let info = b"OSTA Compressed Unicode";
    dst[1..1 + info.len()].copy_from_slice(info);
}

/// ECMA-167 `regid` (32 bytes).
pub fn write_regid(dst: &mut [u8], flags: u8, ident: &[u8], suffix: &[u8; 8]) {
    dst[0..32].fill(0);
    dst[0] = flags;
    let copy_len = ident.len().min(23);
    dst[1..1 + copy_len].copy_from_slice(&ident[..copy_len]);
    dst[24..32].copy_from_slice(suffix);
}

pub fn domain_suffix_udf201() -> [u8; 8] {
    let rev = UDF_REV_201.to_le_bytes();
    [rev[0], rev[1], 0x00, 0x00, 0x00, 0x00, 0x00, 0x00]
}

pub fn udf_id_suffix_201() -> [u8; 8] {
    // UDF 2.01 §2.1.5.3: UDF Revision (2B LE), OS Class (4 = UNIX/macOS), OS Identifier (5 = macOS/Darwin)
    let rev = UDF_REV_201.to_le_bytes();
    [rev[0], rev[1], 0x04, 0x05, 0x00, 0x00, 0x00, 0x00]
}

pub fn impl_id_suffix_macos() -> [u8; 8] {
    // OS Class = 4 (UNIX), OS Identifier = 5 (Mac OS X / macOS)
    [0x04, 0x05, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00]
}

/// Encode UTF-8 string into OSTA CS0 `dchars` (compression ID byte + payload).
pub fn encode_cs0(s: &str) -> Vec<u8> {
    if s.is_empty() {
        return Vec::new();
    }
    let fits_8bit = s.chars().all(|c| (c as u32) <= 0xFF);
    if fits_8bit {
        let mut out = Vec::with_capacity(1 + s.chars().count());
        out.push(8);
        for c in s.chars() {
            out.push(c as u8);
        }
        out
    } else {
        let units: Vec<u16> = s.encode_utf16().collect();
        let mut out = Vec::with_capacity(1 + units.len() * 2);
        out.push(16);
        for u in units {
            out.extend_from_slice(&u.to_be_bytes());
        }
        out
    }
}

/// Decode OSTA CS0 `dchars` bytes into a Rust `String`.
pub fn decode_cs0(bytes: &[u8]) -> Result<String> {
    if bytes.is_empty() {
        return Ok(String::new());
    }
    match bytes[0] {
        8 => Ok(bytes[1..].iter().map(|&b| b as char).collect()),
        16 => {
            let payload = &bytes[1..];
            let mut units = Vec::with_capacity(payload.len() / 2);
            let mut i = 0;
            while i + 1 < payload.len() {
                units.push(u16::from_be_bytes([payload[i], payload[i + 1]]));
                i += 2;
            }
            Ok(String::from_utf16_lossy(&units))
        }
        254 | 255 => Ok(String::new()),
        other => Err(UdfError::InvalidUdf(format!(
            "Unsupported OSTA CS0 compression ID: {other}"
        ))),
    }
}

/// Encode into fixed-length ECMA-167 `dstring[len]` (last byte holds encoded byte length).
pub fn write_dstring(dst: &mut [u8], s: &str) {
    dst.fill(0);
    if dst.len() < 2 || s.is_empty() {
        return;
    }
    let max_payload = dst.len() - 1;
    let mut encoded = encode_cs0(s);
    if encoded.len() > max_payload {
        if encoded[0] == 16 {
            // Keep even number of UTF-16 bytes after 1-byte compression ID
            let mut trunc = max_payload;
            if (trunc - 1) % 2 != 0 {
                trunc -= 1;
            }
            encoded.truncate(trunc);
        } else {
            encoded.truncate(max_payload);
        }
    }
    let n = encoded.len();
    dst[..n].copy_from_slice(&encoded);
    dst[dst.len() - 1] = n as u8;
}

/// Decode a fixed-length ECMA-167 `dstring[len]`.
pub fn read_dstring(src: &[u8]) -> Result<String> {
    if src.is_empty() {
        return Ok(String::new());
    }
    let len = (src[src.len() - 1] as usize).min(src.len() - 1);
    if len == 0 {
        return Ok(String::new());
    }
    decode_cs0(&src[..len])
}

/// ECMA-167 Timestamp (12 bytes).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UdfTimestamp {
    pub type_and_tz: u16,
    pub year: u16,
    pub month: u8,
    pub day: u8,
    pub hour: u8,
    pub minute: u8,
    pub second: u8,
    pub centiseconds: u8,
    pub hundreds_of_us: u8,
    pub microseconds: u8,
}

impl UdfTimestamp {
    pub fn now_utc() -> Self {
        let dur = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default();
        Self::from_unix_secs(dur.as_secs() as i64, dur.subsec_micros())
    }

    pub fn from_unix_secs(secs: i64, subsec_us: u32) -> Self {
        let days = secs.div_euclid(86_400);
        let sod = secs.rem_euclid(86_400) as u32;
        let hour = (sod / 3600) as u8;
        let minute = ((sod % 3600) / 60) as u8;
        let second = (sod % 60) as u8;

        // Howard Hinnant civil-from-days algorithm
        let z = days + 719_468;
        let era = z.div_euclid(146_097);
        let doe = z.rem_euclid(146_097) as u64;
        let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
        let mut y = (yoe as i64) + era * 400;
        let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
        let mp = (5 * doy + 2) / 153;
        let d = doy - (153 * mp + 2) / 5 + 1;
        let m = if mp < 10 { mp + 3 } else { mp - 9 };
        if m <= 2 {
            y += 1;
        }

        let centiseconds = (subsec_us / 10_000) as u8;
        let rem_us = subsec_us % 10_000;
        let hundreds_of_us = (rem_us / 100) as u8;
        let microseconds = (rem_us % 100) as u8;

        Self {
            type_and_tz: 0x1000, // Type 1 (Local time), TZ offset 0 (UTC)
            year: y.clamp(1, 9999) as u16,
            month: m as u8,
            day: d as u8,
            hour,
            minute,
            second,
            centiseconds,
            hundreds_of_us,
            microseconds,
        }
    }

    pub fn parse(buf: &[u8]) -> Self {
        Self {
            type_and_tz: u16::from_le_bytes([buf[0], buf[1]]),
            year: u16::from_le_bytes([buf[2], buf[3]]),
            month: buf[4],
            day: buf[5],
            hour: buf[6],
            minute: buf[7],
            second: buf[8],
            centiseconds: buf[9],
            hundreds_of_us: buf[10],
            microseconds: buf[11],
        }
    }

    pub fn write(&self, dst: &mut [u8]) {
        dst[0..2].copy_from_slice(&self.type_and_tz.to_le_bytes());
        dst[2..4].copy_from_slice(&self.year.to_le_bytes());
        dst[4] = self.month;
        dst[5] = self.day;
        dst[6] = self.hour;
        dst[7] = self.minute;
        dst[8] = self.second;
        dst[9] = self.centiseconds;
        dst[10] = self.hundreds_of_us;
        dst[11] = self.microseconds;
    }
}

/// Round `n` up to a multiple of 4 (ECMA-167 FID padding).
pub fn pad4(n: usize) -> usize {
    (n + 3) & !3
}
