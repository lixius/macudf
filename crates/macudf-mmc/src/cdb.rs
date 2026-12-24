use crate::error::{MmcError, Result};
use crate::types::{
    CloseFunction, DiscInfo, DiscStatus, DriveConfiguration, InquiryData, LastSessionStatus,
    MediaProfile, TrackInfo, WriteParameters,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DataDirection {
    None,
    Read,
    Write,
}

pub fn cdb_test_unit_ready() -> [u8; 6] {
    [0x00, 0, 0, 0, 0, 0]
}

pub fn cdb_inquiry(alloc_len: u8) -> [u8; 6] {
    [0x12, 0, 0, 0, alloc_len, 0]
}

pub fn parse_inquiry(buf: &[u8]) -> Result<InquiryData> {
    if buf.len() < 36 {
        return Err(MmcError::InvalidResponse("INQUIRY response shorter than 36 bytes"));
    }
    let trim = |slice: &[u8]| -> String {
        String::from_utf8_lossy(slice)
            .trim_matches(|c: char| c.is_whitespace() || c == '\0')
            .to_string()
    };
    Ok(InquiryData {
        peripheral_device_type: buf[0] & 0x1F,
        removable: (buf[1] & 0x80) != 0,
        vendor: trim(&buf[8..16]),
        product: trim(&buf[16..32]),
        revision: trim(&buf[32..36]),
    })
}

pub fn cdb_get_configuration(rt: u8, start_feature: u16, alloc_len: u16) -> [u8; 10] {
    [
        0x46,
        rt & 0x03,
        (start_feature >> 8) as u8,
        (start_feature & 0xFF) as u8,
        0,
        0,
        0,
        (alloc_len >> 8) as u8,
        (alloc_len & 0xFF) as u8,
        0,
    ]
}

pub fn parse_get_configuration(buf: &[u8]) -> Result<DriveConfiguration> {
    if buf.len() < 8 {
        return Err(MmcError::InvalidResponse("GET CONFIGURATION header shorter than 8 bytes"));
    }
    let data_len = u32::from_be_bytes([buf[0], buf[1], buf[2], buf[3]]) as usize;
    let total = (data_len + 4).min(buf.len());
    let current_profile = MediaProfile::from_u16(u16::from_be_bytes([buf[6], buf[7]]));

    let mut supported_profiles = Vec::new();
    let mut supports_incremental_streaming = false;

    let mut pos = 8usize;
    while pos + 4 <= total {
        let feature_code = u16::from_be_bytes([buf[pos], buf[pos + 1]]);
        let add_len = buf[pos + 3] as usize;
        let desc_end = (pos + 4 + add_len).min(total);
        let body = &buf[pos + 4..desc_end];

        match feature_code {
            0x0000 => {
                // Profile List Feature
                let mut i = 0;
                while i + 4 <= body.len() {
                    let prof = u16::from_be_bytes([body[i], body[i + 1]]);
                    supported_profiles.push(MediaProfile::from_u16(prof));
                    i += 4;
                }
            }
            0x0021 => {
                // Incremental Streaming Writable Feature
                supports_incremental_streaming = true;
            }
            _ => {}
        }
        pos = pos + 4 + add_len;
    }

    Ok(DriveConfiguration {
        current_profile,
        supported_profiles,
        supports_incremental_streaming,
    })
}

pub fn cdb_read_disc_information(alloc_len: u16) -> [u8; 10] {
    [
        0x51,
        0,
        0,
        0,
        0,
        0,
        0,
        (alloc_len >> 8) as u8,
        (alloc_len & 0xFF) as u8,
        0,
    ]
}

pub fn parse_disc_info(buf: &[u8]) -> Result<DiscInfo> {
    if buf.len() < 32 {
        return Err(MmcError::InvalidResponse("READ DISC INFORMATION shorter than 32 bytes"));
    }
    let b2 = buf[2];
    let first_track_number = buf[3] as u16;
    let num_sessions = (buf[4] as u16) | ((buf[9] as u16) << 8);
    let first_track_in_last_session = (buf[5] as u16) | ((buf[10] as u16) << 8);
    let last_track_in_last_session = (buf[6] as u16) | ((buf[11] as u16) << 8);
    Ok(DiscInfo {
        erasable: (b2 & 0x10) != 0,
        disc_status: DiscStatus::from_bits(b2 & 0x03),
        last_session_status: LastSessionStatus::from_bits((b2 >> 2) & 0x03),
        first_track_number,
        num_sessions,
        first_track_in_last_session,
        last_track_in_last_session,
        disc_type: buf[8],
    })
}

/// READ TRACK INFORMATION (0x52) addressed by Logical Track Number (address_type = 1).
pub fn cdb_read_track_information(track_number: u32, alloc_len: u16) -> [u8; 10] {
    [
        0x52,
        0x01, // Address/Number Type = 01b (Logical Track Number)
        ((track_number >> 24) & 0xFF) as u8,
        ((track_number >> 16) & 0xFF) as u8,
        ((track_number >> 8) & 0xFF) as u8,
        (track_number & 0xFF) as u8,
        0,
        (alloc_len >> 8) as u8,
        (alloc_len & 0xFF) as u8,
        0,
    ]
}

pub fn parse_track_info(buf: &[u8]) -> Result<TrackInfo> {
    if buf.len() < 28 {
        return Err(MmcError::InvalidResponse("READ TRACK INFORMATION shorter than 28 bytes"));
    }
    let data_len = u16::from_be_bytes([buf[0], buf[1]]) as usize + 2;
    let avail = data_len.min(buf.len());

    let track_number = (buf[2] as u16) | if avail >= 34 { (buf[32] as u16) << 8 } else { 0 };
    let session_number = (buf[3] as u16) | if avail >= 35 { (buf[33] as u16) << 8 } else { 0 };
    let b5 = buf[5];
    let b6 = buf[6];
    let b7 = buf[7];

    let track_start_address = u32::from_be_bytes([buf[8], buf[9], buf[10], buf[11]]);
    let next_writable_address = u32::from_be_bytes([buf[12], buf[13], buf[14], buf[15]]);
    let free_blocks = u32::from_be_bytes([buf[16], buf[17], buf[18], buf[19]]);
    let fixed_packet_size = u32::from_be_bytes([buf[20], buf[21], buf[22], buf[23]]);
    let track_size = u32::from_be_bytes([buf[24], buf[25], buf[26], buf[27]]);
    let last_recorded_address = if avail >= 32 {
        u32::from_be_bytes([buf[28], buf[29], buf[30], buf[31]])
    } else {
        0
    };

    Ok(TrackInfo {
        track_number,
        session_number,
        damage: (b5 & 0x20) != 0,
        track_mode: b5 & 0x0F,
        rt: (b6 & 0x80) != 0,
        blank: (b6 & 0x40) != 0,
        packet: (b6 & 0x20) != 0,
        fixed_packet: (b6 & 0x10) != 0,
        data_mode: b6 & 0x0F,
        nwa_valid: (b7 & 0x01) != 0,
        lra_valid: (b7 & 0x02) != 0,
        track_start_address,
        next_writable_address,
        free_blocks,
        fixed_packet_size,
        track_size,
        last_recorded_address,
    })
}

pub fn cdb_read_capacity_10() -> [u8; 10] {
    [0x25, 0, 0, 0, 0, 0, 0, 0, 0, 0]
}

pub fn parse_read_capacity_10(buf: &[u8]) -> Result<(u32, u32)> {
    if buf.len() < 8 {
        return Err(MmcError::InvalidResponse("READ CAPACITY(10) shorter than 8 bytes"));
    }
    let last_lba = u32::from_be_bytes([buf[0], buf[1], buf[2], buf[3]]);
    let block_len = u32::from_be_bytes([buf[4], buf[5], buf[6], buf[7]]);
    Ok((last_lba, block_len))
}

pub fn cdb_mode_sense_10(page_code: u8, alloc_len: u16) -> [u8; 10] {
    [
        0x5A,
        0x08, // DBD = 1 (disable block descriptors)
        page_code & 0x3F,
        0,
        0,
        0,
        0,
        (alloc_len >> 8) as u8,
        (alloc_len & 0xFF) as u8,
        0,
    ]
}

pub fn cdb_mode_select_10(param_list_len: u16) -> [u8; 10] {
    [
        0x55,
        0x10, // PF = 1 (Page Format)
        0,
        0,
        0,
        0,
        0,
        (param_list_len >> 8) as u8,
        (param_list_len & 0xFF) as u8,
        0,
    ]
}

pub fn parse_write_parameters_mode_sense(buf: &[u8]) -> Result<WriteParameters> {
    if buf.len() < 8 {
        return Err(MmcError::InvalidResponse("MODE SENSE(10) header too short"));
    }
    let bd_len = u16::from_be_bytes([buf[6], buf[7]]) as usize;
    let page_off = 8 + bd_len;
    if buf.len() < page_off + 2 {
        return Err(MmcError::InvalidResponse("MODE SENSE(10) missing page header"));
    }
    let page_code = buf[page_off] & 0x3F;
    if page_code != 0x05 {
        return Err(MmcError::InvalidResponse("MODE SENSE(10) returned unexpected page code"));
    }
    let page_len = buf[page_off + 1] as usize;
    let total_page = 2 + page_len;
    if buf.len() < page_off + total_page || total_page < 16 {
        return Err(MmcError::InvalidResponse("Write Parameters Page 0x05 truncated"));
    }
    let p = &buf[page_off..page_off + total_page];
    Ok(WriteParameters {
        test_write: (p[2] & 0x10) != 0,
        write_type: p[2] & 0x0F,
        multi_session: (p[3] >> 6) & 0x03,
        fixed_packet: (p[3] & 0x20) != 0,
        track_mode: p[3] & 0x0F,
        data_block_type: p[4] & 0x0F,
        link_size: p[5],
        session_format: p[8],
        packet_size: u32::from_be_bytes([p[10], p[11], p[12], p[13]]),
        raw_page: p.to_vec(),
    })
}

/// Build a MODE SELECT(10) payload updating Page 0x05 for Incremental / Variable Packet Mode 1.
pub fn build_incremental_write_params_payload(
    current: &WriteParameters,
    media: MediaProfile,
) -> Vec<u8> {
    build_incremental_write_params_payload_opts(current, media, true, true)
}

/// Configurable MODE SELECT(10) Page 0x05 builder allowing fallback without optional BUFE / LS_V flags
/// on legacy optical drives that reject them with SK=0x05 ASC=0x26 ASCQ=0x00.
pub fn build_incremental_write_params_payload_opts(
    current: &WriteParameters,
    media: MediaProfile,
    enable_bufe: bool,
    enable_link_size: bool,
) -> Vec<u8> {
    let mut page = current.raw_page.clone();
    if page.len() < 52 {
        page.resize(52, 0);
        page[0] = 0x05;
        page[1] = 50;
    }
    // Clear PS (Parameters Savable) bit for MODE SELECT
    page[0] &= 0x3F;
    // Byte 2: BUFE (bit 6, Buffer Underrun Free Recording), TestWrite=0, WriteType=0x00 (Packet/Incremental)
    page[2] = if enable_bufe { 0x40 } else { 0x00 };
    // Byte 3: Multi-session = 11b (next session allowed), FP = 0 (variable packet), Copy = 0, Track Mode = 4 (Data) or 5 (Incremental Data on CD)
    let track_mode = if media.is_cd() { 0x05 } else { 0x04 };
    page[3] = (0x03 << 6) | track_mode;
    // Byte 4: Data Block Type = 8 (Mode 1, 2048-byte user data)
    page[4] = 0x08;
    // Byte 5: Link Size (DVD-R uses 0x10 = 16 sectors when LS_V is set, CD-R uses 0)
    if media.is_dvd() && enable_link_size {
        page[2] |= 0x20; // LS_V = 1
        page[5] = 0x10;
    } else {
        page[2] &= !0x20;
        page[5] = 0x00;
    }
    // Byte 8: Session Format = 0x00 (CD-DA / CD-ROM / DVD)
    page[8] = 0x00;
    // Bytes 10..14: Packet Size = 0 (variable packet) or 16 for DVD when link_size is enabled
    let pkt_size: u32 = if media.is_dvd() && enable_link_size { 16 } else { 0 };
    page[10..14].copy_from_slice(&pkt_size.to_be_bytes());

    let mut payload = vec![0u8; 8 + page.len()];
    // Mode Parameter Header (10): leave Mode Data Length = 0 for MODE SELECT
    payload[8..].copy_from_slice(&page);
    payload
}

pub fn cdb_read_10(lba: u32, block_count: u16) -> [u8; 10] {
    [
        0x28,
        0,
        (lba >> 24) as u8,
        (lba >> 16) as u8,
        (lba >> 8) as u8,
        (lba & 0xFF) as u8,
        0,
        (block_count >> 8) as u8,
        (block_count & 0xFF) as u8,
        0,
    ]
}

pub fn cdb_write_10(lba: u32, block_count: u16) -> [u8; 10] {
    [
        0x2A,
        0,
        (lba >> 24) as u8,
        (lba >> 16) as u8,
        (lba >> 8) as u8,
        (lba & 0xFF) as u8,
        0,
        (block_count >> 8) as u8,
        (block_count & 0xFF) as u8,
        0,
    ]
}

pub fn cdb_synchronize_cache(immed: bool) -> [u8; 10] {
    [0x35, if immed { 0x02 } else { 0x00 }, 0, 0, 0, 0, 0, 0, 0, 0]
}

pub fn cdb_close_track_session(func: CloseFunction, track_num: u16, immed: bool) -> [u8; 10] {
    let (close_code, tn) = match func {
        CloseFunction::CloseTrack => (0x01, track_num),
        CloseFunction::CloseSession => (0x02, 0),
        CloseFunction::FinalizeDisc => (0x06, 0),
    };
    [
        0x5B,
        if immed { 0x01 } else { 0x00 },
        close_code,
        0,
        (tn >> 8) as u8,
        (tn & 0xFF) as u8,
        0,
        0,
        0,
        0,
    ]
}

pub fn cdb_prevent_allow_medium_removal(prevent: bool) -> [u8; 6] {
    [0x1E, 0, 0, 0, if prevent { 0x01 } else { 0x00 }, 0]
}

pub fn cdb_start_stop_unit(loej: bool, start: bool) -> [u8; 6] {
    let flags = (if loej { 0x02 } else { 0 }) | (if start { 0x01 } else { 0 });
    [0x1B, 0, 0, 0, flags, 0]
}
